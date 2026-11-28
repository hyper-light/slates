//! A-652 part 3's tests (§4.17.4 piece 6 and item 3.5): a stock `svnadmin dump` imported into a repository
//! `CreateRepository` made, each record landed by the owner's step and the repository's records then exporting the dump
//! byte for byte; a dump in parts loading part after part; a stream out of its sequence or cut short refused by kind,
//! keeping the revisions before it; the records made again from the log; the verb answered when its import ends; and
//! every way an import fails mapped to its refusal on the wire.

use std::time::{Duration, Instant};

use slates_db::catalog::{Principal, RepositoryId, VolumeId as DbVolumeId};
use slates_ipc::protocol::{ImportFault, ObjectFormat, Refusal, ReplyBody, VcsTool};
use slates_svn::commit::record::Record;
use slates_svn::commit::revision::StepRefusal;
use slates_svn::dump::{DumpError, Format};
use slates_svn::migration::{Exporter, Exporting, MigrationRefusal, Repository};
use slates_vfs::host::sim::SimHost;
use slates_vfs::host::{HostDir, HostError, HostFs};
use slates_wire::request::RequestId;

use super::{LoadFailed, Loaded, Turned, begin, turn};
use crate::merge_service::ReplyRoute;
use crate::repository::import::{ANSWERED, import_with, svn_refusal_of, svn_reply_of};
use crate::repository::svn_commit::Uncommitted;
use crate::repository::svn_commit::tests::{on, rebuild, stored};
use crate::state::ShardState;

/// Format 2, revisions 0 to 3 (`svnadmin dump -r 0:3`), A-593's golden vector.
pub(crate) const PART1: &[u8] = include_bytes!("../../../../svn/fixtures/dump/part1.dump");
/// Format 3, revisions 4 on, as changes (`svnadmin dump --deltas --incremental -r 4:13`).
pub(crate) const PART2: &[u8] = include_bytes!("../../../../svn/fixtures/dump/part2.dump");
/// Format 2, every revision whole (`svnadmin dump`): what the two parts make together.
pub(crate) const FULL: &[u8] = include_bytes!("../../../../svn/fixtures/dump/full.dump");

/// Shape: the dump's file name on the simulated host.
pub(crate) const DUMP: &str = "repository.dump";

/// Shape: the path the verb's tests name, whose directory only the simulated host opens.
const PATH: &str = "/dumps/repository.dump";

/// Shape: the last revision of `part1.dump` and of `full.dump` (`make-fixtures.sh` dumps `-r 0:3`, then 13 revisions).
const PART1_LAST: u64 = 3;
/// Shape: the first revision of `part2.dump` (`make-fixtures.sh` dumps `--incremental -r 4:13` into it).
const PART2_FIRST: u64 = 4;

/// Shape: the youngest revision of `full.dump`.
pub(crate) const FULL_LAST: u64 = 13;

/// Shape: how many turns a test lets an import take before it gives up: far past a debug build's turns over the
/// vectors (one revision or a slice a unit), so only an import that never ends reaches it.
const TURN_LIMIT: u64 = 1 << 20;

/// Shape: the room the mapping test's reader may hold, any number.
const ROOM: u64 = 1 << 20;

/// Shape: the origin the verb's test request comes from, any number.
const ORIGIN: u64 = 7;

/// Shape: a client slot no client holds, so a reply sent to it is counted undeliverable rather than written.
const NO_CLIENT: u32 = 4096;

/// Shape: how long the verb's test waits for the shard's task to answer: far past a debug build's import of the vector.
const TASK_WAIT: Duration = Duration::from_secs(60);

/// The repository's owner.
pub(crate) fn owner() -> Principal {
  Principal::Uid {
    host: slates_db::HostId(0),
    uid: 1234,
  }
}

/// Creates Subversion repository `name` from a history running as a task on the shard, through a client's request,
/// once its creation landed on the node's store and was recorded (A-767 item 7): its id and its one green.
pub(crate) async fn subversion(name: &str) -> (RepositoryId, DbVolumeId) {
  // The product's create, a step of a timed history of its own name (A-920, main's ruling after probe 17).
  super::phase::tag("create");
  crate::test_store::created(
    &owner(),
    (name, VcsTool::Subversion, ObjectFormat::Revisions, "main"),
  )
  .await
}

/// A simulated host holding `dump` as [`DUMP`] in its root: the host and its root.
pub(crate) fn host_holding(dump: &[u8]) -> (SimHost, HostDir) {
  let mut host = SimHost::new();
  host.replace_file(&format!("/{DUMP}"), dump);
  let root = host.root();
  (host, root)
}

/// A simulated host holding `dump` as [`DUMP`] in its root, the bytes moved in, never copied
/// ([`SimHost::replace_file_owned`]): the host and its root. A wide test's history holds its dump this way (A-920,
/// main's ruling after probe 17: measure the product, not the oracle). Copied, the host's hold of move's 10.5 MB dump
/// was 1.49 ms of its first poll, debug, 1.23 of it system time faulting the copy's pages in, and that poll led move's
/// release runs; moved, its pages are the ones the test's thread made.
pub(crate) fn host_holding_owned(dump: Vec<u8>) -> (SimHost, HostDir) {
  let mut host = SimHost::new();
  host.replace_file_owned(&format!("/{DUMP}"), dump);
  let root = host.root();
  (host, root)
}

/// Imports `dump` into repository `id` from a history running as a task on the shard, a turn at a time, each record
/// handed over landed on the node's store before the next turn (C2, `super::land_owed`), to its end: what the turns
/// ended with, and how many there were.
pub(crate) async fn imported(
  id: RepositoryId,
  dump: impl AsRef<[u8]>,
) -> (Result<Loaded, LoadFailed>, u64) {
  imported_sampling(id, dump, &mut || {}).await
}

/// [`imported`], `dump` held by its simulated host as it is, never copied ([`host_holding_owned`]).
pub(crate) async fn imported_held(
  id: RepositoryId,
  dump: Vec<u8>,
) -> (Result<Loaded, LoadFailed>, u64) {
  super::phase::tag("setup.host");
  let held = host_holding_owned(dump);
  imported_from(id, held, &mut || {}).await
}

/// [`imported`], `sampled` run after each turn's landings and owed bases, before the next turn: what a test reads of
/// the shard between turns.
pub(crate) async fn imported_sampling(
  id: RepositoryId,
  dump: impl AsRef<[u8]>,
  sampled: &mut dyn FnMut(),
) -> (Result<Loaded, LoadFailed>, u64) {
  let held = host_holding(dump.as_ref());
  // The simulated host holds the dump now: the caller's copy goes, so a measurement counts one.
  drop(dump);
  imported_from(id, held, sampled).await
}

/// [`imported_sampling`] from `host`, which holds the dump at its `root`.
async fn imported_from(
  id: RepositoryId,
  (host, root): (SimHost, HostDir),
  sampled: &mut dyn FnMut(),
) -> (Result<Loaded, LoadFailed>, u64) {
  use crate::repository::svn_commit::tests::on;
  // The product's begin, a step of a timed history of its own name (A-920, main's ruling after probe 17).
  super::phase::tag("begin");
  if let Err(failed) = on(|state| begin(state, (&owner(), id), (Box::new(host), root, DUMP))) {
    return (Err(failed), 0);
  }
  for turns in 1..=TURN_LIMIT {
    // A yield between turns, as the server's import runs (`super::run`): the shard serves its inbox meanwhile.
    slates_rt::futures::yield_now().await;
    if let Some(Err(failed)) = super::land_owed(id).await {
      return (Err(failed), turns);
    }
    // A delta base the import owes brought back through the node's store, as `super::run` brings it: since A-760 (b)
    // 4d a landed batch's texts go from RAM once durable (main's ruling (B)), so a later revision's base is owed.
    if let Some(Err(failed)) = super::supply_owed_base(id).await {
      return (Err(failed), turns);
    }
    sampled();
    match on(|state| turn(state, id)) {
      Some(Ok(Turned::More)) => {}
      Some(Ok(Turned::Done(loaded))) => return (Ok(loaded), turns),
      Some(Err(failed)) => return (Err(failed), turns),
      None => return (Err(LoadFailed::NoStore), turns),
    }
  }
  (Err(LoadFailed::Busy), TURN_LIMIT)
}

/// What the shard holds of repository `id`'s history: its records' youngest revision, and the whole of it exported in
/// format 2 (A-628's export) through the repository's view, each stored text's piece it waits for fetched through the
/// node's store and let go after the next call, as the export's task fetches them (C2 stage B part 2 (b)).
pub(crate) async fn history(id: RepositoryId) -> Option<(u64, Vec<u8>)> {
  let youngest = on(|state| {
    state
      .vcs_stores
      .subversion_records(id)
      .map(Repository::youngest)
  })?;
  let mut exporter = on(|state| {
    let records = state.vcs_stores.subversion_records(id)?;
    Exporter::new(records, 0, youngest, Format::Two).ok()
  })?;
  let mut out = Vec::new();
  let mut fetched = None;
  loop {
    let step = on(|state| {
      crate::vcs_store::svn_view::with_view(state, (id, None), |view| {
        exporter.export(view.records, view.texts, &mut out)
      })
    });
    if let Some(read) = fetched.take() {
      on(|state| crate::vcs_store::svn_texts::let_go(state, read));
    }
    match step?.expect("exported") {
      Exporting::Done => return Some((youngest, out)),
      Exporting::Wrote(_) => {}
      Exporting::Waiting(wanted) => {
        assert!(crate::vcs_store::svn_texts::fetch_piece(id, wanted).await);
        fetched = Some(wanted);
      }
    }
  }
}

/// The kinds of the records repository `id`'s register names, in its order, each read back from the node's store (C2:
/// the register holds a reference a changeset).
async fn logged_kinds(id: RepositoryId) -> Vec<&'static str> {
  use crate::repository::svn_commit::tests::{on, stored_record};
  let named = on(|state| state.db.partition().repositories().object_count(id));
  let mut kinds = Vec::new();
  for sequence in 0..named {
    kinds.push(
      match stored_record(id, u64::try_from(sequence).unwrap()).await {
        Record::Created { .. } => "created",
        Record::Uuid(_) => "uuid",
        Record::RevisionProperties { .. } => "properties",
        Record::Revision(_) => "revision",
        Record::Locks(_) => "locks",
      },
    );
  }
  kinds
}

/// Counter `name` on the shard.
fn count(state: &ShardState, name: &str) -> u64 {
  state.refusals.get(name).copied().unwrap_or(0)
}

/// A-652 part 3 (export(import(D)) = D, §4.17.4 piece 6's gate, through the owner's step). Do: import `part1.dump`
/// (revisions 0 to 3, its UUID and revision 0's date) into a repository `CreateRepository` made. Expect: three revisions
/// committed, the youngest 3; every text the import brought named stored by the records, none of its bytes kept in RAM
/// (C2 stage B part 2 (b): each revision's changeset carries its texts); the repository exporting `part1.dump` byte for
/// byte through the store; the green at version 3; the register holding the creation, the UUID, revision 0's
/// properties and one changeset of the three revisions (C2 stage C: an import's batch lands as one changeset, a
/// `Record` section a revision, landed at the import's end), in that order; counted three revisions, one batch landed
/// at the end and one import done.
#[test]
fn t_a652_a_dump_imports_through_the_owners_step_and_exports_again_byte_for_byte() {
  stored(|| async move {
    let (svn, green) = subversion("svn").await;
    let (loaded, _) = imported(svn, PART1).await;
    let revisions = loaded.map(|loaded| (loaded.revisions, loaded.youngest));
    assert_eq!(revisions, Ok((PART1_LAST, PART1_LAST)));
    let (stored, kept_in_ram) = on(|state| {
      let records = state
        .vcs_stores
        .subversion_records(svn)
        .expect("the records");
      let stored: Vec<_> = records
        .stored_texts()
        .map(|(identity, _)| *identity)
        .collect();
      let kept = stored
        .iter()
        .filter(|identity| records.text(identity).is_some())
        .count();
      (stored.len(), kept)
    });
    assert!(
      stored > 0 && kept_in_ram == 0,
      "{stored} stored, {kept_in_ram} kept in RAM"
    );
    assert!(
      history(svn).await == Some((PART1_LAST, PART1.to_vec())),
      "part1.dump again"
    );
    let head = on(|state| state.greens.get(&green).map(|engine| engine.head()));
    assert_eq!(head, Some(PART1_LAST));
    let wanted = ["created", "uuid", "properties", "revision"];
    assert_eq!(logged_kinds(svn).await, wanted);
    let disk = on(|state| state.vcs_disk.clone()).expect("the node's store");
    let batch = crate::repository::svn_commit::landing::changeset_records(&disk, svn, 3)
      .await
      .map(|records| records.len());
    assert_eq!(
      batch,
      Ok(3),
      "the batch's changeset holds a record a revision"
    );
    let counted = on(|state| {
      [
        count(state, super::REVISIONS),
        count(state, super::DONE),
        count(state, crate::repository::svn_commit::staging::FLUSHED_END),
      ]
    });
    assert_eq!(counted, [PART1_LAST, 1, 1]);
  });
}

/// A-652 part 3 with C2 stage C's resume (a dump made in parts loads part after part; a part the repository holds
/// already reads through; a stream out of its sequence refused). Do: import `part1.dump`, then `part2.dump` (format 3,
/// revisions 4 to 13 as changes), then `part1.dump` again; and `part2.dump` into a repository holding nothing. Expect:
/// the two parts making the history `full.dump` holds, exported as `full.dump` byte for byte; the third import ended,
/// committing nothing (every revision held already, its properties the repository's), the history as it was; the
/// fourth refused at revision 4 as `svnadmin load` refuses a revision out of its sequence (`E160006` on the wire,
/// naming revision 0 the last landed).
#[test]
fn t_a652_a_dump_in_parts_loads_part_after_part_and_one_out_of_sequence_is_refused() {
  stored(|| async move {
    let (svn, _) = subversion("svn").await;
    let mut parts = Vec::new();
    for part in [PART1, PART2] {
      parts.push(imported(svn, part).await.0.map(|loaded| loaded.youngest));
    }
    assert_eq!(parts, [Ok(PART1_LAST), Ok(FULL_LAST)]);
    assert!(
      history(svn).await == Some((FULL_LAST, FULL.to_vec())),
      "full.dump"
    );
    let (again, _) = imported(svn, PART1).await;
    let again = again.map(|loaded| (loaded.revisions, loaded.youngest));
    assert_eq!(
      again,
      Ok((0, FULL_LAST)),
      "a part held already reads through"
    );
    let (other, _) = subversion("other").await;
    let (ahead, _) = imported(other, PART2).await;
    let out_of_sequence = LoadFailed::Refused {
      refusal: MigrationRefusal::OutOfSequence {
        expected: 1,
        found: PART2_FIRST,
      },
      revision: Some(PART2_FIRST),
      landed: 0,
    };
    assert_eq!(ahead, Err(out_of_sequence.clone()));
    let wire = svn_refusal_of(PATH, ROOM, out_of_sequence);
    let wanted = ImportFault::SubversionLanded {
      code: 160_006,
      revision: Some(PART2_FIRST),
      path: String::new(),
      landed: 0,
    };
    assert_eq!(wire, Refusal::ImportRefused { fault: wanted });
    assert!(
      history(svn).await == Some((FULL_LAST, FULL.to_vec())),
      "as it was"
    );
  });
}

