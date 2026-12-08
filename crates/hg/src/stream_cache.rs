//! Mercurial 7.2 `stream2` `[c]` (`.hg/cache/`) cache synthesis (§4.17.3 "Pull and clone";
//! `mercurial/streamclone.py` `_srccache = b'c'`, `mercurial/branchmap.py` `BranchCacheV2`,
//! `mercurial/branching/rev_cache.py` `revbranchcache` v2, `mercurial/repoview.py`
//! `computeimpactable` \[C\]).
//!
//! Stock Mercurial 7.2 sends `.hg/cache/` files (`branch2-base`, optional `branch2-served`,
//! `rbc-names-v2`, `rbc-revs-v2`) at the end of a `STREAM2` bundle2 part using source byte `'c'`.
//! Without them, `hg clone -U --stream` closes its transaction by calling `repo.updatecaches(tr)`,
//! which decompresses every changelog revision on disk to rebuild `branch2-base` and
//! `rbc-{names,revs}-v2` from scratch (measured at 0.79 s / 60% of total clone time on the
//! 57,036-changeset Mercurial repository).
//!
//! **O(branches) upfront planning, paced streaming emission.** Every branch that appears anywhere
//! in the changelog owns at least one head in `HgIndex::branch_heads()` (`BranchHeads::note`
//! inserts every appended revision into its branch's head set and never removes a branch key).
//! Planning therefore discovers every branch name, renders `branch2-base` (and `branch2-served`
//! when non-publishing with draft roots and zero obsolescence markers) and `rbc-names-v2`, and
//! computes exact `filecount` and `bytecount` for `rbc-revs-v2` (`8 * changelog_len` bytes) in
//! O(branch heads) before the `STREAM2` part header is written. `rbc-revs-v2` streams in
//! `StepCopy`-paced, `Admission`-charged batches directly from `HgIndex::changeset`, and is
//! captured into a generation-keyed [`CachedStreamCaches`] snapshot only when both the store's
//! capture ceiling and the caller's `Admission` grant the full capture footprint up front.

use std::collections::{BTreeMap, VecDeque};

use slates_vcs::ContentStore;

use crate::index::{HgIndex, Log};
use crate::read::to_u64;
use crate::render::{StepCopy, cache_entry, entry_head_bound, file_entry};
use crate::{Admission, NODE_LEN, Node, PastAdmission};

/// Format: Mercurial 7.2 cache path for the `base` repoview branchmap (`branchmap.py:662,1095`).
pub(crate) const BRANCH2_BASE: &[u8] = b"branch2-base";
/// Format: Mercurial 7.2 cache path for the `served` repoview branchmap (`branchmap.py:662,1095`).
pub(crate) const BRANCH2_SERVED: &[u8] = b"branch2-served";
/// Format: Mercurial 7.2 rev-branch-cache branch-names file (`rev_cache.py:34`).
pub(crate) const RBC_NAMES_V2: &[u8] = b"rbc-names-v2";
/// Format: Mercurial 7.2 rev-branch-cache per-revision table (`rev_cache.py:35`).
pub(crate) const RBC_REVS_V2: &[u8] = b"rbc-revs-v2";

/// Format: `branch2-base` header for an empty `base` filter (`nullid` + `nullrev = -1`,
/// `branchmap.py:522,1117`), emitted when revision 0 itself is draft.
const EMPTY_BASE_HEADER: &[u8] = b"0000000000000000000000000000000000000000 -1\n";
/// Format: bytes per `rbc-revs-v2` record (`_rbcrevslen = 8`: 4-byte node prefix + 4-byte
/// big-endian branch/closed word, `rev_cache.py:42`).
const RBC_RECORD_BYTES: u64 = 8;
/// Format: leading node bytes stored in each `rbc-revs-v2` record (`rev_cache.py:39`).
const RBC_NODE_PREFIX_BYTES: usize = 4;
/// Format: high bit of the 32-bit `rbc-revs-v2` branch info word marking a branch-closing
/// changeset (`_rbccloseflag = 0x80000000`, `rev_cache.py:41`).
const RBC_CLOSED_BIT: u32 = 0x8000_0000;
/// Format: 31-bit branch index mask in `rbc-revs-v2` (`_rbcbranchidxmask = 0x7fffffff`,
/// `rev_cache.py:40`).
const RBC_INDEX_MASK: u32 = 0x7fff_ffff;
/// Format: hex-encoded SHA-1 node length (`2 * NODE_LEN`).
const HEX_NODE_BYTES: usize = NODE_LEN * 2;
/// Format: fixed ASCII overhead on one `branch2-*` head line (`" o "` or `" c "` plus `"\n"`).
const BRANCH2_LINE_OVERHEAD: usize = HEX_NODE_BYTES + 4;
/// Format: fixed ASCII overhead on a `branch2-*` header line (40 hex + space + decimal rev + `\n`).
const BRANCH2_HEADER_MAX: usize = HEX_NODE_BYTES + 12;

/// Why synthesizing or streaming a `stream2` `[c]` cache entry was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CacheRefused {
  /// Exceeded the caller's memory admission.
  Past(PastAdmission),
  /// A changelog revision named by `HgIndex` could not be read back.
  Unreadable,
  /// A cache payload size exceeded representable bounds.
  TooLong,
}

impl From<PastAdmission> for CacheRefused {
  fn from(past: PastAdmission) -> Self {
    Self::Past(past)
  }
}

/// Result of advancing [`StreamCaches::step`] by one paced slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepOutcome {
  /// Made progress and more `[c]` bytes remain.
  More,
  /// Deferred cleanly because the turn's remaining admission room or byte budget could not fit the
  /// next item after bytes were already written on this turn.
  Deferred,
  /// Every planned `[c]` cache file has been written completely.
  Done,
}

/// Which `stream2` entry source byte precedes a [`SlicedFile`] header (7.2's `_emit2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntrySource {
  /// Store file (`b's'`, e.g. `phaseroots`).
  Store,
  /// Cache file under `.hg/cache/` (`b'c'`, e.g. `branch2-base`, `branch2-served`, `rbc-names-v2`).
  Cache,
}

/// Emission cursor for a pre-rendered `stream2` entry ([`SlicedFile`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SliceCursor {
  /// The `stream2` entry header has not yet been written.
  Header,
  /// The header has been written; body bytes from `offset..` remain.
  Body { offset: usize },
}

/// One pre-rendered `stream2` entry (`phaseroots`, `branch2-base`, `branch2-served`, or
/// `rbc-names-v2`), emitted in bounded slices under `StepCopy`, `byte_cap`, and `room`.
#[derive(Clone, Debug)]
pub(crate) struct SlicedFile {
  source: EntrySource,
  name: &'static [u8],
  bytes: Vec<u8>,
  cursor: SliceCursor,
}

impl SlicedFile {
  /// Constructs a sliced `stream2` entry starting at [`SliceCursor::Header`].
  pub(crate) fn new(source: EntrySource, name: &'static [u8], bytes: Vec<u8>) -> Self {
    Self {
      source,
      name,
      bytes,
      cursor: SliceCursor::Header,
    }
  }

  /// Exact body byte length of this entry (included in the `STREAM2` `bytecount` parameter).
  pub(crate) fn byte_len(&self) -> u64 {
    to_u64(self.bytes.len())
  }

  /// Emits one bounded slice of this entry: its header once, then body slices capped by
  /// `min(step_copy.bytes, byte_cap)` and `room.left()`.
  pub(crate) fn step(
    &mut self,
    (step_copy, byte_cap): (StepCopy, u64),
    (room, has_prior_output): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<StepOutcome, CacheRefused> {
    let room_before = room.left();
    let budget = step_copy.bytes.min(byte_cap);
    let wrote_head = match emit_sliced_header(self, budget, (room, has_prior_output), out)? {
      HeaderStep::Deferred => return Ok(StepOutcome::Deferred),
      HeaderStep::Wrote => true,
      HeaderStep::AlreadyWritten => false,
    };
    let spent = room_before.saturating_sub(room.left());
    let body_cap = budget.saturating_sub(spent);
    match emit_sliced_body(self, body_cap, (room, has_prior_output || wrote_head), out)? {
      BodyStep::Finished => Ok(StepOutcome::Done),
      BodyStep::More => Ok(StepOutcome::More),
      BodyStep::Deferred => Ok(if wrote_head {
        StepOutcome::More
      } else {
        StepOutcome::Deferred
      }),
    }
  }
}

/// Streaming cursor for `rbc-revs-v2` (`8 * count` bytes), emitted in `StepCopy`-paced batches.
#[derive(Clone, Debug)]
struct RbcRevs {
  /// Total changelog revisions (`0..count`).
  count: u32,
  /// Next revision to write.
  next_rev: u32,
  /// Whether the `stream2` `[c] rbc-revs-v2` header has already been written.
  header_written: bool,
  /// Branch name bytes -> 0-based index in `rbc-names-v2` (strictly `<= RBC_INDEX_MASK`).
  branch_index: BTreeMap<Vec<u8>, u32>,
}

/// Immutable snapshot of synthesized `stream2` `[c]` cache files (`branch2-base`, optional
/// `branch2-served`, `rbc-names-v2`, `rbc-revs-v2`) captured at the completion of one paced
/// `stream2` clone and replayed directly on subsequent clones at the exact same view generation
/// without re-scanning `HgIndex::branch_heads` or `HgIndex::changeset` (R2: owned value, zero
/// `Arc`/`Mutex`; R3: bounded by the caller's derived cache budget).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedStreamCaches {
  /// Exact `[c]` file count included in the `STREAM2` `filecount` parameter.
  files: u64,
  /// Exact `[c]` data byte count included in the `STREAM2` `bytecount` parameter.
  bytes: u64,
  /// Pre-rendered `(cache_filename, body_bytes)` pairs in exact emission order.
  entries: Vec<(&'static [u8], Vec<u8>)>,
}

impl CachedStreamCaches {
  /// Total body byte length across all cached `[c]` files (used for bounded cache accounting).
  pub fn byte_len(&self) -> u64 {
    self.bytes
  }

