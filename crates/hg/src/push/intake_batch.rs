//! Multi-shard parallel verification and hashing seam for Mercurial push intake (§4.17.3, R2, R8).
//!
//! `Intake::prepare_batch` reads a bounded batch of changegroup revisions from the owner shard
//! without mutating the intake's state (so cancellation mid-scatter leaves nothing half-applied).
//! `verify_batch_item` runs purely stateless SHA-1DC node checks (`node::check`), BLAKE3 content
//! hashing (`slates_vcs::Hashed`), changeset decoding, delta-scoped manifest validation
//! (`manifest::validate_delta`), file-revision splitting, and self-contained file-group delta
//! reconstruction on any shard via `xshard::scatter_compute`. `Intake::apply_batch` then commits
//! the verified results in exact changegroup order on the owner shard with zero re-hashing, zero
//! redundant parsing, and exact refusal and admission-retry precedence.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use slates_vcs::{ContentStore, Hashed};

use super::super::commit::{
  KeptOne, PrecomputedFile, PrecomputedKeep, PrecomputedManifest, PrehashedBytes, keep_one_prepared,
};
use super::super::held::IndexHeld;
use super::super::verify::{Arrived, Held, LogOf, Unverified};
use super::{
  CHANGELOG_PATH, Intake, KeptText, MANIFEST_PATH, Refused, Stage, Taker, audit, log_of,
  written_entries_parts,
};
use crate::changegroup::Revision;
use crate::filerev::FileContents;
use crate::framing::Source;
use crate::index::{IncomingDelta, Log};
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, changeset, delta, filerev, manifest, node};

/// Fixed revision metadata carried across shards for one changegroup revision.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RevMeta {
  /// The revision's node hash.
  pub(crate) node: Node,
  /// First parent node.
  pub(crate) p1: Node,
  /// Second parent node.
  pub(crate) p2: Node,
  /// Delta base node.
  pub(crate) base: Node,
  /// Link changeset node.
  pub(crate) link: Node,
}

/// One self-contained work unit prepared by [`Intake::prepare_batch`] and executed by
/// [`verify_batch_item`] on any shard (R2: zero `Arc`/locks, pure value movement).
pub enum BatchWork {
  /// One reconstructed changelog revision ready for SHA-1DC check, decode, and BLAKE3 hash.
  Changelog(Box<ChangelogWork>),
  /// One reconstructed manifest revision ready for SHA-1DC check, delta validation, and BLAKE3.
  Manifest(Box<ManifestWork>),
  /// One contiguous linear manifest delta chain reconstructed and verified in place on a worker
  /// shard without sending per-revision full manifest buffers across shards.
  ManifestChain(Box<ManifestChainWork>),
  /// One self-contained file group whose deltas, SHA-1DC checks, splits, and BLAKE3 hashes all run
  /// on a worker shard.
  FileGroup(Box<FileGroupWork>),
  /// One reconstructed file revision (for large multi-revision files split across batches).
  FileRev(Box<FileRevWork>),
}

impl BatchWork {
  /// Estimated byte cost used by `xshard::scatter_compute` for LPT load balancing across shards.
  pub fn weight(&self) -> u64 {
    match self {
      BatchWork::Changelog(work) => to_u64(work.text.len()).max(1),
      BatchWork::Manifest(work) => to_u64(work.text.len()).max(1),
      BatchWork::ManifestChain(work) => work.total_text_bytes.max(1),
      BatchWork::FileGroup(work) => work.max_group_bytes.max(1),
      BatchWork::FileRev(work) => to_u64(work.text.len()).max(1),
    }
  }
}

/// Shape: minimum items required to form a multi-shard batch (`prepare_*_batch` returns `None`
/// below two items); a single item larger than `max_bytes / MIN_BATCH_ITEMS` cannot pair with a
/// second equally-sized item within `max_bytes`.
const MIN_BATCH_ITEMS: usize = 2;

/// Derived: minimum per-item heap footprint across one boxed work input and its verified output
/// (`BatchWork` + `ChangelogWork` + `BatchDone` + `ChangelogDone`), used to derive the batch
/// item-count cap from a batch's byte budget (R3).
pub const fn batch_item_overhead() -> usize {
  core::mem::size_of::<BatchWork>()
    .saturating_add(core::mem::size_of::<ChangelogWork>())
    .saturating_add(core::mem::size_of::<BatchDone>())
    .saturating_add(core::mem::size_of::<ChangelogDone>())
}

/// Worker input for one changelog revision.
pub struct ChangelogWork {
  meta: RevMeta,
  place: Range<u64>,
  text: Vec<u8>,
  base_identity: Option<[u8; 32]>,
  room_left: u64,
  base_rebuilt: bool,
  window: usize,
}

/// Worker input for one manifest revision.
pub struct ManifestWork {
  meta: RevMeta,
  place: Range<u64>,
  text: Vec<u8>,
  delta: Vec<u8>,
  is_full_text: bool,
  base_matches_prev: bool,
  prev_for_delta: Option<(Node, Vec<u8>)>,
  base_identity: Option<[u8; 32]>,
  based_later: bool,
  last_on_base: bool,
  base_rebuilt: bool,
}

/// One linear delta step inside [`ManifestChainWork`] (`meta.base == prev_node`).
struct ManifestDeltaSpec {
  meta: RevMeta,
  place: Range<u64>,
  delta: Vec<u8>,
  needs_whole: bool,
  keep_text: bool,
  based_later: bool,
  last_on_base: bool,
}

/// Worker input for one contiguous linear manifest delta chain.
pub struct ManifestChainWork {
  seed_text: Vec<u8>,
  seed_identity: Option<[u8; 32]>,
  total_text_bytes: u64,
  room_left: u64,
  window: usize,
  revisions: Vec<ManifestDeltaSpec>,
}

/// One delta specification inside [`FileGroupWork`].
struct FileDeltaSpec {
  at: usize,
  meta: RevMeta,
  place: Range<u64>,
  delta: Vec<u8>,
  based_later: bool,
  last_on_base: bool,
}

/// Worker input for one file group.
pub struct FileGroupWork {
  file_idx: usize,
  path: Vec<u8>,
  max_item_bytes: u64,
  max_group_bytes: u64,
  room_left: u64,
  window: usize,
  seed_base: Option<(Node, Vec<u8>, [u8; 32])>,
  revisions: Vec<FileDeltaSpec>,
}

/// Worker input for one reconstructed file revision.
pub struct FileRevWork {
  file_idx: usize,
  at: usize,
  is_last_in_group: bool,
  path: Vec<u8>,
  meta: RevMeta,
  place: Range<u64>,
  text: Vec<u8>,
  base_identity: Option<[u8; 32]>,
  based_later: bool,
  last_on_base: bool,
  keep_text: bool,
  base_rebuilt: bool,
  window: usize,
}

/// Verified output produced by [`verify_batch_item`] and committed by [`Intake::apply_batch`].
pub enum BatchDone {
  /// Verified changelog revision.
  Changelog(Box<Result<ChangelogDone, Refused>>),
  /// Verified manifest revision.
  Manifest(Box<Result<ManifestDone, Refused>>),
  /// Verified contiguous linear manifest chain.
  ManifestChain(Box<Result<ManifestChainDone, Refused>>),
  /// Verified (complete or budget-sliced) file group.
  FileGroup(Box<FileGroupDone>),
  /// Verified single file revision.
  FileRev(Box<Result<FileRevDone, Refused>>),
}

/// Verified changelog output.
pub struct ChangelogDone {
  meta: RevMeta,
  place: Range<u64>,
  hashed: PrehashedBytes,
  manifest: Node,
  branch: Vec<u8>,
  closed: bool,
  base_identity: Option<[u8; 32]>,
  base_rebuilt: bool,
}

/// Verified manifest output.
pub struct ManifestDone {
  meta: RevMeta,
  place: Range<u64>,
  hashed_text: Hashed<Vec<u8>>,
  delta_base: Node,
  delta: Vec<u8>,
  hashed_delta: Option<Hashed<Vec<u8>>>,
  written: Vec<(Vec<u8>, Node)>,
  base_identity: Option<[u8; 32]>,
  based_later: bool,
  last_on_base: bool,
  base_rebuilt: bool,
}

/// One verified manifest inside [`ManifestChainDone`].
struct ManifestChainRevDone {
  meta: RevMeta,
  place: Range<u64>,
  text_len: usize,
  text_identity: [u8; 32],
  base_identity: Option<[u8; 32]>,
  stored_content: PrehashedBytes,
  is_whole: bool,
  written: Vec<(Vec<u8>, Node)>,
  kept_text: Option<Vec<u8>>,
  based_later: bool,
  last_on_base: bool,
}

/// Verified contiguous linear manifest chain output.
pub struct ManifestChainDone {
  revs: Vec<ManifestChainRevDone>,
}

/// One verified revision inside [`FileGroupDone`].
struct FileGroupRevDone {
  at: usize,
  meta: RevMeta,
  place: Range<u64>,
  text_len: usize,
  text_identity: [u8; 32],
  base_identity: Option<[u8; 32]>,
  stored_p1: Node,
  stored_p2: Node,
  hashed_bytes: PrehashedBytes,
  hashed_block: Option<PrehashedBytes>,
}

/// Resume state handed back when a [`FileGroupWork`] stops early (e.g. for a `> window` revision
/// or per-group resident byte budget).
struct FileGroupResume {
  stopped_at: usize,
  last: Option<(Node, Vec<u8>, [u8; 32])>,
  last_later: bool,
  cached: Vec<(Node, Vec<u8>, [u8; 32])>,
}

/// Verified file group output.
pub struct FileGroupDone {
  file_idx: usize,
  path: Vec<u8>,
  revs: Vec<FileGroupRevDone>,
  resume: Option<FileGroupResume>,
  fault: Option<Refused>,
}

/// Verified single file revision output.
pub struct FileRevDone {
  file_idx: usize,
  at: usize,
  is_last_in_group: bool,
  path: Vec<u8>,
  meta: RevMeta,
  place: Range<u64>,
  text_len: usize,
  text_identity: [u8; 32],
  kept_text: Option<Vec<u8>>,
  base_identity: Option<[u8; 32]>,
  stored_p1: Node,
  stored_p2: Node,
  hashed_bytes: PrehashedBytes,
  hashed_block: Option<PrehashedBytes>,
  based_later: bool,
  last_on_base: bool,
  base_rebuilt: bool,
}

/// Pure stateless worker function: verifies node hash (`slates_vcs::sha1dc`), decodes/validates format,
/// and computes BLAKE3 content identities (`PrehashedBytes` / `Hashed::of`) for one [`BatchWork`] item.
pub fn verify_batch_item(work: BatchWork) -> BatchDone {
  match work {
    BatchWork::Changelog(work) => BatchDone::Changelog(Box::new(verify_changelog(*work))),
    BatchWork::Manifest(work) => BatchDone::Manifest(Box::new(verify_manifest(*work))),
    BatchWork::ManifestChain(work) => {
      BatchDone::ManifestChain(Box::new(verify_manifest_chain(*work)))
    }
    BatchWork::FileGroup(work) => BatchDone::FileGroup(Box::new(verify_file_group(*work))),
    BatchWork::FileRev(work) => BatchDone::FileRev(Box::new(verify_file_rev(*work))),
  }
}

