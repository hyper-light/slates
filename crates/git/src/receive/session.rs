//! One push over one connection, sans-io (A-620; §4.17.2 "A push"; git's `cmd_receive_pack`): the
//! advertisement, then the client's request and pack as their bytes arrive, then the checks, then
//! the verdicts and the answer. A-625's HTTP edge and A-594's SSH channel drive it: bytes in
//! through [`Session::input`] and [`Session::end`], the answer out through [`Session::answer`] to
//! whatever [`Out`] the caller hands it. A connection that opens with the advertisement (SSH, git's
//! own transports) calls [`Session::advertise`] first; smart HTTP answers `info/refs` with it and
//! serves the push's `POST` with a session that never advertises, as `git-http-backend` runs
//! `receive-pack --stateless-rpc` for each.
//!
//! **Nothing is held across calls.** The repository a thin pack's bases and the connectivity check
//! read is handed to each call that reads, and the judge to the call that decides. The session owns
//! its advertisement (a copy) and its hidden refs, so a caller keeps it across its own steps, as a
//! connection's task keeps it between the bytes it is handed (A-654). Between the two
//! the push waits checked ([`Session::checked`]): the caller admits its objects to its store's
//! quarantine there, which needs the store the repository's view borrowed (A-638), and then
//! decides it.
//!
//! The push is checked as git's receive-pack would answer it: once the request is whole when it
//! holds only deletes (no pack follows them), once the pack's trailer is read otherwise, and at the
//! client's end of input when the pack is cut short (a short pack, answered `unpack <words>`). A
//! pack's checks are made a turn at a time ([`Session::check_turn`], A-719): every object checked
//! as git checks a push, then the connectivity walk, each turn for the caller's quantum, so no step
//! of a large push runs past its shard's window. A
//! request cut short is refused, as receive-pack dies on it; a refusal ends the session with
//! nothing written. Bytes after the push's end are not the push's: the session takes none of them.

use super::connect::{ChunkTreeTargets, LocalTargetDedup, TreeEdgeSet, WalkCounters};
use super::{
  Advertised, Checked, Checking, HiddenRefs, InMemory, Judge, NO_INDEX, Received, Refusal,
  Repository, Request, RequestReader, check, decide, finished_pack, visible, write_advertisement,
  write_report,
};
use crate::Admission;
use crate::object_name::ObjectId;
use crate::out::Out;
use crate::store::hook_view::Quantum;
use crate::unpack::{self, Contents, Held, Keep, NoIndex};

/// Outcome of [`Session::input_deferred`]: whether more pack bytes are needed, the pack reached
/// its trailer or an unpack error (caller must settle any in-flight batches before calling
/// [`Session::finish_deferred`]), or a delete-only request completed immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredInput {
  /// More pack bytes expected; caller may dispatch `batch` once it reaches the scatter threshold.
  More,
  /// Pack reached its trailer (`Ok(())`) or an unpack refusal (`Err(refusal)`); caller must flush
  /// and settle all pending batches and then call [`Session::finish_deferred`].
  PackEnded(Result<(), unpack::Refusal>),
  /// Request carried no pack (delete-only) and is already checked.
  Ready,
}

/// Outcome of [`Session::input_request_only`]: parses pkt-line commands on the owner shard so
/// raw packfile bytes can be streamed directly to a dedicated parked `BulkPool` inflate helper
/// (or inline on the same seam, R8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestInput {
  /// More request pkt-line bytes needed before the pack begins.
  More,
  /// Request carried no pack (delete-only or empty probe) and is already checked.
  Ready,
  /// Request is whole and `State::Pack` is active; pack bytes begin at `pack_start` in the slice.
  PackBegun {
    /// Byte offset inside the caller's slice where pack bytes begin (`0` once already in pack).
    pack_start: usize,
  },
}

/// Worker-verified payload for one [`unpack::Unverified`] pack entry ([`verify_unpacked`]).
#[derive(Debug)]
pub struct VerifiedBody {
  /// Verified Git object id (SHA-1DC or SHA-256).
  pub id: ObjectId,
  /// Plain BLAKE3 content identity (`slates_vcs::ContentId::of(&content)`).
  pub content_id: slates_vcs::ContentId,
  /// Exact uncompressed object length in bytes (preserved even when worker drops `Blob` bytes).
  pub content_len: u64,
  /// Uncompressed object bytes (empty when dropped on the worker for `Kind::Blob`).
  pub content: Vec<u8>,
  /// Strict `fsck` refusal, if any (applied only when `!repository.holds(&id)`).
  pub(crate) fsck_refusal: Option<crate::objects::FsckId>,
  /// Any `.gitmodules` / `.gitattributes` entries referenced by a pushed tree.
  pub(crate) special: Vec<super::fsck::SpecialBlob>,
  /// Pre-parsed commit or tag metadata for `Push::admit_precomputed`.
  pub meta: Option<crate::store::ParsedMeta>,
}

/// Result of verifying one [`unpack::Unverified`] entry on a worker shard ([`verify_unpacked`]).
#[derive(Debug)]
pub struct VerifiedObject {
  /// Pack position (`at`).
  pub at: usize,
  /// Pack byte offset.
  pub offset: u64,
  /// Stored byte length in the pack.
  pub stored: u64,
  /// IEEE CRC32 of the raw entry bytes (`[offset, offset + stored)`).
  pub crc: u32,
  /// Object kind.
  pub kind: crate::object_name::Kind,
  /// Delta chain depth (`0` for whole).
  pub depth: u64,
  /// Admission hold covering `content`.
  pub hold: crate::Hold,
  /// Verification result (`Err` on SHA-1 collision attack).
  pub outcome: Result<VerifiedBody, unpack::Refusal>,
}

/// One settled, pre-verified pack object ready for O(1) owner-shard quarantine admission.
#[derive(Debug)]
pub struct SettledObject {
  /// Precomputed placement metadata for [`crate::store::Push::admit_precomputed`].
  pub placed: crate::store::PrecomputedPlaced,
  /// Uncompressed object content (moved into `Recent` cache on the owner shard).
  pub content: Vec<u8>,
  /// Admission hold to release after admission.
  pub hold: crate::Hold,
}

/// Pure stateless worker function executed across shards via `xshard::scatter_compute`: computes
/// SHA-1DC/SHA-256 object naming, plain BLAKE3 content identity, strict `fsck`, and commit/tag
/// metadata in parallel.
pub fn verify_unpacked(
  format: crate::object_name::ObjectFormat,
  room: u64,
  object: unpack::Unverified,
) -> VerifiedObject {
  verify_unpacked_inner(format, room, object, None, false)
}

/// Shared verification core for [`verify_unpacked`] and [`verify_unpacked_group`], fusing strict
/// tree `fsck` with [`LocalTargetDedup`] entry recording into a single pass over each tree when
/// `dedup` is present. When `drop_blob_bytes` is true, drops `Kind::Blob` payload buffers on the
/// worker thread right after hashing while preserving exact `content_len`.
fn verify_unpacked_inner(
  format: crate::object_name::ObjectFormat,
  room: u64,
  object: unpack::Unverified,
  mut dedup: Option<&mut LocalTargetDedup>,
  drop_blob_bytes: bool,
) -> VerifiedObject {
  let content_len = crate::to_u64(object.content.len());
  let outcome = match crate::object_name::name_of(format, object.kind, &object.content) {
    Ok(id) => {
      let content_id = slates_vcs::ContentId::of(&object.content);
      let mut special = Vec::new();
      let fsck_refusal = check_verified_object(
        object.kind,
        &object.content,
        format,
        &mut special,
        dedup.as_deref_mut(),
      );
      let meta = crate::store::parse_meta(format, object.kind, &object.content, room);
      let content = if drop_blob_bytes && object.kind == crate::object_name::Kind::Blob {
        Vec::new()
      } else {
        object.content
      };
      Ok(VerifiedBody {
        id,
        content_id,
        content_len,
        content,
        fsck_refusal,
        special,
        meta,
      })
    }
    Err(attack) => {
      if object.kind == crate::object_name::Kind::Tree
        && let Some(dedup) = dedup
      {
        dedup.mark_malformed();
      }
      Err(unpack::Refusal::Collision {
        at: object.offset,
        attack,
      })
    }
  };
  VerifiedObject {
    at: object.at,
    offset: object.offset,
    stored: object.stored,
    crc: object.crc,
    kind: object.kind,
    depth: object.depth,
    hold: object.hold,
    outcome,
  }
}

/// Runs strict `fsck` on `content`, fusing tree-entry target recording into `dedup` in one pass
/// when `kind == Kind::Tree` and `dedup` is active.
fn check_verified_object(
  kind: crate::object_name::Kind,
  content: &[u8],
  format: crate::object_name::ObjectFormat,
  special: &mut Vec<super::fsck::SpecialBlob>,
  dedup: Option<&mut LocalTargetDedup>,
) -> Option<crate::objects::FsckId> {
  if kind == crate::object_name::Kind::Blob {
    return None;
  }
  if kind == crate::object_name::Kind::Tree
    && let Some(dedup) = dedup
  {
    dedup.begin_tree(format);
    let refusal =
      super::fsck::check_object_with_tree_entries(kind, content, format, special, |entry| {
        dedup.record_entry(entry);
      });
    if refusal.is_none() {
      dedup.finish_tree();
    } else {
      dedup.mark_malformed();
    }
    return refusal;
  }
  super::fsck::check_object(kind, content, format, special)
}

/// Result of verifying a group of [`unpack::Unverified`] entries on a worker shard
/// ([`verify_unpacked_group`]): the verified objects plus worker-deduplicated tree targets.
#[derive(Debug)]
pub struct VerifiedGroup {
  /// Verified objects in exact input order.
  pub items: Vec<VerifiedObject>,
  /// Deduplicated non-gitlink `(Kind, ObjectId)` targets extracted from valid trees in `items`.
  pub trees: ChunkTreeTargets,
}

/// Pure stateless worker function executed across shards via `xshard::ComputeScatter`: verifies a
/// group of unpacked objects and deduplicates valid non-gitlink tree targets in a single fused
/// pass on the worker shard before shipping the compact result back to the owner shard.
pub fn verify_unpacked_group(
  format: crate::object_name::ObjectFormat,
  room: u64,
  objects: Vec<unpack::Unverified>,
) -> VerifiedGroup {
  verify_unpacked_group_mode(format, room, objects, false)
}

