//! A Subversion repository's records, lent from A-662's map on its owner shard (A-681; A-655 part 2b; §4.17.4 item 5
//! "HTTP", item 10 and piece 13): the [`SvnStores`] the DAV site reads a repository through (`crate::vcs_http::svn`),
//! and [`lend_in`], which the svn:// listener's connection takes its sources from (A-689), each made afresh for one
//! step from what the shard holds then, so nothing of the shard is held across a wait, as git's and Mercurial's sites
//! are lent theirs.
//!
//! **What is lent.** The repository's records (`slates_svn::migration::Repository`, from its store in the map,
//! [`super::VcsStores::subversion_records`]): the Subversion index; every revision's properties; every text and property
//! list, held once by its content identity; the lock table; and the UUID as text. The records are the read source
//! (`slates_svn::reads::Repository` and `slates_svn::mergeinfo::Contents`): a directory's entries from the index
//! (`Index::children`), a property list decoded in place, a text from an offset to its end. And the owner's instant,
//! its clock's wall time, at which a lock's expiry is judged (`lock.c` `lock_expired`).
//!
//! **Read rules.** Each principal's per-path `SvnPolicy` read rules (`crate::vcs_policy::svn_read_rules_for`) are
//! compiled into [`slates_svn::authz::PrincipalRules`] and lent via [`Lent::rules`] for HTTP WebDAV (`ServedRecords`)
//! and via `Connection::set_read_rules` for `svn://` (`crate::vcs_svn`) and `svn+ssh://` (`TunnelRecords::read_rules`),
//! failing closed to `PrincipalRules::deny_all` when no repository record is held or its policy cannot be compiled.
//! Authorized non-owner writes verify live policy on the owner shard ([`authorize_record_landing`],
//! [`authorize_work_landing`]) before passing the repository's owner principal to A-635's owner-checked log append
//! (`repository::svn_commit`).
//!
//! **The tunnel's lender** ([`TunnelRecords`], `svnserve -t` over the daemon's SSH site, A-688): the same records lent
//! as the tunnel's sources, opened with the UUID as the realm and `EXTERNAL` alone (the SSH key proved the principal,
//! whose reach the tunnel judged before opening), the session writing where it reaches, and its accepted work landed
//! through the owner's commit step (`repository::svn_commit::land_work_authorized`, A-698).
//!
//! **Not lent.** A repository whose records this shard does not hold: one of another tool, one on another shard, or
//! one whose creation's record has not been replayed. The site answers it `503`.

use std::sync::atomic::{AtomicU64, Ordering};

use slates_db::catalog::{Principal, RepositoryId};
use slates_svn::lock::{AprTime, LockEntry, UUID_BYTES};
use slates_svn::migration::WithTexts;

/// Derived: one cache-line-padded atomic epoch slot per leading byte of `RepositoryId`
/// (`u8::MAX as usize + 1 = 256` slots × 128 B = 32 KiB static BSS). Zero locks, zero heap
/// allocations, zero false sharing across stripes, and zero writes on reads (R2/R3).
const SVN_EPOCH_STRIPES: usize = (u8::MAX as usize) + 1;

/// Cache-line-padded generation counter for Subversion repository mutations (commits, imports,
/// revprop changes, lock updates, rebuilds, and store frees). Bumped with `Release` only on write
/// paths and validated with `Acquire` on read-anywhere shard caches (R2, Leap V2+V3).
#[repr(align(128))]
struct PaddedEpoch(AtomicU64);

/// Striped atomic epoch table indexed by `id.bytes[0]` (`SVN_EPOCH_STRIPES`).
static SVN_EPOCHS: [PaddedEpoch; SVN_EPOCH_STRIPES] =
  [const { PaddedEpoch(AtomicU64::new(1)) }; SVN_EPOCH_STRIPES];

/// Bumps the lock-free `Release` mutation epoch for Subversion repository `id` so read-anywhere
/// caches on every shard observe the mutation immediately (R2, Leap V2+V3).
pub(crate) fn bump_svn_epoch(id: RepositoryId) {
  let slot = usize::from(id.bytes.first().copied().unwrap_or(0));
  if let Some(counter) = SVN_EPOCHS.get(slot) {
    counter.0.fetch_add(1, Ordering::Release);
  }
}

/// Reads the current `Acquire` mutation epoch for Subversion repository `id` with zero writes on
/// the read path (R2, Leap V2+V3).
pub(crate) fn load_svn_epoch(id: RepositoryId) -> u64 {
  let slot = usize::from(id.bytes.first().copied().unwrap_or(0));
  SVN_EPOCHS
    .get(slot)
    .map_or(0, |counter| counter.0.load(Ordering::Acquire))
}

use super::svn_texts::{HeadTexts, SvnView};
use slates_vfs::clock::Clock;

use slates_svn::commit::drive::{Due, Setup, Work};
use slates_svn::dav::commit::{DavCommit, World as CommitWorld};
use slates_svn::dav::locking::HttpAnswer;
use slates_svn::serve::{Policy, Sources};

use crate::repository::svn_commit::{self, Committed};
use crate::state::ShardState;
use crate::vcs_http::svn::{Lent, SvnStores};
use crate::vcs_ssh::svn::Opening;

/// Counter: an HTTP lock verb whose new token the system's generator could not draw: its landing refused.
const TOKEN_UNDRAWN: &str = "vcs_http.svn_token_undrawn";

/// The daemon's lender (module docs): the records of the Subversion repositories this shard's map holds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ServedRecords;

impl SvnStores for ServedRecords {
  type Repository<'a> = SvnView<'a>;

  type Hold = SvnHold;

  fn fetch_quantum(&self) -> Option<u64> {
    crate::state::with_state(|state| crate::vcs_store::hg_import::quantum_of(state))
  }

  fn hold(&mut self, id: RepositoryId) -> Option<SvnHold> {
    crate::state::with_state(|state| hold_in(state, id)).flatten()
  }

  fn lend_held<T>(
    &mut self,
    hold: &SvnHold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
  ) -> Option<T> {
    crate::state::with_state(|state| lend_held_for_in(state, hold, Some(principal), step)).flatten()
  }

  fn holds(&self, id: RepositoryId) -> bool {
    crate::state::with_state(|state| served(state, id)).unwrap_or(false)
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
  ) -> Option<T> {
    crate::state::with_state(|state| lend_for_in(state, id, Some(principal), step)).flatten()
  }

