//! git's upload-pack behind the HTTP edge (A-625 part 3; §4.17.2 "A fetch" and "Transports" item 1; A-640 part 2's
//! `slates_git::upload`): `GET <repo>/info/refs?service=git-upload-pack` answered with the advertisement, and a `POST
//! <repo>/git-upload-pack` answered as `git upload-pack --stateless-rpc` answers one, its request held whole once its
//! body has ended (upload-pack reads a command request whole, `Asked::Request`), bounded by what the repository's
//! shard admits when the request begins ([`StoreLender::room`], A-713, A-948: a partial-clone promisor fetch's `want`
//! list grows past one 256 KiB edge region at ~5,200 blobs, so both `request_room` and the HTTP edge's `gunzip`
//! admission use the shard's derived ceiling while `GET` advertisements keep the edge's room), and charged live against
//! the shard's `ShardBudget` across concurrent seats ([`StoreLender::charge_request`], [`StoreLender::release_request`]). Its answer is admitted
//! what the repository's shard admits it, never one region
//! (A-855: its walk's tables grow with the repository); one refused past that room before its pack begins is held and
//! made again once the shard gives more (`Upload::wait_for_room`), never cut. A fetch fits it whatever the repository's
//! size (A-745, §4.17.1 "A fetch's answer"): it
//! is answered in turns (`slates_git::upload::serve_in_turns`), its pack's objects chosen a unit at a time within the
//! shard's step quantum as the answer is written (`Answer::write_within`, the pack source's `turn`), its sets kept as
//! runs or bits and its pack framed in packets sized from the room.
//!
//! **git's keepalive & reply framing** (A-722, W13.2-A1). `GET /info/refs?service=git-upload-pack`
//! and bounded `Content-Length` / bodyless `POST /git-upload-pack` requests defer HTTP status until
//! `body_end` (`StatusMode::Streamed`, `allow_fixed_reply == true`): when the exact wire reply
//! length is known (`fixed_reply_len() == Some(_)`, e.g. `DirectPack`, cached packs, or complete
//! metadata answers), the edge emits `Content-Length` and suppresses `0005\1` keepalive packets so
//! the declared length is never overflowed; open-ended streamed fetches (`fixed_reply_len() ==
//! None`) fall back to chunked framing with keepalives enabled. `Transfer-Encoding: chunked`
//! `POST /git-upload-pack` requests preserve A-722's `StatusMode::AtHead` (`allow_fixed_reply ==
//! false`): the `200 OK` head is written at once, `fixed_len` remains `None`, and once an answer
//! has been silent for `DaemonConfig::git_keepalive_ns` (git's five seconds), the step writes git's
//! keepalive where the answer may carry one (`Answer::write_keepalive`: inside a banded pack's
//! section, as git's `create_pack_file` writes `0005\1` while `pack-objects` is silent). On
//! mid-pack failure, chunked `AtHead` requests flowing through `Answer::write_within` deliver
//! band-3 `ABORT` packets intact, whereas `DirectPackParallel` aborts the TCP stream cleanly on
//! mid-pack corruption because parallel extents can cross pkt-line boundaries.
//!
//! **The store, lent a step at a time.** A repository's store is lent afresh for each step of an answer ([`StoreLender`];
//! A-640 part 2: "It is lent afresh for each step of an answer, so a shard's state is never held across a wait"), and the
//! answer is written a slice at a time, one whole pkt-line's room a step (`slates_git::pktline::MAX_LEN`, the format's
//! own limit, so a band-1 packet goes out whole), each step one reply run of the edge, which yields between runs: a clone
//! of any size passes in bounded memory and never holds its shard. A request upload-pack refuses is answered too, in
//! git's words (`ERR`, or band 3 under `sideband-all`), so the reply is `200` with those words, as `http-backend`'s is.
//!
//! **What each step is lent** (A-682). The step that answers the request, the advertisement or a command, is lent the
//! refs its asker may read and the branch `HEAD` names, read when it runs ([`StoreLender::lend`]); every later step only
//! writes the answer, handing the store to the pack's source, which names what it sends by position, so it is lent the
//! objects alone ([`StoreLender::lend_objects`]) and costs its room and one packet whatever the repository's refs. The
//! daemon's lender is the owner shard's map of stores (`crate::vcs_store::upload::ShardStores`, A-662's map, with A-639's
//! stream as the pack's source); a repository whose store it does not hold is `503`.

use slates_db::catalog::{Principal, RepositoryId};
use slates_git::Admission;
use slates_git::http::{Service, Version};
use slates_git::pktline::MAX_LEN;
use slates_git::upload::{self, Answer, Asked, PackSource, Served, Written};
use slates_http::reply::Status;

use super::{GitServices, ServiceRefused, Start};
use crate::vcs_http::{ClientGone, Exchange, Failed};

/// Where repositories' stores are lent to upload-pack, afresh for each step of an answer (the module doc).
/// Counter: a git fetch over HTTP answered refused (a pack the store could not finish, a request refused), its typed
/// refusal named in the log. Format: a counter name.
pub(crate) const UPLOAD_REFUSED: &str = "vcs_http.git.upload_refused";

/// Counter: a git fetch over HTTP whose negotiation ran past its room before its pack began, answered again within the
/// wider room its repository's shard gave it later (A-855: a refusal costs time, never an answer). Format: a counter
/// name.
pub(crate) const ANSWERED_AGAIN: &str = "vcs_http.git.answered_again";

/// Counter: a fetch's answer made again once the let-go window a read of it met was brought back (A-864's readers;
/// main 01a20182's r52). Format: a counter name.
pub(crate) const READ_THROUGH_AGAIN: &str = "vcs_http.git.read_through_again";

/// Counter: an upload-pack request buffer growth over HTTP or SSH refused by the shard's live
/// `ShardBudget` (A-948). Format: a counter name.
pub(crate) const UPLOAD_REQUEST_BUDGET_REFUSED: &str = "vcs_http.git.upload_request_budget_refused";

/// Counter: Git `DirectPack` replies whose exact wire `Content-Length` was derived via
/// `Answer::direct_pack_reply_len` (W13.2-A1 non-vacuity). Format: a counter name.
pub(crate) const DIRECT_PACK_CONTENT_LENGTH_HITS: &str =
  "vcs_http.git.direct_pack_content_length_hits";

/// Counter: non-owner Git fetches that received `RemoteReply::FixedLen(Some(_))` from the owner
/// shard inside `body_end` before streaming chunks (W13.2-A1 non-vacuity). Format: a counter name.
pub(crate) const DIRECT_PACK_REMOTE_FIXED_LEN_HITS: &str =
  "vcs_http.git.direct_pack_remote_fixed_len_hits";

/// Records one exact `DirectPack` `Content-Length` derivation in the shard counter.
fn record_direct_pack_content_length_hit() {
  let _ = crate::state::with_state_counted(|state| state.count(DIRECT_PACK_CONTENT_LENGTH_HITS, 1));
}

/// Records one non-owner `RemoteReply::FixedLen(Some(_))` handshake in the shard counter.
fn record_direct_pack_remote_fixed_len_hit() {
  let _ =
    crate::state::with_state_counted(|state| state.count(DIRECT_PACK_REMOTE_FIXED_LEN_HITS, 1));
}

/// One pre-framed wire slab emitted by the parallel verified `DirectPack` streamer.
///
/// Field drop order is load-bearing: `bytes` releases its heap buffer strictly before `_budget`
/// returns its `ShardBudget` reservation to the owning shard.
pub(crate) struct DirectPackSlabStep {
  /// Framed wire bytes for this turn, ready for `EdgeCache` capture and socket emission.
  pub(crate) bytes: Vec<u8>,
  /// Whether more framed wire slabs remain after this turn.
  pub(crate) more: bool,
  /// Live `ShardBudget` reservation held across `emit(&step.bytes)` until `step` drops.
  pub(crate) _budget: Option<crate::vcs_store::parallel_read::ShardBudgetGuard>,
}

/// Typed terminal refusal returned by the parallel verified `DirectPack` streamer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectPackSlabError {
  /// Store block cryptographic verification or metadata check failed.
  Corrupt,
  /// Store owner timed out or pack payload span was unavailable.
  Unavailable,
}

impl DirectPackSlabError {
  /// HTTP status emitted if failure occurs before response headers commit (and logged on abort).
  fn status(self) -> Status {
    match self {
      Self::Corrupt => Status::INTERNAL_SERVER_ERROR,
      Self::Unavailable => Status::SERVICE_UNAVAILABLE,
    }
  }
}

/// Why charging an in-flight upload-pack request buffer against the shard's live budget was
/// refused (A-948).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestChargeRefused {
  /// The shard's live [`slates_mem::budget::ShardBudget`] had no room for the buffer growth.
  BudgetExceeded,
  /// The shard's state was not lent on the calling thread.
  StateUnlent,
}

/// How long a fetch held past its room waits for its repository's shard to give it more (A-855): the daemon's
/// observation budget, the longest it waits on any party before judging it, git's keepalive written meanwhile; past it
/// the refusal is answered as it was before.
const ROOM_PATIENCE_NS: u64 = crate::daemon::OBSERVE_BUDGET_NS;

pub(crate) trait StoreLender {
  /// Where a fetch's pack comes from (A-639's fragments, through A-653's source over the store's stream).
  type Packs: PackSource;

  /// Whether the store of repository `id` is held here.
  fn holds(&self, id: RepositoryId) -> bool;

  /// What the shard the stores live on could admit now (A-713), as a push is admitted (A-704):
  /// `GET` advertisements are admitted the edge's request room or this where it is less (A-745),
  /// while authenticated `POST /git-upload-pack` requests and answers are admitted up to this
  /// shard room and charged live via [`StoreLender::charge_request`] (A-855, A-948). None when
  /// the shard's state is not lent.
  fn room(&mut self, repository: RepositoryId) -> Option<u64>;

  /// Charges `bytes` of an in-flight upload-pack request buffer against the shard's live budget
  /// (A-948) so concurrent HTTP and SSH seats share one live ceiling instead of each holding up
  /// to the initial [`StoreLender::room`] snapshot.
  fn charge_request(&mut self, bytes: u64) -> Result<(), RequestChargeRefused> {
    let _ = bytes;
    Ok(())
  }

  /// Releases `bytes` previously charged via [`StoreLender::charge_request`] back to the shard's
  /// live budget when the request buffer is cleared or dropped (A-948).
  fn release_request(&mut self, bytes: u64) {
    let _ = bytes;
  }

