//! A-652 part 3's export tests (§4.17.4 piece 6; §4.15): a range of a repository's revisions written into a new volume
//! as `svnadmin dump` wrote it, in format 2 and format 3, through the verb on a running shard and through the job's two
//! walks; a second walk that differs from the first refused, nothing kept; and each refusal by kind before anything is
//! made.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use slates_db::catalog::{Principal, RepositoryId, VolumeId as DbVolumeId};
use slates_ipc::protocol::{DUMP_FILE, ObjectFormat, Refusal, ReplyBody, VcsTool};
use slates_svn::commit::record::Record;
use slates_svn::dump::Format;
use slates_wire::request::RequestId;

use super::{ExportJob, WALKS_DIFFERED, export_dump};
use crate::merge_service::ReplyRoute;
use crate::repository::svn_commit::tests::{on, stored};
use crate::state::ShardState;
use crate::vcs_store::svn_import::tests::{
  FULL, FULL_LAST, PART1, PART2, imported, owner, subversion,
};

/// Shape: the first revision of `part2.dump` (`make-fixtures.sh` dumps `--incremental -r 4:13` into it).
const PART2_FIRST: u64 = 4;

/// Shape: the origin the tests' requests come from, any number.
const ORIGIN: u64 = 7;

/// Shape: a client slot no client holds, so a reply sent to it is counted undeliverable rather than written.
const NO_CLIENT: u32 = 4096;

/// Shape: how long a test waits for the shard's task to publish an export: far past a debug build's export of the
/// vectors (milliseconds), so only a task that never ends reaches it.
const TASK_WAIT: Duration = Duration::from_secs(60);

/// Shape: how many slices a test lets a walk take before it gives up: far past the vectors' revisions.
const SLICE_LIMIT: usize = 1 << 16;

/// Another principal than the repository's owner.
fn stranger() -> Principal {
  Principal::Uid {
    host: slates_db::HostId(0),
    uid: 4321,
  }
}

/// A Subversion repository `name` holding `full.dump`'s history, imported in its two parts: its id and its green.
async fn holding_the_full_history(name: &str) -> (RepositoryId, DbVolumeId) {
  let (id, green) = subversion(name).await;
  for part in [PART1, PART2] {
    let (loaded, _) = imported(id, part).await;
    assert!(loaded.is_ok(), "{loaded:?}");
  }
  (id, green)
}

/// The request `request` as the verb runner leaves it before a verb, its reply routed to a slot no client holds.
fn routed(state: &mut ShardState, request: u64) {
  state.current_request = Some((ORIGIN, RequestId::from_word(request)));
  state.reply_route = Some(ReplyRoute {
    shard: state.shard,
    client_index: NO_CLIENT,
    request,
    through_work: false,
  });
}

/// Asks for revisions `range` of repository `name` as `principal`, in format 3 when `deltas`, into a volume `volume`:
/// the reply, and whether it was deferred to the export's task (taken, as the verb runner takes it).
fn ask(
  state: &mut ShardState,
  (principal, name): (&Principal, &str),
  (range, deltas): ((u64, u64), bool),
  volume: &str,
) -> (ReplyBody, bool) {
  let reply = export_dump(state, principal, (name, range, deltas), volume.to_owned());
  (reply, std::mem::take(&mut state.acceptance_deferred))
}

/// The dump file the volume named `name` holds, once that volume is published.
fn dump_of(state: &ShardState, name: &str) -> Option<Vec<u8>> {
  let id = state.db.partition().volume_by_name(name)?.id;
  let handle = state.by_id.get(&id).copied()?;
  let slot = state.volumes.get(handle).ok()?;
  let root = slot.volume.root_inode(&state.store).ok()?;
  let file = slot
    .volume
    .lookup_no(&state.store, root, DUMP_FILE)
    .ok()?
    .inode;
  let mut bytes = Vec::new();
  let mut buffer = vec![0u8; 1 << 16];
  loop {
    let offset = u64::try_from(bytes.len()).ok()?;
    let read = slot
      .volume
      .read(&state.store, file, offset, &mut buffer)
      .ok()?;
    if read == 0 {
      return Some(bytes);
    }
    bytes.extend_from_slice(buffer.get(..read)?);
  }
}

