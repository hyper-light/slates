//! Chain-pipelined manifest verification and `SortedRunBuilder` bulk `HgIndex` commit helpers for
//! Mercurial push intake (`W12-A1b`; §4.17.3, R2, R3, R8).
//!
//! Splits manifest batches into anchor-based sub-chains (`ManifestChainWork`) bounded to one disk
//! segment (`store.window() * MANIFEST_SUBCHAIN_FANOUT`) of unpacked text so workers reconstruct
//! intermediate texts in L2-hot reusable buffers and return only tiny stored deltas (~200 B) for
//! non-reset revisions (eliminating per-manifest full-text channel traffic). Commits verified
//! batches through [`BulkIndexBatch`] -> [`HgIndex::flush_bulk_batch`], streaming multi-table
//! batches directly through [`slates_vcs::index::SortedRunBuilder`] instead of per-revision
//! `BTreeMap` tail writes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use slates_vcs::{ContentId, ContentStore};

use super::super::super::commit::{PrehashedBytes, put_prehashed_content};
use super::super::super::held::IndexHeld;
use super::super::super::verify::{Held, LogOf, Unverified, audit};
use super::super::{
  AwaitedSet, CHANGELOG_PATH, Intake, KeptText, MANIFEST_PATH, Refused, Stage, Taker, log_of,
  written_entries_parts,
};
use super::{
  BatchDone, BatchWork, ChangelogDone, FileGroupDone, FileGroupRevDone, FileRevDone,
  LinearBatchCursor, RevMeta, resolve_base_identity,
};
use crate::changegroup::Revision;
use crate::index::{BulkIndexBatch, Log, NONE, NewChangeset, NewRevision, Stored};
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, delta, manifest, node};

/// Derived: minimum sub-chains targeted per compute worker inside one manifest batch (`2`,
/// matching double-buffered worker credits so LPT scheduling avoids tail stragglers; R3).
pub(super) const SUBCHAINS_PER_WORKER: usize = 2;

/// Derived: SplinterDB's target fanout (`engine-structure.md §4`), sizing the deferred
/// `BulkIndexBatch` flush ceiling to one disk-segment run (`8 * store.window()`) so consecutive
/// small batches coalesce into multi-table `SortedRunBuilder` runs instead of sealing single-table
/// tail runs and triggering repeated LSM compactions (R3).
const BULK_FLUSH_FANOUT: u64 = 8;

/// Opening predecessor manifest carried by one [`ManifestChainWork`] chunk, distinguishing a
/// genuine empty manifest from a node-only anchor whose opening branch-switch delta is already
/// pre-encoded (saving a full manifest text clone on every branch-switch chunk boundary).
pub(super) enum ChainAnchor {
  /// Preceding manifest node and full text bytes (linear opening or fallback delta encoding).
  Full(Node, Vec<u8>),
  /// Preceding manifest node id only (branch-switch or null-base opening with pre-encoded delta).
  NodeOnly(Node),
}

impl ChainAnchor {
  /// Preceding manifest node identifier.
  fn node(&self) -> Node {
    match self {
      Self::Full(node, _) | Self::NodeOnly(node) => *node,
    }
  }

  /// Preceding manifest bytes when retained (`None` for [`Self::NodeOnly`]).
  fn bytes(&self) -> Option<&[u8]> {
    match self {
      Self::Full(_, bytes) => Some(bytes.as_slice()),
      Self::NodeOnly(_) => None,
    }
  }
}

/// One revision specification inside a [`ManifestChainWork`] sub-chain.
pub(super) struct ManifestChainSpec {
  pub(super) meta: RevMeta,
  pub(super) place: Range<u64>,
  pub(super) delta: Vec<u8>,
  pub(super) preencoded_delta: Option<Vec<u8>>,
  pub(super) is_full_text: bool,
  pub(super) base_identity: Option<[u8; 32]>,
  pub(super) based_later: bool,
  pub(super) last_on_base: bool,
  pub(super) base_rebuilt: bool,
  pub(super) keep_text: bool,
  pub(super) retain_in_chunk: bool,
  pub(super) drop_base_after: bool,
  pub(super) room_left: u64,
}

/// Self-contained anchor-based manifest sub-chain verified on a worker thread or remote shard
/// using two L2-hot reusable text buffers plus a tiny bounded local base map across intra-chunk
/// branch switches (module docs).
pub struct ManifestChainWork {
  anchor: Option<ChainAnchor>,
  chunk_bases: HashMap<Node, Vec<u8>>,
  specs: Vec<ManifestChainSpec>,
  starting_chain: Option<u64>,
  window: usize,
  total_weight: u64,
}

impl ManifestChainWork {
  /// Constructs one self-contained [`ManifestChainWork`] from anchor materialization.
  pub(super) fn from_composed(
    anchor: Option<ChainAnchor>,
    chunk_bases: HashMap<Node, Vec<u8>>,
    specs: Vec<ManifestChainSpec>,
    starting_chain: Option<u64>,
    window: usize,
    total_weight: u64,
  ) -> Self {
    Self {
      anchor,
      chunk_bases,
      specs,
      starting_chain,
      window,
      total_weight,
    }
  }

  /// Estimated byte cost across all revisions in this sub-chain for LPT load balancing.
  pub(super) fn weight(&self) -> u64 {
    self.total_weight.max(1)
  }

  /// Number of manifests in this sub-chain.
  pub(super) fn spec_len(&self) -> usize {
    self.specs.len()
  }

  /// Iterator over manifest nodes in this sub-chain in exact revision order.
  pub(super) fn spec_nodes(&self) -> impl Iterator<Item = Node> + '_ {
    self.specs.iter().map(|spec| spec.meta.node)
  }

  /// Marks the final manifest in this sub-chain to retain its reconstructed text for the next batch.
  pub(super) fn mark_last_keep_text(&mut self) {
    if let Some(last) = self.specs.last_mut() {
      last.keep_text = true;
    }
  }
}

/// Verified output of one manifest inside [`ManifestChainDone`].
pub(super) struct ManifestChainItemDone {
  meta: RevMeta,
  place: Range<u64>,
  text_len: usize,
  text_identity: [u8; 32],
  delta_base: Node,
  hashed_delta: Option<PrehashedBytes>,
  hashed_text: Option<PrehashedBytes>,
  kept_text: Option<Vec<u8>>,
  written: Vec<(Vec<u8>, Node)>,
  base_identity: Option<[u8; 32]>,
  based_later: bool,
  last_on_base: bool,
  base_rebuilt: bool,
}

/// Verified output of one [`ManifestChainWork`] sub-chain, stopping at the first refusal to
/// preserve exact changegroup refusal precedence.
pub struct ManifestChainDone {
  items: Vec<ManifestChainItemDone>,
  fault: Option<Refused>,
  /// Whether a row keeps another delta than the one sent over the manifest before it (one of parts of lines, which no
  /// row keeps): the chain every later sub-chain was planned from is then not the rows' own.
  chain_diverged: bool,
}

/// Derived: per-item heap struct overhead for one manifest sub-chain specification and result.
pub(super) fn manifest_chain_spec_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<ManifestChainSpec>()
      .saturating_add(core::mem::size_of::<ManifestChainItemDone>()),
  )
}

/// Derived: per-sub-chain container struct overhead.
pub(super) fn manifest_chain_box_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<ManifestChainWork>())
      .saturating_add(core::mem::size_of::<BatchDone>())
      .saturating_add(core::mem::size_of::<ManifestChainDone>()),
  )
}

/// Pure worker function executing one [`ManifestChainWork`] sub-chain in exact revision order
/// using two reusable text buffers and bounded intra-chunk base retention.
pub(super) fn verify_manifest_chain(work: ManifestChainWork) -> ManifestChainDone {
  let mut items = Vec::with_capacity(work.specs.len());
  let mut prev = work.anchor;
  let mut chunk_bases = work.chunk_bases;
  let mut next_buf = Vec::new();
  let mut chain = work.starting_chain;
  let mut chain_diverged = false;
  for mut spec in work.specs {
    let base_node = spec.meta.base;
    let Some(base_slice) = resolve_chain_base(base_node, prev.as_ref(), &chunk_bases) else {
      return chain_fault(items, unknown_manifest_base(spec.meta));
    };
    let mut room = Admission::new(spec.room_left);
    if let Err(fault) = delta::apply_into(base_slice, &spec.delta, &mut next_buf, &mut room) {
      let err = Unverified::Delta {
        log: LogOf::Manifests,
        node: spec.meta.node,
        fault,
      };
      return chain_fault(items, err.into());
    }
    let whole_lines = manifest::rewrites_whole_lines(
      |at| {
        usize::try_from(at)
          .ok()
          .and_then(|index| base_slice.get(index).copied())
      },
      &spec.delta,
    );
    chain_diverged |= !whole_lines && prev.as_ref().is_some_and(|prev| prev.node() == base_node);
    if spec.drop_base_after {
      chunk_bases.remove(&base_node);
    }
    let retain_in_chunk = spec.retain_in_chunk;
    let preencoded = spec.preencoded_delta.take();
    let item = match verify_chain_item(
      spec,
      &next_buf,
      prev.as_ref(),
      (preencoded, whole_lines),
      (&mut chain, work.window),
    ) {
      Ok(item) => item,
      Err(fault) => return chain_fault(items, fault),
    };
    let node = item.meta.node;
    if retain_in_chunk {
      chunk_bases.insert(node, next_buf.clone());
    }
    items.push(item);
    let mut recycle = match prev.take() {
      Some(ChainAnchor::Full(_, buf)) => buf,
      Some(ChainAnchor::NodeOnly(_)) | None => Vec::new(),
    };
    recycle.clear();
    prev = Some(ChainAnchor::Full(
      node,
      core::mem::replace(&mut next_buf, recycle),
    ));
  }
  // The batch ends here for the owner: the next one is planned over this text.
  if chain_diverged && let (Some(last), Some(ChainAnchor::Full(_, text))) = (items.last_mut(), prev)
  {
    last.kept_text = Some(text);
  }
  ManifestChainDone {
    items,
    fault: None,
    chain_diverged,
  }
}

