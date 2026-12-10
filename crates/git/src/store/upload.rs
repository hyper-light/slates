//! upload-pack's pack, streamed from the store (A-639; §4.17.2 "A fetch", item 3, and "Pieces (git)", piece 7's "packs
//! from fragments").
//!
//! **What it sends.** The negotiation (A-615) answers a fetch with runs of a green's versions, `after + 1` to
//! `through`, and with objects one by one; this module takes that answer through a trait ([`Answered`]), so neither
//! module names the other, and sends exactly the objects it names, each once, in three stages:
//! 1. **The runs**, from their versions' fragments in order. The request's filter applies to a run's objects (A-615:
//!    "the request's filter applies to their objects"), so before the header counts them each run's objects are
//!    gathered: every object of its versions' D(k) when the filter sends everything, otherwise each by its row; and
//!    the run's head whenever the run brought it, since it is the want, which git sends whatever the filter. A run is
//!    exact because each of its versions fast-forwarded the one before, which the negotiation checked: D(M+1) to D(N)
//!    is then what N reaches and M does not (§4.17.2 item 3).
//! 2. **The cover**: the objects still to send that kept parts hold. The greens a head of whose versions is still
//!    wanted are taken largest base pack first; for each, its base pack's two parts (commits, trees and tags; then
//!    blobs), then the fragments of each version after the base (of every version, without one), each part sending
//!    the objects of it still wanted: copied whole when they are all of it, read entry by entry otherwise (A-653), its
//!    wanted entries alone judged. So a clone is the base pack and then the fragments after it (§4.17.2: "A clone is
//!    the base pack and then the fragments after version C"), with no clone path of its own; a filter that sends no
//!    blobs takes the parts without blobs whole, the "fragment classes" of §4.17.2, and a `blob:limit` clone takes the
//!    small blobs from the parts of blobs entry by entry, as kept, deltas and all. Then each object still wanted is
//!    offered the parts of the version its row says brought it, once each: a partial clone's later fetch of blobs by
//!    their ids wants no head, and its blobs are found so.
//! 3. **The rest**, which no part covered (a version not yet encoded), in position order. An object pushed in a pack
//!    is first sent on as its entry lies there (A-859, git's pack reuse: `pack-objects` reuses an object's packed
//!    entry before it searches): a whole entry's compressed data copied, once it inflates to the object its name says;
//!    a delta whose base precedes it in this pack (sent already, or placed by this stage before it, its base placed
//!    first where it is still wanted, as git's `write_one` writes a delta's base first), once the delta applied to its
//!    base gives the object its name says, as an offset delta to a base this stage placed where the client said
//!    `ofs-delta` and by its base's name otherwise; a whole entry whenever it has one (main 01a20182's ruling of
//!    2026-11-22 05:38: an object with a stored form is never searched). Every other object is encoded by the fragments'
//!    encoder: a delta against an earlier one of its kind within the learned window and depth, at the learned level,
//!    the rules copied from the repository when the stream begins. An object past a window is searched by the same
//!    rules against the earlier ones past a window of its kind, the nearest first, as many as the learned window
//!    tries, through [`super::Search`] a window at a time (**Slices**), when the request's admission can hold the
//!    search (A-653 continued (4)): the object's bytes, the largest candidate's, the search's index and delta
//!    ([`super::Search::held_most`]), and the best delta kept while another candidate is searched, all charged with a
//!    [`Hold`] before the first byte is read and given back once the entry is sent. Where the admission cannot hold
//!    it, the object is sent whole and counted (`loose_unsearched`). git holds the same three for a trial and counts
//!    them as its window's memory: the target's bytes, the source's and the source's index (`pack-objects.c` at
//!    v2.50.1, `try_delta`, lines 2774, 2803 and 2813). It searches every object of a type it can read but those past
//!    `core.bigFileThreshold` (`get_object_details`, lines 2541-2544, and `prepare_pack`, line 3326), and its
//!    `pack.windowMemory`, unlimited by default (line 253), lets the oldest candidates go past it but never the nearest
//!    (`find_deltas`, lines 2913-2919); slates takes neither constant (R3): the request's own admission decides. git
//!    also skips a trial its sizes rule out: a source shorter than the target by half the target or more (less a
//!    hash's length, the half scaled by the depth the source's chain leaves), or over 32 times the target's length
//!    (`try_delta`, lines 2737-2755); slates' encoder tries every candidate its learned window holds, objects within a
//!    window and past one alike, and the window learns what the trials save.
//!
//! The header counts the wanted objects; every one is sent exactly once, since each stage sends only what is still
//! wanted and takes it out; the trailer is the checksum of every byte before it, made as the bytes pass, and the count
//! sent is checked against the header's before it is written.
//!
//! **What the client can read.** A kept part is copied byte for byte, its offset deltas valid wherever it lands
//! (§4.17.2: "A fragment's offset deltas stay valid when fragments are joined"), when every object it holds is to be
//! sent, the client said `ofs-delta` or the part has no offset delta, and the client reads every base its reference
//! deltas name. A base is read when it is sent already. For a run's part it is also read when it comes later in this
//! pack, as a reference delta may name any object of its pack \[B: gitformat-pack, "ref-delta"\] and no cycle can
//! form, since every version of a run fast-forwarded the one before; and, for a client that asked a thin pack, when the
//! pack does not carry it at all. Such a base lies in the tree the version before had, so outside the pack it is in
//! what the client's version reaches; under a filter it is held only where the filter would have sent it, so a client
//! cloned under the same filter has it. A part the cover took names bases sent before it alone: across a rewrite two
//! versions may name each other's objects. Otherwise the part is read entry by entry: an entry kept whole is copied;
//! an offset delta whose base this pack carries is copied with its distance measured again, or with its base named by
//! id for a client without `ofs-delta`, and named by id where its base was sent before the part; a reference delta
//! whose base the client reads is copied; any other delta is sent whole from its object, so a client that did not ask
//! for `thin-pack` is never sent a base it lacks ("A client MUST NOT request the 'thin-pack' capability if it cannot
//! turn a thin pack into a self-contained pack" \[B: gitprotocol-capabilities\]). Sending the object whole rather than
//! its base ahead of it sends nothing the client has, so the pack holds exactly the answer's objects.
//!
//! **Slices.** [`Upload::advance`] does units of work until the owner's quantum is spent, at least one, and checks the
//! owner's clock after each: a window of a kept part copied; a window of an object deflated (an object sent whole, or
//! one past a window, is deflated a window a unit, and so is a delta found for one); a window of an object past a
//! window, or of a candidate base, read for its search, or a step of the search over the two, a window's bytes at most;
//! one object at most a window long encoded, its delta trials within the learned window; a window's worth of the
//! answer's handles read; one object of a run judged by its row; a part's wanted positions marked among its entries
//! until a window's bytes of the part's entries in position order are read (each read an entry of the order and the
//! entry it names), each found by galloping ahead from where the
//! last was (the positions come ascending), so a part's reading costs what it sends and never the whole part; one wanted entry of a part judged; one object still wanted offered its version's
//! parts. So no unit outgrows a window and the learned window's trials, and nothing is held whole but what a search
//! holds, an object past a window and a candidate, while the request's admission holds them (**What it sends** 3):
//! between turns the stream holds no borrow of the store or the repository, names what it reads by green, version,
//! class and content, and holds the wanted and sent sets as runs of positions (§4.17.2 item 3).
//!
//! **A base pack made again** while a stream reads one of its parts entry by entry ends the stream refused
//! ([`StoreRefused::BaseRebuilt`]), never a pack of two base packs' entries; the owner makes base packs between
//! streams. A part copied whole names its content, which holds the bytes it was made with.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::mem::size_of;

use slates_vcs::{ContentId, ContentStore};

use crate::entry::{self, Header, PACK_HEADER_LEN, Representation};
use crate::object_name::{Hasher, Kind, ObjectFormat, ObjectId};
use crate::out::Out;
use crate::pack;
use crate::{Admission, Hold, PastAdmission};

use super::deltas::{Search, SearchStep, delta_most};
use super::fragment::{
  self, Encoder, FragmentRefused, Learning, LevelChoice, Placed, Put, Putting, Stored, ToEncode,
};
use super::learn::{Clock, Exchange, Levels, Window};
use super::packed::{self, InPack};
use super::positions::Positions;
use super::push::StoredAt;
use super::repository::{Kept, Repository, StoreRefused};
use super::rows::{self, ObjectRow};

/// Format: git's four object types, each asked of a filter to learn whether it sends everything.
const KINDS: [Kind; 4] = [Kind::Commit, Kind::Tree, Kind::Blob, Kind::Tag];

/// A run of a green's versions the pack carries from their fragments (A-615's `Run`): versions `after + 1` to
/// `through` of `green`, the client holding version `after`'s head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Versions {
  /// The green.
  pub green: u64,
  /// The version whose head the client holds.
  pub after: u64,
  /// The version wanted.
  pub through: u64,
}

/// What a fetch's negotiation answered (A-615), and what its client reads: taken through a trait, so the store and the
/// negotiation name neither one another (A-640 implements it over the negotiation's answer).
pub trait Answered {
  /// The runs of versions the pack carries from their fragments, in order.
  fn runs(&self) -> &[Versions];
  /// The objects the pack carries one by one, by position, as runs (A-745).
  fn objects(&self) -> &Positions;
  /// Whether the client said `thin-pack`: a delta may name a base the client holds.
  fn thin(&self) -> bool;
  /// Objects the client already holds that an unfiltered thin pack may reference as `REF_DELTA` bases.
  fn held(&self) -> Option<&Positions> {
    None
  }
  /// Whether the client said `ofs-delta`: a delta may name its base by its offset back.
  fn ofs_delta(&self) -> bool;
  /// Whether this answer is a fresh single-tip `depth=1` shallow snapshot with no historical
  /// revisions of any path: when `true`, [`Upload`] sets delta-search depth to 0 while continuing
  /// to reuse whole stored entries and in-snapshot stored deltas directly.
  fn shallow_snapshot(&self) -> bool {
    false
  }
  /// When the entire answer is a single verified self-contained packfile that can be streamed
  /// verbatim without re-packing (Path A: cold full clone on a clean single-pack repository),
  /// returns its content id and byte length.
  fn direct_pack(&self) -> Option<(ContentId, u64)> {
    None
  }
  /// Whether this answer took the whole-repository filtered fast path (Path B: cold filtered clone
  /// over `Repository::kinds` without walking commits or trees).
  fn whole_repo_filtered(&self) -> bool {
    false
  }
  /// Whether the request's filter sends an object of `kind` and `size` that a run brought (A-615's per-object filter,
  /// which decides by kind and size alone, sending a smaller object wherever it sends a larger one); every one with no
  /// filter.
  fn admits(&self, kind: Kind, size: u64) -> bool;
}

/// One turn of a stream: the owner's clock, its exchange (what a saved byte is worth in time), and the quantum the
/// turn may spend (§4.3's step budget, the owner's to derive).
pub struct Turn<'t> {
  /// The owner's clock.
  pub clock: &'t mut dyn Clock,
  /// The exchange the learned rules decide by.
  pub exchange: Exchange,
  /// The nanoseconds the turn may spend; one unit of work is done whatever it is.
  pub quantum_ns: u64,
}

/// What a turn left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
  /// More of the pack to send.
  More,
  /// The pack is sent, its trailer last.
  Done,
}

/// What a stream did, for a test to see each path taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadCounters {
  /// Turns taken.
  pub turns: u64,
  /// Kept parts (fragments and base packs' parts) copied whole, byte for byte.
  pub parts_copied: u64,
  /// Kept parts read entry by entry.
  pub parts_by_entry: u64,
  /// Entries of parts read entry by entry that were judged: the wanted ones alone.
  pub entries_judged: u64,
  /// Entries copied with the header they were kept with.
  pub entries_copied: u64,
  /// Entries copied with a header written again: an offset delta's distance in this pack, or its base named by id.
  pub headers_rewritten: u64,
  /// Entries sent whole from their objects, since their base is none the client can read.
  pub made_whole: u64,
  /// Objects no part covered, encoded whole.
  pub loose_whole: u64,
  /// Objects no part covered, encoded as deltas.
  pub loose_deltas: u64,
  /// Objects past a window no part covered that had a candidate base, sent whole because the request's admission
  /// could not hold their search (module docs, **What it sends** 3); each is counted in `loose_whole` too.
  pub loose_unsearched: u64,
  /// Objects no part covered sent on as their pushed entry lies, whole, its compressed data copied (A-859, git's pack
  /// reuse).
  pub reused_whole: u64,
  /// Objects no part covered sent on as their pushed delta (A-859), its base sent before it in this pack.
  pub reused_deltas: u64,
  /// Objects whose pushed entry failed its check (its data not the object its name says), encoded instead (A-859).
  pub reuse_refused: u64,
  /// Objects no part covered that lie in no pack the store holds (kept as content), encoded with no entry to reuse
  /// (A-859).
  pub reuse_no_entry: u64,
  /// Objects no part covered whose pushed entry, or a delta's base, could not be read, encoded instead (A-859).
  pub reuse_unread: u64,
  /// Objects no part covered whose pushed entry's raw bytes did not match the CRC32 its row keeps (A-864), rebuilt to
  /// be checked.
  pub reuse_crc_missed: u64,
  /// The loose stage's reads of a pushed entry that lay before the one read before it in the same pack (A-864's piece 1:
  /// none where the stage reads each pack front to back).
  pub backward_reads: u64,
  /// Turns that stopped at a let-go window, each a window met the first time (A-864 piece 2): with
  /// `vcs_store.git_resident.stopped_brought`, a stall shows as stops without windows brought back.
  pub stops: u64,
  /// Objects no part covered whose pushed entry was rebuilt to be checked (inflated, a delta applied, named): those with
  /// a CRC32 miss or no kept entry (A-864: none, for a pushed pack's objects).
  pub reuse_rebuilt: u64,
  /// The most of the answer's kept units (runs, listed positions or table words) one unit of reading its objects read:
  /// a window's worth at most, however many the answer holds (module docs, **Slices**).
  pub objects_read_most: u64,
  /// The most of a part's entries in position order one unit of marking its wanted entries read: a window's worth of
  /// handles at most, however many entries the part holds (module docs, **Slices**).
  pub marks_read_most: u64,
  /// Cold full clones served verbatim from a verified single-pack file without re-packing (Path A).
  pub direct_pack_streams: u64,
  /// Cold filtered clones planned directly from `Repository::kinds` without commit/tree walks (Path B).
  pub whole_repo_filtered_clones: u64,
  /// Packed entries reused in a single turn step directly from a cached `ContentStore` window
  /// without heap allocation or a follow-up `Pending::Copy` step.
  pub single_window_reused: u64,
  /// Cold-clone `Away` packfile windows streamed via BLAKE3-verified `DirectPack` bypass without
  /// inserting into `ContentStore` (Path A non-vacuity).
  pub direct_pack_bypass_windows: u64,
  /// `partition_point` window-boundary jumps executed inside [`Upload::collect_loose_upcoming`]
  /// during Path B look-ahead prefetch (W13.2-A3a non-vacuity).
  pub path_b_window_jumps: u64,
}

/// What the loose stage does with an object's pushed entry (A-859).
enum Reuse {
  /// Sent on as it lies: its header written, what copies its data.
  Sent(Pending),
  /// Sent whole in one step: header and compressed bytes already emitted from a single window.
  Emitted,
  /// A delta whose base, still wanted, is placed first: the base's position.
  BaseFirst(u64),
  /// Encoded instead.
  Encode,
  /// Its entry's read met a let-go window the stream had not stopped at before: the turn ends, the window to be brought
  /// back, the object taken again (A-864 piece 2).
  Stopped,
}

/// How a pushed delta goes on (A-859).
enum DeltaReuse {
  /// As this delta.
  As(Representation),
  /// After its base, still wanted, at this position.
  BaseFirst(u64),
  /// Not as it lies: encoded instead.
  No,
  /// Its object's read to check it met a let-go window, and the turn stopped (r165): taken again.
  Stopped,
}

/// Format: sentinel [`OrderedEntry::pack`] ordinal marking an object stored whole outside any
/// packfile; pack ordinals start at 0 and are bounded by landed packs (< `u32::MAX`).
const WHOLE_PACK_ORDINAL: u32 = u32::MAX;

/// Derived: byte footprint of one [`OrderedEntry`] charged to the request's admission in
/// `Stage::Order` / `Stage::OrderScan`.
#[cfg(test)]
pub(crate) const ORDER_ENTRY_BYTES: usize = size_of::<OrderedEntry>();

/// Cached index row metadata for one loose object ordered by `(pack, offset, position)` so
/// [`Upload::loose`] reuses packed entries directly without a second LSM index lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OrderedEntry {
  pack: u32,
  offset: u64,
  position: u64,
  kind: Kind,
  obj_len: u64,
  raw_len: u64,
  crc: u32,
  base_plus_one: u64,
}

impl Ord for OrderedEntry {
  fn cmp(&self, other: &Self) -> core::cmp::Ordering {
    (self.pack, self.offset, self.position).cmp(&(other.pack, other.offset, other.position))
  }
}

impl PartialOrd for OrderedEntry {
  fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
    Some(self.cmp(other))
  }
}

/// Where the stream is (module docs).
enum Stage {
  /// Verbatim streaming of a verified self-contained packfile from `ContentStore` (Path A).
  DirectPack {
    content: ContentId,
    len: u64,
    from: u64,
  },
  /// Reading the answer's objects into the wanted set, from its kept unit `next` (a run, a listed position or a table
  /// word, as its form keeps them).
  Objects { next: usize },
  /// Gathering run `run`'s version `version`'s objects the filter sends, from position `from` on.
  Gather { run: usize, version: u64, from: u64 },
  /// The header.
  Header,
  /// Sending run `run`'s version `version`'s fragment of blobs or of the other kinds.
  Runs {
    run: usize,
    version: u64,
    blobs: bool,
  },
  /// Choosing the greens whose kept parts may cover what is left.
  CoverFrom,
  /// Offering green `greens[at]`'s `part` to the cover.
  Cover {
    greens: Vec<u64>,
    at: usize,
    part: Part,
  },
  /// Offering each object still wanted, from position `from` on, the parts of the version its row says brought it;
  /// `offered` the parts offered so far.
  Holders {
    from: u64,
    offered: BTreeSet<(u64, u64, bool)>,
  },
  /// Sequential scan over object rows `[b"o", b"p")` populating [`Upload::order`] without random
  /// `Index::get` probes or position-row reads when `wanted.len() * ceil_log2(N) >= N`.
  OrderScan { after: Option<rows::RowKey> },
  /// Reading where each object no part covered lies, from position `from` on, into the loose stage's order (A-864's
  /// piece 1: a pack's objects in the pack's own order).
  Order { from: u64 },
  /// Sending what no part covered, from the loose stage's order's `from`th object on.
  Loose { from: u64 },
  /// The trailer.
  Trailer,
  /// Sent.
  Done,
  /// Refused: every later turn answers the same.
  Refused(StoreRefused),
}

/// A green's part the cover offers next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
  /// Its base pack's part of blobs, or of the other kinds.
  Base { blobs: bool },
  /// Its version's fragment of blobs, or of the other kinds.
  Version { version: usize, blobs: bool },
}

/// Where a kept part is, named as the stream names it between turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
  /// A version's fragment.
  Fragment {
    green: u64,
    version: usize,
    blobs: bool,
  },
  /// A base pack's part, with the content it was read from: one made again since is another.
  Base {
    green: u64,
    blobs: bool,
    content: ContentId,
  },
}

/// A part read entry by entry.
struct ByEntry {
  source: Source,
  /// The positions of its objects to send.
  keep: Positions,
  /// Whether it is a run's part, whose bases outside the pack a thin client holds; the cover's parts' never are.
  run: bool,
  /// Which of its entries to send.
  chosen: Chosen,
  /// The entry to look from next.
  next: usize,
  /// Where each of its entries sent begins in the pack, by the entry's index, ascending.
  moved: Vec<(usize, u64)>,
}

/// Which of a part's entries a reading sends (module docs, **Slices**).
enum Chosen {
  /// Every one: the whole part is wanted.
  Every,
  /// Those marked, a bit an entry by its index, marked from the wanted positions first, from `marking` on, a window's
  /// worth of the part's entries in position order read a unit; `marking` is `None` once every one is marked. Each is
  /// found ahead of `cursor`, where the one before it was, in the part's position order: the positions come ascending,
  /// so the search never goes back and all the marking costs what it marks.
  Marked {
    bits: Vec<u64>,
    marking: Option<u64>,
    cursor: usize,
  },
}

impl Chosen {
  /// The first entry at `from` or after it, of `entries`, the reading sends.
  fn next_at(&self, from: usize, entries: usize) -> Option<usize> {
    match self {
      Chosen::Every => (from < entries).then_some(from),
      Chosen::Marked { bits, .. } => next_bit(bits, from).filter(|index| *index < entries),
    }
  }
}

/// An object being deflated whole, or a delta made for one, a window a unit.
struct Deflating {
  from: Deflated,
  len: u64,
  /// Its window to feed next.
  next: u64,
  compress: super::deflaters::Deflater,
}

/// What a [`Deflating`] reads.
enum Deflated {
  /// A kept content.
  Content(ContentId),
  /// An object read whole where it lies in its pack (A-722's record v4): its bytes, kept for its deflate's windows.
  Read(Vec<u8>),
  /// A delta the stream made, and the admission's hold on what its search kept, given back after its last window.
  Made { delta: Vec<u8>, hold: Hold },
}

/// An object past a window that the loose stage sent: what a later one's search reads it by and names it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Large {
  id: ObjectId,
  kind: Kind,
  len: u64,
  stored: StoredAt,
  /// Where its entry begins in the pack.
  at: u64,
  /// Its delta chain's depth.
  depth: u64,
}

/// An object past a window being searched (module docs, **What it sends** 3): its bytes read a window a unit, then
/// each candidate's, each searched a window's bytes a unit; the smallest delta shorter than the object wins.
struct Searching {
  /// The object.
  target: (ObjectId, ObjectRow, StoredAt),
  /// The admission's hold on everything the search keeps.
  hold: Hold,
  /// The object's bytes read so far.
  target_bytes: Vec<u8>,
  /// The candidates, the nearest first.
  candidates: Vec<Large>,
  /// The candidate being tried, by its index in `candidates`.
  trying: usize,
  /// Its bytes read so far.
  base_bytes: Vec<u8>,
  /// Its search, begun once its bytes are whole.
  search: Search,
  /// The owner's nanoseconds its trial has taken so far.
  trial_ns: u64,
  /// The best delta so far, and the index of the candidate it names.
  best: Option<(usize, Vec<u8>)>,
}

/// Cooperatively sampling zlib levels `0..LEVELS` (one trial per [`Upload::step`] unit, A-718)
/// before starting a streamed deflate for [`Upload::send_whole`] or [`Upload::searched`].
struct Sampling {
  kind: Kind,
  level: u32,
  header: entry::StackHeader,
  from: Deflated,
  len: u64,
}

/// Bytes owed to the pack before anything else is judged.
enum Pending {
  /// The bytes `from` to `to` of a kept content `len` bytes long.
  Copy {
    content: ContentId,
    len: u64,
    from: u64,
    to: u64,
  },
  /// Cooperatively sampling zlib levels (one trial per step) before deflating.
  Sample(Box<Sampling>),
  /// An object being deflated.
  Deflate(Deflating),
  /// A loose object `<= store.window()` being encoded cooperatively one step at a time (A-718).
  Put(Box<Putting>),
  /// An object past a window being searched.
  Search(Box<Searching>),
}

/// Cached single `ContentStore` window reused across consecutive entries within one
/// [`Upload::advance`] turn, eliminating repeated window-table lookups during pack reuse.
struct CachedWindow<'c> {
  pack: ContentId,
  len: u64,
  index: u64,
  bytes: Cow<'c, [u8]>,
}

/// What a turn's units read: the repository, the store, the owner's clock and exchange, the turn's
/// start and quantum budget, and the request's admission.
struct Context<'c> {
  repository: &'c Repository,
  store: &'c ContentStore,
  clock: &'c mut dyn Clock,
  start_ns: u64,
  quantum_ns: u64,
  exchange: Exchange,
  admission: &'c mut Admission,
  cached_window: Option<CachedWindow<'c>>,
}

impl<'c> Context<'c> {
  /// Whether this turn has spent its allotted `quantum_ns` on `self.clock`.
  fn turn_spent(&mut self) -> bool {
    self.clock.now_ns().saturating_sub(self.start_ns) >= self.quantum_ns
  }

  /// Loads window `index` of `(pack, len)` into the turn-local cache when not already loaded,
  /// returning whether the window is available in `self.cached_window`.
  fn load_window(&mut self, pack: ContentId, len: u64, index: u64) -> bool {
    let hit = self
      .cached_window
      .as_ref()
      .is_some_and(|cached| cached.pack == pack && cached.len == len && cached.index == index);
    if !hit {
      let Some(bytes) = self.store.window_at(&pack, len, index) else {
        return false;
      };
      self.cached_window = Some(CachedWindow {
        pack,
        len,
        index,
        bytes,
      });
    }
    true
  }

  /// Bytes of the window last loaded by [`Self::load_window`].
  fn cached_bytes(&self) -> &[u8] {
    self
      .cached_window
      .as_ref()
      .map_or(&[], |cached| cached.bytes.as_ref())
  }
}

