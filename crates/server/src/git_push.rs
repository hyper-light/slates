//! git's push on its repository's owner shard (A-654 part 2; §4.17.1 "A push is a work" items 1 to 5 and "Policy";
//! §4.17.2 "A push" items 1 to 7, "Access", "Protected branches, in git's terms" and "Hooks, in git's terms"; A-620's
//! session, A-622's policy, A-635's append, A-638's views, A-642, A-644 and its part 2's check point, A-662's store):
//! the one driver both edges call, the HTTP site (A-625) and the SSH channel (A-651).
//!
//! **A step at a time.** [`ReceivePack::start`] makes one push's session for a principal and writes the advertisement
//! when the edge's transport opens with it (SSH; smart HTTP's `info/refs`, whose session then ends);
//! [`ReceivePack::input`] and [`ReceivePack::end`] hand it the client's bytes as they arrive, a thin pack's bases and
//! its checks read from the repository's index through A-638's view; `ReceivePack::answer_step` makes the pack's checks
//! a turn at a time (A-719: every object checked as git checks a push, then the connectivity walk, each turn the shard's
//! step quantum), decides the checked push and writes git's report to the edge's bytes, a step at a time while its
//! hooks run (A-665 part 3): [`Answering::Turned`] after each turn of the checks or of a hook's view's sealing, and
//! `Answering::Hook` for a hook the edge runs off the shard's step and hands back through `ReceivePack::hook_ran`
//! (`hooks`, Unix, where the hook driver runs). Each call is one step on the owner shard; between steps the driver holds only its push's sealed quarantine
//! and a hook's view, which a push dropped between them gives back, so an edge's task keeps the driver across its own
//! awaits. Every read of the store is lent the
//! room the shard can admit now (`vcs_store::with_room`), since A-614's store parses within its content store's room
//! and a settled store has none (A-662); the request, the pack and what reading and answering them builds are charged
//! to the room the edge gives the push, as each request on the HTTP site is (A-625).
//!
//! **What is advertised** (item 1). Each branch whose green holds a git head in the repository's store (A-662), by its
//! ref, in git's order: a namespace name `N` is the ref `refs/heads/N`, a name beginning `refs/` is the ref of that
//! name (a pushed tag `refs/tags/v1` is bound under that name), and a name beginning `refs/heads/` is no git ref, since
//! its ref is another name's; so names and refs map one to one. A green no push gave a git head (a new repository's
//! default branch, a branch the CLI made) is not advertised: git sees an unborn branch. A ref the pusher may not read
//! under the repository's policy (A-622's Read) is hidden as git's `receive.hideRefs` hides one: left out, and a
//! command naming it refused `deny updating a hidden ref`. The policy that hides is the one the push started under, as
//! git reads its configuration once a run.
//!
//! **Answering**, in this order:
//! 1. A git hook configured for the repository (`pre-receive`, `update`, `post-receive`) runs as git runs it, in a
//!    read-only view of the repository (A-665) shown at a path by the push's presenter (`hooks`' module docs):
//!    `pre-receive` once, its refusal answering every command `pre-receive hook declined`; `update` for each command
//!    the policy admits, its refusal answering that command `hook declined`; `post-receive` after the appends, only
//!    observing. Where nothing shows a view (the daemon's [`Unpresented`], until the view is served as a read-only
//!    attachment; or a platform with no hook driver), every command is refused `hook not run` with a line naming the
//!    hook, its quarantine given back: no ref moves that a configured hook was not asked about, and no hook is skipped
//!    without a word.
//! 2. The pushed objects were admitted to the repository's quarantine as the pack arrived (A-719 part 3, `intake`: the
//!    session reads the pack into it, so the push holds none of their bytes) and are sealed here (A-662's `GitPush`); a
//!    push whose every command the protocol's checks refused gives them back and seals none. A store that did not admit
//!    them (the shard's budget) refuses every command, `objects not admitted`, with why.
//! 3. Each command under the policy, through A-644 part 2's check point (`git_protect`): A-644's store answers how the
//!    change moves its ref and so the right it needs (Submit for a create or a fast-forward, Rewrite for a move that is
//!    no fast-forward, Delete for a delete), and A-622's `admit` judges that right and, where a rule imposes them, the
//!    requirements on what the change brings (a linear history, commits a trusted key signed). A refusal is in git's
//!    words (`git_protect::declined`): `non-fast-forward` and `deletion prohibited` as git refuses them itself, every
//!    other as git answers an update hook refusing it. A change whose ref names no born green is judged against a key
//!    no green has, so a create brings every commit its head reaches, as A-644 judges one. The policy is asked before
//!    the work is built, as git's `update()` refuses before it runs its hook: the cheaper refusal first, where
//!    §4.17.2's item 6 lists the work first.
//! 4. Each command's verdict, A-654 part 1's `Verdicts` over the shard's greens ([`ShardGreens`]), the repository's
//!    index and the quarantine, each work built within the room the shard can admit now.
//! 5. The append: each accepted command's entry made A-635's change and A-662's store move and appended through
//!    `push_sealed`, one entry each without `atomic`, all as one entry under it, each green first held to the position
//!    its verdict read (compare and swap, below). A refusal is git's `failed to update ref` (`atomic transaction
//!    failed` under `atomic`): a ref that moved for a conflict, a green moved, or a name taken or gone since the push
//!    read it; the append's own reason, in slates' words, for anything else.
//! 6. The report, in git's words (A-620's writer); then the sealed push is given back, holding only what no append
//!    committed.
//!
//! **A ref's base is its green's head.** A command's old value names a version only when it is the head of the newest
//! of the store's versions of its green and that version is the green's head now. A push that read an older version, or
//! a green that moved without git (a submit), is a ref that moved until A-664's server-made commits give every version
//! a commit, so that a work based on an older version can be composed and its result named. An annotated tag's tree is
//! that of the commit or tree it names.
//!
//! **A create** is made at the version of the member whose head its first parent is, where it can still be branched
//! from (the default branch's first, then the members as they joined), else at the default branch's newest version
//! (A-654 part 1), and appended as A-635's new branch made at that version, owing the push that moves it to the pushed
//! tree (P2, A-823: `BranchChange::CreateDeferred`, made when first reached through `crate::green_ready`). While the
//! default branch is unborn, a create's push is over an empty green, made from the default branch's green, which must be
//! empty at its version 0: the default branch itself owes the push as its next version (`BranchChange::UpdateDeferred`),
//! any other ref is a new branch made at that empty version. A default branch that holds files no git commit names
//! refuses it, typed: its commit is A-664's. One whose green this node has not recovered (`ShardState::unrecovered`)
//! refuses it naming the green and its cause, and one whose green or store is not made here yet (an adoption still
//! materializing it) refuses it naming the green, to retry (A-927 part 1): neither is said to hold files. A command
//! reaches greens only through the door: one that owes its push is made first, the command waiting a turn at a time.
//!
//! **A push's name** (A-618: two submits of one push carry one name, and every work's identity begins with it) is
//! hashed from its repository and its commands, so a push sent again makes the same works, and A-635 answers each the
//! version it made before.
//!
//! **Tests** (`git_push/tests.rs`): six pushes stock git 2.50.1 made, each advertisement and answer held to the bytes
//! git's server wrote and each ref's green to the tree its commit names; the policy hiding a ref and refusing a delete
//! and a submission in git's words through the check point, and a configured hook that nothing shows a view for
//! refusing typed, each refusal recording nothing; `atomic` all or none, at the verdict and at the append, and a push
//! without it a ref at a time; and (Unix) the hooks run through a presenter that writes each view into a scratch
//! directory: a refusing `pre-receive` answered in git's words with nothing recorded, accepting hooks landing the push
//! with their words on band 2, `post-receive` reading the moved ref in its view after the append, and a refusing
//! `update` refusing its own command alone. A protected name's linear history and signed commits are A-644 part 2's own
//! tests (`git_protect/tests.rs`).
//!
//! **Called by** the HTTP site's receive-pack (`vcs_http::git`'s `receive`, A-654 part 3) and the SSH site's
//! (`vcs_ssh`'s `receive`, A-683), each lending the owner shard's state a step at a time through one seam
//! (`vcs_http::git`'s `ShardLender`). **Owed** (GAPS' §4.17 entry): a hook's view served as a read-only attachment, the
//! daemon's presenter, with the edges' signal of a client gone that ends a hook's run and the hooks' learned times
//! (A-665 part 3's remainder); a push based on an older version (A-664); a principal the policy allows who is not the
//! repository's owner, whom A-635's append refuses `Forbidden` until its owner check gives way to the policy; push
//! options; review requests (`refs/for/`); the new versions' pack fragments encoded off the answer's path (item 8); a
//! tag of a tag.

use core::convert::Infallible;
use core::task::Poll;
use slates_vfs::clock::Clock as _;
use std::collections::{BTreeMap, BTreeSet};

use slates_db::catalog::{
  HookConfig, Principal, RepositoryId, RepositoryRecord, VcsTool, VolumeId as DbVolumeId,
};
use slates_git::Admission;
use slates_git::object_name::{Kind, ObjectId};
use slates_git::objects::tag::Tag;
use slates_git::out::Out;
use slates_git::receive::works::{self, Entry, GreenRead, Unappended, Verdicts, Version};
use slates_git::receive::{
  self, Advertised, Checked, Command, Deciding, Declined, HiddenRefs, Judge, Pushed, Received,
  Reported, Repository as _, Request, Session, write_report,
};
use slates_git::refname;
use slates_git::store::hook_view::Quantum;
use slates_git::store::learn::Clock;
use slates_git::store::views::{IndexedObjects, PushedObjects};
use slates_git::store::{StagedBase, StagedPeeled};
use slates_ipc::protocol::{DatabaseRefusal, Refusal};
use slates_vcs::ContentStore;
use slates_vcs::Work;

use crate::git_protect::{StoreBrings, declined, right_of};
use crate::repository::push::{
  AppendRefused, BranchChange, ChangeRefusal, ChangeRefused, EntryParts, PreparedCreates,
  StoreMove, push_sealed_in_place,
};
use crate::signed_work::TrustedKey;
use crate::state::ShardState;
use crate::vcs_policy::{
  Asked, Brings, Compiled, Name, PushRefusal, Right, admit_compiled, admit_right,
};
use crate::vcs_store::{
  GitPush, GitRefused, GitStore, SealTurn, SealedPush, SealingPush, Target, green_key, with_room,
};
use crate::verbs::to_wire_volume;

#[cfg(unix)]
mod hooks;
pub(crate) mod intake;
mod parallel_write;
#[cfg(test)]
pub(crate) mod tests;
mod verify_pool;
pub(crate) mod words;

use verify_pool::{
  DeltaForestPool, FinishedBatch, GitVerifyPool, InflateEvent, PumpWait, RawInflatePump,
  TryInflateRecv, release_verified_group,
};

#[cfg(unix)]
pub(crate) use hooks::{HookAnswer, HookCall};
pub(crate) use parallel_write::{NumberedBeside, seal_helpers};

/// Format: the agent receive-pack advertises (`agent=`), the name upload-pack gives this server too (A-640).
const AGENT: &[u8] = slates_git::upload::AGENT.as_bytes();

/// Format: the BLAKE3 key-derivation context a push's name is hashed under, so it is never another hash's.
const PUSH_NAME_CONTEXT: &str = "slates 2026-11-19 git push name (A-654)";

/// Format: a branch's ref is this and its namespace name (module docs).
pub(crate) const HEADS: &str = "refs/heads/";

/// Format: every other ref a namespace name can be begins with this (git's `check_refname_format` for a pushed ref).
const REFS: &str = "refs/";

/// Slates' words: the reason every command of a push is given while a git hook is configured for
/// its repository and nothing here shows a hook's view (A-665 part 3), and the reason of the
/// commands a hook could not judge, its view not opened, sealed or shown.
pub(crate) const HOOK_NOT_RUN: &[u8] = b"hook not run";

/// Slates' words: the reason every command of a push is given while a git hook is configured for its repository and
/// this daemon holds no standing grant to show the hook its view under (A-645 (a): `--vcs-store`).
pub(crate) const ROOT_UNPUBLISHED: &[u8] = b"no standing grant to show a hook its view";

/// Slates' words: the reason every command of a push is given whose objects its repository's store did not admit (the
/// shard's budget, or an object the store refused).
pub(crate) const NOT_ADMITTED: &[u8] = b"objects not admitted";

/// Slates' words: why a create of a ref no namespace name holds is refused (a ref outside `refs/`, not UTF-8, or one
/// the mapping gives another name's place; module docs).
const NOT_A_NAME: &[u8] = b"ref name not held";

/// Slates' words: why a create made while the default branch is unborn is refused when that branch binds no green, or
/// one holding files no git commit names (A-664's to commit).
const NO_EMPTY_DEFAULT: &[u8] = b"the default branch holds files no commit names";

/// Why a push cannot go on, typed: the edge answers each in its transport's words. A command's own refusal is no
/// failure: the report answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushFailed {
  /// No repository of this id on this shard's partition.
  NotFound,
  /// The repository serves another tool.
  NotGit,
  /// Its git store is not held here: none was made, or a recovery could not make it again (`vcs_store`).
  NoStore,
  /// Its policy holds a rule git's matcher cannot read (A-622 part 2): refused, never judged without the rule.
  Policy(PushRefusal),
  /// receive-pack refused the exchange: a request git's protocol does not allow, or one past the push's room while the
  /// room was all the shard could admit.
  Exchange(receive::Refusal),
  /// The push needed more than its room where its room was its repository's share of the shard, other repositories'
  /// intakes under way (A-724 piece 3b, §4.17.5 "Admission and backpressure"): retryable once theirs end, so answered as
  /// such, naming the share.
  PastShare {
    /// What the push asked and what its room had left.
    past: slates_git::PastAdmission,
    /// The repository's share of the contested resource, in bytes.
    share: u64,
    /// What the repository held of it already.
    held: u64,
  },
  /// The push needed more than its room where its room was its partition's snapshot slot's room left (A-724 piece 8a):
  /// retryable once the slot is laid out larger at the next planned handoff, naming the room.
  PastSnapshot {
    /// What the push asked and what its room had left.
    past: slates_git::PastAdmission,
    /// The slot's room left when the push began.
    room: u64,
  },
  /// `answer` asked of a push not yet read whole and checked, or already answered.
  Unchecked,
  /// The push's objects were not homed in the region and landed on the node's changeset store (A-767 C5, part 2b), and
  /// where it fell short: nothing of it is in the register, so the push is refused whole, for its client's retry.
  Unlanded(Unlanded),
}

/// Where a push's homing and landing fell short ([`PushFailed::Unlanded`]; main 01a20182's gate 5, 2026-11-24: one
/// refusal named six conditions, so the log and the client could not tell which). The underlying refusal, where there
/// is one, is logged where it is met.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unlanded {
  /// The names the record would carry were not put in the repository's content store.
  NamesNotPut,
  /// A homing (the names' or the pack's) was asked and no edge took it by the turn after.
  HomingUntaken,
  /// The pack the staging put in the store was not held for the record.
  PackNotHeld,
  /// A homing came back short of `f + 1` homes in the region, or homed under another identity.
  HomedShort,
  /// The node holds no changeset store, or the repository's changeset count could not be taken.
  NoLanding,
  /// The changeset was asked and no edge took it by the turn after.
  LandingUntaken,
  /// The node's changeset store refused the changeset (busy, gone, or its write failed).
  StoreRefused,
  /// The shard's pushes in flight and the settles it owes the region were at their bound (`homes::settle_bound`), or
  /// its landings under way and the changesets it owes the store's forgetting at theirs ([`forget_bound`]).
  AttemptsAtBound,
}

/// Derived: number of concurrent pipeline buffers on a single-shard daemon (`in_flight` plus
/// `pending_batch`, with no remote shadow copies), keeping total bytes within `<= 1x` single-window.
const PIPELINE_BUFFERS: u64 = 2;

/// Derived: copies retained per remote in-flight credit (`1` primary batch plus `1` flat shadow
/// copy in the legacy budget formula tested by `w7_pipelined_credit_and_batch_target_formulas`).
#[cfg(test)]
const SHADOW_COPIES_PER_CREDIT: u64 = 2;

/// Derived: concurrent in-flight verification batches queued across worker cores (`1` executing +
/// `1` queued successor so workers never park idle while the owner shard settles the oldest
/// batch); bounded together with `pending_batch` under one `window_budget`.
const PIPELINE_IN_FLIGHT_CREDITS: usize = 2;

/// Derived: total in-flight pipeline bytes across all concurrent buffers never exceed half of
/// remaining admission (`admission.left() / 2`), leaving the other half for delta-application and
/// staging headroom.
const PIPELINE_ROOM_DIVISOR: u64 = 2;

/// Pure derivation of the concurrent in-flight credit limit from shard count: `1` on a single
/// shard (R8 degeneration) and [`PIPELINE_IN_FLIGHT_CREDITS`] when remote shards exist so remote
/// workers stay continuously fed across owner-shard settlement.
fn pipeline_in_flight_credits(shards: usize) -> usize {
  if shards > 1 {
    PIPELINE_IN_FLIGHT_CREDITS
  } else {
    1
  }
}

/// Pure derivation of total concurrent buffer equivalents within `single_window` for the legacy
/// shadow-copy credit formula verified by `git_push::tests`.
#[cfg(test)]
fn pipeline_total_buffers(shards: u64) -> u64 {
  if shards <= 1 {
    return PIPELINE_BUFFERS;
  }
  let credits = u64::try_from(pipeline_in_flight_credits(
    usize::try_from(shards).unwrap_or(usize::MAX),
  ))
  .unwrap_or(1);
  credits
    .saturating_mul(SHADOW_COPIES_PER_CREDIT)
    .saturating_add(1)
}

/// Pure derivation of the single-window byte budget across concurrent Git push pipeline buffers:
/// sized from one shard's measured throughput over `step_ceiling_ns` (`rate_batch`), floored at
/// one `window_bytes` per shard, and capped to `admission_left / PIPELINE_ROOM_DIVISOR` (floored
/// at one `window_bytes`).
fn compute_pipeline_window(
  rate_batch: u64,
  shards: u64,
  window_bytes: u64,
  admission_left: u64,
) -> u64 {
  let shards = shards.max(1);
  let window_bytes = window_bytes.max(1);
  let min_batch = window_bytes.saturating_mul(shards);
  let room_cap = admission_left
    .checked_div(PIPELINE_ROOM_DIVISOR)
    .unwrap_or(0);
  rate_batch.max(min_batch).min(room_cap.max(window_bytes))
}

/// Format: nanoseconds per second (SI definition).
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Derived: maximum single-tree delta work bytes allowed to run synchronously inline on Shard 0
/// without offloading to [`DeltaForestPool`]: sized from the machine's measured SHA-1/MD5 digest
/// throughput over [`crate::config::PROVISION_FLOOR_NS`] (50 µs, R9) and capped by `group_bytes`
/// so a single compressed+delta tree never stalls Shard 0 past the R9 floor while tiny
/// incremental pushes avoid worker wakeup overhead.
fn compute_inline_delta_bytes(svn_digest_bytes_per_second: u64, group_bytes: u64) -> u64 {
  let digest_floor = svn_digest_bytes_per_second
    .saturating_mul(crate::config::PROVISION_FLOOR_NS)
    .checked_div(NANOS_PER_SECOND)
    .unwrap_or(0);
  if digest_floor == 0 {
    return group_bytes.max(1);
  }
  digest_floor.min(group_bytes).max(1)
}

/// Pure derivation of the target byte size for one worker [`VerifyGroup`]: sized from one step
/// quantum ceiling at the machine's measured BLAKE3 throughput
/// (`archive_slice_bytes_within(STEP_QUANTUM_CEILING_NS)`) so each group completes within the
/// shard's latency bar while deduplicating adjacent trees on the worker, and capped at one shard's
/// share of a pipeline half (`single_window / (PIPELINE_BUFFERS * shards)`) so every remote shard
/// stays balanced even under tight admission or small single-window budgets.
fn compute_group_bytes(quantum_group: u64, single_window: u64, shards: u64) -> u64 {
  let shards = shards.max(1);
  let per_shard_half = single_window
    .checked_div(PIPELINE_BUFFERS.saturating_mul(shards))
    .unwrap_or(0)
    .max(1);
  quantum_group.min(per_shard_half).max(1)
}

/// Pure derivation of the per-batch target bytes for the multi-credit streaming pipeline (retained
/// for formula regression tests in `git_push::tests`).
#[cfg(test)]
fn compute_credit_batch_target(
  single_window: u64,
  group_bytes: u64,
  shards: u64,
  in_flight_total_bytes: u64,
  window_bytes: u64,
) -> u64 {
  let shards = shards.max(1);
  let window_bytes = window_bytes.max(1);
  let credits = u64::try_from(pipeline_in_flight_credits(
    usize::try_from(shards).unwrap_or(usize::MAX),
  ))
  .unwrap_or(1);
  let slots = credits.saturating_add(1);
  let buffers = pipeline_total_buffers(shards);
  let slot_cap = single_window.checked_div(buffers).unwrap_or(0).max(1);
  let floor = window_bytes.min(slot_cap).max(1);
  let balanced = group_bytes
    .max(1)
    .saturating_mul(shards)
    .saturating_mul(slots);
  let base = balanced.min(slot_cap).max(floor);
  if in_flight_total_bytes == 0 {
    return base.min(single_window.max(1));
  }
  let remaining = single_window.saturating_sub(in_flight_total_bytes);
  base.min(remaining).max(floor.min(remaining.max(1)))
}

/// Pure derivation of the per-batch byte target for the shadow-free streaming pipeline and
/// [`RawInflatePump`]: sizes each batch to `group_bytes * shards` so all verify workers start
/// crunching promptly after the first raw-inflate batch while capping each slot to
/// `single_window / (credits + 1)` so `credits` in-flight batches plus `pending_batch` stay within
/// `single_window` (R3).
fn compute_shadow_free_batch_target(
  single_window: u64,
  group_bytes: u64,
  shards: usize,
  in_flight_bytes: u64,
  window_bytes: u64,
) -> u64 {
  let shards_u64 = u64::try_from(shards.max(1)).unwrap_or(1);
  let window_bytes = window_bytes.max(1);
  let credits = u64::try_from(pipeline_in_flight_credits(shards)).unwrap_or(1);
  let slots = credits.saturating_add(1);
  let slot_cap = single_window.checked_div(slots).unwrap_or(0).max(1);
  let floor = window_bytes.min(slot_cap).max(1);
  let base = group_bytes
    .max(1)
    .saturating_mul(shards_u64)
    .min(slot_cap)
    .max(floor);
  if in_flight_bytes == 0 {
    return base.min(single_window.max(1));
  }
  let remaining = single_window.saturating_sub(in_flight_bytes);
  base.min(remaining).max(floor.min(remaining.max(1)))
}

/// Counter: pushed commits and tags judged in `Checking::turn` from pre-parsed `PushedMeta`
/// without re-inflating pack bytes. Format: a counter name.
pub(crate) const PUSH_CONNECT_META_JUDGED: &str = "git_push.connect_meta_judged";

/// Counter: unique deduplicated `(Kind, ObjectId)` tree targets verified in `Pass::TreeTargets`.
/// Format: a counter name.
pub(crate) const PUSH_CONNECT_TREE_TARGETS_VERIFIED: &str =
  "git_push.connect_tree_targets_verified";

/// Counter: pushed trees skipped in `Pass::States` after `Pass::TreeTargets` proved all tree
/// targets valid without re-inflating evicted trees. Format: a counter name.
pub(crate) const PUSH_CONNECT_TREES_SKIPPED: &str = "git_push.connect_trees_skipped";

/// Counter: [`VerifyGroup`]s verified on the owner shard — strictly zero while remote credits are
/// available or remote workers keep up, non-zero only on credit starvation (tail work-stealing
/// while blocked) or on a 1-shard daemon (R8 degenerate). Format: a counter name.
pub(crate) const PUSH_PIPELINE_ORIGIN_GROUPS: &str = "git_push.pipeline_origin_groups";

/// Counter: pipelined verification batches launched while at least one prior batch was still in
/// flight on remote shards (multi-credit overlap non-vacuity). Format: a counter name.
pub(crate) const PUSH_PIPELINE_CONCURRENT_BATCHES: &str = "git_push.pipeline_concurrent_batches";

/// Counter: owner-shard nanoseconds spent unpacking incoming body chunks. Format: a counter name.
pub(crate) const PUSH_PHASE_INPUT_NS: &str = "git_push.phase.input_ns";

/// Counter: wall nanoseconds spent draining/launching batches during body intake. Format: a counter name.
pub(crate) const PUSH_PHASE_INPUT_FLUSH_NS: &str = "git_push.phase.input_flush_ns";

/// Counter: wall nanoseconds spent draining final batches at pack end. Format: a counter name.
pub(crate) const PUSH_PHASE_END_FLUSH_NS: &str = "git_push.phase.end_flush_ns";

/// Counter: wall nanoseconds spent resolving waiting deltas after pack end. Format: a counter name.
pub(crate) const PUSH_PHASE_RESOLVE_NS: &str = "git_push.phase.resolve_ns";

/// Counter: owner-shard nanoseconds inside `resolve_deferred_on_shard`. Format: a counter name.
pub(crate) const PUSH_PHASE_RESOLVE_SHARD_NS: &str = "git_push.phase.resolve_shard_ns";

/// Counter: owner-shard nanoseconds spent in `check_turn` (connectivity walk). Format: a counter name.
pub(crate) const PUSH_PHASE_CHECK_NS: &str = "git_push.phase.check_ns";

/// Counter: owner-shard nanoseconds spent in `seal_turn` (`Repository::stage_turn`). Format: a counter name.
pub(crate) const PUSH_PHASE_SEAL_NS: &str = "git_push.phase.seal_ns";

/// Counter: owner-shard nanoseconds spent in `decision_turn` (verdicts, admits, appends). Format: a counter name.
pub(crate) const PUSH_PHASE_DECIDE_NS: &str = "git_push.phase.decide_ns";

/// Counter: wall nanoseconds spent in `Carry::HomePair`. Format: a counter name.
pub(crate) const PUSH_PHASE_HOMING_NS: &str = "git_push.phase.homing_ns";

/// Counter: wall nanoseconds spent in `Carry::Land`. Format: a counter name.
pub(crate) const PUSH_PHASE_LAND_NS: &str = "git_push.phase.land_ns";

/// Counter: owner-shard nanoseconds spent in `settle_on_shard`. Format: a counter name.
pub(crate) const PUSH_PHASE_SETTLE_NS: &str = "git_push.phase.settle_ns";

/// Counter: verification batches launched during `input_pipelined`. Format: a counter name.
pub(crate) const PUSH_PHASE_INPUT_BATCHES: &str = "git_push.phase.input_batches";

/// Counter: verification batches launched during `resolve_step_pipelined`. Format: a counter name.
pub(crate) const PUSH_PHASE_RESOLVE_BATCHES: &str = "git_push.phase.resolve_batches";

/// Counter: objects settled during deferred waiting-delta resolution. Format: a counter name.
pub(crate) const PUSH_PHASE_RESOLVE_OBJECTS: &str = "git_push.phase.resolve_objects";

/// Counter: total owner-shard nanoseconds spent inside `answer_step_paced` (including pacing
/// checks). Format: a counter name.
pub(crate) const PUSH_PHASE_ANSWER_PACED_NS: &str = "git_push.phase.answer_paced_ns";

/// Counter: batches eagerly settled non-blockingly before `input_deferred_on_shard`.
/// Format: a counter name.
pub(crate) const PUSH_PHASE_EAGER_SETTLES: &str = "git_push.phase.eager_settles";

/// Counter: batched DB transactions committed for accepted non-atomic Git push refs (non-vacuity:
/// `1` commit for `N > 1` non-atomic accepted refs when uncontended). Format: a counter name.
pub(crate) const NON_ATOMIC_BATCH_COMMITS: &str = "git_push.non_atomic_batch_commits";

/// Counter: accepted non-atomic Git push refs committed through the batched `push_sealed` path.
/// Format: a counter name.
pub(crate) const NON_ATOMIC_BATCH_REFS: &str = "git_push.non_atomic_batch_refs";

/// Counter: batched non-atomic commits that fell back to filtering or per-ref commits due to a
/// concurrent CAS/D/F race or per-green refusal. Format: a counter name.
pub(crate) const NON_ATOMIC_BATCH_FALLBACKS: &str = "git_push.non_atomic_batch_fallbacks";

/// Counter: verification groups and delta trees executed on parked `BulkPool` helpers.
/// Format: a counter name.
pub(crate) const PUSH_BULK_POOL_TASKS: &str = "git_push.bulk_pool_tasks";

/// Counter: peak distinct parked `BulkPool` helpers observed executing a push's compute wave.
/// Format: a counter name.
pub(crate) const PUSH_BULK_POOL_MAX_WORKERS: &str = "git_push.bulk_pool_max_workers";

/// Counter: pushes that offloaded raw packfile inflate onto a dedicated parked `BulkPool` helper.
/// Format: a counter name.
pub(crate) const PUSH_DEDICATED_INFLATE_USED: &str = "git_push.dedicated_inflate_used";

/// Counter: `OFS_DELTA` and `REF_DELTA` dependency trees resolved through [`DeltaForestPool`].
/// Format: a counter name.
pub(crate) const PUSH_PARALLEL_DELTA_TREES: &str = "git_push.parallel_delta_trees";

/// Counter: delta objects resolved across [`DeltaForestPool`] workers. Format: a counter name.
pub(crate) const PUSH_PARALLEL_DELTA_OBJECTS: &str = "git_push.parallel_delta_objects";

/// Counter: Pass 2A/2B delta roots served directly from [`WholeCompressedArena`] (`Compressed`)
/// without inflating on Shard 0. Format: a counter name.
pub(crate) const PUSH_COMPRESSED_ROOT_HITS: &str = "git_push.compressed_root_hits";

/// Counter: Pass 2A/2B delta roots that fell back to Shard-0 [`intake::Quarantined::content`]
/// (`Raw`) because the root was absent from [`WholeCompressedArena`] or `Compressed` exceeded
/// recoverable admission. Format: a counter name.
pub(crate) const PUSH_RAW_ROOT_FALLBACKS: &str = "git_push.raw_root_fallbacks";

/// How a verification batch is launched onto worker shards.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LaunchMode {
  /// Verified locally on the owner shard (1-shard R8 or sub-window tail).
  Local,
  /// Scattered to remote shards and drained synchronously before more unpacking (`has_shadow = false`).
  RemoteSync,
  /// Scattered asynchronously while unpacking continues; retains a bounded shadow copy so
  /// subsequent `OFS_DELTA` entries resolve inline instead of punting to `State::Waiting`.
  RemoteAsync,
}

/// Routing and pacing context snapshot read on the owner shard before launching a scatter batch.
pub(super) struct DispatchMeta {
  pub(super) origin: u16,
  pub(super) shards: Vec<u16>,
  pub(super) quantum_ns: u64,
  pub(super) quantum_slice_bytes: u64,
  pub(super) window_bytes: u64,
  pub(super) window_budget: u64,
  pub(super) group_bytes: u64,
  pub(super) format: slates_git::object_name::ObjectFormat,
  pub(super) room: u64,
}

/// Flat Admission-bounded arena retaining raw compressed zlib spans for `Whole` entries captured
/// during streaming raw inflate so Pass 2A `OFS_DELTA` workers inflate their own root bases in
/// parallel instead of inflating on Shard 0. Keyed by immutable pack byte offset (`u64`), yields
/// automatically on tight admission, and drops immediately after Pass 2A root attachment (R2, R3,
/// Banned #8).
#[derive(Default)]
struct WholeCompressedArena {
  /// Contiguous compressed zlib buffers moved verbatim from `RawBatch::compressed_wholes`.
  chunks: Vec<Vec<u8>>,
  /// Immutable `entry.offset -> (chunk_idx, byte_start, byte_len, uncompressed_len)`.
  index: std::collections::HashMap<u64, (usize, usize, usize, usize)>,
  /// Live `Admission` holds covering `self.chunks`.
  holds: Vec<slates_git::Hold>,
  /// Total compressed bytes currently retained.
  retained: u64,
  /// Derived ceiling (`initial_admission / (PIPELINE_ROOM_DIVISOR * PIPELINE_BUFFERS)`).
  budget: u64,
}

impl WholeCompressedArena {
  /// Sets the derived byte ceiling for compressed root capture.
  fn set_budget(&mut self, budget: u64) {
    self.budget = budget;
  }

  /// Whether any compressed root bytes are currently retained.
  fn is_empty(&self) -> bool {
    self.chunks.is_empty()
  }

  /// Total compressed root bytes currently held against push admission.
  fn held_bytes(&self) -> u64 {
    self.retained
  }

  /// Returns `(compressed_len, uncompressed_len)` if `root_offset` is retained in this arena,
  /// without charging push admission or copying bytes.
  fn root_sizes(&self, root_offset: u64) -> Option<(u64, u64)> {
    let &(_, _, span, size) = self.index.get(&root_offset)?;
    Some((
      u64::try_from(span).unwrap_or(u64::MAX),
      u64::try_from(size).unwrap_or(u64::MAX),
    ))
  }

  /// Appends one batch's `compressed_wholes` chunk if within `self.budget` and leaving at least
  /// `reserve` bytes of push `admission` headroom (zero memcpy of `bytes`).
  fn push_chunk(
    &mut self,
    bytes: Vec<u8>,
    entries: &[slates_git::unpack::RawEntry],
    admission: &mut Admission,
    reserve: u64,
  ) {
    if bytes.is_empty() {
      return;
    }
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if self.retained.saturating_add(len) > self.budget
      || admission.left() < len.saturating_add(reserve)
    {
      return;
    }
    let Ok(hold) = admission.hold(len) else {
      return;
    };
    let chunk_idx = self.chunks.len();
    self.chunks.push(bytes);
    self.holds.push(hold);
    self.retained = self.retained.saturating_add(len);
    for entry in entries {
      let (start, span) = entry.compressed_range;
      if span > 0 {
        self
          .index
          .insert(entry.offset, (chunk_idx, start, span, entry.payload.len()));
      }
    }
  }

  /// Returns an admission-charged owned compressed zlib payload for Pass 2A worker root inflation
  /// keyed by immutable `root_offset`, or `None` if not captured (or if charging/reservation fails
  /// so caller can fall back or drain active delta holds).
  fn take_charged_root(
    &self,
    root_offset: u64,
    admission: &mut Admission,
  ) -> Option<(slates_git::unpack::DeltaTreeRootBytes, slates_git::Hold)> {
    let &(chunk_idx, start, span, size) = self.index.get(&root_offset)?;
    let slice = self
      .chunks
      .get(chunk_idx)?
      .get(start..start.saturating_add(span))?;
    let charged = u64::try_from(span).unwrap_or(u64::MAX);
    let hold = admission.hold(charged).ok()?;
    let mut zlib = Vec::new();
    if zlib.try_reserve_exact(span).is_err() {
      admission.release(hold);
      return None;
    }
    zlib.extend_from_slice(slice);
    Some((
      slates_git::unpack::DeltaTreeRootBytes::Compressed { zlib, size },
      hold,
    ))
  }

  /// Releases all retained compressed root buffers and returns their holds to `admission`.
  fn clear(&mut self, admission: &mut Admission) {
    self.chunks.clear();
    self.index.clear();
    self.retained = 0;
    for hold in self.holds.drain(..) {
      admission.release(hold);
    }
  }
}

/// Outcome of one Pass 2B external-base extraction probe paired with any `IndexedObjects::refused()`
/// admission error observed during that probe.
struct OutsideProbe {
  extracted: Result<slates_git::unpack::OutsideExtract, (u64, slates_git::unpack::Refusal)>,
  indexed_refused: Option<slates_git::PastAdmission>,
}

/// Outcome of one owner-shard raw-entry ingestion slice inside [`ReceivePack::ingest_raw_batch`].
enum RawSliceStop {
  Done,
  DispatchWhole,
  TightOfs,
  ReclaimForEntry(u64),
  Failed,
}

/// How one turn of a push whose pack is being read beside the shard ended
/// ([`ReceivePack::inflate_turn`]).
pub(crate) enum InflateTurn<T> {
  /// What the pack had come to was taken: whether the push is now read whole and checked, as
  /// [`ReceivePack::input_pipelined`] answers.
  Taken(bool),
  /// The caller's own wait ended first, with this.
  Interrupted(T),
}

/// Result of the synchronous request-parsing and pack-bytes-keeping step on the owner shard.
enum RawInputStep {
  /// Delete-only push or empty probe already checked.
  Ready,
  /// More request header bytes needed (or pack already complete).
  More,
  /// Pack bytes start at `pack_start` within the caller's slice and were kept in quarantine.
  PackBytes { pack_start: usize },
}

/// One git push over one connection, on its repository's owner shard (module docs), its hooks'
/// views shown by its presenter `P` (A-665 part 3).
pub(crate) struct ReceivePack<P = Unpresented> {
  /// The repository.
  repository: RepositoryId,
  /// Who pushes.
  principal: Principal,
  /// The push's exchange (A-620).
  session: Session<'static, PolicyHidden>,
  /// The push's room: its request and pack, and what reading and answering them builds.
  admission: Admission,
  /// The push counted live among its repository's intakes until it drops (A-724, `crate::vcs_share`).
  _live: crate::vcs_share::Live,
  /// What bound the push's room when it began (`crate::vcs_share::Bound`): a refusal past it is typed by it.
  room_bound: crate::vcs_share::Bound,
  /// The client's bytes this push read, in all: what it brought, learned as its repository's demand once it is answered
  /// (A-724 piece 2, `slates_vcs::Rates`).
  read_bytes: u64,
  /// Whether its request, read whole, named no command: stock git's probe of a flush alone (`remote-curl.c`'s
  /// `probe_rpc`), which git's receive-pack answers with nothing. False until a request is read.
  asked_nothing: bool,
  /// Whether its request, read whole, asked side-band-64k: kept, since the session lets the request go once the push is
  /// checked and taken (gate 5: a push refused while answered was logged "side-band false" and answered nothing).
  side_band_asked: bool,
  /// The push counted decoding on its shard until it drops (A-724, `crate::vcs_share::place`): the load the placement
  /// of A-722's intake off the owner shard reads.
  _decoding: crate::vcs_share::place::Decoding,
  /// What shows a hook's view at a path a hook runs in.
  #[cfg(unix)]
  presenter: P,
  /// The presenter's type alone where no hook runs: nothing is shown.
  #[cfg(not(unix))]
  _presenter: core::marker::PhantomData<P>,
  /// Where its answer stands between the edge's steps (module docs, "A step at a time").
  answer: AnswerState,
  /// The quarantine its pack is read into as it arrives (A-719 part 3), until the answer seals it.
  quarantine: Option<GitPush>,
  /// The store's refusal of an object the pack brought, which answers every command.
  unadmitted: Option<GitRefused>,
  /// The commands' names, kept once the request is read for a client that asked a report but not side-band-64k, and
  /// charged to the push's room: what a refusal after the push's body answers each command with
  /// ([`ReceivePack::refused_report`]), since the request itself moves on through the answer. None under side-band,
  /// whose refusal is band 3's words alone.
  refusal_names: Option<Vec<Vec<u8>>>,
  /// Unpacked-but-unnamed objects buffered on the owner shard until the batch reaches the derived
  /// scatter target or the pack ends.
  pending_batch: slates_git::unpack::DeferredBatch,
  /// Persistent per-push multi-shard + `BulkPool` verification pool holding in-flight `Whole`
  /// batches in strict FIFO pack order (bounded by derived credit limit and single-window budget).
  verify_pool: GitVerifyPool,
  /// Dedicated parked `BulkPool` helper (or R8 inline `RawPackReader`) streaming raw pack entries.
  inflate_pump: Option<RawInflatePump>,
  /// 17-core (`BulkPool` + remote shards) parallel delta-forest executor for Pass 2A (`OFS_DELTA`)
  /// and Pass 2B (`REF_DELTA` + thin-pack external bases).
  delta_pool: DeltaForestPool,
  /// Bounded flat compressed `Whole` stream arena for parallel Pass 2A worker root inflation.
  whole_compressed: WholeCompressedArena,
  /// Measured SHA-1/MD5 digest rate (bytes/sec) from `DaemonConfig`, bounding synchronous inline
  /// single-tree delta execution on Shard 0 to [`crate::config::PROVISION_FLOOR_NS`] (R3, R9).
  svn_digest_bytes_per_second: u64,
  /// Live raw delta bytes currently held in `Reader::waiting` (triggers mid-stream Pass 2A flush
  /// only under tight `Admission`).
  waiting_ofs_bytes: u64,
  /// Duplicate-wait suppression slot for thin-pack external-base reads across `Away` windows.
  outside_stopped: slates_git::away::WaitOnce<(usize, u64)>,
  /// Owner-shard admission holds for currently executing [`DeltaForestPool`] trees keyed by
  /// monotonic `tree_id`, released immediately upon settlement or drained on cancellation/error so
  /// dropping a future leaks zero holds.
  wave_holds: std::collections::HashMap<usize, Vec<slates_git::Hold>>,
  /// Running sum of `Hold::bytes()` across all entries in `self.wave_holds` (O(1) recoverable
  /// headroom query in [`Self::load_tree_root_charged`]).
  wave_held_bytes: u64,
  /// Maximum simultaneous `in_flight.bytes + pending_batch.bytes()` observed across pipelined
  /// intake and delta resolution (test non-vacuity and memory-bound assertion).
  #[cfg(test)]
  peak_pipeline_bytes: u64,
  /// Earliest pack-offset unpack refusal observed across parallel inflate, verify, or delta passes
  /// (`min-offset` deterministic precedence matching serial `unpack.rs`).
  deferred_error: Option<(u64, slates_git::unpack::Refusal)>,
  /// The let-go window its last step's readers met, noted in its own slot for its driver alone to bring back
  /// ([`ReceivePack::take_waited`]; B1's second cause under load, main's lines of agents/w-git-b1-debug: on the
  /// repository's one slot, a derivation's turn cleared the note before the push's driver looked).
  waits: slates_git::away::Waits,
  /// The window its driver brought back for its next step ([`ReceivePack::bring_back_waited`]), pinned until that step
  /// has read it (`vcs_store::read_through::Reading`): let go as the step after it is taken.
  reading: core::cell::Cell<crate::vcs_store::read_through::Reading>,
  /// The buffer its intake's queue copies a call's objects into, kept from call to call so no object makes a buffer of
  /// its own (`slates_git::unpack::Queued`; main 01a20182's ruling of 2026-11-28 01:23): at most one call's objects'
  /// room, which their holds charge while queued.
  queue_bytes: Vec<u8>,
  /// Its pack's windows hashing on the bulk helpers while it reads on ([`parallel_write::PackHashing`]).
  pack_hashing: parallel_write::PackHashing,
}

/// Counter: a member green checkpointed in a push's turn before its append, making the chains room for the append's
/// entry, a green a turn (A-238 moved off the append's step). Format: a counter name.
pub(crate) const ROOM_CHECKPOINTED: &str = "git_push.room_checkpointed";

/// The shard's clock as the store's and the checks' passes read it: the runtime's monotonic
/// nanoseconds (§4.3).
pub(crate) struct ShardClock;

impl Clock for ShardClock {
  fn now_ns(&mut self) -> u64 {
    slates_rt::futures::now_ns()
  }
}

/// What a step of a push's answer leaves its edge to do (module docs, "A step at a time").
#[derive(Debug)]
pub(crate) enum Answering {
  /// The push is answered whole: what was received (boxed: it is most of the step's size).
  Answered(Box<Received>),
  /// A turn of the push's work is done (its checks, A-719, or a hook's view's sealing): yield the
  /// shard, then step again.
  Turned,
  /// A hook is to run in its view: run it off the shard's step, then hand what it answered to
  /// `hook_ran`. Unix alone: no hook driver runs elsewhere, whose configured hooks answer `hook not run`.
  #[cfg(unix)]
  Hook(Box<HookCall>),
}

/// The daemon's presenter until a hook's view is served as a read-only attachment (A-665 part 3,
/// owed): it shows none, so a push whose repository configures a git hook is refused `hook not run`
/// (module docs, "Answering", item 1).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Unpresented;

#[cfg(unix)]
impl crate::git_hooks::PresentView for Unpresented {
  fn can_present(&self) -> bool {
    false
  }

  fn present(
    &mut self,
    _state: &ShardState,
    _view: &crate::git_hooks::GitHookView,
  ) -> Option<std::path::PathBuf> {
    None
  }

  fn withdraw(&mut self, _root: &std::path::Path) {}
}

/// What the answer's first step left.
enum Begun {
  /// The answer, written; boxed, as the hooks' state is, since a received push is far larger.
  Answering(Box<Answering>),
  /// The push's seal begun, a turn at a time.
  Sealing(Box<SealingAnswer>),
}

/// A push's answer while its objects are sealed and staged a turn at a time (A-722 part 4; `AnswerState::Sealing`), so
/// a push of git/git's size never runs past its step before its verdicts.
struct SealingAnswer {
  /// The repository's record as the answer read it.
  record: RepositoryRecord,
  /// The push's seal under way.
  sealing: SealingPush,
  /// The push's name (module docs).
  name: [u8; 32],
}

/// A push's answer while its commands are decided a step at a time (A-719; `AnswerState::Deciding`):
/// one command's verdict and append a step, so a push of a thousand refs never runs past its step.
struct DecidingPush {
  /// The repository's record as the answer read it.
  record: RepositoryRecord,
  /// The push's objects, sealed in quarantine.
  sealed: SealedPush,
  /// The push's name (module docs).
  name: [u8; 32],
  /// What the push's hooks before the verdicts decided of its commands.
  verdicts: HookVerdicts,
  /// The decision under way.
  deciding: Deciding<AcceptedEntry>,
  /// The admission of the command under way's move, a turn at a time (A-722 part 4c).
  admitting: Option<slates_git::store::Admitting>,
  /// The push's stage made again a turn at a time where a landing overtook it (A-722 part 4e).
  restaging: Option<slates_git::store::Staging>,
  /// The command under way's work, built a unit at a time over the turns before its verdict (A-752).
  preparing: Option<slates_git::receive::works::Preparing>,
  /// Where the let-go window the command under way's peel last stopped for lies (A-864's push readers, r18).
  peel_away: Option<u64>,
  /// The let-go, by its number, the command under way's policy check last stopped at (B4,
  /// [`ServerJudge::policy_ready`]).
  policy_away: Option<u64>,
  /// The repository's member greens still to checkpoint, a green a turn, to make the chains room for the command under
  /// way's entry before its append (A-238 moved off the append's step); none while the chains have room.
  making_room: Option<Vec<DbVolumeId>>,
  /// The green owing its push that the command under way waits at the door for (P2, [`ServerJudge::door`]).
  door: Option<DbVolumeId>,
  /// Its updates judged ahead of their landings ([`JudgedAhead`]).
  ahead: JudgedAhead,
  /// Staged accepted commands of a non-atomic push committed together in one `push_sealed` DB
  /// transaction when uncontended (with deterministic CAS/D/F fallback).
  non_atomic_batch: NonAtomicBatch,
  /// The repository's policy compiled for the push's refs, and the verdict of the command under way
  /// ([`PolicyChecked`]).
  policy_checked: Option<PolicyChecked>,
  /// Cached single-step create verdict from `ServerJudge::build_turn`, consumed immediately by
  /// `ServerJudge::verdict` in the same synchronous shard step.
  create_prepared: Option<PreparedCreateEntry>,
  /// The push's names homed in the region before its record names them (A-724 piece 8c, [`Homing`]).
  homing: Homing,
  /// The push's hooks, `post-receive` due once it is decided; none where no hook runs.
  #[cfg(unix)]
  then: Option<hooks::PushHooks>,
}

/// Where the homing of a push's names and pack, and their landing on the node's changeset store, stands (A-724 piece
/// 8c; A-722's record v4; A-767 C5; S5c2/S5d: pre-hashed names and pack homed concurrently before landing; main's
/// rulings of 2026-11-20: content durable at `f + 1` in the region before the record that names it, and the changeset
/// landed durable before the register's entry names its sequence). The decision's first turn writes the names the record
/// would carry and hashes them, here where they are few and by the edge on the bulk helpers where they are many
/// ([`Carry::HashNames`]); they are put, the attempt owner allocated, the staged pack held for the record, and the edge
/// asked to home BOTH concurrently ([`ReceivePack::take_homing`] -> [`Carry::HomePair`]); the decision waits, a turn at
/// a time, until the edge hands back both outcomes ([`ReceivePack::homed`]). Once BOTH are kept at their homes under
/// their expected identities the edge lands them on the node's store as one changeset (`Names` and `Payload`, the names
/// bytes returned by move-and-return without cloning), its sequence taken now, while it waits for the homes to publish
/// what they kept: both waits are for disk or a publication, so they overlap. Landed and published, the record is
/// written as version 5 naming the contents and the sequence; landed and not published, the changeset is forgotten
/// before the push is refused, so nothing of it stays in the store. A push that brings no object the repository lacks
/// homes nothing and names none. Any shortfall (either homing short, a pack not held, no store, a refused landing, an
/// ask no edge took by the turn after) refuses the push ([`PushFailed::Unlanded`], C5 part 2b), never runs `Land` on
/// partial homing failure, and releases every local and region hold.
#[derive(Debug)]
enum Homing {
  /// Not yet asked.
  Due,
  /// Asked: the names' rows, too many to hash in the shard's step, for the edge to hash on the helpers.
  NamesAsked {
    /// The rows.
    names: Vec<u8>,
    /// How many they are.
    count: u64,
    /// The content store's window, whose identities the store and their homes take them by.
    window: usize,
  },
  /// The names' rows taken by the edge to hash: their count.
  NamesWaiting(u64),
  /// The names hashed off the shard, and their count: their homing asked at the decision's next turn.
  NamesHashed(Box<slates_vcs::content::HashedWindows>, u64),
  /// Asked: pre-hashed names and held pack ready for the edge to home concurrently (S5c2, S5d); boxed, as the states
  /// beside it are, since their bytes and hashes are far larger than any other's.
  PairAsked(Box<HomingPair>),
  /// Taken by the edge: both homings in flight, awaited together before `Land`.
  PairWaiting {
    /// The names' expected identity and row count.
    named: (slates_vcs::ContentId, u64),
    /// The pack's expected identity and length.
    packed: (slates_vcs::ContentId, u64),
  },
  /// Both homed: the changeset to ask of the edge at the decision's next turn.
  LandDue(Box<Landing>),
  /// Asked: the changeset for the edge to land.
  LandAsked(Box<Landing>),
  /// The changeset taken by the edge, the store's answer awaited, at its sequence.
  LandWaiting(u64),
  /// Its homing or landing fell short, and where: the push is refused.
  Unlanded(Unlanded),
  /// Done, or never asked: the decision goes on.
  Done,
}

/// A push's names and pack as they are asked of the edge to home at once ([`Homing::PairAsked`]).
#[derive(Debug)]
struct HomingPair {
  /// Local-origin pre-hashed names rows, moved into homing and returned intact for `landing_of`.
  names: crate::vcs_store::homes::HomeSource,
  /// The names' verified identity and row count.
  named: (slates_vcs::ContentId, u64),
  /// The pack held whole in the origin content store (`HomeSource::Held`).
  pack: crate::vcs_store::homes::HomeSource,
  /// The pack's verified identity and length (held for the record).
  packed: (slates_vcs::ContentId, u64),
}

/// A push's changeset as the edge lands it on the node's changeset store (A-767 C5), a piece at a time through the
/// store's sliced landing ([`landed_in_pieces`], b2b): the store's handle, the header, its names' rows, and its pack by
/// the identity and length the origin's content store holds it under, read from there a piece at a time as it lands.
#[derive(Debug)]
pub(crate) struct Landing {
  /// The node's store.
  disk: slates_store::owner::StoreHandle,
  /// The changeset's header: the repository, its sequence.
  header: slates_store::log::Header,
  /// Its `Names` section's bytes.
  names: Vec<u8>,
  /// Its `Payload`: the push's pack in the origin shard's content store.
  pack: (slates_vcs::ContentId, u64),
  /// What its names' and pack's homes have kept and not yet published: waited for while it lands.
  tickets: PairTickets,
}

impl Landing {
  /// The sequence the changeset lands at: what the record names once it is landed.
  pub(crate) fn sequence(&self) -> u64 {
    self.header.sequence
  }
}

/// The publications a push's names and pack wait on at the homes that kept them
/// (`crate::vcs_store::homes::home_in_region_deferred`), one barrier each since both are homed at once. Empty, as a
/// landing whose content was published before it was asked has it, it waits on nothing.
#[derive(Debug, Default)]
pub(crate) struct PairTickets {
  /// The names' homes'.
  names: crate::vcs_store::homes::Barrier,
  /// The pack's homes'.
  pack: crate::vcs_store::homes::Barrier,
}

impl PairTickets {
  /// Waits, asked from shard `origin` of the node's `shards`, until every home has published what it kept of both:
  /// whether every one did within the homing budget.
  async fn published(mut self, origin: u16, shards: &[u16]) -> bool {
    let budget = crate::fleet::homing_budget();
    let (names, pack) = join_two(
      crate::vcs_store::homes::barrier_published((origin, shards), &mut self.names, budget),
      crate::vcs_store::homes::barrier_published((origin, shards), &mut self.pack, budget),
    )
    .await;
    names && pack
  }
}

/// What a push asks its edge to carry off the shard's step ([`ReceivePack::take_homing`]).
#[derive(Debug)]
pub(crate) enum Carry {
  /// A git push's names' rows to hash on the bulk helpers, at the content store's window of these bytes.
  HashNames(Vec<u8>, usize),
  /// Single content to home in the region (used by server-made commits in `vcs_store::commits`),
  /// held there for the attempt (A-727 (d1a)).
  Home(
    crate::vcs_store::homes::HomeSource,
    slates_cluster::homes::HomeOwner,
  ),
  /// A git push's names and pack kept concurrently at their homes in the region strictly before `Land` (S5d).
  HomePair {
    /// Local-origin pre-hashed names rows.
    names: crate::vcs_store::homes::HomeSource,
    /// The staged pack held in the origin content store.
    pack: crate::vcs_store::homes::HomeSource,
    /// Attempt owner for both region holds.
    owner: slates_cluster::homes::HomeOwner,
  },
  /// Its changeset to land on the node's store.
  Land(Box<Landing>),
}

/// What the edge hands back of a [`Carry`] ([`ReceivePack::homed`]).
#[derive(Debug)]
pub(crate) enum Carried {
  /// The names' rows with their verified identities; none where they could not be hashed.
  NamesHashed(Option<Box<slates_vcs::content::HashedWindows>>),
  /// A single homing's outcome, and its bytes given back.
  Homed(crate::vcs_store::homes::Homed),
  /// Both outcomes of an overlapped `Home(Names) || Home(Pack)` pair (S5d).
  HomedPair {
    /// Names homing outcome and zero-clone returned buffer.
    names: crate::vcs_store::homes::Homed,
    /// Pack homing outcome.
    pack: crate::vcs_store::homes::Homed,
    /// What the homes kept and have yet to publish, waited for while the changeset lands.
    tickets: PairTickets,
  },
  /// The store's answer.
  Landed(Result<slates_store::log::Located, slates_store::owner::OwnerError>),
  /// The changeset landed while a home never published what it kept of it: forgotten, so no record may name it.
  LandedUnhomed,
}

/// Drives two futures concurrently on the current task without allocation, spawning, or locks
/// (R2, R6), resolving only once both complete. Cancellation-safe: dropping the returned future
/// drops both inner futures in place.
async fn join_two<A, B, FA, FB>(first: FA, second: FB) -> (A, B)
where
  FA: core::future::Future<Output = A>,
  FB: core::future::Future<Output = B>,
{
  let mut first = core::pin::pin!(first);
  let mut second = core::pin::pin!(second);
  let mut first_done: Option<A> = None;
  let mut second_done: Option<B> = None;
  core::future::poll_fn(|cx| {
    if first_done.is_none()
      && let core::task::Poll::Ready(value) = first.as_mut().poll(cx)
    {
      first_done = Some(value);
    }
    if second_done.is_none()
      && let core::task::Poll::Ready(value) = second.as_mut().poll(cx)
    {
      second_done = Some(value);
    }
    if first_done.is_some()
      && second_done.is_some()
      && let (Some(a), Some(b)) = (first_done.take(), second_done.take())
    {
      return core::task::Poll::Ready((a, b));
    }
    core::task::Poll::Pending
  })
  .await
}

/// Carries `carry` off the shard's step, asked from shard `origin` of the node's `shards`: a push's names hashed on the
/// bulk helpers, content homed in the region (`crate::vcs_store::homes::home_in_region`), a git push's overlapped
/// `Home(Names) || Home(Pack)` pair kept at both's homes (S5d), or a changeset landed on the node's store, answered once
/// it is durable and its homes have published what they kept of it. The one way every edge (HTTP, SSH, the tests'
/// driver) runs a push's homing.
pub(crate) async fn carry(origin: u16, shards: &[u16], carry: Carry) -> Carried {
  match carry {
    Carry::HashNames(names, window) => Carried::NamesHashed(
      parallel_write::hash_windows(names, window)
        .await
        .map(Box::new),
    ),
    Carry::Home(source, owner) => Carried::Homed(
      crate::vcs_store::homes::home_in_region(
        origin,
        shards,
        (source, owner),
        crate::fleet::homing_budget(),
      )
      .await,
    ),
    Carry::HomePair { names, pack, owner } => {
      let began = slates_rt::futures::now_ns();
      let _ = crate::state::with_state(|state| state.count(OVERLAPPED_HOME_PAIRS, 1));
      let budget = crate::fleet::homing_budget();
      let mut tickets = PairTickets::default();
      let (names, pack) = join_two(
        crate::vcs_store::homes::home_in_region_deferred(
          origin,
          shards,
          (names, owner),
          budget,
          &mut tickets.names,
        ),
        crate::vcs_store::homes::home_in_region_deferred(
          origin,
          shards,
          (pack, owner),
          budget,
          &mut tickets.pack,
        ),
      )
      .await;
      let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
      let _ = crate::state::with_state(|state| state.count(PUSH_PHASE_HOMING_NS, elapsed));
      Carried::HomedPair {
        names,
        pack,
        tickets,
      }
    }
    Carry::Land(landing) => {
      let began = slates_rt::futures::now_ns();
      let outcome = landed_and_published(origin, shards, *landing).await;
      let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
      let _ = crate::state::with_state(|state| state.count(PUSH_PHASE_LAND_NS, elapsed));
      outcome
    }
  }
}

/// Lands `landing` on the node's store while its homes publish what they kept of its names and pack: the store's answer
/// where every home published, and at once where the store refused it, whatever its homes do. Where it landed and a home
/// did not publish, the changeset is forgotten (`StoreHandle::forget`): no record will name it, and a row left behind
/// would answer reads of content the region never held durable. Dropped before either is known (the push's client gone,
/// its edge's task reaped), the changeset is forgotten all the same ([`UnpublishedLanding`]).
async fn landed_and_published(origin: u16, shards: &[u16], mut landing: Landing) -> Carried {
  let tickets = core::mem::take(&mut landing.tickets);
  landed_beside(landing, tickets.published(origin, shards)).await
}

/// [`landed_and_published`], `publishing` answering whether every home published what it kept.
async fn landed_beside(landing: Landing, publishing: impl Future<Output = bool>) -> Carried {
  let mut unpublished = UnpublishedLanding::of(&landing);
  match landing_end(landed_in_pieces(landing), publishing).await {
    LandingEnd::Published(located) => {
      unpublished.settled();
      Carried::Landed(Ok(located))
    }
    LandingEnd::Refused(refused) => {
      unpublished.settled();
      Carried::Landed(Err(refused))
    }
    LandingEnd::Unpublished => {
      unpublished.forget().await;
      Carried::LandedUnhomed
    }
  }
}

/// How a changeset's landing and its homes' publication of what it names, under way together, ended ([`landing_end`]).
enum LandingEnd {
  /// The store refused it: nothing landed, so its homes were not waited for.
  Refused(slates_store::owner::OwnerError),
  /// It landed, and every home published what it kept.
  Published(slates_store::log::Located),
  /// It landed, and a home never published what it kept.
  Unpublished,
}

/// Drives `landing` and `publishing` together on the calling task, as [`join_two`] does, to the first moment their end
/// is known: `landing` refused, or both done.
async fn landing_end(
  landing: impl Future<Output = Result<slates_store::log::Located, slates_store::owner::OwnerError>>,
  publishing: impl Future<Output = bool>,
) -> LandingEnd {
  let mut landing = core::pin::pin!(landing);
  let mut publishing = core::pin::pin!(publishing);
  let mut landed = None;
  let mut published = None;
  core::future::poll_fn(|waiting| {
    if landed.is_none()
      && let Poll::Ready(answered) = landing.as_mut().poll(waiting)
    {
      match answered {
        Ok(located) => landed = Some(located),
        Err(refused) => return Poll::Ready(LandingEnd::Refused(refused)),
      }
    }
    if published.is_none()
      && let Poll::Ready(every_home) = publishing.as_mut().poll(waiting)
    {
      published = Some(every_home);
    }
    both_known(&mut landed, published)
  })
  .await
}

/// The end of a landing the store answered at `landed` and whose homes answered `published`, once both have.
fn both_known(
  landed: &mut Option<slates_store::log::Located>,
  published: Option<bool>,
) -> Poll<LandingEnd> {
  let Some(every_home) = published else {
    return Poll::Pending;
  };
  match landed.take() {
    Some(located) if every_home => Poll::Ready(LandingEnd::Published(located)),
    Some(_) => Poll::Ready(LandingEnd::Unpublished),
    None => Poll::Pending,
  }
}

/// A changeset of a push no record will name, for the store to forget: the store, the repository and the sequence.
#[derive(Debug)]
struct UnnamedChangeset {
  disk: slates_store::owner::StoreHandle,
  repository: u128,
  sequence: u64,
}

impl UnnamedChangeset {
  /// Asks the store to forget it, and counts what came of it: forgotten, or kept and logged. One that never landed
  /// leaves nothing to forget, and counts as neither.
  async fn forget(&self) {
    let forgotten = self.disk.forget(self.repository, self.sequence).await;
    let _ = crate::state::with_state_counted(|state| match forgotten {
      Ok(0) => {}
      Ok(_) => state.count(PUSH_UNHOMED_FORGOTTEN, 1),
      Err(refused) => self.kept(state, &refused),
    });
  }

  /// Counts and logs on `state` that it was not forgotten, and `why`.
  fn kept(&self, state: &mut ShardState, why: &dyn core::fmt::Debug) {
    state.count(PUSH_UNHOMED_KEPT, 1);
    let sequence = self.sequence;
    slates_machine::log_line!(
      "slates-server: partition {}: a git push's changeset {sequence}, landed while its homing fell short, was not \
       forgotten: {why:?}",
      state.partition
    );
  }
}

/// A push's changeset from its asking of the store until its landing's end is known: meanwhile it may be in the store,
/// or on its way there, with no record to name it. Dropped so, it is owed to be forgotten ([`forget_later`]): the store
/// answers in the order it is asked, so the forgetting finds a landing that was still on its way. Counted under way
/// while it lives ([`Unnamed::landing`]), so what it may come to owe has its place kept ([`landing_admitted`]).
struct UnpublishedLanding {
  /// The changeset; none once its landing's end is known and settled.
  changeset: Option<UnnamedChangeset>,
}

impl UnpublishedLanding {
  /// `landing`'s changeset, about to be asked of the store.
  fn of(landing: &Landing) -> UnpublishedLanding {
    let _ = with_unnamed(|unnamed| unnamed.landing = unnamed.landing.saturating_add(1));
    UnpublishedLanding {
      changeset: Some(UnnamedChangeset {
        disk: landing.disk.clone(),
        repository: landing.header.repository,
        sequence: landing.header.sequence,
      }),
    }
  }

  /// Its landing's end is known, and leaves nothing unnamed in the store: refused there, or published for its record.
  fn settled(&mut self) {
    self.changeset = None;
  }

  /// Forgets the changeset now, its landing's end known: still owed until the store has answered.
  async fn forget(&mut self) {
    if let Some(changeset) = &self.changeset {
      changeset.forget().await;
    }
    self.settled();
  }
}

impl Drop for UnpublishedLanding {
  fn drop(&mut self) {
    let _ = with_unnamed(|unnamed| unnamed.landing = unnamed.landing.saturating_sub(1));
    if let Some(changeset) = self.changeset.take() {
      forget_later(changeset);
    }
  }
}

/// What a shard owes the store's forgetting, and what may yet be owed it ([`UNNAMED`]).
struct Unnamed {
  /// The changesets owed ([`forget_later`]), forgotten by one task ([`forget_owed`]) one after another.
  owed: std::collections::VecDeque<UnnamedChangeset>,
  /// The landings under way ([`UnpublishedLanding`]): each owes one more where it is dropped before its end is known.
  landing: usize,
  /// The most it may owe at once ([`forget_bound`]), as the last landing asked for found it ([`landing_admitted`]):
  /// kept here because a drop, which may come while the shard's state is lent, cannot ask for it.
  bound: usize,
}

impl Unnamed {
  /// Owes nothing.
  const fn new() -> Unnamed {
    Unnamed {
      owed: std::collections::VecDeque::new(),
      landing: 0,
      bound: 0,
    }
  }

  /// Whether one landing more may be under way where at most `bound` may be owed: every one under way dropped, and what
  /// is owed already, would still be within it.
  fn admits(&mut self, bound: usize) -> bool {
    self.bound = bound;
    self.owed.len().saturating_add(self.landing) < bound
  }

  /// Owes `changeset` to be forgotten; given back where as many as may be are owed already.
  fn owe(&mut self, changeset: UnnamedChangeset) -> Option<UnnamedChangeset> {
    if self.owed.len() >= self.bound {
      return Some(changeset);
    }
    self.owed.push_back(changeset);
    None
  }
}

std::thread_local! {
  /// What this shard owes the store's forgetting: within [`forget_bound`], past which no landing is asked for
  /// ([`landing_admitted`]) and nothing more is owed ([`forget_later`]).
  static UNNAMED: core::cell::RefCell<Unnamed> =
    const { core::cell::RefCell::new(Unnamed::new()) };
  /// Whether the task forgetting [`UNNAMED`] runs.
  static FORGETTING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// The one task forgetting [`UNNAMED`]: [`FORGETTING`] while it lives, however it ends.
struct ForgetTask;

impl Drop for ForgetTask {
  fn drop(&mut self) {
    let _ = FORGETTING.try_with(|forgetting| forgetting.set(false));
  }
}

/// Derived: the most changesets this shard may owe the store's forgetting at once, its landings under way with them
/// ([`Unnamed`]): its attempts' own bound (`homes::settle_bound`, `clients_per_shard × region slots`), since every
/// landing is one attempt's and owes one forgetting at most. So a shard that owes none refuses no landing an attempt
/// was begun for.
fn forget_bound(state: &ShardState) -> usize {
  crate::vcs_store::homes::settle_bound(state)
}

/// Whether one landing more may be asked of the store: false, counted ([`PUSH_FORGETS_AT_BOUND`]), where what this shard
/// owes its forgetting and the landings under way are at [`forget_bound`]. Every landing asks, so it is also where a
/// forget task refused to a drop ([`forget_later`]) is started: what is owed waits for the next landing asked for at
/// most, admitted or not.
fn landing_admitted(state: &mut ShardState) -> bool {
  if !forgetting_started() {
    state.count(PUSH_FORGET_TASK_REFUSED, 1);
  }
  let bound = forget_bound(state);
  let admitted = with_unnamed(|unnamed| unnamed.admits(bound)).unwrap_or(false);
  if !admitted {
    state.count(PUSH_FORGETS_AT_BOUND, 1);
  }
  admitted
}

/// Owes `changeset` to be forgotten, and starts the task that forgets what this shard owes where none runs
/// (`vcs_store::homes::settle_later`'s way with the region's holds): what a drop, which cannot wait for the store, leaves
/// to be waited for and counted. Where no task can be started (counted, [`PUSH_FORGET_TASK_REFUSED`]), what is owed
/// waits for the next landing asked for ([`landing_admitted`]). Where as many as may be are owed already, it stays in
/// the store, counted and logged ([`UnnamedChangeset::kept`]): landings admitted together, none of them under way yet,
/// are what may come to one too many. On a thread ending with its shard nothing can be owed any more: the row stays, as
/// one a crash there leaves does, for the store's own scrub.
fn forget_later(changeset: UnnamedChangeset) {
  if let Some(over) = with_unnamed(|unnamed| unnamed.owe(changeset)).flatten() {
    let _ = crate::state::with_state_counted(|state| over.kept(state, &Unlanded::AttemptsAtBound));
  }
  if !forgetting_started() {
    let _ = crate::state::with_state_counted(|state| state.count(PUSH_FORGET_TASK_REFUSED, 1));
  }
}

/// Starts the task that forgets what this shard owes where anything is owed and none runs; false where none could be
/// started (the shard has no task to spare), for the caller to count.
fn forgetting_started() -> bool {
  let due = unnamed_len() > 0
    && FORGETTING
      .try_with(|forgetting| !forgetting.replace(true))
      .unwrap_or(false);
  !due || slates_rt::futures::spawn_detached(forget_owed(ForgetTask)).is_ok()
}

/// Forgets what this shard owes ([`UNNAMED`]), each changeset's answer awaited and counted, until nothing is owed. The
/// turn is yielded after each: a store whose owner is gone refuses at once (`OwnerError::Gone`), with nothing to wait
/// for, so the whole of it would be one step of the shard's.
async fn forget_owed(_task: ForgetTask) {
  while let Some(changeset) = with_unnamed(|unnamed| unnamed.owed.pop_front()).flatten() {
    changeset.forget().await;
    slates_rt::futures::yield_now().await;
  }
}

/// How many changesets this shard owes the store's forgetting.
fn unnamed_len() -> usize {
  with_unnamed(|unnamed| unnamed.owed.len()).unwrap_or(0)
}

/// Runs `with` over what this shard owes ([`UNNAMED`]): none on a thread whose storage is gone.
fn with_unnamed<R>(with: impl FnOnce(&mut Unnamed) -> R) -> Option<R> {
  UNNAMED
    .try_with(|unnamed| {
      unnamed
        .try_borrow_mut()
        .ok()
        .map(|mut unnamed| with(&mut unnamed))
    })
    .ok()
    .flatten()
}

/// Lets go what this thread keeps of its shard's pushes outside the shard's state, as `state::take` ends the shard here:
/// the changesets owed the store's forgetting, logged, their rows left for the store's own scrub as a crash leaves them;
/// the forget bound, zeroed so an in-flight [`UnpublishedLanding`] dropped after `state::take` drops its `StoreHandle`
/// at once instead of repopulating `UNNAMED.owed` (restored by [`landing_admitted`] on the next shard); the forget
/// task's mark; and what the bulk helpers did for seals and no seal counted. The next shard on this thread begins owing
/// nothing. A landing still under way stays counted, and takes itself off as it drops.
pub(crate) fn drain_on_shard_take() {
  let owed = with_unnamed(|unnamed| {
    unnamed.bound = 0;
    core::mem::take(&mut unnamed.owed)
  })
  .unwrap_or_default();
  if !owed.is_empty() {
    slates_machine::log_line!(
      "slates-server: {} changesets of git pushes, landed while their homing fell short, were not forgotten: their \
       shard ended",
      owed.len()
    );
  }
  let _ = FORGETTING.try_with(|forgetting| forgetting.set(false));
  parallel_write::drain_sealed_beside();
}

/// Fills `buffer` up to `PIECE_BYTES` (or remaining `len - *at`) from the origin shard's content
/// store in one `with_state` borrow, updating [`LAND_BUFFER_MOST`] only when `buffer.capacity()`
/// grows past `recorded_cap`.
fn fill_landing_piece(
  (identity, len): (slates_vcs::ContentId, u64),
  at: &mut u64,
  buffer: &mut Vec<u8>,
  recorded_cap: &mut u64,
) -> Result<(), slates_store::owner::OwnerError> {
  use slates_store::store::PIECE_BYTES;
  let to_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
  buffer.clear();
  let mut cursor = *at;
  let filled = crate::state::with_state(|state| {
    while cursor < len && buffer.len() < PIECE_BYTES {
      let want = PIECE_BYTES.saturating_sub(buffer.len());
      let before = buffer.len();
      if !crate::vcs_store::homes::held_piece_into(state, (identity, len, cursor), (want, buffer))
        || buffer.len() == before
      {
        return false;
      }
      cursor = cursor.saturating_add(to_u64(buffer.len().saturating_sub(before)));
    }
    let cap = to_u64(buffer.capacity());
    if cap > *recorded_cap {
      state.count_max(LAND_BUFFER_MOST, cap);
      *recorded_cap = cap;
    }
    true
  })
  .unwrap_or(false);
  if !filled || buffer.is_empty() {
    return Err(slates_store::owner::OwnerError::Store(
      slates_store::store::StoreError::NotStaged,
    ));
  }
  *at = cursor;
  Ok(())
}

/// Lands `landing` through the store's sliced landing (b2b, Wave 13.2 `W13.2-C1`): `Names` in
/// `PIECE_BYTES` pieces, then `Payload` via [`parallel_write::land_payload_parallel`] in derived
/// multi-MiB [`slates_store::digest::PreDigestedSlab`]s pre-digested in parallel on `BulkPool`
/// helpers (falling back to R9-paced `PIECE_BYTES` inline slabs when `BulkPool` has 0 live helpers,
/// all helpers are transiently busy, or payload fits within one `PIECE_BYTES` quantum slice),
/// bounded by fair `ShardBudget` admission (counted [`LAND_BUFFER_MOST`]); then committed and
/// answered once durable. Cut off between two parts (dropped, or refused), the store abandons it:
/// nothing of it is visible. A piece the content store no longer holds refuses it
/// (`StoreError::NotStaged`). A changeset that fits one piece whole is asked in one message
/// ([`landed_in_one_message`]): sliced, it crossed to the store's thread six times.
async fn landed_in_pieces(
  landing: Landing,
) -> Result<slates_store::log::Located, slates_store::owner::OwnerError> {
  use slates_store::log::SectionKind;
  use slates_store::store::PIECE_BYTES;
  let to_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
  if to_u64(landing.names.len()).saturating_add(landing.pack.1) <= to_u64(PIECE_BYTES) {
    return landed_in_one_message(landing).await;
  }
  let Landing {
    disk,
    mut header,
    names,
    pack: (identity, len),
    ..
  } = landing;
  header.sections = 2;
  let mut open = disk.begin(header).await?;
  open
    .section(SectionKind::Names, to_u64(names.len()))
    .await?;
  let mut buffer = Vec::with_capacity(PIECE_BYTES);
  for piece in names.chunks(PIECE_BYTES) {
    buffer.clear();
    buffer.extend_from_slice(piece);
    buffer = open.part(buffer).await?;
  }
  drop(buffer);
  parallel_write::land_payload_parallel(&mut open, (identity, len)).await?;
  open.commit().await
}

/// Lands `landing`, whose names and pack fit one piece together, through one request of the store: both sections' bytes
/// moved in, answered once durable.
async fn landed_in_one_message(
  landing: Landing,
) -> Result<slates_store::log::Located, slates_store::owner::OwnerError> {
  use slates_store::log::SectionKind;
  let Landing {
    disk,
    header,
    names,
    pack,
    ..
  } = landing;
  let mut payload = Vec::new();
  if pack.1 > 0 {
    fill_landing_piece(pack, &mut 0, &mut payload, &mut 0)?;
  }
  let _ = crate::state::with_state(|state| state.count(SMALL_SINGLE_MESSAGE_LANDS, 1));
  disk
    .land(
      header,
      vec![(SectionKind::Names, names), (SectionKind::Payload, payload)],
    )
    .await
}

/// Where a push's answer stands between its steps.
enum AnswerState {
  /// Not begun.
  Unbegun,
  /// Its objects being sealed and staged a turn at a time.
  Sealing(Box<SealingAnswer>),
  /// Its objects sealed in quarantine, its hooks before the verdicts under way.
  #[cfg(unix)]
  Hooking(Box<hooks::Hooking>),
  /// Decided and reported but for the report's last flush, `post-receive` under way.
  #[cfg(unix)]
  Observing(Box<hooks::Observing>),
  /// Reported whole: the next step answers it.
  #[cfg(unix)]
  Reported(Box<Received>),
  /// Its commands decided a step at a time.
  Deciding(Box<DecidingPush>),
  /// Answered.
  Done,
}

impl<P> ReceivePack<P> {
  /// The repository pushed to.
  pub(crate) fn repository(&self) -> RepositoryId {
    self.repository
  }

  /// The let-go window the push's last step met, taken: what its driver brings back before the next step
  /// (`vcs_store::upload::brought_back_own`). None where the step met none. The window held for that step's read, if
  /// any, is let go: the step has run.
  pub(crate) fn take_waited(&self) -> Option<slates_git::store::packed::Waited> {
    drop(self.reading.take());
    self.waits.take()
  }

  /// Brings back the let-go window the push's last step met ([`ReceivePack::take_waited`]), held for its next step's
  /// read (`vcs_store::read_through::Reading`), as its driver does between steps. Where the step ended with its seal
  /// waiting for the bulk helpers, waits for the job it waits for, woken by that job's end, so the shard is free
  /// meanwhile rather than asking again beside them.
  pub(crate) async fn bring_back_waited(&mut self) {
    if let AnswerState::Sealing(answer) = &mut self.answer {
      core::future::poll_fn(|waiting| answer.sealing.poll_helped(waiting)).await;
    }
    let waited = self.take_waited();
    let held = crate::vcs_store::upload::brought_back_own(waited).await;
    self.reading.set(held.unwrap_or_default());
  }

  /// Whether the client asked its answer multiplexed (`side-band-64k`), once its request is read: kept after the session
  /// lets the request go, so a refusal while the push is answered goes on git's band 3.
  pub(crate) fn side_band(&self) -> bool {
    self.side_band_asked || self.session.side_band()
  }

  /// Starts a push of `principal`'s to `repository` (module docs), its request, its pack and what
  /// reading them builds admitted [`crate::vcs_share::room`], its hooks' views shown by `presenter`; writes the
  /// advertisement to `out` when `advertise`. Refused for a repository not here or not git's, a
  /// store not held, or a policy git's matcher cannot read.
  pub(crate) fn start(
    state: &mut ShardState,
    (principal, repository): (&Principal, RepositoryId),
    advertise: bool,
    out: &mut impl Out,
    presenter: P,
  ) -> Result<ReceivePack<P>, PushFailed> {
    let record = record_of(state, repository)?;
    if record.tool != VcsTool::Git {
      return Err(PushFailed::NotGit);
    }
    let format = state
      .vcs_stores
      .git_ref(repository)
      .map(|(_, git)| git.repository.format())
      .ok_or(PushFailed::NoStore)?;
    let hidden = PolicyHidden::of(&record, principal).map_err(PushFailed::Policy)?;
    let advertised = Advertised {
      format,
      atomic: true,
      ofs_delta: true,
      push_options: false,
      session_id: None,
      agent: AGENT,
    };
    let session = Session::new(&advertised, hidden);
    if advertise {
      let refs = with_room(state, |state| advertised_refs(state, repository));
      let listed: Vec<(ObjectId, &[u8])> = refs
        .iter()
        .map(|(id, name)| (*id, name.as_slice()))
        .collect();
      session
        .advertise(&listed, out)
        .map_err(PushFailed::Exchange)?;
    }
    // A-724 piece 1: the push is counted on its repository's row as it begins.
    let begun = slates_rt::futures::now_ns();
    state
      .vcs_usage
      .begun(&repository, principal, Work::Intake, begun);
    PHASE_LONGEST.with(|longest| {
      if let Ok(mut longest) = longest.try_borrow_mut() {
        longest.entry(repository).or_default().begun_at = Some(begun);
      }
    });
    let room = crate::vcs_share::room(state, repository);
    Ok(ReceivePack {
      repository,
      principal: principal.clone(),
      session,
      admission: Admission::new(room.bytes),
      _live: crate::vcs_share::Live::begin(repository),
      room_bound: room.bound,
      read_bytes: 0,
      asked_nothing: false,
      side_band_asked: false,
      _decoding: crate::vcs_share::place::Decoding::begin(state.shard),
      quarantine: GitPush::begin(&state.vcs_stores, repository),
      unadmitted: None,
      refusal_names: None,
      pending_batch: slates_git::unpack::DeferredBatch::default(),
      verify_pool: GitVerifyPool::default(),
      inflate_pump: None,
      delta_pool: DeltaForestPool::default(),
      whole_compressed: WholeCompressedArena::default(),
      svn_digest_bytes_per_second: state.config.svn_digest_bytes_per_second,
      waiting_ofs_bytes: 0,
      outside_stopped: slates_git::away::WaitOnce::default(),
      wave_holds: std::collections::HashMap::new(),
      wave_held_bytes: 0,
      #[cfg(test)]
      peak_pipeline_bytes: 0,
      deferred_error: None,
      waits: slates_git::away::Waits::default(),
      reading: core::cell::Cell::default(),
      queue_bytes: Vec::new(),
      pack_hashing: parallel_write::PackHashing::default(),
      #[cfg(unix)]
      presenter,
      #[cfg(not(unix))]
      _presenter: {
        let _ = presenter;
        core::marker::PhantomData
      },
      answer: AnswerState::Unbegun,
    })
  }

  /// `failed` typed by what bound the push's room (A-724 piece 3b): a refusal past its admission becomes
  /// [`PushFailed::PastShare`] or [`PushFailed::PastSnapshot`] where its room was a share or the snapshot's room, and is
  /// left as it is where its room was all the shard could admit.
  fn bounded(&self, failed: PushFailed) -> PushFailed {
    let past = match failed {
      PushFailed::Exchange(
        receive::Refusal::PastAdmission(past)
        | receive::Refusal::PktLine(slates_git::pktline::Refusal::PastAdmission(past)),
      ) => past,
      other => return other,
    };
    match self.room_bound {
      crate::vcs_share::Bound::Share { share, held } => PushFailed::PastShare { past, share, held },
      crate::vcs_share::Bound::Snapshot { room } => PushFailed::PastSnapshot { past, room },
      crate::vcs_share::Bound::Shard => failed,
    }
  }

  /// Records `refusal` at pack byte offset `at`, retaining strictly the earliest pack-offset
  /// refusal across parallel inflate, verify, and delta passes (deterministic `min-offset` order).
  fn record_deferred_error(&mut self, at: u64, refusal: slates_git::unpack::Refusal) {
    self.deferred_error = Some(slates_git::unpack::pick_earlier_refusal(
      self.deferred_error,
      (at, refusal),
    ));
  }

  /// Flushes accumulated `BulkPool` offload statistics from both verification and delta pools into
  /// shard non-vacuity counters.
  fn flush_bulk_stats(&mut self, state: &mut ShardState) {
    let (v_tasks, v_workers) = self.verify_pool.take_bulk_stats();
    let (d_tasks, d_workers) = self.delta_pool.take_bulk_stats();
    let tasks = v_tasks.saturating_add(d_tasks);
    if tasks > 0 {
      state.count(PUSH_BULK_POOL_TASKS, tasks);
    }
    let peak = u64::try_from(v_workers.max(d_workers)).unwrap_or(u64::MAX);
    if peak > 0 {
      state.count_max(PUSH_BULK_POOL_MAX_WORKERS, peak);
    }
  }

  /// Records owner-shard admission holds for one active delta tree and updates `wave_held_bytes`
  /// in O(1).
  fn insert_wave_holds(&mut self, tree_id: usize, holds: Vec<slates_git::Hold>) {
    let added = holds
      .iter()
      .fold(0u64, |acc, hold| acc.saturating_add(hold.bytes()));
    if let Some(prev) = self.wave_holds.insert(tree_id, holds) {
      let removed = prev
        .iter()
        .fold(0u64, |acc, hold| acc.saturating_add(hold.bytes()));
      self.wave_held_bytes = self.wave_held_bytes.saturating_sub(removed);
      for hold in prev {
        self.admission.release(hold);
      }
    }
    self.wave_held_bytes = self.wave_held_bytes.saturating_add(added);
  }

  /// Removes and returns owner-shard admission holds for one settled delta tree and updates
  /// `wave_held_bytes` in O(1).
  fn take_wave_holds(&mut self, tree_id: usize) -> Vec<slates_git::Hold> {
    let holds = self.wave_holds.remove(&tree_id).unwrap_or_default();
    let removed = holds
      .iter()
      .fold(0u64, |acc, hold| acc.saturating_add(hold.bytes()));
    self.wave_held_bytes = self.wave_held_bytes.saturating_sub(removed);
    holds
  }

  /// Releases all owner-shard holds stored for in-flight [`DeltaForestPool`] trees.
  fn release_wave_holds(&mut self) {
    for (_, holds) in self.wave_holds.drain() {
      for hold in holds {
        self.admission.release(hold);
      }
    }
    self.wave_held_bytes = 0;
  }

  /// Drops the dedicated inflate helper, shuts down all worker pools, and releases every buffered
  /// admission hold on fatal error or cancellation drop.
  fn clear_pipeline(&mut self) {
    self.inflate_pump = None;
    self.pack_hashing = parallel_write::PackHashing::default();
    self.delta_pool.shutdown();
    self.release_wave_holds();
    self.verify_pool.clear_and_release(&mut self.admission);
    self.pending_batch.release_all(&mut self.admission);
    self.whole_compressed.clear(&mut self.admission);
    self.session.release_waiting_holds(&mut self.admission);
    self.waiting_ofs_bytes = 0;
  }

  /// Total uncompressed bytes currently held across all in-flight pipeline batches (primary copies).
  fn in_flight_bytes(&self) -> u64 {
    self.verify_pool.in_flight_bytes()
  }

  /// Total live bytes committed to in-flight pipeline batches across both primary worker batches
  /// and owner-shard shadow slots (including `slot.index` footprint).
  fn in_flight_total_bytes(&self) -> u64 {
    self
      .in_flight_bytes()
      .saturating_add(self.pending_batch.in_flight_retained_bytes())
  }

  /// Flushes all in-flight batches eagerly before filling the next `pending_batch` when an
  /// oversized batch already met or exceeded its single-window budget, so two full windows never
  /// overlap.
  async fn flush_oversized_in_flight<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<()> {
    if self
      .verify_pool
      .front_window()
      .is_some_and(|window| self.in_flight_total_bytes() >= window)
    {
      self.flush_all_in_flight(lender, false).await?;
    }
    Some(())
  }

  /// Records the combined in-flight (primary + shadow) and pending pipeline bytes for test
  /// memory-bound checks.
  #[cfg(test)]
  fn record_pipeline_peak(&mut self) {
    let live = self
      .in_flight_total_bytes()
      .saturating_add(self.pending_batch.bytes());
    self.peak_pipeline_bytes = self.peak_pipeline_bytes.max(live);
  }

  /// Peak simultaneous `in_flight_bytes + in_flight_retained_bytes + pending_batch.bytes()`
  /// observed across this push.
  #[cfg(test)]
  pub(crate) fn peak_pipeline_bytes(&self) -> u64 {
    self.peak_pipeline_bytes
  }

  /// Live payload + index bytes retained across in-flight shadow slots (test helper).
  #[cfg(test)]
  pub(crate) fn in_flight_retained_bytes(&self) -> u64 {
    self.pending_batch.in_flight_retained_bytes()
  }

  /// Retained capacity (bytes) of the push's transient `queue_bytes` buffer (test helper).
  #[cfg(test)]
  pub(crate) fn queue_bytes_capacity(&self) -> usize {
    self.queue_bytes.capacity()
  }

  /// Launches `self.pending_batch` (if non-empty) onto worker cores (or locally on sub-window tail,
  /// R8) and drains the queue.
  async fn flush_pending_blocking<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
  ) -> Option<()> {
    if !self.pending_batch.is_empty() {
      let mode =
        if self.pending_batch.bytes() >= meta.window_bytes && verify_pool::has_remote_shard(meta) {
          LaunchMode::RemoteSync
        } else {
          LaunchMode::Local
        };
      self.launch_pending_raw(meta, mode)?;
      self.flush_all_in_flight(lender, true).await?;
    }
    Some(())
  }

  /// Eagerly settles every already-completed front batch from `self.verify_pool` without blocking
  /// so pipeline memory is freed and idle workers refill promptly.
  fn drain_ready_in_flight<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<()> {
    loop {
      let finished = match self.verify_pool.try_pop_ready_front() {
        Ok(Some(finished)) => finished,
        Ok(None) => return Some(()),
        Err(()) => {
          self.clear_pipeline();
          return None;
        }
      };
      lender.lend(|state| {
        state.count(PUSH_PHASE_EAGER_SETTLES, 1);
        self.settle_finished_on_shard(state, finished);
      })?;
    }
  }

  /// Dispatches a full `pending_batch` through the persistent [`GitVerifyPool`] (`BulkPool` +
  /// remote shards) with multi-credit dynamic worker scheduling and bounded cooperative stealing
  /// (R3, R8, R9).
  async fn dispatch_more_batch<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    batch_counter: &'static str,
    allow_steal: bool,
  ) -> Option<()> {
    self.verify_pool.ensure_workers(meta);
    if !self.verify_pool.has_parallel_workers() {
      self.flush_all_in_flight(lender, false).await?;
      self.flush_pending_blocking(lender, meta).await?;
      return Some(());
    }
    let credits = pipeline_in_flight_credits(self.effective_verify_shards(meta));
    let batch_bytes = self.pending_batch.bytes();
    if self.verify_pool.in_flight_len() >= credits
      || self.in_flight_total_bytes().saturating_add(batch_bytes) > meta.window_budget
    {
      self.drain_ready_in_flight(lender)?;
    }
    while !self.verify_pool.is_empty()
      && (self.verify_pool.in_flight_len() >= credits
        || self.in_flight_total_bytes().saturating_add(batch_bytes) > meta.window_budget)
    {
      self.flush_front_in_flight(lender, allow_steal).await?;
    }
    self.launch_pending_raw(meta, LaunchMode::RemoteAsync)?;
    let _ = crate::state::with_state(|state| state.count(batch_counter, 1));
    Some(())
  }

  /// Lazily initializes [`RawInflatePump`] inline for small packs (caching `promote_bytes` inside
  /// `InlineInflateState` to avoid repeated `dispatch_meta` / `state.shards.clone()` on subsequent
  /// TCP chunks) and promotes to a dedicated parked `BulkPool` helper once `bytes_fed + chunk_len`
  /// crosses `min(meta.group_bytes, pktline::MAX_DATA)` or emits a full batch (zero thread-wakeup
  /// or channel overhead on tiny incremental pushes; R3, R8).
  async fn ensure_inflate_pump<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    chunk_len: usize,
  ) -> Option<()> {
    let chunk_u64 = u64::try_from(chunk_len).unwrap_or(u64::MAX);
    if let Some(pump) = self.inflate_pump.as_mut() {
      if pump.try_promote_dedicated(chunk_u64).await {
        let _ = crate::state::with_state(|state| state.count(PUSH_DEDICATED_INFLATE_USED, 1));
      }
      return Some(());
    }
    let meta = lender.lend(|state| self.dispatch_meta(state))?;
    let promote_bytes = meta
      .group_bytes
      .min(u64::try_from(slates_git::pktline::MAX_DATA).unwrap_or(u64::MAX));
    let admission_left = self.admission.left();
    let compressed_divisor = PIPELINE_ROOM_DIVISOR.saturating_mul(PIPELINE_BUFFERS);
    let compressed_budget = admission_left.checked_div(compressed_divisor).unwrap_or(0);
    self.whole_compressed.set_budget(compressed_budget);
    let raw_batch_cap = self.shadow_free_batch_target(&meta);
    let (pump, dedicated) = if chunk_u64 >= promote_bytes {
      RawInflatePump::start(
        meta.format,
        admission_left,
        compressed_budget,
        meta.window_budget,
        raw_batch_cap,
        promote_bytes,
      )
      .await
    } else {
      (
        RawInflatePump::start_inline(
          meta.format,
          admission_left,
          compressed_budget,
          meta.window_budget,
          raw_batch_cap,
          promote_bytes,
        ),
        false,
      )
    };
    if dedicated {
      let _ = crate::state::with_state(|state| state.count(PUSH_DEDICATED_INFLATE_USED, 1));
    }
    self.inflate_pump = Some(pump);
    Some(())
  }

  /// Pops one ready event from `self.inflate_pump` without blocking.
  fn try_recv_inflate_event(&mut self) -> TryInflateRecv {
    match self.inflate_pump.as_mut() {
      Some(pump) => pump.try_recv_event(),
      None => TryInflateRecv::Empty,
    }
  }

  /// Feeds `pack_slice` into `self.inflate_pump`, draining backpressured events cooperatively so
  /// input-full and output-full can never deadlock even on high-ratio zip streams, and failing
  /// cleanly (`None`) if the dedicated helper aborts before emitting a terminal event.
  async fn feed_inflate_chunk<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    pack_slice: &[u8],
  ) -> Option<Option<Result<bool, PushFailed>>> {
    while !self
      .inflate_pump
      .as_mut()
      .is_none_or(|pump| pump.try_push_chunk(pack_slice))
    {
      let wait = self.inflate_pump.as_mut()?.wait_next().await;
      match wait {
        PumpWait::InputSlotFree => {}
        PumpWait::Event(ev) => {
          if let Some(done) = self.handle_inflate_event(lender, ev).await? {
            return Some(Some(done));
          }
        }
        PumpWait::Closed => break,
        PumpWait::Aborted => {
          self.clear_pipeline();
          return None;
        }
      }
    }
    loop {
      match self.try_recv_inflate_event() {
        TryInflateRecv::Event(ev) => {
          if let Some(done) = self.handle_inflate_event(lender, ev).await? {
            return Some(Some(done));
          }
        }
        TryInflateRecv::Empty => break,
        TryInflateRecv::Aborted => {
          self.clear_pipeline();
          return None;
        }
      }
    }
    Some(None)
  }

  /// Handles one [`InflateEvent`] emitted by `self.inflate_pump`: ingests raw batches into the
  /// parallel `Whole` verify pool and `Reader::waiting`, returns output byte credits immediately
  /// after ingestion, or finishes the pack on `Done`/`Failed` or fatal header/entry refusal.
  async fn handle_inflate_event<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    event: InflateEvent,
  ) -> Option<Option<Result<bool, PushFailed>>> {
    match event {
      InflateEvent::Batch(batch) => {
        let batch_bytes = batch.payload_bytes;
        let failed = self.ingest_raw_batch(lender, batch).await?;
        if failed {
          self.inflate_pump = None;
          let fallback = self.deferred_error.unwrap_or((
            slates_git::entry::PACK_HEADER_LEN,
            slates_git::unpack::Refusal::Truncated { at: 0 },
          ));
          let finished = self
            .finish_raw_pipelined_pack(lender, Err(fallback))
            .await?;
          return Some(Some(finished));
        }
        if let Some(pump) = self.inflate_pump.as_mut() {
          pump.return_batch_credit(batch_bytes);
        }
        Some(None)
      }
      InflateEvent::Done { checksum, at } => {
        self.inflate_pump = None;
        let finished = self
          .finish_raw_pipelined_pack(lender, Ok((checksum, at)))
          .await?;
        Some(Some(finished))
      }
      InflateEvent::Failed(err_at, refusal) => {
        self.inflate_pump = None;
        self.record_deferred_error(err_at, refusal);
        let finished = self
          .finish_raw_pipelined_pack(lender, Err((err_at, refusal)))
          .await?;
        Some(Some(finished))
      }
    }
  }

  /// Ingests one bounded [`slates_git::unpack::RawBatch`] onto Shard 0, dispatching full `Whole`
  /// batches immediately onto the parallel [`GitVerifyPool`] and stopping immediately (`Ok(true)`)
  /// on `begin_raw_pack` or `ingest_raw_entry` refusal so later entries never grow uncharged
  /// `Reader::entries`.
  async fn ingest_raw_batch<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    batch: slates_git::unpack::RawBatch,
  ) -> Option<bool> {
    let slates_git::unpack::RawBatch {
      objects_declared,
      entries,
      compressed_wholes,
      ..
    } = batch;
    let (meta, header_failed) = lender.lend(|state| {
      let began = slates_rt::futures::now_ns();
      let meta = self.dispatch_meta(state);
      let mut header_failed = false;
      if let Some(objects) = objects_declared
        && let Err(refusal) = self.session.begin_raw_pack(objects, &mut self.admission)
      {
        self.record_deferred_error(slates_git::entry::PACK_HEADER_LEN, refusal);
        header_failed = true;
      }
      if !header_failed {
        self.whole_compressed.push_chunk(
          compressed_wholes,
          &entries,
          &mut self.admission,
          meta.window_budget,
        );
      }
      state.count(
        PUSH_PHASE_INPUT_NS,
        slates_rt::futures::now_ns().saturating_sub(began),
      );
      (meta, header_failed)
    })?;
    if header_failed {
      return Some(true);
    }
    let batch_start_entries = self.session.entries_len();
    let mut iter = entries.into_iter().peekable();
    let mut reclaimed_for_current = false;
    while iter.peek().is_some() {
      match lender.lend(|state| {
        self.ingest_raw_slice_on_shard(state, &mut iter, &meta, reclaimed_for_current)
      })? {
        RawSliceStop::Done => {
          reclaimed_for_current = false;
        }
        RawSliceStop::DispatchWhole => {
          reclaimed_for_current = false;
          self.dispatch_raw_whole_slice(lender, &meta).await?;
        }
        RawSliceStop::TightOfs => {
          reclaimed_for_current = false;
          self.flush_tight_ofs_midstream(lender, &meta).await?;
        }
        RawSliceStop::ReclaimForEntry(needed) => {
          reclaimed_for_current = true;
          self.reclaim_for_raw_entry(lender, &meta, needed).await?;
        }
        RawSliceStop::Failed => return Some(true),
      }
    }
    self
      .pump_streaming_ofs_deltas(lender, &meta, batch_start_entries)
      .await?;
    Some(false)
  }

  /// Dispatches one full pending `Whole` batch onto `GitVerifyPool`, flushes any oversized
  /// in-flight batch, and records elapsed input-flush time.
  async fn dispatch_raw_whole_slice<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
  ) -> Option<()> {
    let began = slates_rt::futures::now_ns();
    self
      .dispatch_more_batch(lender, meta, PUSH_PHASE_INPUT_BATCHES, true)
      .await?;
    self.flush_oversized_in_flight(lender).await?;
    let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
    let _ = crate::state::with_state(|state| state.count(PUSH_PHASE_INPUT_FLUSH_NS, elapsed));
    Some(())
  }

  /// Non-blockingly settles completed `Whole` batches and `DeltaForestPool` trees during pack
  /// arrival and dispatches ready closed `OFS_DELTA` trees strictly before `cutoff_at` onto idle
  /// `BulkPool`/remote workers concurrently with [`RawInflatePump`] so all parallel workers stay
  /// saturated across the pack stream without splitting actively arriving chains.
  async fn pump_streaming_ofs_deltas<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    cutoff_at: usize,
  ) -> Option<()> {
    self.drain_ready_in_flight(lender)?;
    self.drain_ready_delta_trees(lender)?;
    if self.waiting_ofs_bytes < meta.group_bytes || cutoff_at == 0 {
      return Some(());
    }
    if !self.pending_batch.is_empty() && self.verify_pool.is_empty() {
      self
        .dispatch_more_batch(lender, meta, PUSH_PHASE_INPUT_BATCHES, true)
        .await?;
      self.drain_ready_in_flight(lender)?;
    }
    let under_queue_cap = !self.delta_pool.is_initialized()
      || self.delta_pool.pending_len() < self.delta_queue_cap(meta);
    if under_queue_cap && self.admission.left() > meta.window_budget {
      let _ = self
        .extract_and_stream_ofs_up_to(lender, meta, cutoff_at, false)
        .await?;
    }
    Some(())
  }

  /// Non-blockingly settles every already-completed delta tree from `self.delta_pool` on Shard 0
  /// and releases its admission holds immediately. Aborts cleanly (`None`) on worker pool failure.
  fn drain_ready_delta_trees<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<()> {
    loop {
      let next = match self.delta_pool.try_pop_ready_tree() {
        Ok(Some(item)) => item,
        Ok(None) => return Some(()),
        Err(()) => {
          self.clear_pipeline();
          return None;
        }
      };
      let (tree_id, verified) = next;
      let tree_holds = self.take_wave_holds(tree_id);
      lender.lend(|state| self.settle_delta_tree_on_shard(state, verified, tree_holds))?;
    }
  }

  /// Awaits and settles ONE completed delta tree from `self.delta_pool` on Shard 0, releasing its
  /// holds and returning the settled object count (`None` on pool abort or shard-lend failure).
  async fn settle_one_delta_tree_blocking<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Option<u64>> {
    match self.delta_pool.next_tree().await {
      Ok(Some((tree_id, verified))) => {
        let tree_holds = self.take_wave_holds(tree_id);
        let tree_objects = u64::try_from(verified.items.len()).unwrap_or(u64::MAX);
        lender.lend(|state| self.settle_delta_tree_on_shard(state, verified, tree_holds))?;
        Some(Some(tree_objects))
      }
      Ok(None) => Some(None),
      Err(()) => {
        self.clear_pipeline();
        None
      }
    }
  }

  /// Extracts ready `OFS_DELTA` trees strictly before `limit_at` and progressively streams them
  /// with admission-charged roots and bounded per-worker slices into `self.delta_pool`.
  async fn extract_and_stream_ofs_up_to<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    limit_at: usize,
    allow_full_admission: bool,
  ) -> Option<bool> {
    let extracted = match self.session.extract_ofs_delta_forest_up_to(limit_at) {
      Ok(trees) => trees,
      Err((at, refusal)) => {
        self.record_deferred_error(at, refusal);
        return Some(false);
      }
    };
    if extracted.is_empty() {
      return Some(false);
    }
    let extracted_bytes = extracted
      .iter()
      .fold(0u64, |acc, tree| acc.saturating_add(tree.delta_bytes));
    self.waiting_ofs_bytes = self.waiting_ofs_bytes.saturating_sub(extracted_bytes);
    self
      .stream_delta_trees_into_pool(lender, meta, extracted, allow_full_admission)
      .await?;
    Some(true)
  }

  /// Whether any active pipeline queue or waiting `OFS_DELTA` slot holds reclaimable admission.
  fn has_reclaimable_pipeline_holds(&self) -> bool {
    !self.verify_pool.is_empty()
      || !self.pending_batch.is_empty()
      || self.delta_pool.has_work()
      || self.waiting_ofs_bytes > 0
  }

  /// Returns `Some(needed)` when `peeked` needs more admission than currently free and active
  /// pipeline or waiting `OFS_DELTA` holds can be reclaimed first.
  fn entry_needs_pipeline_reclaim(
    &self,
    peeked: &slates_git::unpack::RawEntry,
    skip_reclaim: bool,
  ) -> Option<u64> {
    if skip_reclaim {
      return None;
    }
    let needed = u64::try_from(peeked.payload.len()).unwrap_or(u64::MAX);
    (self.admission.left() < needed && self.has_reclaimable_pipeline_holds()).then_some(needed)
  }

  /// Owner-shard inner ingestion loop: feeds raw entries into `Session`/`Reader` until `iter`
  /// empties, `pending_batch` crosses `batch_target`, tight admission requires reclaiming live
  /// pipeline/cache holds or flushing waiting `OFS_DELTA` holds mid-stream, or an entry fails
  /// validation/admission.
  fn ingest_raw_slice_on_shard(
    &mut self,
    state: &mut ShardState,
    iter: &mut core::iter::Peekable<std::vec::IntoIter<slates_git::unpack::RawEntry>>,
    meta: &DispatchMeta,
    already_reclaimed: bool,
  ) -> RawSliceStop {
    let began = slates_rt::futures::now_ns();
    let target = self.shadow_free_batch_target(meta);
    let mut stop = RawSliceStop::Done;
    let mut skip_reclaim = already_reclaimed;
    while let Some(peeked) = iter.peek() {
      if let Some(needed) = self.entry_needs_pipeline_reclaim(peeked, skip_reclaim) {
        stop = RawSliceStop::ReclaimForEntry(needed);
        break;
      }
      skip_reclaim = false;
      let Some(entry) = iter.next() else {
        break;
      };
      let entry_offset = entry.offset;
      let is_ofs_delta = matches!(
        entry.representation,
        slates_git::entry::Representation::OfsDelta { .. }
      );
      let payload_len = u64::try_from(entry.payload.len()).unwrap_or(u64::MAX);
      match self.ingest_one_raw_entry(entry) {
        Ok(Some(unverified)) => {
          self.pending_batch.push(unverified);
          if self.pending_batch.bytes() >= target {
            stop = RawSliceStop::DispatchWhole;
            break;
          }
        }
        Ok(None) => {
          if is_ofs_delta {
            self.waiting_ofs_bytes = self.waiting_ofs_bytes.saturating_add(payload_len);
          }
          if (self.waiting_ofs_bytes > 0 || self.delta_pool.has_work())
            && self.admission.left() <= meta.window_budget
          {
            stop = RawSliceStop::TightOfs;
            break;
          }
        }
        Err(refusal) => {
          let at = refusal.pack_offset().unwrap_or(entry_offset);
          self.record_deferred_error(at, refusal);
          stop = RawSliceStop::Failed;
          break;
        }
      }
    }
    #[cfg(test)]
    self.record_pipeline_peak();
    state.count(
      PUSH_PHASE_INPUT_NS,
      slates_rt::futures::now_ns().saturating_sub(began),
    );
    stop
  }

  /// Ingests one [`slates_git::unpack::RawEntry`] into `self.session`, automatically yielding
  /// optional [`WholeCompressedArena`] and `TreeEdgeSet` holds on tight admission so razor-thin
  /// admission budgets never fail spuriously.
  fn ingest_one_raw_entry(
    &mut self,
    entry: slates_git::unpack::RawEntry,
  ) -> Result<Option<slates_git::unpack::Unverified>, slates_git::unpack::Refusal> {
    let needed = u64::try_from(entry.payload.len()).unwrap_or(u64::MAX);
    self.reclaim_optional_caches(needed);
    self.session.ingest_raw_entry(entry, &mut self.admission)
  }

  /// Flushes in-flight `Whole` batches, drains active streaming delta trees, and resolves ready
  /// `OFS_DELTA` trees mid-stream when tight `Admission` leaves less than one window of headroom,
  /// clearing [`WholeCompressedArena`] only if draining active waves did not restore headroom.
  async fn flush_tight_ofs_midstream<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
  ) -> Option<()> {
    self.drain_delta_pool_blocking(lender, true).await?;
    self.flush_all_in_flight(lender, true).await?;
    self.flush_pending_blocking(lender, meta).await?;
    if self.admission.left() <= meta.window_budget && !self.whole_compressed.is_empty() {
      self.whole_compressed.clear(&mut self.admission);
    }
    self.run_ofs_delta_forest(lender, meta, true, false).await?;
    self.waiting_ofs_bytes = 0;
    Some(())
  }

  /// Finishes raw pack intake: drains all remaining `Whole` verification batches across parallel
  /// workers, executes Pass 2A parallel `OFS_DELTA` forest DFS across all workers (including the
  /// freed inflate helper), enforces deterministic `min-offset` refusal precedence, and completes
  /// the pack on Shard 0.
  async fn finish_raw_pipelined_pack<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    terminal: Result<(ObjectId, u64), (u64, slates_git::unpack::Refusal)>,
  ) -> Option<Result<bool, PushFailed>> {
    let began = slates_rt::futures::now_ns();
    self.end_pack_hashing(lender).await?;
    let meta = lender.lend(|state| self.dispatch_meta(state))?;
    self.flush_final_whole_batches(lender, &meta).await?;
    self.run_ofs_delta_forest(lender, &meta, true, true).await?;
    self.whole_compressed.clear(&mut self.admission);
    self.waiting_ofs_bytes = 0;
    self.hash_pack_windows(lender, true).await?;
    lender.lend(|state| self.flush_bulk_stats(state))?;
    let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
    let _ = crate::state::with_state(|state| state.count(PUSH_PHASE_END_FLUSH_NS, elapsed));
    let read = match self.deferred_error.take() {
      Some((_, err)) => {
        self.session.release_waiting_holds(&mut self.admission);
        Err(err)
      }
      None => match terminal {
        Ok((checksum, at)) => {
          self.session.complete_raw_trailer(checksum, at);
          Ok(())
        }
        Err((_, err)) => {
          self.session.release_waiting_holds(&mut self.admission);
          Err(err)
        }
      },
    };
    lender.lend(|state| self.finish_deferred_on_shard(state, read))
  }

  /// Enqueues any tail `pending_batch` and drains all in-flight `Whole` verification batches in
  /// strict pack order, spawning remote workers only when the tail reaches `meta.window_bytes` on
  /// a multi-shard daemon (preserving 1-shard R8 local verification).
  async fn flush_final_whole_batches<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
  ) -> Option<()> {
    if !self.pending_batch.is_empty() {
      let mode =
        if self.pending_batch.bytes() >= meta.window_bytes && verify_pool::has_remote_shard(meta) {
          LaunchMode::RemoteSync
        } else {
          LaunchMode::Local
        };
      self.launch_pending_raw(meta, mode)?;
    }
    self.flush_all_in_flight(lender, true).await
  }

  /// Pass 2A: extracts all remaining `OFS_DELTA` dependency trees rooted at settled entries,
  /// streams compressed (or quarantined) roots progressively, and drains [`DeltaForestPool`] to
  /// completion (looping if a settling parent unblocks a waiting child).
  async fn run_ofs_delta_forest<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    count_as_input: bool,
    clear_compressed: bool,
  ) -> Option<()> {
    loop {
      let _ = self
        .extract_and_stream_ofs_up_to(lender, meta, usize::MAX, true)
        .await?;
      if !self.delta_pool.has_work() {
        break;
      }
      self
        .drain_delta_pool_blocking(lender, count_as_input)
        .await?;
    }
    if clear_compressed {
      self.whole_compressed.clear(&mut self.admission);
    }
    self.release_wave_holds();
    Some(())
  }

  /// Derived inline single-tree delta byte ceiling for `meta`, sized from measured SHA-1/MD5
  /// digest throughput over [`crate::config::PROVISION_FLOOR_NS`] and capped by `meta.group_bytes`.
  fn inline_delta_cap(&self, meta: &DispatchMeta) -> u64 {
    compute_inline_delta_bytes(self.svn_digest_bytes_per_second, meta.group_bytes)
  }

  /// Executes a single small sub-quantum delta tree inline on Shard 0 (or enqueues it if its
  /// reconstructed `min_need` or `total_work` reaches `self.inline_delta_cap(meta)`), returning
  /// `Some(true)` when handled.
  async fn try_stream_single_delta_tree<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    reserve: u64,
    extracted: &mut Vec<slates_git::unpack::ExtractedDeltaTree>,
  ) -> Option<bool> {
    let inline_cap = self.inline_delta_cap(meta);
    if self.delta_pool.is_initialized()
      || extracted.len() != 1
      || !extracted
        .first()
        .is_some_and(|tree| tree.delta_bytes < inline_cap)
    {
      return Some(false);
    }
    let Some(mut tree) = extracted.pop() else {
      return Some(true);
    };
    let tree_holds = core::mem::take(&mut tree.holds);
    let Some((root_bytes, root_hold)) = self.load_tree_root_charged(lender, meta, &tree).await?
    else {
      self.release_holds(tree_holds);
      return Some(true);
    };
    let min_need =
      slates_git::receive::VerifiedDeltaTree::min_worker_admission(&tree.nodes, &root_bytes);
    let total_work =
      slates_git::receive::VerifiedDeltaTree::total_work_bytes(&tree.nodes, &root_bytes);
    if min_need < inline_cap && total_work < inline_cap {
      self
        .run_single_tree_inline(
          lender,
          meta,
          reserve,
          (tree, root_bytes, root_hold, tree_holds),
        )
        .await?;
      return Some(true);
    }
    let queue_cap = self.delta_queue_cap(meta);
    self
      .enqueue_with_worker_slice(
        lender,
        meta,
        (queue_cap, reserve),
        (tree, root_bytes, root_hold, tree_holds),
      )
      .await?;
    Some(true)
  }

  /// Drains ready trees, waits for queue room below `queue_cap`, charges `tree`'s root, and
  /// enqueues `tree` into `self.delta_pool`.
  async fn stream_one_delta_tree<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    (queue_cap, reserve): (usize, u64),
    mut tree: slates_git::unpack::ExtractedDeltaTree,
  ) -> Option<()> {
    self.drain_ready_delta_trees(lender)?;
    while self.wave_holds.len() >= queue_cap {
      let _ = self.settle_one_delta_tree_blocking(lender).await?;
    }
    let tree_holds = core::mem::take(&mut tree.holds);
    let Some((root_bytes, root_hold)) = self.load_tree_root_charged(lender, meta, &tree).await?
    else {
      self.release_holds(tree_holds);
      return Some(());
    };
    self
      .enqueue_with_worker_slice(
        lender,
        meta,
        (queue_cap, reserve),
        (tree, root_bytes, root_hold, tree_holds),
      )
      .await
  }

  /// Progressively loads admission-charged roots and dispatches `extracted` trees LPT-heaviest
  /// first into `self.delta_pool`, bounding materialized roots to `O(workers)` and reserving an
  /// explicit `worker_admission` hold per active tree so `W` parallel workers never multiply push
  /// `Admission`. A single small sub-quantum tree runs directly on Shard 0 without spawning
  /// remote delta workers.
  async fn stream_delta_trees_into_pool<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    mut extracted: Vec<slates_git::unpack::ExtractedDeltaTree>,
    allow_full_admission: bool,
  ) -> Option<()> {
    let reserve = if allow_full_admission {
      0
    } else {
      meta.window_budget
    };
    if self
      .try_stream_single_delta_tree(lender, meta, reserve, &mut extracted)
      .await?
    {
      return Some(());
    }
    extracted.sort_unstable_by_key(|tree| core::cmp::Reverse(tree.delta_bytes));
    let queue_cap = self.delta_queue_cap(meta);
    for tree in extracted {
      self
        .stream_one_delta_tree(lender, meta, (queue_cap, reserve), tree)
        .await?;
    }
    Some(())
  }

  /// Lazily initializes `self.delta_pool` and returns the bounded in-flight tree queue cap.
  fn delta_queue_cap(&mut self, meta: &DispatchMeta) -> usize {
    self
      .delta_pool
      .ensure_ready(meta)
      .saturating_mul(PIPELINE_IN_FLIGHT_CREDITS)
      .max(PIPELINE_IN_FLIGHT_CREDITS)
  }

  /// Releases a temporary vector of holds back to `self.admission`.
  fn release_holds(&mut self, holds: Vec<slates_git::Hold>) {
    for hold in holds {
      self.admission.release(hold);
    }
  }

  /// Reclaims optional caches ([`WholeCompressedArena`] and `TreeEdgeSet`) when `self.admission`
  /// still has fewer than `needed` bytes available after draining active work.
  fn reclaim_optional_caches(&mut self, needed: u64) {
    if self.admission.left() < needed {
      self.whole_compressed.clear(&mut self.admission);
    }
    if self.admission.left() < needed {
      self.session.invalidate_tree_edges(&mut self.admission);
    }
  }

  /// Drains active pipeline queues (`delta_pool`, `verify_pool`, `pending_batch`) until
  /// `self.admission.left()` covers `needed` (preserving `reserve` while draining `delta_pool`).
  async fn reclaim_active_pipeline<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    needed: u64,
    reserve: u64,
  ) -> Option<()> {
    while self.admission.left().saturating_sub(reserve) < needed && self.delta_pool.has_work() {
      let _ = self.settle_one_delta_tree_blocking(lender).await?;
    }
    if self.admission.left() < needed {
      self.flush_all_in_flight(lender, true).await?;
    }
    if self.admission.left() < needed {
      self.flush_pending_blocking(lender, meta).await?;
    }
    Some(())
  }

  /// Reclaims in-flight and optional admission holds in ascending order of destructiveness until
  /// `self.admission.left()` covers `needed`: drains active `delta_pool` waves (preserving
  /// `reserve` while draining), flushes un-settled `verify_pool` and `pending_batch` `Whole`
  /// holds (streaming Pass 2A), clears optional [`WholeCompressedArena`], and finally invalidates
  /// optional `TreeEdgeSet` (`connect.rs` fallback contract).
  async fn reclaim_admission_for_delta<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    needed: u64,
    reserve: u64,
  ) -> Option<()> {
    self
      .reclaim_active_pipeline(lender, meta, needed, reserve)
      .await?;
    self.reclaim_optional_caches(needed);
    Some(())
  }

  /// Reclaims active pipeline holds (`delta_pool`, `verify_pool`, `pending_batch`), resolvable
  /// waiting `OFS_DELTA` holds, and optional caches (`WholeCompressedArena`, `TreeEdgeSet`) in
  /// ascending order of destructiveness until `self.admission.left()` covers `needed`.
  async fn reclaim_for_raw_entry<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    needed: u64,
  ) -> Option<()> {
    self
      .reclaim_active_pipeline(lender, meta, needed, 0)
      .await?;
    if self.admission.left() < needed && self.waiting_ofs_bytes > 0 {
      self.run_ofs_delta_forest(lender, meta, true, false).await?;
      self.waiting_ofs_bytes = 0;
    }
    self.reclaim_optional_caches(needed);
    Some(())
  }

  /// Reclaims live pipeline and optional cache holds before `input_request_step_on_shard` ->
  /// `Session::note_pack_bytes` whenever `self.admission.left() < bytes_u64`, preserving serial
  /// `Session::input_into` admission headroom across multi-chunk pushes.
  async fn reclaim_for_incoming_chunk<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    bytes_u64: u64,
  ) -> Option<()> {
    if self.admission.left() >= bytes_u64 {
      return Some(());
    }
    if self.has_reclaimable_pipeline_holds() {
      let meta = lender.lend(|state| self.dispatch_meta(state))?;
      return self.reclaim_for_raw_entry(lender, &meta, bytes_u64).await;
    }
    if !self.whole_compressed.is_empty() || self.session.has_tree_edges() {
      self.reclaim_optional_caches(bytes_u64);
    }
    Some(())
  }

  /// Computes a non-starving `worker_admission` hold for `tree`: slices available headroom across
  /// remaining `queue_cap` slots (`free_slots`), caps to `min_need` for `Kind::Blob` (which never
  /// retains bytes in `Recent`) and `min_need + sum(target_bytes)` for non-`Blob` trees so active
  /// trees never lock up excess admission or starve subsequent `WholeCompressedArena` lookups.
  fn compute_delta_worker_admission(
    tree: &slates_git::unpack::ExtractedDeltaTree,
    min_need: u64,
    available: u64,
    free_slots: usize,
  ) -> u64 {
    let per_slot = available
      .checked_div(u64::try_from(free_slots.max(1)).unwrap_or(1))
      .unwrap_or(0);
    let max_useful = if tree.root_kind == slates_git::object_name::Kind::Blob {
      min_need
    } else {
      let target_sum = tree.nodes.iter().fold(0u64, |acc, node| {
        let target = slates_git::delta::sizes(&node.delta).map_or(0, |(sizes, _)| sizes.target);
        acc.saturating_add(target)
      });
      min_need.saturating_add(target_sum)
    };
    per_slot.min(max_useful).max(min_need.min(available))
  }

  /// Releases a `Compressed` root hold and falls back to loading the uncompressed `Raw` root from
  /// quarantine when post-reclamation admission still cannot cover `Compressed`'s `min_need`.
  async fn fallback_compressed_root_to_raw<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    reserve: u64,
    tree: &slates_git::unpack::ExtractedDeltaTree,
    root_hold: slates_git::Hold,
  ) -> Option<
    Option<(
      slates_git::unpack::DeltaTreeRootBytes,
      slates_git::Hold,
      u64,
    )>,
  > {
    self.admission.release(root_hold);
    let Some((raw_bytes, raw_hold)) = self.load_raw_root_charged(lender, meta, tree).await? else {
      return Some(None);
    };
    let min_need =
      slates_git::receive::VerifiedDeltaTree::min_worker_admission(&tree.nodes, &raw_bytes);
    self
      .reclaim_admission_for_delta(lender, meta, min_need, reserve)
      .await?;
    Some(Some((raw_bytes, raw_hold, min_need)))
  }

  /// Reclaims admission for `tree`, falls back cleanly from `Compressed` to `Raw` if post-reclaim
  /// headroom still cannot fit `Compressed`'s `min_need`, holds the derived `worker_admission`
  /// slice, and builds the ready [`slates_git::unpack::DeltaTreeTask`] + combined holds.
  async fn prepare_delta_task_admission<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    (reserve, queue_cap): (u64, Option<usize>),
    (tree, mut root_bytes, mut root_hold, mut tree_holds): (
      slates_git::unpack::ExtractedDeltaTree,
      slates_git::unpack::DeltaTreeRootBytes,
      slates_git::Hold,
      Vec<slates_git::Hold>,
    ),
  ) -> Option<Option<(slates_git::unpack::DeltaTreeTask, Vec<slates_git::Hold>)>> {
    let mut min_need =
      slates_git::receive::VerifiedDeltaTree::min_worker_admission(&tree.nodes, &root_bytes);
    self
      .reclaim_admission_for_delta(lender, meta, min_need, reserve)
      .await?;
    if self.admission.left() < min_need
      && matches!(
        root_bytes,
        slates_git::unpack::DeltaTreeRootBytes::Compressed { .. }
      )
    {
      drop(root_bytes);
      let Some((raw_bytes, raw_hold, raw_min_need)) = self
        .fallback_compressed_root_to_raw(lender, meta, reserve, &tree, root_hold)
        .await?
      else {
        self.release_holds(tree_holds);
        return Some(None);
      };
      root_bytes = raw_bytes;
      root_hold = raw_hold;
      min_need = raw_min_need;
    }
    tree_holds.push(root_hold);
    let free_slots = queue_cap.map_or(1, |cap| cap.saturating_sub(self.wave_holds.len()).max(1));
    let mut available = self.admission.left().saturating_sub(reserve);
    if available < min_need {
      available = self.admission.left();
    }
    let worker_admission =
      Self::compute_delta_worker_admission(&tree, min_need, available, free_slots);
    let worker_hold = match self.admission.hold(worker_admission) {
      Ok(hold) => hold,
      Err(past) => {
        let first_offset = tree
          .nodes
          .first()
          .map_or(tree.root_offset.unwrap_or(0), |node| node.offset);
        self.record_deferred_error(
          first_offset,
          slates_git::unpack::Refusal::PastAdmission(past),
        );
        self.release_holds(tree_holds);
        return Some(None);
      }
    };
    tree_holds.push(worker_hold);
    if matches!(
      root_bytes,
      slates_git::unpack::DeltaTreeRootBytes::Compressed { .. }
    ) {
      let _ = crate::state::with_state(|state| state.count(PUSH_COMPRESSED_ROOT_HITS, 1));
    }
    let task = slates_git::unpack::DeltaTreeTask {
      format: meta.format,
      worker_admission,
      room: meta.room,
      root_at: tree.root_at,
      root_offset: tree.root_offset,
      root_kind: tree.root_kind,
      root_id: tree.root_id,
      root_depth: tree.root_depth,
      root_bytes,
      nodes: tree.nodes,
      weight: tree.delta_bytes.max(1),
    };
    Some(Some((task, tree_holds)))
  }

  /// Executes one sub-quantum delta tree directly on Shard 0 through the exact same
  /// `verify_delta_tree` + `settle_delta_tree_on_shard` path without spawning remote workers.
  async fn run_single_tree_inline<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    reserve: u64,
    (tree, root_bytes, root_hold, tree_holds): (
      slates_git::unpack::ExtractedDeltaTree,
      slates_git::unpack::DeltaTreeRootBytes,
      slates_git::Hold,
      Vec<slates_git::Hold>,
    ),
  ) -> Option<()> {
    let Some((task, tree_holds)) = self
      .prepare_delta_task_admission(
        lender,
        meta,
        (reserve, None),
        (tree, root_bytes, root_hold, tree_holds),
      )
      .await?
    else {
      return Some(());
    };
    let verified = slates_git::receive::verify_delta_tree(task);
    lender.lend(|state| self.settle_delta_tree_on_shard(state, verified, tree_holds))
  }

  /// Reserves a real `worker_admission` hold sliced across remaining `queue_cap` slots (reclaiming
  /// active waves, un-flushed `Whole` batches, and optional caches first, and falling back from
  /// `Compressed` to `Raw` if needed), then enqueues the tree into `self.delta_pool`.
  async fn enqueue_with_worker_slice<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    (queue_cap, reserve): (usize, u64),
    (tree, root_bytes, root_hold, tree_holds): (
      slates_git::unpack::ExtractedDeltaTree,
      slates_git::unpack::DeltaTreeRootBytes,
      slates_git::Hold,
      Vec<slates_git::Hold>,
    ),
  ) -> Option<()> {
    let Some((task, tree_holds)) = self
      .prepare_delta_task_admission(
        lender,
        meta,
        (reserve, Some(queue_cap)),
        (tree, root_bytes, root_hold, tree_holds),
      )
      .await?
    else {
      return Some(());
    };
    let tree_id = self.delta_pool.enqueue_one(meta, task);
    self.insert_wave_holds(tree_id, tree_holds);
    Some(())
  }

  /// Attempts to serve `tree`'s root from [`WholeCompressedArena`] when `Compressed` fits within
  /// total recoverable admission (`left + wave_held_bytes + in_flight + pending + arena +
  /// tree_edges`), draining active waves/batches and invalidating optional `TreeEdgeSet` if needed
  /// before charging so active pipeline or cache holds never trigger spurious `Raw` fallbacks.
  async fn try_take_compressed_root_charged<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    tree: &slates_git::unpack::ExtractedDeltaTree,
  ) -> Option<Option<(slates_git::unpack::DeltaTreeRootBytes, slates_git::Hold)>> {
    let Some(root_offset) = tree.root_offset else {
      return Some(None);
    };
    let Some((compressed_len, uncompressed_len)) = self.whole_compressed.root_sizes(root_offset)
    else {
      return Some(None);
    };
    let min_need = slates_git::receive::VerifiedDeltaTree::min_worker_admission_for_root_charge(
      &tree.nodes,
      uncompressed_len,
    );
    let max_available = self
      .admission
      .left()
      .saturating_add(self.wave_held_bytes)
      .saturating_add(self.in_flight_total_bytes())
      .saturating_add(self.pending_batch.bytes())
      .saturating_add(self.whole_compressed.held_bytes())
      .saturating_add(self.session.tree_edges_held_bytes());
    if compressed_len.saturating_add(min_need) > max_available {
      return Some(None);
    }
    self
      .reclaim_active_pipeline(lender, meta, compressed_len, 0)
      .await?;
    if self.admission.left() < compressed_len {
      self.session.invalidate_tree_edges(&mut self.admission);
    }
    Some(
      self
        .whole_compressed
        .take_charged_root(root_offset, &mut self.admission),
    )
  }

  /// Charges `bytes` for a `Raw` delta root against `self.admission`, reclaiming active waves,
  /// un-flushed `Whole` batches, [`WholeCompressedArena`], and optional `TreeEdgeSet` holds before
  /// recording `PastAdmission`.
  async fn charge_raw_root_bytes<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    first_offset: u64,
    bytes: Vec<u8>,
  ) -> Option<Option<(slates_git::unpack::DeltaTreeRootBytes, slates_git::Hold)>> {
    let needed = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    self
      .reclaim_admission_for_delta(lender, meta, needed, 0)
      .await?;
    match self.admission.hold(needed) {
      Ok(hold) => Some(Some((
        slates_git::unpack::DeltaTreeRootBytes::Raw(bytes),
        hold,
      ))),
      Err(past) => {
        self.record_deferred_error(
          first_offset,
          slates_git::unpack::Refusal::PastAdmission(past),
        );
        Some(None)
      }
    }
  }

  /// Reads uncompressed root bytes for `tree` from [`intake::Quarantined::content`] on Shard 0
  /// guarded by `WaitOnce<u64>` and charges them against `self.admission`.
  async fn load_raw_root_charged<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    tree: &slates_git::unpack::ExtractedDeltaTree,
  ) -> Option<Option<(slates_git::unpack::DeltaTreeRootBytes, slates_git::Hold)>> {
    let _ = crate::state::with_state(|state| state.count(PUSH_RAW_ROOT_FALLBACKS, 1));
    let root_at = tree.root_at.unwrap_or(0);
    let root_id = tree.root_id;
    let first_offset = tree.nodes.first().map_or(0, |node| node.offset);
    let stopped = slates_git::away::WaitOnce::<u64>::default();
    let bytes = loop {
      let read = lender.lend(|state| self.read_quarantined_root(state, root_at, &root_id))?;
      match read {
        Ok(bytes) => break bytes,
        Err(Some(away)) if stopped.waits(Some(away)) => {
          self.bring_back_waited().await;
        }
        Err(_) => {
          let _ = self.waits.take();
          self.record_deferred_error(
            first_offset,
            slates_git::unpack::Refusal::DeltaBaseMissing {
              at: first_offset,
              base: root_id,
            },
          );
          return Some(None);
        }
      }
    };
    self
      .charge_raw_root_bytes(lender, meta, first_offset, bytes)
      .await
  }

  /// Loads root base bytes for one extracted tree charged against `self.admission`: checks
  /// immutable-offset [`WholeCompressedArena`] first (accounting for active `wave_held_bytes` and
  /// draining active holds before falling back to `Raw` only when `Compressed` genuinely exceeds
  /// total recoverable admission), then falls back to [`Self::load_raw_root_charged`].
  async fn load_tree_root_charged<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    tree: &slates_git::unpack::ExtractedDeltaTree,
  ) -> Option<Option<(slates_git::unpack::DeltaTreeRootBytes, slates_git::Hold)>> {
    if let Some(pair) = self
      .try_take_compressed_root_charged(lender, meta, tree)
      .await?
    {
      return Some(Some(pair));
    }
    self.load_raw_root_charged(lender, meta, tree).await
  }

  /// Reads uncompressed bytes of settled root `(root_at, root_id)` from quarantine on Shard 0;
  /// returns `Err(Some(away))` when a let-go window must be brought back (`Away`) or `Err(None)`
  /// if missing.
  fn read_quarantined_root(
    &mut self,
    state: &mut ShardState,
    root_at: usize,
    root_id: &ObjectId,
  ) -> Result<Vec<u8>, Option<u64>> {
    use slates_git::unpack::Contents as _;
    let Self {
      repository,
      quarantine,
      waits,
      ..
    } = self;
    with_room(state, |state| {
      let Some((content, git)) = state.vcs_stores.git_ref(*repository) else {
        return Err(None);
      };
      let quarantined = intake::Quarantined::new(
        quarantine.as_ref().map(GitPush::quarantine),
        content,
        (&git.repository, Some(waits)),
      );
      if let Some(cow) = quarantined.content(root_at, root_id) {
        return Ok(cow.into_owned());
      }
      Err(quarantined.content_away())
    })
  }

  /// Drains every pending and in-flight tree in `self.delta_pool`, settling each tree on Shard 0
  /// the instant its worker finishes so Shard 0 overlaps settlement continuously with all workers
  /// and peak live `VerifiedDeltaTree` memory stays bounded to `O(workers)`.
  async fn drain_delta_pool_blocking<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    count_as_input: bool,
  ) -> Option<()> {
    if !self.delta_pool.has_work() {
      return Some(());
    }
    let mut wave_objects = 0u64;
    while let Some(tree_objects) = self.settle_one_delta_tree_blocking(lender).await? {
      wave_objects = wave_objects.saturating_add(tree_objects);
    }
    lender.lend(|state| {
      if count_as_input {
        state.count(PUSH_PHASE_INPUT_BATCHES, 1);
      } else {
        state.count(PUSH_PHASE_RESOLVE_BATCHES, 1);
        state.count(PUSH_PHASE_RESOLVE_OBJECTS, wave_objects);
      }
      self.flush_bulk_stats(state);
    })?;
    Some(())
  }

  /// Settles one verified delta tree into `Session`, `Reader`, and `Quarantine` on Shard 0 and
  /// releases its raw delta admission holds.
  fn settle_delta_tree_on_shard(
    &mut self,
    state: &mut ShardState,
    tree: slates_git::receive::VerifiedDeltaTree,
    holds: Vec<slates_git::Hold>,
  ) {
    let began = slates_rt::futures::now_ns();
    let tree_objects = u64::try_from(tree.items.len()).unwrap_or(u64::MAX);
    let (settled, err) = {
      let Self {
        repository,
        session,
        admission,
        waits,
        ..
      } = self;
      with_room(state, |state| {
        let Some((content, git)) = state.vcs_stores.git_ref(*repository) else {
          return (Vec::new(), tree.first_error);
        };
        let indexed = IndexedObjects::new(&git.repository, content, admission.left()).noting(waits);
        session.settle_delta_tree(tree, &indexed, admission)
      })
    };
    if let Some((at, refusal)) = err {
      self.record_deferred_error(at, refusal);
    }
    self.admit_or_release_settled(state, settled);
    for hold in holds {
      self.admission.release(hold);
    }
    state.count(PUSH_PARALLEL_DELTA_TREES, 1);
    state.count(PUSH_PARALLEL_DELTA_OBJECTS, tree_objects);
    let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
    state.count(PUSH_PHASE_SETTLE_NS, elapsed);
    charge_step(state, self.repository, began, 0);
  }

  /// Hands the push the client's next `bytes`, offloading raw packfile inflate onto a dedicated
  /// parked `BulkPool` helper and pipelining SHA-1DC + BLAKE3 + `fsck` + commit/tag verification
  /// across parked `BulkPool` helpers and remote shards (R2, R3, R8, R9). Returns `None` if
  /// `lender` could not lend the shard or a worker channel closed mid-batch.
  pub(crate) async fn input_pipelined<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    bytes: &[u8],
  ) -> Option<Result<bool, PushFailed>> {
    self.flush_oversized_in_flight(lender).await?;
    let bytes_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    self.reclaim_for_incoming_chunk(lender, bytes_u64).await?;
    let step = match lender.lend(|state| self.input_request_step_on_shard(state, bytes))? {
      Ok(step) => step,
      Err(failed) => {
        self.clear_pipeline();
        return Some(Err(failed));
      }
    };
    match step {
      RawInputStep::Ready => Some(Ok(true)),
      RawInputStep::More => Some(Ok(false)),
      RawInputStep::PackBytes { pack_start } => {
        let pack = bytes.get(pack_start..).unwrap_or_default();
        self.read_pack_bytes(lender, pack).await
      }
    }
  }

  /// Reads `pack`, the next bytes of the push's pack: the windows they filled sent on to be hashed, and their entries
  /// inflated and verified beside the shard. What [`Self::input_pipelined`] answers.
  async fn read_pack_bytes<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    pack: &[u8],
  ) -> Option<Result<bool, PushFailed>> {
    self.hash_pack_windows(lender, false).await?;
    self.ensure_inflate_pump(lender, pack.len()).await?;
    let finished = self.feed_inflate_chunk(lender, pack).await?;
    Some(finished.unwrap_or(Ok(false)))
  }

  /// Whether the pack's bytes handed over so far are still being read beside the shard: the push then
  /// has more to do without another byte of its client's ([`Self::inflate_turn`]). An edge whose
  /// client may send nothing more must not wait for input alone meanwhile. git over SSH waits for its
  /// report with its channel open, so no end of input comes to ask what the pack came to.
  pub(crate) fn is_inflating(&self) -> bool {
    self
      .inflate_pump
      .as_ref()
      .is_some_and(RawInflatePump::is_at_work)
  }

  /// Waits for what the pack being read beside the shard comes to next, and takes that with whatever
  /// else is ready, unless `interrupted` resolves first, when nothing is taken and nothing is lost.
  /// `None` as [`Self::input_pipelined`] answers it.
  pub(crate) async fn inflate_turn<L: crate::vcs_http::git::ShardLender, T>(
    &mut self,
    lender: &mut L,
    interrupted: impl Future<Output = T>,
  ) -> Option<Result<InflateTurn<T>, PushFailed>> {
    let pump = self.inflate_pump.as_mut()?;
    let wait = match pump.wait_next_unless(interrupted).await {
      Ok(wait) => wait,
      Err(by) => return Some(Ok(InflateTurn::Interrupted(by))),
    };
    let mut ended = self.take_pump_wait(lender, wait).await?;
    if ended.is_none() {
      ended = self.feed_inflate_chunk(lender, &[]).await?;
    }
    Some(ended.unwrap_or(Ok(false)).map(InflateTurn::Taken))
  }

  /// Hands the pack's windows filled since the last call to the bulk helpers, and keeps those whose hashes came back:
  /// the wave under way goes on while the push reads, unless `all` of them are needed now.
  async fn hash_pack_windows<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    all: bool,
  ) -> Option<()> {
    while let Some(digests) = self.pack_hashing.turn(all).await {
      lender.lend(|state| {
        if let (Some(quarantine), false) = (self.quarantine.as_mut(), self.unadmitted.is_some())
          && let Err(refused) = quarantine.keep_pack_windows(state, digests)
        {
          self.unadmitted = Some(refused);
        }
      })?;
    }
    Some(())
  }

  /// Hands the pack's last window to the bulk helpers, its every byte read, and begins its hashing behind the windows
  /// before it ([`Self::hash_pack_windows`]).
  async fn end_pack_hashing<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<()> {
    lender.lend(|state| {
      if let (Some(quarantine), false) = (self.quarantine.as_mut(), self.unadmitted.is_some()) {
        match quarantine.end_pack_prehashed(state) {
          Ok(last) => self.pack_hashing.take_in(last),
          Err(refused) => self.unadmitted = Some(refused),
        }
      }
    })?;
    self.hash_pack_windows(lender, false).await
  }

  /// Submits EOF to `self.inflate_pump` and drains remaining inflate events until completion.
  async fn drain_inflate_eof<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Option<Result<bool, PushFailed>>> {
    while !self
      .inflate_pump
      .as_mut()
      .is_none_or(RawInflatePump::try_push_eof)
    {
      if let Some(done) = self.step_inflate_eof_wait(lender).await? {
        return Some(Some(done));
      }
    }
    while self.inflate_pump.is_some() {
      if let Some(done) = self.step_inflate_eof_wait(lender).await? {
        return Some(Some(done));
      }
    }
    Some(None)
  }

  /// Awaits one EOF drain wait event from `self.inflate_pump`.
  async fn step_inflate_eof_wait<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Option<Result<bool, PushFailed>>> {
    let wait = self.inflate_pump.as_mut()?.wait_next().await;
    self.take_pump_wait(lender, wait).await
  }

  /// Takes what one wait on `self.inflate_pump` came to: the push's outcome if it ended the pack, and
  /// `None` if the helper died before the pack's end.
  async fn take_pump_wait<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    wait: PumpWait,
  ) -> Option<Option<Result<bool, PushFailed>>> {
    match wait {
      PumpWait::InputSlotFree => Some(None),
      PumpWait::Event(ev) => self.handle_inflate_event(lender, ev).await,
      PumpWait::Closed => {
        self.inflate_pump = None;
        Some(None)
      }
      PumpWait::Aborted => {
        self.clear_pipeline();
        None
      }
    }
  }

  /// Flushes any pipelined inflate/verify/delta work and ends input on the owner shard.
  pub(crate) async fn end_pipelined<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Result<bool, PushFailed>> {
    if self.inflate_pump.is_some() {
      if let Some(done) = self.drain_inflate_eof(lender).await? {
        return Some(done);
      }
      if self.session.request().is_some() && self.session.is_checking() {
        return Some(Ok(true));
      }
    }
    let began = slates_rt::futures::now_ns();
    self.flush_all_in_flight(lender, true).await?;
    if !self.pending_batch.is_empty() {
      let meta = lender.lend(|state| self.dispatch_meta(state))?;
      self.flush_pending_blocking(lender, &meta).await?;
    }
    let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
    let _ = crate::state::with_state(|state| state.count(PUSH_PHASE_END_FLUSH_NS, elapsed));
    if let Some((_, err)) = self.deferred_error.take() {
      return lender.lend(|state| self.finish_deferred_on_shard(state, Err(err)));
    }
    lender.lend(|state| self.end(state))
  }

  /// Awaits and settles the oldest in-flight verification batch in exact pack order.
  async fn flush_front_in_flight<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    allow_steal: bool,
  ) -> Option<()> {
    #[cfg(test)]
    if !self.verify_pool.is_empty() {
      self.record_pipeline_peak();
    }
    if self.verify_pool.is_empty() {
      return Some(());
    }
    let Some(finished) = self.verify_pool.await_front_batch(allow_steal).await else {
      self.clear_pipeline();
      return None;
    };
    lender.lend(|state| self.settle_finished_on_shard(state, finished))?;
    Some(())
  }

  /// Drains and settles every in-flight batch in strict FIFO pack order.
  async fn flush_all_in_flight<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    allow_steal: bool,
  ) -> Option<()> {
    while !self.verify_pool.is_empty() {
      self.flush_front_in_flight(lender, allow_steal).await?;
    }
    Some(())
  }

  /// Moves `self.pending_batch` directly into `self.verify_pool` without retaining shadow copies
  /// (`has_shadow = false`: Pass 2A resolves all `OFS_DELTA` forests in parallel after `Whole`s).
  fn launch_pending_raw(&mut self, meta: &DispatchMeta, mode: LaunchMode) -> Option<()> {
    #[cfg(test)]
    self.record_pipeline_peak();
    let batch_bytes = self.pending_batch.bytes();
    let raw = self.pending_batch.take();
    if raw.is_empty() {
      return Some(());
    }
    match self.verify_pool.enqueue_batch(meta, mode, raw, batch_bytes) {
      Ok(concurrent) => {
        if concurrent {
          let _ = crate::state::with_state(|state| {
            state.count(PUSH_PIPELINE_CONCURRENT_BATCHES, 1);
          });
        }
        Some(())
      }
      Err(()) => {
        self.clear_pipeline();
        None
      }
    }
  }

  /// Snapshots routing and pacing metadata from `state` for [`Self::launch_pending_raw`].
  fn dispatch_meta(&self, state: &ShardState) -> DispatchMeta {
    let (window_bytes, quantum_ns, window_budget, group_bytes, quantum_slice_bytes) =
      self.pipeline_sizing(state);
    let room = state
      .vcs_stores
      .content()
      .map_or(0, ContentStore::room)
      .max(self.admission.left());
    DispatchMeta {
      origin: state.shard,
      shards: state.shards.clone(),
      quantum_ns,
      quantum_slice_bytes,
      window_bytes,
      window_budget,
      group_bytes,
      format: self.session.format(),
      room,
    }
  }

  /// Zero-allocation sizing snapshot `(window_bytes, quantum_ns, window_budget, group_bytes,
  /// quantum_slice_bytes)` computed on the owner shard without cloning `state.shards`.
  fn pipeline_sizing(&self, state: &ShardState) -> (u64, u64, u64, u64, u64) {
    let window_bytes = state
      .vcs_stores
      .content()
      .map_or(1, |content| u64::try_from(content.window()).unwrap_or(1))
      .max(1);
    let quantum_ns = state.config.step_quantum_ns();
    let shards = u64::try_from(state.shards.len().max(1)).unwrap_or(1);
    let window_budget = self.pipeline_window_budget(state, window_bytes, quantum_ns, shards);
    let quantum_group = state
      .config
      .archive_slice_bytes_within(crate::config::STEP_QUANTUM_CEILING_NS)
      .max(1);
    let group_bytes = compute_group_bytes(quantum_group, window_budget, shards);
    (
      window_bytes,
      quantum_ns,
      window_budget,
      group_bytes,
      quantum_group,
    )
  }

  /// Whether the pack's waiting deltas are still resolving (`State::Resolving`).
  pub(crate) fn is_resolving(&self) -> bool {
    self.session.is_resolving()
  }

  /// Derived single-window byte budget across concurrent pipeline buffers (`in_flight` and
  /// `pending_batch`).
  fn pipeline_window_budget(
    &self,
    state: &ShardState,
    window_bytes: u64,
    quantum_ns: u64,
    shards: u64,
  ) -> u64 {
    let ceiling_ns = slates_rt::futures::step_ceiling_ns().unwrap_or(quantum_ns);
    let rate_batch = state.config.archive_slice_bytes_within(ceiling_ns);
    compute_pipeline_window(rate_batch, shards, window_bytes, self.admission.left())
  }

  /// Effective parallel worker-plus-owner count across spinning shards and `BulkPool` helpers
  /// so 1-shard + `BulkPool` daemons overlap batch verification cleanly (R8).
  fn effective_verify_shards(&self, meta: &DispatchMeta) -> usize {
    let workers = if self.verify_pool.is_initialized() {
      self.verify_pool.parallel_worker_count()
    } else {
      meta
        .shards
        .len()
        .saturating_sub(1)
        .saturating_add(crate::bulk_pool::batch_worker_slots())
    };
    meta.shards.len().max(workers.saturating_add(1))
  }

  /// Derived per-batch target bytes for `self.pending_batch` under the shadow-free streaming
  /// pipeline.
  fn shadow_free_batch_target(&self, meta: &DispatchMeta) -> u64 {
    compute_shadow_free_batch_target(
      meta.window_budget,
      meta.group_bytes,
      self.effective_verify_shards(meta),
      self.in_flight_total_bytes(),
      meta.window_bytes,
    )
  }

  /// Pass 2B: resolves waiting `REF_DELTA` trees (including mixed `REF_DELTA -> OFS_DELTA` chains
  /// and thin-pack external repository bases) across all 17 cores in [`DeltaForestPool`],
  /// transitioning `State::Resolving -> State::Checking` cleanly once zero waiting deltas remain
  /// or on deterministic `min-offset` refusal.
  pub(crate) async fn resolve_step_pipelined<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Result<bool, PushFailed>> {
    let step_began = slates_rt::futures::now_ns();
    let result = self.resolve_step_pipelined_inner(lender).await;
    let elapsed = slates_rt::futures::now_ns().saturating_sub(step_began);
    let _ = crate::state::with_state(|state| state.count(PUSH_PHASE_RESOLVE_NS, elapsed));
    result
  }

  /// Inner body of [`Self::resolve_step_pipelined`].
  async fn resolve_step_pipelined_inner<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Result<bool, PushFailed>> {
    if let Some((_, err)) = self.deferred_error.take() {
      self.clear_pipeline();
      lender.lend(|state| self.finish_resolving_error_on_shard(state, err))?;
      return Some(Ok(true));
    }
    if !self.session.has_waiting_deltas() {
      return self.finish_resolving_empty(lender);
    }
    let meta = lender.lend(|state| self.dispatch_meta(state))?;
    if self.resolve_ref_forest_turn(lender, &meta).await? {
      return Some(Ok(false));
    }
    self.resolve_outside_forest_turn(lender, &meta).await
  }

  /// Runs one Pass 2B wave of in-pack `REF_DELTA` trees (and their `OFS_DELTA` descendants);
  /// returns `Some(true)` if progress was made and caller should loop again.
  async fn resolve_ref_forest_turn<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
  ) -> Option<bool> {
    let extracted = match self.session.extract_ref_delta_forest() {
      Ok(trees) => trees,
      Err((at, refusal)) => {
        self.record_deferred_error(at, refusal);
        return Some(true);
      }
    };
    if extracted.is_empty() {
      return Some(false);
    }
    self
      .stream_delta_trees_into_pool(lender, meta, extracted, true)
      .await?;
    self.drain_delta_pool_blocking(lender, false).await?;
    Some(true)
  }

  /// Executes a single small sub-quantum external-base tree inline on Shard 0 (or enqueues and
  /// drains it if its reconstructed `min_need` or `total_work` reaches `self.inline_delta_cap(meta)`),
  /// returning `Some(true)` when handled.
  async fn try_stream_single_outside_tree<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    trees: &mut Vec<(
      slates_git::unpack::ExtractedDeltaTree,
      Vec<u8>,
      slates_git::Hold,
    )>,
  ) -> Option<bool> {
    let inline_cap = self.inline_delta_cap(meta);
    if self.delta_pool.is_initialized()
      || trees.len() != 1
      || !trees
        .first()
        .is_some_and(|(tree, _, _)| tree.delta_bytes < inline_cap)
    {
      return Some(false);
    }
    let Some((mut tree, base_bytes, base_hold)) = trees.pop() else {
      return Some(true);
    };
    let tree_holds = core::mem::take(&mut tree.holds);
    let root_bytes = slates_git::unpack::DeltaTreeRootBytes::Raw(base_bytes);
    let min_need =
      slates_git::receive::VerifiedDeltaTree::min_worker_admission(&tree.nodes, &root_bytes);
    let total_work =
      slates_git::receive::VerifiedDeltaTree::total_work_bytes(&tree.nodes, &root_bytes);
    if min_need < inline_cap && total_work < inline_cap {
      self
        .run_single_tree_inline(lender, meta, 0, (tree, root_bytes, base_hold, tree_holds))
        .await?;
      return Some(true);
    }
    let queue_cap = self.delta_queue_cap(meta);
    self
      .enqueue_with_worker_slice(
        lender,
        meta,
        (queue_cap, 0),
        (tree, root_bytes, base_hold, tree_holds),
      )
      .await?;
    self.drain_delta_pool_blocking(lender, false).await?;
    Some(true)
  }

  /// Streams a wave of thin-pack external-base trees through `self.delta_pool` in LPT order (or
  /// executes a single sub-quantum tree directly on Shard 0 without spawning remote delta workers).
  async fn stream_outside_trees_into_pool<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
    mut trees: Vec<(
      slates_git::unpack::ExtractedDeltaTree,
      Vec<u8>,
      slates_git::Hold,
    )>,
  ) -> Option<()> {
    if self
      .try_stream_single_outside_tree(lender, meta, &mut trees)
      .await?
    {
      return Some(());
    }
    trees.sort_unstable_by_key(|entry| core::cmp::Reverse(entry.0.delta_bytes));
    let queue_cap = self.delta_queue_cap(meta);
    for (mut tree, base_bytes, base_hold) in trees {
      self.drain_ready_delta_trees(lender)?;
      while self.wave_holds.len() >= queue_cap {
        let _ = self.settle_one_delta_tree_blocking(lender).await?;
      }
      let tree_holds = core::mem::take(&mut tree.holds);
      self
        .enqueue_with_worker_slice(
          lender,
          meta,
          (queue_cap, 0),
          (
            tree,
            slates_git::unpack::DeltaTreeRootBytes::Raw(base_bytes),
            base_hold,
            tree_holds,
          ),
        )
        .await?;
    }
    self.drain_delta_pool_blocking(lender, false).await
  }

  /// Runs one Pass 2B wave of thin-pack external-base `REF_DELTA` trees, cooperatively bringing
  /// back `Away` windows or finishing with the deterministic earliest refusal (checking
  /// `deferred_error` before `first_unresolved_refusal` so `PastAdmission` is never swallowed).
  async fn resolve_outside_forest_turn<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
    meta: &DispatchMeta,
  ) -> Option<Result<bool, PushFailed>> {
    let extracted = lender.lend(|state| self.extract_outside_on_shard(state))?;
    match extracted {
      Ok(slates_git::unpack::OutsideExtract::Trees(trees)) => {
        let _ = self.waits.take();
        self
          .stream_outside_trees_into_pool(lender, meta, trees)
          .await?;
        Some(Ok(false))
      }
      Ok(slates_git::unpack::OutsideExtract::Away) => {
        self.bring_back_waited().await;
        Some(Ok(false))
      }
      Ok(slates_git::unpack::OutsideExtract::None) => {
        let _ = self.waits.take();
        self.finish_outside_forest_empty(lender)
      }
      Err(failed) => {
        let _ = self.waits.take();
        self.clear_pipeline();
        Some(Err(failed))
      }
    }
  }

  /// Concludes Pass 2B once no more external-base trees can be extracted, preserving any earlier
  /// `deferred_error` (`PastAdmission`/`AllocationRefused`) ahead of `DeltaBaseMissing`.
  fn finish_outside_forest_empty<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Result<bool, PushFailed>> {
    let err = self
      .deferred_error
      .take()
      .map(|(_, refusal)| refusal)
      .or_else(|| self.session.first_unresolved_refusal());
    if let Some(refusal) = err {
      self.clear_pipeline();
      lender.lend(|state| self.finish_resolving_error_on_shard(state, refusal))?;
      return Some(Ok(true));
    }
    self.finish_resolving_empty(lender)
  }

  /// One owner-shard probe of thin-pack external-base `REF_DELTA` trees against `IndexedObjects`,
  /// returning both the extraction result and any `IndexedObjects::refused()` admission refusal.
  fn try_extract_outside_once(
    &mut self,
    state: &mut ShardState,
  ) -> Result<OutsideProbe, PushFailed> {
    let Self {
      repository,
      session,
      admission,
      waits,
      outside_stopped,
      ..
    } = self;
    with_room(state, |state| {
      let (content, git) = state
        .vcs_stores
        .git_ref(*repository)
        .ok_or(PushFailed::NoStore)?;
      let indexed = IndexedObjects::new(&git.repository, content, admission.left()).noting(waits);
      let extracted = session.extract_outside_delta_forest(&indexed, admission, outside_stopped);
      Ok(OutsideProbe {
        extracted,
        indexed_refused: indexed.refused(),
      })
    })
  }

  /// Extracts thin-pack external-base `REF_DELTA` trees against the repository's index on Shard 0,
  /// invalidating optional `TreeEdgeSet` holds and retrying once on `PastAdmission` or
  /// `IndexedObjects::refused()`, and recording `Refusal::PastAdmission` at the earliest waiting
  /// external `REF_DELTA` offset instead of misreporting `DeltaBaseMissing`.
  fn extract_outside_on_shard(
    &mut self,
    state: &mut ShardState,
  ) -> Result<slates_git::unpack::OutsideExtract, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let mut probe = self.try_extract_outside_once(state)?;
    let needs_reclaim = matches!(
      probe.extracted,
      Err((_, slates_git::unpack::Refusal::PastAdmission(_)))
    ) || (matches!(
      probe.extracted,
      Ok(slates_git::unpack::OutsideExtract::None)
    ) && probe.indexed_refused.is_some());
    if needs_reclaim {
      let before = self.admission.left();
      self.session.invalidate_tree_edges(&mut self.admission);
      if self.admission.left() > before {
        probe = self.try_extract_outside_once(state)?;
      }
    }
    state.count(
      PUSH_PHASE_RESOLVE_SHARD_NS,
      slates_rt::futures::now_ns().saturating_sub(began),
    );
    match probe.extracted {
      Ok(slates_git::unpack::OutsideExtract::None) => {
        if let Some(past) = probe.indexed_refused {
          let at = self.session.first_waiting_ref_delta_offset().unwrap_or(0);
          self.record_deferred_error(at, slates_git::unpack::Refusal::PastAdmission(past));
        }
        Ok(slates_git::unpack::OutsideExtract::None)
      }
      Ok(res) => Ok(res),
      Err((at, refusal)) => {
        self.record_deferred_error(at, refusal);
        Ok(slates_git::unpack::OutsideExtract::None)
      }
    }
  }

  /// Transitions `State::Resolving -> State::Checking` when zero waiting deltas remain, shutting
  /// down verification and delta pools cleanly.
  fn finish_resolving_empty<L: crate::vcs_http::git::ShardLender>(
    &mut self,
    lender: &mut L,
  ) -> Option<Result<bool, PushFailed>> {
    lender.lend(|state| {
      self.flush_bulk_stats(state);
      self.verify_pool.shutdown();
      self.delta_pool.shutdown();
      let Self {
        repository,
        session,
        admission,
        quarantine,
        pending_batch,
        waits,
        ..
      } = self;
      with_room(state, |state| {
        let (content, git) = state
          .vcs_stores
          .git_ref(*repository)
          .ok_or(PushFailed::NoStore)?;
        let mut site = intake::Intake {
          indexed: IndexedObjects::new(&git.repository, content, admission.left()).noting(waits),
          quarantined: intake::Quarantined::new(
            quarantine.as_ref().map(GitPush::quarantine),
            content,
            (&git.repository, Some(waits)),
          ),
          queue: slates_git::unpack::Queued::default(),
        };
        let mut clock = ShardClock;
        let quantum = Quantum {
          clock: &mut clock,
          ns: state.config.step_quantum_ns(),
        };
        let _ = session
          .resolve_turn_deferred(&mut site, admission, pending_batch, (1, quantum))
          .map_err(PushFailed::Exchange)?;
        Ok(true)
      })
    })
  }

  /// Transitions `State::Resolving` to `State::Checking` with a worker collision error.
  fn finish_resolving_error_on_shard(
    &mut self,
    state: &mut ShardState,
    err: slates_git::unpack::Refusal,
  ) {
    self.queue_bytes = Vec::new();
    self.flush_bulk_stats(state);
    self.inflate_pump = None;
    self.whole_compressed.clear(&mut self.admission);
    self.pending_batch.clear_in_flight(&mut self.admission);
    self.verify_pool.shutdown();
    self.delta_pool.shutdown();
    let Self {
      repository,
      session,
      admission,
      quarantine,
      waits,
      ..
    } = self;
    with_room(state, |state| {
      let Some((content, git)) = state.vcs_stores.git_ref(*repository) else {
        return;
      };
      let mut site = intake::Intake {
        indexed: IndexedObjects::new(&git.repository, content, admission.left()).noting(waits),
        quarantined: intake::Quarantined::new(
          quarantine.as_ref().map(GitPush::quarantine),
          content,
          (&git.repository, Some(waits)),
        ),
        queue: slates_git::unpack::Queued::default(),
      };
      session.finish_resolving_with_error(err, &mut site, admission);
    });
  }

  /// Synchronous owner-shard request parser and raw pack keeper for [`Self::input_pipelined`]:
  /// parses pkt-line commands on Shard 0 and appends arriving pack bytes directly to quarantine
  /// while offloading raw zlib inflate to [`RawInflatePump`].
  fn input_request_step_on_shard(
    &mut self,
    state: &mut ShardState,
    bytes: &[u8],
  ) -> Result<RawInputStep, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let parsed = {
      let Self {
        repository,
        session,
        admission,
        quarantine,
        waits,
        ..
      } = self;
      with_room(state, |state| {
        let (content, git) = state
          .vcs_stores
          .git_ref(*repository)
          .ok_or(PushFailed::NoStore)?;
        let mut site = intake::Intake {
          indexed: IndexedObjects::new(&git.repository, content, admission.left()).noting(waits),
          quarantined: intake::Quarantined::new(
            quarantine.as_ref().map(GitPush::quarantine),
            content,
            (&git.repository, Some(waits)),
          ),
          queue: slates_git::unpack::Queued::default(),
        };
        Ok::<_, PushFailed>(session.input_request_only(bytes, &mut site, admission))
      })?
    };
    let bytes_in = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    self.read_bytes = self.read_bytes.saturating_add(bytes_in);
    let outcome = parsed
      .map_err(PushFailed::Exchange)
      .map_err(|failed| self.bounded(failed))?;
    self.note_asked();
    self
      .keep_refusal_names()
      .map_err(|failed| self.bounded(failed))?;
    let step = match outcome {
      slates_git::receive::RequestInput::Ready => {
        self.queue_bytes = Vec::new();
        RawInputStep::Ready
      }
      slates_git::receive::RequestInput::More => RawInputStep::More,
      slates_git::receive::RequestInput::PackBegun { pack_start } => {
        let pack_slice = bytes.get(pack_start..).unwrap_or_default();
        self
          .session
          .note_pack_bytes(pack_slice.len(), &mut self.admission)
          .map_err(PushFailed::Exchange)
          .map_err(|failed| self.bounded(failed))?;
        if let (Some(quarantine), false) = (self.quarantine.as_mut(), self.unadmitted.is_some()) {
          match quarantine.keep_pack_to_prehashed(state, self.session.pack_len(), pack_slice) {
            Ok(filled) => self.pack_hashing.take_in(filled),
            Err(refused) => self.unadmitted = Some(refused),
          }
        }
        RawInputStep::PackBytes { pack_start }
      }
    };
    let ended = slates_rt::futures::now_ns();
    state.count(PUSH_PHASE_INPUT_NS, ended.saturating_sub(began));
    charge_step(state, self.repository, began, bytes_in);
    Ok(step)
  }

  /// Settles one finished multi-shard verification batch on the owner shard and updates
  /// non-vacuity and phase timing counters.
  fn settle_finished_on_shard(&mut self, state: &mut ShardState, finished: FinishedBatch) {
    if finished.origin_groups > 0 {
      state.count(PUSH_PIPELINE_ORIGIN_GROUPS, finished.origin_groups);
    }
    let settle_ns = self.settle_on_shard(state, finished.verified);
    state.count(PUSH_PHASE_SETTLE_NS, settle_ns);
  }

  /// Settles one worker-verified batch into `Session`, `Reader`, and `Quarantine` in exact pack
  /// order on the owner shard, one group at a time so settled buffers never duplicate the entire
  /// batch in memory, returning elapsed settlement nanoseconds.
  fn settle_on_shard(
    &mut self,
    state: &mut ShardState,
    verified: Vec<slates_git::receive::VerifiedGroup>,
  ) -> u64 {
    let began = slates_rt::futures::now_ns();
    for group in verified {
      let (settled, err) = self.settle_verified_group_on_shard(state, group);
      if let Some(refusal) = err {
        let at = refusal.pack_offset().unwrap_or(u64::MAX);
        self.record_deferred_error(at, refusal);
      }
      self.admit_or_release_settled(state, settled);
    }
    let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
    charge_step(state, self.repository, began, 0);
    elapsed
  }

  /// Settles a single worker-verified group against `Session` and `Reader` on `state`.
  fn settle_verified_group_on_shard(
    &mut self,
    state: &mut ShardState,
    group: slates_git::receive::VerifiedGroup,
  ) -> (
    Vec<slates_git::receive::SettledObject>,
    Option<slates_git::unpack::Refusal>,
  ) {
    let Self {
      repository,
      session,
      admission,
      waits,
      ..
    } = self;
    with_room(state, |state| {
      let Some((content, git)) = state.vcs_stores.git_ref(*repository) else {
        release_verified_group(group, admission);
        return (Vec::new(), None);
      };
      let indexed = IndexedObjects::new(&git.repository, content, admission.left()).noting(waits);
      session.settle_deferred_group(group, &indexed, admission)
    })
  }

  /// Admits one settled group to quarantine or releases its holds when quarantine is absent or
  /// already refused.
  fn admit_or_release_settled(
    &mut self,
    state: &mut ShardState,
    settled: Vec<slates_git::receive::SettledObject>,
  ) {
    if settled.is_empty() {
      return;
    }
    match (self.quarantine.as_mut(), self.unadmitted.is_some()) {
      (Some(quarantine), false) => {
        if let Err(refused) = intake::admit_settled(state, quarantine, settled, &mut self.admission)
        {
          self.unadmitted = Some(refused);
        }
      }
      _ => {
        for item in settled {
          self.admission.release(item.hold);
        }
      }
    }
  }

  /// Completes deferred pack intake on the owner shard once all in-flight batches have settled.
  fn finish_deferred_on_shard(
    &mut self,
    state: &mut ShardState,
    read: Result<(), slates_git::unpack::Refusal>,
  ) -> Result<bool, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let finished = self.intake(state, &[], |session, site, admission| {
      session.finish_deferred(read, site, admission)
    });
    charge_step(state, self.repository, began, 0);
    let finished = finished.map_err(|failed| self.bounded(failed))?;
    self
      .keep_refusal_names()
      .map_err(|failed| self.bounded(failed))?;
    if finished {
      self.queue_bytes = Vec::new();
      if !self.session.is_resolving() {
        self.pending_batch.clear_in_flight(&mut self.admission);
      }
    }
    Ok(finished)
  }

  /// Hands the push the client's next `bytes`, its pack's objects admitted to the quarantine as
  /// they resolve (A-719 part 3): whether it is now read whole, its checks to make. A refusal of the
  /// exchange ends the push.
  pub(crate) fn input(&mut self, state: &mut ShardState, bytes: &[u8]) -> Result<bool, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let read = self.intake(state, bytes, |session, site, admission| {
      session.input_into(bytes, site, admission)
    });
    let bytes_in = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    self.read_bytes = self.read_bytes.saturating_add(bytes_in);
    charge_step(state, self.repository, began, bytes_in);
    let read = read.map_err(|failed| self.bounded(failed))?;
    self.note_asked();
    self
      .keep_refusal_names()
      .map_err(|failed| self.bounded(failed))?;
    Ok(read)
  }

  /// Notes whether the request, once read whole, named no command ([`ReceivePack::asked_nothing`]).
  fn note_asked(&mut self) {
    if let Some(request) = self.session.request() {
      self.asked_nothing = request.commands.is_empty();
      self.side_band_asked = request.requested.side_band_64k;
    }
  }

  /// Whether the push's request, read whole, named no command: a probe, answered with nothing, as git's receive-pack
  /// answers one. False for a push whose request was never read whole.
  pub(crate) fn asked_nothing(&self) -> bool {
    self.asked_nothing
  }

  /// The client's bytes the push has read, in all.
  pub(crate) fn read_bytes(&self) -> u64 {
    self.read_bytes
  }

  /// Keeps the commands' names for a refusal's report (`refusal_names`) once the request is read, charged to the push's
  /// room, for a client that asked a report but not side-band-64k; nothing otherwise, or once kept.
  fn keep_refusal_names(&mut self) -> Result<(), PushFailed> {
    if self.refusal_names.is_some() {
      return Ok(());
    }
    let Some(request) = self.session.request() else {
      return Ok(());
    };
    let requested = &request.requested;
    if requested.side_band_64k || !(requested.report_status || requested.report_status_v2) {
      return Ok(());
    }
    let bytes = request.commands.iter().fold(0u64, |total, command| {
      total.saturating_add(u64::try_from(command.name.len()).unwrap_or(u64::MAX))
    });
    self
      .admission
      .charge(bytes)
      .map_err(|past| PushFailed::Exchange(receive::Refusal::PastAdmission(past)))?;
    self.refusal_names = Some(
      request
        .commands
        .iter()
        .map(|command| command.name.clone())
        .collect(),
    );
    Ok(())
  }

  /// The report of a push refused after its body was read, `why`, for a client that asked a report but not
  /// side-band-64k: `unpack <why>` and each command `ng` with it (`slates_git::receive::write_refused_report`); none
  /// for any other client, or before the request was read.
  pub(crate) fn refused_report(&self, why: &str) -> Option<Vec<u8>> {
    let names = self.refusal_names.as_ref()?;
    let mut report = Vec::new();
    receive::write_refused_report(names, why.as_bytes(), &mut report).ok()?;
    Some(report)
  }

  /// The client's bytes have ended: whether the push is now read whole. A request cut short ends the
  /// push; a pack cut short is checked as git answers a short pack.
  pub(crate) fn end(&mut self, state: &mut ShardState) -> Result<bool, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let ended = self.intake(state, &[], |session, site, admission| {
      session.end_into(site, admission)
    });
    charge_step(state, self.repository, began, 0);
    let ended = ended.map_err(|failed| self.bounded(failed))?;
    self.note_asked();
    self
      .keep_refusal_names()
      .map_err(|failed| self.bounded(failed))?;
    if ended {
      self.queue_bytes = Vec::new();
    }
    Ok(ended)
  }

  /// Runs `call` of the session over the push's intake site, read only over the repository's index
  /// and the quarantine, then keeps the pack `input` brought and admits what it resolved to the quarantine (`intake`'s
  /// module docs). A store's refusal is kept to answer every command, and nothing more is admitted after it.
  fn intake(
    &mut self,
    state: &mut ShardState,
    input: &[u8],
    call: impl FnOnce(
      &mut Session<'static, PolicyHidden>,
      &mut intake::Intake<'_>,
      &mut Admission,
    ) -> Result<bool, receive::Refusal>,
  ) -> Result<bool, PushFailed> {
    let Self {
      repository,
      session,
      admission,
      quarantine,
      waits,
      queue_bytes,
      ..
    } = self;
    let reused = core::mem::take(queue_bytes);
    let (called, queue) = with_room(state, |state| {
      let (content, git) = state
        .vcs_stores
        .git_ref(*repository)
        .ok_or(PushFailed::NoStore)?;
      let mut site = intake::Intake {
        indexed: IndexedObjects::new(&git.repository, content, admission.left()).noting(waits),
        quarantined: intake::Quarantined::new(
          quarantine.as_ref().map(GitPush::quarantine),
          content,
          (&git.repository, Some(waits)),
        ),
        queue: slates_git::unpack::Queued::reusing(reused),
      };
      let called = call(session, &mut site, admission);
      Ok::<_, PushFailed>((called, site.queue))
    })?;
    match (quarantine.as_mut(), self.unadmitted.is_some()) {
      (Some(quarantine), false) => {
        let admitted = match quarantine.keep_pack_to(state, session.pack_len(), input) {
          Ok(()) => {
            let (admitted, bytes) = intake::admit_queued(state, quarantine, queue, admission);
            *queue_bytes = bytes;
            admitted
          }
          Err(refused) => {
            *queue_bytes = intake::released(queue, admission);
            Err(refused)
          }
        };
        if let Err(refused) = admitted {
          self.unadmitted = Some(refused);
        }
      }
      _ => *queue_bytes = intake::released(queue, admission),
    }
    called.map_err(PushFailed::Exchange)
  }

  /// One turn of the pack's checks (A-719), for `ns` nanoseconds and at least one object,
  /// its reads lent the room the shard can admit now: whether the push is checked. A push of
  /// deletes, checked as its request ended, answers so at once. A refusal of the exchange ends the
  /// push.
  fn check_turn(&mut self, state: &mut ShardState, ns: u64) -> Result<bool, PushFailed> {
    // The pack's waiting deltas resolve a turn at a time first (A-724's starvation fix: resolved whole in the last input
    // step, git/git v1.5.0's held its shard 1.4 s, starving the small repositories there), what each turn resolves
    // admitted to the quarantine as an input's is.
    if self.session.is_resolving() {
      self.intake(state, &[], |session, site, admission| {
        let mut clock = ShardClock;
        let quantum = Quantum {
          clock: &mut clock,
          ns,
        };
        session.resolve_turn_into(site, admission, quantum)
      })?;
      return Ok(false);
    }
    if !self.session.is_checking() {
      return Ok(self.session.checked().is_some());
    }
    let check_began = slates_rt::futures::now_ns();
    let Self {
      repository,
      session,
      admission,
      quarantine,
      waits,
      ..
    } = self;
    let done = with_room(state, |state| {
      let (content, git) = state
        .vcs_stores
        .git_ref(*repository)
        .ok_or(PushFailed::NoStore)?;
      let indexed = IndexedObjects::new(&git.repository, content, admission.left()).noting(waits);
      let quarantined = intake::Quarantined::new(
        quarantine.as_ref().map(GitPush::quarantine),
        content,
        (&git.repository, Some(waits)),
      );
      let mut clock = ShardClock;
      let quantum = Quantum {
        clock: &mut clock,
        ns,
      };
      session
        .check_turn_with((&indexed, &quarantined), admission, quantum)
        .map_err(PushFailed::Exchange)
    })?;
    state.count(
      PUSH_PHASE_CHECK_NS,
      slates_rt::futures::now_ns().saturating_sub(check_began),
    );
    if done {
      let counters = self.session.walk_counters();
      state.count(PUSH_CONNECT_META_JUDGED, counters.meta_judged);
      state.count(
        PUSH_CONNECT_TREE_TARGETS_VERIFIED,
        counters.tree_targets_verified,
      );
      state.count(PUSH_CONNECT_TREES_SKIPPED, counters.trees_skipped);
    }
    Ok(done)
  }

  /// Gives back the quarantine the push's pack was read into, holding nothing of the shard after.
  fn give_back(&mut self, state: &mut ShardState) {
    if let Some(quarantine) = self.quarantine.take() {
      quarantine.abandon(state);
    }
  }

  /// The answer's first step (module docs, "Answering"): every command refused while a git hook is
  /// configured that cannot run here (`can_present` false); else the push's objects admitted and
  /// sealed, then its hooks before the verdicts due, or the verdicts at once where no git hook is
  /// configured.
  fn begin(
    &mut self,
    state: &mut ShardState,
    can_present: bool,
    out: &mut impl Out,
  ) -> Result<Begun, PushFailed> {
    let record = record_of(state, self.repository)?;
    self.queue_bytes = Vec::new();
    self.flush_bulk_stats(state);
    self.inflate_pump = None;
    self.whole_compressed.clear(&mut self.admission);
    self.pending_batch.clear_in_flight(&mut self.admission);
    self.verify_pool.shutdown();
    self.delta_pool.shutdown();
    let checked = self.session.checked().ok_or(PushFailed::Unchecked)?;
    if let Some(hook) = git_hook(&record).filter(|_| !can_present) {
      self.give_back(state);
      let answering = self.declined(&mut Declining::hook(hook, state.hook_views.shows()), out)?;
      return Ok(Begun::Answering(Box::new(answering)));
    }
    let quarantine = (self.quarantine.take(), self.unadmitted.take());
    match prepare(state, &record, checked, quarantine)? {
      Prepared::Declined(mut declining) => Ok(Begun::Answering(Box::new(
        self.declined(&mut declining, out)?,
      ))),
      Prepared::Sealing { sealing, name } => Ok(Begun::Sealing(Box::new(SealingAnswer {
        record,
        sealing: *sealing,
        name,
      }))),
    }
  }

  /// One turn of the push's seal (A-722 part 4), for `ns` nanoseconds and a unit at least: another turn due, or,
  /// sealed, its hooks before the verdicts due where a git hook is configured and its verdicts otherwise; every
  /// command refused when the store refused the seal.
  fn seal_turn(
    &mut self,
    state: &mut ShardState,
    answer: SealingAnswer,
    ns: u64,
  ) -> Result<Sealed, PushFailed> {
    let seal_began = slates_rt::futures::now_ns();
    let SealingAnswer {
      record,
      sealing,
      name,
    } = answer;
    let turn = sealing.turn(state, ns);
    parallel_write::count_sealed_beside(state);
    state.count(
      PUSH_PHASE_SEAL_NS,
      slates_rt::futures::now_ns().saturating_sub(seal_began),
    );
    let sealed = match turn {
      Ok(SealTurn::More(sealing)) => {
        self.answer = AnswerState::Sealing(Box::new(SealingAnswer {
          record,
          sealing: *sealing,
          name,
        }));
        return Ok(Sealed::Turned);
      }
      Ok(SealTurn::Sealed(sealed)) => *sealed,
      Err(refused) => return Ok(Sealed::Declined(Declining::unadmitted(&refused))),
    };
    #[cfg(unix)]
    if git_hook(&record).is_some() {
      let checked = self.session.checked().ok_or(PushFailed::Unchecked)?;
      let hooking = hooks::Hooking::new(record, (sealed, name), checked);
      return Ok(Sealed::Hooking(Box::new(hooking)));
    }
    let deciding = self.deciding((record, sealed, name), HookVerdicts::default())?;
    Ok(Sealed::Deciding(Box::new(deciding)))
  }

  /// Every command refused by `declining`, and the report written: what was received.
  fn declined(
    &mut self,
    declining: &mut Declining,
    out: &mut impl Out,
  ) -> Result<Answering, PushFailed> {
    let Self {
      repository,
      session,
      admission,
      ..
    } = self;
    let received = session
      .decide_with(declining, None, admission)
      .map_err(PushFailed::Exchange)?
      .ok_or(PushFailed::Unchecked)?;
    report_received(*repository, &received, out, false)?;
    Ok(Answering::Answered(Box::new(received)))
  }

  /// The decision of the sealed push (module docs, "Answering", items 3 to 6), not yet begun, each
  /// command to be first answered as the hooks before the verdicts decided it (`verdicts`): the
  /// checked push taken from the session.
  fn deciding(
    &mut self,
    (record, sealed, name): (RepositoryRecord, SealedPush, [u8; 32]),
    verdicts: HookVerdicts,
  ) -> Result<DecidingPush, PushFailed> {
    let checked = self.session.take_checked().ok_or(PushFailed::Unchecked)?;
    let mut non_atomic_batch = NonAtomicBatch::default();
    if !checked.request.requested.atomic {
      non_atomic_batch.init_df_sync(&checked.request.commands, &mut self.admission);
    }
    let deciding = Deciding::new(checked, &mut self.admission).map_err(PushFailed::Exchange)?;
    Ok(DecidingPush {
      record,
      sealed,
      name,
      verdicts,
      deciding,
      admitting: None,
      restaging: None,
      preparing: None,
      peel_away: None,
      policy_away: None,
      making_room: None,
      door: None,
      ahead: JudgedAhead::new(),
      non_atomic_batch,
      policy_checked: None,
      create_prepared: None,
      homing: Homing::Due,
      #[cfg(unix)]
      then: None,
    })
  }

  /// One step of the decision (A-719): one command's verdict and append (under `atomic`, its
  /// verdict, then the appends of all). Undecided, the decision is kept for the next step; decided,
  /// the sealed push is given back, holding only what no append committed: what was received, and
  /// the hooks `post-receive` is due from.
  fn decision_turn(
    &mut self,
    state: &mut ShardState,
    decision: DecidingPush,
  ) -> Result<Option<(Received, Then)>, PushFailed> {
    let decide_began = slates_rt::futures::now_ns();
    let result = self.decision_turn_inner(state, decision);
    state.count(
      PUSH_PHASE_DECIDE_NS,
      slates_rt::futures::now_ns().saturating_sub(decide_began),
    );
    result
  }

  /// Releases admission, any in-progress restaging, ahead holds, and the sealed push when a
  /// decision fails before completion.
  fn abandon_decision(&mut self, state: &mut ShardState, mut decision: DecidingPush) {
    decision
      .non_atomic_batch
      .release_admission(&mut self.admission);
    if let Some(staging) = decision.restaging.take() {
      SealedPush::abandon_staging(state, staging);
    }
    decision.ahead.give_back(state);
    decision.sealed.abandon(state);
  }

  /// Inner body of [`Self::decision_turn`].
  fn decision_turn_inner(
    &mut self,
    state: &mut ShardState,
    mut decision: DecidingPush,
  ) -> Result<Option<(Received, Then)>, PushFailed> {
    match self.homing_turn(state, &mut decision) {
      Ok(true) => {}
      Ok(false) => {
        self.answer = AnswerState::Deciding(Box::new(decision));
        return Ok(None);
      }
      Err(failed) => {
        self.abandon_decision(state, decision);
        return Err(failed);
      }
    }
    let done = decision.step_with(
      state,
      (&self.principal, self.session.hidden(), &self.waits),
      &mut self.admission,
    );
    let done = match done {
      Ok(done) => done,
      Err(refused) => {
        // What it judged ahead and its sealed push hold shard resources: given back with the decision.
        self.abandon_decision(state, decision);
        return Err(PushFailed::Exchange(refused));
      }
    };
    if !done {
      self.answer = AnswerState::Deciding(Box::new(decision));
      return Ok(None);
    }
    self.finish_decision(state, decision)
  }

  /// Cooperatively restages if needed, flushes any staged non-atomic ref batch in one `push_sealed`
  /// transaction, applies any late CAS/D/F refusals to `received`, and releases decision state.
  fn finish_decision(
    &mut self,
    state: &mut ShardState,
    mut decision: DecidingPush,
  ) -> Result<Option<(Received, Then)>, PushFailed> {
    if !decision.non_atomic_batch.is_empty() {
      let ns = state.config.step_quantum_ns();
      if !decision
        .sealed
        .restage_turn(state, (&mut decision.restaging, ns), &self.waits)
      {
        self.answer = AnswerState::Deciding(Box::new(decision));
        return Ok(None);
      }
      decision.flush_non_atomic(
        state,
        (&self.principal, self.session.hidden(), &self.waits),
        &mut self.admission,
      );
    }
    if let Some(slot) = decision.non_atomic_batch.take_active_slot() {
      decision.sealed.discard_prepared_slot(slot);
    }
    decision.ahead.give_back(state);
    decision.sealed.abandon(state);
    let late_declined = decision.non_atomic_batch.take_late_declined();
    decision
      .non_atomic_batch
      .release_admission(&mut self.admission);
    #[cfg(unix)]
    let then = decision.then;
    #[cfg(not(unix))]
    let then = ();
    let mut received = decision.deciding.received();
    apply_late_declined(&mut received, late_declined);
    Ok(Some((received, then)))
  }
}

/// A push's names' rows with their verified identities: hashed in the shard's step where one content window holds them,
/// on the bulk helpers where they are longer.
enum HashedNames {
  /// Within one window.
  Few(slates_vcs::Hashed<Vec<u8>>),
  /// Longer: every window's identity beside the whole's.
  Many(Box<slates_vcs::content::HashedWindows>),
}

impl HashedNames {
  /// Puts them into the shard's content store without hashing them again (S5a/S5c2), held for the record.
  fn put(&self, state: &mut ShardState) -> Option<slates_vcs::ContentId> {
    let len = match self {
      HashedNames::Few(names) => names.bytes().len(),
      HashedNames::Many(names) => names.len(),
    };
    let need = u64::try_from(len).unwrap_or(u64::MAX);
    crate::vcs_store::within_budget(state, need, |stores| {
      let content = stores.content_mut()?;
      match self {
        HashedNames::Few(names) => content.put_object_hashed(names.as_ref()).ok(),
        HashedNames::Many(names) => content.put_object_hashed_windows(names).ok(),
      }
    })
  }

  /// What homes them.
  fn into_source(self) -> crate::vcs_store::homes::HomeSource {
    match self {
      HashedNames::Few(names) => crate::vcs_store::homes::HomeSource::Hashed(names),
      HashedNames::Many(names) => crate::vcs_store::homes::HomeSource::Windows(*names),
    }
  }
}

/// Starts the homing phase from `Homing::Due` (S5c2, S5d): writes the rows of the names the record would carry, hashes
/// them here where one content window holds them, and asks the edge to hash them on the bulk helpers where they are
/// longer, since their hash alone would outlast the shard's step. Returns `Ok(true)` when the push brings no new
/// objects, `Ok(false)` once something is asked of the edge.
fn begin_homing(state: &mut ShardState, decision: &mut DecidingPush) -> Result<bool, PushFailed> {
  let names = {
    let lent = crate::vcs_store::Lent::new(&mut state.store, &mut state.vcs_stores);
    decision.sealed.names_now(lent.stores).ok()
  };
  // A push that brings no object the repository lacks homes and lands nothing: its records name
  // none (C5 part 2b). One that brings some must home and land them, or it is refused.
  let Some((crate::vcs_store::NamesRows { bytes, skipped }, count)) =
    names.filter(|(_, count)| *count > 0)
  else {
    return Ok(true);
  };
  if skipped {
    state.count(crate::vcs_store::EMPTY_REPO_NAMES_SKIPS, 1);
  }
  let window = state.store.content.chunk_bytes();
  if bytes.len() > window {
    decision.homing = Homing::NamesAsked {
      names: bytes,
      count,
      window,
    };
    return Ok(false);
  }
  let names = HashedNames::Few(slates_vcs::Hashed::of(bytes));
  ask_homing_pair(state, decision, (names, count)).map(|()| false)
}

/// Asks the edge to home the push's `names`, hashed, and its pack at once: puts the names in the origin store, allocates
/// the attempt owner, and takes a record hold on the staged pack. Refused, everything it took is given back; refused
/// before any of it where its changeset could not be landed after ([`landing_admitted`]).
fn ask_homing_pair(
  state: &mut ShardState,
  decision: &mut DecidingPush,
  (names, count): (HashedNames, u64),
) -> Result<(), PushFailed> {
  if !landing_admitted(state) {
    return Err(PushFailed::Unlanded(Unlanded::AttemptsAtBound));
  }
  let Some(identity) = names.put(state) else {
    return Err(PushFailed::Unlanded(Unlanded::NamesNotPut));
  };
  // The attempt its holds in the region are for until its record commits (A-727 (d1a)); refused
  // where the shard's attempts and settles owed are at their bound, before anything is homed.
  if decision.sealed.home_owner(state).is_err() {
    crate::vcs_store::release_names(state, &identity);
    return Err(PushFailed::Unlanded(Unlanded::AttemptsAtBound));
  }
  let Some((pack, packed)) = decision
    .sealed
    .pack_to_home()
    .filter(|(_, packed)| crate::vcs_store::hold_for_record(state, &packed.0))
  else {
    crate::vcs_store::release_names(state, &identity);
    decision.sealed.release_homed(state);
    return Err(PushFailed::Unlanded(Unlanded::PackNotHeld));
  };
  decision.homing = Homing::PairAsked(Box::new(HomingPair {
    names: names.into_source(),
    named: (identity, count),
    pack,
    packed,
  }));
  Ok(())
}

/// Handles completion of an overlapped `Home(Names) || Home(Pack)` pair (S5d): advances to
/// `Homing::LandDue`, its landing to wait on `tickets`, ONLY when BOTH were kept under their expected identities; if
/// either failed, records any partial success for batched region release, releases the failed hold(s),
/// and transitions to `Homing::Unlanded(Unlanded::HomedShort)` so `Land` never runs.
fn apply_homed_pair(
  state: &mut ShardState,
  repository: RepositoryId,
  decision: &mut DecidingPush,
  (named, packed): ((slates_vcs::ContentId, u64), (slates_vcs::ContentId, u64)),
  (names, pack, tickets): (
    crate::vcs_store::homes::Homed,
    crate::vcs_store::homes::Homed,
    PairTickets,
  ),
) -> Homing {
  let names_ok = names.outcome.as_ref().is_ok_and(|id| *id == named.0);
  let pack_ok = pack.outcome.as_ref().is_ok_and(|id| *id == packed.0);
  if names_ok && pack_ok {
    decision.sealed.homed_as(named);
    decision.sealed.pack_homed_as(packed);
    return match landing_asked_for(state, repository, (names.bytes, packed)) {
      Ok(landing) => Homing::LandDue(Box::new(Landing { tickets, ..landing })),
      Err(why) => Homing::Unlanded(why),
    };
  }
  if names_ok {
    decision.sealed.homed_as(named);
  } else {
    log_homed_short(state, "names", &names.outcome);
    decision.sealed.release_unhomed(state, &named.0);
  }
  if pack_ok {
    decision.sealed.pack_homed_as(packed);
  } else {
    log_homed_short(state, "pack", &pack.outcome);
    decision.sealed.release_unhomed(state, &packed.0);
  }
  Homing::Unlanded(Unlanded::HomedShort)
}

impl<P> ReceivePack<P> {
  /// The homing of the decision's names and pack and their landing ([`Homing`]): whether the decision may go on. Due,
  /// the names and held pack are prepared and asked of the edge as one overlapped pair (`S5d`); a push that brings no
  /// object goes on at once. Refused where either homing or the landing falls short.
  fn homing_turn(
    &mut self,
    state: &mut ShardState,
    decision: &mut DecidingPush,
  ) -> Result<bool, PushFailed> {
    match core::mem::replace(&mut decision.homing, Homing::Done) {
      Homing::Done => Ok(true),
      Homing::Due => begin_homing(state, decision),
      Homing::NamesHashed(names, count) => {
        ask_homing_pair(state, decision, (HashedNames::Many(names), count)).map(|()| false)
      }
      // No edge took the names to hash: nothing is held for them yet.
      Homing::NamesAsked { .. } => {
        crate::vcs_store::homes::count_untaken(state);
        Err(PushFailed::Unlanded(Unlanded::HomingUntaken))
      }
      // Asked and not taken by the turn after: no edge carries it, so both holds are given back
      // and the push refused (C5 part 2b).
      Homing::PairAsked(pair) => {
        decision.sealed.release_unhomed(state, &pair.named.0);
        decision.sealed.release_unhomed(state, &pair.packed.0);
        crate::vcs_store::homes::count_untaken(state);
        decision.sealed.release_homed(state);
        Err(PushFailed::Unlanded(Unlanded::HomingUntaken))
      }
      // The changeset asked of the edge once BOTH homings succeeded, in the turn before the edge takes it.
      Homing::LandDue(landing) => {
        decision.homing = Homing::LandAsked(landing);
        Ok(false)
      }
      // A changeset no edge took: no edge lands it, so the push is refused (C5 part 2b).
      Homing::LandAsked(_) => {
        crate::vcs_store::homes::count_untaken(state);
        decision.sealed.release_homed(state);
        Err(PushFailed::Unlanded(Unlanded::LandingUntaken))
      }
      Homing::Unlanded(why) => {
        decision.sealed.release_homed(state);
        Err(PushFailed::Unlanded(why))
      }
      waiting @ (Homing::NamesWaiting(_) | Homing::PairWaiting { .. } | Homing::LandWaiting(_)) => {
        decision.homing = waiting;
        Ok(false)
      }
    }
  }

  /// Whether the edge must step out after `answer_step` to bring back a let-go window, run a
  /// homing/landing carry task off the shard, wait for the bulk helpers its seal waits for
  /// ([`Self::bring_back_waited`]), or yield immediately to a sibling shard task (`green_ready`
  /// materialization behind P2's door).
  fn needs_edge_io(&self) -> bool {
    let waits = match &self.answer {
      AnswerState::Sealing(answer) => answer.sealing.is_waiting(),
      AnswerState::Deciding(decision) => {
        decision.door.is_some()
          || matches!(
            decision.homing,
            Homing::NamesAsked { .. } | Homing::PairAsked(..) | Homing::LandAsked(..)
          )
      }
      _ => false,
    };
    waits || self.waits.peek().is_some()
  }

  /// Whether `answer_step_paced` should return `Answering::Turned` after a step (output produced,
  /// edge I/O or non-atomic batch yield requested, keepalive due, or step ceiling reached).
  fn should_stop_paced(
    &mut self,
    (out_len, before_out): (usize, usize),
    silent_until: Option<u64>,
    (now, began, ceiling): (u64, u64, u64),
  ) -> bool {
    let decision_yield = match &mut self.answer {
      AnswerState::Deciding(decision) => decision.non_atomic_batch.take_yield_requested(),
      _ => false,
    };
    out_len > before_out
      || self.needs_edge_io()
      || decision_yield
      || silent_until.is_some_and(|until| now >= until)
      || now.saturating_sub(began) >= ceiling
  }

  /// What a decision asks the edge to carry off the shard's step ([`Homing`], [`Carry`]), once: the edge awaits
  /// [`carry`] and hands the outcome to [`Self::homed`].
  pub(crate) fn take_homing(&mut self) -> Option<Carry> {
    let AnswerState::Deciding(decision) = &mut self.answer else {
      return None;
    };
    match core::mem::replace(&mut decision.homing, Homing::Done) {
      Homing::NamesAsked {
        names,
        count,
        window,
      } => {
        decision.homing = Homing::NamesWaiting(count);
        Some(Carry::HashNames(names, window))
      }
      Homing::PairAsked(pair) => {
        let Some(owner) = decision.sealed.owner_now() else {
          decision.homing = Homing::PairAsked(pair);
          return None;
        };
        let HomingPair {
          names,
          named,
          pack,
          packed,
        } = *pair;
        decision.homing = Homing::PairWaiting { named, packed };
        Some(Carry::HomePair { names, pack, owner })
      }
      Homing::LandAsked(landing) => {
        decision.homing = Homing::LandWaiting(landing.header.sequence);
        Some(Carry::Land(landing))
      }
      other => {
        decision.homing = other;
        None
      }
    }
  }

  /// What the edge carried of what [`Self::take_homing`] gave: once BOTH names and pack are kept
  /// under their expected identities (`S5d`), the changeset is asked of the edge where the daemon
  /// holds a store, its sequence taken now; landed, and published by its homes, the record names the
  /// sequence. If EITHER homing falls short, `Land` never runs and every hold is released
  /// (`Unlanded::HomedShort`), as it is where the homes never published what landed, forgotten by
  /// the edge; a refused landing refuses the push (`Unlanded::StoreRefused`).
  pub(crate) fn homed(&mut self, state: &mut ShardState, carried: Carried) {
    let repository = self.repository;
    let AnswerState::Deciding(decision) = &mut self.answer else {
      return;
    };
    match (
      core::mem::replace(&mut decision.homing, Homing::Done),
      carried,
    ) {
      (Homing::NamesWaiting(count), Carried::NamesHashed(names)) => {
        decision.homing = names.map_or(Homing::Unlanded(Unlanded::NamesNotPut), |names| {
          Homing::NamesHashed(names, count)
        });
      }
      (
        Homing::PairWaiting { named, packed },
        Carried::HomedPair {
          names,
          pack,
          tickets,
        },
      ) => {
        decision.homing = apply_homed_pair(
          state,
          repository,
          decision,
          (named, packed),
          (names, pack, tickets),
        );
      }
      (Homing::LandWaiting(_), Carried::LandedUnhomed) => {
        state.count(PUSH_UNLANDED, 1);
        let unanswered = Err(crate::vcs_store::homes::HomeRefused::Unanswered);
        log_homed_short(
          state,
          "names or pack, kept and never published,",
          &unanswered,
        );
        decision.homing = Homing::Unlanded(Unlanded::HomedShort);
      }
      (Homing::LandWaiting(sequence), Carried::Landed(landed)) => {
        state.count(
          if landed.is_ok() {
            PUSH_LANDED
          } else {
            PUSH_UNLANDED
          },
          1,
        );
        match landed {
          Ok(_) => decision.sealed.landed_as(state, sequence),
          Err(refused) => {
            slates_machine::log_line!(
              "slates-server: partition {}: a git push's changeset {sequence} was refused by the node's store: {refused:?}",
              state.partition
            );
            decision.homing = Homing::Unlanded(Unlanded::StoreRefused);
          }
        }
      }
      (other, _) => decision.homing = other,
    }
  }
}

/// Logs a push's homing of its `what` (its names or its pack) that came back short: `outcome` names the region's refusal,
/// or the identity it homed under instead (gate 5: the cause was not named anywhere).
fn log_homed_short(
  state: &ShardState,
  what: &str,
  outcome: &Result<slates_vcs::ContentId, crate::vcs_store::homes::HomeRefused>,
) {
  slates_machine::log_line!(
    "slates-server: partition {}: a git push's {what} homed short of f + 1 homes: {outcome:?}",
    state.partition
  );
}

/// Counter: objects of pushes' packs put in the order of their ids by the bulk helpers ([`parallel_write::SealHelpers`])
/// rather than in their seal's turns. Format: a counter name.
pub(crate) const PARALLEL_SORTED_ENTRIES: &str = "vcs.git.push.parallel_radix_sorted_entries";

/// Counter: index tables of pushes' object and position rows built by the bulk helpers
/// ([`parallel_write::SealHelpers`]) rather than in their seal's turns. Format: a counter name.
pub(crate) const PARALLEL_INDEX_TABLES: &str = "vcs.git.push.parallel_index_tables";

/// Counter: object rows of pushes encoded by the bulk helpers as they built the rows' tables
/// ([`parallel_write::SealHelpers`]) rather than in their seal's turns. Format: a counter name.
pub(crate) const HELPER_ENCODED_OBJECT_ROWS: &str = "vcs.git.push.helper_encoded_object_rows";

/// Counter: annotated tags verdicts peeled by what was read of them as they settled, their bytes not read again
/// (`slates_git::receive::works::Verdicts::settled_by`). Format: a counter name.
pub(crate) const PEELED_TAG_CACHE_HITS: &str = "vcs.git.push.peeled_tag_cache_hits";

/// Counter: windows of pushes' packs kept under a hash the bulk helpers made ([`parallel_write::PackHashing`]), the
/// shard hashing none of them: a pack longer than a window brings every one of its windows so. Format: a counter name.
pub(crate) const PREHASHED_PACK_WINDOWS: &str = "vcs.git.push.prehashed_pack_windows";

/// Counter: git pushes whose names and pack homings ran concurrently (`Home(Names) || Home(Pack)`)
/// strictly before `Land` (S5d). Format: a counter name.
pub(crate) const OVERLAPPED_HOME_PAIRS: &str = "git_push.overlapped_home_pairs";
/// Counter: git pushes landed as one changeset on the node's changeset store before their entry (A-767 C5). Format: a
/// counter name.
pub(crate) const PUSH_LANDED: &str = "git_push.landed";
/// Counter: git pushes whose changeset the node's store refused: each refused whole, nothing of it in the register.
/// Format: a counter name.
pub(crate) const PUSH_UNLANDED: &str = "git_push.unlanded";

/// Counter: git pushes whose names and pack fit one piece together, landed through one request of the node's store
/// ([`landed_in_one_message`]) rather than a sliced landing's six. Format: a counter name.
pub(crate) const SMALL_SINGLE_MESSAGE_LANDS: &str = "vcs.git.push.small_single_message_lands";

/// Counter: changesets forgotten because a home never published what it kept of them, or their push went away before one
/// had ([`landed_and_published`]). Format: a counter name.
pub(crate) const PUSH_UNHOMED_FORGOTTEN: &str = "vcs.git.push.unhomed_lands_forgotten";

/// Counter: such changesets the store refused to forget, or the shard had no place left to owe ([`forget_later`]), each
/// logged: a row no record names, left for the store's own scrub. Format: a counter name.
pub(crate) const PUSH_UNHOMED_KEPT: &str = "vcs.git.push.unhomed_lands_kept";

/// Counter: the task forgetting the changesets this shard owes not started ([`forget_later`]): they wait for the next
/// landing asked for ([`landing_admitted`]). Format: a counter name.
pub(crate) const PUSH_FORGET_TASK_REFUSED: &str = "vcs.git.push.forget_task_refused";

/// Counter: landings refused (`Unlanded::AttemptsAtBound`) because the changesets this shard owes the store's forgetting
/// and its landings under way were at their bound ([`forget_bound`]). Format: a counter name.
pub(crate) const PUSH_FORGETS_AT_BOUND: &str = "vcs.git.push.forgets_at_bound";

/// Counted most: the largest pack slab buffer one landing allocated ([`landed_in_pieces`],
/// [`parallel_write::land_payload_parallel`]), at most
/// `slates_store::digest::predigest_slab_cap()`. Format: a counter name.
pub(crate) const LAND_BUFFER_MOST: &str = "git_push.land_buffer_most";

/// Repository `repository`'s push's changeset as the edge lands it (A-767 C5): `Names` the names' rows their homing
/// gave back, and `Payload` the pack `packed` names in the origin's content store, read a piece at a time as it lands
/// ([`landed_in_pieces`]); its sequence the repository's next, taken now so two pushes landing side by side never share
/// one. Refused where the daemon holds no store, or the repository no store here (`Unlanded::NoLanding`), and where the
/// shard may have no landing more under way ([`landing_admitted`]), before its sequence is taken.
fn landing_asked_for(
  state: &mut ShardState,
  repository: RepositoryId,
  (names, pack): (Vec<u8>, (slates_vcs::ContentId, u64)),
) -> Result<Landing, Unlanded> {
  let disk = state.vcs_disk.clone().ok_or(Unlanded::NoLanding)?;
  if !landing_admitted(state) {
    return Err(Unlanded::AttemptsAtBound);
  }
  let sequence = state
    .vcs_stores
    .next_changeset(repository)
    .ok_or(Unlanded::NoLanding)?;
  let header = slates_store::log::Header {
    tool: slates_store::log::Tool::Git,
    repository: u128::from_be_bytes(repository.bytes),
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: disk.grant(),
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  };
  Ok(Landing {
    disk,
    header,
    names,
    pack,
    tickets: PairTickets::default(),
  })
}

/// [`landing_asked_for`], for a git commit the server makes (`vcs_store::commits::make_deferred`, C5 2b piece 3), which
/// gives back what it holds whatever the refusal.
pub(crate) fn landing_of(
  state: &mut ShardState,
  repository: RepositoryId,
  parts: (Vec<u8>, (slates_vcs::ContentId, u64)),
) -> Option<Landing> {
  landing_asked_for(state, repository, parts).ok()
}

/// What follows a push's decision: `post-receive`'s hooks where one runs.
#[cfg(unix)]
type Then = Option<hooks::PushHooks>;
/// What follows a push's decision: its report alone, where no hook runs.
#[cfg(not(unix))]
type Then = ();

#[cfg(unix)]
impl<P: crate::git_hooks::PresentView> ReceivePack<P> {
  /// One step of the checked push's answer (module docs, "A step at a time"), writing what git
  /// writes of it to `out`: answered, a turn of a hook's view sealed, or a hook to run. Refused for
  /// a push not yet checked or answered already, a repository gone, a store not held, or a report
  /// git's protocol cannot carry.
  pub(crate) fn answer_step(
    &mut self,
    state: &mut ShardState,
    out: &mut impl Out,
  ) -> Result<Answering, PushFailed> {
    let slice_ns = state.config.step_quantum_ns();
    self.answer_step_for(state, out, slice_ns)
  }

  /// One step of the checked push's answer using cooperative slice budget `slice_ns`.
  fn answer_step_for(
    &mut self,
    state: &mut ShardState,
    out: &mut impl Out,
    slice_ns: u64,
  ) -> Result<Answering, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let stepped = self
      .answer_turn(state, out, slice_ns)
      .map_err(|failed| self.bounded(failed));
    charge_answer(state, (self.repository, self.read_bytes), began, &stepped);
    stepped
  }

  /// Runs [`Self::answer_step_for`] cooperatively up to the shard's derived step ceiling while no
  /// other task waits (`others_waiting`), slicing turns at `STEP_QUANTUM_CEILING_NS` (A-928: half
  /// the 1 ms loaded latency bar) so `kevent` readiness polls never dominate sealing or decision
  /// throughput, and stopping immediately whenever output, edge I/O, keepalive, or a hook is due.
  pub(crate) fn answer_step_paced(
    &mut self,
    state: &mut ShardState,
    out: &mut Vec<u8>,
    silent_until: Option<u64>,
  ) -> Result<Answering, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let before_out = out.len();
    let quantum = state.config.step_quantum_ns();
    let ceiling = slates_rt::futures::step_ceiling_ns().unwrap_or(quantum);
    let ask_ns = crate::config::STEP_QUANTUM_CEILING_NS
      .min(ceiling)
      .max(quantum);
    let mut next_ask = began.saturating_add(ask_ns);
    let out_step = loop {
      let step = self.answer_step_for(state, out, ask_ns)?;
      if !matches!(step, Answering::Turned) {
        break step;
      }
      let now = slates_rt::futures::now_ns();
      if self.should_stop_paced((out.len(), before_out), silent_until, (now, began, ceiling)) {
        break Answering::Turned;
      }
      if now >= next_ask {
        if slates_rt::futures::others_waiting() {
          break Answering::Turned;
        }
        let after = slates_rt::futures::now_ns();
        next_ask = after.saturating_add(ask_ns.max(after.saturating_sub(now)));
      }
    };
    state.count(
      PUSH_PHASE_ANSWER_PACED_NS,
      slates_rt::futures::now_ns().saturating_sub(began),
    );
    Ok(out_step)
  }

  /// One step of the answer, uncounted ([`Self::answer_step`] counts it).
  fn answer_turn(
    &mut self,
    state: &mut ShardState,
    out: &mut impl Out,
    slice_ns: u64,
  ) -> Result<Answering, PushFailed> {
    match core::mem::replace(&mut self.answer, AnswerState::Done) {
      AnswerState::Unbegun if !self.check_turn(state, slice_ns)? => {
        self.answer = AnswerState::Unbegun;
        Ok(Answering::Turned)
      }
      AnswerState::Unbegun => {
        let can_present = self.presenter.can_present();
        match self.begin(state, can_present, out)? {
          Begun::Answering(answering) => Ok(*answering),
          Begun::Sealing(sealing) => self.sealing_step(state, *sealing, out, slice_ns),
        }
      }
      AnswerState::Sealing(sealing) => self.sealing_step(state, *sealing, out, slice_ns),
      AnswerState::Hooking(hooking) => self.hooking(state, *hooking, out),
      AnswerState::Deciding(decision) => self.decide_step(state, *decision, out),
      AnswerState::Observing(observing) => hooks::observe(self, state, *observing, out),
      AnswerState::Reported(received) => Ok(Answering::Answered(received)),
      AnswerState::Done => Err(PushFailed::Unchecked),
    }
  }

  /// One step of the seal ([`Self::seal_turn`]): another step due, every command refused, or the
  /// hooks before the verdicts or the verdicts begun in the same step.
  fn sealing_step(
    &mut self,
    state: &mut ShardState,
    sealing: SealingAnswer,
    out: &mut impl Out,
    slice_ns: u64,
  ) -> Result<Answering, PushFailed> {
    match self.seal_turn(state, sealing, slice_ns)? {
      Sealed::Turned => Ok(Answering::Turned),
      Sealed::Declined(mut declining) => self.declined(&mut declining, out),
      Sealed::Hooking(hooking) => self.hooking(state, *hooking, out),
      Sealed::Deciding(decision) => self.decide_step(state, *decision, out),
    }
  }

  /// One step of the decision ([`Self::decision_turn`]): another step due, or git's report
  /// written, held for `post-receive` where its hook is due.
  fn decide_step(
    &mut self,
    state: &mut ShardState,
    decision: DecidingPush,
    out: &mut impl Out,
  ) -> Result<Answering, PushFailed> {
    match self.decision_turn(state, decision)? {
      None => Ok(Answering::Turned),
      Some((received, Some(hooks))) => hooks::reported(self, state, (received, hooks), out),
      Some((received, None)) => {
        report_received(self.repository, &received, out, false)?;
        Ok(Answering::Answered(Box::new(received)))
      }
    }
  }

  /// Hands the push what the hook its last step handed the edge answered, writing what git writes
  /// of it to `out`; the next step goes on. Refused for a push no hook of which runs.
  pub(crate) fn hook_ran(
    &mut self,
    state: &mut ShardState,
    answer: HookAnswer,
    out: &mut impl Out,
  ) -> Result<(), PushFailed> {
    hooks::ran(self, state, answer, out)
  }

  /// A step of the hooks before the verdicts, then the verdicts once they have answered.
  fn hooking(
    &mut self,
    state: &mut ShardState,
    hooking: hooks::Hooking,
    out: &mut impl Out,
  ) -> Result<Answering, PushFailed> {
    hooks::before(self, state, hooking, out)
  }
}

#[cfg(not(unix))]
impl<P> ReceivePack<P> {
  /// One step of the checked push's answer (module docs, "A step at a time"): with no hook driver
  /// here, the whole answer, every command refused `hook not run` while a git hook is configured.
  /// Refused for a push not yet checked or answered already, a repository gone, a store not held,
  /// or a report git's protocol cannot carry.
  pub(crate) fn answer_step(
    &mut self,
    state: &mut ShardState,
    out: &mut impl Out,
  ) -> Result<Answering, PushFailed> {
    let slice_ns = state.config.step_quantum_ns();
    self.answer_step_for(state, out, slice_ns)
  }

  /// One step of the checked push's answer using cooperative slice budget `slice_ns`.
  fn answer_step_for(
    &mut self,
    state: &mut ShardState,
    out: &mut impl Out,
    slice_ns: u64,
  ) -> Result<Answering, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let stepped = self
      .answer_turn(state, out, slice_ns)
      .map_err(|failed| self.bounded(failed));
    charge_answer(state, (self.repository, self.read_bytes), began, &stepped);
    stepped
  }

  /// Runs [`Self::answer_step_for`] cooperatively up to the shard's derived step ceiling while no
  /// other task waits (`others_waiting`), slicing turns at `STEP_QUANTUM_CEILING_NS` (A-928: half
  /// the 1 ms loaded latency bar) so `kevent` readiness polls never dominate sealing or decision
  /// throughput, and stopping immediately whenever output, edge I/O, keepalive, or a hook is due.
  pub(crate) fn answer_step_paced(
    &mut self,
    state: &mut ShardState,
    out: &mut Vec<u8>,
    silent_until: Option<u64>,
  ) -> Result<Answering, PushFailed> {
    let began = slates_rt::futures::now_ns();
    let before_out = out.len();
    let quantum = state.config.step_quantum_ns();
    let ceiling = slates_rt::futures::step_ceiling_ns().unwrap_or(quantum);
    let ask_ns = crate::config::STEP_QUANTUM_CEILING_NS
      .min(ceiling)
      .max(quantum);
    let mut next_ask = began.saturating_add(ask_ns);
    let out_step = loop {
      let step = self.answer_step_for(state, out, ask_ns)?;
      if !matches!(step, Answering::Turned) {
        break step;
      }
      let now = slates_rt::futures::now_ns();
      if self.should_stop_paced((out.len(), before_out), silent_until, (now, began, ceiling)) {
        break Answering::Turned;
      }
      if now >= next_ask {
        if slates_rt::futures::others_waiting() {
          break Answering::Turned;
        }
        let after = slates_rt::futures::now_ns();
        next_ask = after.saturating_add(ask_ns.max(after.saturating_sub(now)));
      }
    };
    state.count(
      PUSH_PHASE_ANSWER_PACED_NS,
      slates_rt::futures::now_ns().saturating_sub(began),
    );
    Ok(out_step)
  }

  /// One step of the answer, uncounted ([`Self::answer_step`] counts it).
  fn answer_turn(
    &mut self,
    state: &mut ShardState,
    out: &mut impl Out,
    slice_ns: u64,
  ) -> Result<Answering, PushFailed> {
    match core::mem::replace(&mut self.answer, AnswerState::Done) {
      AnswerState::Unbegun if !self.check_turn(state, slice_ns)? => {
        self.answer = AnswerState::Unbegun;
        Ok(Answering::Turned)
      }
      AnswerState::Unbegun => match self.begin(state, false, out)? {
        Begun::Answering(answering) => Ok(*answering),
        Begun::Sealing(sealing) => self.sealing_step(state, *sealing, out, slice_ns),
      },
      AnswerState::Sealing(sealing) => self.sealing_step(state, *sealing, out, slice_ns),
      AnswerState::Deciding(decision) => self.decide_step(state, *decision, out),
      AnswerState::Done => Err(PushFailed::Unchecked),
    }
  }

  /// One step of the seal ([`Self::seal_turn`]): another step due, every command refused, or the
  /// verdicts begun in the same step.
  fn sealing_step(
    &mut self,
    state: &mut ShardState,
    sealing: SealingAnswer,
    out: &mut impl Out,
    slice_ns: u64,
  ) -> Result<Answering, PushFailed> {
    match self.seal_turn(state, sealing, slice_ns)? {
      Sealed::Turned => Ok(Answering::Turned),
      Sealed::Declined(mut declining) => self.declined(&mut declining, out),
      Sealed::Deciding(decision) => self.decide_step(state, *decision, out),
    }
  }

  /// One step of the decision ([`Self::decision_turn`]): another step due, or git's report written.
  fn decide_step(
    &mut self,
    state: &mut ShardState,
    decision: DecidingPush,
    out: &mut impl Out,
  ) -> Result<Answering, PushFailed> {
    match self.decision_turn(state, decision)? {
      None => Ok(Answering::Turned),
      Some((received, ())) => {
        report_received(self.repository, &received, out, false)?;
        Ok(Answering::Answered(Box::new(received)))
      }
    }
  }
}

impl<P> Drop for ReceivePack<P> {
  /// A push dropped between its steps (its edge's task ended, its client gone) gives back what it
  /// holds of the shard: the quarantine its pack was read into, the sealed push and a hook's open
  /// view (module docs, "A step at a time"). A view's showing is its presenter's, which ends what it
  /// still shows when it is dropped.
  fn drop(&mut self) {
    self.clear_pipeline();
    if let Some(quarantine) = self.quarantine.take() {
      let given = crate::state::with_state(|state| quarantine.abandon(state));
      if given.is_none() {
        slates_machine::log_line!(
          "slates-server: a git push dropped mid-read could not give back its quarantine: the \
           shard's state was not lent to its drop"
        );
      }
    }
    let answer = core::mem::replace(&mut self.answer, AnswerState::Done);
    // A push dropped while its seal or its decision is under way gives back its sealing push or its sealed push
    // (A-722 part 4); one dropped mid-hooks gives back what its hooks hold.
    let held = match answer {
      AnswerState::Sealing(sealing) => Some(Held::Sealing(Box::new(sealing.sealing))),
      AnswerState::Deciding(decision) => {
        let decision = *decision;
        Some(Held::Sealed(Box::new(HeldSealed {
          sealed: decision.sealed,
          restaging: decision.restaging,
          ahead: decision.ahead,
          homing: decision.homing,
        })))
      }
      #[cfg(unix)]
      other => {
        hooks::dropped(other);
        None
      }
      #[cfg(not(unix))]
      _ => None,
    };
    if let Some(held) = held {
      let given = crate::state::with_state(|state| match held {
        Held::Sealing(sealing) => sealing.abandon(state),
        Held::Sealed(held) => {
          let HeldSealed {
            mut sealed,
            restaging,
            ahead,
            homing,
          } = *held;
          release_homing_on_drop(state, &mut sealed, homing);
          if let Some(staging) = restaging {
            SealedPush::abandon_staging(state, staging);
          }
          ahead.give_back(state);
          sealed.abandon(state);
        }
      });
      if given.is_none() {
        slates_machine::log_line!(
          "slates-server: a git push dropped mid-seal or mid-decision could not give back its push: the \
           shard's state was not lent to its drop"
        );
      }
    }
    // Goal 93 item 2b: drop any read pin held across steps before letting go the repository's
    // owed/resident packs when the push ends.
    drop(self.reading.take());
    let repository = self.repository;
    let _ = crate::state::with_state(|state| {
      crate::vcs_store::let_go_owed_as_push_ends(state, repository);
      // The versions it left unknown derived behind it, so the first fetch after it finds them known (main 01a20182,
      // 2026-11-25).
      crate::vcs_store::git_derive::derive_behind(state, repository);
    });
  }
}

/// Releases local and region holds owned by an in-flight `Homing` when a push is dropped before
/// reaching `Homing::Done` (S5d): until its names are put it holds nothing, and `Done` may already
/// have committed its record holds, so neither is touched.
fn release_homing_on_drop(state: &mut ShardState, sealed: &mut SealedPush, homing: Homing) {
  let mut release_pair = |named: slates_vcs::ContentId, packed: slates_vcs::ContentId| {
    sealed.release_unhomed(state, &named);
    sealed.release_unhomed(state, &packed);
    sealed.release_homed(state);
  };
  match homing {
    Homing::PairAsked(pair) => release_pair(pair.named.0, pair.packed.0),
    Homing::PairWaiting { named, packed } => release_pair(named.0, packed.0),
    Homing::LandDue(_) | Homing::LandAsked(_) | Homing::LandWaiting(_) | Homing::Unlanded(_) => {
      sealed.release_homed(state);
    }
    Homing::Due
    | Homing::NamesAsked { .. }
    | Homing::NamesWaiting(_)
    | Homing::NamesHashed(..)
    | Homing::Done => {}
  }
}

/// A push's sealed decision state dropped mid-answer.
struct HeldSealed {
  sealed: SealedPush,
  restaging: Option<slates_git::store::Staging>,
  ahead: JudgedAhead,
  homing: Homing,
}

/// What a push dropped mid-answer still holds of the shard.
enum Held {
  /// Its seal under way (boxed, as each of them: the two differ by hundreds of bytes).
  Sealing(Box<SealingPush>),
  /// Its sealed push, restaging, updates judged ahead, and in-flight homing state.
  Sealed(Box<HeldSealed>),
}

/// A git push's updates judged ahead of their landings (A-752 part 3c Unit B, B1; main's ruling of 2026-11-28 05:15,
/// W1): in a ready turn of its own once its work is built, each update's verdict is judged at its green's head through
/// the prepared-updates seam Mercurial's landing uses ([`PreparedCreates::judge_update_ahead`]), so the landing's step
/// takes it rather than judging the work itself, and judges again only one whose green moved since
/// (`repository.push.update_misses`). Held until its landing takes it, or given back with the decision.
struct JudgedAhead {
  /// The updates judged and not yet taken.
  updates: PreparedCreates,
  /// The update last judged ahead, its green and work: judged once, whatever its verdict, so a refused one goes on to
  /// its verdict rather than being judged every turn.
  tried: Option<(DbVolumeId, [u8; 32])>,
}

impl JudgedAhead {
  /// None judged.
  fn new() -> JudgedAhead {
    JudgedAhead {
      updates: PreparedCreates::updates_only(),
      tried: None,
    }
  }

  /// Gives back every update judged and not taken (its retention trued up).
  fn give_back(self, state: &mut ShardState) {
    self.updates.give_back(state);
  }
}

/// `repository`'s record on this shard's partition.
fn record_of(state: &ShardState, repository: RepositoryId) -> Result<RepositoryRecord, PushFailed> {
  let repositories = state.db.partition().repositories();
  repositories
    .repository(repository)
    .cloned()
    .ok_or(PushFailed::NotFound)
}

/// The refs `repository` advertises (module docs): each branch whose green holds a git head, by its ref, in git's
/// order (by name).
fn advertised_refs(state: &ShardState, repository: RepositoryId) -> Vec<(ObjectId, Vec<u8>)> {
  let Some(store) = state.vcs_stores.git_ref(repository) else {
    return Vec::new();
  };
  let repositories = state.db.partition().repositories();
  let mut refs: Vec<(ObjectId, Vec<u8>)> = repositories
    .branches(repository, "")
    .filter_map(|(name, green)| {
      let name = ref_of(name)?;
      Some((git_head(store, green_key(green))?, name))
    })
    .collect();
  refs.sort_unstable_by(|left, right| left.1.cmp(&right.1));
  refs
}

/// The ref the namespace name `name` is (module docs): none for a name that is no git ref. A new repository's default
/// branch is held to it too (`repository::root_binding`, A-685), and upload-pack's lender names the refs it lends by
/// the same rule (`crate::vcs_store::upload`, A-682), so both services see one ref a name.
pub(crate) fn ref_of(name: &str) -> Option<Vec<u8>> {
  if name.starts_with(HEADS) {
    return None;
  }
  let full = if name.starts_with(REFS) {
    name.as_bytes().to_vec()
  } else {
    [HEADS.as_bytes(), name.as_bytes()].concat()
  };
  refname::is_valid(&full).then_some(full)
}

/// The namespace name the ref `name` is bound under (module docs): none for a ref no namespace name is.
fn namespace_of(name: &[u8]) -> Option<&str> {
  let name = core::str::from_utf8(name).ok()?;
  let namespace = name.strip_prefix(HEADS).unwrap_or(name);
  (ref_of(namespace)?.as_slice() == name.as_bytes()).then_some(namespace)
}

/// The head of the newest of the store's versions of the green keyed `key`: none while it is unborn, or deleted.
fn git_head((content, git): (&ContentStore, &GitStore), key: u64) -> Option<ObjectId> {
  repo_git_head((content, &git.repository), key)
}

/// The head of the newest version of `key` in `repository`: none while unborn or deleted.
fn repo_git_head(
  (content, repository): (&ContentStore, &slates_git::store::Repository),
  key: u64,
) -> Option<ObjectId> {
  let newest = repository.versions(key).checked_sub(1)?;
  repository.head(content, key, newest)
}

/// Whether `ref_name` maps to a bound branch in `repository` holding a live git head in `store`.
fn is_live_ref(
  repositories: &slates_db::repository::Repositories,
  store: (&ContentStore, &slates_git::store::Repository),
  repository: RepositoryId,
  ref_name: &[u8],
) -> bool {
  namespace_of(ref_name)
    .and_then(|namespace| repositories.branch(repository, namespace))
    .is_some_and(|green| repo_git_head(store, green_key(green)).is_some())
}

/// Returns an existing live ancestor ref (a strict `'/'`-delimited prefix of `name`) not in
/// `deleted`, if any.
fn ancestor_ref_conflict(
  repositories: &slates_db::repository::Repositories,
  store: (&ContentStore, &slates_git::store::Repository),
  repository: RepositoryId,
  name: &[u8],
  deleted: &[&[u8]],
) -> Option<Vec<u8>> {
  for (at, &byte) in name.iter().enumerate() {
    if byte != b'/' {
      continue;
    }
    let prefix = name.get(..at)?;
    if !deleted.contains(&prefix) && is_live_ref(repositories, store, repository, prefix) {
      return Some(prefix.to_vec());
    }
  }
  None
}

/// Returns an existing live descendant ref (`<name>/...`) not in `deleted`, if any.
fn descendant_ref_conflict(
  repositories: &slates_db::repository::Repositories,
  store: (&ContentStore, &slates_git::store::Repository),
  repository: RepositoryId,
  name: &[u8],
  deleted: &[&[u8]],
) -> Option<Vec<u8>> {
  let namespace = namespace_of(name)?;
  let prefix = format!("{namespace}/");
  repositories
    .branches(repository, &prefix)
    .find_map(|(existing_ns, green)| {
      let full = ref_of(existing_ns)?;
      let conflicts = receive::refs_conflict(name, &full)
        && !deleted.contains(&full.as_slice())
        && repo_git_head(store, green_key(green)).is_some();
      conflicts.then_some(full)
    })
}

#[cfg(test)]
thread_local! {
  /// Number of `ref_conflict_in` lookups performed on this thread (non-vacuity & pacing counter
  /// for `ServerJudge` tests; zero production overhead).
  static REF_CONFLICT_IN_CALLS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// Returns the total number of `ref_conflict_in` calls observed on this test thread.
#[cfg(test)]
fn ref_conflict_in_calls() -> usize {
  REF_CONFLICT_IN_CALLS.with(core::cell::Cell::get)
}

/// Returns an existing live ref in `repository` that has a files-backend directory/file conflict
/// with `name` and is not among `deleted`, checking both `'/'`-delimited ancestors and descendants
/// of `name` across all ref namespaces (including hidden refs) and redacting any ref hidden by
/// `hidden` as [`receive::RefConflict::Hidden`].
fn ref_conflict_in<H: HiddenRefs + ?Sized>(
  repositories: &slates_db::repository::Repositories,
  store: (&ContentStore, &slates_git::store::Repository),
  repository: RepositoryId,
  hidden: &H,
  name: &[u8],
  deleted: &[&[u8]],
) -> Option<receive::RefConflict> {
  #[cfg(test)]
  REF_CONFLICT_IN_CALLS.with(|count| count.set(count.get().saturating_add(1)));
  let existing = ancestor_ref_conflict(repositories, store, repository, name, deleted)
    .or_else(|| descendant_ref_conflict(repositories, store, repository, name, deleted))?;
  Some(if hidden.is_hidden(&existing) {
    receive::RefConflict::Hidden
  } else {
    receive::RefConflict::Visible(existing)
  })
}

/// Re-checks live repository refs for a files-backend D/F conflict against `command` right before
/// appending, closing the cooperative-yield window between `Deciding`'s D/F check and
/// `push_sealed` while preserving stock Git 2.56.1 wording and hidden-ref redaction.
fn append_df_guard<H: HiddenRefs + ?Sized>(
  repositories: &slates_db::repository::Repositories,
  store: (&ContentStore, &slates_git::store::Repository),
  repository: RepositoryId,
  hidden: &H,
  command: &Command,
  reason: &[u8],
) -> Result<(), Declined> {
  if command.is_delete() {
    return Ok(());
  }
  match ref_conflict_in(repositories, store, repository, hidden, &command.name, &[]) {
    Some(conflict) => Err(receive::df_conflict_declined(
      reason,
      &command.name,
      &conflict,
    )),
    None => Ok(()),
  }
}

/// The green the ref `name` names in `repository`'s namespace (module docs).
fn bound(state: &ShardState, repository: RepositoryId, name: &[u8]) -> Option<DbVolumeId> {
  let namespace = namespace_of(name)?;
  state
    .db
    .partition()
    .repositories()
    .branch(repository, namespace)
}

/// The key of the green the ref `name` names in `repository`, where it is born: bound, and holding a git head in the
/// store.
fn born(
  state: &ShardState,
  (repository, name): (RepositoryId, &[u8]),
  store: (&ContentStore, &GitStore),
) -> Option<u64> {
  let key = green_key(bound(state, repository, name)?);
  git_head(store, key).map(|_| key)
}

/// A key no green of `repository` has in its git store, which a change is judged against where its ref names no born
/// green: the repository's own id's, minted by the counter its greens' ids are (`verbs::fresh_family_id_at`), so it is no
/// green's key. A create is so judged against no position of its own, as A-644 judges one: it brings every commit its
/// head reaches.
fn unheld_key(repository: RepositoryId) -> u64 {
  green_key(DbVolumeId {
    bytes: repository.bytes,
  })
}

/// The member of `repository` its git store keys `key` (`vcs_store::green_key`).
fn keyed(state: &ShardState, repository: RepositoryId, key: u64) -> Option<DbVolumeId> {
  let repositories = state.db.partition().repositories();
  repositories
    .member_keyed(repository, key)
    .map(|(green, _)| green)
}

/// The refs a pusher may not read under its repository's policy (module docs, "What is advertised"; A-622's Read).
/// upload-pack's lender hides the same refs from its reader by it (`crate::vcs_store::upload`, A-682), so a ref is
/// hidden alike from both services.
#[derive(Clone, Debug)]
pub(crate) struct PolicyHidden {
  /// The policy the push started under, compiled.
  policy: Compiled,
  /// The repository's record it was read from: its owner holds what no rule grants.
  record: RepositoryRecord,
  /// Who pushes.
  principal: Principal,
}

impl PolicyHidden {
  /// What `record`'s policy hides from `principal`; refused for a policy git's matcher cannot read.
  pub(crate) fn of(
    record: &RepositoryRecord,
    principal: &Principal,
  ) -> Result<PolicyHidden, PushRefusal> {
    Ok(PolicyHidden {
      policy: Compiled::of(record)?,
      record: record.clone(),
      principal: principal.clone(),
    })
  }
}

impl HiddenRefs for PolicyHidden {
  fn is_hidden(&self, name: &[u8]) -> bool {
    let asked = Asked {
      name: Name::Ref(name),
      right: Right::Read,
      brings: None,
    };
    admit_right(&self.policy, &self.record, &self.principal, &asked, 0).is_err()
  }
}

/// What a checked push is decided with (module docs, "Answering", items 1 and 2).
enum Prepared {
  /// Every command refused before any verdict.
  Declined(Declining),
  /// The push's objects' seal begun, a turn at a time (A-722 part 4).
  Sealing {
    /// The seal under way (boxed: it is most of a preparation's size).
    sealing: Box<SealingPush>,
    /// The push's name (module docs).
    name: [u8; 32],
  },
}

/// What a turn of a push's seal left (`ReceivePack::seal_turn`).
enum Sealed {
  /// Another turn is due.
  Turned,
  /// The store refused the seal: every command refused.
  Declined(Declining),
  /// Sealed, its hooks before the verdicts due.
  #[cfg(unix)]
  Hooking(Box<hooks::Hooking>),
  /// Sealed, its commands decided a step at a time.
  Deciding(Box<DecidingPush>),
}

/// Prepares `checked`, a push to `record`'s repository (module docs, "Answering", item 2), its
/// objects already admitted to `quarantine` as its pack arrived (A-719 part 3): sealed (emptied
/// first when the checks refused every command), or every command refused when the store did not
/// admit them (`unadmitted`).
fn prepare(
  state: &mut ShardState,
  record: &RepositoryRecord,
  checked: &Checked,
  (quarantine, unadmitted): (Option<GitPush>, Option<GitRefused>),
) -> Result<Prepared, PushFailed> {
  let quarantine = match quarantine {
    Some(quarantine) => quarantine,
    None => GitPush::begin(&state.vcs_stores, record.id).ok_or(PushFailed::NoStore)?,
  };
  if let Some(refused) = unadmitted {
    quarantine.abandon(state);
    return Ok(Prepared::Declined(Declining::unadmitted(&refused)));
  }
  let judged = checked.early.iter().any(Option::is_none);
  let mut push = if judged {
    quarantine
  } else {
    quarantine.abandon(state);
    GitPush::begin(&state.vcs_stores, record.id).ok_or(PushFailed::NoStore)?
  };
  if judged {
    push.set_reachability(checked.reachability.clone());
    push.note_external_ref_deltas(checked.has_external_ref_deltas());
  }
  match push.sealing(state) {
    Ok(sealing) => Ok(Prepared::Sealing {
      sealing: Box::new(sealing),
      name: push_name(record.id, &checked.request),
    }),
    Err(refused) => Ok(Prepared::Declined(Declining::unadmitted(&refused))),
  }
}

/// Counts a step of a push of `repository`'s that began at `began` on the shard's clock and read `bytes_in` of the
/// client's bytes on the repository's usage row (A-724 piece 1, `slates_vcs::usage`).
fn charge_step(state: &mut ShardState, repository: RepositoryId, began: u64, bytes_in: u64) {
  charge_phase(
    state,
    repository,
    began,
    bytes_in,
    if bytes_in > 0 { PHASE_INPUT } else { PHASE_END },
  );
}

/// Format: a push step's phase in [`PhaseLongest`]: a run of the body read.
const PHASE_INPUT: usize = 0;
/// Format: the step that ends the body.
const PHASE_END: usize = 1;
/// Format: a turn of the pack's checks (A-719), an answer step that answers `Turned`.
const PHASE_CHECK: usize = 2;
/// Format: the answer's last step (seal, hooks' views, verdicts, commit and report), one that answers `Answered`.
const PHASE_ANSWER: usize = 3;
/// Derived: the phases a push's steps are counted in, the last one's index and one.
const PHASES: usize = PHASE_ANSWER + 1;

/// Each phase's steps of a git push on this shard, per repository (A-724's profile: where a push holds its shard, and
/// how long it waits between its steps): indexed by phase [input, end, check turn, answer].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PhaseSteps {
  /// The longest step of each phase, nanoseconds.
  pub(crate) longest: [u64; PHASES],
  /// Steps of each phase.
  pub(crate) steps: [u64; PHASES],
  /// The nanoseconds those steps ran.
  pub(crate) ns: [u64; PHASES],
  /// The nanoseconds from the repository's previous push step's end to each step's start, summed by the step's phase:
  /// before a check turn or an answer step, the time the push waited for its shard (it was ready); before an input step,
  /// that and the client's bytes.
  pub(crate) gap_ns: [u64; PHASES],
  /// The nanoseconds from each push's beginning (its session made, `vcs_usage`'s `begun`) to its first step.
  pub(crate) first_gap_ns: u64,
  /// The shard clock at the repository's latest push step's end; zero before its first.
  last_end: u64,
  /// The shard clock at a push's beginning while its first step is still to come.
  begun_at: Option<u64>,
}

/// [`PhaseSteps`] by repository on this shard: one entry a repository with a push stepped here, so bounded by the
/// partition's repositories.
pub(crate) type PhaseLongest = std::collections::BTreeMap<RepositoryId, PhaseSteps>;

std::thread_local! {
  /// This shard's [`PhaseLongest`].
  static PHASE_LONGEST: std::cell::RefCell<PhaseLongest> = const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

/// `repository`'s push steps by phase on this shard ([`PhaseSteps`]): zeros where none ran.
pub(crate) fn phase_longest(repository: RepositoryId) -> PhaseSteps {
  PHASE_LONGEST.with(|longest| {
    longest
      .try_borrow()
      .ok()
      .and_then(|longest| longest.get(&repository).copied())
      .unwrap_or_default()
  })
}

/// Counts a step of phase `phase` ([`PhaseSteps`]) on the repository's usage row and its phase's steps.
fn charge_phase(
  state: &mut ShardState,
  repository: RepositoryId,
  began: u64,
  bytes_in: u64,
  phase: usize,
) {
  let now = slates_rt::futures::now_ns();
  let step_ns = now.saturating_sub(began);
  state
    .vcs_usage
    .stepped(&repository, Work::Intake, (step_ns, bytes_in), now);
  PHASE_LONGEST.with(|longest| {
    if let Ok(mut longest) = longest.try_borrow_mut() {
      let entry = longest.entry(repository).or_default();
      let gap = match entry.begun_at.take() {
        Some(begun) => {
          entry.first_gap_ns = entry
            .first_gap_ns
            .saturating_add(began.saturating_sub(begun));
          0
        }
        None if entry.last_end == 0 => 0,
        None => began.saturating_sub(entry.last_end),
      };
      entry.last_end = now;
      if let (Some(most), Some(steps), Some(ns), Some(gaps)) = (
        entry.longest.get_mut(phase),
        entry.steps.get_mut(phase),
        entry.ns.get_mut(phase),
        entry.gap_ns.get_mut(phase),
      ) {
        *most = (*most).max(step_ns);
        *steps = steps.saturating_add(1);
        *ns = ns.saturating_add(step_ns);
        *gaps = gaps.saturating_add(gap);
      }
    }
  });
}

/// Counts a step of a push's answer that began at `began` (A-724 piece 1), and the push as answered when the step
/// answered it whole, its `read_bytes` learned as the repository's demand (A-724 piece 2).
fn charge_answer(
  state: &mut ShardState,
  (repository, read_bytes): (RepositoryId, u64),
  began: u64,
  stepped: &Result<Answering, PushFailed>,
) {
  let phase = if matches!(stepped, Ok(Answering::Answered(_))) {
    PHASE_ANSWER
  } else {
    PHASE_CHECK
  };
  charge_phase(state, repository, began, 0, phase);
  if let Ok(Answering::Answered(_)) = stepped {
    state.vcs_usage.answered(
      &repository,
      Work::Intake,
      read_bytes,
      slates_rt::futures::now_ns(),
    );
  }
}

/// The first git hook `record`'s policy configures, if any (A-622 part 1: one hook a git point).
fn git_hook(record: &RepositoryRecord) -> Option<&HookConfig> {
  record
    .policy
    .hooks
    .iter()
    .find(|hook| hook.point.tool() == VcsTool::Git)
}

/// The push's name (module docs): its repository, then each command's old and new ids and its ref, the ref's length
/// first, hashed under the push's own context.
fn push_name(repository: RepositoryId, request: &Request) -> [u8; 32] {
  let mut hasher = blake3::Hasher::new_derive_key(PUSH_NAME_CONTEXT);
  hasher.update(&repository.bytes);
  for command in &request.commands {
    let len = u64::try_from(command.name.len()).unwrap_or(u64::MAX);
    hasher.update(command.old.as_bytes());
    hasher.update(command.new.as_bytes());
    hasher.update(&len.to_le_bytes());
    hasher.update(&command.name);
  }
  *hasher.finalize().as_bytes()
}

/// A judge refusing every command it is asked about for one reason, before any verdict (module docs, "Answering",
/// items 1 and 2).
struct Declining {
  /// The reason, in slates' words.
  reason: &'static [u8],
  /// Why, the band-2 line after each command's ref.
  why: Vec<u8>,
}

impl Declining {
  /// Every command refused while `hook` is configured and nothing here shows its view (module docs,
  /// "Answering", item 1): before this daemon has published its root mount (`root_published` false) in words naming
  /// that, since a hook is shown its view beneath it (A-645 P3, main's ruling 1); after, `hook not run`.
  fn hook(hook: &HookConfig, root_published: bool) -> Declining {
    if !root_published {
      let why = format!(
        "the repository's {} hook cannot run here: this daemon holds no standing grant to show it its view (--vcs-store)",
        hook.name
      );
      return Declining {
        reason: ROOT_UNPUBLISHED,
        why: why.into_bytes(),
      };
    }
    let why = format!(
      "the repository's {} hook cannot run here yet: its view of the push is not served",
      hook.name
    );
    Declining {
      reason: HOOK_NOT_RUN,
      why: why.into_bytes(),
    }
  }

  /// Every command refused because the store did not admit the push's objects, for `refused`.
  fn unadmitted(refused: &GitRefused) -> Declining {
    Declining {
      reason: NOT_ADMITTED,
      why: words(refused),
    }
  }
}

impl Judge for Declining {
  type Accepted = Infallible;

  fn judge(&mut self, command: &Command, _pushed: &Pushed<'_>) -> Result<Infallible, Declined> {
    let line = [
      command.name.as_slice(),
      b": ".as_slice(),
      self.why.as_slice(),
    ]
    .concat();
    Err(Declined {
      reason: self.reason.to_vec(),
      hook: Vec::new(),
      message: Some(receive::message(&line)),
    })
  }

  fn append(
    &mut self,
    _command: &Command,
    accepted: Infallible,
  ) -> Result<Vec<Reported>, Declined> {
    match accepted {}
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, Infallible)>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    match accepted.into_iter().next() {
      Some((_, accepted)) => match accepted {},
      None => Ok(Vec::new()),
    }
  }
}

/// What a push's hooks before the verdicts decided of its commands (module docs, "Answering", item
/// 1; A-665 part 3): a refusal every command takes, where `pre-receive` refused the push or could
/// not run, and each `update` hook's refusal of its own command, or its not running. Empty where no
/// hook ran.
#[derive(Debug, Default)]
struct HookVerdicts {
  /// The refusal every command takes.
  every: Option<Every>,
  /// Each `update` hook's refusal, by its command's ref.
  each: BTreeMap<Vec<u8>, Declined>,
}

/// The refusal every command of a push takes ([`HookVerdicts::every`]).
#[derive(Debug)]
// Made by the hooks alone, which run where a hook driver does (`hooks`, Unix).
#[cfg_attr(not(unix), allow(dead_code))]
struct Every {
  /// The report's reason, in git's words or slates'.
  reason: &'static [u8],
  /// The hook's words, relayed once, with the first command refused.
  words: Vec<u8>,
  /// Why, in slates' words, the band-2 line after each command's ref; none where git writes no line
  /// of its own.
  why: Option<Vec<u8>>,
}

impl HookVerdicts {
  /// The refusal of the command of ref `name`, where the hooks refused it.
  /// Whether a hook verdict declines `name` (non-consuming peek for `ready()`).
  fn is_declined(&self, name: &[u8]) -> bool {
    self.every.is_some() || self.each.contains_key(name)
  }

  fn declined(&mut self, name: &[u8]) -> Option<Declined> {
    if let Some(every) = &mut self.every {
      return Some(Declined {
        reason: every.reason.to_vec(),
        hook: core::mem::take(&mut every.words),
        message: every
          .why
          .as_ref()
          .map(|why| receive::message(&[name, b": ".as_slice(), why].concat())),
      });
    }
    self.each.remove(name)
  }
}

/// One accepted command as A-635 appends it: its change, and A-662's store move.
type Planned = (BranchChange, StoreMove);

/// The turns pushes' work builds took on this shard (A-752; status `push.build.*`): each turn of a command's build
/// before its verdict, timed on the shard's clock.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PushTurns {
  /// The build turns taken.
  pub(crate) turns: u64,
  /// The turns that ran past their budget by more than their build's longest unit and the scheduler's own overrun: the
  /// pacing's failure, zero in every correct use.
  pub(crate) past_budget: u64,
  /// The longest turn, nanoseconds.
  pub(crate) longest_ns: u64,
  /// The longest unit of any build, nanoseconds.
  pub(crate) longest_unit_ns: u64,
  /// The longest opening of a turn, nanoseconds: what it did before its first unit (the admission's turn, the views).
  pub(crate) longest_opening_ns: u64,
  /// The quanta turns took past their first because no one waited (A-783): the non-vacuity count of the extension.
  pub(crate) more_quanta: u64,
  /// The units the turns ran (A-752: a build works a unit at a time, at least one a file it changes, whatever the
  /// quantum the shard keeps).
  pub(crate) units: u64,
  /// The turns that yielded to someone waiting at a quantum's end (A-783).
  pub(crate) yielded: u64,
}

/// The shard's pacing environment (A-783): its clock, its probe of whether anyone else waits, its step quantum, its
/// ceiling (the watchdog's look) and a unit estimate's target error (the scheduler's own measured jitter over the
/// quantum). Every paced path on a shard steps under it: the push build, a checkpoint's identity fold (A-579).
pub(crate) fn shard_pace_env(state: &ShardState) -> slates_pace::Env {
  let quantum = state.config.step_quantum_ns();
  slates_pace::Env {
    clock: slates_rt::futures::now_ns,
    waiting: slates_rt::futures::others_waiting,
    quantum_ns: quantum,
    ceiling_ns: slates_rt::futures::step_ceiling_ns().unwrap_or(quantum),
    target_ppm: target_ppm(slates_rt::futures::scheduler_overrun_ns(), quantum),
  }
}

/// A unit estimate's target relative error, parts per million (A-783, `slates_pace::Env::target_ppm`): the scheduler's
/// own measured jitter over the quantum, at least one part, at most the whole ([`slates_pace::target_ppm`], which the
/// runtime's harvest period reads too).
pub(crate) fn target_ppm(jitter_ns: u64, quantum_ns: u64) -> u64 {
  slates_pace::target_ppm(jitter_ns, quantum_ns)
}

impl PushTurns {
  /// A turn that took `took` nanoseconds against `budget`: its opening, its build's longest unit so far and its tail.
  fn counted(&mut self, took: u64, (budget, (opening, unit, tail)): (u64, (u64, u64, u64))) {
    self.turns = self.turns.saturating_add(1);
    self.longest_ns = self.longest_ns.max(took);
    self.longest_unit_ns = self.longest_unit_ns.max(unit);
    self.longest_opening_ns = self.longest_opening_ns.max(opening);
    let unit = opening.saturating_add(unit).saturating_add(tail);
    let noise =
      slates_rt::registry::with_current(|context| context.counters().scheduler_overrun_ns)
        .unwrap_or(0);
    if took.saturating_sub(budget) > unit.saturating_add(noise) {
      self.past_budget = self.past_budget.saturating_add(1);
    }
  }

  /// What a turn's step did (A-783): the quanta it took past its first, and whether it yielded to someone waiting.
  fn stepped(&mut self, report: Option<slates_pace::Report>) {
    let Some(report) = report else {
      return;
    };
    self.more_quanta = self
      .more_quanta
      .saturating_add(report.quanta.saturating_sub(1));
    self.units = self.units.saturating_add(report.units);
    if report.stop == Some(slates_pace::Stop::Waiting) {
      self.yielded = self.yielded.saturating_add(1);
    }
  }

  /// Its status rows.
  pub(crate) fn rows(&self) -> [(&'static str, u64); 8] {
    [
      ("push.build.units", self.units),
      ("push.build.more_quanta", self.more_quanta),
      ("push.build.yielded", self.yielded),
      ("push.build.turns", self.turns),
      ("push.build.past_budget", self.past_budget),
      ("push.build.longest_ns", self.longest_ns),
      ("push.build.longest_unit_ns", self.longest_unit_ns),
      ("push.build.longest_opening_ns", self.longest_opening_ns),
    ]
  }
}

/// What a push's policy checks keep from ref to ref (module docs, "Answering", item 3): its repository's policy compiled
/// once for all of them, and the verdict of the command under way. The compiled policy is kept by its version, which
/// counts the times it was set: a policy its owner sets while the push decides has another version, so the next ref is
/// judged by it and never by the one it replaced.
struct PolicyChecked {
  /// The repository the policy is of.
  repository: RepositoryId,
  /// The policy's version it was compiled at.
  version: u64,
  /// The policy compiled.
  compiled: Compiled,
  /// The policy's trusted signers, once a requirement read them.
  signers: Option<Vec<TrustedKey>>,
  /// Whether the policy was compiled by the last check rather than kept from an earlier ref's.
  fresh: bool,
  /// The command under way's verdict, computed in [`ServerJudge::policy_ready`] and consumed by
  /// [`ServerJudge::admitted`] in the same shard step, so its walk runs once a ref.
  verdict: Option<PolicyVerdict>,
}

/// A command's policy verdict, kept for the step that computed it ([`PolicyChecked`]).
struct PolicyVerdict {
  name: Vec<u8>,
  old: ObjectId,
  new: ObjectId,
  outcome: Result<(), Declined>,
}

impl PolicyVerdict {
  /// Whether this verdict is `command`'s.
  fn matches(&self, command: &Command) -> bool {
    self.name == command.name && self.old == command.old && self.new == command.new
  }
}

impl PolicyChecked {
  /// `record`'s policy compiled: what `kept` holds where that is this repository's policy at this version, compiled
  /// into it otherwise. Refused, `kept` holds nothing, so the next ref compiles it again and is refused too.
  fn current<'k>(
    kept: &'k mut Option<PolicyChecked>,
    record: &RepositoryRecord,
  ) -> Result<&'k mut PolicyChecked, PushRefusal> {
    let held = kept
      .take()
      .filter(|held| held.repository == record.id && held.version == record.policy.version);
    let current = if let Some(held) = held {
      PolicyChecked {
        fresh: false,
        ..held
      }
    } else {
      PolicyChecked {
        repository: record.id,
        version: record.policy.version,
        compiled: Compiled::of(record)?,
        signers: None,
        fresh: true,
        verdict: None,
      }
    };
    Ok(kept.insert(current))
  }

  /// Counts on `state` what the check just made did with the policy `kept` holds ([`POLICY_COMPILES`],
  /// [`POLICY_REUSES`]).
  fn count(kept: Option<&PolicyChecked>, state: &mut ShardState) {
    if let Some(held) = kept {
      let counter = if held.fresh {
        POLICY_COMPILES
      } else {
        POLICY_REUSES
      };
      state.count(counter, 1);
    }
  }
}

/// Counter: policies compiled for pushes' refs ([`PolicyChecked`]): one a push, and one more for each version set while it
/// decides. Format: a counter name.
pub(crate) const POLICY_COMPILES: &str = "vcs.git.push.policy_compiles";

/// Counter: refs judged by a policy compiled for an earlier ref of their push ([`PolicyChecked`]): its non-vacuity.
/// Format: a counter name.
pub(crate) const POLICY_REUSES: &str = "vcs.git.push.policy_reuses";

/// Cached single-step create verdict computed in [`ServerJudge::build_turn`] and consumed
/// immediately by [`ServerJudge::verdict`] in the same synchronous shard step (eliminating
/// duplicate `ShardGreens` lookups and tag/commit parsing per create ref).
struct PreparedCreateEntry {
  name: Vec<u8>,
  old: ObjectId,
  new: ObjectId,
  result: Result<Entry, Declined>,
  took_ns: u64,
}

impl PreparedCreateEntry {
  /// Whether this cached create verdict belongs to `command`.
  fn matches(&self, command: &Command) -> bool {
    self.name == command.name && self.old == command.old && self.new == command.new
  }
}

/// Derived: target duration for one batched non-atomic `push_sealed` transaction: half of
/// [`crate::config::STEP_QUANTUM_CEILING_NS`] (`250 µs`), matching the half-quantum slice rule
/// so each batch keeps 2x headroom beneath the `500 µs` R9 step ceiling (`LOADED_LATENCY_BAR / 2`,
/// A-928).
const NON_ATOMIC_BATCH_TARGET_NS: u64 = crate::config::STEP_QUANTUM_CEILING_NS / 2;
const _: () = assert!(NON_ATOMIC_BATCH_TARGET_NS >= 1);

/// Derived: initial per-flush ref ceiling before the first multi-ref batch measurement on this
/// push: [`NON_ATOMIC_BATCH_TARGET_NS`] divided by [`crate::config::PROVISION_FLOOR_NS`] (`5`
/// refs, pricing each ref against the `50 µs` R9 provision floor).
const NON_ATOMIC_INITIAL_BATCH_LIMIT_U64: u64 =
  NON_ATOMIC_BATCH_TARGET_NS / crate::config::PROVISION_FLOOR_NS;

/// Derived: maximum per-flush growth multiple (`2x`) so the adaptive batch ceiling ramps smoothly
/// without overshooting [`crate::config::STEP_QUANTUM_CEILING_NS`].
const NON_ATOMIC_GROWTH_FACTOR: usize = 2;

/// Derived: EMA smoothing divisor (`2`) averaging prior and observed per-ref nanoseconds on fast
/// batches so a single cache-hot flush cannot spike the next batch past the step ceiling.
const NON_ATOMIC_EMA_DIVISOR: u64 = 2;

/// Format: two `':'` separators in `repository::member_name` (`"{repository}:{branch}:{id_hex}"`).
const MEMBER_NAME_SEPARATORS: usize = 2;

/// Format: two ASCII hex digits per byte of [`DbVolumeId`] in `repository::member_name`.
const HEX_DIGITS_PER_BYTE: usize = 2;

/// Initial per-flush ref ceiling derived from [`NON_ATOMIC_INITIAL_BATCH_LIMIT_U64`] (at least 1).
fn initial_batch_limit() -> usize {
  usize::try_from(NON_ATOMIC_INITIAL_BATCH_LIMIT_U64)
    .unwrap_or(1)
    .max(1)
}

/// Kind of non-atomic commands in a batch, used to recalibrate per-ref quantum pacing whenever a
/// push switches between lightweight deferred creates, materialized updates, and deletes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchKind {
  CreateDeferred,
  Update,
  Delete,
}

/// One judged command entry paired with the monotonic per-push `batch_slot` assigned during
/// `ServerJudge::ready` so both non-atomic `append` and `append_atomic` resolve their pre-admitted
/// `Move` from `SealedPush::prepared_by_slot` in O(1) with zero linear scans or leaks.
struct AcceptedEntry {
  entry: Entry,
  slot: u64,
}

/// One accepted non-atomic command staged for a quantum-bounded batched `push_sealed` DB
/// transaction.
struct StagedNonAtomic {
  command: Command,
  /// Monotonic per-push slot id correlating this staged entry with its pre-admitted `Move` in
  /// `SealedPush::prepared_by_slot` and any `StagedBase::Pending(batch_slot)` base references from
  /// later entries in the same batch (Wave 12-C).
  batch_slot: u64,
  /// Expected `(green, head_version)` read by `Verdicts` for CAS verification prior to commit.
  expected_head: Option<(DbVolumeId, u64)>,
  planned: Planned,
}

/// Buffered accepted commands of a non-atomic push committed together in quantum-bounded
/// `push_sealed` DB transactions when uncontended, with `Admission`-bounded staging memory,
/// cooperative intra-batch A-850 base visibility, synchronous intra-push D/F handling, and
/// deterministic CAS/D/F pre-filtering + per-ref fallback.
#[derive(Default)]
struct NonAtomicBatch {
  entries: Vec<StagedNonAtomic>,
  names: BTreeSet<String>,
  greens: BTreeSet<DbVolumeId>,
  /// Strictly monotonic per-push slot counter (never reset across `flush_non_atomic` so earlier
  /// batch slots can never alias later batch slots in `SealedPush::prepared_by_slot`).
  next_batch_slot: u64,
  /// Active monotonic slot assigned to the command currently being prepared in `ServerJudge::ready`
  /// and consumed in `ServerJudge::judge` (or discarded on decline).
  active_slot: Option<(Vec<u8>, ObjectId, u64)>,
  /// Peeled commit -> `StagedBase::Pending(batch_slot)` for moves staged in `entries` (cleared on
  /// flush; first staged entry per commit wins, matching `Repository::peeled_ids`). Charged
  /// conservatively once per staged non-delete command in [`staged_item_bytes`].
  staged_peeled: StagedPeeled,
  df_revision: u64,
  staged_chain_bytes: usize,
  /// Admission-charged byte footprint of staged `entries`, `names`, `greens`, and `staged_peeled`.
  staged_bytes: u64,
  /// Admission-charged byte footprint of `late_declined`.
  late_declined_bytes: u64,
  /// Admission-charged byte footprint of `df_sync_refs`.
  df_sync_bytes: u64,
  /// Active [`slates_git::Hold`] covering `staged_bytes + late_declined_bytes + df_sync_bytes`.
  hold: Option<slates_git::Hold>,
  /// Adaptive per-flush ref ceiling (`0` means uninitialized -> [`initial_batch_limit`]).
  batch_limit: usize,
  /// Smoothed observed nanoseconds per flushed ref for the current [`Self::last_kind`].
  ema_ns_per_ref: u64,
  /// Kind of the latest staged/flushed batch for kind-transition recalibration.
  last_kind: Option<BatchKind>,
  /// Next shard timestamp at which staging probes `others_waiting()`.
  next_wait_ask_ns: u64,
  /// Set when `others_waiting()` fired during staging or immediately after a flush so
  /// `answer_step_paced` hands the shard back immediately.
  yield_requested: bool,
  /// Set when `flush_non_atomic` ran during the current `step_with` turn so
  /// `stage_non_atomic_and_pace` never triggers a second batch flush in the same shard step
  /// (R9 / W10-C R8 P3).
  flushed_in_step: bool,
  /// Ref names participating in any intra-push D/F ancestor/descendant pair, committed
  /// synchronously in `ServerJudge::append` so `applied_refs` never records a phantom ref.
  df_sync_refs: BTreeSet<Vec<u8>>,
  /// Set when `Admission` lacks room to hold `df_sync_refs`, forcing synchronous commits without
  /// unbounded metadata allocation.
  force_sync_all: bool,
  late_declined: Vec<(Command, Declined)>,
}

/// Extracts `(namespace_name, target_green, chain_bound)` from a planned change.
fn planned_meta(planned: &Planned) -> (Option<String>, Option<DbVolumeId>, usize) {
  match &planned.0 {
    BranchChange::Update { green, work } => (
      None,
      Some(*green),
      slates_merge::chain_entry::entry_bound(work),
    ),
    BranchChange::UpdateDeferred { green, push } => (None, Some(*green), push.encode().len()),
    BranchChange::CreateDeferred { name, push, .. } => {
      (Some(name.clone()), None, push.encode().len())
    }
    BranchChange::Create { name, work, .. } => (
      Some(name.clone()),
      None,
      work
        .as_ref()
        .map_or(0, slates_merge::chain_entry::entry_bound),
    ),
    BranchChange::Delete { name, .. } => {
      let green = match planned.1.0 {
        Target::Green(green) => Some(green),
        Target::Created(_) => None,
      };
      (Some(name.clone()), green, 0)
    }
  }
}

/// Classifies `planned` into its [`BatchKind`] for adaptive per-ref quantum pacing.
fn batch_kind_of(planned: &Planned) -> BatchKind {
  match &planned.0 {
    BranchChange::CreateDeferred { .. } => BatchKind::CreateDeferred,
    BranchChange::Delete { .. } => BatchKind::Delete,
    BranchChange::Update { .. }
    | BranchChange::UpdateDeferred { .. }
    | BranchChange::Create { .. } => BatchKind::Update,
  }
}

/// Heap + struct bytes held in [`NonAtomicBatch`] for one staged command, charged to `Admission`.
fn staged_item_bytes(command: &Command, planned: &Planned, ns: &str, has_green: bool) -> u64 {
  let change_heap = match &planned.0 {
    BranchChange::Update { work, .. } => slates_merge::chain_entry::entry_bound(work),
    BranchChange::UpdateDeferred { push, .. } => push.push().head.map_or(0, <[u8]>::len),
    BranchChange::CreateDeferred { name, push, .. } => name
      .len()
      .saturating_add(push.push().head.map_or(0, <[u8]>::len)),
    BranchChange::Create { name, work, .. } => name.len().saturating_add(
      work
        .as_ref()
        .map_or(0, slates_merge::chain_entry::entry_bound),
    ),
    BranchChange::Delete { name, .. } => name.len(),
  };
  let target_heap = match &planned.1.0 {
    Target::Created(name) => name.len(),
    Target::Green(_) => 0,
  };
  let total = core::mem::size_of::<StagedNonAtomic>()
    .saturating_add(command.name.len())
    .saturating_add(change_heap)
    .saturating_add(target_heap)
    .saturating_add(core::mem::size_of::<String>())
    .saturating_add(ns.len())
    .saturating_add(if has_green {
      core::mem::size_of::<DbVolumeId>()
    } else {
      0
    })
    .saturating_add(if command.is_delete() {
      0
    } else {
      StagedPeeled::ENTRY_BYTES
    });
  u64::try_from(total).unwrap_or(u64::MAX)
}

/// Heap + struct bytes held in [`NonAtomicBatch::late_declined`] for one refused command.
fn late_declined_bytes(command: &Command, declined: &Declined) -> u64 {
  let total = core::mem::size_of::<(Command, Declined)>()
    .saturating_add(command.name.len())
    .saturating_add(declined.reason.len())
    .saturating_add(declined.hook.len())
    .saturating_add(declined.message.as_ref().map_or(0, Vec::len));
  u64::try_from(total).unwrap_or(u64::MAX)
}

/// Updates smoothed per-ref nanoseconds for [`NonAtomicBatch::record_commit_timing`].
fn updated_ema_ns_per_ref(prev: u64, per_ref: u64, elapsed_ns: u64) -> u64 {
  if prev == 0 || elapsed_ns > NON_ATOMIC_BATCH_TARGET_NS {
    return per_ref;
  }
  prev
    .saturating_add(per_ref)
    .checked_div(NON_ATOMIC_EMA_DIVISOR)
    .unwrap_or(per_ref)
    .max(1)
}

/// Computes the next adaptive per-flush ref ceiling from the measured `elapsed_ns` of `flushed`
/// refs against [`NON_ATOMIC_BATCH_TARGET_NS`] and [`crate::config::STEP_QUANTUM_CEILING_NS`].
fn adapted_batch_limit(cur: usize, flushed: usize, elapsed_ns: u64, ema_ns_per_ref: u64) -> usize {
  let derived_u64 = NON_ATOMIC_BATCH_TARGET_NS
    .checked_div(ema_ns_per_ref.max(1))
    .unwrap_or(1)
    .max(1);
  let derived = usize::try_from(derived_u64).unwrap_or(usize::MAX).max(1);
  if elapsed_ns > crate::config::STEP_QUANTUM_CEILING_NS {
    let halved = cur
      .checked_div(NON_ATOMIC_GROWTH_FACTOR)
      .unwrap_or(1)
      .max(1);
    return derived.min(halved).max(1);
  }
  if elapsed_ns > NON_ATOMIC_BATCH_TARGET_NS {
    return derived.min(cur.saturating_sub(1).max(1)).max(1);
  }
  if flushed >= cur {
    return derived
      .min(cur.saturating_mul(NON_ATOMIC_GROWTH_FACTOR))
      .max(1);
  }
  cur
}

/// Inserts `name` into `batch.df_sync_refs` if its admission charge fits within `budget`; returns
/// `false` if `budget` is exceeded (caller flips `force_sync_all`).
fn record_df_sync_ref(batch: &mut NonAtomicBatch, name: &[u8], budget: u64) -> bool {
  if batch.df_sync_refs.contains(name) {
    return true;
  }
  let cost =
    u64::try_from(core::mem::size_of::<Vec<u8>>().saturating_add(name.len())).unwrap_or(u64::MAX);
  let next = batch.df_sync_bytes.saturating_add(cost);
  if next > budget {
    return false;
  }
  batch.df_sync_bytes = next;
  batch.df_sync_refs.insert(name.to_vec());
  true
}

/// Scans sorted unique ref names for any `'/'`-delimited ancestor/descendant pair and marks both
/// endpoints in `batch.df_sync_refs` (or falls back to `force_sync_all` if `budget` is exceeded).
fn mark_intra_push_df_pairs(sorted: &[&[u8]], batch: &mut NonAtomicBatch, budget: u64) {
  for &name in sorted {
    for (pos, &byte) in name.iter().enumerate() {
      if byte != b'/' {
        continue;
      }
      let Some(prefix) = name.get(..pos) else {
        continue;
      };
      if sorted.binary_search(&prefix).is_err() {
        continue;
      }
      if !record_df_sync_ref(batch, name, budget) || !record_df_sync_ref(batch, prefix, budget) {
        batch.df_sync_refs.clear();
        batch.df_sync_bytes = 0;
        batch.force_sync_all = true;
        return;
      }
    }
  }
}

impl NonAtomicBatch {
  /// Pre-computes refs participating in any intra-push D/F ancestor/descendant pair and charges
  /// the resulting set to `admission`, falling back to `force_sync_all` when admission is tight.
  fn init_df_sync(&mut self, commands: &[Command], admission: &mut Admission) {
    if commands.len() <= 1 {
      return;
    }
    let scratch_bytes = u64::try_from(commands.len().saturating_mul(core::mem::size_of::<&[u8]>()))
      .unwrap_or(u64::MAX);
    let Ok(scratch_hold) = admission.hold(scratch_bytes) else {
      self.force_sync_all = true;
      return;
    };
    let mut sorted: Vec<&[u8]> = commands.iter().map(|cmd| cmd.name.as_slice()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let budget = admission.left();
    mark_intra_push_df_pairs(&sorted, self, budget);
    drop(sorted);
    admission.release(scratch_hold);
    self.sync_admission(admission);
  }

  /// Whether `name` must commit synchronously in `ServerJudge::append` (participates in an
  /// intra-push D/F conflict or `force_sync_all` active under tight admission).
  fn must_commit_sync(&self, name: &[u8]) -> bool {
    self.force_sync_all || self.df_sync_refs.contains(name)
  }

  /// Whether no commands are staged.
  fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Active adaptive per-flush ref ceiling (at least 1).
  fn effective_limit(&self) -> usize {
    if self.batch_limit == 0 {
      initial_batch_limit()
    } else {
      self.batch_limit
    }
  }

  /// Total bytes currently held for `staged_bytes + late_declined_bytes`
  /// (excluding `df_sync_bytes`, which stays fixed for the push).
  fn active_buffer_bytes(&self) -> u64 {
    self.staged_bytes.saturating_add(self.late_declined_bytes)
  }

  /// Returns `(slot, replaced_slot)` for `command`, allocating a fresh monotonic `batch_slot`
  /// whenever `command` differs from `active_slot` and returning any superseded active slot so
  /// the caller discards it from `SealedPush::prepared_by_slot` immediately.
  fn slot_for(&mut self, command: &Command) -> (u64, Option<u64>) {
    if let Some((name, new, slot)) = &self.active_slot
      && name == &command.name
      && *new == command.new
    {
      return (*slot, None);
    }
    let replaced = self.active_slot.take().map(|(_, _, old)| old);
    let slot = self.next_batch_slot;
    self.next_batch_slot = self.next_batch_slot.saturating_add(1);
    self.active_slot = Some((command.name.clone(), command.new, slot));
    (slot, replaced)
  }

  /// Consumes `(slot, replaced_slot)` for `command` once judged (allocating a fresh slot if
  /// `ready_non_delete` did not assign one, e.g., for deletes).
  fn take_slot_for(&mut self, command: &Command) -> (u64, Option<u64>) {
    let (slot, replaced) = self.slot_for(command);
    self.active_slot = None;
    (slot, replaced)
  }

  /// Takes and clears any active slot after a command is declined so its pre-admitted move is
  /// discarded from `SealedPush::prepared_by_slot` and later commands get a distinct slot.
  fn take_active_slot(&mut self) -> Option<u64> {
    self.active_slot.take().map(|(_, _, slot)| slot)
  }

  /// Reconciles `self.hold` against `admission` to cover all live batch metadata bytes.
  fn sync_admission(&mut self, admission: &mut Admission) {
    if let Some(hold) = self.hold.take() {
      admission.release(hold);
    }
    let needed = self
      .active_buffer_bytes()
      .saturating_add(self.df_sync_bytes);
    if needed > 0 {
      let to_hold = needed.min(admission.left());
      if let Ok(hold) = admission.hold(to_hold) {
        self.hold = Some(hold);
      }
    }
  }

  /// Releases `self.hold` back to `admission` and clears `df_sync_refs`.
  fn release_admission(&mut self, admission: &mut Admission) {
    if let Some(hold) = self.hold.take() {
      admission.release(hold);
    }
    self.df_sync_refs.clear();
    self.df_sync_bytes = 0;
  }

  /// Records a late refusal and accounts its byte footprint toward `Admission`.
  fn push_late_declined(&mut self, command: Command, declined: Declined) {
    let bytes = late_declined_bytes(&command, &declined);
    self.late_declined_bytes = self.late_declined_bytes.saturating_add(bytes);
    self.late_declined.push((command, declined));
  }

  /// Takes all accumulated late refusals and zeroes their tracked byte footprint.
  fn take_late_declined(&mut self) -> Vec<(Command, Declined)> {
    self.late_declined_bytes = 0;
    core::mem::take(&mut self.late_declined)
  }

  /// Returns and clears whether a batch flush requested an immediate cooperative yield.
  fn take_yield_requested(&mut self) -> bool {
    core::mem::take(&mut self.yield_requested)
  }

  /// Resets EMA and `batch_limit` to [`initial_batch_limit`] when transitioning between command
  /// kinds so neither a fast prior kind oversizes a heavier kind nor a slow prior kind wedges a
  /// faster kind at 1.
  fn note_kind(&mut self, kind: BatchKind) {
    if self.last_kind != Some(kind) {
      self.ema_ns_per_ref = 0;
      self.batch_limit = initial_batch_limit();
      self.last_kind = Some(kind);
    }
  }

  /// Adapts `batch_limit` from the measured `elapsed_ns` of a committed batch (ignoring forced
  /// 1-ref flushes while `batch_limit > 1`, such as the anchor commit that also commits one-time
  /// pack objects, while still letting a `batch_limit == 1` ceiling recover once flushes are fast).
  fn record_commit_timing(&mut self, flushed: usize, elapsed_ns: u64) {
    let cur = self.effective_limit();
    if flushed == 0 || (flushed == 1 && cur > 1) {
      return;
    }
    let flushed_u64 = u64::try_from(flushed).unwrap_or(u64::MAX).max(1);
    let per_ref = elapsed_ns
      .saturating_add(flushed_u64.saturating_sub(1))
      .checked_div(flushed_u64)
      .unwrap_or(1)
      .max(1);
    self.ema_ns_per_ref = updated_ema_ns_per_ref(self.ema_ns_per_ref, per_ref, elapsed_ns);
    self.batch_limit = adapted_batch_limit(cur, flushed, elapsed_ns, self.ema_ns_per_ref);
  }

  /// Rate-limited `others_waiting()` check during batch staging so waiting requests trigger an
  /// early flush + yield without polling `kevent` on every ref.
  fn probe_others_waiting(&mut self, quantum_ns: u64) -> bool {
    let now = slates_rt::futures::now_ns();
    if now < self.next_wait_ask_ns {
      return false;
    }
    let waiting = slates_rt::futures::others_waiting();
    let after = slates_rt::futures::now_ns();
    let ask_ns = quantum_ns.clamp(1, NON_ATOMIC_BATCH_TARGET_NS);
    self.next_wait_ask_ns = after.saturating_add(ask_ns.max(after.saturating_sub(now)));
    waiting
  }

  /// Whether `command` crosses a `Delete` boundary or an `Update -> Create` boundary against the
  /// currently staged batch (preserving staged `CreateDeferred` batches across declined updates,
  /// while accepted large updates flush via [`ServerJudge::flush_before_large_work`]).
  fn kind_switches(&self, command: &Command) -> bool {
    (self.last_kind == Some(BatchKind::Delete)) != command.is_delete()
      || (self.last_kind == Some(BatchKind::Update) && command.is_create())
  }

  /// Whether staged entries must flush before judging `command`: adaptive batch ceiling already
  /// reached, synchronous D/F or default-branch boundary, kind boundary (delete/update/create),
  /// or a namespace name or bound green already staged. Distinct-commit creates batch together
  /// using cooperative intra-batch `staged_peeled` visibility (Wave 12-C).
  fn needs_flush_for_command(
    &self,
    command: &Command,
    target_green: Option<DbVolumeId>,
    default_branch: Option<&str>,
  ) -> bool {
    if self.entries.is_empty() {
      return false;
    }
    if self.entries.len() >= self.effective_limit()
      || self.must_commit_sync(&command.name)
      || self.kind_switches(command)
    {
      return true;
    }
    let ns = namespace_of(&command.name);
    let is_default = default_branch.is_some() && ns == default_branch;
    is_default
      || ns.is_some_and(|name| self.names.contains(name))
      || target_green.is_some_and(|id| self.greens.contains(&id))
  }

  /// Whether staged entries must flush before appending another planned change (kind switch,
  /// adaptive batch limit, same name, same green, chain room or R9 work-byte cap, or `Admission`
  /// room).
  fn needs_flush_for_planned(
    &self,
    (ns, green, kind): (&str, Option<DbVolumeId>, BatchKind),
    (chain_bound, chain_room, work_byte_cap): (usize, usize, usize),
    (item_bytes, admission_cap): (u64, u64),
  ) -> bool {
    if self.entries.is_empty() {
      return false;
    }
    self.last_kind != Some(kind)
      || self.entries.len() >= self.effective_limit()
      || self.names.contains(ns)
      || green.is_some_and(|id| self.greens.contains(&id))
      || (chain_bound > 0
        && self.staged_chain_bytes.saturating_add(chain_bound) > chain_room.min(work_byte_cap))
      || self.active_buffer_bytes().saturating_add(item_bytes) > admission_cap
  }

  /// Stages one accepted command in the pending batch and notes its peeled commit tip in
  /// `staged_peeled` for subsequent intra-batch A-850 base visibility.
  fn stage(
    &mut self,
    item: StagedNonAtomic,
    (ns, green): (String, Option<DbVolumeId>),
    (peeled, chain_bound, df_rev): (Option<ObjectId>, usize, u64),
    (item_bytes, quantum_ns): (u64, u64),
  ) {
    if self.entries.is_empty() {
      self.df_revision = df_rev;
      let ask_ns = quantum_ns.clamp(1, NON_ATOMIC_BATCH_TARGET_NS);
      self.next_wait_ask_ns = slates_rt::futures::now_ns().saturating_add(ask_ns);
    }
    if let Some(commit) = peeled {
      let _ = self
        .staged_peeled
        .insert_if_absent(commit, StagedBase::Pending(item.batch_slot));
    }
    self.names.insert(ns);
    if let Some(id) = green {
      self.greens.insert(id);
    }
    self.staged_chain_bytes = self.staged_chain_bytes.saturating_add(chain_bound);
    self.staged_bytes = self.staged_bytes.saturating_add(item_bytes);
    self.entries.push(item);
  }

  /// Takes all staged entries and resets per-batch tracking while preserving `next_batch_slot`,
  /// `late_declined`, and adaptive rate pacing state.
  fn take_entries(&mut self) -> (Vec<StagedNonAtomic>, u64) {
    self.names.clear();
    self.greens.clear();
    self.staged_peeled.clear();
    self.staged_chain_bytes = 0;
    self.staged_bytes = 0;
    (
      core::mem::take(&mut self.entries),
      core::mem::take(&mut self.df_revision),
    )
  }
}

/// Overwrites wire-order `Outcome::Ok` slots in `received` for any staged non-atomic commands that
/// failed a late CAS/D/F check or per-green append refusal on batch flush.
fn apply_late_declined(received: &mut Received, late_declined: Vec<(Command, Declined)>) {
  for (declined_cmd, declined) in late_declined {
    if let Some((idx, _)) = received
      .request
      .commands
      .iter()
      .enumerate()
      .find(|(idx, cmd)| {
        **cmd == declined_cmd
          && matches!(received.outcomes.get(*idx), Some(receive::Outcome::Ok(_)))
      })
      && let Some(slot) = received.outcomes.get_mut(idx)
    {
      *slot = receive::Outcome::Ng(declined);
    }
  }
}

impl DecidingPush {
  /// Runs one `Deciding::step` over `self` using a real [`ServerJudge`], keeping
  /// `self.non_atomic_batch`'s `Admission` hold reconciled across the step.
  fn step_with(
    &mut self,
    state: &mut ShardState,
    (principal, hidden, waits): (&Principal, &PolicyHidden, &slates_git::away::Waits),
    admission: &mut Admission,
  ) -> Result<bool, receive::Refusal> {
    let Self {
      record,
      sealed,
      name,
      verdicts,
      deciding,
      admitting,
      restaging,
      preparing,
      peel_away,
      policy_away,
      making_room,
      door,
      ahead,
      non_atomic_batch,
      policy_checked,
      create_prepared,
      ..
    } = self;
    non_atomic_batch.flushed_in_step = false;
    let batch_admission_cap = admission
      .left()
      .saturating_add(non_atomic_batch.active_buffer_bytes());
    let mut judge = ServerJudge {
      state,
      push: sealed,
      record,
      principal,
      hidden,
      name: *name,
      hooks: verdicts,
      admitting,
      restaging,
      preparing,
      peel_away,
      policy_away,
      making_room,
      door,
      ahead,
      non_atomic_batch,
      batch_admission_cap,
      policy_checked,
      create_prepared,
      last_df_clean: core::cell::RefCell::new(None),
      waits,
    };
    let stepped = deciding.step(None, &mut judge, admission);
    self.non_atomic_batch.sync_admission(admission);
    stepped
  }

  /// Flushes any staged non-atomic ref batch against `state` in one `push_sealed` transaction and
  /// reconciles its `Admission` hold.
  fn flush_non_atomic(
    &mut self,
    state: &mut ShardState,
    (principal, hidden, waits): (&Principal, &PolicyHidden, &slates_git::away::Waits),
    admission: &mut Admission,
  ) {
    let Self {
      record,
      sealed,
      name,
      verdicts,
      admitting,
      restaging,
      preparing,
      peel_away,
      policy_away,
      making_room,
      door,
      ahead,
      non_atomic_batch,
      policy_checked,
      create_prepared,
      ..
    } = self;
    non_atomic_batch.flushed_in_step = false;
    let batch_admission_cap = admission
      .left()
      .saturating_add(non_atomic_batch.active_buffer_bytes());
    let mut judge = ServerJudge {
      state,
      push: sealed,
      record,
      principal,
      hidden,
      name: *name,
      hooks: verdicts,
      admitting,
      restaging,
      preparing,
      peel_away,
      policy_away,
      making_room,
      door,
      ahead,
      non_atomic_batch,
      batch_admission_cap,
      policy_checked,
      create_prepared,
      last_df_clean: core::cell::RefCell::new(None),
      waits,
    };
    judge.flush_non_atomic();
    self.non_atomic_batch.sync_admission(admission);
  }
}

/// receive-pack's judge on the owner shard (module docs, "Answering", items 3 to 5).
struct ServerJudge<'j> {
  /// The shard's state: its greens, its records and the repository's store.
  state: &'j mut ShardState,
  /// The push's objects, sealed in quarantine.
  push: &'j mut SealedPush,
  /// The repository's record as the answer read it.
  record: &'j RepositoryRecord,
  /// Who pushes.
  principal: &'j Principal,
  /// The hidden-ref policy the push started under, used to redact read-denied refs in D/F errors.
  hidden: &'j PolicyHidden,
  /// The push's name.
  name: [u8; 32],
  /// What the push's hooks before the verdicts decided of its commands.
  hooks: &'j mut HookVerdicts,
  /// The admission of the command under way's move, a turn at a time (A-722 part 4c).
  admitting: &'j mut Option<slates_git::store::Admitting>,
  /// The push's stage made again a turn at a time where a landing overtook it (A-722 part 4e).
  restaging: &'j mut Option<slates_git::store::Staging>,
  /// The command under way's work, built a unit at a time before its verdict (A-752).
  preparing: &'j mut Option<slates_git::receive::works::Preparing>,
  /// Where the let-go window the command under way's peel last stopped for lies (A-864's push readers, r18).
  peel_away: &'j mut Option<u64>,
  /// The let-go the command under way's policy check last stopped at ([`ServerJudge::policy_ready`]).
  policy_away: &'j mut Option<u64>,
  /// The member greens still to checkpoint before the command under way's append ([`DecidingPush::making_room`]).
  making_room: &'j mut Option<Vec<DbVolumeId>>,
  /// The green owing its push that the command under way waits at the door for (P2).
  door: &'j mut Option<DbVolumeId>,
  /// The push's updates judged ahead of their landings ([`JudgedAhead`]).
  ahead: &'j mut JudgedAhead,
  /// Staged accepted commands of a non-atomic push committed together in one `push_sealed` call.
  non_atomic_batch: &'j mut NonAtomicBatch,
  /// Maximum combined `staged_bytes + late_declined_bytes` admitted for `non_atomic_batch` during
  /// this step (`admission.left() + active_buffer_bytes()`).
  batch_admission_cap: u64,
  /// The repository's policy compiled for the push's refs, and the verdict of the command under way
  /// ([`PolicyChecked`]).
  policy_checked: &'j mut Option<PolicyChecked>,
  /// Cached single-step create verdict from `build_turn` consumed by `verdict`.
  create_prepared: &'j mut Option<PreparedCreateEntry>,
  /// `(ref_name, namespace_revision)` from the latest clean `ref_conflict(..., &[])` in this step.
  last_df_clean: core::cell::RefCell<Option<(Vec<u8>, u64)>>,
  /// The push's own slot for the let-go window its readers meet ([`ReceivePack::take_waited`]).
  waits: &'j slates_git::away::Waits,
}

/// The policy's verdict on `command` (module docs, "Answering", item 3): A-644's store answers how the change moves its
/// ref and so the right it needs, and A-622's check point judges that right and, where a rule imposes one, the
/// requirements on what the change brings (A-644 part 2's `StoreBrings`: a linear history, signed commits); a refusal
/// in git's words (`git_protect::declined`). Read on `state` against the sealed `push`, for the repository `repository`
/// and the pusher `principal`, by the policy the register holds now, so one its owner set since the push began judges
/// every ref not yet judged (compiled once a version, `kept`).
fn policy_check(
  state: &ShardState,
  (repository, principal): (RepositoryId, &Principal),
  (push, kept): (&SealedPush, &mut Option<PolicyChecked>),
  command: &Command,
) -> Result<(), Declined> {
  let name = command.name.as_slice();
  let no_store = || refused_declined(name, words(&GitRefused::NoStore));
  let repositories = state.db.partition().repositories();
  let record = repositories.repository(repository).ok_or_else(no_store)?;
  let store = state.vcs_stores.git_ref(repository).ok_or_else(no_store)?;
  let (content, git) = store;
  let green = born(state, (record.id, name), store).unwrap_or_else(|| unheld_key(record.id));
  let to = (!command.is_delete()).then_some(command.new);
  let change = git
    .repository
    .change(content, push.quarantine(), green, to)
    .map_err(|refused| refused_declined(name, words(&refused)))?;
  let right = right_of(change);
  let brings = to.map(|to| StoreBrings {
    repository: &git.repository,
    store: content,
    push: push.quarantine(),
    green,
    to,
  });
  let asked = [Asked {
    name: Name::Ref(name),
    right,
    brings: brings.as_ref().map(|brings| brings as &dyn Brings),
  }];
  PolicyChecked::current(kept, record)
    .and_then(|policy| {
      let PolicyChecked {
        compiled, signers, ..
      } = policy;
      admit_compiled(compiled, record, principal, &asked, signers)
    })
    .map_err(|refusal| declined(&refusal, name, right))
}

/// Whether `receive-pack` accepts `name` as a ref name (matching `slates_git::receive::request::refname_ok`:
/// begins `refs/`, passes `slates_git::refname::is_valid`, and names two components after `refs/`
/// unless `delete` is true).
fn receive_refname_ok(name: &[u8], delete: bool) -> bool {
  let Some(rest) = name.strip_prefix(REFS.as_bytes()) else {
    return false;
  };
  refname::is_valid(name) && (delete || rest.contains(&b'/'))
}

impl Judge for ServerJudge<'_> {
  type Accepted = AcceptedEntry;

  /// A push without `atomic` decides its commands oldest commit first (A-850): each create's search back for its base
  /// then meets the move below it, so git/git's tags pushed whole into an empty repository bring about its history and
  /// its tags, not tags times history. A delete ranks first; its outcome, as every command's, is reported in the order
  /// sent.
  fn rank(&mut self, command: &Command, _pushed: &Pushed<'_>) -> u64 {
    if command.is_delete() {
      return 0;
    }
    self.push.rank(self.state, command.new)
  }

  /// A turn of the admission of `command`'s move (A-722 part 4c), for the shard's step quantum and a unit at least: the
  /// walk of what it brings, which its append then takes whole ([`SealedPush::admit`]). A delete needs none.
  fn ready(&mut self, command: &Command, pushed: &Pushed<'_>) -> bool {
    self.forget_policy_verdict();
    *self.create_prepared = None;
    if !receive_refname_ok(&command.name, command.is_delete()) {
      self.discard_active_slot();
      return true;
    }
    let ns = self.state.config.step_quantum_ns();
    let target_green = if self.non_atomic_batch.greens.is_empty() {
      None
    } else {
      bound(self.state, self.record.id, &command.name)
    };
    if self.non_atomic_batch.needs_flush_for_command(
      command,
      target_green,
      self.record.default_branch.as_deref(),
    ) {
      if self
        .push
        .restage_turn(self.state, (self.restaging, ns), self.waits)
      {
        self.flush_non_atomic();
      }
      return false;
    }
    // A stage another push's landing overtook is made again first, a turn at a time, so the append's commit adopts it
    // rather than staging the push again whole in its step (A-722 part 4e).
    if !self
      .push
      .restage_turn(self.state, (self.restaging, ns), self.waits)
    {
      return false;
    }
    if command.is_delete() {
      self.ready_delete(command, pushed)
    } else {
      self.ready_non_delete(command, pushed, ns)
    }
  }

  fn ready_to_append(&mut self) -> bool {
    // A stage a landing overtook since the last command's turn is made again in turns before the atomic append, so the
    // append's commit adopts it rather than staging the push again whole in its step (P2 piece 4).
    let ns = self.state.config.step_quantum_ns();
    self
      .push
      .restage_turn(self.state, (self.restaging, ns), self.waits)
  }

  fn judge(&mut self, command: &Command, pushed: &Pushed<'_>) -> Result<AcceptedEntry, Declined> {
    if let Some(declined) = self.hooks.declined(&command.name) {
      self.forget_policy_verdict();
      *self.create_prepared = None;
      *self.preparing = None;
      self.discard_active_slot();
      return Err(declined);
    }
    if let Err(declined) = self.admitted(command) {
      *self.create_prepared = None;
      *self.preparing = None;
      self.discard_active_slot();
      return Err(declined);
    }
    match self.verdict(command, pushed) {
      Ok(entry) => {
        let slot = self.take_slot_for_command(command);
        Ok(AcceptedEntry { entry, slot })
      }
      Err(declined) => {
        self.discard_active_slot();
        Err(declined)
      }
    }
  }

  fn append(
    &mut self,
    command: &Command,
    accepted: AcceptedEntry,
  ) -> Result<Vec<Reported>, Declined> {
    let AcceptedEntry {
      entry,
      slot: batch_slot,
    } = accepted;
    let (expected_head, planned) = self.plan_for_append(command, entry, batch_slot)?;
    let (ns_opt, green, chain_bound) = planned_meta(&planned);
    let ns = ns_opt
      .or_else(|| namespace_of(&command.name).map(str::to_owned))
      .unwrap_or_default();
    let kind = batch_kind_of(&planned);
    let item_bytes = staged_item_bytes(command, &planned, &ns, green.is_some());
    if self.must_commit_non_atomic_sync(command, &planned, chain_bound, item_bytes) {
      self.flush_non_atomic();
      if let Err(unappended) = self.appended_with_slots(vec![planned], vec![Some(batch_slot)]) {
        let _ = self.push.clear_uncommitted_prepared();
        self.push.discard_prepared_slot(batch_slot);
        return Err(works::append_declined(&command.name, &unappended));
      }
      return Ok(Vec::new());
    }
    self.stage_non_atomic_and_pace(
      StagedNonAtomic {
        command: command.clone(),
        batch_slot,
        expected_head,
        planned,
      },
      (ns, green, kind),
      (chain_bound, item_bytes),
    );
    Ok(Vec::new())
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, AcceptedEntry)>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    let names: Vec<&[u8]> = accepted
      .iter()
      .map(|&(command, _)| command.name.as_slice())
      .collect();
    let slots: Vec<Option<u64>> = accepted.iter().map(|(_, acc)| Some(acc.slot)).collect();
    let declined = |unappended: Unappended| works::atomic_declined(&names, &unappended);
    if self.state.vcs_stores.git_ref(self.record.id).is_none() {
      self.discard_prepared_slots(&slots);
      return Err(declined(refused_at(0, &words(&GitRefused::NoStore))));
    }
    let count = accepted.len();
    let mut planned = Vec::with_capacity(count);
    for (at, (command, acc)) in accepted.into_iter().enumerate() {
      match self.planned(command, acc.entry, at) {
        Ok(plan) => planned.push(plan),
        Err(unappended) => {
          self.discard_prepared_slots(&slots);
          return Err(declined(unappended));
        }
      }
    }
    if let Err(unappended) = self.appended_with_slots(planned, slots) {
      let failed_slots = self.push.clear_uncommitted_prepared();
      self.discard_prepared_slots(&failed_slots);
      return Err(declined(unappended));
    }
    Ok((0..count).map(|_| Vec::new()).collect())
  }

  fn ref_conflict(&self, name: &[u8], deleted: &[&[u8]]) -> Option<receive::RefConflict> {
    let rev = self.namespace_revision();
    let (content, git) = self.state.vcs_stores.git_ref(self.record.id)?;
    let repositories = self.state.db.partition().repositories();
    let conflict = ref_conflict_in(
      repositories,
      (content, &git.repository),
      self.record.id,
      self.hidden,
      name,
      deleted,
    );
    if deleted.is_empty() && conflict.is_none() && rev != 0 {
      *self.last_df_clean.borrow_mut() = Some((name.to_vec(), rev));
    }
    conflict
  }

  fn namespace_revision(&self) -> u64 {
    let Some((_, git)) = self.state.vcs_stores.git_ref(self.record.id) else {
      return 0;
    };
    let Some(names) = self
      .state
      .db
      .partition()
      .repositories()
      .log_position(self.record.id, slates_db::catalog::StateLog::Names)
    else {
      return 0;
    };
    let revision = names.wrapping_add(git.store_rev);
    if revision == 0 { 1 } else { revision }
  }

  fn df_recheck_budget(&self) -> usize {
    self.state.config.requests_in_flight_per_shard.max(1)
  }
}

impl ServerJudge<'_> {
  /// Drops the policy verdict kept for a command no longer under way, the compiled policy kept for the next.
  fn forget_policy_verdict(&mut self) {
    if let Some(kept) = self.policy_checked.as_mut() {
      kept.verdict = None;
    }
  }

  /// Returns the monotonic `batch_slot` for `command`, immediately discarding any superseded
  /// active slot from `SealedPush::prepared_by_slot` so early-declined commands never orphan a
  /// prepared entry.
  fn slot_for_command(&mut self, command: &Command) -> u64 {
    let (slot, replaced) = self.non_atomic_batch.slot_for(command);
    if let Some(old_slot) = replaced {
      self.push.discard_prepared_slot(old_slot);
    }
    slot
  }

  /// Consumes the monotonic `batch_slot` for `command`, immediately discarding any superseded
  /// active slot from `SealedPush::prepared_by_slot`.
  fn take_slot_for_command(&mut self, command: &Command) -> u64 {
    let (slot, replaced) = self.non_atomic_batch.take_slot_for(command);
    if let Some(old_slot) = replaced {
      self.push.discard_prepared_slot(old_slot);
    }
    slot
  }

  /// Discards any pre-admitted move stored under the current active slot when `judge` declines
  /// the command.
  fn discard_active_slot(&mut self) {
    if let Some(slot) = self.non_atomic_batch.take_active_slot() {
      self.push.discard_prepared_slot(slot);
    }
  }

  /// Discards pre-admitted moves for every `Some(slot)` in `slots` (used when `append_atomic`
  /// aborts before commit).
  fn discard_prepared_slots(&mut self, slots: &[Option<u64>]) {
    for &slot in slots {
      if let Some(s) = slot {
        self.push.discard_prepared_slot(s);
      }
    }
  }

  /// Validates live D/F, plans `entry`, and checks create preconditions for `ServerJudge::append`,
  /// discarding `batch_slot` from `SealedPush::prepared_by_slot` on any refusal.
  fn plan_for_append(
    &mut self,
    command: &Command,
    entry: Entry,
    batch_slot: u64,
  ) -> Result<(Option<(DbVolumeId, u64)>, Planned), Declined> {
    let declined = |unappended: Unappended| works::append_declined(&command.name, &unappended);
    if let Err(refused) = self.check_append_df(command, receive::REFNAME_CONFLICT) {
      self.push.discard_prepared_slot(batch_slot);
      return Err(refused);
    }
    let expected_head = self.entry_expected_head(&entry);
    let planned = match self.planned(command, entry, 0) {
      Ok(plan) => plan,
      Err(unappended) => {
        self.push.discard_prepared_slot(batch_slot);
        return Err(declined(unappended));
      }
    };
    if let Err(unappended) = self.validate_staged_create(&planned) {
      self.push.discard_prepared_slot(batch_slot);
      return Err(declined(unappended));
    }
    Ok((expected_head, planned))
  }

  /// Validates `repository::push::plan_create` preconditions before staging a non-atomic create
  /// in [`NonAtomicBatch`] so invalid creates (`member_name` exceeding `verbs::longest_name()`,
  /// unrecovered or fenced bases, already-bound names) fail immediately in [`ServerJudge::append`]
  /// before `Deciding::non_atomic.applied_refs` records them.
  fn validate_staged_create(&self, planned: &Planned) -> Result<(), Unappended> {
    let (name, from, version) = match &planned.0 {
      BranchChange::Create {
        name,
        from,
        version,
        ..
      }
      | BranchChange::CreateDeferred {
        name,
        from,
        version,
        ..
      } => (name.as_str(), *from, *version),
      _ => return Ok(()),
    };
    let map_refusal = |refusal: Refusal| {
      change_unappended(&ChangeRefused {
        index: 0,
        why: ChangeRefusal::Refused(refusal),
      })
    };
    self.state.recovered(from).map_err(map_refusal)?;
    let hex_len = DbVolumeId::default()
      .bytes
      .len()
      .saturating_mul(HEX_DIGITS_PER_BYTE);
    let member_len = self
      .record
      .name
      .len()
      .saturating_add(name.len())
      .saturating_add(MEMBER_NAME_SEPARATORS)
      .saturating_add(hex_len);
    if name.is_empty() || name.contains('\0') || member_len > crate::verbs::longest_name() {
      return Err(map_refusal(Refusal::InvalidName));
    }
    let repositories = self.state.db.partition().repositories();
    if repositories.branch(self.record.id, name).is_some()
      || !repositories
        .member(from)
        .is_some_and(|member| member.repository == self.record.id)
    {
      return Err(Unappended::Moved { at: 0 });
    }
    crate::repository::branch_version(self.state, from, Some(version)).map_err(map_refusal)?;
    Ok(())
  }

  /// Whether `planned` births or binds `self.record.default_branch`, which subsequent creates in
  /// the same push read through `ShardGreens::default_green` / `default_head` / `holding`.
  fn binds_default_branch(&self, planned: &Planned) -> bool {
    match &planned.0 {
      BranchChange::UpdateDeferred { .. } => true,
      BranchChange::CreateDeferred { name, .. } | BranchChange::Create { name, .. } => {
        self.record.default_branch.as_deref() == Some(name.as_str())
      }
      BranchChange::Update { .. } | BranchChange::Delete { .. } => false,
    }
  }

  /// Whether a non-atomic command must bypass batch staging and commit synchronously right away
  /// (default branch birth or re-creation, intra-push D/F participant, large `Increment`, or
  /// single item exceeding total `Admission` room).
  fn must_commit_non_atomic_sync(
    &self,
    command: &Command,
    planned: &Planned,
    chain_bound: usize,
    item_bytes: u64,
  ) -> bool {
    let room_after_flush = self
      .batch_admission_cap
      .saturating_sub(self.non_atomic_batch.late_declined_bytes);
    self.binds_default_branch(planned)
      || self.non_atomic_batch.must_commit_sync(&command.name)
      || self.is_large_work_change(planned, chain_bound)
      || item_bytes > room_after_flush
  }

  /// Stages one non-atomic command with `Admission`, kind-transition, adaptive quantum ceiling,
  /// cumulative R9 work-byte cap, and `others_waiting()` pacing so each `push_sealed` transaction
  /// stays within R9.
  fn stage_non_atomic_and_pace(
    &mut self,
    staged: StagedNonAtomic,
    (ns, green, kind): (String, Option<DbVolumeId>, BatchKind),
    (chain_bound, item_bytes): (usize, u64),
  ) {
    let chain_room = self.state.db.partition().green_chain_room();
    let work_byte_cap = self.non_atomic_work_byte_cap();
    if self.non_atomic_batch.needs_flush_for_planned(
      (&ns, green, kind),
      (chain_bound, chain_room, work_byte_cap),
      (item_bytes, self.batch_admission_cap),
    ) {
      self.flush_non_atomic();
    }
    self.non_atomic_batch.note_kind(kind);
    let df_rev = self.namespace_revision();
    let peeled = (!matches!(kind, BatchKind::Delete))
      .then(|| self.push.prepared_peeled_for_slot(staged.batch_slot))
      .flatten();
    let quantum = self.state.config.step_quantum_ns();
    self.non_atomic_batch.stage(
      staged,
      (ns, green),
      (peeled, chain_bound, df_rev),
      (item_bytes, quantum),
    );
    if !self.non_atomic_batch.flushed_in_step
      && self.non_atomic_batch.entries.len() >= self.non_atomic_batch.effective_limit()
    {
      self.flush_non_atomic();
    }
    let waiting = if self.non_atomic_batch.flushed_in_step {
      slates_rt::futures::others_waiting()
    } else {
      self.non_atomic_batch.probe_others_waiting(quantum)
    };
    if waiting {
      // Hand the shard back immediately without running another synchronous `push_sealed` ahead of
      // the waiting request; staged refs remain safely buffered for the next turn.
      self.non_atomic_batch.yield_requested = true;
    }
  }

  /// Prepares a delete command: waits at P2's door if the ref's green owes its push, otherwise
  /// prepares its version read against any let-go window.
  fn ready_delete(&mut self, command: &Command, pushed: &Pushed<'_>) -> bool {
    match bound(self.state, self.record.id, &command.name)
      .filter(|green| self.state.greens.is_owing(green))
    {
      Some(green) => self.door(green),
      None => self.build_turn(command, pushed, slates_rt::futures::now_ns()),
    }
  }

  /// Prepares a non-delete command in cooperative turns, running [`Self::policy_ready`] before
  /// [`Self::ahead_turn`] so policy-denied updates clear `self.preparing` and skip wasted
  /// judge-ahead work while allowed creates still consume the cached policy verdict in one step.
  fn ready_non_delete(&mut self, command: &Command, pushed: &Pushed<'_>, ns: u64) -> bool {
    let repository = self.record.id;
    let green = {
      let state = &*self.state;
      let Some(store) = state.vcs_stores.git_ref(repository) else {
        return true;
      };
      born(state, (repository, &command.name), store).unwrap_or_else(|| unheld_key(repository))
    };
    let slot = self.slot_for_command(command);
    let began = slates_rt::futures::now_ns();
    if !(self.push.admission_turn_staged(
      self.state,
      (green, command.new, Some(slot)),
      (self.admitting, ns),
      Some(&self.non_atomic_batch.staged_peeled),
      self.waits,
    ) && self.build_turn(command, pushed, began)
      && self.room_turn()
      && self.policy_ready(command))
    {
      return false;
    }
    if self
      .policy_checked
      .as_ref()
      .and_then(|kept| kept.verdict.as_ref())
      .is_some_and(|verdict| verdict.matches(command) && verdict.outcome.is_err())
    {
      *self.preparing = None;
      return true;
    }
    if self.flush_before_large_work(command, ns) {
      return false;
    }
    self.ahead_turn(command)
  }

  /// Flushes any staged non-atomic batch before a confirmed large materialized work update
  /// (`entry_bound > non_atomic_work_byte_cap()`) reaches `must_commit_non_atomic_sync`, yielding
  /// cleanly so at most one `push_sealed` commits per shard step without breaking staged
  /// `CreateDeferred` batches on declined updates.
  fn flush_before_large_work(&mut self, command: &Command, ns: u64) -> bool {
    if self.non_atomic_batch.is_empty() || self.hooks.is_declined(&command.name) {
      return false;
    }
    let large = self
      .preparing
      .as_ref()
      .and_then(slates_git::receive::works::Preparing::entry_bound)
      .is_some_and(|bound| bound > self.non_atomic_work_byte_cap());
    if !large {
      return false;
    }
    if self
      .push
      .restage_turn(self.state, (self.restaging, ns), self.waits)
    {
      self.flush_non_atomic();
    }
    true
  }

  /// Resolves `(green, expected_head)` for an [`Entry::Work`] or [`Entry::Retire`] so a staged
  /// non-atomic batch can verify CAS preconditions before committing.
  fn entry_expected_head(&self, entry: &Entry) -> Option<(DbVolumeId, u64)> {
    match entry {
      Entry::Work {
        green, position, ..
      }
      | Entry::Retire { green, position } => {
        keyed(self.state, self.record.id, *green).map(|id| (id, *position))
      }
      Entry::Create { .. } => None,
    }
  }

  /// Maximum materialized work bytes one non-atomic `push_sealed` transaction may carry within
  /// [`NON_ATOMIC_BATCH_TARGET_NS`]: the smaller of the shard's half-target BLAKE3/archive slice
  /// (`hold_increment` encode + BLAKE3 archive) and half-target copy slice, at least `1`.
  fn non_atomic_work_byte_cap(&self) -> usize {
    let cap = self
      .state
      .config
      .archive_slice_bytes_within(NON_ATOMIC_BATCH_TARGET_NS)
      .min(
        self
          .state
          .config
          .copy_slice_bytes_within(NON_ATOMIC_BATCH_TARGET_NS),
      )
      .max(1);
    usize::try_from(cap).unwrap_or(usize::MAX)
  }

  /// Whether `planned` carries a materialized `Increment` exceeding
  /// [`Self::non_atomic_work_byte_cap`] (`archive_slice_bytes_within` capped by
  /// `copy_slice_bytes_within` over [`NON_ATOMIC_BATCH_TARGET_NS`]), so committing it solo keeps
  /// each `push_sealed` step bounded against `hold_increment`'s archive/copy rate under R9.
  fn is_large_work_change(&self, planned: &Planned, chain_bound: usize) -> bool {
    if !matches!(
      planned.0,
      BranchChange::Update { .. } | BranchChange::Create { work: Some(_), .. }
    ) {
      return false;
    }
    chain_bound > self.non_atomic_work_byte_cap()
  }

  /// Flushes every staged command of a non-atomic push in one `push_sealed` transaction, evicting
  /// any raced or D/F-conflicting entry before commit and falling back to per-ref commit if the
  /// batched transaction is refused so valid sibling refs still land.
  fn flush_non_atomic(&mut self) {
    self.discard_active_slot();
    if self.non_atomic_batch.is_empty() {
      return;
    }
    self.non_atomic_batch.flushed_in_step = true;
    let (entries, df_rev) = self.non_atomic_batch.take_entries();
    let total = entries.len();
    let current_rev = self.namespace_revision();
    let df_moved = current_rev == 0 || current_rev != df_rev;
    let surviving = self.partition_staged_batch(entries, df_moved);
    if surviving.len() < total && total > 1 {
      self.state.count(NON_ATOMIC_BATCH_FALLBACKS, 1);
    }
    if surviving.is_empty() {
      return;
    }
    self.commit_staged_non_atomic(surviving);
  }

  /// Filters staged non-atomic entries against live CAS heads and (when the namespace revision
  /// moved) live D/F and name collisions, discarding evicted slots from `prepared_by_slot` and
  /// recording evicted commands in `late_declined`.
  fn partition_staged_batch(
    &mut self,
    entries: Vec<StagedNonAtomic>,
    df_moved: bool,
  ) -> Vec<StagedNonAtomic> {
    let mut surviving = Vec::with_capacity(entries.len());
    for item in entries {
      match self.check_staged_precondition(&item, df_moved) {
        Ok(()) => surviving.push(item),
        Err(declined) => {
          self.push.discard_prepared_slot(item.batch_slot);
          self
            .non_atomic_batch
            .push_late_declined(item.command, declined);
        }
      }
    }
    surviving
  }

  /// Verifies that `command.name` is still bound to `green`, that `green`'s log head still equals
  /// `expected`, and (when `df_moved` on a non-unborn update or delete) that `green`'s live Git
  /// head still equals `command.old`.
  fn check_staged_binding_and_head(
    &self,
    command: &Command,
    (green, expected): (DbVolumeId, u64),
    df_moved: bool,
  ) -> Result<(), Declined> {
    let live_binding = bound(self.state, self.record.id, &command.name) == Some(green);
    let live_version = self.state.db.partition().green_head(green) == expected;
    if !live_binding || !live_version {
      return Err(works::append_declined(
        &command.name,
        &Unappended::Moved { at: 0 },
      ));
    }
    if df_moved
      && !command.is_create()
      && self
        .state
        .vcs_stores
        .git_ref(self.record.id)
        .is_some_and(|store| git_head(store, green_key(green)) != Some(command.old))
    {
      return Err(works::append_declined(
        &command.name,
        &Unappended::Moved { at: 0 },
      ));
    }
    Ok(())
  }

  /// Verifies live branch binding, CAS head, and (when `df_moved`) live Git head, D/F, and
  /// create-name preconditions for one staged non-atomic entry.
  fn check_staged_precondition(
    &self,
    item: &StagedNonAtomic,
    df_moved: bool,
  ) -> Result<(), Declined> {
    if let Some(expected) = item.expected_head {
      self.check_staged_binding_and_head(&item.command, expected, df_moved)?;
    }
    if !df_moved || item.command.is_delete() {
      return Ok(());
    }
    self.check_append_df(&item.command, receive::REFNAME_CONFLICT)?;
    let is_create = matches!(
      item.planned.0,
      BranchChange::Create { .. } | BranchChange::CreateDeferred { .. }
    );
    if is_create && bound(self.state, self.record.id, &item.command.name).is_some() {
      return Err(works::append_declined(
        &item.command.name,
        &Unappended::Moved { at: 0 },
      ));
    }
    Ok(())
  }

  /// Commits `surviving` staged non-atomic entries in one `push_sealed` transaction by move (zero
  /// `Planned` cloning on the happy path), adapting per-ref quantum pacing from elapsed time and
  /// falling back to per-ref commit using the restored pre-built [`Planned`] payloads on batch
  /// refusal (keeping B6 `ONE_CALL_BUILDS == 0`).
  fn commit_staged_non_atomic(&mut self, mut surviving: Vec<StagedNonAtomic>) {
    if surviving.len() == 1 {
      if let Some(item) = surviving.pop() {
        let began = self.state.clock.monotonic_ns();
        let res = self.appended_with_slots(vec![item.planned], vec![Some(item.batch_slot)]);
        let elapsed = self.state.clock.monotonic_ns().saturating_sub(began);
        match res {
          Ok(()) => self.non_atomic_batch.record_commit_timing(1, elapsed),
          Err(unappended) => {
            let _ = self.push.clear_uncommitted_prepared();
            self.push.discard_prepared_slot(item.batch_slot);
            let declined = works::append_declined(&item.command.name, &unappended);
            self
              .non_atomic_batch
              .push_late_declined(item.command, declined);
          }
        }
      }
      return;
    }
    let batch_len = surviving.len();
    let count = u64::try_from(batch_len).unwrap_or(u64::MAX);
    let mut commands = Vec::with_capacity(batch_len);
    let mut slots = Vec::with_capacity(batch_len);
    let mut changes = Vec::with_capacity(batch_len);
    let mut moves = Vec::with_capacity(batch_len);
    for item in surviving {
      commands.push(item.command);
      slots.push(Some(item.batch_slot));
      changes.push(item.planned.0);
      moves.push(item.planned.1);
    }
    let began = self.state.clock.monotonic_ns();
    let res = self.appended_in_place_with_slots(&mut changes, &moves, slots);
    let elapsed = self.state.clock.monotonic_ns().saturating_sub(began);
    match res {
      Ok(()) => {
        self
          .non_atomic_batch
          .record_commit_timing(batch_len, elapsed);
        self.state.count(NON_ATOMIC_BATCH_COMMITS, 1);
        self.state.count(NON_ATOMIC_BATCH_REFS, count);
      }
      Err(_) => {
        let failed_slots = self.push.restore_uncommitted_prepared();
        self.state.count(NON_ATOMIC_BATCH_FALLBACKS, 1);
        let remaining: Vec<(Command, Option<u64>, Planned)> = commands
          .into_iter()
          .enumerate()
          .zip(changes.into_iter().zip(moves))
          .map(|((idx, cmd), planned)| (cmd, failed_slots.get(idx).copied().flatten(), planned))
          .collect();
        self.commit_non_atomic_fallback(remaining);
      }
    }
  }

  /// Commits each surviving non-atomic entry independently after a batched transaction refusal.
  /// Every flushed batch is homogeneous by [`BatchKind`] (`needs_flush_for_planned`), so
  /// `CreateDeferred` and `UpdateDeferred` never share a fallback slice.
  fn commit_non_atomic_fallback(&mut self, surviving: Vec<(Command, Option<u64>, Planned)>) {
    for (command, batch_slot, planned) in surviving {
      self.commit_non_atomic_one(command, batch_slot, planned);
    }
  }

  /// Re-checks live D/F and commits a single staged non-atomic entry using its restored
  /// pre-built [`Planned`] payload, recording any refusal in `late_declined` without disturbing
  /// sibling commands.
  fn commit_non_atomic_one(&mut self, command: Command, batch_slot: Option<u64>, planned: Planned) {
    if let Err(declined) = self.check_append_df(&command, receive::REFNAME_CONFLICT) {
      if let Some(slot) = batch_slot {
        self.push.discard_prepared_slot(slot);
      }
      self.non_atomic_batch.push_late_declined(command, declined);
      return;
    }
    if let Err(unappended) = self.appended_with_slots(vec![planned], vec![batch_slot]) {
      let _ = self.push.clear_uncommitted_prepared();
      if let Some(slot) = batch_slot {
        self.push.discard_prepared_slot(slot);
      }
      let declined = works::append_declined(&command.name, &unappended);
      self.non_atomic_batch.push_late_declined(command, declined);
    }
  }

  /// Re-checks live repository refs for a files-backend D/F conflict against `command` right
  /// before calling `push_sealed` in the same synchronous owner-shard step (reusing the clean
  /// result of [`Judge::ref_conflict`] when the namespace revision did not move in the same step;
  /// fails closed if the Git store is unavailable/rebuilding).
  fn check_append_df(&self, command: &Command, reason: &[u8]) -> Result<(), Declined> {
    if command.is_delete() {
      return Ok(());
    }
    let current_rev = self.namespace_revision();
    let clean = self.last_df_clean.borrow_mut().take();
    if current_rev != 0
      && clean
        .as_ref()
        .is_some_and(|(name, rev)| *rev == current_rev && name == &command.name)
    {
      return Ok(());
    }
    let Some((content, git)) = self.state.vcs_stores.git_ref(self.record.id) else {
      return Err(refused_declined(&command.name, words(&GitRefused::NoStore)));
    };
    let repositories = self.state.db.partition().repositories();
    append_df_guard(
      repositories,
      (content, &git.repository),
      self.record.id,
      self.hidden,
      command,
      reason,
    )
  }

  /// A turn of making the chains room for the command under way's entry before its append (A-238, moved off the
  /// append's step: git/git's whole-history push had an append meet `green_chains` at its cap and checkpoint the
  /// repository's every member green in its one step, about a thousand folds, 1,142 ms, and the watchdog killed the
  /// daemon): where the chains have less room than its built work's entry can take (`entry_bound`, as a Subversion
  /// commit sizes its own, `svn_commit`), one member green checkpointed, counted [`ROOM_CHECKPOINTED`], and another turn
  /// due; ready once there is room, or once every member is checkpointed (the append's guard then judges the entry,
  /// `repository::push`'s A-238, which finds nothing left to fold).
  fn room_turn(&mut self) -> bool {
    let Some(bound) = self
      .preparing
      .as_ref()
      .and_then(slates_git::receive::works::Preparing::entry_bound)
    else {
      *self.making_room = None;
      return true;
    };
    if self.state.db.partition().green_chain_room() >= bound {
      *self.making_room = None;
      return true;
    }
    let repository = self.record.id;
    let members = self.making_room.get_or_insert_with(|| {
      self
        .state
        .db
        .partition()
        .repositories()
        .members_of(repository)
        .map(|member| member.green)
        .collect()
    });
    let Some(green) = members.pop() else {
      *self.making_room = None;
      return true;
    };
    self.state.count(ROOM_CHECKPOINTED, 1);
    crate::merge_service::checkpoint_green_when(
      self.state,
      green,
      crate::merge_service::Doubling::Now,
    );
    false
  }

  /// A turn judging `command`'s update ahead of its landing ([`JudgedAhead`]), once its work is built and every other
  /// turn before its verdict is ready: whether the command is ready for its verdict. The turn that judges it hands the
  /// step back, so the verdict and the landing take the next step whole; a command with no built work, or whose update
  /// was judged already, is ready at once.
  fn ahead_turn(&mut self, command: &Command) -> bool {
    let Some(green) = bound(self.state, self.record.id, &command.name) else {
      return true;
    };
    let Some(work) = self
      .preparing
      .as_mut()
      .and_then(|prepared| prepared.built_mut(command))
    else {
      return true;
    };
    let tried = Some((green, work.id));
    if self.ahead.tried == tried || self.ahead.updates.judged_ahead(green, &work.id) {
      return true;
    }
    self.ahead.tried = tried;
    let repository = self.record.id;
    !self
      .ahead
      .updates
      .judge_update_ahead(self.state, repository, (green, work))
  }

  /// The policy's verdict on `command` (module docs, "Answering", item 3): consumes the cached
  /// single-step check from [`ServerJudge::policy_ready`] when present, otherwise runs A-644's
  /// store change + A-622's check point directly.
  fn admitted(&mut self, command: &Command) -> Result<(), Declined> {
    if let Some(cached) = self
      .policy_checked
      .as_mut()
      .and_then(|kept| kept.verdict.take())
      .filter(|cached| cached.matches(command))
    {
      return cached.outcome;
    }
    let Self {
      state,
      push,
      record,
      principal,
      policy_checked,
      ..
    } = self;
    let checked = with_room(state, |state| {
      let mut check = || {
        policy_check(
          state,
          (record.id, principal),
          (&**push, &mut **policy_checked),
          command,
        )
      };
      match state.vcs_stores.git_ref(record.id) {
        Some((_, git)) => git.repository.reading_quietly(check).0,
        None => check(),
      }
    });
    PolicyChecked::count(policy_checked.as_ref(), state);
    checked
  }

  /// Whether the policy's check of `command` (its verdict's, [`ServerJudge::admitted`]) reads what it needs now: its
  /// reads made quiet (`Repository::reading_quietly`), a let-go window one meets is noted in the push's own slot for
  /// its driver to bring back and the command not ready, by the one rule keyed by its number (B4 of the landed let-go's
  /// lift, main's order of 2026-11-26). Asked last, once the command is otherwise ready, caching its outcome in
  /// `policy_checked` so [`ServerJudge::admitted`] consumes it in the same step without repeating the policy walk.
  fn policy_ready(&mut self, command: &Command) -> bool {
    let Self {
      state,
      push,
      record,
      principal,
      policy_away,
      policy_checked,
      waits,
      ..
    } = self;
    let evaluated = with_room(state, |state| {
      let (content, git) = state.vcs_stores.git_ref(record.id)?;
      let (checked, met) = git.repository.reading_quietly(|| {
        policy_check(
          state,
          (record.id, principal),
          (&**push, &mut **policy_checked),
          command,
        )
      });
      let away = met.filter(|_| checked.is_err()).map(|waited| {
        (
          waited,
          content.away_number(&waited.pack, waited.len, waited.offset),
        )
      });
      Some((checked, away))
    });
    PolicyChecked::count(policy_checked.as_ref(), state);
    let seen = slates_git::away::WaitOnce::after(**policy_away);
    let Some((checked, met)) = evaluated else {
      seen.answered();
      **policy_away = seen.last();
      return true;
    };
    if let Some((waited, number)) = met {
      let wait = seen.waits(number);
      **policy_away = seen.last();
      if wait {
        waits.note(waited);
        return false;
      }
    } else {
      seen.answered();
      **policy_away = seen.last();
    }
    // A policy its tool's matcher cannot read keeps nothing: the verdict is made again, and refused again.
    if let Some(kept) = policy_checked.as_mut() {
      kept.verdict = Some(PolicyVerdict {
        name: command.name.clone(),
        old: command.old,
        new: command.new,
        outcome: checked,
      });
    }
    true
  }

  /// `command`'s entry (module docs, "Answering", item 4): consumes the cached single-step create
  /// verdict from [`ServerJudge::built_create_turn`] when present, otherwise runs A-654 part 1's
  /// verdicts over the shard's greens, the repository's index and the quarantine.
  fn verdict(&mut self, command: &Command, pushed: &Pushed<'_>) -> Result<Entry, Declined> {
    if let Some(cached) = self
      .create_prepared
      .take()
      .filter(|cached| cached.matches(command))
    {
      self.state.count(JUDGE_NS, cached.took_ns);
      self.state.count_max(JUDGE_NS_MOST, cached.took_ns);
      return cached.result;
    }
    let Self {
      state,
      push,
      record,
      name,
      preparing,
      waits,
      ..
    } = self;
    let began = state.clock.monotonic_ns();
    let room = crate::vcs_store::admittable_room(state).bytes();
    let (entry, (examined, one_call, settled_tags)) = with_room(state, |state| {
      let Some(store) = state.vcs_stores.git_ref(record.id) else {
        return (
          Err(refused_declined(&command.name, words(&GitRefused::NoStore))),
          (0, 0, 0),
        );
      };
      let (content, git) = store;
      let indexed = IndexedObjects::new(&git.repository, content, room).noting(waits);
      let objects = PushedObjects::new(&git.repository, content, push.quarantine()).noting(waits);
      let settled = |id: &ObjectId| git.repository.names(content, push.quarantine(), id);
      let greens = ShardGreens {
        state,
        record,
        store,
        indexed: &indexed,
        owing: std::cell::Cell::new(None),
        examined: std::cell::Cell::new(0),
      };
      let verdicts = Verdicts::new(&greens, &indexed, &objects, *name, room)
        .settled_by(&settled)
        .prepared(preparing.take());
      let entry = verdicts.judge(command, pushed);
      let counts = (
        greens.examined.get(),
        verdicts.one_call_builds(),
        verdicts.settled_tags(),
      );
      (entry, counts)
    });
    state.count(HOLDING_EXAMINED, examined);
    state.count(ONE_CALL_BUILDS, one_call);
    state.count(PEELED_TAG_CACHE_HITS, settled_tags);
    let took = state.clock.monotonic_ns().saturating_sub(began);
    state.count(JUDGE_NS, took);
    state.count_max(JUDGE_NS_MOST, took);
    entry
  }

  /// P2's door for the command under way, at `green`, which owes its push: whether the command may go on to its verdict.
  /// The first time, the green's materialization starts (`crate::green_ready`) and the command waits a turn at a time
  /// while it runs. Once a build it waited for ended without making the green (refused past its room, counted there),
  /// the command goes on, and its verdict, which lends no owing green, declines it in git's words: never a wait that
  /// starts the build again every turn.
  fn door(&mut self, green: DbVolumeId) -> bool {
    if *self.door == Some(green) && !crate::green_ready::is_building(self.state, green) {
      *self.door = None;
      return true;
    }
    *self.door = Some(green);
    crate::green_ready::green_ready(self.state, green);
    false
  }

  /// A turn of `command`'s work build (A-752), begun at `began` on the shard's clock: units until half the step quantum
  /// is spent, the build kept for the next turn. Whether it is built (or needs none) and this step ran none of its
  /// units, so this step judges it: a turn that finishes the build hands the step back, and the verdict and the landing
  /// begin the next (A-752 part 3: the last turn and the landing ran in one poll, 80.8 + 42.8 ms). A turn that ran units
  /// is counted ([`PushTurns`]): one that ran past its budget by more than its longest unit and the scheduler's own
  /// overrun is past budget.
  fn build_turn(&mut self, command: &Command, pushed: &Pushed<'_>, began: u64) -> bool {
    // Of this command's build only: a push's earlier command leaves its own built.
    let of = |preparing: Option<&slates_git::receive::works::Preparing>| {
      preparing.map_or((false, false), |prepared| prepared.of(command))
    };
    let was_built = of(self.preparing.as_ref()).1;
    let built = self.built_turn(command, pushed, began, was_built);
    // A build that ran a turn here is judged in the next step, never in this one.
    let ran = !was_built && of(self.preparing.as_ref()).0;
    built && !ran
  }

  /// Single-pass create preparation: peels `command.new` once, reaches any owing base green for
  /// P2's door, and caches the resulting [`Entry`] in `create_prepared` for [`Self::verdict`] in
  /// the same step so create refs never repeat `ShardGreens` lookups or tag/commit parsing.
  fn built_create_turn(
    &mut self,
    command: &Command,
    pushed: &Pushed<'_>,
    began: u64,
    was_built: bool,
  ) -> bool {
    *self.preparing = None;
    let Self {
      state,
      push,
      record,
      name,
      peel_away,
      create_prepared,
      waits,
      ..
    } = self;
    let quantum = state.config.step_quantum_ns();
    let room = crate::vcs_store::admittable_room(state).bytes();
    let judge_began = state.clock.monotonic_ns();
    let (prepared, owing, (examined, settled_tags)) = with_room(state, |state| {
      let Some(store) = state.vcs_stores.git_ref(record.id) else {
        return (None, None, (0, 0));
      };
      let (content, git) = store;
      let indexed = IndexedObjects::new(&git.repository, content, room).noting(waits);
      let objects = PushedObjects::new(&git.repository, content, push.quarantine()).noting(waits);
      let settled = |id: &ObjectId| git.repository.names(content, push.quarantine(), id);
      let greens = ShardGreens {
        state,
        record,
        store,
        indexed: &indexed,
        owing: std::cell::Cell::new(None),
        examined: std::cell::Cell::new(0),
      };
      let verdicts = Verdicts::new(&greens, &indexed, &objects, *name, room)
        .settled_by(&settled)
        .peeled(**peel_away);
      let prepared = verdicts.prepare_create(command, pushed);
      **peel_away = verdicts.away_seen();
      let counts = (greens.examined.get(), verdicts.settled_tags());
      (Some(prepared), greens.owing.get(), counts)
    });
    let judge_took = state.clock.monotonic_ns().saturating_sub(judge_began);
    state.count(HOLDING_EXAMINED, examined);
    state.count(PEELED_TAG_CACHE_HITS, settled_tags);
    if let Some(green) = owing {
      **create_prepared = None;
      return self.door(green);
    }
    *self.door = None;
    if !was_built {
      let took = slates_rt::futures::now_ns().saturating_sub(began);
      self.state.push_turns.counted(took, (quantum, (0, 0, took)));
    }
    match prepared {
      None => true,
      Some(None) => false,
      Some(Some(result)) => {
        *self.create_prepared = Some(PreparedCreateEntry {
          name: command.name.clone(),
          old: command.old,
          new: command.new,
          result,
          took_ns: judge_took,
        });
        true
      }
    }
  }

  /// [`Self::build_turn`]'s turn: whether the work is built, the turn counted unless it was built before it began
  /// (`was_built`: no unit ran).
  fn built_turn(
    &mut self,
    command: &Command,
    pushed: &Pushed<'_>,
    began: u64,
    was_built: bool,
  ) -> bool {
    if command.is_create() {
      return self.built_create_turn(command, pushed, began, was_built);
    }
    let Self {
      state,
      push,
      record,
      name,
      preparing,
      peel_away,
      waits,
      ..
    } = self;
    let quantum = state.config.step_quantum_ns();
    // A-783: the turn yields at its quantum when someone waits on the shard, and goes on to the shard's ceiling (the
    // watchdog's look) when no one does; a unit's estimate aims at the scheduler's own measured jitter over the
    // quantum, its target relative error.
    let env = shard_pace_env(state);
    // A unit's bytes: the shard's copy and hash slices, derived from its measured memcpy and BLAKE3 rates (R3).
    let slices = slates_merge::pace::Slices {
      copy_bytes: state.config.copy_slice_bytes_within(quantum).max(1),
      hash_bytes: state.config.archive_slice_bytes_within(quantum).max(1),
    };
    let room = crate::vcs_store::admittable_room(state).bytes();
    let (built, owing, (examined, settled_tags)) = with_room(state, |state| {
      let Some(store) = state.vcs_stores.git_ref(record.id) else {
        return Ok::<_, Declined>((true, None, (0, 0)));
      };
      let (content, git) = store;
      let indexed = IndexedObjects::new(&git.repository, content, room).noting(waits);
      let objects = PushedObjects::new(&git.repository, content, push.quarantine()).noting(waits);
      let settled = |id: &ObjectId| git.repository.names(content, push.quarantine(), id);
      let greens = ShardGreens {
        state,
        record,
        store,
        indexed: &indexed,
        owing: std::cell::Cell::new(None),
        examined: std::cell::Cell::new(0),
      };
      let verdicts = Verdicts::new(&greens, &indexed, &objects, *name, room)
        .settled_by(&settled)
        .peeled(**peel_away);
      let built = verdicts.prepare(command, pushed, preparing, (began, env), slices);
      **peel_away = verdicts.away_seen();
      let counts = (greens.examined.get(), verdicts.settled_tags());
      Ok((built, greens.owing.get(), counts))
    })
    .unwrap_or((true, None, (0, 0)));
    state.count(HOLDING_EXAMINED, examined);
    state.count(PEELED_TAG_CACHE_HITS, settled_tags);
    // A green the command reached that owes its push is made first, through the door, and the command waits for it a
    // turn at a time (P2): its verdict reads it. A turn that only found it builds nothing and is not counted.
    if let Some(green) = owing {
      return self.door(green);
    }
    *self.door = None;
    if was_built {
      return built;
    }
    let ended = slates_rt::futures::now_ns();
    // What the turn may pass its budget by: its opening (the admission's turn and the views set up before its first
    // unit, which always runs), one unit, and what it does after its last ask (the views given back). A turn is those
    // three and the units before its deadline, measured on one clock.
    let (unit, opening, asked_at, step) =
      preparing.as_ref().map_or((0, 0, began, None), |prepared| {
        (
          prepared.longest_unit_ns(),
          prepared.opening_ns(),
          prepared.asked_at_ns(),
          prepared.step_report(),
        )
      });
    let tail = ended.saturating_sub(asked_at.max(began));
    // Its budget: what its step was allowed (to the end of its last quantum, or its ceiling).
    let budget = step.map_or(quantum, |report| report.allowed_ns.max(quantum));
    state
      .push_turns
      .counted(ended.saturating_sub(began), (budget, (opening, unit, tail)));
    state.push_turns.stepped(step);
    built
  }

  /// `entry`, the `at`th of those appended together, as A-635's change and A-662's store move (module docs,
  /// "Answering", item 5), its green still at the position its verdict read; or why not.
  fn planned(&self, command: &Command, entry: Entry, at: usize) -> Result<Planned, Unappended> {
    let state = &*self.state;
    let repository = self.record.id;
    match entry {
      Entry::Work {
        green,
        position,
        increment,
      } => {
        let green = at_position(state, repository, (green, position), at)?;
        if bound(state, repository, &command.name) != Some(green) {
          return Err(Unappended::Moved { at });
        }
        let change = BranchChange::Update {
          green,
          work: increment,
        };
        Ok((change, (Target::Green(green), Some(command.new))))
      }
      Entry::Retire { green, position } => {
        let green = at_position(state, repository, (green, position), at)?;
        if bound(state, repository, &command.name) != Some(green) {
          return Err(Unappended::Moved { at });
        }
        let repositories = state.db.partition().repositories();
        let (_, name) = repositories
          .binding_of(green)
          .ok_or(Unappended::Moved { at })?;
        let change = BranchChange::Delete {
          name: name.to_owned(),
          version: position,
        };
        Ok((change, (Target::Green(green), None)))
      }
      Entry::Create { name, from, push } => {
        created(state, self.record, (&name, from, push), (command.new, at))
      }
    }
  }

  /// Appends `planned` as one entry through A-635's append with the push's objects (A-662's
  /// `push_sealed`), carrying a 1-to-1 `batch_slot` correlation table for `SealedPush::admit`.
  fn appended_with_slots(
    &mut self,
    planned: Vec<Planned>,
    slots: Vec<Option<u64>>,
  ) -> Result<(), Unappended> {
    let (mut changes, moves): (Vec<BranchChange>, Vec<StoreMove>) = planned.into_iter().unzip();
    self.appended_in_place_with_slots(&mut changes, &moves, slots)
  }

  /// [`Self::appended`] preserving `changes` intact on `Err` so non-atomic batch fallback reuses
  /// pre-built [`BranchChange`] payloads directly without happy-path cloning or synchronous
  /// `verdict()` rebuilds.
  fn appended_in_place_with_slots(
    &mut self,
    changes: &mut Vec<BranchChange>,
    moves: &[StoreMove],
    slots: Vec<Option<u64>>,
  ) -> Result<(), Unappended> {
    let greens: Vec<Option<DbVolumeId>> = moves
      .iter()
      .map(|(target, _)| match target {
        Target::Green(green) => Some(*green),
        Target::Created(_) => None,
      })
      .collect();
    let who = (self.principal, self.record.id);
    self.push.set_pending_slots(slots);
    push_sealed_in_place(
      &mut *self.state,
      who,
      (changes, Some(&mut self.ahead.updates)),
      EntryParts::default(),
      (&mut *self.push, moves),
    )
    .map(|_| ())
    .map_err(|refused| unappended(&refused, &greens))
  }
}

/// The member keyed `key` while its log is still at `position`, the position its verdict read (compare and swap,
/// module docs): moved otherwise.
fn at_position(
  state: &ShardState,
  repository: RepositoryId,
  (key, position): (u64, u64),
  at: usize,
) -> Result<DbVolumeId, Unappended> {
  keyed(state, repository, key)
    .filter(|green| state.db.partition().green_head(*green) == position)
    .ok_or(Unappended::Moved { at })
}

/// A create's change and move (module docs, "A create"), the `at`th of those appended together: a new branch made at
/// the version its verdict chose; where it chose none, the default branch's empty green moved by the work for the
/// default branch itself, or a new branch made at that green's empty version 0 for any other ref.
fn created(
  state: &ShardState,
  record: &RepositoryRecord,
  (name, from, push): (&[u8], Option<(u64, u64)>, slates_merge::push::DeferredPush),
  (new, at): (ObjectId, usize),
) -> Result<Planned, Unappended> {
  let namespace = namespace_of(name)
    .ok_or_else(|| refused_at(at, NOT_A_NAME))?
    .to_owned();
  let (from, version) = match from {
    Some((key, version)) => (
      keyed(state, record.id, key).ok_or(Unappended::Moved { at })?,
      version,
    ),
    None => {
      let empty = empty_default(state, record).map_err(|why| refused_at(at, &why.words()))?;
      let repositories = state.db.partition().repositories();
      if repositories.branch(record.id, &namespace) == Some(empty) {
        // The unborn default's first version owes the push too (P2): the green named already, so an update that defers.
        let change = BranchChange::UpdateDeferred { green: empty, push };
        return Ok((change, (Target::Green(empty), Some(new))));
      }
      (empty, 0)
    }
  };
  // The created green owes its push, its content derived when first reached (P2, `crate::green_ready`).
  let change = BranchChange::CreateDeferred {
    name: namespace.clone(),
    from,
    version,
    push,
  };
  Ok((change, (Target::Created(namespace), Some(new))))
}

/// Why the default branch has no unborn, empty green to create on (A-927, main 01a20182's ruling of 2026-11-25: every
/// refusal says its own reason). Before, each was refused "the default branch holds files no commit names", a green a
/// takeover gave up or had not yet materialized here included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoEmptyDefault {
  /// The repository names no default branch, or it binds no green: [`NO_EMPTY_DEFAULT`].
  Unbound,
  /// Its green holds a git version, a file at its version 0, or owes a push (P2): [`NO_EMPTY_DEFAULT`].
  NotEmpty,
  /// Its green was not recovered here (`ShardState::unrecovered`, a takeover that gave it up among them): it answers
  /// `NotRecovered`; named, with its cause's kind (`RecoveryCause::kind`).
  NotRecovered(DbVolumeId, &'static str),
  /// Its green, or the repository's store, is not made here yet (an adoption still materializing it): retry, named.
  Unavailable(DbVolumeId),
}

impl NoEmptyDefault {
  /// The words a create's refusal carries: the green named where it is not recovered or not made here yet.
  fn words(self) -> Vec<u8> {
    let named = |green: DbVolumeId| -> String {
      green
        .bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
    };
    match self {
      NoEmptyDefault::Unbound | NoEmptyDefault::NotEmpty => NO_EMPTY_DEFAULT.to_vec(),
      NoEmptyDefault::NotRecovered(green, cause) => format!(
        "the default branch's green {} is not recovered here ({cause})",
        named(green)
      )
      .into_bytes(),
      NoEmptyDefault::Unavailable(green) => format!(
        "the default branch's green {} is not made here yet; retry",
        named(green)
      )
      .into_bytes(),
    }
  }
}

/// The default branch's green while it is unborn and empty: no git version in the store, and at its version 0 holding
/// no file (module docs, "A create"); else why not ([`NoEmptyDefault`]).
fn empty_default(
  state: &ShardState,
  record: &RepositoryRecord,
) -> Result<DbVolumeId, NoEmptyDefault> {
  let name = record
    .default_branch
    .as_deref()
    .ok_or(NoEmptyDefault::Unbound)?;
  let green = state
    .db
    .partition()
    .repositories()
    .branch(record.id, name)
    .ok_or(NoEmptyDefault::Unbound)?;
  if let Some(cause) = state.unrecovered.get(&green) {
    return Err(NoEmptyDefault::NotRecovered(green, cause.kind()));
  }
  let (_, git) = state
    .vcs_stores
    .git_ref(record.id)
    .ok_or(NoEmptyDefault::Unavailable(green))?;
  // Lent whether or not it owes a push (a create's lend, `Greens::lend`): one that owes holds that push's tree, not empty.
  let engine = state
    .greens
    .lend(&green)
    .ok_or(NoEmptyDefault::Unavailable(green))?;
  let unborn = git.repository.versions(green_key(green)) == 0;
  let empty = engine.is_materialized() && engine.head() == 0 && engine.files().next().is_none();
  if unborn && empty {
    Ok(green)
  } else {
    Err(NoEmptyDefault::NotEmpty)
  }
}

/// A-635's refusal as receive-pack's (module docs, "Answering", item 5), `greens` naming the green each change moves,
/// in order.
fn unappended(refused: &AppendRefused, greens: &[Option<DbVolumeId>]) -> Unappended {
  match refused {
    AppendRefused::Changes(changes) => changes
      .first()
      .map_or_else(|| refused_at(0, &words(refused)), change_unappended),
    AppendRefused::Entry(Refusal::Database {
      refusal: DatabaseRefusal::Moved { green, .. },
    }) => {
      let at = greens
        .iter()
        .position(|held| held.map(to_wire_volume).as_ref() == Some(green))
        .unwrap_or_default();
      Unappended::Moved { at }
    }
    AppendRefused::Entry(_) | AppendRefused::Repository(_) => refused_at(0, &words(refused)),
  }
}

/// One change A-635 refused, as receive-pack's: a conflict is another push first; a green moved, a name taken or a
/// green gone since the push read it is a ref that moved; anything else the append's own reason.
fn change_unappended(change: &ChangeRefused) -> Unappended {
  let at = change.index;
  match &change.why {
    ChangeRefusal::Conflict { windows } => Unappended::Conflict {
      at,
      windows: windows.clone(),
    },
    ChangeRefusal::Moved { .. }
    | ChangeRefusal::Refused(Refusal::AlreadyExists { .. } | Refusal::NotFound) => {
      Unappended::Moved { at }
    }
    why => refused_at(at, &words(why)),
  }
}

/// An append's own refusal of the `at`th entry, `why` in slates' words.
fn refused_at(at: usize, why: &[u8]) -> Unappended {
  Unappended::Refused {
    at,
    why: why.to_vec(),
  }
}

/// The refusal of `name`'s command for a reason of slates' own, `why`: git's `failed to update ref`, `why` on band 2.
fn refused_declined(name: &[u8], why: Vec<u8>) -> Declined {
  works::append_declined(name, &Unappended::Refused { at: 0, why })
}

/// Slates' words for a typed refusal: its kind and fields as its type names them, as Mercurial's push words its own
/// (`repository::hg_push`).
fn words(refusal: &impl core::fmt::Debug) -> Vec<u8> {
  format!("{refusal:?}").into_bytes()
}

/// The repository's greens as one push reads them on the owner shard (module docs): a ref's green by its namespace
/// name, born once the repository's git store holds a version of it, each lent for one call.
struct ShardGreens<'s, 'v> {
  /// The shard's state, read only.
  state: &'s ShardState,
  /// The repository's record.
  record: &'s RepositoryRecord,
  /// The repository's git store, with the content store it is in.
  store: (&'s ContentStore, &'s GitStore),
  /// The repository's index as the push reads it (A-638): where an annotated tag's bytes are read.
  indexed: &'v IndexedObjects<'s>,
  /// The first green the push reached that owes its push (P2): lent as none, so the push waits at the door for it
  /// (`crate::green_ready`) rather than judge without it.
  owing: std::cell::Cell<Option<DbVolumeId>>,
  /// The greens [`ShardGreens::holding`] examined, counted [`HOLDING_EXAMINED`] once the reader is done.
  examined: std::cell::Cell<u64>,
}

/// Logs any typed pack intake refusal on `received`, emits a concise `error: <reason>\n` line on
/// side-band 2 when `side-band-64k` is active and `write_report` does not already emit its own
/// band-2 line, then writes git's report (leaving band-1 status lines verbatim).
fn report_received(
  repository: RepositoryId,
  received: &Received,
  out: &mut impl Out,
  held: bool,
) -> Result<(), PushFailed> {
  if let Some(Err(refused)) = &received.unpacked {
    slates_machine::log_line!(
      "slates-server: a git push to repository {repository:?} failed pack intake (objects={:?}): {:?}",
      refused.objects,
      refused.why
    );
    if received.request.requested.side_band_64k
      && !received.request.commands.is_empty()
      && let Some(reason) = words::pack_refusal_sideband(refused)
    {
      let line = slates_git::receive::message(reason.as_bytes());
      slates_git::sideband::write(slates_git::sideband::Band::Progress, &line, out);
    }
  }
  if held {
    slates_git::receive::write_report_held(received, out).map_err(PushFailed::Exchange)
  } else {
    write_report(received, out).map_err(PushFailed::Exchange)
  }
}

/// Format: why each command of a push whose records were not held at `f + 1` within its barrier's window is reported
/// `ng` (`crate::state_log::names_committed_within`; main 01a20182's ruling of 2026-11-23 18:55): the client is told in
/// its own report and may push again, never cut off mid-answer.
pub(crate) const UNCOMMITTED: &[u8] = b"unable to commit";

/// The report of `received`, a push answered whose records were not held at `f + 1` within its barrier's window: each
/// command it applied reported `ng <ref> unable to commit` ([`UNCOMMITTED`]), each it refused as it was, in the framing
/// the client asked (side-band or not), as git reports a ref it could not commit.
pub(crate) fn uncommitted_report(received: &Received) -> Vec<u8> {
  let mut refused = received.clone();
  for outcome in &mut refused.outcomes {
    if matches!(outcome, receive::Outcome::Ok(_)) {
      *outcome = receive::Outcome::Ng(Declined {
        reason: UNCOMMITTED.to_vec(),
        hook: Vec::new(),
        message: None,
      });
    }
  }
  let mut report = Vec::new();
  // A line past a pkt-line's room cannot arise: each line is one of the client's own ref names and these words.
  let _ = write_report(&refused, &mut report);
  report
}

/// Counter: the works a push's verdicts built in one call, with no prepared build of their push to take
/// (`receive::works::Verdicts::one_call_builds`; B6 of the landed let-go's lift, main's ruling of 2026-11-27): 0 on the
/// server's path by construction (every update's verdict takes the build its `ready` prepared in the same step over the
/// same base), so a build is never made whole in one step nor a let-go read under it declined as missing. Format: a
/// counter name.
pub(crate) const ONE_CALL_BUILDS: &str = "git_push.verdict.one_call_builds";

/// Counter: the nanoseconds a push's commands spent judged on their owner's shard (`Verdicts::judge`, its search for the
/// green holding each commit and each work's verdict), summed on the shard's clock (A-658 3c's measure first, main
/// 01a20182's ruling of 2026-11-27 22:48): beside [`crate::repository::push::LANDING_STEP_NS`], the share judging takes of
/// an owner's push work, which says whether judging on a holder (3c) is worth building. Format: a counter name in the
/// daemon's status report.
pub(crate) const JUDGE_NS: &str = "git_push.judge_ns";

/// Counted most: the nanoseconds one command's judging took on its owner's shard ([`JUDGE_NS`]). Format: a counter name in
/// the daemon's status report.
pub(crate) const JUDGE_NS_MOST: &str = "git_push.judge_ns_most";

/// Format: the status counter of the greens a push's search for the green holding a commit examined
/// (`ShardGreens::holding`): each one lent or whose versions were read.
pub(crate) const HOLDING_EXAMINED: &str = "git_push.holding.examined";

impl works::Greens for ShardGreens<'_, '_> {
  fn read<T>(&self, name: &[u8], with: impl FnOnce(GreenRead<'_>) -> T) -> Option<T> {
    let green = bound(self.state, self.record.id, name)?;
    git_head(self.store, green_key(green))?;
    self.lent(green, with)
  }

  fn version_of(&self, green: u64, head: &ObjectId) -> Option<Version> {
    let member = keyed(self.state, self.record.id, green)?;
    let (version, newest) = self.newest(member)?;
    let current = self.state.db.partition().green_head(member);
    (newest == *head && version.number == current).then_some(version)
  }

  fn base_of_create<T>(
    &self,
    parent: Option<&ObjectId>,
    with: impl FnOnce(GreenRead<'_>, Version) -> T,
  ) -> Option<T> {
    let (green, version) = parent
      .and_then(|parent| self.holding(parent))
      .or_else(|| self.default_head())?;
    self.lent(green, |read| with(read, version))
  }

  fn holding_head<T>(
    &self,
    head: &ObjectId,
    with: impl FnOnce(GreenRead<'_>, Version) -> T,
  ) -> Option<T> {
    let (green, version) = self.holding(head)?;
    self.lent(green, |read| with(read, version))
  }

  fn is_unborn_default(&self, name: &[u8]) -> bool {
    let Some(default) = self.default_green() else {
      return false;
    };
    bound(self.state, self.record.id, name) == Some(default)
      && empty_default(self.state, self.record) == Ok(default)
  }
}

impl ShardGreens<'_, '_> {
  /// Runs `with` over `green` lent for one call as the push reads it: its key, its log's position and its engine.
  fn lent<T>(&self, green: DbVolumeId, with: impl FnOnce(GreenRead<'_>) -> T) -> Option<T> {
    let position = self.state.db.partition().green_head(green);
    if self.state.greens.is_owing(&green) && self.owing.get().is_none() {
      self.owing.set(Some(green));
    }
    let engine = self.state.greens.get(&green)?;
    Some(with(GreenRead {
      id: green_key(green),
      position,
      green: &engine,
    }))
  }

  /// The newest of the store's versions of `green`: its version and tree, and its head; none while it is unborn or
  /// deleted.
  fn newest(&self, green: DbVolumeId) -> Option<(Version, ObjectId)> {
    let (content, git) = self.store;
    let key = green_key(green);
    let at = git.repository.versions(key).checked_sub(1)?;
    let head = git.repository.head(content, key, at)?;
    let number = *git.versions(key).get(at)?;
    let tree = self.tree_of(&head)?;
    Some((Version { number, tree }, head))
  }

  /// The tree the object `head` names (module docs), as git peels a ref (A-836: a ref may name any object): a commit's,
  /// a tree itself, the end of a chain of annotated tags followed to its end, and the empty tree for a blob (a ref naming
  /// no tree holds no files). The chain's tags are distinct objects the store holds, each named by its content, so it
  /// ends.
  fn tree_of(&self, head: &ObjectId) -> Option<ObjectId> {
    let (content, git) = self.store;
    let mut target = *head;
    let mut row = git.repository.object(content, &target)?;
    while row.kind == Kind::Tag {
      target = match row.tag_target {
        Some(pos) => git.repository.id_at(content, pos)?,
        None => {
          let (_, bytes) = self.indexed.object(&target)?;
          let tag = Tag::parse(bytes, &mut Admission::new(u64::MAX)).ok()?;
          tag.object(head.format())?
        }
      };
      row = git.repository.object(content, &target)?;
    }
    match row.kind {
      Kind::Commit => git.repository.id_at(content, row.commit?.tree),
      Kind::Tree => Some(target),
      Kind::Blob | Kind::Tag => slates_git::object_name::empty_tree(head.format()),
    }
  }

  /// The green a create whose first parent is `parent` is made from, and its version (module docs, "A create"): the
  /// newest of the store's versions of a member whose head is `parent`, where a branch can still be made at it, the
  /// default branch's first, then the members as they joined. A member other than the default branch that owes its
  /// push is passed over (P2): a create made from it would make it at the push, as git/git's refs at commits other refs
  /// hold would make most of them; the create owes its own push from the next base instead, its chain entry the push's
  /// record either way. The default branch, the base every create falls back to, is made first through the door.
  fn holding(&self, parent: &ObjectId) -> Option<(DbVolumeId, Version)> {
    let (content, git) = self.store;
    let repositories = self.state.db.partition().repositories();
    let default = self.default_green();
    // Goal 93: only the greens holding `parent` are asked, from the store's holders' map, each placed by the rank it
    // joined at (the default branch first): what the search costs follows the greens at the commit, never the
    // repository's greens, where it lent each member and read each one's versions.
    let mut held: Vec<(Option<u64>, DbVolumeId, u64, usize)> = git
      .holders(content, parent)
      .into_iter()
      .filter_map(|(key, at)| {
        if let Some(green) = default.filter(|green| green_key(*green) == key) {
          return Some((None, green, key, at));
        }
        let (green, rank) = repositories.member_keyed(self.record.id, key)?;
        Some((Some(rank), green, key, at))
      })
      .collect();
    held.sort_unstable_by_key(|(rank, ..)| *rank);
    held.into_iter().find_map(|(_, green, key, at)| {
      self.examined.set(self.examined.get().saturating_add(1));
      if Some(green) != default && self.state.greens.is_owing(&green) {
        return None;
      }
      let (number, tree) = git.version_at(content, key, at)?;
      self.branchable(green, Version { number, tree })
    })
  }

  /// The default branch's green.
  fn default_green(&self) -> Option<DbVolumeId> {
    let name = self.record.default_branch.as_deref()?;
    self
      .state
      .db
      .partition()
      .repositories()
      .branch(self.record.id, name)
  }

  /// `version` of `green`, where a branch can still be made at it (`repository::branch_version`).
  fn branchable(&self, green: DbVolumeId, version: Version) -> Option<(DbVolumeId, Version)> {
    // A green owing its push is reached here too (P2's door): whether it can be branched at reads its engine.
    if self.state.greens.is_owing(&green) && self.owing.get().is_none() {
      self.owing.set(Some(green));
    }
    crate::repository::branch_version(self.state, green, Some(version.number)).ok()?;
    Some((green, version))
  }

  /// The default branch's newest store version, where a branch can still be made at it.
  fn default_head(&self) -> Option<(DbVolumeId, Version)> {
    let green = self.default_green()?;
    let (version, _) = self.newest(green)?;
    self.branchable(green, version)
  }
}

#[cfg(test)]
mod w12c_tests {
  use super::*;
  use slates_git::object_name::{Kind, ObjectFormat, name_of};
  use slates_git::receive::Outcome;

  const CAPS: &[u8] =
    b" report-status-v2 side-band-64k quiet object-format=sha1 agent=git/2.50.1-Darwin";

  fn empty_pack() -> Vec<u8> {
    slates_git::pack::of_whole(ObjectFormat::Sha1, core::iter::empty::<(Kind, &[u8])>())
      .expect("empty pack")
  }

  fn pack_of(objects: &[(Kind, Vec<u8>)]) -> Vec<u8> {
    slates_git::pack::of_whole(
      ObjectFormat::Sha1,
      objects
        .iter()
        .map(|(kind, bytes)| (*kind, bytes.as_slice())),
    )
    .expect("pack")
  }

  fn make_commit(label: &str, parent: Option<ObjectId>) -> (ObjectId, Vec<(Kind, Vec<u8>)>) {
    let blob = format!("{label}\n").into_bytes();
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).expect("blob id");
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 f.txt\0");
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).expect("tree id");
    let parent_line = parent
      .map(|id| format!("parent {id}\n"))
      .unwrap_or_default();
    let commit = format!(
      "tree {tree_id}\n{parent_line}author A <a@example.com> 1700000000 +0000\n\
       committer A <a@example.com> 1700000000 +0000\n\n{label}\n"
    )
    .into_bytes();
    let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).expect("commit id");
    (
      commit_id,
      vec![
        (Kind::Commit, commit),
        (Kind::Tree, tree),
        (Kind::Blob, blob),
      ],
    )
  }

  fn make_tag(name: &str, target: ObjectId) -> (ObjectId, (Kind, Vec<u8>)) {
    let body = format!(
      "object {target}\ntype commit\ntag {name}\ntagger A <a@example.com> 1700000000 +0000\n\n{name}\n"
    )
    .into_bytes();
    let id = name_of(ObjectFormat::Sha1, Kind::Tag, &body).expect("tag id");
    (id, (Kind::Tag, body))
  }

  const ATOMIC_CAPS: &[u8] = b" report-status-v2 side-band-64k quiet atomic object-format=sha1";

  fn build_request_with_caps(
    commands: &[(&str, &str, &[u8])],
    caps: &[u8],
    pack: &[u8],
  ) -> Vec<u8> {
    let zeros = "0".repeat(40);
    let mut out = Vec::new();
    for (at, &(old, new, name)) in commands.iter().enumerate() {
      let old = if old.is_empty() { zeros.as_str() } else { old };
      let new = if new.is_empty() { zeros.as_str() } else { new };
      let mut line = Vec::new();
      line.extend_from_slice(old.as_bytes());
      line.push(b' ');
      line.extend_from_slice(new.as_bytes());
      line.push(b' ');
      line.extend_from_slice(name);
      if at == 0 {
        line.push(0);
        line.extend_from_slice(caps);
      }
      line.push(b'\n');
      out.extend_from_slice(format!("{:04x}", line.len() + 4).as_bytes());
      out.extend_from_slice(&line);
    }
    out.extend_from_slice(b"0000");
    out.extend_from_slice(pack);
    out
  }

  fn build_request(commands: &[(&str, &str, &[u8])], pack: &[u8]) -> Vec<u8> {
    build_request_with_caps(commands, CAPS, pack)
  }

  fn all_ok(received: &Received) -> bool {
    received
      .outcomes
      .iter()
      .all(|outcome| matches!(outcome, Outcome::Ok(_)))
  }

  /// Snapshot of one green's full store state (`(versions, heads, bases, brought, reached)`).
  type GreenSnapshot = (
    usize,
    Vec<Option<ObjectId>>,
    Vec<Option<(u64, usize)>>,
    Vec<Vec<u64>>,
    Vec<Vec<u64>>,
  );

  /// Derives every version in `repo`'s Git store and captures chains, heads, recorded bases,
  /// `D(k)` (`brought`), and `reached` sets for byte-for-byte replay parity checks.
  fn snapshot_repo_store(
    state: &mut ShardState,
    repo: RepositoryId,
  ) -> BTreeMap<u64, GreenSnapshot> {
    let mut clock = ShardClock;
    crate::vcs_store::within_budget(state, 0, |stores| {
      let (content, git) = stores.git(repo).expect("git store");
      let greens: Vec<u64> = git.repository.greens().collect();
      for &green in &greens {
        let count = git.repository.versions(green);
        for version in 0..count {
          let mut deriving = git.repository.deriving(green, version).expect("deriving");
          loop {
            let quantum = Quantum {
              clock: &mut clock,
              ns: u64::MAX,
            };
            match git
              .repository
              .derive_turn(content, &mut deriving, quantum)
              .expect("derive_turn")
            {
              slates_git::store::Derived::More => {}
              slates_git::store::Derived::Sets {
                green: g,
                version: v,
                sets,
              } => {
                git
                  .repository
                  .keep_derived(content, (g, v), &sets)
                  .expect("keep_derived");
              }
              slates_git::store::Derived::Done => break,
            }
          }
        }
      }
      let mut out = BTreeMap::new();
      for green in greens {
        let count = git.repository.versions(green);
        let mut heads = Vec::with_capacity(count);
        let mut bases = Vec::with_capacity(count);
        let mut brought = Vec::with_capacity(count);
        let mut reached = Vec::with_capacity(count);
        for version in 0..count {
          heads.push(git.repository.head(content, green, version));
          bases.push(git.repository.version_base(green, version));
          brought.push(
            git
              .repository
              .brought(content, green, version)
              .expect("brought")
              .iter()
              .collect(),
          );
          reached.push(
            git
              .repository
              .reached(content, green, version)
              .expect("reached")
              .iter()
              .collect(),
          );
        }
        out.insert(green, (count, heads, bases, brought, reached));
      }
      out
    })
  }

  /// Asserts that no version base in `snapshot` names `placeholder` or any non-existent green/version.
  fn assert_no_dangling_or_placeholder_bases(
    snapshot: &BTreeMap<u64, GreenSnapshot>,
    placeholder: u64,
  ) {
    for (&green, (_, _, bases, _, _)) in snapshot {
      for (ver, base) in bases.iter().enumerate() {
        let Some((base_green, base_ver)) = *base else {
          continue;
        };
        assert_ne!(
          base_green, placeholder,
          "green {green} v{ver} leaked unheld_key placeholder {placeholder}"
        );
        let target = snapshot.get(&base_green).unwrap_or_else(|| {
          panic!("green {green} v{ver} references evicted/missing base green {base_green}")
        });
        assert!(
          base_ver < target.0,
          "green {green} v{ver} references out-of-range base ({base_green}, {base_ver}) >= {}",
          target.0
        );
      }
    }
  }

  /// Rebuilds `repo`'s Git store from its durable log via `GitReplay` (pack-bearing) and
  /// `replay_push` (pack-less), asserting all records replay cleanly.
  fn rebuild_from_durable_log(state: &mut ShardState, repo: RepositoryId) {
    crate::vcs_store::rebuild(state, repo);
    crate::vcs_store::settle_rebuild(state, repo);
    crate::vcs_store::paths::whole_build::settle(state);
  }

  /// Counts `(pack_bearing_records, packless_records)` in `repo`'s durable log.
  fn count_log_record_kinds(state: &ShardState, repo: RepositoryId) -> (usize, usize) {
    let mut pack_bearing = 0usize;
    let mut packless = 0usize;
    for bytes in state.db.partition().repositories().objects(repo) {
      if bytes.is_empty() {
        continue;
      }
      if crate::vcs_store::git_replay::stepped(bytes, ObjectFormat::Sha1) {
        pack_bearing += 1;
      } else {
        packless += 1;
      }
    }
    (pack_bearing, packless)
  }

  /// One turn of `push`'s answer as [`ReceivePack::answer_turn`] takes it, but ended where a turn would go on to judge:
  /// the decision, once its names and pack are homed and landed, or it brings none, and no command of it is judged. An
  /// answer's own step goes on to judge, so it may answer a push whose one command meets nothing to wait for.
  fn turned_to_deciding(
    state: &mut ShardState,
    push: &mut ReceivePack<Unpresented>,
  ) -> Option<Box<DecidingPush>> {
    let ns = state.config.step_quantum_ns();
    match core::mem::replace(&mut push.answer, AnswerState::Done) {
      AnswerState::Unbegun if !push.check_turn(state, ns).expect("checked") => {
        push.answer = AnswerState::Unbegun;
        None
      }
      AnswerState::Unbegun => match push.begin(state, false, &mut Vec::new()).expect("begun") {
        Begun::Sealing(sealing) => {
          push.answer = AnswerState::Sealing(sealing);
          None
        }
        Begun::Answering(_) => panic!("answered before its seal"),
      },
      AnswerState::Sealing(sealing) => match push.seal_turn(state, *sealing, ns).expect("sealed") {
        Sealed::Deciding(decision) => homed_decision(state, push, decision),
        Sealed::Turned => None,
        _ => panic!("refused or hooked before deciding"),
      },
      AnswerState::Deciding(decision) => homed_decision(state, push, decision),
      _ => panic!("past its decision"),
    }
  }

  /// One turn of `decision`'s homing: the decision once it is homed and landed, or kept as `push`'s answer for its next
  /// turn, what it asks of its edge still to be carried.
  fn homed_decision(
    state: &mut ShardState,
    push: &mut ReceivePack<Unpresented>,
    mut decision: Box<DecidingPush>,
  ) -> Option<Box<DecidingPush>> {
    if push.homing_turn(state, &mut decision).expect("homed") {
      return Some(decision);
    }
    push.answer = AnswerState::Deciding(decision);
    None
  }

  /// Drives `ReceivePack` as an edge does until its decision is reached and landed, returning `(push, dec)` ready for
  /// deterministic `dec.step_with` inspection, none of its commands judged.
  async fn enter_deciding(
    repo: RepositoryId,
    req: &[u8],
  ) -> (ReceivePack<Unpresented>, Box<DecidingPush>) {
    let mut push = tests::on_state(|state| {
      let principal = record_of(state, repo).expect("record").owner;
      let mut adv = Vec::new();
      let mut push =
        ReceivePack::start(state, (&principal, repo), true, &mut adv, Unpresented).expect("start");
      push.input(state, req).expect("input");
      push.end(state).expect("end");
      push
    });
    loop {
      if let Some(dec) = tests::on_state(|state| turned_to_deciding(state, &mut push)) {
        return (push, dec);
      }
      // The bulk helpers a seal waits for, and any let-go window a step met.
      push.bring_back_waited().await;
      slates_rt::futures::yield_now().await;
      tests::carry_awaited(&mut push).await.expect("carry");
    }
  }

  /// Runs a single `dec.step_with` turn on the shard state.
  fn step_deciding_once(
    state: &mut ShardState,
    push: &mut ReceivePack<Unpresented>,
    dec: &mut DecidingPush,
  ) -> bool {
    let principal = push.principal.clone();
    let hidden = push.session.hidden().clone();
    dec
      .step_with(
        state,
        (&principal, &hidden, &push.waits),
        &mut push.admission,
      )
      .expect("step_with")
  }

  /// Flushes `dec` and finishes the deciding push cleanly, returning `Received`.
  fn finish_deciding(
    state: &mut ShardState,
    mut push: ReceivePack<Unpresented>,
    mut dec: Box<DecidingPush>,
  ) -> Received {
    let principal = push.principal.clone();
    let hidden = push.session.hidden().clone();
    while !dec
      .step_with(
        state,
        (&principal, &hidden, &push.waits),
        &mut push.admission,
      )
      .expect("step_with")
    {}
    dec.flush_non_atomic(
      state,
      (&principal, &hidden, &push.waits),
      &mut push.admission,
    );
    assert_eq!(
      dec.sealed.prepared_by_slot_len(),
      0,
      "finished push must leave zero leaked entries in SealedPush::prepared_by_slot"
    );
    assert_eq!(
      dec.sealed.committed_slots_len(),
      0,
      "finished push must leave zero retained entries in SealedPush::committed_slots"
    );
    let late = dec.non_atomic_batch.take_late_declined();
    dec.non_atomic_batch.release_admission(&mut push.admission);
    let mut received = dec.deciding.received();
    apply_late_declined(&mut received, late);
    dec.ahead.give_back(state);
    dec.sealed.abandon(state);
    drop(push);
    received
  }

  /// Generated commit chain and even-commit annotated tags for W12-C replay parity tests.
  struct ChainFixture {
    objects: Vec<(Kind, Vec<u8>)>,
    commits: Vec<ObjectId>,
    tags: Vec<(usize, ObjectId)>,
  }

  /// Builds a linear chain of `count` commits plus annotated tags on even commits.
  fn build_chain_with_tags(count: usize) -> ChainFixture {
    let mut objects = Vec::new();
    let mut commits = Vec::with_capacity(count);
    let mut tags = Vec::new();
    let mut parent = None;
    for idx in 0..count {
      let (cid, objs) = make_commit(&format!("c-{idx}"), parent);
      objects.extend(objs);
      commits.push(cid);
      if idx % 2 == 0 {
        let (tid, tobj) = make_tag(&format!("ann-{idx}"), cid);
        objects.push(tobj);
        tags.push((idx, tid));
      }
      parent = Some(cid);
    }
    ChainFixture {
      objects,
      commits,
      tags,
    }
  }

  /// Drives `dec.step_with` asynchronously (yielding so spawned `green_ready` tasks run) until
  /// `non_atomic_batch.entries.len() >= target` or `dec` finishes.
  async fn stage_entries_awaited(
    push: &mut ReceivePack<Unpresented>,
    dec: &mut DecidingPush,
    target: usize,
  ) {
    loop {
      let done = tests::on_state(|state| {
        dec.non_atomic_batch.entries.len() >= target || step_deciding_once(state, push, dec)
      });
      if done {
        return;
      }
      slates_rt::futures::yield_now().await;
    }
  }

  /// W12-C R2 P3 #1 (and W10-C R8 P3): when `ServerJudge::ready` flushes a prior staged batch
  /// (at `effective_limit() == 1` or before a `must_commit_non_atomic_sync` default-branch
  /// command), it must yield immediately (`return false`) so at most ONE `push_sealed` commits
  /// per shard step.
  #[test]
  fn t_non_atomic_limit_one_single_flush_per_step() {
    tests::on_stored_shard_awaited(
      ["w12c-limit-one", "w12c-sync-yield"],
      |[repo, repo_sync]| async move {
        let ChainFixture {
          objects, commits, ..
        } = build_chain_with_tags(2);
        let c0_hex = commits[0].to_string();
        let c1_hex = commits[1].to_string();
        let seed = build_request(
          &[("", c0_hex.as_str(), b"refs/heads/main")],
          &pack_of(&objects),
        );
        assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));

        // (a) effective_limit() == 1: ready(t2) flushes t1 and yields cleanly before staging t2.
        let req = build_request(
          &[
            ("", c0_hex.as_str(), b"refs/tags/t1"),
            ("", c0_hex.as_str(), b"refs/tags/t2"),
          ],
          &empty_pack(),
        );
        let (mut push, mut dec) = enter_deciding(repo, &req).await;
        dec.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
        dec.non_atomic_batch.batch_limit = 2;
        stage_entries_awaited(&mut push, &mut dec, 1).await;
        assert!(tests::on_state(
          |state| bound(state, repo, b"refs/tags/t1").is_none()
        ));
        dec.non_atomic_batch.batch_limit = 1;
        loop {
          let bound_now = tests::on_state(|state| {
            step_deciding_once(state, &mut push, &mut dec);
            bound(state, repo, b"refs/tags/t1").is_some()
          });
          if bound_now {
            break;
          }
          slates_rt::futures::yield_now().await;
        }
        let (after_flush_entries, t2_bound_immediately, rec) = tests::on_state(|state| {
          let entries_after = dec.non_atomic_batch.entries.len();
          let t2_now = bound(state, repo, b"refs/tags/t2").is_some();
          let rec = finish_deciding(state, push, dec);
          (entries_after, t2_now, rec)
        });
        assert!(all_ok(&rec), "both t1 and t2 must commit ok");
        assert_eq!(
          after_flush_entries, 0,
          "ready(t2) must yield immediately after flushing t1 without staging t2 in the same step"
        );
        assert!(
          !t2_bound_immediately,
          "t2 must NOT flush in the same step when effective_limit() == 1"
        );

        // (b) ready() -> must_commit_non_atomic_sync (default branch birth after staged tag):
        // seed objects on a non-default tag so refs/heads/main is still unborn, then verify
        // flushing s1 in ready(main) yields before committing refs/heads/main (no double push_sealed).
        let seed_sync = build_request(
          &[("", c0_hex.as_str(), b"refs/tags/seed")],
          &pack_of(&objects),
        );
        assert!(all_ok(&tests::pushed_awaited(repo_sync, &seed_sync).await));
        let sync_req = build_request(
          &[
            ("", c0_hex.as_str(), b"refs/tags/s1"),
            ("", c1_hex.as_str(), b"refs/heads/main"),
          ],
          &empty_pack(),
        );
        let (mut push_s, mut dec_s) = enter_deciding(repo_sync, &sync_req).await;
        dec_s.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
        dec_s.non_atomic_batch.batch_limit = 4;
        stage_entries_awaited(&mut push_s, &mut dec_s, 1).await;
        loop {
          let stop = tests::on_state(|state| {
            let done = step_deciding_once(state, &mut push_s, &mut dec_s);
            done || bound(state, repo_sync, b"refs/tags/s1").is_some()
          });
          if stop {
            break;
          }
          slates_rt::futures::yield_now().await;
        }
        let (s1_bound_now, main_moved_in_same_step, rec_s) = tests::on_state(|state| {
          let s1_now = bound(state, repo_sync, b"refs/tags/s1").is_some();
          let main_head = bound(state, repo_sync, b"refs/heads/main").and_then(|g| {
            git_head(
              state.vcs_stores.git_ref(repo_sync).expect("git"),
              green_key(g),
            )
          });
          let rec = finish_deciding(state, push_s, dec_s);
          (s1_now, main_head == Some(commits[1]), rec)
        });
        assert!(all_ok(&rec_s), "s1 and refs/heads/main must both commit ok");
        assert!(s1_bound_now, "s1 must have flushed before yield");
        assert!(
          !main_moved_in_same_step,
          "ready() flushing s1 before default-branch sync commit must yield (never double push_sealed)"
        );
      },
    );
  }

  /// W13.2-E2a review R1, P3: [`enter_deciding`] takes a push that brings a pack as far as one that brings none. Do:
  /// enter the decision of a push making a tag of a commit it brings; then decide it. Expect: no tag when it is
  /// entered, and its names and pack landed, so the tag is made and answered `ok`. Red before: entered with its
  /// homing only asked for and no edge to carry it, and refused at its append, nothing landed.
  #[test]
  fn t_a_push_that_brings_a_pack_enters_its_decision_landed_and_unjudged() {
    tests::on_stored_shard_awaited(["w13-2-e2a-entered"], |[repo]| async move {
      let (commit, objects) = make_commit("entered", None);
      let req = build_request(
        &[("", commit.to_string().as_str(), b"refs/tags/entered")],
        &pack_of(&objects),
      );
      let made = |state: &mut ShardState| bound(state, repo, b"refs/tags/entered").is_some();
      let (mut push, mut dec) = enter_deciding(repo, &req).await;
      assert!(!tests::on_state(made), "entered unjudged");
      stage_entries_awaited(&mut push, &mut dec, 1).await;
      let received = tests::on_state(|state| finish_deciding(state, push, dec));
      assert!(all_ok(&received), "{:?}", received.outcomes);
      assert!(tests::on_state(made));
    });
  }

  /// W12-C: (a) >= 100 distinct-commit tags + duplicate lightweight/annotated tags on an empty
  /// repo (pack-bearing -> `GitReplay`) AND (b) >= 50 tags referencing existing commits
  /// (pack-less -> `replay_push`) batch with `intra_batch_bases_hit > 0` and replay identically
  /// across chains, heads, bases, and derived `D(k)` / `reached` sets.
  #[test]
  fn t_intra_batch_tag_bases_replay_identically_pack_and_packless() {
    tests::on_stored_shard_awaited(["w12c-replay-parity"], |[repo]| async move {
      let ChainFixture {
        objects,
        commits,
        tags: ann_tags,
      } = build_chain_with_tags(105);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let ann_hexes: Vec<(usize, String)> = ann_tags
        .iter()
        .map(|&(idx, id)| (idx, id.to_string()))
        .collect();
      let mut ref_names: Vec<Vec<u8>> = Vec::new();
      let mut cmd_targets: Vec<usize> = Vec::new();
      for idx in 0..105usize {
        ref_names.push(format!("refs/tags/t-{idx:03}").into_bytes());
        cmd_targets.push(idx);
      }
      for dup in 0..5usize {
        ref_names.push(format!("refs/tags/dup-lw-{dup}").into_bytes());
        cmd_targets.push(dup * 10);
      }
      let mut cmds: Vec<(&str, &str, &[u8])> = Vec::new();
      cmds.push(("", hexes[0].as_str(), b"refs/heads/main"));
      for (name, &cidx) in ref_names.iter().zip(&cmd_targets) {
        cmds.push(("", hexes[cidx].as_str(), name.as_slice()));
      }
      let ann_names: Vec<Vec<u8>> = ann_hexes
        .iter()
        .take(5)
        .map(|(idx, _)| format!("refs/tags/dup-ann-{idx}").into_bytes())
        .collect();
      for ((_, hex), name) in ann_hexes.iter().take(5).zip(&ann_names) {
        cmds.push(("", hex.as_str(), name.as_slice()));
      }
      let before = tests::on_state(|state| {
        (
          state
            .refusals
            .get(NON_ATOMIC_BATCH_COMMITS)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(NON_ATOMIC_BATCH_REFS)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(crate::vcs_store::INTRA_BATCH_BASES_HIT)
            .copied()
            .unwrap_or(0),
        )
      });
      let pack_req = build_request(&cmds, &pack_of(&objects));
      assert!(all_ok(&tests::pushed_awaited(repo, &pack_req).await));

      // Part (b): 55 pack-less tags referencing existing commits across distinct & duplicate targets.
      let pl_names: Vec<Vec<u8>> = (0..55usize)
        .map(|idx| format!("refs/tags/pl-{idx:03}").into_bytes())
        .collect();
      let pl_cmds: Vec<(&str, &str, &[u8])> = pl_names
        .iter()
        .enumerate()
        .map(|(idx, name)| ("", hexes[idx % 50].as_str(), name.as_slice()))
        .collect();
      let packless_req = build_request(&pl_cmds, &empty_pack());
      assert!(all_ok(&tests::pushed_awaited(repo, &packless_req).await));

      let (
        delta_commits,
        delta_refs,
        delta_intra,
        repo_intra,
        log_kinds,
        live_snap,
        rebuilt_snap,
        replay_searched,
      ) = tests::on_state(|state| {
        let dc = state
          .refusals
          .get(NON_ATOMIC_BATCH_COMMITS)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before.0);
        let dr = state
          .refusals
          .get(NON_ATOMIC_BATCH_REFS)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before.1);
        let di = state
          .refusals
          .get(crate::vcs_store::INTRA_BATCH_BASES_HIT)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before.2);
        let ri = state
          .vcs_stores
          .git_ref(repo)
          .expect("git")
          .1
          .repository
          .counters()
          .intra_batch_bases_hit;
        let kinds = count_log_record_kinds(state, repo);
        let live = snapshot_repo_store(state, repo);
        assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo));
        rebuild_from_durable_log(state, repo);
        let searched = state
          .vcs_stores
          .git_ref(repo)
          .expect("git")
          .1
          .repository
          .counters()
          .base_searched;
        let rebuilt = snapshot_repo_store(state, repo);
        assert_no_dangling_or_placeholder_bases(&rebuilt, unheld_key(repo));
        (dc, dr, di, ri, kinds, live, rebuilt, searched)
      });
      assert!(
        delta_commits > 0 && delta_refs >= 20,
        "distinct-commit tags must batch in NonAtomicBatch (got commits={delta_commits}, refs={delta_refs})"
      );
      assert!(
        delta_intra > 0 && repo_intra > 0,
        "intra_batch_bases_hit must move (shard={delta_intra}, repo={repo_intra})"
      );
      assert!(
        log_kinds.0 >= 1 && log_kinds.1 >= 1,
        "durable log must exercise BOTH pack-bearing (GitReplay) and pack-less (replay_push) records: {log_kinds:?}"
      );
      assert_eq!(
        replay_searched, 0,
        "replay must skip redundant Phase::Base history walks via recorded bases"
      );
      assert_eq!(
        rebuilt_snap, live_snap,
        "warm-restart rebuild across GitReplay + replay_push must match live chains/bases/D(k)/reached byte-for-byte"
      );
    });
  }

  /// W12-C: (a) partial batch eviction in `partition_staged_batch` AND (b) batch refusal +
  /// `restore_uncommitted_prepared` + `commit_non_atomic_fallback` split must commit all valid
  /// surviving tags with zero `unheld_key` or evicted/retired base leaks, and replay identically.
  #[test]
  fn t_partial_batch_eviction_and_fallback_never_leak_unheld_key() {
    tests::on_stored_shard_awaited(
      ["w12c-evict", "w12c-fallback"],
      |[repo_a, repo_b]| async move {
        let ChainFixture {
          objects, commits, ..
        } = build_chain_with_tags(6);
        let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
        let seed = build_request(
          &[("", hexes[0].as_str(), b"refs/heads/main")],
          &pack_of(&objects),
        );
        assert!(all_ok(&tests::pushed_awaited(repo_a, &seed).await));
        assert!(all_ok(&tests::pushed_awaited(repo_b, &seed).await));

        // (a) Partial batch eviction: stage 5 distinct-commit tags [e1..e5], then concurrently bind
        // refs/tags/e1 and refs/tags/e3 via another push so partition_staged_batch evicts them!
        let req_a = build_request(
          &[
            ("", hexes[1].as_str(), b"refs/tags/e1"),
            ("", hexes[2].as_str(), b"refs/tags/e2"),
            ("", hexes[3].as_str(), b"refs/tags/e3"),
            ("", hexes[4].as_str(), b"refs/tags/e4"),
            ("", hexes[5].as_str(), b"refs/tags/e5"),
          ],
          &empty_pack(),
        );
        let (mut push_a, mut dec_a) = enter_deciding(repo_a, &req_a).await;
        dec_a.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
        dec_a.non_atomic_batch.batch_limit = 10;
        stage_entries_awaited(&mut push_a, &mut dec_a, 5).await;
        assert_eq!(
          dec_a.non_atomic_batch.entries.len(),
          5,
          "all 5 tags staged before race"
        );
        let race_req = build_request(
          &[
            ("", hexes[0].as_str(), b"refs/tags/e1"),
            ("", hexes[0].as_str(), b"refs/tags/e3"),
          ],
          &empty_pack(),
        );
        assert!(all_ok(&tests::pushed_awaited(repo_a, &race_req).await));
        let (rec_a, live_a, rebuilt_a) = tests::on_state(|state| {
          let rec = finish_deciding(state, push_a, dec_a);
          let live = snapshot_repo_store(state, repo_a);
          assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo_a));
          rebuild_from_durable_log(state, repo_a);
          let rebuilt = snapshot_repo_store(state, repo_a);
          assert_no_dangling_or_placeholder_bases(&rebuilt, unheld_key(repo_a));
          (rec, live, rebuilt)
        });
        assert!(matches!(rec_a.outcomes[0], Outcome::Ng(_)), "e1 evicted");
        assert!(matches!(rec_a.outcomes[1], Outcome::Ok(_)), "e2 survived");
        assert!(matches!(rec_a.outcomes[2], Outcome::Ng(_)), "e3 evicted");
        assert!(matches!(rec_a.outcomes[3], Outcome::Ok(_)), "e4 survived");
        assert!(matches!(rec_a.outcomes[4], Outcome::Ok(_)), "e5 survived");
        assert_eq!(rebuilt_a, live_a, "evicted batch must replay identically");

        // (b) Fallback split: stage 4 distinct-commit tags [f1..f4], sabotage f2's version so
        // push_sealed_in_place refuses the batch, forcing restore_uncommitted_prepared + fallback!
        let req_b = build_request(
          &[
            ("", hexes[1].as_str(), b"refs/tags/f1"),
            ("", hexes[2].as_str(), b"refs/tags/f2"),
            ("", hexes[3].as_str(), b"refs/tags/f3"),
            ("", hexes[4].as_str(), b"refs/tags/f4"),
          ],
          &empty_pack(),
        );
        let (mut push_b, mut dec_b) = enter_deciding(repo_b, &req_b).await;
        dec_b.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
        dec_b.non_atomic_batch.batch_limit = 10;
        stage_entries_awaited(&mut push_b, &mut dec_b, 4).await;
        assert_eq!(
          dec_b.non_atomic_batch.entries.len(),
          4,
          "all 4 tags staged before sabotage"
        );
        let (rec_b, live_b, rebuilt_b, fallbacks, committed_hits, sync_readmits) =
          tests::on_state(|state| {
            let before_fb = state
              .refusals
              .get(NON_ATOMIC_BATCH_FALLBACKS)
              .copied()
              .unwrap_or(0);
            let before_cs = state
              .refusals
              .get(crate::vcs_store::COMMITTED_SLOT_HITS)
              .copied()
              .unwrap_or(0);
            let before_sr = state
              .refusals
              .get(crate::vcs_store::SYNC_READMITS)
              .copied()
              .unwrap_or(0);
            if let Some(bad) = dec_b.non_atomic_batch.entries.get_mut(1)
              && let BranchChange::CreateDeferred { version, .. } = &mut bad.planned.0
            {
              *version = u64::MAX;
            }
            let rec = finish_deciding(state, push_b, dec_b);
            let fb = state
              .refusals
              .get(NON_ATOMIC_BATCH_FALLBACKS)
              .copied()
              .unwrap_or(0)
              .saturating_sub(before_fb);
            let cs = state
              .refusals
              .get(crate::vcs_store::COMMITTED_SLOT_HITS)
              .copied()
              .unwrap_or(0)
              .saturating_sub(before_cs);
            let sr = state
              .refusals
              .get(crate::vcs_store::SYNC_READMITS)
              .copied()
              .unwrap_or(0)
              .saturating_sub(before_sr);
            let live = snapshot_repo_store(state, repo_b);
            assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo_b));
            rebuild_from_durable_log(state, repo_b);
            let rebuilt = snapshot_repo_store(state, repo_b);
            assert_no_dangling_or_placeholder_bases(&rebuilt, unheld_key(repo_b));
            (rec, live, rebuilt, fb, cs, sr)
          });
        assert!(fallbacks >= 1, "fallback counter must move");
        assert!(
          committed_hits >= 1,
          "f4 must resolve Pending(slot_f3) via committed_slots in O(1) after f3 commits (got {committed_hits})"
        );
        assert_eq!(
          sync_readmits, 1,
          "only f3 (whose Pending(slot_f2) failed) may re-admit synchronously in fallback"
        );
        assert!(matches!(rec_b.outcomes[0], Outcome::Ok(_)), "f1 survived");
        assert!(matches!(rec_b.outcomes[1], Outcome::Ng(_)), "f2 refused");
        assert!(matches!(rec_b.outcomes[2], Outcome::Ok(_)), "f3 survived");
        assert!(matches!(rec_b.outcomes[3], Outcome::Ok(_)), "f4 survived");
        assert_eq!(
          rebuilt_b, live_b,
          "fallback-split batch must replay identically"
        );
      },
    );
  }

  /// Helper reading a shard counter cleanly.
  fn shard_counter(state: &ShardState, name: &str) -> u64 {
    state.refusals.get(name).copied().unwrap_or(0)
  }

  /// Wave 12-C R1 P3(a): `refs/heads/main` at tip (`commits[104]`) ranked after 104 staged
  /// distinct-commit tags must incur ZERO synchronous `admit_with_staged` re-walks in `push_sealed`
  /// AND replay byte-for-byte with `bases_found` parity; additionally a mid-append
  /// `needs_flush_for_planned` flush must resolve cross-flush `Pending(slot)` via
  /// `committed_slots` in O(1) (`COMMITTED_SLOT_HITS >= 1`, `SYNC_READMITS == 0`).
  #[test]
  fn t_default_branch_at_tip_and_cross_flush_planned_zero_sync_readmits() {
    tests::on_stored_shard_awaited(
      ["w12c-main-tip", "w12c-planned-flush"],
      |[repo_tip, repo_pf]| async move {
        let ChainFixture {
          objects, commits, ..
        } = build_chain_with_tags(105);
        let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
        let tag_names: Vec<Vec<u8>> = (0..104usize)
          .map(|idx| format!("refs/tags/tip-t-{idx:03}").into_bytes())
          .collect();
        let mut cmds: Vec<(&str, &str, &[u8])> = tag_names
          .iter()
          .enumerate()
          .map(|(idx, name)| ("", hexes[idx].as_str(), name.as_slice()))
          .collect();
        // Tip commit `commits[104]` has highest generation -> ranked AFTER all 104 tags.
        cmds.push(("", hexes[104].as_str(), b"refs/heads/main"));

        let before = tests::on_state(|state| {
          (
            shard_counter(state, crate::vcs_store::SYNC_READMITS),
            shard_counter(state, NON_ATOMIC_BATCH_COMMITS),
            shard_counter(state, crate::vcs_store::INTRA_BATCH_BASES_HIT),
          )
        });
        let req = build_request(&cmds, &pack_of(&objects));
        assert!(all_ok(&tests::pushed_awaited(repo_tip, &req).await));
        let (sync_readmits, batch_commits, intra_hits, live, rebuilt, replay_bases) =
          tests::on_state(|state| {
            let sr = shard_counter(state, crate::vcs_store::SYNC_READMITS).saturating_sub(before.0);
            let bc = shard_counter(state, NON_ATOMIC_BATCH_COMMITS).saturating_sub(before.1);
            let ih = shard_counter(state, crate::vcs_store::INTRA_BATCH_BASES_HIT)
              .saturating_sub(before.2);
            let live = snapshot_repo_store(state, repo_tip);
            assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo_tip));
            rebuild_from_durable_log(state, repo_tip);
            let bases = state
              .vcs_stores
              .git_ref(repo_tip)
              .expect("git")
              .1
              .repository
              .counters()
              .bases_found;
            let rebuilt = snapshot_repo_store(state, repo_tip);
            (sr, bc, ih, live, rebuilt, bases)
          });
        assert_eq!(
          sync_readmits, 0,
          "refs/heads/main at tip ranked after staged tags must trigger ZERO sync readmits"
        );
        assert!(batch_commits > 0 && intra_hits > 0);
        assert!(replay_bases > 0, "replay must count restored bases_found");
        assert_eq!(rebuilt, live);

        // Part 2: cross-flush `needs_flush_for_planned` (admission tight when staging t3):
        // `t3` is pre-admitted with Pending(slot_t2) before `needs_flush_for_planned` flushes
        // [t1, t2], then resolves Pending(slot_t2) via `committed_slots` with ZERO sync readmits.
        let seed = build_request(
          &[("", hexes[0].as_str(), b"refs/heads/main")],
          &pack_of(&objects),
        );
        assert!(all_ok(&tests::pushed_awaited(repo_pf, &seed).await));
        let pf_req = build_request(
          &[
            ("", hexes[1].as_str(), b"refs/tags/pf1"),
            ("", hexes[2].as_str(), b"refs/tags/pf2"),
            ("", hexes[3].as_str(), b"refs/tags/pf3"),
          ],
          &empty_pack(),
        );
        let (mut push_pf, mut dec_pf) = enter_deciding(repo_pf, &pf_req).await;
        dec_pf.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
        dec_pf.non_atomic_batch.batch_limit = 10;
        stage_entries_awaited(&mut push_pf, &mut dec_pf, 2).await;
        let tight = push_pf
          .admission
          .hold(push_pf.admission.left())
          .expect("hold remaining room");
        let (before_cs, before_sr) = tests::on_state(|state| {
          (
            shard_counter(state, crate::vcs_store::COMMITTED_SLOT_HITS),
            shard_counter(state, crate::vcs_store::SYNC_READMITS),
          )
        });
        loop {
          let flushed_first = tests::on_state(|state| {
            step_deciding_once(state, &mut push_pf, &mut dec_pf);
            bound(state, repo_pf, b"refs/tags/pf1").is_some()
          });
          if flushed_first {
            break;
          }
          slates_rt::futures::yield_now().await;
        }
        push_pf.admission.release(tight);
        let (rec_pf, cs_delta, sr_delta) = tests::on_state(|state| {
          let rec = finish_deciding(state, push_pf, dec_pf);
          let cs =
            shard_counter(state, crate::vcs_store::COMMITTED_SLOT_HITS).saturating_sub(before_cs);
          let sr = shard_counter(state, crate::vcs_store::SYNC_READMITS).saturating_sub(before_sr);
          (rec, cs, sr)
        });
        assert!(all_ok(&rec_pf));
        assert!(
          cs_delta >= 1,
          "cross-flush Pending(slot) must hit committed_slots in O(1) (got {cs_delta})"
        );
        assert_eq!(
          sr_delta, 0,
          "cross-flush needs_flush_for_planned must trigger ZERO sync readmits"
        );
      },
    );
  }

  /// Wave 12-C R1 P3(b): 3+ distinct-commit tags starting at `effective_limit() == 1` must
  /// complete with ZERO synchronous `admit_with_staged` re-walks and recover `batch_limit > 1`
  /// on fast flush timing so subsequent distinct-commit tags batch together.
  #[test]
  fn t_effective_limit_one_distinct_tags_zero_sync_readmits_and_recovers() {
    tests::on_stored_shard_awaited(["w12c-lim1-distinct"], |[repo]| async move {
      let ChainFixture {
        objects, commits, ..
      } = build_chain_with_tags(6);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let seed = build_request(
        &[("", hexes[0].as_str(), b"refs/heads/main")],
        &pack_of(&objects),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));

      let req = build_request(
        &[
          ("", hexes[1].as_str(), b"refs/tags/l1"),
          ("", hexes[2].as_str(), b"refs/tags/l2"),
          ("", hexes[3].as_str(), b"refs/tags/l3"),
          ("", hexes[4].as_str(), b"refs/tags/l4"),
          ("", hexes[5].as_str(), b"refs/tags/l5"),
        ],
        &empty_pack(),
      );
      let (mut push, mut dec) = enter_deciding(repo, &req).await;
      dec.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
      dec.non_atomic_batch.batch_limit = 1;
      assert_eq!(dec.non_atomic_batch.effective_limit(), 1);
      let (before_sr, before_bc, before_ih) = tests::on_state(|state| {
        (
          shard_counter(state, crate::vcs_store::SYNC_READMITS),
          shard_counter(state, NON_ATOMIC_BATCH_COMMITS),
          shard_counter(state, crate::vcs_store::INTRA_BATCH_BASES_HIT),
        )
      });
      // Commit first 3 distinct-commit tags under `effective_limit() == 1`.
      loop {
        let l3_committed = tests::on_state(|state| {
          step_deciding_once(state, &mut push, &mut dec);
          bound(state, repo, b"refs/tags/l3").is_some()
        });
        if l3_committed {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      // Verify deterministic `batch_limit == 1` recovery on a fast flush (hardware/load-agnostic).
      dec.non_atomic_batch.batch_limit = 1;
      dec.non_atomic_batch.ema_ns_per_ref = 0;
      dec.non_atomic_batch.record_commit_timing(1, 50_000);
      let recovered_limit = dec.non_atomic_batch.effective_limit();
      assert!(
        recovered_limit >= 2,
        "batch_limit == 1 must recover on fast flush timing (got {recovered_limit})"
      );
      let (rec, sr_delta, bc_delta, ih_delta, live, rebuilt) = tests::on_state(|state| {
        let rec = finish_deciding(state, push, dec);
        let sr = shard_counter(state, crate::vcs_store::SYNC_READMITS).saturating_sub(before_sr);
        let bc = shard_counter(state, NON_ATOMIC_BATCH_COMMITS).saturating_sub(before_bc);
        let ih =
          shard_counter(state, crate::vcs_store::INTRA_BATCH_BASES_HIT).saturating_sub(before_ih);
        let live = snapshot_repo_store(state, repo);
        assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo));
        rebuild_from_durable_log(state, repo);
        let rebuilt = snapshot_repo_store(state, repo);
        (rec, sr, bc, ih, live, rebuilt)
      });
      assert!(all_ok(&rec));
      assert_eq!(
        sr_delta, 0,
        "distinct-commit tags at effective_limit() == 1 must incur ZERO sync readmits"
      );
      assert!(
        bc_delta >= 1 && ih_delta >= 1,
        "post-recovery tags l4+l5 must batch with intra-batch base hit (commits={bc_delta}, hits={ih_delta})"
      );
      assert_eq!(rebuilt, live);
    });
  }

  /// Verifies `judge` decline (creating an already-existing ref) and `append` decline (overlong
  /// ref name) both free `SealedPush::prepared_by_slot` immediately.
  async fn assert_judge_and_append_declines_free_slots(repo: RepositoryId, hexes: &[String]) {
    let long_tag = format!("refs/tags/{}", "a".repeat(crate::verbs::longest_name()));
    let decl_req = build_request(
      &[
        ("", hexes[1].as_str(), b"refs/heads/main"),
        ("", hexes[2].as_str(), long_tag.as_bytes()),
      ],
      &empty_pack(),
    );
    let (mut push_d, mut dec_d) = enter_deciding(repo, &decl_req).await;
    loop {
      let (done, prep_len) = tests::on_state(|state| {
        let done = step_deciding_once(state, &mut push_d, &mut dec_d);
        (done, dec_d.sealed.prepared_by_slot_len())
      });
      if done {
        assert_eq!(
          prep_len, 0,
          "judge and append declines must free prepared_by_slot immediately"
        );
        break;
      }
      slates_rt::futures::yield_now().await;
    }
    let rec_d = tests::on_state(|state| finish_deciding(state, push_d, dec_d));
    assert!(matches!(rec_d.outcomes[0], Outcome::Ng(_)));
    assert!(matches!(rec_d.outcomes[1], Outcome::Ng(_)));
  }

  /// Verifies permanent solo refusal in `commit_staged_non_atomic` (`surviving.len() == 1`) frees
  /// `SealedPush::prepared_by_slot` immediately without restoring dead moves.
  async fn assert_solo_refusal_frees_slots(repo: RepositoryId, hexes: &[String]) {
    let solo_req = build_request(
      &[("", hexes[1].as_str(), b"refs/tags/solo-bad")],
      &empty_pack(),
    );
    let (mut push_s, mut dec_s) = enter_deciding(repo, &solo_req).await;
    dec_s.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
    dec_s.non_atomic_batch.batch_limit = 4;
    stage_entries_awaited(&mut push_s, &mut dec_s, 1).await;
    assert_eq!(dec_s.sealed.prepared_by_slot_len(), 1);
    let rec_s = tests::on_state(|state| {
      if let Some(bad) = dec_s.non_atomic_batch.entries.get_mut(0)
        && let BranchChange::CreateDeferred { version, .. } = &mut bad.planned.0
      {
        *version = u64::MAX;
      }
      finish_deciding(state, push_s, dec_s)
    });
    assert!(matches!(rec_s.outcomes[0], Outcome::Ng(_)));
  }

  /// Verifies `partition_staged_batch` eviction frees evicted slots immediately while committing
  /// surviving siblings.
  async fn assert_eviction_frees_slots(repo: RepositoryId, hexes: &[String]) {
    let ev_req = build_request(
      &[
        ("", hexes[1].as_str(), b"refs/tags/ev-gone"),
        ("", hexes[2].as_str(), b"refs/tags/ev-keep"),
      ],
      &empty_pack(),
    );
    let (mut push_e, mut dec_e) = enter_deciding(repo, &ev_req).await;
    dec_e.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
    dec_e.non_atomic_batch.batch_limit = 4;
    stage_entries_awaited(&mut push_e, &mut dec_e, 2).await;
    assert_eq!(dec_e.sealed.prepared_by_slot_len(), 2);
    let race = build_request(
      &[("", hexes[0].as_str(), b"refs/tags/ev-gone")],
      &empty_pack(),
    );
    assert!(all_ok(&tests::pushed_awaited(repo, &race).await));
    let rec_e = tests::on_state(|state| finish_deciding(state, push_e, dec_e));
    assert!(matches!(rec_e.outcomes[0], Outcome::Ng(_)));
    assert!(matches!(rec_e.outcomes[1], Outcome::Ok(_)));
  }

  /// Wave 12-C R1 P3(c): declined, evicted, solo-refused, and atomic commands must free
  /// `SealedPush::prepared_by_slot` immediately (count returns to 0) with zero sync readmits on
  /// atomic pushes.
  #[test]
  fn t_declined_and_evicted_non_atomic_commands_free_prepared_slots() {
    tests::on_stored_shard_awaited(["w12c-free-slots"], |[repo]| async move {
      let ChainFixture {
        objects, commits, ..
      } = build_chain_with_tags(5);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let seed = build_request(
        &[("", hexes[0].as_str(), b"refs/heads/main")],
        &pack_of(&objects),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));
      assert_judge_and_append_declines_free_slots(repo, &hexes).await;
      assert_solo_refusal_frees_slots(repo, &hexes).await;
      assert_eviction_frees_slots(repo, &hexes).await;

      // 4. Atomic push consumes every prepared slot in O(1) with ZERO sync readmits.
      let atomic_req = build_request_with_caps(
        &[
          ("", hexes[1].as_str(), b"refs/tags/at-1"),
          ("", hexes[2].as_str(), b"refs/tags/at-2"),
          ("", hexes[3].as_str(), b"refs/tags/at-3"),
          ("", hexes[4].as_str(), b"refs/tags/at-4"),
        ],
        ATOMIC_CAPS,
        &empty_pack(),
      );
      let before_sr =
        tests::on_state(|state| shard_counter(state, crate::vcs_store::SYNC_READMITS));
      let (push_a, dec_a) = enter_deciding(repo, &atomic_req).await;
      let (rec_a, sr_delta) = tests::on_state(|state| {
        let rec = finish_deciding(state, push_a, dec_a);
        let sr = shard_counter(state, crate::vcs_store::SYNC_READMITS).saturating_sub(before_sr);
        (rec, sr)
      });
      assert!(all_ok(&rec_a));
      assert_eq!(
        sr_delta, 0,
        "atomic push must resolve every pre-admitted move by slot with ZERO sync readmits"
      );
    });
  }

  /// Wave 12-C R2 P1 Blocker #1: when `apply_planned` fails after `vcs_store::commit` (triggering
  /// `vcs_store::rebuild`), `committed_slots` must NOT retain the rolled-back batch's slot
  /// bindings, AND even if a concurrent create reuses the rolled-back green id for an unrelated
  /// commit `c_unrelated`, subsequent `Pending(slot)` resolution must refuse to bind to
  /// `c_unrelated` and warm-restart `rebuild_from_durable_log` must match live state byte-for-byte.
  #[test]
  fn t_p1_rolled_back_commit_never_populates_committed_slots_or_binds_unrelated_head() {
    tests::on_stored_shard_awaited(["w12c-p1-rollback"], |[repo]| async move {
      let ChainFixture {
        mut objects,
        commits,
        ..
      } = build_chain_with_tags(3);
      let (unrelated, unrelated_objs) = make_commit("unrelated-root", None);
      objects.extend(unrelated_objs);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let unrelated_hex = unrelated.to_string();

      let seed = build_request(
        &[("", hexes[0].as_str(), b"refs/heads/main")],
        &pack_of(&objects),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));

      // Push 1: stage t1 (commits[1]), tighten admission so stepping t2 pre-admits t2 with
      // Pending(slot_t1) and triggers needs_flush_for_planned on [t1]. Inject BeforeAppend so
      // vcs_store::commit succeeds then apply_planned fails and calls vcs_store::rebuild!
      let req = build_request(
        &[
          ("", hexes[1].as_str(), b"refs/tags/rb-t1"),
          ("", hexes[2].as_str(), b"refs/tags/rb-t2"),
        ],
        &empty_pack(),
      );
      let (mut push, mut dec) = enter_deciding(repo, &req).await;
      dec.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
      dec.non_atomic_batch.batch_limit = 10;
      stage_entries_awaited(&mut push, &mut dec, 1).await;
      let tight = push
        .admission
        .hold(push.admission.left())
        .expect("hold remaining room");
      let (rebuilt_before, committed_after_rollback, rebuilt_after) = tests::on_state(|state| {
        let rb_before = shard_counter(state, crate::vcs_store::REBUILT);
        state
          .db
          .inject_publication_fault(Some(slates_db::replay::PublicationFault::BeforeAppend));
        let mut stepped = 0usize;
        while shard_counter(state, crate::vcs_store::REBUILT) == rb_before && stepped < 32 {
          step_deciding_once(state, &mut push, &mut dec);
          stepped += 1;
        }
        let rb_after = shard_counter(state, crate::vcs_store::REBUILT);
        let cs_len = dec.sealed.committed_slots_len();
        crate::vcs_store::settle_rebuild(state, repo);
        crate::vcs_store::paths::whole_build::settle(state);
        (rb_before, cs_len, rb_after)
      });
      push.admission.release(tight);
      assert!(
        rebuilt_after > rebuilt_before,
        "BeforeAppend after vcs_store::commit must trigger vcs_store::rebuild"
      );
      assert_eq!(
        committed_after_rollback, 0,
        "rolled-back commit must NOT populate SealedPush::committed_slots"
      );

      // Concurrent push creates refs/tags/unrelated pointing to unrelated root commit, reusing the
      // rolled-back green id!
      let conc = build_request(
        &[("", unrelated_hex.as_str(), b"refs/tags/unrelated")],
        &empty_pack(),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &conc).await));

      // Finish Push 1 (flushes rb-t2) and assert rb-t2 never binds to `unrelated`, and
      // rebuild_from_durable_log succeeds byte-for-byte.
      let (rec, unrelated_green, t2_green, live, rebuilt) = tests::on_state(|state| {
        let rec = finish_deciding(state, push, dec);
        let un_g = green_key(bound(state, repo, b"refs/tags/unrelated").expect("unrelated bound"));
        let t2_g = green_key(bound(state, repo, b"refs/tags/rb-t2").expect("rb-t2 bound"));
        let live = snapshot_repo_store(state, repo);
        assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo));
        rebuild_from_durable_log(state, repo);
        let rebuilt = snapshot_repo_store(state, repo);
        (rec, un_g, t2_g, live, rebuilt)
      });
      assert!(
        matches!(rec.outcomes[0], Outcome::Ng(_)),
        "rb-t1 rolled back"
      );
      assert!(matches!(rec.outcomes[1], Outcome::Ok(_)), "rb-t2 committed");
      let t2_base = live
        .get(&t2_green)
        .and_then(|snap| snap.2.first().copied().flatten());
      assert_ne!(
        t2_base.map(|(g, _)| g),
        Some(unrelated_green),
        "rb-t2 must never bind its base to unrelated commit green {unrelated_green}"
      );
      assert_eq!(
        rebuilt, live,
        "warm-restart rebuild after rollback + concurrent unrelated create must match live state"
      );
    });
  }

  /// Wave 12-C R2 P2 Blocker #2: `FUNNY_REFNAME` commands bypass `ServerJudge::judge()` in
  /// `receive/mod.rs:verdict()`; `ready()` must reject funny refnames before allocating a slot and
  /// `slot_for`/flush must discard any superseded or trailing active slot so neither
  /// `prepared_by_slot` nor `committed_slots` can ever leak.
  #[test]
  fn t_p2_funny_refname_never_leaks_prepared_or_pins_committed_slots() {
    tests::on_stored_shard_awaited(["w12c-p2-funny"], |[repo]| async move {
      let ChainFixture {
        objects, commits, ..
      } = build_chain_with_tags(3);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let seed = build_request(
        &[("", hexes[0].as_str(), b"refs/heads/main")],
        &pack_of(&objects),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));

      let req = build_request(
        &[
          ("", hexes[1].as_str(), b"refs/tags/ok0"),
          ("", hexes[2].as_str(), b"refs/tags/..bad0"),
          ("", hexes[2].as_str(), b"refs/tags/ok1"),
        ],
        &empty_pack(),
      );
      let (mut push, mut dec) = enter_deciding(repo, &req).await;
      dec.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
      dec.non_atomic_batch.batch_limit = 2;
      loop {
        let done = tests::on_state(|state| step_deciding_once(state, &mut push, &mut dec));
        if done {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      let (prep_after, cs_after, rec) = tests::on_state(|state| {
        let principal = push.principal.clone();
        let hidden = push.session.hidden().clone();
        dec.flush_non_atomic(
          state,
          (&principal, &hidden, &push.waits),
          &mut push.admission,
        );
        let prep_len = dec.sealed.prepared_by_slot_len();
        let cs_len = dec.sealed.committed_slots_len();
        let late = dec.non_atomic_batch.take_late_declined();
        dec.non_atomic_batch.release_admission(&mut push.admission);
        let mut received = dec.deciding.received();
        apply_late_declined(&mut received, late);
        dec.ahead.give_back(state);
        dec.sealed.abandon(state);
        drop(push);
        (prep_len, cs_len, received)
      });
      assert!(
        matches!(rec.outcomes[0], Outcome::Ok(_)),
        "ok0 must succeed"
      );
      assert!(
        matches!(rec.outcomes[1], Outcome::Ng(_)),
        "..bad0 must decline FUNNY_REFNAME"
      );
      assert!(
        matches!(rec.outcomes[2], Outcome::Ok(_)),
        "ok1 must succeed"
      );
      assert_eq!(
        (prep_after, cs_after),
        (0, 0),
        "FUNNY_REFNAME must leak 0 prepared_by_slot and pin 0 committed_slots (got prepared={prep_after}, committed={cs_after})"
      );
    });
  }

  /// Wave 12-C R2 P1 Blocker #1 (Defense #1): when a `committed_slots` entry points to
  /// `(base_green, 0, expected_head)` whose live `store.repository.head(content, base_green, 0)`
  /// now holds an unrelated commit `c_unrelated`, `resolve_pending_prepared_move` must refuse to
  /// reuse `(base_green, 0)` (falling back to clean sync readmit instead of binding to
  /// `c_unrelated`), and `rebuild_from_durable_log` must match live state byte-for-byte.
  #[test]
  fn t_p1_stale_committed_slot_head_mismatch_refuses_reuse_and_replays_cleanly() {
    tests::on_stored_shard_awaited(["w12c-p1-head-oid"], |[repo]| async move {
      let ChainFixture {
        mut objects,
        commits,
        ..
      } = build_chain_with_tags(3);
      let (unrelated, unrelated_objs) = make_commit("unrelated-head", None);
      objects.extend(unrelated_objs);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let unrelated_hex = unrelated.to_string();

      let seed = build_request(
        &[
          ("", hexes[0].as_str(), b"refs/heads/main"),
          ("", unrelated_hex.as_str(), b"refs/tags/unrelated"),
        ],
        &pack_of(&objects),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));

      // Stage [s1, s2] so s2's prepared move records StagedBase::Pending(slot_s1).
      let req = build_request(
        &[
          ("", hexes[1].as_str(), b"refs/tags/hm-s1"),
          ("", hexes[2].as_str(), b"refs/tags/hm-s2"),
        ],
        &empty_pack(),
      );
      let (mut push, mut dec) = enter_deciding(repo, &req).await;
      dec.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
      dec.non_atomic_batch.batch_limit = 10;
      stage_entries_awaited(&mut push, &mut dec, 2).await;
      let slot_s1 = dec.non_atomic_batch.entries[0].batch_slot;

      // Concurrently bind hm-s1 so partition_staged_batch evicts s1 (forcing s2 to consult
      // committed_slots for slot_s1).
      let race = build_request(
        &[("", hexes[0].as_str(), b"refs/tags/hm-s1")],
        &empty_pack(),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &race).await));

      let (rec, cs_hits, sr_hits, unrelated_green, s2_green, live, rebuilt) =
        tests::on_state(|state| {
          let un_g = green_key(bound(state, repo, b"refs/tags/unrelated").expect("unrelated"));
          dec
            .sealed
            .seed_committed_slot_for_test(slot_s1, (un_g, 0, commits[1]));
          let before_cs = shard_counter(state, crate::vcs_store::COMMITTED_SLOT_HITS);
          let before_sr = shard_counter(state, crate::vcs_store::SYNC_READMITS);
          let rec = finish_deciding(state, push, dec);
          let cs =
            shard_counter(state, crate::vcs_store::COMMITTED_SLOT_HITS).saturating_sub(before_cs);
          let sr = shard_counter(state, crate::vcs_store::SYNC_READMITS).saturating_sub(before_sr);
          let s2_g = green_key(bound(state, repo, b"refs/tags/hm-s2").expect("hm-s2"));
          let live = snapshot_repo_store(state, repo);
          assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo));
          rebuild_from_durable_log(state, repo);
          let rebuilt = snapshot_repo_store(state, repo);
          (rec, cs, sr, un_g, s2_g, live, rebuilt)
        });
      assert!(matches!(rec.outcomes[0], Outcome::Ng(_)), "hm-s1 evicted");
      assert!(matches!(rec.outcomes[1], Outcome::Ok(_)), "hm-s2 committed");
      assert_eq!(
        cs_hits, 0,
        "head OID mismatch must refuse committed_slots reuse"
      );
      assert!(
        sr_hits >= 1,
        "head OID mismatch must fall back cleanly to sync readmit (got {sr_hits})"
      );
      let s2_base = live
        .get(&s2_green)
        .and_then(|snap| snap.2.first().copied().flatten());
      assert_ne!(
        s2_base.map(|(g, _)| g),
        Some(unrelated_green),
        "hm-s2 must never bind to unrelated commit green {unrelated_green}"
      );
      assert_eq!(
        rebuilt, live,
        "warm-restart rebuild must match live state byte-for-byte after head-mismatch fallback"
      );
    });
  }

  /// Wave 12-C R2 P3 #2: when `resolve_pending_prepared_move` falls back to `admit_with_staged`
  /// (after an earlier slot was evicted) and the batch subsequently fails and rolls back via
  /// `restore_uncommitted_prepared`, the restored move must retain its valid fresh committed base
  /// (instead of clobbering back to dead `Pending(evicted_slot)`), so the per-ref fallback commits
  /// with ZERO second sync readmit (`SYNC_READMITS == 1`).
  #[test]
  fn t_p3_sync_readmit_fallback_rollback_preserves_fresh_committed_base() {
    tests::on_stored_shard_awaited(["w12c-p3-readmit-rb"], |[repo]| async move {
      let ChainFixture {
        objects, commits, ..
      } = build_chain_with_tags(4);
      let hexes: Vec<String> = commits.iter().map(ToString::to_string).collect();
      let seed = build_request(
        &[("", hexes[0].as_str(), b"refs/heads/main")],
        &pack_of(&objects),
      );
      assert!(all_ok(&tests::pushed_awaited(repo, &seed).await));

      let req = build_request(
        &[
          ("", hexes[1].as_str(), b"refs/tags/rb1"),
          ("", hexes[2].as_str(), b"refs/tags/rb2"),
          ("", hexes[3].as_str(), b"refs/tags/rb3"),
        ],
        &empty_pack(),
      );
      let (mut push, mut dec) = enter_deciding(repo, &req).await;
      dec.non_atomic_batch.last_kind = Some(BatchKind::CreateDeferred);
      dec.non_atomic_batch.batch_limit = 10;
      stage_entries_awaited(&mut push, &mut dec, 3).await;

      // Evict rb1 via concurrent race; sabotage rb3 so batch [rb2, rb3] runs SealedPush::admit
      // (rb2 falls back to sync readmit with a fresh committed base), then refuses and rolls back.
      let race = build_request(&[("", hexes[0].as_str(), b"refs/tags/rb1")], &empty_pack());
      assert!(all_ok(&tests::pushed_awaited(repo, &race).await));

      let (rec, sr_delta, fb_delta, live, rebuilt) = tests::on_state(|state| {
        let before_sr = shard_counter(state, crate::vcs_store::SYNC_READMITS);
        let before_fb = shard_counter(state, NON_ATOMIC_BATCH_FALLBACKS);
        if let Some(bad) = dec.non_atomic_batch.entries.get_mut(2) {
          // Unknown object id passes creates_made/judge and fails inside SealedPush::admit AFTER
          // rb2 runs resolve_pending_prepared_move -> admit_with_staged, exercising restore_prepared!
          bad.planned.1.1 = ObjectId::from_bytes(ObjectFormat::Sha1, &[0xEE; 20]);
        }
        let rec = finish_deciding(state, push, dec);
        let sr = shard_counter(state, crate::vcs_store::SYNC_READMITS).saturating_sub(before_sr);
        let fb = shard_counter(state, NON_ATOMIC_BATCH_FALLBACKS).saturating_sub(before_fb);
        let live = snapshot_repo_store(state, repo);
        assert_no_dangling_or_placeholder_bases(&live, unheld_key(repo));
        rebuild_from_durable_log(state, repo);
        let rebuilt = snapshot_repo_store(state, repo);
        (rec, sr, fb, live, rebuilt)
      });
      assert!(matches!(rec.outcomes[0], Outcome::Ng(_)), "rb1 evicted");
      assert!(matches!(rec.outcomes[1], Outcome::Ok(_)), "rb2 committed");
      assert!(matches!(rec.outcomes[2], Outcome::Ng(_)), "rb3 sabotaged");
      assert!(fb_delta >= 1, "batch fallback must run");
      assert_eq!(
        sr_delta, 0,
        "rb2's fresh committed base from failed-batch sync readmit must survive restore_prepared (0 sync readmits on solo fallback)"
      );
      assert_eq!(rebuilt, live);
    });
  }
}