/// A-652 part 3 (export(import(D)) = D through the verb, §4.17.4 piece 6's gate). Do: on a running shard, import
/// `part1.dump` and `part2.dump`, then ask for revisions 0 to 13 in format 2 into one volume and revisions 4 to 13 in
/// format 3 into another, under two requests. Expect: both held (acknowledged and deferred); then within the wait both
/// volumes published, the first's dump file `full.dump` byte for byte (`svnadmin dump`) and the second's `part2.dump`
/// byte for byte (`svnadmin dump --deltas --incremental -r 4:13`). The two run side by side, each into a volume of its
/// own: red when both took one fresh id at their walks' end, the second refused `AlreadyExists` at its record.
#[test]
fn t_a652_a_range_exports_into_a_new_volume_as_svnadmin_dump_wrote_it() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::run_on_first(
    &daemon,
    || async move {
      holding_the_full_history("svn").await;
    },
    TASK_WAIT,
  );
  let asked = crate::daemon::observe_first(&daemon, |state| {
    routed(state, 1);
    let whole = ask(state, (&owner(), "svn"), ((0, FULL_LAST), false), "whole");
    routed(state, 2);
    let part = ask(
      state,
      (&owner(), "svn"),
      ((PART2_FIRST, FULL_LAST), true),
      "part",
    );
    [whole, part]
  });
  let held = (ReplyBody::Acknowledged, true);
  assert_eq!(asked, [held.clone(), held]);
  let began = Instant::now();
  let made = loop {
    let made = crate::daemon::observe_first(&daemon, |state| {
      [dump_of(state, "whole"), dump_of(state, "part")]
    });
    if made.iter().all(Option::is_some) || began.elapsed() > TASK_WAIT {
      break made;
    }
  };
  let counted = crate::daemon::observe_first(&daemon, counters);
  daemon.stop();
  let [whole, part] = made;
  let lengths = (
    whole.as_ref().map(Vec::len),
    part.as_ref().map(Vec::len),
    FULL.len(),
    PART2.len(),
    began.elapsed(),
  );
  assert!(
    whole.as_deref() == Some(FULL),
    "full.dump; {lengths:?}; {counted:?}"
  );
  assert!(
    part.as_deref() == Some(PART2),
    "part2.dump; {lengths:?}; {counted:?}"
  );
}

/// C2 stage B part 2 (the export reads a text RAM does not hold through the node's changeset store, R6). Do: on a
/// daemon whose repository `stored` has a revision 1 adding `/trunk/a.bin`, every hold RAM has on its text let go
/// (`crate::test_store::a_text_only_the_store_holds`), ask for revisions 0 to 1 in each format, each into a volume of
/// its own. Expect both held, then within the wait both published, format 2's dump file carrying the text whole and
/// format 3's its first and last KiB (its svndiff windows: noise, which none compresses), read through
/// the store a piece at a time (`vcs_store.svn_texts.piece_fetched` at least once), every fetched piece let go after.
/// Before, the export's first read of the text refused it `Corrupt`, and nothing was published.
#[test]
fn an_export_reads_a_text_ram_does_not_hold_through_the_store() {
  let bytes = crate::test_store::noise(200 << 10);
  let (_store, daemon, _) =
    crate::test_store::a_text_only_the_store_holds(&owner(), "stored", &bytes);
  let asked = crate::daemon::observe_first(&daemon, |state| {
    routed(state, 1);
    let two = ask(state, (&owner(), "stored"), ((0, 1), false), "two");
    routed(state, 2);
    let three = ask(state, (&owner(), "stored"), ((0, 1), true), "three");
    [two, three]
  });
  let held = (ReplyBody::Acknowledged, true);
  assert_eq!(asked, [held.clone(), held]);
  let began = Instant::now();
  let made = loop {
    let made = crate::daemon::observe_first(&daemon, |state| {
      [dump_of(state, "two"), dump_of(state, "three")]
    });
    if made.iter().all(Option::is_some) || began.elapsed() > TASK_WAIT {
      break made;
    }
  };
  let (counted, fetched, left) = crate::daemon::observe_first(&daemon, |state| {
    (
      counters(state),
      state
        .refusals
        .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
        .copied()
        .unwrap_or(0),
      state.vcs_stores.svn_pieces_held(),
    )
  });
  daemon.stop();
  let carries = |dump: &Option<Vec<u8>>, run: &[u8]| {
    dump
      .as_ref()
      .is_some_and(|dump| dump.windows(run.len()).any(|window| window == run))
  };
  let [two, three] = &made;
  let lengths = (two.as_ref().map(Vec::len), three.as_ref().map(Vec::len));
  assert!(carries(two, &bytes), "format 2; {lengths:?}; {counted:?}");
  assert!(
    carries(three, &bytes[..1024]) && carries(three, &bytes[bytes.len() - 1024..]),
    "format 3; {lengths:?}; {counted:?}"
  );
  assert!(fetched >= 1, "no piece read through the store");
  // Two exports, each walking the range twice (the walk that measures it, then the one that writes it), each walk
  // reading the text once, a piece a fetch.
  let pieces = 4 * u64::try_from(bytes.len().div_ceil(slates_store::store::PIECE_BYTES)).unwrap();
  assert!(
    fetched <= pieces,
    "{fetched} pieces fetched through the store for four reads of {pieces} in all"
  );
  assert_eq!(left, 0, "a fetched piece was kept");
}

