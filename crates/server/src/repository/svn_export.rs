//! A Subversion repository's range of revisions exported as a dump into a new volume (A-652 part 3, its second half;
//! §4.17.4 piece 6; §4.15; R10; A-628, A-441, A-459).
//!
//! **The verb.** `ExportDump { repository, first, last, deltas, name }` is served on the partition the repository's name
//! hashes to, as every repository verb is, and for the repository's owner alone (`NotFound`, `Forbidden`; the parent
//! module's "Rights"). A repository of another tool is refused `Unsupported`. The range is checked as
//! `svn_repos_dump_fs4` checks it, refused `BadRequest` in its words (`dump.c` 2072-2080, `SVN_ERR_REPOS_BAD_ARGS`):
//! "Start revision F is greater than end revision L", "End revision L is invalid (youngest revision is Y)". The new
//! volume's name is checked as an archive's is (`AlreadyExists`; an alias at the name's own partition where another
//! holds it, A-236).
//!
//! **The dump** is what `svnadmin dump` writes for the same range (A-628's exporter, A-652's format 3): format 2, or
//! format 3 with `deltas`; a range starting after revision 0 written incrementally, as a migration in parts loads it. It
//! is written into a new plain volume `name` as `DUMP_FILE` in its root, readable and writable by its owner alone, and the
//! caller lands the volume where it wants the file, under a grant (§4.15, R10: the disk is written only by a granted
//! landing), or reads it through a mount.
//!
//! **Sliced, never held whole, single fulltext read** (as A-459's archive; `A-955` R3 follow-up #2). A task of the
//! owner shard runs a metadata-only sizing pass followed by one writing pass, each sliced within the shard's turn
//! budget (`crate::image::sliced`):
//! 1. The sizing pass (`Exporter::measure_step`) walks revision headers, properties, and index rows in O(rows) without
//!    reading or decompressing any file text from the store, computing the exact byte length for format 2 and a
//!    provable tight upper bound (`max_svndiff0_len`) for format 3 so the volume is admitted cleanly (rounded up to
//!    whole chunks, at least one, §4.5), alongside a canonical BLAKE3 metadata-and-text-identity digest.
//! 2. The writing pass (`Exporter::export`) reads every file fulltext ONCE and writes each revision's records into
//!    `DUMP_FILE` a copy slice at a time (`DaemonConfig::copy_slice_bytes`), verifying every file's MD5/SHA-1 via
//!    `dump::Writer` and comparing its canonical metadata-and-text-identity digest and byte length against the sizing
//!    pass. Any concurrent revision/property/node change is refused `Unpublished`, counted ([`WALKS_DIFFERED`]), and
//!    nothing is published; ask again. The volume's record, its publication and the request's completion are one atom
//!    (`crate::image::complete`); a refusal discards the volume with its credits.

use slates_db::catalog::{
  BaseRecord, PolicyRecord, Principal, RepositoryId, Role, SnapshotId as DbSnapshotId, VcsTool,
  VolumeId as DbVolumeId, VolumeRecord, VolumeState,
};
use slates_ipc::protocol::{DUMP_FILE, NamePolicy, Refusal, ReplyBody, SizeClass};
use slates_svn::dump::Format;
use slates_svn::migration::{Exporter, Exporting, MigrationRefusal};
use slates_svn::reads::Wanted;
use slates_vfs::clock::Clock;
use slates_vfs::ids::InodeNo;
use slates_wire::request::RequestId;

use crate::error::refusal_of_vfs;
use crate::image::{NameAlias, publish_new_volume, sliced, with};
use crate::state::ShardState;
use crate::verbs::{Admitted, fresh_volume_id, refused, wire_id};

#[cfg(test)]
mod tests;

/// Format: the dump file's permissions: its owner's read and write alone, since it holds the range's whole history, as
/// an archive file's are (`crate::image`'s `ARCHIVE_MODE`).
const DUMP_MODE: u32 = 0o600;

/// Counter: an export whose second walk made other bytes than its first measured: the revisions changed under it,
/// refused and nothing published. Zero is the healthy reading. Format: a counter name in the status report.
pub(crate) const WALKS_DIFFERED: &str = "repository.svn_export.walks_differed";

/// Counter: a piece of the dump written into its file; with the exports, how many pieces they were written in.
/// Format: a counter name in the status report.
pub(crate) const PIECES_WRITTEN: &str = "repository.svn_export.pieces_written";

