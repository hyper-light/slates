//! An import's texts put into the shard's content store as the dump is read (goal 93, P7 finding (2); main 01a20182's
//! order of 2026-11-22 05:28): the daemon's [`TextSink`] for `slates_svn`'s import, whose module docs ("Texts") state
//! the seam.
//!
//! **What.** The import stages each text with its header's length where it has one, on the one window buffer the
//! import owns and hands from text to text (`ContentStore::begin_object_reusing`; main 01a20182's routing of 2026-11-22
//! 07:38: a buffer a text was among the import's churners), grown once to the window over the import; every piece is kept a window at a time as it
//! arrives (`ContentStore::put_window`), within the budget the call is lent (`crate::vcs_store::within_budget`); a text
//! is sealed under the identity the import named it by, which must be the store's own. So no text is held whole on the
//! heap: before, the importer read each into a buffer of its header's length (26.2 MB of churn for 26.2 MB of text in
//! w-svn's attribution, `Importer::node_record`), the revision carried it to its landing, and the landing put it into
//! the store from there.
//!
//! **Holds.** Each sealed text holds one count of the store. A revision's sealed texts are handed to its landing once
//! the import hands the revision over ([`ImportTexts::take_sealed`]), which keeps those the revision names stored as the
//! texts it put and gives back the rest (`svn_commit::stage_texts`). An import that ends otherwise gives every staged and
//! sealed text back ([`ImportTexts::give_back`]).

use std::borrow::Cow;
use std::cell::RefCell;

use slates_svn::commit::drive::{StagedText, TextRefused, TextSink};
use slates_svn::dump::{Digest, Digests, DumpError, Md5, Sha1, check_text};
use slates_svn::index::ContentIdentity;
use slates_svn::svndiff::{
  Decoded, Decoder, SvndiffError, Version, Window, apply as apply_svndiff,
};
use slates_vcs::content::{HashedSubtree, HashedWindows};
use slates_vcs::{ContentId, ContentRefused, ContentStore, Writing};

/// Pre-hashed text bytes verified off-shard on [`crate::bulk_pool`] before insertion into
/// [`ContentStore`] via [`ContentStore::put_object_hashed_windows`].
#[derive(Clone, Debug)]
pub(crate) enum PreHashedData {
  /// An empty (0-byte) text with its plain BLAKE3 identity.
  Empty(ContentIdentity),
  /// A non-empty text with pre-computed whole-object and per-window BLAKE3 identities.
  Windows(HashedWindows),
}

impl PreHashedData {
  /// The plain BLAKE3 whole-object identity of the text.
  pub(crate) fn identity(&self) -> ContentIdentity {
    match self {
      Self::Empty(id) => *id,
      Self::Windows(hw) => hw.identity().0,
    }
  }

  /// Byte length of the text.
  pub(crate) fn len(&self) -> u64 {
    match self {
      Self::Empty(_) => 0,
      Self::Windows(hw) => u64::try_from(hw.len()).unwrap_or(u64::MAX),
    }
  }

  /// Clones the raw text bytes when a downstream topological wave applies an `svndiff` delta
  /// against this text as its base.
  pub(crate) fn clone_bytes(&self) -> Vec<u8> {
    match self {
      Self::Empty(_) => Vec::new(),
      Self::Windows(hw) => hw.clone().into_bytes(),
    }
  }

  /// Moves the owned text bytes out without copying (used by [`ImportTexts::admit_prehashed`] when
  /// re-hydrating shared windows via `ContentStore::bring_back_object`).
  pub(crate) fn into_bytes(self) -> Vec<u8> {
    match self {
      Self::Empty(_) => Vec::new(),
      Self::Windows(hw) => hw.into_bytes(),
    }
  }
}

/// Result of off-shard single-pass hashing (and optional `svndiff` decoding/application) for one
/// framed text slot.
#[derive(Debug)]
pub(crate) enum TextOutcome {
  /// Verified and pre-hashed, ready for direct [`ContentStore::put_object_hashed_windows`] and
  /// [`slates_svn::migration::Importer::admit_verified_text`].
  Ready {
    data: PreHashedData,
    md5: Md5,
    sha1: Sha1,
    size: u64,
  },
  /// Skipped (already-committed resumed revision) whose whole-text checksum or delta syntax passed.
  SkippedOk,
  /// Whole-text checksum mismatch or `svndiff` decode/admission refusal (`MigrationRefusal::Stream`).
  StreamError(DumpError),
  /// `svndiff` application refusal (`MigrationRefusal::Delta`).
  DeltaError(SvndiffError),
  /// Resulting delta text checksum mismatch (`MigrationRefusal::ChecksumMismatch`).
  DeltaChecksumMismatch { expected: Digest, actual: Digest },
  /// Internal pre-hashing invariant failure (`MigrationRefusal::Corrupt`).
  Corrupt,
  /// Statically unresolvable delta base or over-cap expansion: replay raw delta bytes through
  /// `Importer`'s streaming window path.
  Fallback(Vec<u8>),
  /// Downstream dependent of a predecessor slot that failed; never reached in stream order.
  SkippedAfterError,
}

