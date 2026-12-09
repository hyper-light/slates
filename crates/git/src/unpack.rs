//! The pack reader (A-608; §4.17.2 "Pieces (git)", piece 3, and "A push", item 3): a pack read as its bytes arrive,
//! each entry inflated to exactly the size its header names, each delta resolved against its base through the applier,
//! every object named, and the trailer checked.
//!
//! **Sources** (read 2026-11-19, git v2.50.1). The document \[B\]: `gitformat-pack.adoc`, a pack's header, entries and
//! trailer (lines 35-68) and its deltas (95-175). The code \[C\], which git's receive-pack runs on every push and which
//! is followed where the document leaves room: `builtin/index-pack.c`,
//! - `parse_pack_header`, the header;
//! - `unpack_entry_data` (476-518), each entry inflated into a buffer of exactly its size, refused unless the stream
//!   ends there ("inflate returned %d");
//! - `parse_pack_objects`, every byte before the trailer hashed and the trailer compared ("pack is corrupted (SHA1
//!   mismatch)"), and "premature end of pack file";
//! - `resolve_deltas` with `find_ofs_delta_children` and `find_ref_delta_children`, a delta resolved once its base is,
//!   its children found in tables sorted by their base's offset and by their base's name;
//! - `conclude_pack`, a delta never resolved refused ("pack has %d unresolved deltas").
//!
//! The pack's header and trailer are A-591's ([`pack::read_header`], [`pack::Refusal`]); each entry's header and each
//! delta are A-582 part 3's ([`entry::read`], [`delta::apply`]); each name is A-600's ([`name_of`](crate::object_name::name_of)). The inflater is
//! flate2 over zlib-rs, the workspace's one deflate engine (A-607).
//!
//! **What it does.** [`Reader::read`] takes the bytes a stream has delivered, in any cuts, and reads as far as they go:
//! the pack's header, then each entry's header, then its data inflated as it arrives, then the trailer, which must be
//! the checksum of every byte before it. An object stored whole is named as soon as its data ends. A delta is applied
//! as soon as its base is resolved: an offset delta's base always lies before it; a reference delta's base is placed by
//! the caller's index ([`Locate`], which A-591's [`Idx`] answers) or found among the pack's own objects by name. A
//! delta whose base is not yet resolved waits. [`Reader::finish`] resolves the waiting deltas, each once its base is,
//! in tables sorted by their base's entry and by their base's name, with an explicit stack in place of recursion, and
//! answers every object in pack order; [`Reader::finish_with`] reads a thin pack, taking the bases it names from
//! outside it ([`Outside`], the receiver's repository, A-620). [`read_whole`] reads a pack held whole; [`check_index`]
//! holds an index to the objects read from its pack, each id at its object's offset, which A-591 left to this piece.
//!
//! **Hostile input (§4.9).** Every byte is untrusted, and every refusal is a typed variant naming where it stopped:
//! - a stream that is no zlib stream, or whose data or Adler-32 is wrong (`Inflate`); one that inflates past its
//!   header's size (`LongerThanSize`) or ends short of it (`ShorterThanSize`); and one that has not ended when the
//!   bytes do (`Truncated`), as git refuses each;
//! - a base offset that names no entry's first byte (`BaseNotAnEntry`); a reference delta's base found nowhere
//!   (`DeltaBaseMissing`); a base the index placed at an object of another name (`BaseMisplaced`); a chain of deltas
//!   whose bases lead back to itself, which only an index can make, an offset delta's base always lying before it
//!   (`Cycle`);
//! - the pack's header and trailer as A-591 refuses them, an entry's header as A-582 refuses it, a delta as the applier
//!   refuses it, and an object whose content carries a SHA-1 collision attack (A-600).
//!
//! **Bounds, none of them a literal.** The input bounds what is read; the caller's [`Admission`] bounds what is built,
//! each size charged before it is allocated: a record for each object the header counts, each entry's inflated size
//! (charged when its header is whole), each delta's target (charged by the applier), and the tables of waiting deltas
//! and of the answer. So a chain's depth is bounded by the admission, never by a number: each delta in a chain is a
//! target charged. Memory is reserved with `try_reserve_exact`, so no allocation can panic. The inflater's own state is
//! one fixed size for a reader, zlib's documented window and state, not scaled by the input, and is not charged.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};

use flate2::{Decompress, FlushDecompress, Status};

use crate::away::WaitOnce;
use crate::delta;
use crate::entry::{self, PACK_HEADER_LEN, Representation};
use crate::object_name::{CollisionAttack, Hasher, Kind, ObjectFormat, ObjectId};
use crate::pack::{self, idx::Idx};
use crate::{Admission, Hold, PastAdmission, to_u64};

/// Where the object named `id` begins in the pack being read: what an index answers, such as A-591's [`Idx`].
pub trait Locate {
  /// The offset of the entry that holds the object named `id`, if this index knows it.
  fn offset_of(&self, id: &ObjectId) -> Option<u64>;
}

impl Locate for Idx<'_> {
  fn offset_of(&self, id: &ObjectId) -> Option<u64> {
    Idx::offset_of(self, id)
  }
}

/// No index: a reference delta's base is found among the objects the pack itself names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoIndex;

impl Locate for NoIndex {
  fn offset_of(&self, _id: &ObjectId) -> Option<u64> {
    None
  }
}

/// Objects outside the pack that a thin pack's reference deltas may name: what the receiver's repository holds
/// (§4.17.2 "A push", item 3: a delta resolved "against a base in the repository's index"; A-620).
pub trait Outside {
  /// The object named `id`, its type and content, if it is held outside the pack.
  fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])>;

  /// The let-go, by the content store's number for it (`ContentStore::away_number`), of the window the last object
  /// asked was not read from, to be brought back before it is asked again (A-864's push readers; main 01a20182's ruling
  /// of 2026-11-22; [`crate::away`]): the resolution stops there and is taken again on its next turn. None by default,
  /// for an outside that lets nothing go.
  fn away(&self) -> Option<u64> {
    None
  }
}

/// Nothing outside the pack: every base must be one of its own objects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoObjects;

impl Outside for NoObjects {
  fn object(&self, _id: &ObjectId) -> Option<(Kind, &[u8])> {
    None
  }
}

/// A delta's place in its chain, as `git verify-pack -v` lists it: the object it was applied to, and how many deltas
/// deep it lies (1 for a delta against an object stored whole).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
  /// The name of the object the delta was applied to.
  pub base: ObjectId,
  /// The deltas between the object and one stored whole, itself included.
  pub depth: u64,
}

/// An object read from a pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
  /// Where its entry begins in the pack.
  pub offset: u64,
  /// The bytes its entry takes in the pack: its header and its compressed data.
  pub stored: u64,
  /// Its type; a delta's is its base's.
  pub kind: Kind,
  /// Its name.
  pub id: ObjectId,
  /// Its content.
  pub content: Vec<u8>,
  /// For an object stored as a delta, its place in its chain.
  pub chain: Option<Chain>,
}

/// An object as the reader hands it to its keeper ([`Keep::keep`]): [`Object`]'s fields, its content borrowed from the
/// reader's buffer, which the reader reuses for the next entry (main 01a20182's ruling of 2026-11-28 01:23: one buffer
/// an object was 2.3 GB made and freed for git/git v2.0.0's push). A keeper that keeps the bytes copies them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectRef<'b> {
  /// Where its entry begins in the pack.
  pub offset: u64,
  /// The bytes its entry takes in the pack: its header and its compressed data.
  pub stored: u64,
  /// IEEE CRC32 of the raw entry bytes (`[offset, offset + stored)`).
  pub crc: u32,
  /// Its type; a delta's is its base's.
  pub kind: Kind,
  /// Its name.
  pub id: ObjectId,
  /// Its content.
  pub content: &'b [u8],
  /// For an object stored as a delta, its place in its chain.
  pub chain: Option<Chain>,
}

impl ObjectRef<'_> {
  /// The object, its content copied.
  pub fn to_object(&self) -> Object {
    Object {
      offset: self.offset,
      stored: self.stored,
      kind: self.kind,
      id: self.id,
      content: self.content.to_vec(),
      chain: self.chain,
    }
  }
}

/// The objects a keeper queues for its owner to admit once the reader's call returns (a push's intake, a replay's site:
/// the call reads read only, the admission needs the shard's state), each with the hold its bytes took, their bytes
/// copied into one buffer the owner reuses call after call (main 01a20182's ruling of 2026-11-28 01:23: an object a
/// buffer was 2.3 GB made and freed for git/git v2.0.0's push). The buffer's room is at most one call's objects, which
/// their holds charge while they are queued.
#[derive(Debug, Default)]
pub struct Queued {
  /// Each queued object by its position in pack order: its record and its hold.
  objects: BTreeMap<usize, (QueuedObject, Hold)>,
  /// Every queued object's bytes, end to end.
  bytes: Vec<u8>,
}

/// A queued object's record ([`Queued`]): [`ObjectRef`]'s fields, its content where it lies in the queue's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueuedObject {
  offset: u64,
  stored: u64,
  crc: u32,
  kind: Kind,
  id: ObjectId,
  chain: Option<Chain>,
  at: usize,
  len: usize,
}

impl QueuedObject {
  /// The object, its content read from `bytes`, the queue's ([`Queued::into_parts`]).
  pub fn object<'b>(&self, bytes: &'b [u8]) -> ObjectRef<'b> {
    let end = self.at.saturating_add(self.len);
    ObjectRef {
      offset: self.offset,
      stored: self.stored,
      crc: self.crc,
      kind: self.kind,
      id: self.id,
      content: bytes.get(self.at..end).unwrap_or_default(),
      chain: self.chain,
    }
  }
}

impl Queued {
  /// An empty queue over `bytes`, a buffer its owner kept from the last call, emptied: its room reused.
  pub fn reusing(mut bytes: Vec<u8>) -> Queued {
    bytes.clear();
    Queued {
      objects: BTreeMap::new(),
      bytes,
    }
  }

  /// Queues `object`, the pack's at position `at`, with `hold`: its bytes copied in. Refused where the system will not
  /// give the room, the hold handed back for its owner to release.
  pub fn keep(
    &mut self,
    at: usize,
    object: ObjectRef<'_>,
    hold: Hold,
  ) -> Result<(), (Refusal, Hold)> {
    if self.bytes.try_reserve(object.content.len()).is_err() {
      let refused = Refusal::AllocationRefused {
        bytes: to_u64(object.content.len()),
      };
      return Err((refused, hold));
    }
    let start = self.bytes.len();
    self.bytes.extend_from_slice(object.content);
    let queued = QueuedObject {
      offset: object.offset,
      stored: object.stored,
      crc: object.crc,
      kind: object.kind,
      id: object.id,
      chain: object.chain,
      at: start,
      len: object.content.len(),
    };
    self.objects.insert(at, (queued, hold));
    Ok(())
  }

  /// The content of the object queued at position `at`, named `id`; none where none is.
  pub fn content(&self, at: usize, id: &ObjectId) -> Option<&[u8]> {
    let (queued, _) = self.objects.get(&at)?;
    (queued.id == *id).then(|| queued.object(&self.bytes).content)
  }

  /// The objects queued in pack order with their holds, and the buffer their bytes lie in, for the owner to admit and
  /// keep for its next call.
  pub fn into_parts(self) -> (Vec<(QueuedObject, Hold)>, Vec<u8>) {
    (self.objects.into_values().collect(), self.bytes)
  }
}

/// A pack read whole: its objects in pack order, and its trailer, the checksum of every byte before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpacked {
  /// Its objects, in pack order.
  pub objects: Vec<Object>,
  /// Its trailer.
  pub checksum: ObjectId,
  /// Whether any `REF_DELTA` entry resolved against an external base outside the pack (thin pack).
  pub has_external_ref_deltas: bool,
}

/// Where a reader's objects go as each resolves, and where a delta's base is read back from (A-719 part 2; §4.17.1, a
/// push's working set bounded whatever its size). The reader hands its keeper every object it resolves, with the hold
/// on its admission that its bytes took; then it holds only what names the object. A keeper that stores an object
/// elsewhere gives its hold back, so the reader's working set is an entry being read, a delta, its base and its
/// target, and the deltas still waiting for their bases; one that keeps the bytes itself keeps the hold ([`Held`]).
pub trait Keep: Contents {
  /// Keeps `object`, the pack's object at position `at` in pack order, its bytes held on `admission` by `hold`. Objects
  /// come as they resolve: a delta waiting for its base comes after objects later in the pack.
  fn keep(
    &mut self,
    at: usize,
    object: ObjectRef<'_>,
    hold: Hold,
    admission: &mut Admission,
  ) -> Result<(), Refusal>;

  /// The reader is done with what `hold` held of `admission` (a delta applied, its bytes dropped): given back where
  /// the keeper bounds the reader's working set, kept charged where it charges the pack whole.
  fn release(&mut self, hold: Hold, admission: &mut Admission);
}

/// Pre-parsed connectivity metadata for a pushed commit or tag, allowing [`crate::receive`]
/// connectivity checks to avoid re-inflating and re-parsing objects already parsed at intake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushedMeta<'a> {
  /// A valid pushed commit's tree and parent commits.
  Commit {
    /// Root tree object id.
    tree: ObjectId,
    /// Parent commit object ids in header order.
    parents: &'a [ObjectId],
  },
  /// A valid pushed annotated tag's target object id and declared target [`Kind`].
  Tag {
    /// Tagged object id.
    target: ObjectId,
    /// Expected target kind from the tag's `type` header.
    kind: Kind,
  },
}

/// Where a pack's objects are read back from once kept: a delta's base as the reader resolves the delta, and each
/// object as a push's checks and verdicts read it (A-719 part 3).
pub trait Contents {
  /// The content of the object kept at position `at` in pack order, named `id`; `None` when none is kept there.
  fn content(&self, at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>>;

  /// The let-go, by the content store's number for it (`ContentStore::away_number`), of the window the last
  /// [`Contents::content`] to answer none met (goal 93 item 2b, held on the node's store, its owner to bring it back:
  /// [`crate::away`]); none where it met none, as keepers in memory never do.
  fn content_away(&self) -> Option<u64> {
    None
  }

  /// Pre-parsed connectivity metadata for pushed commit/tag `id` at pack position `at`, avoiding
  /// re-inflation and re-parsing during connectivity checks; defaults to `None` so callers without
  /// pre-parsed metadata fall back to [`Contents::content`].
  fn pushed_meta(&self, _at: usize, _id: &ObjectId) -> Option<PushedMeta<'_>> {
    None
  }
}

/// A keeper that holds every object's bytes itself, each charged for as long as the reader's admission lasts: the pack
/// read whole into memory ([`Reader::read`], [`Reader::finish`], [`read_whole`]).
#[derive(Debug, Default)]
pub struct Held {
  /// The objects kept, by position in pack order.
  objects: Vec<Option<Object>>,
}

impl Held {
  /// The object kept at position `at`, taken out.
  fn take(&mut self, at: usize) -> Option<Object> {
    self.objects.get_mut(at).and_then(Option::take)
  }
}

impl Keep for Held {
  fn keep(
    &mut self,
    at: usize,
    object: ObjectRef<'_>,
    _hold: Hold,
    _admission: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.objects.len() <= at {
      let more = at.saturating_add(1).saturating_sub(self.objects.len());
      self
        .objects
        .try_reserve(more)
        .map_err(|_| Refusal::AllocationRefused {
          bytes: to_u64(core::mem::size_of::<Option<Object>>()).saturating_mul(to_u64(more)),
        })?;
      self.objects.resize_with(at.saturating_add(1), || None);
    }
    // The whole pack held in memory: each object's bytes copied out of the reader's buffer, as this keeper keeps them.
    if let Some(slot) = self.objects.get_mut(at) {
      *slot = Some(object.to_object());
    }
    Ok(())
  }

  fn release(&mut self, _hold: Hold, _admission: &mut Admission) {}
}

impl Contents for Held {
  fn content(&self, at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>> {
    self
      .objects
      .get(at)
      .and_then(Option::as_ref)
      .filter(|object| object.id == *id)
      .map(|object| Cow::Borrowed(object.content.as_slice()))
  }
}

/// A keeper over a thin pack's outside bases: the reader's own keeper beside the objects `outside` holds, as
/// [`Reader::finish_with`] takes them apart.
struct Beside<'k, O: ?Sized> {
  /// The objects outside the pack.
  outside: &'k O,
  /// The keeper.
  held: &'k mut Held,
}

impl<O: Outside + ?Sized> Outside for Beside<'_, O> {
  fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])> {
    self.outside.object(id)
  }

  fn away(&self) -> Option<u64> {
    self.outside.away()
  }
}

impl<O: Outside + ?Sized> Contents for Beside<'_, O> {
  fn content(&self, at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>> {
    self.held.content(at, id)
  }
}

impl<O: Outside + ?Sized> Keep for Beside<'_, O> {
  fn keep(
    &mut self,
    at: usize,
    object: ObjectRef<'_>,
    hold: Hold,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    self.held.keep(at, object, hold, admission)
  }

  fn release(&mut self, hold: Hold, admission: &mut Admission) {
    self.held.release(hold, admission);
  }
}

impl Unpacked {
  /// The pack's objects as a reader that keeps them elsewhere answers them ([`Kept`]), each kept in a [`Held`] at its
  /// position: what a push's checks take ([`crate::receive::check`]).
  pub fn into_kept(self) -> (Kept, Held) {
    let objects = self
      .objects
      .iter()
      .map(|object| Placed {
        offset: object.offset,
        stored: object.stored,
        kind: object.kind,
        id: object.id,
        chain: object.chain,
      })
      .collect();
    let held = Held {
      objects: self.objects.into_iter().map(Some).collect(),
    };
    (
      Kept {
        objects,
        checksum: self.checksum,
        has_external_ref_deltas: self.has_external_ref_deltas,
      },
      held,
    )
  }
}

/// An object a pack brought, as a reader that kept its bytes elsewhere names it ([`Reader::finish_into`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
  /// Where its entry begins in the pack.
  pub offset: u64,
  /// The bytes its entry takes in the pack.
  pub stored: u64,
  /// Its type.
  pub kind: Kind,
  /// Its name.
  pub id: ObjectId,
  /// For an object stored as a delta, its place in its chain.
  pub chain: Option<Chain>,
}

/// A pack read with its objects kept elsewhere: each object's place, in pack order, and its trailer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
  /// Its objects, in pack order.
  pub objects: Vec<Placed>,
  /// Its trailer.
  pub checksum: ObjectId,
  /// Whether any `REF_DELTA` entry resolved against an external base outside the pack (thin pack).
  pub has_external_ref_deltas: bool,
}

/// Why bytes are not a pack, or not one this reader could resolve within its admission. Each names where it stopped,
/// as an offset into the pack: an entry's refusal names where the entry begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
  /// The pack's header or trailer, as A-591 refuses them: a signature or a version git does not read, a trailer that is
  /// not the checksum of the bytes before it, or bytes that carry a collision attack.
  Pack(pack::Refusal),
  /// An entry's header, as A-582 part 3 refuses it, its size past the admission included.
  Entry(entry::Refusal),
  /// An entry's data is no zlib stream the inflater accepts: a bad header, bad data, a wrong Adler-32 or a preset
  /// dictionary (git's "inflate returned %d").
  Inflate {
    /// Where the entry begins.
    at: u64,
  },
  /// An entry's data inflates past the size its header names.
  LongerThanSize {
    /// Where the entry begins.
    at: u64,
    /// The size its header names.
    size: u64,
  },
  /// An entry's stream ends before the size its header names.
  ShorterThanSize {
    /// Where the entry begins.
    at: u64,
    /// The size its header names.
    size: u64,
    /// The bytes it inflated to.
    inflated: u64,
  },
  /// The bytes ended inside the pack: in its header, an entry, a stream not yet ended, or its trailer (git's "premature
  /// end of pack file").
  Truncated {
    /// The bytes read.
    at: u64,
  },
  /// Bytes followed the trailer of a pack given whole (git's "pack has junk at the end").
  TrailingBytes {
    /// Where the trailer ended.
    at: u64,
  },
  /// A delta's base offset, its own or the one an index gave, names no entry's first byte.
  BaseNotAnEntry {
    /// Where the delta begins.
    at: u64,
    /// The offset named.
    base: u64,
  },
  /// A reference delta's base is neither among the pack's objects nor placed by the index (git's "pack has %d
  /// unresolved deltas").
  DeltaBaseMissing {
    /// Where the delta begins.
    at: u64,
    /// The base's name.
    base: ObjectId,
  },
  /// The index placed a reference delta's base at an object of another name.
  BaseMisplaced {
    /// Where the delta begins.
    at: u64,
    /// The base's name, as the delta gives it.
    base: ObjectId,
    /// The name of the object the index placed it at.
    found: ObjectId,
  },
  /// A chain of deltas whose bases lead back to itself.
  Cycle {
    /// Where the first delta of the chain, in pack order, begins.
    at: u64,
  },
  /// The applier refused a delta against its base, its target's admission included.
  Delta {
    /// Where the delta begins.
    at: u64,
    /// The applier's refusal.
    refusal: delta::Refusal,
  },
  /// An object's content carries a known SHA-1 collision attack's disturbance (A-600).
  Collision {
    /// Where the object's entry begins.
    at: u64,
    /// The attack, named by its plain SHA-1.
    attack: CollisionAttack,
  },
  /// A deferred-naming entry could not be settled in pack order (it was not awaiting a name, or
  /// its in-pack delta base had not yet settled).
  UnsettledEntry {
    /// Where the entry begins in the pack (`0` when the entry index is out of range).
    at: u64,
  },
  /// The records of the objects the header counts, or a table of waiting deltas, or the answer, would take more than
  /// the admission had left.
  PastAdmission(PastAdmission),
  /// The system refused memory the admission held.
  AllocationRefused {
    /// The bytes asked for.
    bytes: u64,
  },
}

