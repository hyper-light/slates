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
//!    provable upper bound (`max_svndiff0_len`) for format 3 alongside a canonical BLAKE3 metadata-and-text-identity
//!    digest. Format 2 admits its exact chunk-rounded volume upfront; format 3 admits incrementally by whole chunks
//!    during the writing pass (capped at the upper bound and live shard budget) and seals to its exact written dump
//!    length rounded up to whole chunks (at least one, §4.5) before publication.
//! 2. The writing pass (`Exporter::export`) reads every file fulltext ONCE and writes each revision's records into
//!    `DUMP_FILE` a copy slice at a time (`DaemonConfig::copy_slice_bytes`), verifying every format 2 file's MD5/SHA-1
//!    via `dump::Writer` (while format 3 relies on the changeset store's BLAKE3 content integrity) and comparing its
//!    canonical metadata-and-text-identity digest and byte length against the sizing pass. Any concurrent
//!    revision/property/node change is refused `Unpublished`, counted ([`WALKS_DIFFERED`]), and nothing is published;
//!    ask again. The volume's record, its publication and the request's completion are one atom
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
  /// The sizing pass's length (exact for Format 2, provable upper bound for Format 3) and canonical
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

/// Chunk size of `state`'s content store in bytes (at least 1).
fn chunk_bytes(state: &ShardState) -> u64 {
  u64::try_from(state.store.content.chunk_bytes().max(1)).unwrap_or(u64::MAX)
}

/// Rounds `length` up to whole `chunk`-byte chunks, at least one chunk (§4.5).
fn chunk_rounded(length: u64, chunk: u64) -> u64 {
  length.div_ceil(chunk).max(1).saturating_mul(chunk)
}

/// Refusal when the repository changed between the sizing and writing walks.
fn walks_differed() -> Refusal {
  Refusal::Unpublished {
    reason: "the repository's revisions changed while they were exported: ask again".to_owned(),
  }
}

