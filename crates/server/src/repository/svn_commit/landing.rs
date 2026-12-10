//! A Subversion changeset's landing on the node's changeset store (C2 of Ada's close list; A-767 item 1; main's rulings
//! of 2026-11-20 20:30 and 21:05): the store is the truth of a repository's history, the partition's register holds
//! only what the fleet commits at f+1.
//!
//! **The order.** Every record a Subversion repository takes (a revision, a lock verb's entries, a revision's
//! properties, the UUID, a deltified text) is checked, then landed whole on the store as one changeset, durable, then
//! committed in the register by an entry naming its sequence ([`reference`](fn@reference)), with the green's version
//! where it moves one; the client is answered after both. The register never holds the record's bytes.
//!
//! **The sequence** is the repository's changeset count: its creation is 0, and each record the register names is the
//! next. It is read from the register when the changeset is landed ([`next_sequence`]), never kept beside it, so a
//! changeset landed and never named (a crash, or a register's refusal, between the two) is taken again by the next
//! landing, its row in the store replaced. A recovery applies only what the register named; a changeset past that is
//! dropped, and the client, never answered, commits it again once.
//!
//! **The landing turn** ([`turn`]): a repository lands one changeset at a time, from its check to its register's
//! commit, so two commits never both pass the check against the same youngest revision while one is landing. A commit
//! waiting for the turn waits as a task, woken when the turn is given back, never polled.
//!
//! **The read back** ([`changeset_record`]): a recovery or a rebuild reads each named changeset's record from the store,
//! a piece at a time past one piece, before its replay; the replay is then the live path's own (`commit_record`, a
//! revision's `RevisionReplay`).
//!
//! **A commit's texts** (C2 stage B; `W13.2-D2`): a client's commit lands the texts it brings in its changeset, so the
//! store holds every text its history names ([`land_changeset`]): a `Payload` section of the texts' bytes, each whole;
//! a `Texts` section naming each by its path, identity and length and its place in that payload (`slates_store::texts`,
//! the format every tool shares), which the store indexes so it makes any of them again (`StoreHandle::text`); then the
//! `Record`. Small changesets (`payload_len + texts_len + records_len <= PIECE_BYTES`) assemble all three sections in
//! memory for one `StoreHandle::land` IPC message. Larger changesets stream through a sliced landing: off-owner
//! [`PreDigestedSlab`] waves bounded by `ShardBudget` (holding at most one multi-MiB slab per active helper, filled in
//! `min(copy_slice_bytes, PIECE_BYTES)` paced slices) when `payload_len > PIECE_BYTES`, or one `PIECE_BYTES` buffer at
//! a time under tight budget or `<= PIECE_BYTES` payloads. One flush commits the three. Every reader reads a stored
//! text a piece at a time back from there (C2 stage B part 2), and nothing keeps it in RAM once its revision stands.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use blake3::hazmat::{
  ChainingValue, HasherExt as _, Mode, merge_subtrees_non_root, merge_subtrees_root,
};
use slates_db::catalog::RepositoryId;
use slates_machine::{Derived, derived};
use slates_store::digest::{PreDigestContext, PreDigestedSlab, predigest_slab_cap};
use slates_store::log::{Header, SectionKind, Tool};
use slates_store::owner::{OwnerError, Part, SlicedLanding, StoreHandle};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};

use super::Uncommitted;
use crate::state::ShardState;
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, HelperCancelGuard, InFlightBatchGuard, ShardBudgetGuard,
};

/// Format: the register's reference to a Subversion changeset on the store: this mark, then its sequence, eight bytes
/// little-endian.
const MARK: &[u8] = b"slates svn changeset 1\n";

/// Shape: a reference's length: the mark and the sequence.
const REFERENCE_BYTES: usize = MARK.len() + 8;

/// The register's reference to changeset `sequence` (module docs).
pub(crate) fn reference(sequence: u64) -> Vec<u8> {
  let mut bytes = Vec::with_capacity(REFERENCE_BYTES);
  bytes.extend_from_slice(MARK);
  bytes.extend_from_slice(&sequence.to_le_bytes());
  bytes
}

/// The sequence a register's reference names; none for bytes that are not one.
pub(crate) fn sequence_of(bytes: &[u8]) -> Option<u64> {
  let rest = bytes.strip_prefix(MARK)?;
  let digits: [u8; size_of::<u64>()] = rest.try_into().ok()?;
  Some(u64::from_le_bytes(digits))
}

/// The sequence repository `repository`'s next changeset lands at: how many its register names (module docs).
pub(crate) fn next_sequence(state: &ShardState, repository: RepositoryId) -> u64 {
  let named = state.db.partition().repositories().object_count(repository);
  u64::try_from(named).unwrap_or(u64::MAX)
}

/// The store's header of repository `repository`'s changeset `sequence`, landed under the store's standing grant
/// `grant` (its `G` row, R10: the landing's provenance).
pub(crate) fn header(repository: RepositoryId, sequence: u64, grant: u64) -> Header {
  Header {
    tool: Tool::Subversion,
    repository: u128::from_be_bytes(repository.bytes),
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  }
}

/// Counter: Subversion changesets landed on the node's store. Format: a counter name in the status report.
pub(crate) const LANDED: &str = "repository.svn.changeset_landed";
/// Counter: Subversion changesets the store refused (its owner busy or gone, or its write failed), answered
/// [`Uncommitted::Unstored`]: nothing of them is in the register. Format: a counter name.
pub(crate) const UNLANDED: &str = "repository.svn.changeset_unlanded";
/// Counter: Subversion `SectionKind::Payload` bytes landed through [`PreDigestedSlab`] (`W13.2-D2`).
/// Format: a counter name in the status report.
pub(crate) const PREDIGESTED_PAYLOAD_BYTES: &str = "vcs.svn.landing.predigested_payload_bytes";
/// Counter: idle `yield_now()` calls skipped inside the Subversion `Payload` streaming loop under
/// A-783 `others_waiting()` adaptive pacing (`W13.2-D2`). Format: a counter name in the status
/// report.
pub(crate) const LANDING_IDLE_YIELDS_SKIPPED: &str = "vcs.svn.landing.idle_yields_skipped";
/// Counter: small text-carrying Subversion changesets (`payload_len + texts_len + records_len <=
/// PIECE_BYTES`) collapsed from 8 sliced IPC hops into one `StoreHandle::land` message (`W13.2-D2`).
/// Format: a counter name in the status report.
pub(crate) const SINGLE_MESSAGE_LANDS: &str = "vcs.svn.commit.single_message_lands";

/// Lands `parts` as repository `repository`'s changeset `sequence` on the node's store `disk`, durable once answered;
/// refused [`Uncommitted::Unstored`] where the store refused it. Counted either way. Called holding the repository's
/// landing turn.
pub(crate) async fn land(
  disk: &StoreHandle,
  (repository, sequence): (RepositoryId, u64),
  parts: Vec<Part>,
) -> Result<(), Uncommitted> {
  let landed = disk
    .land(header(repository, sequence, disk.grant()), parts)
    .await;
  let _ = crate::state::with_state(|state| match &landed {
    Ok(_) => state.count(LANDED, 1),
    Err(refused) => {
      slates_machine::log_line!(
        "slates-server: partition {}: the store refused a Subversion changeset {sequence}: {refused}",
        state.partition
      );
      state.count(UNLANDED, 1);
    }
  });
  landed.map(drop).map_err(|_| Uncommitted::Unstored)
}

/// A text a commit brings, as its changeset names it: the path its row sets it at, its identity and its length. Its
/// bytes are the content store's, held by the commit until its landing ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LandedText {
  /// The repository path.
  pub(crate) path: Vec<u8>,
  /// Its identity (BLAKE3 of its bytes).
  pub(crate) identity: [u8; 32],
  /// Its length.
  pub(crate) len: u64,
}

/// Lands repository `repository`'s changeset `sequence` on the store `disk` (module docs): its `records` alone where the
/// changeset brings no text ([`land`]); in one `StoreHandle::land` message where `payload_len + texts_len +
/// records_len <= PIECE_BYTES` (`W13.2-D2`); else, in one sliced landing whose `Payload` uses off-owner
/// [`PreDigestedSlab`] streaming when `payload_len > PIECE_BYTES`, followed by `Texts` and `Record` sections, durable
/// once answered. One record a changeset is a commit's; an import's batch lands its revisions' records together (C2
/// stage C). Refused `Unstored` where the store refused it, `NotHeld` where a text is not whole in the content store;
/// nothing of a refused one is visible. Counted.
pub(crate) async fn land_changeset(
  disk: &StoreHandle,
  (repository, sequence): (RepositoryId, u64),
  records: Vec<Vec<u8>>,
  texts: &[LandedText],
) -> Result<(), Uncommitted> {
  #[cfg(test)]
  if REFUSE_LANDING.with(std::cell::Cell::get) {
    return Err(Uncommitted::Unstored);
  }
  if texts.is_empty() {
    return land(
      disk,
      (repository, sequence),
      records
        .into_iter()
        .map(|record| (SectionKind::Record, record))
        .collect(),
    )
    .await;
  }
  let (payload_len, texts_len, places) = measured(texts).await?;
  let records_len = total_records_bytes(&records);
  let piece_cap = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
  let single_message = payload_len
    .saturating_add(texts_len)
    .saturating_add(records_len)
    <= piece_cap;
  let landed = if single_message {
    land_single_message(
      disk,
      (repository, sequence),
      records,
      texts,
      (payload_len, texts_len, &places),
    )
    .await
  } else {
    land_sliced(
      disk,
      (repository, sequence),
      records,
      texts,
      (payload_len, texts_len, places),
    )
    .await
  };
  record_changeset_landing(sequence, single_message, &landed);
  landed
}

/// Sums byte lengths across all `Record` sections in `records`.
fn total_records_bytes(records: &[Vec<u8>]) -> u64 {
  records.iter().fold(0u64, |acc, bytes| {
    acc.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
  })
}

/// Records landing counters and refusal diagnostics for [`land_changeset`].
fn record_changeset_landing(sequence: u64, single_message: bool, landed: &Result<(), Uncommitted>) {
  let _ = crate::state::with_state(|state| match landed {
    Ok(()) => {
      state.count(LANDED, 1);
      if single_message {
        state.count(SINGLE_MESSAGE_LANDS, 1);
      }
    }
    Err(refused) => {
      slates_machine::log_line!(
        "slates-server: partition {}: the store refused a Subversion changeset {sequence} with its texts: \
         {refused:?}",
        state.partition
      );
      state.count(UNLANDED, 1);
    }
  });
}

#[cfg(test)]
thread_local! {
  /// A test's store that refuses every changeset (as a full or failed disk does): [`land_changeset`] answers `Unstored`.
  pub(crate) static REFUSE_LANDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Shape: the sections of a changeset that brings texts besides its records: its `Payload` and its `Texts`.
const SECTIONS_BESIDE_RECORDS: u16 = 2;

/// Format: BLAKE3 leaf chunk width in bytes (`blake3::CHUNK_LEN = 1024`, BLAKE3 paper §2.1).
const CHUNK_LEN_U64: u64 = 1024;

/// Format: maximum BLAKE3 chaining-value stack depth for any input `< 2^64` bytes
/// (`64 - log2(1024) + 1 = 55`, matching `blake3` `MAX_DEPTH + 1` with lazy equal-pair collapsing;
/// BLAKE3 paper §2.1).
const MAX_CV_STACK_DEPTH: usize = 55;

/// Derived per-slice byte cap inside [`PayloadCursor::fill_slab_paced`] (R3):
/// `min(state.config.copy_slice_bytes(), PIECE_BYTES).max(1)`, bounding both large-file memcpy
/// bursts (half the shard's live quantum at the measured memcpy rate) and small-file
/// `ContentStore::run_at` lookup runs to at most one store piece per state borrow.
fn derived_fill_piece_bytes(state: &ShardState) -> Derived<usize> {
  let copy_slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
  derived!(
    copy_slice.clamp(1, PIECE_BYTES),
    "min(DaemonConfig::copy_slice_bytes, slates_store::store::PIECE_BYTES).max(1)",
    [
      "DaemonConfig::copy_slice_bytes",
      "slates_store::store::PIECE_BYTES",
    ]
  )
}

/// Streaming cursor reading contiguous bytes across `texts` from the shard's content store in
/// `min(copy_slice_bytes, PIECE_BYTES)` paced slices per slab.
struct PayloadCursor<'a> {
  texts: &'a [LandedText],
  text_idx: usize,
  text_offset: u64,
  payload_offset: u64,
}