/// Like [`verify_unpacked_group`], dropping `Kind::Blob` uncompressed byte vectors on the worker
/// thread immediately after SHA-1DC + BLAKE3 hashing while preserving exact `content_len` (since
/// quarantine `admit_precomputed_all` never retains blob bytes in `Recent`).
pub fn verify_unpacked_group_drop_blobs(
  format: crate::object_name::ObjectFormat,
  room: u64,
  objects: Vec<unpack::Unverified>,
) -> VerifiedGroup {
  verify_unpacked_group_mode(format, room, objects, true)
}

/// Shared worker verification loop for [`verify_unpacked_group`] and
/// [`verify_unpacked_group_drop_blobs`].
fn verify_unpacked_group_mode(
  format: crate::object_name::ObjectFormat,
  room: u64,
  objects: Vec<unpack::Unverified>,
  drop_blob_bytes: bool,
) -> VerifiedGroup {
  let mut items = Vec::with_capacity(objects.len());
  let mut dedup = LocalTargetDedup::new(format, room);
  for object in objects {
    items.push(verify_unpacked_inner(
      format,
      room,
      object,
      Some(&mut dedup),
      drop_blob_bytes,
    ));
  }
  VerifiedGroup {
    items,
    trees: dedup.finish(),
  }
}

/// Format: sentinel index marking "no child / no sibling" in [`verify_delta_tree`]'s CSR child
/// tables (`usize::MAX` is never a valid node index).
const NO_TREE_CHILD: usize = usize::MAX;

/// Derived: fraction of `worker_admission` (`1/2`) budgeted for retaining reconstructed non-`Blob`
/// payloads inside [`VerifiedDeltaTree::items`] to prime `Recent`, reserving the other half for
/// active DFS ancestor buffers, child links, and delta reconstruction so deep non-`Blob` chains
/// stay strictly bounded under `worker_admission` (R3, Banned #8).
const DELTA_RETAIN_DIVISOR: u64 = 2;

/// One verified delta object produced by [`verify_delta_tree`] on a parallel worker.
#[derive(Debug)]
pub struct VerifiedDeltaItem {
  /// Pack order position (`at`).
  pub at: usize,
  /// Pack byte offset.
  pub offset: u64,
  /// Stored byte length in the pack.
  pub stored: u64,
  /// IEEE CRC32 of raw entry bytes `[offset, offset + stored)`.
  pub crc: u32,
  /// Resolved object kind (inherited from tree root).
  pub kind: crate::object_name::Kind,
  /// Delta chain depth (`root_depth + tree_depth`).
  pub depth: u64,
  /// Immediate base object id.
  pub base_id: ObjectId,
  /// Immediate base entry byte offset (`None` for thin external repository base).
  pub base_offset: Option<u64>,
  /// Verification result (`Err` on delta apply or SHA-1DC collision refusal).
  pub outcome: Result<VerifiedBody, unpack::Refusal>,
}

/// Complete verified output of one parallel [`unpack::DeltaTreeTask`] execution.
#[derive(Debug)]
pub struct VerifiedDeltaTree {
  /// Verified delta items in deterministic DFS order (parents before children).
  pub items: Vec<VerifiedDeltaItem>,
  /// Worker-deduplicated non-gitlink tree targets from all valid trees in this delta tree.
  pub trees: ChunkTreeTargets,
  /// Earliest pack-offset unpack refusal inside this tree, if any.
  pub first_error: Option<(u64, unpack::Refusal)>,
}

impl VerifiedDeltaTree {
  /// Exact worker `Admission` bytes required for a delta tree with `node_count` nodes,
  /// `peak_buffers` active ancestor-plus-target bytes, `peak_frames` DFS stack frames, and
  /// `root_charge` bytes (`0` for `Raw` roots already held by Shard 0).
  pub(crate) fn worker_admission_for_shape(
    node_count: usize,
    peak_buffers: u64,
    peak_frames: usize,
    root_charge: u64,
  ) -> u64 {
    let structural = delta_tree_structural_bytes(node_count);
    let stack_bytes = crate::to_u64(peak_frames)
      .saturating_mul(crate::to_u64(core::mem::size_of::<DeltaDfsFrame>()));
    structural
      .saturating_add(stack_bytes)
      .saturating_add(peak_buffers.max(root_charge))
  }

  /// Exact minimum `worker_admission` bytes required by [`verify_delta_tree`] to reconstruct and
  /// verify `nodes` from `root_bytes` without spurious `PastAdmission`: sums structural
  /// allocations (`VerifiedDeltaItem`, `DeltaChildLinks`, peak `DeltaDfsFrame` stack) plus the
  /// true peak active ancestor-plus-target buffer footprint along any DFS path (counting `0` for
  /// `DeltaTreeRootBytes::Raw`, which Shard 0 already holds in its own admission).
  pub fn min_worker_admission(
    nodes: &[unpack::DeltaNode],
    root_bytes: &unpack::DeltaTreeRootBytes,
  ) -> u64 {
    delta_tree_requirements(nodes, root_bytes).0
  }

  /// Exact minimum `worker_admission` bytes required by [`verify_delta_tree`] for `nodes` when
  /// the worker must inflate a compressed root of `root_charge` uncompressed bytes (`0` for
  /// `Raw` roots already held by Shard 0), without copying compressed bytes first.
  pub fn min_worker_admission_for_root_charge(
    nodes: &[unpack::DeltaNode],
    root_charge: u64,
  ) -> u64 {
    delta_tree_requirements_for_root_charge(nodes, root_charge).0
  }

  /// Total uncompressed work bytes across the root base and every delta target in `nodes`,
  /// enforcing a per-node structural floor (`size_of::<VerifiedDeltaItem>()`) so large stars of
  /// tiny or zero-byte delta targets offload to `DeltaForestPool` instead of stalling Shard 0 (R9).
  pub fn total_work_bytes(
    nodes: &[unpack::DeltaNode],
    root_bytes: &unpack::DeltaTreeRootBytes,
  ) -> u64 {
    let per_node_floor = crate::to_u64(core::mem::size_of::<VerifiedDeltaItem>());
    nodes
      .iter()
      .fold(root_bytes.uncompressed_len(), |acc, node| {
        let delta_len = crate::to_u64(node.delta.len());
        let target = crate::delta::sizes(&node.delta)
          .map_or(delta_len, |(sizes, _)| sizes.target)
          .max(delta_len)
          .max(per_node_floor);
        acc.saturating_add(target)
      })
  }
}

/// Computes `(min_worker_admission, peak_dfs_frames)` for `nodes` and `root_bytes` in one O(N) pass.
fn delta_tree_requirements(
  nodes: &[unpack::DeltaNode],
  root_bytes: &unpack::DeltaTreeRootBytes,
) -> (u64, usize) {
  let root_charge = match root_bytes {
    unpack::DeltaTreeRootBytes::Raw(_) => 0,
    unpack::DeltaTreeRootBytes::Compressed { size, .. } => crate::to_u64(*size),
  };
  delta_tree_requirements_for_root_charge(nodes, root_charge)
}

/// Computes `(min_worker_admission, peak_dfs_frames)` for `nodes` and explicit `root_charge`.
fn delta_tree_requirements_for_root_charge(
  nodes: &[unpack::DeltaNode],
  root_charge: u64,
) -> (u64, usize) {
  let (peak_buffers, peak_frames) = delta_tree_peak_dfs(nodes, root_charge);
  let min_need = VerifiedDeltaTree::worker_admission_for_shape(
    nodes.len(),
    peak_buffers,
    peak_frames,
    root_charge,
  );
  (min_need, peak_frames)
}

/// Structural worker-admission bytes for `node_count` items and CSR child links.
fn delta_tree_structural_bytes(node_count: usize) -> u64 {
  let per_node = core::mem::size_of::<VerifiedDeltaItem>()
    .saturating_add(core::mem::size_of::<usize>().saturating_mul(2));
  crate::to_u64(node_count).saturating_mul(crate::to_u64(per_node))
}

/// Computes `(peak_active_buffer_bytes, peak_dfs_stack_frames)` across `nodes` in O(N) using the
/// exact ascending-index last-child drop rule of [`verify_delta_tree`].
fn delta_tree_peak_dfs(nodes: &[unpack::DeltaNode], root_charge: u64) -> (u64, usize) {
  let len = nodes.len();
  if len == 0 {
    return (root_charge, 1);
  }
  let mut last_child = Vec::new();
  let mut state: Vec<(u64, u64, usize)> = Vec::new();
  if last_child.try_reserve_exact(len).is_err() || state.try_reserve_exact(len).is_err() {
    let sum = nodes.iter().fold(root_charge, |acc, node| {
      let target = crate::delta::sizes(&node.delta).map_or(0, |(sizes, _)| sizes.target);
      acc.saturating_add(target)
    });
    return (sum, len.saturating_add(1));
  }
  last_child.resize(len, NO_TREE_CHILD);
  let mut root_last = NO_TREE_CHILD;
  for (idx, node) in nodes.iter().enumerate() {
    match node.parent_in_tree {
      None => root_last = idx,
      Some(parent) => {
        if let Some(slot) = last_child.get_mut(parent) {
          *slot = idx;
        }
      }
    }
  }
  let mut peak_buffers = root_charge;
  let mut peak_frames = 1usize;
  for (idx, node) in nodes.iter().enumerate() {
    let target = crate::delta::sizes(&node.delta).map_or(0, |(sizes, _)| sizes.target);
    let (parent_stack, parent_held, parent_frames, is_last) = match node.parent_in_tree {
      None => (0, root_charge, 0usize, root_last == idx),
      Some(parent) => {
        let (p_stack, p_held, p_frames) = state.get(parent).copied().unwrap_or((0, root_charge, 0));
        let last = last_child.get(parent).copied() == Some(idx);
        (p_stack, p_held, p_frames, last)
      }
    };
    let live = parent_stack
      .saturating_add(parent_held)
      .saturating_add(target);
    peak_buffers = peak_buffers.max(live);
    let (child_stack, child_frames) = if is_last {
      (parent_stack, parent_frames)
    } else {
      (
        parent_stack.saturating_add(parent_held),
        parent_frames.saturating_add(1),
      )
    };
    let has_children = last_child.get(idx).copied().unwrap_or(NO_TREE_CHILD) != NO_TREE_CHILD;
    let frame_need = child_frames
      .saturating_add(usize::from(has_children))
      .max(1);
    peak_frames = peak_frames.max(frame_need);
    state.push((child_stack, target, child_frames));
  }
  (peak_buffers, peak_frames)
}

/// Active ancestor frame on [`verify_delta_tree`]'s explicit iterative DFS stack.
struct DeltaDfsFrame {
  base_bytes: Vec<u8>,
  base_hold: crate::Hold,
  base_id: ObjectId,
  base_depth: u64,
  base_offset: Option<u64>,
  next_child: usize,
}