  /// Runs `step` over the store of the repository `asked` names as upload-pack answers a request of the principal it
  /// names, with the pack source: the refs that principal may read, in name order and each once, and the branch `HEAD`
  /// names, read as the step runs; none when the store is not held here.
  fn lend<R>(
    &mut self,
    asked: (RepositoryId, &Principal),
    step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R>;

  /// Runs `step` over repository `id`'s store for an answer's next bytes, with the pack source: its objects alone, no ref
  /// read (the refs and `HEAD` lent empty), since such a step hands the store to the pack's source alone (the module
  /// doc); none when the store is not held here.
  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R>;

  /// A request's hold on the generation of a repository its answer began on (A-745, §4.17.1 "A fetch's answer" rule 4):
  /// what every step of that answer is lent, whatever lands, is re-based or rebuilt meanwhile; given back by its drop.
  type Hold;

  /// Holds repository `id` as it stands now for a request of `reader`, with the refs that principal may read and the
  /// branch `HEAD` names as they stand (as [`StoreLender::lend`] reads them); none when the store is not held here.
  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<Self::Hold>;

  /// Runs `step` over the generation `hold` holds, with the pack source; none when it can no longer be lent.
  fn lend_held<R>(
    &mut self,
    hold: &Self::Hold,
    step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R>;

  /// Runs `step` over the generation `hold` holds for pack-streaming turns that need objects alone
  /// (no ref slice allocation). Defaults to [`Self::lend_held`].
  fn lend_held_objects<R>(
    &mut self,
    hold: &Self::Hold,
    step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R> {
    self.lend_held(hold, step)
  }

  /// The answer made over `hold` wrote `bytes` more (A-724 piece 3d): what its fetch is learned to use once it ends. A
  /// lender that learns nothing does nothing.
  fn wrote(&mut self, _hold: &Self::Hold, _bytes: u64) {}

  /// A fetch's answer taught the shard's link price `(ns, bytes)` either past its first waited
  /// socket write or from the wall-clock excess upper bound strictly past `SO_SNDBUF_CEILING`
  /// when delivery proved strictly faster than `Exchange::cold` (A-859 part A / W12-D,
  /// `crate::vcs_store::upload::Pacing`). A lender that learns nothing does nothing.
  fn paced(&mut self, _taught: (u64, u64)) {}

  /// Delivers coalesced link-price observations `(ns, bytes)` learned on a non-owner shard
  /// (`CachedReply::Remote` or `CachedReply::Pack`) to `owner_shard`'s `LinkPrice` (A-859 /
  /// W12-D). Returns `false` if the target shard's control channel is transiently full so the
  /// caller retains the batch for retry.
  fn paced_remote(&mut self, _owner_shard: u16, _taught: (u64, u64)) -> bool {
    true
  }

  /// The shard's cold exchange (`Exchange::cold(rates)`) used by [`pace_git_write`] to gate
  /// unblocked wall-clock link-price learning; `None` for non-shard test lenders.
  fn cold_exchange(&self) -> Option<slates_git::store::learn::Exchange> {
    None
  }

  /// Where an answer's `pack` reads next and the let-go window its last turn stopped at (A-864 piece 2): none by
  /// default, for a source that reads no let-go window.
  fn pack_reads(_pack: &<Self::Packs as PackSource>::Pack) -> PackReads {
    PackReads::default()
  }

  /// Whether an answer's `pack` stopped at a let-go window not yet taken by [`Self::pack_reads`].
  fn pack_waiting(_pack: &<Self::Packs as PackSource>::Pack) -> bool {
    false
  }

  /// Exact raw packfile byte length when `pack` is at offset 0 of a verbatim `DirectPack` stream
  /// (Path A); `None` for all other streams so non-direct fetches keep chunked/streamed framing.
  fn direct_pack_len(_pack: &<Self::Packs as PackSource>::Pack) -> Option<u64> {
    None
  }

  /// Captures any landed-pack clone seed recorded by `packs` during `PackSource::begin`
  /// so the caller can prepare a parallel verified partial-pack stream (`PartialPackParallel`).
  fn take_partial_pack_seed(
    _packs: &mut Self::Packs,
  ) -> Option<crate::vcs_store::upload::PartialPackSeed> {
    None
  }

  /// Plans and verifies the first wave of a parallel partial-pack stream from `seed`, returning
  /// `Ok(Some(output_pack_len))` once Wave 1 is verified and ready (`Content-Length` latchable),
  /// `Ok(None)` to fall back seamlessly to serial `Answer::write_within`, or
  /// `Err(DirectPackSlabError)` on a corrupt pack block / CRC32 mismatch.
  async fn prepare_partial_pack(
    &mut self,
    _repository: RepositoryId,
    _hold: Option<&Self::Hold>,
    _made: &Answer<<Self::Packs as PackSource>::Pack>,
    _seed: crate::vcs_store::upload::PartialPackSeed,
    _prefetch: &mut crate::vcs_store::upload::PackPrefetch,
  ) -> Result<Option<u64>, DirectPackSlabError> {
    Ok(None)
  }

  /// Attempts to produce the next pre-framed wire slab for a `DirectPack` stream via parallel
  /// verified extent reads (`StoreHandle::plan_payload_span` + `BulkPool`
  /// `read_and_verify_extent` + fused sideband framing). Returns `None` when not eligible (non-
  /// direct pack, unlanded in-memory pack, or tight `ShardBudget` fallback) so the caller falls
  /// through seamlessly to [`Answer::write_within`].
  async fn next_direct_pack_slab(
    &mut self,
    _made: &mut Answer<<Self::Packs as PackSource>::Pack>,
    _resident: &mut Resident,
    _prefetch: &mut crate::vcs_store::upload::PackPrefetch,
  ) -> Option<Result<DirectPackSlabStep, DirectPackSlabError>> {
    None
  }

  /// Returns a sent `DirectPack` wire slab buffer back to `prefetch`'s bounded recycled slab pool
  /// right after writing/capturing it so Waves `2..K` reuse already-faulted buffers without
  /// per-wave `mmap`/`munmap` TLB shootdowns (W13.2-A3a). No-op by default.
  fn return_direct_pack_slab(
    &mut self,
    _prefetch: &mut crate::vcs_store::upload::PackPrefetch,
    _buf: Vec<u8>,
  ) {
  }

  /// Releases any idle extra `DirectPack` wave FD permits held inside `prefetch` when a reply
  /// goes overdue on a stalled TCP peer (W13.2-A3a). No-op by default.
  fn release_idle_direct_pack_fds(
    &mut self,
    _prefetch: &mut crate::vcs_store::upload::PackPrefetch,
  ) {
  }

  /// Marks an active `DirectPack` pack source rejected after a parallel verified read failure so
  /// neither Path A nor Path B retries the rejected extent.
  fn reject_direct_pack(_pack: &mut <Self::Packs as PackSource>::Pack) {}

  /// Prepares pack windows ahead of the next live turn (A-864 / W12-D): defaults to the
  /// backward-compatible [`Self::pack_reads`] + [`Self::read_ahead`] sequence so non-shard test
  /// lenders and SSH callers keep identical behavior, while [`crate::vcs_store::upload::ShardStores`]
  /// uses a bounded pipelined prefetch queue (`DirectPack` bypass on Path A, overlapped read-ahead
  /// on Path B).
  async fn prepare_pack_turn(
    &mut self,
    pack: &mut <Self::Packs as PackSource>::Pack,
    resident: &mut Resident,
    _prefetch: &mut crate::vcs_store::upload::PackPrefetch,
  ) {
    let reads = Self::pack_reads(pack);
    if reads.next.is_none() && reads.stopped.is_none() {
      return;
    }
    self.read_ahead(reads, resident).await;
  }

  /// Reconciles consumed Path A bypass buffers and kicks off the next bounded batch of
  /// `StoreHandle::piece` prefetch reads BEFORE returning framed wire bytes for TCP write, so disk
  /// reads overlap with network transmission. No-op by default.
  async fn kick_pack_prefetch(
    &mut self,
    _pack: &<Self::Packs as PackSource>::Pack,
    _resident: &Resident,
    _prefetch: &mut crate::vcs_store::upload::PackPrefetch,
    _more: bool,
  ) {
  }

  /// Drops all in-flight prefetch futures and returns charged shard admission room when a live
  /// reply completes or the connection drops mid-flight. No-op by default.
  fn release_pack_prefetch(&mut self, _prefetch: &mut crate::vcs_store::upload::PackPrefetch) {}

  /// Brings back, before an answer's next turn, the let-go window its last turn stopped at and those its next turn
  /// reads first (A-864 piece 2). Nothing by default.
  async fn read_ahead(&mut self, _reads: PackReads, _resident: &mut Resident) {}

  /// Lets go again the windows of `resident` the answer's cursor has passed (A-864 piece 3): those of its pack before
  /// where `next` reads, and those of a pack it has left; every one with no `next` (the answer ended). Nothing by
  /// default.
  fn let_go_behind(
    &mut self,
    _resident: &mut Resident,
    _next: Option<slates_git::store::packed::Waited>,
  ) {
  }

  /// Releases `resident` at the end of a fetch of repository `id` (`generation_held` records whether
  /// the caller still holds its live fetch guard): defaults to letting every window go immediately,
  /// while the shard lender unpins without evicting while sibling pushes or fetches are active on `id`.
  fn let_go_finished(
    &mut self,
    _id: RepositoryId,
    resident: &mut Resident,
    _generation_held: bool,
  ) {
    self.let_go_behind(resident, None);
  }

  /// Brings back the let-go window `waited` names (A-864's readers): what its reader holds for its next read
  /// (`vcs_store::read_through::Reading`), none where it is not back. None by default, for a lender whose store lets
  /// nothing go.
  async fn bring_back(
    &mut self,
    _waited: slates_git::store::packed::Waited,
  ) -> Option<crate::vcs_store::read_through::Reading> {
    None
  }

  /// Makes repository `id`'s store ready for a fetch's answer before it is made (A-718): the shard's lender encodes every
  /// version not yet encoded as its fragments, a turn at a time, yielding between turns, so the answer copies them. A
  /// lender whose store needs nothing made does nothing.
  async fn encode(&mut self, _id: RepositoryId) {}

  /// Whether repository `id` holds committed objects stored whole outside a pack (e.g., VFS-authored
  /// commits) that require synchronous fragment encoding before serving non-depth-1 fetches.
  fn has_unpacked_objects(&self, _id: RepositoryId) -> bool {
    false
  }

  /// Spawns bounded background derivation (`git_derive::derive_behind`) for repository `id` so a
  /// fresh packed clone proceeds immediately without blocking on foreground `derive_for_read`.
  fn derive_behind(&mut self, _id: RepositoryId) {}

  /// Builds and publishes a generation-validated [`RefSnapshot`] for repository `id` into the
  /// active HTTP edge's lock-free read-anywhere cache (Leap G5/S6b/G3). Returns `None` for lenders
  /// without an edge cache.
  fn publish_ref_snapshot(
    &mut self,
    _id: RepositoryId,
  ) -> Option<(usize, u64, super::cache_wire::RefSnapshot)> {
    None
  }

  /// Spawns a live upload-pack exchange on `owner_shard` for a cache-miss request received on a
  /// non-owner shard, streaming framed reply chunks over a bounded channel. Default returns `None`
  /// for in-memory test lenders without a multi-shard runtime.
  fn spawn_remote_post(
    &mut self,
    _owner_shard: u16,
    _spec: RemoteUploadSpec,
  ) -> Option<slates_rt::sync::ChannelReceiver<RemoteReply>> {
    None
  }
}

/// Request specification handed to a repository's owner shard on a read-anywhere cache miss.
pub(crate) struct RemoteUploadSpec {
  /// Target repository id.
  pub(crate) repository: RepositoryId,
  /// Authenticated principal.
  pub(crate) reader: Principal,
  /// Negotiated Git wire protocol version.
  pub(crate) version: Version,
  /// Whether this is an advertisement (`GET info/refs`) rather than a `POST` command request.
  pub(crate) advertise: bool,
  /// Whether the accepting edge deferred HTTP status (`StatusMode::Streamed`) and permits an exact
  /// `Content-Length` handshake (`false` on A-722 `Transfer-Encoding: chunked` `AtHead` POSTs).
  pub(crate) allow_fixed_reply: bool,
  /// Full `POST` request body bytes (empty when `advertise` is true).
  pub(crate) request: Vec<u8>,
  /// Edge per-connection request room.
  pub(crate) edge_room: u64,
  /// Git side-band keepalive interval.
  pub(crate) keepalive_ns: u64,
}

/// One framed reply header, chunk, or terminal failure streamed back from a repository's owner shard.
pub(crate) enum RemoteReply {
  /// Exact total wire reply byte length announced by the owner shard before any body chunk
  /// (`Some(len)` for fixed-length replies such as `DirectPack`, cached packs, or complete
  /// metadata answers; `None` for open-ended streamed replies).
  FixedLen(Option<u64>),
  /// Wire bytes to write to the client and whether more chunks follow.
  Chunk(Vec<u8>, bool),
  /// Terminal exchange failure status.
  Failed(Failed),
}

/// Whether `request`, upload-pack's at `version`, may be a fetch, so its store's versions are derived and encoded before
/// it is answered (A-718): every request before protocol v2 (its body is a fetch's negotiation), and a v2 request naming
/// `fetch` or naming no command this crate reads (its answer refuses it). A v2 `ls-refs`, `object-info` or `bundle-uri`
/// reads neither.
pub(crate) fn fetches(version: Version, request: &[u8]) -> bool {
  !matches!(version, Version::V2)
    || slates_git::v2::request::command_of(request)
      .is_none_or(|command| command == slates_git::v2::request::Command::Fetch)
}

/// Incremental scan state determining whether a protocol v2 `fetch` asks for a single-tip
/// `depth=1` shallow snapshot with no history inputs.
#[derive(Default)]
struct DepthOneScan<'a> {
  depth: Option<u32>,
  want: Option<slates_git::object_name::ObjectId>,
  want_ref: Option<&'a [u8]>,
}

impl<'a> DepthOneScan<'a> {
  /// Folds one protocol v2 `fetch` argument; returns `false` as soon as the request is ineligible
  /// for the fresh single-tip `depth=1` shortcut.
  fn apply(&mut self, argument: slates_git::v2::fetch::Argument<'a>) -> bool {
    use slates_git::v2::fetch::Argument;
    match argument {
      Argument::Deepen(value) => {
        self.depth = Some(value);
        true
      }
      Argument::Want(id) => self.record_want(id),
      Argument::WantRef(name) => self.record_want_ref(name),
      Argument::Have(_)
      | Argument::Shallow(_)
      | Argument::DeepenSince(_)
      | Argument::DeepenNot(_)
      | Argument::DeepenRelative => false,
      Argument::Done
      | Argument::WaitForDone
      | Argument::IncludeTag
      | Argument::ThinPack
      | Argument::OfsDelta
      | Argument::SidebandAll
      | Argument::NoProgress
      | Argument::Filter(_)
      | Argument::PackfileUris(_) => true,
    }
  }

  fn record_want(&mut self, id: slates_git::object_name::ObjectId) -> bool {
    if self.want_ref.is_some() || self.want.is_some_and(|first| first != id) {
      return false;
    }
    self.want = Some(id);
    true
  }

  fn record_want_ref(&mut self, name: &'a [u8]) -> bool {
    if self.want.is_some() || self.want_ref.is_some_and(|first| first != name) {
      return false;
    }
    self.want_ref = Some(name);
    true
  }

  fn is_fresh_depth_one(&self) -> bool {
    self.depth == Some(1) && (self.want.is_some() || self.want_ref.is_some())
  }
}

/// Result of a single-pass classification of a protocol v2 `fetch` request for [`needs_encode`].
#[derive(Clone, Copy, Debug, Default)]
struct V2FetchClass {
  /// Valid protocol v2 `fetch` with zero `have` lines (clone, filtered clone, shallow clone, or
  /// promisor lazy fetch).
  fresh: bool,
  /// Fresh single-tip `deepen 1` shallow snapshot (`haves` empty, `shallow` empty, no `deepen-since`,
  /// `deepen-not`, or `deepen-relative`).
  fresh_depth_one: bool,
}

/// Decodes `request` once to classify whether it is a fresh v2 `fetch` (`haves.is_empty()`) and
/// whether it is a fresh single-tip `deepen 1` shallow snapshot, avoiding double-decoding large
/// promisor lazy-fetch request bodies.
fn classify_v2_fetch(request: &[u8], room: u64) -> V2FetchClass {
  use slates_git::v2::fetch::Argument;
  use slates_git::v2::request::{Arguments, Command, Request};

  let mut admission = Admission::new(room);
  let Ok(Request::Command(command)) = slates_git::v2::request::decode(request, &mut admission)
  else {
    return V2FetchClass::default();
  };
  if command.command() != Command::Fetch {
    return V2FetchClass::default();
  }
  let Arguments::Fetch(arguments) = command.arguments else {
    return V2FetchClass::default();
  };
  let mut has_have = false;
  let mut depth_one_ok = true;
  let mut scan = DepthOneScan::default();
  for line in &arguments {
    if matches!(line.value, Argument::Have(_)) {
      has_have = true;
    }
    if depth_one_ok && !scan.apply(line.value) {
      depth_one_ok = false;
    }
  }
  V2FetchClass {
    fresh: !has_have,
    fresh_depth_one: depth_one_ok && scan.is_fresh_depth_one(),
  }
}

/// Format: protocol v0/v1 pkt-line prefix for a `want` line.
const V0_WANT_PREFIX: &[u8] = b"want ";

/// Format: protocol v0/v1 pkt-line prefix for a `have` line.
const V0_HAVE_PREFIX: &[u8] = b"have ";

/// Returns `true` when `request` is a valid protocol v0/v1 upload-pack request with at least one
/// `want` line and zero `have` lines.
fn is_fresh_v0_fetch(request: &[u8]) -> bool {
  use slates_git::pktline::{self, Packet};

  let mut rest = request;
  let mut offset = 0_u64;
  let mut has_want = false;
  while !rest.is_empty() {
    let Ok(Some((packet, consumed))) = pktline::read(rest, offset) else {
      return false;
    };
    if let Packet::Data(line) = packet {
      if line.starts_with(V0_HAVE_PREFIX) {
        return false;
      }
      if line.starts_with(V0_WANT_PREFIX) {
        has_want = true;
      }
    }
    let Some(next) = rest.get(consumed..) else {
      return false;
    };
    offset = offset.saturating_add(u64::try_from(consumed).unwrap_or(u64::MAX));
    rest = next;
  }
  has_want
}

/// Whether `request` requires synchronous `derive_for_read` + `encode_for_fetch` before serving.
///
/// A fresh single-tip `depth=1` protocol v2 fetch walks only the tip commit and its tree.
/// On packed repositories (`!has_unpacked_objects`), ALL fresh fetches (`haves.is_empty()` — full
/// clones, blobless/filtered clones, shallow clones, single-branch clones, promisor lazy fetches)
/// skip foreground derivation and trigger bounded background `derive_behind` instead (`git_encode`
/// is already a no-op when every object lies packed); incremental fetches (`haves` non-empty) and
/// repos with unpacked objects still wait on `encode`.
pub(crate) fn needs_encode(
  version: Version,
  request: &[u8],
  room: u64,
  has_unpacked_objects: bool,
) -> bool {
  if !fetches(version, request) {
    return false;
  }
  match version {
    Version::V2 => {
      let class = classify_v2_fetch(request, room);
      if class.fresh_depth_one {
        return false;
      }
      has_unpacked_objects || !class.fresh
    }
    Version::V0 | Version::V1 => has_unpacked_objects || !is_fresh_v0_fetch(request),
  }
}

/// A window an answer's read-through brought back or pinned (A-864 piece 3): its pack, where it ends there, and its
/// identity, let go again once the answer's cursor has passed it (or once the cursor moves off the object a stopped
/// read was for, `pinned`), and only if no other concurrent reader still pins the same window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Brought {
  /// The pack.
  pub(crate) pack: slates_vcs::ContentId,
  /// Where the window ends in the pack.
  pub(crate) end: u64,
  /// The window.
  pub(crate) window: slates_vcs::ContentId,
  /// For a window a read stopped at, where the stream read next when it stopped: the object under way, whose read may
  /// need the window wherever it lies in the pack (a delta's base, earlier in it). Held while the stream still reads
  /// there (goal 93, r130's shallow clone: a base brought back and let go behind the cursor in one turn was met again
  /// and the answer refused `Unreadable`).
  pub(crate) pinned: Option<slates_git::store::packed::Waited>,
}

/// The windows an answer brought back and has not let go (A-864 piece 3): a turn's look-ahead, and the windows the
/// object under way stopped at (`Brought::pinned`), the cursor passing each; and those it let go behind it. The pinned
/// windows are at most those one object's read lies in: its delta chain's entries, at most the deepest chain a push
/// carried, each at most the largest object and so its bytes' windows and one more.
#[derive(Debug, Default)]
pub(crate) struct Resident {
  /// The windows held now.
  held: Vec<Brought>,
  /// Each held window's pin, which keeps it from every let-go but the answer's own behind its cursor
  /// (`vcs_store::read_through`, "Held until read"): dropped as the window leaves [`Resident::held`].
  pins: std::collections::BTreeMap<slates_vcs::ContentId, crate::vcs_store::named_objects::ReadPin>,
  /// The windows let go behind the cursor so far, each once: what tells a window brought back a second time (an
  /// entry's check that crossed let-go windows, then its copy; `vcs_store::upload::BROUGHT_AGAIN`). Bounded by the
  /// windows of the packs one answer reads.
  passed: std::collections::BTreeSet<slates_vcs::ContentId>,
}

impl Resident {
  /// None held, none passed.
  pub(crate) fn new() -> Resident {
    Resident::default()
  }

