//! The write seam over the operating system (§4.15 step 6, "Exchange fallback"; D-26): the
//! only code in the workspace that creates, writes, links, exchanges, renames or removes a host
//! path. It runs inside a granted landing only; the engine calls nothing here before the grant
//! and the lease.
//!
//! Shape: every verb is relative to a descriptor the base host holds (`OsHost`, which resolves
//! the one root path with `O_NOFOLLOW` and hands out handles); no verb takes a path string.
//! A batch's barrier is a job over its own descriptors of the batch's files, run on a thread of the landing's and never
//! on the shard that owns it (A-132): it waits on the device and on every other writer of the filesystem. Every staged
//! temporary pre-duplicates its barrier descriptor during `write_out` and every metadata target pre-duplicates its
//! barrier descriptor at open time (capturing its `st_dev` once on macOS), one entry per staging unit, so `begin_barrier`
//! transfers those duplicates into `OsBarrier` with zero `dup` syscalls and zero per-file `fstat` syscalls at handoff
//! while every handle keeps its own live descriptor across barriers, renames, restricted modes, and outsider edits
//! (A-950). Incremental abandonment (`LandFs::close_file_step`, `Away::release_one`) drops the barrier duplicate on one
//! unit and closes the handle's own descriptor on the next, bounding teardown to at most one FD close per unit on both
//! macOS and Linux.
//! Linux: `O_TMPFILE` temporaries linked by `linkat` through `/proc/self/fd`, each file's writeback
//! started as it is written out (`sync_file_range`) and a batch's barrier as its files' `fdatasync`s
//! on ⌈√n⌉ streams (A-130: journal group commit merges those in flight into few commits and flushes),
//! `renameat2(RENAME_EXCHANGE)`, `fsync` on directories. macOS: hidden-name
//! temporaries (`O_CREAT|O_EXCL`), a batch's barrier as each file's `fsync` and then one `fcntl(F_BARRIERFSYNC)` per
//! device, `renameatx_np(RENAME_SWAP)`, `fcntl(F_FULLFSYNC)` on the target as the
//! media barrier (default on for daemon landings, A-950). Other unixes: a batch's barrier as each file's `fdatasync`. Linux's one
//! call that covers a batch, `syncfs`, flushes every other writer's
//! dirty data too: beside one busy writer a barrier took up to 3.7 s and a 16-file batch cost 4.0–7.8 ms
//! a file against `fdatasync`'s 0.65–0.79 ms (2026-10-10, `BENCHMARKS.md`), so it is not used. Both:
//! `fchmod` (on files and on each made directory, so the umask never edits a recorded mode),
//! `futimens`, `unlinkat`, `mkdirat`, `symlinkat`, `renameat`. The four `unsafe`
//! sites are the libc calls rustix does not wrap (macOS `F_BARRIERFSYNC`, `F_FULLFSYNC`,
//! `renameatx_np`; Linux `sync_file_range`), each on a descriptor this host owns.
//!
//! Containment (§4.15 step 4, §4.13): [`OsLand::open_target`] opens the target path one
//! component at a time with `O_DIRECTORY|O_NOFOLLOW`; an unfollowed symlink is classified
//! as `EscapesTarget` even when the OS reports `ENOTDIR`. `..` is refused; the target must be owned by the effective
//! user (`TargetNotOwned`). `TargetIsVolume` waits on the mount table of Phase 3 (GAPS §8c).

use std::collections::BTreeMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path};

use rustix::fs::{AtFlags, Mode, OFlags};
use slates_base::OsHost;
use slates_vfs::host::{
  Barrier, BaseEntry, Hint, HostDir, HostError, HostFacts, HostFile, HostFs, LandCapabilities,
  LandFs, OsCode, WatchState,
};
use slates_vfs::inode::Fingerprint;

use crate::engine::{LandingTarget, barrier_streams};

/// Lossless signed key for a Unix `st_dev` (`i32` on macOS, `u64` on Linux): preserves negative `dev_t` values
/// distinctly without collapsing them to zero.
type DeviceKey = i128;

/// Format: high-bit tag separating `OsLand`-owned temporary and metadata handles from `OsHost` base-file handles.
const LAND_HANDLE_BIT: u64 = 1 << 63;

/// Format: the mode a temporary is created with before `set_mode` applies the overlay's: owner
/// read and write only, so a half-written file is never readable by others.
const TEMP_MODE: u32 = 0o600;
/// Format: nanoseconds per second, for `futimens` and stat fingerprints.
const NS_PER_S: i64 = 1_000_000_000;
/// Format: the permission and setuid/setgid/sticky bits of a POSIX mode; the type bits above
/// them never reach `fchmod` or `mkdirat`.
const PERMISSION_MASK: u32 = 0o7777;

/// A mode's permission bits in the platform's `mode_t` width (16 bits on macOS).
fn mode_bits(mode: u32) -> Mode {
  Mode::from_bits_truncate(rustix::fs::RawMode::try_from(mode & PERMISSION_MASK).unwrap_or(0))
}

/// Why a target path was refused before the lease (§4.15 step 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetRefusal {
  /// The path is not absolute.
  NotAbsolute,
  /// A component is a symlink or `..`: the path would escape the directory the human named.
  EscapesTarget,
  /// The target is owned by another user.
  TargetNotOwned,
  /// A component lies on a mount this daemon serves (§4.6: no daemon thread opens a path on a volume the daemon
  /// serves; A-227): refused before it was entered, so the landing wrote nothing and waits on nothing of its own.
  OwnMount,
  /// The host refused.
  Unavailable(HostError),
}

/// A temporary's bookkeeping: where it was created, under which name (if any), its live descriptor, the pre-duplicated
/// descriptor prepared in `write_out` for its batch's barrier, and the permission bits verified on THIS individual
/// temporary.
#[derive(Debug)]
struct Temp {
  dir: HostDir,
  created_as: Option<Box<str>>,
  /// Live descriptor kept open for the handle's entire lifetime (matching `SimHost`), so post-barrier verbs and
  /// repeated barriers operate on the open inode without ever touching the filesystem by name.
  fd: OwnedFd,
  /// Pre-duplicated descriptor prepared one file per staging unit during `write_out` so `begin_barrier` moves it into
  /// `OsBarrier` with zero `dup` syscalls at handoff on both macOS and Linux (A-950).
  barrier_fd: Option<OwnedFd>,
  known_mode: Option<u32>,
}

/// A metadata target opened by `open_to_chmod` or `open_dir_to_chmod`: keeps its live descriptor across barriers and
/// pre-duplicates `barrier_fd` at open time (capturing `dev` once on macOS) so `begin_barrier` adds zero descriptors
/// and makes zero `fstat` syscalls at handoff (A-950).
#[derive(Debug)]
struct MetaHandle {
  fd: OwnedFd,
  barrier_fd: Option<OwnedFd>,
  #[cfg(target_os = "macos")]
  dev: DeviceKey,
}

/// The operating-system writer.
pub struct OsLand {
  host: OsHost,
  temps: BTreeMap<u64, Temp>,
  metas: BTreeMap<u64, MetaHandle>,
  next_land_handle: u64,
  /// Per-directory cached `st_dev` (seeded from `walk_target_with_dev` for the target root, evicted on `close_dir`) so
  /// macOS `begin_barrier` deduplicates devices once per parent directory instead of calling `fstat` on every file.
  #[cfg(target_os = "macos")]
  dir_devices: BTreeMap<u64, DeviceKey>,
  /// Non-vacuity counter: `fchmod` calls skipped because this temporary's verified mode already matched.
  fchmod_skipped: usize,
  /// Non-vacuity counter: `fstat` syscalls made in `begin_barrier` to discover device identity.
  barrier_fstats: usize,
}