/// Compact CSR child links over `DeltaTreeTask::nodes` built in O(N) without extra per-node `Vec`s.
struct DeltaChildLinks {
  root_first: usize,
  first_child: Vec<usize>,
  next_sibling: Vec<usize>,
}

impl DeltaChildLinks {
  /// Charges and builds child adjacency lists in reverse node order so linked lists iterate
  /// children in ascending pack order, refusing fallibly without panicking on admission or OOM.
  fn try_build(
    nodes: &[unpack::DeltaNode],
    admission: &mut Admission,
  ) -> Result<Self, unpack::Refusal> {
    let len = nodes.len();
    let total_links = len
      .checked_mul(2)
      .ok_or(unpack::Refusal::AllocationRefused { bytes: u64::MAX })?;
    admission
      .charge_items::<usize>(total_links)
      .map_err(unpack::Refusal::PastAdmission)?;
    let mut first_child = Vec::new();
    let mut next_sibling = Vec::new();
    reserve_worker_vec(&mut first_child, len)?;
    reserve_worker_vec(&mut next_sibling, len)?;
    first_child.resize(len, NO_TREE_CHILD);
    next_sibling.resize(len, NO_TREE_CHILD);
    let mut root_first = NO_TREE_CHILD;
    for (idx, node) in nodes.iter().enumerate().rev() {
      match node.parent_in_tree {
        None => {
          if let Some(slot) = next_sibling.get_mut(idx) {
            *slot = root_first;
          }
          root_first = idx;
        }
        Some(parent) => {
          if let Some(head) = first_child.get_mut(parent) {
            let prev = *head;
            *head = idx;
            if let Some(slot) = next_sibling.get_mut(idx) {
              *slot = prev;
            }
          }
        }
      }
    }
    Ok(Self {
      root_first,
      first_child,
      next_sibling,
    })
  }
}

/// Fallibly reserves exact capacity for `count` items of `T` on a worker thread.
fn reserve_worker_vec<T>(vec: &mut Vec<T>, count: usize) -> Result<(), unpack::Refusal> {
  vec
    .try_reserve_exact(count)
    .map_err(|_| unpack::Refusal::AllocationRefused {
      bytes: crate::to_u64(core::mem::size_of::<T>()).saturating_mul(crate::to_u64(count)),
    })
}

/// Mutable retention budget bounding non-`Blob` cache payloads kept inside
/// [`VerifiedDeltaTree::items`].
struct RetainBudget {
  retained: u64,
  cap: u64,
}

/// Pushes one active DFS frame onto `stack`, charging exact single-frame growth fallibly if a
/// malformed synthetic delta tree ever exceeds pre-reserved `peak_frames` and releasing
/// `frame.base_hold` on refusal (zero geometric over-charging, zero OOM panics).
fn try_push_dfs_frame(
  stack: &mut Vec<DeltaDfsFrame>,
  frame: DeltaDfsFrame,
  admission: &mut Admission,
) -> Result<(), unpack::Refusal> {
  if stack.len() == stack.capacity() {
    if let Err(past) = admission.charge_items::<DeltaDfsFrame>(1) {
      admission.release(frame.base_hold);
      return Err(unpack::Refusal::PastAdmission(past));
    }
    if stack.try_reserve_exact(1).is_err() {
      admission.release(frame.base_hold);
      return Err(unpack::Refusal::AllocationRefused {
        bytes: crate::to_u64(core::mem::size_of::<DeltaDfsFrame>()),
      });
    }
  }
  stack.push(frame);
  Ok(())
}

/// Runs iterative explicit-stack Admission-bounded DFS over one self-contained
/// [`unpack::DeltaTreeTask`] on a `BulkPool` or remote-shard worker (zero `Arc`, zero locks,
/// zero recursion, zero hardcoded depth limits — supports Git's full `DEPTH_LIMIT = 4095`).
///
/// Linear chains hold at most 1 active ancestor buffer at a time (dropping parent bytes and
/// releasing their hold immediately before descending into the last child); `Kind::Blob` payloads
/// are dropped on the worker thread right after SHA-1DC + BLAKE3 hashing while non-`Blob` payloads
/// are retained only out of surplus headroom above `min_worker_admission`, capped at
/// `worker_admission / DELTA_RETAIN_DIVISOR` (preserving exact `content_len` even when cache bytes
/// are dropped).
pub fn verify_delta_tree(task: unpack::DeltaTreeTask) -> VerifiedDeltaTree {
  let mut admission = Admission::new(task.worker_admission);
  let mut dedup = LocalTargetDedup::new(task.format, task.room);
  let root_at = task.root_offset.unwrap_or(0);
  let err_at = task.nodes.first().map_or(root_at, |n| n.offset);
  let (min_need, peak_frames) = delta_tree_requirements(&task.nodes, &task.root_bytes);
  let PreparedDeltaWorker {
    links,
    mut items,
    mut stack,
  } = match prepare_delta_worker(
    &task.nodes,
    task.root_bytes,
    (task.root_id, task.root_depth, task.root_offset, root_at),
    peak_frames,
    &mut admission,
  ) {
    Ok(ready) => ready,
    Err(refusal) => {
      let at = refusal.pack_offset().unwrap_or(err_at);
      return VerifiedDeltaTree {
        items: Vec::new(),
        trees: dedup.finish(),
        first_error: Some((at, refusal)),
      };
    }
  };
  let mut first_error: Option<(u64, unpack::Refusal)> = None;
  let surplus = task.worker_admission.saturating_sub(min_need);
  let retain_cap = surplus.min(
    task
      .worker_admission
      .checked_div(DELTA_RETAIN_DIVISOR)
      .unwrap_or(0),
  );
  let mut retain = RetainBudget {
    retained: 0,
    cap: retain_cap,
  };
  let ctx = DeltaWorkerCtx {
    format: task.format,
    kind: task.root_kind,
    room: task.room,
  };
  while let Some(mut frame) = stack.pop() {
    let child_idx = frame.next_child;
    if child_idx == NO_TREE_CHILD {
      admission.release(frame.base_hold);
      continue;
    }
    frame.next_child = links
      .next_sibling
      .get(child_idx)
      .copied()
      .unwrap_or(NO_TREE_CHILD);
    let is_last_child = frame.next_child == NO_TREE_CHILD;
    let Some(node) = task.nodes.get(child_idx) else {
      admission.release(frame.base_hold);
      continue;
    };
    let parent_meta = (frame.base_id, frame.base_depth, frame.base_offset);
    let applied = apply_delta_checked(&frame.base_bytes, node, &mut admission);
    if is_last_child {
      admission.release(frame.base_hold);
      drop(frame.base_bytes);
    } else if let Err(refusal) = try_push_dfs_frame(&mut stack, frame, &mut admission) {
      first_error = Some(unpack::pick_earlier_refusal(
        first_error,
        (node.offset, refusal),
      ));
      if let Ok((_, hold)) = applied {
        admission.release(hold);
      }
      release_stack_holds(&mut stack, &mut admission);
      break;
    }
    let child_first = links
      .first_child
      .get(child_idx)
      .copied()
      .unwrap_or(NO_TREE_CHILD);
    step_verified_delta_child(
      ctx,
      (node, parent_meta, child_first),
      applied,
      (&mut admission, &mut retain, &mut dedup, &mut stack),
      (&mut items, &mut first_error),
    );
  }
  VerifiedDeltaTree {
    items,
    trees: dedup.finish(),
    first_error,
  }
}

/// Releases every remaining `base_hold` on `stack` during early error unwind.
fn release_stack_holds(stack: &mut Vec<DeltaDfsFrame>, admission: &mut Admission) {
  while let Some(frame) = stack.pop() {
    admission.release(frame.base_hold);
  }
}

/// Pre-charged worker state built before starting [`verify_delta_tree`]'s DFS loop.
struct PreparedDeltaWorker {
  links: DeltaChildLinks,
  items: Vec<VerifiedDeltaItem>,
  stack: Vec<DeltaDfsFrame>,
}

/// Charges and reserves CSR child links, output item buffer, exact `peak_frames` DFS stack
/// capacity, root bytes, and initial DFS stack frame before running DFS.
fn prepare_delta_worker(
  nodes: &[unpack::DeltaNode],
  root_bytes: unpack::DeltaTreeRootBytes,
  (root_id, root_depth, root_offset, root_at): (ObjectId, u64, Option<u64>, u64),
  peak_frames: usize,
  admission: &mut Admission,
) -> Result<PreparedDeltaWorker, unpack::Refusal> {
  admission
    .charge_items::<VerifiedDeltaItem>(nodes.len())
    .map_err(unpack::Refusal::PastAdmission)?;
  let mut items = Vec::new();
  reserve_worker_vec(&mut items, nodes.len())?;
  let links = DeltaChildLinks::try_build(nodes, admission)?;
  admission
    .charge_items::<DeltaDfsFrame>(peak_frames)
    .map_err(unpack::Refusal::PastAdmission)?;
  let mut stack = Vec::new();
  reserve_worker_vec(&mut stack, peak_frames)?;
  let (root_bytes, root_hold) = materialize_delta_root(root_bytes, root_at, admission)?;
  try_push_dfs_frame(
    &mut stack,
    DeltaDfsFrame {
      base_bytes: root_bytes,
      base_hold: root_hold,
      base_id: root_id,
      base_depth: root_depth,
      base_offset: root_offset,
      next_child: links.root_first,
    },
    admission,
  )?;
  Ok(PreparedDeltaWorker {
    links,
    items,
    stack,
  })
}

/// Immutable per-tree verification settings passed into [`step_verified_delta_child`].
#[derive(Clone, Copy)]
struct DeltaWorkerCtx {
  format: crate::object_name::ObjectFormat,
  kind: crate::object_name::Kind,
  room: u64,
}

/// Materializes `root` (raw already held by Shard 0, or worker-inflated zlib charged to
/// `admission`).
fn materialize_delta_root(
  root: unpack::DeltaTreeRootBytes,
  root_at: u64,
  admission: &mut Admission,
) -> Result<(Vec<u8>, crate::Hold), unpack::Refusal> {
  match root {
    unpack::DeltaTreeRootBytes::Raw(bytes) => {
      // Shard 0 already holds `bytes.len()` in its own admission (`wave_holds`), so the worker
      // takes ownership without double-charging `worker_admission`.
      let hold = admission.hold(0).map_err(unpack::Refusal::PastAdmission)?;
      Ok((bytes, hold))
    }
    unpack::DeltaTreeRootBytes::Compressed { zlib, size } => {
      let hold = admission
        .hold(crate::to_u64(size))
        .map_err(unpack::Refusal::PastAdmission)?;
      match unpack::inflate_compressed_entry(&zlib, size, root_at) {
        Ok(bytes) => Ok((bytes, hold)),
        Err(refusal) => {
          admission.release(hold);
          Err(refusal)
        }
      }
    }
  }
}

