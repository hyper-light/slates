//! A verified push's revisions kept in the repository's index (A-657; §4.17.3 "Push" step 6: "The changesets become the
//! versions' objects"): every changeset, manifest and file revision the push brought, appended in 7.2's order (the
//! changelog, then the manifest log, then each file log in the order the push sent it, as `changegroup.apply` adds them
//! \[C\]), each text kept once as content, a file revision's metadata block apart from its bytes and its parents in the
//! order 7.2 stores them (`FileRevision::parents_as_stored`, the issue6528 rule).
//!
//! **All or none.** The revisions go into a fork of the index ([`fork_with`]), which shares the index's tables and adds
//! only its own rows. The caller keeps the fork in the index's place once the push's register entry commits, or
//! releases it when the entry is refused; the index it was forked from is never changed, so a refusal at any point
//! leaves the repository's objects exactly as they were. Each text's hold is given back once the rows hold it, as the
//! import gives its holds back (A-630).

use slates_vcs::{ContentId, ContentRefused, ContentStore, Hashed, IndexRefused};

use super::verify::{Arrived, Verified};
use crate::index::{self, GivenManifest, HgIndex, IncomingDelta, Log, NewChangeset, NewRevision};
use crate::read::to_u64;
use crate::{Admission, Node, PastAdmission, changeset, filerev};

/// Why a push's revisions could not be kept; nothing of them is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unindexed {
  /// The index refused a group (its budget, a row that differs, a log full).
  Index(index::Refused),
  /// The index's fork or release refused (its budget).
  Fork(IndexRefused),
  /// The content store refused a text (its budget).
  Content(ContentRefused),
  /// A changeset's text the reader refuses: never met for a verified push.
  Changeset {
    /// The changeset.
    node: Node,
    /// What the reader found.
    fault: changeset::Refusal,
  },
  /// A file revision's text the reader refuses: never met for a verified push.
  FileRevision {
    /// The revision.
    node: Node,
    /// What the reader found.
    fault: filerev::Refusal,
  },
  /// More than the request's admission had left.
  PastAdmission(PastAdmission),
  /// A refusal, and the release of what it held refused beside it.
  Unreleased {
    /// The first refusal.
    cause: Box<Unindexed>,
    /// The release's.
    release: IndexRefused,
  },
}

impl From<PastAdmission> for Unindexed {
  fn from(past: PastAdmission) -> Self {
    Self::PastAdmission(past)
  }
}

impl From<ContentRefused> for Unindexed {
  fn from(refused: ContentRefused) -> Self {
    Self::Content(refused)
  }
}

impl From<index::Refused> for Unindexed {
  fn from(refused: index::Refused) -> Self {
    Self::Index(refused)
  }
}

/// Owned bytes paired with their worker-computed BLAKE3 identity (either single-window [`Hashed`]
/// or multi-window [`slates_vcs::content::HashedWindows`] computed in one pass on a worker shard
/// so owner-shard storage skips per-window re-hashing).
pub(crate) enum PrehashedBytes {
  /// Single-window (or non-subtree-window) pre-hashed bytes.
  Single(Hashed<Vec<u8>>),
  /// Multi-window pre-hashed bytes carrying both whole-object and per-window identities.
  Windows(slates_vcs::content::HashedWindows),
}