  fn begin_commit(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    activity: Option<&str>,
    setup_of: impl FnOnce(String, AprTime) -> Setup,
  ) -> Option<Result<(String, Option<Due>), HttpAnswer>> {
    crate::state::with_state(|state| {
      let now = AprTime::from_wall_ns(state.clock.wall_ns());
      let now_ns = state.clock.monotonic_ns();
      let key = principal.key();
      let youngest = state.vcs_stores.subversion_records(id)?.index().youngest();
      if let Some(activity) = activity {
        state
          .vcs_stores
          .release_idle_dav_commits(now_ns, crate::vcs_http::idle_bound_ns());
        if state
          .vcs_stores
          .dav_commit_of_activity(id, &key, activity)
          .is_some()
        {
          return Some(Err(HttpAnswer {
            status: slates_http::reply::Status::METHOD_NOT_ALLOWED.code,
            headers: Vec::new(),
            body: Vec::new(),
          }));
        }
      }
      let name = state.vcs_stores.dav_transaction_name(youngest);
      // The commit's sink: in memory until the green's staged blocks take its texts (w-perf's wiring of A-716).
      let texts = Box::new(slates_svn::commit::drive::HeldTexts::new());
      let setup = setup_of(name.clone(), now);
      let begun = with_view(state, (id, None), |view| {
        let world = CommitWorld {
          index: view.records.index(),
          green: view,
          locks: view.records.locks(),
        };
        DavCommit::begin_hooked(setup, &world, texts)
      })?;
      Some(begun.map(|(mut commit, due)| {
        if let Some(activity) = activity {
          commit.set_activity(activity);
        }
        let now_ns = state.clock.monotonic_ns();
        state
          .vcs_stores
          .begin_dav_commit(id, &key, name.clone(), (commit, now_ns));
        (name, due)
      }))
    })
    .flatten()
  }

  fn transaction_of_activity(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    activity: &str,
  ) -> Option<String> {
    crate::state::with_state(|state| {
      let now_ns = state.clock.monotonic_ns();
      state
        .vcs_stores
        .release_idle_dav_commits(now_ns, crate::vcs_http::idle_bound_ns());
      state
        .vcs_stores
        .dav_commit_of_activity(id, &principal.key(), activity)
    })
    .flatten()
  }

  fn on_commit<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    name: &str,
    step: impl FnOnce(&mut DavCommit, &CommitWorld<'_, SvnView<'_>>) -> T,
  ) -> Option<Option<T>> {
    crate::state::with_state(|state| {
      let key = principal.key();
      state.vcs_stores.subversion_records(id)?;
      let now_ns = state.clock.monotonic_ns();
      let Some(mut commit) = state.vcs_stores.take_dav_commit(id, &key, (name, now_ns)) else {
        return Some(None);
      };
      // Over the view, so a text an earlier commit stored is a delta's base as the records' are.
      let stepped = with_view(state, (id, None), |view| {
        let world = CommitWorld {
          index: view.records.index(),
          green: view,
          locks: view.records.locks(),
        };
        step(&mut commit, &world)
      })?;
      // A refusal the drive answered, named in the daemon's log: the client is told Subversion's words alone.
      if let Some(refused) = commit.take_refused() {
        slates_machine::log_line!(
          "slates-server: partition {}: a Subversion HTTP commit's drive refused: {refused}",
          state.partition
        );
      }
      let now_ns = state.clock.monotonic_ns();
      state
        .vcs_stores
        .keep_dav_commit(id, &key, name, (commit, now_ns));
      Some(Some(stepped))
    })
    .flatten()
  }

  async fn fetch(
    &mut self,
    id: RepositoryId,
    wanted: slates_svn::reads::Wanted,
  ) -> Option<FetchedPiece> {
    FetchedPiece::fetch(id, wanted).await
  }

  async fn land(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    work: Work,
    texts: &dyn slates_svn::commit::drive::TextSink,
  ) -> Option<Result<Committed, svn_commit::Uncommitted>> {
    land_authorized_work(id, principal, work, texts).await
  }

  async fn lock_verb(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    path: &str,
    judge: impl FnOnce(
      &Lent<'_, SvnView<'_>>,
      &mut dyn FnMut() -> [u8; UUID_BYTES],
    ) -> (Vec<LockEntry>, HttpAnswer),
  ) -> Option<Result<HttpAnswer, svn_commit::Uncommitted>> {
    // The landing turn, held from the live policy check and judgment to the entries' landing (C2):
    // no other landing moves the lock table between them, and write access revoked during
    // `pre-lock`/`pre-unlock` returns `403` even when `entries.is_empty()` (`A-947` Round 19
    // `R18-S5`). `Turn`'s `Drop` releases the turn on every early return (`A-947` Round 20
    // `R19-N2`).
    let turn = svn_commit::landing::turn(id).await?;
    let authz =
      crate::state::with_state(|state| authorize_lock_path_in(state, id, principal, path))
        .unwrap_or(LandAuthz::Denied);
    match authz {
      LandAuthz::Allowed(_) => {}
      LandAuthz::Denied => {
        return Some(Ok(slates_svn::dav::locking::error_answer(
          slates_http::reply::Status::FORBIDDEN.code,
          true,
          crate::vcs_svn::NOT_AUTHORIZED,
          "Authorization failed",
        )));
      }
      LandAuthz::StoreMissing => return None,
    }
    let judged = crate::state::with_state(|state| {
      let undrawn = std::cell::Cell::new(false);
      let mut draw = || {
        let mut token = [0u8; UUID_BYTES];
        if aws_lc_rs::rand::fill(&mut token).is_err() {
          undrawn.set(true);
        }
        token
      };
      let judged = lend_for_in(state, id, Some(principal), |lent| judge(lent, &mut draw))?;
      if undrawn.get() {
        crate::fleet::count_refusal(TOKEN_UNDRAWN);
        return Some(Err(svn_commit::Uncommitted::NotHeld));
      }
      Some(Ok(judged))
    })
    .flatten()?;
    let (entries, answer) = match judged {
      Ok(judged) => judged,
      Err(refused) => return Some(Err(refused)),
    };
    if entries.is_empty() {
      return Some(Ok(answer));
    }
    match land_authorized_record(
      turn,
      id,
      principal,
      slates_svn::commit::record::Record::Locks(entries),
    )
    .await
    {
      RecordLanding::Landed => Some(Ok(answer)),
      RecordLanding::Denied => Some(Ok(slates_svn::dav::locking::error_answer(
        slates_http::reply::Status::FORBIDDEN.code,
        true,
        crate::vcs_svn::NOT_AUTHORIZED,
        "Authorization failed",
      ))),
      RecordLanding::StoreMissing => None,
      RecordLanding::Refused(refused) => Some(Err(refused)),
    }
  }

  async fn change_revision_property(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    change: &slates_svn::serve::RevisionPropertyChange,
  ) -> Option<Result<(), Vec<(u32, String)>>> {
    // The landing turn, held from the live post-hook authorization check and judgment to the
    // record's landing (C2; `A-947` Round 20 `R19-W2`, `R19-N2`): no other change lands in
    // between, revoked access refuses before comparing `old_value_p`, and `Turn`'s `Drop`
    // releases the turn on every early return.
    let turn = svn_commit::landing::turn(id).await?;
    let judged =
      crate::state::with_state(|state| judge_authorized_revprop_in(state, id, principal, change))
        .flatten()?;
    let properties = match judged {
      Ok(properties) => properties,
      Err(chain) => return Some(Err(chain)),
    };
    let record = slates_svn::commit::record::Record::RevisionProperties {
      revision: change.revision,
      properties,
    };
    match land_authorized_record(turn, id, principal, record).await {
      RecordLanding::Landed => Some(Ok(())),
      RecordLanding::Denied => Some(Err(vec![(
        crate::vcs_svn::NOT_AUTHORIZED,
        "Authorization failed".to_owned(),
      )])),
      RecordLanding::StoreMissing => None,
      RecordLanding::Refused(refused) => Some(Err(vec![refused.failure()])),
    }
  }
}