/// Applies `node.delta` to `base_bytes`, charging the reconstructed target against `admission`.
fn apply_delta_checked(
  base_bytes: &[u8],
  node: &unpack::DeltaNode,
  admission: &mut Admission,
) -> Result<(Vec<u8>, crate::Hold), unpack::Refusal> {
  let mut scratch = Admission::new(admission.left());
  let bytes = crate::delta::apply(base_bytes, &node.delta, &mut scratch).map_err(|refusal| {
    unpack::Refusal::Delta {
      at: node.offset,
      refusal,
    }
  })?;
  let charged = admission.left().saturating_sub(scratch.left());
  let hold = admission
    .hold(charged)
    .map_err(unpack::Refusal::PastAdmission)?;
  Ok((bytes, hold))
}

/// Verifies one reconstructed delta child (SHA-1DC, BLAKE3, strict `fsck`, fused tree dedup,
/// `parse_meta`), pushes a child DFS frame when it has descendants, and retains non-`Blob` bytes
/// strictly within `retain` + `admission`.
fn step_verified_delta_child(
  ctx: DeltaWorkerCtx,
  (node, (base_id, base_depth, base_offset), child_first): (
    &unpack::DeltaNode,
    (ObjectId, u64, Option<u64>),
    usize,
  ),
  applied: Result<(Vec<u8>, crate::Hold), unpack::Refusal>,
  (admission, retain, dedup, stack): (
    &mut Admission,
    &mut RetainBudget,
    &mut LocalTargetDedup,
    &mut Vec<DeltaDfsFrame>,
  ),
  (items, first_error): (
    &mut Vec<VerifiedDeltaItem>,
    &mut Option<(u64, unpack::Refusal)>,
  ),
) {
  let depth = base_depth.saturating_add(1);
  let (target_bytes, target_hold) = match applied {
    Ok(pair) => pair,
    Err(refusal) => {
      if ctx.kind == crate::object_name::Kind::Tree {
        dedup.mark_malformed();
      }
      *first_error = Some(unpack::pick_earlier_refusal(
        *first_error,
        (node.offset, refusal),
      ));
      items.push(VerifiedDeltaItem {
        at: node.at,
        offset: node.offset,
        stored: node.stored,
        crc: node.crc,
        kind: ctx.kind,
        depth,
        base_id,
        base_offset,
        outcome: Err(refusal),
      });
      return;
    }
  };
  let content_len = crate::to_u64(target_bytes.len());
  let id = match crate::object_name::name_of(ctx.format, ctx.kind, &target_bytes) {
    Ok(id) => id,
    Err(attack) => {
      admission.release(target_hold);
      if ctx.kind == crate::object_name::Kind::Tree {
        dedup.mark_malformed();
      }
      let refusal = unpack::Refusal::Collision {
        at: node.offset,
        attack,
      };
      *first_error = Some(unpack::pick_earlier_refusal(
        *first_error,
        (node.offset, refusal),
      ));
      items.push(VerifiedDeltaItem {
        at: node.at,
        offset: node.offset,
        stored: node.stored,
        crc: node.crc,
        kind: ctx.kind,
        depth,
        base_id,
        base_offset,
        outcome: Err(refusal),
      });
      return;
    }
  };
  let content_id = slates_vcs::ContentId::of(&target_bytes);
  let mut special = Vec::new();
  let fsck_refusal = check_verified_object(
    ctx.kind,
    &target_bytes,
    ctx.format,
    &mut special,
    Some(dedup),
  );
  let meta = crate::store::parse_meta(ctx.format, ctx.kind, &target_bytes, ctx.room);
  let returned_content = match take_delta_returned_content(
    ctx.kind,
    (target_bytes, target_hold, content_len),
    (id, depth, node.offset, child_first),
    (admission, retain, stack),
  ) {
    Ok(content) => content,
    Err(refusal) => {
      *first_error = Some(unpack::pick_earlier_refusal(
        *first_error,
        (node.offset, refusal),
      ));
      items.push(VerifiedDeltaItem {
        at: node.at,
        offset: node.offset,
        stored: node.stored,
        crc: node.crc,
        kind: ctx.kind,
        depth,
        base_id,
        base_offset,
        outcome: Err(refusal),
      });
      return;
    }
  };
  items.push(VerifiedDeltaItem {
    at: node.at,
    offset: node.offset,
    stored: node.stored,
    crc: node.crc,
    kind: ctx.kind,
    depth,
    base_id,
    base_offset,
    outcome: Ok(VerifiedBody {
      id,
      content_id,
      content_len,
      content: returned_content,
      fsck_refusal,
      special,
      meta,
    }),
  });
}

/// Decides whether `target_bytes` is retained for `Recent` cache priming within `retain` and
/// `admission` (always dropping `Kind::Blob` and dropping excess non-`Blob` bytes via fallible
/// allocation) and fallibly pushes a child DFS frame when `child_first != NO_TREE_CHILD`.
fn take_delta_returned_content(
  kind: crate::object_name::Kind,
  (target_bytes, target_hold, content_len): (Vec<u8>, crate::Hold, u64),
  (id, depth, offset, child_first): (ObjectId, u64, u64, usize),
  (admission, retain, stack): (&mut Admission, &mut RetainBudget, &mut Vec<DeltaDfsFrame>),
) -> Result<Vec<u8>, unpack::Refusal> {
  let has_children = child_first != NO_TREE_CHILD;
  if kind == crate::object_name::Kind::Blob {
    if has_children {
      try_push_dfs_frame(
        stack,
        DeltaDfsFrame {
          base_bytes: target_bytes,
          base_hold: target_hold,
          base_id: id,
          base_depth: depth,
          base_offset: Some(offset),
          next_child: child_first,
        },
        admission,
      )?;
    } else {
      admission.release(target_hold);
    }
    return Ok(Vec::new());
  }
  let can_retain = retain.retained.saturating_add(content_len) <= retain.cap;
  if has_children {
    let returned = if can_retain {
      try_retain_copy(&target_bytes, content_len, admission, retain)
    } else {
      Vec::new()
    };
    try_push_dfs_frame(
      stack,
      DeltaDfsFrame {
        base_bytes: target_bytes,
        base_hold: target_hold,
        base_id: id,
        base_depth: depth,
        base_offset: Some(offset),
        next_child: child_first,
      },
      admission,
    )?;
    return Ok(returned);
  }
  admission.release(target_hold);
  if can_retain && admission.charge(content_len).is_ok() {
    retain.retained = retain.retained.saturating_add(content_len);
    Ok(target_bytes)
  } else {
    Ok(Vec::new())
  }
}

/// Fallibly copies `bytes` for `Recent` cache priming while charging `content_len` against
/// `admission` and `retain`; returns `Vec::new()` without failing verification when tight.
fn try_retain_copy(
  bytes: &[u8],
  content_len: u64,
  admission: &mut Admission,
  retain: &mut RetainBudget,
) -> Vec<u8> {
  let mut copy = Vec::new();
  if copy.try_reserve_exact(bytes.len()).is_err() || admission.charge(content_len).is_err() {
    return Vec::new();
  }
  copy.extend_from_slice(bytes);
  retain.retained = retain.retained.saturating_add(content_len);
  copy
}

/// What a session reads or does next.
enum State<'s> {
  /// The request, as its bytes arrive.
  Request(RequestReader<'s>),
  /// The pack that follows a whole request.
  Pack {
    /// The request.
    request: Request,
    /// The pack as its bytes arrive.
    reader: unpack::Reader<'static, NoIndex>,
  },
  /// The pack read whole, its waiting deltas resolved a turn at a time ([`Session::resolve_turn_into`], A-724's
  /// starvation fix), before its checks.
  Resolving {
    /// The request.
    request: Request,
    /// The pack, whole, its deltas being resolved.
    reader: unpack::Reader<'static, NoIndex>,
  },
  /// The push, read whole, its checks made a turn at a time ([`Session::check_turn`], A-719).
  Checking(Checking),
  /// The push, read and checked, waiting for its verdicts.
  Checked(Checked),
  /// Nothing: the push is answered, or was refused.
  Done,
}

/// One push over one connection, sans-io.
pub struct Session<'s, H> {
  /// What the server advertises.
  advertised: Advertised<'s>,
  /// The refs hidden from this pusher.
  hidden: H,
  /// What comes next.
  state: State<'s>,
  /// The objects of a pack read into the session's own keeper ([`Session::input`]); none of a pack
  /// read into the caller's ([`Session::input_into`]).
  held: Held,
  /// The first object of the pack git's checks refuse, found as each object was kept (A-719 part 3:
  /// its bytes in hand, so the checks after the pack read none of them again for this).
  refused: Option<(ObjectId, crate::objects::FsckId)>,
  /// Pack byte offset of `refused` so parallel delta-tree settlement preserves exact minimum-offset
  /// deterministic `fsck` refusal precedence.
  refused_at: Option<u64>,
  /// Any `.gitmodules` and `.gitattributes` entries referenced by pushed trees, checked once the pack
  /// is unpacked.
  special: Vec<super::fsck::SpecialBlob>,
  /// Pack-offset-tagged special dotfile entries gathered from parallel delta-tree settlement, sorted
  /// into deterministic pack-offset order before entering [`Checking`].
  special_deferred: Vec<(u64, super::fsck::SpecialBlob)>,
  /// Bounded deduplicated tree targets accumulated during deferred worker verification, handed to
  /// [`Checking`] when entering connectivity checks.
  tree_edges: TreeEdgeSet,
  /// Exact live admission bytes currently held by `self.tree_edges` (O(1) reclamation query).
  tree_edges_held: u64,
  /// Non-vacuity counters captured when connectivity checks finish.
  walk_counters: WalkCounters,
  /// How many of the client's bytes were the pack's, each charged to the admission as it arrived: what the caller keeps
  /// of them is its own (a server's push holds the pack as its objects' one copy, A-723 and main's ruling B part 2), so
  /// the session keeps none ([`Session::pack_len`]).
  pack_len: u64,
}

