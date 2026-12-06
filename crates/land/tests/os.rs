//! The landing over the operating system (Phase 1 task 11; §4.15 step 6, §4.13): a real
//! directory on the host's disk in the build output (`CARGO_TARGET_TMPDIR`, under `target/`),
//! on every host (A-50: never `/tmp`, never a RAM directory). Nothing is written outside that
//! directory; each test works in its own subdirectory named with the process id and removes it.
//!
//! Covered: the worked example's shape against the disk (bytes, modes, mtimes, symlinks,
//! removals, a directory rename), containment refusals (a symlink component, `..`), idempotent
//! re-run by hash, and T-1.15's real `kill -9` on the host's disk: a child process lands round after
//! round until killed; every file is then a whole round, never torn; the parent resumes with
//! the child's last landing id, sweeps its siblings and reaches the reference.
// Test harness code: an unwrap here is a failed test, which is what it should be.
#![allow(
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::panic,
  clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use slates_land::engine::{
  BatchBudget, HostSlot, LandingRequest, Observer, Unobserved, batch_budget, begin_landing,
};
use slates_land::engine::{Degradation, LandingReport, LandingState, Outcome};
#[cfg(unix)]
use slates_land::grant::{GrantScope, Surface};
#[cfg(unix)]
use slates_land::manifest::LandingEntry;
use slates_land::os::{OsLand, TargetRefusal};
#[cfg(unix)]
use slates_mem::arena::ChunkArena;
#[cfg(unix)]
use slates_mem::region::Region;
use slates_vfs::base::BaseConfig;
#[cfg(windows)]
use slates_vfs::host::OsCode;
use slates_vfs::host::{HostError, HostFs, LandFs};
#[cfg(unix)]
use slates_vfs::volume::StoreConfig;
use slates_vfs::volume::{Store, Volume};
#[cfg(unix)]
use slates_vfs::xattr::XattrSet;

mod common;
use common::{
  LARGE, Session, Setup, config, mkdir, read_through, rename, request, rm_r, scratch, store,
  unlink, write_file,
};
// A link in the volume, which the Unix tests and the Windows link test land (A-438).
use common::symlink;
// The pieces only the Unix tests use.
#[cfg(unix)]
use common::{LEASE_HOLDER, TERM_NS, mkdir_with_mode, target_lease_key};

/// Format: the environment variable that turns this binary into the kill test's child.
const CHILD_DIR: &str = "SLATES_LAND_CHILD_DIR";
/// Shape: files per round of the kill test.
const KILL_FILES: usize = 64;
/// Shape: how long the parent lets the child land before the kill, milliseconds; long enough
/// for several rounds (a round of 64 files measured under 5 ms on tmpfs; the parent waits for
/// the first round before the clock starts, so a slower disk only lands fewer rounds).
const KILL_AFTER_MS: u64 = 40;
/// Shape: the parent waits at most this long for the child's first round.
const CHILD_START_MS: u64 = 5_000;

/// The build output (`CARGO_TARGET_TMPDIR`, under `target/`): the real host directory this test lands into
/// and reads from (A-50: a landing writes the host's disk and a base is read from it, so tests exercise both
/// for real — never under `/tmp` and never in a RAM directory).
fn build_output() -> PathBuf {
  PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
}

/// A fresh working directory for one test, named with the process id, and its removal.
struct Workspace {
  path: PathBuf,
}

impl Workspace {
  fn new(base: &Path, test: &str) -> Self {
    let path = base.join(format!("slates-land-{}-{test}", std::process::id()));
    // The test harness is the one place a test writes a host path outside a landing: the
    // build-output directory it removes at the end (CLAUDE.md §4).
    #[allow(clippy::disallowed_methods)]
    std::fs::create_dir_all(&path).unwrap();
    Self { path }
  }
}

impl Drop for Workspace {
  fn drop(&mut self) {
    #[allow(clippy::disallowed_methods)]
    let _ = std::fs::remove_dir_all(&self.path);
  }
}

#[allow(clippy::disallowed_methods)]
fn seed_file(path: &Path, bytes: &[u8]) {
  std::fs::write(path, bytes).unwrap();
}

#[allow(clippy::disallowed_methods)]
fn seed_dir(path: &Path) {
  std::fs::create_dir_all(path).unwrap();
}

#[allow(clippy::disallowed_methods)]
fn read(path: &Path) -> Option<Vec<u8>> {
  std::fs::read(path).ok()
}

#[allow(clippy::disallowed_methods)]
fn names_in(path: &Path) -> Vec<String> {
  let mut names: Vec<String> = std::fs::read_dir(path)
    .unwrap()
    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
    .collect();
  names.sort();
  names
}

fn overlay_over(host: &mut OsLand, root: slates_vfs::host::HostDir, store: &mut Store) -> Volume {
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

/// The base of the worked example on the disk.
fn seed_example(root: &Path) {
  seed_dir(&root.join("src"));
  seed_file(&root.join("src/lib.rs"), b"base lib");
  seed_file(&root.join("src/gone.rs"), b"gone");
  seed_dir(&root.join("tree/deep"));
  seed_file(&root.join("tree/deep/leaf"), b"leaf");
  seed_dir(&root.join("moved"));
  seed_file(&root.join("moved/m"), b"m");
}

/// The overlay's edits: a replacement, a create, a delete, a mkdir with a file, a symlink, a
/// directory rename and a tree removal.
fn edit_example(vol: &mut Volume, host: &mut OsLand, store: &mut Store) {
  write_file(vol, host, store, "/src/lib.rs", b"edited lib");
  write_file(vol, host, store, "/src/new.rs", b"new");
  unlink(vol, host, store, "/src/gone.rs");
  mkdir(vol, host, store, "/out");
  write_file(vol, host, store, "/out/inner", b"inner");
  // Windows lands a link only where its account may make one (A-438): its own test,
  // `a_symlink_in_a_landing_is_a_windows_symbolic_link`, which skips loudly where it may not.
  #[cfg(unix)]
  symlink(vol, host, store, "/link", "src/lib.rs");
  rename(vol, host, store, "/moved", "/moved2");
  rm_r(vol, host, store, "/tree");
}

/// The disk after the worked example landed.
fn assert_example_on_disk(root: &Path) {
  assert_eq!(read(&root.join("src/lib.rs")).unwrap(), b"edited lib");
  assert_eq!(read(&root.join("src/new.rs")).unwrap(), b"new");
  assert!(read(&root.join("src/gone.rs")).is_none());
  assert_eq!(read(&root.join("out/inner")).unwrap(), b"inner");
  assert_eq!(read(&root.join("moved2/m")).unwrap(), b"m");
  assert!(!root.join("moved").exists());
  assert!(!root.join("tree").exists());
  #[cfg(unix)]
  {
    #[allow(clippy::disallowed_methods)]
    let link = std::fs::read_link(root.join("link")).unwrap();
    assert_eq!(link, Path::new("src/lib.rs"));
  }
  assert!(
    !names_in(root).iter().any(|n| n.starts_with(".slates-")),
    "{:?}",
    names_in(root)
  );
}

/// The worked example against a real directory, then an idempotent re-run.
#[test]
fn the_worked_example_lands_on_a_real_directory() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "example");
  seed_example(&ws.path);
  let (mut host, target) = OsLand::open_target(&ws.path).unwrap();
  let mut store = store();
  let mut vol = overlay_over(&mut host, target.dir, &mut store);
  edit_example(&mut vol, &mut host, &mut store);
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(1)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert!(
    report
      .entries
      .iter()
      .all(|e| e.outcome == Some(Outcome::Written)),
    "{report:?}"
  );
  assert!(report.durability.data_synced && report.durability.dirs_synced);
  assert_example_on_disk(&ws.path);
  // The volume reads the landed bytes from the disk now.
  assert_eq!(
    read_through(setup.vol, setup.host, setup.store, "/src/lib.rs"),
    b"edited lib"
  );
  // Idempotent: nothing left to plan.
  let presented = setup.present(&request(1));
  assert!(
    presented.manifest.entries.is_empty(),
    "{:?}",
    presented.manifest.entries
  );
}

/// A name at `alias` that redirects to the directory `real`, as an outsider makes one without privilege: a symbolic
/// link on Unix, a junction on Windows (`mklink /J`, whose arguments take backslashes).
fn redirect(real: &Path, alias: &Path) {
  #[cfg(unix)]
  {
    #[allow(clippy::disallowed_methods)]
    std::os::unix::fs::symlink(real, alias).unwrap();
  }
  #[cfg(windows)]
  {
    let backslashed = |path: &Path| path.to_string_lossy().replace('/', "\\");
    let made = Command::new("cmd")
      .args(["/C", "mklink", "/J"])
      .arg(backslashed(alias))
      .arg(backslashed(real))
      .output()
      .unwrap();
    assert!(made.status.success(), "mklink /J: {made:?}");
  }
}

/// Containment: a symlink (Unix) or junction (Windows) component and `..` are refused before the lease; a relative
/// path too.
#[test]
fn a_target_path_that_escapes_is_refused() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "escape");
  seed_dir(&ws.path.join("real"));
  redirect(&ws.path.join("real"), &ws.path.join("alias"));
  assert_eq!(
    OsLand::open_target(&ws.path.join("alias"))
      .err()
      .map(|e| format!("{e:?}")),
    Some(format!("{:?}", TargetRefusal::EscapesTarget))
  );
  assert_eq!(
    OsLand::open_target(&ws.path.join("real/../real"))
      .err()
      .map(|e| format!("{e:?}")),
    Some(format!("{:?}", TargetRefusal::EscapesTarget))
  );
  assert_eq!(
    OsLand::open_target(Path::new("relative/path"))
      .err()
      .map(|e| format!("{e:?}")),
    Some(format!("{:?}", TargetRefusal::NotAbsolute))
  );
  assert!(OsLand::open_target(&ws.path.join("real")).is_ok());
  seed_file(&ws.path.join("file"), b"ordinary file");
  assert_eq!(
    OsLand::open_target(&ws.path.join("file")).err(),
    Some(TargetRefusal::Unavailable(
      slates_vfs::host::HostError::NotDirectory
    ))
  );
  assert_eq!(
    OsLand::open_target(&ws.path.join("alias/child")).err(),
    Some(TargetRefusal::EscapesTarget)
  );
}