impl Refusal {
  /// Returns the pack byte offset where this refusal originated, if intrinsic to the variant.
  /// Trailer checksum failures return `None` so callers place them at pack end (strictly after
  /// every entry offset) when selecting deterministic minimum-offset refusal precedence.
  pub fn pack_offset(&self) -> Option<u64> {
    match self {
      Self::Pack(pack::Refusal::Signature { .. } | pack::Refusal::Version { .. }) => Some(0),
      Self::Pack(
        pack::Refusal::Truncated { .. } | pack::Refusal::Checksum | pack::Refusal::Collision(_),
      ) => None,
      Self::Entry(
        entry::Refusal::Type { at, .. }
        | entry::Refusal::SizeTooLong { at }
        | entry::Refusal::OffsetTooLong { at }
        | entry::Refusal::BaseNotBefore { at }
        | entry::Refusal::BaseBeforePack { at, .. },
      ) => Some(*at),
      Self::Entry(entry::Refusal::PastAdmission(_))
      | Self::PastAdmission(_)
      | Self::AllocationRefused { .. } => None,
      Self::Inflate { at }
      | Self::LongerThanSize { at, .. }
      | Self::ShorterThanSize { at, .. }
      | Self::Truncated { at }
      | Self::TrailingBytes { at }
      | Self::BaseNotAnEntry { at, .. }
      | Self::DeltaBaseMissing { at, .. }
      | Self::BaseMisplaced { at, .. }
      | Self::Cycle { at }
      | Self::Delta { at, .. }
      | Self::Collision { at, .. }
      | Self::UnsettledEntry { at } => Some(*at),
    }
  }
}

/// Deterministic minimum-offset refusal merge: selects the refusal at the strictly earlier pack
/// byte offset (breaking ties in favor of `existing`), matching serial `unpack.rs` precedence when
/// parallel workers detect multiple faults out of order.
pub fn pick_earlier_refusal(
  existing: Option<(u64, Refusal)>,
  candidate: (u64, Refusal),
) -> (u64, Refusal) {
  match existing {
    Some(prev) if prev.0 <= candidate.0 => prev,
    _ => candidate,
  }
}

/// Why an index does not index the objects read from its pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexMismatch {
  /// The index is of another pack: its copy of the trailer differs.
  Checksum {
    /// The index's copy.
    index: ObjectId,
    /// The pack's trailer.
    pack: ObjectId,
  },
  /// The index names another number of objects.
  Count {
    /// The index's count.
    index: u64,
    /// The objects read.
    pack: u64,
  },
  /// An object of the pack the index does not place at its entry.
  Offset {
    /// The object's name.
    id: ObjectId,
    /// Where its entry begins.
    pack: u64,
    /// Where the index places it, if anywhere.
    index: Option<u64>,
  },
}

/// What comes next in the pack.
enum Stage {
  /// The pack's header.
  PackHeader,
  /// An entry's header.
  EntryHeader,
  /// An entry's data, being inflated.
  Data(Data),
  /// The trailer.
  Trailer,
  /// Nothing: the trailer has been read and holds.
  Done(ObjectId),
}

/// An entry whose header is whole and whose data is being inflated.
struct Data {
  /// Its header.
  header: entry::Header,
  /// Where it begins.
  began: u64,
  /// Room for exactly its size, inflated directly into spare capacity (zero pre-fill).
  content: Vec<u8>,
  /// Target uncompressed length in bytes.
  size: usize,
  /// What its size holds of the admission.
  hold: Hold,
  /// Streaming IEEE CRC32 over the raw entry bytes (header + compressed stream).
  crc: crc32fast::Hasher,
}

/// An entry read.
struct Record {
  /// Where it begins.
  offset: u64,
  /// The bytes it takes.
  stored: u64,
  /// IEEE CRC32 of the raw entry bytes (`[offset, offset + stored)`).
  crc: u32,
  /// Its object, or its delta waiting for its base.
  state: State,
}

/// An entry's object, awaiting parallel naming or delta DFS, or its delta waiting for its base.
enum State {
  /// The object, named.
  Resolved(Resolved),
  /// Unpacked (`Whole` or `OfsDelta`) with its type, chain depth, and optional base entry known,
  /// awaiting parallel worker naming (`sha1_checked` / SHA-256) before settling to [`State::Resolved`].
  PendingName(PendingName),
  /// Extracted into an in-flight parallel [`DeltaTreeTask`] awaiting worker DFS completion and
  /// settlement via [`Reader::settle_delta_node`].
  PendingDelta,
  /// A delta whose base is not yet resolved.
  Waiting(Waiting),
}

/// How a [`PendingName`] entry relates to its delta base (if any), used by [`Reader::settle_named`]
/// once its worker-computed [`ObjectId`] arrives.
#[derive(Clone, Copy)]
enum PendingBase {
  /// Stored whole (not a delta).
  Whole,
  /// Delta against an earlier entry in this pack; its base id is read from `entries[entry]` on settle.
  Entry(usize),
  /// Thin-pack delta against a repository object outside this pack whose id is already known.
  Outside(ObjectId),
}

/// Metadata kept on a [`Record`] while its content is being named on a worker shard.
#[derive(Clone, Copy)]
struct PendingName {
  /// Its object type.
  kind: Kind,
  /// Where its delta base lives, if it is a delta.
  base: PendingBase,
  /// Delta chain depth (`0` for whole).
  depth: u64,
}

/// Outcome of one deferred waiting-delta resolution turn ([`Reader::resolve_turn_deferred`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredResolve {
  /// Produced unverified objects in `batch` (or hit target/quantum) ready for multi-shard
  /// verification and settling via [`Reader::settle_named`]; more ready work remains so the caller
  /// may overlap verification of the previous batch with delta application of the next.
  Batch,
  /// Cannot advance further until in-flight [`State::PendingName`] entries settle (e.g., a child
  /// delta awaits an in-flight base or all in-pack deltas finished before probing outside bases).
  NeedSettle,
  /// Paused because a base object lies in a let-go pack window; caller must settle any objects
  /// already placed in `batch` and bring back the window before calling again.
  Away,
  /// Resolution met an unpack refusal while earlier [`State::PendingName`] entries are still in
  /// flight: caller must settle any in-flight batch first (so earlier pack-order collision errors
  /// take precedence) and then finish resolving with this refusal if no earlier error occurred.
  Failed(Refusal),
  /// Every waiting delta is resolved and settled; caller may finish the pack.
  Done,
}

/// Outcome of one pending-delta unit inside [`Reader::resolve_turn_deferred`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeferredUnit {
  /// Resolved or skipped; keep advancing the current turn.
  Continue,
  /// Base is `PendingName` with an index `expected` id check; settle the current batch first.
  NeedSettle,
  /// Base lies in a let-go pack window; pause and let the caller bring it back.
  Away,
}

/// One unpacked entry (`Whole`, `OfsDelta`, or resolved `RefDelta`) ready for stateless parallel
/// naming, `fsck`, BLAKE3 hashing, and commit/tag parsing on any shard before settling into
/// [`Reader`] in pack order.
#[derive(Debug)]
pub struct Unverified {
  /// Pack order position (`at`) in [`Reader::entries`].
  pub at: usize,
  /// Entry byte offset in the pack.
  pub offset: u64,
  /// Stored byte length in the pack.
  pub stored: u64,
  /// IEEE CRC32 of the raw entry bytes (`[offset, offset + stored)`).
  pub crc: u32,
  /// Object kind.
  pub kind: Kind,
  /// Delta chain depth (`0` for whole).
  pub depth: u64,
  /// Uncompressed object bytes.
  pub content: Vec<u8>,
  /// Admission hold covering `content`.
  pub hold: Hold,
}

/// Derived: Knuth's 64-bit golden-ratio multiplier (odd, invertible mod 2^64) for fast keyed
/// hashing of pack entry indices (`usize`) without SipHash on the deferred `OFS_DELTA` lookup path.
const ENTRY_HASH_MIX: u64 = 0x9e37_79b9_7f4a_7c15;

/// Shape: byte footprint of one `InFlightSlot::index` entry (`(usize, (usize, usize))`).
const SHADOW_INDEX_ENTRY_BYTES: usize = core::mem::size_of::<(usize, (usize, usize))>();

/// Derived byte footprint of `count` shadow index entries (`count * SHADOW_INDEX_ENTRY_BYTES`).
fn shadow_index_bytes(count: usize) -> u64 {
  to_u64(count).saturating_mul(to_u64(SHADOW_INDEX_ENTRY_BYTES))
}

/// Per-map seeded zero-SipHash hasher for pack entry indices (`usize`).
struct EntryIndexHasher {
  state: u64,
  seed: u64,
}

impl std::hash::Hasher for EntryIndexHasher {
  #[inline]
  fn write(&mut self, bytes: &[u8]) {
    let word = bytes
      .first_chunk::<{ core::mem::size_of::<u64>() }>()
      .map_or(0_u64, |head| u64::from_le_bytes(*head));
    self.state = (self.state ^ word).wrapping_mul(ENTRY_HASH_MIX);
  }

  #[inline]
  fn write_usize(&mut self, value: usize) {
    self.state = (self.state ^ to_u64(value)).wrapping_mul(ENTRY_HASH_MIX);
  }

  #[inline]
  fn finish(&self) -> u64 {
    let wide = u128::from(self.state ^ self.seed).wrapping_mul(u128::from(ENTRY_HASH_MIX));
    let lo = u64::try_from(wide & u128::from(u64::MAX)).unwrap_or(0);
    let hi = u64::try_from(wide >> u64::BITS).unwrap_or(0);
    lo ^ hi
  }
}

/// Per-map randomly seeded [`std::hash::BuildHasher`] for [`EntryIndexHasher`].
#[derive(Clone, Copy, Debug)]
struct EntryIndexBuildHasher {
  seed: u64,
}

impl EntryIndexBuildHasher {
  /// Creates a build hasher with a fresh per-map random seed derived from
  /// [`std::collections::hash_map::RandomState`].
  fn new() -> Self {
    let seed =
      std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), 0_u64);
    Self { seed }
  }
}

impl Default for EntryIndexBuildHasher {
  fn default() -> Self {
    Self::new()
  }
}

impl std::hash::BuildHasher for EntryIndexBuildHasher {
  type Hasher = EntryIndexHasher;

  #[inline]
  fn build_hasher(&self) -> EntryIndexHasher {
    EntryIndexHasher {
      state: self.seed,
      seed: self.seed,
    }
  }
}

/// Retained flat shadow copy of one in-flight remote verification batch so subsequent `OFS_DELTA`
/// entries resolve inline on the owner shard while the batch verifies on remote shards, recycled
/// upon FIFO settlement and dropped before sealing.
#[derive(Debug, Default)]
struct InFlightSlot {
  /// Contiguous object payloads for this in-flight batch.
  bytes: Vec<u8>,
  /// Maps pack entry index (`at`) -> `(start, len)` within `bytes`.
  index: HashMap<usize, (usize, usize), EntryIndexBuildHasher>,
  /// Admission hold covering `bytes.len() + shadow_index_bytes(index.len())` while active.
  hold: Option<Hold>,
}

impl InFlightSlot {
  /// Empties payload and index entries while preserving capacity for zero-fault reuse.
  fn clear(&mut self) {
    self.bytes.clear();
    self.index.clear();
  }

  /// Total allocated capacity footprint of this slot across both payload buffer and index table.
  fn capacity_bytes(&self) -> u64 {
    to_u64(self.bytes.capacity()).saturating_add(shadow_index_bytes(self.index.capacity()))
  }

  /// Fills `self` from `entries` within `(count, byte_cap)`, returning `false` on overrun.
  fn fill<'a, I>(&mut self, entries: I, count: usize, byte_cap: usize) -> bool
  where
    I: IntoIterator<Item = (usize, &'a [u8])>,
  {
    for (at, content) in entries {
      if self.index.len() >= count || self.bytes.len().saturating_add(content.len()) > byte_cap {
        return false;
      }
      let start = self.bytes.len();
      self.bytes.extend_from_slice(content);
      self.index.insert(at, (start, content.len()));
    }
    true
  }

  /// Borrows the retained payload for pack position `at`, if present in this slot.
  fn content(&self, at: usize) -> Option<&[u8]> {
    let &(start, len) = self.index.get(&at)?;
    self.bytes.get(start..start.saturating_add(len))
  }
}

/// Bounded batch of unpacked-but-unnamed objects accumulated across [`Reader::read_deferred`] calls
/// before scattering across shards for parallel verification, together with FIFO shadow slots for
/// currently in-flight remote batches so cross-batch `OFS_DELTA` chains resolve inline instead of
/// punting to post-body `State::Waiting`.
#[derive(Debug, Default)]
pub struct DeferredBatch {
  /// Unverified objects in exact pack order.
  objects: Vec<Unverified>,
  /// Maps pack entry index (`at`) -> index in `objects`, enabling O(1) `OFS_DELTA` base lookups
  /// within the same batch without copying into `Recent`.
  index: HashMap<usize, usize, EntryIndexBuildHasher>,
  /// Total uncompressed content bytes plus per-entry structural `size_of::<Unverified>()` held
  /// in `objects`.
  bytes: u64,
  /// FIFO shadow copies of currently in-flight remote verification batches, bounded by the
  /// caller's derived single-window pipeline budget and charged to [`Admission`].
  in_flight: VecDeque<InFlightSlot>,
  /// Recycled empty shadow slots reused across batches without repeated page faults.
  spare_slots: Vec<InFlightSlot>,
  /// Total live bytes (payload + `slot.index` footprint) currently retained across `in_flight` slots.
  in_flight_bytes: u64,
}

impl DeferredBatch {
  /// Derived byte footprint of a shadow slot holding `count` entries totaling `total_bytes` of
  /// uncompressed payloads (`total_bytes + count * size_of::<(usize, (usize, usize))>()`).
  pub fn shadow_footprint(count: usize, total_bytes: u64) -> u64 {
    total_bytes.saturating_add(shadow_index_bytes(count))
  }

  /// Total uncompressed content bytes plus per-entry structural `size_of::<Unverified>()`
  /// currently buffered in this batch.
  pub fn bytes(&self) -> u64 {
    self.bytes
  }

  /// Live bytes (payload + `slot.index` footprint) retained across currently in-flight shadow slots.
  pub fn in_flight_retained_bytes(&self) -> u64 {
    self.in_flight_bytes
  }

  /// Number of recycled spare shadow slots currently cached (test non-vacuity helper).
  #[cfg(test)]
  pub(crate) fn spare_slots_len(&self) -> usize {
    self.spare_slots.len()
  }

  /// Number of unverified objects buffered in this batch.
  pub fn len(&self) -> usize {
    self.objects.len()
  }

  /// Whether no objects are buffered.
  pub fn is_empty(&self) -> bool {
    self.objects.is_empty()
  }

  /// Pushes one unpacked entry into the batch, charging both payload bytes and its structural
  /// `size_of::<Unverified>()` footprint so 0-byte blobs still batch and yield cooperatively.
  pub fn push(&mut self, object: Unverified) {
    let pos = self.objects.len();
    let footprint =
      to_u64(object.content.len()).saturating_add(to_u64(core::mem::size_of::<Unverified>()));
    self.bytes = self.bytes.saturating_add(footprint);
    self.index.insert(object.at, pos);
    self.objects.push(object);
  }

  /// Borrows the content of an in-batch or currently in-flight entry at pack position `at`.
  fn content(&self, at: usize) -> Option<&[u8]> {
    if let Some(&pos) = self.index.get(&at) {
      return self.objects.get(pos).map(|obj| obj.content.as_slice());
    }
    for slot in self.in_flight.iter().rev() {
      if let Some(bytes) = slot.content(at) {
        return Some(bytes);
      }
    }
    None
  }

  /// Retains a flat shadow copy of `(at, content)` entries for a batch about to enter remote
  /// verification when its combined payload + `slot.index` footprint fits within both `budget` and
  /// `admission`, holding the exact footprint against `admission` until popped or cleared. Returns
  /// `true` if a FIFO shadow slot was pushed (to be popped via [`Self::pop_in_flight`]).
  pub fn retain_in_flight<'a, I>(
    &mut self,
    admission: &mut Admission,
    entries: I,
    count: usize,
    total_bytes: u64,
    budget: u64,
  ) -> bool
  where
    I: IntoIterator<Item = (usize, &'a [u8])>,
  {
    let needed = Self::shadow_footprint(count, total_bytes);
    if count == 0 || needed == 0 || self.in_flight_bytes.saturating_add(needed) > budget {
      return false;
    }
    let Ok(byte_cap) = usize::try_from(total_bytes) else {
      return false;
    };
    let Ok(hold) = admission.hold(needed) else {
      return false;
    };
    let mut slot = self.spare_slots.pop().unwrap_or_default();
    slot.clear();
    if slot.bytes.try_reserve(byte_cap).is_err()
      || slot.index.try_reserve(count).is_err()
      || !slot.fill(entries, count, byte_cap)
    {
      admission.release(hold);
      return false;
    }
    slot.hold = Some(hold);
    self.in_flight_bytes = self.in_flight_bytes.saturating_add(needed);
    self.in_flight.push_back(slot);
    true
  }

  /// Releases the oldest FIFO in-flight shadow slot and its [`Admission`] hold after its batch has
  /// settled into `Reader` and `Quarantine`, keeping at most `max_spare` empty buffers whose
  /// combined payload + `slot.index` capacity stays within `max_slot_bytes` for zero-fault reuse
  /// (dropping oversized payload or tiny-blob index buffers back to the OS).
  pub fn pop_in_flight(
    &mut self,
    admission: &mut Admission,
    max_spare: usize,
    max_slot_bytes: u64,
  ) {
    let Some(mut slot) = self.in_flight.pop_front() else {
      return;
    };
    if let Some(hold) = slot.hold.take() {
      self.in_flight_bytes = self.in_flight_bytes.saturating_sub(hold.bytes());
      admission.release(hold);
    }
    let cap_fits = slot.capacity_bytes() <= max_slot_bytes;
    slot.clear();
    if cap_fits && self.spare_slots.len() < max_spare {
      self.spare_slots.push(slot);
    }
  }

  /// Drops every active and recycled in-flight shadow buffer, releasing all shadow holds back to
  /// `admission` and all shadow memory back to the OS before sealing or on teardown.
  pub fn clear_in_flight(&mut self, admission: &mut Admission) {
    while let Some(mut slot) = self.in_flight.pop_front() {
      if let Some(hold) = slot.hold.take() {
        admission.release(hold);
      }
    }
    self.spare_slots = Vec::new();
    self.in_flight_bytes = 0;
  }

  /// Takes all buffered objects in exact pack order and resets the batch (leaving any active
  /// in-flight shadow slots intact until settled via [`Self::pop_in_flight`]).
  pub fn take(&mut self) -> Vec<Unverified> {
    self.index.clear();
    self.bytes = 0;
    core::mem::take(&mut self.objects)
  }

  /// Releases every buffered admission hold and drops all buffered and shadow objects (on refusal
  /// or teardown).
  pub fn release_all(&mut self, admission: &mut Admission) {
    for object in self.take() {
      admission.release(object.hold);
    }
    self.clear_in_flight(admission);
  }
}

/// An object resolved: named, its bytes gone to the keeper.
#[derive(Clone, Copy)]
struct Resolved {
  /// Its type.
  kind: Kind,
  /// Its name.
  id: ObjectId,
  /// For a delta, its place in its chain.
  chain: Option<Chain>,
}

/// An object just resolved, before its keeper takes it: its name, its bytes and their hold.
struct Made {
  /// Its name and place.
  named: Resolved,
  /// Its content.
  content: Vec<u8>,
  /// What its content holds of the admission.
  hold: Hold,
}

/// What an entry's end settles beside `T`, its record or its delta's state: the object made, for its keeper, and the
/// delta's buffer once applied, for the next entry.
type Settled<T> = (T, Option<Made>, Option<Vec<u8>>);

/// An object a delta is applied to: one of the pack's, or one outside it.
struct Source<'s> {
  /// Its type.
  kind: Kind,
  /// Its name.
  id: ObjectId,
  /// Its content.
  content: &'s [u8],
  /// The deltas it lies under: none for an object stored whole, or held outside the pack.
  depth: u64,
}

/// A delta waiting for its base.
struct Waiting {
  /// The delta, inflated.
  delta: Vec<u8>,
  /// What the delta holds of the admission.
  hold: Hold,
  /// Where its base is, as far as is known.
  base: Base,
  /// For a reference delta placed by an index, the base's name, which the object found there must have.
  expected: Option<ObjectId>,
}

/// Where a waiting delta's base is.
#[derive(Clone, Copy)]
enum Base {
  /// The entry at this position, already read.
  Entry(usize),
  /// The entry at this offset, which an index gave and which had not yet been read.
  Offset(u64),
  /// The object of this name, wherever the pack holds it.
  Id(ObjectId),
}

/// A waiting delta's base, as the table of waiting deltas sorts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
  /// The entry at this position.
  Entry(usize),
  /// The object of this name.
  Id(ObjectId),
}

/// A pack being read: the bytes so far, the objects resolved, and the deltas waiting.
pub struct Reader<'index, L: Locate + ?Sized = NoIndex> {
  /// The hash the pack's objects and trailer are in.
  format: ObjectFormat,
  /// Where reference deltas' bases are, by name.
  index: &'index L,
  /// The checksum of every byte read before the trailer.
  checksum: Hasher,
  /// The inflater, borrowed from the thread's reusable pool and reset for each entry.
  inflater: crate::store::deflaters::Inflater,
  /// The bytes of the pack read so far.
  at: u64,
  /// What comes next.
  stage: Stage,
  /// The first bytes of a field whose bytes have not all arrived: the pack's header, an entry's header, the trailer.
  partial: Vec<u8>,
  /// The objects the header counts that have not yet begun.
  remaining: u32,
  /// The objects the header counts, once its twelve bytes are in.
  objects: Option<u32>,
  /// Every entry read, in pack order.
  entries: Vec<Record>,
  /// Count of entries currently in [`State::PendingName`] awaiting [`Reader::settle_named`].
  pending_names: usize,
  /// The keeper of a pack read whole into memory ([`Reader::read`]).
  held: Held,
  /// The waiting deltas' resolution under way between turns ([`Reader::resolve_turn`]), once the pack is whole.
  resolving: Option<Resolving>,
  /// The buffer an entry's data is inflated into, reused entry after entry and grown only for a longer one; given up to
  /// a delta that waits for its base, whose bytes outlive the entry (main 01a20182's ruling of 2026-11-28 01:23).
  inflating: Vec<u8>,
  /// The buffer a delta's object is made into, reused likewise. While in use each holds its entry's bytes on the
  /// admission (the entry's hold); between entries it keeps at most the room of the pack's longest entry so far.
  making: Vec<u8>,
  /// The hasher every object is named with, made fresh in place for each ([`Hasher::name`]); in a cell, since naming is
  /// a look at what was read.
  naming: core::cell::RefCell<Hasher>,
  /// Whether any `REF_DELTA` in this pack resolved against an outside base (thin pack).
  used_outside: bool,
  /// Lowest pack entry index that may still be in [`State::Waiting`], avoiding repeated O(N)
  /// prefix rescans during incremental streaming `OFS_DELTA` extraction.
  first_waiting_ofs: usize,
}