/// Outcome of authorizing a Subversion landing for `principal` against the live repository record
/// before passing the repository's owner principal to A-635's owner-checked log append
/// (`repository::svn_commit`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LandAuthz {
  /// Authorized; carries the repository's owner principal for A-635's append gate.
  Allowed(Principal),
  /// Policy denied `principal` (or the repository record is missing or unreadable).
  Denied,
  /// The repository's Subversion records are not held on this shard.
  StoreMissing,
}

/// Outcome of landing an authorized non-revision Subversion record (`Locks` or
/// `RevisionProperties`) under a held landing turn.
pub(crate) enum RecordLanding {
  /// Landed on the node's changeset store and committed in the register.
  Landed,
  /// Live policy denied `principal` (`E170001` / HTTP `403`).
  Denied,
  /// The repository's records are not held on this shard.
  StoreMissing,
  /// The commit step refused the record.
  Refused(svn_commit::Uncommitted),
}

/// Verifies per-path Subversion write permission for every live lock mutation in `entries`: every
/// newly set lock requires `Submit` (`deleting = false`); every removal of an unexpired lock
/// requires `Submit` (`deleting = false`), or `Delete` (`deleting = true`) ONLY when `changes`
/// actually deletes or replaces that path or an ancestor directory (`A-947` Round 17 `R16-B1`,
/// `R16-B2`). Expired locks pruned opportunistically (`locks.get_lock(path, now).is_none()`) are
/// not live user unlocks.
fn lock_entries_authorized(
  record: &slates_db::catalog::RepositoryRecord,
  locks: &slates_svn::lock::LockTable,
  now: AprTime,
  principal: &Principal,
  changes: &[slates_svn::index::ChangedPath],
  entries: &[LockEntry],
) -> bool {
  entries.iter().all(|entry| match entry {
    LockEntry::Set(lock) => {
      crate::vcs_policy::svn_path_write_allowed(record, principal, lock.path.as_bytes(), false)
        .unwrap_or(false)
    }
    LockEntry::Removed { path, .. } => {
      locks.get_lock(path, now).is_none()
        || crate::vcs_policy::svn_path_write_allowed(record, principal, path.as_bytes(), false)
          .unwrap_or(false)
        || (slates_svn::commit::drive::path_deleted_or_replaced(path, changes)
          && crate::vcs_policy::svn_path_write_allowed(record, principal, path.as_bytes(), true)
            .unwrap_or(false))
    }
  })
}

/// Authorizes landing a non-revision Subversion `record` (`Locks` or `RevisionProperties`) for
/// `principal` against the live repository record and Subversion records.
fn authorize_record_for(
  repo: &slates_db::catalog::RepositoryRecord,
  records: &slates_svn::migration::Repository,
  now: AprTime,
  principal: &Principal,
  record: &slates_svn::commit::record::Record,
) -> LandAuthz {
  if !matches!(
    crate::vcs_policy::svn_access(repo, principal),
    Ok(crate::vcs_policy::SvnAccess::Write)
  ) {
    return LandAuthz::Denied;
  }
  let permitted = match record {
    slates_svn::commit::record::Record::Locks(entries) => {
      lock_entries_authorized(repo, records.locks(), now, principal, &[], entries)
    }
    slates_svn::commit::record::Record::RevisionProperties { revision, .. } => {
      let live_read_rules = crate::vcs_policy::svn_read_rules(repo, principal);
      slates_svn::reads::revision_wholly_readable(
        records.index(),
        Some(&live_read_rules),
        *revision,
      )
      .unwrap_or(false)
    }
    _ => *principal == repo.owner,
  };
  if permitted {
    LandAuthz::Allowed(repo.owner.clone())
  } else {
    LandAuthz::Denied
  }
}

/// Authorizes a live HTTP `LOCK` / `UNLOCK` target `path` against live shard policy before
/// reading the lock table or returning early on empty lock entries (`A-947` Round 19 `R18-S5`).
fn authorize_lock_path_in(
  state: &mut ShardState,
  id: RepositoryId,
  principal: &Principal,
  path: &str,
) -> LandAuthz {
  let Some(repo) = state.db.partition().repositories().repository(id).cloned() else {
    return LandAuthz::Denied;
  };
  if !served(state, id) {
    return LandAuthz::StoreMissing;
  }
  let repo_writable = matches!(
    crate::vcs_policy::svn_access(&repo, principal),
    Ok(crate::vcs_policy::SvnAccess::Write)
  );
  let path_writable =
    crate::vcs_policy::svn_path_write_allowed(&repo, principal, path.as_bytes(), false)
      .unwrap_or(false);
  if repo_writable && path_writable {
    LandAuthz::Allowed(repo.owner)
  } else {
    LandAuthz::Denied
  }
}

/// Authorizes landing a non-revision Subversion `record` (`Locks` or `RevisionProperties`) for
/// `principal` against the live repository record on `state`.
pub(crate) fn authorize_record_in(
  state: &mut ShardState,
  id: RepositoryId,
  principal: &Principal,
  record: &slates_svn::commit::record::Record,
) -> LandAuthz {
  let Some(repo) = state.db.partition().repositories().repository(id).cloned() else {
    return LandAuthz::Denied;
  };
  if !served(state, id) {
    return LandAuthz::StoreMissing;
  }
  let now = AprTime::from_wall_ns(state.clock.wall_ns());
  let Some(records) = state.vcs_stores.subversion_records(id) else {
    return LandAuthz::StoreMissing;
  };
  authorize_record_for(&repo, records, now, principal, record)
}