/// Containment *during* a landing, not only of the target root (`a_target_path_that_escapes_is_refused`
/// covers the root the human names). The engine resolves every manifest entry's path one component at a
/// time through the host's `open_dir` (`engine::open_dir_path`, which splits on the last separator and
/// opens each component), so a component that would leave the target is refused at that seam. The merge
/// service keys a path by only trimming a leading slash (`merge_service::canonical_path`), never rejecting
/// a `..`, so a green could hold an entry keyed `"../escape"`; the containment that makes such a key
/// harmless is the host seam's, proven here on a real directory. Every traversal seam the landing walk
/// steps through refuses `..` (the parent that holds the secret), `.`, and an embedded separator as a
/// single component, and the leaf write seam refuses `..` too, so the directory beside the target keeps
/// its file and its bytes and gains no entry — the landing opens, creates and writes only beneath the
/// target it was granted (R1, §4.15 containment).
#[test]
fn a_landing_component_never_steps_out_of_the_target() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "contain");
  seed_dir(&ws.path.join("target"));
  seed_file(&ws.path.join("SECRET"), b"outside the target");
  let (mut host, target) = OsLand::open_target(&ws.path.join("target")).unwrap();
  let root = target.dir;
  // The one seam the landing walk steps through refuses every component that would leave the target.
  assert_eq!(
    host.open_dir(root, "..").err(),
    Some(HostError::NotFound),
    "open_dir .."
  );
  assert_eq!(
    host.open_dir(root, ".").err(),
    Some(HostError::NotFound),
    "open_dir ."
  );
  assert_eq!(
    host.open_dir(root, "mid/escape").err(),
    Some(HostError::NotFound),
    "open_dir embedded separator"
  );
  assert_eq!(
    host.open_file(root, "..").err(),
    Some(HostError::NotFound),
    "open_file .."
  );
  // The leaf write seam never creates in the parent either. How it refuses to differs by host and both are
  // containment: where an unnamed create exists (Linux `O_TMPFILE` on the directory's own `"."`) the name is never
  // consulted at all and the file is inside the target by construction, so the call succeeds and reaches nothing
  // outside; where it does not (macOS), the named fallback is an exclusive create of `..`, which already exists,
  // and is refused. What must hold on every host is that nothing appeared outside the target — asserted below.
  #[cfg(target_os = "linux")]
  assert!(
    host.create_temp(root, "..").is_ok(),
    "create_temp .. (the unnamed create ignores the name and lands inside the target)"
  );
  #[cfg(not(target_os = "linux"))]
  assert!(
    host.create_temp(root, "..").is_err(),
    "create_temp .. (the named fallback must refuse)"
  );
  // Beside the target: the secret keeps its bytes and the parent gained no entry (only SECRET and target).
  assert_eq!(
    read(&ws.path.join("SECRET")).unwrap(),
    b"outside the target"
  );
  assert_eq!(names_in(&ws.path).len(), 2, "{:?}", names_in(&ws.path));
}

/// CVE-2026-17106 (moby/go-archive) and the CVE-2025-9566 (Podman) / CVE-2026-23954 (LXD) class: an
/// archive or manifest carries a symlink entry, then a *later* entry is written *through* it, and because
/// the extractor's check was lexical (the link target "looked local") while the OS resolved the link, the
/// later write landed outside the destination. slates never does a lexical check: a landing resolves every
/// manifest component with `O_DIRECTORY|O_NOFOLLOW` (`os.rs dir_flags`, base `open_dir`/`open_file`), so a
/// component that is a symlink is refused at that seam rather than followed — whatever a green keyed as the
/// parent of a later entry (a green is a flat map of path strings, so it *can* hold both `"through"` and
/// `"through/evil"`). Proven on a real directory with a symlink aimed at the parent that holds the secret:
/// the walk step (open as a directory) and the leaf step (open as a file) both refuse, so a sibling entry
/// keyed through it can never be created outside, and the secret keeps its bytes (R1, §4.15 containment).
#[cfg(unix)]
#[test]
fn a_landing_never_walks_a_manifest_path_through_a_symlink() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "symthrough");
  seed_dir(&ws.path.join("target"));
  seed_file(&ws.path.join("SECRET"), b"outside the target");
  // A symlink inside the target aimed at the parent that holds the secret, as a malicious manifest's
  // symlink entry would leave it before a later entry tried to write `through/<name>`.
  #[allow(clippy::disallowed_methods)]
  std::os::unix::fs::symlink(&ws.path, ws.path.join("target/through")).unwrap();
  let (mut host, target) = OsLand::open_target(&ws.path.join("target")).unwrap();
  let root = target.dir;
  // The walk step — descending into the symlink to create a child under it — is refused (NOFOLLOW).
  assert!(
    host.open_dir(root, "through").is_err(),
    "a symlink is never descended as a directory"
  );
  // The leaf step — opening the symlink itself as a file — is refused too (never the outside target).
  assert!(
    host.open_file(root, "through").is_err(),
    "a symlink is never opened as a file"
  );
  // The secret beside the target keeps its bytes and the parent gained no entry.
  assert_eq!(
    read(&ws.path.join("SECRET")).unwrap(),
    b"outside the target"
  );
  assert_eq!(names_in(&ws.path).len(), 2, "{:?}", names_in(&ws.path));
}

/// AC-1.10 / R1: a scratch landing preserves the real target directory and writes its tree
/// beneath that directory, without leaving a sibling outside the grant.
#[test]
fn a_scratch_volume_into_an_empty_real_directory_preserves_the_target() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "stage");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  for d in 0..4 {
    mkdir(&mut vol, &mut host, &mut store, &format!("/d{d}"));
    for f in 0..25 {
      write_file(
        &mut vol,
        &mut host,
        &mut store,
        &format!("/d{d}/f{f}"),
        format!("{d}/{f}").as_bytes(),
      );
    }
  }
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(2)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  let (mut reopened, current) = OsLand::open_target(&ws.path.join("out")).unwrap();
  assert_eq!(
    host.fingerprint_dir(target.dir).unwrap().ino,
    reopened.fingerprint_dir(current.dir).unwrap().ino
  );
  assert_eq!(report.written, 104);
  assert_eq!(read(&ws.path.join("out/d2/f3")).unwrap(), b"2/3");
  assert!(!names_in(&ws.path).iter().any(|n| n.starts_with(".slates-")));
  assert!(vol.is_overlay());
  assert_eq!(
    read_through(&mut vol, &mut host, &mut store, "/d2/f3"),
    b"2/3"
  );
}

/// T-1.15's rounds as one test (A-185). Do: land a scratch volume holding `/f` into an empty real directory, write new
/// bytes to `/f` in the volume and land again. Expect: both landings `Done`, the second `Written` over the file the first
/// placed, and the disk holding the second bytes. On Windows the second replaces by moves (NTFS has no exchange), so the
/// file the first placed is moved aside and checked against its witness: every bit the first landing's writes and
/// renames left on it must read as the same object.
#[test]
fn a_file_a_landing_placed_is_replaced_by_the_next_landing() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "again");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  write_file(&mut vol, &mut host, &mut store, "/f", b"first landing");
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let first = setup.land(request(1)).unwrap();
  assert_eq!(first.state, LandingState::Done, "{first:?}");
  write_file(setup.vol, setup.host, setup.store, "/f", b"second landing");
  let second = setup.land(request(2)).unwrap();
  assert_eq!(second.state, LandingState::Done, "{second:?}");
  assert_eq!(
    second
      .entries
      .iter()
      .map(|entry| entry.outcome.clone())
      .collect::<Vec<_>>(),
    vec![Some(Outcome::Written)],
    "{second:?}"
  );
  assert_eq!(read(&ws.path.join("out/f")).unwrap(), b"second landing");
}

/// Format: `ERROR_PRIVILEGE_NOT_HELD` (winerror.h): what the writer's link set answers on an account without
/// `SeCreateSymbolicLinkPrivilege` (A-568).
#[cfg(windows)]
const PRIVILEGE_NOT_HELD: u32 = 1314;

/// Whether `path`'s entry in `report` failed for the link privilege this account does not hold (A-568): the writer is
/// its own probe, so a test's expectation and the landing never disagree about whether a link may be made.
#[cfg(windows)]
fn failed_for_the_link_privilege(report: &LandingReport, path: &str) -> bool {
  report.entries.iter().any(|entry| {
    &*entry.path == path
      && entry.outcome
        == Some(Outcome::Failed {
          code: Some(OsCode::Win32(PRIVILEGE_NOT_HELD)),
        })
  })
}

/// A landing whose link `path` failed alone for the link privilege (A-568): every other entry written, the landing
/// `Partial` and never crashed.
#[cfg(windows)]
fn assert_only_the_link_failed(report: &LandingReport, path: &str) {
  eprintln!(
    "the link {path} failed alone: this account may not make a symbolic link through the writer's route (A-568)"
  );
  assert_eq!(report.state, LandingState::Partial, "{report:?}");
  assert!(
    !report
      .degraded
      .iter()
      .any(|degraded| matches!(degraded, Degradation::Crashed { .. })),
    "{report:?}"
  );
  assert!(
    report
      .entries
      .iter()
      .filter(|entry| &*entry.path != path)
      .all(|entry| entry.outcome == Some(Outcome::Written)),
    "{report:?}"
  );
}

