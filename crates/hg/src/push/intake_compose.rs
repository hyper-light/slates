//! Parallel prefix-chain delta composition for Mercurial manifest and file-revision batches
//! (`W12-A1b` / Card W13-8; §4.17.3, R2, R3, R4, R8).
//!
//! Eliminates duplicate serial `delta::apply_into` on the owner shard across all 57k+ manifests
//! and 84k+ large-file revisions:
//! 1. **Scan (O(N) header-only, zero `delta::apply_into`):** validates eligibility and exact
//!    unpacked lengths with `delta::patched_len`, partitioning the batch into linear sub-chains
//!    aligned to branch switches and intra-batch base dependencies.
//! 2. **Compose (parallel on `BulkPool`, inline when 0 workers per R8):** collapses each
//!    sub-chain's `K` raw deltas into one composite anchor delta via [`compose::compose_owned_chain`].
//! 3. **Materialize (O(subchains) anchor applies):** applies only the `~17..34` composite anchor
//!    deltas sequentially, keeping exact `manifest_chain` tracking across branch switches (zero
//!    spurious full-text retention) and producing self-contained [`ManifestChainWork`] or
//!    [`FileRevChainWork`] sub-chains so workers run `delta::apply_into` + SHA-1DC + BLAKE3 once.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use slates_vcs::ContentStore;

use super::super::super::compose;
use super::super::super::verify::{LogOf, Unverified};
use super::super::{Intake, Refused, Stage, audit};
use super::bulk::{
  ChainAnchor, InitialManifestPrep, ManifestChainSpec, ManifestChainWork, SUBCHAINS_PER_WORKER,
  advance_prep_chain, manifest_chain_box_overhead, manifest_chain_spec_overhead,
};
use super::{
  BatchWork, FileRevDone, LinearBatchCursor, MIN_BATCH_ITEMS, NextBatchCursor, OpenLogScope,
  RevMeta, make_linear_cursor, rev_meta, split_and_hash_file, whole_place,
};
use crate::framing::Source;
use crate::index::Log;
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, delta, node};

/// Derived: fraction denominator (`2`, half of `max_bytes`) reserved for sub-chain opening anchors
/// so anchor memory stays bounded while deltas and resets fill large multi-table `SortedRunBuilder`
/// batches (R3).
const ANCHOR_BUDGET_DIVISOR: u64 = 2;

/// Pure stateless delta-composition task executed in parallel on `BulkPool` (or inline per R8).
pub struct ComposeTask {
  /// Target sub-chain index inside the owning [`ChainComposePlan`].
  index: usize,
  /// Raw deltas to collapse into one composite anchor delta.
  deltas: Vec<Vec<u8>>,
  /// Admission ceiling bounding composite delta allocation.
  room_left: u64,
}

/// Output of one [`ComposeTask`].
pub struct ComposeDone {
  /// Target sub-chain index matching [`ComposeTask::index`].
  index: usize,
  /// Composed anchor delta or typed [`delta::Refusal`] (which cleanly falls back to serial).
  composed: Result<Vec<u8>, delta::Refusal>,
}

/// Pure worker function collapsing one sub-chain's raw deltas via [`compose::compose_owned_chain`].
pub fn run_compose_task(task: ComposeTask) -> ComposeDone {
  let mut room = Admission::new(task.room_left);
  let composed = compose::compose_owned_chain(&task.deltas, &mut room);
  ComposeDone {
    index: task.index,
    composed,
  }
}

/// Two-phase batch preparation output: either already ready (`Ready`: changelogs or file groups)
/// or a delta-chain plan whose sub-chain anchor deltas compose in parallel before anchor
/// materialization (`Compose`: manifests or large-file revision streams).
pub enum PreparedBatch {
  /// Ready-to-dispatch batch work items and continuation cursor.
  Ready(Vec<BatchWork>, Option<NextBatchCursor>),
  /// Delta-chain plan requiring parallel sub-chain composition before anchor materialization.
  Compose(Box<ChainComposePlan>),
}

/// Parallel-composed batch plan for either manifests or single-file revision streams.
pub enum ChainComposePlan {
  /// Manifest sub-chain batch plan.
  Manifest(Box<ManifestComposePlan>),
  /// Single-file revision sub-chain batch plan.
  FileRev(Box<FileRevComposePlan>),
}

impl ChainComposePlan {
  /// Extracts all sub-chain composition tasks (`deltas.len() >= 2`) to execute in parallel on
  /// `BulkPool` (or inline when `workers == 0`, R8).
  pub fn take_compose_tasks(&self) -> Vec<ComposeTask> {
    match self {
      Self::Manifest(plan) => plan.compose_tasks(),
      Self::FileRev(plan) => plan.compose_tasks(),
    }
  }

  /// Applies the composed sub-chain anchor deltas and emits self-contained [`BatchWork`] sub-chains
  /// plus the deterministic [`NextBatchCursor`].
  pub fn finish(self, done: Vec<ComposeDone>) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    match self {
      Self::Manifest(plan) => plan.materialize(done),
      Self::FileRev(plan) => plan.materialize(done),
    }
  }

  /// Runs all composition tasks inline (R8 single-shard/synchronous path) and materializes work.
  pub fn finish_inline(self) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let done: Vec<ComposeDone> = self
      .take_compose_tasks()
      .into_iter()
      .map(run_compose_task)
      .collect();
    self.finish(done)
  }
}

// =================================================================================================
// FileRev sub-chain work & worker execution
// =================================================================================================

/// One revision specification inside a [`FileRevChainWork`] sub-chain.
pub(super) struct FileRevChainSpec {
  pub(super) at: usize,
  pub(super) is_last_in_group: bool,
  pub(super) meta: RevMeta,
  pub(super) place: Range<u64>,
  pub(super) delta: Vec<u8>,
  pub(super) base_identity: Option<[u8; 32]>,
  pub(super) based_later: bool,
  pub(super) last_on_base: bool,
  pub(super) keep_text: bool,
  pub(super) base_rebuilt: bool,
  pub(super) room_left: u64,
}

/// Self-contained anchor-based single-file revision sub-chain verified on a worker thread or
/// remote shard, eliminating owner-shard serial `delta::apply` and per-revision path clones.
pub struct FileRevChainWork {
  file_idx: usize,
  path: Vec<u8>,
  anchor: Option<(Node, Vec<u8>)>,
  first_base: Option<(Node, Vec<u8>)>,
  specs: Vec<FileRevChainSpec>,
  window: usize,
  total_weight: u64,
}

impl FileRevChainWork {
  /// Estimated byte cost across all revisions in this sub-chain for LPT load balancing.
  pub(super) fn weight(&self) -> u64 {
    self.total_weight.max(1)
  }

  /// Number of file revisions bundled into this sub-chain.
  #[cfg(test)]
  pub(in crate::push::intake) fn len(&self) -> usize {
    self.specs.len()
  }
}

/// Verified output of one [`FileRevChainWork`] sub-chain, stopping cleanly at the first refusal.
pub struct FileRevChainDone {
  pub(super) items: Vec<FileRevDone>,
  pub(super) fault: Option<Refused>,
}

/// Resolves the opening sub-chain base slice (`idx == 0`) against `first_base` or `anchor`.
fn resolve_opening_base<'a>(
  base: Node,
  first_base: Option<&'a (Node, Vec<u8>)>,
  anchor: Option<&'a (Node, Vec<u8>)>,
) -> Option<&'a [u8]> {
  if base == NULL_NODE {
    return Some(&[]);
  }
  if let Some((node, bytes)) = first_base
    && *node == base
  {
    return Some(bytes.as_slice());
  }
  anchor
    .filter(|(node, _)| *node == base)
    .map(|(_, bytes)| bytes.as_slice())
}

/// Reconstructs the next revision's text inside [`verify_filerev_chain`], consuming any lookahead
/// prefetched result from the preceding step or applying against the sub-chain opening anchor
/// (which is dropped immediately after `delta::apply` finishes).
fn next_filerev_chain_text(
  spec: &FileRevChainSpec,
  prefetched: &mut Option<(Node, Result<Vec<u8>, delta::Refusal>)>,
  opening_first_base: &mut Option<(Node, Vec<u8>)>,
  opening_anchor: &mut Option<(Node, Vec<u8>)>,
  path: &[u8],
) -> Result<Vec<u8>, Refused> {
  let applied = if let Some((expected_base, res)) = prefetched.take() {
    if spec.meta.base == expected_base {
      Some(res)
    } else if spec.meta.base == NULL_NODE {
      let mut room = Admission::new(spec.room_left);
      Some(delta::apply(&[], &spec.delta, &mut room))
    } else {
      None
    }
  } else {
    let base_owned = opening_first_base.take();
    let anchor_owned = opening_anchor.take();
    resolve_opening_base(spec.meta.base, base_owned.as_ref(), anchor_owned.as_ref()).map(|slice| {
      let mut room = Admission::new(spec.room_left);
      delta::apply(slice, &spec.delta, &mut room)
    })
  };
  let Some(applied) = applied else {
    return Err(
      Unverified::UnknownDeltaBase {
        log: LogOf::File(path.to_vec()),
        node: spec.meta.node,
        base: spec.meta.base,
      }
      .into(),
    );
  };
  applied.map_err(|fault| {
    Unverified::Delta {
      log: LogOf::File(path.to_vec()),
      node: spec.meta.node,
      fault,
    }
    .into()
  })
}

