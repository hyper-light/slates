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

use slates_vcs::ContentStore;

use super::super::commit::PrehashedBytes;
use super::super::held::IndexHeld;
use super::super::verify::{Held, LogOf, Unverified};
use super::{Intake, KeptText, Refused, Stage, Taker, audit, log_of};
use crate::changegroup::Revision;
use crate::filerev::FileContents;
use crate::framing::Source;
use crate::index::Log;
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, changeset, delta, filerev, node};

#[path = "intake_bulk.rs"]
mod bulk;
#[path = "intake_compose.rs"]
mod compose_plan;

pub use compose_plan::{
  ChainComposePlan, ComposeDone, ComposeTask, PreparedBatch, run_compose_task,
};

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
/// [`verify_batch_item`] on any shard or `BulkPool` helper (R2: zero `Arc`/locks, pure value
/// movement).
pub enum BatchWork {
  /// One reconstructed changelog revision ready for SHA-1DC check, decode, and BLAKE3 hash.
  Changelog(Box<ChangelogWork>),
  /// One anchor-based manifest sub-chain ready for L2-buffered delta apply, SHA-1DC check,
  /// delta validation, storage delta encoding, and BLAKE3 hashing.
  Manifest(Box<bulk::ManifestChainWork>),
  /// One self-contained file group whose deltas, SHA-1DC checks, splits, and BLAKE3 hashes all run
  /// on a worker shard.
  FileGroup(Box<FileGroupWork>),
  /// One anchor-based single-file revision sub-chain (for large multi-revision files split across
  /// workers without serial owner-shard `delta::apply`).
  FileRevChain(Box<compose_plan::FileRevChainWork>),
}