/// A-652 part 3 under C2 stage C (a refusal gives up the revisions its batch staged; those earlier batches landed stay).
/// Do: import `part1.dump` cut three bytes short of its end. Expect: refused as the dump codec refuses a stream that
/// ends inside a record (`Truncated`, `E200003`) at revision 3; revisions 1 and 2, staged in the batch the refusal ends,
/// given up with it, the records made again at revision 0 (`svnadmin load` keeps each revision as it goes: GAPS); the
/// import's holds given back, its counter of refusals one.
#[test]
fn t_a652_a_dump_cut_short_is_refused_and_gives_up_its_batch() {
  stored(|| async move {
    let (svn, _) = subversion("svn").await;
    let cut = PART1.get(..PART1.len() - 3).expect("a shorter dump");
    let (loaded, _) = imported(svn, cut).await;
    let truncated = LoadFailed::Refused {
      refusal: MigrationRefusal::Stream(DumpError::Truncated),
      revision: Some(PART1_LAST),
      landed: 0,
    };
    assert_eq!(loaded, Err(truncated));
    // The batch given up makes the records again from the register, in turns.
    crate::vcs_store::rebuilt(svn).await;
    let seen = on(|state| {
      (
        state
          .vcs_stores
          .subversion_records(svn)
          .map(Repository::youngest),
        state.vcs_stores.importing(svn),
        count(state, super::REFUSED),
      )
    });
    assert_eq!(seen, (Some(0), false, 1));
  });
}

/// A-652 part 3 (the imported records are durable). Do: import `part1.dump`, then make the store again from its
/// changesets on the node's store (C2). Expect: the records made again hold the same history, exported as `part1.dump` byte for byte, and
/// none refused; every record of the register replayed.
#[test]
fn t_a652_the_records_an_import_committed_are_made_again_from_the_log() {
  stored(|| async move {
    let (svn, _) = subversion("svn").await;
    assert!(imported(svn, PART1).await.0.is_ok());
    let replayed = on(|state| count(state, crate::vcs_store::REPLAYED));
    rebuild(svn).await;
    assert_eq!(on(|state| state.vcs_stores.unrecovered(svn).cloned()), None);
    assert!(
      history(svn).await == Some((PART1_LAST, PART1.to_vec())),
      "made again"
    );
    let logged = u64::try_from(logged_kinds(svn).await.len()).unwrap_or(u64::MAX);
    assert_eq!(
      on(|state| count(state, crate::vcs_store::REPLAYED)),
      replayed + logged
    );
  });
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

/// A-652 part 3 (the verb, answered when its import ends). Do: ask a running shard to import `part1.dump` from a host
/// file into a Subversion repository, then wait for the shard's task. Expect: the request held (acknowledged and
/// deferred); then within the wait the import ended and its request answered once, its reply sent (counted
/// undeliverable, no client being there), and the repository's history `part1.dump`'s.
#[test]
fn t_a652_the_verb_imports_a_dump_and_answers_when_it_ends() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let asked = ("svn", VcsTool::Subversion, ObjectFormat::Revisions, "main");
  let (id, _) = crate::test_store::create_on(&daemon, 0, &owner(), asked);
  // The creation's own answer went to the route's empty slot too.
  let undeliverable = crate::daemon::observe_first(&daemon, |state| {
    count(state, crate::state::REPLY_UNDELIVERABLE)
  });
  crate::daemon::observe_first(&daemon, |state| {
    routed(state, 1);
    let opened = |_: &str| -> Result<(Box<dyn HostFs>, HostDir), HostError> {
      let (host, root) = host_holding(PART1);
      Ok((Box::new(host), root))
    };
    let reply = import_with(state, &owner(), ("svn", PATH), opened);
    assert_eq!(
      (reply, state.acceptance_deferred),
      (ReplyBody::Acknowledged, true)
    );
  });
  let began = Instant::now();
  let seen = loop {
    let seen = crate::daemon::observe_first(&daemon, move |state| {
      let held = state.vcs_stores.answer(id).is_some() || state.vcs_stores.importing(id);
      let counted = [
        count(state, ANSWERED),
        count(state, crate::state::REPLY_UNDELIVERABLE),
      ];
      (held, counted)
    });
    if !seen.0 || began.elapsed() > TASK_WAIT {
      break seen;
    }
  };
  let made = crate::test_store::run_on_first(&daemon, move || history(id), TASK_WAIT);
  daemon.stop();
  let (held, counted) = seen;
  assert!(!held, "still held after {TASK_WAIT:?}");
  assert_eq!(counted, [1, undeliverable + 1]);
  assert!(
    made == Some((PART1_LAST, PART1.to_vec())),
    "part1.dump's history"
  );
}

/// A-652 part 3 (each failure's refusal on the wire). Do: map every way a dump's import fails, and a finished one.
/// Expect: `ContentUnavailable` for records not held or a green that does not follow them, `UnderWay`, `Pending` for a
/// fetch still pending, the host's refusal naming the dump's path, the budget's room, `PastRoom` past the reader's
/// admission, Subversion's own number with the revision and the path a refusal names, a step's refusal as the import's,
/// `Format` for a revision this build cannot declare, an append's own refusal, and what a finished import did.
#[test]
fn t_a652_each_dump_import_failure_maps_to_its_refusal() {
  let fault = |fault| Refusal::ImportRefused { fault };
  let numbered = |code, revision, path: &str| {
    fault(ImportFault::SubversionLanded {
      code,
      revision,
      path: path.to_owned(),
      landed: 3,
    })
  };
  let cases: [(LoadFailed, Refusal); 9] = [
    (LoadFailed::NoStore, Refusal::ContentUnavailable),
    (LoadFailed::Busy, fault(ImportFault::UnderWay)),
    (
      LoadFailed::Budget { available: 7 },
      Refusal::BudgetExceeded { available: 7 },
    ),
    (
      LoadFailed::Refused {
        refusal: MigrationRefusal::Stream(DumpError::PastAdmission {
          needed: 9,
          admitted: 1,
        }),
        revision: None,
        landed: 3,
      },
      fault(ImportFault::PastRoom { room: ROOM }),
    ),
    (
      LoadFailed::Refused {
        refusal: MigrationRefusal::NotFound {
          revision: Some(2),
          path: "/trunk/a".to_owned(),
        },
        revision: Some(4),
        landed: 3,
      },
      numbered(160_013, Some(4), "/trunk/a"),
    ),
    (
      LoadFailed::Uncommitted {
        refusal: Uncommitted::Step(StepRefusal::Corrupt),
        revision: 5,
        landed: 3,
      },
      numbered(160_004, Some(5), ""),
    ),
    (
      LoadFailed::Uncommitted {
        refusal: Uncommitted::Unsupported {
          path: "/trunk".to_owned(),
        },
        revision: 6,
        landed: 3,
      },
      fault(ImportFault::Format),
    ),
    (
      LoadFailed::Uncommitted {
        refusal: Uncommitted::Append(crate::repository::push::AppendRefused::Entry(
          Refusal::NotFound,
        )),
        revision: 7,
        landed: 3,
      },
      Refusal::NotFound,
    ),
    (
      LoadFailed::Uncommitted {
        refusal: Uncommitted::Diverged,
        revision: 8,
        landed: 3,
      },
      Refusal::ContentUnavailable,
    ),
  ];
  for (failed, expected) in cases {
    assert_eq!(
      svn_refusal_of(PATH, ROOM, failed.clone()),
      expected,
      "{failed:?}"
    );
  }
  check_host_refusal_and_answers();
}

/// The host's refusal names the dump's path; a finished import answers what it did; one given back, `Abandoned`.
fn check_host_refusal_and_answers() {
  let unfound = svn_refusal_of(PATH, ROOM, LoadFailed::Host(HostError::NotFound));
  let named = matches!(
    &unfound,
    Refusal::BaseUnavailable { path, .. } | Refusal::BaseUnavailableWin32 { path, .. } if path == PATH
  );
  assert!(named, "{unfound:?}");
  let finished = Loaded {
    revisions: 3,
    youngest: 3,
    turns: 2,
    batches: super::Batches::default(),
  };
  let answers = [Some(Ok(finished)), None].map(|outcome| svn_reply_of(PATH, ROOM, outcome));
  let abandoned = ReplyBody::Refused {
    refusal: Refusal::ImportRefused {
      fault: ImportFault::Abandoned,
    },
  };
  let imported = ReplyBody::DumpImported {
    revisions: 3,
    youngest: 3,
  };
  assert_eq!(answers, [imported, abandoned]);
}

/// C2 stage C, main's conditions 1 and 2 of 2026-11-21 (a refused import names what landed; the same dump resumes).
/// Do: import `part1.dump` whole (revisions 1 to 3 land), then `part2.dump` cut short (refused inside its batch), then
/// `part2.dump` whole. Expect: the cut one refused `Truncated` naming revision 3 the last landed, the repository at 3
/// (the cut batch's revisions given up); the whole one resuming after 3, committing revisions 4 to 13, and the history
/// then `full.dump` byte for byte, as an import never cut short leaves it.
#[test]
fn t_c2c_a_refused_import_names_what_landed_and_the_same_dump_resumes_after_it() {
  stored(|| async move {
    let (svn, _) = subversion("resumed").await;
    let first = imported(svn, PART1).await.0.map(|loaded| loaded.youngest);
    assert_eq!(first, Ok(PART1_LAST));
    let cut = PART2.get(..PART2.len() / 2).expect("a shorter dump");
    let (refused, _) = imported(svn, cut).await;
    let landed = match refused {
      Err(LoadFailed::Refused {
        refusal: MigrationRefusal::Stream(DumpError::Truncated),
        landed,
        ..
      }) => landed,
      other => panic!("not refused as cut short: {other:?}"),
    };
    assert_eq!(landed, PART1_LAST, "the refusal names what landed");
    crate::vcs_store::rebuilt(svn).await;
    let standing = on(|state| {
      state
        .vcs_stores
        .subversion_records(svn)
        .map(Repository::youngest)
    });
    assert_eq!(standing, Some(PART1_LAST));
    let resumed = imported(svn, PART2)
      .await
      .0
      .map(|loaded| (loaded.revisions, loaded.youngest));
    assert_eq!(resumed, Ok((FULL_LAST - PART1_LAST, FULL_LAST)));
    assert!(
      history(svn).await == Some((FULL_LAST, FULL.to_vec())),
      "the resumed history is full.dump's"
    );
  });
}

/// Shape: the admission a tight import of `full.dump` is held to: past twice its largest revision's texts (revision 7's
/// 106,750 bytes, whole in the content store and again in its increment: 214 KB), short of twice two such revisions
/// (428 KB), so the batch lands before revision 8.
const TIGHT_ROOM: u64 = 320 << 10;

/// C2 stage C, main's oracle of 2026-11-21 08:17 (the batch bounded by the import's admission) with conditions 1 and 2
/// (a refusal names what landed; the same dump resumes, reading through what it holds). Do: import `full.dump` into one
/// repository with the shard's room as it is; into another with the import's admission held to [`TIGHT_ROOM`]
/// (`svn_commit::staging::ADMISSION_CAP`, against what its batch holds), first cut three bytes short, then whole. Expect: the roomy import one batch, no flush for admission; the
/// tight one's cut import refused naming revision 7 the last landed (its batch landed before revision 8 for
/// admission, the batch after given up); its whole import resuming (revisions 0 to 7 read through, 8 to 13 committed);
/// both histories `full.dump` byte for byte, at the same youngest revision.
#[test]
fn t_c2c_imports_under_a_small_and_a_large_admission_end_alike_and_resume_after_what_landed() {
  stored(|| async move {
    let flushed = || {
      on(|state| {
        count(
          state,
          crate::repository::svn_commit::staging::FLUSHED_ADMISSION,
        )
      })
    };
    let (roomy, _) = subversion("roomy").await;
    let whole = imported(roomy, FULL).await.0.map(|loaded| loaded.youngest);
    assert_eq!(whole, Ok(FULL_LAST));
    assert_eq!(flushed(), 0, "a roomy import landed for admission");
    let (tight, _) = subversion("tight").await;
    let cap = &crate::repository::svn_commit::staging::ADMISSION_CAP;
    cap.with(|cap| cap.set(Some(TIGHT_ROOM)));
    let cut = FULL.get(..FULL.len() - 3).expect("a shorter dump");
    let landed = match imported(tight, cut).await.0 {
      Err(LoadFailed::Refused {
        refusal: MigrationRefusal::Stream(DumpError::Truncated),
        landed,
        ..
      }) => landed,
      other => panic!("not refused as cut short: {other:?}"),
    };
    assert_eq!(landed, 7, "the refusal names what landed");
    assert!(flushed() >= 1, "no batch landed for admission");
    crate::vcs_store::rebuilt(tight).await;
    let resumed = imported(tight, FULL)
      .await
      .0
      .map(|loaded| (loaded.revisions, loaded.youngest));
    cap.with(|cap| cap.set(None));
    assert_eq!(resumed, Ok((FULL_LAST - 7, FULL_LAST)));
    for repository in [roomy, tight] {
      assert!(
        history(repository).await == Some((FULL_LAST, FULL.to_vec())),
        "full.dump"
      );
    }
  });
}

/// C2 stage C (an import's batch advances the records ahead of the register): no session reads a repository while it
/// imports. Do: make a repository; lend it as a session does; begin an import of `part1.dump`; lend it again; give the
/// import back; lend it once more. Expect: lent, then not lent while the import is under way, then lent again.
#[test]
fn t_c2c_a_repository_serves_no_session_while_it_imports() {
  stored(|| async move {
    let (svn, _) = subversion("gated").await;
    let lent =
      move || on(|state| crate::vcs_store::svn_view::lend_in(state, svn, |_| ()).is_some());
    let before = lent();
    let (host, root) = host_holding(PART1);
    let begun = on(|state| begin(state, (&owner(), svn), (Box::new(host), root, DUMP)));
    assert!(begun.is_ok(), "{begun:?}");
    let during = lent();
    on(|state| super::abandon(state, svn));
    assert_eq!((before, during, lent()), (true, false, true));
  });
}