impl<'s, H: HiddenRefs> Session<'s, H> {
  /// A session of a push to a server that advertises `advertised`, hiding what `hidden` hides.
  pub fn new(advertised: &Advertised<'s>, hidden: H) -> Self {
    Self {
      advertised: *advertised,
      hidden,
      state: State::Request(RequestReader::new(advertised)),
      held: Held::default(),
      refused: None,
      refused_at: None,
      special: Vec::new(),
      special_deferred: Vec::new(),
      tree_edges: TreeEdgeSet::default(),
      tree_edges_held: 0,
      walk_counters: WalkCounters::default(),
      pack_len: 0,
    }
  }

  /// Non-vacuity counters for zero-reinflate connectivity paths.
  pub fn walk_counters(&self) -> WalkCounters {
    match &self.state {
      State::Checking(checking) => checking.walk_counters(),
      _ => self.walk_counters,
    }
  }

  /// Live `(total_bytes, table_bytes)` retained by `tree_edges` across session states (for tests).
  #[cfg(test)]
  pub(crate) fn tree_edges_retained_bytes(&self) -> (u64, u64) {
    match &self.state {
      State::Checking(checking) => checking.tree_edges_retained_bytes(),
      _ => (
        self.tree_edges.retained_bytes(),
        self.tree_edges.table_retained_bytes(),
      ),
    }
  }

  /// The hidden-ref policy the session started under.
  pub fn hidden(&self) -> &H {
    &self.hidden
  }

  /// Writes the advertisement of `refs` (in git's order, by name) a pusher may see: every one
  /// `hidden` does not hide.
  pub fn advertise(&self, refs: &[(ObjectId, &[u8])], out: &mut impl Out) -> Result<(), Refusal> {
    write_advertisement(&visible(refs, &self.hidden), &self.advertised, out)
  }

  /// Takes the client's next bytes, a thin pack's bases and a push of deletes' checks read from
  /// `repository`, the pack's objects kept in the session's own memory: whether the push is now
  /// read whole, checked or with its pack's checks to make ([`Session::check_turn`]). Once read
  /// whole, and once done, it takes no more. A refusal ends the session.
  pub fn input<R: Repository + ?Sized>(
    &mut self,
    bytes: &[u8],
    repository: &R,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    let mut held = core::mem::take(&mut self.held);
    let mut site = InMemory {
      repository,
      held: &mut held,
    };
    let taken = self.input_into(bytes, &mut site, admission);
    self.held = held;
    taken
  }

  /// The repository's hash format advertised by this session.
  pub fn format(&self) -> crate::object_name::ObjectFormat {
    self.advertised.format
  }

  /// Parses only the receive-pack pkt-line request on the owner shard so raw pack bytes can stream
  /// directly into a dedicated parked `BulkPool` inflate helper (or inline `RawPackReader`, R8).
  pub fn input_request_only<S: Keep + Repository>(
    &mut self,
    bytes: &[u8],
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<RequestInput, Refusal> {
    let outcome = self.take_request_only(bytes, site, admission);
    if outcome.is_err() {
      self.release_tree_edges(admission);
      self.state = State::Done;
    }
    outcome
  }

  /// Inner body of [`Session::input_request_only`] before a refusal ends the session.
  fn take_request_only<S: Keep + Repository>(
    &mut self,
    bytes: &[u8],
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<RequestInput, Refusal> {
    if matches!(self.state, State::Pack { .. }) {
      return Ok(RequestInput::PackBegun { pack_start: 0 });
    }
    let State::Request(reader) = &mut self.state else {
      return Ok(RequestInput::More);
    };
    let took = reader.read(bytes, admission)?;
    if !reader.is_whole() {
      return Ok(RequestInput::More);
    }
    let State::Request(reader) = core::mem::replace(&mut self.state, State::Done) else {
      return Ok(RequestInput::More);
    };
    let request = reader.request()?;
    if !request.wants_pack() {
      let checked = check(request, None, (&*site, &*site), &self.hidden, admission)?;
      self.state = State::Checked(checked);
      return Ok(RequestInput::Ready);
    }
    let reader = unpack::Reader::new(self.advertised.format, &NO_INDEX);
    self.state = State::Pack { request, reader };
    Ok(RequestInput::PackBegun { pack_start: took })
  }

  /// Charges and counts `len` incoming pack bytes arriving after the request flush, invalidating
  /// optional `TreeEdgeSet` holds first whenever `admission.left() < len` so tight admission never
  /// aborts valid pushes spuriously.
  pub fn note_pack_bytes(&mut self, len: usize, admission: &mut Admission) -> Result<(), Refusal> {
    let bytes = crate::to_u64(len);
    if admission.left() < bytes {
      self.invalidate_tree_edges(admission);
    }
    if let Err(past) = admission.charge(bytes) {
      self.release_tree_edges(admission);
      self.state = State::Done;
      return Err(Refusal::PastAdmission(past));
    }
    self.pack_len = self.pack_len.saturating_add(bytes);
    Ok(())
  }

  /// Records the pack header's declared object count from [`unpack::RawPackReader`].
  pub fn begin_raw_pack(
    &mut self,
    objects: u32,
    admission: &mut Admission,
  ) -> Result<(), unpack::Refusal> {
    let State::Pack { reader, .. } = &mut self.state else {
      return Ok(());
    };
    reader.begin_raw(objects, admission)
  }

  /// Ingests one raw entry from [`unpack::RawPackReader`] in pack order.
  pub fn ingest_raw_entry(
    &mut self,
    entry: unpack::RawEntry,
    admission: &mut Admission,
  ) -> Result<Option<unpack::Unverified>, unpack::Refusal> {
    let State::Pack { reader, .. } = &mut self.state else {
      return Ok(None);
    };
    reader.ingest_raw_entry(entry, admission)
  }

  /// Records the verified pack trailer checksum from [`unpack::RawPackReader`].
  pub fn complete_raw_trailer(&mut self, checksum: ObjectId, at: u64) {
    if let State::Pack { reader, .. } = &mut self.state {
      reader.complete_raw_trailer(checksum, at);
    }
  }

  /// Whether the active pack reader still holds unresolved `State::Waiting` deltas.
  pub fn has_waiting_deltas(&self) -> bool {
    match &self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => reader.has_waiting_deltas(),
      _ => false,
    }
  }

  /// Releases all admission holds held by waiting deltas on teardown or fatal error.
  pub fn release_waiting_holds(&mut self, admission: &mut Admission) {
    if let State::Pack { reader, .. } | State::Resolving { reader, .. } = &mut self.state {
      reader.release_waiting_holds(admission);
    }
  }

  /// Deterministic refusal for the earliest remaining waiting delta (`DeltaBaseMissing` / `Cycle`).
  pub fn first_unresolved_refusal(&self) -> Option<unpack::Refusal> {
    match &self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => {
        reader.first_unresolved_refusal()
      }
      _ => None,
    }
  }