/// Completes metadata-only Walk 1 and `prepare`, then steps Walk 2 until it waits on a stored
/// text piece, returning whether it paused (`A-955` R3 follow-up #2: Walk 1 never reads texts).
fn step_until_waiting(job: &mut ExportJob) -> bool {
  for _ in 0..SLICE_LIMIT {
    match on(|state| job.measure_step(state)) {
      Ok(true) => break,
      Ok(false) => {}
      Err(_) => return false,
    }
  }
  if on(|state| job.prepare(state)).is_err() {
    return false;
  }
  for _ in 0..SLICE_LIMIT {
    match on(|state| job.write_step(state)) {
      Ok(false) if job.waiting.is_some() => return true,
      Ok(false) => {}
      Ok(true) | Err(_) => return false,
    }
  }
  false
}

/// A-955 (`svn_export` completion idle-cache reclaim): Do run two exports (`Format::Two` and
/// `Format::Three`) over a 200 KiB stored text held only on disk to completion. Expect: both dumps
/// publish, at least one piece is fetched through the store, zero pieces stay pinned, and the
/// shard budget's observable `retained()` returns to its pre-export baseline (`0` cached base-text
/// bytes left charged).
#[test]
fn t_a955_completed_export_reclaims_cached_base_text_retention() {
  let bytes = crate::test_store::noise(200 << 10);
  let (_store, daemon, _) =
    crate::test_store::a_text_only_the_store_holds(&owner(), "stored", &bytes);
  let before_retained =
    crate::daemon::observe_first(&daemon, |state| state.store.budget.retained());
  let asked = crate::daemon::observe_first(&daemon, |state| {
    routed(state, 1);
    let two = ask(state, (&owner(), "stored"), ((0, 1), false), "two");
    routed(state, 2);
    let three = ask(state, (&owner(), "stored"), ((0, 1), true), "three");
    [two, three]
  });
  let held = (ReplyBody::Acknowledged, true);
  assert_eq!(asked, [held.clone(), held]);
  let began = Instant::now();
  let made = loop {
    let made = crate::daemon::observe_first(&daemon, |state| {
      [dump_of(state, "two"), dump_of(state, "three")]
    });
    if made.iter().all(Option::is_some) || began.elapsed() > TASK_WAIT {
      break made;
    }
  };
  let (fetched, pinned, after_retained) = crate::daemon::observe_first(&daemon, |state| {
    (
      state
        .refusals
        .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
        .copied()
        .unwrap_or(0),
      state.vcs_stores.svn_pieces_held(),
      state.store.budget.retained(),
    )
  });
  daemon.stop();
  assert!(made.iter().all(Option::is_some), "exports did not finish");
  assert!(fetched >= 1, "expected at least one stored piece fetch");
  assert_eq!(pinned, 0, "a fetched piece stayed pinned after export");
  assert_eq!(
    after_retained,
    before_retained,
    "completed export left {} cached base-text bytes charged in shard retention",
    after_retained.saturating_sub(before_retained)
  );
}

/// Runs an `ExportJob` mid-write-walk until `let_go_fetched` demotes piece 1 into `Pieces::cached`
/// (`fetched == None`), then drops it; returns `(mid_walk_retained, after_drop)`.
async fn run_drop_after_let_go(id: RepositoryId) -> (u64, (usize, u64)) {
  let mut job = job_of(id, ((0, 1), Format::Two), "drop-cached");
  assert!(step_until_waiting(&mut job));
  assert_eq!(job.fetch_waited().await, Ok(()));
  assert_eq!(on(|state| job.write_step(state)), Ok(false));
  let mid_walk_retained = on(|state| state.store.budget.retained());
  drop(job);
  let after_drop = on(|state| {
    (
      state.vcs_stores.svn_pieces_held(),
      state.store.budget.retained(),
    )
  });
  (mid_walk_retained, after_drop)
}