/// Authorizes landing a non-revision Subversion `record` for `principal` on the owner shard.
pub(crate) fn authorize_record_landing(
  id: RepositoryId,
  principal: &Principal,
  record: &slates_svn::commit::record::Record,
) -> LandAuthz {
  crate::state::with_state(|state| authorize_record_in(state, id, principal, record))
    .unwrap_or(LandAuthz::Denied)
}

/// Authorizes landing Subversion `changes` and `lock_entries` for `principal` against the live
/// repository record, live lock table, and live `HEAD` on `state`, returning the repository's owner
/// principal for A-635's owner-checked log append when permitted (A-947 Round 11 + Round 15
/// `R14-B4`: evaluated synchronously under the landing turn with zero `.await` points before
/// append, ensuring active locks on unauthorized paths are never released).
pub(crate) fn authorize_commit_in(
  state: &mut ShardState,
  id: RepositoryId,
  principal: &Principal,
  changes: &[slates_svn::index::ChangedPath],
  lock_entries: &[LockEntry],
) -> LandAuthz {
  let Some(repo) = state.db.partition().repositories().repository(id).cloned() else {
    return LandAuthz::Denied;
  };
  if !matches!(
    crate::vcs_policy::svn_access(&repo, principal),
    Ok(crate::vcs_policy::SvnAccess::Write)
  ) {
    return LandAuthz::Denied;
  }
  let admitted = lend_in(state, id, |lent| {
    if !lock_entries_authorized(
      &repo,
      lent.locks,
      lent.now,
      principal,
      changes,
      lock_entries,
    ) {
      return false;
    }
    let head = lent.index.youngest();
    crate::vcs_policy::admit_svn_changes(
      &repo.owner,
      &repo.policy,
      principal,
      (lent.index, head),
      changes,
    )
    .is_ok()
  });
  match admitted {
    None => LandAuthz::StoreMissing,
    Some(true) => LandAuthz::Allowed(repo.owner),
    Some(false) => LandAuthz::Denied,
  }
}

/// Authorizes landing a Subversion commit `work` (changed paths and lock entries) for `principal`
/// against the live repository record, live lock table, and live `HEAD` on `state`, returning the
/// repository's owner principal for A-635's owner-checked log append when permitted.
pub(crate) fn authorize_work_in(
  state: &mut ShardState,
  id: RepositoryId,
  principal: &Principal,
  work: &Work,
) -> LandAuthz {
  authorize_commit_in(
    state,
    id,
    principal,
    &work.record.changes,
    &work.lock_entries,
  )
}

/// Authorizes landing a Subversion commit `work` for `principal` on the owner shard.
pub(crate) fn authorize_work_landing(
  id: RepositoryId,
  principal: &Principal,
  work: &Work,
) -> LandAuthz {
  crate::state::with_state(|state| authorize_work_in(state, id, principal, work))
    .unwrap_or(LandAuthz::Denied)
}

/// Outcome of authorizing and computing the updated revision property map under a landing turn.
type JudgedRevProps = Result<std::collections::BTreeMap<Vec<u8>, Vec<u8>>, Vec<(u32, String)>>;

/// Verifies live repository write access and whole-revision readability under the held landing
/// turn BEFORE judging `change` against stored revprops, preventing post-hook revocation equality
/// oracles on `old_value_p` (`A-947` Round 20 `R19-W2`).
fn judge_authorized_revprop_in(
  state: &mut ShardState,
  id: RepositoryId,
  principal: &Principal,
  change: &slates_svn::serve::RevisionPropertyChange,
) -> Option<JudgedRevProps> {
  let Some(repo) = state.db.partition().repositories().repository(id).cloned() else {
    return Some(Err(vec![(
      crate::vcs_svn::NOT_AUTHORIZED,
      "Authorization failed".to_owned(),
    )]));
  };
  if !served(state, id) {
    return None;
  }
  if !matches!(
    crate::vcs_policy::svn_access(&repo, principal),
    Ok(crate::vcs_policy::SvnAccess::Write)
  ) {
    return Some(Err(vec![(
      crate::vcs_svn::NOT_AUTHORIZED,
      "Authorization failed".to_owned(),
    )]));
  }
  let read_rules = crate::vcs_policy::svn_read_rules(&repo, principal);
  lend_for_in(
    state,
    id,
    Some(principal),
    |lent| match slates_svn::reads::revision_wholly_readable(
      lent.index,
      Some(&read_rules),
      change.revision,
    ) {
      Ok(true) => slates_svn::serve::changed_properties(lent.index, lent.repository, change),
      Ok(false) => Err(vec![(
        crate::vcs_svn::AUTHZ_UNREADABLE,
        format!(
          "Write denied:  not authorized to read all of revision {}",
          change.revision
        ),
      )]),
      Err(failure) => Err(vec![failure]),
    },
  )
}

/// Authorizes `work` for `principal` against the live repository record and live `HEAD`
/// (re-verified synchronously under the landing turn right before A-635's owner-checked log append)
/// while attributing intake usage to `principal`.
async fn land_authorized_work(
  id: RepositoryId,
  principal: &Principal,
  work: Work,
  texts: &dyn slates_svn::commit::drive::TextSink,
) -> Option<Result<Committed, svn_commit::Uncommitted>> {
  let landed = svn_commit::land_work_authorized((principal, id), work, texts).await;
  if matches!(landed, Some(Ok(_))) {
    bump_svn_epoch(id);
  }
  landed
}

/// Authorizes `record` for `principal` against the live repository record and lands it under
/// `turn` (re-verified synchronously inside the landing turn right before A-635's owner-checked
/// log append). `turn`'s `Drop` releases it on denial or missing store (`A-947` Round 20
/// `R19-N2`).
pub(crate) async fn land_authorized_record(
  turn: svn_commit::landing::Turn,
  id: RepositoryId,
  principal: &Principal,
  record: slates_svn::commit::record::Record,
) -> RecordLanding {
  match authorize_record_landing(id, principal, &record) {
    LandAuthz::Allowed(_) => {}
    LandAuthz::Denied => return RecordLanding::Denied,
    LandAuthz::StoreMissing => return RecordLanding::StoreMissing,
  }
  match svn_commit::land_record_authorized(turn, (principal, id), record).await {
    None => RecordLanding::StoreMissing,
    Some(Ok(())) => {
      bump_svn_epoch(id);
      RecordLanding::Landed
    }
    Some(Err(svn_commit::Uncommitted::Forbidden)) => RecordLanding::Denied,
    Some(Err(refused)) => RecordLanding::Refused(refused),
  }
}