/// A writer's own state while it has lent its host away ([`OsLand::lend`]).
#[derive(Debug)]
pub struct Away {
  temps: BTreeMap<u64, Temp>,
  metas: BTreeMap<u64, MetaHandle>,
  next_land_handle: u64,
  #[cfg(target_os = "macos")]
  dir_devices: BTreeMap<u64, DeviceKey>,
  fchmod_skipped: usize,
  barrier_fstats: usize,
}

impl Away {
  /// Closes one descriptor of the writer's own state, for a run ending while its host is gone for good (A-950): a
  /// staged temporary's or metadata target's barrier duplicate first, then its own live descriptor — strictly one FD a
  /// call on both macOS and Linux, so a shard never closes a whole batch in one turn. Whether one was closed; `false`
  /// once none remains.
  pub fn release_one(&mut self) -> bool {
    if let Some(mut first) = self.temps.first_entry() {
      if first.get_mut().barrier_fd.take().is_some() {
        return true;
      }
      first.remove();
      return true;
    }
    if let Some(mut first) = self.metas.first_entry() {
      if first.get_mut().barrier_fd.take().is_some() {
        return true;
      }
      first.remove();
      return true;
    }
    false
  }
}

impl std::fmt::Debug for OsLand {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("OsLand")
      .field("host", &self.host)
      .field("temps", &self.temps.len())
      .finish()
  }
}

/// The seam's refusal for an errno (A-539): the typed refusals, then the kinds the landing tells apart, each named by
/// this platform's own numbers (`EEXIST`; `ENOSPC` and `EDQUOT`, 122 on Linux and 69 on macOS; `EOPNOTSUPP` and
/// `ENOTSUP`, one number on Linux and two on macOS), so the engine compares no number; anything else as the errno it is.
fn refusal(e: rustix::io::Errno) -> HostError {
  use rustix::io::Errno;
  let code = OsCode::Errno(e.raw_os_error());
  if e == Errno::NOENT {
    HostError::NotFound
  } else if e == Errno::NOTDIR {
    HostError::NotDirectory
  } else if e == Errno::LOOP || e == Errno::ISDIR {
    HostError::NotFile
  } else if e == Errno::EXIST {
    HostError::Exists(code)
  } else if e == Errno::NOSPC || e == Errno::DQUOT {
    HostError::NoSpace(code)
  } else if e == Errno::OPNOTSUPP || e == Errno::NOTSUP {
    HostError::Unsupported(code)
  } else {
    HostError::Unavailable(code)
  }
}

/// An exchange's refusal (A-539): a filesystem without one answers Linux's `renameat2(RENAME_EXCHANGE)` `EINVAL` and
/// macOS's `renameatx_np(RENAME_SWAP)` `ENOTSUP`, the verb it lacks; anything else as [`refusal`] reads it.
fn exchange_refusal(e: rustix::io::Errno) -> HostError {
  if e == rustix::io::Errno::INVAL {
    HostError::Unsupported(OsCode::Errno(e.raw_os_error()))
  } else {
    refusal(e)
  }
}

/// An errno the writer names itself, as the seam's refusal of anything it could not serve.
fn unavailable(e: rustix::io::Errno) -> HostError {
  HostError::Unavailable(OsCode::Errno(e.raw_os_error()))
}

/// The directory flags every containment step uses.
fn dir_flags() -> OFlags {
  OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Linux may report ENOTDIR for O_DIRECTORY|O_NOFOLLOW on a symlink. Inspect only the
/// refused component, without following it; every successful open still uses NOFOLLOW.
fn target_component_refusal(
  dir: BorrowedFd<'_>,
  name: &str,
  error: rustix::io::Errno,
) -> TargetRefusal {
  if error == rustix::io::Errno::LOOP {
    return TargetRefusal::EscapesTarget;
  }
  if error == rustix::io::Errno::NOTDIR {
    let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
      Ok(stat) => stat,
      Err(error) => return TargetRefusal::Unavailable(refusal(error)),
    };
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::Symlink {
      return TargetRefusal::EscapesTarget;
    }
  }
  TargetRefusal::Unavailable(refusal(error))
}

/// Refuses a target component on one of this daemon's own mounts before the walk enters it (A-227): on Linux the
/// component is opened `O_PATH` and its mount compared; on macOS the kernel's path of `dir` with the component is
/// compared with the kernel's mount point of each mount this daemon serves (`slates_base::own_mounts`).
fn check_crossing(dir: BorrowedFd<'_>, name: &str) -> Result<(), TargetRefusal> {
  slates_base::own_mounts::check_child(dir, std::ffi::OsStr::new(name)).map_err(|error| match error
  {
    HostError::OwnMount(_) => TargetRefusal::OwnMount,
    other => TargetRefusal::Unavailable(other),
  })
}

/// Walks an absolute target path from `/` one component at a time (no `..`, no symlink: containment), checks
/// the target is owned by this process's user, and returns its descriptor and the key it lands under.
pub(crate) fn walk_target(path: &Path) -> Result<(OwnedFd, String), TargetRefusal> {
  walk_target_with_dev(path).map(|(fd, key, _)| (fd, key))
}

/// [`walk_target`], also returning the target directory's `st_dev` already read by its ownership `fstat`.
fn walk_target_with_dev(path: &Path) -> Result<(OwnedFd, String, DeviceKey), TargetRefusal> {
  let mut components = path.components();
  if components.next() != Some(Component::RootDir) {
    return Err(TargetRefusal::NotAbsolute);
  }
  let mut current = rustix::fs::open("/", dir_flags(), Mode::empty())
    .map_err(|e| TargetRefusal::Unavailable(refusal(e)))?;
  let mut key = String::new();
  for component in components {
    let name = match component {
      Component::Normal(n) => n.to_str().ok_or(TargetRefusal::EscapesTarget)?,
      Component::CurDir => continue,
      _ => return Err(TargetRefusal::EscapesTarget),
    };
    check_crossing(current.as_fd(), name)?;
    let next = rustix::fs::openat(&current, name, dir_flags(), Mode::empty())
      .map_err(|error| target_component_refusal(current.as_fd(), name, error))?;
    key.push('/');
    key.push_str(name);
    current = next;
  }
  let st = rustix::fs::fstat(&current).map_err(|e| TargetRefusal::Unavailable(refusal(e)))?;
  if st.st_uid != rustix::process::geteuid().as_raw() {
    return Err(TargetRefusal::TargetNotOwned);
  }
  Ok((current, key, i128::from(st.st_dev)))
}

impl OsLand {
  /// Opens an absolute target path with containment and the ownership check, and returns the
  /// writer with the target. Ancestor descriptors used to resolve it are closed on the way.
  pub fn open_target(path: &Path) -> Result<(Self, LandingTarget), TargetRefusal> {
    let (current, key, dev) = walk_target_with_dev(path)?;
    let (host, _) = OsHost::open_root(Path::new("/")).map_err(TargetRefusal::Unavailable)?;
    Self::adopt_target(host, current, key, dev).map_err(|handed| handed.1)
  }

  /// [`OsLand::open_target`] inside an existing host — the base host an overlay volume's slot holds — so the
  /// target and every handle the volume's base names live in one host (a handle is an index into its own
  /// host's table; another host's same number names another directory). A refusal hands the host back (boxed, with the
  /// refusal), so the volume keeps it.
  pub fn open_target_in(
    host: OsHost,
    path: &Path,
  ) -> Result<(Self, LandingTarget), Box<(OsHost, TargetRefusal)>> {
    match walk_target_with_dev(path) {
      Ok((current, key, dev)) => Self::adopt_target(host, current, key, dev),
      Err(refusal) => Err(Box::new((host, refusal))),
    }
  }