impl<'a> PayloadCursor<'a> {
  fn new(texts: &'a [LandedText]) -> Self {
    Self {
      texts,
      text_idx: 0,
      text_offset: 0,
      payload_offset: 0,
    }
  }

  /// Advances past any exhausted (`text_offset >= len`) entries and returns the active text.
  fn current_text(&mut self) -> Option<&'a LandedText> {
    while let Some(text) = self.texts.get(self.text_idx) {
      if self.text_offset < text.len {
        return Some(text);
      }
      self.text_idx = self.text_idx.saturating_add(1);
      self.text_offset = 0;
    }
    None
  }

  /// Fills `buffer` with exact `take` bytes starting at `self.payload_offset` from the shard's
  /// content store in `min(copy_slice_bytes, PIECE_BYTES)` slices, calling [`pace_payload_step`]
  /// between slices so Shard 0 stays under its step quantum even across thousands of tiny texts.
  async fn fill_slab_paced(
    &mut self,
    take: usize,
    buffer: &mut Vec<u8>,
    (step_start, idle_skips): (&mut u64, &mut u64),
  ) -> Result<(), Uncommitted> {
    buffer.clear();
    if take == 0 {
      return Ok(());
    }
    if buffer.capacity() < take {
      buffer
        .try_reserve_exact(take)
        .map_err(|_| Uncommitted::Unstored)?;
    }
    while buffer.len() < take {
      let deadline = (*step_start).saturating_add(crate::config::STEP_QUANTUM_CEILING_NS);
      let progressed = crate::state::with_state(|state| {
        let slice_cap = derived_fill_piece_bytes(state).get();
        let slice_target = buffer.len().saturating_add(slice_cap).min(take);
        crate::vcs_store::within_budget(state, 0, |stores| {
          let content = stores.content()?;
          self.copy_slice_from_content(content, slice_target, deadline, buffer)
        })
      })
      .flatten();
      if progressed != Some(true) {
        return Err(Uncommitted::NotHeld);
      }
      if buffer.len() < take {
        pace_payload_step(step_start, idle_skips).await;
      }
    }
    Ok(())
  }

  /// Copies up to `slice_target` total bytes in `buffer` from `content`, stopping early once at
  /// least one run has been copied and `deadline` elapses (bounding lookup-heavy tiny texts).
  fn copy_slice_from_content(
    &mut self,
    content: &slates_vcs::ContentStore,
    slice_target: usize,
    deadline: u64,
    buffer: &mut Vec<u8>,
  ) -> Option<bool> {
    let start_len = buffer.len();
    while buffer.len() < slice_target {
      let text = self.current_text()?;
      let run = content.run_at(
        &slates_vcs::ContentId(text.identity),
        text.len,
        self.text_offset,
      )?;
      let want = slice_target.saturating_sub(buffer.len());
      let step = run.len().min(want);
      if step == 0 {
        return None;
      }
      buffer.extend_from_slice(run.get(..step)?);
      let step_u64 = u64::try_from(step).ok()?;
      self.text_offset = self.text_offset.saturating_add(step_u64);
      self.payload_offset = self.payload_offset.saturating_add(step_u64);
      if buffer.len() < slice_target && slates_rt::futures::now_ns() >= deadline {
        break;
      }
    }
    Some(buffer.len() > start_len)
  }
}

/// Collapses small text-carrying changesets (`payload_len + texts_len + records_len <= PIECE_BYTES`)
/// into a single `StoreHandle::land` IPC message (`W13.2-D2`), writing byte-identical sections to
/// [`land_sliced`].
async fn land_single_message(
  disk: &StoreHandle,
  (repository, sequence): (RepositoryId, u64),
  records: Vec<Vec<u8>>,
  texts: &[LandedText],
  (payload_len, texts_len, places): (u64, u64, &[(u64, u64)]),
) -> Result<(), Uncommitted> {
  let payload_cap = usize::try_from(payload_len).map_err(|_| Uncommitted::Unstored)?;
  let texts_cap = usize::try_from(texts_len).map_err(|_| Uncommitted::Unstored)?;
  let mut payload_bytes = Vec::new();
  let mut step_start = slates_rt::futures::now_ns();
  let mut idle_skips = 0u64;
  PayloadCursor::new(texts)
    .fill_slab_paced(
      payload_cap,
      &mut payload_bytes,
      (&mut step_start, &mut idle_skips),
    )
    .await?;
  let payload_id = *blake3::hash(&payload_bytes).as_bytes();
  let mut texts_bytes = Vec::new();
  texts_bytes
    .try_reserve_exact(texts_cap)
    .map_err(|_| Uncommitted::Unstored)?;
  slates_store::texts::put_count(&mut texts_bytes, texts.len());
  for (text, &(offset, len)) in texts.iter().zip(places) {
    slates_store::texts::put_entry(
      &mut texts_bytes,
      &text_entry(text, (payload_id, offset, len)),
    );
  }
  let entries_u64 = u64::try_from(texts.len()).unwrap_or(u64::MAX);
  let _ = crate::state::with_state(|state| {
    let kept = state.refusals.entry(LANDING_TEXT_ENTRIES_MOST).or_insert(0);
    *kept = (*kept).max(entries_u64);
  });
  let mut parts: Vec<Part> = Vec::with_capacity(
    records
      .len()
      .saturating_add(usize::from(SECTIONS_BESIDE_RECORDS)),
  );
  parts.push((SectionKind::Payload, payload_bytes));
  parts.push((SectionKind::Texts, texts_bytes));
  for record in records {
    parts.push((SectionKind::Record, record));
  }
  disk
    .land(header(repository, sequence, disk.grant()), parts)
    .await
    .map(drop)
    .map_err(|_| Uncommitted::Unstored)
}

/// Plain 256-bit BLAKE3 contribution computed off-owner for one [`PreDigestedSlab`] so Shard 0
/// folds the whole `Payload` identity in O(log N) parent merges without touching payload bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PlainSlabDigest {
  /// Whole section `[0..section_len]` covered by one slab (`slab_offset == 0 && is_final`).
  WholeRoot(Identity),
  /// Complete power-of-two subtree `(cv, level)` entries plus optional `< 1024 B` trailing CV.
  Subtrees {
    complete: Vec<(ChainingValue, u8)>,
    tail_cv: Option<ChainingValue>,
  },
}

/// Streaming plain BLAKE3 CV stack folding [`PlainSlabDigest`] outputs from parallel `BulkPool`
/// slabs into the exact whole-payload digest matching `blake3::hash`.
#[derive(Default)]
struct PayloadCvStack {
  stack: Vec<(ChainingValue, u8)>,
  whole_root: Option<Identity>,
  final_tail_cv: Option<ChainingValue>,
}

impl PayloadCvStack {
  fn push_digest(&mut self, digest: &PlainSlabDigest) -> Result<(), StoreError> {
    if self.whole_root.is_some() || self.final_tail_cv.is_some() {
      return Err(StoreError::BadRow);
    }
    match digest {
      PlainSlabDigest::WholeRoot(root) => {
        if !self.stack.is_empty() {
          return Err(StoreError::BadRow);
        }
        self.whole_root = Some(*root);
        Ok(())
      }
      PlainSlabDigest::Subtrees { complete, tail_cv } => {
        for &(cv, level) in complete {
          self.push_complete_cv(cv, level)?;
        }
        if let Some(tail) = *tail_cv {
          self.collapse_equal_pairs();
          self.final_tail_cv = Some(tail);
        }
        Ok(())
      }
    }
  }

  fn push_complete_cv(&mut self, cv: ChainingValue, level: u8) -> Result<(), StoreError> {
    self.collapse_equal_pairs();
    if let Some(&(_, top_level)) = self.stack.last()
      && level > top_level
    {
      return Err(StoreError::BadRow);
    }
    if self.stack.len() >= MAX_CV_STACK_DEPTH {
      return Err(StoreError::BadRow);
    }
    self.stack.push((cv, level));
    Ok(())
  }

  fn collapse_equal_pairs(&mut self) {
    while let [.., (_, left_level), (_, right_level)] = self.stack.as_slice() {
      if left_level != right_level {
        break;
      }
      let Some((right_cv, _)) = self.stack.pop() else {
        break;
      };
      let Some((left_cv, level)) = self.stack.pop() else {
        break;
      };
      let parent = merge_subtrees_non_root(&left_cv, &right_cv, Mode::Hash);
      self.stack.push((parent, level.saturating_add(1)));
    }
  }

  fn finalize(mut self) -> Result<Identity, StoreError> {
    if let Some(root) = self.whole_root {
      return Ok(root);
    }
    let mut right = match self.final_tail_cv.take() {
      Some(tail) => tail,
      None => self
        .stack
        .pop()
        .map(|(cv, _)| cv)
        .ok_or(StoreError::BadRow)?,
    };
    while self.stack.len() > 1 {
      let Some((left, _)) = self.stack.pop() else {
        break;
      };
      right = merge_subtrees_non_root(&left, &right, Mode::Hash);
    }
    let (left, _) = self.stack.pop().ok_or(StoreError::BadRow)?;
    Ok(*merge_subtrees_root(&left, &right, Mode::Hash).as_bytes())
  }
}

/// Largest power of two `<= value`, or `0` when `value == 0`.
fn prev_power_of_two_usize(value: usize) -> usize {
  if value == 0 {
    return 0;
  }
  let shift = usize::BITS
    .saturating_sub(1)
    .saturating_sub(value.leading_zeros());
  1usize.checked_shl(shift).unwrap_or(1)
}

/// Checked `max_subtree_len` for `1024`-byte aligned `input_offset` (`Ok(None)` at offset 0).
fn max_subtree_len_checked(input_offset: u64) -> Result<Option<u64>, StoreError> {
  if input_offset == 0 {
    return Ok(None);
  }
  if input_offset.checked_rem(CHUNK_LEN_U64) != Some(0) {
    return Err(StoreError::BadRow);
  }
  let chunk_index = input_offset
    .checked_div(CHUNK_LEN_U64)
    .ok_or(StoreError::BadRow)?;
  let max_chunks = 1u64
    .checked_shl(chunk_index.trailing_zeros())
    .ok_or(StoreError::BadRow)?;
  max_chunks
    .checked_mul(CHUNK_LEN_U64)
    .map(Some)
    .ok_or(StoreError::BadRow)
}

/// Returns `log2(len / CHUNK_LEN)` for power-of-two `CHUNK_LEN`-aligned `len`.
fn subtree_level(len: usize) -> Result<u8, StoreError> {
  if len < blake3::CHUNK_LEN || !len.is_power_of_two() {
    return Err(StoreError::BadRow);
  }
  let chunks = len
    .checked_div(blake3::CHUNK_LEN)
    .ok_or(StoreError::BadRow)?;
  u8::try_from(chunks.trailing_zeros()).map_err(|_| StoreError::BadRow)
}

/// Hashes one non-empty aligned subtree `[offset..offset + bytes.len())` into its non-root CV.
fn hash_aligned_subtree_cv(offset: u64, bytes: &[u8]) -> Result<ChainingValue, StoreError> {
  if bytes.is_empty() {
    return Err(StoreError::BadRow);
  }
  let len_u64 = u64::try_from(bytes.len()).map_err(|_| StoreError::BadRow)?;
  if let Some(max_len) = max_subtree_len_checked(offset)?
    && len_u64 > max_len
  {
    return Err(StoreError::BadRow);
  }
  let mut hasher = blake3::Hasher::new();
  if offset != 0 {
    hasher.set_input_offset(offset);
  }
  hasher.update(bytes);
  Ok(hasher.finalize_non_root())
}