/// Verifies one [`FileRevChainWork`] sub-chain in exact revision order on a worker thread with
/// zero intermediate text clones: validates `node::check` and `filerev::split`, applies the next
/// linear delta while borrowing `&text`, then moves `text` directly into `split_and_hash_file`
/// (metadata-free revisions store `kept_text = None` because `stage_file_rev` recovers owned
/// bytes from `hashed_bytes.into_bytes()` with zero copy).
pub(super) fn verify_filerev_chain(work: FileRevChainWork) -> FileRevChainDone {
  let mut items = Vec::with_capacity(work.specs.len());
  let mut opening_anchor = work.anchor;
  let mut opening_first_base = work.first_base;
  let mut prefetched: Option<(Node, Result<Vec<u8>, delta::Refusal>)> = None;
  let mut specs = work.specs.into_iter().peekable();
  while let Some(mut spec) = specs.next() {
    let text = match next_filerev_chain_text(
      &spec,
      &mut prefetched,
      &mut opening_first_base,
      &mut opening_anchor,
      &work.path,
    ) {
      Ok(text) => text,
      Err(fault) => {
        return FileRevChainDone {
          items,
          fault: Some(fault),
        };
      }
    };
    drop(core::mem::take(&mut spec.delta));
    let has_metadata = match validate_filerev_text(&work.path, spec.meta, &text) {
      Ok(has_metadata) => has_metadata,
      Err(fault) => {
        return FileRevChainDone {
          items,
          fault: Some(fault),
        };
      }
    };
    if let Some(next_spec) = specs.peek()
      && next_spec.meta.base == spec.meta.node
    {
      let mut next_room = Admission::new(next_spec.room_left);
      prefetched = Some((
        spec.meta.node,
        delta::apply(&text, &next_spec.delta, &mut next_room),
      ));
    }
    match finish_filerev_chain_item(
      (work.file_idx, &work.path, work.window),
      spec,
      text,
      has_metadata,
    ) {
      Ok(done) => items.push(done),
      Err(fault) => {
        return FileRevChainDone {
          items,
          fault: Some(fault),
        };
      }
    }
  }
  FileRevChainDone { items, fault: None }
}

/// Runs SHA-1DC node validation and `filerev::split` header validation on `text`, returning
/// whether a `\x01\n` metadata block is present.
fn validate_filerev_text(path: &[u8], meta: RevMeta, text: &[u8]) -> Result<bool, Refused> {
  node::check(&meta.node, &meta.p1, &meta.p2, text).map_err(|fault| Unverified::Node {
    log: LogOf::File(path.to_vec()),
    node: meta.node,
    fault,
  })?;
  let split = crate::filerev::split(text).map_err(|fault| Unverified::FileRevision {
    path: path.to_vec(),
    node: meta.node,
    fault,
  })?;
  Ok(split.metadata.is_some())
}

/// Splits and hashes one already-validated file revision text inside [`verify_filerev_chain`] with
/// zero `text.clone()` (metadata-free revisions move `text` straight into `PrehashedBytes` and
/// leave `kept_text = None` for zero-copy recovery via `hashed_bytes.into_bytes()` in
/// `stage_file_rev`).
fn finish_filerev_chain_item(
  (file_idx, path, window): (usize, &[u8], usize),
  spec: FileRevChainSpec,
  text: Vec<u8>,
  has_metadata: bool,
) -> Result<FileRevDone, Refused> {
  let text_len = text.len();
  let split = split_and_hash_file(
    path,
    spec.meta,
    text,
    (spec.keep_text && has_metadata, false, window),
  )?;
  Ok(FileRevDone {
    file_idx,
    at: spec.at,
    is_last_in_group: spec.is_last_in_group,
    path: path.to_vec(),
    meta: spec.meta,
    place: spec.place,
    text_len,
    text_identity: split.text_identity,
    keep_text: spec.keep_text,
    kept_text: split.kept_text,
    base_identity: spec.base_identity,
    stored_p1: split.stored_p1,
    stored_p2: split.stored_p2,
    hashed_bytes: split.hashed_bytes,
    hashed_block: split.hashed_block,
    based_later: spec.based_later,
    last_on_base: spec.last_on_base,
    base_rebuilt: spec.base_rebuilt,
  })
}

// =================================================================================================
// Shared sub-chain partition & anchor helper structures
// =================================================================================================

/// Pre-resolved external base (outside the current batch) captured during O(N) header scanning.
struct ExternalBase {
  bytes: Vec<u8>,
  identity: Option<[u8; 32]>,
  rebuilt: bool,
}

/// One scanned manifest revision header + raw delta (prior to anchor materialization).
struct ScannedManifest {
  spec: ManifestChainSpec,
  text_len: u64,
  is_branch_switch: bool,
}

/// One partitioned linear sub-chain of scanned manifests.
struct RawManifestSubchain {
  specs: Vec<ScannedManifest>,
  is_branch_switch: bool,
  end_needed: bool,
  room_left: u64,
}

/// Scanned manifest batch plan ready for parallel sub-chain delta composition and anchor
/// materialization.
pub struct ManifestComposePlan {
  start: usize,
  log_len: usize,
  window: usize,
  max_bytes: u64,
  max_per_chunk: usize,
  initial_prev: Option<(Node, Vec<u8>)>,
  initial_chain: Option<u64>,
  external_bases: HashMap<Node, ExternalBase>,
  subchains: Vec<RawManifestSubchain>,
  all_seen: Vec<Node>,
  intra_bases: HashSet<Node>,
}

/// Derived: per-item heap overhead for one `FileRevChainSpec` / `FileRevDone` pair.
fn filerev_chain_spec_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<FileRevChainSpec>().saturating_add(core::mem::size_of::<FileRevDone>()),
  )
}

/// Derived: per-sub-chain container overhead for [`FileRevChainWork`].
fn filerev_chain_box_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<FileRevChainWork>())
      .saturating_add(core::mem::size_of::<FileRevChainDone>()),
  )
}

/// Resolves the opening base byte slice for a sub-chain during Phase 3 anchor materialization.
fn resolve_plan_base<'a>(
  base: Node,
  prev: Option<&'a (Node, Vec<u8>)>,
  batch_anchors: &'a HashMap<Node, Vec<u8>>,
  external: &'a HashMap<Node, ExternalBase>,
) -> Option<&'a [u8]> {
  if base == NULL_NODE {
    return Some(&[]);
  }
  if let Some((node, text)) = prev
    && *node == base
  {
    return Some(text.as_slice());
  }
  if let Some(text) = batch_anchors.get(&base) {
    return Some(text.as_slice());
  }
  external.get(&base).map(|ext| ext.bytes.as_slice())
}

/// Computes target sub-chain count balancing worker saturation against anchor memory
/// (`max_bytes / ANCHOR_BUDGET_DIVISOR`).
fn target_subchain_count(
  rev_count: usize,
  workers: usize,
  max_text_len: u64,
  max_bytes: u64,
) -> usize {
  let desired = workers
    .max(1)
    .saturating_mul(SUBCHAINS_PER_WORKER)
    .min(rev_count)
    .max(1);
  if max_text_len == 0 {
    return desired;
  }
  let anchor_budget = max_bytes
    .checked_div(ANCHOR_BUDGET_DIVISOR)
    .unwrap_or(max_bytes)
    .max(max_text_len);
  let by_budget = usize::try_from(anchor_budget.checked_div(max_text_len).unwrap_or(1))
    .unwrap_or(desired)
    .max(1);
  desired.min(by_budget).max(1)
}

/// Collects compose tasks for a slice of manifest sub-chains (only sub-chains whose end text is
/// needed and that have `>= 2` linear deltas to collapse).
impl ManifestComposePlan {
  fn compose_tasks(&self) -> Vec<ComposeTask> {
    let mut tasks = Vec::new();
    for (index, sub) in self.subchains.iter().enumerate() {
      if !sub.end_needed {
        continue;
      }
      let first_is_null = sub
        .specs
        .first()
        .is_some_and(|s| s.spec.meta.base == NULL_NODE);
      let has_prev = index > 0 || self.initial_prev.is_some();
      let start_idx = usize::from(sub.is_branch_switch || (first_is_null && has_prev));
      let slice = sub.specs.get(start_idx..).unwrap_or(&[]);
      if slice.len() >= 2 {
        let deltas = slice.iter().map(|s| s.spec.delta.clone()).collect();
        tasks.push(ComposeTask {
          index,
          deltas,
          room_left: sub.room_left,
        });
      }
    }
    tasks
  }

