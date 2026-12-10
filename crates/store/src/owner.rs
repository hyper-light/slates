//! The store's owner: one thread a node runs that holds its [`Store`], and the handle every shard reaches it through
//! (A-767 item 4; the wiring agreed with w-hg, w-git and w-svn).
//!
//! **Why a thread.** A landing ends with the log's flush (`F_FULLFSYNC` on macOS: milliseconds), and the engine reads
//! its pages with the device's waits; neither may stall a shard, which never blocks (§4.3). So the store lives on a
//! thread of its own, which the daemon spawns ([`StoreOwner::start`]) and joins ([`StoreOwner::stop`]); a node has one,
//! since its device has one log (A-767 item 2: concurrent landings share the flush).
//!
//! **How shards reach it.** A [`StoreHandle`], cloned to every shard that serves a repository, sends a request over a
//! bounded channel (`slates_rt::sync`, no `unsafe` and no `Arc`) and waits for its answer on a one-value channel of its
//! own, as a task: the shard serves other work meanwhile. A landing's sections travel as the `Vec`s the tool already
//! holds, moved into the request, so the owner writes them without a copy. The channel's capacity is the requests the
//! daemon lets wait at once; past it a request is refused `Busy`, the push's own refusal.
//!
//! **What an ask waits on** (goal 93, main's order of 2026-11-25: hg's 57k clone waited 121.35 s on 6,232 store asks,
//! the bulk of the clone). Every request carries when its asker sent it, on the host's one monotonic clock
//! (`slates_machine::clock::monotonic_ns`), and the owner sends back how it served it ([`Served`]) before its answer:
//! queued behind other work the owner was serving, or the owner's own wake from waiting for work; its service, and the
//! changeset log's reads within it. The asking task adds the hop back, so each ask's wait splits into parts that sum to
//! it to the nanosecond. A fetch's reads (texts, a text's slice, rows by tool, places) are summed on the asking thread
//! ([`take_read_waits`]), which the server counts after each want. Measured in-process (debug, a 2,000-changeset clone,
//! this MacBook): 4,015 requests, 1.42 ms each, 85.5% of it the owner's wake from its blocking receive, 12.2% its
//! service, 1.8% the hop back, 0.4% its log reads.
//!
//! **Spinning before it parks** (main's ruling of 2026-11-25: hg's 57k clone, 812,896 requests, waited 144.82 s of
//! 167.27 s on the owner's wake, about 178 µs a request). A fetch asks again as soon as its shard has taken the last
//! answer, so the owner, waiting for work, may spin through the gap rather than park. It does by rent or buy: it learns
//! the gaps (RFC 6298's smoothed mean and four mean deviations, [`Gaps`]) and what a park's wake costs it where it runs
//! ([`Wake`], seeded by the machine's profiled wake, `spin_before_park_ns`, which the daemon passes), and spins, at most a
//! wake's cost, only where the next ask is predicted within it; else it parks at once (main's ruling on the 57k split at
//! 7a9cb385e: asks 12.7 ms apart, a wake 1.36 ms; spinning to the profile's cap there met 52 asks and parked for
//! 3,237). Until then the spin was the predicted gap capped at the profile's wake, which spun on gaps longer than any
//! wake. Counted, a request at a time: met spinning, met parked, and the nanoseconds spun ([`AskWaits`]).
//!
//! **A sliced landing** ([`StoreHandle::begin`], then [`SlicedLanding`]'s `section`, `part` and `commit`) lands a
//! changeset too large to hold whole (an import, a large pack) one bounded part a request: each part is written where
//! it belongs in the open record and let go, so the RAM it takes is a part, never the changeset; the record is visible
//! only at its commit mark, as a whole landing's is. The owner serves reads meanwhile; another landing, whole or sliced,
//! a sync and a forget wait, in the order asked, in the owner's own bounded queue (the request channel's capacity again,
//! refused `Busy` past it) until the open one commits or is let go. No whole landing lands after a later forget of its
//! changeset is answered, whatever the answer: one still in the queue is let go unwritten. A client that lets its
//! [`SlicedLanding`] go uncommitted, or whose task is dropped, abandons it: the owner learns so from the landing's
//! liveness channel, whose sender the client held, at the next request it serves (the drop sends one to wake it), and
//! the log's end never moved, so the next record is written over the abandoned bytes and recovery never sees them (a
//! record verifies only with its trailer).
//!
//! **One flush for the landings that wait together** (A-767 item 2, Wave 13.2 `W13.2-C2`). A synchronous landing ends with
//! the device's flush, milliseconds in which more landings queue behind it, and one flush makes durable whatever was
//! written before it (DeWitt et al., SIGMOD 1984). So before the owner flushes it looks at the next request, those held
//! behind a sliced landing first, then those sent. Where that is another synchronous landing or a sync, the owner writes
//! it too, and the next, until none waits, one of another kind is next (served after the group, so requests keep their
//! order), or the group holds as many requests as the owner's queue, or as much memory as the store lends landings
//! awaiting a flush (the next waits for the next flush, never refused); then it flushes once and answers each
//! ([`serve_group`]). A grouped landing is judged as one alone is ([`GROUP_COMMIT_N1_BYPASS`]): its rows are prepared in
//! the engine, over those of the group's landings before it, before its commit mark is written, so one refused is
//! answered at once and leaves nothing, and only its repository's later landings in the group, judged over it, are
//! refused with it. Nothing else is answered before the flush: a refused one refuses every landing of the group, none of
//! which is ever read back ([`Store::flush_group`]).
//!
//! **Ending.** The daemon stops the owner ([`StoreOwner::stop`]): the owner ends at the stop, lets its open landing go,
//! checkpoints the engine at the log's end (so a restart replays nothing) and its thread returns, and the stop joins it.
//! A checkpoint that fails is logged. Every request queued or sent after the stop is refused `Gone`: the queue closes
//! with the owner, and the requests in it drop with their answers. Before (main 01a20182's ruling of 2026-11-23), the
//! stop let only the daemon's own handle go and joined an owner that ended once every handle was gone, so a handle a
//! task still held made it a blind join: the fleet's harness waited in it 75 minutes. An owner whose every handle goes
//! without a stop ends the same way.
//!
//! **A store that cannot open (goal 93; jupiter's red of 2026-11-21).** The owner never ends with no word: it logs the
//! store's path and the open's reason once, and answers every request with [`StoreError::Unopened`] naming it until the
//! daemon lets it go, so a repository's creation answers the store's own reason (the server's `StoreRefused`). Before,
//! its thread ended at once, every request met a closed queue (`Gone`), and creations answered `Overloaded`.

use core::sync::atomic::Ordering;
use std::collections::VecDeque;
use std::fmt;

use slates_land::store_root::StoreRoot;
use slates_rt::sync::{self, ChannelReceiver, Sender, SyncError};

use crate::digest::{PaddedAtomicU64, PreDigestContext, PreDigestedSlab, predigest_slab_cap};
use crate::log::{Header, Located, Section, SectionKind, SyncPolicy};
use crate::staging::{Identity, Staging};
use crate::store::{
  Changeset, CommitGroup, Contents, Flushed, PIECE_BYTES, Sizing, Store, StoreError, TextReadPlan,
};
use crate::texts::{FlatChunks, Place, TextCache, TextCacheFigures, TextRow};
use crate::verify::{RawTextPlan, VerifiedReadPlan};

/// A landed changeset's section as a replay reads it: its kind, where its bytes are in the log and their length, and
/// the bytes themselves when they fit one read piece ([`PIECE_BYTES`]: a record, a small `Texts`); a longer section is
/// read by its place a piece at a time ([`StoreHandle::read`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionAt {
  /// The section.
  pub section: Section,
  /// Its bytes, when they fit one piece.
  pub inline: Option<Vec<u8>>,
}

/// A section of a landing: its kind and its bytes, moved in.
pub type Part = (SectionKind, Vec<u8>);

/// Non-vacuity counter (`store.owner.group_commit_n1_bypass`): synchronous landings the owner flushed alone, none
/// waiting to share the flush and nothing buffered before them.
pub static GROUP_COMMIT_N1_BYPASS: PaddedAtomicU64 = PaddedAtomicU64::new();

/// Non-vacuity counter (`store.owner.group_commit_batches`): flushes that two or more requests shared.
pub static GROUP_COMMIT_BATCHES: PaddedAtomicU64 = PaddedAtomicU64::new();

/// Non-vacuity counter (`store.owner.group_commit_coalesced`): the requests those flushes answered.
pub static GROUP_COMMIT_COALESCED: PaddedAtomicU64 = PaddedAtomicU64::new();

/// The rows a texts-by-tool ask answers: for each log asked, each tool id's text identity and row, none where it has
/// none.
type TextsByToolRows = Vec<Vec<Option<(Identity, TextRow)>>>;

/// Format: `slates_rt::sync` cells claimed by one reply channel (1 receiver cell + 3 `Room` cells:
/// control, queue, sentinel; `crates/rt/src/sync/room.rs`).
const REPLY_CHANNEL_CELLS: usize = 4;

/// Derived: maximum idle reply channels pooled per shard thread — one cell-table segment's worth
/// (`slates_rt::sync::cell::SEGMENT / REPLY_CHANNEL_CELLS`), further bounded by the owner's
/// `waiting` capacity on each [`StoreHandle`].
const REPLY_POOL_MAX: usize = slates_rt::sync::cell::SEGMENT / REPLY_CHANNEL_CELLS;

/// Whether a request carries a caller send timestamp and whether its caller consumes [`Served`]
/// wait breakdowns (`Timing::Read`: fetch read operations tallied in [`take_read_waits`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timing {
  /// Internal control wake (`Stop`, `Dropped`) with no caller waiting on a reply.
  Untimed,
  /// Timed request whose caller does not consume [`Served`] (skips `texts.figures()` and post-recv
  /// clock read while keeping owner `Gaps`/`Wake` and `log_if_longest` intact).
  Quiet,
  /// Fetch read request whose wait breakdown is tallied into [`take_read_waits`] and
  /// [`text_cache_seen`].
  Read,
}

/// Unified reply payload returned from the store owner over a pooled reply channel, replacing 18
/// separate per-variant channel monomorphizations with one shared envelope.
enum Reply {
  Unit,
  Landing(u64),
  Count(u64),
  Located(Located),
  Landed(Landed),
  Bytes(Vec<u8>),
  MaybeBytes(Option<Vec<u8>>),
  Sections(Vec<SectionAt>),
  Changesets(Vec<Changeset>),
  MadeTexts(MadeTexts),
  TextRow(Option<TextRow>),
  PathTexts(Vec<(u64, Identity)>),
  TextsByTool(TextsByToolRows),
  Places(Vec<Vec<u8>>),
  PlacesFlat(FlatChunks),
  ReadPlan(VerifiedReadPlan),
  MaybeReadPlan(Option<VerifiedReadPlan>),
  PreDigestContext(PreDigestContext),
  TextReadPlan(TextReadPlan),
  RawTextPlan(RawTextPlan),
}

/// Single-channel reply envelope carrying the optional [`Served`] breakdown inline alongside the
/// request outcome (`None` when the owner dropped the request without answering, e.g. on stop).
/// Holds no [`Sender`], so cancelling a waiting future while a reply sits buffered can never form
/// a reference cycle.
struct ReplyEnvelope {
  served: Option<Served>,
  outcome: Option<Result<Reply, StoreError>>,
}

/// One reusable reply channel pair kept idle on its owning shard thread.
type ReplyChannel = (Sender<ReplyEnvelope>, ChannelReceiver<ReplyEnvelope>);

/// The owner's one-shot handle to answer a request: delivers the reply once on [`ReplySlot::reply`]
/// or, if dropped unanswered (for instance when the owner stops while requests remain queued),
/// delivers a `Gone` sentinel so the asking task wakes even though the shard retains its own
/// [`Sender`] for channel reuse.
struct ReplySlot {
  sender: Sender<ReplyEnvelope>,
  sent: bool,
}

impl ReplySlot {
  /// Wraps a cloned reply sender for one in-flight request.
  fn new(sender: Sender<ReplyEnvelope>) -> Self {
    Self {
      sender,
      sent: false,
    }
  }

  /// Sends `(served, outcome)` once; subsequent drops emit nothing.
  fn reply(mut self, served: Option<Served>, outcome: Result<Reply, StoreError>) {
    self.sent = true;
    let _ = self.sender.try_send(ReplyEnvelope {
      served,
      outcome: Some(outcome),
    });
  }
}

impl Drop for ReplySlot {
  fn drop(&mut self) {
    if !self.sent {
      let _ = self.sender.try_send(ReplyEnvelope {
        served: None,
        outcome: None,
      });
    }
  }
}