  /// The windows held now.
  pub(crate) fn len(&self) -> usize {
    self.held.len()
  }

  /// Whether no windows are held now.
  pub(crate) fn is_empty(&self) -> bool {
    self.held.is_empty()
  }

  /// Drops every currently held window and its [`ReadPin`](crate::vcs_store::named_objects::ReadPin)
  /// without marking them passed or letting them go from the store.
  pub(crate) fn clear(&mut self) {
    self.held.clear();
    self.pins.clear();
  }

  /// Iterates over the currently held windows.
  pub(crate) fn iter(&self) -> core::slice::Iter<'_, Brought> {
    self.held.iter()
  }

  /// Mutably iterates over the currently held windows.
  pub(crate) fn iter_mut(&mut self) -> core::slice::IterMut<'_, Brought> {
    self.held.iter_mut()
  }

  /// Keeps `brought` held, pinned by `pin` until it leaves; whether this answer let its window go behind its cursor
  /// before (brought back a second time).
  pub(crate) fn push(
    &mut self,
    brought: Brought,
    pin: crate::vcs_store::named_objects::ReadPin,
  ) -> bool {
    let again = self.passed.contains(&brought.window);
    self.pins.insert(brought.window, pin);
    self.held.push(brought);
    again
  }

  /// Keeps the windows `keep` keeps; each other one noted passed and its pin dropped: the windows to let go, in the
  /// order they were held.
  pub(crate) fn retain(
    &mut self,
    mut keep: impl FnMut(&Brought) -> bool,
  ) -> Vec<slates_vcs::ContentId> {
    let mut leaving = Vec::new();
    self.held.retain(|brought| {
      let kept = keep(brought);
      if !kept {
        leaving.push(brought.window);
      }
      kept
    });
    for window in &leaving {
      self.passed.insert(*window);
      if !self.held.iter().any(|brought| brought.window == *window) {
        self.pins.remove(window);
      }
    }
    leaving
  }
}

/// Where an answer's pack reads next and the let-go window its last turn stopped at (A-864 piece 2,
/// `slates_git::upload::Streamed::pack_reads`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PackReads {
  /// Where its next turn begins to read a pushed pack.
  pub(crate) next: Option<slates_git::store::packed::Waited>,
  /// The let-go window its last turn stopped at.
  pub(crate) stopped: Option<slates_git::store::packed::Waited>,
}

/// git's services with upload-pack served from the stores `lender` lends, each request admitted the room its stores'
/// shard could admit ([`StoreLender::room`]); receive-pack is not its half: it answers `503` for it ([`super::Halves`]
/// pairs the two).
#[derive(Clone, Debug)]
pub(crate) struct UploadServices<L> {
  /// Where the stores are lent.
  lender: L,
  /// The edge's per-connection request room: bounds `GET` advertisement requests
  /// (`self.room.min(shard)`), while authenticated `POST /git-upload-pack` requests are admitted
  /// up to `shard` and charged live against `ShardBudget` (A-745, A-948).
  room: u64,
  /// How long an answer may write nothing before git's keepalive is written (`DaemonConfig::git_keepalive_ns`).
  keepalive_ns: u64,
  /// How long an answer held past its room waits for more ([`ROOM_PATIENCE_NS`]).
  room_patience_ns: u64,
}

impl<L> UploadServices<L> {
  /// Upload-pack over `lender`'s stores: `GET` advertisements admitted `room.min(shard)` and
  /// authenticated `POST /git-upload-pack` requests admitted up to `shard` (`StoreLender::room`)
  /// while charged live against `ShardBudget` (`StoreLender::charge_request`); git's keepalive
  /// written after `keepalive_ns` of a silent answer (the module doc).
  pub(crate) fn new(lender: L, room: u64, keepalive_ns: u64) -> Self {
    Self {
      lender,
      room,
      keepalive_ns,
      room_patience_ns: ROOM_PATIENCE_NS,
    }
  }
}

impl<L: StoreLender + Clone> GitServices for UploadServices<L> {
  type Exchange = Upload<L>;

  fn start(&mut self, start: &Start<'_>) -> Result<Upload<L>, ServiceRefused> {
    if start.service != Service::UploadPack || !self.lender.holds(start.repository.id) {
      return Err(ServiceRefused::Unavailable);
    }
    let shard = self
      .lender
      .room(start.repository.id)
      .ok_or(ServiceRefused::Unavailable)?;
    Ok(self.build_upload(start, shard, None))
  }

  fn start_remote(
    &mut self,
    owner_shard: u16,
    start: &Start<'_>,
  ) -> Result<Upload<L>, ServiceRefused> {
    if start.service != Service::UploadPack {
      return Err(ServiceRefused::Unavailable);
    }
    let shard = self.lender.room(start.repository.id).unwrap_or(self.room);
    Ok(self.build_upload(start, shard, Some(owner_shard)))
  }
}

impl<L: StoreLender + Clone> UploadServices<L> {
  /// Constructs one [`Upload`] exchange for either the owner shard (`remote_owner == None`) or a
  /// read-anywhere shard (`remote_owner == Some(owner_shard)`).
  fn build_upload(&self, start: &Start<'_>, shard: u64, remote_owner: Option<u16>) -> Upload<L> {
    // A-855 & A-948: a `POST /git-upload-pack` promisor fetch (`git clone --filter=blob:none`)
    // sends ~50 B per `want`, exceeding a 256 KiB edge region past ~5,200 blobs. Admit POST
    // request bytes (and the HTTP edge's `gunzip` inflation via `Exchange::body_room`) to `shard`,
    // matching `admission` and keeping GET advertisements bounded by `self.room.min(shard)`.
    let request_room = if start.advertise {
      self.room.min(shard)
    } else {
      shard
    };
    let mut upload = Upload {
      lender: self.lender.clone(),
      repository: start.repository.id,
      repo_name: start.repository.name.clone(),
      reader: start.principal.clone(),
      version: start.version,
      advertise: start.advertise,
      allow_fixed_reply: start.allow_fixed_reply,
      is_fetch: false,
      remote_owner,
      edge_room: self.room,
      request_room: Admission::new(request_room),
      admission: Admission::new(shard),
      request: Vec::new(),
      charged_request: 0,
      answer: None,
      cached: CachedReply::None,
      fixed_len: None,
      live_started: false,
      mid_pack_failed: None,
      pack_capture: None,
      generation: None,
      keepalive_ns: self.keepalive_ns,
      last_written_ns: slates_rt::futures::now_ns(),
      admitted: shard,
      held_since: None,
      room_patience_ns: self.room_patience_ns,
      pacing: crate::vcs_store::upload::Pacing::default(),
      remote_link: RemoteLinkBatch::default(),
      resident: Resident::new(),
      prefetch: crate::vcs_store::upload::PackPrefetch::default(),
      partial_seed: None,
      reading: crate::vcs_store::read_through::Reading::default(),
      last_away: None,
      fetch_turn: None,
    };
    if start.advertise {
      let _ = upload.try_cached_advertise();
    }
    upload
  }
}

/// Coalescing phase for forwarding non-owner shard link-price observations to `owner_shard`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RemoteLinkState {
  /// First batch not yet flushed; flush once `bytes >= LINK_LEARNED_FROM` so a cold owner shard
  /// warms immediately after the first 1 MiB crosses the link.
  #[default]
  Initial,
  /// At least one batch delivered; coalesce further updates up to `SO_SNDBUF_CEILING` (4 MiB).
  Warmed,
}

/// Coalesced `(ns, bytes)` link-price observations awaiting delivery from a non-owner shard to a
/// repository's `owner_shard` (`CachedReply::Remote` / `CachedReply::Pack`, A-859 / W12-D).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RemoteLinkBatch {
  state: RemoteLinkState,
  ns: u64,
  bytes: u64,
}

impl RemoteLinkBatch {
  fn threshold(self) -> u64 {
    match self.state {
      RemoteLinkState::Initial => crate::vcs_store::upload::LINK_LEARNED_FROM,
      RemoteLinkState::Warmed => crate::vcs_store::upload::SO_SNDBUF_CEILING,
    }
  }

  fn record(&mut self, (ns, bytes): (u64, u64)) {
    self.ns = self.ns.saturating_add(ns);
    self.bytes = self.bytes.saturating_add(bytes);
  }

  fn flush_if_ready<L: StoreLender>(&mut self, lender: &mut L, owner_shard: u16) {
    if self.bytes < self.threshold() {
      return;
    }
    self.flush_final(lender, owner_shard);
  }

  fn flush_final<L: StoreLender>(&mut self, lender: &mut L, owner_shard: u16) {
    if self.bytes == 0 {
      return;
    }
    if lender.paced_remote(owner_shard, (self.ns, self.bytes)) {
      self.ns = 0;
      self.bytes = 0;
      self.state = RemoteLinkState::Warmed;
    }
  }
}

/// Fast-path or remote reply backing an [`Upload`] exchange when not running live on the owner shard.
enum CachedReply {
  /// Standard live owner-shard `Answer` path.
  None,
  /// Pre-rendered wire bytes (`info/refs` or `ls-refs`) answered directly without store lends.
  Bytes { data: Vec<u8>, sent: usize },
  /// Pinned lock-free shared pack wire image streamed directly from `EdgeCache`.
  Pack {
    guard: super::cache::PackReadGuard,
    cursor: usize,
    chunk_bytes: usize,
  },
  /// Cache-miss request forwarded to the repository's owner shard over a bounded channel.
  Remote {
    receiver: slates_rt::sync::ChannelReceiver<RemoteReply>,
    fixed_len: Option<u64>,
    first_chunk: Option<(Vec<u8>, bool)>,
    started: bool,
  },
}