/// Whether repository `id`'s records are here to serve: held, and no import under way (C2 stage C: an import's batch
/// advances the records ahead of the register, so a session never reads a revision the register has not committed),
/// as a Mercurial store is not lent while it imports (`hg_view`).
fn served(state: &ShardState, id: RepositoryId) -> bool {
  state.vcs_stores.subversion_records(id).is_some() && !state.vcs_stores.importing(id)
}

/// Runs `step` over repository `id`'s records in `state` as they stand, with the owner's instant (module docs); none
/// when `state` holds none or an import is under way ([`served`]).
pub(crate) fn lend_in<T>(
  state: &mut ShardState,
  id: RepositoryId,
  step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  lend_for_in(state, id, None, step)
}

/// Runs `step` over repository `id`'s records in `state` for `principal` (populating compiled
/// per-path [`slates_svn::authz::PrincipalRules`] when `Some`, failing closed to `deny_all` if the
/// repository record is missing or damaged); none when `state` holds none or an import is under way.
pub(crate) fn lend_for_in<T>(
  state: &mut ShardState,
  id: RepositoryId,
  principal: Option<&Principal>,
  step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  if !served(state, id) {
    return None;
  }
  let now = AprTime::from_wall_ns(state.clock.wall_ns());
  let rules = principal.map(|principal| {
    let record = state.db.partition().repositories().repository(id);
    crate::vcs_policy::svn_read_rules_for(record, principal)
  });
  with_view(state, (id, None), |view| {
    lent_of(view, now, rules.as_ref(), step)
  })
  .flatten()
}