/// A clock that never moves: a turn under it is never spent, so it resolves to the end ([`Reader::finish_into`]).
struct Unhurried;

impl crate::store::learn::Clock for Unhurried {
  fn now_ns(&mut self) -> u64 {
    0
  }
}

/// What a delta's application to an entry of the pack came to ([`Reader::applied`]).
enum Applied<M = Made> {
  /// Applied: what it made.
  Made(M),
  /// Its base is itself a delta still waiting.
  BaseWaiting,
  /// Its base's read back met a let-go window, by its let-go's number ([`Contents::content_away`]).
  BaseAway(u64),
}

/// Where a resolution turn last stopped at a let-go window ([`crate::away`]'s one rule): a row of the outside bases'
/// table, or a waiting delta whose in-pack base's read back met it (B1b), each with that let-go's number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
  /// The row of the waiting table whose outside base was let go.
  Outside(usize, u64),
  /// The delta whose base, an entry of the pack, was read back through a let-go window.
  Base(usize, u64),
}

/// The waiting deltas' resolution between its turns (A-724's starvation fix): their table by base, the deltas found
/// waiting on a resolved base and still to apply, the next entry whose waiting children are looked for, and the next
/// row of the table looked at for a base outside the pack. A unit of a turn applies one delta, or lists one entry's
/// waiting children, so a pack whose deltas all wait for one late base resolves them a turn at a time, never in one poll
/// (a base with 64 waiting children took one unit before: `tests::deltas_waiting_for_a_late_base_resolve_a_turn_at_a_time`).
#[derive(Debug, Default)]
struct Resolving {
  /// The waiting deltas, by their base's key, sorted.
  waiting: Vec<(Key, usize)>,
  /// Deltas waiting on a resolved base, still to apply: (the base's entry, the delta's).
  pending: Vec<(usize, usize)>,
  /// The next entry, in pack order, whose waiting children are listed.
  next: usize,
  /// The next row of `waiting` looked at for a base outside the pack; its length once all are.
  outside: usize,
  /// The row of `waiting` whose base, outside the pack, lay in a let-go window when the turn last stopped there, and
  /// that let-go's number, until a unit resolves after it (A-864's push readers): met so again at the same place with
  /// nothing resolved between, it is refused as one not held, so a stop always makes progress or ends (an object across
  /// several let-go windows stops at each in turn; [`crate::away`]'s one rule).
  stopped: WaitOnce<Stop>,
}

impl<'index, L: Locate + ?Sized> Reader<'index, L> {
  /// A reader of a pack whose objects are named in `format`, finding reference deltas' bases through `index`.
  pub fn new(format: ObjectFormat, index: &'index L) -> Self {
    Self {
      format,
      index,
      checksum: Hasher::pack_checksum(format),
      inflater: crate::store::deflaters::inflater(),
      at: 0,
      stage: Stage::PackHeader,
      partial: Vec::new(),
      remaining: 0,
      objects: None,
      entries: Vec::new(),
      pending_names: 0,
      held: Held::default(),
      resolving: None,
      inflating: Vec::new(),
      making: Vec::new(),
      naming: core::cell::RefCell::new(Hasher::raw(format)),
      used_outside: false,
      first_waiting_ofs: 0,
    }
  }

  /// Takes `buffer` back for the next entry, emptied: into whichever of the reader's two is given up, the larger kept
  /// where both are held.
  fn give_back(&mut self, mut buffer: Vec<u8>) {
    buffer.clear();
    if self.inflating.capacity() == 0 {
      self.inflating = buffer;
    } else if buffer.capacity() > self.making.capacity() {
      self.making = buffer;
    }
  }

  /// Reads `bytes`, the next bytes of the pack, as far as they go, charging what it builds to `admission`: how many it
  /// took. It takes them all until the trailer ends, and none after.
  pub fn read(&mut self, bytes: &[u8], admission: &mut Admission) -> Result<usize, Refusal> {
    let mut held = core::mem::take(&mut self.held);
    let read = self.read_into(bytes, admission, &mut held);
    self.held = held;
    read
  }

  /// [`Reader::read`], each object handed to `keep` as it resolves and its delta's base read back from it (A-719
  /// part 2): a pack read into a keeper that stores elsewhere holds a bounded working set whatever its size. One reader
  /// reads into one keeper, or into its own ([`Reader::read`]), never both.
  pub fn read_into<K: Keep + ?Sized>(
    &mut self,
    bytes: &[u8],
    admission: &mut Admission,
    keep: &mut K,
  ) -> Result<usize, Refusal> {
    let mut used = 0usize;
    loop {
      let rest = bytes.get(used..).unwrap_or_default();
      if rest.is_empty() || matches!(self.stage, Stage::Done(_)) {
        return Ok(used);
      }
      let Some(took) = self.step(rest, admission, keep)? else {
        return Ok(used);
      };
      used = used.saturating_add(took);
    }
  }

  /// The hash the pack's objects and trailer are in.
  pub fn format(&self) -> ObjectFormat {
    self.format
  }

  /// The objects the pack's header counts, once its twelve bytes have been read.
  pub fn objects(&self) -> Option<u32> {
    self.objects
  }

  /// Whether the pack is whole: its trailer read, and it holds.
  pub fn is_whole(&self) -> bool {
    matches!(self.stage, Stage::Done(_))
  }

  /// Whether any `REF_DELTA` entry resolved against an external base outside the pack (thin pack).
  pub fn has_external_ref_deltas(&self) -> bool {
    self.used_outside
  }

  /// Ends the pack: refused unless its trailer has been read; then resolves the waiting deltas and answers every object
  /// in pack order. Every base must be one of the pack's own objects.
  pub fn finish(self, admission: &mut Admission) -> Result<Unpacked, Refusal> {
    self.finish_with(&NoObjects, admission)
  }

  /// Ends a pack that may be thin: as [`Reader::finish`], a reference delta whose base is none of the pack's objects
  /// applied to the object of that name `outside` holds, as `index-pack --fix-thin` resolves it against the repository.
  /// An object so made lies one delta deep; the base itself is not among the answer's objects.
  pub fn finish_with<O: Outside + ?Sized>(
    mut self,
    outside: &O,
    admission: &mut Admission,
  ) -> Result<Unpacked, Refusal> {
    let mut held = core::mem::take(&mut self.held);
    let mut beside = Beside {
      outside,
      held: &mut held,
    };
    let kept = self.finish_into(admission, &mut beside)?;
    charge_items::<Object>(admission, kept.objects.len())?;
    let mut objects = Vec::new();
    reserve(&mut objects, kept.objects.len())?;
    for (at, placed) in kept.objects.iter().enumerate() {
      let object = held.take(at).ok_or(Refusal::Cycle { at: placed.offset })?;
      objects.push(object);
    }
    Ok(Unpacked {
      objects,
      checksum: kept.checksum,
      has_external_ref_deltas: kept.has_external_ref_deltas,
    })
  }

  /// [`Reader::resolve_turn`] for a pack read whole into the reader's own keeper ([`Reader::read`]), a thin pack's
  /// outside bases read from `outside`: a turn of [`Reader::finish_with`]'s resolution (A-722 part 4: a record's replay
  /// resolves its pack in turns, then finishes it with nothing left to resolve).
  pub fn resolve_turn_with<O: Outside + ?Sized>(
    &mut self,
    outside: &O,
    admission: &mut Admission,
    quantum: crate::store::hook_view::Quantum<'_>,
  ) -> Result<bool, Refusal> {
    let mut held = core::mem::take(&mut self.held);
    let turned = {
      let mut beside = Beside {
        outside,
        held: &mut held,
      };
      self.resolve_turn(admission, &mut beside, quantum)
    };
    self.held = held;
    turned
  }

  /// [`Reader::finish_with`] for a pack read into `keep` ([`Reader::read_into`]), which holds a thin pack's outside
  /// bases too: the waiting deltas resolved into it, and every object's place in pack order, charged to `admission`
  /// first.
  pub fn finish_into<K: Keep + Outside + ?Sized>(
    mut self,
    admission: &mut Admission,
    keep: &mut K,
  ) -> Result<Kept, Refusal> {
    let Stage::Done(checksum) = self.stage else {
      return Err(Refusal::Truncated { at: self.at });
    };
    // Whatever turns were not taken are taken now, to the end: one resolution path, turned or whole.
    let mut never = Unhurried;
    loop {
      let whole = crate::store::hook_view::Quantum {
        clock: &mut never,
        ns: u64::MAX,
      };
      if self.resolve_turn(admission, keep, whole)? {
        break;
      }
    }
    let count = self.entries.len();
    charge_items::<Placed>(admission, count)?;
    let mut objects = Vec::new();
    reserve(&mut objects, count)?;
    for record in &self.entries {
      // `resolve_waiting` has refused every delta still waiting, so each record here is resolved.
      let State::Resolved(resolved) = &record.state else {
        return Err(Refusal::Cycle { at: record.offset });
      };
      objects.push(Placed {
        offset: record.offset,
        stored: record.stored,
        kind: resolved.kind,
        id: resolved.id,
        chain: resolved.chain,
      });
    }
    Ok(Kept {
      objects,
      checksum,
      has_external_ref_deltas: self.used_outside,
    })
  }

  /// [`Reader::read_into`] deferring SHA-1DC/SHA-256 naming of `Whole` and `OfsDelta` entries into
  /// `batch` so the caller can scatter naming, `fsck`, BLAKE3 hashing, and commit/tag parsing
  /// across shards in parallel before settling entries in pack order via [`Reader::settle_named`].
  ///
  /// `OFS_DELTA` entries resolve immediately against `batch` (in RAM) or already-settled entries
  /// in `keep` without waiting for SHA-1DC; `REF_DELTA` entries (and any `OFS_DELTA` targeting an
  /// earlier in-flight batch) stay in [`State::Waiting`] for [`Reader::resolve_turn`].
  pub fn read_deferred<K: Keep + ?Sized>(
    &mut self,
    bytes: &[u8],
    admission: &mut Admission,
    keep: &mut K,
    batch: &mut DeferredBatch,
  ) -> Result<usize, Refusal> {
    let mut used = 0usize;
    loop {
      let rest = bytes.get(used..).unwrap_or_default();
      if rest.is_empty() || matches!(self.stage, Stage::Done(_)) {
        return Ok(used);
      }
      let Some(took) = self.step_deferred(rest, admission, keep, batch)? else {
        return Ok(used);
      };
      used = used.saturating_add(took);
    }
  }

  /// Settles one entry previously placed in [`State::PendingName`] by [`Reader::read_deferred`] or
  /// [`Reader::resolve_turn_deferred`] once its worker-computed [`ObjectId`] is known, in exact
  /// pack order: returns `Ok(Some((chain, base_offset)))` for deltas (`base_offset = Some(offset)`
  /// for in-pack bases and `None` for outside thin bases), `Ok(None)` for whole entries, or
  /// `Err(Refusal::UnsettledEntry { at })` if `at` is out of range, not awaiting a name, or its
  /// in-pack delta base has not yet settled. If deferred delta resolution is under way, queues any
  /// `REF_DELTA` children waiting on `Key::Id(id)`.
  pub fn settle_named(
    &mut self,
    at: usize,
    id: ObjectId,
  ) -> Result<Option<(Chain, Option<u64>)>, Refusal> {
    let Some(record) = self.entries.get(at) else {
      return Err(Refusal::UnsettledEntry { at: 0 });
    };
    let record_offset = record.offset;
    let State::PendingName(pending) = record.state else {
      return Err(Refusal::UnsettledEntry { at: record_offset });
    };
    let settled = self.resolve_pending_base(record_offset, pending)?;
    let chain = settled.map(|(chain, _)| chain);
    if let Some(record) = self.entries.get_mut(at) {
      record.state = State::Resolved(Resolved {
        kind: pending.kind,
        id,
        chain,
      });
      self.pending_names = self.pending_names.saturating_sub(1);
    }
    if let Some(resolving) = &mut self.resolving {
      let _ = list_children_for_key(
        &self.entries,
        at,
        Key::Id(id),
        &resolving.waiting,
        &mut resolving.pending,
      );
    }
    Ok(settled)
  }

  /// Resolves `pending.base` to `(Chain, base_offset)` while settling a [`State::PendingName`]
  /// entry at `record_offset`, refusing `Refusal::UnsettledEntry` if an in-pack base is missing or
  /// not yet [`State::Resolved`].
  fn resolve_pending_base(
    &self,
    record_offset: u64,
    pending: PendingName,
  ) -> Result<Option<(Chain, Option<u64>)>, Refusal> {
    match pending.base {
      PendingBase::Whole => Ok(None),
      PendingBase::Entry(base_idx) => {
        let Some(base_record) = self.entries.get(base_idx) else {
          return Err(Refusal::UnsettledEntry { at: record_offset });
        };
        let State::Resolved(resolved) = &base_record.state else {
          return Err(Refusal::UnsettledEntry { at: record_offset });
        };
        Ok(Some((
          Chain {
            base: resolved.id,
            depth: pending.depth,
          },
          Some(base_record.offset),
        )))
      }
      PendingBase::Outside(base_id) => Ok(Some((
        Chain {
          base: base_id,
          depth: pending.depth,
        },
        None,
      ))),
    }
  }

  /// Number of pack entries currently in [`State::PendingName`] awaiting [`Reader::settle_named`].
  pub fn pending_names(&self) -> usize {
    self.pending_names
  }

  /// Reads from `rest` what the stage takes next in deferred-naming mode.
  fn step_deferred<K: Keep + ?Sized>(
    &mut self,
    rest: &[u8],
    admission: &mut Admission,
    keep: &mut K,
    batch: &mut DeferredBatch,
  ) -> Result<Option<usize>, Refusal> {
    match self.stage {
      Stage::PackHeader => self.pack_header(rest, admission).map(Some),
      Stage::EntryHeader => self.entry_header(rest, admission).map(Some),
      Stage::Data(_) => self.data_deferred(rest, admission, keep, batch),
      Stage::Trailer => self.trailer(rest).map(Some),
      Stage::Done(_) => Ok(None),
    }
  }

  /// Inflates entry data in deferred-naming mode, pushing resolved `Whole` / `OfsDelta` payloads
  /// into `batch` without running synchronous SHA-1DC naming.
  fn data_deferred<K: Keep + ?Sized>(
    &mut self,
    rest: &[u8],
    admission: &mut Admission,
    keep: &mut K,
    batch: &mut DeferredBatch,
  ) -> Result<Option<usize>, Refusal> {
    let Stage::Data(data) = &mut self.stage else {
      return Ok(None);
    };
    let inflater = self
      .inflater
      .state()
      .ok_or(Refusal::Inflate { at: data.began })?;
    let inflated = inflate(inflater, data, rest)?;
    let took = usize::try_from(inflated.took).unwrap_or(usize::MAX);
    let piece = rest.get(..took).unwrap_or_default();
    self.checksum.update(piece);
    data.crc.update(piece);
    self.at = self.at.saturating_add(inflated.took);
    if !inflated.ended {
      return Ok((took > 0).then_some(took));
    }
    let Stage::Data(data) = core::mem::replace(&mut self.stage, Stage::EntryHeader) else {
      return Ok(Some(took));
    };
    let stored = self.at.saturating_sub(data.began);
    let at = self.entries.len();
    let (record, unverified) = self.record_deferred(at, data, stored, (admission, keep, batch))?;
    if matches!(record.state, State::PendingName(_)) {
      self.pending_names = self.pending_names.saturating_add(1);
    }
    self.entries.push(record);
    if let Some(unverified) = unverified {
      batch.push(unverified);
    }
    self.remaining = self.remaining.saturating_sub(1);
    self.stage = self.after_entry();
    Ok(Some(took))
  }

  /// Builds the [`Record`] and optional [`Unverified`] payload for an entry finished in deferred
  /// mode.
  fn record_deferred<K: Keep + ?Sized>(
    &self,
    at: usize,
    data: Data,
    stored: u64,
    (admission, keep, batch): (&mut Admission, &mut K, &DeferredBatch),
  ) -> Result<(Record, Option<Unverified>), Refusal> {
    let Data {
      header,
      began,
      content,
      hold,
      crc,
      ..
    } = data;
    let crc = crc.finalize();
    let (state, unverified) = match header.representation {
      Representation::Whole(kind) => (
        State::PendingName(PendingName {
          kind,
          base: PendingBase::Whole,
          depth: 0,
        }),
        Some(Unverified {
          at,
          offset: began,
          stored,
          crc,
          kind,
          depth: 0,
          content,
          hold,
        }),
      ),
      Representation::OfsDelta { base } => {
        let entry = self
          .entry_at(base)
          .ok_or(Refusal::BaseNotAnEntry { at: began, base })?;
        self.ofs_delta_deferred(
          (at, began, stored, crc),
          (entry, content, hold),
          (admission, keep, batch),
        )?
      }
      Representation::RefDelta { base } => {
        let placed = self.index.offset_of(&base);
        let expected = placed.map(|_| base);
        let base = match placed {
          Some(offset) if offset < began => {
            Base::Entry(self.entry_at(offset).ok_or(Refusal::BaseNotAnEntry {
              at: began,
              base: offset,
            })?)
          }
          Some(offset) => Base::Offset(offset),
          None => Base::Id(base),
        };
        (
          State::Waiting(Waiting {
            delta: content,
            hold,
            base,
            expected,
          }),
          None,
        )
      }
    };
    Ok((
      Record {
        offset: began,
        stored,
        crc,
        state,
      },
      unverified,
    ))
  }

  /// Applies an `OFS_DELTA` in deferred mode against an in-batch [`State::PendingName`] base or an
  /// already-settled [`State::Resolved`] base; queues in [`State::Waiting`] when the base is still
  /// waiting or currently in flight on remote worker shards.
  fn ofs_delta_deferred<K: Keep + ?Sized>(
    &self,
    (at, began, stored, crc): (usize, u64, u64, u32),
    (base_idx, delta, hold): (usize, Vec<u8>, Hold),
    (admission, keep, batch): (&mut Admission, &mut K, &DeferredBatch),
  ) -> Result<(State, Option<Unverified>), Refusal> {
    let base_info = match self.entries.get(base_idx) {
      Some(Record {
        state: State::PendingName(pending),
        ..
      }) => batch
        .content(base_idx)
        .map(|bytes| (pending.kind, pending.depth, Cow::Borrowed(bytes))),
      Some(Record {
        state: State::Resolved(source),
        offset,
        ..
      }) => match keep.content(base_idx, &source.id) {
        Some(bytes) => Some((
          source.kind,
          source.chain.map_or(0, |chain| chain.depth),
          bytes,
        )),
        None if keep.content_away().is_some() => None,
        None => {
          return Err(Refusal::DeltaBaseMissing {
            at: *offset,
            base: source.id,
          });
        }
      },
      _ => None,
    };
    let Some((kind, base_depth, base_bytes)) = base_info else {
      return Ok((
        State::Waiting(Waiting {
          delta,
          hold,
          base: Base::Entry(base_idx),
          expected: None,
        }),
        None,
      ));
    };
    let (content, target_hold) = held_while(admission, |admission| {
      delta::apply(&base_bytes, &delta, admission)
        .map_err(|refusal| Refusal::Delta { at: began, refusal })
    })?;
    keep.release(hold, admission);
    let depth = base_depth.saturating_add(1);
    Ok((
      State::PendingName(PendingName {
        kind,
        base: PendingBase::Entry(base_idx),
        depth,
      }),
      Some(Unverified {
        at,
        offset: began,
        stored,
        crc,
        kind,
        depth,
        content,
        hold: target_hold,
      }),
    ))
  }

  /// Reads from `rest` what the stage takes next: how many bytes it took, or `None` when it can go no further without
  /// more. A stream may end without taking a byte, its end already inflated; that is progress, so it is `Some(0)`.
  fn step<K: Keep + ?Sized>(
    &mut self,
    rest: &[u8],
    admission: &mut Admission,
    keep: &mut K,
  ) -> Result<Option<usize>, Refusal> {
    match self.stage {
      Stage::PackHeader => self.pack_header(rest, admission).map(Some),
      Stage::EntryHeader => self.entry_header(rest, admission).map(Some),
      Stage::Data(_) => self.data(rest, admission, keep),
      Stage::Trailer => self.trailer(rest).map(Some),
      Stage::Done(_) => Ok(None),
    }
  }

  /// Takes `bytes` as read: hashed into the checksum and counted.
  fn consume(&mut self, bytes: &[u8]) {
    self.checksum.update(bytes);
    self.at = self.at.saturating_add(to_u64(bytes.len()));
  }