/// Selects the base byte slice for one revision in [`verify_manifest_chain`].
fn resolve_chain_base<'a>(
  base: Node,
  prev: Option<&'a ChainAnchor>,
  chunk_bases: &'a HashMap<Node, Vec<u8>>,
) -> Option<&'a [u8]> {
  if base == NULL_NODE {
    return Some(&[]);
  }
  if let Some(ChainAnchor::Full(node, bytes)) = prev
    && *node == base
  {
    return Some(bytes.as_slice());
  }
  chunk_bases.get(&base).map(Vec::as_slice)
}

/// Builds an `UnknownDeltaBase` refusal for a manifest revision.
fn unknown_manifest_base(meta: RevMeta) -> Refused {
  Unverified::UnknownDeltaBase {
    log: LogOf::Manifests,
    node: meta.node,
    base: meta.base,
  }
  .into()
}

/// Packs an early-stopped [`ManifestChainDone`] carrying `items` verified before `fault`.
fn chain_fault(items: Vec<ManifestChainItemDone>, fault: Refused) -> ManifestChainDone {
  ManifestChainDone {
    items,
    fault: Some(fault),
    chain_diverged: false,
  }
}

/// Verifies one reconstructed manifest text inside a sub-chain: SHA-1DC check, manifest format
/// check, written-entry extraction and path audit, BLAKE3 identity, storage delta encoding, and
/// selective full-text retention (only when needed for whole storage or later delta bases).
/// `whole_lines` says the incoming delta rewrites whole lines of its base.
fn verify_chain_item(
  spec: ManifestChainSpec,
  text: &[u8],
  prev: Option<&ChainAnchor>,
  (preencoded, whole_lines): (Option<Vec<u8>>, bool),
  (chain, window): (&mut Option<u64>, usize),
) -> Result<ManifestChainItemDone, Refused> {
  node::check(&spec.meta.node, &spec.meta.p1, &spec.meta.p2, text).map_err(|fault| {
    Unverified::Node {
      log: LogOf::Manifests,
      node: spec.meta.node,
      fault,
    }
  })?;
  let checked = if spec.meta.base == NULL_NODE || spec.is_full_text {
    manifest::decode(text).map(|_| ())
  } else {
    manifest::validate_delta(text, &spec.delta)
  };
  checked.map_err(|fault| Unverified::Manifest {
    node: spec.meta.node,
    fault,
  })?;
  let written = written_entries_parts(text, spec.meta.base, spec.is_full_text, &spec.delta)
    .map_err(|fault| Unverified::Delta {
      log: LogOf::Manifests,
      node: spec.meta.node,
      fault,
    })?;
  for (path, _) in &written {
    audit(path)?;
  }
  let text_identity = *blake3::hash(text).as_bytes();
  let text_len = text.len();
  let (delta_base, hashed_delta) = encode_chain_delta(
    spec.meta.base,
    whole_lines.then_some(spec.delta),
    prev,
    (text, preencoded),
    window,
  );
  let (hashed_text, kept_text) =
    retain_chain_text(text, hashed_delta.as_ref(), chain, (spec.keep_text, window));
  Ok(ManifestChainItemDone {
    meta: spec.meta,
    place: spec.place,
    text_len,
    text_identity,
    delta_base,
    hashed_delta,
    hashed_text,
    kept_text,
    written,
    base_identity: spec.base_identity,
    based_later: spec.based_later,
    last_on_base: spec.last_on_base,
    base_rebuilt: spec.base_rebuilt,
  })
}

/// Computes and hashes the stored manifest delta against `prev` (reusing the verified incoming
/// delta when `incoming_base == prev.node`, a pre-encoded branch-switch delta when supplied, or
/// running `delta::encode_lines` otherwise). `incoming_delta` is none where it rewrites parts of
/// lines, which no row keeps (`manifest_row`'s rule 1).
fn encode_chain_delta(
  incoming_base: Node,
  incoming_delta: Option<Vec<u8>>,
  prev: Option<&ChainAnchor>,
  (text, preencoded): (&[u8], Option<Vec<u8>>),
  window: usize,
) -> (Node, Option<PrehashedBytes>) {
  let Some(prev) = prev else {
    return (incoming_base, None);
  };
  let prev_node = prev.node();
  if prev_node == incoming_base
    && let Some(incoming_delta) = incoming_delta
  {
    return (
      incoming_base,
      Some(PrehashedBytes::hash_for_store(incoming_delta, window)),
    );
  }
  if let Some(encoded) = preencoded {
    return (
      prev_node,
      Some(PrehashedBytes::hash_for_store(encoded, window)),
    );
  }
  let Some(prev_text) = prev.bytes() else {
    return (incoming_base, None);
  };
  let mut encoded = Vec::new();
  if delta::encode_lines(prev_text, text, &mut encoded).is_ok() {
    return (
      prev_node,
      Some(PrehashedBytes::hash_for_store(encoded, window)),
    );
  }
  (incoming_base, None)
}

/// Retains full manifest bytes only when required: (1) whole-object storage on the first manifest
/// or a delta-chain reset (`grown > text_len`), or (2) `keep_text` / unknown `chain` where the
/// owner shard needs the text for a later delta base or chain check.
fn retain_chain_text(
  text: &[u8],
  hashed_delta: Option<&PrehashedBytes>,
  chain: &mut Option<u64>,
  (keep_text, window): (bool, usize),
) -> (Option<PrehashedBytes>, Option<Vec<u8>>) {
  let text_u64 = to_u64(text.len());
  let Some(hdelta) = hashed_delta else {
    *chain = Some(0);
    return (
      Some(PrehashedBytes::hash_for_store(text.to_vec(), window)),
      None,
    );
  };
  if let Some(current) = *chain {
    let grown = current.saturating_add(to_u64(hdelta.len()));
    if grown > text_u64 {
      *chain = Some(0);
      return (
        Some(PrehashedBytes::hash_for_store(text.to_vec(), window)),
        None,
      );
    }
    *chain = Some(grown);
    let kept = keep_text.then(|| text.to_vec());
    return (None, kept);
  }
  (None, Some(text.to_vec()))
}

/// Resolved delta base for one manifest during sub-chain preparation.
pub(super) struct PrepManifestBase<'a> {
  pub(super) bytes: Cow<'a, [u8]>,
  pub(super) identity: Option<[u8; 32]>,
  pub(super) rebuilt: bool,
}

/// Opening manifest state resolved before preparing a manifest batch: preceding `(node, text)`,
/// its pre-computed BLAKE3 identity and fork-rebuilt flag, and exact `manifest_chain` (P1-1).
pub(super) struct InitialManifestPrep {
  pub(super) prev: Option<(Node, Vec<u8>)>,
  pub(super) prev_identity: Option<[u8; 32]>,
  pub(super) prev_rebuilt: bool,
  pub(super) chain: Option<u64>,
}

/// Result of storing one verified manifest's delta or whole text into `ContentStore`.
struct StoredManifestPut {
  content_id: ContentId,
  stored: Stored,
  stored_bytes: u64,
  next_chain: u64,
  text: Option<Vec<u8>>,
}

impl Intake {
  /// Resolves the opening `(prev_node, prev_text, prev_identity, prev_rebuilt)` and exact
  /// `manifest_chain` before `start` (P1-1).
  pub(super) fn initial_manifest_prep_state(
    &self,
    store: &ContentStore,
    extra: Option<&LinearBatchCursor>,
  ) -> Option<InitialManifestPrep> {
    if let Some(prev) = extra {
      return Some(InitialManifestPrep {
        prev: Some(prev.last.clone()),
        prev_identity: None,
        prev_rebuilt: false,
        chain: prev.ending_chain,
      });
    }
    let (prev, prev_identity, prev_rebuilt) = match self.initial_manifest_prev(store)? {
      Some(init) => (
        Some((init.node, init.text.into_owned())),
        init.identity,
        init.rebuilt,
      ),
      None => (None, None, false),
    };
    let chain = match prev.as_ref() {
      None => Some(0),
      Some(_) => self
        .taker
        .pending_last_manifest
        .map(|(_, _, chain)| chain)
        .or_else(|| {
          self
            .taker
            .fork
            .len(store, Log::Manifest)
            .checked_sub(1)
            .and_then(|rev| self.taker.fork.revision(store, Log::Manifest, rev))
            .map(|row| row.chain)
        }),
    };
    Some(InitialManifestPrep {
      prev,
      prev_identity,
      prev_rebuilt,
      chain,
    })
  }

  /// Checks eligibility for one manifest revision during sub-chain preparation.
  pub(super) fn can_batch_manifest(
    &self,
    revision: &Revision<'_>,
    seen: &BTreeSet<Node>,
    extra: Option<&LinearBatchCursor>,
    store: &ContentStore,
  ) -> bool {
    let extra_has = |node: &Node| extra.is_some_and(|cursor| cursor.seen.contains(node));
    if revision.flags != 0
      || seen.contains(&revision.node)
      || extra_has(&revision.node)
      || self
        .taker
        .seen_revision(Log::Manifest, &revision.node, store)
        .is_some()
      || !self.taker.has_changelog_link(&revision.link, store)
    {
      return false;
    }
    [revision.p1, revision.p2].into_iter().all(|parent| {
      parent == NULL_NODE
        || seen.contains(&parent)
        || extra_has(&parent)
        || self.taker.log_has_node(Log::Manifest, &parent, store)
    })
  }

