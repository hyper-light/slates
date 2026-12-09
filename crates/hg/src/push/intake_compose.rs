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

use super::super::super::commit::PrehashedBytes;
use super::super::super::compose;
use super::super::super::verify::{LogOf, Unverified};
use super::super::{Intake, Refused, audit};
use super::bulk::{
  ManifestChainSpec, ManifestChainWork, SUBCHAINS_PER_WORKER, advance_prep_chain,
  manifest_chain_box_overhead, manifest_chain_spec_overhead,
};
use super::{
  BatchWork, FileRevDone, LinearBatchCursor, MIN_BATCH_ITEMS, NextBatchCursor, RevMeta,
  make_linear_cursor, rev_meta, split_and_hash_file, whole_place,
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

/// Locally held base reference inside [`verify_filerev_chain`]: borrows the previous single-window
/// [`PrehashedBytes::Single`] buffer with zero cloning when metadata-free.
enum RevChainPrev {
  Item(usize),
  Owned(Vec<u8>),
}

/// Resolves `base` against `first_base` or `prev` inside [`verify_filerev_chain`].
fn resolve_filerev_base<'a>(
  base: Node,
  first_base: Option<&'a (Node, Vec<u8>)>,
  prev: Option<&'a (Node, RevChainPrev)>,
  items: &'a [FileRevDone],
) -> Option<&'a [u8]> {
  if base == NULL_NODE {
    return Some(&[]);
  }
  if let Some((node, bytes)) = first_base
    && *node == base
  {
    return Some(bytes.as_slice());
  }
  let (node, held) = prev?;
  if *node != base {
    return None;
  }
  match held {
    RevChainPrev::Owned(bytes) => Some(bytes.as_slice()),
    RevChainPrev::Item(idx) => match &items.get(*idx)?.hashed_bytes {
      PrehashedBytes::Single(hashed) => Some(hashed.bytes()),
      PrehashedBytes::Windows(_) => None,
    },
  }
}