/// `ExportDump` (the module doc): the reply now when the export cannot start; otherwise the export runs in a task of
/// this shard and the reply waits for it (`crate::image::defer`), so a retry joins it.
pub(crate) fn export_dump(
  state: &mut ShardState,
  principal: &Principal,
  (name, range, deltas): (&str, (u64, u64), bool),
  volume_name: String,
) -> ReplyBody {
  if !state.consensus_ready {
    return refused(Refusal::ConsensusNotInitialized);
  }
  let record = match super::owned_repository(state, principal, name, "export_dump") {
    Ok(record) => record,
    Err(reply) => return *reply,
  };
  if record.tool != VcsTool::Subversion {
    return refused(Refusal::Unsupported {
      feature: "a dump of a repository of another tool than Subversion".to_owned(),
    });
  }
  let format = if deltas { Format::Three } else { Format::Two };
  if let Err(refusal) = exporter(state, record.id, range, format) {
    return refused(refusal);
  }
  if let Some(existing) = crate::verbs::name_held(state, &volume_name) {
    return refused(Refusal::AlreadyExists { existing });
  }
  let Some(request) = state.current_request else {
    return refused(Refusal::Unsupported {
      feature: "a dump export outside a recorded request".to_owned(),
    });
  };
  let (alias, volume) = match crate::image::name_alias(state, &volume_name) {
    Ok(minted) => minted,
    Err(refusal) => return refused(refusal),
  };
  let job = ExportJob::new(
    (request, principal.clone()),
    (record.id, range, format),
    (volume_name, volume),
  );
  crate::image::defer(state, run_export(job, alias))
}

/// The export of `range` of repository `id`'s records in `format`, refused for records not held here and for a range
/// they do not hold, in `svn_repos_dump_fs4`'s words.
fn exporter(
  state: &ShardState,
  id: RepositoryId,
  (first, last): (u64, u64),
  format: Format,
) -> Result<Exporter, Refusal> {
  let records = state
    .vcs_stores
    .subversion_records(id)
    .ok_or(Refusal::ContentUnavailable)?;
  // Each whole text a piece within the shard's copy slice at the measured digest rate (the writer checks a text's
  // checksums as it writes it), so no unit of the export's walks runs past the slice for a large text.
  let piece = usize::try_from(state.config.svn_text_piece_bytes())
    .ok()
    .and_then(std::num::NonZeroUsize::new)
    .unwrap_or(std::num::NonZeroUsize::MIN);
  Exporter::new(records, first, last, format)
    .map(|exporter| exporter.with_text_piece(piece))
    .map_err(|refusal| of_export(&refusal))
}

/// The wire's refusal for the exporter's: a range the repository does not hold in `svn_repos_dump_fs4`'s words (module
/// doc), and records that do not hold together `ContentUnavailable`.
fn of_export(refusal: &MigrationRefusal) -> Refusal {
  match *refusal {
    MigrationRefusal::BadRange { first, last, .. } if first > last => Refusal::BadRequest {
      reason: format!("Start revision {first} is greater than end revision {last}"),
    },
    MigrationRefusal::BadRange { last, youngest, .. } => Refusal::BadRequest {
      reason: format!("End revision {last} is invalid (youngest revision is {youngest})"),
    },
    _ => Refusal::ContentUnavailable,
  }
}

/// The refusal of a step whose job lost a part it made, which no correct use meets.
fn unreachable() -> Refusal {
  Refusal::Unsupported {
    feature: "a dump export step missing what its earlier step made".to_owned(),
  }
}