/// Where each object the loose stage sent begins in the pack, keyed by its position (A-859: a
/// reused delta names a base the loose stage sent by its offset back). Uses a dense array
/// (`at + 1`, with `0` absent) when the loose set is dense relative to `Repository::next_position`,
/// falling back to a `BTreeMap` for sparse fetches so admission stays bounded.
enum LoosePlacement {
  Dense(Vec<u64>),
  Sparse(BTreeMap<u64, u64>),
}

impl LoosePlacement {
  fn new() -> Self {
    Self::Sparse(BTreeMap::new())
  }

  fn is_dense(&self) -> bool {
    matches!(self, Self::Dense(_))
  }

  /// Switches to a dense position-indexed array when the loose set exceeds one content window of
  /// position words (`min_dense_entries`) and the dense array uses no more admission bytes than
  /// per-item `(u64, u64)` map charges and fits the request's remaining admission.
  fn try_dense(
    &mut self,
    next_position: u64,
    (loose_count, min_dense_entries): (usize, usize),
    admission: &mut Admission,
  ) {
    if self.is_dense() || loose_count < min_dense_entries {
      return;
    }
    let Ok(slots) = usize::try_from(next_position) else {
      return;
    };
    let dense_bytes = slots.saturating_mul(size_of::<u64>());
    let sparse_bytes = loose_count.saturating_mul(size_of::<(u64, u64)>());
    if slots == 0 || dense_bytes > sparse_bytes {
      return;
    }
    if admission.charge_items::<u64>(slots).is_ok() {
      *self = Self::Dense(vec![0u64; slots]);
    }
  }

  fn contains(&self, position: u64) -> bool {
    match self {
      Self::Dense(slots) => usize::try_from(position)
        .ok()
        .and_then(|idx| slots.get(idx))
        .is_some_and(|val| *val != 0),
      Self::Sparse(map) => map.contains_key(&position),
    }
  }

  fn get(&self, position: u64) -> Option<u64> {
    match self {
      Self::Dense(slots) => usize::try_from(position)
        .ok()
        .and_then(|idx| slots.get(idx).copied())
        .and_then(|val| val.checked_sub(1)),
      Self::Sparse(map) => map.get(&position).copied(),
    }
  }

  fn insert(&mut self, position: u64, at: u64) {
    match self {
      Self::Dense(slots) => {
        if let Some(slot) = usize::try_from(position)
          .ok()
          .and_then(|idx| slots.get_mut(idx))
        {
          *slot = at.saturating_add(1);
        }
      }
      Self::Sparse(map) => {
        map.insert(position, at);
      }
    }
  }

  fn remove(&mut self, position: u64) {
    match self {
      Self::Dense(slots) => {
        if let Some(slot) = usize::try_from(position)
          .ok()
          .and_then(|idx| slots.get_mut(idx))
        {
          *slot = 0;
        }
      }
      Self::Sparse(map) => {
        map.remove(&position);
      }
    }
  }
}

/// upload-pack's pack, streamed (module docs).
pub struct Upload<A> {
  answer: A,
  format: ObjectFormat,
  /// Whether the filter sends every object (no filter, or one that sends the largest of each kind), so a run's objects
  /// need no row read.
  sends_all: bool,
  stage: Stage,
  /// The objects the pack carries and has not sent.
  wanted: Positions,
  /// The objects sent.
  sent: Positions,
  /// The runs' objects the filter sends, gathered before the header counts them.
  gathered: Positions,
  /// D(k) of the version gathered an object at a time (its green and version), read from its value once and kept until
  /// its objects are gathered.
  reading: Option<((u64, u64), Positions)>,
  /// The objects the header counts.
  counted: u64,
  /// The entries sent.
  entries: u64,
  /// The bytes sent so far: where the next entry begins.
  at: u64,
  hasher: Option<Hasher>,
  window: Window,
  levels: Levels,
  depth: u64,
  encoder: Encoder,
  /// Live `Admission` hold matching `self.encoder.sampler_bytes()` (A-856).
  sampler_hold: Option<Hold>,
  /// For each kind, the objects past a window a later one's search may try, the nearest last.
  large: BTreeMap<Kind, VecDeque<Large>>,
  /// Where each object the loose stage sent begins in the pack, by its position (A-859: a reused delta names a base
  /// the loose stage sent by its offset back), charged to the request's admission.
  loose_at: LoosePlacement,
  /// The positions the loose stage places before it goes on, the last first (A-859, git's `write_one`: a delta's base
  /// written before it): a pushed delta whose base is still wanted and not yet placed, and its base above it; as deep
  /// as the deepest chain any push carried (`Repository::learned_depth`), a word an object charged with the stage's.
  ahead: Vec<u64>,
  /// The objects no part covered, in the order the loose stage sends them ([`Upload::order_unit`]
  /// or [`Upload::order_scan_unit`]): cached entry metadata ordered by `(pack, offset, position)`
  /// so [`Upload::loose`] avoids a second LSM lookup per object.
  order: Vec<OrderedEntry>,
  /// Each pack the loose stage's objects lie in, by its ordinal in `order`, in the order first met.
  packs: BTreeMap<ContentId, u32>,
  /// The same packs by ordinal, each with its length.
  pack_lens: Vec<(ContentId, u64)>,
  /// Whether [`UploadCounters::direct_pack_streams`] was counted on the first direct-pack turn.
  direct_counted: bool,
  /// Whether [`UploadCounters::whole_repo_filtered_clones`] was counted on the first filtered turn.
  filtered_counted: bool,
  /// The let-go window a unit met and stopped at, its work kept to be taken again once it is brought back (goal 93
  /// item 2a's look-ahead, A-864 piece 2): taken by [`Upload::waiting`].
  waiting: core::cell::Cell<Option<packed::Waited>>,
  /// The let-go window the stream last stopped at, by its pack and index, until a unit is done after it: a stop at the
  /// same window with nothing done between is read and refused rather than waited for again, so a stop always makes
  /// progress or ends (A-864 piece 2's progress); a window let go again behind the stream (piece 3) may be stopped at
  /// again once the stream has gone on.
  last_stop: Option<(ContentId, u64)>,
  /// A pushed entry's CRC32 check under way where it stopped at a let-go window ([`packed::RawCrc`]): the entry, its
  /// header as read, and what the check hashed, so the next turn goes on from there and the windows it passed may be
  /// let go behind it ([`Upload::reading_next`]). None once the entry is judged.
  checking: Option<PendingCrc>,
  /// Whether the stream has stopped at a let-go window at all: its look-ahead begins then ([`Upload::reading_next`]).
  stopped_any: bool,
  /// The loose stage's objects charged their placement and put back before they were placed, by a stop or their base
  /// going first: retaken, none is charged again. At most the ahead stack's and the one stopped.
  prepaid: BTreeSet<u64>,
  /// Where the loose stage last read a pushed entry: its pack and offset (counting [`UploadCounters::backward_reads`]).
  last_read: Option<(ContentId, u64)>,
  by_entry: Option<ByEntry>,
  pending: Option<Pending>,
  /// BLAKE3-verified `Away` packfile windows supplied by the driver for `Stage::DirectPack`
  /// bypass, consumed in window order without inserting into `ContentStore`.
  direct_windows: VecDeque<crate::upload::DirectWindow>,
  /// Sticky integrity refusal set when driver read-through of a `DirectPack` `Away` window fails
  /// BLAKE3 verification; forces immediate `StoreRefused::FragmentUnreadable`.
  direct_rejected: bool,
  /// Cumulative `partition_point` window-boundary jumps executed in `collect_loose_upcoming`
  /// (`&self` read-ahead path, mirrored into [`UploadCounters::path_b_window_jumps`]).
  path_b_window_jumps: core::cell::Cell<u64>,
  counters: UploadCounters,
}

/// Incremental CRC32 verification state for a multi-window packed entry paused at a let-go window,
/// so [`Upload::reading_next`] advances across the entry's windows and `let_go_behind` keeps resident
/// windows bounded to a turn's look-ahead even for arbitrarily large blobs (A-864 piece 3).
#[derive(Debug)]
struct PendingCrc {
  place: InPack,
  raw_len: u64,
  header: Header,
  data: u64,
  check: packed::RawCrc,
}

/// Outcome of loading or resuming an entry's header for CRC32 verification.
enum ReuseHeader {
  /// Ready to hash or continue hashing raw bytes.
  Ready(PendingCrc),
  /// Hit a let-go window while reading the entry header.
  Stopped,
  /// Entry header unreadable: fall back to rebuilding the object.
  Unreadable,
}

/// Outcome of attempting direct reuse from cached [`OrderedEntry`] metadata in [`Upload::loose`].
enum FastReuse {
  /// Handled completely without touching the LSM index; proceed to this stage.
  Done(Stage),
  /// Kept CRC32 missed or header could not be reused: fetch full row and rebuild/verify entry.
  Rebuild,
  /// Entry cannot be reused as-is (e.g., delta base unavailable): fetch full row and encode afresh.
  Encode,
  /// Cached metadata does not apply (whole object, `ahead` base, or test override).
  NotApplicable,
}

/// Outcome of verifying a reused packed entry's raw CRC32 across let-go windows.
enum CrcChecked {
  /// Raw bytes matched the kept CRC32: header and compressed data start offset.
  Matched(Header, u64),
  /// Hit a let-go window; progress is saved in `Upload::checking` for the next turn.
  Stopped,
  /// Entry header unreadable or CRC32 mismatched: fall back to rebuilding and checking the object.
  Missed,
}

/// Outcome of attempting single-window zero-allocation reuse in [`Upload::reused_as_kept_meta`].
enum SingleWindowReuse {
  /// Header and compressed payload were verified and emitted directly in one step.
  Emitted,
  /// Hit a let-go window and recorded the stop for bring-back.
  Stopped,
  /// Entry spans windows or needs multi-window handling; fall through to [`Upload::check_kept_crc`].
  Fallback,
  /// Header parse or CRC32 verification failed; fall back to full object rebuild.
  Missed,
}

/// Returns `(window_index, rel_start, rel_end)` when the entire raw entry `[place.offset,
/// place.offset + raw_len)` fits within a single `ContentStore` window of `place.pack`.
fn single_window_span(
  store: &ContentStore,
  place: InPack,
  raw_len: u64,
) -> Option<(u64, usize, usize)> {
  if raw_len == 0 {
    return None;
  }
  let end = place.offset.checked_add(raw_len)?;
  if end > place.len {
    return None;
  }
  let window = to_u64(store.window()).max(1);
  let index = place.offset.checked_div(window).unwrap_or(0);
  let last_index = end.saturating_sub(1).checked_div(window).unwrap_or(0);
  if index != last_index {
    return None;
  }
  let win_start = index.saturating_mul(window);
  let rel_start = usize::try_from(place.offset.saturating_sub(win_start)).ok()?;
  let rel_end = usize::try_from(end.saturating_sub(win_start)).ok()?;
  Some((index, rel_start, rel_end))
}

/// For a two-window packed entry (`last_index == start_index + 1`), returns the `Waited` offset of
/// its second window when that window is currently let go (`Away`). Stopping before starting
/// `check_kept_crc` keeps `reading_next` in the first window so `let_go_behind` does not evict the
/// first window right before `Pending::Copy` needs to copy the entry's prefix from it.
fn two_window_away_tail(
  store: &ContentStore,
  place: InPack,
  raw_len: u64,
) -> Option<packed::Waited> {
  if raw_len == 0 {
    return None;
  }
  let end = place.offset.checked_add(raw_len)?;
  if end > place.len {
    return None;
  }
  let window = to_u64(store.window()).max(1);
  let start_index = place.offset.checked_div(window).unwrap_or(0);
  let last_index = end.saturating_sub(1).checked_div(window).unwrap_or(0);
  if last_index != start_index.saturating_add(1) {
    return None;
  }
  let tail_offset = last_index.saturating_mul(window);
  store
    .away_window(&place.pack, place.len, tail_offset)
    .map(|_| packed::Waited {
      pack: place.pack,
      len: place.len,
      offset: tail_offset,
    })
}

impl<A: Answered> Upload<A> {
  /// The stream of the pack that answers `answer` from `repository`, encoding with a copy of the repository's learned
  /// rules.
  pub fn new(answer: A, repository: &Repository) -> Upload<A> {
    let (window, levels, learned_depth) = repository.rules();
    let depth = if answer.shallow_snapshot() {
      0
    } else {
      learned_depth
    };
    let sends_all = KINDS.iter().all(|kind| answer.admits(*kind, u64::MAX));
    let encoder = Encoder::new(answer.ofs_delta());
    let format = repository.format();
    let direct = answer.direct_pack();
    let stage = match direct {
      Some((content, len)) => Stage::DirectPack {
        content,
        len,
        from: 0,
      },
      None => Stage::Objects { next: 0 },
    };
    let hasher = direct.is_none().then(|| Hasher::pack_checksum(format));
    Upload {
      answer,
      format,
      sends_all,
      stage,
      wanted: Positions::new(),
      reading: None,
      sent: Positions::new(),
      gathered: Positions::new(),
      counted: 0,
      entries: 0,
      at: 0,
      hasher,
      window,
      levels,
      depth,
      encoder,
      sampler_hold: None,
      large: BTreeMap::new(),
      loose_at: LoosePlacement::new(),
      ahead: Vec::new(),
      order: Vec::new(),
      packs: BTreeMap::new(),
      pack_lens: Vec::new(),
      direct_counted: false,
      filtered_counted: false,
      waiting: core::cell::Cell::new(None),
      last_stop: None,
      checking: None,
      stopped_any: false,
      prepaid: BTreeSet::new(),
      last_read: None,
      by_entry: None,
      pending: None,
      direct_windows: VecDeque::new(),
      direct_rejected: false,
      path_b_window_jumps: core::cell::Cell::new(0),
      counters: UploadCounters::default(),
    }
  }

  /// What the stream did.
  pub fn counters(&self) -> UploadCounters {
    let mut counters = self.counters;
    counters.path_b_window_jumps = self.path_b_window_jumps.get();
    counters
  }

  /// Returns the current `Stage::DirectPack` cursor while pack bytes remain, allowing the driver
  /// to prefetch and supply BLAKE3-verified `Away` windows without an initial stop turn.
  pub fn direct_pack_cursor(&self) -> Option<packed::Waited> {
    if self.direct_rejected {
      return None;
    }
    let Stage::DirectPack { content, len, from } = self.stage else {
      return None;
    };
    (from < len).then_some(packed::Waited {
      pack: content,
      len,
      offset: from,
    })
  }

  /// Queues a BLAKE3-verified `Away` pack window for Path A `DirectPack` bypass in sorted
  /// ascending `index` order (deduplicating repeated supplies of the same index), clearing any
  /// pending stop on that same pack.
  pub fn supply_direct_window(&mut self, window: crate::upload::DirectWindow) {
    if let Some(waiting) = self.waiting.take() {
      let cleared = waiting.pack == window.pack && waiting.len == window.len;
      if !cleared {
        self.waiting.set(Some(waiting));
      }
    }
    if self
      .direct_windows
      .front()
      .is_some_and(|w| w.pack != window.pack || w.len != window.len)
    {
      self.direct_windows.clear();
    }
    match self
      .direct_windows
      .iter()
      .position(|w| w.index >= window.index)
    {
      Some(at)
        if self
          .direct_windows
          .get(at)
          .is_some_and(|w| w.index == window.index) =>
      {
        if let Some(slot) = self.direct_windows.get_mut(at) {
          *slot = window;
        }
      }
      Some(at) => self.direct_windows.insert(at, window),
      None => self.direct_windows.push_back(window),
    }
  }

  /// Whether a verified bypass [`crate::upload::DirectWindow`] for `index` of the active
  /// `Stage::DirectPack` stream is already queued.
  pub fn has_direct_window(&self, index: u64) -> bool {
    let Stage::DirectPack { content, len, .. } = self.stage else {
      return false;
    };
    self
      .direct_windows
      .iter()
      .any(|w| w.pack == content && w.len == len && w.index == index)
  }

  /// Records a verified read-through integrity failure for `Stage::DirectPack`, transitioning
  /// immediately to `Stage::Refused(StoreRefused::FragmentUnreadable)` and clearing any queued
  /// bypass windows so neither Path A nor Path B can re-fetch the rejected window.
  pub fn reject_direct_window(&mut self) {
    self.direct_rejected = true;
    self.direct_windows.clear();
    self.waiting.set(None);
    self.stage = Stage::Refused(StoreRefused::FragmentUnreadable);
  }

  /// Total bytes currently held by queued [`crate::upload::DirectWindow`] buffers.
  pub fn direct_window_queued_bytes(&self) -> u64 {
    self.direct_windows.iter().fold(0_u64, |sum, w| {
      sum.saturating_add(to_u64(w.hashed.bytes().len()))
    })
  }

  /// Returns the next `DirectPack` window index after any queued [`crate::upload::DirectWindow`]s.
  pub fn direct_window_next_index(&self, store_window: usize) -> Option<u64> {
    let Stage::DirectPack { content, len, from } = self.stage else {
      return None;
    };
    if from >= len || self.direct_rejected {
      return None;
    }
    let win = to_u64(store_window).max(1);
    let cursor_idx = from.checked_div(win).unwrap_or(0);
    if let Some(back) = self.direct_windows.back()
      && back.pack == content
      && back.len == len
      && back.index >= cursor_idx
    {
      return Some(back.index.saturating_add(1));
    }
    Some(cursor_idx)
  }

  /// Returns up to `max_windows` distinct upcoming pack windows in exact read order for pipelined
  /// prefetch across Path A (`DirectPack`) and Path B (`Checking`/`Copy`/`Loose`).
  pub fn upcoming_pack_windows(
    &self,
    store: &ContentStore,
    max_windows: usize,
  ) -> Vec<packed::Waited> {
    if max_windows == 0 || self.direct_rejected {
      return Vec::new();
    }
    let window = to_u64(store.window()).max(1);
    if let Stage::DirectPack { content, len, from } = self.stage {
      return collect_span_windows((content, len), (from, len), window, max_windows);
    }
    if !self.stopped_any {
      return Vec::new();
    }
    let mut out = Vec::with_capacity(max_windows);
    let mut seen: Vec<(ContentId, u64)> = Vec::with_capacity(max_windows);
    if let Some(checking) = &self.checking {
      let start = checking.place.offset.saturating_add(checking.check.at());
      let end = checking
        .place
        .offset
        .saturating_add(checking.raw_len)
        .min(checking.place.len);
      push_span_windows(
        (checking.place.pack, checking.place.len),
        (start, end),
        (window, max_windows),
        (&mut seen, &mut out),
      );
    }
    if let Some(Pending::Copy {
      content,
      len,
      from,
      to,
    }) = &self.pending
    {
      push_span_windows(
        (*content, *len),
        (*from, *to),
        (window, max_windows),
        (&mut seen, &mut out),
      );
    }
    if out.len() < max_windows
      && let Stage::Loose { from } = self.stage
    {
      self.collect_loose_upcoming(store, from, (window, max_windows), (&seen, &mut out));
    }
    out
  }

  /// Scans up to one window of `self.order` entries starting at `from` using O(log N)
  /// `partition_point` window-boundary jumping to gather upcoming distinct pack windows for
  /// advisory Path B pipelined prefetch without per-entry `loose_at` lookups or linear `seen`
  /// scans (W13.2-A3a).
  fn collect_loose_upcoming(
    &self,
    store: &ContentStore,
    from: u64,
    (window, max_windows): (u64, usize),
    (prefix_seen, out): (&[(ContentId, u64)], &mut Vec<packed::Waited>),
  ) {
    let Ok(start_idx) = usize::try_from(from) else {
      return;
    };
    let scan_cap = order_entries(store);
    let Some(slice) = self.order.get(start_idx..) else {
      return;
    };
    let bounded = slice.get(..slice.len().min(scan_cap)).unwrap_or(slice);
    let jumps = collect_loose_upcoming_in_slice(
      bounded,
      &self.pack_lens,
      (window, max_windows),
      (prefix_seen, out),
      || {},
    );
    if jumps > 0 {
      self
        .path_b_window_jumps
        .set(self.path_b_window_jumps.get().saturating_add(jumps));
    }
  }

  /// [`Self::advance`] with zero-copy buffer swap into `out` when a verified [`DirectWindow`]
  /// satisfies an aligned `Stage::DirectPack` `Away` window.
  pub(crate) fn advance_into_vec(
    &mut self,
    repository: &Repository,
    store: &ContentStore,
    turn: Turn<'_>,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Progress, StoreRefused> {
    if self.pending.is_none()
      && self.by_entry.is_none()
      && out.is_empty()
      && let Stage::DirectPack { content, len, from } = self.stage
      && from < len
      && let Some(res) = self.try_direct_bypass_into_vec(store, (content, len, from), out)
    {
      return res;
    }
    self.advance(repository, store, turn, admission, out)
  }

  /// Attempts zero-copy emission of an aligned `Away` `Stage::DirectPack` window from
  /// `self.direct_windows`, returning `None` when the window is resident or no bypass buffer is
  /// queued so [`Self::advance`] handles it normally.
  fn try_direct_bypass_into_vec(
    &mut self,
    store: &ContentStore,
    (content, len, from): (ContentId, u64, u64),
    out: &mut Vec<u8>,
  ) -> Option<Result<Progress, StoreRefused>> {
    if self.direct_rejected {
      self.stage = Stage::Refused(StoreRefused::FragmentUnreadable);
      return Some(Err(StoreRefused::FragmentUnreadable));
    }
    let window = to_u64(store.window()).max(1);
    let index = from.checked_div(window).unwrap_or(0);
    let start = index.saturating_mul(window);
    if from != start || store.window_at(&content, len, index).is_some() {
      return None;
    }
    let bypass = self.take_matching_direct_window(content, len, index)?;
    self.counters.turns = self.counters.turns.saturating_add(1);
    if from == 0 && !self.direct_counted {
      self.direct_counted = true;
      self.counters.direct_pack_streams = self.counters.direct_pack_streams.saturating_add(1);
    }
    if let Err(refused) = verify_direct_bypass(store, (content, len, from, index, start), &bypass) {
      self.stage = Stage::Refused(refused);
      return Some(Err(refused));
    }
    let bytes = bypass.hashed.into_bytes();
    let piece_len = to_u64(bytes.len());
    let upto = from.saturating_add(piece_len);
    self.counters.direct_pack_bypass_windows =
      self.counters.direct_pack_bypass_windows.saturating_add(1);
    *out = bytes;
    self.at = self.at.saturating_add(piece_len);
    self.last_stop = None;
    if upto >= len {
      self.stage = Stage::Done;
      Some(Ok(Progress::Done))
    } else {
      self.stage = Stage::DirectPack {
        content,
        len,
        from: upto,
      };
      Some(Ok(Progress::More))
    }
  }

  /// Drops any stale queued [`crate::upload::DirectWindow`] preceding `index` and pops the window
  /// matching `(content, len, index)`, if present.
  fn take_matching_direct_window(
    &mut self,
    content: ContentId,
    len: u64,
    index: u64,
  ) -> Option<crate::upload::DirectWindow> {
    while let Some(front) = self.direct_windows.front() {
      if front.pack == content && front.len == len && front.index < index {
        self.direct_windows.pop_front();
        continue;
      }
      break;
    }
    let matches = self
      .direct_windows
      .front()
      .is_some_and(|front| front.pack == content && front.len == len && front.index == index);
    matches.then(|| self.direct_windows.pop_front()).flatten()
  }

  /// One turn: units of work until the turn's quantum is spent, at least one, the bytes put to `out` (module docs),
  /// what a search holds for a while charged to the request's `admission` and given back when it ends. Refused, every
  /// later turn is refused the same, and what was put is no pack.
  pub fn advance(
    &mut self,
    repository: &Repository,
    store: &ContentStore,
    turn: Turn<'_>,
    admission: &mut Admission,
    out: &mut impl Out,
  ) -> Result<Progress, StoreRefused> {
    let Turn {
      clock,
      exchange,
      quantum_ns,
    } = turn;
    let start = clock.now_ns();
    self.counters.turns = self.counters.turns.saturating_add(1);
    if !self.filtered_counted && self.answer.whole_repo_filtered() {
      self.filtered_counted = true;
      self.counters.whole_repo_filtered_clones =
        self.counters.whole_repo_filtered_clones.saturating_add(1);
    }
    let mut context = Context {
      repository,
      store,
      clock,
      start_ns: start,
      quantum_ns,
      exchange,
      admission,
      cached_window: None,
    };
    loop {
      match self.step(&mut context, out) {
        Ok(Progress::Done) => {
          self.release_sampler(context.admission);
          return Ok(Progress::Done);
        }
        // A unit met a let-go window and stopped, nothing of it written: the turn ends, the window to be brought back.
        Ok(Progress::More) if self.is_waiting() => return Ok(Progress::More),
        // A unit done: a later stop, at any window, is waited for again.
        Ok(Progress::More) => {
          self.last_stop = None;
          // Direct pack streaming copies one ContentStore window per turn so `Streamed::written`
          // stays strictly bounded by `store.window()` rather than buffering the whole packfile.
          if matches!(self.stage, Stage::DirectPack { .. }) {
            return Ok(Progress::More);
          }
        }
        Err(refused) => {
          self.release_sampler(context.admission);
          self.stage = Stage::Refused(refused);
          return Err(refused);
        }
      }
      if context.clock.now_ns().saturating_sub(start) >= quantum_ns {
        return Ok(Progress::More);
      }
    }
  }