/// Decomposes one `PIECE_BYTES` chunk of a non-offset-0 final tail slab into complete subtree CVs
/// plus an optional `< 1024 B` trailing CV.
fn decompose_tail_chunk(
  pos: &mut u64,
  mut rest: &[u8],
  complete: &mut Vec<(ChainingValue, u8)>,
  tail_cv: &mut Option<ChainingValue>,
) -> Result<(), StoreError> {
  while !rest.is_empty() {
    if rest.len() < blake3::CHUNK_LEN {
      *tail_cv = Some(hash_aligned_subtree_cv(*pos, rest)?);
      let step_u64 = u64::try_from(rest.len()).map_err(|_| StoreError::BadRow)?;
      *pos = pos.checked_add(step_u64).ok_or(StoreError::BadRow)?;
      break;
    }
    let limit = match max_subtree_len_checked(*pos)? {
      Some(max_len) => rest
        .len()
        .min(usize::try_from(max_len).unwrap_or(usize::MAX)),
      None => rest.len(),
    };
    let take = prev_power_of_two_usize(limit);
    let level = subtree_level(take)?;
    let (head, next_rest) = rest.split_at_checked(take).ok_or(StoreError::BadRow)?;
    let cv = hash_aligned_subtree_cv(*pos, head)?;
    complete.push((cv, level));
    let step_u64 = u64::try_from(take).map_err(|_| StoreError::BadRow)?;
    *pos = pos.checked_add(step_u64).ok_or(StoreError::BadRow)?;
    rest = next_rest;
  }
  Ok(())
}

/// Computes the plain BLAKE3 contribution for `bytes` covering `[slab_offset..slab_offset +
/// bytes.len())` of a `section_len`-byte payload off-owner, polling `is_cancelled` per
/// [`PIECE_BYTES`] chunk.
fn compute_plain_slab_digest(
  section_len: u64,
  slab_offset: u64,
  bytes: &[u8],
  mut is_cancelled: impl FnMut() -> bool,
) -> Result<Option<PlainSlabDigest>, StoreError> {
  let len_u64 = u64::try_from(bytes.len()).map_err(|_| StoreError::BadRow)?;
  let is_final = slab_offset.checked_add(len_u64) == Some(section_len);
  if slab_offset == 0 && is_final {
    let mut hasher = blake3::Hasher::new();
    for chunk in bytes.chunks(PIECE_BYTES) {
      if is_cancelled() {
        return Ok(None);
      }
      hasher.update(chunk);
    }
    return Ok(Some(PlainSlabDigest::WholeRoot(
      *hasher.finalize().as_bytes(),
    )));
  }
  if !is_final {
    let level = subtree_level(bytes.len())?;
    let mut hasher = blake3::Hasher::new();
    if slab_offset != 0 {
      hasher.set_input_offset(slab_offset);
    }
    for chunk in bytes.chunks(PIECE_BYTES) {
      if is_cancelled() {
        return Ok(None);
      }
      hasher.update(chunk);
    }
    return Ok(Some(PlainSlabDigest::Subtrees {
      complete: vec![(hasher.finalize_non_root(), level)],
      tail_cv: None,
    }));
  }
  let mut pos = slab_offset;
  let mut complete = Vec::new();
  let mut tail_cv = None;
  for chunk in bytes.chunks(PIECE_BYTES) {
    if is_cancelled() {
      return Ok(None);
    }
    decompose_tail_chunk(&mut pos, chunk, &mut complete, &mut tail_cv)?;
  }
  Ok(Some(PlainSlabDigest::Subtrees { complete, tail_cv }))
}

/// Execution mode selected by [`plan_payload_slab_geometry`] (R3, R8, R9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PayloadWriteMode {
  Inline,
  Offload,
}

/// Pure R3/R8 sizing output for [`SectionKind::Payload`] `PreDigestedSlab` streaming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PayloadSlabGeometry {
  mode: PayloadWriteMode,
  slab_bytes: usize,
  wave_depth: usize,
  total_charge: u64,
}

/// Budget-admitted `PreDigestedSlab` write plan backed by a live [`ShardBudgetGuard`].
struct PayloadWritePlan {
  guard: ShardBudgetGuard,
  geometry: PayloadSlabGeometry,
}

/// Off-owner `BulkPool` task computing both [`PlainSlabDigest`] and [`PreDigestedSlab`].
///
/// Field declaration order is load-bearing for `Drop`: `buffer` frees its heap memory strictly
/// before `cancel` decrements `in_flight`.
struct SvnSlabTask {
  ctx: PreDigestContext,
  slab_offset: u64,
  buffer: Vec<u8>,
  cancel: HelperCancelGuard,
}

/// One unfilled slab slice paired with its byte offset inside `SectionKind::Payload`.
type RawSlab = (u64, Vec<u8>);

/// One completed off-owner slab digest pair: plain whole-payload contribution plus sealed store slab.
type DigestedSlab = (PlainSlabDigest, PreDigestedSlab);

/// Completed `PreDigestedSlab` wave paired with the recovered shard budget guard.
type CollectedPredigestedWave = (Vec<DigestedSlab>, Option<ShardBudgetGuard>);

/// Output of one [`SvnSlabTask`] returned to the coordinator shard.
///
/// Field declaration order is load-bearing for `Drop`: `result` (holding `PreDigestedSlab` and its
/// `Vec<u8>`) frees its heap memory strictly before `_cancel` decrements `in_flight`.
struct SvnSlabOutput {
  result: Result<Option<DigestedSlab>, StoreError>,
  _cancel: HelperCancelGuard,
}

impl SvnSlabTask {
  fn run(self) -> SvnSlabOutput {
    let Self {
      ctx,
      slab_offset,
      buffer,
      cancel,
    } = self;
    let plain = match compute_plain_slab_digest(ctx.section_len(), slab_offset, &buffer, || {
      cancel.is_cancelled()
    }) {
      Ok(Some(digest)) => digest,
      Ok(None) => {
        drop(buffer);
        return SvnSlabOutput {
          result: Ok(None),
          _cancel: cancel,
        };
      }
      Err(error) => {
        drop(buffer);
        return SvnSlabOutput {
          result: Err(error),
          _cancel: cancel,
        };
      }
    };
    let slab = ctx.digest_slab_cancellable(slab_offset, buffer, || cancel.is_cancelled());
    let result = match slab {
      Ok(Some(digested)) => Ok(Some((plain, digested))),
      Ok(None) => Ok(None),
      Err(error) => Err(error),
    };
    SvnSlabOutput {
      result,
      _cancel: cancel,
    }
  }
}

/// Computes worst-case RAM charge for one slab of `slab_bytes` bytes plus its per-[`PIECE_BYTES`]
/// `B`-row digest vector.
fn slab_memory_charge(slab_bytes: usize) -> Option<u64> {
  let payload = u64::try_from(slab_bytes).ok()?;
  let blocks = u64::try_from(slab_bytes.div_ceil(PIECE_BYTES)).ok()?;
  let digest_width = u64::try_from(size_of::<Identity>()).ok()?;
  payload.checked_add(blocks.checked_mul(digest_width)?)
}

/// Derived fair per-landing byte share of `admittable` `ShardBudget`: claims at most
/// `admittable / bulk_pool::INBOX_SLOTS` when at least one [`PIECE_BYTES`] slab fits, else
/// `admittable` (R3).
fn derived_landing_budget(admittable: u64) -> Derived<u64> {
  derived!(
    {
      let divisor = u64::try_from(crate::bulk_pool::INBOX_SLOTS)
        .unwrap_or(1)
        .max(1);
      let share = admittable.checked_div(divisor).unwrap_or(0);
      let min_slab = slab_memory_charge(PIECE_BYTES).unwrap_or(u64::MAX);
      if share >= min_slab { share } else { admittable }
    },
    "admittable / bulk_pool::INBOX_SLOTS when >= slab_memory_charge(PIECE_BYTES), else admittable",
    [
      "state.store.admittable",
      "bulk_pool::INBOX_SLOTS",
      "slates_store::store::PIECE_BYTES",
    ]
  )
}

/// Largest power-of-two [`PIECE_BYTES`]-aligned slab length `<= cap` fitting within `budget`.
fn fit_slab_bytes(cap: usize, budget: u64) -> Option<usize> {
  let mut size = cap;
  while size >= PIECE_BYTES {
    if let Some(charge) = slab_memory_charge(size)
      && charge <= budget
    {
      return Some(size);
    }
    size >>= 1;
  }
  None
}

/// Pure R3/R8 slab-size and wave-depth sizing for [`SectionKind::Payload`] pre-digesting.
fn plan_payload_slab_geometry(
  cap: usize,
  len: u64,
  workers: usize,
  admittable: u64,
) -> Option<PayloadSlabGeometry> {
  let piece_u64 = u64::try_from(PIECE_BYTES).ok()?;
  if len <= piece_u64 {
    return None;
  }
  let fair_budget = derived_landing_budget(admittable).get();
  if workers == 0 {
    let charge = slab_memory_charge(PIECE_BYTES)?;
    return (charge <= fair_budget).then_some(PayloadSlabGeometry {
      mode: PayloadWriteMode::Inline,
      slab_bytes: PIECE_BYTES,
      wave_depth: 1,
      total_charge: charge,
    });
  }
  plan_offload_slab_geometry(cap, len, workers, fair_budget)
}

/// Sizes an offloaded (`workers >= 1 && len > PIECE_BYTES`) wave plan against `fair_budget`.
fn plan_offload_slab_geometry(
  cap: usize,
  len: u64,
  workers: usize,
  fair_budget: u64,
) -> Option<PayloadSlabGeometry> {
  let cap_u64 = u64::try_from(cap).ok()?;
  if len <= cap_u64 {
    let single = usize::try_from(len).ok()?;
    let charge = slab_memory_charge(single)?;
    if charge <= fair_budget {
      return Some(PayloadSlabGeometry {
        mode: PayloadWriteMode::Offload,
        slab_bytes: single,
        wave_depth: 1,
        total_charge: charge,
      });
    }
  }
  let slab_bytes = fit_slab_bytes(cap, fair_budget)?;
  let slab_u64 = u64::try_from(slab_bytes).ok()?;
  let one_charge = slab_memory_charge(slab_bytes)?;
  let total_slabs = usize::try_from(len.div_ceil(slab_u64)).unwrap_or(usize::MAX);
  let desired = workers.min(total_slabs).max(1);
  let by_budget = usize::try_from(fair_budget.checked_div(one_charge)?).unwrap_or(usize::MAX);
  let wave_depth = desired.min(by_budget).max(1);
  let total_charge = one_charge.checked_mul(u64::try_from(wave_depth).ok()?)?;
  Some(PayloadSlabGeometry {
    mode: PayloadWriteMode::Offload,
    slab_bytes,
    wave_depth,
    total_charge,
  })
}

/// Reserves `ShardBudget` room under [`ShardBudgetGuard`] for [`SectionKind::Payload`]
/// `PreDigestedSlab` streaming, returning `None` if `ShardBudget` cannot admit even one
/// [`PIECE_BYTES`] slab (clean piecewise fallback).
fn acquire_payload_write_plan(slab_cap: usize, len: u64) -> Option<PayloadWritePlan> {
  let workers = crate::bulk_pool::batch_worker_slots();
  crate::state::with_state(|state| {
    let owner = crate::state::current_owner()?;
    let admittable = state.store.admittable();
    let geometry = plan_payload_slab_geometry(slab_cap, len, workers, admittable)?;
    let reservation = state.store.reserve(geometry.total_charge).ok()?;
    Some(PayloadWritePlan {
      guard: ShardBudgetGuard::from_reservation(owner, reservation),
      geometry,
    })
  })
  .flatten()
}

/// A-783 adaptive pacing check inside the `landing.rs` payload streaming loop: yields immediately
/// when another shard task waits (`others_waiting()`) or `STEP_QUANTUM_CEILING_NS` elapses (R9),
/// otherwise skips the idle `yield_now()` and tallies `idle_skips` for
/// [`LANDING_IDLE_YIELDS_SKIPPED`].
async fn pace_payload_step(step_start: &mut u64, idle_skips: &mut u64) {
  let elapsed = slates_rt::futures::now_ns().saturating_sub(*step_start);
  if slates_rt::futures::others_waiting() || elapsed >= crate::config::STEP_QUANTUM_CEILING_NS {
    slates_rt::futures::yield_now().await;
    *step_start = slates_rt::futures::now_ns();
  } else {
    *idle_skips = idle_skips.saturating_add(1);
  }
}

/// Records `predigested_bytes` and `idle_skips` onto shard counters once per payload section.
fn record_payload_counters(predigested_bytes: u64, idle_skips: u64) {
  if predigested_bytes == 0 && idle_skips == 0 {
    return;
  }
  let _ = crate::state::with_state(|state| {
    if predigested_bytes > 0 {
      state.count(PREDIGESTED_PAYLOAD_BYTES, predigested_bytes);
    }
    if idle_skips > 0 {
      state.count(LANDING_IDLE_YIELDS_SKIPPED, idle_skips);
    }
  });
}