  /// Number of `[c]` cache files stored in this snapshot.
  pub fn file_count(&self) -> u64 {
    self.files
  }

  /// Pre-rendered `(name, body)` entries in emission order.
  pub fn entries(&self) -> &[(&'static [u8], Vec<u8>)] {
    &self.entries
  }

  /// Exact [`Admission`] bytes required by [`StreamCaches::from_cached`] (`bytes + entries.len() *
  /// size_of::<SlicedFile>()`), or `None` on `u64` overflow.
  pub fn admission_bytes(&self) -> Option<u64> {
    let overhead =
      to_u64(self.entries.len()).checked_mul(to_u64(core::mem::size_of::<SlicedFile>()))?;
    self.bytes.checked_add(overhead)
  }

  /// Sheds excess vector capacity across all cached entries before long-lived memo storage.
  pub fn shrink_to_fit(&mut self) {
    for (_, body) in &mut self.entries {
      body.shrink_to_fit();
    }
    self.entries.shrink_to_fit();
  }

  /// Exact heap capacity in bytes currently held by this snapshot's vectors.
  pub fn heap_capacity_bytes(&self) -> usize {
    let table = self
      .entries
      .capacity()
      .saturating_mul(core::mem::size_of::<(&'static [u8], Vec<u8>)>());
    let bodies = self
      .entries
      .iter()
      .map(|(_, body)| body.capacity())
      .fold(0_usize, usize::saturating_add);
    table.saturating_add(bodies)
  }
}

/// Result of probing a store's generation-keyed `stream2` `[c]` cache memo within `max_bytes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CachedStreamLookup {
  /// No snapshot exists for the current generation.
  Miss,
  /// A snapshot exists for the current generation, but its admission footprint exceeds
  /// `max_bytes`; declined without cloning so callers fall back to unbuffered streaming without
  /// re-capturing.
  TooLarge,
  /// A snapshot exists and fits within `max_bytes`, ready to move into [`StreamCaches`].
  Hit(CachedStreamCaches),
}

/// In-flight capture of synthesized `[c]` cache bytes during an uncached paced `stream2` clone,
/// sealed into [`CachedStreamCaches`] only once [`StreamCaches::step`] reaches [`StepOutcome::Done`].
#[derive(Clone, Debug)]
struct CacheCapture {
  /// Exact `[c]` file count of the plan.
  files: u64,
  /// Exact `[c]` byte count of the plan.
  bytes: u64,
  /// Pre-rendered small files cloned at capture start, followed by `rbc-revs-v2` once complete.
  entries: Vec<(&'static [u8], Vec<u8>)>,
  /// Paced `rbc-revs-v2` bytes accumulated as batches emit.
  rbc_bytes: Vec<u8>,
  /// Whether `rbc-revs-v2` is still streaming into `rbc_bytes`.
  capturing_rbc: bool,
}

/// Planned and streaming `[c]` cache entries appended after store files in a `STREAM2` part.
#[derive(Clone, Debug, Default)]
pub(crate) struct StreamCaches {
  /// Exact `[c]` file count included in the `STREAM2` `filecount` parameter.
  files: u64,
  /// Exact `[c]` data bytes included in the `STREAM2` `bytecount` parameter.
  bytes: u64,
  /// Small O(branches) cache files (or all cached files on a memo hit) emitted before `rbc-revs-v2`.
  small: VecDeque<SlicedFile>,
  /// Optional paced `rbc-revs-v2` stream.
  rbc_revs: Option<RbcRevs>,
  /// Optional in-flight capture sealed into [`CachedStreamCaches`] on completion.
  capture: Option<CacheCapture>,
}

/// Grouped branch heads: branch name bytes -> heads in ascending revision order `(node, closed)`.
type HeadsByBranch = BTreeMap<Vec<u8>, Vec<(Node, bool)>>;

impl StreamCaches {
  /// An empty cache plan (zero files, zero bytes).
  pub(crate) fn empty() -> Self {
    Self::default()
  }

  /// Plans the exact Mercurial 7.2 `[c]` cache files for `(index, content)` given the repository's
  /// `draft_roots` (empty when publishing or all-public) and whether any obsolescence markers are
  /// present (`has_markers`). All in-memory buffers kept in the plan are charged to `admission`.
  pub(crate) fn plan(
    (index, content): (&HgIndex, &ContentStore),
    (draft_roots, has_markers): (&[Node], bool),
    admission: &mut Admission,
  ) -> Result<Self, CacheRefused> {
    let cl_len = index.len(content, Log::Changelog);
    if cl_len == 0 {
      return Ok(Self::empty());
    }
    let head_count = index.branch_heads().head_count();
    if head_count == 0 {
      return Ok(Self::empty());
    }
    admission.charge_items::<u32>(head_count)?;
    let all_revs = index.branch_heads().answer();
    let all_heads = group_heads((index, content), &all_revs, admission)?;
    // Invalid UTF-8 raw branch bytes trigger locale-dependent Latin-1 decoding inside Mercurial's
    // `encoding.tolocal`, which can coalesce distinct raw keys; omit caches so stock `hg` builds
    // them under the client's locale without risk of mismatch.
    if !all_heads
      .keys()
      .all(|branch| core::str::from_utf8(branch).is_ok())
    {
      return Ok(Self::empty());
    }
    let mut plan = Self::empty();
    let first_mutable = first_mutable_rev((index, content), cl_len, draft_roots);
    if all_heads.keys().all(|branch| is_branch2_safe(branch)) {
      plan.plan_branch2(
        (index, content),
        (cl_len, first_mutable, has_markers),
        &all_heads,
        admission,
      )?;
    }
    if rbc_names_safe(&all_heads) {
      plan.plan_rbc(cl_len, &all_heads, admission)?;
    }
    Ok(plan)
  }

  /// Builds a ready [`StreamCaches`] from a generation-keyed [`CachedStreamCaches`] snapshot by
  /// value, charging every entry's byte payload and descriptor slot atomically to `admission`
  /// before allocating and moving each owned `Vec<u8>` directly into [`SlicedFile`] (zero second
  /// clone) so tight-admission callers can fall back cleanly to unbuffered streaming [`Self::plan`].
  pub(crate) fn from_cached(
    cached: CachedStreamCaches,
    admission: &mut Admission,
  ) -> Result<Self, CacheRefused> {
    let needed = cached.admission_bytes().ok_or_else(|| {
      CacheRefused::Past(PastAdmission {
        asked: u64::MAX,
        left: admission.left(),
      })
    })?;
    admission.charge(needed)?;
    let mut small = VecDeque::with_capacity(cached.entries.len());
    for (name, bytes) in cached.entries {
      small.push_back(SlicedFile::new(EntrySource::Cache, name, bytes));
    }
    Ok(Self {
      files: cached.files,
      bytes: cached.bytes,
      small,
      rbc_revs: None,
      capture: None,
    })
  }

  /// Exact `Admission` charge required to capture this plan into a [`CachedStreamCaches`] snapshot
  /// (`self.bytes` plus one `(&'static [u8], Vec<u8>)` descriptor per file), or `None` on overflow.
  fn capture_charge_bytes(&self) -> Option<u64> {
    let overhead = self
      .files
      .checked_mul(to_u64(core::mem::size_of::<(&'static [u8], Vec<u8>)>()))?;
    self.bytes.checked_add(overhead)
  }

  /// Whether this plan is eligible for paced capture within both `max_bytes` and `admission`.
  pub(crate) fn can_capture(&self, max_bytes: u64, admission: &Admission) -> bool {
    self.files > 0
      && self.bytes <= max_bytes
      && self.capture.is_none()
      && self
        .capture_charge_bytes()
        .is_some_and(|needed| needed <= admission.left())
  }

  /// Whether paced capture is currently active on this plan.
  pub(crate) fn is_capturing(&self) -> bool {
    self.capture.is_some()
  }

  /// Enables paced capture of this uncached plan into a [`CachedStreamCaches`] snapshot when the
  /// plan is non-empty, its total bytes fit within `max_bytes`, and `admission` grants the full
  /// capture footprint (`self.bytes` plus entry descriptors). Returns `true` when capture is
  /// active, or `false` when declined cleanly without allocating uncharged bytes.
  pub(crate) fn enable_capture(&mut self, max_bytes: u64, admission: &mut Admission) -> bool {
    let Some(charge) = self.capture_charge_bytes() else {
      return false;
    };
    if !self.can_capture(max_bytes, admission) || admission.charge(charge).is_err() {
      return false;
    }
    let mut entries = Vec::with_capacity(usize::try_from(self.files).unwrap_or(0));
    for file in &self.small {
      entries.push((file.name, file.bytes.clone()));
    }
    let rbc_cap = self
      .rbc_revs
      .as_ref()
      .and_then(|rbc| {
        u64::from(rbc.count)
          .checked_mul(RBC_RECORD_BYTES)
          .and_then(|bytes| usize::try_from(bytes).ok())
      })
      .unwrap_or(0);
    self.capture = Some(CacheCapture {
      files: self.files,
      bytes: self.bytes,
      entries,
      rbc_bytes: Vec::with_capacity(rbc_cap),
      capturing_rbc: self.rbc_revs.is_some(),
    });
    true
  }

  /// Takes the completed [`CachedStreamCaches`] snapshot once all planned `[c]` files have been
  /// emitted cleanly; returns `None` if capture was not enabled or emission did not finish.
  pub(crate) fn take_completed_capture(&mut self) -> Option<CachedStreamCaches> {
    if !self.is_done() {
      return None;
    }
    let capture = self.capture.take()?;
    if capture.capturing_rbc {
      return None;
    }
    Some(CachedStreamCaches {
      files: capture.files,
      bytes: capture.bytes,
      entries: capture.entries,
    })
  }

  /// Number of `[c]` cache files this plan will emit.
  pub(crate) fn file_count(&self) -> u64 {
    self.files
  }

  /// Total data byte count across all `[c]` cache files this plan will emit.
  pub(crate) fn byte_count(&self) -> u64 {
    self.bytes
  }

  /// Whether no `[c]` cache bytes remain to emit.
  pub(crate) fn is_done(&self) -> bool {
    self.small.is_empty() && self.rbc_revs.is_none()
  }

  /// Advances `[c]` emission by one slice paced by `step_copy` and capped by `byte_cap`, charging
  /// every written byte to `room`. When `has_prior_output` is true and `room` or `byte_cap` cannot
  /// hold the next item, returns [`StepOutcome::Deferred`] cleanly without refusing.
  pub(crate) fn step(
    &mut self,
    (index, content): (&HgIndex, &ContentStore),
    (step_copy, byte_cap): (StepCopy, u64),
    room: &mut Admission,
    has_prior_output: bool,
    out: &mut Vec<u8>,
  ) -> Result<StepOutcome, CacheRefused> {
    if self.is_done() {
      return Ok(StepOutcome::Done);
    }
    if !self.small.is_empty() {
      return self.step_small((step_copy, byte_cap), (room, has_prior_output), out);
    }
    self.step_rbc_revs(
      (index, content),
      (step_copy, byte_cap),
      (room, has_prior_output),
      out,
    )
  }

  /// Plans `branch2-base` (covering `0..first_mutable`) and, when non-publishing with draft roots
  /// and zero obsolescence markers, `branch2-served` (covering `0..cl_len`).
  fn plan_branch2(
    &mut self,
    (index, content): (&HgIndex, &ContentStore),
    (cl_len, first_mutable, has_markers): (u32, u32, bool),
    all_heads: &HeadsByBranch,
    admission: &mut Admission,
  ) -> Result<(), CacheRefused> {
    let base_bytes = render_branch2_base(
      (index, content),
      (cl_len, first_mutable),
      all_heads,
      admission,
    )?;
    self.push_small(BRANCH2_BASE, base_bytes);
    if first_mutable < cl_len && !has_markers {
      let served_bytes = render_branch2_full((index, content), cl_len, all_heads, admission)?;
      self.push_small(BRANCH2_SERVED, served_bytes);
    }
    Ok(())
  }

  /// Plans `rbc-names-v2` and the streaming [`RbcRevs`] state for `rbc-revs-v2`.
  fn plan_rbc(
    &mut self,
    cl_len: u32,
    all_heads: &HeadsByBranch,
    admission: &mut Admission,
  ) -> Result<(), CacheRefused> {
    let names_len = all_heads
      .keys()
      .map(|branch| to_u64(branch.len()))
      .fold(0_u64, u64::saturating_add)
      .saturating_add(to_u64(all_heads.len().saturating_sub(1)));
    // Charge both the rendered `rbc-names-v2` buffer and the branch lookup map kept across steps.
    let map_charge = names_len
      .saturating_add(to_u64(all_heads.len()).saturating_mul(to_u64(core::mem::size_of::<u32>())));
    admission.charge(names_len.saturating_add(map_charge))?;
    let mut names_bytes = Vec::with_capacity(usize::try_from(names_len).unwrap_or(0));
    let mut branch_index = BTreeMap::new();
    for (idx, branch) in all_heads.keys().enumerate() {
      if idx > 0 {
        names_bytes.push(0);
      }
      names_bytes.extend_from_slice(branch);
      let code = u32::try_from(idx).map_err(|_| CacheRefused::TooLong)?;
      branch_index.insert(branch.clone(), code);
    }
    let revs_bytes = u64::from(cl_len)
      .checked_mul(RBC_RECORD_BYTES)
      .ok_or(CacheRefused::TooLong)?;
    self.push_small(RBC_NAMES_V2, names_bytes);
    self.files = self.files.saturating_add(1);
    self.bytes = self.bytes.saturating_add(revs_bytes);
    self.rbc_revs = Some(RbcRevs {
      count: cl_len,
      next_rev: 0,
      header_written: false,
      branch_index,
    });
    Ok(())
  }

  /// Records one pre-rendered small `[c]` file in the plan and updates totals.
  fn push_small(&mut self, name: &'static [u8], bytes: Vec<u8>) {
    self.files = self.files.saturating_add(1);
    self.bytes = self.bytes.saturating_add(to_u64(bytes.len()));
    self
      .small
      .push_back(SlicedFile::new(EntrySource::Cache, name, bytes));
  }

  /// Emits the front pre-rendered `[c]` file in bounded slices through [`SlicedFile::step`].
  fn step_small(
    &mut self,
    (step_copy, byte_cap): (StepCopy, u64),
    (room, has_prior_output): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<StepOutcome, CacheRefused> {
    let Some(front) = self.small.front_mut() else {
      return Ok(self.done_or_more());
    };
    match front.step((step_copy, byte_cap), (room, has_prior_output), out)? {
      StepOutcome::Done => {
        let _ = self.small.pop_front();
        Ok(self.done_or_more())
      }
      StepOutcome::More => Ok(StepOutcome::More),
      StepOutcome::Deferred => Ok(StepOutcome::Deferred),
    }
  }

  /// Emits one paced slice of `rbc-revs-v2` (header first, then revision records capped by both
  /// `step_copy` and `byte_cap`).
  fn step_rbc_revs(
    &mut self,
    (index, content): (&HgIndex, &ContentStore),
    (step_copy, byte_cap): (StepCopy, u64),
    (room, has_prior_output): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<StepOutcome, CacheRefused> {
    let Some(rbc) = self.rbc_revs.as_mut() else {
      return Ok(StepOutcome::Done);
    };
    let room_before = room.left();
    let mut wrote = false;
    if !rbc.header_written {
      let head_bound = entry_head_bound(RBC_REVS_V2);
      if has_prior_output && room.left().min(byte_cap) < head_bound {
        return Ok(StepOutcome::Deferred);
      }
      let total_bytes = u64::from(rbc.count).saturating_mul(RBC_RECORD_BYTES);
      cache_entry(RBC_REVS_V2, total_bytes, room, out).map_err(map_render_refused)?;
      rbc.header_written = true;
      wrote = true;
    }
    let spent = room_before.saturating_sub(room.left());
    let body_cap = byte_cap.saturating_sub(spent);
    let rbc_start = out.len();
    let outcome = emit_rbc_batch(
      rbc,
      (index, content),
      (step_copy, body_cap),
      (room, has_prior_output || wrote),
      out,
    )?;
    if let Some(capture) = self.capture.as_mut().filter(|cap| cap.capturing_rbc)
      && let Some(emitted) = out.get(rbc_start..)
    {
      capture.rbc_bytes.extend_from_slice(emitted);
    }
    if rbc.next_rev >= rbc.count {
      self.rbc_revs = None;
      if let Some(capture) = self.capture.as_mut().filter(|cap| cap.capturing_rbc) {
        let finished_rbc = core::mem::take(&mut capture.rbc_bytes);
        capture.entries.push((RBC_REVS_V2, finished_rbc));
        capture.capturing_rbc = false;
      }
      return Ok(StepOutcome::Done);
    }
    Ok(if wrote && outcome == StepOutcome::Deferred {
      StepOutcome::More
    } else {
      outcome
    })
  }

  /// Returns `Done` if no further files remain, otherwise `More`.
  fn done_or_more(&self) -> StepOutcome {
    if self.is_done() {
      StepOutcome::Done
    } else {
      StepOutcome::More
    }
  }
}

/// Result of attempting to emit a [`SlicedFile`]'s `stream2` header.
enum HeaderStep {
  /// The header had already been written on a prior step.
  AlreadyWritten,
  /// The header was charged and written on this step.
  Wrote,
  /// Deferred cleanly because prior output existed and `room` or `budget` could not fit the header.
  Deferred,
}

/// Result of attempting to emit a bounded body slice of a [`SlicedFile`].
enum BodyStep {
  /// The final remaining bytes of the file were written.
  Finished,
  /// A slice was written and more bytes remain.
  More,
  /// Deferred cleanly because prior output existed and no budget/room remained.
  Deferred,
}

/// Emits `file`'s `stream2` header (`[s]` or `[c]`) once, charging `room` before writing so a
/// refusal leaves both `room` and `file.cursor` untouched.
fn emit_sliced_header(
  file: &mut SlicedFile,
  budget: u64,
  (room, has_prior_output): (&mut Admission, bool),
  out: &mut Vec<u8>,
) -> Result<HeaderStep, CacheRefused> {
  if !matches!(file.cursor, SliceCursor::Header) {
    return Ok(HeaderStep::AlreadyWritten);
  }
  let head_bound = entry_head_bound(file.name);
  if has_prior_output && room.left().min(budget) < head_bound {
    return Ok(HeaderStep::Deferred);
  }
  let len = to_u64(file.bytes.len());
  let written = match file.source {
    EntrySource::Store => file_entry(file.name, len, room, out),
    EntrySource::Cache => cache_entry(file.name, len, room, out),
  };
  written.map_err(map_render_refused)?;
  file.cursor = SliceCursor::Body { offset: 0 };
  Ok(HeaderStep::Wrote)
}

/// Emits one bounded body slice of `file` into `out`, capped by `body_cap` and `room.left()`,
/// allowing a single byte on a fresh step (`!has_prior_output`) to guarantee forward progress.
fn emit_sliced_body(
  file: &mut SlicedFile,
  body_cap: u64,
  (room, has_prior_output): (&mut Admission, bool),
  out: &mut Vec<u8>,
) -> Result<BodyStep, CacheRefused> {
  let SliceCursor::Body { offset } = file.cursor else {
    return Err(CacheRefused::TooLong);
  };
  let remaining = file.bytes.len().saturating_sub(offset);
  if remaining == 0 {
    return Ok(BodyStep::Finished);
  }
  let allowed = body_cap.min(room.left());
  if has_prior_output && allowed == 0 {
    return Ok(BodyStep::Deferred);
  }
  let chunk_u64 = to_u64(remaining).min(allowed).max(1);
  let chunk = usize::try_from(chunk_u64)
    .unwrap_or(remaining)
    .min(remaining);
  let slice = file
    .bytes
    .get(offset..offset.saturating_add(chunk))
    .ok_or(CacheRefused::TooLong)?;
  room.charge(to_u64(slice.len()))?;
  out.extend_from_slice(slice);
  let next_offset = offset.saturating_add(slice.len());
  file.cursor = SliceCursor::Body {
    offset: next_offset,
  };
  if next_offset >= file.bytes.len() {
    return Ok(BodyStep::Finished);
  }
  Ok(BodyStep::More)
}

/// Emits one paced batch of `rbc-revs-v2` 8-byte records into `out`, capped by both `step_copy`
/// and `body_cap`.
fn emit_rbc_batch(
  rbc: &mut RbcRevs,
  (index, content): (&HgIndex, &ContentStore),
  (step_copy, body_cap): (StepCopy, u64),
  (room, has_prior_output): (&mut Admission, bool),
  out: &mut Vec<u8>,
) -> Result<StepOutcome, CacheRefused> {
  let remaining = rbc.count.saturating_sub(rbc.next_rev);
  if remaining == 0 {
    return Ok(StepOutcome::Done);
  }
  let allowed_bytes = room.left().min(body_cap);
  if has_prior_output && allowed_bytes < RBC_RECORD_BYTES {
    return Ok(StepOutcome::Deferred);
  }
  let batch = rbc_batch_len(remaining, step_copy, allowed_bytes);
  let bytes = u64::from(batch).saturating_mul(RBC_RECORD_BYTES);
  room.charge(bytes)?;
  out.reserve(usize::try_from(bytes).unwrap_or(0));
  for offset in 0..batch {
    let rev = rbc.next_rev.saturating_add(offset);
    write_rbc_record(rbc, (index, content), rev, out)?;
  }
  rbc.next_rev = rbc.next_rev.saturating_add(batch);
  Ok(if rbc.next_rev >= rbc.count {
    StepOutcome::Done
  } else {
    StepOutcome::More
  })
}

/// Number of `rbc-revs-v2` records to emit in one paced step (at least 1, bounded by `remaining`,
/// `step_copy`, and `allowed_bytes`).
fn rbc_batch_len(remaining: u32, step_copy: StepCopy, allowed_bytes: u64) -> u32 {
  let room_fit = allowed_bytes
    .checked_div(RBC_RECORD_BYTES)
    .unwrap_or(0)
    .max(1);
  let paced = if step_copy.bytes == u64::MAX {
    u64::from(remaining)
  } else {
    let per_rev = step_copy.row.max(RBC_RECORD_BYTES);
    step_copy.bytes.checked_div(per_rev).unwrap_or(1).max(1)
  };
  let chosen = u64::from(remaining).min(paced).min(room_fit).max(1);
  u32::try_from(chosen).unwrap_or(remaining)
}

/// Encodes one 8-byte `rbc-revs-v2` record (`node[0..4]` + big-endian `(idx | closed_bit)`).
fn write_rbc_record(
  rbc: &RbcRevs,
  (index, content): (&HgIndex, &ContentStore),
  rev: u32,
  out: &mut Vec<u8>,
) -> Result<(), CacheRefused> {
  let row = index
    .changeset(content, rev)
    .ok_or(CacheRefused::Unreadable)?;
  let prefix = row
    .node
    .get(..RBC_NODE_PREFIX_BYTES)
    .ok_or(CacheRefused::Unreadable)?;
  let &branch_idx = rbc
    .branch_index
    .get(row.branch)
    .ok_or(CacheRefused::Unreadable)?;
  let mut info = branch_idx & RBC_INDEX_MASK;
  if row.closed {
    info |= RBC_CLOSED_BIT;
  }
  out.extend_from_slice(prefix);
  out.extend_from_slice(&info.to_be_bytes());
  Ok(())
}

/// Converts a `crate::render::Refused` from [`cache_entry`] into [`CacheRefused`].
fn map_render_refused(err: crate::render::Refused) -> CacheRefused {
  match err {
    crate::render::Refused::Past(past) => CacheRefused::Past(past),
    _ => CacheRefused::TooLong,
  }
}

/// Lowest changelog revision among `draft_roots` present in `index`, or `cl_len` when every
/// changeset is public (Mercurial 7.2 `repoview.py:computeimpactable`).
fn first_mutable_rev(
  (index, content): (&HgIndex, &ContentStore),
  cl_len: u32,
  draft_roots: &[Node],
) -> u32 {
  draft_roots
    .iter()
    .filter_map(|root| index.rev(content, Log::Changelog, root))
    .min()
    .unwrap_or(cl_len)
}

/// Groups ascending branch-head revision numbers by branch name, preserving ascending order inside
/// each branch (`branchmap.py:497`) and charging all map entries, branch names, and head slots to
/// `admission` before allocating.
fn group_heads(
  (index, content): (&HgIndex, &ContentStore),
  revs: &[u32],
  admission: &mut Admission,
) -> Result<HeadsByBranch, CacheRefused> {
  admission.charge_items::<(Node, bool)>(revs.len())?;
  let mut by_branch: HeadsByBranch = BTreeMap::new();
  for &rev in revs {
    let row = index
      .changeset(content, rev)
      .ok_or(CacheRefused::Unreadable)?;
    if let Some(nodes) = by_branch.get_mut(row.branch) {
      nodes.push((row.node, row.closed));
      continue;
    }
    let entry_bytes = to_u64(core::mem::size_of::<(Vec<u8>, Vec<(Node, bool)>)>())
      .saturating_add(to_u64(row.branch.len()));
    admission.charge(entry_bytes)?;
    by_branch.insert(row.branch.to_vec(), vec![(row.node, row.closed)]);
  }
  Ok(by_branch)
}

/// Renders `branch2-base` for the public prefix `0..first_mutable`.
fn render_branch2_base(
  (index, content): (&HgIndex, &ContentStore),
  (cl_len, first_mutable): (u32, u32),
  all_heads: &HeadsByBranch,
  admission: &mut Admission,
) -> Result<Vec<u8>, CacheRefused> {
  if first_mutable == 0 {
    admission.charge(to_u64(EMPTY_BASE_HEADER.len()))?;
    return Ok(EMPTY_BASE_HEADER.to_vec());
  }
  if first_mutable >= cl_len {
    return render_branch2_full((index, content), cl_len, all_heads, admission);
  }
  let count = index
    .branch_heads()
    .prefix_head_count((index, content), first_mutable)
    .map_err(|_| CacheRefused::Unreadable)?;
  admission.charge_items::<u32>(count)?;
  let base_revs = index
    .branch_heads()
    .prefix_heads((index, content), first_mutable, count)
    .map_err(|_| CacheRefused::Unreadable)?;
  let base_heads = group_heads((index, content), &base_revs, admission)?;
  render_branch2_full((index, content), first_mutable, &base_heads, admission)
}

/// Renders a `BranchCacheV2` body covering `0..prefix_len` with `heads` (`branchmap.py:742-756,
/// 1115-1120`), charging its exact size to `admission`.
fn render_branch2_full(
  (index, content): (&HgIndex, &ContentStore),
  prefix_len: u32,
  heads: &HeadsByBranch,
  admission: &mut Admission,
) -> Result<Vec<u8>, CacheRefused> {
  let tip_rev = prefix_len.checked_sub(1).ok_or(CacheRefused::Unreadable)?;
  let tip_node = index
    .changeset(content, tip_rev)
    .ok_or(CacheRefused::Unreadable)?
    .node;
  let bound = branch2_size_bound(heads);
  admission.charge(bound)?;
  let mut out = Vec::with_capacity(usize::try_from(bound).unwrap_or(0));
  crate::pushkey::encode_hex(&tip_node, &mut out);
  out.push(b' ');
  out.extend_from_slice(crate::decimal::Decimal::unsigned(u64::from(tip_rev)).as_bytes());
  out.push(b'\n');
  for (branch, nodes) in heads {
    for &(node, closed) in nodes {
      crate::pushkey::encode_hex(&node, &mut out);
      out.extend_from_slice(if closed { b" c " } else { b" o " });
      out.extend_from_slice(branch);
      out.push(b'\n');
    }
  }
  Ok(out)
}

/// Upper bound in bytes for a `BranchCacheV2` file holding `heads`.
fn branch2_size_bound(heads: &HeadsByBranch) -> u64 {
  let body = heads.iter().fold(0_u64, |acc, (branch, nodes)| {
    let line = to_u64(BRANCH2_LINE_OVERHEAD).saturating_add(to_u64(branch.len()));
    acc.saturating_add(line.saturating_mul(to_u64(nodes.len())))
  });
  to_u64(BRANCH2_HEADER_MAX).saturating_add(body)
}

/// Whether `branch` survives `branchmap.py:647-650` (`line.split(b" ", 2)` and `label.strip()`)
/// round-trip byte-for-byte.
fn is_branch2_safe(branch: &[u8]) -> bool {
  let (Some(&first), Some(&last)) = (branch.first(), branch.last()) else {
    return false;
  };
  !is_py_ascii_space(first)
    && !is_py_ascii_space(last)
    && !branch.iter().any(|&byte| byte == b'\n' || byte == b'\r')
}

/// Format: Python `bytes.strip()` ASCII whitespace set (`b' \t\n\r\x0b\x0c'`).
fn is_py_ascii_space(byte: u8) -> bool {
  matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Whether all branch names in `heads` can be represented in `rbc-names-v2` and indexed in
/// `rbc-revs-v2`'s 31-bit branch slot. A lone empty branch `b""` serializes as empty bytes, which
/// Mercurial (`rev_cache.py:169`) reads back as zero names instead of `[b""]`, so it is omitted.
fn rbc_names_safe(heads: &HeadsByBranch) -> bool {
  u32::try_from(heads.len()).is_ok_and(|count| count <= RBC_INDEX_MASK)
    && !(heads.len() == 1 && heads.contains_key(&b""[..]))
    && heads.keys().all(|branch| !branch.contains(&0))
}

#[cfg(test)]
mod tests {
  use slates_vcs::{ContentId, ContentStore};

  use super::{
    BRANCH2_BASE, BRANCH2_SERVED, CacheRefused, EntrySource, RBC_CLOSED_BIT, RBC_NAMES_V2,
    RBC_REVS_V2, SlicedFile, StepOutcome, StreamCaches,
  };
  use crate::index::{HgIndex, NewChangeset};
  use crate::render::{StepCopy, entry_head_bound};
  use crate::{Admission, NULL_NODE, Node};

  fn node_of(tag: u8) -> Node {
    let mut node = [0u8; 20];
    node[0] = tag;
    node[1] = tag.wrapping_mul(17);
    node[2] = tag.wrapping_mul(31);
    node[3] = tag.wrapping_mul(53);
    node[19] = tag.wrapping_add(1);
    node
  }

  fn put_text(store: &mut ContentStore, tag: u8) -> ContentId {
    let body = format!("changeset-{tag}\n");
    store.put(body.as_bytes()).expect("admit text")
  }

  fn mk_cs(
    store: &mut ContentStore,
    tag: u8,
    p1: Node,
    p2: Node,
    branch: &'static [u8],
    closed: bool,
  ) -> NewChangeset<'static> {
    NewChangeset {
      node: node_of(tag),
      p1,
      p2,
      flags: 0,
      len: 12,
      text: put_text(store, tag),
      manifest: NULL_NODE,
      closed,
      branch,
    }
  }

  fn hex(node: &Node) -> String {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(node, &mut out);
    String::from_utf8(out).expect("hex utf8")
  }

  fn parse_stream2(mut payload: &[u8]) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
    let read_uvarint = |rest: &mut &[u8]| -> usize {
      let (mut val, mut shift) = (0_u64, 0_u32);
      loop {
        let (&b, tail) = rest.split_first().expect("varint byte");
        *rest = tail;
        val |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
          return usize::try_from(val).expect("usize");
        }
        shift += 7;
      }
    };
    let mut files = Vec::new();
    while let Some((&src, tail)) = payload.split_first() {
      payload = tail;
      let name_len = read_uvarint(&mut payload);
      let data_len = read_uvarint(&mut payload);
      let (name, tail) = payload.split_at(name_len);
      let (data, tail) = tail.split_at(data_len);
      files.push((src, name.to_vec(), data.to_vec()));
      payload = tail;
    }
    files
  }

  fn drain_caches(
    caches: &mut StreamCaches,
    index: &HgIndex,
    store: &ContentStore,
    step_copy: StepCopy,
    turn_room: u64,
  ) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    for _ in 0..10_000 {
      let mut room = Admission::new(turn_room);
      match caches
        .step(
          (index, store),
          (step_copy, u64::MAX),
          &mut room,
          false,
          &mut out,
        )
        .expect("step succeeds")
      {
        StepOutcome::More => {}
        StepOutcome::Deferred => panic!("unexpected defer on fresh room"),
        StepOutcome::Done => break,
      }
    }
    assert!(caches.is_done(), "caches finished");
    let files = parse_stream2(&out);
    assert_eq!(u64::try_from(files.len()).unwrap(), caches.file_count());
    let total_bytes: u64 = files
      .iter()
      .map(|(_, _, b)| u64::try_from(b.len()).unwrap())
      .sum();
    assert_eq!(total_bytes, caches.byte_count());
    assert!(files.iter().all(|(src, _, _)| *src == b'c'));
    files
  }

  /// Empty repository emits zero `[c]` cache files and zero bytes (matching stock hg 7.2).
  #[test]
  fn empty_repo_plans_zero_cache_files() {
    let store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let index = HgIndex::new();
    let mut room = Admission::new(1 << 20);
    let plan = StreamCaches::plan((&index, &store), (&[], false), &mut room).expect("plan");
    assert_eq!(plan.file_count(), 0);
    assert_eq!(plan.byte_count(), 0);
    assert!(plan.is_done());
  }

  /// Single public commit emits exact `branch2-base`, `rbc-names-v2`, and `rbc-revs-v2` (and no
  /// `branch2-served`, matching stock hg 7.2 where `served` inherits `base`).
  #[test]
  fn single_public_commit_emits_exact_branch2_base_and_rbc() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs0 = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"default", false);
    index.append_changesets(&mut store, &[cs0]).expect("append");

    let mut room = Admission::new(1 << 20);
    let mut plan = StreamCaches::plan((&index, &store), (&[], false), &mut room).expect("plan");
    let files = drain_caches(
      &mut plan,
      &index,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );

    assert_eq!(files.len(), 3);
    let n0 = node_of(1);
    let expected_branch2 = format!("{} 0\n{} o default\n", hex(&n0), hex(&n0));
    assert_eq!(files[0].1, BRANCH2_BASE);
    assert_eq!(files[0].2, expected_branch2.as_bytes());
    assert_eq!(files[1].1, RBC_NAMES_V2);
    assert_eq!(files[1].2, b"default");
    assert_eq!(files[2].1, RBC_REVS_V2);
    let mut expected_rbc = Vec::new();
    expected_rbc.extend_from_slice(&n0[..4]);
    expected_rbc.extend_from_slice(&0u32.to_be_bytes());
    assert_eq!(files[2].2, expected_rbc);
  }

  /// Multi-branch DAG with closed branch, reopened/merged topological branch heads, and UTF-8
  /// non-ASCII branch name produces exact `branch2-base`, `rbc-names-v2`, and `rbc-revs-v2`.
  #[test]
  fn multi_branch_closed_merged_and_utf8_heads_match_hg_format() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let n0 = node_of(10);
    let n1 = node_of(11);
    let n2 = node_of(12);
    let n3 = node_of(13);
    let n4 = node_of(14);
    let n5 = node_of(15);
    let rows = [
      // rev 0: default root
      mk_cs(&mut store, 10, NULL_NODE, NULL_NODE, b"default", false),
      // rev 1: feat/café branch head (later superseded through default -> rev 4!)
      mk_cs(&mut store, 11, n0, NULL_NODE, "feat/café".as_bytes(), false),
      // rev 2: closed branch head
      mk_cs(&mut store, 12, n0, NULL_NODE, b"old", true),
      // rev 3: default merges rev 1 (still leaves rev 1 as feat/café head until rev 4!)
      mk_cs(&mut store, 13, n0, n1, b"default", false),
      // rev 4: feat/café off rev 3 (ends rev 1 through default via uncertain walk!)
      mk_cs(&mut store, 14, n3, NULL_NODE, "feat/café".as_bytes(), false),
      // rev 5: second head on default off rev 0 (closed)
      mk_cs(&mut store, 15, n0, NULL_NODE, b"default", true),
    ];
    index.append_changesets(&mut store, &rows).expect("append");

    let mut room = Admission::new(1 << 20);
    let mut plan = StreamCaches::plan((&index, &store), (&[], false), &mut room).expect("plan");
    // Step with tight StepCopy to exercise paced `rbc-revs-v2` slicing across steps.
    let files = drain_caches(
      &mut plan,
      &index,
      &store,
      StepCopy::unlearned(16, 64),
      1 << 20,
    );

    let expected_branch2 = format!(
      "{} 5\n{} o default\n{} c default\n{} o feat/café\n{} c old\n",
      hex(&n5),
      hex(&n3),
      hex(&n5),
      hex(&n4),
      hex(&n2),
    );
    assert_eq!(files[0].1, BRANCH2_BASE);
    assert_eq!(files[0].2, expected_branch2.as_bytes());

    assert_eq!(files[1].1, RBC_NAMES_V2);
    assert_eq!(files[1].2, "default\0feat/café\0old".as_bytes());

    // Branch indices: default=0, feat/café=1, old=2.
    assert_eq!(files[2].1, RBC_REVS_V2);
    let mut expected_rbc = Vec::new();
    for (node, idx, closed) in [
      (n0, 0u32, false),
      (n1, 1u32, false),
      (n2, 2u32, true),
      (n3, 0u32, false),
      (n4, 1u32, false),
      (n5, 0u32, true),
    ] {
      expected_rbc.extend_from_slice(&node[..4]);
      let info = idx | if closed { RBC_CLOSED_BIT } else { 0 };
      expected_rbc.extend_from_slice(&info.to_be_bytes());
    }
    assert_eq!(files[2].2, expected_rbc);
  }

  fn three_commit_draft_fixture() -> (ContentStore, HgIndex, [Node; 3]) {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let n0 = node_of(1);
    let n1 = node_of(2);
    let n2 = node_of(3);
    let rows = [
      mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"default", false),
      mk_cs(&mut store, 2, n0, NULL_NODE, b"draft-br", false),
      mk_cs(&mut store, 3, n1, NULL_NODE, b"default", false),
    ];
    index.append_changesets(&mut store, &rows).expect("append");
    (store, index, [n0, n1, n2])
  }

  /// Non-publishing repo with partial public prefix emits `branch2-base` for `0..first_mutable`
  /// plus `branch2-served` when no obsmarkers exist, and omits `branch2-served` when markers exist.
  #[test]
  fn non_publishing_partial_draft_splits_base_and_served() {
    let (store, index, [n0, n1, n2]) = three_commit_draft_fixture();
    let mut room = Admission::new(1 << 20);
    let mut plan = StreamCaches::plan((&index, &store), (&[n1], false), &mut room).expect("plan");
    let files = drain_caches(
      &mut plan,
      &index,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );
    assert_eq!(files.len(), 4);
    assert_eq!(files[0].1, BRANCH2_BASE);
    assert_eq!(
      files[0].2,
      format!("{} 0\n{} o default\n", hex(&n0), hex(&n0)).as_bytes()
    );
    assert_eq!(files[1].1, BRANCH2_SERVED);
    assert_eq!(
      files[1].2,
      format!(
        "{} 2\n{} o default\n{} o draft-br\n",
        hex(&n2),
        hex(&n2),
        hex(&n1)
      )
      .as_bytes()
    );
    assert_eq!(files[2].1, RBC_NAMES_V2);
    assert_eq!(files[3].1, RBC_REVS_V2);
  }

  /// Non-publishing repos with obsmarkers omit `branch2-served`; all-draft repos (`first_mutable == 0`)
  /// emit the empty `-1` `branch2-base` header alongside `branch2-served`.
  #[test]
  fn non_publishing_markers_and_all_draft_base_headers() {
    let (store, index, [n0, n1, _]) = three_commit_draft_fixture();
    let mut room = Admission::new(1 << 20);
    let mut plan_m = StreamCaches::plan((&index, &store), (&[n1], true), &mut room).expect("plan");
    let files_m = drain_caches(
      &mut plan_m,
      &index,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );
    assert_eq!(files_m.len(), 3);
    assert_eq!(files_m[0].1, BRANCH2_BASE);
    assert_eq!(files_m[1].1, RBC_NAMES_V2);
    assert_eq!(files_m[2].1, RBC_REVS_V2);

    let mut plan_all_draft =
      StreamCaches::plan((&index, &store), (&[n0], false), &mut room).expect("plan");
    let files_d = drain_caches(
      &mut plan_all_draft,
      &index,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );
    assert_eq!(files_d.len(), 4);
    assert_eq!(files_d[0].1, BRANCH2_BASE);
    assert_eq!(
      files_d[0].2,
      b"0000000000000000000000000000000000000000 -1\n"
    );
    assert_eq!(files_d[1].1, BRANCH2_SERVED);
  }

  /// Invalid UTF-8 branch names omit all caches safely; newline/whitespace branch names omit
  /// `branch2-*` while keeping `rbc-*`; NUL branch names omit `rbc-*` while keeping `branch2-*`.
  #[test]
  fn exotic_branch_names_are_safely_guarded() {
    // 1. Invalid UTF-8 raw bytes -> 0 files.
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"raw-\xff-br", false);
    index.append_changesets(&mut store, &[cs]).expect("append");
    let mut room = Admission::new(1 << 20);
    let plan = StreamCaches::plan((&index, &store), (&[], false), &mut room).expect("plan");
    assert_eq!(plan.file_count(), 0);

    // 2. Trailing space -> omits branch2-*, keeps rbc-*.
    let mut index2 = HgIndex::new();
    let cs2 = mk_cs(&mut store, 2, NULL_NODE, NULL_NODE, b"spaced ", false);
    index2
      .append_changesets(&mut store, &[cs2])
      .expect("append");
    let mut plan2 = StreamCaches::plan((&index2, &store), (&[], false), &mut room).expect("plan");
    let files2 = drain_caches(
      &mut plan2,
      &index2,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );
    assert_eq!(files2.len(), 2);
    assert_eq!(files2[0].1, RBC_NAMES_V2);
    assert_eq!(files2[1].1, RBC_REVS_V2);

    // 3. Embedded NUL -> omits rbc-*, keeps branch2-base.
    let mut index3 = HgIndex::new();
    let cs3 = mk_cs(&mut store, 3, NULL_NODE, NULL_NODE, b"a\0b", false);
    index3
      .append_changesets(&mut store, &[cs3])
      .expect("append");
    let mut plan3 = StreamCaches::plan((&index3, &store), (&[], false), &mut room).expect("plan");
    let files3 = drain_caches(
      &mut plan3,
      &index3,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );
    assert_eq!(files3.len(), 1);
    assert_eq!(files3[0].1, BRANCH2_BASE);
  }