/// Borrowed view of [`PrehashedBytes`] for [`Puts::put_prehashed`].
#[derive(Clone)]
pub(crate) enum PrehashedBytesRef<'a> {
  /// Single-window pre-hashed slice.
  Single(Hashed<&'a [u8]>),
  /// Multi-window pre-hashed object.
  Windows(&'a slates_vcs::content::HashedWindows),
}

impl PrehashedBytes {
  /// Whether `len` bytes hash into multi-window [`Self::Windows`] at `window` (strictly longer
  /// than one BLAKE3 subtree window).
  pub(crate) fn uses_windows(len: usize, window: usize) -> bool {
    len > window && slates_vcs::content::is_blake3_subtree_window(window)
  }

  /// Hashes `bytes` once on a worker shard: computes per-window + whole-object identities in one
  /// BLAKE3 pass via [`slates_vcs::content::ParallelWindowHasher`] when [`Self::uses_windows`]
  /// holds, or [`Hashed::of`] otherwise.
  pub(crate) fn hash_for_store(bytes: Vec<u8>, window: usize) -> Self {
    if !Self::uses_windows(bytes.len(), window) {
      return Self::Single(Hashed::of(bytes));
    }
    let mut hasher = match slates_vcs::content::ParallelWindowHasher::new(bytes, window) {
      Ok(hasher) => hasher,
      Err(bytes) => return Self::Single(Hashed::of(bytes)),
    };
    while let Some(true) = hasher.hash_next_in_place() {}
    match hasher.finish() {
      Ok(windows) => Self::Windows(windows),
      Err(bytes) => Self::Single(Hashed::of(bytes)),
    }
  }

  /// Plain BLAKE3 identity of the whole object.
  pub(crate) fn identity(&self) -> ContentId {
    match self {
      Self::Single(hashed) => hashed.identity(),
      Self::Windows(windows) => windows.identity(),
    }
  }

  /// Byte length of the object.
  pub(crate) fn len(&self) -> usize {
    match self {
      Self::Single(hashed) => hashed.bytes().len(),
      Self::Windows(windows) => windows.len(),
    }
  }

  /// Borrowed reference for [`Puts::put_prehashed`].
  pub(crate) fn as_ref(&self) -> PrehashedBytesRef<'_> {
    match self {
      Self::Single(hashed) => PrehashedBytesRef::Single(hashed.as_ref()),
      Self::Windows(windows) => PrehashedBytesRef::Windows(windows),
    }
  }

  /// Recovers the owned byte buffer.
  pub(crate) fn into_bytes(self) -> Vec<u8> {
    match self {
      Self::Single(hashed) => hashed.into_bytes(),
      Self::Windows(windows) => windows.into_bytes(),
    }
  }
}

/// The holds the texts' puts took, given back once the rows hold the contents or the push is refused.
#[derive(Default)]
struct Puts(Vec<ContentId>);

impl Puts {
  /// Keeps `bytes` as content and records the hold.
  fn put(&mut self, store: &mut ContentStore, bytes: &[u8]) -> Result<ContentId, Unindexed> {
    let identity = store.put_object(bytes)?;
    self.0.push(identity);
    Ok(identity)
  }

  /// Keeps pre-hashed `prehashed` as content whole without re-running BLAKE3 on the owner shard
  /// (using `put_object_hashed_windows` for multi-window objects and bringing back whole only if a
  /// previously let-go shared window is missing).
  fn put_prehashed(
    &mut self,
    store: &mut ContentStore,
    prehashed: PrehashedBytesRef<'_>,
  ) -> Result<ContentId, Unindexed> {
    let identity = match prehashed {
      PrehashedBytesRef::Single(hashed) => store.put_object_whole_hashed(hashed)?,
      PrehashedBytesRef::Windows(windows) => {
        let identity = store.put_object_hashed_windows(windows)?;
        if store.holds_whole(&identity) {
          identity
        } else {
          let _ = store.release(&identity);
          let hashed = windows.clone().into_hashed();
          store.put_object_whole_hashed(hashed.as_ref())?
        }
      }
    };
    self.0.push(identity);
    Ok(identity)
  }

  /// Gives back every hold: the first refusal, if any.
  fn give_back(self, store: &mut ContentStore) -> Result<(), ContentRefused> {
    let mut first = Ok(());
    for identity in &self.0 {
      first = first.and(store.release(identity).map(drop));
    }
    first
  }
}

