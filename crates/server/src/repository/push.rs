//! A push of several works at once (§4.17.1 "A push is a work" and "The repository and its greens" item 2; §4.17.2 "A
//! push" steps 6 and 7; §4.17.3 "Push" step 6; A-635): the verdict over every branch a push changes, all of them or
//! none, recorded as one entry of the repository's logs (A-603, rebuilt by A-642): one append on each green it moves,
//! each only while its green is at the position the push read, and one atomic record when it moves two logs or more.
//!
//! **One interface**, [`RepositoryLogs::append`], for git's receive-pack, Mercurial's unbundle and the LFS locks, which
//! the shard's state implements ([`push`]) and their tests may fake. Each branch the push changes is a
//! [`BranchChange`]: a work A-618's `slates_merge::push::build` made against a branch's green; a new branch made at a
//! version of another without a walk and moved by such a work; or a branch retired, its green kept. Beside them,
//! [`EntryParts`] carries what else the entry holds: checks of logs' positions (Mercurial's `check:heads`), names, and
//! the repository's own state (phase roots, obsolescence markers).
//!
//! **All or none.** Nothing is applied until everything has passed, in this order:
//! 1. the rules of each change: a member of the repository, a free or bound name, a version a branch can be made at, a
//!    green changed once, and each green's merge gates (its write policy, A-285; its evidence and signature
//!    requirements, §4.16 and A-321);
//! 2. each new branch made in memory (`Lineage::branch`, nothing recorded), and each green's retention secured;
//! 3. each work's verdict, held (`Green::judge`);
//! 4. the whole entry, by the register's guard, the new greens counted held (`Partition::check_creating`).
//!
//! Only then does a git push's store commit its objects (`crate::vcs_store::commit` through [`push_sealed`], A-662: the
//! entry holds their record, which the guard charged), then the verdicts are committed (`Green::commit_judged`), and the
//! new greens' records and the entry recorded as one log record. A store that committed for an entry then not recorded
//! is made again from the log (`crate::vcs_store::rebuild`); a push not committed is left whole with its caller, for its
//! next ref or to give back. A refusal names every change refused and why ([`ChangeRefused`]), or the entry's refusal, and leaves
//! the greens, the namespace and the register as they were: a branch made in memory is retired, and every retention
//! secured is given back.
//!
//! **A work sent again** (a client that heard nothing after its push committed) is answered the version it made, and
//! records nothing again.
//!
//! **Owed:** the repository policy's check (A-622's next part) before the verdict; in a fleet, the answer waits for every
//! version's placement, and the entry becomes one record of the register (A-636).

use std::collections::BTreeSet;

use slates_db::catalog::{
  GreenVersion, MemberOrigin, MemberRecord, NameChange, Principal, RepositoryCheck,
  RepositoryEntry, RepositoryId, RepositoryRecord, Role, StateChange, VolumeId as DbVolumeId,
  VolumeRecord,
};
use slates_db::op::Op;
use slates_ipc::protocol::Refusal;
use slates_merge::engine::{ConflictWindow, Increment, Judged, Judgment};
use slates_vfs::clock::Clock;

use crate::error::refusal_of_db;
use crate::state::ShardState;
use crate::verbs::to_wire_volume;

#[cfg(test)]
mod tests;

/// One branch a push changes (§4.17.2 "A push" step 6).
#[derive(Clone, Debug)]
pub(crate) enum BranchChange {
  /// A branch moves: `green`, a member of the repository, by the work A-618's `push::build` made against it.
  Update {
    /// The branch's green.
    green: DbVolumeId,
    /// The work.
    work: Increment,
  },
  /// A new branch `name`, made at `version` of the member `from` without a walk, and moved by `work` when the pushed head
  /// is not that version's. The work is made against `from` at `version` (`push::build` with that base) and applies to
  /// the new green at its version 0, which holds what `from` held at `version`.
  Create {
    /// The new branch's name.
    name: String,
    /// The member it is made from.
    from: DbVolumeId,
    /// The version of `from` it is made at.
    version: u64,
    /// The work moving it, if any.
    work: Option<Increment>,
  },
  /// A new branch `name`, made at `version` of the member `from` as [`BranchChange::Create`] makes one, whose green owes
  /// `push` as its version 1 instead of holding its built work (P2; `slates_merge::push::DeferredPush`): the push's tree
  /// is built a unit a turn when the green is first reached (`crate::green_ready`), and the entry records the push, not
  /// the work. A tool whose create would compose a whole tree makes this one: git's created refs (A-823) and Mercurial's
  /// new lines (A-929).
  CreateDeferred {
    /// The new branch's name.
    name: String,
    /// The member it is made from.
    from: DbVolumeId,
    /// The version of `from` it is made at.
    version: u64,
    /// The push it owes, based at the new green's version 0.
    push: slates_merge::push::DeferredPush,
  },
  /// Green `green`, a member, owes `push` as its next version instead of moving by a built work (P2): the update a
  /// [`BranchChange::CreateDeferred`] is for a green already named, recorded and replayed as its version the same way.
  /// git's unborn default branch takes it (its first version over the empty green it is named by at version 0): git/git's
  /// master, 4,876 files, was built whole in one step.
  UpdateDeferred {
    /// The green.
    green: DbVolumeId,
    /// The push it owes, based at its head.
    push: slates_merge::push::DeferredPush,
  },
  /// Branch `name` leaves the namespace and its green is kept (§4.17.1 item 5), unless the green moved past `version`,
  /// the version whose head the client said it saw.
  Delete {
    /// The branch's name.
    name: String,
    /// The version the client saw.
    version: u64,
  },
}

/// What a push's register entry carries beside its branches' own changes (A-603).
#[derive(Clone, Debug, Default)]
pub(crate) struct EntryParts {
  /// Checks of logs' positions read before its changes (Mercurial's `check:heads`, §4.17.3 decision 6; A-642).
  pub(crate) checks: Vec<RepositoryCheck>,
  /// Names bound or retired after the branches' own (Mercurial's bookmarks).
  pub(crate) names: Vec<NameChange>,
  /// The repository's own state moved (Mercurial's phase roots and markers).
  pub(crate) state: Vec<StateChange>,
  /// The tool's record the entry holds (A-662's `RepositoryEntry::objects`): a Subversion revision's (A-655 part 2b,
  /// `slates_svn::commit::record`), or a Subversion repository's UUID or revision properties, which an entry may hold
  /// alone (A-652 part 3); a git push's is its sealed push's own ([`push_sealed`]).
  pub(crate) objects: Vec<u8>,
}

/// What a push did to one branch, in the order of its changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BranchAppended {
  /// `green` moved to `version`; `before` when an earlier send of the same work made that version.
  Moved {
    /// The branch's green.
    green: DbVolumeId,
    /// The version it is at.
    version: u64,
    /// Whether an earlier send made it.
    before: bool,
  },
  /// A new green was made for the branch, at `version` of its own: 1 when a work moved it, else 0.
  Created {
    /// The new green.
    green: DbVolumeId,
    /// Its version.
    version: u64,
  },
  /// The branch left the namespace; its green is kept.
  Deleted {
    /// The green it bound.
    green: DbVolumeId,
  },
}

/// What a push did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Appended {
  /// Each change's result, in the order given.
  pub(crate) changes: Vec<BranchAppended>,
  /// Whether it recorded anything: false when every work was sent before and nothing else changed.
  pub(crate) recorded: bool,
}

/// A repository's logs, as a version-control server appends a push to them (§4.17.1 shared piece 2; A-635, A-642): one
/// record, all of it or none. The owner shard's state implements it ([`push`]); a tool's push code (git's receive-pack,
/// Mercurial's unbundle, the LFS locks) is written against it, and its tests may implement it.
pub(crate) trait RepositoryLogs {
  /// Appends `changes` with `parts` to `repository`'s logs as one record, by `principal`, its owner (module docs).
  fn append(
    &mut self,
    principal: &Principal,
    repository: RepositoryId,
    changes: Vec<BranchChange>,
    parts: EntryParts,
  ) -> Result<Appended, AppendRefused>;
}

impl RepositoryLogs for ShardState {
  fn append(
    &mut self,
    principal: &Principal,
    repository: RepositoryId,
    changes: Vec<BranchChange>,
    parts: EntryParts,
  ) -> Result<Appended, AppendRefused> {
    push(self, principal, repository, changes, parts)
  }
}

/// Why one change was refused.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ChangeRefusal {
  /// The verdict's windows (§4.16): the head another push moved first (`MetaMeta` on `slates.vcs.head`), or paths.
  Conflict {
    /// The windows.
    windows: Vec<ConflictWindow>,
  },
  /// The branch moved past the version the client saw (a delete's old value): its green is at `head`.
  Moved {
    /// The green's version now.
    head: u64,
  },
  /// The push changes one branch or one green twice.
  Twice,
  /// The green's write policy asks for an approval of each merge (A-285), which a push does not carry: `identity` is
  /// the work an approver would approve.
  ApprovalRequired {
    /// The work's identity.
    identity: [u8; 32],
  },
  /// Refused by a rule, typed as the wire types it: `NotFound` (no such member or branch), `AlreadyExists` (a name
  /// taken), `InvalidName`, `UnknownBase` (a base or a version past what the green still holds), `PolicyForbids`,
  /// `EvidenceRequired`, `SignatureRequired`, `BudgetExceeded`, `ContentUnavailable` (a fenced or busy green).
  Refused(Refusal),
}

/// One change refused: its index among the push's changes, and why.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChangeRefused {
  /// The change's index.
  pub(crate) index: usize,
  /// Why.
  pub(crate) why: ChangeRefusal,
}

/// A push refused, typed; nothing of it applied.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AppendRefused {
  /// The repository: none here (`NotFound`), or another principal's (`Forbidden`, until the policy of piece 7).
  Repository(Refusal),
  /// The changes refused, each named by its index.
  Changes(Vec<ChangeRefused>),
  /// The entry the push would record, refused: a green moved since it was read (`Database { Moved }`, naming it), a
  /// check (`Database { CheckFailed }`), a name of `EntryParts`, the state (`Database { StateChanged }`), the budget
  /// (`TableAtCapacity`), or its record not made durable.
  Entry(Refusal),
}

/// Counter: a held verdict whose green moved before its commit, or a commit refused after the entry was judged: zero in
/// every correct use, since a push runs in one step of the owner shard. Format: a counter name in the status report.
pub(crate) const PUSH_COMMIT_REFUSED: &str = "repository.push.commit_refused";

/// Counter: an update a push deferred, its green owing the push rather than moved by a built work (P2,
/// [`BranchChange::UpdateDeferred`]): git's unborn default branch's first version. Format: a counter name in the status
/// report.
pub(crate) const UPDATES_DEFERRED: &str = "repository.push.updates_deferred";

/// The green a step leaves owing a push, and the push: a deferred create's new green, or a deferred update's (P2).
fn owed(step: &Step) -> Option<(DbVolumeId, &slates_merge::push::DeferredPush)> {
  match step {
    Step::Create {
      record,
      deferred: Some(push),
      ..
    } => Some((record.id, push)),
    Step::Defer { green, push } => Some((*green, push)),
    _ => None,
  }
}

/// One change, planned: what it does to which green.
enum Step {
  /// `green` moves by `work`.
  Update { green: DbVolumeId, work: Increment },
  /// A new green, `record`, made at `version` of `from` and bound to `name`, moved by `work` (based at 0) if any. The
  /// record is boxed: it is far larger than the other variants.
  Create {
    name: String,
    from: DbVolumeId,
    version: u64,
    record: Box<VolumeRecord>,
    work: Option<Increment>,
    /// Original `work.base` before rebasing to 0 on the new green, so an unapplied step restores
    /// losslessly back into [`BranchChange::Create`].
    work_base: u64,
    /// The push its green owes as version 1, where the create defers its work (P2).
    deferred: Option<slates_merge::push::DeferredPush>,
  },
  /// `name` retired from `green`, which must be at `version`.
  Delete {
    name: String,
    green: DbVolumeId,
    version: u64,
  },
  /// `green` owes `push` as its next version (P2, [`BranchChange::UpdateDeferred`]): deferred once the entry is judged,
  /// never before, so a refused entry leaves the green as it was.
  Defer {
    green: DbVolumeId,
    push: slates_merge::push::DeferredPush,
  },
}

impl Step {
  /// The green the step's work moves, and the work.
  fn work(&self) -> Option<(DbVolumeId, &Increment)> {
    match self {
      Step::Update { green, work } => Some((*green, work)),
      Step::Create { record, work, .. } => work.as_ref().map(|work| (record.id, work)),
      Step::Delete { .. } | Step::Defer { .. } => None,
    }
  }

  /// [`Step::work`], the work lent mutably: its verdict takes its named runs' buffers (A-760, `Green::judge_named`).
  fn work_mut(&mut self) -> Option<(DbVolumeId, &mut Increment)> {
    match self {
      Step::Update { green, work } => Some((*green, work)),
      Step::Create { record, work, .. } => work.as_mut().map(|work| (record.id, work)),
      Step::Delete { .. } | Step::Defer { .. } => None,
    }
  }

  /// Converts an unapplied planned step back into its original [`BranchChange`].
  fn into_branch_change(self) -> BranchChange {
    match self {
      Step::Update { green, work } => BranchChange::Update { green, work },
      Step::Create {
        name,
        from,
        version,
        deferred: Some(push),
        ..
      } => BranchChange::CreateDeferred {
        name,
        from,
        version,
        push,
      },
      Step::Create {
        name,
        from,
        version,
        work,
        work_base,
        deferred: None,
        ..
      } => BranchChange::Create {
        name,
        from,
        version,
        work: work.map(|work| Increment {
          base: work_base,
          ..work
        }),
      },
      Step::Defer { green, push } => BranchChange::UpdateDeferred { green, push },
      Step::Delete { name, version, .. } => BranchChange::Delete { name, version },
    }
  }
}

/// Restores moved `post_state` and named-run read buffers from unapplied [`Verdict::Held`]
/// verdicts back into their owning [`Step`] increments when a push fails before commit.
fn restore_verdicts(steps: &mut [Step], verdicts: Vec<Option<Verdict>>) {
  for (step, verdict) in steps.iter_mut().zip(verdicts) {
    if let (Some((_, work)), Some(Verdict::Held(judged))) = (step.work_mut(), verdict) {
      let (post_state, read) = judged.into_buffers();
      if !post_state.is_empty() {
        work.post_state = post_state;
      }
      if work.read_run(0).is_none() {
        work.named.read = read;
      }
    }
  }
}