  /// Adds up to `want` of `rest`'s first bytes to the partial field: how many.
  fn gather(&mut self, rest: &[u8], want: usize) -> Result<usize, Refusal> {
    let take = want.min(rest.len());
    let piece = rest.get(..take).unwrap_or_default();
    self
      .partial
      .try_reserve(take)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(take),
      })?;
    self.partial.extend_from_slice(piece);
    Ok(take)
  }

  /// The pack's header: once whole, the records of the objects it counts are charged and reserved.
  fn pack_header(&mut self, rest: &[u8], admission: &mut Admission) -> Result<usize, Refusal> {
    let header_len = usize::try_from(PACK_HEADER_LEN).unwrap_or(usize::MAX);
    let take = self.gather(rest, header_len.saturating_sub(self.partial.len()))?;
    let header = pack::read_header(&self.partial).map_err(Refusal::Pack)?;
    self.consume(rest.get(..take).unwrap_or_default());
    let Some(header) = header else {
      return Ok(take);
    };
    self.partial.clear();
    // Counted before its records are charged, so a pack past its room is refused in the words its count decides.
    self.objects = Some(header.objects);
    let count = usize::try_from(header.objects).unwrap_or(usize::MAX);
    charge_items::<Record>(admission, count)?;
    reserve(&mut self.entries, count)?;
    self.remaining = header.objects;
    self.stage = self.after_entry();
    Ok(take)
  }

  /// What follows an entry, or the pack's header: another entry, or the trailer.
  fn after_entry(&self) -> Stage {
    if self.remaining == 0 {
      Stage::Trailer
    } else {
      Stage::EntryHeader
    }
  }

  /// An entry's header: once whole (its size charged by [`entry::read`]), room for its data is reserved and inflation
  /// begins.
  fn entry_header(&mut self, rest: &[u8], admission: &mut Admission) -> Result<usize, Refusal> {
    let begun = self.partial.len();
    let longest = entry::longest_header(self.format);
    let take = self.gather(rest, longest.saturating_sub(begun))?;
    let began = self.at.saturating_sub(to_u64(begun));
    let (read, hold) = held_while(admission, |admission| {
      entry::read(&self.partial, began, self.format, admission).map_err(Refusal::Entry)
    })?;
    let Some((header, len)) = read else {
      self.consume(rest.get(..take).unwrap_or_default());
      return Ok(take);
    };
    let mine = len.saturating_sub(begun);
    self.consume(rest.get(..mine).unwrap_or_default());
    let mut crc = crc32fast::Hasher::new();
    crc.update(self.partial.get(..len).unwrap_or_default());
    self.partial.clear();
    let size = usize::try_from(header.size)
      .map_err(|_| Refusal::AllocationRefused { bytes: header.size })?;
    let mut content = core::mem::take(&mut self.inflating);
    content.clear();
    reserve(&mut content, size)?;
    self
      .inflater
      .state()
      .ok_or(Refusal::Inflate { at: began })?
      .reset(true);
    self.stage = Stage::Data(Data {
      header,
      began,
      content,
      size,
      hold,
      crc,
    });
    Ok(mine)
  }

  /// An entry's data, inflated from `rest` into the room its size made; once the stream ends at exactly that size, the
  /// entry is resolved. `None` when the inflater took nothing and the stream has not ended.
  fn data<K: Keep + ?Sized>(
    &mut self,
    rest: &[u8],
    admission: &mut Admission,
    keep: &mut K,
  ) -> Result<Option<usize>, Refusal> {
    let Stage::Data(data) = &mut self.stage else {
      return Ok(None);
    };
    let inflater = self
      .inflater
      .state()
      .ok_or(Refusal::Inflate { at: data.began })?;
    let inflated = inflate(inflater, data, rest)?;
    let took = usize::try_from(inflated.took).unwrap_or(usize::MAX);
    let piece = rest.get(..took).unwrap_or_default();
    self.checksum.update(piece);
    data.crc.update(piece);
    self.at = self.at.saturating_add(inflated.took);
    if !inflated.ended {
      return Ok((took > 0).then_some(took));
    }
    let Stage::Data(data) = core::mem::replace(&mut self.stage, Stage::EntryHeader) else {
      return Ok(Some(took));
    };
    let stored = self.at.saturating_sub(data.began);
    let mut making = core::mem::take(&mut self.making);
    let recorded = self.record(data, stored, (admission, keep), &mut making);
    self.give_back(making);
    let (record, made, spent) = recorded?;
    if let Some(spent) = spent {
      self.give_back(spent);
    }
    let at = self.entries.len();
    let (offset, crc) = (record.offset, record.crc);
    self.entries.push(record);
    if let Some(made) = made {
      let buffer = self.kept(at, (offset, stored, crc), made, admission, keep)?;
      self.give_back(buffer);
    }
    self.remaining = self.remaining.saturating_sub(1);
    self.stage = self.after_entry();
    Ok(Some(took))
  }

  /// The record of an entry whose data has ended: its object named, its delta applied (made into `making`), or its
  /// delta waiting; the object made, for its keeper; and the delta's buffer once applied, for the next entry.
  fn record<K: Keep + ?Sized>(
    &self,
    data: Data,
    stored: u64,
    (admission, keep): (&mut Admission, &mut K),
    making: &mut Vec<u8>,
  ) -> Result<Settled<Record>, Refusal> {
    let Data {
      header,
      began,
      content,
      hold,
      crc,
      ..
    } = data;
    let crc = crc.finalize();
    let (state, made, spent) = match header.representation {
      Representation::Whole(kind) => {
        let named = Resolved {
          kind,
          id: name_object(&self.naming, kind, &content, began)?,
          chain: None,
        };
        let made = Made {
          named,
          content,
          hold,
        };
        (State::Resolved(named), Some(made), None)
      }
      Representation::OfsDelta { base } => {
        let entry = self
          .entry_at(base)
          .ok_or(Refusal::BaseNotAnEntry { at: began, base })?;
        let delta = (content, hold);
        self.delta_state(
          delta,
          (Base::Entry(entry), None),
          began,
          (admission, keep),
          making,
        )?
      }
      Representation::RefDelta { base } => {
        let placed = self.index.offset_of(&base);
        let expected = placed.map(|_| base);
        let base = match placed {
          Some(offset) if offset < began => {
            Base::Entry(self.entry_at(offset).ok_or(Refusal::BaseNotAnEntry {
              at: began,
              base: offset,
            })?)
          }
          Some(offset) => Base::Offset(offset),
          None => Base::Id(base),
        };
        let delta = (content, hold);
        self.delta_state(delta, (base, expected), began, (admission, keep), making)?
      }
    };
    let record = Record {
      offset: began,
      stored,
      crc,
      state,
    };
    Ok((record, made, spent))
  }

  /// Hands `made`, the object of the entry at position `at` (its offset, stored length, and raw
  /// CRC32 `place`), to `keep`, its bytes lent: the buffer they lie in, for the reader to reuse.
  fn kept<K: Keep + ?Sized>(
    &self,
    at: usize,
    (offset, stored, crc): (u64, u64, u32),
    made: Made,
    admission: &mut Admission,
    keep: &mut K,
  ) -> Result<Vec<u8>, Refusal> {
    let Made {
      named,
      content,
      hold,
    } = made;
    let object = ObjectRef {
      offset,
      stored,
      crc,
      kind: named.kind,
      id: named.id,
      content: &content,
      chain: named.chain,
    };
    keep.keep(at, object, hold, admission)?;
    Ok(content)
  }

  /// A delta's state: applied at once when its base is an entry already resolved, waiting otherwise; and the object it
  /// made, for its keeper. The delta's bytes go back to the keeper once applied.
  fn delta_state<K: Keep + ?Sized>(
    &self,
    (delta, hold): (Vec<u8>, Hold),
    (base, expected): (Base, Option<ObjectId>),
    at: u64,
    (admission, keep): (&mut Admission, &mut K),
    making: &mut Vec<u8>,
  ) -> Result<Settled<State>, Refusal> {
    if let Base::Entry(entry) = base
      && let Applied::Made(made) =
        self.applied(entry, (&delta, expected), at, (admission, &*keep), making)?
    {
      keep.release(hold, admission);
      return Ok((State::Resolved(made.named), Some(made), Some(delta)));
    }
    let waiting = Waiting {
      delta,
      hold,
      base,
      expected,
    };
    Ok((State::Waiting(waiting), None, None))
  }

  /// `delta` applied to the entry at `base`, its bytes read back from `keep`: the object it made; or not yet, where
  /// that entry is itself a delta still waiting, or where its read back met a let-go window `keep` names (B1b, goal 93
  /// item 2b: a push's quarantine reads an in-pack base back through its own base's window; [`crate::away`]). The
  /// object found must have the name an index placed it by.
  fn applied<K: Keep + ?Sized>(
    &self,
    base: usize,
    (delta, expected): (&[u8], Option<ObjectId>),
    at: u64,
    (admission, keep): (&mut Admission, &K),
    making: &mut Vec<u8>,
  ) -> Result<Applied, Refusal> {
    let Some(Record {
      state: State::Resolved(source),
      offset,
      ..
    }) = self.entries.get(base)
    else {
      return Ok(Applied::BaseWaiting);
    };
    if let Some(name) = expected
      && name != source.id
    {
      return Err(Refusal::BaseMisplaced {
        at,
        base: name,
        found: source.id,
      });
    }
    let Some(content) = keep.content(base, &source.id) else {
      return match keep.content_away() {
        Some(away) => Ok(Applied::BaseAway(away)),
        None => Err(Refusal::DeltaBaseMissing {
          at: *offset,
          base: source.id,
        }),
      };
    };
    let depth = source.chain.map_or(0, |chain| chain.depth);
    let source = Source {
      kind: source.kind,
      id: source.id,
      content: &content,
      depth,
    };
    self
      .apply_to_source(source, (delta, at), admission, making)
      .map(Applied::Made)
  }

  /// `delta`, the entry at `at`'s, applied to `source`: the object it makes, of the source's type, one delta deeper,
  /// its bytes held on `admission`, made into `making`'s buffer, which the object then holds.
  fn apply_to_source(
    &self,
    source: Source<'_>,
    (delta, at): (&[u8], u64),
    admission: &mut Admission,
    making: &mut Vec<u8>,
  ) -> Result<Made, Refusal> {
    let mut content = core::mem::take(making);
    let ((), hold) = held_while(admission, |admission| {
      delta::apply_into(source.content, delta, admission, &mut content)
        .map_err(|refusal| Refusal::Delta { at, refusal })
    })?;
    let named = Resolved {
      kind: source.kind,
      id: name_object(&self.naming, source.kind, &content, at)?,
      chain: Some(Chain {
        base: source.id,
        depth: source.depth.saturating_add(1),
      }),
    };
    Ok(Made {
      named,
      content,
      hold,
    })
  }

  /// The position of the entry that begins at `offset`, if one does.
  fn entry_at(&self, offset: u64) -> Option<usize> {
    self
      .entries
      .binary_search_by_key(&offset, |record| record.offset)
      .ok()
  }

  /// The trailer: once whole, it must be the checksum of every byte before it.
  fn trailer(&mut self, rest: &[u8]) -> Result<usize, Refusal> {
    let take = self.gather(
      rest,
      self.format.raw_len().saturating_sub(self.partial.len()),
    )?;
    self.at = self.at.saturating_add(to_u64(take));
    if self.partial.len() < self.format.raw_len() {
      return Ok(take);
    }
    let checksum = core::mem::replace(&mut self.checksum, Hasher::pack_checksum(self.format))
      .finish()
      .map_err(|attack| Refusal::Pack(pack::Refusal::Collision(attack)))?;
    if checksum.as_bytes() != self.partial.as_slice() {
      return Err(Refusal::Pack(pack::Refusal::Checksum));
    }
    self.partial.clear();
    self.stage = Stage::Done(checksum);
    Ok(take)
  }

  /// Initializes or resumes [`Reader::resolving`]: returns `Ok(None)` when no entry is waiting.
  fn init_resolving(&mut self, admission: &mut Admission) -> Result<Option<Resolving>, Refusal> {
    if let Some(resolving) = self.resolving.take() {
      return Ok(Some(resolving));
    }
    let count = self
      .entries
      .iter()
      .filter(|record| matches!(record.state, State::Waiting(_)))
      .count();
    if count == 0 {
      self.resolving = Some(Resolving {
        next: self.entries.len(),
        ..Resolving::default()
      });
      return Ok(None);
    }
    let waiting = self.waiting_table(count, admission)?;
    charge_items::<usize>(admission, count)?;
    let mut pending = Vec::new();
    reserve(&mut pending, count)?;
    Ok(Some(Resolving {
      waiting,
      pending,
      next: 0,
      outside: 0,
      stopped: WaitOnce::default(),
    }))
  }

  /// One turn of resolving the waiting deltas into `keep` (A-724's starvation fix), for `quantum` and at least one unit:
  /// whether every one is resolved. Each unit looks for the children of one entry or of one delta just resolved (their
  /// table sorted by base, by the entry's position and by its name), or resolves the deltas on bases outside the pack
  /// from `keep`'s outside; a delta still waiting at the end is refused. Refused unless the pack is whole. A turn that
  /// stops keeps where it stopped, and the next goes on from there.
  pub fn resolve_turn<K: Keep + Outside + ?Sized>(
    &mut self,
    admission: &mut Admission,
    keep: &mut K,
    quantum: crate::store::hook_view::Quantum<'_>,
  ) -> Result<bool, Refusal> {
    if !matches!(self.stage, Stage::Done(_)) {
      return Err(Refusal::Truncated { at: self.at });
    }
    let Some(mut resolving) = self.init_resolving(admission)? else {
      return Ok(true);
    };
    let done = self.resolve_turn_loop(&mut resolving, (admission, keep), quantum)?;
    self.resolving = Some(resolving);
    if !done {
      return Ok(false);
    }
    let first = self
      .entries
      .iter()
      .position(|record| matches!(record.state, State::Waiting(_)));
    match first {
      Some(first) => Err(self.unresolved(first)),
      None => Ok(true),
    }
  }

  /// Inner bounded loop for [`Reader::resolve_turn`].
  fn resolve_turn_loop<K: Keep + Outside + ?Sized>(
    &mut self,
    resolving: &mut Resolving,
    (admission, keep): (&mut Admission, &mut K),
    quantum: crate::store::hook_view::Quantum<'_>,
  ) -> Result<bool, Refusal> {
    let began = quantum.clock.now_ns();
    let mut units = 0u64;
    loop {
      if units > 0 && quantum.clock.now_ns().saturating_sub(began) >= quantum.ns {
        return Ok(false);
      }
      units = units.saturating_add(1);
      if let Some((parent, child)) = resolving.pending.pop() {
        if self.resolve_pending_unit((parent, child), resolving, (admission, &mut *keep))? {
          return Ok(false);
        }
        continue;
      }
      if resolving.next < self.entries.len() {
        let entry = resolving.next;
        resolving.next = resolving.next.saturating_add(1);
        self.list_children(entry, &resolving.waiting, &mut resolving.pending)?;
        continue;
      }
      if let Some((key, child)) = resolving.waiting.get(resolving.outside).copied() {
        if self.resolve_outside_unit((key, child), resolving, (admission, &mut *keep))? {
          return Ok(false);
        }
        continue;
      }
      return Ok(true);
    }
  }

  /// One outside-base unit for [`Reader::resolve_turn_loop`]: returns `Ok(true)` if paused on
  /// a let-go pack window.
  fn resolve_outside_unit<K: Keep + Outside + ?Sized>(
    &mut self,
    (key, child): (Key, usize),
    resolving: &mut Resolving,
    (admission, keep): (&mut Admission, &mut K),
  ) -> Result<bool, Refusal> {
    let row = resolving.outside;
    resolving.outside = resolving.outside.saturating_add(1);
    if self.resolve_outside(key, child, (admission, &mut *keep))? {
      resolving.stopped.answered();
      self.list_children(child, &resolving.waiting, &mut resolving.pending)?;
      return Ok(false);
    }
    if resolving
      .stopped
      .waits(keep.away().map(|at| Stop::Outside(row, at)))
    {
      // Its base lies in a let-go window: the turn stops here, the base to be brought back, the row taken again.
      resolving.outside = row;
      return Ok(true);
    }
    Ok(false)
  }

  /// [`Reader::resolve_turn`] in deferred-naming mode: applies ready waiting deltas via
  /// `delta::apply` into `batch` (`State::PendingName`) without running synchronous SHA-1DC/keep
  /// so the caller can scatter naming, `fsck`, BLAKE3, and metadata parsing across all shards
  /// and settle via [`Reader::settle_named`] before the next turn.
  pub fn resolve_turn_deferred<K: Keep + Outside + ?Sized>(
    &mut self,
    admission: &mut Admission,
    keep: &mut K,
    batch: &mut DeferredBatch,
    (target_bytes, quantum): (u64, crate::store::hook_view::Quantum<'_>),
  ) -> Result<DeferredResolve, Refusal> {
    if !matches!(self.stage, Stage::Done(_)) {
      return Err(Refusal::Truncated { at: self.at });
    }
    let Some(mut resolving) = self.init_resolving(admission)? else {
      return Ok(if !batch.is_empty() || self.pending_names > 0 {
        DeferredResolve::NeedSettle
      } else {
        DeferredResolve::Done
      });
    };
    let step = self.resolve_deferred_loop(
      &mut resolving,
      (admission, keep, batch),
      (target_bytes, quantum),
    )?;
    self.resolving = Some(resolving);
    if step != DeferredResolve::Done {
      return Ok(step);
    }
    if !batch.is_empty() || self.pending_names > 0 {
      return Ok(DeferredResolve::NeedSettle);
    }
    let first = self
      .entries
      .iter()
      .position(|record| matches!(record.state, State::Waiting(_)));
    match first {
      Some(first) => Err(self.unresolved(first)),
      None => Ok(DeferredResolve::Done),
    }
  }

  /// Inner bounded loop for [`Reader::resolve_turn_deferred`].
  fn resolve_deferred_loop<K: Keep + Outside + ?Sized>(
    &mut self,
    resolving: &mut Resolving,
    (admission, keep, batch): (&mut Admission, &mut K, &mut DeferredBatch),
    (target_bytes, quantum): (u64, crate::store::hook_view::Quantum<'_>),
  ) -> Result<DeferredResolve, Refusal> {
    let began = quantum.clock.now_ns();
    let mut units = 0u64;
    loop {
      if batch.bytes() >= target_bytes
        || (units > 0 && quantum.clock.now_ns().saturating_sub(began) >= quantum.ns)
      {
        return Ok(DeferredResolve::Batch);
      }
      units = units.saturating_add(1);
      if let Some((parent, child)) = resolving.pending.pop() {
        match self.resolve_pending_unit_deferred(
          (parent, child),
          resolving,
          (admission, &mut *keep, batch),
        )? {
          DeferredUnit::Continue => continue,
          DeferredUnit::NeedSettle => return Ok(DeferredResolve::NeedSettle),
          DeferredUnit::Away => return Ok(DeferredResolve::Away),
        }
      }
      if resolving.next < self.entries.len() {
        let entry = resolving.next;
        resolving.next = resolving.next.saturating_add(1);
        self.list_children(entry, &resolving.waiting, &mut resolving.pending)?;
        continue;
      }
      if let Some((key, child)) = resolving.waiting.get(resolving.outside).copied() {
        // Settle every in-pack PendingName object (and queue its Key::Id children) before probing
        // outside repository bases, preserving exact serial resolution semantics on thin packs.
        if !batch.is_empty() || self.pending_names > 0 {
          return Ok(DeferredResolve::NeedSettle);
        }
        if self.resolve_outside_unit_deferred(
          (key, child),
          resolving,
          (admission, &mut *keep, batch),
        )? {
          return Ok(DeferredResolve::Away);
        }
        continue;
      }
      return Ok(DeferredResolve::Done);
    }
  }

  /// One outside-base unit for [`Reader::resolve_deferred_loop`]: returns `Ok(true)` if paused on
  /// a let-go pack window.
  fn resolve_outside_unit_deferred<K: Keep + Outside + ?Sized>(
    &mut self,
    (key, child): (Key, usize),
    resolving: &mut Resolving,
    (admission, keep, batch): (&mut Admission, &mut K, &mut DeferredBatch),
  ) -> Result<bool, Refusal> {
    let row = resolving.outside;
    resolving.outside = resolving.outside.saturating_add(1);
    if self.resolve_outside_deferred(key, child, (admission, &mut *keep, batch))? {
      resolving.stopped.answered();
      list_children_for_key(
        &self.entries,
        child,
        Key::Entry(child),
        &resolving.waiting,
        &mut resolving.pending,
      )?;
      return Ok(false);
    }
    if resolving
      .stopped
      .waits(keep.away().map(|at| Stop::Outside(row, at)))
    {
      resolving.outside = row;
      return Ok(true);
    }
    Ok(false)
  }

  /// One pending child delta unit in deferred mode.
  fn resolve_pending_unit_deferred<K: Keep + Outside + ?Sized>(
    &mut self,
    (parent, child): (usize, usize),
    resolving: &mut Resolving,
    (admission, keep, batch): (&mut Admission, &mut K, &mut DeferredBatch),
  ) -> Result<DeferredUnit, Refusal> {
    match self.resolve_child_deferred(parent, child, (admission, &mut *keep, batch))? {
      ChildDeferred::Applied => {
        resolving.stopped.answered();
        list_children_for_key(
          &self.entries,
          child,
          Key::Entry(child),
          &resolving.waiting,
          &mut resolving.pending,
        )?;
        Ok(DeferredUnit::Continue)
      }
      ChildDeferred::Skipped => Ok(DeferredUnit::Continue),
      ChildDeferred::NeedSettle => {
        resolving.pending.push((parent, child));
        Ok(DeferredUnit::NeedSettle)
      }
      ChildDeferred::Away(away) if resolving.stopped.waits(Some(Stop::Base(child, away))) => {
        resolving.pending.push((parent, child));
        Ok(DeferredUnit::Away)
      }
      ChildDeferred::Away(_) => Err(self.unresolved(child)),
    }
  }

  /// Applies the waiting delta at `child` against `parent` (either in-batch `PendingName` or
  /// already-settled `Resolved`) into `batch` without synchronous SHA-1DC naming.
  fn resolve_child_deferred<K: Keep + Outside + ?Sized>(
    &mut self,
    parent: usize,
    child: usize,
    (admission, keep, batch): (&mut Admission, &mut K, &mut DeferredBatch),
  ) -> Result<ChildDeferred, Refusal> {
    let Some(Record {
      offset,
      stored,
      crc,
      state: State::Waiting(waiting),
    }) = self.entries.get(child)
    else {
      return Ok(ChildDeferred::Skipped);
    };
    let (offset, stored, crc, expected) = (*offset, *stored, *crc, waiting.expected);
    let applied = self.apply_parent_deferred(
      parent,
      (&waiting.delta, expected, offset),
      (admission, &*keep, &*batch),
    )?;
    let AppliedParent::Ready {
      kind,
      depth,
      content,
      hold,
    } = applied
    else {
      return Ok(applied.into_deferred());
    };
    let Some(record) = self.entries.get_mut(child) else {
      admission.release(hold);
      return Ok(ChildDeferred::Skipped);
    };
    let prev = core::mem::replace(
      &mut record.state,
      State::PendingName(PendingName {
        kind,
        base: PendingBase::Entry(parent),
        depth,
      }),
    );
    self.pending_names = self.pending_names.saturating_add(1);
    if let State::Waiting(old) = prev {
      keep.release(old.hold, admission);
    }
    batch.push(Unverified {
      at: child,
      offset,
      stored,
      crc,
      kind,
      depth,
      content,
      hold,
    });
    Ok(ChildDeferred::Applied)
  }

  /// Looks up `parent`'s content (from `batch` or `keep`) and applies `delta` in deferred mode.
  fn apply_parent_deferred<K: Keep + Outside + ?Sized>(
    &self,
    parent: usize,
    (delta, expected, at): (&[u8], Option<ObjectId>, u64),
    (admission, keep, batch): (&mut Admission, &K, &DeferredBatch),
  ) -> Result<AppliedParent, Refusal> {
    let (kind, base_depth, base_bytes) = match self.entries.get(parent) {
      Some(Record {
        state: State::PendingName(pending),
        ..
      }) => {
        if expected.is_some() {
          return Ok(AppliedParent::NeedSettle);
        }
        let Some(bytes) = batch.content(parent) else {
          return Ok(AppliedParent::NeedSettle);
        };
        (pending.kind, pending.depth, Cow::Borrowed(bytes))
      }
      Some(Record {
        state: State::Resolved(source),
        offset,
        ..
      }) => {
        if let Some(name) = expected
          && name != source.id
        {
          return Err(Refusal::BaseMisplaced {
            at,
            base: name,
            found: source.id,
          });
        }
        match keep.content(parent, &source.id) {
          Some(bytes) => (
            source.kind,
            source.chain.map_or(0, |chain| chain.depth),
            bytes,
          ),
          None => {
            return match keep.content_away() {
              Some(away) => Ok(AppliedParent::Away(away)),
              None => Err(Refusal::DeltaBaseMissing {
                at: *offset,
                base: source.id,
              }),
            };
          }
        }
      }
      _ => return Ok(AppliedParent::Skipped),
    };
    let (content, hold) = held_while(admission, |admission| {
      delta::apply(&base_bytes, delta, admission).map_err(|refusal| Refusal::Delta { at, refusal })
    })?;
    Ok(AppliedParent::Ready {
      kind,
      depth: base_depth.saturating_add(1),
      content,
      hold,
    })
  }

  /// Applies the waiting delta at `child` against an outside repository base `key` into `batch`
  /// without copying the base or running synchronous SHA-1DC naming.
  fn resolve_outside_deferred<K: Keep + Outside + ?Sized>(
    &mut self,
    key: Key,
    child: usize,
    (admission, keep, batch): (&mut Admission, &mut K, &mut DeferredBatch),
  ) -> Result<bool, Refusal> {
    let Key::Id(id) = key else {
      return Ok(false);
    };
    let (kind, offset, stored, crc, content, hold) = {
      let Some(Record {
        offset,
        stored,
        crc,
        state: State::Waiting(waiting),
      }) = self.entries.get(child)
      else {
        return Ok(false);
      };
      let Some((kind, base_bytes)) = keep.object(&id) else {
        return Ok(false);
      };
      let (content, hold) = held_while(admission, |admission| {
        delta::apply(base_bytes, &waiting.delta, admission).map_err(|refusal| Refusal::Delta {
          at: *offset,
          refusal,
        })
      })?;
      (kind, *offset, *stored, *crc, content, hold)
    };
    let Some(record) = self.entries.get_mut(child) else {
      admission.release(hold);
      return Ok(false);
    };
    self.used_outside = true;
    let prev = core::mem::replace(
      &mut record.state,
      State::PendingName(PendingName {
        kind,
        base: PendingBase::Outside(id),
        depth: 1,
      }),
    );
    self.pending_names = self.pending_names.saturating_add(1);
    if let State::Waiting(old) = prev {
      keep.release(old.hold, admission);
    }
    batch.push(Unverified {
      at: child,
      offset,
      stored,
      crc,
      kind,
      depth: 1,
      content,
      hold,
    });
    Ok(true)
  }

  /// One pending child delta unit: resolves `child` against `parent`, or pauses the turn (`Ok(true)`)
  /// when `parent`'s content lies in a let-go window, refusing as unresolved if the same stop repeats.
  fn resolve_pending_unit<K: Keep + Outside + ?Sized>(
    &mut self,
    (parent, child): (usize, usize),
    resolving: &mut Resolving,
    (admission, keep): (&mut Admission, &mut K),
  ) -> Result<bool, Refusal> {
    match self.resolve_child(parent, child, (admission, &mut *keep))? {
      Applied::Made(()) => {
        resolving.stopped.answered();
        self.list_children(child, &resolving.waiting, &mut resolving.pending)?;
        Ok(false)
      }
      Applied::BaseWaiting => Ok(false),
      // Its base read back through a let-go window (B1b): the turn stops here, the pair taken again once the
      // window is brought back; the same let-go met again with nothing resolved between is refused as a base held
      // nowhere.
      Applied::BaseAway(away) if resolving.stopped.waits(Some(Stop::Base(child, away))) => {
        resolving.pending.push((parent, child));
        Ok(true)
      }
      Applied::BaseAway(_) => Err(self.unresolved(child)),
    }
  }

  /// The waiting deltas, `count` of them, each by its base's key, sorted: an index's offset becomes the entry there.
  fn waiting_table(
    &self,
    count: usize,
    admission: &mut Admission,
  ) -> Result<Vec<(Key, usize)>, Refusal> {
    charge_items::<(Key, usize)>(admission, count)?;
    let mut table = Vec::new();
    reserve(&mut table, count)?;
    for (position, record) in self.entries.iter().enumerate() {
      let State::Waiting(waiting) = &record.state else {
        continue;
      };
      let key = match waiting.base {
        Base::Entry(entry) => Key::Entry(entry),
        Base::Id(id) => Key::Id(id),
        Base::Offset(offset) => {
          Key::Entry(self.entry_at(offset).ok_or(Refusal::BaseNotAnEntry {
            at: record.offset,
            base: offset,
          })?)
        }
      };
      table.push((key, position));
    }
    table.sort_unstable();
    Ok(table)
  }

  /// Lists the deltas still waiting on the entry `parent`, once it is resolved, as pending under it (by its position and
  /// its id): each is listed only while it waits, so no delta is listed twice before it is applied.
  fn list_children(
    &self,
    parent: usize,
    waiting: &[(Key, usize)],
    pending: &mut Vec<(usize, usize)>,
  ) -> Result<(), Refusal> {
    let Some(Record {
      state: State::Resolved(resolved),
      ..
    }) = self.entries.get(parent)
    else {
      return Ok(());
    };
    for key in [Key::Entry(parent), Key::Id(resolved.id)] {
      list_children_for_key(&self.entries, parent, key, waiting, pending)?;
    }
    Ok(())
  }

  /// Applies the delta at `child`, if it still waits on the base `key` names outside the pack and the keeper's outside
  /// holds that base (copied, as the keeper then takes what it makes): whether it resolved, its own children then listed
  /// by the caller as the pack's are.
  fn resolve_outside<K: Keep + Outside + ?Sized>(
    &mut self,
    key: Key,
    child: usize,
    (admission, keep): (&mut Admission, &mut K),
  ) -> Result<bool, Refusal> {
    let Key::Id(id) = key else {
      return Ok(false);
    };
    if !matches!(
      self.entries.get(child).map(|record| &record.state),
      Some(State::Waiting(_))
    ) {
      return Ok(false);
    }
    let Some((kind, content)) = keep.object(&id) else {
      return Ok(false);
    };
    self.used_outside = true;
    let (content, hold) = held_while(admission, |admission| {
      admission
        .charge(to_u64(content.len()))
        .map_err(Refusal::PastAdmission)?;
      let mut owned = Vec::new();
      reserve(&mut owned, content.len())?;
      owned.extend_from_slice(content);
      Ok(owned)
    })?;
    let source = Source {
      kind,
      id,
      content: &content,
      depth: 0,
    };
    let resolved = self.resolve_child_on(source, child, (admission, &mut *keep))?;
    keep.release(hold, admission);
    Ok(resolved)
  }

  /// Applies the delta at `child`, if still waiting, to `source`, an object outside the pack, and hands what it makes
  /// to `keep`: whether it did.
  fn resolve_child_on<K: Keep + ?Sized>(
    &mut self,
    source: Source<'_>,
    child: usize,
    (admission, keep): (&mut Admission, &mut K),
  ) -> Result<bool, Refusal> {
    let Some(Record {
      offset,
      state: State::Waiting(waiting),
      ..
    }) = self.entries.get(child)
    else {
      return Ok(false);
    };
    let mut making = core::mem::take(&mut self.making);
    let made = self.apply_to_source(source, (&waiting.delta, *offset), admission, &mut making);
    self.give_back(making);
    self.settle(child, made?, (admission, keep))?;
    Ok(true)
  }

  /// Applies the delta at `child`, if still waiting, to the object at `parent`, and hands what it makes to `keep`:
  /// whether it did ([`Applied::Made`]), or why not: the base still waiting, or its read back met a let-go window.
  fn resolve_child<K: Keep + ?Sized>(
    &mut self,
    parent: usize,
    child: usize,
    (admission, keep): (&mut Admission, &mut K),
  ) -> Result<Applied<()>, Refusal> {
    let Some(Record {
      offset,
      state: State::Waiting(waiting),
      ..
    }) = self.entries.get(child)
    else {
      return Ok(Applied::BaseWaiting);
    };
    let mut making = core::mem::take(&mut self.making);
    let applied = self.applied(
      parent,
      (&waiting.delta, waiting.expected),
      *offset,
      (admission, &*keep),
      &mut making,
    );
    self.give_back(making);
    let made = match applied? {
      Applied::Made(made) => made,
      Applied::BaseWaiting => return Ok(Applied::BaseWaiting),
      Applied::BaseAway(away) => return Ok(Applied::BaseAway(away)),
    };
    self.settle(child, made, (admission, keep))?;
    Ok(Applied::Made(()))
  }

  /// The waiting delta at `child` resolved as `made`: its record named, its delta's bytes given back to `keep`, and the
  /// object handed to it.
  fn settle<K: Keep + ?Sized>(
    &mut self,
    child: usize,
    made: Made,
    (admission, keep): (&mut Admission, &mut K),
  ) -> Result<(), Refusal> {
    let Some(record) = self.entries.get_mut(child) else {
      return Ok(());
    };
    let place = (record.offset, record.stored, record.crc);
    let state = core::mem::replace(&mut record.state, State::Resolved(made.named));
    if let State::Waiting(waiting) = state {
      keep.release(waiting.hold, admission);
      self.give_back(waiting.delta);
    }
    let buffer = self.kept(child, place, made, admission, keep)?;
    self.give_back(buffer);
    Ok(())
  }

  /// Why the delta at `first`, the first still waiting in pack order, never resolved: its chain walked base by base, at
  /// most once round every entry, ends at a base found nowhere, or comes back on itself.
  fn unresolved(&self, first: usize) -> Refusal {
    let mut current = first;
    for _ in 0..=self.entries.len() {
      let Some(Record {
        offset,
        state: State::Waiting(waiting),
        ..
      }) = self.entries.get(current)
      else {
        break;
      };
      current = match waiting.base {
        Base::Entry(entry) => entry,
        Base::Id(base) => return Refusal::DeltaBaseMissing { at: *offset, base },
        Base::Offset(offset_given) => match self.entry_at(offset_given) {
          Some(entry) => entry,
          None => {
            return Refusal::BaseNotAnEntry {
              at: *offset,
              base: offset_given,
            };
          }
        },
      };
    }
    let at = self
      .entries
      .get(first)
      .map_or(self.at, |record| record.offset);
    Refusal::Cycle { at }
  }
}

/// Result of attempting to apply one waiting delta child against its parent in deferred mode.
enum ChildDeferred {
  /// Applied and pushed into the batch (`child` is now `State::PendingName`).
  Applied,
  /// Skipped (`child` no longer waiting or `parent` not ready).
  Skipped,
  /// `parent` is `PendingName` and an index `expected` id check needs it settled first.
  NeedSettle,
  /// `parent` is `Resolved` but its content lies in a let-go pack window, keyed by its let-go number.
  Away(u64),
}

/// Result of looking up a parent base and applying a delta in deferred mode.
enum AppliedParent {
  /// Delta applied cleanly.
  Ready {
    kind: Kind,
    depth: u64,
    content: Vec<u8>,
    hold: Hold,
  },
  /// Skipped (`parent` is still waiting or out of range).
  Skipped,
  /// `parent` must settle before applying.
  NeedSettle,
  /// `parent` content lies in a let-go pack window, keyed by its let-go number.
  Away(u64),
}

impl AppliedParent {
  /// Maps a non-`Ready` outcome into [`ChildDeferred`].
  fn into_deferred(self) -> ChildDeferred {
    match self {
      Self::Ready { .. } => ChildDeferred::Applied,
      Self::Skipped => ChildDeferred::Skipped,
      Self::NeedSettle => ChildDeferred::NeedSettle,
      Self::Away(away) => ChildDeferred::Away(away),
    }
  }
}

/// Lists every waiting delta keyed on `key` under `parent` into `pending`.
fn list_children_for_key(
  entries: &[Record],
  parent: usize,
  key: Key,
  waiting: &[(Key, usize)],
  pending: &mut Vec<(usize, usize)>,
) -> Result<(), Refusal> {
  let start = waiting.partition_point(|(base, _)| *base < key);
  let children = waiting.get(start..).unwrap_or_default();
  for (_, child) in children.iter().take_while(|(base, _)| *base == key) {
    if matches!(
      entries.get(*child).map(|record| &record.state),
      Some(State::Waiting(_))
    ) {
      if pending.len() == pending.capacity() {
        reserve(pending, pending.len().max(1))?;
      }
      pending.push((parent, *child));
    }
  }
  Ok(())
}

/// What one turn of the inflater did with an entry's data.
struct Inflated {
  /// The input bytes it took.
  took: u64,
  /// Whether the stream ended, at exactly the entry's size.
  ended: bool,
}

/// Shared zlib inflate core for [`Reader`] and [`RawPackReader`]: inflates `rest` into `content`
/// up to `target_size`, refusing overlong streams before zlib stream errors and short streams at
/// `StreamEnd`.
fn inflate_into_vec(
  inflater: &mut Decompress,
  content: &mut Vec<u8>,
  (at, declared_size, target_size): (u64, u64, usize),
  rest: &[u8],
) -> Result<Inflated, Refusal> {
  let before_in = inflater.total_in();
  let before_out = inflater.total_out();
  let before_len = content.len();
  let full = before_len >= target_size;
  let result = if full {
    let mut spare = [0u8; 1];
    inflater.decompress(rest, &mut spare, FlushDecompress::None)
  } else {
    inflater.decompress_vec(rest, content, FlushDecompress::None)
  };
  // A byte past the size is judged before the stream's own error: one call can write it and then fail the Adler-32
  // that follows, and the data running past its header is the refusal that names what is wrong.
  let wrote = inflater.total_out().saturating_sub(before_out);
  let total_filled = before_len.saturating_add(usize::try_from(wrote).unwrap_or(usize::MAX));
  if total_filled > target_size || (full && wrote > 0) {
    return Err(Refusal::LongerThanSize {
      at,
      size: declared_size,
    });
  }
  let status = result.map_err(|_| Refusal::Inflate { at })?;
  let took = inflater.total_in().saturating_sub(before_in);
  let ended = status == Status::StreamEnd;
  if ended && content.len() < target_size {
    return Err(Refusal::ShorterThanSize {
      at,
      size: declared_size,
      inflated: to_u64(content.len()),
    });
  }
  Ok(Inflated { took, ended })
}

/// Inflates `rest` into the room left in `data`. When the room is full, one more byte of room tells a stream that ends
/// there from one that would go on: any byte it takes is past the size. Refused for a stream past the size, one the
/// inflater refuses, and one that ends short of it.
fn inflate(inflater: &mut Decompress, data: &mut Data, rest: &[u8]) -> Result<Inflated, Refusal> {
  inflate_into_vec(
    inflater,
    &mut data.content,
    (data.began, data.header.size, data.size),
    rest,
  )
}

/// The name of an object of `kind` whose content is `content`, in `format`: refused when the content carries a
/// collision attack.
fn name_object(
  naming: &core::cell::RefCell<Hasher>,
  kind: Kind,
  content: &[u8],
  at: u64,
) -> Result<ObjectId, Refusal> {
  naming
    .borrow_mut()
    .name(kind, content)
    .map_err(|attack| Refusal::Collision { at, attack })
}

/// Runs `make` within what `admission` has left, then holds on it what `make` charged: what it made, and the hold that
/// gives that back (A-719 part 2: a keeper that stores an object elsewhere gives its bytes back).
fn held_while<T>(
  admission: &mut Admission,
  make: impl FnOnce(&mut Admission) -> Result<T, Refusal>,
) -> Result<(T, Hold), Refusal> {
  let mut scratch = Admission::new(admission.left());
  let made = make(&mut scratch)?;
  let charged = admission.left().saturating_sub(scratch.left());
  let hold = admission.hold(charged).map_err(Refusal::PastAdmission)?;
  Ok((made, hold))
}

/// Charges `count` values of `T` to `admission`.
fn charge_items<T>(admission: &mut Admission, count: usize) -> Result<(), Refusal> {
  admission
    .charge_items::<T>(count)
    .map_err(Refusal::PastAdmission)
}

/// Reserves room for exactly `count` more values in `vec`, or refuses by kind.
fn reserve<T>(vec: &mut Vec<T>, count: usize) -> Result<(), Refusal> {
  vec
    .try_reserve_exact(count)
    .map_err(|_| Refusal::AllocationRefused {
      bytes: to_u64(core::mem::size_of::<T>()).saturating_mul(to_u64(count)),
    })
}

/// Reads a pack held whole, of `format`, finding reference deltas' bases through `index`: refused, beyond what
/// [`Reader`] refuses, for bytes after its trailer.
pub fn read_whole<L: Locate + ?Sized>(
  bytes: &[u8],
  format: ObjectFormat,
  index: &L,
  admission: &mut Admission,
) -> Result<Unpacked, Refusal> {
  let mut reader = Reader::new(format, index);
  let used = reader.read(bytes, admission)?;
  if used < bytes.len() {
    return Err(Refusal::TrailingBytes { at: to_u64(used) });
  }
  reader.finish(admission)
}

/// Holds an index to the objects read from its pack, as `git verify-pack` does once it has inflated them: the same
/// trailer, the same count, and every object's name at its own entry's offset. The index's names are distinct (A-591
/// refuses a duplicate), so with the counts equal each object has exactly its own place.
pub fn check_index(unpacked: &Unpacked, idx: &Idx<'_>) -> Result<(), IndexMismatch> {
  if idx.pack_checksum() != unpacked.checksum {
    return Err(IndexMismatch::Checksum {
      index: idx.pack_checksum(),
      pack: unpacked.checksum,
    });
  }
  if idx.len() != unpacked.objects.len() {
    return Err(IndexMismatch::Count {
      index: to_u64(idx.len()),
      pack: to_u64(unpacked.objects.len()),
    });
  }
  for object in &unpacked.objects {
    let placed = idx.offset_of(&object.id);
    if placed != Some(object.offset) {
      return Err(IndexMismatch::Offset {
        id: object.id,
        pack: object.offset,
        index: placed,
      });
    }
  }
  Ok(())
}

/// One pack entry inflated raw by [`RawPackReader`] without applying deltas or naming objects.
#[derive(Debug)]
pub struct RawEntry {
  /// Pack order position (`0..objects`).
  pub at: usize,
  /// Byte offset where this entry starts in the packfile.
  pub offset: u64,
  /// Stored byte length in the packfile (entry header + compressed stream).
  pub stored: u64,
  /// IEEE CRC32 of the raw entry bytes `[offset, offset + stored)`.
  pub crc: u32,
  /// Parsed entry representation (`Whole(Kind)`, `OfsDelta { base }`, or `RefDelta { base }`).
  pub representation: Representation,
  /// Raw inflated payload: uncompressed object bytes for `Whole`, raw delta instructions for deltas.
  pub payload: Vec<u8>,
  /// `(start, len)` span of the raw zlib stream inside [`RawBatch::compressed_wholes`] when
  /// retained for parallel worker root inflation; `(0, 0)` for deltas or when budget is exceeded.
  pub compressed_range: (usize, usize),
}

/// Bounded batch of raw inflated pack entries emitted by [`RawPackReader`].
#[derive(Debug, Default)]
pub struct RawBatch {
  /// Object count declared by the pack's 12-byte header (present on the first batch after header).
  pub objects_declared: Option<u32>,
  /// Raw inflated entries in exact pack order.
  pub entries: Vec<RawEntry>,
  /// Sum of `entry.payload.len() + size_of::<RawEntry>()` across `entries`.
  pub payload_bytes: u64,
  /// Contiguous raw zlib streams for `Whole` entries captured within the derived root budget.
  pub compressed_wholes: Vec<u8>,
}

impl RawBatch {
  /// Whether this batch carries neither a pack header declaration nor any entries.
  pub fn is_empty(&self) -> bool {
    self.objects_declared.is_none() && self.entries.is_empty()
  }
}

/// Completion state returned by [`RawPackReader::read_raw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawStatus {
  /// Consumed all input bytes; more pack bytes needed.
  NeedMore,
  /// Output batch reached its derived byte cap; flush `out` and continue with remaining bytes.
  BatchFull,
  /// Pack trailer checksum verified at `at`.
  Done {
    /// Verified trailer checksum.
    checksum: ObjectId,
    /// Byte position immediately after the trailer.
    at: u64,
  },
}

