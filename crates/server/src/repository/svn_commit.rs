//! Subversion's commit, landed by the repository's owner (A-655 part 2b; §4.17.4 items 1, 3.3 to 3.5 and piece 7;
//! §4.17.1 "A push is a work" and "Durability and residency"; A-635, A-662, A-645).
//!
//! **The step** ([`land_revision`], [`land_work`]): one for a client's accepted work and for an imported revision (A-652
//! part 3), on the repository's owner shard:
//! 1. the repository's records (A-662's map, `crate::vcs_store`), lent the room the shard could admit;
//! 2. a client's work judged again where its verdict's facts moved (`Repository::judge_again`: FSFS's merge again at
//!    the youngest revision, then its locks verified as the table stands, `tree.c` `svn_fs_fs__commit_txn` and
//!    `transaction.c` `commit_body`), so a work whose head moved is refused only where the merge finds a conflict, as
//!    FSFS refuses one; an imported revision as it was made;
//! 3. the check (`Repository::check`, which changes nothing), and the records' growth charged to the shard's budget;
//! 4. the green's next version ([`Building`]): the increment moving the repository's one green from its head, which is
//!    the records' youngest revision (version N is revision N, item 1), to the revision;
//! 5. the revision's record (`slates_svn::commit::record`) landed whole on the node's changeset store, durable, as the
//!    repository's next changeset ([`landing`]; C2 of Ada's close list: the store is the truth);
//! 6. one entry of the repository's logs through A-635's `RepositoryLogs::append`, holding the green's version and the
//!    reference naming that changeset, never its bytes (item 3.5), where the records stand as the check found them;
//! 7. the apply (`Repository::apply`), which the check made certain; the charge trued up.
//!
//! Steps 1 to 4 run in one turn and 6 and 7 in another, the landing between them; the repository's landing turn is
//! held from the first to the last, so no other landing moves the records meanwhile.
//!
//! **A record that moves no version** ([`land_record`], A-652 part 3): the repository's UUID, or a revision's properties
//! set whole, as an import names a repository that holds no revision but 0 by its stream's UUID and sets revision 0's
//! properties to its stream's (a lock verb's entries too, through [`land_record_with`]). Checked against the records
//! first (a revision they hold, the room), landed on the store, checked again, its growth charged, one entry holding its
//! reference alone and moving no green, then applied.
//!
//! A refusal before the append leaves the records, the green and the logs as they were, and gives back what was
//! charged; a changeset it landed on the store is named by no entry and is taken again by the next landing. Once the
//! entry is recorded the revision is the repository's: should the green answer another version or the records refuse
//! the apply (neither met in a correct use, each counted), the records are made again from the store's changesets the
//! register names (`vcs_store::rebuild`).
//!
//! **The green's version** (item 1). Files hold Subversion's repository-normal bytes; a node's property list is named in
//! the reserved attribute [`PROPS`] by its content identity, the list itself held by the records; a copy is the engine's
//! `Copy` of the source's tree at the head, by reference (A-586), over what the destination holds with `REPLACE`
//! (A-626), and a copy from an older revision is then set back, path by path, where its source changed since
//! ([`restore`], P7's finding (1)): the green keeps no version for a copy, so it folds its history to its live readers'
//! floor after every landing ([`fold_to_readers`]); every operation is node-exclusive (A-542), so the engine judges each as touching its whole node, as FSFS
//! does. The rows are read in path order, parents first. A deletion removes its node and everything beneath it, named one
//! by one, since a node-exclusive removal of a directory needs the same increment to empty it (`Green::beneath` lists
//! what stands there; the engine drops a removed node's attributes itself). An addition without history creates its
//! node; a text the row sets replaces the node's whole (a `Delete` of the old length and an `Insert`); a list the row
//! sets or empties sets or removes the attribute. A node one row removes and a later row makes again as its own kind
//! is changed in place, since the engine refuses a creation over a node the same increment removes.
//!
//! **Not declared yet** (refused typed, [`Uncommitted::Unsupported`], counted [`UNSUPPORTED`], nothing changed; GAPS
//! §4.17.4): a directory deleted or replaced beneath a copy the same revision made from a revision older than the head,
//! whose tree `Green::beneath` does not list at that version; and an addition, replacement, or directory deletion by a
//! row of the same revision over a path that an older-revision copy's [`restore`] sets back. Atomic kind replacements
//! (file <-> directory) via `Action::Replace` or `Action::Add` over a removed ancestor, older-revision copies whose
//! source changed kind or was deleted since the copied revision, and cross-kind restores are declared and landed.
//!
//! **A client's work** ([`land_work`], A-698): what both ra_svn transports call with the work their connection
//! accepted at `close-edit`, `svn://` and `svnserve -t` through the SSH tunnel sharing A-656's connection. The revision
//! is made of the work at the owner's instant (`Revision::of_work`, its `svn:date`), judged again with the commit's
//! locks at that instant, and landed; the connection answers `commit-info` with the revision, or `close-edit`'s
//! failure with the refusal ([`Uncommitted::answered`]): the step's own in FSFS's words, the others in slates' words
//! under Subversion's nearest error.
//!
//! **Owed**: the svn:// connection task's call of the step (A-656 part 2); the lock verbs' entries recorded as the
//! commits' are; the records' texts read from the green's content rather than held beside it and in the record.

use std::collections::{BTreeMap, BTreeSet};

use slates_db::catalog::{Principal, RepositoryId, VcsTool, VolumeId as DbVolumeId};
use slates_merge::engine::{Green, Increment};
use slates_merge::ops_doc::{NODE_EXCLUSIVE, Op, OpKind, OpsDoc, REPLACE};
use slates_svn::commit::drive::Work;
use slates_svn::commit::record::Record;
use slates_svn::commit::revision::{Revision, StepRefusal};
use slates_svn::index::{
  Action, ChangedPath, ContentIdentity, CopySource, NodeKind, PropertyList, Text,
};
use slates_svn::lock::{AprTime, CommitLocks};
use slates_svn::migration::{Before, Checked, Repository, before};

use super::push::{
  AppendRefused, Appended, BranchAppended, BranchChange, EntryParts, RepositoryLogs,
};
use crate::state::ShardState;

pub(crate) mod landing;
pub(crate) mod restore;
pub(crate) mod staging;

#[cfg(test)]
pub(crate) mod tests;

/// Format: the reserved attribute a Subversion repository's green names a node's property list in, by the list's
/// content identity (§4.17.4 item 1).
pub(crate) const PROPS: &str = "slates.svn.props";

/// Format: the BLAKE3 key-derivation context a revision's work identity is hashed under, over its record, so it is
/// never a work volume's or a push's.
const IDENTITY_CONTEXT: &str = "slates 2026-11-19 a Subversion revision as a work";

/// Format: the source of an operation that adds no bytes (`slates_merge::ops_doc::Op::src`'s unused value).
const NO_SOURCE: u64 = u64::MAX;

/// Format: the revision property a commit's date is (`SVN_PROP_REVISION_DATE`, `svn_props.h`).
const REVISION_DATE: &[u8] = b"svn:date";

/// Format: the revision property a commit's author is (`SVN_PROP_REVISION_AUTHOR`, `svn_props.h`).
const REVISION_AUTHOR: &[u8] = b"svn:author";

/// Counter: the history bytes a Subversion green folded after a landing, to its reachable floor (P7's finding (1),
/// [`fold_to_readers`]): the versions it no longer keeps. Format: a counter name in the status report.
pub(crate) const FOLDED_BYTES: &str = "repository.svn_commit.folded_bytes";

/// Counter: a step of a green's fold to its reachable floor after an import's landing ([`fold_to_readers_some`], A-920
/// 11a): many a wide landing shows its fold was taken a unit at a time, never whole in its tail's one step. Format: a
/// counter name in the status report.
pub(crate) const FOLD_STEPS: &str = "repository.svn_commit.fold_steps";

/// Counter: a Subversion repository whose green was not at its records' youngest revision, or answered a version other
/// than the revision's: zero in every correct use, since only the step moves the green. Format: a counter name.
pub(crate) const DIVERGED: &str = "repository.svn.diverged";

/// Counter: a revision the records refused at its apply after its entry was recorded: zero in every correct use, since
/// the check in the same turn decided it; the records are made again from the log. Format: a counter name.
pub(crate) const APPLY_REFUSED: &str = "repository.svn.apply_refused";

/// Counter: a revision whose chain entry the green chains had no room for, its green checkpointed at its floor first so
/// the entry is appended once (A-742): the non-vacuity count of that path. Format: a counter name.
pub(crate) const CHAIN_ROOM_CHECKPOINTED: &str = "repository.svn.chain_room_checkpointed";

/// Counter: a revision refused because its green version cannot be declared yet (module docs). Format: a counter name.
pub(crate) const UNSUPPORTED: &str = "repository.svn.unsupported";

/// A revision the step committed: what `commit-info` carries (`serve.c` 1555-1577).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Committed {
  /// The new revision.
  pub(crate) revision: u64,
  /// Its `svn:date`; none for an imported revision that has none.
  pub(crate) date: Option<String>,
  /// Its `svn:author`; none for an anonymous commit.
  pub(crate) author: Option<String>,
}

/// Why the step did not commit a revision. Each leaves the records, the green and the logs as they were.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Uncommitted {
  /// No Subversion repository of this id is held on this shard, its records were not made, or its green is not here or
  /// is fenced.
  NotHeld,
  /// The commit step refused the revision (A-655's `StepRefusal`), a work judged again among its reasons.
  Step(StepRefusal),
  /// The repository's green is not at its records' youngest revision (module docs; [`DIVERGED`]).
  Diverged,
  /// A row whose green version this build cannot declare yet (module docs, "Not declared yet").
  Unsupported {
    /// The row's path.
    path: String,
  },
  /// The shard's budget could not hold the records' growth: the bytes it could admit.
  Budget {
    /// The bytes available.
    available: u64,
  },
  /// The append refused (A-635's refusal): nothing applied.
  Append(AppendRefused),
  /// The node's changeset store refused the record's changeset, or the daemon holds none (C2, A-767 C6): nothing of it
  /// is in the register.
  Unstored,
  /// Live policy authorization denied the commit or record landing (R10, A-947): nothing applied.
  Forbidden,
  /// An imported revision whose history and change index alone would reserve more of its green's retention than the
  /// green may hold (its cap less what it holds once folded; `ImportBatch::room`): nothing of it staged.
  PastRetention {
    /// What it would reserve.
    reserved: u64,
    /// The room.
    room: u64,
  },
}

/// Format: `SVN_ERR_FS_GENERAL`, the filesystem category's start (160,000): the error a refusal of the step's own that
/// FSFS has no closer error for is answered with (`svn_error_codes.h`).
const SVN_ERR_FS_GENERAL: u32 = 160_000;
use slates_svn::handshake::SVN_ERR_FS_CORRUPT;
/// Format: `SVN_ERR_UNSUPPORTED_FEATURE`, the miscellaneous category's start (200,000) plus 7 (`svn_error_codes.h`).
const SVN_ERR_UNSUPPORTED_FEATURE: u32 = 200_007;

impl Uncommitted {
  /// The refusal's Subversion error number and words, as a command's failure carries them (a lock verb's whose
  /// entries the step refused, A-693 part 2).
  pub(crate) fn failure(&self) -> (u32, String) {
    match self.answered() {
      slates_svn::serve::Uncommitted::Step(refusal) => {
        (refusal.subversion_code(), refusal.message())
      }
      slates_svn::serve::Uncommitted::Refused { code, message } => (code, message),
      slates_svn::serve::Uncommitted::NotServed => (
        SVN_ERR_UNSUPPORTED_FEATURE,
        "This server does not make commits yet".to_owned(),
      ),
    }
  }

  /// The refusal as an ra_svn connection answers `close-edit` with it (module docs, "A client's work"): the step's in
  /// its own words; the others, which no FSFS commit meets, in slates' words under Subversion's nearest error.
  pub(crate) fn answered(&self) -> slates_svn::serve::Uncommitted {
    use slates_svn::serve::Uncommitted as Answered;
    // Named in the daemon's log, since a client sees one word of it (main's finding of 2026-11-24: the Linux matrix's
    // bare "Corrupt" left no line).
    slates_machine::log_line!("slates-server: a Subversion commit answered refused: {self:?}");
    let (code, message) = match self {
      Uncommitted::Step(refusal) => return Answered::Step(refusal.clone()),
      Uncommitted::NotHeld => (
        SVN_ERR_FS_GENERAL,
        "The repository is not held on this shard".to_owned(),
      ),
      Uncommitted::Diverged => (
        SVN_ERR_FS_CORRUPT,
        "The repository's green is not at its youngest revision".to_owned(),
      ),
      Uncommitted::Unsupported { path } => (
        SVN_ERR_UNSUPPORTED_FEATURE,
        format!("This server cannot commit '{path}' yet"),
      ),
      Uncommitted::Budget { available } => (
        SVN_ERR_FS_GENERAL,
        format!("No room for the commit: {available} bytes available"),
      ),
      Uncommitted::Append(refused) => (
        SVN_ERR_FS_GENERAL,
        format!("The repository's log refused the commit: {refused:?}"),
      ),
      Uncommitted::Unstored => (
        SVN_ERR_FS_GENERAL,
        "The repository's store did not take the commit".to_owned(),
      ),
      Uncommitted::Forbidden => (
        crate::vcs_svn::NOT_AUTHORIZED,
        "Authorization failed".to_owned(),
      ),
      Uncommitted::PastRetention { reserved, room } => (
        SVN_ERR_FS_GENERAL,
        format!("The revision's history would hold {reserved} bytes of its green's {room}"),
      ),
    };
    Answered::Refused { code, message }
  }
}