impl BatchWork {
  /// Estimated byte cost used for LPT load balancing across workers: counts every byte pass
  /// scanned on the worker (including both inputs of `delta::encode_lines` on non-predecessor
  /// manifests so heavy branch-switch manifests dispatch first).
  pub fn weight(&self) -> u64 {
    match self {
      BatchWork::Changelog(work) => to_u64(work.text.len()).max(1),
      BatchWork::Manifest(work) => work.weight(),
      BatchWork::FileGroup(work) => work.max_group_bytes.max(1),
      BatchWork::FileRevChain(work) => work.weight(),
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

/// Verified output produced by [`verify_batch_item`] and committed by [`Intake::apply_batch`].
pub enum BatchDone {
  /// Verified changelog revision.
  Changelog(Box<Result<ChangelogDone, Refused>>),
  /// Verified manifest sub-chain.
  Manifest(Box<bulk::ManifestChainDone>),
  /// Verified (complete or budget-sliced) file group.
  FileGroup(Box<FileGroupDone>),
  /// Verified single-file revision sub-chain.
  FileRevChain(Box<compose_plan::FileRevChainDone>),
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
pub(super) struct FileRevDone {
  file_idx: usize,
  at: usize,
  is_last_in_group: bool,
  path: Vec<u8>,
  meta: RevMeta,
  place: Range<u64>,
  text_len: usize,
  text_identity: [u8; 32],
  keep_text: bool,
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
/// and computes BLAKE3 content identities (`Hashed::of`) for one [`BatchWork`] item.
pub fn verify_batch_item(work: BatchWork) -> BatchDone {
  match work {
    BatchWork::Changelog(work) => BatchDone::Changelog(Box::new(verify_changelog(*work))),
    BatchWork::Manifest(work) => BatchDone::Manifest(Box::new(bulk::verify_manifest_chain(*work))),
    BatchWork::FileGroup(work) => BatchDone::FileGroup(Box::new(verify_file_group(*work))),
    BatchWork::FileRevChain(work) => {
      BatchDone::FileRevChain(Box::new(compose_plan::verify_filerev_chain(*work)))
    }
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

/// Pre-split and BLAKE3-hashed file revision parts returned by [`split_and_hash_file`].
pub(super) struct SplitHashedFile {
  pub(super) stored_p1: Node,
  pub(super) stored_p2: Node,
  pub(super) hashed_bytes: PrehashedBytes,
  pub(super) hashed_block: Option<PrehashedBytes>,
  pub(super) text_identity: [u8; 32],
  pub(super) kept_text: Option<Vec<u8>>,
}

/// Splits a file revision's text into stored parents, optional metadata block, and body, computing
/// single- or multi-window BLAKE3 identities once without double-hashing metadata-free revisions
/// or cloning `text` unless `keep_text && need_owned_kept` requires a separate owned copy.
pub(super) fn split_and_hash_file(
  path: &[u8],
  meta: RevMeta,
  text: Vec<u8>,
  (keep_text, need_owned_kept, window): (bool, bool, usize),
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
  let kept_text = (keep_text && need_owned_kept).then(|| text.clone());
  let hashed_bytes = PrehashedBytes::hash_for_store(text, window);
  let text_identity = hashed_bytes.identity().0;
  Ok(SplitHashedFile {
    stored_p1,
    stored_p2,
    hashed_bytes,
    hashed_block: None,
    text_identity,
    kept_text,
  })
}

/// Locally retained delta-base text inside [`verify_file_group`]: references `revs[idx]`'s
/// single-window [`PrehashedBytes::Single`] buffer with zero cloning when metadata-free, or owns a
/// dedicated buffer for `seed_base`, metadata-bearing, or multi-window bases.
enum GroupBase {
  Rev(usize),
  Owned(Vec<u8>),
}

/// Resolves `base` to its immutable byte slice inside `revs`.
fn group_base_bytes<'a>(base: &'a GroupBase, revs: &'a [FileGroupRevDone]) -> Option<&'a [u8]> {
  match base {
    GroupBase::Owned(bytes) => Some(bytes.as_slice()),
    GroupBase::Rev(idx) => match &revs.get(*idx)?.hashed_bytes {
      PrehashedBytes::Single(hashed) => Some(hashed.bytes()),
      PrehashedBytes::Windows(_) => None,
    },
  }
}

/// Materializes `base` into an owned `Vec<u8>` when a file group stops early into
/// [`FileGroupResume`], recovering bytes safely from both single-window and multi-window
/// [`PrehashedBytes`] entries (`None` if out of range, never silent empty bytes).
fn materialize_group_base(base: GroupBase, revs: &[FileGroupRevDone]) -> Option<Vec<u8>> {
  match base {
    GroupBase::Owned(bytes) => Some(bytes),
    GroupBase::Rev(idx) => match &revs.get(idx)?.hashed_bytes {
      PrehashedBytes::Single(hashed) => Some(hashed.bytes().to_vec()),
      PrehashedBytes::Windows(windows) => Some(windows.clone().into_bytes()),
    },
  }
}

/// Computes the payload range of one file-group revision when its base is null (full text) or
/// non-null (delta).
fn group_rev_place(
  path: &[u8],
  spec: &FileDeltaSpec,
  base_identity: Option<[u8; 32]>,
) -> Result<Range<u64>, Refused> {
  if base_identity.is_some() {
    return Ok(spec.place.clone());
  }
  match delta::whole_text_start(&spec.delta) {
    Some(start) => Ok(spec.place.start.saturating_add(to_u64(start))..spec.place.end),
    None => Err(
      Unverified::NotWhole {
        log: LogOf::File(path.to_vec()),
        node: spec.meta.node,
      }
      .into(),
    ),
  }
}

/// Chooses the `GroupBase` reference retained for subsequent revisions in the same file group.
fn next_group_base(
  kept_text: Option<Vec<u8>>,
  keep_for_later: bool,
  rev_idx: usize,
) -> Option<GroupBase> {
  if let Some(kept) = kept_text {
    Some(GroupBase::Owned(kept))
  } else if keep_for_later {
    Some(GroupBase::Rev(rev_idx))
  } else {
    None
  }
}

/// Reconstructs, verifies, splits, and hashes every revision of a self-contained file group on a
/// worker shard, stopping cleanly if a revision exceeds `window` or the group hits `max_group_bytes`.
fn verify_file_group(work: FileGroupWork) -> FileGroupDone {
  let mut revs = Vec::with_capacity(work.revisions.len());
  let mut last: Option<(Node, GroupBase, [u8; 32])> = None;
  let mut last_later = false;
  let mut cache: BTreeMap<Node, (GroupBase, [u8; 32])> = BTreeMap::new();
  if let Some((seed_node, seed_text, seed_id)) = work.seed_base {
    cache.insert(seed_node, (GroupBase::Owned(seed_text), seed_id));
  }
  let mut accumulated: u64 = 0;
  let mut iter = work.revisions.into_iter().peekable();
  while let Some(spec) = iter.next() {
    let next_base = iter.peek().map(|next| next.meta.base);
    let keep_for_later = spec.based_later || next_base == Some(spec.meta.node);
    let Some((base_slice, base_identity)) = find_local_base(spec.meta.base, &revs, &last, &cache)
    else {
      return FileGroupDone {
        file_idx: work.file_idx,
        path: work.path,
        resume: Some(make_resume(spec.at, &revs, last, last_later, cache)),
        revs,
        fault: None,
      };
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
        resume: Some(make_resume(spec.at, &revs, last, last_later, cache)),
        revs,
        fault: None,
      };
    }
    let place = match group_rev_place(&work.path, &spec, base_identity) {
      Ok(place) => place,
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
    let need_owned = PrehashedBytes::uses_windows(text_len, work.window);
    let split = match split_and_hash_file(
      &work.path,
      spec.meta,
      text,
      (keep_for_later, need_owned, work.window),
    ) {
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
    let rev_idx = revs.len();
    last = next_group_base(split.kept_text, keep_for_later, rev_idx)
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
  revs: &[FileGroupRevDone],
  last: Option<(Node, GroupBase, [u8; 32])>,
  last_later: bool,
  cache: BTreeMap<Node, (GroupBase, [u8; 32])>,
) -> FileGroupResume {
  let last = last
    .and_then(|(node, base, id)| materialize_group_base(base, revs).map(|bytes| (node, bytes, id)));
  let cached = cache
    .into_iter()
    .filter_map(|(node, (base, id))| {
      materialize_group_base(base, revs).map(|bytes| (node, bytes, id))
    })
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
  revs: &'a [FileGroupRevDone],
  last: &'a Option<(Node, GroupBase, [u8; 32])>,
  cache: &'a BTreeMap<Node, (GroupBase, [u8; 32])>,
) -> Option<(&'a [u8], Option<[u8; 32]>)> {
  if base == NULL_NODE {
    return Some((&[], None));
  }
  if let Some((node, held, id)) = last
    && *node == base
  {
    return group_base_bytes(held, revs).map(|bytes| (bytes, Some(*id)));
  }
  cache
    .get(&base)
    .and_then(|(held, id)| group_base_bytes(held, revs).map(|bytes| (bytes, Some(*id))))
}

/// Resolved delta base text and metadata returned by [`Intake::lookup_linear_base`].
pub(super) struct LinearBase<'a> {
  pub(super) bytes: Cow<'a, [u8]>,
  pub(super) identity: Option<[u8; 32]>,
  pub(super) rebuilt: bool,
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

/// Exact unpacked text length of one revision in a Mercurial mpatch delta stream using
/// [`delta::patched_len`] (eliminating additive `base_len + delta_len` inflation on replacement
/// edits while returning `None` on malformed delta headers so serial/chain paths refuse cleanly).
fn revision_patched_len(
  base: Node,
  delta_bytes: &[u8],
  seen_lens: &BTreeMap<Node, u64>,
  seed_base: &Option<(Node, Vec<u8>, [u8; 32])>,
) -> Option<u64> {
  let base_len = if base == NULL_NODE {
    0
  } else if let Some(&len) = seen_lens.get(&base) {
    len
  } else {
    seed_base
      .as_ref()
      .filter(|(node, _, _)| *node == base)
      .map(|(_, text, _)| to_u64(text.len()))?
  };
  delta::patched_len(base_len, delta_bytes).ok()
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

/// Exact predecessor state carried from batch `k` to batch `k + 1` for deterministic
/// double-buffered remote verification (`prepare_batch_from_cursor`).
pub struct LinearBatchCursor {
  /// Next revision index in the active log.
  pub(super) next_at: usize,
  /// Last revision node and full text in batch `k`.
  pub(super) last: (Node, Vec<u8>),
  /// Additional `based_later` revisions in batch `k` (bounded by the batch's own byte cap) so
  /// branch/merge deltas in batch `k + 1` resolve without stalling the remote pipeline.
  pub(super) bases: BTreeMap<Node, Vec<u8>>,
  /// Nodes included in batch `k` so batch `k + 1` recognizes them as known parents and skips
  /// duplicates without waiting for batch `k` to apply.
  pub(super) seen: BTreeSet<Node>,
  /// The manifest delta chain batch `k` was planned to end at, where every row keeps the delta sent (`None` where no
  /// plan can tell, which keeps every text): batch `k + 1` is planned from it, and holds only where the rows end there
  /// ([`Intake::matches_cursor_stage`]).
  pub(super) ending_chain: Option<u64>,
}

/// Deterministic handoff cursor for double-buffering batch `k + 1` onto remote shards while the
/// owner shard commits and lands batch `k` (§4.17.3, R2, R8).
pub enum NextBatchCursor {
  /// Next changelog batch starting at `cursor.next_at`.
  Changelog(Box<LinearBatchCursor>),
  /// Next manifest batch starting at `cursor.next_at`.
  Manifests(Box<LinearBatchCursor>),
  /// Next self-contained file group batch starting at `next_file`, carrying paths already in batch
  /// `k` so duplicate-path groups never overlap.
  FileGroups {
    /// Next file group index to start from.
    next_file: usize,
    /// Paths included in the immediately preceding unapplied file-group batch.
    prev_paths: BTreeSet<Vec<u8>>,
  },
  /// Next single-file revision batch inside `file_idx` starting at `cursor.next_at`.
  FileRevs {
    /// Active file group index.
    file_idx: usize,
    /// Active file path bytes.
    path: Vec<u8>,
    /// Linear predecessor state at the end of batch `k`.
    cursor: Box<LinearBatchCursor>,
  },
}

/// Builds a [`LinearBatchCursor`] from the ending `(next_at, last_node, last_text)`, bounded
/// non-last `based_later` `bases`, and the batch's `batch_idx` keys when more revisions remain in
/// the log (`next_at < log_len`).
fn make_linear_cursor(
  next_at: usize,
  log_len: usize,
  last: Option<(Node, Vec<u8>)>,
  bases: BTreeMap<Node, Vec<u8>>,
  batch_idx: &BTreeMap<Node, usize>,
) -> Option<Box<LinearBatchCursor>> {
  if next_at >= log_len {
    return None;
  }
  let last = last?;
  let seen = batch_idx.keys().copied().collect();
  Some(Box::new(LinearBatchCursor {
    next_at,
    last,
    bases,
    seen,
    ending_chain: None,
  }))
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

  /// Scans a read-only batch plan (`PreparedBatch::Ready` for changelogs/file groups or
  /// `PreparedBatch::Compose` for parallel sub-chain delta composition on manifests/large files).
  pub fn prepare_batch_plan<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (max_bytes, max_items, shards): (u64, usize, usize),
  ) -> Option<PreparedBatch> {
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
          (at, None),
          (max_bytes, max_item_bytes, max_items),
        )
        .map(|(batch, cursor)| PreparedBatch::Ready(batch, cursor)),
      Stage::Manifests(at) => self
        .scan_manifest_plan(
          payload,
          store,
          admission,
          (at, None),
          (max_bytes, max_item_bytes, max_items, shards),
        )
        .map(|plan| PreparedBatch::Compose(Box::new(ChainComposePlan::Manifest(Box::new(plan))))),
      Stage::Files { file, at } => {
        let shard_share = max_bytes
          .checked_div(to_u64(shards.max(1)))
          .unwrap_or(max_bytes)
          .max(to_u64(store.window()));
        if at == 0 && self.taker.path.is_none() {
          let empty = BTreeSet::new();
          if let Some((batch, cursor)) = self.prepare_file_groups_batch(
            payload,
            store,
            admission,
            (file, &empty),
            (max_bytes, max_item_bytes, shard_share, max_items),
          ) {
            return Some(PreparedBatch::Ready(batch, cursor));
          }
        }
        self
          .scan_filerev_plan(
            payload,
            store,
            admission,
            (file, at, None, None),
            (max_bytes, max_item_bytes, max_items, shards),
          )
          .map(|plan| PreparedBatch::Compose(Box::new(ChainComposePlan::FileRev(Box::new(plan)))))
      }
      Stage::ManifestsPresent(_) | Stage::FilesPresent | Stage::Done => None,
    }
  }

  /// Scans batch `k + 1` deterministically from `cursor` as a [`PreparedBatch`] without mutating
  /// `self`.
  pub fn prepare_batch_plan_from_cursor<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    cursor: &NextBatchCursor,
    (max_bytes, max_items, shards): (u64, usize, usize),
  ) -> Option<PreparedBatch> {
    if max_bytes == 0 || max_items == 0 {
      return None;
    }
    let max_item_bytes = batch_item_cap(max_bytes, store.window());
    match cursor {
      NextBatchCursor::Changelog(prev) => self
        .prepare_changelog_batch(
          payload,
          store,
          admission,
          (prev.next_at, Some(prev.as_ref())),
          (max_bytes, max_item_bytes, max_items),
        )
        .map(|(batch, cursor)| PreparedBatch::Ready(batch, cursor)),
      NextBatchCursor::Manifests(prev) => self
        .scan_manifest_plan(
          payload,
          store,
          admission,
          (prev.next_at, Some(prev.as_ref())),
          (max_bytes, max_item_bytes, max_items, shards),
        )
        .map(|plan| PreparedBatch::Compose(Box::new(ChainComposePlan::Manifest(Box::new(plan))))),
      NextBatchCursor::FileGroups {
        next_file,
        prev_paths,
      } => self.prepare_files_cursor_plan(
        payload,
        store,
        admission,
        (*next_file, prev_paths),
        (max_bytes, max_item_bytes, max_items, shards),
      ),
      NextBatchCursor::FileRevs {
        file_idx,
        path,
        cursor: prev,
      } => self
        .scan_filerev_plan(
          payload,
          store,
          admission,
          (
            *file_idx,
            prev.next_at,
            Some(path.as_slice()),
            Some(prev.as_ref()),
          ),
          (max_bytes, max_item_bytes, max_items, shards),
        )
        .map(|plan| PreparedBatch::Compose(Box::new(ChainComposePlan::FileRev(Box::new(plan))))),
    }
  }

  /// Prepares a read-only batch along with a deterministic [`NextBatchCursor`], running any
  /// delta-chain composition inline (synchronous / R8 single-shard entry point).
  pub fn prepare_batch_pipelined<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    limits: (u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    match self.prepare_batch_plan(payload, store, admission, limits)? {
      PreparedBatch::Ready(batch, cursor) => Some((batch, cursor)),
      PreparedBatch::Compose(plan) => plan.finish_inline(),
    }
  }

  /// Prepares batch `k + 1` deterministically from `cursor`, running any delta-chain composition
  /// inline (synchronous / R8 single-shard entry point).
  pub fn prepare_batch_from_cursor<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    cursor: &NextBatchCursor,
    limits: (u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    match self.prepare_batch_plan_from_cursor(payload, store, admission, cursor, limits)? {
      PreparedBatch::Ready(batch, cursor) => Some((batch, cursor)),
      PreparedBatch::Compose(plan) => plan.finish_inline(),
    }
  }

  /// Whether `self` reached the exact clean state expected by a deterministically pipelined batch.
  pub fn matches_cursor(&self, cursor: &NextBatchCursor) -> bool {
    self.batch_ready(1, 1) && self.matches_cursor_stage(cursor)
  }

  /// Whether `self`'s stage, open-file state and manifest chain match `cursor` (with no pending
  /// streaming work), independent of cut segments or active LSM compaction so callers can pre-launch
  /// batch `k + 2` immediately after `apply_batch(k)` before `segments_pipelined` runs.
  pub fn matches_cursor_stage(&self, cursor: &NextBatchCursor) -> bool {
    if self.taker.pending.is_some()
      || self.taker.patched.is_some()
      || self.taker.manifesting.is_some()
    {
      return false;
    }
    match cursor {
      NextBatchCursor::Changelog(prev) => self.taker.stage == Stage::Changelog(prev.next_at),
      NextBatchCursor::Manifests(prev) => {
        self.taker.stage == Stage::Manifests(prev.next_at)
          && (prev.ending_chain.is_none() || prev.ending_chain == self.taker.last_manifest_chain)
      }
      NextBatchCursor::FileGroups { next_file, .. } => {
        self.taker.stage
          == Stage::Files {
            file: *next_file,
            at: 0,
          }
          && self.taker.path.is_none()
      }
      NextBatchCursor::FileRevs {
        file_idx,
        cursor: prev,
        ..
      } => {
        self.taker.stage
          == Stage::Files {
            file: *file_idx,
            at: prev.next_at,
          }
      }
    }
  }

  /// Prepares either consecutive self-contained file groups or (when `next_file` is a large
  /// multi-revision file split across workers) its opening `FileRevComposePlan`, eliminating
  /// remote pipeline bubbles across `FileGroups <-> FileRevs` transitions.
  fn prepare_files_cursor_plan<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (next_file, prev_paths): (usize, &BTreeSet<Vec<u8>>),
    (max_bytes, max_item_bytes, max_items, shards): (u64, u64, usize, usize),
  ) -> Option<PreparedBatch> {
    let shard_share = max_bytes
      .checked_div(to_u64(shards.max(1)))
      .unwrap_or(max_bytes)
      .max(to_u64(store.window()));
    if let Some((batch, cursor)) = self.prepare_file_groups_batch(
      payload,
      store,
      admission,
      (next_file, prev_paths),
      (max_bytes, max_item_bytes, shard_share, max_items),
    ) {
      return Some(PreparedBatch::Ready(batch, cursor));
    }
    let (name, _) = self.frame.0.files.get(next_file)?;
    let path = payload.bytes(name.clone()).ok()?;
    if prev_paths.contains(path)
      || self.taker.pending_file_paths.contains(path)
      || audit(path).is_err()
    {
      return None;
    }
    self
      .scan_filerev_plan(
        payload,
        store,
        admission,
        (next_file, 0, Some(path), None),
        (max_bytes, max_item_bytes, max_items, shards),
      )
      .map(|plan| PreparedBatch::Compose(Box::new(ChainComposePlan::FileRev(Box::new(plan)))))
  }

  /// Prepares a batch of changelog revisions for parallel verification.
  fn prepare_changelog_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (start, extra): (usize, Option<&LinearBatchCursor>),
    (max_bytes, max_item_bytes, max_items): (u64, u64, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let mut items: Vec<ChangelogWork> = Vec::new();
    let mut batch_idx: BTreeMap<Node, usize> = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    let mut at = start;
    while items.len() < max_items {
      let Ok(Some((revision, place))) = self.frame.placed(payload, &self.frame.0.changelog, at)
      else {
        break;
      };
      if !self.can_batch_linear(
        Log::Changelog,
        &revision,
        &batch_idx,
        extra,
        OpenLogScope::Active,
        store,
      ) {
        break;
      }
      let Some(base) = self.lookup_linear_base(
        Log::Changelog,
        &revision,
        (&items, &batch_idx, extra),
        OpenLogScope::Active,
        store,
        |w| w.text.as_slice(),
      ) else {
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
    if items.len() < MIN_BATCH_ITEMS {
      return None;
    }
    let last = items.last().map(|item| (item.meta.node, item.text.clone()));
    let next_cursor = make_linear_cursor(
      at,
      self.frame.0.changelog.len(),
      last,
      BTreeMap::new(),
      &batch_idx,
    )
    .map(NextBatchCursor::Changelog);
    let work = items
      .into_iter()
      .map(|work| BatchWork::Changelog(Box::new(work)))
      .collect();
    Some((work, next_cursor))
  }

  /// Returns the immediately preceding manifest's `(node, text, identity, rebuilt)` when resident
  /// in RAM (`self.last` or `fork`), `Some(None)` if the manifest log is empty, or `None` if a
  /// `StoreAsk` or `pending_bulk` flush is needed (P1-1).
  fn initial_manifest_prev<'a>(
    &'a self,
    store: &ContentStore,
  ) -> Option<Option<InitialManifestPrev<'a>>> {
    if let Some((node, text)) = &self.taker.last {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == *node)
        .map(|(_, id)| id)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(Some(InitialManifestPrev {
        node: *node,
        text: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      }));
    }
    if self.taker.pending_bulk.is_some() {
      return None;
    }
    let Some(prev_rev) = self.taker.fork.len(store, Log::Manifest).checked_sub(1) else {
      return Some(None);
    };
    let row = self.taker.fork.revision(store, Log::Manifest, prev_rev)?;
    let text = self
      .taker
      .fork
      .revision_text(store, Log::Manifest, prev_rev)?;
    let id = *blake3::hash(&text).as_bytes();
    Some(Some(InitialManifestPrev {
      node: row.node,
      text: Cow::Owned(text),
      identity: Some(id),
      // Serial `intake_manifest.rs` streams manifest chains without incrementing `Intaken::rebuilt`.
      rebuilt: false,
    }))
  }

  /// Prepares consecutive self-contained file groups for parallel delta-apply + SHA-1DC + BLAKE3,
  /// keeping combined input and upper-bounded unpacked output strictly within `max_bytes` so every
  /// included group finishes deterministically with zero mid-group resumes.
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
        || self.taker.pending_file_paths.contains(path)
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
          if self.taker.pending_bulk.is_some() {
            return None;
          }
          let held = IndexHeld::new(&self.taker.fork, store);
          let text = held.file_text(path, &revision.base)?.into_owned();
          let id = *blake3::hash(&text).as_bytes();
          seed_base = Some((revision.base, text, id));
        }
      }
      let rev_bound = revision_patched_len(revision.base, revision.data, &seen_max, &seed_base)?;
      if rev_bound > max_item_bytes {
        return None;
      }
      seen_max.insert(revision.node, rev_bound);
      unpacked_cap = unpacked_cap.saturating_add(rev_bound);
      if unpacked_cap > max_group_bytes {
        return None;
      }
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

  /// Checks fast-path eligibility for one revision in a linear batch (`Changelog`, `Manifest`, or
  /// `FileRev`): new, zero flags, known parents, and (for non-changelog) known link, consulting
  /// `self.taker.brought` ONLY when `scope == OpenLogScope::Active` so a speculatively scanned
  /// fresh file never reads an in-flight previous file's open-log state (P1-2).
  pub(super) fn can_batch_linear(
    &self,
    log: Log<'_>,
    revision: &Revision<'_>,
    batch_idx: &BTreeMap<Node, usize>,
    extra: Option<&LinearBatchCursor>,
    scope: OpenLogScope,
    store: &ContentStore,
  ) -> bool {
    let extra_has = |node: &Node| extra.is_some_and(|cursor| cursor.seen.contains(node));
    let log_already_has = |node: &Node| match scope {
      OpenLogScope::Active => self.taker.log_has_node(log, node, store),
      OpenLogScope::Fresh => self.taker.fork_has_node(log, node, store),
    };
    if revision.flags != 0
      || batch_idx.contains_key(&revision.node)
      || extra_has(&revision.node)
      || log_already_has(&revision.node)
    {
      return false;
    }
    if log != Log::Changelog && !self.taker.has_changelog_link(&revision.link, store) {
      return false;
    }
    [revision.p1, revision.p2].into_iter().all(|parent| {
      parent == NULL_NODE
        || batch_idx.contains_key(&parent)
        || extra_has(&parent)
        || log_already_has(&parent)
    })
  }

  /// Resolves `revision.base` from the current in-progress batch, an optional preceding pipelined
  /// batch's `last`/`bases`, `self.taker.{last,cache}` (ONLY when `scope == OpenLogScope::Active`,
  /// P1-2), or the resident fork without allocating when already in RAM. Returns `None` if the
  /// base belongs to an earlier non-last item of the in-flight preceding batch so batch `k + 1`
  /// stops cleanly before that dependency.
  pub(super) fn lookup_linear_base<'a, T>(
    &'a self,
    log: Log<'_>,
    revision: &Revision<'_>,
    (items, batch_idx, extra): (
      &'a [T],
      &BTreeMap<Node, usize>,
      Option<&'a LinearBatchCursor>,
    ),
    scope: OpenLogScope,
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
    if let Some(prev) = extra {
      if prev.last.0 == revision.base {
        return Some(LinearBase {
          bytes: Cow::Borrowed(prev.last.1.as_slice()),
          identity: None,
          rebuilt: false,
        });
      }
      if let Some(base_text) = prev.bases.get(&revision.base) {
        return Some(LinearBase {
          bytes: Cow::Borrowed(base_text.as_slice()),
          identity: None,
          rebuilt: false,
        });
      }
      if prev.seen.contains(&revision.base) {
        return None;
      }
    }
    if scope == OpenLogScope::Active
      && let Some(found) = self.lookup_active_log_base(log, revision.base)
    {
      return Some(found);
    }
    if self.taker.pending_bulk.is_some() {
      return None;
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
      // Serial intake increments `Intaken::rebuilt` only on whole-text changelog reads (`take`);
      // manifests (`intake_manifest`) and files (`intake_patched`) read chains window-by-window.
      rebuilt: matches!(log, Log::Changelog),
    })
  }