  /// One unit of work: what is owed first, then a part's next entry, then the stage's next step.
  fn step(&mut self, cx: &mut Context<'_>, out: &mut impl Out) -> Result<Progress, StoreRefused> {
    if let Some(pending) = self.pending.take() {
      self.pending = self.owed(cx, pending, out)?;
      return Ok(Progress::More);
    }
    if let Some(by_entry) = self.by_entry.take() {
      self.by_entry = self.next_entry(cx, by_entry, out)?;
      return Ok(Progress::More);
    }
    let stage = core::mem::replace(&mut self.stage, Stage::Done);
    self.stage = self.next_stage(cx, stage, out)?;
    if matches!(self.stage, Stage::Done) {
      return Ok(Progress::Done);
    }
    Ok(Progress::More)
  }

  /// The stage after `stage`'s step.
  fn next_stage(
    &mut self,
    cx: &mut Context<'_>,
    stage: Stage,
    out: &mut impl Out,
  ) -> Result<Stage, StoreRefused> {
    match stage {
      Stage::DirectPack { content, len, from } => {
        self.copy_direct_pack_window(cx.store, (content, len, from), out)
      }
      Stage::Objects { next } => self.read_objects(cx, next),
      Stage::Gather { run, version, from } => self.gather(cx, (run, version, from)),
      Stage::Header => self.header(out),
      Stage::Runs {
        run,
        version,
        blobs,
      } => self.send_run(cx, (run, version, blobs)),
      Stage::CoverFrom => Ok(self.cover_from(cx)),
      Stage::Cover { greens, at, part } => self.cover(cx, greens, at, part),
      Stage::Holders { from, offered } => self.holders(cx, from, offered),
      Stage::OrderScan { after } => self.order_scan_unit(cx, after),
      Stage::Order { from } => self.order_unit(cx, from),
      Stage::Loose { from } => self.loose(cx, from, out),
      Stage::Trailer => self.trailer(out),
      Stage::Done => Ok(Stage::Done),
      Stage::Refused(refused) => Err(refused),
    }
  }

  /// Reads a window's worth of the answer's objects into the wanted set: its kept units from unit `next` on (its runs,
  /// listed positions or table words, whichever its form keeps), copied as they are kept, so a unit reads its window
  /// and never the set again (A-745 item 4), and the wanted set ends equal to the answer's, in its form. A unit
  /// `size_of::<u64>()` bytes at least, so a clone's few runs are read at once whatever it holds.
  fn read_objects(&mut self, cx: &Context<'_>, next: usize) -> Result<Stage, StoreRefused> {
    let handles = handles(cx.store);
    let (after, read) = self
      .wanted
      .copy_window(self.answer.objects(), next, handles);
    self.counters.objects_read_most = self.counters.objects_read_most.max(to_u64(read));
    match after {
      Some(next) => Ok(Stage::Objects { next }),
      None => self.gather_from(0),
    }
  }

  /// Gathering run `run` from its first version; once every run is gathered, the wanted set made whole and counted.
  fn gather_from(&mut self, run: usize) -> Result<Stage, StoreRefused> {
    if let Some(versions) = self.answer.runs().get(run) {
      return Ok(Stage::Gather {
        run,
        version: versions.after.saturating_add(1),
        from: 0,
      });
    }
    self.wanted = self.wanted.union(&core::mem::take(&mut self.gathered));
    self.counted = self.wanted.len();
    u32::try_from(self.counted).map_err(|_| StoreRefused::PackTooLarge)?;
    Ok(Stage::Header)
  }

  /// D(k) of `green`'s version `version`: the set kept while that version's objects are gathered, or else read from the
  /// version's value (A-647 part 3), once a version.
  fn brought_of(
    &mut self,
    cx: &Context<'_>,
    green: u64,
    version: u64,
  ) -> Result<Positions, StoreRefused> {
    match self.reading.take() {
      Some((at, brought)) if at == (green, version) => Ok(brought),
      _ => cx
        .repository
        .brought(cx.store, green, version_index(green, version)?),
    }
  }

  /// One unit of gathering (module docs, **What it sends** 1): a version's objects joined at once when the filter sends
  /// everything; otherwise one object, judged by its row.
  fn gather(
    &mut self,
    cx: &Context<'_>,
    (run, version, from): (usize, u64, u64),
  ) -> Result<Stage, StoreRefused> {
    let Some(versions) = self.answer.runs().get(run).copied() else {
      return self.gather_from(run);
    };
    if version > versions.through {
      return self.gather_from(run.saturating_add(1));
    }
    let green = versions.green;
    let brought = self.brought_of(cx, green, version)?;
    let next_version = Stage::Gather {
      run,
      version: version.saturating_add(1),
      from: 0,
    };
    if from == 0 {
      let head = run_head(cx.repository, versions)?;
      if brought.contains(head) {
        self.gathered.insert(head);
      }
    }
    if self.sends_all {
      self.gathered = self.gathered.union(&brought);
      return Ok(next_version);
    }
    let Some(position) = brought.next_from(from) else {
      return Ok(next_version);
    };
    let (_, row, _) = cx.repository.stored_at(cx.store, position)?;
    if self.answer.admits(row.kind, row.len) {
      self.gathered.insert(position);
    }
    self.reading = Some(((green, version), brought));
    Ok(Stage::Gather {
      run,
      version,
      from: position.saturating_add(1),
    })
  }

  /// The header, counting the wanted objects; the runs next.
  fn header(&mut self, out: &mut impl Out) -> Result<Stage, StoreRefused> {
    let count = u32::try_from(self.counted).map_err(|_| StoreRefused::PackTooLarge)?;
    let mut header = entry::StackHeader::new();
    pack::put_header(count, &mut header);
    self.emit(header.as_slice(), out);
    Ok(self.run_from(0))
  }

  /// Sending run `run` from its first version; the cover once every run is sent.
  fn run_from(&self, run: usize) -> Stage {
    match self.answer.runs().get(run) {
      Some(versions) => Stage::Runs {
        run,
        version: versions.after.saturating_add(1),
        blobs: false,
      },
      None => Stage::CoverFrom,
    }
  }

  /// One fragment of a run (module docs, **What it sends** 1), then the next.
  fn send_run(
    &mut self,
    cx: &Context<'_>,
    (run, version, blobs): (usize, u64, bool),
  ) -> Result<Stage, StoreRefused> {
    let Some(versions) = self.answer.runs().get(run).copied() else {
      return Ok(Stage::CoverFrom);
    };
    if version > versions.through {
      return Ok(self.run_from(run.saturating_add(1)));
    }
    let green = versions.green;
    let at = version_index(green, version)?;
    if let Some(kept) = cx.repository.fragment_part(green, at, blobs) {
      let source = Source::Fragment {
        green,
        version: at,
        blobs,
      };
      self.take_part(source, kept, true);
    }
    Ok(if blobs {
      Stage::Runs {
        run,
        version: version.saturating_add(1),
        blobs: false,
      }
    } else {
      Stage::Runs {
        run,
        version,
        blobs: true,
      }
    })
  }

  /// Sends what of a kept part is still wanted (module docs, **What the client can read**): copied whole, or entry by
  /// entry. `run` says the part is a run's.
  fn take_part(&mut self, source: Source, kept: &Kept, run: bool) {
    let keep = kept.positions.intersection(&self.wanted);
    if keep.is_empty() {
      return;
    }
    let whole = keep.len() == kept.positions.len();
    let readable = (self.answer.ofs_delta() || kept.offsets == 0) && self.bases_read(kept, run);
    self.wanted = self.wanted.difference(&keep);
    self.sent = self.sent.union(&keep);
    if whole && readable {
      self.counters.parts_copied = self.counters.parts_copied.saturating_add(1);
      self.entries = self.entries.saturating_add(to_u64(kept.placed.len()));
      self.pending = Some(Pending::Copy {
        content: kept.content,
        len: kept.len,
        from: 0,
        to: kept.len,
      });
      return;
    }
    self.counters.parts_by_entry = self.counters.parts_by_entry.saturating_add(1);
    let chosen = if whole {
      Chosen::Every
    } else {
      let words = kept.placed.len().div_ceil(word_bits());
      Chosen::Marked {
        bits: vec![0; words],
        marking: Some(0),
        cursor: 0,
      }
    };
    self.by_entry = Some(ByEntry {
      source,
      keep,
      run,
      chosen,
      next: 0,
      moved: Vec::new(),
    });
  }

  /// Whether the client reads every base the part's reference deltas name (module docs): each sent already; for a run's
  /// part, or in the pack still to come, or, with no filter to ask, held by a thin client.
  fn bases_read(&self, kept: &Kept, run: bool) -> bool {
    let missing = kept.references.difference(&self.sent);
    if missing.is_empty() {
      return true;
    }
    run && ((self.answer.thin() && self.sends_all) || missing.is_subset(&self.wanted))
  }

  /// One entry of a part read entry by entry: judged, and sent if wanted; the part's reading, or `None` once its last
  /// entry is judged.
  fn next_entry(
    &mut self,
    cx: &mut Context<'_>,
    mut by_entry: ByEntry,
    out: &mut impl Out,
  ) -> Result<Option<ByEntry>, StoreRefused> {
    let kept = part_of(cx.repository, by_entry.source)?;
    if let Chosen::Marked {
      bits,
      marking,
      cursor,
    } = &mut by_entry.chosen
      && let Some(from) = *marking
    {
      let mut read = 0;
      *marking = mark(
        kept,
        &by_entry.keep,
        bits,
        (from, cursor),
        (marking_reads(cx.store), &mut read),
      );
      self.counters.marks_read_most = self.counters.marks_read_most.max(to_u64(read));
      return Ok(Some(by_entry));
    }
    let Some(index) = by_entry.chosen.next_at(by_entry.next, kept.placed.len()) else {
      return Ok(None);
    };
    let Some(entry) = kept.placed.get(index).copied() else {
      return Ok(None);
    };
    by_entry.next = index.saturating_add(1);
    self.counters.entries_judged = self.counters.entries_judged.saturating_add(1);
    let end = kept
      .placed
      .get(index.saturating_add(1))
      .map_or(kept.len, |after| after.offset);
    if !self.send_entry(cx, kept, &mut by_entry, (index, entry, end), out)? {
      // r165: its object's read met a let-go window and the turn stopped; the entry is judged again next.
      by_entry.next = index;
      self.counters.entries_judged = self.counters.entries_judged.saturating_sub(1);
    }
    Ok(Some(by_entry))
  }

  /// Sends a kept entry that ends at `end` in its part (module docs, **What the client can read**): whether it did; not
  /// where an entry sent whole read its object at a let-go window and the turn stopped, nothing of it written.
  fn send_entry(
    &mut self,
    cx: &mut Context<'_>,
    kept: &Kept,
    by_entry: &mut ByEntry,
    (index, entry, end): (usize, Placed, u64),
    out: &mut impl Out,
  ) -> Result<bool, StoreRefused> {
    let (header, kept_header) = read_header(cx.store, kept, entry.offset, self.format)?;
    let Some(representation) = self.readable(cx, kept, by_entry, &entry, header.representation)?
    else {
      let found = cx.repository.stored_at(cx.store, entry.position)?;
      // Its place noted before it is sent, as for every entry, and given back where it stops.
      let at = self.at;
      let Some(pending) = self.send_whole(cx, found, out)? else {
        return Ok(false);
      };
      by_entry.moved.push((index, at));
      self.entries = self.entries.saturating_add(1);
      self.counters.made_whole = self.counters.made_whole.saturating_add(1);
      self.pending = Some(pending);
      return Ok(true);
    };
    by_entry.moved.push((index, self.at));
    self.entries = self.entries.saturating_add(1);
    let mut written = entry::StackHeader::new();
    let header = Header {
      representation,
      size: header.size,
    };
    entry::write(header, self.at, &mut written).map_err(entry_refused)?;
    if written.as_slice() == kept_header.as_slice() {
      self.counters.entries_copied = self.counters.entries_copied.saturating_add(1);
    } else {
      self.counters.headers_rewritten = self.counters.headers_rewritten.saturating_add(1);
    }
    self.emit(written.as_slice(), out);
    self.pending = Some(Pending::Copy {
      content: kept.content,
      len: kept.len,
      from: entry.offset.saturating_add(to_u64(kept_header.len())),
      to: end,
    });
    Ok(true)
  }

  /// How the client reads a kept entry, kept as `kept_as`; `None` when it must be sent whole.
  fn readable(
    &self,
    cx: &Context<'_>,
    kept: &Kept,
    by_entry: &ByEntry,
    entry: &Placed,
    kept_as: Representation,
  ) -> Result<Option<Representation>, StoreRefused> {
    match kept_as {
      Representation::Whole(kind) => Ok(Some(Representation::Whole(kind))),
      Representation::OfsDelta { .. } => Ok(self.offset_base(kept, by_entry, entry)),
      Representation::RefDelta { base } => {
        let Some(position) = entry.base else {
          return Ok(None);
        };
        let reads = self.sent.contains(position)
          || (by_entry.run && (self.wanted.contains(position) || self.held(cx, position)?));
        Ok(reads.then_some(Representation::RefDelta { base }))
      }
    }
  }

  /// An offset delta's base as this pack holds it: at its new place, by offset for a client that reads them and by id
  /// otherwise; by id where it was sent before this part; `None` where the pack does not carry it.
  fn offset_base(&self, kept: &Kept, by_entry: &ByEntry, entry: &Placed) -> Option<Representation> {
    let offset = entry.base?;
    let index = kept
      .placed
      .binary_search_by_key(&offset, |placed| placed.offset)
      .ok()?;
    let base = kept.placed.get(index)?;
    let moved = by_entry
      .moved
      .binary_search_by_key(&index, |(sent, _)| *sent)
      .ok()
      .and_then(|at| by_entry.moved.get(at))
      .map(|(_, at)| *at);
    match moved {
      Some(moved) if self.answer.ofs_delta() => Some(Representation::OfsDelta { base: moved }),
      Some(_) => Some(Representation::RefDelta { base: base.id }),
      None if self.sent.contains(base.position) && !by_entry.keep.contains(base.position) => {
        Some(Representation::RefDelta { base: base.id })
      }
      None => None,
    }
  }

  /// Whether a thin client holds the object at `position` a run's delta names and the pack does not carry (module docs):
  /// it lies in what the client's version reaches, so it holds it where the filter would have sent it.
  fn held(&self, cx: &Context<'_>, position: u64) -> Result<bool, StoreRefused> {
    if !self.answer.thin() {
      return Ok(false);
    }
    if self.sends_all {
      return Ok(true);
    }
    let (_, row, _) = cx.repository.stored_at(cx.store, position)?;
    Ok(self.answer.admits(row.kind, row.len))
  }

  /// Reconciles `self.sampler_hold` against `self.encoder.sampler_bytes()` (A-856), dropping
  /// buffered samples cleanly without refusing the fetch when `admission` has no room.
  fn try_admit_sampler(&mut self, admission: &mut Admission) -> bool {
    let held = self.encoder.sampler_bytes();
    let prior = self.sampler_hold.as_ref().map_or(0, Hold::bytes);
    if held == prior {
      return true;
    }
    if let Some(old) = self.sampler_hold.take() {
      admission.release(old);
    }
    if held == 0 {
      return true;
    }
    match admission.hold(held) {
      Ok(hold) => {
        self.sampler_hold = Some(hold);
        true
      }
      Err(_) => {
        self.encoder.clear_sampler();
        false
      }
    }
  }

  /// Drops buffered sampler bytes and returns `self.sampler_hold` to `admission`.
  fn release_sampler(&mut self, admission: &mut Admission) {
    self.encoder.clear_sampler();
    if let Some(hold) = self.sampler_hold.take() {
      admission.release(hold);
    }
  }

  /// Starts either immediate `Pending::Deflate` (emitting `header` now) or cooperative
  /// `Pending::Sample` (one trial level per unit, emitting `header` once sampling completes).
  fn begin_deflate_or_sample(
    &mut self,
    cx: &mut Context<'_>,
    (kind, sample, header, from, len): (Kind, &[u8], entry::StackHeader, Deflated, u64),
    out: &mut impl Out,
  ) -> Pending {
    if !self.levels.has_kind(kind) {
      cx.repository.copy_levels_into(&mut self.levels);
    }
    let learning = Learning {
      window: &mut self.window,
      levels: &mut self.levels,
      depth: self.depth,
      exchange: cx.exchange,
    };
    let choice = self
      .encoder
      .prepare_level(kind, sample, cx.store.window(), &learning);
    let admitted = self.try_admit_sampler(cx.admission);
    match choice {
      LevelChoice::Sample { level } if admitted => Pending::Sample(Box::new(Sampling {
        kind,
        level,
        header,
        from,
        len,
      })),
      LevelChoice::Ready(level) => {
        self.emit(header.as_slice(), out);
        Pending::Deflate(Deflating {
          from,
          len,
          next: 0,
          compress: super::deflaters::deflater(level),
        })
      }
      LevelChoice::Sample { .. } => {
        let level = fragment::provisional_level(cx.exchange);
        self.emit(header.as_slice(), out);
        Pending::Deflate(Deflating {
          from,
          len,
          next: 0,
          compress: super::deflaters::deflater(level),
        })
      }
    }
  }

  /// An object sent whole: its header now (or after cooperative sampling), and what deflates its
  /// bytes a window a unit, at the level learned for its kind or chosen by sampling.
  fn send_whole(
    &mut self,
    cx: &mut Context<'_>,
    (id, row, stored): (ObjectId, ObjectRow, StoredAt),
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let mut written = entry::StackHeader::new();
    let header = Header {
      representation: Representation::Whole(row.kind),
      size: row.len,
    };
    entry::write(header, self.at, &mut written).map_err(entry_refused)?;
    let (first, from) = match stored {
      StoredAt::Whole(content) => (
        cx.store
          .window_at(&content, row.len, 0)
          .ok_or(StoreRefused::Unreadable { id })?,
        Deflated::Content(content),
      ),
      StoredAt::InPack(_) => {
        // Nothing of it written yet: a stop takes it again whole.
        let Some(bytes) = self.read_or_stop(cx, &stored, (id, row.len))? else {
          return Ok(None);
        };
        let bytes = bytes.into_owned();
        let first = bytes.get(..cx.store.window()).unwrap_or(&bytes).to_vec();
        (Cow::Owned(first), Deflated::Read(bytes))
      }
    };
    Ok(Some(self.begin_deflate_or_sample(
      cx,
      (row.kind, &first, written, from, row.len),
      out,
    )))
  }

  /// One unit of what is owed: a window of kept bytes copied, one cooperative zlib level sample,
  /// a window of an object or a delta deflated, one cooperative loose encode step, or a unit of a
  /// search; what is owed after it.
  fn owed(
    &mut self,
    cx: &mut Context<'_>,
    pending: Pending,
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    match pending {
      Pending::Copy {
        content,
        len,
        from,
        to,
      } => self.copy_window(cx.store, (content, len), (from, to), out),
      Pending::Sample(sampling) => self.sample_unit(cx, sampling, out),
      Pending::Deflate(deflating) => self.deflate_window(cx, deflating, out),
      Pending::Put(putting) => self.put_unit(cx, putting, out),
      Pending::Search(searching) => self.search_unit(cx, searching, out),
    }
  }

  /// Executes exactly ONE cooperative zlib level trial for `sampling`, transitioning to
  /// `Pending::Deflate` once all `0..LEVELS` have been sampled (A-718).
  fn sample_unit(
    &mut self,
    cx: &mut Context<'_>,
    mut sampling: Box<Sampling>,
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let had_level = self.levels.has_kind(sampling.kind);
    let mut learning = Learning {
      window: &mut self.window,
      levels: &mut self.levels,
      depth: self.depth,
      exchange: cx.exchange,
    };
    let mut budget = fragment::SampleBudget {
      clock: cx.clock,
      start_ns: cx.start_ns,
      quantum_ns: cx.quantum_ns,
    };
    let next = self
      .encoder
      .sample_step(
        sampling.kind,
        &[],
        (sampling.level, cx.store.window()),
        &mut learning,
        &mut budget,
      )
      .map_err(StoreRefused::Encoding)?;
    let _ = self.try_admit_sampler(cx.admission);
    match next {
      LevelChoice::Sample { level } => {
        sampling.level = level;
        Ok(Some(Pending::Sample(sampling)))
      }
      LevelChoice::Ready(chosen) => {
        if !had_level && self.levels.has_kind(sampling.kind) {
          cx.repository.note_levels(&self.levels);
        }
        self.emit(sampling.header.as_slice(), out);
        Ok(Some(Pending::Deflate(Deflating {
          from: sampling.from,
          len: sampling.len,
          next: 0,
          compress: super::deflaters::deflater(chosen),
        })))
      }
    }
  }

  /// Executes ONE cooperative step of encoding a loose object `<= store.window()` (one delta
  /// search step, one zlib level trial, or one deflate slice, A-718).
  fn put_unit(
    &mut self,
    cx: &mut Context<'_>,
    mut putting: Box<Putting>,
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let kind = putting.kind();
    let had_level = self.levels.has_kind(kind);
    let window = cx.store.window().max(1);
    let unit = putting.unit_bytes(&cx.exchange.rates, cx.quantum_ns, window);
    let mut learning = Learning {
      window: &mut self.window,
      levels: &mut self.levels,
      depth: self.depth,
      exchange: cx.exchange,
    };
    let mut budget = fragment::SampleBudget {
      clock: cx.clock,
      start_ns: cx.start_ns,
      quantum_ns: cx.quantum_ns,
    };
    let stepped = self
      .encoder
      .step(&mut putting, &mut learning, (unit, window), &mut budget)
      .map_err(StoreRefused::Encoding)?;
    if !self.try_admit_sampler(cx.admission) && putting.sampling() {
      putting
        .abort_sampling(cx.exchange)
        .map_err(StoreRefused::Encoding)?;
    }
    if !had_level && self.levels.has_kind(kind) {
      cx.repository.note_levels(&self.levels);
    }
    match stepped {
      Put::More(bytes) => {
        if !bytes.is_empty() {
          self.emit(&bytes, out);
        }
        Ok(Some(Pending::Put(putting)))
      }
      Put::Done(bytes, placed) => {
        if !bytes.is_empty() {
          self.emit(&bytes, out);
        }
        if placed.stored == Stored::Whole {
          self.counters.loose_whole = self.counters.loose_whole.saturating_add(1);
        } else {
          self.counters.loose_deltas = self.counters.loose_deltas.saturating_add(1);
        }
        Ok(None)
      }
    }
  }

  /// The bytes from `from` to `to` of a kept content, as far as the window `from` lies in holds them.
  fn copy_window(
    &mut self,
    store: &ContentStore,
    (content, len): (ContentId, u64),
    (from, to): (u64, u64),
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    if from >= to {
      return Ok(None);
    }
    let window = to_u64(store.window());
    let index = from.checked_div(window).unwrap_or(0);
    let start = index.saturating_mul(window);
    let Some(bytes) = store.window_at(&content, len, index) else {
      // A-864 piece 2: a window let go stops the copy where it is, nothing written, the first time it is met.
      let waited = packed::Waited {
        pack: content,
        len,
        offset: from,
      };
      if store.away_window(&content, len, from).is_some() && self.stop_at(store, waited) {
        return Ok(Some(Pending::Copy {
          content,
          len,
          from,
          to,
        }));
      }
      return Err(StoreRefused::FragmentUnreadable);
    };
    let upto = to.min(start.saturating_add(to_u64(bytes.len())));
    let piece = within(
      &bytes,
      from.saturating_sub(start),
      upto.saturating_sub(start),
    )?;
    if upto <= from {
      return Err(StoreRefused::FragmentUnreadable);
    }
    self.emit(piece, out);
    if upto >= to {
      return Ok(None);
    }
    Ok(Some(Pending::Copy {
      content,
      len,
      from: upto,
      to,
    }))
  }

  /// The next window of an object or a delta being deflated, fed and what it gave sent; the stream ended after its
  /// last, and a delta's hold given back.
  fn deflate_window(
    &mut self,
    cx: &mut Context<'_>,
    mut deflating: Deflating,
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let window = to_u64(cx.store.window());
    let windows = deflating.len.div_ceil(window).max(1);
    let bytes = match &deflating.from {
      Deflated::Content(content) => cx
        .store
        .window_at(content, deflating.len, deflating.next)
        .ok_or(StoreRefused::FragmentUnreadable)?,
      Deflated::Made { delta, .. } | Deflated::Read(delta) => {
        Cow::Borrowed(made_window(delta, window, deflating.next)?)
      }
    };
    let last = deflating.next.saturating_add(1) >= windows;
    let given = deflating
      .compress
      .state()
      .and_then(|state| fragment::deflate_more(state, &bytes, last))
      .map_err(StoreRefused::Encoding)?;
    self.emit(&given, out);
    if last {
      if let Deflated::Made { hold, .. } = deflating.from {
        cx.admission.release(hold);
      }
      return Ok(None);
    }
    deflating.next = deflating.next.saturating_add(1);
    Ok(Some(Pending::Deflate(deflating)))
  }