/// Verifies one changelog revision on a worker shard.
fn verify_changelog(work: ChangelogWork) -> Result<ChangelogDone, Refused> {
  node::check(&work.meta.node, &work.meta.p1, &work.meta.p2, &work.text).map_err(|fault| {
    Unverified::Node {
      log: LogOf::Changelog,
      node: work.meta.node,
      fault,
    }
  })?;
  let read = changeset::decode(&work.text).map_err(|fault| Unverified::Changeset {
    node: work.meta.node,
    fault,
  })?;
  let manifest = read
    .manifest_node()
    .map_err(|fault| Unverified::Changeset {
      node: work.meta.node,
      fault,
    })?;
  let mut room = Admission::new(work.room_left);
  let (branch, closed) =
    crate::import::branch_of(&read, &mut room).map_err(|fault| Unverified::Changeset {
      node: work.meta.node,
      fault,
    })?;
  let hashed = PrehashedBytes::hash_for_store(work.text, work.window);
  Ok(ChangelogDone {
    meta: work.meta,
    place: work.place,
    hashed,
    manifest,
    branch,
    closed,
    base_identity: work.base_identity,
    base_rebuilt: work.base_rebuilt,
  })
}

/// Verifies one manifest step inside [`verify_manifest_chain`], computing either the whole
/// pre-hashed manifest (`needs_whole`) or the pre-hashed delta plus plain text identity.
fn verify_manifest_chain_step(
  spec: ManifestDeltaSpec,
  text: Vec<u8>,
  base_identity: Option<[u8; 32]>,
  window: usize,
) -> Result<(ManifestChainRevDone, Vec<u8>), Refused> {
  node::check(&spec.meta.node, &spec.meta.p1, &spec.meta.p2, &text).map_err(|fault| {
    Unverified::Node {
      log: LogOf::Manifests,
      node: spec.meta.node,
      fault,
    }
  })?;
  manifest::validate_delta(&text, &spec.delta).map_err(|fault| Unverified::Manifest {
    node: spec.meta.node,
    fault,
  })?;
  let written =
    written_entries_parts(&text, spec.meta.base, false, &spec.delta).map_err(|fault| {
      Unverified::Delta {
        log: LogOf::Manifests,
        node: spec.meta.node,
        fault,
      }
    })?;
  for (path, _) in &written {
    audit(path)?;
  }
  let text_len = text.len();
  let (text_identity, stored_content, is_whole) = if spec.needs_whole {
    let prehashed = PrehashedBytes::hash_for_store(text.clone(), window);
    (prehashed.identity().0, prehashed, true)
  } else {
    let text_identity = *blake3::hash(&text).as_bytes();
    let stored_delta = PrehashedBytes::hash_for_store(spec.delta, window);
    (text_identity, stored_delta, false)
  };
  let kept_text = spec.keep_text.then(|| text.clone());
  Ok((
    ManifestChainRevDone {
      meta: spec.meta,
      place: spec.place,
      text_len,
      text_identity,
      base_identity,
      stored_content,
      is_whole,
      written,
      kept_text,
      based_later: spec.based_later,
      last_on_base: spec.last_on_base,
    },
    text,
  ))
}

/// Verifies one contiguous linear manifest delta chain on a worker shard, reconstructing each
/// manifest into a reusable buffer without sending per-revision full texts across shards.
fn verify_manifest_chain(work: ManifestChainWork) -> Result<ManifestChainDone, Refused> {
  let mut revs = Vec::with_capacity(work.revisions.len());
  let mut current = work.seed_text;
  let mut current_id = work.seed_identity;
  let mut scratch = Vec::with_capacity(current.len());
  for spec in work.revisions {
    let mut room = Admission::new(work.room_left);
    delta::apply_into(&current, &spec.delta, &mut scratch, &mut room).map_err(|fault| {
      Unverified::Delta {
        log: LogOf::Manifests,
        node: spec.meta.node,
        fault,
      }
    })?;
    let next_text = core::mem::take(&mut scratch);
    let (done, next_current) =
      verify_manifest_chain_step(spec, next_text, current_id, work.window)?;
    current_id = Some(done.text_identity);
    revs.push(done);
    scratch = current;
    current = next_current;
  }
  Ok(ManifestChainDone { revs })
}

/// Verifies one manifest revision on a worker shard.
fn verify_manifest(work: ManifestWork) -> Result<ManifestDone, Refused> {
  node::check(&work.meta.node, &work.meta.p1, &work.meta.p2, &work.text).map_err(|fault| {
    Unverified::Node {
      log: LogOf::Manifests,
      node: work.meta.node,
      fault,
    }
  })?;
  let checked = if work.meta.base == NULL_NODE || work.is_full_text {
    manifest::decode(&work.text).map(|_| ())
  } else {
    manifest::validate_delta(&work.text, &work.delta)
  };
  checked.map_err(|fault| Unverified::Manifest {
    node: work.meta.node,
    fault,
  })?;
  let written = written_entries_parts(&work.text, work.meta.base, work.is_full_text, &work.delta)
    .map_err(|fault| Unverified::Delta {
    log: LogOf::Manifests,
    node: work.meta.node,
    fault,
  })?;
  for (path, _) in &written {
    audit(path)?;
  }
  let hashed_text = Hashed::of(work.text);
  let (delta_base, delta, hashed_delta) = encode_manifest_delta(
    work.meta.base,
    work.base_matches_prev,
    work.delta,
    work.prev_for_delta,
    hashed_text.bytes(),
  );
  Ok(ManifestDone {
    meta: work.meta,
    place: work.place,
    hashed_text,
    delta_base,
    delta,
    hashed_delta,
    written,
    base_identity: work.base_identity,
    based_later: work.based_later,
    last_on_base: work.last_on_base,
    base_rebuilt: work.base_rebuilt,
  })
}

/// Computes and hashes the storage delta for a manifest on a worker shard: reuses the verified
/// incoming changegroup delta when its base is the previous manifest revision, or runs
/// `delta::encode_lines` against `prev_for_delta` in parallel on the worker shard otherwise.
fn encode_manifest_delta(
  incoming_base: Node,
  base_matches_prev: bool,
  incoming_delta: Vec<u8>,
  prev_for_delta: Option<(Node, Vec<u8>)>,
  text: &[u8],
) -> (Node, Vec<u8>, Option<Hashed<Vec<u8>>>) {
  if base_matches_prev {
    return (incoming_base, Vec::new(), Some(Hashed::of(incoming_delta)));
  }
  if let Some((prev_node, prev_text)) = prev_for_delta {
    let mut encoded = Vec::new();
    if delta::encode_lines(&prev_text, text, &mut encoded).is_ok() {
      return (prev_node, Vec::new(), Some(Hashed::of(encoded)));
    }
  }
  (incoming_base, incoming_delta, None)
}

/// Pre-split and BLAKE3-hashed file revision parts returned by [`split_and_hash_file`].
struct SplitHashedFile {
  stored_p1: Node,
  stored_p2: Node,
  hashed_bytes: PrehashedBytes,
  hashed_block: Option<PrehashedBytes>,
  text_identity: [u8; 32],
  kept_text: Option<Vec<u8>>,
}

/// Verifies one reconstructed file revision on a worker shard.
fn verify_file_rev(work: FileRevWork) -> Result<FileRevDone, Refused> {
  node::check(&work.meta.node, &work.meta.p1, &work.meta.p2, &work.text).map_err(|fault| {
    Unverified::Node {
      log: LogOf::File(work.path.clone()),
      node: work.meta.node,
      fault,
    }
  })?;
  let text_len = work.text.len();
  let split = split_and_hash_file(
    &work.path,
    work.meta,
    work.text,
    (work.keep_text, work.window),
  )?;
  Ok(FileRevDone {
    file_idx: work.file_idx,
    at: work.at,
    is_last_in_group: work.is_last_in_group,
    path: work.path,
    meta: work.meta,
    place: work.place,
    text_len,
    text_identity: split.text_identity,
    kept_text: split.kept_text,
    base_identity: work.base_identity,
    stored_p1: split.stored_p1,
    stored_p2: split.stored_p2,
    hashed_bytes: split.hashed_bytes,
    hashed_block: split.hashed_block,
    based_later: work.based_later,
    last_on_base: work.last_on_base,
    base_rebuilt: work.base_rebuilt,
  })
}

/// Splits a file revision's text into stored parents, optional metadata block, and body, computing
/// single- or multi-window BLAKE3 identities once without double-hashing metadata-free revisions.
fn split_and_hash_file(
  path: &[u8],
  meta: RevMeta,
  text: Vec<u8>,
  (keep_text, window): (bool, usize),
) -> Result<SplitHashedFile, Refused> {
  let split = filerev::split(&text).map_err(|fault| Unverified::FileRevision {
    path: path.to_vec(),
    node: meta.node,
    fault,
  })?;
  let (stored_p1, stored_p2) = split.parents_as_stored(meta.p1, meta.p2);
  if let Some(block) = split.metadata {
    let hashed_block = PrehashedBytes::hash_for_store(block.to_vec(), window);
    let hashed_bytes = PrehashedBytes::hash_for_store(split.bytes.to_vec(), window);
    let text_identity = *blake3::hash(&text).as_bytes();
    let kept_text = keep_text.then_some(text);
    return Ok(SplitHashedFile {
      stored_p1,
      stored_p2,
      hashed_bytes,
      hashed_block: Some(hashed_block),
      text_identity,
      kept_text,
    });
  }
  if keep_text {
    let hashed_bytes = PrehashedBytes::hash_for_store(text.clone(), window);
    let text_identity = hashed_bytes.identity().0;
    return Ok(SplitHashedFile {
      stored_p1,
      stored_p2,
      hashed_bytes,
      hashed_block: None,
      text_identity,
      kept_text: Some(text),
    });
  }
  let hashed_bytes = PrehashedBytes::hash_for_store(text, window);
  let text_identity = hashed_bytes.identity().0;
  Ok(SplitHashedFile {
    stored_p1,
    stored_p2,
    hashed_bytes,
    hashed_block: None,
    text_identity,
    kept_text: None,
  })
}