std::thread_local! {
  /// Bounded per-shard pool of empty reply channels (at most `reply_pool_cap` idle pairs): popped
  /// before sending and returned only after `recv().await` drains the single reply, so cancelling
  /// a future mid-flight drops both ends cleanly with zero leaked cells and never poisons the pool.
  static REPLY_POOL: core::cell::RefCell<Vec<ReplyChannel>> = const {
    core::cell::RefCell::new(Vec::new())
  };
  /// Non-vacuity counter of pooled reply-channel reuses on this shard thread.
  static REPLY_POOL_HITS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Takes a pooled empty reply channel on this shard thread, creating a fresh one only when none
/// are idle.
fn take_reply_channel() -> Result<ReplyChannel, OwnerError> {
  if let Some(pair) = REPLY_POOL.with(|pool| pool.borrow_mut().pop()) {
    REPLY_POOL_HITS.with(|hits| hits.set(hits.get().saturating_add(1)));
    return Ok(pair);
  }
  sync::channel(1).map_err(|_| OwnerError::Busy)
}

/// Returns an empty reply channel to this shard thread's pool when below `cap`; drops cleanly
/// otherwise.
fn return_reply_channel(cap: usize, pair: ReplyChannel) {
  if cap == 0 {
    return;
  }
  REPLY_POOL.with(|pool| {
    let mut pool = pool.borrow_mut();
    if pool.len() < cap {
      pool.push(pair);
    }
  });
}

#[cfg(test)]
/// Non-vacuity counter of pooled reply-channel reuses on this shard thread.
pub(crate) fn reply_pool_hits() -> u64 {
  REPLY_POOL_HITS.with(core::cell::Cell::get)
}

#[cfg(test)]
/// Number of idle reply channels currently pooled on this shard thread.
pub(crate) fn reply_pool_len() -> usize {
  REPLY_POOL.with(|pool| pool.borrow().len())
}

/// A request to the owner (its reply channel travels beside it in [`Asked`]).
enum Request {
  Begin {
    header: Header,
    alive: ChannelReceiver<()>,
  },
  Section {
    landing: u64,
    kind: SectionKind,
    len: u64,
  },
  /// Begins a predigestable section and returns its sealed [`PreDigestContext`]
  /// ([`SlicedLanding::section_predigest`]).
  SectionPreDigest {
    landing: u64,
    kind: SectionKind,
    len: u64,
  },
  /// A part's bytes, answered with the same buffer emptied once written, for the landing's next part
  /// ([`SlicedLanding::part`]).
  Part {
    landing: u64,
    bytes: Vec<u8>,
  },
  /// One sealed multi-MiB [`PreDigestedSlab`] whose plain BLAKE3 CV, per-block keyed digests, and
  /// CRC-32C were computed off-owner, answered with the emptied buffer for reuse
  /// ([`SlicedLanding::part_predigested`]).
  PartPreDigested {
    landing: u64,
    slab: PreDigestedSlab,
  },
  Commit {
    landing: u64,
    sync: SyncPolicy,
  },
  /// Explicit durability barrier covering all buffered landings since the last sync (S4 / A-904).
  Sync,
  /// Non-vacuity counter of buffered landings synced through the store's sync barrier (S4 / A-904).
  BufferedSynced,
  /// The daemon stops the owner ([`StoreOwner::stop`]): it ends now, whatever handles are still held.
  Stop,
  /// A sliced landing was let go: wakes the owner to look at its liveness channel.
  Dropped,
  Land {
    header: Header,
    parts: Vec<Part>,
    sync: SyncPolicy,
  },
  Piece {
    identity: Identity,
    len: u64,
    offset: u64,
  },
  Sections {
    row: Changeset,
  },
  Read {
    offset: u64,
    len: u64,
  },
  Changesets {
    repository: u128,
    from: u64,
    limit: usize,
  },
  Text {
    repository: u128,
    identity: Identity,
    offset: u64,
    /// The most bytes the answer copies: a piece ([`PIECE_BYTES`]) or a caller's step ([`StoreHandle::text_slice`]).
    most: u64,
    /// The asker's buffer, the slice appended to it and the buffer answered ([`StoreHandle::text_slice_into`]).
    into: Vec<u8>,
  },
  Texts {
    repository: u128,
    identities: Vec<Identity>,
    most: u64,
  },
  TextRow {
    repository: u128,
    identity: Identity,
  },
  Forget {
    repository: u128,
    sequence: u64,
  },
  PathTexts {
    repository: u128,
    path: Vec<u8>,
    from: u64,
    limit: usize,
  },
  TextsByTool {
    repository: u128,
    logs: Vec<(Vec<u8>, Vec<Vec<u8>>)>,
  },
  Places {
    places: Vec<Place>,
  },
  PlacesFlat {
    places: Vec<Place>,
    max_bytes: u64,
  },
  /// Resolves `places` into a [`VerifiedReadPlan`] for parallel off-owner verified reads
  /// (Wave-13 Card 1).
  PlanSpans {
    places: Vec<Place>,
    max_bytes: u64,
    max_extent_bytes: usize,
  },
  /// Resolves one `(identity, expected_len, offset, len)` payload span with [`Store::piece`]
  /// missing/length-mismatch semantics into an optional [`VerifiedReadPlan`] (Wave-13 Card 1).
  PlanPayloadSpan {
    identity: Identity,
    expected_len: u64,
    offset: u64,
    len: u64,
    max_extent_bytes: usize,
  },
  /// Plans a batch of text reads in `repository`, splitting base-free raw rows onto a
  /// [`VerifiedReadPlan`] and returning explicit fallback/missing ID lists (`W13.2-C1`).
  PlanTexts {
    repository: u128,
    identities: Vec<Identity>,
  },
  /// Plans exact-offset on-disk raw text reads in `repository` with optional `LOG_FILE` reader
  /// duplication (`W13.2-D3a`, `A-998`).
  PlanRawTexts {
    repository: u128,
    identities: Vec<Identity>,
    need_reader: bool,
  },
  /// Non-vacuity counter of flat chunk batches served through [`Store::places_bytes_flat`].
  FlatChunkBatches,
}

impl Request {
  /// Whether it asks for a flush that others waiting may share: a whole synchronous landing, or a sync.
  fn shares_flush(&self) -> bool {
    matches!(
      self,
      Request::Sync
        | Request::Land {
          sync: SyncPolicy::Sync,
          ..
        }
    )
  }

  /// Whether it waits for the open sliced landing to end: a landing, which is written where the open one is; a sync,
  /// which the log refuses beside an open record; and a forget, which syncs what is buffered and follows every landing
  /// asked before it.
  fn waits_for_open_landing(&self) -> bool {
    matches!(
      self,
      Request::Land { .. } | Request::Begin { .. } | Request::Sync | Request::Forget { .. }
    )
  }

  /// Whether it lands, whole, the changeset `sequence` of `repository`.
  fn lands(&self, (repository, sequence): (u128, u64)) -> bool {
    matches!(
      self,
      Request::Land { header, .. }
        if header.repository == repository && header.sequence == sequence
    )
  }

  /// Its kind's name, as the owner's log names a request.
  fn kind(&self) -> &'static str {
    match self {
      Request::Begin { .. } => "begin",
      Request::Section { .. } => "section",
      Request::SectionPreDigest { .. } => "section predigest",
      Request::Part { .. } => "part",
      Request::PartPreDigested { .. } => "part predigested",
      Request::Commit { .. } => "commit",
      Request::Sync => "sync",
      Request::BufferedSynced => "buffered synced",
      Request::Stop => "stop",
      Request::Dropped => "dropped",
      Request::Land { .. } => "land",
      Request::Piece { .. } => "piece",
      Request::Sections { .. } => "sections",
      Request::Read { .. } => "read",
      Request::Changesets { .. } => "changesets",
      Request::Text { .. } => "text",
      Request::Texts { .. } => "texts",
      Request::TextRow { .. } => "text row",
      Request::Forget { .. } => "forget",
      Request::PathTexts { .. } => "path texts",
      Request::TextsByTool { .. } => "texts by tool",
      Request::Places { .. } => "places",
      Request::PlacesFlat { .. } => "places flat",
      Request::PlanSpans { .. } => "plan spans",
      Request::PlanPayloadSpan { .. } => "plan payload span",
      Request::PlanTexts { .. } => "plan texts",
      Request::PlanRawTexts { .. } => "plan raw texts",
      Request::FlatChunkBatches => "flat chunk batches",
    }
  }
}

/// A request as the owner receives it: when its asker sent it ([`slates_machine::clock::monotonic_ns`], one clock for
/// every thread of the host), whether its caller consumes [`Served`], and its single pooled reply channel.
struct Asked {
  sent_ns: u64,
  timing: Timing,
  answer: Option<ReplySlot>,
  request: Request,
}

impl fmt::Debug for Asked {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Asked")
      .field("sent_ns", &self.sent_ns)
      .field("timing", &self.timing)
      .field("request", &self.request)
      .finish_non_exhaustive()
  }
}

impl Asked {
  /// `request` with no asker waiting on its reply or timing (the daemon's stop, a dropped landing's wake).
  fn untimed(request: Request) -> Self {
    Asked {
      sent_ns: 0,
      timing: Timing::Untimed,
      answer: None,
      request,
    }
  }
}

/// How the owner served one request (goal 93, main's order of 2026-11-25: hg's 57k clone waited 121.35 s on 6,232 store
/// asks, about 19 ms an ask, the bulk of its 165.8 s): sent back before its answer, so its asker splits its wait.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Served {
  /// Queued behind other requests the owner was serving when it was sent.
  behind_ns: u64,
  /// The owner's own wake: sent while the owner waited for work, until it took the request.
  wake_ns: u64,
  /// The owner's service, from taking it to answering (its disk reads among it).
  serve_ns: u64,
  /// The changeset log's reads within the service ([`crate::log::ChangesetLog::read_ns`]).
  disk_ns: u64,
  /// When it was answered.
  done_ns: u64,
  /// How the owner, waiting for work, met it: spinning (a hit), parked, or neither (it was queued).
  met: Met,
  /// The owner's text cache as the request left it ([`text_cache_seen`]).
  texts: TextCacheFigures,
}

/// How the owner met a request while it waited for work (goal 93, main's ruling of 2026-11-25: the 57k clone's store
/// wait was 86.6% the owner's wake, 144.82 s of 167.27 s over 812,896 requests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Met {
  /// It was queued: the owner was not waiting.
  #[default]
  Queued,
  /// The owner spun for it, this long, and it came: no wake.
  Spun(u64),
  /// The owner spun this long, then parked, and woke for it.
  Parked(u64),
}

/// What a handle's asks of the owner waited on, all told since it was last taken (`StoreHandle::take_waits`): each
/// ask's wait split into its parts, which sum to its whole (goal 93, main's order of 2026-11-25).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AskWaits {
  /// The asks answered.
  pub asks: u64,
  /// Their whole waits, from the send to the answer's arrival on the asking task.
  pub total_ns: u64,
  /// Queued behind other requests the owner was serving.
  pub behind_ns: u64,
  /// The owner's wake from waiting for work.
  pub wake_ns: u64,
  /// The owner's service but its disk reads: making texts, reading the engine's rows, copying.
  pub serve_ns: u64,
  /// The changeset log's reads within the service.
  pub disk_ns: u64,
  /// From the owner's answer to the asking task's taking it: the hop back and the asking shard's own turn.
  pub back_ns: u64,
  /// The longest whole wait.
  pub most_ns: u64,
  /// The asks the owner met spinning, no wake ([`StoreOwner::start`]'s spin).
  pub spin_hits: u64,
  /// The asks the owner met parked, woken for them.
  pub parks: u64,
  /// The nanoseconds the owner spun waiting for them, hits and misses.
  pub spin_ns: u64,
}

impl AskWaits {
  /// One ask more: sent at `sent_ns`, served as `served` says, taken at `taken_ns`.
  fn add(&mut self, served: &Served, (sent_ns, taken_ns): (u64, u64)) {
    let total = taken_ns.saturating_sub(sent_ns);
    self.asks = self.asks.saturating_add(1);
    self.total_ns = self.total_ns.saturating_add(total);
    self.behind_ns = self.behind_ns.saturating_add(served.behind_ns);
    self.wake_ns = self.wake_ns.saturating_add(served.wake_ns);
    self.serve_ns = self
      .serve_ns
      .saturating_add(served.serve_ns.saturating_sub(served.disk_ns));
    self.disk_ns = self.disk_ns.saturating_add(served.disk_ns);
    self.back_ns = self
      .back_ns
      .saturating_add(taken_ns.saturating_sub(served.done_ns));
    self.most_ns = self.most_ns.max(total);
    match served.met {
      Met::Queued => {}
      Met::Spun(ns) => {
        self.spin_hits = self.spin_hits.saturating_add(1);
        self.spin_ns = self.spin_ns.saturating_add(ns);
      }
      Met::Parked(ns) => {
        self.parks = self.parks.saturating_add(1);
        self.spin_ns = self.spin_ns.saturating_add(ns);
      }
    }
  }
}