/// A dump export between its slices (the module doc): what it holds, given back by [`ExportJob::release`] on a refusal
/// or by its drop.
pub(crate) struct ExportJob {
  /// The request it answers.
  request: (u64, RequestId),
  /// Who asked, the repository's owner and the new volume's.
  principal: Principal,
  /// The repository.
  repository: RepositoryId,
  /// The range's first and last revisions.
  range: (u64, u64),
  /// The dump's format.
  format: Format,
  /// The new volume's name.
  name: String,
  /// The walk under way: first metadata-only sizing, then the single fulltext writing pass.
  exporter: Option<Exporter>,
  /// The bytes the walk under way measured or wrote.
  length: u64,
  /// The sizing pass's length (exact for Format 2, tight upper bound for Format 3) and canonical
  /// metadata-and-text-identity digest, once it ended.
  measured: Option<(u64, [u8; 32])>,
  /// The records of the revision the second walk made last.
  stage: Vec<u8>,
  /// How much of the stage the file holds.
  staged_written: usize,
  /// The bytes the file holds.
  written: u64,
  /// The bytes one write takes at most: the copy slice.
  piece: usize,
  /// Whether the second walk ended.
  walked: bool,
  /// The volume, admitted and not yet recorded.
  admitted: Option<Admitted>,
  /// The dump file in it.
  file: InodeNo,
  /// The volume's id: its name's alias's, or minted when it is admitted.
  volume: Option<DbVolumeId>,
  /// The stored text's piece the walk waits for (C2 stage B part 2): fetched through the node's store between slices.
  waiting: Option<Wanted>,
  /// The piece fetched for the walk, held until the slice after the fetch has read it, then let go.
  fetched: Option<Wanted>,
  /// Whether this export fetched any stored text piece through `svn_texts::fetch_piece` (so a drop
  /// after `let_go_fetched` still reclaims any idle cached bytes charged to `ShardBudget`).
  fetched_any: bool,
}

impl Drop for ExportJob {
  fn drop(&mut self) {
    let holds = self.admitted.is_some() || self.fetched.is_some() || self.fetched_any;
    if holds && crate::state::with_state(|s| self.release(s)).is_none() {
      // A task that ended early with the state unreachable (a shutdown): nothing can be given back, and the process's
      // end returns it.
      self.admitted = None;
      self.fetched = None;
      self.fetched_any = false;
    }
  }
}

/// Reclaims idle base-text cache entries when a walk step finishes or refuses so `svn_export` leaves
/// zero cached bytes charged to `ShardBudget` when idle.
fn finish_step(state: &mut ShardState, result: Result<bool, Refusal>) -> Result<bool, Refusal> {
  if !matches!(result, Ok(false)) {
    crate::vcs_store::svn_texts::reclaim_if_idle(state);
  }
  result
}

impl ExportJob {
  /// An export of `range` of `repository` in `format` into a new volume `name` (of id `volume` where its name's alias
  /// minted one), answering `request` of `principal`; nothing walked yet.
  pub(crate) fn new(
    (request, principal): ((u64, RequestId), Principal),
    (repository, range, format): (RepositoryId, (u64, u64), Format),
    (name, volume): (String, Option<DbVolumeId>),
  ) -> ExportJob {
    ExportJob {
      request,
      principal,
      repository,
      range,
      format,
      name,
      exporter: None,
      length: 0,
      measured: None,
      stage: Vec::new(),
      staged_written: 0,
      written: 0,
      piece: 1,
      walked: false,
      admitted: None,
      file: InodeNo(0),
      volume,
      waiting: None,
      fetched: None,
      fetched_any: false,
    }
  }

  /// One slice of the first walk, each revision's records measured, hashed and dropped; `true` once the range is
  /// measured. Reclaims idle base-text cache on walk end or refusal.
  pub(crate) fn measure_step(&mut self, state: &mut ShardState) -> Result<bool, Refusal> {
    let result = self.measure_slice(state);
    finish_step(state, result)
  }

  /// Inner slice implementation for [`Self::measure_step`]: O(rows) metadata-only sizing without
  /// reading or decompressing any file fulltext (`A-955` R3 follow-up #2).
  fn measure_slice(&mut self, state: &mut ShardState) -> Result<bool, Refusal> {
    if self.exporter.is_none() && self.measured.is_none() {
      self.exporter = Some(exporter(state, self.repository, self.range, self.format)?);
    }
    let repository = self.repository;
    let ExportJob {
      exporter: walk,
      length,
      ..
    } = self;
    let walk = walk.as_mut().ok_or_else(unreachable)?;
    let done = sliced(state, |s| {
      let measured = crate::vcs_store::svn_view::with_view(s, (repository, None), |view| {
        walk.measure_step(view.records)
      })
      .ok_or(Refusal::ContentUnavailable)?;
      match measured.map_err(|refusal| of_export(&refusal))? {
        Some(bytes) => {
          *length = length.saturating_add(bytes);
          Ok(None)
        }
        None => Ok(Some(())),
      }
    })?;
    if done.is_none() {
      return Ok(false);
    }
    let digest = self
      .exporter
      .as_ref()
      .ok_or_else(unreachable)?
      .metadata_digest();
    self.measured = Some((self.length, digest));
    self.exporter = None;
    Ok(true)
  }