  /// Materializes opening anchors for each linear run using pre-composed anchor deltas and packs
  /// consecutive runs into `~target_chains` self-contained [`ManifestChainWork`] worker chunks.
  fn materialize(
    self,
    done: Vec<ComposeDone>,
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let mut composed_by_idx: HashMap<usize, Result<Vec<u8>, delta::Refusal>> =
      HashMap::with_capacity(done.len());
    for item in done {
      composed_by_idx.insert(item.index, item.composed);
    }
    let mut state = ManifestMatState::new(self.initial_prev, self.initial_chain);
    let mut chunk = ManifestChunkAcc::new(state.cur_chain);
    let mut works: Vec<ManifestChainWork> = Vec::new();
    let mut applied_revs: usize = 0;
    let mut applied_seen: Vec<Node> = Vec::with_capacity(self.all_seen.len());
    for (idx, sub) in self.subchains.into_iter().enumerate() {
      let composed = composed_by_idx.remove(&idx);
      if append_manifest_subchain(
        &mut chunk,
        sub,
        composed,
        &mut state,
        (&self.external_bases, &self.intra_bases),
        self.max_bytes,
      )
      .is_none()
      {
        break;
      }
      if chunk.specs.len() >= self.max_per_chunk {
        flush_manifest_chunk(
          &mut chunk,
          &mut works,
          &mut applied_revs,
          &mut applied_seen,
          self.window,
          state.cur_chain,
        );
      }
    }
    if !chunk.specs.is_empty() {
      flush_manifest_chunk(
        &mut chunk,
        &mut works,
        &mut applied_revs,
        &mut applied_seen,
        self.window,
        state.cur_chain,
      );
    }
    if applied_revs < MIN_BATCH_ITEMS {
      return None;
    }
    if let Some(last_work) = works.last_mut() {
      last_work.mark_last_keep_text();
    }
    let next_at = self.start.saturating_add(applied_revs);
    let mut seen_map = BTreeMap::new();
    for (i, node) in applied_seen.into_iter().enumerate() {
      seen_map.insert(node, i);
    }
    if let Some((last_node, _)) = &state.prev {
      state.cursor_bases.remove(last_node);
    }
    let next_cursor = make_linear_cursor(
      next_at,
      self.log_len,
      state.prev,
      state.cursor_bases,
      &seen_map,
    )
    .map(|mut cursor| {
      cursor.ending_chain = state.cur_chain;
      NextBatchCursor::Manifests(cursor)
    });
    let batch = works
      .into_iter()
      .map(|w| BatchWork::Manifest(Box::new(w)))
      .collect();
    Some((batch, next_cursor))
  }
}

/// Accumulates consecutive materialized linear manifest runs into one worker [`ManifestChainWork`]
/// chunk so intra-chunk branch switches reuse local worker memory instead of duplicating opening
/// anchors per switch.
struct ManifestChunkAcc {
  anchor: Option<ChainAnchor>,
  chunk_bases: HashMap<Node, Vec<u8>>,
  chunk_defined: HashMap<Node, usize>,
  last_base_user: HashMap<Node, usize>,
  specs: Vec<ManifestChainSpec>,
  starting_chain: Option<u64>,
  weight: u64,
}

impl ManifestChunkAcc {
  fn new(starting_chain: Option<u64>) -> Self {
    Self {
      anchor: None,
      chunk_bases: HashMap::new(),
      chunk_defined: HashMap::new(),
      last_base_user: HashMap::new(),
      specs: Vec::new(),
      starting_chain,
      weight: 0,
    }
  }

  /// Sets the chunk's opening predecessor anchor (node-only when `node_only` is true so branch
  /// switches with a pre-encoded delta skip cloning the preceding full manifest).
  fn set_opening_anchor(&mut self, prev: Option<&(Node, Vec<u8>)>, node_only: bool) {
    self.anchor = prev.map(|(node, bytes)| {
      if node_only {
        ChainAnchor::NodeOnly(*node)
      } else {
        ChainAnchor::Full(*node, bytes.clone())
      }
    });
  }

  /// Ensures `base` for the next pushed spec (at `spec_idx = self.specs.len()`) is reachable on
  /// the worker either via `prev`, intra-chunk retention, or `chunk_bases`.
  fn ensure_first_base(
    &mut self,
    base: Node,
    prev_before: Option<Node>,
    chunk_was_empty: bool,
    state: &ManifestMatState,
    external_bases: &HashMap<Node, ExternalBase>,
  ) -> Option<()> {
    if base == NULL_NODE {
      return Some(());
    }
    if chunk_was_empty && prev_before == Some(base) {
      return Some(());
    }
    if !chunk_was_empty && self.specs.last().is_some_and(|s| s.meta.node == base) {
      return Some(());
    }
    let user_idx = self.specs.len();
    if let Some(&def_idx) = self.chunk_defined.get(&base) {
      if let Some(def_spec) = self.specs.get_mut(def_idx) {
        def_spec.retain_in_chunk = true;
      }
      self.last_base_user.insert(base, user_idx);
      return Some(());
    }
    if let std::collections::hash_map::Entry::Vacant(slot) = self.chunk_bases.entry(base) {
      let bytes = resolve_plan_base(
        base,
        state.prev.as_ref(),
        &state.batch_anchors,
        external_bases,
      )?;
      slot.insert(bytes.to_vec());
    }
    self.last_base_user.insert(base, user_idx);
    Some(())
  }

  /// Finalizes `drop_base_after` markers and builds one self-contained [`ManifestChainWork`].
  fn finish(mut self, window: usize) -> ManifestChainWork {
    for &user_idx in self.last_base_user.values() {
      if let Some(spec) = self.specs.get_mut(user_idx) {
        spec.drop_base_after = true;
      }
    }
    ManifestChainWork::from_composed(
      self.anchor,
      self.chunk_bases,
      self.specs,
      self.starting_chain,
      window,
      self.weight,
    )
  }
}

/// Seals the active [`ManifestChunkAcc`] into `works` and resets it for the next worker chunk.
fn flush_manifest_chunk(
  chunk: &mut ManifestChunkAcc,
  works: &mut Vec<ManifestChainWork>,
  applied_revs: &mut usize,
  applied_seen: &mut Vec<Node>,
  window: usize,
  next_chain: Option<u64>,
) {
  let sealed = core::mem::replace(chunk, ManifestChunkAcc::new(next_chain)).finish(window);
  *applied_revs = applied_revs.saturating_add(sealed.spec_len());
  for node in sealed.spec_nodes() {
    applied_seen.push(node);
  }
  works.push(sealed);
}

/// Mutable state threaded sequentially across the linear manifest run anchor applies.
struct ManifestMatState {
  prev: Option<(Node, Vec<u8>)>,
  cur_chain: Option<u64>,
  batch_anchors: HashMap<Node, Vec<u8>>,
  cursor_bases: BTreeMap<Node, Vec<u8>>,
  cursor_bases_bytes: u64,
  scratch: Vec<u8>,
}

impl ManifestMatState {
  fn new(prev: Option<(Node, Vec<u8>)>, cur_chain: Option<u64>) -> Self {
    Self {
      prev,
      cur_chain,
      batch_anchors: HashMap::new(),
      cursor_bases: BTreeMap::new(),
      cursor_bases_bytes: 0,
      scratch: Vec::new(),
    }
  }

  /// Stores `node`'s anchor text in `batch_anchors` (when referenced later inside this batch) and
  /// `cursor_bases` (only when `keep_after_batch` is true and within `max_bytes`).
  fn record_end_anchor(
    &mut self,
    node: Node,
    keep_after_batch: bool,
    intra_bases: &HashSet<Node>,
    max_bytes: u64,
  ) {
    let Some((_, text)) = &self.prev else {
      return;
    };
    if intra_bases.contains(&node) {
      self.batch_anchors.insert(node, text.clone());
    }
    let text_u64 = to_u64(text.len());
    if keep_after_batch && self.cursor_bases_bytes.saturating_add(text_u64) <= max_bytes {
      self.cursor_bases_bytes = self.cursor_bases_bytes.saturating_add(text_u64);
      self.cursor_bases.insert(node, text.clone());
    }
  }
}

/// Applies one linear manifest run's composite anchor delta (and pre-encodes any branch-switch
/// `encode_lines` delta, so `cur_chain` is the rows' own wherever each linear delta is of whole lines;
/// a worker that finds one which is not says so, `ManifestChainDone::chain_diverged`) and appends its
/// specs onto `chunk`.
fn append_manifest_subchain(
  chunk: &mut ManifestChunkAcc,
  sub: RawManifestSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  state: &mut ManifestMatState,
  (external_bases, intra_bases): (&HashMap<Node, ExternalBase>, &HashSet<Node>),
  max_bytes: u64,
) -> Option<()> {
  let first = sub.specs.first()?;
  let first_base_node = first.spec.meta.base;
  let prev_before = state.prev.as_ref().map(|(node, _)| *node);
  let needs_reencode = prev_before.is_some_and(|prev_node| prev_node != first_base_node);
  let first_base_owned = if sub.is_branch_switch {
    let base_bytes = resolve_plan_base(
      first_base_node,
      state.prev.as_ref(),
      &state.batch_anchors,
      external_bases,
    )?;
    Some((first_base_node, base_bytes.to_vec()))
  } else {
    None
  };
  let SubchainEnd {
    preencoded: preencoded_first_delta,
    end_text,
  } = compute_manifest_subchain_end(
    &sub,
    composed,
    state,
    (needs_reencode, first_base_owned.as_ref()),
    external_bases,
  )?;
  let chunk_was_empty = chunk.specs.is_empty();
  if chunk_was_empty {
    let node_only = needs_reencode && preencoded_first_delta.is_some();
    chunk.set_opening_anchor(state.prev.as_ref(), node_only);
  }
  chunk.ensure_first_base(
    first_base_node,
    prev_before,
    chunk_was_empty,
    state,
    external_bases,
  )?;
  let first_encoded_len = preencoded_first_delta
    .as_ref()
    .map(|bytes| to_u64(bytes.len()));
  let mut has_prev = state.prev.is_some();
  let mut preencoded_slot = preencoded_first_delta;
  let mut last_node = first.spec.meta.node;
  let mut last_keep_text = first.spec.keep_text;
  for (i, mut item) in sub.specs.into_iter().enumerate() {
    let matches_prev = i > 0 || !needs_reencode;
    let delta_len = if i == 0 && needs_reencode {
      first_encoded_len.unwrap_or(to_u64(item.spec.delta.len()))
    } else {
      to_u64(item.spec.delta.len())
    };
    let effective_matches = matches_prev || (i == 0 && first_encoded_len.is_some());
    state.cur_chain = advance_prep_chain(
      state.cur_chain,
      effective_matches,
      has_prev,
      delta_len,
      item.text_len,
    );
    has_prev = true;
    chunk.weight = chunk
      .weight
      .saturating_add(item.text_len)
      .saturating_add(to_u64(item.spec.delta.len()));
    if i == 0 {
      item.spec.preencoded_delta = preencoded_slot.take();
    }
    if item.spec.last_on_base {
      state.batch_anchors.remove(&item.spec.meta.base);
    }
    last_node = item.spec.meta.node;
    last_keep_text = item.spec.keep_text;
    let spec_idx = chunk.specs.len();
    chunk.chunk_defined.insert(last_node, spec_idx);
    chunk.specs.push(item.spec);
  }
  if let Some(end_bytes) = end_text {
    state.prev = Some((last_node, end_bytes));
    state.record_end_anchor(last_node, last_keep_text, intra_bases, max_bytes);
  }
  Some(())
}

