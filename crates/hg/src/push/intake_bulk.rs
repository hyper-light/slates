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
  CHANGELOG_PATH, Intake, KeptText, MANIFEST_PATH, Refused, Stage, Taker, log_of,
  written_entries_parts,
};
use super::{
  BatchDone, BatchWork, ChangelogDone, FileGroupDone, FileGroupRevDone, FileRevDone,
  LinearBatchCursor, MIN_BATCH_ITEMS, NextBatchCursor, RevMeta, make_linear_cursor,
  resolve_base_identity, rev_meta, whole_place,
};
use crate::changegroup::Revision;
use crate::framing::Source;
use crate::index::{BulkIndexBatch, Log, NONE, NewChangeset, NewRevision, Stored};
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, delta, manifest, node};

/// Derived: SplinterDB target fanout (`8`, `engine-structure.md §4`), sizing each manifest
/// sub-chain's unpacked text budget to one disk segment (`store.window() * 8 = 2 MiB`) so anchor
/// cloning stays a small fraction of unpacked bytes while feeding all compute workers cleanly (R3).
const MANIFEST_SUBCHAIN_FANOUT: u64 = 8;

/// Derived: minimum sub-chains targeted per compute worker inside one manifest batch (`2`,
/// matching double-buffered worker credits so LPT scheduling avoids tail stragglers; R3).
const SUBCHAINS_PER_WORKER: usize = 2;

/// One revision specification inside a [`ManifestChainWork`] sub-chain.
pub(super) struct ManifestChainSpec {
  pub(super) meta: RevMeta,
  pub(super) place: Range<u64>,
  pub(super) delta: Vec<u8>,
  pub(super) is_full_text: bool,
  pub(super) base_identity: Option<[u8; 32]>,
  pub(super) based_later: bool,
  pub(super) last_on_base: bool,
  pub(super) base_rebuilt: bool,
  pub(super) keep_text: bool,
  pub(super) room_left: u64,
}

/// Self-contained anchor-based manifest sub-chain verified on a worker thread or remote shard
/// using two L2-hot reusable text buffers (module docs).
pub struct ManifestChainWork {
  anchor: Option<(Node, Vec<u8>)>,
  first_base: Option<(Node, Vec<u8>)>,
  specs: Vec<ManifestChainSpec>,
  starting_chain: Option<u64>,
  window: usize,
  total_weight: u64,
}

impl ManifestChainWork {
  /// Estimated byte cost across all revisions in this sub-chain for LPT load balancing.
  pub(super) fn weight(&self) -> u64 {
    self.total_weight.max(1)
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
}

/// Derived: per-item heap struct overhead for one manifest sub-chain specification and result.
fn manifest_chain_spec_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<ManifestChainSpec>()
      .saturating_add(core::mem::size_of::<ManifestChainItemDone>()),
  )
}

/// Derived: per-sub-chain container struct overhead.
fn manifest_chain_box_overhead() -> u64 {
  to_u64(
    core::mem::size_of::<BatchWork>()
      .saturating_add(core::mem::size_of::<ManifestChainWork>())
      .saturating_add(core::mem::size_of::<BatchDone>())
      .saturating_add(core::mem::size_of::<ManifestChainDone>()),
  )
}