/// Reconstructs, verifies, splits, and hashes every revision of a self-contained file group on a
/// worker shard, stopping cleanly if a revision exceeds `window` or the group hits `max_group_bytes`.
fn verify_file_group(work: FileGroupWork) -> FileGroupDone {
  let mut revs = Vec::with_capacity(work.revisions.len());
  let mut last: Option<(Node, Vec<u8>, [u8; 32])> = work.seed_base;
  let mut last_later = false;
  let mut cache: BTreeMap<Node, (Vec<u8>, [u8; 32])> = BTreeMap::new();
  let mut accumulated: u64 = 0;
  let mut iter = work.revisions.into_iter().peekable();
  while let Some(spec) = iter.next() {
    let next_base = iter.peek().map(|next| next.meta.base);
    let keep_for_later = spec.based_later || next_base == Some(spec.meta.node);
    let (base_slice, base_identity) = match find_local_base(spec.meta.base, &last, &cache) {
      Some(found) => found,
      None => {
        return FileGroupDone {
          file_idx: work.file_idx,
          path: work.path,
          revs,
          resume: Some(make_resume(spec.at, last, last_later, cache)),
          fault: None,
        };
      }
    };
    let mut room = Admission::new(work.room_left);
    let text = match delta::apply(base_slice, &spec.delta, &mut room) {
      Ok(text) => text,
      Err(fault) => {
        let log = LogOf::File(work.path.clone());
        return FileGroupDone {
          file_idx: work.file_idx,
          path: work.path,
          revs,
          resume: None,
          fault: Some(
            Unverified::Delta {
              log,
              node: spec.meta.node,
              fault,
            }
            .into(),
          ),
        };
      }
    };
    let text_u64 = to_u64(text.len());
    if text_u64 > work.max_item_bytes
      || (!revs.is_empty() && accumulated.saturating_add(text_u64) > work.max_group_bytes)
    {
      return FileGroupDone {
        file_idx: work.file_idx,
        path: work.path,
        revs,
        resume: Some(make_resume(spec.at, last, last_later, cache)),
        fault: None,
      };
    }
    let place = if base_identity.is_none() {
      match delta::whole_text_start(&spec.delta) {
        Some(start) => spec.place.start.saturating_add(to_u64(start))..spec.place.end,
        None => {
          let log = LogOf::File(work.path.clone());
          return FileGroupDone {
            file_idx: work.file_idx,
            path: work.path,
            revs,
            resume: None,
            fault: Some(
              Unverified::NotWhole {
                log,
                node: spec.meta.node,
              }
              .into(),
            ),
          };
        }
      }
    } else {
      spec.place
    };
    if let Err(fault) = node::check(&spec.meta.node, &spec.meta.p1, &spec.meta.p2, &text) {
      let log = LogOf::File(work.path.clone());
      return FileGroupDone {
        file_idx: work.file_idx,
        path: work.path,
        revs,
        resume: None,
        fault: Some(
          Unverified::Node {
            log,
            node: spec.meta.node,
            fault,
          }
          .into(),
        ),
      };
    }
    let text_len = text.len();
    let split =
      match split_and_hash_file(&work.path, spec.meta, text, (keep_for_later, work.window)) {
        Ok(split) => split,
        Err(fault) => {
          return FileGroupDone {
            file_idx: work.file_idx,
            path: work.path,
            revs,
            resume: None,
            fault: Some(fault),
          };
        }
      };
    if spec.last_on_base {
      cache.remove(&spec.meta.base);
    }
    if let Some((prev_node, prev_text, prev_id)) = last.take()
      && last_later
    {
      cache.insert(prev_node, (prev_text, prev_id));
    }
    last = split
      .kept_text
      .map(|kept| (spec.meta.node, kept, split.text_identity));
    last_later = spec.based_later;
    accumulated = accumulated
      .saturating_add(to_u64(split.hashed_bytes.len()))
      .saturating_add(split.hashed_block.as_ref().map_or(0, |b| to_u64(b.len())));
    revs.push(FileGroupRevDone {
      at: spec.at,
      meta: spec.meta,
      place,
      text_len,
      text_identity: split.text_identity,
      base_identity,
      stored_p1: split.stored_p1,
      stored_p2: split.stored_p2,
      hashed_bytes: split.hashed_bytes,
      hashed_block: split.hashed_block,
    });
  }
  FileGroupDone {
    file_idx: work.file_idx,
    path: work.path,
    revs,
    resume: None,
    fault: None,
  }
}

/// Builds a [`FileGroupResume`] snapshot when a file group stops early on a worker shard.
fn make_resume(
  stopped_at: usize,
  last: Option<(Node, Vec<u8>, [u8; 32])>,
  last_later: bool,
  cache: BTreeMap<Node, (Vec<u8>, [u8; 32])>,
) -> FileGroupResume {
  let cached = cache
    .into_iter()
    .map(|(node, (text, id))| (node, text, id))
    .collect();
  FileGroupResume {
    stopped_at,
    last,
    last_later,
    cached,
  }
}

/// Looks up `base` inside a worker's local file group state.
fn find_local_base<'a>(
  base: Node,
  last: &'a Option<(Node, Vec<u8>, [u8; 32])>,
  cache: &'a BTreeMap<Node, (Vec<u8>, [u8; 32])>,
) -> Option<(&'a [u8], Option<[u8; 32]>)> {
  if base == NULL_NODE {
    return Some((&[], None));
  }
  if let Some((node, text, id)) = last
    && *node == base
  {
    return Some((text.as_slice(), Some(*id)));
  }
  cache
    .get(&base)
    .map(|(text, id)| (text.as_slice(), Some(*id)))
}

/// Resolved delta base text and metadata returned by [`Intake::lookup_linear_base`].
struct LinearBase<'a> {
  bytes: Cow<'a, [u8]>,
  identity: Option<[u8; 32]>,
  rebuilt: bool,
}

/// Adjusts a changegroup revision's `place` when its base is `NULL_NODE` (raw text past header).
fn whole_place(base: Node, delta: &[u8], place: Range<u64>) -> Option<Range<u64>> {
  if base != NULL_NODE {
    return Some(place);
  }
  let start = delta::whole_text_start(delta)?;
  Some(place.start.saturating_add(to_u64(start))..place.end)
}

/// Derived: single-item byte cap for batched multi-shard intake (R3). At most
/// `max_bytes / MIN_BATCH_ITEMS` so two equally-sized items can pair within `max_bytes`, floored
/// at one content-store `window` (the serial streaming unit) and clamped to `max_bytes`. Items past
/// this cap stream window-by-window on the serial path.
fn batch_item_cap(max_bytes: u64, window: usize) -> u64 {
  max_bytes
    .checked_div(to_u64(MIN_BATCH_ITEMS))
    .unwrap_or(0)
    .max(to_u64(window))
    .min(max_bytes)
}

/// Upper bound on one revision's unpacked text length in a Mercurial mpatch delta stream: a
/// null-base revision carries its whole text past the hunk header, while a delta revision can grow
/// by at most `delta_len` bytes over its base.
fn revision_unpacked_bound(
  base: Node,
  delta_len: usize,
  seen_max: &BTreeMap<Node, u64>,
  seed_base: &Option<(Node, Vec<u8>, [u8; 32])>,
) -> u64 {
  if base == NULL_NODE {
    return to_u64(delta_len.saturating_sub(delta::HUNK_HEADER_LEN));
  }
  let base_len = seen_max.get(&base).copied().unwrap_or_else(|| {
    seed_base
      .as_ref()
      .map_or(0, |(_, text, _)| to_u64(text.len()))
  });
  base_len.saturating_add(to_u64(delta_len))
}

/// Speculative handoff cursor for double-buffering the next verification batch on remote shards
/// while the owner shard commits and lands the current batch (§4.17.3, R2).
pub enum NextBatchCursor {
  /// Next self-contained file group index (`Stage::Files { file, at: 0 }`) with paths already
  /// included in the preceding in-flight batch so duplicate-path groups never overlap.
  FileGroups {
    /// Next file group index to start from.
    next_file: usize,
    /// Paths included in the immediately preceding unapplied file-group batch.
    prev_paths: BTreeSet<Vec<u8>>,
  },
  /// Next contiguous linear manifest run with the exact ending state of the preceding batch.
  Manifests(Box<ManifestNextCursor>),
}

/// Exact ending state of a [`BatchWork::ManifestChain`] batch for speculative pipelining.
pub struct ManifestNextCursor {
  at: usize,
  prev_node: Node,
  prev_text: Vec<u8>,
  chain_bytes: u64,
  seen_nodes: BTreeSet<Node>,
}

/// Derived: per-chunk heap struct overhead for one manifest chain work/done pair.
fn manifest_chain_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<ManifestChainWork>())
      .saturating_add(core::mem::size_of::<BatchDone>())
      .saturating_add(core::mem::size_of::<ManifestChainDone>()),
  )
}

/// Derived: per-revision heap struct overhead for one step inside [`ManifestChainWork`].
fn manifest_delta_spec_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<ManifestDeltaSpec>()
      .saturating_add(core::mem::size_of::<ManifestChainRevDone>())
      .saturating_add(core::mem::size_of::<KeptText>())
      .saturating_add(core::mem::size_of::<FileContents>()),
  )
}

/// Derived: per-item heap struct overhead for one manifest work/done pair.
fn manifest_item_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<ManifestWork>())
      .saturating_add(core::mem::size_of::<BatchDone>())
      .saturating_add(core::mem::size_of::<ManifestDone>()),
  )
}

/// Derived: per-item heap struct overhead for one file-revision work/done pair.
fn file_rev_item_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<FileRevWork>())
      .saturating_add(core::mem::size_of::<BatchDone>())
      .saturating_add(core::mem::size_of::<FileRevDone>()),
  )
}

/// Footprint estimate (bytes) of one [`FileGroupWork`] across its copied input deltas, optional
/// seed base, path copies, struct overhead, and upper-bounded unpacked output (`unpacked_cap`).
fn file_group_memory(
  (raw_bytes, unpacked_cap, rev_count): (u64, u64, usize),
  (path_len, seed_len): (usize, usize),
) -> u64 {
  let rev_overhead = to_u64(rev_count).saturating_mul(to_u64(
    core::mem::size_of::<FileDeltaSpec>().saturating_add(core::mem::size_of::<FileGroupRevDone>()),
  ));
  let group_overhead = to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<FileGroupWork>())
      .saturating_add(core::mem::size_of::<BatchDone>())
      .saturating_add(core::mem::size_of::<FileGroupDone>()),
  );
  raw_bytes
    .saturating_add(to_u64(seed_len))
    .saturating_add(unpacked_cap)
    .saturating_add(to_u64(path_len).saturating_mul(2))
    .saturating_add(group_overhead)
    .saturating_add(rev_overhead)
}

/// Starting state for [`Intake::prepare_manifest_chains_from`].
struct ManifestChainSeed {
  start: usize,
  prev_node: Node,
  cur_text: Vec<u8>,
  chain_bytes: u64,
  seed_id: Option<[u8; 32]>,
}

/// Mutable cursor carried across chunks in [`Intake::collect_one_manifest_chunk`].
struct ManifestChainCursor {
  at: usize,
  prev_node: Node,
  chain_bytes: u64,
  cur_text: Vec<u8>,
  scratch: Vec<u8>,
  batch_seen: BTreeSet<Node>,
}

impl Intake {
  /// Whether the intake is currently clean for read-only multi-shard batch preparation.
  fn batch_ready(&self, max_bytes: u64, max_items: usize) -> bool {
    self.taker.pending.is_none()
      && self.taker.merging.is_none()
      && self.taker.patched.is_none()
      && self.taker.manifesting.is_none()
      && !self.has_segment()
      && max_bytes > 0
      && max_items > 0
  }