/// A-438, A-568 (a volume link in A-275's form, landed, or failed alone where this account may not make one). Do: land a
/// scratch volume holding `/src/lib.rs` and the relative link `/lib/link` to `../src/lib.rs` into an empty real
/// directory. Expect, where the writer may make the link (the privilege held: an administrator, CI's runner): the
/// landing `Done` with every entry written; the link a Windows file symbolic link whose target reads `..\src\lib.rs`
/// (the volume's `/` as `\`); the file's bytes read through it; and no hidden name left where the link was staged.
/// Where it may not (a standard account, in Developer Mode or not: `CreateSymbolicLinkW`'s unprivileged flag is no route
/// a handle-relative writer may take, measured on jupiter): the link's entry failed alone by `ERROR_PRIVILEGE_NOT_HELD`,
/// the rest written, nothing at the link's name and no hidden name left; the branch taken is printed. Before A-568 a
/// `CreateSymbolicLinkW` probe decided, which Developer Mode lets where the writer may not, and the landing ended
/// `Aborted` there.
#[cfg(windows)]
#[test]
#[allow(clippy::disallowed_methods)]
fn a_symlink_in_a_landing_is_a_windows_symbolic_link_or_fails_alone() {
  use std::os::windows::fs::FileTypeExt;
  let ram = build_output();
  let ws = Workspace::new(&ram, "link");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  mkdir(&mut vol, &mut host, &mut store, "/src");
  write_file(&mut vol, &mut host, &mut store, "/src/lib.rs", b"lib");
  mkdir(&mut vol, &mut host, &mut store, "/lib");
  symlink(
    &mut vol,
    &mut host,
    &mut store,
    "/lib/link",
    "../src/lib.rs",
  );
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(1)).unwrap();
  let lib = ws.path.join("out").join("lib");
  if failed_for_the_link_privilege(&report, "/lib/link") {
    assert_only_the_link_failed(&report, "/lib/link");
    assert!(
      names_in(&lib).is_empty(),
      "nothing at the link's name, no hidden name left"
    );
    return;
  }
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert!(
    report
      .entries
      .iter()
      .all(|entry| entry.outcome == Some(Outcome::Written)),
    "{report:?}"
  );
  let kind = std::fs::symlink_metadata(lib.join("link"))
    .unwrap()
    .file_type();
  assert!(kind.is_symlink_file(), "a file symbolic link: {kind:?}");
  assert_eq!(
    std::fs::read_link(lib.join("link")).unwrap(),
    Path::new(r"..\src\lib.rs")
  );
  assert_eq!(
    std::fs::read(lib.join("link")).unwrap(),
    b"lib",
    "read through the link"
  );
  assert_eq!(
    names_in(&lib),
    ["link"],
    "nothing but the link: no staged name left"
  );
}

/// Format: the environment variable naming a writable directory on a ReFS volume or a Dev Drive, where the reflink test
/// lands (a runner makes one from a VHD it formats; without it the test skips, saying so).
#[cfg(windows)]
const REFS_DIR: &str = "SLATES_TEST_REFS_DIR";

/// A-445 (a reflink in a Windows landing, ReFS block cloning). Do: land a scratch volume holding two files with the same
/// bytes (three 64 KiB clusters and 17 bytes, so the last cluster is partial on either of ReFS's clusters) and one with
/// other bytes, into a directory on a volume that shares clusters (`SLATES_TEST_REFS_DIR`; skipped loudly without one,
/// or where the volume says it shares nothing). Expect the landing `Done`, every entry written, the second identical
/// file cloned (`cloned` 1), both identical files whole at their exact length, and no hidden name left.
#[cfg(windows)]
#[test]
#[allow(clippy::disallowed_methods)]
fn a_duplicate_file_is_cloned_on_a_volume_that_shares_clusters() {
  let Some(refs) = std::env::var_os(REFS_DIR) else {
    eprintln!("skipped: {REFS_DIR} names no directory on a ReFS volume or a Dev Drive");
    return;
  };
  let ws = Workspace::new(Path::new(&refs), "clone");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  if !host.capabilities(target.dir).unwrap().reflink {
    eprintln!(
      "skipped: the volume under {} shares no clusters between files",
      ws.path.display()
    );
    return;
  }
  let same: Vec<u8> = (0..3 * 65_536 + 17u32)
    .map(|at| u8::try_from(at % 251).unwrap())
    .collect();
  let mut store = store();
  let mut vol = scratch(&mut store);
  write_file(&mut vol, &mut host, &mut store, "/a.bin", &same);
  write_file(&mut vol, &mut host, &mut store, "/b.bin", &same);
  write_file(&mut vol, &mut host, &mut store, "/c.bin", b"other");
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(1)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert!(
    report
      .entries
      .iter()
      .all(|entry| entry.outcome == Some(Outcome::Written)),
    "{report:?}"
  );
  assert_eq!(report.cloned, 1, "{report:?}");
  let out = ws.path.join("out");
  assert_eq!(read(&out.join("a.bin")).unwrap(), same);
  assert_eq!(
    read(&out.join("b.bin")).unwrap(),
    same,
    "the clone, whole at its exact length"
  );
  assert_eq!(read(&out.join("c.bin")).unwrap(), b"other");
  assert_eq!(
    names_in(&out),
    ["a.bin", "b.bin", "c.bin"],
    "no hidden name left"
  );
}

/// Format: `FILE_ATTRIBUTE_READONLY` (winnt.h), as `MetadataExt::file_attributes` reads it.
#[cfg(windows)]
const READONLY: u32 = 0x1;
/// Format: `FILE_ATTRIBUTE_ARCHIVE` (winnt.h): NTFS sets it on a file it makes or writes, and a backup clears it once it
/// has copied the file.
#[cfg(windows)]
const ARCHIVE: u32 = 0x20;
/// Format: a read-only regular file's mode (`S_IFREG | 0o444`).
#[cfg(windows)]
const READ_ONLY_FILE_MODE: u32 = 0o100_444;

/// The attribute word of the entry at `path` itself (Windows).
#[cfg(windows)]
#[allow(clippy::disallowed_methods)]
fn attributes_of(path: &Path) -> u32 {
  use std::os::windows::fs::MetadataExt;
  std::fs::symlink_metadata(path).unwrap().file_attributes()
}

/// Clears the `ARCHIVE` bit of the file at `path`, as a backup does once it has copied the file (`attrib -A`, whose
/// argument takes backslashes).
#[cfg(windows)]
fn clear_archive(path: &Path) {
  let cleared = Command::new("attrib")
    .arg("-A")
    .arg(path.to_string_lossy().replace('/', "\\"))
    .output()
    .unwrap();
  assert!(cleared.status.success(), "attrib -A: {cleared:?}");
  assert_eq!(
    attributes_of(path) & ARCHIVE,
    0,
    "attrib -A cleared the bit"
  );
}

/// A-185, A-262 (a file's read-only state is its mode). Do: land a scratch volume holding a writable file (0644) and a
/// read-only one (0444) into an empty real directory on NTFS. Expect: both land, each holding `ARCHIVE`, as NTFS marks
/// every file it writes for the next backup; the read-only one holds `READONLY` and the writable one does not. The rename
/// that places a file sets `ARCHIVE` whatever its mode's write left (an attribute word written whole lands the same,
/// run 44367207034), so what this holds is the mode's mapping and the bit a backup reads.
#[cfg(windows)]
#[test]
fn a_landed_file_keeps_its_archive_bit_and_takes_read_only_from_its_mode() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "archive-kept");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  write_file(&mut vol, &mut host, &mut store, "/writable", b"writable");
  common::write_file_with_mode(
    &mut vol,
    &mut host,
    &mut store,
    "/read-only",
    b"read only",
    READ_ONLY_FILE_MODE,
  );
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(1)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  let writable = attributes_of(&ws.path.join("out/writable"));
  let read_only = attributes_of(&ws.path.join("out/read-only"));
  assert_eq!(
    writable & (ARCHIVE | READONLY),
    ARCHIVE,
    "the writable file's attributes: {writable:#x}"
  );
  assert_eq!(
    read_only & (ARCHIVE | READONLY),
    ARCHIVE | READONLY,
    "the read-only file's attributes: {read_only:#x}"
  );
}

/// Format: `FILE_ATTRIBUTE_HIDDEN` (winnt.h).
#[cfg(windows)]
const HIDDEN: u32 = 0x2;
/// Format: `FILE_ATTRIBUTE_SYSTEM` (winnt.h).
#[cfg(windows)]
const SYSTEM: u32 = 0x4;

/// Lands into the empty real directory `out` a scratch volume holding a directory `/d` the drive made read-only and
/// hidden, a file in it the drive made system and hidden, and the relative link `/to_d` to `d` that Windows made as a
/// directory link (A-451).
#[cfg(windows)]
fn land_bits_and_a_directory_link(out: &Path) -> LandingReport {
  use slates_vfs::inode::{Kind, WindowsAttributes};
  let (mut host, target) = OsLand::open_target(out).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  mkdir(&mut vol, &mut host, &mut store, "/d");
  write_file(
    &mut vol,
    &mut host,
    &mut store,
    "/d/f.rs",
    b"in a hidden directory",
  );
  symlink(&mut vol, &mut host, &mut store, "/to_d", "d");
  for (path, bits, kind) in [
    ("/d", READONLY | HIDDEN, Kind::Dir),
    ("/d/f.rs", SYSTEM | HIDDEN, Kind::File),
    (
      "/to_d",
      u32::from(WindowsAttributes::LINK_DIRECTORY),
      Kind::Symlink,
    ),
  ] {
    common::set_windows_bits(&mut vol, &mut host, &mut store, path, bits, kind);
  }
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  setup.land(request(1)).unwrap()
}

/// The directory `out/d` holding `READONLY | HIDDEN`, and its file `SYSTEM | HIDDEN` and `ARCHIVE` (the rename that
/// places it sets that bit) and not `READONLY` (its mode can write) (A-451).
#[cfg(windows)]
fn assert_the_bits_landed(out: &Path) {
  let directory = attributes_of(&out.join("d"));
  assert_eq!(
    directory & (READONLY | HIDDEN | SYSTEM),
    READONLY | HIDDEN,
    "the directory's attributes: {directory:#x}"
  );
  let file = attributes_of(&out.join("d").join("f.rs"));
  assert_eq!(
    file & (READONLY | HIDDEN | SYSTEM | ARCHIVE),
    SYSTEM | HIDDEN | ARCHIVE,
    "the file's attributes: {file:#x}"
  );
}

/// `out/to_d` a Windows directory symbolic link whose target reads `d`, the file listed through it (A-451).
#[cfg(windows)]
#[allow(clippy::disallowed_methods)]
fn assert_the_directory_link_landed(out: &Path) {
  use std::os::windows::fs::FileTypeExt;
  let kind = std::fs::symlink_metadata(out.join("to_d"))
    .unwrap()
    .file_type();
  assert!(kind.is_symlink_dir(), "a directory symbolic link: {kind:?}");
  assert_eq!(
    std::fs::read_link(out.join("to_d")).unwrap(),
    Path::new("d")
  );
  assert_eq!(
    names_in(&out.join("to_d")),
    ["f.rs"],
    "the directory listed through the link"
  );
}