/// A fork of `index` holding every revision `verified` brought (module docs); refused, the fork is released and every
/// hold given back, and `index` is as it was.
pub fn fork_with(
  index: &mut HgIndex,
  store: &mut ContentStore,
  verified: &Verified,
  admission: &mut Admission,
) -> Result<HgIndex, Unindexed> {
  let mut fork = index.fork(store).map_err(Unindexed::Fork)?;
  let mut puts = Puts::default();
  let appended = append(&mut fork, store, verified, &mut puts, admission);
  let given = puts.give_back(store).map_err(IndexRefused::Content);
  let refused = match (appended, given) {
    (Ok(()), Ok(())) => return Ok(fork),
    (Ok(()), Err(release)) => Unindexed::Fork(release),
    (Err(cause), Ok(())) => cause,
    (Err(cause), Err(release)) => Unindexed::Unreleased {
      cause: Box::new(cause),
      release,
    },
  };
  match fork.release(store) {
    Ok(()) => Err(refused),
    Err(release) => Err(Unindexed::Unreleased {
      cause: Box::new(refused),
      release,
    }),
  }
}

/// Summary of one revision kept by [`keep_one_prepared`], avoiding follow-up `HgIndex::len` and
/// `HgIndex::revision` readbacks during segmented intake.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeptOne {
  /// The assigned revision number in its log.
  pub(crate) rev: u32,
  /// Primary stored content identity (changeset text, manifest delta/text, or file bytes).
  pub(crate) bytes: ContentId,
  /// Optional file metadata block content identity.
  pub(crate) block: Option<ContentId>,
  /// Resident stored byte length (delta length for delta manifests, else text length).
  pub(crate) stored_bytes: u64,
}

/// Precomputed manifest inputs for [`PrecomputedKeep::Manifest`].
pub(crate) struct PrecomputedManifest<'a> {
  /// Full manifest text (borrowed from `Hashed` or `Arrived`).
  pub(crate) text: &'a [u8],
  /// Pre-hashed full manifest text, if computed on a worker shard.
  pub(crate) hashed_text: Option<Hashed<&'a [u8]>>,
  /// Optional incoming verified delta reused directly against the preceding manifest revision.
  pub(crate) incoming_delta: Option<IncomingDelta<'a>>,
}

/// Precomputed file inputs for [`PrecomputedKeep::File`].
pub(crate) struct PrecomputedFile<'a> {
  /// Full file revision text length (metadata header plus body).
  pub(crate) text_len: usize,
  /// Stored first parent after `filerev::split` issue6528 normalization.
  pub(crate) p1: Node,
  /// Stored second parent after `filerev::split` issue6528 normalization.
  pub(crate) p2: Node,
  /// Pre-hashed file body bytes (single- or multi-window).
  pub(crate) hashed_bytes: PrehashedBytesRef<'a>,
  /// Optional pre-hashed metadata block bytes.
  pub(crate) hashed_block: Option<PrehashedBytesRef<'a>>,
}