/// Progress returned by [`RawPackReader::read_raw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawReadStep {
  /// Input bytes consumed from `bytes`.
  pub consumed: usize,
  /// Whether more input is needed, `out` hit its cap, or the trailer verified.
  pub status: RawStatus,
}

/// Parsed entry header awaiting batch-cap check and payload allocation in [`RawPackReader`].
struct RawEntryReady {
  header: entry::Header,
  began: u64,
  size: usize,
  crc: crc32fast::Hasher,
}

/// Active entry being inflated inside [`RawPackReader`].
struct RawData {
  header: entry::Header,
  began: u64,
  content: Vec<u8>,
  size: usize,
  crc: crc32fast::Hasher,
  compressed: Vec<u8>,
  capture_compressed: bool,
}

/// Stage of [`RawPackReader`].
enum RawStage {
  PackHeader,
  EntryHeader,
  EntryReady(RawEntryReady),
  Data(RawData),
  Trailer,
  Done(ObjectId),
}

/// Result of inspecting [`RawStage::EntryReady`] inside [`RawPackReader::read_raw_bounded`].
enum ReadyStep {
  NotReady,
  BatchFull,
  NeedMore,
  Prepared,
}

/// Structural + payload byte footprint charged for one [`RawEntry`] inside [`RawBatch`], ensuring
/// 0-byte empty blobs still trigger cooperative batch flushes.
fn raw_entry_footprint(payload_len: usize) -> u64 {
  to_u64(payload_len).saturating_add(to_u64(core::mem::size_of::<RawEntry>()))
}