/// A-451, A-568 (the volume's Windows bits land, and a directory link as a directory link, or failed alone where this
/// account may not make one). Do: land [`land_bits_and_a_directory_link`]'s volume into an empty real directory on NTFS.
/// Expect the directory and its file to hold their bits ([`assert_the_bits_landed`]) either way. Where the writer may
/// make the link: the landing `Done` with every entry written, the link a Windows directory symbolic link
/// ([`assert_the_directory_link_landed`]), and no hidden name left. Where it may not (a standard account, in Developer
/// Mode or not, A-568): the link's entry failed alone by `ERROR_PRIVILEGE_NOT_HELD`, the rest written, nothing at the
/// link's name and no hidden name left; the branch taken is printed. Before A-451 the bits stayed in the volume and a
/// directory link landed as a file link; before A-568 a `CreateSymbolicLinkW` probe decided, which Developer Mode lets
/// where the writer may not.
#[cfg(windows)]
#[test]
fn the_volumes_windows_bits_land_and_a_directory_link_lands_as_one() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "windows-bits");
  let out = ws.path.join("out");
  seed_dir(&out);
  let report = land_bits_and_a_directory_link(&out);
  assert_the_bits_landed(&out);
  if failed_for_the_link_privilege(&report, "/to_d") {
    assert_only_the_link_failed(&report, "/to_d");
    assert_eq!(names_in(&out), ["d"], "no link and no hidden name left");
    return;
  }
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert!(
    report
      .entries
      .iter()
      .all(|entry| entry.outcome == Some(Outcome::Written)),
    "{report:?}"
  );
  assert_the_directory_link_landed(&out);
  assert_eq!(names_in(&out), ["d", "to_d"], "no hidden name left");
}

/// A-185. Do: on NTFS, seed a file and clear its `ARCHIVE` bit as a backup does; over the directory, write new bytes to
/// the file in an overlay and land it. Expect: the landing replaces the file (`Done`, its entry `Written`, the disk
/// holding the new bytes). NTFS has no exchange, so the engine moves the old file aside and checks it there against its
/// witness, and the move may set `ARCHIVE` again (the attribute word after the move is printed): the check sets that
/// bit aside, as it does the ctime and the birth time a move changes, and still compares the bytes.
#[cfg(windows)]
#[test]
fn a_file_whose_archive_bit_a_backup_cleared_is_replaced_by_a_landing() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "archive-cleared");
  seed_file(&ws.path.join("kept"), b"backed up");
  clear_archive(&ws.path.join("kept"));
  let (mut host, target) = OsLand::open_target(&ws.path).unwrap();
  let mut store = store();
  let mut vol = overlay_over(&mut host, target.dir, &mut store);
  write_file(
    &mut vol,
    &mut host,
    &mut store,
    "/kept",
    b"edited after the backup",
  );
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(1)).unwrap();
  let after = attributes_of(&ws.path.join("kept"));
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert!(
    report
      .entries
      .iter()
      .all(|entry| entry.outcome == Some(Outcome::Written)),
    "attributes after: {after:#x}; {report:?}"
  );
  assert_eq!(
    read(&ws.path.join("kept")).unwrap(),
    b"edited after the backup"
  );
}

/// Sets the `READONLY` bit of the file at `path`, as a person's `attrib +R` does (its argument takes backslashes).
#[cfg(windows)]
fn set_read_only(path: &Path) {
  let set = Command::new("attrib")
    .arg("+R")
    .arg(path.to_string_lossy().replace('/', "\\"))
    .output()
    .unwrap();
  assert!(set.status.success(), "attrib +R: {set:?}");
  assert_eq!(
    attributes_of(path) & READONLY,
    READONLY,
    "attrib +R set the bit"
  );
}

/// A-519 (a read-only file's metadata entry lands). Do: over a real directory on NTFS holding a file a person made
/// read-only (`attrib +R`), mark the file hidden through an overlay, its bytes and mode untouched, and land. Expect the
/// landing `Done` with its one entry written: the disk's file `HIDDEN` and still `READONLY`, its bytes as they were.
/// Before A-519 the entry failed alone: NTFS refuses a read-only file the handle that may write (MS-FSA 2.1.5.1.2.1),
/// which the barrier's `FlushFileBuffers` needed; the file is now opened to write its attributes alone, write-through.
#[cfg(windows)]
#[test]
fn a_read_only_files_metadata_entry_lands() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "read-only-meta");
  seed_file(&ws.path.join("locked"), b"read only");
  set_read_only(&ws.path.join("locked"));
  let (mut host, target) = OsLand::open_target(&ws.path).unwrap();
  let mut store = store();
  let mut vol = overlay_over(&mut host, target.dir, &mut store);
  common::set_windows_bits(
    &mut vol,
    &mut host,
    &mut store,
    "/locked",
    HIDDEN | ARCHIVE,
    slates_vfs::inode::Kind::File,
  );
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(1)).unwrap();
  let after = attributes_of(&ws.path.join("locked"));
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert_eq!(
    report
      .entries
      .iter()
      .map(|entry| entry.outcome.clone())
      .collect::<Vec<_>>(),
    vec![Some(Outcome::Written)],
    "attributes after: {after:#x}; {report:?}"
  );
  assert_eq!(
    after & (READONLY | HIDDEN),
    READONLY | HIDDEN,
    "attributes after: {after:#x}"
  );
  assert_eq!(read(&ws.path.join("locked")).unwrap(), b"read only");
}

/// §4.15 step 6 (a directory's mode lands as recorded). Do: under the conventional umask 022, land a scratch
/// volume holding `/shared` (0775), `/private` (0700) and a file in each into an empty real directory. Expect:
/// each directory on the disk has exactly its recorded mode. Before 2026-10-01 the landed directory was made
/// with `mkdirat(mode)` and nothing after it, so the process umask cleared bits the volume held: 0775 landed
/// 0755 (found by the Linux container lane's hermeticity run, whose harness made its directories under umask 002).
#[cfg(unix)]
#[test]
fn a_landed_directory_keeps_its_mode_whatever_the_umask() {
  // The conventional umask, so the test means the same on every host; the landing must not depend on it.
  let _previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
  let ram = build_output();
  let ws = Workspace::new(&ram, "modes");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  for (path, mode) in [("/shared", 0o775), ("/private", 0o700)] {
    mkdir_with_mode(&mut vol, &mut host, &mut store, path, mode);
    write_file(&mut vol, &mut host, &mut store, &format!("{path}/f"), b"x");
  }
  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(2)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  use std::os::unix::fs::PermissionsExt;
  for (name, mode) in [("shared", 0o775), ("private", 0o700)] {
    #[allow(clippy::disallowed_methods)] // the test's own landed directory, read back
    let landed = std::fs::metadata(ws.path.join("out").join(name))
      .unwrap()
      .permissions()
      .mode()
      & 0o7777;
    assert_eq!(landed, mode, "{name} landed {landed:o}, recorded {mode:o}");
  }
}

/// §4.13, §4.15 step 6, A-94, R10 — the privilege-escalation boundary of the one disk-write path. A setuid file
/// whose *volume* owner is root (uid 0) lands as a file owned by the daemon's own euid, never root, so it is
/// setuid to an unprivileged self — not a setuid-root binary. On a loopback mount AUTH_NONE maps the caller to
/// root (§4.13), so an agent can create a uid-0, setuid file inside its own volume; the containment is that
/// `land` creates every file with `openat(O_CREAT)` as its own euid and has no `fchown` (R10: no privilege is
/// ever required or taken), so a recorded owner cannot reach the disk. A-94 keeps the setuid *bit* — root-fs
/// images stay buildable through slates — inert here because the owner is the unprivileged daemon. Do: record a
/// file owned by a uid that is not this process's euid (uid 0 when unprivileged, else a nonzero uid) with mode
/// `04755`, land it, and read the disk file. Expect: owned by the process's euid, never the recorded uid; the
/// setuid bit present. A regression against a future `fchown` added to `land` for "ownership fidelity", which
/// would turn a recorded uid-0 setuid file into a setuid-root binary on disk.
#[cfg(unix)]
#[test]
fn a_landed_setuid_file_is_owned_by_the_daemon_never_the_recorded_root() {
  use std::os::unix::fs::MetadataExt;
  let ram = build_output();
  let ws = Workspace::new(&ram, "setuid");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);

  // A real binary an agent would plant: a shell script, owner-executable and world-readable, setuid.
  write_file(
    &mut vol,
    &mut host,
    &mut store,
    "/exploit",
    b"#!/bin/sh\nid\n",
  );
  let no = {
    let (dir, name) = common::split("/exploit");
    let d = common::dir_of(&mut vol, &mut host, &mut store, dir);
    vol
      .with_host(&mut host)
      .lookup(&mut store, d, name)
      .unwrap()
      .inode
  };
  // Record an owner that is NOT this process's euid, so the assertion proves land used its own euid and ignored
  // the recorded one. uid 0 (root) is the escalation case when the daemon is unprivileged; when the test itself
  // runs as root (a container lane), a nonzero uid keeps the claim non-vacuous either way.
  let euid = rustix::process::geteuid().as_raw();
  let recorded_uid = if euid == 0 { 65_534 } else { 0 };
  vol
    .chown(&mut store, no, recorded_uid, recorded_uid)
    .unwrap();
  vol.chmod(&mut store, no, 0o104_755).unwrap();

  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(2)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");

  #[allow(clippy::disallowed_methods)] // the test's own landed file, read back
  let meta = std::fs::metadata(ws.path.join("out").join("exploit")).unwrap();
  // The escalation boundary: the disk file is owned by this process's euid, never the volume-recorded uid.
  assert_eq!(
    meta.uid(),
    euid,
    "land created the file as recorded uid {recorded_uid} rather than its own euid {euid}: a chown reached disk"
  );
  assert_ne!(
    meta.uid(),
    recorded_uid,
    "the volume-recorded owner {recorded_uid} reached the disk — a setuid-to-that-uid binary"
  );
  // A-94: the setuid bit lands as recorded (root-fs images stay buildable); inert because the owner above is the
  // unprivileged daemon, not root.
  assert_eq!(
    meta.mode() & 0o7777,
    0o4755,
    "the setuid file landed {:o}, not 04755 (A-94: the bit lands as recorded)",
    meta.mode() & 0o7777
  );
}