/// One upload-pack exchange: the advertisement, or one request held whole, answered once the body has ended and its
/// answer written a step at a time (the module doc).
pub(crate) struct Upload<L: StoreLender> {
  /// Where the store is lent.
  lender: L,
  /// The repository.
  repository: RepositoryId,
  /// Repository name for generation-validated cache lookups.
  repo_name: String,
  /// Who asks: the refs the request's step is lent are the ones this principal may read.
  reader: Principal,
  /// The protocol version the client asked for.
  version: Version,
  /// Whether the exchange is the advertisement.
  advertise: bool,
  /// Whether the HTTP response deferred status (`StatusMode::Streamed`) and may latch an exact
  /// `Content-Length` (`false` on A-722 `StatusMode::AtHead` chunked POSTs).
  allow_fixed_reply: bool,
  /// Whether this `POST` exchange carries a pack-generating fetch (classified once in
  /// [`Self::finish_post_body`] before `self.request` is cleared or forwarded).
  is_fetch: bool,
  /// Owner shard runtime id when started read-anywhere on a non-owner shard; `None` on the owner.
  remote_owner: Option<u16>,
  /// Edge per-connection request room (derived chunk ceiling for cached pack streaming).
  edge_room: u64,
  /// The request's room: its bytes as they arrive (A-745: a request's room bounds the request, and its answer is
  /// admitted on its own).
  request_room: Admission,
  /// The answer's room: all upload-pack keeps answering the request, aligned to the post-charge
  /// shard room (`admitted - charged_request`, A-855, A-948) once the request body finishes.
  admission: Admission,
  /// The request, as its body arrived.
  request: Vec<u8>,
  /// Live shard-budget bytes charged via [`StoreLender::charge_request`] for `self.request` (A-948).
  charged_request: u64,
  /// The answer, once made.
  answer: Option<Answer<<L::Packs as PackSource>::Pack>>,
  /// Cached or owner-forwarded reply mode bypassing live pack construction on hits.
  cached: CachedReply,
  /// Latched exact wire reply byte length once known (suppressing sideband keepalives across all
  /// turns so declared `Content-Length` is never overflowed).
  fixed_len: Option<u64>,
  /// Whether at least one live turn has started emitting bytes.
  live_started: bool,
  /// Terminal HTTP status recorded when a live pack stream fails mid-pack (corrupt store block,
  /// unanswered store owner, or missing span) so fixed-length HTTP and remote callers abort cleanly.
  mid_pack_failed: Option<Status>,
  /// Active lock-free pack capture teeing a live cache-miss response into `EdgeCache`.
  pack_capture: Option<super::cache::PackWriteGuard>,
  /// The generation a request's answer began on, held until the answer is written (A-745 rule 4).
  generation: Option<L::Hold>,
  /// How long the answer may write nothing before git's keepalive is written.
  keepalive_ns: u64,
  /// When the exchange last wrote: its head (written at once), or the answer's last bytes.
  last_written_ns: u64,
  /// The room the answer was made within (A-855): an answer held past it is made again once its repository's shard can
  /// give more.
  admitted: u64,
  /// Since when the answer has been held past its room, if it is.
  held_since: Option<u64>,
  /// How long it waits held for more room ([`ROOM_PATIENCE_NS`]).
  room_patience_ns: u64,
  /// What its answer's writes have taught of its link (A-859 part A).
  pacing: crate::vcs_store::upload::Pacing,
  /// Coalesced link-price observations forwarded to `remote_owner` when streaming off-owner.
  remote_link: RemoteLinkBatch,
  /// The windows its answer brought back and has not let go (A-864 piece 3).
  resident: Resident,
  /// Bounded pipelined `Away`-window prefetch queue overlapping `StoreHandle` piece reads with TCP
  /// writes across Path A (`DirectPack` bypass) and Path B (`Order`/`Loose` read-ahead).
  prefetch: crate::vcs_store::upload::PackPrefetch,
  /// Pending landed-pack clone seed captured on `PackSource::begin` for parallel assembly.
  partial_seed: Option<crate::vcs_store::upload::PartialPackSeed>,
  /// The window a paused negotiation brought back in `read_through_held`, pinned until the next
  /// `reply` turn reads it (`vcs_store::read_through::Reading`).
  reading: crate::vcs_store::read_through::Reading,
  /// The let-go window its answer was last held for, until it writes again (A-864's readers' progress).
  last_away: Option<slates_git::store::packed::Waited>,
  /// Per-repository FIFO pack-generation turn acquired for `command=fetch` requests so concurrent
  /// fetches complete in order with hot cache and bounded memory rather than lockstepping hundreds
  /// of pack encoders; released on completion, overdue reply, room wait, or drop.
  fetch_turn: Option<crate::vcs_share::turns::FetchGuard>,
}

impl<L: StoreLender> Exchange for Upload<L> {
  /// Bounds HTTP-edge `gunzip` inflation for `POST /git-upload-pack` by the shard's room (A-948)
  /// so gzipped partial-clone promisor fetches past 256 KiB succeed up to `self.admitted` while
  /// `GET` advertisements stay at the edge's default per-connection room.
  fn body_room(&self) -> Option<u64> {
    (!self.advertise).then_some(self.admitted)
  }

  /// Releases the repository's fetch turn when the client stops draining past its learned write
  /// bound so a slow or stalled peer never head-of-line blocks sibling fetches.
  fn reply_overdue(&mut self) {
    self.fetch_turn = None;
    self.lender.release_idle_direct_pack_fds(&mut self.prefetch);
  }

  /// A write of the answer (A-859 part A / W12-D): feeds the unified Git pacing path on live
  /// owner replies, `EdgeCache` pack streams, and remote forwarded fetches; advertisements and
  /// metadata (`ls-refs` / `CachedReply::Bytes`) teach nothing.
  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    if !self.teaches_link() {
      return;
    }
    let Some(taught) = compute_git_paced(&mut self.pacing, &self.lender, sent) else {
      return;
    };
    match self.remote_owner {
      Some(owner_shard) => {
        self.remote_link.record(taught);
        self
          .remote_link
          .flush_if_ready(&mut self.lender, owner_shard);
      }
      None => self.lender.paced(taught),
    }
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    if run.is_empty() {
      return Ok(());
    }
    let len = u64::try_from(run.len()).unwrap_or(u64::MAX);
    if self.request_room.charge(len).is_err() {
      release_request_buffer(
        &mut self.lender,
        &mut self.request,
        &mut self.charged_request,
      );
      return Err(Failed(Status::CONTENT_TOO_LARGE));
    }
    let max_cap = self
      .request
      .len()
      .saturating_add(run.len())
      .saturating_add(usize::try_from(self.request_room.left()).unwrap_or(usize::MAX));
    if let Err(refused) = reserve_request_bytes(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
      run.len(),
      max_cap,
    ) {
      release_request_buffer(
        &mut self.lender,
        &mut self.request,
        &mut self.charged_request,
      );
      let status = match refused {
        RequestChargeRefused::BudgetExceeded => Status::CONTENT_TOO_LARGE,
        RequestChargeRefused::StateUnlent => Status::SERVICE_UNAVAILABLE,
      };
      return Err(Failed(status));
    }
    self.request.extend_from_slice(run);
    Ok(())
  }

  fn head_fields_complete(&self) -> bool {
    true
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    if !self.allow_fixed_reply {
      return None;
    }
    match &self.cached {
      CachedReply::Bytes { data, sent: 0 } => u64::try_from(data.len()).ok(),
      CachedReply::Pack {
        guard, cursor: 0, ..
      } => u64::try_from(guard.len()).ok(),
      CachedReply::Remote {
        fixed_len,
        started: false,
        ..
      } => *fixed_len,
      CachedReply::None if !self.live_started => self.fixed_len,
      _ => None,
    }
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    match &self.cached {
      CachedReply::Bytes { data, sent: 0 } => Some((data.as_slice(), &[])),
      _ => None,
    }
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    if self.advertise {
      return self.finish_advertise_body(Some(gone)).await;
    }
    self.finish_post_body(Some(gone)).await
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    if !matches!(self.cached, CachedReply::None) {
      return self.reply_cached(out, Some(gone)).await;
    }
    self.reply_live(out, Some(gone), true).await
  }

  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    if !matches!(self.cached, CachedReply::None) {
      return self.reply_cached_into(emit, Some(gone)).await;
    }
    if let Some(step) = self.try_direct_pack_slab(Some(gone), true).await? {
      return Ok(self.emit_and_recycle_direct_slab(step, emit));
    }
    scratch.clear();
    let more = self.reply_live_answer(scratch, true).await?;
    if !scratch.is_empty() {
      emit(scratch);
    }
    Ok(more)
  }
}

/// Returns `true` when the peer's TCP socket already has an end-of-stream (`FIN`) or socket error
/// queued without consuming any pipelined bytes.
fn peer_already_gone(gone: ClientGone<'_>) -> bool {
  let Some(stream) = gone.stream else {
    return false;
  };
  let mut peeked = [0u8; 1];
  matches!(stream.peek_now(&mut peeked), Ok(Some(0)) | Err(_))
}

/// Races `work` against an optional peer disconnect watch, aborting immediately if the peer
/// disconnected so any in-flight remote channel wait or `BulkPool` batch cancels cleanly.
async fn race_optional_client_gone<T>(
  work: impl core::future::Future<Output = T>,
  gone: Option<ClientGone<'_>>,
) -> Result<T, Failed> {
  let Some(gone) = gone else {
    return Ok(work.await);
  };
  if peer_already_gone(gone) {
    return Err(Failed(Status::SERVICE_UNAVAILABLE));
  }
  match slates_rt::futures::race2(gone.gone(), work).await {
    slates_rt::futures::Either::First(()) => Err(Failed(Status::SERVICE_UNAVAILABLE)),
    slates_rt::futures::Either::Second(value) => Ok(value),
  }
}

/// Outcome of inspecting a `POST /git-upload-pack` request against the read-anywhere cache.
enum PostCacheDecision {
  /// Answered completely from `EdgeCache` (`ls-refs` or pinned pack wire image).
  Served,
  /// Cacheable fresh fetch that missed the pack cache; capture on live owner-shard execution.
  Capture(super::cache_wire::PackCacheKey, usize, u64),
  /// Non-cacheable request (incremental `have`, `object-info`, invalid request, v0/v1).
  Plain,
}

impl<L: StoreLender> Upload<L> {
  /// Feeds request body bytes into an owner-shard exchange driven remotely over a bounded channel.
  pub(crate) async fn run_body_bytes(&mut self, bytes: &[u8]) -> Result<(), Failed> {
    self.body(bytes).await
  }

  /// Finalizes the request body on an owner-shard exchange driven remotely over a bounded channel.
  pub(crate) async fn run_body_end(&mut self) -> Result<(), Failed> {
    if self.advertise {
      self.finish_advertise_body(None).await
    } else {
      self.finish_post_body(None).await
    }
  }

  /// Produces the next reply chunk on an owner-shard exchange driven remotely over a bounded channel.
  pub(crate) async fn run_reply(&mut self, out: &mut Vec<u8>) -> Result<bool, Failed> {
    if !matches!(self.cached, CachedReply::None) {
      self.reply_cached(out, None).await
    } else {
      self.reply_live(out, None, false).await
    }
  }

  /// Terminal HTTP status if a live fixed-length or parallel `DirectPack` stream failed mid-pack.
  pub(crate) fn mid_pack_failed(&self) -> Option<Status> {
    self.mid_pack_failed
  }

  /// Derived chunk ceiling for cached wire streaming: one cooperative shard copy slice
  /// (`DaemonConfig::copy_slice_bytes`, derived from measured `memcpy_bytes_per_second` × half
  /// step quantum) bounded by one shard arena region (`DaemonConfig::large_class_bytes`, derived
  /// from measured syscall/fault amortization) and floored at one client edge region
  /// (`Bounds::room`, at least one full Git pkt-line `MAX_LEN`).
  pub(crate) fn cached_chunk_bytes(&self) -> usize {
    let floor = usize::try_from(self.edge_room)
      .unwrap_or(MAX_LEN)
      .max(MAX_LEN);
    crate::state::with_state(|state| {
      let copy_slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(floor);
      let arena_region = usize::try_from(state.config.large_class_bytes).unwrap_or(floor);
      arena_region.min(copy_slice).max(floor)
    })
    .unwrap_or(floor)
  }

  /// Derived live-turn byte ceiling aligned to whole Git pkt-lines (`MAX_LEN`): caps each
  /// owner-shard streaming turn at the largest whole-packet multiple not exceeding one
  /// `LOOK_AHEAD_WINDOWS` content-store window batch (e.g. `2 × 256 KiB = 524,288 B` ->
  /// `8 × 65,520 B = 524,160 B`), bounding per-turn wire output to the look-ahead window budget
  /// while framing complete pkt-lines, falling back to [`Self::cached_chunk_bytes`] when no shard
  /// content store is mounted.
  fn live_turn_target_bytes(&self) -> usize {
    let look_ahead_bytes = crate::state::with_state(|state| {
      state.vcs_stores.content().map(|content| {
        usize::try_from(crate::vcs_store::upload::LOOK_AHEAD_WINDOWS)
          .unwrap_or(1)
          .saturating_mul(content.window())
      })
    })
    .flatten()
    .unwrap_or_else(|| self.cached_chunk_bytes());
    let target_packets = look_ahead_bytes.checked_div(MAX_LEN).unwrap_or(1).max(1);
    target_packets.saturating_mul(MAX_LEN)
  }