/// Pure worker function executing one [`ManifestChainWork`] sub-chain in exact revision order
/// using two reusable text buffers.
pub(super) fn verify_manifest_chain(work: ManifestChainWork) -> ManifestChainDone {
  let mut items = Vec::with_capacity(work.specs.len());
  let mut prev = work.anchor;
  let mut first_base = work.first_base;
  let mut next_buf = Vec::new();
  let mut chain = work.starting_chain;
  for (idx, spec) in work.specs.into_iter().enumerate() {
    let base_owned = if idx == 0 { first_base.take() } else { None };
    let base_slice = resolve_chain_base(spec.meta.base, base_owned.as_ref(), prev.as_ref());
    let Some(base_slice) = base_slice else {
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
    let item = match verify_chain_item(spec, &next_buf, prev.as_ref(), &mut chain, work.window) {
      Ok(item) => item,
      Err(fault) => return chain_fault(items, fault),
    };
    let node = item.meta.node;
    items.push(item);
    let mut recycle = prev.take().map_or_else(Vec::new, |(_, buf)| buf);
    recycle.clear();
    prev = Some((node, core::mem::replace(&mut next_buf, recycle)));
  }
  ManifestChainDone { items, fault: None }
}

/// Selects the base byte slice for one revision in [`verify_manifest_chain`].
fn resolve_chain_base<'a>(
  base: Node,
  first_base: Option<&'a (Node, Vec<u8>)>,
  prev: Option<&'a (Node, Vec<u8>)>,
) -> Option<&'a [u8]> {
  if base == NULL_NODE {
    return Some(&[]);
  }
  if let Some((node, bytes)) = first_base
    && *node == base
  {
    return Some(bytes.as_slice());
  }
  prev
    .filter(|(node, _)| *node == base)
    .map(|(_, bytes)| bytes.as_slice())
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
  }
}