  /// Resolves a manifest delta base from `extra`, `self.taker.last`, `self.taker.cache`, or `fork`.
  pub(super) fn lookup_external_manifest_base<'a>(
    &'a self,
    base: Node,
    extra: Option<&'a LinearBatchCursor>,
    store: &'a ContentStore,
  ) -> Option<PrepManifestBase<'a>> {
    if let Some(prev) = extra {
      if prev.last.0 == base {
        return Some(PrepManifestBase {
          bytes: Cow::Borrowed(prev.last.1.as_slice()),
          identity: None,
          rebuilt: false,
        });
      }
      if let Some(bytes) = prev.bases.get(&base) {
        return Some(PrepManifestBase {
          bytes: Cow::Borrowed(bytes.as_slice()),
          identity: None,
          rebuilt: false,
        });
      }
      if prev.seen.contains(&base) {
        return None;
      }
    }
    if let Some((node, text)) = &self.taker.last
      && *node == base
    {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == base)
        .map(|(_, id)| id)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(PrepManifestBase {
        bytes: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      });
    }
    if let Some(text) = self.taker.cache.held.get(&base) {
      let id = self
        .taker
        .cache
        .identity(&base)
        .unwrap_or_else(|| *blake3::hash(text).as_bytes());
      return Some(PrepManifestBase {
        bytes: Cow::Borrowed(text.as_slice()),
        identity: Some(id),
        rebuilt: false,
      });
    }
    if self.taker.pending_bulk.is_some() {
      return None;
    }
    let held = IndexHeld::new(&self.taker.fork, store);
    let owned = held.manifest_text(&base)?.into_owned();
    let id = *blake3::hash(&owned).as_bytes();
    Some(PrepManifestBase {
      bytes: Cow::Owned(owned),
      identity: Some(id),
      // Serial `intake_manifest.rs` reads manifest chains window-by-window and never increments
      // `Intaken::rebuilt`; keep bulk compose counts bit-exact with serial.
      rebuilt: false,
    })
  }
}

/// Advances the tracked `manifest_chain` length during preparation when exact (`Some`), or clears
/// it to `None` after a branch-switch manifest whose `delta::encode_lines` size is computed on the
/// worker.
pub(super) fn advance_prep_chain(
  current: Option<u64>,
  base_matches_prev: bool,
  has_prev: bool,
  delta_len: u64,
  text_len: u64,
) -> Option<u64> {
  if !has_prev {
    return Some(0);
  }
  if !base_matches_prev {
    return None;
  }
  let c = current?;
  let grown = c.saturating_add(delta_len);
  Some(if grown <= text_len { grown } else { 0 })
}

// =================================================================================================
// Bulk `SortedRunBuilder` `apply_batch` commit engine
// =================================================================================================

/// Deferred in-memory `Taker` update applied atomically once [`HgIndex::flush_bulk_batch`] succeeds.
enum PendingApply {
  Changelog {
    rev: u32,
    meta: RevMeta,
    place: Range<u64>,
    manifest: Node,
    text_len: usize,
    identity: [u8; 32],
    base: Option<[u8; 32]>,
    bytes_id: ContentId,
    logged: Option<(LogOf, u32)>,
    base_rebuilt: bool,
    last_text: Option<Vec<u8>>,
  },
  Manifest {
    rev: u32,
    meta: RevMeta,
    place: Range<u64>,
    text_len: usize,
    identity: [u8; 32],
    base: Option<[u8; 32]>,
    content_id: ContentId,
    stored_bytes: u64,
    logged: Option<(LogOf, u32)>,
    based_later: bool,
    last_on_base: bool,
    base_rebuilt: bool,
    text: Option<Vec<u8>>,
  },
  OpenFile {
    path: Vec<u8>,
  },
  FileRev {
    file_idx: usize,
    at: usize,
    path: Vec<u8>,
    rev: u32,
    meta: RevMeta,
    place: Range<u64>,
    text_len: usize,
    text_identity: [u8; 32],
    base_identity: Option<[u8; 32]>,
    bytes_id: ContentId,
    block_id: Option<ContentId>,
    logged: Option<(LogOf, u32)>,
    based_later: bool,
    last_on_base: bool,
    base_rebuilt: bool,
    kept_text: Option<Vec<u8>>,
    is_last_in_group: bool,
  },
  FinishFileGroup {
    next_file: usize,
  },
}

/// Staged in-flight `apply_batch` state accumulated before one atomic `flush_bulk_batch` call.
struct BulkApplyState {
  bulk: BulkIndexBatch,
  notes: Vec<PendingApply>,
  admission: Admission,
  batch_identities: BTreeMap<Node, [u8; 32]>,
  staged_revs: HashMap<Node, u32>,
  staged_awaited: AwaitedSet,
  staged_known_cl: HashSet<Node>,
  staged_known_mf: HashSet<Node>,
  next_rev: Option<u32>,
  logged: bool,
  open_path: Option<Vec<u8>>,
  last_manifest: Option<(Node, u32, u64)>,
  last_changelog_text: Option<(Node, Vec<u8>)>,
}

impl BulkApplyState {
  /// Starts a fresh staging state mirroring `taker`'s current admission and log cursor.
  fn new(taker: &Taker, admission: Admission) -> Self {
    Self {
      bulk: BulkIndexBatch::new(),
      notes: Vec::new(),
      admission,
      batch_identities: BTreeMap::new(),
      staged_revs: HashMap::new(),
      staged_awaited: AwaitedSet::default(),
      staged_known_cl: HashSet::new(),
      staged_known_mf: HashSet::new(),
      next_rev: taker.next_rev,
      logged: taker.logged,
      open_path: taker.path.clone(),
      last_manifest: taker.pending_last_manifest,
      last_changelog_text: None,
    }
  }

  /// Resolves `node`'s revision number in `log`, checking uncommitted rows staged in this batch
  /// before `taker`'s `brought`/`known_changesets`/`fork`.
  fn resolve_rev(
    &self,
    taker: &Taker,
    log: Log<'_>,
    node: &Node,
    store: &ContentStore,
  ) -> Option<u32> {
    if *node == NULL_NODE {
      return Some(NONE);
    }
    if let Some(&rev) = self.staged_revs.get(node) {
      return Some(rev);
    }
    taker.resolve_log_rev(log, node, store)
  }

  /// Charges and returns a log-registration note once per log, matching [`Taker::logged_of`].
  fn stage_logged(
    &mut self,
    log: Log<'_>,
    start_rev: u32,
    trial: &mut Admission,
  ) -> Result<Option<(LogOf, u32)>, Refused> {
    if self.logged {
      return Ok(None);
    }
    let named = log_of(log);
    trial.charge_items::<(LogOf, u32)>(1)?;
    if let LogOf::File(path) = &named {
      trial.charge(to_u64(path.len()))?;
    }
    Ok(Some((named, start_rev)))
  }

  /// Resolves a base identity from `known`, earlier items in this batch, or `taker`'s previous
  /// batch / cache, failing closed with [`Unverified::UnknownDeltaBase`] whenever `base` is
  /// non-null and no identity resolves (P1-1).
  fn resolve_required_base(
    &self,
    taker: &Taker,
    log: Log<'_>,
    node: Node,
    base: Node,
    known: Option<[u8; 32]>,
  ) -> Result<Option<[u8; 32]>, Refused> {
    if base == NULL_NODE {
      return Ok(None);
    }
    resolve_base_identity(base, known, &self.batch_identities)
      .or_else(|| taker.fallback_base_identity(&base))
      .map(Some)
      .ok_or_else(|| {
        Unverified::UnknownDeltaBase {
          log: log_of(log),
          node,
          base,
        }
        .into()
      })
  }
}

impl Taker {
  /// Flushes any deferred [`BulkIndexBatch`] accumulated across consecutive `apply_batch` calls
  /// into `self.fork` via [`HgIndex::flush_bulk_pair`], leaving `self.pending_bulk` intact on
  /// refusal so retry or `abandon` remains atomic and leak-free (P1-3).
  pub(in crate::push::intake) fn flush_pending_bulk(
    &mut self,
    store: &mut ContentStore,
  ) -> Result<(), Refused> {
    if self.pending_bulk.is_none() {
      return Ok(());
    }
    let streamed = self
      .fork
      .flush_bulk_pair(store, self.pending_bulk.as_mut(), None)
      .map_err(|err| Refused::Unindexed(err.into()))?;
    self.pending_bulk = None;
    self.pending_file_paths.clear();
    self.pending_last_manifest = None;
    self.intaken.sorted_run_hg_rows = self.intaken.sorted_run_hg_rows.saturating_add(streamed);
    Ok(())
  }

  /// Releases all temporary `ContentStore` holds in any buffered [`BulkIndexBatch`] on abandon.
  pub(in crate::push::intake) fn abort_pending_bulk(&mut self, store: &mut ContentStore) {
    self.pending_file_paths.clear();
    self.pending_last_manifest = None;
    self.last_manifest_chain = None;
    if let Some(bulk) = self.pending_bulk.take() {
      let _ = bulk.abort(store);
    }
  }

  /// Flushes `self.pending_bulk` if `done` references a file path already buffered in
  /// `self.pending_file_paths` (duplicate path in changegroup, distinct from the active open file).
  fn flush_if_duplicate_pending_path(
    &mut self,
    store: &mut ContentStore,
    done: &[BatchDone],
  ) -> Result<(), Refused> {
    if self.pending_file_paths.is_empty() {
      return Ok(());
    }
    let open = self.path.as_deref();
    let has_dup = done.iter().any(|item| match item {
      BatchDone::FileGroup(group) => self.pending_file_paths.contains(&group.path),
      BatchDone::FileRevChain(chain) => chain.items.first().is_some_and(|first| {
        open != Some(first.path.as_slice()) && self.pending_file_paths.contains(&first.path)
      }),
      BatchDone::Changelog(_) | BatchDone::Manifest(_) => false,
    });
    if has_dup {
      self.flush_pending_bulk(store)?;
    }
    Ok(())
  }