  /// The writer over `host`, with the walked target `current` adopted into it under `key`.
  fn adopt_target(
    mut host: OsHost,
    current: OwnedFd,
    key: String,
    root_dev: DeviceKey,
  ) -> Result<(Self, LandingTarget), Box<(OsHost, TargetRefusal)>> {
    let dir = match host.adopt_dir(current) {
      Ok(dir) => dir,
      Err(error) => return Err(Box::new((host, TargetRefusal::Unavailable(error)))),
    };
    let target = LandingTarget {
      dir,
      key: if key.is_empty() {
        "/".into()
      } else {
        key.into()
      },
    };
    #[cfg(target_os = "macos")]
    let mut dir_devices = BTreeMap::new();
    #[cfg(target_os = "macos")]
    dir_devices.insert(dir.0, root_dev);
    #[cfg(not(target_os = "macos"))]
    let _ = root_dev;
    Ok((
      Self {
        host,
        temps: BTreeMap::new(),
        metas: BTreeMap::new(),
        next_land_handle: 1,
        #[cfg(target_os = "macos")]
        dir_devices,
        fchmod_skipped: 0,
        barrier_fstats: 0,
      },
      target,
    ))
  }

  /// Non-vacuity counter: `fchmod` calls skipped because the temporary already held the requested mode.
  pub fn fchmod_skipped(&self) -> usize {
    self.fchmod_skipped
  }

  /// Non-vacuity counter: `fstat` syscalls made in `begin_barrier` to discover device identity.
  pub fn barrier_fstats(&self) -> usize {
    self.barrier_fstats
  }

  /// The base host beneath, for the volume's read verbs.
  pub fn host(&mut self) -> &mut OsHost {
    &mut self.host
  }

  /// The base host beneath, kept after the landing: a scratch volume the landing made an overlay over its
  /// target (`Overlay::land_advance`) names the target by this host's handles, so the volume must be served
  /// through this host and no other. The writer's temporaries are names only; any a crash left are its
  /// hidden siblings, which the next landing's sweep removes.
  pub fn into_host(self) -> OsHost {
    self.host
  }

  /// Lends the host back between a sliced landing's slices (AUD-29-25): an overlay volume serves its base
  /// through it while the landing waits for its next slice. The writer's own state — its temporaries, none
  /// open between units — is kept in the returned [`Away`], which [`OsLand::resume`] takes back with the host.
  pub fn lend(self) -> (OsHost, Away) {
    (
      self.host,
      Away {
        temps: self.temps,
        metas: self.metas,
        next_land_handle: self.next_land_handle,
        #[cfg(target_os = "macos")]
        dir_devices: self.dir_devices,
        fchmod_skipped: self.fchmod_skipped,
        barrier_fstats: self.barrier_fstats,
      },
    )
  }

  /// The writer again, over the host it lent and its own state.
  pub fn resume(host: OsHost, away: Away) -> Self {
    Self {
      host,
      temps: away.temps,
      metas: away.metas,
      next_land_handle: away.next_land_handle,
      #[cfg(target_os = "macos")]
      dir_devices: away.dir_devices,
      fchmod_skipped: away.fchmod_skipped,
      barrier_fstats: away.barrier_fstats,
    }
  }

  fn dir(&self, dir: HostDir) -> Result<BorrowedFd<'_>, HostError> {
    self.host.dir_fd(dir)
  }

  fn allocate_land_file(&mut self) -> Result<HostFile, HostError> {
    let raw = self.next_land_handle;
    if raw >= LAND_HANDLE_BIT {
      return Err(unavailable(rustix::io::Errno::MFILE));
    }
    self.next_land_handle = raw.saturating_add(1);
    Ok(HostFile(raw | LAND_HANDLE_BIT))
  }

  /// A descriptor of `name` in `dir` of its own, opened as the host opens one (a directory `O_DIRECTORY|O_NOFOLLOW`,
  /// never on one of this daemon's own mounts, A-227; a regular file alone), the host's handle closed again.
  fn open_meta_fd(
    &mut self,
    dir: HostDir,
    name: &str,
    directory: bool,
  ) -> Result<OwnedFd, HostError> {
    let owned = |fd: BorrowedFd<'_>| {
      fd.try_clone_to_owned()
        .map_err(|error| HostError::Unavailable(OsCode::of_io(&error)))
    };
    if directory {
      let opened = self.host.open_dir(dir, name)?;
      let held = self.host.dir_fd(opened).and_then(owned);
      self.host.close_dir(opened);
      held
    } else {
      let opened = self.host.open_file(dir, name)?;
      let held = self.host.file_fd(opened).and_then(owned);
      self.host.close_file(opened);
      held
    }
  }

  fn file(&self, file: HostFile) -> Result<BorrowedFd<'_>, HostError> {
    if file.0 & LAND_HANDLE_BIT != 0 {
      if let Some(temp) = self.temps.get(&file.0) {
        return Ok(temp.fd.as_fd());
      }
      if let Some(meta) = self.metas.get(&file.0) {
        return Ok(meta.fd.as_fd());
      }
      return Err(HostError::StaleHandle);
    }
    self.host.file_fd(file)
  }

  /// A named temporary at `name` in `dir` (`O_CREAT|O_EXCL`).
  fn create_named(&mut self, dir: HostDir, name: &str) -> Result<HostFile, HostError> {
    let fd = rustix::fs::openat(
      self.dir(dir)?,
      name,
      OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
      mode_bits(TEMP_MODE),
    )
    .map_err(refusal)?;
    let file = self.allocate_land_file()?;
    self.temps.insert(
      file.0,
      Temp {
        dir,
        created_as: Some(name.into()),
        fd,
        barrier_fd: None,
        known_mode: None,
      },
    );
    Ok(file)
  }

  /// An unnamed temporary (`O_TMPFILE`), where the filesystem offers it.
  #[cfg(target_os = "linux")]
  fn create_unnamed(&mut self, dir: HostDir) -> Result<Option<HostFile>, HostError> {
    let opened = rustix::fs::openat(
      self.dir(dir)?,
      ".",
      OFlags::WRONLY | OFlags::TMPFILE | OFlags::CLOEXEC,
      mode_bits(TEMP_MODE),
    );
    match opened {
      Ok(fd) => {
        let file = self.allocate_land_file()?;
        self.temps.insert(
          file.0,
          Temp {
            dir,
            created_as: None,
            fd,
            barrier_fd: None,
            known_mode: None,
          },
        );
        Ok(Some(file))
      }
      Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::ISDIR | rustix::io::Errno::INVAL) => {
        Ok(None)
      }
      Err(e) => Err(refusal(e)),
    }
  }

  #[cfg(not(target_os = "linux"))]
  fn create_unnamed(&mut self, _dir: HostDir) -> Result<Option<HostFile>, HostError> {
    Ok(None)
  }

  /// Links an unnamed temporary at `name`.
  #[cfg(target_os = "linux")]
  #[allow(clippy::disallowed_methods)] // the write seam's own placement (R1, D-26; AUD-29-31).
  fn link_unnamed(&self, file: HostFile, dir: HostDir, name: &str) -> Result<(), HostError> {
    let proc_path = format!("/proc/self/fd/{}", self.file(file)?.as_raw_fd());
    rustix::fs::linkat(
      rustix::fs::CWD,
      proc_path.as_str(),
      self.dir(dir)?,
      name,
      AtFlags::SYMLINK_FOLLOW,
    )
    .map_err(refusal)
  }

  #[cfg(not(target_os = "linux"))]
  fn link_unnamed(&self, _file: HostFile, _dir: HostDir, _name: &str) -> Result<(), HostError> {
    Err(refusal(rustix::io::Errno::OPNOTSUPP))
  }
}

