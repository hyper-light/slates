//! Durability and cleanup under host failures (§4.15 steps 6–9; AUD-29-05): a landing reports every
//! directory it could not open or sync, a media barrier the grant asked for that failed, and every entry of
//! its own it could not remove; it advances only entries that reached the durability boundary, so the rest
//! stay in the volume's overlay, a resume syncs and advances them, and no private work is lost.
//!
//! Until 2026-09-29 a directory that failed to open was skipped with the directories reported synced; a
//! sync failure that was not crash-like (a full disk) still let every entry advance out of the overlay; the
//! sweep's failures counted zero; and a temporary a failed write could not remove was dropped unreported
//! (docs/bugs/2026-09-29-a-landing-advanced-entries-it-had-not-made-durable.md).
//!
//! Faults are armed on the simulated host ([`SimHost::fail`]): a verb, a path prefix, the host's answer
//! and how many calls it answers so.

// Test harness code: an unwrap here is a failed test, which is what it should be.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use slates_land::engine::{
  BatchBudget, Degradation, HostSlot, LandingReport, LandingRequest, LandingState, LandingTarget,
  Observer, Outcome, SkipReason, Unobserved, batch_budget, begin_landing, derive_batch_budget,
};
use slates_land::grant::{GrantScope, Surface};
use slates_land::manifest::LandingEntry;
use slates_land::verdict::ConflictClass;
use slates_mem::arena::ChunkArena;
use slates_mem::region::Region;
use slates_vfs::base::BaseConfig;
use slates_vfs::host::sim::{SimHost, SimVerb};
use slates_vfs::host::{HostError, HostFs, OsCode};
use slates_vfs::volume::{Store, StoreConfig, Volume};

mod common;
use common::{
  LARGE, LEASE_HOLDER, Session, Setup, TERM_NS, config, mkdir, request, store, target_lease_key,
  write_file,
};

/// Format: `ENOSPC` on Linux and macOS — a full disk, which a landing survives (not crash-like).
const ENOSPC: i32 = 28;
/// Format: `EACCES` on Linux and macOS — a removal the host refuses.
const EACCES: i32 = 13;

fn overlay(host: &mut SimHost, store: &mut Store) -> Volume {
  // The base tree predates the mount (`common::SETTLED_NS`).
  host.advance_ns(common::SETTLED_NS);
  let root = host.root();
  let facts = host.facts(root).unwrap();
  Volume::create_overlay(
    store,
    config(),
    BaseConfig {
      root,
      facts,
      large_class_bytes: LARGE,
    },
  )
  .unwrap()
}

fn root_target(host: &mut SimHost) -> LandingTarget {
  LandingTarget {
    dir: host.root(),
    key: "/".into(),
  }
}

/// A disk with a file in each of `/a` and `/b`, and an overlay that replaces both.
fn two_directories() -> (SimHost, Store, Volume) {
  let mut host = SimHost::new();
  host.mkdir("/a");
  host.replace_file("/a/x", b"old x");
  host.mkdir("/b");
  host.replace_file("/b/y", b"old y");
  let mut store = store();
  let mut vol = overlay(&mut host, &mut store);
  write_file(&mut vol, &mut host, &mut store, "/a/x", b"new x");
  write_file(&mut vol, &mut host, &mut store, "/b/y", b"new y");
  (host, store, vol)
}

/// One landing session over a history: the host, the volume and its store, the target and the grants.
struct History {
  host: SimHost,
  store: Store,
  vol: Volume,
  target: LandingTarget,
  session: Session,
}

impl History {
  fn new((mut host, store, vol): (SimHost, Store, Volume)) -> History {
    let target = root_target(&mut host);
    History {
      host,
      store,
      vol,
      target,
      session: Session::new(),
    }
  }

  fn setup(&mut self) -> Setup<'_, SimHost> {
    Setup {
      host: &mut self.host,
      target: &self.target,
      vol: &mut self.vol,
      store: &mut self.store,
      session: &mut self.session,
    }
  }

  /// Presents, grants and lands `req`.
  fn land(&mut self, req: LandingRequest) -> LandingReport {
    self.setup().land(req).unwrap()
  }

  /// [`History::land`] with `observer` before each write.
  fn land_with<O: Observer<SimHost>>(
    &mut self,
    req: LandingRequest,
    observer: &mut O,
  ) -> LandingReport {
    self.setup().land_with(req, observer).unwrap()
  }

  /// The paths the volume still diverges at: what a plan of it would land now.
  fn diverged(&mut self) -> Vec<String> {
    let presented = self.setup().present(&request(1));
    presented
      .manifest
      .entries
      .iter()
      .map(|e| e.path.to_string())
      .collect()
  }

  /// The landing's own names left on the disk.
  fn leftovers(&self) -> Vec<String> {
    self
      .host
      .paths()
      .into_iter()
      .map(|(path, _)| path)
      .filter(|path| path.split('/').any(|part| part.starts_with(".slates-")))
      .collect()
  }
}

fn outcome_of<'r>(report: &'r LandingReport, path: &str) -> Option<&'r Outcome> {
  report
    .entries
    .iter()
    .find(|e| e.path.as_ref() == path)
    .and_then(|e| e.outcome.as_ref())
}

/// A resume without faults: `Done` with nothing held and its directories synced, a further plan empty, and
/// both files holding their new bytes. The resume's report.
fn assert_resume_reaches_the_reference(
  history: &mut History,
  req: LandingRequest,
) -> LandingReport {
  let resumed = history.land(req);
  assert_eq!(resumed.state, LandingState::Done, "{resumed:?}");
  assert_eq!(resumed.held, 0, "{resumed:?}");
  assert!(resumed.durability.dirs_synced, "{resumed:?}");
  assert!(history.diverged().is_empty(), "{:?}", history.diverged());
  assert_eq!(history.host.bytes("/a/x").unwrap(), b"new x");
  assert_eq!(history.host.bytes("/b/y").unwrap(), b"new y");
  resumed
}

/// AUD-29-05 (a sync failure). Do: land replacements in `/a` and `/b` while the sync of `/a` answers
/// `ENOSPC` once. Expect: the landing is `Partial` with its directories not synced, `/a` reported `Unsynced`
/// with that answer and one entry held; both files hold their new bytes, but only `/b/y` has left the
/// overlay. Then a resume without the fault reaches the reference.
#[test]
fn an_unsynced_directory_holds_its_entries_until_a_resume_syncs_it() {
  let mut history = History::new(two_directories());
  history.host.fail(
    SimVerb::SyncDir,
    "/a",
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    1,
  );
  let report = history.land(request(1));
  assert_eq!(report.state, LandingState::Partial, "{report:?}");
  assert!(!report.durability.dirs_synced, "{report:?}");
  assert!(
    report.degraded.contains(&Degradation::Unsynced {
      dir: "/a".into(),
      error: HostError::NoSpace(OsCode::Errno(ENOSPC)),
    }),
    "{:?}",
    report.degraded
  );
  assert_eq!(report.held, 1, "{report:?}");
  assert_eq!(
    history.diverged(),
    vec!["/a/x".to_owned()],
    "the unsynced entry stays private"
  );
  assert_resume_reaches_the_reference(&mut history, request(1));
}