/// Pins one fetched piece in an `ExportJob`, drops it while pinned, and returns
/// `(pinned_before_drop, after_drop)`.
async fn run_drop_while_pinned(id: RepositoryId) -> (usize, (usize, u64)) {
  let mut job = job_of(id, ((0, 1), Format::Two), "drop-pinned");
  assert!(step_until_waiting(&mut job));
  assert_eq!(job.fetch_waited().await, Ok(()));
  let pinned_before = on(|state| state.vcs_stores.svn_pieces_held());
  drop(job);
  let after_drop = on(|state| {
    (
      state.vcs_stores.svn_pieces_held(),
      state.store.budget.retained(),
    )
  });
  (pinned_before, after_drop)
}

/// Completes walk 1, mutates revision 0 revprops, refuses walk 2 with `Unpublished`, and returns
/// `(after_walk1_retained, before_walk2_retained, refused_unpublished, after_refusal)`.
async fn run_walk_refusal(id: RepositoryId) -> (u64, u64, bool, (usize, u64)) {
  let mut job = job_of(id, ((0, 1), Format::Two), "refused");
  assert_eq!(measured(&mut job).await, Ok(()));
  let after_walk1 = on(|state| state.store.budget.retained());
  let properties = BTreeMap::from([(b"svn:log".to_vec(), b"changed during export".to_vec())]);
  let changed = Record::RevisionProperties {
    revision: 0,
    properties,
  };
  assert_eq!(
    crate::repository::svn_commit::land_record((&owner(), id), changed).await,
    Some(Ok(()))
  );
  let before_walk2 = on(|state| state.store.budget.retained());
  let outcome = written(&mut job).await;
  let refused_unpublished = matches!(outcome, Err(Refusal::Unpublished { .. }));
  let after_refusal = on(|state| {
    (
      state.vcs_stores.svn_pieces_held(),
      state.store.budget.retained(),
    )
  });
  on(|state| job.release(state));
  (
    after_walk1,
    before_walk2,
    refused_unpublished,
    after_refusal,
  )
}

/// A-955 (`svn_export` drop & refusal idle-cache reclaim): Do drop an `ExportJob` mid-walk after
/// `let_go_fetched` demoted its first piece into the shard cache (with `admitted == None` and
/// `fetched == None`), drop a second `ExportJob` while a piece is actively pinned, and refuse a
/// third `ExportJob` with `Unpublished` on its second walk. Expect: non-vacuous retention growth
/// mid-walk, followed by return to the exact pre-walk `budget.retained()` baseline and `0` pinned
/// pieces on every terminal path.
#[test]
fn t_a955_dropped_and_refused_exports_reclaim_cached_base_text_retention() {
  let bytes = crate::test_store::noise(200 << 10);
  let (_store, daemon, id) =
    crate::test_store::a_text_only_the_store_holds(&owner(), "stored", &bytes);
  let (before_retained, cached_drop, pinned_drop, refusal) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let before = on(|state| state.store.budget.retained());
      let cached = run_drop_after_let_go(id).await;
      let pinned = run_drop_while_pinned(id).await;
      let refused = run_walk_refusal(id).await;
      (before, cached, pinned, refused)
    },
    TASK_WAIT,
  );
  daemon.stop();
  assert!(
    cached_drop.0 > before_retained,
    "expected demoted piece to charge retention mid-walk ({} <= {before_retained})",
    cached_drop.0
  );
  assert_eq!(cached_drop.1, (0, before_retained));
  assert_eq!(pinned_drop, (1, (0, before_retained)));
  assert_eq!(refusal.0, before_retained);
  assert!(
    refusal.2,
    "second walk after revprop mutation must refuse Unpublished"
  );
  assert_eq!(refusal.3, (0, refusal.1));
}

/// The shard's counters a failed export test names: the export's, the image tasks' and the replies'.
fn counters(state: &mut ShardState) -> Vec<String> {
  state
    .refusals
    .iter()
    .filter(|(name, _)| {
      ["export", "image", "reply", "refus"]
        .iter()
        .any(|part| name.contains(part))
    })
    .map(|(name, count)| format!("{name}={count}"))
    .collect()
}