/// The exchange: Linux `renameat2(RENAME_EXCHANGE)`.
#[cfg(target_os = "linux")]
fn exchange_names(dir: BorrowedFd<'_>, a: &str, b: &str) -> Result<(), HostError> {
  rustix::fs::renameat_with(dir, a, dir, b, rustix::fs::RenameFlags::EXCHANGE)
    .map_err(exchange_refusal)
}

/// The exchange: macOS `renameatx_np(RENAME_SWAP)`.
#[cfg(target_os = "macos")]
fn exchange_names(dir: BorrowedFd<'_>, a: &str, b: &str) -> Result<(), HostError> {
  renameatx(dir, a, dir, b, libc::RENAME_SWAP).map_err(exchange_refusal)
}

/// A rename that never replaces (AUD-29-04): Linux `renameat2(RENAME_NOREPLACE)`, refused `EEXIST` when
/// `to` exists.
#[cfg(target_os = "linux")]
fn rename_without_replacing(
  dir: BorrowedFd<'_>,
  from: &str,
  to_dir: BorrowedFd<'_>,
  to: &str,
) -> Result<(), HostError> {
  rustix::fs::renameat_with(dir, from, to_dir, to, rustix::fs::RenameFlags::NOREPLACE)
    .map_err(refusal)
}

/// A rename that never replaces: macOS `renameatx_np(RENAME_EXCL)`, refused `EEXIST` when `to` exists.
#[cfg(target_os = "macos")]
fn rename_without_replacing(
  dir: BorrowedFd<'_>,
  from: &str,
  to_dir: BorrowedFd<'_>,
  to: &str,
) -> Result<(), HostError> {
  renameatx(dir, from, to_dir, to, libc::RENAME_EXCL).map_err(refusal)
}

/// A named temporary moved from `from` to `to`, refused `EEXIST` when `to` exists, holding the one name after: the
/// rename that never replaces, one metadata operation where a link and an unlink were two. APFS measured 46–57 µs a
/// file against 198–259 µs for the pair (2026-10-10, `BENCHMARKS.md`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn move_without_replacing(
  dir: BorrowedFd<'_>,
  from: &str,
  to_dir: BorrowedFd<'_>,
  to: &str,
) -> Result<(), HostError> {
  rename_without_replacing(dir, from, to_dir, to)
}

/// A named temporary moved where no rename refuses an existing name: a link (which refuses one) and the old name's
/// removal, the temporary at both names between the two; the sweep removes a hidden one a crash leaves.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[allow(clippy::disallowed_methods)] // the write seam's own placement (R1, D-26; AUD-29-31).
fn move_without_replacing(
  dir: BorrowedFd<'_>,
  from: &str,
  to_dir: BorrowedFd<'_>,
  to: &str,
) -> Result<(), HostError> {
  rustix::fs::linkat(dir, from, to_dir, to, AtFlags::empty()).map_err(refusal)?;
  rustix::fs::unlinkat(dir, from, AtFlags::empty()).map_err(refusal)
}

/// Where neither exists, the rename that never replaces is unavailable: a removal refuses rather than race.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_without_replacing(
  _dir: BorrowedFd<'_>,
  _from: &str,
  _to_dir: BorrowedFd<'_>,
  _to: &str,
) -> Result<(), HostError> {
  Err(refusal(rustix::io::Errno::OPNOTSUPP))
}