  /// Admission exhaustion defers cleanly when `has_prior_output` is true and refuses `Past` when
  /// nothing has been emitted on the turn yet.
  #[test]
  fn tight_admission_defers_with_prior_output_and_refuses_when_empty() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"default", false);
    index.append_changesets(&mut store, &[cs]).expect("append");

    let mut plan_room = Admission::new(1 << 20);
    let mut plan =
      StreamCaches::plan((&index, &store), (&[], false), &mut plan_room).expect("plan");
    let mut out = Vec::new();
    let mut tiny = Admission::new(1);
    let deferred = plan
      .step(
        (&index, &store),
        (StepCopy::unlearned(64, 64), 64),
        &mut tiny,
        true,
        &mut out,
      )
      .expect("defers cleanly");
    assert_eq!(deferred, StepOutcome::Deferred);
    assert!(out.is_empty());

    let mut tiny2 = Admission::new(1);
    let refused = plan.step(
      (&index, &store),
      (StepCopy::unlearned(64, 64), 64),
      &mut tiny2,
      false,
      &mut out,
    );
    assert!(matches!(refused, Err(CacheRefused::Past(_))));
  }

  /// R1 P4 (`rev_cache.py:169`): a lone empty branch `b""` omits both `branch2-*` and `rbc-*`,
  /// while `[b"", b"default"]` omits `branch2-*` but still emits valid non-empty `rbc-names-v2`
  /// (`b"\0default"`) and `rbc-revs-v2`.
  #[test]
  fn lone_empty_branch_omits_rbc_while_multi_branch_with_empty_keeps_rbc() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut lone_index = HgIndex::new();
    let cs0 = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"", false);
    lone_index
      .append_changesets(&mut store, &[cs0])
      .expect("append");
    let mut room = Admission::new(1 << 20);
    let lone_plan =
      StreamCaches::plan((&lone_index, &store), (&[], false), &mut room).expect("plan");
    assert_eq!(lone_plan.file_count(), 0);
    assert_eq!(lone_plan.byte_count(), 0);

    let mut both_index = HgIndex::new();
    let n0 = node_of(1);
    let rows = [
      mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"", false),
      mk_cs(&mut store, 2, n0, NULL_NODE, b"default", false),
    ];
    both_index
      .append_changesets(&mut store, &rows)
      .expect("append");
    let mut both_plan =
      StreamCaches::plan((&both_index, &store), (&[], false), &mut room).expect("plan");
    let files = drain_caches(
      &mut both_plan,
      &both_index,
      &store,
      StepCopy::unlearned(u64::MAX, 64),
      1 << 20,
    );
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].1, RBC_NAMES_V2);
    assert_eq!(files[0].2, b"\0default");
    assert_eq!(files[1].1, RBC_REVS_V2);
    assert_eq!(files[1].2.len(), 16);
  }

  /// R1 P3: `StreamCaches::plan` and `group_heads` charge branch-head slices, map entries, and
  /// branch-name bytes to `admission` before allocating, refusing `CacheRefused::Past` on a tight
  /// budget even when invalid UTF-8 branch names would otherwise return an empty plan.
  #[test]
  fn plan_and_group_heads_charge_admission_before_allocating() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs = mk_cs(
      &mut store,
      1,
      NULL_NODE,
      NULL_NODE,
      b"raw-\xff-long-branch-name",
      false,
    );
    index.append_changesets(&mut store, &[cs]).expect("append");

    // Zero room refuses before `BranchHeads::answer()` is even called (non-vacuity via `answered`).
    let mut zero = Admission::new(0);
    assert!(matches!(
      StreamCaches::plan((&index, &store), (&[], false), &mut zero),
      Err(CacheRefused::Past(_))
    ));
    assert_eq!(
      index.branch_heads().answered(),
      0,
      "plan must refuse before calling BranchHeads::answer()"
    );

    // Room for `all_revs` (`u32`) + `(Node, bool)` alone, not for the map entry + branch bytes.
    let too_small =
      u64::try_from(core::mem::size_of::<u32>() + core::mem::size_of::<(Node, bool)>()).unwrap();
    let mut tight = Admission::new(too_small);
    assert!(matches!(
      StreamCaches::plan((&index, &store), (&[], false), &mut tight),
      Err(CacheRefused::Past(_))
    ));

    // Generous room accounts for `all_revs` + `group_heads` and returns an empty plan for raw UTF-8.
    let mut generous = Admission::new(1 << 20);
    let before = generous.left();
    let plan = StreamCaches::plan((&index, &store), (&[], false), &mut generous).expect("plan");
    assert_eq!(plan.file_count(), 0);
    assert!(generous.left() < before, "plan must charge group_heads");
  }

  /// W9 R2/R3 P3: `BranchHeads::prefix_heads` matches `BranchHeads::served(..., empty)` and
  /// `StreamCaches::plan` charges `prefix_head_count` strictly before allocating `base_revs`
  /// (verified on both sides of the exact `count * size_of::<u32>()` threshold).
  #[test]
  fn prefix_heads_matches_served_and_refuses_tight_admission_before_allocating() {
    let (store, index, [_, n1, _]) = three_commit_draft_fixture();
    let served_oracle = index
      .branch_heads()
      .served((&index, &store), 1, core::iter::empty())
      .expect("served");
    let count = index
      .branch_heads()
      .prefix_head_count((&index, &store), 1)
      .expect("count");
    let prefix = index
      .branch_heads()
      .prefix_heads((&index, &store), 1, count)
      .expect("prefix");
    assert_eq!(prefix, served_oracle);

    // Measure exact `all_revs + group_heads` charge so `group_heads` completes and refusal lands
    // specifically on `admission.charge_items::<u32>(count)` inside `render_branch2_base`.
    let head_count = index.branch_heads().head_count();
    let mut group_probe = Admission::new(1 << 20);
    group_probe
      .charge_items::<u32>(head_count)
      .expect("all_revs charge");
    let all_revs = index.branch_heads().answer();
    let _ = super::group_heads((&index, &store), &all_revs, &mut group_probe).expect("group_heads");
    let group_cost = (1 << 20) - group_probe.left();
    let u32_bytes = u64::try_from(core::mem::size_of::<u32>()).unwrap();
    let prefix_charge = u64::try_from(count).unwrap() * u32_bytes;
    assert!(
      prefix_charge >= u32_bytes,
      "non-vacuity: prefix has at least one head"
    );

    // 1 byte short of `prefix_charge`: `group_heads` completes (`left < size_of::<u32>()`), then
    // `render_branch2_base` refuses at `prefix_head_count` before calling `prefix_heads`.
    let answered_before = index.branch_heads().answered();
    let mut tight = Admission::new(group_cost + prefix_charge - 1);
    let refused = StreamCaches::plan((&index, &store), (&[n1], false), &mut tight);
    assert!(matches!(refused, Err(CacheRefused::Past(_))));
    assert!(
      tight.left() < u32_bytes,
      "group_heads must complete so left ({}) < size_of::<u32>() ({u32_bytes})",
      tight.left()
    );
    assert_eq!(
      index.branch_heads().answered(),
      answered_before + 1,
      "answer() ran once and refusal occurred before calling prefix_heads"
    );

    // Exact `prefix_charge`: passes `prefix_head_count`, calls `prefix_heads` (+2), then refuses
    // at `group_heads(&base_revs)`.
    let answered_before_pass = index.branch_heads().answered();
    let mut exact = Admission::new(group_cost + prefix_charge);
    let refused_after = StreamCaches::plan((&index, &store), (&[n1], false), &mut exact);
    assert!(matches!(refused_after, Err(CacheRefused::Past(_))));
    assert_eq!(
      index.branch_heads().answered(),
      answered_before_pass + 2,
      "non-vacuity: exact prefix_charge allows prefix_heads to execute"
    );
  }

  /// W9 R2/R3: `SlicedFile` and `RbcRevs` slice strictly within `min(step_copy.bytes, byte_cap)`
  /// per step (even when `step_copy.bytes == u64::MAX`).
  #[test]
  fn small_cache_files_and_rbc_revs_slice_under_byte_cap() {
    let (store, index, [_, n1, _]) = three_commit_draft_fixture();
    let mut plan_room = Admission::new(1 << 20);
    let mut plan =
      StreamCaches::plan((&index, &store), (&[n1], false), &mut plan_room).expect("plan");
    let cap = 48_u64;
    let mut out = Vec::new();
    let mut steps = 0_usize;
    for _ in 0..1000 {
      let mut room = Admission::new(1 << 20);
      let before_room = room.left();
      let outcome = plan
        .step(
          (&index, &store),
          (StepCopy::unlearned(u64::MAX, 64), cap),
          &mut room,
          false,
          &mut out,
        )
        .expect("step succeeds");
      assert!(before_room.saturating_sub(room.left()) <= cap);
      steps += 1;
      if outcome == StepOutcome::Done {
        break;
      }
    }
    assert!(plan.is_done());
    assert!(steps > 4, "expected multi-step slicing, got {steps}");
    let names: Vec<&[u8]> = parse_stream2(&out)
      .into_iter()
      .map(|(_, n, _)| n)
      .collect::<Vec<_>>()
      .into_iter()
      .map(|n| match n.as_slice() {
        b"branch2-base" => BRANCH2_BASE,
        b"branch2-served" => BRANCH2_SERVED,
        b"rbc-names-v2" => RBC_NAMES_V2,
        b"rbc-revs-v2" => RBC_REVS_V2,
        other => panic!("unexpected cache file: {other:?}"),
      })
      .collect();
    assert_eq!(
      names,
      vec![BRANCH2_BASE, BRANCH2_SERVED, RBC_NAMES_V2, RBC_REVS_V2]
    );
  }

  fn assert_tight_header_defer_and_refusal(file: &mut SlicedFile, cap: u64, out: &mut Vec<u8>) {
    let mut tiny = Admission::new(10);
    assert_eq!(
      file
        .step((StepCopy::unlearned(cap, 64), cap), (&mut tiny, true), out)
        .expect("defer"),
      StepOutcome::Deferred
    );
    assert!(out.is_empty());

    let mut tiny_fresh = Admission::new(10);
    assert!(matches!(
      file.step(
        (StepCopy::unlearned(cap, 64), cap),
        (&mut tiny_fresh, false),
        out,
      ),
      Err(CacheRefused::Past(_))
    ));
    assert!(out.is_empty());
  }

  fn drain_sliced_file_under_cap(file: &mut SlicedFile, cap: u64, out: &mut Vec<u8>) -> usize {
    let mut steps = 0_usize;
    for _ in 0..100 {
      let mut step_room = Admission::new(1 << 20);
      let before = step_room.left();
      let outcome = file
        .step(
          (StepCopy::unlearned(cap, 64), cap),
          (&mut step_room, false),
          out,
        )
        .expect("slice");
      assert!(before.saturating_sub(step_room.left()) <= cap);
      steps += 1;
      if outcome == StepOutcome::Done {
        break;
      }
    }
    steps
  }

  /// W9 R3 P2: `SlicedFile` with `EntrySource::Store` emits `[s]` headers once, slices body bytes
  /// under `byte_cap` and `room`, defers cleanly on `has_prior_output`, and never duplicates
  /// headers or drops bytes across `PastAdmission` retries.
  #[test]
  fn sliced_store_file_emits_exact_bytes_across_defers_and_past_retries() {
    let payload: Vec<u8> = (0..200_u8).collect();
    let mut file = SlicedFile::new(EntrySource::Store, b"phaseroots", payload.clone());
    assert_eq!(file.byte_len(), 200);
    let mut out = Vec::new();
    let cap = 48_u64;

    assert_tight_header_defer_and_refusal(&mut file, cap, &mut out);

    let mut room = Admission::new(1 << 20);
    assert_eq!(
      file
        .step(
          (StepCopy::unlearned(cap, 64), cap),
          (&mut room, false),
          &mut out
        )
        .expect("first slice"),
      StepOutcome::More
    );
    let mut zero = Admission::new(0);
    assert!(matches!(
      file.step(
        (StepCopy::unlearned(cap, 64), cap),
        (&mut zero, false),
        &mut out,
      ),
      Err(CacheRefused::Past(_))
    ));
    let steps = 1 + drain_sliced_file_under_cap(&mut file, cap, &mut out);
    assert!(steps > 4, "expected multi-step slicing, got {steps}");
    assert_eq!(
      parse_stream2(&out),
      vec![(b's', b"phaseroots".to_vec(), payload)]
    );
  }

  /// W9 R4 P4: `SlicedFile::step` with `has_prior_output = true` defers with zero bytes written
  /// and zero admission charged when `room.left() >= head_bound` but `budget < head_bound` (from
  /// either `byte_cap` or `step_copy.bytes`), while a fresh step (`has_prior_output = false`)
  /// still makes forward progress.
  #[test]
  fn sliced_file_header_defers_when_budget_below_head_bound_with_prior_output() {
    let mut file = SlicedFile::new(EntrySource::Store, b"phaseroots", vec![1, 2, 3, 4]);
    let head_bound = entry_head_bound(b"phaseroots");
    let start_room = head_bound + 64;
    let mut room = Admission::new(start_room);
    let mut out = Vec::new();

    let by_cap = file
      .step(
        (StepCopy::unlearned(u64::MAX, 64), head_bound - 1),
        (&mut room, true),
        &mut out,
      )
      .expect("defers on byte_cap");
    assert_eq!(by_cap, StepOutcome::Deferred);
    assert!(out.is_empty());
    assert_eq!(room.left(), start_room);

    let by_step = file
      .step(
        (StepCopy::unlearned(head_bound - 1, 64), u64::MAX),
        (&mut room, true),
        &mut out,
      )
      .expect("defers on step_copy");
    assert_eq!(by_step, StepOutcome::Deferred);
    assert!(out.is_empty());
    assert_eq!(room.left(), start_room);

    let fresh = file
      .step(
        (StepCopy::unlearned(u64::MAX, 64), head_bound - 1),
        (&mut room, false),
        &mut out,
      )
      .expect("fresh step emits header");
    assert_eq!(fresh, StepOutcome::More);
    assert!(!out.is_empty());
  }

  /// W9 R4 P4: `StreamCaches::step` at the `rbc-revs-v2` header boundary with
  /// `has_prior_output = true` and `room.left() >= head_bound > byte_cap` returns
  /// `StepOutcome::Deferred` with zero bytes written and preserves the cursor for the next step.
  #[test]
  fn rbc_revs_header_defers_when_byte_cap_below_head_bound_with_prior_output() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"default", false);
    index.append_changesets(&mut store, &[cs]).expect("append");
    let mut plan_room = Admission::new(1 << 20);
    let mut plan =
      StreamCaches::plan((&index, &store), (&[], false), &mut plan_room).expect("plan");

    let mut prefix = Vec::new();
    for _ in 0..2 {
      let mut step_room = Admission::new(1 << 20);
      let outcome = plan
        .step(
          (&index, &store),
          (StepCopy::unlearned(u64::MAX, 64), u64::MAX),
          &mut step_room,
          false,
          &mut prefix,
        )
        .expect("small cache file");
      assert_eq!(outcome, StepOutcome::More);
    }
    let prefix_names: Vec<Vec<u8>> = parse_stream2(&prefix)
      .into_iter()
      .map(|(_, n, _)| n)
      .collect();
    assert_eq!(
      prefix_names,
      vec![BRANCH2_BASE.to_vec(), RBC_NAMES_V2.to_vec()]
    );

    let head_bound = entry_head_bound(RBC_REVS_V2);
    let start_room = head_bound + 64;
    let mut room = Admission::new(start_room);
    let mut out = Vec::new();
    let deferred = plan
      .step(
        (&index, &store),
        (StepCopy::unlearned(u64::MAX, 64), head_bound - 1),
        &mut room,
        true,
        &mut out,
      )
      .expect("defers on rbc header byte_cap");
    assert_eq!(deferred, StepOutcome::Deferred);
    assert!(out.is_empty());
    assert_eq!(room.left(), start_room);

    let done = plan
      .step(
        (&index, &store),
        (StepCopy::unlearned(u64::MAX, 64), u64::MAX),
        &mut room,
        false,
        &mut out,
      )
      .expect("finishes rbc-revs-v2");
    assert_eq!(done, StepOutcome::Done);
    assert_eq!(parse_stream2(&out)[0].1, RBC_REVS_V2);
  }

  /// Do: plan and stream `[c]` cache files with paced capture enabled (including `branch2-base`,
  /// `branch2-served`, `rbc-names-v2`, `rbc-revs-v2`), seal the snapshot on completion, then replay
  /// via [`StreamCaches::from_cached`] and verify tight-admission fallback. Expect: replayed wire
  /// bytes match the live stream byte-for-byte, incomplete capture returns `None`, and tight
  /// admission refuses `from_cached` before allocating.
  #[test]
  fn captured_stream_caches_replay_byte_identically_and_honor_admission() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs0 = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"default", false);
    let cs1 = mk_cs(&mut store, 2, cs0.node, NULL_NODE, b"topic", false);
    let cs2 = mk_cs(&mut store, 3, cs1.node, NULL_NODE, b"topic", true);
    index
      .append_changesets(&mut store, &[cs0, cs1, cs2])
      .expect("append");
    let draft = [cs1.node];
    let mut room = Admission::new(1 << 20);
    let mut live = StreamCaches::plan((&index, &store), (&draft, false), &mut room).expect("plan");
    assert!(live.enable_capture(1 << 20, &mut room));
    assert!(live.take_completed_capture().is_none());

    let mut live_out = Vec::new();
    loop {
      let outcome = live
        .step(
          (&index, &store),
          (StepCopy::unlearned(32, 64), 32),
          &mut room,
          false,
          &mut live_out,
        )
        .expect("step live");
      if outcome == StepOutcome::Done {
        break;
      }
    }
    let snapshot = live
      .take_completed_capture()
      .expect("completed snapshot after Done");
    assert_eq!(snapshot.file_count(), 4);
    assert!(snapshot.byte_len() > 0);

    let mut tight = Admission::new(snapshot.byte_len().saturating_sub(1));
    assert!(matches!(
      StreamCaches::from_cached(snapshot.clone(), &mut tight),
      Err(CacheRefused::Past(_))
    ));

    let mut replay_room = Admission::new(1 << 20);
    let mut replayed = StreamCaches::from_cached(snapshot, &mut replay_room).expect("from_cached");
    let mut replay_out = Vec::new();
    loop {
      let outcome = replayed
        .step(
          (&index, &store),
          (StepCopy::unlearned(32, 64), 32),
          &mut replay_room,
          false,
          &mut replay_out,
        )
        .expect("step replay");
      if outcome == StepOutcome::Done {
        break;
      }
    }
    assert_eq!(replay_out, live_out);
  }

  /// Do: plan `[c]` caches for a multi-revision repo whose `rbc-revs-v2` exceeds the caller's
  /// remaining `Admission`, then call `enable_capture` with a generous `max_bytes`. Expect:
  /// `enable_capture` returns `false`, charges zero extra bytes to `admission`, streams all `[c]`
  /// files cleanly to `Done`, and produces `None` from `take_completed_capture`.
  #[test]
  fn enable_capture_skips_cleanly_under_tight_admission_without_buffering() {
    let mut store = ContentStore::new(4 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let mut prev = NULL_NODE;
    for rev in 1..=255_u8 {
      let cs = mk_cs(&mut store, rev, prev, NULL_NODE, b"default", false);
      prev = cs.node;
      index.append_changesets(&mut store, &[cs]).expect("append");
    }
    let mut probe_room = Admission::new(1 << 20);
    let probe = StreamCaches::plan((&index, &store), (&[], false), &mut probe_room).expect("probe");
    let plan_spent = (1_u64 << 20).saturating_sub(probe_room.left());
    assert!(probe.byte_count() > 2000);

    // Give enough room for StreamCaches::plan plus 64 B, far less than probe.byte_count().
    let mut tight = Admission::new(plan_spent.saturating_add(64));
    let mut live = StreamCaches::plan((&index, &store), (&[], false), &mut tight).expect("plan");
    let before_capture = tight.left();
    assert!(!live.enable_capture(1 << 20, &mut tight));
    assert!(!live.is_capturing());
    assert_eq!(
      tight.left(),
      before_capture,
      "declined capture must not charge admission"
    );

    let mut out = Vec::new();
    let mut step_room = Admission::new(1 << 20);
    loop {
      let outcome = live
        .step(
          (&index, &store),
          (StepCopy::unlearned(256, 64), 256),
          &mut step_room,
          false,
          &mut out,
        )
        .expect("step");
      if outcome == StepOutcome::Done {
        break;
      }
    }
    assert!(live.take_completed_capture().is_none());
    assert!(!out.is_empty());
  }

  /// Asserts `from_cached` refuses `boundary` atomically without deducting from `Admission` and
  /// that immediate `StreamCaches::plan` fallback produces byte-exact `cold_entries`.
  fn assert_boundary_fallback(
    snapshot: &super::CachedStreamCaches,
    (index, store): (&HgIndex, &ContentStore),
    boundary: u64,
    cold_entries: &[(u8, Vec<u8>, Vec<u8>)],
  ) {
    let mut room = Admission::new(boundary);
    let refused = StreamCaches::from_cached(snapshot.clone(), &mut room);
    assert!(matches!(refused, Err(CacheRefused::Past(_))));
    assert_eq!(room.left(), boundary);
    let mut fallback =
      StreamCaches::plan((index, store), (&[], false), &mut room).expect("plan fallback");
    assert_eq!(
      drain_caches(
        &mut fallback,
        index,
        store,
        StepCopy::unlearned(256, 64),
        1 << 20
      ),
      cold_entries
    );
  }

  /// R2 Blocker #1 regression: do call [`StreamCaches::from_cached`] with an [`Admission`] budget
  /// strictly inside `[cached.bytes, cached.bytes + entries.len() * size_of::<SlicedFile>())`,
  /// then immediately fall back to [`StreamCaches::plan`] on the same `Admission` (matching
  /// `getbundle::plan_stream_caches`). Expect: `from_cached` refuses atomically with
  /// `CacheRefused::Past`, leaves `admission.left()` completely unchanged (zero bytes leaked), and
  /// the subsequent `StreamCaches::plan` fallback succeeds with byte-exact parity to a cold clone.
  #[test]
  fn from_cached_boundary_refusal_preserves_admission_for_plan_fallback() {
    let mut store = ContentStore::new(8 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let mut prev = NULL_NODE;
    for rev in 1..=255_u8 {
      let cs = mk_cs(&mut store, rev, prev, NULL_NODE, b"default", false);
      prev = cs.node;
      index.append_changesets(&mut store, &[cs]).expect("append");
    }

    let step = StepCopy::unlearned(256, 64);
    let mut prime_room = Admission::new(1 << 20);
    let mut live =
      StreamCaches::plan((&index, &store), (&[], false), &mut prime_room).expect("plan");
    assert!(live.enable_capture(1 << 20, &mut prime_room));
    let cold_bytes = drain_caches(&mut live, &index, &store, step, 1 << 20);
    let snapshot = live.take_completed_capture().expect("completed snapshot");
    let overhead =
      super::to_u64(snapshot.entries().len()) * super::to_u64(core::mem::size_of::<SlicedFile>());
    assert!(overhead > 0);

    for boundary in [snapshot.byte_len(), snapshot.byte_len() + overhead - 1] {
      assert_boundary_fallback(&snapshot, (&index, &store), boundary, &cold_bytes);
    }

    let exact = snapshot.admission_bytes().expect("admission_bytes");
    assert_eq!(exact, snapshot.byte_len() + overhead);
    let mut exact_room = Admission::new(exact);
    let mut replayed =
      StreamCaches::from_cached(snapshot, &mut exact_room).expect("exact budget succeeds");
    assert_eq!(exact_room.left(), 0);
    assert_eq!(
      drain_caches(&mut replayed, &index, &store, step, 1 << 20),
      cold_bytes
    );
  }

  /// R3 P4 #1 regression test: [`StreamCaches::from_cached`] takes [`CachedStreamCaches`] by value
  /// and moves each entry's `Vec<u8>` buffer directly into [`SlicedFile`] without a second clone
  /// (verified by identical heap buffer pointers before and after move).
  #[test]
  fn from_cached_moves_buffers_without_second_clone() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("store");
    let mut index = HgIndex::new();
    let cs0 = mk_cs(&mut store, 1, NULL_NODE, NULL_NODE, b"default", false);
    let cs1 = mk_cs(&mut store, 2, cs0.node, NULL_NODE, b"topic", false);
    index
      .append_changesets(&mut store, &[cs0, cs1])
      .expect("append");
    let mut room = Admission::new(1 << 20);
    let mut live = StreamCaches::plan((&index, &store), (&[], false), &mut room).expect("plan");
    assert!(live.enable_capture(1 << 20, &mut room));
    let _ = drain_caches(
      &mut live,
      &index,
      &store,
      StepCopy::unlearned(64, 64),
      1 << 20,
    );
    let snapshot = live.take_completed_capture().expect("completed snapshot");
    let expected_ptrs: Vec<(*const u8, usize)> = snapshot
      .entries()
      .iter()
      .map(|(_, body)| (body.as_ptr(), body.len()))
      .collect();
    assert!(!expected_ptrs.is_empty());
    assert!(expected_ptrs.iter().all(|(_, len)| *len > 0));

    let mut replay_room = Admission::new(snapshot.admission_bytes().expect("admission_bytes"));
    let replayed = StreamCaches::from_cached(snapshot, &mut replay_room).expect("from_cached");
    let moved_ptrs: Vec<(*const u8, usize)> = replayed
      .small
      .iter()
      .map(|file| (file.bytes.as_ptr(), file.bytes.len()))
      .collect();
    assert_eq!(
      moved_ptrs, expected_ptrs,
      "from_cached must move Vec<u8> buffers directly with zero second clone"
    );
  }
}