/// A landing materializes no extended attribute, so a file an agent marks with `security.capability` (a Linux
/// file capability) reaches the human's disk carrying no such attribute — the capability analog of the setuid
/// guard above. The volume is a faithful byte store and holds any attribute name (`check_name` filters only NUL
/// and length, never the `security`/`trusted`/`system` namespaces, as it should for an in-memory store); the
/// host-safety boundary is the landing, whose write seam (`HostFs`) has no set-xattr verb and whose landing
/// manifest carries no attribute, so every one is dropped. Without this, a future "xattr fidelity" verb added to
/// `land` would turn a recorded `security.capability = cap_setuid+ep` into a real file capability on a binary an
/// agent planted — privilege on the host from inside the sandbox, exactly the shape of CVE-2023-0386's capability
/// cousins. Do: write a file, set `security.capability` on it in the volume (asserting the volume holds it), land
/// it, read the disk file back. Expect: the file's bytes land (non-vacuity: the landing ran to completion), and
/// `security.capability` is absent on disk (reading it fails: no such attribute).
#[cfg(unix)]
#[test]
fn a_landing_never_materializes_a_security_capability_xattr() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "capxattr");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);

  // A real binary an agent would plant, then mark with a Linux file capability.
  write_file(
    &mut vol,
    &mut host,
    &mut store,
    "/exploit",
    b"#!/bin/sh\nid\n",
  );
  let no = {
    let (dir, name) = common::split("/exploit");
    let d = common::dir_of(&mut vol, &mut host, &mut store, dir);
    vol
      .with_host(&mut host)
      .lookup(&mut store, d, name)
      .unwrap()
      .inode
  };
  // VFS_CAP_DATA for cap_setuid, effective: revision-2 magic with the effective flag, CAP_SETUID (bit 7) in the
  // permitted set. The exact bits are immaterial to the guard — the point is this attribute never reaches disk.
  let cap_name: &[u8] = b"security.capability";
  let cap_value: [u8; 20] = [
    0x00, 0x80, 0x00,
    0x02, // magic_etc: VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE (little-endian)
    0x80, 0x00, 0x00, 0x00, // permitted[0]: CAP_SETUID (bit 7)
    0x80, 0x00, 0x00, 0x00, // inheritable[0]: CAP_SETUID (bit 7)
    0x00, 0x00, 0x00, 0x00, // permitted[1]
    0x00, 0x00, 0x00, 0x00, // inheritable[1]
  ];
  vol
    .xattr_set(&mut store, no, cap_name, &cap_value, XattrSet::Create)
    .unwrap();
  // Non-vacuity: the volume really holds the attribute, so "absent on disk" means the landing dropped it.
  assert!(
    vol
      .xattr_names(&store, no)
      .unwrap()
      .iter()
      .any(|n| &**n == cap_name),
    "the volume must hold security.capability before landing, or the disk check is vacuous"
  );

  let mut session = Session::new();
  let mut setup = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  };
  let report = setup.land(request(2)).unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");

  let landed = ws.path.join("out").join("exploit");
  // Non-vacuity: the file itself landed with its bytes — the landing ran, so an absent attribute is a drop,
  // not a failed landing.
  #[allow(clippy::disallowed_methods)] // the test's own landed file, read back
  let bytes = std::fs::read(&landed).unwrap();
  assert_eq!(bytes, b"#!/bin/sh\nid\n", "the planted file did not land");

  // The escalation boundary: the landed file carries no security.capability — reading the attribute fails (no
  // such attribute) because the landing materialized no extended attribute at all.
  let mut buf = [0u8; 64];
  let read = rustix::fs::getxattr(&landed, "security.capability", &mut buf[..]);
  assert!(
    read.is_err(),
    "security.capability reached the disk ({read:?}) — a file capability landed from inside the sandbox"
  );
}

// ---------------------------------------------------------------- kill -9

/// The bytes of file `f` in round `r`.
fn round_bytes(round: u64, file: usize) -> Vec<u8> {
  format!("round {round} file {file}").into_bytes()
}

/// The child: lands round after round into `dir` until killed, printing each landing id
/// before it starts (the parent resumes with the last one printed).
#[test]
fn kill_child_landing_loop() {
  let Some(dir) = std::env::var_os(CHILD_DIR) else {
    return;
  };
  let dir = PathBuf::from(dir);
  let (mut host, target) = OsLand::open_target(&dir).unwrap();
  let mut store = store();
  let mut vol = overlay_over(&mut host, target.dir, &mut store);
  let mut session = Session::new();
  for round in 1u64.. {
    for f in 0..KILL_FILES {
      write_file(
        &mut vol,
        &mut host,
        &mut store,
        &format!("/f{f}"),
        &round_bytes(round, f),
      );
    }
    println!("landing {round}");
    let report = Setup {
      host: &mut host,
      target: &target,
      vol: &mut vol,
      store: &mut store,
      session: &mut session,
    }
    .land(request(round))
    .unwrap();
    assert_eq!(report.state, LandingState::Done, "{report:?}");
    println!("landed {round}");
  }
}

/// Spawns the child landing loop and returns its stdout after the first round landed and the
/// kill: the parent lets it run `KILL_AFTER_MS` past its first round.
fn run_child_until_killed(dir: &Path) -> String {
  use std::io::Read;
  let exe = std::env::current_exe().unwrap();
  let mut child = Command::new(exe)
    .args(["--exact", "kill_child_landing_loop", "--nocapture"])
    .env(CHILD_DIR, dir)
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
  let started = Instant::now();
  let mut stdout = child.stdout.take().unwrap();
  let mut seen = String::new();
  let mut buf = [0u8; 4096];
  while !seen.contains("landed 1") && started.elapsed() < Duration::from_millis(CHILD_START_MS) {
    let n = stdout.read(&mut buf).unwrap();
    if n == 0 {
      break;
    }
    seen.push_str(&String::from_utf8_lossy(&buf[..n]));
  }
  // The test harness times the kill; shipped code never sleeps (D-9).
  #[allow(clippy::disallowed_methods)]
  std::thread::sleep(Duration::from_millis(KILL_AFTER_MS));
  child.kill().unwrap();
  let _ = child.wait();
  let mut rest = String::new();
  let _ = stdout.read_to_string(&mut rest);
  seen.push_str(&rest);
  seen
}

/// The last landing id the child printed before the kill.
fn last_landing_started(seen: &str) -> u64 {
  seen
    .lines()
    .filter_map(|l| l.strip_prefix("landing "))
    .filter_map(|n| n.trim().parse().ok())
    .max()
    .unwrap_or(0)
}

/// Every file is a whole round up to `last`, never torn.
fn assert_whole_rounds(root: &Path, last: u64) {
  for f in 0..KILL_FILES {
    let bytes = read(&root.join(format!("f{f}"))).unwrap();
    let whole = (0..=last).any(|r| bytes == round_bytes(r, f));
    assert!(
      whole,
      "f{f} is torn after kill -9: {:?}",
      String::from_utf8_lossy(&bytes)
    );
  }
}

/// T-1.15 on a real filesystem: `kill -9` mid-landing; every file is a whole round; the resume
/// with the child's landing id sweeps the siblings and lands the round in full.
#[test]
fn t_1_15_kill_9_on_the_disk_leaves_every_file_old_or_new() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "kill");
  for f in 0..KILL_FILES {
    seed_file(&ws.path.join(format!("f{f}")), &round_bytes(0, f));
  }
  let seen = run_child_until_killed(&ws.path);
  let last = last_landing_started(&seen);
  assert!(last >= 1, "the child never started a landing: {seen}");
  assert_whole_rounds(&ws.path, last);
  // Resume with the child's last landing id: sweep, then land the round in full.
  let (mut host, target) = OsLand::open_target(&ws.path).unwrap();
  let mut store = store();
  let mut vol = overlay_over(&mut host, target.dir, &mut store);
  for f in 0..KILL_FILES {
    write_file(
      &mut vol,
      &mut host,
      &mut store,
      &format!("/f{f}"),
      &round_bytes(last, f),
    );
  }
  let mut session = Session::new();
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
  }
  .land(request(last))
  .unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  for f in 0..KILL_FILES {
    assert_eq!(
      read(&ws.path.join(format!("f{f}"))).unwrap(),
      round_bytes(last, f)
    );
  }
  assert_siblings_swept_or_kept(&ws.path, &report.degraded, last);
}

/// The resume's siblings (A-43): each one is swept, or kept beside its name and reported (`Kept`) when the
/// resume cannot verify it as the entry the crashed attempt displaced — never removed unverified — and a
/// kept one holds a whole round, never torn bytes. This resume's overlay is built from the disk after the
/// kill, so it lacks the attempt's witnesses: an exchange the kill caught before its check leaves the
/// displaced file unverifiable (CI run 36666172500 kept one). Before A-43 every sibling was a temporary and
/// was swept.
fn assert_siblings_swept_or_kept(root: &Path, degraded: &[Degradation], last: u64) {
  let kept: Vec<String> = degraded
    .iter()
    .filter_map(|cell| match cell {
      Degradation::Kept { kept, .. } => kept.rsplit('/').next().map(str::to_owned),
      _ => None,
    })
    .collect();
  for name in names_in(root)
    .into_iter()
    .filter(|n| n.starts_with(".slates-"))
  {
    assert!(
      kept.contains(&name),
      "an unreported sibling {name}; kept: {kept:?}"
    );
    let bytes = read(&root.join(&name)).unwrap();
    assert!(
      (0..=last).any(|r| (0..KILL_FILES).any(|f| bytes == round_bytes(r, f))),
      "the kept {name} is torn: {:?}",
      String::from_utf8_lossy(&bytes)
    );
    eprintln!("t_1_15: kept {name}, reported, holding a whole round");
  }
}