/// An outsider that puts a file at `path` just before the entry at `path` is written.
struct FileBefore(&'static str);

impl Observer<SimHost> for FileBefore {
  fn before_write(&mut self, host: &mut SimHost, entry: &LandingEntry) {
    if entry.path.as_ref() == self.0 {
      host.replace_file(self.0, b"an outsider's file");
    }
  }
}

/// AUD-29-05 (a directory that cannot be opened for its sync) and its sibling (a mkdir that met a file).
/// Do: the overlay makes `/new` with `/new/x` in it, and an outsider puts a file at `/new` just before the
/// mkdir. Expect: the mkdir is a type conflict, not "already there"; `/new/x` is skipped, its parent not a
/// directory; `/new` is reported `Unsynced` (it cannot be opened for its sync) and the directories are not
/// reported synced; the landing is `Partial`; and both entries stay in the overlay — nothing of the private
/// work is advanced over the outsider's file.
#[test]
fn a_directory_that_cannot_be_opened_for_its_sync_is_reported_and_the_private_work_stays() {
  let mut host = SimHost::new();
  let mut store = store();
  let mut vol = overlay(&mut host, &mut store);
  mkdir(&mut vol, &mut host, &mut store, "/new");
  write_file(&mut vol, &mut host, &mut store, "/new/x", b"private work");
  let mut history = History::new((host, store, vol));
  let report = history.land_with(request(1), &mut FileBefore("/new"));
  assert_eq!(
    outcome_of(&report, "/new"),
    Some(&Outcome::Conflict(ConflictClass::TypeChanged)),
    "{report:?}"
  );
  assert_eq!(
    outcome_of(&report, "/new/x"),
    Some(&Outcome::Skipped(SkipReason::ParentMissing)),
    "{report:?}"
  );
  assert!(
    report.degraded.contains(&Degradation::Unsynced {
      dir: "/new".into(),
      error: HostError::NotDirectory,
    }),
    "{:?}",
    report.degraded
  );
  assert!(!report.durability.dirs_synced);
  assert_eq!(report.state, LandingState::Partial);
  assert_eq!(
    history.diverged(),
    vec!["/new".to_owned(), "/new/x".to_owned()],
    "the private work stays in the overlay"
  );
  assert_eq!(history.host.bytes("/new").unwrap(), b"an outsider's file");
}

/// The one `Leftover` a report names: its path and the host's answer.
fn the_leftover(report: &LandingReport) -> (Box<str>, HostError) {
  let leftovers: Vec<(Box<str>, HostError)> = report
    .degraded
    .iter()
    .filter_map(|d| match d {
      Degradation::Leftover { path, error } => Some((path.clone(), *error)),
      _ => None,
    })
    .collect();
  assert_eq!(leftovers.len(), 1, "{:?}", report.degraded);
  leftovers.into_iter().next().unwrap()
}

/// AUD-29-05 (a full disk mid-write, then a cleanup that fails). Do: with named temporaries, the write-out
/// of the first replacement answers `ENOSPC` and the removal of its temporary is refused. Expect: that entry
/// fails `ENOSPC` and stays in the overlay, the other lands; the temporary is reported `Leftover` with the
/// refusal; the landing is `Partial`. Then a resume without faults sweeps the temporary, reaches the
/// reference, and leaves none of its names.
#[test]
fn a_full_disk_mid_write_and_a_temporary_left_behind_are_reported_and_the_resume_recovers() {
  let mut history = History::new(two_directories());
  history.host.set_unnamed_temporaries(false);
  history.host.fail(
    SimVerb::WriteOut,
    "",
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    1,
  );
  history.host.fail(
    SimVerb::Unlink,
    "/a/.slates-",
    HostError::Unavailable(OsCode::Errno(EACCES)),
    1,
  );
  let report = history.land(request(1));
  assert_eq!(
    outcome_of(&report, "/a/x"),
    Some(&Outcome::Failed {
      code: Some(OsCode::Errno(ENOSPC))
    }),
    "{report:?}"
  );
  assert_eq!(outcome_of(&report, "/b/y"), Some(&Outcome::Written));
  let (path, error) = the_leftover(&report);
  assert!(path.starts_with("/a/.slates-"), "{path}");
  assert_eq!(error, HostError::Unavailable(OsCode::Errno(EACCES)));
  assert_eq!(history.leftovers(), vec![path.to_string()]);
  assert_eq!(report.state, LandingState::Partial);
  assert_eq!(history.diverged(), vec!["/a/x".to_owned()]);
  let resumed = assert_resume_reaches_the_reference(&mut history, request(1));
  assert_eq!(resumed.swept, 1, "the resume swept the temporary");
  assert!(history.leftovers().is_empty(), "{:?}", history.leftovers());
}

/// AUD-29-05 (a sibling the sweep cannot remove). Do: an earlier attempt of landing 1 left a temporary in
/// `/a`; the resume's removal of it is refused, and the sync of `/a` answers `ENOSPC` so the landing has
/// more to do. Expect: the sibling is reported `Leftover` with the refusal and nothing swept (not a silent
/// zero), and `/a/x` is held. A further resume without faults sweeps the sibling, reaches the reference,
/// and leaves none of its names.
#[test]
fn a_sibling_the_sweep_cannot_remove_is_reported_and_a_later_resume_removes_it() {
  let mut history = History::new(two_directories());
  let sibling = format!("/a/.slates-{:016x}-0", 1);
  history
    .host
    .replace_file(&sibling, b"an earlier attempt's temporary");
  history.host.fail(
    SimVerb::Unlink,
    "/a/.slates-",
    HostError::Unavailable(OsCode::Errno(EACCES)),
    1,
  );
  history.host.fail(
    SimVerb::SyncDir,
    "/a",
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    1,
  );
  let report = history.land(request(1));
  assert_eq!(
    the_leftover(&report),
    (
      sibling.clone().into(),
      HostError::Unavailable(OsCode::Errno(EACCES))
    )
  );
  assert_eq!(report.swept, 0);
  assert_eq!(report.held, 1);
  assert_eq!(history.leftovers(), vec![sibling]);
  let resumed = assert_resume_reaches_the_reference(&mut history, request(1));
  assert_eq!(resumed.swept, 1);
  assert!(history.leftovers().is_empty(), "{:?}", history.leftovers());
}

/// AUD-29-05 (a failed requested media barrier, as against barriers only). Do: land both replacements with
/// media durability asked for while the media barrier answers `ENOSPC` once. Expect: `MediaUnsynced` with
/// that answer, the media not reached though asked for, both entries held and still private, `Partial`, and
/// no `BarriersOnly` (that cell is the supported level when media durability is not asked for). Then a
/// resume reaches the media and the reference.
#[test]
fn a_failed_media_barrier_holds_every_entry_until_a_resume_reaches_the_media() {
  let mut history = History::new(two_directories());
  history.host.fail(
    SimVerb::SyncMedia,
    "",
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    1,
  );
  let media = LandingRequest {
    media_durability: true,
    ..request(1)
  };
  let report = history.land(media.clone());
  assert_eq!(
    report
      .degraded
      .iter()
      .filter(|d| matches!(
        d,
        Degradation::MediaUnsynced { .. } | Degradation::BarriersOnly
      ))
      .collect::<Vec<_>>(),
    vec![&Degradation::MediaUnsynced {
      error: HostError::NoSpace(OsCode::Errno(ENOSPC)),
    }]
  );
  assert!(!report.durability.media && report.durability.media_requested);
  assert_eq!(report.held, 2, "{report:?}");
  assert_eq!(report.state, LandingState::Partial);
  assert_eq!(
    history.diverged(),
    vec!["/a/x".to_owned(), "/b/y".to_owned()]
  );
  let resumed = assert_resume_reaches_the_reference(&mut history, media);
  assert!(resumed.durability.media);
}

/// A-130 (a refused batch barrier). Do: land replacements in `/a` and `/b` — one batch, one barrier — while that
/// barrier answers `ENOSPC` once. Expect: both entries fail `ENOSPC` and neither is visible (both names keep their old
/// bytes); both temporaries are removed; the landing is `Partial` with both entries in the overlay and no barrier
/// counted. Then a resume without the fault reaches the reference with one barrier.
#[test]
fn a_refused_barrier_fails_its_whole_batch_and_shows_none_of_it() {
  let mut history = History::new(two_directories());
  history.host.fail(
    SimVerb::Barrier,
    "",
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    1,
  );
  let report = history.land(request(1));
  assert_the_batch_failed_unseen(&mut history, &report);
  let resumed = assert_resume_reaches_the_reference(&mut history, request(1));
  assert_eq!(resumed.barriers, 1, "{resumed:?}");
}

/// A-132 (a barrier refused while it runs away from the run). Do: land the two-directory batch sliced, its barrier
/// held away for three slices and its run answering `ENOSPC` once (an `fdatasync` the device fails on its own thread).
/// Expect: exactly as for a barrier refused when taken — both entries fail `ENOSPC`, neither is visible, both
/// temporaries are removed, the landing is `Partial` with no barrier counted — and a resume without the fault reaches
/// the reference with one barrier.
#[test]
fn a_barrier_refused_while_it_runs_away_fails_its_whole_batch_and_shows_none_of_it() {
  let mut history = History::new(two_directories());
  history.session = Session::sliced_holding_barriers(3);
  history.host.fail(
    SimVerb::BarrierRun,
    "",
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    1,
  );
  let report = history.land(request(1));
  assert_eq!(history.session.barriers_away, 1);
  assert_the_batch_failed_unseen(&mut history, &report);
  let resumed = assert_resume_reaches_the_reference(&mut history, request(1));
  assert_eq!(resumed.barriers, 1, "{resumed:?}");
}

/// Both entries of the two-directory batch failed `ENOSPC` at its barrier: neither visible, no temporary left, the
/// landing `Partial` with both entries private and no barrier counted.
fn assert_the_batch_failed_unseen(history: &mut History, report: &LandingReport) {
  for path in ["/a/x", "/b/y"] {
    assert_eq!(
      outcome_of(report, path),
      Some(&Outcome::Failed {
        code: Some(OsCode::Errno(ENOSPC))
      }),
      "{report:?}"
    );
  }
  assert_eq!(history.host.bytes("/a/x").unwrap(), b"old x");
  assert_eq!(history.host.bytes("/b/y").unwrap(), b"old y");
  assert!(history.leftovers().is_empty(), "{:?}", history.leftovers());
  assert!(history.host.visible_before_durable().is_empty());
  assert_eq!(report.state, LandingState::Partial, "{report:?}");
  assert_eq!(report.barriers, 0, "{report:?}");
  assert_eq!(
    history.diverged(),
    vec!["/a/x".to_owned(), "/b/y".to_owned()]
  );
}

/// The most host handles open at any entry's write.
struct OpenHandles {
  most: usize,
}

impl Observer<SimHost> for OpenHandles {
  fn before_write(&mut self, host: &mut SimHost, _entry: &LandingEntry) {
    self.most = self.most.max(host.open_handles());
  }
}

/// Raises this test process's soft `RLIMIT_NOFILE` once (as `slates daemon` does at boot, A-837) so parallel batch
/// tests in this binary observe a stable live descriptor ceiling.
fn raise_descriptors_once() {
  static RAISED: std::sync::Once = std::sync::Once::new();
  RAISED.call_once(|| {
    let _ = slates_machine::facts::raise_descriptor_limit();
  });
}

/// A test store with `page`-byte pages and at least `region_pages` (rounded up to a power of two) of mapped content.
fn store_with_pages(page: usize, region_pages: usize) -> Store {
  let region_pages = region_pages.max(1).next_power_of_two();
  let mut arena = ChunkArena::new(page);
  arena
    .add_region(Region::map(page * region_pages, page, false).unwrap())
    .unwrap();
  Store::new(
    &StoreConfig {
      page,
      cache_line: 64,
      max_dirs: 1 << 17,
      max_inodes: 1 << 17,
      max_chunks: 1 << 16,
      max_dir_blocks: 1 << 16,
      dir_cutover: 4,
    },
    arena,
    0,
  )
}

/// A-130 (the batch and its derived bound). Do: land, in one directory, more small new files than two derived batches
/// hold and one file larger than a batch's writeback page budget, in one call and then in slices of one unit. Expect:
/// every file written and none visible before it was durable; one barrier per batch of at most `max_files` small files
/// and one for the large file alone — fewer barriers than files, the batching's non-vacuity — the same count sliced as
/// in one call; a full batch of temporaries open at its last write and never more; and every handle closed after.
#[test]
fn files_land_in_batches_of_at_most_a_window_of_pages_behind_one_barrier_each() {
  raise_descriptors_once();
  for session in [Session::new(), Session::sliced()] {
    land_small_files_and_one_large(session);
  }
}

/// [`files_land_in_batches_of_at_most_a_window_of_pages_behind_one_barrier_each`] under `session`.
fn land_small_files_and_one_large(mut session: Session) {
  let mut host = SimHost::new();
  let probe_store = store();
  let budget = batch_budget(&probe_store);
  let page = probe_store.content.page();
  let needed_pages = usize::try_from(budget.max_pages).unwrap() + 256;
  let mut store = store_with_pages(page, needed_pages.max(common::REGION_PAGES));
  let mut vol = overlay(&mut host, &mut store);
  let batch = budget.max_files;
  let small = 2 * batch + 3;
  for n in 0..small {
    let path = format!("/f{n:05}.txt");
    write_file(&mut vol, &mut host, &mut store, &path, path.as_bytes());
  }
  let large_bytes = usize::try_from(budget.max_pages).unwrap() * page + 1;
  let large = vec![7u8; large_bytes];
  write_file(&mut vol, &mut host, &mut store, "/z.bin", &large);
  let target = root_target(&mut host);
  let before = host.open_handles();
  let mut observed = OpenHandles { most: 0 };
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  }
  .land_with(request(1), &mut observed)
  .unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert_eq!(report.written, small + 1, "{report:?}");
  assert!(host.visible_before_durable().is_empty());
  assert_eq!(
    report.barriers,
    small.div_ceil(batch) + 1,
    "a barrier per batch of {batch} small files, one for the large file: {report:?}"
  );
  assert_eq!(
    observed.most + 1,
    before + batch,
    "a full batch's temporaries but its last open at that last one's write, beyond the {before} handles before"
  );
  assert_eq!(host.open_handles(), before, "every handle closed");
  assert_eq!(host.bytes("/z.bin").unwrap(), large);
}