/// Maps any store/owner/conversion refusal into [`Uncommitted::Unstored`].
fn unstored<E>(_: E) -> Uncommitted {
  Uncommitted::Unstored
}

/// Streams `texts` through `ctx` inline in R9-paced [`PIECE_BYTES`] slabs (`workers == 0` R8
/// fallback), returning the exact plain BLAKE3 identity of the payload section.
async fn stream_predigested_inline(
  landing: &mut SlicedLanding,
  ctx: PreDigestContext,
  texts: &[LandedText],
  payload_len: u64,
  guard: ShardBudgetGuard,
) -> Result<[u8; 32], Uncommitted> {
  let _budget_guard = guard;
  let piece_u64 = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
  let mut cursor = PayloadCursor::new(texts);
  let mut hasher = blake3::Hasher::new();
  let mut buffer = Vec::new();
  let mut step_start = slates_rt::futures::now_ns();
  let mut predigested_bytes = 0u64;
  let mut idle_skips = 0u64;
  while cursor.payload_offset < payload_len {
    if cursor.payload_offset > 0 {
      pace_payload_step(&mut step_start, &mut idle_skips).await;
    }
    let slab_offset = cursor.payload_offset;
    let take =
      usize::try_from(payload_len.saturating_sub(slab_offset).min(piece_u64)).map_err(unstored)?;
    cursor
      .fill_slab_paced(take, &mut buffer, (&mut step_start, &mut idle_skips))
      .await?;
    hasher.update(&buffer);
    let owned = core::mem::take(&mut buffer);
    let slab = ctx.digest_slab(slab_offset, owned).map_err(unstored)?;
    let poll_before = slates_rt::futures::polls_so_far();
    buffer = landing.part_predigested(slab).await.map_err(unstored)?;
    if slates_rt::futures::polls_so_far() != poll_before {
      step_start = slates_rt::futures::now_ns();
    }
    predigested_bytes = predigested_bytes.saturating_add(u64::try_from(take).unwrap_or(u64::MAX));
  }
  drop(buffer);
  record_payload_counters(predigested_bytes, idle_skips);
  Ok(*hasher.finalize().as_bytes())
}

/// Fills up to `wave_depth` multi-MiB slabs from `cursor` (reusing `recycled` buffers), enforcing
/// A-783 adaptive pacing both between slices inside each slab and between slabs on Shard 0.
async fn fill_payload_wave(
  cursor: &mut PayloadCursor<'_>,
  payload_len: u64,
  (slab_u64, wave_depth): (u64, usize),
  recycled: &mut Vec<Vec<u8>>,
  (step_start, idle_skips): (&mut u64, &mut u64),
) -> Result<Vec<RawSlab>, Uncommitted> {
  let mut raw = Vec::with_capacity(wave_depth);
  while cursor.payload_offset < payload_len && raw.len() < wave_depth {
    if !raw.is_empty() {
      pace_payload_step(step_start, idle_skips).await;
    }
    let slab_offset = cursor.payload_offset;
    let take = usize::try_from(payload_len.saturating_sub(slab_offset).min(slab_u64))
      .map_err(|_| Uncommitted::Unstored)?;
    let mut buffer = recycled.pop().unwrap_or_default();
    cursor
      .fill_slab_paced(take, &mut buffer, (step_start, idle_skips))
      .await?;
    raw.push((slab_offset, buffer));
  }
  Ok(raw)
}

/// Collects completed [`SvnSlabOutput`] wave results, dropping every [`HelperCancelGuard`]
/// strictly before disarming `in_flight` and recovering its [`ShardBudgetGuard`].
fn collect_predigested_wave(
  outputs: Vec<SvnSlabOutput>,
  in_flight: InFlightBatchGuard,
) -> Result<CollectedPredigestedWave, Uncommitted> {
  let mut ready = Vec::with_capacity(outputs.len());
  let mut failed = false;
  for output in outputs {
    let SvnSlabOutput { result, _cancel } = output;
    match result {
      Ok(Some(pair)) if !failed => ready.push(pair),
      _ => failed = true,
    }
    drop(_cancel);
  }
  let budget_guard = in_flight.disarm().map_err(|_| Uncommitted::Unstored)?;
  if failed {
    drop(ready);
    return Err(Uncommitted::Unstored);
  }
  Ok((ready, budget_guard))
}

/// Sends one wave of pre-digested slabs to `StoreOwner` via `part_predigested`, updating
/// `cv_stack`, recycling returned buffers, and running A-783 pacing between unyielded sends.
async fn send_predigested_wave(
  landing: &mut SlicedLanding,
  ready: Vec<DigestedSlab>,
  cv_stack: &mut PayloadCvStack,
  (recycled, wave_depth): (&mut Vec<Vec<u8>>, usize),
  (step_start, predigested_bytes, idle_skips): (&mut u64, &mut u64, &mut u64),
) -> Result<(), Uncommitted> {
  let total = ready.len();
  for (idx, (plain, slab)) in ready.into_iter().enumerate() {
    cv_stack.push_digest(&plain).map_err(unstored)?;
    let slab_len = u64::try_from(slab.len()).unwrap_or(u64::MAX);
    let poll_before = slates_rt::futures::polls_so_far();
    let returned = landing.part_predigested(slab).await.map_err(unstored)?;
    *predigested_bytes = predigested_bytes.saturating_add(slab_len);
    if recycled.len() < wave_depth {
      recycled.push(returned);
    }
    if slates_rt::futures::polls_so_far() != poll_before {
      *step_start = slates_rt::futures::now_ns();
    } else if idx.saturating_add(1) < total {
      pace_payload_step(step_start, idle_skips).await;
    }
  }
  Ok(())
}

/// Streams `texts` through `ctx` in `BulkPool::run_batch` waves of [`PreDigestedSlab`]s with
/// `ShardBudgetGuard` + `BatchCancelHandle` cancel safety and A-783 pacing.
async fn stream_predigested_waves(
  landing: &mut SlicedLanding,
  ctx: PreDigestContext,
  texts: &[LandedText],
  payload_len: u64,
  plan: PayloadWritePlan,
) -> Result<[u8; 32], Uncommitted> {
  let PayloadWritePlan { guard, geometry } = plan;
  if geometry.mode == PayloadWriteMode::Inline {
    return stream_predigested_inline(landing, ctx, texts, payload_len, guard).await;
  }
  let slab_u64 = u64::try_from(geometry.slab_bytes).map_err(unstored)?;
  let wave_depth = geometry.wave_depth;
  // Declared strictly BEFORE `recycled` so slab buffers always drop before `ShardBudgetGuard`.
  let mut budget_guard = Some(guard);
  let mut recycled: Vec<Vec<u8>> = Vec::with_capacity(wave_depth);
  let mut cursor = PayloadCursor::new(texts);
  let mut cv_stack = PayloadCvStack::default();
  let mut step_start = slates_rt::futures::now_ns();
  let mut predigested_bytes = 0u64;
  let mut idle_skips = 0u64;

  while cursor.payload_offset < payload_len {
    let raw = fill_payload_wave(
      &mut cursor,
      payload_len,
      (slab_u64, wave_depth),
      &mut recycled,
      (&mut step_start, &mut idle_skips),
    )
    .await?;
    let (cancel_handle, mut cancel_guards) =
      BatchCancelHandle::claim(raw.len()).map_err(unstored)?;
    let wave_guard = budget_guard.take().ok_or(Uncommitted::Unstored)?;
    let in_flight = InFlightBatchGuard::new(wave_guard, cancel_handle);
    let mut tasks = Vec::with_capacity(raw.len());
    for (slab_offset, buffer) in raw {
      let cancel = cancel_guards.pop().ok_or(Uncommitted::Unstored)?;
      tasks.push(SvnSlabTask {
        ctx,
        slab_offset,
        buffer,
        cancel,
      });
    }
    let outputs = crate::bulk_pool::run_batch(tasks, SvnSlabTask::run).await;
    let (ready, returned_guard) = collect_predigested_wave(outputs, in_flight)?;
    budget_guard = returned_guard;
    step_start = slates_rt::futures::now_ns();
    send_predigested_wave(
      landing,
      ready,
      &mut cv_stack,
      (&mut recycled, wave_depth),
      (&mut step_start, &mut predigested_bytes, &mut idle_skips),
    )
    .await?;
  }
  drop(recycled);
  drop(budget_guard);
  record_payload_counters(predigested_bytes, idle_skips);
  cv_stack.finalize().map_err(unstored)
}

/// Every one of `texts` sent into `landing`'s `Payload` a content piece at a time, in order, through `buffer` (each
/// part's buffer, given back by the landing to be filled again: P7's finding (2), one buffer a landing, not one a
/// part): the payload's identity and the buffer. Used for `payload_len <= PIECE_BYTES` or tight-budget fallback.
async fn sent_payload(
  landing: &mut SlicedLanding,
  texts: &[LandedText],
  mut buffer: Vec<u8>,
) -> Result<([u8; 32], Vec<u8>), Uncommitted> {
  let mut hasher = blake3::Hasher::new();
  for text in texts {
    let mut sent = 0u64;
    while sent < text.len {
      buffer.clear();
      content_piece(text, sent, &mut buffer).ok_or(Uncommitted::NotHeld)?;
      if buffer.is_empty() {
        return Err(Uncommitted::NotHeld);
      }
      hasher.update(&buffer);
      sent = sent.saturating_add(u64::try_from(buffer.len()).unwrap_or(u64::MAX));
      buffer = landing
        .part(buffer)
        .await
        .map_err(|_| Uncommitted::Unstored)?;
    }
  }
  Ok((*hasher.finalize().as_bytes(), buffer))
}

/// Opens and streams `SectionKind::Payload` for [`land_sliced`], using off-owner
/// [`PreDigestedSlab`] streaming when `payload_len > PIECE_BYTES` and `ShardBudget` admits at
/// least one slab, or piecewise [`sent_payload`] for small payloads / tight budgets.
async fn send_payload_section(
  landing: &mut SlicedLanding,
  texts: &[LandedText],
  payload_len: u64,
) -> Result<([u8; 32], Vec<u8>), Uncommitted> {
  let unstored = |_| Uncommitted::Unstored;
  let piece_u64 = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
  if payload_len > piece_u64
    && let Some(plan) = acquire_payload_write_plan(predigest_slab_cap().get(), payload_len)
  {
    let ctx = landing
      .section_predigest(SectionKind::Payload, payload_len)
      .await
      .map_err(unstored)?;
    let payload_id = stream_predigested_waves(landing, ctx, texts, payload_len, plan).await?;
    return Ok((payload_id, Vec::with_capacity(PIECE_BYTES)));
  }
  landing
    .section(SectionKind::Payload, payload_len)
    .await
    .map_err(unstored)?;
  let buffer = Vec::with_capacity(PIECE_BYTES);
  sent_payload(landing, texts, buffer).await
}

/// The bytes of `texts` as a changeset's `Payload` and as its `Texts` section, plus each text's
/// `(offset, len)` place in the payload, measured a text a unit, a slice of the shard's budget a
/// step (A-920: never a walk of a landing's every text in one unit).
async fn measured(texts: &[LandedText]) -> Result<(u64, u64, Vec<(u64, u64)>), Uncommitted> {
  let (mut payload, mut section) = (0u64, slates_store::texts::COUNT_BYTES);
  let mut places = Vec::with_capacity(texts.len());
  let mut at = 0usize;
  loop {
    let deadline = slice_deadline_ns();
    while let Some(text) = texts.get(at) {
      places.push((payload, text.len));
      payload = payload.saturating_add(text.len);
      section = section.saturating_add(slates_store::texts::entry_len(&text_entry(
        text,
        ([0; 32], 0, 0),
      )));
      at = at.saturating_add(1);
      if slates_rt::futures::now_ns() >= deadline {
        break;
      }
    }
    if at >= texts.len() {
      return Ok((payload, u64::try_from(section).unwrap_or(u64::MAX), places));
    }
    slates_rt::futures::yield_now().await;
  }
}