  /// Latches exact wire `Content-Length` from a freshly constructed live `Answer`, counting
  /// [`DIRECT_PACK_CONTENT_LENGTH_HITS`] when `Answer::direct_pack_reply_len` succeeds and
  /// `self.allow_fixed_reply` is enabled (`StatusMode::Streamed`). On `StatusMode::AtHead`
  /// (`Transfer-Encoding: chunked`), keeps `self.fixed_len = None` so A-722 keepalives and band-3
  /// `ABORT` packets work intact and zero false hits are recorded.
  fn latch_live_fixed_len(&mut self, made: &Answer<<L::Packs as PackSource>::Pack>) {
    if !self.allow_fixed_reply {
      self.fixed_len = None;
      return;
    }
    if let Some(pack_len) = made.pack_source().and_then(L::direct_pack_len)
      && let Some(wire_len) = made.direct_pack_reply_len(pack_len)
    {
      self.fixed_len = Some(wire_len);
      record_direct_pack_content_length_hit();
    } else {
      self.fixed_len = made.whole_reply_len();
    }
  }

  /// Resolves `GET info/refs?service=git-upload-pack` from `EdgeCache`, remote owner, or live store.
  async fn finish_advertise_body(&mut self, gone: Option<ClientGone<'_>>) -> Result<(), Failed> {
    let _foreground = crate::vcs_store::foreground_turn();
    if !matches!(self.cached, CachedReply::None) || self.try_cached_advertise() {
      return Ok(());
    }
    if let Some(owner) = self.remote_owner {
      return self.forward_to_owner(owner, gone).await;
    }
    let made = self.advertise_answer().await?;
    if made.refusal().is_none() {
      let _ = self.lender.publish_ref_snapshot(self.repository);
    }
    self.fixed_len = self
      .allow_fixed_reply
      .then(|| made.whole_reply_len())
      .flatten();
    self.answer = Some(made);
    Ok(())
  }

  /// Attempts to render `GET info/refs` directly from a generation-validated [`RefSnapshot`]
  /// without cloning the snapshot's ref list.
  fn try_cached_advertise(&mut self) -> bool {
    let version = self.version;
    let admitted = self.admitted;
    let reader = &self.reader;
    let rendered =
      super::cache::with_ref_snapshot(&self.repo_name, |_, _, snapshot| match version {
        Version::V2 => super::cache_wire::render_v2_advertisement(snapshot.format, admitted),
        Version::V0 | Version::V1 => {
          super::cache_wire::render_v0_advertisement(snapshot, reader, version, admitted)
        }
      })
      .flatten();
    let Some(data) = rendered else {
      return false;
    };
    super::cache::record_info_refs_hit();
    self.fixed_len = self
      .allow_fixed_reply
      .then(|| u64::try_from(data.len()).ok())
      .flatten();
    self.cached = CachedReply::Bytes { data, sent: 0 };
    true
  }

  /// Resolves `POST /git-upload-pack` via `ls-refs` cache, pack wire cache, remote owner, or live store.
  async fn finish_post_body(&mut self, gone: Option<ClientGone<'_>>) -> Result<(), Failed> {
    trim_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    self.is_fetch = fetches(self.version, &self.request);
    let answer_room = self.admitted.saturating_sub(self.charged_request);
    self.admission = Admission::new(answer_room);
    self.admitted = answer_room;
    let decision = self.check_post_cache(answer_room);
    if matches!(decision, PostCacheDecision::Served) {
      return Ok(());
    }
    if let Some(owner) = self.remote_owner {
      return self.forward_to_owner(owner, gone).await;
    }
    let pending = match decision {
      PostCacheDecision::Capture(key, owner_p, owner_gen) => Some((key, owner_p, owner_gen)),
      PostCacheDecision::Plain | PostCacheDecision::Served => None,
    };
    if let Some(made) = self.request_answer(pending, gone).await? {
      if let Some(seed) = self.partial_seed.take() {
        let prepared = self.try_prepare_partial_pack(&made, seed, gone).await?;
        if let Some(out_pack_len) = prepared {
          self.latch_partial_fixed_len(&made, out_pack_len);
          self.answer = Some(made);
          return Ok(());
        }
      }
      self.latch_live_fixed_len(&made);
      self.answer = Some(made);
    }
    Ok(())
  }

  /// Plans and cryptographically verifies Wave 1 of a parallel partial-pack stream, racing
  /// `BulkPool` I/O against `gone` before HTTP headers commit.
  async fn try_prepare_partial_pack(
    &mut self,
    made: &Answer<<L::Packs as PackSource>::Pack>,
    seed: crate::vcs_store::upload::PartialPackSeed,
    gone: Option<ClientGone<'_>>,
  ) -> Result<Option<u64>, Failed> {
    let Self {
      lender,
      repository,
      generation,
      prefetch,
      ..
    } = self;
    let res = race_optional_client_gone(
      lender.prepare_partial_pack(*repository, generation.as_ref(), made, seed, prefetch),
      gone,
    )
    .await?;
    match res {
      Ok(len) => Ok(len),
      Err(err) => {
        self.mid_pack_failed = Some(err.status());
        self.finish_live_reply();
        Err(Failed(err.status()))
      }
    }
  }

  /// Latches exact `Content-Length` for a pre-verified parallel partial-pack stream when
  /// `self.allow_fixed_reply` is enabled and the answer is fresh at offset 0.
  fn latch_partial_fixed_len(
    &mut self,
    made: &Answer<<L::Packs as PackSource>::Pack>,
    output_pack_len: u64,
  ) {
    if !self.allow_fixed_reply {
      self.fixed_len = None;
      return;
    }
    self.fixed_len = made.direct_pack_reply_len(output_pack_len);
  }

  /// Checks `EdgeCache` for a `POST` (`ls-refs` first, then cacheable fresh `fetch` pack image)
  /// without cloning the cached [`RefSnapshot`].
  fn check_post_cache(&mut self, answer_room: u64) -> PostCacheDecision {
    let req = (
      self.repository,
      self.version,
      self.request.as_slice(),
      answer_room,
    );
    let lookup =
      super::cache::lookup_cached_post(&self.repo_name, &self.reader, req).or_else(|| {
        if self.remote_owner.is_none()
          && self.lender.publish_ref_snapshot(self.repository).is_some()
        {
          super::cache::lookup_cached_post(&self.repo_name, &self.reader, req)
        } else {
          None
        }
      });
    match lookup {
      Some(super::cache::PostLookup::LsRefs(data)) => {
        release_request_buffer(
          &mut self.lender,
          &mut self.request,
          &mut self.charged_request,
        );
        super::cache::record_ls_refs_hit();
        self.fixed_len = self
          .allow_fixed_reply
          .then(|| u64::try_from(data.len()).ok())
          .flatten();
        self.cached = CachedReply::Bytes { data, sent: 0 };
        PostCacheDecision::Served
      }
      Some(super::cache::PostLookup::PackKey {
        owner_p,
        owner_gen,
        key,
      }) => {
        if let Some(guard) = super::cache::try_open_pack(&key, owner_p, owner_gen) {
          self.install_pack_hit(guard);
          return PostCacheDecision::Served;
        }
        if self.remote_owner.is_none() {
          super::cache::record_pack_miss();
        }
        PostCacheDecision::Capture(key, owner_p, owner_gen)
      }
      Some(super::cache::PostLookup::Plain) | None => PostCacheDecision::Plain,
    }
  }

  /// Switches this exchange into direct zero-FIFO cached pack streaming.
  fn install_pack_hit(&mut self, guard: super::cache::PackReadGuard) {
    release_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    super::cache::record_pack_hit();
    let chunk_bytes = self.cached_chunk_bytes();
    self.fixed_len = self
      .allow_fixed_reply
      .then(|| u64::try_from(guard.len()).ok())
      .flatten();
    self.cached = CachedReply::Pack {
      guard,
      cursor: 0,
      chunk_bytes,
    };
  }

  /// Whether completed socket writes on this exchange represent a real Git pack upload whose
  /// delivery speed should inform the repository owner shard's `LinkPrice`.
  fn teaches_link(&self) -> bool {
    if self.advertise {
      return false;
    }
    match &self.cached {
      CachedReply::None => self.answer.is_some() && self.is_fetch,
      CachedReply::Pack { .. } => true,
      CachedReply::Remote { .. } => self.is_fetch,
      CachedReply::Bytes { .. } => false,
    }
  }

  /// Forwards a cache-miss request received on a non-owner shard to `owner_shard` over a bounded
  /// cross-shard channel, awaiting the owner's initial `RemoteReply::FixedLen` (or `Failed`)
  /// raced against `gone` inside `body_end` before HTTP status commits.
  async fn forward_to_owner(
    &mut self,
    owner_shard: u16,
    gone: Option<ClientGone<'_>>,
  ) -> Result<(), Failed> {
    let request = std::mem::take(&mut self.request);
    release_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    let spec = RemoteUploadSpec {
      repository: self.repository,
      reader: self.reader.clone(),
      version: self.version,
      advertise: self.advertise,
      allow_fixed_reply: self.allow_fixed_reply,
      request,
      edge_room: self.edge_room,
      keepalive_ns: self.keepalive_ns,
    };
    let mut receiver = self
      .lender
      .spawn_remote_post(owner_shard, spec)
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    let first = match race_optional_client_gone(receiver.recv(), gone).await? {
      Ok(reply) => reply,
      Err(_) => return Err(Failed(Status::SERVICE_UNAVAILABLE)),
    };
    let (fixed_len, first_chunk) = match first {
      RemoteReply::FixedLen(len) => {
        let effective = self.allow_fixed_reply.then_some(len).flatten();
        if effective.is_some() && self.is_fetch {
          record_direct_pack_remote_fixed_len_hit();
        }
        (effective, None)
      }
      RemoteReply::Failed(failed) => return Err(failed),
      RemoteReply::Chunk(bytes, more) => (None, Some((bytes, more))),
    };
    self.fixed_len = fixed_len;
    self.cached = CachedReply::Remote {
      receiver,
      fixed_len,
      first_chunk,
      started: false,
    };
    Ok(())
  }

  /// Pulls the next `(bytes, more)` frame from a `CachedReply::Remote` receiver, raced against
  /// `gone` so peer disconnect drops the receiver and terminates the owner task cleanly.
  async fn recv_remote_chunk(
    receiver: &mut slates_rt::sync::ChannelReceiver<RemoteReply>,
    first_chunk: &mut Option<(Vec<u8>, bool)>,
    started: &mut bool,
    gone: Option<ClientGone<'_>>,
  ) -> Result<(Vec<u8>, bool), Failed> {
    *started = true;
    if let Some(chunk) = first_chunk.take() {
      return Ok(chunk);
    }
    match race_optional_client_gone(receiver.recv(), gone).await? {
      Ok(RemoteReply::Chunk(bytes, more)) => Ok((bytes, more)),
      Ok(RemoteReply::Failed(failed)) => Err(failed),
      Ok(RemoteReply::FixedLen(_)) => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
      Err(_) => Err(Failed(Status::SERVICE_UNAVAILABLE)),
    }
  }

  /// Streams one reply turn from a cached byte slice, pinned pack slot, or owner-shard channel.
  async fn reply_cached(
    &mut self,
    out: &mut Vec<u8>,
    gone: Option<ClientGone<'_>>,
  ) -> Result<bool, Failed> {
    if matches!(self.cached, CachedReply::Bytes { .. }) {
      let chunk_limit = self.cached_chunk_bytes();
      if let CachedReply::Bytes { data, sent } = &mut self.cached {
        if *sent == 0 && data.len() <= chunk_limit {
          out.append(data);
          *sent = out.len();
          return Ok(false);
        }
        let rest = data.get(*sent..).unwrap_or_default();
        let take = rest.len().min(chunk_limit);
        out.extend_from_slice(rest.get(..take).unwrap_or_default());
        *sent = sent.saturating_add(take);
        return Ok(*sent < data.len());
      }
    }
    match &mut self.cached {
      CachedReply::Pack {
        guard,
        cursor,
        chunk_bytes,
      } => {
        let taken = guard
          .copy_chunk(*cursor, *chunk_bytes, out)
          .ok_or(Failed(Status::INTERNAL_SERVER_ERROR))?;
        *cursor = cursor.saturating_add(taken);
        Ok(*cursor < guard.len())
      }
      CachedReply::Remote {
        receiver,
        first_chunk,
        started,
        ..
      } => {
        let (mut bytes, more) =
          Self::recv_remote_chunk(receiver, first_chunk, started, gone).await?;
        if out.is_empty() {
          *out = bytes;
        } else {
          out.append(&mut bytes);
        }
        Ok(more)
      }
      CachedReply::Bytes { .. } | CachedReply::None => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    }
  }

  /// Streams one cached or owner-forwarded reply turn directly to `emit` without copying through
  /// an intermediate connection `Vec<u8>` or zero-filling scratch storage.
  async fn reply_cached_into(
    &mut self,
    emit: impl FnOnce(&[u8]),
    gone: Option<ClientGone<'_>>,
  ) -> Result<bool, Failed> {
    if matches!(self.cached, CachedReply::Bytes { .. }) {
      let chunk_limit = self.cached_chunk_bytes();
      if let CachedReply::Bytes { data, sent } = &mut self.cached {
        let rest = data.get(*sent..).unwrap_or_default();
        let take = rest.len().min(chunk_limit);
        if let Some(slice) = rest.get(..take)
          && !slice.is_empty()
        {
          emit(slice);
        }
        *sent = sent.saturating_add(take);
        return Ok(*sent < data.len());
      }
    }
    match &mut self.cached {
      CachedReply::Pack {
        guard,
        cursor,
        chunk_bytes,
      } => {
        let taken = guard
          .with_chunk(*cursor, *chunk_bytes, emit)
          .ok_or(Failed(Status::INTERNAL_SERVER_ERROR))?;
        *cursor = cursor.saturating_add(taken);
        Ok(*cursor < guard.len())
      }
      CachedReply::Remote {
        receiver,
        first_chunk,
        started,
        ..
      } => {
        let (bytes, more) = Self::recv_remote_chunk(receiver, first_chunk, started, gone).await?;
        if !bytes.is_empty() {
          emit(&bytes);
        }
        Ok(more)
      }
      CachedReply::Bytes { .. } | CachedReply::None => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    }
  }