/// A-652 part 3 (published with its completion, one atom). Do: export revisions 0 to 3 through the job's walks, then
/// publish its volume with the request's completion as the verb's task does (`crate::image::complete`). Expect:
/// `DumpExported` with `part1.dump`'s length, and the volume found by its name, its dump file `part1.dump` byte for
/// byte.
#[test]
fn t_a652_the_export_is_published_with_its_completion() {
  stored(|| async move {
    let (id, _) = holding_the_full_history("svn").await;
    let mut job = job_of(id, ((0, 3), Format::Two), "published");
    assert_eq!(walked(&mut job).await.map(drop), Ok(()));
    on(|state| {
      let request = (ORIGIN, RequestId::from_word(1));
      let (reply, _) = crate::image::complete(state, request, |s| match job.publish(s) {
        Ok(reply) => reply,
        Err(refusal) => {
          job.release(s);
          crate::verbs::refused(refusal)
        }
      });
      let length = u64::try_from(PART1.len()).unwrap_or(u64::MAX);
      let exported =
        matches!(reply, ReplyBody::DumpExported { dump_bytes, .. } if dump_bytes == length);
      assert!(exported, "{reply:?}");
      assert!(
        dump_of(state, "published").as_deref() == Some(PART1),
        "part1.dump"
      );
    })
  });
}

/// Runs `job`'s first walk to its end on the shard, a stored text a slice waits for fetched between slices as the
/// export's task fetches it (C2 stage B part 2 (b)).
async fn measured(job: &mut ExportJob) -> Result<(), Refusal> {
  for _ in 0..SLICE_LIMIT {
    if on(|state| job.measure_step(state))? {
      return Ok(());
    }
    job.fetch_waited().await?;
  }
  Err(Refusal::ContentUnavailable)
}

/// Runs `job`'s second walk to its end on the shard, fetching between slices as [`measured`] does: the admitted
/// volume's dump file then, or the walk's refusal.
async fn written(job: &mut ExportJob) -> Result<Vec<u8>, Refusal> {
  on(|state| job.prepare(state))?;
  for _ in 0..SLICE_LIMIT {
    if on(|state| job.write_step(state))? {
      return on(|state| file_of(state, job)).ok_or(Refusal::ContentUnavailable);
    }
    job.fetch_waited().await?;
  }
  Err(Refusal::ContentUnavailable)
}

/// Both of `job`'s walks to their ends: the dump file, or the first refusal.
async fn walked(job: &mut ExportJob) -> Result<Vec<u8>, Refusal> {
  measured(job).await?;
  written(job).await
}

/// The dump file `job`'s admitted volume holds.
fn file_of(state: &ShardState, job: &ExportJob) -> Option<Vec<u8>> {
  let volume = &job.admitted.as_ref()?.volume;
  let mut bytes = vec![0u8; usize::try_from(job.written).ok()?];
  let read = volume.read(&state.store, job.file, 0, &mut bytes).ok()?;
  bytes.truncate(read);
  Some(bytes)
}

/// A job exporting revisions `range` of `repository` in `format` into a volume named `name`, for the owner.
fn job_of(
  repository: RepositoryId,
  (range, format): ((u64, u64), Format),
  name: &str,
) -> ExportJob {
  let request = (ORIGIN, RequestId::from_word(1));
  ExportJob::new(
    (request, owner()),
    (repository, range, format),
    (name.to_owned(), None),
  )
}

/// A-652 part 3 (the two walks, sliced). Do: export revisions 0 to 3 of a repository holding `full.dump`'s history
/// through the job's walks, a slice at a time, in format 2, then the whole range in format 3. Expect: the volume admitted
/// for the first walk's length, its dump file `part1.dump` byte for byte (`svnadmin dump -r 0:3`), written in more than
/// one piece when its length passes the copy slice, and the second `deltas.dump` byte for byte (`svnadmin dump
/// --deltas`); each volume given back after.
#[test]
fn t_a652_the_jobs_two_walks_write_the_range_as_svnadmin_dump_wrote_it() {
  const DELTAS: &[u8] = include_bytes!("../../../../svn/fixtures/dump/deltas.dump");
  stored(|| async move {
    let (id, _) = holding_the_full_history("svn").await;
    let mut part = job_of(id, ((0, 3), Format::Two), "part");
    let made = walked(&mut part).await;
    on(|state| part.release(state));
    assert!(made.as_deref() == Ok(PART1), "part1.dump");
    let mut deltas = job_of(id, ((0, FULL_LAST), Format::Three), "deltas");
    let made = walked(&mut deltas).await;
    on(|state| deltas.release(state));
    assert!(made.as_deref() == Ok(DELTAS), "deltas.dump");
  });
}

