//! The merge plane's service layer (§4.16, D-27; the A-9 integration requirement; AC-6.8,
//! AC-6.13/T-6.15): what turns the pure engine of `slates-merge` into a green-volume *service*.
//! The engine decides verdicts; this module enforces the roles at every verb, starts a green's
//! chain from scratch or from a **complete immutable base** (never an implicitly live host
//! directory), pins a green attachment to a version that moves only by `advance`, serves a read
//! at a pinned version, and destroys and reports merge volumes — and, in the fleet half (the
//! `pending`/`replica` state and the record plane's hooks), places every input to a verdict before
//! a merge record names it and recomputes the verdict on every holder before it is served.
//!
//! **Roles (D-27, §4.4).** A volume created with the `Green` role is written by nothing but its
//! merge task: an edit or declaration on it, a write attachment, a snapshot, a resize refuse
//! `ReadOnlyVolume`; the chain reads and a work's creation on a non-green refuse `NotGreen`; an
//! edit, declaration, submit or rebase on a non-work refuse `NotWork`. A `Work` volume is only
//! ever a clone of a green version (its content is seeded from the green at that version and its
//! mutations are journaled as declared operations), and a store-backed verb that a merge volume
//! cannot serve (clone, land, the base operations) refuses `Unsupported` naming the verb, never
//! `NotFound` for a volume that exists. The checks read the catalog record — one lookup per verb.
//!
//! **A complete immutable base.** `CreateGreen { base }` walks the named snapshot on its volume's
//! owner shard (the verb routes there) and refuses `ConsistentBaseUnavailable` unless
//! [`slates_vfs::coverage`] says the frozen tree depends on nothing live; the origin it captures is
//! given to the engine as version 0 and recorded durably (`GreenOriginated`) so recovery re-seeds
//! it before replaying the chain. A host edit after the create changes no green version: the
//! origin's bytes are the engine's, never the disk's (tested by use).
//!
//! **Pinned attachments (§4.16 "Attachments and versions").** A read attachment of a green pins
//! the head version at attach time; `advance` re-pins to a named version or the head and names
//! exactly the paths some version in the span changed (`Green::changed_between`); a read through
//! the attachment serves the pinned version (`Green::content_at`). A pin is owner-shard state
//! keyed by the attachment id, which routes there; it is dropped with the attachment and, like
//! every attachment, does not survive a restart (§4.8: attachments are reconciled out).
//!
//! Cost: a role check is one catalog lookup; a base seed is proportional to the snapshot (bounded
//! by the chain byte budget the origin is recorded against, a memory-derived cap; cooperative
//! slicing of the seed is owed with the extent-backed green); an advance is proportional to the
//! histories touched in the span.

use std::collections::BTreeMap;

use slates_db::catalog::{
  AttachForm, AttachmentRecord, Principal, Role, VolumeId as DbVolumeId, VolumeRecord, VolumeState,
};
use slates_db::op::Op;
use slates_ipc::protocol::{GreenBase, Intent, ReadAt, Refusal, ReplyBody, SnapshotId, VolumeId};
use slates_merge::origin::Origin;
use slates_vfs::clock::Clock;
use slates_vfs::dir::Child;
use slates_vfs::ids::InodeNo;
use slates_vfs::inode::Kind;
use slates_vfs::volume::{Store, Volume};
use slates_wire::request::RequestId;

use crate::error::{refusal_of_db, refusal_of_vfs};
use crate::state::ShardState;
use crate::verbs::{
  core_snapshot, find, forbidden, refused, rights_of, to_db_snapshot, to_db_volume, wire_id,
};

/// The key a holder's replica of `object` is kept under in [`MergeShardState::replicas`] (A-908): the green's volume id,
/// the key the owner's greens use, so a replica is kept by the owner's type ([`crate::greens::Greens`]).
pub(crate) fn replica_key(object: ObjectId) -> DbVolumeId {
  DbVolumeId { bytes: object.0 }
}

/// Notes the lineage memberships a held names-log part records (A-908): each green that joined, and each that left.
/// A part of another log, or a value that is no part, changes nothing.
pub(crate) fn note_names_part(state: &mut ShardState, value: &[u8]) {
  let Some(part) = crate::state_log::record_of(value) else {
    return;
  };
  if part.log != slates_db::catalog::StateLog::Names {
    return;
  }
  for change in part.changes {
    match change {
      slates_db::catalog::LoggedChange::Joined { member } => {
        state.merge.memberships.insert(member.green, member);
      }
      slates_db::catalog::LoggedChange::Left { green } => {
        state.merge.memberships.remove(&green);
      }
      _ => {}
    }
  }
}

/// Notes the lineage memberships every part of names-log `register` held here records, in the log's order (A-927 part
/// 2): a part a takeover adopted into the acceptor, or any held without [`note_names_part`], is seen. Bounded by the
/// log's parts held here.
pub(crate) fn note_names_register(state: &mut ShardState, register: ObjectId) {
  let parts: Vec<Vec<u8>> = state
    .holder_records
    .get(&register)
    .map(|acceptor| acceptor.values(register).map(<[u8]>::to_vec).collect())
    .unwrap_or_default();
  for part in parts {
    note_names_part(state, &part);
  }
}

/// `green`'s membership of its repository's lineage as this holder's names logs record it (A-908), read from every
/// names-log part held here the first time after a start ([`MergeShardState::memberships_built`]). `None` for a green
/// no names log held here names.
pub(crate) fn membership(
  state: &mut ShardState,
  green: DbVolumeId,
) -> Option<slates_db::catalog::MemberRecord> {
  if !state.merge.memberships_built {
    let parts: Vec<Vec<u8>> = state
      .holder_records
      .iter()
      .filter(|(object, _)| {
        object.class()
          == slates_db::register::RegisterClass::State(slates_db::catalog::StateLog::Names)
      })
      .flat_map(|(object, acceptor)| {
        acceptor
          .values(*object)
          .map(<[u8]>::to_vec)
          .collect::<Vec<_>>()
      })
      .collect();
    for part in parts {
      note_names_part(state, &part);
    }
    state.merge.memberships_built = true;
  }
  state.merge.memberships.get(&green).cloned()
}

/// The merge plane's per-shard state (§4.16): one field on [`ShardState`], so the join with the
/// rest of the daemon is a single line there and a single line at init.
#[derive(Default)]
pub struct MergeShardState {
  /// On the control shard: the coordinator periods run so far (`crate::fleet`'s coordinator counts one a period). On
  /// an owner shard: the period of the record plane's latest pass over it, which a version enqueued here is stamped
  /// with (`PendingMergeRecord::first_period`).
  pub coordinator_period: u64,
  /// On an owner shard: when the record plane's latest pass over it began, on the shard's clock, and the time between its
  /// last two: the plane's live pace, which a push's barrier window follows (`crate::state_log::barrier_window_ns`).
  pub pass_at_ns: u64,
  /// The time between the record plane's last two passes over this shard; 0 before two were seen.
  pub pass_ns: u64,
  /// The version each green attachment pins, by attachment id (§4.16 "Attachments and versions").
  pub attachments: BTreeMap<u64, PinnedAttachment>,
  /// The merge records this owner shard still owes its candidate holders, by green then version
  /// (§4.16 "Commit"): each waits for its inputs to place, then ships in order. Bounded by the
  /// chain (one entry per committed version not yet held everywhere; empty at `f = 0`).
  pub pending: BTreeMap<ObjectId, PendingGreen>,
  /// The highest version of each owned green whose merge record placed at `f + 1` (`await placed`
  /// answers from it; at `f = 0` every appended version).
  pub placed: BTreeMap<ObjectId, u64>,
  /// The holders that acknowledged the version `placed` names, per owned green: whether this owner may report
  /// its neighbourhood change placed reads them (§4.8 "the newest committed record is held by f+1 of the new
  /// candidates"; [`greens_placed_on_current_cohort`]). Bounded by the owned greens, dropped with the green.
  pub placed_holders: BTreeMap<ObjectId, (u64, Vec<HostId>)>,
  /// This holder's replica of each green it backs (§4.16 "Apply on holders"): the engine the
  /// holder recomputes every version into before accepting the record that names it. Empty on a
  /// laptop (no records arrive).
  pub replicas: crate::greens::Greens,
  /// This holder's durable checkpoint of each green it backs (A-404): its replica's state at the newest committed
  /// version a record named, kept as a held piece (`content_holder`), so a rebuild after a restart starts there.
  /// Bounded by the greens it backs, one each, dropped with the green.
  pub(crate) checkpoints: BTreeMap<ObjectId, HeldCheckpoint>,
  /// The greens whose held checkpoint changed since the last committed publication (A-404): what the next delta carries.
  pub(crate) checkpoints_changed: BTreeSet<ObjectId>,
  /// The greens this holder refused for good after a recomputation mismatch (fatal-and-loud).
  pub refused: BTreeSet<ObjectId>,
  /// Each green whose latest merge record this holder did not accept, with its version and the reason's counter
  /// (`note_unaccepted`): what is logged once a reason. Bounded by the greens with a record not accepted here; one goes
  /// once its record is accepted.
  pub(crate) unaccepted: BTreeMap<ObjectId, (u64, &'static str)>,
  /// On a holder: each green's membership of its repository's lineage, as the names-log parts this node holds record it
  /// (A-908; `LoggedChange::Joined`, removed at `Left`): how a holder makes a member's replica as the owner makes the
  /// member, a root founding its lineage, a branch branched from its source. One entry a member of a names log held here.
  pub(crate) memberships: BTreeMap<DbVolumeId, slates_db::catalog::MemberRecord>,
  /// Whether [`MergeShardState::memberships`] was read from every names-log part held here, once after a start; the parts
  /// accepted since are noted as they come ([`note_names_part`]).
  pub(crate) memberships_built: bool,
  /// On a takeover successor's control shard: the greens whose engines went to their owner shard with their lineage, by
  /// another member's adoption (A-908, `green_adopt::take_engine`), until their own adoption hands them on. Bounded by
  /// the members of the lineages adopted here.
  pub(crate) moved_with_lineage: BTreeSet<ObjectId>,
  /// The greens whose ledger inputs this holder is fetching from a record's sender, its replica behind its own ledger
  /// (A-412, `fleet::fetch_ledger_inputs`): one fetch a green at a time. Bounded by the greens this holder backs.
  pub catching_up: BTreeSet<ObjectId>,
  /// Faults a test injects on this holder; never set from the wire.
  pub fault: MergeFault,
  /// Submits whose acceptance waits for their version's merge record to commit at the quorum
  /// (§4.16 "Commit"; AUD-11), by green and version: where each replies and the completion key it
  /// is recorded under when it does. Bounded by the clients' credit (one entry per request in
  /// flight; a retry joins its entry). Empty at `f = 0`, where the append is the commit.
  pub awaiting: BTreeMap<(ObjectId, u64), Vec<AwaitingAcceptance>>,
  /// The waiting requests by completion key (origin, client, sequence), so a retry of one joins its
  /// entry instead of running the verb again.
  pub awaiting_by_request: BTreeMap<(u64, u32, u32), (ObjectId, u64)>,
  /// On the control shard: whether some owner shard has merge work the record plane can do now (a version
  /// enqueued, an input or a record newly acknowledged), so the coordinator runs the merge plane at once rather
  /// than at its next period (`nudge_record_plane`, `nudged`).
  pub nudged: bool,
  /// On the control shard: the coordinator's waker while it waits for its next period, woken by a nudge.
  pub nudge_waker: Option<std::task::Waker>,
  /// On an owner shard: the works created here whose catalog register is not yet committed (A-255). The record plane
  /// ships each at once, so a submit soon after the work's creation finds its route committed rather than waiting for
  /// it ([`next_merge_work`]). A work leaves once its catalog is committed or it has no record; bounded by the works.
  pub works_owing_catalog: std::collections::BTreeSet<DbVolumeId>,
  /// On an owner shard at `f > 0`: version 0's inputs of each green with an origin (A-217's held snapshot, or the bytes a
  /// taken-over green records), made once a share at a time by a task of this shard
  /// (`crate::merge_origin::OriginInputsJob`) and kept until every candidate holds version 0 (§4.16 "Commit", A-286).
  /// Made in a poll, they were a walk of the whole origin, its encoding and its archive, at the green's creation and
  /// again on every pass of the record plane until version 0 placed: a kernel-sized origin held the shard for seconds
  /// each time. Nothing of a green ships while its inputs are not made. Bounded by the greens this shard owns; dropped
  /// with the green and once every candidate holds version 0.
  pub(crate) origin_inputs: BTreeMap<ObjectId, crate::merge_origin::OriginInputs>,
  /// On a holder: the greens whose replica a task of this shard is building a share at a time from what it holds
  /// (`crate::merge_origin::ReplicaSeed`): version 0 seeded from its inputs (A-286), and on a holder that restarted,
  /// every version it accepted recomputed from its held increments (A-313). Every record of such a green is answered with
  /// no acknowledgement until the replica is built; the owner ships it again. Bounded by the greens this holder backs.
  /// A takeover successor's replica advanced to the version it adopted, or rebuilt for it, is built the same way (A-333).
  pub(crate) seeding: BTreeSet<ObjectId>,
  /// On a takeover successor's control shard: the submit completions each green it adopts carried in its ledger's records
  /// (A-255), gathered a slice of records at a time by a task of this shard for the adoption (`crate::green_adopt`,
  /// A-333). Bounded by the greens awaiting materialization here; each by its clients and the per-client completion bound.
  pub(crate) adoption_completions: BTreeMap<ObjectId, crate::green_adopt::Completions>,
  /// On an owner shard after a restart: each green its takeover adopted from this node's holder ledger (A-333), which no
  /// replay of its partition can rebuild, waiting for the boot to rebuild its engine from that ledger and hand it here
  /// (`crate::green_adopt::readopt_at_boot`). Every verb on it is answered `Overloaded` meanwhile. Bounded by the greens
  /// this shard owns; empty once the boot has re-adopted or fenced each.
  pub(crate) awaiting_adoption: BTreeMap<DbVolumeId, crate::green_adopt::AwaitingAdoption>,
  /// During a recovery: each green whose replay reads a named base its repository's store resolves (A-887; main
  /// 01a20182's ruling of 2026-11-24 03:00, a recovery order by dependency), rebuilt once the stores are, with the
  /// branches made from it; their works wait as a work over a green awaiting adoption does (`work_home.unbuilt`).
  /// Bounded by the greens this shard owns; empty once the recovery has rebuilt them, in the same recovery.
  pub(crate) after_stores: BTreeSet<DbVolumeId>,
  /// During a boot: each branch member whose source awaits its re-adoption here (A-333; main 01a20182's item (2) of
  /// 2026-11-24 08:52), with the source and the version it was branched at: begun over the source once that is
  /// re-adopted (`verbs::begin_waiting_branches`), fenced with it if it is fenced, and fenced at the boot's end if still
  /// here, so none waits past the boot. Its works wait as a work over a green awaiting adoption does
  /// (`work_home.unbuilt`). Bounded by the greens this shard owns.
  pub(crate) after_source: BTreeMap<DbVolumeId, (DbVolumeId, u64)>,
  /// Each mounted work's pin (A-774, `crate::mounted_work::MountPin`): the green version its mount's base reads, kept
  /// readable while the mount lives ([`reachable_floor`]). One entry a mounted work, dropped with its slot.
  pub(crate) mounted: crate::mounted_work::MountedPins,
  /// The head version each green's landing view holds (A-774, `crate::mounted_work::ensure_green_view`): one entry a
  /// green landed, dropped with the green.
  pub(crate) green_views: crate::mounted_work::GreenViews,
  /// The greens whose checkpoint is being taken in turns ([`checkpoint_green`], A-579): one task each, which folds the
  /// identity's backlog a paced step at a time and takes the checkpoint at its end.
  pub(crate) checkpointing: BTreeSet<DbVolumeId>,
  /// What a checkpoint's units cost on this shard, learned across checkpoints (`slates_pace::Costs`, A-579): an identity
  /// key's fold, a chunk of its encoding hashed, a chunk staged.
  pub(crate) checkpoint_costs: slates_pace::Costs<CHECKPOINT_KINDS>,
  /// When each green's last checkpoint was taken here, or when it first asked for one (A-579): the start of the
  /// interval its next checkpoint's identity fold is paced to finish within. One entry a green this shard holds,
  /// pruned of greens gone whenever one is added.
  pub(crate) checkpoint_since: BTreeMap<DbVolumeId, u64>,
  /// Test only: the chunks a checkpoint's hold stages before it stops advancing, so a test can stop its daemon with a
  /// hold part-way (`checkpoint_hold_tests`). `None` in every daemon but such a test's.
  #[cfg(test)]
  pub(crate) hold_pause_at: Option<usize>,
}

/// A green attachment's pin: the green and the version its view is fixed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedAttachment {
  /// The green.
  pub green: DbVolumeId,
  /// The pinned version.
  pub version: u64,
}

/// Derived: the bytes a green's **rejected-result cache** may hold (§4.16; AUD-16) — the partition's
/// green-chain byte cap (`PartitionCaps::green_chain_bytes`), the one merge byte bound §4.2's
/// admission gives a shard: the cache of refused verdicts may hold at most what the durable chain of
/// accepted ones may, so a conflict flood is bounded by the same derived number that bounds the chain
/// and never by a second constant. Set on the engine when a green is created and when it is rebuilt.
pub(crate) fn rejected_cache_budget(state: &ShardState) -> usize {
  state.db.partition().caps().green_chain_bytes
}

/// The oldest version a live reader of `green` can still name — a work's base (it composes and
/// rebases against that version) or a pinned attachment (it reads at it) — or the head when there is
/// none: the floor the engine's histories are folded to (§4.16 "delta retention before folding").
/// Never past the head.
pub(crate) fn reachable_floor(state: &ShardState, green: DbVolumeId) -> u64 {
  let head = state.greens.get(&green).map_or(0, |engine| engine.head());
  let pins = state
    .merge
    .attachments
    .values()
    .filter(|pin| pin.green == green)
    .map(|pin| pin.version);
  // Every work's base is held in the partition wherever the work lives (A-247).
  let oldest_work = state.db.partition().oldest_work_floor(green);
  // A live branch of the green's lineage made at a version keeps it, so a recovery branches it there again (A-575).
  let oldest_branch = state.db.partition().repositories().branch_floor(green);
  // A mounted work's base reads its green at its pin (A-774).
  let mounts = state
    .merge
    .mounted
    .values()
    .filter(|pin| pin.green == green)
    .map(|pin| pin.version);
  pins
    .chain(mounts)
    .chain(oldest_work)
    .chain(oldest_branch)
    .min()
    .unwrap_or(head)
    .min(head)
}

/// The version a green's durable chain may be checkpointed at (W3; §4.16): the reachable floor, kept below the
/// oldest version whose merge record still waits for its placement, since that record's inputs are read from the
/// chain entry (`inputs_of`) until it is placed. At `f = 0` nothing waits and it is the reachable floor.
pub(crate) fn checkpoint_floor(state: &ShardState, green: DbVolumeId) -> u64 {
  let floor = reachable_floor(state, green);
  state
    .merge
    .pending
    .get(&ObjectId(green.bytes))
    .and_then(PendingGreen::oldest)
    .map_or(floor, |oldest| floor.min(oldest.saturating_sub(1)))
}

/// Checkpoints `green`'s durable chain at its checkpoint floor when the increments that would fold are at least the
/// checkpoint it holds (W3; §4.16 "Deltas older than the derived retention fold into checkpoint deltas"): the
/// partition then holds the green's state at the floor in place of every increment up to it, and recovery restores
/// the green from it and replays only the increments after it (`verbs::replay_green`).
///
/// The rule is the doubling one: a checkpoint is taken once the bytes it would fold reach the size of the one it
/// replaces, so the work of taking checkpoints is at most the bytes appended to the chain, and the chain's own bytes
/// past the checkpoint stay under the checkpoint's size plus what live readers still hold below. Until 2026-11-06
/// nothing was ever folded: a green whose readers all kept up was refused `green_chains at capacity` once its
/// history passed the partition's cap (`crates/server/tests/green_checkpoint.rs`, version 31 under 256 KiB), and
/// every snapshot re-encoded the whole chain.
///
/// Never refuses the verb that called it: a checkpoint the engine cannot take at the floor (its histories already
/// folded past it) or the partition refuses is counted and skipped, and the chain stays whole and correct.
pub(crate) fn checkpoint_green(state: &mut ShardState, green: DbVolumeId) {
  checkpoint_green_with(state, green, true);
}

/// [`checkpoint_green`] with none of its work in the caller's step: its task begun at once, the identity's fold and the
/// hold all in its turns (A-920's checkpoint piece: an import's landing took the first fold and hold steps inline in one
/// poll, 16 ms debug at 9,000 files, since a paced step with no one waiting runs on past its quantum, A-783).
pub(crate) fn checkpoint_green_in_turns(state: &mut ShardState, green: DbVolumeId) {
  checkpoint_green_with(state, green, false);
}

/// [`checkpoint_green`], its first fold and hold steps taken in the caller's step where `inline`.
fn checkpoint_green_with(state: &mut ShardState, green: DbVolumeId, inline: bool) {
  if state.merge.checkpointing.contains(&green) {
    return;
  }
  if !state.merge.checkpoint_since.contains_key(&green) {
    let now = slates_rt::futures::now_ns();
    let greens = &state.greens;
    state
      .merge
      .checkpoint_since
      .retain(|held, _| greens.get(held).is_some());
    state.merge.checkpoint_since.insert(green, now);
  }
  if fold_inputs(state, green).is_none_or(FoldInputs::waits) {
    return;
  }
  // The identity's backlog first, in a paced step (A-579): a checkpoint reads the head's identity, and a green whose
  // identity was last read thousands of versions ago hashed every file changed since in this one step (73.7 ms of a
  // 100 ms checkpoint at 1,000 clients on the Mac Studio, 2026-11-20; every request the owner serves waited behind it).
  // Then the checkpoint's encoding is held in the content store a paced step at a time too (a 1 GiB green's record was
  // 527 ms of one step, w-work-cow 2026-11-21). When a step's quantum ends with someone waiting, the rest is done in
  // turns by a task of its own.
  let quantum = state.config.step_quantum_ns();
  if inline {
    state.count(CHECKPOINT_BEGUN_INLINE, 1);
  }
  let hold = if inline && identity_folded_in_a_step(state, green, quantum) {
    let Some(mut hold) = CheckpointHold::begin(state, green, Doubling::Wait) else {
      checkpoint_ended(state, green);
      return;
    };
    if hold.step(state, Some(quantum)) == Held::Ended {
      checkpoint_ended(state, green);
      return;
    }
    Some(hold)
  } else {
    None
  };
  let resumed = hold.is_some();
  match slates_rt::futures::spawn(checkpoint_in_turns(green, hold)) {
    Ok(task) => {
      state.merge.checkpointing.insert(green);
      state.count(CHECKPOINT_IN_TURNS, 1);
      let _ = slates_rt::futures::detach(task);
    }
    // No room for the task: taken here as before, whole. A hold begun above is dropped with the task's future and taken
    // again from the start: its stage gives way to the whole one ([`checkpoint_green_when`]).
    Err(_) => {
      if resumed {
        state.count(CHECKPOINT_HOLD_RESTARTED, 1);
      }
      checkpoint_green_when(state, green, Doubling::Wait);
      checkpoint_ended(state, green);
    }
  }
}

/// Ends a checkpoint of `green`, taken or not: the interval its next one is paced within starts now.
fn checkpoint_ended(state: &mut ShardState, green: DbVolumeId) {
  let now = slates_rt::futures::now_ns();
  state.merge.checkpoint_since.insert(green, now);
}

/// One turn's share of a checkpoint's paced work (A-579), nanoseconds: what is left of it at its measured cost a unit
/// (`left_ns`), spread over the turns left before its deadline, a turn every `gap_ns` (the time since the last turn, the
/// shard's measured cycle through its ready tasks). The deadline is the doubling interval (`interval_ns`, the time the
/// increments it folds took to come, from `began_ns`): the next checkpoint is due after as much again, so this one
/// ends within it. Never under the quantum, and never over the step ceiling ([`crate::config::STEP_QUANTUM_CEILING_NS`],
/// A-928's cap, half 84a's loaded bar): past the deadline a turn takes the ceiling, not everything left (main 01a20182's
/// ruling of 2026-11-26, A-920's checkpoint piece: everything left at once folded a 7,441-key backlog in one step of
/// 406 ms, debug), so the checkpoint lands later, by its backlog over a ceiling-turn's keys; the chain's cap stays the
/// hard bound (`Doubling::Now` at the cap), so nothing grows without end. A turn of the quantum alone was measured and
/// rejected (A-579: one key a trip round the owner's ready queue, 7.2-13.0 s under steady contention). A first
/// checkpoint's interval is nothing, so it has no deadline to spread over: the quantum a turn, as the hold's share is
/// (goal 93: an import's first checkpoint folded 8,991 keys in one poll of 495 ms, debug, its deadline passed at its
/// first turn).
fn turn_budget_ns(
  left_ns: u64,
  (gap_ns, quantum_ns): (u64, u64),
  (began_ns, interval_ns, now_ns): (u64, u64, u64),
) -> u64 {
  let ceiling = crate::config::STEP_QUANTUM_CEILING_NS.max(quantum_ns);
  if interval_ns == 0 {
    return quantum_ns;
  }
  let deadline = began_ns.saturating_add(interval_ns);
  let remaining = deadline.saturating_sub(now_ns);
  if remaining <= gap_ns {
    return ceiling;
  }
  let share = u128::from(left_ns)
    .saturating_mul(u128::from(gap_ns))
    .checked_div(u128::from(remaining))
    .unwrap_or(u128::from(left_ns));
  u64::try_from(share)
    .unwrap_or(u64::MAX)
    .clamp(quantum_ns, ceiling)
}

/// Folds `green`'s identity backlog a key a unit in one paced step (`slates_pace::Step`, A-579): whether it is all
/// folded. A green gone is folded (its checkpoint then finds nothing to take).
fn identity_folded_in_a_step(state: &mut ShardState, green: DbVolumeId, budget_ns: u64) -> bool {
  let mut env = crate::git_push::shard_pace_env(state);
  // The step asks whether anyone waits at the end of its budget, not of the bare quantum ([`turn_budget_ns`]).
  env.quantum_ns = budget_ns.max(env.quantum_ns);
  let mut costs = state.merge.checkpoint_costs;
  let folded = state.greens.get_mut(&green).is_none_or(|mut engine| {
    let mut step = slates_pace::Step::begin(env, (env.clock)());
    let mut done = engine.identity_backlog() == 0;
    while !done && step.more(IDENTITY_KEY, &mut costs) {
      done = engine.fold_identity_step(1);
    }
    step.close((env.clock)(), &mut costs);
    done
  });
  state.merge.checkpoint_costs = costs;
  state.count(CHECKPOINT_IDENTITY_STEPS, 1);
  folded
}

/// The pace kind of one identity key's fold ([`identity_folded_in_a_step`]).
const IDENTITY_KEY: usize = 0;
/// The pace kind of one chunk of a checkpoint's encoding hashed into its manifest ([`CheckpointHold::step`]).
const CHUNK_HASHED: usize = 1;
/// The pace kind of one chunk of a checkpoint's encoding copied into its content store stage ([`CheckpointHold::step`]).
const CHUNK_STAGED: usize = 2;
/// The pace kind of one copied key read for a checkpoint's build ([`CheckpointHold::step`], A-920 8a).
/// Shape: its index among the pace kinds.
const CHECKPOINT_KEY: usize = 3;
/// Format: pace kind index of one copy slice of a checkpoint's encoding streamed directly from the
/// green's content history ([`CheckpointHold::step`], A-940).
const CHUNK_ENCODED: usize = CHECKPOINT_KEY + 1;
/// The pace kinds a checkpoint's work is measured in: [`IDENTITY_KEY`], [`CHUNK_HASHED`], [`CHUNK_STAGED`],
/// [`CHECKPOINT_KEY`], and [`CHUNK_ENCODED`].
pub(crate) const CHECKPOINT_KINDS: usize = CHUNK_ENCODED + 1;

/// Takes `green`'s checkpoint in turns (A-579): its identity's backlog folded a paced step a turn, then its encoding held
/// in the content store a paced step a turn (`hold`, begun already when the identity was folded in the asking step),
/// yielding between, then recorded. Ends when the checkpoint is recorded or refused, or the green or the shard state is
/// gone; a hold dropped part-way (the shard stopping) leaves its stage, which the next checkpoint or recovery gives back.
async fn checkpoint_in_turns(green: DbVolumeId, mut hold: Option<CheckpointHold>) {
  let began = slates_rt::futures::now_ns();
  let mut last_turn = began;
  loop {
    let ended = crate::state::with_state(|state| {
      let now = slates_rt::futures::now_ns();
      let gap = now.saturating_sub(last_turn);
      last_turn = now;
      let ended = checkpoint_turn(state, green, &mut hold, (began, gap));
      if ended {
        state.merge.checkpointing.remove(&green);
        checkpoint_ended(state, green);
        let span = slates_rt::futures::now_ns().saturating_sub(began);
        let longest = state
          .refusals
          .entry(CHECKPOINT_IN_TURNS_LONGEST_NS)
          .or_insert(0);
        *longest = (*longest).max(span);
      }
      ended
    });
    if ended.unwrap_or(true) {
      return;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// One turn of [`checkpoint_in_turns`]: the identity's fold, then the hold, each in a step whose budget spreads what is
/// left over the turns before the checkpoint's deadline ([`turn_budget_ns`]). Whether the checkpoint has ended.
fn checkpoint_turn(
  state: &mut ShardState,
  green: DbVolumeId,
  hold: &mut Option<CheckpointHold>,
  (began, gap): (u64, u64),
) -> bool {
  let now = slates_rt::futures::now_ns();
  let quantum = state.config.step_quantum_ns();
  let interval = state
    .merge
    .checkpoint_since
    .get(&green)
    .map_or(0, |since| began.saturating_sub(*since));
  let costs = state.merge.checkpoint_costs;
  let Some(held) = hold.as_mut() else {
    let per_key = costs.units[IDENTITY_KEY].estimate_ns();
    let backlog = state
      .greens
      .get(&green)
      .map_or(0, |engine| engine.identity_backlog());
    let left = per_key.saturating_mul(u64::try_from(backlog).unwrap_or(u64::MAX));
    let budget = turn_budget_ns(left, (gap, quantum), (began, interval, now));
    if !identity_folded_in_a_step(state, green, budget) {
      return false;
    }
    let Some(begun) = CheckpointHold::begin(state, green, Doubling::Wait) else {
      return true;
    };
    *hold = Some(begun);
    return false;
  };
  // The hold's share is the quantum a turn, never the deadline's spread: its units are bounded (a chunk each), and a
  // share sized to finish by the deadline was everything at once past it, so a first checkpoint, whose interval is
  // nothing, would run each step to the ceiling (as the identity's key slices did, 47.6-52.6 s, reverted ed4661d40).
  held.step(state, Some(quantum)) == Held::Ended
}

/// A green's checkpoint on its way into the owner shard's content store (A-579's last step, chain entry format 6's rule):
/// built a unit at a time (A-920 8a: each copied tree's keys gathered, each of their keys read, then the rest whole,
/// [`slates_merge::engine::Green::checkpoint_unit`]; built whole at its begin, 52.5 ms of one checkpoint turn, debug,
/// for a green holding two copied trees of 9,000 files), encoded, then its encoding's chunks hashed into the inputs archive's manifest a unit at a time, then copied
/// into the store's stage of that manifest a unit at a time, then the stage completed, the shard published and the
/// checkpoint recorded by name ([`Op::GreenCheckpointed`]). Owned by the step or the task taking it, so dropping it
/// mid-way leaves nothing but its stage, which the next checkpoint's stage replaces and recovery gives back
/// ([`release_unnamed_checkpoints`]).
pub(crate) struct CheckpointHold {
  /// The green.
  green: DbVolumeId,
  /// The version the checkpoint is the green's state at: its checkpoint floor when it was built.
  version: u64,
  /// What is left to make before the encoding is hashed: copied-tree building and encoding (A-920 8a), or sliced
  /// file streaming directly into `encoding` (A-940); none once encoded.
  making: Option<Making>,
  /// The checkpoint's encoding (`slates_merge::checkpoint`), once made.
  encoding: Vec<u8>,
  /// The manifest's extents hashed so far, one a chunk in order.
  extents: Vec<slates_archive::manifest::Extent>,
  /// The encoding's bytes hashed so far.
  hashed: usize,
  /// The manifest's identity, once every chunk is hashed and its stage is opened.
  staging: Option<[u8; 32]>,
  /// The chunks copied into the stage so far.
  staged: usize,
}

/// What a [`CheckpointHold`] makes before its encoding is hashed (A-920 8a, A-940).
enum Making {
  /// The checkpoint being built a copied key at a time (A-920 8a), and the head and its identity read when it began
  /// (A-257), which it records.
  Building(Box<slates_merge::engine::CheckpointBuild>, (u64, [u8; 32])),
  /// The checkpoint built, to be encoded in a unit of its own.
  Encoding(Box<slates_merge::checkpoint::Checkpoint>),
  /// Cooperative encoder streaming carried file bytes directly into `encoding` a copy slice at a time (A-940),
  /// used when no copied trees need sliced key walking.
  Streaming(Box<slates_merge::engine::CheckpointEncoder>),
}

/// What a step of a [`CheckpointHold`] left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Held {
  /// Units are left for a later step.
  More,
  /// The checkpoint is recorded, or refused and counted.
  Ended,
}

impl CheckpointHold {
  /// Begins cooperatively building/encoding `green`'s checkpoint at its checkpoint floor when the doubling
  /// rule takes one now (always, with [`Doubling::Now`]): uses sliced copied-tree building (A-920 8a) when
  /// the green holds grafted copies, or sliced file streaming (`CheckpointEncoder`, A-940) otherwise so even
  /// a 1 GiB green begins without cloning file bytes.
  pub(crate) fn begin(
    state: &mut ShardState,
    green: DbVolumeId,
    doubling: Doubling,
  ) -> Option<CheckpointHold> {
    let inputs = fold_inputs(state, green)?;
    if doubling == Doubling::Wait && inputs.waits() {
      return None;
    }
    let floor = inputs.floor;
    // The head's identity beside it (A-257): the amortized rule above bounds how often this reads the identity.
    let Some(making) = state.greens.get_mut(&green).and_then(|mut engine| {
      let head_check = (engine.head(), engine.head_identity());
      if engine.copies_grafted() > 0 {
        let build = engine.checkpoint_begin(floor)?;
        Some(Making::Building(Box::new(build), head_check))
      } else {
        let encoder = engine.begin_checkpoint_encode(floor, Some(head_check))?;
        Some(Making::Streaming(Box::new(encoder)))
      }
    }) else {
      state.count(CHECKPOINT_UNAVAILABLE, 1);
      return None;
    };
    Some(CheckpointHold {
      green,
      version: floor,
      making: Some(making),
      encoding: Vec::new(),
      extents: Vec::new(),
      hashed: 0,
      staging: None,
      staged: 0,
    })
  }

  /// Does this hold's units in one step: paced within `budget_ns` (`slates_pace::Step`, at least one unit a step), or all
  /// of them with none (a checkpoint the chain's cap asks for at once, [`checkpoint_green_when`]). Counted a step of the
  /// hold, and the step's length noted when it is the longest yet.
  pub(crate) fn step(&mut self, state: &mut ShardState, budget_ns: Option<u64>) -> Held {
    let started = slates_rt::futures::now_ns();
    let held = match budget_ns {
      None => loop {
        if self.unit(state) == Held::Ended {
          break Held::Ended;
        }
      },
      Some(budget_ns) => {
        let mut env = crate::git_push::shard_pace_env(state);
        env.quantum_ns = budget_ns.max(env.quantum_ns);
        let mut costs = state.merge.checkpoint_costs;
        let mut step = slates_pace::Step::begin(env, (env.clock)());
        let mut taken = 0u32;
        let held = loop {
          let kind = match (&self.making, self.staging.is_some()) {
            (Some(Making::Streaming(_)), _) => CHUNK_ENCODED,
            (Some(_), _) => CHECKPOINT_KEY,
            (None, true) => CHUNK_STAGED,
            (None, false) => CHUNK_HASHED,
          };
          // A whole part of the build begins a step, never ends one past its quantum (A-920 piece 2c's rule).
          let part_after_units = taken > 0 && self.next_is_part();
          let spent = part_after_units
            || match hold_units_a_step() {
              Some(units) => taken >= units,
              None => !step.more(kind, &mut costs),
            };
          if spent {
            break Held::More;
          }
          if self.unit(state) == Held::Ended {
            break Held::Ended;
          }
          taken = taken.saturating_add(1);
        };
        step.close((env.clock)(), &mut costs);
        state.merge.checkpoint_costs = costs;
        held
      }
    };
    state.count(CHECKPOINT_HOLD_STEPS, 1);
    let took = slates_rt::futures::now_ns().saturating_sub(started);
    let longest = state
      .refusals
      .entry(CHECKPOINT_HOLD_LONGEST_STEP_NS)
      .or_insert(0);
    *longest = (*longest).max(took);
    held
  }

  /// Whether the next unit is a whole part: a copied tree's keys gathered, the build's rest, or the encoding.
  fn next_is_part(&self) -> bool {
    match &self.making {
      Some(Making::Building(build, _)) => build.next_is_part(),
      Some(Making::Encoding(_)) => true,
      Some(Making::Streaming(_)) | None => false,
    }
  }

  /// Advances one unit of a copied-tree checkpoint build (A-920 8a).
  fn build_unit(
    &mut self,
    state: &mut ShardState,
    mut build: Box<slates_merge::engine::CheckpointBuild>,
    head_check: (u64, [u8; 32]),
  ) -> Held {
    state.count(CHECKPOINT_BUILD_UNITS, 1);
    let step = state
      .greens
      .get(&self.green)
      .and_then(|engine| engine.checkpoint_unit(&mut build));
    match step {
      Some(slates_merge::engine::CheckpointStep::More) => {
        self.making = Some(Making::Building(build, head_check));
        Held::More
      }
      Some(slates_merge::engine::CheckpointStep::Built(mut checkpoint)) => {
        checkpoint.head_check = Some(head_check);
        self.making = Some(Making::Encoding(checkpoint));
        Held::More
      }
      None => {
        state.count(CHECKPOINT_UNAVAILABLE, 1);
        Held::Ended
      }
    }
  }

  /// Advances the cooperative checkpoint encoder by one copy slice (A-940); returns `Held::Ended` if the
  /// green disappeared or folded past `self.version`.
  fn encode_unit(
    &mut self,
    state: &mut ShardState,
    mut encoder: Box<slates_merge::engine::CheckpointEncoder>,
  ) -> Held {
    let slice = state
      .config
      .copy_slice_bytes_within(state.config.step_quantum_ns())
      .max(1);
    let stepped = state
      .greens
      .get(&self.green)
      .and_then(|engine| encoder.step(&engine, slice));
    match stepped {
      Some(true) => {
        self.encoding = encoder.finish();
        Held::More
      }
      Some(false) => {
        self.making = Some(Making::Streaming(encoder));
        Held::More
      }
      None => {
        state.count(CHECKPOINT_HOLD_SUPERSEDED, 1);
        Held::Ended
      }
    }
  }

  /// One unit of the checkpoint's making (A-920 8a, A-940): a unit of its copied-tree build, its encoding once built,
  /// or one copy slice of its streamed encoding. Unavailable part-way (its floor folded past, a push owed), counted
  /// and ended.
  fn making_unit(&mut self, state: &mut ShardState, making: Making) -> Held {
    match making {
      Making::Building(build, head_check) => self.build_unit(state, build, head_check),
      Making::Encoding(checkpoint) => {
        self.encoding = checkpoint.into_encoded();
        Held::More
      }
      Making::Streaming(encoder) => self.encode_unit(state, encoder),
    }
  }

  /// One unit: a unit of the checkpoint's making, a chunk hashed, the stage opened once every chunk is, a chunk staged,
  /// or the stage completed and the checkpoint recorded.
  fn unit(&mut self, state: &mut ShardState) -> Held {
    if let Some(making) = self.making.take() {
      return self.making_unit(state, making);
    }
    let object = checkpoint_object(self.green);
    let Some(manifest) = self.staging else {
      let chunk = crate::merge_origin::inputs_chunk_bytes().max(1);
      let end = self.hashed.saturating_add(chunk).min(self.encoding.len());
      if let Some(piece) = self
        .encoding
        .get(self.hashed..end)
        .filter(|piece| !piece.is_empty())
      {
        let offset = u64::try_from(self.hashed).unwrap_or(u64::MAX);
        self
          .extents
          .push(crate::merge_origin::inputs_extent(offset, piece));
        self.hashed = end;
        return Held::More;
      }
      let archive = crate::merge_origin::inputs_manifest_archive_of(
        self.extents.clone(),
        u64::try_from(self.encoding.len()).unwrap_or(u64::MAX),
        0,
        archive_page(state),
      );
      let identity = archive.manifest_identity();
      let opened = state.held_content.stage_fetched(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
        slates_cluster::content::Placed {
          sequence: self.version,
        },
        &archive,
      );
      return match opened {
        // Held already (the same state checkpointed again): nothing to copy.
        Ok(None) => self.record(state, identity),
        Ok(Some(_)) => {
          self.staging = Some(identity);
          Held::More
        }
        Err(_) => {
          state.count(CHECKPOINT_REFUSED, 1);
          Held::Ended
        }
      };
    };
    #[cfg(test)]
    if state
      .merge
      .hold_pause_at
      .is_some_and(|at| self.staged >= at)
    {
      return Held::More;
    }
    let Some(extent) = self.extents.get(self.staged) else {
      let completed = state.held_content.complete_stage(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
      );
      return match completed {
        Ok(identity) => self.record(state, identity),
        Err(_) => {
          state.count(CHECKPOINT_REFUSED, 1);
          Held::Ended
        }
      };
    };
    let start = usize::try_from(extent.offset).unwrap_or(usize::MAX);
    let end = usize::try_from(extent.len).map_or(usize::MAX, |len| start.saturating_add(len));
    let staged = match self.encoding.get(start..end) {
      Some(piece) => state.held_content.stage_lent_piece(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
        &manifest,
        extent.chunk,
        piece,
      ),
      None => Err(slates_cluster::content::ContentRefusal::Unstaged),
    };
    match staged {
      Ok(_) => {
        self.staged = self.staged.saturating_add(1);
        Held::More
      }
      // Its stage gave way to another checkpoint's (one the chain's cap took at once, [`checkpoint_green_when`]), or the
      // green went with its content: this one ends, and the next is taken afresh.
      Err(slates_cluster::content::ContentRefusal::Unstaged) => {
        state.count(CHECKPOINT_HOLD_SUPERSEDED, 1);
        Held::Ended
      }
      Err(_) => {
        state.count(CHECKPOINT_REFUSED, 1);
        Held::Ended
      }
    }
  }

  /// Records the checkpoint held under `identity` (chain entry format 6's order, A-825): the partition's check first, then
  /// a publication so the store's image holds it, then the record, so no record names content a restarted store lacks.
  /// Then the checkpoint it replaced is given back, with the folded versions' increments (A-714's retention). A refusal
  /// gives back what this hold stored, unless the record already names it.
  fn record(&self, state: &mut ShardState, identity: [u8; 32]) -> Held {
    let green = self.green;
    let object = checkpoint_object(green);
    let named = slates_db::partition::CheckpointRef {
      identity,
      len: u64::try_from(self.encoding.len()).unwrap_or(u64::MAX),
    };
    let previous = state
      .db
      .partition()
      .green_checkpoint(green)
      .map(|(_, held)| held);
    let folded_from = state.db.partition().green_floor(green);
    let op = Op::GreenCheckpointed {
      green,
      version: self.version,
      checkpoint: named,
    };
    let now = state.clock.monotonic_ns();
    let checked = state.db.partition().check(&op, now).is_ok();
    let recorded = checked
      && crate::verbs::publish_held_increments(state).is_ok()
      && state.db.mutate_owned(&mut state.segment, op, now).is_ok();
    let space = &mut crate::content_holder::hold_space(&mut state.store);
    if recorded {
      if let Some(previous) = previous.filter(|previous| previous.identity != identity) {
        state
          .held_content
          .forget_manifest(space, object, &previous.identity);
      }
      state.count(CHECKPOINT_TAKEN, 1);
      // The folded versions' increments go with their entries (A-714's retention), but for one a later entry names.
      let head = state.db.partition().green_head(green);
      release_unnamed_increments(state, green, folded_from, Some(head));
    } else {
      if previous.is_none_or(|previous| previous.identity != identity) {
        state.held_content.forget_manifest(space, object, &identity);
      }
      state.count(CHECKPOINT_REFUSED, 1);
    }
    Held::Ended
  }
}

/// The object a green's checkpoint is held under in its owner shard's content store (A-579): its own, derived from the
/// green's id, so a checkpoint's stage, open across turns, never meets a stage of the green's own object (an owner's
/// fetch of a holder's increment, A-826), which a content store keeps one of an object. Held on the owner shard only:
/// no record, retention rule or route reads it, and it goes with the green ([`destroy_merge_volume`]'s release).
pub(crate) fn checkpoint_object(green: DbVolumeId) -> ObjectId {
  let mut hasher = blake3::Hasher::new_derive_key(CHECKPOINT_OBJECT_CONTEXT);
  hasher.update(&green.bytes);
  let derived = hasher.finalize();
  let mut bytes = [0u8; 16];
  for (byte, from) in bytes.iter_mut().zip(derived.as_bytes()) {
    *byte = *from;
  }
  ObjectId(bytes)
}

/// Format: the BLAKE3 key-derivation context a green's checkpoint object is derived under ([`checkpoint_object`]).
const CHECKPOINT_OBJECT_CONTEXT: &str = "slates 2026-11-21 green checkpoint object";

/// The encoding of `green`'s checkpoint `named`, from this shard's content store (A-579): lent from its one chunk's block
/// where it is one chunk, else gathered once from its chunks in order. None when the store does not hold it whole.
pub(crate) fn checkpoint_bytes<'a>(
  state: &'a ShardState,
  green: DbVolumeId,
  named: &slates_db::partition::CheckpointRef,
) -> Option<std::borrow::Cow<'a, [u8]>> {
  held_bytes(state, checkpoint_object(green), &named.identity, named.len)
}

/// Gives back what this shard's content store holds under `green`'s checkpoint object but the checkpoint its partition
/// names (A-579): a stage a stop left part-way, or a checkpoint held and published before a kill kept its record. The
/// recovery runs it for every green it rebuilt. Returns how many manifests and stages went.
pub(crate) fn release_unnamed_checkpoints(state: &mut ShardState, green: DbVolumeId) -> usize {
  let named = state
    .db
    .partition()
    .green_checkpoint(green)
    .map(|(_, held)| held.identity);
  let released = state.held_content.retain(
    &mut crate::content_holder::hold_space(&mut state.store),
    checkpoint_object(green),
    |identity, _| Some(*identity) == named,
  );
  if released > 0 {
    state.count(
      CHECKPOINT_UNNAMED_RELEASED,
      u64::try_from(released).unwrap_or(u64::MAX),
    );
  }
  released
}

/// Counter: checkpoints whose identity backlog or hold outlasted one paced step and were finished by a task in turns
/// (A-579), the non-vacuity count of [`checkpoint_in_turns`].
pub(crate) const CHECKPOINT_IN_TURNS: &str = "merge.checkpoint.in_turns";
/// Counter: the longest a checkpoint in turns took from its first step to its record, nanoseconds (A-579).
pub(crate) const CHECKPOINT_IN_TURNS_LONGEST_NS: &str = "merge.checkpoint.in_turns_longest_ns";

/// Counter: a checkpoint whose first fold and hold steps ran in its caller's step ([`checkpoint_green`]), not its task's
/// turns ([`checkpoint_green_in_turns`]): none from an import's landing (A-920's checkpoint piece). Format: a counter name
/// in the daemon's status report.
pub(crate) const CHECKPOINT_BEGUN_INLINE: &str = "merge.checkpoint.begun_inline";
/// Counter: the paced steps that folded a checkpoint's identity backlog (A-579).
pub(crate) const CHECKPOINT_IDENTITY_STEPS: &str = "merge.checkpoint.identity_steps";
/// Counter: the steps that held a checkpoint's encoding in the content store (A-579's last step), the non-vacuity count
/// of [`CheckpointHold::step`]: more than one for a checkpoint is the hold spread over turns.
pub(crate) const CHECKPOINT_HOLD_STEPS: &str = "merge.checkpoint.hold_steps";

/// How many units a checkpoint hold's paced step takes where a test pins it (`HOLD_UNITS_A_STEP`); none in the
/// product, where the step's quantum decides (`slates_pace::Step::more`).
fn hold_units_a_step() -> Option<u32> {
  #[cfg(test)]
  {
    HOLD_UNITS_A_STEP.with(std::cell::Cell::get)
  }
  #[cfg(not(test))]
  {
    None
  }
}

#[cfg(test)]
std::thread_local! {
  /// Test support: every checkpoint hold step on this shard takes exactly this many units, as a step whose quantum
  /// holds that many would: budget alone, through the hold's own units, so a test states the hold's rule for a quantum
  /// it chooses instead of the one the machine learned (main's order of 2026-11-25).
  pub(crate) static HOLD_UNITS_A_STEP: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}
/// Counter: the longest step that held a checkpoint's encoding, nanoseconds (A-579's last step).
pub(crate) const CHECKPOINT_HOLD_LONGEST_STEP_NS: &str = "merge.checkpoint.hold_longest_step_ns";
/// Counter: a checkpoint's hold whose stage gave way to another checkpoint's, or whose green went (A-579).
pub(crate) const CHECKPOINT_HOLD_SUPERSEDED: &str = "merge.checkpoint.hold_superseded";
/// Counter: a hold begun in the asking step and taken again whole there, the task to finish it refused (A-579).
pub(crate) const CHECKPOINT_HOLD_RESTARTED: &str = "merge.checkpoint.hold_restarted";
/// Counter: content held under a checkpoint object that no record names, given back at recovery (A-579).
pub(crate) const CHECKPOINT_UNNAMED_RELEASED: &str = "merge.checkpoint.unnamed_released";

/// Whether [`checkpoint_green_when`] waits for the increments to fold to reach the held checkpoint's size.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doubling {
  /// Wait for them: the amortized rule, after an accept.
  Wait,
  /// Take it at once: the chain is at its cap, and no accept can come to take it otherwise.
  Now,
}

/// Whether the merge record of a version of `green` goes to holders rather than being placed by the owner's append alone
/// (the laptop): where [`enqueue_record`] reads the head's identity anyway, so the chain entry can record it (A-257).
pub(crate) fn record_goes_to_holders(state: &ShardState, green: DbVolumeId) -> bool {
  let config = state.fleet.configuration();
  let local_hold = Placement {
    acked: vec![state.fleet.host()],
    ..config.place(ObjectId(green.bytes))
  };
  !local_hold.placed(config.quorum)
}

/// What the doubling rule of [`checkpoint_green`] weighs for a green: the version a checkpoint would be taken at, the
/// bytes it would fold there, and the size of the checkpoint the green holds. The rule reads them through
/// [`fold_inputs`] alone, and so does a test whose expectation turns on whether the rule folds
/// (`repository::tests::write_until_folded`), so the test follows the checkpoint's and the increments' encodings rather
/// than leaning on their sizes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FoldInputs {
  /// The version a checkpoint would be taken at: the green's checkpoint floor ([`checkpoint_floor`]).
  pub(crate) floor: u64,
  /// The bytes the checkpoint would fold: the chain's entries from the one after the version held (the partition's
  /// `green_floor`) up to `floor`, each with the increment it names in the content store (chain entry format 6).
  pub(crate) to_fold: usize,
  /// The size of the checkpoint the green holds; 0 while it holds none, so its first one is taken at once.
  pub(crate) held_bytes: usize,
}

impl FoldInputs {
  /// Whether the doubling rule waits: the bytes to fold are still under the size of the checkpoint held.
  pub(crate) fn waits(self) -> bool {
    self.to_fold < self.held_bytes
  }
}

/// The doubling rule's inputs for `green` as they stand ([`FoldInputs`]), or none when its checkpoint floor is not past
/// the version its chain begins after, so a checkpoint would fold nothing.
pub(crate) fn fold_inputs(state: &ShardState, green: DbVolumeId) -> Option<FoldInputs> {
  let floor = checkpoint_floor(state, green);
  let partition = state.db.partition();
  // The chain begins after the checkpoint held, or after the green's adoption by its takeover (A-333).
  let held = partition.green_floor(green);
  let folds = floor
    .checked_sub(held)
    .filter(|folds| *folds > 0)
    .and_then(|folds| usize::try_from(folds).ok())?;
  Some(FoldInputs {
    floor,
    to_fold: partition
      .green_chain(green)
      .iter()
      .take(folds)
      .map(|entry| {
        // A carried increment is in the entry's own length (format 7, A-854); a held one is beside it. Read from the
        // header unchecked: this runs at every floor move, and hashing each entry to fold was a cost an accept.
        let named =
          usize::try_from(slates_merge::chain_entry::held_len(entry)).unwrap_or(usize::MAX);
        entry.len().saturating_add(named)
      })
      .sum(),
    held_bytes: partition.green_checkpoint(green).map_or(0, |(_, held)| {
      usize::try_from(held.len).unwrap_or(usize::MAX)
    }),
  })
}

/// [`checkpoint_green`], with the doubling rule waived when `doubling` is [`Doubling::Now`]: what a submit refused at
/// the chain's cap does first (`verbs::submit`, A-238), since the floor may have risen since the last accept (a work
/// destroyed, rebased or reset), and a chain at its cap refuses every submit whose accept would take it.
pub(crate) fn checkpoint_green_when(state: &mut ShardState, green: DbVolumeId, doubling: Doubling) {
  let Some(mut hold) = CheckpointHold::begin(state, green, doubling) else {
    return;
  };
  // A checkpoint being held in turns gives way to this one, taken whole now: its stage goes (the turns' next unit then
  // finds none and ends, `merge.checkpoint.hold_superseded`), and with it anything held there no record names.
  release_unnamed_checkpoints(state, green);
  let _ = hold.step(state, None);
}

/// Takes whole now each checkpoint of this shard still held in turns (A-579's paced hold, [`checkpoint_in_turns`]): what
/// a test running inside one step of its shard calls before it reads a fold that a floor move asked for, since no task's
/// turn runs until the step ends. The turns' stage gives way to it, as at the chain's cap ([`checkpoint_green_when`]);
/// the task's next turn, if it ever runs, finds none and ends. As `vcs_store::paths::whole_build::settle` does for a
/// build.
#[cfg(test)]
pub(crate) fn settle_checkpoints(state: &mut ShardState) {
  let greens: Vec<DbVolumeId> = state.merge.checkpointing.iter().copied().collect();
  for green in greens {
    checkpoint_green_when(state, green, Doubling::Wait);
    state.merge.checkpointing.remove(&green);
    checkpoint_ended(state, green);
  }
}

/// Counter: a unit of a checkpoint's build ([`CheckpointHold`], A-920 8a): a copied tree's keys gathered, one of its
/// keys read, or the rest made; many a checkpoint of a green holding a wide copy shows its build was taken a unit at a
/// time, never whole at its begin. Format: a counter name in the daemon's status report.
pub(crate) const CHECKPOINT_BUILD_UNITS: &str = "merge.checkpoint.build_units";

/// Counter: a green's chain checkpointed (W3), the non-vacuity count of [`checkpoint_green`].
pub(crate) const CHECKPOINT_TAKEN: &str = "merge.checkpoint.taken";
/// Counter: a checkpoint the engine could not take at the floor (its histories folded past it); the chain stays
/// whole.
pub(crate) const CHECKPOINT_UNAVAILABLE: &str = "merge.checkpoint.unavailable";
/// Counter: a checkpoint the partition refused (its record did not fit the log or the budget); the chain stays
/// whole.
pub(crate) const CHECKPOINT_REFUSED: &str = "merge.checkpoint.refused";

/// Runs `read` over a work's base (`crate::work_files`): its green on this shard, lent for the call when it still
/// exists (`crate::greens`), at the work's base version.
pub(crate) fn with_work_base<R>(
  state: &ShardState,
  work: &crate::state::WorkState,
  read: impl FnOnce(crate::work_files::Base<'_>) -> R,
) -> R {
  let lent = state.greens.get(&work.green);
  read(crate::work_files::Base {
    green: lent.as_deref(),
    green_id: Some(work.green),
    fetched: state.work_home.fetched.as_ref(),
    version: work.base_version,
    entries: Some(&work.entries),
    plane: crate::vcs_store::named_objects::plane(&state.vcs_stores, &state.store.content),
  })
}

/// The refusal for a file of a work whose green is gone: its base cannot be read (§4.16 failure matrix,
/// `UnknownBase`, as the work's submit answers).
pub(crate) fn unreadable_base(work: &crate::state::WorkState) -> Refusal {
  Refusal::UnknownBase {
    green: crate::verbs::to_wire_volume(work.green),
    version: work.base_version,
  }
}

/// Folds `green`'s histories to the reachable floor and **settles** its retention charge to exactly
/// what the engine then holds beyond its current files — the content history and the rejected-result
/// cache (`Green::retained_bytes`) — against the shard's budget (§4.2 all-cost admission: retention
/// charged by the retaining operation; AUD-16). The difference from what the green last charged is
/// charged (`ShardBudget::charge_retention`) or credited (`credit_retention`); the green's charge
/// (`ShardState::green_retention`) is the credit authority, so the accounting balances by
/// construction. `Err(available)` when the budget cannot cover a charge — nothing is then changed
/// but the fold, which only releases.
pub(crate) fn settle_green_retention(state: &mut ShardState, green: DbVolumeId) -> Result<(), u64> {
  settle_green_retention_leaving(state, green, 0)
}

/// [`settle_green_retention`], folding until the green's retention leaves `room` bytes under its cap: what a submit
/// is about to secure (`secure_green_retention`). Folding only to the cap left none, so a green whose readers all
/// kept up was refused `BudgetExceeded { available: 0 }` once its history filled the cap, though everything below
/// the head was foldable (version 34 of `crates/server/tests/green_checkpoint.rs` under a 256 KiB cap, 2026-11-06).
pub(crate) fn settle_green_retention_leaving(
  state: &mut ShardState,
  green: DbVolumeId,
  room: usize,
) -> Result<(), u64> {
  let floor = reachable_floor(state, green);
  let budget = rejected_cache_budget(state);
  let wanted = {
    let Some(mut engine) = state.greens.get_mut(&green) else {
      return Ok(());
    };
    // Oldest-first, only as far as the retention budget needs (the same derived cap the rejected
    // cache is bounded by: one merge byte bound per green) with `room` to spare, never past a live reader's version.
    engine.fold_history_to_budget(floor, budget.saturating_sub(room));
    u64::try_from(engine.retention_charge()).unwrap_or(u64::MAX)
  };
  let charged = state.green_retention.get(&green).copied().unwrap_or(0);
  if wanted > charged {
    // Capacity is claimed as it is needed (A-98), and a green's works, which claim it by their charges, live on other
    // shards (A-247): the green's own retention claims what it charges.
    state.store.make_room(wanted.saturating_sub(charged));
    state
      .store
      .budget
      .charge_retention(wanted.saturating_sub(charged))
      .map_err(|e| match e {
        slates_mem::MemError::BudgetExceeded { available, .. } => available,
        _ => 0,
      })?;
  } else if wanted < charged {
    state
      .store
      .budget
      .credit_retention(charged.saturating_sub(wanted));
  }
  state.green_retention.insert(green, wanted);
  Ok(())
}

/// Secures `bytes` of retention for `green` ahead of a verdict (A-16: the charge is taken **before**
/// the mutation, so a refused charge changes nothing): charged to the shard's budget and recorded on
/// the green's charge, which the settle after the verdict trues up — crediting what the commit did
/// not retain. `Err(available)` when the budget cannot cover it.
pub(crate) fn secure_green_retention(
  state: &mut ShardState,
  green: DbVolumeId,
  bytes: u64,
) -> Result<(), u64> {
  if bytes == 0 {
    return Ok(());
  }
  // The green's own retention cap (the derived merge byte bound) is the first gate: what the settle
  // could not fold under it — history live readers still name — plus this claim must fit, else the
  // claim is refused with the room left. The shard's budget is the second.
  let cap = u64::try_from(rejected_cache_budget(state)).unwrap_or(u64::MAX);
  let charged = state.green_retention.get(&green).copied().unwrap_or(0);
  if charged.saturating_add(bytes) > cap {
    return Err(cap.saturating_sub(charged));
  }
  state.store.make_room(bytes);
  state
    .store
    .budget
    .charge_retention(bytes)
    .map_err(|e| match e {
      slates_mem::MemError::BudgetExceeded { available, .. } => available,
      _ => 0,
    })?;
  let charged = state.green_retention.entry(green).or_insert(0);
  *charged = charged.saturating_add(bytes);
  Ok(())
}

/// Credits everything `green` charged as retention (its destroy): the budget gets the bytes back and
/// the green's charge is forgotten.
pub(crate) fn release_green_retention(state: &mut ShardState, green: DbVolumeId) {
  if let Some(charged) = state.green_retention.remove(&green) {
    state.store.budget.credit_retention(charged);
  }
}

/// What a green holds in memory beyond its durable chain and what it has charged for it
/// (`Daemon::merge_retention`; AUD-16): the engine's retained bytes, the charge on the shard's budget,
/// the fold floor, and the rejected-result cache's entries and evictions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MergeRetention {
  /// The current files' bytes.
  pub content: u64,
  /// The content history retained beyond the current files, as the engine's running total.
  pub history: u64,
  /// The same, recounted from the histories (the balance check).
  pub history_recounted: u64,
  /// The change index's bytes (the paths each version changed, A-264), as the engine's running total.
  pub changes: u64,
  /// The same, recounted from the index (the balance check).
  pub changes_recounted: u64,
  /// The rejected-result cache's bytes.
  pub rejected: u64,
  /// The bytes the green has charged to the shard's budget as retention.
  pub charged: u64,
  /// The version below which the histories are folded.
  pub folded_below: u64,
  /// The rejected-result cache's entries.
  pub rejected_entries: u64,
  /// Rejected results evicted or never retained for want of budget.
  pub rejected_evicted: u64,
}

/// [`MergeRetention`] of `green` on this shard; the default (all zero) for a green this shard does not
/// own.
pub(crate) fn merge_retention(state: &ShardState, green: DbVolumeId) -> MergeRetention {
  let Some(engine) = state.greens.get(&green) else {
    return MergeRetention::default();
  };
  let retained = engine.retained_bytes();
  let (entries, _, evicted) = engine.rejected_cache();
  let as_u64 = |bytes: usize| u64::try_from(bytes).unwrap_or(u64::MAX);
  MergeRetention {
    content: as_u64(retained.content),
    history: as_u64(retained.history),
    history_recounted: as_u64(engine.history_bytes_recounted()),
    changes: as_u64(retained.changes),
    changes_recounted: as_u64(engine.changes_recounted()),
    rejected: as_u64(retained.rejected),
    charged: state.green_retention.get(&green).copied().unwrap_or(0),
    folded_below: engine.folded_below(),
    rejected_entries: as_u64(entries),
    rejected_evicted: evicted,
  }
}

/// A volume's merge role as the catalog records it (§4.4 `Role`); `None` for a plain volume or
/// one with no record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeRole {
  /// A green: the merge target, written only by its merge task.
  Green {
    /// Whether every increment must carry evidence.
    require_evidence: bool,
  },
  /// A work over a green.
  Work {
    /// The green.
    green: DbVolumeId,
  },
}

/// A path as the merge plane keys it: the volume's absolute path without its leading slashes (the
/// form the origin walk produces and the ops document names), so a declaration made with a leading
/// slash and a read without one meet the same entry.
pub(crate) fn canonical_path(path: &str) -> &str {
  path.trim_start_matches('/')
}

/// The merge role of `volume`, or `None` for a plain volume or one with no record.
pub(crate) fn merge_role(state: &ShardState, volume: DbVolumeId) -> Option<MergeRole> {
  let record = state.db.partition().volume(volume)?;
  match record.policy.role {
    Role::Plain => None,
    Role::Green {
      require_evidence, ..
    } => Some(MergeRole::Green { require_evidence }),
    Role::Work { green, .. } => Some(MergeRole::Work { green }),
  }
}

/// The catalog record of any live volume — plain, green or work — or the typed refusal: `NotFound`
/// with no record, `Destroying` for one on its way out, `NotRecovered` for one recovery could not rebuild. (Unlike [`find`], no store slot is needed:
/// a merge volume has none.)
pub(crate) fn find_record(state: &ShardState, volume: VolumeId) -> Result<VolumeRecord, Refusal> {
  // A volume recovery could not rebuild answers why to every verb that reads its record alone, a share among them, as
  // `verbs::find` does for the rest (GAPS, 2026-11-08); only its destroy is served (`verbs::destroy_unrecovered`).
  state.recovered(to_db_volume(volume))?;
  let record = state
    .db
    .partition()
    .volume(to_db_volume(volume))
    .cloned()
    .ok_or(Refusal::NotFound)?;
  if matches!(
    record.state,
    VolumeState::Destroying | VolumeState::Destroyed
  ) {
    return Err(Refusal::Destroying);
  }
  Ok(record)
}

/// The record of a green the verb may read, or the typed refusal (`NotFound`, `Destroying`,
/// `NotGreen`, `Forbidden`).
pub(crate) fn require_green(
  state: &ShardState,
  principal: &Principal,
  green: VolumeId,
  verb: &str,
) -> Result<VolumeRecord, Refusal> {
  let record = find_record(state, green)?;
  if !matches!(record.policy.role, Role::Green { .. }) {
    return Err(Refusal::NotGreen);
  }
  if !rights_of(&record, principal).read {
    return Err(Refusal::Forbidden {
      verb: verb.to_owned(),
    });
  }
  Ok(record)
}

/// The record of a work the verb may act on and its green, or the typed refusal: a green named
/// where a work is expected is `ReadOnlyVolume` when the verb writes (an edit or declaration would
/// write the green) and `NotWork` otherwise (a submit or rebase *of* a green is not a write to it);
/// a plain volume is `NotWork`. The caller needs the write right on the work (its own clone).
pub(crate) fn require_work(
  state: &ShardState,
  principal: &Principal,
  work: VolumeId,
  writes: bool,
  verb: &str,
) -> Result<(VolumeRecord, DbVolumeId), Refusal> {
  let record = find_record(state, work)?;
  let green = match record.policy.role {
    Role::Work { green, .. } => green,
    Role::Green { .. } if writes => return Err(Refusal::ReadOnlyVolume),
    Role::Green { .. } | Role::Plain => return Err(Refusal::NotWork),
  };
  if !rights_of(&record, principal).write {
    return Err(Refusal::Forbidden {
      verb: verb.to_owned(),
    });
  }
  Ok((record, green))
}

/// A store-backed verb a merge volume cannot serve (§4.4 verbs over the volume core), for the
/// typed refusal it gets instead of `NotFound`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreVerb {
  /// `snapshot`: a green's versions are its snapshots and only the merge task makes them.
  Snapshot,
  /// `resize`: a merge volume holds no byte reservation.
  Resize,
  /// `clone`: a work is the clone of a green version (`create_work`).
  Clone,
  /// `land`: a work lands through its green (a green's head lands through its store-backed view, A-774).
  Land,
  /// `destroy_snapshot`, `read_base`, `rewitness`, `pin`: the volume-core and base-plane verbs.
  Base,
  /// `image_build`, `image_merge`: a disk image of a snapshot, and its merge into a clone (A-160).
  Image,
  /// `archive_export`: a snapshot's archive in a volume of its own (A-441).
  Archive,
  /// `archive_import`: the archive file read from a volume's root (A-453).
  ArchiveRead,
}

/// The typed refusal a store-backed `verb` gets on a merge volume, or `None` for a plain volume
/// (the verb proceeds). A green refuses `ReadOnlyVolume` for the verbs that would write it; every
/// other case is `Unsupported` naming the verb and the way to do it.
pub(crate) fn refuse_store_verb(
  state: &ShardState,
  volume: VolumeId,
  verb: StoreVerb,
) -> Option<ReplyBody> {
  let role = merge_role(state, to_db_volume(volume))?;
  let refusal = match (role, verb) {
    (MergeRole::Green { .. }, StoreVerb::Snapshot | StoreVerb::Resize) => Refusal::ReadOnlyVolume,
    (MergeRole::Work { .. }, StoreVerb::Snapshot) => Refusal::Unsupported {
      feature: "snapshot of a work volume: submit it to its green".to_owned(),
    },
    (MergeRole::Work { .. }, StoreVerb::Resize) => Refusal::Unsupported {
      feature: "resize of a work volume: it holds no byte reservation".to_owned(),
    },
    (_, StoreVerb::Clone) => Refusal::Unsupported {
      feature: "clone of a merge volume: create a work over the green".to_owned(),
    },
    (_, StoreVerb::Land) => Refusal::Unsupported {
      feature: "landing a work volume: submit it, then land its green".to_owned(),
    },
    (_, StoreVerb::Base) => Refusal::Unsupported {
      feature: "the volume-core and base-plane verbs on a merge volume".to_owned(),
    },
    (_, StoreVerb::Image) => Refusal::Unsupported {
      feature: "a disk image of a merge volume".to_owned(),
    },
    (_, StoreVerb::Archive) => Refusal::Unsupported {
      feature: "an archive of a merge volume: export a work's clone of its green instead"
        .to_owned(),
    },
    (_, StoreVerb::ArchiveRead) => Refusal::Unsupported {
      feature: "an archive read from a merge volume: write the archive into a plain volume's root"
        .to_owned(),
    },
  };
  Some(refused(refusal))
}

/// [`find`] for a store-backed verb: a merge volume refuses typed for `verb` ([`refuse_store_verb`])
/// before the slot lookup, a plain volume is found (or refused `NotFound`/`Destroying`) as usual.
/// One call, so the store-backed verbs keep their shape.
pub(crate) fn find_store_backed(
  state: &ShardState,
  volume: VolumeId,
  verb: StoreVerb,
) -> Result<(slates_mem::Handle<crate::state::VolumeSlot>, VolumeRecord), Box<ReplyBody>> {
  if let Some(reply) = refuse_store_verb(state, volume, verb) {
    return Err(Box::new(reply));
  }
  find(state, volume)
}

/// The record `attach` admits a volume by: a merge volume's catalog record (it has no store slot),
/// a plain volume's through [`find`] (its slot must be held here).
pub(crate) fn attachable_record(
  state: &ShardState,
  volume: VolumeId,
) -> Result<VolumeRecord, Box<ReplyBody>> {
  match merge_role(state, to_db_volume(volume)) {
    Some(_) => find_record(state, volume).map_err(|refusal| Box::new(refused(refusal))),
    None => find(state, volume).map(|(_, record)| record),
  }
}

/// Captures the origin a green starts from: the complete immutable snapshot `base` names, walked
/// on this shard (the base volume's owner). Refused as [`check_origin_base`] refuses, and the volume core's own
/// refusal for a torn read.
pub(crate) fn seed_origin(
  state: &mut ShardState,
  principal: &Principal,
  base: GreenBase,
) -> Result<Origin, Refusal> {
  let handle = check_origin_base(state, principal, base)?;
  let slot = state.volumes.get(handle).map_err(|_| Refusal::NotFound)?;
  walk_origin(&slot.volume, &state.store, core_snapshot(base.snapshot))
    .map_err(|e| refusal_of_vfs(&e))
}

/// Whether `base` can be a green's origin for `principal`, and the slot of its volume: refused `NotFound` for a volume
/// or snapshot that does not exist here, `Forbidden` without the read right, `ConsistentBaseUnavailable` when the
/// snapshot still depends on the host directory (an overlay not pinned whole before the freeze).
pub(crate) fn check_origin_base(
  state: &mut ShardState,
  principal: &Principal,
  base: GreenBase,
) -> Result<slates_mem::Handle<crate::state::VolumeSlot>, Refusal> {
  let (handle, record) = find(state, base.volume).map_err(|reply| match *reply {
    ReplyBody::Refused { refusal } => refusal,
    _ => Refusal::NotFound,
  })?;
  if !rights_of(&record, principal).read {
    return Err(Refusal::Forbidden {
      verb: "create_green".to_owned(),
    });
  }
  if state
    .db
    .partition()
    .snapshot(record.id, to_db_snapshot(base.snapshot))
    .is_none()
  {
    return Err(Refusal::NotFound);
  }
  let slot = state
    .volumes
    .get_mut(handle)
    .map_err(|_| Refusal::NotFound)?;
  // An overlay's snapshot is judged with its host, so a directory whose listing this daemon has not read since a
  // restart is read now rather than taken for incomplete (A-153's "read again on first use").
  let complete = match slot.host.as_mut() {
    Some(host) => slot
      .volume
      .with_host(host)
      .snapshot_is_complete(&state.store, core_snapshot(base.snapshot)),
    None => slot
      .volume
      .snapshot_is_complete(&state.store, core_snapshot(base.snapshot)),
  };
  match complete {
    Ok(true) => Ok(handle),
    Ok(false) => Err(Refusal::ConsistentBaseUnavailable),
    Err(e) => Err(refusal_of_vfs(&e)),
  }
}

/// The identity a held origin is recorded under and checked against at recovery (A-217): the BLAKE3 of the origin's
/// canonical encoding (`Origin::encode`, sorted and length-prefixed), so the same snapshot walked again reproduces it.
/// Hashed as it is written ([`Origin::identity`]), never gathered into a second copy of the tree first.
pub(crate) fn origin_identity(origin: &Origin) -> [u8; 32] {
  origin.identity()
}

/// The origin a green holds as a reference (A-217), walked again from its base snapshot on this shard a unit at a time
/// ([`OriginWalk::unit`]: a directory's listing or a file's read), so a recovery can end its slice between two (§2.6
/// boot step 2, `crate::recovery_slices`) and an owner making version 0's inputs can end its own (`crate::merge_origin`,
/// A-286). Holds no borrow of the state between steps: each step finds the base volume again.
pub(crate) struct HeldWalk {
  /// The base volume walked.
  volume: DbVolumeId,
  /// The identity the green recorded for its origin, which the finished walk must reproduce.
  identity: [u8; 32],
  /// The walk so far.
  walk: OriginWalk,
  /// The walked origin, once the last unit is done.
  walked: Option<Origin>,
}

impl HeldWalk {
  /// The walk of `held`'s base snapshot, not yet begun: `NotFound` when the base volume is not here.
  pub(crate) fn begin(
    state: &ShardState,
    held: &slates_db::partition::OriginRef,
  ) -> Result<HeldWalk, Refusal> {
    held_base(state, held.volume)?;
    let snapshot = core_snapshot(SnapshotId {
      value: held.snapshot.value,
    });
    Ok(HeldWalk {
      volume: held.volume,
      identity: held.identity,
      walk: OriginWalk::new(snapshot),
      walked: None,
    })
  }

  /// One unit of the walk; true once the whole snapshot is walked.
  pub(crate) fn step(&mut self, state: &ShardState) -> Result<bool, Refusal> {
    if self.walked.is_some() {
      return Ok(true);
    }
    let slot = held_base(state, self.volume)?;
    self.walked = self
      .walk
      .unit(&slot.volume, &state.store)
      .map_err(|e| refusal_of_vfs(&e))?;
    Ok(self.walked.is_some())
  }

  /// The walked origin: `ContentUnavailable` when it is not the one the green was created from, `NotFound` when the
  /// walk was not stepped to its end.
  pub(crate) fn finish(self) -> Result<Origin, Refusal> {
    let (origin, identity) = self.into_walked()?;
    if origin_identity(&origin) != identity {
      return Err(Refusal::ContentUnavailable);
    }
    Ok(origin)
  }

  /// The walked origin with the identity it must reproduce, unchecked, for a caller that hashes it a share at a time
  /// as it writes its canonical bytes (`crate::merge_origin`, A-286) rather than in one call as [`HeldWalk::finish`]
  /// does: `NotFound` when the walk was not stepped to its end.
  pub(crate) fn into_walked(self) -> Result<(Origin, [u8; 32]), Refusal> {
    Ok((self.walked.ok_or(Refusal::NotFound)?, self.identity))
  }
}

/// The base volume a held origin is walked from, on this shard: `NotFound` when it is not here.
fn held_base(state: &ShardState, volume: DbVolumeId) -> Result<&crate::state::VolumeSlot, Refusal> {
  let handle = state.by_id.get(&volume).copied().ok_or(Refusal::NotFound)?;
  state.volumes.get(handle).map_err(|_| Refusal::NotFound)
}

/// Walks a complete snapshot into an [`Origin`]: every file with its bytes, every directory, every
/// mode, every symlink, and every further name of a multiply-linked inode as a hard link to the
/// first name met. Paths are the snapshot's absolute paths without the leading slash, as the ops
/// document names them; the root itself is not an entry. [`OriginWalk`] run to its end, in one call: for a recovery
/// and a checkout; `CreateGreen` steps the walk a slice at a time.
fn walk_origin(
  volume: &Volume,
  store: &Store,
  snapshot: slates_vfs::ids::SnapshotId,
) -> Result<Origin, slates_vfs::error::VfsError> {
  let mut walk = OriginWalk::new(snapshot);
  loop {
    if let Some(origin) = walk.unit(volume, store)? {
      return Ok(origin);
    }
  }
}

/// A walk of a complete snapshot into an [`Origin`] in progress (§4.16 "Green creation", A-217; §4.3 "Bounded work
/// everywhere"): the directories still to list, by path, and the files listed and not yet read, so a walk stepped a
/// slice at a time holds no handle between its slices, as a pin's walk does (`slates_vfs::base::PinWalk`). One unit is
/// one directory's listing or one file's read. It visits what the one-call walk visited, in its order — the
/// directories on one stack, each listing's rows in order — and gives a multiply-linked inode's first name the
/// same way, at the listing that meets it, so the origin, and so a held origin's recorded identity, is the one the
/// one-call walk gave.
#[derive(Debug)]
pub(crate) struct OriginWalk {
  snapshot: slates_vfs::ids::SnapshotId,
  dirs: Vec<String>,
  files: Vec<(String, InodeNo, u64)>,
  first_name: BTreeMap<InodeNo, String>,
  origin: Origin,
}

impl OriginWalk {
  /// A walk of `snapshot` from its root.
  pub(crate) fn new(snapshot: slates_vfs::ids::SnapshotId) -> OriginWalk {
    OriginWalk {
      snapshot,
      dirs: vec![String::new()],
      files: Vec::new(),
      first_name: BTreeMap::new(),
      origin: Origin::default(),
    }
  }

  /// One unit of the walk over `volume`'s snapshot: a file read, else a directory listed; the canonical origin once
  /// the last is done. A snapshot gone meanwhile is the volume core's refusal (`StaleHandle`, `NotFound`).
  pub(crate) fn unit(
    &mut self,
    volume: &Volume,
    store: &Store,
  ) -> Result<Option<Origin>, slates_vfs::error::VfsError> {
    if let Some((path, inode, size)) = self.files.pop() {
      let mut bytes = vec![0u8; usize::try_from(size).unwrap_or(usize::MAX)];
      let read = volume.read_in(store, self.snapshot, inode, 0, &mut bytes)?;
      bytes.truncate(read);
      self.origin.files.push((path, bytes));
      return Ok(None);
    }
    let Some(prefix) = self.dirs.pop() else {
      let mut origin = std::mem::take(&mut self.origin);
      origin.canonicalize();
      return Ok(Some(origin));
    };
    let Child::Dir(dir) = volume.resolve_in(store, self.snapshot, &prefix)?.child else {
      return Err(slates_vfs::error::VfsError::NotDirectory);
    };
    // The listing's files are read one a unit after it, last row first; the rows are met here in order, so the
    // directories stack, the modes and the first names come out as the one-call walk made them.
    let mut listed = Vec::new();
    for row in volume.readdir_in(store, dir)? {
      let path = if prefix.is_empty() {
        row.name.to_owned()
      } else {
        format!("{prefix}/{}", row.name)
      };
      let attrs = volume.stat_in(store, self.snapshot, row.inode)?;
      match row.kind {
        Kind::Dir => {
          self.origin.dirs.push(path.clone());
          self.origin.modes.push((path.clone(), attrs.mode));
          if let Child::Dir(_) = volume.lookup_in(store, dir, row.name)?.child {
            self.dirs.push(path);
          }
        }
        Kind::Fifo | Kind::Socket | Kind::BlockDevice | Kind::CharDevice => {
          if let Some(first) = self.first_name.get(&row.inode) {
            self.origin.hardlinks.push((path, first.clone()));
            continue;
          }
          use slates_merge::special::{SpecialKind, SpecialNode};
          // A device node's number is captured with it (A-294): an inode holds it from its `mknod` on.
          let number = volume
            .device_in(store, self.snapshot, row.inode)?
            .unwrap_or_default();
          let kind = match row.kind {
            Kind::Fifo => SpecialKind::Fifo,
            Kind::Socket => SpecialKind::Socket,
            Kind::BlockDevice => SpecialKind::BlockDevice {
              major: number.major,
              minor: number.minor,
            },
            _ => SpecialKind::CharDevice {
              major: number.major,
              minor: number.minor,
            },
          };
          self.origin.modes.push((path.clone(), attrs.mode));
          self.first_name.insert(row.inode, path.clone());
          self.origin.specials.push((
            path,
            SpecialNode {
              kind,
              uid: attrs.uid,
              gid: attrs.gid,
              atime: attrs.atime,
              mtime: attrs.mtime,
              ctime: attrs.ctime,
              btime: attrs.btime,
            },
          ));
        }
        Kind::Symlink => {
          let target = volume.readlink_in(store, self.snapshot, row.inode)?;
          self.origin.symlinks.push((path, target.into_string()));
        }
        Kind::File => {
          if let Some(first) = self.first_name.get(&row.inode) {
            self.origin.hardlinks.push((path, first.clone()));
            continue;
          }
          self.origin.modes.push((path.clone(), attrs.mode));
          if attrs.nlink > 1 {
            self.first_name.insert(row.inode, path.clone());
          }
          listed.push((path, row.inode, attrs.size));
        }
      }
    }
    listed.reverse();
    self.files.extend(listed);
    Ok(None)
  }
}

/// A read attachment of a green pins its head version (§4.16 "Attachments and versions"); a write
/// attachment refuses `ReadOnlyVolume` — nothing but the merge task writes a green. The attachment
/// is recorded like any other (so `detach` and a restart's reconciliation treat it the same) and
/// its pin kept on this shard.
pub(crate) fn attach_green(
  state: &mut ShardState,
  client_id: u32,
  principal: &Principal,
  record: &VolumeRecord,
  intent: Intent,
  form: &slates_ipc::protocol::AttachRequest,
) -> ReplyBody {
  if intent == Intent::Write {
    return refused(Refusal::ReadOnlyVolume);
  }
  if !rights_of(record, principal).read {
    return forbidden("attach");
  }
  let consumer =
    match crate::verbs::consumer_of(form, client_id, crate::verbs::termed_expiry(state)) {
      Ok(consumer) => consumer,
      Err(refusal) => return refused(refusal),
    };
  let Some(version) = state.greens.get(&record.id).map(|engine| engine.head()) else {
    return refused(Refusal::NotFound);
  };
  // A green pins a version and is read-only (§4.16, D-27): its attachment carries read only, and the
  // mount capability token that lets the consumer mount that pinned view over NFS read-only (§4.13;
  // AUD-01). Refused, never a weak token, if the platform's secure random is unavailable.
  let Some(token) = crate::verbs::mint_mount_token() else {
    return refused(Refusal::BadRequest {
      reason: "secure random unavailable for the mount capability token".to_owned(),
    });
  };
  let attachment = crate::verbs::next_attachment_id(state);
  let now = state.clock.monotonic_ns();
  let op = Op::AttachmentAdded {
    record: AttachmentRecord {
      id: attachment,
      volume: record.id,
      // A host mount of the green is the bridge's attachment, as a plain volume's is (AUD-01).
      consumer,
      snapshot: None,
      form: AttachForm::Root,
      principal: principal.clone(),
      rights: slates_db::catalog::Rights {
        read: true,
        write: false,
        admin: false,
      },
      token,
      mount: None,
    },
  };
  if let Err(e) = state.db.mutate(&mut state.segment, &op, now) {
    return refused(refusal_of_db(&e));
  }
  state.merge.attachments.insert(
    attachment,
    PinnedAttachment {
      green: record.id,
      version,
    },
  );
  // A green attachment is the record form (§4.4): no host mount presents a green, so what is
  // established is the record and the capability is the record transport's (§4.6 A-9).
  let situation = crate::transports::situation(state, &rights_of(record, principal));
  ReplyBody::Attached {
    attachment,
    lease_epoch: None,
    path: None,
    version: Some(version),
    established: slates_ipc::protocol::Established::Record,
    capability: crate::transports::root(&situation),
    token: Some(token),
  }
}

/// Drops the pin an attachment held (its detach, or a destroy of its green).
pub(crate) fn forget_attachment(state: &mut ShardState, attachment: u64) {
  if let Some(pin) = state.merge.attachments.remove(&attachment) {
    // The pin may have been the oldest reachable version: fold the green's histories to the new
    // floor and credit what that releases (a settle after a pin goes only credits).
    let _ = settle_green_retention(state, pin.green);
  }
}

/// `advance(attachment, version?)` (§4.16): re-pins a green attachment to `version`, or to the
/// head, and names the paths the move invalidates — exactly those some version in the span
/// changed. A version past the head, or of a green that is gone, is `UnknownBase`; an attachment
/// that pins no green is `NotGreen`; another principal's is `Forbidden`. Moving to the pinned
/// version itself invalidates nothing. A move backwards is allowed (a reader may re-pin an older
/// version) and invalidates the same span.
pub(crate) fn advance(
  state: &mut ShardState,
  principal: &Principal,
  attachment: u64,
  version: Option<u64>,
) -> ReplyBody {
  // A CLI attachment is renewed by the verb, or refused once its term lapsed (A-230).
  if let Err(refusal) = crate::verbs::use_attachment(state, principal, attachment) {
    return refused(refusal);
  }
  let Some(record) = state.db.partition().attachment(attachment).cloned() else {
    return refused(Refusal::NotFound);
  };
  if &record.principal != principal {
    return forbidden("advance");
  }
  // A snapshot mount moves between snapshots of its volume (AUD-29-76); a green attachment between versions.
  if state.snapshot_views.contains_key(&attachment) {
    return crate::snapshot_view::advance(state, &record, version);
  }
  let Some(pin) = state.merge.attachments.get(&attachment).copied() else {
    return refused(Refusal::NotGreen);
  };
  let Some(engine) = state.greens.get(&pin.green) else {
    return refused(Refusal::UnknownBase {
      green: wire_id(pin.green),
      version: version.unwrap_or(pin.version),
    });
  };
  let target = version.unwrap_or_else(|| engine.head());
  // Past the head, or below the fold floor — a version whose history no live reader could name, so
  // it was folded away (§4.16 "delta retention before folding"; AUD-16) — is not reconstructible:
  // refused as an unknown base rather than served from the value in effect at the floor.
  if target > engine.head() || target < engine.folded_below() {
    return refused(Refusal::UnknownBase {
      green: wire_id(pin.green),
      version: target,
    });
  }
  let (from, to) = if target >= pin.version {
    (pin.version, target)
  } else {
    (target, pin.version)
  };
  let invalidated = engine.changed_between(from, to);
  drop(engine);
  state.merge.attachments.insert(
    attachment,
    PinnedAttachment {
      green: pin.green,
      version: target,
    },
  );
  // A move up may raise the reachable floor: fold and credit what that releases.
  let _ = settle_green_retention(state, pin.green);
  crate::verbs::advanced_reply(target, invalidated)
}

/// Format: the encoded bytes of a `ReadPage` reply beside its page (variant, lengths, total, stamp), with room to
/// spare: what a page leaves of its reply chunk for the header.
const READ_PAGE_HEADER_BYTES: usize = 64;

/// `ReadRange` (§4.12, paged): up to `max` bytes of a file from `offset` at a view, never more than one reply chunk
/// holds, with the file's length and a stamp that changes whenever its bytes at that view may have: a green's
/// version (its bytes there never change), a work's revision, a plain volume's inode change counter.
pub(crate) fn read_range(
  state: &mut ShardState,
  principal: &Principal,
  (volume, path, at): (VolumeId, &str, ReadAt),
  offset: u64,
  max: u64,
) -> ReplyBody {
  read_window(state, principal, (volume, path, at), offset, max, 0)
}

/// The room one page of a read leaves in a client's reply chunk: the most a client-facing `ReadPage` carries.
pub(crate) fn page_room() -> u64 {
  let chunk = usize::try_from(crate::config::bulk_chunk_bytes()).unwrap_or(usize::MAX);
  u64::try_from(chunk.saturating_sub(READ_PAGE_HEADER_BYTES)).unwrap_or(0)
}

/// [`read_range`] with a larger bound: up to `max` bytes, capped at `cap` where it exceeds one page's room — a
/// read-ahead window another node asked for (`RequestBody::ReadWindow`). A `cap` of zero is one page.
pub(crate) fn read_window(
  state: &mut ShardState,
  principal: &Principal,
  (volume, path, at): (VolumeId, &str, ReadAt),
  offset: u64,
  max: u64,
  cap: u64,
) -> ReplyBody {
  let record = match find_record(state, volume) {
    Ok(record) => record,
    Err(refusal) => return refused(refusal),
  };
  if !rights_of(&record, principal).read {
    return forbidden("read");
  }
  let want = max.min(page_room().max(cap));
  let key = canonical_path(path);
  match record.policy.role {
    Role::Green { .. } => read_green_range(state, record.id, key, at, (offset, want)),
    Role::Work { .. } => match at {
      ReadAt::Head => match state.works.get(&record.id) {
        Some(w) => match with_work_base(state, w, |base| w.files.page(base, key, (offset, want))) {
          Ok(Some((bytes, total))) => ReplyBody::ReadPage {
            bytes,
            total,
            stamp: w.revision,
          },
          Ok(None) => refused(Refusal::NotFound),
          Err(_) => refused(unreadable_base(w)),
        },
        None => refused(Refusal::NotFound),
      },
      ReadAt::Version { .. } | ReadAt::Attachment { .. } => refused(Refusal::BadRequest {
        reason: "a work volume has no versions to read at; read its head".to_owned(),
      }),
    },
    Role::Plain => match at {
      ReadAt::Head => read_plain_range(state, volume, path, (offset, want)),
      ReadAt::Version { .. } | ReadAt::Attachment { .. } => refused(Refusal::BadRequest {
        reason: "a plain volume has no green versions; read its head".to_owned(),
      }),
    },
  }
}

/// A green's file page at a view; the resolved version is its stamp.
fn read_green_range(
  state: &ShardState,
  green: DbVolumeId,
  path: &str,
  at: ReadAt,
  range: (u64, u64),
) -> ReplyBody {
  let Some(engine) = state.greens.get(&green) else {
    return refused(Refusal::NotFound);
  };
  let version = match green_version(state, &engine, green, at) {
    Ok(version) => version,
    Err(refusal) => return refused(refusal),
  };
  // A file held by its content-plane object alone is read through the plane (A-760 (b) 4d).
  let plane = crate::vcs_store::named_objects::plane(&state.vcs_stores, &state.store.content);
  match engine.content_page_at(path, version, range) {
    Some((page, total)) => {
      match crate::vcs_store::named_objects::page_of(
        (path, Some((green, version))),
        page,
        range,
        plane.as_ref(),
      ) {
        Ok(bytes) => ReplyBody::ReadPage {
          bytes: bytes.into_owned(),
          total,
          stamp: version,
        },
        // Its windows let go, or not here: refused typed, never read as empty.
        Err(_) => refused(Refusal::ContentUnavailable),
      }
    }
    None => refused(Refusal::NotFound),
  }
}

/// The version a read of a green at `at` serves: the head, a named version no later than it and no earlier than the
/// engine's fold, or an attachment's pinned version; the refusal otherwise.
pub(crate) fn green_version(
  state: &ShardState,
  engine: &slates_merge::engine::Green,
  green: DbVolumeId,
  at: ReadAt,
) -> Result<u64, Refusal> {
  let version = match at {
    ReadAt::Head => engine.head(),
    ReadAt::Version { version } => version,
    ReadAt::Attachment { attachment } => match state.merge.attachments.get(&attachment) {
      Some(pin) if pin.green == green => pin.version,
      Some(_) => {
        return Err(Refusal::BadRequest {
          reason: "the attachment pins another green".to_owned(),
        });
      }
      None => return Err(Refusal::NotFound),
    },
  };
  // A version past the head does not exist yet, and one below the fold no longer can be read: its histories were
  // folded to the value in effect at the floor (and a recovered green starts at its checkpoint, W3), so it would be
  // answered as the floor's state or a file missing (`NotFound` for a file that was there). Unknown either way.
  if version > engine.head() || version < engine.folded_below() {
    return Err(Refusal::UnknownBase {
      green: wire_id(green),
      version,
    });
  }
  Ok(version)
}

/// A plain volume's file page at its head, through the volume core (an overlay reads untouched entries from the
/// host); the inode's change counter is its stamp.
fn read_plain_range(
  state: &mut ShardState,
  volume: VolumeId,
  path: &str,
  (offset, want): (u64, u64),
) -> ReplyBody {
  let (handle, _) = match find(state, volume) {
    Ok(found) => found,
    Err(reply) => return *reply,
  };
  let ShardState { store, volumes, .. } = state;
  let Ok(slot) = volumes.get_mut(handle) else {
    return refused(Refusal::NotFound);
  };
  let mut buffer = vec![0u8; usize::try_from(want).unwrap_or(0)];
  let read = match slot.host.as_mut() {
    Some(host) => {
      let mut overlay = slot.volume.with_host(host);
      overlay.resolve(store, path).and_then(|located| {
        if matches!(located.child, Child::Dir(_)) {
          return Err(slates_vfs::error::VfsError::IsDirectory);
        }
        let observed = overlay.observe(store, located.inode)?;
        let read = overlay.read(store, located.inode, offset, &mut buffer)?;
        Ok((read, observed.attrs.size, observed.change))
      })
    }
    None => slot.volume.resolve(store, path).and_then(|located| {
      if matches!(located.child, Child::Dir(_)) {
        return Err(slates_vfs::error::VfsError::IsDirectory);
      }
      let observed = slot.volume.observe(store, located.inode)?;
      let read = slot
        .volume
        .read(store, located.inode, offset, &mut buffer)?;
      Ok((read, observed.attrs.size, observed.change))
    }),
  };
  match read {
    Ok((read, total, stamp)) => {
      buffer.truncate(read);
      ReplyBody::ReadPage {
        bytes: buffer,
        total,
        stamp,
      }
    }
    Err(e) => refused(refusal_of_vfs(&e)),
  }
}

/// `destroy` of a merge volume, or `None` for a plain one (the store-backed destroy runs). A work
/// is removed with its declared operations; a green with its engine, its pins and its works'
/// ability to merge (their next submit refuses `UnknownBase`, §4.16 failure matrix). Every
/// attachment of the volume is removed. The catalog records the destroy in one step — a merge
/// volume holds no store content to walk in slices — and the caller needs the admin right.
pub(crate) fn destroy_merge_volume(
  state: &mut ShardState,
  principal: &Principal,
  volume: VolumeId,
) -> Option<ReplyBody> {
  let id = to_db_volume(volume);
  merge_role(state, id)?;
  let record = match find_record(state, volume) {
    Ok(record) => record,
    Err(refusal) => return Some(refused(refusal)),
  };
  if !rights_of(&record, principal).admin {
    return Some(forbidden("destroy"));
  }
  let now = state.clock.monotonic_ns();
  // The snapshot a green holds as its origin (A-217), given back once its destroy is recorded.
  let held = state.db.partition().green_origin_ref(id).copied();
  let attachments: Vec<u64> = state
    .db
    .partition()
    .attachments_of(id)
    .iter()
    .map(|attachment| attachment.id)
    .collect();
  for attachment in &attachments {
    if let Err(e) = state.db.mutate(
      &mut state.segment,
      &Op::AttachmentRemoved { id: *attachment },
      now,
    ) {
      return Some(refused(refusal_of_db(&e)));
    }
    state.merge.attachments.remove(attachment);
  }
  let ops = [
    Op::VolumeStateChanged {
      id,
      state: VolumeState::Destroying,
    },
    Op::LeaseReleased { volume: id },
    Op::VolumeDestroyed { id },
  ];
  for op in &ops {
    if let Err(e) = state.db.mutate(&mut state.segment, op, now) {
      return Some(refused(refusal_of_db(&e)));
    }
  }
  // A volume whose name hashes elsewhere gives its alias back there (A-236).
  crate::verbs::release_name_alias(state, id, &record.name);
  crate::verbs::retire_local_tombstones(state);
  // A retired work may have held the oldest reachable version of its green: fold and credit. A
  // destroyed green credits everything it charged as retention.
  // A mounted work's slot goes with it (A-774).
  crate::mounted_work::release(state, id);
  if let Some(work) = state.works.remove(&id) {
    crate::work_charge::release(state, work.charged);
    // The floor goes with it: on this shard in this transaction, elsewhere by a message once it has committed (A-247).
    crate::work_home::tell_floor(state, work.green, id, None);
    let _ = settle_green_retention(state, work.green);
  }
  crate::verbs::release_origin_snapshot(state, held.as_ref());
  // A repository's member is retired from its lineage, what only it held released a node a unit afterwards under the
  // shard's slice (A-575); a lone engine goes whole.
  let removed = crate::repository::retire_member(state, id) || state.greens.remove(&id).is_some();
  if removed {
    state.merge.attachments.retain(|_, pin| pin.green != id);
    release_green_retention(state, id);
    // Nothing of a destroyed green is left to place: its owner-side placement state goes with it, so the
    // maps stay bounded by the greens this shard owns (banned item 8).
    let object = ObjectId(id.bytes);
    state.merge.pending.remove(&object);
    state.merge.placed.remove(&object);
    state.merge.placed_holders.remove(&object);
    // Its version 0's inputs, made or being made (a job being made sees its entry gone and ends, A-286).
    state.merge.origin_inputs.remove(&object);
    // Its versions' increments (chain entry format 6), with the chain that named them, and its checkpoint (A-579).
    let space = &mut crate::content_holder::hold_space(&mut state.store);
    let released = state
      .held_content
      .forget_object(space, object)
      .saturating_add(
        state
          .held_content
          .forget_object(space, checkpoint_object(id)),
      );
    state.count(
      CHAIN_INPUTS_RELEASED,
      u64::try_from(released).unwrap_or(u64::MAX),
    );
  }
  Some(ReplyBody::Destroyed)
}

/// `status` of a merge volume, or `None` for a plain one: the bytes the green's head (or the
/// work's content) holds, its attachments, the head version as the head snapshot number, and the
/// placement the fleet computes for it. A merge volume has no base, so it drifts nowhere.
pub(crate) fn status_merge_volume(
  state: &mut ShardState,
  principal: &Principal,
  volume: VolumeId,
) -> Option<ReplyBody> {
  let id = to_db_volume(volume);
  let role = merge_role(state, id)?;
  let record = match find_record(state, volume) {
    Ok(record) => record,
    Err(refusal) => return Some(refused(refusal)),
  };
  if !rights_of(&record, principal).read {
    return Some(forbidden("status"));
  }
  let (bytes, head) = match role {
    MergeRole::Green { .. } => state.greens.get(&id).map_or((0, 0), |engine| {
      (
        engine.files().map(|(_, bytes)| bytes.len()).sum(),
        engine.head(),
      )
    }),
    MergeRole::Work { .. } => state.works.get(&id).map_or((0, 0), |work| {
      (
        with_work_base(state, work, |base| work.files.sizes(base))
          .iter()
          .map(|(_, len)| *len)
          .sum(),
        work.base_version,
      )
    }),
  };
  let attachments = state.db.partition().attachments_of(id).len();
  let placed = crate::verbs::placed_state(state, &record);
  // The transport report is the host's, the same for a green as for any volume (§4.6 A-9).
  let transports = Box::new(crate::transports::report(&crate::transports::situation(
    state,
    &rights_of(&record, principal),
  )));
  let mut reply = ReplyBody::Status {
    report: Box::new(slates_ipc::protocol::StatusReport {
      transports,
      id: volume,
      name: record.name.clone(),
      referenced_bytes: bytes,
      unique_bytes: bytes,
      lease_epoch: record.lease.as_ref().map(|lease| lease.epoch),
      attachments: u32::try_from(attachments).unwrap_or(u32::MAX),
      head: SnapshotId { value: head },
      drifted: Vec::new(),
      watcher: crate::verbs::WATCHER_MERGE.to_owned(),
      snapshots: u32::try_from(head).unwrap_or(u32::MAX),
      placed,
      nfs_port: u16::try_from(crate::daemon::NFS_PORT.load(std::sync::atomic::Ordering::Acquire))
        .ok()
        .filter(|port| *port != 0),
      // Filled below, in the room the report leaves, as a plain volume's are.
      mounts: Vec::new(),
      mounts_elided: 0,
      drifted_elided: 0,
      // A green or a work volume keeps no op log (its history is the merge engine's), so it has no journal to report.
      journal: slates_ipc::protocol::JournalReport::default(),
      // A merge volume serves no FUSE mount of its own, so nothing is kept for one (U10).
      takeover_kept: 0,
      // A green or a work volume has no base folder (A-299).
      base: None,
      // A green's state is its versions, each committed by its merge record before it is answered (§4.16 "Commit"),
      // not owner-local edits a seal would place; the volume loss window (AC-8.3) does not describe it, so none is
      // reported rather than a zero it was not measured to be.
      loss: slates_ipc::protocol::LossReport::default(),
    }),
  };
  // A mounted work's host mounts, as any volume's (A-774 C1): Windows' unmount finds its drive among the volumes'
  // reported mounts, so a work that reported none could not be unmounted (jupiter r3, 2026-11-21).
  let room = crate::verbs::reply_room(&reply);
  if let ReplyBody::Status { report } = &mut reply {
    (report.mounts, report.mounts_elided) =
      crate::verbs::mounts_of(state, id, room.min(crate::verbs::MOUNTS_REPORT_BYTES));
  }
  Some(reply)
}

// ---------------------------------------------------------------------------------------------
// The fleet half (§4.16 "Commit", "Apply on holders", "Submission"; §4.10 "placed before
// committed"; D-27; AC-8.19/T-8.17): a merge record is the next entry of the green's ledger
// register, sent to its `2f + 1` candidate holders under the owner's host epoch, committed at
// `f + 1` — and issued only once every identity it references is placed. Every holder recomputes
// the version from the placed inputs before accepting the record, and refuses loudly on a mismatch.
//
// Owner side. Each accepted version (and the green's creation, version 0) is a pending record on
// the green's owner shard: the version's head identity, the increment's identity, and the
// placement of its inputs and of the record. The record plane (the control shard's coordinator,
// `crate::fleet::run_record_period`) works each holder's first missing version per green per period, in two steps that never reorder: while the version's inputs — the
// increment's ops document and post-state (or the origin) as one archive — are not placed at `f + 1`
// candidates they are put through the same content exchange the seals use (§4.10, verified on
// arrival, hedged at once to every candidate whose next record it is: the inputs are small); only then does the record ship,
// and only to a candidate that already acknowledged the version before it, so every holder sees the
// chain in order. A record that waits on its inputs is counted (`merge.inputs_unplaced`), the
// non-vacuity counter for placed-before-reference. The pending state is bounded by the chain: the
// bytes are the chain's own durable entries (never a second copy), and an entry leaves once every
// candidate holds it. At `f = 0` the record is placed the moment it is appended (R8: the same
// code, the local hold is the quorum), so a laptop keeps nothing pending.
//
// Holder side. A merge record arrives on its own stream (`MERGE_RECORD_STREAM`), dispatched by
// kind. The holder finds the version's inputs in its content hold (else refuses
// `merge.inputs_unheld` — the record waits), gathers them extent by extent with what it holds of
// them charged to its shard's budget (else refuses `merge.inputs_over_budget` — the record waits;
// A-383), replays them into its replica of the green (an
// engine of its own, at the version before), and compares the replica's head identity with the
// record's: a mismatch is refused, counted (`merge.recompute_mismatch`), printed loudly, and the
// green is never served from this holder again (fatal for the green here; the owner and the other
// holders carry on, Degraded — §4.16 failure matrix); a match accepts the record into the holder's
// acceptor exactly as a head record is, its replica folded where the record says the owner's engine had folded
// (A-385). An out-of-order record (a version past the replica's next)
// is refused and counted; the owner re-ships it once its predecessor is acknowledged.

use std::collections::BTreeSet;

use slates_archive::Archive;
use slates_cluster::content::{chunk_requests, offer_request, raw_chunk_request};
use slates_cluster::{ClusterError, CommitBudget, commit_record_sent_as};
use slates_db::register::{Configuration, HostEpoch, HostId, ObjectId, Placement, Quorum, Record};
use slates_merge::engine::{Green, Increment, Outcome};
use slates_wire::Wire;

use crate::fleet::{Dispatch, LateReplies, return_sessions, take_sessions};
use crate::xshard::call_within;

/// The stream a merge record rides between an owner and a candidate holder (§4.16 "Commit"):
/// its own id, so the holder recomputes before it accepts — never a guess from the bytes.
/// Format: a stream id past every other fleet stream (records 1, promotions 2, content 4–6,
/// configuration 7–8, root 9–10, forwards 11).
pub(crate) const MERGE_RECORD_STREAM: u64 = 12;

/// Counted on the owner each period a merge record waits for its inputs to place before it may
/// be issued (§4.16 "issued only when every identity the version references is placed"): the
/// non-vacuity counter of placed-before-reference.
/// Format: a refusal name in the daemon's status report, alongside the verbs' refusal kinds.
pub(crate) const INPUTS_UNPLACED: &str = "merge.inputs_unplaced";
/// Counted on a holder for each merge record that arrived with the inputs it names (§4.16 "Commit" in one exchange a
/// version): the non-vacuity counter for inputs placed inside the record that references them.
pub(crate) const INPUTS_CARRIED: &str = "merge.inputs_carried";
/// Counted on the owner for each shipment that carried only part of what its targets lacked of a version's inputs,
/// the shipment's bound of them (A-286): the non-vacuity counter of inputs larger than one shipment.
/// Format: a refusal name in the daemon's status report.
pub(crate) const INPUTS_PARTIAL: &str = "merge.inputs.partial";
/// Counted on the owner each time a shipment's answers showed a target holding more of a version's inputs than before
/// (it holds them whole, or lacks fewer chunks), which nudges the record plane for the next shipment (A-286).
/// Format: a refusal name in the daemon's status report.
pub(crate) const INPUTS_PROGRESSED: &str = "merge.inputs.progressed";
/// Counted on the owner for each version placed at the quorum in the same coordinator period it was enqueued in
/// (§4.16 "Commit", A-235): its submit's answer did not wait for the coordinator's period.
pub(crate) const PLACED_WITHIN_PERIOD: &str = "merge.placed_within_period";
/// Counted on the owner for each version placed at the quorum only after one or more coordinator periods began since
/// it was enqueued: the answer waited for the period (every version before A-235, which left it to the next period).
pub(crate) const PLACED_AFTER_PERIODS: &str = "merge.placed_after_periods";
/// Counted on a holder that refused a content put under an injected fault (a test's placement
/// refusal), so a record's wait is shown to be the refusal's doing.
/// Format: a refusal name in the daemon's status report.
pub(crate) const CONTENT_PUT_REFUSED: &str = "merge.content_put_refused";
/// Counted on a holder asked to accept a merge record whose inputs it does not hold; the record
/// waits (`ContentUnavailable`, retryable).
/// Format: a refusal name in the daemon's status report.
pub(crate) const INPUTS_UNHELD: &str = "merge.inputs_unheld";
/// Counted on a holder whose recomputation of a version did not reproduce the record's identity —
/// fatal for the green on that holder (§4.16 "mismatch fatal-and-loud").
/// Format: a refusal name in the daemon's status report.
pub(crate) const RECOMPUTE_MISMATCH: &str = "merge.recompute_mismatch";
/// Counted on a holder that received a version past the next one its replica expects (or a
/// version 0 for a green it already replicates differently); the owner re-ships in order.
/// Format: a refusal name in the daemon's status report.
pub(crate) const OUT_OF_ORDER: &str = "merge.out_of_order";
/// Counted on a holder for each merge record it answered behind (A-918, `ContentMessage::Behind`): a version past what
/// its replica holds that its own ledger cannot bring it to. Format: a counter name.
pub(crate) const BEHIND_ANSWERED: &str = "merge.behind.answered";
/// Counter: a read of a green's chain a holder behind it wanted from its cohort (A-918 B, [`read_chain`]). Format: a
/// counter name in the daemon's status report.
pub(crate) const CHAIN_READ: &str = "merge.behind.chain_read";
/// Counted on an owner for each behind answer a target gave a pending version's record (A-918). Format: a counter name.
pub(crate) const BEHIND_HEARD: &str = "merge.behind.heard";
/// Counted on a holder whose held inputs did not decode as an increment or origin (a corrupt hold).
/// Format: a refusal name in the daemon's status report.
pub(crate) const INPUTS_UNDECODABLE: &str = "merge.inputs_undecodable";
/// Counted on a holder whose shard's budget could not take what recomputing a version from its held inputs holds
/// ([`RECOMPUTE_COPIES`] of their declared size, A-383): the record waits, as for inputs not yet held, and its owner
/// ships it again, so the holder recomputes it once its shard has room.
/// Format: a refusal name in the daemon's status report.
pub(crate) const INPUTS_OVER_BUDGET: &str = "merge.inputs_over_budget";
/// Derived: the copies of a version's inputs a holder's recomputation holds at once (A-383): the bytes gathered from its
/// hold, and the increment decoded from them, whose post-state is a copy of at most as many (`Increment::decode`).
const RECOMPUTE_COPIES: u64 = 2;
/// Counted on a holder, by the versions its replica of a green folded at the floor its owner's record named (A-385):
/// the non-vacuity counter of a replica that keeps no more history than its owner.
/// Format: a refusal name in the daemon's status report.
pub(crate) const REPLICA_FOLDED: &str = "merge.replica.folded";
/// Counted on a holder each time it kept a new durable checkpoint of a green's replica at the committed floor its owner's
/// record named (A-404): the non-vacuity counter of a replica checkpoint.
/// Format: a refusal name in the daemon's status report.
pub(crate) const REPLICA_CHECKPOINTED: &str = "merge.replica.checkpointed";
/// Counted on a holder, by the held inputs its retention released once a new checkpoint let go of the ledger positions
/// that named them (A-404): the non-vacuity counter of a replica that releases what its checkpoint stands for.
/// Format: a refusal name in the daemon's status report.
pub(crate) const REPLICA_COMPACTED_INPUTS: &str = "merge.replica.compacted_inputs";

/// A holder's durable checkpoint of a green's replica (A-404): the version it is at and the checkpoint's encoding
/// (`slates_merge::checkpoint::Checkpoint::encode`), which a rebuild applies to the origin it seeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldCheckpoint {
  /// The version the checkpoint holds the green at.
  pub(crate) at: u64,
  /// The checkpoint, encoded.
  pub(crate) bytes: Vec<u8>,
}

/// Format: a held checkpoint's piece is its version, a little-endian `u64`, then the encoded checkpoint.
const CHECKPOINT_AT_BYTES: usize = size_of::<u64>();

impl HeldCheckpoint {
  /// The piece a held image carries (A-404): the version, then the checkpoint.
  pub(crate) fn to_piece(&self) -> Vec<u8> {
    let mut piece = Vec::with_capacity(CHECKPOINT_AT_BYTES.saturating_add(self.bytes.len()));
    piece.extend_from_slice(&self.at.to_le_bytes());
    piece.extend_from_slice(&self.bytes);
    piece
  }

  /// A held checkpoint from its piece; `None` for a piece shorter than its version or whose checkpoint does not decode.
  pub(crate) fn from_piece(piece: &[u8]) -> Option<HeldCheckpoint> {
    let (at, bytes) = piece.split_first_chunk::<CHECKPOINT_AT_BYTES>()?;
    slates_merge::checkpoint::Checkpoint::decode(bytes).ok()?;
    Some(HeldCheckpoint {
      at: u64::from_le_bytes(*at),
      bytes: bytes.to_vec(),
    })
  }
}

/// Keeps a durable checkpoint of `replica`, this holder's replica of `object`, at `floor`, the newest committed version
/// its owner's record named (A-404), when that is past the checkpoint it keeps: taken before the replica folds, since a
/// checkpoint reads the history at its version, and skipped while the replica has folded past it (a later record names
/// a newer floor). Counted `merge.replica.checkpointed`.
pub(crate) fn checkpoint_replica(
  state: &mut ShardState,
  object: ObjectId,
  replica: &Green,
  floor: u64,
) {
  if floor == 0
    || state
      .merge
      .checkpoints
      .get(&object)
      .is_some_and(|held| held.at >= floor)
  {
    return;
  }
  let Some(checkpoint) = replica.checkpoint(floor) else {
    return;
  };
  state.merge.checkpoints.insert(
    object,
    HeldCheckpoint {
      at: floor,
      bytes: checkpoint.encode(),
    },
  );
  state.merge.checkpoints_changed.insert(object);
  state.count(REPLICA_CHECKPOINTED, 1);
  // What the checkpoint stands for goes (A-404): the ledger's positions after version 0 and below the checkpoint's own,
  // every one committed at f + 1, and then the inputs their versions placed, which nothing names now. Version 0's record
  // and origin, and the checkpoint's own record, stay: a rebuild seeds the origin and checks the checkpoint's identity.
  if let Some(acceptor) = state.holder_records.get_mut(&object) {
    acceptor.compact_ledger_between(object, 1, floor);
  }
  let released = crate::content_retention::retain_object_from(state, object, Some(1));
  state.count(
    REPLICA_COMPACTED_INPUTS,
    u64::try_from(released).unwrap_or(u64::MAX),
  );
}

/// Drops this holder's checkpoint of `object` (A-404), with the green it backs no more: the next publication removes
/// its piece.
pub(crate) fn forget_checkpoint(state: &mut ShardState, object: ObjectId) {
  if state.merge.checkpoints.remove(&object).is_some() {
    state.merge.checkpoints_changed.insert(object);
  }
}

/// Format: the one entry of an inputs archive's manifest — a file holding the version's inputs.
pub(crate) const INPUTS_ENTRY_NAME: &str = "inputs";
/// Format: the mask a test's corruption fault XORs into one inputs byte — every bit flipped, so
/// the corrupted byte can never equal the original whatever its value.
const CORRUPTION_MASK: u8 = 0xff;

/// Counted each pass a version's record waits for its submitting work's catalog record to commit (A-255).
/// Format: a refusal name in the daemon's status report.
pub(crate) const RECORD_AWAITS_WORK_CATALOG: &str = "merge.record.awaits_work_catalog";

/// Counter: a version's record shipment with no session free to any of its targets this pass, so none was sent.
/// Format: a counter name in the daemon's status report.
pub(crate) const RECORD_SHIP_NO_SESSION: &str = "merge.record.ship_no_session";

/// Counter: a merge record a holder answered nothing for, its green refused on this holder for good (a recomputation
/// mismatch, D-27). Format: a counter name in the daemon's status report.
pub(crate) const RECORD_GREEN_REFUSED: &str = "merge.record.green_refused";

/// Counter: a merge record a holder answered nothing for, having no standing to judge it from (`record_standing`).
/// Format: a counter name in the daemon's status report.
pub(crate) const RECORD_NO_STANDING: &str = "merge.record.no_standing";

/// Counter: a version's record shipments sent to their targets. Format: a counter name in the daemon's status report.
pub(crate) const RECORD_SHIPPED: &str = "merge.record.shipped";

/// Counter: the acknowledgements a version's record shipments gathered, the owner's own among them. Format: a counter name
/// in the daemon's status report.
pub(crate) const RECORD_SHIP_ACKS: &str = "merge.record.ship_acks";

/// Counter: a pass over a green with versions pending that shipped none of them because the green's catalog register is
/// not committed (AUD-29-17). Format: a counter name in the daemon's status report.
pub(crate) const GREEN_AWAITS_CATALOG: &str = "merge.green.awaits_catalog";

/// Counter: a pass over a green with versions pending that shipped none of them because its version 0's inputs are not
/// made yet (A-286). Format: a counter name in the daemon's status report.
pub(crate) const GREEN_AWAITS_ORIGIN: &str = "merge.green.awaits_origin";
/// Format: a merge record's magic, "GMRC" little-endian, after the register's class byte: an unversioned record an
/// earlier layout wrote begins with its version number, whose low word is the magic only at version 1,129,467,207.
const RECORD_MAGIC: u32 = u32::from_le_bytes(*b"GMRC");
/// Format: a merge record's format version (A-255: 1 is the first versioned format, with the submit's completion key; 2
/// carries the submitting work beside the key, A-288; 3 carries the owner's fold floor, A-385; 4 its committed floor,
/// A-404; 5 the green's lineage, A-932); a decoder refuses any other.
const RECORD_VERSION: u32 = 5;
/// Format: a merge record's magic and its version are each a little-endian `u32`.
const RECORD_WORD_BYTES: usize = size_of::<u32>();
/// Format: the magic and version before a merge record's value.
const RECORD_FRAME_BYTES: usize = 2 * RECORD_WORD_BYTES;
/// Counted where a merge record of another format version was refused (a peer of another build).
/// Format: a refusal name in the daemon's status report.
pub(crate) const RECORD_VERSION_REFUSED: &str = "merge.record.version_refused";
/// Counted where a merge record's bytes were not its magic, version and one value.
/// Format: a refusal name in the daemon's status report.
pub(crate) const RECORD_MALFORMED: &str = "merge.record.malformed";

/// A merge record's value (§4.16 `MergeRecord`): what the holders recompute against. The
/// increment's bytes are never here (AC-6.5: an increment is a constant-size descriptor); they are
/// the placed inputs the `inputs` identity names. Encoded by the daemon's canonical codec, so two
/// hosts encode one record identically (the acknowledgement binds the record's identity over it).
#[derive(Wire, Clone, Debug, PartialEq, Eq)]
pub struct MergeRecordValue {
  /// The version this record commits.
  pub version: u64,
  /// The increment's identity (all zeros for version 0, which commits the origin).
  pub increment: [u8; 32],
  /// The version the increment was based on (0 for version 0).
  pub base: u64,
  /// The manifest identity of the placed inputs (the increment, or the origin), or none for a
  /// scratch green's version 0 (nothing to place).
  pub inputs: Option<[u8; 32]>,
  /// The green's head identity after this version (`Green::head_identity`).
  pub identity: [u8; 32],
  /// The evidence references the submitter attached (opaque).
  pub evidence: Vec<[u8; 32]>,
  /// The green's mount name, so a successor materializes it under the same name (AUD-14).
  pub name: String,
  /// Whether the green requires evidence on every submit (`Role::Green { require_evidence }`).
  pub require_evidence: bool,
  /// The owning principal, so a successor enforces the same rights.
  pub owner: Principal,
  /// The completion key of the submit that made this version, where a request made it (A-255): the record is the
  /// green's, and RIFL ties a request's completion record to the object it changed ("If the object migrates, then the
  /// completion record must move with it", Lee et al., SOSP 2015, §3). A green's successor records it, so the submit's
  /// resend after a takeover is answered its version. Appended.
  pub completion: Option<SubmitCompletion>,
  /// How the signature of the submit that made this version was judged (A-321), as the version's chain entry records
  /// it: a successor records it with the version, so the version's provenance outlives its owner. `None` for an
  /// unsigned submit and for version 0, which no submit made. Appended.
  pub signature: Option<slates_db::catalog::SignatureVerdict>,
  /// The version below which the owner's engine had folded the green's histories when it made this record (§4.16 "delta
  /// retention before folding", A-385): never past the oldest version a live reader of the green names, so no later
  /// increment is based below it. A holder folds its replica there once it holds this version, so a replica keeps no more
  /// of the green's history than its owner does. 0 for version 0. Appended.
  pub folded_below: u64,
  /// The newest version the owner knew committed when it made this record (A-404): at most the green's checkpoint
  /// floor (`checkpoint_floor`: the reachable floor, below every version still waiting for placement) and below this
  /// version, so every version up to it is placed at `f + 1` and no live reader names one. A holder keeps a durable
  /// checkpoint of its replica there (`checkpoint_replica`). 0 for version 0. Appended.
  pub checkpoint_floor: u64,
  /// The repository whose lineage the green was a member of when its owner made this record, as the owner's catalog
  /// records its join (A-932); `None` for a green standing alone. A holder makes version 0 by it
  /// ([`make_origin_replica`], `crate::merge_origin` on a rebuild): a green standing alone at once, a member by its
  /// membership once the names log's join is held here. Until A-932 a holder took a family id for a member, and every
  /// green made alone has been a family of its own since A-636 part 2b-2, so it waited for a join that never comes.
  /// The id cannot tell the two apart: a green made alone may be adopted as a repository's root later. Appended.
  pub lineage: Option<slates_db::catalog::RepositoryId>,
}

/// A submit's completion key as a merge record carries it ([`MergeRecordValue::completion`]): the client's host, the
/// client and the request's sequence, the key a partition's completion window holds it under; and, for a client on
/// another node than the work's owner, the work the submit was made from, which a green's successor records the
/// completion under (A-288), so the work's route is kept only while a completion that route can reach is held.
#[derive(Wire, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmitCompletion {
  /// The client's host (`HostId.0`): this node for a local client, the authenticated origin for a forwarded one.
  pub origin: u64,
  /// The client.
  pub client: u32,
  /// The request's sequence within the client.
  pub sequence: u32,
  /// The work the submit was made from, for a submit forwarded from another node: not part of the key, the route a
  /// resend under it takes after a takeover (A-255, A-288). `None` for a client of the work's owner's own node: its
  /// resend is served by that node, from the records it made, and never takes the route; if the node is gone, so is it.
  pub work: Option<DbVolumeId>,
}

impl SubmitCompletion {
  /// The key of the request now running on `state`, a submit of `work`, if a request is running
  /// (`ShardState::current_request`); the work is named only for a request another node forwarded here.
  pub(crate) fn of_current(state: &ShardState, work: DbVolumeId) -> Option<SubmitCompletion> {
    let local = state.origin_anchor.0;
    state.current_request.map(|(origin, id)| SubmitCompletion {
      origin,
      client: id.client,
      sequence: id.sequence,
      work: (origin != local).then_some(work),
    })
  }

  /// As the green's chain entry records it.
  pub(crate) fn to_entry(self) -> slates_merge::chain_entry::Completion {
    slates_merge::chain_entry::Completion {
      origin: self.origin,
      client: self.client,
      sequence: self.sequence,
      work: self.work.map(|work| work.bytes),
    }
  }

  /// As a chain entry recorded it.
  pub(crate) fn of_entry(key: slates_merge::chain_entry::Completion) -> SubmitCompletion {
    SubmitCompletion {
      origin: key.origin,
      client: key.client,
      sequence: key.sequence,
      work: key.work.map(|bytes| DbVolumeId { bytes }),
    }
  }
}

impl MergeRecordValue {
  /// The value's canonical bytes, behind the merge register's class byte (`crate::catalog::MERGE_CLASS`): the format's
  /// magic and version, then the value.
  pub fn to_record_bytes(&self) -> Vec<u8> {
    let body = self.to_bytes();
    let mut framed = Vec::with_capacity(RECORD_FRAME_BYTES.saturating_add(body.len()));
    framed.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    framed.extend_from_slice(&RECORD_VERSION.to_le_bytes());
    framed.extend(body);
    crate::catalog::tagged(crate::catalog::MERGE_CLASS, framed)
  }

  /// Parses a record's value, refusing typed: another register class, another format version (a record a build of
  /// another layout wrote, refused whole and never decoded by a second path, CLAUDE.md §2.7), or bytes that are not
  /// exactly one value.
  pub fn decode_record(bytes: &[u8]) -> Result<MergeRecordValue, RecordRefused> {
    let body = crate::catalog::untagged(crate::catalog::MERGE_CLASS, bytes)
      .ok_or(RecordRefused::OtherClass)?;
    let (magic, rest) = body
      .split_first_chunk::<RECORD_WORD_BYTES>()
      .ok_or(RecordRefused::Malformed)?;
    if u32::from_le_bytes(*magic) != RECORD_MAGIC {
      return Err(RecordRefused::Malformed);
    }
    let (version, mut input) = rest
      .split_first_chunk::<RECORD_WORD_BYTES>()
      .ok_or(RecordRefused::Malformed)?;
    let found = u32::from_le_bytes(*version);
    if found != RECORD_VERSION {
      return Err(RecordRefused::Version {
        found,
        expected: RECORD_VERSION,
      });
    }
    let value =
      <MergeRecordValue as Wire>::decode(&mut input).map_err(|_| RecordRefused::Malformed)?;
    if input.is_empty() {
      Ok(value)
    } else {
      Err(RecordRefused::Malformed)
    }
  }

  /// [`Self::decode_record`] for a caller that only asks whether bytes are a merge record of this format: `None` for any
  /// refusal, a record of another version included.
  pub fn from_record_bytes(bytes: &[u8]) -> Option<MergeRecordValue> {
    Self::decode_record(bytes).ok()
  }
}

/// Why bytes are not a merge record of this build's format ([`MergeRecordValue::decode_record`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordRefused {
  /// A register value of another class (a head, a catalog, a tombstone).
  OtherClass,
  /// A merge record of another format version.
  Version {
    /// The version the bytes carry.
    found: u32,
    /// This build's version.
    expected: u32,
  },
  /// A merge record's class whose bytes are not its magic, its version and exactly one value.
  Malformed,
}

impl RecordRefused {
  /// The counter a holder or successor records a refused record under; `None` for another class, which is no refusal.
  pub(crate) fn counter(self) -> Option<&'static str> {
    match self {
      Self::OtherClass => None,
      Self::Version { .. } => Some(RECORD_VERSION_REFUSED),
      Self::Malformed => Some(RECORD_MALFORMED),
    }
  }
}

/// Why a green's recovered history was fenced rather than served (AUD-29-18; §4.16, D-27): every durable
/// chain entry was an acknowledged version, so a replay that cannot reproduce each as an acceptance at its
/// own version would present a shorter or different history under the same id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GreenFence {
  /// The origin (version 0) does not decode.
  OriginCorrupt,
  /// The chain entry for `version` does not decode.
  EntryCorrupt {
    /// The version the entry was acknowledged as.
    version: u64,
  },
  /// The chain entry for `version` names content (A-760) the shard's content plane does not hold.
  ContentMissing {
    /// The version the entry was acknowledged as.
    version: u64,
  },
  /// Replaying the chain entry for `version` did not reach the head identity the entry recorded (A-257).
  IdentityDiverged {
    /// The version the entry was acknowledged as.
    version: u64,
  },
  /// The chain entry for `version` was accepted as another version.
  WrongVersion {
    /// The version the entry was acknowledged as.
    version: u64,
    /// The version the replay accepted it as.
    accepted: u64,
  },
  /// The origin is held as a reference to a base snapshot (A-217) that recovery did not bring back: the base volume
  /// or its snapshot is not on this shard.
  OriginUnavailable,
  /// The green's checkpoint (W3) does not decode, or names another version than the partition holds it at.
  CheckpointCorrupt,
  /// The retention the rebuilt histories hold could not be charged: `short` bytes past the budget.
  Retention {
    /// The bytes the budget could not cover.
    short: u64,
  },
  /// The green was adopted by this node's takeover from its own holder ledger (A-333), and the boot could not rebuild
  /// its engine from that ledger: a record or an input it names is not held here, or the rebuild did not reach the
  /// adopted identity.
  LedgerUnavailable,
  /// The green is a lineage member made at a version of another member that recovery could not rebuild there: fenced or
  /// not rebuilt, or no longer holding that version (§4.17.1 item 4, A-575).
  SourceUnavailable,
}

/// A green's outstanding replication (§4.16, AUD-13). The per-holder ordered positions index
/// has one entry per missing acknowledgement, bounded by the pending records times their candidate
/// count. Selecting the next shipment reads one position per holder, independent of chain length.
#[derive(Default)]
pub struct PendingGreen {
  records: BTreeMap<u64, PendingMergeRecord>,
  owed: BTreeMap<HostId, BTreeSet<u64>>,
}

impl PendingGreen {
  /// What each pending version waits for, for a refused push barrier's log (A-918): its record's candidates,
  /// acknowledgements and joint cohorts, its inputs' acknowledgements, the targets still lacking inputs or building a
  /// replica, and the holders still owed each version. Text, for the log alone, on the refusal's cold path; bounded by
  /// the pending versions times the members.
  pub(crate) fn waits(&self) -> String {
    let versions: Vec<String> = self
      .records
      .iter()
      .map(|(version, pending)| {
        format!(
          "v{version}: record candidates {:?} acked {:?} joint {:?}; inputs acked {:?}; lacking {:?}; building {:?}; \
           behind {:?}; catching up {:?}; shipments {}",
          pending.record.candidates,
          pending.record.acked,
          pending.record.joint,
          pending.inputs.acked,
          pending.lacking.keys().collect::<Vec<_>>(),
          pending.building,
          pending.behind,
          pending.catching_up,
          pending.shipments,
        )
      })
      .collect();
    format!("{versions:?} owed {:?}", self.owed)
  }

  /// The oldest version whose record is not yet placed, if any: its inputs are read from the chain until it is.
  fn oldest(&self) -> Option<u64> {
    self.records.keys().next().copied()
  }

  /// Registers one new position and the holders still owed it. Re-enqueuing a position preserves
  /// its acknowledgements; a pending position's identity never changes (§4.8 Continuity).
  fn insert(&mut self, version: u64, record: PendingMergeRecord) {
    if self.records.contains_key(&version) {
      return;
    }
    for host in &record.record.candidates {
      if !record.record.acked.contains(host) {
        self.owed.entry(*host).or_default().insert(version);
      }
    }
    self.records.insert(version, record);
  }

  /// Re-derives every pending position's placement from `placement`, the owner's current placement of the green: a
  /// position keeps the acknowledgements it gathered (each a durable hold) and is owed to the candidates that still
  /// lack it. A position is enqueued under the configuration the owner holds then, which can be the one-candidate
  /// placement a bootstrap installs before its council grows (§4.8); at `f = 1` that placement can never commit, so
  /// a position kept to it never placed and no submit to the green was answered (the bug record of 2026-11-06). Head
  /// records are placed by the current configuration each period (`fleet::owed_record`); merge records now are too.
  fn retarget(&mut self, placement: &Placement) {
    let mut changed = false;
    for pending in self.records.values_mut() {
      if pending.record.candidates != placement.candidates
        || pending.record.joint != placement.joint
      {
        pending.record = Placement {
          acked: std::mem::take(&mut pending.record.acked),
          mirror_acked: pending.record.mirror_acked.take(),
          ..placement.clone()
        };
        changed = true;
      }
      if pending.inputs.candidates != placement.candidates
        || pending.inputs.joint != placement.joint
      {
        pending.inputs = Placement {
          acked: std::mem::take(&mut pending.inputs.acked),
          mirror_acked: pending.inputs.mirror_acked.take(),
          ..placement.clone()
        };
        changed = true;
      }
    }
    if !changed {
      return;
    }
    for pending in self.records.values_mut() {
      pending
        .lacking
        .retain(|host, _| placement.candidates.contains(host));
    }
    self.owed.clear();
    for (version, pending) in &self.records {
      for host in &pending.record.candidates {
        if !pending.record.acked.contains(host) {
          self.owed.entry(*host).or_default().insert(*version);
        }
      }
    }
  }

  /// Releases each version every candidate holds but the newest, and returns the versions released (A-935, main
  /// 01a20182's rulings of 2026-11-27 17:12 and 17:29). The newest stays pending once held everywhere: a neighbourhood
  /// change retargets it ([`PendingGreen::retarget`]) and ships it to the candidate the change brought in, which answers
  /// `Behind` and reads the chain before it (A-918 B), so the first death's repair window closes with no push. Before, a
  /// version held everywhere was forgotten, and nothing shipped a newcomer the green until a new version did. Bounded:
  /// one version a green this node owns beyond those still owed, its value and placements, dropped with the green (its
  /// destroy) and released once a later version is held everywhere.
  fn release_held(&mut self, local: HostId) -> Vec<u64> {
    let newest = self.records.keys().next_back().copied();
    let held: Vec<u64> = self
      .records
      .iter()
      .filter(|(version, pending)| {
        Some(**version) != newest
          && pending
            .record
            .candidates
            .iter()
            .all(|host| *host == local || pending.record.acked.contains(host))
      })
      .map(|(version, _)| *version)
      .collect();
    for version in &held {
      self.records.remove(version);
    }
    held
  }

  /// One first missing position per remote holder, grouped into the record dispatches that may
  /// share a quorum. A holder cannot skip its own prefix to follow a faster holder.
  ///
  /// The bound on reships (main 01a20182's ruling of 2026-11-27 20:19, §2 item 8): a target is sent at most one version a
  /// pass of the record plane, its first owed, and is owed it until it acknowledges it. So a holder that answers
  /// `Behind`, such as a candidate a death brought in, or one whose replica owes its push and holds a kept version's
  /// record but no replica of it (A-935), is reshipped once a pass while it catches up, and no longer once it holds the
  /// version: single digits a run in the stall red (3 and 9 `Behind` heard). Not once per install of this node: a holder
  /// that answered `Behind` reads the chain (A-918 B) and is accepted only at the owner's next shipment, so holding that
  /// shipment until an install would leave a quiet stretch's newcomer behind for good, the gap A-935 closed.
  fn next(&self, local: HostId) -> BTreeMap<u64, Vec<HostId>> {
    let mut selected = BTreeMap::<u64, Vec<HostId>>::new();
    for (host, versions) in &self.owed {
      if *host != local
        && let Some(version) = versions.first()
      {
        selected.entry(*version).or_default().push(*host);
      }
    }
    selected
  }
}

/// A version's merge record awaiting placement on the green's owner shard.
#[derive(Clone, Debug)]
pub struct PendingMergeRecord {
  /// The record's value.
  pub value: MergeRecordValue,
  /// The inputs' placement so far (the owner holds its own from the start).
  pub inputs: Placement,
  /// The record's placement so far (the owner's own hold is counted by the commit).
  pub record: Placement,
  /// The coordinator period the version was enqueued in (the period of the record plane's latest pass over its owner
  /// shard), or of its first pass when nothing had passed yet: what [`PLACED_WITHIN_PERIOD`] and
  /// [`PLACED_AFTER_PERIODS`] are judged from when the version places. Stamped at the enqueue, so a version the
  /// record plane leaves for its next period counts as having waited for it.
  pub first_period: Option<u64>,
  /// The work whose submit made the version, while its owner holds it in memory (A-255): the record is not shipped
  /// before that work's catalog record is committed at its quorum, so a holder never holds a submit's completion
  /// without the route a resend reaches it by. `None` for a version no submit made (a green's version 0) and for a
  /// record rebuilt at a restart, whose work's catalog was owed before the crash and is still owed by this owner.
  pub work: Option<DbVolumeId>,
  /// What each target that does not hold the inputs whole said it lacks of them: the chunks its stage still owes, as
  /// the content plane's answer to the record's offer named them (A-286). A shipment carries at most its bound of
  /// these, so inputs larger than one shipment cross in several; a target not here is sent the inputs from their
  /// first chunk. Bounded by the candidates times the inputs' chunks; a target leaves once it holds the inputs.
  pub lacking: BTreeMap<HostId, Vec<[u8; 32]>>,
  /// Each target whose replica's build the record waits on, with the build's turns done as its latest answer said
  /// (`ContentMessage::ReplicaBuilding`, A-813's limit): the latest alone, so it holds one word a target; a push's
  /// barrier reads it rising as progress ([`replica_builds_done`]).
  pub building: BTreeMap<HostId, u64>,
  /// Each target that answered it is behind the record (`ContentMessage::Behind`, A-918), with the newest version its
  /// replica holds, `None` for none of the green: the latest answer alone, so it holds one entry a target. Bounded by
  /// the candidates; a target leaves once it acknowledges.
  pub behind: BTreeMap<HostId, Option<u64>>,
  /// Each target that answered it is catching up to the configuration the record names
  /// (`ContentMessage::CatchingUp`, A-936), with the highest such configuration it answered: a push's barrier reads it
  /// rising as movement ([`catching_up_heard`]), so an answer counts once per target, version and configuration, and a
  /// target that keeps answering at one configuration never moves it twice. Bounded by the candidates; a target leaves
  /// once it acknowledges.
  pub catching_up: BTreeMap<HostId, u64>,
  /// When it was enqueued, on the host's monotonic clock: what [`SUBMIT_PLACE`] times its placement from.
  pub enqueued_ns: u64,
  /// The shipments that carried its inputs so far ([`SUBMIT_SHIPMENTS`]): inputs larger than one shipment's bound
  /// cross in several, one a record-plane pass.
  pub shipments: u64,
  /// A later version's inputs archive without its chunks (`merge_origin::inputs_manifest_archive`), made once at its
  /// first shipment that carries inputs ([`INPUTS_MANIFEST_MADE`]): what every shipment offers and names its chunks by,
  /// each chunk cut as a view of the bytes the green's chain holds. Before 2026-11-20 every pass copied the version's
  /// increment out of the chain and rebuilt and hashed its whole archive, so inputs of N shipments cost N times their
  /// bytes in one owner step each (a 64 MiB version: 64 passes of 128 MB copied and 64 MB hashed). Its extents are a
  /// chunk's in 1 MiB of inputs; `None` for version 0, whose origin archive is kept whole while it ships, and until a
  /// shipment needs it.
  pub inputs_manifest: Option<Archive>,
}

/// Counter pairs (how many were timed, and their nanoseconds or their count) of a submit's phases (A-697's measured
/// breakdown, main's ruling of 2026-11-20: the by-reference forward is measured before and after, phase by phase). A
/// mean is the second over the first. On the green's owner: the verdict ([`SUBMIT_JUDGE`]), the chain's append
/// ([`SUBMIT_APPEND`]), the version's placement at the quorum from its enqueue ([`SUBMIT_PLACE`]) and the shipments its
/// inputs took ([`SUBMIT_SHIPMENTS`]); on a holder, the recomputation of a version into its replica
/// ([`SUBMIT_RECOMPUTE`]); and on a holder node submitting its own work (`crate::work_home`), the composition, the
/// verdict computed on its replica, the forward to the owner and the wait for its replica to hold the version.
pub(crate) const SUBMIT_JUDGE: (&str, &str) = ("merge.submit.judge", "merge.submit.judge_ns");
/// See [`SUBMIT_JUDGE`]: the version's increment and verdict appended to the green's chain.
pub(crate) const SUBMIT_APPEND: (&str, &str) = ("merge.submit.append", "merge.submit.append_ns");
/// See [`SUBMIT_JUDGE`]: the retention a submit secures before its verdict, the settle's fold and the reservation's
/// charge (A-803's measure).
pub(crate) const SUBMIT_SECURE: (&str, &str) = ("merge.submit.secure", "merge.submit.secure_ns");
/// See [`SUBMIT_JUDGE`]: from the version's enqueue to its record placed at the quorum, its inputs shipped first.
pub(crate) const SUBMIT_PLACE: (&str, &str) = ("merge.submit.place", "merge.submit.place_ns");
/// See [`SUBMIT_JUDGE`]: the versions placed, and the input shipments they took in all.
pub(crate) const SUBMIT_SHIPMENTS: (&str, &str) =
  ("merge.submit.shipped_versions", "merge.submit.shipments");
/// See [`SUBMIT_JUDGE`]: a holder's recomputation of a version into its replica.
pub(crate) const SUBMIT_RECOMPUTE: (&str, &str) =
  ("merge.submit.recompute", "merge.submit.recompute_ns");

/// Counts one timed phase of `amount` ([`SUBMIT_JUDGE`] and its siblings).
pub(crate) fn count_phase(
  state: &mut ShardState,
  (count, sum): (&'static str, &'static str),
  amount: u64,
) {
  state.count(count, 1);
  state.count(sum, amount);
}

/// Faults a test injects on a holder (never reachable from the wire): refuse every content put
/// (a placement refusal, so a record must wait), or corrupt the next inputs a merge record is
/// recomputed from (so the holder's identity mismatches).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MergeFault {
  /// Refuse every content put while set.
  pub refuse_content_puts: bool,
  /// Corrupt the next inputs recomputed from, once.
  pub corrupt_next_inputs: bool,
  /// Withhold every merge record's acknowledgement while set (the record is neither recomputed nor
  /// accepted; the owner counts no acknowledgement), so a version whose inputs placed still cannot
  /// commit at the quorum (AUD-11).
  pub refuse_records: bool,
  /// Withhold the acknowledgement of every work's catalog record while set (A-255), so a submitting work's catalog
  /// stays uncommitted and the version's merge record must wait for it.
  pub refuse_work_catalogs: bool,
}

/// What a holder holds of a green's replica, for a test to observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HolderMergeState {
  /// The replica's head version, or none when the holder replicates nothing for the green.
  pub version: Option<u64>,
  /// Whether the holder refused the green for good after a recomputation mismatch.
  pub refused: bool,
}

impl MergeShardState {
  /// The version-0 or version-N inputs of `green` as one archive: a manifest with one file named
  /// [`INPUTS_ENTRY_NAME`] over the bytes cut into raw chunks of the inputs chunk size
  /// (`crate::merge_origin::inputs_chunk_bytes`, the archive's largest chunk; A-286), in the canonical form every reader
  /// admits (AUD-29-13: a chunk past the declared maximum is refused; an empty file has no extent). Deterministic: the
  /// manifest identity depends on the bytes, the entry's name and size, the chunk size and the default root metadata
  /// alone — `page` and `created_unix` are informational header fields outside it — and it is
  /// [`Archive::manifest_identity`], the one identity the put, the hold and the record all name (the tree's own identity
  /// is not it since the root's metadata joined the manifest, format minor 2). The same archive a stream of the bytes
  /// pushed in any cut makes (`crate::merge_origin::InputsBuilder`), which is how version 0's origin is archived a share
  /// at a time. Until 2026-09-30 the bytes were one chunk whatever their length, past the maximum the archive declared;
  /// until 2026-11-17 they were cut at the host page, 100,000 to 400,000 extents for a kernel-sized origin.
  pub(crate) fn inputs_archive(bytes: &[u8], created_unix: u64, page: u32) -> Archive {
    crate::merge_origin::InputsBuilder::whole(bytes).finish(created_unix, page)
  }

  /// The identity a merge record names a version's inputs by: the inputs archive's manifest identity —
  /// the root's metadata and the tree (format minor 2) — which is what the owner's put binds and the
  /// holder's hold keys by (`ContentHold::hold`, `archive_of`), so a holder that acknowledged the put
  /// finds the inputs when the record arrives. The tree's own identity is not it: a record naming that
  /// named an archive no holder ever held, and waited `INPUTS_UNHELD` for good
  /// (`docs/bugs/2026-09-16-merge-record-names-inputs-by-the-tree-only-identity.md`).
  /// Format: the archive's 32-byte manifest identity (`Archive::manifest_identity`). The owner names it in the version's
  /// chain entry as it holds the increment ([`hold_increment`], from the manifest it holds); a deferred push's record
  /// (P2), the chain's own bytes, is named by it here.
  fn inputs_identity(bytes: &[u8], page: u32) -> [u8; 32] {
    Self::inputs_archive(bytes, 0, page).manifest_identity()
  }
}

/// Format: a holder node's composed increment held as its version's inputs before its owner commits it (A-697 (1)), the
/// non-vacuity count of [`hold_composed_inputs`].
pub(crate) const INPUTS_HELD_AT_COMPOSE: &str = "merge.inputs.held_at_compose";
/// Format: such a hold the content plane refused (no room): the submit is refused typed, since its owner fetches the
/// increment from this hold (lane (A) 3b).
const INPUTS_HELD_AT_COMPOSE_REFUSED: &str = "merge.inputs.held_at_compose_refused";
/// Format: a version's owner told that the node which composed its increment lacks none of its inputs (A-697 (1)).
pub(crate) const INPUTS_HELD_BY_COMPOSER: &str = "merge.inputs.held_by_composer";
/// Format: the input chunks a version's shipments carried, summed over their targets (A-697 (1)'s red: none to the node
/// that composed the increment).
pub(crate) const INPUTS_CHUNKS_SHIPPED: &str = "merge.inputs.chunks_shipped";

/// Holds `increment`, which this holder node composed and names to its owner (A-697 part c; lane (A) 3b), as the inputs
/// of `green`'s next version (`sequence`, the version this node's replica expects; the owner's offer refreshes the
/// placement to the version it commits): the archive its owner names the version's inputs by
/// ([`MergeShardState::inputs_identity`], whose identity is the bytes' alone), in this node's held content, each chunk
/// copied once from `increment` into its block (`ContentHold::hold_lent`). The owner fetches what it lacks from here by
/// that identity, and the owner's record reaches this node with no chunks (`inputs_held_by`). The identity held, or the
/// refusal at this node's room (`BudgetExceeded`), counted: the submit cannot name content it does not hold.
pub(crate) fn hold_composed_inputs(
  state: &mut ShardState,
  green: DbVolumeId,
  increment: &[u8],
  sequence: u64,
) -> Result<[u8; 32], Refusal> {
  let manifest = crate::merge_origin::inputs_manifest_archive(increment, 0, archive_page(state));
  let held = state.held_content.hold_lent(
    &mut crate::content_holder::hold_space(&mut state.store),
    ObjectId(green.bytes),
    slates_cluster::content::Placed { sequence },
    &manifest,
    increment.chunks(crate::merge_origin::inputs_chunk_bytes().max(1)),
  );
  match held {
    Ok(identity) => {
      state.count(INPUTS_HELD_AT_COMPOSE, 1);
      Ok(identity)
    }
    Err(refusal) => {
      state.count(INPUTS_HELD_AT_COMPOSE_REFUSED, 1);
      Err(match refusal {
        slates_cluster::content::ContentRefusal::NoCapacity { available, .. } => {
          Refusal::BudgetExceeded { available }
        }
        _ => Refusal::ContentUnavailable,
      })
    }
  }
}

/// Tells `green`'s pending `version` that `host`, the node which composed its increment and held it as the version's
/// inputs (`hold_composed_inputs`), lacks none of them: its shipment carries the offer and no chunk, which that node
/// acknowledges from its hold. A node that could not hold them answers the offer with what it lacks, and the next
/// shipment carries that (the content plane's ordinary path).
pub(crate) fn inputs_held_by(
  state: &mut ShardState,
  green: DbVolumeId,
  version: u64,
  host: HostId,
) {
  let Some(pending) = state
    .merge
    .pending
    .get_mut(&ObjectId(green.bytes))
    .and_then(|pending_green| pending_green.records.get_mut(&version))
  else {
    return;
  };
  if pending.inputs.candidates.contains(&host) && !pending.inputs.acked.contains(&host) {
    pending.lacking.insert(host, Vec::new());
    state.count(INPUTS_HELD_BY_COMPOSER, 1);
  }
}

/// A version's merge record as its owner ships it to holders, for a test (P2): its inputs' bytes and the head identity
/// it carries, read as `enqueue_record` reads them.
#[cfg(test)]
pub(crate) fn shipped_for_test(
  state: &mut ShardState,
  green: DbVolumeId,
  version: u64,
) -> Option<(Vec<u8>, [u8; 32])> {
  let inputs = match version_inputs(state, green, version)? {
    InputsAt::Held(held) => increment_of(state, green, &held)?.into_owned(),
    InputsAt::Record(bytes) => bytes.to_vec(),
  };
  let identity = state.greens.lend_mut(&green)?.head_identity();
  Some((inputs, identity))
}

/// Where version `version` of `green` holds its inputs (chain entry format 6): the increment its chain entry names, which
/// this shard's content store holds under the green's object ([`hold_increment`]). None for version 0 (its origin is
/// made a share at a time, `crate::merge_origin`), a folded version or an adopted one.
pub(crate) fn version_inputs(
  state: &ShardState,
  green: DbVolumeId,
  version: u64,
) -> Option<InputsAt<'_>> {
  if version == 0 {
    // Version 0's inputs, a green's origin, are made a share at a time and kept until placed (`crate::merge_origin`,
    // A-286); a scratch green's version 0 has none.
    return None;
  }
  // The chain holds the versions after its checkpoint (W3), or after its adoption by its takeover (A-333); a version
  // folded into a checkpoint has no inputs of its own any more, and `checkpoint_floor` keeps every version whose record
  // waits for them above it. An adopted version's inputs are this node's ledger's, and its records were placed by the
  // departed owner and re-committed by the takeover, so none waits here.
  let held = state.db.partition().green_floor(green);
  let index = usize::try_from(version.checked_sub(held)?.checked_sub(1)?).ok()?;
  let entry = state.db.partition().green_chain(green).get(index)?;
  // A deferred push's version (P2): its record is the inputs, which a holder defers its replica by.
  if slates_merge::push::DeferredPush::is_record(entry) {
    return Some(InputsAt::Record(entry));
  }
  // The record's inputs are the increment a holder judges afresh (§4.16 "Apply on holders"), not what this node resolved:
  // the bytes the entry carries (format 7, A-854), else the increment it names in the content store.
  match slates_merge::chain_entry::placement(entry).ok()? {
    (_, Some(carried)) => Some(InputsAt::Record(carried)),
    (inputs, None) => Some(InputsAt::Held(inputs)),
  }
}

/// Where a version's inputs are ([`version_inputs`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum InputsAt<'a> {
  /// A chain entry's increment, which the content store holds (chain entry format 6).
  Held(slates_merge::chain_entry::Inputs),
  /// The chain's own bytes: a deferred push's record (P2), or the increment a chain entry carries (format 7, A-854).
  Record(&'a [u8]),
}

impl InputsAt<'_> {
  /// The identity the version's merge record names its inputs by.
  fn identity(&self, page: u32) -> [u8; blake3::OUT_LEN] {
    match self {
      InputsAt::Held(inputs) => inputs.identity,
      InputsAt::Record(bytes) => MergeShardState::inputs_identity(bytes, page),
    }
  }
}

/// Format: a version's increment held in its owner shard's content store as the version's inputs before its verdict
/// (lane (A), chain entry format 6): the non-vacuity count of [`hold_increment`].
pub(crate) const INPUTS_HELD_BY_OWNER: &str = "merge.inputs.held_by_owner";
/// Format: a chain entry's increment read from the content store at a replay (a recovery's, a remake's, a re-adoption's):
/// the count that a replay resolved what its entry names.
pub(crate) const CHAIN_INPUTS_RESOLVED: &str = "merge.chain.inputs_resolved";
/// Format: a held increment no chain entry names any more, given back (its version folded into a checkpoint, a refused
/// verdict's, or one a crash left before its entry was appended).
pub(crate) const CHAIN_INPUTS_RELEASED: &str = "merge.chain.inputs_released";

/// What holding a version's increment did ([`hold_increment`]): where its chain entry names it, and whether this hold
/// stored it, so a refused verdict gives back only what it took.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HeldIncrement {
  /// The identity and length the entry names.
  pub(crate) inputs: slates_merge::chain_entry::Inputs,
  /// Whether the content store held it only from this hold.
  pub(crate) fresh: bool,
}

/// Holds `increment`, the encoding of `green`'s next `version`, in this shard's content store under the green's object
/// as the version's inputs archive (lane (A), chain entry format 6): stored once, its chunks copied from `increment` into
/// their blocks, charged against the shard's unpromised capacity like all held content (A-714's rule: the shard's room,
/// never the partition's merge budget), refused typed at the room (`BudgetExceeded`). Taken before the verdict, so an
/// accepted version is always recorded; held until its version folds into a checkpoint ([`release_unnamed_increments`]).
/// Its identity is the one the version's merge record names its inputs by ([`MergeShardState::inputs_identity`]), so the
/// shipment to holders is cut from the same chunks.
pub(crate) fn hold_increment(
  state: &mut ShardState,
  green: DbVolumeId,
  version: u64,
  increment: &[u8],
) -> Result<HeldIncrement, Refusal> {
  let manifest = crate::merge_origin::inputs_manifest_archive(increment, 0, archive_page(state));
  let identity = manifest.manifest_identity();
  let object = ObjectId(green.bytes);
  let fresh = !state.held_content.holds_manifest(object, &identity);
  let held = state.held_content.hold_lent(
    &mut crate::content_holder::hold_space(&mut state.store),
    object,
    slates_cluster::content::Placed { sequence: version },
    &manifest,
    increment.chunks(crate::merge_origin::inputs_chunk_bytes().max(1)),
  );
  match held {
    Ok(_) => {
      state.count(INPUTS_HELD_BY_OWNER, 1);
      Ok(HeldIncrement {
        inputs: slates_merge::chain_entry::Inputs {
          identity,
          len: u64::try_from(increment.len()).unwrap_or(u64::MAX),
        },
        fresh,
      })
    }
    Err(slates_cluster::content::ContentRefusal::NoCapacity { available, .. }) => {
      Err(Refusal::BudgetExceeded { available })
    }
    Err(_) => Err(Refusal::ContentUnavailable),
  }
}

/// [`hold_increment`] taken a unit at a time (A-920 6b: 23.6 ms whole for an import's revision of 9,000 files, debug, one
/// step of its landing's entry): the encoding's chunks hashed into the inputs archive's manifest a copy slice a unit
/// (A-920 7c: a chunk a unit, up to 1 MiB, was 10.4 ms of one step, debug), then its
/// stage opened in the content store under the green's object, the chunks copied in a chunk a unit
/// (`stage_lent_piece`, `hold_lent`'s piece at a time), and the stage completed. The same identity, charges and
/// refusals as [`hold_increment`]; a mid-hold refusal releases its open stage via [`abandon_increment_stage`], and
/// callers that drop an in-progress hold on cancellation must call [`abandon_increment_stage`] so an open stage neither
/// leaks `charged_bytes` nor rejects a lower-sequence retry with `StaleStage`.
///
pub(crate) struct IncrementHold {
  /// The green.
  green: DbVolumeId,
  /// The version whose inputs it holds.
  version: u64,
  /// The manifest's extents hashed so far, one a chunk in order.
  extents: Vec<slates_archive::manifest::Extent>,
  /// The encoding's bytes hashed so far.
  hashed: usize,
  /// Where the chunk being hashed begins in the encoding.
  chunk_start: usize,
  /// The chunk being hashed, its bytes from [`IncrementHold::chunk_start`] to [`IncrementHold::hashed`] so far.
  chunk_hasher: blake3::Hasher,
  /// The manifest's identity once its stage is open, and whether the store held it only from this hold.
  staging: Option<([u8; 32], bool)>,
  /// The chunks copied into the stage so far.
  staged: usize,
}

impl IncrementHold {
  /// A hold of `green`'s `version`'s increment, begun.
  pub(crate) fn begin(green: DbVolumeId, version: u64) -> IncrementHold {
    IncrementHold {
      green,
      version,
      extents: Vec::new(),
      hashed: 0,
      chunk_start: 0,
      chunk_hasher: blake3::Hasher::new(),
      staging: None,
      staged: 0,
    }
  }

  /// Manifest identity of the open stage owned by this hold, if `stage_fetched` has opened one
  /// and it has not yet completed or been abandoned.
  pub(crate) fn opened_manifest(&self) -> Option<[u8; 32]> {
    self.staging.map(|(manifest, _)| manifest)
  }

  /// One unit of the hold of `increment`, the encoding, its chunks hashed `slice` bytes a unit (the caller's copy slice,
  /// `DaemonConfig::copy_slice_bytes`, so a test chooses it): none while units are left; once it ends,
  /// [`hold_increment`]'s answer.
  pub(crate) fn unit(
    &mut self,
    state: &mut ShardState,
    (increment, slice): (&[u8], usize),
  ) -> Option<Result<HeldIncrement, Refusal>> {
    let object = ObjectId(self.green.bytes);
    let Some((manifest, fresh)) = self.staging else {
      let chunk = crate::merge_origin::inputs_chunk_bytes().max(1);
      let chunk_end = self.chunk_start.saturating_add(chunk).min(increment.len());
      if self.hashed < chunk_end {
        // A slice of the chunk hashed a unit; its extent named once the chunk's last slice is.
        let end = self.hashed.saturating_add(slice.max(1)).min(chunk_end);
        if let Some(piece) = increment.get(self.hashed..end) {
          self.chunk_hasher.update(piece);
        }
        self.hashed = end;
        if end == chunk_end {
          let offset = u64::try_from(self.chunk_start).unwrap_or(u64::MAX);
          let identity = *self.chunk_hasher.finalize().as_bytes();
          self.extents.push(crate::merge_origin::inputs_extent_hashed(
            offset,
            chunk_end.saturating_sub(self.chunk_start),
            identity,
          ));
          self.chunk_hasher.reset();
          self.chunk_start = chunk_end;
        }
        return None;
      }
      // The extents cloned, as a checkpoint's hold does: one a chunk of the encoding, so few.
      let archive = crate::merge_origin::inputs_manifest_archive_of(
        self.extents.clone(),
        u64::try_from(increment.len()).unwrap_or(u64::MAX),
        0,
        archive_page(state),
      );
      let identity = archive.manifest_identity();
      let opened = state.held_content.stage_fetched(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
        slates_cluster::content::Placed {
          sequence: self.version,
        },
        &archive,
      );
      return match opened {
        // Held already (the same increment held for this version before): nothing to copy, and nothing of it this
        // hold's to give back.
        Ok(None) => Some(Ok(held_increment(
          state,
          (identity, increment.len()),
          false,
        ))),
        Ok(Some(_)) => {
          self.staging = Some((identity, true));
          None
        }
        Err(refused) => Some(Err(held_refusal(refused))),
      };
    };
    let Some(extent) = self.extents.get(self.staged) else {
      let completed = state.held_content.complete_stage(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
      );
      self.staging = None;
      return Some(
        completed
          .map(|_| held_increment(state, (manifest, increment.len()), fresh))
          .map_err(|refused| {
            abandon_increment_stage(state, self.green, &manifest);
            held_refusal(refused)
          }),
      );
    };
    let start = usize::try_from(extent.offset).unwrap_or(usize::MAX);
    let end = usize::try_from(extent.len).map_or(usize::MAX, |len| start.saturating_add(len));
    let staged = match increment.get(start..end) {
      Some(piece) => state.held_content.stage_lent_piece(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
        &manifest,
        extent.chunk,
        piece,
      ),
      None => Err(slates_cluster::content::ContentRefusal::Unstaged),
    };
    match staged {
      Ok(_) => {
        self.staged = self.staged.saturating_add(1);
        None
      }
      Err(refused) => {
        self.staging = None;
        abandon_increment_stage(state, self.green, &manifest);
        Some(Err(held_refusal(refused)))
      }
    }
  }
}

/// Drops the open increment stage for `green` in `state.held_content` only when its manifest
/// identity matches `manifest`, releasing its manifest block, unreferenced staged chunks, and
/// budget/index charges so a cancelled or failed mid-hold never leaks `charged_bytes`, wedges a
/// lower-sequence retry with `StaleStage`, or drops an unrelated stage on the same green.
pub(crate) fn abandon_increment_stage(
  state: &mut ShardState,
  green: DbVolumeId,
  manifest: &[u8; 32],
) {
  let _ = state.held_content.abandon_stage(
    &mut crate::content_holder::hold_space(&mut state.store),
    ObjectId(green.bytes),
    manifest,
  );
}

/// A held increment of `identity` and `len` bytes, counted: what its chain entry names.
fn held_increment(
  state: &mut ShardState,
  (identity, len): ([u8; 32], usize),
  fresh: bool,
) -> HeldIncrement {
  state.count(INPUTS_HELD_BY_OWNER, 1);
  HeldIncrement {
    inputs: slates_merge::chain_entry::Inputs {
      identity,
      len: u64::try_from(len).unwrap_or(u64::MAX),
    },
    fresh,
  }
}

/// The refusal a hold of an increment answers for the store's: the room's at its capacity, else the content's.
fn held_refusal(refused: slates_cluster::content::ContentRefusal) -> Refusal {
  match refused {
    slates_cluster::content::ContentRefusal::NoCapacity { available, .. } => {
      Refusal::BudgetExceeded { available }
    }
    _ => Refusal::ContentUnavailable,
  }
}

/// What placing a version's increment `increment` in its chain entry did (format 7, A-854): nothing held, so nothing to
/// give back (`fresh` false), named by the identity [`hold_increment`] would have held it under, so its merge record
/// names its inputs alike whichever way they are kept. Counted.
pub(crate) fn carried_increment(state: &mut ShardState, increment: &[u8]) -> HeldIncrement {
  state.count(INPUTS_CARRIED_IN_ENTRY, 1);
  HeldIncrement {
    inputs: slates_merge::chain_entry::Inputs {
      identity: MergeShardState::inputs_identity(increment, archive_page(state)),
      len: u64::try_from(increment.len()).unwrap_or(u64::MAX),
    },
    fresh: false,
  }
}

/// Format: a version's increment carried in its chain entry (format 7, A-854), the non-vacuity count of
/// [`carried_increment`].
pub(crate) const INPUTS_CARRIED_IN_ENTRY: &str = "merge.inputs.carried_in_entry";

/// The encoding of the increment chain entry `entry` of `green` records: the bytes it carries (format 7, A-854), else the
/// ones this shard's content store holds under its inputs ([`increment_of`]). None when neither has it whole.
pub(crate) fn entry_increment<'a>(
  state: &'a ShardState,
  green: DbVolumeId,
  entry: &'a [u8],
) -> Option<std::borrow::Cow<'a, [u8]>> {
  match slates_merge::chain_entry::placement(entry).ok()? {
    (_, Some(carried)) => Some(std::borrow::Cow::Borrowed(carried)),
    (inputs, None) => increment_of(state, green, &inputs),
  }
}

/// [`hold_increment`] for an increment this shard's content store already holds under `inputs` (lane (A) 3b: fetched
/// from the holder that composed it before its verb ran), nothing copied or hashed again: `fresh`, so a refused verdict
/// gives it back unless an entry names it (`release_refused_increment` checks). Not held any more (released since):
/// `Overloaded`, nothing started, and the holder's retry fetches it again.
pub(crate) fn increment_already_held(
  state: &mut ShardState,
  green: DbVolumeId,
  inputs: slates_merge::chain_entry::Inputs,
) -> Result<HeldIncrement, Refusal> {
  if !state
    .held_content
    .holds_manifest(ObjectId(green.bytes), &inputs.identity)
  {
    return Err(Refusal::Overloaded { shard: state.shard });
  }
  state.count(INPUTS_HELD_BY_OWNER, 1);
  Ok(HeldIncrement {
    inputs,
    fresh: true,
  })
}

/// Gives back a refused verdict's increment ([`hold_increment`]) when its hold stored it and no chain entry names it.
pub(crate) fn release_refused_increment(
  state: &mut ShardState,
  green: DbVolumeId,
  held: HeldIncrement,
) {
  if !held.fresh || chain_names(state, green).contains(&held.inputs.identity) {
    return;
  }
  let released = state.held_content.forget_manifest(
    &mut crate::content_holder::hold_space(&mut state.store),
    ObjectId(green.bytes),
    &held.inputs.identity,
  );
  if released {
    state.count(CHAIN_INPUTS_RELEASED, 1);
  }
}

/// The increments `green`'s chain names in the content store: an entry carrying its own (format 7, A-854) names none
/// there, so a copy held for it (a holder's fetched submit) goes at the next fold.
fn chain_names(state: &ShardState, green: DbVolumeId) -> BTreeSet<[u8; 32]> {
  state
    .db
    .partition()
    .green_chain(green)
    .iter()
    .filter_map(|entry| slates_merge::chain_entry::held_inputs(entry).ok().flatten())
    .map(|inputs| inputs.identity)
    .collect()
}

/// Gives back what this shard's content store holds for `green` placed for a version past `floor` that no entry of its
/// chain names (A-714's retention: an increment is held until its version folds into a checkpoint): after a fold, and at
/// recovery, where a crash between an increment's hold and its entry's append left it unnamed. Content placed for a
/// version past `ahead`, the green's head, is a submit's still to be appended and stays; a recovery passes none. What is
/// placed at or below `floor` is not judged: an adopted green's versions there are its takeover's (A-333).
pub(crate) fn release_unnamed_increments(
  state: &mut ShardState,
  green: DbVolumeId,
  floor: u64,
  ahead: Option<u64>,
) -> usize {
  let named = chain_names(state, green);
  let released = state.held_content.retain_placed_from(
    &mut crate::content_holder::hold_space(&mut state.store),
    ObjectId(green.bytes),
    floor.saturating_add(1),
    |identity, placed| named.contains(identity) || ahead.is_some_and(|head| placed.sequence > head),
  );
  if released > 0 {
    state.count(
      CHAIN_INPUTS_RELEASED,
      u64::try_from(released).unwrap_or(u64::MAX),
    );
  }
  released
}

/// The encoding of the increment `entry` names, from this shard's content store (chain entry format 6): lent from its one
/// chunk's block where it is one chunk, else gathered once from its chunks in order. None when the store does not hold it
/// whole for `green`.
pub(crate) fn increment_of<'a>(
  state: &'a ShardState,
  green: DbVolumeId,
  inputs: &slates_merge::chain_entry::Inputs,
) -> Option<std::borrow::Cow<'a, [u8]>> {
  held_bytes(state, ObjectId(green.bytes), &inputs.identity, inputs.len)
}

/// The bytes of the inputs archive this shard's content store holds for `object` under `identity`, `len` long: lent from
/// its one chunk's block where it is one chunk, else gathered once from its chunks in order. None when the store does not
/// hold it whole, or holds another length. What a chain entry's increment ([`increment_of`]) and a checkpoint
/// ([`checkpoint_bytes`]) are read through.
fn held_bytes<'a>(
  state: &'a ShardState,
  object: ObjectId,
  identity: &[u8; 32],
  len: u64,
) -> Option<std::borrow::Cow<'a, [u8]>> {
  let arena = state.store.content.arena();
  let manifest = state.held_content.held_manifest(arena, object, identity)?;
  let extents = inputs_extents(&manifest);
  let piece = |extent: &slates_archive::manifest::Extent| {
    state
      .held_content
      .held_raw(arena, object, identity, &extent.chunk)
      .filter(|bytes| u64::try_from(bytes.len()).ok() == Some(extent.len))
  };
  let bytes = match extents {
    [] => std::borrow::Cow::Borrowed(&[][..]),
    [one] => std::borrow::Cow::Borrowed(piece(one)?),
    several => {
      let mut whole = Vec::with_capacity(usize::try_from(len).ok()?);
      for extent in several {
        whole.extend_from_slice(piece(extent)?);
      }
      std::borrow::Cow::Owned(whole)
    }
  };
  (u64::try_from(bytes.len()).ok() == Some(len)).then_some(bytes)
}

/// The page the inputs archive is chunked at (informational in the header; the identity is the
/// bytes').
pub(crate) fn archive_page(state: &ShardState) -> u32 {
  u32::try_from(state.store.content.page()).unwrap_or(u32::MAX)
}

/// Enqueues the merge record of `green`'s `version` for placement (§4.16 "Commit"), on the green's
/// owner shard, right after the version was appended durably: at `f = 0` the local append is the
/// placement and the record is placed at once; at `f > 0` it waits for the record plane. The
/// inputs' identity is computed from the chain's own bytes, so the record names exactly what a
/// holder will recompute from.
pub(crate) fn enqueue_record(
  state: &mut ShardState,
  green: DbVolumeId,
  version: u64,
  increment: [u8; 32],
  base: u64,
  evidence: Vec<[u8; 32]>,
  (completion, work): (Option<SubmitCompletion>, Option<DbVolumeId>),
) {
  enqueue_record_with(
    state,
    green,
    version,
    (increment, base, evidence, completion),
    work,
    |state| {
      // Lent whether or not it owes a push (P2): an owed version's record carries the base's identity, which a holder's
      // replica owing the same push holds.
      state
        .greens
        .lend_mut(&green)
        .map(|mut engine| engine.head_identity())
        .unwrap_or_default()
    },
  );
}

/// One version's merge record as a recovery replay rebuilt it (§4.16): what its owner enqueued when the version
/// was appended, with the head identity the green had at that version.
pub(crate) struct ReplayedVersion {
  /// The version.
  pub(crate) version: u64,
  /// The increment's identity (zero for version 0, the green's creation).
  pub(crate) increment: [u8; 32],
  /// The version the increment was based on.
  pub(crate) base: u64,
  /// The evidence the increment carried.
  pub(crate) evidence: Vec<[u8; 32]>,
  /// The green's head identity at this version.
  pub(crate) identity: [u8; 32],
  /// The completion key of the submit that made it, as its chain entry recorded it (A-255).
  pub(crate) completion: Option<SubmitCompletion>,
}

/// Enqueues a recovered version's merge record on a restarted owner (§4.16 "Commit", AUD-11): the pending records
/// lived in memory, so without this a version appended before the restart and not yet committed at `f + 1` was never
/// shipped again and a submit waiting on it was never answered (the bug record of 2026-11-07, a version appended
/// before its owner restarted never committed). The record is placed from the configuration the owner holds when it
/// ships, as every pending record is (`PendingGreen::retarget`); a holder that already holds the version acknowledges
/// it again at no cost.
pub(crate) fn enqueue_recovered_record(
  state: &mut ShardState,
  green: DbVolumeId,
  replayed: ReplayedVersion,
) {
  let ReplayedVersion {
    version,
    increment,
    base,
    evidence,
    identity,
    completion,
  } = replayed;
  enqueue_record_with(
    state,
    green,
    version,
    (increment, base, evidence, completion),
    None,
    move |_| identity,
  );
}

/// [`enqueue_record`] with the version's head identity from `identity_of`, asked only for a record that goes to
/// holders.
fn enqueue_record_with(
  state: &mut ShardState,
  green: DbVolumeId,
  version: u64,
  (increment, base, evidence, completion): ([u8; 32], u64, Vec<[u8; 32]>, Option<SubmitCompletion>),
  work: Option<DbVolumeId>,
  identity_of: impl FnOnce(&mut ShardState) -> [u8; 32],
) {
  let object = ObjectId(green.bytes);
  let config = state.fleet.configuration();
  let quorum = config.quorum;
  // The record's placement: joined with the settled cohort while this owner's neighbourhood change is in
  // flight (§4.8 "joint writes"), so every version it commits stays at `f + 1` of the cohort a takeover
  // recovers through.
  let local_hold = Placement {
    acked: vec![state.fleet.host()],
    mirror_acked: None,
    ..config.place(object)
  };
  if local_hold.placed(quorum) {
    // The laptop degenerate (R8): the owner is the quorum, the append was the commit.
    let placed = state.merge.placed.entry(object).or_insert(version);
    *placed = (*placed).max(version);
    if *placed == version {
      state
        .merge
        .placed_holders
        .insert(object, (version, local_hold.acked));
    }
    return;
  }
  // What a successor needs to materialize the green under the same name, policy and rights (AUD-14).
  let (name, require_evidence, owner) = catalog_facts(state, green);
  // The record's identities are what a holder recomputes and compares (§4.16 "Apply on holders"), so
  // they are made only for a record that goes to holders. The laptop's owner is the only holder and
  // answers above: there the head identity, a hash of every byte the green holds, had been made on
  // every accept and dropped (113 of 120 profile samples of a 1,000-file green's submit, 2026-11-04).
  let identity = identity_of(state);
  // The version's provenance (A-321), recorded in the green's engine when its entry became durable.
  let signature = state
    .greens
    .get(&green)
    .and_then(|engine| engine.signature(version))
    .map(crate::signed_work::shipped);
  // Where the engine has folded the green's histories (A-385): its holders fold their replicas there once they hold
  // this version, so no replica keeps more of the green's history than its owner.
  let folded_below = state
    .greens
    .get(&green)
    .map_or(0, |engine| engine.folded_below());
  // The newest version known committed (A-404): never this one, which waits for its placement.
  let committed = checkpoint_floor(state, green).min(version.saturating_sub(1));
  // The green's lineage as this owner's catalog records its join (A-932): every version 0 is enqueued once the green's
  // records, its join among them, are committed.
  let lineage = state
    .db
    .partition()
    .repositories()
    .member(green)
    .map(|member| member.repository);
  let mut value = MergeRecordValue {
    version,
    increment,
    base,
    inputs: None,
    identity,
    evidence,
    name,
    require_evidence,
    owner,
    completion,
    signature,
    folded_below,
    checkpoint_floor: committed,
    lineage,
  };
  // Version 0 of a green over a base names its origin as its inputs: made a share at a time, and the record enqueued
  // once they are (A-286), never walked, encoded and archived in this poll.
  if version == 0 && crate::merge_origin::has_origin(state, green) {
    crate::merge_origin::make_origin_inputs(state, green, value);
    return;
  }
  let page = archive_page(state);
  value.inputs = version_inputs(state, green, version).map(|inputs| inputs.identity(page));
  insert_pending(state, object, value, work);
}

/// The green's mount name, whether it requires evidence, and its owner, as its catalog record holds them: what a
/// successor materializes it under (AUD-14). With no record, an owner no real principal is (host 0 is no node's
/// anchor, every anchor being a hash).
fn catalog_facts(state: &ShardState, green: DbVolumeId) -> (String, bool, Principal) {
  state
    .db
    .partition()
    .volume(green)
    .map(|record| {
      (
        record.name.clone(),
        matches!(
          record.policy.role,
          slates_db::catalog::Role::Green {
            require_evidence: true,
            ..
          }
        ),
        record.owner.clone(),
      )
    })
    .unwrap_or_else(|| {
      (
        String::new(),
        false,
        Principal::Uid {
          host: slates_db::HostId(0),
          uid: 0,
        },
      )
    })
}

/// Puts a version's merge record among those this owner shard owes its candidate holders (§4.16 "Commit"), placed by
/// the configuration it holds now (the record plane re-derives it every pass, `PendingGreen::retarget`), the owner's
/// own hold of the inputs counted, and nudges the record plane. Stamped with the coordinator period it is enqueued in,
/// the record plane's latest pass over this shard (A-235).
pub(crate) fn insert_pending(
  state: &mut ShardState,
  object: ObjectId,
  value: MergeRecordValue,
  work: Option<DbVolumeId>,
) {
  let local = state.fleet.host();
  let shape = state.fleet.configuration().place(object);
  let stamped = (state.merge.coordinator_period > 0).then_some(state.merge.coordinator_period);
  let version = value.version;
  state.merge.pending.entry(object).or_default().insert(
    version,
    PendingMergeRecord {
      value,
      inputs: Placement {
        acked: vec![local],
        mirror_acked: None,
        ..shape.clone()
      },
      record: Placement {
        acked: Vec::new(),
        mirror_acked: None,
        ..shape
      },
      first_period: stamped,
      work,
      lacking: BTreeMap::new(),
      building: BTreeMap::new(),
      behind: BTreeMap::new(),
      catching_up: BTreeMap::new(),
      enqueued_ns: slates_machine::clock::monotonic_ns(),
      shipments: 0,
      inputs_manifest: None,
    },
  );
  nudge_record_plane(state);
}

/// Tells the record plane that this owner shard has merge work it can do now (§4.16 "Commit"): a version to
/// place, or one whose inputs or predecessor were just acknowledged. The coordinator runs the merge plane at once
/// rather than waiting out its period, so a submit's answer waits for the exchange, not for the coordinator
/// (before, every answer at `f > 0` waited out at least one period and usually two, 208 ms at the least: the bug
/// record of 2026-11-06, a submit at `f = 1` waited for the coordinator's period). Only an event that makes new
/// work nudges, so a holder that never answers costs no pass beyond the period's own.
pub(crate) fn nudge_record_plane(state: &mut ShardState) {
  let control = state.shards.first().copied().unwrap_or(state.shard);
  if control == state.shard {
    nudge(state);
  } else {
    crate::xshard::run_on_counted(state.shard, control, nudge);
  }
}

/// Marks the control shard's record plane nudged and wakes the coordinator if it is waiting.
fn nudge(state: &mut ShardState) {
  state.merge.nudged = true;
  if let Some(waker) = state.merge.nudge_waker.take() {
    waker.wake();
  }
}

/// Ready once the record plane has been nudged since it last ran (on the control shard, by the coordinator); the
/// nudge is consumed.
pub(crate) async fn nudged() {
  std::future::poll_fn(|cx| {
    crate::state::with_state(|s| {
      if std::mem::take(&mut s.merge.nudged) {
        std::task::Poll::Ready(())
      } else {
        s.merge.nudge_waker = Some(cx.waker().clone());
        std::task::Poll::Pending
      }
    })
    .unwrap_or(std::task::Poll::Pending)
  })
  .await;
}

/// `await placed(green, region)` (§4.4, §4.16): whether every committed version's merge record
/// is placed at `f + 1` candidates. The mirror scope is refused as it is for every volume at `f =
/// 0` (no mirror exists). `None` for a volume that is not a green.
pub(crate) fn await_placed_green(
  state: &ShardState,
  principal: &Principal,
  volume: VolumeId,
  scope: slates_ipc::protocol::Scope,
) -> Option<ReplyBody> {
  let id = to_db_volume(volume);
  match merge_role(state, id)? {
    MergeRole::Green { .. } => {}
    MergeRole::Work { .. } => {
      return Some(refused(Refusal::Unsupported {
        feature: "await placed on a work volume: submit it to its green".to_owned(),
      }));
    }
  }
  let record = match find_record(state, volume) {
    Ok(record) => record,
    Err(refusal) => return Some(refused(refusal)),
  };
  if !rights_of(&record, principal).read {
    return Some(forbidden("await_placed"));
  }
  if scope == slates_ipc::protocol::Scope::Mirror {
    return Some(refused(Refusal::Unsupported {
      feature: "mirror placement of a green".to_owned(),
    }));
  }
  let head = state.greens.get(&id).map_or(0, |engine| engine.head());
  let placed = state
    .merge
    .placed
    .get(&ObjectId(id.bytes))
    .is_some_and(|version| *version >= head);
  Some(ReplyBody::Placed {
    placed,
    mirror_age_ns: None,
  })
}

/// Whether this version's record must carry its inputs to `targets` (§4.16 "Commit", one exchange a version): some
/// target does not hold them yet. A holder accepts a merge record only once it holds the inputs the record names
/// (`accept_merge_record`), so a record that commits at `f + 1` has its inputs held at `f + 1` by construction —
/// placed before it is referenced, with no separate put ahead of it. A version without inputs (an empty green's
/// creation) never carries any.
fn carries_inputs(pending: &PendingMergeRecord, targets: &[HostId]) -> bool {
  pending.value.inputs.is_some()
    && targets
      .iter()
      .any(|host| !pending.inputs.acked.contains(host))
}

/// Format: a merge shipment's frame count, and each frame's length before it, are little-endian `u32`s.
const SHIPMENT_LENGTH_BYTES: usize = size_of::<u32>();

/// A merge shipment (the bytes a holder is sent on [`MERGE_RECORD_STREAM`]): the record, then the content requests
/// that place its inputs (an offer and its chunks), each frame behind its length.
pub(crate) fn encode_shipment(frames: &[Vec<u8>]) -> Vec<u8> {
  let total = frames.iter().fold(SHIPMENT_LENGTH_BYTES, |sum, frame| {
    sum
      .saturating_add(SHIPMENT_LENGTH_BYTES)
      .saturating_add(frame.len())
  });
  let mut bytes = Vec::with_capacity(total);
  bytes.extend_from_slice(
    &u32::try_from(frames.len())
      .unwrap_or(u32::MAX)
      .to_le_bytes(),
  );
  for frame in frames {
    bytes.extend_from_slice(&u32::try_from(frame.len()).unwrap_or(u32::MAX).to_le_bytes());
    bytes.extend_from_slice(frame);
  }
  bytes
}

/// The frames of a merge shipment, or `None` for bytes that are not one (a count or a length past the bytes, or
/// bytes left over). Hostile input never allocates beyond what the bytes themselves can hold: the count is
/// checked against the bytes before any frame is read.
pub(crate) fn decode_shipment(bytes: &[u8]) -> Option<Vec<&[u8]>> {
  let count = read_length(bytes, 0)?;
  if count > bytes.len() / SHIPMENT_LENGTH_BYTES {
    return None;
  }
  let mut frames = Vec::with_capacity(count);
  let mut at = SHIPMENT_LENGTH_BYTES;
  for _ in 0..count {
    let length = read_length(bytes, at)?;
    let begin = at.checked_add(SHIPMENT_LENGTH_BYTES)?;
    let end = begin.checked_add(length)?;
    frames.push(bytes.get(begin..end)?);
    at = end;
  }
  (at == bytes.len()).then_some(frames)
}

/// The little-endian `u32` length at `at` in `bytes`, as a `usize`.
fn read_length(bytes: &[u8], at: usize) -> Option<usize> {
  let end = at.checked_add(SHIPMENT_LENGTH_BYTES)?;
  let word: [u8; SHIPMENT_LENGTH_BYTES] = bytes.get(at..end)?.try_into().ok()?;
  usize::try_from(u32::from_le_bytes(word)).ok()
}

/// One position owed by at least one candidate this period: the record, with its inputs while a target lacks them.
pub(crate) enum MergeWork {
  /// Ship the record to the candidates that hold the version before it and not this one.
  Ship {
    /// The owner shard the pending record lives on.
    shard: u16,
    /// The green.
    object: ObjectId,
    /// The version.
    version: u64,
    /// The record.
    record: Record,
    /// The candidates to reach this period (in order behind the version before).
    targets: Vec<HostId>,
    /// The version's inputs, while the targets do not hold them: they travel with the record, at most a shipment's
    /// bound of them at a time (A-286).
    inputs: Option<ShipInputs>,
    /// The identity the record names its inputs by, so the targets' answers about them are read against it.
    manifest: Option<[u8; 32]>,
    /// The placement the record commits against: every candidate, and the cohorts joined while the owner's
    /// neighbourhood change is in flight, with nothing acknowledged.
    shape: Placement,
    /// The quorum.
    quorum: Quorum,
  },
  /// Ship a submitting work's catalog register, which a version's record waits for (A-255), now rather than at the
  /// coordinator's next period.
  ShipWorkCatalog(crate::fleet::OwedCatalog),
}

/// Ships the catalog register of each work created on this shard whose catalog is not yet committed (A-255), noting
/// each in `catalogs_owed` so a version waiting for the same catalog does not ship it twice in a pass; forgets each work
/// whose catalog is committed or which has no record any more.
fn ship_new_works_catalogs(
  state: &mut ShardState,
  local: HostId,
  catalogs_owed: &mut std::collections::BTreeSet<DbVolumeId>,
  work: &mut Vec<MergeWork>,
) {
  let owing = std::mem::take(&mut state.merge.works_owing_catalog);
  for submitting in owing {
    if crate::fleet::catalog_committed(state, submitting, local) {
      continue;
    }
    let Some(catalog) = crate::fleet::owed_work_catalog(state, submitting, local) else {
      continue;
    };
    state.merge.works_owing_catalog.insert(submitting);
    if catalogs_owed.insert(submitting) {
      work.push(MergeWork::ShipWorkCatalog(catalog));
    }
  }
}

/// The merge work this shard's greens owe this period (§4.16): each candidate's first missing
/// version, grouped by version so one dispatch can still reach a quorum. Each candidate appears in
/// at most one dispatch per green; input placement precedes that version's record. A lagging holder
/// cannot hold another holder at its own old position (AUD-13).
/// Runs in coordinator period `period`: each version this pass works is stamped with the period it was first worked in,
/// which its placement is judged against ([`PLACED_WITHIN_PERIOD`]).
pub(crate) fn next_merge_work(
  state: &mut ShardState,
  local: HostId,
  period: u64,
) -> Vec<MergeWork> {
  // The plane's live pace over this shard, between its last two passes (a push's barrier window follows it).
  if period != state.merge.coordinator_period {
    let now = slates_rt::futures::now_ns();
    if state.merge.pass_at_ns > 0 {
      state.merge.pass_ns = now.saturating_sub(state.merge.pass_at_ns);
    }
    state.merge.pass_at_ns = now;
  }
  // The period a version enqueued on this shard from now on is stamped with.
  state.merge.coordinator_period = period;
  // A green's version 0 inputs whose task could not be spawned are started again (A-286).
  crate::merge_origin::start_every_owed(state);
  let config = state.fleet.configuration().clone();
  let mut work = Vec::new();
  let mut catalogs_owed = std::collections::BTreeSet::new();
  ship_new_works_catalogs(state, local, &mut catalogs_owed, &mut work);
  // A submit off its green's shard waits here, on its work's shard, for the work's route (A-298): a catalog committed
  // since the last pass runs it again.
  crate::work_home::routes_placed(state);
  let objects: Vec<ObjectId> = state.merge.pending.keys().copied().collect();
  for object in objects {
    // The green's catalog register first (AUD-29-17): a successor that adopted a merge record and no catalog could
    // not say who may use the green, so no record ships before the catalog's current version is committed.
    if !crate::fleet::catalog_committed(state, DbVolumeId { bytes: object.0 }, local) {
      state.count(GREEN_AWAITS_CATALOG, 1);
      continue;
    }
    // Nothing of a green ships while its version 0's inputs are not made (A-286): a holder takes its records in
    // version order, so a later one shipped first would only be refused.
    if crate::merge_origin::inputs_pending(state, object) {
      state.count(GREEN_AWAITS_ORIGIN, 1);
      continue;
    }
    let placement = config.place(object);
    let Some(pending_green) = state.merge.pending.get_mut(&object) else {
      continue;
    };
    pending_green.retarget(&placement);
    let selected = pending_green.next(local);
    for version in selected.keys() {
      if let Some(pending) = pending_green.records.get_mut(version) {
        pending.first_period.get_or_insert(period);
      }
    }
    for (version, targets) in selected {
      ship_version(
        state,
        (&config, local),
        (object, version),
        &targets,
        &mut catalogs_owed,
        &mut work,
      );
    }
  }
  work
}

/// The shipments of `object`'s `version` to `targets` this pass (§4.16 "Commit"): none while the submitting work's
/// catalog is uncommitted (A-255; the catalog ships instead), else one for each group of targets sent the same bytes:
/// the record alone to targets that hold its inputs, and to the rest the record, the offer of its inputs and at most
/// the shipment bound of the chunks each lacks ([`ShipInputs::cut`], A-286).
fn ship_version(
  state: &mut ShardState,
  (config, local): (&Configuration, HostId),
  (object, version): (ObjectId, u64),
  targets: &[HostId],
  catalogs_owed: &mut std::collections::BTreeSet<DbVolumeId>,
  work: &mut Vec<MergeWork>,
) {
  let Some((value, record_shape, submitting, manifest, groups)) = state
    .merge
    .pending
    .get(&object)
    .and_then(|pending_green| pending_green.records.get(&version))
    .map(|pending| {
      (
        pending.value.to_record_bytes(),
        pending.record.clone(),
        pending.work,
        pending.value.inputs,
        ship_groups(pending, targets),
      )
    })
  else {
    return;
  };
  // The submitting work's catalog record before the record that carries its completion (A-255): a successor
  // answers a resend only through the work's catalog, which names the green, so no holder takes the completion
  // before the route is committed. A destroyed work's catalog owes nothing. A work on another shard has no record
  // here, so this passes: its shard asked for the verdict only once its catalog was committed (A-298).
  if let Some(submitting) =
    submitting.filter(|submitting| !crate::fleet::catalog_committed(state, *submitting, local))
  {
    state.count(RECORD_AWAITS_WORK_CATALOG, 1);
    // Shipped in this pass, once however many of its versions wait: its commit nudges the next pass.
    if catalogs_owed.insert(submitting)
      && let Some(catalog) = crate::fleet::owed_work_catalog(state, submitting, local)
    {
      work.push(MergeWork::ShipWorkCatalog(catalog));
    }
    return;
  }
  let record = Record {
    owner: local,
    object,
    sequence: version,
    epoch: record_epoch(state, config, object),
    generation: config.version,
    value,
  };
  if version > 0 && groups.keys().any(|carry| *carry != Carry::Record) {
    make_inputs_manifest(state, object, version);
  }
  let shipments = cut_shipments(state, (object, version), groups);
  let carrying = shipments
    .iter()
    .filter(|(_, inputs)| inputs.is_some())
    .count();
  if let Some(pending) = state
    .merge
    .pending
    .get_mut(&object)
    .and_then(|pending_green| pending_green.records.get_mut(&version))
  {
    pending.shipments = pending
      .shipments
      .saturating_add(u64::try_from(carrying).unwrap_or(u64::MAX));
  }
  for (targets, inputs) in shipments {
    if let Some(inputs) = &inputs {
      state.count(INPUTS_UNPLACED, 1);
      let chunks =
        u64::try_from(inputs.chunks.len().saturating_mul(targets.len())).unwrap_or(u64::MAX);
      state.count(INPUTS_CHUNKS_SHIPPED, chunks);
      if !inputs.whole {
        state.count(INPUTS_PARTIAL, 1);
      }
    }
    work.push(MergeWork::Ship {
      shard: state.shard,
      object,
      version,
      record: record.clone(),
      targets,
      inputs,
      manifest,
      shape: Placement {
        acked: Vec::new(),
        ..record_shape.clone()
      },
      quorum: config.quorum,
    });
  }
}

/// The epoch `object`'s records are written at: the host's — or, for a green this node **took over**, the takeover's
/// promotion epoch (`placed_heads`, moved here with the green; AUD-14): the holders raised their fence for the
/// departed owner's bumped epoch, and a record below it is refused `StaleEpoch`, which is what left a taken-over green's
/// next version unable to commit. A restart forgets `placed_heads`; the green's record keeps the promotion epoch its
/// adoption was made at (A-333, `fleet::promotion_epoch`), so a restarted successor writes there still.
fn record_epoch(state: &ShardState, config: &Configuration, object: ObjectId) -> HostEpoch {
  let placed = state
    .placed_heads
    .get(&object)
    .map_or(config.host_epoch, |placed| placed.epoch);
  let promoted = crate::fleet::promotion_epoch(state, object).unwrap_or(config.host_epoch);
  HostEpoch(config.host_epoch.0.max(placed.0).max(promoted.0))
}

/// What one merge shipment carries to a group of targets (A-286).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Carry {
  /// The record alone: the targets hold its inputs whole, or it names none.
  Record,
  /// The record and its inputs from their first chunk: what the targets lack of them is not known yet.
  Inputs,
  /// The record and these of its inputs' chunks, which the targets said they lack.
  Lacking(Vec<[u8; 32]>),
}

/// `targets` grouped by what a shipment of `pending` carries to each: a target that holds the inputs gets the record
/// alone ([`carries_inputs`]); the rest, the chunks each said it lacks, or every chunk while it has said nothing. The
/// usual case, every target fresh or every target holding the inputs, is one group, so a version still commits in one
/// exchange (A-244).
fn ship_groups(pending: &PendingMergeRecord, targets: &[HostId]) -> BTreeMap<Carry, Vec<HostId>> {
  let mut groups: BTreeMap<Carry, Vec<HostId>> = BTreeMap::new();
  for host in targets {
    let carry = if !carries_inputs(pending, std::slice::from_ref(host)) {
      Carry::Record
    } else {
      pending
        .lacking
        .get(host)
        .map_or(Carry::Inputs, |lacking| Carry::Lacking(lacking.clone()))
    };
    groups.entry(carry).or_default().push(*host);
  }
  groups
}

/// Each group's targets with the inputs its shipment carries, cut from the version's inputs archive — version 0's as
/// its job made it (A-286), a later version's from its chain entry — made once for every group. A group whose inputs
/// cannot be had (the green destroyed, its entry gone) gets no shipment: nothing is left to place.
fn cut_shipments(
  state: &ShardState,
  (object, version): (ObjectId, u64),
  groups: BTreeMap<Carry, Vec<HostId>>,
) -> Vec<(Vec<HostId>, Option<ShipInputs>)> {
  let bound = shipment_bound(state);
  let source = if !groups.keys().any(|carry| *carry != Carry::Record) {
    None
  } else if version == 0 {
    crate::merge_origin::made_archive(state, object).map(InputsSource::Whole)
  } else {
    let manifest = state
      .merge
      .pending
      .get(&object)
      .and_then(|pending_green| pending_green.records.get(&version))
      .and_then(|pending| pending.inputs_manifest.as_ref());
    manifest
      .zip(version_inputs(
        state,
        DbVolumeId { bytes: object.0 },
        version,
      ))
      .map(|(manifest, inputs)| InputsSource::Lent {
        manifest,
        held: match inputs {
          InputsAt::Held(inputs) => {
            LentChunks::Held(HeldChunks::of(state, object, inputs.identity))
          }
          InputsAt::Record(bytes) => LentChunks::Bytes(bytes),
        },
      })
  };
  groups
    .into_iter()
    .filter_map(|(carry, targets)| {
      let lacking = match carry {
        Carry::Record => return Some((targets, None)),
        Carry::Inputs => None,
        Carry::Lacking(lacking) => Some(lacking),
      };
      source.as_ref().map(|source| {
        (
          targets,
          Some(ShipInputs::cut(
            source,
            (object, version),
            lacking.as_deref(),
            bound,
          )),
        )
      })
    })
    .collect()
}

/// Format: a later version's inputs archive made without its chunks for its shipments, once a version
/// ([`PendingMergeRecord::inputs_manifest`]): the non-vacuity count that a version crossing in several shipments is
/// archived once, not once a shipment.
pub(crate) const INPUTS_MANIFEST_MADE: &str = "merge.inputs.manifest_made";

/// Makes `version`'s inputs manifest on its pending record if it has none yet ([`PendingMergeRecord::inputs_manifest`]):
/// the manifest the owner's content store holds the version's increment by (chain entry format 6), nothing copied but the
/// manifest. A version whose inputs the chain no longer names gets none, and its shipments then carry no inputs, as before.
fn make_inputs_manifest(state: &mut ShardState, object: ObjectId, version: u64) {
  let made = state
    .merge
    .pending
    .get(&object)
    .and_then(|pending_green| pending_green.records.get(&version))
    .is_some_and(|pending| pending.inputs_manifest.is_some());
  if made {
    return;
  }
  let page = archive_page(state);
  let Some(manifest) = version_inputs(state, DbVolumeId { bytes: object.0 }, version).and_then(
    |inputs| match inputs {
      InputsAt::Held(inputs) => {
        state
          .held_content
          .held_manifest(state.store.content.arena(), object, &inputs.identity)
      }
      InputsAt::Record(bytes) => Some(crate::merge_origin::inputs_manifest_archive(bytes, 0, page)),
    },
  ) else {
    return;
  };
  if let Some(pending) = state
    .merge
    .pending
    .get_mut(&object)
    .and_then(|pending_green| pending_green.records.get_mut(&version))
  {
    pending.inputs_manifest = Some(manifest);
    state.count(INPUTS_MANIFEST_MADE, 1);
  }
}

/// Where a shipment's inputs come from: version 0's origin archive, kept whole while it ships (A-286); or a later
/// version's manifest with its chunks lent from the blocks the owner's content store holds them in
/// ([`InputsSource::Lent`]).
enum InputsSource<'a> {
  /// An archive holding its chunks.
  Whole(&'a Archive),
  /// An archive's manifest, its chunks lent.
  Lent {
    /// The archive without its chunks.
    manifest: &'a Archive,
    /// Where its chunks are.
    held: LentChunks<'a>,
  },
}

/// Where a lent source's chunks are: the content store's blocks (a chain entry's increment, format 6), or ranges of the
/// chain's own bytes (a deferred push's record, P2).
enum LentChunks<'a> {
  Held(HeldChunks<'a>),
  Bytes(&'a [u8]),
}

/// A version's inputs as the owner's content store holds them (chain entry format 6): each raw chunk lent from its block.
struct HeldChunks<'a> {
  hold: &'a slates_cluster::content::ContentHold,
  arena: &'a slates_mem::arena::ChunkArena,
  object: ObjectId,
  identity: [u8; 32],
}

impl<'a> HeldChunks<'a> {
  fn of(state: &'a ShardState, object: ObjectId, identity: [u8; 32]) -> HeldChunks<'a> {
    HeldChunks {
      hold: &state.held_content,
      arena: state.store.content.arena(),
      object,
      identity,
    }
  }

  /// The raw bytes of `chunk`, lent.
  fn piece(&self, chunk: &[u8; 32]) -> Option<&'a [u8]> {
    self
      .hold
      .held_raw(self.arena, self.object, &self.identity, chunk)
  }
}

impl InputsSource<'_> {
  /// The archive whose manifest the shipment offers.
  fn archive(&self) -> &Archive {
    match self {
      InputsSource::Whole(archive)
      | InputsSource::Lent {
        manifest: archive, ..
      } => archive,
    }
  }

  /// Each chunk's raw length by its identity.
  fn sizes(&self) -> BTreeMap<[u8; 32], u64> {
    match self {
      InputsSource::Whole(archive) => archive
        .chunks
        .iter()
        .map(|chunk| (chunk.identity, chunk.raw_len))
        .collect(),
      InputsSource::Lent { manifest, .. } => inputs_extents(manifest)
        .iter()
        .map(|extent| (extent.chunk, extent.len))
        .collect(),
    }
  }

  /// The chunk requests of `batch`, in its order: a held archive's from its chunks; a lent one's encoded straight from
  /// each chunk's block in the content store, nothing copied first.
  fn requests(&self, (object, version): (ObjectId, u64), batch: &[[u8; 32]]) -> Vec<Vec<u8>> {
    match self {
      InputsSource::Whole(archive) => chunk_requests(archive, object, version, batch),
      InputsSource::Lent { manifest, held } => {
        let identity = manifest.manifest_identity();
        let extents = inputs_extents(manifest);
        batch
          .iter()
          .filter_map(|chunk| {
            let raw = match held {
              LentChunks::Held(held) => held.piece(chunk)?,
              LentChunks::Bytes(bytes) => {
                let extent = extents.iter().find(|extent| extent.chunk == *chunk)?;
                let start = usize::try_from(extent.offset).ok()?;
                let end = start.checked_add(usize::try_from(extent.len).ok()?)?;
                bytes.get(start..end)?
              }
            };
            Some(raw_chunk_request((object, version), &identity, chunk, raw))
          })
          .collect()
      }
    }
  }
}

/// The extents an inputs archive's manifest names (its one file's, `merge_origin`'s shape), or none for another shape.
fn inputs_extents(archive: &Archive) -> &[slates_archive::manifest::Extent] {
  match &archive.manifest {
    slates_archive::manifest::Node::Directory(entries) => {
      match entries.first().map(|entry| &entry.node) {
        Some(slates_archive::manifest::Node::File(extents)) => extents,
        _ => &[],
      }
    }
    _ => &[],
  }
}

/// Derived: the most inputs bytes one merge shipment carries (A-286) — what a holder verifies against their identities
/// in one slice of its step quantum, as this owner measures a slice for itself (`DaemonConfig::archive_slice_bytes`:
/// half the quantum at the measured BLAKE3 rate). At least one chunk always goes, so inputs past the bound cross in
/// several shipments and a holder serves each in about a slice; an ordinary submit's increment is far below it and still
/// crosses whole in one exchange (A-244).
fn shipment_bound(state: &ShardState) -> u64 {
  state.config.archive_slice_bytes().max(1)
}

/// The inputs one merge shipment carries (§4.16 "Commit", A-286): the content plane's offer of the version's inputs
/// archive, and the chunk requests of at most a shipment's bound of the chunks its targets lack.
pub(crate) struct ShipInputs {
  /// The offer: the inputs archive's manifest, with no chunks.
  offer: Vec<u8>,
  /// The chunk requests, in the archive's reference order.
  chunks: Vec<Vec<u8>>,
  /// Whether these are every chunk the targets lack; else the shipment carries a part, and later ones the rest.
  whole: bool,
}

impl ShipInputs {
  /// The shipment of `archive`, `version`'s inputs of `object`, to targets that lack `lacking` of its chunks (every one
  /// when `None`): the offer, and in reference order the chunks they lack up to `bound` bytes — at least one, so a
  /// shipment always carries something they lack.
  fn cut(
    source: &InputsSource<'_>,
    (object, version): (ObjectId, u64),
    lacking: Option<&[[u8; 32]]>,
    bound: u64,
  ) -> ShipInputs {
    let archive = source.archive();
    let wanted: Option<BTreeSet<[u8; 32]>> =
      lacking.map(|lacking| lacking.iter().copied().collect());
    let sizes = source.sizes();
    let mut batch = Vec::new();
    let mut carried = 0u64;
    let mut owed = 0usize;
    for chunk in archive.referenced_chunks() {
      if wanted
        .as_ref()
        .is_some_and(|wanted| !wanted.contains(&chunk))
      {
        continue;
      }
      owed = owed.saturating_add(1);
      let size = sizes.get(&chunk).copied().unwrap_or(0);
      // In order and without gaps: once one chunk is past the bound, none after it goes this time.
      let next_in_order = batch.len().saturating_add(1) == owed;
      if next_in_order && (batch.is_empty() || carried.saturating_add(size) <= bound) {
        carried = carried.saturating_add(size);
        batch.push(chunk);
      }
    }
    ShipInputs {
      offer: offer_request(archive, object, version),
      chunks: source.requests((object, version), &batch),
      whole: batch.len() == owed,
    }
  }
}

/// One period of the merge record plane for the greens `shard` owns, run on the control shard by
/// `crate::fleet::run_record_period` after the seals and heads: each holder's first missing version this
/// period is dispatched over the holders' borrowed sessions, and the acknowledgements are recorded
/// back on the owner shard.
pub(crate) async fn run_merge_period(
  origin: u16,
  shard: u16,
  local: HostId,
  budget: CommitBudget,
  in_flight: &mut Vec<Dispatch>,
) {
  // The coordinator period this pass runs in, read on the control shard, where the coordinator counts them.
  let period = crate::state::with_state(|s| s.merge.coordinator_period).unwrap_or(0);
  let work = call_within(
    origin,
    shard,
    move |s| next_merge_work(s, local, period),
    crate::daemon::HEARTBEAT_NS,
  )
  .await
  .unwrap_or_default();
  for item in work {
    let dispatch = match item {
      MergeWork::Ship {
        shard,
        object,
        version,
        record,
        targets,
        inputs,
        manifest,
        shape,
        quorum,
      } => {
        ship_record(
          origin,
          shard,
          local,
          (object, version, record, (inputs, manifest)),
          targets,
          shape,
          quorum,
          (budget, period),
        )
        .await
      }
      MergeWork::ShipWorkCatalog(catalog) => {
        let shipped = crate::fleet::ship_owed_catalog(origin, local, &catalog, budget).await;
        // A placement that came back is recorded on the catalog's owner shard ahead of the next pass's question there,
        // which this wakes, so the version that waited for it ships at once. Only that nudges, as only an event that
        // makes new work does ([`nudge_record_plane`]): a ship that found no session, or that the runtime refused, sent
        // nothing, and a pass run at once would only ship it again, with nothing awaited between, for good. Before, every
        // ship nudged: on windows-11-arm a work made while its catalog's candidates had no session held the control
        // shard inside its record plane's poll until the watchdog ended the process (g251, diag-g251-spin-3), and the
        // sessions, whose tasks run on that shard, could never come. Such a ship waits for the coordinator's next
        // period. A refused borrow loses this wake and is counted; the coordinator's next period still ships the version.
        if shipped.recorded {
          let _ = crate::state::with_state_counted(nudge_record_plane);
        }
        shipped.dispatch
      }
    };
    if let Some(dispatch) = dispatch {
      in_flight.push(dispatch);
    }
  }
}

/// The inputs a version's record travels with, while its targets lack them (A-286): the shipment, and the identity the
/// record names its inputs by, so the targets' answers about them are read against it.
type VersionInputs = (Option<ShipInputs>, Option<[u8; 32]>);

/// Ships a version's record to its targets over [`MERGE_RECORD_STREAM`] through the owner's own
/// acceptor at `f + 1` — with its inputs (the content exchange's offer and at most a shipment's bound of the chunks the
/// targets lack, A-286) in the same message while the targets lack them, so a version commits in one exchange — and
/// records every acknowledgement on the owner shard: the version is placed once the distinct acknowledgements reach the
/// quorum, each acknowledging holder holds its inputs, and its entry leaves the pending map once every remote candidate
/// holds it. What each target that did not acknowledge answered about the inputs is recorded too
/// ([`record_inputs_answers`]), so the next shipment carries what it still lacks.
#[allow(clippy::too_many_arguments)]
async fn ship_record(
  origin: u16,
  shard: u16,
  local: HostId,
  (object, version, record, (inputs, manifest)): (ObjectId, u64, Record, VersionInputs),
  targets: Vec<HostId>,
  shape: Placement,
  quorum: Quorum,
  (budget, period): (CommitBudget, u64),
) -> Option<Dispatch> {
  let holders = take_sessions("fleet.lent_to.ship_record", |host| targets.contains(&host));
  if holders.is_empty() {
    let _ = crate::state::with_state_counted(|s| s.count(RECORD_SHIP_NO_SESSION, 1));
    return None;
  }
  let taken: Vec<HostId> = holders.iter().map(|(host, _)| *host).collect();
  let carried = inputs.is_some();
  let mut frames = vec![record.encode()];
  if let Some(inputs) = inputs {
    frames.push(inputs.offer);
    frames.extend(inputs.chunks);
  }
  let committed = commit_record_sent_as(
    MERGE_RECORD_STREAM,
    local,
    crate::fleet::owner_hold(),
    &shape,
    &record,
    encode_shipment(&frames),
    quorum,
    holders,
    budget,
  )
  .await;
  let dispatch = Dispatch::new(
    taken,
    &committed.reusable,
    committed.stragglers,
    LateReplies::Discard,
  );
  return_sessions(committed.reusable);
  let placement = match committed.outcome {
    Ok(placement) => Some(placement),
    Err(ClusterError::Uncertain { placement } | ClusterError::NotPlaced { placement }) => {
      Some(placement)
    }
    Err(_) => None,
  };
  let answers = committed.answers;
  crate::xshard::run_on_counted(origin, shard, move |s| {
    s.count(RECORD_SHIPPED, 1);
    if let Some(placement) = placement.as_ref() {
      s.count(
        RECORD_SHIP_ACKS,
        u64::try_from(placement.acked.len()).unwrap_or(u64::MAX),
      );
    }
    if let Some(placement) = placement {
      record_merge_acks_in(s, local, object, version, placement, quorum, period);
    }
    record_behind_answers(s, (object, version), &answers);
    record_inputs_answers(s, (object, version, manifest), answers, carried);
  });
  Some(dispatch)
}

/// Records each target that answered `version`'s record of `object` behind (A-918, `ContentMessage::Behind`) on its
/// pending record, counted [`BEHIND_HEARD`], so a refused barrier names it and the catch-up reads it; a target that
/// acknowledged leaves. A record no longer pending records nothing.
fn record_behind_answers(
  state: &mut ShardState,
  (object, version): (ObjectId, u64),
  answers: &[(HostId, Vec<u8>)],
) {
  let mut heard = 0u64;
  let mut catching_up = 0u64;
  if let Some(pending) = state
    .merge
    .pending
    .get_mut(&object)
    .and_then(|pending_green| pending_green.records.get_mut(&version))
  {
    pending
      .behind
      .retain(|host, _| !pending.record.acked.contains(host));
    pending
      .catching_up
      .retain(|host, _| !pending.record.acked.contains(host));
    for (host, answer) in answers {
      match slates_cluster::content::ContentMessage::decode(answer) {
        Ok(slates_cluster::content::ContentMessage::Behind {
          object: behind,
          sequence,
          reached,
        }) if behind == object && sequence == version => {
          pending.behind.insert(*host, reached);
          heard = heard.saturating_add(1);
        }
        Ok(slates_cluster::content::ContentMessage::CatchingUp {
          object: catching,
          sequence,
          generation,
        }) if catching == object && sequence == version => {
          note_catching_up(
            &mut pending.catching_up,
            *host,
            generation,
            &mut catching_up,
          );
        }
        _ => {}
      }
    }
  }
  state.count(BEHIND_HEARD, heard);
  state.count(CATCHING_UP_HEARD, catching_up);
}

/// Notes `host` catching up to `generation` for a pending version ([`PendingMergeRecord::catching_up`], A-936): kept only
/// where it rises, so the barrier's movement counts once per target, version and configuration; `rose` counts each rise.
fn note_catching_up(
  catching: &mut BTreeMap<HostId, u64>,
  host: HostId,
  generation: u64,
  rose: &mut u64,
) {
  let held = catching.entry(host).or_insert(0);
  if generation > *held {
    *held = generation;
    *rose = rose.saturating_add(1);
  }
}

/// Counter: a target's catching-up answer to a pending merge record that rose past the configuration it last answered
/// ([`record_behind_answers`], A-936). Format: a counter name in the daemon's status report.
const CATCHING_UP_HEARD: &str = "merge.catching_up.heard";

/// The configurations every target catching up to one of `object`'s pending records answered, summed (A-936): it rises
/// only as a target answers a newer configuration than it last did, and a push's barrier reads it as movement
/// (`crate::state_log::push_progress`), as it reads a replica build's turns.
pub(crate) fn catching_up_heard(state: &ShardState, object: ObjectId) -> u64 {
  state.merge.pending.get(&object).map_or(0, |pending| {
    pending
      .records
      .values()
      .flat_map(|record| record.catching_up.values())
      .fold(0u64, |sum, generation| sum.saturating_add(*generation))
  })
}

/// Records what each target that did not acknowledge `version`'s record answered about its inputs, `manifest` (§4.16
/// "Commit", A-286; the holder's side is `inputs_held` and the offer asked again): a content acknowledgement bound to
/// the inputs means it holds them whole, so its next shipment is the record alone; the content plane's missing set for
/// the offer names the chunks it still lacks, which its next shipment carries up to the bound; and a target sent the
/// record alone that answered neither no longer holds them whole, so the next shipment offers them again. A target
/// newly holding the inputs, or lacking fewer of them, nudges the record plane, so a large origin's shipments follow
/// each other at once; a target whose answer did not move waits for the coordinator's period, so one that keeps
/// refusing chunks costs no pass beyond the period's own. A record with no inputs, or no longer pending, records
/// nothing.
fn record_inputs_answers(
  state: &mut ShardState,
  (object, version, manifest): (ObjectId, u64, Option<[u8; 32]>),
  answers: Vec<(HostId, Vec<u8>)>,
  carried: bool,
) {
  let Some(manifest) = manifest else {
    return;
  };
  let Some(pending) = state
    .merge
    .pending
    .get_mut(&object)
    .and_then(|pending_green| pending_green.records.get_mut(&version))
  else {
    return;
  };
  let mut progress = false;
  for (host, answer) in answers {
    match slates_cluster::content::ContentMessage::decode(&answer) {
      Ok(slates_cluster::content::ContentMessage::Ack(ack))
        if ack.holder == host && ack.binds(object, version, &manifest) =>
      {
        pending.lacking.remove(&host);
        if pending.inputs.candidates.contains(&host) && !pending.inputs.acked.contains(&host) {
          pending.inputs.acked.push(host);
          progress = true;
        }
      }
      Ok(slates_cluster::content::ContentMessage::Missing {
        object: offered,
        sequence,
        manifest: named,
        missing,
      }) if offered == object && sequence == version && named == manifest => {
        progress |= pending
          .lacking
          .get(&host)
          .is_none_or(|before| missing.len() < before.len());
        pending.inputs.acked.retain(|held| *held != host);
        pending.lacking.insert(host, missing);
      }
      // A target that holds the inputs and waits on its replica's build (A-813's limit): its latest progress kept.
      Ok(slates_cluster::content::ContentMessage::ReplicaBuilding {
        object: waiting,
        sequence,
        slices_done,
      }) if waiting == object && sequence == version => {
        pending.lacking.remove(&host);
        pending.building.insert(host, slices_done);
      }
      _ if !carried => {
        pending.inputs.acked.retain(|held| *held != host);
        pending.lacking.remove(&host);
      }
      _ => {}
    }
  }
  if progress {
    state.count(INPUTS_PROGRESSED, 1);
    nudge_record_plane(state);
  }
}

/// Whether every green this shard owns has its newest version's merge record held by `f + 1` of its cohort in
/// the current neighbourhood (§4.8 "the newest committed record is held by f+1 of the new candidates";
/// [`slates_db::register::Configuration::placed_on_current`]): by the
/// holders that acknowledged the version [`MergeShardState::placed`] names, or — for a green this node took
/// over — by the acknowledgements of its adoption the record plane recorded. A green whose newest version has
/// not placed yet is not. A holder can accept a merge record only once it holds every version before it
/// (§4.16 "Apply on holders"), and a new candidate holds none, so a green whose current cohort has fewer than
/// `f + 1` holders of its history keeps its owner's change unsettled — joint writes go on, the settled cohort
/// stays the one a takeover recovers through — until the owed ledger-prefix transfer (GAP-A9-7) ships the
/// history. True with no green.
pub(crate) fn greens_placed_on_current_cohort(state: &ShardState) -> bool {
  let config = state.fleet.configuration();
  state.greens.iter().all(|(id, green)| {
    let object = ObjectId(id.bytes);
    let head = green.head();
    let holders = state
      .merge
      .placed_holders
      .get(&object)
      .filter(|(version, _)| *version == head)
      .map(|(_, holders)| holders.as_slice())
      .or_else(|| {
        state
          .placed_heads
          .get(&object)
          .filter(|placed| placed.sequence == head)
          .map(|placed| placed.placement.acked.as_slice())
      });
    holders.is_some_and(|holders| config.placed_on_current(object, holders))
  })
}

/// Merges a round's acknowledgements into the version's pending record (never overwriting them: each
/// holder's acceptance is durable there), marks the version placed once the quorum holds, and drops
/// the entry once every remote candidate acknowledged it.
/// [`record_merge_acks`] for acknowledgements gathered in coordinator period `period`: a version they newly place is
/// counted [`PLACED_WITHIN_PERIOD`] when it was enqueued in that same period, else
/// [`PLACED_AFTER_PERIODS`] (§4.16 "Commit", A-235: an answer that waited for the coordinator's period).
fn record_merge_acks_in(
  state: &mut ShardState,
  local: HostId,
  object: ObjectId,
  version: u64,
  placement: Placement,
  quorum: Quorum,
  period: u64,
) {
  let before = state
    .merge
    .pending
    .get(&object)
    .and_then(|pending_green| pending_green.records.get(&version))
    .map(|pending| {
      (
        pending.record.placed(quorum),
        pending.first_period,
        (pending.enqueued_ns, pending.shipments),
      )
    });
  record_merge_acks(state, local, object, version, placement, quorum);
  if let Some((false, first, (enqueued_ns, shipments))) = before
    && placed_version(state, object).is_some_and(|placed| placed >= version)
  {
    let now = slates_machine::clock::monotonic_ns();
    count_phase(state, SUBMIT_PLACE, now.saturating_sub(enqueued_ns));
    count_phase(state, SUBMIT_SHIPMENTS, shipments);
    let waited = period.saturating_sub(first.unwrap_or(period));
    let counter = if waited == 0 {
      PLACED_WITHIN_PERIOD
    } else {
      PLACED_AFTER_PERIODS
    };
    state.count(counter, 1);
  }
}

fn record_merge_acks(
  state: &mut ShardState,
  local: HostId,
  object: ObjectId,
  version: u64,
  placement: Placement,
  quorum: Quorum,
) {
  let Some(pending_green) = state.merge.pending.get_mut(&object) else {
    return;
  };
  let acknowledged = fold_acknowledgements(pending_green, version, placement.acked);
  let Some(pending) = pending_green.records.get_mut(&version) else {
    return;
  };
  let everyone = pending
    .record
    .candidates
    .iter()
    .all(|host| *host == local || pending.record.acked.contains(host));
  let mut newly_placed = None;
  if pending.record.placed(quorum) {
    let placed = state.merge.placed.entry(object).or_insert(version);
    *placed = (*placed).max(version);
    newly_placed = Some(*placed);
    // The holders of the newest placed version: every acknowledgement of it so far, each a durable hold.
    if *placed == version {
      state
        .merge
        .placed_holders
        .insert(object, (version, pending.record.acked.clone()));
    }
  }
  if everyone {
    let released = pending_green.release_held(local);
    // Version 0's inputs are kept until every candidate holds them, and no later version names them (A-286).
    if released.contains(&0) {
      state.merge.origin_inputs.remove(&object);
    }
  }
  // A holder that acknowledged this version may take the next one now.
  if acknowledged && state.merge.pending.contains_key(&object) {
    nudge_record_plane(state);
  }
  // The version is committed at the quorum: every submit whose acceptance waited on it is answered
  // now — its completion recorded, its reply delivered (§4.16 "Commit"; AUD-11).
  if let Some(placed) = newly_placed {
    resolve_accepted(state, object, placed);
    // A repository's creation held for its greens' versions may now be answered (A-915).
    crate::live_ship::resolve_held_creations(state);
  }
}

/// Folds a round's acknowledgements into `version`'s pending record, never overwriting earlier ones, and clears
/// what each acknowledging holder was owed of it. A holder accepts a merge record only once it holds the inputs the
/// record names, so its acknowledgement places them too. Whether any holder newly acknowledged the record.
fn fold_acknowledgements(
  pending_green: &mut PendingGreen,
  version: u64,
  acked: Vec<HostId>,
) -> bool {
  let PendingGreen { records, owed } = pending_green;
  let Some(pending) = records.get_mut(&version) else {
    return false;
  };
  let mut acknowledged = false;
  for host in acked {
    if pending.inputs.candidates.contains(&host) && !pending.inputs.acked.contains(&host) {
      pending.inputs.acked.push(host);
    }
    // A holder that accepted the record holds its inputs: nothing of them is owed to it any more.
    pending.lacking.remove(&host);
    if pending.record.candidates.contains(&host) && !pending.record.acked.contains(&host) {
      pending.record.acked.push(host);
      acknowledged = true;
      if let Some(versions) = owed.get_mut(&host) {
        versions.remove(&version);
        if versions.is_empty() {
          owed.remove(&host);
        }
      }
    }
  }
  acknowledged
}

/// Where a deferred reply is written (AUD-11): the shard whose client ring holds the request, the
/// client's slot index there, and the request word — what `crate::state::deliver` needs, kept so the
/// merge plane can answer a submit once its record commits. A verb forwarded from another node has
/// none (its reply travels back on the fleet exchange that carried it, which polls the completion).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplyRoute {
  /// The shard the client is served on.
  pub shard: u16,
  /// The client's slot index on that shard.
  pub client_index: u32,
  /// The request word (the request id).
  pub request: u64,
  /// The reply goes to the work's shard, which settles it before the client is answered (A-247), not to a client's
  /// ring: `shard` is the work's, and `client_index` is unused.
  pub through_work: bool,
}

/// One submit whose acceptance waits for its version's merge record to commit at the quorum
/// (§4.16 "Commit"; AUD-11): where to reply, and the completion key to record the reply under on
/// this owner partition when it does. Bounded by the clients' credit: one entry per request in
/// flight, and a retry of a waiting request joins its entry rather than adding a version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaitingAcceptance {
  /// Where to write the reply; `None` for a request forwarded from another node.
  pub route: Option<ReplyRoute>,
  /// The completion key's origin (the requesting node's stable anchor).
  pub origin: u64,
  /// The request id.
  pub id: RequestId,
  /// For a request forwarded from another node: the forward's exchange waiting on this node's control shard for the
  /// completion, as (that shard, its awaited call), answered when the version resolves ([`resolve_accepted`],
  /// [`await_forwarded`]); `None` until the exchange attaches, and for every other request.
  pub forwarded: Option<(u16, u64)>,
}

/// What [`await_forwarded`] found of a forwarded request's deferred acceptance.
pub(crate) enum ForwardedAcceptance {
  /// Its completion is recorded: these bytes are the reply.
  Completed(Vec<u8>),
  /// It waits for its version's commit, and the exchange is now answered when that resolves.
  Waiting,
  /// Neither: no completion and no wait (a restart between dropped it), so the exchange answers retryable.
  Gone,
}

/// Attaches the forward's exchange, waiting as `waiter` (the control shard and its awaited call), to the deferred
/// acceptance of `(origin, id)` on this owner shard (AUD-11; A-697's measured forward), or gives its completion when it
/// is recorded already. Before, the exchange looked at the completion window once a heartbeat, so a commit of 30 ms was
/// answered at about 100 (the release bench, 2026-11-20).
pub(crate) fn await_forwarded(
  state: &mut ShardState,
  (origin, id): (u64, RequestId),
  waiter: (u16, u64),
) -> ForwardedAcceptance {
  if let slates_wire::request::Seen::Completed(bytes) =
    state
      .db
      .partition()
      .completion(origin, id.client, id.sequence)
  {
    return ForwardedAcceptance::Completed(bytes);
  }
  let Some(key) = state
    .merge
    .awaiting_by_request
    .get(&(origin, id.client, id.sequence))
    .copied()
  else {
    return ForwardedAcceptance::Gone;
  };
  let Some(entry) = state.merge.awaiting.get_mut(&key).and_then(|waiting| {
    waiting
      .iter_mut()
      .find(|entry| entry.origin == origin && entry.id == id)
  }) else {
    return ForwardedAcceptance::Gone;
  };
  entry.forwarded = Some(waiter);
  state.count(ACCEPTANCE_FORWARD_ATTACHED, 1);
  ForwardedAcceptance::Waiting
}

/// Format: a forward's exchange attached to its deferred acceptance, answered when the version resolves
/// ([`await_forwarded`]), the non-vacuity count of the event-driven forwarded completion.
pub(crate) const ACCEPTANCE_FORWARD_ATTACHED: &str = "merge.acceptance_forward_attached";
/// Format: a forward's exchange answered at its version's resolve ([`resolve_accepted`]).
pub(crate) const ACCEPTANCE_FORWARD_ANSWERED: &str = "merge.acceptance_forward_answered";

/// Registers the acceptance of `version` of `green` as **waiting** for its record to commit at the
/// quorum (AUD-11): the reply is not written and the completion not recorded until
/// [`resolve_accepted`] runs for that version. Marks the running verb deferred so `run_recorded`
/// commits its effects without a completion or a reply.
pub(crate) fn defer_acceptance(state: &mut ShardState, green: DbVolumeId, version: u64) {
  let Some((origin, id)) = state.current_request else {
    // No recorded request is running (a rebuild's replay): nothing waits, nothing is deferred.
    return;
  };
  let object = ObjectId(green.bytes);
  let route = state.reply_route.take();
  state
    .merge
    .awaiting
    .entry((object, version))
    .or_default()
    .push(AwaitingAcceptance {
      route,
      origin,
      id,
      forwarded: None,
    });
  state
    .merge
    .awaiting_by_request
    .insert((origin, id.client, id.sequence), (object, version));
  state.acceptance_deferred = true;
  state.count(ACCEPTANCE_DEFERRED, 1);
}

/// Stages, in the running submit's transaction and ahead of its version's append, that its request waits for `version`
/// of `green` to commit (A-252): the append and the wait are one durable step, so a restart keeps the wait wherever it
/// falls. Its failure fails the accept, since a version durable without its wait is one a resend would run again. At
/// `f = 0` the completion recorded in the same transaction replaces it. No recorded request is running in a rebuild's
/// replay, and nothing is staged.
pub(crate) fn stage_awaiting(
  state: &mut ShardState,
  green: DbVolumeId,
  version: u64,
) -> Result<(), slates_db::DbError> {
  let Some((origin, id)) = state.current_request else {
    return Ok(());
  };
  let now = state.clock.monotonic_ns();
  state
    .db
    .mutate(
      &mut state.segment,
      &slates_db::op::Op::CompletionAwaiting {
        origin,
        client: id.client,
        sequence: id.sequence,
        green,
        version,
      },
      now,
    )
    .map(|_| ())
}

/// Serves a request the partition holds as waiting for `version` of `object` (A-252): typically its resend after the
/// owner restarted and lost the in-memory wait. It never runs again. Answered now, the completion recorded, when the
/// version has committed; else `None`, the request having joined the wait so [`resolve_accepted`] answers it. A
/// completion that cannot be made durable is refused typed, for the client to retry.
pub(crate) fn serve_awaiting(
  state: &mut ShardState,
  origin: u64,
  id: RequestId,
  (object, version): ([u8; 16], u64),
) -> Option<ReplyBody> {
  let green = DbVolumeId { bytes: object };
  let object = ObjectId(object);
  if placed_version(state, object).is_some_and(|placed| placed >= version) {
    let reply = accepted_reply(state, green, version);
    state.db.begin();
    let recorded = crate::verbs::record_completion(state, origin, id, reply);
    return match state.db.commit(&mut state.segment) {
      Ok(_) => {
        state.count(ACCEPTANCE_RESOLVED, 1);
        Some(recorded)
      }
      Err(e) => {
        state.count(ACCEPTANCE_UNRECORDED, 1);
        Some(ReplyBody::Refused {
          refusal: crate::error::refusal_of_db(&e),
        })
      }
    };
  }
  if join_awaiting(state, origin, id) {
    return None;
  }
  let route = state.reply_route.take();
  state
    .merge
    .awaiting
    .entry((object, version))
    .or_default()
    .push(AwaitingAcceptance {
      route,
      origin,
      id,
      forwarded: None,
    });
  state
    .merge
    .awaiting_by_request
    .insert((origin, id.client, id.sequence), (object, version));
  state.count(ACCEPTANCE_REJOINED, 1);
  None
}

/// A retry of a request whose acceptance is still waiting joins the waiting entry — it will be
/// answered with the same reply when the version commits — rather than running the verb again.
/// Returns whether the request was waiting.
pub(crate) fn join_awaiting(state: &mut ShardState, origin: u64, id: RequestId) -> bool {
  let Some(key) = state
    .merge
    .awaiting_by_request
    .get(&(origin, id.client, id.sequence))
    .copied()
  else {
    return false;
  };
  let route = state.reply_route.take();
  if let Some(waiting) = state.merge.awaiting.get_mut(&key)
    && route.is_some()
  {
    waiting.push(AwaitingAcceptance {
      route,
      origin,
      id,
      forwarded: None,
    });
  }
  true
}

/// How the submit that made `green`'s `version` was signed (A-321), as the green's accepted record keeps it on its
/// owner: from the version's chain entry, and once a checkpoint folds that, from the checkpoint. `Unsigned` for a
/// version whose submit carried no signature and for version 0, the origin; `None` for a version past the head, for a
/// green this shard does not hold, and for a verdict this build cannot read.
pub(crate) fn recorded_verification(
  state: &ShardState,
  green: DbVolumeId,
  version: u64,
) -> Option<slates_ipc::protocol::Verification> {
  let engine = state.greens.get(&green)?;
  if version > engine.head() {
    return None;
  }
  crate::signed_work::of_entry(engine.signature(version))
}

/// The answer to a submit `green` accepted at `version` (§4.16; A-321): the version's own record answers, so a submit's
/// first answer, its deferred one (AUD-11) and its resend's after a restart agree. `SubmittedSigned` with the
/// signature's verdict when the version records one, else `Submitted`.
pub(crate) fn accepted_reply(state: &ShardState, green: DbVolumeId, version: u64) -> ReplyBody {
  let identical = identical_at(state, green, version);
  match recorded_verification(state, green, version) {
    Some(verification @ slates_ipc::protocol::Verification::Verified { .. })
    | Some(verification @ slates_ipc::protocol::Verification::Invalid { .. }) => {
      ReplyBody::SubmittedSigned {
        version: Some(version),
        conflicts: Vec::new(),
        verification,
        conflicts_elided: 0,
        verdict: 0,
        identical,
      }
    }
    Some(slates_ipc::protocol::Verification::Unsigned) | None => ReplyBody::Submitted {
      version: Some(version),
      conflicts: Vec::new(),
      conflicts_elided: 0,
      verdict: 0,
      identical,
    },
  }
}

/// Whether `green`'s committed `version` changed nothing (A-782, D-27's identical verdict), as the green's change index
/// tells it ([`slates_merge::engine::Green::changed_nothing_at`]); `false` where it can no longer tell (a version at or
/// below the folded floor) or the green is not here, so an answer never claims identical without the index's word.
pub(crate) fn identical_at(state: &ShardState, green: DbVolumeId, version: u64) -> bool {
  state
    .greens
    .get(&green)
    .and_then(|engine| engine.changed_nothing_at(version))
    .unwrap_or(false)
}

/// Serves `MergeRecord` (A-321): a committed version's record as a consumer reads it back — how its merge's signature
/// was judged when it merged, its provenance — on the green's owner, to a principal with the read right. Version 0 is
/// the origin, which no merge made, so it reads unsigned; a version not yet committed is `NotFound`.
pub(crate) fn merge_record_verb(
  state: &ShardState,
  principal: &Principal,
  green: VolumeId,
  version: u64,
) -> ReplyBody {
  let record = match require_green(state, principal, green, "merge_record") {
    Ok(record) => record,
    Err(refusal) => return crate::verbs::refused(refusal),
  };
  match recorded_verification(state, record.id, version) {
    Some(verification) => ReplyBody::MergeRecord {
      version,
      verification,
    },
    None => crate::verbs::refused(Refusal::NotFound),
  }
}

/// Answers every submit waiting on a version of `object` at or below `placed` (AUD-11): the
/// acceptance is recorded as the request's completion on this owner partition — one durable step,
/// so a retry after this meets the record — and the reply delivered to where the request came from
/// (a task on that shard, so the delivery never holds this shard's state); a delivery the target's
/// admission refuses is counted, and the completion record answers the client's retry. Forwarded
/// requests have no route: their fleet exchange polls the completion record.
fn resolve_accepted(state: &mut ShardState, object: ObjectId, placed: u64) {
  let versions: Vec<u64> = state
    .merge
    .awaiting
    .range((object, 0)..=(object, placed))
    .map(|((_, version), _)| *version)
    .collect();
  for version in versions {
    let Some(waiting) = state.merge.awaiting.remove(&(object, version)) else {
      continue;
    };
    let reply = accepted_reply(state, DbVolumeId { bytes: object.0 }, version);
    for entry in waiting {
      state
        .merge
        .awaiting_by_request
        .remove(&(entry.origin, entry.id.client, entry.id.sequence));
      state.db.begin();
      let recorded = crate::verbs::record_completion(state, entry.origin, entry.id, reply.clone());
      if state.db.commit(&mut state.segment).is_err() {
        // The completion could not be made durable (rolled back, AUD-06): the client's retry will run
        // the verb again and meet the engine's idempotent accept. Nothing is delivered from memory.
        state.count(ACCEPTANCE_UNRECORDED, 1);
        continue;
      }
      state.count(ACCEPTANCE_RESOLVED, 1);
      // A forward's exchange waiting on its control shard is answered now, with the reply just recorded.
      if let Some((control, call)) = entry.forwarded {
        crate::xshard::answer_awaited(control, call, recorded.clone());
        state.count(ACCEPTANCE_FORWARD_ANSWERED, 1);
      }
      let Some(route) = entry.route else {
        continue;
      };
      let (origin, id) = (entry.origin, entry.id);
      if crate::xshard::hand_reply_home(route.shard, move || {
        if route.through_work {
          let _ = crate::state::with_state_counted(|s| {
            crate::work_home::answered_late(s, origin, id, recorded);
          });
          return;
        }
        crate::state::deliver(route.client_index, route.request, recorded, true);
      })
      .is_err()
      {
        state.count(ACCEPTANCE_UNDELIVERED, 1);
      }
    }
  }
}

/// How many submits of `green` are waiting for a version to commit (`Daemon::merge_awaiting`).
pub(crate) fn awaiting_count(state: &ShardState, green: DbVolumeId) -> usize {
  let object = ObjectId(green.bytes);
  state
    .merge
    .awaiting
    .range((object, 0)..=(object, u64::MAX))
    .map(|(_, waiting)| waiting.len())
    .sum()
}

/// Format: refusal and event names the merge plane counts for the deferred acceptance (§4.14).
/// A submit's acceptance was deferred to its version's commit at the quorum.
const ACCEPTANCE_DEFERRED: &str = "merge.acceptance_deferred";
/// A deferred acceptance resolved: the version committed, the completion recorded, the reply sent.
const ACCEPTANCE_RESOLVED: &str = "merge.acceptance_resolved";
/// A request the partition held as waiting rejoined its version's wait rather than run again: its resend under its id
/// after the owner restarted (A-252).
const ACCEPTANCE_REJOINED: &str = "merge.acceptance_rejoined";
/// A resolved acceptance whose completion record could not be made durable (rolled back); the
/// client's retry re-executes and meets the idempotent accept.
const ACCEPTANCE_UNRECORDED: &str = "merge.acceptance_unrecorded";
/// A resolved acceptance whose reply could not be carried to its client's shard (`xshard::hand_reply_home`): that
/// shard gone, as its daemon stops, or this shard's carrier at its bound. The completion record answers the client's
/// resend. (Until goal 238, 2026-11-18, a full channel there lost it too.)
const ACCEPTANCE_UNDELIVERED: &str = "merge.acceptance_undelivered";
/// A holder withheld a merge record's acknowledgement (the injected fault).
const RECORD_WITHHELD: &str = "merge.record_withheld";

/// Where a merge record's version stands against this holder's replica of its green (§4.16 "Apply on holders").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordStanding {
  /// A version the replica already applied: the acceptor re-acknowledges it (idempotent).
  Applied,
  /// The replica's next version, or version 0 of a green this holder has no replica of: it is recomputed here.
  Next,
  /// Ahead of what this holder holds, which it cannot catch up to from its own ledger (A-918): answered typed
  /// ([`ContentMessage::Behind`](slates_cluster::content::ContentMessage::Behind)) with the newest version its replica
  /// holds, `None` for none of the green, so the owner learns it rather than a silence.
  Behind {
    /// The newest version this holder's replica holds, `None` for none of the green.
    reached: Option<u64>,
  },
}

/// The standing of `version` of `object`'s merge records on this holder, or `None` when nothing may be acknowledged now:
/// the replica is still being rebuilt, or the version is out of order (counted). A holder with the green's records and
/// no replica (a warm restart) rebuilds the replica from them first (A-313).
fn record_standing(
  state: &mut ShardState,
  object: ObjectId,
  version: u64,
  sender: HostId,
) -> Option<RecordStanding> {
  let reached = state
    .merge
    .replicas
    .lend(&crate::merge_service::replica_key(object))
    .map(|replica| replica.reached());
  let next = match reached {
    Some(reached) => Some(reached.saturating_add(1)),
    // No replica of a green whose records this holder accepted: a warm restart keeps the records and the inputs it held
    // (AUD-29-59), not the engine, which is rebuilt from them a slice at a time (A-313). Before, every later record was
    // refused out of order here, for good.
    None => {
      if let RebuildWait::Answered(standing) = rebuild_wait(state, object, sender) {
        return standing;
      }
      match crate::merge_origin::rebuild_replica(state, object) {
        crate::merge_origin::Rebuild::Installed(head) => Some(head.saturating_add(1)),
        crate::merge_origin::Rebuild::Later => return None,
        crate::merge_origin::Rebuild::Nothing => None,
      }
    }
  };
  match (next, version) {
    (Some(next), version) if version < next => Some(RecordStanding::Applied),
    (None, 0) => Some(RecordStanding::Next),
    (Some(next), version) if version == next => Some(RecordStanding::Next),
    (Some(next), version) => catch_up(state, object, (next, version), sender),
    // None of the green held: a candidate a death brought in (A-918), which reads the green's chain from its cohort.
    _ => {
      state.count(OUT_OF_ORDER, 1);
      read_chain(state, object, sender, version);
      Some(RecordStanding::Behind { reached: None })
    }
  }
}

/// Whether a holder with no replica of a green rebuilds it now, or answers the record first ([`rebuild_wait`]).
enum RebuildWait {
  /// Every record and input the rebuild reads is held, or no record is: the rebuild's own answer stands.
  Ready,
  /// Something the rebuild reads is being brought: the record's standing meanwhile.
  Answered(Option<RecordStanding>),
}

/// What a holder with `object`'s records and no replica of it waits on before it rebuilds one (A-918 B): ready where it
/// holds every record and input the rebuild reads (`merge_origin::rebuild_needs`); a record it lacks is read from the
/// green's cohort ([`read_chain`]) and the version answered behind; inputs it lacks are fetched from `sender`, the
/// record's owner (`fleet::fetch_ledger_inputs`, as [`catch_up`] does), and nothing acknowledged yet.
fn rebuild_wait(state: &mut ShardState, object: ObjectId, sender: HostId) -> RebuildWait {
  let Some(through) = crate::merge_origin::newest_accepted(state, object) else {
    return RebuildWait::Ready;
  };
  match crate::merge_origin::rebuild_needs(state, object, through) {
    Ok(unheld) if unheld.is_empty() => RebuildWait::Ready,
    Ok(unheld) => {
      crate::fleet::fetch_ledger_inputs(state, object, sender, unheld);
      RebuildWait::Answered(None)
    }
    Err(_) => {
      read_chain(state, object, sender, through.saturating_add(1));
      RebuildWait::Answered(Some(RecordStanding::Behind { reached: None }))
    }
  }
}

/// Reads the records of `object`'s versions below `version` this holder lacks from the green's cohort, the owner among
/// them (A-918 B, main 01a20182's ruling B of 2026-11-25: the takeover successor's own read, A-919's): a candidate a
/// death brought in holds none of the green, and the owner holds no per-version records below its floor, so it cannot
/// ship the chain itself. Each position read is held in this holder's acceptor in order, under the start rule
/// (`ledger_read`); the owner's next shipment then finds the records and rebuilds the replica from them. Counted
/// [`CHAIN_READ`] where a read is wanted.
fn read_chain(state: &mut ShardState, object: ObjectId, sender: HostId, version: u64) {
  let Some(through) = version.checked_sub(1) else {
    return;
  };
  let held = crate::merge_origin::chained_through(state, object, through);
  if held.is_some_and(|held| held >= through) {
    return;
  }
  if crate::ledger_read::want_chain(state, (object, sender), held, through) {
    state.count(CHAIN_READ, 1);
  }
}

/// A record of `version` ahead of this holder's replica, whose next version is `next` (A-412). A takeover commits the
/// versions it adopted again through the register path (`takeover::commit_adopted`), which carries no inputs, and the
/// record plane never ships a placed version again, so a holder whose replica had not reached them held their records
/// and nothing that would bring its replica up to them: it answered every later version out of order, for good, and at
/// `f = 1` with the old owner gone the successor's next version never reached its quorum. Now the versions between come
/// from this holder's own ledger: with their inputs held, the replica is advanced through the version before and the
/// record served as its next; with an input not held, it is fetched by identity from `sender`, the record's owner, which
/// holds every version's inputs while its records name them (A-244), and the record waits for the owner's next
/// shipment. A version between whose record this holder lacks is out of order, and answered behind (A-918), typed.
fn catch_up(
  state: &mut ShardState,
  object: ObjectId,
  (next, version): (u64, u64),
  sender: HostId,
) -> Option<RecordStanding> {
  let reached = next.checked_sub(1);
  let Some(through) = version.checked_sub(1) else {
    state.count(OUT_OF_ORDER, 1);
    return Some(RecordStanding::Behind { reached });
  };
  match crate::merge_origin::ledger_unheld(state, object, (next, through)) {
    // A version between whose record this holder lacks (A-918: answered typed), read from the green's cohort (A-918 B).
    Err(_) => {
      state.count(OUT_OF_ORDER, 1);
      read_chain(state, object, sender, version);
      Some(RecordStanding::Behind { reached })
    }
    Ok(unheld) if !unheld.is_empty() => {
      crate::fleet::fetch_ledger_inputs(state, object, sender, unheld);
      None
    }
    Ok(_) => match crate::merge_origin::advance_replica(state, object, through) {
      crate::merge_origin::Rebuild::Installed(head) if head == through => {
        Some(RecordStanding::Next)
      }
      _ => None,
    },
  }
}

/// Whether `record` offers a different value at a position this holder's ledger holds one (A-373): a higher epoch's,
/// once `fleet::check_held_record` admitted it.
fn replaces_held_value(state: &ShardState, record: &Record) -> bool {
  state
    .holder_records
    .get(&record.object)
    .and_then(|acceptor| acceptor.value_at(record.object, record.sequence))
    .is_some_and(|held| replaces(held, &record.value))
}

/// Whether `sent` replaces `held` at one position: a different value, and not the same version's record re-derived with
/// other floors ([`joined_floors`]), which joins it instead of replacing it.
pub(crate) fn replaces(held: &[u8], sent: &[u8]) -> bool {
  held != sent && joined_floors(held, sent).is_none()
}

/// Joins two merge records of one version that differ only in the owner's own state when each was made (A-921's second
/// mode (2), main 01a20182's ruling of 2026-11-27; `slates_db::register::Acceptor::accept_merged`): its checkpoint floor
/// and its fold floor, each the newest the owner knew then, which a holder already takes monotonically
/// ([`checkpoint_replica`] keeps a checkpoint below a held one, [`fold_replica`] folds no lower), so each is joined by its
/// greater. An owner restarted warm re-derives a pending version's record from its replay, and knows no committed floor
/// yet: its v2 shipped with floor 0 where the holder held floor 1, refused `ConflictingPosition` for good, so the version
/// never placed and every push stayed refused. Every other field is the version's own content (increment, base, inputs,
/// head identity, evidence, completion, signature) or its catalog's facts, compared whole: `None` where any differs, or
/// where either is no merge record, another proposal.
pub(crate) fn joined_floors(held: &[u8], sent: &[u8]) -> Option<Vec<u8>> {
  let held = MergeRecordValue::from_record_bytes(held)?;
  let sent = MergeRecordValue::from_record_bytes(sent)?;
  let content = |value: &MergeRecordValue| MergeRecordValue {
    checkpoint_floor: 0,
    folded_below: 0,
    ..value.clone()
  };
  if content(&held) != content(&sent) {
    return None;
  }
  let joined = MergeRecordValue {
    checkpoint_floor: held.checkpoint_floor.max(sent.checkpoint_floor),
    folded_below: held.folded_below.max(sent.folded_below),
    ..held
  };
  Some(joined.to_record_bytes())
}

/// Holds `record`, a green's merge record, in this holder's register before its inputs and its recomputation when it
/// replaces a different value held at its position (A-373): admitted by `fleet::check_held_record`, it comes under a
/// higher epoch than the held value, which therefore never committed. Until it is held the door refuses its inputs,
/// since the held value names others at that position (`content_retention::admits`), and the replica built over the
/// replaced value is rewound as it is held (`fleet::hold_checked_record`), so [`accept_merge_record`] then serves the
/// record as the replica's next version. The acknowledgement this acceptance makes is not sent: the record is
/// acknowledged once recomputed. Anything else (no value held there, the same one, a refused record, a green refused
/// here or a test's withheld acknowledgement) is left to [`accept_merge_record`].
pub(crate) fn hold_replacing_record(
  state: &mut ShardState,
  local: HostId,
  peer_host: HostId,
  record: &Record,
) {
  if !replaces_held_value(state, record)
    || state.merge.refused.contains(&record.object)
    || state.merge.fault.refuse_records
    || MergeRecordValue::from_record_bytes(&record.value)
      .is_none_or(|value| value.version != record.sequence)
    || crate::fleet::check_held_record(state, local, peer_host, record).is_err()
  {
    return;
  }
  // The reply goes unsent: the version is answered by its recomputation, or not at all.
  let _ = crate::fleet::accept_held_record(state, local, peer_host, record);
}

/// Serves one merge record on a holder (§4.16 "Apply on holders"): the inputs must be held, the
/// replica must be at the version before, the recomputation must reproduce the record's identity;
/// then the record is accepted into the object's acceptor like a head record and the bound
/// acknowledgement returned. A holder with the green's records and no replica (a warm restart) rebuilds the replica
/// from them first (A-313); a higher epoch's different value at a version this holder holds is held first, which
/// rewinds the replica below it ([`hold_replacing_record`], A-373). Every other case is an empty reply the owner counts
/// as no acknowledgement, with the reason counted here; a mismatch is fatal for the green on this holder.
pub(crate) fn accept_merge_record(
  state: &mut ShardState,
  local: HostId,
  peer_host: HostId,
  record: &Record,
) -> Vec<u8> {
  let (reply, unaccepted) = judge_merge_record(state, local, peer_host, record);
  note_unaccepted(state, (record, peer_host), unaccepted);
  reply
}

/// [`accept_merge_record`]'s judgement: its reply, and why the record was not accepted, the counter its reason counts
/// (`None` where it was accepted, or answered by a version 0's seeding).
fn judge_merge_record(
  state: &mut ShardState,
  local: HostId,
  peer_host: HostId,
  record: &Record,
) -> (Vec<u8>, Option<&'static str>) {
  if let Err(error) = crate::fleet::check_held_record(state, local, peer_host, record) {
    crate::fleet::count_record_refusal(state, record, &error);
    return (
      slates_db::register::encode_refusal(&error),
      Some(crate::fleet::record_refusal_kind(&error)),
    );
  }
  let object = record.object;
  if state.merge.refused.contains(&object) {
    state.count(RECORD_GREEN_REFUSED, 1);
    return (Vec::new(), Some(RECORD_GREEN_REFUSED));
  }
  if state.merge.fault.refuse_records {
    // Test support: the acknowledgement is withheld, so the owner's version cannot commit here.
    state.count(RECORD_WITHHELD, 1);
    return (Vec::new(), Some(RECORD_WITHHELD));
  }
  let value = match MergeRecordValue::decode_record(&record.value) {
    Ok(value) => value,
    Err(refused) => {
      let reason = refused.counter().unwrap_or(INPUTS_UNDECODABLE);
      state.count(reason, 1);
      return (Vec::new(), Some(reason));
    }
  };
  if record.sequence != value.version {
    state.count(OUT_OF_ORDER, 1);
    return (Vec::new(), Some(OUT_OF_ORDER));
  }
  // A different value at a position this holder holds one is held first, which rewinds a replica built over the value
  // it replaces; the record is then served as the replica's next version (A-373).
  hold_replacing_record(state, local, peer_host, record);
  match record_standing(state, object, value.version, peer_host) {
    None => {
      state.count(RECORD_NO_STANDING, 1);
      return (Vec::new(), Some(RECORD_NO_STANDING));
    }
    // A version this replica already applied: re-acknowledge from the acceptor (idempotent).
    Some(RecordStanding::Applied) => {
      return (
        crate::fleet::accept_held_record(state, local, peer_host, record),
        None,
      );
    }
    Some(RecordStanding::Next) => {}
    Some(RecordStanding::Behind { reached }) => {
      state.count(BEHIND_ANSWERED, 1);
      return (
        slates_cluster::content::ContentMessage::Behind {
          object,
          sequence: value.version,
          reached,
        }
        .encode(),
        Some(BEHIND_ANSWERED),
      );
    }
  }
  // Version 0 of a green over a base: its replica is seeded from the origin a share at a time (A-286).
  if value.version == 0
    && let Some(manifest) = value.inputs
  {
    return (
      crate::merge_origin::seed_version_zero(state, local, peer_host, record, &value, manifest),
      None,
    );
  }
  let inputs = match value.inputs {
    None => None,
    Some(manifest) => match held_inputs(state, object, manifest) {
      Ok(held) => Some(held),
      Err(reason) => {
        state.count(reason, 1);
        return (Vec::new(), Some(reason));
      }
    },
  };
  let recomputed = recompute(
    state,
    object,
    &value,
    inputs.as_ref().map(|held| held.bytes.as_slice()),
  );
  if let Some(held) = inputs {
    state.store.budget.release(held.charge);
  }
  match recomputed {
    Ok(()) => (
      crate::fleet::accept_held_record(state, local, peer_host, record),
      None,
    ),
    Err(reason) => {
      state.count(reason, 1);
      if reason == RECOMPUTE_MISMATCH {
        state.merge.refused.insert(object);
        state
          .merge
          .replicas
          .drop_any(&crate::merge_service::replica_key(object));
        slates_machine::log_line!(
          "slates-server: merge record for green {} version {} from {:?}: the recomputed identity does not match the record; the green is refused on this holder",
          hex(&object.0),
          value.version,
          peer_host
        );
      }
      (Vec::new(), Some(reason))
    }
  }
}

/// Logs a merge record this holder did not accept (main 01a20182's ruling of 2026-11-27 18:33: a914's first-death
/// barrier red, a candidate holding the version before that never acknowledged the push's version): its green, version,
/// sender and `unaccepted`, the reason's counter, once per green, version and reason, so a record shipped every period
/// logs once. Accepted, the green's note goes. Bounded by the greens with a record not accepted here.
fn note_unaccepted(
  state: &mut ShardState,
  (record, sender): (&Record, HostId),
  unaccepted: Option<&'static str>,
) {
  let Some(why) = unaccepted else {
    state.merge.unaccepted.remove(&record.object);
    return;
  };
  let noted = (record.sequence, why);
  if state.merge.unaccepted.insert(record.object, noted) == Some(noted) {
    return;
  }
  slates_machine::log_line!(
    "slates-server: partition {}: holder {:?} did not accept green {} version {} from {sender:?}: {why} at {} ns",
    state.partition,
    state.fleet.host(),
    hex(&record.object.0),
    record.sequence,
    slates_rt::futures::now_ns()
  );
}

/// A version's inputs gathered from this holder's hold, and the charge they hold against the shard's budget until the
/// recomputation that reads them is done (A-383).
struct HeldInputs {
  /// The inputs' bytes.
  bytes: Vec<u8>,
  /// What recomputing from them holds, charged to the shard's budget: the caller releases it once it recomputed.
  charge: slates_mem::budget::Reservation,
}

/// The inputs bytes a manifest names, from this holder's content hold (A-383): the one file gathered extent by extent
/// (`crate::merge_origin::PlannedInputs`), as the replica's rebuild and seed gather it, with a test's corruption fault
/// applied once if set (the last byte of the post-state, so the increment still decodes but recomputes to different
/// bytes). Before a byte is reserved, what the recomputation holds ([`RECOMPUTE_COPIES`] of the declared size) is charged
/// to the shard's budget, so a manifest naming one chunk at many extents makes a holder hold no more than its shard
/// admits: past that the record waits, refused [`INPUTS_OVER_BUDGET`]. Until A-383 the file was restored from the
/// archive within its distinct chunks' bytes and one chunk more, on the rule that an inputs archive names each chunk
/// once; but inputs are cut at fixed offsets, so inputs repeating a chunk's bytes at the cut name a chunk more than once,
/// and every holder refused them at every shipment, for good.
fn held_inputs(
  state: &mut ShardState,
  object: ObjectId,
  manifest: [u8; 32],
) -> Result<HeldInputs, &'static str> {
  let planned = crate::merge_origin::PlannedInputs::of(state, object, manifest)?;
  let charge = state
    .store
    .grow(planned.size().saturating_mul(RECOMPUTE_COPIES))
    .map_err(|_| INPUTS_OVER_BUDGET)?;
  match planned.gather(state, object) {
    Ok(bytes) => Ok(HeldInputs { bytes, charge }),
    Err(reason) => {
      state.store.budget.release(charge);
      Err(reason)
    }
  }
}

/// A test's corruption fault, applied once to the next inputs a holder recomputes from, if it is set (never from the
/// wire): the byte before the inputs' last eight is flipped — an increment's post-state's last byte, since its encoding
/// ends with the evidence count (a `u64`), so the increment still decodes but recomputes to different bytes.
pub(crate) fn corrupt_if_faulted(state: &mut ShardState, bytes: &mut [u8]) {
  if !state.merge.fault.corrupt_next_inputs {
    return;
  }
  state.merge.fault.corrupt_next_inputs = false;
  let evidence_count_bytes = size_of::<u64>();
  let at = bytes
    .len()
    .checked_sub(evidence_count_bytes.saturating_add(1));
  if let Some(byte) = at.and_then(|at| bytes.get_mut(at)) {
    *byte ^= CORRUPTION_MASK;
  }
}

/// What a holder answers about a merge record's inputs when it did not accept the record (§4.16 "Commit", A-286): a
/// content acknowledgement bound to the inputs, from this holder, when it holds them whole (the record waits on
/// something else: its replica seeding, the version before it); `None` when the record names no inputs or this holder
/// does not hold them whole, when the content plane's answer to the shipment's offer, asked again after its chunks,
/// says what it lacks instead (`crate::fleet::serve_merge_shipment`). The owner reads it to ship the record alone, or
/// the chunks still lacked.
pub(crate) fn inputs_held(state: &ShardState, local: HostId, record: &Record) -> Option<Vec<u8>> {
  let manifest = MergeRecordValue::from_record_bytes(&record.value)?.inputs?;
  state
    .held_content
    .holds_manifest(record.object, &manifest)
    .then(|| {
      slates_cluster::content::ContentMessage::Ack(slates_cluster::content::ContentAck {
        holder: local,
        object: record.object,
        sequence: record.sequence,
        manifest,
      })
      .encode()
    })
}

/// Recomputes `value.version` into this holder's replica of `object` from `inputs` and compares the
/// head identity with the record's. Version 0 is made as its owner made the green ([`make_origin_replica`], A-908): a
/// lineage's root founds the lineage, a branch is branched from its source's replica, a green of no repository is an
/// empty replica (a green over a base seeds its version 0 from the origin a share at a time,
/// `crate::merge_origin::seed_version_zero`, A-286); a later version submits the increment, which must accept as exactly
/// that version. The replica is taken out for the step and put back ([`crate::greens::Greens::take_any`]), so a
/// lineage's member is judged with its lineage's arenas. `Err` names the counter for the reason.
fn recompute(
  state: &mut ShardState,
  object: ObjectId,
  value: &MergeRecordValue,
  inputs: Option<&[u8]>,
) -> Result<(), &'static str> {
  let key = crate::merge_service::replica_key(object);
  let made = value.version == 0 && !state.merge.replicas.contains_key(&key);
  if made {
    make_origin_replica(state, object, value.lineage)?;
  }
  let mut replica = state.merge.replicas.take_any(&key).ok_or(OUT_OF_ORDER)?;
  if value.version > 0 {
    let Some(bytes) = inputs else {
      state.merge.replicas.put_back_any(&key, replica);
      return Err(INPUTS_UNHELD);
    };
    let started = slates_machine::clock::monotonic_ns();
    let applied = apply_inputs(&mut replica, bytes, value.version);
    count_phase(
      state,
      SUBMIT_RECOMPUTE,
      slates_machine::clock::monotonic_ns().saturating_sub(started),
    );
    if let Err(reason) = applied {
      // Given back as it was: a later record or an adoption meets it again.
      state.merge.replicas.put_back_any(&key, replica);
      build_if_owing(state, object, reason);
      return Err(reason);
    }
  }
  if replica.head_identity() != value.identity {
    // Put back, so its caller drops it whatever its kind. Version 0 of a green this holder already replicated is another
    // origin's, refused out of order as before; one made here now, or a later version, is a mismatch.
    state.merge.replicas.put_back_any(&key, replica);
    return Err(if value.version == 0 && !made {
      OUT_OF_ORDER
    } else {
      RECOMPUTE_MISMATCH
    });
  }
  // The version's provenance (A-321), as the record carries it: the replica a takeover adopts (A-333) answers it as the
  // owner judged it.
  if let Some(signature) = value.signature {
    replica.record_signature(value.version, crate::signed_work::adopted(signature));
  }
  // A durable checkpoint at the committed floor the record names (A-404), taken before the fold, which may pass it.
  checkpoint_replica(state, object, &replica, value.checkpoint_floor);
  // Folded where the owner had folded when it made this record (A-385): nothing at or past the floor is lost, and no
  // later increment is based below it.
  fold_replica(state, &mut replica, value.folded_below);
  state.merge.replicas.put_back_any(&key, replica);
  // A submit of a work on this holder node waits for its version here (A-697 part d).
  crate::work_home::replica_reached(state, object);
  Ok(())
}

/// Makes version 0 of this holder's replica of `object` as its owner made the green (A-908), from its membership of its
/// repository's lineage as this holder's names logs record it ([`membership`]):
/// - a lineage's root founds the lineage here, an empty green (`crate::greens::Greens::found`, the owner's);
/// - a branch is branched from its source's replica at the version it was made at (`crate::greens::Greens::branch`, the
///   owner's: lent, nothing copied), a source with no replica here made first from its records (A-913,
///   `crate::merge_origin::make_source`, counted [`BRANCH_SOURCE_MADE`]), refused [`OUT_OF_ORDER`] (counted
///   [`BRANCH_SOURCE_BEHIND`]) while the source's replica is missing or has not reached that version, a source that owes
///   its push made first (A-886's door);
/// - a green whose record names its repository's lineage (`lineage`, A-932) while no names-log part held here records
///   its join yet waits, [`OUT_OF_ORDER`] (counted [`MEMBER_UNKNOWN`]): its join is a part of the names log, which the
///   owner owes every holder of the green (one placement: a family's greens and its names log share their line key), so
///   it comes; the record stays with its sender, and nothing is kept here meanwhile;
/// - a green whose record names no lineage stands alone, an empty green, made at once. Its id is a family's all the
///   same (a green made alone is a family of its own, A-636 part 2b-2), which is why the record says it: before A-932
///   the family bit decided, and such a green waited for a join that never comes.
fn make_origin_replica(
  state: &mut ShardState,
  object: ObjectId,
  lineage: Option<slates_db::catalog::RepositoryId>,
) -> Result<(), &'static str> {
  use slates_db::catalog::MemberOrigin;
  let key = crate::merge_service::replica_key(object);
  if lineage.is_none() {
    state.merge.replicas.insert(key, Green::new());
    return Ok(());
  }
  match membership(state, key) {
    Some(member) => match member.origin {
      MemberOrigin::Root => {
        if state
          .merge
          .replicas
          .found(member.repository, key, Green::new())
          .is_err()
        {
          return Err(OUT_OF_ORDER);
        }
        state.count(MEMBER_FOUNDED, 1);
      }
      MemberOrigin::Branch { from, version } => {
        // A source with no replica here (a warm restart keeps the records, not the replicas) is made first, as a branch's
        // rebuild makes it (A-913, `crate::merge_origin::make_source`): before, nothing here made it, and the branch waited
        // until some other record of the source happened to (a branch created while a member died refused at its barrier).
        if !state.merge.replicas.contains_key(&from) {
          state.count(BRANCH_SOURCE_MADE, 1);
          let _ = crate::merge_origin::make_source(state, from, version);
        }
        adopted_root_founded(state, from);
        if state.merge.replicas.branch(&from, version, key).is_err() {
          state.count(BRANCH_SOURCE_BEHIND, 1);
          // A source whose replica owes its push (a created ref's, P2) is made first, through the door its owner made it
          // by before branching it (A-886, `crate::replica_build`); the branch's record is retried meanwhile.
          let owes = state
            .merge
            .replicas
            .lend(&from)
            .is_some_and(|source| !source.is_materialized());
          if owes {
            crate::replica_build::wanted(state, ObjectId(from.bytes));
          }
          return Err(OUT_OF_ORDER);
        }
        state.count(MEMBER_BRANCHED, 1);
      }
    },
    None => {
      state.count(MEMBER_UNKNOWN, 1);
      return Err(OUT_OF_ORDER);
    }
  }
  Ok(())
}

/// Founds `from`'s repository's lineage with `from`'s replica where it stands alone here and the names log held here
/// joins it as its repository's root: a green made alone and adopted later as a root (`repository::install_root` with
/// an adopted green, A-636 part 2b-2), whose version 0 its holders made standing alone, as its record says (A-932). The
/// owner moved its engine into the new lineage and shipped no new version 0, so before this a branch of it was refused
/// on every holder (`Greens::branch`: `Stale`, no lineage's member), counted [`BRANCH_SOURCE_BEHIND`] and retried
/// without end (GAPS, A-932's sibling). Founded where a branch of it is first made here, a record's or a rebuild's
/// (`crate::merge_origin`), so a holder restarted warm, whose rebuild of the root follows its version 0, does the same.
/// A lineage the repository already has here refuses it (counted `crate::merge_origin::LINEAGE_FOUND_REFUSED`, a bug
/// signal) and the replica stands alone as before.
pub(crate) fn adopted_root_founded(state: &mut ShardState, from: DbVolumeId) {
  if state.merge.replicas.lineage_of(&from).is_some() || !state.merge.replicas.contains_key(&from) {
    return;
  }
  let Some(member) = membership(state, from) else {
    return;
  };
  if !matches!(member.origin, slates_db::catalog::MemberOrigin::Root) {
    return;
  }
  let Some(root) = state.merge.replicas.take_any(&from) else {
    return;
  };
  match state.merge.replicas.found(member.repository, from, root) {
    Ok(()) => state.count(ADOPTED_ROOT_FOUNDED, 1),
    Err(root) => {
      state.merge.replicas.insert(from, *root);
      state.count(crate::merge_origin::LINEAGE_FOUND_REFUSED, 1);
    }
  }
}

/// Counter: a green made alone and adopted later as its repository's root, whose lone replica founded its lineage on
/// this holder when a branch of it was first made here ([`adopted_root_founded`]). Format: a counter name in the
/// daemon's status report.
pub(crate) const ADOPTED_ROOT_FOUNDED: &str = "merge.replica.adopted_root_founded";

/// Counter: a lineage's root whose replica founded its lineage on this holder (A-908).
/// Format: a counter name in the daemon's status report.
pub(crate) const MEMBER_FOUNDED: &str = "merge.replica.member_founded";
/// Counter: a branch whose replica was branched from its source's on this holder, lent and nothing copied (A-908).
/// Format: a counter name in the daemon's status report.
pub(crate) const MEMBER_BRANCHED: &str = "merge.replica.member_branched";
/// Counter: a branch's version 0 that found no replica of its source here and made it first, a rebuild from the source's
/// records (A-913). Format: a counter name in the daemon's status report.
pub(crate) const BRANCH_SOURCE_MADE: &str = "merge.replica.branch_source_made";
/// Counter: a branch's version 0 refused out of order because its source's replica here is missing or behind the
/// version it was made at (A-908): retried by its sender.
/// Format: a counter name in the daemon's status report.
pub(crate) const BRANCH_SOURCE_BEHIND: &str = "merge.replica.branch_source_behind";
/// Counter: a family green's version 0 refused out of order because no names-log part held here records its
/// membership yet (A-908): retried by its sender until the join is held.
/// Format: a counter name in the daemon's status report.
pub(crate) const MEMBER_UNKNOWN: &str = "merge.replica.member_unknown";

/// Counter: a record of a version after an owed one met a replica that still owes it (P2): refused, counted, the record
/// left for a later attempt (GAPS A-812, a holder's replica is not made from its tool's objects yet).
pub(crate) const REPLICA_OWES: &str = "merge.replica.owes";

/// What a replica of `object` refused [`REPLICA_OWES`] is owed: made from the repository's objects on this node (A-813's
/// limit, `crate::replica_build::wanted`), so the version after its owed push is judged once it is. Both doors that apply
/// a version's inputs to a replica call it, each having kept the replica at the version it reached: a record's
/// recomputation, and a rebuild's chain (`merge_origin::ReplicaSeed`, a takeover's adoption among its askers, A-933).
/// Whether `reason` was that refusal.
pub(crate) fn build_if_owing(
  state: &mut ShardState,
  object: ObjectId,
  reason: &'static str,
) -> bool {
  let owes = reason == REPLICA_OWES;
  if owes {
    crate::replica_build::wanted(state, object);
  }
  owes
}

/// Applies a version's inputs to a holder's `replica` as exactly `version` (§4.16 "Apply on holders"): an increment
/// judged afresh and accepted as that version; or a deferred push's record (P2, `DeferredPush`), the replica then owing
/// it as its owner's green does, its head identity its base's, as the owner's record carries. A replica that owes a push
/// cannot judge an increment after it: refused [`REPLICA_OWES`]. Anything else has diverged.
pub(crate) fn apply_inputs(
  replica: &mut Green,
  bytes: &[u8],
  version: u64,
) -> Result<(), &'static str> {
  if slates_merge::push::DeferredPush::is_record(bytes) {
    let push = slates_merge::push::DeferredPush::decode(bytes).ok_or(INPUTS_UNDECODABLE)?;
    return match replica.defer(push) {
      Some(owed) if owed == version => Ok(()),
      _ => Err(RECOMPUTE_MISMATCH),
    };
  }
  if !replica.is_materialized() {
    return Err(REPLICA_OWES);
  }
  let increment = Increment::decode(bytes).map_err(|_| INPUTS_UNDECODABLE)?;
  match replica.submit(&increment) {
    // An identical increment is accepted too (A-782): its version commits nothing new.
    Outcome::Accepted { version: made } | Outcome::Identical { version: made }
      if made == version =>
    {
      Ok(())
    }
    // The owner accepted it; a holder that computes anything else has diverged.
    _ => Err(RECOMPUTE_MISMATCH),
  }
}

/// Folds a holder's `replica` of a green below `floor`, the version below which its owner's engine had folded the
/// green's histories when it made the record this holder now holds (§4.16 "delta retention before folding", A-385): the
/// replica then keeps no more of the green's history than its owner does. A floor at or below the replica's own fold
/// is no change. The versions it folds are counted (`merge.replica.folded`), the non-vacuity counter of a holder that
/// follows its owner's fold.
pub(crate) fn fold_replica(state: &mut ShardState, replica: &mut Green, floor: u64) {
  let before = replica.folded_below();
  if floor <= before {
    return;
  }
  replica.fold_history_before(floor);
  state.count(REPLICA_FOLDED, floor.saturating_sub(before));
}

/// A holder's view of `object`'s replica, for a test.
pub(crate) fn holder_state(state: &ShardState, object: ObjectId) -> HolderMergeState {
  HolderMergeState {
    version: state
      .merge
      .replicas
      .lend(&crate::merge_service::replica_key(object))
      .map(|replica| replica.reached()),
    refused: state.merge.refused.contains(&object),
  }
}

/// The turns done of every replica build `object`'s pending records wait on, as the targets last answered, summed: it
/// rises while any of them progresses (a push's barrier reads it, `crate::state_log`).
pub(crate) fn replica_builds_done(state: &ShardState, object: ObjectId) -> u64 {
  state.merge.pending.get(&object).map_or(0, |pending| {
    pending
      .records
      .values()
      .flat_map(|record| record.building.values())
      .fold(0u64, |sum, done| sum.saturating_add(*done))
  })
}

/// The highest version of `object` whose record this owner has placed at quorum, if any.
pub(crate) fn placed_version(state: &ShardState, object: ObjectId) -> Option<u64> {
  state.merge.placed.get(&object).copied()
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[path = "merge_service_checkpoint_tests.rs"]
mod checkpoint_hold_tests;

#[cfg(test)]
mod tests {
  use super::*;

  /// A-579 (a checkpoint's identity fold paced to end within its doubling interval) and A-920's checkpoint piece (main
  /// 01a20182's ruling of 2026-11-26: a share past the deadline that stays bounded). Do: ask a turn's budget for 80 ms
  /// of fold left, a turn every 0.5 ms, at several points of a 1 s interval; and past its end; and for almost nothing
  /// left; and for 1.6 s left at the start, whose share (800 us) passes the step ceiling. Expect: the fold spread evenly over
  /// the turns left (80 ms x 0.5 / 1000 = 40 us at the start, twice that half way); the step ceiling once the deadline
  /// has passed, never everything left (A-928's cap, half 84a's loaded bar: past it, a 7,441-key backlog folded in one
  /// step of 406 ms, debug); the ceiling too where the share passes it; the quantum for a first checkpoint (its interval
  /// nothing, so no deadline) and for almost nothing left.
  #[test]
  fn a_folds_turn_budget_spreads_what_is_left_over_the_turns_before_its_deadline() {
    const MS: u64 = 1_000_000;
    const QUANTUM: u64 = 5_000;
    let left = 80 * MS;
    let gap = MS / 2;
    assert_eq!(
      turn_budget_ns(left, (gap, QUANTUM), (0, 1_000 * MS, 0)),
      40_000
    );
    assert_eq!(
      turn_budget_ns(left, (gap, QUANTUM), (0, 1_000 * MS, 500 * MS)),
      80_000
    );
    assert_eq!(
      turn_budget_ns(left, (gap, QUANTUM), (0, 1_000 * MS, 1_000 * MS)),
      crate::config::STEP_QUANTUM_CEILING_NS
    );
    assert_eq!(
      turn_budget_ns(20 * left, (gap, QUANTUM), (0, 1_000 * MS, 0)),
      crate::config::STEP_QUANTUM_CEILING_NS,
      "a share past the ceiling"
    );
    // A first checkpoint's interval is nothing: no deadline to spread over, so a quantum a turn.
    assert_eq!(turn_budget_ns(left, (gap, QUANTUM), (0, 0, 7)), QUANTUM);
    assert_eq!(
      turn_budget_ns(1_000, (gap, QUANTUM), (0, 1_000 * MS, 0)),
      QUANTUM
    );
  }

  /// AC-6.8 / A-26, A-294: seed a green from a frozen namespace of FIFO and socket names and device nodes without
  /// reading a stream or opening a device; expect every kind, owner and device number in the green, each alias a link.
  #[test]
  fn ipc_snapshot_seeds_a_replayable_green_origin() {
    let encoded = {
      let page = 4096;
      let mut arena = slates_mem::arena::ChunkArena::new(page);
      arena
        .add_region(slates_mem::region::Region::map(page * 256, page, false).expect("RAM region"))
        .expect("arena");
      let mut store = Store::new(
        &slates_vfs::volume::StoreConfig {
          page,
          cache_line: 64,
          max_dirs: 64,
          max_inodes: 64,
          max_chunks: 64,
          max_dir_blocks: 64,
          dir_cutover: 4,
        },
        arena,
        0,
      );
      let mut volume = Volume::create(
        &mut store,
        slates_vfs::volume::VolumeConfig {
          prefix: 7,
          names: slates_vfs::names::NameEquivalence::Exact,
          quota: slates_vfs::quota::Quota::Bounded { limit: 1 << 20 },
          journal_bytes: 1 << 16,
          clock: Box::new(slates_vfs::clock::StepClock::new(0, 1)),
        },
      )
      .expect("create source");
      let root = volume.root_inode(&store).expect("root");
      use slates_vfs::inode::{DeviceNumber, SpecialNode};
      for (name, node) in [
        ("pipe", SpecialNode::Fifo),
        ("socket", SpecialNode::Socket),
        ("disk", SpecialNode::BlockDevice(DeviceNumber::new(8, 1))),
        ("whiteout", SpecialNode::CharDevice(DeviceNumber::new(0, 0))),
        (
          "widest",
          SpecialNode::CharDevice(DeviceNumber::new(u32::MAX, u32::MAX)),
        ),
      ] {
        let inode = volume
          .mknod_no(&mut store, root, name, 0o640, node)
          .expect("create a name with no content");
        volume.chown(&mut store, inode, 123, 456).expect("owner");
        volume
          .link_no(&mut store, root, &format!("{name}-link"), inode)
          .expect("alias");
      }
      let snapshot = volume.snapshot(&mut store).expect("freeze");
      walk_origin(&volume, &store, snapshot)
        .expect("IPC metadata is a complete immutable origin")
        .encode()
    };
    let origin = Origin::decode(&encoded).expect("decode origin");
    assert!(
      origin.files.is_empty(),
      "no stream is represented as file bytes"
    );
    assert_eq!(origin.specials.len(), 5);
    let green = Green::with_origin(origin.clone());
    use slates_merge::special::SpecialKind;
    for (path, kind) in [
      ("pipe", SpecialKind::Fifo),
      ("socket", SpecialKind::Socket),
      ("disk", SpecialKind::BlockDevice { major: 8, minor: 1 }),
      ("whiteout", SpecialKind::CharDevice { major: 0, minor: 0 }),
      (
        "widest",
        SpecialKind::CharDevice {
          major: u32::MAX,
          minor: u32::MAX,
        },
      ),
    ] {
      let node = green.special(path).expect("metadata survived capture");
      assert_eq!((node.kind, node.uid, node.gid), (kind, 123, 456));
      assert_eq!(green.special(&format!("{path}-link")), Some(node));
    }
    assert_eq!(origin.hardlinks.len(), 5);
    assert_eq!(origin.encode(), encoded);
    assert_eq!(
      Green::with_origin(origin.clone()).head_identity(),
      Green::with_origin(Origin::decode(&encoded).expect("holder origin")).head_identity()
    );
  }

  /// AC-8.19 / T-8.17, AUD-13, §4.16 "Commit" in one exchange a version: B holds a record's inputs and C does not.
  /// Expect the record to carry its inputs to a set of targets that includes C, and to go bare once C holds them.
  #[test]
  fn a_record_carries_its_inputs_while_a_target_lacks_them() {
    let (local, second, third) = (HostId(1), HostId(2), HostId(3));
    let candidates = vec![local, second, third];
    let mut pending = PendingMergeRecord {
      value: MergeRecordValue {
        version: 1,
        increment: [1; 32],
        base: 0,
        inputs: Some([2; 32]),
        identity: [3; 32],
        evidence: Vec::new(),
        name: String::new(),
        require_evidence: false,
        owner: Principal::Uid {
          host: slates_db::HostId(0),
          uid: 0,
        },
        completion: None,
        signature: None,
        folded_below: 0,
        checkpoint_floor: 0,
        lineage: None,
      },
      inputs: Placement {
        candidates: candidates.clone(),
        acked: vec![local, second],
        mirror_acked: None,
        joint: Vec::new(),
      },
      record: Placement {
        candidates,
        acked: Vec::new(),
        mirror_acked: None,
        joint: Vec::new(),
      },
      first_period: None,
      work: None,
      lacking: BTreeMap::new(),
      building: BTreeMap::new(),
      behind: BTreeMap::new(),
      catching_up: BTreeMap::new(),
      enqueued_ns: 0,
      shipments: 0,
      inputs_manifest: None,
    };
    assert!(carries_inputs(&pending, &[second, third]));
    assert!(!carries_inputs(&pending, &[second]));
    pending.inputs.acked.push(third);
    assert!(!carries_inputs(&pending, &[second, third]));
    pending.value.inputs = None;
    pending.inputs.acked.clear();
    assert!(
      !carries_inputs(&pending, &[second, third]),
      "a version without inputs carries none"
    );
  }

  /// §4.16 "Commit" in one exchange a version: a shipment's frames come back as they were framed, an empty set too.
  #[test]
  fn a_merge_shipment_decodes_to_the_frames_it_was_made_from() {
    let frames = vec![b"record".to_vec(), Vec::new(), vec![7; 300]];
    let bytes = encode_shipment(&frames);
    let decoded = decode_shipment(&bytes).expect("a shipment decodes");
    assert_eq!(
      decoded,
      frames.iter().map(Vec::as_slice).collect::<Vec<_>>()
    );
    assert_eq!(decode_shipment(&encode_shipment(&[])), Some(Vec::new()));
  }

  /// CLAUDE.md §4 hostile input: a shipment whose count or a length runs past its bytes, a truncated header, bytes
  /// left over, or a count of `u32::MAX`, is refused, never read past its end or allocated for.
  #[test]
  fn a_hostile_merge_shipment_is_refused() {
    let good = encode_shipment(&[b"record".to_vec(), b"offer".to_vec()]);
    for cut in 0..good.len() {
      assert_eq!(decode_shipment(&good[..cut]), None, "truncated at {cut}");
    }
    let mut extra = good.clone();
    extra.push(0);
    assert_eq!(decode_shipment(&extra), None, "bytes left over");
    assert_eq!(
      decode_shipment(&u32::MAX.to_le_bytes()),
      None,
      "a count of u32::MAX"
    );
    let mut long = encode_shipment(&[b"record".to_vec()]);
    long[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
      decode_shipment(&long),
      None,
      "a frame length past the bytes"
    );
  }

  /// AC-6.3, §4.16 ordered holder replication; AUD-13: A and B place version 0 while C is
  /// unavailable. Expect version 1 to be shipped to B while C's version 0 remains owed. Once C
  /// acknowledges 0, its next shipment must be 1, preserving its contiguous chain.
  /// A-918: a holder that holds none of a green answers a later version of it behind, reached none, where it answered
  /// nothing before; its version 0 is still its next.
  #[test]
  fn a_holder_holding_none_of_a_green_stands_behind_a_later_version_and_next_at_version_zero() {
    let (later, zero, counted) = crate::daemon::audit_on_shard(|state| {
      let object = ObjectId([31; 16]);
      let sender = HostId(state.fleet.host().0 ^ 1);
      let later = record_standing(state, object, 2, sender);
      let zero = record_standing(state, object, 0, sender);
      (later, zero, state.refusals.get(OUT_OF_ORDER).copied())
    });
    assert_eq!(later, Some(RecordStanding::Behind { reached: None }));
    assert_eq!(zero, Some(RecordStanding::Next));
    assert_eq!(counted, Some(1), "still counted out of order");
  }

  /// A-918: an owner records a target's behind answer to a pending version on that version, counted, and ignores one for
  /// another version; a target that then acknowledged leaves.
  #[test]
  fn an_owner_records_a_targets_behind_answer_on_its_pending_version() {
    let (recorded, after_ack, heard, newcomer) = crate::daemon::audit_on_shard(|state| {
      let local = state.fleet.host();
      let newcomer = HostId(local.0 ^ 1);
      let object = ObjectId([32; 16]);
      let candidates = vec![local, newcomer];
      state.merge.pending.entry(object).or_default().insert(
        2,
        PendingMergeRecord {
          value: MergeRecordValue {
            version: 2,
            increment: [1; 32],
            base: 1,
            inputs: None,
            identity: [3; 32],
            evidence: Vec::new(),
            name: String::new(),
            require_evidence: false,
            owner: Principal::Uid {
              host: slates_db::HostId(0),
              uid: 0,
            },
            completion: None,
            signature: None,
            folded_below: 0,
            checkpoint_floor: 0,
            lineage: None,
          },
          inputs: Placement {
            candidates: candidates.clone(),
            acked: candidates.clone(),
            mirror_acked: None,
            joint: Vec::new(),
          },
          record: Placement {
            candidates,
            acked: vec![local],
            mirror_acked: None,
            joint: Vec::new(),
          },
          first_period: None,
          work: None,
          lacking: BTreeMap::new(),
          building: BTreeMap::new(),
          behind: BTreeMap::new(),
          catching_up: BTreeMap::new(),
          enqueued_ns: 0,
          shipments: 0,
          inputs_manifest: None,
        },
      );
      let behind = |sequence| {
        slates_cluster::content::ContentMessage::Behind {
          object,
          sequence,
          reached: None,
        }
        .encode()
      };
      record_behind_answers(
        state,
        (object, 2),
        &[(newcomer, behind(2)), (newcomer, behind(3))],
      );
      let pending_behind = |state: &ShardState| {
        state
          .merge
          .pending
          .get(&object)
          .and_then(|green| green.records.get(&2))
          .map(|pending| pending.behind.clone())
      };
      let recorded = pending_behind(state);
      if let Some(pending) = state
        .merge
        .pending
        .get_mut(&object)
        .and_then(|green| green.records.get_mut(&2))
      {
        pending.record.acked.push(newcomer);
      }
      record_behind_answers(state, (object, 2), &[]);
      (
        recorded,
        pending_behind(state),
        state.refusals.get(BEHIND_HEARD).copied(),
        newcomer,
      )
    });
    assert_eq!(recorded, Some(BTreeMap::from([(newcomer, None)])));
    assert_eq!(heard, Some(1), "the answer of its own version alone");
    assert!(
      after_ack.is_some_and(|behind| behind.is_empty()),
      "an acknowledging target leaves"
    );
  }

  #[test]
  fn a_silent_candidate_does_not_block_the_next_versions_quorum() {
    let (before, after, placed) = crate::daemon::audit_on_shard(|state| {
      let local = state.fleet.host();
      let second = HostId(local.0 ^ 1);
      let third = HostId(local.0 ^ 2);
      let quorum = Quorum { f: 1 };
      state.fleet = slates_cluster::fleet::FleetNode::new(local, quorum, &[second, third]);
      let object = ObjectId([21; 16]);
      let candidates = vec![local, second, third];
      for version in 0..=1 {
        state.merge.pending.entry(object).or_default().insert(
          version,
          PendingMergeRecord {
            value: MergeRecordValue {
              version,
              increment: [1; 32],
              base: 0,
              inputs: Some([2; 32]),
              identity: [3; 32],
              evidence: Vec::new(),
              name: String::new(),
              require_evidence: false,
              owner: Principal::Uid {
                host: slates_db::HostId(0),
                uid: 0,
              },
              completion: None,
              signature: None,
              folded_below: 0,
              checkpoint_floor: 0,
              lineage: None,
            },
            inputs: Placement {
              candidates: candidates.clone(),
              acked: candidates.clone(),
              mirror_acked: None,
              joint: Vec::new(),
            },
            record: Placement {
              candidates: candidates.clone(),
              acked: Vec::new(),
              mirror_acked: None,
              joint: Vec::new(),
            },
            first_period: None,
            work: None,
            lacking: BTreeMap::new(),
            building: BTreeMap::new(),
            behind: BTreeMap::new(),
            catching_up: BTreeMap::new(),
            enqueued_ns: 0,
            shipments: 0,
            inputs_manifest: None,
          },
        );
      }
      let placement = |acked| Placement {
        candidates: candidates.clone(),
        acked,
        mirror_acked: None,
        joint: Vec::new(),
      };
      record_merge_acks(
        state,
        local,
        object,
        0,
        placement(vec![local, second]),
        quorum,
      );
      let shipments = |state: &mut ShardState| {
        next_merge_work(state, local, 0)
          .into_iter()
          .filter_map(|item| match item {
            MergeWork::Ship {
              version, targets, ..
            } => Some((version, targets)),
            MergeWork::ShipWorkCatalog(_) => None,
          })
          .collect::<Vec<_>>()
      };
      let before = shipments(state);
      record_merge_acks(
        state,
        local,
        object,
        1,
        placement(vec![local, second]),
        quorum,
      );
      let placed = placed_version(state, object);
      record_merge_acks(state, local, object, 0, placement(vec![third]), quorum);
      let after = shipments(state);
      (before, after, placed)
    });
    assert!(
      before.iter().any(|(version, _)| *version == 1),
      "the available holder never received version 1: {before:?}"
    );
    assert!(
      before.iter().any(|(version, _)| *version == 0),
      "the missing holder still needs version 0"
    );
    assert_eq!(placed, Some(1));
    assert_eq!(
      after
        .iter()
        .map(|(version, _)| *version)
        .collect::<Vec<_>>(),
      vec![1]
    );
  }

  fn value() -> MergeRecordValue {
    MergeRecordValue {
      version: 3,
      increment: [5u8; 32],
      base: 2,
      inputs: Some([9u8; 32]),
      identity: [7u8; 32],
      evidence: vec![[1u8; 32]],
      name: "green".to_owned(),
      require_evidence: true,
      owner: Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1000,
      },
      completion: Some(SubmitCompletion {
        origin: 11,
        client: 12,
        sequence: 13,
        work: Some(DbVolumeId { bytes: [14u8; 16] }),
      }),
      signature: Some(slates_db::catalog::SignatureVerdict {
        kind: 1,
        detail: 0,
        fingerprint: [15u8; 32],
      }),
      folded_below: 2,
      checkpoint_floor: 1,
      lineage: Some(slates_db::catalog::RepositoryId { bytes: [16u8; 16] }),
    }
  }

  /// A-921's second mode (2) (main 01a20182's ruling of 2026-11-27): a version's record re-derived by its owner after a
  /// warm restart joins the one a holder holds where only the owner's floors differ. Do: join records of one version
  /// differing in their checkpoint floor, then in their fold floor, then in a content field (the head identity), and one
  /// with a value that is no merge record. Expect: the floors joined by their greater, the rest the held record's; the
  /// identity's difference another proposal, as is a value that is not a merge record; and neither joined value said to
  /// replace the held one, while the other proposal does.
  #[test]
  fn a_versions_record_with_other_floors_joins_the_held_one_and_other_content_does_not() {
    let held = MergeRecordValue {
      checkpoint_floor: 1,
      folded_below: 3,
      ..value()
    };
    let restarted = MergeRecordValue {
      checkpoint_floor: 0,
      folded_below: 4,
      ..held.clone()
    };
    let joined = joined_floors(&held.to_record_bytes(), &restarted.to_record_bytes())
      .and_then(|bytes| MergeRecordValue::from_record_bytes(&bytes));
    let expected = MergeRecordValue {
      checkpoint_floor: 1,
      folded_below: 4,
      ..held.clone()
    };
    assert_eq!(
      joined,
      Some(expected),
      "each floor its greater, the rest the held record's"
    );
    assert!(!replaces(
      &held.to_record_bytes(),
      &restarted.to_record_bytes()
    ));
    let other = MergeRecordValue {
      identity: [9; 32],
      ..held.clone()
    };
    assert_eq!(
      joined_floors(&held.to_record_bytes(), &other.to_record_bytes()),
      None
    );
    assert!(replaces(&held.to_record_bytes(), &other.to_record_bytes()));
    assert_eq!(
      joined_floors(&held.to_record_bytes(), b"no merge record"),
      None
    );
  }

  /// A merge record's value encodes deterministically and round-trips exactly.
  #[test]
  fn a_merge_record_value_round_trips_and_is_deterministic() {
    let bytes = value().to_record_bytes();
    assert_eq!(bytes, value().to_record_bytes());
    assert_eq!(MergeRecordValue::from_record_bytes(&bytes), Some(value()));
    let origin_only = MergeRecordValue {
      version: 0,
      increment: [0u8; 32],
      base: 0,
      inputs: None,
      identity: [7u8; 32],
      evidence: Vec::new(),
      name: String::new(),
      require_evidence: false,
      owner: Principal::Uid {
        host: slates_db::HostId(0),
        uid: 0,
      },
      completion: None,
      signature: None,
      folded_below: 0,
      checkpoint_floor: 0,
      lineage: None,
    };
    assert_eq!(
      MergeRecordValue::from_record_bytes(&origin_only.to_record_bytes()),
      Some(origin_only)
    );
  }

  /// A-932's sibling (GAPS, main's ruling of 2026-11-27 07:08): a green made alone and adopted later as a repository's
  /// root is a lineage's root on its holder too. Do: recompute version 0 of a green minted standing alone, its record
  /// naming no lineage, so its replica stands alone; then note the names-log part a repository's creation ships when it
  /// adopts it as its root, and a branch made from it at version 0; recompute the branch's version 0. Expect the branch
  /// made (branched, lent, nothing copied), the root and the branch members of the repository's lineage, no
  /// `merge.replica.branch_source_behind`. Red before: the branch refused out of order, its source standing alone and
  /// so no lineage's member (`Greens::branch` refuses it `Stale`), counted behind, retried without end.
  #[test]
  fn a_lone_green_adopted_as_a_root_is_branched_on_its_holder() {
    let (zero, branched, lineages, behind) = crate::daemon::audit_on_shard(|state| {
      let empty = Green::new().head_identity();
      let root = green_standing_alone(state);
      state.merge.memberships_built = true;
      let zero = recompute(state, root, &version_zero(empty), None);
      let repository = slates_db::catalog::RepositoryId { bytes: root.0 };
      let branch = family_id(2, 3);
      note_names_part(
        state,
        &names_part(
          repository,
          vec![
            joined(repository, root, slates_db::catalog::MemberOrigin::Root),
            joined(
              repository,
              branch,
              slates_db::catalog::MemberOrigin::Branch {
                from: DbVolumeId { bytes: root.0 },
                version: 0,
              },
            ),
          ],
        ),
      );
      let branched = recompute(state, branch, &member_version_zero(repository, empty), None);
      let lineages =
        [root, branch].map(|green| state.merge.replicas.lineage_of(&replica_key(green)));
      (
        zero,
        branched,
        (lineages, repository),
        counted(state, BRANCH_SOURCE_BEHIND),
      )
    });
    assert_eq!(zero, Ok(()), "the lone green made at once");
    assert_eq!(branched, Ok(()), "the branch made from the adopted root");
    let (lineages, repository) = lineages;
    assert_eq!(
      lineages,
      [Some(repository), Some(repository)],
      "one lineage, founded by the adopted root"
    );
    assert_eq!(behind, 0, "never behind its source");
  }

  /// A-932, golden vector: version 0's record of a member of a repository's lineage, format 5, byte for byte (the class
  /// byte, the magic "GMRC", the version 5, then the value by the canonical codec, the lineage last). A change here is a
  /// wire change between holders: bump [`RECORD_VERSION`] with it.
  #[test]
  fn a932_a_members_version_zero_record_is_its_golden_bytes() {
    let record = MergeRecordValue {
      version: 0,
      increment: [0u8; 32],
      base: 0,
      inputs: None,
      identity: [7u8; 32],
      evidence: Vec::new(),
      name: "g".to_owned(),
      require_evidence: false,
      owner: Principal::Uid {
        host: slates_db::HostId(2),
        uid: 1,
      },
      completion: None,
      signature: None,
      folded_below: 0,
      checkpoint_floor: 0,
      lineage: Some(slates_db::catalog::RepositoryId { bytes: [16u8; 16] }),
    };
    let bytes = record.to_record_bytes();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hex, GOLDEN_MEMBER_VERSION_ZERO);
    let alone = MergeRecordValue {
      lineage: None,
      ..record
    }
    .to_record_bytes();
    let hex: String = alone.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hex, GOLDEN_ALONE_VERSION_ZERO);
  }

  /// The golden bytes of [`a932_a_members_version_zero_record_is_its_golden_bytes`]'s member record, in hex.
  const GOLDEN_MEMBER_VERSION_ZERO: &str = concat!(
    "02474d524305000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "000000000000000000000707070707070707070707070707070707070707070707070707070707070707000000000100",
    "000067000000000002000000000000000100000000000000000000000000000000000000000001101010101010101010",
    "10101010101010"
  );
  /// The same record standing alone: its last byte the lineage's absence.
  const GOLDEN_ALONE_VERSION_ZERO: &str = concat!(
    "02474d524305000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "000000000000000000000707070707070707070707070707070707070707070707070707070707070707000000000100",
    "000067000000000002000000000000000100000000000000000000000000000000000000000000"
  );

  /// A-932, hostile input: a record of format 4, which named no lineage, is refused typed, never read as standing alone.
  #[test]
  fn a932_a_merge_record_of_format_4_is_refused_typed() {
    let mut format_4 = value().to_record_bytes();
    if let Some(version) = format_4.get_mut(5..9) {
      version.copy_from_slice(&4u32.to_le_bytes());
    }
    assert_eq!(
      MergeRecordValue::decode_record(&format_4),
      Err(RecordRefused::Version {
        found: 4,
        expected: RECORD_VERSION,
      })
    );
  }

  /// Hostile input: every truncation and any trailing byte is refused, never a panic.
  #[test]
  fn a_truncated_or_padded_merge_record_value_is_refused() {
    let bytes = value().to_record_bytes();
    for cut in 0..bytes.len() {
      assert!(
        MergeRecordValue::from_record_bytes(&bytes[..cut]).is_none(),
        "cut to {cut} bytes"
      );
    }
    let mut padded = bytes;
    padded.push(0);
    assert!(MergeRecordValue::from_record_bytes(&padded).is_none());
  }

  /// A-255, hostile input: a merge record of another format version is refused typed with the version it carries, and
  /// an unversioned record an earlier layout wrote (the value right after the class byte) and a foreign magic are refused
  /// malformed. None is decoded by a second path.
  #[test]
  fn a_merge_record_of_another_format_is_refused_typed() {
    let bytes = value().to_record_bytes();
    let mut other_version = bytes.clone();
    if let Some(version) = other_version.get_mut(5..9) {
      version.copy_from_slice(&RECORD_VERSION.saturating_add(1).to_le_bytes());
    }
    assert_eq!(
      MergeRecordValue::decode_record(&other_version),
      Err(RecordRefused::Version {
        found: RECORD_VERSION.saturating_add(1),
        expected: RECORD_VERSION,
      })
    );
    // A-288: a record of format 1, whose completion carried no submitting work, is refused typed, never read without it.
    let mut before_the_work = value().to_record_bytes();
    if let Some(version) = before_the_work.get_mut(5..9) {
      version.copy_from_slice(&1u32.to_le_bytes());
    }
    assert_eq!(
      MergeRecordValue::decode_record(&before_the_work),
      Err(RecordRefused::Version {
        found: 1,
        expected: RECORD_VERSION,
      })
    );
    let unversioned = crate::catalog::tagged(crate::catalog::MERGE_CLASS, value().to_bytes());
    assert_eq!(
      MergeRecordValue::decode_record(&unversioned),
      Err(RecordRefused::Malformed)
    );
    let mut foreign_magic = bytes;
    if let Some(magic) = foreign_magic.get_mut(1) {
      *magic ^= 0xff;
    }
    assert_eq!(
      MergeRecordValue::decode_record(&foreign_magic),
      Err(RecordRefused::Malformed)
    );
    let head_class = crate::catalog::tagged(crate::catalog::MERGE_CLASS ^ 0xff, value().to_bytes());
    assert_eq!(
      MergeRecordValue::decode_record(&head_class),
      Err(RecordRefused::OtherClass)
    );
  }

  /// The inputs archive's identity is a function of the bytes alone: the same bytes name one
  /// manifest whatever the header's informational fields, and different bytes another.
  #[test]
  fn the_inputs_archive_identity_follows_the_bytes() {
    let one = MergeShardState::inputs_archive(b"inputs", 0, 4096);
    let same = MergeShardState::inputs_archive(b"inputs", 99, 8192);
    let other = MergeShardState::inputs_archive(b"other!", 0, 4096);
    assert_eq!(one.manifest_identity(), same.manifest_identity());
    assert_ne!(one.manifest_identity(), other.manifest_identity());
    assert_eq!(
      MergeShardState::inputs_identity(b"inputs", 8192),
      one.manifest_identity()
    );
    assert_eq!(Archive::content(&one.chunks[0]).unwrap(), b"inputs");
  }

  /// §4.16 "Apply on holders" ("the holder finds the version's inputs in its content hold"): the
  /// identity a merge record names its inputs by is the identity the content hold keys the shipped
  /// archive by — put, hold and record agree — so a holder that acknowledged the put finds the inputs
  /// when the record arrives, and recomputes from exactly those bytes. Non-vacuous: the tree's own
  /// identity, which the record named until 2026-09-16, is not a key the hold has, and a record naming
  /// it waited `INPUTS_UNHELD` every period for good
  /// (`docs/bugs/2026-09-16-merge-record-names-inputs-by-the-tree-only-identity.md`).
  #[test]
  fn the_record_names_the_inputs_by_the_identity_the_hold_keys_by() {
    let bytes = b"the increment's chain entry";
    let named = MergeShardState::inputs_identity(bytes, 4096);
    let object = ObjectId::new(slates_db::HostId(1), 1);
    let tree_only = MergeShardState::inputs_archive(bytes, 0, 4096)
      .manifest
      .identity();
    let (held, found, by_tree) = crate::daemon::audit_on_shard(move |state| {
      let mut hold = slates_cluster::content::ContentHold::new();
      let held = hold
        .hold(
          &mut crate::content_holder::hold_space(&mut state.store),
          object,
          slates_cluster::content::Placed::default(),
          MergeShardState::inputs_archive(bytes, 0, 4096),
        )
        .expect("the inputs archive is whole and verifies");
      let arena = state.store.content.arena();
      let found = hold
        .archive_of(arena, object, &named)
        .expect("the holder finds the inputs the record names");
      let by_tree = hold.archive_of(arena, object, &tree_only).is_some();
      (held, found, by_tree)
    });
    assert_eq!(named, held, "the record names what the hold keys by");
    assert_eq!(Archive::content(&found.chunks[0]).unwrap(), bytes);
    assert_ne!(
      tree_only, held,
      "the tree's own identity is not the hold's key (format minor 2)"
    );
    assert!(
      !by_tree,
      "a record naming the tree's identity finds nothing"
    );
  }

  /// Holds `archive` for `object` in the shard's own content hold, as a holder that acknowledged its put holds it: the
  /// manifest identity held.
  fn hold_for(state: &mut ShardState, object: ObjectId, archive: Archive) -> [u8; 32] {
    state
      .held_content
      .hold(
        &mut crate::content_holder::hold_space(&mut state.store),
        object,
        slates_cluster::content::Placed::default(),
        archive,
      )
      .expect("the inputs archive is whole and verifies")
  }

  /// A-383, §4.16 "Apply on holders": inputs are cut into chunks at fixed offsets, so inputs that repeat a chunk's bytes
  /// at the cut name one chunk at more than one extent, and a holder that restored them within the archive's distinct
  /// chunks and one chunk more refused them at every shipment, for good. Do: hold the inputs archive of bytes holding a
  /// run of one byte three chunks long, and read the inputs as a holder recomputing a version does. Expect the very
  /// bytes; the archive naming a chunk at more than one extent (the case meant); twice their size charged to the shard's
  /// budget while they are held, and all of it given back once the charge is released.
  #[test]
  fn a_holder_reads_inputs_that_repeat_a_chunk_and_charges_them_while_it_holds_them() {
    let chunk = crate::merge_origin::inputs_chunk_bytes();
    let mut bytes = b"before the run".to_vec();
    bytes.extend(std::iter::repeat_n(b'r', chunk * 3));
    bytes.extend_from_slice(b"after the run");
    let archive = MergeShardState::inputs_archive(&bytes, 0, 4096);
    let named_twice = archive.chunks.len() > archive.referenced_chunks().len();
    let object = ObjectId::new(slates_db::HostId(1), 1);
    let (read, charged, left) = crate::daemon::audit_on_shard(move |state| {
      let manifest = hold_for(state, object, archive);
      let before = state.store.budget.committed();
      let held = held_inputs(state, object, manifest);
      let charged = state.store.budget.committed() - before;
      let read = held.map(|held| {
        state.store.budget.release(held.charge);
        held.bytes
      });
      (read, charged, state.store.budget.committed() - before)
    });
    assert!(named_twice, "the inputs archive names one chunk twice");
    assert_eq!(read, Ok(bytes.clone()), "the holder reads the very inputs");
    assert_eq!(
      charged,
      u64::try_from(bytes.len()).unwrap() * RECOMPUTE_COPIES,
      "what the recomputation holds is charged while it holds it"
    );
    assert_eq!(left, 0, "the charge is given back whole");
  }

  /// Shape: the reduced reserve the over-budget test's shard runs with, so a manifest naming one chunk past what the
  /// shard admits names a few dozen extents, not the machine's measured production reserve.
  const OVER_BUDGET_RESERVE: u64 = 32 << 20;

  /// A-383, CLAUDE.md §4 hostile input (AUD-29-13): a manifest naming one chunk at more extents than the shard can hold
  /// the inputs of is refused before a byte of them is reserved, as the cap of distinct chunks refused it before. Do: on
  /// a shard with a reduced reserve, hold an inputs archive of one chunk named at enough extents that twice their bytes
  /// pass what the shard could admit, and read the inputs as a holder recomputing a version does. Expect the read
  /// refused `merge.inputs_over_budget`, with the shard's budget as it was.
  #[test]
  fn inputs_naming_a_chunk_past_what_the_shard_admits_are_refused_before_any_is_gathered() {
    let object = ObjectId::new(slates_db::HostId(1), 1);
    let (refused, before, after) = crate::daemon::audit_on_shard_configured(
      move |state| {
        let chunk = crate::merge_origin::inputs_chunk_bytes();
        let mut archive = MergeShardState::inputs_archive(&vec![b'r'; chunk], 0, 4096);
        let len = u64::try_from(chunk).unwrap();
        let named = state.store.admittable() / (len * RECOMPUTE_COPIES) + 1;
        let slates_archive::Node::Directory(entries) = &mut archive.manifest else {
          panic!("an inputs archive is one directory");
        };
        let entry = entries
          .first_mut()
          .expect("an inputs archive has its one file");
        let slates_archive::Node::File(extents) = &mut entry.node else {
          panic!("the inputs entry is a file");
        };
        let one = *extents.first().expect("one chunk, one extent");
        *extents = (0..named)
          .map(|at| slates_archive::Extent {
            offset: at * len,
            ..one
          })
          .collect();
        entry.meta.size = named * len;
        let manifest = hold_for(state, object, archive);
        let before = state.store.budget.committed();
        let refused = held_inputs(state, object, manifest).err();
        (refused, before, state.store.budget.committed())
      },
      |config| config.reserve_per_shard = OVER_BUDGET_RESERVE,
    );
    assert_eq!(
      refused,
      Some(INPUTS_OVER_BUDGET),
      "the inputs are refused at the shard's budget"
    );
    assert_eq!(before, after, "nothing is left charged");
  }

  /// Lane (A), condition 3 (A-714's retention; chain entry format 6): a version's increment is held in the owner shard's
  /// content store, charged against the shard's room, and refused typed there. Do: on a shard with a reduced reserve,
  /// hold a 3 MiB increment through `hold_increment`, then one a chunk past what the shard can still admit, then give the
  /// first back as a refused verdict's. Expect: the first held fresh, its bytes charged to the shard (at least its
  /// length); the second refused `BudgetExceeded` naming no more than the shard could admit, with nothing more charged;
  /// and the charge back to what it was once the first is given back.
  #[test]
  fn an_increment_is_held_charged_and_refused_typed_at_the_shards_room() {
    let green = DbVolumeId { bytes: [44; 16] };
    let (fresh, held_charge, refused, after_refusal, released) =
      crate::daemon::audit_on_shard_configured(
        move |state| {
          let before = state.store.budget.replicated();
          let first: Vec<u8> = (0..3u32 << 20)
            .map(|at| u8::try_from(at % 251).unwrap())
            .collect();
          let held = hold_increment(state, green, 1, &first).expect("room for 3 MiB");
          let held_charge = state.store.budget.replicated() - before;
          let past = usize::try_from(state.store.admittable()).unwrap()
            + crate::merge_origin::inputs_chunk_bytes();
          let second: Vec<u8> = (0..past)
            .map(|at| u8::try_from(at % 241).unwrap())
            .collect();
          let refused = hold_increment(state, green, 2, &second).err();
          let after_refusal = state.store.budget.replicated() - before;
          release_refused_increment(state, green, held);
          (
            held.fresh,
            held_charge,
            refused,
            after_refusal,
            state.store.budget.replicated() - before,
          )
        },
        |config| config.reserve_per_shard = OVER_BUDGET_RESERVE,
      );
    assert!(fresh, "the hold stored the increment");
    assert!(
      held_charge >= 3 << 20,
      "the increment is charged to the shard: {held_charge} bytes"
    );
    assert!(
      matches!(refused, Some(Refusal::BudgetExceeded { .. })),
      "an increment past the shard's room is refused typed: {refused:?}"
    );
    assert_eq!(
      after_refusal, held_charge,
      "the refusal left nothing charged"
    );
    assert_eq!(
      released, 0,
      "a refused verdict's increment gives its charge back whole"
    );
  }

  /// A version's inputs archive over two whole inputs chunks and half of a third (A-286).
  fn three_chunk_archive() -> Archive {
    let chunk = crate::merge_origin::inputs_chunk_bytes();
    let bytes: Vec<u8> = (0..chunk * 2 + chunk / 2)
      .map(|at| u8::try_from(at % 253).unwrap())
      .collect();
    MergeShardState::inputs_archive(&bytes, 0, 4096)
  }

  /// The chunks a shipment's chunk requests carry, by identity, in order.
  fn shipped_chunks(inputs: &ShipInputs) -> Vec<[u8; 32]> {
    inputs
      .chunks
      .iter()
      .map(
        |frame| match slates_cluster::content::ContentMessage::decode(frame) {
          Ok(slates_cluster::content::ContentMessage::Chunk { chunk, .. }) => chunk.identity,
          other => panic!("a chunk request: {other:?}"),
        },
      )
      .collect()
  }

  /// §4.16 "Commit" (A-286): a shipment carries its inputs' offer and at most its bound of the chunks its targets lack,
  /// in reference order, never none. Do: cut shipments of a three-chunk inputs archive for targets lacking every chunk
  /// under a bound of one chunk, of two, of zero bytes, and past the whole; and for targets lacking only the last chunk.
  /// Expect: the first chunk, the first two, the first alone (at least one goes), all three and whole; the last alone
  /// and whole; each shipment with the offer of the version's inputs.
  #[test]
  fn a_shipment_carries_at_most_its_bound_of_what_its_targets_lack() {
    let archive = three_chunk_archive();
    let object = ObjectId([41; 16]);
    let ids = archive.referenced_chunks();
    let chunk = u64::try_from(crate::merge_origin::inputs_chunk_bytes()).unwrap();
    let carried = |lacking: Option<&[[u8; 32]]>, bound: u64| {
      let cut = ShipInputs::cut(&InputsSource::Whole(&archive), (object, 4), lacking, bound);
      assert!(
        matches!(
          slates_cluster::content::ContentMessage::decode(&cut.offer),
          Ok(slates_cluster::content::ContentMessage::Offer { sequence: 4, .. })
        ),
        "the shipment offers the version's inputs"
      );
      (shipped_chunks(&cut), cut.whole)
    };
    assert_eq!(ids.len(), 3);
    assert_eq!(carried(None, chunk), (ids[..1].to_vec(), false));
    assert_eq!(carried(None, 2 * chunk), (ids[..2].to_vec(), false));
    assert_eq!(
      carried(None, 0),
      (ids[..1].to_vec(), false),
      "at least one chunk goes"
    );
    assert_eq!(carried(None, u64::MAX), (ids.clone(), true));
    assert_eq!(carried(Some(&ids[2..]), chunk), (ids[2..].to_vec(), true));
  }

  /// A-920 7c. Do: hold an input of two and a half chunks through `IncrementHold`, a unit a call, its chunks hashed a
  /// quarter chunk a unit (the slice the test chooses, never the shard's live quantum: a copy slice from a loaded
  /// shard's quantum is a chunk or more, and the count then certified nothing, w-hg's focused set at load 50-60), and
  /// the same bytes through `hold_increment` for another green. Expect: the same inputs named, identity and length, in
  /// exactly the units the slice makes: each chunk's hashing a unit a slice (4, 4 and 2), the stage opened, each chunk
  /// copied and the stage completed, 15.
  #[test]
  fn an_increment_held_a_slice_a_unit_names_the_inputs_held_whole() {
    let chunk = crate::merge_origin::inputs_chunk_bytes();
    let slice = chunk / 4;
    let bytes: Vec<u8> = (0..chunk * 2 + chunk / 2)
      .map(|at| u8::try_from(at % 247).unwrap())
      .collect();
    let (stepped, whole, units) = crate::daemon::audit_on_shard(move |state| {
      let mut hold = IncrementHold::begin(DbVolumeId { bytes: [45; 16] }, 1);
      let mut units = 0u64;
      let stepped = loop {
        units += 1;
        if let Some(held) = hold.unit(state, (&bytes, slice)) {
          break held.expect("room for the input");
        }
      };
      let whole = hold_increment(state, DbVolumeId { bytes: [46; 16] }, 1, &bytes)
        .expect("room for the input");
      (stepped.inputs, whole.inputs, units)
    });
    assert_eq!(stepped, whole, "the inputs held a slice a unit");
    // Hashing: two whole chunks of four slices each and a half chunk of two; then the stage opened, three chunks
    // copied and the stage completed.
    let hashing = 2 * chunk.div_ceil(slice) + (chunk / 2).div_ceil(slice);
    assert_eq!(units, (hashing + 1 + 3 + 1) as u64, "the hold's units");
    assert_eq!(units, 15, "the hold's units at a quarter chunk a slice");
  }

  /// A later version's shipments cut as views of the owner's content store (chain entry format 6: its increment held as
  /// the version's inputs archive, its manifest read once, its chunks lent from their blocks) are byte for byte the
  /// shipments a whole archive of the same bytes makes: the same offer, the same chunk requests in the same order, the
  /// same wholeness. Do: hold each input through `hold_increment` on a shard and cut both ways for targets lacking every
  /// chunk and lacking only the last, under bounds of zero, one chunk, two and past the whole, over a three-chunk input
  /// whose last chunk is short, and over one that repeats a chunk. Expect: equal shipments every time, and the held
  /// increment read back whole (`increment_of`).
  #[test]
  fn a_shipment_cut_from_held_chunks_is_the_whole_archives_byte_for_byte() {
    let chunk = crate::merge_origin::inputs_chunk_bytes();
    let short: Vec<u8> = (0..chunk * 2 + chunk / 2)
      .map(|at| u8::try_from(at % 253).unwrap())
      .collect();
    let mut repeating = vec![7u8; chunk * 2];
    repeating.extend((0..chunk / 3).map(|at| u8::try_from(at % 251).unwrap()));
    let green = DbVolumeId { bytes: [43; 16] };
    let object = ObjectId(green.bytes);
    let step = u64::try_from(chunk).unwrap();
    for (version, bytes) in [(4, short), (5, repeating)] {
      let mismatches = crate::daemon::audit_on_shard(move |state| {
        let held = hold_increment(state, green, version, &bytes).expect("room for the input");
        let whole = MergeShardState::inputs_archive(&bytes, 0, archive_page(state));
        let manifest = state
          .held_content
          .held_manifest(state.store.content.arena(), object, &held.inputs.identity)
          .expect("the manifest is held");
        let ids = whole.referenced_chunks();
        let last = ids.last().copied().into_iter().collect::<Vec<_>>();
        let mut mismatches = Vec::new();
        for lacking in [None, Some(last.as_slice())] {
          for bound in [0, step, 2 * step, u64::MAX] {
            let from_whole =
              ShipInputs::cut(&InputsSource::Whole(&whole), (object, 4), lacking, bound);
            let lent = ShipInputs::cut(
              &InputsSource::Lent {
                manifest: &manifest,
                held: LentChunks::Held(HeldChunks::of(state, object, held.inputs.identity)),
              },
              (object, 4),
              lacking,
              bound,
            );
            if (lent.offer, lent.chunks, lent.whole)
              != (from_whole.offer, from_whole.chunks, from_whole.whole)
            {
              mismatches.push((lacking.is_some(), bound));
            }
          }
        }
        let read = increment_of(state, green, &held.inputs).map(|read| read.into_owned());
        assert!(
          read.as_deref() == Some(&bytes[..]),
          "the held increment reads back whole"
        );
        mismatches
      });
      assert_eq!(mismatches, Vec::new(), "every cut equal");
    }
  }

  /// §4.16 "Commit" (A-286): the owner reads what each target answered about a version's inputs, and ships each what it
  /// lacks next. Do: pend a version whose inputs two targets lack; record B's missing set naming one chunk, C's content
  /// acknowledgement, and answers bound to another version, to another manifest and to another holder; group the next
  /// shipment's targets; then record C answering nothing to a shipment of the record alone, and group again. Expect: B's
  /// missing set kept and C counted as holding the inputs, the progress counted; the foreign answers change nothing; the
  /// next shipment carries B the one chunk and C the record alone; once C answers nothing, C is sent the inputs from
  /// their first chunk again.
  #[test]
  fn a_targets_answer_names_what_its_next_shipment_carries() {
    let (first, second, progressed) = crate::daemon::audit_on_shard(|state| {
      use slates_cluster::content::{ContentAck, ContentMessage};
      let local = state.fleet.host();
      let (b, c) = (HostId(local.0 ^ 1), HostId(local.0 ^ 2));
      state.fleet = slates_cluster::fleet::FleetNode::new(local, Quorum { f: 1 }, &[b, c]);
      let object = ObjectId([42; 16]);
      let manifest = [8; 32];
      let lacked = [5; 32];
      let candidates = vec![local, b, c];
      state.merge.pending.entry(object).or_default().insert(
        1,
        PendingMergeRecord {
          value: MergeRecordValue {
            inputs: Some(manifest),
            version: 1,
            ..value()
          },
          inputs: Placement {
            candidates: candidates.clone(),
            acked: vec![local],
            mirror_acked: None,
            joint: Vec::new(),
          },
          record: Placement {
            candidates,
            acked: Vec::new(),
            mirror_acked: None,
            joint: Vec::new(),
          },
          first_period: None,
          work: None,
          lacking: BTreeMap::new(),
          building: BTreeMap::new(),
          behind: BTreeMap::new(),
          catching_up: BTreeMap::new(),
          enqueued_ns: 0,
          shipments: 0,
          inputs_manifest: None,
        },
      );
      let ack = |holder, sequence, manifest| {
        ContentMessage::Ack(ContentAck {
          holder,
          object,
          sequence,
          manifest,
        })
        .encode()
      };
      let missing = ContentMessage::Missing {
        object,
        sequence: 1,
        manifest,
        missing: vec![lacked],
      }
      .encode();
      record_inputs_answers(
        state,
        (object, 1, Some(manifest)),
        vec![
          (b, missing),
          (c, ack(c, 1, manifest)),
          (b, ack(b, 2, manifest)),
          (b, ack(b, 1, [9; 32])),
          (b, ack(c, 1, manifest)),
        ],
        true,
      );
      let groups = |state: &ShardState| {
        state
          .merge
          .pending
          .get(&object)
          .and_then(|pending_green| pending_green.records.get(&1))
          .map(|pending| ship_groups(pending, &[b, c]))
          .unwrap()
      };
      let first = groups(state);
      record_inputs_answers(
        state,
        (object, 1, Some(manifest)),
        vec![(c, Vec::new())],
        false,
      );
      let second = groups(state);
      let progressed = state.refusals.get(INPUTS_PROGRESSED).copied();
      (
        first.into_iter().collect::<Vec<_>>(),
        second.into_iter().collect::<Vec<_>>(),
        progressed,
      )
    });
    let lacked = [5; 32];
    assert_eq!(
      first.iter().map(|(_, hosts)| hosts.len()).sum::<usize>(),
      2,
      "both targets are grouped once: {first:?}"
    );
    assert!(
      first
        .iter()
        .any(|(carry, _)| *carry == Carry::Lacking(vec![lacked])),
      "B is sent the one chunk it lacks: {first:?}"
    );
    assert!(
      first.iter().any(|(carry, _)| *carry == Carry::Record),
      "C, holding the inputs, is sent the record alone: {first:?}"
    );
    assert!(
      second.iter().any(|(carry, _)| *carry == Carry::Inputs),
      "C, answering nothing to the record alone, is offered the inputs again: {second:?}"
    );
    assert_eq!(progressed, Some(1), "one shipment's answers made progress");
  }

  /// A family's ids for A-908's tests: the repository's (its number 1), and greens minted to join it, each by another
  /// creator and number, as branches made on other nodes' requests are.
  fn family_id(creator: u64, number: u32) -> ObjectId {
    ObjectId::family(slates_db::HostId(creator), 0, 7, number).expect("a family id")
  }

  /// A names-log part recording `changes`, as an owner ships one (A-636 part 2b).
  fn names_part(
    repository: slates_db::catalog::RepositoryId,
    changes: Vec<slates_db::catalog::LoggedChange>,
  ) -> Vec<u8> {
    let to = u64::try_from(changes.len()).unwrap();
    let record = slates_db::catalog::StateLogRecord {
      repository,
      log: slates_db::catalog::StateLog::Names,
      from: 0,
      to,
      identity: slates_db::catalog::OperationIdentity { digest: [3u8; 32] },
      spans: Vec::new(),
      changes,
    };
    crate::state_log::value_of(&record)
  }

  /// A lineage join as the names log records it.
  fn joined(
    repository: slates_db::catalog::RepositoryId,
    green: ObjectId,
    origin: slates_db::catalog::MemberOrigin,
  ) -> slates_db::catalog::LoggedChange {
    slates_db::catalog::LoggedChange::Joined {
      member: slates_db::catalog::MemberRecord {
        repository,
        green: DbVolumeId { bytes: green.0 },
        origin,
      },
    }
  }

  /// Version 0's record of a green standing alone whose head identity is `identity`.
  fn version_zero(identity: [u8; 32]) -> MergeRecordValue {
    MergeRecordValue {
      version: 0,
      increment: [0u8; 32],
      base: 0,
      inputs: None,
      identity,
      completion: None,
      signature: None,
      folded_below: 0,
      checkpoint_floor: 0,
      lineage: None,
      ..value()
    }
  }

  /// Version 0's record of a member of `repository`'s lineage whose head identity is `identity` (A-932).
  fn member_version_zero(
    repository: slates_db::catalog::RepositoryId,
    identity: [u8; 32],
  ) -> MergeRecordValue {
    MergeRecordValue {
      lineage: Some(repository),
      ..version_zero(identity)
    }
  }

  /// What a holder counted under `name`.
  fn counted(state: &ShardState, name: &str) -> u64 {
    state.refusals.get(name).copied().unwrap_or(0)
  }

  /// A-908, §4.16 "Apply on holders": a holder makes a branch's replica as the owner makes the branch. Do: note a names-log
  /// part joining a root and a branch made at the root's version 0, then recompute each one's version 0. Expect the root
  /// to found its repository's lineage here and the branch to be branched from it (its member, lent, nothing copied),
  /// each counted, both members of one lineage.
  #[test]
  fn a908_a_holder_founds_a_roots_lineage_and_branches_a_branch_from_it() {
    let (outcomes, counts, lineages) = crate::daemon::audit_on_shard(|state| {
      let repository = slates_db::catalog::RepositoryId {
        bytes: family_id(1, 1).0,
      };
      let (root, branch) = (family_id(1, 2), family_id(2, 3));
      let empty = Green::new().head_identity();
      let part = names_part(
        repository,
        vec![
          joined(repository, root, slates_db::catalog::MemberOrigin::Root),
          joined(
            repository,
            branch,
            slates_db::catalog::MemberOrigin::Branch {
              from: DbVolumeId { bytes: root.0 },
              version: 0,
            },
          ),
        ],
      );
      note_names_part(state, &part);
      state.merge.memberships_built = true;
      let zero = member_version_zero(repository, empty);
      let outcomes = [
        recompute(state, root, &zero, None),
        recompute(state, branch, &zero, None),
      ];
      let counts = [
        counted(state, MEMBER_FOUNDED),
        counted(state, MEMBER_BRANCHED),
      ];
      let lineages =
        [root, branch].map(|green| state.merge.replicas.lineage_of(&replica_key(green)));
      (outcomes, counts, (lineages, repository))
    });
    assert_eq!(outcomes, [Ok(()), Ok(())]);
    assert_eq!(counts, [1, 1], "founded, branched");
    let (lineages, repository) = lineages;
    assert_eq!(
      lineages,
      [Some(repository), Some(repository)],
      "one lineage"
    );
  }

  /// A-908's ordering rule (main 01a20182's ruling of 2026-11-24 15:00): a family green's version 0 before its join waits,
  /// and nothing is kept for it meanwhile. Do: with a root founded, recompute a branch's version 0 before any names-log
  /// part names it, then note its join and recompute it again. Expect the first refused out of order, counted
  /// `merge.replica.member_unknown`, no replica of it kept; the second branched.
  #[test]
  fn a908_a_version_zero_before_its_join_waits_and_is_judged_once_the_join_is_held() {
    let (first, kept, unknown, second) = crate::daemon::audit_on_shard(|state| {
      let repository = slates_db::catalog::RepositoryId {
        bytes: family_id(1, 1).0,
      };
      let (root, branch) = (family_id(1, 2), family_id(2, 3));
      let empty = Green::new().head_identity();
      note_names_part(
        state,
        &names_part(
          repository,
          vec![joined(
            repository,
            root,
            slates_db::catalog::MemberOrigin::Root,
          )],
        ),
      );
      state.merge.memberships_built = true;
      let zero = member_version_zero(repository, empty);
      let _ = recompute(state, root, &zero, None);
      let first = recompute(state, branch, &zero, None);
      let kept = state.merge.replicas.contains_key(&replica_key(branch));
      let unknown = counted(state, MEMBER_UNKNOWN);
      note_names_part(
        state,
        &names_part(
          repository,
          vec![joined(
            repository,
            branch,
            slates_db::catalog::MemberOrigin::Branch {
              from: DbVolumeId { bytes: root.0 },
              version: 0,
            },
          )],
        ),
      );
      let second = recompute(state, branch, &zero, None);
      (first, kept, unknown, second)
    });
    assert_eq!(first, Err(OUT_OF_ORDER), "waits for its join");
    assert!(!kept, "nothing kept for it meanwhile");
    assert_eq!(unknown, 1);
    assert_eq!(second, Ok(()), "branched once the join is held");
  }

  /// A green minted as `CreateGreen` mints one standing alone (`verbs::found_green`): a family of its own (A-636 part
  /// 2b-2), so its id carries the family bit like every repository member's.
  fn green_standing_alone(state: &mut ShardState) -> ObjectId {
    let id = crate::verbs::fresh_family_id_at(state, None, 0).expect("a family id");
    let green = ObjectId(id.bytes);
    assert!(
      green.is_family(),
      "a green standing alone is a family of its own"
    );
    green
  }

  /// A-908, A-932: a green of no repository is judged at once, as before. Do: recompute version 0 of a green minted as
  /// one standing alone is, naming a head identity no empty green has. Expect a mismatch at once, no wait counted.
  /// Until A-932 this test minted its green with an id of no family (`ObjectId::new`), which no green has been minted
  /// with since A-636 part 2b-2, and passed while every real green standing alone waited for a join that never comes
  /// (the fleet suite's red, `docs/bugs/2026-11-27-a-green-standing-alone-waited-on-its-holders-for-a-join-that-never-comes.md`):
  /// CLAUDE.md's gotcha, an oracle run at a degenerate parameter certifies nothing about it.
  #[test]
  fn a908_a_version_zero_of_a_green_of_no_repository_is_judged_at_once() {
    let (outcome, unknown) = crate::daemon::audit_on_shard(|state| {
      let green = green_standing_alone(state);
      state.merge.memberships_built = true;
      let outcome = recompute(state, green, &version_zero([7u8; 32]), None);
      (outcome, counted(state, MEMBER_UNKNOWN))
    });
    assert_eq!(outcome, Err(RECOMPUTE_MISMATCH));
    assert_eq!(unknown, 0);
  }

  /// A-932 (main's ruling (a) of 2026-11-27): a holder makes a green standing alone at once and waits for a member's
  /// join. Do: recompute version 0 of a green minted standing alone, its record naming no lineage; then version 0 of a
  /// green of a repository's family whose record names that repository, before any names-log part joins it. Expect the
  /// first's replica made at once with no `merge.replica.member_unknown` counted; the second refused out of order,
  /// counted once, nothing kept. Red before: both waited, since both ids carry the family bit.
  #[test]
  fn a932_a_green_standing_alone_is_made_at_once_and_a_member_waits_for_its_join() {
    let (alone, made, unknown_after_alone, member, kept, unknown) =
      crate::daemon::audit_on_shard(|state| {
        let empty = Green::new().head_identity();
        let green = green_standing_alone(state);
        state.merge.memberships_built = true;
        let alone = recompute(state, green, &version_zero(empty), None);
        let made = state.merge.replicas.contains_key(&replica_key(green));
        let unknown_after_alone = counted(state, MEMBER_UNKNOWN);
        let branch = family_id(2, 3);
        let repository = slates_db::catalog::RepositoryId {
          bytes: family_id(1, 1).0,
        };
        let member = recompute(state, branch, &member_version_zero(repository, empty), None);
        let kept = state.merge.replicas.contains_key(&replica_key(branch));
        (
          alone,
          made,
          unknown_after_alone,
          member,
          kept,
          counted(state, MEMBER_UNKNOWN),
        )
      });
    assert_eq!(alone, Ok(()), "made at once");
    assert!(made, "its replica kept");
    assert_eq!(unknown_after_alone, 0, "no wait counted for it");
    assert_eq!(member, Err(OUT_OF_ORDER), "the member waits for its join");
    assert!(!kept, "nothing kept for the member meanwhile");
    assert_eq!(unknown, 1);
  }

  /// A-908: a branch whose version 0 the holder's own branch does not reproduce is refused as a mismatch once its join
  /// is held, and a branch whose source's replica is behind the version it was made at waits. Do: with a root founded at
  /// version 0, recompute version 0 of one branch made at the root's version 0 naming another identity, and of one made
  /// at the root's version 5. Expect the first a mismatch, the second refused out of order, counted
  /// `merge.replica.branch_source_behind`.
  #[test]
  fn a908_a_branch_that_disagrees_is_a_mismatch_and_one_past_its_source_waits() {
    let (disagrees, ahead, behind) = crate::daemon::audit_on_shard(|state| {
      let repository = slates_db::catalog::RepositoryId {
        bytes: family_id(1, 1).0,
      };
      let (root, wrong, early) = (family_id(1, 2), family_id(2, 3), family_id(3, 4));
      let from = DbVolumeId { bytes: root.0 };
      note_names_part(
        state,
        &names_part(
          repository,
          vec![
            joined(repository, root, slates_db::catalog::MemberOrigin::Root),
            joined(
              repository,
              wrong,
              slates_db::catalog::MemberOrigin::Branch { from, version: 0 },
            ),
            joined(
              repository,
              early,
              slates_db::catalog::MemberOrigin::Branch { from, version: 5 },
            ),
          ],
        ),
      );
      state.merge.memberships_built = true;
      let empty = Green::new().head_identity();
      let _ = recompute(state, root, &member_version_zero(repository, empty), None);
      let disagrees = recompute(
        state,
        wrong,
        &member_version_zero(repository, [7u8; 32]),
        None,
      );
      let ahead = recompute(state, early, &member_version_zero(repository, empty), None);
      (disagrees, ahead, counted(state, BRANCH_SOURCE_BEHIND))
    });
    assert_eq!(disagrees, Err(RECOMPUTE_MISMATCH));
    assert_eq!(ahead, Err(OUT_OF_ORDER));
    assert_eq!(behind, 1);
  }

  /// A-908: after a start a holder reads its memberships from the names-log parts it holds. Do: hold a names-log part
  /// joining a green in the shard's holder records, as a restart restores them, with nothing noted, and ask the green's
  /// membership. Expect the join the part records.
  #[test]
  fn a908_a_holders_memberships_are_read_from_its_held_names_log_after_a_start() {
    let found = crate::daemon::audit_on_shard(|state| {
      let repository = slates_db::catalog::RepositoryId {
        bytes: family_id(1, 1).0,
      };
      let green = family_id(1, 2);
      let register = slates_db::catalog::LogName::State {
        repository,
        log: slates_db::catalog::StateLog::Names,
      }
      .register();
      let owner = slates_db::HostId(5);
      let mut acceptor = slates_db::register::Acceptor::new(
        state.fleet.host(),
        slates_db::register::Authority {
          generation: state.fleet.configuration().version,
          owner,
        },
      );
      let accepted = acceptor.accept(&Record {
        owner,
        object: register,
        sequence: 1,
        epoch: HostEpoch(1),
        generation: state.fleet.configuration().version,
        value: names_part(
          repository,
          vec![joined(
            repository,
            green,
            slates_db::catalog::MemberOrigin::Root,
          )],
        ),
      });
      state.holder_records.insert(register, acceptor);
      state.merge.memberships_built = false;
      (
        accepted.is_ok(),
        membership(state, DbVolumeId { bytes: green.0 }).map(|member| member.origin),
      )
    });
    assert_eq!(found, (true, Some(slates_db::catalog::MemberOrigin::Root)));
  }
}