/// Verifies one reconstructed manifest text inside a sub-chain: SHA-1DC check, manifest format
/// check, written-entry extraction and path audit, BLAKE3 identity, storage delta encoding, and
/// selective full-text retention (only when needed for whole storage or later delta bases).
fn verify_chain_item(
  spec: ManifestChainSpec,
  text: &[u8],
  prev: Option<&(Node, Vec<u8>)>,
  chain: &mut Option<u64>,
  window: usize,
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
  let (delta_base, hashed_delta) =
    encode_chain_delta(spec.meta.base, spec.delta, prev, text, window);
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
/// delta when `incoming_base == prev.node`, or running `delta::encode_lines` otherwise).
fn encode_chain_delta(
  incoming_base: Node,
  incoming_delta: Vec<u8>,
  prev: Option<&(Node, Vec<u8>)>,
  text: &[u8],
  window: usize,
) -> (Node, Option<PrehashedBytes>) {
  let Some((prev_node, prev_text)) = prev else {
    return (incoming_base, None);
  };
  if *prev_node == incoming_base {
    return (
      incoming_base,
      Some(PrehashedBytes::hash_for_store(incoming_delta, window)),
    );
  }
  let mut encoded = Vec::new();
  if delta::encode_lines(prev_text, text, &mut encoded).is_ok() {
    return (
      *prev_node,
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

/// Mutable state held across sub-chains while preparing one manifest batch in L2-hot reusable
/// buffers (zero per-manifest full-text heap allocation).
struct ManifestBatchPrep {
  prev_node: Option<Node>,
  cur_text: Vec<u8>,
  next_text: Vec<u8>,
  cur_chain: Option<u64>,
  batch_seen: BTreeSet<Node>,
  batch_bases: BTreeMap<Node, Vec<u8>>,
  bases_bytes: u64,
  chains: Vec<ManifestChainWork>,
  total_bytes: u64,
  total_revs: usize,
  at: usize,
}

impl ManifestBatchPrep {
  /// Initializes reusable L2 buffers and exact starting chain length from `initial_prev` / `extra`.
  fn new(start: usize, initial_prev: Option<(Node, Vec<u8>)>, cur_chain: Option<u64>) -> Self {
    let (prev_node, cur_text) = match initial_prev {
      Some((node, text)) => (Some(node), text),
      None => (None, Vec::new()),
    };
    Self {
      prev_node,
      cur_text,
      next_text: Vec::new(),
      cur_chain,
      batch_seen: BTreeSet::new(),
      batch_bases: BTreeMap::new(),
      bases_bytes: 0,
      chains: Vec::new(),
      total_bytes: 0,
      total_revs: 0,
      at: start,
    }
  }
}

/// Resolved delta base for one manifest during sub-chain preparation.
struct PrepManifestBase<'a> {
  bytes: Cow<'a, [u8]>,
  identity: Option<[u8; 32]>,
  rebuilt: bool,
  matches_prev: bool,
}

impl Intake {
  /// Prepares an anchor-based [`ManifestChainWork`] batch using two L2-hot reusable text buffers
  /// on the owner shard, packing up to `max_bytes` of anchor + delta memory across `>= 2 * workers`
  /// sub-chains for parallel verification.
  pub(super) fn prepare_manifest_chains_batch<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    (start, extra): (usize, Option<&LinearBatchCursor>),
    (max_bytes, max_item_bytes, max_items, workers): (u64, u64, usize, usize),
  ) -> Option<(Vec<BatchWork>, Option<NextBatchCursor>)> {
    let (initial_prev, initial_chain) = self.initial_manifest_prep_state(store, extra)?;
    let mut prep = ManifestBatchPrep::new(start, initial_prev, initial_chain);
    let remaining = self.frame.0.manifests.len().saturating_sub(start);
    let max_per_chain = remaining
      .checked_div(workers.max(1).saturating_mul(SUBCHAINS_PER_WORKER))
      .unwrap_or(1)
      .max(1);
    let subchain_unpacked_cap = to_u64(store.window()).saturating_mul(MANIFEST_SUBCHAIN_FANOUT);
    while prep.total_revs < max_items {
      let Some(chain) = self.build_one_manifest_chain(
        payload,
        store,
        admission,
        extra,
        &mut prep,
        (
          max_bytes,
          max_item_bytes,
          max_items,
          max_per_chain,
          subchain_unpacked_cap,
        ),
      ) else {
        break;
      };
      prep.chains.push(chain);
    }
    if prep.total_revs < MIN_BATCH_ITEMS {
      return None;
    }
    if let Some(last_chain) = prep.chains.last_mut()
      && let Some(last_spec) = last_chain.specs.last_mut()
    {
      last_spec.keep_text = true;
    }
    let last = prep.prev_node.map(|node| (node, prep.cur_text));
    let mut dummy_idx = BTreeMap::new();
    for (idx, node) in prep.batch_seen.into_iter().enumerate() {
      dummy_idx.insert(node, idx);
    }
    let next_cursor = make_linear_cursor(
      prep.at,
      self.frame.0.manifests.len(),
      last,
      prep.batch_bases,
      &dummy_idx,
    )
    .map(|mut cursor| {
      cursor.ending_chain = prep.cur_chain;
      NextBatchCursor::Manifests(cursor)
    });
    let work = prep
      .chains
      .into_iter()
      .map(|chain| BatchWork::Manifest(Box::new(chain)))
      .collect();
    Some((work, next_cursor))
  }
}

/// Opening `(prev_node_and_text, exact_chain)` state resolved before preparing a manifest batch.
type InitialManifestPrep = (Option<(Node, Vec<u8>)>, Option<u64>);

/// Read-only view over [`ManifestBatchPrep`] base lookup tables passed to
/// [`Intake::lookup_prep_manifest_base`].
struct PrepBaseView<'a> {
  prev_node: Option<Node>,
  cur_text: &'a [u8],
  batch_bases: &'a BTreeMap<Node, Vec<u8>>,
  batch_seen: &'a BTreeSet<Node>,
}

/// Base metadata for one manifest sub-chain step recorded into [`ManifestChainAcc`].
struct ChainStepBase {
  base_owned: Option<(Node, Vec<u8>)>,
  base_identity: Option<[u8; 32]>,
  base_rebuilt: bool,
  base_matches_prev: bool,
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
  /// Resolves the opening `(prev_node, prev_text)` and exact `manifest_chain` before `start`.
  fn initial_manifest_prep_state(
    &self,
    store: &ContentStore,
    extra: Option<&LinearBatchCursor>,
  ) -> Option<InitialManifestPrep> {
    if let Some(prev) = extra {
      return Some((Some(prev.last.clone()), prev.ending_chain));
    }
    let prev = self
      .initial_manifest_prev(store)?
      .map(|(node, bytes)| (node, bytes.into_owned()));
    let chain = match prev.as_ref() {
      None => Some(0),
      Some(_) => self
        .taker
        .fork
        .len(store, Log::Manifest)
        .checked_sub(1)
        .and_then(|rev| self.taker.fork.revision(store, Log::Manifest, rev))
        .map(|row| row.chain),
    };
    Some((prev, chain))
  }

  /// Checks eligibility for one manifest revision during sub-chain preparation.
  fn can_batch_manifest(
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

  /// Resolves `revision.base` against `prep`'s read-only fields, `extra`, `self.taker`, or
  /// `self.taker.fork`.
  fn lookup_prep_manifest_base<'a>(
    &'a self,
    revision: &Revision<'_>,
    view: PrepBaseView<'a>,
    extra: Option<&'a LinearBatchCursor>,
    store: &'a ContentStore,
  ) -> Option<PrepManifestBase<'a>> {
    if revision.base == NULL_NODE {
      return Some(PrepManifestBase {
        bytes: Cow::Borrowed(&[]),
        identity: None,
        rebuilt: false,
        matches_prev: false,
      });
    }
    if view.prev_node == Some(revision.base) {
      let id = self
        .taker
        .last_identity
        .filter(|(n, _)| *n == revision.base && extra.is_none() && view.batch_seen.is_empty())
        .map(|(_, id)| id);
      return Some(PrepManifestBase {
        bytes: Cow::Borrowed(view.cur_text),
        identity: id,
        rebuilt: false,
        matches_prev: true,
      });
    }
    if let Some(bytes) = view.batch_bases.get(&revision.base) {
      return Some(PrepManifestBase {
        bytes: Cow::Borrowed(bytes.as_slice()),
        identity: None,
        rebuilt: false,
        matches_prev: false,
      });
    }
    if view.batch_seen.contains(&revision.base) {
      return None;
    }
    self.lookup_external_manifest_base(revision.base, extra, store)
  }

  /// Resolves a manifest delta base from `extra`, `self.taker.last`, `self.taker.cache`, or `fork`.
  fn lookup_external_manifest_base<'a>(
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
          matches_prev: false,
        });
      }
      if let Some(bytes) = prev.bases.get(&base) {
        return Some(PrepManifestBase {
          bytes: Cow::Borrowed(bytes.as_slice()),
          identity: None,
          rebuilt: false,
          matches_prev: false,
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
        matches_prev: false,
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
        matches_prev: false,
      });
    }
    let held = IndexHeld::new(&self.taker.fork, store);
    let owned = held.manifest_text(&base)?.into_owned();
    let id = *blake3::hash(&owned).as_bytes();
    Some(PrepManifestBase {
      bytes: Cow::Owned(owned),
      identity: Some(id),
      rebuilt: true,
      matches_prev: false,
    })
  }

  /// Packs one contiguous [`ManifestChainWork`] starting at `prep.at`.
  fn build_one_manifest_chain<S: Source + ?Sized>(
    &self,
    payload: &S,
    store: &ContentStore,
    admission: &Admission,
    extra: Option<&LinearBatchCursor>,
    prep: &mut ManifestBatchPrep,
    limits: (u64, u64, usize, usize, u64),
  ) -> Option<ManifestChainWork> {
    let (max_bytes, max_item_bytes, max_items, max_per_chain, unpacked_cap) = limits;
    let mut acc = ManifestChainAcc::new(prep.cur_chain);
    while acc.specs.len() < max_per_chain && prep.total_revs < max_items {
      let step_ok = self.try_push_manifest_chain_step(
        (payload, store, admission),
        extra,
        prep,
        &mut acc,
        (max_bytes, max_item_bytes),
      );
      if !step_ok || acc.unpacked >= unpacked_cap {
        break;
      }
    }
    if acc.specs.is_empty() {
      return None;
    }
    prep.total_bytes = prep.total_bytes.saturating_add(acc.mem);
    Some(ManifestChainWork {
      anchor: acc.anchor,
      first_base: acc.first_base,
      specs: acc.specs,
      starting_chain: acc.starting_chain,
      window: store.window(),
      total_weight: acc.weight,
    })
  }

  /// Attempts to append the next manifest at `prep.at` onto `acc`, returning `false` when the
  /// sub-chain or batch must stop before this revision.
  fn try_push_manifest_chain_step<S: Source + ?Sized>(
    &self,
    (payload, store, admission): (&S, &ContentStore, &Admission),
    extra: Option<&LinearBatchCursor>,
    prep: &mut ManifestBatchPrep,
    acc: &mut ManifestChainAcc,
    (max_bytes, max_item_bytes): (u64, u64),
  ) -> bool {
    let Ok(Some((revision, place))) = self.frame.placed(payload, &self.frame.0.manifests, prep.at)
    else {
      return false;
    };
    if !self.can_batch_manifest(&revision, &prep.batch_seen, extra, store) {
      return false;
    }
    let is_branch_switch = revision.base != NULL_NODE && prep.prev_node != Some(revision.base);
    if !acc.specs.is_empty() && is_branch_switch {
      return false;
    }
    let Some(base) = self.lookup_prep_manifest_base(
      &revision,
      PrepBaseView {
        prev_node: prep.prev_node,
        cur_text: prep.cur_text.as_slice(),
        batch_bases: &prep.batch_bases,
        batch_seen: &prep.batch_seen,
      },
      extra,
      store,
    ) else {
      return false;
    };
    let (base_identity, base_rebuilt, base_matches_prev) =
      (base.identity, base.rebuilt, base.matches_prev);
    let base_owned = (acc.specs.is_empty() && is_branch_switch)
      .then(|| (revision.base, base.bytes.as_ref().to_vec()));
    let mut trial = *admission;
    let applied = delta::apply_into(
      base.bytes.as_ref(),
      revision.data,
      &mut prep.next_text,
      &mut trial,
    );
    drop(base);
    if applied.is_err() {
      return false;
    }
    let text_u64 = to_u64(prep.next_text.len());
    let Some(place) = whole_place(revision.base, revision.data, place) else {
      return false;
    };
    if text_u64 > max_item_bytes {
      return false;
    }
    let based_later = self.frame.based_later(&self.frame.0.manifests, prep.at);
    let added_mem = step_chain_memory(
      acc.specs.is_empty(),
      prep.prev_node.is_some(),
      (
        prep.cur_text.len(),
        base_owned.as_ref().map_or(0, |(_, b)| b.len()),
      ),
      (
        text_u64,
        revision.data.len(),
        based_later,
        prep.cur_chain.is_none(),
      ),
    );
    let non_empty = !prep.chains.is_empty() || !acc.specs.is_empty();
    if non_empty
      && prep
        .total_bytes
        .saturating_add(acc.mem)
        .saturating_add(added_mem)
        > max_bytes
    {
      return false;
    }
    acc.record_step(
      prep,
      (&revision, place, text_u64, based_later),
      ChainStepBase {
        base_owned,
        base_identity,
        base_rebuilt,
        base_matches_prev,
      },
      (
        added_mem,
        self.frame.last_on_base(&self.frame.0.manifests, prep.at),
        admission.left(),
        max_bytes,
      ),
    );
    true
  }
}