  /// Prepares any deferred partial-pack seed captured after multi-turn negotiation (`blob:limit`)
  /// before streaming the first slab.
  async fn prepare_deferred_partial_pack(
    &mut self,
    gone: Option<ClientGone<'_>>,
    strict_http_abort: bool,
  ) -> Result<Option<DirectPackSlabStep>, Failed> {
    let Some(seed) = self.partial_seed.take() else {
      return Ok(None);
    };
    let Self {
      lender,
      repository,
      generation,
      answer,
      prefetch,
      ..
    } = self;
    let Some(made) = answer.as_ref() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    let prepared = race_optional_client_gone(
      lender.prepare_partial_pack(*repository, generation.as_ref(), made, seed, prefetch),
      gone,
    )
    .await?;
    match prepared {
      Ok(_) => Ok(None),
      Err(err) => self.fail_direct_pack_slab(err, strict_http_abort),
    }
  }

  /// Attempts one parallel verified `DirectPack` or `PartialPack` slab turn, racing `BulkPool` I/O
  /// against `gone`, teeing exact framed wire bytes into `pack_capture`, accounting bytes on
  /// `generation`, and settling/aborting cleanly on completion or typed verification error.
  async fn try_direct_pack_slab(
    &mut self,
    gone: Option<ClientGone<'_>>,
    strict_http_abort: bool,
  ) -> Result<Option<DirectPackSlabStep>, Failed> {
    let _foreground = crate::vcs_store::foreground_turn();
    if let Some(aborted) = self
      .prepare_deferred_partial_pack(gone, strict_http_abort)
      .await?
    {
      return Ok(Some(aborted));
    }
    let outcome = {
      let Self {
        lender,
        answer,
        resident,
        prefetch,
        ..
      } = self;
      let Some(made) = answer.as_mut() else {
        return Err(Failed(Status::INTERNAL_SERVER_ERROR));
      };
      race_optional_client_gone(lender.next_direct_pack_slab(made, resident, prefetch), gone)
        .await?
    };
    let Some(result) = outcome else {
      return Ok(None);
    };
    self.live_started = true;
    match result {
      Ok(step) => {
        self.record_direct_slab_output(&step.bytes);
        if !step.more {
          self.finish_live_reply();
        }
        Ok(Some(step))
      }
      Err(err) => self.fail_direct_pack_slab(err, strict_http_abort),
    }
  }

  /// Tees one pre-framed `DirectPack` wire slab into `pack_capture` and accounts written bytes on
  /// `generation`. Keepalive probes are never emitted on fixed-length `DirectPack` streams.
  fn record_direct_slab_output(&mut self, bytes: &[u8]) {
    if let Some(capture) = self.pack_capture.as_mut() {
      capture.append(bytes);
    }
    if let Some(held) = self.generation.as_ref() {
      self
        .lender
        .wrote(held, u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }
    if !bytes.is_empty() {
      self.last_away = None;
      self.last_written_ns = slates_rt::futures::now_ns();
    }
  }

  /// Handles a terminal `DirectPackSlabError` (corrupt block or unanswered store): marks the pack
  /// rejected, aborts `EdgeCache` capture and releases all holds/budget, and aborts fixed-length
  /// HTTP replies cleanly via `Err(Failed(status))`.
  fn fail_direct_pack_slab(
    &mut self,
    err: DirectPackSlabError,
    strict_http_abort: bool,
  ) -> Result<Option<DirectPackSlabStep>, Failed> {
    let status = err.status();
    if let Some(pack) = self.answer.as_mut().and_then(Answer::pack_source_mut) {
      L::reject_direct_pack(pack);
    }
    self.mid_pack_failed = Some(status);
    self.finish_live_reply();
    if strict_http_abort {
      Err(Failed(status))
    } else {
      Ok(Some(DirectPackSlabStep {
        bytes: Vec::new(),
        more: false,
        _budget: None,
      }))
    }
  }

  /// Emits one pre-framed `DirectPack` wire slab to `emit`, releases its per-slab budget guard,
  /// and returns its buffer to `prefetch`'s bounded recycled slab pool when more slabs follow.
  fn emit_and_recycle_direct_slab(
    &mut self,
    mut step: DirectPackSlabStep,
    emit: impl FnOnce(&[u8]),
  ) -> bool {
    if !step.bytes.is_empty() {
      emit(&step.bytes);
    }
    let more = step.more;
    let buf = core::mem::take(&mut step.bytes);
    drop(step);
    if more && !buf.is_empty() {
      self.lender.return_direct_pack_slab(&mut self.prefetch, buf);
    }
    more
  }

  /// Appends or moves one pre-framed `DirectPack` wire slab into `out`, returning the buffer to
  /// `prefetch`'s bounded recycled slab pool when `out` was already non-empty and more slabs
  /// follow.
  fn collect_and_recycle_direct_slab(
    &mut self,
    mut step: DirectPackSlabStep,
    out: &mut Vec<u8>,
  ) -> bool {
    let more = step.more;
    if out.is_empty() {
      *out = core::mem::take(&mut step.bytes);
      drop(step);
      return more;
    }
    out.extend_from_slice(&step.bytes);
    let buf = core::mem::take(&mut step.bytes);
    drop(step);
    if more && !buf.is_empty() {
      self.lender.return_direct_pack_slab(&mut self.prefetch, buf);
    }
    more
  }

  /// Runs one live owner-shard upload-pack reply turn, preferring the parallel verified
  /// `DirectPack` fast path when eligible and falling back seamlessly to `Answer::write_within`.
  async fn reply_live(
    &mut self,
    out: &mut Vec<u8>,
    gone: Option<ClientGone<'_>>,
    strict_http_abort: bool,
  ) -> Result<bool, Failed> {
    if let Some(step) = self.try_direct_pack_slab(gone, strict_http_abort).await? {
      return Ok(self.collect_and_recycle_direct_slab(step, out));
    }
    self.reply_live_answer(out, strict_http_abort).await
  }

  /// Runs one live `Answer::write_within` turn, teeing raw framed bytes into `pack_capture` when
  /// capturing a cacheable fresh fetch and suppressing keepalive packets whenever `fixed_len` is
  /// latched.
  async fn reply_live_answer(
    &mut self,
    out: &mut Vec<u8>,
    strict_http_abort: bool,
  ) -> Result<bool, Failed> {
    let foreground = crate::vcs_store::foreground_turn();
    let target_bytes = self.live_turn_target_bytes();
    self.live_started = true;
    let Self {
      lender,
      repository,
      admission,
      answer,
      generation,
      keepalive_ns,
      resident,
      prefetch,
      reading,
      ..
    } = self;
    let Some(made) = answer.as_mut() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    let had_pack = made.pack_source().is_some();
    if let Some(pack) = made.pack_source_mut() {
      lender.prepare_pack_turn(pack, resident, prefetch).await;
    }
    let before = out.len();
    let streaming_pack = made.pack_source().is_some();
    let start = slates_rt::futures::now_ns();
    let quantum = slates_rt::futures::step_budget_ns().unwrap_or(0);
    let ceiling = slates_rt::futures::step_ceiling_ns()
      .unwrap_or(quantum)
      .min(*keepalive_ns)
      .max(quantum);
    let mut captured_seed = None;
    let step = |served: &Served<'_>, packs: &mut L::Packs| {
      let written = step_within_quantum::<L>(
        (made, served, packs),
        (admission, out, before),
        (start, quantum, ceiling, target_bytes),
        had_pack,
      );
      if !had_pack && made.pack_source().is_some() {
        captured_seed = L::take_partial_pack_seed(packs);
      }
      written
    };
    let written = match generation.as_ref() {
      Some(held) if streaming_pack => lender.lend_held_objects(held, step),
      Some(held) => lender.lend_held(held, step),
      None => lender.lend_objects(*repository, step),
    }
    .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    reading.read();
    if captured_seed.is_some() {
      self.partial_seed = captured_seed;
    }
    let (held_room, held_away, pack_failed) = self
      .finish_live_turn_prefetch(had_pack, written == Written::More)
      .await?;
    self.record_live_turn_output(out, before);
    if held_room {
      drop(foreground);
      self.wait_for_room().await?;
      return Ok(true);
    }
    if let Some(waited) = held_away {
      self.read_through_held(waited).await?;
      return Ok(true);
    }
    self.settle_live_answer_turn(pack_failed, written, strict_http_abort)
  }

  /// Kicks pack prefetch when not handing off to deferred `PartialPackParallel`, and extracts
  /// `(held_room, held_away, pack_failed)` from `self.answer`.
  async fn finish_live_turn_prefetch(
    &mut self,
    had_pack: bool,
    more: bool,
  ) -> Result<(bool, Option<slates_git::store::packed::Waited>, bool), Failed> {
    let Some(made) = self.answer.as_ref() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    if self.partial_seed.is_none()
      && let Some(pack) = made.pack_source()
    {
      self
        .lender
        .kick_pack_prefetch(pack, &self.resident, &mut self.prefetch, more)
        .await;
    }
    Ok((
      made.held().is_some(),
      made.held_away(),
      had_pack && made.refusal().is_some(),
    ))
  }

  /// Settles a non-paused `Answer::write_within` turn, aborting fixed-length replies cleanly on
  /// mid-pack store failures rather than hanging short of declared `Content-Length`.
  fn settle_live_answer_turn(
    &mut self,
    pack_failed: bool,
    written: Written,
    strict_http_abort: bool,
  ) -> Result<bool, Failed> {
    if pack_failed && self.fixed_len.is_some() {
      self.mid_pack_failed = Some(Status::SERVICE_UNAVAILABLE);
      self.finish_live_reply();
      return if strict_http_abort {
        Err(Failed(Status::SERVICE_UNAVAILABLE))
      } else {
        Ok(false)
      };
    }
    if written != Written::More {
      self.finish_live_reply();
    }
    Ok(written == Written::More)
  }

  /// Tees raw framed wire bytes from one live turn into `pack_capture`, accounts written bytes on
  /// `generation`, clears stale `last_away` state, and emits a keepalive packet when idle past
  /// `keepalive_ns` ONLY if no fixed `Content-Length` is latched (so declared `Content-Length` is
  /// never overflowed on either local or owner-side remote paths).
  fn record_live_turn_output(&mut self, out: &mut Vec<u8>, before: usize) {
    let now = slates_rt::futures::now_ns();
    // Tee only raw framed wire bytes written by `step_within_quantum` before any keepalive probe.
    if let Some(capture) = self.pack_capture.as_mut()
      && let Some(fresh) = out.get(before..)
    {
      capture.append(fresh);
    }
    if let Some(held) = self.generation.as_ref() {
      self.lender.wrote(
        held,
        u64::try_from(out.len().saturating_sub(before)).unwrap_or(u64::MAX),
      );
    }
    if out.len() > before {
      self.last_away = None;
    }
    let allow_keepalive = self.fixed_len.is_none();
    let wrote_keepalive = allow_keepalive
      && now.saturating_sub(self.last_written_ns) >= self.keepalive_ns
      && self
        .answer
        .as_mut()
        .is_some_and(|made| made.write_keepalive(out));
    if out.len() > before || wrote_keepalive {
      self.last_written_ns = now;
    }
  }

  /// Releases buffers, settles pack cache capture, drops generation/fetch holds, and logs any
  /// upload-pack refusal once a live reply completes.
  fn finish_live_reply(&mut self) {
    let refusal = self.answer.as_ref().and_then(Answer::refusal);
    let succeeded = refusal.is_none() && self.mid_pack_failed.is_none();
    settle_pack_capture(&mut self.pack_capture, succeeded);
    release_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    self.partial_seed = None;
    self.lender.release_pack_prefetch(&mut self.prefetch);
    self.lender.let_go_finished(
      self.repository,
      &mut self.resident,
      self.generation.is_some(),
    );
    self.generation = None;
    self.fetch_turn = None;
    if let Some(refusal) = refusal {
      slates_machine::log_line!(
        "slates-server: a git fetch of repository {:?} was answered refused: {refusal:?}",
        self.repository
      );
      let _ = crate::state::with_state_counted(|state| state.count(UPLOAD_REFUSED, 1));
    } else if let Some(status) = self.mid_pack_failed {
      slates_machine::log_line!(
        "slates-server: a git DirectPack fetch of repository {:?} failed mid-pack ({status:?})",
        self.repository
      );
      let _ = crate::state::with_state_counted(|state| state.count(UPLOAD_REFUSED, 1));
    }
  }
}

/// Finalizes or aborts an active pack capture once the live upload completes.
fn settle_pack_capture(capture: &mut Option<super::cache::PackWriteGuard>, succeeded: bool) {
  if let Some(mut guard) = capture.take() {
    if succeeded {
      let _ = guard.finish();
    } else {
      guard.abort();
    }
  }
}

/// Returns `true` when `step_within_quantum` must exit immediately after one `write_within` unit.
fn should_stop_quantum_step<L: StoreLender>(
  made: &Answer<<L::Packs as PackSource>::Pack>,
  written: Written,
  had_pack: bool,
  quantum: u64,
) -> bool {
  written != Written::More
    || made.held().is_some()
    || made.held_away().is_some()
    || made.pack_source().is_some_and(L::pack_waiting)
    || (!had_pack && made.pack_source().is_some())
    || quantum == 0
}