std::thread_local! {
  /// What this thread's reads of the owner waited on since last taken ([`take_read_waits`]): a fetch's asks (texts, a
  /// text's slice, rows by tool, places), which the asking shard's tasks make on its thread alone. The shard's state
  /// lives the same way (`slates-server`'s `state`); a task never moves between shards.
  static READ_WAITS: core::cell::Cell<AskWaits> = const { core::cell::Cell::new(AskWaits {
    asks: 0,
    total_ns: 0,
    behind_ns: 0,
    wake_ns: 0,
    serve_ns: 0,
    disk_ns: 0,
    back_ns: 0,
    most_ns: 0,
    spin_hits: 0,
    parks: 0,
    spin_ns: 0,
  }) };
}

/// What this thread's reads of the owner (a fetch's asks: texts, a text's slice, rows by tool, places) waited on since
/// last taken, each split into its parts ([`AskWaits`]); none left after (goal 93, main's order of 2026-11-25).
pub fn take_read_waits() -> AskWaits {
  READ_WAITS.with(core::cell::Cell::take)
}

std::thread_local! {
  /// The owner's text cache as this thread's last read left it ([`text_cache_seen`]).
  static TEXT_CACHE_SEEN: core::cell::Cell<TextCacheFigures> = const { core::cell::Cell::new(TextCacheFigures {
    reserved: 0,
    bound: 0,
    walks: 0,
    walk_bytes: 0,
    index: 0,
  }) };
}

/// The owner's text cache (its reserved bytes, its bound, its walks in flight) as this thread's last read left it: what the asking shard's memory status reports of it, the owner's state crossing to no other thread (goal 93,
/// main's ruling of 2026-11-25: the 32 MB the cache's chunks held after hg's 57k push, with nothing to say why).
pub fn text_cache_seen() -> TextCacheFigures {
  TEXT_CACHE_SEEN.with(core::cell::Cell::get)
}

std::thread_local! {
  /// The flush of the last changeset this thread's asks landed ([`StoreHandle::land`], [`SlicedLanding::commit`]):
  /// the store's own `sync_data` (`Located::flush_ns`), none since it was last taken.
  static LANDED_FLUSH_NS: core::cell::Cell<Option<u64>> = const { core::cell::Cell::new(None) };
}

/// The device's durable flush as the last changeset this thread's asks landed took it, the store's own `sync_data`
/// without the owner's queue or the hop back (goal 93 P7, main's ruling of 2026-11-25: the import's rent-or-buy bound
/// prices a batch against it); none since it was last taken.
pub fn take_landed_flush_ns() -> Option<u64> {
  LANDED_FLUSH_NS.with(core::cell::Cell::take)
}

/// Notes `located`'s flush as the last this thread's asks landed ([`take_landed_flush_ns`]).
fn landed_flush(located: &Located) {
  LANDED_FLUSH_NS.with(|flush| flush.set(Some(located.flush_ns)));
}

/// The owner's timing of the request it serves ([`Served`]), sent inline with its reply.
struct Timer {
  timing: Timing,
  behind_ns: u64,
  wake_ns: u64,
  dequeued_ns: u64,
  disk_before: u64,
  met: Met,
  /// The request's kind ([`Request::kind`]).
  kind: &'static str,
  /// Once answered: its service and the log reads within it.
  served: Option<(u64, u64)>,
}

impl Timer {
  /// The timing of a request sent at `sent_ns`, taken at `dequeued_ns` by an owner that began waiting for work at
  /// `idle_ns`: sent after it, its wait was the owner's wake; before, it queued behind the owner's other work.
  fn of(
    (sent_ns, timing, kind): (u64, Timing, &'static str),
    (idle_ns, dequeued_ns, met): (u64, u64, Met),
    store: &Store,
  ) -> Self {
    let waited = dequeued_ns.saturating_sub(sent_ns);
    let (behind_ns, wake_ns, met) = if sent_ns >= idle_ns {
      (0, waited, met)
    } else {
      (waited, 0, Met::Queued)
    };
    Timer {
      timing,
      behind_ns,
      wake_ns,
      dequeued_ns,
      disk_before: store.log().read_ns(),
      met,
      kind,
      served: None,
    }
  }

  /// Answers `outcome` on `answer` in a single envelope, embedding [`Served`] (with the text cache
  /// figures as the request left it) only for [`Timing::Read`] asks and skipping `texts.figures()`
  /// on quiet requests.
  fn reply(
    &mut self,
    (store, texts): (&Store, &TextCache),
    answer: Option<ReplySlot>,
    outcome: Result<Reply, StoreError>,
  ) {
    let done_ns = slates_machine::clock::monotonic_ns();
    let (serve_ns, disk_ns) = (
      done_ns.saturating_sub(self.dequeued_ns),
      store.log().read_ns().saturating_sub(self.disk_before),
    );
    self.served = Some((serve_ns, disk_ns));
    let Some(answer) = answer else {
      return;
    };
    let served = (self.timing == Timing::Read).then(|| Served {
      behind_ns: self.behind_ns,
      wake_ns: self.wake_ns,
      serve_ns,
      disk_ns,
      done_ns,
      met: self.met,
      texts: texts.figures(),
    });
    answer.reply(served, outcome);
  }

  /// Logs this request where its service was the owner's longest yet (`longest_ns`, raised to it): its kind and parts,
  /// so the slowest request a run met names itself (main's 57k table at 459c07141: one request of 863 ms, unnamed). A
  /// new longest at most once a doubling past the first, so the log holds a few lines a run however many requests.
  fn log_if_longest(&self, longest_ns: &mut u64) {
    let Some((serve_ns, disk_ns)) = self.served else {
      return;
    };
    if serve_ns <= longest_ns.saturating_mul(2) {
      return;
    }
    *longest_ns = serve_ns;
    slates_machine::log_line!(
      "slates-store: the owner's longest service yet: a {} request served in {} ns ({} ns of it its log's reads), \
       {} ns behind other work, {} ns its wake",
      self.kind,
      serve_ns,
      disk_ns,
      self.behind_ns,
      self.wake_ns
    );
  }
}

/// Why a request to the owner did not get its answer.
#[derive(Debug)]
pub enum OwnerError {
  /// The owner's queue is full: the caller refuses or retries (the push's own refusal).
  Busy,
  /// The owner is gone (stopped, or its thread ended).
  Gone,
  /// The store refused.
  Store(StoreError),
  /// The handle was used where a task's wait is not (a plain thread uses the store directly, or a test drives a shard),
  /// or the owner's stop, a plain thread's wait, was asked on a shard, which never blocks.
  NotOnShard,
}

impl fmt::Display for OwnerError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Busy => f.write_str("the store's owner has no room for another request now"),
      Self::Gone => f.write_str("the store's owner is gone"),
      Self::Store(error) => write!(f, "{error}"),
      Self::NotOnShard => f.write_str("the store's handle waits only as a shard's task"),
    }
  }
}

impl std::error::Error for OwnerError {}

/// The owner's thread, held by the daemon.
#[derive(Debug)]
pub struct StoreOwner {
  thread: slates_rt::registry::WaitedThread<Result<(), StoreError>>,
  handle: StoreHandle,
}

/// A shard's way to the owner; clone one for each shard.
#[derive(Debug, Clone)]
pub struct StoreHandle {
  requests: Sender<Asked>,
  /// The id of the standing grant the store's directory was opened under ([`crate::store::grant_id`]): what a
  /// landing's header names.
  grant: u64,
  /// Derived ceiling on idle reply channels pooled per shard thread (`waiting.min(REPLY_POOL_MAX)`).
  reply_pool_cap: usize,
}

impl fmt::Debug for Request {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Request::Begin { header, .. } => f
        .debug_struct("Begin")
        .field("header", header)
        .finish_non_exhaustive(),
      Request::Section {
        landing, kind, len, ..
      } => f
        .debug_struct("Section")
        .field("landing", landing)
        .field("kind", kind)
        .field("len", len)
        .finish_non_exhaustive(),
      Request::SectionPreDigest { landing, kind, len } => f
        .debug_struct("SectionPreDigest")
        .field("landing", landing)
        .field("kind", kind)
        .field("len", len)
        .finish(),
      Request::Part { landing, bytes } => f
        .debug_struct("Part")
        .field("landing", landing)
        .field("len", &bytes.len())
        .finish_non_exhaustive(),
      Request::PartPreDigested { landing, slab } => f
        .debug_struct("PartPreDigested")
        .field("landing", landing)
        .field("slab_offset", &slab.slab_offset())
        .field("len", &slab.len())
        .finish_non_exhaustive(),
      Request::Commit { landing, sync } => f
        .debug_struct("Commit")
        .field("landing", landing)
        .field("sync", sync)
        .finish_non_exhaustive(),
      Request::Sync => f.write_str("Sync"),
      Request::BufferedSynced => f.write_str("BufferedSynced"),
      Request::Stop => f.write_str("Stop"),
      Request::Dropped => f.write_str("Dropped"),
      Request::Land {
        header,
        parts,
        sync,
      } => f
        .debug_struct("Land")
        .field("header", header)
        .field("parts", &parts.len())
        .field("sync", sync)
        .finish_non_exhaustive(),
      Request::Piece { len, offset, .. } => f
        .debug_struct("Piece")
        .field("len", len)
        .field("offset", offset)
        .finish_non_exhaustive(),
      Request::Sections { row } => f
        .debug_struct("Sections")
        .field("row", row)
        .finish_non_exhaustive(),
      Request::Text {
        repository, offset, ..
      } => f
        .debug_struct("Text")
        .field("repository", repository)
        .field("offset", offset)
        .finish_non_exhaustive(),
      Request::Forget {
        repository,
        sequence,
      } => f
        .debug_struct("Forget")
        .field("repository", repository)
        .field("sequence", sequence)
        .finish_non_exhaustive(),
      Request::Texts {
        repository,
        identities,
        most,
      } => f
        .debug_struct("Texts")
        .field("repository", repository)
        .field("identities", &identities.len())
        .field("most", most)
        .finish_non_exhaustive(),
      Request::TextRow { repository, .. } => f
        .debug_struct("TextRow")
        .field("repository", repository)
        .finish_non_exhaustive(),
      Request::PathTexts {
        repository, from, ..
      } => f
        .debug_struct("PathTexts")
        .field("repository", repository)
        .field("from", from)
        .finish_non_exhaustive(),
      Request::TextsByTool { repository, logs } => f
        .debug_struct("TextsByTool")
        .field("repository", repository)
        .field("logs", &logs.len())
        .finish_non_exhaustive(),
      Request::Places { places } => f
        .debug_struct("Places")
        .field("places", &places.len())
        .finish_non_exhaustive(),
      Request::PlacesFlat { places, max_bytes } => f
        .debug_struct("PlacesFlat")
        .field("places", &places.len())
        .field("max_bytes", max_bytes)
        .finish_non_exhaustive(),
      Request::PlanSpans {
        places,
        max_bytes,
        max_extent_bytes,
      } => f
        .debug_struct("PlanSpans")
        .field("places", &places.len())
        .field("max_bytes", max_bytes)
        .field("max_extent_bytes", max_extent_bytes)
        .finish_non_exhaustive(),
      Request::PlanPayloadSpan {
        expected_len,
        offset,
        len,
        max_extent_bytes,
        ..
      } => f
        .debug_struct("PlanPayloadSpan")
        .field("expected_len", expected_len)
        .field("offset", offset)
        .field("len", len)
        .field("max_extent_bytes", max_extent_bytes)
        .finish_non_exhaustive(),
      Request::PlanTexts {
        repository,
        identities,
      } => f
        .debug_struct("PlanTexts")
        .field("repository", repository)
        .field("identities", &identities.len())
        .finish(),
      Request::PlanRawTexts {
        repository,
        identities,
        need_reader,
      } => f
        .debug_struct("PlanRawTexts")
        .field("repository", repository)
        .field("identities", &identities.len())
        .field("need_reader", need_reader)
        .finish(),
      Request::FlatChunkBatches => f.write_str("FlatChunkBatches"),
      Request::Read { offset, len } => f
        .debug_struct("Read")
        .field("offset", offset)
        .field("len", len)
        .finish_non_exhaustive(),
      Request::Changesets {
        repository, from, ..
      } => f
        .debug_struct("Changesets")
        .field("repository", repository)
        .field("from", from)
        .finish_non_exhaustive(),
    }
  }
}

impl StoreOwner {
  /// Opens the store in `root` on a thread of its own (the store recovers there before the first request is served),
  /// with room for `waiting` requests at once; waiting for work, it spins only where the next request is predicted
  /// within a park's wake, which it learns as it runs from `wake_seed_ns` (the machine's `spin_before_park_ns`; 0 where
  /// none is known: no spin until a wake is measured) ([`Gaps`], [`Wake`]).
  pub fn start(
    root: StoreRoot,
    sizing: Sizing,
    (waiting, wake_seed_ns): (usize, u64),
  ) -> Result<Self, OwnerError> {
    Self::start_with_waiters(root, sizing, (waiting, wake_seed_ns), waiting)
  }