fn seed_256_file_16kib_overlay(
  files: usize,
  file_bytes: usize,
) -> (SimHost, Store, Volume, Vec<(String, Vec<u8>)>) {
  let mut host = SimHost::new();
  let mut store = store_with_pages(file_bytes, files * 2);
  let mut vol = overlay(&mut host, &mut store);
  let mut expected = Vec::with_capacity(files);
  for n in 0..files {
    let mut bytes = vec![u8::try_from(n % 251).unwrap(); file_bytes];
    *bytes.first_mut().unwrap() = u8::try_from(n & 0xFF).unwrap();
    let path = format!("/file-{n:04}.bin");
    write_file(&mut vol, &mut host, &mut store, &path, &bytes);
    expected.push((path, bytes));
  }
  (host, store, vol, expected)
}

fn assert_256_file_16kib_outcome(report: &LandingReport, files: usize) {
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert_eq!(report.written, files, "{report:?}");
  assert_eq!(report.held, 0, "{report:?}");
  assert!(report.durability.data_synced && report.durability.dirs_synced);
  assert!(report.durability.media_requested && report.durability.media);
  assert!(report.degraded.is_empty(), "{:?}", report.degraded);
}

fn assert_256_file_16kib_batch(
  report: &LandingReport,
  host: &SimHost,
  budget: BatchBudget,
  files: usize,
) {
  assert!(host.visible_before_durable().is_empty());
  let files_per_batch = budget
    .max_files
    .min(usize::try_from(budget.max_pages).unwrap_or(usize::MAX))
    .max(1);
  let expected_barriers = files.div_ceil(files_per_batch);
  assert_eq!(
    report.barriers, expected_barriers,
    "256 × 16 KiB must match derived barrier count under budget {budget:?}: {report:?}"
  );
  if budget.max_files >= files && budget.max_pages >= u64::try_from(files).unwrap() {
    assert_eq!(
      report.barriers, 1,
      "256 × 16 KiB must collapse to 1 barrier under budget {budget:?}: {report:?}"
    );
  }
  assert_eq!(
    report.scratch_allocs, 1,
    "one reusable scratch allocation for the whole landing: {report:?}"
  );
  assert_eq!(
    report.scratch_reuses,
    files - 1,
    "255 zero-realloc scratch reuses: {report:?}"
  );
}