/// macOS `renameatx_np` from `a` under `dir` to `b` under `to_dir`, with `flag` (`RENAME_SWAP` or
/// `RENAME_EXCL`): the errno it refused with, which the caller reads (an exchange its own way, A-539).
#[cfg(target_os = "macos")]
fn renameatx(
  dir: BorrowedFd<'_>,
  a: &str,
  to_dir: BorrowedFd<'_>,
  b: &str,
  flag: libc::c_uint,
) -> Result<(), rustix::io::Errno> {
  let a = std::ffi::CString::new(a).map_err(|_| rustix::io::Errno::INVAL)?;
  let b = std::ffi::CString::new(b).map_err(|_| rustix::io::Errno::INVAL)?;
  // SAFETY: `dir` and `to_dir` are directory descriptors this host owns for the call's duration; `a` and
  // `b` are NUL-terminated C strings that outlive the call; `renameatx_np` reads them and
  // writes nothing to memory the caller holds.
  let rc = unsafe {
    libc::renameatx_np(
      dir.as_raw_fd(),
      a.as_ptr(),
      to_dir.as_raw_fd(),
      b.as_ptr(),
      flag,
    )
  };
  if rc == 0 {
    Ok(())
  } else {
    Err(rustix::io::Errno::from_raw_os_error(
      std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
    ))
  }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange_names(_dir: BorrowedFd<'_>, _a: &str, _b: &str) -> Result<(), HostError> {
  Err(refusal(rustix::io::Errno::OPNOTSUPP))
}

/// A file's write-out on Linux: its writeback started (`sync_file_range(SYNC_FILE_RANGE_WRITE)`, which neither waits
/// nor writes metadata), so its data is in flight and its blocks allocated before the batch's barrier syncs every file
/// at once. The barrier, not this, makes the file durable. Measured (2026-10-10, `BENCHMARKS.md`, ten rounds, the arms'
/// order alternated): with the concurrent barrier, 64–129 µs a file against 112–197 for the barrier alone when the disk
/// is quiet, and 115–3,688 against 211–6,120 beside a busy writer. Its errors are the file's: `ENOSPC` where starting
/// writeback allocates, `EIO` where the device refuses.
#[cfg(target_os = "linux")]
fn write_out_file(fd: BorrowedFd<'_>) -> Result<(), HostError> {
  // SAFETY: `sync_file_range` takes no pointer argument; `fd` is a descriptor this host owns for the call's duration.
  let rc = unsafe { libc::sync_file_range(fd.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
  if rc == 0 {
    Ok(())
  } else {
    Err(refusal(rustix::io::Errno::from_raw_os_error(
      std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
    )))
  }
}

/// A file's write-out on macOS and the other unixes: nothing reaches the device here. Their only call that starts a
/// file's writeback also waits for it (`fsync`, `fdatasync`), so it belongs to the batch's barrier, off the shard
/// (A-132): on the shard a macOS `fsync` held every other client up to 206 ms a file on a busy machine (2026-10-10).
#[cfg(not(target_os = "linux"))]
fn write_out_file(_fd: BorrowedFd<'_>) -> Result<(), HostError> {
  Ok(())
}

/// A batch's barrier away from its host (A-132): its own descriptor of each file, so the host may close a file while it
/// runs, and the platform's syncs over them when it runs — each file synced ([`sync_file`]) on ⌈√n⌉ streams (bounded
/// by available parallelism) for n files, then the syncs ordered ahead of every later write ([`order_synced`]).
struct OsBarrier {
  files: Vec<(OwnedFd, Durability)>,
  #[cfg(target_os = "macos")]
  barrier_indices: Vec<usize>,
}

/// What a batch's barrier makes durable of one file (A-472). A temporary's data (`Data`): its name and inode reach the
/// disk with the directory sync its placement is followed by. A file whose metadata alone a landing set in place
/// (`Whole`): its inode, which `fsync` flushes ("as well as flushing the file data, fsync() also flushes the metadata
/// information associated with the file", fsync(2)) and `fdatasync` need not ("does not flush modified metadata unless
/// that metadata is needed in order to allow a subsequent data retrieval", the same page), nor any directory's sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Durability {
  /// A temporary's data.
  Data,
  /// A file's metadata with its data.
  Whole,
}

impl Barrier for OsBarrier {
  fn run(self: Box<Self>) -> Result<(), HostError> {
    let streams = barrier_streams(self.files.len());
    sync_on_streams(&self.files, streams).and_then(|()| order_synced(&self))
  }
}

/// A batch's syncs on `streams` streams: the caller takes stream zero and a scoped thread each further stream, every
/// thread joined before the return; the first refusal. A thread the system refuses to start leaves its share to the
/// caller.
///
/// Derived: k streams cost about a·k for their threads' start and join and b·n/k for each stream's serial chain of
/// syncs, least at k = √(b·n/a). The measurement (2026-10-10, `BENCHMARKS.md`) puts a and b about equal on Linux: for
/// 16-file batches, four streams beat two and sixteen at 1, 2, 4 and 18 CPUs, quiet and beside a busy writer, while
/// sixteen threads at once stalled a 1-CPU container 31–43 ms a barrier and spent 27–37 s of a bench throttled by its
/// CPU quota. An online ramp over the count was tried the same day and rejected: a barrier's time varies about 6× at
/// one count on a shared disk, so two samples mismeasured the noise and the ramp settled on one stream in 9,620 of
/// 9,690 barriers.
fn sync_on_streams(fds: &[(OwnedFd, Durability)], streams: usize) -> Result<(), HostError> {
  let streams = streams.clamp(1, fds.len().max(1));
  if streams <= 1 {
    return sync_stream(fds, 0, 1);
  }
  std::thread::scope(|scope| {
    let mut started = Vec::with_capacity(streams.saturating_sub(1));
    let mut refused = Vec::new();
    for stream in 1..streams {
      match std::thread::Builder::new()
        .spawn_scoped(scope, move || sync_stream(fds, stream, streams))
      {
        Ok(thread) => started.push(thread),
        Err(_) => refused.push(stream),
      }
    }
    let mut synced = sync_stream(fds, 0, streams);
    for stream in refused {
      synced = synced.and(sync_stream(fds, stream, streams));
    }
    for thread in started {
      let joined = thread
        .join()
        .unwrap_or(Err(unavailable(rustix::io::Errno::IO)));
      synced = synced.and(joined);
    }
    synced
  })
}

/// One stream's share of a batch: files `stream`, `stream + streams`, and so on, each synced in turn; the first refusal
/// (the rest are still synced).
fn sync_stream(
  fds: &[(OwnedFd, Durability)],
  stream: usize,
  streams: usize,
) -> Result<(), HostError> {
  let mut synced = Ok(());
  for (fd, durability) in fds.iter().skip(stream).step_by(streams.max(1)) {
    synced = synced.and(sync_file(fd.as_fd(), *durability));
  }
  synced
}

/// One file of a batch made durable on Linux and the other unixes: a temporary's data by `fdatasync` (on Linux its
/// writeback was started at the write-out, and the journal's group commit merges the syncs in flight together: ext4's
/// jbd2 joins every sync waiting on the running transaction to its commit); a file whose metadata alone a landing set,
/// whole by `fsync`, since `fdatasync` need not write a mode (fsync(2), A-472).
#[cfg(not(target_os = "macos"))]
#[allow(clippy::disallowed_methods)] // the write seam's own barrier (R1, D-26; AUD-29-31).
fn sync_file(fd: BorrowedFd<'_>, durability: Durability) -> Result<(), HostError> {
  match durability {
    Durability::Data => rustix::fs::fdatasync(fd).map_err(refusal),
    Durability::Whole => rustix::fs::fsync(fd).map_err(refusal),
  }
}

/// One file of a batch handed to the device on macOS: `fsync`, which "causes all modified data and attributes of fildes
/// to be moved to a permanent storage device" (Apple's fsync(2)), a temporary's and a set mode's alike (not a media
/// flush); the batch's barrier after every one orders them ahead of every later write ([`order_synced`]).
#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)] // the write seam's own barrier (R1, D-26; AUD-29-31).
fn sync_file(fd: BorrowedFd<'_>, _durability: Durability) -> Result<(), HostError> {
  rustix::fs::fsync(fd).map_err(refusal)
}

/// The batch's syncs ordered on macOS: one `F_BARRIERFSYNC` per device among the files, on that device's last file,
/// using the per-directory device deduplication already computed in `begin_barrier` (zero `fstat` syscalls here).
#[cfg(target_os = "macos")]
fn order_synced(barrier: &OsBarrier) -> Result<(), HostError> {
  for index in &barrier.barrier_indices {
    if let Some((fd, _)) = barrier.files.get(*index) {
      data_barrier(fd.as_fd())?;
    }
  }
  Ok(())
}

/// The batch's syncs ordered on Linux and the other unixes: each `fdatasync` returned with its file durable, so nothing
/// remains.
#[cfg(not(target_os = "macos"))]
fn order_synced(_barrier: &OsBarrier) -> Result<(), HostError> {
  Ok(())
}

/// The data barrier: macOS `fcntl(F_BARRIERFSYNC)`: `fsync` of the file, then a barrier that "applies to I/O that have
/// been flushed with fsync(2) on the same device before" — ordered against later writes, not a media flush (the media
/// barrier is `sync_media`). fcntl(2) names the batch's use: "execute operations of phase one, then fsync(2) each FD and
/// issue a single barrier. Finally execute operations of phase two" (implemented on HFS and APFS) [B: macOS fcntl(2)].
#[cfg(target_os = "macos")]
fn data_barrier(fd: BorrowedFd<'_>) -> Result<(), HostError> {
  // SAFETY: `fcntl` with `F_BARRIERFSYNC` takes no pointer argument; `fd` is a descriptor
  // this host owns for the call's duration.
  let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_BARRIERFSYNC) };
  if rc == 0 {
    Ok(())
  } else {
    Err(refusal(rustix::io::Errno::from_raw_os_error(
      std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
    )))
  }
}

/// The media barrier: Linux `fsync` reaches the media already.
#[cfg(not(target_os = "macos"))]
#[allow(clippy::disallowed_methods)] // the write seam's own barrier (R1, D-26; AUD-29-31).
fn media_barrier(fd: BorrowedFd<'_>) -> Result<(), HostError> {
  rustix::fs::fsync(fd).map_err(refusal)
}

/// The media barrier: macOS `fcntl(F_FULLFSYNC)`.
#[cfg(target_os = "macos")]
fn media_barrier(fd: BorrowedFd<'_>) -> Result<(), HostError> {
  // SAFETY: `fcntl` with `F_FULLFSYNC` takes no pointer argument; `fd` is a descriptor this
  // host owns for the call's duration.
  let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_FULLFSYNC) };
  if rc == 0 {
    Ok(())
  } else {
    Err(refusal(rustix::io::Errno::from_raw_os_error(
      std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
    )))
  }
}

impl HostFs for OsLand {
  fn facts(&mut self, dir: HostDir) -> Result<HostFacts, HostError> {
    self.host.facts(dir)
  }

  fn now_ns(&mut self) -> i64 {
    self.host.now_ns()
  }

  fn fingerprint_dir(&mut self, dir: HostDir) -> Result<Fingerprint, HostError> {
    self.host.fingerprint_dir(dir)
  }

  fn list(&mut self, dir: HostDir) -> Result<Vec<BaseEntry>, HostError> {
    self.host.list(dir)
  }

  fn open_dir(&mut self, parent: HostDir, name: &str) -> Result<HostDir, HostError> {
    self.host.open_dir(parent, name)
  }