  /// Opens the store in `root` with channel capacity `waiting` (also sizing its read cache), wake seed
  /// `wake_seed_ns`, and places for `waiters` concurrent read tasks waiting asynchronously for room when the channel is
  /// momentarily full.
  pub fn start_with_waiters(
    root: StoreRoot,
    sizing: Sizing,
    (waiting, wake_seed_ns): (usize, u64),
    waiters: usize,
  ) -> Result<Self, OwnerError> {
    let grant = crate::store::grant_id(root.grant().target.device, root.grant().target.inode);
    let (requests, incoming) =
      sync::channel_with(waiting, waiters.max(waiting)).map_err(|_| OwnerError::Busy)?;
    let thread = slates_rt::registry::spawn_waited(
      std::thread::Builder::new().name("slates-store".to_owned()),
      move || serve(root, sizing, incoming, (waiting, wake_seed_ns)),
    )
    .map_err(|_| OwnerError::Gone)?;
    Ok(Self {
      thread,
      handle: StoreHandle {
        requests,
        grant,
        reply_pool_cap: waiting.min(REPLY_POOL_MAX),
      },
    })
  }

  /// A handle for a shard.
  pub fn handle(&self) -> StoreHandle {
    self.handle.clone()
  }

  /// Stops the owner and joins it, on a plain thread (the daemon's, once its shards have stopped): its open landing let
  /// go, its checkpoint written, its store closed. The owner ends at the stop whatever handles are still held, so the
  /// join waits for the request it is serving and the checkpoint, never for a handle to go; every request queued or
  /// sent after it is refused [`OwnerError::Gone`] (its queue closes with it). The owner's own failure (its open or its
  /// checkpoint) is the answer.
  ///
  /// # Errors
  /// `NotOnShard` when asked on a shard (it would block one); `Gone` when the owner's thread did not end cleanly; the
  /// store's refusal of its open or its checkpoint.
  pub fn stop(self) -> Result<(), OwnerError> {
    match self
      .handle
      .requests
      .blocking_send(Asked::untimed(Request::Stop))
    {
      // Sent, or the owner is gone already: either way the join ends.
      Ok(()) | Err(SyncError::Closed(_)) => {}
      Err(SyncError::NotOnShardThread(_) | SyncError::Full(_)) => {
        return Err(OwnerError::NotOnShard);
      }
    }
    drop(self.handle);
    match self.thread.join() {
      Ok(result) => result.map_err(OwnerError::Store),
      Err(_) => Err(OwnerError::Gone),
    }
  }
}

/// The gaps the owner waited for work, learned as RFC 6298 learns a round trip (its smoothed mean and mean deviation,
/// gains 1/8 and 1/4): from a request it met while waiting (spun for or parked for) to the request's taking. Its window
/// is a retransmission timeout's (the mean and four deviations), capped (goal 93, main's ruling of 2026-11-25: the 57k
/// clone's store wait was 86.6% the owner's wake, 178 µs a request; a fetch's next ask follows its answer by its shard's
/// turn, so while asks arrive back to back the owner spins through the gap, and once they stop it parks).
#[derive(Clone, Copy, Debug, Default)]
struct Gaps {
  /// The smoothed gap, none learned yet.
  mean_ns: Option<u64>,
  /// Its mean deviation.
  deviation_ns: u64,
}

/// Format: RFC 6298's gain of a new sample into the smoothed mean (alpha = 1/8), as a shift.
const MEAN_GAIN_SHIFT: u32 = 3;
/// Format: RFC 6298's gain of a new sample's deviation into the mean deviation (beta = 1/4), as a shift.
const DEVIATION_GAIN_SHIFT: u32 = 2;
/// Format: RFC 6298's weight of the deviation in a timeout (K = 4).
const DEVIATION_WEIGHT: u64 = 4;

impl Gaps {
  /// One gap more.
  fn learn(&mut self, gap_ns: u64) {
    match self.mean_ns {
      None => {
        self.mean_ns = Some(gap_ns);
        self.deviation_ns = gap_ns / 2;
      }
      Some(mean) => {
        let off = mean.abs_diff(gap_ns);
        self.deviation_ns = self
          .deviation_ns
          .saturating_sub(self.deviation_ns >> DEVIATION_GAIN_SHIFT)
          .saturating_add(off >> DEVIATION_GAIN_SHIFT);
        self.mean_ns = Some(
          mean
            .saturating_sub(mean >> MEAN_GAIN_SHIFT)
            .saturating_add(gap_ns >> MEAN_GAIN_SHIFT),
        );
      }
    }
  }

  /// The next gap predicted: the mean and four deviations (a retransmission timeout's); none before a gap is learned.
  fn predicted(&self) -> Option<u64> {
    self
      .mean_ns
      .map(|mean| mean.saturating_add(self.deviation_ns.saturating_mul(DEVIATION_WEIGHT)))
  }

  /// How long to spin before parking, by rent or buy (main's ruling of 2026-11-25 on the 57k split at 7a9cb385e: asks
  /// 12.7 ms apart against a wake of 1.36 ms, where spinning to a cap would burn about 4.4 s of the owner's CPU for
  /// nothing): spin, at most as long as a park's wake costs, only where the next ask is predicted within that wake;
  /// else park at once. None before a gap is learned.
  fn window(&self, wake: &Wake) -> u64 {
    match self.predicted() {
      Some(predicted) if predicted <= wake.mean_ns => wake.mean_ns,
      _ => 0,
    }
  }
}

/// What a park's wake costs the owner, learned from the requests it met parked (from the later of the request's send and
/// the park, to its taking), smoothed as [`Gaps`] smooths a gap (gain 1/8): measured where it runs, under the load it runs
/// in, never one machine's figure (the 57k split at 7a9cb385e: about 1.36 ms a wake under load 24, against the idle
/// probe's 9.4 us). Seeded, until the first wake is measured, by the machine's profiled wake (`spin_before_park_ns`).
#[derive(Clone, Copy, Debug, Default)]
struct Wake {
  /// The smoothed wake.
  mean_ns: u64,
}

impl Wake {
  /// A wake seeded at `seed_ns`.
  fn seeded(seed_ns: u64) -> Wake {
    Wake { mean_ns: seed_ns }
  }

  /// One wake more.
  fn learn(&mut self, wake_ns: u64) {
    self.mean_ns = self
      .mean_ns
      .saturating_sub(self.mean_ns >> MEAN_GAIN_SHIFT)
      .saturating_add(wake_ns >> MEAN_GAIN_SHIFT);
  }
}

/// The next request, met spinning for at most `window_ns` and then parked for ([`Met`]); none once every sender is gone.
fn waited_for(incoming: &mut ChannelReceiver<Asked>, window_ns: u64) -> Option<(Asked, Met)> {
  let began = slates_machine::clock::monotonic_ns();
  let mut spun = 0u64;
  while spun < window_ns {
    match incoming.try_recv() {
      Ok(Some(asked)) => return Some((asked, Met::Spun(spun))),
      Ok(None) => core::hint::spin_loop(),
      Err(_) => return None,
    }
    spun = slates_machine::clock::monotonic_ns().saturating_sub(began);
  }
  incoming
    .blocking_recv()
    .ok()
    .map(|asked| (asked, Met::Parked(spun)))
}

/// Answers every request with [`StoreError::Unopened`] naming `reason`, until every handle is gone: the owner of a store
/// that could not be opened.
fn refuse_all(incoming: &mut ChannelReceiver<Asked>, reason: &str) {
  while let Ok(asked) = incoming.blocking_recv() {
    match asked.request {
      Request::Stop => return,
      Request::Dropped => {}
      _ => {
        if let Some(answer) = asked.answer {
          answer.reply(None, Err(StoreError::Unopened(reason.into())));
        }
      }
    }
  }
}

/// A landed changeset and when the owner sent its answer, on `slates_machine::clock::monotonic_ns` (red 4 of diag CI 9,
/// main 01a20182's ruling (a') of 2026-11-27): one read on the owner's thread a landing.
#[derive(Debug, Clone, Copy)]
pub struct Landed {
  /// Where it landed.
  pub located: Located,
  /// When the owner sent the answer, on the machine's monotonic clock, which every thread of the process reads alike.
  pub sent_ns: u64,
}

/// The owner's loop: open (recovering), then answer requests until every handle is gone, then checkpoint.
fn serve(
  root: StoreRoot,
  sizing: Sizing,
  mut incoming: ChannelReceiver<Asked>,
  (waiting, wake_seed_ns): (usize, u64),
) -> Result<(), StoreError> {
  let at = root.target().key.clone();
  let mut store = match Store::open(root, sizing) {
    Ok(store) => store,
    Err(error) => {
      // Never ended with no word (goal 93, jupiter's red): the reason is logged once, and every request is answered with
      // it until the daemon lets the owner go, so a creation names it rather than a gone owner or a busy shard.
      let reason = error.to_string().into_boxed_str();
      slates_machine::log_line!(
        "slates-store: the version-control store at {at} could not be opened: {reason}; every request is refused with it"
      );
      refuse_all(&mut incoming, &reason);
      return Err(error);
    }
  };
  // The owner lands bytes the request carries; nothing is staged on its side.
  let staging = Staging::new(0);
  // The texts the owner made from their chains (A-645's derived per-path read form), kept across requests, so a clone
  // streaming a path's versions in order makes each from the one before: those the last `waiting` reads lent, one a
  // waiting request (`TextCache::for_reads`).
  let mut texts = TextCache::for_reads(waiting);
  let mut landings = Landings {
    open: None,
    held: VecDeque::new(),
    waiting,
    next: 0,
  };
  serve_requests(
    (&mut store, &staging, &mut texts),
    &mut landings,
    &mut incoming,
    wake_seed_ns,
  );
  finish_store(&mut store, &at)
}

/// When the owner began waiting for a request, when it took it, and how it met it ([`Met`]).
type Taken = (u64, u64, Met);

/// Serves requests, the oldest first, until the daemon stops the owner or every handle is gone.
fn serve_requests(
  (store, staging, texts): (&mut Store, &Staging, &mut TextCache),
  landings: &mut Landings,
  incoming: &mut ChannelReceiver<Asked>,
  wake_seed_ns: u64,
) {
  let mut gaps = Gaps::default();
  let mut wake = Wake::seeded(wake_seed_ns);
  // Whether a request was served yet: the wait before the first is the owner's start, not a gap between asks, and is
  // never learned as one (a slow start, a test's setup under load, read as a long gap, kept a burst parked).
  let mut served_once = false;
  // The longest service a request has had, for the log ([`Timer::log_if_longest`]).
  let mut longest_ns = 0u64;
  // The request taken to see whether it shares the flush of the one before it: the oldest waiting.
  let mut peeked: Option<Asked> = None;
  loop {
    landings.let_go_if_dropped(store);
    // From here the owner waits for work: a request sent after it waited on the owner's wake, one before on its work.
    let idle_ns = slates_machine::clock::monotonic_ns();
    let Some((asked, met)) = next_request(peeked.take(), landings, incoming, gaps.window(&wake))
    else {
      return;
    };
    let dequeued_ns = slates_machine::clock::monotonic_ns();
    learn_wait(
      (&mut gaps, &mut wake, &mut served_once),
      met,
      &asked,
      (idle_ns, dequeued_ns),
    );
    landings.let_go_if_dropped(store);
    let Some(asked) = landings.hold_while_open(asked) else {
      continue;
    };
    let taken = (idle_ns, dequeued_ns, met);
    match asked.request {
      Request::Stop => return,
      Request::Dropped => {}
      _ => {
        peeked = serve_asked(
          (store, staging, texts),
          (landings, incoming),
          (asked, taken),
          &mut longest_ns,
        );
      }
    }
  }
}

/// Serves one request, refused where the store cannot yet take back what a refused commit group left in it
/// ([`Store::settle_rows`]): no answer may come from those rows. Returns the request taken and not served, to be served
/// next.
fn serve_asked(
  (store, staging, texts): (&mut Store, &Staging, &mut TextCache),
  (landings, incoming): (&mut Landings, &mut ChannelReceiver<Asked>),
  (asked, taken): (Asked, Taken),
  longest_ns: &mut u64,
) -> Option<Asked> {
  if let Err(error) = store.settle_rows() {
    let mut timer = timer_of(&asked, taken, store);
    timer.reply((store, texts), asked.answer, Err(error));
    return None;
  }
  if landings.may_lead_group(&asked.request) {
    return serve_flushing(
      (store, staging, texts),
      (landings, incoming),
      (asked, taken),
      longest_ns,
    );
  }
  serve_one(
    (store, staging, texts),
    landings,
    (asked, taken),
    longest_ns,
  );
  None
}

/// The timing of `asked`, taken as `taken` says.
fn timer_of(asked: &Asked, taken: Taken, store: &Store) -> Timer {
  let sent = (asked.sent_ns, asked.timing, asked.request.kind());
  Timer::of(sent, taken, store)
}