/// A format-2 dump of `revisions` revisions after revision 0, each adding one file `f<n>` of a line of text: a batch
/// large in versions and small in bytes.
fn many_revisions(revisions: usize) -> Vec<u8> {
  let props = |entries: &[(&str, &str)]| {
    let mut section = String::new();
    for (name, value) in entries {
      section.push_str(&format!(
        "K {}\n{name}\nV {}\n{value}\n",
        name.len(),
        value.len()
      ));
    }
    section.push_str("PROPS-END\n");
    section
  };
  let mut dump =
    String::from("SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000628\n\n");
  let zero = props(&[("svn:date", "2026-11-19T00:00:00.000000Z")]);
  dump.push_str(&format!(
    "Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
    zero.len()
  ));
  for number in 1..=revisions {
    let date = format!("2026-11-19T00:00:00.{number:06}Z");
    let log = format!("r{number}");
    let section = props(&[
      ("svn:author", "alice"),
      ("svn:date", &date),
      ("svn:log", &log),
    ]);
    let text = format!("line {number}\n");
    let empty = "PROPS-END\n";
    dump.push_str(&format!(
      "Revision-number: {number}\nProp-content-length: {0}\nContent-length: {0}\n\n{section}\n",
      section.len()
    ));
    dump.push_str(&format!(
      "Node-path: f{number}\nNode-kind: file\nNode-action: add\nProp-content-length: {}\nText-content-length: {}\n\
       Content-length: {}\n\n{empty}{text}\n\n",
      empty.len(),
      text.len(),
      empty.len() + text.len()
    ));
  }
  dump.into_bytes()
}

/// A format-2 dump of `revisions` revisions after revision 0: revision 1 adds file `f` of `size` bytes, and each later
/// one rewrites it whole with `size` other bytes, so every version supersedes the whole file before it: a batch whose
/// versions' retention grows by the file's size a revision, while its bytes in flight stay one file's.
pub(crate) fn rewrites(revisions: usize, size: usize) -> Vec<u8> {
  let props = |entries: &[(&str, &str)]| {
    let mut section = String::new();
    for (name, value) in entries {
      section.push_str(&format!(
        "K {}\n{name}\nV {}\n{value}\n",
        name.len(),
        value.len()
      ));
    }
    section.push_str("PROPS-END\n");
    section
  };
  let mut dump =
    String::from("SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000893\n\n");
  let zero = props(&[("svn:date", "2026-11-24T00:00:00.000000Z")]);
  dump.push_str(&format!(
    "Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
    zero.len()
  ));
  for number in 1..=revisions {
    let date = format!("2026-11-24T00:00:00.{number:06}Z");
    let log = format!("r{number}");
    let section = props(&[
      ("svn:author", "alice"),
      ("svn:date", &date),
      ("svn:log", &log),
    ]);
    let line = format!("{number:07}\n");
    let text: String = line.repeat(size / line.len());
    dump.push_str(&format!(
      "Revision-number: {number}\nProp-content-length: {0}\nContent-length: {0}\n\n{section}\n",
      section.len()
    ));
    let (action, empty) = if number == 1 {
      ("add", "PROPS-END\n")
    } else {
      ("change", "")
    };
    let props_header = if number == 1 {
      format!("Prop-content-length: {}\n", empty.len())
    } else {
      String::new()
    };
    dump.push_str(&format!(
      "Node-path: f\nNode-kind: file\nNode-action: {action}\n{props_header}Text-content-length: {}\n\
       Content-length: {}\n\n{empty}{text}\n\n",
      text.len(),
      empty.len() + text.len()
    ));
  }
  dump.into_bytes()
}

/// Shape: the green's retention cap the cap test runs under (`DaemonConfig::caps.green_chain_bytes`, the derived merge
/// byte bound a green's history and chain are held to): a few rewrites' worth, far below the whole import's.
const SMALL_GREEN_CAP: usize = 256 << 10;

/// Shape: the rewritten file's bytes in the cap test, and how many rewrites: together past [`SMALL_GREEN_CAP`] many
/// times over, each alone far within it.
const REWRITE_BYTES: usize = 8 << 10;
/// Shape: see [`REWRITE_BYTES`].
const REWRITES: usize = 200;

/// Goal 93, main's red of 2026-11-23 (interop round 2 on the Studio's 23 shards: the import of git-2000.dump refused
/// `BudgetExceeded { available: 373475417 }`, the daemon's log "retention refused at the green's cap ... secured=
/// 422803669 ... cap=373475417"): one batch's versions reserved more of the green's retention than its cap, and the
/// batch was bounded by the shard's memory alone. Do: under a green cap of [`SMALL_GREEN_CAP`], import [`rewrites`]'s
/// [`REWRITES`] rewrites of one [`REWRITE_BYTES`]-byte file. Expect: the import whole, revision [`REWRITES`] the
/// records' youngest, landed in more than one batch, each within the cap (`repository.svn_import.flushed_retention`
/// moved). Before, refused `Budget` at the first batch's landing.
#[test]
fn t_c2c_an_import_past_the_greens_retention_cap_lands_a_batch_within_it_at_a_time() {
  let (loaded, flushed) = crate::repository::svn_commit::tests::stored_configured(
    || async move {
      let (svn, _green) = subversion("capped").await;
      let (loaded, _turns) = imported(svn, rewrites(REWRITES, REWRITE_BYTES)).await;
      let flushed = on(|state| {
        count(
          state,
          crate::repository::svn_commit::staging::FLUSHED_RETENTION,
        )
      });
      (loaded.map(|loaded| loaded.youngest), flushed)
    },
    |config| config.caps.green_chain_bytes = SMALL_GREEN_CAP,
  );
  assert_eq!(loaded, Ok(u64::try_from(REWRITES).unwrap_or(u64::MAX)));
  assert!(flushed > 0, "landed in batches within the green's cap");
}

/// A format-2 dump whose revision 1 adds `files` files `f0`.. of about `size` bytes and whose revision 2 rewrites every
/// one of them whole: one revision of `files` paths.
fn one_wide_rewrite(files: usize, size: usize) -> Vec<u8> {
  wide_revisions(files, size, (2, false))
}

/// A format-2 dump of `revisions` revisions of `files` files of about `size` bytes each: revision 1 adds `f0`.. and
/// each later one rewrites them whole, or, where `apart`, every revision adds files of its own (`r<n>-f<i>`).
fn wide_revisions(files: usize, size: usize, (revisions, apart): (usize, bool)) -> Vec<u8> {
  let props = |entries: &[(&str, &str)]| {
    let mut section = String::new();
    for (name, value) in entries {
      section.push_str(&format!(
        "K {}\n{name}\nV {}\n{value}\n",
        name.len(),
        value.len()
      ));
    }
    section.push_str("PROPS-END\n");
    section
  };
  let mut dump =
    String::from("SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000894\n\n");
  let zero = props(&[("svn:date", "2026-11-24T00:00:00.000000Z")]);
  dump.push_str(&format!(
    "Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
    zero.len()
  ));
  for number in 1..=revisions {
    let date = format!("2026-11-24T00:00:00.{number:06}Z");
    let log = format!("r{number}");
    let section = props(&[
      ("svn:author", "alice"),
      ("svn:date", &date),
      ("svn:log", &log),
    ]);
    dump.push_str(&format!(
      "Revision-number: {number}\nProp-content-length: {0}\nContent-length: {0}\n\n{section}\n",
      section.len()
    ));
    for file in 0..files {
      let line = format!("{number}:{file:05}\n");
      let text: String = line.repeat(size / line.len());
      let adds = number == 1 || apart;
      let (action, empty) = if adds {
        ("add", "PROPS-END\n")
      } else {
        ("change", "")
      };
      let props_header = if adds {
        format!("Prop-content-length: {}\n", empty.len())
      } else {
        String::new()
      };
      dump.push_str(&format!(
        "Node-path: {}\nNode-kind: file\nNode-action: {action}\n{props_header}Text-content-length: {}\n\
         Content-length: {}\n\n{empty}{text}\n\n",
        if apart {
          format!("r{number}-f{file}")
        } else {
          format!("f{file}")
        },
        text.len(),
        empty.len() + text.len()
      ));
    }
  }
  dump.into_bytes()
}

/// A format-2 dump continuing a repository at revision 1 with revision 2, which removes the `files` files `f0`..
/// [`wide_revisions`]' first revision added, a row each.
fn wide_removal(files: usize) -> Vec<u8> {
  let section = "K 10\nsvn:author\nV 5\nalice\nK 8\nsvn:date\nV 27\n2026-11-24T00:00:00.000002Z\nK 7\nsvn:log\nV 2\nr2\nPROPS-END\n";
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000894\n\nRevision-number: 2\n\
     Prop-content-length: {0}\nContent-length: {0}\n\n{section}\n",
    section.len()
  );
  for file in 0..files {
    dump.push_str(&format!("Node-path: f{file}\nNode-action: delete\n\n"));
  }
  dump.into_bytes()
}

/// A-920 piece 5 (main's order of 2026-11-25: the released fold's cost). Do: import [`wide_revisions`]' one revision
/// adding [`WIDE_REVISION_FILES`] files, landed; then import [`wide_removal`]'s revision 2 removing every one, whose
/// batch lets go every text from before it. Expect both imports whole. It asserts no step's time, so its history's
/// patience is the lane's (`lane_patience`: ThreadSanitizer's lane ran it past the unscaled 120 s, diag 46018002586).
#[test]
fn t_a920_a_revision_removing_thousands_of_files_imports_whole() {
  let added = wide_revisions(WIDE_REVISION_FILES, WIDE_TEXT_BYTES, (1, false));
  let removed = wide_removal(WIDE_REVISION_FILES);
  let history = move || async move {
    let (svn, _green) = subversion("wide-removal").await;
    let first = imported(svn, added).await.0.map(|loaded| loaded.youngest);
    let second = imported(svn, removed).await.0.map(|loaded| loaded.youngest);
    (first, second)
  };
  let patience = crate::repository::svn_commit::tests::lane_patience();
  let (first, second) =
    crate::repository::svn_commit::tests::stored_patient(history, (|_| {}, patience));
  assert_eq!((first, second), (Ok(1), Ok(2)));
}

/// Shape: the green's retention cap the lone-revision test runs under: below what one revision adding [`WIDE_FILES`]
/// paths reserves of the change index alone.
const TINY_GREEN_CAP: usize = 16 << 10;

/// Shape: the files the lone revision adds, each a few bytes: their paths' change-index entries alone reserve past
/// [`TINY_GREEN_CAP`] (each path's entry is charged twice its bytes, `Green::changes_reservation`; 400 paths reserved
/// just under it).
const WIDE_FILES: usize = 1000;

/// Goal 93 (main's ruling of 2026-11-24 00:49: a lone revision past the cap is refused typed, naming the revision and
/// both numbers). Do: under a green cap of [`TINY_GREEN_CAP`], import [`one_wide_rewrite`] of [`WIDE_FILES`] small
/// files: revision 1 adds them all. Expect: refused at revision 1, what it would reserve past the room it names, no
/// revision landed; on the wire `ImportRefused` with `RetentionPastRoom { revision: 1, reserved, room, landed: 0 }`.
#[test]
fn t_c2c_a_revision_past_the_greens_retention_room_alone_is_refused_naming_it_and_both_numbers() {
  let failed = crate::repository::svn_commit::tests::stored_configured(
    || async move {
      let (svn, _green) = subversion("wide").await;
      let (loaded, _turns) = imported(svn, one_wide_rewrite(WIDE_FILES, 16)).await;
      loaded.err()
    },
    |config| config.caps.green_chain_bytes = TINY_GREEN_CAP,
  );
  let Some(LoadFailed::Uncommitted {
    refusal: Uncommitted::PastRetention { reserved, room },
    revision,
    landed,
  }) = failed.clone()
  else {
    panic!("refused past the green's retention room: {failed:?}");
  };
  assert_eq!((revision, landed), (1, 0));
  assert!(reserved > room, "{reserved} past {room}");
  let wire = svn_refusal_of(DUMP, ROOM, failed.expect("refused"));
  assert_eq!(
    wire,
    Refusal::ImportRefused {
      fault: ImportFault::RetentionPastRoom {
        revision: 1,
        reserved,
        room,
        landed: 0,
      }
    }
  );
}

/// Shape: the new files each of the chain test's revisions adds: a revision's chain entry (about 47 bytes a path)
/// within [`TINY_GREEN_CAP`], two revisions' past it, while their reservations (about 40 bytes a path) stay within it,
/// so the chains' room is the bound met first. (400 paths make an entry of 18,778 bytes, past the room alone.)
const CHAIN_FILES: usize = 190;

/// Shape: the chain test's revisions, each adding [`CHAIN_FILES`] files of its own.
const CHAIN_REVISIONS: usize = 2;

/// Goal 93 (main's order of 2026-11-24 02:25, item 2): a batch's chain entries meet the green chains' cap
/// (`caps.green_chain_bytes`, the partition's merge budget) at its landing. Do: under a cap of [`TINY_GREEN_CAP`],
/// import [`wide_revisions`] of [`CHAIN_REVISIONS`] revisions each adding [`CHAIN_FILES`] small files of its own.
/// Expect: the import whole, its batches each within the chains' room, one landed for it (the import's report,
/// `Loaded::batches`). Without the bound, refused `TableAtCapacity { table: "green_chains" }` at the batch's landing.
#[test]
fn t_c2c_an_import_past_the_chains_room_lands_a_batch_within_it_at_a_time() {
  let loaded = crate::repository::svn_commit::tests::stored_configured(
    || async move {
      let (svn, _green) = subversion("chained").await;
      let (loaded, _turns) = imported(
        svn,
        wide_revisions(CHAIN_FILES, 16, (CHAIN_REVISIONS, true)),
      )
      .await;
      loaded.map(|loaded| (loaded.youngest, loaded.batches.chain))
    },
    |config| config.caps.green_chain_bytes = TINY_GREEN_CAP,
  );
  let Ok((youngest, chain)) = loaded else {
    panic!("not imported whole: {loaded:?}");
  };
  assert_eq!(youngest, u64::try_from(CHAIN_REVISIONS).unwrap_or(u64::MAX));
  assert!(
    chain > 0,
    "a batch landed for its chains' room, in the import's report"
  );
}

/// Shape: the revisions of the batch whose apply the sliced commit test holds to the shard's quantum: past what one
/// quantum applies on any build (a version's apply is tens of microseconds in debug, the quantum a few).
const MANY_REVISIONS: usize = 400;