/// Verifies one [`FileRevChainWork`] sub-chain in exact revision order on a worker thread.
pub(super) fn verify_filerev_chain(work: FileRevChainWork) -> FileRevChainDone {
  let mut items = Vec::with_capacity(work.specs.len());
  let mut prev: Option<(Node, RevChainPrev)> = work
    .anchor
    .map(|(node, bytes)| (node, RevChainPrev::Owned(bytes)));
  let mut first_base = work.first_base;
  let total_specs = work.specs.len();
  for (idx, spec) in work.specs.into_iter().enumerate() {
    let base_owned = if idx == 0 { first_base.take() } else { None };
    let Some(base_slice) =
      resolve_filerev_base(spec.meta.base, base_owned.as_ref(), prev.as_ref(), &items)
    else {
      return FileRevChainDone {
        items,
        fault: Some(
          Unverified::UnknownDeltaBase {
            log: LogOf::File(work.path),
            node: spec.meta.node,
            base: spec.meta.base,
          }
          .into(),
        ),
      };
    };
    let mut room = Admission::new(spec.room_left);
    let text = match delta::apply(base_slice, &spec.delta, &mut room) {
      Ok(text) => text,
      Err(fault) => {
        return FileRevChainDone {
          items,
          fault: Some(
            Unverified::Delta {
              log: LogOf::File(work.path),
              node: spec.meta.node,
              fault,
            }
            .into(),
          ),
        };
      }
    };
    let need_next = idx.saturating_add(1) < total_specs;
    match verify_filerev_chain_item(
      (work.file_idx, &work.path, work.window),
      spec,
      text,
      need_next,
    ) {
      Ok((done, next_owned)) => {
        let rev_node = done.meta.node;
        let item_idx = items.len();
        items.push(done);
        prev = if let Some(bytes) = next_owned {
          Some((rev_node, RevChainPrev::Owned(bytes)))
        } else if need_next {
          Some((rev_node, RevChainPrev::Item(item_idx)))
        } else {
          None
        };
      }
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

/// Verifies one reconstructed file revision text inside [`verify_filerev_chain`], returning the
/// completed [`FileRevDone`] plus an owned next-base copy only when the next step cannot borrow
/// `PrehashedBytes::Single` directly (metadata-bearing or multi-window revisions).
fn verify_filerev_chain_item(
  (file_idx, path, window): (usize, &[u8], usize),
  spec: FileRevChainSpec,
  text: Vec<u8>,
  need_next: bool,
) -> Result<(FileRevDone, Option<Vec<u8>>), Refused> {
  node::check(&spec.meta.node, &spec.meta.p1, &spec.meta.p2, &text).map_err(|fault| {
    Unverified::Node {
      log: LogOf::File(path.to_vec()),
      node: spec.meta.node,
      fault,
    }
  })?;
  let text_len = text.len();
  let need_owned_next =
    need_next && (PrehashedBytes::uses_windows(text_len, window) || text.starts_with(b"\x01\n"));
  let split = split_and_hash_file(
    path,
    spec.meta,
    text,
    (spec.keep_text || need_owned_next, need_owned_next, window),
  )?;
  let (kept_text, next_owned) = if need_owned_next {
    let next = split.kept_text.clone();
    (spec.keep_text.then_some(split.kept_text).flatten(), next)
  } else {
    (split.kept_text, None)
  };
  let done = FileRevDone {
    file_idx,
    at: spec.at,
    is_last_in_group: spec.is_last_in_group,
    path: path.to_vec(),
    meta: spec.meta,
    place: spec.place,
    text_len,
    text_identity: split.text_identity,
    keep_text: spec.keep_text,
    kept_text,
    base_identity: spec.base_identity,
    stored_p1: split.stored_p1,
    stored_p2: split.stored_p2,
    hashed_bytes: split.hashed_bytes,
    hashed_block: split.hashed_block,
    based_later: spec.based_later,
    last_on_base: spec.last_on_base,
    base_rebuilt: spec.base_rebuilt,
  };
  Ok((done, next_owned))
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

/// Computes target sub-chain count balancing worker saturation against anchor memory (`max_bytes / 2`).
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

  /// Materializes opening anchors for each manifest sub-chain using the pre-composed anchor deltas
  /// (`O(subchains)` calls to `delta::apply_into` instead of `O(total_revs)`).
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
    let mut works = Vec::with_capacity(self.subchains.len());
    let mut applied_revs: usize = 0;
    let mut applied_seen: Vec<Node> = Vec::with_capacity(self.all_seen.len());
    for (idx, sub) in self.subchains.into_iter().enumerate() {
      let composed = composed_by_idx.remove(&idx);
      let Some(work) = materialize_one_manifest_subchain(
        sub,
        composed,
        &mut state,
        &self.external_bases,
        &self.intra_bases,
        (self.window, self.max_bytes),
      ) else {
        break;
      };
      applied_revs = applied_revs.saturating_add(work.spec_len());
      for node in work.spec_nodes() {
        applied_seen.push(node);
      }
      works.push(work);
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

/// Mutable state threaded sequentially across the `~17..34` manifest sub-chain anchor applies.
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

  /// Stores `node`'s anchor text in `batch_anchors` (when referenced inside this batch) and
  /// `cursor_bases` (when `based_later` and within `max_bytes`).
  fn record_end_anchor(
    &mut self,
    node: Node,
    based_later: bool,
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
    if based_later && self.cursor_bases_bytes.saturating_add(text_u64) <= max_bytes {
      self.cursor_bases_bytes = self.cursor_bases_bytes.saturating_add(text_u64);
      self.cursor_bases.insert(node, text.clone());
    }
  }
}

/// Applies one composite anchor delta (and pre-encodes any branch-switch `encode_lines` delta so
/// `cur_chain` stays 100% exact) to build one self-contained [`ManifestChainWork`].
fn materialize_one_manifest_subchain(
  sub: RawManifestSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  state: &mut ManifestMatState,
  external_bases: &HashMap<Node, ExternalBase>,
  intra_bases: &HashSet<Node>,
  (window, max_bytes): (usize, u64),
) -> Option<ManifestChainWork> {
  let first = sub.specs.first()?;
  let first_base_node = first.spec.meta.base;
  let starting_chain = state.cur_chain;
  let anchor = state.prev.clone();
  let needs_reencode = state
    .prev
    .as_ref()
    .is_some_and(|(prev_node, _)| *prev_node != first_base_node);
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
  let (preencoded_first_delta, end_text) = compute_manifest_subchain_end(
    &sub,
    composed,
    state,
    (needs_reencode, first_base_owned.as_ref()),
    external_bases,
  )?;
  let first_encoded_len = preencoded_first_delta
    .as_ref()
    .map(|bytes| to_u64(bytes.len()));
  let mut weight: u64 = 0;
  let mut has_prev = state.prev.is_some();
  for (i, item) in sub.specs.iter().enumerate() {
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
    weight = weight
      .saturating_add(item.text_len)
      .saturating_add(to_u64(item.spec.delta.len()));
  }
  let last_meta = sub.specs.last()?;
  let last_node = last_meta.spec.meta.node;
  let last_based_later = last_meta.spec.based_later;
  if let Some(end_bytes) = end_text {
    state.prev = Some((last_node, end_bytes));
    state.record_end_anchor(last_node, last_based_later, intra_bases, max_bytes);
  }
  let specs = sub.specs.into_iter().map(|s| s.spec).collect();
  Some(ManifestChainWork::from_composed(
    anchor,
    first_base_owned,
    preencoded_first_delta,
    specs,
    starting_chain,
    window,
    weight,
  ))
}

/// Computes `(preencoded_first_delta, end_text)` for one manifest sub-chain using at most 1–2
/// `delta::apply_into` calls (1 for linear sub-chains, 1–2 for branch-switch or mid-history
/// full-text sub-chains).
fn compute_manifest_subchain_end(
  sub: &RawManifestSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  state: &mut ManifestMatState,
  (needs_reencode, first_base_owned): (bool, Option<&(Node, Vec<u8>)>),
  external_bases: &HashMap<Node, ExternalBase>,
) -> Option<(Option<Vec<u8>>, Option<Vec<u8>>)> {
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
      return Some((preencoded, None));
    }
    if sub.specs.len() == 1 {
      return Some((preencoded, Some(first_text)));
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
    return Some((preencoded, Some(core::mem::take(&mut state.scratch))));
  }
  if !sub.end_needed {
    return Some((None, None));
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
  Some((None, Some(core::mem::take(&mut state.scratch))))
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
  cur_len: u64,
  cur_chain_est: u64,
  max_text_len: u64,
  delta_and_retained_mem: u64,
  branch_splits: usize,
  batch_seen: BTreeSet<Node>,
  batch_lens: HashMap<Node, u64>,
  intra_bases: HashSet<Node>,
  external_bases: HashMap<Node, ExternalBase>,
  scanned: Vec<ScannedManifest>,
  all_seen: Vec<Node>,
}

impl ManifestScanAcc {
  fn new(initial_prev: Option<&(Node, Vec<u8>)>, initial_chain: Option<u64>) -> Self {
    let (prev_node, cur_len) = match initial_prev {
      Some((node, text)) => (Some(*node), to_u64(text.len())),
      None => (None, 0),
    };
    Self {
      prev_node,
      cur_len,
      cur_chain_est: initial_chain.unwrap_or(0),
      max_text_len: cur_len,
      delta_and_retained_mem: 0,
      branch_splits: 0,
      batch_seen: BTreeSet::new(),
      batch_lens: HashMap::new(),
      intra_bases: HashSet::new(),
      external_bases: HashMap::new(),
      scanned: Vec::new(),
      all_seen: Vec::new(),
    }
  }

  /// Conservative total memory estimate for this scanned batch across mandatory anchors (opening
  /// anchor plus mid-batch branch switches), deltas, resets, and `based_later` retained texts.
  fn projected_memory(&self, added: u64, next_max_text: u64, _workers: usize) -> u64 {
    let mandatory_anchors = self.branch_splits.saturating_add(1);
    let anchor_mem = to_u64(mandatory_anchors)
      .saturating_mul(next_max_text.saturating_add(manifest_chain_box_overhead()));
    self
      .delta_and_retained_mem
      .saturating_add(added)
      .saturating_add(anchor_mem)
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
    let (initial_prev, initial_chain) = self.initial_manifest_prep_state(store, extra)?;
    let mut acc = ManifestScanAcc::new(initial_prev.as_ref(), initial_chain);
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
    let anchor_headroom = max_bytes.saturating_sub(acc.delta_and_retained_mem);
    let subchains = partition_manifest_subchains(
      acc.scanned,
      &acc.intra_bases,
      (workers, acc.max_text_len, anchor_headroom, has_more),
    );
    Some(ManifestComposePlan {
      start,
      log_len: self.frame.0.manifests.len(),
      window: store.window(),
      max_bytes,
      initial_prev,
      initial_chain,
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
    let Some((base_len, base_identity, base_rebuilt, is_branch_switch, intra_base)) =
      self.resolve_manifest_scan_base(&revision, acc, extra, store)
    else {
      return false;
    };
    let Ok(text_len) = delta::patched_len(base_len, revision.data) else {
      return false;
    };
    if text_len > max_item_bytes || text_len > admission.left() {
      return false;
    }
    let Some(place) = whole_place(revision.base, revision.data, place) else {
      return false;
    };
    let based_later = self.frame.based_later(&self.frame.0.manifests, at);
    let delta_u64 = to_u64(revision.data.len());
    let next_chain_est = acc.cur_chain_est.saturating_add(delta_u64);
    let is_reset = acc.prev_node.is_none() || next_chain_est > text_len;
    let added = delta_u64
      .saturating_mul(2)
      .saturating_add(manifest_chain_spec_overhead())
      .saturating_add(if based_later { text_len } else { 0 })
      .saturating_add(if is_reset { text_len } else { 0 })
      .saturating_add(if is_branch_switch { base_len } else { 0 });
    let next_max_text = acc.max_text_len.max(text_len);
    if !acc.scanned.is_empty() && acc.projected_memory(added, next_max_text, workers) > max_bytes {
      return false;
    }
    if let Some(node) = intra_base {
      acc.intra_bases.insert(node);
    }
    if !acc.scanned.is_empty() && (is_branch_switch || revision.base == NULL_NODE) {
      acc.branch_splits = acc.branch_splits.saturating_add(1);
    }
    acc.delta_and_retained_mem = acc.delta_and_retained_mem.saturating_add(added);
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
        is_full_text: revision.is_full_text(),
        base_identity,
        based_later,
        last_on_base: self.frame.last_on_base(&self.frame.0.manifests, at),
        base_rebuilt,
        keep_text: based_later,
        room_left: admission.left(),
      },
      text_len,
      is_branch_switch,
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
  ) -> Option<(u64, Option<[u8; 32]>, bool, bool, Option<Node>)> {
    if revision.base == NULL_NODE {
      return Some((0, None, false, false, None));
    }
    if acc.prev_node == Some(revision.base) {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == revision.base && extra.is_none() && acc.batch_seen.is_empty())
        .map(|(_, id)| id);
      return Some((acc.cur_len, id, false, false, None));
    }
    if let Some(&len) = acc.batch_lens.get(&revision.base) {
      return Some((len, None, false, true, Some(revision.base)));
    }
    if let Some(ext) = acc.external_bases.get(&revision.base) {
      return Some((
        to_u64(ext.bytes.len()),
        ext.identity,
        ext.rebuilt,
        true,
        None,
      ));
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
    Some((len, identity, rebuilt, true, None))
  }
}

/// Partitions scanned manifests into strictly linear sub-chains split before branch switches /
/// full texts and after intra-batch base targets.
fn partition_manifest_subchains(
  scanned: Vec<ScannedManifest>,
  intra_bases: &HashSet<Node>,
  (workers, max_text_len, max_bytes, has_more): (usize, u64, u64, bool),
) -> Vec<RawManifestSubchain> {
  let target_chains = target_subchain_count(scanned.len(), workers, max_text_len, max_bytes);
  let max_per_chain = scanned.len().div_ceil(target_chains).max(1);
  let mut subchains: Vec<RawManifestSubchain> = Vec::with_capacity(target_chains);
  let mut cur: Vec<ScannedManifest> = Vec::new();
  for item in scanned {
    let force_new = !cur.is_empty()
      && (item.is_branch_switch || item.spec.meta.base == NULL_NODE || cur.len() >= max_per_chain);
    if force_new {
      push_manifest_subchain(&mut subchains, core::mem::take(&mut cur));
    }
    let close_after = intra_bases.contains(&item.spec.meta.node);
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
      .is_some_and(|s| intra_bases.contains(&s.spec.meta.node) || (has_more && s.spec.based_later));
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
    let mut prev = self.initial_prev;
    let mut batch_anchors: HashMap<Node, Vec<u8>> = HashMap::new();
    let mut cursor_bases: BTreeMap<Node, Vec<u8>> = BTreeMap::new();
    let mut cursor_bases_bytes: u64 = 0;
    let mut scratch = Vec::new();
    let mut works: Vec<FileRevChainWork> = Vec::with_capacity(self.subchains.len());
    let mut applied_revs: usize = 0;
    let mut applied_seen: Vec<Node> = Vec::new();
    for (idx, sub) in self.subchains.into_iter().enumerate() {
      let composed = composed_by_idx.remove(&idx);
      let Some(work) = materialize_one_filerev_subchain(
        (self.file_idx, &self.path, self.window, self.max_bytes),
        sub,
        composed,
        (
          &mut prev,
          &mut batch_anchors,
          &mut cursor_bases,
          &mut cursor_bases_bytes,
          &mut scratch,
        ),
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
    let next_cursor = if more_in_file {
      make_linear_cursor(next_at, self.total_file_revs, prev, cursor_bases, &seen_map).map(
        |cursor| NextBatchCursor::FileRevs {
          file_idx: self.file_idx,
          path: self.path,
          cursor,
        },
      )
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

/// Applies one composite anchor delta to build one self-contained [`FileRevChainWork`].
fn materialize_one_filerev_subchain(
  (file_idx, path, window, max_bytes): (usize, &[u8], usize, u64),
  sub: RawFileRevSubchain,
  composed: Option<Result<Vec<u8>, delta::Refusal>>,
  (prev, batch_anchors, cursor_bases, cursor_bases_bytes, scratch): (
    &mut Option<(Node, Vec<u8>)>,
    &mut HashMap<Node, Vec<u8>>,
    &mut BTreeMap<Node, Vec<u8>>,
    &mut u64,
    &mut Vec<u8>,
  ),
  (external_bases, intra_bases): (&HashMap<Node, ExternalBase>, &HashSet<Node>),
) -> Option<FileRevChainWork> {
  let first = sub.specs.first()?;
  let first_base_node = first.spec.meta.base;
  let anchor = if sub.is_branch_switch || first_base_node == NULL_NODE {
    None
  } else {
    prev.clone()
  };
  let first_base_owned = if sub.is_branch_switch {
    let base_bytes = resolve_plan_base(
      first_base_node,
      prev.as_ref(),
      batch_anchors,
      external_bases,
    )?;
    Some((first_base_node, base_bytes.to_vec()))
  } else {
    None
  };
  if sub.end_needed {
    let base_slice = if let Some((_, bytes)) = &first_base_owned {
      bytes.as_slice()
    } else {
      resolve_plan_base(
        first_base_node,
        prev.as_ref(),
        batch_anchors,
        external_bases,
      )?
    };
    let composite: std::borrow::Cow<'_, [u8]> = if sub.specs.len() == 1 {
      std::borrow::Cow::Borrowed(first.spec.delta.as_slice())
    } else {
      std::borrow::Cow::Owned(composed?.ok()?)
    };
    let mut room = Admission::new(sub.room_left);
    scratch.clear();
    delta::apply_into(base_slice, composite.as_ref(), scratch, &mut room).ok()?;
    let end_bytes = core::mem::take(scratch);
    let last = sub.specs.last()?;
    let last_node = last.spec.meta.node;
    if intra_bases.contains(&last_node) {
      batch_anchors.insert(last_node, end_bytes.clone());
    }
    let len_u64 = to_u64(end_bytes.len());
    if last.spec.based_later && cursor_bases_bytes.saturating_add(len_u64) <= max_bytes {
      *cursor_bases_bytes = cursor_bases_bytes.saturating_add(len_u64);
      cursor_bases.insert(last_node, end_bytes.clone());
    }
    *prev = Some((last_node, end_bytes));
  }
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

/// Running scan state while scanning single-file revisions without calling `delta::apply`.
struct FileRevScanAcc {
  prev_node: Option<Node>,
  cur_len: u64,
  max_text_len: u64,
  output_mem: u64,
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
      branch_splits: 0,
      batch_idx: BTreeMap::new(),
      batch_lens: HashMap::new(),
      intra_bases: HashSet::new(),
      external_bases: HashMap::new(),
      scanned: Vec::new(),
    }
  }

  fn projected_memory(&self, added: u64, next_max_text: u64, _workers: usize) -> u64 {
    let mandatory_anchors = self.branch_splits;
    let anchor_mem = to_u64(mandatory_anchors)
      .saturating_mul(next_max_text.saturating_add(filerev_chain_box_overhead()));
    self
      .output_mem
      .saturating_add(added)
      .saturating_add(anchor_mem)
  }
}

impl Intake {
  /// Scans single-file revision headers in O(N) using `delta::patched_len` only (zero serial
  /// `delta::apply` on shard 0!) and partitions them into a [`FileRevComposePlan`].
  pub(super) fn scan_filerev_plan<S: Source + ?Sized>(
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
    let initial_prev = if let Some(prev) = extra {
      Some(prev.last.clone())
    } else {
      self.taker.last.clone()
    };
    let mut acc = FileRevScanAcc::new(initial_prev.as_ref());
    let mut at = start_at;
    while acc.scanned.len() < max_items {
      let ok = self.try_scan_filerev_step(
        (payload, store, admission),
        (path, revisions, extra),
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
    let anchor_headroom = max_bytes.saturating_sub(acc.output_mem);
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
    (path, revisions, extra): (&[u8], &Range<usize>, Option<&LinearBatchCursor>),
    acc: &mut FileRevScanAcc,
    at: usize,
    (max_bytes, max_item_bytes, workers): (u64, u64, usize),
  ) -> bool {
    let Ok(Some((revision, place))) = self.frame.placed(payload, revisions, at) else {
      return false;
    };
    let log = Log::File(path);
    if !self.can_batch_linear(log, &revision, &acc.batch_idx, extra, store) {
      return false;
    }
    let Some((base_len, base_identity, base_rebuilt, is_branch_switch, intra_base)) =
      self.resolve_filerev_scan_base(log, &revision, acc, extra, store)
    else {
      return false;
    };
    let Ok(text_len) = delta::patched_len(base_len, revision.data) else {
      return false;
    };
    if text_len > max_item_bytes || text_len > admission.left() {
      return false;
    }
    let Some(place) = whole_place(revision.base, revision.data, place) else {
      return false;
    };
    let based_later = self.frame.based_later(revisions, at);
    let is_last_in_group = at.saturating_add(1) >= revisions.len();
    let added = text_len
      .saturating_add(to_u64(revision.data.len()))
      .saturating_add(to_u64(path.len()))
      .saturating_add(filerev_chain_spec_overhead())
      .saturating_add(if is_branch_switch { base_len } else { 0 });
    let next_max_text = acc.max_text_len.max(text_len);
    if !acc.scanned.is_empty() && acc.projected_memory(added, next_max_text, workers) > max_bytes {
      return false;
    }
    if let Some(node) = intra_base {
      acc.intra_bases.insert(node);
    }
    if !acc.scanned.is_empty() && (is_branch_switch || revision.base == NULL_NODE) {
      acc.branch_splits = acc.branch_splits.saturating_add(1);
    }
    let idx_in_batch = acc.scanned.len();
    acc.batch_idx.insert(revision.node, idx_in_batch);
    acc.batch_lens.insert(revision.node, text_len);
    acc.output_mem = acc.output_mem.saturating_add(added);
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
        base_identity,
        based_later,
        last_on_base: self.frame.last_on_base(revisions, at),
        keep_text: based_later && !is_last_in_group,
        base_rebuilt,
        room_left: admission.left(),
      },
      text_len,
      is_branch_switch,
    });
    true
  }

  /// Resolves a file revision's delta base length and metadata during O(N) header scanning.
  fn resolve_filerev_scan_base(
    &self,
    log: Log<'_>,
    revision: &crate::changegroup::Revision<'_>,
    acc: &mut FileRevScanAcc,
    extra: Option<&LinearBatchCursor>,
    store: &ContentStore,
  ) -> Option<(u64, Option<[u8; 32]>, bool, bool, Option<Node>)> {
    if revision.base == NULL_NODE {
      return Some((0, None, false, false, None));
    }
    if acc.prev_node == Some(revision.base) {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == revision.base && extra.is_none() && acc.batch_idx.is_empty())
        .map(|(_, id)| id);
      return Some((acc.cur_len, id, false, false, None));
    }
    if let Some(&len) = acc.batch_lens.get(&revision.base) {
      return Some((len, None, false, true, Some(revision.base)));
    }
    if let Some(ext) = acc.external_bases.get(&revision.base) {
      return Some((
        to_u64(ext.bytes.len()),
        ext.identity,
        ext.rebuilt,
        true,
        None,
      ));
    }
    let empty_items: &[()] = &[];
    let empty_idx = BTreeMap::new();
    let ext = self.lookup_linear_base(
      log,
      revision,
      (empty_items, &empty_idx, extra),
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
    Some((len, identity, rebuilt, true, None))
  }
}

/// Partitions scanned single-file revisions into strictly linear sub-chains.
fn partition_filerev_subchains(
  scanned: Vec<ScannedFileRev>,
  intra_bases: &HashSet<Node>,
  (workers, max_text_len, max_bytes, has_more): (usize, u64, u64, bool),
) -> Vec<RawFileRevSubchain> {
  let target_chains = target_subchain_count(scanned.len(), workers, max_text_len, max_bytes);
  let max_per_chain = scanned.len().div_ceil(target_chains).max(1);
  let mut subchains: Vec<RawFileRevSubchain> = Vec::with_capacity(target_chains);
  let mut cur: Vec<ScannedFileRev> = Vec::new();
  for item in scanned {
    let force_new = !cur.is_empty()
      && (item.is_branch_switch || item.spec.meta.base == NULL_NODE || cur.len() >= max_per_chain);
    if force_new {
      push_filerev_subchain(&mut subchains, core::mem::take(&mut cur));
    }
    let close_after = intra_bases.contains(&item.spec.meta.node);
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
      .is_some_and(|s| intra_bases.contains(&s.spec.meta.node) || (has_more && s.spec.based_later));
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