/// What a push holds before it commits, given back if it is refused: the branches made in memory, and the greens whose
/// retention it secured.
#[derive(Default)]
struct Held {
  /// New members made in memory and not recorded.
  made: Vec<DbVolumeId>,
  /// Greens whose retention was secured, and the work a conflict left in the rejected cache, if any.
  secured: Vec<(DbVolumeId, Option<[u8; 32]>)>,
  /// The increments a prepared create held for its new green ([`prepare_create`]), until its entry names them.
  increments: Vec<(DbVolumeId, crate::merge_service::HeldIncrement)>,
}

impl Held {
  /// Gives back what the push held: each prepared create's increment, each branch made in memory retired, each
  /// retention trued up to what was retained.
  fn give_back(self, state: &mut ShardState) {
    for (green, increment) in self.increments {
      crate::merge_service::release_refused_increment(state, green, increment);
    }
    for green in self.made {
      crate::merge_service::release_green_retention(state, green);
      super::retire_member(state, green);
    }
    for (green, conflicted) in self.secured {
      settle(state, green, conflicted);
    }
  }
}

/// Trues `green`'s retention up to what it retains; a conflict's rejected result, when even that cannot be held, is
/// dropped from the cache and the settle made again (as a submit's conflict is settled).
fn settle(state: &mut ShardState, green: DbVolumeId, conflicted: Option<[u8; 32]>) {
  if crate::merge_service::settle_green_retention(state, green).is_ok() {
    return;
  }
  if let (Some(increment), Some(mut engine)) = (conflicted, state.greens.get_mut(&green)) {
    engine.forget_rejected(&increment);
  }
  let _ = crate::merge_service::settle_green_retention(state, green);
}

/// The push (module docs): every change in `changes` judged, all or none, with `parts`, as one entry of `repository`'s
/// register, by `principal`, its owner.
pub(crate) fn push(
  state: &mut ShardState,
  principal: &Principal,
  repository: RepositoryId,
  changes: Vec<BranchChange>,
  parts: EntryParts,
) -> Result<Appended, AppendRefused> {
  push_holding(
    state,
    (principal, repository),
    (changes, &[], None),
    parts,
    None,
  )
}

/// Counter: a version of an import's batch whose recorded apply did not reach its version, the green made again from
/// its chain: zero in every correct use, as the scratch member judged it at that head. Format: a counter name.
pub(crate) const BATCH_APPLY_REFUSED: &str = "repository.import_batch.apply_refused";

/// Appends `staged`, a batch of `green`'s versions in order (C2 stage C, `crate::import_batch`), with `parts` as one entry
/// of `repository`'s register by `principal`, its owner: every version's chain entry and the register's own parts in one
/// log record. The batch's retention is secured first and the entry judged by the register's guard; refused, nothing is
/// applied or recorded. What it answers applies the versions to the green a slice at a time ([`RecordedBatch`]): the
/// apply is work over a batch's versions, user-scaled, so it runs a slice a turn under the shard's quantum (CLAUDE.md
/// §3; w-svn for main's ruling of 2026-11-21 12:43: in one step, git-2000's 2,000 versions held the shard past its
/// liveness window and its watchdog killed the daemon).
pub(crate) fn append_versions(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  green: DbVolumeId,
  (staged, prepared): (Vec<crate::import_batch::Staged>, Vec<Prepared>),
  parts: EntryParts,
) -> Result<RecordedBatch, AppendRefused> {
  let give_back = |state: &mut ShardState, prepared: Vec<Prepared>, refusal: AppendRefused| {
    release_prepared(state, green, prepared);
    Err(refusal)
  };
  let record = match state
    .db
    .partition()
    .repositories()
    .repository(repository)
    .cloned()
  {
    Some(record) => record,
    None => {
      return give_back(
        state,
        prepared,
        AppendRefused::Repository(Refusal::NotFound),
      );
    }
  };
  if &record.owner != principal {
    let forbidden = Refusal::Forbidden {
      verb: "push".to_owned(),
    };
    return give_back(state, prepared, AppendRefused::Repository(forbidden));
  }
  if !is_member(state, repository, green) {
    return give_back(
      state,
      prepared,
      AppendRefused::Repository(Refusal::NotFound),
    );
  }
  // A green this shard did not recover takes no versions, its engine lent or not (A-927's sweep).
  if let Err(unrecovered) = state.recovered(green) {
    return give_back(state, prepared, AppendRefused::Repository(unrecovered));
  }
  let Some(head) = state.greens.get(&green).map(|engine| engine.head()) else {
    return give_back(
      state,
      prepared,
      AppendRefused::Repository(Refusal::NotFound),
    );
  };
  let at = |index: usize| {
    head
      .saturating_add(u64::try_from(index).unwrap_or(u64::MAX))
      .saturating_add(1)
  };
  // Each version made ready for this head, one for each staged (the landing's, [`Prepared`]): a head moved since, or a
  // version not made ready, is refused, what was held given back.
  if prepared.len() != staged.len()
    || staged
      .iter()
      .enumerate()
      .any(|(index, step)| step.increment.base.saturating_add(1) != at(index))
    || prepared
      .iter()
      .enumerate()
      .any(|(index, ready)| ready.version != at(index))
  {
    return give_back(
      state,
      prepared,
      AppendRefused::Entry(Refusal::ContentUnavailable),
    );
  }
  let reserved: usize = staged
    .iter()
    .map(|step| step.reserved)
    .fold(0, usize::saturating_add);
  let secured = u64::try_from(reserved).unwrap_or(u64::MAX);
  if let Err(available) = crate::verbs::secure_retention(state, green, secured) {
    return give_back(
      state,
      prepared,
      AppendRefused::Entry(Refusal::BudgetExceeded { available }),
    );
  }
  let mut entry = RepositoryEntry {
    repository,
    ..RepositoryEntry::default()
  };
  // Each revision's increment held in the content store, where its chain entry names it (chain entry format 6), and its
  // entry encoded, by the landing before the register's op, a unit a step (A-920 6b); given back if the entry is refused.
  let mut increments = Vec::with_capacity(prepared.len());
  for (index, ready) in prepared.into_iter().enumerate() {
    increments.push(ready.held);
    entry.versions.push(GreenVersion {
      green,
      version: at(index),
      entry: ready.entry,
    });
  }
  entry.checks.extend(parts.checks);
  entry.names.extend(parts.names);
  entry.state = parts.state;
  entry.objects = parts.objects;
  let admitted = admit(state, &[], &entry, &[])
    .and_then(|()| crate::verbs::publish_held_increments(state).map_err(AppendRefused::Entry))
    .and_then(|()| record_all(state, vec![Op::RepositoryAdvanced { entry }]));
  if let Err(refused) = admitted {
    for held in increments {
      crate::merge_service::release_refused_increment(state, green, held);
    }
    let _ = crate::merge_service::settle_green_retention(state, green);
    return Err(refused);
  }
  Ok(RecordedBatch {
    green,
    first: at(0),
    staged: staged.into(),
    made: Vec::new(),
    applying: None,
  })
}

/// A batch's version made ready for the register's op by its landing, a unit a step (A-920 6b: its increment's encoding
/// 3.4 ms, its hold 23.6 and its chain entry's encoding 12.5, whole in one step at 9,000 files, debug): the version it was
/// made ready as, its increment held where its entry names it, and the entry's bytes. [`append_versions`] records it
/// at that version, or refuses it and gives its hold back.
pub(crate) struct Prepared {
  /// The version it was made ready as.
  pub(crate) version: u64,
  /// Its increment, held.
  pub(crate) held: crate::merge_service::HeldIncrement,
  /// Its chain entry.
  pub(crate) entry: Vec<u8>,
}

/// Gives back every hold of `prepared`, versions of `green` the register did not take.
pub(crate) fn release_prepared(state: &mut ShardState, green: DbVolumeId, prepared: Vec<Prepared>) {
  for ready in prepared {
    crate::merge_service::release_refused_increment(state, green, ready.held);
  }
  let _ = crate::merge_service::settle_green_retention(state, green);
}

/// Counter: a slice of a recorded batch's apply ([`RecordedBatch::apply_slice`]): more than one a batch shows its apply
/// was sliced. Format: a counter name in the daemon's status report.
pub(crate) const BATCH_APPLY_SLICES: &str = "repository.import_batch.apply_slices";