/// The oldest request waiting, and how the owner met it: the one a commit group stopped at, the landings held behind an
/// open one, then those sent. `None` once every sender is gone.
fn next_request(
  peeked: Option<Asked>,
  landings: &mut Landings,
  incoming: &mut ChannelReceiver<Asked>,
  window_ns: u64,
) -> Option<(Asked, Met)> {
  peeked
    .or_else(|| landings.next_held())
    .map(|asked| (asked, Met::Queued))
    .or_else(|| waited_for(incoming, window_ns))
}

/// Serves one request by itself and answers it.
fn serve_one(
  (store, staging, texts): (&mut Store, &Staging, &mut TextCache),
  landings: &mut Landings,
  (asked, taken): (Asked, Taken),
  longest_ns: &mut u64,
) {
  let mut timer = timer_of(&asked, taken, store);
  let answered = dispatch_request(store, staging, texts, landings, asked.request);
  timer.reply((store, texts), asked.answer, answered);
  timer.log_if_longest(longest_ns);
}

/// Serves `lead`, which ends in a flush: with the requests waiting behind it that can share the flush ([`serve_group`]),
/// or, where the next cannot, none waits or the owner lets no more than one wait, by itself on the path it has always
/// taken; so too while a refused flush awaits its retry, which only a sync served before the landings behind it gives
/// them, and where `lead` is the open landing's commit behind buffered landings, which no flush can be made for before
/// it. Returns the request taken and not served, to be served next.
fn serve_flushing(
  (store, staging, texts): (&mut Store, &Staging, &mut TextCache),
  (landings, incoming): (&mut Landings, &mut ChannelReceiver<Asked>),
  lead: (Asked, Taken),
  longest_ns: &mut u64,
) -> Option<Asked> {
  let next = landings.next_waiting(incoming);
  let open_behind_buffered =
    matches!(lead.0.request, Request::Commit { .. }) && store.has_pending_buffered();
  let alone = store.awaits_flush_retry() || open_behind_buffered;
  match next {
    Some(peer) if peer.request.shares_flush() && !alone && landings.waiting > 1 => serve_group(
      (store, staging, texts),
      (landings, incoming),
      (lead, peer),
      longest_ns,
    ),
    next => {
      if !matches!(lead.0.request, Request::Sync) && !store.has_pending_buffered() {
        GROUP_COMMIT_N1_BYPASS.fetch_add(1, Ordering::Relaxed);
      }
      serve_one((store, staging, texts), landings, lead, longest_ns);
      next
    }
  }
}

/// A request whose answer waits for its commit group's flush.
struct Member {
  timer: Timer,
  answer: Option<ReplySlot>,
  joined: Joined,
}

/// What a commit group's flush owes a member.
enum Joined {
  /// A whole landing ([`Request::Land`]).
  Landed(Located),
  /// A sliced landing's commit ([`Request::Commit`]).
  Committed(Located),
  /// A sync ([`Request::Sync`]).
  Synced,
}

impl Joined {
  /// Its answer, the flush having been made.
  fn answer(self, flushed: &Flushed) -> Result<Reply, StoreError> {
    match self {
      Self::Landed(located) => Ok(Reply::Landed(Landed {
        located: flushed.landing(located),
        sent_ns: slates_machine::clock::monotonic_ns(),
      })),
      Self::Committed(located) => Ok(Reply::Located(flushed.landing(located))),
      Self::Synced => flushed.barrier().map(Reply::Count),
    }
  }
}

/// Serves `lead` and then `peer` and the requests behind it as one commit group: each landing judged and written in turn,
/// one flush for all, then each answered. Stops at the first request that cannot share the flush, or that the group has no
/// room for ([`has_room`]), and returns it to be served next.
fn serve_group(
  (store, staging, texts): (&mut Store, &Staging, &TextCache),
  (landings, incoming): (&mut Landings, &mut ChannelReceiver<Asked>),
  ((lead, taken), peer): ((Asked, Taken), Asked),
  longest_ns: &mut u64,
) -> Option<Asked> {
  // The lead is the open landing's commit, which closes it whatever comes of it, or no landing is open.
  landings.open = None;
  let flushes = store.log_sync_barriers();
  let mut group = store.open_group();
  let mut members: Vec<Member> = Vec::new();
  let mut offered = 0usize;
  let mut joining = Some((lead, taken));
  let mut peeked = Some(peer);
  while let Some(asking) = joining.take() {
    join_group((store, staging, texts), &mut group, &mut members, asking);
    offered = offered.saturating_add(1);
    peeked = peeked.or_else(|| landings.next_waiting(incoming));
    let room = offered < landings.waiting && has_room(store, &group, &members);
    if let Some(peer) = peeked.take_if(|peer| room && peer.request.shares_flush()) {
      let dequeued_ns = slates_machine::clock::monotonic_ns();
      joining = Some((peer, (dequeued_ns, dequeued_ns, Met::Queued)));
    }
  }
  answer_group((store, texts), group, members, (flushes, longest_ns));
  peeked
}

/// Whether a commit group may hold another request for its flush: its waiters, and what puts its landings' rows back if
/// the flush is refused, are held to the memory the store lends landings awaiting a flush. Asked before each request is
/// taken, so the last landing's rows may pass it, as a landing's own rows may alone.
fn has_room(store: &Store, group: &CommitGroup, members: &[Member]) -> bool {
  size_of_val(members).saturating_add(group.held_bytes()) < store.pending_memory_budget()
}

/// Offers one request to `group`: joined, it is a member, answered after the group's flush; refused, it is answered at
/// once, nothing of it left.
fn join_group(
  (store, staging, texts): (&mut Store, &Staging, &TextCache),
  group: &mut CommitGroup,
  members: &mut Vec<Member>,
  (asked, taken): (Asked, Taken),
) {
  let mut timer = timer_of(&asked, taken, store);
  match write_into_group(store, staging, group, &asked.request) {
    Ok(joined) => members.push(Member {
      timer,
      answer: asked.answer,
      joined,
    }),
    Err(error) => timer.reply((store, texts), asked.answer, Err(error)),
  }
}

/// Writes `request`'s landing into `group`, its flush and answer left to the group's.
fn write_into_group(
  store: &mut Store,
  staging: &Staging,
  group: &mut CommitGroup,
  request: &Request,
) -> Result<Joined, StoreError> {
  match request {
    Request::Sync => group.admit_sync().map(|()| Joined::Synced),
    Request::Commit { .. } => store.commit_landing_in_group(group).map(Joined::Committed),
    Request::Land { header, parts, .. } => store
      .land_in_group(group, *header, &contents_of(parts), staging)
      .map(Joined::Landed),
    _ => Err(StoreError::Sizing(
      "a request with no flush to share in a commit group",
    )),
  }
}

/// Flushes `group` once and answers its members in the order they asked. `flushes` is the log's count of flushes before
/// the group opened.
fn answer_group(
  (store, texts): (&mut Store, &TextCache),
  group: CommitGroup,
  members: Vec<Member>,
  (flushes, longest_ns): (u64, &mut u64),
) {
  if members.is_empty() {
    return;
  }
  let flushed = store.flush_group(group);
  if members.len() > 1 && flushed.is_ok() && store.log_sync_barriers() > flushes {
    GROUP_COMMIT_BATCHES.fetch_add(1, Ordering::Relaxed);
    let shared = u64::try_from(members.len()).unwrap_or(u64::MAX);
    GROUP_COMMIT_COALESCED.fetch_add(shared, Ordering::Relaxed);
  }
  for mut member in members {
    let outcome = match &flushed {
      Ok(flushed) => member.joined.answer(flushed),
      Err(error) => Err(error.again()),
    };
    member.timer.reply((store, texts), member.answer, outcome);
    member.timer.log_if_longest(longest_ns);
  }
}

/// Updates the owner's adaptive spin/park estimators (`gaps` and `wake`) from one dequeued request.
fn learn_wait(
  (gaps, wake, served_once): (&mut Gaps, &mut Wake, &mut bool),
  met: Met,
  asked: &Asked,
  (idle_ns, dequeued_ns): (u64, u64),
) {
  let timed = asked.timing != Timing::Untimed;
  // The gap is the asker's: from the wait's start to the request's send, where it carries one sent after it, never to
  // its taking, which for one met parked adds the wake itself (a gap and a wake learned so, the next gap always
  // predicted past the wake, and one park kept the owner parked for good).
  if met != Met::Queued && *served_once {
    let arrived_ns = if timed && asked.sent_ns >= idle_ns {
      asked.sent_ns.min(dequeued_ns)
    } else {
      dequeued_ns
    };
    gaps.learn(arrived_ns.saturating_sub(idle_ns));
  }
  *served_once = true;
  // A timed request met parked carries what the park's wake cost: from the later of its send and the park.
  if let (Met::Parked(spun), true) = (met, timed) {
    let parked_ns = idle_ns.saturating_add(spun).max(asked.sent_ns);
    wake.learn(dequeued_ns.saturating_sub(parked_ns));
  }
}

/// Abandons any uncommitted landing, syncs buffered landings, and writes a closing checkpoint.
fn finish_store(store: &mut Store, at: &str) -> Result<(), StoreError> {
  store.abandon_landing();
  let synced = store.sync();
  if let Err(error) = &synced {
    slates_machine::log_line!(
      "slates-store: the version-control store at {at} failed to sync buffered landings on stop: {error}"
    );
  }
  let checkpointed = store.checkpoint();
  if let Err(error) = &checkpointed {
    slates_machine::log_line!(
      "slates-store: the version-control store at {at} ended without its checkpoint: {error}; a restart replays its log"
    );
  }
  synced.map(|_| ()).and(checkpointed)
}

/// Serves one non-control [`Request`] against `store`, returning the unified [`Reply`] payload.
fn dispatch_request(
  store: &mut Store,
  staging: &Staging,
  texts: &mut TextCache,
  landings: &mut Landings,
  request: Request,
) -> Result<Reply, StoreError> {
  match request {
    Request::Begin { header, alive } => landings.begin(store, header, alive).map(Reply::Landing),
    Request::Section { landing, kind, len } => {
      let step = landings
        .check(landing)
        .and_then(|()| store.landing_section(kind, len));
      landings.failed_lets_go(store, step).map(|()| Reply::Unit)
    }
    Request::SectionPreDigest { landing, kind, len } => {
      dispatch_section_predigest(store, landings, landing, kind, len)
    }
    Request::Part { landing, bytes } => dispatch_part(store, landings, landing, bytes),
    Request::PartPreDigested { landing, slab } => {
      dispatch_part_predigested(store, landings, landing, slab)
    }
    Request::Commit { landing, sync } => landings
      .check(landing)
      .and_then(|()| {
        landings.open = None;
        commit_open_with(store, sync)
      })
      .map(Reply::Located),
    Request::Sync => store.sync().map(Reply::Count),
    Request::BufferedSynced => Ok(Reply::Count(store.buffered_landings_synced())),
    Request::Stop | Request::Dropped => Ok(Reply::Unit),
    Request::Land {
      header,
      parts,
      sync,
    } => land_parts_with(store, header, &parts, staging, sync).map(Reply::Landed),
    Request::Piece {
      identity,
      len,
      offset,
    } => store
      .piece(staging, &identity, len, offset)
      .map(|piece| Reply::MaybeBytes(piece.map(std::borrow::Cow::into_owned))),
    Request::Changesets {
      repository,
      from,
      limit,
    } => store
      .changesets(repository, from, limit)
      .map(Reply::Changesets),
    Request::Sections { row } => sections_of(store, &row).map(Reply::Sections),
    Request::Text {
      repository,
      identity,
      offset,
      most,
      into,
    } => dispatch_text_slice(
      store,
      staging,
      texts,
      repository,
      (identity, offset, most),
      into,
    ),
    Request::Texts {
      repository,
      identities,
      most,
    } => texts_made((store, staging, texts), repository, (&identities, most)).map(Reply::MadeTexts),
    Request::TextRow {
      repository,
      identity,
    } => store.text_row(repository, &identity).map(Reply::TextRow),
    Request::Forget {
      repository,
      sequence,
    } => store.forget(repository, sequence).map(Reply::Count),
    Request::PathTexts {
      repository,
      path,
      from,
      limit,
    } => store
      .path_texts(repository, &path, from, limit)
      .map(Reply::PathTexts),
    Request::TextsByTool { repository, logs } => logs
      .iter()
      .map(|(path, tool_ids)| store.texts_by_tools(repository, path, tool_ids))
      .collect::<Result<TextsByToolRows, StoreError>>()
      .map(Reply::TextsByTool),
    Request::Places { places } => store.places_bytes(staging, &places).map(Reply::Places),
    Request::PlacesFlat { places, max_bytes } => store
      .places_bytes_flat(staging, &places, max_bytes)
      .map(Reply::PlacesFlat),
    Request::PlanSpans {
      places,
      max_bytes,
      max_extent_bytes,
    } => store
      .plan_verified_spans(staging, &places, max_bytes, max_extent_bytes)
      .map(Reply::ReadPlan),
    Request::PlanPayloadSpan {
      identity,
      expected_len,
      offset,
      len,
      max_extent_bytes,
    } => store
      .plan_payload_span(
        staging,
        &identity,
        expected_len,
        (offset, len),
        max_extent_bytes,
      )
      .map(Reply::MaybeReadPlan),
    Request::PlanTexts {
      repository,
      identities,
    } => store
      .plan_texts(staging, repository, &identities)
      .map(Reply::TextReadPlan),
    Request::PlanRawTexts {
      repository,
      identities,
      need_reader,
    } => store
      .plan_raw_texts(staging, repository, &identities, need_reader)
      .map(Reply::RawTextPlan),
    Request::FlatChunkBatches => Ok(Reply::Count(store.flat_chunk_batches())),
    Request::Read { offset, len } => store.read(offset, len).map(Reply::Bytes),
  }
}