  fn open_file(&mut self, dir: HostDir, name: &str) -> Result<HostFile, HostError> {
    self.host.open_file(dir, name)
  }

  fn fstat(&mut self, file: HostFile) -> Result<Fingerprint, HostError> {
    if file.0 & LAND_HANDLE_BIT != 0 {
      return fingerprint_fd(self.file(file)?);
    }
    self.host.fstat(file)
  }

  fn read_at(&mut self, file: HostFile, off: u64, buf: &mut [u8]) -> Result<usize, HostError> {
    if file.0 & LAND_HANDLE_BIT != 0 {
      return rustix::io::pread(self.file(file)?, buf, off).map_err(refusal);
    }
    self.host.read_at(file, off, buf)
  }

  fn read_link(&mut self, dir: HostDir, name: &str) -> Result<Box<str>, HostError> {
    self.host.read_link(dir, name)
  }

  fn close_file(&mut self, file: HostFile) {
    if self.temps.remove(&file.0).is_some() || self.metas.remove(&file.0).is_some() {
      return;
    }
    self.host.close_file(file);
  }

  fn close_dir(&mut self, dir: HostDir) {
    #[cfg(target_os = "macos")]
    self.dir_devices.remove(&dir.0);
    self.host.close_dir(dir);
  }

  fn watch(&mut self, dir: HostDir) -> WatchState {
    self.host.watch(dir)
  }

  fn hints(&mut self) -> Vec<Hint> {
    self.host.hints()
  }
}

/// Origin of a descriptor moved or cloned into [`OsBarrier`], so a mid-batch error in `begin_barrier` restores every
/// pre-duplicated `barrier_fd` atomically without leaking or losing ownership.
enum TakenSource {
  Temp(u64),
  Meta(u64),
  Cloned,
}

impl OsLand {
  /// Returns the cached `st_dev` of `dir`, querying `fstat` at most once per unique parent directory (zero times for
  /// the target root, whose device was captured by `walk_target_with_dev`).
  #[cfg(target_os = "macos")]
  fn dir_device(&mut self, dir: HostDir) -> Result<DeviceKey, HostError> {
    if let Some(dev) = self.dir_devices.get(&dir.0) {
      return Ok(*dev);
    }
    self.barrier_fstats = self.barrier_fstats.saturating_add(1);
    let st = rustix::fs::fstat(self.dir(dir)?).map_err(refusal)?;
    let dev = i128::from(st.st_dev);
    self.dir_devices.insert(dir.0, dev);
    Ok(dev)
  }

  /// Deduplicates the macOS `F_BARRIERFSYNC` target indices for `files`: one index per unique device, using each
  /// temporary's parent directory device cache and each metadata handle's open-time `st_dev` instead of issuing
  /// `fstat` per file in `begin_barrier`.
  #[cfg(target_os = "macos")]
  fn barrier_device_indices(&mut self, files: &[HostFile]) -> Result<Vec<usize>, HostError> {
    let mut last_on_device = BTreeMap::new();
    for (index, file) in files.iter().enumerate() {
      let device = if let Some(dir) = self.temps.get(&file.0).map(|temp| temp.dir) {
        self.dir_device(dir)?
      } else if let Some(meta) = self.metas.get(&file.0) {
        meta.dev
      } else {
        self.barrier_fstats = self.barrier_fstats.saturating_add(1);
        let st = rustix::fs::fstat(self.file(*file)?).map_err(refusal)?;
        i128::from(st.st_dev)
      };
      last_on_device.insert(device, index);
    }
    Ok(last_on_device.into_values().collect())
  }

  /// Whether `file` is a temporary whose permission bits are already verified equal to `requested`. Verifies THIS
  /// individual temporary via `fstat` (never a stale directory-level cache) when `requested == TEMP_MODE`.
  fn temp_already_at_mode(&mut self, file: HostFile, requested: u32) -> Result<bool, HostError> {
    let Some(temp) = self.temps.get(&file.0) else {
      return Ok(false);
    };
    if let Some(known) = temp.known_mode {
      return Ok(known == requested);
    }
    if requested != TEMP_MODE {
      return Ok(false);
    }
    let st = rustix::fs::fstat(temp.fd.as_fd()).map_err(refusal)?;
    let actual = mode_word(st.st_mode) & PERMISSION_MASK;
    if let Some(temp) = self.temps.get_mut(&file.0) {
      temp.known_mode = Some(actual);
    }
    Ok(actual == requested)
  }

  /// A metadata target opened as a land handle ([`LandFs::open_to_chmod`], [`LandFs::open_dir_to_chmod`]): pre-duplicates
  /// its barrier descriptor at open time (one per staging unit) and captures `st_dev` on macOS so `begin_barrier` makes
  /// zero `dup` and zero `fstat` syscalls at handoff.
  fn open_meta(
    &mut self,
    dir: HostDir,
    name: &str,
    directory: bool,
  ) -> Result<HostFile, HostError> {
    let fd = self.open_meta_fd(dir, name, directory)?;
    #[cfg(target_os = "macos")]
    let dev = i128::from(rustix::fs::fstat(&fd).map_err(refusal)?.st_dev);
    let barrier_fd = fd
      .try_clone()
      .map_err(|error| HostError::Unavailable(OsCode::of_io(&error)))?;
    let file = self.allocate_land_file()?;
    self.metas.insert(
      file.0,
      MetaHandle {
        fd,
        barrier_fd: Some(barrier_fd),
        #[cfg(target_os = "macos")]
        dev,
      },
    );
    Ok(file)
  }

  /// Claims one file's pre-duplicated barrier descriptor (zero `dup`s on a staged batch) or clones its live descriptor
  /// on a repeated barrier without ever touching the filesystem by name.
  fn take_barrier_fd(
    &mut self,
    file: HostFile,
  ) -> Result<(TakenSource, OwnedFd, Durability), HostError> {
    if let Some(temp) = self.temps.get_mut(&file.0) {
      return match temp.barrier_fd.take() {
        Some(dup) => Ok((TakenSource::Temp(file.0), dup, Durability::Data)),
        None => clone_live_fd(&temp.fd, Durability::Data),
      };
    }
    if let Some(meta) = self.metas.get_mut(&file.0) {
      return match meta.barrier_fd.take() {
        Some(dup) => Ok((TakenSource::Meta(file.0), dup, Durability::Whole)),
        None => clone_live_fd(&meta.fd, Durability::Whole),
      };
    }
    let fd = self
      .host
      .file_fd(file)?
      .try_clone_to_owned()
      .map_err(|error| HostError::Unavailable(OsCode::of_io(&error)))?;
    Ok((TakenSource::Cloned, fd, Durability::Whole))
  }

  /// Restores pre-duplicated barrier descriptors taken earlier in `begin_barrier` if a later handle fails.
  fn restore_taken_fds(&mut self, taken: Vec<(TakenSource, OwnedFd, Durability)>) {
    for (source, fd, _) in taken {
      match source {
        TakenSource::Temp(id) => {
          if let Some(temp) = self.temps.get_mut(&id) {
            temp.barrier_fd = Some(fd);
          }
        }
        TakenSource::Meta(id) => {
          if let Some(meta) = self.metas.get_mut(&id) {
            meta.barrier_fd = Some(fd);
          }
        }
        TakenSource::Cloned => {}
      }
    }
  }
}

/// Duplicates a still-live descriptor for a repeated barrier when its pre-duplicated `barrier_fd` was already handed
/// to an earlier barrier.
fn clone_live_fd(
  fd: &OwnedFd,
  durability: Durability,
) -> Result<(TakenSource, OwnedFd, Durability), HostError> {
  let dup = fd
    .try_clone()
    .map_err(|error| HostError::Unavailable(OsCode::of_io(&error)))?;
  Ok((TakenSource::Cloned, dup, durability))
}