/// Accumulator for building one [`ManifestChainWork`] sub-chain inside [`Intake::build_one_manifest_chain`].
struct ManifestChainAcc {
  specs: Vec<ManifestChainSpec>,
  anchor: Option<(Node, Vec<u8>)>,
  first_base: Option<(Node, Vec<u8>)>,
  starting_chain: Option<u64>,
  mem: u64,
  unpacked: u64,
  weight: u64,
}

impl ManifestChainAcc {
  fn new(starting_chain: Option<u64>) -> Self {
    Self {
      specs: Vec::new(),
      anchor: None,
      first_base: None,
      starting_chain,
      mem: 0,
      unpacked: 0,
      weight: 0,
    }
  }

  /// Commits one accepted revision into `self` and advances `prep`'s L2 text buffers.
  fn record_step(
    &mut self,
    prep: &mut ManifestBatchPrep,
    (revision, place, text_u64, based_later): (&Revision<'_>, Range<u64>, u64, bool),
    step_base: ChainStepBase,
    (added_mem, last_on_base, room_left, max_bytes): (u64, bool, u64, u64),
  ) {
    let ChainStepBase {
      base_owned,
      base_identity,
      base_rebuilt,
      base_matches_prev,
    } = step_base;
    if self.specs.is_empty() {
      self.anchor = prep.prev_node.map(|node| (node, prep.cur_text.clone()));
      self.first_base = base_owned;
    }
    let encode_weight = if !base_matches_prev && prep.prev_node.is_some() {
      to_u64(prep.cur_text.len()).saturating_add(text_u64)
    } else {
      0
    };
    self.weight = self
      .weight
      .saturating_add(text_u64)
      .saturating_add(to_u64(revision.data.len()))
      .saturating_add(encode_weight);
    prep.cur_chain = advance_prep_chain(
      prep.cur_chain,
      base_matches_prev,
      prep.prev_node.is_some(),
      to_u64(revision.data.len()),
      text_u64,
    );
    core::mem::swap(&mut prep.cur_text, &mut prep.next_text);
    prep.prev_node = Some(revision.node);
    prep.batch_seen.insert(revision.node);
    if based_later && prep.bases_bytes.saturating_add(text_u64) <= max_bytes {
      prep.bases_bytes = prep.bases_bytes.saturating_add(text_u64);
      prep
        .batch_bases
        .insert(revision.node, prep.cur_text.clone());
    }
    self.specs.push(ManifestChainSpec {
      meta: rev_meta(revision),
      place,
      delta: revision.data.to_vec(),
      is_full_text: revision.is_full_text(),
      base_identity,
      based_later,
      last_on_base,
      base_rebuilt,
      keep_text: based_later,
      room_left,
    });
    self.mem = self.mem.saturating_add(added_mem);
    self.unpacked = self.unpacked.saturating_add(text_u64);
    prep.total_revs = prep.total_revs.saturating_add(1);
    prep.at = prep.at.saturating_add(1);
  }
}

/// Computes the incremental memory footprint charged to `max_bytes` for adding one revision to a
/// [`ManifestChainWork`] sub-chain (anchor + working buffer once per sub-chain, plus delta +
/// selective full-text retention only when needed).
fn step_chain_memory(
  first_in_chain: bool,
  has_prev: bool,
  (prev_len, extra_base_len): (usize, usize),
  (text_len, delta_len, based_later, unknown_chain): (u64, usize, bool, bool),
) -> u64 {
  let opener = if first_in_chain {
    let anchor_bytes = if has_prev { to_u64(prev_len) } else { 0 };
    manifest_chain_box_overhead()
      .saturating_add(anchor_bytes)
      .saturating_add(to_u64(extra_base_len))
      .saturating_add(text_len)
  } else {
    0
  };
  let retained = if based_later || unknown_chain {
    text_len
  } else {
    0
  };
  opener
    .saturating_add(to_u64(delta_len))
    .saturating_add(retained)
    .saturating_add(manifest_chain_spec_overhead())
}

/// Advances the tracked `manifest_chain` length during preparation when exact (`Some`), or clears
/// it to `None` after a branch-switch manifest whose `delta::encode_lines` size is computed on the
/// worker.
fn advance_prep_chain(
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
    awaited: Vec<(Vec<u8>, Node)>,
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
  staged_awaited: BTreeSet<(Vec<u8>, Node)>,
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
      staged_awaited: BTreeSet::new(),
      staged_known_cl: HashSet::new(),
      staged_known_mf: HashSet::new(),
      next_rev: taker.next_rev,
      logged: taker.logged,
      open_path: taker.path.clone(),
      last_manifest: None,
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
  /// batch / cache.
  fn resolve_base(&self, taker: &Taker, base: Node, known: Option<[u8; 32]>) -> Option<[u8; 32]> {
    resolve_base_identity(base, known, &self.batch_identities)
      .or_else(|| taker.fallback_base_identity(&base))
  }
}

impl Taker {
  /// Commits a batch of verified [`BatchDone`] results through one [`BulkIndexBatch`]
  /// (`SortedRunBuilder` when multi-table, single sorted tail insert when small), preserving exact
  /// refusal precedence, admission atomicity, and `ContentStore` hold rollback on error.
  pub(super) fn apply_batch_bulk(
    &mut self,
    store: &mut ContentStore,
    admission: &mut Admission,
    done: Vec<BatchDone>,
  ) -> Result<(), Refused> {
    let mut state = BulkApplyState::new(self, *admission);
    let mut deferred_err: Option<Refused> = None;
    let mut stop_resume: Option<(usize, super::FileGroupResume)> = None;
    for (idx, item) in done.into_iter().enumerate() {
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
          Ok(None) => Ok(()),
          Ok(Some(fault)) => {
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
        BatchDone::FileRev(res) => match *res {
          Ok(item) => self.stage_file_rev(&mut state, store, item),
          Err(err) => {
            deferred_err = Some(err);
            break;
          }
        },
      };
      if let Err(err) = res {
        // PastAdmission on item `k > 0` commits `0..k` first (matching serial `apply_batch`),
        // whereas store/content refusals abort cleanly leaving `self` unchanged.
        if err.past_admission().is_some() && idx > 0 {
          deferred_err = Some(err);
          break;
        }
        let _ = state.bulk.abort(store);
        return Err(err);
      }
    }
    self.commit_bulk_state(state, store, admission)?;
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

  /// Flushes `state.bulk` into `self.fork` atomically and then applies every deferred
  /// [`PendingApply`] note to `self` and `*admission`.
  fn commit_bulk_state(
    &mut self,
    state: BulkApplyState,
    store: &mut ContentStore,
    admission: &mut Admission,
  ) -> Result<(), Refused> {
    let BulkApplyState {
      bulk,
      notes,
      admission: next_admission,
      batch_identities,
      last_changelog_text,
      ..
    } = state;
    if !bulk.is_empty() {
      let streamed = self
        .fork
        .flush_bulk_batch(store, bulk)
        .map_err(|err| Refused::Unindexed(err.into()))?;
      self.intaken.sorted_run_hg_rows = self.intaken.sorted_run_hg_rows.saturating_add(streamed);
    }
    *admission = next_admission;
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
        awaited,
        logged,
        based_later,
        last_on_base,
        base_rebuilt,
        text,
      } => {
        self.next_rev = Some(rev.saturating_add(1));
        self.awaited.extend(awaited);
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
    let bytes_id = put_prehashed_content(store, done.hashed.as_ref())?;
    state.bulk.note_put_hold(bytes_id);
    let text_len = done.hashed.len();
    let identity = done.hashed.identity().0;
    state
      .bulk
      .push_changeset(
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
    let base = state.resolve_base(self, done.meta.base, done.base_identity);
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

  /// Stages every verified manifest inside `chain`, returning `Ok(Some(fault))` if the sub-chain
  /// stopped at a refusal (after staging all valid preceding manifests).
  fn stage_manifest_chain(
    &self,
    state: &mut BulkApplyState,
    store: &mut ContentStore,
    chain: ManifestChainDone,
  ) -> Result<Option<Refused>, Refused> {
    for item in chain.items {
      self.stage_manifest_item(state, store, item)?;
    }
    Ok(chain.fault)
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
    let base = state.resolve_base(self, item.meta.base, item.base_identity);
    state.admission = trial;
    state.next_rev = Some(rev.saturating_add(1));
    state.logged = true;
    state.staged_revs.insert(item.meta.node, rev);
    state.staged_known_mf.insert(item.meta.node);
    for entry in &awaited {
      state.staged_awaited.insert(entry.clone());
    }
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
      awaited,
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
    staged_awaited: &BTreeSet<(Vec<u8>, Node)>,
    (store, admission): (&ContentStore, &mut Admission),
  ) -> Result<Vec<(Vec<u8>, Node)>, Refused> {
    let mut working = *admission;
    working.charge_items::<(Vec<u8>, Node)>(written.len())?;
    let mut awaited = Vec::new();
    let existing = self.awaited.len().saturating_add(staged_awaited.len());
    for (path, node) in written {
      let held =
        !self.repo_empty_at_start && self.fork.rev(store, Log::File(&path), &node).is_some();
      let key = (path, node);
      if held || self.awaited.contains(&key) || staged_awaited.contains(&key) {
        continue;
      }
      if to_u64(existing.saturating_add(awaited.len())) >= self.bringing {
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
    let base_identity = state.resolve_base(self, done.meta.base, done.base_identity);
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