/// Begins a predigestable section on a sliced landing and returns its sealed
/// [`PreDigestContext`].
fn dispatch_section_predigest(
  store: &mut Store,
  landings: &mut Landings,
  landing: u64,
  kind: SectionKind,
  len: u64,
) -> Result<Reply, StoreError> {
  let step = landings
    .check(landing)
    .and_then(|()| store.landing_section_predigest(kind, len));
  landings
    .failed_lets_go(store, step)
    .map(Reply::PreDigestContext)
}

/// Writes one part of a sliced landing and returns the emptied caller buffer for reuse.
fn dispatch_part(
  store: &mut Store,
  landings: &mut Landings,
  landing: u64,
  mut bytes: Vec<u8>,
) -> Result<Reply, StoreError> {
  let step = landings.check(landing).and_then(|()| {
    if bytes.len() > PIECE_BYTES {
      return Err(StoreError::Sizing("a landing's part past one piece"));
    }
    store.landing_part(&bytes)
  });
  // Written, the buffer goes back emptied for the landing's next part: one buffer a landing, not one a part.
  landings.failed_lets_go(store, step).map(|()| {
    bytes.clear();
    Reply::Bytes(bytes)
  })
}

/// Writes one sealed multi-MiB [`PreDigestedSlab`] (bounded by [`predigest_slab_cap`]) of a sliced
/// landing and returns the emptied slab buffer for reuse.
fn dispatch_part_predigested(
  store: &mut Store,
  landings: &mut Landings,
  landing: u64,
  slab: PreDigestedSlab,
) -> Result<Reply, StoreError> {
  let cap = predigest_slab_cap().get();
  let step = landings.check(landing).and_then(|()| {
    if slab.len() > cap {
      return Err(StoreError::Sizing("a pre-digested slab past the slab cap"));
    }
    store.landing_part_predigested(slab)
  });
  landings.failed_lets_go(store, step).map(Reply::Bytes)
}

/// Appends one slice of a text to the caller's reusable buffer `into` (`Request::Text`).
fn dispatch_text_slice(
  store: &mut Store,
  staging: &Staging,
  texts: &mut TextCache,
  repository: u128,
  (identity, offset, most): (Identity, u64, u64),
  mut into: Vec<u8>,
) -> Result<Reply, StoreError> {
  store
    .text_slice(staging, repository, (&identity, offset, most), texts)
    .map(|text| {
      Reply::MaybeBytes(text.map(|slice| {
        into.extend_from_slice(slice);
        into
      }))
    })
}

/// Commits the store's open landing using `sync` policy.
fn commit_open_with(store: &mut Store, sync: SyncPolicy) -> Result<Located, StoreError> {
  match sync {
    SyncPolicy::Sync => store.commit_landing(),
    SyncPolicy::Buffered => store.commit_landing_buffered(),
  }
}

/// A landing's `parts` as the store takes its sections.
fn contents_of(parts: &[Part]) -> Vec<(SectionKind, Contents<'_>)> {
  parts
    .iter()
    .map(|(kind, bytes)| (*kind, Contents::Bytes(bytes)))
    .collect()
}

/// Lands `parts` on `store` under `sync` policy and stamps when the answer leaves the owner.
fn land_parts_with(
  store: &mut Store,
  header: Header,
  parts: &[Part],
  staging: &Staging,
  sync: SyncPolicy,
) -> Result<Landed, StoreError> {
  let sections = contents_of(parts);
  let landed = match sync {
    SyncPolicy::Sync => store.land(header, &sections, staging),
    SyncPolicy::Buffered => store.land_buffered(header, &sections, staging),
  };
  landed.map(|located| Landed {
    located,
    sent_ns: slates_machine::clock::monotonic_ns(),
  })
}

/// The owner's sliced landing, if one is open, and the requests held behind it.
struct Landings {
  /// The open landing: its number and the liveness channel whose sender its client holds.
  open: Option<(u64, ChannelReceiver<()>)>,
  /// Landings (whole or sliced), syncs and forgets that arrived while one was open, in order.
  held: VecDeque<Asked>,
  /// The most held at once: the request channel's own capacity, so the owner's queue is bounded as the channel is; as
  /// many again for a forget ([`Landings::hold_while_open`]).
  waiting: usize,
  /// The next landing's number.
  next: u64,
}

impl Landings {
  /// Lets the open landing go when its client has let its liveness sender go.
  fn let_go_if_dropped(&mut self, store: &mut Store) {
    let dropped = match &mut self.open {
      Some((_, alive)) => matches!(alive.try_recv(), Err(SyncError::Closed(()))),
      None => false,
    };
    if dropped {
      self.open = None;
      store.abandon_landing();
    }
  }

  /// The oldest held request, once no landing is open.
  fn next_held(&mut self) -> Option<Asked> {
    if self.open.is_some() {
      return None;
    }
    self.held.pop_front()
  }

  /// The oldest request waiting behind a synchronous landing or sync being served, which leaves no landing open: held
  /// behind one before, or sent. `None` where none waits now.
  fn next_waiting(&mut self, incoming: &mut ChannelReceiver<Asked>) -> Option<Asked> {
    self
      .held
      .pop_front()
      .or_else(|| incoming.try_recv().ok().flatten())
  }

  /// Whether `request` ends in a flush that others may share, and can be served now: a whole synchronous landing, a
  /// sync, or the synchronous commit of the landing that is open.
  fn may_lead_group(&self, request: &Request) -> bool {
    match request {
      Request::Commit {
        landing,
        sync: SyncPolicy::Sync,
      } => self.check(*landing).is_ok(),
      request => request.shares_flush(),
    }
  }

  /// `request`, to serve now; or `None` when it must wait for the open landing
  /// ([`Request::waits_for_open_landing`]): held, or, when the queue is full, answered
  /// [`StoreError::Held`] (its asker's [`OwnerError::Busy`]). A forget refused would leave its changeset
  /// in the store, so it lets go of the held landing it would undo and has as much room again.
  fn hold_while_open(&mut self, asked: Asked) -> Option<Asked> {
    if self.open.is_none() || !asked.request.waits_for_open_landing() {
      return Some(asked);
    }
    let mut room = self.waiting;
    if let Request::Forget {
      repository,
      sequence,
    } = asked.request
    {
      self.let_go_held((repository, sequence));
      room = room.saturating_add(self.waiting);
    }
    if self.held.len() < room {
      self.held.push_back(asked);
      return None;
    }
    if let Some(answer) = asked.answer {
      answer.reply(None, Err(StoreError::Held));
    }
    None
  }

  /// Takes the whole landings of `changeset`, a repository and a sequence, out of the queue unwritten, each
  /// answered [`StoreError::NoLanding`].
  fn let_go_held(&mut self, changeset: (u128, u64)) {
    self.held.retain_mut(|held| {
      let let_go = held.request.lands(changeset);
      if let Some(answer) = held.answer.take_if(|_| let_go) {
        answer.reply(None, Err(StoreError::NoLanding));
      }
      !let_go
    });
  }

  /// Opens a sliced landing; its number.
  fn begin(
    &mut self,
    store: &mut Store,
    header: Header,
    alive: ChannelReceiver<()>,
  ) -> Result<u64, StoreError> {
    store.open_landing(header)?;
    let number = self.next;
    self.next = self.next.wrapping_add(1);
    self.open = Some((number, alive));
    Ok(number)
  }

  /// Whether `landing` is the open one.
  fn check(&self, landing: u64) -> Result<(), StoreError> {
    match &self.open {
      Some((number, _)) if *number == landing => Ok(()),
      _ => Err(StoreError::NoLanding),
    }
  }

  /// `step`, letting the open landing go when it failed on it (a section's bytes out of order, a write refused), so a
  /// landing is committed whole or not at all.
  fn failed_lets_go<T>(
    &mut self,
    store: &mut Store,
    step: Result<T, StoreError>,
  ) -> Result<T, StoreError> {
    if let Err(error) = &step
      && !matches!(error, StoreError::NoLanding)
    {
      self.open = None;
      store.abandon_landing();
    }
    step
  }
}

/// `row`'s sections, each small (`<= PIECE_BYTES`) one read into memory and verified against its
/// closed section head's CRC-32C before being returned.
fn sections_of(store: &Store, row: &Changeset) -> Result<Vec<SectionAt>, StoreError> {
  let piece = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  store
    .sections(row)?
    .into_iter()
    .map(|section| {
      let inline = if section.len <= piece {
        let bytes = store.read(section.offset, section.len)?;
        section.verify_bytes(&bytes)?;
        Some(bytes)
      } else {
        None
      };
      Ok(SectionAt { section, inline })
    })
    .collect()
}

/// Records a fetch read's split wait into this shard thread's [`READ_WAITS`] and
/// [`TEXT_CACHE_SEEN`] accumulators when the owner supplied a [`Served`] stamp.
fn record_read_wait(served: Option<Served>, sent_ns: u64) {
  let Some(served) = served else {
    return;
  };
  let taken_ns = slates_machine::clock::monotonic_ns();
  READ_WAITS.with(|waits| {
    let mut sum = waits.get();
    sum.add(&served, (sent_ns, taken_ns));
    waits.set(sum);
  });
  TEXT_CACHE_SEEN.with(|seen| seen.set(served.texts));
}

impl StoreHandle {
  /// The id of the standing grant the store writes under: the `grant` every landing's header names (its `G` row).
  pub fn grant(&self) -> u64 {
    self.grant
  }

  /// Sends `request` without waiting (`try_send`, for landings where full = `Busy`) and waits for
  /// its answer over a pooled reply channel, as a task.
  async fn ask(&self, request: Request) -> Result<Reply, OwnerError> {
    self.ask_inner(request, false).await
  }

  /// Sends a read `request`, waiting asynchronously for a channel slot up to the owner's waiter bound instead of
  /// failing `Busy` mid-stream under bursty concurrent fetches; a fetch's read's wait is split into its parts and added
  /// to this thread's ([`take_read_waits`]).
  async fn ask_read(&self, request: Request) -> Result<Reply, OwnerError> {
    self.ask_inner(request, true).await
  }

  /// Sends `request` (waiting asynchronously for a channel slot when `wait_for_room` is true) and
  /// waits for its answer over a pooled reply channel, returning the drained channel to this shard
  /// thread's pool on completion and recording fetch read waits in [`take_read_waits`].
  async fn ask_inner(&self, request: Request, wait_for_room: bool) -> Result<Reply, OwnerError> {
    let timing = if matches!(
      request,
      Request::Texts { .. }
        | Request::Text { .. }
        | Request::TextsByTool { .. }
        | Request::Places { .. }
        | Request::PlacesFlat { .. }
        | Request::PlanSpans { .. }
        | Request::PlanPayloadSpan { .. }
        | Request::PlanTexts { .. }
        | Request::PlanRawTexts { .. }
    ) {
      Timing::Read
    } else {
      Timing::Quiet
    };
    let (sender, mut answers) = take_reply_channel()?;
    let sent_ns = slates_machine::clock::monotonic_ns();
    let asked = Asked {
      sent_ns,
      timing,
      answer: Some(ReplySlot::new(sender.clone())),
      request,
    };
    let sent = if wait_for_room {
      self.requests.send(asked).await
    } else {
      self.requests.try_send(asked)
    };
    match sent {
      Ok(()) => {}
      Err(SyncError::Full(_)) => return Err(OwnerError::Busy),
      Err(SyncError::Closed(_)) => return Err(OwnerError::Gone),
      Err(SyncError::NotOnShardThread(_)) => return Err(OwnerError::NotOnShard),
    }
    let envelope = match answers.recv().await {
      Ok(envelope) => envelope,
      Err(SyncError::NotOnShardThread(())) => return Err(OwnerError::NotOnShard),
      Err(_) => return Err(OwnerError::Gone),
    };
    let Some(outcome) = envelope.outcome else {
      return Err(OwnerError::Gone);
    };
    return_reply_channel(self.reply_pool_cap, (sender, answers));
    if timing == Timing::Read {
      record_read_wait(envelope.served, sent_ns);
    }
    match outcome {
      Ok(reply) => Ok(reply),
      Err(StoreError::Held) => Err(OwnerError::Busy),
      Err(error) => Err(OwnerError::Store(error)),
    }
  }