/// `texts`' `Texts` section sent into `landing` an entry a unit, each text at its place in the payload `payload`
/// (`places`), the store's piece sent as each fills, through `buffer` (given back by each part, P7's finding (2)); a
/// yield where the shard's budget is spent between pieces (A-920: the entries made and encoded whole after the payload,
/// 9,000 of them, 998 KB, 2.5 ms of one step, debug). The bytes are `slates_store::texts::encode`'s; the buffer back.
async fn sent_texts(
  landing: &mut slates_store::owner::SlicedLanding,
  (texts, places, payload): (&[LandedText], &[(u64, u64)], [u8; 32]),
  mut buffer: Vec<u8>,
) -> Result<Vec<u8>, Uncommitted> {
  let mut pending = Vec::with_capacity(slates_store::store::PIECE_BYTES);
  slates_store::texts::put_count(&mut pending, texts.len());
  let mut deadline = slice_deadline_ns();
  // The entries made between two awaits, and the most so far ([`LANDING_TEXT_ENTRIES_MOST`]).
  let (mut since, mut most) = (0u64, 0u64);
  for (text, (offset, len)) in texts.iter().zip(places) {
    slates_store::texts::put_entry(&mut pending, &text_entry(text, (payload, *offset, *len)));
    since = since.saturating_add(1);
    most = most.max(since);
    while pending.len() >= slates_store::store::PIECE_BYTES {
      buffer = sent_piece(landing, &mut pending, buffer).await?;
      (since, deadline) = (0, slice_deadline_ns());
    }
    if slates_rt::futures::now_ns() >= deadline {
      slates_rt::futures::yield_now().await;
      (since, deadline) = (0, slice_deadline_ns());
    }
  }
  while !pending.is_empty() {
    buffer = sent_piece(landing, &mut pending, buffer).await?;
  }
  let _ = crate::state::with_state(|state| {
    let kept = state.refusals.entry(LANDING_TEXT_ENTRIES_MOST).or_insert(0);
    *kept = (*kept).max(most);
  });
  Ok(buffer)
}

/// Gauge: the most entries of a changeset's `Texts` section made between two of its landing's awaits ([`sent_texts`],
/// A-920): about a store's piece of them where its pieces end the steps (64 KiB, some 590 entries of a short path), never
/// a landing's every text. Format: a counter name in the daemon's status report.
pub(crate) const LANDING_TEXT_ENTRIES_MOST: &str =
  "repository.svn_commit.landing_text_entries_most";

/// The first of `pending`'s bytes, a store's piece at most, sent into `landing` through `buffer`, and taken off
/// `pending`: the buffer back.
async fn sent_piece(
  landing: &mut slates_store::owner::SlicedLanding,
  pending: &mut Vec<u8>,
  mut buffer: Vec<u8>,
) -> Result<Vec<u8>, Uncommitted> {
  let take = pending.len().min(slates_store::store::PIECE_BYTES);
  buffer.clear();
  buffer.extend_from_slice(pending.get(..take).unwrap_or_default());
  pending.drain(..take);
  landing
    .part(buffer)
    .await
    .map_err(|_| Uncommitted::Unstored)
}

/// `text`'s entry in a changeset's `Texts` section: its whole, at `offset` for `len` bytes of the payload `payload`.
fn text_entry(
  text: &LandedText,
  (payload, offset, len): ([u8; 32], u64, u64),
) -> slates_store::texts::TextEntry {
  slates_store::texts::TextEntry {
    path: text.path.clone(),
    tool_id: Vec::new(),
    text: text.identity,
    len: text.len,
    base: None,
    place: slates_store::texts::Place {
      payload,
      offset,
      len,
    },
    form: slates_store::texts::Form::Raw,
  }
}

/// The step's deadline: the shard's clock now and its step budget.
fn slice_deadline_ns() -> u64 {
  slates_rt::futures::now_ns().saturating_add(slates_rt::futures::step_budget_ns().unwrap_or(0))
}

/// [`land_changeset`]'s sliced landing.
async fn land_sliced(
  disk: &StoreHandle,
  (repository, sequence): (RepositoryId, u64),
  records: Vec<Vec<u8>>,
  texts: &[LandedText],
  (payload_len, texts_len, places): (u64, u64, Vec<(u64, u64)>),
) -> Result<(), Uncommitted> {
  let unstored = |_| Uncommitted::Unstored;
  let mut header = header(repository, sequence, disk.grant());
  header.sections = u16::try_from(records.len())
    .ok()
    .and_then(|records| records.checked_add(SECTIONS_BESIDE_RECORDS))
    .ok_or(Uncommitted::Unstored)?;
  let mut landing = disk.begin(header).await.map_err(unstored)?;
  let (payload, buffer) = send_payload_section(&mut landing, texts, payload_len).await?;
  landing
    .section(SectionKind::Texts, texts_len)
    .await
    .map_err(unstored)?;
  let buffer = sent_texts(&mut landing, (texts, &places, payload), buffer).await?;
  sent_records(&mut landing, records, buffer).await?;
  landing.commit().await.map(drop).map_err(unstored)
}

/// Sends each of `records` as a record section of its own, a store's piece at a time through the landing's one buffer,
/// given back by each part to be filled again ([`land_sliced`]); the buffer once all are sent.
async fn sent_records(
  landing: &mut slates_store::owner::SlicedLanding,
  records: Vec<Vec<u8>>,
  mut buffer: Vec<u8>,
) -> Result<Vec<u8>, Uncommitted> {
  let unstored = |_| Uncommitted::Unstored;
  for bytes in records {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    landing
      .section(SectionKind::Record, len)
      .await
      .map_err(unstored)?;
    for piece in bytes.chunks(slates_store::store::PIECE_BYTES) {
      buffer.clear();
      buffer.extend_from_slice(piece);
      buffer = landing.part(buffer).await.map_err(unstored)?;
    }
  }
  Ok(buffer)
}

/// The next piece of `text` from `offset` as the content store holds it, at most one of the store's pieces, appended to
/// `into` (the landing's one buffer): copied once from the store's lent run, into a buffer already made. None where the
/// content store does not hold it whole or the shard's state is gone.
fn content_piece(text: &LandedText, offset: u64, into: &mut Vec<u8>) -> Option<()> {
  crate::state::with_state(|state| {
    crate::vcs_store::within_budget(state, 0, |stores| {
      let run =
        stores
          .content()?
          .run_at(&slates_vcs::ContentId(text.identity), text.len, offset)?;
      let take = run.len().min(slates_store::store::PIECE_BYTES);
      into.extend_from_slice(run.get(..take)?);
      Some(())
    })
  })
  .flatten()
}

/// The node's store and the sequence repository `repository`'s next changeset lands at; refused `Unstored` where the
/// daemon holds no store (a daemon started without `--vcs-store` makes no Subversion repository).
pub(crate) fn landing_place(
  state: &ShardState,
  repository: RepositoryId,
) -> Result<(StoreHandle, u64), Uncommitted> {
  let disk = state.vcs_disk.clone().ok_or(Uncommitted::Unstored)?;
  Ok((disk, next_sequence(state, repository)))
}

/// Each repository's landing turn (module docs): who holds it and the commits waiting for it. Bounded by the
/// repositories landing now and the tasks waiting on them; a repository's gate goes once no one holds or waits on it.
#[derive(Debug, Default)]
pub(crate) struct Gates {
  /// By repository.
  gates: BTreeMap<RepositoryId, Gate>,
  /// The last turn handed out: each turn's own number, so a turn given back twice gives back nothing the second time.
  tickets: u64,
}

/// One repository's landing turn.
#[derive(Debug, Default)]
struct Gate {
  /// The turn holding it, by its number.
  held: Option<u64>,
  /// The tasks waiting for it, each woken when it is given back.
  waiting: VecDeque<Waker>,
}

impl Gates {
  /// Takes repository `repository`'s turn where no one holds it: its number. Otherwise none, and `waker` waits.
  fn take(&mut self, repository: RepositoryId, waker: Option<&Waker>) -> Option<u64> {
    let gate = self.gates.entry(repository).or_default();
    if gate.held.is_some() {
      if let Some(waker) = waker
        && !gate.waiting.iter().any(|waiting| waiting.will_wake(waker))
      {
        gate.waiting.push_back(waker.clone());
      }
      return None;
    }
    self.tickets = self.tickets.wrapping_add(1);
    gate.held = Some(self.tickets);
    Some(self.tickets)
  }

  /// Gives back repository `repository`'s turn `ticket`, waking every task waiting for it (the first to run takes it).
  fn give_back(&mut self, repository: RepositoryId, ticket: u64) {
    let Some(gate) = self.gates.get_mut(&repository) else {
      return;
    };
    if gate.held != Some(ticket) {
      return;
    }
    gate.held = None;
    let waiting = core::mem::take(&mut gate.waiting);
    self.gates.remove(&repository);
    for waker in waiting {
      waker.wake();
    }
  }

  /// Whether repository `repository`'s turn is held.
  #[cfg(test)]
  pub(crate) fn held(&self, repository: RepositoryId) -> bool {
    self
      .gates
      .get(&repository)
      .is_some_and(|gate| gate.held.is_some())
  }
}

/// A repository's landing turn, held from a changeset's check to its register's commit (module docs). Given back with
/// [`Turn::give_back`] in the step that ends the landing; a turn dropped unreturned (a task ended early) gives itself
/// back as it drops, where the shard's state is not borrowed then.
#[derive(Debug)]
#[must_use = "a landing turn held and never given back stops the repository's landings"]
pub(crate) struct Turn {
  /// The repository.
  repository: RepositoryId,
  /// Its number, until it is given back.
  ticket: Option<u64>,
}

impl Drop for Turn {
  fn drop(&mut self) {
    if let Some(ticket) = self.ticket.take() {
      let repository = self.repository;
      let _ = crate::state::with_state_counted(|state| {
        state.vcs_stores.svn_landings.give_back(repository, ticket);
      });
    }
  }
}

impl Turn {
  /// Takes repository `repository`'s turn in this step where it is free: what a landing that cannot wait takes.
  pub(crate) fn take_now(state: &mut ShardState, repository: RepositoryId) -> Option<Turn> {
    let ticket = state.vcs_stores.svn_landings.take(repository, None)?;
    Some(Turn {
      repository,
      ticket: Some(ticket),
    })
  }

  /// Gives the turn back, waking the next commit waiting for it.
  pub(crate) fn give_back(mut self, state: &mut ShardState) {
    if let Some(ticket) = self.ticket.take() {
      state
        .vcs_stores
        .svn_landings
        .give_back(self.repository, ticket);
    }
  }
}

/// Repository `repository`'s landing turn, once no one holds it; none where the shard's state is gone (its shutdown).
pub(crate) fn turn(repository: RepositoryId) -> impl Future<Output = Option<Turn>> {
  Waiting { repository }
}

/// [`turn`]'s wait.
struct Waiting {
  /// The repository.
  repository: RepositoryId,
}

impl Future for Waiting {
  type Output = Option<Turn>;

  fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
    let repository = self.repository;
    let taken = crate::state::with_state(|state| {
      state
        .vcs_stores
        .svn_landings
        .take(repository, Some(context.waker()))
    });
    match taken {
      None => Poll::Ready(None),
      Some(Some(ticket)) => Poll::Ready(Some(Turn {
        repository,
        ticket: Some(ticket),
      })),
      Some(None) => Poll::Pending,
    }
  }
}

/// Why a named changeset's record could not be read back from the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unread {
  /// The store holds no changeset of the repository at the sequence.
  Missing,
  /// The changeset holds no record section.
  NoRecord,
  /// The store's owner is gone, or its read failed.
  Store,
}

/// Repository `repository`'s changeset `sequence`'s Subversion record, read back from the store `disk`: its last
/// `Record` section (a creation's changeset holds the store's own creation record first, then Subversion's; a commit's
/// holds one). [`changeset_records`]' last.
pub(crate) async fn changeset_record(
  disk: &StoreHandle,
  repository: RepositoryId,
  sequence: u64,
) -> Result<Vec<u8>, Unread> {
  changeset_records(disk, repository, sequence)
    .await?
    .pop()
    .ok_or(Unread::NoRecord)
}