  /// Pure prediction of whether applying `notes` will leave at least one cut segment in
  /// `self.cutting.ready`, evaluated BEFORE mutating `Taker`/`Cutting` so any triggered
  /// `flush_bulk_pair` runs atomically first (P1-3).
  fn notes_will_have_ready_segment(&self, notes: &[PendingApply]) -> bool {
    let Some(cutting) = self.cutting.as_ref() else {
      return false;
    };
    if !cutting.ready.is_empty() {
      return true;
    }
    let mut slice = cutting.open.as_ref().map(|open| open.slice.clone());
    let mut text_bytes = cutting.open.as_ref().map_or(0, |open| open.text_bytes);
    for note in notes {
      let (place, stored_bytes) = match note {
        PendingApply::Changelog {
          place, text_len, ..
        }
        | PendingApply::FileRev {
          place, text_len, ..
        } => (place, to_u64(*text_len)),
        PendingApply::Manifest {
          place,
          stored_bytes,
          ..
        } => (place, *stored_bytes),
        PendingApply::OpenFile { .. } | PendingApply::FinishFileGroup { .. } => continue,
      };
      let range = slice.get_or_insert_with(|| place.clone());
      range.end = range.end.max(place.end);
      text_bytes = text_bytes.saturating_add(stored_bytes);
      if range.end.saturating_sub(range.start) >= cutting.slice_bound
        || text_bytes >= cutting.resident_bound
      {
        return true;
      }
    }
    false
  }

  /// Commits a batch of verified [`BatchDone`] results through [`BulkIndexBatch`] (coalescing
  /// across consecutive batches up to `BULK_FLUSH_FANOUT * store.window()` or a segment cut so
  /// manifests and files stream through `SortedRunBuilder`), preserving exact refusal precedence,
  /// admission atomicity, and `ContentStore` hold rollback on error.
  pub(super) fn apply_batch_bulk(
    &mut self,
    store: &mut ContentStore,
    admission: &mut Admission,
    done: Vec<BatchDone>,
  ) -> Result<(), Refused> {
    self.flush_if_duplicate_pending_path(store, &done)?;
    let mut state = BulkApplyState::new(self, *admission);
    let mut deferred_err: Option<Refused> = None;
    let mut stop_resume: Option<(usize, super::FileGroupResume)> = None;
    for item in done {
      let is_last_batch_item = false;
      let res = match item {
        BatchDone::Changelog(res) => match *res {
          Ok(item) => self.stage_changelog(&mut state, store, item, is_last_batch_item),
          Err(err) => {
            deferred_err = Some(err);
            break;
          }
        },
        BatchDone::Manifest(chain) => match self.stage_manifest_chain(&mut state, store, *chain) {
          Ok(ManifestStageOut::Done) => Ok(()),
          Ok(ManifestStageOut::Diverged) => break,
          Ok(ManifestStageOut::Fault(fault)) => {
            deferred_err = Some(fault);
            break;
          }
          Err(err) => Err(err),
        },
        BatchDone::FileGroup(group) => match self.stage_file_group(&mut state, store, *group) {
          Ok(FileGroupStageOut::Done) => Ok(()),
          Ok(FileGroupStageOut::Fault(fault)) => {
            deferred_err = Some(fault);
            break;
          }
          Ok(FileGroupStageOut::Resume(file_idx, resume)) => {
            stop_resume = Some((file_idx, resume));
            break;
          }
          Err(err) => Err(err),
        },
        BatchDone::FileRevChain(chain) => match self.stage_filerev_chain(&mut state, store, *chain)
        {
          Ok(None) => Ok(()),
          Ok(Some(fault)) => {
            deferred_err = Some(fault);
            break;
          }
          Err(err) => Err(err),
        },
      };
      if let Err(err) = res {
        // PastAdmission after staging >= 1 revision commits the already-staged prefix first
        // (matching serial `apply_batch`), whereas store/content refusals abort cleanly.
        if err.past_admission().is_some() && !state.notes.is_empty() {
          deferred_err = Some(err);
          break;
        }
        let _ = state.bulk.abort(store);
        return Err(err);
      }
    }
    let force_flush = deferred_err.is_some() || stop_resume.is_some();
    self.commit_bulk_state(state, store, admission, force_flush)?;
    if let Some((file_idx, resume)) = stop_resume {
      self.restore_file_resume(resume, file_idx, admission.left());
      return Ok(());
    }
    if let Some(err) = deferred_err {
      return Err(err);
    }
    let _ = self.merge_step(store)?;
    Ok(())
  }

  /// Atomically flushes (when a segment will cut, `force_flush` is set, or combined encoded rows
  /// reach `BULK_FLUSH_FANOUT * store.window()`) BEFORE mutating `*admission`, `self.awaited`,
  /// `self.cutting`, `self.pending_bulk`, or applying any [`PendingApply`] note (P1-3).
  fn commit_bulk_state(
    &mut self,
    state: BulkApplyState,
    store: &mut ContentStore,
    admission: &mut Admission,
    force_flush: bool,
  ) -> Result<(), Refused> {
    let BulkApplyState {
      mut bulk,
      notes,
      admission: next_admission,
      batch_identities,
      staged_awaited,
      last_manifest,
      last_changelog_text,
      ..
    } = state;
    let flush_threshold = to_u64(store.window()).saturating_mul(BULK_FLUSH_FANOUT);
    let combined_bytes = self
      .pending_bulk
      .as_ref()
      .map_or(0, BulkIndexBatch::encoded_bytes)
      .saturating_add(bulk.encoded_bytes());
    let should_flush = force_flush
      || combined_bytes >= flush_threshold
      || self.notes_will_have_ready_segment(&notes);
    if should_flush {
      let cur = (!bulk.is_empty()).then_some(&mut bulk);
      if self.pending_bulk.is_some() || cur.is_some() {
        let flushed = self
          .fork
          .flush_bulk_pair(store, self.pending_bulk.as_mut(), cur);
        match flushed {
          Ok(streamed) => {
            self.pending_bulk = None;
            self.pending_file_paths.clear();
            self.pending_last_manifest = None;
            self.intaken.sorted_run_hg_rows =
              self.intaken.sorted_run_hg_rows.saturating_add(streamed);
          }
          Err(err) => {
            let _ = bulk.abort(store);
            return Err(Refused::Unindexed(err.into()));
          }
        }
      }
    } else {
      self.buffer_pending_bulk(bulk, last_manifest, &notes);
    }
    *admission = next_admission;
    self.last_manifest_chain = last_manifest
      .map(|(_, _, chain)| chain)
      .or(self.last_manifest_chain);
    self.awaited.merge_from(staged_awaited);
    for note in notes {
      self.apply_pending_note(note, admission.left());
    }
    if let Some((node, text)) = last_changelog_text
      && let Some((_, old)) = self.last.replace((node, text))
    {
      self.spares.give(old);
    }
    if !batch_identities.is_empty() {
      self.last_batch_identities = batch_identities;
    }
    Ok(())
  }

  /// Appends `bulk` and its file-path/manifest metadata into `self.pending_bulk` (infallible).
  fn buffer_pending_bulk(
    &mut self,
    bulk: BulkIndexBatch,
    last_manifest: Option<(Node, u32, u64)>,
    notes: &[PendingApply],
  ) {
    if !bulk.is_empty() {
      match self.pending_bulk.as_mut() {
        Some(existing) => existing.extend_from(bulk),
        None => self.pending_bulk = Some(bulk),
      }
    }
    if last_manifest.is_some() {
      self.pending_last_manifest = last_manifest;
    }
    for note in notes {
      if let PendingApply::FileRev { path, .. } = note
        && !self.pending_file_paths.contains(path)
      {
        self.pending_file_paths.insert(path.clone());
      }
    }
  }

  /// Applies one infallible in-memory [`PendingApply`] note after `flush_bulk_batch` committed.
  fn apply_pending_note(&mut self, note: PendingApply, room_left: u64) {
    match note {
      PendingApply::Changelog {
        rev,
        meta,
        place,
        manifest,
        text_len,
        identity,
        base,
        bytes_id,
        logged,
        base_rebuilt,
        last_text,
      } => {
        self.next_rev = Some(rev.saturating_add(1));
        self.known_changesets.insert(meta.node, rev);
        self.note_changeset_head(meta.node, meta.p1, meta.p2, manifest);
        self.manifest_of.push((meta.node, manifest));
        self.intaken.changesets.push(meta.node);
        self.note_logged(logged);
        self.brought.insert(meta.node, rev);
        self.note_kept_counts(text_len, base_rebuilt);
        let kept_one = super::super::super::commit::KeptOne {
          rev,
          bytes: bytes_id,
          block: None,
          stored_bytes: to_u64(text_len),
        };
        self.record_kept_text(
          Log::Changelog,
          CHANGELOG_PATH,
          meta.node,
          (identity, to_u64(text_len), base, place),
          (Some(kept_one), rev),
        );
        self.last_identity = Some((meta.node, identity));
        if let Some(text) = last_text
          && let Some((_, old)) = self.last.replace((meta.node, text))
        {
          self.spares.give(old);
        }
        if let Stage::Changelog(at) = self.stage {
          self.stage = Stage::Changelog(at.saturating_add(1));
        }
      }
      PendingApply::Manifest {
        rev,
        meta,
        place,
        text_len,
        identity,
        base,
        content_id,
        stored_bytes,
        logged,
        based_later,
        last_on_base,
        base_rebuilt,
        text,
      } => {
        self.next_rev = Some(rev.saturating_add(1));
        self.note_logged(logged);
        self.brought.insert(meta.node, rev);
        self.known_manifests.insert(meta.node);
        self.note_kept_counts(text_len, base_rebuilt);
        let kept_one = super::super::super::commit::KeptOne {
          rev,
          bytes: content_id,
          block: None,
          stored_bytes,
        };
        self.record_kept_text(
          Log::Manifest,
          MANIFEST_PATH,
          meta.node,
          (identity, to_u64(text_len), base, place),
          (Some(kept_one), rev),
        );
        self.advance_manifest_base_cache(
          meta,
          identity,
          text,
          (based_later, last_on_base, room_left),
        );
        if let Stage::Manifests(at) = self.stage {
          self.stage = Stage::Manifests(at.saturating_add(1));
        }
      }
      PendingApply::OpenFile { path } => {
        self.path = Some(path);
      }
      PendingApply::FileRev {
        file_idx,
        at,
        path,
        rev,
        meta,
        place,
        text_len,
        text_identity,
        base_identity,
        bytes_id,
        block_id,
        logged,
        based_later,
        last_on_base,
        base_rebuilt,
        kept_text,
        is_last_in_group,
      } => {
        self.next_rev = Some(rev.saturating_add(1));
        self.note_logged(logged);
        self.brought.insert(meta.node, rev);
        self.positions.insert(meta.node, at);
        self.awaited.remove(&path, &meta.node);
        self.note_kept_counts(text_len, base_rebuilt);
        let kept_one = super::super::super::commit::KeptOne {
          rev,
          bytes: bytes_id,
          block: block_id,
          stored_bytes: to_u64(text_len),
        };
        let log = Log::File(&path);
        self.record_kept_text(
          log,
          &path,
          meta.node,
          (text_identity, to_u64(text_len), base_identity, place),
          (Some(kept_one), rev),
        );
        if is_last_in_group {
          self.enter(Stage::Files {
            file: file_idx.saturating_add(1),
            at: 0,
          });
        } else {
          self.note_active_file_base(meta.base, meta.node, (based_later, last_on_base, false));
          self.advance_file_base_cache(
            meta,
            text_identity,
            kept_text,
            (based_later, last_on_base, room_left),
          );
          self.stage = Stage::Files {
            file: file_idx,
            at: at.saturating_add(1),
          };
        }
      }
      PendingApply::FinishFileGroup { next_file } => {
        self.enter(Stage::Files {
          file: next_file,
          at: 0,
        });
      }
    }
  }