/// Drives `made.write_within` inside one shard lend until `out` reaches `target_bytes`
/// (`cached_chunk_bytes`), one shard quantum elapses while another task waits on the shard (so
/// accept loops and sibling requests are never starved), `ceiling` elapses, or the answer
/// ends/pauses for room or a let-go window (A-783 pacing, matching `vcs_http/hg.rs`).
fn step_within_quantum<L: StoreLender>(
  (made, served, packs): (
    &mut Answer<<L::Packs as PackSource>::Pack>,
    &Served<'_>,
    &mut L::Packs,
  ),
  (admission, out, before): (&mut Admission, &mut Vec<u8>, usize),
  (start, quantum, ceiling, target_bytes): (u64, u64, u64, usize),
  had_pack: bool,
) -> Written {
  let _waiting = crate::vcs_store::WaitingScope::enter(served.repository);
  loop {
    let left = target_bytes.saturating_sub(out.len().saturating_sub(before));
    if left == 0 {
      return Written::More;
    }
    let mut spent = packs.turn();
    let written = made.write_within(served, packs, admission, out, left, &mut spent);
    if should_stop_quantum_step::<L>(made, written, had_pack, quantum) {
      return written;
    }
    let elapsed = slates_rt::futures::now_ns().saturating_sub(start);
    if elapsed >= quantum && (slates_rt::futures::others_waiting() || elapsed >= ceiling) {
      return written;
    }
  }
}

/// Reserves room in `buffer` for `more` incoming request bytes using O(N) geometric doubling
/// clamped to `max_cap`, charging actual `Vec::capacity()` growth to `lender` against live
/// `ShardBudget` (A-948). Maintains `charged == buffer.capacity()` on both success and failure and
/// counts final budget refusals under [`UPLOAD_REQUEST_BUDGET_REFUSED`].
pub(crate) fn reserve_request_bytes<L: StoreLender>(
  lender: &mut L,
  buffer: &mut Vec<u8>,
  charged: &mut u64,
  more: usize,
  max_cap: usize,
) -> Result<(), RequestChargeRefused> {
  let Some(needed) = buffer.len().checked_add(more) else {
    count_request_budget_refused();
    return Err(RequestChargeRefused::BudgetExceeded);
  };
  if needed <= buffer.capacity() {
    return Ok(());
  }
  let prior_len = buffer.len();
  let target = buffer
    .capacity()
    .saturating_mul(2)
    .max(needed)
    .min(max_cap.max(needed));
  let grown = try_grow_charged(lender, buffer, charged, target);
  let settled = if matches!(grown, Err(RequestChargeRefused::BudgetExceeded))
    && target > needed
    && buffer.len() == prior_len
  {
    try_grow_charged(lender, buffer, charged, needed)
  } else {
    grown
  };
  if matches!(settled, Err(RequestChargeRefused::BudgetExceeded)) {
    count_request_budget_refused();
  }
  settled
}

/// Charges the capacity delta to reach `target`, reserves `buffer` to `target`, and reconciles any
/// extra capacity above `target`, rolling back cleanly on refusal or allocation failure.
fn try_grow_charged<L: StoreLender>(
  lender: &mut L,
  buffer: &mut Vec<u8>,
  charged: &mut u64,
  target: usize,
) -> Result<(), RequestChargeRefused> {
  let target_u64 = u64::try_from(target).unwrap_or(u64::MAX);
  let delta = target_u64.saturating_sub(*charged);
  lender.charge_request(delta)?;
  if buffer
    .try_reserve_exact(target.saturating_sub(buffer.len()))
    .is_err()
  {
    lender.release_request(delta);
    return Err(RequestChargeRefused::BudgetExceeded);
  }
  let next_charged = charged.saturating_add(delta);
  let actual_u64 = u64::try_from(buffer.capacity()).unwrap_or(u64::MAX);
  if actual_u64 > next_charged {
    let extra = actual_u64.saturating_sub(next_charged);
    if let Err(refused) = lender.charge_request(extra) {
      *buffer = Vec::new();
      lender.release_request(next_charged);
      *charged = 0;
      return Err(refused);
    }
    *charged = actual_u64;
  } else {
    *charged = next_charged;
  }
  Ok(())
}

/// Counts a live `ShardBudget` refusal on an upload-pack request buffer.
fn count_request_budget_refused() {
  let _ = crate::state::with_state_counted(|state| state.count(UPLOAD_REQUEST_BUDGET_REFUSED, 1));
}

/// Trims unused geometric-doubling tail capacity once a request is complete and returns the freed
/// bytes to `lender`, keeping `charged_request == request.capacity()` before answer admission
/// begins (A-948).
pub(crate) fn trim_request_buffer<L: StoreLender>(
  lender: &mut L,
  request: &mut Vec<u8>,
  charged_request: &mut u64,
) {
  if request.capacity() <= request.len() {
    return;
  }
  request.shrink_to_fit();
  let new_cap = u64::try_from(request.capacity()).unwrap_or(u64::MAX);
  if new_cap < *charged_request {
    let freed = charged_request.saturating_sub(new_cap);
    *charged_request = new_cap;
    lender.release_request(freed);
  }
}

/// Computes the link-price `(ns, bytes)` increment taught by one Git upload-pack socket write:
/// uses wall-clock excess pacing against the shard's `Exchange::cold` when available, falling back
/// to strict `Sent::waited` pacing on non-shard test lenders (A-859 / W12-D).
fn compute_git_paced<L: StoreLender>(
  pacing: &mut crate::vcs_store::upload::Pacing,
  lender: &L,
  sent: crate::vcs_store::upload::Sent,
) -> Option<(u64, u64)> {
  match lender.cold_exchange() {
    Some(cold) => pacing.sent_git(sent, slates_rt::futures::now_ns(), cold),
    None => pacing.sent(sent),
  }
}

/// Unified Git upload-pack link-price pacing path shared by local HTTP (`Upload::sent`) and SSH
/// (`UploadCommand::paced`).
pub(crate) fn pace_git_write<L: StoreLender>(
  pacing: &mut crate::vcs_store::upload::Pacing,
  lender: &mut L,
  sent: crate::vcs_store::upload::Sent,
) {
  if let Some(taught) = compute_git_paced(pacing, lender, sent) {
    lender.paced(taught);
  }
}

/// Drops buffered request bytes and returns their live shard-budget charge to `lender` (A-948).
pub(crate) fn release_request_buffer<L: StoreLender>(
  lender: &mut L,
  request: &mut Vec<u8>,
  charged_request: &mut u64,
) {
  *request = Vec::new();
  let charged = std::mem::take(charged_request);
  if charged > 0 {
    lender.release_request(charged);
  }
}

impl<L: StoreLender> Drop for Upload<L> {
  fn drop(&mut self) {
    if let Some(owner_shard) = self.remote_owner {
      self.remote_link.flush_final(&mut self.lender, owner_shard);
    }
    self.reading.read();
    self.partial_seed = None;
    self.lender.release_pack_prefetch(&mut self.prefetch);
    release_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    if !self.resident.is_empty() {
      self.lender.let_go_finished(
        self.repository,
        &mut self.resident,
        self.generation.is_some(),
      );
    }
  }
}

impl<L: StoreLender> Upload<L> {
  /// Builds the ref advertisement answer, bringing back any let-go window encountered during the
  /// initial read (A-864), pinned until the retry has read it.
  async fn advertise_answer(&mut self) -> Result<Answer<<L::Packs as PackSource>::Pack>, Failed> {
    let Self {
      lender,
      repository,
      reader,
      version,
      admission,
      ..
    } = self;
    let unavailable = Failed(Status::SERVICE_UNAVAILABLE);
    let mut last = None;
    let mut reading = crate::vcs_store::read_through::Reading::default();
    loop {
      let (made, away) = lender
        .lend((*repository, reader), |served, packs| {
          let waiting = crate::vcs_store::WaitingScope::enter(served.repository);
          let made = upload::serve_in_turns(served, *version, Asked::Advertise, packs, admission);
          let away = waiting.take().filter(|_| made.refusal().is_some());
          (made, away)
        })
        .ok_or(unavailable)?;
      reading.read();
      let Some(waited) = away.filter(|waited| last != Some(*waited)) else {
        return Ok(made);
      };
      let Some(held) = lender.bring_back(waited).await else {
        return Ok(made);
      };
      reading.hold(held);
      last = Some(waited);
    }
  }

  /// Acquires the per-repository FIFO fetch turn without holding `ForegroundTurn` (raced against
  /// `gone` so a disconnected client waiting in `take_fetch` cancels immediately), then re-checks
  /// `EdgeCache` so concurrent cold bursts immediately reuse a warm pack without rebuilding it.
  async fn acquire_fetch_turn_or_hit(
    &mut self,
    pending_capture: Option<&(super::cache_wire::PackCacheKey, usize, u64)>,
    gone: Option<ClientGone<'_>>,
  ) -> Result<bool, Failed> {
    // Serialize active pack-generating fetches per repository on this shard (FIFO) so concurrent
    // fetches finish in order with hot L1/L2 cache and bounded memory rather than lockstepping
    // hundreds of pack streams; metadata verbs (`info/refs`, `ls-refs`, `object-info`) never
    // wait here, and slow/overdue peers release the turn in `reply_overdue`.
    let turn =
      race_optional_client_gone(crate::vcs_share::turns::take_fetch(self.repository), gone).await?;
    self.fetch_turn = Some(turn);
    if let Some((key, owner_p, owner_gen)) = pending_capture
      && super::cache::partition_gen(*owner_p) == *owner_gen
      && let Some(guard) = super::cache::try_open_pack(key, *owner_p, *owner_gen)
    {
      self.fetch_turn = None;
      self.install_pack_hit(guard);
      return Ok(true);
    }
    Ok(false)
  }

  /// Builds a POST upload-pack answer, serializing active pack-generating fetches per repository
  /// (FIFO) while leaving metadata verbs (`ls-refs`, `object-info`, `bundle-uri`) unqueued.
  /// Re-checks `EdgeCache` after acquiring the FIFO turn so concurrent cold bursts immediately reuse
  /// the pack produced by the leading fetch without rebuilding it.
  async fn request_answer(
    &mut self,
    pending_capture: Option<(super::cache_wire::PackCacheKey, usize, u64)>,
    gone: Option<ClientGone<'_>>,
  ) -> Result<Option<Answer<<L::Packs as PackSource>::Pack>>, Failed> {
    let unavailable = Failed(Status::SERVICE_UNAVAILABLE);
    let is_fetch = self.is_fetch;
    // A-718: the store's versions derived and encoded before a fetch is answered; a protocol v2 command other than
    // `fetch` reads neither (goal 93, r405: `git ls-remote` after a whole push waited 29 to 54 s for them).
    if is_fetch
      && self
        .acquire_fetch_turn_or_hit(pending_capture.as_ref(), gone)
        .await?
    {
      return Ok(None);
    }
    let _foreground = crate::vcs_store::foreground_turn();
    if is_fetch {
      let unpacked = self.lender.has_unpacked_objects(self.repository);
      if needs_encode(self.version, &self.request, self.admitted, unpacked) {
        self.lender.encode(self.repository).await;
      } else {
        self.lender.derive_behind(self.repository);
      }
    }
    let Self {
      lender,
      repository,
      reader,
      version,
      admission,
      request,
      generation,
      pack_capture,
      partial_seed,
      ..
    } = self;
    let held = lender.hold(*repository, reader).ok_or(unavailable)?;
    let mut last = None;
    let mut reading = crate::vcs_store::read_through::Reading::default();
    // A-855: a negotiation run past its room is held, not answered, until the room grows (`Upload::wait_for_room`).
    let (made, captured_seed) = loop {
      let (made, away, seed) = lender
        .lend_held(&held, |served, packs| {
          let waiting = crate::vcs_store::WaitingScope::enter(served.repository);
          let made = upload::serve_in_turns(
            served,
            *version,
            Asked::Request(request.as_slice()),
            packs,
            admission,
          )
          .holding();
          let away = waiting.take().filter(|_| made.refusal().is_some());
          let seed = L::take_partial_pack_seed(packs);
          (made, away, seed)
        })
        .ok_or(unavailable)?;
      reading.read();
      let Some(waited) = away.filter(|waited| last != Some(*waited)) else {
        break (made, seed);
      };
      let Some(brought) = lender.bring_back(waited).await else {
        break (made, seed);
      };
      reading.hold(brought);
      last = Some(waited);
    };
    *partial_seed = captured_seed;
    if made.refusal().is_none()
      && let Some((key, owner_p, owner_gen)) = pending_capture
      && super::cache::partition_gen(owner_p) == owner_gen
    {
      *pack_capture = super::cache::try_begin_pack(&key, owner_p, owner_gen);
    }
    *generation = Some(held);
    Ok(Some(made))
  }

  /// A turn of an answer held for a let-go window its read met before its pack (A-864's readers; main 01a20182's r52):
  /// the window brought back and pinned until the next turn reads it;
  /// when the negotiation paused in place, resumes it without restarting; otherwise rebuilds the
  /// answer over the same generation passing over what it wrote ([`Answer::skip_written`]), counted
  /// [`READ_THROUGH_AGAIN`].
  async fn read_through_held(
    &mut self,
    waited: slates_git::store::packed::Waited,
  ) -> Result<(), Failed> {
    let Self {
      lender,
      version,
      request,
      answer,
      generation,
      admitted,
      admission,
      reading,
      last_away,
      ..
    } = self;
    let Some(made) = answer.as_mut() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    let Some(held) = generation.as_ref() else {
      made.give_up();
      return Ok(());
    };
    // The window brought back, pinned until the answer made again below (or next turn on resume) has read it.
    let brought = if *last_away == Some(waited) {
      None
    } else {
      lender.bring_back(waited).await
    };
    let Some(held_reading) = brought else {
      made.give_up();
      return Ok(());
    };
    *last_away = Some(waited);
    if made.resume_away() {
      reading.hold(held_reading);
      return Ok(());
    }
    let skip = made.written();
    let mut again_room = Admission::new(*admitted);
    let again = lender
      .lend_held(held, |served, packs| {
        let _waiting = crate::vcs_store::WaitingScope::enter(served.repository);
        upload::serve_in_turns(
          served,
          *version,
          Asked::Request(request.as_slice()),
          packs,
          &mut again_room,
        )
        .holding()
        .skip_written(skip)
      })
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    *made = again;
    *admission = again_room;
    let _ = crate::state::with_state_counted(|state| state.count(READ_THROUGH_AGAIN, 1));
    Ok(())
  }