/// Widens a platform `st_mode` (`u16` on macOS, `u32` on Linux) to `u32` and returns the permission bits.
#[cfg(unix)]
fn landed_mode(path: &Path) -> u32 {
  fn mode_word<T: Into<u32>>(mode: T) -> u32 {
    mode.into()
  }
  mode_word(rustix::fs::stat(path).unwrap().st_mode) & 0o7777
}

#[cfg(unix)]
fn durable_256_store(files: usize, file_bytes: usize) -> Store {
  let mut arena = ChunkArena::new(file_bytes);
  arena
    .add_region(Region::map(file_bytes * files * 2, file_bytes, false).unwrap())
    .unwrap();
  Store::new(
    &StoreConfig {
      page: file_bytes,
      cache_line: 64,
      max_dirs: 1 << 14,
      max_inodes: 1 << 14,
      max_chunks: 1 << 14,
      max_dir_blocks: 1 << 14,
      dir_cutover: 4,
    },
    arena,
    0,
  )
}

#[cfg(unix)]
fn populate_256_mode_files(
  vol: &mut Volume,
  host: &mut OsLand,
  store: &mut Store,
  files: usize,
  file_bytes: usize,
) -> Vec<(String, Vec<u8>, u32)> {
  let mode_private: u32 = 0o100_600;
  let mode_shared: u32 = 0o100_644;
  let mut expected = Vec::with_capacity(files);
  for n in 0..files {
    let mut bytes = vec![u8::try_from(n % 251).unwrap(); file_bytes];
    bytes[0] = u8::try_from(n & 0xFF).unwrap();
    let mode = if n % 2 == 0 {
      mode_private
    } else {
      mode_shared
    };
    let name = format!("f{n:04}.bin");
    common::write_file_with_mode(vol, host, store, &format!("/{name}"), &bytes, mode);
    expected.push((name, bytes, mode & 0o7777));
  }
  expected
}

#[cfg(unix)]
fn assert_durable_256_outcome(report: &LandingReport, files: usize) {
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert_eq!(report.written, files, "{report:?}");
  assert_eq!(report.held, 0, "{report:?}");
  assert!(report.durability.data_synced && report.durability.dirs_synced);
  assert!(report.durability.media_requested && report.durability.media);
  assert!(report.degraded.is_empty(), "{:?}", report.degraded);
}

#[cfg(unix)]
fn assert_durable_256_batch_and_host(
  report: &LandingReport,
  host: &OsLand,
  budget: BatchBudget,
  files: usize,
) {
  let files_per_batch = budget
    .max_files
    .min(usize::try_from(budget.max_pages).unwrap_or(usize::MAX))
    .max(1);
  let expected_barriers = files.div_ceil(files_per_batch);
  assert_eq!(
    report.barriers, expected_barriers,
    "budget {budget:?}: {report:?}"
  );
  if budget.max_files >= files && budget.max_pages >= u64::try_from(files).unwrap() {
    assert_eq!(report.barriers, 1, "budget {budget:?}: {report:?}");
  }
  assert_eq!(report.scratch_allocs, 1, "{report:?}");
  assert_eq!(report.scratch_reuses, files - 1, "{report:?}");
  assert_eq!(
    host.barrier_fstats(),
    0,
    "target root st_dev already captured by walk_target; zero fstat calls in begin_barrier"
  );
  assert!(
    host.fchmod_skipped() >= files / 2,
    "expected >= {} skipped fchmod calls for 0o600 temps, got {}",
    files / 2,
    host.fchmod_skipped()
  );
}

#[cfg(unix)]
fn assert_landed_files_and_modes(out: &Path, expected: &[(String, Vec<u8>, u32)]) {
  for (name, bytes, mode) in expected {
    let path = out.join(name);
    assert_eq!(read(&path).as_ref(), Some(bytes), "{name}");
    let actual = landed_mode(&path);
    assert_eq!(actual, *mode, "{name} mode {actual:o} != {mode:o}");
  }
}

/// Real-disk durable 256 × 16 KiB landing on Unix (R3, A-130, media durability): land 256 files of 16 KiB each (half
/// `0o600` matching `TEMP_MODE`, half `0o644`) into a fresh target directory with `media_durability: true`. Expect:
/// `Done`, `durability.media && media_requested && data_synced && dirs_synced`, empty `degraded`, `held == 0`,
/// `barriers == 1` under daemon-level descriptor headroom, `scratch_allocs == 1`, `scratch_reuses == 255`, zero
/// per-file `fstat` calls in `begin_barrier` (`barrier_fstats() == 0`), redundant `fchmod` skipped for the `0o600`
/// temporaries (`fchmod_skipped() >= 128` under non-owner-masking umask), and every file on disk matching its exact
/// bytes and permission mode.
#[cfg(unix)]
#[test]
fn a_256_file_real_disk_landing_takes_one_barrier_zero_barrier_fstats_and_skips_matching_fchmod() {
  let _ = slates_machine::facts::raise_descriptor_limit();
  let files: usize = 256;
  let file_bytes: usize = 16_384;

  let ram = build_output();
  let ws = Workspace::new(&ram, "durable256");
  seed_dir(&ws.path.join("out"));
  let (mut host, target) = OsLand::open_target(&ws.path.join("out")).unwrap();
  let mut store = durable_256_store(files, file_bytes);
  let budget = batch_budget(&store);
  let mut vol = scratch(&mut store);
  let expected = populate_256_mode_files(&mut vol, &mut host, &mut store, files, file_bytes);
  let mut session = Session::new();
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
  assert_durable_256_outcome(&report, files);
  assert_durable_256_batch_and_host(&report, &host, budget, files);
  assert_landed_files_and_modes(&ws.path.join("out"), &expected);
}

/// Format: environment variable selecting the isolated child role for Unix process-global tests (umask and FD counts).
#[cfg(unix)]
const ISOLATED_CHILD_ENV: &str = "SLATES_LAND_ISOLATED_CHILD";

#[cfg(unix)]
struct FlipMaskBetweenFiles;

#[cfg(unix)]
impl Observer<OsLand> for FlipMaskBetweenFiles {
  fn before_write(&mut self, _host: &mut OsLand, entry: &LandingEntry) {
    let mask = if entry.path.as_ref() == "/b" {
      0o222
    } else {
      0o022
    };
    let _ = rustix::process::umask(rustix::fs::Mode::from_raw_mode(mask));
  }
}

#[cfg(unix)]
fn run_isolated_child(test_name: &str, dir: &Path) -> std::process::Output {
  let exe = std::env::current_exe().unwrap();
  Command::new(exe)
    .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
    .env(ISOLATED_CHILD_ENV, dir)
    .output()
    .unwrap()
}

#[cfg(unix)]
fn open_fd_count() -> usize {
  let fd_dir = if cfg!(target_os = "linux") {
    "/proc/self/fd"
  } else {
    "/dev/fd"
  };
  std::fs::read_dir(fd_dir).unwrap().count()
}

/// Child role for [`a_umask_change_between_files_in_one_directory_still_lands_exact_modes`].
#[cfg(unix)]
#[test]
fn umask_change_child_role() {
  let Ok(dir) = std::env::var(ISOLATED_CHILD_ENV) else {
    return;
  };
  let out = PathBuf::from(dir);
  let (mut host, target) = OsLand::open_target(&out).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  for name in ["/a", "/b"] {
    common::write_file_with_mode(&mut vol, &mut host, &mut store, name, b"private", 0o100_600);
  }
  let report = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut Session::sliced(),
  }
  .land_with(request(1), &mut FlipMaskBetweenFiles)
  .unwrap();
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert_eq!(report.written, 2, "{report:?}");
  assert_eq!(landed_mode(&out.join("a")), 0o600, "first file mode");
  assert_eq!(landed_mode(&out.join("b")), 0o600, "second file mode");
}

/// §4.15 step 6, A-950 (per-temporary mode verification): a process `umask` change between two `0o600` files in the
/// same directory must never leave the second file read-only (`0o400`) from a stale directory-level mode cache.
#[cfg(unix)]
#[test]
fn a_umask_change_between_files_in_one_directory_still_lands_exact_modes() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "umask-flip");
  let out = ws.path.join("out");
  seed_dir(&out);
  let output = run_isolated_child("umask_change_child_role", &out);
  assert!(
    output.status.success(),
    "umask_change_child_role failed:\nstdout:\n{}\nstderr:\n{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert_eq!(landed_mode(&out.join("a")), 0o600, "first file mode");
  assert_eq!(landed_mode(&out.join("b")), 0o600, "second file mode");
}

/// The seam's handle contract across a barrier (`LandFs`, A-950): a temporary's handle stays valid while the barrier
/// that took its descriptor runs and after it ends, so it is written, written out and synced by a second barrier, then
/// placed with every byte.
#[cfg(unix)]
#[test]
fn a_handle_stays_valid_across_its_barrier_and_a_second_one() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "handle-lifetime");
  let out = ws.path.join("out");
  seed_dir(&out);
  let (mut host, target) = OsLand::open_target(&out).unwrap();
  let file = host.create_temp(target.dir, "first").unwrap();
  host.write_at(file, 0, b"one").unwrap();
  host.write_out(file).unwrap();
  let running = host.begin_barrier(&[file]).unwrap();
  host.write_at(file, 3, b"two").unwrap();
  let ran = running.run();
  host.end_barrier(&[file], ran).unwrap();
  host.write_at(file, 6, b"!").unwrap();
  host.write_out(file).unwrap();
  let second = host.begin_barrier(&[file]).unwrap().run();
  host.end_barrier(&[file], second).unwrap();
  host.place(file, target.dir, "landed").unwrap();
  host.close_file(file);
  assert_eq!(read(&out.join("landed")).unwrap(), b"onetwo!");
}