#[cfg(test)]
thread_local! {
  /// A test's most versions one slice of a recorded batch's apply takes, so its slices are known (the sliced commit's
  /// crash test kills between them). None takes as many as the shard's quantum allows.
  pub(crate) static SLICE_VERSIONS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// A batch of a green's versions recorded in the register and applied to the green a slice at a time
/// ([`append_versions`]). Its record holds every version, so a kill between slices recovers to the batch's last version,
/// as any chain replays. Nothing may read the green until the last slice: a Subversion repository serves no session
/// while it imports.
pub(crate) struct RecordedBatch {
  /// The green.
  green: DbVolumeId,
  /// The version of the next staged revision.
  first: u64,
  /// The versions still to apply, in order.
  staged: std::collections::VecDeque<crate::import_batch::Staged>,
  /// The versions applied.
  made: Vec<u64>,
  /// The version being applied a slice at a time, its named texts read, then its run ([`InVersion`]), carried from one
  /// slice to the next until it ends.
  applying: Option<InVersion>,
}

/// The version a recorded batch is applying, carried from one slice to the next ([`RecordedBatch::apply_slice`]).
enum InVersion {
  /// Its named texts being read again from the content store a copy slice a step (`svn_commit::read_named_slice`).
  Reading(crate::import_batch::Staged, u64),
  /// Its run under way (`slates_merge::engine::Applying`).
  Running(
    crate::import_batch::Staged,
    u64,
    Box<slates_merge::engine::Applying>,
  ),
}

impl RecordedBatch {
  /// Applies the next versions until the shard's step budget is spent from now, each as its entry records it
  /// (`Green::apply_recorded`'s run, what a recovery replays, taken a unit at a time until the slice's budget is spent: goal 93 piece
  /// 3, a version of 9,000 files was one apply of 120 ms on a debug build), with its merge record enqueued; counted. A
  /// version's run goes on at the next slice where the budget ends inside it: nothing may read the green until the
  /// batch's last version ends (the run's contract, `Green::begin_applying`), as nothing does while an import lands. The
  /// versions made once every one is applied (the green's retention settled and its chain checkpointed then), none while
  /// more remain.
  pub(crate) fn apply_slice(&mut self, state: &mut ShardState) -> Option<Vec<u64>> {
    let budget = slates_rt::futures::step_budget_ns().unwrap_or(0);
    let deadline = slates_rt::futures::now_ns().saturating_add(budget);
    #[cfg(test)]
    let most = SLICE_VERSIONS
      .with(std::cell::Cell::get)
      .unwrap_or(usize::MAX);
    #[cfg(not(test))]
    let most = usize::MAX;
    state.count(BATCH_APPLY_SLICES, 1);
    let mut taken = 0usize;
    let spent = || slates_rt::futures::now_ns() >= deadline;
    while taken < most {
      let ended = match self.applying.take() {
        None => {
          let Some(step) = self.staged.pop_front() else {
            break;
          };
          let version = self.first;
          self.first = version.saturating_add(1);
          self.applying = Some(InVersion::Reading(step, version));
          false
        }
        Some(InVersion::Reading(mut step, version)) => {
          let mut read = Ok(false);
          while read == Ok(false) {
            read = crate::repository::svn_commit::read_named_slice(state, &mut step.increment);
            if spent() {
              break;
            }
          }
          match read {
            Ok(true) => self.begin_version(state, (step, version)),
            Ok(false) => {
              self.applying = Some(InVersion::Reading(step, version));
              false
            }
            Err(_) => {
              self.version_ended(state, (step, version, None), None);
              true
            }
          }
        }
        Some(InVersion::Running(step, version, run)) => {
          self.run_slice(state, (step, version, run), deadline)
        }
      };
      if ended {
        taken = taken.saturating_add(1);
      }
      if spent() {
        break;
      }
    }
    if !self.staged.is_empty() || self.applying.is_some() {
      return None;
    }
    // The green's retention settled and its chain checkpointed in a slice of their own, never the tail of the last
    // version's (its checkpoint's paced step took 45 ms of a debug build's slice at 9,000 files).
    if taken > 0 {
      return None;
    }
    let _ = crate::merge_service::settle_green_retention(state, self.green);
    // Its checkpoint taken in its task's turns, none of it in this slice (A-920's checkpoint piece).
    crate::merge_service::checkpoint_green_in_turns(state, self.green);
    Some(std::mem::take(&mut self.made))
  }

  /// Runs `version`'s recorded run a slice, until the step budget is spent at `deadline`: it goes on at the next slice
  /// where the budget ends inside it, lends the texts its slice met that the green holds by name alone (the slice made
  /// again next), or ends ([`RecordedBatch::version_ended`]). Whether the version ended.
  fn run_slice(
    &mut self,
    state: &mut ShardState,
    (mut step, version, mut run): (
      crate::import_batch::Staged,
      u64,
      Box<slates_merge::engine::Applying>,
    ),
    deadline: u64,
  ) -> bool {
    let spent = || slates_rt::futures::now_ns() >= deadline;
    let stepped = state.greens.get_mut(&self.green).map(|mut engine| {
      engine.apply_step(&mut run, &mut step.increment, &step.applied, &mut || {
        spent()
      })
    });
    state.count(BATCH_APPLY_STEPS, 1);
    match stepped {
      Some(slates_merge::engine::ApplyStep::More) => {
        self.applying = Some(InVersion::Running(step, version, run));
        false
      }
      // Texts its slice met that the green holds by name alone: lent, and the slice made again next.
      Some(slates_merge::engine::ApplyStep::Lend(unlent)) => {
        let lent = crate::vcs_store::name_holds::lend_named(
          state,
          self.green,
          (&step.increment, &step.applied),
          &unlent,
        );
        if lent.is_some() {
          self.applying = Some(InVersion::Running(step, version, run));
          false
        } else {
          // Its stage given up, nothing of it left on the green (A-752 part 3c Unit A); the run then to the reaper whole
          // as every ended version's is.
          let mut run = run;
          if let Some(mut engine) = state.greens.get_mut(&self.green) {
            engine.give_up_staging(&mut run);
          }
          self.version_ended(state, (step, version, Some(run)), None);
          true
        }
      }
      Some(
        slates_merge::engine::ApplyStep::Done(answered)
        | slates_merge::engine::ApplyStep::Answered(answered),
      ) => {
        self.version_ended(state, (step, version, Some(run)), Some(answered));
        true
      }
      None => {
        self.version_ended(state, (step, version, Some(run)), None);
        true
      }
    }
  }

  /// Begins applying `step` as `version`, its named texts read ([`InVersion::Reading`]): its run begun
  /// (`Green::begin_applying`) and carried in `applying`, lent the texts it holds by name alone as it meets them. A
  /// version answered at once ends here ([`RecordedBatch::version_ended`]): whether it did.
  fn begin_version(
    &mut self,
    state: &mut ShardState,
    (mut step, version): (crate::import_batch::Staged, u64),
  ) -> bool {
    let begun = state
      .greens
      .get_mut(&self.green)
      .map(|mut engine| engine.begin_applying(&mut step.increment, &step.applied));
    match begun {
      Some(slates_merge::engine::Begun::Applying(run)) => {
        self.applying = Some(InVersion::Running(step, version, run));
        false
      }
      Some(slates_merge::engine::Begun::Answered(answered)) => {
        self.version_ended(state, (step, version, None), Some(answered));
        true
      }
      None => {
        self.version_ended(state, (step, version, None), None);
        true
      }
    }
  }

  /// Ends `step`'s apply as `version`, its run answered `answered` (none where it never began): the bytes lent it given
  /// back, a version not applied as judged counted and the green made again from its chain, which holds every version,
  /// its merge record enqueued, and the step and its `run` let go ([`let_go_version`]).
  fn version_ended(
    &mut self,
    state: &mut ShardState,
    (step, version, run): (
      crate::import_batch::Staged,
      u64,
      Option<Box<slates_merge::engine::Applying>>,
    ),
    answered: Option<u64>,
  ) {
    if let Some(mut engine) = state.greens.get_mut(&self.green) {
      engine.let_named_bytes_go();
    }
    if answered != Some(version) {
      // Recorded, and not applied as judged: the green is made again from its chain, which holds every version.
      state.count(BATCH_APPLY_REFUSED, 1);
      crate::verbs::reconcile_unpublished_effects(state);
    }
    let crate::import_batch::Staged {
      mut increment,
      applied,
      ..
    } = step;
    let evidence = core::mem::take(&mut increment.evidence);
    crate::merge_service::enqueue_record(
      state,
      self.green,
      version,
      increment.id,
      increment.base,
      evidence,
      (None, None),
    );
    self.made.push(version);
    let_go_version(state, run, (increment, applied));
  }
}

/// A recorded version's run and step, its apply ended, handed to the daemon's reaper whole, never dropped on the shard
/// (A-920, main's ruling of 2026-11-28 08:09): the run holds the named texts read for this apply (`Applying`'s read,
/// 9,216,000 bytes for a 9,000-file revision) and its effects' lists, the step the increment's document and the applied
/// list, 11 blocks of 64 KiB or more in all, debug, each dropped at its version's end in one of the landing's apply
/// steps. Counted as [`VERSION_REAPED`]. At the reaper's bound, or on a thread with no reaper, `crate::reaper::reap`'s
/// rule for a retired member's remains holds (it never waits and nothing queues past the bound), so they are dropped in
/// place, counted as [`VERSION_DROPPED_INLINE`] so a run sees each time it happens.
fn let_go_version(
  state: &mut ShardState,
  run: Option<Box<slates_merge::engine::Applying>>,
  step: (
    slates_merge::engine::Increment,
    Vec<slates_merge::chain_entry::Applied>,
  ),
) {
  #[cfg(test)]
  let large = crate::counting::large_frees();
  let mut reaped = slates_merge::reaped::Reaped::default();
  if let Some(run) = run {
    reaped.whole(run);
  }
  reaped.whole(Box::new(step));
  let counter = if crate::reaper::reap(reaped) {
    VERSION_REAPED
  } else {
    VERSION_DROPPED_INLINE
  };
  state.count(counter, 1);
  // The test's count of large frees letting the version go: none here unless the reaper was at its bound.
  #[cfg(test)]
  crate::repository::svn_commit::staging::returned::let_go(
    crate::counting::large_frees().saturating_sub(large),
  );
}

/// Counter: a recorded version's run and step handed to the daemon's reaper whole as its apply ended
/// ([`let_go_version`]). Format: a counter name in the daemon's status report.
pub(crate) const VERSION_REAPED: &str = "repository.import_batch.version_reaped";

/// Counter: a recorded version's run and step dropped on the shard as its apply ended, the reaper's queue at its bound
/// or the thread without one ([`let_go_version`]). Format: a counter name in the daemon's status report.
pub(crate) const VERSION_DROPPED_INLINE: &str = "repository.import_batch.version_dropped_inline";

/// Counter: a call of a recorded batch's version's run ([`RecordedBatch::apply_slice`], units until the slice's budget
/// is spent): more than one a version shows its apply went on across slices. Format: a counter name in the daemon's
/// status report.
pub(crate) const BATCH_APPLY_STEPS: &str = "repository.import_batch.apply_steps";

/// One move of a git push's store (A-662): the green it names, a new branch's by its name, and its new head, none to
/// delete it.
pub(crate) type StoreMove = (
  crate::vcs_store::Target,
  Option<slates_git::object_name::ObjectId>,
);

/// [`push`] of a git push whose objects `sealed` holds (A-662): the entry holds their record, and the repository's store
/// commits them with `moves` between the register's guard and the entry's apply, each move resolved once the new
/// branches are made: its green's key, and the version the entry leaves the green at. Appended, the store holds the
/// objects; refused, `sealed` is as it was, for the push's next ref or to be given back. Its updates are taken from
/// `prepared` where its driver judged them ahead of the landing's step ([`PreparedCreates::judge_update_ahead`]; A-752
/// part 3c Unit B, B1), as [`push_hg`]'s are.
#[cfg_attr(not(test), allow(dead_code))] // Its caller outside tests is git's push path (A-654).
pub(crate) fn push_sealed(
  state: &mut ShardState,
  who: (&Principal, RepositoryId),
  (mut changes, prepared): (Vec<BranchChange>, Option<&mut PreparedCreates>),
  parts: EntryParts,
  sealed: (&mut crate::vcs_store::SealedPush, &[StoreMove]),
) -> Result<Appended, AppendRefused> {
  push_sealed_in_place(state, who, (&mut changes, prepared), parts, sealed)
}

/// [`push_sealed`] taking `changes` in place: drained empty on `Ok`, or restored intact in
/// original order on `Err` so a non-atomic batch fallback reuses pre-built [`BranchChange`]
/// payloads without cloning on the happy path or rebuilding via synchronous `verdict()`.
pub(crate) fn push_sealed_in_place(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  (changes, prepared): (&mut Vec<BranchChange>, Option<&mut PreparedCreates>),
  parts: EntryParts,
  (sealed, moves): (&mut crate::vcs_store::SealedPush, &[StoreMove]),
) -> Result<Appended, AppendRefused> {
  if sealed.repository() != repository {
    return Err(AppendRefused::Repository(Refusal::NotFound));
  }
  push_holding_in_place(
    state,
    (principal, repository),
    (changes, &[], prepared),
    parts,
    Some(Stored::Git((sealed, moves))),
  )
}

/// [`push`] of a Mercurial import (A-687): the entry holds the import's record (`slates_hg::import::record`), and the
/// repository's store takes the imported index between the register's guard and the entry's apply
/// (`crate::vcs_store::hg_import::place_imported`), as a git push's store commits its objects there (A-662). The entry is
/// recorded even when it moves no green, since its record is the repository's history. Appended, the store holds the
/// index and `index` is empty; refused, `index` is as it was, for its caller to give back.
pub(crate) fn push_imported(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  changes: Vec<BranchChange>,
  parts: EntryParts,
  (index, record): (&mut Option<slates_hg::index::HgIndex>, Vec<u8>),
) -> Result<Appended, AppendRefused> {
  push_holding(
    state,
    (principal, repository),
    (changes, &[], None),
    parts,
    Some(Stored::Imported((index, record))),
  )
}

/// [`push`] of a Mercurial push (A-680 part 2c): the entry holds the push's record (`slates_hg::import::record`'s
/// `Source::Push`, the revisions it brought), which a recovery replays into the index after the import's; the landing
/// puts its fork in the index's place once the entry is appended (`repository::hg_push::land`). Its creates are taken
/// from `prepared` where its driver made them ahead of the landing's step ([`PreparedCreates`]).
pub(crate) fn push_hg(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  (changes, ahead, prepared): (
    Vec<BranchChange>,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
  parts: EntryParts,
  record: Vec<u8>,
) -> Result<Appended, AppendRefused> {
  push_holding(
    state,
    (principal, repository),
    (changes, ahead, prepared),
    parts,
    Some(Stored::Pushed(record)),
  )
}

/// [`push`] of a Mercurial push that keeps no revisions (a bookmark moved or made over changesets the repository holds,
/// or a changegroup of changesets it held): its creates taken from `prepared` where its driver made them ahead of the
/// landing's step, as [`push_hg`] takes a recorded push's. The plan that made them took each create's work out of
/// `changes`, so a create not taken from `prepared` is made from its base with no work.
pub(crate) fn push_unrecorded(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  (changes, ahead, prepared): (
    Vec<BranchChange>,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
  parts: EntryParts,
) -> Result<Appended, AppendRefused> {
  push_holding(
    state,
    (principal, repository),
    (changes, ahead, prepared),
    parts,
    None,
  )
}

/// A Git LFS object an upload brings (A-629 part 3): its oid and bytes, and why the repository's LFS index refused it,
/// once it has.
pub(crate) struct LfsUpload<'u> {
  /// The object's oid, as the client named it.
  pub(crate) oid: slates_git::lfs::Oid,
  /// Its bytes.
  pub(crate) bytes: &'u [u8],
  /// Why the LFS index kept nothing, when the append was refused there: told apart so an upload whose bytes are not
  /// its oid's is answered in LFS's words.
  pub(crate) refused: Option<crate::vcs_store::LfsAdmitRefused>,
}

/// [`push`] of a Git LFS object's upload (A-629 part 3): the entry holds the object's record
/// (`crate::vcs_store::lfs_record`), and the repository's LFS index keeps the object between the register's guard and
/// the entry's apply (`crate::vcs_store::admit_lfs`, its bytes checked against its oid there), as a git push's store
/// commits its objects there (A-662). The entry is recorded though it moves no green, since its record is the object.
/// Appended, the index holds the object; refused by the index, `upload.refused` says why and nothing is kept.
pub(crate) fn push_lfs(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  upload: &mut LfsUpload<'_>,
) -> Result<Appended, AppendRefused> {
  push_holding(
    state,
    (principal, repository),
    (Vec::new(), &[], None),
    EntryParts::default(),
    Some(Stored::Lfs(upload)),
  )
}

/// A sealed push and the moves its append commits.
type Sealed<'p> = (&'p mut crate::vcs_store::SealedPush, &'p [StoreMove]);

/// What a push's entry holds as its objects, and how the repository's store takes them between the register's guard
/// and the entry's apply.
enum Stored<'p, 'u> {
  /// A git push's sealed objects and the moves its append commits (A-662).
  Git(Sealed<'p>),
  /// A Mercurial import's index and its record (A-687).
  Imported((&'p mut Option<slates_hg::index::HgIndex>, Vec<u8>)),
  /// A Mercurial push's record (A-680 part 2c).
  Pushed(Vec<u8>),
  /// A Git LFS object's upload (A-629 part 3).
  Lfs(&'p mut LfsUpload<'u>),
}

/// [`push`], [`push_sealed`], [`push_imported`], [`push_hg`] and [`push_lfs`]'s owning entry point
/// over [`push_holding_in_place`].
fn push_holding(
  state: &mut ShardState,
  who: (&Principal, RepositoryId),
  (mut changes, ahead, prepared): (
    Vec<BranchChange>,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
  parts: EntryParts,
  stored: Option<Stored<'_, '_>>,
) -> Result<Appended, AppendRefused> {
  push_holding_in_place(state, who, (&mut changes, ahead, prepared), parts, stored)
}

/// One unified push path taking `changes` in place: drained empty on `Ok`, or restored intact in
/// original order on `Err`.
fn push_holding_in_place(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  (changes, ahead, prepared): (
    &mut Vec<BranchChange>,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
  parts: EntryParts,
  stored: Option<Stored<'_, '_>>,
) -> Result<Appended, AppendRefused> {
  let record = state
    .db
    .partition()
    .repositories()
    .repository(repository)
    .cloned()
    .ok_or(AppendRefused::Repository(Refusal::NotFound))?;
  if &record.owner != principal {
    return Err(AppendRefused::Repository(Refusal::Forbidden {
      verb: "push".to_owned(),
    }));
  }
  // A push that moves the repository's own state logs (a branch made or deleted, names, phases, markers, locks) is
  // admitted only while the parts this shard owes their holders are within their bound, before anything is judged; one
  // that moves greens alone waits on none of them (A-636 part 2b).
  let moves_state = !parts.names.is_empty()
    || !parts.state.is_empty()
    || changes.iter().any(|change| {
      !matches!(
        change,
        BranchChange::Update { .. } | BranchChange::UpdateDeferred { .. }
      )
    });
  if moves_state {
    crate::state_log::admit(state).map_err(AppendRefused::Repository)?;
  }
  let mut steps = plan(state, &record, principal, changes).map_err(AppendRefused::Changes)?;
  let mut held = Held::default();
  let pushed = push_planned(
    state,
    &record,
    (&mut steps, parts),
    (&mut held, ahead, prepared),
    stored,
  );
  if pushed.is_err() {
    held.give_back(state);
    *changes = steps.into_iter().map(Step::into_branch_change).collect();
  } else {
    // The entry's objects are the repository's content, charged to this shard's memory budget as retention, never the
    // partition's merge budget (A-662; `vcs_store::settle_objects`). A push was admitted what its shard could hold by
    // its own admission (A-704, A-711), so its charge never refuses it; a Subversion revision asks first
    // (`svn_commit`'s land, `vcs_store::admit_objects`).
    crate::vcs_store::settle_objects(state, repository);
  }
  pushed
}

/// Judges, without recording anything, the entry of no change that `parts` alone would append to `repository`'s
/// register (a made commit's: a Subversion revision's reference to its changeset), as [`push`] judges it before it
/// records (`Partition::check_creating`): the guard a made commit's step runs before anything of its accept applies
/// (main's ruling of 2026-11-23 20:51, guard-then-apply), so the append after it is not refused.
pub(crate) fn check_entry(
  state: &ShardState,
  repository: RepositoryId,
  parts: &EntryParts,
) -> Result<(), AppendRefused> {
  let entry = entry(repository, (&[], &[]), parts.clone());
  state
    .db
    .partition()
    .check_creating(&[], &entry)
    .map_err(|error| AppendRefused::Entry(refusal_of_db(&error)))
}

/// Metadata produced by validating one [`BranchChange`] by shared borrow before draining `changes`
/// into [`Step`]s so a refused plan leaves `changes` untouched.
enum ValidatedChange {
  Update,
  Create {
    record: Box<VolumeRecord>,
    version: u64,
  },
  CreateDeferred {
    record: Box<VolumeRecord>,
    version: u64,
  },
  UpdateDeferred,
  Delete {
    green: DbVolumeId,
  },
}

/// Validates every change by its rules (module docs, item 1) without consuming `changes`, then
/// drains `changes` into [`Step`]s only when all changes pass; refused, `changes` stays intact.
fn plan(
  state: &mut ShardState,
  record: &RepositoryRecord,
  principal: &Principal,
  changes: &mut Vec<BranchChange>,
) -> Result<Vec<Step>, Vec<ChangeRefused>> {
  let mut greens = BTreeSet::new();
  let mut names = BTreeSet::new();
  let mut validated = Vec::with_capacity(changes.len());
  let mut refused = Vec::new();
  // Each new branch's id is minted at its own offset, since none is recorded before the entry (A-694).
  let mut minted = 0u64;
  for (index, change) in changes.iter().enumerate() {
    match validate_change(
      state,
      (record, principal),
      change,
      (&mut greens, &mut names, &mut minted),
    ) {
      Ok(valid) => validated.push(valid),
      Err(why) => refused.push(ChangeRefused { index, why }),
    }
  }
  if !refused.is_empty() {
    return Err(refused);
  }
  Ok(
    changes
      .drain(..)
      .zip(validated)
      .map(|(change, valid)| materialize_step(change, valid))
      .collect(),
  )
}

/// Validates a single [`BranchChange`] by shared borrow.
fn validate_change(
  state: &mut ShardState,
  (record, principal): (&RepositoryRecord, &Principal),
  change: &BranchChange,
  (greens, names, minted): (&mut BTreeSet<DbVolumeId>, &mut BTreeSet<String>, &mut u64),
) -> Result<ValidatedChange, ChangeRefusal> {
  // Every change's green first (A-927's sweep): one this shard did not recover is refused before its engine is read.
  if let Some(Err(refusal)) =
    named_green(state, record.id, change).map(|green| state.recovered(green))
  {
    return Err(ChangeRefusal::Refused(refusal));
  }
  match change {
    BranchChange::Update { green, work } => {
      plan_update(state, record.id, (*green, work), greens).map(|()| ValidatedChange::Update)
    }
    BranchChange::Create {
      name,
      from,
      version,
      work,
    } => {
      let (version, record) = plan_create(
        state,
        (record, principal),
        (name, *from, *version, work.as_ref()),
        (names, *minted),
      )?;
      *minted = minted.saturating_add(1);
      Ok(ValidatedChange::Create { record, version })
    }
    BranchChange::CreateDeferred {
      name,
      from,
      version,
      ..
    } => {
      let (version, record) = plan_create(
        state,
        (record, principal),
        (name, *from, *version, None),
        (names, *minted),
      )?;
      *minted = minted.saturating_add(1);
      Ok(ValidatedChange::CreateDeferred { record, version })
    }
    BranchChange::UpdateDeferred { green, push } => {
      plan_update_deferred(state, record.id, (*green, push), greens)
        .map(|()| ValidatedChange::UpdateDeferred)
    }
    BranchChange::Delete { name, version } => {
      plan_delete(state, record.id, (name, *version), (names, greens))
        .map(|green| ValidatedChange::Delete { green })
    }
  }
}

/// Moves one validated [`BranchChange`] into its [`Step`] without cloning.
fn materialize_step(change: BranchChange, valid: ValidatedChange) -> Step {
  match (change, valid) {
    (BranchChange::Update { green, work }, _) => Step::Update { green, work },
    (
      BranchChange::Create {
        name, from, work, ..
      },
      ValidatedChange::Create { record, version },
    ) => {
      let work_base = work.as_ref().map_or(0, |inc| inc.base);
      // The work was made against `from` at `version`, which the new green holds as its version 0.
      let work = work.map(|work| Increment { base: 0, ..work });
      Step::Create {
        name,
        from,
        version,
        record,
        work,
        work_base,
        deferred: None,
      }
    }
    (
      BranchChange::CreateDeferred {
        name, from, push, ..
      },
      ValidatedChange::CreateDeferred { record, version },
    ) => Step::Create {
      name,
      from,
      version,
      record,
      work: None,
      work_base: 0,
      deferred: Some(push),
    },
    (BranchChange::UpdateDeferred { green, push }, _) => Step::Defer { green, push },
    (BranchChange::Delete { name, version }, ValidatedChange::Delete { green }) => Step::Delete {
      name,
      green,
      version,
    },
    _ => placeholder(),
  }
}

/// The green `change` writes or names: an update's, a create's source, a delete's (the green its name binds, if any).
fn named_green(
  state: &ShardState,
  repository: RepositoryId,
  change: &BranchChange,
) -> Option<DbVolumeId> {
  match change {
    BranchChange::Update { green, .. } | BranchChange::UpdateDeferred { green, .. } => Some(*green),
    BranchChange::Create { from, .. } | BranchChange::CreateDeferred { from, .. } => Some(*from),
    BranchChange::Delete { name, .. } => {
      state.db.partition().repositories().branch(repository, name)
    }
  }
}

/// Whether `green` is a member of `repository`'s lineage.
fn is_member(state: &ShardState, repository: RepositoryId, green: DbVolumeId) -> bool {
  state
    .db
    .partition()
    .repositories()
    .member(green)
    .is_some_and(|member| member.repository == repository)
}

/// An update's rules: a member, changed once, whose engine is here and not fenced, and whose gates let the work merge.
fn plan_update(
  state: &mut ShardState,
  repository: RepositoryId,
  (green, work): (DbVolumeId, &Increment),
  greens: &mut BTreeSet<DbVolumeId>,
) -> Result<(), ChangeRefusal> {
  if !is_member(state, repository, green) {
    return Err(ChangeRefusal::Refused(Refusal::NotFound));
  }
  if !greens.insert(green) {
    return Err(ChangeRefusal::Twice);
  }
  if state.fenced_greens.contains_key(&green) || !state.greens.contains_key(&green) {
    return Err(ChangeRefusal::Refused(Refusal::ContentUnavailable));
  }
  gates(state, green, work)
}

/// Whether an update of `green` passes [`plan_update`]'s rules but the once-only one and the gates: a member of
/// `repository`, its engine here and not fenced. What a push's driver checks before it judges the update ahead of its
/// step ([`PreparedCreates::judge_updates_some`]); the step's plan judges every rule again, its gates too (left to it, so
/// a refusal is counted once).
fn update_admissible(state: &ShardState, repository: RepositoryId, green: DbVolumeId) -> bool {
  is_member(state, repository, green)
    && !state.fenced_greens.contains_key(&green)
    && state.greens.contains_key(&green)
}

/// A deferred update's rules (P2): an update's, a member changed once whose engine is here and not fenced, and a push
/// based at the green's head that it does not owe already. No gate is judged now: nothing merges until the push is built,
/// when its green is first reached (`crate::green_ready`).
fn plan_update_deferred(
  state: &mut ShardState,
  repository: RepositoryId,
  (green, push): (DbVolumeId, &slates_merge::push::DeferredPush),
  greens: &mut BTreeSet<DbVolumeId>,
) -> Result<(), ChangeRefusal> {
  if !is_member(state, repository, green) {
    return Err(ChangeRefusal::Refused(Refusal::NotFound));
  }
  if !greens.insert(green) {
    return Err(ChangeRefusal::Twice);
  }
  let based = state
    .greens
    .get(&green)
    .is_some_and(|engine| engine.head() == push.push().base_version);
  if state.fenced_greens.contains_key(&green) || !based {
    return Err(ChangeRefusal::Refused(Refusal::ContentUnavailable));
  }
  Ok(())
}

/// The gates every merge into `green` passes (§4.16; A-285, A-321): a write policy that lets merges happen without an
/// approval, evidence where the green requires it, and no requirement of a signature, which a push does not carry.
fn gates(state: &mut ShardState, green: DbVolumeId, work: &Increment) -> Result<(), ChangeRefusal> {
  match crate::verbs::merge_mode_of(state, green) {
    slates_db::catalog::WriteMode::Forbid => {
      state.count("policy_forbids.merge", 1);
      return Err(ChangeRefusal::Refused(Refusal::PolicyForbids {
        act: slates_ipc::protocol::WriteAct::Merge,
        by: slates_ipc::protocol::PolicySubject::Volume {
          volume: to_wire_volume(green),
        },
      }));
    }
    slates_db::catalog::WriteMode::Ask => {
      return Err(ChangeRefusal::ApprovalRequired { identity: work.id });
    }
    slates_db::catalog::WriteMode::Bypass => {}
  }
  if work.evidence.is_empty() && requires_evidence(state, green) {
    return Err(ChangeRefusal::Refused(Refusal::EvidenceRequired));
  }
  if crate::verbs::requires_signed_merges(state, green) {
    state.count("signature_required.merge", 1);
    return Err(ChangeRefusal::Refused(Refusal::SignatureRequired {
      by: slates_ipc::protocol::PolicySubject::Volume {
        volume: to_wire_volume(green),
      },
      verification: slates_ipc::protocol::Verification::Unsigned,
    }));
  }
  Ok(())
}

/// Whether `green` requires evidence on every submit (`Role::Green { require_evidence }`).
fn requires_evidence(state: &ShardState, green: DbVolumeId) -> bool {
  state.db.partition().volume(green).is_some_and(|volume| {
    matches!(
      volume.policy.role,
      Role::Green {
        require_evidence: true,
        ..
      }
    )
  })
}

/// A create's rules: a valid name the repository does not hold and the push names once; a member to make it from, at a
/// version it can be made at; a new id, minted at `minted`, the count of creates planned before it (A-694), and a member
/// name a listing holds; and evidence where the new green, which keeps its source's requirement, requires it.
fn plan_create(
  state: &mut ShardState,
  (record, principal): (&RepositoryRecord, &Principal),
  (name, from, version, work): (&str, DbVolumeId, u64, Option<&Increment>),
  (names, minted): (&mut BTreeSet<String>, u64),
) -> Result<(u64, Box<VolumeRecord>), ChangeRefusal> {
  let refused = ChangeRefusal::Refused;
  super::free_name(state, record.id, name).map_err(refused)?;
  if !names.insert(name.to_owned()) {
    return Err(ChangeRefusal::Twice);
  }
  if !is_member(state, record.id, from) {
    return Err(refused(Refusal::NotFound));
  }
  let version = super::branch_version(state, from, Some(version)).map_err(refused)?;
  // In the repository's family (A-636 part 2b-2), each create at its own offset (A-694).
  let id =
    crate::verbs::fresh_family_id_at(state, crate::verbs::family_of(record.id.bytes), minted)
      .ok_or_else(|| refused(crate::verbs::family_ids_exhausted()))?;
  let named = super::member_name(&record.name, name, id).map_err(refused)?;
  let require_evidence = requires_evidence(state, from);
  if require_evidence && work.is_some_and(|work| work.evidence.is_empty()) {
    return Err(refused(Refusal::EvidenceRequired));
  }
  let record = super::member_record(state, principal, (id, named), require_evidence);
  Ok((version, Box::new(record)))
}

/// A delete's rules: a name the repository binds, named once in the push, its green not moved past the version the
/// client saw.
fn plan_delete(
  state: &ShardState,
  repository: RepositoryId,
  (name, version): (&str, u64),
  (names, greens): (&mut BTreeSet<String>, &mut BTreeSet<DbVolumeId>),
) -> Result<DbVolumeId, ChangeRefusal> {
  let green = state
    .db
    .partition()
    .repositories()
    .branch(repository, name)
    .ok_or(ChangeRefusal::Refused(Refusal::NotFound))?;
  if !names.insert(name.to_owned()) || !greens.insert(green) {
    return Err(ChangeRefusal::Twice);
  }
  let head = state.db.partition().green_head(green);
  if head != version {
    return Err(ChangeRefusal::Moved { head });
  }
  Ok(green)
}

/// Counted most: the greens whose work one push's landing step secured, judged, held and committed (goal 93, the landing
/// spin: a push of a history with 452 heads made 452 line greens and did each one's work in that one step, past the
/// watchdog's window). Format: a counter name in the daemon's status report.
pub(crate) const LANDING_STEP_WORKS: &str = "repository.push.landing_step_works_most";

/// Counted most: the creates one push's landing step made itself, a deferred one's too (P2's git creates, made and owing
/// their push, no work): what [`LANDING_STEP_WORKS`] leaves out, so a git push of many new refs shows whether its creates
/// still land in one step (w-git, 2026-11-24: git/git's ~1,027, main's order to measure before slicing them). Format: a
/// counter name in the daemon's status report.
pub(crate) const LANDING_STEP_CREATES: &str = "repository.push.landing_step_creates_most";

/// Counted most: the nanoseconds one push's landing step took on the shard's clock, its plan's creates, works, entry and
/// apply: what says whether a push's landing holds its shard past the step quantum, whatever it made. Format: a counter
/// name in the daemon's status report.
pub(crate) const LANDING_STEP_NS: &str = "repository.push.landing_step_ns_most";

/// Counter: a create a push's driver prepared ahead of its landing's step that the step's plan did not name as planned
/// (another name, base or version): prepared again within the step ([`prepare_create`]); zero where nothing moved
/// between, as the landing turn holds it. Format: a counter name in the daemon's status report.
pub(crate) const CREATE_MISSES: &str = "repository.push.create_misses";

/// Counter: a slice of a push's creates prepared ahead of its landing's step ([`PreparedCreates::prepare_some`]): more
/// than one a push shows its new greens were made a slice at a time. Format: a counter name in the daemon's status
/// report.
pub(crate) const CREATE_SLICES: &str = "repository.push.create_slices";

/// Counted most: the bytes of the versions one push's landing record carries (each moved green's chain entry, each owed
/// push's record): what grew with a push's new lines times their tree while each new line's work was built eagerly
/// (goal 93, the landing spin's (2): 329,007 bytes for 32 lines of a 200-file tree, debug), and no longer does since a new
/// Mercurial line owes its push (P2). Format: a counter name in the daemon's status report.
pub(crate) const ENTRY_VERSIONS_BYTES_MOST: &str = "repository.push.entry_versions_bytes_most";

/// Counter: a slice of a push's updates judged ahead of its landing's step (`PreparedUpdates::prepare_some`): more than
/// one a push shows its moved lines' works were judged a slice at a time (goal 93, the landing spin's owed (1)). Format:
/// a counter name in the daemon's status report.
pub(crate) const UPDATE_SLICES: &str = "repository.push.update_slices";

/// Counter: an update a push's driver judged ahead of its landing's step that the step could not take (its green moved,
/// or the step planned another work for it): judged again within the step. Format: a counter name in the daemon's status
/// report.
pub(crate) const UPDATE_MISSES: &str = "repository.push.update_misses";

/// A create made: its step (the new green's record), what it holds until its entry is recorded, and its verdict, its
/// work committed into the new green (none for a create with no work, or one whose work was accepted before).
struct PreparedCreate {
  /// The create's step.
  step: Step,
  /// The new green made and its retention secured, and its increment held.
  held: Held,
  /// Its work's verdict, committed.
  verdict: Option<Verdict>,
}

impl PreparedCreate {
  /// Gives back what it holds: its increment, its green retired, its retention trued up.
  fn give_back(self, state: &mut ShardState) {
    self.held.give_back(state);
  }
}

/// Makes a create (goal 93, the landing spin; main's ruling of 2026-11-24 14:32, w-git's of 14:57): its new green
/// branched (`make`), its work's retention secured, judged, its increment held and its verdict committed into the green
/// (`secure`, `judge`, `hold_increments`, `commit`, each over this one step). The green is no reader's until its record
/// lands (its id is named by no record), so committing before the entry shows nothing: a create's verdict is committed
/// before the register's guard in memory alone, and nothing durable precedes the entry (its chain entry is appended with
/// it by `recorded_entry`; a refusal at the guard leaves nothing on disk). The one way a push makes a
/// create: ahead of its landing's step a slice at a time ([`PreparedCreates`]), or within it. Refused with what it made
/// given back; a refused change's index is the step's own, 0.
fn prepare_create(
  state: &mut ShardState,
  step: Step,
  ahead: &[crate::held_ahead::HeldAhead],
) -> Result<PreparedCreate, (Box<Step>, AppendRefused)> {
  let mut prepared = PreparedCreate {
    step,
    held: Held::default(),
    verdict: None,
  };
  match prepare_into(state, &mut prepared, ahead) {
    Ok(()) => Ok(prepared),
    Err(refused) => {
      let PreparedCreate { step, held, .. } = prepared;
      held.give_back(state);
      Err((Box::new(step), refused))
    }
  }
}

/// [`prepare_create`]'s phases over its one step.
fn prepare_into(
  state: &mut ShardState,
  prepared: &mut PreparedCreate,
  ahead: &[crate::held_ahead::HeldAhead],
) -> Result<(), AppendRefused> {
  let PreparedCreate {
    step,
    held,
    verdict,
  } = prepared;
  let steps = core::slice::from_mut(step);
  make(state, steps, held).map_err(AppendRefused::Changes)?;
  secure(state, (steps, &[false]), held).map_err(AppendRefused::Changes)?;
  let verdicts = judge(state, (steps, &[false]), held).map_err(AppendRefused::Changes)?;
  let increments = match hold_increments(state, (steps, &verdicts), ahead) {
    Ok(increments) => increments,
    Err(refused) => {
      restore_verdicts(steps, verdicts);
      return Err(refused);
    }
  };
  let committed = match commit(state, steps, verdicts) {
    Ok(committed) => committed,
    Err(refused) => {
      release_increments(state, steps, increments);
      return Err(refused);
    }
  };
  let green = steps.first().and_then(Step::work).map(|(green, _)| green);
  *verdict = match (
    committed.into_iter().next().flatten(),
    increments.into_iter().next().flatten(),
    green,
  ) {
    (Some((version, applied, false)), Some(increment), Some(green)) => {
      held.increments.push((green, increment));
      let entry = match steps.first().and_then(Step::work) {
        Some((green, work)) => chain_entry_of(state, (green, work), &applied, increment.inputs),
        None => Vec::new(),
      };
      Some(Verdict::Committed {
        version,
        applied,
        increment,
        entry,
      })
    }
    (Some((version, _, true)), _, _) => Some(Verdict::Before(version)),
    _ => None,
  };
  Ok(())
}

/// Each create of `steps` made ([`prepare_create`]): taken from `prepared` by its name, base and version, the step
/// replaced by the prepared one's (its record's id the one reserved when it was planned), else prepared now, a miss
/// counted where `prepared` was given. Which steps were made, and each made one's verdict; what each holds moved into
/// `held`.
fn creates_made(
  state: &mut ShardState,
  steps: &mut [Step],
  (held, ahead, mut prepared): (
    &mut Held,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
) -> Result<(Vec<bool>, Vec<Option<Verdict>>), AppendRefused> {
  let mut adopted = vec![false; steps.len()];
  let mut created: Vec<Option<Verdict>> = (0..steps.len()).map(|_| None).collect();
  let mut made_here = 0u64;
  for (index, step) in steps.iter_mut().enumerate() {
    let Step::Create {
      name,
      from,
      version,
      deferred,
      ..
    } = step
    else {
      continue;
    };
    // A deferred create builds no work (P2): it is made here, owing its push, and is never made ahead.
    let owes = deferred.is_some();
    let found = prepared
      .as_deref_mut()
      .and_then(|prepared| prepared.take(name, *from, *version));
    let made = match found {
      Some(made) => made,
      None => {
        if prepared.is_some() && !owes {
          state.count(CREATE_MISSES, 1);
        }
        let planned = core::mem::replace(step, placeholder());
        made_here = made_here.saturating_add(1);
        match prepare_create(state, planned, ahead) {
          Ok(made) => made,
          Err((returned, refused)) => {
            *step = *returned;
            return Err(at_index(refused, index));
          }
        }
      }
    };
    let PreparedCreate {
      step: made_step,
      held: made_held,
      verdict,
    } = made;
    *step = made_step;
    held.made.extend(made_held.made);
    held.secured.extend(made_held.secured);
    held.increments.extend(made_held.increments);
    if let (Some(adopted), Some(created)) = (adopted.get_mut(index), created.get_mut(index)) {
      *adopted = true;
      *created = verdict;
    }
  }
  state.count_max(LANDING_STEP_CREATES, made_here);
  Ok((adopted, created))
}

/// Each update of `steps` judged ahead of this step ([`PreparedCreates::judge_updates_some`]) and still standing, taken:
/// its verdict put where the step's own judge would put it, the retention it secured moved into `held`, and the step
/// marked adopted so this step neither secures nor judges it again. An update not taken where its driver judged ahead
/// (its green moved, or none was judged) is counted a miss ([`UPDATE_MISSES`]) and judged by this step.
fn updates_taken(
  state: &mut ShardState,
  steps: &[Step],
  (held, prepared): (&mut Held, Option<&mut PreparedCreates>),
  (adopted, created): (&mut [bool], &mut [Option<Verdict>]),
) {
  let Some(prepared) = prepared else {
    return;
  };
  for (index, step) in steps.iter().enumerate() {
    let Step::Update { green, work } = step else {
      continue;
    };
    let Some((verdict, taken)) = prepared.take_update(state, (*green, work.id)) else {
      state.count(UPDATE_MISSES, 1);
      continue;
    };
    held.secured.extend(taken.secured);
    if let (Some(adopted), Some(created)) = (adopted.get_mut(index), created.get_mut(index)) {
      *adopted = true;
      *created = Some(verdict);
    }
  }
}

/// A step standing in for one taken out to be made, replaced before anything reads it.
fn placeholder() -> Step {
  Step::Delete {
    name: String::new(),
    green: DbVolumeId { bytes: [0; 16] },
    version: 0,
  }
}

/// `refused`, a refusal of a create made over its one step, naming the push's change at `index`.
fn at_index(refused: AppendRefused, index: usize) -> AppendRefused {
  match refused {
    AppendRefused::Changes(changes) => AppendRefused::Changes(
      changes
        .into_iter()
        .map(|change| ChangeRefused { index, ..change })
        .collect(),
    ),
    other => other,
  }
}

/// A push's creates planned and made ahead of its landing's step, a slice at a time (goal 93, the landing spin; main's
/// ruling of 2026-11-24 14:32, w-git's written OK of 14:57): each a new green no reader reaches until its record lands,
/// made by [`prepare_create`] as the step would make it. Planned once, their ids minted as the step's plan mints them
/// (A-694's offsets) and reserved (`ShardState::family_reserved_through`, as a repository's creation reserves its, A-767
/// item 7), so nothing minted between the slices takes one; charged to the push's room before the first slice. The
/// step takes each by its name ([`push_hg`]); what it does not take is given back ([`PreparedCreates::give_back`]).
/// Tool-neutral: matched by name, base and version alone.
pub(crate) struct PreparedCreates {
  /// The creates planned and not yet made, in order.
  planned: std::collections::VecDeque<Step>,
  /// The creates made.
  made: Vec<PreparedCreate>,
  /// The push's updates judged ahead of its step ([`PreparedCreates::judge_updates_some`]).
  updates: Vec<PreparedUpdate>,
  /// The push's next change to look at for an update to judge ahead.
  next_update: usize,
}

/// An update judged ahead of its push's landing step (goal 93, the landing spin's owed (1); main's order of 2026-11-26):
/// its green, its work's id, the retention its secure holds, and its verdict, judged at the green's head then. The green
/// is a reader's, so nothing is committed ahead: the step commits the verdict only while the green is still at the head
/// it was judged at, and judges the work again itself where it is not ([`UPDATE_MISSES`]).
struct PreparedUpdate {
  /// The green the update moves.
  green: DbVolumeId,
  /// Its work's id.
  work: [u8; 32],
  /// What its secure holds.
  held: Held,
  /// Its verdict.
  verdict: Verdict,
}

impl PreparedCreates {
  /// Plans the creates of `changes` (each `Create` with its work taken out, its name, base and version left for the
  /// step's plan), as the step's plan plans them: refused as it would refuse them, each naming its change; their ids
  /// reserved; and the retention their works reserve on the greens they are made from, summed, charged against `room`:
  /// past it, refused typed before any is made. The creates, and what they charged.
  pub(crate) fn plan(
    state: &mut ShardState,
    (principal, repository): (&Principal, RepositoryId),
    changes: &mut [BranchChange],
    room: u64,
  ) -> Result<(PreparedCreates, u64), AppendRefused> {
    let record = state
      .db
      .partition()
      .repositories()
      .repository(repository)
      .cloned()
      .ok_or(AppendRefused::Repository(Refusal::NotFound))?;
    let mut positions = Vec::new();
    let mut creates = Vec::new();
    for (index, change) in changes.iter_mut().enumerate() {
      if let BranchChange::Create {
        name,
        from,
        version,
        work,
      } = change
      {
        positions.push(index);
        creates.push(BranchChange::Create {
          name: name.clone(),
          from: *from,
          version: *version,
          work: work.take(),
        });
      }
    }
    let steps = plan(state, &record, principal, &mut creates).map_err(|refused| {
      AppendRefused::Changes(
        refused
          .into_iter()
          .map(|change| ChangeRefused {
            index: positions.get(change.index).copied().unwrap_or(change.index),
            ..change
          })
          .collect(),
      )
    })?;
    let mut charged = 0u64;
    for step in &steps {
      let (Step::Create { from, .. }, Some((_, work))) = (step, step.work()) else {
        continue;
      };
      let reserved = state.greens.get(from).map_or(0, |engine| {
        engine
          .history_reservation(work)
          .saturating_add(engine.changes_reservation(work))
      });
      charged = charged.saturating_add(u64::try_from(reserved).unwrap_or(u64::MAX));
    }
    if charged > room {
      return Err(AppendRefused::Entry(Refusal::BudgetExceeded {
        available: room,
      }));
    }
    for step in &steps {
      if let Step::Create { record, .. } = step
        && let Some(number) = slates_db::register::ObjectId(record.id.bytes).family_number()
      {
        state.family_reserved_through = state
          .family_reserved_through
          .max(u64::from(number).saturating_add(1));
      }
    }
    Ok((
      PreparedCreates {
        planned: steps.into(),
        made: Vec::new(),
        updates: Vec::new(),
        next_update: 0,
      },
      charged,
    ))
  }

  /// Judges the next updates of `changes` ahead of the landing step (goal 93, the landing spin's owed (1)): each
  /// update's retention secured ([`secure_one`]) and its work judged in place ([`judge_one`]) at its green's head, until
  /// the shard's step budget is spent from now, at least one; counted where any was judged ([`UPDATE_SLICES`]). An
  /// update the step's plan would refuse (another repository's green, one changed twice, a fenced or absent engine, a
  /// gate) or whose judging refused is left for the step, which refuses it as it would have, what it held given back.
  /// Whether every change has been looked at.
  pub(crate) fn judge_updates_some(
    &mut self,
    state: &mut ShardState,
    (repository, changes): (RepositoryId, &mut [BranchChange]),
  ) -> bool {
    let budget = slates_rt::futures::step_budget_ns().unwrap_or(0);
    let deadline = slates_rt::futures::now_ns().saturating_add(budget);
    let mut judged = false;
    while let Some(change) = changes.get_mut(self.next_update) {
      self.next_update = self.next_update.saturating_add(1);
      let BranchChange::Update { green, work } = change else {
        continue;
      };
      if !self.judge_update(state, repository, (*green, work)) {
        continue;
      }
      judged = true;
      if slates_rt::futures::now_ns() >= deadline {
        break;
      }
    }
    if judged {
      state.count(UPDATE_SLICES, 1);
    }
    self.next_update >= changes.len()
  }

  /// None planned and none judged: a git push's (A-752 part 3c Unit B, B1; main's ruling of 2026-11-28 05:15, W1), whose
  /// driver judges each update ahead of its landing a command at a time ([`PreparedCreates::judge_update_ahead`]), its
  /// creates owing their pushes (P2), so none is made ahead.
  pub(crate) fn updates_only() -> PreparedCreates {
    PreparedCreates {
      planned: std::collections::VecDeque::new(),
      made: Vec::new(),
      updates: Vec::new(),
      next_update: 0,
    }
  }

  /// `work`, an update of `green` in `repository`, judged ahead of its landing's step as a slice of one, counted
  /// ([`UPDATE_SLICES`]) where it was judged: [`PreparedCreates::judge_updates_some`]'s judging of each update. Whether
  /// it was judged.
  pub(crate) fn judge_update_ahead(
    &mut self,
    state: &mut ShardState,
    repository: RepositoryId,
    (green, work): (DbVolumeId, &mut Increment),
  ) -> bool {
    let judged = self.judge_update(state, repository, (green, work));
    if judged {
      state.count(UPDATE_SLICES, 1);
    }
    judged
  }

  /// Whether an update of `green` by the work `work` was judged ahead and is not yet taken.
  pub(crate) fn judged_ahead(&self, green: DbVolumeId, work: &[u8; 32]) -> bool {
    self
      .updates
      .iter()
      .any(|update| update.green == green && &update.work == work)
  }

  /// One update judged ahead: its retention secured ([`secure_one`]) and its work judged in place ([`judge_one`]) at its
  /// green's head, kept for the step to take. An update the step's plan would refuse (another repository's green, one
  /// changed twice, a fenced or absent engine) is not judged; one whose judging refused is left for the step, which
  /// refuses it as it would have, what it held given back. Whether it was judged.
  fn judge_update(
    &mut self,
    state: &mut ShardState,
    repository: RepositoryId,
    (green, work): (DbVolumeId, &mut Increment),
  ) -> bool {
    let twice = self.updates.iter().any(|update| update.green == green);
    if twice || !update_admissible(state, repository, green) {
      return false;
    }
    let mut held = Held::default();
    let verdict = secure_one(state, (green, work), &mut held)
      .and_then(|()| judge_one(state, (green, work), &mut held));
    match verdict {
      Ok(verdict) => self.updates.push(PreparedUpdate {
        green,
        work: work.id,
        held,
        verdict,
      }),
      Err(_) => held.give_back(state),
    }
    true
  }

  /// The update judged ahead for `work` on `green`, taken, with what it holds, while its verdict still stands: accepted
  /// before, or held at `green`'s head now. One whose green moved since is given back; none where none was judged.
  fn take_update(
    &mut self,
    state: &mut ShardState,
    (green, work): (DbVolumeId, [u8; 32]),
  ) -> Option<(Verdict, Held)> {
    let at = self
      .updates
      .iter()
      .position(|update| update.green == green && update.work == work)?;
    let update = self.updates.swap_remove(at);
    let head = state.greens.get(&green).map(|engine| engine.head());
    let stands = match &update.verdict {
      Verdict::Held(judged) => head == Some(judged.at()),
      Verdict::Before(_) => true,
      Verdict::Committed { .. } => false,
    };
    if stands {
      return Some((update.verdict, update.held));
    }
    update.held.give_back(state);
    None
  }

  /// Makes the next creates ([`prepare_create`]) until the shard's step budget is spent from now, at least one;
  /// counted. Whether every one is made; refused with what this slice tried given back, the caller giving the rest
  /// back.
  pub(crate) fn prepare_some(
    &mut self,
    state: &mut ShardState,
    ahead: &[crate::held_ahead::HeldAhead],
  ) -> Result<bool, AppendRefused> {
    let budget = slates_rt::futures::step_budget_ns().unwrap_or(0);
    let deadline = slates_rt::futures::now_ns().saturating_add(budget);
    state.count(CREATE_SLICES, 1);
    while let Some(step) = self.planned.pop_front() {
      self
        .made
        .push(prepare_create(state, step, ahead).map_err(|(_, refused)| refused)?);
      if slates_rt::futures::now_ns() >= deadline {
        break;
      }
    }
    Ok(self.planned.is_empty())
  }

  /// The create made for `name` from `from` at `version`, taken; none where none was.
  fn take(&mut self, name: &str, from: DbVolumeId, version: u64) -> Option<PreparedCreate> {
    let at = self.made.iter().position(|made| {
      matches!(&made.step, Step::Create { name: made_name, from: made_from, version: made_version, .. }
        if made_name == name && *made_from == from && *made_version == version)
    })?;
    Some(self.made.swap_remove(at))
  }

  /// The new greens made so far, for a test.
  #[cfg(test)]
  pub(crate) fn made_greens(&self) -> Vec<DbVolumeId> {
    self
      .made
      .iter()
      .filter_map(|made| match &made.step {
        Step::Create { record, .. } => Some(record.id),
        _ => None,
      })
      .collect()
  }

  /// Gives back every create made and not taken (its increment, its green retired, its retention trued up), and every
  /// update judged ahead and not taken (its retention trued up).
  pub(crate) fn give_back(self, state: &mut ShardState) {
    for made in self.made {
      made.give_back(state);
    }
    for update in self.updates {
      update.held.give_back(state);
    }
  }
}

/// The push once planned (module docs, items 2 to 4, then the commit): what it held is in `held` until it is recorded.
/// Each create is made by [`prepare_create`]: taken from `prepared` where its driver prepared it ahead of this step,
/// else prepared here. Its time on the shard's clock counted most ([`LANDING_STEP_NS`]).
fn push_planned(
  state: &mut ShardState,
  record: &RepositoryRecord,
  (steps, parts): (&mut [Step], EntryParts),
  (held, ahead, prepared): (
    &mut Held,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
  stored: Option<Stored<'_, '_>>,
) -> Result<Appended, AppendRefused> {
  let began = state.clock.monotonic_ns();
  let landed = landed_planned(
    state,
    record,
    (steps, parts),
    (held, ahead, prepared),
    stored,
  );
  let took = state.clock.monotonic_ns().saturating_sub(began);
  state.count_max(LANDING_STEP_NS, took);
  landed
}

/// Outcome of committing the side-store payload in [`commit_stored`].
struct CommittedStored {
  committed: bool,
  pending_slots: Option<crate::vcs_store::CommittedSlotsPending>,
}

/// Prepared commit payload returned by [`prepare_commit_entry`] before verdicts commit.
struct CommitReady {
  entry: RepositoryEntry,
  made: Vec<VolumeRecord>,
  stored: CommittedStored,
}

/// Builds the register entry, runs the register guard (`admit`), and commits any side-store payload
/// (`vcs_store::commit`, `place_imported`, or `admit_lfs`) before verdicts apply.
fn prepare_commit_entry(
  state: &mut ShardState,
  record: &RepositoryRecord,
  (steps, verdicts): (&[Step], &[Option<Verdict>]),
  parts: EntryParts,
  mut stored: Option<&mut Stored<'_, '_>>,
) -> Result<Option<CommitReady>, AppendRefused> {
  let made: Vec<VolumeRecord> = steps
    .iter()
    .filter_map(|step| match step {
      Step::Create { record, .. } => Some(VolumeRecord::clone(record)),
      _ => None,
    })
    .collect();
  let mut entry = entry(record.id, (steps, verdicts), parts);
  // An entry of no change whose caller brings a record records that record alone: a Subversion repository's UUID or a
  // revision's properties (A-652 part 3), which move no green. A sealed push's objects, set below, and a revision's
  // record ride with the changes they came with.
  let brings_a_record = steps.is_empty() && !entry.objects.is_empty();
  let imports = matches!(stored, Some(Stored::Imported(_) | Stored::Pushed(_)));
  let uploads = matches!(stored, Some(Stored::Lfs(_)));
  match stored.as_deref_mut() {
    Some(Stored::Git((sealed, moves))) => {
      entry.objects = sealed_record(state, (steps, &entry), (&mut **sealed, *moves))?;
    }
    Some(Stored::Imported((_, bytes)) | Stored::Pushed(bytes)) => {
      entry.objects = core::mem::take(bytes);
    }
    Some(Stored::Lfs(upload)) => {
      let available = state.store.admittable();
      entry.objects = crate::vcs_store::lfs_record::encode(&upload.oid, upload.bytes)
        .map_err(|_| AppendRefused::Entry(Refusal::BudgetExceeded { available }))?;
    }
    None => {}
  }
  // An import's or a Mercurial push's entry is recorded whatever it moves: its record is the repository's history
  // (A-687, A-680 part 2c); an upload's
  // though it moves no green: its record is the object (A-629 part 3).
  let changes_anything = imports
    || brings_a_record
    || uploads
    || !(entry.joined.is_empty()
      && entry.versions.is_empty()
      && entry.names.is_empty()
      && entry.state.is_empty());
  admit(state, &made, &entry, steps)?;
  if !changes_anything {
    return Ok(None);
  }
  // The store commits the push's objects, takes the import's index, or keeps the upload's LFS object, between the
  // guard and the apply (A-662, A-687, A-629 part 3), so a refusal here applies nothing.
  let committed = commit_stored(state, record.id, stored)?;
  Ok(Some(CommitReady {
    entry,
    made,
    stored: committed,
  }))
}

/// Commits the side-store payload of `stored` between the register's guard and the entry's apply.
fn commit_stored(
  state: &mut ShardState,
  repository: RepositoryId,
  stored: Option<&mut Stored<'_, '_>>,
) -> Result<CommittedStored, AppendRefused> {
  match stored {
    Some(Stored::Git((sealed, _))) => {
      let pending = crate::vcs_store::commit(state, sealed)
        .map_err(|refused| AppendRefused::Entry(crate::vcs_store::refusal_of(state, &refused)))?;
      Ok(CommittedStored {
        committed: true,
        pending_slots: Some(pending),
      })
    }
    Some(Stored::Imported((index, _))) => {
      crate::vcs_store::hg_import::place_imported(state, repository, index)
        .map_err(AppendRefused::Entry)?;
      Ok(CommittedStored {
        committed: true,
        pending_slots: None,
      })
    }
    // The landing puts its fork in the index's place once the entry is appended (A-680 part 2c).
    Some(Stored::Pushed(_)) | None => Ok(CommittedStored {
      committed: false,
      pending_slots: None,
    }),
    Some(Stored::Lfs(upload)) => {
      if let Err(refused) =
        crate::vcs_store::admit_lfs(state, repository, (&upload.oid, upload.bytes))
      {
        let refusal = crate::vcs_store::lfs_refusal_of(state, &refused);
        upload.refused = Some(refused);
        return Err(AppendRefused::Entry(refusal));
      }
      Ok(CommittedStored {
        committed: true,
        pending_slots: None,
      })
    }
  }
}

/// Reconciles side-store slot bindings and derived path maps strictly after [`apply_planned`]
/// returns: promotes staged `committed_slots` and advances path maps on `Ok`, or triggers
/// `vcs_store::rebuild` and discards rolled-back `SealedPush` slot state on `Err`.
fn finish_stored_after_apply(
  state: &mut ShardState,
  (repository, applied): (RepositoryId, &Result<Appended, AppendRefused>),
  mut stored: Option<Stored<'_, '_>>,
  committed: CommittedStored,
  moved: &[(DbVolumeId, u64)],
) {
  if applied.is_err() {
    if committed.committed {
      // The store is ahead of a log that refused the entry: made again from the log (A-662).
      crate::vcs_store::rebuild(state, repository);
      if let Some(Stored::Git((sealed, _))) = stored.as_mut() {
        sealed.discard_rolled_back_commit();
      }
    }
    return;
  }
  if let (Some(Stored::Git((sealed, _))), Some(pending)) =
    (stored.as_mut(), committed.pending_slots)
  {
    sealed.apply_committed_slots(state, pending);
  }
  // Each green the entry moved keeps its version's map of paths to git's files (A-664 part 3, `vcs_store::paths`).
  for &(green, version) in moved {
    crate::vcs_store::paths::advance_after_push(state, green, version);
  }
}

/// [`push_planned`]'s step.
fn landed_planned(
  state: &mut ShardState,
  record: &RepositoryRecord,
  (steps, parts): (&mut [Step], EntryParts),
  (held, ahead, prepared): (
    &mut Held,
    &[crate::held_ahead::HeldAhead],
    Option<&mut PreparedCreates>,
  ),
  mut stored: Option<Stored<'_, '_>>,
) -> Result<Appended, AppendRefused> {
  let mut prepared = prepared;
  let (mut adopted, mut created) =
    creates_made(state, steps, (held, ahead, prepared.as_deref_mut()))?;
  updates_taken(state, steps, (held, prepared), (&mut adopted, &mut created));
  let works = steps
    .iter()
    .zip(&adopted)
    .filter(|(step, adopted)| step.work().is_some() && !**adopted)
    .count();
  state.count_max(LANDING_STEP_WORKS, u64::try_from(works).unwrap_or(u64::MAX));
  if let Err(refused) = secure(state, (steps, &adopted), held) {
    restore_verdicts(steps, created);
    return Err(AppendRefused::Changes(refused));
  }
  let mut verdicts = match judge(state, (steps, &adopted), held) {
    Ok(verdicts) => verdicts,
    Err(refused) => {
      restore_verdicts(steps, created);
      return Err(AppendRefused::Changes(refused));
    }
  };
  for (verdict, made) in verdicts.iter_mut().zip(created.iter_mut()) {
    if let Some(made) = made.take() {
      *verdict = Some(made);
    }
  }
  let ready = match prepare_commit_entry(state, record, (steps, &verdicts), parts, stored.as_mut())
  {
    Ok(ready) => ready,
    Err(refused) => {
      restore_verdicts(steps, verdicts);
      return Err(refused);
    }
  };
  let Some(CommitReady {
    entry,
    made,
    stored: committed,
  }) = ready
  else {
    // Every work was sent before and nothing else changes: nothing is recorded, and what was secured is given back.
    settle_secured(state, held);
    return Ok(answer(steps, &verdicts));
  };
  let moved: Vec<(DbVolumeId, u64)> = entry
    .versions
    .iter()
    .map(|version| (version.green, version.version))
    .collect();
  let applied = apply_planned(state, (steps, verdicts), (entry, made), (held, ahead));
  finish_stored_after_apply(state, (record.id, &applied), stored, committed, &moved);
  applied
}

/// A git push's record for its entry (A-662): its moves resolved and admitted against the store as it is now, then the
/// record written; refused typed, the push keeping what it holds.
fn sealed_record(
  state: &mut ShardState,
  (steps, entry): (&[Step], &RepositoryEntry),
  (sealed, moves): (&mut crate::vcs_store::SealedPush, &[StoreMove]),
) -> Result<Vec<u8>, AppendRefused> {
  let resolved = resolve(state, (steps, entry), moves)?;
  if let Err(refused) = sealed.admit((&mut state.store, &mut state.vcs_stores), resolved) {
    return Err(AppendRefused::Entry(crate::vcs_store::refusal_of(
      state, &refused,
    )));
  }
  let recorded =
    sealed.record(crate::vcs_store::Lent::new(&mut state.store, &mut state.vcs_stores).stores);
  let (record, skipped) = recorded
    .map_err(|refused| AppendRefused::Entry(crate::vcs_store::refusal_of(state, &refused)))?;
  if skipped {
    state.count(crate::vcs_store::EMPTY_REPO_NAMES_SKIPS, 1);
  }
  Ok(record)
}

/// Each of a git push's store moves resolved (A-662): a green of the repository keyed by its id, a new branch's by the
/// green its step made, each with the version the entry leaves its green at (its entry's version, a new green's 0
/// when no work moves it, a deleted branch's head). A move naming no green of the push is refused `NotFound`.
fn resolve(
  state: &ShardState,
  (steps, entry): (&[Step], &RepositoryEntry),
  moves: &[StoreMove],
) -> Result<Vec<crate::vcs_store::record::RecordedMove>, AppendRefused> {
  let version_of = |green: DbVolumeId, otherwise: u64| {
    entry
      .versions
      .iter()
      .rev()
      .find(|version| version.green == green)
      .map_or(otherwise, |version| version.version)
  };
  moves
    .iter()
    .map(|(target, head)| {
      let (green, otherwise) = match target {
        crate::vcs_store::Target::Green(green) => (*green, state.db.partition().green_head(*green)),
        crate::vcs_store::Target::Created(name) => steps
          .iter()
          .find_map(|step| match step {
            Step::Create {
              name: made, record, ..
            } if made == name => Some((record.id, 0)),
            _ => None,
          })
          .ok_or(AppendRefused::Entry(Refusal::NotFound))?,
      };
      Ok((
        crate::vcs_store::green_key(green),
        version_of(green, otherwise),
        *head,
      ))
    })
    .collect()
}

/// The push once judged and its store committed: the verdicts committed, then the new greens' records and the entry
/// recorded as one log record, and each version's merge record enqueued.
fn apply_planned(
  state: &mut ShardState,
  (steps, verdicts): (&mut [Step], Vec<Option<Verdict>>),
  (entry, made): (RepositoryEntry, Vec<VolumeRecord>),
  (held, ahead): (&mut Held, &[crate::held_ahead::HeldAhead]),
) -> Result<Appended, AppendRefused> {
  let increments = match hold_increments(state, (steps, &verdicts), ahead) {
    Ok(increments) => increments,
    Err(refused) => {
      restore_verdicts(steps, verdicts);
      // `hold_increments` gave back every increment, the prepared creates' among them.
      held.increments.clear();
      return Err(refused);
    }
  };
  // A prepared create's chain entry was encoded with it, ahead of this step.
  let mut verdicts = verdicts;
  let mut encoded: Vec<Option<Vec<u8>>> = verdicts
    .iter_mut()
    .map(|verdict| match verdict {
      Some(Verdict::Committed { entry, .. }) => Some(core::mem::take(entry)),
      _ => None,
    })
    .collect();
  let committed = match commit(state, steps, verdicts) {
    Ok(committed) => committed,
    Err(refused) => {
      release_increments(state, steps, increments);
      held.increments.clear();
      return Err(refused);
    }
  };
  let entry = recorded_entry(state, entry, (steps, &mut encoded), &committed, &increments);
  let versions_bytes = entry.versions.iter().fold(0u64, |total, version| {
    total.saturating_add(u64::try_from(version.entry.len()).unwrap_or(u64::MAX))
  });
  state.count_max(ENTRY_VERSIONS_BYTES_MOST, versions_bytes);
  let mut ops: Vec<Op> = made
    .into_iter()
    .map(|record| Op::VolumeCreated { record })
    .collect();
  ops.push(Op::RepositoryAdvanced { entry });
  if let Err(refusal) = crate::verbs::publish_held_increments(state) {
    release_increments(state, steps, increments);
    held.increments.clear();
    return Err(AppendRefused::Entry(refusal));
  }
  record_all(state, ops)?;
  // Recorded: the new greens are the repository's now, and nothing is given back.
  held.made.clear();
  held.increments.clear();
  after(state, steps, &committed, held);
  Ok(answer_committed(steps, &committed, true))
}

/// Makes each new branch's member in memory (`Lineage::branch`), nothing recorded.
fn make(state: &mut ShardState, steps: &[Step], held: &mut Held) -> Result<(), Vec<ChangeRefused>> {
  let budget = crate::merge_service::rejected_cache_budget(state);
  for (index, step) in steps.iter().enumerate() {
    let Step::Create {
      from,
      version,
      record,
      ..
    } = step
    else {
      continue;
    };
    if state.greens.branch(from, *version, record.id).is_err() {
      return Err(vec![ChangeRefused {
        index,
        why: ChangeRefusal::Refused(Refusal::ContentUnavailable),
      }]);
    }
    held.made.push(record.id);
    if let Some(mut engine) = state.greens.get_mut(&record.id) {
      engine.set_rejected_budget(budget);
    }
    // A deferred create's green owes its push from here (P2): its content stays `from`'s at `version`.
    if let Step::Create {
      deferred: Some(push),
      ..
    } = step
      && state.greens.defer(&record.id, push.clone()).is_none()
    {
      return Err(vec![ChangeRefused {
        index,
        why: ChangeRefusal::Refused(Refusal::ContentUnavailable),
      }]);
    }
  }
  Ok(())
}

/// Secures each work's retention on its green before the verdict (A-16), folding first to leave it room.
fn secure(
  state: &mut ShardState,
  (steps, adopted): (&[Step], &[bool]),
  held: &mut Held,
) -> Result<(), Vec<ChangeRefused>> {
  let mut refused = Vec::new();
  for (index, step) in steps.iter().enumerate() {
    // A prepared create's work was secured ahead of this step ([`prepare_create`]).
    if adopted.get(index).copied().unwrap_or(false) {
      continue;
    }
    let Some((green, work)) = step.work() else {
      continue;
    };
    if let Err(why) = secure_one(state, (green, work), held) {
      refused.push(ChangeRefused { index, why });
    }
  }
  if refused.is_empty() {
    Ok(())
  } else {
    Err(refused)
  }
}

/// One work's retention secured on `green` ([`secure`]), what it secured noted in `held`; refused by kind.
fn secure_one(
  state: &mut ShardState,
  (green, work): (DbVolumeId, &Increment),
  held: &mut Held,
) -> Result<(), ChangeRefusal> {
  let reserved = state
    .greens
    .get(&green)
    .map(|engine| {
      engine
        .history_reservation(work)
        .saturating_add(engine.changes_reservation(work))
    })
    .ok_or(ChangeRefusal::Refused(Refusal::ContentUnavailable))?;
  let secured = u64::try_from(reserved).unwrap_or(u64::MAX);
  let room = usize::try_from(secured).unwrap_or(usize::MAX);
  crate::merge_service::settle_green_retention_leaving(state, green, room)
    .and_then(|()| crate::merge_service::secure_green_retention(state, green, secured))
    .map_err(|available| ChangeRefusal::Refused(Refusal::BudgetExceeded { available }))?;
  held.secured.push((green, None));
  Ok(())
}

/// A work's held verdict: accepted and held, or accepted before as a version.
enum Verdict {
  /// Accepted, held until the commit.
  Held(Box<Judged>),
  /// Accepted before as this version.
  Before(u64),
  /// Accepted and committed into a new green ahead of the entry ([`prepare_create`]): the version it made, what its
  /// commit applied, its increment held, which the entry names, and its chain entry, encoded as the step would encode it
  /// ([`chain_entry_of`]).
  Committed {
    /// The version made.
    version: u64,
    /// What the commit applied.
    applied: Vec<slates_merge::chain_entry::Applied>,
    /// Its increment, held.
    increment: crate::merge_service::HeldIncrement,
    /// Its chain entry.
    entry: Vec<u8>,
  },
}

/// Counter: the files a push's works named for the objects the content store holds whole rather than carried (A-887,
/// `slates_merge::push::Reads::named`): the files whose bytes the green keeps by name, not as a second copy.
/// Format: a counter name in the status report.
pub(crate) const FILES_NAMED: &str = "repository.push.files_named";

/// Counter: the bytes of named runs (A-760) a work still held once an accepted verdict was taken: a verdict that cloned
/// them rather than took them (`Green::judge` against `Green::judge_named`), a copy of every named text a push brings.
/// Format: a counter name in the status report.
pub(crate) const READ_CLONED_BYTES: &str = "repository.push.read_cloned_bytes";

/// `work`'s verdict on `green` (`Green::judge_named`), judged again once lent from the content plane every named text
/// its first judge read unlent (A-760 (b) 4d: a copied or spliced base held by name alone), let go once committed
/// ([`commit`]). A text the plane cannot give now leaves the first refusal; one read unlent again is counted, a bug.
fn judged_lent(
  state: &mut ShardState,
  green: DbVolumeId,
  work: &mut Increment,
) -> Option<Judgment> {
  use crate::vcs_store::name_holds;
  let base_unlent = |judgment: &Judgment, work: &Increment| {
    matches!(judgment, Judgment::ContentUnread { identity }
      if !work.named.runs.iter().any(|run| run.identity == *identity))
  };
  let first = state.greens.get_mut(&green)?.judge_named(work);
  if !base_unlent(&first, work) {
    return Some(first);
  }
  let wanted = state.greens.get_mut(&green)?.unlent_reads(work);
  let head = state.greens.get(&green)?.head();
  if name_holds::lend_from_plane(
    state,
    &name_holds::ReadIn::verdict(green, head, work),
    &wanted,
  )
  .is_err()
  {
    return Some(first);
  }
  state.count(name_holds::NAME_LENT_VERDICTS, 1);
  let again = state.greens.get_mut(&green)?.judge_named(work);
  if base_unlent(&again, work) {
    state.count(name_holds::NAME_LEND_MISSED, 1);
  }
  Some(again)
}

/// Each work's verdict, held (`Green::judge_named`: a work naming its content gives its read runs' buffers to the
/// verdict, which the commit makes its files with no copy, A-760), in the order of the steps (none for a step with no
/// work); or every work refused. Before, `Green::judge` cloned every read buffer into the verdict (goal 93, main
/// 01a20182's ruling of 2026-11-22 ~11:50).
fn judge(
  state: &mut ShardState,
  (steps, adopted): (&mut [Step], &[bool]),
  held: &mut Held,
) -> Result<Vec<Option<Verdict>>, Vec<ChangeRefused>> {
  let mut verdicts = Vec::new();
  let mut refused = Vec::new();
  for (index, step) in steps.iter_mut().enumerate() {
    // A prepared create's verdict was judged and committed ahead of this step ([`prepare_create`]).
    if adopted.get(index).copied().unwrap_or(false) {
      verdicts.push(None);
      continue;
    }
    let Some((green, work)) = step.work_mut() else {
      verdicts.push(None);
      continue;
    };
    match judge_one(state, (green, work), held) {
      Ok(verdict) => verdicts.push(Some(verdict)),
      Err(why) => {
        verdicts.push(None);
        refused.push(ChangeRefused { index, why });
      }
    }
  }
  if refused.is_empty() {
    Ok(verdicts)
  } else {
    restore_verdicts(steps, verdicts);
    Err(refused)
  }
}

/// One work's verdict on `green` ([`judge`]): held, or accepted before; refused by kind, a conflict's work noted in
/// `held`'s secured entry for its green, so its settle drops the rejected result if it cannot be held.
fn judge_one(
  state: &mut ShardState,
  (green, work): (DbVolumeId, &mut Increment),
  held: &mut Held,
) -> Result<Verdict, ChangeRefusal> {
  // A work naming its files' objects (A-887) reads them from the content store first: a clone of it, as each step's
  // is, carries no run's bytes (`slates_merge::named::Read`).
  if crate::repository::svn_commit::read_named(state, work).is_err() {
    return Err(ChangeRefusal::Refused(Refusal::ContentUnavailable));
  }
  let judgment = judged_lent(state, green, work);
  // An accepted verdict takes the runs' buffers: any the work still holds were cloned. A refused one takes none, and
  // they go with the work.
  let kept = (0..work.named.runs.len())
    .filter_map(|at| work.read_run(at))
    .fold(0u64, |total, run| {
      total.saturating_add(u64::try_from(run.len()).unwrap_or(u64::MAX))
    });
  if kept > 0 && matches!(judgment, Some(Judgment::Accepted(_))) {
    state.count(READ_CLONED_BYTES, kept);
  }
  Err(match judgment {
    Some(Judgment::Accepted(judged)) => return Ok(Verdict::Held(Box::new(judged))),
    Some(Judgment::AcceptedBefore { version }) => return Ok(Verdict::Before(version)),
    Some(Judgment::Conflict { windows }) => {
      if let Some(secured) = held.secured.iter_mut().find(|(at, _)| *at == green) {
        secured.1 = Some(work.id);
      }
      ChangeRefusal::Conflict { windows }
    }
    Some(Judgment::BaseUnavailable { base, .. }) => ChangeRefusal::Refused(Refusal::UnknownBase {
      green: to_wire_volume(green),
      version: base,
    }),
    Some(Judgment::CopyRefused { path, case }) => {
      ChangeRefusal::Refused(crate::verbs::copy_refused(path, case))
    }
    Some(Judgment::ContentUnread { .. }) | None => {
      ChangeRefusal::Refused(Refusal::ContentUnavailable)
    }
  })
}

/// The entry the push records: the deletes' checks then `parts`'; the new members; each held verdict's version, the one
/// after the head its verdict was held at (the position the push read, A-642), its chain entry as large as one for its
/// work can be (the real one is made once the verdict commits, A-257); the deletes' retires, the creates' binds, then
/// `parts`' names; `parts`' state.
fn entry(
  repository: RepositoryId,
  (steps, verdicts): (&[Step], &[Option<Verdict>]),
  parts: EntryParts,
) -> RepositoryEntry {
  let mut entry = RepositoryEntry {
    repository,
    ..RepositoryEntry::default()
  };
  for step in steps {
    match step {
      Step::Delete {
        name,
        green,
        version,
      } => {
        entry.checks.push(RepositoryCheck::Head {
          green: *green,
          version: *version,
        });
        entry.names.push(NameChange::Retire { name: name.clone() });
      }
      Step::Create {
        from,
        version,
        record,
        ..
      } => entry.joined.push(MemberRecord {
        repository,
        green: record.id,
        origin: MemberOrigin::Branch {
          from: *from,
          version: *version,
        },
      }),
      Step::Update { .. } => {}
      // The register's guard holds the green at its push's base, as a delete's holds the version the client saw.
      Step::Defer { green, push } => entry.checks.push(RepositoryCheck::Head {
        green: *green,
        version: push.push().base_version,
      }),
    }
  }
  for (step, verdict) in steps.iter().zip(verdicts) {
    let made = match verdict {
      Some(Verdict::Held(judged)) => Some(judged.at().saturating_add(1)),
      Some(Verdict::Committed { version, .. }) => Some(*version),
      _ => None,
    };
    if let (Some((green, work)), Some(version)) = (step.work(), made) {
      let bound = slates_merge::chain_entry::entry_bound(work);
      entry.versions.push(GreenVersion {
        green,
        version,
        entry: vec![0; bound],
      });
    }
    // A deferred create's version 1, and a deferred update's next version, is its push's record (P2): judged by the
    // register at the record's own length.
    if let Some((green, push)) = owed(step) {
      entry.versions.push(GreenVersion {
        green,
        version: push.version(),
        entry: vec![0; push.encode().len()],
      });
    }
  }
  for step in steps {
    if let Step::Create { name, record, .. } = step {
      entry.names.push(NameChange::Bind {
        name: name.clone(),
        green: record.id,
      });
    }
  }
  entry.checks.extend(parts.checks);
  entry.names.extend(parts.names);
  entry.state = parts.state;
  entry.objects = parts.objects;
  entry
}

/// Counter: a green checkpointed inside an append's own step, its entry meeting the chains at their cap (A-238): each a
/// whole fold of the green's identity in the step that appends (the git/git push's watchdog kill, 2026-11-21: about a
/// thousand members folded in one step, 1,142 ms). Format: a counter name.
pub(crate) const APPEND_CHECKPOINTED: &str = "repository.push.append_checkpointed";

/// The entry judged whole by the register's guard, the new greens counted held, before anything is applied; a chain
/// past the merge budget is checkpointed at each green's floor first and judged again (A-238, as a submit's admission):
/// each green the entry updates, and every other member of its repository (A-753: an entry that only makes branches
/// updates none, and the room its new greens need is held by the chains of the repository's other branches).
fn admit(
  state: &mut ShardState,
  made: &[VolumeRecord],
  entry: &RepositoryEntry,
  steps: &[Step],
) -> Result<(), AppendRefused> {
  let first = state.db.partition().check_creating(made, entry);
  if let Err(slates_db::DbError::Capacity {
    table: "green_chains",
  }) = first
  {
    let members: Vec<DbVolumeId> = state
      .db
      .partition()
      .repositories()
      .members_of(entry.repository)
      .map(|member| member.green)
      .collect();
    let updated = steps.iter().filter_map(|step| match step {
      Step::Update { green, .. } => Some(*green),
      _ => None,
    });
    let folded: std::collections::BTreeSet<DbVolumeId> = updated.chain(members).collect();
    for green in folded {
      // Counted: each a fold run inside the append's own step, which a push's judge makes room for in its turns before
      // (`git_push`'s chains' room, A-238 moved off the append's step), so for a push this counts what its turns left.
      state.count(APPEND_CHECKPOINTED, 1);
      crate::merge_service::checkpoint_green_when(
        state,
        green,
        crate::merge_service::Doubling::Now,
      );
    }
  } else {
    return first.map_err(|error| AppendRefused::Entry(refusal_of_db(&error)));
  }
  state
    .db
    .partition()
    .check_creating(made, entry)
    .map_err(|error| AppendRefused::Entry(refusal_of_db(&error)))
}

/// What a step's commit made: the version, and what its chain entry records of it.
type Committed = Vec<Option<(u64, Vec<slates_merge::chain_entry::Applied>, bool)>>;

/// Whether every held verdict and deferred update still matches its green's live head.
fn commit_heads_stand(state: &ShardState, steps: &[Step], verdicts: &[Option<Verdict>]) -> bool {
  for (step, verdict) in steps.iter().zip(verdicts) {
    if let (Some((green, _)), Some(Verdict::Held(judged))) = (step.work(), verdict)
      && state.greens.get(&green).map(|engine| engine.head()) != Some(judged.at())
    {
      return false;
    }
    // A deferred update's green still at its push's base, owing nothing: confirmed before anything commits.
    if let Step::Defer { green, push } = step
      && state.greens.get(green).map(|engine| engine.head()) != Some(push.push().base_version)
    {
      return false;
    }
  }
  true
}

/// Commits every held verdict (`Green::commit_judged`), each at the head it was judged at, which nothing moved since:
/// every held verdict's head is confirmed before the first commits, so the commits happen all or none.
fn commit(
  state: &mut ShardState,
  steps: &mut [Step],
  verdicts: Vec<Option<Verdict>>,
) -> Result<Committed, AppendRefused> {
  if !commit_heads_stand(state, steps, &verdicts) {
    state.count(PUSH_COMMIT_REFUSED, 1);
    restore_verdicts(steps, verdicts);
    return Err(AppendRefused::Entry(Refusal::ContentUnavailable));
  }
  let mut committed = Vec::new();
  for (step, verdict) in steps.iter().zip(verdicts) {
    let made = match (step.work(), verdict) {
      (Some((green, _)), Some(Verdict::Held(judged))) => {
        // The named texts its commit reads lent it first (A-760 (b) 4d), let go after.
        let done = crate::vcs_store::name_holds::commit_judged_lent(state, green, *judged);
        match done {
          Some((version, applied)) => Some((version, applied, false)),
          // Confirmed above in this same step; counted should it ever be met.
          _ => {
            state.count(PUSH_COMMIT_REFUSED, 1);
            None
          }
        }
      }
      (_, Some(Verdict::Before(version))) => Some((version, Vec::new(), true)),
      // Committed into its new green ahead of this step by its prepared create.
      (
        _,
        Some(Verdict::Committed {
          version, applied, ..
        }),
      ) => Some((version, applied, false)),
      // The deferred update's green owes its push from here (P2), its content its head's until first reached.
      _ => match step {
        Step::Defer { green, push } => match state.greens.defer(green, push.clone()) {
          Some(version) => {
            state.count(UPDATES_DEFERRED, 1);
            Some((version, Vec::new(), false))
          }
          None => {
            state.count(PUSH_COMMIT_REFUSED, 1);
            None
          }
        },
        _ => None,
      },
    };
    committed.push(made);
  }
  Ok(committed)
}

/// Each held verdict's increment held in the content store, where its chain entry names it (chain entry format 6, as
/// `verbs::submit` holds a submit's), before any verdict commits: refused typed at the shard's room with what it held
/// given back. In the order of the steps, none for a step with no held verdict.
fn hold_increments(
  state: &mut ShardState,
  (steps, verdicts): (&[Step], &[Option<Verdict>]),
  ahead: &[crate::held_ahead::HeldAhead],
) -> Result<Vec<Option<crate::merge_service::HeldIncrement>>, AppendRefused> {
  let mut increments = Vec::new();
  for (step, verdict) in steps.iter().zip(verdicts) {
    let held = match (step.work(), verdict) {
      (Some((green, work)), Some(Verdict::Held(judged))) => {
        let version = judged.at().saturating_add(1);
        match hold_increment(state, (green, version), work, ahead) {
          Ok(held) => Some(held),
          Err(refusal) => {
            release_increments(state, steps, increments);
            return Err(AppendRefused::Entry(refusal));
          }
        }
      }
      // Held already by its prepared create, ahead of this step.
      (_, Some(Verdict::Committed { increment, .. })) => Some(*increment),
      _ => None,
    };
    increments.push(held);
  }
  Ok(increments)
}

/// `work`'s increment held as `green`'s `version`'s inputs: named where it was held ahead of this step and the content
/// store still holds it (`crate::held_ahead`, nothing copied or hashed), else held whole now.
fn hold_increment(
  state: &mut ShardState,
  (green, version): (DbVolumeId, u64),
  work: &Increment,
  ahead: &[crate::held_ahead::HeldAhead],
) -> Result<crate::merge_service::HeldIncrement, Refusal> {
  let named = crate::held_ahead::held_for(ahead, green, &work.id).filter(|held| {
    state.held_content.holds_manifest(
      slates_db::register::ObjectId(green.bytes),
      &held.inputs.identity,
    )
  });
  match named {
    Some(held) => {
      state.count(crate::held_ahead::AHEAD_NAMED, 1);
      Ok(crate::merge_service::HeldIncrement {
        inputs: held.inputs,
        fresh: held.fresh,
      })
    }
    None => crate::merge_service::hold_increment(state, green, version, &work.encode()),
  }
}

/// Gives back what [`hold_increments`] stored, for a push that records nothing.
fn release_increments(
  state: &mut ShardState,
  steps: &[Step],
  increments: Vec<Option<crate::merge_service::HeldIncrement>>,
) {
  for (step, held) in steps.iter().zip(increments) {
    if let (Some((green, _)), Some(held)) = (step.work(), held) {
      crate::merge_service::release_refused_increment(state, green, held);
    }
  }
}

/// The entry with each version's real chain entry: the increment by where the content store holds it, what its verdict
/// resolved it to, and, where the version's record goes to holders, the head's identity for a replay to compare (as
/// `verbs::record_accepted` records a submit's).
fn recorded_entry(
  state: &mut ShardState,
  mut entry: RepositoryEntry,
  (steps, encoded): (&[Step], &mut [Option<Vec<u8>>]),
  committed: &Committed,
  increments: &[Option<crate::merge_service::HeldIncrement>],
) -> RepositoryEntry {
  let mut versions = Vec::new();
  for (((step, made), held), encoded) in steps
    .iter()
    .zip(committed)
    .zip(increments)
    .zip(encoded.iter_mut())
  {
    let (Some((green, work)), Some((version, applied, false)), Some(held)) =
      (step.work(), made, held)
    else {
      continue;
    };
    let bytes = match encoded.take() {
      Some(bytes) => bytes,
      None => chain_entry_of(state, (green, work), applied, held.inputs),
    };
    versions.push(GreenVersion {
      green,
      version: *version,
      entry: bytes,
    });
  }
  // Each deferred create's version 1 and deferred update's next version: its push's record, never a built work (P2).
  for (green, push) in steps.iter().filter_map(owed) {
    versions.push(GreenVersion {
      green,
      version: push.version(),
      entry: push.encode(),
    });
  }
  entry.versions = versions;
  entry
}

/// The chain entry of `green`'s version made by `work`, which `applied` (chain entry format 6: its inputs held as
/// `inputs`), naming the green's head's identity where its record goes to holders.
fn chain_entry_of(
  state: &mut ShardState,
  (green, work): (DbVolumeId, &Increment),
  applied: &[slates_merge::chain_entry::Applied],
  inputs: slates_merge::chain_entry::Inputs,
) -> Vec<u8> {
  let identity = crate::merge_service::record_goes_to_holders(state, green)
    .then(|| {
      state
        .greens
        .get_mut(&green)
        .map(|mut engine| engine.head_identity())
    })
    .flatten();
  slates_merge::chain_entry::encode(inputs, work, applied, None, identity, None)
}

/// Records `ops` as one log record: in the caller's transaction when one is open, else in one of the push's own, closed
/// whatever it met, as a verb's is (`verbs::run_recorded`), and a refused publication's in-memory effects reconciled
/// with what the log holds (`verbs::reconcile_unpublished_effects`). Each op was judged whole beforehand
/// (`Partition::check_creating`), so none is refused here; one that is, is counted.
/// Gauge: the most bytes a register op's identity hashed when its state-log records were stamped
/// (`slates_db::partition::Partition::sealed_bytes`, A-920 13c), the shard's largest so far: a chain entry stands in as
/// its 32-byte digest, so it is bounded by the op's versions, never by the paths a version records. Format: a counter
/// name in the status report, its largest value.
pub(crate) const SEALED_BYTES_MOST: &str = "repository.push.sealed_bytes_most";

fn record_all(state: &mut ShardState, ops: Vec<Op>) -> Result<(), AppendRefused> {
  let now = state.clock.monotonic_ns();
  let own = !state.db.in_transaction();
  if own {
    state.db.begin();
  }
  let mut recorded = Ok(());
  for op in ops {
    // Moved into the record, never copied: the entry carries the push's or revision's objects (A-742).
    if let Err(error) = state.db.mutate_owned(&mut state.segment, op, now) {
      state.count(PUSH_COMMIT_REFUSED, 1);
      recorded = Err(AppendRefused::Entry(refusal_of_db(&error)));
      break;
    }
    // What the op's identity hashed, the most kept: bounded by its versions' count, never a revision's width (A-920
    // 13c: a 9,000-path revision's 431 KB entry hashed whole before).
    let sealed = u64::try_from(state.db.partition().sealed_bytes()).unwrap_or(u64::MAX);
    let most = state.refusals.entry(SEALED_BYTES_MOST).or_insert(0);
    *most = (*most).max(sealed);
  }
  if own && let Err(error) = state.db.commit(&mut state.segment) {
    crate::verbs::reconcile_unpublished_effects(state);
    return Err(AppendRefused::Entry(refusal_of_db(&error)));
  }
  recorded
}

/// After the record: each version's merge record enqueued for its holders (version 0 first for a new green, as a new
/// branch's is), each green's retention trued up to what it retained.
fn after(state: &mut ShardState, steps: &[Step], committed: &Committed, held: &mut Held) {
  for (step, made) in steps.iter().zip(committed) {
    if let Step::Create { record, .. } = step {
      crate::merge_service::enqueue_record(
        state,
        record.id,
        0,
        [0u8; 32],
        0,
        Vec::new(),
        (None, None),
      );
    }
    if let (Some((green, work)), Some((version, _, false))) = (step.work(), made) {
      crate::merge_service::enqueue_record(
        state,
        green,
        *version,
        work.id,
        work.base,
        work.evidence.clone(),
        (None, None),
      );
    }
    // A deferred create's version 1 and a deferred update's next version go to holders as any version does (P2, R8):
    // its push's record is its inputs, which a holder defers its replica by, so a takeover adopts a green that owes the
    // same push.
    if let Some((green, push)) = owed(step) {
      let pushed = push.push();
      crate::merge_service::enqueue_record(
        state,
        green,
        push.version(),
        pushed.name,
        pushed.base_version,
        Vec::new(),
        (None, None),
      );
    }
  }
  settle_secured(state, held);
}

/// Trues each secured green's retention up to what it retained, and forgets it.
fn settle_secured(state: &mut ShardState, held: &mut Held) {
  for (green, _) in std::mem::take(&mut held.secured) {
    let _ = crate::merge_service::settle_green_retention(state, green);
  }
}

/// The answer of a push that recorded nothing: every work's version from before.
fn answer(steps: &[Step], verdicts: &[Option<Verdict>]) -> Appended {
  let committed: Committed = verdicts
    .iter()
    .map(|verdict| match verdict {
      Some(Verdict::Before(version)) => Some((*version, Vec::new(), true)),
      _ => None,
    })
    .collect();
  answer_committed(steps, &committed, false)
}

/// The answer, change by change.
fn answer_committed(steps: &[Step], committed: &Committed, recorded: bool) -> Appended {
  let changes = steps
    .iter()
    .zip(committed)
    .map(|(step, made)| match step {
      Step::Update { green, .. } => {
        let (version, before) = made
          .as_ref()
          .map_or((0, false), |(version, _, before)| (*version, *before));
        BranchAppended::Moved {
          green: *green,
          version,
          before,
        }
      }
      Step::Create {
        record, deferred, ..
      } => BranchAppended::Created {
        green: record.id,
        version: made.as_ref().map_or_else(
          || {
            deferred
              .as_ref()
              .map_or(0, slates_merge::push::DeferredPush::version)
          },
          |(version, ..)| *version,
        ),
      },
      Step::Delete { green, .. } => BranchAppended::Deleted { green: *green },
      Step::Defer { green, push } => BranchAppended::Moved {
        green: *green,
        version: push.version(),
        before: false,
      },
    })
    .collect();
  Appended { changes, recorded }
}