  /// Streams one `ContentStore` window of a verified self-contained packfile verbatim without
  /// re-hashing or re-packing (Path A), using a BLAKE3-verified [`crate::upload::DirectWindow`]
  /// bypass when the window is `Away` and stopping cleanly otherwise for `read_ahead` bring-back.
  fn copy_direct_pack_window(
    &mut self,
    store: &ContentStore,
    (content, len, from): (ContentId, u64, u64),
    out: &mut impl Out,
  ) -> Result<Stage, StoreRefused> {
    if self.direct_rejected {
      return Err(StoreRefused::FragmentUnreadable);
    }
    if from == 0 && !self.direct_counted {
      self.direct_counted = true;
      self.counters.direct_pack_streams = self.counters.direct_pack_streams.saturating_add(1);
    }
    if from >= len {
      return Ok(Stage::Done);
    }
    let window = to_u64(store.window()).max(1);
    let index = from.checked_div(window).unwrap_or(0);
    let start = index.saturating_mul(window);
    if let Some(bytes) = store.window_at(&content, len, index) {
      let _ = self.take_matching_direct_window(content, len, index);
      return self.emit_direct_pack_slice((content, len, from, start), &bytes, out);
    }
    if let Some(bypass) = self.take_matching_direct_window(content, len, index) {
      verify_direct_bypass(store, (content, len, from, index, start), &bypass)?;
      self.counters.direct_pack_bypass_windows =
        self.counters.direct_pack_bypass_windows.saturating_add(1);
      return self.emit_direct_pack_slice((content, len, from, start), bypass.hashed.bytes(), out);
    }
    let waited = packed::Waited {
      pack: content,
      len,
      offset: from,
    };
    if store.away_window(&content, len, from).is_some() && self.stop_at(store, waited) {
      return Ok(Stage::DirectPack { content, len, from });
    }
    Err(StoreRefused::FragmentUnreadable)
  }

  /// Emits the requested byte range of one `Stage::DirectPack` window and returns the next stage.
  fn emit_direct_pack_slice(
    &mut self,
    (content, len, from, start): (ContentId, u64, u64, u64),
    bytes: &[u8],
    out: &mut impl Out,
  ) -> Result<Stage, StoreRefused> {
    let upto = len.min(start.saturating_add(to_u64(bytes.len())));
    let piece = within(
      bytes,
      from.saturating_sub(start),
      upto.saturating_sub(start),
    )?;
    if upto <= from {
      return Err(StoreRefused::FragmentUnreadable);
    }
    out.put(piece);
    self.at = self.at.saturating_add(to_u64(piece.len()));
    Ok(if upto >= len {
      Stage::Done
    } else {
      Stage::DirectPack {
        content,
        len,
        from: upto,
      }
    })
  }

  /// Chooses between sequential `[b"o", b"p")` index scan (`OrderScan`) and contiguous-run
  /// position-range lookups (`Order`) by [`index_pass_pays`].
  fn begin_order(&self, cx: &Context<'_>) -> Stage {
    if self.wanted.is_empty() {
      return Stage::Loose { from: 0 };
    }
    if index_pass_pays(self.wanted.len(), cx.repository.next_position()) {
      Stage::OrderScan { after: None }
    } else {
      Stage::Order { from: 0 }
    }
  }

  /// The greens whose kept parts may cover what is left: those a head of whose versions is still wanted, the largest
  /// base pack first (module docs, **What it sends** 2). Skips cover and holders directly when no kept fragments or
  /// base packs exist in the repository.
  fn cover_from(&self, cx: &Context<'_>) -> Stage {
    if cx.repository.kept_fragment_bytes() == 0 && !cx.repository.has_base_packs() {
      return self.begin_order(cx);
    }
    let mut wanted: Vec<u64> = cx
      .repository
      .heads()
      .filter(|(_, head)| self.wanted.contains(*head))
      .map(|(green, _)| green)
      .collect();
    wanted.dedup();
    let mut greens: Vec<(u64, u64)> = wanted
      .into_iter()
      .map(|green| (green, base_len(cx.repository, green)))
      .collect();
    greens.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Stage::Cover {
      greens: greens.into_iter().map(|(green, _)| green).collect(),
      at: 0,
      part: Part::Base { blobs: false },
    }
  }

  /// Offers green `greens[at]`'s `part` to the cover; the next part, the next green's first, or what no part covers.
  fn cover(
    &mut self,
    cx: &Context<'_>,
    greens: Vec<u64>,
    at: usize,
    part: Part,
  ) -> Result<Stage, StoreRefused> {
    let Some(green) = greens.get(at).copied() else {
      if cx.repository.kept_fragment_bytes() == 0 {
        return Ok(self.begin_order(cx));
      }
      return Ok(Stage::Holders {
        from: 0,
        offered: BTreeSet::new(),
      });
    };
    if let Some((source, kept)) = offered(cx.repository, green, part) {
      self.take_part(source, kept, false);
    }
    Ok(match after(cx.repository, green, part) {
      Some(part) => Stage::Cover { greens, at, part },
      None => Stage::Cover {
        greens,
        at: at.saturating_add(1),
        part: Part::Base { blobs: false },
      },
    })
  }

  /// One object still wanted (module docs, **What it sends** 2): the parts of the version its row says brought it
  /// offered, once each, reading kind from `Repository::kind_at` with zero index lookups.
  fn holders(
    &mut self,
    cx: &Context<'_>,
    from: u64,
    mut offered: BTreeSet<(u64, u64, bool)>,
  ) -> Result<Stage, StoreRefused> {
    let Some(position) = self.wanted.next_from(from) else {
      return Ok(self.begin_order(cx));
    };
    let kind = cx
      .repository
      .kind_at(position)
      .ok_or(StoreRefused::NoPosition { position })?;
    let blobs = kind == Kind::Blob;
    if let Some((green, version)) = cx.repository.bringer_of(position)
      && offered.insert((green, version, blobs))
      && let Ok(version) = usize::try_from(version)
      && let Some(kept) = cx.repository.fragment_part(green, version, blobs)
    {
      let source = Source::Fragment {
        green,
        version,
        blobs,
      };
      self.take_part(source, kept, false);
    }
    Ok(Stage::Holders {
      from: position.saturating_add(1),
      offered,
    })
  }

  /// Whether `refused`, a read's refusal, met a let-go window the stream stops at ([`Upload::stop_at`]).
  fn stopped_by(&mut self, store: &ContentStore, refused: &packed::PackedRefused) -> bool {
    refused
      .waited()
      .is_some_and(|waited| self.stop_at(store, waited))
  }

  /// Stops the turn at `waited`'s let-go window, named for its driver to bring back ([`Upload::waiting`]); whether it
  /// stopped. The same window met again with no unit done since it was to be brought back is not stopped at: the read
  /// refuses typed, as one of a window that cannot be read does, so a stop always makes progress or ends.
  fn stop_at(&mut self, store: &ContentStore, waited: packed::Waited) -> bool {
    let window = to_u64(store.window()).max(1);
    let at = (waited.pack, waited.offset.checked_div(window).unwrap_or(0));
    if self.last_stop == Some(at) {
      return false;
    }
    self.last_stop = Some(at);
    self.stopped_any = true;
    self.counters.stops = self.counters.stops.saturating_add(1);
    self.waiting.set(Some(waited));
    true
  }

  /// A search's next read of the object `(id, len, stored)` into `bytes` ([`read_window`]): one lying in its pack read
  /// whole at once, or, where that read met a let-go window, the turn stopped and nothing read, so the search reads it
  /// again next turn (r165); whether a read is still due.
  fn read_window(
    &mut self,
    cx: &Context<'_>,
    (id, len, stored): (ObjectId, u64, StoredAt),
    bytes: &mut Vec<u8>,
  ) -> Result<bool, StoreRefused> {
    if matches!(stored, StoredAt::InPack(_)) && to_u64(bytes.len()) < len {
      if let Some(read) = self.read_or_stop(cx, &stored, (id, len))? {
        *bytes = read.into_owned();
      }
      return Ok(true);
    }
    read_window(cx, (id, len, stored), bytes)
  }