  /// Pack byte offset of the earliest remaining waiting external `REF_DELTA` (`Base::Id`) entry.
  pub fn first_waiting_ref_delta_offset(&self) -> Option<u64> {
    match &self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => {
        reader.first_waiting_ref_delta_offset()
      }
      _ => None,
    }
  }

  /// Returns `(kind, id, depth, offset)` for resolved entry `at`, if settled.
  pub fn entry_resolved(
    &self,
    at: usize,
  ) -> Option<(crate::object_name::Kind, ObjectId, u64, u64)> {
    match &self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => reader.entry_resolved(at),
      _ => None,
    }
  }

  /// Number of pack entries ingested into the active pack reader so far.
  pub fn entries_len(&self) -> usize {
    match &self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => reader.entries_len(),
      _ => 0,
    }
  }

  /// Pass 2A: extracts all waiting `OFS_DELTA` trees rooted at resolved entries.
  pub fn extract_ofs_delta_forest(
    &mut self,
  ) -> Result<Vec<unpack::ExtractedDeltaTree>, (u64, unpack::Refusal)> {
    self.extract_ofs_delta_forest_up_to(usize::MAX)
  }

  /// Streaming Pass 2A: extracts waiting `OFS_DELTA` trees strictly before entry index `limit_at`
  /// rooted at currently resolved entries.
  pub fn extract_ofs_delta_forest_up_to(
    &mut self,
    limit_at: usize,
  ) -> Result<Vec<unpack::ExtractedDeltaTree>, (u64, unpack::Refusal)> {
    match &mut self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => {
        reader.extract_ofs_delta_forest_up_to(limit_at)
      }
      _ => Ok(Vec::new()),
    }
  }

  /// Pass 2B (in-pack): extracts all waiting `REF_DELTA` trees (and their `OFS_DELTA` descendants)
  /// rooted at resolved in-pack entries.
  pub fn extract_ref_delta_forest(
    &mut self,
  ) -> Result<Vec<unpack::ExtractedDeltaTree>, (u64, unpack::Refusal)> {
    match &mut self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => {
        reader.extract_ref_delta_forest()
      }
      _ => Ok(Vec::new()),
    }
  }

  /// Pass 2B (thin pack): extracts waiting `REF_DELTA` trees (and their `OFS_DELTA` descendants)
  /// whose bases are held outside the pack by `repository`.
  pub fn extract_outside_delta_forest<R: Repository + ?Sized>(
    &mut self,
    repository: &R,
    admission: &mut Admission,
    stopped: &mut crate::away::WaitOnce<(usize, u64)>,
  ) -> Result<unpack::OutsideExtract, (u64, unpack::Refusal)> {
    let reader = match &mut self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => reader,
      _ => return Ok(unpack::OutsideExtract::None),
    };
    let outside = RepoOutside(repository);
    reader.extract_outside_delta_forest(&outside, admission, stopped)
  }

  /// Settles one parallel [`VerifiedDeltaTree`] into the active reader, session `fsck` state
  /// (maintaining strict minimum-offset refusal precedence), and bounded [`TreeEdgeSet`].
  pub fn settle_delta_tree<R: Repository + ?Sized>(
    &mut self,
    tree: VerifiedDeltaTree,
    repository: &R,
    admission: &mut Admission,
  ) -> (Vec<SettledObject>, Option<(u64, unpack::Refusal)>) {
    let reader = match &mut self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => reader,
      _ => return (Vec::new(), tree.first_error),
    };
    let mut settled = Vec::new();
    if let Err(refusal) = reserve_worker_vec(&mut settled, tree.items.len()) {
      let err_at = tree.items.first().map_or(0, |item| item.offset);
      let err = unpack::pick_earlier_refusal(tree.first_error, (err_at, refusal));
      self.invalidate_tree_edges(admission);
      return (Vec::new(), Some(err));
    }
    let mut first_error = tree.first_error;
    for item in tree.items {
      let mut fsck = DeferredFsck {
        refused: &mut self.refused,
        refused_at: &mut self.refused_at,
        special: &mut self.special_deferred,
      };
      match settle_one_delta_item(reader, repository, &mut fsck, item, admission) {
        Ok(object) => settled.push(object),
        Err(err) => first_error = Some(unpack::pick_earlier_refusal(first_error, err)),
      }
    }
    if first_error.is_none() && self.refused.is_none() {
      self.merge_tree_edges(tree.trees, admission);
    } else {
      self.invalidate_tree_edges(admission);
    }
    (settled, first_error)
  }

  /// Whether the optional `TreeEdgeSet` currently holds live admission bytes.
  pub fn has_tree_edges(&self) -> bool {
    self.tree_edges_held > 0
  }

  /// Live admission bytes currently held by the optional `TreeEdgeSet`.
  pub fn tree_edges_held_bytes(&self) -> u64 {
    self.tree_edges_held
  }

  /// Merges `chunk` into `self.tree_edges` while keeping `self.tree_edges_held` exact.
  fn merge_tree_edges(&mut self, chunk: ChunkTreeTargets, admission: &mut Admission) {
    let before = admission.left();
    self.tree_edges.merge_chunk(chunk, admission);
    let after = admission.left();
    if after < before {
      self.tree_edges_held = self
        .tree_edges_held
        .saturating_add(before.saturating_sub(after));
    } else if after > before {
      self.tree_edges_held = self
        .tree_edges_held
        .saturating_sub(after.saturating_sub(before));
    }
  }

  /// Releases `self.tree_edges` holds and clears `self.tree_edges_held`.
  fn release_tree_edges(&mut self, admission: &mut Admission) {
    self.tree_edges.release(admission);
    self.tree_edges_held = 0;
  }

  /// Drops the optional deduplicated `TreeEdgeSet` cache and returns all of its holds to
  /// `admission` so mandatory pack intake or delta-application allocations never fail with
  /// spurious `PastAdmission`; connectivity checking falls back cleanly to exact per-tree
  /// verification (`connect.rs`).
  pub fn invalidate_tree_edges(&mut self, admission: &mut Admission) {
    self.tree_edges.invalidate(admission);
    self.tree_edges_held = 0;
  }

  /// [`Session::input_into`] in deferred-naming mode: unpacks entries into `batch` without running
  /// synchronous SHA-1DC, `fsck`, or BLAKE3 on the owner shard so the caller can pipeline
  /// [`verify_unpacked`] across all shards.
  pub fn input_deferred<S: Keep + Repository>(
    &mut self,
    bytes: &[u8],
    site: &mut S,
    admission: &mut Admission,
    batch: &mut unpack::DeferredBatch,
  ) -> Result<DeferredInput, Refusal> {
    let taken = self.take_deferred(bytes, site, admission, batch);
    if taken.is_err() {
      self.release_tree_edges(admission);
      self.state = State::Done;
    }
    taken
  }

  /// [`Session::input_deferred`]'s inner body before a refusal ends the session.
  fn take_deferred<S: Keep + Repository>(
    &mut self,
    bytes: &[u8],
    site: &mut S,
    admission: &mut Admission,
    batch: &mut unpack::DeferredBatch,
  ) -> Result<DeferredInput, Refusal> {
    let mut rest = bytes;
    if let State::Request(reader) = &mut self.state {
      let took = reader.read(rest, admission)?;
      if !reader.is_whole() {
        return Ok(DeferredInput::More);
      }
      rest = rest.get(took..).unwrap_or_default();
      let State::Request(reader) = core::mem::replace(&mut self.state, State::Done) else {
        return Ok(DeferredInput::More);
      };
      let request = reader.request()?;
      if !request.wants_pack() {
        let checked = check(request, None, (&*site, &*site), &self.hidden, admission)?;
        self.state = State::Checked(checked);
        return Ok(DeferredInput::Ready);
      }
      let reader = unpack::Reader::new(self.advertised.format, &NO_INDEX);
      self.state = State::Pack { request, reader };
    }
    if !matches!(self.state, State::Pack { .. }) {
      return Ok(DeferredInput::More);
    }
    let bytes = crate::to_u64(rest.len());
    if admission.left() < bytes {
      self.invalidate_tree_edges(admission);
    }
    let State::Pack { reader, .. } = &mut self.state else {
      return Ok(DeferredInput::More);
    };
    admission.charge(bytes).map_err(Refusal::PastAdmission)?;
    self.pack_len = self.pack_len.saturating_add(bytes);
    let mut fscking = Fscking {
      site: &mut *site,
      format: self.advertised.format,
      refused: &mut self.refused,
      refused_at: &mut self.refused_at,
      special: &mut self.special,
    };
    let read = reader
      .read_deferred(rest, admission, &mut fscking, batch)
      .map(|_| ());
    if read.is_ok() && !reader.is_whole() {
      return Ok(DeferredInput::More);
    }
    Ok(DeferredInput::PackEnded(read))
  }

  /// Settles a batch of worker-verified [`VerifiedObject`] entries in exact pack order into the
  /// active pack reader and session fsck state: returns `(settled, first_collision_error)` while
  /// ensuring any holds past a collision error are released back to `admission`.
  pub fn settle_deferred<R: Repository + ?Sized>(
    &mut self,
    verified: Vec<VerifiedObject>,
    repository: &R,
    admission: &mut Admission,
  ) -> (Vec<SettledObject>, Option<unpack::Refusal>) {
    if verified
      .iter()
      .any(|item| item.kind == crate::object_name::Kind::Tree)
    {
      self.invalidate_tree_edges(admission);
    }
    self.settle_verified_items(verified, repository, admission)
  }

  /// Settles one worker-verified [`VerifiedGroup`] (objects + worker-deduplicated tree targets) in
  /// exact pack order into the active pack reader, session fsck state, and bounded [`TreeEdgeSet`].
  pub fn settle_deferred_group<R: Repository + ?Sized>(
    &mut self,
    group: VerifiedGroup,
    repository: &R,
    admission: &mut Admission,
  ) -> (Vec<SettledObject>, Option<unpack::Refusal>) {
    let active = matches!(self.state, State::Pack { .. } | State::Resolving { .. });
    let (settled, first_error) = self.settle_verified_items(group.items, repository, admission);
    if active && first_error.is_none() && self.refused.is_none() {
      self.merge_tree_edges(group.trees, admission);
    } else {
      self.invalidate_tree_edges(admission);
    }
    (settled, first_error)
  }

  /// Shared settlement loop for [`Session::settle_deferred`] and [`Session::settle_deferred_group`].
  fn settle_verified_items<R: Repository + ?Sized>(
    &mut self,
    verified: Vec<VerifiedObject>,
    repository: &R,
    admission: &mut Admission,
  ) -> (Vec<SettledObject>, Option<unpack::Refusal>) {
    let reader = match &mut self.state {
      State::Pack { reader, .. } | State::Resolving { reader, .. } => reader,
      _ => {
        for item in verified {
          admission.release(item.hold);
        }
        return (Vec::new(), None);
      }
    };
    let mut settled = Vec::new();
    if let Err(refusal) = reserve_worker_vec(&mut settled, verified.len()) {
      for item in verified {
        admission.release(item.hold);
      }
      return (Vec::new(), Some(refusal));
    }
    let mut first_error = None;
    for item in verified {
      if first_error.is_some() {
        admission.release(item.hold);
        continue;
      }
      let mut fsck = DeferredFsck {
        refused: &mut self.refused,
        refused_at: &mut self.refused_at,
        special: &mut self.special_deferred,
      };
      match settle_one_verified(reader, repository, &mut fsck, item, admission) {
        Ok(object) => settled.push(object),
        Err(refusal) => first_error = Some(refusal),
      }
    }
    (settled, first_error)
  }

  /// Completes deferred pack intake once every in-flight batch has been settled via
  /// [`Session::settle_deferred`], entering [`State::Resolving`] or [`State::Checking`].
  pub fn finish_deferred<S: Keep + Repository>(
    &mut self,
    read: Result<(), unpack::Refusal>,
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    let finished = self.check_pack(read, site, admission);
    if finished.is_err() {
      self.state = State::Done;
    }
    finished
  }

  /// [`Session::input`], the pack read into `site` (A-719 part 3): its keeper, which a server's
  /// quarantine is, and the repository its thin bases and a push of deletes' checks are read from.
  pub fn input_into<S: Keep + Repository>(
    &mut self,
    bytes: &[u8],
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    let taken = self.take(bytes, site, admission);
    if taken.is_err() {
      self.state = State::Done;
    }
    taken
  }

  /// [`Session::input_into`]'s reading, before a refusal ends the session.
  fn take<S: Keep + Repository>(
    &mut self,
    bytes: &[u8],
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    let mut rest = bytes;
    if let State::Request(reader) = &mut self.state {
      let took = reader.read(rest, admission)?;
      if !reader.is_whole() {
        return Ok(false);
      }
      rest = rest.get(took..).unwrap_or_default();
      let State::Request(reader) = core::mem::replace(&mut self.state, State::Done) else {
        return Ok(false);
      };
      let request = reader.request()?;
      if !request.wants_pack() {
        let checked = check(request, None, (&*site, &*site), &self.hidden, admission)?;
        self.state = State::Checked(checked);
        return Ok(true);
      }
      let reader = unpack::Reader::new(self.advertised.format, &NO_INDEX);
      self.state = State::Pack { request, reader };
    }
    let State::Pack { reader, .. } = &mut self.state else {
      return Ok(false);
    };
    admission
      .charge(crate::to_u64(rest.len()))
      .map_err(Refusal::PastAdmission)?;
    self.pack_len = self.pack_len.saturating_add(crate::to_u64(rest.len()));
    let mut fscking = Fscking {
      site: &mut *site,
      format: self.advertised.format,
      refused: &mut self.refused,
      refused_at: &mut self.refused_at,
      special: &mut self.special,
    };
    let read = reader.read_into(rest, admission, &mut fscking).map(|_| ());
    if read.is_ok() && !reader.is_whole() {
      return Ok(false);
    }
    self.check_pack(read, site, admission)
  }

  /// The client's bytes have ended: whether the push is now read whole, checked or with its pack's
  /// checks to make. A request cut short is refused, ending the session; a pack cut short is
  /// checked as git answers a short pack.
  pub fn end<R: Repository + ?Sized>(
    &mut self,
    repository: &R,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    let mut held = core::mem::take(&mut self.held);
    let mut site = InMemory {
      repository,
      held: &mut held,
    };
    let ended = self.end_into(&mut site, admission);
    self.held = held;
    ended
  }

  /// [`Session::end`], the pack read into `site` ([`Session::input_into`]).
  pub fn end_into<S: Keep + Repository>(
    &mut self,
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    match &self.state {
      State::Request(_) => {
        let State::Request(reader) = core::mem::replace(&mut self.state, State::Done) else {
          return Ok(false);
        };
        reader.request().map(|_| false)
      }
      State::Pack { .. } => {
        let checked = self.check_pack(Ok(()), site, admission);
        if checked.is_err() {
          self.state = State::Done;
        }
        checked
      }
      State::Resolving { .. } | State::Checking(_) | State::Checked(_) | State::Done => Ok(false),
    }
  }

  /// The push, read and checked, until it is answered: each object's place, and each command's
  /// refusal by the checks.
  pub fn checked(&self) -> Option<&Checked> {
    match &self.state {
      State::Checked(checked) => Some(checked),
      _ => None,
    }
  }

  /// The checked push, taken to be decided a command at a time ([`super::Deciding`], A-719); the
  /// session is done after it. None while no push waits checked.
  pub fn take_checked(&mut self) -> Option<Checked> {
    match core::mem::replace(&mut self.state, State::Done) {
      State::Checked(checked) => Some(checked),
      other => {
        self.state = other;
        None
      }
    }
  }

  /// The bytes of the objects the session read into its own memory ([`Session::input`]).
  pub fn kept(&self) -> &dyn Contents {
    &self.held
  }

  /// Decides the checked push through `judge` and writes the answer to `out`: what was received,
  /// or `None` when no push waits checked. The session is done after it.
  pub fn answer<J: Judge + ?Sized>(
    &mut self,
    judge: &mut J,
    out: &mut impl Out,
    admission: &mut Admission,
  ) -> Result<Option<Received>, Refusal> {
    let received = self.decide(judge, admission)?;
    if let Some(received) = &received {
      write_report(received, out)?;
    }
    Ok(received)
  }

  /// [`Session::answer`] for a push read into the caller's site, its objects' bytes lent to the
  /// judge from `contents` where the caller lends them (a server's judge reads its own store).
  pub fn answer_with<J: Judge + ?Sized>(
    &mut self,
    judge: &mut J,
    contents: Option<&dyn Contents>,
    out: &mut impl Out,
    admission: &mut Admission,
  ) -> Result<Option<Received>, Refusal> {
    let received = self.decide_with(judge, contents, admission)?;
    if let Some(received) = &received {
      write_report(received, out)?;
    }
    Ok(received)
  }

  /// Decides the checked push through `judge`, writing nothing: what was received, or `None` when
  /// no push waits checked. The session is done after it. Its answer is [`write_report`]'s, or
  /// [`super::write_report_held`]'s and [`super::write_report_end`]'s around what git sends after
  /// its report, `post-receive`'s words (A-665 part 3).
  pub fn decide<J: Judge + ?Sized>(
    &mut self,
    judge: &mut J,
    admission: &mut Admission,
  ) -> Result<Option<Received>, Refusal> {
    let State::Checked(checked) = core::mem::replace(&mut self.state, State::Done) else {
      return Ok(None);
    };
    decide(checked, Some(&self.held), judge, admission).map(Some)
  }

  /// [`Session::decide`] for a push read into the caller's site ([`Session::answer_with`]).
  pub fn decide_with<J: Judge + ?Sized>(
    &mut self,
    judge: &mut J,
    contents: Option<&dyn Contents>,
    admission: &mut Admission,
  ) -> Result<Option<Received>, Refusal> {
    let State::Checked(checked) = core::mem::replace(&mut self.state, State::Done) else {
      return Ok(None);
    };
    decide(checked, contents, judge, admission).map(Some)
  }

  /// How many of the client's bytes so far were the pack's: the pack is the last of each call's bytes, so a caller that
  /// keeps it takes the bytes past what it kept from the end of the call's (A-723: its record keeps them durably,
  /// compressed and with their deltas, so a push's objects are never recorded inflated).
  pub fn pack_len(&self) -> u64 {
    self.pack_len
  }

  /// Whether the push is answered, or was refused.
  pub fn is_done(&self) -> bool {
    matches!(self.state, State::Done)
  }

  /// Finishes the pack that has ended or been refused (`read`) into `site`, its checks to make a
  /// turn at a time.
  fn check_pack<S: Keep + Repository>(
    &mut self,
    read: Result<(), unpack::Refusal>,
    site: &mut S,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    let State::Pack { request, reader } = core::mem::replace(&mut self.state, State::Done) else {
      return Ok(false);
    };
    // A pack read whole resolves its waiting deltas a turn at a time from here (A-724's starvation fix: in one poll, a
    // push's last input step took 1.4 s for git/git v1.5.0); one cut short or refused is finished now.
    if read.is_ok() && reader.is_whole() {
      self.state = State::Resolving { request, reader };
      return Ok(true);
    }
    self.finish_pack(request, reader, read, site, admission);
    Ok(true)
  }

  /// The pack finished into `site` (its deltas all resolved, or the read refused), and its checks begun.
  fn finish_pack<S: Keep + Repository>(
    &mut self,
    request: Request,
    reader: unpack::Reader<'static, NoIndex>,
    read: Result<(), unpack::Refusal>,
    site: &mut S,
    admission: &mut Admission,
  ) {
    let mut fscking = Fscking {
      site,
      format: self.advertised.format,
      refused: &mut self.refused,
      refused_at: &mut self.refused_at,
      special: &mut self.special,
    };
    let unpacked = finished_pack(reader, read, &mut fscking, admission);
    let unpacked = match (unpacked, self.refused) {
      (Ok(kept), Some((id, finding))) => Err(super::PackRefused {
        objects: u32::try_from(kept.objects.len()).ok(),
        why: super::PackRefusal::Fsck { id, finding },
      }),
      (unpacked, _) => unpacked,
    };
    let mut special = core::mem::take(&mut self.special);
    let mut special_deferred = core::mem::take(&mut self.special_deferred);
    if !special_deferred.is_empty() {
      special_deferred.sort_by_key(|(offset, _)| *offset);
      special.extend(special_deferred.into_iter().map(|(_, blob)| blob));
    }
    let mut tree_edges = core::mem::take(&mut self.tree_edges);
    self.tree_edges_held = 0;
    if unpacked.is_err() {
      tree_edges.release(admission);
    }
    self.state = State::Checking(Checking::fscked_with_trees(
      request,
      Some(unpacked),
      special,
      tree_edges,
    ));
  }

  /// Whether the client asked its answer multiplexed (`side-band-64k`), once its request is read: what lets the edge
  /// send git's keepalive while the push is answered (A-722's keepalive, git's `receive.keepAlive`).
  pub fn side_band(&self) -> bool {
    self
      .request()
      .is_some_and(|request| request.requested.side_band_64k)
  }

  /// The push's request, once it is read whole and until the push is checked and taken ([`Session::take_checked`]) or
  /// refused.
  pub fn request(&self) -> Option<&Request> {
    match &self.state {
      State::Pack { request, .. } | State::Resolving { request, .. } => Some(request),
      State::Checking(checking) => Some(checking.request()),
      State::Checked(checked) => Some(&checked.request),
      State::Request(_) | State::Done => None,
    }
  }

  /// Whether the pack's checks are still to make: its waiting deltas still resolving, or its checks under way.
  pub fn is_checking(&self) -> bool {
    matches!(self.state, State::Resolving { .. } | State::Checking(_))
  }

  /// Whether the pack's waiting deltas are still resolving ([`Session::resolve_turn_into`]).
  pub fn is_resolving(&self) -> bool {
    matches!(self.state, State::Resolving { .. })
  }

  /// One turn of resolving the whole pack's waiting deltas into `site` (A-724's starvation fix), for `quantum` and at
  /// least one unit: whether they are all resolved and the pack's checks begun. Answers so at once where nothing is
  /// resolving. A delta that cannot resolve ends the reading as a refused pack, its checks begun, as a short pack's are.
  pub fn resolve_turn_into<S: Keep + Repository>(
    &mut self,
    site: &mut S,
    admission: &mut Admission,
    quantum: Quantum<'_>,
  ) -> Result<bool, Refusal> {
    let State::Resolving { reader, .. } = &mut self.state else {
      return Ok(true);
    };
    let mut fscking = Fscking {
      site: &mut *site,
      format: self.advertised.format,
      refused: &mut self.refused,
      refused_at: &mut self.refused_at,
      special: &mut self.special,
    };
    let turned = reader.resolve_turn(admission, &mut super::Thin(&mut fscking), quantum);
    let read = match turned {
      Ok(false) => return Ok(false),
      Ok(true) => Ok(()),
      Err(refusal) => Err(refusal),
    };
    let State::Resolving { request, reader } = core::mem::replace(&mut self.state, State::Done)
    else {
      return Ok(true);
    };
    self.finish_pack(request, reader, read, site, admission);
    Ok(true)
  }

  /// [`Session::resolve_turn_into`] in deferred-naming mode: applies ready waiting deltas into
  /// `batch` without running synchronous SHA-1DC/BLAKE3/fsck so the caller can scatter verification
  /// across all daemon shards and settle each batch via [`Session::settle_deferred`]. Transitions
  /// `State::Resolving` to `State::Checking` once all waiting deltas finish (or on unpack refusal).
  pub fn resolve_turn_deferred<S: Keep + Repository>(
    &mut self,
    site: &mut S,
    admission: &mut Admission,
    batch: &mut unpack::DeferredBatch,
    (target_bytes, quantum): (u64, Quantum<'_>),
  ) -> Result<unpack::DeferredResolve, Refusal> {
    let State::Resolving { reader, .. } = &mut self.state else {
      return Ok(unpack::DeferredResolve::Done);
    };
    let mut fscking = Fscking {
      site: &mut *site,
      format: self.advertised.format,
      refused: &mut self.refused,
      refused_at: &mut self.refused_at,
      special: &mut self.special,
    };
    let turned = reader.resolve_turn_deferred(
      admission,
      &mut super::Thin(&mut fscking),
      batch,
      (target_bytes, quantum),
    );
    let read = match turned {
      Ok(unpack::DeferredResolve::Batch) => return Ok(unpack::DeferredResolve::Batch),
      Ok(unpack::DeferredResolve::NeedSettle) => return Ok(unpack::DeferredResolve::NeedSettle),
      Ok(unpack::DeferredResolve::Away) => return Ok(unpack::DeferredResolve::Away),
      Ok(unpack::DeferredResolve::Failed(refusal)) => {
        return Ok(unpack::DeferredResolve::Failed(refusal));
      }
      Ok(unpack::DeferredResolve::Done) => Ok(()),
      Err(refusal) => {
        batch.release_all(admission);
        if reader.pending_names() > 0 {
          return Ok(unpack::DeferredResolve::Failed(refusal));
        }
        Err(refusal)
      }
    };
    let State::Resolving { request, reader } = core::mem::replace(&mut self.state, State::Done)
    else {
      return Ok(unpack::DeferredResolve::Done);
    };
    self.finish_pack(request, reader, read, site, admission);
    Ok(unpack::DeferredResolve::Done)
  }

  /// Transitions `State::Resolving` to `State::Checking` with a worker-detected collision refusal
  /// encountered while settling a deferred resolution batch.
  pub fn finish_resolving_with_error<S: Keep + Repository>(
    &mut self,
    err: unpack::Refusal,
    site: &mut S,
    admission: &mut Admission,
  ) {
    let State::Resolving { request, reader } = core::mem::replace(&mut self.state, State::Done)
    else {
      return;
    };
    self.finish_pack(request, reader, Err(err), site, admission);
  }

  /// One turn of the pack's checks against `repository`, the objects read back from the session's
  /// own memory, for `quantum` and at least one unit of work (A-719): whether the push is now
  /// checked ([`Session::checked`]). A push already checked answers so at once; one with no checks
  /// under way, `false`. A refusal ends the session.
  pub fn check_turn<R: Repository + ?Sized>(
    &mut self,
    repository: &R,
    admission: &mut Admission,
    quantum: Quantum<'_>,
  ) -> Result<bool, Refusal> {
    let mut held = core::mem::take(&mut self.held);
    if self.is_resolving() {
      let mut site = InMemory {
        repository,
        held: &mut held,
      };
      let resolved = self.resolve_turn_into(&mut site, admission, quantum);
      self.held = held;
      // A turn resolving the pack's deltas is this call's turn; its checks begin with the next.
      return resolved.map(|_| false);
    }
    let turned = self.check_turn_with((repository, &held), admission, quantum);
    self.held = held;
    turned
  }

  /// [`Session::check_turn`], the objects read back from `contents`, the caller's site.
  pub fn check_turn_with<R: Repository + ?Sized, C: Contents>(
    &mut self,
    (repository, contents): (&R, &C),
    admission: &mut Admission,
    quantum: Quantum<'_>,
  ) -> Result<bool, Refusal> {
    let checking = match &mut self.state {
      State::Checking(checking) => checking,
      State::Checked(_) => return Ok(true),
      _ => return Ok(false),
    };
    let turned = checking.turn((repository, contents), admission, quantum);
    let done = match turned {
      Ok(done) => done,
      Err(refusal) => {
        self.state = State::Done;
        return Err(refusal);
      }
    };
    if !done {
      return Ok(false);
    }
    let State::Checking(checking) = core::mem::replace(&mut self.state, State::Done) else {
      return Ok(false);
    };
    self.walk_counters = checking.walk_counters();
    let checked = checking.checked((repository, contents), &self.hidden, admission)?;
    self.state = State::Checked(checked);
    Ok(true)
  }
}