/// §4.15 step 8, A-501, A-950: a base directory's mode set to one its owner may not open (`0111`, `0000`) lands `Done`
/// and media-durable, as `0700` does: the landing learns the directory's device through its parent, never by opening
/// the directory after its mode is set.
#[cfg(unix)]
#[test]
fn a_directory_mode_its_owner_cannot_open_lands_media_durable() {
  let ram = build_output();
  for bits in [0o700, 0o111, 0o000] {
    let ws = Workspace::new(&ram, &format!("directory-mode-{bits:o}"));
    let out = ws.path.join("out");
    let folder = out.join("folder");
    seed_dir(&folder);
    let (mut host, target) = OsLand::open_target(&out).unwrap();
    let mut store = store();
    let mut vol = Volume::create_overlay(
      &mut store,
      config(),
      BaseConfig {
        root: target.dir,
        facts: host.facts(target.dir).unwrap(),
        large_class_bytes: LARGE,
      },
    )
    .unwrap();
    {
      let mut view = vol.with_host(&mut host);
      let inode = view.resolve(&mut store, "/folder").unwrap().inode;
      view.chmod(&mut store, inode, 0o040_000 | bits).unwrap();
    }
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
    let landed = landed_mode(&folder);
    // The workspace's removal walks the directory, so it is given its owner's access back first.
    rustix::fs::chmod(&folder, rustix::fs::Mode::RWXU).unwrap();
    assert_eq!(landed, bits, "{report:?}");
    assert_eq!(report.state, LandingState::Done, "{bits:o}: {report:?}");
    assert!(report.durability.media, "{bits:o}: {report:?}");
    assert_eq!(
      (report.held, report.written),
      (0, 1),
      "{bits:o}: {report:?}"
    );
  }
}

#[cfg(unix)]
fn begin_n_file_run(
  out: &Path,
  files: usize,
) -> (
  Store,
  Volume,
  Session,
  slates_land::engine::LandingRun<'static, OsLand>,
) {
  let (mut host, target) = OsLand::open_target(out).unwrap();
  let mut store = store();
  let mut vol = scratch(&mut store);
  for n in 0..files {
    write_file(&mut vol, &mut host, &mut store, &format!("/f-{n:04}"), b"x");
  }
  let mut session = Session::sliced();
  let mut req = request(1);
  let presented = Setup {
    host: &mut host,
    target: &target,
    vol: &mut vol,
    store: &mut store,
    session: &mut session,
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
  let lease = session
    .leases
    .take(
      &target_lease_key(&mut host, &target),
      LEASE_HOLDER,
      req.now_ns,
      TERM_NS,
    )
    .unwrap();
  let run = begin_landing(
    HostSlot::Owned(host),
    &target,
    &mut vol,
    &mut store,
    &mut session.grants,
    Some(&lease),
    &mut session.audit,
    &req,
  )
  .unwrap_or_else(|_| panic!("begin_landing"));
  (store, vol, session, run)
}

#[cfg(unix)]
fn measure_barrier_handoff_jump(out: &Path, files: usize) -> isize {
  let (mut store, mut vol, mut session, mut run) = begin_n_file_run(out, files);
  let mut max_jump = 0isize;
  let report = loop {
    let before = open_fd_count();
    let ended = run.step(&mut vol, &mut store, &mut session.audit, &mut Unobserved, 0);
    // The server takes a closed batch's barrier in the same shard turn as the step (`step_granted`), so the handoff's
    // turn is the step and the take together.
    if let Some(barrier) = run.take_barrier() {
      let after = open_fd_count();
      let jump = isize::try_from(after).unwrap() - isize::try_from(before).unwrap();
      max_jump = max_jump.max(jump);
      run.barrier_ran(barrier.run());
    }
    if let Some(ended) = ended {
      break ended.unwrap();
    }
    if run.ready_to_finish() {
      break run
        .finish(&mut vol, &mut store, &mut session.audit, &mut Unobserved)
        .unwrap();
    }
  };
  assert_eq!(report.state, LandingState::Done, "{report:?}");
  assert_eq!(report.written, files, "{report:?}");
  max_jump
}

/// Abandons `run` one unit a call (`abandon_step(0)`), as the server does a slice at a time: the most descriptors any
/// one call closed, and how many all of them closed together.
#[cfg(unix)]
fn abandon_per_call(run: &mut slates_land::engine::LandingRun<'static, OsLand>) -> (usize, usize) {
  let start = open_fd_count();
  let (mut most, mut previous) = (0, start);
  while !run.abandon_step(0) {
    let now = open_fd_count();
    most = most.max(previous.saturating_sub(now));
    previous = now;
  }
  let now = open_fd_count();
  most = most.max(previous.saturating_sub(now));
  assert!(run.ended(), "run must be ended after abandon");
  (most, start.saturating_sub(now))
}

/// Steps a landing of `files` files until its batch's barrier is pending, then abandons it a unit a call: (most
/// closed in one call, closed in all, files in the first batch under the live descriptor limit).
#[cfg(unix)]
fn measure_pending_abandon_closed(out: &Path, files: usize) -> (usize, usize, usize) {
  let (mut store, mut vol, mut session, mut run) = begin_n_file_run(out, files);
  let batch_files = batch_budget(&store).max_files.min(files);
  while !run.awaiting_barrier() {
    let ended = run.step(&mut vol, &mut store, &mut session.audit, &mut Unobserved, 0);
    assert!(ended.is_none(), "unexpected early end: {ended:?}");
    assert!(!run.ready_to_finish(), "finished without a barrier");
  }
  let (most, all) = abandon_per_call(&mut run);
  (most, all, batch_files)
}

/// Steps a landing of `files` files until its barrier ran, then abandons it a unit a call: the most closed in one call.
#[cfg(unix)]
fn measure_post_barrier_abandon_closed(out: &Path, files: usize) -> usize {
  let (mut store, mut vol, mut session, mut run) = begin_n_file_run(out, files);
  loop {
    let ended = run.step(&mut vol, &mut store, &mut session.audit, &mut Unobserved, 0);
    assert!(ended.is_none(), "unexpected early end: {ended:?}");
    if let Some(barrier) = run.take_barrier() {
      run.barrier_ran(barrier.run());
      return abandon_per_call(&mut run).0;
    }
    assert!(!run.ready_to_finish(), "finished without a barrier");
  }
}

/// Lends a landing's host away mid-staging (`OsLand::lend`, as the server lends an overlay's base host between slices)
/// and abandons: nothing is closed and the run is not ended while the host is away; given back, the run releases its
/// staged files a unit a call. Sizes the mid-staging target to the live `batch_budget` so the test also passes under
/// default `RLIMIT_NOFILE = 256` without assuming `raise_descriptor_limit` raised above 256.
#[cfg(unix)]
fn measure_lent_abandon_closed(out: &Path, files: usize) -> (usize, usize, usize) {
  let (mut store, mut vol, mut session, mut run) = begin_n_file_run(out, files);
  let batch_files = batch_budget(&store).max_files.min(files);
  let target_files = (batch_files / 2).max(1);
  let start = open_fd_count();
  while open_fd_count() < start + target_files * 2 && !run.awaiting_barrier() {
    let ended = run.step(&mut vol, &mut store, &mut session.audit, &mut Unobserved, 0);
    assert!(ended.is_none(), "{ended:?}");
  }
  let staged_fds = open_fd_count().saturating_sub(start);
  assert!(
    staged_fds >= target_files * 2,
    "expected >= {} staged FDs before lending host, got {staged_fds}",
    target_files * 2
  );
  let (base, away) = run.take_host().unwrap().lend();
  let before = open_fd_count();
  assert!(
    !run.abandon_step(0),
    "a run whose host is away cannot have released its handles"
  );
  assert_eq!(
    open_fd_count(),
    before,
    "nothing closes while the host is away"
  );
  run.put_host(OsLand::resume(base, away));
  let (most, all) = abandon_per_call(&mut run);
  (most, all, staged_fds)
}

/// Child role for [`barrier_handoff_and_post_barrier_abandon_bound_descriptor_churn_per_step`].
#[cfg(unix)]
#[test]
fn barrier_handoff_and_abandon_child_role() {
  let Ok(dir) = std::env::var(ISOLATED_CHILD_ENV) else {
    return;
  };
  let _ = slates_machine::facts::raise_descriptor_limit();
  let root = PathBuf::from(dir);
  let files: usize = 64;
  seed_dir(&root.join("handoff"));
  let max_jump = measure_barrier_handoff_jump(&root.join("handoff"), files);
  assert!(
    max_jump <= 1,
    "barrier handoff opened {max_jump} descriptors in one step (expected <= 1)"
  );
  seed_dir(&root.join("cancel"));
  let closed = measure_post_barrier_abandon_closed(&root.join("cancel"), files);
  assert!(
    closed <= 1,
    "post-barrier abandon closed {closed} descriptors in one call (expected <= 1)"
  );
  seed_dir(&root.join("pending"));
  let (most, all, batch_files) = measure_pending_abandon_closed(&root.join("pending"), files);
  assert!(
    most <= 1,
    "pending-barrier abandon closed {most} descriptors in one call (expected <= 1)"
  );
  assert!(
    all >= batch_files * 2,
    "all staged descriptors were released: {all} of {}",
    batch_files * 2
  );
  seed_dir(&root.join("lent"));
  let (most, all, staged_fds) = measure_lent_abandon_closed(&root.join("lent"), files);
  assert!(
    most <= 1,
    "lent-host abandon closed {most} descriptors in one call (expected <= 1)"
  );
  assert!(
    all >= staged_fds,
    "the staged files' descriptors were released: {all} of {staged_fds}"
  );
}

/// §4.15 step 7–8, A-950 (bounded descriptor churn per shard turn): preparing a multi-file batch's barrier must not
/// open an entire batch of duplicate descriptors in one shard turn, and abandoning after the barrier ran must not
/// close an entire batch of descriptors in one shard call.
#[cfg(unix)]
#[test]
fn barrier_handoff_and_post_barrier_abandon_bound_descriptor_churn_per_step() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "handoff-cancel");
  let output = run_isolated_child("barrier_handoff_and_abandon_child_role", &ws.path);
  assert!(
    output.status.success(),
    "barrier_handoff_and_abandon_child_role failed:\nstdout:\n{}\nstderr:\n{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert_eq!(std::fs::read(ws.path.join("handoff/f-0063")).unwrap(), b"x");
}