fn assert_sim_bytes(host: &SimHost, expected: &[(String, Vec<u8>)]) {
  for (path, bytes) in expected {
    assert_eq!(host.bytes(path).as_ref(), Some(bytes), "{path}");
  }
}

fn assert_256_file_16kib_landing(mut session: Session) {
  let files: usize = 256;
  let file_bytes: usize = 16_384;
  let (mut host, mut store, mut vol, expected) = seed_256_file_16kib_overlay(files, file_bytes);
  let budget = batch_budget(&store);
  let target = root_target(&mut host);
  let req = LandingRequest {
    media_durability: true,
    ..request(1)
  };
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  }
  .land(req)
  .unwrap();
  assert_256_file_16kib_outcome(&report, files);
  assert_256_file_16kib_batch(&report, &host, budget, files);
  assert_sim_bytes(&host, &expected);
}

/// R3, A-130 (256 × 16 KiB single-batch + zero per-file scratch reallocation non-vacuity). Do: with daemon-level
/// descriptor headroom, land 256 files of 16 KiB each with `media_durability: true`, both in one call and sliced one
/// unit per slice. Expect: `Done`, all 256 files written byte-for-byte, `durability.media && media_requested`, empty
/// `degraded`, zero held, `barriers == 1` (collapsed from 16 batches to 1 when host budget holds 256 files/pages),
/// `scratch_allocs == 1`, and `scratch_reuses == 255`.
#[test]
fn a_256_file_16kib_landing_runs_in_one_barrier_with_one_scratch_allocation() {
  raise_descriptors_once();
  for session in [Session::new(), Session::sliced()] {
    assert_256_file_16kib_landing(session);
  }
}

/// What an abandoned run holds open when it is abandoned.
#[derive(Clone, Copy, Debug)]
enum Holding {
  /// A staged batch of small files.
  Batch,
  /// A file past one window, mid-copy.
  Copy,
}

/// AUD-29-25 with A-130 (an abandoned run). Do: step a granted landing one unit per slice and abandon it once it holds
/// temporaries open — a staged batch of small files, or a file past one window mid-copy — on a filesystem with unnamed
/// temporaries and on one without. Expect: every handle the run opened is closed; a later landing sweeps whatever the
/// run left at hidden names and reaches the overlay's bytes. Red before 2026-10-10 for the copy (its temporary's
/// handle stayed open in the host for as long as the host lived); a staged batch would have done the same.
#[test]
fn an_abandoned_landing_leaves_no_handle_open() {
  for holding in [Holding::Batch, Holding::Copy] {
    for unnamed in [true, false] {
      abandon_while_holding(holding, unnamed);
    }
  }
}

/// One case of [`an_abandoned_landing_leaves_no_handle_open`].
fn abandon_while_holding(holding: Holding, unnamed: bool) {
  let mut host = SimHost::new();
  host.set_unnamed_temporaries(unnamed);
  let mut store = store();
  let mut vol = overlay(&mut host, &mut store);
  let window = store.content.chunk_bytes();
  let (files, held): (Vec<(String, Vec<u8>)>, usize) = match holding {
    Holding::Batch => (
      (0..4)
        .map(|n| (format!("/f{n}.txt"), format!("file {n}").into_bytes()))
        .collect(),
      2,
    ),
    Holding::Copy => (vec![("/big.bin".to_owned(), vec![3u8; 3 * window + 1])], 1),
  };
  for (path, bytes) in &files {
    write_file(&mut vol, &mut host, &mut store, path, bytes);
  }
  let target = root_target(&mut host);
  let mut session = Session::sliced();
  let (req, lease) = granted_and_leased(&mut host, &target, &mut vol, &mut store, &mut session);
  let before = host.open_handles();
  let Ok(mut run) = begin_landing(
    HostSlot::Owned(host),
    &target,
    &mut vol,
    &mut store,
    &mut session.grants,
    Some(&lease),
    &mut session.audit,
    &req,
  ) else {
    panic!("{holding:?}: the landing did not begin");
  };
  while run.take_host().is_some_and(|lent| {
    let holds = lent.open_handles() >= before + held;
    run.put_host(lent);
    !holds
  }) {
    let ended = run.step(&mut vol, &mut store, &mut session.audit, &mut Unobserved, 0);
    assert!(
      ended.is_none() && !run.ready_to_finish(),
      "{holding:?}: ended before holding: {ended:?}"
    );
  }
  run.abandon();
  let mut host = run.into_host().unwrap();
  assert_eq!(
    host.open_handles(),
    before,
    "{holding:?} unnamed {unnamed}: every handle closed"
  );
  session.leases.release(&lease);
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut Session::new(),
  }
  .land(request(1))
  .unwrap();
  assert_eq!(report.state, LandingState::Done, "{holding:?}: {report:?}");
  for (path, bytes) in &files {
    assert_eq!(host.bytes(path).as_ref(), Some(bytes), "{holding:?} {path}");
  }
  let hidden: Vec<String> = host
    .paths()
    .into_iter()
    .map(|(path, _)| path)
    .filter(|path| path.contains("/.slates-"))
    .collect();
  assert!(hidden.is_empty(), "{holding:?}: {hidden:?}");
}

/// Landing 1's request, presented and granted once, and the target's lease taken for it.
fn granted_and_leased(
  host: &mut SimHost,
  target: &LandingTarget,
  vol: &mut Volume,
  store: &mut Store,
  session: &mut Session,
) -> (LandingRequest, slates_land::grant::LandingLease) {
  let mut req = request(1);
  let presented = Setup {
    host: &mut *host,
    target,
    vol,
    store,
    session: &mut *session,
  }
  .present(&req);
  req.grant = session.grants.issue(
    Surface::Cli,
    presented.manifest.hash,
    presented.binding.clone(),
    GrantScope::Once,
    req.now_ns,
    TERM_NS,
  );
  let key = target_lease_key(host, target);
  let lease = session
    .leases
    .take(&key, LEASE_HOLDER, req.now_ns, TERM_NS)
    .unwrap();
  (req, lease)
}

/// Format: `EIO` on Linux and macOS — a device failure that ends the landing.
const EIO: i32 = 5;