  /// Opens a sliced landing of `header` (whose section count names the sections to come); answered once its header is
  /// written. Its sections and parts follow through the [`SlicedLanding`]; nothing is visible until its commit.
  pub async fn begin(&self, header: Header) -> Result<SlicedLanding, OwnerError> {
    let (alive, watched) = sync::channel(1).map_err(|_| OwnerError::Busy)?;
    let Reply::Landing(number) = self
      .ask(Request::Begin {
        header,
        alive: watched,
      })
      .await?
    else {
      return Err(OwnerError::Gone);
    };
    Ok(SlicedLanding {
      handle: self.clone(),
      number,
      alive: Some(alive),
    })
  }

  /// Lands a changeset whose sections are `parts` (their bytes moved in): appended, committed with one flush, its rows
  /// applied; answered once it is durable.
  pub async fn land(&self, header: Header, parts: Vec<Part>) -> Result<Located, OwnerError> {
    self
      .land_stamped(header, parts)
      .await
      .map(|landed| landed.located)
  }

  /// [`StoreHandle::land`], with when the owner sent its answer ([`Landed::sent_ns`]): what an asker that went on
  /// meanwhile compares with when it began to wait (an import's pipelined segment landing, `slates-server`'s
  /// `vcs_store::hg_import`).
  pub async fn land_stamped(&self, header: Header, parts: Vec<Part>) -> Result<Landed, OwnerError> {
    self.land_with(header, parts, SyncPolicy::Sync).await
  }

  /// Lands a changeset without calling `sync_data` ([`Store::land_buffered`]): its sealed `SLCC`
  /// trailer is written and validated while rows stay fenced behind [`StoreHandle::sync`]
  /// (S4 / A-904).
  pub async fn land_buffered(
    &self,
    header: Header,
    parts: Vec<Part>,
  ) -> Result<Located, OwnerError> {
    self
      .land_buffered_stamped(header, parts)
      .await
      .map(|landed| landed.located)
  }

  /// [`StoreHandle::land_buffered`], stamped with when the owner sent its answer.
  pub async fn land_buffered_stamped(
    &self,
    header: Header,
    parts: Vec<Part>,
  ) -> Result<Landed, OwnerError> {
    self.land_with(header, parts, SyncPolicy::Buffered).await
  }

  /// Unified landing request for synchronous and buffered landings.
  async fn land_with(
    &self,
    header: Header,
    parts: Vec<Part>,
    sync: SyncPolicy,
  ) -> Result<Landed, OwnerError> {
    let Reply::Landed(landed) = self
      .ask(Request::Land {
        header,
        parts,
        sync,
      })
      .await?
    else {
      return Err(OwnerError::Gone);
    };
    if sync == SyncPolicy::Sync {
      landed_flush(&landed.located);
    }
    Ok(landed)
  }