/// Updates `(refused, refused_at)` with `(offset, id, finding)` strictly when `offset` is earlier
/// than any previously recorded `fsck` refusal (deterministic minimum-offset precedence).
fn record_fsck_at(
  refused: &mut Option<(ObjectId, crate::objects::FsckId)>,
  refused_at: &mut Option<u64>,
  offset: u64,
  id: ObjectId,
  finding: crate::objects::FsckId,
) {
  if refused_at.is_none_or(|prev| offset < prev) {
    *refused = Some((id, finding));
    *refused_at = Some(offset);
  }
}

/// Mutable session `fsck` accumulator updated during deferred and parallel delta-tree settlement.
struct DeferredFsck<'a> {
  refused: &'a mut Option<(ObjectId, crate::objects::FsckId)>,
  refused_at: &'a mut Option<u64>,
  special: &'a mut Vec<(u64, super::fsck::SpecialBlob)>,
}

/// Settles one worker-verified object into `reader` and the session's `fsck` state, releasing
/// `item.hold` and returning the typed [`unpack::Refusal`] if verification failed or
/// [`unpack::Reader::settle_named`] refused settlement.
fn settle_one_verified<R: Repository + ?Sized>(
  reader: &mut unpack::Reader<'static, NoIndex>,
  repository: &R,
  fsck: &mut DeferredFsck<'_>,
  item: VerifiedObject,
  admission: &mut Admission,
) -> Result<SettledObject, unpack::Refusal> {
  let body = match item.outcome {
    Ok(body) => body,
    Err(refusal) => {
      admission.release(item.hold);
      return Err(refusal);
    }
  };
  let settled_chain = match reader.settle_named(item.at, body.id) {
    Ok(chain) => chain,
    Err(refusal) => {
      admission.release(item.hold);
      return Err(refusal);
    }
  };
  if item.kind != crate::object_name::Kind::Blob
    && (body.fsck_refusal.is_some() || !body.special.is_empty())
    && !repository.holds(&body.id)
  {
    if let Some(finding) = body.fsck_refusal {
      record_fsck_at(fsck.refused, fsck.refused_at, item.offset, body.id, finding);
    } else if fsck.refused.is_none() {
      fsck
        .special
        .extend(body.special.into_iter().map(|blob| (item.offset, blob)));
    }
  }
  Ok(SettledObject {
    placed: crate::store::PrecomputedPlaced {
      offset: item.offset,
      kind: item.kind,
      id: body.id,
      identity: body.content_id,
      len: body.content_len,
      depth: item.depth,
      raw_len: item.stored,
      crc: item.crc,
      base: settled_chain.map(|(resolved, _)| resolved.base),
      base_offset: settled_chain.and_then(|(_, base_offset)| base_offset),
      meta: body.meta,
    },
    content: body.content,
    hold: item.hold,
  })
}