impl TextOutcome {
  /// Heap bytes retained by this outcome while queued for replay, charged to shard retention.
  pub(crate) fn retained_bytes(&self) -> u64 {
    match self {
      Self::Ready { data, .. } => data.len(),
      Self::Fallback(raw) => u64::try_from(raw.len()).unwrap_or(u64::MAX),
      Self::SkippedOk
      | Self::StreamError(_)
      | Self::DeltaError(_)
      | Self::DeltaChecksumMismatch { .. }
      | Self::Corrupt
      | Self::SkippedAfterError => 0,
    }
  }
}

/// One svndiff header or window decoded under section-remaining and admission ceilings.
pub(crate) enum SvndiffStep {
  Header { version: Version, consumed: usize },
  Window { window: Window, consumed: usize },
  NeedMore,
}

/// Decodes one svndiff header or window from `rest` (`remaining` bytes left in the section),
/// checking `remaining` truncation (`SvndiffError::UnexpectedEnd`) before `admission`
/// (`DumpError::PastAdmission`) to match `slates_svn::dump::Reader`.
pub(crate) fn decode_svndiff_step(
  decoder: &mut Decoder,
  rest: &[u8],
  remaining: u64,
  admission: usize,
) -> Result<SvndiffStep, DumpError> {
  match decoder.decode(rest).map_err(DumpError::Svndiff)? {
    Decoded::Header { version, consumed } => {
      check_svndiff_admission(consumed, admission)?;
      Ok(SvndiffStep::Header { version, consumed })
    }
    Decoded::Window { window, consumed } => {
      check_svndiff_admission(consumed, admission)?;
      Ok(SvndiffStep::Window { window, consumed })
    }
    Decoded::NeedMore { needed } => {
      if u64::try_from(needed).unwrap_or(u64::MAX) > remaining {
        return Err(DumpError::Svndiff(SvndiffError::UnexpectedEnd));
      }
      check_svndiff_admission(needed, admission)?;
      Ok(SvndiffStep::NeedMore)
    }
  }
}

/// Computes MD5, SHA-1, and `HashedWindows` (per-window + whole-object BLAKE3 via safe
/// `blake3::hazmat`) for a whole text on a helper worker, strictly checking declared expectations
/// before producing [`TextOutcome::Ready`].
pub(crate) fn hash_whole_text(
  raw: Vec<u8>,
  expected: (Option<Md5>, Option<Sha1>),
  window: usize,
  skipped: bool,
) -> TextOutcome {
  let (md5, sha1) = match digest_slice(&raw) {
    Ok(digests) => digests,
    Err(err) => return TextOutcome::StreamError(err),
  };
  if let Err(err) = check_text(expected.0, expected.1, (md5, sha1)) {
    return TextOutcome::StreamError(err);
  }
  if skipped {
    return TextOutcome::SkippedOk;
  }
  let size = u64::try_from(raw.len()).unwrap_or(u64::MAX);
  let Some(data) = prehash_bytes(raw, window) else {
    return TextOutcome::Corrupt;
  };
  TextOutcome::Ready {
    data,
    md5,
    sha1,
    size,
  }
}

/// Abort reason inside [`run_svndiff`].
enum SvndiffRunAbort {
  /// Hard stream or delta error propagated to replay (boxed to keep `Result` error size small).
  Outcome(Box<TextOutcome>),
  /// Expanded target would exceed the derived wave byte ceiling; drop target and stream on-shard.
  TargetOverCap,
}

/// Boxes a terminal [`TextOutcome`] inside [`SvndiffRunAbort::Outcome`].
fn abort_outcome(outcome: TextOutcome) -> SvndiffRunAbort {
  SvndiffRunAbort::Outcome(Box::new(outcome))
}