/// Result of materializing one manifest sub-chain's opening branch-switch delta and end anchor.
struct SubchainEnd {
  preencoded: Option<Vec<u8>>,
  end_text: Option<Vec<u8>>,
}

/// Computes `preencoded` and `end_text` for one manifest sub-chain using at most 1–2
/// `delta::apply_into` calls (1 for linear sub-chains, 1–2 for branch-switch or mid-history
/// full-text sub-chains).
fn compute_manifest_subchain_end(
  sub: &RawManifestSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  state: &mut ManifestMatState,
  (needs_reencode, first_base_owned): (bool, Option<&(Node, Vec<u8>)>),
  external_bases: &HashMap<Node, ExternalBase>,
) -> Option<SubchainEnd> {
  let first = sub.specs.first()?;
  if needs_reencode {
    let first_base_bytes: &[u8] = match first_base_owned {
      Some((_, bytes)) => bytes.as_slice(),
      None if first.spec.meta.base == NULL_NODE => &[],
      None => return None,
    };
    let mut room = Admission::new(sub.room_left);
    let mut first_text = Vec::new();
    delta::apply_into(
      first_base_bytes,
      &first.spec.delta,
      &mut first_text,
      &mut room,
    )
    .ok()?;
    let preencoded = if let Some((_, prev_text)) = &state.prev {
      let mut encoded = Vec::new();
      delta::encode_lines(prev_text, &first_text, &mut encoded)
        .ok()
        .map(|()| encoded)
    } else {
      None
    };
    if !sub.end_needed {
      return Some(SubchainEnd {
        preencoded,
        end_text: None,
      });
    }
    if sub.specs.len() == 1 {
      return Some(SubchainEnd {
        preencoded,
        end_text: Some(first_text),
      });
    }
    let tail_delta = resolve_subchain_delta(&sub.specs, 1, composed)?;
    let mut tail_room = Admission::new(sub.room_left);
    state.scratch.clear();
    delta::apply_into(
      &first_text,
      tail_delta.as_ref(),
      &mut state.scratch,
      &mut tail_room,
    )
    .ok()?;
    return Some(SubchainEnd {
      preencoded,
      end_text: Some(core::mem::take(&mut state.scratch)),
    });
  }
  if !sub.end_needed {
    return Some(SubchainEnd {
      preencoded: None,
      end_text: None,
    });
  }
  let base_slice = resolve_plan_base(
    first.spec.meta.base,
    state.prev.as_ref(),
    &state.batch_anchors,
    external_bases,
  )?;
  let composite = resolve_subchain_delta(&sub.specs, 0, composed)?;
  let mut room = Admission::new(sub.room_left);
  state.scratch.clear();
  delta::apply_into(
    base_slice,
    composite.as_ref(),
    &mut state.scratch,
    &mut room,
  )
  .ok()?;
  Some(SubchainEnd {
    preencoded: None,
    end_text: Some(core::mem::take(&mut state.scratch)),
  })
}

/// Resolves the composite delta for `specs[start_idx..]`: single raw delta when length 1, or the
/// pre-composed delta from `composed` when length >= 2.
fn resolve_subchain_delta<'a>(
  specs: &'a [ScannedManifest],
  start_idx: usize,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
) -> Option<std::borrow::Cow<'a, [u8]>> {
  let slice = specs.get(start_idx..)?;
  match slice {
    [] => Some(std::borrow::Cow::Borrowed(&[])),
    [one] => Some(std::borrow::Cow::Borrowed(one.spec.delta.as_slice())),
    _ => composed?.ok().map(std::borrow::Cow::Owned),
  }
}

// =================================================================================================
// Manifest O(N) header scanner -> ManifestComposePlan
// =================================================================================================

/// Running scan state while scanning manifest headers without calling `delta::apply_into`.
struct ManifestScanAcc {
  prev_node: Option<Node>,
  initial_prev_identity: Option<[u8; 32]>,
  initial_prev_rebuilt: bool,
  cur_len: u64,
  cur_chain_est: u64,
  max_text_len: u64,
  delta_and_reset_mem: u64,
  live_later_bases: HashMap<Node, (usize, u64)>,
  live_later_mem: u64,
  peak_live_later_mem: u64,
  external_bases_mem: u64,
  batch_seen: BTreeSet<Node>,
  batch_lens: HashMap<Node, u64>,
  intra_bases: HashSet<Node>,
  external_bases: HashMap<Node, ExternalBase>,
  scanned: Vec<ScannedManifest>,
  all_seen: Vec<Node>,
}

impl ManifestScanAcc {
  fn new(init: &InitialManifestPrep) -> Self {
    let (prev_node, cur_len) = match init.prev.as_ref() {
      Some((node, text)) => (Some(*node), to_u64(text.len())),
      None => (None, 0),
    };
    Self {
      prev_node,
      initial_prev_identity: init.prev_identity,
      initial_prev_rebuilt: init.prev_rebuilt,
      cur_len,
      cur_chain_est: init.chain.unwrap_or(0),
      max_text_len: cur_len,
      delta_and_reset_mem: 0,
      live_later_bases: HashMap::new(),
      live_later_mem: 0,
      peak_live_later_mem: 0,
      external_bases_mem: 0,
      batch_seen: BTreeSet::new(),
      batch_lens: HashMap::new(),
      intra_bases: HashSet::new(),
      external_bases: HashMap::new(),
      scanned: Vec::new(),
      all_seen: Vec::new(),
    }
  }

  /// Working-set memory estimate (bytes) across deltas, delta-chain resets, peak simultaneously
  /// live intra-batch bases, distinct external bases, and worker chunk anchors bounded by
  /// `target_subchain_count` (R3: no per-branch-switch full-text over-charging).
  fn projected_memory(
    &self,
    (added_delta_reset, next_peak_live, added_ext): (u64, u64, u64),
    next_max_text: u64,
    (workers, max_bytes): (usize, u64),
  ) -> u64 {
    let next_count = self.scanned.len().saturating_add(1);
    let chunks = target_subchain_count(next_count, workers, next_max_text, max_bytes);
    let anchor_mem =
      to_u64(chunks).saturating_mul(next_max_text.saturating_add(manifest_chain_box_overhead()));
    self
      .delta_and_reset_mem
      .saturating_add(added_delta_reset)
      .saturating_add(next_peak_live)
      .saturating_add(self.external_bases_mem)
      .saturating_add(added_ext)
      .saturating_add(anchor_mem)
  }

  /// Fixed non-anchor working-set bytes already accounted for in `self`.
  fn fixed_mem(&self) -> u64 {
    self
      .delta_and_reset_mem
      .saturating_add(self.peak_live_later_mem)
      .saturating_add(self.external_bases_mem)
  }
}