  /// `stored`'s `len` bytes, the object `id`, read where it lies; none where the read met a let-go window and the turn
  /// stopped at it ([`Upload::stop_at`]), so the unit reading it is taken again once it is brought back (main 01a20182's
  /// r165: git/git's mirror clone after the push's let-go refused `Unreadable` 16,270,345 bytes in, an object read to be
  /// encoded afresh where only a reused entry's read stopped). Refused where the read met no let-go window, or the same
  /// one again with nothing done since.
  fn read_or_stop<'s>(
    &mut self,
    cx: &Context<'s>,
    stored: &StoredAt,
    (id, len): (ObjectId, u64),
  ) -> Result<Option<Cow<'s, [u8]>>, StoreRefused> {
    // A note an earlier read left is not this read's: the window stopped at is the one this read met.
    let _ = cx.repository.waiting();
    if let Some(bytes) = cx.repository.read_stored(cx.store, stored, len) {
      return Ok(Some(bytes));
    }
    match cx.repository.waiting() {
      Some(waited) if self.stop_at(cx.store, waited) => Ok(None),
      _ => Err(StoreRefused::Unreadable { id }),
    }
  }

  /// Whether a unit stopped at a let-go window ([`Upload::waiting`]) not yet taken.
  pub fn is_waiting(&self) -> bool {
    let waiting = self.waiting.take();
    self.waiting.set(waiting);
    waiting.is_some()
  }

  /// The let-go window the stream's last turn stopped at, its unit kept to be taken again once the window is brought
  /// back (goal 93 item 2a; A-864 piece 2): taken, so the next turn reads on. None where the turn met none.
  pub fn waiting(&self) -> Option<packed::Waited> {
    self.waiting.take()
  }

  /// Where the stream's next turn begins to read a pushed pack (A-864 piece 2, a turn's windows brought back ahead of
  /// it): the pack, its length and the offset, from the copy under way or the loose stage's next object in its order;
  /// the stage reads each pack front to back from there. None where it reads no pack next.
  pub fn reading_next(&self) -> Option<packed::Waited> {
    // Only once the stream has met a let-go window: a pack held whole has nothing to bring back.
    if !self.stopped_any || self.direct_rejected {
      return None;
    }
    // A pushed entry's check under way reads on from where it stopped.
    if let Some(checking) = &self.checking {
      return Some(packed::Waited {
        pack: checking.place.pack,
        len: checking.place.len,
        offset: checking.place.offset.saturating_add(checking.check.at()),
      });
    }
    if let Some(Pending::Copy {
      content, len, from, ..
    }) = &self.pending
    {
      return Some(packed::Waited {
        pack: *content,
        len: *len,
        offset: *from,
      });
    }
    if let Stage::DirectPack { content, len, from } = self.stage {
      return Some(packed::Waited {
        pack: content,
        len,
        offset: from,
      });
    }
    let Stage::Loose { from } = self.stage else {
      return None;
    };
    let entry = *self.order.get(usize::try_from(from).ok()?)?;
    let (pack, len) = *self.pack_lens.get(usize::try_from(entry.pack).ok()?)?;
    Some(packed::Waited {
      pack,
      len,
      offset: entry.offset,
    })
  }

  /// Registers `pack` (with `len`) in `self.packs`/`self.pack_lens`, returning its `u32` ordinal.
  fn pack_ordinal(&mut self, pack: ContentId, len: u64) -> Result<u32, StoreRefused> {
    if let Some(&ordinal) = self.packs.get(&pack) {
      return Ok(ordinal);
    }
    let ordinal = u32::try_from(self.pack_lens.len()).map_err(|_| StoreRefused::PackTooLarge)?;
    self.pack_lens.push((pack, len));
    self.packs.insert(pack, ordinal);
    Ok(ordinal)
  }

  /// Charges and appends one [`OrderedEntry`] decoded from an index object row.
  fn push_ordered_meta(
    &mut self,
    cx: &mut Context<'_>,
    content: ContentId,
    (kind, obj_len, position, packed): (Kind, u64, u64, Option<rows::PackedRow>),
  ) -> Result<(), StoreRefused> {
    cx.admission
      .charge_items::<OrderedEntry>(1)
      .map_err(|_| StoreRefused::PackTooLarge)?;
    let entry = match packed {
      Some(packed) => {
        let len = cx.repository.pack_len(&content);
        let pack = self.pack_ordinal(content, len)?;
        OrderedEntry {
          pack,
          offset: packed.offset,
          position,
          kind,
          obj_len,
          raw_len: packed.len,
          crc: packed.crc,
          base_plus_one: packed.base.map_or(0, |b| b.saturating_add(1)),
        }
      }
      None => OrderedEntry {
        pack: WHOLE_PACK_ORDINAL,
        offset: position,
        position,
        kind,
        obj_len,
        raw_len: 0,
        crc: 0,
        base_plus_one: 0,
      },
    };
    self.order.push(entry);
    Ok(())
  }

  /// One unit of sequential `[b"o", b"p")` index scanning (`Stage::OrderScan`): streams up to one
  /// window's worth of [`OrderedEntry`] rows sequentially, yielding as soon as the turn's quantum
  /// is spent so large repositories never overrun a shard quantum.
  fn order_scan_unit(
    &mut self,
    cx: &mut Context<'_>,
    after: Option<rows::RowKey>,
  ) -> Result<Stage, StoreRefused> {
    let start: &[u8] = after
      .as_ref()
      .map_or(&[rows::OBJECT_KEY], rows::RowKey::as_slice);
    let end = &[rows::POSITION_KEY];
    let limit = order_entries(cx.store);
    let mut scanned = 0_usize;
    for row in cx.repository.index().iter_range(cx.store, (start, end)) {
      if after
        .as_ref()
        .is_some_and(|prev| row.key() == prev.as_slice())
      {
        continue;
      }
      scanned = scanned.saturating_add(1);
      let key = row.key();
      let stop = scanned >= limit || cx.turn_spent();
      let next_after = stop.then(|| rows::RowKey::from_slice(key)).flatten();
      if let Some(meta) = rows::decode_order_meta(row.payload())
        && self.wanted.contains(meta.2)
        && let Some(content) = row.contents().next()
      {
        self.push_ordered_meta(cx, content, meta)?;
      }
      if let Some(next) = next_after {
        return Ok(Stage::OrderScan { after: Some(next) });
      }
    }
    if to_u64(self.order.len()) != self.wanted.len() {
      let missing = self.first_missing_ordered();
      return Err(StoreRefused::NoPosition { position: missing });
    }
    Ok(self.finish_order(cx))
  }

  /// Sorts `self.order` by `(pack, offset, position)` and upgrades `self.loose_at` to a dense
  /// position array when the loose set exceeds one window of position words and is dense relative
  /// to `repository.next_position()`.
  fn finish_order(&mut self, cx: &mut Context<'_>) -> Stage {
    self.order.sort_unstable();
    let min_dense = handles(cx.store).max(1);
    self.loose_at.try_dense(
      cx.repository.next_position(),
      (self.order.len(), min_dense),
      cx.admission,
    );
    Stage::Loose { from: 0 }
  }

  /// Returns the first wanted position absent from `self.order` when `order_scan_unit` finds a gap.
  fn first_missing_ordered(&self) -> u64 {
    let mut seen: Vec<u64> = self.order.iter().map(|entry| entry.position).collect();
    seen.sort_unstable();
    self
      .wanted
      .iter()
      .find(|pos| seen.binary_search(pos).is_err())
      .unwrap_or(0)
  }

  /// One unit of the loose stage's order for sparse `wanted` sets (A-864 piece 1): scans up to one
  /// window's worth of contiguous wanted positions sequentially via `Index::iter_range` over `b'p'`
  /// and decodes each object row without heap allocations (`rows::decode_order_meta`), yielding as
  /// soon as the turn's quantum is spent so random `Index::get` probes never overrun a shard step.
  fn order_unit(&mut self, cx: &mut Context<'_>, from: u64) -> Result<Stage, StoreRefused> {
    let Some(first) = self.wanted.next_from(from) else {
      return Ok(self.finish_order(cx));
    };
    let limit = to_u64(order_entries(cx.store));
    let mut run_end = first.saturating_add(1);
    while run_end.saturating_sub(first) < limit && self.wanted.contains(run_end) {
      run_end = run_end.saturating_add(1);
    }
    let start_key = rows::position_key(first);
    let end_key = rows::position_key(run_end);
    let mut expected = first;
    for pos_row in cx
      .repository
      .index()
      .iter_range(cx.store, (start_key.as_slice(), end_key.as_slice()))
    {
      let id = rows::position_id(self.format, pos_row.payload())
        .ok_or(StoreRefused::NoPosition { position: expected })?;
      let found = cx
        .repository
        .index()
        .get(cx.store, &rows::object_key(&id))
        .ok_or(StoreRefused::Missing { id })?;
      let content = found
        .contents()
        .next()
        .ok_or(StoreRefused::Unreadable { id })?;
      let meta = rows::decode_order_meta(found.payload()).ok_or(StoreRefused::Unreadable { id })?;
      if meta.2 != expected {
        return Err(StoreRefused::NoPosition { position: expected });
      }
      self.push_ordered_meta(cx, content, meta)?;
      expected = expected.saturating_add(1);
      if expected < run_end && cx.turn_spent() {
        return Ok(Stage::Order { from: expected });
      }
    }
    if expected < run_end {
      return Err(StoreRefused::NoPosition { position: expected });
    }
    Ok(Stage::Order { from: run_end })
  }

  /// The loose stage after the object at `position`, taken at `from` with `next` after it, stopped at a let-go window
  /// (A-864 piece 2; r165): nothing of it written or kept, it is taken again next, its charge kept for it.
  fn retaken(&mut self, position: u64, (from, next): (u64, Stage)) -> Stage {
    self.loose_at.remove(position);
    self.prepaid.insert(position);
    if matches!(next, Stage::Loose { from: after } if after == from) {
      self.ahead.push(position);
    }
    Stage::Loose { from }
  }

  /// The object [`Self::loose`] takes this turn, its cached [`OrderedEntry`] (if taken from
  /// `self.order` rather than popped from `self.ahead`), and the next `from` index.
  fn loose_next(
    &mut self,
    admission: &mut Admission,
    from: u64,
  ) -> Result<(u64, Option<OrderedEntry>, u64), Stage> {
    if let Some(position) = self.ahead.pop() {
      return Ok((position, None, from));
    }
    let Some(&entry) = usize::try_from(from).ok().and_then(|at| self.order.get(at)) else {
      self.encoder.clear_recent();
      self.release_sampler(admission);
      return Err(Stage::Trailer);
    };
    let next_from = from.saturating_add(1);
    if self.loose_at.contains(entry.position) {
      return Err(Stage::Loose { from: next_from });
    }
    Ok((entry.position, Some(entry), next_from))
  }

  /// Outcome of attempting direct reuse from cached [`OrderedEntry`] metadata before touching the
  /// LSM index.
  fn fast_reuse_ordered(
    &mut self,
    cx: &mut Context<'_>,
    entry: OrderedEntry,
    (from, next_from): (u64, u64),
    out: &mut impl Out,
  ) -> Result<FastReuse, StoreRefused> {
    #[cfg(test)]
    if REUSE_OFF.with(core::cell::Cell::get) || KEPT_OFF.with(core::cell::Cell::get) {
      return Ok(FastReuse::NotApplicable);
    }
    if entry.pack == WHOLE_PACK_ORDINAL || entry.raw_len == 0 {
      return Ok(FastReuse::NotApplicable);
    }
    let Some(&(pack, len)) = usize::try_from(entry.pack)
      .ok()
      .and_then(|idx| self.pack_lens.get(idx))
    else {
      return Ok(FastReuse::NotApplicable);
    };
    let place = InPack {
      pack,
      len,
      offset: entry.offset,
    };
    self.note_pack_read(place);
    let packed = rows::PackedRow {
      offset: entry.offset,
      len: entry.raw_len,
      crc: entry.crc,
      base: entry.base_plus_one.checked_sub(1),
    };
    let next = Stage::Loose { from: next_from };
    match self.reused_as_kept_meta(cx, (entry.kind, entry.obj_len, place, packed), out)? {
      Some(Reuse::Sent(pending)) => {
        self.entries = self.entries.saturating_add(1);
        self.pending = Some(pending);
        Ok(FastReuse::Done(next))
      }
      Some(Reuse::Emitted) => {
        self.entries = self.entries.saturating_add(1);
        Ok(FastReuse::Done(next))
      }
      Some(Reuse::BaseFirst(base)) => Ok(FastReuse::Done(self.defer_for_base(
        entry.position,
        base,
        from,
      ))),
      Some(Reuse::Stopped) => Ok(FastReuse::Done(self.retaken(entry.position, (from, next)))),
      Some(Reuse::Encode) => Ok(FastReuse::Encode),
      None => Ok(FastReuse::Rebuild),
    }
  }

  /// Puts `position` back behind its still-wanted delta `base` on `self.ahead`.
  fn defer_for_base(&mut self, position: u64, base: u64, from: u64) -> Stage {
    self.loose_at.remove(position);
    self.prepaid.insert(position);
    self.ahead.push(position);
    self.ahead.push(base);
    Stage::Loose { from }
  }

  /// Notes a packed entry read at `place`, counting backward reads within the same pack.
  fn note_pack_read(&mut self, place: InPack) {
    if self
      .last_read
      .is_some_and(|(pack, offset)| pack == place.pack && place.offset < offset)
    {
      self.counters.backward_reads = self.counters.backward_reads.saturating_add(1);
    }
    self.last_read = Some((place.pack, place.offset));
  }

  /// One object no part covered (module docs, **What it sends** 3): tries direct reuse from cached
  /// [`OrderedEntry`] metadata with zero LSM lookups first; falls back to `stored_at` only on
  /// CRC32 mismatch, whole non-pack storage, delta re-encoding, or `ahead` bases.
  fn loose(
    &mut self,
    cx: &mut Context<'_>,
    from: u64,
    out: &mut impl Out,
  ) -> Result<Stage, StoreRefused> {
    let (position, entry, next_from) = match self.loose_next(cx.admission, from) {
      Ok(taken) => taken,
      Err(stage) => return Ok(stage),
    };
    self.charge_placement_once(cx, position)?;
    self.loose_at.insert(position, self.at);
    let fast = match entry {
      Some(entry) => self.fast_reuse_ordered(cx, entry, (from, next_from), out)?,
      None => FastReuse::NotApplicable,
    };
    let need_reuse = match fast {
      FastReuse::Done(stage) => return Ok(stage),
      FastReuse::Encode => None,
      FastReuse::Rebuild => Some(false),
      FastReuse::NotApplicable => Some(true),
    };
    let next = Stage::Loose { from: next_from };
    let (id, row, stored) = cx.repository.stored_at(cx.store, position)?;
    if let Some(try_kept) = need_reuse {
      let reused = if try_kept {
        self.reused(cx, (id, &row, stored, position), out)?
      } else {
        self.reused_rebuild(cx, (id, &row, stored, position), out)?
      };
      match reused {
        Reuse::Sent(pending) => {
          self.entries = self.entries.saturating_add(1);
          self.pending = Some(pending);
          return Ok(next);
        }
        Reuse::Emitted => {
          self.entries = self.entries.saturating_add(1);
          return Ok(next);
        }
        Reuse::BaseFirst(base) => return Ok(self.defer_for_base(position, base, from)),
        Reuse::Stopped => return Ok(self.retaken(position, (from, next))),
        Reuse::Encode => {}
      }
    }
    self.loose_encode_fallback(cx, (id, row, stored, position), (from, next), out)
  }

  /// Encodes a loose object afresh (whole or delta-searched) when pack reuse did not apply.
  fn loose_encode_fallback(
    &mut self,
    cx: &mut Context<'_>,
    (id, row, stored, position): (ObjectId, ObjectRow, StoredAt, u64),
    (from, next): (u64, Stage),
    out: &mut impl Out,
  ) -> Result<Stage, StoreRefused> {
    if row.len > to_u64(cx.store.window()) {
      let Some(pending) = self.loose_large(cx, (id, row, stored), out)? else {
        return Ok(self.retaken(position, (from, next)));
      };
      self.entries = self.entries.saturating_add(1);
      self.pending = Some(pending);
      return Ok(next);
    }
    // r165: an object encoded afresh is read where it lies; a let-go window stops the turn, as a reused entry's does.
    let Some(bytes) = self.read_or_stop(cx, &stored, (id, row.len))? else {
      return Ok(self.retaken(position, (from, next)));
    };
    self.entries = self.entries.saturating_add(1);
    let bytes = bytes.into_owned();
    let object = ToEncode {
      id,
      position,
      kind: row.kind,
      bytes,
      named: None,
    };
    self.pending = Some(self.encode_loose(cx, object));
    Ok(next)
  }

  /// Charges the placement of the object at `position` to the request's admission once (codex-review, 2026-11-22: a
  /// retaken object charged again made the count of a released pack's stops decide whether a request fit): one charged
  /// before a stop or its base's turn keeps its charge.
  fn charge_placement_once(
    &mut self,
    cx: &mut Context<'_>,
    position: u64,
  ) -> Result<(), StoreRefused> {
    if self.loose_at.is_dense() || self.prepaid.remove(&position) {
      return Ok(());
    }
    if cx.admission.charge_items::<(u64, u64)>(1).is_err() {
      if self.sampler_hold.is_some() {
        self.release_sampler(cx.admission);
        cx.admission
          .charge_items::<(u64, u64)>(1)
          .map_err(|_| StoreRefused::PackTooLarge)?;
      } else {
        return Err(StoreRefused::PackTooLarge);
      }
    }
    Ok(())
  }

  /// Begins cooperative encoding of `object` with the fragments' encoder (one delta trial, level
  /// sample, or deflate slice per [`Upload::step`] unit, A-718).
  fn encode_loose(&mut self, cx: &Context<'_>, object: ToEncode) -> Pending {
    let kind = object.kind;
    if !self.levels.has_kind(kind) {
      cx.repository.copy_levels_into(&mut self.levels);
    }
    let learning = Learning {
      window: &mut self.window,
      levels: &mut self.levels,
      depth: self.depth,
      exchange: cx.exchange,
    };
    Pending::Put(Box::new(self.encoder.begin(object, self.at, &learning)))
  }

  /// `id`'s pushed entry sent on as it lies (A-859, git's pack reuse), once its check holds (a whole entry's data
  /// inflates to the object its name says; a delta's, applied to its base, to the object, which its name says) and its
  /// base precedes it in this pack: sent already, or placed by this loose stage before it, its base placed first where it
  /// is still wanted (git's `write_one`). The delta goes as an offset delta to a base the loose stage placed where the
  /// client said `ofs-delta`, otherwise by its base's name. Its header written, what copies its data a window a unit;
  /// its base's position to place first; or none, to encode it instead.
  fn reused(
    &mut self,
    cx: &mut Context<'_>,
    (id, row, stored, position): (ObjectId, &ObjectRow, StoredAt, u64),
    out: &mut impl Out,
  ) -> Result<Reuse, StoreRefused> {
    let StoredAt::InPack(place) = stored else {
      self.counters.reuse_no_entry = self.counters.reuse_no_entry.saturating_add(1);
      return Ok(Reuse::Encode);
    };
    #[cfg(test)]
    if REUSE_OFF.with(core::cell::Cell::get) {
      return Ok(Reuse::Encode);
    }
    self.note_pack_read(place);
    #[cfg(test)]
    let row_pack = row.pack.filter(|_| !KEPT_OFF.with(core::cell::Cell::get));
    #[cfg(not(test))]
    let row_pack = row.pack;
    if let Some(packed) = row_pack
      && let Some(reuse) = self.reused_as_kept_meta(cx, (row.kind, row.len, place, packed), out)?
    {
      return Ok(reuse);
    }
    self.reused_rebuild_in_pack(cx, (id, row, stored, place, position), out)
  }

  /// Rebuilds and verifies a packed entry when [`Self::fast_reuse_ordered`] already recorded the
  /// pack read and saw a kept CRC32 miss (skipping duplicate `backward_reads` and kept check).
  fn reused_rebuild(
    &mut self,
    cx: &mut Context<'_>,
    (id, row, stored, position): (ObjectId, &ObjectRow, StoredAt, u64),
    out: &mut impl Out,
  ) -> Result<Reuse, StoreRefused> {
    let StoredAt::InPack(place) = stored else {
      self.counters.reuse_no_entry = self.counters.reuse_no_entry.saturating_add(1);
      return Ok(Reuse::Encode);
    };
    self.reused_rebuild_in_pack(cx, (id, row, stored, place, position), out)
  }

  /// Rebuilds a packed entry at `place` (inflating and verifying SHA/delta) to check reuse when
  /// kept CRC32 metadata is absent or mismatched (A-864).
  fn reused_rebuild_in_pack(
    &mut self,
    cx: &mut Context<'_>,
    (id, row, stored, place, position): (ObjectId, &ObjectRow, StoredAt, InPack, u64),
    out: &mut impl Out,
  ) -> Result<Reuse, StoreRefused> {
    // A-864: rebuilt to be checked only where the kept CRC32 missed.
    self.counters.reuse_rebuilt = self.counters.reuse_rebuilt.saturating_add(1);
    let mut scratch = Vec::new();
    let room = cx.repository.largest_object().max(row.len);
    let raw = match packed::raw_entry(cx.store, (place, self.format), (&mut scratch, room)) {
      Ok(raw) => raw,
      // r165: a let-go window stops the turn rather than sending the object encoded afresh.
      Err(refused) if self.stopped_by(cx.store, &refused) => return Ok(Reuse::Stopped),
      Err(_) => {
        self.counters.reuse_unread = self.counters.reuse_unread.saturating_add(1);
        return Ok(Reuse::Encode);
      }
    };
    let representation = match raw.representation {
      Representation::Whole(kind) => {
        let checked = kind == row.kind
          && crate::object_name::name_of(self.format, kind, &scratch)
            .is_ok_and(|named| named == id);
        if !checked {
          self.counters.reuse_refused = self.counters.reuse_refused.saturating_add(1);
          return Ok(Reuse::Encode);
        }
        Representation::Whole(kind)
      }
      delta => {
        // Its base's read's note this read's own: a let-go window stops the turn (r165).
        let _ = cx.repository.waiting();
        let Some((base, base_bytes)) = self.base_of(cx, (place, delta)) else {
          if let Some(waited) = cx.repository.waiting()
            && self.stop_at(cx.store, waited)
          {
            return Ok(Reuse::Stopped);
          }
          self.counters.reuse_unread = self.counters.reuse_unread.saturating_add(1);
          return Ok(Reuse::Encode);
        };
        match self.delta_reused(cx, (id, row, stored), (base, &base_bytes, &scratch))? {
          DeltaReuse::As(representation) => representation,
          DeltaReuse::BaseFirst(base) => return Ok(Reuse::BaseFirst(base)),
          DeltaReuse::No => return Ok(Reuse::Encode),
          DeltaReuse::Stopped => return Ok(Reuse::Stopped),
        }
      }
    };
    let mut header = entry::StackHeader::new();
    entry::write(
      Header {
        representation,
        size: raw.size,
      },
      self.at,
      &mut header,
    )
    .map_err(entry_refused)?;
    if matches!(representation, Representation::Whole(_)) {
      self.counters.reused_whole = self.counters.reused_whole.saturating_add(1);
      // Kept as a later object's candidate base, as an object this stage deflates whole is.
      if row.len > to_u64(cx.store.window()) {
        let large = Large {
          id,
          kind: row.kind,
          len: row.len,
          stored,
          at: self.at,
          depth: 0,
        };
        self.remember_large(large, cx.exchange);
      } else {
        let learning = Learning {
          window: &mut self.window,
          levels: &mut self.levels,
          depth: self.depth,
          exchange: cx.exchange,
        };
        let object = ToEncode {
          id,
          position,
          kind: row.kind,
          bytes: scratch,
          named: None,
        };
        self.encoder.remember(object, (self.at, 0), &learning);
      }
    } else {
      self.counters.reused_deltas = self.counters.reused_deltas.saturating_add(1);
    }
    self.emit(header.as_slice(), out);
    Ok(Reuse::Sent(Pending::Copy {
      content: place.pack,
      len: place.len,
      from: raw.data,
      to: raw.end,
    }))
  }

  /// Whether the client already holds `base` so an unfiltered thin pack may emit a `REF_DELTA`
  /// against it without re-encoding the object (gitprotocol-capabilities `thin-pack`).
  #[inline]
  fn client_holds(&self, base: u64) -> bool {
    self.answer.thin()
      && self.sends_all
      && !self.wanted.contains(base)
      && self.answer.held().is_some_and(|held| held.contains(base))
  }

  /// Checks whether a packed delta's `base` is already available to the client before reading the
  /// entry header or hashing its raw bytes: returns `Some(Reuse::BaseFirst(base))` or
  /// `Some(Reuse::Encode)` when the delta cannot be reused immediately, or `None` when placed (or
  /// whole).
  fn reuse_base_gate(&self, cx: &Context<'_>, base: Option<u64>) -> Option<Reuse> {
    let base = base?;
    let placed =
      self.sent.contains(base) || self.loose_at.contains(base) || self.client_holds(base);
    if placed {
      return None;
    }
    if self.wanted.contains(base) && to_u64(self.ahead.len()) < cx.repository.learned_depth() {
      return Some(Reuse::BaseFirst(base));
    }
    Some(Reuse::Encode)
  }

  /// Resumes a saved CRC32 check for `place` or reads the entry header fresh from `cx.store`.
  fn take_checking_or_header(
    &mut self,
    cx: &Context<'_>,
    (obj_len, raw_len): (u64, u64),
    place: InPack,
  ) -> ReuseHeader {
    if let Some(pending) = self.checking.take()
      && pending.place == place
    {
      return ReuseHeader::Ready(pending);
    }
    let room = cx.repository.largest_object().max(obj_len);
    match packed::entry_header(cx.store, (place, self.format), room) {
      Ok((header, data)) => ReuseHeader::Ready(PendingCrc {
        place,
        raw_len,
        header,
        data,
        check: packed::RawCrc::default(),
      }),
      Err(refused) if self.stopped_by(cx.store, &refused) => ReuseHeader::Stopped,
      Err(_) => ReuseHeader::Unreadable,
    }
  }

  /// Reads `place`'s header (or resumes an in-progress CRC32 check saved in `self.checking`) and
  /// verifies its raw CRC32 against `packed.crc` across let-go windows ([`packed::RawCrc`]).
  fn check_kept_crc(
    &mut self,
    cx: &Context<'_>,
    (obj_len, place, packed): (u64, InPack, rows::PackedRow),
  ) -> CrcChecked {
    let mut pending = match self.take_checking_or_header(cx, (obj_len, packed.len), place) {
      ReuseHeader::Ready(pending) => pending,
      ReuseHeader::Stopped => return CrcChecked::Stopped,
      ReuseHeader::Unreadable => return CrcChecked::Missed,
    };
    match pending.check.hash(cx.store, place, packed.len) {
      Ok(crc) if crc == packed.crc => CrcChecked::Matched(pending.header, pending.data),
      Err(refused) if self.stopped_by(cx.store, &refused) => {
        self.checking = Some(pending);
        CrcChecked::Stopped
      }
      Ok(_) | Err(_) => {
        self.counters.reuse_crc_missed = self.counters.reuse_crc_missed.saturating_add(1);
        CrcChecked::Missed
      }
    }
  }

  /// Maps a verified reused entry's stored representation and kept base position to the outgoing
  /// pack header's representation (`OFS_DELTA` when the base was placed locally and the client
  /// accepts `ofs-delta`, else `REF_DELTA`).
  fn reused_representation(
    &self,
    cx: &Context<'_>,
    row_kind: Kind,
    stored: Representation,
    base: Option<u64>,
  ) -> Result<Option<Representation>, StoreRefused> {
    match (stored, base) {
      (Representation::Whole(kind), None) if kind == row_kind => {
        Ok(Some(Representation::Whole(kind)))
      }
      (Representation::OfsDelta { .. } | Representation::RefDelta { .. }, Some(base)) => {
        let representation = match self.loose_at.get(base) {
          Some(base_at) if self.answer.ofs_delta() => Representation::OfsDelta { base: base_at },
          _ => Representation::RefDelta {
            base: cx
              .repository
              .id_at(cx.store, base)
              .ok_or(StoreRefused::NoPosition { position: base })?,
          },
        };
        Ok(Some(representation))
      }
      _ => Ok(None),
    }
  }

  /// Parses an entry header and verifies its raw CRC32 inside one cached window slice, counting
  /// CRC32 mismatches identically to [`Self::check_kept_crc`].
  fn verify_single_window_entry(
    &mut self,
    raw: &[u8],
    (offset, obj_len, crc, room): (u64, u64, u32, u64),
  ) -> Option<(Header, usize)> {
    let mut admission = Admission::new(room.max(obj_len));
    let (header, header_len) = entry::read(raw, offset, self.format, &mut admission)
      .ok()
      .flatten()?;
    if header_len > raw.len() {
      return None;
    }
    if crc32fast::hash(raw) != crc {
      self.counters.reuse_crc_missed = self.counters.reuse_crc_missed.saturating_add(1);
      return None;
    }
    Some((header, header_len))
  }

  /// Fast single-window reuse path for [`Self::reused_as_kept_meta`]: reads header, checks raw
  /// CRC32, encodes the outgoing header on the stack, and emits header + compressed payload from
  /// the turn-local cached window in one step with zero heap allocation.
  fn try_single_window_reuse(
    &mut self,
    cx: &mut Context<'_>,
    (kind, obj_len, place, packed): (Kind, u64, InPack, rows::PackedRow),
    out: &mut impl Out,
  ) -> Result<SingleWindowReuse, StoreRefused> {
    if self.checking.is_some() {
      return Ok(SingleWindowReuse::Fallback);
    }
    let Some((index, rel_start, rel_end)) = single_window_span(cx.store, place, packed.len) else {
      return Ok(SingleWindowReuse::Fallback);
    };
    if !cx.load_window(place.pack, place.len, index) {
      let waited = packed::Waited {
        pack: place.pack,
        len: place.len,
        offset: place.offset,
      };
      let stopped = cx
        .store
        .away_window(&place.pack, place.len, place.offset)
        .is_some()
        && self.stop_at(cx.store, waited);
      return Ok(if stopped {
        SingleWindowReuse::Stopped
      } else {
        SingleWindowReuse::Fallback
      });
    }
    let Some(raw) = cx.cached_bytes().get(rel_start..rel_end) else {
      return Ok(SingleWindowReuse::Fallback);
    };
    let room = cx.repository.largest_object();
    let Some((header, header_len)) =
      self.verify_single_window_entry(raw, (place.offset, obj_len, packed.crc, room))
    else {
      return Ok(SingleWindowReuse::Missed);
    };
    let Some(representation) =
      self.reused_representation(cx, kind, header.representation, packed.base)?
    else {
      return Ok(SingleWindowReuse::Missed);
    };
    let mut written = entry::StackHeader::new();
    entry::write(
      Header {
        representation,
        size: header.size,
      },
      self.at,
      &mut written,
    )
    .map_err(entry_refused)?;
    let Some(payload) = cx
      .cached_bytes()
      .get(rel_start.saturating_add(header_len)..rel_end)
    else {
      return Ok(SingleWindowReuse::Fallback);
    };
    self.count_reused(representation, true);
    self.emit(written.as_slice(), out);
    self.emit(payload, out);
    Ok(SingleWindowReuse::Emitted)
  }

  /// Counts a reused whole or delta entry, and whether it completed via single-window fast reuse.
  fn count_reused(&mut self, representation: Representation, single_window: bool) {
    if matches!(representation, Representation::Whole(_)) {
      self.counters.reused_whole = self.counters.reused_whole.saturating_add(1);
    } else {
      self.counters.reused_deltas = self.counters.reused_deltas.saturating_add(1);
    }
    if single_window {
      self.counters.single_window_reused = self.counters.single_window_reused.saturating_add(1);
    }
  }

  /// Sends a pushed entry on as it lies using only cached `(kind, obj_len, place, packed)`
  /// metadata (A-864, `rows::PackedRow`; git's `write_reuse_object`): checks the base gate,
  /// verifies raw CRC32 against `packed.crc`, writes the header, and emits or schedules raw copy
  /// without touching the LSM index. Returns `None` on CRC32 miss or unreadable header so the
  /// caller falls back to rebuilding and verifying the object.
  fn reused_as_kept_meta(
    &mut self,
    cx: &mut Context<'_>,
    (kind, obj_len, place, packed): (Kind, u64, InPack, rows::PackedRow),
    out: &mut impl Out,
  ) -> Result<Option<Reuse>, StoreRefused> {
    if let Some(early) = self.reuse_base_gate(cx, packed.base) {
      return Ok(Some(early));
    }
    match self.try_single_window_reuse(cx, (kind, obj_len, place, packed), out)? {
      SingleWindowReuse::Emitted => return Ok(Some(Reuse::Emitted)),
      SingleWindowReuse::Stopped => return Ok(Some(Reuse::Stopped)),
      SingleWindowReuse::Missed => return Ok(None),
      SingleWindowReuse::Fallback => {}
    }
    if self.checking.is_none()
      && let Some(tail) = two_window_away_tail(cx.store, place, packed.len)
      && self.stop_at(cx.store, tail)
    {
      return Ok(Some(Reuse::Stopped));
    }
    let (header, data) = match self.check_kept_crc(cx, (obj_len, place, packed)) {
      CrcChecked::Matched(header, data) => (header, data),
      CrcChecked::Stopped => return Ok(Some(Reuse::Stopped)),
      CrcChecked::Missed => return Ok(None),
    };
    let Some(representation) =
      self.reused_representation(cx, kind, header.representation, packed.base)?
    else {
      return Ok(None);
    };
    let mut written = entry::StackHeader::new();
    entry::write(
      Header {
        representation,
        size: header.size,
      },
      self.at,
      &mut written,
    )
    .map_err(entry_refused)?;
    self.count_reused(representation, false);
    self.emit(written.as_slice(), out);
    Ok(Some(Reuse::Sent(Pending::Copy {
      content: place.pack,
      len: place.len,
      from: data,
      to: place.offset.saturating_add(packed.len),
    })))
  }

  /// A pushed delta's base (A-859): an OFS_DELTA's the entry at its offset of the same pack, read and named; a
  /// REF_DELTA's the object it names. Its name and its bytes; none where it is not read.
  fn base_of(
    &self,
    cx: &Context<'_>,
    (place, delta): (InPack, Representation),
  ) -> Option<(ObjectId, Vec<u8>)> {
    match delta {
      Representation::OfsDelta { base } => {
        let (kind, bytes) = cx.repository.read_entry(
          cx.store,
          InPack {
            offset: base,
            ..place
          },
        )?;
        let base = crate::object_name::name_of(self.format, kind, &bytes).ok()?;
        Some((base, bytes))
      }
      Representation::RefDelta { base } => {
        let (row, content) = cx.repository.indexed(cx.store, &base)?;
        let bytes = cx
          .repository
          .row_bytes(cx.store, &row, content)?
          .into_owned();
        Some((base, bytes))
      }
      Representation::Whole(_) => None,
    }
  }

  /// How a pushed delta of `id` against `base` goes on (A-859), once its base precedes it in this pack (sent already, or
  /// by this loose stage before it) and its data (`delta`, inflated) applied to the base's bytes gives the object, which
  /// its name says: an offset delta to a base this stage placed where the client said `ofs-delta`, by its base's name
  /// otherwise. Its base's position to place first where the base is still wanted and not yet placed, within the
  /// deepest chain any push carried ([`Upload`]'s `ahead`); none where its base does not precede it otherwise;
  /// refused-and-counted where its check fails.
  fn delta_reused(
    &mut self,
    cx: &Context<'_>,
    (id, row, stored): (ObjectId, &ObjectRow, StoredAt),
    (base, base_bytes, delta): (ObjectId, &[u8], &[u8]),
  ) -> Result<DeltaReuse, StoreRefused> {
    let Some((base_row, _)) = cx.repository.indexed(cx.store, &base) else {
      return Ok(DeltaReuse::No);
    };
    let before = self.sent.contains(base_row.position)
      || self.loose_at.contains(base_row.position)
      || self.client_holds(base_row.position);
    if !before {
      let first = self.wanted.contains(base_row.position)
        && to_u64(self.ahead.len()) < cx.repository.learned_depth();
      return Ok(if first {
        DeltaReuse::BaseFirst(base_row.position)
      } else {
        DeltaReuse::No
      });
    }
    let Some(object) = self.read_or_stop(cx, &stored, (id, row.len))? else {
      return Ok(DeltaReuse::Stopped);
    };
    let mut built = Vec::new();
    let checked = crate::object_name::name_of(self.format, row.kind, &object)
      .is_ok_and(|named| named == id)
      && crate::delta::apply_to(base_bytes, delta, &mut built).is_ok()
      && built.as_slice() == object.as_ref();
    if !checked {
      self.counters.reuse_refused = self.counters.reuse_refused.saturating_add(1);
      return Ok(DeltaReuse::No);
    }
    Ok(DeltaReuse::As(match self.loose_at.get(base_row.position) {
      Some(base_at) if self.answer.ofs_delta() => Representation::OfsDelta { base: base_at },
      _ => Representation::RefDelta { base },
    }))
  }

  /// An object past a window (module docs, **What it sends** 3): searched when it has candidates and the request's
  /// admission can hold the search, sent whole otherwise, and counted when the admission was what refused. What is
  /// owed next: the search, or the object's deflating.
  fn loose_large(
    &mut self,
    cx: &mut Context<'_>,
    target: (ObjectId, ObjectRow, StoredAt),
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let candidates = self.candidates(target.1.kind, cx.exchange);
    if !candidates.is_empty() {
      let need = search_charge(target.1.len, &candidates);
      let held = cx.admission.hold(need).or_else(|err| {
        if self.sampler_hold.is_some() {
          self.release_sampler(cx.admission);
          cx.admission.hold(need)
        } else {
          Err(err)
        }
      });
      match held {
        Ok(hold) => {
          return Ok(Some(Pending::Search(Box::new(searching(
            target, candidates, hold,
          )))));
        }
        // The admission cannot hold the search: the object goes whole, and the fall-back is counted.
        Err(PastAdmission { .. }) => {
          self.counters.loose_unsearched = self.counters.loose_unsearched.saturating_add(1);
        }
      }
    }
    self.large_whole(cx, target, out)
  }

  /// An object past a window sent whole and kept as a later one's candidate: what deflates it.
  fn large_whole(
    &mut self,
    cx: &mut Context<'_>,
    target: (ObjectId, ObjectRow, StoredAt),
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let large = Large {
      id: target.0,
      kind: target.1.kind,
      len: target.1.len,
      stored: target.2,
      at: self.at,
      depth: 0,
    };
    let Some(pending) = self.send_whole(cx, target, out)? else {
      return Ok(None);
    };
    self.counters.loose_whole = self.counters.loose_whole.saturating_add(1);
    self.remember_large(large, cx.exchange);
    Ok(Some(pending))
  }

  /// The objects past a window of `kind` a search tries (module docs): none where the learned depth makes no delta,
  /// otherwise the nearest first, as many as the learned window tries.
  fn candidates(&self, kind: Kind, exchange: Exchange) -> Vec<Large> {
    let Some(recent) = self.large.get(&kind).filter(|_| self.depth > 0) else {
      return Vec::new();
    };
    let window = self.window.size(exchange, recent.len());
    recent.iter().rev().take(window).copied().collect()
  }

  /// Keeps `large` as a later one's candidate while its chain has room, and lets go of those of its kind past what the
  /// window tries now, as the fragments' encoder keeps its own.
  fn remember_large(&mut self, large: Large, exchange: Exchange) {
    if large.depth >= self.depth {
      return;
    }
    let keep = self.window.size(exchange, usize::MAX);
    let recent = self.large.entry(large.kind).or_default();
    recent.push_back(large);
    while recent.len() > keep {
      recent.pop_front();
    }
  }

  /// One unit of a search (module docs, **Slices**): a window of the object's bytes read, or of the candidate's, or a
  /// step of the search over the two, a window's bytes at most; after the last candidate's trial, the entry.
  fn search_unit(
    &mut self,
    cx: &mut Context<'_>,
    mut searching: Box<Searching>,
    out: &mut impl Out,
  ) -> Result<Option<Pending>, StoreRefused> {
    let (id, row, stored) = &searching.target;
    let target = (*id, row.len, *stored);
    if self.read_window(cx, target, &mut searching.target_bytes)? {
      return Ok(Some(Pending::Search(searching)));
    }
    let Some(candidate) = searching.candidates.get(searching.trying).copied() else {
      return self.searched(cx, *searching, out).map(Some);
    };
    let base = (candidate.id, candidate.len, candidate.stored);
    let step = if self.read_window(cx, base, &mut searching.base_bytes)? {
      SearchStep::More
    } else {
      let best = searching
        .best
        .as_ref()
        .map_or(searching.target_bytes.len(), |(_, kept)| kept.len());
      let Searching {
        search,
        base_bytes,
        target_bytes,
        ..
      } = &mut *searching;
      search.step_bounded(base_bytes, target_bytes, cx.store.window(), best)
    };
    if let SearchStep::Done(delta) = step {
      // The trial's time is the machine's measured rate over the bytes it searched (`Rates`), never the clock's.
      searching.trial_ns = cx
        .exchange
        .rates
        .search_ns(candidate.len, searching.target.1.len);
      self.tried(&mut searching, delta);
    }
    Ok(Some(Pending::Search(searching)))
  }

  /// A trial's end, as the fragments' encoder ends one: taught to the window at its rank, its delta kept when it is
  /// shorter than the best so far, the object itself the first best; then the next candidate's trial begun.
  fn tried(&mut self, searching: &mut Searching, delta: Option<Vec<u8>>) {
    let trying = searching.trying;
    let rank = trying.saturating_add(1);
    let best = searching
      .best
      .as_ref()
      .map_or(searching.target_bytes.len(), |(_, kept)| kept.len());
    let len = delta.as_ref().map_or(usize::MAX, Vec::len);
    let saved = to_u64(best.saturating_sub(len));
    self.window.record(rank, saved, searching.trial_ns);
    if len < best {
      searching.best = delta.map(|kept| (trying, kept));
    }
    searching.trying = rank;
    searching.base_bytes = Vec::new();
    searching.search = Search::new();
    searching.trial_ns = 0;
  }

  /// The entry of a searched object: a delta against the candidate whose delta was shortest, named by its offset back
  /// or, for a client without `ofs-delta`, by its id, deflated a window a unit and its hold given back after it; or
  /// whole, its hold given back now, when no delta was shorter than the object.
  fn searched(
    &mut self,
    cx: &mut Context<'_>,
    searching: Searching,
    out: &mut impl Out,
  ) -> Result<Pending, StoreRefused> {
    let Searching {
      target,
      hold,
      candidates,
      best,
      ..
    } = searching;
    let found = best.and_then(|(index, delta)| Some((candidates.get(index).copied()?, delta)));
    let Some((base, delta)) = found else {
      cx.admission.release(hold);
      let again = target.clone();
      if let Some(pending) = self.large_whole(cx, target, out)? {
        return Ok(pending);
      }
      // r165: its read to be sent whole met a let-go window and the turn stopped; taken again as a search of no
      // candidates, which reads it and sends it whole.
      let hold = cx
        .admission
        .hold(search_charge(again.1.len, &[]))
        .map_err(|_| StoreRefused::PackTooLarge)?;
      return Ok(Pending::Search(Box::new(self::searching(
        again,
        Vec::new(),
        hold,
      ))));
    };
    let (id, row, stored) = target;
    let representation = if self.answer.ofs_delta() {
      Representation::OfsDelta { base: base.at }
    } else {
      Representation::RefDelta { base: base.id }
    };
    let header = Header {
      representation,
      size: to_u64(delta.len()),
    };
    let mut written = entry::StackHeader::new();
    entry::write(header, self.at, &mut written).map_err(entry_refused)?;
    let delta_len = to_u64(delta.len());
    let first_len = cx.store.window().min(delta.len());
    let first = delta.get(..first_len).unwrap_or(delta.as_slice()).to_vec();
    let large = Large {
      id,
      kind: row.kind,
      len: row.len,
      stored,
      at: self.at,
      depth: base.depth.saturating_add(1),
    };
    let pending = self.begin_deflate_or_sample(
      cx,
      (
        row.kind,
        &first,
        written,
        Deflated::Made { delta, hold },
        delta_len,
      ),
      out,
    );
    self.counters.loose_deltas = self.counters.loose_deltas.saturating_add(1);
    self.remember_large(large, cx.exchange);
    Ok(pending)
  }

  /// The trailer, once the entries sent are the ones the header counted.
  fn trailer(&mut self, out: &mut impl Out) -> Result<Stage, StoreRefused> {
    if self.entries != self.counted {
      return Err(StoreRefused::CountChanged {
        counted: self.counted,
        sent: self.entries,
      });
    }
    let hasher = self.hasher.take().ok_or(StoreRefused::TrailerRefused)?;
    let checksum = hasher.finish().map_err(|_| StoreRefused::TrailerRefused)?;
    out.put(checksum.as_bytes());
    self.at = self.at.saturating_add(to_u64(checksum.as_bytes().len()));
    Ok(Stage::Done)
  }

  /// Puts `bytes` into the pack and its checksum.
  fn emit(&mut self, bytes: &[u8], out: &mut impl Out) {
    if let Some(hasher) = self.hasher.as_mut() {
      hasher.update(bytes);
    }
    out.put(bytes);
    self.at = self.at.saturating_add(to_u64(bytes.len()));
  }
}