/// Steps a granted landing one cooperative unit at a time (`budget_ns = 0`) under an explicit derived `budget` (so
/// in-memory `SimHost` drain tests stay independent of the host shell's `RLIMIT_NOFILE` and core count) and records
/// the peak open handles and the most handles closed in any single unit.
fn step_measuring_unit_drain(
  host: SimHost,
  target: &LandingTarget,
  (vol, store): (&mut Volume, &mut Store),
  session: &mut Session,
  (req, lease): (&LandingRequest, &slates_land::grant::LandingLease),
  observer: &mut dyn Observer<SimHost>,
  budget: BatchBudget,
) -> (LandingReport, SimHost, usize, usize) {
  let before = host.open_handles();
  let mut run = begin_landing(
    HostSlot::Owned(host),
    target,
    vol,
    store,
    &mut session.grants,
    Some(lease),
    &mut session.audit,
    req,
  )
  .unwrap_or_else(|_| panic!("begin_landing"))
  .with_batch_budget(budget);
  let mut prev = before;
  let mut peak = before;
  let mut max_closed = 0usize;
  let report = loop {
    if let Some(ended) = run.step(vol, store, &mut session.audit, observer, 0) {
      break ended.unwrap();
    }
    if let Some(barrier) = run.take_barrier() {
      run.barrier_ran(barrier.run());
    }
    if let Some(lent) = run.take_host() {
      let now = lent.open_handles();
      peak = peak.max(now);
      max_closed = max_closed.max(prev.saturating_sub(now));
      prev = now;
      run.put_host(lent);
    }
    if run.ready_to_finish() {
      break run
        .finish(vol, store, &mut session.audit, observer)
        .unwrap();
    }
  };
  let host = run.into_host().unwrap();
  assert_eq!(host.open_handles(), before, "every handle closed");
  (report, host, peak.saturating_sub(before), max_closed)
}

/// Deterministic `SimHost` batch budget derived from `derive_batch_budget` (independent of host `RLIMIT_NOFILE` and
/// core count, so multi-file `SimHost` drain fixtures always stage the full batch even under `ulimit -n 256`).
fn deterministic_sim_budget(store: &Store) -> BatchBudget {
  /// Shape: 1 GiB modeled RAM and 1 core yields a multi-file batch window (>= 16 files) on any host.
  const MODELED_RAM_BYTES: u64 = 1 << 30;
  derive_batch_budget(
    None,
    MODELED_RAM_BYTES,
    1,
    store.content.page(),
    store.content.chunk_bytes(),
  )
}

/// Seeds `files` new small files in the root of an overlay over a fresh `SimHost`.
fn seed_batch_overlay(files: usize) -> (SimHost, Store, Volume) {
  let mut host = SimHost::new();
  let mut store = store();
  let mut vol = overlay(&mut host, &mut store);
  for n in 0..files {
    let path = format!("/b{n:02}.txt");
    write_file(&mut vol, &mut host, &mut store, &path, path.as_bytes());
  }
  (host, store, vol)
}

/// Counts hidden `.slates-*` siblings still on `host`.
fn hidden_siblings(host: &SimHost) -> Vec<String> {
  host
    .paths()
    .into_iter()
    .map(|(path, _)| path)
    .filter(|path| path.split('/').any(|part| part.starts_with(".slates-")))
    .collect()
}

fn assert_settled_batch_bounded(
  files: usize,
  verb: SimVerb,
  err: HostError,
  expected_state: LandingState,
) {
  let (mut host, mut store, mut vol) = seed_batch_overlay(files);
  let target = root_target(&mut host);
  let mut session = Session::sliced();
  let (req, lease) = granted_and_leased(&mut host, &target, &mut vol, &mut store, &mut session);
  host.fail(verb, "", err, 1);
  let budget = deterministic_sim_budget(&store);
  let (report, host, peak_temps, max_closed) = step_measuring_unit_drain(
    host,
    &target,
    (&mut vol, &mut store),
    &mut session,
    (&req, &lease),
    &mut Unobserved,
    budget,
  );
  assert_eq!(report.state, expected_state, "{verb:?}: {report:?}");
  assert_eq!(peak_temps, files, "{verb:?}: all {files} temps were staged");
  assert_eq!(
    max_closed, 1,
    "{verb:?}: settle must close/unlink at most 1 temp per unit (got {max_closed})"
  );
  assert!(hidden_siblings(&host).is_empty(), "{verb:?}: no leftovers");
  let expected_code = match err {
    HostError::NoSpace(code) | HostError::Unavailable(code) => Some(code),
    _ => None,
  };
  assert_eq!(report.entries.len(), files);
  assert!(
    report.entries.iter().all(|entry| {
      entry.outcome
        == Some(Outcome::Failed {
          code: expected_code,
        })
    }),
    "{verb:?}: every entry of the refused batch must be recorded Failed: {report:?}"
  );
  let refused_audits = session
    .audit
    .records()
    .into_iter()
    .filter(|record| record.kind == slates_land::engine::AuditKind::EntryRefused)
    .count();
  assert_eq!(
    refused_audits, files,
    "{verb:?}: every settled entry must record an EntryRefused audit record"
  );
}

/// §4.15 step 7, A-950 (bounded O(1) shard work in `settle_batch`): settling a multi-file batch after a refused
/// barrier (`ENOSPC` on `begin_barrier`, and crash-like `EIO` on `end_barrier`) must remove at most one staged
/// temporary per cooperative unit while still recording every entry's `Failed` outcome and audit record.
#[test]
fn settling_a_refused_batch_removes_at_most_one_temporary_per_unit() {
  raise_descriptors_once();
  const FILES: usize = 8;
  assert_settled_batch_bounded(
    FILES,
    SimVerb::Barrier,
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    LandingState::Partial,
  );
  assert_settled_batch_bounded(
    FILES,
    SimVerb::BarrierRun,
    HostError::Unavailable(OsCode::Errno(EIO)),
    LandingState::Aborted,
  );
}

/// Fails `WriteOut` with `EIO` on the `trigger`-th entry so the earlier staged temporaries must be abandoned.
struct CrashOnWriteOut {
  trigger: usize,
  seen: usize,
}

impl Observer<SimHost> for CrashOnWriteOut {
  fn before_write(&mut self, host: &mut SimHost, _entry: &LandingEntry) {
    self.seen += 1;
    if self.seen == self.trigger {
      host.fail(
        SimVerb::WriteOut,
        "",
        HostError::Unavailable(OsCode::Errno(EIO)),
        1,
      );
    }
  }
}

/// §4.15 step 7, A-950 (bounded O(1) shard work in `abandon_batch`): abandoning a multi-file batch after a mid-batch
/// crash must close and unlink at most one staged temporary per cooperative unit while leaving staged entries
/// unwritten for resume.
#[test]
fn abandoning_a_crashed_batch_removes_at_most_one_temporary_per_unit() {
  raise_descriptors_once();
  const FILES: usize = 8;
  let (mut host, mut store, mut vol) = seed_batch_overlay(FILES);
  let target = root_target(&mut host);
  let mut session = Session::sliced();
  let (req, lease) = granted_and_leased(&mut host, &target, &mut vol, &mut store, &mut session);
  let mut observer = CrashOnWriteOut {
    trigger: FILES,
    seen: 0,
  };
  let budget = deterministic_sim_budget(&store);
  let (report, host, peak_temps, max_closed) = step_measuring_unit_drain(
    host,
    &target,
    (&mut vol, &mut store),
    &mut session,
    (&req, &lease),
    &mut observer,
    budget,
  );
  assert_eq!(report.state, LandingState::Aborted, "{report:?}");
  assert_eq!(
    peak_temps,
    FILES - 1,
    "7 temps were staged before the 8th crashed"
  );
  assert_eq!(
    max_closed, 1,
    "abandon must close/unlink at most 1 temp per unit (got {max_closed})"
  );
  assert!(hidden_siblings(&host).is_empty(), "no leftovers");
  let unwritten = report
    .entries
    .iter()
    .filter(|entry| entry.outcome.is_none())
    .count();
  assert_eq!(
    unwritten,
    FILES - 1,
    "the 7 abandoned entries stay unwritten for resume: {report:?}"
  );
}