/// Pure streaming pack scanner that parses headers, computes entry CRC32s and pack SHA-1/SHA-256
/// checksums, and inflates raw entry payloads without running delta application or SHA-1DC object
/// naming — suitable for offloading onto a dedicated parked `BulkPool` helper thread or running
/// inline on the exact same seam when `workers == 0` (Wave 12.2, R8).
pub struct RawPackReader {
  format: ObjectFormat,
  checksum: Hasher,
  inflater: crate::store::deflaters::Inflater,
  at: u64,
  stage: RawStage,
  partial: Vec<u8>,
  remaining: u32,
  objects: Option<u32>,
  entries_emitted: usize,
  admission: Admission,
  compressed_budget: u64,
  compressed_retained: u64,
  compressed_scratch: Vec<u8>,
}

impl RawPackReader {
  /// Creates a raw pack scanner bounded by `admission_limit` (enforcing `PACK` record and per-entry
  /// size admissions) and capturing `Whole` compressed streams up to `compressed_budget` bytes.
  pub fn new(format: ObjectFormat, admission_limit: u64, compressed_budget: u64) -> Self {
    Self {
      format,
      checksum: Hasher::pack_checksum(format),
      inflater: crate::store::deflaters::inflater(),
      at: 0,
      stage: RawStage::PackHeader,
      partial: Vec::new(),
      remaining: 0,
      objects: None,
      entries_emitted: 0,
      admission: Admission::new(admission_limit),
      compressed_budget,
      compressed_retained: 0,
      compressed_scratch: Vec::new(),
    }
  }

  /// Whether the pack trailer has been verified.
  pub fn is_done(&self) -> bool {
    matches!(self.stage, RawStage::Done(_))
  }

  /// Detaches this reader's cached zlib inflate state from thread-local retention on drop so
  /// moving a partially advanced reader across OS threads never leaks states into foreign TLS.
  pub fn detach_inflater_cache(&mut self) {
    self.inflater.detach_cache();
  }

  /// Pack bytes consumed so far.
  pub fn bytes_read(&self) -> u64 {
    self.at
  }

  /// Finishes the stream at EOF: returns `Ok((checksum, at))` if the trailer verified, or
  /// `Err((at, Refusal::Truncated { at }))` if the pack ended short.
  pub fn finish_eof(&self) -> Result<(ObjectId, u64), (u64, Refusal)> {
    match self.stage {
      RawStage::Done(checksum) => Ok((checksum, self.at)),
      _ => Err((self.at, Refusal::Truncated { at: self.at })),
    }
  }

  /// Scans `bytes` into `out` until `bytes` ends, `out.payload_bytes` would exceed
  /// `batch_byte_cap.min(self.admission.left())` (flushing before allocating the next entry), or
  /// the trailer verifies. Any refusal is paired with its exact pack byte offset for deterministic
  /// minimum-offset refusal precedence.
  pub fn read_raw(
    &mut self,
    bytes: &[u8],
    out: &mut RawBatch,
    batch_byte_cap: u64,
  ) -> Result<RawReadStep, (u64, Refusal)> {
    self.read_raw_bounded(bytes, out, batch_byte_cap, true)
  }

  /// Like [`Self::read_raw`], with `allow_over_cap_first` controlling whether an empty `out` may
  /// allocate a single entry larger than `batch_byte_cap` (but still `<= self.admission.left()`).
  /// Streaming pumps pass `false` while earlier batches remain un-ingested so a large entry blocks
  /// for byte credits before allocating its payload buffer.
  pub fn read_raw_bounded(
    &mut self,
    bytes: &[u8],
    out: &mut RawBatch,
    batch_byte_cap: u64,
    allow_over_cap_first: bool,
  ) -> Result<RawReadStep, (u64, Refusal)> {
    let mut used = 0usize;
    loop {
      let cap = batch_byte_cap.max(1).min(self.admission.left().max(1));
      if let RawStage::Done(checksum) = self.stage {
        return Ok(RawReadStep {
          consumed: used,
          status: RawStatus::Done {
            checksum,
            at: self.at,
          },
        });
      }
      if !out.entries.is_empty() && out.payload_bytes >= cap {
        return Ok(RawReadStep {
          consumed: used,
          status: RawStatus::BatchFull,
        });
      }
      let rest = bytes.get(used..).unwrap_or_default();
      match self.prepare_ready_entry(out, cap, allow_over_cap_first, rest.is_empty())? {
        ReadyStep::BatchFull => {
          return Ok(RawReadStep {
            consumed: used,
            status: RawStatus::BatchFull,
          });
        }
        ReadyStep::NeedMore => {
          return Ok(RawReadStep {
            consumed: used,
            status: RawStatus::NeedMore,
          });
        }
        ReadyStep::Prepared => continue,
        ReadyStep::NotReady => {}
      }
      if rest.is_empty() {
        return Ok(RawReadStep {
          consumed: used,
          status: RawStatus::NeedMore,
        });
      }
      let Some(took) = self.step_raw(rest, out)? else {
        return Ok(RawReadStep {
          consumed: used,
          status: RawStatus::NeedMore,
        });
      };
      used = used.saturating_add(took);
    }
  }

  /// Handles [`RawStage::EntryReady`]: returns [`ReadyStep::BatchFull`] before allocating payload
  /// bytes when adding the entry would exceed `cap`, waits for data on empty `rest`, or reserves
  /// and transitions into [`RawStage::Data`].
  fn prepare_ready_entry(
    &mut self,
    out: &RawBatch,
    cap: u64,
    allow_over_cap_first: bool,
    rest_empty: bool,
  ) -> Result<ReadyStep, (u64, Refusal)> {
    let RawStage::EntryReady(ready) = &self.stage else {
      return Ok(ReadyStep::NotReady);
    };
    let entry_bytes = raw_entry_footprint(ready.size);
    let over_cap = out.payload_bytes.saturating_add(entry_bytes) > cap;
    if over_cap && (!out.entries.is_empty() || !allow_over_cap_first) {
      return Ok(ReadyStep::BatchFull);
    }
    if rest_empty {
      return Ok(ReadyStep::NeedMore);
    }
    let RawStage::EntryReady(ready) = core::mem::replace(&mut self.stage, RawStage::EntryHeader)
    else {
      return Ok(ReadyStep::NotReady);
    };
    let mut content = Vec::new();
    reserve(&mut content, ready.size).map_err(|r| (ready.began, r))?;
    self
      .inflater
      .state()
      .ok_or((ready.began, Refusal::Inflate { at: ready.began }))?
      .reset(true);
    let mut compressed = core::mem::take(&mut self.compressed_scratch);
    compressed.clear();
    let capture_compressed = matches!(ready.header.representation, Representation::Whole(_))
      && self.compressed_retained < self.compressed_budget;
    self.stage = RawStage::Data(RawData {
      header: ready.header,
      began: ready.began,
      content,
      size: ready.size,
      crc: ready.crc,
      compressed,
      capture_compressed,
    });
    Ok(ReadyStep::Prepared)
  }

  /// Advances one stage of [`RawPackReader`].
  fn step_raw(&mut self, rest: &[u8], out: &mut RawBatch) -> Result<Option<usize>, (u64, Refusal)> {
    match self.stage {
      RawStage::PackHeader => self.raw_pack_header(rest, out).map(Some),
      RawStage::EntryHeader => self.raw_entry_header(rest).map(Some),
      RawStage::EntryReady(_) => Ok(Some(0)),
      RawStage::Data(_) => self.raw_data(rest, out),
      RawStage::Trailer => self.raw_trailer(rest).map(Some),
      RawStage::Done(_) => Ok(None),
    }
  }

  /// Updates the pack checksum and byte cursor by `bytes`.
  fn consume(&mut self, bytes: &[u8]) {
    self.checksum.update(bytes);
    self.at = self.at.saturating_add(to_u64(bytes.len()));
  }

  /// Appends up to `want` bytes of `rest` into `self.partial`.
  fn gather(&mut self, rest: &[u8], want: usize) -> Result<usize, (u64, Refusal)> {
    let take = want.min(rest.len());
    let piece = rest.get(..take).unwrap_or_default();
    self.partial.try_reserve(take).map_err(|_| {
      (
        self.at,
        Refusal::AllocationRefused {
          bytes: to_u64(take),
        },
      )
    })?;
    self.partial.extend_from_slice(piece);
    Ok(take)
  }

  /// Returns `Stage::Trailer` once all entries are read, otherwise `Stage::EntryHeader`.
  fn after_entry(&self) -> RawStage {
    if self.remaining == 0 {
      RawStage::Trailer
    } else {
      RawStage::EntryHeader
    }
  }

  /// Reads the 12-byte pack header and checks record admission, recording `out.objects_declared`
  /// BEFORE `charge_items::<Record>` so a header `PastAdmission` preserves Git's object-count wire
  /// wording identically to [`Reader::pack_header`].
  fn raw_pack_header(&mut self, rest: &[u8], out: &mut RawBatch) -> Result<usize, (u64, Refusal)> {
    let header_len = usize::try_from(PACK_HEADER_LEN).unwrap_or(usize::MAX);
    let take = self.gather(rest, header_len.saturating_sub(self.partial.len()))?;
    let header = pack::read_header(&self.partial).map_err(|r| (0, Refusal::Pack(r)))?;
    self.consume(rest.get(..take).unwrap_or_default());
    let Some(header) = header else {
      return Ok(take);
    };
    self.partial.clear();
    self.objects = Some(header.objects);
    out.objects_declared = Some(header.objects);
    let count = usize::try_from(header.objects).unwrap_or(usize::MAX);
    charge_items::<Record>(&mut self.admission, count).map_err(|r| (self.at, r))?;
    self.remaining = header.objects;
    self.stage = self.after_entry();
    Ok(take)
  }

  /// Reads one entry header, verifies `header.size <= self.admission.left()`, and transitions to
  /// [`RawStage::EntryReady`] without allocating payload bytes until batch-cap checks pass.
  fn raw_entry_header(&mut self, rest: &[u8]) -> Result<usize, (u64, Refusal)> {
    let begun = self.partial.len();
    let longest = entry::longest_header(self.format);
    let take = self.gather(rest, longest.saturating_sub(begun))?;
    let began = self.at.saturating_sub(to_u64(begun));
    let mut scratch = Admission::new(self.admission.left());
    let read = entry::read(&self.partial, began, self.format, &mut scratch)
      .map_err(|r| (began, Refusal::Entry(r)))?;
    let Some((header, len)) = read else {
      self.consume(rest.get(..take).unwrap_or_default());
      return Ok(take);
    };
    let mine = len.saturating_sub(begun);
    self.consume(rest.get(..mine).unwrap_or_default());
    let mut crc = crc32fast::Hasher::new();
    crc.update(self.partial.get(..len).unwrap_or_default());
    self.partial.clear();
    let size = usize::try_from(header.size)
      .map_err(|_| (began, Refusal::AllocationRefused { bytes: header.size }))?;
    self.stage = RawStage::EntryReady(RawEntryReady {
      header,
      began,
      size,
      crc,
    });
    Ok(mine)
  }

  /// Inflates one chunk of the active entry and appends the finished [`RawEntry`] to `out`.
  fn raw_data(&mut self, rest: &[u8], out: &mut RawBatch) -> Result<Option<usize>, (u64, Refusal)> {
    let RawStage::Data(data) = &mut self.stage else {
      return Ok(None);
    };
    let began = data.began;
    let inflater = self
      .inflater
      .state()
      .ok_or((began, Refusal::Inflate { at: began }))?;
    let inflated = inflate_into_vec(
      inflater,
      &mut data.content,
      (began, data.header.size, data.size),
      rest,
    )
    .map_err(|r| (began, r))?;
    let took = usize::try_from(inflated.took).unwrap_or(usize::MAX);
    let piece = rest.get(..took).unwrap_or_default();
    self.checksum.update(piece);
    data.crc.update(piece);
    if data.capture_compressed {
      let next_total = self
        .compressed_retained
        .saturating_add(to_u64(data.compressed.len()))
        .saturating_add(to_u64(piece.len()));
      if next_total <= self.compressed_budget && data.compressed.try_reserve(piece.len()).is_ok() {
        data.compressed.extend_from_slice(piece);
      } else {
        data.capture_compressed = false;
        data.compressed.clear();
      }
    }
    self.at = self.at.saturating_add(inflated.took);
    if !inflated.ended {
      return Ok((took > 0).then_some(took));
    }
    let RawStage::Data(mut data) = core::mem::replace(&mut self.stage, RawStage::EntryHeader)
    else {
      return Ok(Some(took));
    };
    let stored = self.at.saturating_sub(data.began);
    out.entries.try_reserve(1).map_err(|_| {
      (
        data.began,
        Refusal::AllocationRefused {
          bytes: to_u64(core::mem::size_of::<RawEntry>()),
        },
      )
    })?;
    let compressed_range = self.commit_compressed_whole(&mut data, out);
    self.compressed_scratch = data.compressed;
    let at = self.entries_emitted;
    self.entries_emitted = self.entries_emitted.saturating_add(1);
    out.payload_bytes = out
      .payload_bytes
      .saturating_add(raw_entry_footprint(data.content.len()));
    out.entries.push(RawEntry {
      at,
      offset: data.began,
      stored,
      crc: data.crc.finalize(),
      representation: data.header.representation,
      payload: data.content,
      compressed_range,
    });
    self.remaining = self.remaining.saturating_sub(1);
    self.stage = self.after_entry();
    Ok(Some(took))
  }

  /// Appends captured `Whole` compressed bytes into `out.compressed_wholes` when within budget.
  fn commit_compressed_whole(&mut self, data: &mut RawData, out: &mut RawBatch) -> (usize, usize) {
    if !data.capture_compressed || data.compressed.is_empty() {
      data.compressed.clear();
      return (0, 0);
    }
    let len = data.compressed.len();
    let len_u64 = to_u64(len);
    if self.compressed_retained.saturating_add(len_u64) > self.compressed_budget
      || out.compressed_wholes.try_reserve(len).is_err()
    {
      data.compressed.clear();
      return (0, 0);
    }
    let start = out.compressed_wholes.len();
    out.compressed_wholes.extend_from_slice(&data.compressed);
    self.compressed_retained = self.compressed_retained.saturating_add(len_u64);
    data.compressed.clear();
    (start, len)
  }

  /// Reads and verifies the pack trailer checksum.
  fn raw_trailer(&mut self, rest: &[u8]) -> Result<usize, (u64, Refusal)> {
    let take = self.gather(
      rest,
      self.format.raw_len().saturating_sub(self.partial.len()),
    )?;
    self.at = self.at.saturating_add(to_u64(take));
    if self.partial.len() < self.format.raw_len() {
      return Ok(take);
    }
    let trailer_at = self.at;
    let checksum = core::mem::replace(&mut self.checksum, Hasher::pack_checksum(self.format))
      .finish()
      .map_err(|attack| (trailer_at, Refusal::Pack(pack::Refusal::Collision(attack))))?;
    if checksum.as_bytes() != self.partial.as_slice() {
      return Err((trailer_at, Refusal::Pack(pack::Refusal::Checksum)));
    }
    self.partial.clear();
    self.stage = RawStage::Done(checksum);
    Ok(take)
  }
}

/// Inflates one captured compressed zlib stream back to its exact `expected_size` bytes on a
/// worker thread using the thread's reusable [`crate::store::deflaters::Inflater`], looping across
/// zlib steps until `StreamEnd`, refusing overlong output with [`Refusal::LongerThanSize`], and
/// rejecting trailing garbage past `StreamEnd`.
pub fn inflate_compressed_entry(
  zlib: &[u8],
  expected_size: usize,
  at: u64,
) -> Result<Vec<u8>, Refusal> {
  let mut inflater_guard = crate::store::deflaters::inflater();
  let inflater = inflater_guard.state().ok_or(Refusal::Inflate { at })?;
  inflater.reset(true);
  let mut content = Vec::new();
  reserve(&mut content, expected_size)?;
  let mut pos = 0usize;
  loop {
    let slice = zlib.get(pos..).unwrap_or_default();
    let before_len = content.len();
    let inflated = inflate_into_vec(
      inflater,
      &mut content,
      (at, to_u64(expected_size), expected_size),
      slice,
    )?;
    let took = usize::try_from(inflated.took).unwrap_or(usize::MAX);
    pos = pos.saturating_add(took);
    if inflated.ended {
      if pos < zlib.len() {
        return Err(Refusal::TrailingBytes {
          at: at.saturating_add(to_u64(pos)),
        });
      }
      return Ok(content);
    }
    if inflated.took == 0 && content.len() == before_len {
      return Err(Refusal::Truncated { at });
    }
  }
}

/// One delta node inside a self-contained [`DeltaTreeTask`] resolved in topological order on a
/// parallel `BulkPool` or remote-shard worker.
#[derive(Debug)]
pub struct DeltaNode {
  /// Pack order position (`at`) in [`Reader::entries`].
  pub at: usize,
  /// Entry byte offset in the packfile.
  pub offset: u64,
  /// Stored byte length in the packfile.
  pub stored: u64,
  /// IEEE CRC32 of the raw entry bytes `[offset, offset + stored)`.
  pub crc: u32,
  /// Raw inflated delta instructions (moved out of `State::Waiting`).
  pub delta: Vec<u8>,
  /// Index into [`DeltaTreeTask::nodes`] of this node's parent (`None` means parent is the root).
  pub parent_in_tree: Option<usize>,
}

/// Root base object bytes supplied to a parallel [`DeltaTreeTask`].
#[derive(Debug)]
pub enum DeltaTreeRootBytes {
  /// Raw uncompressed base object content (from RAM cache or external thin-pack repository).
  Raw(Vec<u8>),
  /// Captured raw zlib stream + declared uncompressed `size`, inflated on the worker thread.
  Compressed {
    /// Raw zlib stream bytes of the root `Whole` entry.
    zlib: Vec<u8>,
    /// Exact declared uncompressed byte length of the root object.
    size: usize,
  },
}

impl DeltaTreeRootBytes {
  /// Declared uncompressed byte length of the root base object.
  pub fn uncompressed_len(&self) -> u64 {
    match self {
      Self::Raw(bytes) => to_u64(bytes.len()),
      Self::Compressed { size, .. } => to_u64(*size),
    }
  }
}

/// One delta dependency tree extracted from [`Reader`] before attaching its [`DeltaTreeRootBytes`].
#[derive(Debug)]
pub struct ExtractedDeltaTree {
  /// Root entry's pack position (`None` for thin-pack external repository base).
  pub root_at: Option<usize>,
  /// Root entry's pack byte offset (`None` for thin-pack external repository base).
  pub root_offset: Option<u64>,
  /// Root object kind (`Commit`, `Tree`, `Blob`, `Tag`).
  pub root_kind: Kind,
  /// Root object's verified [`ObjectId`].
  pub root_id: ObjectId,
  /// Root object's delta chain depth (`0` for `Whole` or external thin base).
  pub root_depth: u64,
  /// All delta nodes in this tree in topological (parent-before-child) order.
  pub nodes: Vec<DeltaNode>,
  /// Owner-shard admission holds for the extracted raw delta payloads, released once settled or
  /// aborted.
  pub holds: Vec<Hold>,
  /// Total raw delta bytes across `nodes` (LPT scheduling weight).
  pub delta_bytes: u64,
}