  /// Admits the volume sized to the sizing pass (its length rounded up to whole chunks, at least
  /// one), makes the dump file empty and owned as the root is, and starts the single writing walk.
  pub(crate) fn prepare(&mut self, state: &mut ShardState) -> Result<(), Refusal> {
    let (length, _) = self.measured.ok_or_else(unreachable)?;
    let chunk = u64::try_from(state.store.content.chunk_bytes().max(1)).unwrap_or(u64::MAX);
    let size = SizeClass::Bounded {
      limit: length.div_ceil(chunk).max(1).saturating_mul(chunk),
    };
    let admitted =
      crate::verbs::admit(state, &self.principal, size, NamePolicy::Exact, false, None)
        .map_err(|reply| crate::verbs::reply_refusal(*reply))?;
    // Held from here, so a refusal below discards it.
    let volume = &mut self.admitted.insert(admitted).volume;
    let store = &mut state.store;
    let vfs = |error: slates_vfs::VfsError| refusal_of_vfs(&error);
    let root = volume.root_inode(store).map_err(vfs)?;
    let file = volume
      .create_file_no(store, root, DUMP_FILE, DUMP_MODE)
      .map_err(vfs)?;
    let owner = volume.stat(store, root).map_err(vfs)?;
    volume
      .chown(store, file, owner.uid, owner.gid)
      .map_err(vfs)?;
    self.file = file;
    self.piece = usize::try_from(state.config.copy_slice_bytes())
      .unwrap_or(usize::MAX)
      .max(1);
    self.exporter = Some(exporter(state, self.repository, self.range, self.format)?);
    self.length = 0;
    Ok(())
  }

  /// One slice of the writing walk, a unit at a time: the stage written into the file a piece at a
  /// time, else the next revision's records staged; `true` once the range is written and matches
  /// the sizing pass's metadata digest and byte-length bound. Reclaims idle base-text cache on walk
  /// end or refusal.
  pub(crate) fn write_step(&mut self, state: &mut ShardState) -> Result<bool, Refusal> {
    let result = self.write_slice(state);
    finish_step(state, result)
  }

  /// Inner slice implementation for [`Self::write_step`].
  fn write_slice(&mut self, state: &mut ShardState) -> Result<bool, Refusal> {
    let (repository, file, piece) = (self.repository, self.file, self.piece);
    let ExportJob {
      exporter: walk,
      length,
      stage,
      staged_written,
      written,
      walked,
      admitted,
      waiting,
      ..
    } = self;
    let (Some(walk), Some(admitted)) = (walk.as_mut(), admitted.as_mut()) else {
      return Err(unreachable());
    };
    let done = sliced(state, |s| {
      if *staged_written < stage.len() {
        let end = stage.len().min(staged_written.saturating_add(piece));
        let bytes = stage.get(*staged_written..end).ok_or_else(unreachable)?;
        let wrote = admitted
          .volume
          .write(&mut s.store, file, *written, bytes)
          .map_err(|error| refusal_of_vfs(&error))?;
        if wrote == 0 {
          // A write that lands nothing would loop for good: the volume's own refusal, which a short write stands for.
          return Err(refusal_of_vfs(&slates_vfs::VfsError::NoSpace));
        }
        *staged_written = staged_written.saturating_add(wrote);
        *written = written.saturating_add(u64::try_from(wrote).unwrap_or(u64::MAX));
        s.count(PIECES_WRITTEN, 1);
        return Ok(None);
      }
      stage.clear();
      *staged_written = 0;
      let exported = crate::vcs_store::svn_view::with_view(s, (repository, None), |view| {
        walk.export(view.records, view.texts, stage)
      })
      .ok_or(Refusal::ContentUnavailable)?;
      match exported.map_err(|refusal| of_export(&refusal))? {
        Exporting::Wrote(_) => {
          *length = length.saturating_add(u64::try_from(stage.len()).unwrap_or(u64::MAX));
          Ok(None)
        }
        Exporting::Waiting(wanted) => {
          *waiting = Some(wanted);
          Ok(Some(()))
        }
        Exporting::Done => {
          *walked = true;
          Ok(Some(()))
        }
      }
    });
    // Let go whatever the slice came to: a refused one read the piece as far as it went.
    let read = self.let_go_fetched(state);
    let done = done?;
    // A walk waiting again for the piece fetched for it would wait for good.
    if read.is_some() && self.waiting == read {
      return Err(Refusal::ContentUnavailable);
    }
    if done.is_none() || self.waiting.is_some() {
      return Ok(false);
    }
    let digest = self
      .exporter
      .as_ref()
      .ok_or_else(unreachable)?
      .metadata_digest();
    self.same_as_measured(state, digest)?;
    Ok(true)
  }