/// Decodes raw `svndiff` bytes, applies windows against `base` (unless `skipped`) within
/// `max_target_bytes`, computes MD5, SHA-1, and `HashedWindows` in one worker job, and checks
/// declared result expectations. If target expansion would exceed `max_target_bytes`, drops the
/// partial target buffer immediately and returns [`TextOutcome::Fallback`] so replay streams
/// window-by-window under per-window `ShardBudget` enforcement.
pub(crate) fn apply_and_hash_delta(
  raw_delta: Vec<u8>,
  base: &[u8],
  expected: (Option<Md5>, Option<Sha1>),
  (window, admission, max_target_bytes): (usize, usize, usize),
  skipped: bool,
) -> TextOutcome {
  let (target, digests) =
    match run_svndiff(&raw_delta, base, (admission, max_target_bytes), skipped) {
      Ok(result) => result,
      Err(SvndiffRunAbort::TargetOverCap) => return TextOutcome::Fallback(raw_delta),
      Err(SvndiffRunAbort::Outcome(outcome)) => return *outcome,
    };
  if skipped {
    return TextOutcome::SkippedOk;
  }
  let (md5, sha1) = match digests.finish() {
    Ok(finished) => finished,
    Err(err) => return TextOutcome::StreamError(err),
  };
  if let Err(err) = check_text(expected.0, expected.1, (md5, sha1)) {
    return match err {
      DumpError::ChecksumMismatch { expected, actual } => {
        TextOutcome::DeltaChecksumMismatch { expected, actual }
      }
      other => TextOutcome::StreamError(other),
    };
  }
  let size = u64::try_from(target.len()).unwrap_or(u64::MAX);
  let Some(data) = prehash_bytes(target, window) else {
    return TextOutcome::Corrupt;
  };
  TextOutcome::Ready {
    data,
    md5,
    sha1,
    size,
  }
}

/// Decodes `raw_delta` with `svndiff::Decoder` under `admission` and applies windows onto `base`
/// within `max_target_bytes` while feeding a running [`Digests`] context when `!skipped`.
fn run_svndiff(
  raw_delta: &[u8],
  base: &[u8],
  (admission, max_target_bytes): (usize, usize),
  skipped: bool,
) -> Result<(Vec<u8>, Digests), SvndiffRunAbort> {
  let mut decoder = Decoder::new();
  let mut digests = Digests::new().map_err(|err| abort_outcome(TextOutcome::StreamError(err)))?;
  let mut target = Vec::new();
  let mut win_buf = Vec::new();
  let mut offset = 0usize;
  while offset < raw_delta.len() {
    let rest = raw_delta.get(offset..).unwrap_or_default();
    let consumed = decode_one_svndiff(
      &mut decoder,
      rest,
      (admission, max_target_bytes),
      (base, skipped),
      (&mut win_buf, &mut target, &mut digests),
    )?;
    offset = offset.saturating_add(consumed);
  }
  decoder
    .finish(&[])
    .map_err(|err| abort_outcome(TextOutcome::StreamError(DumpError::Svndiff(err))))?;
  Ok((target, digests))
}

/// Decodes and (when `!skipped`) applies one svndiff header or window from `rest`.
fn decode_one_svndiff(
  decoder: &mut Decoder,
  rest: &[u8],
  (admission, max_target_bytes): (usize, usize),
  (base, skipped): (&[u8], bool),
  (win_buf, target, digests): (&mut Vec<u8>, &mut Vec<u8>, &mut Digests),
) -> Result<usize, SvndiffRunAbort> {
  let remaining = u64::try_from(rest.len()).unwrap_or(u64::MAX);
  match decode_svndiff_step(decoder, rest, remaining, admission)
    .map_err(|err| abort_outcome(TextOutcome::StreamError(err)))?
  {
    SvndiffStep::Header { consumed, .. } => Ok(consumed),
    SvndiffStep::Window { window, consumed } => {
      if !skipped {
        apply_checked_window(&window, base, max_target_bytes, (win_buf, target, digests))?;
      }
      Ok(consumed)
    }
    SvndiffStep::NeedMore => Err(abort_outcome(TextOutcome::StreamError(DumpError::Svndiff(
      SvndiffError::UnexpectedEnd,
    )))),
  }
}

/// Applies one decoded window into `target` if the expanded length stays within `max_target_bytes`.
fn apply_checked_window(
  window: &Window,
  base: &[u8],
  max_target_bytes: usize,
  (win_buf, target, digests): (&mut Vec<u8>, &mut Vec<u8>, &mut Digests),
) -> Result<(), SvndiffRunAbort> {
  let win_len = usize::try_from(window.target_len).unwrap_or(usize::MAX);
  if target.len().saturating_add(win_len) > max_target_bytes {
    return Err(SvndiffRunAbort::TargetOverCap);
  }
  let view = source_slice(base, window.source_offset, window.source_len)
    .ok_or_else(|| abort_outcome(TextOutcome::DeltaError(SvndiffError::SourceShort)))?;
  win_buf.clear();
  apply_svndiff(window, view, win_buf)
    .map_err(|err| abort_outcome(TextOutcome::DeltaError(err)))?;
  digests
    .update(win_buf)
    .map_err(|err| abort_outcome(TextOutcome::StreamError(err)))?;
  target.extend_from_slice(win_buf);
  Ok(())
}