  /// Prepares a read-only batch of self-contained [`BatchWork`] items for parallel multi-shard
  /// verification, or `None` when the current step must run serially (pending large revision,
  /// active LSM merge, cut segment waiting to land, `StoreAsk`, or final presence checks).
  pub fn prepare_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    limits: (u64, usize, usize),
  ) -> Option<Vec<BatchWork>> {
    self
      .prepare_batch_pipelined(payload, store, admission, limits)
      .map(|(batch, _)| batch)
  }

  /// Prepares a read-only batch along with an optional [`NextBatchCursor`] allowing the caller to
  /// speculatively prepare and launch the following batch onto remote shards while applying this
  /// batch on the owner shard.
  pub fn prepare_batch_pipelined<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (max_bytes, max_items, shards): (u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    if !self.batch_ready(max_bytes, max_items) {
      return None;
    }
    let max_item_bytes = batch_item_cap(max_bytes, store.window());
    match self.taker.stage {
      Stage::Changelog(at) => self
        .prepare_changelog_batch(
          payload,
          store,
          admission,
          at,
          (max_bytes, max_item_bytes, max_items),
        )
        .map(|batch| (batch, None)),
      Stage::Manifests(at) => {
        if let Some(chains) = self.prepare_manifest_chains_batch(
          payload,
          store,
          admission,
          at,
          (max_bytes, max_item_bytes, max_items, shards),
        ) {
          return Some(chains);
        }
        self
          .prepare_manifest_batch(
            payload,
            store,
            admission,
            at,
            (max_bytes, max_item_bytes, max_items),
          )
          .map(|batch| (batch, None))
      }
      Stage::Files { file, at } => {
        let shard_share = max_bytes
          .checked_div(to_u64(shards.max(1)))
          .unwrap_or(max_bytes)
          .max(to_u64(store.window()));
        if at == 0 && self.taker.path.is_none() {
          let empty = BTreeSet::new();
          if let Some(groups) = self.prepare_file_groups_batch(
            payload,
            store,
            admission,
            (file, &empty),
            (max_bytes, max_item_bytes, shard_share, max_items),
          ) {
            return Some(groups);
          }
        }
        self
          .prepare_file_revs_batch(
            payload,
            store,
            admission,
            (file, at),
            (max_bytes, max_item_bytes, max_items),
          )
          .map(|batch| (batch, None))
      }
      Stage::ManifestsPresent(_) | Stage::FilesPresent | Stage::Done => None,
    }
  }

  /// Prepares a speculative next batch from a [`NextBatchCursor`] produced by the preceding batch,
  /// reading only immutable changegroup/store state without mutating `self`.
  pub fn prepare_batch_from_cursor<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    cursor: &NextBatchCursor,
    (max_bytes, max_items, shards): (u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    if max_bytes == 0 || max_items == 0 {
      return None;
    }
    let max_item_bytes = batch_item_cap(max_bytes, store.window());
    match cursor {
      NextBatchCursor::FileGroups {
        next_file,
        prev_paths,
      } => {
        let shard_share = max_bytes
          .checked_div(to_u64(shards.max(1)))
          .unwrap_or(max_bytes)
          .max(to_u64(store.window()));
        self.prepare_file_groups_batch(
          payload,
          store,
          admission,
          (*next_file, prev_paths),
          (max_bytes, max_item_bytes, shard_share, max_items),
        )
      }
      NextBatchCursor::Manifests(next) => self.prepare_manifest_chains_from(
        payload,
        store,
        admission,
        ManifestChainSeed {
          start: next.at,
          prev_node: next.prev_node,
          cur_text: next.prev_text.clone(),
          chain_bytes: next.chain_bytes,
          seed_id: None,
        },
        &next.seen_nodes,
        (max_bytes, max_item_bytes, max_items, shards),
      ),
    }
  }

  /// Whether `self` reached the exact clean state expected by a speculatively prepared batch.
  pub fn matches_cursor(&self, cursor: &NextBatchCursor) -> bool {
    if !self.batch_ready(1, 1) {
      return false;
    }
    match cursor {
      NextBatchCursor::FileGroups { next_file, .. } => {
        self.taker.stage
          == Stage::Files {
            file: *next_file,
            at: 0,
          }
          && self.taker.path.is_none()
      }
      NextBatchCursor::Manifests(next) => {
        self.taker.stage == Stage::Manifests(next.at)
          && self
            .taker
            .last_identity
            .is_some_and(|(node, _)| node == next.prev_node)
      }
    }
  }

  /// Prepares a batch of changelog revisions for parallel verification.
  fn prepare_changelog_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    start: usize,
    (max_bytes, max_item_bytes, max_items): (u64, u64, usize),
  ) -> Option<Vec<BatchWork>> {
    let mut items: Vec<ChangelogWork> = Vec::new();
    let mut batch_idx: BTreeMap<Node, usize> = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    let mut at = start;
    while items.len() < max_items {
      let Ok(Some((revision, place))) = self.frame.placed(payload, &self.frame.0.changelog, at)
      else {
        break;
      };
      if !self.can_batch_linear(Log::Changelog, &revision, &batch_idx, store) {
        break;
      }
      let Some(base) =
        self.lookup_linear_base(Log::Changelog, &revision, &items, &batch_idx, store, |w| {
          w.text.as_slice()
        })
      else {
        break;
      };
      let mut trial = *admission;
      let Ok(text) = delta::apply(base.bytes.as_ref(), revision.data, &mut trial) else {
        break;
      };
      let text_u64 = to_u64(text.len());
      if text_u64 > max_item_bytes {
        break;
      }
      let Some(place) = whole_place(revision.base, revision.data, place) else {
        break;
      };
      let work_bytes = text_u64.saturating_add(to_u64(batch_item_overhead()));
      if !items.is_empty() && total_bytes.saturating_add(work_bytes) > max_bytes {
        break;
      }
      let idx_in_batch = items.len();
      batch_idx.insert(revision.node, idx_in_batch);
      total_bytes = total_bytes.saturating_add(work_bytes);
      items.push(ChangelogWork {
        meta: rev_meta(&revision),
        place,
        text,
        base_identity: base.identity,
        room_left: admission.left(),
        base_rebuilt: base.rebuilt,
        window: store.window(),
      });
      at = at.saturating_add(1);
    }
    (items.len() >= MIN_BATCH_ITEMS).then(|| {
      items
        .into_iter()
        .map(|work| BatchWork::Changelog(Box::new(work)))
        .collect()
    })
  }

  /// Derived chunking plan `(max_chunks, chunk_rev_cap, chunk_step_budget)` for splitting a linear
  /// manifest run across `shards` within `max_bytes` (R3). Half of `max_bytes` budgets worker
  /// seed + scratch buffers; the remainder budgets per-step deltas and returned texts.
  fn manifest_chain_plan(
    (max_bytes, max_items, shards): (u64, usize, usize),
    (seed_len, remaining_revs): (usize, usize),
  ) -> Option<(usize, usize, u64)> {
    let seed_cost = to_u64(seed_len)
      .saturating_mul(2)
      .saturating_add(manifest_chain_overhead())
      .max(1);
    let seed_budget = max_bytes.checked_div(2).unwrap_or(0);
    let max_chunks = usize::try_from(seed_budget.checked_div(seed_cost).unwrap_or(0))
      .unwrap_or(usize::MAX)
      .min(shards.max(1))
      .min(remaining_revs);
    if max_chunks == 0 || remaining_revs < MIN_BATCH_ITEMS {
      return None;
    }
    let step_budget = max_bytes.saturating_sub(seed_cost.saturating_mul(to_u64(max_chunks)));
    let chunk_step_budget = step_budget
      .checked_div(to_u64(max_chunks))
      .unwrap_or(0)
      .max(manifest_delta_spec_overhead());
    let chunk_rev_cap = remaining_revs.min(max_items).div_ceil(max_chunks).max(1);
    Some((max_chunks, chunk_rev_cap, chunk_step_budget))
  }

  /// Prepares contiguous linear manifest delta chains partitioned across `shards` using reusable
  /// scratch buffers on the owner shard so 500–1,000+ manifests verify per scatter round without
  /// per-revision full-text copies across shards.
  fn prepare_manifest_chains_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    start: usize,
    limits: (u64, u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let seed = self.initial_manifest_prev_chain(store, start)?;
    let empty = BTreeSet::new();
    self.prepare_manifest_chains_from(payload, store, admission, seed, &empty, limits)
  }

  /// Builds [`BatchWork::ManifestChain`] chunks starting from an explicit manifest predecessor
  /// state (used both for the live intake stage and speculative next-batch pipelining).
  fn prepare_manifest_chains_from<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    seed: ManifestChainSeed,
    extra_seen: &BTreeSet<Node>,
    (max_bytes, max_item_bytes, max_items, shards): (u64, u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let remaining = self.frame.0.manifests.len().saturating_sub(seed.start);
    let (max_chunks, chunk_rev_cap, chunk_step_budget) = Self::manifest_chain_plan(
      (max_bytes, max_items, shards),
      (seed.cur_text.len(), remaining),
    )?;
    let mut seed_id = seed.seed_id;
    let scratch_cap = seed.cur_text.len();
    let mut cursor = ManifestChainCursor {
      at: seed.start,
      prev_node: seed.prev_node,
      chain_bytes: seed.chain_bytes,
      cur_text: seed.cur_text,
      scratch: Vec::with_capacity(scratch_cap),
      batch_seen: BTreeSet::new(),
    };
    let mut chunks: Vec<ManifestChainWork> = Vec::with_capacity(max_chunks);
    let mut total_revs: usize = 0;
    for _ in 0..max_chunks {
      let remaining_items = max_items.saturating_sub(total_revs).min(chunk_rev_cap);
      if remaining_items == 0 {
        break;
      }
      let seed_text = cursor.cur_text.clone();
      let chunk_seed_id = seed_id.take();
      let (specs, text_bytes) = self.collect_one_manifest_chunk(
        payload,
        (store, admission),
        &mut cursor,
        extra_seen,
        (remaining_items, max_item_bytes, chunk_step_budget),
      );
      if specs.is_empty() {
        break;
      }
      total_revs = total_revs.saturating_add(specs.len());
      chunks.push(ManifestChainWork {
        seed_text,
        seed_identity: chunk_seed_id,
        total_text_bytes: text_bytes,
        room_left: admission.left(),
        window: store.window(),
        revisions: specs,
      });
    }
    if total_revs < MIN_BATCH_ITEMS {
      return None;
    }
    if let Some(last_spec) = chunks.last_mut().and_then(|c| c.revisions.last_mut()) {
      last_spec.keep_text = true;
    }
    let next_cursor = (cursor.at < self.frame.0.manifests.len()).then(|| {
      NextBatchCursor::Manifests(Box::new(ManifestNextCursor {
        at: cursor.at,
        prev_node: cursor.prev_node,
        prev_text: cursor.cur_text,
        chain_bytes: cursor.chain_bytes,
        seen_nodes: cursor.batch_seen,
      }))
    });
    let work = chunks
      .into_iter()
      .map(|chunk| BatchWork::ManifestChain(Box::new(chunk)))
      .collect();
    Some((work, next_cursor))
  }

  /// Collects one linear manifest sub-chain into `Vec<ManifestDeltaSpec>`, advancing `cur_text`
  /// in place via `delta::apply_into` so zero per-revision manifest buffers are allocated.
  fn collect_one_manifest_chunk<S: Source + ?Sized>(
    &self,
    payload: &S,
    (store, admission): (&ContentStore, &Admission),
    cursor: &mut ManifestChainCursor,
    extra_seen: &BTreeSet<Node>,
    (rev_cap, max_item_bytes, step_budget): (usize, u64, u64),
  ) -> (Vec<ManifestDeltaSpec>, u64) {
    let mut specs = Vec::new();
    let mut step_bytes: u64 = 0;
    let mut text_bytes: u64 = 0;
    while specs.len() < rev_cap {
      let Ok(Some((revision, place))) =
        self
          .frame
          .placed(payload, &self.frame.0.manifests, cursor.at)
      else {
        break;
      };
      if revision.base != cursor.prev_node
        || revision.is_full_text()
        || !self.can_batch_linear_sets(
          Log::Manifest,
          &revision,
          &cursor.batch_seen,
          extra_seen,
          store,
        )
      {
        break;
      }
      let mut trial = *admission;
      if delta::apply_into(
        &cursor.cur_text,
        revision.data,
        &mut cursor.scratch,
        &mut trial,
      )
      .is_err()
      {
        break;
      }
      let text_u64 = to_u64(cursor.scratch.len());
      if text_u64 > max_item_bytes {
        break;
      }
      let grown = cursor
        .chain_bytes
        .saturating_add(to_u64(revision.data.len()));
      let needs_whole = grown > text_u64;
      let based_later = self.frame.based_later(&self.frame.0.manifests, cursor.at);
      let returned_bytes = (if needs_whole { text_u64 } else { 0 })
        .saturating_add(if based_later { text_u64 } else { 0 });
      let this_step = to_u64(revision.data.len())
        .saturating_add(returned_bytes)
        .saturating_add(manifest_delta_spec_overhead());
      if !specs.is_empty() && step_bytes.saturating_add(this_step) > step_budget {
        break;
      }
      core::mem::swap(&mut cursor.cur_text, &mut cursor.scratch);
      cursor.chain_bytes = if needs_whole { 0 } else { grown };
      cursor.prev_node = revision.node;
      cursor.batch_seen.insert(revision.node);
      step_bytes = step_bytes.saturating_add(this_step);
      text_bytes = text_bytes.saturating_add(text_u64);
      specs.push(ManifestDeltaSpec {
        meta: rev_meta(&revision),
        place,
        delta: revision.data.to_vec(),
        needs_whole,
        keep_text: based_later,
        based_later,
        last_on_base: self.frame.last_on_base(&self.frame.0.manifests, cursor.at),
      });
      cursor.at = cursor.at.saturating_add(1);
    }
    (specs, text_bytes)
  }

  /// Returns the immediately preceding manifest's [`ManifestChainSeed`] when the manifest log is
  /// non-empty and resident in RAM, or `None` otherwise.
  fn initial_manifest_prev_chain(
    &self,
    store: &ContentStore,
    start: usize,
  ) -> Option<ManifestChainSeed> {
    let prev_rev = self.taker.fork.len(store, Log::Manifest).checked_sub(1)?;
    let row = self.taker.fork.revision(store, Log::Manifest, prev_rev)?;
    if let Some((node, text)) = &self.taker.last
      && *node == row.node
    {
      let seed_id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == row.node)
        .map(|(_, id)| id);
      return Some(ManifestChainSeed {
        start,
        prev_node: row.node,
        cur_text: text.clone(),
        chain_bytes: row.chain,
        seed_id,
      });
    }
    let cur_text = self
      .taker
      .fork
      .revision_text(store, Log::Manifest, prev_rev)?;
    let id = *blake3::hash(&cur_text).as_bytes();
    Some(ManifestChainSeed {
      start,
      prev_node: row.node,
      cur_text,
      chain_bytes: row.chain,
      seed_id: Some(id),
    })
  }

  /// Prepares a batch of manifest revisions for parallel verification.
  fn prepare_manifest_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    start: usize,
    (max_bytes, max_item_bytes, max_items): (u64, u64, usize),
  ) -> Option<Vec<BatchWork>> {
    let initial_prev = self.initial_manifest_prev(store)?;
    let mut prev_node = initial_prev.as_ref().map(|(node, _)| *node);
    let mut items: Vec<ManifestWork> = Vec::new();
    let mut batch_idx: BTreeMap<Node, usize> = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    let mut at = start;
    while items.len() < max_items {
      let Ok(Some((revision, place))) = self.frame.placed(payload, &self.frame.0.manifests, at)
      else {
        break;
      };
      if !self.can_batch_linear(Log::Manifest, &revision, &batch_idx, store) {
        break;
      }
      let Some(base) =
        self.lookup_linear_base(Log::Manifest, &revision, &items, &batch_idx, store, |w| {
          w.text.as_slice()
        })
      else {
        break;
      };
      let mut trial = *admission;
      let Ok(text) = delta::apply(base.bytes.as_ref(), revision.data, &mut trial) else {
        break;
      };
      let text_u64 = to_u64(text.len());
      if text_u64 > max_item_bytes {
        break;
      }
      let Some(place) = whole_place(revision.base, revision.data, place) else {
        break;
      };
      let base_matches_prev = prev_node.is_some_and(|prev| prev == revision.base);
      let prev_slice = if !base_matches_prev {
        prev_node.and_then(|pnode| {
          let bytes = items
            .last()
            .map(|w| w.text.as_slice())
            .or_else(|| initial_prev.as_ref().map(|(_, text)| text.as_ref()))?;
          Some((pnode, bytes))
        })
      } else {
        None
      };
      let prev_bytes = prev_slice.map_or(0, |(_, bytes)| to_u64(bytes.len()));
      let work_bytes = text_u64
        .saturating_add(to_u64(revision.data.len()))
        .saturating_add(prev_bytes)
        .saturating_add(manifest_item_overhead());
      if !items.is_empty() && total_bytes.saturating_add(work_bytes) > max_bytes {
        break;
      }
      let prev_for_delta = prev_slice.map(|(pnode, bytes)| (pnode, bytes.to_vec()));
      let idx_in_batch = items.len();
      batch_idx.insert(revision.node, idx_in_batch);
      prev_node = Some(revision.node);
      total_bytes = total_bytes.saturating_add(work_bytes);
      items.push(ManifestWork {
        meta: rev_meta(&revision),
        place,
        text,
        delta: revision.data.to_vec(),
        is_full_text: revision.is_full_text(),
        base_matches_prev,
        prev_for_delta,
        base_identity: base.identity,
        based_later: self.frame.based_later(&self.frame.0.manifests, at),
        last_on_base: self.frame.last_on_base(&self.frame.0.manifests, at),
        base_rebuilt: base.rebuilt,
      });
      at = at.saturating_add(1);
    }
    (items.len() >= MIN_BATCH_ITEMS).then(|| {
      items
        .into_iter()
        .map(|work| BatchWork::Manifest(Box::new(work)))
        .collect()
    })
  }

  /// Returns the immediately preceding manifest's `(node, text)` when resident in RAM (`self.last`
  /// or `fork`), `Some(None)` if the manifest log is empty, or `None` if a `StoreAsk` is needed.
  fn initial_manifest_prev<'a>(
    &'a self,
    store: &ContentStore,
  ) -> Option<Option<(Node, Cow<'a, [u8]>)>> {
    if let Some((node, text)) = &self.taker.last {
      return Some(Some((*node, Cow::Borrowed(text.as_slice()))));
    }
    let Some(prev_rev) = self.taker.fork.len(store, Log::Manifest).checked_sub(1) else {
      return Some(None);
    };
    let row = self.taker.fork.revision(store, Log::Manifest, prev_rev)?;
    let text = self
      .taker
      .fork
      .revision_text(store, Log::Manifest, prev_rev)?;
    Some(Some((row.node, Cow::Owned(text))))
  }

  /// Prepares consecutive self-contained file groups for parallel delta-apply + SHA-1DC + BLAKE3,
  /// keeping combined input and upper-bounded unpacked output strictly within `max_bytes`.
  fn prepare_file_groups_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (start_file, exclude_paths): (usize, &BTreeSet<Vec<u8>>),
    (max_bytes, max_item_bytes, shard_share, max_items): (u64, u64, u64, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let mut groups: Vec<BatchWork> = Vec::new();
    let mut batch_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut total_bytes: u64 = 0;
    let mut file = start_file;
    while groups.len() < max_items {
      let Some((name, revisions)) = self.frame.0.files.get(file).cloned() else {
        break;
      };
      let Ok(path) = payload.bytes(name) else {
        break;
      };
      if audit(path).is_err()
        || revisions.is_empty()
        || exclude_paths.contains(path)
        || !batch_paths.insert(path.to_vec())
      {
        break;
      }
      let Some((work, unpacked_cap, work_mem)) = self.build_file_group_work(
        payload,
        store,
        admission.left(),
        (file, path, &revisions),
        (max_item_bytes, max_bytes),
      ) else {
        break;
      };
      // A multi-revision file whose unpacked texts exceed one shard's share (or the batch budget)
      // splits across all shards via `prepare_file_revs_batch` rather than running on one shard.
      if work.revisions.len() >= MIN_BATCH_ITEMS
        && (unpacked_cap > shard_share || work_mem > max_bytes)
      {
        break;
      }
      if !groups.is_empty() && total_bytes.saturating_add(work_mem) > max_bytes {
        break;
      }
      total_bytes = total_bytes.saturating_add(work_mem);
      groups.push(BatchWork::FileGroup(Box::new(work)));
      file = file.saturating_add(1);
    }
    if groups.is_empty() {
      return None;
    }
    let single_rev_only = groups.len() == 1
      && matches!(
        groups.first(),
        Some(BatchWork::FileGroup(group)) if group.revisions.len() < MIN_BATCH_ITEMS
      );
    if single_rev_only {
      return None;
    }
    let next_cursor = (file < self.frame.0.files.len()).then_some(NextBatchCursor::FileGroups {
      next_file: file,
      prev_paths: batch_paths,
    });
    Some((groups, next_cursor))
  }

  /// Checks whether one revision inside a candidate [`FileGroupWork`] is eligible for parallel
  /// worker execution (`S7c1`/`S7c2`: skips LSM probes when the log/repo started empty).
  fn file_group_rev_eligible(
    &self,
    log: Log<'_>,
    revision: &Revision<'_>,
    seen: &BTreeMap<Node, u64>,
    log_empty: bool,
    store: &ContentStore,
  ) -> bool {
    if revision.flags != 0
      || seen.contains_key(&revision.node)
      || (!log_empty && self.taker.fork.rev(store, log, &revision.node).is_some())
      || !self.taker.has_changelog_link(&revision.link, store)
    {
      return false;
    }
    [revision.p1, revision.p2].into_iter().all(|parent| {
      parent == NULL_NODE
        || seen.contains_key(&parent)
        || (!log_empty && self.taker.fork.rev(store, log, &parent).is_some())
    })
  }

  /// Packages one file group into [`FileGroupWork`] if every revision in it is new, well-linked,
  /// and resolves cleanly within the group (or against one resident fork base). Returns the work
  /// item, its exact mpatch unpacked output upper bound, and its total memory footprint.
  fn build_file_group_work<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    room_left: u64,
    (file_idx, path, revisions): (usize, &[u8], &Range<usize>),
    (max_item_bytes, max_group_bytes): (u64, u64),
  ) -> Option<(FileGroupWork, u64, u64)> {
    let log = Log::File(path);
    let log_empty = self.taker.log_empty_at_start(log);
    let mut seen_max: BTreeMap<Node, u64> = BTreeMap::new();
    let mut specs: Vec<FileDeltaSpec> = Vec::with_capacity(revisions.len());
    let mut seed_base: Option<(Node, Vec<u8>, [u8; 32])> = None;
    let mut raw_bytes: u64 = 0;
    let mut unpacked_cap: u64 = 0;
    for at in 0..revisions.len() {
      let (revision, place) = self.frame.placed(payload, revisions, at).ok()??;
      if !self.file_group_rev_eligible(log, &revision, &seen_max, log_empty, store) {
        return None;
      }
      if revision.base != NULL_NODE && !seen_max.contains_key(&revision.base) {
        if log_empty {
          return None;
        }
        if let Some((seed_node, _, _)) = &seed_base {
          if *seed_node != revision.base {
            return None;
          }
        } else {
          let held = IndexHeld::new(&self.taker.fork, store);
          let text = held.file_text(path, &revision.base)?.into_owned();
          let id = *blake3::hash(&text).as_bytes();
          seed_base = Some((revision.base, text, id));
        }
      }
      let rev_bound =
        revision_unpacked_bound(revision.base, revision.data.len(), &seen_max, &seed_base);
      seen_max.insert(revision.node, rev_bound);
      unpacked_cap = unpacked_cap.saturating_add(rev_bound);
      raw_bytes = raw_bytes.saturating_add(to_u64(revision.data.len()));
      specs.push(FileDeltaSpec {
        at,
        meta: rev_meta(&revision),
        place,
        delta: revision.data.to_vec(),
        based_later: self.frame.based_later(revisions, at),
        last_on_base: self.frame.last_on_base(revisions, at),
      });
    }
    let seed_len = seed_base.as_ref().map_or(0, |(_, text, _)| text.len());
    let work_mem = file_group_memory(
      (raw_bytes, unpacked_cap, specs.len()),
      (path.len(), seed_len),
    );
    Some((
      FileGroupWork {
        file_idx,
        path: path.to_vec(),
        max_item_bytes,
        max_group_bytes: unpacked_cap.min(max_group_bytes),
        room_left,
        window: store.window(),
        seed_base,
        revisions: specs,
      },
      unpacked_cap,
      work_mem,
    ))
  }

  /// Prepares a batch of revisions within file group `file_idx` (open or starting at `at == 0`),
  /// enabling multi-shard verification of huge single files.
  fn prepare_file_revs_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (file_idx, start_at): (usize, usize),
    (max_bytes, max_item_bytes, max_items): (u64, u64, usize),
  ) -> Option<Vec<BatchWork>> {
    let (name, revisions) = self.frame.0.files.get(file_idx)?;
    let path = match self.taker.path.as_deref() {
      Some(path) => path,
      None => {
        let path = payload.bytes(name.clone()).ok()?;
        audit(path).ok()?;
        path
      }
    };
    let log = Log::File(path);
    let mut items: Vec<FileRevWork> = Vec::new();
    let mut batch_idx: BTreeMap<Node, usize> = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    let mut at = start_at;
    while items.len() < max_items {
      let Ok(Some((revision, place))) = self.frame.placed(payload, revisions, at) else {
        break;
      };
      if !self.can_batch_linear(log, &revision, &batch_idx, store) {
        break;
      }
      let Some(base) = self.lookup_linear_base(log, &revision, &items, &batch_idx, store, |w| {
        w.text.as_slice()
      }) else {
        break;
      };
      let mut trial = *admission;
      let Ok(text) = delta::apply(base.bytes.as_ref(), revision.data, &mut trial) else {
        break;
      };
      let text_u64 = to_u64(text.len());
      if text_u64 > max_item_bytes {
        break;
      }
      let Some(place) = whole_place(revision.base, revision.data, place) else {
        break;
      };
      let based_later = self.frame.based_later(revisions, at);
      let extra_kept = if based_later { text_u64 } else { 0 };
      let work_bytes = text_u64
        .saturating_add(extra_kept)
        .saturating_add(to_u64(path.len()))
        .saturating_add(file_rev_item_overhead());
      if !items.is_empty() && total_bytes.saturating_add(work_bytes) > max_bytes {
        break;
      }
      let idx_in_batch = items.len();
      batch_idx.insert(revision.node, idx_in_batch);
      total_bytes = total_bytes.saturating_add(work_bytes);
      let is_last_in_group = at.saturating_add(1) >= revisions.len();
      items.push(FileRevWork {
        file_idx,
        at,
        is_last_in_group,
        path: path.to_vec(),
        meta: rev_meta(&revision),
        place,
        text,
        base_identity: base.identity,
        based_later,
        last_on_base: self.frame.last_on_base(revisions, at),
        keep_text: true,
        base_rebuilt: base.rebuilt,
        window: store.window(),
      });
      at = at.saturating_add(1);
    }
    // Only the last item (when more revisions follow in this group) or items marked `based_later`
    // need their text returned to shard 0.
    let last_idx = items.len().saturating_sub(1);
    for (idx, item) in items.iter_mut().enumerate() {
      item.keep_text = item.based_later || (idx == last_idx && !item.is_last_in_group);
    }
    (items.len() >= MIN_BATCH_ITEMS).then(|| {
      items
        .into_iter()
        .map(|work| BatchWork::FileRev(Box::new(work)))
        .collect()
    })
  }

  /// Checks fast-path eligibility for one revision in a linear batch (`Changelog`, `Manifest`, or
  /// `FileRev`): new, zero flags, known parents, and (for non-changelog) known link.
  fn can_batch_linear(
    &self,
    log: Log<'_>,
    revision: &Revision<'_>,
    batch_idx: &BTreeMap<Node, usize>,
    store: &ContentStore,
  ) -> bool {
    if revision.flags != 0
      || batch_idx.contains_key(&revision.node)
      || self
        .taker
        .seen_revision(log, &revision.node, store)
        .is_some()
    {
      return false;
    }
    if log != Log::Changelog && !self.taker.has_changelog_link(&revision.link, store) {
      return false;
    }
    [revision.p1, revision.p2].into_iter().all(|parent| {
      parent == NULL_NODE
        || batch_idx.contains_key(&parent)
        || self.taker.log_has_node(log, &parent, store)
    })
  }

  /// Checks fast-path eligibility for one revision in a linear chain batch against both the
  /// current batch's `batch_seen` nodes and an optional preceding speculative batch's `extra_seen`.
  fn can_batch_linear_sets(
    &self,
    log: Log<'_>,
    revision: &Revision<'_>,
    batch_seen: &BTreeSet<Node>,
    extra_seen: &BTreeSet<Node>,
    store: &ContentStore,
  ) -> bool {
    if revision.flags != 0
      || batch_seen.contains(&revision.node)
      || extra_seen.contains(&revision.node)
      || self
        .taker
        .seen_revision(log, &revision.node, store)
        .is_some()
    {
      return false;
    }
    if log != Log::Changelog && !self.taker.has_changelog_link(&revision.link, store) {
      return false;
    }
    [revision.p1, revision.p2].into_iter().all(|parent| {
      parent == NULL_NODE
        || batch_seen.contains(&parent)
        || extra_seen.contains(&parent)
        || self.taker.log_has_node(log, &parent, store)
    })
  }

  /// Resolves `revision.base` from the current in-progress batch, `self.taker.last`,
  /// `self.taker.cache`, or the resident fork without allocating when already in RAM.
  fn lookup_linear_base<'a, T>(
    &'a self,
    log: Log<'_>,
    revision: &Revision<'_>,
    items: &'a [T],
    batch_idx: &BTreeMap<Node, usize>,
    store: &'a ContentStore,
    text_of: impl Fn(&'a T) -> &'a [u8],
  ) -> Option<LinearBase<'a>> {
    if revision.base == NULL_NODE {
      return Some(LinearBase {
        bytes: Cow::Borrowed(&[]),
        identity: None,
        rebuilt: false,
      });
    }
    if let Some(&idx) = batch_idx.get(&revision.base) {
      let item = items.get(idx)?;
      return Some(LinearBase {
        bytes: Cow::Borrowed(text_of(item)),
        identity: None,
        rebuilt: false,
      });
    }
    if let Some((node, text)) = &self.taker.last
      && *node == revision.base
    {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == revision.base)
        .map(|(_, id)| id)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(LinearBase {
        bytes: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      });
    }
    if matches!(log, Log::File(_) | Log::Manifest)
      && let Some(text) = self.taker.cache.held.get(&revision.base)
    {
      let id = self
        .taker
        .cache
        .identity(&revision.base)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(LinearBase {
        bytes: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      });
    }
    let held = IndexHeld::new(&self.taker.fork, store);
    let text = match log {
      Log::Changelog => held.changeset_text(&revision.base),
      Log::Manifest => held.manifest_text(&revision.base),
      Log::File(path) => held.file_text(path, &revision.base),
    }?;
    let owned = text.into_owned();
    let id = *blake3::hash(&owned).as_bytes();
    Some(LinearBase {
      bytes: Cow::Owned(owned),
      identity: Some(id),
      rebuilt: true,
    })
  }

  /// Commits a batch of verified [`BatchDone`] results in exact changegroup order on the owner
  /// shard. Refusal or `PastAdmission` at item `k` stops cleanly after committing `0..k`, leaving
  /// `self.taker.stage` positioned exactly at `k`.
  pub fn apply_batch(
    &mut self,
    store: &mut ContentStore,
    admission: &mut Admission,
    done: Vec<BatchDone>,
  ) -> Result<(), Refused> {
    let mut batch_identities: BTreeMap<Node, [u8; 32]> = BTreeMap::new();
    for item in done {
      match item {
        BatchDone::Changelog(res) => {
          self
            .taker
            .apply_changelog_done((*res)?, &mut batch_identities, (store, admission))?;
        }
        BatchDone::Manifest(res) => {
          self
            .taker
            .apply_manifest_done((*res)?, &mut batch_identities, (store, admission))?;
        }
        BatchDone::ManifestChain(res) => {
          self.taker.apply_manifest_chain_done(
            (*res)?,
            &mut batch_identities,
            (store, admission),
          )?;
        }
        BatchDone::FileGroup(group) => {
          if !self
            .taker
            .apply_file_group_done(*group, (store, admission))?
          {
            break;
          }
        }
        BatchDone::FileRev(res) => {
          self
            .taker
            .apply_file_rev_done((*res)?, &mut batch_identities, (store, admission))?;
        }
      }
      if self.taker.merge_step(store)?.is_some() {
        // Keep LSM merge work bounded between items; finish any remaining steps before next batch.
      }
    }
    Ok(())
  }
}