/// Self-contained delta dependency tree ready for lock-free parallel worker execution (R2).
#[derive(Debug)]
pub struct DeltaTreeTask {
  /// Object hash format (SHA-1DC or SHA-256).
  pub format: ObjectFormat,
  /// Per-worker [`Admission`] budget for iterative DFS active-ancestor buffers (R3: zero hardcoded
  /// depth limits; supports Git's full `DEPTH_LIMIT = 4095`).
  pub worker_admission: u64,
  /// Room budget for `parse_meta` and `LocalTargetDedup`.
  pub room: u64,
  /// Root entry's pack position (`None` for thin-pack external base).
  pub root_at: Option<usize>,
  /// Root entry's pack offset (`None` for thin-pack external base).
  pub root_offset: Option<u64>,
  /// Root object kind.
  pub root_kind: Kind,
  /// Root object's verified [`ObjectId`].
  pub root_id: ObjectId,
  /// Root object's delta chain depth (`0` for `Whole` or thin base).
  pub root_depth: u64,
  /// Root base content (uncompressed or compressed zlib for worker inflation).
  pub root_bytes: DeltaTreeRootBytes,
  /// Delta nodes in topological (parent-before-child) order.
  pub nodes: Vec<DeltaNode>,
  /// Estimated total compute weight for LPT-heaviest dynamic work-stealing.
  pub weight: u64,
}

/// Outcome of probing external repository bases for thin-pack waiting `REF_DELTA` trees.
#[derive(Debug)]
pub enum OutsideExtract {
  /// Ready thin-pack trees, each paired with its owned external base bytes and admission hold.
  Trees(Vec<(ExtractedDeltaTree, Vec<u8>, Hold)>),
  /// Hit a let-go pack window on an external base; caller must bring back the window and retry.
  Away,
  /// No waiting `REF_DELTA` matched an external repository base.
  None,
}

impl<'index, L: Locate + ?Sized> Reader<'index, L> {
  /// Records the pack header object count from a [`RawPackReader`] batch, charging and reserving
  /// `self.entries` identically to [`Reader::pack_header`].
  pub fn begin_raw(&mut self, objects: u32, admission: &mut Admission) -> Result<(), Refusal> {
    if self.objects.is_some() {
      return Ok(());
    }
    self.objects = Some(objects);
    let count = usize::try_from(objects).unwrap_or(usize::MAX);
    charge_items::<Record>(admission, count)?;
    reserve(&mut self.entries, count)?;
    self.remaining = objects;
    self.stage = self.after_entry();
    Ok(())
  }

  /// Ingests one raw entry from [`RawPackReader`] in pack order: `Whole` entries enter
  /// [`State::PendingName`] and return `Some(Unverified)` for parallel verification; `OfsDelta`
  /// entries validate `BaseNotAnEntry` immediately and enter [`State::Waiting`]; `RefDelta`
  /// entries enter [`State::Waiting`].
  pub fn ingest_raw_entry(
    &mut self,
    entry: RawEntry,
    admission: &mut Admission,
  ) -> Result<Option<Unverified>, Refusal> {
    let hold = admission
      .hold(to_u64(entry.payload.len()))
      .map_err(Refusal::PastAdmission)?;
    let at = self.entries.len();
    let (state, unverified) = match entry.representation {
      Representation::Whole(kind) => (
        State::PendingName(PendingName {
          kind,
          base: PendingBase::Whole,
          depth: 0,
        }),
        Some(Unverified {
          at,
          offset: entry.offset,
          stored: entry.stored,
          crc: entry.crc,
          kind,
          depth: 0,
          content: entry.payload,
          hold,
        }),
      ),
      Representation::OfsDelta { base } => {
        let Some(base_idx) = self.entry_at(base) else {
          admission.release(hold);
          return Err(Refusal::BaseNotAnEntry {
            at: entry.offset,
            base,
          });
        };
        (
          State::Waiting(Waiting {
            delta: entry.payload,
            hold,
            base: Base::Entry(base_idx),
            expected: None,
          }),
          None,
        )
      }
      Representation::RefDelta { base } => {
        let placed = self.index.offset_of(&base);
        let expected = placed.map(|_| base);
        let base_ref = match placed {
          Some(offset) if offset < entry.offset => match self.entry_at(offset) {
            Some(idx) => Base::Entry(idx),
            None => {
              admission.release(hold);
              return Err(Refusal::BaseNotAnEntry {
                at: entry.offset,
                base: offset,
              });
            }
          },
          Some(offset) => Base::Offset(offset),
          None => Base::Id(base),
        };
        (
          State::Waiting(Waiting {
            delta: entry.payload,
            hold,
            base: base_ref,
            expected,
          }),
          None,
        )
      }
    };
    if matches!(state, State::PendingName(_)) {
      self.pending_names = self.pending_names.saturating_add(1);
    }
    self.entries.push(Record {
      offset: entry.offset,
      stored: entry.stored,
      crc: entry.crc,
      state,
    });
    self.remaining = self.remaining.saturating_sub(1);
    self.at = entry.offset.saturating_add(entry.stored);
    self.stage = self.after_entry();
    Ok(unverified)
  }

  /// Marks the pack trailer verified from [`RawPackReader`].
  pub fn complete_raw_trailer(&mut self, checksum: ObjectId, at: u64) {
    self.at = at;
    self.remaining = 0;
    self.stage = Stage::Done(checksum);
  }

  /// Whether any pack entry currently sits in [`State::Waiting`].
  pub fn has_waiting_deltas(&self) -> bool {
    self
      .entries
      .iter()
      .any(|record| matches!(record.state, State::Waiting(_)))
  }

  /// Releases all admission holds still held by [`State::Waiting`] entries on error or teardown.
  pub fn release_waiting_holds(&mut self, admission: &mut Admission) {
    for record in &mut self.entries {
      if matches!(record.state, State::Waiting(_)) {
        let prev = core::mem::replace(&mut record.state, State::PendingDelta);
        if let State::Waiting(waiting) = prev {
          admission.release(waiting.hold);
        }
      }
    }
  }

  /// Returns the deterministic refusal for the earliest remaining [`State::Waiting`] entry in pack
  /// order (`DeltaBaseMissing`, `BaseNotAnEntry`, or `Cycle`), or `None` when none wait.
  pub fn first_unresolved_refusal(&self) -> Option<Refusal> {
    let first = self
      .entries
      .iter()
      .position(|record| matches!(record.state, State::Waiting(_)))?;
    Some(self.unresolved(first))
  }

  /// Returns the pack byte offset of the earliest remaining [`State::Waiting`] external
  /// `REF_DELTA` (`Base::Id`) entry, or `None` when none wait.
  pub fn first_waiting_ref_delta_offset(&self) -> Option<u64> {
    self.entries.iter().find_map(|record| match record.state {
      State::Waiting(Waiting {
        base: Base::Id(_), ..
      }) => Some(record.offset),
      _ => None,
    })
  }

  /// Returns `(kind, id, depth, offset)` for resolved entry `at`, if settled.
  pub fn entry_resolved(&self, at: usize) -> Option<(Kind, ObjectId, u64, u64)> {
    let record = self.entries.get(at)?;
    let State::Resolved(resolved) = &record.state else {
      return None;
    };
    Some((
      resolved.kind,
      resolved.id,
      resolved.chain.map_or(0, |chain| chain.depth),
      record.offset,
    ))
  }

  /// Settles one entry extracted into [`State::PendingDelta`] once its parallel worker DFS
  /// computed its `(kind, id, chain)`.
  pub fn settle_delta_node(
    &mut self,
    at: usize,
    kind: Kind,
    id: ObjectId,
    chain: Chain,
  ) -> Result<(), Refusal> {
    let Some(record) = self.entries.get_mut(at) else {
      return Err(Refusal::UnsettledEntry { at: 0 });
    };
    if !matches!(record.state, State::PendingDelta) {
      return Err(Refusal::UnsettledEntry { at: record.offset });
    }
    record.state = State::Resolved(Resolved {
      kind,
      id,
      chain: Some(chain),
    });
    self.pending_names = self.pending_names.saturating_sub(1);
    Ok(())
  }

  /// Number of pack entries ingested into this reader so far.
  pub fn entries_len(&self) -> usize {
    self.entries.len()
  }

  /// Advances `self.first_waiting_ofs` past any leading entries that are not waiting `OFS_DELTA`
  /// (`Base::Entry`) entries so leading `REF_DELTA` (`Base::Id` / `Base::Offset`) entries never
  /// pin the Pass 2A streaming cursor at `0` (`O(N^2)` scan prevention).
  fn advance_first_waiting_ofs(&mut self) {
    while let Some(record) = self.entries.get(self.first_waiting_ofs) {
      if matches!(
        record.state,
        State::Waiting(Waiting {
          base: Base::Entry(_),
          ..
        })
      ) {
        break;
      }
      self.first_waiting_ofs = self.first_waiting_ofs.saturating_add(1);
    }
  }

  /// Pass 2A: extracts all [`State::Waiting`] `OFS_DELTA` dependency trees rooted at currently
  /// [`State::Resolved`] entries into self-contained [`ExtractedDeltaTree`]s (in ascending root
  /// pack order), moving each extracted entry to [`State::PendingDelta`].
  pub fn extract_ofs_delta_forest(&mut self) -> Result<Vec<ExtractedDeltaTree>, (u64, Refusal)> {
    self.extract_ofs_delta_forest_up_to(usize::MAX)
  }

  /// Streaming Pass 2A: extracts [`State::Waiting`] `OFS_DELTA` dependency trees whose nodes lie
  /// strictly before `limit_at` and are rooted at currently [`State::Resolved`] entries, using
  /// `first_waiting_ofs` so repeated streaming waves stay O(new_entries) instead of O(N^2).
  /// Plans read-only before mutating `self.entries`, so validation or allocation errors leave zero
  /// entries mutated and zero holds leaked.
  pub fn extract_ofs_delta_forest_up_to(
    &mut self,
    limit_at: usize,
  ) -> Result<Vec<ExtractedDeltaTree>, (u64, Refusal)> {
    self.advance_first_waiting_ofs();
    let start = self.first_waiting_ofs;
    let end = limit_at.min(self.entries.len());
    if start >= end {
      return Ok(Vec::new());
    }
    let mut forest = InPackForest::try_new(start, end).map_err(|r| (0, r))?;
    for at in start..end {
      let Some((parent_idx, expected, offset)) = self.waiting_entry_base(at) else {
        continue;
      };
      if let Some(parent) = self.locate_ofs_parent(parent_idx, expected, offset, &mut forest)? {
        forest
          .plan_node(at, parent.tree_idx, parent.node_in_tree)
          .map_err(|r| (offset, r))?;
      }
    }
    let trees = self.commit_in_pack_forest(forest).map_err(|r| (0, r))?;
    self.advance_first_waiting_ofs();
    Ok(trees)
  }

  /// Pass 2B (in-pack): extracts all [`State::Waiting`] `REF_DELTA` entries whose `Base::Id`
  /// matches a currently [`State::Resolved`] in-pack entry, together with every waiting `OFS_DELTA`
  /// descendant in their subtrees (handling mixed `REF_DELTA -> OFS_DELTA` chains in one pass).
  /// Plans read-only before mutating `self.entries` so errors leave zero entries mutated or holds
  /// leaked.
  pub fn extract_ref_delta_forest(&mut self) -> Result<Vec<ExtractedDeltaTree>, (u64, Refusal)> {
    let len = self.entries.len();
    let mut resolved_by_id: HashMap<ObjectId, usize> = HashMap::new();
    for (at, record) in self.entries.iter().enumerate() {
      if let State::Resolved(resolved) = &record.state
        && !resolved_by_id.contains_key(&resolved.id)
      {
        resolved_by_id.try_reserve(1).map_err(|_| {
          (
            0,
            Refusal::AllocationRefused {
              bytes: to_u64(core::mem::size_of::<(ObjectId, usize)>()),
            },
          )
        })?;
        resolved_by_id.insert(resolved.id, at);
      }
    }
    let mut forest = InPackForest::try_new(0, len).map_err(|r| (0, r))?;
    for at in 0..len {
      let Some(parent) = self.match_ref_or_descendant(at, &resolved_by_id, &mut forest)? else {
        continue;
      };
      let offset = self.entries.get(at).map_or(0, |r| r.offset);
      forest
        .plan_node(at, parent.tree_idx, parent.node_in_tree)
        .map_err(|r| (offset, r))?;
    }
    self.commit_in_pack_forest(forest).map_err(|r| (0, r))
  }

  /// Reserves destination buffers fallibly and commits all planned waiting entries into `forest`.
  fn commit_in_pack_forest(
    &mut self,
    mut forest: InPackForest,
  ) -> Result<Vec<ExtractedDeltaTree>, Refusal> {
    for (tree, &count) in forest.trees.iter_mut().zip(&forest.tree_counts) {
      reserve(&mut tree.nodes, count)?;
      reserve(&mut tree.holds, count)?;
    }
    for (at, tree_idx, parent_in_tree) in forest.planned {
      let _ = self.move_waiting_into_tree(at, parent_in_tree, &mut forest.trees, tree_idx);
    }
    Ok(forest.trees)
  }

  /// Pass 2B (thin pack external bases): probes `outside` for waiting `Base::Id` entries,
  /// extracting each matched external base together with its `REF_DELTA` children and all waiting
  /// `OFS_DELTA` descendants in admission-budgeted waves that preserve target-reconstruction
  /// headroom. Stops cleanly as a partial wave on `Away`, `PastAdmission`, or wave budget once at
  /// least one tree matched (without calling `stopped.waits`), releases all acquired base holds on
  /// any error, and leaves `self.entries` untouched until commit succeeds.
  ///
  /// Note: `outside.object` may note a pending away window in a write-once `Waits` slot before
  /// returning a partial-wave `StopWave` (`OutsideExtract::Trees`), so callers receiving any
  /// non-`Away` outcome must clear their `Waits` slot before probing another window.
  pub fn extract_outside_delta_forest<O: Outside + ?Sized>(
    &mut self,
    outside: &O,
    admission: &mut Admission,
    stopped: &mut WaitOnce<(usize, u64)>,
  ) -> Result<OutsideExtract, (u64, Refusal)> {
    let len = self.entries.len();
    let mut forest = OutsideForest::try_new(len, admission.left()).map_err(|r| (0, r))?;
    let mut saw_away = false;
    for at in 0..len {
      match self.match_outside_or_descendant(at, outside, (admission, stopped), &mut forest) {
        Ok(OutsideStep::Matched(parent, target_bytes)) => {
          stopped.answered();
          let offset = self.entries.get(at).map_or(0, |r| r.offset);
          if let Err(refusal) =
            forest.plan_node(at, parent.tree_idx, parent.node_in_tree, target_bytes)
          {
            forest.release_base_holds(admission);
            return Err((offset, refusal));
          }
        }
        Ok(OutsideStep::Away) => {
          saw_away = true;
          break;
        }
        Ok(OutsideStep::StopWave) => break,
        Ok(OutsideStep::Skip) => {}
        Err(err) => {
          forest.release_base_holds(admission);
          return Err(err);
        }
      }
    }
    if forest.trees.is_empty() {
      return Ok(if saw_away {
        OutsideExtract::Away
      } else {
        OutsideExtract::None
      });
    }
    match self.commit_outside_forest(forest, admission) {
      Ok(trees) => {
        self.used_outside = true;
        Ok(OutsideExtract::Trees(trees))
      }
      Err(refusal) => Err((0, refusal)),
    }
  }

  /// Reserves destination buffers fallibly and commits all planned thin-pack entries into `forest`,
  /// releasing every acquired `base_hold` if reservation fails.
  fn commit_outside_forest(
    &mut self,
    mut forest: OutsideForest,
    admission: &mut Admission,
  ) -> Result<Vec<(ExtractedDeltaTree, Vec<u8>, Hold)>, Refusal> {
    for ((tree, _, _), &count) in forest.trees.iter_mut().zip(&forest.tree_counts) {
      if let Err(refusal) =
        reserve(&mut tree.nodes, count).and_then(|()| reserve(&mut tree.holds, count))
      {
        forest.release_base_holds(admission);
        return Err(refusal);
      }
    }
    for (at, tree_idx, parent_in_tree) in forest.planned {
      if let Some((tree, _, _)) = forest.trees.get_mut(tree_idx) {
        let _ = self.move_waiting_into_single_tree(at, parent_in_tree, tree);
      }
    }
    Ok(forest.trees)
  }

  /// Returns `(base_idx, expected, offset)` if entry `at` is `State::Waiting` with `Base::Entry`.
  fn waiting_entry_base(&self, at: usize) -> Option<(usize, Option<ObjectId>, u64)> {
    let record = self.entries.get(at)?;
    let State::Waiting(waiting) = &record.state else {
      return None;
    };
    let Base::Entry(base_idx) = waiting.base else {
      return None;
    };
    Some((base_idx, waiting.expected, record.offset))
  }

  /// Locates or creates the [`ExtractedDeltaTree`] for an `OFS_DELTA` targeting `parent_idx`.
  fn locate_ofs_parent(
    &self,
    parent_idx: usize,
    expected: Option<ObjectId>,
    offset: u64,
    forest: &mut InPackForest,
  ) -> Result<Option<TreeParent>, (u64, Refusal)> {
    if let Some((tree_idx, parent_node_idx)) = forest.get_node(parent_idx) {
      if expected.is_some() {
        return Ok(None);
      }
      return Ok(Some(TreeParent {
        tree_idx,
        node_in_tree: Some(parent_node_idx),
      }));
    }
    let Some(Record {
      offset: root_offset,
      state: State::Resolved(resolved),
      ..
    }) = self.entries.get(parent_idx)
    else {
      return Ok(None);
    };
    if let Some(name) = expected
      && name != resolved.id
    {
      return Err((
        offset,
        Refusal::BaseMisplaced {
          at: offset,
          base: name,
          found: resolved.id,
        },
      ));
    }
    let tree_idx = forest
      .ensure_root(parent_idx, *root_offset, *resolved)
      .map_err(|r| (offset, r))?;
    Ok(Some(TreeParent {
      tree_idx,
      node_in_tree: None,
    }))
  }

  /// Matches entry `at` against either a resolved in-pack `Base::Id` root or an already-extracted
  /// `Base::Entry` descendant during Pass 2B.
  fn match_ref_or_descendant(
    &self,
    at: usize,
    resolved_by_id: &HashMap<ObjectId, usize>,
    forest: &mut InPackForest,
  ) -> Result<Option<TreeParent>, (u64, Refusal)> {
    let Some(record) = self.entries.get(at) else {
      return Ok(None);
    };
    let State::Waiting(waiting) = &record.state else {
      return Ok(None);
    };
    match waiting.base {
      Base::Entry(parent_idx) => {
        self.locate_ofs_parent(parent_idx, waiting.expected, record.offset, forest)
      }
      Base::Offset(base_offset) => {
        let Some(parent_idx) = self.entry_at(base_offset) else {
          return Err((
            record.offset,
            Refusal::BaseNotAnEntry {
              at: record.offset,
              base: base_offset,
            },
          ));
        };
        self.locate_ofs_parent(parent_idx, waiting.expected, record.offset, forest)
      }
      Base::Id(base_id) => {
        let Some(&root_idx) = resolved_by_id.get(&base_id) else {
          return Ok(None);
        };
        let Some(Record {
          offset: root_offset,
          state: State::Resolved(resolved),
          ..
        }) = self.entries.get(root_idx)
        else {
          return Ok(None);
        };
        let tree_idx = forest
          .ensure_root(root_idx, *root_offset, *resolved)
          .map_err(|r| (record.offset, r))?;
        Ok(Some(TreeParent {
          tree_idx,
          node_in_tree: None,
        }))
      }
    }
  }

  /// Matches entry `at` against an external thin-pack base or an already-extracted descendant.
  fn match_outside_or_descendant<O: Outside + ?Sized>(
    &self,
    at: usize,
    outside: &O,
    (admission, stopped): (&mut Admission, &mut WaitOnce<(usize, u64)>),
    forest: &mut OutsideForest,
  ) -> Result<OutsideStep, (u64, Refusal)> {
    let Some(record) = self.entries.get(at) else {
      return Ok(OutsideStep::Skip);
    };
    let State::Waiting(waiting) = &record.state else {
      return Ok(OutsideStep::Skip);
    };
    let target_bytes = delta_declared_target(&waiting.delta);
    match waiting.base {
      Base::Entry(parent_idx) => {
        if waiting.expected.is_some() {
          return Ok(OutsideStep::Skip);
        }
        let Some(&(tree_idx, parent_node_idx)) =
          forest.root_of.get(parent_idx).and_then(Option::as_ref)
        else {
          return Ok(OutsideStep::Skip);
        };
        let next_tree_need =
          forest.speculate_tree_worker_need(tree_idx, Some(parent_node_idx), target_bytes);
        if next_tree_need > admission.left() {
          return Ok(OutsideStep::StopWave);
        }
        Ok(OutsideStep::Matched(
          TreeParent {
            tree_idx,
            node_in_tree: Some(parent_node_idx),
          },
          target_bytes,
        ))
      }
      Base::Offset(_) => Ok(OutsideStep::Skip),
      Base::Id(base_id) => self.match_outside_id_base(
        (at, record.offset, base_id, target_bytes),
        outside,
        (admission, stopped),
        forest,
      ),
    }
  }

  /// Resolves a waiting `Base::Id` entry against `outside` while honoring wave admission budgets.
  fn match_outside_id_base<O: Outside + ?Sized>(
    &self,
    (at, offset, base_id, target_bytes): (usize, u64, ObjectId, u64),
    outside: &O,
    (admission, stopped): (&mut Admission, &mut WaitOnce<(usize, u64)>),
    forest: &mut OutsideForest,
  ) -> Result<OutsideStep, (u64, Refusal)> {
    if let Some(&tree_idx) = forest.id_to_tree.get(&base_id) {
      let next_tree_need = forest.speculate_tree_worker_need(tree_idx, None, target_bytes);
      if next_tree_need > admission.left() {
        return Ok(OutsideStep::StopWave);
      }
      return Ok(OutsideStep::Matched(
        TreeParent {
          tree_idx,
          node_in_tree: None,
        },
        target_bytes,
      ));
    }
    let Some((kind, content)) = outside.object(&base_id) else {
      return Ok(classify_missing_outside(
        at,
        outside.away(),
        !forest.trees.is_empty(),
        stopped,
      ));
    };
    let content_len = to_u64(content.len());
    if !forest.can_add_root(content_len, target_bytes, admission.left()) {
      return Ok(OutsideStep::StopWave);
    }
    let (owned, hold) = match held_while(admission, |admission| {
      admission
        .charge(content_len)
        .map_err(Refusal::PastAdmission)?;
      let mut buf = Vec::new();
      reserve(&mut buf, content.len())?;
      buf.extend_from_slice(content);
      Ok(buf)
    }) {
      Ok(pair) => pair,
      Err(Refusal::PastAdmission(_)) if !forest.trees.is_empty() => {
        return Ok(OutsideStep::StopWave);
      }
      Err(refusal) => return Err((offset, refusal)),
    };
    let tree_idx = forest
      .insert_root(base_id, kind, owned, hold, admission)
      .map_err(|r| (offset, r))?;
    Ok(OutsideStep::Matched(
      TreeParent {
        tree_idx,
        node_in_tree: None,
      },
      target_bytes,
    ))
  }