/// Every `Record` section of repository `repository`'s changeset `sequence`, in order, read back from the store `disk` a
/// piece at a time past one piece: a commit's one record, or an import's batch's revisions (C2 stage C). A busy owner
/// is asked again after a yield. Refused `NoRecord` where the changeset holds none, and `Store` on any section CRC
/// mismatch.
pub(crate) async fn changeset_records(
  disk: &StoreHandle,
  repository: RepositoryId,
  sequence: u64,
) -> Result<Vec<Vec<u8>>, Unread> {
  let wanted = u128::from_be_bytes(repository.bytes);
  let rows = patiently(|| disk.changesets(wanted, sequence, 1))
    .await
    .map_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed listing Subversion changesets repository={wanted:032x} sequence={sequence}: {error}"
      );
      Unread::Store
    })?;
  let row = rows
    .into_iter()
    .find(|row| row.repository == wanted && row.sequence == sequence)
    .ok_or(Unread::Missing)?;
  let sections = patiently(|| disk.sections(row)).await.map_err(|error| {
    slates_machine::log_line!(
      "slates-server: failed reading Subversion changeset sections repository={wanted:032x} sequence={sequence} offset={}: {error}",
      row.offset
    );
    Unread::Store
  })?;
  let mut records = Vec::new();
  for at in sections
    .into_iter()
    .filter(|at| at.section.kind == SectionKind::Record)
  {
    let section = at.section;
    let record = StoreHandle::read_section_with(at, |offset, rest| {
      patiently(move || disk.read(offset, rest))
    })
    .await
    .map_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed reading Subversion Record section repository={wanted:032x} sequence={sequence} offset={} len={}: {error}",
        section.offset,
        section.len
      );
      Unread::Store
    })?;
    records.push(record);
  }
  if records.is_empty() {
    return Err(Unread::NoRecord);
  }
  Ok(records)
}