impl Taker {
  /// Commits one worker-verified changelog revision in stream order.
  fn apply_changelog_done(
    &mut self,
    done: ChangelogDone,
    batch_identities: &mut BTreeMap<Node, [u8; 32]>,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<(), Refused> {
    let mut trial = *admission;
    trial.charge_items::<(Node, Node)>(2)?;
    if !self.known_changesets.contains(&done.meta.node) {
      trial.charge_items::<Node>(1)?;
    }
    let next_rev = self
      .next_rev
      .unwrap_or_else(|| self.fork.len(store, Log::Changelog));
    let logged = self.logged_of(Log::Changelog, next_rev, &mut trial)?;
    trial.charge_items::<Node>(1)?;
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(CHANGELOG_PATH.len()))?;
    let base = resolve_base_identity(done.meta.base, done.base_identity, batch_identities);
    let identity = done.hashed.identity().0;
    let text_len = done.hashed.len();
    let arrived = Arrived {
      node: done.meta.node,
      p1: done.meta.p1,
      p2: done.meta.p2,
      link: done.meta.link,
      text: Vec::new(),
    };
    let mut room = *admission;
    let kept_one = keep_one_prepared(
      &mut self.fork,
      store,
      Log::Changelog,
      (&arrived, None),
      (
        None,
        Some(next_rev),
        Some(PrecomputedKeep::Changeset {
          hashed: done.hashed.as_ref(),
          manifest: done.manifest,
          branch: &done.branch,
          closed: done.closed,
        }),
      ),
      &mut room,
    )?;
    let text = done.hashed.into_bytes();
    *admission = trial;
    self.next_rev = Some(kept_one.map_or(next_rev, |info| info.rev).saturating_add(1));
    self.known_changesets.insert(done.meta.node);
    self.note_changeset_head(done.meta.node, done.meta.p1, done.meta.p2, done.manifest);
    self.manifest_of.push((done.meta.node, done.manifest));
    self.intaken.changesets.push(done.meta.node);
    self.note_logged(logged);
    self.brought.insert(done.meta.node);
    self.intaken.kept = self.intaken.kept.saturating_add(1);
    self.intaken.bytes = self.intaken.bytes.saturating_add(to_u64(text_len));
    self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(to_u64(text_len));
    if done.base_rebuilt {
      self.intaken.rebuilt = self.intaken.rebuilt.saturating_add(1);
    }
    self.record_kept_text(
      Log::Changelog,
      CHANGELOG_PATH,
      done.meta.node,
      (identity, to_u64(text_len), base, done.place),
      (kept_one, next_rev),
    );
    batch_identities.insert(done.meta.node, identity);
    self.last_identity = Some((done.meta.node, identity));
    if let Some((_, old)) = self.last.replace((done.meta.node, text)) {
      self.spares.give(old);
    }
    if let Stage::Changelog(at) = self.stage {
      self.stage = Stage::Changelog(at.saturating_add(1));
    }
    Ok(())
  }