/// Settles one parallel [`VerifiedDeltaItem`] into `reader` and session `fsck` state.
fn settle_one_delta_item<R: Repository + ?Sized>(
  reader: &mut unpack::Reader<'static, NoIndex>,
  repository: &R,
  fsck: &mut DeferredFsck<'_>,
  item: VerifiedDeltaItem,
  admission: &mut Admission,
) -> Result<SettledObject, (u64, unpack::Refusal)> {
  let body = item.outcome.map_err(|r| (item.offset, r))?;
  let chain = unpack::Chain {
    base: item.base_id,
    depth: item.depth,
  };
  reader
    .settle_delta_node(item.at, item.kind, body.id, chain)
    .map_err(|r| (item.offset, r))?;
  if item.kind != crate::object_name::Kind::Blob
    && (body.fsck_refusal.is_some() || !body.special.is_empty())
    && !repository.holds(&body.id)
  {
    if let Some(finding) = body.fsck_refusal {
      record_fsck_at(fsck.refused, fsck.refused_at, item.offset, body.id, finding);
    } else if fsck.refused.is_none() {
      fsck
        .special
        .extend(body.special.into_iter().map(|blob| (item.offset, blob)));
    }
  }
  let hold = admission
    .hold(0)
    .map_err(|past| (item.offset, unpack::Refusal::PastAdmission(past)))?;
  Ok(SettledObject {
    placed: crate::store::PrecomputedPlaced {
      offset: item.offset,
      kind: item.kind,
      id: body.id,
      identity: body.content_id,
      len: body.content_len,
      depth: item.depth,
      raw_len: item.stored,
      crc: item.crc,
      base: Some(item.base_id),
      base_offset: item.base_offset,
      meta: body.meta,
    },
    content: body.content,
    hold,
  })
}

/// Thin adapter viewing a [`Repository`] as an [`unpack::Outside`] source for thin-pack extraction.
struct RepoOutside<'r, R: ?Sized>(&'r R);

impl<R: Repository + ?Sized> unpack::Outside for RepoOutside<'_, R> {
  fn object(&self, id: &ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self.0.object(id)
  }

  fn away(&self) -> Option<u64> {
    self.0.away()
  }
}

/// The caller's site as the session reads a pack into it, every object checked as git checks a push
/// as it is kept (A-719 part 3; `super::fsck`), the first refused noted and any special dotfiles
/// referenced by trees recorded to check once the pack is unpacked.
struct Fscking<'f, S: ?Sized> {
  /// The caller's site.
  site: &'f mut S,
  /// The hash the pack's objects are in.
  format: crate::object_name::ObjectFormat,
  /// The first object refused, if any.
  refused: &'f mut Option<(ObjectId, crate::objects::FsckId)>,
  /// Pack byte offset of `refused` so mixed serial and parallel settlement preserve deterministic
  /// minimum-offset `fsck` refusal precedence.
  refused_at: &'f mut Option<u64>,
  /// Any `.gitmodules` and `.gitattributes` entries referenced by pushed trees.
  special: &'f mut Vec<super::fsck::SpecialBlob>,
}

impl<S: Repository + ?Sized> Repository for Fscking<'_, S> {
  fn object(&self, id: &ObjectId) -> Option<(crate::object_name::Kind, &[u8])> {
    self.site.object(id)
  }

  fn holds(&self, id: &ObjectId) -> bool {
    self.site.holds(id)
  }

  fn kind(&self, id: &ObjectId) -> Option<crate::object_name::Kind> {
    self.site.kind(id)
  }

  fn away(&self) -> Option<u64> {
    self.site.away()
  }
}

impl<S: Contents + Repository + ?Sized> Contents for Fscking<'_, S> {
  fn content(&self, at: usize, id: &ObjectId) -> Option<std::borrow::Cow<'_, [u8]>> {
    self.site.content(at, id)
  }

  fn content_away(&self) -> Option<u64> {
    self.site.content_away()
  }

  fn pushed_meta(&self, at: usize, id: &ObjectId) -> Option<unpack::PushedMeta<'_>> {
    self.site.pushed_meta(at, id)
  }
}

impl<S: Keep + Repository + ?Sized> Keep for Fscking<'_, S> {
  fn keep(
    &mut self,
    at: usize,
    object: unpack::ObjectRef<'_>,
    hold: crate::Hold,
    admission: &mut Admission,
  ) -> Result<(), unpack::Refusal> {
    if self.refused_at.is_none_or(|prev| object.offset < prev)
      && object.kind != crate::object_name::Kind::Blob
      && !self.site.holds(&object.id)
      && let Some(finding) =
        super::fsck::check_object(object.kind, object.content, self.format, self.special)
    {
      record_fsck_at(
        self.refused,
        self.refused_at,
        object.offset,
        object.id,
        finding,
      );
    }
    self.site.keep(at, object, hold, admission)
  }

  fn release(&mut self, hold: crate::Hold, admission: &mut Admission) {
    self.site.release(hold, admission);
  }
}