/// Widens a platform `st_mode` (`u16` on macOS, `u32` on Linux) to `u32` without a redundant conversion on Linux.
fn mode_word<T: Into<u32>>(mode: T) -> u32 {
  mode.into()
}

/// Widens a platform `stat` timestamp component to `i64`.
fn widen<T: TryInto<i64>>(value: T) -> i64 {
  value.try_into().unwrap_or(i64::MAX)
}

/// Seconds and nanoseconds combined into one saturating nanosecond count.
fn stamp_ns(seconds: i64, nanos: i64) -> i64 {
  seconds.saturating_mul(NS_PER_S).saturating_add(nanos)
}

/// Fingerprint of an open descriptor, matching `slates-base`'s `OsHost::fstat` field for field (A-151).
#[cfg(target_os = "linux")]
fn fingerprint_fd(fd: BorrowedFd<'_>) -> Result<Fingerprint, HostError> {
  use rustix::fs::StatxFlags;
  let fields = StatxFlags::BASIC_STATS.union(StatxFlags::BTIME);
  let st = rustix::fs::statx(fd, c"", AtFlags::EMPTY_PATH, fields).map_err(refusal)?;
  let born = StatxFlags::from_bits_retain(st.stx_mask).contains(StatxFlags::BTIME);
  Ok(Fingerprint {
    dev: rustix::fs::makedev(st.stx_dev_major, st.stx_dev_minor),
    ino: st.stx_ino,
    size: st.stx_size,
    mtime_ns: stamp_ns(st.stx_mtime.tv_sec, widen(st.stx_mtime.tv_nsec)),
    ctime_ns: stamp_ns(st.stx_ctime.tv_sec, widen(st.stx_ctime.tv_nsec)),
    mode: u32::from(st.stx_mode),
    uid: st.stx_uid,
    gid: st.stx_gid,
    birth_ns: if born {
      stamp_ns(st.stx_btime.tv_sec, widen(st.stx_btime.tv_nsec))
    } else {
      0
    },
    windows: 0,
  })
}

/// Fingerprint of an open descriptor on macOS and other non-Linux Unixes, matching `slates-base`'s `OsHost::fstat`.
#[cfg(not(target_os = "linux"))]
fn fingerprint_fd(fd: BorrowedFd<'_>) -> Result<Fingerprint, HostError> {
  let st = rustix::fs::fstat(fd).map_err(refusal)?;
  Ok(Fingerprint {
    dev: u64::try_from(i128::from(st.st_dev)).unwrap_or(0),
    ino: u64::try_from(i128::from(st.st_ino)).unwrap_or(0),
    size: u64::try_from(st.st_size).unwrap_or(0),
    mtime_ns: stamp_ns(widen(st.st_mtime), widen(st.st_mtime_nsec)),
    ctime_ns: stamp_ns(widen(st.st_ctime), widen(st.st_ctime_nsec)),
    mode: mode_word(st.st_mode),
    uid: st.st_uid,
    gid: st.st_gid,
    birth_ns: stamp_ns(widen(st.st_birthtime), widen(st.st_birthtime_nsec)),
    windows: 0,
  })
}

// The write seam (R1, D-26): the one place in slates that writes host paths, under a granted landing. The
// resolved-path lint that refuses these calls everywhere else (`clippy.toml`, AUD-29-31) is allowed here only.
#[allow(clippy::disallowed_methods)]
impl LandFs for OsLand {
  fn capabilities(&mut self, dir: HostDir) -> Result<LandCapabilities, HostError> {
    self.dir(dir)?;
    Ok(LandCapabilities {
      exchange: cfg!(any(target_os = "linux", target_os = "macos")),
      reflink: false,
      unnamed_temporaries: cfg!(target_os = "linux"),
    })
  }

  /// No reflink here yet (`capabilities` says so, so the engine never asks): Linux's `FICLONE` and macOS's
  /// `clonefile` are owed (A-445); refused `ENOTSUP`, nothing made.
  fn clone_temp(
    &mut self,
    dir: HostDir,
    _name: &str,
    _from: HostFile,
    _len: u64,
  ) -> Result<HostFile, HostError> {
    self.dir(dir)?;
    Err(refusal(rustix::io::Errno::NOTSUP))
  }

  fn create_temp(&mut self, dir: HostDir, name: &str) -> Result<HostFile, HostError> {
    if let Some(file) = self.create_unnamed(dir)? {
      return Ok(file);
    }
    self.create_named(dir, name)
  }

  fn write_at(&mut self, file: HostFile, off: u64, bytes: &[u8]) -> Result<(), HostError> {
    let fd = self.file(file)?;
    let mut written = 0usize;
    while written < bytes.len() {
      let at = off.saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
      let n =
        rustix::io::pwrite(fd, bytes.get(written..).unwrap_or_default(), at).map_err(refusal)?;
      if n == 0 {
        return Err(unavailable(rustix::io::Errno::IO));
      }
      written = written.saturating_add(n);
    }
    Ok(())
  }

  fn write_out(&mut self, file: HostFile) -> Result<(), HostError> {
    write_out_file(self.file(file)?)?;
    if let Some(temp) = self.temps.get_mut(&file.0)
      && temp.barrier_fd.is_none()
    {
      let dup = temp
        .fd
        .try_clone()
        .map_err(|error| HostError::Unavailable(OsCode::of_io(&error)))?;
      temp.barrier_fd = Some(dup);
    }
    Ok(())
  }

  /// The batch's barrier over its own descriptor of each file: claims each staged temporary's and metadata handle's
  /// pre-duplicated `barrier_fd` (prepared one per staging unit in `write_out` / `open_meta`, zero `dup`s and zero
  /// per-file `fstat`s at handoff), or clones the still-live `fd` on a repeated barrier (A-472, A-950).
  fn begin_barrier(&mut self, files: &[HostFile]) -> Result<Box<dyn Barrier>, HostError> {
    #[cfg(target_os = "macos")]
    let barrier_indices = self.barrier_device_indices(files)?;
    let mut taken = Vec::with_capacity(files.len());
    for file in files {
      match self.take_barrier_fd(*file) {
        Ok(entry) => taken.push(entry),
        Err(error) => {
          self.restore_taken_fds(taken);
          return Err(error);
        }
      }
    }
    let files = taken
      .into_iter()
      .map(|(_, fd, durability)| (fd, durability))
      .collect();
    Ok(Box::new(OsBarrier {
      files,
      #[cfg(target_os = "macos")]
      barrier_indices,
    }))
  }

  fn end_barrier(
    &mut self,
    _files: &[HostFile],
    ran: Result<(), HostError>,
  ) -> Result<(), HostError> {
    ran
  }

  fn close_file_step(&mut self, file: HostFile) -> bool {
    if let Some(temp) = self.temps.get_mut(&file.0) {
      if temp.barrier_fd.take().is_some() {
        return false;
      }
      self.temps.remove(&file.0);
      return true;
    }
    if let Some(meta) = self.metas.get_mut(&file.0) {
      if meta.barrier_fd.take().is_some() {
        return false;
      }
      self.metas.remove(&file.0);
      return true;
    }
    self.host.close_file(file);
    true
  }

  /// The file opened to read, never through a link (`O_NOFOLLOW`; a regular file alone): `fchmod` asks ownership, not
  /// write access (A-458). A file its owner may not read is refused `EACCES`, typed, and the entry fails.
  fn open_to_chmod(&mut self, dir: HostDir, name: &str) -> Result<HostFile, HostError> {
    self.open_meta(dir, name, false)
  }