impl Intake {
  /// Scans manifest headers in O(N) using `delta::patched_len` only (zero `delta::apply_into` on
  /// shard 0!) and partitions them into a [`ManifestComposePlan`] ready for parallel `BulkPool`
  /// delta composition.
  pub(super) fn scan_manifest_plan<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (start, extra): (usize, Option<&LinearBatchCursor>),
    (max_bytes, max_item_bytes, max_items, workers): (u64, u64, usize, usize),
  ) -> Option<ManifestComposePlan> {
    let init = self.initial_manifest_prep_state(store, extra)?;
    let mut acc = ManifestScanAcc::new(&init);
    let mut at = start;
    while acc.scanned.len() < max_items {
      let step = self.try_scan_manifest_step(
        (payload, store, admission),
        extra,
        &mut acc,
        at,
        (max_bytes, max_item_bytes, workers),
      );
      if !step {
        break;
      }
      at = at.saturating_add(1);
    }
    if acc.scanned.len() < MIN_BATCH_ITEMS {
      return None;
    }
    let has_more = at < self.frame.0.manifests.len();
    let anchor_headroom = max_bytes.saturating_sub(acc.fixed_mem());
    let target_chains = target_subchain_count(
      acc.scanned.len(),
      workers,
      acc.max_text_len,
      anchor_headroom,
    );
    let max_per_chunk = acc.scanned.len().div_ceil(target_chains).max(1);
    let subchains = partition_manifest_subchains(
      acc.scanned,
      &acc.intra_bases,
      (target_chains, max_per_chunk, has_more),
    );
    Some(ManifestComposePlan {
      start,
      log_len: self.frame.0.manifests.len(),
      window: store.window(),
      max_bytes,
      max_per_chunk,
      initial_prev: init.prev,
      initial_chain: init.chain,
      external_bases: acc.external_bases,
      subchains,
      all_seen: acc.all_seen,
      intra_bases: acc.intra_bases,
    })
  }

  /// Scans one manifest revision header at `at` into `acc` using `delta::patched_len` only.
  fn try_scan_manifest_step<S: Source + ?Sized>(
    &self,
    (payload, store, admission): (&S, &ContentStore, &Admission),
    extra: Option<&LinearBatchCursor>,
    acc: &mut ManifestScanAcc,
    at: usize,
    (max_bytes, max_item_bytes, workers): (u64, u64, usize),
  ) -> bool {
    let Ok(Some((revision, place))) = self.frame.placed(payload, &self.frame.0.manifests, at)
    else {
      return false;
    };
    if !self.can_batch_manifest(&revision, &acc.batch_seen, extra, store) {
      return false;
    }
    let Some(resolved) = self.resolve_manifest_scan_base(&revision, acc, extra, store) else {
      return false;
    };
    let Ok(text_len) = delta::patched_len(resolved.base_len, revision.data) else {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    };
    if text_len > max_item_bytes || text_len > admission.left() {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    }
    let Some(place) = whole_place(revision.base, revision.data, place) else {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    };
    let based_later = self.frame.based_later(&self.frame.0.manifests, at);
    let last_on_base = self.frame.last_on_base(&self.frame.0.manifests, at);
    let delta_u64 = to_u64(revision.data.len());
    let next_chain_est = acc.cur_chain_est.saturating_add(delta_u64);
    let is_reset = acc.prev_node.is_none() || next_chain_est > text_len;
    let added_delta_reset = delta_u64
      .saturating_mul(2)
      .saturating_add(manifest_chain_spec_overhead())
      .saturating_add(if is_reset { text_len } else { 0 });
    let freed_later = if last_on_base {
      acc
        .live_later_bases
        .get(&revision.base)
        .map_or(0, |&(_, len)| len)
    } else {
      0
    };
    let next_live_mem = acc
      .live_later_mem
      .saturating_sub(freed_later)
      .saturating_add(if based_later { text_len } else { 0 });
    let next_peak_live = acc.peak_live_later_mem.max(next_live_mem);
    let next_max_text = acc.max_text_len.max(text_len);
    if !acc.scanned.is_empty()
      && acc.projected_memory(
        (added_delta_reset, next_peak_live, resolved.added_ext),
        next_max_text,
        (workers, max_bytes),
      ) > max_bytes
    {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    }
    if let Some(node) = resolved.intra_base {
      acc.intra_bases.insert(node);
    }
    if last_on_base
      && let Some((earlier_idx, earlier_len)) = acc.live_later_bases.remove(&revision.base)
    {
      if let Some(earlier) = acc.scanned.get_mut(earlier_idx) {
        earlier.spec.keep_text = false;
      }
      acc.live_later_mem = acc.live_later_mem.saturating_sub(earlier_len);
    }
    if based_later {
      let idx = acc.scanned.len();
      acc.live_later_bases.insert(revision.node, (idx, text_len));
      acc.live_later_mem = acc.live_later_mem.saturating_add(text_len);
      acc.peak_live_later_mem = acc.peak_live_later_mem.max(acc.live_later_mem);
    }
    acc.delta_and_reset_mem = acc.delta_and_reset_mem.saturating_add(added_delta_reset);
    acc.external_bases_mem = acc.external_bases_mem.saturating_add(resolved.added_ext);
    acc.max_text_len = next_max_text;
    acc.cur_chain_est = if is_reset { 0 } else { next_chain_est };
    acc.cur_len = text_len;
    acc.prev_node = Some(revision.node);
    acc.batch_seen.insert(revision.node);
    acc.batch_lens.insert(revision.node, text_len);
    acc.all_seen.push(revision.node);
    acc.scanned.push(ScannedManifest {
      spec: ManifestChainSpec {
        meta: rev_meta(&revision),
        place,
        delta: revision.data.to_vec(),
        preencoded_delta: None,
        is_full_text: revision.is_full_text(),
        base_identity: resolved.base_identity,
        based_later,
        last_on_base,
        base_rebuilt: resolved.base_rebuilt,
        keep_text: based_later,
        retain_in_chunk: false,
        drop_base_after: false,
        room_left: admission.left(),
      },
      text_len,
      is_branch_switch: resolved.is_branch_switch,
    });
    true
  }

  /// Resolves `revision.base` length and metadata during O(N) manifest header scan, capturing any
  /// external base once into `acc.external_bases`.
  fn resolve_manifest_scan_base(
    &self,
    revision: &crate::changegroup::Revision<'_>,
    acc: &mut ManifestScanAcc,
    extra: Option<&LinearBatchCursor>,
    store: &ContentStore,
  ) -> Option<ResolvedScanBase> {
    if revision.base == NULL_NODE {
      return Some(ResolvedScanBase::null());
    }
    if acc.prev_node == Some(revision.base) {
      let (base_identity, base_rebuilt) = if acc.batch_seen.is_empty() {
        (acc.initial_prev_identity, acc.initial_prev_rebuilt)
      } else {
        (None, false)
      };
      return Some(ResolvedScanBase {
        base_len: acc.cur_len,
        base_identity,
        base_rebuilt,
        is_branch_switch: false,
        intra_base: None,
        added_ext: 0,
        inserted_ext: false,
      });
    }
    if let Some(&len) = acc.batch_lens.get(&revision.base) {
      return Some(ResolvedScanBase {
        base_len: len,
        base_identity: None,
        base_rebuilt: false,
        is_branch_switch: true,
        intra_base: Some(revision.base),
        added_ext: 0,
        inserted_ext: false,
      });
    }
    if let Some(ext) = acc.external_bases.get(&revision.base) {
      return Some(ResolvedScanBase {
        base_len: to_u64(ext.bytes.len()),
        base_identity: ext.identity,
        base_rebuilt: ext.rebuilt,
        is_branch_switch: true,
        intra_base: None,
        added_ext: 0,
        inserted_ext: false,
      });
    }
    let ext = self.lookup_external_manifest_base(revision.base, extra, store)?;
    let len = to_u64(ext.bytes.len());
    let identity = ext.identity;
    let rebuilt = ext.rebuilt;
    acc.external_bases.insert(
      revision.base,
      ExternalBase {
        bytes: ext.bytes.into_owned(),
        identity,
        rebuilt,
      },
    );
    Some(ResolvedScanBase {
      base_len: len,
      base_identity: identity,
      base_rebuilt: rebuilt,
      is_branch_switch: true,
      intra_base: None,
      added_ext: len,
      inserted_ext: true,
    })
  }
}

/// Resolved delta-base metadata returned by [`Intake::resolve_manifest_scan_base`] and
/// [`Intake::resolve_filerev_scan_base`].
struct ResolvedScanBase {
  base_len: u64,
  base_identity: Option<[u8; 32]>,
  base_rebuilt: bool,
  is_branch_switch: bool,
  intra_base: Option<Node>,
  added_ext: u64,
  inserted_ext: bool,
}

impl ResolvedScanBase {
  fn null() -> Self {
    Self {
      base_len: 0,
      base_identity: None,
      base_rebuilt: false,
      is_branch_switch: false,
      intra_base: None,
      added_ext: 0,
      inserted_ext: false,
    }
  }
}

impl ManifestScanAcc {
  /// Removes a newly inserted external base if the candidate manifest step was rejected.
  fn rollback_new_external(&mut self, base: Node, inserted: bool) {
    if inserted {
      self.external_bases.remove(&base);
    }
  }
}

/// Partitions scanned manifests into strictly linear compose runs split before branch switches /
/// full texts, at worker chunk cadence, and after intra-batch or cross-batch retained base targets.
fn partition_manifest_subchains(
  scanned: Vec<ScannedManifest>,
  intra_bases: &HashSet<Node>,
  (target_chains, max_per_chunk, has_more): (usize, usize, bool),
) -> Vec<RawManifestSubchain> {
  let mut subchains: Vec<RawManifestSubchain> = Vec::with_capacity(target_chains);
  let mut cur: Vec<ScannedManifest> = Vec::new();
  for item in scanned {
    let force_new = !cur.is_empty()
      && (item.is_branch_switch || item.spec.meta.base == NULL_NODE || cur.len() >= max_per_chunk);
    if force_new {
      push_manifest_subchain(&mut subchains, core::mem::take(&mut cur));
    }
    let close_after =
      intra_bases.contains(&item.spec.meta.node) || (has_more && item.spec.keep_text);
    cur.push(item);
    if close_after {
      push_manifest_subchain(&mut subchains, core::mem::take(&mut cur));
    }
  }
  if !cur.is_empty() {
    push_manifest_subchain(&mut subchains, cur);
  }
  let total = subchains.len();
  for (idx, sub) in subchains.iter_mut().enumerate() {
    let last = sub.specs.last();
    let is_last_chain = idx.saturating_add(1) == total;
    let last_needed_for_later = last
      .is_some_and(|s| intra_bases.contains(&s.spec.meta.node) || (has_more && s.spec.keep_text));
    sub.end_needed = !is_last_chain || has_more || last_needed_for_later;
  }
  subchains
}