/// Modeled two-device host over `SimHost`: `/mounted` (and files/subdirs created beneath it) live on device 2 while
/// the target root lives on device 1. Used to prove multi-device media flushing and failure handling (A-950).
struct TwoDeviceHost {
  fs: SimHost,
  nested_inodes: std::collections::BTreeSet<u64>,
  dir_sync_devices: std::collections::BTreeSet<u64>,
  media_sync_devices: Vec<u64>,
  fail_dev2_media: Option<HostError>,
  /// When true, enforces POSIX owner directory permissions (`0o400` read on target, `0o100` search on parent)
  /// during `open_dir` and `entry_fingerprint`, matching macOS/Linux EACCES after `ChmodDir`.
  enforce_dir_perms: bool,
}

impl TwoDeviceHost {
  fn tag(&self, mut fp: slates_vfs::inode::Fingerprint) -> slates_vfs::inode::Fingerprint {
    fp.dev = if self.nested_inodes.contains(&fp.ino) {
      2
    } else {
      1
    };
    fp
  }
}

impl HostFs for TwoDeviceHost {
  fn facts(
    &mut self,
    dir: slates_vfs::host::HostDir,
  ) -> Result<slates_vfs::host::HostFacts, HostError> {
    self.fs.facts(dir)
  }
  fn fingerprint_dir(
    &mut self,
    dir: slates_vfs::host::HostDir,
  ) -> Result<slates_vfs::inode::Fingerprint, HostError> {
    self.fs.fingerprint_dir(dir).map(|fp| self.tag(fp))
  }
  fn list(
    &mut self,
    dir: slates_vfs::host::HostDir,
  ) -> Result<Vec<slates_vfs::host::BaseEntry>, HostError> {
    let mut entries = self.fs.list(dir)?;
    for entry in &mut entries {
      entry.fingerprint = self.tag(entry.fingerprint);
    }
    Ok(entries)
  }
  fn open_dir(
    &mut self,
    parent: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<slates_vfs::host::HostDir, HostError> {
    if self.enforce_dir_perms {
      const EACCES: i32 = 13;
      if let Ok(pfp) = self.fs.fingerprint_dir(parent)
        && (pfp.mode & 0o100) == 0
      {
        return Err(HostError::Unavailable(OsCode::Errno(EACCES)));
      }
      if let Ok(fp) = slates_vfs::host::LandFs::entry_fingerprint(&mut self.fs, parent, name)
        && (fp.mode & 0o400) == 0
      {
        return Err(HostError::Unavailable(OsCode::Errno(EACCES)));
      }
    }
    self.fs.open_dir(parent, name)
  }
  fn open_file(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<slates_vfs::host::HostFile, HostError> {
    self.fs.open_file(dir, name)
  }
  fn fstat(
    &mut self,
    file: slates_vfs::host::HostFile,
  ) -> Result<slates_vfs::inode::Fingerprint, HostError> {
    self.fs.fstat(file).map(|fp| self.tag(fp))
  }
  fn read_at(
    &mut self,
    file: slates_vfs::host::HostFile,
    off: u64,
    buf: &mut [u8],
  ) -> Result<usize, HostError> {
    self.fs.read_at(file, off, buf)
  }
  fn read_link(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<Box<str>, HostError> {
    self.fs.read_link(dir, name)
  }
  fn close_file(&mut self, file: slates_vfs::host::HostFile) {
    self.fs.close_file(file);
  }
  fn close_dir(&mut self, dir: slates_vfs::host::HostDir) {
    self.fs.close_dir(dir);
  }
  fn watch(&mut self, dir: slates_vfs::host::HostDir) -> slates_vfs::host::WatchState {
    self.fs.watch(dir)
  }
  fn hints(&mut self) -> Vec<slates_vfs::host::Hint> {
    self.fs.hints()
  }
  fn now_ns(&mut self) -> i64 {
    self.fs.now_ns()
  }
}

impl slates_vfs::host::LandFs for TwoDeviceHost {
  fn capabilities(
    &mut self,
    dir: slates_vfs::host::HostDir,
  ) -> Result<slates_vfs::host::LandCapabilities, HostError> {
    self.fs.capabilities(dir)
  }
  fn create_temp(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<slates_vfs::host::HostFile, HostError> {
    let dev = self.fingerprint_dir(dir)?.dev;
    let file = self.fs.create_temp(dir, name)?;
    if dev == 2 {
      self.nested_inodes.insert(self.fs.fstat(file)?.ino);
    }
    Ok(file)
  }
  fn clone_temp(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
    from: slates_vfs::host::HostFile,
    len: u64,
  ) -> Result<slates_vfs::host::HostFile, HostError> {
    self.fs.clone_temp(dir, name, from, len)
  }
  fn write_at(
    &mut self,
    file: slates_vfs::host::HostFile,
    off: u64,
    bytes: &[u8],
  ) -> Result<(), HostError> {
    self.fs.write_at(file, off, bytes)
  }
  fn write_out(&mut self, file: slates_vfs::host::HostFile) -> Result<(), HostError> {
    self.fs.write_out(file)
  }
  fn begin_barrier(
    &mut self,
    files: &[slates_vfs::host::HostFile],
  ) -> Result<Box<dyn slates_vfs::host::Barrier>, HostError> {
    self.fs.begin_barrier(files)
  }
  fn end_barrier(
    &mut self,
    files: &[slates_vfs::host::HostFile],
    ran: Result<(), HostError>,
  ) -> Result<(), HostError> {
    self.fs.end_barrier(files, ran)
  }
  fn open_to_chmod(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<slates_vfs::host::HostFile, HostError> {
    self.fs.open_to_chmod(dir, name)
  }
  fn open_dir_to_chmod(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<slates_vfs::host::HostFile, HostError> {
    self.fs.open_dir_to_chmod(dir, name)
  }
  fn set_mode(&mut self, file: slates_vfs::host::HostFile, mode: u32) -> Result<(), HostError> {
    self.fs.set_mode(file, mode)
  }
  fn set_windows(
    &mut self,
    file: slates_vfs::host::HostFile,
    windows: u16,
  ) -> Result<(), HostError> {
    self.fs.set_windows(file, windows)
  }
  fn set_mtime(
    &mut self,
    file: slates_vfs::host::HostFile,
    mtime_ns: i64,
  ) -> Result<(), HostError> {
    self.fs.set_mtime(file, mtime_ns)
  }
  fn place(
    &mut self,
    file: slates_vfs::host::HostFile,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<(), HostError> {
    self.fs.place(file, dir, name)
  }
  fn exchange(
    &mut self,
    dir: slates_vfs::host::HostDir,
    a: &str,
    b: &str,
  ) -> Result<(), HostError> {
    self.fs.exchange(dir, a, b)
  }
  fn rename_noreplace(
    &mut self,
    dir: slates_vfs::host::HostDir,
    from: &str,
    to_dir: slates_vfs::host::HostDir,
    to: &str,
  ) -> Result<(), HostError> {
    self.fs.rename_noreplace(dir, from, to_dir, to)
  }
  fn entry_fingerprint(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
  ) -> Result<slates_vfs::inode::Fingerprint, HostError> {
    if self.enforce_dir_perms {
      const EACCES: i32 = 13;
      if let Ok(pfp) = self.fs.fingerprint_dir(dir)
        && (pfp.mode & 0o100) == 0
      {
        return Err(HostError::Unavailable(OsCode::Errno(EACCES)));
      }
    }
    self.fs.entry_fingerprint(dir, name).map(|fp| self.tag(fp))
  }
  fn unlink(&mut self, dir: slates_vfs::host::HostDir, name: &str) -> Result<(), HostError> {
    self.fs.unlink(dir, name)
  }
  fn mkdir(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
    mode: u32,
    windows: u16,
  ) -> Result<(), HostError> {
    let dev = self.fingerprint_dir(dir)?.dev;
    slates_vfs::host::LandFs::mkdir(&mut self.fs, dir, name, mode, windows)?;
    if dev == 2 {
      self
        .nested_inodes
        .insert(self.fs.entry_fingerprint(dir, name)?.ino);
    }
    Ok(())
  }
  fn rmdir(&mut self, dir: slates_vfs::host::HostDir, name: &str) -> Result<(), HostError> {
    self.fs.rmdir(dir, name)
  }
  fn symlink(
    &mut self,
    dir: slates_vfs::host::HostDir,
    name: &str,
    target: &str,
    staged: &str,
    windows: u16,
  ) -> Result<(), HostError> {
    slates_vfs::host::LandFs::symlink(&mut self.fs, dir, name, target, staged, windows)
  }
  fn sync_dir(&mut self, dir: slates_vfs::host::HostDir) -> Result<(), HostError> {
    let dev = self.fingerprint_dir(dir)?.dev;
    self.dir_sync_devices.insert(dev);
    self.fs.sync_dir(dir)
  }
  fn sync_media(&mut self, dir: slates_vfs::host::HostDir) -> Result<(), HostError> {
    let dev = self.fingerprint_dir(dir)?.dev;
    self.media_sync_devices.push(dev);
    if dev == 2
      && let Some(err) = self.fail_dev2_media
    {
      return Err(err);
    }
    self.fs.sync_media(dir)
  }
}

fn run_two_device_landing(fail_dev2_media: Option<HostError>) -> (TwoDeviceHost, LandingReport) {
  let mut fs = SimHost::new();
  fs.mkdir("/mounted");
  fs.mkdir("/mounted/sub");
  fs.set_reflink_supported(false);
  fs.advance_ns(common::SETTLED_NS);
  let nested = fs.fingerprint("/mounted").unwrap().ino;
  let nested_sub = fs.fingerprint("/mounted/sub").unwrap().ino;
  let root = fs.root();
  let mut host = TwoDeviceHost {
    fs,
    nested_inodes: std::collections::BTreeSet::from([nested, nested_sub]),
    dir_sync_devices: std::collections::BTreeSet::new(),
    media_sync_devices: Vec::new(),
    fail_dev2_media,
    enforce_dir_perms: false,
  };
  let mut store = store();
  let mut vol = Volume::create_overlay(
    &mut store,
    config(),
    BaseConfig {
      root,
      facts: host.facts(root).unwrap(),
      large_class_bytes: LARGE,
    },
  )
  .unwrap();
  write_file(&mut vol, &mut host, &mut store, "/root-file", b"dev1");
  write_file(&mut vol, &mut host, &mut store, "/mounted/child", b"dev2a");
  write_file(
    &mut vol,
    &mut host,
    &mut store,
    "/mounted/sub/leaf",
    b"dev2b",
  );
  let target = LandingTarget {
    dir: root,
    key: "/".into(),
  };
  let req = LandingRequest {
    media_durability: true,
    ..request(1)
  };
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut Session::sliced(),
  }
  .land(req)
  .unwrap();
  (host, report)
}

fn assert_two_device_media_failure(error: HostError, expected_state: LandingState) {
  let (host, report) = run_two_device_landing(Some(error));
  assert_eq!(host.media_sync_devices, vec![1, 2]);
  assert!(!report.durability.media && report.durability.media_requested);
  assert_eq!(report.state, expected_state, "{report:?}");
  assert_eq!(report.held, 3, "{report:?}");
  assert!(
    report
      .degraded
      .contains(&Degradation::MediaUnsynced { error }),
    "{report:?}"
  );
}

/// §4.15 step 8, A-950 (multi-device media durability): a media-durable landing touching directories across two
/// devices must flush each distinct device once (deduplicating multiple directories on device 2), and when a nested
/// device refuses its media flush it must record `MediaUnsynced`, hold every entry, and never report `Done` or
/// `durability.media == true`.
#[test]
fn a_media_durable_landing_across_two_devices_flushes_both_and_holds_when_nested_device_fails() {
  let (host_ok, report_ok) = run_two_device_landing(None);
  assert_eq!(
    host_ok.dir_sync_devices,
    std::collections::BTreeSet::from([1, 2])
  );
  assert_eq!(
    host_ok.media_sync_devices,
    vec![1, 2],
    "must flush each touched device exactly once (deduplicating /mounted and /mounted/sub)"
  );
  assert_eq!(report_ok.state, LandingState::Done, "{report_ok:?}");
  assert!(report_ok.durability.media && report_ok.durability.media_requested);
  assert_eq!(report_ok.held, 0, "{report_ok:?}");
  assert_two_device_media_failure(
    HostError::Unavailable(OsCode::Errno(EIO)),
    LandingState::Aborted,
  );
  assert_two_device_media_failure(
    HostError::NoSpace(OsCode::Errno(ENOSPC)),
    LandingState::Partial,
  );
}

/// §4.15 step 8, A-950 (a retry owes the flush an earlier attempt could not make): the first attempt sets a nested
/// device's directory mode and its media flush fails, holding the entry; the retry finds the mode already in place
/// (`AcceptedIdentical`) and must still flush both devices and hold the entry while the nested device keeps refusing,
/// never reporting `durability.media`.
#[test]
fn a_retry_flushes_the_device_an_earlier_attempts_failed_flush_left_unconfirmed() {
  let mut fs = SimHost::new();
  fs.mkdir("/mounted");
  fs.advance_ns(common::SETTLED_NS);
  let nested = fs.fingerprint("/mounted").unwrap().ino;
  let root = fs.root();
  let mut host = TwoDeviceHost {
    fs,
    nested_inodes: std::collections::BTreeSet::from([nested]),
    dir_sync_devices: std::collections::BTreeSet::new(),
    media_sync_devices: Vec::new(),
    fail_dev2_media: Some(HostError::Unavailable(OsCode::Errno(EIO))),
    enforce_dir_perms: false,
  };
  let mut store = store();
  let mut vol = Volume::create_overlay(
    &mut store,
    config(),
    BaseConfig {
      root,
      facts: host.facts(root).unwrap(),
      large_class_bytes: LARGE,
    },
  )
  .unwrap();
  {
    let mut view = vol.with_host(&mut host);
    let inode = view.resolve(&mut store, "/mounted").unwrap().inode;
    view.chmod(&mut store, inode, 0o040_700).unwrap();
  }
  let target = LandingTarget {
    dir: root,
    key: "/".into(),
  };
  let mut session = Session::sliced();
  for (attempt, expected) in [(1, Outcome::Written), (2, Outcome::AcceptedIdentical)] {
    host.media_sync_devices.clear();
    let req = LandingRequest {
      media_durability: true,
      ..request(attempt)
    };
    let report = Setup {
      host: &mut host,
      target: &target,
      vol: &mut vol,
      store: &mut store,
      session: &mut session,
    }
    .land(req)
    .unwrap();
    assert_eq!(
      outcome_of(&report, "/mounted"),
      Some(&expected),
      "{report:?}"
    );
    assert_eq!(
      host.media_sync_devices,
      vec![1, 2],
      "attempt {attempt}: {report:?}"
    );
    assert!(!report.durability.media, "attempt {attempt}: {report:?}");
    assert_eq!(report.held, 1, "attempt {attempt}: {report:?}");
    assert_ne!(
      report.state,
      LandingState::Done,
      "attempt {attempt}: {report:?}"
    );
  }
}

fn begin_staged_multi_dir_run(
  files: usize,
) -> (
  slates_land::engine::LandingRun<'static, SimHost>,
  usize,
  usize,
) {
  let mut host = SimHost::new();
  host.mkdir("/d0");
  host.mkdir("/d1");
  let mut store = store();
  let mut vol = overlay(&mut host, &mut store);
  for n in 0..files {
    let dir = if n % 2 == 0 { "/d0" } else { "/d1" };
    write_file(
      &mut vol,
      &mut host,
      &mut store,
      &format!("{dir}/f{n}"),
      b"v",
    );
  }
  let target = root_target(&mut host);
  let mut session = Session::sliced();
  let (req, lease) = granted_and_leased(&mut host, &target, &mut vol, &mut store, &mut session);
  let before = host.open_handles();
  let budget = deterministic_sim_budget(&store);
  let mut run = begin_landing(
    HostSlot::Owned(host),
    &target,
    &mut vol,
    &mut store,
    &mut session.grants,
    Some(&lease),
    &mut session.audit,
    &req,
  )
  .unwrap_or_else(|_| panic!("begin_landing"))
  .with_batch_budget(budget);
  let mut open = before;
  while open < before + files + 2 {
    assert!(
      run
        .step(&mut vol, &mut store, &mut session.audit, &mut Unobserved, 0)
        .is_none()
    );
    assert!(run.take_barrier().is_none());
    let lent = run.take_host().unwrap();
    open = lent.open_handles();
    run.put_host(lent);
  }
  (run, before, open)
}

/// §4.15 step 7, A-950 (incremental mid-staging abandonment): calling `LandingRun::abandon_step(0)` on a run holding
/// multiple staged temporaries and open subdirectories must close at most one handle per unit until `ended()` holds
/// and leave zero leaked handles.
#[test]
fn incremental_abandon_step_closes_at_most_one_handle_per_unit() {
  const FILES: usize = 8;
  let (mut run, before, mut prev) = begin_staged_multi_dir_run(FILES);
  assert!(prev >= before + FILES, "staged files and subdirs are open");
  let mut max_closed = 0usize;
  let mut steps = 0usize;
  while !run.abandon_step(0) {
    steps += 1;
    let lent = run.take_host().unwrap();
    let now = lent.open_handles();
    max_closed = max_closed.max(prev.saturating_sub(now));
    prev = now;
    run.put_host(lent);
  }
  let host = run.into_host().unwrap();
  max_closed = max_closed.max(prev.saturating_sub(host.open_handles()));
  assert_eq!(host.open_handles(), before, "every handle closed");
  assert_eq!(
    max_closed, 1,
    "abandon_step must close at most 1 handle per unit"
  );
  assert!(
    steps >= FILES,
    "abandon yielded across multiple units: {steps}"
  );
}

fn run_posix_cross_device_chmod(
  parent_mode: Option<u32>,
  mounted_mode: u32,
  fail_dev2_media: Option<HostError>,
) -> (TwoDeviceHost, LandingReport, usize) {
  let mut fs = SimHost::new();
  let mount_path = if parent_mode.is_some() {
    fs.mkdir("/parent");
    fs.mkdir("/parent/mounted");
    "/parent/mounted"
  } else {
    fs.mkdir("/mounted");
    "/mounted"
  };
  fs.advance_ns(common::SETTLED_NS);
  let nested = fs.fingerprint(mount_path).unwrap().ino;
  let root = fs.root();
  let mut host = TwoDeviceHost {
    fs,
    nested_inodes: std::collections::BTreeSet::from([nested]),
    dir_sync_devices: std::collections::BTreeSet::new(),
    media_sync_devices: Vec::new(),
    fail_dev2_media,
    enforce_dir_perms: true,
  };
  let mut store = store();
  let mut vol = Volume::create_overlay(
    &mut store,
    config(),
    BaseConfig {
      root,
      facts: host.facts(root).unwrap(),
      large_class_bytes: LARGE,
    },
  )
  .unwrap();
  {
    let mut view = vol.with_host(&mut host);
    let m_ino = view.resolve(&mut store, mount_path).unwrap().inode;
    view
      .chmod(&mut store, m_ino, 0o040_000 | mounted_mode)
      .unwrap();
    if let Some(pmode) = parent_mode {
      let p_ino = view.resolve(&mut store, "/parent").unwrap().inode;
      view.chmod(&mut store, p_ino, 0o040_000 | pmode).unwrap();
    }
  }
  let handles_before = host.fs.open_handles();
  let target = LandingTarget {
    dir: root,
    key: "/".into(),
  };
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut Session::sliced(),
  }
  .land(LandingRequest {
    media_durability: true,
    ..request(1)
  })
  .unwrap();
  (host, report, handles_before)
}

fn assert_posix_cross_device_chmod_done(
  parent_mode: Option<u32>,
  mounted_mode: u32,
  expected_written: usize,
) {
  let (host, report, handles_before) =
    run_posix_cross_device_chmod(parent_mode, mounted_mode, None);
  assert_eq!(
    report.state,
    LandingState::Done,
    "{parent_mode:?}/{mounted_mode:o}: {report:?}"
  );
  assert!(
    report.durability.media,
    "{parent_mode:?}/{mounted_mode:o}: {report:?}"
  );
  assert_eq!(
    (report.held, report.written),
    (0, expected_written),
    "{report:?}"
  );
  assert!(
    host.media_sync_devices.contains(&1),
    "{:?}",
    host.media_sync_devices
  );
  assert!(
    host.media_sync_devices.contains(&2),
    "{:?}",
    host.media_sync_devices
  );
  assert_eq!(
    host.fs.open_handles(),
    handles_before,
    "retained cross-device dir handle must close"
  );
}

/// §4.15 step 8, A-501, A-950 (cross-device `ChmodDir` to unreadable/unsearchable modes):
/// Do: chmod a nested device-2 mountpoint to `0111` and `0000` (both directly under `/` and beneath a device-1
/// `/parent` chmod'd to `0000`) under POSIX directory permission checks (`EACCES` on `open_dir` without `0o400` and on
/// `open_dir`/`entry_fingerprint` without parent `0o100`).
/// Expect: every healthy landing finishes `Done` with `durability.media == true`, `held == 0`, flushes BOTH devices
/// `[1, 2]`, and leaks zero open directory handles; when device 2 refuses its media flush, it still attempts device 2,
/// records `MediaUnsynced`, and holds every entry.
#[test]
fn cross_device_chmod_dir_to_restricted_modes_flushes_both_devices_and_closes_handles() {
  for (parent_mode, mounted_mode, expected_written) in [
    (None, 0o111, 1),
    (None, 0o000, 1),
    (Some(0o000), 0o700, 2),
    (Some(0o000), 0o111, 2),
  ] {
    assert_posix_cross_device_chmod_done(parent_mode, mounted_mode, expected_written);
  }
  let err = HostError::Unavailable(OsCode::Errno(EIO));
  let (host, report, handles_before) = run_posix_cross_device_chmod(None, 0o111, Some(err));
  assert_eq!(report.state, LandingState::Aborted, "{report:?}");
  assert!(!report.durability.media, "{report:?}");
  assert_eq!(report.held, 1, "{report:?}");
  assert!(
    host.media_sync_devices.contains(&2),
    "{:?}",
    host.media_sync_devices
  );
  assert!(
    report
      .degraded
      .contains(&Degradation::MediaUnsynced { error: err }),
    "{report:?}"
  );
  assert_eq!(
    host.fs.open_handles(),
    handles_before,
    "retained cross-device dir handle must close on failure"
  );
}