  /// Resolves `base` from `self.taker.last` or `self.taker.cache` for the currently active open
  /// log (`OpenLogScope::Active`).
  fn lookup_active_log_base(&self, log: Log<'_>, base: Node) -> Option<LinearBase<'_>> {
    if let Some((node, text)) = &self.taker.last
      && *node == base
    {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == base)
        .map(|(_, id)| id)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(LinearBase {
        bytes: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      });
    }
    if matches!(log, Log::File(_) | Log::Manifest)
      && let Some(text) = self.taker.cache.held.get(&base)
    {
      let id = self
        .taker
        .cache
        .identity(&base)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(LinearBase {
        bytes: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      });
    }
    None
  }

  /// Commits a batch of verified [`BatchDone`] results in exact changegroup order on the owner
  /// shard via `BulkIndexBatch` (`SortedRunBuilder` when multi-table). Refusal or `PastAdmission`
  /// at item `k` stops cleanly after committing `0..k`, leaving `self.taker.stage` positioned
  /// exactly at `k`.
  pub fn apply_batch(
    &mut self,
    store: &mut ContentStore,
    admission: &mut Admission,
    done: Vec<BatchDone>,
  ) -> Result<(), Refused> {
    self.taker.apply_batch_bulk(store, admission, done)
  }
}