/// Enforces the dump reader's `Admission` ceiling on a decoded svndiff frame.
fn check_svndiff_admission(needed: usize, admitted: usize) -> Result<(), DumpError> {
  if needed > admitted {
    return Err(DumpError::PastAdmission { needed, admitted });
  }
  Ok(())
}

/// Slices `[offset, offset + length)` from `base`, returning `None` if out of bounds.
fn source_slice(base: &[u8], offset: u64, length: u64) -> Option<&[u8]> {
  let start = usize::try_from(offset).ok()?;
  let end = start.checked_add(usize::try_from(length).ok()?)?;
  base.get(start..end)
}

/// Computes `(Md5, Sha1)` of `bytes` via `slates_svn::dump::Digests` (aws-lc-rs).
fn digest_slice(bytes: &[u8]) -> Result<(Md5, Sha1), DumpError> {
  let mut digests = Digests::new()?;
  digests.update(bytes)?;
  digests.finish()
}

/// Builds [`PreHashedData`] (single-pass `HashedSubtree` -> `HashedWindows` via `blake3::hazmat`,
/// or `Empty` for zero-length texts).
fn prehash_bytes(bytes: Vec<u8>, window: usize) -> Option<PreHashedData> {
  if bytes.is_empty() {
    return Some(PreHashedData::Empty(ContentId::of(&[]).0));
  }
  let subtree = HashedSubtree::of_aligned_span(0, bytes, window)?;
  let hashed = HashedWindows::from_subtrees(vec![subtree], window)?;
  Some(PreHashedData::Windows(hashed))
}

/// The texts an import put into the content store (module docs), kept with the import between its calls: the one being
/// put and those sealed since its revision began, each sealed one holding one count of the store.
#[derive(Debug, Default)]
pub(crate) struct ImportTexts {
  /// The text being put: its number, its writer, and the bytes put so far.
  staged: Option<(StagedText, Writing, u64)>,
  /// The texts sealed since the open revision began, each with its length.
  sealed: Vec<(ContentIdentity, u64)>,
  /// The window buffer the import owns, handed from each text to the next (module docs).
  spare: Vec<u8>,
  /// The next text's number.
  next: u64,
}

impl ImportTexts {
  /// Inserts a pre-hashed text ([`PreHashedData`] verified off-shard on `BulkPool`) directly into
  /// `store` via [`ContentStore::put_object_hashed_windows`] (skipping `put_window` double-hashing),
  /// restores any shared window previously let go by an earlier landed repository on this shard,
  /// pins it unlanded (A-760 / ruling (B)), and records its hold on `self` for landing hand-over.
  pub(crate) fn admit_prehashed(
    &mut self,
    store: &mut ContentStore,
    data: PreHashedData,
  ) -> Result<ContentIdentity, TextRefused> {
    let len = data.len();
    let made = match &data {
      PreHashedData::Empty(_) => store.put_object(&[]),
      PreHashedData::Windows(hashed) => store.put_object_hashed_windows(hashed),
    }
    .map_err(|refusal| refused(&refusal))?;
    if !store.holds_whole(&made) {
      let bytes = data.into_bytes();
      if let Err(refusal) = store.bring_back_object(&made, &bytes) {
        let _ = store.release(&made);
        return Err(refused(&refusal));
      }
    }
    if let Err(refusal) = store.pin_unlanded(&made) {
      let _ = store.release(&made);
      return Err(refused(&refusal));
    }
    let identity = made.0;
    self.sealed.push((identity, len));
    Ok(identity)
  }

  /// The texts sealed since the open revision began, taken out with their holds: the revision's, once the import hands
  /// it over (module docs, "Holds").
  pub(crate) fn take_sealed(&mut self) -> Vec<ContentIdentity> {
    std::mem::take(&mut self.sealed)
      .into_iter()
      .map(|(identity, _)| identity)
      .collect()
  }

  /// Gives back every text staged and sealed: an import that ended without handing its revision over.
  pub(crate) fn give_back(&mut self, store: &mut ContentStore) {
    if let Some((_, mut writing, _)) = self.staged.take() {
      self.spare = writing.take_buffer();
      store.abandon_object(writing);
    }
    for (identity, _) in std::mem::take(&mut self.sealed) {
      store.unpin_unlanded(&ContentId(identity));
      let _ = store.release(&ContentId(identity));
    }
  }
}