  /// Updates `intaken.{kept, bytes, longest_step_bytes, rebuilt}` for one committed revision.
  fn note_kept_counts(&mut self, text_len: usize, base_rebuilt: bool) {
    let len_u64 = to_u64(text_len);
    self.intaken.kept = self.intaken.kept.saturating_add(1);
    self.intaken.bytes = self.intaken.bytes.saturating_add(len_u64);
    self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(len_u64);
    if base_rebuilt {
      self.intaken.rebuilt = self.intaken.rebuilt.saturating_add(1);
    }
  }

  /// Updates `self.last`, `self.last_identity`, and `self.cache` after committing one manifest.
  fn advance_manifest_base_cache(
    &mut self,
    meta: RevMeta,
    identity: [u8; 32],
    text: Option<Vec<u8>>,
    (based_later, last_on_base, room_left): (bool, bool, u64),
  ) {
    if last_on_base {
      self.cache.release(&meta.base, &mut self.spares);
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
    self.last_identity = Some((meta.node, identity));
    self.last_later = based_later;
    self.last = text.map(|bytes| (meta.node, bytes));
  }

  /// Updates `self.last`, `self.last_identity`, and `self.cache` after committing one file rev.
  fn advance_file_base_cache(
    &mut self,
    meta: RevMeta,
    identity: [u8; 32],
    kept_text: Option<Vec<u8>>,
    (based_later, last_on_base, room_left): (bool, bool, u64),
  ) {
    if last_on_base {
      self.cache.release(&meta.base, &mut self.spares);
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
    self.last_identity = Some((meta.node, identity));
    self.last_later = based_later;
    self.last = kept_text.map(|bytes| (meta.node, bytes));
  }

  /// Stages one verified [`ChangelogDone`] into `state`.
  fn stage_changelog(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    done: ChangelogDone,
    _keep_text: bool,
  ) -> Result<(), Refused> {
    let mut trial = state.admission;
    trial.charge_items::<(Node, Node)>(2)?;
    if !self.known_changesets.contains_key(&done.meta.node)
      && !state.staged_known_cl.contains(&done.meta.node)
    {
      trial.charge_items::<(Node, u32)>(1)?;
    }
    let rev = state
      .next_rev
      .unwrap_or_else(|| self.fork.len(store, Log::Changelog));
    let logged = state.stage_logged(Log::Changelog, rev, &mut trial)?;
    trial.charge_items::<(Node, u32)>(1)?;
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(CHANGELOG_PATH.len()))?;
    let p1 = state
      .resolve_rev(self, Log::Changelog, &done.meta.p1, store)
      .ok_or_else(|| {
        Refused::Unindexed(crate::index::Refused::MissingParent { node: done.meta.p1 }.into())
      })?;
    let p2 = state
      .resolve_rev(self, Log::Changelog, &done.meta.p2, store)
      .ok_or_else(|| {
        Refused::Unindexed(crate::index::Refused::MissingParent { node: done.meta.p2 }.into())
      })?;
    let base = state.resolve_required_base(
      self,
      Log::Changelog,
      done.meta.node,
      done.meta.base,
      done.base_identity,
    )?;
    let bytes_id = put_prehashed_content(store, done.hashed.as_ref())?;
    state.bulk.note_put_hold(bytes_id);
    let text_len = done.hashed.len();
    let identity = done.hashed.identity().0;
    state
      .bulk
      .push_changeset(
        store.window(),
        rev,
        p1,
        p2,
        NewChangeset {
          node: done.meta.node,
          p1: done.meta.p1,
          p2: done.meta.p2,
          flags: 0,
          len: to_u64(text_len),
          text: bytes_id,
          manifest: done.manifest,
          closed: done.closed,
          branch: &done.branch,
        },
      )
      .map_err(|err| Refused::Unindexed(err.into()))?;
    state.admission = trial;
    state.next_rev = Some(rev.saturating_add(1));
    state.logged = true;
    state.staged_revs.insert(done.meta.node, rev);
    state.staged_known_cl.insert(done.meta.node);
    state.batch_identities.insert(done.meta.node, identity);
    state.last_changelog_text = Some((done.meta.node, done.hashed.into_bytes()));
    state.notes.push(PendingApply::Changelog {
      rev,
      meta: done.meta,
      place: done.place,
      manifest: done.manifest,
      text_len,
      identity,
      base,
      bytes_id,
      logged,
      base_rebuilt: done.base_rebuilt,
      last_text: None,
    });
    Ok(())
  }

  /// Stages every verified manifest inside `chain`, saying whether the sub-chains after it may be staged
  /// ([`ManifestStageOut`]).
  fn stage_manifest_chain(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    chain: ManifestChainDone,
  ) -> Result<ManifestStageOut, Refused> {
    for item in chain.items {
      self.stage_manifest_item(state, store, item)?;
    }
    Ok(match chain.fault {
      Some(fault) => ManifestStageOut::Fault(fault),
      None if chain.chain_diverged => ManifestStageOut::Diverged,
      None => ManifestStageOut::Done,
    })
  }

  /// Stages one verified manifest item into `state`, selecting delta vs whole storage identically
  /// to `HgIndex::kept_as`.
  fn stage_manifest_item(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    item: ManifestChainItemDone,
  ) -> Result<(), Refused> {
    let mut trial = state.admission;
    let awaited =
      self.filter_awaited_bulk(item.written, &state.staged_awaited, (store, &mut trial))?;
    let rev = state
      .next_rev
      .unwrap_or_else(|| self.fork.len(store, Log::Manifest));
    let logged = state.stage_logged(Log::Manifest, rev, &mut trial)?;
    trial.charge_items::<(Node, u32)>(1)?;
    if !self.known_manifests.contains(&item.meta.node)
      && !state.staged_known_mf.contains(&item.meta.node)
    {
      trial.charge_items::<Node>(1)?;
    }
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(MANIFEST_PATH.len()))?;
    let p1 = state
      .resolve_rev(self, Log::Manifest, &item.meta.p1, store)
      .ok_or_else(|| {
        Refused::Unindexed(crate::index::Refused::MissingParent { node: item.meta.p1 }.into())
      })?;
    let p2 = state
      .resolve_rev(self, Log::Manifest, &item.meta.p2, store)
      .ok_or_else(|| {
        Refused::Unindexed(crate::index::Refused::MissingParent { node: item.meta.p2 }.into())
      })?;
    let link = self
      .resolve_link_rev(&item.meta.link, store)
      .ok_or_else(|| {
        Refused::Unindexed(
          crate::index::Refused::MissingLink {
            node: item.meta.link,
          }
          .into(),
        )
      })?;
    let base = state.resolve_required_base(
      self,
      Log::Manifest,
      item.meta.node,
      item.meta.base,
      item.base_identity,
    )?;
    let StoredManifestPut {
      content_id,
      stored,
      stored_bytes,
      next_chain,
      text,
    } = self.put_manifest_content(
      state,
      store,
      rev,
      item.text_len,
      item.delta_base,
      (item.hashed_delta, item.hashed_text, item.kept_text),
    )?;
    state.bulk.note_put_hold(content_id);
    state
      .bulk
      .push_revision(
        store.window(),
        Log::Manifest,
        rev,
        (p1, p2, link),
        NewRevision {
          node: item.meta.node,
          p1: item.meta.p1,
          p2: item.meta.p2,
          link: item.meta.link,
          flags: 0,
          len: to_u64(item.text_len),
          bytes: content_id,
          block: None,
        },
        stored,
      )
      .map_err(|err| Refused::Unindexed(err.into()))?;
    state.admission = trial;
    state.next_rev = Some(rev.saturating_add(1));
    state.logged = true;
    state.staged_revs.insert(item.meta.node, rev);
    state.staged_known_mf.insert(item.meta.node);
    state.staged_awaited.extend_pairs(awaited);
    state
      .batch_identities
      .insert(item.meta.node, item.text_identity);
    state.last_manifest = Some((item.meta.node, rev, next_chain));
    state.notes.push(PendingApply::Manifest {
      rev,
      meta: item.meta,
      place: item.place,
      text_len: item.text_len,
      identity: item.text_identity,
      base,
      content_id,
      stored_bytes,
      logged,
      based_later: item.based_later,
      last_on_base: item.last_on_base,
      base_rebuilt: item.base_rebuilt,
      text,
    });
    Ok(())
  }