/// C2 stage C's sliced commit, main's ruling of 2026-11-21 12:43 (the red: an import batch's apply in one step held the
/// shard past its watchdog, git-2000's 2,000 versions). Do: import [`many_revisions`]'s [`MANY_REVISIONS`] revisions,
/// one batch, with the shard's own quantum. Expect: the import whole (every file at the head), its batch landed once,
/// and its apply taken in more than one slice (`repository.import_batch.apply_slices`): no step applies the batch whole.
/// Before, the apply was one loop in the commit's one step.
#[test]
fn t_c2c_a_large_batch_is_applied_a_slice_at_a_time() {
  stored(|| async move {
    let (svn, green) = subversion("sliced").await;
    let before = on(|state| count(state, crate::repository::push::BATCH_APPLY_SLICES));
    let loaded = imported(svn, many_revisions(MANY_REVISIONS))
      .await
      .0
      .map(|loaded| loaded.youngest);
    let last = u64::try_from(MANY_REVISIONS).unwrap();
    assert_eq!(loaded, Ok(last));
    let (slices, flushes, head) = on(|state| {
      (
        count(state, crate::repository::push::BATCH_APPLY_SLICES) - before,
        count(state, crate::repository::svn_commit::staging::FLUSHED_END),
        state.greens.get(&green).map(|engine| engine.head()),
      )
    });
    assert_eq!((flushes, head), (1, Some(last)));
    assert!(slices >= 2, "the batch's apply took {slices} slice(s)");
  });
}

/// Shape: the files the one-wide-revision import adds, each [`WIDE_TEXT_BYTES`]: git-2000's first revision's width and
/// more. A replay's read plan was cubic in them (A-887 part 3's `Increment::replay_reads`): 3,000 held the shard past
/// its window in the batch's first apply. The staging step's judge and commit were quadratic in them (each file's run
/// found by a walk of every run, each file's run counted against every other's, each place searched among every
/// whole's): 6,000 held the shard 1,511 ms in that one step. Its apply measured the post-state a file at a time and
/// each section ran on into the next in one poll: 9,000 held it 1,208 ms.
const WIDE_REVISION_FILES: usize = 9000;

/// Shape: each wide file's bytes, a source file's (about 1 KiB): a text the content store names (A-760).
const WIDE_TEXT_BYTES: usize = 1024;

/// Goal 93 (main's order of 2026-11-24 05:29: git-2000's import over HTTP spun shard 0 1,189 ms in one poll). Do: import
/// [`wide_revisions`]'s one revision adding [`WIDE_REVISION_FILES`] files of [`WIDE_TEXT_BYTES`]. Expect: the import
/// whole, and the shard's longest step (its registry's counted `longest_step_ns`) under its watchdog window. Red at
/// 77397a5f4: the batch's first apply planned its replay's reads over every run, change and whole named (A-887 part 3's
/// cubic `Increment::replay_reads`) in one poll, and the watchdog ended the process (3,480 ms against its 3,480 ms
/// window); green since 5606962eb made the plan n log n. Red again at 6,000 files at a0c46b705: the staging step's
/// judge and commit (`Green::sole_runs`, `alone`, the wholes' and names' searches) took 1,511 ms against the 1,000 ms
/// window (debug); 592 ms once each is a lookup. Red again at 9,000 files at 42589bb44: 1,208 ms, the apply's
/// `Post::len` a walk of every run a file and the staging step and the tail each run on with the section before them in
/// one poll; 473 ms once the post-state's runs are indexed (`RunTable`) and each section yields first.
#[test]
fn t_c2c_a_revision_of_thousands_of_files_imports_with_every_step_under_the_shards_window() {
  // Made before the shard's history begins: the fixture's own work is no step of the import's.
  let dump = wide_revisions(WIDE_REVISION_FILES, WIDE_TEXT_BYTES, (1, false));
  let (loaded, (longest_ns, window_ns), counts) = stored(move || {
    cpu_timed(async move {
      let (svn, _green) = subversion("wide-revision").await;
      let (loaded, _turns) = imported_held(svn, dump).await;
      let counts = wide_counts();
      let (longest_ns, longest_task) = longest_poll();
      print_phases("wide-add");
      eprintln!(
        "wide-add: the longest step {} us ({longest_task})",
        longest_ns / 1000
      );
      (
        loaded.map(|loaded| loaded.youngest),
        (longest_ns, crate::watchdog::own_window_ns()),
        counts,
      )
    })
  });
  assert_eq!(loaded, Ok(1));
  wide_counts_sliced(&counts);
  assert!(
    longest_ns < window_ns,
    "a step of {longest_ns} ns against the shard's window of {window_ns} ns"
  );
}

/// A format-2 dump whose revision 1 adds the directory `trunk` and `files` files `trunk/f0`.. of about `size` bytes, and
/// whose later revisions are `later`'s node records, one revision each (revision 2 the first).
fn wide_trunk(files: usize, size: usize, later: &[String]) -> Vec<u8> {
  let section = |number: usize| {
    let date = format!("2026-11-24T00:00:00.{number:06}Z");
    let log = format!("r{number}");
    format!(
      "K 10\nsvn:author\nV 5\nalice\nK 8\nsvn:date\nV {}\n{date}\nK 7\nsvn:log\nV {}\n{log}\nPROPS-END\n",
      date.len(),
      log.len()
    )
  };
  let revision = |number: usize, nodes: &str| {
    let props = section(number);
    format!(
      "Revision-number: {number}\nProp-content-length: {0}\nContent-length: {0}\n\n{props}\n{nodes}",
      props.len()
    )
  };
  let zero = "K 8\nsvn:date\nV 27\n2026-11-24T00:00:00.000000Z\nPROPS-END\n";
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000894\n\nRevision-number: 0\n\
     Prop-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
    zero.len()
  );
  let mut first = String::from(
    "Node-path: trunk\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n",
  );
  for file in 0..files {
    let line = format!("1:{file:05}\n");
    let text: String = line.repeat(size / line.len());
    first.push_str(&format!(
      "Node-path: trunk/f{file}\nNode-kind: file\nNode-action: add\nProp-content-length: 10\n\
       Text-content-length: {}\nContent-length: {}\n\nPROPS-END\n{text}\n\n",
      text.len(),
      text.len().saturating_add(10)
    ));
  }
  dump.push_str(&revision(1, &first));
  for (at, nodes) in later.iter().enumerate() {
    dump.push_str(&revision(at.saturating_add(2), nodes));
  }
  dump.into_bytes()
}

/// A dump record copying directory `from` at revision `rev` to `to`.
fn copied_dir(to: &str, (from, rev): (&str, u64)) -> String {
  format!(
    "Node-path: {to}\nNode-kind: dir\nNode-action: add\nNode-copyfrom-rev: {rev}\nNode-copyfrom-path: {from}\n\n"
  )
}

/// [`imported_whole_and_stepped`]'s reading: the youngest revision, the longest step, its window, and the copies grafted;
/// and its landing steps' most off the CPU with the large frees its prepare steps made (`staging::returned`) and the
/// fewer of its shard's two kept rooms' reuses (`staging::IncrementBuffer`); and its import batch's measures' large
/// frees on the shard with the commit states they handed the reaper (`ImportBatch::measure_pending`).
type ImportedWholeAndStepped = (
  Result<u64, String>,
  u64,
  u64,
  (u64, u64, u64, u64),
  (u64, u64, u64, (u64, u64, u64, u64)),
);

/// `dump` imported on a store-backed shard: its youngest revision, the shard's longest step and its window, and the
/// copies the green grafted (`Green::copies_grafted`).
fn imported_whole_and_stepped(name: &'static str, dump: Vec<u8>) -> ImportedWholeAndStepped {
  let read = stored(move || {
    cpu_timed(async move {
      let (svn, green) = subversion(name).await;
      let (loaded, _turns) = imported_held(svn, dump).await;
      checkpoints_ended().await;
      let build_units = on(|state| count(state, crate::merge_service::CHECKPOINT_BUILD_UNITS));
      let walk_most = on(|state| {
        count(
          state,
          crate::repository::svn_commit::staging::RECORDING_WALK_MOST_FILES,
        )
      });
      // The most gone paths a build unit noted, or nodes it listed whole beneath a removed directory (A-920).
      let gone_most = on(|state| {
        count(state, crate::repository::svn_commit::BUILD_MOST_GONE_A_UNIT).max(count(
          state,
          crate::repository::svn_commit::BUILD_MOST_LISTED_A_UNIT,
        ))
      });
      let grafted = on(|state| {
        state
          .greens
          .get(&green)
          .map_or(0, |engine| engine.copies_grafted())
      });
      let (longest_ns, longest_task) = longest_poll();
      print_phases(name);
      // Each landing step's most off its CPU, and the steps the allocator handed pages back in (`staging::returned`).
      let off_cpu = on(|state| {
        use crate::repository::svn_commit::staging::{
          ENTRY_INDEX_REUSED, INCREMENT_BUFFER_REUSED, LANDING_OFF_CPU_MOST_NS, returned,
        };
        let back = returned::taken();
        let most = count(state, LANDING_OFF_CPU_MOST_NS);
        // The fewer of the two kept rooms' reuses: both rooms are taken again once a first use has given them back.
        let reused = count(state, INCREMENT_BUFFER_REUSED).min(count(state, ENTRY_INDEX_REUSED));
        // The import batch's commit states handed to the reaper whole at their measures' ends.
        let reaped = count(state, crate::import_batch::COMMITTING_REAPED);
        eprintln!(
          "OFFCPU {name} landing_off_cpu_most_ns={most} returned_steps={} returned_off_ns={} returned_bytes={} \
           slowest_fell_bytes={} slowest_off_ns={} prepare_large_frees={} kept_rooms_reused={reused} \
           measure_large_frees={} committing_reaped={reaped} apply_large_frees={}",
          back.steps,
          back.off_ns,
          back.bytes,
          back.slowest.0,
          back.slowest.1,
          back.prepare_large_frees,
          back.measure_large_frees,
          back.apply_large_frees,
        );
        (
          most,
          back.prepare_large_frees,
          reused,
          (
            back.measure_large_frees,
            reaped,
            back.apply_large_frees,
            count(state, crate::repository::push::VERSION_REAPED),
          ),
        )
      });
      (
        loaded
          .map(|loaded| loaded.youngest)
          .map_err(|failed| format!("{failed:?}")),
        longest_ns,
        crate::watchdog::own_window_ns(),
        (grafted, build_units, walk_most, gone_most),
        longest_task,
        off_cpu,
      )
    })
  });
  // Every run shows its numbers, so a probe judges each against the 1 ms bar, and names what held the longest.
  eprintln!(
    "{name}: youngest {:?}, the longest step {} us of a window of {} us ({}), {} copies grafted, {} checkpoint build \
     units, {} files at most a recording walk unit, {} gone paths at most a build unit",
    read.0,
    read.1 / 1000,
    read.2 / 1000,
    read.4,
    read.3.0,
    read.3.1,
    read.3.2,
    read.3.3
  );
  eprintln!(
    "{name}: a landing step's most off its CPU {} us",
    read.5.0 / 1000
  );
  (read.0, read.1, read.2, read.3, read.5)
}