  /// The directory opened as the host opens one (`O_DIRECTORY|O_NOFOLLOW`, its name checked and never on one of this
  /// daemon's own mounts, A-227) and held as a file handle (A-501): `fchmod`, `fstat` and the barrier's `fsync` take any
  /// descriptor, and `fsync` of a directory's descriptor writes its inode, its mode among it.
  fn open_dir_to_chmod(&mut self, dir: HostDir, name: &str) -> Result<HostFile, HostError> {
    self.open_meta(dir, name, true)
  }

  fn set_mode(&mut self, file: HostFile, mode: u32) -> Result<(), HostError> {
    let requested = mode & PERMISSION_MASK;
    if self.temp_already_at_mode(file, requested)? {
      self.fchmod_skipped = self.fchmod_skipped.saturating_add(1);
      return Ok(());
    }
    rustix::fs::fchmod(self.file(file)?, mode_bits(mode)).map_err(refusal)?;
    if let Some(temp) = self.temps.get_mut(&file.0) {
      temp.known_mode = Some(requested);
    }
    Ok(())
  }

  /// Linux and macOS hold no Windows attribute bits (A-262: their landings carry them in the volume and apply none), so
  /// the file is kept as it is (A-451).
  fn set_windows(&mut self, file: HostFile, _windows: u16) -> Result<(), HostError> {
    self.file(file).map(drop)
  }

  fn set_mtime(&mut self, file: HostFile, mtime_ns: i64) -> Result<(), HostError> {
    let stamp = rustix::fs::Timespec {
      tv_sec: mtime_ns.div_euclid(NS_PER_S),
      tv_nsec: mtime_ns.rem_euclid(NS_PER_S),
    };
    let omit = rustix::fs::Timespec {
      tv_sec: 0,
      tv_nsec: rustix::fs::UTIME_OMIT,
    };
    rustix::fs::futimens(
      self.file(file)?,
      &rustix::fs::Timestamps {
        last_access: omit,
        last_modification: stamp,
      },
    )
    .map_err(refusal)
  }

  fn place(&mut self, file: HostFile, dir: HostDir, name: &str) -> Result<(), HostError> {
    let (old_dir, created_as) = self
      .temps
      .get(&file.0)
      .map(|temp| (temp.dir, temp.created_as.clone()))
      .ok_or(HostError::StaleHandle)?;
    match created_as {
      None => self.link_unnamed(file, dir, name),
      Some(created) if old_dir == dir && created.as_ref() == name => Ok(()),
      Some(created) => {
        move_without_replacing(self.dir(old_dir)?, created.as_ref(), self.dir(dir)?, name)?;
        if let Some(temp) = self.temps.get_mut(&file.0) {
          temp.dir = dir;
          temp.created_as = Some(name.into());
        }
        Ok(())
      }
    }
  }

  fn exchange(&mut self, dir: HostDir, a: &str, b: &str) -> Result<(), HostError> {
    exchange_names(self.dir(dir)?, a, b)
  }

  fn rename_noreplace(
    &mut self,
    dir: HostDir,
    from: &str,
    to_dir: HostDir,
    to: &str,
  ) -> Result<(), HostError> {
    rename_without_replacing(self.dir(dir)?, from, self.dir(to_dir)?, to)
  }

  fn entry_fingerprint(&mut self, dir: HostDir, name: &str) -> Result<Fingerprint, HostError> {
    self.host.entry_fingerprint(dir, name)
  }

  fn unlink(&mut self, dir: HostDir, name: &str) -> Result<(), HostError> {
    rustix::fs::unlinkat(self.dir(dir)?, name, AtFlags::empty()).map_err(refusal)
  }

  /// `mkdirat` applies the process umask, so the directory is then opened (`O_DIRECTORY|O_NOFOLLOW`,
  /// never a symlink swapped in under the name) and given the recorded mode exactly with `fchmod`,
  /// as a file's temporary is by `set_mode`. Before 2026-10-01 the umask cleared bits the volume
  /// held (0775 landed 0755; docs/bugs/2026-10-01-landed-directory-mode-umask.md).
  /// A directory with its mode; a Unix directory holds no Windows bits (A-451).
  fn mkdir(&mut self, dir: HostDir, name: &str, mode: u32, _windows: u16) -> Result<(), HostError> {
    let parent = self.dir(dir)?;
    rustix::fs::mkdirat(parent, name, mode_bits(mode)).map_err(refusal)?;
    let made = rustix::fs::openat(parent, name, dir_flags(), Mode::empty()).map_err(refusal)?;
    rustix::fs::fchmod(&made, mode_bits(mode)).map_err(refusal)
  }

  fn rmdir(&mut self, dir: HostDir, name: &str) -> Result<(), HostError> {
    rustix::fs::unlinkat(self.dir(dir)?, name, AtFlags::REMOVEDIR).map_err(refusal)
  }

  /// `symlinkat` makes the link whole at `name` in one step, so `staged` is not used (the seam's contract); a Unix link
  /// has no kind and holds no Windows bits (A-451).
  fn symlink(
    &mut self,
    dir: HostDir,
    name: &str,
    target: &str,
    _staged: &str,
    _windows: u16,
  ) -> Result<(), HostError> {
    rustix::fs::symlinkat(target, self.dir(dir)?, name).map_err(refusal)
  }

  fn sync_dir(&mut self, dir: HostDir) -> Result<(), HostError> {
    rustix::fs::fsync(self.dir(dir)?).map_err(refusal)
  }

  fn sync_media(&mut self, dir: HostDir) -> Result<(), HostError> {
    media_barrier(self.dir(dir)?)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use rustix::io::Errno;

  /// An exchange the filesystem lacks named `Unsupported`, and every other errno kept `Unavailable`, each by its own
  /// errno.
  fn assert_exchanges_lacking_and_others_kept() {
    let code = |e: Errno| OsCode::Errno(e.raw_os_error());
    for lacking in [Errno::INVAL, Errno::NOTSUP] {
      assert_eq!(
        exchange_refusal(lacking),
        HostError::Unsupported(code(lacking)),
        "{lacking:?}"
      );
    }
    for other in [Errno::INVAL, Errno::IO, Errno::ACCESS] {
      assert_eq!(
        refusal(other),
        HostError::Unavailable(code(other)),
        "{other:?}"
      );
    }
  }

  /// A-539 (the seam names the kinds the engine tells apart). Do: read through the Unix writer's rule the errnos of a
  /// name that exists, a full disk and a spent quota, a verb the filesystem lacks, and an exchange the filesystem lacks
  /// (Linux's `EINVAL`, macOS's `ENOTSUP`). Expect each named as its kind by its own errno: the engine compares no number,
  /// so none is read across platforms (Linux numbers `EDQUOT` 122 and `ENOTSUP` 95, macOS 69 and 45).
  #[test]
  fn the_writer_names_each_kind_the_engine_tells_apart() {
    let code = |e: Errno| OsCode::Errno(e.raw_os_error());
    assert_eq!(refusal(Errno::EXIST), HostError::Exists(code(Errno::EXIST)));
    for full in [Errno::NOSPC, Errno::DQUOT] {
      assert_eq!(refusal(full), HostError::NoSpace(code(full)), "{full:?}");
    }
    for lacking in [Errno::OPNOTSUPP, Errno::NOTSUP] {
      assert_eq!(
        refusal(lacking),
        HostError::Unsupported(code(lacking)),
        "{lacking:?}"
      );
    }
    assert_exchanges_lacking_and_others_kept();
    assert_eq!(refusal(Errno::NOENT), HostError::NotFound);
  }
}