  /// Executes one durable flush barrier (`Store::sync`) covering every buffered landing queued on
  /// the store, indexing their rows in exact log order and returning the new durable end offset
  /// (S4 / A-904).
  pub async fn sync(&self) -> Result<u64, OwnerError> {
    match self.ask(Request::Sync).await? {
      Reply::Count(end) => Ok(end),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Non-vacuity counter of buffered landings synced through the store's sync barrier so far
  /// ([`Store::buffered_landings_synced`], S4 / A-904).
  pub async fn buffered_landings_synced(&self) -> Result<u64, OwnerError> {
    match self.ask_read(Request::BufferedSynced).await? {
      Reply::Count(count) => Ok(count),
      _ => Err(OwnerError::Gone),
    }
  }

  /// The landed content `identity` (of `len` bytes) from `offset`, as far as one piece reaches ([`Store::piece`]).
  pub async fn piece(
    &self,
    identity: Identity,
    len: u64,
    offset: u64,
  ) -> Result<Option<Vec<u8>>, OwnerError> {
    match self
      .ask_read(Request::Piece {
        identity,
        len,
        offset,
      })
      .await?
    {
      Reply::MaybeBytes(bytes) => Ok(bytes),
      _ => Err(OwnerError::Gone),
    }
  }

  /// The sections of the landed changeset `row`, in order, each small one with its bytes ([`SectionAt`]): what a
  /// replay reads a changeset back by.
  pub async fn sections(&self, row: Changeset) -> Result<Vec<SectionAt>, OwnerError> {
    match self.ask_read(Request::Sections { row }).await? {
      Reply::Sections(sections) => Ok(sections),
      _ => Err(OwnerError::Gone),
    }
  }

  /// At most [`PIECE_BYTES`] of a section from `offset` (its place, as [`SectionAt`] gives it), as far as `len` reaches:
  /// a long section read back a piece at a time.
  pub async fn read(&self, offset: u64, len: u64) -> Result<Vec<u8>, OwnerError> {
    match self.ask_read(Request::Read { offset, len }).await? {
      Reply::Bytes(bytes) => Ok(bytes),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Reads an entire [`SectionAt`] (verifying inline bytes against `section.crc` when present, or
  /// streaming via `read_piece` and verifying accumulated CRC-32C against `section.crc`), refusing
  /// [`LogError::Corrupt`] on any byte mismatch. Callers needing per-piece `Busy` retry pass a
  /// retrying `read_piece` closure so no caller duplicates the reserve/CRC/length loop.
  pub async fn read_section_with<Fut>(
    at: SectionAt,
    mut read_piece: impl FnMut(u64, u64) -> Fut,
  ) -> Result<Vec<u8>, OwnerError>
  where
    Fut: core::future::Future<Output = Result<Vec<u8>, OwnerError>>,
  {
    if let Some(bytes) = at.inline {
      at.section
        .verify_bytes(&bytes)
        .map_err(|error| OwnerError::Store(StoreError::Log(error)))?;
      return Ok(bytes);
    }
    let mut reader = crate::store::SectionReader::new(at.section).map_err(OwnerError::Store)?;
    while let Some((offset, rest)) = reader.next_span().map_err(OwnerError::Store)? {
      let piece = read_piece(offset, rest).await?;
      reader.push_piece(&piece, rest).map_err(OwnerError::Store)?;
    }
    reader.finish().map_err(OwnerError::Store)
  }

  /// Reads an entire [`SectionAt`] (verifying inline bytes against `section.crc` when present, or
  /// streaming via [`StoreHandle::read`] and verifying accumulated CRC-32C against `section.crc`),
  /// refusing [`LogError::Corrupt`] on any byte mismatch.
  pub async fn read_section(&self, at: SectionAt) -> Result<Vec<u8>, OwnerError> {
    Self::read_section_with(at, |offset, rest| self.read(offset, rest)).await
  }

  /// The texts `identities` of `repository`, each made whole from its chain on the owner, in order, in one request
  /// (goal 93: a clone after P5 made each let-go changelog and manifest text by a request of its own, a piece a request,
  /// over 100,000 trips to the owner for hg's 57k history; main's interop bench, its clone about 1.7 times its load's
  /// slowing past stock's): [`MadeTexts::Past`] where they hold more than `most` bytes together, none made past it;
  /// [`MadeTexts::Missing`] where one is no text a landed changeset kept.
  pub async fn texts(
    &self,
    repository: u128,
    identities: Vec<Identity>,
    most: u64,
  ) -> Result<MadeTexts, OwnerError> {
    match self
      .ask_read(Request::Texts {
        repository,
        identities,
        most,
      })
      .await?
    {
      Reply::MadeTexts(made) => Ok(made),
      _ => Err(OwnerError::Gone),
    }
  }

  /// The text `identity` of `repository` from `offset`, as far as one piece reaches, made from its chain on the owner
  /// (A-645's derived per-path read form, [`Store::text_at`]): empty at its end, none past it or for a text no landed
  /// changeset kept.
  pub async fn text(
    &self,
    repository: u128,
    identity: Identity,
    offset: u64,
  ) -> Result<Option<Vec<u8>>, OwnerError> {
    let piece = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
    self.text_slice(repository, identity, (offset, piece)).await
  }

  /// At most `most` bytes of the text `identity` of `repository` from `offset`, made from its chain on the owner
  /// ([`Store::text_slice`]): a fetch's text past its step's copy budget copied in slices of that budget, one a request
  /// (goal 93, main's ruling of 2026-11-25). Empty at its end, none past it or for a text no landed changeset kept.
  pub async fn text_slice(
    &self,
    repository: u128,
    identity: Identity,
    (offset, most): (u64, u64),
  ) -> Result<Option<Vec<u8>>, OwnerError> {
    self
      .text_slice_into(repository, identity, (offset, most), Vec::new())
      .await
  }

  /// [`StoreHandle::text_slice`], its bytes appended to `into` and `into` answered: a text read in slices is assembled
  /// in the asker's one buffer (goal 93, main's churn ruling of 2026-11-25). None as `text_slice` answers none, `into`
  /// given up.
  pub async fn text_slice_into(
    &self,
    repository: u128,
    identity: Identity,
    (offset, most): (u64, u64),
    into: Vec<u8>,
  ) -> Result<Option<Vec<u8>>, OwnerError> {
    match self
      .ask_read(Request::Text {
        repository,
        identity,
        offset,
        most,
        into,
      })
      .await?
    {
      Reply::MaybeBytes(bytes) => Ok(bytes),
      _ => Err(OwnerError::Gone),
    }
  }

  /// How the text `identity` of `repository` is made ([`Store::text_row`]): its changeset, length, base and place, so a
  /// clone sends an edit as it lies (read with [`StoreHandle::piece`]).
  pub async fn text_row(
    &self,
    repository: u128,
    identity: Identity,
  ) -> Result<Option<TextRow>, OwnerError> {
    match self
      .ask_read(Request::TextRow {
        repository,
        identity,
      })
      .await?
    {
      Reply::TextRow(row) => Ok(row),
      _ => Err(OwnerError::Gone),
    }
  }

  /// For each log of `logs` (a path and the versions its tool names, Mercurial's nodes), each version in `repository`
  /// as it landed ([`Store::texts_by_tools`]), in order, none for one no landed changeset named. One batch for many
  /// logs, so a stream asks by its room, never once a log (r20 on hg-src: about 12,000 asks, the serving shard idle half
  /// the stream); bounded by what the asker's room holds.
  pub async fn texts_by_tool(
    &self,
    repository: u128,
    logs: Vec<(Vec<u8>, Vec<Vec<u8>>)>,
  ) -> Result<Vec<Vec<Option<(Identity, TextRow)>>>, OwnerError> {
    match self
      .ask_read(Request::TextsByTool { repository, logs })
      .await?
    {
      Reply::TextsByTool(rows) => Ok(rows),
      _ => Err(OwnerError::Gone),
    }
  }

  /// The bytes at each of `places` ([`Store::place_bytes`]), in order: a stream's chunks, read in place.
  pub async fn places(&self, places: Vec<Place>) -> Result<Vec<Vec<u8>>, OwnerError> {
    match self.ask_read(Request::Places { places }).await? {
      Reply::Places(chunks) => Ok(chunks),
      _ => Err(OwnerError::Gone),
    }
  }

  /// The bytes at each of `places` packed into one contiguous [`FlatChunks`] buffer
  /// ([`Store::places_bytes_flat`]), validating `sum(place.len) <= max_bytes.min(u32::MAX)` before
  /// allocating.
  pub async fn places_flat(
    &self,
    places: Vec<Place>,
    max_bytes: u64,
  ) -> Result<FlatChunks, OwnerError> {
    match self
      .ask_read(Request::PlacesFlat { places, max_bytes })
      .await?
    {
      Reply::PlacesFlat(chunks) => Ok(chunks),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Resolves `places` into a self-contained [`VerifiedReadPlan`] on the store owner without
  /// reading or hashing payload bytes (`Store::plan_verified_spans`), so callers can execute
  /// coalesced `pread`s and keyed BLAKE3 verification in parallel across `BulkPool` helpers
  /// (Wave-13 Card 1). Passing `max_extent_bytes == 0` selects the store's derived extent size.
  pub async fn plan_verified_spans(
    &self,
    places: Vec<Place>,
    max_bytes: u64,
    max_extent_bytes: usize,
  ) -> Result<VerifiedReadPlan, OwnerError> {
    match self
      .ask_read(Request::PlanSpans {
        places,
        max_bytes,
        max_extent_bytes,
      })
      .await?
    {
      Reply::ReadPlan(plan) => Ok(plan),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Resolves one `(identity, expected_len, offset..offset + len)` payload span into an optional
  /// [`VerifiedReadPlan`] with exact [`StoreHandle::piece`] missing/length-mismatch semantics
  /// (`Ok(None)` when absent, wrong length, or `offset >= expected_len`).
  pub async fn plan_payload_span(
    &self,
    identity: Identity,
    expected_len: u64,
    (offset, len): (u64, u64),
    max_extent_bytes: usize,
  ) -> Result<Option<VerifiedReadPlan>, OwnerError> {
    match self
      .ask_read(Request::PlanPayloadSpan {
        identity,
        expected_len,
        offset,
        len,
        max_extent_bytes,
      })
      .await?
    {
      Reply::MaybeReadPlan(plan) => Ok(plan),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Plans a batch of text reads in `repository` on the store owner ([`Store::plan_texts`]),
  /// returning a parallel [`VerifiedReadPlan`] for base-free [`crate::texts::Form::Raw`] rows plus
  /// explicit fallback (deltified / non-`Raw`) and missing ID lists (Wave 13.2 `W13.2-C1`,
  /// unblocking `W13.2-D2`).
  ///
  /// **Caller authentication contract (`never-trade-functionality`):** [`TextReadPlan::fast`]
  /// verifies the underlying section's keyed `B`-row / section integrity, NOT individual text-level
  /// plain BLAKE3 identities. Callers MUST verify `*blake3::hash(span).as_bytes() == entry.identity`
  /// for every extracted span (matching [`Store::text_whole`]).
  pub async fn plan_texts(
    &self,
    repository: u128,
    identities: Vec<Identity>,
  ) -> Result<TextReadPlan, OwnerError> {
    match self
      .ask_read(Request::PlanTexts {
        repository,
        identities,
      })
      .await?
    {
      Reply::TextReadPlan(plan) => Ok(plan),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Plans exact-offset on-disk `Form::Raw` whole-text reads in `repository` on the store owner
  /// ([`Store::plan_raw_texts`]), cloning an [`crate::verify::ImmutableLogReader`] ONLY when
  /// `need_reader == true` and at least one raw span is emitted (`W13.2-D3a`, `A-998`).
  ///
  /// **Caller authentication contract (`never-trade-functionality`):** Callers executing
  /// [`RawTextPlan::spans`] MUST verify `*blake3::hash(slice).as_bytes() == span.expected_id`
  /// (exact parity with [`Store::text_whole`]).
  pub async fn plan_raw_texts(
    &self,
    repository: u128,
    identities: Vec<Identity>,
    need_reader: bool,
  ) -> Result<RawTextPlan, OwnerError> {
    match self
      .ask_read(Request::PlanRawTexts {
        repository,
        identities,
        need_reader,
      })
      .await?
    {
      Reply::RawTextPlan(plan) => Ok(plan),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Non-vacuity counter of flat chunk batches served through [`Store::places_bytes_flat`] so far
  /// ([`Store::flat_chunk_batches`]).
  pub async fn flat_chunk_batches(&self) -> Result<u64, OwnerError> {
    match self.ask_read(Request::FlatChunkBatches).await? {
      Reply::Count(count) => Ok(count),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Non-blocking submission of a [`Store::places_bytes_flat`] read for 1-deep double-buffered
  /// prefetch: returns `Some(PendingPlacesFlat)` when queued cleanly, or `None` if the owner
  /// channel is full, closed, or off-shard (never stalling or failing a caller). Dropping the
  /// returned [`PendingPlacesFlat`] before [`PendingPlacesFlat::finish`] cancels cleanly without
  /// poisoning `REPLY_POOL` or leaking cells.
  pub fn try_begin_places_flat(
    &self,
    places: Vec<Place>,
    max_bytes: u64,
  ) -> Option<PendingPlacesFlat> {
    let (sender, answers) = take_reply_channel().ok()?;
    let sent_ns = slates_machine::clock::monotonic_ns();
    let asked = Asked {
      sent_ns,
      timing: Timing::Read,
      answer: Some(ReplySlot::new(sender.clone())),
      request: Request::PlacesFlat { places, max_bytes },
    };
    if self.requests.try_send(asked).is_err() {
      // Dropping `asked` lets `ReplySlot::drop` push a `Gone` sentinel into `answers`; abandon
      // `(sender, answers)` without returning to `REPLY_POOL` (matching `ask_inner`).
      return None;
    }
    Some(PendingPlacesFlat {
      sender,
      answers,
      sent_ns,
      reply_pool_cap: self.reply_pool_cap,
    })
  }

  /// A path's history in `repository` from sequence `from` on, at most `limit` ([`Store::path_texts`]).
  pub async fn path_texts(
    &self,
    repository: u128,
    path: Vec<u8>,
    from: u64,
    limit: usize,
  ) -> Result<Vec<(u64, Identity)>, OwnerError> {
    match self
      .ask_read(Request::PathTexts {
        repository,
        path,
        from,
        limit,
      })
      .await?
    {
      Reply::PathTexts(rows) => Ok(rows),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Forgets repository `repository`'s changeset `sequence`, one no register named ([`Store::forget`]): the rows forgotten
  /// or moved, none where no such changeset landed. A whole landing of it asked before never lands after this is
  /// answered: one still waiting is let go unwritten, its asker, if any, told [`StoreError::NoLanding`]. Answered, as a
  /// landing is, only once an open [`SlicedLanding`] ends: whoever holds one commits it or lets it go before waiting here.
  pub async fn forget(&self, repository: u128, sequence: u64) -> Result<u64, OwnerError> {
    match self
      .ask(Request::Forget {
        repository,
        sequence,
      })
      .await?
    {
      Reply::Count(count) => Ok(count),
      _ => Err(OwnerError::Gone),
    }
  }

  /// The repository's landed changesets from `from` on, at most `limit` ([`Store::changesets`]).
  pub async fn changesets(
    &self,
    repository: u128,
    from: u64,
    limit: usize,
  ) -> Result<Vec<Changeset>, OwnerError> {
    match self
      .ask_read(Request::Changesets {
        repository,
        from,
        limit,
      })
      .await?
    {
      Reply::Changesets(rows) => Ok(rows),
      _ => Err(OwnerError::Gone),
    }
  }
}

/// In-flight flat chunk read submitted to the store owner ([`StoreHandle::try_begin_places_flat`])
/// so a shard can overlap disk/coalesced-span reads with current-batch emission and TCP writes
/// without `Box::pin`, `Arc`, locks, or spawned tasks. Dropping this handle before
/// [`PendingPlacesFlat::finish`] abandons its pooled reply channel cleanly without poisoning
/// `REPLY_POOL` or leaking cells.
pub struct PendingPlacesFlat {
  sender: Sender<ReplyEnvelope>,
  answers: ChannelReceiver<ReplyEnvelope>,
  sent_ns: u64,
  reply_pool_cap: usize,
}

impl PendingPlacesFlat {
  /// Awaits the owner's reply, returns the drained channel to `REPLY_POOL`, tallies fetch read
  /// waits into [`take_read_waits`], and yields the [`FlatChunks`] batch.
  pub async fn finish(mut self) -> Result<FlatChunks, OwnerError> {
    let envelope = match self.answers.recv().await {
      Ok(envelope) => envelope,
      Err(SyncError::NotOnShardThread(())) => return Err(OwnerError::NotOnShard),
      Err(_) => return Err(OwnerError::Gone),
    };
    let Some(outcome) = envelope.outcome else {
      return Err(OwnerError::Gone);
    };
    return_reply_channel(self.reply_pool_cap, (self.sender, self.answers));
    record_read_wait(envelope.served, self.sent_ns);
    match outcome {
      Ok(Reply::PlacesFlat(chunks)) => Ok(chunks),
      Ok(_) => Err(OwnerError::Gone),
      Err(StoreError::Held) => Err(OwnerError::Busy),
      Err(error) => Err(OwnerError::Store(error)),
    }
  }
}

/// A landing open on the owner, its steps sent one bounded part at a time (the module's "A sliced landing"). Let go
/// uncommitted, it is abandoned: nothing of it is ever visible.
#[derive(Debug)]
pub struct SlicedLanding {
  handle: StoreHandle,
  number: u64,
  /// The liveness sender the owner watches; taken at the commit, so only an uncommitted landing's drop wakes the owner.
  alive: Option<Sender<()>>,
}

impl SlicedLanding {
  /// Begins the next section, `len` bytes of `kind`.
  pub async fn section(&mut self, kind: SectionKind, len: u64) -> Result<(), OwnerError> {
    let request = Request::Section {
      landing: self.number,
      kind,
      len,
    };
    match self.handle.ask(request).await? {
      Reply::Unit => Ok(()),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Begins the next predigestable section (`Payload`, `Record` or `Names`) and returns a sealed
  /// [`PreDigestContext`] authorizing off-owner parallel slab pre-digesting (Wave 13.2
  /// `W13.2-C1`, `W13.2-C2`). Refuses [`SectionKind::Texts`] and [`SectionKind::Work`] with a typed
  /// [`OwnerError::Store`] refusal.
  pub async fn section_predigest(
    &mut self,
    kind: SectionKind,
    len: u64,
  ) -> Result<PreDigestContext, OwnerError> {
    let request = Request::SectionPreDigest {
      landing: self.number,
      kind,
      len,
    };
    match self.handle.ask(request).await? {
      Reply::PreDigestContext(context) => Ok(context),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Writes the next `bytes` of the open section, at most one piece ([`PIECE_BYTES`]: the read's unit, so a landing in
  /// flight holds no more than a piece a request); moved in, and answered with the same buffer emptied once written, for
  /// the caller to fill with the next part (P7's finding (2): a fresh buffer a part was one of an import's copies of its
  /// every text, churn the system allocator keeps). Refused, the buffer is let go.
  pub async fn part(&mut self, bytes: Vec<u8>) -> Result<Vec<u8>, OwnerError> {
    let request = Request::Part {
      landing: self.number,
      bytes,
    };
    match self.handle.ask(request).await? {
      Reply::Bytes(buffer) => Ok(buffer),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Writes one sealed off-owner [`PreDigestedSlab`] (at most [`predigest_slab_cap`] bytes) into
  /// the open predigestable section and returns the emptied slab buffer for reuse. Refused, the landing is
  /// abandoned and the buffer is dropped.
  pub async fn part_predigested(&mut self, slab: PreDigestedSlab) -> Result<Vec<u8>, OwnerError> {
    let request = Request::PartPreDigested {
      landing: self.number,
      slab,
    };
    match self.handle.ask(request).await? {
      Reply::Bytes(buffer) => Ok(buffer),
      _ => Err(OwnerError::Gone),
    }
  }

  /// Commits the landing (one flush) and applies its rows; answered once it is durable.
  pub async fn commit(self) -> Result<Located, OwnerError> {
    self.commit_with(SyncPolicy::Sync).await
  }

  /// Commits the landing's sealed `SLCC` trailer without calling `sync_data`, queuing its rows
  /// until [`StoreHandle::sync`] completes (S4 / A-904).
  pub async fn commit_buffered(self) -> Result<Located, OwnerError> {
    self.commit_with(SyncPolicy::Buffered).await
  }

  /// Unified commit implementation for [`SlicedLanding::commit`] and
  /// [`SlicedLanding::commit_buffered`].
  async fn commit_with(mut self, sync: SyncPolicy) -> Result<Located, OwnerError> {
    let request = Request::Commit {
      landing: self.number,
      sync,
    };
    let committed = self.handle.ask(request).await;
    // Committed or refused, the owner let the record go: the drop has nothing to wake it for.
    self.alive = None;
    let Reply::Located(located) = committed? else {
      return Err(OwnerError::Gone);
    };
    if sync == SyncPolicy::Sync {
      landed_flush(&located);
    }
    Ok(located)
  }
}

impl Drop for SlicedLanding {
  fn drop(&mut self) {
    if let Some(alive) = self.alive.take() {
      drop(alive);
      // Wakes the owner to see the landing let go. Refused only when its queue is full, and then it has requests to
      // serve, and looks at the landing before each.
      let _ = self
        .handle
        .requests
        .try_send(Asked::untimed(Request::Dropped));
    }
  }
}

/// What a [`StoreHandle::texts`] request made: every text asked, whole, in order; or why not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MadeTexts {
  /// Each text, in the order asked.
  Made(Vec<Vec<u8>>),
  /// The texts hold more than the bytes allowed: none made past them.
  Past,
  /// A text no landed changeset kept.
  Missing,
}

/// Makes `identities` of `repository` whole, in order, within `most` bytes together ([`StoreHandle::texts`]).
fn texts_made(
  (store, staging, cache): (&mut Store, &Staging, &mut TextCache),
  repository: u128,
  (identities, most): (&[Identity], u64),
) -> Result<MadeTexts, StoreError> {
  let mut made = Vec::new();
  if made.try_reserve_exact(identities.len()).is_err() {
    return Ok(MadeTexts::Past);
  }
  let mut total = 0u64;
  for identity in identities {
    let Some(text) = store.text_whole(staging, repository, identity, cache)? else {
      return Ok(MadeTexts::Missing);
    };
    total = total.saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
    if total > most {
      return Ok(MadeTexts::Past);
    }
    made.push(text.to_vec());
  }
  Ok(MadeTexts::Made(made))
}

#[cfg(test)]
mod tests;