/// How a Subversion work landing resolves the owner principal for A-635's append gate.
#[derive(Clone, Copy)]
enum WorkAuthz<'a> {
  /// Caller already supplies the repository owner principal directly (imports and direct tests).
  Owner(&'a Principal),
  /// Re-verify live shard policy and live `HEAD` for `actor` synchronously inside the landing turn
  /// immediately before the owner-signed register append (A-947 Round 11).
  Live(&'a Principal),
}

/// Resolves the owner principal for A-635's append gate synchronously inside the landing turn.
fn resolve_work_owner(
  state: &mut ShardState,
  repository: RepositoryId,
  authz: WorkAuthz<'_>,
  changes: &[ChangedPath],
  lock_entries: &[slates_svn::lock::LockEntry],
) -> Result<Principal, Uncommitted> {
  match authz {
    WorkAuthz::Owner(owner) => Ok(owner.clone()),
    WorkAuthz::Live(actor) => {
      match crate::vcs_store::svn_view::authorize_commit_in(
        state,
        repository,
        actor,
        changes,
        lock_entries,
      ) {
        crate::vcs_store::svn_view::LandAuthz::Allowed(owner) => Ok(owner),
        crate::vcs_store::svn_view::LandAuthz::Denied => Err(Uncommitted::Forbidden),
        crate::vcs_store::svn_view::LandAuthz::StoreMissing => Err(Uncommitted::NotHeld),
      }
    }
  }
}

/// Synchronously re-verifies live authorization (changed paths AND re-judged lock entries) under
/// the held landing turn (zero `.await` points before register append) and commits `prepared`.
fn commit_work_authorized(
  state: &mut ShardState,
  authz: WorkAuthz<'_>,
  repository: RepositoryId,
  reference: Vec<u8>,
  prepared: Prepared,
) -> Result<Committed, Uncommitted> {
  let owner = resolve_work_owner(
    state,
    repository,
    authz,
    prepared.checked.changes(),
    prepared.checked.lock_entries(),
  )?;
  commit_prepared(state, (&owner, repository), reference, prepared)
}

/// Lands a client's accepted `work` on `repository`'s logs by `principal` (§4.17.1 "A push's intake"; main's ruling (B)
/// of 2026-11-20): its texts put from the commit's sink `texts` into the repository's content store a copy slice a step,
/// the shard served between steps; the content made durable before any entry names it (the content plane's barrier);
/// then the revision, which names the texts, made at the owner's instant, judged again with the commit's locks then,
/// and landed through the step ([`landed_with`]: the store, then the register). Committed or refused, the content store
/// lets go every text the landing put: a committed text is its changeset's on the node's store, read through it (C2
/// stage B part 2 (b)). None where the shard's state is gone (its shutdown).
///
/// The commit is counted as its repository's intake (A-724 piece 3c, §4.17.5): live among the shard's intakes while it
/// lands (`crate::vcs_share::Live`, so other repositories' rooms are divided meanwhile), begun on the repository's usage
/// row with its principal, and answered there with its texts' bytes, learned as the repository's next intake
/// (`slates_vcs::Rates`), once it comes to an answer.
pub(crate) async fn land_work(
  (principal, repository): (&Principal, RepositoryId),
  work: Work,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Option<Result<Committed, Uncommitted>> {
  land_work_with(
    principal,
    WorkAuthz::Owner(principal),
    repository,
    work,
    texts,
  )
  .await
}

/// Lands a client's accepted `work` for `actor` on `repository`, attributing intake usage to
/// `actor` and re-verifying live shard policy and live `HEAD` synchronously under the held landing
/// turn right before A-635's owner-checked register append (zero `.await` points between
/// authorization and append; A-947 Round 11).
pub(crate) async fn land_work_authorized(
  (actor, repository): (&Principal, RepositoryId),
  work: Work,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Option<Result<Committed, Uncommitted>> {
  match crate::vcs_store::svn_view::authorize_work_landing(repository, actor, &work) {
    crate::vcs_store::svn_view::LandAuthz::Allowed(_) => {}
    crate::vcs_store::svn_view::LandAuthz::Denied => return Some(Err(Uncommitted::Forbidden)),
    crate::vcs_store::svn_view::LandAuthz::StoreMissing => return None,
  }
  land_work_with(actor, WorkAuthz::Live(actor), repository, work, texts).await
}

/// Shared intake-counted landing path for [`land_work`] and [`land_work_authorized`]: attributes
/// `vcs_usage` to `actor` while `authz` supplies the owner principal for A-635's append gate.
async fn land_work_with(
  actor: &Principal,
  authz: WorkAuthz<'_>,
  repository: RepositoryId,
  work: Work,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Option<Result<Committed, Uncommitted>> {
  let bytes = texts_bytes(&work);
  let _live = crate::vcs_share::Live::begin(repository);
  let _ = crate::state::with_state(|state| {
    let now = slates_rt::futures::now_ns();
    state
      .vcs_usage
      .begun(&repository, actor, slates_vcs::Work::Intake, now);
  });
  let landed = landed_work(authz, repository, work, texts).await;
  if landed.is_some() {
    let _ = crate::state::with_state(|state| {
      let now = slates_rt::futures::now_ns();
      state
        .vcs_usage
        .answered(&repository, slates_vcs::Work::Intake, bytes, now);
    });
  }
  landed
}

/// The bytes of the texts `work` made, each counted once: what the commit brought.
fn texts_bytes(work: &Work) -> u64 {
  let sizes: BTreeMap<ContentIdentity, u64> = work
    .record
    .changes
    .iter()
    .filter_map(|change| change.text.map(|text| (text.identity, text.size)))
    .filter(|(identity, _)| work.texts.contains(identity))
    .collect();
  sizes
    .values()
    .fold(0u64, |total, size| total.saturating_add(*size))
}

/// [`land_work`]'s landing, uncounted.
async fn landed_work(
  authz: WorkAuthz<'_>,
  repository: RepositoryId,
  work: Work,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Option<Result<Committed, Uncommitted>> {
  let storing = match work_stored(repository, &work, texts).await? {
    Ok(storing) => storing,
    Err(refused) => return Some(Err(refused)),
  };
  // A stored text a row names that the content store let go is brought back whole for the green's increment.
  let brought = match bring_stored(repository, &work.record.changes).await? {
    Ok(brought) => brought,
    Err(refused) => {
      let _ = crate::state::with_state(|state| release_stored(state, storing));
      return Some(Err(refused));
    }
  };
  // The texts this commit put land in its changeset (C2 stage B): the store holds every text its history names, so no
  // entry names a text that is durable only in the shard's image, and every reader reads one RAM does not hold back
  // from there (C2 stage B part 2). The texts the records already held landed with the changeset that put them.
  let carried = texts_carried(&work.record.changes, &storing.put).await?;
  // The revision made of the work at the owner's instant, judged again with the commit's locks then, checked, landed on
  // the store and committed in the register (`landing`); every text the landing put given back once it ends.
  let (turn, plans, restoring) = match planned(repository, &work.record.changes).await? {
    Ok(planned) => planned,
    Err(refused) => {
      let _ = crate::state::with_state(|state| {
        release_stored(state, storing);
        crate::vcs_store::name_holds::give_back_brought(state, &brought);
      });
      return Some(Err(refused));
    }
  };
  // The texts it put, let go to the node's store once the landing made them durable there (A-760 (b) 4d, main's (B)).
  let put = storing.put.clone();
  let storing = core::cell::Cell::new(Some(storing));
  let give_back = |state: &mut ShardState| {
    if let Some(storing) = storing.take() {
      release_stored(state, storing);
    }
  };
  let landed = landed_with(
    turn,
    (repository, carried),
    |state| {
      resolve_work_owner(
        state,
        repository,
        authz,
        &work.record.changes,
        &work.lock_entries,
      )?;
      let now = AprTime::from_wall_ns(slates_vfs::clock::Clock::wall_ns(&mut state.clock));
      let locks = work.locks.clone();
      let revision = Revision::of_work(work, now).map_err(Uncommitted::Step)?;
      prepare_revision(state, repository, (revision, plans), Some((&locks, now)))
    },
    |state, reference, prepared| {
      let committed = commit_work_authorized(state, authz, repository, reference, prepared);
      // Committed or refused, the content store lets go what the commit put (C2 stage B part 2 (b)): a committed
      // revision's texts are its changeset's on the node's store, read through it from now on, and the head's files
      // are the green's.
      if let Some(storing) = storing.take() {
        release_stored(state, storing);
      }
      committed
    },
    give_back,
  )
  .await;
  let _ = crate::state::with_state(|state| {
    release_texts(state, None, &brought);
    release_texts(state, None, &restoring);
    // Durable on the node's store now: RAM holds nothing of the committed texts, nor of those brought back whole for the
    // increment, the green's holds keeping their entries.
    if matches!(landed, Some(Ok(_))) {
      crate::vcs_store::name_holds::let_go_landed_texts(state, &put);
    }
    crate::vcs_store::name_holds::let_go_landed_texts(state, &brought);
    crate::vcs_store::name_holds::let_go_landed_texts(state, &restoring);
  });
  landed
}

/// The texts `work` brings put through repository `repository`'s content store a copy slice a step, read from `texts`:
/// what was put, held until the landing ends ([`release_stored`]). None where the shard's state is gone; refused with
/// what was put given back.
async fn work_stored(
  repository: RepositoryId,
  work: &Work,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Option<Result<Storing, Uncommitted>> {
  let begun = crate::state::with_state(|state| begin_storing(state, repository, work))?;
  let mut storing = match begun {
    Ok(storing) => storing,
    Err(refused) => return Some(Err(refused)),
  };
  loop {
    let stepped = crate::state::with_state(|state| store_step(state, &mut storing, texts))?;
    match stepped {
      Ok(true) => return Some(Ok(storing)),
      Ok(false) => slates_rt::futures::yield_now().await,
      Err(refused) => {
        let _ = crate::state::with_state(|state| release_stored(state, storing));
        return Some(Err(refused));
      }
    }
  }
}

/// Repository `repository`'s landing turn, taken for a revision whose rows are `changes`, with the restores of its
/// copies from older revisions planned under it ([`restore::plan`]) and the texts they name brought whole through the
/// node's store ([`bring_texts`]), each holding one count the caller gives back once the commit's step ran. None where
/// the shard's state is gone; refused with the turn given back and nothing held.
async fn planned(
  repository: RepositoryId,
  changes: &[ChangedPath],
) -> Option<Result<(landing::Turn, restore::CopyPlans, Vec<ContentIdentity>), Uncommitted>> {
  let turn = landing::turn(repository).await?;
  let plans = match restore::plan(repository, changes).await? {
    Ok(plans) => plans,
    Err(refused) => {
      let _ = crate::state::with_state(|state| turn.give_back(state));
      return Some(Err(refused));
    }
  };
  match bring_texts(repository, restore::texts_of(&plans).into_iter()).await? {
    Ok(restoring) => Some(Ok((turn, plans, restoring))),
    Err(refused) => {
      let _ = crate::state::with_state(|state| turn.give_back(state));
      Some(Err(refused))
    }
  }
}

/// Brings back into the content store, whole, every text `changes` name that repository `repository`'s records keep
/// stored and the content store does not hold whole (lacks, or holds with windows let go) (C2 stage B part 2 (b)): the green's increment reads each whole in the commit's
/// step (`Building::text_bytes`), a row naming one a copy or a revert. Each brought holds one count, which the caller
/// gives back once the commit's step ran ([`release_texts`]). None where the shard's state is gone; refused `Unstored`
/// where the node's store could not give one whole, and what was brought given back.
async fn bring_stored(
  repository: RepositoryId,
  changes: &[ChangedPath],
) -> Option<Result<Vec<ContentIdentity>, Uncommitted>> {
  bring_texts(repository, changes.iter().filter_map(|change| change.text)).await
}

/// [`bring_stored`] for `texts` (a copy's restore names them, `restore::texts_of`).
async fn bring_texts(
  repository: RepositoryId,
  texts: impl Iterator<Item = Text>,
) -> Option<Result<Vec<ContentIdentity>, Uncommitted>> {
  let wanted: Vec<(ContentIdentity, u64)> = crate::state::with_state(|state| {
    let records = state.vcs_stores.subversion_records(repository);
    let content = state.vcs_stores.content();
    let mut wanted: Vec<(ContentIdentity, u64)> = Vec::new();
    for text in texts {
      // Not held whole is lacking: an object whose landed windows were let go keeps its entry, and the commit's step
      // reads every byte (codex-review's cold copy of 2026-11-22: a copy from r1 refused `Unstored`).
      let lacking = records.is_some_and(|records| records.stored_len(&text.identity).is_some())
        && !content
          .is_some_and(|content| content.holds_whole(&slates_vcs::ContentId(text.identity)))
        && !wanted
          .iter()
          .any(|(identity, _)| *identity == text.identity);
      if lacking {
        wanted.push((text.identity, text.size));
      }
    }
    wanted
  })?;
  let mut brought = Vec::with_capacity(wanted.len());
  for (identity, len) in wanted {
    if !crate::vcs_store::svn_texts::bring_whole(repository, identity, len).await {
      // Given back and let go again, as a whole commit's give-back lets them go: each is a landed text (w-hg's sweep,
      // site 2: a bring-back refused part way left what it brought resident).
      let _ = crate::state::with_state(|state| {
        crate::vcs_store::name_holds::give_back_brought(state, &brought);
      });
      return Some(Err(Uncommitted::Unstored));
    }
    brought.push(identity);
  }
  Some(Ok(brought))
}

/// Counter: a step of a landing's walk of the texts its changeset carries ([`texts_carried`], A-920 11c): many a wide
/// revision shows the walk was taken a text and a row a unit, never whole in one step. Format: a counter name in the
/// status report.
pub(crate) const CARRIED_STEPS: &str = "repository.svn_commit.carried_steps";

/// The texts of `work` that `put` names (those its landing put whole into the content store), each once, at the first
/// path a row sets it at, with its length: what its changeset carries (C2 stage B). Each text looked up, not searched
/// for among every one put and carried (goal 93: 327 ms of one step for a revision of 9,000 texts, debug). Taken a unit
/// at a time ([`Carrying`]), a slice of the shard's budget a step, each step counted ([`CARRIED_STEPS`]; A-920 11c:
/// whole, 12.3 ms of one step at 9,000 texts and rows, debug, the release leader of a wide add's staging). None where
/// the shard's state is gone.
async fn texts_carried(
  changes: &[ChangedPath],
  put: &[ContentIdentity],
) -> Option<Vec<landing::LandedText>> {
  let mut carrying = Carrying::new(put.len());
  loop {
    crate::state::with_state(|state| state.count(CARRIED_STEPS, 1))?;
    let deadline = slates_rt::futures::now_ns()
      .saturating_add(slates_rt::futures::step_budget_ns().unwrap_or(0));
    loop {
      if carrying.unit(changes, put) {
        return Some(carrying.carried);
      }
      if slates_rt::futures::now_ns() >= deadline {
        break;
      }
    }
    slates_rt::futures::yield_now().await;
  }
}

/// A walk of the texts a changeset carries being taken a unit at a time ([`texts_carried`]).
struct Carrying {
  /// The texts put, as noted so far.
  put: BTreeSet<ContentIdentity>,
  /// The next text put to note.
  put_at: usize,
  /// The texts a row has carried already.
  seen: BTreeSet<ContentIdentity>,
  /// The next row.
  row_at: usize,
  /// What is carried so far, in row order.
  carried: Vec<landing::LandedText>,
}

impl Carrying {
  /// A walk of a changeset carrying at most `texts` texts, begun.
  fn new(texts: usize) -> Carrying {
    Carrying {
      put: BTreeSet::new(),
      put_at: 0,
      seen: BTreeSet::new(),
      row_at: 0,
      carried: Vec::with_capacity(texts),
    }
  }

  /// One unit: a text of `put` noted, or once every one is, one row of `changes` read, its text carried where it was
  /// put and no row before carried it. Whether every row is read.
  fn unit(&mut self, changes: &[ChangedPath], put: &[ContentIdentity]) -> bool {
    if let Some(identity) = put.get(self.put_at) {
      self.put.insert(*identity);
      self.put_at = self.put_at.saturating_add(1);
      return false;
    }
    let Some(change) = changes.get(self.row_at) else {
      return true;
    };
    self.row_at = self.row_at.saturating_add(1);
    if let Some(text) = change.text
      && self.put.contains(&text.identity)
      && self.seen.insert(text.identity)
    {
      self.carried.push(landing::LandedText {
        path: change.path.as_bytes().to_vec(),
        identity: text.identity,
        len: text.size,
      });
    }
    false
  }
}

/// Lands one changeset of repository `repository` (module docs of [`landing`]) holding its landing turn `turn`, taken by
/// the caller: `prepare`d (checked, its record's bytes made) in one step; landed on the node's store, durable; then
/// `commit`ted in the register by an entry naming its sequence, in one step, where no other changeset was named
/// meanwhile. A refusal before the commit runs `undo` with what `prepare` made, where it made something. None where the
/// shard's state is gone (its shutdown).
pub(crate) async fn landed_with<P, T>(
  turn: landing::Turn,
  (repository, texts): (RepositoryId, Vec<landing::LandedText>),
  prepare: impl FnOnce(&mut ShardState) -> Result<(Vec<u8>, P), Uncommitted>,
  commit: impl FnOnce(&mut ShardState, Vec<u8>, P) -> Result<T, Uncommitted>,
  undo: impl FnOnce(&mut ShardState),
) -> Option<Result<T, Uncommitted>> {
  let prepared = crate::state::with_state(|state| {
    prepare(state).and_then(|(record, prepared)| {
      landing::landing_place(state, repository).map(|place| (record, prepared, place))
    })
  })?;
  let (record, prepared, (disk, sequence)) = match prepared {
    Ok(prepared) => prepared,
    Err(refused) => {
      crate::state::with_state(|state| {
        undo(state);
        turn.give_back(state);
      })?;
      return Some(Err(refused));
    }
  };
  let stored = landing::land_changeset(&disk, (repository, sequence), vec![record], &texts).await;
  crate::state::with_state(move |state| {
    let committed = match stored {
      // Another changeset named at this sequence meanwhile (none while the turn is held, in a correct use).
      Ok(()) if landing::next_sequence(state, repository) != sequence => {
        state.count(DIVERGED, 1);
        undo(state);
        Err(Uncommitted::Diverged)
      }
      Ok(()) => commit(state, landing::reference(sequence), prepared),
      Err(refused) => {
        undo(state);
        Err(refused)
      }
    };
    turn.give_back(state);
    committed
  })
}

/// A `revision` landed on repository `repository` by `principal`: judged again with a commit's locks at an instant
/// (`judged`), or as made (`None`, an import's, A-652 part 3, `crate::vcs_store::svn_import`); checked, landed on the
/// node's store, then committed as the green's next version ([`landed_with`]).
pub(crate) async fn land_revision(
  (principal, repository): (&Principal, RepositoryId),
  revision: Revision,
  judged: Option<(&CommitLocks, AprTime)>,
) -> Option<Result<Committed, Uncommitted>> {
  let mut revision = revision;
  // A stored text a row names that the content store let go is brought back whole for the green's increment.
  let brought = match bring_stored(repository, &revision.record.changes).await? {
    Ok(brought) => brought,
    Err(refused) => return Some(Err(refused)),
  };
  let (storing, carried) = match stage_texts(repository, &mut revision, Vec::new()).await? {
    Ok(staged) => staged,
    Err(refused) => {
      let _ = crate::state::with_state(|state| {
        crate::vcs_store::name_holds::give_back_brought(state, &brought);
      });
      return Some(Err(refused));
    }
  };
  // The texts it put, let go to the node's store once the landing made them durable there (A-760 (b) 4d, main's (B)).
  let put = storing.put.clone();
  let storing = core::cell::Cell::new(Some(storing));
  let give_back = |state: &mut ShardState| {
    if let Some(storing) = storing.take() {
      release_stored(state, storing);
    }
  };
  let (turn, plans, restoring) = match planned(repository, &revision.record.changes).await? {
    Ok(planned) => planned,
    Err(refused) => {
      let _ = crate::state::with_state(|state| {
        give_back(state);
        crate::vcs_store::name_holds::give_back_brought(state, &brought);
      });
      return Some(Err(refused));
    }
  };
  let landed = landed_with(
    turn,
    (repository, carried),
    |state| prepare_revision(state, repository, (revision, plans), judged),
    |state, reference, prepared| {
      let committed = commit_prepared(state, (principal, repository), reference, prepared);
      give_back(state);
      committed
    },
    give_back,
  )
  .await;
  let _ = crate::state::with_state(|state| {
    give_back(state);
    release_texts(state, None, &brought);
    release_texts(state, None, &restoring);
    // Durable on the node's store now: RAM holds nothing of the committed texts, nor of those brought back whole for the
    // increment, the green's holds keeping their entries.
    if matches!(landed, Some(Ok(_))) {
      crate::vcs_store::name_holds::let_go_landed_texts(state, &put);
    }
    crate::vcs_store::name_holds::let_go_landed_texts(state, &brought);
    crate::vcs_store::name_holds::let_go_landed_texts(state, &restoring);
  });
  landed
}

/// Counter: a yield between two of a landing's sections ([`section_yield`], A-920 7c), so the second begins a step of
/// its own, never the first's tail in one poll. Format: a counter name in the daemon's status report.
pub(crate) const LANDING_SECTION_YIELDS: &str = "repository.svn_commit.landing_section_yields";

/// A yield between two of a landing's sections, counted (A-920 7c: the storing's begin and the carried texts, 15.4 and
/// 14.3 ms in debug, ran in one poll of 31 ms at 9,000 files; and each paced loop's last slice ran on into the next
/// section). None where the shard's state is gone.
pub(crate) async fn section_yield() -> Option<()> {
  crate::state::with_state(|state| state.count(LANDING_SECTION_YIELDS, 1))?;
  slates_rt::futures::yield_now().await;
  Some(())
}

/// Stages the texts `revision` brings for its landing (C2 stage B part 2 (b)): each taken out of its contents and named
/// stored ([`take_texts`]), put through repository `repository`'s content store a copy slice a step, as a client's
/// commit's are, so its changeset carries them as Payload with Texts rows and the records keep none in RAM; and the
/// texts an import's sink put already, `imported`, each holding one count of the store (`vcs_store::svn_import::texts`),
/// taken as put (`hand_over`). What was put, held until the landing ends ([`release_stored`]), and what the changeset
/// carries. None where the shard's state is gone; refused with what was put given back, `imported` too.
async fn stage_texts(
  repository: RepositoryId,
  revision: &mut Revision,
  imported: Vec<ContentIdentity>,
) -> Option<Result<(Storing, Vec<landing::LandedText>), Uncommitted>> {
  let storing = match texts_stored(repository, revision, imported).await? {
    Ok(storing) => storing,
    Err(refused) => return Some(Err(refused)),
  };
  section_yield().await?;
  let carried = texts_carried(&revision.record.changes, &storing.put).await?;
  // What the staging does next begins a step of its own (A-920 11c: the walk's end and the brought texts' first part
  // shared one poll).
  section_yield().await?;
  Some(Ok((storing, carried)))
}

/// [`stage_texts`]'s texts put: the revision's taken out of its contents and their storing begun ([`staging_begun`]),
/// the import's handed over ([`handed_over`]), then the revision's put through the content store a copy slice a step
/// ([`taken_stored`]). None where the shard's state is gone; refused with what was put given back, `imported` too.
async fn texts_stored(
  repository: RepositoryId,
  revision: &mut Revision,
  imported: Vec<ContentIdentity>,
) -> Option<Result<Storing, Uncommitted>> {
  let (texts, mut storing) = match staging_begun(repository, revision, &imported).await? {
    Ok(begun) => begun,
    Err(refused) => return Some(Err(refused)),
  };
  handed_over(repository, revision, &mut storing, imported).await?;
  let storing = match taken_stored(storing, &texts).await? {
    Ok(storing) => storing,
    Err(refused) => return Some(Err(refused)),
  };
  // The bytes are the content store's now, until the landing ends.
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("storing.carried");
  drop(texts);
  Some(Ok(storing))
}

/// The texts `revision` brings taken out of its contents ([`take_texts`]) and their storing begun in repository
/// `repository`'s content store ([`storing_of`]), each a step of its own (goal 93). None where the shard's state is
/// gone; refused with `imported` unpinned and given back.
async fn staging_begun(
  repository: RepositoryId,
  revision: &mut Revision,
  imported: &[ContentIdentity],
) -> Option<Result<(BTreeMap<ContentIdentity, Vec<u8>>, Storing), Uncommitted>> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("storing");
  let texts = crate::state::with_state(|state| take_texts(state, repository, revision))?;
  // Taking the texts and beginning their put are steps of their own (goal 93).
  slates_rt::futures::yield_now().await;
  let begun = crate::state::with_state(|state| {
    match storing_of(state, repository, (&revision.record.changes, texts.keys())) {
      Ok(storing) => Ok(storing),
      Err(refused) => {
        crate::vcs_store::name_holds::unpin_texts(state, imported);
        release_texts(state, None, imported);
        Err(refused)
      }
    }
  })?;
  let storing = match begun {
    Ok(storing) => storing,
    Err(refused) => return Some(Err(refused)),
  };
  section_yield().await?;
  Some(Ok((texts, storing)))
}

/// The import's texts `imported` handed over to `storing` a text a unit, a slice of the shard's budget a step (A-920
/// 13a: 9,000 in one step, 10.5 ms, debug, with the storing's begin the release leader of every wide import). None
/// where the shard's state is gone.
async fn handed_over(
  repository: RepositoryId,
  revision: &Revision,
  storing: &mut Storing,
  imported: Vec<ContentIdentity>,
) -> Option<()> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("storing.hand_over");
  let mut handing = HandingOver::new(storing, imported);
  loop {
    let deadline = slates_rt::futures::now_ns()
      .saturating_add(slates_rt::futures::step_budget_ns().unwrap_or(0));
    let done = crate::state::with_state(|state| {
      state.count(HAND_OVER_STEPS, 1);
      handing.some(state, (repository, revision), storing, deadline)
    })?;
    if done {
      break;
    }
    slates_rt::futures::yield_now().await;
  }
  section_yield().await
}

/// The revision's taken `texts` put through the content store `storing` began a copy slice a step, each piece lent from
/// the text the landing holds, never copied out (P7's finding (2)). None where the shard's state is gone; refused with
/// what was put given back.
async fn taken_stored(
  mut storing: Storing,
  texts: &BTreeMap<ContentIdentity, Vec<u8>>,
) -> Option<Result<Storing, Uncommitted>> {
  let piece = |identity: &ContentIdentity, offset: u64, len: usize| {
    let bytes = texts.get(identity)?;
    let start = usize::try_from(offset).ok()?;
    bytes
      .get(start..start.saturating_add(len).min(bytes.len()))
      .map(std::borrow::Cow::Borrowed)
  };
  loop {
    let stepped = crate::state::with_state(|state| store_step_from(state, &mut storing, &piece))?;
    match stepped {
      Ok(true) => return Some(Ok(storing)),
      Ok(false) => slates_rt::futures::yield_now().await,
      Err(refused) => {
        let _ = crate::state::with_state(|state| release_stored(state, storing));
        return Some(Err(refused));
      }
    }
  }
}

/// Counter: a step of an import's texts handed over to its landing ([`HandingOver`], A-920 13a): many a wide revision
/// shows its texts were handed over a text a unit, never all in one step. Format: a counter name in the status report.
pub(crate) const HAND_OVER_STEPS: &str = "repository.svn_commit.hand_over_steps";

/// The holds an import's sink took on the texts `revision` names stored, `imported`, being taken as texts `storing`
/// put, one each, a text a unit; every other given back a text a unit after: one the records hold already, one sealed
/// twice, one the revision does not name (A-920 13a: whole, 10.5 ms of one step at 9,000 texts, debug).
struct HandingOver {
  /// The texts the sink put.
  imported: Vec<ContentIdentity>,
  /// The next of them.
  at: usize,
  /// What `storing` put, by identity: a lookup a text, not a search of every one put (goal 93: 166 ms of one step for
  /// a revision of 9,000 texts, debug).
  put: BTreeSet<ContentIdentity>,
  /// The texts to give back.
  spare: Vec<ContentIdentity>,
  /// The next of them.
  spare_at: usize,
}

impl HandingOver {
  /// The hand-over of `imported` to `storing`, begun.
  fn new(storing: &Storing, imported: Vec<ContentIdentity>) -> HandingOver {
    HandingOver {
      put: storing.put.iter().copied().collect(),
      imported,
      at: 0,
      spare: Vec::new(),
      spare_at: 0,
    }
  }

  /// Units until the shard's clock passes `deadline_ns`, a unit at least: a text taken or kept spare, then a spare
  /// text unpinned and given back. Whether every text is.
  fn some(
    &mut self,
    state: &mut ShardState,
    (repository, revision): (RepositoryId, &Revision),
    storing: &mut Storing,
    deadline_ns: u64,
  ) -> bool {
    loop {
      if let Some(identity) = self.imported.get(self.at).copied() {
        self.at = self.at.saturating_add(1);
        let held = state
          .vcs_stores
          .subversion_records(repository)
          .is_none_or(|records| records.holds(&identity));
        if revision.stored.contains_key(&identity) && !held && self.put.insert(identity) {
          storing.put.push(identity);
          storing.pinned.push(identity);
        } else {
          self.spare.push(identity);
        }
      } else if let Some(identity) = self.spare.get(self.spare_at).copied() {
        self.spare_at = self.spare_at.saturating_add(1);
        let one = core::slice::from_ref(&identity);
        crate::vcs_store::name_holds::unpin_texts(state, one);
        release_texts(state, None, one);
      } else {
        return true;
      }
      if slates_rt::futures::now_ns() >= deadline_ns {
        return false;
      }
    }
  }
}

/// The texts of `revision` repository `repository`'s records do not hold, taken out and named stored
/// (`Repository::take_texts`): the texts to land in its changeset.
fn take_texts(
  state: &ShardState,
  repository: RepositoryId,
  revision: &mut Revision,
) -> BTreeMap<ContentIdentity, Vec<u8>> {
  state
    .vcs_stores
    .subversion_records(repository)
    .map(|records| records.take_texts(revision))
    .unwrap_or_default()
}

/// A revision checked for its landing ([`prepare_revision`]): the check, the work identity of its record, the room
/// its step was lent, and the records it was checked against (their generation and youngest revision), which its
/// commit finds unchanged.
#[derive(Debug)]
pub(crate) struct Prepared {
  /// The check.
  checked: Checked,
  /// Its record's work identity, the green's version's.
  identity: [u8; 32],
  /// The bytes the revision brings.
  brought: u64,
  /// The records' generation and youngest revision at the check.
  stamp: Option<(u64, u64)>,
  /// The restores of its copies from older revisions, planned holding the landing turn ([`restore::plan`]).
  plans: restore::CopyPlans,
}

/// The records' generation and youngest revision: what a prepared revision's commit finds unchanged.
fn stamp(state: &ShardState, repository: RepositoryId) -> Option<(u64, u64)> {
  match state.vcs_stores.store(repository)? {
    crate::vcs_store::RepositoryStore::Subversion(store) => store
      .records
      .as_ref()
      .map(|records| (store.generation, records.youngest())),
    _ => None,
  }
}

/// `revision` checked on `repository`'s records, a client's work judged again (`judged`), an imported revision as made:
/// its record's bytes, which land on the store, and what its commit takes ([`Prepared`]). Changes nothing.
fn prepare_revision(
  state: &mut ShardState,
  repository: RepositoryId,
  (revision, plans): (Revision, restore::CopyPlans),
  judged: Option<(&CommitLocks, AprTime)>,
) -> Result<(Vec<u8>, Prepared), Uncommitted> {
  green_of(state, repository)?;
  let brought = brought(&revision);
  if !crate::vcs_store::lend_svn(state, repository, brought) {
    return Err(Uncommitted::NotHeld);
  }
  let checked = checked(state, repository, revision, judged);
  crate::vcs_store::settle_svn(state, repository);
  let (checked, record) = checked?;
  let prepared = Prepared {
    checked,
    identity: identity(&record),
    brought,
    stamp: stamp(state, repository),
    plans,
  };
  Ok((record, prepared))
}

/// Commits a prepared revision (module docs, "The step") once its changeset `reference` names is durable on the store:
/// the green's next version and the reference one entry of the register, then applied. Refused `Diverged` where the
/// records moved since its check.
fn commit_prepared(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  reference: Vec<u8>,
  prepared: Prepared,
) -> Result<Committed, Uncommitted> {
  let green = green_of(state, repository)?;
  if stamp(state, repository) != prepared.stamp {
    state.count(DIVERGED, 1);
    return Err(Uncommitted::Diverged);
  }
  if !crate::vcs_store::lend_svn(state, repository, prepared.brought) {
    return Err(Uncommitted::NotHeld);
  }
  let landed = land(
    state,
    (principal, repository),
    green,
    (prepared.checked, prepared.identity, reference),
    prepared.plans,
  );
  crate::vcs_store::settle_svn(state, repository);
  landed
}

/// The refusal of records that do not hold together, its site named in the daemon's log: the client's answer is the
/// one word.
#[track_caller]
fn corrupt() -> Uncommitted {
  slates_machine::log_line!(
    "slates-server: a Subversion commit refused Corrupt at {}",
    std::panic::Location::caller()
  );
  Uncommitted::Step(StepRefusal::Corrupt)
}

/// A commit's texts being put into the repository's content store from its sink, a slice a step, before its revision
/// lands (§4.17.1 "A push's intake"; main's ruling (B) of 2026-11-20): the texts still to put, the one being put, and
/// those put whole, each holding one count of the store until the landing ends, committed or refused
/// ([`release_stored`]): the changeset streams them to the node's store from there, and the records name them by
/// identity and length, read through that store (C2 stage B part 2 (b)). Until the sink writes into the store itself
/// (w-perf's wiring), this is where a text's bytes enter it.
#[derive(Debug, Default)]
pub(crate) struct Storing {
  /// The texts still to put, each with its length.
  queue: std::collections::VecDeque<(ContentIdentity, u64)>,
  /// The text being put: its identity, its length, its writer and the bytes put so far.
  current: Option<(ContentIdentity, u64, slates_vcs::Writing, u64)>,
  /// The texts put whole, each holding one count of the store.
  put: Vec<ContentIdentity>,
  /// Those of `put` an import's sink put and pinned unlanded (`svn_import::texts`), unpinned before their holds go.
  pub(crate) pinned: Vec<ContentIdentity>,
}

/// What `work` brings that the repository's records do not hold: its texts to put ([`store_step`]).
pub(crate) fn begin_storing(
  state: &ShardState,
  repository: RepositoryId,
  work: &Work,
) -> Result<Storing, Uncommitted> {
  storing_of(state, repository, (&work.record.changes, &work.texts))
}

/// The texts of `texts` that `changes` name and repository `repository`'s records do not hold, to put
/// ([`store_step`]).
fn storing_of<'t>(
  state: &ShardState,
  repository: RepositoryId,
  (changes, texts): (
    &[ChangedPath],
    impl IntoIterator<Item = &'t ContentIdentity>,
  ),
) -> Result<Storing, Uncommitted> {
  let records = state
    .vcs_stores
    .subversion_records(repository)
    .ok_or(Uncommitted::NotHeld)?;
  // An import's texts are its sink's, none taken here: nothing to put, so its rows are not walked (A-920 13a: their
  // lengths gathered for none, 5.4 ms of one step at 9,000 rows, debug).
  let mut texts = texts.into_iter().peekable();
  if texts.peek().is_none() {
    return Ok(Storing::default());
  }
  let lengths: BTreeMap<ContentIdentity, u64> = changes
    .iter()
    .filter_map(|change| change.text.map(|text| (text.identity, text.size)))
    .collect();
  let mut queue = std::collections::VecDeque::new();
  for identity in texts {
    if records.holds(identity) {
      continue;
    }
    let len = lengths.get(identity).copied().ok_or_else(corrupt)?;
    queue.push_back((*identity, len));
  }
  Ok(Storing {
    queue,
    ..Storing::default()
  })
}

/// One step of putting a commit's texts into the store: at most the shard's copy slice of the text being put, read from
/// `texts` (the commit's sink) and kept a window at a time, admitted against the shard's room and charged as kept.
/// Whether every text is put. A text whose bytes are not the identity its commit named is refused `Corrupt`.
///
/// # Errors
/// [`Uncommitted::Budget`] past the shard's room; [`Uncommitted::NotHeld`] with no content store; `Corrupt` for a text
/// the sink does not hold or whose bytes are not its identity.
pub(crate) fn store_step(
  state: &mut ShardState,
  storing: &mut Storing,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Result<bool, Uncommitted> {
  store_step_from(state, storing, &|identity, offset, len| {
    texts
      .sealed_piece(identity, offset, len)
      .map(std::borrow::Cow::Owned)
  })
}

/// A reader of a text's pieces: a text, an offset, at most a length; its bytes there, lent where the reader holds the
/// text (an import's landing: no copy, P7's finding (2)), or none.
type PieceOf<'a> = dyn Fn(&ContentIdentity, u64, usize) -> Option<std::borrow::Cow<'a, [u8]>> + 'a;

/// [`store_step`] reading each piece from `piece` (a text, an offset, at most a length).
fn store_step_from(
  state: &mut ShardState,
  storing: &mut Storing,
  piece: &PieceOf<'_>,
) -> Result<bool, Uncommitted> {
  let slice = usize::try_from(state.config.copy_slice_bytes())
    .unwrap_or(usize::MAX)
    .max(1);
  // The text's writer stays in `storing` until its object is finished, so a refusal at any step (a piece the reader
  // lacks, a window or the finish refused) leaves it where the landing's release abandons it (`release_stored`) with
  // the windows it kept. Taken out first, a refusal dropped it with them still held.
  if storing.current.is_none() {
    let Some((identity, len)) = storing.queue.pop_front() else {
      return Ok(true);
    };
    // Begun with its length, the text's window buffer is reserved once rather than doubled a copy slice at a time
    // (goal 93, svn finding (2)).
    let store = state.vcs_stores.content().ok_or(Uncommitted::NotHeld)?;
    storing.current = Some((identity, len, store.begin_object_of_length(len), 0));
  }
  let Some((identity, len, writing, sent)) = storing.current.as_mut() else {
    return Ok(true);
  };
  let (identity, len) = (*identity, *len);
  let piece = piece(&identity, *sent, slice).ok_or_else(corrupt)?;
  let piece_len = u64::try_from(piece.len()).unwrap_or(u64::MAX);
  let finished = crate::vcs_store::within_budget(state, piece_len, |stores| {
    let store = stores.content_mut().ok_or(Uncommitted::NotHeld)?;
    store
      .put_window(writing, &piece)
      .map_err(|refused| store_refused(&refused))?;
    *sent = sent.saturating_add(piece_len);
    if *sent < len && !piece.is_empty() {
      return Ok(false);
    }
    let made = store
      .finish_object(writing)
      .map_err(|refused| store_refused(&refused))?;
    if made != slates_vcs::ContentId(identity) {
      let _ = store.release(&made);
      return Err(corrupt());
    }
    Ok(true)
  })?;
  if finished {
    storing.current = None;
    storing.put.push(identity);
  }
  Ok(storing.queue.is_empty() && storing.current.is_none())
}

/// Reads every run `work` names (A-760) from the shard's content store into its own buffer, in this one step: its bound
/// is the copy the post-state made of the same texts before, a copy slice a turn coming with the batch's turns (main
/// 01a20182's ruling of 2026-11-22 ~11:35). Counted ([`NAMED_READ_BYTES`]). Refused `Unstored` where the store does
/// not hold a text it names: the landing brings back every stored text the content store let go before it builds
/// (`bring_stored`).
pub(crate) fn read_named(state: &mut ShardState, work: &mut Increment) -> Result<(), Uncommitted> {
  if work.unread().is_none() {
    return Ok(());
  }
  let total = work
    .named
    .runs
    .iter()
    .fold(0u64, |total, run| total.saturating_add(run.len));
  {
    let store = state.vcs_stores.content().ok_or(Uncommitted::NotHeld)?;
    let objects = crate::vcs_store::named_objects::PlaneObjects {
      store,
      kept_in: &state.store.content,
    };
    while !work
      .read_step(&objects, total.max(1))
      .map_err(|_| Uncommitted::Unstored)?
    {}
  }
  state.count(NAMED_READ_BYTES, total);
  Ok(())
}

/// [`read_named`] a copy slice of the shard's a step (goal 93: an import's revision of thousands of texts read them in one
/// step): whether every run is read. Counted once every one is ([`NAMED_READ_BYTES`]).
pub(crate) fn read_named_slice(
  state: &mut ShardState,
  work: &mut Increment,
) -> Result<bool, Uncommitted> {
  let slice = state.config.copy_slice_bytes().max(1);
  let done = {
    let store = state.vcs_stores.content().ok_or(Uncommitted::NotHeld)?;
    let objects = crate::vcs_store::named_objects::PlaneObjects {
      store,
      kept_in: &state.store.content,
    };
    work
      .read_step(&objects, slice)
      .map_err(|_| Uncommitted::Unstored)?
  };
  if done {
    let total = work
      .named
      .runs
      .iter()
      .fold(0u64, |total, run| total.saturating_add(run.len));
    state.count(NAMED_READ_BYTES, total);
  }
  Ok(done)
}

/// Counter: the bytes of the texts a Subversion increment names (A-760) read from the content store into its runs'
/// buffers before it is judged ([`read_named`]): once a byte of each text a landing builds. Format: a counter name in
/// the status report.
pub(crate) const NAMED_READ_BYTES: &str = "repository.svn_commit.named_read_bytes";

/// The commit step's answer to a content store's refusal: past the shard's room, `Budget`; anything else the store
/// refuses, `Corrupt`.
fn store_refused(refused: &slates_vcs::ContentRefused) -> Uncommitted {
  match *refused {
    slates_vcs::ContentRefused::OverBudget { room, .. } => Uncommitted::Budget { available: room },
    _ => corrupt(),
  }
}

/// Gives back every text `storing` put whole and the one it was putting: a landing that ended, committed or refused.
pub(crate) fn release_stored(state: &mut ShardState, storing: Storing) {
  let Storing {
    current,
    put,
    pinned,
    ..
  } = storing;
  crate::vcs_store::name_holds::unpin_texts(state, &pinned);
  release_texts(state, current.map(|(_, _, writing, _)| writing), &put);
}

/// Gives back one store hold of each of `texts`, and abandons `writing`'s object.
pub(crate) fn release_texts(
  state: &mut ShardState,
  writing: Option<slates_vcs::Writing>,
  texts: &[ContentIdentity],
) {
  // A free decision: the greens' holds on their named texts taken first (A-760 (b) 4d), so a text a green named in
  // this turn outlives the landing's own hold given back here.
  crate::vcs_store::name_holds::freeing(state, |store| {
    let Some(store) = store else {
      return;
    };
    if let Some(writing) = writing {
      store.abandon_object(writing);
    }
    for identity in texts {
      let _ = store.release(&slates_vcs::ContentId(*identity));
    }
  });
}

/// The step for a record that moves no version (module docs; A-652 part 3): `record`, the repository's UUID, a
/// revision's properties set whole or a lock verb's entries, landed on the node's store and committed
/// on `repository`'s register by `principal`, its owner ([`landed_with`]). A creation or a revision is refused `Corrupt`: a
/// creation is made once, by `CreateRepository`, and a revision moves the green ([`land_revision`]).
pub(crate) async fn land_record(
  (principal, repository): (&Principal, RepositoryId),
  record: Record,
) -> Option<Result<(), Uncommitted>> {
  let turn = landing::turn(repository).await?;
  land_record_with(turn, (principal, repository), record).await
}

/// [`land_record`] holding repository `repository`'s landing turn `turn` already: what a verb that judges its record
/// over the records first takes, holding the turn from its judgment (a lock verb's entries, A-693 part 2; a revision
/// property's change, A-702 part 2), so no other landing moves what it judged before its record lands.
pub(crate) async fn land_record_with(
  turn: landing::Turn,
  (principal, repository): (&Principal, RepositoryId),
  record: Record,
) -> Option<Result<(), Uncommitted>> {
  landed_with(
    turn,
    (repository, Vec::new()),
    |state| record_prepared(state, repository, record),
    |state, reference, record| record_committed(state, (principal, repository), reference, record),
    |_| {},
  )
  .await
}

/// Resolves the owner principal for a non-revision record synchronously inside the landing turn.
fn authorize_record_owner(
  state: &mut ShardState,
  repository: RepositoryId,
  actor: &Principal,
  record: &Record,
) -> Result<Principal, Uncommitted> {
  match crate::vcs_store::svn_view::authorize_record_in(state, repository, actor, record) {
    crate::vcs_store::svn_view::LandAuthz::Allowed(owner) => Ok(owner),
    crate::vcs_store::svn_view::LandAuthz::Denied => Err(Uncommitted::Forbidden),
    crate::vcs_store::svn_view::LandAuthz::StoreMissing => Err(Uncommitted::NotHeld),
  }
}

/// [`land_record_with`] for an authorized principal: re-verifies live shard policy synchronously
/// under the held landing turn in both the prepare step and the commit step immediately before
/// A-635's owner-checked register append (zero `.await` points between authorization and append;
/// A-947 Round 11).
pub(crate) async fn land_record_authorized(
  turn: landing::Turn,
  (actor, repository): (&Principal, RepositoryId),
  record: Record,
) -> Option<Result<(), Uncommitted>> {
  landed_with(
    turn,
    (repository, Vec::new()),
    |state| {
      authorize_record_owner(state, repository, actor, &record)?;
      record_prepared(state, repository, record)
    },
    |state, reference, record| {
      let owner = authorize_record_owner(state, repository, actor, &record)?;
      record_committed(state, (&owner, repository), reference, record)
    },
    |_| {},
  )
  .await
}

/// `record` checked for its landing: its bytes, which land on the store, and the record its commit applies.
fn record_prepared(
  state: &mut ShardState,
  repository: RepositoryId,
  record: Record,
) -> Result<(Vec<u8>, Record), Uncommitted> {
  record_checked(state, repository, &record)?;
  Ok((record.encode(), record))
}

/// Commits `record` once its changeset `reference` names is durable on the store: checked again where it is committed
/// (what it checks is the records', which only a landing moves), its growth charged, the reference one entry of the
/// register, then applied.
fn record_committed(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  reference: Vec<u8>,
  record: Record,
) -> Result<(), Uncommitted> {
  let brought = record_checked(state, repository, &record)?;
  if !crate::vcs_store::lend_svn(state, repository, brought) {
    return Err(Uncommitted::NotHeld);
  }
  let landed = record_growth(state, repository, &record)
    .and_then(|growth| append_record(state, (principal, repository), (record, reference), growth));
  crate::vcs_store::settle_svn(state, repository);
  landed
}

/// `record` checked against `repository`'s records as its commit checks it, lent the room it brings: the bytes it
/// brings. Changes nothing.
fn record_checked(
  state: &mut ShardState,
  repository: RepositoryId,
  record: &Record,
) -> Result<u64, Uncommitted> {
  green_of(state, repository)?;
  let brought = match record {
    Record::RevisionProperties { properties, .. } => {
      bytes_of(properties.iter(), core::iter::empty::<&Vec<u8>>())
    }
    Record::Uuid(_) | Record::Locks(_) => 0,
    Record::Created { .. } | Record::Revision(_) => return Err(corrupt()),
  };
  if !crate::vcs_store::lend_svn(state, repository, brought) {
    return Err(Uncommitted::NotHeld);
  }
  let checked = record_growth(state, repository, record);
  crate::vcs_store::settle_svn(state, repository);
  checked.map(|_| brought)
}

/// The bytes `record` adds to the records once applied, checked against them as its apply checks it: none for a UUID.
fn record_growth(
  state: &ShardState,
  repository: RepositoryId,
  record: &Record,
) -> Result<u64, Uncommitted> {
  let records = state
    .vcs_stores
    .subversion_records(repository)
    .ok_or(Uncommitted::NotHeld)?;
  match record {
    Record::Uuid(_) => Ok(0),
    // A lock verb's entries, judged by the lock table as the records apply them (`check_entries`).
    Record::Locks(entries) => records
      .locks()
      .check_entries(entries)
      .map(|()| 0)
      .map_err(|refusal| Uncommitted::Step(StepRefusal::Lock(refusal))),
    Record::RevisionProperties {
      revision,
      properties,
    } => records
      .check_revision_properties(*revision, properties)
      .map_err(Uncommitted::Step),
    Record::Created { .. } | Record::Revision(_) => Err(corrupt()),
  }
}

/// Appends the `reference` to `record`'s changeset alone through A-635's append, its `growth` charged first; then
/// applies the record. An append that records nothing is answered `Diverged`, counted, since the entry holds a
/// reference and so is always recorded; an apply refused once the entry recorded it is counted and the records are
/// made again from the store.
fn append_record(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  (record, reference): (Record, Vec<u8>),
  growth: u64,
) -> Result<(), Uncommitted> {
  crate::vcs_store::reserve_svn(state, repository, growth)
    .map_err(|available| Uncommitted::Budget { available })?;
  let parts = EntryParts {
    objects: reference,
    ..EntryParts::default()
  };
  match RepositoryLogs::append(state, principal, repository, Vec::new(), parts) {
    Ok(appended) if appended.recorded => {}
    Ok(_) => {
      crate::vcs_store::unreserve_svn(state, repository, growth);
      state.count(DIVERGED, 1);
      return Err(Uncommitted::Diverged);
    }
    Err(refused) => {
      crate::vcs_store::unreserve_svn(state, repository, growth);
      return Err(Uncommitted::Append(refused));
    }
  }
  let applied = state
    .vcs_stores
    .subversion(repository)
    .and_then(|svn| svn.records.as_mut())
    .map(|records| records.commit_record(record));
  if applied != Some(Ok(())) {
    state.count(APPLY_REFUSED, 1);
    crate::vcs_store::rebuild(state, repository);
  }
  Ok(())
}

/// A revision the server made of a version a work submitted to `repository`'s green (A-664's Subversion objects,
/// `crate::vcs_store::svn_made`), made while the repository's landing turn `turn` is held: its texts staged as an
/// import's are ([`stage_texts`], the records keeping none in RAM), checked as an import's is, landed on the node's
/// store, then committed by `commit` ([`MadeEntry::guard`], then [`GuardedMade::commit`]: an entry of the register
/// naming it alone, then applied; [`landed_with`]) in the step that commits the version too
/// (`crate::made_commit::commit_guarded`). What `commit` answered.
pub(crate) async fn land_made<T>(
  turn: landing::Turn,
  repository: RepositoryId,
  revision: Revision,
  commit: impl FnOnce(&mut ShardState, MadeEntry) -> Result<T, Uncommitted>,
) -> Option<Result<T, Uncommitted>> {
  let mut revision = revision;
  let (storing, carried) = match stage_texts(repository, &mut revision, Vec::new()).await? {
    Ok(staged) => staged,
    Err(refused) => {
      let _ = crate::state::with_state(|state| turn.give_back(state));
      return Some(Err(refused));
    }
  };
  // The texts it put, let go to the node's store once the landing made them durable there (A-760 (b) 4d, main's (B)).
  let put = storing.put.clone();
  let storing = core::cell::Cell::new(Some(storing));
  let give_back = |state: &mut ShardState| {
    if let Some(storing) = storing.take() {
      release_stored(state, storing);
    }
  };
  let landed = landed_with(
    turn,
    (repository, carried),
    |state| {
      prepare_revision(
        state,
        repository,
        (revision, restore::CopyPlans::new()),
        None,
      )
    },
    |state, reference, prepared| {
      let entry = MadeEntry {
        repository,
        reference,
        prepared,
      };
      let committed = commit(state, entry);
      give_back(state);
      committed
    },
    give_back,
  )
  .await;
  let _ = crate::state::with_state(|state| {
    give_back(state);
    // Durable on the node's store now: RAM holds nothing of the committed texts, the green's holds keep their entries.
    if matches!(landed, Some(Ok(_))) {
      crate::vcs_store::name_holds::let_go_landed_texts(state, &put);
    }
  });
  landed
}

/// A made revision landed on the node's store, its register entry not yet committed: what [`land_made`]'s caller
/// commits, in its own step's transaction where it has one (`crate::made_commit`).
pub(crate) struct MadeEntry {
  /// The repository.
  repository: RepositoryId,
  /// The reference naming the landed changeset's sequence.
  reference: Vec<u8>,
  /// The revision, checked.
  prepared: Prepared,
}

impl MadeEntry {
  /// The guard of the entry's commit (main's ruling of 2026-11-23 20:51, guard-then-apply; `crate::made_commit`'s
  /// [`commit_guarded`](crate::made_commit::commit_guarded)): everything the entry's commit can refuse, judged before
  /// anything of the accept applies: the records as the check found them and held here, the reference within what the
  /// store admits, the register's entry judged as its append judges it, and the records' growth reserved last, so a
  /// refusal holds nothing. What [`GuardedMade::commit`] appends then cannot be refused.
  pub(crate) fn guard(self, state: &mut ShardState) -> Result<GuardedMade, Uncommitted> {
    #[cfg(test)]
    if REFUSE_MADE_ENTRY.with(|refuse| refuse.replace(false)) {
      return Err(Uncommitted::Budget { available: 0 });
    }
    let MadeEntry {
      repository,
      reference,
      prepared,
    } = self;
    if stamp(state, repository) != prepared.stamp {
      state.count(DIVERGED, 1);
      return Err(Uncommitted::Diverged);
    }
    let owner = state
      .db
      .partition()
      .repositories()
      .repository(repository)
      .map(|record| record.owner.clone())
      .ok_or(Uncommitted::NotHeld)?;
    if state.vcs_stores.subversion_records(repository).is_none() {
      return Err(Uncommitted::NotHeld);
    }
    crate::vcs_store::admit_objects(state, reference.len())
      .map_err(|available| Uncommitted::Budget { available })?;
    let parts = EntryParts {
      objects: reference,
      ..EntryParts::default()
    };
    super::push::check_entry(state, repository, &parts).map_err(Uncommitted::Append)?;
    let growth = grown(&prepared.checked);
    crate::vcs_store::reserve_svn(state, repository, growth)
      .map_err(|available| Uncommitted::Budget { available })?;
    Ok(GuardedMade {
      repository,
      owner,
      parts,
      prepared,
      growth,
    })
  }
}

#[cfg(test)]
thread_local! {
  /// A test's budget that refuses the next made revision's records growth: [`MadeEntry::guard`] answers `Budget`, as a
  /// full shard does.
  pub(crate) static REFUSE_MADE_ENTRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A made revision's register entry its guard passed ([`MadeEntry::guard`]): the records' growth reserved, the entry
/// judged. Committed ([`GuardedMade::commit`]) or given back ([`GuardedMade::give_back`]) in the step that guarded it.
pub(crate) struct GuardedMade {
  /// The repository.
  repository: RepositoryId,
  /// Its owner, whose entry it is.
  owner: Principal,
  /// The entry's parts: the reference naming the landed changeset's sequence.
  parts: EntryParts,
  /// The revision, checked.
  prepared: Prepared,
  /// The records' growth, reserved.
  growth: u64,
}

/// Counter: a made revision's entry its guard passed and its append refused all the same, in the same step: zero in
/// every correct use, as the guard judged it as the append does (`push::check_entry`). The records are made again from
/// the store. Format: a counter name in the status report.
pub(crate) const MADE_ENTRY_REFUSED: &str = "vcs.svn.made_entry_refused";

impl GuardedMade {
  /// Appends the entry as its repository's owner and applies the records, lent what the revision brings: the
  /// revision's number. Its guard judged everything the append can refuse, in this step; an append refused all the same
  /// is counted [`MADE_ENTRY_REFUSED`], its reservation given back and the records made again from the store.
  pub(crate) fn commit(self, state: &mut ShardState) -> u64 {
    let GuardedMade {
      repository,
      owner,
      parts,
      prepared,
      growth,
    } = self;
    let revision = prepared.checked.revision();
    let _ = crate::vcs_store::lend_svn(state, repository, prepared.brought);
    match RepositoryLogs::append(state, &owner, repository, Vec::new(), parts) {
      Ok(appended) if appended.recorded => {
        let applied = apply_holding(state, repository, prepared.checked);
        if applied != Some(Ok(revision)) {
          state.count(APPLY_REFUSED, 1);
          crate::vcs_store::rebuild(state, repository);
        }
      }
      Ok(_) | Err(_) => {
        crate::vcs_store::unreserve_svn(state, repository, growth);
        state.count(MADE_ENTRY_REFUSED, 1);
        crate::vcs_store::rebuild(state, repository);
      }
    }
    crate::vcs_store::settle_svn(state, repository);
    revision
  }

  /// Gives back what the guard reserved, its accept refused after it (`made_commit::commit_guarded`).
  pub(crate) fn give_back(self, state: &mut ShardState) {
    crate::vcs_store::unreserve_svn(state, self.repository, self.growth);
  }
}

/// Applies `checked` to repository `repository`'s records and follows it in the green's held table (S4 c1,
/// `vcs_store::svn_texts`): the texts its paths held before let go, those they hold after held by path. What the apply
/// answered; none when the records are not held here.
fn apply_holding(
  state: &mut ShardState,
  repository: RepositoryId,
  checked: Checked,
) -> Option<Result<u64, StepRefusal>> {
  let changes = checked.changes().to_vec();
  let records = state.vcs_stores.subversion_records(repository)?;
  let released =
    crate::vcs_store::svn_texts::released_before(records, &changes, records.youngest());
  let applied = state
    .vcs_stores
    .subversion(repository)
    .and_then(|svn| svn.records.as_mut())
    .map(|records| records.apply(checked))?;
  if let (Ok(revision), Ok(green)) = (&applied, green_of(state, repository)) {
    let held = state
      .vcs_stores
      .subversion_records(repository)
      .map(|records| crate::vcs_store::svn_texts::held_after(records, &changes, *revision))
      .unwrap_or_default();
    crate::vcs_store::svn_texts::follow(state, green, &released, &held);
  }
  Some(applied)
}

/// The repository's one green (item 1): its default branch's, here and not fenced. `NotHeld` otherwise, and for a
/// repository not here or not Subversion's.
pub(crate) fn green_of(
  state: &ShardState,
  repository: RepositoryId,
) -> Result<DbVolumeId, Uncommitted> {
  let repositories = state.db.partition().repositories();
  let record = repositories
    .repository(repository)
    .ok_or(Uncommitted::NotHeld)?;
  if !matches!(record.tool, VcsTool::Subversion) {
    return Err(Uncommitted::NotHeld);
  }
  let name = record
    .default_branch
    .as_deref()
    .ok_or(Uncommitted::NotHeld)?;
  let green = repositories
    .branch(repository, name)
    .ok_or(Uncommitted::NotHeld)?;
  if state.fenced_greens.contains_key(&green) || !state.greens.contains_key(&green) {
    return Err(Uncommitted::NotHeld);
  }
  Ok(green)
}

/// The bytes of a revision's properties and of `contents`' values, saturating.
fn bytes_of<'v>(
  properties: impl Iterator<Item = (&'v Vec<u8>, &'v Vec<u8>)>,
  contents: impl Iterator<Item = &'v Vec<u8>>,
) -> u64 {
  let total = properties
    .map(|(name, value)| name.len().saturating_add(value.len()))
    .chain(contents.map(Vec::len))
    .fold(0usize, usize::saturating_add);
  u64::try_from(total).unwrap_or(u64::MAX)
}

/// The bytes `revision` brings: the room its step is lent.
fn brought(revision: &Revision) -> u64 {
  bytes_of(revision.properties.iter(), revision.contents.values())
}

/// The bytes the records hold more once `checked` is applied: its properties and the contents they lacked.
fn grown(checked: &Checked) -> u64 {
  bytes_of(checked.properties().iter(), checked.fresh().values())
}

/// The revision as the step commits it, checked, with its record: a client's work judged again (`judged`), an
/// imported revision as made; then the check, which changes nothing.
fn checked(
  state: &ShardState,
  repository: RepositoryId,
  revision: Revision,
  judged: Option<(&CommitLocks, AprTime)>,
) -> Result<(Checked, Vec<u8>), Uncommitted> {
  let records = state
    .vcs_stores
    .subversion_records(repository)
    .ok_or(Uncommitted::NotHeld)?;
  let revision = match judged {
    Some((locks, now)) => records
      .judge_again(revision, locks, now)
      .map_err(Uncommitted::Step)?,
    None => revision,
  };
  let record = Record::revision_bytes(&revision);
  let checked = records.check(revision).map_err(Uncommitted::Step)?;
  Ok((checked, record))
}

/// Appends the checked revision through A-635's append, the green's version and the reference to its changeset on the
/// store one entry, its growth charged first; then applies it.
fn land(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  green: DbVolumeId,
  (checked, identity, reference): (Checked, [u8; 32], Vec<u8>),
  plans: restore::CopyPlans,
) -> Result<Committed, Uncommitted> {
  let work = version_of(state, (repository, green), (&checked, plans), identity)?;
  // The reference is the repository's content in the partition's register, charged to this shard's memory budget
  // (`vcs_store::settle_objects`).
  crate::vcs_store::admit_objects(state, reference.len())
    .map_err(|available| Uncommitted::Budget { available })?;
  let growth = grown(&checked);
  crate::vcs_store::reserve_svn(state, repository, growth)
    .map_err(|available| Uncommitted::Budget { available })?;
  // The chain entry's bound (its copies' fixes' room with it, A-626), known before the append: where the chains have
  // less room than that, the green is checkpointed at its floor first, as a push's admission meets the cap (A-238),
  // and the entry appended once. Before A-742 the entry was appended, refused at the cap, and appended again from a
  // copy of its parts kept for that, a revision's bytes copied at every commit (201 MiB in a 1,000-revision import).
  let room = state
    .greens
    .get(&green)
    .map_or(0, |engine| engine.copy_entry_room(&work));
  let bound = slates_merge::chain_entry::entry_bound(&work).saturating_add(room);
  if state.db.partition().green_chain_room() < bound {
    state.count(CHAIN_ROOM_CHECKPOINTED, 1);
    crate::merge_service::checkpoint_green_when(state, green, crate::merge_service::Doubling::Now);
  }
  let parts = EntryParts {
    objects: reference,
    ..EntryParts::default()
  };
  let change = BranchChange::Update { green, work };
  let appended = RepositoryLogs::append(state, principal, repository, vec![change], parts);
  match appended {
    Ok(appended) => {
      // Fold the green's chain by the merge service's doubling rule as every accepted version does (W3), so a
      // repository's chain stays bounded however many revisions it takes.
      crate::merge_service::checkpoint_green(state, green);
      fold_to_readers(state, green);
      Ok(applied(state, repository, checked, &appended))
    }
    Err(refused) => {
      crate::vcs_store::unreserve_svn(state, repository, growth);
      Err(Uncommitted::Append(refused))
    }
  }
}

/// Folds a Subversion green's history to its reachable floor and settles its retention charge (P7's finding (1)): no copy
/// reads a version it kept (`restore`: a copy from an older revision is made from the head and set back from the
/// records), and svn's reads are the records', so only a live reader's version (a work's base, a pinned attachment, a
/// mount) is kept. Before, it folded only past its retention budget, so git-2000's import kept 440 MB of versions.
pub(crate) fn fold_to_readers(state: &mut ShardState, green: DbVolumeId) {
  fold_to_readers_begin(state, green);
  fold_to_readers_some(state, green, u64::MAX);
}

/// [`fold_to_readers`] begun (A-920 11a): the green's fold to the oldest version a live reader can name begun
/// (`slates_merge::engine::Green::fold_begin`), to be taken a unit at a time ([`fold_to_readers_some`]).
pub(crate) fn fold_to_readers_begin(state: &mut ShardState, green: DbVolumeId) {
  let floor = crate::merge_service::reachable_floor(state, green);
  if let Some(mut engine) = state.greens.get_mut(&green) {
    engine.fold_begin(floor);
  }
}

/// One step of the fold [`fold_to_readers_begin`] began, counted ([`FOLD_STEPS`]), its units taken until the shard's
/// clock passes `deadline_ns`, a unit at least (A-920 11a: whole, 7.5-23.4 ms of a landing's tail step at 9,001
/// paths, debug). Once it ends, the bytes it released are counted and the green's retention settled. Whether it ended.
pub(crate) fn fold_to_readers_some(
  state: &mut ShardState,
  green: DbVolumeId,
  deadline_ns: u64,
) -> bool {
  state.count(FOLD_STEPS, 1);
  let stepped = state
    .greens
    .get_mut(&green)
    .map(|mut engine| engine.fold_some(&mut || slates_rt::futures::now_ns() >= deadline_ns));
  let folded = match stepped {
    Some(None) => return false,
    Some(Some(folded)) => folded,
    None => 0,
  };
  if folded > 0 {
    state.count(FOLDED_BYTES, u64::try_from(folded).unwrap_or(u64::MAX));
  }
  // A charge the budget cannot take leaves the fold, which only releases, and is charged again at the next settle.
  let _ = crate::merge_service::settle_green_retention(state, green);
  true
}

/// The records once the entry recorded the revision: applied, as the check made certain; the answer `commit-info`
/// carries. A green answering another version, or an apply refused, is counted, and the records are made again from
/// the log, which holds the revision.
fn applied(
  state: &mut ShardState,
  repository: RepositoryId,
  checked: Checked,
  appended: &Appended,
) -> Committed {
  let answer = answer(&checked);
  let moved = matches!(
    appended.changes.as_slice(),
    [BranchAppended::Moved { version, before: false, .. }] if *version == answer.revision
  );
  let made = if moved {
    apply_holding(state, repository, checked)
  } else {
    None
  };
  if made != Some(Ok(answer.revision)) {
    state.count(if moved { APPLY_REFUSED } else { DIVERGED }, 1);
    crate::vcs_store::rebuild(state, repository);
  }
  answer
}

/// What `commit-info` carries of `checked`: its revision, its date and its author.
fn answer(checked: &Checked) -> Committed {
  let text = |name: &[u8]| {
    checked
      .properties()
      .get(name)
      .and_then(|value| std::str::from_utf8(value).ok())
      .map(str::to_owned)
  };
  Committed {
    revision: checked.revision(),
    date: text(REVISION_DATE),
    author: text(REVISION_AUTHOR),
  }
}

/// The green's next version (module docs): the increment moving the green from its head, which must be the records'
/// youngest revision, to the revision; its identity the record's.
fn version_of(
  state: &mut ShardState,
  (repository, green): (RepositoryId, DbVolumeId),
  (checked, plans): (&Checked, restore::CopyPlans),
  identity: [u8; 32],
) -> Result<Increment, Uncommitted> {
  // Built over the records and the green alone: a text the commit stored is named (A-760), read after
  // ([`read_named`]).
  let built = crate::vcs_store::lent_state(state, |state| {
    let records = state
      .vcs_stores
      .subversion_records(repository)
      .ok_or(Uncommitted::NotHeld)?;
    let engine = state.greens.get(&green).ok_or(Uncommitted::NotHeld)?;
    let head = records.youngest();
    if engine.head() == head {
      Building::new(records, &engine, (checked, plans)).build(head, identity)
    } else {
      Err(Uncommitted::Diverged)
    }
  });
  match &built {
    Err(Uncommitted::Diverged) => state.count(DIVERGED, 1),
    Err(Uncommitted::Unsupported { .. }) => state.count(UNSUPPORTED, 1),
    _ => {}
  }
  // The texts it names read before it is judged (A-760: the engine refuses an unread run).
  let mut built = built?;
  read_named(state, &mut built)?;
  Ok(built)
}

/// The work identity of the revision whose record is `record` (module docs): one revision's alone, as its record is.
fn identity(record: &[u8]) -> [u8; 32] {
  let mut hasher = blake3::Hasher::new_derive_key(IDENTITY_CONTEXT);
  hasher.update(record);
  *hasher.finalize().as_bytes()
}

/// A Subversion path's place in its green: the path without its leading `/`, the root the empty path.
fn green_path(path: &str) -> &str {
  path.strip_prefix('/').unwrap_or(path)
}

/// The green path standing at `found`'s place beneath `from`, beneath `to` instead.
fn moved(found: &str, from: &str, to: &str) -> Option<String> {
  let rest = if from.is_empty() {
    found
  } else {
    found.strip_prefix(from)?.strip_prefix('/')?
  };
  Some(if to.is_empty() {
    rest.to_owned()
  } else {
    format!("{to}/{rest}")
  })
}

/// What stood at a path before the revision changed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stood {
  /// Whether a directory stood there.
  directory: bool,
  /// Its text's length, for a file.
  len: u64,
  /// Whether it held a property list.
  props: bool,
}

/// A deleted directory's tree being noted gone a path a unit ([`Building::remove_begin`], A-920 9b).
#[derive(Debug, Default)]
struct Removing {
  /// The walk of the nodes beneath the place the directory stood, as the green holds them, a node a unit (A-920: listed
  /// and sorted whole in the row's unit, 2.2 ms for 9,000, debug; [`slates_merge::engine::Green::beneath_cursor`]).
  beneath: slates_merge::engine::BeneathCursor,
  /// The green path of the place it stood.
  from: String,
  /// The green path of the directory.
  to: String,
}

/// Gauge: the most gone paths one unit of an increment's build noted or made ops of (A-920 9b), the shard's largest
/// so far: one where a deleted tree is noted and removed a path a unit, its every path where a row or the build's end
/// took them in one. Format: a counter name in the daemon's status report, its largest value.
pub(crate) const BUILD_MOST_GONE_A_UNIT: &str = "repository.svn_commit.build_most_gone_a_unit";

/// The increment under construction (module docs), as the deriver lays one out: paths interned, bytes in the post-state
/// by offset, every operation node-exclusive.
struct Building<'b> {
  /// The repository's records, at the revision's head.
  records: &'b Repository,
  /// The repository's green, at the same head.
  engine: &'b Green,
  /// The revision, checked: its rows sorted by path ([`before`] searches them).
  checked: &'b Checked,
  /// The next row to build.
  at: usize,
  /// The document.
  doc: OpsDoc,
  /// The post-state's inline bytes: the property lists' identities, and a text the revision or the records hold
  /// themselves.
  post: Vec<u8>,
  /// The texts stored in the content store that the increment names rather than carries (A-760), each whole, in the
  /// order their ops were made.
  runs: Vec<slates_merge::named::NamedRun>,
  /// The named runs' bytes so far: where the next run starts, counted from the first run's start.
  runs_len: u64,
  /// The ops whose sources lie in the named runs, counted from the first run's start until the build ends, when the
  /// inline bytes' length is added to each.
  run_ops: Vec<usize>,
  /// The green paths the revision removes, unless a later row makes them again.
  gone: BTreeMap<String, Stood>,
  /// The restores of the revision's copies from older revisions, by their rows' paths ([`restore::plan`]), each taken
  /// as its copy is made.
  plans: restore::CopyPlans,
  /// The green paths a copy from an older revision sets back, merged with the rows that change them, made at the end.
  restores: BTreeMap<String, restore::Restore>,
  /// A deleted directory's tree being noted gone a path a unit (A-920 9b), where a step ended part-way through it.
  removing: Option<Removing>,
  /// The most gone paths one unit of the build noted or made ops of ([`BUILD_MOST_GONE_A_UNIT`]).
  most_gone: u64,
  /// The most nodes one unit of the build listed whole beneath a removed directory ([`BUILD_MOST_LISTED_A_UNIT`]).
  most_listed: u64,
}

/// A build's own state between its steps ([`Building::detach`]), without the records, the engine or the checked
/// revision it borrows, which each step lends it again ([`Building::attach`]).
#[derive(Default)]
pub(super) struct BuildState {
  /// The next row to build.
  at: usize,
  /// The document.
  doc: OpsDoc,
  /// The post-state's inline bytes.
  post: Vec<u8>,
  /// The texts the increment names rather than carries.
  runs: Vec<slates_merge::named::NamedRun>,
  /// The named runs' bytes so far.
  runs_len: u64,
  /// The ops whose sources lie in the named runs.
  run_ops: Vec<usize>,
  /// The green paths the revision removes, unless a later row makes them again.
  gone: BTreeMap<String, Stood>,
  /// The restores of the revision's copies, by their rows' paths.
  plans: restore::CopyPlans,
  /// The green paths a copy from an older revision sets back.
  restores: BTreeMap<String, restore::Restore>,
  /// A deleted directory's tree being noted gone.
  removing: Option<Removing>,
  /// The most gone paths one unit noted or made ops of.
  most_gone: u64,
  /// The most nodes one unit listed whole beneath a removed directory.
  most_listed: u64,
}

impl BuildState {
  /// The most gone paths one unit of the build noted or made ops of so far ([`BUILD_MOST_GONE_A_UNIT`]).
  pub(super) fn most_gone(&self) -> u64 {
    self.most_gone
  }

  /// The most nodes one unit of the build listed whole beneath a removed directory so far
  /// ([`BUILD_MOST_LISTED_A_UNIT`]).
  pub(super) fn most_listed(&self) -> u64 {
    self.most_listed
  }
}

/// Gauge: the most nodes one unit of an increment's build listed whole beneath a directory the revision removes (A-920):
/// none where a deleted tree is walked a node a unit ([`Removing`]), its every node where a unit listed them (2.2 ms for
/// 9,000, debug); a replacement's tree is listed whole still ([`Building::remove`]). Format: a counter name in the
/// daemon's status report, its largest value.
pub(crate) const BUILD_MOST_LISTED_A_UNIT: &str = "repository.svn_commit.build_most_listed_a_unit";

/// [`Building::listed_beneath`]'s listing: the green paths of the place a path stood before the revision and of the
/// path itself, and every node the green holds beneath the first, with whether it is a directory.
type Listing = (String, String, Vec<(String, bool)>);

impl<'b> Building<'b> {
  /// The build so far, its borrows let go, to be taken up again by [`Building::attach`].
  fn detach(self) -> BuildState {
    BuildState {
      at: self.at,
      doc: self.doc,
      post: self.post,
      runs: self.runs,
      runs_len: self.runs_len,
      run_ops: self.run_ops,
      gone: self.gone,
      plans: self.plans,
      restores: self.restores,
      removing: self.removing,
      most_gone: self.most_gone,
      most_listed: self.most_listed,
    }
  }

  /// The build [`Building::detach`] let go, over the records, the engine and the checked revision it began on.
  fn attach(
    (records, engine, checked): (&'b Repository, &'b Green, &'b Checked),
    state: BuildState,
  ) -> Self {
    Self {
      records,
      engine,
      checked,
      at: state.at,
      doc: state.doc,
      post: state.post,
      runs: state.runs,
      runs_len: state.runs_len,
      run_ops: state.run_ops,
      gone: state.gone,
      plans: state.plans,
      restores: state.restores,
      removing: state.removing,
      most_gone: state.most_gone,
      most_listed: state.most_listed,
    }
  }

  /// An empty increment for `checked` over `records` and `engine`.
  fn new(
    records: &'b Repository,
    engine: &'b Green,
    (checked, plans): (&'b Checked, restore::CopyPlans),
  ) -> Self {
    Self {
      records,
      engine,
      checked,
      at: 0,
      doc: OpsDoc::default(),
      post: Vec::new(),
      runs: Vec::new(),
      runs_len: 0,
      run_ops: Vec::new(),
      gone: BTreeMap::new(),
      plans,
      restores: BTreeMap::new(),
      removing: None,
      most_gone: 0,
      most_listed: 0,
    }
  }

  /// The increment, based at `head` and identified by `id`: every row in path order, then what the revision removes;
  /// its document in canonical order.
  fn build(self, head: u64, id: [u8; 32]) -> Result<Increment, Uncommitted> {
    let mut increment = self.build_unordered(head, id)?;
    increment.doc.canonicalize();
    Ok(increment)
  }

  /// [`Building::build`] but for its document's canonical order, which its caller gives it, a slice at a time where
  /// it is an import's (A-920 piece 4a, `staging::canonical_in`): nothing of the increment but its document's order
  /// depends on it.
  pub(super) fn build_unordered(
    mut self,
    head: u64,
    id: [u8; 32],
  ) -> Result<Increment, Uncommitted> {
    self.sized()?;
    self.rows_some(&mut || false)?;
    self.finish(head, id)
  }

  /// Begins building `checked`'s increment a slice at a time (A-920 piece 4c, [`Building::step`]): the post-state
  /// sized, no row built yet.
  pub(super) fn begin(
    records: &'b Repository,
    engine: &'b Green,
    (checked, plans): (&'b Checked, restore::CopyPlans),
  ) -> Result<BuildState, Uncommitted> {
    let mut building = Building::new(records, engine, (checked, plans));
    building.sized()?;
    Ok(building.detach())
  }

  /// One step of the build `state` holds ([`Building::begin`]), over the records, the engine and the checked revision
  /// it began on, unchanged since: its rows built a row a unit until `spent`, a row at least; once every row is, what
  /// the revision removes and restores, and the increment based at `head`, identified by `id`.
  pub(super) fn step(
    (records, engine, checked): (&'b Repository, &'b Green, &'b Checked),
    state: &mut BuildState,
    spent: &mut dyn FnMut() -> bool,
    (head, id): (u64, [u8; 32]),
  ) -> Result<Option<Increment>, Uncommitted> {
    // The state stays where its owner keeps it between steps, taken up for this one and put back where rows remain.
    let mut building = Building::attach((records, engine, checked), core::mem::take(state));
    if !building.rows_some(spent)? || !building.ends_some(spent)? {
      *state = building.detach();
      return Ok(None);
    }
    state.most_gone = building.most_gone;
    state.most_listed = building.most_listed;
    building.finish(head, id).map(Some)
  }

  /// The post-state sized once at the length of every text the rows set that is not named (`Building::insert`), so no
  /// append grows it (P7 finding (2): grown a text at a time it doubled). A copy's restored texts may still grow it
  /// past them.
  fn sized(&mut self) -> Result<(), Uncommitted> {
    let texts = self
      .checked
      .changes()
      .iter()
      .filter_map(|row| row.text)
      .filter(|text| self.held_inline(text).is_some())
      .try_fold(0usize, |total, text| {
        usize::try_from(text.size)
          .ok()
          .and_then(|size| total.checked_add(size))
      })
      .ok_or_else(corrupt)?;
    self
      .post
      .try_reserve_exact(texts)
      .map_err(|_| Uncommitted::Budget { available: 0 })
  }

  /// The rows from the next built in path order, a row a unit until `spent`, a row at least: whether every one is. A
  /// deleted directory's row notes its tree gone a path a unit after it (A-920 9b), and ends once the last is.
  fn rows_some(&mut self, spent: &mut dyn FnMut() -> bool) -> Result<bool, Uncommitted> {
    let checked = self.checked;
    loop {
      let gone = self.gone.len();
      if self.removing.is_some() {
        self.gone_beneath_one()?;
      } else {
        let Some(row) = checked.changes().get(self.at) else {
          return Ok(true);
        };
        self.row(row)?;
      }
      self.noted(gone);
      if self.removing.is_none() {
        self.at = self.at.saturating_add(1);
      }
      if (self.at < checked.changes().len() || self.removing.is_some()) && spent() {
        return Ok(false);
      }
    }
  }

  /// The paths a copy from an older revision sets back made (`restore`), then each path the revision removes made an
  /// op, each a unit until `spent` (A-920 9b: every one in one unit, 6.6 ms for a deleted tree of 9,001 paths, debug):
  /// whether every one is.
  fn ends_some(&mut self, spent: &mut dyn FnMut() -> bool) -> Result<bool, Uncommitted> {
    while let Some((path, restore)) = self.restores.pop_first() {
      let gone = self.gone.len();
      self.restored(&path, restore)?;
      self.noted(gone);
      if spent() {
        return Ok(false);
      }
    }
    while let Some((path, stood)) = self.gone.pop_first() {
      let kind = if stood.directory {
        OpKind::Rmdir
      } else {
        OpKind::Unlink
      };
      self.op(kind, &path);
      self.most_gone = self.most_gone.max(1);
      if spent() {
        return Ok(false);
      }
    }
    Ok(true)
  }

  /// The gone paths a unit noted, from `before` of them: the most a unit has, kept ([`BUILD_MOST_GONE_A_UNIT`]).
  fn noted(&mut self, before: usize) {
    let moved = u64::try_from(self.gone.len().abs_diff(before)).unwrap_or(u64::MAX);
    self.most_gone = self.most_gone.max(moved);
  }

  /// One path of the deleted tree [`Building::removing`] holds noted gone; the tree done once its last is.
  fn gone_beneath_one(&mut self) -> Result<(), Uncommitted> {
    let Some(mut removing) = self.removing.take() else {
      return Ok(());
    };
    if let Some((found, directory)) = self.engine.beneath_next(&mut removing.beneath) {
      let (place, stood) =
        self.stood_beneath((&found, directory), (&removing.from, &removing.to))?;
      self.gone.insert(place, stood);
      self.removing = Some(removing);
    }
    Ok(())
  }

  /// The build's end once every row is built: what the revision restores and removes, each op sourced from a named run
  /// moved past the inline bytes, and the increment based at `head`, identified by `id`.
  fn finish(mut self, head: u64, id: [u8; 32]) -> Result<Increment, Uncommitted> {
    self.ends_some(&mut || false)?;
    // A named run's bytes follow the inline ones in the post-state's one address space (`slates_merge::named`), so each
    // op sourced from a run is moved past them now that their length is known.
    let inline = u64::try_from(self.post.len()).map_err(|_| corrupt())?;
    let mut doc = self.doc;
    for at in &self.run_ops {
      let op = doc.ops.get_mut(*at).ok_or_else(corrupt)?;
      op.src = op.src.checked_add(inline).ok_or_else(corrupt)?;
    }
    let mut increment = Increment {
      id,
      base: head,
      doc,
      post_state: self.post,
      evidence: Vec::new(),
      named: Default::default(),
    };
    let mut at = inline;
    for run in self.runs {
      // Each run where its ops' sources say it starts: the engine numbers it the same way.
      if increment.push_named(run) != Some(at) {
        return Err(corrupt());
      }
      at = at.checked_add(run.len).ok_or_else(corrupt)?;
    }
    Ok(increment)
  }

  /// One row (module docs).
  fn row(&mut self, row: &ChangedPath) -> Result<(), Uncommitted> {
    let path = green_path(&row.path);
    if let Some(restore) = self.restores.get(path).copied() {
      return self.over_restore(row, restore);
    }
    match (row.action, &row.copy_from) {
      (Action::Delete, _) => self.remove_begin(row),
      (Action::Add | Action::Replace, Some(source)) => self.copy(row, source),
      (Action::Replace, None) => self.replace(row),
      (Action::Add, None) => self.add(row),
      (Action::Modify, _) => self.modify(row),
    }
  }

  /// The node at `path` in `revision`, as the records hold it; none where nothing stands.
  fn stood(&self, path: &str, revision: u64) -> Result<Option<Stood>, Uncommitted> {
    let node = self
      .records
      .index()
      .node(path, revision)
      .map_err(|refusal| Uncommitted::Step(StepRefusal::Index(refusal)))?;
    Ok(node.map(|node| Stood {
      directory: node.kind() == NodeKind::Directory,
      len: node.text().map_or(0, |text| text.size),
      props: node.properties() != PropertyList::Empty,
    }))
  }

  /// Where the node at `path` stood before the revision changed it (`slates_svn::migration::before`): its path and
  /// revision, none where nothing stood.
  fn place_before(&self, path: &str) -> Option<(String, u64)> {
    match before(self.checked.changes(), path) {
      Before::Head => Some((path.to_owned(), self.records.youngest())),
      Before::Copied { path, revision } => Some((path, revision)),
      Before::Absent => None,
    }
  }

  /// The node that stood at `path` before the revision changed it; records that do not hold together where none did.
  fn node_before(&self, path: &str) -> Result<Stood, Uncommitted> {
    let (at, revision) = self.place_before(path).ok_or_else(corrupt)?;
    self.stood(&at, revision)?.ok_or_else(corrupt)
  }

  /// A node the revision removes: noted gone, `itself` or only what stands beneath it, with everything beneath it.
  fn remove(&mut self, row: &ChangedPath, itself: bool) -> Result<(), Uncommitted> {
    let stood = self.node_before(&row.path)?;
    if itself {
      self.gone.insert(green_path(&row.path).to_owned(), stood);
    }
    if stood.directory {
      for (path, beneath) in self.tree_beneath(&row.path)? {
        self.gone.insert(path, beneath);
      }
    }
    Ok(())
  }

  /// A node a deletion removes, noted gone (A-920 9b): what stands beneath a directory listed now and noted gone a path
  /// a unit after it ([`Building::gone_beneath_one`]), never the tree in the row's one unit (13.7 ms for 9,001 paths,
  /// debug). [`Building::remove`] for a replacement, which remakes the node in the same row, notes the tree whole.
  fn remove_begin(&mut self, row: &ChangedPath) -> Result<(), Uncommitted> {
    let stood = self.node_before(&row.path)?;
    self.gone.insert(green_path(&row.path).to_owned(), stood);
    if stood.directory {
      let (from, to) = self.places_beneath(&row.path)?;
      self.removing = Some(Removing {
        beneath: self.engine.beneath_cursor(&from),
        from,
        to,
      });
    }
    Ok(())
  }

  /// Every node beneath the directory at `path` as the green holds it before the revision, at its green path: beneath
  /// the path at the head, or beneath a copy's source when the copy is of the head; a copy of an older revision is not
  /// listed (module docs, "Not declared yet").
  fn tree_beneath(&mut self, path: &str) -> Result<Vec<(String, Stood)>, Uncommitted> {
    let (from, to, beneath) = self.listed_beneath(path)?;
    beneath
      .iter()
      .map(|(found, directory)| self.stood_beneath((found, *directory), (&from, &to)))
      .collect()
  }

  /// [`Building::tree_beneath`]'s listing: the green paths of the place `path` stood before the revision (`from`) and of
  /// `path` itself (`to`), and every node the green holds beneath `from`, with whether it is a directory.
  fn listed_beneath(&mut self, path: &str) -> Result<Listing, Uncommitted> {
    let (from, to) = self.places_beneath(path)?;
    let beneath = self.engine.beneath(&from);
    let listed = u64::try_from(beneath.len()).unwrap_or(u64::MAX);
    self.most_listed = self.most_listed.max(listed);
    Ok((from, to, beneath))
  }

  /// The green paths of the place `path` stood before the revision (`from`) and of `path` itself (`to`), for a walk of
  /// what stood beneath it; `Unsupported` where it stood at another revision than the head.
  fn places_beneath(&self, path: &str) -> Result<(String, String), Uncommitted> {
    let (source, revision) = self.place_before(path).ok_or_else(corrupt)?;
    // The head in the records' numbering: the green's head, or an import batch's whose scratch member counts its own
    // versions from 0 (C2 stage C).
    if revision != self.records.youngest() {
      return Err(Uncommitted::Unsupported {
        path: path.to_owned(),
      });
    }
    Ok((green_path(&source).to_owned(), green_path(path).to_owned()))
  }

  /// The node `found` beneath `from`, a directory or not, as it stood, at its place beneath `to`.
  fn stood_beneath(
    &self,
    (found, directory): (&str, bool),
    (from, to): (&str, &str),
  ) -> Result<(String, Stood), Uncommitted> {
    let len = self.engine.content(found).map_or(0, |bytes| bytes.len());
    let stood = Stood {
      directory,
      len,
      props: self.engine.xattr(found, PROPS).is_some(),
    };
    moved(found, from, to)
      .map(|place| (place, stood))
      .ok_or_else(corrupt)
  }

  /// An addition or a replacement by copy: the source's tree at its revision copied by reference, with `REPLACE` where
  /// the destination holds a node (the replaced one, or one a row removed, which goes with the copy); then the row's
  /// own text and property list over what the copy brought.
  fn copy(&mut self, row: &ChangedPath, source: &CopySource) -> Result<(), Uncommitted> {
    let path = green_path(&row.path).to_owned();
    let held: Vec<String> = self
      .gone
      .keys()
      .filter(|gone| moved(gone, &path, "").is_some() || **gone == path)
      .cloned()
      .collect();
    let replace = row.action == Action::Replace || !held.is_empty();
    let from = self.doc.paths.intern(green_path(&source.path));
    let flags = if replace { REPLACE } else { 0 };
    // A copy from an older revision is made from the head and set back where its source changed since (P7's
    // finding (1), `restore`): the green keeps no version for it.
    let head = self.records.youngest();
    let (version, from_head) = match self.plans.remove(&row.path) {
      Some(plan) if source.revision < head => {
        self.restores.extend(plan.restores);
        (plan.from_head.then_some(head), plan.from_head)
      }
      None if source.revision >= head => (Some(source.revision), true),
      _ => return Err(corrupt()),
    };
    if !from_head && replace {
      // No `OpKind::Copy` is emitted when the source disappeared or changed kind since
      // `source.revision`; keep the replaced destination (and any descendants) in `self.gone`
      // so `restored` removes or updates them cleanly.
      if row.action == Action::Replace {
        self.remove(row, true)?;
      }
    } else {
      for gone in &held {
        self.gone.remove(gone);
      }
    }
    if let Some(version) = version {
      self.op_at(OpKind::Copy, &path, (version, 0, from), flags);
    }
    if let Some(restore) = self.restores.get(&path).copied() {
      // The copy's own root is set back: the row's text and list go over the revision's.
      return self.over_restore(row, restore);
    }
    let brought = self
      .stood(&source.path, source.revision)?
      .ok_or_else(corrupt)?;
    if let Some(text) = &row.text {
      self.replace_text(&path, brought.len, Some(text))?;
    }
    self.properties(&path, row.properties, brought.props);
    Ok(())
  }

  /// A row of the revision over a path a copy from an older revision sets back (`restore`): a change in place goes over
  /// the restore (its text and its list where it names them), a deletion removes what the copy brought there, and a
  /// copy's own root takes its row's text and list; an addition or a replacement there is not declared yet.
  fn over_restore(
    &mut self,
    row: &ChangedPath,
    restore: restore::Restore,
  ) -> Result<(), Uncommitted> {
    let path = green_path(&row.path).to_owned();
    let copied_root = row.copy_from.is_some() && self.restores.contains_key(&path);
    match (row.action, restore) {
      (
        Action::Modify,
        restore::Restore::Set {
          brought,
          directory,
          text,
          props,
        },
      )
      | (
        Action::Add | Action::Replace,
        restore::Restore::Set {
          brought,
          directory,
          text,
          props,
        },
      ) if row.action == Action::Modify || copied_root => {
        let text = if row.text.is_some() { row.text } else { text };
        let props = row.properties.unwrap_or(props);
        self.restores.insert(
          path,
          restore::Restore::Set {
            brought,
            directory,
            text,
            props,
          },
        );
        Ok(())
      }
      (
        Action::Delete,
        restore::Restore::Set {
          brought, directory, ..
        },
      ) => {
        let beneath: Vec<String> = self
          .restores
          .range(format!("{path}/")..)
          .take_while(|(found, _)| found.starts_with(&format!("{path}/")))
          .map(|(found, _)| found.clone())
          .collect();
        if !beneath.is_empty() || directory {
          return Err(Uncommitted::Unsupported {
            path: row.path.clone(),
          });
        }
        match brought {
          Some(brought) => {
            self.restores.insert(
              path,
              restore::Restore::Remove {
                directory: brought.directory,
              },
            );
          }
          None => {
            self.restores.remove(&path);
          }
        }
        Ok(())
      }
      _ => Err(Uncommitted::Unsupported {
        path: row.path.clone(),
      }),
    }
  }

  /// A path a copy from an older revision sets back, made (`restore`): removed with what the head held there, or made
  /// as the copied revision held it, over what the copy from the head brought.
  fn restored(&mut self, path: &str, restore: restore::Restore) -> Result<(), Uncommitted> {
    match restore {
      restore::Restore::Remove { directory } => {
        let stood = Stood {
          directory,
          len: 0,
          props: false,
        };
        self.gone.insert(path.to_owned(), stood);
        Ok(())
      }
      restore::Restore::Set {
        brought: None,
        directory,
        text,
        props,
      } => {
        if let Some(stood) = self.gone.remove(path) {
          return self.replace_node(path, stood, (directory, text.as_ref(), Some(props)));
        }
        if directory {
          self.op(OpKind::Mkdir, path);
        } else {
          self.op(OpKind::Create, path);
          if let Some(text) = &text {
            self.insert(path, text)?;
          }
        }
        self.properties(path, Some(props), false);
        Ok(())
      }
      restore::Restore::Set {
        brought: Some(brought),
        directory,
        text,
        props,
      } => self.replace_node(path, brought, (directory, text.as_ref(), Some(props))),
    }
  }

  /// A replacement without history: the node changed in place ([`Building::remake`]), what stood beneath it removed.
  fn replace(&mut self, row: &ChangedPath) -> Result<(), Uncommitted> {
    let stood = self.node_before(&row.path)?;
    if stood.directory {
      self.remove(row, false)?;
    }
    self.remake(row, green_path(&row.path), stood)
  }

  /// An addition without history: a new node, or, where a row removed one, that node made again in place.
  fn add(&mut self, row: &ChangedPath) -> Result<(), Uncommitted> {
    let path = green_path(&row.path).to_owned();
    if let Some(stood) = self.gone.remove(&path) {
      return self.remake(row, &path, stood);
    }
    if row.kind == NodeKind::Directory {
      self.op(OpKind::Mkdir, &path);
    } else {
      self.op(OpKind::Create, &path);
      if let Some(text) = &row.text {
        self.insert(&path, text)?;
      }
    }
    self.properties(&path, row.properties, false);
    Ok(())
  }

  /// A node made again where one stood (module docs): of its kind, updated in place, or of the
  /// opposite kind, removed and recreated in the same increment (`slates_merge` drops replaced
  /// metadata before applying the new node's attributes).
  fn remake(&mut self, row: &ChangedPath, path: &str, stood: Stood) -> Result<(), Uncommitted> {
    self.replace_node(
      path,
      stood,
      (
        row.kind == NodeKind::Directory,
        row.text.as_ref(),
        row.properties,
      ),
    )
  }

  /// Replaces `stood` at `path` with a node of `directory` kind, optional `text`, and `props`.
  fn replace_node(
    &mut self,
    path: &str,
    stood: Stood,
    (directory, text, props): (bool, Option<&Text>, Option<PropertyList>),
  ) -> Result<(), Uncommitted> {
    if stood.directory != directory {
      self.gone.insert(path.to_owned(), stood);
      if directory {
        self.op(OpKind::Mkdir, path);
      } else {
        self.op(OpKind::Create, path);
        if let Some(text) = text {
          self.insert(path, text)?;
        }
      }
      self.properties(path, props, false);
      return Ok(());
    }
    if !stood.directory {
      self.replace_text(path, stood.len, text)?;
    }
    let list = props.unwrap_or(PropertyList::Empty);
    self.properties(path, Some(list), stood.props);
    Ok(())
  }

  /// A change in place: the row's text replacing the node's whole, its property list set or emptied.
  fn modify(&mut self, row: &ChangedPath) -> Result<(), Uncommitted> {
    let stood = self.node_before(&row.path)?;
    let path = green_path(&row.path).to_owned();
    if let Some(text) = &row.text {
      self.replace_text(&path, stood.len, Some(text))?;
    }
    self.properties(&path, row.properties, stood.props);
    Ok(())
  }

  /// `text`'s bytes where the revision brings them or the records hold them themselves (a property list's bytes read as
  /// a text): what the post-state carries inline. None for a text stored in the content store, which is named.
  fn held_inline(&self, text: &Text) -> Option<std::borrow::Cow<'b, [u8]>> {
    let checked: &'b Checked = self.checked;
    let records: &'b Repository = self.records;
    checked
      .fresh()
      .get(&text.identity)
      .map(|bytes| std::borrow::Cow::Borrowed(bytes.as_slice()))
      .or_else(|| records.text(&text.identity))
  }

  /// The file at `path`, `len` bytes long, given `text` whole, or emptied for none.
  fn replace_text(&mut self, path: &str, len: u64, text: Option<&Text>) -> Result<(), Uncommitted> {
    if len > 0 {
      self.op_at(OpKind::Delete, path, (0, len, NO_SOURCE), 0);
    }
    match text {
      Some(text) => self.insert(path, text),
      None => Ok(()),
    }
  }

  /// `text`'s bytes inserted at the start of the file at `path`; nothing for an empty text. A text the revision or the
  /// records hold is copied into the post-state; one stored in the content store is named whole (A-760; goal 93, P7
  /// finding (2): the copy was the import's largest per-text copy after A-862), its bytes read into a buffer of their own
  /// before the increment is judged ([`read_named`]), which the commit makes the file.
  fn insert(&mut self, path: &str, text: &Text) -> Result<(), Uncommitted> {
    if let Some(bytes) = self.held_inline(text) {
      let src = u64::try_from(self.post.len()).map_err(|_| corrupt())?;
      let len = u64::try_from(bytes.len()).map_err(|_| corrupt())?;
      self.post.extend_from_slice(&bytes);
      if len > 0 {
        self.op_at(OpKind::Insert, path, (0, len, src), 0);
      }
      return Ok(());
    }
    if text.size == 0 {
      return Ok(());
    }
    let src = self.runs_len;
    self.runs.push(slates_merge::named::NamedRun {
      identity: slates_merge::named::Identity {
        hash: text.identity,
        len: text.size,
      },
      offset: 0,
      len: text.size,
    });
    self.runs_len = self.runs_len.checked_add(text.size).ok_or_else(corrupt)?;
    self.op_at(OpKind::Insert, path, (0, text.size, src), 0);
    self.run_ops.push(self.doc.ops.len().saturating_sub(1));
    Ok(())
  }

  /// The property list of the node at `path`: `list` held set (its identity in [`PROPS`]) or emptied (the attribute
  /// removed where the node had one, `had`); none leaves it.
  fn properties(&mut self, path: &str, list: Option<PropertyList>, had: bool) {
    match list {
      Some(PropertyList::Held { identity, .. }) => {
        let name = self.doc.paths.intern(PROPS);
        let src = u64::try_from(self.post.len()).unwrap_or(NO_SOURCE);
        let len = u64::try_from(identity.len()).unwrap_or(0);
        self.post.extend_from_slice(&identity);
        self.op_at(OpKind::SetXattr, path, (name, len, src), 0);
      }
      Some(PropertyList::Empty) if had => {
        let name = self.doc.paths.intern(PROPS);
        self.op_at(OpKind::RemoveXattr, path, (name, 0, NO_SOURCE), 0);
      }
      _ => {}
    }
  }

  /// An operation that names a path alone.
  fn op(&mut self, kind: OpKind, path: &str) {
    self.op_at(kind, path, (0, 0, NO_SOURCE), 0);
  }

  /// One operation on the green path `path`, node-exclusive, with `flags` beside it.
  fn op_at(&mut self, kind: OpKind, path: &str, (at, len, src): (u64, u64, u64), flags: u8) {
    let path = self.doc.paths.intern(path);
    self.doc.ops.push(Op {
      kind,
      flags: NODE_EXCLUSIVE | flags,
      path,
      at,
      len,
      src,
    });
  }
}