/// [`ImportTexts`] over the content store for one call of the import: the sink it writes through.
pub(crate) struct InStore<'a> {
  /// The import's texts.
  texts: RefCell<&'a mut ImportTexts>,
  /// The shard's content store, lent its budget for the call.
  store: RefCell<&'a mut ContentStore>,
}

impl<'a> InStore<'a> {
  /// `texts` put into `store` for one call.
  pub(crate) fn new(texts: &'a mut ImportTexts, store: &'a mut ContentStore) -> Self {
    Self {
      texts: RefCell::new(texts),
      store: RefCell::new(store),
    }
  }
}

/// The sink's refusal for the content store's: past the shard's room, the room it could still take; any other, the
/// store's table at its room.
fn refused(refused: &ContentRefused) -> TextRefused {
  match *refused {
    ContentRefused::OverBudget { room, .. } => TextRefused::Room { available: room },
    _ => TextRefused::Held,
  }
}

impl TextSink for InStore<'_> {
  /// Begins the text's object on the import's one window buffer (module docs); one text at a time.
  fn stage(&self, len: Option<u64>) -> Result<StagedText, TextRefused> {
    let mut texts = self.texts.borrow_mut();
    if texts.staged.is_some() {
      return Err(TextRefused::Held);
    }
    let number = StagedText(texts.next);
    texts.next = texts.next.checked_add(1).ok_or(TextRefused::Held)?;
    let spare = std::mem::take(&mut texts.spare);
    let writing = self.store.borrow().begin_object_reusing(len, spare);
    texts.staged = Some((number, writing, 0));
    Ok(number)
  }

  fn append(&self, staged: StagedText, bytes: &[u8]) -> Result<(), TextRefused> {
    let mut texts = self.texts.borrow_mut();
    let (number, writing, put) = texts.staged.as_mut().ok_or(TextRefused::Unknown)?;
    if *number != staged {
      return Err(TextRefused::Unknown);
    }
    self
      .store
      .borrow_mut()
      .put_window(writing, bytes)
      .map_err(|refusal| refused(&refusal))?;
    *put = put.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    Ok(())
  }

  /// Finishes the text's object, which must be the store's own under `identity`; refused, the object given up.
  fn seal(&self, staged: StagedText, identity: ContentIdentity) -> Result<(), TextRefused> {
    let mut texts = self.texts.borrow_mut();
    match texts.staged.take() {
      Some((number, mut writing, put)) if number == staged => {
        let mut store = self.store.borrow_mut();
        let made = store.finish_object(&mut writing);
        texts.spare = writing.take_buffer();
        let made = match made {
          Ok(made) => made,
          Err(refusal) => {
            store.abandon_object(writing);
            return Err(refused(&refusal));
          }
        };
        if made != ContentId(identity) {
          let _ = store.release(&made);
          return Err(TextRefused::Unknown);
        }
        // Unlanded until its batch lands: no landed text's let-go takes a window it shares meanwhile (main's ruling (B)
        // of 2026-11-24), whoever lands then, its own import's batch or a client's commit between two batches. Unpinned
        // where its hold is given back: its batch's landing, or however its write ends.
        if let Err(refusal) = store.pin_unlanded(&made) {
          let _ = store.release(&made);
          return Err(refused(&refusal));
        }
        texts.sealed.push((identity, put));
        Ok(())
      }
      other => {
        texts.staged = other;
        Err(TextRefused::Unknown)
      }
    }
  }

  /// A text sealed since the open revision began, read whole from the store: a later delta of the same revision may
  /// name it as its base.
  fn sealed(&self, identity: &ContentIdentity) -> Option<Cow<'_, [u8]>> {
    let len = self
      .texts
      .borrow()
      .sealed
      .iter()
      .find(|(sealed, _)| sealed == identity)?
      .1;
    let store = self.store.borrow();
    store
      .object_bytes(&store.root_of(&ContentId(*identity)), len)
      .map(Cow::Owned)
  }

  fn sealed_piece(&self, identity: &ContentIdentity, offset: u64, len: usize) -> Option<Vec<u8>> {
    let size = self
      .texts
      .borrow()
      .sealed
      .iter()
      .find(|(sealed, _)| sealed == identity)?
      .1;
    if offset >= size {
      return (offset == size).then(Vec::new);
    }
    let store = self.store.borrow();
    let run = store.run_at(&ContentId(*identity), size, offset)?;
    Some(run.get(..len).unwrap_or(&run).to_vec())
  }
}