impl Taker {
  /// Resolves a pipelined batch's delta base identity from `self.last_identity`,
  /// `self.last_batch_identities`, or `self.cache` when the base was in the immediately preceding
  /// batch.
  fn fallback_base_identity(&self, base: &Node) -> Option<[u8; 32]> {
    if *base == NULL_NODE {
      return None;
    }
    self
      .last_identity
      .filter(|(node, _)| node == base)
      .map(|(_, id)| id)
      .or_else(|| self.last_batch_identities.get(base).copied())
      .or_else(|| self.cache.identity(base))
  }

  /// Restores `self.last` and `self.cache` when a worker file group stops early mid-file.
  fn restore_file_resume(&mut self, resume: FileGroupResume, file_idx: usize, room_left: u64) {
    if let Some((_, old)) = self.last.take() {
      self.spares.give(old);
    }
    self.cache.clear(&mut self.spares);
    self.active_file_bases.clear();
    if let Some((node, text, id)) = resume.last {
      if resume.last_later {
        self.active_file_bases.insert(node);
      }
      self.last = Some((node, text));
      self.last_identity = Some((node, id));
    } else {
      self.last_identity = None;
    }
    self.last_later = resume.last_later;
    for (node, text, id) in resume.cached {
      self.active_file_bases.insert(node);
      self
        .cache
        .put_with_identity(node, text, Some(id), room_left, &mut self.spares);
    }
    self.stage = Stage::Files {
      file: file_idx,
      at: resume.stopped_at,
    };
  }