/// §4.15 step 8, A-501, A-950 (nested `ChmodDir` when parent loses search `+x`):
/// Do: land `ChmodDir` setting `/parent` to `000`/`400`/`600` (each removing `+x`) and `/parent/child` to `700`
/// with `media_durability: true`.
/// Expect: `Done`, `durability.media == true`, `held == 0`, `written == 2`, empty `degraded`, and exact on-disk modes
/// without aborting `MediaUnsynced(EACCES)` during `Phase::Sync`.
#[cfg(unix)]
#[test]
fn nested_directory_modes_with_unsearchable_parent_land_media_durable() {
  let ram = build_output();
  for parent_mode in [0o000, 0o400, 0o600] {
    let ws = Workspace::new(&ram, &format!("nested-chmod-{parent_mode:o}"));
    let out = ws.path.join("out");
    let parent = out.join("parent");
    let child = parent.join("child");
    seed_dir(&child);
    let (mut host, target) = OsLand::open_target(&out).unwrap();
    let mut store = store();
    let mut vol = overlay_over(&mut host, target.dir, &mut store);
    {
      let mut view = vol.with_host(&mut host);
      let p_ino = view.resolve(&mut store, "/parent").unwrap().inode;
      let c_ino = view.resolve(&mut store, "/parent/child").unwrap().inode;
      view.chmod(&mut store, c_ino, 0o040_700).unwrap();
      view
        .chmod(&mut store, p_ino, 0o040_000 | parent_mode)
        .unwrap();
    }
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
    let actual_parent = landed_mode(&parent);
    rustix::fs::chmod(&parent, rustix::fs::Mode::RWXU).unwrap();
    let actual_child = landed_mode(&child);
    rustix::fs::chmod(&child, rustix::fs::Mode::RWXU).unwrap();
    assert_eq!((actual_parent, actual_child), (parent_mode, 0o700));
    assert_eq!(
      report.state,
      LandingState::Done,
      "{parent_mode:o}: {report:?}"
    );
    assert!(
      report.durability.media && report.degraded.is_empty(),
      "{parent_mode:o}: {report:?}"
    );
    assert_eq!(
      (report.held, report.written),
      (0, 2),
      "{parent_mode:o}: {report:?}"
    );
  }
}

#[cfg(unix)]
fn assert_meta_second_barrier_and_zero_fstats(out: &Path) {
  seed_file(&out.join("f"), b"hello");
  seed_dir(&out.join("d"));
  let (mut host, target) = OsLand::open_target(out).unwrap();
  for handle in [
    host.open_to_chmod(target.dir, "f").unwrap(),
    host.open_dir_to_chmod(target.dir, "d").unwrap(),
  ] {
    let b1 = host.begin_barrier(&[handle]).unwrap();
    host.end_barrier(&[handle], b1.run()).unwrap();
    let b2 = host.begin_barrier(&[handle]).unwrap();
    host.end_barrier(&[handle], b2.run()).unwrap();
    host.close_file(handle);
  }
  assert_eq!(
    host.barrier_fstats(),
    0,
    "MetaHandle device id captured at open time: zero fstats in begin_barrier"
  );
}

#[cfg(unix)]
fn assert_restricted_mode_handles_survive_barrier(out: &Path) {
  let (mut host, target) = OsLand::open_target(out).unwrap();
  for (name, mode) in [("ro444", 0o444u32), ("ro000", 0o000u32)] {
    let f = host.create_temp(target.dir, name).unwrap();
    host.write_at(f, 0, b"payload").unwrap();
    host.set_mode(f, mode).unwrap();
    host.write_out(f).unwrap();
    let b1 = host.begin_barrier(&[f]).unwrap();
    host.end_barrier(&[f], b1.run()).unwrap();
    host.set_mtime(f, 1_700_000_000_000_000_000).unwrap();
    host.set_mode(f, 0o600).unwrap();
    let b2 = host.begin_barrier(&[f]).unwrap();
    host.end_barrier(&[f], b2.run()).unwrap();
    host.close_file(f);
  }
  seed_dir(&out.join("md"));
  let md = host.open_dir_to_chmod(target.dir, "md").unwrap();
  host.set_mode(md, 0o111).unwrap();
  let b1 = host.begin_barrier(&[md]).unwrap();
  host.end_barrier(&[md], b1.run()).unwrap();
  host.set_mode(md, 0o700).unwrap();
  host.close_file(md);

  seed_file(&out.join("mf"), b"hi");
  let mf = host.open_to_chmod(target.dir, "mf").unwrap();
  host.set_mode(mf, 0o000).unwrap();
  let b2 = host.begin_barrier(&[mf]).unwrap();
  host.end_barrier(&[mf], b2.run()).unwrap();
  host.set_mode(mf, 0o644).unwrap();
  host.close_file(mf);
}

#[cfg(unix)]
fn assert_meta_rename_and_temp_name_reuse(out: &Path) {
  let (mut host, target) = OsLand::open_target(out).unwrap();
  seed_file(&out.join("a"), b"hello");
  let m = host.open_to_chmod(target.dir, "a").unwrap();
  let b = host.begin_barrier(&[m]).unwrap();
  host.end_barrier(&[m], b.run()).unwrap();
  host
    .rename_noreplace(target.dir, "a", target.dir, "b")
    .unwrap();
  seed_file(&out.join("b"), b"hello world!");
  assert_eq!(host.fstat(m).unwrap().size, 12);
  host.set_mode(m, 0o600).unwrap();
  host.close_file(m);

  let f1 = host.create_temp(target.dir, "t").unwrap();
  let _ = host.unlink(target.dir, "t");
  let f2 = host.create_temp(target.dir, "t").unwrap();
  host.write_at(f2, 0, b"hi").unwrap();
  host.write_out(f2).unwrap();
  host.close_file(f1);
  let b2 = host.begin_barrier(&[f2]).unwrap();
  host.end_barrier(&[f2], b2.run()).unwrap();
  host.place(f2, target.dir, "final").unwrap();
  host.write_at(f2, 2, b"!").unwrap();
  assert_eq!(host.fstat(f2).unwrap().size, 3);
  host.close_file(f2);
  assert_eq!(read(&out.join("final")).unwrap(), b"hi!");
}

#[cfg(unix)]
fn create_fifo(path: &Path) {
  let status = Command::new("mkfifo")
    .args(["-m", "600"])
    .arg(path)
    .status()
    .unwrap();
  assert!(status.success(), "mkfifo failed for {path:?}: {status}");
}

#[cfg(unix)]
fn assert_fifo_substitution_never_blocks_or_touches_outsider(out: &Path) {
  let (mut host, target) = OsLand::open_target(out).unwrap();
  let f = host.create_temp(target.dir, "tfifo").unwrap();
  host.write_at(f, 0, b"hi").unwrap();
  host.write_out(f).unwrap();
  let b = host.begin_barrier(&[f]).unwrap();
  host.end_barrier(&[f], b.run()).unwrap();
  let _ = rustix::fs::unlink(out.join("tfifo"));
  create_fifo(&out.join("tfifo"));
  let (tx, rx) = std::sync::mpsc::channel();
  let handle_dir = target.dir;
  let out_owned = out.to_path_buf();
  let worker = std::thread::spawn(move || {
    let wr = host.write_at(f, 2, b"!");
    host.close_file(f);
    seed_file(&out_owned.join("mfifo"), b"hi");
    let m = host.open_to_chmod(handle_dir, "mfifo").unwrap();
    let bm = host.begin_barrier(&[m]).unwrap();
    host.end_barrier(&[m], bm.run()).unwrap();
    rustix::fs::unlink(out_owned.join("mfifo")).unwrap();
    create_fifo(&out_owned.join("mfifo"));
    let ch = host.set_mode(m, 0o600);
    host.close_file(m);
    let _ = tx.send((wr, ch));
  });
  let (wr, ch) = rx
    .recv_timeout(Duration::from_secs(2))
    .expect("post-barrier handle verbs must never block on an outsider FIFO");
  worker.join().unwrap();
  assert!(wr.is_ok() && ch.is_ok(), "wr={wr:?} ch={ch:?}");

  // Outsider replaces a temp's path with a different file: post-barrier set_mode/set_mtime act only
  // on the handle's original open inode and never alter the outsider's file.
  let (mut host, target) = OsLand::open_target(out).unwrap();
  let f = host.create_temp(target.dir, "replaced").unwrap();
  host.set_mode(f, 0o600).unwrap();
  host.write_out(f).unwrap();
  let b = host.begin_barrier(&[f]).unwrap();
  host.end_barrier(&[f], b.run()).unwrap();
  let _ = rustix::fs::unlink(out.join("replaced"));
  seed_file(&out.join("replaced"), b"outsider");
  rustix::fs::chmod(out.join("replaced"), rustix::fs::Mode::from_raw_mode(0o644)).unwrap();
  host.set_mode(f, 0o600).unwrap();
  host.set_mode(f, 0o640).unwrap();
  host.set_mtime(f, 1_700_000_000_000_000_000).unwrap();
  host.close_file(f);
  assert_eq!(landed_mode(&out.join("replaced")), 0o644);
  assert_eq!(read(&out.join("replaced")).unwrap(), b"outsider");
}

/// §4.15 step 8, A-950 (live open-descriptor handle contract across barriers):
/// Do: exercise `MetaHandle` 2nd barrier (with zero barrier `fstat`s), restricted-mode (`0444`/`0000`/`0111`)
/// post-barrier `set_mtime`/`set_mode`/2nd-barrier, `MetaHandle` across `rename_noreplace`, temp name reuse,
/// outsider FIFO substitution (non-blocking), and outsider file replacement (original inode isolated from outsider).
/// Expect: every verb acts directly on the handle's live open descriptor without touching the filesystem by name.
#[cfg(unix)]
#[test]
fn metadata_and_restricted_handles_survive_barriers_renames_and_fifo_substitution() {
  let ram = build_output();
  let ws = Workspace::new(&ram, "live-handles");
  for sub in ["meta2", "ro", "rename", "fifo"] {
    seed_dir(&ws.path.join(sub));
  }
  assert_meta_second_barrier_and_zero_fstats(&ws.path.join("meta2"));
  assert_restricted_mode_handles_survive_barrier(&ws.path.join("ro"));
  assert_meta_rename_and_temp_name_reuse(&ws.path.join("rename"));
  assert_fifo_substitution_never_blocks_or_touches_outsider(&ws.path.join("fifo"));
}