/// Wraps one non-empty vector of scanned manifests as a [`RawManifestSubchain`].
fn push_manifest_subchain(out: &mut Vec<RawManifestSubchain>, specs: Vec<ScannedManifest>) {
  let is_branch_switch = specs.first().is_some_and(|s| s.is_branch_switch);
  let room_left = specs.first().map_or(0, |s| s.spec.room_left);
  out.push(RawManifestSubchain {
    specs,
    is_branch_switch,
    end_needed: true,
    room_left,
  });
}

// =================================================================================================
// FileRev O(N) header scanner -> FileRevComposePlan
// =================================================================================================

/// One scanned file revision header + raw delta (prior to anchor materialization).
struct ScannedFileRev {
  spec: FileRevChainSpec,
  text_len: u64,
  is_branch_switch: bool,
}

/// One partitioned linear sub-chain of scanned single-file revisions.
struct RawFileRevSubchain {
  specs: Vec<ScannedFileRev>,
  is_branch_switch: bool,
  end_needed: bool,
  room_left: u64,
}

/// Scanned single-file revision batch plan ready for parallel sub-chain delta composition.
pub struct FileRevComposePlan {
  file_idx: usize,
  path: Vec<u8>,
  start_at: usize,
  total_file_revs: usize,
  files_len: usize,
  window: usize,
  max_bytes: u64,
  initial_prev: Option<(Node, Vec<u8>)>,
  external_bases: HashMap<Node, ExternalBase>,
  subchains: Vec<RawFileRevSubchain>,
  intra_bases: HashSet<Node>,
}

impl FileRevComposePlan {
  #[cfg(test)]
  pub(in crate::push::intake) fn has_external_base(&self, node: &Node) -> bool {
    self.external_bases.contains_key(node)
  }

  fn compose_tasks(&self) -> Vec<ComposeTask> {
    let mut tasks = Vec::new();
    for (index, sub) in self.subchains.iter().enumerate() {
      if !sub.end_needed {
        continue;
      }
      if sub.specs.len() >= 2 {
        let deltas = sub.specs.iter().map(|s| s.spec.delta.clone()).collect();
        tasks.push(ComposeTask {
          index,
          deltas,
          room_left: sub.room_left,
        });
      }
    }
    tasks
  }

  fn materialize(
    self,
    done: Vec<ComposeDone>,
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let mut composed_by_idx: HashMap<usize, Result<Vec<u8>, delta::Refusal>> =
      HashMap::with_capacity(done.len());
    for item in done {
      composed_by_idx.insert(item.index, item.composed);
    }
    let mut state = FileRevMatState::new(self.initial_prev);
    let mut works: Vec<FileRevChainWork> = Vec::with_capacity(self.subchains.len());
    let mut applied_revs: usize = 0;
    let mut applied_seen: Vec<Node> = Vec::new();
    for (idx, sub) in self.subchains.into_iter().enumerate() {
      let composed = composed_by_idx.remove(&idx);
      let Some(work) = materialize_one_filerev_subchain(
        (self.file_idx, &self.path, self.window, self.max_bytes),
        sub,
        composed,
        &mut state,
        (&self.external_bases, &self.intra_bases),
      ) else {
        break;
      };
      applied_revs = applied_revs.saturating_add(work.specs.len());
      for spec in &work.specs {
        applied_seen.push(spec.meta.node);
      }
      works.push(work);
    }
    if applied_revs < MIN_BATCH_ITEMS {
      return None;
    }
    let next_at = self.start_at.saturating_add(applied_revs);
    let more_in_file = next_at < self.total_file_revs;
    if more_in_file
      && let Some(last_work) = works.last_mut()
      && let Some(last_spec) = last_work.specs.last_mut()
    {
      last_spec.keep_text = true;
    }
    let mut seen_map = BTreeMap::new();
    for (i, node) in applied_seen.into_iter().enumerate() {
      seen_map.insert(node, i);
    }
    if let Some((last_node, _)) = &state.prev {
      state.cursor_bases.remove(last_node);
    }
    let next_cursor = if more_in_file {
      make_linear_cursor(
        next_at,
        self.total_file_revs,
        state.prev,
        state.cursor_bases,
        &seen_map,
      )
      .map(|cursor| NextBatchCursor::FileRevs {
        file_idx: self.file_idx,
        path: self.path,
        cursor,
      })
    } else {
      let next_file = self.file_idx.saturating_add(1);
      (next_file < self.files_len).then(|| NextBatchCursor::FileGroups {
        next_file,
        prev_paths: BTreeSet::from([self.path]),
      })
    };
    let batch = works
      .into_iter()
      .map(|w| BatchWork::FileRevChain(Box::new(w)))
      .collect();
    Some((batch, next_cursor))
  }
}

/// Mutable state threaded sequentially across file-revision sub-chain anchor materialization.
struct FileRevMatState {
  prev: Option<(Node, Vec<u8>)>,
  batch_anchors: HashMap<Node, Vec<u8>>,
  cursor_bases: BTreeMap<Node, Vec<u8>>,
  cursor_bases_bytes: u64,
  scratch: Vec<u8>,
}

impl FileRevMatState {
  fn new(prev: Option<(Node, Vec<u8>)>) -> Self {
    Self {
      prev,
      batch_anchors: HashMap::new(),
      cursor_bases: BTreeMap::new(),
      cursor_bases_bytes: 0,
      scratch: Vec::new(),
    }
  }

  /// Records a materialized sub-chain end anchor in `batch_anchors`, `cursor_bases`, and `prev`.
  fn record_end(
    &mut self,
    last_node: Node,
    based_later: bool,
    end_bytes: Vec<u8>,
    intra_bases: &HashSet<Node>,
    max_bytes: u64,
  ) {
    if intra_bases.contains(&last_node) {
      self.batch_anchors.insert(last_node, end_bytes.clone());
    }
    let len_u64 = to_u64(end_bytes.len());
    if based_later && self.cursor_bases_bytes.saturating_add(len_u64) <= max_bytes {
      self.cursor_bases_bytes = self.cursor_bases_bytes.saturating_add(len_u64);
      self.cursor_bases.insert(last_node, end_bytes.clone());
    }
    self.prev = Some((last_node, end_bytes));
  }
}

/// One materialized revision base `(node, text)` carried into sub-chain anchor application.
type OwnedBase = (Node, Vec<u8>);

/// Applies `sub`'s composite anchor delta into `state` when `sub.end_needed` is true.
fn apply_filerev_subchain_end(
  sub: &RawFileRevSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  (prev_before, first_base_owned): (Option<&OwnedBase>, Option<&OwnedBase>),
  state: &mut FileRevMatState,
  (external_bases, intra_bases, max_bytes): (&HashMap<Node, ExternalBase>, &HashSet<Node>, u64),
) -> Option<()> {
  let first = sub.specs.first()?;
  let base_slice = match first_base_owned {
    Some((_, bytes)) => bytes.as_slice(),
    None => resolve_plan_base(
      first.spec.meta.base,
      prev_before,
      &state.batch_anchors,
      external_bases,
    )?,
  };
  let composite: std::borrow::Cow<'_, [u8]> = if sub.specs.len() == 1 {
    std::borrow::Cow::Borrowed(first.spec.delta.as_slice())
  } else {
    std::borrow::Cow::Owned(composed?.ok()?)
  };
  let mut room = Admission::new(sub.room_left);
  state.scratch.clear();
  delta::apply_into(
    base_slice,
    composite.as_ref(),
    &mut state.scratch,
    &mut room,
  )
  .ok()?;
  let end_bytes = core::mem::take(&mut state.scratch);
  let last = sub.specs.last()?;
  state.record_end(
    last.spec.meta.node,
    last.spec.keep_text,
    end_bytes,
    intra_bases,
    max_bytes,
  );
  Some(())
}