/// A search of `target` against `candidates`, with the admission's `hold` on what it keeps, nothing yet read.
fn searching(
  target: (ObjectId, ObjectRow, StoredAt),
  candidates: Vec<Large>,
  hold: Hold,
) -> Searching {
  Searching {
    target,
    hold,
    target_bytes: Vec::new(),
    candidates,
    trying: 0,
    base_bytes: Vec::new(),
    search: Search::new(),
    trial_ns: 0,
    best: None,
  }
}

/// What a search of an object `target_len` bytes long against `candidates` holds at most (module docs, **What it
/// sends** 3): the object's bytes, the largest candidate's, a search over the two, and the best delta kept while
/// another candidate is searched. Every byte where a length does not fit in memory, which no admission holds.
fn search_charge(target_len: u64, candidates: &[Large]) -> u64 {
  let largest = candidates
    .iter()
    .map(|candidate| candidate.len)
    .max()
    .unwrap_or(0);
  let (Ok(target), Ok(source)) = (usize::try_from(target_len), usize::try_from(largest)) else {
    return u64::MAX;
  };
  let kept = if candidates.len() > 1 {
    to_u64(delta_most(source, target))
  } else {
    0
  };
  target_len
    .saturating_add(largest)
    .saturating_add(Search::held_most(source, target))
    .saturating_add(kept)
}

/// Reads the next window of the object `(id, len, content)` names into `bytes`, made with room for the whole object
/// when the first is read: whether one was read, none once the object is whole.
fn read_window(
  cx: &Context<'_>,
  (id, len, stored): (ObjectId, u64, StoredAt),
  bytes: &mut Vec<u8>,
) -> Result<bool, StoreRefused> {
  let store = cx.store;
  let read = to_u64(bytes.len());
  if read >= len {
    return Ok(false);
  }
  let unreadable = StoreRefused::Unreadable { id };
  // An object read where it lies in its pack (A-722's record v4) is read whole at once, its chain resolved.
  let content = match stored {
    StoredAt::Whole(content) => content,
    StoredAt::InPack(_) => {
      *bytes = cx
        .repository
        .read_stored(store, &stored, len)
        .ok_or(unreadable)?
        .into_owned();
      return Ok(true);
    }
  };
  if bytes.is_empty() {
    *bytes = Vec::with_capacity(usize::try_from(len).map_err(|_| unreadable)?);
  }
  let window = to_u64(store.window());
  let index = read.checked_div(window).ok_or(unreadable)?;
  let next = store.window_at(&content, len, index).ok_or(unreadable)?;
  let whole_windows = read.checked_rem(window) == Some(0);
  if !whole_windows || to_u64(next.len()) != window.min(len.saturating_sub(read)) {
    return Err(unreadable);
  }
  bytes.extend_from_slice(&next);
  Ok(true)
}

/// Window `index` of a delta the stream made, cut as the store cuts a content into windows of `window` bytes.
fn made_window(delta: &[u8], window: u64, index: u64) -> Result<&[u8], StoreRefused> {
  let from = index.saturating_mul(window);
  let to = from.saturating_add(window).min(to_u64(delta.len()));
  let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
    return Err(StoreRefused::FragmentUnreadable);
  };
  delta.get(from..to).ok_or(StoreRefused::FragmentUnreadable)
}

/// The part `part` names of `green`, with its source, when it is kept.
fn offered(repository: &Repository, green: u64, part: Part) -> Option<(Source, &Kept)> {
  match part {
    Part::Base { blobs } => {
      let (_, kept) = repository.base_part(green, blobs)?;
      let source = Source::Base {
        green,
        blobs,
        content: kept.content,
      };
      Some((source, kept))
    }
    Part::Version { version, blobs } => {
      let kept = repository.fragment_part(green, version, blobs)?;
      let source = Source::Fragment {
        green,
        version,
        blobs,
      };
      Some((source, kept))
    }
  }
}

/// The part of `green` the cover offers after `part`: a base pack's blobs after its other kinds, then the versions after
/// it (every version, without one), each version's blobs after its other kinds; `None` after the last version.
fn after(repository: &Repository, green: u64, part: Part) -> Option<Part> {
  let next = match part {
    Part::Base { blobs: false } => Part::Base { blobs: true },
    Part::Base { blobs: true } => Part::Version {
      version: repository
        .base_part(green, false)
        .map_or(0, |(version, _)| version.saturating_add(1)),
      blobs: false,
    },
    Part::Version {
      version,
      blobs: false,
    } => Part::Version {
      version,
      blobs: true,
    },
    Part::Version {
      version,
      blobs: true,
    } => Part::Version {
      version: version.saturating_add(1),
      blobs: false,
    },
  };
  match next {
    Part::Version { version, .. } if version >= repository.versions(green) => None,
    next => Some(next),
  }
}

/// The objects `green`'s base pack holds; none without one.
fn base_len(repository: &Repository, green: u64) -> u64 {
  [false, true]
    .into_iter()
    .filter_map(|blobs| repository.base_part(green, blobs))
    .fold(0_u64, |total, (_, kept)| {
      total.saturating_add(kept.positions.len())
    })
}

/// The entries one word of a reading's marks holds: its bits.
fn word_bits() -> usize {
  usize::try_from(u64::BITS).unwrap_or(1)
}

/// The first bit set in `bits` at `from` or after it.
fn next_bit(bits: &[u64], from: usize) -> Option<usize> {
  let size = word_bits();
  let mut word = from.checked_div(size)?;
  let skipped = u32::try_from(from.checked_rem(size)?).ok()?;
  let mut mask = u64::MAX.checked_shl(skipped).unwrap_or(0);
  loop {
    let set = bits.get(word)? & mask;
    if set != 0 {
      let bit = usize::try_from(set.trailing_zeros()).ok()?;
      return word.checked_mul(size)?.checked_add(bit);
    }
    word = word.checked_add(1)?;
    mask = u64::MAX;
  }
}

/// Marks `index`'s bit in `bits`.
fn set_bit(bits: &mut [u64], index: usize) {
  let size = word_bits();
  let (Some(word), Some(bit)) = (index.checked_div(size), index.checked_rem(size)) else {
    return;
  };
  let one = u32::try_from(bit)
    .ok()
    .and_then(|bit| 1_u64.checked_shl(bit));
  if let (Some(slot), Some(one)) = (bits.get_mut(word), one) {
    *slot |= one;
  }
}

/// The first index of `kept`'s position order at `cursor` or after it whose entry's position is `position` or past it,
/// found by galloping from `cursor` and then halving the stretch it ends in (Bentley and Yao's unbounded search [A:
/// "An almost optimal algorithm for unbounded searching", Information Processing Letters 5(3), 1976]): about twice the
/// logarithm of how far it lies, never the whole order. It reads at most `budget` entries of the order, each counted in
/// `read`; past them, `Err` with how far it got, every entry before which lies before `position`.
fn seek(
  kept: &Kept,
  cursor: usize,
  position: u64,
  (budget, read): (usize, &mut usize),
) -> Result<usize, usize> {
  let mut left = budget;
  let mut before = |at: usize| -> Option<bool> {
    left = left.checked_sub(1)?;
    *read = read.saturating_add(1);
    Some(
      kept
        .order
        .get(at)
        .and_then(|index| usize::try_from(*index).ok())
        .and_then(|index| kept.placed.get(index))
        .is_some_and(|entry| entry.position < position),
    )
  };
  let len = kept.order.len();
  let (mut low, mut high, mut step) = (cursor, cursor, 1_usize);
  while high < len {
    match before(high) {
      None => return Err(low),
      Some(false) => break,
      Some(true) => {
        low = high.saturating_add(1);
        high = cursor.saturating_add(step);
        step = step.saturating_mul(2);
      }
    }
  }
  let mut high = high.min(len);
  while low < high {
    let middle = low.saturating_add(high.saturating_sub(low) / 2);
    match before(middle) {
      None => return Err(low),
      Some(true) => low = middle.saturating_add(1),
      Some(false) => high = middle,
    }
  }
  Ok(low)
}

/// Marks, among `kept`'s entries, those of `keep`'s positions from `from` on, each found ahead of `cursor` in the
/// part's position order ([`seek`]), reading `handles` entries of the order at most ([`marking_reads`]) (a unit's first search may read
/// what one whole search reads): the position to go on from (the
/// one a search stopped short of, when the reading ran out inside it), or `None` once every one is marked.
fn mark(
  kept: &Kept,
  keep: &Positions,
  bits: &mut [u64],
  (from, cursor): (u64, &mut usize),
  (handles, read): (usize, &mut usize),
) -> Option<u64> {
  let mut at = from;
  loop {
    let position = keep.next_from(at)?;
    // A unit's first search may read what a whole search can (twice the order's bits, and two): every unit marks one.
    let whole = bits_of_len(kept.order.len())
      .saturating_mul(2)
      .saturating_add(2);
    let budget = if *read == 0 {
      handles.max(whole)
    } else {
      handles.saturating_sub(*read)
    };
    let found = match seek(kept, *cursor, position, (budget, read)) {
      Ok(found) => found,
      Err(reached) => {
        *cursor = reached;
        return Some(position);
      }
    };
    *cursor = found;
    let index = kept
      .order
      .get(found)
      .and_then(|index| usize::try_from(*index).ok())
      .filter(|index| {
        kept
          .placed
          .get(*index)
          .is_some_and(|entry| entry.position == position)
      });
    if let Some(index) = index {
      set_bit(bits, index);
      *cursor = found.saturating_add(1);
    }
    at = position.checked_add(1)?;
    if *read >= handles {
      return Some(at);
    }
  }
}

/// The bits `len` takes: the most halvings a search of `len` entries makes.
fn bits_of_len(len: usize) -> usize {
  usize::try_from(usize::BITS.saturating_sub(len.leading_zeros())).unwrap_or(usize::MAX)
}

/// The entries of a part's position order one unit of marking reads: a window's bytes, each read an entry of the order
/// and the entry it names (found by use: counted in handles, eight bytes each, a unit read sixteen times its window and
/// held its poll 928 ms in a deepen of git v2.0.0).
pub(super) fn marking_reads(store: &ContentStore) -> usize {
  store
    .window()
    .checked_div(size_of::<u32>().saturating_add(size_of::<Placed>()))
    .unwrap_or(0)
    .max(1)
}

/// The handles a window holds, `size_of::<u64>()` bytes each: what one unit reads of a list of positions.
pub(super) fn handles(store: &ContentStore) -> usize {
  store
    .window()
    .checked_div(size_of::<u64>())
    .unwrap_or(0)
    .max(1)
}

/// The [`OrderedEntry`] records one content window holds (`store.window() / size_of::<OrderedEntry>()`),
/// bounding one unit of [`Upload::order_scan_unit`] or [`Upload::order_unit`] even under an
/// unbounded quantum (R3).
fn order_entries(store: &ContentStore) -> usize {
  store
    .window()
    .checked_div(size_of::<OrderedEntry>())
    .unwrap_or(0)
    .max(1)
}

/// The kept part `source` names: refused where a base pack was made again since, or a version's fragment is gone.
fn part_of(repository: &Repository, source: Source) -> Result<&Kept, StoreRefused> {
  match source {
    Source::Fragment {
      green,
      version,
      blobs,
    } => repository
      .fragment_part(green, version, blobs)
      .ok_or(StoreRefused::NotEncoded {
        version: to_u64(version),
      }),
    Source::Base {
      green,
      blobs,
      content,
    } => repository
      .base_part(green, blobs)
      .map(|(_, kept)| kept)
      .filter(|kept| kept.content == content)
      .ok_or(StoreRefused::BaseRebuilt { green }),
  }
}

/// The header of the entry `offset` bytes into a kept part, and its bytes as kept. The admission is unbounded since
/// nothing is made from the size it names: the entry's data is copied, never inflated.
fn read_header(
  store: &ContentStore,
  kept: &Kept,
  offset: u64,
  format: ObjectFormat,
) -> Result<(Header, Vec<u8>), StoreRefused> {
  let longest = to_u64(entry::longest_header(format));
  let to = offset.saturating_add(longest).min(kept.len);
  let bytes = read_range(store, (kept.content, kept.len), offset, to)?;
  let at = PACK_HEADER_LEN.saturating_add(offset);
  let (header, len) = entry::read(&bytes, at, format, &mut Admission::new(u64::MAX))
    .ok()
    .flatten()
    .ok_or(StoreRefused::FragmentUnreadable)?;
  let kept_header = bytes
    .get(..len)
    .ok_or(StoreRefused::FragmentUnreadable)?
    .to_vec();
  Ok((header, kept_header))
}

/// The bytes `from` to `to` of a kept content `len` bytes long, read from the windows they lie in.
fn read_range(
  store: &ContentStore,
  (content, len): (ContentId, u64),
  from: u64,
  to: u64,
) -> Result<Vec<u8>, StoreRefused> {
  let window = to_u64(store.window());
  let mut bytes = Vec::new();
  let mut at = from;
  while at < to {
    let index = at.checked_div(window).unwrap_or(0);
    let start = index.saturating_mul(window);
    let held = store
      .window_at(&content, len, index)
      .ok_or(StoreRefused::FragmentUnreadable)?;
    let upto = to.min(start.saturating_add(to_u64(held.len())));
    if upto <= at {
      return Err(StoreRefused::FragmentUnreadable);
    }
    bytes.extend_from_slice(within(
      &held,
      at.saturating_sub(start),
      upto.saturating_sub(start),
    )?);
    at = upto;
  }
  Ok(bytes)
}

/// `bytes` from `from` to `to`, refused past their end.
fn within(bytes: &[u8], from: u64, to: u64) -> Result<&[u8], StoreRefused> {
  let from = usize::try_from(from).map_err(|_| StoreRefused::FragmentUnreadable)?;
  let to = usize::try_from(to).map_err(|_| StoreRefused::FragmentUnreadable)?;
  bytes.get(from..to).ok_or(StoreRefused::FragmentUnreadable)
}

/// The position of the head a run wants: its last version's.
fn run_head(repository: &Repository, versions: Versions) -> Result<u64, StoreRefused> {
  let (green, through) = (versions.green, versions.through);
  repository
    .head_position(green, version_index(green, through)?)
    .ok_or(StoreRefused::NoVersion {
      green,
      version: through,
    })
}

/// A version's index in its green's chain, refused where it cannot be one.
fn version_index(green: u64, version: u64) -> Result<usize, StoreRefused> {
  usize::try_from(version).map_err(|_| StoreRefused::NoVersion { green, version })
}

/// An entry's header the writer refused, as the store says it.
fn entry_refused(refusal: entry::Refusal) -> StoreRefused {
  StoreRefused::Encoding(FragmentRefused::Entry(refusal))
}

impl Repository {
  /// Whether `green`'s version `version`'s derived reached set contains `position`, descending the
  /// persistent tree with zero heap allocations; `Ok(None)` while the version's sets are deferred.
  pub(crate) fn reached_has(
    &self,
    store: &ContentStore,
    green: u64,
    version: usize,
    position: u64,
  ) -> Result<Option<bool>, StoreRefused> {
    self.reached_contains(store, green, version, position)
  }
}

/// Verifies a driver-supplied [`crate::upload::DirectWindow`] against `ContentStore::window_holding`
/// (pack id, pack length, window index, byte length, and non-forgeable plain BLAKE3 identity)
/// before emitting any bypass bytes on Path A.
fn verify_direct_bypass(
  store: &ContentStore,
  (content, len, from, index, start): (ContentId, u64, u64, u64, u64),
  bypass: &crate::upload::DirectWindow,
) -> Result<(), StoreRefused> {
  if bypass.pack != content || bypass.len != len || bypass.index != index {
    return Err(StoreRefused::FragmentUnreadable);
  }
  let Some((expected_id, expected_start, expected_len)) = store.window_holding(&content, len, from)
  else {
    return Err(StoreRefused::FragmentUnreadable);
  };
  if expected_start != start
    || to_u64(bypass.hashed.bytes().len()) != expected_len
    || bypass.hashed.identity() != expected_id
  {
    return Err(StoreRefused::FragmentUnreadable);
  }
  Ok(())
}

/// Collects up to `max_windows` sequential window starts covering `[from, to)` within `(pack, len)`.
fn collect_span_windows(
  (pack, len): (ContentId, u64),
  (from, to): (u64, u64),
  window: u64,
  max_windows: usize,
) -> Vec<packed::Waited> {
  let mut seen = Vec::with_capacity(max_windows);
  let mut out = Vec::with_capacity(max_windows);
  push_span_windows(
    (pack, len),
    (from, to),
    (window, max_windows),
    (&mut seen, &mut out),
  );
  out
}

/// Appends distinct window starts covering `[from, to)` within `(pack, len)` into `out` up to
/// `max_windows`.
fn push_span_windows(
  (pack, len): (ContentId, u64),
  (from, to): (u64, u64),
  (window, max_windows): (u64, usize),
  (seen, out): (&mut Vec<(ContentId, u64)>, &mut Vec<packed::Waited>),
) {
  if from >= to || from >= len || out.len() >= max_windows {
    return;
  }
  let end = to.min(len);
  let first_idx = from.checked_div(window).unwrap_or(0);
  let last_idx = end.saturating_sub(1).checked_div(window).unwrap_or(0);
  for index in first_idx..=last_idx {
    if out.len() >= max_windows {
      break;
    }
    if seen.iter().any(|&(p, i)| p == pack && i == index) {
      continue;
    }
    let offset = index.saturating_mul(window);
    if offset >= len {
      break;
    }
    seen.push((pack, index));
    out.push(packed::Waited { pack, len, offset });
  }
}

/// Resolves `(pack, len)` for a `u32` pack ordinal from `pack_lens`.
fn pack_lens_at(pack_lens: &[(ContentId, u64)], pack_ord: u32) -> Option<(ContentId, u64)> {
  usize::try_from(pack_ord)
    .ok()
    .and_then(|idx| pack_lens.get(idx).copied())
}

/// Advances past all leading entries belonging to `pack_ord` via `partition_point`, returning at
/// least `1` so every step makes strict progress.
fn skip_pack_ordinal(rest: &[OrderedEntry], pack_ord: u32, on_cmp: &mut impl FnMut()) -> usize {
  rest
    .partition_point(|entry| {
      on_cmp();
      entry.pack == pack_ord
    })
    .max(1)
}

/// Whether `prev` lies in `pack_ord`, begins strictly before `boundary`, and extends strictly
/// across `boundary` within pack byte length `len`.
fn spans_window_boundary(prev: &OrderedEntry, pack_ord: u32, len: u64, boundary: u64) -> bool {
  prev.pack == pack_ord
    && prev.offset < boundary
    && prev.offset.saturating_add(prev.raw_len.max(1)).min(len) > boundary
}

/// Whether `(pack, index)` was already emitted as `last_seen` or inside `prefix_seen`.
fn is_loose_window_seen(
  prefix_seen: &[(ContentId, u64)],
  last_seen: Option<(ContentId, u64)>,
  key: (ContentId, u64),
) -> bool {
  last_seen == Some(key) || prefix_seen.contains(&key)
}

/// Accumulator state threaded across window-boundary jumps in [`collect_loose_upcoming_in_slice`].
struct LooseUpcomingAccum<'a> {
  window: u64,
  max_windows: usize,
  prefix_seen: &'a [(ContentId, u64)],
  last_seen: Option<(ContentId, u64)>,
  out: &'a mut Vec<packed::Waited>,
}

/// Appends distinct window starts covering `[from, to)` within `(pack, len)` into `accum.out` up to
/// `accum.max_windows` using O(1) `last_seen` tracking plus `prefix_seen` from prior
/// `Checking`/`Copy` spans, returning the highest window index covered when `[from, to)` is
/// non-empty inside `len`.
fn push_loose_span_windows(
  (pack, len): (ContentId, u64),
  (from, to): (u64, u64),
  accum: &mut LooseUpcomingAccum<'_>,
) -> Option<u64> {
  if from >= to || from >= len || accum.out.len() >= accum.max_windows {
    return None;
  }
  let end = to.min(len);
  let first_idx = from.checked_div(accum.window).unwrap_or(0);
  let last_idx = end.saturating_sub(1).checked_div(accum.window).unwrap_or(0);
  for index in first_idx..=last_idx {
    if accum.out.len() >= accum.max_windows {
      break;
    }
    let key = (pack, index);
    if is_loose_window_seen(accum.prefix_seen, accum.last_seen, key) {
      accum.last_seen = Some(key);
      continue;
    }
    let offset = index.saturating_mul(accum.window);
    if offset >= len {
      break;
    }
    accum.last_seen = Some(key);
    accum.out.push(packed::Waited { pack, len, offset });
  }
  Some(last_idx)
}

/// Computes the entry advance from `rest[0]` in `pack_ord` after covering through window
/// `last_idx`, jumping directly to `next_win_start` via `partition_point` and stepping back one
/// entry if `rest[jump - 1]` spans across `next_win_start`. Always returns `>= 1`.
fn next_loose_entry_step(
  rest: &[OrderedEntry],
  (pack_ord, len): (u32, u64),
  last_idx: Option<u64>,
  window: u64,
  on_cmp: &mut impl FnMut(),
) -> usize {
  let next_win_start = last_idx
    .and_then(|idx| idx.checked_add(1))
    .and_then(|next| next.checked_mul(window))
    .filter(|&start| start < len);
  let Some(boundary) = next_win_start else {
    return skip_pack_ordinal(rest, pack_ord, on_cmp);
  };
  let jump = rest.partition_point(|entry| {
    on_cmp();
    entry.pack == pack_ord && entry.offset < boundary
  });
  let prior_idx = jump.saturating_sub(1);
  if jump > 1
    && rest
      .get(prior_idx)
      .is_some_and(|prev| spans_window_boundary(prev, pack_ord, len, boundary))
  {
    return prior_idx;
  }
  jump.max(1)
}