  /// Lets go the piece fetched for the walk, which the slice just run read (C2 stage B part 2): that piece, if any.
  fn let_go_fetched(&mut self, state: &mut ShardState) -> Option<Wanted> {
    let fetched = self.fetched.take()?;
    crate::vcs_store::svn_texts::let_go(state, fetched);
    Some(fetched)
  }

  /// Fetches the stored text's piece the walk waits for through the node's store (C2 stage B part 2), held for the next
  /// slice; a piece the store cannot give refuses the export, since the walk would wait for it again.
  async fn fetch_waited(&mut self) -> Result<(), Refusal> {
    let Some(wanted) = self.waiting.take() else {
      return Ok(());
    };
    if !crate::vcs_store::svn_texts::fetch_piece(self.repository, wanted).await {
      return Err(Refusal::ContentUnavailable);
    }
    self.fetched = Some(wanted);
    self.fetched_any = true;
    Ok(())
  }

  /// Refuses a writing walk whose metadata-and-text-identity digest or byte length differs from the
  /// sizing pass, counted (module doc).
  fn same_as_measured(&self, state: &mut ShardState, digest: [u8; 32]) -> Result<(), Refusal> {
    let matches = self
      .measured
      .is_some_and(|(measured_len, measured_digest)| {
        let length_ok = match self.format {
          Format::Two => self.length == measured_len,
          Format::Three => self.length <= measured_len,
        };
        measured_digest == digest && length_ok && self.written == self.length
      });
    if matches {
      return Ok(());
    }
    state.count(WALKS_DIFFERED, 1);
    Err(Refusal::Unpublished {
      reason: "the repository's revisions changed while they were exported: ask again".to_owned(),
    })
  }

  /// Records the volume, a plain volume of its own, moves it into the registry and publishes it; the reply.
  /// Reclaims idle base-text cache before returning on either publication or refusal.
  pub(crate) fn publish(&mut self, state: &mut ShardState) -> Result<ReplyBody, Refusal> {
    let result = self.publish_volume(state);
    crate::vcs_store::svn_texts::reclaim_if_idle(state);
    self.fetched_any = false;
    result
  }

  /// Inner volume publication for [`Self::publish`].
  fn publish_volume(&mut self, state: &mut ShardState) -> Result<ReplyBody, Refusal> {
    // Minted here, in the atom that records it, unless its name's alias named it: an id minted at `prepare` was the
    // next unrecorded one for every export prepared before the first published, so a second export side by side took
    // the first's id and was refused `AlreadyExists` at its record (measured: the whole history's export of the test
    // below, beside a part's).
    let id = match self.volume {
      Some(id) => id,
      None => fresh_volume_id(state).ok_or_else(crate::verbs::ids_exhausted)?,
    };
    let admitted = self.admitted.take().ok_or_else(unreachable)?;
    let limit = admitted.volume.capacity_bytes();
    let record = VolumeRecord {
      id,
      name: self.name.clone(),
      owner_shard: state.partition,
      policy: PolicyRecord {
        size: crate::verbs::db_size(SizeClass::Bounded { limit }),
        names: slates_db::catalog::NamePolicy::Exact,
        require_locked: false,
        role: Role::Plain,
        live_shipped: false,
        live_holders: None,
        write: None,
        write_version: 0,
        signers: Vec::new(),
      },
      base: BaseRecord::Scratch,
      head: DbSnapshotId::default(),
      epoch: 0,
      referenced_bytes: 0,
      unique_bytes: 0,
      state: VolumeState::Live,
      lease: None,
      owner: self.principal.clone(),
      access: Vec::new(),
      created_ns: state.clock.monotonic_ns(),
      catalog_version: 0,
      taken_over: None,
    };
    let Admitted {
      volume,
      host,
      credits,
    } = admitted;
    let reply = crate::verbs::publish_created_volume(
      state,
      id,
      volume,
      host,
      (
        credits.reservation,
        credits.version,
        credits.metadata,
        credits.lock,
      ),
      record,
    );
    if let ReplyBody::Refused { refusal } = reply {
      return Err(refusal);
    }
    publish_new_volume(state, id)?;
    Ok(ReplyBody::DumpExported {
      id: wire_id(id),
      dump_bytes: self.length,
    })
  }