  /// Stores one verified manifest's chosen delta or whole object into `store`.
  fn put_manifest_content(
    &self,
    state: &BulkApplyState,
    store: &mut ContentStore,
    rev: u32,
    text_len: usize,
    delta_base: Node,
    (hashed_delta, hashed_text, kept_text): (
      Option<PrehashedBytes>,
      Option<PrehashedBytes>,
      Option<Vec<u8>>,
    ),
  ) -> Result<StoredManifestPut, Refused> {
    let text_u64 = to_u64(text_len);
    let prev_info = if rev == 0 {
      None
    } else {
      state.last_manifest.or_else(|| {
        let prev_rev = rev.saturating_sub(1);
        self
          .fork
          .revision(store, Log::Manifest, prev_rev)
          .map(|row| (row.node, prev_rev, row.chain))
      })
    };
    if let (Some((prev_node, prev_rev, prev_chain)), Some(hdelta)) = (prev_info, hashed_delta)
      && prev_node == delta_base
    {
      let delta_len = to_u64(hdelta.len());
      let grown = prev_chain.saturating_add(delta_len);
      if grown <= text_u64 {
        let id = put_prehashed_content(store, hdelta.as_ref())?;
        let text = kept_text.or_else(|| hashed_text.map(PrehashedBytes::into_bytes));
        return Ok(StoredManifestPut {
          content_id: id,
          stored: (prev_rev, delta_len, grown),
          stored_bytes: delta_len,
          next_chain: grown,
          text,
        });
      }
    }
    let whole = match hashed_text {
      Some(prehashed) => prehashed,
      None => {
        let bytes = kept_text
          .ok_or_else(|| Refused::Unindexed(crate::index::Refused::Unread { rev }.into()))?;
        PrehashedBytes::hash_for_store(bytes, store.window())
      }
    };
    let id = put_prehashed_content(store, whole.as_ref())?;
    let text = Some(whole.into_bytes());
    Ok(StoredManifestPut {
      content_id: id,
      stored: (NONE, 0, 0),
      stored_bytes: text_u64,
      next_chain: 0,
      text,
    })
  }

  /// Filters pre-extracted manifest written entries against `self.fork`, `self.awaited`, and
  /// `staged_awaited` within `trial`, charging admission identically to `filter_awaited_written`.
  fn filter_awaited_bulk(
    &self,
    written: Vec<(Vec<u8>, Node)>,
    staged_awaited: &AwaitedSet,
    (store, admission): (&ContentStore, &mut Admission),
  ) -> Result<Vec<(Vec<u8>, Node)>, Refused> {
    let mut working = *admission;
    working.charge_items::<(Vec<u8>, Node)>(written.len())?;
    let mut awaited = Vec::new();
    let existing = self.awaited.len().saturating_add(staged_awaited.len());
    for (path, node) in written {
      let held =
        !self.repo_empty_at_start && self.fork.rev(store, Log::File(&path), &node).is_some();
      if held || self.awaited.contains(&path, &node) || staged_awaited.contains(&path, &node) {
        continue;
      }
      if to_u64(existing.saturating_add(awaited.len())) >= self.bringing {
        return Err(Unverified::MissingFile { path, node }.into());
      }
      admission.charge_items::<(Vec<u8>, Node)>(1)?;
      admission.charge(to_u64(path.len()))?;
      awaited.push((path, node));
    }
    Ok(awaited)
  }

  /// Stages one verified [`FileGroupDone`] into `state`.
  fn stage_file_group(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    group: FileGroupDone,
  ) -> Result<FileGroupStageOut, Refused> {
    let mut trial = state.admission;
    if state.open_path.is_none() {
      self.charge_open_file_path(&group.path, &mut trial)?;
      state.admission = trial;
      state.open_path = Some(group.path.clone());
      state.notes.push(PendingApply::OpenFile {
        path: group.path.clone(),
      });
    }
    let log = Log::File(&group.path);
    let mut next_rev = state.next_rev.unwrap_or_else(|| {
      if self.log_empty_at_start(log) {
        0
      } else {
        self.fork.len(store, log)
      }
    });
    let mut file_revs: HashMap<Node, u32> = HashMap::with_capacity(group.revs.len());
    for rev in group.revs {
      self.stage_file_group_rev(
        state,
        store,
        (group.file_idx, &group.path, &mut next_rev, &mut file_revs),
        rev,
      )?;
    }
    if let Some(fault) = group.fault {
      return Ok(FileGroupStageOut::Fault(fault));
    }
    if let Some(resume) = group.resume {
      return Ok(FileGroupStageOut::Resume(group.file_idx, resume));
    }
    state.open_path = None;
    state.next_rev = None;
    state.logged = false;
    state.staged_revs.clear();
    state.notes.push(PendingApply::FinishFileGroup {
      next_file: group.file_idx.saturating_add(1),
    });
    Ok(FileGroupStageOut::Done)
  }

  /// Stages one revision inside [`Self::stage_file_group`].
  fn stage_file_group_rev(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    (file_idx, path, next_rev, file_revs): (usize, &[u8], &mut u32, &mut HashMap<Node, u32>),
    rev: FileGroupRevDone,
  ) -> Result<(), Refused> {
    let log = Log::File(path);
    let mut trial = state.admission;
    let assigned = *next_rev;
    let logged = state.stage_logged(log, assigned, &mut trial)?;
    trial.charge_items::<(Node, u32)>(1)?;
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(path.len()))?;
    let p1 = resolve_file_parent(self, log, &rev.stored_p1, file_revs, store)?;
    let p2 = resolve_file_parent(self, log, &rev.stored_p2, file_revs, store)?;
    let link = self
      .resolve_link_rev(&rev.meta.link, store)
      .ok_or_else(|| {
        Refused::Unindexed(
          crate::index::Refused::MissingLink {
            node: rev.meta.link,
          }
          .into(),
        )
      })?;
    if rev.meta.base != NULL_NODE && rev.base_identity.is_none() {
      return Err(
        Unverified::UnknownDeltaBase {
          log: log_of(log),
          node: rev.meta.node,
          base: rev.meta.base,
        }
        .into(),
      );
    }
    let block_id = rev
      .hashed_block
      .as_ref()
      .map(|block| put_prehashed_content(store, block.as_ref()))
      .transpose()?;
    if let Some(id) = block_id {
      state.bulk.note_put_hold(id);
    }
    let bytes_id = put_prehashed_content(store, rev.hashed_bytes.as_ref())?;
    state.bulk.note_put_hold(bytes_id);
    state
      .bulk
      .push_revision(
        store.window(),
        log,
        assigned,
        (p1, p2, link),
        NewRevision {
          node: rev.meta.node,
          p1: rev.stored_p1,
          p2: rev.stored_p2,
          link: rev.meta.link,
          flags: 0,
          len: to_u64(rev.text_len),
          bytes: bytes_id,
          block: block_id,
        },
        (NONE, 0, 0),
      )
      .map_err(|err| Refused::Unindexed(err.into()))?;
    state.admission = trial;
    *next_rev = assigned.saturating_add(1);
    state.next_rev = Some(*next_rev);
    state.logged = true;
    file_revs.insert(rev.meta.node, assigned);
    state.notes.push(PendingApply::FileRev {
      file_idx,
      at: rev.at,
      path: path.to_vec(),
      rev: assigned,
      meta: rev.meta,
      place: rev.place,
      text_len: rev.text_len,
      text_identity: rev.text_identity,
      base_identity: rev.base_identity,
      bytes_id,
      block_id,
      logged,
      based_later: false,
      last_on_base: false,
      base_rebuilt: false,
      kept_text: None,
      is_last_in_group: false,
    });
    Ok(())
  }

  /// Stages every verified file revision inside `chain`, returning `Ok(Some(fault))` if the
  /// sub-chain stopped at a refusal after staging all valid preceding revisions.
  fn stage_filerev_chain(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    chain: super::compose_plan::FileRevChainDone,
  ) -> Result<Option<Refused>, Refused> {
    for item in chain.items {
      self.stage_file_rev(state, store, item)?;
    }
    Ok(chain.fault)
  }

  /// Stages one verified [`FileRevDone`] into `state`.
  fn stage_file_rev(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    done: FileRevDone,
  ) -> Result<(), Refused> {
    let mut trial = state.admission;
    if state.open_path.is_none() {
      self.charge_open_file_path(&done.path, &mut trial)?;
      state.admission = trial;
      state.open_path = Some(done.path.clone());
      state.notes.push(PendingApply::OpenFile {
        path: done.path.clone(),
      });
    }
    let log = Log::File(&done.path);
    let rev = state.next_rev.unwrap_or_else(|| {
      if self.log_empty_at_start(log) {
        0
      } else {
        self.fork.len(store, log)
      }
    });
    let mut trial = state.admission;
    let logged = state.stage_logged(log, rev, &mut trial)?;
    trial.charge_items::<(Node, u32)>(1)?;
    trial.charge_items::<KeptText>(1)?;
    trial.charge(to_u64(done.path.len()))?;
    let p1 = state
      .resolve_rev(self, log, &done.stored_p1, store)
      .ok_or_else(|| {
        Refused::Unindexed(
          crate::index::Refused::MissingParent {
            node: done.stored_p1,
          }
          .into(),
        )
      })?;
    let p2 = state
      .resolve_rev(self, log, &done.stored_p2, store)
      .ok_or_else(|| {
        Refused::Unindexed(
          crate::index::Refused::MissingParent {
            node: done.stored_p2,
          }
          .into(),
        )
      })?;
    let link = self
      .resolve_link_rev(&done.meta.link, store)
      .ok_or_else(|| {
        Refused::Unindexed(
          crate::index::Refused::MissingLink {
            node: done.meta.link,
          }
          .into(),
        )
      })?;
    let base_identity = state.resolve_required_base(
      self,
      log,
      done.meta.node,
      done.meta.base,
      done.base_identity,
    )?;
    let block_id = done
      .hashed_block
      .as_ref()
      .map(|block| put_prehashed_content(store, block.as_ref()))
      .transpose()?;
    if let Some(id) = block_id {
      state.bulk.note_put_hold(id);
    }
    let bytes_id = put_prehashed_content(store, done.hashed_bytes.as_ref())?;
    state.bulk.note_put_hold(bytes_id);
    state
      .bulk
      .push_revision(
        store.window(),
        log,
        rev,
        (p1, p2, link),
        NewRevision {
          node: done.meta.node,
          p1: done.stored_p1,
          p2: done.stored_p2,
          link: done.meta.link,
          flags: 0,
          len: to_u64(done.text_len),
          bytes: bytes_id,
          block: block_id,
        },
        (NONE, 0, 0),
      )
      .map_err(|err| Refused::Unindexed(err.into()))?;
    let kept_text = if done.keep_text && !done.is_last_in_group {
      done
        .kept_text
        .or_else(|| Some(done.hashed_bytes.into_bytes()))
    } else {
      None
    };
    state.admission = trial;
    state
      .batch_identities
      .insert(done.meta.node, done.text_identity);
    if done.is_last_in_group {
      state.open_path = None;
      state.next_rev = None;
      state.logged = false;
      state.staged_revs.clear();
      state.batch_identities.clear();
    } else {
      state.next_rev = Some(rev.saturating_add(1));
      state.logged = true;
      state.staged_revs.insert(done.meta.node, rev);
    }
    state.notes.push(PendingApply::FileRev {
      file_idx: done.file_idx,
      at: done.at,
      path: done.path,
      rev,
      meta: done.meta,
      place: done.place,
      text_len: done.text_len,
      text_identity: done.text_identity,
      base_identity,
      bytes_id,
      block_id,
      logged,
      based_later: done.based_later,
      last_on_base: done.last_on_base,
      base_rebuilt: done.base_rebuilt,
      kept_text,
      is_last_in_group: done.is_last_in_group,
    });
    Ok(())
  }
}