/// Runs `step` over the view a session reads of repository `id`'s records (its own, or the generation `held` a fetch
/// holds): the records, their texts read through the green, then the content store, then the records themselves
/// (`super::svn_texts::HeadTexts`; main's ruling (B)). The content store's chunks are lent for the step (A-727's lend), so
/// a text a commit stored reads from them. None where the records are not here.
pub(crate) fn with_view<T>(
  state: &mut ShardState,
  (id, held): (RepositoryId, Option<u64>),
  step: impl FnOnce(&SvnView<'_>) -> T,
) -> Option<T> {
  let green = crate::repository::svn_commit::green_of(state, id).ok();
  crate::vcs_store::lent_state(state, |state| {
    let records = match held {
      Some(generation) => super::held_svn_records(&state.vcs_stores, id, generation)?,
      None => state.vcs_stores.subversion_records(id)?,
    };
    let engine = green.and_then(|green| state.greens.get(&green));
    // Every reader of a view can wait for a stored text's piece read through the node's store (C2 stage B part 2).
    let texts = HeadTexts {
      green: engine.as_deref(),
      store: state.vcs_stores.content(),
      records,
      pieces: Some(&state.vcs_stores.svn_pieces),
    };
    let view = WithTexts {
      records,
      texts: &texts,
    };
    Some(step(&view))
  })
}

/// A fetch's hold on the generation of a Subversion repository's records it began on (A-749, §4.17.1 "A fetch's answer"
/// rule 4, `super::hold_svn`): every slice of its answer reads those records, whatever rebuilds or removes the store
/// meanwhile. Given back by its drop, on the shard that holds the store.
#[derive(Debug)]
pub(crate) struct SvnHold {
  /// The repository.
  id: RepositoryId,
  /// The generation held, until it is given back.
  generation: Option<u64>,
}

impl SvnHold {
  /// Gives the hold back on `state`, for a caller that holds the shard's state (the tests), which its drop cannot reach.
  #[cfg(test)]
  pub(crate) fn give_back(mut self, state: &mut ShardState) {
    if let Some(generation) = self.generation.take() {
      super::release_svn_hold(state, generation);
    }
  }
}

impl Drop for SvnHold {
  fn drop(&mut self) {
    if let Some(generation) = self.generation.take() {
      crate::state::with_state(|state| super::release_svn_hold(state, generation))
        .unwrap_or_default();
    }
  }
}

/// A text piece one reader fetched through the node's changeset store (C2 stage B part 2; `svn_texts::fetch_piece`),
/// held while that reader reads on in it: given back when the reader waits for another piece or its read ends, or by
/// its drop, on the shard whose pieces hold it, so a reader dropped mid-read leaks nothing. One a reader, the bound
/// `svn_texts::Pieces` counts. A reader's call reads a quantum of the drive's steps, each at most
/// `slates_svn::report::drive::STEP_WORK` bytes, so a piece given back after one call was fetched again at the next
/// (goal 93: svnsync over svn:// at 255.2 ms a revision against 135 ms).
#[derive(Debug)]
pub(crate) struct FetchedPiece {
  /// The piece, until it is given back.
  wanted: Option<slates_svn::reads::Wanted>,
}

impl FetchedPiece {
  /// Fetches the piece `wanted` of repository `id` through the node's store for one reader, held until its drop; none
  /// where the store could not give it.
  pub(crate) async fn fetch(id: RepositoryId, wanted: slates_svn::reads::Wanted) -> Option<Self> {
    // Made only once fetched: its drop gives back the hold the fetch took, so one made for a failed fetch would give
    // back another reader's.
    if super::svn_texts::fetch_piece(id, wanted).await {
      Some(Self {
        wanted: Some(wanted),
      })
    } else {
      None
    }
  }
}

impl Drop for FetchedPiece {
  fn drop(&mut self) {
    if let Some(wanted) = self.wanted.take() {
      crate::state::with_state(|state| super::svn_texts::let_go(state, wanted)).unwrap_or_default();
    }
  }
}

/// Counter: a text delta's base a commit's drive waited for ([`Due::Text`]) that its edge brought back whole from the
/// node's store, its landed windows let go (A-760 (b) 4d): the Linux svn matrix's commit-edit, refused `Corrupt` before.
/// Format: a counter name in the daemon's status report.
pub(crate) const BASES_BROUGHT: &str = "vcs_svn.commit.bases_brought";

/// Counter: a commit drive's waits for a base ([`Due::Text`]), brought back or refused: one round a base, so an edit
/// across many files pays a round each. Format: a counter name in the daemon's status report.
pub(crate) const BASE_WAITS: &str = "vcs_svn.commit.base_waits";

/// Counter: the nanoseconds commit drives waited for their bases to be brought back. Format: a counter name in the
/// daemon's status report.
pub(crate) const BASE_WAIT_NS: &str = "vcs_svn.commit.base_wait_ns";

/// Format: `SVN_ERR_FS_GENERAL`, the filesystem category's start (`svn_error_codes.h`): a base past the shard's room,
/// as the commit step answers its room (`repository::svn_commit`'s `Budget`).
const SVN_ERR_FS_GENERAL: u32 = 160_000;

/// Format: `SVN_ERR_FS_CORRUPT`, the filesystem category's start plus 4 (`svn_error_codes.h`): a base the node's store
/// could not give whole.
const SVN_ERR_FS_CORRUPT: u32 = 160_004;

/// The text delta bases one commit's drive waited for ([`Due::Text`]) and its edge brought back whole into the content
/// store, one hold each, charged to the shard's content budget: held for the commit's life, since every later chunk of
/// the delta reads its base again, and given back when the commit ends, or by its drop, on the shard that holds them, so
/// a connection dropped mid-commit leaks nothing (as [`FetchedPiece`] is). One commit's bases at most.
#[derive(Debug, Default)]
pub(crate) struct BroughtBases {
  /// The texts brought back, one hold each.
  texts: Vec<[u8; 32]>,
}

impl BroughtBases {
  /// Brings base `identity` of repository `id` back whole for a drive that waits for it: `Ok` to resume it, or the
  /// errors it is refused with, naming the text: past the shard's room (the room's refusal, nothing brought), or one the
  /// records name no length of or the node's store could not give whole. Counted, with the wait's time.
  pub(crate) async fn bring(
    &mut self,
    id: RepositoryId,
    identity: [u8; 32],
  ) -> Result<(), Vec<(u32, String)>> {
    let began = slates_rt::futures::now_ns();
    let named = hex_of(&identity);
    let sized = crate::state::with_state(|state| {
      state.count(BASE_WAITS, 1);
      let len = state
        .vcs_stores
        .subversion_records(id)
        .and_then(|records| records.stored_len(&identity))?;
      Some((len, state.store.admittable()))
    })
    .flatten();
    let answer = match sized {
      None => Err(vec![(
        SVN_ERR_FS_CORRUPT,
        format!("The text {named} a delta is based on is not stored in the repository"),
      )]),
      Some((len, available)) if len > available => Err(vec![(
        SVN_ERR_FS_GENERAL,
        format!(
          "No room for the commit: the text {named} a delta is based on is {len} bytes, {available} bytes available"
        ),
      )]),
      Some((len, _)) => {
        if super::svn_texts::bring_whole(id, identity, len).await {
          self.texts.push(identity);
          Ok(())
        } else {
          Err(vec![(
            SVN_ERR_FS_CORRUPT,
            format!(
              "The text {named} a delta is based on could not be brought back from the node's store"
            ),
          )])
        }
      }
    };
    let waited = slates_rt::futures::now_ns().saturating_sub(began);
    let brought = u64::from(answer.is_ok());
    let _ = crate::state::with_state(|state| {
      state.count(BASES_BROUGHT, brought);
      state.count(BASE_WAIT_NS, waited);
    });
    answer
  }

  /// Gives back every base brought: the commit ended.
  pub(crate) fn give_back(&mut self) {
    if self.texts.is_empty() {
      return;
    }
    let texts = std::mem::take(&mut self.texts);
    let _ = crate::state::with_state(|state| {
      crate::vcs_store::name_holds::give_back_brought(state, &texts);
    });
  }
}

impl Drop for BroughtBases {
  fn drop(&mut self) {
    self.give_back();
  }
}

/// A text's identity in hex, as a refusal names it.
fn hex_of(identity: &[u8; 32]) -> String {
  identity.iter().fold(
    String::with_capacity(identity.len().saturating_mul(2)),
    |mut out, byte| {
      use core::fmt::Write as _;
      let _ = write!(out, "{byte:02x}");
      out
    },
  )
}

/// Holds repository `id`'s records as `state` holds them now ([`SvnHold`]); none when they are not lent here or an import
/// is under way ([`served`]).
pub(crate) fn hold_in(state: &mut ShardState, id: RepositoryId) -> Option<SvnHold> {
  if !served(state, id) {
    return None;
  }
  let generation = super::hold_svn(&mut state.vcs_stores, id)?;
  Some(SvnHold {
    id,
    generation: Some(generation),
  })
}

/// Runs `step` over the records `hold` holds, as [`lend_in`] lends a repository's own; none when they are gone.
pub(crate) fn lend_held_in<T>(
  state: &mut ShardState,
  hold: &SvnHold,
  step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  lend_held_for_in(state, hold, None, step)
}

/// Runs `step` over the records `hold` holds for `principal` (populating per-path read rules when
/// `Some`); none when they are gone.
pub(crate) fn lend_held_for_in<T>(
  state: &mut ShardState,
  hold: &SvnHold,
  principal: Option<&Principal>,
  step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  let now = AprTime::from_wall_ns(state.clock.wall_ns());
  let generation = hold.generation?;
  let rules = principal.map(|principal| {
    let record = state.db.partition().repositories().repository(hold.id);
    crate::vcs_policy::svn_read_rules_for(record, principal)
  });
  with_view(state, (hold.id, Some(generation)), |view| {
    lent_of(view, now, rules.as_ref(), step)
  })
  .flatten()
}

/// Runs `step` over `view` lent at `now` with compiled per-path read `rules`.
fn lent_of<T>(
  view: &SvnView<'_>,
  now: AprTime,
  rules: Option<&slates_svn::authz::PrincipalRules>,
  step: impl FnOnce(&Lent<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  let records = view.records;
  let uuid = records.uuid();
  // A record's UUID is RFC 4122's text, ASCII alone (`Uuid::parse`), so it always reads as UTF-8.
  let uuid = std::str::from_utf8(uuid.as_bytes()).ok()?;
  Some(step(&Lent {
    index: records.index(),
    repository: view,
    uuid,
    locks: records.locks(),
    rules,
    now,
  }))
}

/// The `svn+ssh://` tunnel's lender (module docs, "The tunnel's lender"): the records of the Subversion repositories
/// this shard's map holds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TunnelRecords;

/// Derives `svn+ssh://` session access (`Write`/`Read`/`None`) for `principal` on `record` using
/// the same policy check as `svn://` (`crate::vcs_svn::access_for_record`), failing closed to
/// `Access::None` when no repository record is held.
pub(crate) fn tunnel_access(
  record: Option<&slates_db::catalog::RepositoryRecord>,
  principal: &Principal,
) -> slates_svn::authz::Access {
  record.map_or(slates_svn::authz::Access::None, |record| {
    crate::vcs_svn::access_for_record(record, principal)
  })
}

impl TunnelRecords {
  /// Lends repository `id`'s tunnel sources with session access computed by `access_of`.
  fn lend_with_access<T>(
    id: RepositoryId,
    texts: &dyn slates_svn::commit::drive::TextSink,
    access_of: impl FnOnce(Option<&slates_db::catalog::RepositoryRecord>) -> slates_svn::authz::Access,
    step: impl FnOnce(&Sources<'_, SvnView<'_>>) -> T,
  ) -> Option<T> {
    crate::state::with_state(|state| {
      let (name, authenticated) = {
        let record = state.db.partition().repositories().repository(id);
        let name = record.map(|record| record.name.clone()).unwrap_or_default();
        (name, access_of(record))
      };
      lend_in(state, id, |lent| {
        step(&Sources {
          index: lent.index,
          repository: lent.repository,
          locks: lent.locks,
          now: lent.now,
          policy: Policy {
            anonymous: slates_svn::authz::Access::None,
            authenticated,
            authz: None,
            filesystem: &name,
          },
          texts,
        })
      })
    })
    .flatten()
  }
}

/// Whether a repository keeps mergeinfo, which `repos-info` announces: every one does, as an FSFS repository of a
/// format that records mergeinfo announces it (`svn_repos_has_capability`).
const MERGEINFO_KEPT: bool = true;

impl crate::vcs_ssh::svn::SvnStores for TunnelRecords {
  type Green<'a> = SvnView<'a>;

  fn hook_views(&self) -> super::svn_presenter::HookViews {
    crate::state::with_state(|state| state.hook_views.clone()).unwrap_or_default()
  }

  fn holds(&self, id: RepositoryId) -> bool {
    crate::state::with_state(|state| served(state, id)).unwrap_or(false)
  }

  fn unrecovered(&self, id: RepositoryId) -> bool {
    crate::state::with_state(|state| state.vcs_stores.unrecovered(id).is_some()).unwrap_or(false)
  }

  fn opening<T>(&mut self, id: RepositoryId, step: impl FnOnce(&Opening<'_>) -> T) -> Option<T> {
    crate::state::with_state(|state| {
      lend_in(state, id, |lent| {
        step(&Opening {
          uuid: lent.uuid.as_bytes(),
          realm: lent.uuid.as_bytes(),
          mergeinfo: MERGEINFO_KEPT,
          anonymous: false,
          authenticated: true,
          cram_md5: false,
        })
      })
    })
    .flatten()
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    texts: &dyn slates_svn::commit::drive::TextSink,
    step: impl FnOnce(&Sources<'_, SvnView<'_>>) -> T,
  ) -> Option<T> {
    Self::lend_with_access(id, texts, |_| slates_svn::authz::Access::None, step)
  }

  fn lend_for<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    texts: &dyn slates_svn::commit::drive::TextSink,
    step: impl FnOnce(&Sources<'_, SvnView<'_>>) -> T,
  ) -> Option<T> {
    Self::lend_with_access(id, texts, |record| tunnel_access(record, principal), step)
  }

  fn read_rules(
    &self,
    id: RepositoryId,
    principal: &Principal,
  ) -> Option<slates_svn::authz::PrincipalRules> {
    Some(
      crate::state::with_state(|state| {
        let record = state.db.partition().repositories().repository(id);
        crate::vcs_policy::svn_read_rules_for(record, principal)
      })
      .unwrap_or_else(slates_svn::authz::PrincipalRules::deny_all),
    )
  }

  fn commit_rules(
    &self,
    id: RepositoryId,
    principal: &Principal,
  ) -> Option<slates_svn::commit::drive::CommitRules> {
    Some(
      crate::state::with_state(|state| {
        let record = state.db.partition().repositories().repository(id);
        crate::vcs_policy::svn_commit_rules_for(record, principal)
      })
      .unwrap_or_else(slates_svn::commit::drive::CommitRules::deny_all),
    )
  }

  async fn commit(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    work: Work,
    texts: &dyn slates_svn::commit::drive::TextSink,
  ) -> Option<Result<Committed, svn_commit::Uncommitted>> {
    land_authorized_work(id, principal, work, texts).await
  }

  type Turn = svn_commit::landing::Turn;

  async fn fetch(
    &mut self,
    id: RepositoryId,
    wanted: slates_svn::reads::Wanted,
  ) -> Option<FetchedPiece> {
    FetchedPiece::fetch(id, wanted).await
  }

  async fn locate(&mut self, found: &slates_svn::find::Found) -> Option<crate::vcs_svn::Location> {
    Some(crate::vcs_svn::locate(found).await)
  }

  async fn turn(&mut self, id: RepositoryId) -> Option<Self::Turn> {
    svn_commit::landing::turn(id).await
  }

  async fn land_record(
    &mut self,
    turn: Self::Turn,
    id: RepositoryId,
    principal: &Principal,
    record: slates_svn::commit::record::Record,
  ) -> Option<Result<(), svn_commit::Uncommitted>> {
    match land_authorized_record(turn, id, principal, record).await {
      RecordLanding::Landed => Some(Ok(())),
      RecordLanding::Denied => Some(Err(svn_commit::Uncommitted::Forbidden)),
      RecordLanding::StoreMissing => None,
      RecordLanding::Refused(refused) => Some(Err(refused)),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

  use slates_db::catalog::{
    ObjectFormat, PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, Principal,
    RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
  };
  use slates_svn::commit::record::Record;
  use slates_svn::commit::revision::Revision as RevisionToCommit;
  use slates_svn::dump::Uuid;
  use slates_svn::index::{Action, ChangedPath, CopySource, NodeKind, RevisionRecord, Text};
  use slates_svn::lock::AprTime;
  use slates_svn::migration::{Repository as SvnRecords, Room};

  use super::{LandAuthz, authorize_record_for};
  use crate::repository::svn_commit::Uncommitted;

  /// Shape: scratch room for small pure-RAM Subversion test repositories.
  const TEST_ROOM: Room = Room {
    entries: 1 << 12,
    bytes: 1 << 16,
  };
  /// Shape: test repository owner uid.
  const OWNER_UID: u32 = 1000;
  /// Shape: test non-owner principal uid.
  const STRANGER_UID: u32 = 2000;

  fn svn_rule(pattern: &str, right: PolicyRight, effect: PolicyEffect) -> PolicyRule {
    PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    }
  }

  fn add_change(
    path: &str,
    kind: NodeKind,
    bytes: Option<&[u8]>,
    copy_from: Option<CopySource>,
  ) -> ChangedPath {
    ChangedPath {
      path: path.to_owned(),
      action: Action::Add,
      kind,
      copy_from,
      text: bytes.map(|body| Text {
        identity: *blake3::hash(body).as_bytes(),
        md5: [0; 16],
        sha1: [0; 20],
        size: u64::try_from(body.len()).expect("test body fits u64"),
      }),
      properties: None,
      mergeinfo_modified: false,
    }
  }

  fn seeded_records() -> SvnRecords {
    let uuid = Uuid::parse(b"00000000-0000-4000-8000-00000000a947").expect("test uuid");
    let mut records =
      SvnRecords::new(uuid, b"2026-12-02T00:00:00.000000Z", TEST_ROOM).expect("init svn records");
    let secret = b"top-secret\n";
    let public = b"public-ok\n";
    let mut r1 = RevisionToCommit {
      head: 0,
      record: RevisionRecord {
        transaction: "0-1".to_owned(),
        changes: vec![
          add_change("/secret", NodeKind::Directory, None, None),
          add_change("/secret/file.txt", NodeKind::File, Some(secret), None),
        ],
      },
      properties: BTreeMap::from([(b"svn:log".to_vec(), b"r1 secret".to_vec())]),
      contents: BTreeMap::from([(*blake3::hash(secret).as_bytes(), secret.to_vec())]),
      stored: BTreeMap::new(),
      lock_entries: Vec::new(),
    };
    let _ = records.take_texts(&mut r1);
    assert_eq!(records.commit(r1), Ok(1));

    let mut r2 = RevisionToCommit {
      head: 1,
      record: RevisionRecord {
        transaction: "1-2".to_owned(),
        changes: vec![
          add_change("/public", NodeKind::Directory, None, None),
          add_change("/public/ok.txt", NodeKind::File, Some(public), None),
        ],
      },
      properties: BTreeMap::from([(b"svn:log".to_vec(), b"r2 public".to_vec())]),
      contents: BTreeMap::from([(*blake3::hash(public).as_bytes(), public.to_vec())]),
      stored: BTreeMap::new(),
      lock_entries: Vec::new(),
    };
    let _ = records.take_texts(&mut r2);
    assert_eq!(records.commit(r2), Ok(2));

    let mut r3 = RevisionToCommit {
      head: 2,
      record: RevisionRecord {
        transaction: "2-3".to_owned(),
        changes: vec![add_change(
          "/public/copied.txt",
          NodeKind::File,
          Some(secret),
          Some(CopySource {
            path: "/secret/file.txt".to_owned(),
            revision: 1,
          }),
        )],
      },
      properties: BTreeMap::from([(b"svn:log".to_vec(), b"r3 copy from secret".to_vec())]),
      contents: BTreeMap::new(),
      stored: BTreeMap::new(),
      lock_entries: Vec::new(),
    };
    let _ = records.take_texts(&mut r3);
    assert_eq!(records.commit(r3), Ok(3));
    records
  }

  fn principal(uid: u32) -> Principal {
    Principal::Uid {
      host: slates_db::HostId(1),
      uid,
    }
  }

  fn repo_with_rules(rules: Vec<PolicyRule>) -> RepositoryRecord {
    RepositoryRecord {
      id: RepositoryId { bytes: [1; 16] },
      name: "team".to_owned(),
      tool: VcsTool::Subversion,
      format: ObjectFormat::Revisions,
      default_branch: Some("trunk".to_owned()),
      owner: principal(OWNER_UID),
      policy: RepositoryPolicy {
        rules,
        ..RepositoryPolicy::default()
      },
      index_bits: 0,
    }
  }

  fn revprop_record(revision: u64) -> Record {
    Record::RevisionProperties {
      revision,
      properties: BTreeMap::from([(b"svn:log".to_vec(), b"edited".to_vec())]),
    }
  }

  /// Round-10 Item 4 (live `revision_wholly_readable` re-verification on `Record::RevisionProperties`):
  /// Do authorize a revprop change while `principal` has full `Read + Submit /`, then narrow read
  /// rules mid-hook with `Deny Read /secret` while retaining `SvnAccess::Write` via `/public`.
  /// Expect: `svn_access` remains `Write`, revprop landings for r1 (touches `/secret`) and r3
  /// (copies from `/secret/file.txt@1`) return `LandAuthz::Denied` (which maps to
  /// `Uncommitted::Forbidden` -> `E170001`), while r2 (touches only `/public`) stays `Allowed`.
  #[test]
  fn round10_item4_mid_hook_read_narrowing_refuses_revprop_landing() {
    let records = seeded_records();
    let stranger = principal(STRANGER_UID);
    let owner = principal(OWNER_UID);
    let initial_rules = vec![
      svn_rule("/", PolicyRight::Read, PolicyEffect::Allow),
      svn_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    ];
    let repo_before = repo_with_rules(initial_rules.clone());
    assert_eq!(
      authorize_record_for(
        &repo_before,
        &records,
        AprTime(0),
        &stranger,
        &revprop_record(1)
      ),
      LandAuthz::Allowed(owner.clone())
    );

    let mut narrowed_rules = initial_rules;
    narrowed_rules.push(svn_rule("/secret", PolicyRight::Read, PolicyEffect::Deny));
    let repo_after = repo_with_rules(narrowed_rules);
    assert_eq!(
      crate::vcs_policy::svn_access(&repo_after, &stranger),
      Ok(crate::vcs_policy::SvnAccess::Write),
      "principal retains repository-wide Write via /public"
    );
    assert_eq!(
      authorize_record_for(
        &repo_after,
        &records,
        AprTime(0),
        &stranger,
        &revprop_record(1)
      ),
      LandAuthz::Denied,
      "r1 touches /secret so revprop landing must be denied"
    );
    assert_eq!(
      authorize_record_for(
        &repo_after,
        &records,
        AprTime(0),
        &stranger,
        &revprop_record(3)
      ),
      LandAuthz::Denied,
      "r3 copies from /secret so revprop landing must be denied"
    );
    assert_eq!(
      authorize_record_for(
        &repo_after,
        &records,
        AprTime(0),
        &stranger,
        &revprop_record(2)
      ),
      LandAuthz::Allowed(owner),
      "r2 touches only /public so revprop landing stays allowed"
    );
    assert_eq!(
      Uncommitted::Forbidden.failure(),
      (
        crate::vcs_svn::NOT_AUTHORIZED,
        "Authorization failed".to_owned()
      )
    );
  }
}