  /// A turn of an answer held past its room (A-855, main's ruling of 2026-11-21: a refusal costs time, never an
  /// answer). Where the repository's shard can give more room than the answer was made within, it is made again within
  /// it over the same generation, passing over what it wrote, which the answer made again writes alike byte for byte
  /// (`Answer::skip_written`), and counted [`ANSWERED_AGAIN`]; where it cannot yet, the turn waits a keepalive's interval
  /// (the next turn writes git's keepalive), at most [`ROOM_PATIENCE_NS`] in all since it was held, past which the
  /// refusal is answered as it was before (`Answer::give_up`).
  async fn wait_for_room(&mut self) -> Result<(), Failed> {
    let Self {
      lender,
      repository,
      version,
      admission,
      request,
      answer,
      generation,
      keepalive_ns,
      admitted,
      held_since,
      room_patience_ns,
      fetch_turn,
      ..
    } = self;
    let unavailable = Failed(Status::SERVICE_UNAVAILABLE);
    let Some(made) = answer.as_mut() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    let now = slates_rt::futures::now_ns();
    let room = lender.room(*repository).unwrap_or(0);
    if room > *admitted
      && let Some(held) = generation.as_ref()
    {
      let skip = made.written();
      let mut wider = Admission::new(room);
      let again = lender
        .lend_held(held, |served, packs| {
          let _waiting = crate::vcs_store::WaitingScope::enter(served.repository);
          upload::serve_in_turns(
            served,
            *version,
            Asked::Request(request.as_slice()),
            packs,
            &mut wider,
          )
          .holding()
          .skip_written(skip)
        })
        .ok_or(unavailable)?;
      *made = again;
      *admission = wider;
      *admitted = room;
      *held_since = None;
      let _ = crate::state::with_state_counted(|state| state.count(ANSWERED_AGAIN, 1));
      return Ok(());
    }
    let since = *held_since.get_or_insert(now);
    let waited = now.saturating_sub(since);
    if waited >= *room_patience_ns {
      made.give_up();
      return Ok(());
    }
    // Release the fetch turn while sleeping for shard room so a smaller fetch on this repository
    // can make progress instead of waiting behind this sleep.
    *fetch_turn = None;
    // A sleep the runtime refuses (no timer here) ends the wait early: the next turn asks again.
    let _ =
      slates_rt::futures::sleep((*keepalive_ns).min(room_patience_ns.saturating_sub(waited))).await;
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use slates_db::HostId;
  use slates_db::catalog::{RepositoryPolicy, RepositoryRecord, VcsTool};
  use slates_git::object_name::ObjectFormat;
  use slates_git::pktline::{self, Packet};
  use slates_git::upload::{PackPlan, PackRefused};
  use slates_vcs::ContentStore;

  #[derive(Clone, Copy, Debug)]
  struct NoPacks;

  impl PackSource for NoPacks {
    type Pack = ();

    fn begin(
      &mut self,
      _served: &Served<'_>,
      _plan: &PackPlan<'_>,
      _admission: &mut Admission,
    ) -> Result<(), PackRefused> {
      Err(PackRefused::PastAdmission(slates_git::PastAdmission {
        asked: 1,
        left: 0,
      }))
    }

    fn write(
      &mut self,
      _served: &Served<'_>,
      _pack: &mut (),
      _admission: &mut Admission,
      _out: &mut Vec<u8>,
      _room: usize,
    ) -> Result<bool, PackRefused> {
      Err(PackRefused::PastAdmission(slates_git::PastAdmission {
        asked: 1,
        left: 0,
      }))
    }
  }

  #[derive(Clone)]
  struct MockLender {
    accept_remote: bool,
    delivered: Vec<(u16, u64, u64)>,
    local_taught: Vec<(u64, u64)>,
  }

  impl MockLender {
    fn new(accept_remote: bool) -> Self {
      Self {
        accept_remote,
        delivered: Vec::new(),
        local_taught: Vec::new(),
      }
    }
  }

  impl StoreLender for MockLender {
    type Packs = NoPacks;
    type Hold = ();

    fn holds(&self, _id: RepositoryId) -> bool {
      true
    }

    fn room(&mut self, _repository: RepositoryId) -> Option<u64> {
      Some(1 << 20)
    }

    fn lend<R>(
      &mut self,
      _asked: (RepositoryId, &Principal),
      step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
    ) -> Option<R> {
      let repo = slates_git::store::Repository::new(ObjectFormat::Sha1);
      let store = ContentStore::new(1 << 20, 4096).unwrap();
      let served = Served {
        repository: &repo,
        store: &store,
        refs: &[],
        head: b"refs/heads/main",
      };
      Some(step(&served, &mut NoPacks))
    }

    fn lend_objects<R>(
      &mut self,
      id: RepositoryId,
      step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
    ) -> Option<R> {
      self.lend(
        (
          id,
          &Principal::Uid {
            host: HostId(0),
            uid: 1,
          },
        ),
        step,
      )
    }

    fn hold(&mut self, _id: RepositoryId, _reader: &Principal) -> Option<Self::Hold> {
      Some(())
    }

    fn lend_held<R>(
      &mut self,
      _hold: &Self::Hold,
      step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
    ) -> Option<R> {
      self.lend_objects(RepositoryId { bytes: [1; 16] }, step)
    }

    fn paced(&mut self, taught: (u64, u64)) {
      self.local_taught.push(taught);
    }

    fn paced_remote(&mut self, owner_shard: u16, taught: (u64, u64)) -> bool {
      if !self.accept_remote {
        return false;
      }
      self.delivered.push((owner_shard, taught.0, taught.1));
      true
    }
  }

  fn assert_batch_initial_and_warmed(
    batch: &mut RemoteLinkBatch,
    lender: &mut MockLender,
    owner_shard: u16,
  ) {
    use crate::vcs_store::upload::{LINK_LEARNED_FROM, SO_SNDBUF_CEILING};
    assert_eq!(batch.state, RemoteLinkState::Initial);
    batch.record((10_000, LINK_LEARNED_FROM - 1));
    batch.flush_if_ready(lender, owner_shard);
    assert!(lender.delivered.is_empty(), "< 1 MiB holds in Initial");
    batch.record((500, 1));
    batch.flush_if_ready(lender, owner_shard);
    assert_eq!(
      lender.delivered,
      vec![(owner_shard, 10_500, LINK_LEARNED_FROM)]
    );
    assert_eq!(
      (batch.state, batch.ns, batch.bytes),
      (RemoteLinkState::Warmed, 0, 0)
    );
    batch.record((1_000, LINK_LEARNED_FROM));
    batch.flush_if_ready(lender, owner_shard);
    batch.record((2_000, 2 * LINK_LEARNED_FROM));
    batch.flush_if_ready(lender, owner_shard);
    assert_eq!(lender.delivered.len(), 1, "3 MiB coalesces in Warmed");
    batch.record((3_000, SO_SNDBUF_CEILING - 3 * LINK_LEARNED_FROM));
    batch.flush_if_ready(lender, owner_shard);
    assert_eq!(
      lender.delivered.last().copied(),
      Some((owner_shard, 6_000, SO_SNDBUF_CEILING))
    );
    assert_eq!((batch.ns, batch.bytes), (0, 0));
  }

  fn assert_batch_control_full_and_flush_final(
    batch: &mut RemoteLinkBatch,
    lender: &mut MockLender,
    owner_shard: u16,
  ) {
    use crate::vcs_store::upload::{LINK_LEARNED_FROM, SO_SNDBUF_CEILING};
    lender.accept_remote = false;
    batch.record((4_000, SO_SNDBUF_CEILING));
    batch.flush_if_ready(lender, owner_shard);
    assert_eq!(lender.delivered.len(), 2, "ControlFull must not drop batch");
    assert_eq!((batch.ns, batch.bytes), (4_000, SO_SNDBUF_CEILING));
    batch.record((1_000, LINK_LEARNED_FROM));
    lender.accept_remote = true;
    batch.flush_if_ready(lender, owner_shard);
    assert_eq!(
      lender.delivered.last().copied(),
      Some((owner_shard, 5_000, SO_SNDBUF_CEILING + LINK_LEARNED_FROM))
    );
    assert_eq!((batch.ns, batch.bytes), (0, 0));
    batch.record((777, 512 << 10));
    batch.flush_if_ready(lender, owner_shard);
    assert_eq!(
      lender.delivered.len(),
      3,
      "512 KiB tail waits for flush_final"
    );
    batch.flush_final(lender, owner_shard);
    assert_eq!(
      lender.delivered.last().copied(),
      Some((owner_shard, 777, 512 << 10))
    );
    batch.flush_final(lender, owner_shard);
    assert_eq!(
      lender.delivered.len(),
      4,
      "repeated flush_final must not double-teach"
    );
  }

  /// W12-D R4 P3 #2: `RemoteLinkBatch` flushes at `Initial` (1 MiB `LINK_LEARNED_FROM`),
  /// coalesces in `Warmed` up to 4 MiB (`SO_SNDBUF_CEILING`), retains without zeroing or
  /// double-teaching when `paced_remote()` returns `false` (`ControlFull`), and delivers
  /// remaining tail bytes once on `flush_final`.
  #[test]
  fn remote_link_batch_initial_warmed_control_full_and_flush_final() {
    let owner_shard = 3u16;
    let mut lender = MockLender::new(true);
    let mut batch = RemoteLinkBatch::default();
    assert_batch_initial_and_warmed(&mut batch, &mut lender, owner_shard);
    assert_batch_control_full_and_flush_final(&mut batch, &mut lender, owner_shard);
  }

  fn dummy_repo() -> RepositoryRecord {
    RepositoryRecord {
      index_bits: 0,
      id: RepositoryId { bytes: [1; 16] },
      name: "r4-teaches-link.git".to_owned(),
      tool: VcsTool::Git,
      format: slates_db::catalog::ObjectFormat::Sha1,
      default_branch: Some("main".to_owned()),
      owner: Principal::Uid {
        host: HostId(0),
        uid: 1,
      },
      policy: RepositoryPolicy::default(),
    }
  }

  fn pkt_command(cmd: &[u8]) -> Vec<u8> {
    let mut req = Vec::new();
    pktline::write(Packet::Data(cmd), &mut req).unwrap();
    pktline::write(Packet::Delim, &mut req).unwrap();
    pktline::write(Packet::Flush, &mut req).unwrap();
    req
  }

  fn ready<F: std::future::Future>(future: F) -> F::Output {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(future).poll(&mut context) {
      std::task::Poll::Ready(value) => value,
      std::task::Poll::Pending => panic!("MockLender upload steps answer synchronously"),
    }
  }

  /// Drives `ex` through real `Exchange::body` + `Exchange::body_end` request intake/latching and
  /// drains `Exchange::reply` so `finish_live_reply` releases `ex.request`, returning
  /// `(teaches_before_reply, teaches_after_reply)`.
  fn drive_owner_post_and_reply(ex: &mut Upload<MockLender>, req: &[u8]) -> (bool, bool) {
    ready(Exchange::body(ex, req)).unwrap();
    ready(Exchange::body_end(ex, ClientGone::never())).unwrap();
    assert!(ex.answer.is_some(), "body_end must produce a live answer");
    assert!(!ex.request.is_empty(), "request retained until reply ends");
    let before = ex.teaches_link();
    let mut out = Vec::new();
    while ready(Exchange::reply(ex, &mut out, ClientGone::never())).unwrap() {}
    assert!(
      ex.request.is_empty(),
      "finish_live_reply must release request buffer at end of reply"
    );
    (before, ex.teaches_link())
  }

  /// W12-D R4 P4 #1 + R5 P4 #2: driving `Upload` through real `Exchange::body`,
  /// `Exchange::body_end`, and `Exchange::reply` on the owner shard (`CachedReply::None`) must
  /// latch `teaches_link() == false` for non-fetch v2 commands (`ls-refs`, `object-info`) and
  /// `true` for `fetch`, both before and after `finish_live_reply` clears `self.request`.
  #[test]
  fn teaches_link_gates_owner_cached_none_on_fetch_even_after_request_cleared() {
    let repo = dummy_repo();
    let owner = Principal::Uid {
      host: HostId(0),
      uid: 1,
    };
    let start = Start {
      repository: &repo,
      principal: &owner,
      service: Service::UploadPack,
      version: Version::V2,
      advertise: false,
      allow_fixed_reply: true,
    };
    let waited = crate::vcs_store::upload::Sent {
      bytes: 2 << 20,
      ns: 100_000,
      waited: true,
    };

    for non_fetch in [
      b"command=ls-refs\n".as_slice(),
      b"command=object-info\n".as_slice(),
    ] {
      let req = pkt_command(non_fetch);
      let mut services = UploadServices::new(MockLender::new(true), 256 << 10, 5_000_000_000);
      let mut ex = services.start(&start).unwrap();
      assert_eq!(
        drive_owner_post_and_reply(&mut ex, &req),
        (false, false),
        "owner non-fetch must not teach link before or after finish_live_reply"
      );
      Exchange::sent(&mut ex, waited);
      assert!(ex.lender.local_taught.is_empty());
    }

    let fetch_req = pkt_command(b"command=fetch\n");
    let mut services = UploadServices::new(MockLender::new(true), 256 << 10, 5_000_000_000);
    let mut ex = services.start(&start).unwrap();
    assert_eq!(
      drive_owner_post_and_reply(&mut ex, &fetch_req),
      (true, true),
      "owner fetch must teach link before and after finish_live_reply"
    );
    Exchange::sent(&mut ex, waited);
    assert_eq!(ex.lender.local_taught, vec![(100_000, 2 << 20)]);
  }
}