  /// Gives back what the export holds: the piece fetched for its walk, the volume discarded with its credits, and any
  /// idle base-text cache entries charged to the shard budget.
  pub(crate) fn release(&mut self, state: &mut ShardState) {
    let _ = self.let_go_fetched(state);
    if let Some(admitted) = self.admitted.take() {
      crate::verbs::discard_admitted(state, admitted);
    }
    crate::vcs_store::svn_texts::reclaim_if_idle(state);
    self.fetched_any = false;
  }
}

/// The export's task (module doc): the name's alias reserved where another partition holds the name, the two walks,
/// then the volume recorded and published with the request's completion as one atom, or given back on a refusal; the
/// alias settled and the reply delivered.
async fn run_export(mut job: ExportJob, alias: Option<NameAlias>) {
  let reserved = crate::image::reserve(alias.as_ref()).await;
  let outcome = match &reserved {
    Ok(()) => export_steps(&mut job).await,
    Err(refusal) => Err(refusal.clone()),
  };
  let request = job.request;
  let completed = crate::state::with_state(|s| {
    crate::image::complete(s, request, |s| {
      match outcome.and_then(|()| job.publish(s)) {
        Ok(reply) => reply,
        Err(refusal) => {
          job.release(s);
          refused(refusal)
        }
      }
    })
  });
  let Some((reply, route)) = completed else {
    // The shard's state was unreachable (its shutdown): no record committed, so the client's retry runs the verb again,
    // and the job's drop gives back what it made.
    return;
  };
  let made = matches!(reply, ReplyBody::DumpExported { .. });
  crate::image::settle(alias, reserved, made).await;
  // The completion is recorded: a reply the state cannot deliver now is counted lost here, and the client's retry
  // reads the recorded one.
  crate::state::with_state_counted(|s| crate::image::deliver(s, reply, route));
}

/// The export's slices: the first walk measuring the range, the volume admitted exactly, then the second walk writing
/// it, each slice a step of the shard and a yield between them.
async fn export_steps(job: &mut ExportJob) -> Result<(), Refusal> {
  while !with(|s| job.measure_step(s))? {
    job.fetch_waited().await?;
    slates_rt::futures::yield_now().await;
  }
  with(|s| job.prepare(s))?;
  while !with(|s| job.write_step(s))? {
    job.fetch_waited().await?;
    slates_rt::futures::yield_now().await;
  }
  Ok(())
}

#[cfg(test)]
mod single_read_tests {
  use std::collections::BTreeMap;
  use std::time::Duration;

  use slates_db::catalog::RepositoryId;
  use slates_ipc::protocol::Refusal;
  use slates_svn::commit::record::Record;
  use slates_svn::dump::Format;
  use slates_wire::request::RequestId;

  use super::{ExportJob, WALKS_DIFFERED};
  use crate::repository::svn_commit::tests::on;
  use crate::vcs_store::svn_import::tests::owner;

  /// Shape: synthetic origin for export single-read non-vacuity test requests.
  const ORIGIN: u64 = 9;
  /// Shape: slice loop safety bound for unit tests.
  const MAX_SLICES: usize = 1 << 16;
  /// Shape: generous hang-guard timeout for shard task completion in debug builds.
  const TEST_WAIT: Duration = Duration::from_secs(60);

  fn piece_fetched() -> u64 {
    on(|state| {
      state
        .refusals
        .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
        .copied()
        .unwrap_or(0)
    })
  }

  fn new_job(id: RepositoryId, format: Format, name: &str) -> ExportJob {
    ExportJob::new(
      ((ORIGIN, RequestId::from_word(1)), owner()),
      (id, (0, 1), format),
      (name.to_owned(), None),
    )
  }