/// A-652 part 3 (a second walk that differs from the first). Do: measure revisions 0 to 3 of a repository holding
/// `full.dump`'s history, then set revision 0's properties through the owner's step, then write the range. Expect: the
/// write refused `Unpublished`, counted once, and nothing kept: the job's volume given back.
#[test]
fn t_a652_a_second_walk_that_differs_from_the_first_is_refused() {
  stored(|| async move {
    let (id, _) = holding_the_full_history("svn").await;
    let mut job = job_of(id, ((0, 3), Format::Two), "changed");
    assert_eq!(measured(&mut job).await, Ok(()));
    let properties = BTreeMap::from([(b"svn:log".to_vec(), b"changed meanwhile".to_vec())]);
    let changed = Record::RevisionProperties {
      revision: 0,
      properties,
    };
    let set = crate::repository::svn_commit::land_record((&owner(), id), changed).await;
    assert_eq!(set, Some(Ok(())));
    let refused = written(&mut job).await;
    on(|state| {
      job.release(state);
      assert!(
        matches!(refused, Err(Refusal::Unpublished { .. })),
        "{refused:?}"
      );
      let counted = state.refusals.get(WALKS_DIFFERED).copied();
      assert_eq!((counted, job.admitted.is_none()), (Some(1), true));
    })
  });
}

/// A-652 part 3 (refused by kind before anything is made). Do: ask for an export of a repository nobody made, of the
/// owner's repository as another principal, of a git repository, of a range whose first revision is past its last and
/// of one past the youngest revision (in `svn_repos_dump_fs4`'s words), into the name the repository's green holds,
/// and outside a recorded request. Expect `NotFound`, `Forbidden`, `Unsupported`, the two `BadRequest`s,
/// `AlreadyExists` naming the green, and `Unsupported`; none deferred.
#[test]
fn t_a652_an_export_is_refused_by_kind_before_anything_is_made() {
  stored(|| async move {
    let (_, green) = holding_the_full_history("svn").await;
    // A git repository made through a client's request, as every creation on a store-backed daemon is (A-767 item 7).
    crate::test_store::created(&owner(), ("git", VcsTool::Git, ObjectFormat::Sha1, "main")).await;
    on(|state| {
      let own = owner();
      let bad = |reason: &str| Refusal::BadRequest {
        reason: reason.to_owned(),
      };
      let cases = [
        (
          ask(state, (&own, "none"), ((0, 1), false), "a"),
          Refusal::NotFound,
        ),
        (
          ask(state, (&stranger(), "svn"), ((0, 1), false), "a"),
          crate::verbs::reply_refusal(crate::verbs::forbidden("export_dump")),
        ),
        (
          ask(state, (&own, "git"), ((0, 1), false), "a"),
          Refusal::Unsupported {
            feature: "a dump of a repository of another tool than Subversion".to_owned(),
          },
        ),
        (
          ask(state, (&own, "svn"), ((3, 2), false), "a"),
          bad("Start revision 3 is greater than end revision 2"),
        ),
        (
          ask(state, (&own, "svn"), ((0, 14), false), "a"),
          bad("End revision 14 is invalid (youngest revision is 13)"),
        ),
      ];
      for ((reply, deferred), wanted) in cases {
        assert_eq!((reply, deferred), (crate::verbs::refused(wanted), false));
      }
      let taken = state
        .db
        .partition()
        .volume(green)
        .map(|volume| volume.name.clone())
        .expect("the green's record");
      let existing = crate::verbs::to_wire_volume(green);
      let held = ask(state, (&own, "svn"), ((0, 1), false), &taken);
      let wanted = crate::verbs::refused(Refusal::AlreadyExists { existing });
      assert_eq!(held, (wanted, false));
      let unrecorded = ask(state, (&own, "svn"), ((0, 1), false), "fresh");
      let outside = match &unrecorded.0 {
        ReplyBody::Refused { refusal } => matches!(refusal, Refusal::Unsupported { .. }),
        _ => false,
      };
      assert!(outside && !unrecorded.1, "{unrecorded:?}");
    })
  });
}