/// Outcome of staging one [`ManifestChainDone`] inside [`Taker::apply_batch_bulk`].
enum ManifestStageOut {
  /// Every manifest staged over the chain its batch was planned from.
  Done,
  /// Every manifest staged, the rows' chain no longer the one planned ([`ManifestChainDone::chain_diverged`]): a later
  /// sub-chain's worker may have kept no text for a manifest the rows need whole, so the batch ends here and the
  /// manifests past it are planned again.
  Diverged,
  /// Every manifest before a refusal staged.
  Fault(Refused),
}

/// Outcome of staging one [`FileGroupDone`] inside [`Taker::apply_batch_bulk`].
enum FileGroupStageOut {
  Done,
  Fault(Refused),
  Resume(usize, super::FileGroupResume),
}

/// Resolves a file revision's parent node against `file_revs` first, then `taker`.
fn resolve_file_parent(
  taker: &Taker,
  log: Log<'_>,
  parent: &Node,
  file_revs: &HashMap<Node, u32>,
  store: &ContentStore,
) -> Result<u32, Refused> {
  if *parent == NULL_NODE {
    return Ok(NONE);
  }
  if let Some(&rev) = file_revs.get(parent) {
    return Ok(rev);
  }
  taker.resolve_log_rev(log, parent, store).ok_or_else(|| {
    Refused::Unindexed(crate::index::Refused::MissingParent { node: *parent }.into())
  })
}

#[cfg(test)]
mod chain_tests {
  //! A pushed line of manifests one of whose deltas rewrites part of a line: its row keeps another delta than the one
  //! sent, longer or shorter, so the chain a batch's plan measures by what was sent is not the rows' own. The stepped
  //! intake, which decides each row on the rows before it, is the oracle.

  use core::ops::Range;

  use slates_vcs::ContentStore;

  use crate::changegroup::{self, Revision};
  use crate::index::{HgIndex, Log};
  use crate::push::intake::{
    BatchDone, BatchWork, Intake, Intaken, NextBatchCursor, StageTag, Stepped, verify_batch_item,
  };
  use crate::push::made::CHANGEGROUP_VERSION;
  use crate::pushkey::encode_hex;
  use crate::{Admission, NULL_NODE, Node, delta, node};

  /// Shape: the files every manifest lists, each at one of two revisions the repository holds.
  const FILES: usize = 8;

  /// Shape: a manifest's line, its path padded to make it so: a manifest is 800 bytes, and a hunk of so many lines 12
  /// and 100 a line, so a chain's bound is read off a line's hunks.
  const LINE: usize = 100;

  /// Format: a line's node in hex.
  const DIGITS: usize = 40;

  /// Shape: the texts of a file's two revisions.
  const TEXTS: [&[u8]; 2] = [b"one\n", b"two\n"];

  /// Which of its two revisions each file is at.
  type Tree = [usize; FILES];

  /// A manifest sent as one hunk over the one before it: the bytes the hunk rewrites, and the files it moves to their
  /// other revision.
  type Sent = (Range<usize>, Range<usize>);

  fn path(file: usize) -> String {
    format!("{file:0>width$}", width = LINE - DIGITS - 2)
  }

  fn file_node(revision: usize) -> Node {
    node::compute(&NULL_NODE, &NULL_NODE, TEXTS[revision]).unwrap()
  }

  fn manifest_text(tree: &Tree) -> Vec<u8> {
    let mut text = Vec::new();
    for (file, revision) in tree.iter().enumerate() {
      text.extend_from_slice(path(file).as_bytes());
      text.push(0);
      encode_hex(&file_node(*revision), &mut text);
      text.push(b'\n');
    }
    text
  }

  /// `files` moved by a hunk of their lines whole, as a line differ sends them.
  fn lines(files: Range<usize>) -> Sent {
    (files.start * LINE..files.end * LINE, files)
  }

  /// `file` moved by a hunk of its node's digits alone, 60 bytes shorter than its line's.
  fn digits(file: usize) -> Sent {
    let ends = (file + 1) * LINE - 1;
    (ends - DIGITS..ends, file..file + 1)
  }

  /// `file` moved by a hunk of every line up to its own past the manifest's first byte, longer than its line's.
  fn from_the_second_byte(file: usize) -> Sent {
    (1..(file + 1) * LINE, file..file + 1)
  }

  /// Appends a revision with one parent, whole where its base is none.
  fn put(link: Node, (node, p1, base): (Node, Node, Node), data: &[u8], out: &mut Vec<u8>) {
    let revision = Revision {
      node,
      p1,
      p2: NULL_NODE,
      base,
      link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data,
      sidedata: None,
    };
    if base == NULL_NODE {
      changegroup::put_revision_whole(&revision, CHANGEGROUP_VERSION, out).unwrap();
    } else {
      changegroup::put_revision(&revision, CHANGEGROUP_VERSION, out).unwrap();
    }
  }

  /// A changegroup's changelog and manifests as they are made.
  #[derive(Default)]
  struct Made {
    changelog: Vec<u8>,
    manifests: Vec<u8>,
  }

  impl Made {
    /// Adds a changeset on `tip`, a changeset and its manifest, whose manifest is `text`, sent as `hunks` over the tip's
    /// or whole. It and its manifest.
    fn commit(&mut self, tip: (Node, Node), text: &[u8], hunks: Option<&[u8]>) -> (Node, Node) {
      let manifest = node::compute(&tip.1, &NULL_NODE, text).unwrap();
      let mut entry = Vec::new();
      encode_hex(&manifest, &mut entry);
      entry.extend_from_slice(b"\nada\n0 0\n\na change");
      let changeset = node::compute(&tip.0, &NULL_NODE, &entry).unwrap();
      put(
        changeset,
        (changeset, tip.0, NULL_NODE),
        &entry,
        &mut self.changelog,
      );
      let base = if hunks.is_some() { tip.1 } else { NULL_NODE };
      let data = hunks.unwrap_or(text);
      put(
        changeset,
        (manifest, tip.1, base),
        data,
        &mut self.manifests,
      );
      (changeset, manifest)
    }

    /// Its bytes, `files` its file groups.
    fn with_files(mut self, files: &[u8]) -> Vec<u8> {
      changegroup::put_end(&mut self.changelog);
      changegroup::put_end(&mut self.manifests);
      let mut out = [self.changelog, self.manifests].concat();
      changegroup::put_end(&mut out);
      out.extend_from_slice(files);
      changegroup::put_end(&mut out);
      out
    }
  }

  /// The changegroup of a first changeset, every file at its first revision and both brought; that of the line `sent` on
  /// it; and every manifest's text.
  fn pushes(sent: &[Sent]) -> ([Vec<u8>; 2], Vec<Vec<u8>>) {
    let mut tree: Tree = [0; FILES];
    let mut texts = vec![manifest_text(&tree)];
    let mut first = Made::default();
    let mut tip = first.commit((NULL_NODE, NULL_NODE), &texts[0], None);
    let mut files = Vec::new();
    for file in 0..FILES {
      changegroup::put_name(path(file).as_bytes(), &mut files).unwrap();
      for (revision, text) in TEXTS.iter().enumerate() {
        let whole = (file_node(revision), NULL_NODE, NULL_NODE);
        put(tip.0, whole, text, &mut files);
      }
      changegroup::put_end(&mut files);
    }
    let mut line = Made::default();
    for (hunk, moved) in sent {
      for file in moved.clone() {
        tree[file] = 1 - tree[file];
      }
      let text = manifest_text(&tree);
      let mut hunks = Vec::new();
      let rewritten = delta::Hunk {
        start: u32::try_from(hunk.start).unwrap(),
        end: u32::try_from(hunk.end).unwrap(),
        data: &text[hunk.clone()],
      };
      delta::encode_hunk(&rewritten, &mut hunks).unwrap();
      tip = line.commit(tip, &text, Some(&hunks));
      texts.push(text);
    }
    ([first.with_files(&files), line.with_files(&[])], texts)
  }