  /// Moves entry `at` from `State::Waiting` to `State::PendingDelta` inside `trees[tree_idx]`.
  fn move_waiting_into_tree(
    &mut self,
    at: usize,
    parent_in_tree: Option<usize>,
    trees: &mut [ExtractedDeltaTree],
    tree_idx: usize,
  ) -> usize {
    let Some(tree) = trees.get_mut(tree_idx) else {
      return 0;
    };
    self.move_waiting_into_single_tree(at, parent_in_tree, tree)
  }

  /// Moves entry `at` from `State::Waiting` to `State::PendingDelta` inside `tree`.
  fn move_waiting_into_single_tree(
    &mut self,
    at: usize,
    parent_in_tree: Option<usize>,
    tree: &mut ExtractedDeltaTree,
  ) -> usize {
    let Some(record) = self.entries.get_mut(at) else {
      return 0;
    };
    let (offset, stored, crc) = (record.offset, record.stored, record.crc);
    let prev = core::mem::replace(&mut record.state, State::PendingDelta);
    let State::Waiting(waiting) = prev else {
      record.state = prev;
      return 0;
    };
    self.pending_names = self.pending_names.saturating_add(1);
    let node_idx = tree.nodes.len();
    tree.delta_bytes = tree.delta_bytes.saturating_add(to_u64(waiting.delta.len()));
    tree.holds.push(waiting.hold);
    tree.nodes.push(DeltaNode {
      at,
      offset,
      stored,
      crc,
      delta: waiting.delta,
      parent_in_tree,
    });
    node_idx
  }
}

/// Derived: maximum share of remaining admission (`1 / 2`) an external-base wave may hold in
/// base buffers once at least one tree is queued, preserving at least half of admission for
/// parallel worker target reconstruction (`extract_outside_delta_forest`, R3).
const OUTSIDE_WAVE_BASE_DIVISOR: u64 = 2;

/// Reads the declared uncompressed target byte length from a raw delta header (`0` if malformed).
fn delta_declared_target(delta: &[u8]) -> u64 {
  crate::delta::sizes(delta).map_or(0, |(sizes, _)| sizes.target)
}

/// Classifies a missing external base in [`Reader::match_outside_or_descendant`]: returns
/// [`OutsideStep::StopWave`] without consuming `stopped` when earlier trees are already queued,
/// otherwise registers `(at, away)` in `stopped` to request a single window bring-back.
fn classify_missing_outside(
  at: usize,
  away: Option<u64>,
  has_trees: bool,
  stopped: &mut WaitOnce<(usize, u64)>,
) -> OutsideStep {
  let Some(away) = away else {
    return OutsideStep::Skip;
  };
  if has_trees {
    return OutsideStep::StopWave;
  }
  if stopped.waits(Some((at, away))) {
    OutsideStep::Away
  } else {
    OutsideStep::Skip
  }
}

/// Resolved parent position inside an extracted delta forest.
#[derive(Clone, Copy)]
struct TreeParent {
  tree_idx: usize,
  node_in_tree: Option<usize>,
}

/// Builder state for extracting in-pack rooted `OFS_DELTA` / `REF_DELTA` forests over `[base, end)`.
struct InPackForest {
  base: usize,
  root_of: Vec<Option<(usize, usize)>>,
  root_to_tree: HashMap<usize, usize, EntryIndexBuildHasher>,
  trees: Vec<ExtractedDeltaTree>,
  tree_counts: Vec<usize>,
  planned: Vec<(usize, usize, Option<usize>)>,
}

impl InPackForest {
  fn try_new(start: usize, end: usize) -> Result<Self, Refusal> {
    let span = end.saturating_sub(start);
    let mut root_of = Vec::new();
    reserve(&mut root_of, span)?;
    root_of.resize(span, None);
    Ok(Self {
      base: start,
      root_of,
      root_to_tree: HashMap::default(),
      trees: Vec::new(),
      tree_counts: Vec::new(),
      planned: Vec::new(),
    })
  }

  fn get_node(&self, at: usize) -> Option<(usize, usize)> {
    let rel = at.checked_sub(self.base)?;
    self.root_of.get(rel).copied().flatten()
  }

  fn plan_node(
    &mut self,
    at: usize,
    tree_idx: usize,
    parent_in_tree: Option<usize>,
  ) -> Result<(), Refusal> {
    let node_idx = self.tree_counts.get(tree_idx).copied().unwrap_or(0);
    if let Some(count) = self.tree_counts.get_mut(tree_idx) {
      *count = count.saturating_add(1);
    }
    self
      .planned
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<(usize, usize, Option<usize>)>()),
      })?;
    self.planned.push((at, tree_idx, parent_in_tree));
    if let Some(rel) = at.checked_sub(self.base)
      && let Some(slot) = self.root_of.get_mut(rel)
    {
      *slot = Some((tree_idx, node_idx));
    }
    Ok(())
  }

  fn ensure_root(
    &mut self,
    root_idx: usize,
    root_offset: u64,
    resolved: Resolved,
  ) -> Result<usize, Refusal> {
    if let Some(&existing) = self.root_to_tree.get(&root_idx) {
      return Ok(existing);
    }
    self
      .root_to_tree
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<(usize, usize)>()),
      })?;
    self
      .tree_counts
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<usize>()),
      })?;
    self
      .trees
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<ExtractedDeltaTree>()),
      })?;
    let idx = self.trees.len();
    self.root_to_tree.insert(root_idx, idx);
    self.tree_counts.push(0);
    self.trees.push(ExtractedDeltaTree {
      root_at: Some(root_idx),
      root_offset: Some(root_offset),
      root_kind: resolved.kind,
      root_id: resolved.id,
      root_depth: resolved.chain.map_or(0, |chain| chain.depth),
      nodes: Vec::new(),
      holds: Vec::new(),
      delta_bytes: 0,
    });
    Ok(idx)
  }
}

/// Cached bottom-up DFS buffer and frame peaks for one node inside an [`OutsideTreeStats`].
struct OutsideNodeStats {
  parent: Option<usize>,
  target: u64,
  prev_max_buf: u64,
  prev_max_frames: usize,
  last_child: Option<usize>,
  sub_buf: u64,
  sub_frames: usize,
}

/// Incremental exact O(depth) tracker of `(peak_buffers, peak_frames)` for one `Raw`-rooted tree
/// in [`OutsideForest`], matching [`crate::receive::VerifiedDeltaTree::min_worker_admission`] 1:1
/// across arbitrary branching topologies and sibling arrival orders.
struct OutsideTreeStats {
  nodes: Vec<OutsideNodeStats>,
  root_prev_max_buf: u64,
  root_prev_max_frames: usize,
  root_last_child: Option<usize>,
  peak_buffers: u64,
  peak_frames: usize,
}

impl OutsideTreeStats {
  fn new() -> Self {
    Self {
      nodes: Vec::new(),
      root_prev_max_buf: 0,
      root_prev_max_frames: 0,
      root_last_child: None,
      peak_buffers: 0,
      peak_frames: 1,
    }
  }

  /// Current exact minimum `worker_admission` for this `Raw`-rooted tree.
  fn worker_need(&self) -> u64 {
    crate::receive::VerifiedDeltaTree::worker_admission_for_shape(
      self.nodes.len(),
      self.peak_buffers,
      self.peak_frames,
      0,
    )
  }

  /// Exact minimum `worker_admission` if one new leaf node `(parent, target)` is appended.
  fn speculate_worker_need(&self, parent: Option<usize>, target: u64) -> u64 {
    let (peak_buffers, peak_frames) = self.speculate_peaks(parent, target);
    crate::receive::VerifiedDeltaTree::worker_admission_for_shape(
      self.nodes.len().saturating_add(1),
      peak_buffers,
      peak_frames,
      0,
    )
  }

  /// Computes `(peak_buffers, peak_frames)` if a leaf `(parent, target)` is appended without
  /// mutating `self`.
  fn speculate_peaks(&self, parent: Option<usize>, target: u64) -> (u64, usize) {
    let Some(p_idx) = parent else {
      let (prev_buf, prev_frames) = self.promoted_root_prev();
      return (prev_buf.max(target), prev_frames.max(1));
    };
    let Some((mut cur_buf, mut cur_frames, mut anc)) = self.speculate_parent(p_idx, target) else {
      return (self.peak_buffers.max(target), self.peak_frames);
    };
    let mut child_idx = p_idx;
    while let Some(a_idx) = anc {
      let Some((next_buf, next_frames, changed, next_anc)) =
        self.speculate_ancestor(a_idx, child_idx, cur_buf, cur_frames)
      else {
        break;
      };
      if !changed {
        return (self.peak_buffers, self.peak_frames);
      }
      cur_buf = next_buf;
      cur_frames = next_frames;
      child_idx = a_idx;
      anc = next_anc;
    }
    self.speculate_root_from_child(child_idx, cur_buf, cur_frames)
  }

  fn promoted_root_prev(&self) -> (u64, usize) {
    let Some(old) = self.root_last_child.and_then(|idx| self.nodes.get(idx)) else {
      return (0, 0);
    };
    (
      self.root_prev_max_buf.max(old.sub_buf),
      self
        .root_prev_max_frames
        .max(old.sub_frames.saturating_add(1)),
    )
  }

  fn speculate_parent(&self, p_idx: usize, target: u64) -> Option<(u64, usize, Option<usize>)> {
    let parent = self.nodes.get(p_idx)?;
    let (prev_buf, prev_frames) = match parent.last_child.and_then(|idx| self.nodes.get(idx)) {
      Some(old) => (
        parent.prev_max_buf.max(old.sub_buf),
        parent.prev_max_frames.max(old.sub_frames.saturating_add(1)),
      ),
      None => (0, 0),
    };
    let cur_buf = parent.target.saturating_add(prev_buf.max(target));
    Some((cur_buf, prev_frames.max(1), parent.parent))
  }

  fn speculate_ancestor(
    &self,
    a_idx: usize,
    child_idx: usize,
    child_buf: u64,
    child_frames: usize,
  ) -> Option<(u64, usize, bool, Option<usize>)> {
    let anc = self.nodes.get(a_idx)?;
    let (next_buf, next_frames) = if anc.last_child == Some(child_idx) {
      let child_target = self.nodes.get(child_idx).map_or(0, |node| node.target);
      (
        anc
          .target
          .saturating_add(anc.prev_max_buf.max(child_target))
          .max(child_buf),
        anc.prev_max_frames.max(child_frames).max(1),
      )
    } else {
      let eff_buf = anc.prev_max_buf.max(child_buf);
      let eff_frames = anc.prev_max_frames.max(child_frames.saturating_add(1));
      let (lc_target, lc_buf, lc_frames) = self.node_triplet(anc.last_child);
      (
        anc
          .target
          .saturating_add(eff_buf.max(lc_target))
          .max(lc_buf),
        eff_frames.max(lc_frames).max(1),
      )
    };
    let changed = next_buf != anc.sub_buf || next_frames != anc.sub_frames;
    Some((next_buf, next_frames, changed, anc.parent))
  }

  fn speculate_root_from_child(
    &self,
    child_idx: usize,
    child_buf: u64,
    child_frames: usize,
  ) -> (u64, usize) {
    if self.root_last_child == Some(child_idx) {
      return (
        self.root_prev_max_buf.max(child_buf),
        self.root_prev_max_frames.max(child_frames).max(1),
      );
    }
    let eff_buf = self.root_prev_max_buf.max(child_buf);
    let eff_frames = self
      .root_prev_max_frames
      .max(child_frames.saturating_add(1));
    let (_, lc_buf, lc_frames) = self.node_triplet(self.root_last_child);
    (eff_buf.max(lc_buf), eff_frames.max(lc_frames).max(1))
  }

  fn node_triplet(&self, idx: Option<usize>) -> (u64, u64, usize) {
    idx
      .and_then(|pos| self.nodes.get(pos))
      .map_or((0, 0, 0), |node| {
        (node.target, node.sub_buf, node.sub_frames)
      })
  }

  /// Appends one leaf node `(parent, target)` fallibly and updates cached peaks up to the root.
  fn try_push_node(&mut self, parent: Option<usize>, target: u64) -> Result<(), Refusal> {
    self
      .nodes
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<OutsideNodeStats>()),
      })?;
    let new_idx = self.nodes.len();
    self.nodes.push(OutsideNodeStats {
      parent,
      target,
      prev_max_buf: 0,
      prev_max_frames: 0,
      last_child: None,
      sub_buf: target,
      sub_frames: 0,
    });
    let Some(p_idx) = parent else {
      let (prev_buf, prev_frames) = self.promoted_root_prev();
      self.root_prev_max_buf = prev_buf;
      self.root_prev_max_frames = prev_frames;
      self.root_last_child = Some(new_idx);
      self.peak_buffers = prev_buf.max(target);
      self.peak_frames = prev_frames.max(1);
      return Ok(());
    };
    let old_last = self.nodes.get(p_idx).and_then(|node| node.last_child);
    let (_, old_buf, old_frames) = self.node_triplet(old_last);
    if let Some(node) = self.nodes.get_mut(p_idx) {
      if old_last.is_some() {
        node.prev_max_buf = node.prev_max_buf.max(old_buf);
        node.prev_max_frames = node.prev_max_frames.max(old_frames.saturating_add(1));
      }
      node.last_child = Some(new_idx);
      node.sub_buf = node.target.saturating_add(node.prev_max_buf.max(target));
      node.sub_frames = node.prev_max_frames.max(1);
    }
    self.propagate_from(p_idx);
    Ok(())
  }

  fn propagate_from(&mut self, mut child_idx: usize) {
    while let Some(a_idx) = self.nodes.get(child_idx).and_then(|node| node.parent) {
      if !self.update_ancestor(a_idx, child_idx) {
        return;
      }
      child_idx = a_idx;
    }
    self.update_root_from_child(child_idx);
  }

  fn update_ancestor(&mut self, a_idx: usize, child_idx: usize) -> bool {
    let (child_target, child_buf, child_frames) = self.node_triplet(Some(child_idx));
    let last_child = self.nodes.get(a_idx).and_then(|anc| anc.last_child);
    let (lc_target, lc_buf, lc_frames) = self.node_triplet(last_child);
    let Some(anc) = self.nodes.get_mut(a_idx) else {
      return false;
    };
    let (next_buf, next_frames) = if last_child == Some(child_idx) {
      (
        anc
          .target
          .saturating_add(anc.prev_max_buf.max(child_target))
          .max(child_buf),
        anc.prev_max_frames.max(child_frames).max(1),
      )
    } else {
      anc.prev_max_buf = anc.prev_max_buf.max(child_buf);
      anc.prev_max_frames = anc.prev_max_frames.max(child_frames.saturating_add(1));
      (
        anc
          .target
          .saturating_add(anc.prev_max_buf.max(lc_target))
          .max(lc_buf),
        anc.prev_max_frames.max(lc_frames).max(1),
      )
    };
    if next_buf == anc.sub_buf && next_frames == anc.sub_frames {
      return false;
    }
    anc.sub_buf = next_buf;
    anc.sub_frames = next_frames;
    true
  }

  fn update_root_from_child(&mut self, child_idx: usize) {
    let (_, child_buf, child_frames) = self.node_triplet(Some(child_idx));
    if self.root_last_child == Some(child_idx) {
      self.peak_buffers = self.root_prev_max_buf.max(child_buf);
      self.peak_frames = self.root_prev_max_frames.max(child_frames).max(1);
      return;
    }
    self.root_prev_max_buf = self.root_prev_max_buf.max(child_buf);
    self.root_prev_max_frames = self
      .root_prev_max_frames
      .max(child_frames.saturating_add(1));
    let (_, lc_buf, lc_frames) = self.node_triplet(self.root_last_child);
    self.peak_buffers = self.root_prev_max_buf.max(lc_buf);
    self.peak_frames = self.root_prev_max_frames.max(lc_frames).max(1);
  }
}

/// Builder state for extracting external-base (thin-pack) `REF_DELTA` forests in admission-bounded
/// waves that retain exact worker-admission headroom (`VerifiedDeltaTree::min_worker_admission`)
/// for parallel workers.
struct OutsideForest {
  root_of: Vec<Option<(usize, usize)>>,
  id_to_tree: HashMap<ObjectId, usize>,
  trees: Vec<(ExtractedDeltaTree, Vec<u8>, Hold)>,
  tree_counts: Vec<usize>,
  tree_stats: Vec<OutsideTreeStats>,
  planned: Vec<(usize, usize, Option<usize>)>,
  wave_base_cap: u64,
  base_bytes: u64,
  peak_worker_need: u64,
}

impl OutsideForest {
  fn try_new(entry_count: usize, admission_left: u64) -> Result<Self, Refusal> {
    let mut root_of = Vec::new();
    reserve(&mut root_of, entry_count)?;
    root_of.resize(entry_count, None);
    let wave_base_cap = admission_left
      .checked_div(OUTSIDE_WAVE_BASE_DIVISOR)
      .unwrap_or(0);
    Ok(Self {
      root_of,
      id_to_tree: HashMap::new(),
      trees: Vec::new(),
      tree_counts: Vec::new(),
      tree_stats: Vec::new(),
      planned: Vec::new(),
      wave_base_cap,
      base_bytes: 0,
      peak_worker_need: 0,
    })
  }

  /// Whether adding a new external base of `base_len` bytes (with immediate child target
  /// `target_bytes`) still fits within the wave's base share while preserving exact worker
  /// admission headroom (`VerifiedDeltaTree::min_worker_admission`) for every tree in the wave.
  /// Always permits the first root (`self.trees.is_empty()`) so a single valid large base runs.
  fn can_add_root(&self, base_len: u64, target_bytes: u64, admission_left: u64) -> bool {
    if self.trees.is_empty() {
      return true;
    }
    let new_tree_need =
      crate::receive::VerifiedDeltaTree::worker_admission_for_shape(1, target_bytes, 1, 0);
    let next_bases = self.base_bytes.saturating_add(base_len);
    let next_peak = self.peak_worker_need.max(new_tree_need);
    next_bases <= self.wave_base_cap && admission_left.saturating_sub(base_len) >= next_peak
  }

  /// Exact `min_worker_admission` tree `tree_idx` would require after appending `(parent, target)`.
  fn speculate_tree_worker_need(
    &self,
    tree_idx: usize,
    parent_in_tree: Option<usize>,
    target_bytes: u64,
  ) -> u64 {
    self.tree_stats.get(tree_idx).map_or(0, |stats| {
      stats.speculate_worker_need(parent_in_tree, target_bytes)
    })
  }

  fn plan_node(
    &mut self,
    at: usize,
    tree_idx: usize,
    parent_in_tree: Option<usize>,
    target_bytes: u64,
  ) -> Result<(), Refusal> {
    self
      .planned
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<(usize, usize, Option<usize>)>()),
      })?;
    if let Some(stats) = self.tree_stats.get_mut(tree_idx) {
      stats.try_push_node(parent_in_tree, target_bytes)?;
      self.peak_worker_need = self.peak_worker_need.max(stats.worker_need());
    }
    let node_idx = self.tree_counts.get(tree_idx).copied().unwrap_or(0);
    if let Some(count) = self.tree_counts.get_mut(tree_idx) {
      *count = count.saturating_add(1);
    }
    self.planned.push((at, tree_idx, parent_in_tree));
    if let Some(slot) = self.root_of.get_mut(at) {
      *slot = Some((tree_idx, node_idx));
    }
    Ok(())
  }

  fn insert_root(
    &mut self,
    base_id: ObjectId,
    kind: Kind,
    owned: Vec<u8>,
    hold: Hold,
    admission: &mut Admission,
  ) -> Result<usize, Refusal> {
    if let Err(refusal) = self.reserve_root_slots() {
      admission.release(hold);
      return Err(refusal);
    }
    let idx = self.trees.len();
    self.base_bytes = self.base_bytes.saturating_add(to_u64(owned.len()));
    self.id_to_tree.insert(base_id, idx);
    self.tree_counts.push(0);
    self.tree_stats.push(OutsideTreeStats::new());
    self.trees.push((
      ExtractedDeltaTree {
        root_at: None,
        root_offset: None,
        root_kind: kind,
        root_id: base_id,
        root_depth: 0,
        nodes: Vec::new(),
        holds: Vec::new(),
        delta_bytes: 0,
      },
      owned,
      hold,
    ));
    Ok(idx)
  }

  fn reserve_root_slots(&mut self) -> Result<(), Refusal> {
    self
      .id_to_tree
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<(ObjectId, usize)>()),
      })?;
    self
      .tree_counts
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<usize>()),
      })?;
    self
      .tree_stats
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<OutsideTreeStats>()),
      })?;
    self
      .trees
      .try_reserve(1)
      .map_err(|_| Refusal::AllocationRefused {
        bytes: to_u64(core::mem::size_of::<(ExtractedDeltaTree, Vec<u8>, Hold)>()),
      })
  }

  fn release_base_holds(self, admission: &mut Admission) {
    for (tree, _, base_hold) in self.trees {
      admission.release(base_hold);
      for hold in tree.holds {
        admission.release(hold);
      }
    }
  }
}

/// Per-entry classification during [`Reader::extract_outside_delta_forest`].
enum OutsideStep {
  Matched(TreeParent, u64),
  Away,
  StopWave,
  Skip,
}

#[cfg(test)]
#[path = "tests/unpack.rs"]
mod tests;