/// Applies one composite anchor delta to build one self-contained [`FileRevChainWork`], moving
/// `state.prev` into `anchor` with zero cloning once `apply_filerev_subchain_end` reads it.
fn materialize_one_filerev_subchain(
  (file_idx, path, window, max_bytes): (usize, &[u8], usize, u64),
  sub: RawFileRevSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  state: &mut FileRevMatState,
  (external_bases, intra_bases): (&HashMap<Node, ExternalBase>, &HashSet<Node>),
) -> Option<FileRevChainWork> {
  let first = sub.specs.first()?;
  let first_base_node = first.spec.meta.base;
  let prev_before = state.prev.take();
  let first_base_owned = if sub.is_branch_switch {
    let base_bytes = resolve_plan_base(
      first_base_node,
      prev_before.as_ref(),
      &state.batch_anchors,
      external_bases,
    );
    let Some(base_bytes) = base_bytes else {
      state.prev = prev_before;
      return None;
    };
    Some((first_base_node, base_bytes.to_vec()))
  } else {
    None
  };
  if sub.end_needed
    && apply_filerev_subchain_end(
      &sub,
      composed,
      (prev_before.as_ref(), first_base_owned.as_ref()),
      state,
      (external_bases, intra_bases, max_bytes),
    )
    .is_none()
  {
    state.prev = prev_before;
    return None;
  }
  for item in &sub.specs {
    if item.spec.last_on_base {
      state.batch_anchors.remove(&item.spec.meta.base);
    }
  }
  let anchor = if sub.is_branch_switch || first_base_node == NULL_NODE {
    None
  } else {
    prev_before
  };
  let weight = sub.specs.iter().fold(0u64, |acc, s| {
    acc
      .saturating_add(s.text_len)
      .saturating_add(to_u64(s.spec.delta.len()))
  });
  let specs = sub.specs.into_iter().map(|s| s.spec).collect();
  Some(FileRevChainWork {
    file_idx,
    path: path.to_vec(),
    anchor,
    first_base: first_base_owned,
    specs,
    window,
    total_weight: weight,
  })
}

/// Target file-revision sub-chain count balancing worker saturation against per-subchain working
/// overhead over `output_mem` (`max_text_len + box_overhead`: one opening anchor before dispatch,
/// replaced during execution by at most one transient scratch buffer while splitting; R3).
fn filerev_target_subchains(
  rev_count: usize,
  workers: usize,
  max_text_len: u64,
  max_bytes: u64,
) -> usize {
  let desired = workers
    .max(1)
    .saturating_mul(SUBCHAINS_PER_WORKER)
    .min(rev_count)
    .max(1);
  if max_text_len == 0 {
    return desired;
  }
  let per_subchain = max_text_len.saturating_add(filerev_chain_box_overhead());
  let anchor_budget = max_bytes
    .checked_div(ANCHOR_BUDGET_DIVISOR)
    .unwrap_or(max_bytes)
    .max(per_subchain);
  let by_budget = usize::try_from(anchor_budget.checked_div(per_subchain).unwrap_or(1))
    .unwrap_or(desired)
    .max(1);
  desired.min(by_budget).max(1)
}

/// Running scan state while scanning single-file revisions without calling `delta::apply`.
struct FileRevScanAcc {
  prev_node: Option<Node>,
  cur_len: u64,
  max_text_len: u64,
  output_mem: u64,
  live_later_bases: HashMap<Node, (usize, u64)>,
  live_later_mem: u64,
  peak_live_later_mem: u64,
  external_bases_mem: u64,
  branch_splits: usize,
  batch_idx: BTreeMap<Node, usize>,
  batch_lens: HashMap<Node, u64>,
  intra_bases: HashSet<Node>,
  external_bases: HashMap<Node, ExternalBase>,
  scanned: Vec<ScannedFileRev>,
}

impl FileRevScanAcc {
  fn new(initial_prev: Option<&(Node, Vec<u8>)>) -> Self {
    let (prev_node, cur_len) = match initial_prev {
      Some((node, text)) => (Some(*node), to_u64(text.len())),
      None => (None, 0),
    };
    Self {
      prev_node,
      cur_len,
      max_text_len: cur_len,
      output_mem: 0,
      live_later_bases: HashMap::new(),
      live_later_mem: 0,
      peak_live_later_mem: 0,
      external_bases_mem: 0,
      branch_splits: 0,
      batch_idx: BTreeMap::new(),
      batch_lens: HashMap::new(),
      intra_bases: HashSet::new(),
      external_bases: HashMap::new(),
      scanned: Vec::new(),
    }
  }

  /// True working-set memory estimate (bytes) across reconstructed `FileRevDone` outputs (which
  /// already include branch-switch `first_base` copies), peak simultaneously live `based_later`
  /// anchors/cursor bases, distinct external bases, and per-subchain overhead (`max_text_len +
  /// box_overhead`: opening anchor before dispatch, traded for at most one transient split scratch
  /// copy on a worker) so 2 pipelined `VerifyPool` batches stay within `segment_resident_bytes`
  /// (R3).
  fn projected_memory(
    &self,
    (added, next_peak_live, added_ext): (u64, u64, u64),
    next_max_text: u64,
    (workers, max_bytes): (usize, u64),
  ) -> u64 {
    let next_count = self.scanned.len().saturating_add(1);
    let chunks = filerev_target_subchains(next_count, workers, next_max_text, max_bytes);
    let per_subchain = next_max_text.saturating_add(filerev_chain_box_overhead());
    let first_has_own_base = self
      .scanned
      .first()
      .is_some_and(|first| first.is_branch_switch || first.spec.meta.base == NULL_NODE);
    let anchor_chunks = if first_has_own_base {
      chunks.saturating_sub(1)
    } else {
      chunks
    };
    let subchain_mem = to_u64(anchor_chunks)
      .saturating_mul(per_subchain)
      .saturating_add(if first_has_own_base {
        filerev_chain_box_overhead()
      } else {
        0
      });
    let box_mem = to_u64(self.branch_splits).saturating_mul(filerev_chain_box_overhead());
    self
      .output_mem
      .saturating_add(added)
      .saturating_add(next_peak_live)
      .saturating_add(self.external_bases_mem)
      .saturating_add(added_ext)
      .saturating_add(subchain_mem)
      .saturating_add(box_mem)
  }

  /// Fixed non-subchain working-set bytes already accounted for in `self`.
  fn fixed_mem(&self) -> u64 {
    self
      .output_mem
      .saturating_add(self.peak_live_later_mem)
      .saturating_add(self.external_bases_mem)
  }

  fn rollback_new_external(&mut self, base: Node, inserted: bool) {
    if inserted {
      self.external_bases.remove(&base);
    }
  }
}

/// Active-log isolation scope and initial previous revision `(node, text)` for `scan_filerev_plan`.
struct FileRevOpenScope {
  scope: OpenLogScope,
  initial_prev: Option<(Node, Vec<u8>)>,
}

impl Intake {
  /// Resolves the active-log isolation scope and initial previous `(node, text)` for `file_idx`,
  /// returning `None` if `path` is already open under a different file group or has a pending flush.
  fn filerev_open_scope(
    &self,
    file_idx: usize,
    path: &[u8],
    extra: Option<&LinearBatchCursor>,
  ) -> Option<FileRevOpenScope> {
    let same_open_file = matches!(self.taker.stage, Stage::Files { file, .. } if file == file_idx)
      && self.taker.path.as_deref() == Some(path);
    if !same_open_file
      && (self.taker.path.as_deref() == Some(path) || self.taker.pending_file_paths.contains(path))
    {
      return None;
    }
    let scope = if same_open_file {
      OpenLogScope::Active
    } else {
      OpenLogScope::Fresh
    };
    let initial_prev = match (extra, scope) {
      (Some(prev), _) => Some(prev.last.clone()),
      (None, OpenLogScope::Active) => self.taker.last.clone(),
      (None, OpenLogScope::Fresh) => None,
    };
    Some(FileRevOpenScope {
      scope,
      initial_prev,
    })
  }