  /// Commits one worker-verified manifest revision in stream order.
  fn apply_manifest_done(
    &mut self,
    done: ManifestDone,
    batch_identities: &mut BTreeMap<Node, [u8; 32]>,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<(), Refused> {
    let mut trial = *admission;
    let awaited = self.filter_awaited_written(done.written, (store, &mut trial))?;
    let next_rev = self
      .next_rev
      .unwrap_or_else(|| self.fork.len(store, Log::Manifest));
    let logged = self.logged_of(Log::Manifest, next_rev, &mut trial)?;
    trial.charge_items::<Node>(1)?;
    if !self.known_manifests.contains(&done.meta.node) {
      trial.charge_items::<Node>(1)?;
    }
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(MANIFEST_PATH.len()))?;
    let base = resolve_base_identity(done.meta.base, done.base_identity, batch_identities);
    let identity = done.hashed_text.identity().0;
    let text_len = done.hashed_text.bytes().len();
    let arrived = Arrived {
      node: done.meta.node,
      p1: done.meta.p1,
      p2: done.meta.p2,
      link: done.meta.link,
      text: Vec::new(),
    };
    let delta_slice = done
      .hashed_delta
      .as_ref()
      .map_or(done.delta.as_slice(), Hashed::bytes);
    let incoming_delta = Some(IncomingDelta {
      base: done.delta_base,
      bytes: delta_slice,
      hashed: done.hashed_delta.as_ref().map(Hashed::as_ref),
    });
    let previous = self
      .last
      .as_ref()
      .map(|(node, text)| (node, text.as_slice()));
    let mut room = *admission;
    let kept_one = keep_one_prepared(
      &mut self.fork,
      store,
      Log::Manifest,
      (&arrived, previous),
      (
        None,
        Some(next_rev),
        Some(PrecomputedKeep::Manifest(PrecomputedManifest {
          text: done.hashed_text.bytes(),
          hashed_text: Some(done.hashed_text.as_ref()),
          incoming_delta,
        })),
      ),
      &mut room,
    )?;
    let text = done.hashed_text.into_bytes();
    *admission = trial;
    self.next_rev = Some(kept_one.map_or(next_rev, |info| info.rev).saturating_add(1));
    self.awaited.extend(awaited);
    self.note_logged(logged);
    self.brought.insert(done.meta.node);
    self.known_manifests.insert(done.meta.node);
    self.intaken.kept = self.intaken.kept.saturating_add(1);
    self.intaken.bytes = self.intaken.bytes.saturating_add(to_u64(text_len));
    self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(to_u64(text_len));
    if done.base_rebuilt {
      self.intaken.rebuilt = self.intaken.rebuilt.saturating_add(1);
    }
    self.record_kept_text(
      Log::Manifest,
      MANIFEST_PATH,
      done.meta.node,
      (identity, to_u64(text_len), base, done.place),
      (kept_one, next_rev),
    );
    batch_identities.insert(done.meta.node, identity);
    if done.last_on_base {
      self.cache.release(&done.meta.base, &mut self.spares);
    }
    let prev_id = self.last_identity;
    if let Some((prev_node, prev_text)) = self.last.take() {
      if self.last_later {
        self.cache.put_with_identity(
          prev_node,
          prev_text,
          prev_id.filter(|(n, _)| *n == prev_node).map(|(_, id)| id),
          admission.left(),
          &mut self.spares,
        );
      } else {
        self.spares.give(prev_text);
      }
    }
    self.last_identity = Some((done.meta.node, identity));
    self.last_later = done.based_later;
    self.last = Some((done.meta.node, text));
    if let Stage::Manifests(at) = self.stage {
      self.stage = Stage::Manifests(at.saturating_add(1));
    }
    Ok(())
  }