  /// Records a committed revision's [`KeptText`] into `self.cutting` or `self.intaken.texts`.
  fn record_kept_text(
    &mut self,
    log: Log<'_>,
    path: &[u8],
    node: Node,
    (identity, len, base, place): ([u8; 32], u64, Option<[u8; 32]>, Range<u64>),
    (kept_one, next_rev): (Option<super::super::commit::KeptOne>, u32),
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

/// Whether a linear scan targets `self.taker`'s currently open log (`Active`) or a fresh log
/// being speculatively scanned ahead of an in-flight previous file's commit (`Fresh`, P1-2).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenLogScope {
  /// `self.taker`'s open-log state (`brought`, `last`, `last_identity`, `cache`) belongs to this log.
  Active,
  /// Different file not yet opened on `self.taker`: open-log state belongs to another file and
  /// MUST NOT be read.
  Fresh,
}

/// Immediately preceding manifest resolved from RAM (`self.last` or `fork`) with its exact BLAKE3
/// identity and whether it was rebuilt from `fork` (P1-1).
pub(super) struct InitialManifestPrev<'a> {
  pub(super) node: Node,
  pub(super) text: Cow<'a, [u8]>,
  pub(super) identity: Option<[u8; 32]>,
  pub(super) rebuilt: bool,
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

#[cfg(test)]
impl FileGroupWork {
  /// Caps `max_group_bytes` so unit tests deterministically exercise early [`FileGroupResume`]
  /// (`GroupBase::Rev` materialization) through [`verify_batch_item`].
  pub(super) fn cap_group_bytes(&mut self, cap: u64) {
    self.max_group_bytes = cap;
  }
}

#[cfg(test)]
impl BatchDone {
  /// Whether a `FileGroup` result stopped early with a [`FileGroupResume`] snapshot.
  pub(super) fn has_file_group_resume(&self) -> bool {
    matches!(self, Self::FileGroup(group) if group.resume.is_some())
  }
}

/// Test-only probe exercising [`materialize_group_base`] on a multi-window
/// [`PrehashedBytes::Windows`] entry and an out-of-range index.
#[cfg(test)]
pub(super) fn test_materialize_windows_base(
  bytes: Vec<u8>,
  window: usize,
) -> (bool, Option<Vec<u8>>, Option<Vec<u8>>) {
  let len = bytes.len();
  let hashed_bytes = PrehashedBytes::hash_for_store(bytes, window);
  let is_windows = matches!(hashed_bytes, PrehashedBytes::Windows(_));
  let revs = vec![FileGroupRevDone {
    at: 0,
    meta: RevMeta {
      node: NULL_NODE,
      p1: NULL_NODE,
      p2: NULL_NODE,
      base: NULL_NODE,
      link: NULL_NODE,
    },
    place: 0..0,
    text_len: len,
    text_identity: hashed_bytes.identity().0,
    base_identity: None,
    stored_p1: NULL_NODE,
    stored_p2: NULL_NODE,
    hashed_bytes,
    hashed_block: None,
  }];
  let recovered = materialize_group_base(GroupBase::Rev(0), &revs);
  let out_of_range = materialize_group_base(GroupBase::Rev(1), &revs);
  (is_windows, recovered, out_of_range)
}