/// Writes one copy-slice piece of `stage[*staged_written..]` into `file` of `admitted`, growing a
/// format-3 export's bounded admission incrementally by whole chunks up to `measured_len` (an
/// overshoot means revisions changed between walks and refuses `Unpublished`).
fn write_staged_piece(
  state: &mut ShardState,
  admitted: &mut Admitted,
  (file, piece, measured_len): (InodeNo, usize, u64),
  stage: &[u8],
  (staged_written, written): (&mut usize, &mut u64),
) -> Result<(), Refusal> {
  let end = stage.len().min(staged_written.saturating_add(piece));
  let bytes = stage.get(*staged_written..end).ok_or_else(unreachable)?;
  let next_written = written.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
  if next_written > measured_len {
    state.count(WALKS_DIFFERED, 1);
    return Err(walks_differed());
  }
  let needed = chunk_rounded(next_written, chunk_bytes(state));
  if needed > admitted.volume.capacity_bytes() {
    crate::verbs::resize_admitted(state, admitted, needed)?;
  }
  let wrote = admitted
    .volume
    .write(&mut state.store, file, *written, bytes)
    .map_err(|error| refusal_of_vfs(&error))?;
  if wrote == 0 {
    // A write that lands nothing would loop for good: the volume's own refusal, which a short write stands for.
    return Err(refusal_of_vfs(&slates_vfs::VfsError::NoSpace));
  }
  *staged_written = staged_written.saturating_add(wrote);
  *written = written.saturating_add(u64::try_from(wrote).unwrap_or(u64::MAX));
  state.count(PIECES_WRITTEN, 1);
  Ok(())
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

  /// Admits the volume (for Format 2 sized to its exact chunk-rounded dump length; for Format 3
  /// initialized at one chunk and grown incrementally by whole chunks as delta bytes are written
  /// before sealing to the exact written chunk-rounded length on publish), makes the dump file
  /// empty and owned as the root is, and starts the single writing walk.
  pub(crate) fn prepare(&mut self, state: &mut ShardState) -> Result<(), Refusal> {
    let (length, _) = self.measured.ok_or_else(unreachable)?;
    let chunk = chunk_bytes(state);
    let limit = match self.format {
      Format::Two => chunk_rounded(length, chunk),
      Format::Three => chunk,
    };
    let size = SizeClass::Bounded { limit };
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
    let (measured_len, _) = self.measured.ok_or_else(unreachable)?;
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
        write_staged_piece(
          s,
          admitted,
          (file, piece, measured_len),
          stage,
          (staged_written, written),
        )?;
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
    Err(walks_differed())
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
    let final_limit = chunk_rounded(self.written, chunk_bytes(state));
    {
      let admitted = self.admitted.as_mut().ok_or_else(unreachable)?;
      if admitted.volume.capacity_bytes() != final_limit {
        crate::verbs::resize_admitted(state, admitted, final_limit)?;
      }
    }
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

  /// Builds a Format 2 dump containing one `size`-byte noise file followed by `edits` 1-byte
  /// modifications so fulltext sum is `(edits + 1) * size` while Format 3 deltas stay ~1 file.
  fn build_edited_dump(edits: u64, size: usize) -> Vec<u8> {
    use slates_svn::dump::{
      Event, NodeAction, NodeHeader, Property, PropertySection, RevisionHeader, TextSection, Uuid,
      Writer, section_len,
    };
    use slates_svn::index::NodeKind;

    let uuid = Uuid::parse(b"00000000-0000-4000-8000-000000000955").unwrap();
    let mut writer = Writer::new();
    let mut out = Vec::new();
    let empty_props = section_len(std::iter::empty::<Property<'_>>()).unwrap();
    writer.write(&Event::Format(Format::Two), &mut out).unwrap();
    writer.write(&Event::Uuid(uuid), &mut out).unwrap();

    let write_rev = |w: &mut Writer, buf: &mut Vec<u8>, rev: u64| {
      let date = format!("2026-12-07T00:00:{:02}.000000Z", rev % 60);
      let prop = Property::Set {
        name: b"svn:date",
        value: date.as_bytes(),
      };
      let plen = section_len([prop]).unwrap();
      w.write(
        &Event::Revision(RevisionHeader {
          number: rev,
          properties: Some(plen),
        }),
        buf,
      )
      .unwrap();
      w.write(&Event::Property(prop), buf).unwrap();
      w.write(&Event::PropertiesEnd, buf).unwrap();
    };
    let write_file = |w: &mut Writer, buf: &mut Vec<u8>, action: NodeAction, data: &[u8]| {
      let props = (action == NodeAction::Add).then_some(PropertySection {
        delta: false,
        length: empty_props,
      });
      w.write(
        &Event::Node(NodeHeader {
          path: b"trunk/blob.bin".to_vec(),
          kind: Some(NodeKind::File),
          action,
          copy_from: None,
          properties: props,
          text: Some(TextSection {
            delta: None,
            md5: None,
            sha1: None,
            length: u64::try_from(data.len()).unwrap(),
          }),
        }),
        buf,
      )
      .unwrap();
      if action == NodeAction::Add {
        w.write(&Event::PropertiesEnd, buf).unwrap();
      }
      w.write(&Event::Text(data), buf).unwrap();
      w.write(&Event::TextEnd, buf).unwrap();
    };

    write_rev(&mut writer, &mut out, 0);
    let mut payload = crate::test_store::noise(size);
    write_rev(&mut writer, &mut out, 1);
    writer
      .write(
        &Event::Node(NodeHeader {
          path: b"trunk".to_vec(),
          kind: Some(NodeKind::Directory),
          action: NodeAction::Add,
          copy_from: None,
          properties: Some(PropertySection {
            delta: false,
            length: empty_props,
          }),
          text: None,
        }),
        &mut out,
      )
      .unwrap();
    writer.write(&Event::PropertiesEnd, &mut out).unwrap();
    write_file(&mut writer, &mut out, NodeAction::Add, &payload);

    for rev in 2..=(edits + 1) {
      let idx = usize::try_from(rev).unwrap().wrapping_mul(4099) % size;
      payload[idx] = payload[idx].wrapping_add(1);
      write_rev(&mut writer, &mut out, rev);
      write_file(&mut writer, &mut out, NodeAction::Change, &payload);
    }
    writer.finish().unwrap();
    out
  }

  /// Runs a full `ExportJob` (Walk 1 -> prepare -> Walk 2 -> publish) on the current shard,
  /// returning `(dump_bytes, volume_capacity, measured_bound, walk1_fetches)` or releasing on error.
  async fn export_and_publish(
    id: RepositoryId,
    last: u64,
    format: Format,
    name: &str,
    req_seq: u32,
  ) -> Result<(u64, u64, u64, u64), Refusal> {
    let mut job = ExportJob::new(
      ((ORIGIN, RequestId::from_word(u64::from(req_seq))), owner()),
      (id, (0, last), format),
      (name.to_owned(), None),
    );
    let before_measure = piece_fetched();
    for _ in 0..MAX_SLICES {
      match on(|state| job.measure_step(state)) {
        Ok(true) => break,
        Ok(false) => assert!(job.waiting.is_none()),
        Err(refusal) => {
          on(|state| job.release(state));
          return Err(refusal);
        }
      }
    }
    let walk1_fetches = piece_fetched().saturating_sub(before_measure);
    let measured_bound = job.measured.map_or(0, |(len, _)| len);
    if let Err(refusal) = on(|state| job.prepare(state)) {
      on(|state| job.release(state));
      return Err(refusal);
    }
    for _ in 0..MAX_SLICES {
      match on(|state| job.write_step(state)) {
        Ok(true) => break,
        Ok(false) => {
          if let Err(refusal) = job.fetch_waited().await {
            on(|state| job.release(state));
            return Err(refusal);
          }
        }
        Err(refusal) => {
          on(|state| job.release(state));
          return Err(refusal);
        }
      }
    }
    let published = on(|state| match job.publish(state) {
      Ok(slates_ipc::protocol::ReplyBody::DumpExported { dump_bytes, .. }) => {
        let vol = state
          .db
          .partition()
          .volume_by_name(name)
          .expect("published export record");
        let handle = state.by_id[&vol.id];
        let cap = state.volumes.get(handle).unwrap().volume.capacity_bytes();
        assert_eq!(
          vol.policy.size,
          slates_db::catalog::SizeClass::Bounded { limit: cap }
        );
        Ok((dump_bytes, cap))
      }
      Ok(other) => panic!("unexpected publish reply: {other:?}"),
      Err(refusal) => {
        job.release(state);
        Err(refusal)
      }
    })?;
    Ok((published.0, published.1, measured_bound, walk1_fetches))
  }

  /// Reserves a filler claim leaving `admittable_bytes` admittable on this shard (immune to the
  /// daemon's background pressure sampler, unlike `budget.set_hold`).
  fn reserve_filler_leaving(
    state: &mut crate::state::ShardState,
    admittable_bytes: u64,
  ) -> Option<slates_mem::budget::Reservation> {
    let avail = state.store.admittable();
    let take = avail.saturating_sub(admittable_bytes);
    let res = (take > 0).then(|| state.store.reserve(take).expect("filler reserve"));
    assert_eq!(state.store.admittable(), admittable_bytes);
    res
  }

  /// Snapshot of shard byte, version, metadata, and retained commitments for leak assertions.
  fn budget_snapshot(state: &crate::state::ShardState) -> (u64, u64, u64, u64, usize) {
    (
      state.store.budget.committed(),
      state.store.versions.committed(),
      state.store.metadata.committed(),
      state.store.budget.retained(),
      state.vcs_stores.svn_pieces_held(),
    )
  }

  /// W6-SVN R1 Blocker #1 (Format 3 exact chunk-rounded admission & zero false-positive
  /// `BudgetExceeded`): Do import a 256 KiB file edited 10 times (fulltext sum > 2.8 MiB, Format 3
  /// delta dump ~268 KiB -> 2 chunks = 512 KiB) on an 8 MiB shard, hold filler capacity so shard
  /// `admittable()` is 1 MiB (`actual_dump_chunks <= admittable < fulltext_sum`), and run Format 2
  /// and Format 3 exports; then narrow `admittable()` to 1 chunk (`< actual_dump_chunks`) and run
  /// Format 3 again. Expect: Format 2 refuses `BudgetExceeded` with 0 leaked credits; Format 3
  /// succeeds under the 1 MiB budget with `0` Walk-1 text reads, exact `capacity_bytes ==
  /// chunk_rounded(dump_bytes)`, and exact committed byte delta `== capacity_bytes` (NOT
  /// `fulltext_sum`); and under the 1-chunk budget Format 3 refuses `BudgetExceeded` cleanly with
  /// 0 leaked bytes, versions, metadata, or retained cache bytes.
  #[test]
  fn t_w6_r1_format3_export_admits_exact_chunks_and_succeeds_under_tight_budget() {
    /// Shape: number of 1-byte edits so fulltext sum exceeds 10x the Format 3 delta dump.
    const EDITS: u64 = 10;
    /// Shape: 256 KiB payload matching one chunk window so edits push Format 3 to 2 chunks.
    const PAYLOAD_BYTES: usize = 256 << 10;
    /// Shape: 64 MiB shard reserve so import succeeds while filler reservations stay small and deterministic.
    const SHARD_RESERVE: u64 = 64 << 20;
    /// Shape: 4-chunk tight budget (1 MiB) strictly between Format 3 actual (2 chunks) and fulltext sum (> 11 chunks).
    const TIGHT_CHUNKS: u64 = 4;

    let dump = build_edited_dump(EDITS, PAYLOAD_BYTES);
    let (_store, daemon) = crate::test_store::audit_daemon_stored_configured(|config| {
      config.reserve_per_shard = SHARD_RESERVE;
    });
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let (id, _) = crate::vcs_store::svn_import::tests::subversion("edits").await;
        let (loaded, _) = crate::vcs_store::svn_import::tests::imported(id, &dump).await;
        assert!(loaded.is_ok(), "{loaded:?}");
        let last = EDITS + 1;
        let chunk = on(|state| super::chunk_bytes(state));
        let tight_budget = TIGHT_CHUNKS.saturating_mul(chunk);

        // Drain any background releases left by `imported` before measuring export budget deltas.
        for _ in 0..MAX_SLICES {
          if !on(crate::verbs::step_destroys) {
            break;
          }
          slates_rt::futures::yield_now().await;
        }
        on(|state| {
          let _ = crate::vcs_store::svn_view::with_view(state, (id, None), |_| ());
          let _ = crate::verbs::publish_shard(state);
        });
        let (filler1, baseline) = on(|state| {
          let filler = reserve_filler_leaving(state, tight_budget);
          (filler, budget_snapshot(state))
        });

        // Format 2 exceeds the 1 MiB tight budget and must refuse cleanly with zero leaks.
        let f2 = export_and_publish(id, last, Format::Two, "f2-tight", 1).await;
        assert!(
          matches!(f2, Err(Refusal::BudgetExceeded { .. })),
          "Format 2 must refuse BudgetExceeded under 1 MiB budget (got {f2:?})"
        );
        assert_eq!(on(|state| budget_snapshot(state)), baseline);

        // Format 3 fits easily inside 1 MiB even though Walk 1's upper bound exceeds 2.8 MiB!
        let (dump_bytes, cap, measured_bound, walk1_fetches) =
          export_and_publish(id, last, Format::Three, "f3-tight", 2)
            .await
            .expect("Format 3 must succeed when actual_dump <= admittable < fulltext_sum");
        let expected_cap = super::chunk_rounded(dump_bytes, chunk);
        let after_f3 = on(|state| budget_snapshot(state));
        assert_eq!(walk1_fetches, 0, "Format 3 Walk 1 must read 0 fulltexts");
        assert!(
          measured_bound > tight_budget,
          "non-vacuity: Walk 1 upper bound ({measured_bound}) must exceed tight budget ({tight_budget})"
        );
        assert_eq!(
          cap, expected_cap,
          "Format 3 volume capacity must equal exact written dump rounded up to chunks"
        );
        assert_eq!(
          after_f3.0.saturating_sub(baseline.0),
          expected_cap,
          "permanently committed bytes must equal exact chunk-rounded dump length (baseline={baseline:?} after_f3={after_f3:?})"
        );
        assert!(
          after_f3.0.saturating_sub(baseline.0) < measured_bound / 4,
          "Format 3 must not permanently reserve fulltext upper bound"
        );
        assert_eq!(
          after_f3.3, baseline.3,
          "idle cache retention must return to 0 delta"
        );
        assert_eq!(after_f3.4, 0, "no fetched pieces left pinned");

        // Now tighten below actual Format 3 size (1 chunk < 2 chunks): must refuse cleanly with 0 leaks.
        let (filler2, before_too_tight) = on(|state| {
          let filler = reserve_filler_leaving(state, chunk);
          (filler, budget_snapshot(state))
        });
        let f3_too_tight = export_and_publish(id, last, Format::Three, "f3-too-tight", 3).await;
        assert!(
          matches!(f3_too_tight, Err(Refusal::BudgetExceeded { .. })),
          "Format 3 exceeding admittable must refuse BudgetExceeded (got {f3_too_tight:?})"
        );
        assert_eq!(
          on(|state| budget_snapshot(state)),
          before_too_tight,
          "mid-write Format 3 BudgetExceeded must leak 0 bytes, versions, metadata, or retained cache"
        );
        on(|state| {
          if let Some(res) = filler2 {
            state.store.budget.release(res);
          }
          if let Some(res) = filler1 {
            state.store.budget.release(res);
          }
        });
      },
      TEST_WAIT,
    );
    daemon.stop();
  }

  /// Builds a Format 2 dump with `trunk/a.bin` (`file1_size`, edited `edits` times) followed by a
  /// final revision adding `trunk/b.bin` (`file2_size`), so Format 3 Walk 2 fetches historical
  /// `a.bin` pieces into `Pieces::cached` during chunk 1 before `b.bin` crosses into chunk 2.
  fn build_starve_dump(edits: u64, file1_size: usize, file2_size: usize) -> Vec<u8> {
    use slates_svn::dump::{
      Event, NodeAction, NodeHeader, Property, PropertySection, RevisionHeader, TextSection, Uuid,
      Writer, section_len,
    };
    use slates_svn::index::NodeKind;

    let uuid = Uuid::parse(b"00000000-0000-4000-8000-000000000956").unwrap();
    let mut writer = Writer::new();
    let mut out = Vec::new();
    let empty_props = section_len(std::iter::empty::<Property<'_>>()).unwrap();
    writer.write(&Event::Format(Format::Two), &mut out).unwrap();
    writer.write(&Event::Uuid(uuid), &mut out).unwrap();

    let write_rev = |w: &mut Writer, buf: &mut Vec<u8>, rev: u64| {
      let date = format!("2026-12-07T00:00:{:02}.000000Z", rev % 60);
      let prop = Property::Set {
        name: b"svn:date",
        value: date.as_bytes(),
      };
      let plen = section_len([prop]).unwrap();
      w.write(
        &Event::Revision(RevisionHeader {
          number: rev,
          properties: Some(plen),
        }),
        buf,
      )
      .unwrap();
      w.write(&Event::Property(prop), buf).unwrap();
      w.write(&Event::PropertiesEnd, buf).unwrap();
    };
    let write_file =
      |w: &mut Writer, buf: &mut Vec<u8>, path: &[u8], action: NodeAction, data: &[u8]| {
        let props = (action == NodeAction::Add).then_some(PropertySection {
          delta: false,
          length: empty_props,
        });
        w.write(
          &Event::Node(NodeHeader {
            path: path.to_vec(),
            kind: Some(NodeKind::File),
            action,
            copy_from: None,
            properties: props,
            text: Some(TextSection {
              delta: None,
              md5: None,
              sha1: None,
              length: u64::try_from(data.len()).unwrap(),
            }),
          }),
          buf,
        )
        .unwrap();
        if action == NodeAction::Add {
          w.write(&Event::PropertiesEnd, buf).unwrap();
        }
        w.write(&Event::Text(data), buf).unwrap();
        w.write(&Event::TextEnd, buf).unwrap();
      };

    write_rev(&mut writer, &mut out, 0);
    let mut first = crate::test_store::noise(file1_size);
    let mut second = crate::test_store::noise(file2_size);
    for byte in &mut second {
      *byte ^= 0x5a;
    }
    write_rev(&mut writer, &mut out, 1);
    writer
      .write(
        &Event::Node(NodeHeader {
          path: b"trunk".to_vec(),
          kind: Some(NodeKind::Directory),
          action: NodeAction::Add,
          copy_from: None,
          properties: Some(PropertySection {
            delta: false,
            length: empty_props,
          }),
          text: None,
        }),
        &mut out,
      )
      .unwrap();
    writer.write(&Event::PropertiesEnd, &mut out).unwrap();
    write_file(
      &mut writer,
      &mut out,
      b"trunk/a.bin",
      NodeAction::Add,
      &first,
    );

    for rev in 2..=(edits + 1) {
      let idx = usize::try_from(rev).unwrap().wrapping_mul(4099) % file1_size;
      first[idx] = first[idx].wrapping_add(1);
      write_rev(&mut writer, &mut out, rev);
      write_file(
        &mut writer,
        &mut out,
        b"trunk/a.bin",
        NodeAction::Change,
        &first,
      );
    }
    write_rev(&mut writer, &mut out, edits + 2);
    write_file(
      &mut writer,
      &mut out,
      b"trunk/b.bin",
      NodeAction::Add,
      &second,
    );
    writer.finish().unwrap();
    out
  }

  /// Looks up the offset-0 [`slates_svn::reads::Wanted`] text identity for `path` at `rev` in repository `id`.
  fn wanted_at(id: RepositoryId, path: &str, rev: u64) -> slates_svn::reads::Wanted {
    let text = on(|state| {
      crate::vcs_store::svn_view::with_view(state, (id, None), |view| {
        view
          .records
          .index()
          .node(path, rev)
          .ok()
          .flatten()
          .and_then(|node| node.text())
      })
      .flatten()
    })
    .expect("revision file text");
    slates_svn::reads::Wanted {
      text: text.identity,
      offset: 0,
    }
  }

  /// Populates `Pieces::cached` with `cached_wanted` (non-vacuity: retained bytes strictly rise)
  /// while a sibling piece remains pinned, then verifies `verbs::admit` and `verbs::resize` both
  /// evict unpinned `Pieces::cached` instead of refusing `BudgetExceeded` and leave the sibling
  /// pinned piece untouched.
  async fn verify_admit_and_resize_reclaim_unpinned_cache(
    id: RepositoryId,
    cached_wanted: slates_svn::reads::Wanted,
    chunk: u64,
    two_chunks: u64,
  ) {
    use slates_ipc::protocol::{NamePolicy, ReplyBody, RequestBody, SizeClass};
    let retained_before = on(|state| state.store.budget.retained());
    let temp = crate::vcs_store::svn_view::FetchedPiece::fetch(id, cached_wanted)
      .await
      .expect("fetch piece to populate Pieces::cached");
    drop(temp);
    assert!(
      on(|state| state.store.budget.retained()) > retained_before,
      "non-vacuity: demoted piece must charge unpinned retention in Pieces::cached"
    );

    // Bounded admission of the exact 2-chunk budget must succeed by evicting unpinned cache.
    let admitted = on(|state| {
      crate::verbs::admit(
        state,
        &owner(),
        SizeClass::Bounded { limit: two_chunks },
        NamePolicy::Exact,
        false,
        None,
      )
    })
    .expect("verbs::admit must evict unpinned Pieces::cached instead of refusing BudgetExceeded");
    on(|state| {
      assert_eq!(state.vcs_stores.svn_pieces_held(), 1);
      crate::verbs::discard_admitted(state, admitted);
    });

    // Publish a 1-chunk bounded volume, repopulate Pieces::cached, and resize to 2 chunks.
    let created = on(|state| {
      crate::verbs::dispatch(
        state,
        0,
        &owner(),
        RequestBody::Create {
          name: "resize-starve-check".to_owned(),
          size: SizeClass::Bounded { limit: chunk },
          names: NamePolicy::Exact,
          require_locked: false,
          base: None,
        },
      )
    });
    let ReplyBody::Created { id: vol_id } = created else {
      panic!("expected Created, got {created:?}");
    };
    on(|state| {
      let mapped = state.store.reserve(chunk).expect("map remaining chunk");
      state.store.budget.release(mapped);
    });
    let temp2 = crate::vcs_store::svn_view::FetchedPiece::fetch(id, cached_wanted)
      .await
      .expect("repopulate Pieces::cached before resize");
    drop(temp2);
    assert!(
      on(|state| state.store.budget.retained()) > retained_before,
      "non-vacuity: Pieces::cached must hold retained bytes before verbs::resize"
    );
    let resized = on(|state| {
      crate::verbs::dispatch(
        state,
        0,
        &owner(),
        RequestBody::Resize {
          volume: vol_id,
          size: SizeClass::Bounded { limit: two_chunks },
        },
      )
    });
    assert!(
      matches!(resized, ReplyBody::Resized),
      "verbs::resize must evict unpinned Pieces::cached instead of refusing BudgetExceeded (got {resized:?})"
    );
    on(|state| assert_eq!(state.vcs_stores.svn_pieces_held(), 1));
    let _ = on(|state| {
      crate::verbs::dispatch(state, 0, &owner(), RequestBody::Destroy { volume: vol_id })
    });
    for _ in 0..MAX_SLICES {
      if !on(crate::verbs::step_destroys) {
        break;
      }
      slates_rt::futures::yield_now().await;
    }
  }

  /// W6-SVN R2 P2 Blocker (unpinned `Pieces::cached` must never self-starve Format 3
  /// `resize_admitted`, `verbs::admit`, or `verbs::resize`, even while a sibling piece is pinned):
  /// Do import a 2-file history (`trunk/a.bin` 100 KiB edited 10 times + `trunk/b.bin` 200 KiB,
  /// Format 3 dump ~310 KiB -> exact 2 chunks = 512 KiB), leave exact 2-chunk mapped extent
  /// headroom (`budget.admittable() == 512 KiB`), pin rev 1's `trunk/a.bin` piece in
  /// `svn_pieces.pinned` (`pinned_is_empty() == false`), and run Format 3 `ExportDump`, then
  /// verify `verbs::admit` and `verbs::resize` under the same pinned-sibling + cached-retention
  /// pressure. Expect: Format 3 `ExportDump`, `verbs::admit`, and `verbs::resize` all succeed by
  /// evicting ONLY unpinned `Pieces::cached`, leaving the sibling pinned piece intact until
  /// released and zero leaked bytes or retained cache once idle.
  #[test]
  fn t_w6_r2_format3_export_evicts_unpinned_cache_even_with_pinned_sibling() {
    /// Shape: 10 edits of `a.bin` so Walk 2 demotes historical fulltexts into `Pieces::cached`.
    const EDITS: u64 = 10;
    /// Shape: 100 KiB `a.bin` matching `svndiff::WINDOW_LIMIT` so one cached piece eats ~100 KiB.
    const FILE1_BYTES: usize = 100 << 10;
    /// Shape: 200 KiB `b.bin` so the final revision pushes Format 3 across chunk 1 into chunk 2.
    const FILE2_BYTES: usize = 200 << 10;
    /// Shape: 64 MiB shard reserve so import succeeds while filler leaves exact 2-chunk headroom.
    const SHARD_RESERVE: u64 = 64 << 20;
    /// Shape: exact 2 chunks (512 KiB) matching `chunk_rounded(dump_bytes)` with zero extra slack.
    const EXACT_CHUNKS: u64 = 2;

    let dump = build_starve_dump(EDITS, FILE1_BYTES, FILE2_BYTES);
    let (_store, daemon) = crate::test_store::audit_daemon_stored_configured(|config| {
      config.reserve_per_shard = SHARD_RESERVE;
    });
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let (id, _) = crate::vcs_store::svn_import::tests::subversion("starve").await;
        let (loaded, _) = crate::vcs_store::svn_import::tests::imported(id, &dump).await;
        assert!(loaded.is_ok(), "{loaded:?}");
        let last = EDITS + 2;
        let chunk = on(|state| super::chunk_bytes(state));
        let exact_two_chunks = EXACT_CHUNKS.saturating_mul(chunk);

        on(|state| {
          let _ = crate::vcs_store::svn_view::with_view(state, (id, None), |_| ());
          let _ = crate::verbs::publish_shard(state);
        });
        for _ in 0..MAX_SLICES {
          let busy = on(|state| {
            let destroying = crate::verbs::step_destroys(state);
            if state.image_encoder.cut_is_in_flight() {
              let _ = crate::content_holder::image_catch_up_slice(state);
            }
            let _ = crate::vcs_store::svn_view::with_view(state, (id, None), |_| ());
            if !state.image_encoder.cut_is_in_flight() && state.vcs_stores.held_charged > 0 {
              let _ = crate::verbs::publish_shard(state);
            }
            crate::content_holder::charge_held(state);
            destroying
              || state.image_encoder.cut_is_in_flight()
              || state.vcs_stores.held_charged > 0
          });
          if !busy {
            break;
          }
          slates_rt::futures::yield_now().await;
        }
        let (filler, baseline) = on(|state| {
          assert_eq!(
            state.vcs_stores.held_charged, 0,
            "non-vacuity: import image cut must be drained before taking budget baseline"
          );
          let full_avail = state.store.admittable();
          let mapped = state.store.reserve(full_avail).expect("map shard extents");
          state.store.budget.release(mapped);
          let filler = reserve_filler_leaving(state, exact_two_chunks);
          assert_eq!(
            state.store.budget.admittable(),
            exact_two_chunks,
            "non-vacuity: shard must have mapped extent headroom so Pieces::insert_cached caches pieces"
          );
          (filler, budget_snapshot(state))
        });

        // Hold a sibling piece pinned throughout the export so `pinned_is_empty()` stays false.
        let sibling_wanted = wanted_at(id, "/trunk/a.bin", 1);
        let sibling = crate::vcs_store::svn_view::FetchedPiece::fetch(id, sibling_wanted)
          .await
          .expect("pin sibling piece");
        assert_eq!(on(|state| state.vcs_stores.svn_pieces_held()), 1);

        let (dump_bytes, cap, measured_bound, walk1_fetches) =
          export_and_publish(id, last, Format::Three, "f3-exact-2-chunks", 1)
            .await
            .expect(
              "Format 3 must evict unpinned Pieces::cached and succeed at exact 2-chunk budget",
            );
        let expected_cap = super::chunk_rounded(dump_bytes, chunk);
        assert_eq!(walk1_fetches, 0);
        assert_eq!(expected_cap, exact_two_chunks);
        assert_eq!(cap, exact_two_chunks);
        assert!(measured_bound > exact_two_chunks);
        let after_export = on(|state| budget_snapshot(state));
        assert_eq!(
          after_export.0.saturating_sub(baseline.0),
          exact_two_chunks,
          "committed delta must equal exact 2-chunk volume capacity (baseline={baseline:?} after_export={after_export:?})"
        );
        assert_eq!(
          after_export.4, 1,
          "eviction must never touch Pieces::pinned sibling hold"
        );

        // Destroy the exported volume to free the 2 chunks, then verify verbs::admit and verbs::resize.
        let exported_id = on(|state| {
          state
            .db
            .partition()
            .volume_by_name("f3-exact-2-chunks")
            .unwrap()
            .id
        });
        let _ = on(|state| {
          crate::verbs::dispatch(
            state,
            0,
            &owner(),
            slates_ipc::protocol::RequestBody::Destroy {
              volume: crate::verbs::to_wire_volume(exported_id),
            },
          )
        });
        for _ in 0..MAX_SLICES {
          if !on(crate::verbs::step_destroys) {
            break;
          }
          slates_rt::futures::yield_now().await;
        }
        let cached_wanted = wanted_at(id, "/trunk/a.bin", 2);
        verify_admit_and_resize_reclaim_unpinned_cache(id, cached_wanted, chunk, exact_two_chunks)
          .await;

        drop(sibling);
        on(|state| {
          crate::vcs_store::svn_texts::reclaim_if_idle(state);
          if let Some(res) = filler {
            state.store.budget.release(res);
          }
        });
        assert_eq!(on(|state| state.vcs_stores.svn_pieces_held()), 0);
        assert_eq!(on(|state| state.store.budget.retained()), baseline.3);
      },
      TEST_WAIT,
    );
    daemon.stop();
  }

  /// Drains pending destroys and import image cuts on the current shard until `held_charged == 0`.
  async fn drain_import_cuts(id: RepositoryId) {
    on(|state| {
      let _ = crate::vcs_store::svn_view::with_view(state, (id, None), |_| ());
      let _ = crate::verbs::publish_shard(state);
    });
    for _ in 0..MAX_SLICES {
      let busy = on(|state| {
        let destroying = crate::verbs::step_destroys(state);
        if state.image_encoder.cut_is_in_flight() {
          let _ = crate::content_holder::image_catch_up_slice(state);
        }
        let _ = crate::vcs_store::svn_view::with_view(state, (id, None), |_| ());
        if !state.image_encoder.cut_is_in_flight() && state.vcs_stores.held_charged > 0 {
          let _ = crate::verbs::publish_shard(state);
        }
        crate::content_holder::charge_held(state);
        destroying || state.image_encoder.cut_is_in_flight() || state.vcs_stores.held_charged > 0
      });
      if !busy {
        break;
      }
      slates_rt::futures::yield_now().await;
    }
  }

  /// Retries a bounded admission of `ask_bytes` on partition 0 across sibling want notifications
  /// via the shard's timing wheel, returning `true` once reclaimed or `false` if permanently starved.
  fn retry_cross_shard_admit(daemon: &crate::Daemon, ask_bytes: u64) -> bool {
    /// Derived: 1,000 × 10 ms = 10 s cross-shard want retry ceiling matching `content_pool.rs`'s
    /// 10 s `WANT_ANSWERED_WITHIN` hang guard so loaded debug CI never flakes.
    const MAX_RETRIES: usize = 1_000;
    /// Shape: 10 ms timing-wheel pause between cross-shard want retries (D-9 non-blocking).
    const RETRY_WAIT_NS: u64 = 10_000_000;

    crate::test_store::run_at(
      daemon,
      0,
      move || async move {
        for _ in 0..MAX_RETRIES {
          let ok = on(|state| {
            match crate::verbs::admit(
              state,
              &owner(),
              slates_ipc::protocol::SizeClass::Bounded { limit: ask_bytes },
              slates_ipc::protocol::NamePolicy::Exact,
              false,
              None,
            ) {
              Ok(admitted) => {
                crate::verbs::discard_admitted(state, admitted);
                true
              }
              Err(_) => false,
            }
          });
          if ok {
            return true;
          }
          let _ = slates_rt::futures::sleep(RETRY_WAIT_NS).await;
        }
        false
      },
      TEST_WAIT,
    )
  }

  /// W6-SVN R3 P2 Blocker (`verbs::reserve_bytes_reclaiming` must not poison multi-shard
  /// `AnchorSegment::post_pool_want` latch): Do start a 2-shard stored daemon, import a 10-edit
  /// history on shard 0 leaving exact 2-chunk mapped headroom on shard 0 while shard 1 claims all
  /// remaining pool extents (`claimable == 0`, `capacity == demand`), run a Format 3 export on
  /// shard 0 (which succeeds by evicting unpinned `Pieces::cached`), then release shard 1's filler
  /// without publishing so shard 1 holds tens of MiB of idle extents, and ask shard 0 for a new
  /// 8 MiB bounded volume. Expect: the succeeded cache-evicted Format 3 export leaves
  /// `pool_want(0) == 0` and triggers zero `pool.want_nothing_to_give` on shard 1, and the
  /// subsequent 8 MiB allocation triggers `pool.want_answered >= 1` on shard 1 and succeeds.
  #[test]
  fn t_w6_r3_format3_cache_eviction_does_not_poison_multi_shard_pool_want() {
    /// Shape: 10 edits of `a.bin` so Walk 2 demotes historical fulltexts into `Pieces::cached`.
    const EDITS: u64 = 10;
    /// Shape: 100 KiB `a.bin` matching `svndiff::WINDOW_LIMIT` so one cached piece eats ~100 KiB.
    const FILE1_BYTES: usize = 100 << 10;
    /// Shape: 200 KiB `b.bin` pushing Format 3 across chunk 1 into chunk 2.
    const FILE2_BYTES: usize = 200 << 10;
    /// Shape: 64 MiB reserve per shard (128 MiB pool across 2 shards).
    const SHARD_RESERVE: u64 = 64 << 20;
    /// Shape: exact 2 chunks (512 KiB) matching `chunk_rounded(dump_bytes)`.
    const EXACT_CHUNKS: u64 = 2;
    /// Shape: 8 MiB follow-up admission requiring cross-shard reclamation from idle shard 1.
    const RECLAIM_ASK_BYTES: u64 = 8 << 20;

    let dump = build_starve_dump(EDITS, FILE1_BYTES, FILE2_BYTES);
    let _store = crate::test_store::TestStore::start("pool-want-r3");
    let handle = _store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(2, move |config| {
      config.vcs_disk = Some(handle);
      config.reserve_per_shard = SHARD_RESERVE;
    });

    // Step 1: Import on shard 0, drain image cuts, and hold shard 0's mapped extent leaving exact 2 chunks.
    let (id, exact_two_chunks, filler0) = crate::test_store::run_at(
      &daemon,
      0,
      move || async move {
        let (id, _) = crate::vcs_store::svn_import::tests::subversion("starve-2s").await;
        let (loaded, _) = crate::vcs_store::svn_import::tests::imported(id, &dump).await;
        assert!(loaded.is_ok(), "{loaded:?}");
        drain_import_cuts(id).await;
        let (exact_two_chunks, filler0) = on(|state| {
          assert_eq!(state.vcs_stores.held_charged, 0);
          let two = EXACT_CHUNKS.saturating_mul(super::chunk_bytes(state));
          if state.store.budget.admittable() < two {
            let mapped = state.store.reserve(two).expect("map initial shard 0 room");
            state.store.budget.release(mapped);
          }
          let take = state.store.budget.admittable().saturating_sub(two);
          let filler = (take > 0).then(|| {
            state
              .store
              .budget
              .reserve(take)
              .expect("hold shard 0 mapped headroom")
          });
          assert_eq!(state.store.budget.admittable(), two);
          (two, filler)
        });
        (id, exact_two_chunks, filler0)
      },
      TEST_WAIT,
    );

    // Step 2: Drain all remaining shared pool extents on shard 1 (`claimable == 0`, `capacity == demand`).
    let filler1 = crate::daemon::observe_at(&daemon, 1, |state| {
      let avail = state.store.admittable();
      let res = state
        .store
        .reserve(avail)
        .expect("claim remaining shared pool on shard 1");
      assert_eq!(state.store.content.arena().claimable(), 0);
      assert_eq!(state.store.budget.admittable(), 0);
      res
    });

    // Step 3: Run Format 3 export on shard 0 under exact 2-chunk mapped headroom (`claimable == 0`).
    let last = EDITS + 2;
    let want_after_export = crate::test_store::run_at(
      &daemon,
      0,
      move || async move {
        on(|state| {
          assert_eq!(state.store.budget.admittable(), exact_two_chunks);
          assert_eq!(state.store.admittable(), exact_two_chunks);
          assert_eq!(state.segment.pool_want(0).unwrap(), 0);
        });
        let (_dump_bytes, cap, _, _) =
          export_and_publish(id, last, Format::Three, "f3-2s-exact", 1)
            .await
            .expect("Format 3 must succeed by evicting unpinned Pieces::cached");
        assert_eq!(cap, exact_two_chunks);
        on(|state| state.segment.pool_want(0).unwrap())
      },
      TEST_WAIT,
    );

    // Step 4: Release shard 1's filler without publishing so shard 1 holds idle releasable extents.
    let ntg_after_export = crate::daemon::observe_at(&daemon, 1, move |state| {
      state.store.budget.release(filler1);
      assert!(
        u64::try_from(state.store.content.arena().capacity()).unwrap() > state.store.demand(),
        "non-vacuity: shard 1 must hold idle extents past demand"
      );
      state
        .refusals
        .get("pool.want_nothing_to_give")
        .copied()
        .unwrap_or(0)
    });

    // Step 5: Ask shard 0 for 8 MiB — must trigger cross-shard want reclamation from idle shard 1.
    let reclaimed = retry_cross_shard_admit(&daemon, RECLAIM_ASK_BYTES);
    let want_answered = crate::daemon::observe_at(&daemon, 1, |state| {
      state
        .refusals
        .get("pool.want_answered")
        .copied()
        .unwrap_or(0)
    });
    let final_want = crate::daemon::observe_at(&daemon, 0, move |state| {
      if let Some(res) = filler0 {
        state.store.budget.release(res);
      }
      state.segment.pool_want(0).unwrap()
    });
    daemon.stop();

    assert_eq!(
      want_after_export, 0,
      "cache-evicted Format 3 export must never latch pool_want[0] non-zero"
    );
    assert_eq!(
      ntg_after_export, 0,
      "cache-evicted Format 3 export must not send a spurious cross-shard want to shard 1"
    );
    assert!(
      reclaimed && want_answered >= 1 && final_want == 0,
      "shard 0 must reclaim idle extents from shard 1 (reclaimed={reclaimed}, want_answered={want_answered}, final_want={final_want})"
    );
  }
}