/// Worker-precomputed metadata and BLAKE3 identities for [`keep_one_prepared`], allowing owner-shard
/// commits to skip redundant parsing, `delta::encode_lines`, and BLAKE3 hashing.
pub(crate) enum PrecomputedKeep<'a> {
  /// Changeset text already decoded and BLAKE3-hashed on a worker shard.
  Changeset {
    /// Pre-hashed changeset text.
    hashed: PrehashedBytesRef<'a>,
    /// Decoded manifest node.
    manifest: Node,
    /// Decoded branch name.
    branch: &'a [u8],
    /// Whether the changeset closes its branch.
    closed: bool,
  },
  /// Manifest revision with optional pre-hashed text and optional verified incoming delta.
  Manifest(PrecomputedManifest<'a>),
  /// Manifest revision whose exact stored content (delta or whole snapshot) was already
  /// pre-hashed on a worker shard and whose `(base, delta_len, chain)` fields are known.
  StoredManifest {
    /// Full manifest text byte length.
    whole: u64,
    /// Pre-hashed delta or whole manifest content to store in `ContentStore`.
    content: PrehashedBytesRef<'a>,
    /// Stored delta fields `(base_rev, delta_len, chain)` or `WHOLE`.
    stored: crate::index::Stored,
  },
  /// File revision already split and BLAKE3-hashed on a worker shard.
  File(PrecomputedFile<'a>),
  /// Streamed file or manifest revision taken a window at a time (goal 93, C1 (2)): its whole
  /// length told apart from `Arrived::text`, and for a streamed manifest its pre-stored fields.
  Streamed {
    /// Whole revision text length (framing included for files).
    whole: u64,
    /// Manifest delta fields `(base, delta_len, chain)` when its row content is already stored.
    stored: Option<crate::index::Stored>,
  },
}

/// Keeps one revision a push brought in `fork`'s `log` (A-720, the sliced intake) with optional
/// [`PrecomputedKeep`] data computed on a worker shard, supplied from the incoming changegroup
/// delta, or streamed a window at a time: its text kept as content once and its row appended,
/// numbered its log's next, as [`fork_with`] keeps a group; the holds its puts took given back.
/// `previous` is the node and whole text of the revision the intake kept last, so a manifest's
/// delta is made against it rather than a text rebuilt from its chain
/// (`HgIndex::append_revisions_after`, A-732). `known_next` optionally supplies the caller-tracked
/// next revision number for `log`. Refused, what it put is given back and `fork` holds none of it.
pub(crate) fn keep_one_prepared(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  log: Log<'_>,
  (arrived, previous): (&Arrived, Option<(&Node, &[u8])>),
  (kept, known_next, precomputed): (Option<ContentId>, Option<u32>, Option<PrecomputedKeep<'_>>),
  admission: &mut Admission,
) -> Result<Option<KeptOne>, Unindexed> {
  let mut puts = Puts::default();
  let one = core::slice::from_ref(arrived);
  let outcome = match (log, precomputed, kept) {
    (
      Log::Changelog,
      Some(PrecomputedKeep::Changeset {
        hashed,
        manifest,
        branch,
        closed,
      }),
      _,
    ) => keep_precomputed_changeset(
      fork,
      store,
      arrived,
      (hashed, manifest, branch, closed),
      &mut puts,
    ),
    (Log::Changelog, _, _) => changesets(fork, store, one, &mut puts, admission),
    (
      Log::Manifest,
      Some(PrecomputedKeep::Streamed {
        whole,
        stored: Some(stored),
      }),
      Some(content),
    ) => keep_stored_manifest(
      fork,
      store,
      (arrived, content, whole, stored),
      (&mut puts, admission),
    ),
    (
      Log::Manifest,
      Some(PrecomputedKeep::StoredManifest {
        whole,
        content,
        stored,
      }),
      _,
    ) => keep_prehashed_stored_manifest(
      fork,
      store,
      (arrived, content, whole, stored),
      (&mut puts, admission),
    ),
    (Log::Manifest, Some(PrecomputedKeep::Manifest(manifest)), _) => {
      keep_manifest_one(fork, store, (arrived, previous), manifest, known_next)
    }
    (Log::File(_), Some(PrecomputedKeep::File(file)), _) => {
      keep_precomputed_file(fork, store, log, arrived, file, (known_next, &mut puts))
    }
    (Log::Manifest | Log::File(_), other, kept) => {
      let whole = match other {
        Some(PrecomputedKeep::Streamed { whole, .. }) => Some(whole),
        _ => None,
      };
      keep_default_revision(
        fork,
        store,
        log,
        (arrived, previous),
        (kept, whole, known_next),
        (&mut puts, admission),
      )
    }
  };
  let given = puts.give_back(store).map_err(IndexRefused::Content);
  match (outcome, given) {
    (Ok(kept), Ok(())) => Ok(kept),
    (Ok(_), Err(release)) => Err(Unindexed::Fork(release)),
    (Err(cause), Ok(())) => Err(cause),
    (Err(cause), Err(release)) => Err(Unindexed::Unreleased {
      cause: Box::new(cause),
      release,
    }),
  }
}

/// Appends one manifest taken a window at a time (main's ruling (B)): its content is already kept
/// in `store` and its stored fields `(base, delta_len, chain)` are already known.
fn keep_stored_manifest(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  (arrived, content, whole, stored): (&Arrived, ContentId, u64, crate::index::Stored),
  (puts, admission): (&mut Puts, &mut Admission),
) -> Result<Option<KeptOne>, Unindexed> {
  puts.0.push(content);
  admission
    .charge_items::<NewRevision>(1)
    .map_err(Unindexed::from)?;
  let row = NewRevision {
    node: arrived.node,
    p1: arrived.p1,
    p2: arrived.p2,
    link: arrived.link,
    flags: 0,
    len: whole,
    bytes: content,
    block: None,
  };
  let revs = fork
    .append_stored(store, Log::Manifest, &[(row, stored)])
    .map_err(Unindexed::from)?;
  let stored_bytes = if stored.0 != crate::index::NONE {
    stored.1
  } else {
    whole
  };
  Ok(revs.first().copied().map(|rev| KeptOne {
    rev,
    bytes: content,
    block: None,
    stored_bytes,
  }))
}

/// Appends one manifest or file revision via [`revisions`] and [`HgIndex::append_revisions_at`].
fn keep_default_revision(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  log: Log<'_>,
  (arrived, previous): (&Arrived, Option<(&Node, &[u8])>),
  (kept, whole, known_next): (Option<ContentId>, Option<u64>, Option<u32>),
  (puts, admission): (&mut Puts, &mut Admission),
) -> Result<Option<KeptOne>, Unindexed> {
  let one = core::slice::from_ref(arrived);
  let files = matches!(log, Log::File(_));
  let group = revisions(store, (one, kept, whole), puts, admission, files)?;
  let (revs, last) = fork
    .append_revisions_at(
      store,
      log,
      &group,
      (previous, &[(arrived.node, arrived.text.as_slice())]),
      known_next,
    )
    .map_err(Unindexed::from)?;
  Ok(
    revs
      .first()
      .copied()
      .zip(last)
      .map(|(rev, (bytes, block, stored_bytes))| KeptOne {
        rev,
        bytes,
        block,
        stored_bytes,
      }),
  )
}

/// Appends one manifest whose delta or whole snapshot content was pre-hashed on a worker shard.
fn keep_prehashed_stored_manifest(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  (arrived, content, whole, stored): (&Arrived, PrehashedBytesRef<'_>, u64, crate::index::Stored),
  (puts, admission): (&mut Puts, &mut Admission),
) -> Result<Option<KeptOne>, Unindexed> {
  let content_id = puts.put_prehashed(store, content)?;
  admission
    .charge_items::<NewRevision>(1)
    .map_err(Unindexed::from)?;
  let row = NewRevision {
    node: arrived.node,
    p1: arrived.p1,
    p2: arrived.p2,
    link: arrived.link,
    flags: 0,
    len: whole,
    bytes: content_id,
    block: None,
  };
  let revs = fork
    .append_stored(store, Log::Manifest, &[(row, stored)])
    .map_err(Unindexed::from)?;
  let stored_bytes = if stored.0 != crate::index::NONE {
    stored.1
  } else {
    whole
  };
  Ok(revs.first().copied().map(|rev| KeptOne {
    rev,
    bytes: content_id,
    block: None,
    stored_bytes,
  }))
}

/// Appends one changeset whose text was already decoded and BLAKE3-hashed on a worker shard.
fn keep_precomputed_changeset(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  arrived: &Arrived,
  (hashed, manifest, branch, closed): (PrehashedBytesRef<'_>, Node, &[u8], bool),
  puts: &mut Puts,
) -> Result<Option<KeptOne>, Unindexed> {
  let text_len = match &hashed {
    PrehashedBytesRef::Single(h) => to_u64(h.bytes().len()),
    PrehashedBytesRef::Windows(w) => to_u64(w.len()),
  };
  let text = puts.put_prehashed(store, hashed)?;
  let row = NewChangeset {
    node: arrived.node,
    p1: arrived.p1,
    p2: arrived.p2,
    flags: 0,
    len: text_len,
    text,
    manifest,
    closed,
    branch,
  };
  let revs = fork.append_changesets(store, &[row])?;
  Ok(revs.first().copied().map(|rev| KeptOne {
    rev,
    bytes: text,
    block: None,
    stored_bytes: text_len,
  }))
}

/// Appends one manifest using [`HgIndex::append_revisions_given`] so incoming verified deltas and
/// worker-computed BLAKE3 identities bypass `delta::encode_lines` and owner-shard hashing.
fn keep_manifest_one(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  (arrived, previous): (&Arrived, Option<(&Node, &[u8])>),
  manifest: PrecomputedManifest<'_>,
  known_next: Option<u32>,
) -> Result<Option<KeptOne>, Unindexed> {
  /// Format: placeholder identity replaced by `HgIndex::kept_as`.
  const PENDING_MANIFEST: ContentId = ContentId([0u8; 32]);
  let row = NewRevision {
    node: arrived.node,
    p1: arrived.p1,
    p2: arrived.p2,
    link: arrived.link,
    flags: 0,
    len: to_u64(manifest.text.len()),
    bytes: PENDING_MANIFEST,
    block: None,
  };
  let given = [GivenManifest {
    node: arrived.node,
    text: manifest.text,
    hashed_text: manifest.hashed_text,
    incoming_delta: manifest.incoming_delta,
  }];
  let (revs, last) = fork
    .append_revisions_given(store, Log::Manifest, &[row], (previous, &given), known_next)
    .map_err(Unindexed::from)?;
  Ok(
    revs
      .first()
      .copied()
      .zip(last)
      .map(|(rev, (bytes, block, stored_bytes))| KeptOne {
        rev,
        bytes,
        block,
        stored_bytes,
      }),
  )
}

/// Appends one file revision whose split and BLAKE3 identities were computed on a worker shard.
fn keep_precomputed_file(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  log: Log<'_>,
  arrived: &Arrived,
  file: PrecomputedFile<'_>,
  (known_next, puts): (Option<u32>, &mut Puts),
) -> Result<Option<KeptOne>, Unindexed> {
  let block = file
    .hashed_block
    .map(|hashed| puts.put_prehashed(store, hashed))
    .transpose()?;
  let bytes = puts.put_prehashed(store, file.hashed_bytes)?;
  let row = NewRevision {
    node: arrived.node,
    p1: file.p1,
    p2: file.p2,
    link: arrived.link,
    flags: 0,
    len: to_u64(file.text_len),
    bytes,
    block,
  };
  let (revs, last) = fork
    .append_revisions_given(store, log, &[row], (None, &[]), known_next)
    .map_err(Unindexed::from)?;
  Ok(
    revs
      .first()
      .copied()
      .zip(last)
      .map(|(rev, (bytes, block, stored_bytes))| KeptOne {
        rev,
        bytes,
        block,
        stored_bytes,
      }),
  )
}

/// Appends the changelog's, the manifest log's and each file log's new revisions to `fork`.
fn append(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  verified: &Verified,
  puts: &mut Puts,
  admission: &mut Admission,
) -> Result<(), Unindexed> {
  let _ = changesets(fork, store, &verified.changesets, puts, admission)?;
  let manifests = revisions(
    store,
    (&verified.manifests, None, None),
    puts,
    admission,
    false,
  )?;
  let given: Vec<(Node, &[u8])> = verified
    .manifests
    .iter()
    .map(|revision| (revision.node, revision.text.as_slice()))
    .collect();
  fork.append_revisions_after(store, Log::Manifest, &manifests, (None, &given))?;
  for (path, arrived) in &verified.files {
    let group = revisions(store, (arrived, None, None), puts, admission, true)?;
    fork.append_revisions(store, Log::File(path), &group)?;
  }
  Ok(())
}

/// What the changelog's row keeps of one changeset's text: its manifest's node, its branch and whether it closes it.
type ChangesetFields = (Node, Vec<u8>, bool);

/// The changelog's group appended: each text kept, its manifest, branch and close read as 7.2 reads them.
fn changesets(
  fork: &mut HgIndex,
  store: &mut ContentStore,
  arrived: &[Arrived],
  puts: &mut Puts,
  admission: &mut Admission,
) -> Result<Option<KeptOne>, Unindexed> {
  admission.charge_items::<(ChangesetFields, ContentId)>(arrived.len())?;
  let mut fields: Vec<(ChangesetFields, ContentId)> = Vec::with_capacity(arrived.len());
  for changeset in arrived {
    let fault = |fault| Unindexed::Changeset {
      node: changeset.node,
      fault,
    };
    let read = changeset::decode(&changeset.text).map_err(fault)?;
    let manifest = read.manifest_node().map_err(fault)?;
    let (branch, closed) = crate::import::branch_of(&read, admission).map_err(fault)?;
    let text = puts.put(store, &changeset.text)?;
    fields.push(((manifest, branch, closed), text));
  }
  let group: Vec<NewChangeset<'_>> = arrived
    .iter()
    .zip(&fields)
    .map(
      |(changeset, ((manifest, branch, closed), text))| NewChangeset {
        node: changeset.node,
        p1: changeset.p1,
        p2: changeset.p2,
        flags: 0,
        len: to_u64(changeset.text.len()),
        text: *text,
        manifest: *manifest,
        closed: *closed,
        branch,
      },
    )
    .collect();
  let revs = fork.append_changesets(store, &group)?;
  let last = revs.last().copied().and_then(|rev| {
    let (_, bytes) = fields.last()?;
    let stored_bytes = to_u64(arrived.last()?.text.len());
    Some(KeptOne {
      rev,
      bytes: *bytes,
      block: None,
      stored_bytes,
    })
  });
  Ok(last)
}

/// A manifest log's or a file log's group, each text kept: a file revision's block apart from its bytes and its
/// parents in the order 7.2 stores them. `kept` names a file revision's bytes its caller kept already, streamed a
/// window at a time over its steps (A-767 C1, `super::intake`'s pending revision), for a group of one; held here as a
/// put's hold is, and given back with them.
fn revisions(
  store: &mut ContentStore,
  (arrived, kept, whole): (&[Arrived], Option<ContentId>, Option<u64>),
  puts: &mut Puts,
  admission: &mut Admission,
  files: bool,
) -> Result<Vec<NewRevision>, Unindexed> {
  admission.charge_items::<NewRevision>(arrived.len())?;
  let mut group = Vec::with_capacity(arrived.len());
  for revision in arrived {
    let (p1, p2, bytes, block) = if files {
      let split = filerev::split(&revision.text).map_err(|fault| Unindexed::FileRevision {
        node: revision.node,
        fault,
      })?;
      let (p1, p2) = split.parents_as_stored(revision.p1, revision.p2);
      let block = split
        .metadata
        .map(|block| puts.put(store, block))
        .transpose()?;
      let bytes = match kept {
        Some(kept) => {
          puts.0.push(kept);
          kept
        }
        None => puts.put(store, split.bytes)?,
      };
      (p1, p2, bytes, block)
    } else {
      /// Format: placeholder identity replaced by `HgIndex::kept_as` with either the encoded
      /// manifest delta or lazily stored whole manifest text.
      const PENDING_MANIFEST: ContentId = ContentId([0u8; 32]);
      (revision.p1, revision.p2, PENDING_MANIFEST, None)
    };
    group.push(NewRevision {
      node: revision.node,
      p1,
      p2,
      link: revision.link,
      flags: 0,
      // A file revision taken a window a step arrives as its framing alone, its whole length told apart.
      len: whole.unwrap_or_else(|| to_u64(revision.text.len())),
      bytes,
      block,
    });
  }
  Ok(group)
}

#[cfg(test)]
#[path = "commit_tests.rs"]
mod tests;