/// Yields until no checkpoint of the calling shard is taken in turns, at most [`TURN_LIMIT`] times: what a test that
/// reads what a landing's checkpoint did waits for (`merge_service::checkpoint_in_turns`).
async fn checkpoints_ended() {
  for _ in 0..TURN_LIMIT {
    if on(|state| state.merge.checkpointing.is_empty()) {
      return;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// The slicing counts a wide landing moves (A-920), read on the calling shard after its import ([`wide_counts`]).
#[derive(Debug)]
struct WideCounts {
  /// The landing's tail slices (`staging::TAIL_SLICES`).
  tail_slices: u64,
  /// The staging's steps (`staging::STAGING_STEPS`).
  staging_steps: u64,
  /// The version's apply calls (`push::BATCH_APPLY_STEPS`).
  apply_steps: u64,
  /// The landing's unpin slices (`staging::LANDING_UNPIN_SLICES`, 6a).
  unpins: u64,
  /// Its scratch member's release steps (`staging::LANDING_RELEASE_STEPS`, 6a).
  releases: u64,
  /// Its versions' preparation steps (`staging::LANDING_PREPARE_STEPS`, 6b).
  prepares: u64,
  /// Checkpoints begun in a landing's step (`merge_service::CHECKPOINT_BEGUN_INLINE`).
  inline: u64,
  /// Checkpoints taken in turns (`merge_service::CHECKPOINT_IN_TURNS`).
  in_turns: u64,
  /// The import's calls stopped with their slice spent (`svn_import::IMPORT_PAUSES`, 7a).
  pauses: u64,
  /// The import's calls stopped in a revision's close (`svn_import::IMPORT_CLOSE_STEPS`, 7b).
  close_steps: u64,
  /// The yields between the landing's sections (`svn_commit::LANDING_SECTION_YIELDS`, 7c).
  section_yields: u64,
  /// The steps that applied the greens' pending holds (`name_holds::NAME_HOLD_APPLY_STEPS`, 7c).
  hold_steps: u64,
  /// The steps of the green's fold to its readers' floor (`svn_commit::FOLD_STEPS`, 11a).
  fold_steps: u64,
  /// The steps of the walk of the texts the changeset carries (`svn_commit::CARRIED_STEPS`, 11c).
  carried_steps: u64,
  /// The steps of the import's texts handed over to the landing (`svn_commit::HAND_OVER_STEPS`, 13a).
  hand_over_steps: u64,
  /// The landings whose held increments were published ahead of the register's op (`staging::LANDING_PUBLISHED_AHEAD`,
  /// 13b).
  published_ahead: u64,
  /// The most bytes a register op's identity hashed (`push::SEALED_BYTES_MOST`, 13c).
  sealed_most: u64,
  /// What the shard's releases handed the daemon's reaper and dropped in place (`reaper::counts`, the reaper).
  reaped: crate::reaper::ReapCounts,
  /// The greens' pending holds free decisions applied whole (`name_holds::NAME_HOLD_APPLIED_FREEING`).
  freeing_applied: u64,
  /// The steps of its revisions' record encodings (`staging::RECORD_ENCODE_STEPS`).
  encode_steps: u64,
  /// The most entries of a changeset's `Texts` section made between two awaits (`landing::LANDING_TEXT_ENTRIES_MOST`).
  text_entries_most: u64,
}

/// The calling shard's [`WideCounts`] now.
fn wide_counts() -> WideCounts {
  use crate::repository::svn_commit::staging;
  WideCounts {
    tail_slices: on(|state| count(state, staging::TAIL_SLICES)),
    staging_steps: on(|state| count(state, staging::STAGING_STEPS)),
    apply_steps: on(|state| count(state, crate::repository::push::BATCH_APPLY_STEPS)),
    unpins: on(|state| count(state, staging::LANDING_UNPIN_SLICES)),
    releases: on(|state| count(state, staging::LANDING_RELEASE_STEPS)),
    prepares: on(|state| count(state, staging::LANDING_PREPARE_STEPS)),
    inline: on(|state| count(state, crate::merge_service::CHECKPOINT_BEGUN_INLINE)),
    in_turns: on(|state| count(state, crate::merge_service::CHECKPOINT_IN_TURNS)),
    pauses: on(|state| count(state, super::IMPORT_PAUSES)),
    close_steps: on(|state| count(state, super::IMPORT_CLOSE_STEPS)),
    section_yields: on(|state| count(state, crate::repository::svn_commit::LANDING_SECTION_YIELDS)),
    hold_steps: on(|state| count(state, crate::vcs_store::name_holds::NAME_HOLD_APPLY_STEPS)),
    fold_steps: on(|state| count(state, crate::repository::svn_commit::FOLD_STEPS)),
    carried_steps: on(|state| count(state, crate::repository::svn_commit::CARRIED_STEPS)),
    hand_over_steps: on(|state| count(state, crate::repository::svn_commit::HAND_OVER_STEPS)),
    published_ahead: on(|state| count(state, staging::LANDING_PUBLISHED_AHEAD)),
    sealed_most: on(|state| count(state, crate::repository::push::SEALED_BYTES_MOST)),
    reaped: crate::reaper::counts(),
    freeing_applied: on(|state| {
      count(
        state,
        crate::vcs_store::name_holds::NAME_HOLD_APPLIED_FREEING,
      )
    }),
    encode_steps: on(|state| count(state, staging::RECORD_ENCODE_STEPS)),
    text_entries_most: on(|state| {
      count(
        state,
        crate::repository::svn_commit::landing::LANDING_TEXT_ENTRIES_MOST,
      )
    }),
  }
}

/// Holds a wide landing's [`WideCounts`] to its slicing: each part ran in steps, never whole in one; and no free
/// decision applied the greens' pending holds whole (A-920: a staging's release of what it brought applied the
/// revision's 9,000 in one step, 4.72 ms debug; red at 9,000 or more before they were applied a slice a step first).
fn wide_counts_sliced(counts: &WideCounts) {
  wide_landing_sliced(counts);
  wide_landing_stepped(counts);
  wide_import_sliced(counts);
  wide_release_reaped(counts);
  assert_eq!(
    counts.freeing_applied, 0,
    "the greens' pending holds a free decision applied whole"
  );
  // The wide revision's record, 1.2 MB of 9,000 rows, encoded a slice a step (A-920: whole in its check's first step,
  // 3.8 ms debug; red at one step a revision).
  assert!(
    counts.encode_steps > 2,
    "the records encoded in {} step(s)",
    counts.encode_steps
  );
  // The changeset's `Texts` section made an entry a unit between its pieces (A-920: its 9,000 entries made and encoded
  // whole in one step, 2.5 ms debug; red at 9,000).
  let most = counts.text_entries_most;
  assert!(
    most > 0 && most < u64::try_from(WIDE_REVISION_FILES / 4).unwrap(),
    "{most} entries made between two awaits"
  );
}

/// The landing's release of its scratch member frees nothing on the shard (A-920, the reaper): what its units took went
/// to the daemon's reaper, and none was dropped in place. Its maps' labels and child lists live in the arena rather than
/// per-node heap allocations (A-920 unit 0), so what goes to the reaper is the member's remains and its arenas' emptied
/// lists (`handed > 0`, `batches > 0`, `inline == 0`). Red before the reaper: nothing handed, the release's units
/// dropping all of it themselves, one free among them paying the allocator's return of a batch of pages (release probe
/// 17: copy's longest unit p50 1,226-1,302 µs, all of it system time).
fn wide_release_reaped(counts: &WideCounts) {
  let reaped = counts.reaped;
  assert!(
    reaped.handed > 0 && reaped.batches > 0,
    "the releases handed the reaper {reaped:?}"
  );
  assert_eq!(reaped.inline, 0, "dropped in place: {reaped:?}");
}

/// The landing's own parts in steps (A-920 6a, 6b and its checkpoint piece).
fn wide_landing_sliced(counts: &WideCounts) {
  let WideCounts {
    unpins,
    releases,
    prepares,
    inline,
    in_turns,
    ..
  } = counts;
  // Non-vacuity: the landing's unpin of its 9,000 texts and its scratch member's release each ran in slices (A-920 6a:
  // 14.3 and 16.9 ms whole in one step, debug).
  assert!(*unpins > 2, "the landing's unpin took {unpins} slice(s)");
  assert!(
    *releases > 2,
    "its scratch member's release took {releases} step(s)"
  );
  // Non-vacuity: its version made ready for the register's op in steps (A-920 6b: its increment's encoding, its hold and
  // its chain entry's encoding, 3.4, 23.6 and 12.5 ms whole in the entry's one step, debug).
  assert!(
    *prepares > 2,
    "its version's making ready took {prepares} step(s)"
  );
  // The landing's checkpoints are taken in their task's turns, never begun in a landing's step (A-920's checkpoint
  // piece: the first fold and hold steps inline were 16 ms of one poll, debug).
  assert_eq!(*inline, 0, "checkpoints begun in a landing's step");
  assert!(*in_turns > 0, "no checkpoint taken in turns");
}

/// The landing's later parts in steps of their own (A-920 7c, 11a, 11c, 13a and 13b).
fn wide_landing_stepped(counts: &WideCounts) {
  let WideCounts {
    section_yields,
    hold_steps,
    fold_steps,
    carried_steps,
    hand_over_steps,
    published_ahead,
    sealed_most,
    ..
  } = counts;
  // Each of the landing's sections begins a step of its own (A-920 7c: the storing's begin and the carried texts ran in
  // one poll of 31 ms, debug), and the greens' 9,000 holds were applied a slice at a time, never at one free decision.
  assert!(
    *section_yields > 2,
    "the landing yielded {section_yields} time(s) between sections"
  );
  assert!(
    *hold_steps > 2,
    "the greens' holds were applied in {hold_steps} step(s)"
  );
  // The green's fold to its readers' floor a slice a step over the revision's 9,001 paths (A-920 11a: whole in the
  // tail's one step, 7.5-23.4 ms, debug).
  assert!(*fold_steps > 2, "the fold took {fold_steps} step(s)");
  // The texts the changeset carries walked a text put and a row a unit over 9,000 of each (A-920 11c: whole in one
  // step, 12.3 ms, debug).
  assert!(
    *carried_steps > 2,
    "the carried texts' walk took {carried_steps} step(s)"
  );
  // The import's 9,000 texts handed over to the landing a text a unit (A-920 13a: whole in the storing's begin, 10.5
  // ms of one step, debug).
  assert!(
    *hand_over_steps > 2,
    "the texts' hand-over took {hand_over_steps} step(s)"
  );
  // The landing's held increment published ahead of the register's op, the op only recording (A-920 13b: inside it,
  // 5.8 ms of its 10.5, debug).
  assert!(*published_ahead > 0, "no landing published ahead of its op");
  // The register op's identity hashed each chain entry as its 32-byte digest, never its bytes (A-920 13c: the 9,000
  // paths' 431 KB entry hashed whole before, 4.9 ms of the op, debug).
  assert!(
    (1..=SEALED_BOUND).contains(sealed_most),
    "a register op's identity hashed {sealed_most} bytes"
  );
}

/// The import's parse, staging, apply and tail in steps (A-920 7a, goal 93 piece 3).
fn wide_import_sliced(counts: &WideCounts) {
  let WideCounts {
    tail_slices,
    staging_steps,
    apply_steps,
    pauses,
    close_steps,
    ..
  } = counts;
  // The dump parsed an event at a time, its calls stopped as their turn's slice is spent (A-920 7a: a copy slice of 68 KB
  // a call was 3.9-5.3 ms, debug).
  assert!(*pauses > 2, "the import's calls paused {pauses} time(s)");
  // Its revision closed a unit at a time over calls (A-920 7b: `close_revision` whole in one call, 20.4 ms debug).
  assert!(
    *close_steps > 2,
    "the revision's close stopped {close_steps} time(s)"
  );
  // Non-vacuity: the landing's tail ran in slices, so no loop over its texts ran whole in one step.
  assert!(*tail_slices > 2, "the tail took {tail_slices} slice(s)");
  // Non-vacuity: the revision's version was applied a few units a call (goal 93 piece 3), never in one.
  assert!(
    *apply_steps > 2,
    "its version's apply took {apply_steps} call(s)"
  );
  // Non-vacuity: the revision's staging was split, its check, build, reads and judge each a step of its own.
  assert!(
    *staging_steps >= 4,
    "the staging took {staging_steps} step(s)"
  );
}

std::thread_local! {
  /// The longest poll on this thread of a history [`cpu_timed`] times: its wall and its thread-CPU nanoseconds.
  static TIMED_LONGEST: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
  /// That poll's spans in the import's phases, in order (`svn_import::phase`).
  static TIMED_SPANS: std::cell::RefCell<Vec<super::phase::Span>> = const { std::cell::RefCell::new(Vec::new()) };
  /// The longest span of the product's create and of its begin in a timed history's polls, by the wall: reported apart
  /// from the import's turns ([`print_phases`]'s `SETUP` line).
  static SETUP_LONGEST: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// A history whose every poll is timed by the wall clock and by its thread's CPU clock
/// ([`slates_rt::registry::calling_thread_cpu`]), the longest kept in [`TIMED_LONGEST`].
pub(crate) struct CpuTimed<F> {
  /// The history.
  future: std::pin::Pin<Box<F>>,
  /// The phase its last poll ended in, which its next resumes.
  phase: &'static str,
}

impl<F: std::future::Future> std::future::Future for CpuTimed<F> {
  type Output = F::Output;

  fn poll(
    mut self: std::pin::Pin<&mut Self>,
    context: &mut std::task::Context<'_>,
  ) -> std::task::Poll<F::Output> {
    let cpu_ns = || slates_rt::registry::calling_thread_cpu().map_or(0, |reading| reading.spent_ns);
    super::phase::poll_begun(self.phase);
    let (wall_began, cpu_began) = (slates_rt::futures::now_ns(), cpu_ns());
    let polled = self.future.as_mut().poll(context);
    let wall = slates_rt::futures::now_ns().saturating_sub(wall_began);
    let spent = cpu_ns().saturating_sub(cpu_began);
    let (spans, ended) = super::phase::poll_ended();
    self.phase = ended;
    setup_spans(&spans);
    TIMED_LONGEST.with(|longest| {
      if wall > longest.get().0 {
        longest.set((wall, spent));
        TIMED_SPANS.with(|kept| *kept.borrow_mut() = spans);
      }
    });
    polled
  }
}

/// The longest spans of the product's create and begin among `spans`, a poll's, kept in [`SETUP_LONGEST`].
fn setup_spans(spans: &[super::phase::Span]) {
  SETUP_LONGEST.with(|longest| {
    let (mut create, mut begin) = longest.get();
    for (tag, wall, _) in spans {
      match *tag {
        "create" => create = create.max(*wall),
        "begin" => begin = begin.max(*wall),
        _ => {}
      }
    }
    longest.set((create, begin));
  });
}

/// `history` with each of its polls timed by the wall and by its thread's CPU ([`CpuTimed`]; main's order after probe
/// 9: the pulse's longest step is a poll's wall clock, which a preempted or waiting thread stretches as much as held
/// work, so the CPU beside it tells the two apart). Made on the shard that polls it, whose longest so far it clears.
pub(crate) fn cpu_timed<F: std::future::Future>(history: F) -> CpuTimed<F> {
  TIMED_LONGEST.with(|longest| longest.set((0, 0)));
  TIMED_SPANS.with(|kept| kept.borrow_mut().clear());
  SETUP_LONGEST.with(|longest| longest.set((0, 0)));
  let _ = super::phase::release_units_taken();
  CpuTimed {
    future: Box::pin(history),
    phase: "untagged",
  }
}

/// The calling shard's longest poll and the task it polled (`registry::Pulse::longest_polling`, A-920 6b), with the
/// longest a green's checkpoint took in turns, from its first turn to its record (A-579's completion time, which the
/// fold's bounded share past its deadline lengthens; `merge_service::CHECKPOINT_IN_TURNS_LONGEST_NS`), and the longest
/// poll of its history by the wall and by its thread's CPU ([`cpu_timed`]).
pub(crate) fn longest_poll() -> (u64, String) {
  let shard = slates_rt::registry::current_shard().expect("on a shard");
  let checkpoint_ns =
    on(|state| count(state, crate::merge_service::CHECKPOINT_IN_TURNS_LONGEST_NS));
  let (history_wall_ns, history_cpu_ns) = TIMED_LONGEST.with(std::cell::Cell::get);
  slates_rt::registry::with_entry(shard, |entry| {
    (
      entry.pulse.longest_step_ns(),
      format!(
        "{}; the history's longest poll {} us by the wall, {} us of its thread's CPU; a checkpoint's turns took {} us \
         at most",
        entry.pulse.longest_polling(),
        history_wall_ns / 1000,
        history_cpu_ns / 1000,
        checkpoint_ns / 1000
      ),
    )
  })
  .expect("the shard's entry")
}

/// Prints the phases of `name`'s history's longest poll on this thread ([`cpu_timed`]): its spans in the import's
/// phases, in order, each by the wall and by the thread's CPU ([`phases_line`]); then the longest span of the product's
/// create and of its begin, apart (`SETUP <name> create_ns=<n> begin_ns=<n>`), and the release's longest unit.
pub(crate) fn print_phases(name: &str) {
  let longest = TIMED_LONGEST.with(std::cell::Cell::get);
  let spans = TIMED_SPANS.with(|kept| kept.borrow().clone());
  eprintln!("{}", phases_line(name, longest, &spans));
  let (create_ns, begin_ns) = SETUP_LONGEST.with(std::cell::Cell::get);
  eprintln!("SETUP {name} create_ns={create_ns} begin_ns={begin_ns}");
  let unit = super::phase::release_units_taken();
  eprintln!(
    "RELEASE {name} unit_wall_ns={} unit_cpu_ns={} unit_user_ns={} unit_sys_ns={} units={}",
    unit.wall, unit.cpu, unit.user_system.0, unit.user_system.1, unit.units
  );
  print_reaper(name);
}

/// Prints what the calling shard handed its daemon's reaper and what the reaper spent dropping it, apart from the
/// shard's own time: `REAPER <name> handed=<n> batches=<n> inline=<n> reaper_cpu_ns=<n> reaper_user_ns=<n>
/// reaper_sys_ns=<n> reaper_taken=<n>` (A-920, the reaper).
fn print_reaper(name: &str) {
  let shard = crate::reaper::counts();
  let reaper = crate::reaper::spent(slates_rt::registry::current_shard().unwrap_or(0));
  eprintln!(
    "REAPER {name} handed={} batches={} inline={} reaper_cpu_ns={} reaper_user_ns={} reaper_sys_ns={} reaper_taken={}",
    shard.handed,
    shard.batches,
    shard.inline,
    reaper.cpu_ns,
    reaper.user_ns,
    reaper.system_ns,
    reaper.taken
  );
}

/// The line naming the phases of `name`'s history's longest poll (`wall_ns` and `cpu_ns` long), for a probe's parser:
/// `PHASES <name> wall_ns=<n> cpu_ns=<n> spans=<tag>:<wall_ns>:<cpu_ns>,...`, the spans in the order the poll ran
/// them, a phase met twice in a row one span.
fn phases_line(name: &str, (wall_ns, cpu_ns): (u64, u64), spans: &[super::phase::Span]) -> String {
  let spans: Vec<String> = spans
    .iter()
    .map(|(tag, wall, cpu)| format!("{tag}:{wall}:{cpu}"))
    .collect();
  format!(
    "PHASES {name} wall_ns={wall_ns} cpu_ns={cpu_ns} spans={}",
    spans.join(",")
  )
}

/// A wide import's batch measures freed no block of 64 KiB or more on the shard, and handed each commit's state to the
/// reaper whole (`(measure_large_frees, committing_reaped)`; A-920, main's order of 2026-11-28 04:24: a 9,000-file
/// revision's commit state, its 9,216,000-byte post-state among 8 large blocks, 15,250,904 bytes, was dropped on the
/// shard at its measure's end, debug).
fn measure_freed_nothing_large((large, reaped, applied, versions): (u64, u64, u64, u64)) {
  // A landing's apply let each version's run and step go to the reaper whole (A-920, main's ruling of 2026-11-28 08:09:
  // a version's Applying, its read texts' 9,216,000 bytes among them, and its Staged were dropped on the shard, 11
  // blocks of 64 KiB or more for a 9,000-file revision, debug).
  assert_eq!(
    applied, 0,
    "the landings' apply freed {applied} blocks of 64 KiB or more letting versions go"
  );
  assert!(versions > 0, "no version's run was handed to the reaper");
  assert_eq!(
    large, 0,
    "the batch measures freed {large} blocks of 64 KiB or more"
  );
  assert!(reaped > 0, "no commit state was handed to the reaper");
}

/// Goal 93 (main's order of 2026-11-26 after probe 8: no fixture copied or moved a wide tree, so the commit's copies
/// and node moves never ran wide). Do: import [`wide_trunk`]'s revision 1 adding `trunk` and [`WIDE_REVISION_FILES`]
/// files of [`WIDE_TEXT_BYTES`] under it, and a revision 2 copying `trunk` at revision 1 to `branch`. Expect the import
/// whole, a copy grafted (`Green::copies_grafted`), and the shard's longest step under its watchdog window.
#[test]
fn t_a920_a_revision_copying_a_tree_of_thousands_of_files_imports_with_every_step_under_the_shards_window()
 {
  let dump = wide_trunk(
    WIDE_REVISION_FILES,
    WIDE_TEXT_BYTES,
    &[copied_dir("branch", ("trunk", 1))],
  );
  let (loaded, longest_ns, window_ns, (grafted, _, walk_most, _), (_, _, _, measure)) =
    imported_whole_and_stepped("wide-copy", dump);
  assert_eq!(loaded, Ok(2));
  measure_freed_nothing_large(measure);
  // A landing step's most off its CPU is printed (OFFCPU), not asserted: in a debug lib test on a loaded Mac a step is
  // preempted past 84a's 1 ms bar with no page return (1.70 ms with no footprint fall at load 39, and 34.7 ms in the
  // server set's run, 2026-11-28), so main's bare-metal release rounds hold the bar (main's ruling of 2026-11-28 02:42).
  // The fix that ended one free's return of 25-115 MB inside a landing step, the shard's kept increment buffer, is held
  // by its count (`prepare_large_frees`, the move's test). The page-return reading is process-wide.
  assert!(grafted > 0, "no copy grafted");
  // The copy's tree walked a file a unit in its revision's recording (A-920 9a: its 9,000 files in one unit, 23.5-30.6
  // ms, debug).
  assert!(
    walk_most <= 1,
    "a unit of the recording's walk found {walk_most} files"
  );
  assert!(
    longest_ns < window_ns,
    "a step of {longest_ns} ns against the shard's window of {window_ns} ns"
  );
}

/// Goal 93 (as the copy's test). Do: import [`wide_trunk`]'s revision 1, a revision 2 copying `trunk` to `branch`, and
/// a revision 3 moving `trunk` to `moved` (a copy of `trunk` at revision 2, then its delete). Expect the import whole,
/// both copies grafted, the landings' checkpoints built a unit at a time (A-920 8a), and the shard's longest step under
/// its watchdog window.
#[test]
fn t_a920_a_revision_moving_a_tree_of_thousands_of_files_imports_with_every_step_under_the_shards_window()
 {
  let moved = format!(
    "{}Node-path: trunk\nNode-action: delete\n\n",
    copied_dir("moved", ("trunk", 2))
  );
  let dump = wide_trunk(
    WIDE_REVISION_FILES,
    WIDE_TEXT_BYTES,
    &[copied_dir("branch", ("trunk", 1)), moved],
  );
  let (
    loaded,
    longest_ns,
    window_ns,
    (grafted, build_units, walk_most, gone_most),
    (_, large, reused, measure),
  ) = imported_whole_and_stepped("wide-move", dump);
  // A landing's prepare frees no large buffer on its shard: each version's increment encoded into the shard's kept
  // buffer, reserved once at its exact length (A-920, main's ruling of 2026-11-28 01:38: its buffer doubled through 64
  // KiB to 2 MiB, freeing each smaller one, the 512 KiB one inside the step whose footprint fell 29.8 MB, debug).
  // Each of the shard's kept rooms was taken again with its room (its non-vacuity count): the increment's buffer by a
  // later version's encoding, the entry's index by a later entry or import measure.
  assert!(reused > 0, "a kept room was never reused");
  measure_freed_nothing_large(measure);
  assert_eq!(
    large, 0,
    "the landings' prepare steps freed {large} buffers of 64 KiB or more"
  );
  // The move's delete of the trunk walked, noted gone and its paths made ops a path a unit in its build (A-920 9b: the
  // row 13.7 ms and the build's end 6.6 ms for 9,001 paths in one unit each, debug; and its tree listed whole in the
  // row's unit, 2.2 ms, red at 9,000).
  assert!(
    gone_most <= 1,
    "a unit of the move's build noted {gone_most} gone paths"
  );
  // The copies' and the move's trees walked a file a unit in their revisions' recordings (A-920 9a: a copied or
  // deleted tree's 9,000 files in one unit, 21-31 ms, debug).
  assert!(
    walk_most <= 1,
    "a unit of the recordings' walks found {walk_most} files"
  );
  assert_eq!(loaded, Ok(3));
  assert!(grafted >= 2, "{grafted} copies grafted");
  // A checkpoint of the green holding the branch's and the move's trees built a unit at a time, a copied key a unit
  // (A-920 8a: built whole at its begin, 52.5 ms of one checkpoint turn, debug).
  assert!(
    build_units > 2,
    "the checkpoints were built in {build_units} unit(s)"
  );
  assert!(
    longest_ns < window_ns,
    "a step of {longest_ns} ns against the shard's window of {window_ns} ns"
  );
}

/// Shape: the most bytes a register op's identity may hash for one revision's entry (A-920 13c): its spans and its op
/// with the entry as its 32-byte digest, a few hundred bytes, whatever the revision's paths; the 9,000 paths' entry
/// was 431 KB hashed whole before.
const SEALED_BOUND: u64 = 4096;

/// Shape: the files of the trunk [`a_moves_recording_walked_a_node_a_step_finds_the_texts_the_whole_walk_finds`]
/// moves: enough for the walk to stop inside a tree many times, few enough for a quick import.
const WALKED_TRUNK_FILES: usize = 40;

/// The texts of a walk's `found` files by path, each path once (its last).
fn texts_by_path(
  found: Vec<crate::vcs_store::svn_texts::FileText>,
) -> std::collections::BTreeMap<String, slates_svn::index::ContentIdentity> {
  found
    .into_iter()
    .map(|(identity, path)| (path, identity))
    .collect()
}

/// A-920 9a. Do: import [`wide_trunk`]'s trunk of [`WALKED_TRUNK_FILES`] files, a revision 2 copying it and a revision 3
/// moving it (a copy, then the trunk's delete); walk revision 3's rows a node a step, as a recording whose every step is
/// spent walks them (`staging::walked_a_unit_a_step`), and whole (`svn_texts::released_before` at revision 2,
/// `held_after` at 3). Expect: the same texts let go and held, by path: the trunk's every file let go, the moved
/// tree's every file held; and each directory's children read a child a unit, two units a file at least (A-920: a
/// directory listed whole was 1.8 ms of one unit at 9,000 files, debug).
#[test]
fn a_moves_recording_walked_a_node_a_step_finds_the_texts_the_whole_walk_finds() {
  let moved = format!(
    "{}Node-path: trunk\nNode-action: delete\n\n",
    copied_dir("moved", ("trunk", 2))
  );
  let dump = wide_trunk(
    WALKED_TRUNK_FILES,
    WIDE_TEXT_BYTES,
    &[copied_dir("branch", ("trunk", 1)), moved],
  );
  let ((stepped, units), whole) = stored(move || async move {
    let (svn, _green) = subversion("walked-move").await;
    let (loaded, _turns) = imported(svn, dump).await;
    assert_eq!(loaded.map(|loaded| loaded.youngest), Ok(3));
    on(|state| {
      use crate::vcs_store::svn_texts::{held_after, released_before};
      let records = state
        .vcs_stores
        .subversion_records(svn)
        .expect("the records");
      let changes = records.index().changes(3).expect("revision 3").to_vec();
      let stepped =
        crate::repository::svn_commit::staging::walked_a_unit_a_step(records, &changes, (2, 3));
      let whole = (
        texts_by_path(released_before(records, &changes, 2)),
        texts_by_path(held_after(records, &changes, 3)),
      );
      (stepped, whole)
    })
  });
  assert_eq!(stepped, whole, "the texts let go and held");
  assert_eq!(
    (whole.0.len(), whole.1.len()),
    (WALKED_TRUNK_FILES, WALKED_TRUNK_FILES),
    "the trunk's files let go and the moved tree's held"
  );
  // A directory's children read a child a unit, each visited in a unit of its own: two units a file at least. Listed
  // whole, a directory's files took one unit each and the directory one.
  let files = u64::try_from(whole.0.len() + whole.1.len()).unwrap();
  assert!(units >= 2 * files, "{units} units for {files} files");
}

/// The green's head and identity after importing `dump` into a fresh repository named `name`, every build step spent
/// as `spent` says (`staging::BUILD_SPENT`).
fn green_after_import(name: &'static str, dump: Vec<u8>, spent: bool) -> (u64, [u8; 32]) {
  stored(move || async move {
    crate::repository::svn_commit::staging::BUILD_SPENT.with(|cell| cell.set(Some(spent)));
    let (svn, green) = subversion(name).await;
    let (loaded, _turns) = imported(svn, dump).await;
    crate::repository::svn_commit::staging::BUILD_SPENT.with(|cell| cell.set(None));
    assert_eq!(loaded.map(|loaded| loaded.youngest), Ok(3));
    on(|state| {
      let mut engine = state.greens.get_mut(&green).expect("the green");
      (engine.head(), engine.head_identity())
    })
  })
}

/// A-920 9b. Do: import [`wide_trunk`]'s trunk of [`WALKED_TRUNK_FILES`] files, a revision 2 copying it and a revision 3
/// moving it (a copy, then the trunk's delete), once with every build step spent after each unit (the delete's tree
/// noted gone and removed a path a unit) and once with every build whole in one step. Expect: the same green, its head
/// and identity.
#[test]
fn a_moves_build_a_unit_a_step_makes_the_green_its_build_whole_makes() {
  let moved = format!(
    "{}Node-path: trunk\nNode-action: delete\n\n",
    copied_dir("moved", ("trunk", 2))
  );
  let dump = wide_trunk(
    WALKED_TRUNK_FILES,
    WIDE_TEXT_BYTES,
    &[copied_dir("branch", ("trunk", 1)), moved],
  );
  let stepped = green_after_import("built-stepped", dump.clone(), true);
  let whole = green_after_import("built-whole", dump, false);
  assert_eq!(stepped, whole, "the green built a unit a step");
}

/// Shape: the texts-bound red's rewritten file's bytes, and how many rewrites: each rewrite under the batch's texts
/// bound (`staging::texts_bound`, 2 MiB on a 16 KiB page), together many times it.
pub(crate) const BOUNDED_REWRITE_BYTES: usize = 256 << 10;
/// Shape: see [`BOUNDED_REWRITE_BYTES`].
pub(crate) const BOUNDED_REWRITES: usize = 64;

/// The bytes of windows the shard's content store holds (`mem.gauge.vcs_content.stored_bytes`).
fn stored_windows(state: &ShardState) -> u64 {
  state
    .vcs_stores
    .memory_rows()
    .into_iter()
    .find(|(kind, _)| *kind == "mem.gauge.vcs_content.stored_bytes")
    .map_or(0, |(_, bytes)| bytes)
}

/// What an import of [`rewrites`]'s [`BOUNDED_REWRITES`] rewrites of one [`BOUNDED_REWRITE_BYTES`]-byte file into a new
/// repository `name` held and made: its youngest revision, the most windows the content store held after a turn, and
/// the repository's history exported (`history`). With `unbounded`, the batch's texts bound is passed over, as an
/// import was before it (`staging::TEXTS_UNBOUNDED`).
async fn rewrites_imported(
  name: &str,
  unbounded: bool,
) -> (Result<u64, LoadFailed>, u64, Option<(u64, Vec<u8>)>) {
  let (svn, _) = subversion(name).await;
  let unbound = &crate::repository::svn_commit::staging::TEXTS_UNBOUNDED;
  unbound.with(|cell| cell.set(unbounded));
  let mut most = 0_u64;
  let (loaded, _) = imported_sampling(
    svn,
    rewrites(BOUNDED_REWRITES, BOUNDED_REWRITE_BYTES),
    &mut || most = most.max(on(|state| stored_windows(state))),
  )
  .await;
  unbound.with(|cell| cell.set(false));
  (
    loaded.map(|loaded| loaded.youngest),
    most,
    history(svn).await,
  )
}

/// Goal 93 P7 (main 01a20182's ruling of 2026-11-24; w-perf's probe of git-2000: the content store's windows grew with
/// the history, 41 MiB at revision 1 to 426 MiB at revision 2,000, none let go until the import's end, its 2,000
/// revisions one batch, whose texts go only when it lands). Derived bound (`staging::texts_bound`): a batch lands once
/// the texts it carries and the next revision's would pass the changeset store's unit, and the next revision's texts are
/// put as the dump is read, so the import holds at most twice the larger of that unit and its largest revision's texts.
/// Do: import [`rewrites`]'s [`BOUNDED_REWRITES`] rewrites of one [`BOUNDED_REWRITE_BYTES`]-byte file (each rewrite's
/// lines numbered, so no two share a window; about 16 MiB of texts in all) through the shard's own turns, reading the
/// windows the content store holds after each turn's landings; then import it again into another repository with the
/// bound passed over. Expect: both imported to the same youngest revision; the most held at most what is held at the
/// end plus twice the bound; batches landed for their texts (`repository.svn_import.flushed_texts`); and the two
/// repositories' histories, exported whole, the same byte for byte (the oracle: the extra cuts change no revision).
/// Failing first: every rewrite's text held at once, the 64 revisions one batch.
#[test]
fn an_imports_texts_are_held_a_batch_at_a_time_within_their_bound() {
  let (bounded, unbounded, flushed, (bound, at_end)) = stored(|| async move {
    // At one unit (`staging::texts_bound`'s floor): the room forced to it, whatever the device's flush.
    let unit = on(|state| crate::vcs_store::hg_import::segment_bytes(state) as u64);
    let room = &crate::repository::svn_commit::staging::IMPORT_ROOM;
    room.with(|room| room.set(Some(unit)));
    let bounded = rewrites_imported("bounded", false).await;
    let flushed = on(|state| {
      use crate::repository::svn_commit::staging::{FLUSHED_TEXTS, LAND_BATCHES, LAND_FLUSH_NS};
      (
        count(state, FLUSHED_TEXTS),
        count(state, LAND_BATCHES),
        count(state, LAND_FLUSH_NS),
      )
    });
    let unbounded = rewrites_imported("unbounded", true).await;
    room.with(|room| room.set(None));
    let ends = on(|state| (unit, stored_windows(state)));
    (bounded, unbounded, flushed, ends)
  });
  let youngest = u64::try_from(BOUNDED_REWRITES).unwrap_or(u64::MAX);
  assert_eq!((&bounded.0, &unbounded.0), (&Ok(youngest), &Ok(youngest)));
  assert!(
    bounded.1 <= at_end.saturating_add(bound.saturating_mul(2)),
    "held at most {} bytes of windows after a turn, {at_end} at the end, the bound {bound}",
    bounded.1
  );
  let (flushed, landed, flush_ns) = flushed;
  assert!(flushed > 0, "batches landed for their texts");
  assert!(
    landed > flushed && flush_ns > 0,
    "each batch's stages timed (`repository.svn_import.land_batches` {landed}, `land_flush_ns` {flush_ns})"
  );
  assert!(
    bounded.2 == unbounded.2,
    "the same history with and without the texts bound"
  );
}

/// The batches an import of [`rewrites`]'s rewrites into a new repository `name` landed, its texts bound derived from a
/// durable flush forced to what copies `flush_units` of the changeset store's unit at the profile's memcpy rate, and its
/// admitted room forced to `room_units` units (`staging::FLUSH_NS`, `staging::IMPORT_ROOM`; none, no room but the
/// largest): with the youngest revision it reached.
async fn batches_at(
  name: &str,
  (flush_units, room_units): (u64, Option<u64>),
) -> (u64, Result<u64, LoadFailed>) {
  use crate::repository::svn_commit::staging::{FLUSH_NS, IMPORT_ROOM, LAND_BATCHES};
  let (unit, memcpy) = on(|state| {
    (
      crate::vcs_store::hg_import::segment_bytes(state) as u64,
      state.config.memcpy_bytes_per_second.max(1),
    )
  });
  let flush_ns =
    u64::try_from(u128::from(flush_units * unit) * 1_000_000_000 / u128::from(memcpy)).unwrap();
  FLUSH_NS.with(|forced| forced.set(Some(flush_ns.max(1))));
  IMPORT_ROOM.with(|room| room.set(Some(room_units.map_or(u64::MAX, |units| units * unit))));
  let before = on(|state| count(state, LAND_BATCHES));
  let (youngest, _, _) = rewrites_imported(name, false).await;
  let landed = on(|state| count(state, LAND_BATCHES)) - before;
  FLUSH_NS.with(|forced| forced.set(None));
  IMPORT_ROOM.with(|room| room.set(None));
  (landed, youngest)
}

/// Shape: the bound's flush, in units the profile copies in it, the rent-or-buy reds compare: one, a few, many.
const ONE_UNIT: u64 = 1;
/// Shape: see [`ONE_UNIT`].
const FOUR_UNITS: u64 = 4;
/// Shape: see [`ONE_UNIT`].
const MANY_UNITS: u64 = 64;

/// Goal 93 P7 (main's ruling of 2026-11-25: a batch's texts bound rent or buy, `clamp(F x M, U, R)`, so the 40% P7's
/// one-unit bound cost in durable flushes is bought back with the profile's own price of a byte). Do: import
/// [`rewrites`]'s rewrites three times, the device's durable flush forced to what the profile's memcpy rate copies of one
/// unit, then of [`FOUR_UNITS`], the room past either. Expect every import whole, and fewer batches as the flush rises:
/// at four units fewer than at one. Red before: the bound one unit whatever the flush, as many batches either way.
#[test]
fn an_imports_batches_fall_as_its_durable_flush_buys_more_bytes() {
  let ((one, one_youngest), (four, four_youngest)) = stored(|| async move {
    (
      batches_at("one-unit", (ONE_UNIT, None)).await,
      batches_at("four-units", (FOUR_UNITS, None)).await,
    )
  });
  let youngest = u64::try_from(BOUNDED_REWRITES).unwrap_or(u64::MAX);
  assert_eq!((one_youngest, four_youngest), (Ok(youngest), Ok(youngest)));
  println!("svn_import: batches at a flush of one unit {one}, of four units {four}");
  assert!(
    four < one,
    "fewer batches as the flush buys more bytes: {four} at four units, {one} at one"
  );
}

/// Goal 93 P7 (main's ruling of 2026-11-25: the rent-or-buy bound capped by the import's admitted room, so a loaded
/// shard's import keeps its batches small). Do: import [`rewrites`]'s rewrites twice with the flush forced to what copies
/// [`MANY_UNITS`] units (more than all its texts): once in a room of [`FOUR_UNITS`] units (its half the cap), once with no
/// room but the largest. Expect both whole, and more batches in the room: it bounds the batch where it is the smaller. Red before: the
/// room never consulted, as many batches either way.
#[test]
fn an_imports_room_bounds_its_batch_where_it_is_smaller() {
  let ((capped, capped_youngest), (free, free_youngest)) = stored(|| async move {
    (
      batches_at("capped", (MANY_UNITS, Some(FOUR_UNITS))).await,
      batches_at("free", (MANY_UNITS, None)).await,
    )
  });
  let youngest = u64::try_from(BOUNDED_REWRITES).unwrap_or(u64::MAX);
  assert_eq!(
    (capped_youngest, free_youngest),
    (Ok(youngest), Ok(youngest))
  );
  println!(
    "svn_import: batches at a flush of {MANY_UNITS} units in a room of four {capped}, in no room {free}"
  );
  assert!(
    capped > free,
    "the room of four units cuts more batches: {capped} in it, {free} without"
  );
}

/// Shape: the bound, in units of the changeset store, the arena give-back test imports at: a batch of a few units, far
/// fewer than the import's texts.
const GIVE_BACK_UNITS: u64 = 2;

/// Goal 93 P7 (main's ruling of 2026-11-25: A-742's rule, freed memory returns to the OS, for the content arena under an
/// import; at git-2000 the bound arm's daemon held 268 MB of the arena resident, 204 MB of it free pages the idle purge
/// never reached, against 2.3 MB of live texts). Do: import [`rewrites`]'s rewrites (16 MiB of texts) at a bound of
/// [`GIVE_BACK_UNITS`] units (its flush forced, `staging::FLUSH_NS`), publishing the shard after each turn as its period
/// would (so a landed batch's let-go windows, deferred while a published image names them, are released); read the
/// content arena's resident free bytes as the import ends, as `slates status` reports them
/// (`mem.gauge.content.arena_resident_free_bytes`). Expect the import whole, and the resident free bytes within the
/// bound and one give-back slice (`daemon::purge_slice_blocks` blocks of the discard size), what a next batch refills;
/// counted `repository.svn_import.purged_past_bound_bytes`. Red before: every released batch's texts still resident.
#[test]
fn an_imports_arena_keeps_no_more_resident_free_than_its_bound() {
  let (youngest, resident_free, keep, purged) = stored(|| async move {
    imported_giving_back(
      |state| {
        let _ = crate::verbs::publish_shard(state);
      },
      |state| state.store.content.arena().resident_free_bytes() as u64,
    )
    .await
  });
  let expected = u64::try_from(BOUNDED_REWRITES).unwrap_or(u64::MAX);
  assert_eq!(youngest, Ok(expected), "the import whole");
  println!(
    "svn_import: the arena resident free {resident_free} B as the import ended (keep {keep} B), {purged} B given back"
  );
  assert!(
    resident_free <= keep,
    "{resident_free} B resident and free in the arena, past the bound and a slice, {keep} B"
  );
}

/// Goal 93 P7 (main's ruling of 2026-11-25, round 1's settled reading: the arena's resident free 103.7 MB over the
/// bound's 91.9 once a publication had released the import's deferred texts). Do: import as
/// [`an_imports_arena_keeps_no_more_resident_free_than_its_bound`] does, and at each turn's publication, which releases
/// the let-go texts a published image named (A-64), read the arena's resident free bytes in the same step, as the
/// storage test's settled reading does once the import's deferred bytes are zero. Expect publications that released
/// deferred bytes, and after each the resident free bytes within the bound and one give-back slice: the purge has its
/// turn past the keep when a publication releases frees. Red before: the released texts resident and free past the keep
/// until a later batch's tail or an idle pass. Since 2026-11-28 (main's ruling of 09:36) every publication's release is
/// read where it is given back (`staging::DEFERRED_RELEASES`, the most resident free after each), the daemon's own
/// sweep's too: a release the sweep made between two turns' publications left the turns' count short.
#[test]
fn an_imports_arena_holds_its_keep_once_a_publication_releases_its_deferred_texts() {
  use crate::repository::svn_commit::staging::{DEFERRED_RELEASES, returned};
  let (youngest, (releases, most), keep, _) = stored(|| async move {
    on(|_| returned::take_most_after_release());
    let (youngest, (), keep, purged) = imported_giving_back(
      |state| {
        let _ = crate::verbs::publish_shard(state);
      },
      |_| (),
    )
    .await;
    // Every publication's release counted where it is given back, the turns' and the daemon's own sweep's alike, so
    // what the test reads does not hang on which publication finds the deferred texts first (main's ruling of
    // 2026-11-28 09:36).
    let read = on(|state| {
      (
        count(state, DEFERRED_RELEASES),
        returned::take_most_after_release(),
      )
    });
    (youngest, read, keep, purged)
  });
  let expected = u64::try_from(BOUNDED_REWRITES).unwrap_or(u64::MAX);
  assert_eq!(youngest, Ok(expected), "the import whole");
  println!(
    "svn_import: {releases} publications released deferred texts; the arena resident free after one at most {most} B (keep {keep} B)"
  );
  assert!(
    releases > 0,
    "publications released the import's deferred texts"
  );
  assert!(
    most <= keep,
    "{most} B resident and free in the arena after a publication released deferred texts, past the keep {keep} B"
  );
}

/// Goal 93 P7 (main's ruling of 2026-11-25: [`an_imports_arena_keeps_no_more_resident_free_than_its_bound`] failed once
/// in a full parallel run, 4,587,520 B against a keep of 4,210,688, and passed alone). Its daemon is its own, so no
/// other test moves its arena; what a loaded run changes is when the daemon's own idle sweep publishes, and a sweep pass
/// that finds frees deferred publishes, releasing them (A-64). Do: import as that test does, publishing at each turn
/// until a turn finds frees deferred and never after, so the batches' let-go texts stay deferred past the last tail;
/// then run a sweep pass (`daemon::seal_idle_content`) and read the arena's resident free bytes. Expect the pass
/// released deferred bytes, and the resident free bytes within the bound and one give-back slice. Red before
/// `give_back_released` (6e002e057's tree with its call taken out): the sweep released 1,048,576 B and left 4,939,776
/// resident and free against a keep of 4,202,496, the flake's size; now 786,432.
///
/// Settled since 2026-11-28 (main's rulings of 09:36 and 12:32): the daemon's own sweep, on its timer, often published
/// first and released the deferred texts before the test's pass, which then released none (`released 0 B`: 2 of 2 alone
/// at e1501bb1b, w-shared's logs; 3 of 3 alone here), and at load 186 it once read 4,325,376 B against 4,210,688. The
/// keep holds where the product promises it: a release is given back past a held keep (the sibling,
/// [`an_imports_arena_holds_its_keep_once_a_publication_releases_its_deferred_texts`]), and with none held (an idle purge
/// cleared it) the release is given back at idle, never in the release's own step, which would be a large free inside
/// a step; so after a tail the bound holds once the sweep settles, not at the tail (5,898,240 and 6,422,528 B resident
/// free right after a release with no keep held, 0 to 786,432 B once settled). The test now forces the daemon-first
/// publication, runs sweep passes until one ends `PassEnd::Settled` (a count of passes, not a time), and holds the
/// resident free bytes to the keep there; its non-vacuity is the releases counted over the import
/// (`staging::DEFERRED_RELEASES`). Red: the earlier form with that publication forced, `released 0 B`, 2 of 2.
#[test]
fn an_imports_arena_holds_its_keep_when_the_sweep_publishes_after_its_last_tail() {
  use crate::repository::svn_commit::staging::DEFERRED_RELEASES;
  let (youngest, (releases, settled, resident_free, left), keep) = stored(|| async move {
    let mut deferring = false;
    let (youngest, (), keep, _) = imported_giving_back(
      |state| {
        deferring |= state.store.content.arena().deferred_bytes() > 0;
        if !deferring {
          let _ = crate::verbs::publish_shard(state);
        }
      },
      |_| (),
    )
    .await;
    // The daemon's own idle sweep publishing first, as a loaded run's does (forced, so the case is in every run).
    on(|state| {
      let _ = crate::verbs::publish_shard(state);
    });
    // Sweep passes until one settles the arena: a count of passes, never a time (main's ruling of 2026-11-28 12:32).
    let mut settled = false;
    for _ in 0..TURN_LIMIT {
      if crate::daemon::seal_idle_content().await == crate::daemon::PassEnd::Settled {
        settled = true;
        break;
      }
    }
    let read = on(|state| {
      (
        count(state, DEFERRED_RELEASES),
        state.store.content.arena().resident_free_bytes() as u64,
        (
          state.store.content.arena().deferred_bytes() as u64,
          count(state, "arena.deferred_kept_for_left_out"),
        ),
      )
    });
    (youngest, (read.0, settled, read.1, read.2), keep)
  });
  let expected = u64::try_from(BOUNDED_REWRITES).unwrap_or(u64::MAX);
  assert_eq!(youngest, Ok(expected), "the import whole");
  println!(
    "svn_import: {releases} publications released deferred texts over the import; the arena resident free \
     {resident_free} B once the sweep settled (keep {keep} B); deferred left {} B, kept for left-out records {} times",
    left.0, left.1
  );
  assert!(
    releases > 0,
    "a publication released the import's deferred texts"
  );
  assert!(settled, "the sweep settled within {TURN_LIMIT} passes");
  assert!(
    resident_free <= keep,
    "{resident_free} B resident and free once the sweep settled, past the keep {keep} B"
  );
}

/// The give-back tests' import: [`rewrites`]'s rewrites at a bound of [`GIVE_BACK_UNITS`] units (the flush forced),
/// `publish` run on the shard after each turn (the shard's publication, as its period would), then `then` run on the
/// shard as the import ends. Its youngest revision, what `then`
/// read, the keep (the bound and one give-back slice), and the bytes the batches gave back past the bound.
async fn imported_giving_back<R>(
  mut publish: impl FnMut(&mut crate::state::ShardState),
  then: impl FnOnce(&mut crate::state::ShardState) -> R,
) -> (Result<u64, LoadFailed>, R, u64, u64) {
  use crate::repository::svn_commit::staging::{FLUSH_NS, PURGED_PAST_BOUND};
  let (svn, _) = subversion("given-back").await;
  let (unit, memcpy) = on(|state| {
    (
      crate::vcs_store::hg_import::segment_bytes(state) as u64,
      state.config.memcpy_bytes_per_second.max(1),
    )
  });
  let flush_ns =
    u64::try_from(u128::from(GIVE_BACK_UNITS * unit) * 1_000_000_000 / u128::from(memcpy)).unwrap();
  FLUSH_NS.with(|forced| forced.set(Some(flush_ns.max(1))));
  let (loaded, _) = imported_sampling(
    svn,
    rewrites(BOUNDED_REWRITES, BOUNDED_REWRITE_BYTES),
    &mut || on(&mut publish),
  )
  .await;
  FLUSH_NS.with(|forced| forced.set(None));
  on(|state| {
    let slice =
      crate::daemon::purge_slice_blocks(state) as u64 * state.config.discard_from_bytes as u64;
    (
      loaded.map(|loaded| loaded.youngest),
      then(state),
      GIVE_BACK_UNITS * unit + slice,
      count(state, PURGED_PAST_BOUND),
    )
  })
}

/// Shape: the contended-flush test's look at the import, between its waits.
const LOOK_NS: u64 = 10_000_000;

std::thread_local! {
  /// Whether the contended-flush test's hog still holds its shard.
  static HOGGING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Holds the shard `hold_ns` at a time without yielding, then yields, until [`HOGGING`] is cleared: what else a shard
/// runs while a landing awaits the store, so the landing resumes late.
async fn hog(hold_ns: u64) {
  while HOGGING.with(std::cell::Cell::get) {
    let began = slates_rt::futures::now_ns();
    while slates_rt::futures::now_ns().saturating_sub(began) < hold_ns {
      std::hint::spin_loop();
    }
    slates_rt::futures::yield_now().await;
  }
}

/// Goal 93 P7 (main's ruling of 2026-11-25: the rent-or-buy bound's `F` is the store's own durable flush, not a
/// landing's await, which holds whatever the shard ran meanwhile, the owner's queue and the writes before the flush,
/// and so overstates it, enlarging the bound past rent or buy). Do: import `full.dump` alone and take the shard's
/// measured flush as the hold; on the shard, that flush forgotten, run a hog that holds it a hold between yields, and
/// import `full.dump` again beside it, so every answer its batch's landing awaits resumes late; once the batch's
/// changeset is durable, read the shard's `F` and that landing's await (as the task awaited it), then stop the hog.
/// Expect the import whole, and `F` under the await it is part of: the store's own flush, whatever else the shard ran,
/// judged against the batch's own await rather than a time, so a loaded machine's slow flush is no failure. Red before:
/// `F` the landing's await itself, equal to it (46,015,129,583 ns beside the hog).
#[test]
fn an_imports_durable_flush_is_the_stores_own_not_its_await() {
  use crate::repository::svn_commit::staging::{
    LANDING_AWAITED_NS, durable_flush_ns, forget_durable_flush,
  };
  let (flush_ns, awaited, youngest, hold_ns) = stored(|| async move {
    // Derived: the hold is the device's flush as this shard measures it alone: the hogged landing's await then holds
    // its flush and at least a hold, so `F`, the flush alone, is under it, and `F` read as the await is equal to it;
    // every step of the import waits a hold, so a hold of a flush keeps the test's time near the import's own, far
    // under the shard's watchdog window.
    let (calm, _) = subversion("calm").await;
    forget_durable_flush();
    let _ = imported(calm, FULL).await;
    let hold_ns = durable_flush_ns().expect("the shard's flush measured alone");
    let (svn, _) = subversion("contended").await;
    forget_durable_flush();
    HOGGING.with(|hogging| hogging.set(true));
    let hogging = slates_rt::futures::spawn(hog(hold_ns)).expect("the hog's task");
    slates_rt::futures::detach(hogging).expect("detached");
    let importing = slates_rt::futures::spawn(async move {
      let _ = imported(svn, FULL).await;
    })
    .expect("the import's task");
    slates_rt::futures::detach(importing).expect("detached");
    while durable_flush_ns().is_none() {
      slates_rt::futures::sleep(LOOK_NS).await.expect("slept");
    }
    let flush_ns = durable_flush_ns();
    let awaited = LANDING_AWAITED_NS.with(std::cell::Cell::get).unwrap_or(0);
    HOGGING.with(|hogging| hogging.set(false));
    let mut youngest = 0;
    while youngest < FULL_LAST {
      slates_rt::futures::sleep(LOOK_NS).await.expect("slept");
      youngest = history(svn).await.map_or(0, |(youngest, _)| youngest);
    }
    (flush_ns, awaited, youngest, hold_ns)
  });
  println!(
    "svn_import: F {flush_ns:?} ns, the landing awaited {awaited} ns, the shard held {hold_ns} ns at a time"
  );
  assert_eq!(youngest, FULL_LAST, "the import whole");
  let flush_ns = flush_ns.expect("a flush measured");
  assert!(
    flush_ns < awaited,
    "F {flush_ns} ns, the store's own flush, not the landing's await of {awaited} ns"
  );
}

/// Shape: the appends oracle's revisions, its file's first text, and each append: every text the one before with more
/// bytes after it, so consecutive revisions hold the same opening windows (windows are named by their bytes).
const APPEND_REVISIONS: usize = 12;
/// Shape: see [`APPEND_REVISIONS`].
const APPEND_FIRST_BYTES: usize = 300 << 10;
/// Shape: see [`APPEND_REVISIONS`].
const APPEND_BYTES: usize = 7_001;

/// A format-2 dump of `revisions` revisions after revision 0: revision 1 adds file `f` holding `first` bytes of noise,
/// and each later one rewrites it whole as the same noise `step` bytes longer: an append, whose text shares every whole
/// window of the one before.
fn appends(revisions: usize, first: usize, step: usize) -> Vec<u8> {
  let props = |entries: &[(&str, &str)]| {
    let mut section = String::new();
    for (name, value) in entries {
      section.push_str(&format!(
        "K {}\n{name}\nV {}\n{value}\n",
        name.len(),
        value.len()
      ));
    }
    section.push_str("PROPS-END\n");
    section
  };
  let mut dump =
    b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000910\n\n".to_vec();
  let zero = props(&[("svn:date", "2026-11-25T00:00:00.000000Z")]);
  dump.extend_from_slice(
    format!(
      "Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
      zero.len()
    )
    .as_bytes(),
  );
  for number in 1..=revisions {
    let date = format!("2026-11-25T00:00:00.{number:06}Z");
    let log = format!("r{number}");
    let section = props(&[
      ("svn:author", "alice"),
      ("svn:date", &date),
      ("svn:log", &log),
    ]);
    let text = crate::test_store::noise(first + (number - 1) * step);
    dump.extend_from_slice(
      format!(
        "Revision-number: {number}\nProp-content-length: {0}\nContent-length: {0}\n\n{section}\n",
        section.len()
      )
      .as_bytes(),
    );
    let (action, empty) = if number == 1 {
      ("add", "PROPS-END\n")
    } else {
      ("change", "")
    };
    let props_header = if number == 1 {
      format!("Prop-content-length: {}\n", empty.len())
    } else {
      String::new()
    };
    dump.extend_from_slice(
      format!(
        "Node-path: f\nNode-kind: file\nNode-action: {action}\n{props_header}Text-content-length: {}\n\
         Content-length: {}\n\n{empty}",
        text.len(),
        empty.len() + text.len()
      )
      .as_bytes(),
    );
    dump.extend_from_slice(&text);
    dump.extend_from_slice(b"\n\n");
  }
  dump
}

/// What an import of [`appends`] into a new repository `name` made, its texts bound `bound` where set (`staging::
/// TEXTS_BOUND`), or passed over where none (`staging::TEXTS_UNBOUNDED`): its youngest revision, the batches it landed
/// for their texts, and its history exported whole.
async fn appends_imported(
  name: &str,
  bound: Option<u64>,
) -> (Result<u64, LoadFailed>, u64, Option<(u64, Vec<u8>)>) {
  let staging = &crate::repository::svn_commit::staging::TEXTS_BOUND;
  let unbound = &crate::repository::svn_commit::staging::TEXTS_UNBOUNDED;
  staging.with(|cell| cell.set(bound));
  unbound.with(|cell| cell.set(bound.is_none()));
  let before = on(|state| count(state, crate::repository::svn_commit::staging::FLUSHED_TEXTS));
  let (svn, _) = subversion(name).await;
  let (loaded, _) = imported(
    svn,
    appends(APPEND_REVISIONS, APPEND_FIRST_BYTES, APPEND_BYTES),
  )
  .await;
  staging.with(|cell| cell.set(None));
  unbound.with(|cell| cell.set(false));
  let flushed =
    on(|state| count(state, crate::repository::svn_commit::staging::FLUSHED_TEXTS)) - before;
  (
    loaded.map(|loaded| loaded.youngest),
    flushed,
    history(svn).await,
  )
}

/// Main's oracle of 2026-11-24 (TSan diag 45557094379: on a Linux runner's texts bound, a revision changing a text an
/// earlier batch landed was refused `Unstored`, the landed text's let-go taking the windows the later text shared). Do:
/// import [`appends`]'s [`APPEND_REVISIONS`] appends to one file with a texts bound of one byte, so a batch lands before
/// every revision while the next revision's text is put; then import it again with the bound passed over, one batch.
/// Expect: both at the last revision, the first cut before every revision but the first, and the two histories,
/// exported whole, the same byte for byte. Red before: the second revision refused `Unstored`.
#[test]
fn an_import_cut_before_every_revision_is_the_import_uncut() {
  let (cut, uncut) = stored(|| async move {
    let cut = appends_imported("appends-cut", Some(1)).await;
    let uncut = appends_imported("appends-uncut", None).await;
    (cut, uncut)
  });
  let youngest = u64::try_from(APPEND_REVISIONS).unwrap_or(u64::MAX);
  assert_eq!((&cut.0, &uncut.0), (&Ok(youngest), &Ok(youngest)));
  assert_eq!(
    cut.1,
    youngest - 1,
    "a batch landed before every revision but the first"
  );
  assert_eq!(uncut.1, 0, "the uncut import was one batch");
  assert!(
    cut.2.is_some() && cut.2 == uncut.2,
    "the same history cut and uncut"
  );
}

/// Main's ruling (B) of 2026-11-24, the case no scoped pin covered: a landed text's let-go by another party between the
/// import's steps (a client's commit landing between two batches, a reader's give-back), while the import holds texts it
/// put and has not landed. Do: import [`appends`] cut before every revision, and before each of the import's turns let go
/// every text it has put so far, as a landed text's let-go would (`name_holds::let_go_landed_texts`); then import it
/// again uncut with no let-go. Expect: both at the last revision, the same history byte for byte, windows kept for their
/// unlanded holders (`kept_unlanded` moved) and none found let go as they were pinned (`pinned_away` 0). Red before: the
/// let-go took the open batch's unlanded texts and the windows the next revision shared, and the import was refused.
#[test]
fn a_let_go_between_an_imports_batches_keeps_its_unlanded_texts() {
  let texts: Vec<[u8; 32]> = (1..=APPEND_REVISIONS)
    .map(|number| {
      crate::repository::svn_commit::tests::identity(&crate::test_store::noise(
        APPEND_FIRST_BYTES + (number - 1) * APPEND_BYTES,
      ))
    })
    .collect();
  let (cut, uncut, (kept, away)) = stored(move || async move {
    let staging = &crate::repository::svn_commit::staging::TEXTS_BOUND;
    staging.with(|cell| cell.set(Some(1)));
    let (svn, _) = subversion("let-go-between").await;
    let (loaded, _) = imported_sampling(
      svn,
      appends(APPEND_REVISIONS, APPEND_FIRST_BYTES, APPEND_BYTES),
      &mut || {
        on(|state| crate::vcs_store::name_holds::let_go_landed_texts(state, &texts));
      },
    )
    .await;
    staging.with(|cell| cell.set(None));
    let cut = (loaded.map(|loaded| loaded.youngest), history(svn).await);
    let counters = on(|state| {
      state
        .vcs_stores
        .content()
        .map(|content| {
          (
            content.counters().kept_unlanded,
            content.counters().pinned_away,
          )
        })
        .unwrap_or_default()
    });
    let uncut = appends_imported("let-go-uncut", None).await;
    (cut, (uncut.0, uncut.2), counters)
  });
  let youngest = u64::try_from(APPEND_REVISIONS).unwrap_or(u64::MAX);
  assert_eq!((&cut.0, &uncut.0), (&Ok(youngest), &Ok(youngest)));
  assert!(
    cut.1.is_some() && cut.1 == uncut.1,
    "the same history with let-goes between batches"
  );
  assert!(kept > 0, "windows kept for their unlanded holders");
  assert_eq!(away, 0, "no window found let go as it was pinned");
}