  /// Scans single-file revision headers in O(N) using `delta::patched_len` only (zero serial
  /// `delta::apply` on shard 0!) and partitions them into a [`FileRevComposePlan`].
  pub(in crate::push::intake) fn scan_filerev_plan<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (file_idx, start_at, known_path, extra): (
      usize,
      usize,
      Option<&[u8]>,
      Option<&LinearBatchCursor>,
    ),
    (max_bytes, max_item_bytes, max_items, workers): (u64, u64, usize, usize),
  ) -> Option<FileRevComposePlan> {
    let (name, revisions) = self.frame.0.files.get(file_idx)?;
    let path = match known_path.or(self.taker.path.as_deref()) {
      Some(path) => path,
      None => {
        let path = payload.bytes(name.clone()).ok()?;
        audit(path).ok()?;
        path
      }
    };
    let FileRevOpenScope {
      scope,
      initial_prev,
    } = self.filerev_open_scope(file_idx, path, extra)?;
    let mut acc = FileRevScanAcc::new(initial_prev.as_ref());
    let mut at = start_at;
    while acc.scanned.len() < max_items {
      let ok = self.try_scan_filerev_step(
        (payload, store, admission),
        (path, revisions, extra, scope),
        &mut acc,
        at,
        (max_bytes, max_item_bytes, workers),
      );
      if !ok {
        break;
      }
      at = at.saturating_add(1);
    }
    if acc.scanned.len() < MIN_BATCH_ITEMS {
      return None;
    }
    let has_more = at < revisions.len();
    let anchor_headroom = max_bytes.saturating_sub(acc.fixed_mem());
    let subchains = partition_filerev_subchains(
      acc.scanned,
      &acc.intra_bases,
      (workers, acc.max_text_len, anchor_headroom, has_more),
    );
    Some(FileRevComposePlan {
      file_idx,
      path: path.to_vec(),
      start_at,
      total_file_revs: revisions.len(),
      files_len: self.frame.0.files.len(),
      window: store.window(),
      max_bytes,
      initial_prev,
      external_bases: acc.external_bases,
      subchains,
      intra_bases: acc.intra_bases,
    })
  }

  /// Scans one file revision header at `at` into `acc` using `delta::patched_len` only.
  fn try_scan_filerev_step<S: Source + ?Sized>(
    &self,
    (payload, store, admission): (&S, &ContentStore, &Admission),
    (path, revisions, extra, scope): (
      &[u8],
      &Range<usize>,
      Option<&LinearBatchCursor>,
      OpenLogScope,
    ),
    acc: &mut FileRevScanAcc,
    at: usize,
    (max_bytes, max_item_bytes, workers): (u64, u64, usize),
  ) -> bool {
    let Ok(Some((revision, place))) = self.frame.placed(payload, revisions, at) else {
      return false;
    };
    let log = Log::File(path);
    if !self.can_batch_linear(log, &revision, &acc.batch_idx, extra, scope, store) {
      return false;
    }
    let Some(resolved) = self.resolve_filerev_scan_base(log, &revision, acc, (extra, scope), store)
    else {
      return false;
    };
    let Ok(text_len) = delta::patched_len(resolved.base_len, revision.data) else {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    };
    if text_len > max_item_bytes || text_len > admission.left() {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    }
    let Some(place) = whole_place(revision.base, revision.data, place) else {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    };
    let based_later = self.frame.based_later(revisions, at);
    let last_on_base = self.frame.last_on_base(revisions, at);
    let is_last_in_group = at.saturating_add(1) >= revisions.len();
    let keep_later = based_later && !is_last_in_group;
    let added = text_len
      .saturating_add(to_u64(revision.data.len()))
      .saturating_add(to_u64(path.len()))
      .saturating_add(filerev_chain_spec_overhead())
      .saturating_add(if resolved.is_branch_switch && !resolved.inserted_ext {
        resolved.base_len
      } else {
        0
      });
    let freed_later = if last_on_base {
      acc
        .live_later_bases
        .get(&revision.base)
        .map_or(0, |&(_, len)| len)
    } else {
      0
    };
    let next_live_mem = acc
      .live_later_mem
      .saturating_sub(freed_later)
      .saturating_add(if keep_later { text_len } else { 0 });
    let next_peak_live = acc.peak_live_later_mem.max(next_live_mem);
    let next_max_text = acc.max_text_len.max(text_len);
    if !acc.scanned.is_empty()
      && acc.projected_memory(
        (added, next_peak_live, resolved.added_ext),
        next_max_text,
        (workers, max_bytes),
      ) > max_bytes
    {
      acc.rollback_new_external(revision.base, resolved.inserted_ext);
      return false;
    }
    if let Some(node) = resolved.intra_base {
      acc.intra_bases.insert(node);
    }
    if last_on_base
      && let Some((earlier_idx, earlier_len)) = acc.live_later_bases.remove(&revision.base)
    {
      if let Some(earlier) = acc.scanned.get_mut(earlier_idx) {
        earlier.spec.keep_text = false;
      }
      acc.live_later_mem = acc.live_later_mem.saturating_sub(earlier_len);
    }
    if keep_later {
      let idx = acc.scanned.len();
      acc.live_later_bases.insert(revision.node, (idx, text_len));
      acc.live_later_mem = acc.live_later_mem.saturating_add(text_len);
      acc.peak_live_later_mem = acc.peak_live_later_mem.max(acc.live_later_mem);
    }
    if !acc.scanned.is_empty() && (resolved.is_branch_switch || revision.base == NULL_NODE) {
      acc.branch_splits = acc.branch_splits.saturating_add(1);
    }
    let idx_in_batch = acc.scanned.len();
    acc.batch_idx.insert(revision.node, idx_in_batch);
    acc.batch_lens.insert(revision.node, text_len);
    acc.output_mem = acc.output_mem.saturating_add(added);
    acc.external_bases_mem = acc.external_bases_mem.saturating_add(resolved.added_ext);
    acc.max_text_len = next_max_text;
    acc.cur_len = text_len;
    acc.prev_node = Some(revision.node);
    acc.scanned.push(ScannedFileRev {
      spec: FileRevChainSpec {
        at,
        is_last_in_group,
        meta: rev_meta(&revision),
        place,
        delta: revision.data.to_vec(),
        base_identity: resolved.base_identity,
        based_later,
        last_on_base,
        keep_text: keep_later,
        base_rebuilt: resolved.base_rebuilt,
        room_left: admission.left(),
      },
      text_len,
      is_branch_switch: resolved.is_branch_switch,
    });
    true
  }

  /// Resolves a file revision's delta base length and metadata during O(N) header scanning.
  fn resolve_filerev_scan_base(
    &self,
    log: Log<'_>,
    revision: &crate::changegroup::Revision<'_>,
    acc: &mut FileRevScanAcc,
    (extra, scope): (Option<&LinearBatchCursor>, OpenLogScope),
    store: &ContentStore,
  ) -> Option<ResolvedScanBase> {
    if revision.base == NULL_NODE {
      return Some(ResolvedScanBase::null());
    }
    if acc.prev_node == Some(revision.base) {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| {
          *n == revision.base
            && scope == OpenLogScope::Active
            && extra.is_none()
            && acc.batch_idx.is_empty()
        })
        .map(|(_, id)| id);
      return Some(ResolvedScanBase {
        base_len: acc.cur_len,
        base_identity: id,
        base_rebuilt: false,
        is_branch_switch: false,
        intra_base: None,
        added_ext: 0,
        inserted_ext: false,
      });
    }
    if let Some(&len) = acc.batch_lens.get(&revision.base) {
      return Some(ResolvedScanBase {
        base_len: len,
        base_identity: None,
        base_rebuilt: false,
        is_branch_switch: true,
        intra_base: Some(revision.base),
        added_ext: 0,
        inserted_ext: false,
      });
    }
    if let Some(ext) = acc.external_bases.get(&revision.base) {
      return Some(ResolvedScanBase {
        base_len: to_u64(ext.bytes.len()),
        base_identity: ext.identity,
        base_rebuilt: ext.rebuilt,
        is_branch_switch: true,
        intra_base: None,
        added_ext: 0,
        inserted_ext: false,
      });
    }
    let empty_items: &[()] = &[];
    let empty_idx = BTreeMap::new();
    let ext = self.lookup_linear_base(
      log,
      revision,
      (empty_items, &empty_idx, extra),
      scope,
      store,
      |_| &[],
    )?;
    let len = to_u64(ext.bytes.len());
    let identity = ext.identity;
    let rebuilt = ext.rebuilt;
    acc.external_bases.insert(
      revision.base,
      ExternalBase {
        bytes: ext.bytes.into_owned(),
        identity,
        rebuilt,
      },
    );
    Some(ResolvedScanBase {
      base_len: len,
      base_identity: identity,
      base_rebuilt: rebuilt,
      is_branch_switch: true,
      intra_base: None,
      added_ext: len,
      inserted_ext: true,
    })
  }
}

/// Partitions scanned single-file revisions into strictly linear sub-chains, closing after both
/// intra-batch bases and cross-batch `based_later` (`keep_text`) bases so `cursor_bases` retains
/// every active branch-back base across batch boundaries.
fn partition_filerev_subchains(
  scanned: Vec<ScannedFileRev>,
  intra_bases: &HashSet<Node>,
  (workers, max_text_len, max_bytes, has_more): (usize, u64, u64, bool),
) -> Vec<RawFileRevSubchain> {
  let target_chains = filerev_target_subchains(scanned.len(), workers, max_text_len, max_bytes);
  let max_per_chain = scanned.len().div_ceil(target_chains).max(1);
  let mut subchains: Vec<RawFileRevSubchain> = Vec::with_capacity(target_chains);
  let mut cur: Vec<ScannedFileRev> = Vec::new();
  for item in scanned {
    let force_new = !cur.is_empty()
      && (item.is_branch_switch || item.spec.meta.base == NULL_NODE || cur.len() >= max_per_chain);
    if force_new {
      push_filerev_subchain(&mut subchains, core::mem::take(&mut cur));
    }
    let close_after =
      intra_bases.contains(&item.spec.meta.node) || (has_more && item.spec.keep_text);
    cur.push(item);
    if close_after {
      push_filerev_subchain(&mut subchains, core::mem::take(&mut cur));
    }
  }
  if !cur.is_empty() {
    push_filerev_subchain(&mut subchains, cur);
  }
  let total = subchains.len();
  for (idx, sub) in subchains.iter_mut().enumerate() {
    let is_last_chain = idx.saturating_add(1) == total;
    let last_needed = sub
      .specs
      .last()
      .is_some_and(|s| intra_bases.contains(&s.spec.meta.node) || (has_more && s.spec.keep_text));
    sub.end_needed = !is_last_chain || has_more || last_needed;
  }
  subchains
}

/// Wraps one non-empty vector of scanned file revisions as a [`RawFileRevSubchain`].
fn push_filerev_subchain(out: &mut Vec<RawFileRevSubchain>, specs: Vec<ScannedFileRev>) {
  let is_branch_switch = specs.first().is_some_and(|s| s.is_branch_switch);
  let room_left = specs.first().map_or(0, |s| s.spec.room_left);
  out.push(RawFileRevSubchain {
    specs,
    is_branch_switch,
    end_needed: true,
    room_left,
  });
}