/// Processes `rest[0]` and returns `Some(step)` (`>= 1`) when another `partition_point` jump was
/// taken, or `None` once `accum.out` reaches `accum.max_windows`.
fn step_loose_upcoming_entry(
  rest: &[OrderedEntry],
  entry: &OrderedEntry,
  pack_lens: &[(ContentId, u64)],
  accum: &mut LooseUpcomingAccum<'_>,
  on_cmp: &mut impl FnMut(),
) -> Option<usize> {
  let Some((pack, len)) = pack_lens_at(pack_lens, entry.pack) else {
    return Some(skip_pack_ordinal(rest, entry.pack, on_cmp));
  };
  let end = entry.offset.saturating_add(entry.raw_len.max(1)).min(len);
  let last_idx = push_loose_span_windows((pack, len), (entry.offset, end), accum);
  if accum.out.len() >= accum.max_windows {
    return None;
  }
  Some(next_loose_entry_step(
    rest,
    (entry.pack, len),
    last_idx,
    accum.window,
    on_cmp,
  ))
}

/// Scans a `scan_cap`-bounded sorted [`OrderedEntry`] slice using O(log N) window-boundary jumps
/// via `partition_point`, returning the number of jumps executed.
fn collect_loose_upcoming_in_slice(
  bounded: &[OrderedEntry],
  pack_lens: &[(ContentId, u64)],
  (window, max_windows): (u64, usize),
  (prefix_seen, out): (&[(ContentId, u64)], &mut Vec<packed::Waited>),
  mut on_cmp: impl FnMut(),
) -> u64 {
  let mut jumps = 0_u64;
  let mut accum = LooseUpcomingAccum {
    window,
    max_windows,
    prefix_seen,
    last_seen: prefix_seen.last().copied(),
    out,
  };
  let mut rest = bounded;
  while accum.out.len() < accum.max_windows {
    let Some(entry) = rest.first() else {
      break;
    };
    if entry.pack == WHOLE_PACK_ORDINAL {
      break;
    }
    let Some(step) = step_loose_upcoming_entry(rest, entry, pack_lens, &mut accum, &mut on_cmp)
    else {
      break;
    };
    jumps = jumps.saturating_add(1);
    rest = rest.get(step..).unwrap_or(&[]);
  }
  jumps
}

fn to_u64(len: usize) -> u64 {
  u64::try_from(len).unwrap_or(u64::MAX)
}

/// One indexed object's pack entry, as the server's `PackOrderTable` reads it (W13.2-A2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackRowMeta {
  /// The pack the entry lies in.
  pub pack: ContentId,
  /// Byte offset of the entry inside that pack.
  pub offset: u64,
  /// Raw byte length of the entry (header + compressed payload).
  pub raw_len: u64,
  /// Uncompressed object length in bytes.
  pub obj_len: u64,
  /// Repository object position.
  pub position: u64,
  /// Base object position for delta entries; `None` for whole entries.
  pub base_position: Option<u64>,
  /// Git pack object kind number (`Kind::pack_number()`).
  pub kind: u8,
  /// Stored CRC32 over the raw entry bytes.
  pub crc32: u32,
}

/// One of the packs a repository's objects lie in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackInfo {
  /// Content id of the packfile.
  pub pack_id: ContentId,
  /// Byte length of the packfile (header + entries + trailer).
  pub pack_len: u64,
  /// Entries its header declares: at least the objects indexed in it, since an object the
  /// repository already held stays indexed where it lay before.
  pub entry_count: u64,
  /// Whether a delta in it names a base outside it (a thin pack).
  pub thin: bool,
}

/// A repository whose every object lies in a landed pack ([`packed_repository`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedRepository {
  /// Its packs, by content id.
  pub packs: Vec<PackInfo>,
  /// How many objects it holds: their positions are `0..objects`.
  pub objects: u64,
  /// Repository object hash format (SHA-1 or SHA-256).
  pub format: ObjectFormat,
}

/// The packs `repository`'s objects lie in, when a pack can be assembled from those packs' own
/// entries: no object lies outside a pack, and no base pack or kept fragment offers a smaller
/// form the serial stream would send instead.
pub fn packed_repository(repository: &Repository) -> Option<PackedRepository> {
  if repository.has_base_packs()
    || repository.has_unpacked_objects()
    || repository.kept_fragment_bytes() > 0
  {
    return None;
  }
  let packs = repository
    .pack_metas()
    .map(|(pack_id, meta)| PackInfo {
      pack_id,
      pack_len: meta.len,
      entry_count: meta.entry_count,
      thin: meta.has_external_ref_deltas,
    })
    .collect();
  Some(PackedRepository {
    packs,
    objects: repository.next_position(),
    format: repository.format(),
  })
}

/// Whether reading `wanted` of `total` objects' rows costs less as one pass over every object row
/// than as a lookup each: `wanted * ceil_log2(total).max(1) >= total` (R3).
pub fn index_pass_pays(wanted: u64, total: u64) -> bool {
  let total = total.max(1);
  let lookup = u64::from(u64::BITS.saturating_sub(total.saturating_sub(1).leading_zeros())).max(1);
  wanted.saturating_mul(lookup) >= total
}

/// Where a stopped [`scan_pack_rows_step`] goes on.
#[derive(Clone, Copy, Debug)]
pub struct PackRowCursor(ScanAt);

/// The two ways the rows of a range of positions are read ([`index_pass_pays`]).
#[derive(Clone, Copy, Debug)]
enum ScanAt {
  /// A pass over every object row, after this key.
  Pass(rows::RowKey),
  /// A lookup a position, from this one.
  Lookups(u64),
}

/// Outcome of one cooperative [`scan_pack_rows_step`] slice.
#[derive(Clone, Copy, Debug)]
pub enum PackRowScanStep {
  /// More rows remain; yield on the shard and resume from the cursor.
  More(PackRowCursor),
  /// Every row was read cleanly.
  Done,
  /// A row was missing, malformed or outside a pack, or the caller stopped (`visit == false`).
  Failed,
}

/// Decodes one object row into [`PackRowMeta`]; `None` for an object outside any pack.
fn decode_pack_row(content: Option<ContentId>, payload: &[u8]) -> Option<PackRowMeta> {
  let (kind, obj_len, position, packed) = rows::decode_order_meta(payload)?;
  let packed = packed?;
  Some(PackRowMeta {
    pack: content?,
    offset: packed.offset,
    raw_len: packed.len,
    obj_len,
    position,
    base_position: packed.base,
    kind: kind.pack_number(),
    crc32: packed.crc,
  })
}

/// Reads the pack rows of the objects at `positions`, starting after `after`, and stops with
/// [`PackRowScanStep::More`] as soon as `should_pause(rows_read_in_this_step)` returns `true`.
/// The rows of a whole repository are read in one pass; those a push added to a large one, by
/// position ([`index_pass_pays`]).
pub fn scan_pack_rows_step(
  repository: &Repository,
  store: &ContentStore,
  positions: &core::ops::Range<u64>,
  after: Option<PackRowCursor>,
  visit: impl FnMut(PackRowMeta) -> bool,
  should_pause: impl FnMut(usize) -> bool,
) -> PackRowScanStep {
  let wanted = positions.end.saturating_sub(positions.start);
  match after {
    Some(PackRowCursor(ScanAt::Pass(key))) => pass_over_rows(
      (repository, store),
      positions,
      Some(key),
      visit,
      should_pause,
    ),
    Some(PackRowCursor(ScanAt::Lookups(from))) => look_up_rows(
      (repository, store),
      &(from..positions.end),
      visit,
      should_pause,
    ),
    None if index_pass_pays(wanted, repository.next_position()) => {
      pass_over_rows((repository, store), positions, None, visit, should_pause)
    }
    None => look_up_rows((repository, store), positions, visit, should_pause),
  }
}

/// One slice of a pass over every object row, visiting those at `positions`.
fn pass_over_rows(
  (repository, store): (&Repository, &ContentStore),
  positions: &core::ops::Range<u64>,
  after: Option<rows::RowKey>,
  mut visit: impl FnMut(PackRowMeta) -> bool,
  mut should_pause: impl FnMut(usize) -> bool,
) -> PackRowScanStep {
  let start: &[u8] = after
    .as_ref()
    .map_or(&[rows::OBJECT_KEY], rows::RowKey::as_slice);
  let end: &[u8] = &[rows::POSITION_KEY];
  let mut scanned = 0_usize;
  for row in repository.index().iter_range(store, (start, end)) {
    if after
      .as_ref()
      .is_some_and(|prev| row.key() == prev.as_slice())
    {
      continue;
    }
    let Some(meta) = decode_pack_row(row.contents().next(), row.payload()) else {
      return PackRowScanStep::Failed;
    };
    if positions.contains(&meta.position) && !visit(meta) {
      return PackRowScanStep::Failed;
    }
    scanned = scanned.saturating_add(1);
    if should_pause(scanned) {
      return match rows::RowKey::from_slice(row.key()) {
        Some(next) => PackRowScanStep::More(PackRowCursor(ScanAt::Pass(next))),
        None => PackRowScanStep::Failed,
      };
    }
  }
  PackRowScanStep::Done
}

/// One slice of looking up the row of each of `positions` in turn.
fn look_up_rows(
  (repository, store): (&Repository, &ContentStore),
  positions: &core::ops::Range<u64>,
  mut visit: impl FnMut(PackRowMeta) -> bool,
  mut should_pause: impl FnMut(usize) -> bool,
) -> PackRowScanStep {
  let start = rows::position_key(positions.start);
  let end = rows::position_key(positions.end);
  let mut scanned = 0_usize;
  let mut expected = positions.start;
  for row in repository
    .index()
    .iter_range(store, (start.as_slice(), end.as_slice()))
  {
    let found = rows::position_id(repository.format(), row.payload())
      .and_then(|id| repository.index().get(store, &rows::object_key(&id)))
      .and_then(|found| decode_pack_row(found.contents().next(), found.payload()))
      .filter(|meta| meta.position == expected);
    if !found.is_some_and(&mut visit) {
      return PackRowScanStep::Failed;
    }
    expected = expected.saturating_add(1);
    scanned = scanned.saturating_add(1);
    if should_pause(scanned) {
      return PackRowScanStep::More(PackRowCursor(ScanAt::Lookups(expected)));
    }
  }
  if expected >= positions.end {
    PackRowScanStep::Done
  } else {
    PackRowScanStep::Failed
  }
}

/// Writes a Git version-2 12-byte packfile header declaring `objects` entries into `out`
/// (`crate::pack::put_header`).
pub fn write_pack_header(objects: u32, out: &mut impl Out) {
  pack::put_header(objects, out);
}

/// Computes the IEEE CRC32 checksum of raw Git pack entry bytes using `crc32fast`, matching
/// `rows::PackedRow::crc` and `git index-pack`.
#[inline]
pub fn entry_crc32(bytes: &[u8]) -> u32 {
  crc32fast::hash(bytes)
}