/// `ask` answered, asked again after a yield while the store's owner is busy; any non-`Busy`
/// [`OwnerError`] is returned to the caller so it can log context before translating.
async fn patiently<T, F: Future<Output = Result<T, OwnerError>>>(
  mut ask: impl FnMut() -> F,
) -> Result<T, OwnerError> {
  loop {
    match ask().await {
      Ok(answer) => return Ok(answer),
      Err(OwnerError::Busy) => slates_rt::futures::yield_now().await,
      Err(error) => return Err(error),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A reference names its sequence, and nothing else reads as one.
  #[test]
  fn a_reference_names_its_sequence_and_a_record_is_not_one() {
    for sequence in [0, 1, 7, u64::MAX] {
      assert_eq!(sequence_of(&reference(sequence)), Some(sequence));
    }
    assert_eq!(sequence_of(b""), None);
    assert_eq!(sequence_of(MARK), None);
    let mut long = reference(3);
    long.push(0);
    assert_eq!(sequence_of(&long), None);
  }

  /// The turn: one holder; a second waits; given back, the waiter takes it; a stale number gives back nothing.
  #[test]
  fn a_landing_turn_has_one_holder_and_its_waiter_takes_it_next() {
    let repository = RepositoryId { bytes: [7; 16] };
    let waker = Waker::noop();
    let mut gates = Gates::default();
    let first = gates.take(repository, None).unwrap();
    assert_eq!(gates.take(repository, Some(waker)), None);
    assert_eq!(gates.take(repository, Some(waker)), None);
    gates.give_back(repository, first.wrapping_add(1));
    assert!(gates.held(repository));
    gates.give_back(repository, first);
    assert!(!gates.held(repository));
    let second = gates.take(repository, Some(waker)).unwrap();
    assert_ne!(first, second);
    gates.give_back(repository, first);
    assert!(gates.held(repository));
  }

  /// Shape: one shard for async Subversion landing store tests.
  fn runtime() -> slates_rt::runtime::LocalRuntime {
    slates_rt::runtime::LocalRuntime::new(&slates_rt::runtime::RuntimeConfig {
      shards: 1,
      tasks_per_shard: 8,
      timers_per_shard: 8,
      ring_entries: 64,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 100_000,
      batch: 8,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .unwrap()
  }

  /// Round-1 Item 4 (`[P3]`): Do: land a multi-piece (`> PIECE_BYTES`) Subversion `Record`
  /// section onto a real `TestStore`, verify `changeset_records` reads exact bytes before fault
  /// injection, stop the owner (checkpointing `rows`), flip 1 body byte past `PIECE_BYTES` in
  /// `changesets`, restart the owner, and call `changeset_records`.
  /// Expect: `changeset_records` refuses `Err(Unread::Store)` (removing `crc.finish()` in
  /// `StoreHandle::read_section_with` turns this test red).
  #[test]
  fn multi_piece_svn_record_corruption_refused_by_changeset_records() {
    use slates_store::store::{LOG_FILE, PIECE_BYTES};

    let mut store = crate::test_store::TestStore::start("svn-multi-record-crc");
    let repository = RepositoryId { bytes: [0x21; 16] };
    let record_bytes: Vec<u8> = (0..(PIECE_BYTES + 1_024))
      .map(|at| u8::try_from((at * 19 + 5) % 251).unwrap())
      .collect();

    let sec_offset = {
      let handle = store.handle();
      let landing = record_bytes.clone();
      let expected = record_bytes.clone();
      runtime()
        .block_on(async move {
          handle
            .land(
              header(repository, 1, handle.grant()),
              vec![(SectionKind::Record, landing)],
            )
            .await
            .unwrap();
          let got = changeset_records(&handle, repository, 1).await.unwrap();
          assert_eq!(got, vec![expected]);
          let rows = handle
            .changesets(u128::from_be_bytes(repository.bytes), 1, 1)
            .await
            .unwrap();
          let sections = handle.sections(rows[0]).await.unwrap();
          assert!(sections[0].inline.is_none());
          sections[0].section.offset
        })
        .unwrap()
    };

    store.stop_owner();
    let dir = store.dir().to_path_buf();
    let log_file = hyper_block::file::DeviceFile::adopt(
      crate::test_store::root(&dir).open_file(LOG_FILE).unwrap(),
      &dir.join(LOG_FILE),
      hyper_block::file::CachingRequest::Buffered,
      hyper_block::buf::Alignment::BYTE,
    )
    .unwrap();
    let flip_at = sec_offset + u64::try_from(PIECE_BYTES + 37).unwrap();
    let mut byte = [0u8; 1];
    log_file.read_exact_at(&mut byte, flip_at).unwrap();
    byte[0] ^= 0x01;
    log_file.write_all_at(&byte, flip_at).unwrap();
    log_file.sync_data().unwrap();
    drop(log_file);

    store.restart_owner();
    let handle = store.handle();
    let (rows_len, sections_len, is_inline, read) = runtime()
      .block_on(async move {
        let rows = handle
          .changesets(u128::from_be_bytes(repository.bytes), 1, 1)
          .await
          .unwrap();
        let sections = handle.sections(rows[0]).await.unwrap();
        let read = changeset_records(&handle, repository, 1).await;
        (
          rows.len(),
          sections.len(),
          sections[0].inline.is_some(),
          read,
        )
      })
      .unwrap();
    assert_eq!(rows_len, 1);
    assert_eq!(sections_len, 1);
    assert!(!is_inline);
    assert_eq!(read, Err(Unread::Store));
  }

  /// Generates deterministic test payload bytes seeded by `tag`.
  fn landing_test_bytes(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
      .map(|at| u8::try_from((at.wrapping_mul(29).wrapping_add(usize::from(tag))) % 251).unwrap())
      .collect()
  }

  /// Inserts `bodies` into shard 0's `ContentStore` and returns matching [`LandedText`] entries.
  fn stage_landed_texts(
    state: &mut ShardState,
    prefix: &str,
    bodies: &[Vec<u8>],
  ) -> Vec<LandedText> {
    let window = state.store.content.chunk_bytes();
    state
      .vcs_stores
      .content_made(window)
      .expect("content store");
    let needed: u64 = bodies.iter().map(|b| u64::try_from(b.len()).unwrap()).sum();
    let grow = state.store.budget.deficit(needed.saturating_mul(4));
    if grow > 0 {
      state.store.budget.extend(grow);
    }
    crate::vcs_store::within_budget(state, needed, |stores| {
      let content = stores.content_mut().expect("content");
      bodies
        .iter()
        .enumerate()
        .map(|(idx, body)| {
          let cid = content.put_object(body).expect("put object");
          LandedText {
            path: format!("/trunk/{prefix}_{idx}.bin").into_bytes(),
            identity: cid.0,
            len: u64::try_from(body.len()).unwrap(),
          }
        })
        .collect()
    })
  }

  /// Reads shard counter `name` (`0` if absent).
  fn shard_counter(state: &ShardState, name: &'static str) -> u64 {
    state.refusals.get(name).copied().unwrap_or(0)
  }

  /// Reads landed `ids` back whole in order through `StoreHandle::texts`, retrying on
  /// `OwnerError::Busy`.
  async fn read_back_texts(
    disk: &StoreHandle,
    repo_u128: u128,
    ids: &[[u8; 32]],
    most: u64,
  ) -> Vec<Vec<u8>> {
    loop {
      match disk.texts(repo_u128, ids.to_vec(), most).await {
        Ok(slates_store::owner::MadeTexts::Made(texts)) => return texts,
        Err(OwnerError::Busy) => slates_rt::futures::yield_now().await,
        other => panic!("expected MadeTexts::Made for round-trip read, got {other:?}"),
      }
    }
  }

  /// Verifies [`compute_plain_slab_digest`] + [`PayloadCvStack`] equals `blake3::hash` across
  /// single-slab, exact-multiple, partial-tail, and `CHUNK_LEN`-boundary lengths.
  fn assert_payload_cv_stack_bit_exact() {
    let cap = predigest_slab_cap().get();
    let cases = [
      (PIECE_BYTES, PIECE_BYTES + 1),
      (PIECE_BYTES, PIECE_BYTES + blake3::CHUNK_LEN - 1),
      (PIECE_BYTES, PIECE_BYTES + blake3::CHUNK_LEN),
      (PIECE_BYTES, PIECE_BYTES + blake3::CHUNK_LEN + 1),
      (PIECE_BYTES, 2 * PIECE_BYTES),
      (PIECE_BYTES, 3 * PIECE_BYTES + 777),
      (cap, cap),
      (cap, cap + 1),
      (cap, 2 * cap),
      (cap, 2 * cap + 513),
    ];
    for (idx, (slab_bytes, total_len)) in cases.into_iter().enumerate() {
      let data = landing_test_bytes(u8::try_from(idx + 1).unwrap(), total_len);
      let expected = *blake3::hash(&data).as_bytes();
      let total_u64 = u64::try_from(total_len).unwrap();
      let mut stack = PayloadCvStack::default();
      let mut offset = 0usize;
      while offset < total_len {
        let end = offset.saturating_add(slab_bytes).min(total_len);
        let digest = compute_plain_slab_digest(
          total_u64,
          u64::try_from(offset).unwrap(),
          &data[offset..end],
          || false,
        )
        .unwrap()
        .unwrap();
        stack.push_digest(&digest).unwrap();
        offset = end;
      }
      assert_eq!(
        stack.finalize().unwrap(),
        expected,
        "PayloadCvStack mismatch for slab={slab_bytes} len={total_len}"
      );
    }
  }

  /// Leg 1: idle multi-slab (`2 * slab_cap + 1_337`, 3 slabs) `BulkPool` offload + A-783 idle
  /// yield skip non-vacuity.
  async fn run_idle_multi_slab_leg(
    disk: &StoreHandle,
    repo_id: RepositoryId,
    slab_cap: usize,
  ) -> (Vec<LandedText>, Vec<Vec<u8>>, Vec<u8>, u64) {
    let bodies_a = vec![
      landing_test_bytes(11, slab_cap + 500),
      landing_test_bytes(12, slab_cap + 837),
    ];
    let payload_a_len: u64 = bodies_a
      .iter()
      .map(|b| u64::try_from(b.len()).unwrap())
      .sum();
    let rec_a = b"svn-record-predigest-a".to_vec();
    let texts_a = crate::state::with_state(|s| stage_landed_texts(s, "multi", &bodies_a)).unwrap();
    let store_bytes_before = slates_store::digest::STORE_PREDIGESTED_SLAB_BYTES
      .load(core::sync::atomic::Ordering::Relaxed);
    land_changeset(disk, (repo_id, 1), vec![rec_a.clone()], &texts_a)
      .await
      .expect("multi-slab predigested land");
    let store_bytes_after = slates_store::digest::STORE_PREDIGESTED_SLAB_BYTES
      .load(core::sync::atomic::Ordering::Relaxed);
    let (pred_a, skips_a, single_a) = crate::state::with_state(|s| {
      (
        shard_counter(s, PREDIGESTED_PAYLOAD_BYTES),
        shard_counter(s, LANDING_IDLE_YIELDS_SKIPPED),
        shard_counter(s, SINGLE_MESSAGE_LANDS),
      )
    })
    .unwrap();
    assert_eq!((pred_a, single_a), (payload_a_len, 0));
    assert!(
      skips_a > 0,
      "expected idle_yields_skipped > 0 across 3 slabs"
    );
    assert!(store_bytes_after.saturating_sub(store_bytes_before) >= payload_a_len);
    (texts_a, bodies_a, rec_a, payload_a_len)
  }

  /// Leg 2: R8 `workers == 0` inline `PreDigestedSlab` fallback + sibling `others_waiting()`
  /// cooperative preemption (zero `Rc`/`Arc` per R2).
  async fn run_inline_and_preemption_leg(
    disk: &StoreHandle,
    repo_id: RepositoryId,
    prior_predigested: u64,
  ) -> (Vec<LandedText>, Vec<Vec<u8>>, u64) {
    thread_local! {
      static SIBLING_RAN: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
      static STOP_SPINNER: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    }
    SIBLING_RAN.with(|flag| flag.set(false));
    STOP_SPINNER.with(|flag| flag.set(false));
    let bodies_b = vec![landing_test_bytes(21, PIECE_BYTES * 2 + 333)];
    let payload_b_len = u64::try_from(bodies_b[0].len()).unwrap();
    let texts_b = crate::state::with_state(|s| stage_landed_texts(s, "inline", &bodies_b)).unwrap();
    let sibling = slates_rt::futures::spawn(async move {
      SIBLING_RAN.with(|flag| flag.set(true));
      while !STOP_SPINNER.with(core::cell::Cell::get) {
        slates_rt::futures::yield_now().await;
      }
    })
    .expect("spawn sibling");
    let no_pool = crate::bulk_pool::TestInlineGuard::disable();
    let skips_before =
      crate::state::with_state(|s| shard_counter(s, LANDING_IDLE_YIELDS_SKIPPED)).unwrap();
    land_changeset(
      disk,
      (repo_id, 2),
      vec![b"svn-record-inline-b".to_vec()],
      &texts_b,
    )
    .await
    .expect("R8 workers==0 predigested inline land");
    drop(no_pool);
    let ran_during = SIBLING_RAN.with(core::cell::Cell::get);
    let (pred_b, skips_after) = crate::state::with_state(|s| {
      (
        shard_counter(s, PREDIGESTED_PAYLOAD_BYTES),
        shard_counter(s, LANDING_IDLE_YIELDS_SKIPPED),
      )
    })
    .unwrap();
    STOP_SPINNER.with(|flag| flag.set(true));
    let _ = slates_rt::futures::join(sibling).await;
    assert!(
      ran_during,
      "sibling task must run cooperatively during landing under others_waiting()"
    );
    assert_eq!(
      skips_after, skips_before,
      "active sibling task must prevent idle yield skips while others_waiting() is true"
    );
    let next_total = prior_predigested + payload_b_len;
    assert_eq!(pred_b, next_total);
    (texts_b, bodies_b, next_total)
  }

  /// Leg 3: tight `ShardBudget` (`admittable() == 0`) clean piecewise fallback.
  async fn run_tight_budget_leg(
    disk: &StoreHandle,
    repo_id: RepositoryId,
    expected_predigested: u64,
  ) -> (Vec<LandedText>, Vec<Vec<u8>>) {
    let bodies_c = vec![landing_test_bytes(31, PIECE_BYTES + 777)];
    let texts_c = crate::state::with_state(|s| stage_landed_texts(s, "tight", &bodies_c)).unwrap();
    let prev_hold = crate::state::with_state(|s| {
      let prev = s.store.budget.hold();
      let room = s.store.admittable();
      s.store.budget.set_hold(prev.saturating_add(room));
      assert_eq!(s.store.admittable(), 0);
      prev
    })
    .unwrap();
    land_changeset(
      disk,
      (repo_id, 3),
      vec![b"svn-record-tight-c".to_vec()],
      &texts_c,
    )
    .await
    .expect("tight-budget piecewise fallback land");
    let pred_c = crate::state::with_state(|s| {
      s.store.budget.set_hold(prev_hold);
      shard_counter(s, PREDIGESTED_PAYLOAD_BYTES)
    })
    .unwrap();
    assert_eq!(pred_c, expected_predigested);
    (texts_c, bodies_c)
  }

  /// Bundled landed fixtures returned by [`run_predigested_payload_legs`] for post-restart replay.
  #[derive(Clone)]
  struct PredigestedLegsOutput {
    texts_a: Vec<LandedText>,
    bodies_a: Vec<Vec<u8>>,
    rec_a: Vec<u8>,
    texts_b: Vec<LandedText>,
    bodies_b: Vec<Vec<u8>>,
    texts_c: Vec<LandedText>,
    bodies_c: Vec<Vec<u8>>,
  }

  /// Runs all three `PreDigestedSlab` payload legs on shard 0.
  async fn run_predigested_payload_legs(
    repo_id: RepositoryId,
    slab_cap: usize,
  ) -> PredigestedLegsOutput {
    let disk = crate::state::with_state(|s| s.vcs_disk.clone())
      .flatten()
      .expect("disk");
    let (texts_a, bodies_a, rec_a, payload_a_len) =
      run_idle_multi_slab_leg(&disk, repo_id, slab_cap).await;
    let (texts_b, bodies_b, total_pred) =
      run_inline_and_preemption_leg(&disk, repo_id, payload_a_len).await;
    let (texts_c, bodies_c) = run_tight_budget_leg(&disk, repo_id, total_pred).await;
    PredigestedLegsOutput {
      texts_a,
      bodies_a,
      rec_a,
      texts_b,
      bodies_b,
      texts_c,
      bodies_c,
    }
  }

  /// W13.2-D2 (`svn_load` `PreDigestedSlab` payload + A-783 pacing + round-trip recovery oracle):
  /// Do: (1) assert `PayloadCvStack` bit-exactness across slab & `CHUNK_LEN` boundaries; (2) land
  /// a 3-slab payload on an idle shard via `PreDigestedSlab` (`BulkPool`), a `workers == 0` R8
  /// inline payload with a sibling task waiting (`others_waiting()`), and a tight-budget piecewise
  /// fallback payload; (3) stop and restart the `TestStore` owner and verify every text and record
  /// recovers byte-for-byte via `StoreHandle::texts` and `changeset_records`.
  #[test]
  fn svn_load_predigested_payload_pacing_and_round_trip_oracle() {
    assert_payload_cv_stack_bit_exact();
    let mut store = crate::test_store::TestStore::start("svn-predigest-payload");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(handle);
    });
    let repo_id = RepositoryId { bytes: [0x6B; 16] };
    let slab_cap = predigest_slab_cap().get();
    let patience = std::time::Duration::from_secs(20);

    let out = crate::test_store::run_at(
      &daemon,
      0,
      move || run_predigested_payload_legs(repo_id, slab_cap),
      patience,
    );
    daemon.stop();

    store.stop_owner();
    store.restart_owner();
    let restarted = store.handle();
    let daemon2 = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(restarted);
    });
    let repo_u128 = u128::from_be_bytes(repo_id.bytes);
    crate::test_store::run_at(
      &daemon2,
      0,
      move || async move {
        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        let got_rec_a = changeset_records(&disk, repo_id, 1).await.expect("rec 1");
        assert_eq!(got_rec_a, vec![out.rec_a]);
        let all_ids: Vec<[u8; 32]> = out
          .texts_a
          .iter()
          .chain(out.texts_b.iter())
          .chain(out.texts_c.iter())
          .map(|t| t.identity)
          .collect();
        let all_expected: Vec<Vec<u8>> = out
          .bodies_a
          .into_iter()
          .chain(out.bodies_b)
          .chain(out.bodies_c)
          .collect();
        let total: u64 = all_expected
          .iter()
          .map(|b| u64::try_from(b.len()).unwrap())
          .sum();
        let recovered = read_back_texts(&disk, repo_u128, &all_ids, total).await;
        assert_eq!(recovered, all_expected);
      },
      patience,
    );
    daemon2.stop();
  }

  /// Bundled outputs for [`svn_commit_small_single_message_land_and_replay`].
  #[derive(Clone)]
  struct SingleMessageOutput {
    records: Vec<(u64, Vec<u8>)>,
    texts: Vec<LandedText>,
    bodies: Vec<Vec<u8>>,
  }

  /// Computes the exact single-text payload length such that `payload + texts + record ==
  /// PIECE_BYTES` for `stage_landed_texts(..., prefix, &[body])`.
  fn exact_piece_payload_len(prefix: &str, record_len: usize) -> usize {
    let path_len = format!("/trunk/{prefix}_0.bin").len();
    let texts_len = slates_store::texts::COUNT_BYTES
      .saturating_add(slates_store::texts::entry_bytes(path_len, 0, false));
    PIECE_BYTES
      .checked_sub(texts_len.saturating_add(record_len))
      .expect("exact boundary record + Texts entry must fit within PIECE_BYTES")
  }

  /// One landed changeset leg collected by [`run_single_message_land_legs`].
  struct LandedLeg {
    seq: u64,
    record: Vec<u8>,
    texts: Vec<LandedText>,
    bodies: Vec<Vec<u8>>,
  }

  /// Specification for a single-text boundary changeset landed by [`land_boundary_leg`].
  struct BoundaryLegSpec<'a> {
    seq: u64,
    prefix: &'a str,
    seed: u8,
    record: &'a [u8],
    extra_bytes: usize,
    assert_msg: &'a str,
    expect_msg: &'a str,
  }

  /// Packs landed changeset legs into [`SingleMessageOutput`] for post-restart replay.
  fn collect_single_message_output(legs: [LandedLeg; 4]) -> SingleMessageOutput {
    let mut records = Vec::with_capacity(legs.len());
    let mut texts = Vec::new();
    let mut bodies = Vec::new();
    for leg in legs {
      records.push((leg.seq, leg.record));
      texts.extend(leg.texts);
      bodies.extend(leg.bodies);
    }
    SingleMessageOutput {
      records,
      texts,
      bodies,
    }
  }

  /// Stages one text whose `payload + texts + record` bytes equal `PIECE_BYTES + spec.extra_bytes`,
  /// asserts the measured total, and lands the changeset.
  async fn land_boundary_leg(
    disk: &StoreHandle,
    repo_id: RepositoryId,
    spec: BoundaryLegSpec<'_>,
  ) -> LandedLeg {
    let record = spec.record.to_vec();
    let payload_len = exact_piece_payload_len(spec.prefix, record.len()) + spec.extra_bytes;
    let bodies = vec![landing_test_bytes(spec.seed, payload_len)];
    let texts = crate::state::with_state(|s| stage_landed_texts(s, spec.prefix, &bodies)).unwrap();
    let (payload_bytes, texts_bytes, _) = measured(&texts).await.unwrap();
    let assert_msg = spec.assert_msg;
    assert_eq!(
      payload_bytes + texts_bytes + u64::try_from(record.len()).unwrap(),
      u64::try_from(PIECE_BYTES + spec.extra_bytes).unwrap(),
      "{assert_msg}"
    );
    land_changeset(disk, (repo_id, spec.seq), vec![record.clone()], &texts)
      .await
      .expect(spec.expect_msg);
    LandedLeg {
      seq: spec.seq,
      record,
      texts,
      bodies,
    }
  }

  /// Verifies landing an unstaged text returns typed `Uncommitted::NotHeld`.
  async fn assert_missing_text_not_held(disk: &StoreHandle, repo_id: RepositoryId, seq: u64) {
    let missing = vec![LandedText {
      path: b"/trunk/not_held.bin".to_vec(),
      identity: *blake3::hash(b"never-staged").as_bytes(),
      len: 32,
    }];
    let not_held = land_changeset(disk, (repo_id, seq), vec![b"rec".to_vec()], &missing).await;
    assert_eq!(not_held, Err(Uncommitted::NotHeld));
  }

  /// Lands the `< PIECE_BYTES` commit and exact `== PIECE_BYTES` commit that take the
  /// single-message path.
  async fn land_single_message_fits_legs(
    disk: &StoreHandle,
    repo_id: RepositoryId,
  ) -> [LandedLeg; 2] {
    let small_bodies = vec![landing_test_bytes(41, 128), landing_test_bytes(42, 256)];
    let small_rec = b"small-svn-commit-record-1".to_vec();
    let small_texts =
      crate::state::with_state(|s| stage_landed_texts(s, "small", &small_bodies)).unwrap();
    land_changeset(disk, (repo_id, 1), vec![small_rec.clone()], &small_texts)
      .await
      .expect("single-message small commit land");
    let small = LandedLeg {
      seq: 1,
      record: small_rec,
      texts: small_texts,
      bodies: small_bodies,
    };

    let exact = land_boundary_leg(
      disk,
      repo_id,
      BoundaryLegSpec {
        seq: 2,
        prefix: "exact",
        seed: 44,
        record: b"exact-piece-bytes-record-2",
        extra_bytes: 0,
        assert_msg: "exact boundary leg must total exactly PIECE_BYTES",
        expect_msg: "exact PIECE_BYTES single-message commit land",
      },
    )
    .await;
    [small, exact]
  }

  /// Lands the `== PIECE_BYTES + 1` total-bytes commit, verifies `NotHeld` for a missing text,
  /// and lands the `payload == PIECE_BYTES + 1` predigested commit.
  async fn land_piecewise_fallback_legs(
    disk: &StoreHandle,
    repo_id: RepositoryId,
  ) -> [LandedLeg; 2] {
    let plus_one = land_boundary_leg(
      disk,
      repo_id,
      BoundaryLegSpec {
        seq: 3,
        prefix: "plus1",
        seed: 45,
        record: b"plus-one-piece-bytes-rec-3",
        extra_bytes: 1,
        assert_msg: "plus-one boundary leg must total exactly PIECE_BYTES + 1",
        expect_msg: "PIECE_BYTES + 1 total sliced piecewise land",
      },
    )
    .await;

    assert_missing_text_not_held(disk, repo_id, 4).await;

    let over_bodies = vec![landing_test_bytes(43, PIECE_BYTES + 1)];
    let over_rec = b"over-piece-bytes-record-4".to_vec();
    let over_texts =
      crate::state::with_state(|s| stage_landed_texts(s, "over", &over_bodies)).unwrap();
    land_changeset(disk, (repo_id, 4), vec![over_rec.clone()], &over_texts)
      .await
      .expect("over-piece-bytes sliced land");
    let over = LandedLeg {
      seq: 4,
      record: over_rec,
      texts: over_texts,
      bodies: over_bodies,
    };
    [plus_one, over]
  }

  /// Lands a small `< PIECE_BYTES` commit, an exact `== PIECE_BYTES` commit, a `== PIECE_BYTES + 1`
  /// total-bytes commit (`payload < PIECE_BYTES`), a missing-text refusal (`NotHeld`), and a
  /// `payload == PIECE_BYTES + 1` predigested commit on shard 0.
  async fn run_single_message_land_legs(repo_id: RepositoryId) -> SingleMessageOutput {
    let disk = crate::state::with_state(|s| s.vcs_disk.clone())
      .flatten()
      .expect("disk");
    let [small, exact] = land_single_message_fits_legs(&disk, repo_id).await;
    let [plus_one, over] = land_piecewise_fallback_legs(&disk, repo_id).await;

    let counts = crate::state::with_state(|s| {
      (
        shard_counter(s, SINGLE_MESSAGE_LANDS),
        shard_counter(s, LANDED),
        shard_counter(s, PREDIGESTED_PAYLOAD_BYTES),
      )
    })
    .unwrap();
    assert_eq!(counts, (2, 4, u64::try_from(PIECE_BYTES + 1).unwrap()));
    collect_single_message_output([small, exact, plus_one, over])
  }

  /// Verifies cold-recovered `Record` and `Texts` bytes after restarting the `TestStore` owner.
  async fn assert_single_message_replay(repo_id: RepositoryId, out: SingleMessageOutput) {
    let disk = crate::state::with_state(|s| s.vcs_disk.clone())
      .flatten()
      .expect("disk");
    let repo_u128 = u128::from_be_bytes(repo_id.bytes);
    for (seq, expected_rec) in out.records {
      assert_eq!(
        changeset_records(&disk, repo_id, seq).await.unwrap(),
        vec![expected_rec]
      );
    }
    let ids: Vec<[u8; 32]> = out.texts.iter().map(|t| t.identity).collect();
    let total: u64 = out
      .bodies
      .iter()
      .map(|b| u64::try_from(b.len()).unwrap())
      .sum();
    let replayed = read_back_texts(&disk, repo_u128, &ids, total + 4096).await;
    assert_eq!(replayed, out.bodies);
  }

  /// W13.2-D2 (1-message small `svn_commit` `disk.land` + replay & exact boundary oracle):
  /// Do: (1) land a small commit (`< PIECE_BYTES`) and an exact-limit commit
  /// (`payload + texts + records == PIECE_BYTES`), verifying `single_message_lands == 2` and
  /// `predigested_payload_bytes == 0`; (2) land a `payload + texts + records == PIECE_BYTES + 1`
  /// commit (`payload < PIECE_BYTES`) and a `payload == PIECE_BYTES + 1` commit, plus a missing
  /// text (`NotHeld`), verifying `single_message_lands` stays `2`; (3) restart the `TestStore`
  /// owner and verify cold recovery reads exact `Record` and `Texts` bytes for every changeset.
  #[test]
  fn svn_commit_small_single_message_land_and_replay() {
    let mut store = crate::test_store::TestStore::start("svn-single-msg-land");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(handle);
    });
    let repo_id = RepositoryId { bytes: [0x7C; 16] };
    let patience = std::time::Duration::from_secs(15);

    let out = crate::test_store::run_at(
      &daemon,
      0,
      move || run_single_message_land_legs(repo_id),
      patience,
    );
    daemon.stop();

    store.stop_owner();
    store.restart_owner();
    let restarted = store.handle();
    let daemon2 = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(restarted);
    });
    crate::test_store::run_at(
      &daemon2,
      0,
      move || assert_single_message_replay(repo_id, out),
      patience,
    );
    daemon2.stop();
  }

  /// Helper for F3 regression test: stages `1_024` distinct 256-byte texts (`4 * PIECE_BYTES`,
  /// one single multi-piece slab), measures mid-slab sibling preemption during `fill_payload_wave`
  /// with `others_waiting() == true`, measures idle `pace_payload_step` skips when `!others_waiting()`,
  /// and lands all 1,024 texts via `land_changeset`.
  async fn run_f3_tiny_texts_slab_pacing(
    repo_id: RepositoryId,
    slab_cap: usize,
  ) -> (Vec<LandedText>, Vec<Vec<u8>>, u64, u64) {
    thread_local! {
      static F3_SIBLING_TURNS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
      static F3_STOP_SIBLING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    }
    let count = (PIECE_BYTES * 4) / 256;
    let bodies: Vec<Vec<u8>> = (0..count)
      .map(|idx| {
        let mut buf = landing_test_bytes(u8::try_from((idx % 250) + 1).unwrap(), 256);
        let tag = u32::try_from(idx).unwrap().to_le_bytes();
        buf[..4].copy_from_slice(&tag);
        buf
      })
      .collect();
    let payload_len = u64::try_from(PIECE_BYTES * 4).unwrap();
    let slab_u64 = u64::try_from(slab_cap.max(PIECE_BYTES * 4)).unwrap();
    let texts = crate::state::with_state(|s| stage_landed_texts(s, "tiny", &bodies)).unwrap();

    // Leg A: waiting sibling must be scheduled mid-slab across PIECE_BYTES slices.
    F3_SIBLING_TURNS.with(|c| c.set(0));
    F3_STOP_SIBLING.with(|c| c.set(false));
    let sibling = slates_rt::futures::spawn(async move {
      while !F3_STOP_SIBLING.with(core::cell::Cell::get) {
        F3_SIBLING_TURNS.with(|c| c.set(c.get().saturating_add(1)));
        slates_rt::futures::yield_now().await;
      }
    })
    .expect("spawn sibling");
    slates_rt::futures::yield_now().await;
    let turns_before = F3_SIBLING_TURNS.with(core::cell::Cell::get);
    let mut cursor = PayloadCursor::new(&texts);
    let mut recycled = Vec::new();
    let mut step_start = slates_rt::futures::now_ns();
    let mut preempted_skips = 0u64;
    let raw = fill_payload_wave(
      &mut cursor,
      payload_len,
      (slab_u64, 1),
      &mut recycled,
      (&mut step_start, &mut preempted_skips),
    )
    .await
    .expect("fill single 256 KiB slab with sibling waiting");
    let turns_during = F3_SIBLING_TURNS
      .with(core::cell::Cell::get)
      .saturating_sub(turns_before);
    F3_STOP_SIBLING.with(|c| c.set(true));
    let _ = slates_rt::futures::join(sibling).await;
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].1.len(), PIECE_BYTES * 4);
    assert_eq!(
      preempted_skips, 0,
      "active sibling must prevent idle yield skips during mid-slab fill"
    );

    // Leg B: idle shard fills the same single 256 KiB slab via paced pieces and records skips.
    let mut idle_cursor = PayloadCursor::new(&texts);
    let mut idle_start = slates_rt::futures::now_ns();
    let mut idle_skips = 0u64;
    let idle_raw = fill_payload_wave(
      &mut idle_cursor,
      payload_len,
      (slab_u64, 1),
      &mut recycled,
      (&mut idle_start, &mut idle_skips),
    )
    .await
    .expect("fill single 256 KiB slab on idle shard");
    assert_eq!(idle_raw, raw);

    let disk = crate::state::with_state(|s| s.vcs_disk.clone())
      .flatten()
      .expect("disk");
    land_changeset(&disk, (repo_id, 1), vec![b"f3-tiny-rec".to_vec()], &texts)
      .await
      .expect("land 1024 tiny texts");
    (texts, bodies, turns_during, idle_skips)
  }

  /// W13.2-D2 R1 P3 F3 regression test: Do stage 1,024 distinct 256-byte texts (`4 * PIECE_BYTES`,
  /// fitting in one single multi-piece `PreDigestedSlab`), fill that single slab with a sibling
  /// task waiting (`others_waiting() == true`) and on an idle shard, then land and read back every
  /// text via `StoreHandle::texts`. Expect: mid-slab pacing yields at least 3 times across the 4
  /// `PIECE_BYTES` slices so the sibling task runs `>= 3` turns during a single-slab fill, idle
  /// fills skip yields cleanly (`idle_skips > 0`), and all 1,024 texts round-trip byte-for-byte.
  #[test]
  fn f3_fill_slab_paces_tiny_texts_within_single_slab_and_preserves_round_trip() {
    let store = crate::test_store::TestStore::start("svn-f3-slab-pacing");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(handle);
    });
    let repo_id = RepositoryId { bytes: [0x8D; 16] };
    let repo_u128 = u128::from_be_bytes(repo_id.bytes);
    let slab_cap = predigest_slab_cap().get();
    let patience = std::time::Duration::from_secs(20);

    let (texts, bodies, turns_during, idle_skips) = crate::test_store::run_at(
      &daemon,
      0,
      move || run_f3_tiny_texts_slab_pacing(repo_id, slab_cap),
      patience,
    );
    assert!(
      turns_during >= 3,
      "single 4*PIECE_BYTES slab fill must yield mid-slab so waiting sibling runs >= 3 turns (got {turns_during})"
    );
    assert!(
      idle_skips > 0,
      "idle single 4*PIECE_BYTES slab fill must execute mid-slab pace checks (got idle_skips={idle_skips})"
    );
    crate::test_store::run_at(
      &daemon,
      0,
      move || async move {
        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        let ids: Vec<[u8; 32]> = texts.iter().map(|t| t.identity).collect();
        let total = u64::try_from(PIECE_BYTES * 4).unwrap();
        let recovered = read_back_texts(&disk, repo_u128, &ids, total).await;
        assert_eq!(recovered, bodies);
      },
      patience,
    );
    daemon.stop();
  }
}