  async fn run_single_export(id: RepositoryId, format: Format, name: &str) -> (u64, u64, Vec<u8>) {
    let mut job = new_job(id, format, name);
    let before_measure = piece_fetched();
    for _ in 0..MAX_SLICES {
      if on(|state| job.measure_step(state)).unwrap() {
        break;
      }
      assert!(
        job.waiting.is_none(),
        "metadata-only Walk 1 must never wait on stored text pieces"
      );
    }
    let walk1_fetches = piece_fetched().saturating_sub(before_measure);
    on(|state| job.prepare(state)).unwrap();
    let before_write = piece_fetched();
    for _ in 0..MAX_SLICES {
      if on(|state| job.write_step(state)).unwrap() {
        break;
      }
      job.fetch_waited().await.unwrap();
    }
    let walk2_fetches = piece_fetched().saturating_sub(before_write);
    let dump = on(|state| {
      let volume = &job.admitted.as_ref().unwrap().volume;
      let mut buf = vec![0u8; usize::try_from(job.written).unwrap()];
      let read = volume.read(&state.store, job.file, 0, &mut buf).unwrap();
      buf.truncate(read);
      job.release(state);
      buf
    });
    (walk1_fetches, walk2_fetches, dump)
  }

  /// A-955 R3 follow-up #2 (non-vacuity single fulltext read for `svn_export`): Do export a
  /// 200 KiB stored text held only on disk in both Format 2 and Format 3, and also mutate r0
  /// revprops between sizing and writing in Format 3. Expect: Walk 1 performs 0 store fetches for
  /// both formats, Walk 2 fetches each `WINDOW_LIMIT` piece strictly ONCE (2 fetches for 200 KiB,
  /// not 4), emitted dumps contain the exact payload, and mid-export mutation still triggers
  /// `Refusal::Unpublished` + `WALKS_DIFFERED`.
  #[test]
  fn t_a955_svn_export_reads_stored_fulltexts_once() {
    let bytes = crate::test_store::noise(200 << 10);
    let expected_once = u64::try_from(
      bytes
        .len()
        .div_ceil(usize::try_from(slates_svn::svndiff::WINDOW_LIMIT).unwrap()),
    )
    .unwrap();
    let (_store, daemon, id) =
      crate::test_store::a_text_only_the_store_holds(&owner(), "stored", &bytes);
    let (r2, r3, f3_refused, walks_differed) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let r2 = run_single_export(id, Format::Two, "once-f2").await;
        let r3 = run_single_export(id, Format::Three, "once-f3").await;

        // Verify Format 3 WALKS_DIFFERED safety oracle after revprop mutation between Walk 1 & 2.
        let mut job = new_job(id, Format::Three, "mut-f3");
        while !on(|state| job.measure_step(state)).unwrap() {}
        let changed = Record::RevisionProperties {
          revision: 0,
          properties: BTreeMap::from([(b"svn:log".to_vec(), b"mutated f3".to_vec())]),
        };
        assert_eq!(
          crate::repository::svn_commit::land_record((&owner(), id), changed).await,
          Some(Ok(()))
        );
        on(|state| job.prepare(state)).unwrap();
        let mut outcome = Ok(false);
        for _ in 0..MAX_SLICES {
          outcome = on(|state| job.write_step(state));
          match outcome {
            Ok(true) | Err(_) => break,
            Ok(false) => job.fetch_waited().await.unwrap(),
          }
        }
        let wd = on(|state| {
          job.release(state);
          state.refusals.get(WALKS_DIFFERED).copied().unwrap_or(0)
        });
        (
          r2,
          r3,
          matches!(outcome, Err(Refusal::Unpublished { .. })),
          wd,
        )
      },
      TEST_WAIT,
    );
    daemon.stop();
    assert_eq!(r2.0, 0, "Format 2 Walk 1 must read 0 fulltext pieces");
    assert_eq!(
      r2.1, expected_once,
      "Format 2 Walk 2 must fetch each stored text piece once (got {}, expected {expected_once})",
      r2.1
    );
    assert!(
      r2.2.windows(bytes.len()).any(|w| w == bytes.as_slice()),
      "Format 2 dump must contain exact stored payload"
    );
    assert_eq!(r3.0, 0, "Format 3 Walk 1 must read 0 fulltext pieces");
    assert_eq!(
      r3.1, expected_once,
      "Format 3 Walk 2 must fetch each stored text piece once (got {}, expected {expected_once})",
      r3.1
    );
    assert!(
      r3.2.windows(1024).any(|w| w == &bytes[..1024])
        && r3
          .2
          .windows(1024)
          .any(|w| w == &bytes[bytes.len() - 1024..]),
      "Format 3 dump must contain exact stored payload windows"
    );
    assert!(
      f3_refused,
      "Format 3 must refuse Unpublished after mid-export mutation"
    );
    assert_eq!(walks_differed, 1, "WALKS_DIFFERED must increment once");
  }
}