  /// Commits one worker-verified contiguous linear manifest chain in exact stream order.
  fn apply_manifest_chain_done(
    &mut self,
    done: ManifestChainDone,
    batch_identities: &mut BTreeMap<Node, [u8; 32]>,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<(), Refused> {
    let start_next = self
      .next_rev
      .unwrap_or_else(|| self.fork.len(store, Log::Manifest));
    let mut chain = start_next
      .checked_sub(1)
      .and_then(|prev| self.fork.revision(store, Log::Manifest, prev))
      .map_or(0, |row| row.chain);
    for rev in done.revs {
      chain =
        self.apply_one_manifest_chain_rev(rev, chain, batch_identities, (store, admission))?;
      let _ = self.merge_step(store)?;
    }
    Ok(())
  }

  /// Commits one verified revision from [`ManifestChainDone`] using `PrecomputedKeep::StoredManifest`
  /// so owner-shard storage skips delta encoding and BLAKE3 hashing.
  fn apply_one_manifest_chain_rev(
    &mut self,
    rev: ManifestChainRevDone,
    chain: u64,
    batch_identities: &mut BTreeMap<Node, [u8; 32]>,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<u64, Refused> {
    let mut trial = *admission;
    let awaited = self.filter_awaited_written(rev.written, (store, &mut trial))?;
    let next_rev = self
      .next_rev
      .unwrap_or_else(|| self.fork.len(store, Log::Manifest));
    let logged = self.logged_of(Log::Manifest, next_rev, &mut trial)?;
    trial.charge_items::<Node>(1)?;
    if !self.known_manifests.contains(&rev.meta.node) {
      trial.charge_items::<Node>(1)?;
    }
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(MANIFEST_PATH.len()))?;
    let base =
      resolve_base_identity(rev.meta.base, rev.base_identity, batch_identities).or_else(|| {
        self
          .last_identity
          .filter(|(node, _)| *node == rev.meta.base)
          .map(|(_, id)| id)
      });
    let stored = if rev.is_whole {
      (crate::index::NONE, 0, 0)
    } else {
      let prev_rev = next_rev.saturating_sub(1);
      let delta_len = to_u64(rev.stored_content.len());
      (prev_rev, delta_len, chain.saturating_add(delta_len))
    };
    let arrived = Arrived {
      node: rev.meta.node,
      p1: rev.meta.p1,
      p2: rev.meta.p2,
      link: rev.meta.link,
      text: Vec::new(),
    };
    let mut room = *admission;
    let kept_one = keep_one_prepared(
      &mut self.fork,
      store,
      Log::Manifest,
      (&arrived, None),
      (
        None,
        Some(next_rev),
        Some(PrecomputedKeep::StoredManifest {
          whole: to_u64(rev.text_len),
          content: rev.stored_content.as_ref(),
          stored,
        }),
      ),
      &mut room,
    )?;
    *admission = trial;
    self.next_rev = Some(kept_one.map_or(next_rev, |info| info.rev).saturating_add(1));
    self.awaited.extend(awaited);
    self.note_logged(logged);
    self.brought.insert(rev.meta.node);
    self.known_manifests.insert(rev.meta.node);
    self.intaken.kept = self.intaken.kept.saturating_add(1);
    self.intaken.bytes = self.intaken.bytes.saturating_add(to_u64(rev.text_len));
    self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(to_u64(rev.text_len));
    self.record_kept_text(
      Log::Manifest,
      MANIFEST_PATH,
      rev.meta.node,
      (rev.text_identity, to_u64(rev.text_len), base, rev.place),
      (kept_one, next_rev),
    );
    batch_identities.insert(rev.meta.node, rev.text_identity);
    self.advance_manifest_chain_cache(
      (rev.meta.node, rev.meta.base, rev.text_identity),
      (rev.based_later, rev.last_on_base),
      rev.kept_text,
      admission.left(),
    );
    if let Stage::Manifests(at) = self.stage {
      self.stage = Stage::Manifests(at.saturating_add(1));
    }
    Ok(stored.2)
  }

  /// Updates `self.cache`, `self.last`, and `self.last_identity` after one manifest chain step.
  fn advance_manifest_chain_cache(
    &mut self,
    (node, base, text_identity): (Node, Node, [u8; 32]),
    (based_later, last_on_base): (bool, bool),
    kept_text: Option<Vec<u8>>,
    room_left: u64,
  ) {
    if last_on_base {
      self.cache.release(&base, &mut self.spares);
    }
    let prev_id = self.last_identity;
    if let Some((prev_node, prev_text)) = self.last.take() {
      if self.last_later {
        self.cache.put_with_identity(
          prev_node,
          prev_text,
          prev_id.filter(|(n, _)| *n == prev_node).map(|(_, id)| id),
          room_left,
          &mut self.spares,
        );
      } else {
        self.spares.give(prev_text);
      }
    }
    self.last_identity = Some((node, text_identity));
    self.last_later = based_later;
    self.last = kept_text.map(|t| (node, t));
  }

  /// Commits one worker-verified file group in stream order; returns `Ok(true)` if the entire
  /// group finished (caller may continue to the next group), or `Ok(false)` if the group stopped
  /// early for a large revision or byte bound (caller stops applying further speculative groups).
  fn apply_file_group_done(
    &mut self,
    group: FileGroupDone,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<bool, Refused> {
    if self.path.is_none() {
      self.charge_open_file_path(&group.path, admission)?;
      self.path = Some(group.path.clone());
    }
    let log = Log::File(&group.path);
    for rev in group.revs {
      let mut trial = *admission;
      let next_rev = self.next_rev.unwrap_or_else(|| self.fork.len(store, log));
      let logged = self.logged_of(log, next_rev, &mut trial)?;
      trial.charge_items::<Node>(1)?;
      trial.charge_items::<KeptText>(1)?;
      trial.charge(to_u64(group.path.len()))?;
      let arrived = Arrived {
        node: rev.meta.node,
        p1: rev.meta.p1,
        p2: rev.meta.p2,
        link: rev.meta.link,
        text: Vec::new(),
      };
      let mut room = *admission;
      let kept_one = keep_one_prepared(
        &mut self.fork,
        store,
        log,
        (&arrived, None),
        (
          None,
          Some(next_rev),
          Some(PrecomputedKeep::File(PrecomputedFile {
            text_len: rev.text_len,
            p1: rev.stored_p1,
            p2: rev.stored_p2,
            hashed_bytes: rev.hashed_bytes.as_ref(),
            hashed_block: rev.hashed_block.as_ref().map(PrehashedBytes::as_ref),
          })),
        ),
        &mut room,
      )?;
      *admission = trial;
      self.next_rev = Some(kept_one.map_or(next_rev, |info| info.rev).saturating_add(1));
      self.note_logged(logged);
      self.brought.insert(rev.meta.node);
      self.positions.insert(rev.meta.node, rev.at);
      self.intaken.kept = self.intaken.kept.saturating_add(1);
      self.intaken.bytes = self.intaken.bytes.saturating_add(to_u64(rev.text_len));
      self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(to_u64(rev.text_len));
      self.record_kept_text(
        log,
        &group.path,
        rev.meta.node,
        (
          rev.text_identity,
          to_u64(rev.text_len),
          rev.base_identity,
          rev.place,
        ),
        (kept_one, next_rev),
      );
      self.stage = Stage::Files {
        file: group.file_idx,
        at: rev.at.saturating_add(1),
      };
    }
    if let Some(fault) = group.fault {
      return Err(fault);
    }
    if let Some(resume) = group.resume {
      self.restore_file_resume(resume, group.file_idx, admission.left());
      return Ok(false);
    }
    self.enter(Stage::Files {
      file: group.file_idx.saturating_add(1),
      at: 0,
    });
    Ok(true)
  }

  /// Restores `self.last` and `self.cache` when a worker file group stops early mid-file.
  fn restore_file_resume(&mut self, resume: FileGroupResume, file_idx: usize, room_left: u64) {
    if let Some((_, old)) = self.last.take() {
      self.spares.give(old);
    }
    self.cache.clear(&mut self.spares);
    if let Some((node, text, id)) = resume.last {
      self.last = Some((node, text));
      self.last_identity = Some((node, id));
    } else {
      self.last_identity = None;
    }
    self.last_later = resume.last_later;
    for (node, text, id) in resume.cached {
      self
        .cache
        .put_with_identity(node, text, Some(id), room_left, &mut self.spares);
    }
    self.stage = Stage::Files {
      file: file_idx,
      at: resume.stopped_at,
    };
  }

  /// Commits one worker-verified single file revision in stream order.
  fn apply_file_rev_done(
    &mut self,
    done: FileRevDone,
    batch_identities: &mut BTreeMap<Node, [u8; 32]>,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<(), Refused> {
    if self.path.is_none() {
      self.charge_open_file_path(&done.path, admission)?;
      self.path = Some(done.path.clone());
    }
    let path = done.path;
    let log = Log::File(&path);
    let mut trial = *admission;
    let next_rev = self.next_rev.unwrap_or_else(|| self.fork.len(store, log));
    let logged = self.logged_of(log, next_rev, &mut trial)?;
    trial.charge_items::<Node>(1)?;
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(path.len()))?;
    let base = resolve_base_identity(done.meta.base, done.base_identity, batch_identities);
    let arrived = Arrived {
      node: done.meta.node,
      p1: done.meta.p1,
      p2: done.meta.p2,
      link: done.meta.link,
      text: Vec::new(),
    };
    let mut room = *admission;
    let kept_one = keep_one_prepared(
      &mut self.fork,
      store,
      log,
      (&arrived, None),
      (
        None,
        Some(next_rev),
        Some(PrecomputedKeep::File(PrecomputedFile {
          text_len: done.text_len,
          p1: done.stored_p1,
          p2: done.stored_p2,
          hashed_bytes: done.hashed_bytes.as_ref(),
          hashed_block: done.hashed_block.as_ref().map(PrehashedBytes::as_ref),
        })),
      ),
      &mut room,
    )?;
    *admission = trial;
    self.next_rev = Some(kept_one.map_or(next_rev, |info| info.rev).saturating_add(1));
    self.note_logged(logged);
    self.brought.insert(done.meta.node);
    self.positions.insert(done.meta.node, done.at);
    self.intaken.kept = self.intaken.kept.saturating_add(1);
    self.intaken.bytes = self.intaken.bytes.saturating_add(to_u64(done.text_len));
    self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(to_u64(done.text_len));
    if done.base_rebuilt {
      self.intaken.rebuilt = self.intaken.rebuilt.saturating_add(1);
    }
    self.record_kept_text(
      log,
      &path,
      done.meta.node,
      (done.text_identity, to_u64(done.text_len), base, done.place),
      (kept_one, next_rev),
    );
    batch_identities.insert(done.meta.node, done.text_identity);
    if done.is_last_in_group {
      self.enter(Stage::Files {
        file: done.file_idx.saturating_add(1),
        at: 0,
      });
      return Ok(());
    }
    if done.last_on_base {
      self.cache.release(&done.meta.base, &mut self.spares);
    }
    let prev_id = self.last_identity;
    if let Some((prev_node, prev_text)) = self.last.take() {
      if self.last_later {
        self.cache.put_with_identity(
          prev_node,
          prev_text,
          prev_id.filter(|(n, _)| *n == prev_node).map(|(_, id)| id),
          admission.left(),
          &mut self.spares,
        );
      } else {
        self.spares.give(prev_text);
      }
    }
    self.last_identity = Some((done.meta.node, done.text_identity));
    self.last_later = done.based_later;
    self.last = done.kept_text.map(|text| (done.meta.node, text));
    self.stage = Stage::Files {
      file: done.file_idx,
      at: done.at.saturating_add(1),
    };
    Ok(())
  }

  /// Filters pre-extracted manifest written entries against `self.fork` and `self.awaited`,
  /// charging `admission` identically to [`Taker::awaited_of`].
  fn filter_awaited_written(
    &self,
    written: Vec<(Vec<u8>, Node)>,
    (store, admission): (&ContentStore, &mut Admission),
  ) -> Result<Vec<(Vec<u8>, Node)>, Refused> {
    let mut working = *admission;
    working.charge_items::<(Vec<u8>, Node)>(written.len())?;
    let mut awaited = Vec::new();
    for (path, node) in written {
      let held =
        !self.repo_empty_at_start && self.fork.rev(store, Log::File(&path), &node).is_some();
      let key = (path, node);
      if held || self.awaited.contains(&key) {
        continue;
      }
      if to_u64(self.awaited.len().saturating_add(awaited.len())) >= self.bringing {
        return Err(
          Unverified::MissingFile {
            path: key.0,
            node: key.1,
          }
          .into(),
        );
      }
      admission.charge_items::<(Vec<u8>, Node)>(1)?;
      admission.charge(to_u64(key.0.len()))?;
      awaited.push(key);
    }
    Ok(awaited)
  }

  /// Records a committed revision's [`KeptText`] into `self.cutting` or `self.intaken.texts`.
  fn record_kept_text(
    &mut self,
    log: Log<'_>,
    path: &[u8],
    node: Node,
    (identity, len, base, place): ([u8; 32], u64, Option<[u8; 32]>, Range<u64>),
    (kept_one, next_rev): (Option<KeptOne>, u32),
  ) {
    let kept = KeptText {
      path: path.to_vec(),
      node,
      identity,
      len,
      base,
      place,
    };
    match self.cutting.as_mut() {
      Some(cutting) => {
        let rev = kept_one.map_or(next_rev, |info| info.rev);
        let (contents, stored_bytes) = kept_one.map_or((None, 0), |info| {
          (
            Some(FileContents {
              path: path.to_vec(),
              node,
              bytes: info.bytes,
              block: info.block,
            }),
            info.stored_bytes,
          )
        });
        let charged = to_u64(core::mem::size_of::<KeptText>())
          .saturating_add(to_u64(path.len()))
          .saturating_add(contents.as_ref().map_or(0, |contents| {
            to_u64(core::mem::size_of::<FileContents>()).saturating_add(to_u64(contents.path.len()))
          }));
        cutting.kept((log_of(log), rev), kept, (charged, stored_bytes, contents));
      }
      None => self.intaken.texts.push(kept),
    }
  }
}

/// Extracts [`RevMeta`] from a changegroup [`Revision`].
fn rev_meta(revision: &Revision<'_>) -> RevMeta {
  RevMeta {
    node: revision.node,
    p1: revision.p1,
    p2: revision.p2,
    base: revision.base,
    link: revision.link,
  }
}

/// Resolves a revision's base content identity from either pre-computed `known` or earlier items in
/// the same batch.
fn resolve_base_identity(
  base: Node,
  known: Option<[u8; 32]>,
  batch_identities: &BTreeMap<Node, [u8; 32]>,
) -> Option<[u8; 32]> {
  if base == NULL_NODE {
    return None;
  }
  known.or_else(|| batch_identities.get(&base).copied())
}