  /// A batch whose work is done: the cursor it was prepared from, what its workers made, and the cursor past it.
  struct Verified {
    from: Option<NextBatchCursor>,
    done: Vec<BatchDone>,
    next: Option<NextBatchCursor>,
  }

  fn verified(
    from: Option<NextBatchCursor>,
    (work, next): (Vec<BatchWork>, Option<NextBatchCursor>),
  ) -> Verified {
    Verified {
      from,
      done: work.into_iter().map(verify_batch_item).collect(),
      next,
    }
  }

  /// What taking a push in batches cost beside them.
  #[derive(Debug, Default, PartialEq, Eq)]
  struct Cost {
    /// Batches verified ahead and thrown away, the intake not where their cursor has it.
    thrown_away: usize,
    /// Manifests taken a step at a time.
    stepped: usize,
  }

  /// Takes `payload` into `index`, which becomes the fork: in batches within `limits`, each verified while the one before
  /// it is still to be applied, as a push's workers are fed, or a step at a time where there are none.
  fn take(
    (index, store): (&mut HgIndex, &mut ContentStore),
    payload: &[u8],
    limits: Option<(u64, usize, usize)>,
  ) -> (Intaken, Cost) {
    let mut room = Admission::new(u64::MAX);
    let mut taking =
      Intake::begin((CHANGEGROUP_VERSION, payload), index, store, &mut room).unwrap();
    let mut ahead: Option<Verified> = None;
    let mut cost = Cost::default();
    loop {
      while taking.step_merge(store).unwrap() {}
      let mut batch = ahead.take();
      let from = batch.as_ref().and_then(|batch| batch.from.as_ref());
      if from.is_some_and(|cursor| !taking.matches_cursor(cursor)) {
        batch = None;
        cost.thrown_away += 1;
      }
      let batch = batch.or_else(|| {
        let planned = taking.prepare_batch_pipelined(payload, store, &room, limits?)?;
        Some(verified(None, planned))
      });
      if let Some(batch) = batch {
        ahead = batch.next.and_then(|cursor| {
          let planned =
            taking.prepare_batch_from_cursor(payload, store, &room, &cursor, limits?)?;
          Some(verified(Some(cursor), planned))
        });
        taking.apply_batch(store, &mut room, batch.done).unwrap();
        continue;
      }
      let before = taking.stage_tag();
      match taking.step(payload, store, &mut room).unwrap() {
        Stepped::Done => break,
        Stepped::Store => taking.answer_from_fork(store),
        Stepped::More | Stepped::Wanted(_) => {}
      }
      cost.stepped += usize::from([before, taking.stage_tag()] == [StageTag::Manifests; 2]);
    }
    let (fork, intaken) = taking.finish().ok().unwrap();
    *index = fork;
    (intaken, cost)
  }

  /// A repository two pushes were taken into.
  struct Repository {
    /// Every row of its index, each key with its body.
    rows: Vec<(Vec<u8>, Vec<u8>)>,
    /// Every manifest's text.
    manifests: Vec<Vec<u8>>,
    /// What the second push brought.
    brought: Intaken,
    /// What the second push's batches cost.
    cost: Cost,
  }

  /// The repository the two pushes were taken into, the second within `limits` ([`take`]).
  fn repository([first, line]: &[Vec<u8>; 2], limits: Option<(u64, usize, usize)>) -> Repository {
    let mut store = ContentStore::new(1 << 24, 1 << 12).unwrap();
    let mut index = HgIndex::new();
    take((&mut index, &mut store), first, None);
    let (brought, cost) = take((&mut index, &mut store), line, limits);
    let rows = index
      .rows()
      .iter(&store)
      .map(|row| (row.key().to_vec(), row.body().to_vec()))
      .collect();
    let manifests = (0..index.len(&store, Log::Manifest))
      .map(|rev| index.revision_text(&store, Log::Manifest, rev).unwrap())
      .collect();
    Repository {
      rows,
      manifests,
      brought,
      cost,
    }
  }

  /// Shape: a batch that holds a whole line.
  const WHOLE_LINE: usize = 64;

  /// Shape: a batch that holds half of a line of six, the one past it verified while it is still to be applied.
  const HALF: usize = 3;

  /// W13.2-F2a (the confirmation of 2026-12-10, P2; oracle: the stepped intake). Takes the line `sent` in batches of
  /// `items` manifests, one a worker and several, and a step at a time. Expect: the push taken; the index row for row,
  /// every manifest's text and what was brought the stepped push's; `thrown_away` batches verified ahead and not used;
  /// and every manifest taken in a batch but one left alone, `alone` for one worker and for several.
  fn assert_kept_as_stepped(
    sent: &[Sent],
    (items, thrown_away): (usize, usize),
    alone: [usize; 2],
  ) {
    let (pushes, manifests) = pushes(sent);
    let stepped = repository(&pushes, None);
    assert_eq!(stepped.manifests, manifests, "stepped");
    for (workers, stepped_alone) in [1, 4].into_iter().zip(alone) {
      let batched = repository(&pushes, Some((1 << 20, items, workers)));
      assert_eq!(batched.rows, stepped.rows, "{workers} workers");
      assert_eq!(batched.manifests, manifests, "{workers} workers");
      assert_eq!(
        batched.brought.texts, stepped.brought.texts,
        "{workers} workers"
      );
      assert_eq!(
        batched.brought.kept, stepped.brought.kept,
        "{workers} workers"
      );
      let cost = Cost {
        thrown_away,
        stepped: stepped_alone,
      };
      assert_eq!(batched.cost, cost, "{workers} workers");
    }
  }

  /// Do: send the first of three manifests as a hunk of a node's digits, 52 bytes its row keeps as 112, and the second
  /// as a hunk of seven lines, 712. Expect: the second kept whole, its chain 824 bytes of the 800 it may be and not the
  /// 764 sent, and the third over it.
  #[test]
  fn a_row_longer_than_the_delta_sent_counts_for_the_rest_of_its_batch() {
    let sent = [digits(0), lines(0..7), lines(0..1)];
    assert_kept_as_stepped(&sent, (WHOLE_LINE, 0), [1, 0]);
  }

  /// Do: send the first of four manifests as a hunk of five lines less a byte, 511 bytes its row keeps as 112, and two of
  /// four lines, 412 each. Expect: the second kept as a delta, its chain 524 bytes and not the 923 sent, and the third
  /// whole, its chain 936 and not the 412 since the whole the second was to be.
  #[test]
  fn a_row_shorter_than_the_delta_sent_counts_for_the_rest_of_its_batch() {
    let sent = [
      from_the_second_byte(4),
      lines(0..4),
      lines(4..8),
      lines(0..1),
    ];
    assert_kept_as_stepped(&sent, (WHOLE_LINE, 0), [0, 0]);
  }

  /// Do: send the last manifest of a batch as a hunk of a node's digits, after two of a line, and the next batch's first
  /// as a hunk of five lines, 512 bytes. Expect: the batch verified ahead over a chain of 276 bytes thrown away, its first
  /// manifest kept whole over the rows' 336.
  #[test]
  fn a_row_longer_than_the_delta_sent_counts_for_the_batch_verified_ahead() {
    let sent = [
      lines(0..1),
      lines(1..2),
      digits(2),
      lines(0..5),
      lines(5..6),
      lines(6..7),
    ];
    assert_kept_as_stepped(&sent, (HALF, 1), [0, 0]);
  }

  /// Do: send the last manifest of a batch as a hunk of five lines less a byte, after two of a line, and the next batch's
  /// first two as hunks of four lines. Expect: the batch verified ahead over a chain of 735 bytes thrown away, its first
  /// manifest kept as a delta over the rows' 336 and its second whole.
  #[test]
  fn a_row_shorter_than_the_delta_sent_counts_for_the_batch_verified_ahead() {
    let sent = [
      lines(0..1),
      lines(1..2),
      from_the_second_byte(4),
      lines(0..4),
      lines(4..8),
      lines(0..1),
    ];
    assert_kept_as_stepped(&sent, (HALF, 1), [0, 0]);
  }

  /// Do: plan a batch past one of three manifests, then take those three a step at a time: the last sent as a hunk of
  /// its line, which its row keeps, and then of its node's digits, which it does not. Expect: the intake where the batch
  /// was planned from in the first case alone, though every manifest before the batch is taken in both.
  #[test]
  fn a_batch_planned_past_manifests_taken_a_step_at_a_time_holds_where_their_rows_end_its_chain() {
    for (last, holds) in [(lines(2..3), true), (digits(2), false)] {
      let sent = [
        lines(0..1),
        lines(1..2),
        last,
        lines(3..4),
        lines(4..5),
        lines(5..6),
      ];
      let ([first, line], _) = pushes(&sent);
      let mut store = ContentStore::new(1 << 24, 1 << 12).unwrap();
      let mut index = HgIndex::new();
      take((&mut index, &mut store), &first, None);
      let mut room = Admission::new(u64::MAX);
      let pushed = (CHANGEGROUP_VERSION, &line[..]);
      let mut taking = Intake::begin(pushed, &mut index, &mut store, &mut room).unwrap();
      while taking.stage_tag() != StageTag::Manifests {
        taking.step(&line, &mut store, &mut room).unwrap();
      }
      let limits = (1 << 20, HALF, 1);
      let (_, cursor) = taking
        .prepare_batch_pipelined(&line, &store, &room, limits)
        .unwrap();
      for _ in 0..HALF {
        taking.step(&line, &mut store, &mut room).unwrap();
      }
      assert_eq!(taking.matches_cursor(&cursor.unwrap()), holds);
      taking.abandon(&mut store).unwrap();
    }
  }
}