// The tests' switches, kept on the thread that streams.
#[cfg(test)]
thread_local! {
  /// Whether no pushed entry is sent on as it lies (true: every object encoded afresh): a test's way to stand a stream at
  /// an object's encode, search and whole send reads of its pack (r165's reds).
  pub(crate) static REUSE_OFF: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// Whether no pushed entry is sent on by its kept CRC32 (true: each rebuilt to be checked, its raw entry, base and
  /// object read): a test's way to stand a stream at the check's reads (r165's reds).
  pub(crate) static KEPT_OFF: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

#[cfg(test)]
mod w12d_direct_pack_tests {
  use super::*;
  use crate::store::learn::{Clock, Exchange, Rates};
  use crate::upload::DirectWindow;

  struct StillClock;
  impl Clock for StillClock {
    fn now_ns(&mut self) -> u64 {
      0
    }
  }

  struct DirectAnswer {
    pack: ContentId,
    len: u64,
    empty: Positions,
  }

  impl Answered for DirectAnswer {
    fn runs(&self) -> &[Versions] {
      &[]
    }
    fn objects(&self) -> &Positions {
      &self.empty
    }
    fn thin(&self) -> bool {
      false
    }
    fn ofs_delta(&self) -> bool {
      true
    }
    fn direct_pack(&self) -> Option<(ContentId, u64)> {
      Some((self.pack, self.len))
    }
    fn admits(&self, _kind: Kind, _size: u64) -> bool {
      true
    }
  }

  fn test_exchange() -> Exchange {
    Exchange {
      ns: 1,
      bytes: 1,
      rates: Rates {
        deflate_ns_per_kib: [1; 10],
        deflate_saved_per_mille: [500; 10],
        search_ns_per_kib: 1,
      },
    }
  }

  fn away_pack_fixture(window: usize) -> (ContentStore, slates_vcs::ContentId, Vec<u8>) {
    let mut store = ContentStore::new(u64::MAX, window).expect("store");
    let raw_pack: Vec<u8> = (0..(window * 3 + 777))
      .map(|i| u8::try_from((i.wrapping_mul(31) ^ (i >> 3)) % 251).unwrap())
      .collect();
    let pack_root = store.put_object(&raw_pack).expect("put pack");
    let layout = store.object_layout(&pack_root);
    assert_eq!(layout.len(), 4);
    for (win_id, _) in &layout {
      assert!(store.mark_landed(win_id));
      store.let_go(win_id).expect("let go window");
      assert!(store.is_away(win_id));
    }
    (store, pack_root, raw_pack)
  }

  fn drain_direct_upload(
    upload: &mut Upload<DirectAnswer>,
    repo: &Repository,
    store: &ContentStore,
  ) -> Vec<u8> {
    let mut emitted = Vec::new();
    let mut admission = Admission::new(u64::MAX);
    let mut clock = StillClock;
    loop {
      let mut scratch = Vec::new();
      let progress = upload
        .advance_into_vec(
          repo,
          store,
          Turn {
            clock: &mut clock,
            exchange: test_exchange(),
            quantum_ns: u64::MAX,
          },
          &mut admission,
          &mut scratch,
        )
        .expect("verified bypass succeeds");
      emitted.extend_from_slice(&scratch);
      if progress == Progress::Done {
        return emitted;
      }
    }
  }

  /// W12-D Path A DirectPack bypass positive + hostile-input 1-byte corruption tests:
  /// 1) Supplying verified `DirectWindow`s for every `Away` window emits byte-identical pack bytes
  ///    with `direct_pack_bypass_windows == windows.len()` while keeping all windows `Away` in
  ///    `ContentStore` (zero `bring_back` churn).
  /// 2) Flipping 1 byte inside an `Away` `DirectWindow` is rejected immediately with exact
  ///    `StoreRefused::FragmentUnreadable` and emits zero corrupt bytes.
  #[test]
  fn direct_pack_bypass_streams_verified_away_windows_and_rejects_one_byte_corruption() {
    let window = 4096usize;
    let (store, pack_root, raw_pack) = away_pack_fixture(window);
    let len = u64::try_from(raw_pack.len()).unwrap();
    let layout = store.object_layout(&pack_root);
    let repo = Repository::new(ObjectFormat::Sha1);

    let mut upload = Upload::new(
      DirectAnswer {
        pack: pack_root,
        len,
        empty: Positions::new(),
      },
      &repo,
    );
    for (idx, chunk) in raw_pack.chunks(window).enumerate() {
      upload.supply_direct_window(DirectWindow {
        pack: pack_root,
        len,
        index: u64::try_from(idx).unwrap(),
        hashed: slates_vcs::Hashed::of(chunk.to_vec()),
      });
    }
    let emitted = drain_direct_upload(&mut upload, &repo, &store);
    assert_eq!(emitted, raw_pack, "byte-identical DirectPack output");
    assert_eq!(upload.counters().direct_pack_streams, 1);
    assert_eq!(upload.counters().direct_pack_bypass_windows, 4);
    assert!(
      layout.iter().all(|(win_id, _)| store.is_away(win_id)),
      "ContentStore windows must remain Away with zero bring_back churn"
    );

    let mut hostile = Upload::new(
      DirectAnswer {
        pack: pack_root,
        len,
        empty: Positions::new(),
      },
      &repo,
    );
    hostile.supply_direct_window(DirectWindow {
      pack: pack_root,
      len,
      index: 0,
      hashed: slates_vcs::Hashed::of(raw_pack[..window].to_vec()),
    });
    let mut corrupted = raw_pack[window..2 * window].to_vec();
    corrupted[123] ^= 0x01;
    hostile.supply_direct_window(DirectWindow {
      pack: pack_root,
      len,
      index: 1,
      hashed: slates_vcs::Hashed::of(corrupted),
    });
    let mut admission = Admission::new(u64::MAX);
    let mut clock = StillClock;
    let mut first = Vec::new();
    let p0 = hostile
      .advance_into_vec(
        &repo,
        &store,
        Turn {
          clock: &mut clock,
          exchange: test_exchange(),
          quantum_ns: u64::MAX,
        },
        &mut admission,
        &mut first,
      )
      .expect("window 0 clean");
    assert_eq!(p0, Progress::More);
    let mut second = Vec::new();
    let err = hostile
      .advance_into_vec(
        &repo,
        &store,
        Turn {
          clock: &mut clock,
          exchange: test_exchange(),
          quantum_ns: u64::MAX,
        },
        &mut admission,
        &mut second,
      )
      .expect_err("corrupted window 1 must be rejected");
    assert_eq!(err, StoreRefused::FragmentUnreadable);
    assert!(second.is_empty(), "corrupt bytes must never be emitted");
  }

  struct TickingClock(u64);
  impl Clock for TickingClock {
    fn now_ns(&mut self) -> u64 {
      let now = self.0;
      self.0 = self.0.saturating_add(10);
      now
    }
  }

  struct LooseAnswer {
    objects: Positions,
  }

  impl Answered for LooseAnswer {
    fn runs(&self) -> &[Versions] {
      &[]
    }
    fn objects(&self) -> &Positions {
      &self.objects
    }
    fn thin(&self) -> bool {
      false
    }
    fn ofs_delta(&self) -> bool {
      true
    }
    fn admits(&self, _kind: Kind, _size: u64) -> bool {
      true
    }
  }

  struct VecEntries {
    items: Vec<(Kind, ObjectId, Vec<u8>)>,
    at: usize,
  }

  impl crate::store::Entries for VecEntries {
    type Refused = core::convert::Infallible;
    fn next_entry(&mut self) -> Option<Result<crate::store::Incoming<'_>, Self::Refused>> {
      let (kind, id, content) = self.items.get(self.at)?;
      self.at += 1;
      Some(Ok(crate::store::Incoming {
        kind: *kind,
        claimed: Some(*id),
        content,
        depth: 0,
      }))
    }
  }

  fn seed_loose_blobs_repo(
    window_bytes: usize,
    blobs: Vec<(String, Vec<u8>)>,
  ) -> (ContentStore, Repository, Positions) {
    let mut store = ContentStore::new(u64::MAX, window_bytes).expect("store");
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut items = Vec::with_capacity(blobs.len() + 2);
    let mut tree_entries = Vec::with_capacity(blobs.len());
    for (name, blob) in blobs {
      let id = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
      tree_entries.push((name, id));
      items.push((Kind::Blob, id, blob));
    }
    tree_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut tree_bytes = Vec::new();
    for (name, id) in &tree_entries {
      tree_bytes.extend_from_slice(b"100644 ");
      tree_bytes.extend_from_slice(name.as_bytes());
      tree_bytes.push(0);
      tree_bytes.extend_from_slice(id.as_bytes());
    }
    let tree_id = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Tree, &tree_bytes).unwrap();
    let commit_bytes = format!(
      "tree {tree_id}\nauthor A <a@b> 1700000000 +0000\ncommitter A <a@b> 1700000000 +0000\n\nc\n"
    )
    .into_bytes();
    let commit_id =
      crate::object_name::name_of(ObjectFormat::Sha1, Kind::Commit, &commit_bytes).unwrap();
    items.push((Kind::Tree, tree_id, tree_bytes));
    items.push((Kind::Commit, commit_id, commit_bytes));
    let mut push = crate::store::Push::new(ObjectFormat::Sha1);
    push
      .admit_all(&mut store, &repo.naming(), &mut VecEntries { items, at: 0 })
      .expect("admit");
    repo.seal(&store, &mut push).expect("seal");
    let mv = repo.admit(&store, &push, 1, Some(commit_id)).expect("move");
    repo.commit(&mut store, &mut push, &[mv]).expect("commit");
    let mut positions = Positions::new();
    for pos in 0..repo.next_position() {
      positions.insert(pos);
    }
    (store, repo, positions)
  }

  fn measure_max_trials_per_turn(
    repo: &Repository,
    store: &ContentStore,
    positions: Positions,
  ) -> (u32, bool) {
    let mut upload = Upload::new(LooseAnswer { objects: positions }, repo);
    let mut admission = Admission::new(u64::MAX);
    let mut clock = TickingClock(0);
    let mut out = Vec::new();
    let mut max_trials = 0u32;
    let mut prev_sampled = 0u32;
    let mut saw_charged = false;
    loop {
      let progress = upload
        .advance(
          repo,
          store,
          Turn {
            clock: &mut clock,
            exchange: test_exchange(),
            quantum_ns: 1,
          },
          &mut admission,
          &mut out,
        )
        .expect("upload advances");
      saw_charged |= upload.sampler_hold.is_some();
      let sampled = upload.levels.sampled_count(Kind::Blob);
      max_trials = max_trials.max(sampled.saturating_sub(prev_sampled));
      prev_sampled = sampled;
      if progress == Progress::Done {
        break;
      }
    }
    assert_eq!(upload.sampler_hold, None, "sampler hold released on Done");
    assert_eq!(upload.encoder.sampler_bytes(), 0, "sampler cleared on Done");
    (max_trials, saw_charged)
  }

  /// W12-D Blocker #5(b): `Upload::advance` with tight `quantum_ns` across loose blobs totaling
  /// at least 32 KiB must sample at most 1 zlib trial level per step on both `Pending::Put` and
  /// `Pending::Sample`, while accounting sampler bytes in `Admission`.
  #[test]
  fn r1_blocker5b_upload_advance_samples_at_most_one_level_per_step() {
    let small_blobs: Vec<(String, Vec<u8>)> = (0..4u32)
      .map(|idx| {
        let mut blob = Vec::with_capacity(12_000);
        for line in 0..300u32 {
          blob.extend_from_slice(
            format!("blob {idx} line {line}: cooperative sampling keeps shard quanta bounded\n")
              .as_bytes(),
          );
        }
        (format!("b{idx}.txt"), blob)
      })
      .collect();
    let (store, repo, positions) = seed_loose_blobs_repo(64 << 10, small_blobs);
    let (max_put_trials, saw_charged) = measure_max_trials_per_turn(&repo, &store, positions);
    assert!(
      saw_charged,
      "LevelSampler buffer must be charged to Admission"
    );
    assert!(repo.learned_levels().has_kind(Kind::Blob));
    assert_eq!(max_put_trials, 1, "Pending::Put runs <= 1 trial/step");

    let mut big_blob = Vec::with_capacity(40_000);
    for line in 0..900u32 {
      big_blob.extend_from_slice(
        format!("large line {line}: streaming send_whole samples cooperatively\n").as_bytes(),
      );
    }
    let (small_store, large_repo, pos2) =
      seed_loose_blobs_repo(16 << 10, vec![("big.txt".to_owned(), big_blob)]);
    let (max_sample_trials, _) = measure_max_trials_per_turn(&large_repo, &small_store, pos2);
    assert!(large_repo.learned_levels().has_kind(Kind::Blob));
    assert_eq!(max_sample_trials, 1, "Pending::Sample runs <= 1 trial/step");
  }

  /// Dry-runs `Upload::advance` until `LevelSampler` holds at least `target_bytes`, returning
  /// `(sampler_bytes, admission_used)` right before the next object appends to the sampler.
  fn measure_admission_at_sampler_bytes(
    repo: &Repository,
    store: &ContentStore,
    positions: Positions,
    exchange: Exchange,
    target_bytes: u64,
  ) -> (u64, u64) {
    let mut upload = Upload::new(LooseAnswer { objects: positions }, repo);
    let mut admission = Admission::new(u64::MAX);
    let mut clock = TickingClock(0);
    let mut out = Vec::new();
    loop {
      let progress = upload
        .advance(
          repo,
          store,
          Turn {
            clock: &mut clock,
            exchange,
            quantum_ns: 1,
          },
          &mut admission,
          &mut out,
        )
        .expect("dry run");
      let held = upload.encoder.sampler_bytes();
      if held >= target_bytes {
        return (held, u64::MAX.saturating_sub(admission.left()));
      }
      assert_ne!(
        progress,
        Progress::Done,
        "must reach {target_bytes} B sampler"
      );
    }
  }

  /// W12-D R2 P2 Blocker #4: when `LevelSampler` fills to 32 KiB on a trailing 1-byte blob
  /// while tight `Admission` rejects the 32 KiB hold (`try_admit_sampler() == false`),
  /// `Upload::put_unit` must abort `PutStage::Sample` cleanly to `provisional_level` instead of
  /// sampling the 1-byte fallback object and permanently poisoning `Repository::levels` to level 0.
  #[test]
  fn r2_blocker4_put_unit_unadmitted_sampler_aborts_sampling_without_poisoning_levels() {
    let mut big_text = Vec::with_capacity(32_767);
    let mut line = 0u32;
    while big_text.len() < 32_767 {
      big_text.extend_from_slice(
        format!("line {line}: compressible source code repeated for level sampling\n").as_bytes(),
      );
      line = line.saturating_add(1);
    }
    big_text.truncate(32_767);
    let big_id = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &big_text).unwrap();
    let tiny_byte = (0u8..=255)
      .find(|&b| {
        crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &[b]).unwrap() > big_id
      })
      .expect("1-byte blob sorting after big_id");
    let (store, repo, positions) = seed_loose_blobs_repo(
      64 << 10,
      vec![
        ("a.txt".to_owned(), big_text),
        ("b.txt".to_owned(), vec![tiny_byte]),
      ],
    );
    let slow_wan = Exchange {
      ns: 1_000,
      bytes: 1,
      rates: Rates {
        deflate_ns_per_kib: [
          2_000, 8_000, 9_000, 11_000, 14_000, 17_000, 20_000, 26_000, 40_000, 60_000,
        ],
        deflate_saved_per_mille: [0, 520, 540, 560, 580, 590, 600, 605, 608, 610],
        search_ns_per_kib: 4_000,
      },
    };
    let (peak_sampler, used_at_32767) =
      measure_admission_at_sampler_bytes(&repo, &store, positions.clone(), slow_wan, 32_767);
    assert!(!repo.learned_levels().has_kind(Kind::Blob));
    let tight_budget =
      used_at_32767.saturating_add(u64::try_from(core::mem::size_of::<(u64, u64)>()).unwrap());
    let mut upload = Upload::new(LooseAnswer { objects: positions }, &repo);
    let mut admission = Admission::new(tight_budget);
    let mut clock = TickingClock(0);
    let mut out = Vec::new();
    let mut saw_peak = false;
    loop {
      let progress = upload
        .advance(
          &repo,
          &store,
          Turn {
            clock: &mut clock,
            exchange: slow_wan,
            quantum_ns: 1,
          },
          &mut admission,
          &mut out,
        )
        .expect("tight admission must still finish cleanly via provisional level");
      let held = upload.sampler_hold.as_ref().map_or(0, Hold::bytes);
      saw_peak |= held == peak_sampler;
      assert_eq!(
        held,
        upload.encoder.sampler_bytes(),
        "sampler_hold must match encoder.sampler_bytes on every turn (including Stage::Trailer)"
      );
      if progress == Progress::Done {
        break;
      }
    }
    assert!(
      saw_peak,
      "tight run must admit {peak_sampler} B before refusing +1 B"
    );
    let learned = repo.learned_levels();
    assert!(
      !learned.has_kind(Kind::Blob),
      "unadmitted sampler must NOT poison Repository::levels from 1-byte fallback: {:?}",
      learned.recorded(Kind::Blob, 0)
    );
    let unpacked = crate::unpack::read_whole(
      &out,
      ObjectFormat::Sha1,
      &crate::unpack::NoIndex,
      &mut Admission::new(u64::MAX),
    )
    .expect("valid pack");
    assert_eq!(unpacked.objects.len(), 4);
  }

  /// W12-D R2 Blocker #1 unit check: out-of-order and duplicate `supply_direct_window` calls
  /// keep `direct_windows` strictly sorted and deduplicated so `advance_into_vec` streams
  /// byte-exact output when window `cursor_idx` arrives after `cursor_idx + 1`.
  #[test]
  fn r2_blocker1_supply_direct_window_sorts_and_deduplicates_by_index() {
    let window = 4096usize;
    let (store, pack_root, raw_pack) = away_pack_fixture(window);
    let len = u64::try_from(raw_pack.len()).unwrap();
    let repo = Repository::new(ObjectFormat::Sha1);
    let mut upload = Upload::new(
      DirectAnswer {
        pack: pack_root,
        len,
        empty: Positions::new(),
      },
      &repo,
    );
    let chunks: Vec<&[u8]> = raw_pack.chunks(window).collect();
    // Supply out-of-order: [2, 0, 3, 1, duplicate 1].
    for &idx in &[2usize, 0, 3, 1, 1] {
      upload.supply_direct_window(DirectWindow {
        pack: pack_root,
        len,
        index: u64::try_from(idx).unwrap(),
        hashed: slates_vcs::Hashed::of(chunks[idx].to_vec()),
      });
    }
    assert_eq!(upload.direct_windows.len(), 4, "duplicate index deduped");
    assert!(upload.has_direct_window(0) && upload.has_direct_window(1));
    assert_eq!(drain_direct_upload(&mut upload, &repo, &store), raw_pack);
    assert_eq!(upload.counters().direct_pack_bypass_windows, 4);
  }

  fn assert_put_sampling_slices_tiny_blobs() {
    let tiny_blobs: Vec<(String, Vec<u8>)> = (0u16..256)
      .map(|idx| (format!("t{idx:03}.bin"), idx.to_le_bytes().to_vec()))
      .collect();
    let (store, repo, positions) = seed_loose_blobs_repo(512, tiny_blobs);
    let mut upload = Upload::new(LooseAnswer { objects: positions }, &repo);
    let mut admission = Admission::new(u64::MAX);
    let mut clock = TickingClock(0);
    let mut out = Vec::new();
    let mut put_sample_turns = 0u32;
    let mut saw_mid_level_yield = false;
    loop {
      let before_sampled = upload.levels.sampled_count(Kind::Blob);
      let in_blob_sample = matches!(
        upload.pending,
        Some(Pending::Put(ref p)) if p.sampling() && p.kind() == Kind::Blob
      );
      let progress = upload
        .advance(
          &repo,
          &store,
          Turn {
            clock: &mut clock,
            exchange: test_exchange(),
            quantum_ns: 1,
          },
          &mut admission,
          &mut out,
        )
        .expect("upload advances");
      if in_blob_sample {
        put_sample_turns = put_sample_turns.saturating_add(1);
        saw_mid_level_yield |= upload.levels.sampled_count(Kind::Blob) == before_sampled;
      }
      if progress == Progress::Done {
        break;
      }
    }
    assert!(
      put_sample_turns > crate::store::learn::LEVELS && saw_mid_level_yield,
      "Pending::Put sampling must yield mid-level across > {} turns (got {put_sample_turns})",
      crate::store::learn::LEVELS
    );
    assert_eq!(upload.sampler_hold, None, "sampler hold released on Done");
    assert_eq!(upload.encoder.sampler_bytes(), 0, "sampler cleared on Done");
    let expected_l0 =
      u64::try_from(fragment::deflate(&0u16.to_le_bytes(), 0).unwrap().len()).unwrap() * 256;
    let (in0, out0, _) = repo.learned_levels().recorded(Kind::Blob, 0).unwrap();
    assert_eq!((in0, out0), (512, expected_l0));
  }

  fn assert_sample_unit_slices_tiny_blobs() {
    let big_bytes = vec![b'X'; 600];
    let big_id = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &big_bytes).unwrap();
    let mut mixed_blobs: Vec<(String, Vec<u8>)> = (0u16..255)
      .map(|idx| (format!("m{idx:03}.bin"), idx.to_le_bytes().to_vec()))
      .collect();
    let tiny_before_big = mixed_blobs
      .iter()
      .filter(|(_, bytes)| {
        crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, bytes).unwrap() < big_id
      })
      .count();
    assert!(
      tiny_before_big > 1,
      "multiple tiny blobs must precede big_id"
    );
    mixed_blobs.push(("z_big.bin".to_owned(), big_bytes.clone()));
    let (store_s, repo_s, pos_s) = seed_loose_blobs_repo(512, mixed_blobs);
    let mut upload_s = Upload::new(LooseAnswer { objects: pos_s }, &repo_s);
    let mut adm_s = Admission::new(u64::MAX);
    let mut clk_s = TickingClock(0);
    let mut out_s = Vec::new();
    let mut sample_unit_turns = 0u32;
    loop {
      let in_sample_unit = matches!(
        upload_s.pending,
        Some(Pending::Sample(ref s)) if s.kind == Kind::Blob
      );
      let progress = upload_s
        .advance(
          &repo_s,
          &store_s,
          Turn {
            clock: &mut clk_s,
            exchange: test_exchange(),
            quantum_ns: 1,
          },
          &mut adm_s,
          &mut out_s,
        )
        .expect("sample_unit upload advances");
      sample_unit_turns = sample_unit_turns.saturating_add(u32::from(in_sample_unit));
      if progress == Progress::Done {
        break;
      }
    }
    assert!(
      sample_unit_turns > crate::store::learn::LEVELS,
      "Upload::sample_unit must yield mid-level across > {} turns (got {sample_unit_turns})",
      crate::store::learn::LEVELS
    );
    assert_eq!(upload_s.sampler_hold, None);
    assert_eq!(upload_s.encoder.sampler_bytes(), 0);
    let big_take = 512usize.saturating_sub(tiny_before_big.saturating_mul(2));
    let expected_s0 = u64::try_from(tiny_before_big).unwrap()
      * u64::try_from(fragment::deflate(&0u16.to_le_bytes(), 0).unwrap().len()).unwrap()
      + u64::try_from(fragment::deflate(&big_bytes[..big_take], 0).unwrap().len()).unwrap();
    let (in_s0, out_s0, _) = repo_s.learned_levels().recorded(Kind::Blob, 0).unwrap();
    assert_eq!((in_s0, out_s0), (512, expected_s0));
  }

  fn assert_upload_sampling_abort_releases_hold() {
    let (s2, repo2, pos2) = seed_loose_blobs_repo(
      512,
      (0u16..256)
        .map(|idx| (format!("a{idx:03}.bin"), idx.to_le_bytes().to_vec()))
        .collect(),
    );
    let mut aborted = Upload::new(LooseAnswer { objects: pos2 }, &repo2);
    let mut adm2 = Admission::new(u64::MAX);
    let mut clk2 = TickingClock(0);
    let mut out2 = Vec::new();
    while !matches!(
      aborted.pending,
      Some(Pending::Put(ref p)) if p.sampling() && p.kind() == Kind::Blob
    ) {
      let _ = aborted
        .advance(
          &repo2,
          &s2,
          Turn {
            clock: &mut clk2,
            exchange: test_exchange(),
            quantum_ns: 1,
          },
          &mut adm2,
          &mut out2,
        )
        .expect("advance to blob sampling");
    }
    let _ = aborted
      .advance(
        &repo2,
        &s2,
        Turn {
          clock: &mut clk2,
          exchange: test_exchange(),
          quantum_ns: 1,
        },
        &mut adm2,
        &mut out2,
      )
      .expect("one sampling slice");
    assert!(aborted.sampler_hold.is_some());
    aborted.release_sampler(&mut adm2);
    assert_eq!(aborted.sampler_hold, None);
    assert_eq!(aborted.encoder.sampler_bytes(), 0);
    assert!(!repo2.learned_levels().has_kind(Kind::Blob));
  }

  /// W12-D R4 P2 Blocker #1: `Upload::advance` sampling across many tiny loose blobs filling one
  /// store window slices cooperatively across multiple turns per level (`sample_turns > LEVELS`)
  /// on BOTH `Pending::Put` and `Pending::Sample` (`Upload::sample_unit`), matches an independent
  /// single-pass deflate oracle byte-for-byte, and leaves zero `sampler_hold` / `sampler_bytes`
  /// on both completion and mid-trial abort.
  #[test]
  fn r4_p2_blocker1_upload_sample_unit_slices_tiny_objects_and_releases_hold() {
    assert_put_sampling_slices_tiny_blobs();
    assert_sample_unit_slices_tiny_blobs();
    assert_upload_sampling_abort_releases_hold();
  }

  /// Do: evaluate [`index_pass_pays`] across powers of two, non-powers of two, and edge counts.
  /// Expect: exact `wanted * ceil_log2(total.max(1)).max(1) >= total.max(1)` crossover.
  #[test]
  fn index_pass_pays_matches_ceil_log2_crossover() {
    let cases = [
      (0, 0, false),
      (1, 0, true),
      (0, 1, false),
      (1, 1, true),
      (1, 2, false),
      (2, 2, true),
      (1, 3, false),
      (2, 3, true),
      (1, 4, false),
      (2, 4, true),
      (2, 8, false),
      (3, 8, true),
      (2, 9, false),
      (3, 9, true),
      (3, 16, false),
      (4, 16, true),
      (1, 2_002, false),
      (u64::MAX, u64::MAX, true),
    ];
    for (wanted, total, expected) in cases {
      assert_eq!(
        index_pass_pays(wanted, total),
        expected,
        "wanted={wanted} total={total}"
      );
    }
  }

  /// Independent linear reference oracle for [`collect_loose_upcoming_in_slice`] matching the
  /// pre-W13.2-A3a linear scan over `bounded` (with `loose_at` excluded for advisory read-ahead).
  fn linear_loose_upcoming_oracle(
    bounded: &[OrderedEntry],
    pack_lens: &[(ContentId, u64)],
    (window, max_windows): (u64, usize),
    prefix_seen: &[(ContentId, u64)],
  ) -> Vec<packed::Waited> {
    let mut seen = prefix_seen.to_vec();
    let mut out = Vec::with_capacity(max_windows);
    for entry in bounded {
      if out.len() >= max_windows {
        break;
      }
      if entry.pack == WHOLE_PACK_ORDINAL {
        continue;
      }
      let Some((pack, len)) = pack_lens_at(pack_lens, entry.pack) else {
        continue;
      };
      let end = entry.offset.saturating_add(entry.raw_len.max(1)).min(len);
      push_span_windows(
        (pack, len),
        (entry.offset, end),
        (window, max_windows),
        (&mut seen, &mut out),
      );
    }
    out
  }

  /// Deterministic splitmix64 PRNG step for seeded random pack generation.
  fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
  }

  /// Builds one synthetic [`OrderedEntry`] at `(pack, offset, raw_len, position)`.
  fn synth_ordered_entry(pack: u32, offset: u64, raw_len: u64, position: u64) -> OrderedEntry {
    OrderedEntry {
      pack,
      offset,
      position,
      kind: Kind::Blob,
      obj_len: raw_len,
      raw_len,
      crc: 0,
      base_plus_one: 0,
    }
  }

  /// Picks a synthetic gap before the next entry inside a random pack fixture.
  fn random_entry_gap(rng: &mut u64, off: u64, window: u64) -> u64 {
    match splitmix64(rng) % 5 {
      0 => 0,
      1 => splitmix64(rng) % 8,
      2 => splitmix64(rng) % window,
      3 => window.saturating_sub(off % window).saturating_sub(1),
      _ => (splitmix64(rng) % 3).saturating_mul(window),
    }
  }

  /// Picks a synthetic `raw_len` covering zero-length, short, and multi-window-spanning entries.
  fn random_entry_raw_len(rng: &mut u64, window: u64) -> u64 {
    match splitmix64(rng) % 6 {
      0 => 0,
      1 => 1,
      2 => 1 + (splitmix64(rng) % 12),
      3 => window.saturating_add(splitmix64(rng) % window),
      4 => window.saturating_mul(2).saturating_add(7),
      _ => 1 + (splitmix64(rng) % (window / 2).max(1)),
    }
  }

  /// Generates one pack's sorted non-overlapping [`OrderedEntry`] records into `entries`.
  fn gen_one_random_pack(
    rng: &mut u64,
    pack_ord: u32,
    window: u64,
    pos: &mut u64,
    entries: &mut Vec<OrderedEntry>,
  ) -> (ContentId, u64) {
    let mut id_bytes = [0_u8; 32];
    id_bytes[0] = u8::try_from(pack_ord + 1).unwrap();
    let pack_id = ContentId(id_bytes);
    let mut off = (splitmix64(rng) % window).min(32);
    let count = usize::try_from(splitmix64(rng) % 36).unwrap();
    for _ in 0..count {
      off = off.saturating_add(random_entry_gap(rng, off, window));
      let raw_len = random_entry_raw_len(rng, window);
      entries.push(synth_ordered_entry(pack_ord, off, raw_len, *pos));
      *pos = pos.saturating_add(1);
      off = off.saturating_add(raw_len.max(1));
    }
    let extra_tail = if splitmix64(rng).is_multiple_of(4) {
      0
    } else {
      19
    };
    (pack_id, off.saturating_add(extra_tail))
  }

  /// One generated deterministic multi-pack fixture for the `collect_loose_upcoming` oracle.
  struct RandomPackCase {
    entries: Vec<OrderedEntry>,
    pack_lens: Vec<(ContentId, u64)>,
    prefix_seen: Vec<(ContentId, u64)>,
    window: u64,
    max_windows: usize,
    scan_cap: usize,
  }

  /// Generates one deterministic non-overlapping multi-pack [`OrderedEntry`] fixture with
  /// boundary-spanning entries, gaps, optional `WHOLE_PACK_ORDINAL` tail, and `prefix_seen`.
  fn gen_random_pack_case(rng: &mut u64) -> RandomPackCase {
    let windows = [16_u64, 64, 256, 4096];
    let window = windows[usize::try_from(splitmix64(rng) % 4).unwrap()];
    let pack_count = u32::try_from(1 + (splitmix64(rng) % 3)).unwrap();
    let mut pack_lens = Vec::with_capacity(usize::try_from(pack_count).unwrap());
    let mut entries = Vec::new();
    let mut pos = 0_u64;
    for p in 0..pack_count {
      pack_lens.push(gen_one_random_pack(rng, p, window, &mut pos, &mut entries));
    }
    let whole_count = usize::try_from(splitmix64(rng) % 5).unwrap();
    for _ in 0..whole_count {
      entries.push(synth_ordered_entry(WHOLE_PACK_ORDINAL, pos, 0, pos));
      pos = pos.saturating_add(1);
    }
    entries.sort_unstable();
    let mut prefix_seen = Vec::new();
    if splitmix64(rng).is_multiple_of(3)
      && let Some(&(pack_id, len)) = pack_lens.first()
      && len > 0
    {
      let max_win = len.saturating_sub(1) / window;
      prefix_seen.push((pack_id, splitmix64(rng) % max_win.saturating_add(1)));
    }
    let max_windows = usize::try_from(splitmix64(rng) % 9).unwrap();
    let scan_cap = usize::try_from(1 + (splitmix64(rng) % 64)).unwrap();
    RandomPackCase {
      entries,
      pack_lens,
      prefix_seen,
      window,
      max_windows,
      scan_cap,
    }
  }

  /// Exercises explicit `u64::MAX`, exact `scan_cap` boundary-spanning, `offset >= len`, unknown
  /// pack ordinal, and all-`WHOLE_PACK_ORDINAL` edge cases against the linear oracle.
  fn assert_loose_upcoming_edge_cases() {
    let pack_a = ContentId([0xA1; 32]);
    let pack_b = ContentId([0xB2; 32]);
    // (1) u64::MAX boundary with window=1 and window=65536 (must never spin or overflow).
    for window in [1_u64, 65_536] {
      let pack_lens = [(pack_a, u64::MAX), (pack_b, window.saturating_mul(4))];
      let entries = [
        synth_ordered_entry(0, u64::MAX - 20, 4, 0),
        synth_ordered_entry(0, u64::MAX - 10, u64::MAX, 1),
        synth_ordered_entry(0, u64::MAX, 10, 2),
        synth_ordered_entry(1, 0, 8, 3),
        synth_ordered_entry(WHOLE_PACK_ORDINAL, 4, 0, 4),
      ];
      let mut got = Vec::new();
      let jumps =
        collect_loose_upcoming_in_slice(&entries, &pack_lens, (window, 8), (&[], &mut got), || {});
      let expected = linear_loose_upcoming_oracle(&entries, &pack_lens, (window, 8), &[]);
      assert_eq!(got, expected, "u64::MAX case window={window}");
      assert!(jumps > 0, "u64::MAX case must advance via jumps");
    }
    // (2) Boundary-spanning entry sitting right at index `scan_cap - 1` vs `scan_cap`.
    let window = 100_u64;
    let pack_lens = [(pack_a, 1_000)];
    let entries = [
      synth_ordered_entry(0, 0, 10, 0),
      synth_ordered_entry(0, 20, 10, 1),
      synth_ordered_entry(0, 80, 40, 2), // spans [80, 120) across boundary 100
      synth_ordered_entry(0, 250, 10, 3),
    ];
    for scan_cap in [2_usize, 3, 4] {
      let bounded = &entries[..scan_cap];
      let mut got = Vec::new();
      let _ =
        collect_loose_upcoming_in_slice(bounded, &pack_lens, (window, 4), (&[], &mut got), || {});
      let expected = linear_loose_upcoming_oracle(bounded, &pack_lens, (window, 4), &[]);
      assert_eq!(
        got, expected,
        "scan_cap={scan_cap} boundary-spanning parity"
      );
    }
    // (3) Unknown pack ordinal + all-WHOLE_PACK_ORDINAL.
    let odd_entries = [
      synth_ordered_entry(99, 0, 10, 0),
      synth_ordered_entry(99, 10, 10, 1),
      synth_ordered_entry(WHOLE_PACK_ORDINAL, 2, 0, 2),
    ];
    let mut odd_got = Vec::new();
    let _ = collect_loose_upcoming_in_slice(
      &odd_entries,
      &pack_lens,
      (window, 4),
      (&[], &mut odd_got),
      || {},
    );
    assert!(odd_got.is_empty());
  }

  /// Exercises a realistic 4,681-entry `scan_cap` pack verifying O(log N) comparisons and real
  /// `Upload::upcoming_pack_windows` + `UploadCounters::path_b_window_jumps > 0`.
  fn assert_loose_upcoming_ologn_and_upload_counter() {
    let window = 256_u64 << 10;
    let store = ContentStore::new(1 << 20, usize::try_from(window).unwrap()).unwrap();
    let scan_cap = order_entries(&store);
    assert!(
      scan_cap >= 1_000,
      "256 KiB window holds thousands of entries"
    );
    let pack_id = ContentId([0xC3; 32]);
    let mut entries = Vec::with_capacity(scan_cap);
    let mut off = 12_u64;
    for idx in 0..scan_cap {
      // Pack ~1,170 small entries per 256 KiB window across ~4 windows, matching a745 profile.
      let raw_len = 220_u64;
      entries.push(synth_ordered_entry(0, off, raw_len, to_u64(idx)));
      off = off.saturating_add(raw_len);
    }
    let pack_len = off.saturating_add(20);
    let pack_lens = [(pack_id, pack_len)];
    let max_windows = 6_usize;
    let mut comparisons = 0_usize;
    let mut got = Vec::new();
    let jumps = collect_loose_upcoming_in_slice(
      &entries,
      &pack_lens,
      (window, max_windows),
      (&[], &mut got),
      || {
        comparisons = comparisons.saturating_add(1);
      },
    );
    let expected = linear_loose_upcoming_oracle(&entries, &pack_lens, (window, max_windows), &[]);
    assert_eq!(got, expected);
    assert!(jumps > 0, "must record window jumps");
    let log_bound = max_windows
      .saturating_mul(2)
      .saturating_mul(bits_of_len(scan_cap).max(1));
    assert!(
      comparisons <= log_bound && comparisons.saturating_mul(20) < scan_cap,
      "expected O(log N) comparisons <= {log_bound} (<< {scan_cap}), got {comparisons}"
    );

    // End-to-end `Upload::upcoming_pack_windows` counter non-vacuity check.
    let repo = Repository::new(ObjectFormat::Sha1);
    let mut upload = Upload::new(
      LooseAnswer {
        objects: Positions::new(),
      },
      &repo,
    );
    upload.stopped_any = true;
    upload.stage = Stage::Loose { from: 0 };
    upload.order = entries;
    upload.pack_lens = pack_lens.to_vec();
    let upcoming = upload.upcoming_pack_windows(&store, max_windows);
    assert_eq!(upcoming, expected);
    assert_eq!(upload.counters().path_b_window_jumps, jumps);
    assert!(upload.counters().path_b_window_jumps > 0);
  }

  /// W13.2-A3a: Do test `collect_loose_upcoming` across 20,000 seeded random multi-pack layouts
  /// (covering `scan_cap`, boundary-spanning entries, `WHOLE_PACK_ORDINAL`, `prefix_seen`, and
  /// `u64::MAX`) plus a realistic `4,681`-entry pack. Expect: 0/20,000 diffs against the linear
  /// oracle, O(log N) comparisons, and `UploadCounters::path_b_window_jumps > 0`.
  #[test]
  fn collect_loose_upcoming_partition_point_matches_linear_oracle_including_scan_cap_boundary_spanning_and_whole_pack()
   {
    let mut rng = 0x51A7_E5A7_4500_0001_u64;
    let mut total_jumps = 0_u64;
    for case_idx in 0..20_000_usize {
      let case = gen_random_pack_case(&mut rng);
      let start = if case.entries.is_empty() {
        0
      } else {
        usize::try_from(splitmix64(&mut rng) % to_u64(case.entries.len())).unwrap()
      };
      let slice = &case.entries[start..];
      let bounded = &slice[..slice.len().min(case.scan_cap)];
      let mut got = Vec::with_capacity(case.max_windows);
      total_jumps = total_jumps.saturating_add(collect_loose_upcoming_in_slice(
        bounded,
        &case.pack_lens,
        (case.window, case.max_windows),
        (&case.prefix_seen, &mut got),
        || {},
      ));
      let expected = linear_loose_upcoming_oracle(
        bounded,
        &case.pack_lens,
        (case.window, case.max_windows),
        &case.prefix_seen,
      );
      assert_eq!(
        got, expected,
        "diff at case {case_idx} window={} max_windows={} scan_cap={}",
        case.window, case.max_windows, case.scan_cap
      );
    }
    assert!(total_jumps > 0, "random oracle must exercise jumps");
    assert_loose_upcoming_edge_cases();
    assert_loose_upcoming_ologn_and_upload_counter();
  }
}
