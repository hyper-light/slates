//! A repository's store lent to git's upload-pack from its owner shard's map (A-682; A-625 part 3's [`StoreLender`] over
//! A-662's map; §4.17.2 "A fetch" and "Transports" items 1 and 2; §4.17.1 "Policy").
//!
//! **What is lent.** upload-pack (`slates_git::upload`, A-640) answers from a [`Served`]: A-614's store, the content it
//! is kept in, the refs a client may see and the branch `HEAD` names. [`ShardStores`] lends them from the shard's map
//! ([`super::VcsStores`]) afresh for each step of an answer, so a shard's state is never held across a wait (A-640 part
//! 2). The content store is lent the room the shard's budget admits for the step's reads and set back after it, as every
//! read of the map is (`super::lent_to_read`): upload-pack lists a tree, a tag or a commit within that room. A store the
//! map does not hold here (another shard's, one a recovery could not make again, another tool's) is not lent, and each
//! edge answers as it answers a service not served.
//!
//! **The refs, read by the asker's rights.** The step that answers a request ([`StoreLender::lend`]) reads the
//! repository's names from the partition's register as it runs. Each name binds a green, which is a git ref (§4.17.1's
//! terms: "each ref (`refs/heads/*`, `refs/tags/*` and every other ref)"), by git's push's rule (`crate::git_push`'s
//! `ref_of`, A-654), so both services see one ref a name: a short name `N` is `refs/heads/N`, a name under `refs/` is
//! itself, and a name beginning `refs/heads/` is no ref, since its ref is another name's, so names and refs map one to
//! one. A name that makes no ref git can carry (git's `check_refname_format`: a space, a `..`, a control byte) is no
//! ref either, since protocol v2's lines refuse one and a single such name would refuse every `ls-refs`. A ref is lent
//! only to a reader the repository's policy lets read it, hidden as git's push hides one from its pusher
//! (`crate::git_push`'s `PolicyHidden`: A-622's `Read`, git's `transfer.hideRefs` precedence, a ref no rule speaks to
//! the owner's alone), so a hidden ref is neither advertised nor wanted by name (`want-ref`, `deepen-not`). `HEAD` names
//! the repository's default branch by the same rule, and reads as unborn to a reader that may not read that branch,
//! since its target is looked up among the refs lent. The refs are lent in name order, as upload-pack reads them.
//!
//! **A pack's steps read no refs.** After the request's step, an answer's steps hand the store to the pack's source
//! alone, which names what it sends by position (`slates_git::upload::Answer::write`), so they are lent the objects
//! alone ([`StoreLender::lend_objects`]): a step costs its room and one packet whatever the repository's refs (A-640's
//! bound), never a walk of the register.
//!
//! **The pack** ([`ShardPacks`]) is A-639's stream from the store's fragments (`slates_git::upload::Fragments`, A-653),
//! each turn on the shard's clock (§4.3), within the step quantum the shard keeps now (`DaemonConfig::step_quantum_ns`),
//! at the owner's exchange ([`exchange`]).
//!
//! **Owed** (GAPS' §4.17 entry). The objects a hidden ref alone reaches stay fetchable by their ids: slates-git's
//! negotiation answers a want of any object the store holds (`negotiation::Refusal::NotOurs` names one it lacks), so
//! hiding them is slates-git's hidden refs, owed there. A repository with no default branch, or one whose default
//! branch is no ref, is not lent, since slates-git's answers always name `HEAD`'s branch (no verb records none today;
//! `Op::RepositoryDefaultSet` can). The exchange is §4.11's at neutral until the live memory-pressure and load signals
//! move it, as the codec policy's are.

use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord};
use slates_git::Admission;
use slates_git::receive::HiddenRefs;
use slates_git::store::learn::{Clock, Exchange};
use slates_git::store::{NamedRef, UploadCounters};
use slates_git::upload::{Fragments, PackPlan, PackRefused, PackSource, Served, Streamed};
use slates_vcs::Work;

use crate::git_push::{PolicyHidden, ref_of};
use crate::state::ShardState;
use crate::vcs_http::git::StoreLender;

pub(crate) mod pack_table;
pub(crate) mod parallel_partial;

pub(crate) use parallel_partial::PartialPackSeed;

// Its clone over protocol v2 serves the made commits' tests too (`super::commits`, A-664 part 3).
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
std::thread_local! {
  /// Tests only (A-855): the rooms [`ShardStores::room`] answers on this shard's thread before the shard's own, first
  /// first, so a test makes a fetch's room short and then grow as other works ending would.
  pub(crate) static ROOMS: std::cell::RefCell<std::collections::VecDeque<u64>> =
    const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

/// The lender of this shard's stores to upload-pack (the module doc): the HTTP edge's, and the SSH site's once the
/// daemon starts its edge. It holds nothing; each step borrows the shard's state for its own length.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShardStores;

impl StoreLender for ShardStores {
  type Packs = ShardPacks;

  fn holds(&self, id: RepositoryId) -> bool {
    crate::state::with_state_counted(|state| lendable(state, id).is_some()).unwrap_or(false)
  }

  /// Derived: the room repository `id`'s works are admitted on this shard (`crate::vcs_share::room`, A-724), as a
  /// push's.
  fn room(&mut self, id: RepositoryId) -> Option<u64> {
    #[cfg(test)]
    if let Some(room) = ROOMS.with(|rooms| rooms.borrow_mut().pop_front()) {
      return Some(room);
    }
    crate::state::with_state_counted(|state| crate::vcs_share::room(state, id).bytes)
  }

  fn charge_request(
    &mut self,
    bytes: u64,
  ) -> Result<(), crate::vcs_http::git::upload::RequestChargeRefused> {
    if bytes == 0 {
      return Ok(());
    }
    match crate::state::with_state_counted(|state| state.store.grow(bytes)) {
      Some(Ok(_)) => Ok(()),
      Some(Err(_)) => Err(crate::vcs_http::git::upload::RequestChargeRefused::BudgetExceeded),
      None => Err(crate::vcs_http::git::upload::RequestChargeRefused::StateUnlent),
    }
  }

  fn release_request(&mut self, bytes: u64) {
    if bytes == 0 {
      return;
    }
    if crate::state::with_state_counted(|state| {
      state
        .store
        .budget
        .release(slates_mem::budget::Reservation { bytes });
    })
    .is_none()
    {
      slates_machine::log_line!(
        "slates-server: ShardStores::release_request could not release {bytes} bytes: shard state \
         is not lent on this thread"
      );
    }
  }

  fn lend<R>(
    &mut self,
    (id, reader): (RepositoryId, &Principal),
    step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
  ) -> Option<R> {
    crate::state::with_state_counted(|state| lend_on(state, (id, Some(reader)), step)).flatten()
  }

  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
  ) -> Option<R> {
    crate::state::with_state_counted(|state| lend_on(state, (id, None), step)).flatten()
  }

  type Hold = GitGeneration;

  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<GitGeneration> {
    crate::state::with_state_counted(|state| hold_in(state, id, reader)).flatten()
  }

  fn lend_held<R>(
    &mut self,
    hold: &GitGeneration,
    step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
  ) -> Option<R> {
    crate::state::with_state_counted(|state| lend_held_in(state, hold, step)).flatten()
  }

  fn lend_held_objects<R>(
    &mut self,
    hold: &GitGeneration,
    step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
  ) -> Option<R> {
    crate::state::with_state_counted(|state| lend_held_with_refs(state, hold, false, step))
      .flatten()
  }

  fn wrote(&mut self, hold: &GitGeneration, bytes: u64) {
    hold.written.set(hold.written.get().saturating_add(bytes));
    if bytes > 0 {
      let _ = crate::state::with_state_counted(|state| state.count(WRITTEN, bytes));
    }
  }

  fn pack_reads(pack: &Streamed) -> crate::vcs_http::git::upload::PackReads {
    let (next, stopped) = pack.pack_reads();
    crate::vcs_http::git::upload::PackReads { next, stopped }
  }

  fn pack_waiting(pack: &Streamed) -> bool {
    pack.is_waiting()
  }

  fn direct_pack_len(pack: &Streamed) -> Option<u64> {
    pack
      .direct_pack_cursor()
      .filter(|cursor| cursor.offset == 0)
      .map(|cursor| cursor.len)
  }

  fn take_partial_pack_seed(packs: &mut ShardPacks) -> Option<PartialPackSeed> {
    packs.partial_seed.take().map(|seed| *seed)
  }

  async fn prepare_partial_pack(
    &mut self,
    repository: RepositoryId,
    hold: Option<&GitGeneration>,
    made: &slates_git::upload::Answer<Streamed>,
    seed: PartialPackSeed,
    prefetch: &mut PackPrefetch,
  ) -> Result<Option<u64>, crate::vcs_http::git::upload::DirectPackSlabError> {
    let Some(wire_spec) = made.pack_start_wire_spec() else {
      return Ok(None);
    };
    let head = wire_spec.0.to_vec();
    let band_packet_cap = wire_spec.1;
    let stream = parallel_partial::try_start_partial_pack_parallel(
      repository,
      &seed,
      (head.as_slice(), band_packet_cap),
      |visit| {
        let step = |served: &Served<'_>, _packs: &mut ShardPacks| {
          visit(served.repository, served.store);
        };
        let _ = match hold {
          Some(held) => self.lend_held_objects(held, step),
          None => self.lend_objects(repository, step),
        };
      },
    )
    .await?;
    let Some(stream) = stream else {
      return Ok(None);
    };
    let output_pack_len = stream.output_pack_len();
    prefetch.partial_stream = Some(stream);
    Ok(Some(output_pack_len))
  }

  async fn next_direct_pack_slab(
    &mut self,
    made: &mut slates_git::upload::Answer<Streamed>,
    resident: &mut crate::vcs_http::git::upload::Resident,
    prefetch: &mut PackPrefetch,
  ) -> Option<
    Result<
      crate::vcs_http::git::upload::DirectPackSlabStep,
      crate::vcs_http::git::upload::DirectPackSlabError,
    >,
  > {
    next_direct_pack_parallel_slab(made, resident, prefetch).await
  }

  fn return_direct_pack_slab(&mut self, prefetch: &mut PackPrefetch, buf: Vec<u8>) {
    if let Some(stream) = prefetch.direct_stream.as_mut() {
      stream.recycle_slab(buf);
    }
  }

  fn reject_direct_pack(pack: &mut Streamed) {
    pack.reject_direct_window();
  }

  async fn prepare_pack_turn(
    &mut self,
    pack: &mut Streamed,
    resident: &mut crate::vcs_http::git::upload::Resident,
    prefetch: &mut PackPrefetch,
  ) {
    let _foreground = super::foreground_turn();
    if let Some(cursor) = pack.direct_pack_cursor() {
      prepare_direct_pack_turn(pack, resident, prefetch, cursor).await;
      return;
    }
    let reads = Self::pack_reads(pack);
    if reads.next.is_none() && reads.stopped.is_none() {
      return;
    }
    prepare_path_b_turn(reads, resident, prefetch).await;
  }

  async fn kick_pack_prefetch(
    &mut self,
    pack: &Streamed,
    resident: &crate::vcs_http::git::upload::Resident,
    prefetch: &mut PackPrefetch,
    more: bool,
  ) {
    prefetch.reconcile_handed(pack.direct_window_queued_bytes());
    if !more {
      return;
    }
    let _foreground = super::foreground_turn();
    if let Some(cursor) = pack.direct_pack_cursor() {
      kick_direct_pack_prefetch(pack, prefetch, cursor).await;
      return;
    }
    kick_path_b_prefetch(pack, resident, prefetch).await;
  }

  fn release_pack_prefetch(&mut self, prefetch: &mut PackPrefetch) {
    prefetch.clear();
  }

  async fn read_ahead(
    &mut self,
    reads: crate::vcs_http::git::upload::PackReads,
    resident: &mut crate::vcs_http::git::upload::Resident,
  ) {
    let _foreground = super::foreground_turn();
    read_ahead(reads, resident).await;
  }

  async fn bring_back(
    &mut self,
    waited: slates_git::store::packed::Waited,
  ) -> Option<super::read_through::Reading> {
    let _foreground = super::foreground_turn();
    bring_back_window_within(waited)
      .await
      .ok()
      .map(super::read_through::Reading::of)
  }

  fn let_go_behind(
    &mut self,
    resident: &mut crate::vcs_http::git::upload::Resident,
    next: Option<slates_git::store::packed::Waited>,
  ) {
    let _ = crate::state::with_state_counted(|state| let_go_behind(state, resident, next));
  }

  fn let_go_finished(
    &mut self,
    id: RepositoryId,
    resident: &mut crate::vcs_http::git::upload::Resident,
    generation_held: bool,
  ) {
    if resident.is_empty() {
      return;
    }
    let own_fetches = u64::from(generation_held);
    let _ = crate::state::with_state_counted(|state| {
      if super::other_works_live(state, id, 0, own_fetches) {
        resident.clear();
      } else {
        let_go_behind(state, resident, None);
      }
    });
  }

  fn paced(&mut self, taught: (u64, u64)) {
    let _ = crate::state::with_state_counted(|state| learn_link(state, taught));
  }

  fn paced_remote(&mut self, owner_shard: u16, taught: (u64, u64)) -> bool {
    if taught.1 == 0 {
      return true;
    }
    let task = slates_rt::task::SpawnRequest::new(
      Box::pin(async move {
        let _ = crate::state::with_state_counted(|state| learn_link(state, taught));
      }),
      None,
    );
    slates_rt::registry::send_control(
      owner_shard,
      slates_rt::control::Control::Spawn(Box::new(task)),
    )
    .is_ok()
  }

  fn cold_exchange(&self) -> Option<Exchange> {
    crate::state::with_state(|state| Exchange::cold(state.config.git_rates))
  }

  /// A-718: every version of repository `id` encoded as its fragments and kept, a turn at a time, before a fetch's answer
  /// is made, so the answer copies them rather than searching its objects for deltas ([`super::git_encode`]); waited for
  /// at most one liveness window, past which the answer begins and a task finishes the encoding behind it. First (A-614
  /// amended), every version admitted with no walk has its sets derived, a turn at a time ([`super::git_derive`]), waited
  /// for whole: the answer is made from them.
  async fn encode(&mut self, id: RepositoryId) {
    let _foreground = super::foreground_turn();
    // A-864 piece 2: the answer's own reads are brought back a turn ahead (`read_ahead`); its encoding's packs, where
    // one is due, by the encoding (`git_encode::encode_within`).
    // A-614 amended: the sets of versions admitted with no walk derived first, which the answer and the encoding read.
    super::git_derive::derive_for_read(id).await;
    super::git_encode::encode_for_fetch(id).await;
  }

  fn has_unpacked_objects(&self, id: RepositoryId) -> bool {
    crate::state::with_state_counted(|state| {
      state
        .vcs_stores
        .git_ref(id)
        .is_some_and(|(_, store)| store.repository.has_unpacked_objects())
    })
    .unwrap_or(false)
  }

  fn derive_behind(&mut self, id: RepositoryId) {
    let _ = crate::state::with_state_counted(|state| {
      super::git_derive::derive_behind(state, id);
    });
  }

  fn publish_ref_snapshot(
    &mut self,
    id: RepositoryId,
  ) -> Option<(usize, u64, crate::vcs_http::git::cache_wire::RefSnapshot)> {
    publish_ref_snapshot_for(id)
  }

  fn spawn_remote_post(
    &mut self,
    owner_shard: u16,
    spec: crate::vcs_http::git::upload::RemoteUploadSpec,
  ) -> Option<slates_rt::sync::ChannelReceiver<crate::vcs_http::git::upload::RemoteReply>> {
    spawn_remote_upload(owner_shard, spec)
  }
}

/// Spawns a live upload-pack exchange on `owner_shard` for a cache-miss request received on a
/// non-owner shard, streaming framed reply chunks over a single-slot bounded channel (one queued
/// chunk on the channel while the accepting shard flushes the current chunk to TCP, matching every
/// other cross-shard stream pipe in the server).
fn spawn_remote_upload(
  owner_shard: u16,
  spec: crate::vcs_http::git::upload::RemoteUploadSpec,
) -> Option<slates_rt::sync::ChannelReceiver<crate::vcs_http::git::upload::RemoteReply>> {
  let (sender, receiver) = slates_rt::sync::channel(1).ok()?;
  let task = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      if let Ok(child) = slates_rt::futures::spawn(run_remote_upload_on_owner(spec, sender)) {
        let _ = slates_rt::futures::detach(child);
      }
    }),
    None,
  );
  slates_rt::registry::send_control(
    owner_shard,
    slates_rt::control::Control::Spawn(Box::new(task)),
  )
  .ok()?;
  Some(receiver)
}

/// Starts and feeds a forwarded upload-pack request on its owner shard up to `body_end`.
async fn prepare_remote_upload(
  spec: &crate::vcs_http::git::upload::RemoteUploadSpec,
) -> Result<crate::vcs_http::git::upload::Upload<ShardStores>, crate::vcs_http::Failed> {
  use crate::vcs_http::Failed;
  use crate::vcs_http::git::{GitServices, Start, UploadServices};
  use slates_git::http::Service;
  use slates_http::reply::Status;

  let record = crate::state::with_state(|state| {
    state
      .db
      .partition()
      .repositories()
      .repository(spec.repository)
      .cloned()
  })
  .flatten()
  .ok_or(Failed(Status::NOT_FOUND))?;
  let mut services = UploadServices::new(ShardStores, spec.edge_room, spec.keepalive_ns);
  let start = Start {
    repository: &record,
    principal: &spec.reader,
    service: Service::UploadPack,
    version: spec.version,
    advertise: spec.advertise,
    allow_fixed_reply: spec.allow_fixed_reply,
  };
  let mut exchange = services
    .start(&start)
    .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
  if !spec.advertise {
    exchange.run_body_bytes(&spec.request).await?;
  }
  exchange.run_body_end().await?;
  Ok(exchange)
}

/// Flushes one coalesced remote chunk back to the accepting shard, verifying total byte count
/// against `fixed_len` on the final chunk and signalling `RemoteReply::Failed` on mismatch.
/// Returns `true` while the stream should continue.
async fn flush_remote_batch(
  sender: &slates_rt::sync::Sender<crate::vcs_http::git::upload::RemoteReply>,
  batch: &mut Vec<u8>,
  (total_sent, fixed_len): (&mut u64, Option<u64>),
  more: bool,
) -> bool {
  use crate::vcs_http::git::upload::RemoteReply;
  let chunk = core::mem::take(batch);
  *total_sent = total_sent.saturating_add(to_u64(chunk.len()));
  if !more && fixed_len.is_some_and(|expected| *total_sent != expected) {
    let _ = sender
      .send(RemoteReply::Failed(crate::vcs_http::Failed(
        slates_http::reply::Status::INTERNAL_SERVER_ERROR,
      )))
      .await;
    return false;
  }
  sender.send(RemoteReply::Chunk(chunk, more)).await.is_ok() && more
}

/// Runs a forwarded upload-pack request on its repository's owner shard, announcing
/// `RemoteReply::FixedLen` before streaming framed wire chunks back to the accepting shard while
/// populating `EdgeCache`. Empty choosing/negotiation turns are never pushed across the cross-shard
/// channel, keepalives are suppressed whenever `fixed_len` is `Some(_)`, and mid-pack store
/// failures emit `RemoteReply::Failed` so the accepting shard aborts cleanly rather than hanging
/// short of `Content-Length`.
async fn run_remote_upload_on_owner(
  spec: crate::vcs_http::git::upload::RemoteUploadSpec,
  sender: slates_rt::sync::Sender<crate::vcs_http::git::upload::RemoteReply>,
) {
  use crate::vcs_http::git::upload::RemoteReply;
  let mut exchange = match prepare_remote_upload(&spec).await {
    Ok(exchange) => exchange,
    Err(failed) => {
      let _ = sender.send(RemoteReply::Failed(failed)).await;
      return;
    }
  };
  let fixed_len = if spec.allow_fixed_reply {
    crate::vcs_http::Exchange::fixed_reply_len(&exchange)
  } else {
    None
  };
  if sender.send(RemoteReply::FixedLen(fixed_len)).await.is_err() {
    return;
  }
  stream_remote_reply(&mut exchange, &sender, fixed_len).await;
}

/// Streams reply turns from a prepared owner-shard exchange over `sender` until completion,
/// receiver drop, or typed failure.
async fn stream_remote_reply(
  exchange: &mut crate::vcs_http::git::upload::Upload<ShardStores>,
  sender: &slates_rt::sync::Sender<crate::vcs_http::git::upload::RemoteReply>,
  fixed_len: Option<u64>,
) {
  use crate::vcs_http::git::upload::RemoteReply;
  let target_bytes = exchange.cached_chunk_bytes();
  let mut batch = Vec::new();
  let mut sent_first = false;
  let mut total_sent = 0_u64;
  loop {
    let before = batch.len();
    let more = match exchange.run_reply(&mut batch).await {
      Ok(more) => more,
      Err(failed) => {
        let _ = sender.send(RemoteReply::Failed(failed)).await;
        return;
      }
    };
    if let Some(status) = exchange.mid_pack_failed() {
      let _ = sender
        .send(RemoteReply::Failed(crate::vcs_http::Failed(status)))
        .await;
      return;
    }
    let stalled_with_data = batch.len() == before && !batch.is_empty();
    let should_flush = !more
      || stalled_with_data
      || (!batch.is_empty() && (!sent_first || batch.len() >= target_bytes));
    if should_flush {
      sent_first = true;
      if !flush_remote_batch(sender, &mut batch, (&mut total_sent, fixed_len), more).await {
        return;
      }
    }
    slates_rt::futures::yield_now().await;
  }
}

/// Counter: a let-go window of a git repository's pack that could not be brought back before a fetch or an encoding
/// read it (goal 93 item 2a; A-864 piece 2's look-ahead): its read then refuses typed, as an unreadable object's does.
/// Format: a counter name.
pub(crate) const RESIDENT_REFUSED: &str = "vcs_store.git_resident.refused";

/// The let-go windows of `packs` (each a pack and its length) in `content`, each as the read that would meet it waits
/// for it: one an away window, none for a pack held whole.
pub(crate) fn away_in(
  content: &slates_vcs::ContentStore,
  packs: impl Iterator<Item = (slates_vcs::ContentId, u64)>,
) -> Vec<slates_git::store::packed::Waited> {
  let window = to_u64(content.window()).max(1);
  packs
    .flat_map(|(pack, len)| {
      (0..len.div_ceil(window))
        .map(move |index| index.saturating_mul(window))
        .filter(|offset| content.away_window(&pack, len, *offset).is_some())
        .map(move |offset| slates_git::store::packed::Waited { pack, len, offset })
        .collect::<Vec<_>>()
    })
    .collect()
}

/// Brings back each of `away`'s windows from the node's store: the bytes put back; each one refused counted
/// [`RESIDENT_REFUSED`].
pub(crate) async fn brought_back_all(away: Vec<slates_git::store::packed::Waited>) -> u64 {
  let mut brought = 0_u64;
  for waited in away {
    match bring_back_within(waited).await {
      Ok(bytes) => brought = brought.saturating_add(bytes),
      Err(_) => {
        let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      }
    }
  }
  brought
}

/// Format: the windows a fetch's look-ahead brings back ahead of its next turn (A-864 piece 2): the one it begins to read
/// in and the next, so a turn reading on into the next window finds it held; one reading past them stops cleanly there.
/// With the window a turn stopped at, what an answer holds at once, whatever its objects' sizes (A-864 piece 3).
pub(crate) const LOOK_AHEAD_WINDOWS: u64 = 2;

/// Counter: windows a fetch brought back a second time, having let them go behind its cursor (A-864 piece 3): a pushed
/// entry's check that crossed let-go windows reads them, then its copy reads them again, as git's `check_pack_crc`
/// reads an entry before it writes it. Format: a counter name.
pub(crate) const BROUGHT_AGAIN: &str = "vcs_store.git_resident.brought_again";

/// Counter: windows a fetch's look-ahead brought back ahead of its turn (A-864 piece 2). Format: a counter name.
pub(crate) const AHEAD_BROUGHT: &str = "vcs_store.git_resident.ahead_brought";
/// Counter: windows a fetch's turn stopped at, let go, and brought back before its next (A-864 piece 2). Format: a
/// counter name.
pub(crate) const STOPPED_BROUGHT: &str = "vcs_store.git_resident.stopped_brought";

/// Counter: pack windows whose `StoreHandle::piece` read-through was already launched asynchronously
/// in [`PackPrefetch`] before a prior turn's TCP write (Path A & Path B overlap non-vacuity).
/// Format: a counter name.
pub(crate) const PREFETCH_OVERLAP_HITS: &str = "vcs_store.git_resident.prefetch_overlap_hits";

/// Derived: maximum number of `Away` content windows kept in flight in [`PackPrefetch`]: one
/// cooperative copy slice's windows (`copy_slice_bytes / window`), floored at two look-ahead
/// batches (`2 * LOOK_AHEAD_WINDOWS = 4`), capped by [`slates_archive::format::CHUNK_PAGES`], and
/// bounded by the shard's remaining admission room divided by each slot's peak in-flight footprint
/// (`window + piece_pipeline_bytes(window)`, R3).
pub(crate) fn prefetch_pipeline_depth(
  copy_slice_bytes: u64,
  window_bytes: usize,
  room_bytes: u64,
) -> usize {
  let window = to_u64(window_bytes).max(1);
  let slice_windows =
    usize::try_from(copy_slice_bytes.checked_div(window).unwrap_or(0)).unwrap_or(usize::MAX);
  let floor = usize::try_from(LOOK_AHEAD_WINDOWS.saturating_mul(2))
    .unwrap_or(1)
    .max(1);
  let cap = usize::try_from(slates_archive::format::CHUNK_PAGES)
    .unwrap_or(floor)
    .max(floor);
  let target = slates_machine::derived!(
    slice_windows.max(floor).min(cap),
    "min(max(copy_slice_bytes / window, 2 * LOOK_AHEAD_WINDOWS), CHUNK_PAGES)",
    [
      "DaemonConfig::copy_slice_bytes",
      "ContentStore::window",
      "LOOK_AHEAD_WINDOWS",
      "slates_archive::format::CHUNK_PAGES"
    ]
  )
  .get();
  let per_slot = window.saturating_add(super::read_through::piece_pipeline_bytes(
    window,
    window_bytes,
  ));
  let admitted =
    usize::try_from(room_bytes.checked_div(per_slot).unwrap_or(0)).unwrap_or(usize::MAX);
  target.min(admitted)
}

/// Reads the shard's live `(window_bytes, pipeline_depth)` for [`PackPrefetch`].
fn shard_prefetch_params(already_held: u64) -> Option<(usize, usize)> {
  crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let window_bytes = content.window();
    let room = state.store.admittable().saturating_add(already_held);
    let depth = prefetch_pipeline_depth(state.config.copy_slice_bytes(), window_bytes, room);
    Some((window_bytes, depth))
  })
  .flatten()
}

/// Charges `bytes` for a speculative prefetch buffer against the shard's live `ShardBudget`.
fn charge_prefetch_budget(bytes: u64) -> bool {
  if bytes == 0 {
    return true;
  }
  matches!(
    crate::state::with_state_counted(|state| state.store.grow(bytes)),
    Some(Ok(_))
  )
}

/// Releases `bytes` previously charged by [`charge_prefetch_budget`] back to `ShardBudget`.
fn release_prefetch_budget(bytes: u64) {
  if bytes == 0 {
    return;
  }
  if crate::state::with_state_counted(|state| {
    state
      .store
      .budget
      .release(slates_mem::budget::Reservation { bytes });
  })
  .is_none()
  {
    slates_machine::log_line!(
      "slates-server: PackPrefetch could not release {bytes} bytes: shard state is not lent on \
       this thread"
    );
  }
}

/// Type alias for an in-flight BLAKE3-verified window read-through future.
type VerifiedWindowFuture = core::pin::Pin<
  Box<
    dyn core::future::Future<
        Output = Result<slates_vcs::Hashed<Vec<u8>>, super::read_through::ReadThroughRefused>,
      > + Send,
  >,
>;

/// Lifecycle state of one slot inside [`PackPrefetch`].
enum PrefetchSlotState {
  /// `StoreHandle::piece` futures are in flight assembling and BLAKE3-verifying this window.
  InFlight(VerifiedWindowFuture),
  /// Window bytes arrived and passed `HashedWindowBuilder` BLAKE3 digest verification.
  Ready(slates_vcs::Hashed<Vec<u8>>),
  /// Read-through or BLAKE3 digest verification failed (0-byte tombstone once transitioned).
  Failed(super::read_through::ReadThroughRefused),
}

/// One in-flight or completed `Away` window tracked by [`PackPrefetch`].
struct PrefetchSlot {
  pack: slates_vcs::ContentId,
  total_len: u64,
  index: u64,
  /// Live `ShardBudget` bytes held by this slot: peak `window_bytes + piece_pipeline_bytes`
  /// while `InFlight`, `window_bytes` once `Ready`, and `0` once `Failed`.
  charged: u64,
  /// Final window buffer length (`spec.len`), retained to release the piece-pipeline half upon
  /// `InFlight -> Ready`.
  window_bytes: u64,
  /// `true` when launched during a prior turn's post-step kick before TCP write.
  overlapped: bool,
  state: PrefetchSlotState,
}

impl PrefetchSlot {
  /// Transitions this slot to `Failed(err)` and returns its remaining charged bytes to release.
  fn mark_failed(&mut self, err: super::read_through::ReadThroughRefused) -> u64 {
    self.state = PrefetchSlotState::Failed(err);
    core::mem::take(&mut self.charged)
  }

  /// Transitions this slot to `Ready(hashed)` and returns the released piece-pipeline byte delta.
  fn mark_ready(&mut self, hashed: slates_vcs::Hashed<Vec<u8>>) -> u64 {
    self.state = PrefetchSlotState::Ready(hashed);
    let excess = self.charged.saturating_sub(self.window_bytes);
    self.charged = self.charged.saturating_sub(excess);
    excess
  }
}

/// Cached `ContentStore::object_layout` for a single `DirectPack` packfile so expected window
/// identities are resolved in O(1) per window without re-walking the window list tree.
struct CachedPackLayout {
  pack: slates_vcs::ContentId,
  identity: slates_vcs::ContentId,
  total_len: u64,
  window_bytes: usize,
  windows: Vec<(slates_vcs::ContentId, u64)>,
  charged: u64,
}

/// Bounded pipelined `Away`-window prefetch queue shared by Path A (`DirectPack` bypass) and
/// Path B (`Order`/`Loose` read-ahead), overlapping `StoreHandle::piece` reads with TCP writes
/// while charging every speculative buffer to `ShardBudget` and releasing 100% on completion or
/// client disconnect (`Drop`).
#[derive(Default)]
pub(crate) struct PackPrefetch {
  slots: Vec<PrefetchSlot>,
  layout: Option<Box<CachedPackLayout>>,
  direct_stream: Option<Box<DirectPackParallel>>,
  partial_stream: Option<Box<parallel_partial::PartialPackParallel>>,
  last_path_b_next: Option<slates_git::store::packed::Waited>,
  handed_bytes: u64,
  charged_bytes: u64,
}

impl Drop for PackPrefetch {
  fn drop(&mut self) {
    self.partial_stream = None;
    self.direct_stream = None;
    self.slots.clear();
    self.layout = None;
    self.last_path_b_next = None;
    self.handed_bytes = 0;
    self.release_all_charged();
  }
}

impl PackPrefetch {
  /// Drops all in-flight futures, parallel `DirectPack`/`PartialPack` stream state, and cached
  /// layout, returning 100% of `charged_bytes` to `ShardBudget`.
  pub(crate) fn clear(&mut self) {
    self.partial_stream = None;
    self.direct_stream = None;
    self.slots.clear();
    self.layout = None;
    self.last_path_b_next = None;
    self.handed_bytes = 0;
    self.release_all_charged();
  }

  /// Drops any cached `DirectPack` layout and returns its charged `ShardBudget` bytes.
  fn release_layout(&mut self) {
    if let Some(layout) = self.layout.take() {
      self.release(layout.charged);
    }
  }

  /// Drops all remaining speculative `slots` and cached `layout`, returning their `ShardBudget`
  /// bytes while preserving `handed_bytes` for windows still queued in `Streamed`.
  fn release_speculative(&mut self) {
    let mut freed = 0_u64;
    for slot in self.slots.drain(..) {
      freed = freed.saturating_add(slot.charged);
    }
    if let Some(layout) = self.layout.take() {
      freed = freed.saturating_add(layout.charged);
    }
    self.last_path_b_next = None;
    if freed > 0 {
      self.release(freed);
    }
  }

  /// Live `ShardBudget` bytes currently held by speculative `self.slots` (excluding `handed_bytes`
  /// owned by `Streamed` and cached `layout` bytes that `enqueue_direct_windows` does not prune).
  fn slots_charged_bytes(&self) -> u64 {
    self
      .slots
      .iter()
      .fold(0_u64, |sum, slot| sum.saturating_add(slot.charged))
  }

  /// Whether slot `(pack, index)` is already a `Failed` tombstone.
  fn is_slot_failed(&self, pack: slates_vcs::ContentId, index: u64) -> bool {
    self
      .find_slot(pack, index)
      .and_then(|pos| self.slots.get(pos))
      .is_some_and(|slot| matches!(slot.state, PrefetchSlotState::Failed(_)))
  }

  fn release_all_charged(&mut self) {
    let bytes = core::mem::take(&mut self.charged_bytes);
    release_prefetch_budget(bytes);
  }

  fn charge(&mut self, bytes: u64) -> bool {
    if !charge_prefetch_budget(bytes) {
      return false;
    }
    self.charged_bytes = self.charged_bytes.saturating_add(bytes);
    true
  }

  fn release(&mut self, bytes: u64) {
    let release = bytes.min(self.charged_bytes);
    self.charged_bytes = self.charged_bytes.saturating_sub(release);
    release_prefetch_budget(release);
  }

  /// Releases the budget for any `DirectWindow`s consumed during `step_within_quantum`.
  fn reconcile_handed(&mut self, still_queued: u64) {
    let consumed = self.handed_bytes.saturating_sub(still_queued);
    if consumed > 0 {
      self.handed_bytes = still_queued;
      self.release(consumed);
    }
  }

  /// Polls every `InFlight` slot once with `cx` without blocking, transitioning completed slots to
  /// `Ready` (releasing the in-flight piece-pipeline budget half) or `Failed` (releasing all slot
  /// budget to leave a 0-byte tombstone).
  fn poll_nonblocking(&mut self, cx: &mut core::task::Context<'_>) {
    let mut freed = 0_u64;
    for slot in &mut self.slots {
      let PrefetchSlotState::InFlight(fut) = &mut slot.state else {
        continue;
      };
      if let core::task::Poll::Ready(res) = fut.as_mut().poll(cx) {
        let delta = match res {
          Ok(hashed) => slot.mark_ready(hashed),
          Err(err) => slot.mark_failed(err),
        };
        freed = freed.saturating_add(delta);
      }
    }
    if freed > 0 {
      self.release(freed);
    }
  }

  /// Runs a single non-blocking poll pass using the calling shard task's real waker so every
  /// newly queued `StoreHandle::piece` request enters the store owner's inbox immediately.
  async fn poll_once(&mut self) {
    if !self
      .slots
      .iter()
      .any(|slot| matches!(slot.state, PrefetchSlotState::InFlight(_)))
    {
      return;
    }
    core::future::poll_fn(|cx| {
      self.poll_nonblocking(cx);
      core::task::Poll::Ready(())
    })
    .await;
  }

  /// Event-driven test helper awaiting until every `InFlight` prefetch slot transitions to `Ready`
  /// or `Failed` (zero sleeps).
  #[cfg(test)]
  pub(crate) async fn wait_in_flight_for_test(&mut self) {
    core::future::poll_fn(|cx| {
      self.poll_nonblocking(cx);
      if self
        .slots
        .iter()
        .any(|slot| matches!(slot.state, PrefetchSlotState::InFlight(_)))
      {
        core::task::Poll::Pending
      } else {
        core::task::Poll::Ready(())
      }
    })
    .await;
  }

  fn find_slot(&self, pack: slates_vcs::ContentId, index: u64) -> Option<usize> {
    self
      .slots
      .iter()
      .position(|slot| slot.pack == pack && slot.index == index)
  }

  fn take_slot(&mut self, idx: usize) -> PrefetchSlot {
    self.slots.swap_remove(idx)
  }

  /// Drops any slot where `keep(slot)` returns `false` and releases its `ShardBudget` without
  /// allocating a temporary keep list.
  fn prune_where(&mut self, mut keep: impl FnMut(&PrefetchSlot) -> bool) {
    let mut freed = 0_u64;
    self.slots.retain(|slot| {
      let kept = keep(slot);
      if !kept {
        freed = freed.saturating_add(slot.charged);
      }
      kept
    });
    if freed > 0 {
      self.release(freed);
    }
  }

  /// Caches `ContentStore::object_layout(&pack)` once per `DirectPack` stream, reserving the
  /// expected layout footprint against `ShardBudget` BEFORE allocating `object_layout` and
  /// reconciling against actual `Vec::capacity()` (matching `reserve_request_bytes`).
  fn ensure_layout(&mut self, pack: slates_vcs::ContentId, total_len: u64) {
    if self
      .layout
      .as_ref()
      .is_some_and(|l| l.pack == pack && l.total_len == total_len)
    {
      return;
    }
    if let Some(old) = self.layout.take() {
      self.release(old.charged);
    }
    let Some(window_bytes) = crate::state::with_state(|state| {
      state
        .vcs_stores
        .content()
        .map(slates_vcs::ContentStore::window)
    })
    .flatten() else {
      return;
    };
    let entry_bytes = to_u64(core::mem::size_of::<(slates_vcs::ContentId, u64)>());
    let expected_entries = total_len.div_ceil(to_u64(window_bytes).max(1));
    let Some(estimated) = expected_entries.checked_mul(entry_bytes) else {
      return;
    };
    if !self.charge(estimated) {
      return;
    }
    let resolved = crate::state::with_state(|state| {
      let content = state.vcs_stores.content()?;
      let windows = content.object_layout(&pack);
      let identity = content.object_identity(&pack);
      Some((identity, content.window(), windows))
    })
    .flatten();
    let Some((identity, window_bytes, windows)) = resolved else {
      self.release(estimated);
      return;
    };
    let Some(charged) = self.reconcile_layout_charge(estimated, windows.capacity(), entry_bytes)
    else {
      drop(windows);
      return;
    };
    self.layout = Some(Box::new(CachedPackLayout {
      pack,
      identity,
      total_len,
      window_bytes,
      windows,
      charged,
    }));
  }

  /// Reconciles pre-charged `estimated` layout bytes against actual `Vec::capacity() * entry_bytes`,
  /// rolling back `estimated` cleanly if additional capacity cannot be charged.
  fn reconcile_layout_charge(
    &mut self,
    estimated: u64,
    capacity: usize,
    entry_bytes: u64,
  ) -> Option<u64> {
    let actual = to_u64(capacity).saturating_mul(entry_bytes);
    if actual > estimated {
      let extra = actual.saturating_sub(estimated);
      if !self.charge(extra) {
        self.release(estimated);
        return None;
      }
      return Some(actual);
    }
    let excess = estimated.saturating_sub(actual);
    if excess > 0 {
      self.release(excess);
    }
    Some(actual)
  }

  /// Returns `true` when window `index` of `(pack, total_len)` is currently resident in
  /// `ContentStore` (not `Away`).
  fn is_direct_window_resident(
    &self,
    pack: slates_vcs::ContentId,
    total_len: u64,
    window_bytes: usize,
    index: u64,
  ) -> bool {
    if let Some(layout) = self
      .layout
      .as_ref()
      .filter(|l| l.pack == pack && l.total_len == total_len)
    {
      let Some(&(expected_window, _)) = usize::try_from(index)
        .ok()
        .and_then(|idx| layout.windows.get(idx))
      else {
        return false;
      };
      return crate::state::with_state(|state| {
        state
          .vcs_stores
          .content()
          .is_some_and(|content| !content.is_away(&expected_window))
      })
      .unwrap_or(false);
    }
    let offset = index.saturating_mul(to_u64(window_bytes).max(1));
    if offset >= total_len {
      return false;
    }
    crate::state::with_state(|state| {
      let content = state.vcs_stores.content()?;
      let (window, _, _) = content.window_holding(&pack, total_len, offset)?;
      Some(!content.is_away(&window))
    })
    .flatten()
    .unwrap_or(false)
  }

  /// Resolves an `AwayWindowSpec` for `(pack, total_len, index)` using cached `object_layout`
  /// when available, returning `None` if the window is currently resident in `ContentStore`.
  fn direct_spec(
    &self,
    pack: slates_vcs::ContentId,
    total_len: u64,
    index: u64,
  ) -> Option<super::read_through::AwayWindowSpec> {
    if let Some(layout) = self
      .layout
      .as_ref()
      .filter(|l| l.pack == pack && l.total_len == total_len)
    {
      let idx = usize::try_from(index).ok()?;
      let &(expected_window, start) = layout.windows.get(idx)?;
      let disk = crate::state::with_state(|state| {
        let content = state.vcs_stores.content()?;
        content
          .is_away(&expected_window)
          .then(|| state.vcs_disk.clone())
          .flatten()
      })
      .flatten()?;
      let win = to_u64(layout.window_bytes).max(1);
      let len = total_len.saturating_sub(start).min(win);
      return Some(super::read_through::AwayWindowSpec {
        disk,
        pack,
        identity: layout.identity,
        total_len,
        index,
        expected_window,
        start,
        len,
        window_bytes: layout.window_bytes,
      });
    }
    crate::state::with_state(|state| {
      let win = to_u64(state.vcs_stores.content()?.window()).max(1);
      let offset = index.saturating_mul(win);
      (offset < total_len)
        .then(|| {
          super::read_through::away_window_spec(
            state,
            slates_git::store::packed::Waited {
              pack,
              len: total_len,
              offset,
            },
          )
          .ok()
          .flatten()
        })
        .flatten()
    })
    .flatten()
  }

  /// Charges peak in-flight footprint (`spec.len + piece_pipeline_bytes`) against live
  /// `ShardBudget` and spawns an unbounded verified window read-through slot (patience is
  /// enforced only around active waits, never while waiting on peer TCP writes).
  fn enqueue_spec(&mut self, spec: super::read_through::AwayWindowSpec, overlapped: bool) -> bool {
    if self.find_slot(spec.pack, spec.index).is_some() {
      return true;
    }
    let pipeline = super::read_through::piece_pipeline_bytes(spec.len, spec.window_bytes);
    let peak = spec.len.saturating_add(pipeline);
    if !self.charge(peak) {
      return false;
    }
    let (pack, total_len, index, window_bytes) = (spec.pack, spec.total_len, spec.index, spec.len);
    let fut =
      Box::pin(super::read_through::read_verified_window_unbounded(spec)) as VerifiedWindowFuture;
    self.slots.push(PrefetchSlot {
      pack,
      total_len,
      index,
      charged: peak,
      window_bytes,
      overlapped,
      state: PrefetchSlotState::InFlight(fut),
    });
    true
  }

  /// Launches up to `depth` upcoming `Away` windows starting at `start_index` for `DirectPack`,
  /// skipping any index where `already_queued(index)` is true.
  fn enqueue_direct_windows(
    &mut self,
    (pack, total_len, window_bytes): (slates_vcs::ContentId, u64, usize),
    (start_index, depth): (u64, usize),
    already_queued: impl Fn(u64) -> bool,
    overlapped: bool,
  ) {
    if depth == 0 {
      return;
    }
    let step = to_u64(window_bytes).max(1);
    let total_windows = total_len.div_ceil(step);
    let end_index = start_index.saturating_add(to_u64(depth)).min(total_windows);
    self.prune_where(|slot| {
      slot.pack == pack
        && slot.index >= start_index
        && slot.index < end_index
        && !already_queued(slot.index)
    });
    for idx in start_index..end_index {
      if self.slots.len() >= depth {
        break;
      }
      if already_queued(idx) || self.find_slot(pack, idx).is_some() {
        continue;
      }
      if let Some(spec) = self.direct_spec(pack, total_len, idx)
        && !self.enqueue_spec(spec, overlapped)
      {
        break;
      }
    }
  }

  /// Whether any target `(pack, idx)` in `targets` is still `InFlight`.
  fn targets_in_flight(&self, pack: slates_vcs::ContentId, targets: &[u64]) -> bool {
    targets.iter().any(|&idx| {
      self
        .find_slot(pack, idx)
        .and_then(|pos| self.slots.get(pos))
        .is_some_and(|slot| matches!(slot.state, PrefetchSlotState::InFlight(_)))
    })
  }

  /// Marks every still-`InFlight` target in `targets` failed with `make_err(at)` and releases its
  /// `ShardBudget`.
  fn fail_in_flight_targets(
    &mut self,
    pack: slates_vcs::ContentId,
    targets: &[u64],
    step: u64,
    mut make_err: impl FnMut(u64) -> super::read_through::ReadThroughRefused,
  ) {
    let mut freed = 0_u64;
    for &idx in targets {
      if let Some(pos) = self.find_slot(pack, idx)
        && let Some(slot) = self.slots.get_mut(pos)
        && matches!(slot.state, PrefetchSlotState::InFlight(_))
      {
        let at = idx.saturating_mul(step);
        freed = freed.saturating_add(slot.mark_failed(make_err(at)));
      }
    }
    if freed > 0 {
      self.release(freed);
    }
  }

  /// Awaits until every `(pack, index)` in `targets` is no longer `InFlight` (short-circuiting
  /// immediately if `cursor_idx` is already `Failed`), polling once non-blockingly first and
  /// arming `read_patience_ns()` strictly around the active wait so slow peer TCP drainage never
  /// expires `StoreOwner` read patience.
  async fn await_indices(
    &mut self,
    pack: slates_vcs::ContentId,
    targets: &[u64],
    cursor_idx: u64,
    window_bytes: usize,
  ) {
    self.poll_once().await;
    if self.is_slot_failed(pack, cursor_idx) || !self.targets_in_flight(pack, targets) {
      return;
    }
    let step = to_u64(window_bytes).max(1);
    let wait = core::future::poll_fn(|cx| {
      self.poll_nonblocking(cx);
      if !self.is_slot_failed(pack, cursor_idx) && self.targets_in_flight(pack, targets) {
        core::task::Poll::Pending
      } else {
        core::task::Poll::Ready(())
      }
    });
    match slates_rt::futures::within(super::read_through::read_patience_ns(), wait).await {
      Ok(Some(())) => {}
      Ok(None) => {
        let _ = crate::state::with_state(|state| state.count(super::read_through::UNANSWERED, 1));
        self.fail_in_flight_targets(pack, targets, step, |at| {
          super::read_through::ReadThroughRefused::Unanswered { at }
        });
      }
      Err(refused) => {
        let reason = format!("{refused:?}");
        self.fail_in_flight_targets(pack, targets, step, |_| {
          super::read_through::ReadThroughRefused::Owner(reason.clone())
        });
      }
    }
  }
}

/// Counter: verified raw packfile extent bytes read via `StoreHandle::plan_payload_span` and
/// `slates_store::verify::read_and_verify_extent` on the parallel `DirectPack` fast path
/// (W13.2-A1 non-vacuity). Format: a counter name.
pub(crate) const DIRECT_PACK_PARALLEL_BYTES: &str =
  "vcs_store.git_upload.direct_pack_parallel_bytes";

/// Counter: verified raw packfile extent bytes framed directly from an L1-resident `PIECE_BYTES`
/// scratch buffer into `DirectPackParallel` wire slabs without zero-fill or `copy_within`
/// (W13.2-A3a non-vacuity). Format: a counter name.
pub(crate) const DIRECT_PACK_L1_FRAMED_BYTES: &str =
  "vcs_store.git_upload.direct_pack_l1_framed_bytes";

/// Counter: wire slab buffers reused from [`DirectPackParallel`]'s bounded recycled slab pool
/// across Waves `2..K` instead of allocating fresh mappings (W13.2-A3a non-vacuity).
/// Format: a counter name.
pub(crate) const DIRECT_PACK_RECYCLED_SLABS: &str =
  "vcs_store.git_upload.direct_pack_recycled_slabs";

/// Counter: `partition_point` window-boundary jumps executed inside
/// `slates_git::store::Upload::collect_loose_upcoming` during Path B look-ahead prefetch
/// (W13.2-A3a non-vacuity). Format: a counter name.
pub(crate) const PATH_B_WINDOW_JUMPS: &str = "vcs_store.git_upload.path_b_window_jumps";

/// Records `bytes` verified through `DirectPackParallel` in the shard counter.
fn record_direct_pack_parallel_bytes(bytes: u64) {
  if bytes == 0 {
    return;
  }
  let _ = crate::state::with_state_counted(|state| state.count(DIRECT_PACK_PARALLEL_BYTES, bytes));
}

/// Records `bytes` verified and framed directly from L1-resident `PIECE_BYTES` scratch in the
/// shard counter.
fn record_direct_pack_l1_framed_bytes(bytes: u64) {
  if bytes == 0 {
    return;
  }
  let _ = crate::state::with_state_counted(|state| state.count(DIRECT_PACK_L1_FRAMED_BYTES, bytes));
}

/// Records `slabs` reused from [`DirectPackParallel`]'s recycled slab pool in the shard counter.
fn record_direct_pack_recycled_slabs(slabs: u64) {
  if slabs == 0 {
    return;
  }
  let _ = crate::state::with_state_counted(|state| state.count(DIRECT_PACK_RECYCLED_SLABS, slabs));
}

/// Format: Git pkt-line flush packet (`0000`) terminating banded pack streams.
const DIRECT_FLUSH_PKT: &[u8] = b"0000";

/// Format: lowercase hexadecimal alphabet for Git pkt-line length prefixes (`gitprotocol-common`).
const PKT_HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Format: bits represented by one hexadecimal digit in a Git pkt-line length header.
const PKT_HEX_BITS: u32 = 4;

/// Encodes `len` (packet bytes including header) into a 4-byte lowercase hex Git pkt-line header.
/// (`slates_git::pktline::header` is `pub(crate)`, so this crate keeps one clean local encoder.)
fn encode_pktline_header(len: usize) -> [u8; slates_git::pktline::HEADER_LEN] {
  let mut header = [b'0'; slates_git::pktline::HEADER_LEN];
  let mut rest = len;
  for slot in header.iter_mut().rev() {
    let digit = rest.checked_rem(PKT_HEX_DIGITS.len()).unwrap_or(0);
    *slot = PKT_HEX_DIGITS.get(digit).copied().unwrap_or(b'0');
    rest = rest.checked_shr(PKT_HEX_BITS).unwrap_or(0);
  }
  header
}

/// Derived: largest `StoreHandle::plan_payload_span` segment aligned down to
/// `slates_store::store::PIECE_BYTES` so multi-GiB packfiles segment cleanly within
/// `plan_verified_spans`'s `u32::MAX` range bound (R3).
const MAX_PLAN_SEGMENT_BYTES: u64 =
  (u32::MAX as u64) - ((u32::MAX as u64) % (slates_store::store::PIECE_BYTES as u64));

/// Derived: maximum wave memory share of live `Store::admittable()` anchored to
/// `bulk_pool::INBOX_SLOTS` so double-buffered concurrent shard fetches and pushes always keep
/// live headroom (R3).
fn derived_wave_budget_cap(admittable: u64) -> slates_machine::Derived<u64> {
  let share_slots = to_u64(crate::bulk_pool::INBOX_SLOTS).max(1);
  slates_machine::derived!(
    admittable.checked_div(share_slots).unwrap_or(0),
    "Store::admittable() / bulk_pool::INBOX_SLOTS (double-buffered concurrent shard headroom)",
    ["Store::admittable", "bulk_pool::INBOX_SLOTS"]
  )
}

/// Derived: daemon-wide cloned `LOG_FILE` descriptor ceiling shared with `parallel_read`
/// (`workers.max(1) * INBOX_SLOTS` so R8 inline mode with `workers == 0` keeps a bounded
/// `INBOX_SLOTS` ceiling without starving concurrent clones).
fn direct_fd_ceiling(workers: usize) -> usize {
  super::parallel_read::derived_parallel_fd_budget(workers.max(1)).get()
}

/// Derived: Wave 1 wire-byte ramp ceiling for [`DirectPackParallel`], capping Wave 1 at
/// `max(workers.max(1) * slates_mem::large::floor(), one_extent_cost)` to cut cold TTFT before
/// steady `half_wave_budget_cap` Waves `2..K` overlap. Because steady extents scale up to
/// `INBOX_SLOTS * slates_mem::large::floor()` (`2 MiB` on `1 MiB` large-floor hosts), Wave 1
/// deliberately dispatches roughly half the helpers (e.g. `6 × 2 MiB` extents on a 13-helper
/// M5 Max) to emit the first slab sooner rather than saturating every helper upfront (R3).
fn derived_direct_wave1_bytes(
  workers: usize,
  max_extent_bytes: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> slates_machine::Derived<u64> {
  let large_floor = to_u64(slates_mem::large::floor());
  let one_extent = estimate_extent_wave_cost(
    max_extent_bytes.max(slates_store::store::PIECE_BYTES),
    band_packet_cap,
  );
  let ramp = to_u64(workers.max(1))
    .saturating_mul(large_floor)
    .max(one_extent);
  slates_machine::derived!(
    ramp,
    "max(workers.max(1) * slates_mem::large::floor(), estimate_extent_wave_cost(max(max_extent_bytes, PIECE_BYTES)))",
    [
      "bulk_pool::worker_count",
      "slates_mem::large::floor",
      "DirectPackParallel::max_extent_bytes",
      "slates_store::store::PIECE_BYTES"
    ]
  )
}

/// Format: byte overhead of one band-1 pkt-line header (`4`-byte hex length + `1`-byte band id).
fn band_packet_overhead() -> Option<usize> {
  slates_git::pktline::MAX_LEN.checked_sub(slates_git::sideband::MAX_BAND_DATA)
}

/// Extra slab reservation slack (`band_packet_overhead + DIRECT_FLUSH_PKT.len()`, 0 for `Raw`)
/// added to reusable non-final banded wire slabs so any pkt-line alignment or trailing `0000`
/// flush on Waves `2..K` fits without reallocating.
fn band_reuse_slack(band_packet_cap: Option<core::num::NonZeroUsize>) -> usize {
  band_packet_cap.map_or(0, |_| {
    band_packet_overhead()
      .unwrap_or(0)
      .saturating_add(DIRECT_FLUSH_PKT.len())
  })
}

/// Counts exact band-1 packet headers starting inside half-open raw pack byte range
/// `[raw_start, raw_end)` under per-packet payload limit `cap`.
fn framed_range_headers(
  (raw_start, raw_end): (u64, u64),
  cap: core::num::NonZeroUsize,
) -> Option<u64> {
  if raw_start > raw_end {
    return None;
  }
  if raw_start == raw_end {
    return Some(0);
  }
  let pkt = u64::try_from(cap.get()).ok()?;
  let first_pkt = raw_start.div_ceil(pkt);
  let last_pkt = raw_end.checked_sub(1)?.checked_div(pkt)?;
  if last_pkt >= first_pkt {
    last_pkt.checked_sub(first_pkt)?.checked_add(1)
  } else {
    Some(0)
  }
}

/// Exact in-place header slack (`headers * band_overhead`, excluding any trailing flush) needed
/// ahead of raw bytes `[raw_start, raw_end)` inside `wire` before framing forward in place.
fn extent_header_slack(
  (raw_start, raw_end): (u64, u64),
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Result<usize, slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let Some(cap) = band_packet_cap else {
    return Ok(0);
  };
  let headers = framed_range_headers((raw_start, raw_end), cap).ok_or(StoreError::BadRow)?;
  let overhead = u64::try_from(band_packet_overhead().ok_or(StoreError::BadRow)?)
    .map_err(|_| StoreError::BadRow)?;
  let slack_u64 = headers.checked_mul(overhead).ok_or(StoreError::BadRow)?;
  usize::try_from(slack_u64).map_err(|_| StoreError::BadRow)
}

/// Computes exact framed wire byte length emitted for raw pack range `[raw_start, raw_end)`
/// within a pack of `pack_len` bytes under `band_packet_cap` (`None` = `Framing::Raw`;
/// `Some(cap)` = band-1 pkt-lines of at most `cap` payload bytes + trailing `0000` flush iff
/// `raw_end == pack_len`).
pub(crate) fn framed_range_wire_len(
  (raw_start, raw_end, pack_len): (u64, u64, u64),
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Option<usize> {
  if raw_start > raw_end || raw_end > pack_len {
    return None;
  }
  let raw_len = raw_end.checked_sub(raw_start)?;
  let Some(cap) = band_packet_cap else {
    return usize::try_from(raw_len).ok();
  };
  let band_overhead = u64::try_from(band_packet_overhead()?).ok()?;
  let flush_len = u64::try_from(DIRECT_FLUSH_PKT.len()).ok()?;
  let headers = framed_range_headers((raw_start, raw_end), cap)?;
  let flush = if raw_end == pack_len {
    flush_len
  } else {
    0_u64
  };
  let total = raw_len
    .checked_add(headers.checked_mul(band_overhead)?)?
    .checked_add(flush)?;
  usize::try_from(total).ok()
}

/// Writes one 5-byte band-1 pkt-line header at `wire[write_pos .. write_pos + overhead]`.
fn write_band_header_at(
  wire: &mut [u8],
  write_pos: usize,
  pkt_payload: u64,
  overhead: usize,
) -> Result<usize, slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let pkt_len = usize::try_from(pkt_payload).map_err(|_| StoreError::BadRow)?;
  let hdr_end = write_pos
    .checked_add(slates_git::pktline::HEADER_LEN)
    .ok_or(StoreError::BadRow)?;
  let band_end = write_pos.checked_add(overhead).ok_or(StoreError::BadRow)?;
  let hdr_dst = wire.get_mut(write_pos..hdr_end).ok_or(StoreError::BadRow)?;
  hdr_dst.copy_from_slice(&encode_pktline_header(pkt_len.saturating_add(overhead)));
  let band_slot = wire.get_mut(hdr_end).ok_or(StoreError::BadRow)?;
  *band_slot = slates_git::sideband::Band::Data.byte();
  Ok(band_end)
}

/// Byte cursors for in-place forward banded framing inside a pre-sized wire slab.
struct InPlaceCursor {
  write_pos: usize,
  src_pos: usize,
  raw_pos: u64,
}

/// Frames one packet (or partial packet) in place at `cursor`, keeping `write_pos <= src_pos`
/// strictly and skipping `copy_within` when the final bytes are already aligned.
fn frame_one_packet_in_place(
  wire: &mut [u8],
  cursor: &mut InPlaceCursor,
  remaining: usize,
  pack_len: u64,
  pkt: u64,
  overhead: usize,
) -> Result<usize, slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let in_pkt = cursor.raw_pos.checked_rem(pkt).unwrap_or(0);
  if in_pkt == 0 {
    let pkt_payload = pack_len.saturating_sub(cursor.raw_pos).min(pkt);
    cursor.write_pos = write_band_header_at(wire, cursor.write_pos, pkt_payload, overhead)?;
  }
  if cursor.write_pos > cursor.src_pos {
    return Err(StoreError::BadRow);
  }
  let room_in_pkt = usize::try_from(pkt.saturating_sub(in_pkt)).map_err(|_| StoreError::BadRow)?;
  let take = remaining.min(room_in_pkt);
  let src_end = cursor.src_pos.checked_add(take).ok_or(StoreError::BadRow)?;
  if src_end > wire.len() {
    return Err(StoreError::BadRow);
  }
  if cursor.write_pos < cursor.src_pos {
    wire.copy_within(cursor.src_pos..src_end, cursor.write_pos);
  }
  cursor.write_pos = cursor
    .write_pos
    .checked_add(take)
    .ok_or(StoreError::BadRow)?;
  cursor.src_pos = src_end;
  cursor.raw_pos = cursor
    .raw_pos
    .checked_add(u64::try_from(take).map_err(|_| StoreError::BadRow)?)
    .ok_or(StoreError::BadRow)?;
  Ok(take)
}

/// Frames raw pack bytes already loaded right-aligned at
/// `wire[out_pos + header_slack .. out_pos + header_slack + raw_len]` forward IN-PLACE into
/// `wire[out_pos .. out_pos + extent_wire_len]` (`write_pos <= src_pos` strictly at every packet,
/// skipping the copy on the final already-aligned packet; zero scratch allocation, zero `unsafe`).
pub(crate) fn frame_extent_in_place(
  wire: &mut [u8],
  out_pos: usize,
  (raw_start, raw_len, pack_len): (u64, usize, u64),
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Result<usize, slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let raw_len_u64 = u64::try_from(raw_len).map_err(|_| StoreError::BadRow)?;
  let raw_end = raw_start
    .checked_add(raw_len_u64)
    .ok_or(StoreError::BadRow)?;
  if raw_end > pack_len {
    return Err(StoreError::BadRow);
  }
  let Some(cap) = band_packet_cap else {
    let _raw_end_pos = out_pos
      .checked_add(raw_len)
      .filter(|&end| end <= wire.len())
      .ok_or(StoreError::BadRow)?;
    return Ok(raw_len);
  };
  if cap.get() > slates_git::sideband::MAX_BAND_DATA {
    return Err(StoreError::BadRow);
  }
  let pkt = u64::try_from(cap.get()).map_err(|_| StoreError::BadRow)?;
  let overhead = band_packet_overhead().ok_or(StoreError::BadRow)?;
  let header_slack = extent_header_slack((raw_start, raw_end), Some(cap))?;
  let src_pos = out_pos
    .checked_add(header_slack)
    .ok_or(StoreError::BadRow)?;
  let src_end = src_pos.checked_add(raw_len).ok_or(StoreError::BadRow)?;
  if src_end > wire.len() {
    return Err(StoreError::BadRow);
  }
  let mut cursor = InPlaceCursor {
    write_pos: out_pos,
    src_pos,
    raw_pos: raw_start,
  };
  let mut remaining = raw_len;
  while remaining > 0 {
    let take = frame_one_packet_in_place(wire, &mut cursor, remaining, pack_len, pkt, overhead)?;
    remaining = remaining.saturating_sub(take);
  }
  if cursor.raw_pos == pack_len {
    let flush_end = cursor
      .write_pos
      .checked_add(DIRECT_FLUSH_PKT.len())
      .ok_or(StoreError::BadRow)?;
    let dst = wire
      .get_mut(cursor.write_pos..flush_end)
      .ok_or(StoreError::BadRow)?;
    dst.copy_from_slice(DIRECT_FLUSH_PKT);
    cursor.write_pos = flush_end;
  }
  cursor
    .write_pos
    .checked_sub(out_pos)
    .ok_or(StoreError::BadRow)
}

/// Appends raw pack slice `raw` covering `[raw_offset, raw_offset + raw.len())` of `pack_len` into
/// `out` with exact Git side-band framing byte-identical to `Answer::write_within`. Concatenating
/// adjacent bucket outputs across arbitrary byte boundaries yields bit-for-bit identical pkt-lines
/// with zero carry buffers or serial re-framing.
pub(crate) fn append_framed_slice(
  out: &mut Vec<u8>,
  raw: &[u8],
  raw_offset: u64,
  pack_len: u64,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Result<(), slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let Some(cap) = band_packet_cap else {
    out.extend_from_slice(raw);
    return Ok(());
  };
  if cap.get() > slates_git::sideband::MAX_BAND_DATA {
    return Err(StoreError::BadRow);
  }
  let pkt = u64::try_from(cap.get()).map_err(|_| StoreError::BadRow)?;
  let overhead = band_packet_overhead().ok_or(StoreError::BadRow)?;
  let band_byte = slates_git::sideband::Band::Data.byte();
  let mut pos = raw_offset;
  let mut rest = raw;
  while !rest.is_empty() {
    let in_pkt = pos.checked_rem(pkt).unwrap_or(0);
    if in_pkt == 0 {
      let pkt_payload = pack_len.saturating_sub(pos).min(pkt);
      let pkt_len = usize::try_from(pkt_payload).map_err(|_| StoreError::BadRow)?;
      out.extend_from_slice(&encode_pktline_header(pkt_len.saturating_add(overhead)));
      out.push(band_byte);
    }
    let room_in_pkt =
      usize::try_from(pkt.saturating_sub(in_pkt)).map_err(|_| StoreError::BadRow)?;
    let take = rest.len().min(room_in_pkt);
    let (chunk, tail) = rest.split_at_checked(take).ok_or(StoreError::BadRow)?;
    out.extend_from_slice(chunk);
    let take_u64 = u64::try_from(take).map_err(|_| StoreError::BadRow)?;
    pos = pos.checked_add(take_u64).ok_or(StoreError::BadRow)?;
    rest = tail;
  }
  if pos == pack_len {
    out.extend_from_slice(DIRECT_FLUSH_PKT);
  }
  Ok(())
}

/// One parked read-only `LOG_FILE` descriptor paired with its RAII `FdPermit` from the single
/// shared `parallel_read::ACTIVE_CLONED_FDS` ceiling.
///
/// Field drop order is load-bearing: `reader` closes the OS descriptor strictly before
/// `_fd_permit` returns its permit.
struct ParkedReader {
  reader: slates_store::verify::ImmutableLogReader,
  _fd_permit: super::parallel_read::FdPermit,
}

/// One pre-verified, pre-framed wire slab ready for zero-copy emission, holding its exact
/// `ShardBudgetGuard` reservation until emitted and dropped.
///
/// Field drop order is load-bearing: `wire` frees its heap buffer strictly before `budget`
/// releases `ShardBudget`.
struct ReadyWireSlab {
  wire: Vec<u8>,
  budget: super::parallel_read::ShardBudgetGuard,
}

/// One already-faulted wire slab buffer parked in [`DirectPackParallel::slab_pool`] together with
/// its live `ShardBudgetGuard` covering `buf.capacity()` bytes.
///
/// Field drop order is load-bearing: `buf` frees its backing strictly before `budget` releases
/// `ShardBudget`.
struct RecycledSlab {
  buf: Vec<u8>,
  budget: super::parallel_read::ShardBudgetGuard,
}

/// Matched recycled wire buffers, per-bucket retained `ShardBudget` charges, and the unified wave
/// `ShardBudgetGuard` acquired by [`DirectPackParallel::acquire_wave_budget_with_recycled`].
struct AcquiredWaveSlabs {
  wire_bufs: Vec<Option<Vec<u8>>>,
  retained_per_bucket: Vec<u64>,
  budget: super::parallel_read::ShardBudgetGuard,
}

/// Staged inline segment (`plan.extents.is_empty()`) sliced on demand into bounded
/// `<= window_bytes` slabs so staged packs never allocate or charge one giant slab.
///
/// Field drop order is load-bearing: `spans` frees inline buffers before `budget` releases
/// `ShardBudget`.
struct PendingInlineSegment {
  spans: std::collections::VecDeque<slates_store::verify::InlineSpan>,
  span_offset: usize,
  raw_cursor: u64,
  seg_end: u64,
  budget: super::parallel_read::ShardBudgetGuard,
}

/// One contiguous bucket of `VerifiedExtent`s dispatched to a `BulkPool` worker for parallel
/// L1-resident 64 KiB `pread` + BLAKE3 verification -> direct single-copy pkt-line wire framing.
///
/// Field drop order is load-bearing: `parked_reader` and `wire_buf` release FD/heap resources
/// strictly before `cancel` decrements `in_flight`.
struct DirectBucketTask {
  bucket_idx: usize,
  extents: Vec<slates_store::verify::VerifiedExtent>,
  head: Vec<u8>,
  alloc_cap: usize,
  wire_buf: Option<Vec<u8>>,
  pack_len: u64,
  band_packet_cap: Option<core::num::NonZeroUsize>,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  return_reader: bool,
  parked_reader: ParkedReader,
  cancel: super::parallel_read::HelperCancelGuard,
}

/// Output of one [`DirectBucketTask`] returned from `BulkPool` to the coordinator shard.
///
/// Field drop order is load-bearing: `returned_reader` and `wire` release FD/heap resources
/// strictly before `_cancel` decrements `in_flight`.
struct DirectBucketResult {
  bucket_idx: usize,
  verified_bytes: u64,
  recycled_slab: bool,
  returned_reader: Option<ParkedReader>,
  wire: Result<Vec<u8>, slates_store::store::StoreError>,
  _cancel: super::parallel_read::HelperCancelGuard,
}

/// Internal step refusal for [`DirectPackParallel`], separating pre-first-emission resource
/// saturation (seamless fallback to `Answer::write_within`, zero HTTP `503`) from terminal
/// storage/integrity errors.
enum DirectStepError {
  FallbackPreEmit,
  Terminal(crate::vcs_http::git::upload::DirectPackSlabError),
}

/// Result of sizing and reserving `ShardBudget` for one `DirectPackParallel` wave.
enum WavePrep {
  /// Partitioned buckets, per-bucket fresh allocation caps, optional recycled slab buffers,
  /// per-bucket retained budget charges, metadata bytes popped, raw bounds, and live wave budget
  /// reservation ready for dispatch.
  Ready {
    buckets: Vec<Vec<slates_store::verify::VerifiedExtent>>,
    alloc_caps: Vec<usize>,
    wire_bufs: Vec<Option<Vec<u8>>>,
    retained_per_bucket: Vec<u64>,
    popped_meta: u64,
    bounds: (u64, u64),
    budget: super::parallel_read::ShardBudgetGuard,
  },
  /// Wave 2+ hit transient budget pressure on an extent larger than `PIECE_BYTES`; drop transient
  /// FD permits first and re-plan from `rewind_offset` strictly below `failed_extent_bytes`.
  ReplanFrom {
    rewind_offset: u64,
    failed_extent_bytes: usize,
  },
}

/// Pops an exhausted front `InlineSpan` from `inline` and releases its `ShardBudget` charge.
fn pop_finished_inline_span(inline: &mut PendingInlineSegment, front_len: usize) {
  if inline.span_offset < front_len {
    return;
  }
  inline.span_offset = 0;
  if let Some(done_span) = inline.spans.pop_front() {
    let bytes = to_u64(done_span.bytes.len());
    drop(done_span);
    inline.budget.release_part(bytes);
  }
}

/// Drains `take_raw` raw pack bytes from `inline` into `wire` with offset-exact side-band
/// framing, releasing exhausted `InlineSpan` buffers and their `ShardBudget` charge incrementally.
fn drain_inline_slab_bytes(
  inline: &mut PendingInlineSegment,
  wire: &mut Vec<u8>,
  (take_raw, pack_len): (usize, u64),
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Result<(), DirectStepError> {
  use crate::vcs_http::git::upload::DirectPackSlabError;
  let mut left = take_raw;
  while left > 0 {
    let Some(front) = inline.spans.front() else {
      return Err(DirectStepError::Terminal(DirectPackSlabError::Corrupt));
    };
    let front_len = front.bytes.len();
    let take = left.min(front_len.saturating_sub(inline.span_offset));
    let slice = front
      .bytes
      .get(inline.span_offset..inline.span_offset.saturating_add(take))
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    append_framed_slice(wire, slice, inline.raw_cursor, pack_len, band_packet_cap)
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    inline.raw_cursor = inline.raw_cursor.saturating_add(to_u64(take));
    inline.span_offset = inline.span_offset.saturating_add(take);
    left = left.saturating_sub(take);
    pop_finished_inline_span(inline, front_len);
  }
  Ok(())
}

/// Maps a `StoreError` from extent verification/reading into [`DirectPackSlabError`].
fn map_store_err_to_slab(
  err: slates_store::store::StoreError,
) -> crate::vcs_http::git::upload::DirectPackSlabError {
  use crate::vcs_http::git::upload::DirectPackSlabError;
  use slates_store::log::LogError;
  use slates_store::store::StoreError;
  match err {
    StoreError::Log(LogError::Corrupt(_)) => DirectPackSlabError::Corrupt,
    _ => DirectPackSlabError::Unavailable,
  }
}

/// Computes exact `(raw_start, raw_end, wire_bytes)` for a contiguous bucket of tight
/// `VerifiedExtent`s (zero worker scratch thanks to in-place forward framing).
fn measure_direct_bucket(
  extents: &[slates_store::verify::VerifiedExtent],
  head_len: usize,
  pack_len: u64,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Result<(u64, u64, usize), slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let first = extents.first().ok_or(StoreError::BadRow)?;
  let raw_start = first
    .log_offset
    .checked_sub(first.payload_offset)
    .ok_or(StoreError::BadRow)?;
  let mut cursor = raw_start;
  for extent in extents {
    let off = extent
      .log_offset
      .checked_sub(extent.payload_offset)
      .ok_or(StoreError::BadRow)?;
    if off != cursor || !extent.is_tight_contiguous() {
      return Err(StoreError::BadRow);
    }
    let len_u64 = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
    cursor = cursor.checked_add(len_u64).ok_or(StoreError::BadRow)?;
  }
  let framed = framed_range_wire_len((raw_start, cursor, pack_len), band_packet_cap)
    .ok_or(StoreError::BadRow)?;
  let wire_bytes = head_len.checked_add(framed).ok_or(StoreError::BadRow)?;
  Ok((raw_start, cursor, wire_bytes))
}

/// L1-resident `PIECE_BYTES` (`64 KiB`) stack scratch + single-element digest carrier reused
/// across every block of a `DirectPackParallel` bucket so `pread` + BLAKE3 verification stays hot
/// in L1D and copies directly into the framed wire slab with zero `wire.resize(0)` zero-fill and
/// zero `copy_within` (W13.2-A3a).
struct DirectL1Scratch {
  buf: [u8; slates_store::store::PIECE_BYTES],
  one_digest: Vec<slates_store::verify::BlockDigest>,
}

impl DirectL1Scratch {
  fn new() -> Self {
    Self {
      buf: [0_u8; slates_store::store::PIECE_BYTES],
      one_digest: Vec::with_capacity(1),
    }
  }
}

/// Reads, verifies, and directly frames a `SinglePiece` (`<= PIECE_BYTES`) extent via `scratch`.
fn verify_single_piece_into_wire(
  reader: &slates_store::verify::ImmutableLogReader,
  (seal, durable_end): (&[u8; slates_store::log::SEAL_BYTES], u64),
  extent: &slates_store::verify::VerifiedExtent,
  scratch: &mut DirectL1Scratch,
  (wire, raw_start, pack_len, band_packet_cap): (
    &mut Vec<u8>,
    u64,
    u64,
    Option<core::num::NonZeroUsize>,
  ),
) -> Result<(), slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  let block_buf = scratch
    .buf
    .get_mut(..extent.read_len)
    .ok_or(StoreError::BadRow)?;
  slates_store::verify::read_and_verify_extent(reader, seal, durable_end, extent, block_buf, None)?;
  append_framed_slice(wire, block_buf, raw_start, pack_len, band_packet_cap)
}

/// Validates extent-level `KeyedBlocks` geometry upfront (`read_len > 0`, digest count matching
/// `read_len.div_ceil(PIECE_BYTES)`, and piece-aligned non-tail extents) before block-by-block L1
/// verification; per-block `payload_len` and `first_block`/`log_offset` alignment checks are
/// enforced by `slates_store::verify::read_and_verify_extent` on every block.
fn validate_keyed_extent_for_l1(
  extent: &slates_store::verify::VerifiedExtent,
  digest_count: usize,
) -> Result<(), slates_store::store::StoreError> {
  use slates_store::log::LogError;
  use slates_store::store::{PIECE_BYTES, StoreError};
  if extent.read_len == 0 {
    return Err(StoreError::BadRow);
  }
  if extent.read_len.div_ceil(PIECE_BYTES) != digest_count {
    return Err(StoreError::Log(LogError::Corrupt(
      "a payload's block digest",
    )));
  }
  let read_u64 = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
  let extent_end = extent
    .log_offset
    .checked_add(read_u64)
    .ok_or(StoreError::BadRow)?;
  let payload_end = extent
    .payload_offset
    .checked_add(extent.payload_len)
    .ok_or(StoreError::BadRow)?;
  if extent_end < payload_end && extent.read_len.checked_rem(PIECE_BYTES).unwrap_or(1) != 0 {
    return Err(StoreError::BadRow);
  }
  Ok(())
}

/// Reads, verifies, and directly frames one `<= PIECE_BYTES` block of a `KeyedBlocks` extent
/// using `scratch`, reusing `scratch.one_digest` with zero per-block heap allocation.
fn verify_one_keyed_block_into_wire(
  reader: &slates_store::verify::ImmutableLogReader,
  (seal, durable_end): (&[u8; slates_store::log::SEAL_BYTES], u64),
  extent: &slates_store::verify::VerifiedExtent,
  (first_block, rel_idx, expected): (u64, usize, slates_store::verify::BlockDigest),
  scratch: &mut DirectL1Scratch,
  (wire, raw_start, pack_len, band_packet_cap): (
    &mut Vec<u8>,
    u64,
    u64,
    Option<core::num::NonZeroUsize>,
  ),
) -> Result<(), slates_store::store::StoreError> {
  use slates_store::store::{PIECE_BYTES, StoreError};
  use slates_store::verify::{ExtentAuth, VerifiedExtent};
  let rel_bytes = rel_idx.checked_mul(PIECE_BYTES).ok_or(StoreError::BadRow)?;
  let block_len = extent
    .read_len
    .checked_sub(rel_bytes)
    .ok_or(StoreError::BadRow)?
    .min(PIECE_BYTES);
  let rel_u64 = u64::try_from(rel_idx).map_err(|_| StoreError::BadRow)?;
  let rel_bytes_u64 = u64::try_from(rel_bytes).map_err(|_| StoreError::BadRow)?;
  let block_idx = first_block.checked_add(rel_u64).ok_or(StoreError::BadRow)?;
  let log_offset = extent
    .log_offset
    .checked_add(rel_bytes_u64)
    .ok_or(StoreError::BadRow)?;
  let block_buf = scratch.buf.get_mut(..block_len).ok_or(StoreError::BadRow)?;
  scratch.one_digest.clear();
  scratch.one_digest.push(expected);
  let block_extent = VerifiedExtent {
    payload_offset: extent.payload_offset,
    payload_len: extent.payload_len,
    log_offset,
    read_len: block_len,
    auth: ExtentAuth::KeyedBlocks {
      first_block: block_idx,
      digests: core::mem::take(&mut scratch.one_digest),
    },
    copies: Vec::new(),
  };
  let verify_res = slates_store::verify::read_and_verify_extent(
    reader,
    seal,
    durable_end,
    &block_extent,
    block_buf,
    None,
  );
  if let ExtentAuth::KeyedBlocks { digests, .. } = block_extent.auth {
    scratch.one_digest = digests;
  }
  verify_res?;
  let block_raw_start = raw_start
    .checked_add(rel_bytes_u64)
    .ok_or(StoreError::BadRow)?;
  append_framed_slice(wire, block_buf, block_raw_start, pack_len, band_packet_cap)
}

/// Reads, cryptographically verifies, and frames one tight `VerifiedExtent` block-by-block through
/// an L1-resident `PIECE_BYTES` (`64 KiB`) stack scratch buffer straight into `wire` (1 DRAM
/// write, zero `wire.resize(0)` zero-fill, zero `copy_within`, zero `unsafe`; W13.2-A3a).
fn verify_extent_into_wire(
  reader: &slates_store::verify::ImmutableLogReader,
  (seal, durable_end): (&[u8; slates_store::log::SEAL_BYTES], u64),
  extent: &slates_store::verify::VerifiedExtent,
  scratch: &mut DirectL1Scratch,
  cancel: Option<&super::parallel_read::HelperCancelGuard>,
  (wire, pack_len, band_packet_cap): (&mut Vec<u8>, u64, Option<core::num::NonZeroUsize>),
) -> Result<(), slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  use slates_store::verify::ExtentAuth;
  let raw_start = extent
    .log_offset
    .checked_sub(extent.payload_offset)
    .ok_or(StoreError::BadRow)?;
  let raw_len_u64 = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
  let raw_end = raw_start
    .checked_add(raw_len_u64)
    .ok_or(StoreError::BadRow)?;
  let extent_wire_len = framed_range_wire_len((raw_start, raw_end, pack_len), band_packet_cap)
    .ok_or(StoreError::BadRow)?;
  let out_pos = wire.len();
  match &extent.auth {
    ExtentAuth::SinglePiece { .. } => verify_single_piece_into_wire(
      reader,
      (seal, durable_end),
      extent,
      scratch,
      (wire, raw_start, pack_len, band_packet_cap),
    )?,
    ExtentAuth::KeyedBlocks {
      first_block,
      digests,
    } => {
      validate_keyed_extent_for_l1(extent, digests.len())?;
      for (rel_idx, &expected) in digests.iter().enumerate() {
        if cancel.is_some_and(super::parallel_read::HelperCancelGuard::is_cancelled) {
          return Err(StoreError::BadRow);
        }
        verify_one_keyed_block_into_wire(
          reader,
          (seal, durable_end),
          extent,
          (*first_block, rel_idx, expected),
          scratch,
          (wire, raw_start, pack_len, band_packet_cap),
        )?;
      }
    }
  }
  if wire.len().saturating_sub(out_pos) != extent_wire_len {
    return Err(StoreError::BadRow);
  }
  Ok(())
}

/// Acquires the output wire buffer for one bucket: reuses `recycled` directly with zero fresh
/// allocation when its capacity covers `wire_bytes`, otherwise allocates `alloc_cap.max(wire_bytes)`.
fn prepare_bucket_wire_buf(
  recycled: Option<Vec<u8>>,
  wire_bytes: usize,
  alloc_cap: usize,
) -> Result<(Vec<u8>, bool), slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  if let Some(mut buf) = recycled
    && buf.capacity() >= wire_bytes
  {
    buf.clear();
    return Ok((buf, true));
  }
  let mut wire = Vec::new();
  wire
    .try_reserve_exact(alloc_cap.max(wire_bytes))
    .map_err(|_| StoreError::Sizing("direct pack wire slab past memory"))?;
  Ok((wire, false))
}

/// Reads and cryptographically verifies every extent in `task` through an L1-resident `64 KiB`
/// scratch buffer, writing pkt-line-framed output directly into a recycled or exact-reserved
/// `Vec<u8>` (1 DRAM write, zero zero-fill, zero `copy_within`).
fn verify_and_frame_bucket(
  task: &mut DirectBucketTask,
) -> Result<(u64, Vec<u8>, bool), slates_store::store::StoreError> {
  use slates_store::store::StoreError;
  if task.cancel.is_cancelled() {
    return Err(StoreError::BadRow);
  }
  let (_, _, wire_bytes) = measure_direct_bucket(
    &task.extents,
    task.head.len(),
    task.pack_len,
    task.band_packet_cap,
  )?;
  let (mut wire, recycled) =
    prepare_bucket_wire_buf(task.wire_buf.take(), wire_bytes, task.alloc_cap)?;
  wire.extend_from_slice(&task.head);
  let mut scratch = DirectL1Scratch::new();
  let mut verified = 0_u64;
  for extent in &task.extents {
    if task.cancel.is_cancelled() {
      return Err(StoreError::BadRow);
    }
    verify_extent_into_wire(
      &task.parked_reader.reader,
      (&task.seal, task.durable_end),
      extent,
      &mut scratch,
      Some(&task.cancel),
      (&mut wire, task.pack_len, task.band_packet_cap),
    )?;
    verified = verified.saturating_add(to_u64(extent.read_len));
  }
  Ok((verified, wire, recycled))
}

/// `BulkPool` worker entrypoint for [`DirectBucketTask`].
fn run_direct_bucket_task(mut task: DirectBucketTask) -> DirectBucketResult {
  let bucket_idx = task.bucket_idx;
  let result = verify_and_frame_bucket(&mut task);
  let DirectBucketTask {
    extents,
    head,
    wire_buf,
    return_reader,
    parked_reader,
    cancel,
    ..
  } = task;
  drop(extents);
  drop(head);
  drop(wire_buf);
  let returned_reader = if return_reader {
    Some(parked_reader)
  } else {
    drop(parked_reader);
    None
  };
  match result {
    Ok((verified_bytes, wire, recycled_slab)) if !cancel.is_cancelled() => DirectBucketResult {
      bucket_idx,
      verified_bytes,
      recycled_slab,
      returned_reader,
      wire: Ok(wire),
      _cancel: cancel,
    },
    Ok((_, wire, _)) => {
      drop(wire);
      DirectBucketResult {
        bucket_idx,
        verified_bytes: 0,
        recycled_slab: false,
        returned_reader,
        wire: Err(slates_store::store::StoreError::BadRow),
        _cancel: cancel,
      }
    }
    Err(err) => DirectBucketResult {
      bucket_idx,
      verified_bytes: 0,
      recycled_slab: false,
      returned_reader,
      wire: Err(err),
      _cancel: cancel,
    },
  }
}

/// Estimates live metadata RAM bytes held by `extents` for `ShardBudget` pre-charging.
fn plan_extents_metadata_bytes(extents: &[slates_store::verify::VerifiedExtent]) -> u64 {
  let ext_size = to_u64(core::mem::size_of::<slates_store::verify::VerifiedExtent>());
  let digest_size = to_u64(core::mem::size_of::<slates_store::verify::BlockDigest>());
  let copy_size = to_u64(core::mem::size_of::<slates_store::verify::ExtentCopy>());
  let mut total = to_u64(extents.len()).saturating_mul(ext_size);
  for extent in extents {
    total = total.saturating_add(to_u64(extent.copies.capacity()).saturating_mul(copy_size));
    if let slates_store::verify::ExtentAuth::KeyedBlocks { digests, .. } = &extent.auth {
      total = total.saturating_add(to_u64(digests.capacity()).saturating_mul(digest_size));
    }
  }
  total
}

/// Calls `StoreHandle::plan_payload_span` within `read_through::read_patience_ns()`, honoring the
/// test hook `read_through::TEST_UNANSWERED` and mapping errors into [`DirectPackSlabError`].
async fn plan_payload_span_bounded(
  disk: &slates_store::owner::StoreHandle,
  identity: slates_store::staging::Identity,
  expected_len: u64,
  span: (u64, u64),
  max_extent_bytes: usize,
) -> Result<
  Option<slates_store::verify::VerifiedReadPlan>,
  crate::vcs_http::git::upload::DirectPackSlabError,
> {
  use crate::vcs_http::git::upload::DirectPackSlabError;
  use slates_store::log::LogError;
  use slates_store::owner::OwnerError;
  use slates_store::store::StoreError;

  let query = async {
    #[cfg(test)]
    if super::read_through::TEST_UNANSWERED.with(core::cell::Cell::get) {
      core::future::pending::<()>().await;
    }
    disk
      .plan_payload_span(identity, expected_len, span, max_extent_bytes)
      .await
  };
  match slates_rt::futures::within(super::read_through::read_patience_ns(), query).await {
    Ok(Some(Ok(plan))) => Ok(plan),
    Ok(Some(Err(OwnerError::Store(StoreError::Log(LogError::Corrupt(_)))))) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Err(DirectPackSlabError::Corrupt)
    }
    Ok(Some(Err(_))) | Err(_) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Err(DirectPackSlabError::Unavailable)
    }
    Ok(None) => {
      let _ = crate::state::with_state(|state| state.count(super::read_through::UNANSWERED, 1));
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Err(DirectPackSlabError::Unavailable)
    }
  }
}

/// Validates that `extents` tightly and contiguously cover `[expected_start, expected_end)`.
fn validate_contiguous_plan_extents(
  extents: &[slates_store::verify::VerifiedExtent],
  expected_start: u64,
  expected_end: u64,
) -> bool {
  let mut cursor = expected_start;
  for extent in extents {
    let Some(off) = extent.log_offset.checked_sub(extent.payload_offset) else {
      return false;
    };
    if off != cursor || !extent.is_tight_contiguous() {
      return false;
    }
    let Some(next) = cursor.checked_add(to_u64(extent.read_len)) else {
      return false;
    };
    cursor = next;
  }
  cursor == expected_end
}

/// Validates that `inline` spans contiguously cover `[expected_start, expected_end)` with exact
/// `flat_offset` progression and returns total raw byte length.
fn validate_contiguous_inline_spans(
  inline: &[slates_store::verify::InlineSpan],
  expected_start: u64,
  expected_end: u64,
) -> Option<u64> {
  let mut rel = 0_u64;
  let target = expected_end.checked_sub(expected_start)?;
  for span in inline {
    if usize::try_from(rel).ok() != Some(span.flat_offset) {
      return None;
    }
    rel = rel.checked_add(to_u64(span.bytes.len()))?;
  }
  (rel == target).then_some(target)
}

/// Partitions `extents` into `bucket_count` contiguous byte-balanced slices.
fn partition_direct_buckets(
  extents: Vec<slates_store::verify::VerifiedExtent>,
  bucket_count: usize,
) -> Vec<Vec<slates_store::verify::VerifiedExtent>> {
  let count = extents.len();
  if count == 0 {
    return Vec::new();
  }
  let cap = count.min(bucket_count.max(1));
  let mut remaining_bytes: u64 = extents
    .iter()
    .fold(0_u64, |acc, ext| acc.saturating_add(to_u64(ext.read_len)));
  let mut remaining_extents = count;
  let mut buckets = Vec::with_capacity(cap);
  let mut current = Vec::new();
  let mut current_bytes = 0_u64;
  let mut buckets_left = cap;
  for extent in extents {
    let ext_bytes = to_u64(extent.read_len);
    let target = if buckets_left <= 1 {
      u64::MAX
    } else {
      remaining_bytes.div_ceil(to_u64(buckets_left).max(1))
    };
    current.push(extent);
    current_bytes = current_bytes.saturating_add(ext_bytes);
    remaining_bytes = remaining_bytes.saturating_sub(ext_bytes);
    remaining_extents = remaining_extents.saturating_sub(1);
    let must_close = buckets_left > 1 && remaining_extents == buckets_left.saturating_sub(1);
    if buckets_left > 1 && (current_bytes >= target || must_close) {
      buckets.push(core::mem::take(&mut current));
      current_bytes = 0;
      buckets_left = buckets_left.saturating_sub(1);
    }
  }
  if !current.is_empty() {
    buckets.push(current);
  }
  buckets
}

/// Exact upper-bound RAM cost for one extent inside a parallel `DirectPack` wave under in-place
/// framing (single wire slab, zero worker scratch).
fn estimate_extent_wave_cost(
  read_len: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> u64 {
  let Some(cap) = band_packet_cap else {
    return to_u64(read_len);
  };
  let overhead = band_packet_overhead().unwrap_or(0);
  let packets = read_len.div_ceil(cap.get()).saturating_add(1);
  to_u64(read_len)
    .saturating_add(to_u64(overhead.saturating_mul(packets)))
    .saturating_add(to_u64(DIRECT_FLUSH_PKT.len()))
}

/// Caps `desired_extent` by live `Store::admittable()` (down to `PIECE_BYTES = 64 KiB`),
/// preferring one wave's share of `derived_wave_budget_cap(admittable)` (`admittable /
/// INBOX_SLOTS^2`) so overlapped Wave `N` + Wave `N+1` fit within half the shared pool, and
/// falling back up to `admittable - head_len` for 1-extent progress. Returns `None` when not even
/// one `PIECE_BYTES` extent plus `head_len` fits.
fn budget_capped_extent_bytes(
  desired_extent: usize,
  admittable: u64,
  head_len: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Option<usize> {
  let piece = slates_store::store::PIECE_BYTES.max(1);
  let avail = admittable.saturating_sub(to_u64(head_len));
  let min_cost = estimate_extent_wave_cost(piece, band_packet_cap);
  if avail < min_cost {
    return None;
  }
  let clone_share = derived_wave_budget_cap(admittable).get();
  let share = derived_wave_budget_cap(clone_share)
    .get()
    .saturating_sub(to_u64(head_len))
    .max(min_cost)
    .min(avail);
  let mut cap = usize::try_from(share)
    .unwrap_or(desired_extent)
    .min(desired_extent)
    .checked_div(piece)
    .unwrap_or(1)
    .max(1)
    .saturating_mul(piece);
  while cap > piece && estimate_extent_wave_cost(cap, band_packet_cap) > share {
    cap = cap.saturating_sub(piece);
  }
  Some(cap)
}

/// Yields once on the first transient resource retry, then sleeps one shard quantum up to
/// `OBSERVE_BUDGET_NS` so active `200 Content-Length` streams survive transient Wave 2+ pressure.
async fn wait_resource_step(started_ns: u64, first_yield: bool) -> bool {
  if first_yield {
    slates_rt::futures::yield_now().await;
    return true;
  }
  let elapsed = slates_rt::futures::now_ns().saturating_sub(started_ns);
  if elapsed >= crate::daemon::OBSERVE_BUDGET_NS {
    return false;
  }
  let quantum = slates_rt::futures::step_budget_ns()
    .unwrap_or(1)
    .max(1)
    .min(crate::daemon::OBSERVE_BUDGET_NS.saturating_sub(elapsed));
  slates_rt::futures::sleep(quantum).await.is_ok()
}

/// Acquires `bytes` from `ShardBudget`, evicting LRU `PackOrderTable` entries on tight budget
/// only when eviction can actually satisfy `bytes`, before returning `FallbackPreEmit` immediately
/// when `!emitted_any` or waiting cooperatively up to `OBSERVE_BUDGET_NS` when already mid-stream.
async fn acquire_direct_budget(
  bytes: u64,
  emitted_any: bool,
) -> Result<super::parallel_read::ShardBudgetGuard, DirectStepError> {
  use crate::vcs_http::git::upload::DirectPackSlabError;
  if let Some(guard) = pack_table::acquire_budget_preserving(None, bytes) {
    return Ok(guard);
  }
  if !emitted_any {
    return Err(DirectStepError::FallbackPreEmit);
  }
  let started_ns = slates_rt::futures::now_ns();
  let mut first_yield = true;
  while wait_resource_step(started_ns, first_yield).await {
    first_yield = false;
    if let Some(guard) = pack_table::acquire_budget_preserving(None, bytes) {
      return Ok(guard);
    }
  }
  Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable))
}

/// Acquires one `FdPermit` from `parallel_read`'s single shared `ACTIVE_CLONED_FDS` ceiling,
/// failing immediately pre-emission or waiting cooperatively up to `OBSERVE_BUDGET_NS` on
/// Segment 2+.
async fn acquire_reader_fd_permit(
  workers: usize,
  emitted_any: bool,
) -> Result<super::parallel_read::FdPermit, DirectStepError> {
  use super::parallel_read::FdPermitBatch;
  use crate::vcs_http::git::upload::DirectPackSlabError;
  let ceiling = direct_fd_ceiling(workers);
  if let Some(permit) = FdPermitBatch::try_acquire_up_to(1, ceiling).take_one() {
    return Ok(permit);
  }
  if !emitted_any {
    return Err(DirectStepError::FallbackPreEmit);
  }
  let started_ns = slates_rt::futures::now_ns();
  let mut first_yield = true;
  while wait_resource_step(started_ns, first_yield).await {
    first_yield = false;
    if let Some(permit) = FdPermitBatch::try_acquire_up_to(1, ceiling).take_one() {
      return Ok(permit);
    }
  }
  Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable))
}

/// Collected outcomes of one finished [`DirectPackParallel`] wave.
struct CollectedDirectWave {
  slots: Vec<Option<Vec<u8>>>,
  verified_bytes: u64,
  recycled_slabs: u64,
  first_err: Option<crate::vcs_http::git::upload::DirectPackSlabError>,
}

/// Collects unordered `DirectBucketResult`s into deterministic `0..bucket_count` slots,
/// restoring bucket 0's base [`ParkedReader`], summing verified bytes and recycled slab hits, and
/// capturing the first typed error while releasing helper cancel guards strictly after buffer
/// drops.
fn collect_direct_wave_results(
  results: Vec<DirectBucketResult>,
  bucket_count: usize,
  reader_out: &mut Option<ParkedReader>,
) -> CollectedDirectWave {
  let mut slots: Vec<Option<Vec<u8>>> = (0..bucket_count).map(|_| None).collect();
  let mut verified_bytes = 0_u64;
  let mut recycled_slabs = 0_u64;
  let mut first_err = None;
  for res in results {
    let DirectBucketResult {
      bucket_idx,
      verified_bytes: bytes,
      recycled_slab,
      returned_reader,
      wire,
      _cancel,
    } = res;
    if let Some(parked) = returned_reader {
      *reader_out = Some(parked);
    }
    verified_bytes = verified_bytes.saturating_add(bytes);
    recycled_slabs = recycled_slabs.saturating_add(u64::from(recycled_slab));
    match wire {
      Ok(buf) => {
        if let Some(slot) = slots.get_mut(bucket_idx) {
          *slot = Some(buf);
        }
      }
      Err(err) => {
        first_err.get_or_insert_with(|| map_store_err_to_slab(err));
      }
    }
    drop(_cancel);
  }
  CollectedDirectWave {
    slots,
    verified_bytes,
    recycled_slabs,
    first_err,
  }
}

/// Counts `Away` `ContentStore` windows of `(pack_root, pack_len)` whose byte end lies inside
/// `(wave_start, wave_end]` (counting each bypassed window at most once across waves).
fn count_away_windows_in_wave(
  pack_root: slates_vcs::ContentId,
  pack_len: u64,
  window_bytes: usize,
  (wave_start, wave_end): (u64, u64),
) -> u64 {
  let step = to_u64(window_bytes).max(1);
  let first_idx = wave_start.checked_div(step).unwrap_or(0);
  let last_idx = wave_end.saturating_sub(1).checked_div(step).unwrap_or(0);
  crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let mut bypassed = 0_u64;
    for idx in first_idx..=last_idx {
      let win_start = idx.saturating_mul(step);
      let win_end = win_start.saturating_add(step).min(pack_len);
      if win_end > wave_start
        && win_end <= wave_end
        && let Some((win_id, _, _)) = content.window_holding(&pack_root, pack_len, win_start)
        && content.is_away(&win_id)
      {
        bypassed = bypassed.saturating_add(1);
      }
    }
    Some(bypassed)
  })
  .flatten()
  .unwrap_or(0)
}

/// Computes `(wave_start, wave_end)` raw pack offsets for a non-empty contiguous extent slice.
fn extent_wave_bounds(
  wave: &[slates_store::verify::VerifiedExtent],
) -> Result<(u64, u64), DirectStepError> {
  use crate::vcs_http::git::upload::DirectPackSlabError;
  match (wave.first(), wave.last()) {
    (Some(first), Some(last)) => {
      let start = first
        .log_offset
        .checked_sub(first.payload_offset)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let last_off = last
        .log_offset
        .checked_sub(last.payload_offset)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      Ok((start, last_off.saturating_add(to_u64(last.read_len))))
    }
    _ => Err(DirectStepError::Terminal(DirectPackSlabError::Corrupt)),
  }
}

/// Type alias for an in-flight `BulkPool::run_batch` wave future owned by [`DirectPackParallel`].
type DirectWaveFuture =
  core::pin::Pin<Box<dyn core::future::Future<Output = Vec<DirectBucketResult>> + Send>>;

/// Execution state of an overlapped wave `N+1` launched onto `BulkPool` prior to yielding wave `N`.
enum PendingWaveState {
  /// Dispatched onto `BulkPool` helpers; polled non-blockingly while wave `N` streams to TCP.
  InFlight(DirectWaveFuture),
  /// All helpers completed before wave `N` finished draining to TCP.
  Ready(Vec<DirectBucketResult>),
}

/// Prepared tasks and resources for launching one overlapped wave `N+1` onto `BulkPool`.
struct PreparedOverlappedWave {
  tasks: Vec<DirectBucketTask>,
  in_flight: super::parallel_read::InFlightBatchGuard,
  retained_per_bucket: Vec<u64>,
  popped_meta: u64,
  bounds: (u64, u64),
}

/// Wave `N+1` launched asynchronously onto `BulkPool` strictly before yielding wave `N` to socket
/// send, strictly capped to half the active `ShardBudget` ceiling so wave `N` + wave `N+1` never
/// double-exceed `ShardBudget`.
///
/// Field drop order is load-bearing: `state` drops its reply receiver / results BEFORE `in_flight`
/// cancels helpers via `BatchCancelHandle::mark_cancelled()` and defers `ShardBudgetGuard`
/// release until all helpers settle (`in_flight == 0`).
struct PendingDirectWave {
  state: PendingWaveState,
  in_flight: super::parallel_read::InFlightBatchGuard,
  retained_per_bucket: Vec<u64>,
  popped_meta: u64,
  bounds: (u64, u64),
}

/// Parallel verified extent + L1-resident direct pkt-line framing streamer for Path A `DirectPack`
/// fetches (`StoreHandle::plan_payload_span` + `BulkPool` L1 64 KiB `pread`/BLAKE3/direct-frame +
/// bounded recycled wave slabs + Wave 1 ramp + single base FD reuse + half-budget Wave `N+1`
/// overlap; W13.2-A1 / W13.2-A2 / W13.2-A3a).
///
/// Field drop order is load-bearing: `pending_wave` cancels active helpers before `ready_slabs`,
/// `slab_pool`, `pending_inline`, and `remaining_extents` drop, followed by `reader` (closing the
/// OS FD then releasing its `FdPermit`) and `plan_budget` (releasing `ShardBudget`), and `Drop`
/// drains any settled cancelled batches.
struct DirectPackParallel {
  disk: slates_store::owner::StoreHandle,
  pack_root: slates_vcs::ContentId,
  identity: slates_store::staging::Identity,
  pack_len: u64,
  window_bytes: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
  pending_head: Vec<u8>,
  max_extent_bytes: usize,
  segment_wave_cap: usize,
  next_plan_offset: u64,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  reader: Option<ParkedReader>,
  remaining_extents: std::collections::VecDeque<slates_store::verify::VerifiedExtent>,
  plan_budget: super::parallel_read::ShardBudgetGuard,
  pending_inline: Option<PendingInlineSegment>,
  pending_wave: Option<PendingDirectWave>,
  slab_pool: Vec<RecycledSlab>,
  ready_slabs: std::collections::VecDeque<ReadyWireSlab>,
  launched_first_wave: bool,
  emitted_any: bool,
}

impl Drop for DirectPackParallel {
  fn drop(&mut self) {
    self.pending_wave = None;
    self.ready_slabs.clear();
    self.slab_pool.clear();
    self.pending_inline = None;
    self.remaining_extents.clear();
    self.reader = None;
    self.plan_budget = super::parallel_read::ShardBudgetGuard::empty();
    super::parallel_read::reclaim_settled_cancellations();
  }
}

impl DirectPackParallel {
  /// Whether more pack bytes remain queued, in-flight in wave `N+1`, inline, planned, or unplanned.
  fn has_more(&self) -> bool {
    !self.ready_slabs.is_empty()
      || self.pending_wave.is_some()
      || self.pending_inline.is_some()
      || !self.remaining_extents.is_empty()
      || self.next_plan_offset < self.pack_len
  }

  /// Total `ShardBudget` bytes currently held by queued slabs of wave `N` awaiting socket emit.
  fn ready_held_bytes(&self) -> u64 {
    self.ready_slabs.iter().fold(0_u64, |acc, slab| {
      acc.saturating_add(to_u64(slab.wire.capacity()))
    })
  }

  /// Total `ShardBudget` bytes currently held by already-faulted slabs parked in `self.slab_pool`.
  fn slab_pool_bytes(&self) -> u64 {
    self.slab_pool.iter().fold(0_u64, |acc, slab| {
      acc.saturating_add(to_u64(slab.buf.capacity()))
    })
  }

  /// Total `ShardBudget` bytes currently held by an active overlapped wave `N+1`.
  fn pending_wave_bytes(&self) -> u64 {
    self.pending_wave.as_ref().map_or(0_u64, |pending| {
      pending
        .retained_per_bucket
        .iter()
        .fold(0_u64, |acc, &bytes| acc.saturating_add(bytes))
    })
  }

  /// Live per-wave budget cap keeping one clone's combined Wave `N` (`ready_held`) + Wave `N+1`
  /// in-flight bytes within `derived_wave_budget_cap(admittable + own_held)` (`50%` of live
  /// `Store::admittable()`, leaving the other half of the shared pool for peer shards/requests),
  /// and splitting that share evenly across `INBOX_SLOTS` waves so Wave `N` leaves room for
  /// overlapped Wave `N+1` (R3, anchored to `bulk_pool::INBOX_SLOTS`). Recycled slabs in
  /// `self.slab_pool` are consumed by the new wave rather than competing against it.
  fn half_wave_budget_cap(&self) -> u64 {
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
    let ready_held = self.ready_held_bytes();
    let pool_held = self.slab_pool_bytes();
    let own_held = ready_held.saturating_add(pool_held);
    let total_share = derived_wave_budget_cap(admittable.saturating_add(own_held)).get();
    let per_wave = derived_wave_budget_cap(total_share).get();
    total_share
      .saturating_sub(ready_held)
      .min(per_wave)
      .min(admittable.saturating_add(pool_held))
  }

  /// Whether parking `extra_bytes` of recycled slab capacity keeps this clone's total live memory
  /// (`ready_slabs + slab_pool + pending_wave`) strictly inside its `50%` shared-pool fair share.
  fn slab_fits_half_wave_cap(&self, extra_bytes: u64) -> bool {
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
    let own_live = self
      .ready_held_bytes()
      .saturating_add(self.slab_pool_bytes())
      .saturating_add(self.pending_wave_bytes());
    let total_share = derived_wave_budget_cap(admittable.saturating_add(own_live)).get();
    own_live.saturating_add(extra_bytes) <= total_share && extra_bytes <= admittable
  }

  /// Parks a sent wire slab buffer into `self.slab_pool` when future waves remain, the pool is
  /// below one wave's capacity (`segment_wave_cap`), and charging `buf.capacity()` stays inside
  /// this clone's `50%` shared-pool fair share; otherwise drops `buf` immediately.
  fn recycle_slab(&mut self, mut buf: Vec<u8>) {
    let more_waves_ahead =
      !self.remaining_extents.is_empty() || self.next_plan_offset < self.pack_len;
    let pool_cap = self.segment_wave_cap.max(1);
    if !more_waves_ahead || self.slab_pool.len() >= pool_cap || buf.capacity() == 0 {
      drop(buf);
      return;
    }
    let cap_bytes = to_u64(buf.capacity());
    if !self.slab_fits_half_wave_cap(cap_bytes) {
      drop(buf);
      return;
    }
    let Ok(budget) = super::parallel_read::ShardBudgetGuard::acquire(
      super::parallel_read::ParallelReadBudget::Shard,
      cap_bytes,
    ) else {
      drop(buf);
      return;
    };
    buf.clear();
    self.slab_pool.push(RecycledSlab { buf, budget });
  }

  /// Records verified bytes and bypassed `Away` windows for one completed wave or inline slab.
  fn record_verified_wave(&self, verified_bytes: u64, (wave_start, wave_end): (u64, u64)) {
    record_direct_pack_parallel_bytes(verified_bytes);
    let bypassed = count_away_windows_in_wave(
      self.pack_root,
      self.pack_len,
      self.window_bytes,
      (wave_start, wave_end),
    );
    if bypassed > 0 {
      let _ =
        crate::state::with_state_counted(|state| state.count(DIRECT_PACK_BYPASS_WINDOWS, bypassed));
    }
  }

  /// Installs a freshly planned segment `(seg_start, seg_end)` into `self`, staging inline spans
  /// for bounded per-window slicing or charging disk-extent metadata and parking the bounded FD.
  async fn install_segment(
    &mut self,
    plan: slates_store::verify::VerifiedReadPlan,
    (seg_start, seg_end): (u64, u64),
    reader_permit: super::parallel_read::FdPermit,
  ) -> Result<(), DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;
    self.next_plan_offset = seg_end;
    if plan.extents.is_empty() {
      drop(reader_permit);
      return self
        .install_inline_segment(plan.inline, (seg_start, seg_end))
        .await;
    }
    if !validate_contiguous_plan_extents(&plan.extents, seg_start, seg_end) {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      return Err(DirectStepError::Terminal(DirectPackSlabError::Corrupt));
    }
    let Some(raw_reader) = plan.reader else {
      return Err(DirectStepError::Terminal(DirectPackSlabError::Corrupt));
    };
    let meta_bytes = plan_extents_metadata_bytes(&plan.extents);
    if !self.emitted_any {
      let first_cost = plan.extents.first().map_or(0_u64, |ext| {
        estimate_extent_wave_cost(ext.read_len, self.band_packet_cap)
      });
      let needed = meta_bytes
        .saturating_add(first_cost)
        .saturating_add(to_u64(self.pending_head.len()));
      let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
      if needed > admittable {
        return Err(DirectStepError::FallbackPreEmit);
      }
    }
    let budget = acquire_direct_budget(meta_bytes, self.emitted_any).await?;
    self.seal = plan.seal;
    self.durable_end = plan.durable_end;
    self.reader = Some(ParkedReader {
      reader: raw_reader,
      _fd_permit: reader_permit,
    });
    let workers = crate::bulk_pool::worker_count();
    let split_divisor = crate::bulk_pool::INBOX_SLOTS.max(1);
    self.segment_wave_cap = if workers <= 1 {
      1
    } else {
      workers
        .min(plan.extents.len().div_ceil(split_divisor))
        .max(1)
    };
    self.remaining_extents = plan.extents.into();
    self.plan_budget = budget;
    Ok(())
  }

  /// Stores an in-flight staged inline segment (`plan.extents.is_empty()`) for incremental
  /// `<= window_bytes` slab framing without ever charging a whole-segment output buffer at once.
  async fn install_inline_segment(
    &mut self,
    inline: Vec<slates_store::verify::InlineSpan>,
    (seg_start, seg_end): (u64, u64),
  ) -> Result<(), DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;
    let inline_bytes = validate_contiguous_inline_spans(&inline, seg_start, seg_end)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    if !self.emitted_any {
      let first_raw = inline_bytes.min(to_u64(self.window_bytes.max(1)));
      let first_wire = framed_range_wire_len(
        (
          seg_start,
          seg_start.saturating_add(first_raw),
          self.pack_len,
        ),
        self.band_packet_cap,
      )
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let needed = inline_bytes
        .saturating_add(to_u64(self.pending_head.len()))
        .saturating_add(to_u64(first_wire));
      let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
      if needed > admittable {
        return Err(DirectStepError::FallbackPreEmit);
      }
    }
    let budget = acquire_direct_budget(inline_bytes, self.emitted_any).await?;
    self.pending_inline = Some(PendingInlineSegment {
      spans: inline.into(),
      span_offset: 0,
      raw_cursor: seg_start,
      seg_end,
      budget,
    });
    Ok(())
  }

  /// Chooses the bounded raw slice length (`<= window_bytes`) for the next staged inline slab,
  /// shrinking down to live `Store::admittable()` on Wave 2+ under tight memory.
  fn next_inline_slab_raw(&self, remaining: u64) -> usize {
    let base_cap = usize::try_from(remaining)
      .unwrap_or(self.window_bytes)
      .min(self.window_bytes.max(1));
    if !self.emitted_any {
      return base_cap;
    }
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
    if estimate_extent_wave_cost(base_cap, self.band_packet_cap) <= admittable {
      return base_cap;
    }
    let piece = slates_store::store::PIECE_BYTES.max(1);
    budget_capped_extent_bytes(
      base_cap,
      admittable,
      self.pending_head.len(),
      self.band_packet_cap,
    )
    .unwrap_or(piece)
    .min(base_cap)
  }

  /// Frames one bounded `<= window_bytes` slab from `self.pending_inline` into `ready_slabs`,
  /// releasing exhausted `InlineSpan` buffers and their `ShardBudget` charge incrementally.
  async fn produce_next_inline_slab(&mut self) -> Result<(), DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;
    let Some(inline) = self.pending_inline.as_ref() else {
      return Ok(());
    };
    let remaining = inline.seg_end.saturating_sub(inline.raw_cursor);
    if remaining == 0 {
      self.pending_inline = None;
      return Ok(());
    }
    let take_raw = self.next_inline_slab_raw(remaining);
    let raw_start = inline.raw_cursor;
    let raw_end = raw_start.saturating_add(to_u64(take_raw));
    let framed_len =
      framed_range_wire_len((raw_start, raw_end, self.pack_len), self.band_packet_cap)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let total_len = self
      .pending_head
      .len()
      .checked_add(framed_len)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let slab_budget = acquire_direct_budget(to_u64(total_len), self.emitted_any).await?;
    let mut wire = Vec::new();
    wire
      .try_reserve_exact(total_len)
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Unavailable))?;
    wire.extend_from_slice(&core::mem::take(&mut self.pending_head));
    let Some(inline_mut) = self.pending_inline.as_mut() else {
      return Err(DirectStepError::Terminal(DirectPackSlabError::Corrupt));
    };
    drain_inline_slab_bytes(
      inline_mut,
      &mut wire,
      (take_raw, self.pack_len),
      self.band_packet_cap,
    )?;
    if inline_mut.raw_cursor >= inline_mut.seg_end {
      self.pending_inline = None;
    }
    self.record_verified_wave(to_u64(take_raw), (raw_start, raw_end));
    self.ready_slabs.push_back(ReadyWireSlab {
      wire,
      budget: slab_budget,
    });
    Ok(())
  }

  /// Live wire-byte cap for the next wave: [`Self::half_wave_budget_cap`], further capped by
  /// [`derived_direct_wave1_bytes`] on Wave 1 so cold TTFT stays `3–5 ms`.
  fn wave_budget_cap(&self, require_at_least_one: bool) -> u64 {
    let half_cap = self.half_wave_budget_cap();
    if !self.launched_first_wave && require_at_least_one {
      let workers = crate::bulk_pool::worker_count();
      let wave1_cap =
        derived_direct_wave1_bytes(workers, self.max_extent_bytes, self.band_packet_cap).get();
      half_cap.min(wave1_cap)
    } else {
      half_cap
    }
  }

  /// Pops a bounded wave of contiguous extents fitting [`Self::wave_budget_cap`] and
  /// `self.segment_wave_cap`. When `require_at_least_one` is `false` (overlapped wave `N+1`
  /// prefetch), pops nothing if even the first extent exceeds the half-budget cap.
  fn pop_wave_extents(
    &mut self,
    require_at_least_one: bool,
  ) -> Vec<slates_store::verify::VerifiedExtent> {
    let target_count = self.segment_wave_cap.max(1);
    let budget_cap = self.wave_budget_cap(require_at_least_one);
    let mut wave = Vec::with_capacity(target_count.min(self.remaining_extents.len()));
    let mut wave_peak = to_u64(self.pending_head.len());
    while wave.len() < target_count {
      let Some(front) = self.remaining_extents.front() else {
        break;
      };
      let next_peak = wave_peak.saturating_add(estimate_extent_wave_cost(
        front.read_len,
        self.band_packet_cap,
      ));
      if next_peak > budget_cap && (!wave.is_empty() || !require_at_least_one) {
        break;
      }
      if let Some(ext) = self.remaining_extents.pop_front() {
        wave_peak = next_peak;
        wave.push(ext);
      }
    }
    if !wave.is_empty() {
      self.launched_first_wave = true;
    }
    wave
  }

  /// Pushes extents from `tail` back onto the front of `self.remaining_extents` preserving order.
  fn push_back_wave_tail(&mut self, tail: Vec<slates_store::verify::VerifiedExtent>) {
    for ext in tail.into_iter().rev() {
      self.remaining_extents.push_front(ext);
    }
  }

  /// Plans the next `<= MAX_PLAN_SEGMENT_BYTES` segment when `remaining_extents` is exhausted.
  async fn plan_next_segment(&mut self) -> Result<(), DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;
    let workers = crate::bulk_pool::worker_count();
    let permit = acquire_reader_fd_permit(workers, self.emitted_any).await?;
    let seg_start = self.next_plan_offset;
    let seg_len = self
      .pack_len
      .saturating_sub(seg_start)
      .min(MAX_PLAN_SEGMENT_BYTES);
    let seg_end = seg_start.saturating_add(seg_len);
    let Some(plan) = plan_payload_span_bounded(
      &self.disk,
      self.identity,
      self.pack_len,
      (seg_start, seg_len),
      self.max_extent_bytes,
    )
    .await
    .map_err(DirectStepError::Terminal)?
    else {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      return Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable));
    };
    self
      .install_segment(plan, (seg_start, seg_end), permit)
      .await
  }

  /// Re-plans remaining extents from `rewind_offset` with a strictly smaller `max_extent_bytes`
  /// (monotonically converging down to `PIECE_BYTES = 64 KiB` even under oscillating budget
  /// pressure) when transient Wave 2+ `ShardBudget` pressure shrinks live room below a previously
  /// planned extent.
  async fn replan_remaining_for_budget(
    &mut self,
    rewind_offset: u64,
    failed_extent_bytes: usize,
  ) -> Result<(), DirectStepError> {
    self.remaining_extents.clear();
    self.slab_pool.clear();
    self.reader = None;
    self.plan_budget = super::parallel_read::ShardBudgetGuard::empty();
    self.next_plan_offset = rewind_offset;
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
    let piece = slates_store::store::PIECE_BYTES.max(1);
    let upper = self
      .max_extent_bytes
      .min(failed_extent_bytes.saturating_sub(piece).max(piece));
    self.max_extent_bytes =
      budget_capped_extent_bytes(upper, admittable, 0, self.band_packet_cap).unwrap_or(piece);
    self.plan_next_segment().await
  }

  /// Reserves transient FD permits for buckets `1..N` (`desired_tasks - 1`) against the shared
  /// daemon-wide `LOG_FILE` FD ceiling, returning `(permits, actual_tasks)`.
  fn reserve_wave_extra_permits(
    desired_tasks: usize,
    workers: usize,
  ) -> (Option<super::parallel_read::FdPermitBatch>, usize) {
    use super::parallel_read::FdPermitBatch;
    let permits =
      FdPermitBatch::try_acquire_up_to(desired_tasks.saturating_sub(1), direct_fd_ceiling(workers));
    let actual_tasks = permits.count().saturating_add(1).min(desired_tasks).max(1);
    (Some(permits), actual_tasks)
  }

  /// Pops the smallest-capacity recycled slab from `self.slab_pool` that fits `min_wire` without
  /// reallocating.
  fn take_matching_recycled_slab(&mut self, min_wire: u64) -> Option<RecycledSlab> {
    let best_idx = self
      .slab_pool
      .iter()
      .enumerate()
      .filter(|(_, slab)| to_u64(slab.buf.capacity()) >= min_wire)
      .min_by_key(|(_, slab)| slab.buf.capacity())
      .map(|(idx, _)| idx)?;
    Some(self.slab_pool.swap_remove(best_idx))
  }

  /// Matches recycled slabs from `self.slab_pool` for `min_wires` and consolidates recycled +
  /// fresh bytes into ONE unified `ShardBudgetGuard` covering every bucket in the wave (so
  /// `InFlightBatchGuard` protects both recycled and fresh slabs across mid-flight cancellation).
  /// On insufficient room, restores all matched slabs back into `self.slab_pool` cleanly.
  fn acquire_wave_budget_with_recycled(
    &mut self,
    min_wires: &[u64],
    alloc_caps: &[usize],
  ) -> Option<AcquiredWaveSlabs> {
    use super::parallel_read::{ParallelReadBudget, ShardBudgetGuard};
    let mut matched: Vec<Option<RecycledSlab>> = Vec::with_capacity(min_wires.len());
    let mut retained_per_bucket = Vec::with_capacity(min_wires.len());
    let mut extra_needed = 0_u64;
    let mut total_needed = 0_u64;
    for (&min_wire, &alloc_cap) in min_wires.iter().zip(alloc_caps.iter()) {
      if let Some(recycled) = self.take_matching_recycled_slab(min_wire) {
        let cap = to_u64(recycled.buf.capacity());
        total_needed = total_needed.checked_add(cap)?;
        retained_per_bucket.push(cap);
        matched.push(Some(recycled));
      } else {
        let cap = to_u64(alloc_cap);
        extra_needed = extra_needed.checked_add(cap)?;
        total_needed = total_needed.checked_add(cap)?;
        retained_per_bucket.push(cap);
        matched.push(None);
      }
    }
    let Ok(extra_guard) = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, extra_needed) else {
      for slab in matched.into_iter().flatten() {
        self.slab_pool.push(slab);
      }
      return None;
    };
    let mut wire_bufs = Vec::with_capacity(matched.len());
    for entry in matched {
      match entry {
        Some(RecycledSlab { buf, budget }) => {
          drop(budget);
          wire_bufs.push(Some(buf));
        }
        None => wire_bufs.push(None),
      }
    }
    drop(extra_guard);
    let Ok(budget) = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, total_needed) else {
      drop(wire_bufs);
      return None;
    };
    Some(AcquiredWaveSlabs {
      wire_bufs,
      retained_per_bucket,
      budget,
    })
  }

  /// Acquires `ShardBudget` for `wave`, degrading cleanly on Wave 2+ from multi-extent wave ->
  /// single extent -> smaller `PIECE_BYTES` re-plan -> cooperative patience wait before giving up.
  ///
  /// Drops all extra wave FD permits in `permits` (plus idle pooled slabs) immediately upon
  /// shrinking to a single bucket (bucket 0 reuses `self.reader`), strictly before `ReplanFrom`
  /// or awaiting `acquire_direct_budget`, preventing FD-vs-Budget deadlocks under concurrent load.
  async fn prepare_wave_buckets_and_budget(
    &mut self,
    wave: Vec<slates_store::verify::VerifiedExtent>,
    actual_tasks: usize,
    permits: &mut Option<super::parallel_read::FdPermitBatch>,
  ) -> Result<WavePrep, DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;

    let popped_meta = plan_extents_metadata_bytes(&wave);
    let bounds = extent_wave_bounds(&wave)?;
    let buckets = partition_direct_buckets(wave, actual_tasks);
    let (min_wires, alloc_caps) = self
      .measure_wave_budget(&buckets)
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    if let Some(acquired) = self.acquire_wave_budget_with_recycled(&min_wires, &alloc_caps) {
      return Ok(WavePrep::Ready {
        buckets,
        alloc_caps,
        wire_bufs: acquired.wire_bufs,
        retained_per_bucket: acquired.retained_per_bucket,
        popped_meta,
        bounds,
        budget: acquired.budget,
      });
    }
    if !self.emitted_any {
      return Err(DirectStepError::FallbackPreEmit);
    }
    // Bucket 0 reuses `self.reader`; release all extra FD permits and idle recycled slabs before
    // shrinking to a single extent, awaiting budget, or returning `ReplanFrom`.
    *permits = None;
    self.slab_pool.clear();
    self.prepare_single_extent_fallback(buckets).await
  }

  /// Wave 2+ single-extent budget fallback after multi-bucket admission failed: keeps only the
  /// first extent, returns the tail to `self.remaining_extents`, and either admits it, requests
  /// `ReplanFrom` when `> PIECE_BYTES`, or cooperatively awaits `acquire_direct_budget`.
  async fn prepare_single_extent_fallback(
    &mut self,
    buckets: Vec<Vec<slates_store::verify::VerifiedExtent>>,
  ) -> Result<WavePrep, DirectStepError> {
    use super::parallel_read::{ParallelReadBudget, ShardBudgetGuard};
    use crate::vcs_http::git::upload::DirectPackSlabError;

    let mut flat: Vec<slates_store::verify::VerifiedExtent> =
      buckets.into_iter().flatten().collect();
    if flat.len() > 1 {
      let tail = flat.split_off(1);
      self.push_back_wave_tail(tail);
    }
    let single_read = flat.first().map_or(0, |ext| ext.read_len);
    let single_bounds = extent_wave_bounds(&flat)?;
    let single_meta = plan_extents_metadata_bytes(&flat);
    let single_buckets = vec![flat];
    let (single_wires, _) = self
      .measure_wave_budget(&single_buckets)
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let single_peak = single_wires.first().copied().unwrap_or(0);
    let single_cap = usize::try_from(single_peak)
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    if let Ok(budget) = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, single_peak) {
      return Ok(WavePrep::Ready {
        buckets: single_buckets,
        alloc_caps: vec![single_cap],
        wire_bufs: vec![None],
        retained_per_bucket: vec![single_peak],
        popped_meta: single_meta,
        bounds: single_bounds,
        budget,
      });
    }
    if single_read > slates_store::store::PIECE_BYTES {
      return Ok(WavePrep::ReplanFrom {
        rewind_offset: single_bounds.0,
        failed_extent_bytes: single_read,
      });
    }
    let budget = acquire_direct_budget(single_peak, true).await?;
    Ok(WavePrep::Ready {
      buckets: single_buckets,
      alloc_caps: vec![single_cap],
      wire_bufs: vec![None],
      retained_per_bucket: vec![single_peak],
      popped_meta: single_meta,
      bounds: single_bounds,
      budget,
    })
  }

  /// Pushes all extents past the first back onto `self.remaining_extents` and executes the first
  /// extent inline without consuming a `BulkPool` cancel slot (Wave 2+ degradation).
  async fn execute_first_extent_inline(
    &mut self,
    buckets: Vec<Vec<slates_store::verify::VerifiedExtent>>,
    mut wave_budget: super::parallel_read::ShardBudgetGuard,
  ) -> Result<(), DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;
    let mut flat: Vec<slates_store::verify::VerifiedExtent> =
      buckets.into_iter().flatten().collect();
    if flat.len() > 1 {
      let tail = flat.split_off(1);
      self.push_back_wave_tail(tail);
    }
    let first = flat
      .pop()
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let first_meta = plan_extents_metadata_bytes(core::slice::from_ref(&first));
    let first_wire = measure_direct_bucket(
      core::slice::from_ref(&first),
      self.pending_head.len(),
      self.pack_len,
      self.band_packet_cap,
    )
    .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?
    .2;
    let first_budget = wave_budget.split(to_u64(first_wire));
    drop(wave_budget);
    self.verify_and_frame_extent_inline(first, first_meta, first_budget)?;
    slates_rt::futures::yield_now().await;
    Ok(())
  }

  /// Reads, verifies, and frames one extent inline using `self.reader` and L1-resident `PIECE_BYTES`
  /// scratch without consuming a `BulkPool` cancel slot or extra FD permits (Wave 2+ degradation
  /// under cancel-slot exhaustion).
  fn verify_and_frame_extent_inline(
    &mut self,
    extent: slates_store::verify::VerifiedExtent,
    popped_meta: u64,
    wave_budget: super::parallel_read::ShardBudgetGuard,
  ) -> Result<(), DirectStepError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;
    let raw_start = extent
      .log_offset
      .checked_sub(extent.payload_offset)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let raw_end = raw_start.saturating_add(to_u64(extent.read_len));
    let head = core::mem::take(&mut self.pending_head);
    let (_, _, wire_bytes) = measure_direct_bucket(
      core::slice::from_ref(&extent),
      head.len(),
      self.pack_len,
      self.band_packet_cap,
    )
    .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let parked = self
      .reader
      .as_ref()
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Unavailable))?;
    let mut wire = Vec::new();
    wire
      .try_reserve_exact(wire_bytes)
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Unavailable))?;
    wire.extend_from_slice(&head);
    let mut scratch = DirectL1Scratch::new();
    verify_extent_into_wire(
      &parked.reader,
      (&self.seal, self.durable_end),
      &extent,
      &mut scratch,
      None,
      (&mut wire, self.pack_len, self.band_packet_cap),
    )
    .map_err(|err| {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      DirectStepError::Terminal(map_store_err_to_slab(err))
    })?;
    if self.remaining_extents.is_empty() {
      self.reader = None;
      self.plan_budget = super::parallel_read::ShardBudgetGuard::empty();
    } else {
      self.plan_budget.release_part(popped_meta);
    }
    let verified = to_u64(extent.read_len);
    self.record_verified_wave(verified, (raw_start, raw_end));
    record_direct_pack_l1_framed_bytes(verified);
    self.ready_slabs.push_back(ReadyWireSlab {
      wire,
      budget: wave_budget,
    });
    Ok(())
  }

  /// Executes the next bounded parallel wave across `BulkPool` helpers (or cooperatively inline
  /// when `workers == 0` or cancel slots are saturated on Wave 2+), verifying every block via
  /// L1-resident `PIECE_BYTES` scratch straight into recycled or exact-reserved wire slabs.
  async fn execute_next_wave(&mut self) -> Result<(), DirectStepError> {
    use super::parallel_read::{BatchCancelHandle, InFlightBatchGuard};
    use crate::vcs_http::git::upload::DirectPackSlabError;

    let wave = self.pop_wave_extents(true);
    if wave.is_empty() {
      return Ok(());
    }
    let workers = crate::bulk_pool::worker_count();
    let desired_tasks = wave.len().min(workers.max(1));
    let (mut permits, actual_tasks) = Self::reserve_wave_extra_permits(desired_tasks, workers);
    let (buckets, alloc_caps, wire_bufs, retained_per_bucket, popped_meta, bounds, wave_budget) =
      match self
        .prepare_wave_buckets_and_budget(wave, actual_tasks, &mut permits)
        .await?
      {
        WavePrep::Ready {
          buckets,
          alloc_caps,
          wire_bufs,
          retained_per_bucket,
          popped_meta,
          bounds,
          budget,
        } => (
          buckets,
          alloc_caps,
          wire_bufs,
          retained_per_bucket,
          popped_meta,
          bounds,
          budget,
        ),
        WavePrep::ReplanFrom {
          rewind_offset,
          failed_extent_bytes,
        } => {
          drop(permits);
          return self
            .replan_remaining_for_budget(rewind_offset, failed_extent_bytes)
            .await;
        }
      };
    let (cancel_handle, cancel_guards) = match BatchCancelHandle::claim(buckets.len()) {
      Ok(claimed) => claimed,
      Err(_) if !self.emitted_any => return Err(DirectStepError::FallbackPreEmit),
      Err(_) => {
        drop(wire_bufs);
        drop(permits);
        return self.execute_first_extent_inline(buckets, wave_budget).await;
      }
    };
    // Take `self.reader` strictly BEFORE constructing `InFlightBatchGuard` so a `None` reader can
    // never drop `InFlightBatchGuard` while `cancel_guards` are still live on the stack.
    let parked_reader = self
      .reader
      .take()
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Unavailable))?;
    let in_flight = InFlightBatchGuard::new(wave_budget, cancel_handle);
    let tasks = match self.build_bucket_tasks(
      buckets,
      (alloc_caps, wire_bufs),
      parked_reader,
      (permits, cancel_guards),
    ) {
      Ok(tasks) => tasks,
      Err(_) if !self.emitted_any => return Err(DirectStepError::FallbackPreEmit),
      Err(_) => return Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable)),
    };
    let results = crate::bulk_pool::run_batch(tasks, run_direct_bucket_task).await;
    self
      .finish_wave(
        results,
        in_flight,
        (&retained_per_bucket, popped_meta),
        bounds,
      )
      .map_err(DirectStepError::Terminal)
  }

  /// Computes exact `(min_wire_bytes, fresh_alloc_caps)` per bucket in a wave before cloning FDs
  /// or allocating any buffers. Non-final banded slabs include [`band_reuse_slack`] so Waves
  /// `2..K` reuse them across any pkt-line alignment or trailing flush with zero reallocation.
  fn measure_wave_budget(
    &self,
    buckets: &[Vec<slates_store::verify::VerifiedExtent>],
  ) -> Result<(Vec<u64>, Vec<usize>), slates_store::store::StoreError> {
    let reuse_slack = band_reuse_slack(self.band_packet_cap);
    let mut min_wires = Vec::with_capacity(buckets.len());
    let mut alloc_caps = Vec::with_capacity(buckets.len());
    for (idx, bucket) in buckets.iter().enumerate() {
      let head_len = if idx == 0 { self.pending_head.len() } else { 0 };
      let (_, raw_end, wire_bytes) =
        measure_direct_bucket(bucket, head_len, self.pack_len, self.band_packet_cap)?;
      let slack = if raw_end < self.pack_len {
        reuse_slack
      } else {
        0
      };
      let alloc_cap = wire_bytes
        .checked_add(slack)
        .ok_or(slates_store::store::StoreError::BadRow)?;
      min_wires.push(to_u64(wire_bytes));
      alloc_caps.push(alloc_cap);
    }
    Ok((min_wires, alloc_caps))
  }

  /// Clones `extra_count` read-only `LOG_FILE` descriptors from `base` paired with bounded
  /// `FdPermit`s for buckets `1..N` (closed on the helper immediately upon wave completion so
  /// stalled waves never park extra FDs in an unpolled reply channel).
  fn clone_extra_readers(
    base: &slates_store::verify::ImmutableLogReader,
    extra_count: usize,
    permits: &mut Option<super::parallel_read::FdPermitBatch>,
  ) -> Result<Vec<ParkedReader>, slates_store::store::StoreError> {
    use slates_store::store::StoreError;
    let mut extras = Vec::with_capacity(extra_count);
    for _ in 0..extra_count {
      let permit = permits
        .as_mut()
        .and_then(super::parallel_read::FdPermitBatch::take_one)
        .ok_or(StoreError::BadRow)?;
      let reader = base.try_clone()?;
      extras.push(ParkedReader {
        reader,
        _fd_permit: permit,
      });
    }
    Ok(extras)
  }

  /// Builds owned `DirectBucketTask`s moving `parked_reader` into bucket 0 (returned after the
  /// wave iff more extents remain) and cloning transient readers for buckets `1..N` (`return_reader:
  /// false` so helpers close extra FDs immediately on completion).
  fn build_bucket_tasks(
    &mut self,
    buckets: Vec<Vec<slates_store::verify::VerifiedExtent>>,
    (alloc_caps, wire_bufs): (Vec<usize>, Vec<Option<Vec<u8>>>),
    parked_reader: ParkedReader,
    (mut permits, mut cancel_guards): (
      Option<super::parallel_read::FdPermitBatch>,
      Vec<super::parallel_read::HelperCancelGuard>,
    ),
  ) -> Result<Vec<DirectBucketTask>, slates_store::store::StoreError> {
    use slates_store::store::StoreError;
    if cancel_guards.len() < buckets.len() {
      return Err(StoreError::BadRow);
    }
    let keep_reader = !self.remaining_extents.is_empty();
    let extra_readers = Self::clone_extra_readers(
      &parked_reader.reader,
      buckets.len().saturating_sub(1),
      &mut permits,
    )?;
    let mut tasks = Vec::with_capacity(buckets.len());
    let mut iter = buckets
      .into_iter()
      .zip(alloc_caps)
      .zip(wire_bufs)
      .enumerate();
    let Some((first_idx, ((first_bucket, first_cap), first_buf))) = iter.next() else {
      self.reader = Some(parked_reader);
      return Ok(tasks);
    };
    let first_cancel = cancel_guards.pop().ok_or(StoreError::BadRow)?;
    tasks.push(DirectBucketTask {
      bucket_idx: first_idx,
      extents: first_bucket,
      head: core::mem::take(&mut self.pending_head),
      alloc_cap: first_cap,
      wire_buf: first_buf,
      pack_len: self.pack_len,
      band_packet_cap: self.band_packet_cap,
      seal: self.seal,
      durable_end: self.durable_end,
      return_reader: keep_reader,
      parked_reader,
      cancel: first_cancel,
    });
    for ((bucket_idx, ((bucket, alloc_cap), wire_buf)), extra_reader) in iter.zip(extra_readers) {
      let cancel = cancel_guards.pop().ok_or(StoreError::BadRow)?;
      tasks.push(DirectBucketTask {
        bucket_idx,
        extents: bucket,
        head: Vec::new(),
        alloc_cap,
        wire_buf,
        pack_len: self.pack_len,
        band_packet_cap: self.band_packet_cap,
        seal: self.seal,
        durable_end: self.durable_end,
        return_reader: false,
        parked_reader: extra_reader,
        cancel,
      });
    }
    Ok(tasks)
  }

  /// Collects completed wave buckets in deterministic `0..N` order, restores `self.reader`,
  /// updates non-vacuity counters (`DIRECT_PACK_PARALLEL_BYTES`, `DIRECT_PACK_L1_FRAMED_BYTES`,
  /// `DIRECT_PACK_RECYCLED_SLABS`), and queues ready wire slabs carrying their exact budget share.
  fn finish_wave(
    &mut self,
    results: Vec<DirectBucketResult>,
    in_flight: super::parallel_read::InFlightBatchGuard,
    (retained_per_bucket, popped_meta): (&[u64], u64),
    (wave_start, wave_end): (u64, u64),
  ) -> Result<(), crate::vcs_http::git::upload::DirectPackSlabError> {
    use crate::vcs_http::git::upload::DirectPackSlabError;

    let collected =
      collect_direct_wave_results(results, retained_per_bucket.len(), &mut self.reader);
    let Ok(Some(mut wave_budget)) = in_flight.disarm() else {
      drop(collected.slots);
      return Err(DirectPackSlabError::Unavailable);
    };
    if let Some(err) = collected.first_err {
      drop(collected.slots);
      drop(wave_budget);
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      return Err(err);
    }
    if self.remaining_extents.is_empty() {
      self.plan_budget = super::parallel_read::ShardBudgetGuard::empty();
    } else {
      self.plan_budget.release_part(popped_meta);
    }
    self.record_verified_wave(collected.verified_bytes, (wave_start, wave_end));
    record_direct_pack_l1_framed_bytes(collected.verified_bytes);
    record_direct_pack_recycled_slabs(collected.recycled_slabs);
    let mut slots_iter = collected.slots.into_iter();
    for &retained in retained_per_bucket {
      let Some(wire) = slots_iter.next().flatten() else {
        drop(slots_iter);
        drop(wave_budget);
        return Err(DirectPackSlabError::Corrupt);
      };
      let slab_budget = wave_budget.split(retained);
      self.ready_slabs.push_back(ReadyWireSlab {
        wire,
        budget: slab_budget,
      });
    }
    drop(slots_iter);
    drop(wave_budget);
    Ok(())
  }

  /// Packs owned `DirectBucketTask`s from pre-cloned `extra_readers` and `parked_reader` (bucket 0
  /// returns `parked_reader` iff more extents remain; buckets `1..N` set `return_reader: false` so
  /// helpers close extra `FdPermit`s immediately on completion rather than parking them in an
  /// unpolled `InFlight` reply channel).
  fn assemble_overlapped_tasks(
    &mut self,
    buckets: Vec<Vec<slates_store::verify::VerifiedExtent>>,
    (alloc_caps, wire_bufs): (Vec<usize>, Vec<Option<Vec<u8>>>),
    parked_reader: ParkedReader,
    extra_readers: Vec<ParkedReader>,
    mut cancel_guards: Vec<super::parallel_read::HelperCancelGuard>,
  ) -> Option<Vec<DirectBucketTask>> {
    let keep_reader = !self.remaining_extents.is_empty();
    let mut tasks = Vec::with_capacity(buckets.len());
    let mut bucket_iter = buckets
      .into_iter()
      .zip(alloc_caps)
      .zip(wire_bufs)
      .enumerate();
    let (first_idx, ((first_bucket, first_cap), first_buf)) = bucket_iter.next()?;
    let first_cancel = cancel_guards.pop()?;
    tasks.push(DirectBucketTask {
      bucket_idx: first_idx,
      extents: first_bucket,
      head: Vec::new(),
      alloc_cap: first_cap,
      wire_buf: first_buf,
      pack_len: self.pack_len,
      band_packet_cap: self.band_packet_cap,
      seal: self.seal,
      durable_end: self.durable_end,
      return_reader: keep_reader,
      parked_reader,
      cancel: first_cancel,
    });
    for ((bucket_idx, ((bucket, alloc_cap), wire_buf)), extra_reader) in
      bucket_iter.zip(extra_readers)
    {
      let cancel = cancel_guards.pop()?;
      tasks.push(DirectBucketTask {
        bucket_idx,
        extents: bucket,
        head: Vec::new(),
        alloc_cap,
        wire_buf,
        pack_len: self.pack_len,
        band_packet_cap: self.band_packet_cap,
        seal: self.seal,
        durable_end: self.durable_end,
        return_reader: false,
        parked_reader: extra_reader,
        cancel,
      });
    }
    Some(tasks)
  }

  /// Acquires cloned FDs and a `BatchCancelHandle` for `bucket_count` overlapped tasks before
  /// consuming `self.reader` or `buckets`.
  fn claim_overlapped_readers_and_cancel(
    &self,
    bucket_count: usize,
    permits: &mut Option<super::parallel_read::FdPermitBatch>,
  ) -> Option<(
    Vec<ParkedReader>,
    super::parallel_read::BatchCancelHandle,
    Vec<super::parallel_read::HelperCancelGuard>,
  )> {
    let base = self.reader.as_ref()?;
    let extras =
      Self::clone_extra_readers(&base.reader, bucket_count.saturating_sub(1), permits).ok()?;
    let (cancel_handle, cancel_guards) =
      super::parallel_read::BatchCancelHandle::claim(bucket_count).ok()?;
    Some((extras, cancel_handle, cancel_guards))
  }

  /// Non-blocking preparation of tasks, recycled slabs, budget, cloned FDs, and cancel guard for
  /// an overlapped wave `N+1`. On any transient resource miss, pushes all extents back onto
  /// `remaining_extents` and returns `None` cleanly.
  fn prepare_overlapped_wave(&mut self, workers: usize) -> Option<PreparedOverlappedWave> {
    use super::parallel_read::InFlightBatchGuard;
    let wave = self.pop_wave_extents(false);
    if wave.is_empty() {
      return None;
    }
    let desired_tasks = wave.len().min(workers).max(1);
    let (mut permits, actual_tasks) = Self::reserve_wave_extra_permits(desired_tasks, workers);
    let popped_meta = plan_extents_metadata_bytes(&wave);
    let Ok(bounds) = extent_wave_bounds(&wave) else {
      self.push_back_wave_tail(wave);
      return None;
    };
    let buckets = partition_direct_buckets(wave, actual_tasks);
    let Ok((min_wires, alloc_caps)) = self.measure_wave_budget(&buckets) else {
      self.push_back_wave_tail(buckets.into_iter().flatten().collect());
      return None;
    };
    let Some(acquired) = self.acquire_wave_budget_with_recycled(&min_wires, &alloc_caps) else {
      self.push_back_wave_tail(buckets.into_iter().flatten().collect());
      return None;
    };
    let AcquiredWaveSlabs {
      wire_bufs,
      retained_per_bucket,
      budget: wave_budget,
    } = acquired;
    let Some((extra_readers, cancel_handle, cancel_guards)) =
      self.claim_overlapped_readers_and_cancel(buckets.len(), &mut permits)
    else {
      drop(wire_bufs);
      drop(wave_budget);
      self.push_back_wave_tail(buckets.into_iter().flatten().collect());
      return None;
    };
    let Some(parked_reader) = self.reader.take() else {
      drop(cancel_guards);
      drop(cancel_handle);
      drop(extra_readers);
      drop(wire_bufs);
      drop(wave_budget);
      self.push_back_wave_tail(buckets.into_iter().flatten().collect());
      return None;
    };
    let in_flight = InFlightBatchGuard::new(wave_budget, cancel_handle);
    let tasks = self.assemble_overlapped_tasks(
      buckets,
      (alloc_caps, wire_bufs),
      parked_reader,
      extra_readers,
      cancel_guards,
    )?;
    Some(PreparedOverlappedWave {
      tasks,
      in_flight,
      retained_per_bucket,
      popped_meta,
      bounds,
    })
  }

  /// Launches wave `N+1` asynchronously onto `BulkPool` strictly BEFORE yielding wave `N`'s slab
  /// to socket send, capping wave `N+1` to [`Self::half_wave_budget_cap`] so wave `N` + wave `N+1`
  /// never double-exceed `ShardBudget`.
  async fn try_launch_overlapped_wave(&mut self) {
    let workers = crate::bulk_pool::worker_count();
    if workers == 0
      || self.pending_wave.is_some()
      || self.remaining_extents.is_empty()
      || self.reader.is_none()
      || !self.pending_head.is_empty()
    {
      return;
    }
    let Some(prepared) = self.prepare_overlapped_wave(workers) else {
      return;
    };
    let mut fut: DirectWaveFuture = Box::pin(crate::bulk_pool::run_batch(
      prepared.tasks,
      run_direct_bucket_task,
    ));
    let immediate = core::future::poll_fn(|cx| {
      core::task::Poll::Ready(match fut.as_mut().poll(cx) {
        core::task::Poll::Ready(results) => Some(results),
        core::task::Poll::Pending => None,
      })
    })
    .await;
    let state = match immediate {
      Some(results) => PendingWaveState::Ready(results),
      None => PendingWaveState::InFlight(fut),
    };
    self.pending_wave = Some(PendingDirectWave {
      state,
      in_flight: prepared.in_flight,
      retained_per_bucket: prepared.retained_per_bucket,
      popped_meta: prepared.popped_meta,
      bounds: prepared.bounds,
    });
  }

  /// Advances an active overlapped `pending_wave` once non-blockingly while wave `N` streams.
  async fn poll_pending_wave_once(&mut self) {
    let Some(pending) = self.pending_wave.as_mut() else {
      return;
    };
    if !matches!(pending.state, PendingWaveState::InFlight(_)) {
      return;
    }
    let done = core::future::poll_fn(|cx| {
      let PendingWaveState::InFlight(fut) = &mut pending.state else {
        return core::task::Poll::Ready(None);
      };
      match fut.as_mut().poll(cx) {
        core::task::Poll::Ready(results) => core::task::Poll::Ready(Some(results)),
        core::task::Poll::Pending => core::task::Poll::Ready(None),
      }
    })
    .await;
    if let Some(results) = done {
      pending.state = PendingWaveState::Ready(results);
    }
  }

  /// Awaits an already-launched [`PendingDirectWave`], queues its verified wire slabs, and
  /// increments [`PREFETCH_OVERLAP_HITS`].
  async fn complete_pending_wave(
    &mut self,
    pending: PendingDirectWave,
  ) -> Result<(), DirectStepError> {
    let PendingDirectWave {
      state,
      in_flight,
      retained_per_bucket,
      popped_meta,
      bounds,
    } = pending;
    let results = match state {
      PendingWaveState::Ready(results) => results,
      PendingWaveState::InFlight(fut) => fut.await,
    };
    self
      .finish_wave(
        results,
        in_flight,
        (&retained_per_bucket, popped_meta),
        bounds,
      )
      .map_err(DirectStepError::Terminal)?;
    let _ = crate::state::with_state_counted(|state| state.count(PREFETCH_OVERLAP_HITS, 1));
    Ok(())
  }

  /// Populates at least one slab into `self.ready_slabs` unless the entire pack is exhausted.
  async fn ensure_ready_slab(&mut self) -> Result<(), DirectStepError> {
    while self.ready_slabs.is_empty() {
      if let Some(pending) = self.pending_wave.take() {
        self.complete_pending_wave(pending).await?;
      } else if self.pending_inline.is_some() {
        self.produce_next_inline_slab().await?;
      } else if !self.remaining_extents.is_empty() {
        self.execute_next_wave().await?;
      } else if self.next_plan_offset < self.pack_len {
        self.plan_next_segment().await?;
      } else {
        break;
      }
    }
    Ok(())
  }

  /// Returns the next pre-framed wire slab carrying its live `ShardBudgetGuard` across emit,
  /// launching wave `N+1` asynchronously onto `BulkPool` before yielding wave `N` to socket send.
  async fn next_slab(
    &mut self,
  ) -> Result<crate::vcs_http::git::upload::DirectPackSlabStep, DirectStepError> {
    self.ensure_ready_slab().await?;
    if self.ready_slabs.is_empty() {
      return Ok(crate::vcs_http::git::upload::DirectPackSlabStep {
        bytes: Vec::new(),
        more: false,
        _budget: None,
      });
    }
    if self.pending_wave.is_none() {
      self.try_launch_overlapped_wave().await;
    } else {
      self.poll_pending_wave_once().await;
    }
    let Some(slab) = self.ready_slabs.pop_front() else {
      return Ok(crate::vcs_http::git::upload::DirectPackSlabStep {
        bytes: Vec::new(),
        more: false,
        _budget: None,
      });
    };
    if !self.emitted_any {
      let _ = crate::state::with_state_counted(|state| state.count(DIRECT_PACK_STREAMS, 1));
      self.emitted_any = true;
    }
    let more = self.has_more();
    let ReadyWireSlab { wire, budget } = slab;
    Ok(crate::vcs_http::git::upload::DirectPackSlabStep {
      bytes: wire,
      more,
      _budget: Some(budget),
    })
  }
}

/// Pre-validated inputs required to start [`DirectPackParallel`] on a fresh `offset == 0` pack.
struct DirectStartSpec {
  disk: slates_store::owner::StoreHandle,
  cursor: slates_git::store::packed::Waited,
  identity: slates_store::staging::Identity,
  window_bytes: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
  head: Vec<u8>,
  max_extent_bytes: usize,
  workers: usize,
}

/// Validates eligibility, live `ShardBudget` headroom, and capped `max_extent_bytes` before
/// acquiring an FD permit or issuing a `StoreOwner` plan RPC.
fn resolve_direct_pack_start(
  made: &slates_git::upload::Answer<Streamed>,
) -> Option<DirectStartSpec> {
  super::parallel_read::reclaim_settled_cancellations();
  let (head, band_packet_cap) = made.direct_pack_wire_spec()?;
  let cursor = made
    .pack_source()
    .and_then(Streamed::direct_pack_cursor)
    .filter(|c| c.offset == 0 && c.len > 0)?;
  let (window_bytes, depth) = shard_prefetch_params(0)?;
  if depth == 0 {
    return None;
  }
  let (disk, identity, admittable) = crate::state::with_state(|state| {
    let disk = state.vcs_disk.clone()?;
    let content = state.vcs_stores.content()?;
    let identity = content.object_identity(&cursor.pack);
    Some((disk, identity.0, state.store.admittable()))
  })
  .flatten()?;
  let workers = crate::bulk_pool::worker_count();
  let desired_extent =
    super::parallel_read::derived_extent_bytes(cursor.len, workers, None).ok()?;
  let max_extent_bytes = budget_capped_extent_bytes(
    desired_extent.get(),
    admittable,
    head.len(),
    band_packet_cap,
  )?;
  Some(DirectStartSpec {
    disk,
    cursor,
    identity,
    window_bytes,
    band_packet_cap,
    head: head.to_vec(),
    max_extent_bytes,
    workers,
  })
}

/// Attempts to initialize [`DirectPackParallel`] for a fresh `DirectPack` answer (`offset == 0`)
/// backed by `ShardState::vcs_disk`, returning `Ok(None)` when not eligible or when live budget /
/// FD permits cannot admit the first extent (seamless fallback to `Answer::write_within`).
async fn try_start_direct_pack_parallel(
  made: &slates_git::upload::Answer<Streamed>,
  resident: &mut crate::vcs_http::git::upload::Resident,
) -> Result<Option<Box<DirectPackParallel>>, crate::vcs_http::git::upload::DirectPackSlabError> {
  let Some(spec) = resolve_direct_pack_start(made) else {
    return Ok(None);
  };
  let Ok(reader_permit) = acquire_reader_fd_permit(spec.workers, false).await else {
    return Ok(None);
  };
  if !resident.is_empty() {
    let _ =
      crate::state::with_state_counted(|state| let_go_behind(state, resident, Some(spec.cursor)));
  }
  let seg_len = spec.cursor.len.min(MAX_PLAN_SEGMENT_BYTES);
  let Some(plan) = plan_payload_span_bounded(
    &spec.disk,
    spec.identity,
    spec.cursor.len,
    (0, seg_len),
    spec.max_extent_bytes,
  )
  .await?
  else {
    return Ok(None);
  };
  let mut stream = Box::new(DirectPackParallel {
    disk: spec.disk,
    pack_root: spec.cursor.pack,
    identity: spec.identity,
    pack_len: spec.cursor.len,
    window_bytes: spec.window_bytes,
    band_packet_cap: spec.band_packet_cap,
    pending_head: spec.head,
    max_extent_bytes: spec.max_extent_bytes,
    segment_wave_cap: 1,
    next_plan_offset: 0,
    seal: [0_u8; slates_store::log::SEAL_BYTES],
    durable_end: 0,
    reader: None,
    remaining_extents: std::collections::VecDeque::new(),
    plan_budget: super::parallel_read::ShardBudgetGuard::empty(),
    pending_inline: None,
    pending_wave: None,
    slab_pool: Vec::new(),
    ready_slabs: std::collections::VecDeque::new(),
    launched_first_wave: false,
    emitted_any: false,
  });
  match stream
    .install_segment(plan, (0, seg_len), reader_permit)
    .await
  {
    Ok(()) => Ok(Some(stream)),
    Err(DirectStepError::FallbackPreEmit) => Ok(None),
    Err(DirectStepError::Terminal(err)) => Err(err),
  }
}

/// Entrypoint driving [`PartialPackParallel`] and [`DirectPackParallel`] from
/// [`ShardStores::next_direct_pack_slab`].
async fn next_direct_pack_parallel_slab(
  made: &slates_git::upload::Answer<Streamed>,
  resident: &mut crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
) -> Option<
  Result<
    crate::vcs_http::git::upload::DirectPackSlabStep,
    crate::vcs_http::git::upload::DirectPackSlabError,
  >,
> {
  if let Some(partial) = prefetch.partial_stream.as_mut() {
    return match partial.next_slab().await {
      Ok(ok) => {
        if !ok.more {
          prefetch.partial_stream = None;
        }
        Some(Ok(ok))
      }
      Err(DirectStepError::FallbackPreEmit) => {
        prefetch.partial_stream = None;
        None
      }
      Err(DirectStepError::Terminal(err)) => {
        prefetch.partial_stream = None;
        Some(Err(err))
      }
    };
  }
  if prefetch.direct_stream.is_none() {
    match try_start_direct_pack_parallel(made, resident).await {
      Ok(Some(stream)) => prefetch.direct_stream = Some(stream),
      Ok(None) => return None,
      Err(err) => return Some(Err(err)),
    }
  }
  let step = prefetch.direct_stream.as_mut()?.next_slab().await;
  match step {
    Ok(ok) => {
      if !ok.more {
        prefetch.direct_stream = None;
      }
      Some(Ok(ok))
    }
    Err(DirectStepError::FallbackPreEmit) => {
      prefetch.direct_stream = None;
      None
    }
    Err(DirectStepError::Terminal(err)) => {
      prefetch.direct_stream = None;
      Some(Err(err))
    }
  }
}

/// Whether `cursor_idx` is already covered for the upcoming `DirectPack` turn without needing
/// prefetch work: either queued directly in `pack.direct_windows` or resident in `ContentStore`
/// while `!pack.is_waiting()` and a subsequent bypass window is already queued.
fn direct_cursor_covered(
  pack: &Streamed,
  prefetch: &PackPrefetch,
  (pack_id, total_len, window_bytes, cursor_idx): (slates_vcs::ContentId, u64, usize, u64),
) -> bool {
  pack.has_direct_window(cursor_idx)
    || (!pack.is_waiting()
      && prefetch.is_direct_window_resident(pack_id, total_len, window_bytes, cursor_idx)
      && pack
        .direct_window_next_index(window_bytes)
        .is_some_and(|next_idx| next_idx > cursor_idx))
}

/// Whether `cursor_idx` is already queued in `pack`, resident in `ContentStore`, or scheduled in
/// `prefetch` after `ensure_layout` + `enqueue_direct_windows`.
fn direct_cursor_ready_or_scheduled(
  pack: &Streamed,
  prefetch: &PackPrefetch,
  (pack_id, total_len, window_bytes, cursor_idx): (slates_vcs::ContentId, u64, usize, u64),
) -> bool {
  pack.has_direct_window(cursor_idx)
    || prefetch.is_direct_window_resident(pack_id, total_len, window_bytes, cursor_idx)
    || prefetch.find_slot(pack_id, cursor_idx).is_some()
}

/// Handles `depth == 0` in [`prepare_direct_pack_turn`]: drains any already-`Ready` (or `Failed`)
/// slot at `cursor_idx`, releases all remaining speculative `slots` and `layout` back to
/// `ShardBudget`, and falls back to `read_ahead` only if `cursor_idx` was neither supplied nor
/// rejected.
async fn prepare_direct_pack_depth_zero(
  pack: &mut Streamed,
  resident: &mut crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
  cursor: slates_git::store::packed::Waited,
  (window_bytes, cursor_idx): (usize, u64),
) {
  drain_ready_direct_windows(
    pack,
    prefetch,
    (cursor.pack, cursor.len, window_bytes, cursor_idx),
    1,
  );
  prefetch.release_speculative();
  if pack.has_direct_window(cursor_idx) || pack.direct_pack_cursor().is_none() {
    return;
  }
  let mut reads = ShardStores::pack_reads(pack);
  if reads.next.is_none() && reads.stopped.is_none() {
    reads.next = Some(cursor);
  }
  read_ahead(reads, resident).await;
}

/// Prepares verified `Away` windows for Path A (`Stage::DirectPack`) without inserting into
/// `ContentStore`, reusing windows prefetched before the previous TCP write and verifying every
/// BLAKE3 digest via `HashedWindowBuilder`.
async fn prepare_direct_pack_turn(
  pack: &mut Streamed,
  resident: &mut crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
  cursor: slates_git::store::packed::Waited,
) {
  prefetch.poll_once().await;
  let Some((window_bytes, depth)) = shard_prefetch_params(prefetch.slots_charged_bytes()) else {
    return;
  };
  if depth > 0 && !resident.is_empty() {
    let _ = crate::state::with_state_counted(|state| {
      let_go_behind(state, resident, Some(cursor));
    });
  }
  let step = to_u64(window_bytes).max(1);
  let cursor_idx = cursor.offset.checked_div(step).unwrap_or(0);
  if direct_cursor_covered(
    pack,
    prefetch,
    (cursor.pack, cursor.len, window_bytes, cursor_idx),
  ) {
    return;
  }
  if depth == 0 {
    prepare_direct_pack_depth_zero(pack, resident, prefetch, cursor, (window_bytes, cursor_idx))
      .await;
    return;
  }
  if prefetch.is_slot_failed(cursor.pack, cursor_idx) {
    drain_ready_direct_windows(
      pack,
      prefetch,
      (cursor.pack, cursor.len, window_bytes, cursor_idx),
      1,
    );
    return;
  }
  prefetch.ensure_layout(cursor.pack, cursor.len);
  prefetch.enqueue_direct_windows(
    (cursor.pack, cursor.len, window_bytes),
    (cursor_idx, depth),
    |idx| pack.has_direct_window(idx),
    false,
  );
  if !direct_cursor_ready_or_scheduled(
    pack,
    prefetch,
    (cursor.pack, cursor.len, window_bytes, cursor_idx),
  ) {
    prepare_direct_pack_depth_zero(pack, resident, prefetch, cursor, (window_bytes, cursor_idx))
      .await;
    return;
  }
  let want = usize::try_from(LOOK_AHEAD_WINDOWS)
    .unwrap_or(1)
    .max(1)
    .min(depth);
  let targets: Vec<u64> = (cursor_idx..cursor_idx.saturating_add(to_u64(want)))
    .filter(|&idx| prefetch.find_slot(cursor.pack, idx).is_some())
    .collect();
  if !targets.is_empty() {
    prefetch
      .await_indices(cursor.pack, &targets, cursor_idx, window_bytes)
      .await;
  }
  drain_ready_direct_windows(
    pack,
    prefetch,
    (cursor.pack, cursor.len, window_bytes, cursor_idx),
    want,
  );
}

/// Outcome of draining one index inside [`drain_ready_direct_windows`].
enum DirectDrain {
  /// Continue to the next index in `0..max_supply`.
  Continue,
  /// Stop draining further indices this turn.
  Stop,
}

/// Handles one slot at `pos` (`offset` from `start_idx`) for [`drain_ready_direct_windows`]:
/// supplies `Ready` windows, immediately rejects `Failed` at `offset == 0`, and leaves `Failed`
/// at `offset > 0` as a 0-byte tombstone so `kick_direct_pack_prefetch` never re-launches it.
fn drain_direct_slot(
  pack: &mut Streamed,
  prefetch: &mut PackPrefetch,
  pos: usize,
  offset: usize,
  overlap_hits: &mut u64,
) -> DirectDrain {
  match prefetch.slots.get(pos).map(|s| &s.state) {
    Some(PrefetchSlotState::InFlight(_)) | None => return DirectDrain::Stop,
    Some(PrefetchSlotState::Failed(_)) if offset > 0 => return DirectDrain::Stop,
    _ => {}
  }
  let slot = prefetch.take_slot(pos);
  match slot.state {
    PrefetchSlotState::Ready(hashed) => {
      if slot.overlapped {
        *overlap_hits = overlap_hits.saturating_add(1);
      }
      prefetch.handed_bytes = prefetch.handed_bytes.saturating_add(slot.charged);
      pack.supply_direct_window(slates_git::upload::DirectWindow {
        pack: slot.pack,
        len: slot.total_len,
        index: slot.index,
        hashed,
      });
      DirectDrain::Continue
    }
    PrefetchSlotState::Failed(_) => {
      prefetch.release(slot.charged);
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      pack.reject_direct_window();
      prefetch.clear();
      DirectDrain::Stop
    }
    PrefetchSlotState::InFlight(_) => {
      prefetch.release(slot.charged);
      DirectDrain::Stop
    }
  }
}

/// Pops up to `max_supply` completed `DirectPack` bypass windows starting at `start_idx`,
/// skipping indices already queued in `pack` or resident in `ContentStore`, rejecting any failure
/// immediately once reached (`offset == 0`), and leaving future failures (`offset > 0`) as 0-byte
/// tombstones.
fn drain_ready_direct_windows(
  pack: &mut Streamed,
  prefetch: &mut PackPrefetch,
  (pack_id, total_len, window_bytes, start_idx): (slates_vcs::ContentId, u64, usize, u64),
  max_supply: usize,
) {
  let mut overlap_hits = 0_u64;
  for offset in 0..max_supply {
    let idx = start_idx.saturating_add(to_u64(offset));
    if pack.has_direct_window(idx) {
      continue;
    }
    let Some(pos) = prefetch.find_slot(pack_id, idx) else {
      if prefetch.is_direct_window_resident(pack_id, total_len, window_bytes, idx) {
        continue;
      }
      break;
    };
    if matches!(
      drain_direct_slot(pack, prefetch, pos, offset, &mut overlap_hits),
      DirectDrain::Stop
    ) {
      break;
    }
  }
  if overlap_hits > 0 {
    let _ =
      crate::state::with_state_counted(|state| state.count(PREFETCH_OVERLAP_HITS, overlap_hits));
  }
}

/// Launches the next bounded batch of Path A `DirectPack` `Away` windows into `prefetch` and
/// polls once non-blockingly so `StoreHandle::piece` requests overlap the upcoming TCP write.
async fn kick_direct_pack_prefetch(
  pack: &Streamed,
  prefetch: &mut PackPrefetch,
  cursor: slates_git::store::packed::Waited,
) {
  let Some((window_bytes, depth)) = shard_prefetch_params(prefetch.slots_charged_bytes()) else {
    return;
  };
  if depth == 0 {
    return;
  }
  let step = to_u64(window_bytes).max(1);
  let cursor_idx = cursor.offset.checked_div(step).unwrap_or(0);
  let start_idx = if !pack.has_direct_window(cursor_idx)
    && !prefetch.is_direct_window_resident(cursor.pack, cursor.len, window_bytes, cursor_idx)
  {
    cursor_idx
  } else {
    let Some(next_idx) = pack.direct_window_next_index(window_bytes) else {
      return;
    };
    next_idx
  };
  prefetch.ensure_layout(cursor.pack, cursor.len);
  prefetch.enqueue_direct_windows(
    (cursor.pack, cursor.len, window_bytes),
    (start_idx, depth),
    |idx| pack.has_direct_window(idx),
    true,
  );
  if prefetch.slots.is_empty() {
    prefetch.release_layout();
    return;
  }
  prefetch.poll_once().await;
}

/// Source satisfying one planned Path B look-ahead window in [`await_path_b_batch`].
enum PathBSource {
  Resident,
  Prefetch(slates_vcs::ContentId, u64),
  Fallback(Option<BringBackFuture>),
}

/// Prepares Path B (`Order`/`Loose`/`Copy`/`Checking`) windows ahead of the next turn: releases
/// windows behind the cursor first (keeping `Resident` bounded to `<= LOOK_AHEAD_WINDOWS + 1`),
/// then consumes any already-prefetched verified windows instantaneously via
/// [`super::read_through::install_brought_window`].
async fn prepare_path_b_turn(
  reads: crate::vcs_http::git::upload::PackReads,
  resident: &mut crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
) {
  if reads.next.is_some() {
    let _ = crate::state::with_state_counted(|state| let_go_behind(state, resident, reads.next));
  }
  prefetch.poll_once().await;
  let needed = collect_ahead_needed(reads.next, resident);
  let mut all = Vec::with_capacity(needed.len().saturating_add(1));
  if let Some(stopped) = reads.stopped {
    all.push(stopped);
  }
  all.extend(needed);
  let plans = plan_ahead_batch(all, resident);
  if plans.is_empty() {
    if shard_prefetch_params(prefetch.slots_charged_bytes()).is_some_and(|(_, depth)| depth == 0) {
      prefetch.release_speculative();
    }
    note_peak(resident);
    return;
  }
  let (stopped_n, ahead_n) =
    await_path_b_batch(plans, reads.stopped, reads.next, resident, prefetch).await;
  if stopped_n > 0 {
    let _ = crate::state::with_state_counted(|state| state.count(STOPPED_BROUGHT, stopped_n));
  }
  if ahead_n > 0 {
    let _ = crate::state::with_state_counted(|state| state.count(AHEAD_BROUGHT, ahead_n));
  }
  note_peak(resident);
}

/// Result of bringing back one `Away` window via `read_through::bring_back_window`.
type BroughtResult =
  Result<Option<super::read_through::BroughtWindow>, super::read_through::ReadThroughRefused>;

/// Prunes speculative `prefetch.slots` (and any cached `layout`) not needed by any `away` plan in
/// `plans`, releasing their `ShardBudget` before launching `PathBSource::Fallback` or when
/// `depth == 0` so Path B matches Path A's `depth == 0` budget hygiene.
fn prune_unused_path_b_prefetch(prefetch: &mut PackPrefetch, plans: &[AheadPlan], step: u64) {
  if let Some(layout) = prefetch.layout.take() {
    prefetch.release(layout.charged);
  }
  prefetch.prune_where(|slot| {
    plans.iter().any(|plan| {
      plan.away
        && plan.waited.pack == slot.pack
        && plan.waited.offset.checked_div(step).unwrap_or(0) == slot.index
    })
  });
}

/// Awaits all planned Path B windows (reusing in-flight/ready [`PackPrefetch`] slots while driving
/// background prefetch slots concurrently) and installs them into `ContentStore` and `resident`.
async fn await_path_b_batch(
  plans: Vec<AheadPlan>,
  stopped: Option<slates_git::store::packed::Waited>,
  next: Option<slates_git::store::packed::Waited>,
  resident: &mut crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
) -> (u64, u64) {
  let step = crate::state::with_state(|state| {
    state
      .vcs_stores
      .content()
      .map(|content| to_u64(content.window()).max(1))
  })
  .flatten()
  .unwrap_or(1);
  let needs_fallback = plans.iter().any(|plan| {
    plan.away
      && prefetch
        .find_slot(
          plan.waited.pack,
          plan.waited.offset.checked_div(step).unwrap_or(0),
        )
        .is_none()
  });
  let depth_zero =
    shard_prefetch_params(prefetch.slots_charged_bytes()).is_some_and(|(_, depth)| depth == 0);
  if needs_fallback || depth_zero {
    prune_unused_path_b_prefetch(prefetch, &plans, step);
  }
  let mut sources: Vec<PathBSource> = plans
    .iter()
    .map(|plan| {
      if !plan.away {
        return PathBSource::Resident;
      }
      let idx = plan.waited.offset.checked_div(step).unwrap_or(0);
      if prefetch.find_slot(plan.waited.pack, idx).is_some() {
        PathBSource::Prefetch(plan.waited.pack, idx)
      } else {
        PathBSource::Fallback(Some(
          Box::pin(bring_back_window_within(plan.waited)) as BringBackFuture
        ))
      }
    })
    .collect();
  let mut fallback_results: Vec<Option<BroughtResult>> = (0..sources.len()).map(|_| None).collect();
  poll_path_b_sources(&mut sources, &mut fallback_results, prefetch, step).await;
  install_path_b_results(
    plans,
    (sources, fallback_results),
    (stopped, next),
    resident,
    prefetch,
  )
}

/// Performs one non-blocking poll pass across all Path B `sources` and active [`PackPrefetch`]
/// slots, returning `true` if any required source is still pending.
fn poll_path_b_once(
  sources: &mut [PathBSource],
  fallback_results: &mut [Option<BroughtResult>],
  prefetch: &mut PackPrefetch,
  cx: &mut core::task::Context<'_>,
) -> bool {
  prefetch.poll_nonblocking(cx);
  let mut pending = false;
  for (idx, source) in sources.iter_mut().enumerate() {
    match source {
      PathBSource::Resident => {}
      PathBSource::Prefetch(pack, win_idx) => {
        let running = prefetch
          .find_slot(*pack, *win_idx)
          .and_then(|pos| prefetch.slots.get(pos))
          .is_some_and(|slot| matches!(slot.state, PrefetchSlotState::InFlight(_)));
        pending |= running;
      }
      PathBSource::Fallback(slot) => {
        if let Some(fut) = slot.as_mut() {
          match fut.as_mut().poll(cx) {
            core::task::Poll::Ready(out) => {
              *slot = None;
              if let Some(dst) = fallback_results.get_mut(idx) {
                *dst = Some(out);
              }
            }
            core::task::Poll::Pending => pending = true,
          }
        }
      }
    }
  }
  pending
}

/// Fails all still-pending Path B `Prefetch` and `Fallback` sources when active patience expires.
fn fail_pending_path_b_sources(
  sources: &mut [PathBSource],
  fallback_results: &mut [Option<BroughtResult>],
  prefetch: &mut PackPrefetch,
  step: u64,
  reason: Option<&str>,
) {
  let mut freed = 0_u64;
  let mut timed_out_prefetch = false;
  for (idx, source) in sources.iter_mut().enumerate() {
    match source {
      PathBSource::Resident => {}
      PathBSource::Prefetch(pack, win_idx) => {
        if let Some(pos) = prefetch.find_slot(*pack, *win_idx)
          && let Some(slot) = prefetch.slots.get_mut(pos)
          && matches!(slot.state, PrefetchSlotState::InFlight(_))
        {
          let err = match reason {
            None => {
              timed_out_prefetch = true;
              super::read_through::ReadThroughRefused::Unanswered {
                at: win_idx.saturating_mul(step),
              }
            }
            Some(msg) => super::read_through::ReadThroughRefused::Owner(msg.to_owned()),
          };
          freed = freed.saturating_add(slot.mark_failed(err));
        }
      }
      PathBSource::Fallback(slot) => {
        if slot.take().is_some() {
          let _ =
            crate::state::with_state_counted(|state| state.count(BRING_BACK_PAST_PATIENCE, 1));
          if let Some(dst) = fallback_results.get_mut(idx) {
            *dst = Some(Err(super::read_through::ReadThroughRefused::NoStore));
          }
        }
      }
    }
  }
  if timed_out_prefetch {
    let _ = crate::state::with_state(|state| state.count(super::read_through::UNANSWERED, 1));
  }
  if freed > 0 {
    prefetch.release(freed);
  }
}

/// Polls all active Path B fallback futures and [`PackPrefetch`] slots concurrently, enforcing
/// `read_patience_ns()` strictly around the active wait so slow peer TCP writes never expire
/// `StoreOwner` patience.
async fn poll_path_b_sources(
  sources: &mut [PathBSource],
  fallback_results: &mut [Option<BroughtResult>],
  prefetch: &mut PackPrefetch,
  step: u64,
) {
  let still_pending = core::future::poll_fn(|cx| {
    core::task::Poll::Ready(poll_path_b_once(sources, fallback_results, prefetch, cx))
  })
  .await;
  if !still_pending {
    return;
  }
  let wait = core::future::poll_fn(|cx| {
    if poll_path_b_once(sources, fallback_results, prefetch, cx) {
      core::task::Poll::Pending
    } else {
      core::task::Poll::Ready(())
    }
  });
  match slates_rt::futures::within(super::read_through::read_patience_ns(), wait).await {
    Ok(Some(())) => {}
    Ok(None) => fail_pending_path_b_sources(sources, fallback_results, prefetch, step, None),
    Err(refused) => {
      let msg = format!("{refused:?}");
      fail_pending_path_b_sources(sources, fallback_results, prefetch, step, Some(&msg));
    }
  }
}

/// Consumes one completed [`PackPrefetch`] slot for Path B and installs its verified bytes into
/// `ContentStore` without any disk or IPC wait.
fn take_path_b_prefetch_result(
  prefetch: &mut PackPrefetch,
  (pack, win_idx): (slates_vcs::ContentId, u64),
  plan: &AheadPlan,
  overlap_hits: &mut u64,
) -> Option<BroughtResult> {
  let pos = prefetch.find_slot(pack, win_idx)?;
  let slot = prefetch.take_slot(pos);
  prefetch.release(slot.charged);
  match slot.state {
    PrefetchSlotState::Ready(hashed) => {
      if slot.overlapped {
        *overlap_hits = overlap_hits.saturating_add(1);
      }
      Some(super::read_through::install_brought_window(
        plan.waited.pack,
        plan.window,
        &hashed,
      ))
    }
    PrefetchSlotState::Failed(err) => Some(Err(err)),
    PrefetchSlotState::InFlight(_) => None,
  }
}

/// Records one ready Path B window in `resident`, updating stopped/ahead counters and
/// `BROUGHT_AGAIN`.
fn record_path_b_brought(
  resident: &mut crate::vcs_http::git::upload::Resident,
  (pack, end, window): (slates_vcs::ContentId, u64, slates_vcs::ContentId),
  (bytes, pin): (u64, super::named_objects::ReadPin),
  (is_stopped, next): (bool, Option<slates_git::store::packed::Waited>),
  (stopped_n, ahead_n): (&mut u64, &mut u64),
) {
  let again = resident.push(
    crate::vcs_http::git::upload::Brought {
      pack,
      end,
      window,
      pinned: is_stopped.then_some(next).flatten(),
    },
    pin,
  );
  if bytes == 0 {
    return;
  }
  if is_stopped {
    *stopped_n = stopped_n.saturating_add(1);
  } else {
    *ahead_n = ahead_n.saturating_add(1);
  }
  if again {
    let _ = crate::state::with_state_counted(|state| state.count(BROUGHT_AGAIN, 1));
  }
}

/// Installs completed Path B windows into `ContentStore` and `resident`, counting overlap hits,
/// stopped bring-backs, ahead bring-backs, and repeated bring-backs.
fn install_path_b_results(
  plans: Vec<AheadPlan>,
  (sources, fallback_results): (Vec<PathBSource>, Vec<Option<BroughtResult>>),
  (stopped, next): (
    Option<slates_git::store::packed::Waited>,
    Option<slates_git::store::packed::Waited>,
  ),
  resident: &mut crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
) -> (u64, u64) {
  let (mut stopped_n, mut ahead_n, mut overlap_hits) = (0_u64, 0_u64, 0_u64);
  for (idx, ((plan, source), fallback)) in plans
    .into_iter()
    .zip(sources)
    .zip(fallback_results)
    .enumerate()
  {
    let res = match source {
      PathBSource::Resident => None,
      PathBSource::Fallback(_) => fallback,
      PathBSource::Prefetch(pack, win_idx) => {
        let Some(brought) =
          take_path_b_prefetch_result(prefetch, (pack, win_idx), &plan, &mut overlap_hits)
        else {
          continue;
        };
        Some(brought)
      }
    };
    let (pack, end, window, waited) = (plan.waited.pack, plan.end, plan.window, plan.waited);
    let AheadFetched::Ready(bytes, pin) = finish_ahead_result(window, plan.pre_pin, res) else {
      continue;
    };
    let is_stopped = idx == 0 && stopped == Some(waited);
    record_path_b_brought(
      resident,
      (pack, end, window),
      (bytes, pin),
      (is_stopped, next),
      (&mut stopped_n, &mut ahead_n),
    );
  }
  if overlap_hits > 0 {
    let _ =
      crate::state::with_state_counted(|state| state.count(PREFETCH_OVERLAP_HITS, overlap_hits));
  }
  (stopped_n, ahead_n)
}

/// Collects up to `depth` upcoming `AwayWindowSpec`s for Path B prefetch, excluding windows
/// already pinned in `resident`, and records any `partition_point` window jumps under
/// [`PATH_B_WINDOW_JUMPS`].
fn collect_path_b_prefetch_specs(
  pack: &Streamed,
  resident: &crate::vcs_http::git::upload::Resident,
  depth: usize,
) -> Vec<super::read_through::AwayWindowSpec> {
  let ask = depth.saturating_add(usize::try_from(LOOK_AHEAD_WINDOWS).unwrap_or(2));
  let jumps_before = pack.counters().path_b_window_jumps;
  let specs = crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let upcoming = pack.upcoming_pack_windows(content, ask);
    let mut specs = Vec::with_capacity(depth);
    for waited in upcoming {
      if specs.len() >= depth {
        break;
      }
      let Ok(Some(spec)) = super::read_through::away_window_spec(state, waited) else {
        continue;
      };
      if resident
        .iter()
        .any(|held| held.window == spec.expected_window)
      {
        continue;
      }
      specs.push(spec);
    }
    Some(specs)
  })
  .flatten()
  .unwrap_or_default();
  let jumps = pack
    .counters()
    .path_b_window_jumps
    .saturating_sub(jumps_before);
  if jumps > 0 {
    let _ = crate::state::with_state_counted(|state| state.count(PATH_B_WINDOW_JUMPS, jumps));
  }
  specs
}

/// Peeks `pack.reading_next()` without disturbing `Upload::waiting` (only safe when `!is_waiting()`).
fn peek_path_b_next(pack: &Streamed) -> Option<slates_git::store::packed::Waited> {
  if pack.is_waiting() {
    None
  } else {
    pack.pack_reads().0
  }
}

/// Prunes stale speculative slots and enqueues up to `depth` upcoming Path B windows into `prefetch`.
fn enqueue_path_b_specs(
  prefetch: &mut PackPrefetch,
  specs: Vec<super::read_through::AwayWindowSpec>,
  depth: usize,
) {
  prefetch.prune_where(|slot| {
    specs
      .iter()
      .any(|spec| spec.pack == slot.pack && spec.index == slot.index)
  });
  for spec in specs {
    if prefetch.slots.len() >= depth || !prefetch.enqueue_spec(spec, true) {
      break;
    }
  }
}

/// Launches the next bounded batch of Path B upcoming `Away` windows into `prefetch` and polls
/// once non-blockingly so `StoreHandle::piece` reads overlap the upcoming TCP write.
/// Short-circuits without calling `upcoming_pack_windows` when the queue is already full
/// (`slots.len() >= depth`) and `pack.reading_next()` is unchanged (W13.2-A3a).
async fn kick_path_b_prefetch(
  pack: &Streamed,
  resident: &crate::vcs_http::git::upload::Resident,
  prefetch: &mut PackPrefetch,
) {
  let Some((_, depth)) = shard_prefetch_params(prefetch.slots_charged_bytes()) else {
    return;
  };
  if depth == 0 {
    prefetch.release_speculative();
    return;
  }
  let current_next = peek_path_b_next(pack);
  if current_next.is_some()
    && prefetch.slots.len() >= depth
    && prefetch.last_path_b_next == current_next
  {
    prefetch.poll_once().await;
    return;
  }
  prefetch.last_path_b_next = current_next;
  let specs = collect_path_b_prefetch_specs(pack, resident, depth);
  enqueue_path_b_specs(prefetch, specs, depth);
  prefetch.poll_once().await;
}

/// A fetch's look-ahead (A-864 piece 2; main 01a20182's ruling of 2026-11-22): before its next turn, off the turn, the
/// windows its cursor has passed let go ([`let_go_behind`]), then the let-go window its last turn stopped at, and those
/// of the [`LOOK_AHEAD_WINDOWS`] its next turn reads first, brought back from the node's store; the turn then reads on without meeting one, and one reading past them stops cleanly at a
/// unit's boundary, nothing of it written (`slates_git::store::Upload::waiting`).
pub(crate) async fn read_ahead(
  reads: crate::vcs_http::git::upload::PackReads,
  resident: &mut crate::vcs_http::git::upload::Resident,
) {
  // What the cursor has passed is let go first, so the windows brought back for this turn never sit beside those of the
  // last (main 01a20182, 2026-11-25: TSan diag 8 held four, the last turn's two and this one's two, against a turn's
  // look-ahead and the window it stopped at).
  if reads.next.is_some() {
    let _ = crate::state::with_state_counted(|state| let_go_behind(state, resident, reads.next));
  }
  let needed = collect_ahead_needed(reads.next, resident);
  let (stopped_n, ahead_n) = match reads.stopped {
    Some(stopped) => read_ahead_stopped(stopped, reads.next, needed, resident).await,
    None => (0, read_ahead_needed(needed, resident).await),
  };
  if stopped_n > 0 {
    let _ = crate::state::with_state_counted(|state| state.count(STOPPED_BROUGHT, stopped_n));
  }
  if ahead_n > 0 {
    let _ = crate::state::with_state_counted(|state| state.count(AHEAD_BROUGHT, ahead_n));
  }
  note_peak(resident);
}

/// Brings back a stopped window together with any look-ahead windows `needed`.
async fn read_ahead_stopped(
  stopped: slates_git::store::packed::Waited,
  next: Option<slates_git::store::packed::Waited>,
  needed: Vec<slates_git::store::packed::Waited>,
  resident: &mut crate::vcs_http::git::upload::Resident,
) -> (u64, u64) {
  if !needed.is_empty() {
    return brought_batch_with_stopped(stopped, next, needed, resident).await;
  }
  let brought = u64::from(
    brought_one(stopped, resident, next)
      .await
      .is_some_and(|bytes| bytes > 0),
  );
  (brought, 0)
}

/// Brings back look-ahead windows `needed`, pipelining them concurrently when multiple windows are
/// absent.
async fn read_ahead_needed(
  needed: Vec<slates_git::store::packed::Waited>,
  resident: &mut crate::vcs_http::git::upload::Resident,
) -> u64 {
  if needed.len() > 1 {
    return brought_batch(needed, resident).await;
  }
  let mut brought = 0_u64;
  for waited in needed {
    if brought_one(waited, resident, None)
      .await
      .is_some_and(|bytes| bytes > 0)
    {
      brought = brought.saturating_add(1);
    }
  }
  brought
}

/// Collects the up-to-[`LOOK_AHEAD_WINDOWS`] windows starting at `next` that are not yet tracked
/// in `resident`.
fn collect_ahead_needed(
  next: Option<slates_git::store::packed::Waited>,
  resident: &crate::vcs_http::git::upload::Resident,
) -> Vec<slates_git::store::packed::Waited> {
  let Some(next) = next else {
    return Vec::new();
  };
  crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let window = to_u64(content.window()).max(1);
    let first = next.offset.checked_div(window).unwrap_or(0);
    // Bound look-ahead to the number of windows the shard can currently admit (at least 1 for
    // `first`) so a second speculative window never races and steals the last free window of
    // budget from `first` under tight `depth == 0` fallback.
    let count = state
      .store
      .admittable()
      .checked_div(window)
      .unwrap_or(1)
      .clamp(1, LOOK_AHEAD_WINDOWS);
    Some(
      (first..first.saturating_add(count))
        .map(|index| index.saturating_mul(window).max(next.offset))
        .filter(|offset| *offset < next.len)
        .filter_map(|offset| {
          let (id, _, _) = content.window_holding(&next.pack, next.len, offset)?;
          (!resident.iter().any(|held| held.window == id))
            .then_some(slates_git::store::packed::Waited { offset, ..next })
        })
        .collect::<Vec<_>>(),
    )
  })
  .flatten()
  .unwrap_or_default()
}

/// Brings back a stopped window together with look-ahead windows in one concurrent batch, pinning
/// the stopped window to `next` and counting stopped vs look-ahead bring-backs separately.
async fn brought_batch_with_stopped(
  stopped: slates_git::store::packed::Waited,
  next: Option<slates_git::store::packed::Waited>,
  mut needed: Vec<slates_git::store::packed::Waited>,
  resident: &mut crate::vcs_http::git::upload::Resident,
) -> (u64, u64) {
  let mut all = Vec::with_capacity(needed.len().saturating_add(1));
  all.push(stopped);
  all.append(&mut needed);
  let plans = plan_ahead_batch(all, resident);
  if plans.is_empty() {
    return (0, 0);
  }
  let futures: Vec<Option<BringBackFuture>> = plans
    .iter()
    .map(|plan| {
      plan
        .away
        .then(|| Box::pin(bring_back_window_within(plan.waited)) as BringBackFuture)
    })
    .collect();
  let results = poll_ahead_futures(futures).await;
  let (mut stopped_n, mut ahead_n) = (0_u64, 0_u64);
  for (idx, (plan, res)) in plans.into_iter().zip(results).enumerate() {
    let AheadFetched::Ready(bytes, pin) = finish_ahead_result(plan.window, plan.pre_pin, res)
    else {
      continue;
    };
    let is_stopped = idx == 0 && plan.waited == stopped;
    let again = resident.push(
      crate::vcs_http::git::upload::Brought {
        pack: plan.waited.pack,
        end: plan.end,
        window: plan.window,
        pinned: is_stopped.then_some(next).flatten(),
      },
      pin,
    );
    if bytes > 0 {
      if is_stopped {
        stopped_n = stopped_n.saturating_add(1);
      } else {
        ahead_n = ahead_n.saturating_add(1);
      }
      if again {
        let _ = crate::state::with_state_counted(|state| state.count(BROUGHT_AGAIN, 1));
      }
    }
  }
  (stopped_n, ahead_n)
}

/// Planned look-ahead window pre-pinned before concurrent bring-back in [`brought_batch`].
struct AheadPlan {
  waited: slates_git::store::packed::Waited,
  window: slates_vcs::ContentId,
  end: u64,
  away: bool,
  pre_pin: super::named_objects::ReadPin,
}

/// Result of fetching one planned look-ahead window.
enum AheadFetched {
  Ready(u64, super::named_objects::ReadPin),
  Refused,
}

/// Type alias for one in-flight `bring_back_window_within` future in [`brought_batch`].
type BringBackFuture = core::pin::Pin<
  Box<
    dyn core::future::Future<
        Output = Result<
          Option<super::read_through::BroughtWindow>,
          super::read_through::ReadThroughRefused,
        >,
      > + Send,
  >,
>;

/// Resolves and pre-pins every distinct look-ahead window in `needed` in a single shard state pass
/// so concurrent bring-back cannot race with eviction.
fn plan_ahead_batch(
  needed: Vec<slates_git::store::packed::Waited>,
  resident: &crate::vcs_http::git::upload::Resident,
) -> Vec<AheadPlan> {
  let meta = crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let mut rows = Vec::with_capacity(needed.len());
    for waited in needed {
      let Some((window, start, len)) =
        content.window_holding(&waited.pack, waited.len, waited.offset)
      else {
        continue;
      };
      if resident.iter().any(|held| held.window == window)
        || rows.iter().any(|(_, seen, _, _)| *seen == window)
      {
        continue;
      }
      let away = content.is_away(&window);
      rows.push((waited, window, start.saturating_add(len), away));
    }
    Some(rows)
  })
  .flatten()
  .unwrap_or_default();
  meta
    .into_iter()
    .map(|(waited, window, end, away)| AheadPlan {
      waited,
      window,
      end,
      away,
      pre_pin: super::named_objects::pin_windows(vec![window]),
    })
    .collect()
}

/// Polls all in-flight look-ahead window futures concurrently so every window's `PIECE_BYTES`
/// requests land in `slates-store` in a single batch.
async fn poll_ahead_futures(
  mut futures: Vec<Option<BringBackFuture>>,
) -> Vec<
  Option<
    Result<Option<super::read_through::BroughtWindow>, super::read_through::ReadThroughRefused>,
  >,
> {
  let mut results: Vec<
    Option<
      Result<Option<super::read_through::BroughtWindow>, super::read_through::ReadThroughRefused>,
    >,
  > = (0..futures.len()).map(|_| None).collect();
  let mut remaining = futures.iter().filter(|slot| slot.is_some()).count();
  core::future::poll_fn(|cx| {
    for (idx, slot) in futures.iter_mut().enumerate() {
      let Some(fut) = slot.as_mut() else {
        continue;
      };
      if let core::task::Poll::Ready(out) = fut.as_mut().poll(cx) {
        *slot = None;
        if let Some(dst) = results.get_mut(idx) {
          *dst = Some(out);
        }
        remaining = remaining.saturating_sub(1);
      }
    }
    if remaining == 0 {
      core::task::Poll::Ready(())
    } else {
      core::task::Poll::Pending
    }
  })
  .await;
  results
}

/// Finalizes one fetched look-ahead window into [`AheadFetched`], counting refusals identically to
/// [`bring_back_pinned`].
fn finish_ahead_result(
  window: slates_vcs::ContentId,
  pre_pin: super::named_objects::ReadPin,
  result: Option<
    Result<Option<super::read_through::BroughtWindow>, super::read_through::ReadThroughRefused>,
  >,
) -> AheadFetched {
  match result {
    None => AheadFetched::Ready(0, pre_pin),
    Some(Ok(Some(brought))) => AheadFetched::Ready(brought.len, brought.pin),
    Some(Ok(None)) => {
      if window_resident(&window) {
        AheadFetched::Ready(0, pre_pin)
      } else {
        AheadFetched::Refused
      }
    }
    Some(Err(_)) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      AheadFetched::Refused
    }
  }
}

/// Brings back multiple look-ahead windows (`LOOK_AHEAD_WINDOWS = 2`) concurrently, pipelining
/// their `slates-store` piece reads into a single cross-thread round-trip, then records them in
/// `resident` in order.
async fn brought_batch(
  needed: Vec<slates_git::store::packed::Waited>,
  resident: &mut crate::vcs_http::git::upload::Resident,
) -> u64 {
  let plans = plan_ahead_batch(needed, resident);
  if plans.is_empty() {
    return 0;
  }
  let futures: Vec<Option<BringBackFuture>> = plans
    .iter()
    .map(|plan| {
      plan
        .away
        .then(|| Box::pin(bring_back_window_within(plan.waited)) as BringBackFuture)
    })
    .collect();
  let results = poll_ahead_futures(futures).await;
  let mut windows = 0_u64;
  for (plan, res) in plans.into_iter().zip(results) {
    let AheadFetched::Ready(bytes, pin) = finish_ahead_result(plan.window, plan.pre_pin, res)
    else {
      continue;
    };
    let again = resident.push(
      crate::vcs_http::git::upload::Brought {
        pack: plan.waited.pack,
        end: plan.end,
        window: plan.window,
        pinned: None,
      },
      pin,
    );
    if bytes > 0 {
      windows = windows.saturating_add(1);
      if again {
        let _ = crate::state::with_state_counted(|state| state.count(BROUGHT_AGAIN, 1));
      }
    }
  }
  windows
}

/// Format: the most windows one fetch's answer held brought back at once (A-864 piece 3: a turn's look-ahead and the
/// window it stopped at, never its pack's). Format: a counter name, a peak, not a sum.
pub(crate) const PEAK_WINDOWS: &str = "vcs_store.git_resident.peak_windows";
/// Counter: windows a fetch's read stopped at, held past a let-go behind its cursor because the stream still reads the
/// object they were brought back for (`Brought::pinned`; goal 93, r130). Format: a counter name.
pub(crate) const PINNED_HELD: &str = "vcs_store.git_resident.pinned_held";
/// Counter: windows a fetch brought back and let go again once its cursor passed them (A-864 piece 3). Format: a counter
/// name.
pub(crate) const LET_GO_BEHIND: &str = "vcs_store.git_resident.let_go_behind";

/// Whether `window` is currently resident in the shard's content store.
fn window_resident(window: &slates_vcs::ContentId) -> bool {
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .content()
      .is_some_and(|content| !content.is_away(window))
  })
  .unwrap_or(false)
}

/// Brings back `waited` for an entry already tracked and pinned in `resident`.
async fn bring_back_existing(
  waited: slates_git::store::packed::Waited,
  window: slates_vcs::ContentId,
  away: bool,
) -> Option<u64> {
  if !away {
    return Some(0);
  }
  match bring_back_window_within(waited).await {
    Ok(Some(brought)) => Some(brought.len),
    Ok(None) => window_resident(&window).then_some(0),
    Err(_) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      None
    }
  }
}

/// Brings back (if `away`) and returns `(bytes_fetched, ReadPin)` for `window`, pre-pinning across
/// the await so no concurrent let-go can evict `window` mid-read-through.
async fn bring_back_pinned(
  waited: slates_git::store::packed::Waited,
  window: slates_vcs::ContentId,
  away: bool,
) -> Option<(u64, super::named_objects::ReadPin)> {
  // Pin before any await so no concurrent `let_go_behind` or idle give-back can evict `window` mid-read-through.
  let pre_pin = super::named_objects::pin_windows(vec![window]);
  if !away {
    return Some((0, pre_pin));
  }
  match bring_back_window_within(waited).await {
    Ok(Some(brought)) => Some((brought.len, brought.pin)),
    Ok(None) => window_resident(&window).then_some((0, pre_pin)),
    Err(_) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      None
    }
  }
}

/// Brings back and pins `waited`'s window in `resident` so concurrent fetches/pushes cannot evict it while this reader
/// needs it: returns `Some(bytes_fetched)` when the window is now resident and pinned (`0` if it was already resident
/// or another concurrent reader brought it back first), or `None` if bring-back failed and the window remains away.
async fn brought_one(
  waited: slates_git::store::packed::Waited,
  resident: &mut crate::vcs_http::git::upload::Resident,
  pinned: Option<slates_git::store::packed::Waited>,
) -> Option<u64> {
  let held = crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let (window, start, len) = content.window_holding(&waited.pack, waited.len, waited.offset)?;
    let away = content.is_away(&window);
    Some((window, start, len, away))
  })
  .flatten();
  let (window, start, len, away) = held?;
  if let Some(existing) = resident.iter_mut().find(|held| held.window == window) {
    existing.pack = waited.pack;
    existing.end = start.saturating_add(len);
    if pinned.is_some() {
      existing.pinned = pinned;
    }
    return bring_back_existing(waited, window, away).await;
  }
  let (bytes, pin) = bring_back_pinned(waited, window, away).await?;
  let again = resident.push(
    crate::vcs_http::git::upload::Brought {
      pack: waited.pack,
      end: start.saturating_add(len),
      window,
      pinned,
    },
    pin,
  );
  if bytes > 0 && again {
    let _ = crate::state::with_state_counted(|state| state.count(BROUGHT_AGAIN, 1));
  }
  Some(bytes)
}

/// Counts the most windows `resident` holds ([`PEAK_WINDOWS`]).
fn note_peak(resident: &crate::vcs_http::git::upload::Resident) {
  let held = to_u64(resident.len());
  let _ = crate::state::with_state_counted(|state| state.count_max(PEAK_WINDOWS, held));
}

/// Whether `brought` is behind `next` or past the look-ahead's `reach` from it.
fn window_behind(
  brought: &crate::vcs_http::git::upload::Brought,
  next: Option<slates_git::store::packed::Waited>,
  (window, reach): (u64, Option<u64>),
) -> bool {
  let start = brought
    .end
    .saturating_sub(1)
    .checked_div(window)
    .unwrap_or(0)
    .saturating_mul(window);
  let past_reach = reach.is_some_and(|reach| start >= reach);
  next.is_none_or(|next| next.pack != brought.pack || brought.end <= next.offset || past_reach)
}

/// Lets go again the windows of `resident` an answer's cursor has passed (A-864 piece 3): those of the pack `next`
/// reads that end at or before where it reads, and every one of another pack (a pack is read front to back, each in
/// turn); every one with no `next`. And those past the look-ahead's reach from it ([`LOOK_AHEAD_WINDOWS`]), which a
/// cursor gone back leaves: a pushed entry's copy begins at its start once its check, which read on to its end, matched
/// (the clone's window peak of 2026-11-27: the check's last windows held beside the copy's first, four). Each removed
/// entry's `ReadPin` is dropped by `Resident::retain` before `vcs_store::let_go_read` runs, so only other live
/// readers or homes keep the window pinned (`vcs_store::let_go_read`'s `Pinned`); one met again later is brought back
/// again, its stop and look-ahead as before ([`BROUGHT_AGAIN`]).
pub(crate) fn let_go_behind(
  state: &mut ShardState,
  resident: &mut crate::vcs_http::git::upload::Resident,
  next: Option<slates_git::store::packed::Waited>,
) {
  let window = state
    .vcs_stores
    .content()
    .map_or(1, |content| to_u64(content.window()).max(1));
  // Where the look-ahead's windows end: the window `next` reads in and the next.
  let reach = next.map(|next| {
    (next.offset.checked_div(window).unwrap_or(0))
      .saturating_add(LOOK_AHEAD_WINDOWS)
      .saturating_mul(window)
  });
  let mut pinned_held = 0_u64;
  let behind = resident.retain(|brought| {
    // A window a read stopped at stays while the stream still reads the object it stopped for.
    let pinned = next.is_some() && brought.pinned == next;
    if pinned {
      pinned_held = pinned_held.saturating_add(1);
      return true;
    }
    !window_behind(brought, next, (window, reach))
  });
  if pinned_held > 0 {
    state.count(PINNED_HELD, pinned_held);
  }
  // Their pins dropped first (`Resident::retain`), so the let-go takes them.
  let mut released = 0_u64;
  for window in behind {
    if super::let_go_read(state, &window).is_ok() {
      state.count(LET_GO_BEHIND, 1);
      released = released.saturating_add(1);
    }
  }
  if next.is_none() && released > 0 {
    super::release_excess_extents(state);
  }
}

/// Counter: a let-go window's bring-back that did not end within its patience, given up (A-864: main 01a20182's r29 and
/// c9bb36dc5 runs stalled a mirror clone at 183,511 bytes; a bring-back awaits the node's store, which may not answer).
/// Format: a counter name.
pub(crate) const BRING_BACK_PAST_PATIENCE: &str = "vcs_store.git_resident.bring_back_past_patience";

/// `read_through::bring_back(waited)`, given up once it has run past the patience every wait for room keeps
/// (`vcs_share::wait::PATIENCE_NS`), counted [`BRING_BACK_PAST_PATIENCE`]: a read that waits for it then refuses
/// typed, never a fetch that waits forever. The bytes put back; the window's pin dropped here, for a caller whose read
/// holds what it needs itself.
pub(crate) async fn bring_back_within(
  waited: slates_git::store::packed::Waited,
) -> Result<u64, super::read_through::ReadThroughRefused> {
  bring_back_window_within(waited)
    .await
    .map(|brought| brought.map_or(0, |brought| brought.len))
}

/// [`bring_back_within`], naming the window it brought back, its bytes and its reader's pin
/// ([`super::read_through::bring_back_window`]), which the reader holds until its next turn has read it.
pub(crate) async fn bring_back_window_within(
  waited: slates_git::store::packed::Waited,
) -> Result<Option<super::read_through::BroughtWindow>, super::read_through::ReadThroughRefused> {
  match slates_rt::futures::within(
    crate::vcs_share::wait::PATIENCE_NS,
    super::read_through::bring_back_window(waited),
  )
  .await
  {
    Ok(Some(brought)) => brought,
    Ok(None) | Err(_) => {
      let _ = crate::state::with_state_counted(|state| state.count(BRING_BACK_PAST_PATIENCE, 1));
      Err(super::read_through::ReadThroughRefused::NoStore)
    }
  }
}

/// Brings back `waited`, the let-go window a reader with a slot of its own met (a push's
/// `git_push::ReceivePack::bring_back_waited` or an encoding's `git_encode::await_waited`), within
/// its patience: what the reader holds for its next turn's read (`read_through::Reading`), none
/// where there was no window. A bring-back refused is counted [`RESIDENT_REFUSED`], and the read
/// that met it refuses typed next turn (`slates_git::away`) or stops via its spin guard.
pub(crate) async fn brought_back_own(
  waited: Option<slates_git::store::packed::Waited>,
) -> Option<super::read_through::Reading> {
  let waited = waited?;
  match bring_back_window_within(waited).await {
    Ok(brought) => Some(super::read_through::Reading::of(brought)),
    Err(_) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Some(super::read_through::Reading::default())
    }
  }
}

/// `len` as a word.
fn to_u64(len: usize) -> u64 {
  u64::try_from(len).unwrap_or(u64::MAX)
}

/// Runs `step` over repository `id`'s git store on `state`'s shard (the module doc): as upload-pack answers a request of
/// `reader`, with the refs `reader` may read and `HEAD`'s branch; or, with no reader, for an answer's next bytes, no ref
/// read. None when the store is not lendable here ([`lendable`]), or the repository's policy cannot be read for a
/// reader (A-622's guard keeps such rules out: a damaged record is never read without its policy).
pub(crate) fn lend_on<R>(
  state: &mut ShardState,
  (id, reader): (RepositoryId, Option<&Principal>),
  step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
) -> Option<R> {
  let began = slates_rt::futures::now_ns();
  let admittable = super::admittable_room(state);
  let lent = super::observed_in_room(state, id, (admittable, began), |state| {
    lend_uncounted(state, (id, reader, admittable), step)
  });
  // A-724 piece 1: a request's step (one with a reader) begins a fetch on the repository's usage row; every step that
  // was lent is counted with its time. Its answer is counted, and its bytes learned, as its generation is given back
  // (`GitGeneration`'s drop, A-724 piece 3d).
  if lent.is_some() {
    let now = slates_rt::futures::now_ns();
    if let Some(reader) = reader {
      state.vcs_usage.begun(&id, reader, Work::Fetch, began);
    }
    state
      .vcs_usage
      .stepped(&id, Work::Fetch, (now.saturating_sub(began), 0), now);
    // The step's lookups over the store's own index, reported to its merge rule (`super::index_upkeep`).
    super::index_upkeep::looked_up(state, id, now.saturating_sub(began));
  }
  lent
}

/// [`lend_on`]'s step, uncounted.
fn lend_uncounted<R>(
  state: &mut ShardState,
  (id, reader, admittable): (RepositoryId, Option<&Principal>, super::AdmittableRoom),
  step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
) -> Option<R> {
  let (head, named) = match reader {
    Some(reader) => {
      let (record, head) = lendable(state, id)?;
      (head, readable_refs(state, record, reader)?)
    }
    None => (Vec::new(), Vec::new()),
  };
  let refs: Vec<NamedRef<'_>> = named
    .iter()
    .map(|(name, green)| NamedRef {
      name,
      green: *green,
    })
    .collect();
  let mut packs = ShardPacks::of(state);
  let lent = super::within_known_room(state, admittable, |stores| {
    let answer = {
      let (content, store) = stores.git_ref(id)?;
      let served = Served {
        repository: &store.repository,
        store: content,
        refs: &refs,
        head: &head,
      };
      step(&served, &mut packs)
    };
    if let Some((content, store)) = stores.git(id) {
      store.repository.true_up_recent(content);
    }
    Some(answer)
  });
  packs.count_on(state);
  lent
}

/// A fork of a git repository's store as it stood at `stamp` (A-745, §4.17.1 "A fetch's answer" rule 4;
/// `slates_git::store::Repository::fork`), and how many fetches hold it.
#[derive(Debug)]
pub(crate) struct GitFork {
  /// Where the repository stood when it was forked ([`slates_git::store::Repository::stamp`]).
  stamp: (u64, u64),
  /// The fork.
  repository: slates_git::store::Repository,
  /// The fetches holding it.
  holders: u64,
}

/// A fetch's hold on the generation of a git repository it began on (A-745, §4.17.1 "A fetch's answer" rule 4): the fork
/// its shard keeps at the stamp the repository stood at ([`GitFork`], shared by every fetch that began there), and the
/// refs its reader could read and `HEAD`'s branch as they stood, so every step of its answer reads what its first step
/// read whatever lands meanwhile. Given back by its drop, on the shard that keeps the fork; the fork with its last
/// holder.
pub(crate) struct GitGeneration {
  /// The repository.
  id: RepositoryId,
  /// The stamp of the fork it holds.
  stamp: (u64, u64),
  /// The refs its reader could read, by full name and green, in name order.
  refs: Vec<(Vec<u8>, u64)>,
  /// The full name of the branch `HEAD` named.
  head: Vec<u8>,
  /// The fetch counted live while its answer holds this generation (A-724 piece 3d: a fetch's room is a claim of its own).
  _fetching: crate::vcs_share::Live,
  /// The bytes the answer has written so far, as its edge reports them ([`StoreLender::wrote`]): learned as the
  /// repository's fetch demand once the answer ends.
  written: core::cell::Cell<u64>,
}

impl Drop for GitGeneration {
  /// Gives the fork back and answers the fetch on its repository's usage row with the bytes its answer wrote (A-724
  /// piece 3d).
  fn drop(&mut self) {
    let (id, stamp, written) = (self.id, self.stamp, self.written.get());
    crate::state::with_state(|state| {
      release_fork(state, id, stamp);
      let now = slates_rt::futures::now_ns();
      state.vcs_usage.answered(&id, Work::Fetch, written, now);
      // A-856: the repository's last fetch ending (this one is still counted live until its guard drops after this),
      // with no task making its encoding ahead (which gives back as it stops) and no foreground fetch holding an
      // in-flight encoding bring-back claim, its derived values past its learned grant are given back.
      if crate::vcs_share::fetches_live(id) <= 1
        && !super::git_encode::ahead_under_way(state, id)
        && !super::git_encode::claim_under_way(state, id)
      {
        super::git_encode::give_back_idle(state, id);
      }
    })
    .unwrap_or_default();
  }
}

/// Holds repository `id`'s generation as `state` holds it now for `reader` ([`GitGeneration`]): the fork at the stamp it
/// stands at, made where none is kept; none when it is not lendable here or cannot be forked.
pub(crate) fn hold_in(
  state: &mut ShardState,
  id: RepositoryId,
  reader: &Principal,
) -> Option<GitGeneration> {
  let (record, head) = lendable(state, id)?;
  let refs = readable_refs(state, record, reader)?;
  let stamp = state.vcs_stores.git_ref(id)?.1.repository.stamp();
  let kept = state
    .vcs_stores
    .git_forks
    .get_mut(&id)
    .and_then(|forks| forks.iter_mut().find(|fork| fork.stamp == stamp));
  match kept {
    Some(fork) => fork.holders = fork.holders.saturating_add(1),
    None => {
      // The fork's records charge the shard's budget, as the repository's do, lent for the fork alone.
      let repository = super::within_budget(state, 0, |stores| {
        let (content, store) = stores.git(id)?;
        store.repository.fork(content).ok()
      })?;
      state
        .vcs_stores
        .git_forks
        .entry(id)
        .or_default()
        .push(GitFork {
          stamp,
          repository,
          holders: 1,
        });
    }
  }
  Some(GitGeneration {
    id,
    stamp,
    refs,
    head,
    _fetching: crate::vcs_share::Live::fetch(id),
    written: core::cell::Cell::new(0),
  })
}

/// Counters: a fetch's steps past the shard's step quantum on its clock, each counted under the phase of the step that
/// took longest (main 01a20182's order of 2026-11-25: 78 to 87 % of a clone's polls past the quantum once the walk took a
/// tree's entries one a unit, the encoding's units past their budget only 187 to 1,105 of them): the served refs and the
/// pack source made (refs), the stores lent (lend), the answer's own step (work), the lend settled (settle), and the
/// step's writes and usage counted after (count). Format: counter names.
pub(crate) const LONG_STEPS_BY_PHASE: [&str; 5] = [
  "vcs_store.git_upload.long_steps.refs",
  "vcs_store.git_upload.long_steps.lend",
  "vcs_store.git_upload.long_steps.work",
  "vcs_store.git_upload.long_steps.settle",
  "vcs_store.git_upload.long_steps.count",
];

/// Counter: a fetch's steps over its generation's fork, each one ([`lend_held_in`]): what [`LONG_STEPS_BY_PHASE`]'s counts
/// are a share of. Format: a counter name.
pub(crate) const STEPS: &str = "vcs_store.git_upload.steps";

/// Counted most: the longest each phase of a fetch's step took, in nanoseconds, in [`LONG_STEPS_BY_PHASE`]'s order.
/// Format: counter names.
pub(crate) const PHASE_NS_MOST: [&str; 5] = [
  "vcs_store.git_upload.phase_ns_most.refs",
  "vcs_store.git_upload.phase_ns_most.lend",
  "vcs_store.git_upload.phase_ns_most.work",
  "vcs_store.git_upload.phase_ns_most.settle",
  "vcs_store.git_upload.phase_ns_most.count",
];

/// Counts the phases of one fetch step from their bounds on the shard's clock, `bounds` the step's start then each
/// phase's end: each phase's longest kept, and the step, where it ran past `quantum_ns`, counted long under its longest
/// phase ([`LONG_STEPS_BY_PHASE`]).
/// Counters: a fetch step past the quantum by its answer's own work ([`LONG_STEPS_BY_PHASE`]'s work), counted again under
/// the stage of that work that took longest (main 01a20182's order of 2026-11-25: bench7's clone, 256,298 of its 262,675
/// steps long by their work, up to 15-17 ms against a 49.8 µs quantum, the fixed overhead never): choosing the pack's
/// objects (choose: the negotiation and its walk, all of the work but the pack source's), the pack's plan begun (begin:
/// `PackSource::begin`), and its bytes streamed (write: `PackSource::write`). Format: counter names.
pub(crate) const LONG_WORK_BY_STAGE: [&str; 3] = [
  "vcs_store.git_upload.long_work.choose",
  "vcs_store.git_upload.long_work.begin",
  "vcs_store.git_upload.long_work.write",
];

/// Counted most: the longest each stage of a fetch step's work took, in nanoseconds, in [`LONG_WORK_BY_STAGE`]'s order.
/// Format: counter names.
pub(crate) const WORK_NS_MOST: [&str; 3] = [
  "vcs_store.git_upload.work_ns_most.choose",
  "vcs_store.git_upload.work_ns_most.begin",
  "vcs_store.git_upload.work_ns_most.write",
];

/// Counters: a fetch's choosing units past the step quantum on the shard's clock, by the negotiation's kind of unit
/// (`slates_git::negotiation::UnitKind`, in its `ALL` order; main 01a20182's order of 2026-11-25: choosing was 82 % of a
/// clone's long steps, the slowest 9.6 ms), each unit timed between the `spent` asks around it. Format: counter names.
pub(crate) const LONG_UNITS: [&str; slates_git::negotiation::KINDS] = [
  "vcs_store.git_upload.long_units.ready",
  "vcs_store.git_upload.long_units.cut",
  "vcs_store.git_upload.long_units.tips",
  "vcs_store.git_upload.long_units.mark",
  "vcs_store.git_upload.long_units.open_tree",
  "vcs_store.git_upload.long_units.take_entry",
  "vcs_store.git_upload.long_units.frame",
  "vcs_store.git_upload.long_units.commits",
  "vcs_store.git_upload.long_units.edges",
  "vcs_store.git_upload.long_units.haves",
  "vcs_store.git_upload.long_units.choose",
  "vcs_store.git_upload.long_units.wants",
  "vcs_store.git_upload.long_units.carried",
  "vcs_store.git_upload.long_units.tags",
  "vcs_store.git_upload.long_units.done",
];

/// Counters: a fetch's choosing units of each kind, all of them, in [`LONG_UNITS`]'s order: what each kind's long units
/// and the read cache's hits are a share of (main 01a20182's A/B of 2026-11-25: the long ones alone move with the
/// shard's live quantum, so a total read from them was an inference). Format: counter names.
pub(crate) const UNITS_BY_KIND: [&str; slates_git::negotiation::KINDS] = [
  "vcs_store.git_upload.units.ready",
  "vcs_store.git_upload.units.cut",
  "vcs_store.git_upload.units.tips",
  "vcs_store.git_upload.units.mark",
  "vcs_store.git_upload.units.open_tree",
  "vcs_store.git_upload.units.take_entry",
  "vcs_store.git_upload.units.frame",
  "vcs_store.git_upload.units.commits",
  "vcs_store.git_upload.units.edges",
  "vcs_store.git_upload.units.haves",
  "vcs_store.git_upload.units.choose",
  "vcs_store.git_upload.units.wants",
  "vcs_store.git_upload.units.carried",
  "vcs_store.git_upload.units.tags",
  "vcs_store.git_upload.units.done",
];

/// Counted most: the longest unit of each kind, in nanoseconds, in [`LONG_UNITS`]'s order. Format: counter names.
pub(crate) const UNIT_NS_MOST: [&str; slates_git::negotiation::KINDS] = [
  "vcs_store.git_upload.unit_ns_most.ready",
  "vcs_store.git_upload.unit_ns_most.cut",
  "vcs_store.git_upload.unit_ns_most.tips",
  "vcs_store.git_upload.unit_ns_most.mark",
  "vcs_store.git_upload.unit_ns_most.open_tree",
  "vcs_store.git_upload.unit_ns_most.take_entry",
  "vcs_store.git_upload.unit_ns_most.frame",
  "vcs_store.git_upload.unit_ns_most.commits",
  "vcs_store.git_upload.unit_ns_most.edges",
  "vcs_store.git_upload.unit_ns_most.haves",
  "vcs_store.git_upload.unit_ns_most.choose",
  "vcs_store.git_upload.unit_ns_most.wants",
  "vcs_store.git_upload.unit_ns_most.carried",
  "vcs_store.git_upload.unit_ns_most.tags",
  "vcs_store.git_upload.unit_ns_most.done",
];

/// Counter: a fetch's choosing step that ran past the span its pace allowed (`slates_pace::Report::allowed_ns`: its
/// quantum, or the quanta it took while nobody else waited, A-783) by more than its last unit ran past that kind's
/// estimate, none of its units alone past the quantum: a unit granted though its estimate crossed the span (main's order
/// of 2026-11-25). Zero where the choose
/// is paced by fit. `rt.long_steps` counts every poll past one quantum, A-783's allowed spans among them, so it is no
/// count of overruns; this and [`LONG_UNITS`] are. Format: a counter name.
pub(crate) const CHOOSE_OVERRAN: &str = "vcs_store.git_upload.choose_overran";

thread_local! {
  /// This shard thread's choosing units since its last count ([`count_units`]): by kind, all of them, those past the
  /// quantum and the longest, filled by the `spent` asks of [`ShardPacks`]'s turns.
  static UNITS: core::cell::RefCell<[(u64, u64, u64); slates_git::negotiation::KINDS]> =
    const { core::cell::RefCell::new([(0, 0, 0); slates_git::negotiation::KINDS]) };
  /// What each kind of choosing unit costs on this shard thread, learned across steps (`slates_pace::Costs`, A-783).
  static CHOOSE_COSTS: core::cell::RefCell<slates_pace::Costs<{ slates_git::negotiation::KINDS }>> =
    const { core::cell::RefCell::new(slates_pace::Costs::ZERO) };
  /// This shard thread's choosing steps the pace let overrun since its last count ([`CHOOSE_OVERRAN`]).
  static OVERRAN: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// The index of `kind` in `slates_git::negotiation::UnitKind::ALL`.
fn kind_at(kind: slates_git::negotiation::UnitKind) -> usize {
  slates_git::negotiation::UnitKind::ALL
    .iter()
    .position(|each| *each == kind)
    .unwrap_or(0)
}

/// A choosing step's pace (A-783's `slates_pace::Step::more_at`, as every paced loop on a shard steps): asked before
/// each unit but the first, the unit just run measured by its kind, whether the next fits the step's quantum by its
/// own kind's estimate, another quantum taken while nobody waits; and, where it stops, judged against the span it
/// allowed ([`CHOOSE_OVERRAN`]).
struct ChoosePace {
  /// The step.
  step: slates_pace::Step,
  /// When it began.
  began: u64,
  /// The last ask.
  last: u64,
  /// Whether it has granted its first unit.
  granted: bool,
  /// How far its last unit ran past its kind's estimate.
  past_estimate: u64,
  /// The longest unit of it.
  longest: u64,
}

/// What one ask of a [`ChoosePace`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Asked {
  /// Whether the step is spent: its next unit not granted.
  spent: bool,
  /// Whether, spent, it ran past the span its pace allowed ([`CHOOSE_OVERRAN`]).
  overran: bool,
}

impl ChoosePace {
  /// A step beginning at `began` on `env`'s clock.
  fn begin(env: slates_pace::Env, began: u64) -> ChoosePace {
    ChoosePace {
      step: slates_pace::Step::begin(env, began),
      began,
      last: began,
      granted: false,
      past_estimate: 0,
      longest: 0,
    }
  }

  /// Whether the step is spent before its next unit (`slates_git::negotiation::next_unit`), `now` on the shard's clock:
  /// the unit just run noted by its kind ([`note_unit`]), an overrun counted.
  fn spent(
    &mut self,
    now: u64,
    costs: &mut slates_pace::Costs<{ slates_git::negotiation::KINDS }>,
    quantum_ns: u64,
  ) -> bool {
    use slates_git::negotiation::{last_unit, next_unit};
    note_unit(now.saturating_sub(self.last), quantum_ns);
    let kinds = (kind_at(last_unit()), kind_at(next_unit()));
    let asked = self.ask(now, kinds, costs, quantum_ns);
    if asked.overran {
      OVERRAN.with(|overran| overran.set(overran.get().saturating_add(1)));
    }
    asked.spent
  }

  /// [`ChoosePace::spent`]'s decision at `now`, the unit of kind `finished` just run and one of kind `next` asked for
  /// (indices into `slates_git::negotiation::UnitKind::ALL`).
  fn ask(
    &mut self,
    now: u64,
    (finished, next): (usize, usize),
    costs: &mut slates_pace::Costs<{ slates_git::negotiation::KINDS }>,
    quantum_ns: u64,
  ) -> Asked {
    let took = now.saturating_sub(self.last);
    self.last = now;
    let estimate = costs
      .units
      .get(finished)
      .map_or(0, slates_pace::UnitCost::estimate_ns);
    self.past_estimate = took.saturating_sub(estimate);
    self.longest = self.longest.max(took);
    if !self.granted {
      self.granted = true;
      let _ = self.step.more_at(self.began, finished, costs);
    }
    if self.step.more_at(now, next, costs) {
      return Asked {
        spent: false,
        overran: false,
      };
    }
    let span = now.saturating_sub(self.began);
    let allowed = self.step.report().allowed_ns;
    Asked {
      spent: true,
      overran: self.longest <= quantum_ns && span > allowed.saturating_add(self.past_estimate),
    }
  }
}

/// Notes a choosing unit of the kind the negotiation began last, `took` nanoseconds, against `quantum_ns`.
fn note_unit(took: u64, quantum_ns: u64) {
  let kind = slates_git::negotiation::last_unit();
  let Some(at) = slates_git::negotiation::UnitKind::ALL
    .iter()
    .position(|each| *each == kind)
  else {
    return;
  };
  UNITS.with(|units| {
    if let Ok(mut units) = units.try_borrow_mut()
      && let Some((all, long, most)) = units.get_mut(at)
    {
      *all = all.saturating_add(1);
      if took > quantum_ns {
        *long = long.saturating_add(1);
      }
      *most = (*most).max(took);
    }
  });
}

/// Counts on `state` this thread's choosing units noted since the last count ([`LONG_UNITS`], [`UNIT_NS_MOST`]).
fn count_units(state: &mut ShardState) {
  let noted = UNITS.with(|units| {
    units
      .try_borrow_mut()
      .map(|mut units| core::mem::take(&mut *units))
      .ok()
  });
  let Some(noted) = noted else {
    return;
  };
  let overran = OVERRAN.with(|overran| overran.replace(0));
  if overran > 0 {
    state.count(CHOOSE_OVERRAN, overran);
  }
  for ((all, long, most), ((all_name, long_name), most_name)) in noted.into_iter().zip(
    UNITS_BY_KIND
      .iter()
      .zip(LONG_UNITS.iter())
      .zip(UNIT_NS_MOST.iter()),
  ) {
    if all > 0 {
      state.count(all_name, all);
    }
    if long > 0 {
      state.count(long_name, long);
    }
    state.count_max(most_name, most);
  }
}

/// Counts the stages of a fetch step's `work` nanoseconds, `staged` the pack source's begin and write within it: each
/// stage's longest kept, and the step, where `long` (past the quantum by its work), counted under its longest stage.
fn count_work_stages(state: &mut ShardState, (work, staged): (u64, [u64; 2]), long: bool) {
  let [begin, write] = staged;
  let stages = [
    work.saturating_sub(begin).saturating_sub(write),
    begin,
    write,
  ];
  for (name, took) in WORK_NS_MOST.iter().zip(stages) {
    state.count_max(name, took);
  }
  if !long {
    return;
  }
  let longest = (0..stages.len()).max_by_key(|at| stages.get(*at).copied().unwrap_or(0));
  if let Some(name) = longest.and_then(|at| LONG_WORK_BY_STAGE.get(at)) {
    state.count(name, 1);
  }
}

/// Shape: the phase bounds a fetch step counts.
const PHASE_BOUNDS: usize = 6;

fn count_phases(
  state: &mut ShardState,
  (bounds, staged): ([u64; PHASE_BOUNDS], [u64; 2]),
  quantum_ns: u64,
) {
  let mut phases = [0_u64; 5];
  for (at, phase) in phases.iter_mut().enumerate() {
    let (Some(start), Some(end)) = (bounds.get(at), bounds.get(at.saturating_add(1))) else {
      continue;
    };
    *phase = end.saturating_sub(*start);
  }
  state.count(STEPS, 1);
  for (name, took) in PHASE_NS_MOST.iter().zip(phases) {
    state.count_max(name, took);
  }
  let (Some(first), Some(last)) = (bounds.first(), bounds.last()) else {
    return;
  };
  let long = last.saturating_sub(*first) > quantum_ns;
  let longest = (0..phases.len()).max_by_key(|at| phases.get(*at).copied().unwrap_or(0));
  if long && let Some(name) = longest.and_then(|at| LONG_STEPS_BY_PHASE.get(at)) {
    state.count(name, 1);
  }
  // The work's own stages, the step counted long by its work only where the work was its longest phase.
  let work = phases.get(2).copied().unwrap_or(0);
  count_work_stages(state, (work, staged), long && longest == Some(2));
}

/// Runs `step` over the generation `hold` holds, counted as [`lend_on`] counts a step; none when its fork is gone. Its
/// phases timed and a step past the quantum counted by its longest ([`count_phases`]).
fn lend_held_in<R>(
  state: &mut ShardState,
  hold: &GitGeneration,
  step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
) -> Option<R> {
  lend_held_with_refs(state, hold, true, step)
}

/// Runs `step` over the generation `hold` holds, counted as [`lend_on`] counts a step; none when its fork is gone.
/// When `with_refs` is false (pack-streaming turns), lends empty refs and head without allocating a `Vec<NamedRef>`.
/// Its phases timed and a step past the quantum counted by its longest ([`count_phases`]).
fn lend_held_with_refs<R>(
  state: &mut ShardState,
  hold: &GitGeneration,
  with_refs: bool,
  step: impl FnOnce(&Served<'_>, &mut ShardPacks) -> R,
) -> Option<R> {
  let now = slates_rt::futures::now_ns;
  let began = now();
  let refs: Vec<NamedRef<'_>> = if with_refs {
    hold
      .refs
      .iter()
      .map(|(name, green)| NamedRef {
        name,
        green: *green,
      })
      .collect()
  } else {
    Vec::new()
  };
  let head: &[u8] = if with_refs { &hold.head } else { &[] };
  let mut packs = ShardPacks::of(state);
  let admittable = super::admittable_room(state);
  let made = now();
  let (mut lent_at, mut worked) = (made, made);
  let lent = super::observed_in_room(state, hold.id, (admittable, began), |state| {
    super::within_known_room(state, admittable, |stores| {
      lent_at = now();
      let answer = {
        let fork = stores
          .git_forks
          .get(&hold.id)?
          .iter()
          .find(|fork| fork.stamp == hold.stamp)?;
        let served = Served {
          repository: &fork.repository,
          store: stores.content.as_ref()?,
          refs: &refs,
          head,
        };
        step(&served, &mut packs)
      };
      worked = now();
      if let Some(content) = stores.content.as_mut()
        && let Some(fork) = stores
          .git_forks
          .get(&hold.id)
          .and_then(|forks| forks.iter().find(|fork| fork.stamp == hold.stamp))
      {
        fork.repository.true_up_recent(content);
      }
      Some(answer)
    })
  });
  let settled = now().max(worked);
  packs.count_on(state);
  if lent.is_some() {
    let now = now();
    state
      .vcs_usage
      .stepped(&hold.id, Work::Fetch, (now.saturating_sub(began), 0), now);
  }
  let counted = now();
  let quantum_ns = state.config.step_quantum_ns();
  let bounds = [
    began,
    made,
    lent_at.max(made),
    worked.max(lent_at),
    settled,
    counted,
  ];
  count_phases(state, (bounds, packs.staged_ns), quantum_ns);
  lent
}

/// Lets go of one hold on repository `id`'s fork at `stamp`, giving the fork back with its last holder; a refused
/// release counted.
fn release_fork(state: &mut ShardState, id: RepositoryId, stamp: (u64, u64)) {
  let Some(forks) = state.vcs_stores.git_forks.get_mut(&id) else {
    return;
  };
  let Some(at) = forks.iter().position(|fork| fork.stamp == stamp) else {
    return;
  };
  let last = forks.get_mut(at).is_some_and(|fork| {
    fork.holders = fork.holders.saturating_sub(1);
    fork.holders == 0
  });
  if !last {
    return;
  }
  let fork = forks.remove(at);
  if forks.is_empty() {
    state.vcs_stores.git_forks.remove(&id);
    super::git_derive::wake_behind(state, id);
    super::paths::whole_build::wake_for_repo(state, id);
  }
  // Propagate any newly-learned zlib levels back to the live repository so subsequent generations
  // inherit them without re-sampling all ten zlib levels.
  let learned = fork.repository.learned_levels();
  if let Some((_, store)) = state.vcs_stores.git_ref(id) {
    store.repository.note_levels(&learned);
  }
  let released = super::within_budget(state, 0, |stores| {
    stores
      .content
      .as_mut()
      .map_or(Ok(()), |content| fork.repository.release(content))
  });
  if released.is_err() {
    state.count(FORK_RELEASE_REFUSED, 1);
  }
}

/// Format: the count of a git fetch's fork its content store refused to take back (A-745 rule 4).
const FORK_RELEASE_REFUSED: &str = "vcs_store.git_fork_release";

/// Repository `id`'s record and the full name of the branch its `HEAD` names, when its git store is held on `state`'s
/// shard and can be lent (the module doc): none for a store not held here, one of another tool, or a repository with no
/// default branch or one whose default branch is no ref.
fn lendable(state: &ShardState, id: RepositoryId) -> Option<(&RepositoryRecord, Vec<u8>)> {
  state.vcs_stores.git_ref(id)?;
  let record = state.db.partition().repositories().repository(id)?;
  let head = ref_of(record.default_branch.as_deref()?)?;
  Some((record, head))
}

/// The refs of `record`'s repository that `reader` may read (the module doc): each ref's full name and its green's key
/// in the store, in name order, one ref a name; none when the repository's policy cannot be read.
fn readable_refs(
  state: &ShardState,
  record: &RepositoryRecord,
  reader: &Principal,
) -> Option<Vec<(Vec<u8>, u64)>> {
  let hidden = PolicyHidden::of(record, reader).ok()?;
  let mut refs: Vec<(Vec<u8>, u64)> = state
    .db
    .partition()
    .repositories()
    .branches(record.id, "")
    .filter_map(|(name, green)| Some((ref_of(name)?, super::green_key(green))))
    .filter(|(name, _)| !hidden.is_hidden(name))
    .collect();
  refs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
  Some(refs)
}

/// Builds and publishes a generation-validated [`RefSnapshot`] for repository `id` on its owner
/// shard into the active HTTP edge's lock-free read-anywhere cache (Leap G5/S6b/G3). Returns
/// `(owner_partition, owner_part_gen, snapshot)` when published; `None` when no edge cache is
/// active, the repository is unlendable/yielded, or any tag peel met a let-go pack window.
pub(crate) fn publish_ref_snapshot_for(
  id: RepositoryId,
) -> Option<(usize, u64, crate::vcs_http::git::cache_wire::RefSnapshot)> {
  use crate::vcs_http::git::cache;
  cache::cache_here()?;
  let partition =
    crate::state::with_state(|state| state.shards.iter().position(|&shard| shard == state.shard))
      .flatten()?;
  // Ensure any DB or yield change on this shard is reflected in `partition_gen` before tagging the
  // snapshot so a concurrent mutation never publishes under a stale generation.
  cache::sync_this_shard_generation(partition);
  let part_gen = cache::partition_gen(partition);
  if part_gen == 0 {
    return None;
  }
  let snapshot =
    crate::state::with_state_counted(|state| build_ref_snapshot(state, id)).flatten()?;
  cache::publish_ref_snapshot(partition, part_gen, snapshot.clone());
  Some((partition, part_gen, snapshot))
}

/// Builds an unfiltered [`RefSnapshot`] over repository `id`'s live store on its owner shard.
/// Returns `None` if `id` is yielded, unlendable, or any tag peel encounters a store/let-go fault.
fn build_ref_snapshot(
  state: &mut ShardState,
  id: RepositoryId,
) -> Option<crate::vcs_http::git::cache_wire::RefSnapshot> {
  use crate::vcs_http::git::cache_wire::{CachedRef, RefSnapshot};
  use slates_git::negotiation::Graph;
  use slates_git::store::StoreGraph;
  if state.yielded_repositories.contains(&id) {
    return None;
  }
  let (record, head) = lendable(state, id)?;
  let record = record.clone();
  let mut all_refs: Vec<(Vec<u8>, u64)> = state
    .db
    .partition()
    .repositories()
    .branches(id, "")
    .filter_map(|(name, green)| Some((ref_of(name)?, super::green_key(green))))
    .collect();
  all_refs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
  let named: Vec<NamedRef<'_>> = all_refs
    .iter()
    .map(|(name, green)| NamedRef {
      name,
      green: *green,
    })
    .collect();
  let admittable = super::admittable_room(state);
  super::within_known_room(state, admittable, |stores| {
    let (content, store) = stores.git_ref(id)?;
    let graph = StoreGraph::new(&store.repository, content, &named);
    let mut resolved = Vec::with_capacity(all_refs.len());
    for (name, green) in &all_refs {
      if let Some(node) = graph.head(*green) {
        resolved.push(CachedRef {
          name: name.clone(),
          oid: graph.id(node),
          peeled: peeled_tag_oid(&graph, node),
        });
      }
    }
    if graph.fault().is_some() {
      return None;
    }
    Some(RefSnapshot {
      record,
      head,
      format: store.repository.format(),
      refs: resolved,
    })
  })
}

/// Recursively peels an annotated tag object in `graph` using Floyd's cycle check (mirroring
/// `slates_git::upload::refs::peeled_node`), returning `None` for non-tags or cycles.
fn peeled_tag_oid(
  graph: &slates_git::store::StoreGraph<'_>,
  node: u64,
) -> Option<slates_git::object_name::ObjectId> {
  use slates_git::negotiation::Graph;
  use slates_git::object_name::Kind;
  let mut slow = node;
  let mut fast = node;
  while graph.kind(fast) == Kind::Tag {
    fast = graph.target(fast)?;
    if graph.kind(fast) != Kind::Tag {
      break;
    }
    fast = graph.target(fast)?;
    slow = graph.target(slow)?;
    if slow == fast {
      return None;
    }
  }
  (fast != node).then(|| graph.id(fast))
}

/// Derived: the owner's exchange, what a byte the fragments' encoder saves is worth in its time (§4.11's value of a byte
/// over its value of CPU; A-859 part A, main 01a20182's rulings of 2026-11-22 04:30 and 06:32): the price of a byte on
/// the links this shard's fetches are sent over, learned from the time their writes waited for the peer
/// ([`LinkPrice`]); until it is learned, the price at which deflating at git's default level just pays on this machine
/// (`Exchange::cold`, from `DaemonConfig::git_rates`). Never the time a copy in memory takes: a fetched byte crosses a
/// link, and pricing it at memcpy's 0.14 ns sent git/git's clone uncompressed.
pub(super) fn exchange(state: &ShardState) -> Exchange {
  state
    .vcs_stores
    .git_link
    .exchange(state.config.git_rates)
    .unwrap_or_else(|| Exchange::cold(state.config.git_rates))
}

/// Format: the bytes sent past a link's first wait before its price is learned (A-859 part A): a MiB, past a socket
/// send buffer's few hundred KiB (macOS's 128 KiB default, Linux's autotuned up to 4 MiB), so the price rests on
/// writes the peer paced rather than on a few that happened to meet a full buffer.
pub(crate) const LINK_LEARNED_FROM: u64 = 1 << 20;

/// Derived: Linux TCP send-buffer autotuning ceiling (`net.ipv4.tcp_wmem` default max = 4 MiB,
/// matching the OS send-buffer bound cited on [`LINK_LEARNED_FROM`], R3). Unblocked socket writes
/// (`!Sent::waited`) prove remote peer delivery only for bytes strictly exceeding this ceiling.
pub(crate) const SO_SNDBUF_CEILING: u64 = 4 << 20;

/// Format: the bytes a link's price remembers before both its sums are halved (A-859 part A): 64 MiB, a few clones of
/// a mid-sized repository, so the price follows the links the shard sends over now and an old one fades.
const LINK_MEMORY: u64 = 64 << 20;

/// Counter: the bytes git fetches' answers wrote, counted as each step writes them, so a clone cut short says what it
/// was sent (main 01a20182's r17, 2026-11-22 07:08). Format: a counter name.
pub(crate) const WRITTEN: &str = "vcs_store.git_upload.written_bytes";

/// Counter: bytes a git fetch sent past its link's first wait, which the shard's link price was learned from (A-859
/// part A; its non-vacuity: the price moved). Format: a counter name.
pub(crate) const LINK_LEARNED: &str = "vcs_store.git_link.learned_bytes";

/// The price of a byte on this shard's links (A-859 part A / W12-D, main 01a20182's ruling of
/// 2026-11-22 06:32): learned from writes past an answer's first full-socket wait ([`Sent::waited`])
/// OR, for Git upload-pack answers that drain strictly past [`SO_SNDBUF_CEILING`] without blocking,
/// from the sound wall-clock upper bound `wall_elapsed_ns / (written_bytes - SO_SNDBUF_CEILING)`
/// ONLY when that delivery rate is strictly faster than `Exchange::cold(rates)`. Slow-making
/// answers and slow WAN links buffered inside `SO_SNDBUF` never satisfy that bound and teach
/// nothing while unblocked, preserving A-859. Both sums halve past [`LINK_MEMORY`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkPrice {
  /// The nanoseconds the writes waited.
  ns: u64,
  /// The bytes they wrote.
  bytes: u64,
}

impl LinkPrice {
  /// Learns a write of `bytes` that took `ns` to be taken, past its answer's first wait.
  pub(crate) fn learn(&mut self, (ns, bytes): (u64, u64)) {
    self.ns = self.ns.saturating_add(ns);
    self.bytes = self.bytes.saturating_add(bytes);
    while self.bytes > LINK_MEMORY {
      self.ns /= 2;
      self.bytes /= 2;
    }
  }

  /// The exchange it prices a byte at, with the machine's `rates`: none until [`LINK_LEARNED_FROM`] bytes have been
  /// learned.
  pub(crate) fn exchange(&self, rates: slates_git::store::learn::Rates) -> Option<Exchange> {
    (self.bytes >= LINK_LEARNED_FROM).then_some(Exchange {
      ns: self.ns,
      bytes: self.bytes,
      rates,
    })
  }
}

/// One write of a fetch's answer to its peer (A-859 part A), as its edge saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sent {
  /// The bytes written.
  pub(crate) bytes: u64,
  /// The nanoseconds the write took, to the peer taking its last byte.
  pub(crate) ns: u64,
  /// Whether it found the socket full and waited for the peer.
  pub(crate) waited: bool,
}

/// Explicit pacing lifecycle state for one fetch answer (A-859 part A / W12-D).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PacingState {
  /// No bytes written yet on this answer.
  #[default]
  Idle,
  /// Unblocked writes observed without a full-socket wait; tracks monotonic start and cumulative
  /// unblocked bytes so bytes strictly past [`SO_SNDBUF_CEILING`] bound true link `ns/byte`.
  Unblocked {
    started_ns: u64,
    written_bytes: u64,
    taught_bytes: u64,
    taught_ns: u64,
  },
  /// At least one write waited for the peer on a full socket; every subsequent write teaches
  /// `(Sent::ns, Sent::bytes)`.
  Waited,
}

/// What a fetch's answer has learned of its link (A-859 part A / W12-D): on waited links, each
/// write's bytes and socket wait time from the first full-socket write on ([`Pacing::sent`]); on
/// unblocked fast Git links, the wall-clock excess delivery bound strictly past
/// [`SO_SNDBUF_CEILING`] gated strictly faster than `Exchange::cold` ([`Pacing::sent_git`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pacing {
  state: PacingState,
}

impl Pacing {
  /// What `sent` teaches the shard's price: its bytes and time once this or an earlier write has
  /// waited; none before. Used directly by Mercurial (`vcs_http/hg.rs`) and non-shard test lenders.
  pub(crate) fn sent(&mut self, sent: Sent) -> Option<(u64, u64)> {
    if sent.waited {
      self.state = PacingState::Waited;
    }
    matches!(self.state, PacingState::Waited).then_some((sent.ns, sent.bytes))
  }

  /// Unified Git upload-pack link pacing (HTTP and SSH): once a write waits (`Sent::waited`),
  /// learns `(sent.ns, sent.bytes)` exactly as A-859; while unblocked, NEVER feeds isolated
  /// kernel memcpy `sent.ns` — instead computes the physical upper bound
  /// `wall_elapsed_ns / (written_bytes - SO_SNDBUF_CEILING)` from monotonic `now_ns`, teaching
  /// incremental excess `(delta_wall_ns, delta_excess_bytes)` ONLY when that delivery rate is
  /// strictly faster than `cold` (`Exchange::cold(rates)`).
  pub(crate) fn sent_git(&mut self, sent: Sent, now_ns: u64, cold: Exchange) -> Option<(u64, u64)> {
    if sent.waited {
      self.state = PacingState::Waited;
    }
    if matches!(self.state, PacingState::Waited) {
      return Some((sent.ns, sent.bytes));
    }
    if sent.bytes == 0 {
      return None;
    }
    if matches!(self.state, PacingState::Idle) {
      self.state = PacingState::Unblocked {
        started_ns: now_ns.saturating_sub(sent.ns),
        written_bytes: 0,
        taught_bytes: 0,
        taught_ns: 0,
      };
    }
    let PacingState::Unblocked {
      started_ns,
      written_bytes,
      taught_bytes,
      taught_ns,
    } = &mut self.state
    else {
      return None;
    };
    *written_bytes = written_bytes.saturating_add(sent.bytes);
    let excess = written_bytes.saturating_sub(SO_SNDBUF_CEILING);
    if excess == 0 {
      return None;
    }
    let wall_ns = now_ns.saturating_sub(*started_ns).max(*taught_ns);
    let faster_than_cold = u128::from(wall_ns).saturating_mul(u128::from(cold.bytes))
      < u128::from(cold.ns).saturating_mul(u128::from(excess));
    if !faster_than_cold {
      return None;
    }
    let new_bytes = excess.saturating_sub(*taught_bytes);
    if new_bytes == 0 {
      return None;
    }
    let new_ns = wall_ns.saturating_sub(*taught_ns);
    *taught_bytes = excess;
    *taught_ns = wall_ns;
    Some((new_ns, new_bytes))
  }
}

/// Learns `taught` into `state`'s link price, counted [`LINK_LEARNED`].
pub(crate) fn learn_link(state: &mut ShardState, taught: (u64, u64)) {
  state.vcs_stores.git_link.learn(taught);
  state.count(LINK_LEARNED, taught.1);
}

/// Counter: the ids a fetch's choice of its pack's objects resolved to positions through the index, a lookup each
/// (A-911, `slates_git::store::PositionCounts::lookups`): near the objects it met, not their entries in every tree's
/// version. Format: a counter name.
pub(crate) const POSITION_LOOKUPS: &str = "vcs_store.git_upload.position_lookups";
/// Counter: the ids the fetch's cache of positions answered itself (A-911). Format: a counter name.
pub(crate) const POSITION_CACHE_HITS: &str = "vcs_store.git_upload.position_cache_hits";
/// Counter: of [`POSITION_LOOKUPS`], those whose slot in the fetch's cache held another id: an upper bound on the ids
/// lost to another's slot, since an id met the first time finds a taken slot too once the cache is warm
/// (`slates_git::store::PositionCounts::conflicts`). Format: a counter name.
pub(crate) const POSITION_CACHE_CONFLICTS: &str = "vcs_store.git_upload.position_cache_conflicts";
/// Counted most: the most entries one unit of a fetch's walk took before asking whether its step was spent (main
/// 01a20182's order of 2026-11-25: 280,392 polls past the step quantum in one clone of git/git, a tree opened whole a
/// unit). Format: a counter name.
pub(crate) const UNIT_ENTRIES_MOST: &str = "vcs_store.git_upload.unit_entries_most";
/// Counted most: the longest tree, in bytes, one unit of a fetch's walk read and parsed whole (main 01a20182's order of
/// 2026-11-25: against the step quantum's bytes on a whole clone). Format: a counter name.
pub(crate) const TREE_PARSE_BYTES_MOST: &str = "vcs_store.git_upload.tree_parse_bytes_most";
/// Counted most: the most deltas one of a fetch's tree reads applied going back up the tree's chain in the store
/// (`slates_git::store::PositionCounts::tree_deltas_most`; main 01a20182's order of 2026-11-25: what a 0.45 to 0.59 ms
/// `open_tree` unit spends, its parse or the store's read under it). Format: a counter name.
pub(crate) const TREE_DELTAS_MOST: &str = "vcs_store.git_upload.tree_deltas_most";
/// Counter: the deltas a fetch's tree reads applied, summed: against the walk's trees opened, a tree's mean chain read.
/// Format: a counter name.
pub(crate) const TREE_DELTAS: &str = "vcs_store.git_upload.tree_deltas";
/// Counter: of [`TREE_DELTAS`], each tree read's past its first, summed (`slates_git::store::PositionCounts::
/// tree_deltas_past_one`): the most a read cache keeping every chain could spare, a read of a delta applying its own.
/// Format: a counter name.
pub(crate) const TREE_DELTAS_PAST_ONE: &str = "vcs_store.git_upload.tree_deltas_past_one";
/// Counter: a fetch's tree reads that found the tree, or an entry of its chain, kept by its fork's read cache
/// (`slates_git::store::PositionCounts::read_cache_hits`; main 01a20182's reading of 2026-11-25: on git/git the cache cut
/// chain rebuilds by 2.1 % where a one-directory fixture cut 85 %). Format: a counter name.
pub(crate) const READ_CACHE_HITS: &str = "vcs_store.git_upload.read_cache_hits";
/// Counter: a fetch's tree reads that inflated their chain's root, an entry whole in its pack: the roots inflated,
/// beside [`TREE_DELTAS`], the steps rebuilt over them (`slates_git::store::PositionCounts::tree_bases_inflated`; main's
/// order of 2026-11-26). The read cache keeps the root and every step's result, so its saving is roots and steps both.
/// Derived: reuse = this ÷ distinct, headroom = this − distinct, distinct the roots the pushed pack's trees' chains end
/// at, read offline by `git verify-pack -v` and never counted here. Format: a counter name.
pub(crate) const TREE_BASES_INFLATED: &str = "vcs_store.git_upload.tree_bases_inflated";
/// Counter: the times a fetch's walk widened its read cache before a tree's read. Format: a counter name.
pub(crate) const READ_CACHE_WIDENED: &str = "vcs_store.git_upload.read_cache_widened";
/// Counter: the times a fetch's admission refused its read cache the room a tree's read asked. Format: a counter name.
pub(crate) const READ_CACHE_REFUSED: &str = "vcs_store.git_upload.read_cache_refused";
/// Counted most: the most bytes a fetch's read cache was allowed to keep. Format: a counter name.
pub(crate) const READ_CACHE_BUDGET_MOST: &str = "vcs_store.git_upload.read_cache_budget_most";
/// Counter: fetches whose cache of positions was refused the room its walk's work asked, each then as slow as with no
/// cache (A-911: a cache costs time, never an answer). Format: a counter name.
pub(crate) const POSITION_CACHE_UNROOMED: &str = "vcs_store.git_upload.position_cache_unroomed";

/// A counter of a fetch's stream's paths ([`STREAM_COUNTED`]): its name and the stream's count it adds.
pub(crate) type StreamCount = (&'static str, fn(&UploadCounters) -> u64);

/// Counter: cold full clones streamed verbatim from a verified single packfile (Path A). Format: a counter name.
pub(crate) const DIRECT_PACK_STREAMS: &str = "vcs_store.git_upload.direct_pack_streams";
/// Counter: cold filtered clones planned directly from `Repository::kinds` (Path B). Format: a counter name.
pub(crate) const WHOLE_REPO_FILTERED_CLONES: &str =
  "vcs_store.git_upload.whole_repo_filtered_clones";
/// Counter: packed entries reused in one step directly from a cached `ContentStore` window.
/// Format: a counter name.
pub(crate) const SINGLE_WINDOW_REUSED: &str = "vcs_store.git_upload.single_window_reused";
/// Counter: cold-clone `Away` pack windows streamed via BLAKE3-verified `DirectPack` bypass
/// without `ContentStore` insert/evict churn (Path A non-vacuity). Format: a counter name.
pub(crate) const DIRECT_PACK_BYPASS_WINDOWS: &str =
  "vcs_store.git_upload.direct_pack_bypass_windows";

/// Counters: the paths a fetch's stream sent its objects by (`slates_git::store::UploadCounters`, A-859; main 01a20182's
/// order of 2026-11-22 04:53), counted on its shard as each step of its answer writes, so the daemon's status says which
/// path a clone's objects took, a clone cut short too. Format: each a counter name and the stream's count it adds.
pub(crate) const STREAM_COUNTED: [StreamCount; 22] = [
  ("vcs_store.git_upload.parts_copied", |c| c.parts_copied),
  ("vcs_store.git_upload.parts_by_entry", |c| c.parts_by_entry),
  ("vcs_store.git_upload.entries_judged", |c| c.entries_judged),
  ("vcs_store.git_upload.entries_copied", |c| c.entries_copied),
  ("vcs_store.git_upload.headers_rewritten", |c| {
    c.headers_rewritten
  }),
  ("vcs_store.git_upload.made_whole", |c| c.made_whole),
  ("vcs_store.git_upload.loose_whole", |c| c.loose_whole),
  ("vcs_store.git_upload.loose_deltas", |c| c.loose_deltas),
  ("vcs_store.git_upload.loose_unsearched", |c| {
    c.loose_unsearched
  }),
  ("vcs_store.git_upload.reused_whole", |c| c.reused_whole),
  ("vcs_store.git_upload.reused_deltas", |c| c.reused_deltas),
  ("vcs_store.git_upload.reuse_refused", |c| c.reuse_refused),
  ("vcs_store.git_upload.reuse_no_entry", |c| c.reuse_no_entry),
  ("vcs_store.git_upload.reuse_unread", |c| c.reuse_unread),
  ("vcs_store.git_upload.reuse_crc_missed", |c| {
    c.reuse_crc_missed
  }),
  ("vcs_store.git_upload.reuse_rebuilt", |c| c.reuse_rebuilt),
  ("vcs_store.git_upload.backward_reads", |c| c.backward_reads),
  ("vcs_store.git_upload.stops", |c| c.stops),
  (DIRECT_PACK_STREAMS, |c| c.direct_pack_streams),
  (WHOLE_REPO_FILTERED_CLONES, |c| c.whole_repo_filtered_clones),
  (SINGLE_WINDOW_REUSED, |c| c.single_window_reused),
  (DIRECT_PACK_BYPASS_WINDOWS, |c| c.direct_pack_bypass_windows),
];

/// Counter: deflate states the shard's thread made, none kept to take (A-868, `slates_git::store::deflaters`): O(the
/// deflates under way at once on the shard), never O(objects × trials). Format: a counter name.
pub(crate) const DEFLATE_STATES_MADE: &str = "vcs_store.git_deflate.states_made";
/// Counter: deflate states taken again from those the shard's thread keeps (A-868). Format: a counter name.
pub(crate) const DEFLATE_STATES_REUSED: &str = "vcs_store.git_deflate.states_reused";
/// Counter: deflate states dropped, given back past what a thread keeps or let go idle (A-868). Format: a counter name.
pub(crate) const DEFLATE_STATES_DROPPED: &str = "vcs_store.git_deflate.states_dropped";

/// Counts on `state` the deflate states its thread made, took again and dropped since this was last called (A-868):
/// the git crate counts them on the thread, a shard's.
pub(crate) fn count_deflaters(state: &mut ShardState) {
  let counts = slates_git::store::deflaters::take_counts();
  for (name, by) in [
    (DEFLATE_STATES_MADE, counts.made),
    (DEFLATE_STATES_REUSED, counts.reused),
    (DEFLATE_STATES_DROPPED, counts.dropped),
  ] {
    if by > 0 {
      state.count(name, by);
    }
  }
}

/// A-639's stream as upload-pack's pack source on the owner shard (the module doc): each turn on the shard's clock, at
/// the owner's exchange, within the step quantum the shard keeps when the step was lent.
#[derive(Debug)]
pub(crate) struct ShardPacks {
  /// What a saved byte is worth in time.
  exchange: Exchange,
  /// The nanoseconds a turn may spend.
  quantum_ns: u64,
  /// The shard's pacing environment (A-783, `git_push::shard_pace_env`), which the choosing steps are paced by.
  env: slates_pace::Env,
  /// The stream's counters before this step's first write and after its last, for the shard to count what the step's
  /// writes added once it ends ([`STREAM_COUNTED`]); none where the step wrote none.
  counted: Option<(UploadCounters, UploadCounters)>,
  /// What this step's choice of the pack's objects did resolving their ids (A-911).
  chose: slates_git::store::PositionCounts,
  /// The nanoseconds this step's pack's plan begun and its bytes written took ([`LONG_WORK_BY_STAGE`]).
  staged_ns: [u64; 2],
  /// Optional seed of a clone assembled from landed packs, captured during [`PackSource::begin`] for
  /// [`parallel_partial::PartialPackParallel`] (W13.2-A2).
  partial_seed: Option<Box<PartialPackSeed>>,
}

impl ShardPacks {
  /// The source on `state`'s shard, at its link's price and its step quantum now.
  fn of(state: &ShardState) -> ShardPacks {
    ShardPacks {
      exchange: exchange(state),
      quantum_ns: state.config.step_quantum_ns(),
      env: crate::git_push::shard_pace_env(state),
      counted: None,
      chose: slates_git::store::PositionCounts::default(),
      staged_ns: [0, 0],
      partial_seed: None,
    }
  }

  /// Counts on `state` what the stream's writes counted in this step ([`STREAM_COUNTED`]), and the deflate states its
  /// shard thread made and took again ([`count_deflaters`]).
  fn count_on(&self, state: &mut ShardState) {
    count_deflaters(state);
    count_units(state);
    // Each field named, so one added to `PositionCounts` fails to build until it is told here (as in `chose`).
    let slates_git::store::PositionCounts {
      lookups,
      hits,
      conflicts,
      unroomed,
      entries_most,
      tree_bytes_most,
      tree_deltas_most,
      tree_deltas,
      tree_deltas_past_one,
      tree_bases_inflated,
      read_cache_hits,
      read_cache_widened,
      read_cache_refused,
      read_cache_budget_most,
    } = self.chose;
    state.count_max(UNIT_ENTRIES_MOST, entries_most);
    state.count_max(TREE_PARSE_BYTES_MOST, tree_bytes_most);
    state.count_max(TREE_DELTAS_MOST, tree_deltas_most);
    state.count_max(READ_CACHE_BUDGET_MOST, read_cache_budget_most);
    for (name, by) in [
      (POSITION_LOOKUPS, lookups),
      (POSITION_CACHE_HITS, hits),
      (POSITION_CACHE_CONFLICTS, conflicts),
      (POSITION_CACHE_UNROOMED, unroomed),
      (TREE_DELTAS, tree_deltas),
      (TREE_DELTAS_PAST_ONE, tree_deltas_past_one),
      (TREE_BASES_INFLATED, tree_bases_inflated),
      (READ_CACHE_HITS, read_cache_hits),
      (READ_CACHE_WIDENED, read_cache_widened),
      (READ_CACHE_REFUSED, read_cache_refused),
    ] {
      if by > 0 {
        state.count(name, by);
      }
    }
    let Some((before, after)) = self.counted else {
      return;
    };
    for (name, of) in STREAM_COUNTED {
      let by = of(&after).saturating_sub(of(&before));
      if by > 0 {
        state.count(name, by);
      }
    }
  }

  /// A-639's stream's source for one call, its turns on `clock`.
  fn fragments<'c>(&self, clock: &'c mut ShardClock) -> Fragments<'c> {
    Fragments {
      clock,
      exchange: self.exchange,
      quantum_ns: self.quantum_ns,
    }
  }
}

impl PackSource for ShardPacks {
  type Pack = Streamed;

  /// The shard's choosing pace, begun now, on the shard's clock (§4.3; A-745, A-783): each choosing unit is timed by
  /// its kind ([`note_unit`]) and the next granted only where its kind's estimate fits the step's quantum (or more
  /// quanta while no one waits on the shard).
  fn turn(&self) -> impl FnMut() -> bool + 'static {
    let began = slates_rt::futures::now_ns();
    let quantum = self.env.quantum_ns;
    let mut pace = ChoosePace::begin(self.env, began);
    // Asked before each unit but the first: the unit just run timed by its kind ([`note_unit`]), and the next granted only
    // where it fits by its own kind's estimate (A-783).
    move || {
      let now = slates_rt::futures::now_ns();
      CHOOSE_COSTS.with(|costs| match costs.try_borrow_mut() {
        Ok(mut costs) => pace.spent(now, &mut costs, quantum),
        Err(_) => now.saturating_sub(began) >= quantum,
      })
    }
  }

  fn begin(
    &mut self,
    served: &Served<'_>,
    plan: &PackPlan<'_>,
    admission: &mut Admission,
  ) -> Result<Streamed, PackRefused> {
    let began = slates_rt::futures::now_ns();
    let begun = self
      .fragments(&mut ShardClock)
      .begin(served, plan, admission);
    if begun.is_ok() {
      self.partial_seed = PartialPackSeed::of(served, plan).map(Box::new);
    }
    let took = slates_rt::futures::now_ns().saturating_sub(began);
    self.staged_ns[0] = self.staged_ns[0].saturating_add(took);
    begun
  }

  fn write(
    &mut self,
    served: &Served<'_>,
    pack: &mut Streamed,
    admission: &mut Admission,
    out: &mut Vec<u8>,
    room: usize,
  ) -> Result<bool, PackRefused> {
    let before = self
      .counted
      .map_or_else(|| pack.counters(), |(before, _)| before);
    let began = slates_rt::futures::now_ns();
    let written = self
      .fragments(&mut ShardClock)
      .write(served, pack, admission, out, room);
    let took = slates_rt::futures::now_ns().saturating_sub(began);
    self.staged_ns[1] = self.staged_ns[1].saturating_add(took);
    self.counted = Some((before, pack.counters()));
    written
  }

  /// Adds a walk's `counts` to the step's: each field named, so a field added to `PositionCounts` fails to build until
  /// it is summed here (`tree_deltas_past_one` was left out once, and the fetch counted 0 whatever the store counted).
  fn chose(&mut self, counts: slates_git::store::PositionCounts) {
    let slates_git::store::PositionCounts {
      lookups,
      hits,
      conflicts,
      unroomed,
      entries_most,
      tree_bytes_most,
      tree_deltas_most,
      tree_deltas,
      tree_deltas_past_one,
      tree_bases_inflated,
      read_cache_hits,
      read_cache_widened,
      read_cache_refused,
      read_cache_budget_most,
    } = counts;
    let chose = &mut self.chose;
    for (sum, by) in [
      (&mut chose.lookups, lookups),
      (&mut chose.hits, hits),
      (&mut chose.conflicts, conflicts),
      (&mut chose.unroomed, unroomed),
      (&mut chose.tree_deltas, tree_deltas),
      (&mut chose.tree_deltas_past_one, tree_deltas_past_one),
      (&mut chose.tree_bases_inflated, tree_bases_inflated),
      (&mut chose.read_cache_hits, read_cache_hits),
      (&mut chose.read_cache_widened, read_cache_widened),
      (&mut chose.read_cache_refused, read_cache_refused),
    ] {
      *sum = sum.saturating_add(by);
    }
    for (most, of) in [
      (&mut chose.entries_most, entries_most),
      (&mut chose.tree_bytes_most, tree_bytes_most),
      (&mut chose.tree_deltas_most, tree_deltas_most),
      (&mut chose.read_cache_budget_most, read_cache_budget_most),
    ] {
      *most = (*most).max(of);
    }
  }
}

/// The shard's clock (§4.3), which a turn's quantum is spent on.
pub(super) struct ShardClock;

impl Clock for ShardClock {
  fn now_ns(&mut self) -> u64 {
    slates_rt::futures::now_ns()
  }
}

#[cfg(test)]
pub(crate) mod w12d_tests {
  use super::*;
  use crate::vcs_http::git::{GitServices, Start, UploadServices};
  use crate::vcs_store::read_through;
  use slates_db::catalog::RepositoryId;
  use slates_git::http::{Service, Version};
  use slates_git::object_name::{Kind, ObjectFormat, ObjectId};
  use slates_git::pktline::{self, Packet};
  use slates_git::store::learn::{Exchange, Levels, Rates};

  const TEST_RATES: Rates = Rates {
    deflate_ns_per_kib: [
      2_000, 8_000, 9_000, 11_000, 14_000, 17_000, 20_000, 26_000, 40_000, 60_000,
    ],
    deflate_saved_per_mille: [0, 520, 540, 560, 580, 590, 600, 605, 608, 610],
    search_ns_per_kib: 4_000,
  };

  fn trained_blob_levels() -> Levels {
    let mut levels = Levels::default();
    for lvl in 0..10u32 {
      let idx = usize::try_from(lvl).unwrap();
      let saved_pm = TEST_RATES.deflate_saved_per_mille[idx];
      let input = 32_768u64;
      let output = input - (input * saved_pm / 1_000);
      let ns = TEST_RATES.deflate_ns(lvl, input);
      levels.record(Kind::Blob, lvl, (input, output, ns));
    }
    levels
  }

  fn assert_wan_link_price_safety(levels: &Levels) {
    let cold = Exchange::cold(TEST_RATES);
    let mut wan_pacing = Pacing::default();
    let mut wan_price = LinkPrice::default();
    let mut clock_ns = 0_u64;
    // 4 MiB Linux SO_SNDBUF burst on 1 Mbps WAN (64 x 64 KiB, waited=false, 2 us memcpy).
    for _ in 0..64 {
      clock_ns = clock_ns.saturating_add(2_000);
      let taught = wan_pacing.sent_git(
        Sent {
          bytes: 64 << 10,
          ns: 2_000,
          waited: false,
        },
        clock_ns,
        cold,
      );
      assert_eq!(
        taught, None,
        "initial <= 4 MiB SO_SNDBUF fill must not price WAN"
      );
    }
    // 5th MiB draining over 8 seconds on 1 Mbps WAN (8,000 ns/B >> Exchange::cold): teaches nothing.
    for _ in 0..16 {
      clock_ns = clock_ns.saturating_add(500_000_000);
      assert_eq!(
        wan_pacing.sent_git(
          Sent {
            bytes: 64 << 10,
            ns: 2_000,
            waited: false,
          },
          clock_ns,
          cold,
        ),
        None
      );
    }
    assert_eq!(wan_price.exchange(TEST_RATES), None);
    // Once socket blocks (`waited: true`), normal A-859 learning teaches true WAN speed.
    for _ in 0..16 {
      let wait_ns = (64 << 10) * 1_000;
      clock_ns = clock_ns.saturating_add(wait_ns);
      let taught = wan_pacing
        .sent_git(
          Sent {
            bytes: 64 << 10,
            ns: wait_ns,
            waited: true,
          },
          clock_ns,
          cold,
        )
        .expect("waited WAN write teaches");
      wan_price.learn(taught);
    }
    let wan_exchange = wan_price.exchange(TEST_RATES).expect("WAN learned");
    let wan_level = levels.level(Kind::Blob, wan_exchange).expect("WAN level");
    assert!(
      wan_level > 0,
      "slow WAN must select compression: {wan_level}"
    );
  }

  fn assert_loopback_link_price_warms_past_sndbuf(levels: &Levels) {
    let cold = Exchange::cold(TEST_RATES);
    let mut lo_pacing = Pacing::default();
    let mut lo_price = LinkPrice::default();
    let mut clock_ns = 0_u64;
    // First 4 MiB (= SO_SNDBUF_CEILING): teaches nothing while filling buffer ceiling.
    for _ in 0..64 {
      clock_ns = clock_ns.saturating_add(400_000);
      assert_eq!(
        lo_pacing.sent_git(
          Sent {
            bytes: 64 << 10,
            ns: 2_000,
            waited: false,
          },
          clock_ns,
          cold,
        ),
        None
      );
    }
    // Next 4 MiB drained in ~16 ms wall time (~40 ms total for 8 MiB -> ~10 ns/B < cold ~32 ns/B).
    for _ in 0..64 {
      clock_ns = clock_ns.saturating_add(250_000);
      if let Some(taught) = lo_pacing.sent_git(
        Sent {
          bytes: 64 << 10,
          ns: 2_000,
          waited: false,
        },
        clock_ns,
        cold,
      ) {
        lo_price.learn(taught);
      }
    }
    let lo_exchange = lo_price.exchange(TEST_RATES).expect("loopback learned");
    let cold_level = levels
      .level(Kind::Blob, Exchange::cold(TEST_RATES))
      .expect("cold level");
    let lo_level = levels
      .level(Kind::Blob, lo_exchange)
      .expect("loopback level");
    assert!(cold_level > 0, "cold default compresses");
    assert_eq!(
      lo_level, 0,
      "fast loopback past 4 MiB drained picks level 0"
    );
  }

  /// W12-D WAN-safety + loopback-consistency `LinkPrice` test:
  /// (a) Initial unblocked writes `<= SO_SNDBUF_CEILING` (4 MiB, Linux autotuned send buffer) and
  ///     slow unblocked writes on 1 Mbps WAN NEVER teach `LinkPrice`; once the socket blocks
  ///     (`waited: true`) `LinkPrice` learns true slow WAN speed and picks compressed output.
  /// (b) Sustained fast unblocked loopback delivery past `SO_SNDBUF_CEILING` (~40 ms wall time
  ///     for 8 MiB) satisfies the physical upper bound strictly faster than `Exchange::cold` and
  ///     warms `LinkPrice` to level `0`.
  #[test]
  fn w12d_link_price_wan_safe_and_loopback_consistent() {
    let levels = trained_blob_levels();
    assert_wan_link_price_safety(&levels);
    assert_loopback_link_price_warms_past_sndbuf(&levels);
  }

  /// Builds a protocol v2 `fetch` request for `want`, optionally advertising `ofs-delta`.
  pub(crate) fn v2_fetch_req(want: ObjectId, ofs_delta: bool) -> Vec<u8> {
    let mut req = Vec::new();
    pktline::write(Packet::Data(b"command=fetch\n"), &mut req).unwrap();
    pktline::write(Packet::Delim, &mut req).unwrap();
    pktline::write(Packet::Data(format!("want {want}\n").as_bytes()), &mut req).unwrap();
    if ofs_delta {
      pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).unwrap();
    }
    pktline::write(Packet::Data(b"no-progress\n"), &mut req).unwrap();
    pktline::write(Packet::Data(b"done\n"), &mut req).unwrap();
    pktline::write(Packet::Flush, &mut req).unwrap();
    req
  }

  /// Extracts raw packfile bytes from a protocol v2 sideband `packfile` response.
  pub(crate) fn extract_v2_pack(wire: &[u8]) -> Vec<u8> {
    let marker = b"000dpackfile\n";
    let start = wire
      .windows(marker.len())
      .position(|w| w == marker)
      .expect("packfile section")
      + marker.len();
    let mut rest = &wire[start..];
    let mut pack = Vec::new();
    let mut offset = 0_u64;
    while !rest.is_empty() {
      let (packet, used) = pktline::read(rest, offset).expect("pkt").expect("some");
      rest = &rest[used..];
      offset = offset.saturating_add(u64::try_from(used).unwrap());
      match packet {
        Packet::Data(line) if line.first() == Some(&1) => pack.extend_from_slice(&line[1..]),
        Packet::Flush => break,
        _ => {}
      }
    }
    pack
  }

  /// Minimal RFC 1950 + RFC 1951 stored-block zlib stream for deterministic multi-window packs.
  fn stored_zlib(bytes: &[u8]) -> Vec<u8> {
    const ADLER_MOD: u32 = 65_521;
    const BLOCK_MAX: usize = 65_535;
    let mut out = vec![0x78, 0x01];
    let mut offset = 0usize;
    loop {
      let take = bytes.len().saturating_sub(offset).min(BLOCK_MAX);
      let final_bit = u8::from(offset + take == bytes.len());
      let len = u16::try_from(take).unwrap();
      out.push(final_bit);
      out.extend_from_slice(&len.to_le_bytes());
      out.extend_from_slice(&(!len).to_le_bytes());
      out.extend_from_slice(&bytes[offset..offset + take]);
      offset += take;
      if final_bit == 1 {
        break;
      }
    }
    let (mut low, mut high) = (1_u32, 0_u32);
    for &b in bytes {
      low = (low + u32::from(b)) % ADLER_MOD;
      high = (high + low) % ADLER_MOD;
    }
    out.extend_from_slice(&((high << 16) | low).to_be_bytes());
    out
  }

  /// Encodes a valid SHA-1 Git packfile containing `objects` as whole entries.
  fn build_raw_pack(objects: &[(Kind, &[u8])]) -> Vec<u8> {
    use slates_git::entry::{self, Header, Representation};
    let mut pack = Vec::new();
    let mut writer = slates_git::pack::Writer::new(
      ObjectFormat::Sha1,
      u32::try_from(objects.len()).unwrap(),
      &mut pack,
    );
    let mut at = entry::PACK_HEADER_LEN;
    for &(kind, content) in objects {
      let header = Header {
        representation: Representation::Whole(kind),
        size: u64::try_from(content.len()).unwrap(),
      };
      let zlib = stored_zlib(content);
      entry::write(header, at, &mut writer).unwrap();
      slates_git::out::Out::put(&mut writer, &zlib);
      at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
    }
    writer.finish().unwrap();
    pack
  }

  /// Seeds a real store-backed daemon with a single multi-window (`>= 8` windows) Git packfile
  /// landed in `slates-store` with EVERY pack window let go (`Away`).
  pub(crate) fn setup_away_pack_daemon(
    name: &str,
    blob_count: usize,
    blob_size: usize,
  ) -> (
    crate::test_store::TestStore,
    crate::Daemon,
    RepositoryId,
    ObjectId,
    Vec<u8>,
    Vec<slates_vcs::ContentId>,
  ) {
    let (store_dir, daemon) = crate::test_store::audit_daemon_stored();
    setup_away_pack_on_daemon((store_dir, daemon), name, blob_count, blob_size)
  }

  /// Like [`setup_away_pack_daemon`] on a caller-supplied `(store_dir, daemon)` pair.
  fn setup_away_pack_on_daemon(
    (store_dir, daemon): (crate::test_store::TestStore, crate::Daemon),
    name: &str,
    blob_count: usize,
    blob_size: usize,
  ) -> (
    crate::test_store::TestStore,
    crate::Daemon,
    RepositoryId,
    ObjectId,
    Vec<u8>,
    Vec<slates_vcs::ContentId>,
  ) {
    let repo_id = crate::git_push::tests::git_repository_on(&daemon, name);
    let mut blobs = Vec::with_capacity(blob_count);
    for idx in 0..blob_count {
      let mut bytes = Vec::with_capacity(blob_size);
      let mut s = 0x9e37_79b9_7f4a_7c15_u64.wrapping_add(u64::try_from(idx).unwrap() * 0x10001);
      for _ in 0..blob_size {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        bytes.push((s & 0xFF) as u8);
      }
      let id = slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &bytes).unwrap();
      blobs.push((format!("f{idx:03}.bin"), id, bytes));
    }
    let mut entries: Vec<(Vec<u8>, ObjectId)> = blobs
      .iter()
      .map(|(n, id, _)| (n.as_bytes().to_vec(), *id))
      .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut tree_bytes = Vec::new();
    for (name_b, id) in &entries {
      tree_bytes.extend_from_slice(b"100644 ");
      tree_bytes.extend_from_slice(name_b);
      tree_bytes.push(0);
      tree_bytes.extend_from_slice(id.as_bytes());
    }
    let tree_id =
      slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Tree, &tree_bytes).unwrap();
    let commit_bytes = format!(
      "tree {tree_id}\nauthor A <a@b> 1700000000 +0000\ncommitter A <a@b> 1700000000 +0000\n\nw12d\n"
    )
    .into_bytes();
    let commit_id =
      slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Commit, &commit_bytes).unwrap();
    let mut pack_objs: Vec<(Kind, &[u8])> = Vec::with_capacity(blob_count + 2);
    pack_objs.push((Kind::Commit, &commit_bytes));
    pack_objs.push((Kind::Tree, &tree_bytes));
    for (_, _, b) in &blobs {
      pack_objs.push((Kind::Blob, b.as_slice()));
    }
    let pack = build_raw_pack(&pack_objs);
    let mut cmd_req = Vec::new();
    let zero = "0".repeat(40);
    let line = format!("{zero} {commit_id} refs/heads/main\0report-status ofs-delta\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut cmd_req).unwrap();
    pktline::write(Packet::Flush, &mut cmd_req).unwrap();
    cmd_req.extend_from_slice(&pack);
    let _received = crate::git_push::tests::pushed_on(&daemon, repo_id, &cmd_req);
    let pack_for_let_go = pack.clone();
    let win_ids = crate::daemon::observe_first(&daemon, move |state| {
      let content = state.vcs_stores.content().unwrap();
      let window = content.window();
      let ids: Vec<slates_vcs::ContentId> = pack_for_let_go
        .chunks(window)
        .map(slates_vcs::ContentId::of)
        .collect();
      let pack_id = slates_vcs::ContentId::of(&pack_for_let_go);
      crate::vcs_store::homes::landed_pack_here(state, pack_id);
      crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        for id in &ids {
          content.mark_landed(id);
        }
      });
      for id in &ids {
        let _ = crate::vcs_store::let_go_read(state, id);
      }
      ids
    });
    (store_dir, daemon, repo_id, commit_id, pack, win_ids)
  }

  fn assert_path_a_direct_pack_bypass(
    daemon: &crate::daemon::Daemon,
    repo_id: RepositoryId,
    commit_id: ObjectId,
    expected_pack: &[u8],
    win_ids: &[slates_vcs::ContentId],
  ) {
    let (tx_a, rx_a) = std::sync::mpsc::channel();
    let req_a = v2_fetch_req(commit_id, true);
    let win_ids_a = win_ids.to_vec();
    crate::daemon::observe_first(daemon, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .unwrap();
      let brought_before = state
        .refusals
        .get(read_through::BROUGHT_BACK)
        .copied()
        .unwrap_or(0);
      let task = slates_rt::futures::spawn(async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut ex = services.start(&start).unwrap();
        ex.run_body_bytes(&req_a).await.unwrap();
        ex.run_body_end().await.unwrap();
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        let stats = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          let still_away = win_ids_a
            .iter()
            .filter(|id| s.vcs_stores.content().unwrap().is_away(id))
            .count();
          (
            c(DIRECT_PACK_STREAMS),
            c(DIRECT_PACK_BYPASS_WINDOWS),
            c(PREFETCH_OVERLAP_HITS),
            c(read_through::BROUGHT_BACK) - brought_before,
            still_away,
          )
        })
        .unwrap();
        let _ = tx_a.send((wire, stats));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (wire_a, (dp_streams, dp_bypass, overlap_a, brought_a, still_away_a)) =
      rx_a.recv().expect("Path A finished");
    assert_eq!(extract_v2_pack(&wire_a), expected_pack, "Path A byte-exact");
    assert_eq!(dp_streams, 1, "Path A fired");
    assert!(
      dp_bypass >= u64::try_from(win_ids.len()).unwrap(),
      "all Away windows bypassed ContentStore: {dp_bypass} vs {}",
      win_ids.len()
    );
    assert!(
      overlap_a > 0,
      "Path A prefetch overlap non-vacuous: {overlap_a}"
    );
    assert_eq!(
      brought_a, 0,
      "Path A bypass must not call bring_back_hashed (zero ChunkStore churn)"
    );
    assert_eq!(
      still_away_a,
      win_ids.len(),
      "all windows stay Away after DirectPack bypass"
    );
  }

  fn assert_path_b_prefetch_overlap(
    daemon: &crate::daemon::Daemon,
    repo_id: RepositoryId,
    commit_id: ObjectId,
  ) {
    let (tx_b, rx_b) = std::sync::mpsc::channel();
    let req_b = v2_fetch_req(commit_id, false);
    crate::daemon::observe_first(daemon, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .unwrap();
      let overlap_before = state
        .refusals
        .get(PREFETCH_OVERLAP_HITS)
        .copied()
        .unwrap_or(0);
      let task = slates_rt::futures::spawn(async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut ex = services.start(&start).unwrap();
        ex.run_body_bytes(&req_b).await.unwrap();
        ex.run_body_end().await.unwrap();
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        let stats = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(PREFETCH_OVERLAP_HITS) - overlap_before,
            c(SINGLE_WINDOW_REUSED),
            c(PEAK_WINDOWS),
            c(PATH_B_WINDOW_JUMPS),
          )
        })
        .unwrap();
        let _ = tx_b.send((wire, stats));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (wire_b, (overlap_b, reused_b, peak_b, jumps_b)) = rx_b.recv().expect("Path B finished");
    let pack_b = extract_v2_pack(&wire_b);
    let unpacked_b = slates_git::unpack::read_whole(
      &pack_b,
      ObjectFormat::Sha1,
      &slates_git::unpack::NoIndex,
      &mut Admission::new(u64::MAX),
    )
    .expect("Path B pack valid");
    assert_eq!(unpacked_b.objects.len(), 26, "24 blobs + tree + commit");
    assert!(
      overlap_b > 0,
      "Path B prefetch overlap non-vacuous: {overlap_b}"
    );
    assert!(
      jumps_b > 0,
      "Path B partition_point window jumps non-vacuous: {jumps_b}"
    );
    assert!(
      reused_b > 0,
      "Path B crc32fast single-window reuse intact: {reused_b}"
    );
    assert!(
      peak_b <= LOOK_AHEAD_WINDOWS + 1,
      "Path B Resident peak bounded: {peak_b}"
    );
  }

  fn assert_disconnect_cancellation_releases_budget(
    daemon: &crate::daemon::Daemon,
    repo_id: RepositoryId,
    commit_id: ObjectId,
  ) {
    let (tx_c, rx_c) = std::sync::mpsc::channel();
    let req_c = v2_fetch_req(commit_id, true);
    crate::daemon::observe_first(daemon, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .unwrap();
      let task = slates_rt::futures::spawn(async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let committed_before = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let (mid_committed, more_after_one) = {
          let mut ex = services.start(&start).unwrap();
          ex.run_body_bytes(&req_c).await.unwrap();
          ex.run_body_end().await.unwrap();
          let mut out = Vec::new();
          let more = ex.run_reply(&mut out).await.unwrap();
          let mid = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
          (mid, more)
          // `ex` (with in-flight overlapped BulkPool wave N+1) is dropped right here!
        };
        let wait_cap = crate::daemon::OBSERVE_BUDGET_NS / 2;
        let started = slates_rt::futures::now_ns();
        let mut committed_after = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        while committed_after > committed_before
          && slates_rt::futures::now_ns().saturating_sub(started) < wait_cap
        {
          slates_rt::futures::yield_now().await;
          committed_after = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        }
        let _ = tx_c.send((
          committed_before,
          mid_committed,
          committed_after,
          more_after_one,
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (before_c, mid_c, after_c, more_c) = rx_c.recv().expect("cancellation test finished");
    assert!(more_c, "fetch was mid-flight when dropped");
    assert!(
      mid_c > before_c,
      "prefetch actively held live ShardBudget mid-flight: {mid_c} vs {before_c}"
    );
    assert_eq!(
      after_c, before_c,
      "dropping Upload mid-prefetch must leak ZERO ShardBudget bytes"
    );
  }

  /// W12-D non-vacuity + cancellation-drop test:
  /// 1) Path A (`DirectPack`, `ofs-delta`) over an 8+ window `Away` pack streams byte-identical
  ///    pack bytes with `direct_pack_bypass_windows >= 8`, `prefetch_overlap_hits > 0`, and
  ///    `BROUGHT_BACK == 0` (zero `ContentStore` insert/evict churn).
  /// 2) Path B (`Stage::Loose`, no `ofs-delta`) over the same `Away` pack streams cleanly with
  ///    `prefetch_overlap_hits > 0`, `single_window_reused > 0`, and `peak_windows <= 3`.
  /// 3) Dropping an active `Upload<ShardStores>` mid-flight after kicking off prefetch leaks `0`
  ///    bytes of `ShardBudget`.
  #[test]
  fn w12d_direct_pack_bypass_path_b_prefetch_overlap_and_cancellation_drop() {
    let (_dir, daemon, repo_id, commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-pipeline", 24, 100_000);
    assert!(
      win_ids.len() >= 8,
      "need >= 8 windows to exercise pipelined prefetch: {}",
      win_ids.len()
    );
    assert_path_a_direct_pack_bypass(&daemon, repo_id, commit_id, &expected_pack, &win_ids);
    assert_path_b_prefetch_overlap(&daemon, repo_id, commit_id);
    assert_disconnect_cancellation_releases_budget(&daemon, repo_id, commit_id);
    daemon.stop();
  }

  /// W12-D R1 Blocker #1: slow-making server (640 KB/s over 64 MiB), 4 MiB Linux `SO_SNDBUF`
  /// burst on 1 Mbps WAN, and adversarial slow-then-burst WAN sequence must NEVER poison
  /// `LinkPrice` to level 0.
  #[test]
  fn r1_blocker1_red_first_wan_and_slow_making_never_poison_link_price() {
    let cold = Exchange::cold(TEST_RATES);
    let mut slow_server = Pacing::default();
    let mut clock_ns = 0_u64;
    let taught: Vec<(u64, u64)> = (0..1_024)
      .filter_map(|_| {
        // 64 KiB every 100 ms = 640 KB/s (1,562 ns/B >> cold)
        clock_ns = clock_ns.saturating_add(100_000_000);
        slow_server.sent_git(
          Sent {
            bytes: 64 << 10,
            ns: 2_000,
            waited: false,
          },
          clock_ns,
          cold,
        )
      })
      .collect();
    assert!(
      taught.is_empty(),
      "slow-making server with waited=false must teach nothing, got {} samples",
      taught.len()
    );
    let mut wan_4mib = Pacing::default();
    let mut wan_clock = 0_u64;
    let burst: Vec<(u64, u64)> = (0..64)
      .filter_map(|_| {
        wan_clock = wan_clock.saturating_add(2_000);
        wan_4mib.sent_git(
          Sent {
            bytes: 64 << 10,
            ns: 2_000,
            waited: false,
          },
          wan_clock,
          cold,
        )
      })
      .collect();
    assert!(
      burst.is_empty(),
      "4 MiB Linux SO_SNDBUF burst on 1 Mbps WAN must teach nothing, got {} samples",
      burst.len()
    );
    // Adversarial slow-drain (32s for 1 Mbps) followed by a 1 MiB burst into emptied SO_SNDBUF:
    wan_clock = wan_clock.saturating_add(32_000_000_000);
    let post_drain_burst: Vec<(u64, u64)> = (0..16)
      .filter_map(|_| {
        wan_clock = wan_clock.saturating_add(2_000);
        wan_4mib.sent_git(
          Sent {
            bytes: 64 << 10,
            ns: 2_000,
            waited: false,
          },
          wan_clock,
          cold,
        )
      })
      .collect();
    assert!(
      post_drain_burst.is_empty(),
      "post-drain WAN burst into emptied SO_SNDBUF must teach nothing: {post_drain_burst:?}"
    );
  }

  /// W12-D R1 Blocker #2: a speculative `PackPrefetch` slot with `len > CHUNK_PAGES *
  /// PIECE_BYTES` (2 MiB) launched before a slow WAN TCP pause `> TEST_PATIENCE_NS` must NOT fail
  /// with false `ReadThroughRefused::Unanswered` on a healthy `StoreOwner`.
  #[test]
  fn r1_blocker2_prefetch_does_not_timeout_during_slow_tcp_wait() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::git_push::tests::git_repository_on(&daemon, "w12d-b2");
    let big_len = 2usize << 20;
    let payload: Vec<u8> = (0..big_len)
      .map(|i| u8::try_from((i.wrapping_mul(17) ^ (i >> 4)) % 251).unwrap())
      .collect();
    let expected = slates_vcs::ContentId::of(&payload);
    let (disk, header, parts) = crate::daemon::observe_first(&daemon, move |state| {
      let header = slates_store::log::Header {
        tool: slates_store::log::Tool::Git,
        repository: 7,
        sequence: 0,
        judged_over: 0,
        grant: 0,
        work: 0,
        time_ns: slates_rt::futures::now_ns(),
        sections: 0,
      };
      (
        state.vcs_disk.clone().unwrap(),
        header,
        vec![(slates_store::log::SectionKind::Payload, payload)],
      )
    });
    assert!(crate::test_store::land_blocking(
      disk.clone(),
      header,
      parts
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        read_through::TEST_PATIENCE_NS.with(|c| c.set(250_000_000));
        let spec = read_through::AwayWindowSpec {
          disk,
          pack: expected,
          identity: expected,
          total_len: u64::try_from(big_len).unwrap(),
          index: 0,
          expected_window: expected,
          start: 0,
          len: u64::try_from(big_len).unwrap(),
          window_bytes: big_len,
        };
        let mut prefetch = PackPrefetch::default();
        assert!(prefetch.enqueue_spec(spec, true));
        // Simulates `kick_pack_prefetch` before TCP write: launches wave 1 (16 pieces = 1 MiB).
        prefetch.poll_once().await;
        // Simulates a slow WAN TCP write taking 2x TEST_PATIENCE_NS before turn 2 polls again.
        let _ = slates_rt::futures::sleep(500_000_000).await;
        prefetch.await_indices(expected, &[0], 0, big_len).await;
        let ok = matches!(
          prefetch.slots.first().map(|s| &s.state),
          Some(PrefetchSlotState::Ready(_))
        );
        let unanswered = crate::state::with_state(|s| {
          s.refusals
            .get(read_through::UNANSWERED)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        prefetch.clear();
        read_through::TEST_PATIENCE_NS.with(|c| c.set(0));
        let _ = tx.send((ok, unanswered));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (ok, unanswered) = rx.recv().expect("blocker2 finished");
    daemon.stop();
    assert!(ok, "healthy StoreOwner must succeed after slow TCP wait");
    assert_eq!(unanswered, 0, "must record 0 false UNANSWERED");
  }

  /// W12-D R1 Blocker #3: `PackPrefetch` charges peak `window + piece_pipeline_bytes` while
  /// `InFlight`, releases the piece-pipeline half upon `Ready`, releases 100% on `clear`/`Drop`,
  /// and refuses `ensure_layout` before allocating when `ShardBudget` is tight.
  #[test]
  fn r1_blocker3_prefetch_peak_ram_accounting_and_layout_precharge() {
    let (_dir, daemon, _repo_id, _commit_id, pack, _win_ids) =
      setup_away_pack_daemon("w12d-b3", 12, 100_000);
    let pack_len = u64::try_from(pack.len()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(_repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let window_bytes = state.vcs_stores.content().unwrap().window();
      let task = slates_rt::futures::spawn(async move {
        let base_committed = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let mut prefetch = PackPrefetch::default();
        // 1) Tighten ShardBudget so `ensure_layout` cannot fit and must refuse before allocating.
        let hold_bytes = crate::state::with_state(|s| {
          let avail = s.store.admittable();
          let reserve = avail.saturating_sub(16);
          assert!(s.store.grow(reserve).is_ok(), "drain shard admittable room");
          reserve
        })
        .unwrap();
        prefetch.ensure_layout(pack_root, pack_len);
        let refused_layout = prefetch.layout.is_none() && prefetch.charged_bytes == 0;
        let _ = crate::state::with_state(|s| {
          s.store
            .budget
            .release(slates_mem::budget::Reservation { bytes: hold_bytes });
        });
        // 2) With room available, `ensure_layout` charges `windows.capacity() * size_of`.
        prefetch.ensure_layout(pack_root, pack_len);
        let layout_charged = prefetch.layout.as_ref().map_or(0, |l| l.charged);
        let layout_cap_bytes = prefetch.layout.as_ref().map_or(0, |l| {
          to_u64(
            l.windows
              .capacity()
              .saturating_mul(core::mem::size_of::<(slates_vcs::ContentId, u64)>()),
          )
        });
        // 3) Enqueue one `Away` window: peak charged must equal `layout + spec.len + pipeline`.
        let spec = prefetch
          .direct_spec(pack_root, pack_len, 0)
          .expect("away 0");
        let expected_pipeline = read_through::piece_pipeline_bytes(spec.len, spec.window_bytes);
        let expected_peak = layout_charged + spec.len + expected_pipeline;
        assert!(prefetch.enqueue_spec(spec.clone(), true));
        let charged_in_flight = prefetch.charged_bytes;
        // 4) After completion -> `Ready`, piece-pipeline half is released so charged == layout + spec.len.
        prefetch
          .await_indices(pack_root, &[0], 0, window_bytes)
          .await;
        let charged_ready = prefetch.charged_bytes;
        let expected_ready = layout_charged + spec.len;
        // 5) Drop/clear returns 100% of charged bytes to ShardBudget.
        drop(prefetch);
        let end_committed = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let _ = tx.send((
          refused_layout,
          layout_charged,
          layout_cap_bytes,
          charged_in_flight,
          expected_peak,
          charged_ready,
          expected_ready,
          base_committed,
          end_committed,
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (
      refused_layout,
      layout_charged,
      layout_cap_bytes,
      charged_in_flight,
      expected_peak,
      charged_ready,
      expected_ready,
      base_committed,
      end_committed,
    ) = rx.recv().expect("blocker3 finished");
    daemon.stop();
    assert!(
      refused_layout,
      "ensure_layout must refuse under tight budget"
    );
    assert_eq!(
      layout_charged, layout_cap_bytes,
      "layout charged == capacity bytes"
    );
    assert_eq!(
      charged_in_flight, expected_peak,
      "peak in-flight = window + pipeline"
    );
    assert_eq!(
      charged_ready, expected_ready,
      "Ready releases pipeline half"
    );
    assert_eq!(end_committed, base_committed, "drop leaks 0 bytes");
  }

  /// W12-D R1 Blocker #4: an `Unanswered` failure on window 0 fails in 1x patience (<= 1
  /// `UNANSWERED` and <= 1 `RESIDENT_REFUSED`), and a `Missing` failure on window 1 after window 0
  /// leaves a 0-byte tombstone that never re-launches and fails cleanly once reached.
  #[test]
  fn r1_blocker4_unanswered_direct_window_fails_once_without_retries() {
    let (_dir, daemon, repo_id, commit_id, _expected_pack, _win_ids) =
      setup_away_pack_daemon("w12d-b4", 24, 100_000);
    let (tx, rx) = std::sync::mpsc::channel();
    let req = v2_fetch_req(commit_id, true);
    crate::daemon::observe_first(&daemon, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .unwrap();
      let task = slates_rt::futures::spawn(async move {
        read_through::TEST_PATIENCE_NS.with(|c| c.set(15_000_000));
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut ex = services.start(&start).unwrap();
        ex.run_body_bytes(&req).await.unwrap();
        ex.run_body_end().await.unwrap();
        read_through::TEST_UNANSWERED.with(|c| c.set(true));
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        read_through::TEST_UNANSWERED.with(|c| c.set(false));
        read_through::TEST_PATIENCE_NS.with(|c| c.set(0));
        let stats = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (c(read_through::UNANSWERED), c(RESIDENT_REFUSED))
        })
        .unwrap();
        let _ = tx.send(stats);
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (unanswered, resident_refused) = rx.recv().expect("blocker4 finished");
    // Part B: Window 0 Ready + Window 1 Missing tombstone never re-launches.
    let (tx2, rx2) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let window_bytes = state.vcs_stores.content().unwrap().window();
      let step = to_u64(window_bytes).max(1);
      let mut prefetch = PackPrefetch::default();
      prefetch.slots.push(PrefetchSlot {
        pack: pack_root,
        total_len: step * 4,
        index: 0,
        charged: 0,
        window_bytes: step,
        overlapped: false,
        state: PrefetchSlotState::Ready(slates_vcs::Hashed::of(vec![0u8; window_bytes])),
      });
      prefetch.slots.push(PrefetchSlot {
        pack: pack_root,
        total_len: step * 4,
        index: 1,
        charged: 0,
        window_bytes: step,
        overlapped: false,
        state: PrefetchSlotState::Failed(read_through::ReadThroughRefused::Missing { at: step }),
      });
      // Kick at start_index = 1 must keep the existing 0-byte Failed tombstone without replacing it.
      prefetch.enqueue_direct_windows((pack_root, step * 4, window_bytes), (1, 2), |_| false, true);
      let still_tombstone = prefetch
        .find_slot(pack_root, 1)
        .and_then(|pos| prefetch.slots.get(pos))
        .is_some_and(|s| matches!(s.state, PrefetchSlotState::Failed(_)) && s.charged == 0);
      prefetch.clear();
      let _ = tx2.send(still_tombstone);
    });
    let still_tombstone = rx2.recv().expect("tombstone check");
    daemon.stop();
    assert!(
      unanswered <= 1,
      "DirectPack must fail on 1x Unanswered without retrying, got {unanswered}"
    );
    assert!(
      resident_refused <= 1,
      "DirectPack must count <= 1 RESIDENT_REFUSED, got {resident_refused}"
    );
    assert!(
      still_tombstone,
      "Failed tombstone at offset > 0 must stay 0-byte and never be re-launched"
    );
  }

  /// W12-D R1 P3 #1 & #2: mixed resident window 0 + Away window 1 supplies window 1 in the same
  /// turn without breaking at offset 0, and transient `depth == 0` pins in `resident` are
  /// released once `depth > 0` resumes.
  #[test]
  fn r1_p3_mixed_resident_away_turn_and_resident_pin_release() {
    let (_dir, daemon, repo_id, commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-mixed", 24, 100_000);
    // Bring back ONLY window 0 so window 0 is resident while windows 1..N remain Away!
    let (tx, rx) = std::sync::mpsc::channel();
    let req = v2_fetch_req(commit_id, true);
    let req2 = req.clone();
    let win0 = win_ids[0];
    let pack_len = u64::try_from(expected_pack.len()).unwrap();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .unwrap();
      let task = slates_rt::futures::spawn(async move {
        let brought0 = read_through::bring_back_window(slates_git::store::packed::Waited {
          pack: pack_root,
          len: pack_len,
          offset: 0,
        })
        .await
        .expect("bring back win0")
        .expect("win0 was away");
        let win0_resident =
          crate::state::with_state(|s| !s.vcs_stores.content().unwrap().is_away(&win0)).unwrap();
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut ex = services.start(&start).unwrap();
        ex.run_body_bytes(&req).await.unwrap();
        ex.run_body_end().await.unwrap();
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        drop(brought0);
        let _ = crate::state::with_state(|s| crate::vcs_store::let_go_read(s, &win0));
        // P3 #2: transient `depth == 0` turn falls back to `read_ahead` (pinning windows in
        // `resident`); once `ShardBudget` frees up (`depth > 0`), subsequent mid-fetch turns MUST
        // release those pins via `let_go_behind` BEFORE EOF!
        let let_go_before =
          crate::state::with_state(|s| s.refusals.get(LET_GO_BEHIND).copied().unwrap_or(0))
            .unwrap();
        let mut ex2 = services.start(&start).unwrap();
        ex2.run_body_bytes(&req2).await.unwrap();
        ex2.run_body_end().await.unwrap();
        // Tighten budget below 1 prefetch slot (`< 2 * window`) for turn 1 so `depth == 0`.
        let win_size =
          crate::state::with_state(|s| s.vcs_stores.content().unwrap().window()).unwrap();
        let tight_hold = crate::state::with_state(|s| {
          let avail = s.store.admittable();
          let keep = to_u64(win_size).saturating_add(to_u64(win_size) / 2);
          let take = avail.saturating_sub(keep);
          let _ = s.store.grow(take);
          take
        })
        .unwrap();
        let mut wire2 = Vec::new();
        // Run turns until `read_ahead` pins at least one window under `depth == 0`.
        let mut more = true;
        for _ in 0..3 {
          more = ex2.run_reply(&mut wire2).await.unwrap();
          if crate::state::with_state(|s| s.refusals.get(AHEAD_BROUGHT).copied().unwrap_or(0))
            .unwrap_or(0)
            > 0
          {
            break;
          }
        }
        // Restore budget so `depth > 0`, advance mid-fetch turns (not yet EOF) and observe
        // `LET_GO_BEHIND` firing BEFORE EOF!
        let _ = crate::state::with_state(|s| {
          s.store
            .budget
            .release(slates_mem::budget::Reservation { bytes: tight_hold });
        });
        let mut mid_fetch_released = false;
        while more {
          more = ex2.run_reply(&mut wire2).await.unwrap();
          if more {
            let now_lg =
              crate::state::with_state(|s| s.refusals.get(LET_GO_BEHIND).copied().unwrap_or(0))
                .unwrap();
            if now_lg > let_go_before {
              mid_fetch_released = true;
            }
          }
          slates_rt::futures::yield_now().await;
        }
        let stats = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (c(DIRECT_PACK_BYPASS_WINDOWS), c(PREFETCH_OVERLAP_HITS))
        })
        .unwrap();
        let _ = tx.send((win0_resident, wire, wire2, stats, mid_fetch_released));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (win0_resident, wire, wire2, (dp_bypass, overlap), mid_fetch_released) =
      rx.recv().expect("mixed test finished");
    daemon.stop();
    assert!(win0_resident, "window 0 must be resident for mixed test");
    assert_eq!(
      extract_v2_pack(&wire),
      expected_pack,
      "mixed resident+Away pack byte-exact"
    );
    assert_eq!(
      extract_v2_pack(&wire2),
      expected_pack,
      "transient depth=0 -> depth>0 pack byte-exact"
    );
    assert!(
      dp_bypass >= u64::try_from(win_ids.len() - 1).unwrap(),
      "all Away windows bypassed ContentStore: {dp_bypass}"
    );
    assert!(overlap > 0, "mixed resident+Away still overlaps prefetch");
    assert!(
      mid_fetch_released,
      "transient depth==0 resident pins must be released mid-fetch once depth>0 resumes"
    );
  }

  /// W12-D R3 P3 #1 (red-first): when `ShardBudget::admittable()` is in
  /// `[per_slot, per_slot + layout_bytes)`, `shard_prefetch_params` yields `depth == 1`, then
  /// `ensure_layout` charges `layout_bytes` leaving `< per_slot` so `enqueue_direct_windows`
  /// cannot enqueue `cursor_idx`. `prepare_direct_pack_turn` must immediately fall back to
  /// `prepare_direct_pack_depth_zero` (releasing `layout` and bringing back `cursor_idx` via
  /// `read_ahead`) instead of leaving `cursor_idx` starved `Away`.
  #[test]
  fn r3_p3_1_ensure_layout_budget_edge_falls_back_to_depth_zero_without_starving_cursor() {
    let (_dir, daemon, repo_id, _commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-r3-p3-1", 24, 100_000);
    let win0 = win_ids[0];
    let pack_len = u64::try_from(expected_pack.len()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let task = slates_rt::futures::spawn(async move {
        // Construct a fresh DirectPack `Streamed` at offset 0 and tighten `admittable` to EXACTLY
        // `per_slot` so `depth == 1` yet `ensure_layout` drops room below `per_slot`!
        let mut streamed = ShardStores
          .lend_objects(repo_id, |served, packs| {
            let empty = slates_git::positions::Positions::new();
            let plan = PackPlan {
              runs: &[],
              objects: &empty,
              held: None,
              filter: None,
              thin: false,
              ofs_delta: true,
              shallow_snapshot: false,
              direct_pack: Some((pack_root, pack_len)),
              whole_repo_filtered: false,
            };
            let mut admission = Admission::new(u64::MAX);
            packs.begin(served, &plan, &mut admission).expect("begin")
          })
          .expect("streamed");
        let drain_hold = crate::state::with_state(|s| {
          let wb = s.vcs_stores.content().unwrap().window();
          let win_u64 = to_u64(wb);
          let per_slot = win_u64.saturating_add(read_through::piece_pipeline_bytes(win_u64, wb));
          let avail = s.store.admittable();
          let take = avail.saturating_sub(per_slot);
          assert!(s.store.grow(take).is_ok());
          take
        })
        .unwrap();
        let _ = crate::state::with_state(|s| crate::vcs_store::let_go_read(s, &win0));
        let ahead_before =
          crate::state::with_state(|s| s.refusals.get(AHEAD_BROUGHT).copied().unwrap_or(0))
            .unwrap();
        let mut resident = crate::vcs_http::git::upload::Resident::new();
        let mut prefetch = PackPrefetch::default();
        let cursor = streamed.direct_pack_cursor().expect("direct pack cursor");
        prepare_direct_pack_turn(&mut streamed, &mut resident, &mut prefetch, cursor).await;
        let win0_resident =
          crate::state::with_state(|s| !s.vcs_stores.content().unwrap().is_away(&win0)).unwrap();
        let ahead_after =
          crate::state::with_state(|s| s.refusals.get(AHEAD_BROUGHT).copied().unwrap_or(0))
            .unwrap();
        let layout_held = prefetch.layout.is_some();
        let prefetch_charged = prefetch.charged_bytes;
        let has_direct = streamed.has_direct_window(0);
        drop(prefetch);
        let _ = crate::state::with_state(|s| {
          let_go_behind(s, &mut resident, None);
          s.store
            .budget
            .release(slates_mem::budget::Reservation { bytes: drain_hold });
        });
        let _ = tx.send((
          win0_resident,
          has_direct,
          ahead_after.saturating_sub(ahead_before),
          layout_held,
          prefetch_charged,
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (win0_resident, has_direct, ahead_delta, layout_held, prefetch_charged) =
      rx.recv().expect("p3 #1 finished");
    daemon.stop();
    assert!(
      win0_resident || has_direct,
      "cursor_idx 0 must be satisfied immediately on [per_slot, per_slot + layout_bytes) edge"
    );
    assert!(
      ahead_delta > 0,
      "depth==0 fallback must run read_ahead (AHEAD_BROUGHT delta > 0), got {ahead_delta}"
    );
    assert!(
      !layout_held && prefetch_charged == 0,
      "depth==0 fallback must release layout and prefetch budget: layout={layout_held}, charged={prefetch_charged}"
    );
  }

  /// W12-D R3 P3 #2 (red-first): Path B `prepare_path_b_turn` / `await_path_b_batch` must prune
  /// unused speculative `prefetch.slots` BEFORE launching `PathBSource::Fallback` (and when
  /// `depth == 0`) so speculative prefetch buffers never cause self-inflicted `OverBudget` /
  /// `RESIDENT_REFUSED` on fallback `bring_back_window_within`.
  #[test]
  fn r3_p3_2_path_b_releases_unused_speculative_slots_before_fallback() {
    let (_dir, daemon, repo_id, _commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-r3-p3-2", 24, 100_000);
    assert!(win_ids.len() >= 4);
    let win0 = win_ids[0];
    let pack_len = u64::try_from(expected_pack.len()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let task = slates_rt::futures::spawn(async move {
        let window_bytes =
          crate::state::with_state(|s| s.vcs_stores.content().unwrap().window()).unwrap();
        let win_u64 = to_u64(window_bytes);
        let mut prefetch = PackPrefetch::default();
        // Enqueue speculative Path B slots for Windows 2 & 3 and wait for them to become Ready
        // (holding 2 * window_bytes of ShardBudget).
        for idx in [2_u64, 3_u64] {
          let spec = crate::state::with_state(|s| {
            read_through::away_window_spec(
              s,
              slates_git::store::packed::Waited {
                pack: pack_root,
                len: pack_len,
                offset: idx.saturating_mul(win_u64),
              },
            )
            .ok()
            .flatten()
          })
          .flatten()
          .expect("away spec");
          assert!(prefetch.enqueue_spec(spec, true));
        }
        // Wait for speculative slots 2 & 3 to finish to Ready (~512 KiB held in prefetch).
        prefetch.wait_in_flight_for_test().await;
        assert_eq!(prefetch.slots.len(), 2);
        // Drain remaining ShardBudget to 0 so `bring_back_window_within` for Window 0 can ONLY
        // fit in ContentStore if Path B prunes unused speculative slots 2 & 3 BEFORE fallback!
        let drain_hold = crate::state::with_state(|s| {
          let avail = s.store.admittable();
          assert!(avail > 0);
          assert!(s.store.grow(avail).is_ok());
          avail
        })
        .unwrap();
        let refused_before =
          crate::state::with_state(|s| s.refusals.get(RESIDENT_REFUSED).copied().unwrap_or(0))
            .unwrap();
        let ahead_before =
          crate::state::with_state(|s| s.refusals.get(AHEAD_BROUGHT).copied().unwrap_or(0))
            .unwrap();
        let mut resident = crate::vcs_http::git::upload::Resident::new();
        let reads = crate::vcs_http::git::upload::PackReads {
          next: Some(slates_git::store::packed::Waited {
            pack: pack_root,
            len: pack_len,
            offset: 0,
          }),
          stopped: None,
        };
        prepare_path_b_turn(reads, &mut resident, &mut prefetch).await;
        let win0_resident =
          crate::state::with_state(|s| !s.vcs_stores.content().unwrap().is_away(&win0)).unwrap();
        let refused_delta = crate::state::with_state(|s| {
          s.refusals
            .get(RESIDENT_REFUSED)
            .copied()
            .unwrap_or(0)
            .saturating_sub(refused_before)
        })
        .unwrap();
        let ahead_delta = crate::state::with_state(|s| {
          s.refusals
            .get(AHEAD_BROUGHT)
            .copied()
            .unwrap_or(0)
            .saturating_sub(ahead_before)
        })
        .unwrap();
        let slots_left = prefetch.slots.len();
        let charged_left = prefetch.charged_bytes;
        drop(prefetch);
        let _ = crate::state::with_state(|s| {
          let_go_behind(s, &mut resident, None);
          s.store
            .budget
            .release(slates_mem::budget::Reservation { bytes: drain_hold });
        });
        let _ = tx.send((
          win0_resident,
          refused_delta,
          ahead_delta,
          slots_left,
          charged_left,
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (win0_resident, refused_delta, ahead_delta, slots_left, charged_left) =
      rx.recv().expect("p3 #2 finished");
    daemon.stop();
    assert_eq!(
      slots_left, 0,
      "unused speculative slots must be pruned before Path B fallback"
    );
    assert_eq!(
      charged_left, 0,
      "unused speculative budget must be released before Path B fallback"
    );
    assert_eq!(
      refused_delta, 0,
      "Path B fallback must not fail with self-inflicted OverBudget/RESIDENT_REFUSED"
    );
    assert!(
      win0_resident && ahead_delta > 0,
      "Path B fallback must bring back Window 0 cleanly: resident={win0_resident}, ahead={ahead_delta}"
    );
  }

  fn shard_link_learned() -> u64 {
    crate::state::with_state(|s| s.refusals.get(LINK_LEARNED).copied().unwrap_or(0)).unwrap_or(0)
  }

  /// Event-driven cross-shard FIFO barrier reading `(LINK_LEARNED, git_link.exchange)` on
  /// `owner_shard` strictly after all prior `paced_remote` `Control::Spawn` tasks have executed
  /// (bounded by `OBSERVE_BUDGET_NS`, zero fixed yields or sleeps).
  async fn observe_owner_link(owner_shard: u16) -> (u64, Option<Exchange>) {
    let (tx, mut rx) = slates_rt::sync::channel::<(u64, Option<Exchange>)>(1).unwrap();
    let task = slates_rt::task::SpawnRequest::new(
      Box::pin(async move {
        let snapshot = crate::state::with_state(|s| {
          let learned = s.refusals.get(LINK_LEARNED).copied().unwrap_or(0);
          let exchange = s.vcs_stores.git_link.exchange(s.config.git_rates);
          (learned, exchange)
        })
        .expect("owner shard state lent");
        let _ = tx.send(snapshot).await;
      }),
      None,
    );
    slates_rt::registry::send_control(
      owner_shard,
      slates_rt::control::Control::Spawn(Box::new(task)),
    )
    .expect("barrier control spawn delivered to owner_shard");
    match slates_rt::futures::within(crate::daemon::OBSERVE_BUDGET_NS, rx.recv()).await {
      Ok(Some(Ok(snapshot))) => snapshot,
      other => panic!("observe_owner_link barrier failed: {other:?}"),
    }
  }

  /// Builds a small deterministic raw packfile and matching `receive-pack` push request.
  pub(crate) fn build_seeded_pack_push(
    blob_count: usize,
    blob_size: usize,
  ) -> (ObjectId, Vec<u8>, Vec<u8>) {
    let mut blobs = Vec::with_capacity(blob_count);
    for idx in 0..blob_count {
      let mut bytes = Vec::with_capacity(blob_size);
      let mut s = 0x9e37_79b9_7f4a_7c15_u64.wrapping_add(u64::try_from(idx).unwrap() * 0x10001);
      for _ in 0..blob_size {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        bytes.push((s & 0xFF) as u8);
      }
      let id = slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &bytes).unwrap();
      blobs.push((format!("f{idx:03}.bin"), id, bytes));
    }
    let mut entries: Vec<(Vec<u8>, ObjectId)> = blobs
      .iter()
      .map(|(n, id, _)| (n.as_bytes().to_vec(), *id))
      .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut tree_bytes = Vec::new();
    for (name_b, id) in &entries {
      tree_bytes.extend_from_slice(b"100644 ");
      tree_bytes.extend_from_slice(name_b);
      tree_bytes.push(0);
      tree_bytes.extend_from_slice(id.as_bytes());
    }
    let tree_id =
      slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Tree, &tree_bytes).unwrap();
    let commit_bytes = format!(
      "tree {tree_id}\nauthor A <a@b> 1700000000 +0000\ncommitter A <a@b> 1700000000 +0000\n\nw12d\n"
    )
    .into_bytes();
    let commit_id =
      slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Commit, &commit_bytes).unwrap();
    let mut pack_objs: Vec<(Kind, &[u8])> = Vec::with_capacity(blob_count + 2);
    pack_objs.push((Kind::Commit, &commit_bytes));
    pack_objs.push((Kind::Tree, &tree_bytes));
    for (_, _, b) in &blobs {
      pack_objs.push((Kind::Blob, b.as_slice()));
    }
    let pack = build_raw_pack(&pack_objs);
    let mut cmd_req = Vec::new();
    let zero = "0".repeat(40);
    let line = format!("{zero} {commit_id} refs/heads/main\0report-status ofs-delta\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut cmd_req).unwrap();
    pktline::write(Packet::Flush, &mut cmd_req).unwrap();
    cmd_req.extend_from_slice(&pack);
    (commit_id, pack, cmd_req)
  }

  /// Builds a follow-up child commit on top of `parent` for incremental-fetch (`have <parent>`)
  /// tests and returns `(child_commit_id, receive_pack_request_bytes)`.
  pub(crate) fn build_child_commit_push(parent: ObjectId, blob: &[u8]) -> (ObjectId, Vec<u8>) {
    let blob_id = slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, blob).unwrap();
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 child.txt\0");
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id = slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nparent {parent}\nauthor A <a@b> 1700000001 +0000\n\
       committer A <a@b> 1700000001 +0000\n\nchild\n"
    )
    .into_bytes();
    let child_id =
      slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
    let pack = build_raw_pack(&[
      (Kind::Commit, &commit),
      (Kind::Tree, &tree),
      (Kind::Blob, blob),
    ]);
    let mut cmd_req = Vec::new();
    let line = format!("{parent} {child_id} refs/heads/main\0report-status ofs-delta\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut cmd_req).unwrap();
    pktline::write(Packet::Flush, &mut cmd_req).unwrap();
    cmd_req.extend_from_slice(&pack);
    (child_id, cmd_req)
  }

  /// Starts a real 2-shard store-backed daemon with `vcs_http` (`EdgeCache`) enabled on
  /// `127.0.0.1:0` and seeds a repository owned by partition 0 (`CALLER_PART = 1` is non-owner).
  fn setup_two_shard_http_daemon() -> (
    crate::test_store::StoredDaemon,
    RepositoryId,
    ObjectId,
    Vec<u8>,
  ) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let profile = crate::daemon::test_profile();
    let instance = format!(
      "w12d-2shard-link-{}-{}",
      std::process::id(),
      NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(2));
    config.vcs_http = Some(crate::config::VcsHttpConfig {
      address: slates_rt::tcp::SocketAddrV4::new(slates_rt::tcp::Ipv4Addr::LOCALHOST, 0),
      identity: None,
    });
    let daemon = crate::test_store::StoredDaemon::start(
      "w12d-2shard-link",
      &profile,
      config,
      crate::daemon::SegmentSource::Create { name: instance },
    )
    .expect("2-shard StoredDaemon starts");
    daemon.bootstrap(true).expect("2-shard daemon bootstraps");
    let port = daemon.vcs_http_port().expect("vcs_http edge started");
    let shards: Vec<u16> = daemon.shards().iter().map(|s| s.0).collect();
    crate::test_patience::serving_at(port, &shards);
    let repo_name = (0u32..)
      .map(|serial| format!("w12d-r4-link-{serial}.git"))
      .find(|name| crate::verbs::owner_of_name(name, 2) == 0)
      .expect("name hashes to partition 0");
    let owner = crate::git_push::tests::owner();
    crate::test_store::create_on(
      &daemon,
      0,
      &owner,
      (
        &repo_name,
        slates_ipc::protocol::VcsTool::Git,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "main",
      ),
    );
    let repo_id = crate::daemon::observe_at(&daemon, 0, move |state| {
      state
        .db
        .partition()
        .repositories()
        .repository_named(&repo_name)
        .expect("created repo")
        .id
    });
    let (commit_id, pack, cmd_req) = build_seeded_pack_push(6, 4_096);
    let _received = crate::git_push::tests::pushed_on(&daemon, repo_id, &cmd_req);
    (daemon, repo_id, commit_id, pack)
  }

  fn feed_sent_batch(
    ex: &mut crate::vcs_http::git::upload::Upload<ShardStores>,
    writes: &[(usize, Sent)],
  ) {
    use crate::vcs_http::Exchange as HttpExchange;
    for &(count, sent) in writes {
      for _ in 0..count {
        HttpExchange::sent(ex, sent);
      }
    }
  }

  /// Drives one remote upload exchange through body + reply and feeds two write phases, observing
  /// `owner_shard` after phase 1 (before phase 2) and after dropping the exchange (post-flush).
  async fn run_remote_phased_writes(
    services: &mut UploadServices<ShardStores>,
    owner_shard: u16,
    start: &Start<'_>,
    req: &[u8],
    phase1: &[(usize, Sent)],
    phase2: &[(usize, Sent)],
  ) -> (Vec<u8>, u64, (u64, Option<Exchange>)) {
    let mut ex = services.start_remote(owner_shard, start).unwrap();
    ex.run_body_bytes(req).await.unwrap();
    ex.run_body_end().await.unwrap();
    let mut wire = Vec::new();
    while ex.run_reply(&mut wire).await.unwrap() {}
    feed_sent_batch(&mut ex, phase1);
    let (after_phase1, _) = observe_owner_link(owner_shard).await;
    feed_sent_batch(&mut ex, phase2);
    drop(ex);
    let after_drop = observe_owner_link(owner_shard).await;
    (wire, after_phase1, after_drop)
  }

  fn v2_cmd_req(cmd: &[u8]) -> Vec<u8> {
    let mut req = Vec::new();
    pktline::write(Packet::Data(cmd), &mut req).unwrap();
    pktline::write(Packet::Delim, &mut req).unwrap();
    pktline::write(Packet::Flush, &mut req).unwrap();
    req
  }

  struct RemoteLinkSummary {
    caller_shard: u16,
    owner_shard: u16,
    caller_local_learned: u64,
    after_meta: u64,
    hits_before: u64,
    hits_after_remote: u64,
    hits_after_pack_1: u64,
    hits_after_pack_2: u64,
    after_remote_unblocked: u64,
    after_remote: u64,
    exchange_after_remote: Option<Exchange>,
    after_pack_unblocked: u64,
    after_pack_waited: u64,
    after_pack_fast_loopback: u64,
    rem_pack: Vec<u8>,
    pack_1: Vec<u8>,
    pack_2: Vec<u8>,
  }

  /// Executes the full non-owner shard verification sequence on `CALLER_PART = 1` targeting
  /// `owner_shard` (`OWNER_PART = 0`).
  async fn run_caller_shard_remote_link_checks(
    owner_shard: u16,
    caller_shard: u16,
    record: slates_db::catalog::RepositoryRecord,
    commit_id: ObjectId,
  ) -> RemoteLinkSummary {
    let req = v2_fetch_req(commit_id, true);
    let ls_refs_req = v2_cmd_req(b"command=ls-refs\n");
    let obj_info_req = v2_cmd_req(b"command=object-info\n");
    let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
    let owner = crate::git_push::tests::owner();
    let start_post = Start {
      repository: &record,
      principal: &owner,
      service: Service::UploadPack,
      version: Version::V2,
      advertise: false,
      allow_fixed_reply: true,
    };
    let waited_fast = Sent {
      bytes: 64 << 10,
      ns: 65_000,
      waited: true,
    };
    let unblocked_fast = Sent {
      bytes: 64 << 10,
      ns: 2_000,
      waited: false,
    };
    let big_waited = Sent {
      bytes: 2 << 20,
      ns: 500_000_000,
      waited: true,
    };
    // Metadata verbs (`ls-refs` cached + `object-info` remote) must teach 0 bytes.
    let _ = run_remote_phased_writes(
      &mut services,
      owner_shard,
      &start_post,
      &ls_refs_req,
      &[],
      &[(1, big_waited)],
    )
    .await;
    let (_, _, (after_meta, _)) = run_remote_phased_writes(
      &mut services,
      owner_shard,
      &start_post,
      &obj_info_req,
      &[],
      &[(1, big_waited)],
    )
    .await;
    // Pass 1 (`CachedReply::Remote` miss): WAN safety (<= 4 MiB unblocked -> 0) then waited teaches.
    let hits_before = crate::vcs_http::git::cache::git_pack_cache_hits();
    let (rem_wire, after_remote_unblocked, (after_remote, exchange_after_remote)) =
      run_remote_phased_writes(
        &mut services,
        owner_shard,
        &start_post,
        &req,
        &[(32, unblocked_fast)],
        &[(32, waited_fast)],
      )
      .await;
    let hits_after_remote = crate::vcs_http::git::cache::git_pack_cache_hits();
    // Pass 2a (`CachedReply::Pack` hit): WAN safety (<= 4 MiB unblocked -> 0) then waited teaches.
    let (pack_wire_1, after_pack_unblocked, (after_pack_waited, _)) = run_remote_phased_writes(
      &mut services,
      owner_shard,
      &start_post,
      &req,
      &[(32, unblocked_fast)],
      &[(32, waited_fast)],
    )
    .await;
    let hits_after_pack_1 = crate::vcs_http::git::cache::git_pack_cache_hits();
    // Pass 2b (`CachedReply::Pack` hit): unblocked > SO_SNDBUF_CEILING (6 MiB -> 2 MiB excess).
    let (pack_wire_2, _, (after_pack_fast_loopback, _)) = run_remote_phased_writes(
      &mut services,
      owner_shard,
      &start_post,
      &req,
      &[],
      &[(96, unblocked_fast)],
    )
    .await;
    let hits_after_pack_2 = crate::vcs_http::git::cache::git_pack_cache_hits();
    RemoteLinkSummary {
      caller_shard,
      owner_shard,
      caller_local_learned: shard_link_learned(),
      after_meta,
      hits_before,
      hits_after_remote,
      hits_after_pack_1,
      hits_after_pack_2,
      after_remote_unblocked,
      after_remote,
      exchange_after_remote,
      after_pack_unblocked,
      after_pack_waited,
      after_pack_fast_loopback,
      rem_pack: extract_v2_pack(&rem_wire),
      pack_1: extract_v2_pack(&pack_wire_1),
      pack_2: extract_v2_pack(&pack_wire_2),
    }
  }

  fn assert_remote_link_pass1_and_meta(s: &RemoteLinkSummary, expected_pack: &[u8]) {
    assert_ne!(s.caller_shard, s.owner_shard);
    assert_eq!(
      s.caller_local_learned, 0,
      "non-owner shard must forward link learning to owner_shard, not learn locally"
    );
    assert_eq!(s.rem_pack.as_slice(), expected_pack);
    assert_eq!(s.after_meta, 0, "ls-refs and object-info teach 0 bytes");
    assert_eq!(
      s.hits_after_remote, s.hits_before,
      "Pass 1 must miss EdgeCache and run CachedReply::Remote"
    );
    assert_eq!(
      s.after_remote_unblocked, 0,
      "CachedReply::Remote unblocked <= 4 MiB teaches 0 bytes (WAN safety)"
    );
    assert!(
      s.after_remote >= (2 << 20),
      "CachedReply::Remote waited fetch taught {} bytes",
      s.after_remote
    );
    let exch = s
      .exchange_after_remote
      .expect("owner_shard LinkPrice warmed past LINK_LEARNED_FROM");
    assert_eq!(
      trained_blob_levels().level(
        Kind::Blob,
        Exchange {
          ns: exch.ns,
          bytes: exch.bytes,
          rates: TEST_RATES,
        }
      ),
      Some(0)
    );
  }

  fn assert_remote_link_pack_hits(s: &RemoteLinkSummary, expected_pack: &[u8]) {
    assert_eq!(
      (s.pack_1.as_slice(), s.pack_2.as_slice()),
      (expected_pack, expected_pack)
    );
    assert!(
      s.hits_after_pack_1 > s.hits_after_remote,
      "Pass 2a must hit EdgeCache CachedReply::Pack ({} vs {})",
      s.hits_after_pack_1,
      s.hits_after_remote
    );
    assert_eq!(
      s.after_pack_unblocked, s.after_remote,
      "CachedReply::Pack unblocked <= 4 MiB teaches 0 bytes (WAN safety)"
    );
    assert!(
      s.after_pack_waited >= s.after_remote.saturating_add(2 << 20),
      "CachedReply::Pack waited taught {}",
      s.after_pack_waited.saturating_sub(s.after_remote)
    );
    assert!(
      s.hits_after_pack_2 > s.hits_after_pack_1,
      "Pass 2b must hit EdgeCache CachedReply::Pack ({} vs {})",
      s.hits_after_pack_2,
      s.hits_after_pack_1
    );
    assert!(
      s.after_pack_fast_loopback >= s.after_pack_waited.saturating_add(2 << 20),
      "CachedReply::Pack unblocked > 4 MiB fast loopback taught {}",
      s.after_pack_fast_loopback
        .saturating_sub(s.after_pack_waited)
    );
  }

  /// W12-D R4 P2 Blocker #2 + P3 #2: on a real 2-shard store-backed daemon with `vcs_http`
  /// (`EdgeCache`) active, non-owner `start_remote` (`CachedReply::Remote`) and real `EdgeCache`
  /// pack hits (`CachedReply::Pack`) propagate link-price observations across shards via
  /// `Control::Spawn` to `owner_shard`'s `git_link` (preserving A-859 WAN safety, ignoring
  /// `ls-refs` / `object-info`, and teaching on BOTH `waited: true` and unblocked
  /// `> SO_SNDBUF_CEILING` fast loopback).
  #[test]
  fn remote_and_cached_pack_uploads_teach_owner_link_price_wan_safely() {
    let (daemon, repo_id, commit_id, expected_pack) = setup_two_shard_http_daemon();
    let (owner_shard, record) = crate::daemon::observe_at(&daemon, 0, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .expect("repo record on owner partition");
      (state.shard, record)
    });
    // Publish `RefSnapshot` from a task on `owner_shard` (outside `observe_at`'s `&mut ShardState`
    // borrow so `with_state` lends cleanly) and assert `EdgeCache` accepted it non-vacuously.
    let published = crate::test_store::run_on_first(
      &daemon,
      move || async move { ShardStores.publish_ref_snapshot(repo_id).is_some() },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    assert!(
      published,
      "EdgeCache must be active so publish_ref_snapshot succeeds"
    );
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_at(&daemon, 1, move |state| {
      let caller_shard = state.shard;
      assert_ne!(
        caller_shard, owner_shard,
        "test must run start_remote from a distinct non-owner shard"
      );
      let task = slates_rt::futures::spawn(async move {
        let summary =
          run_caller_shard_remote_link_checks(owner_shard, caller_shard, record, commit_id).await;
        let _ = tx.send(summary);
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let summary = rx.recv().expect("2-shard remote link test finished");
    daemon.stop();
    assert_remote_link_pass1_and_meta(&summary, &expected_pack);
    assert_remote_link_pack_hits(&summary, &expected_pack);
  }

  /// Counts empty band-1 keepalive packets (`0005\x01`) inside a v2 `packfile` response.
  fn count_v2_keepalives(wire: &[u8]) -> usize {
    let marker = b"000dpackfile\n";
    let Some(pos) = wire.windows(marker.len()).position(|w| w == marker) else {
      return 0;
    };
    let mut rest = &wire[pos + marker.len()..];
    let mut offset = 0_u64;
    let mut keepalives = 0usize;
    while !rest.is_empty() {
      let (packet, used) = pktline::read(rest, offset).expect("pkt").expect("some");
      rest = &rest[used..];
      offset = offset.saturating_add(u64::try_from(used).unwrap());
      match packet {
        Packet::Data(line) if line == [1] => keepalives += 1,
        Packet::Flush => break,
        _ => {}
      }
    }
    keepalives
  }

  /// Independent sequential Git side-band framing oracle built strictly via `slates_git::pktline::write`
  /// (never calling `encode_pktline_header` or any production `DirectPack` helper).
  fn independent_pktline_frame(
    raw: &[u8],
    band_packet_cap: Option<core::num::NonZeroUsize>,
  ) -> Vec<u8> {
    let Some(cap) = band_packet_cap else {
      return raw.to_vec();
    };
    let mut out = Vec::new();
    let band_byte = slates_git::sideband::Band::Data.byte();
    for chunk in raw.chunks(cap.get()) {
      let mut payload = Vec::with_capacity(1 + chunk.len());
      payload.push(band_byte);
      payload.extend_from_slice(chunk);
      pktline::write(Packet::Data(&payload), &mut out).expect("pktline::write");
    }
    pktline::write(Packet::Flush, &mut out).expect("pktline::write flush");
    out
  }

  /// Independent round-trip verifier demuxing `wire` through `slates_git::pktline::read` and
  /// `slates_git::sideband::demux`, asserting every packet carries `Band::Data`, stays within
  /// `band_packet_cap`, ends cleanly at `Packet::Flush`, and recovers `expected_raw` verbatim.
  fn verify_roundtrip_sideband_demux(
    wire: &[u8],
    expected_raw: &[u8],
    band_packet_cap: Option<core::num::NonZeroUsize>,
  ) {
    let Some(cap) = band_packet_cap else {
      assert_eq!(wire, expected_raw, "raw framing byte identity");
      return;
    };
    let mut rest = wire;
    let mut offset = 0_u64;
    let mut recovered = Vec::with_capacity(expected_raw.len());
    let mut saw_flush = false;
    while !rest.is_empty() {
      let (packet, used) = pktline::read(rest, offset)
        .expect("valid pktline")
        .expect("complete pktline");
      rest = &rest[used..];
      offset = offset.saturating_add(u64::try_from(used).unwrap());
      match packet {
        Packet::Data(data) => {
          let (band, payload) = slates_git::sideband::demux(data).expect("valid sideband");
          assert_eq!(band, slates_git::sideband::Band::Data);
          assert!(
            payload.len() <= cap.get(),
            "packet payload {} exceeded cap {}",
            payload.len(),
            cap.get()
          );
          recovered.extend_from_slice(payload);
        }
        Packet::Flush => {
          saw_flush = true;
          break;
        }
        other => panic!("unexpected pkt-line in pack stream: {other:?}"),
      }
    }
    assert!(saw_flush && rest.is_empty(), "stream must end at flush");
    assert_eq!(recovered, expected_raw, "round-trip demuxed pack mismatch");
  }

  /// Exercises both `append_framed_slice` and in-place `frame_extent_in_place` across unaligned
  /// bucket splits of `raw` and asserts exact bit-for-bit identity against `expected` plus
  /// round-trip `pktline::read` / `sideband::demux` recovery.
  fn assert_split_framing_parity(
    raw: &[u8],
    expected: &[u8],
    cap: Option<core::num::NonZeroUsize>,
    step: usize,
  ) {
    let len = raw.len();
    let len_u64 = u64::try_from(len).unwrap();
    let mut combined_append = Vec::new();
    let mut combined_inplace = Vec::new();
    let mut pos = 0usize;
    let mut bucket_no = 0usize;
    while pos < len || (len == 0 && bucket_no == 0) {
      let extra = (bucket_no * 7) % 19;
      let end = pos.saturating_add(step + extra).min(len);
      let start_u64 = u64::try_from(pos).unwrap();
      let end_u64 = u64::try_from(end).unwrap();
      let predicted =
        framed_range_wire_len((start_u64, end_u64, len_u64), cap).expect("valid wire len");

      let mut append_buf = Vec::with_capacity(predicted);
      append_framed_slice(&mut append_buf, &raw[pos..end], start_u64, len_u64, cap)
        .expect("append_framed_slice");
      assert_eq!(append_buf.len(), predicted);
      combined_append.extend_from_slice(&append_buf);

      // In-place forward framing inside one exact-sized buffer (right-aligned by `header_slack`).
      let slack = extent_header_slack((start_u64, end_u64), cap).expect("header_slack");
      let mut inplace_buf = vec![0xA5_u8; predicted];
      inplace_buf[slack..slack + (end - pos)].copy_from_slice(&raw[pos..end]);
      let wrote = frame_extent_in_place(&mut inplace_buf, 0, (start_u64, end - pos, len_u64), cap)
        .expect("frame_extent_in_place");
      assert_eq!(wrote, predicted);
      combined_inplace.extend_from_slice(&inplace_buf);

      pos = end;
      bucket_no += 1;
      if len == 0 {
        break;
      }
    }
    assert_eq!(
      combined_append, expected,
      "append mismatch cap={cap:?} len={len} step={step}"
    );
    assert_eq!(
      combined_inplace, expected,
      "in-place mismatch cap={cap:?} len={len} step={step}"
    );
    verify_roundtrip_sideband_demux(&combined_inplace, raw, cap);
  }

  /// Runs the framing oracle across all `lengths` and `split_steps` for one `band_packet_cap`.
  fn assert_framing_oracle_for_cap(
    master: &[u8],
    cap: Option<core::num::NonZeroUsize>,
    lengths: &[usize],
    split_steps: &[usize],
  ) {
    for &len in lengths {
      let raw = &master[..len];
      let expected = independent_pktline_frame(raw, cap);
      let len_u64 = u64::try_from(len).unwrap();
      assert_eq!(
        framed_range_wire_len((0, len_u64, len_u64), cap),
        Some(expected.len()),
        "whole length mismatch cap={cap:?} len={len}"
      );
      for &step in split_steps {
        if len > 100_000 && step < 997 {
          continue;
        }
        assert_split_framing_parity(raw, &expected, cap, step);
      }
    }
  }

  /// W13.2-A1 (a): Do frame deterministic pack payloads across `Band(65515)`, `Band(995)`, tight
  /// `Band(50)`, and `Raw` at boundary lengths (`0, 1, 49, 50, 51, 994, 995, 996, 65514, 65515,
  /// 65516, 2 MiB + 37`) split across arbitrary unaligned bucket boundaries through BOTH
  /// `append_framed_slice` and in-place `frame_extent_in_place`. Expect: exact match against
  /// independent `slates_git::pktline::write` framing AND clean `pktline::read` +
  /// `sideband::demux` round-trip recovery.
  #[test]
  fn w13_2_a1_framed_range_oracle_matches_sequential_sideband_across_arbitrary_splits() {
    use core::num::NonZeroUsize;
    let caps = [
      None,
      NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA),
      NonZeroUsize::new(995),
      NonZeroUsize::new(50),
    ];
    let lengths: [usize; 12] = [
      0,
      1,
      49,
      50,
      51,
      994,
      995,
      996,
      65_514,
      65_515,
      65_516,
      (2 << 20) + 37,
    ];
    let split_steps: [usize; 5] = [1, 13, 997, 32_771, 196_608];
    let max_len = *lengths.iter().max().unwrap();
    let mut master = Vec::with_capacity(max_len);
    for idx in 0..max_len {
      master.push(u8::try_from((idx.wrapping_mul(131) ^ (idx >> 5)) & 0xFF).unwrap_or(0));
    }
    for cap in caps {
      assert_framing_oracle_for_cap(&master, cap, &lengths, &split_steps);
    }
  }

  /// Reads shard-local counter `name` on the calling shard thread (immune to concurrent tests).
  fn shard_counter(name: &'static str) -> u64 {
    crate::state::with_state(|s| s.refusals.get(name).copied().unwrap_or(0)).unwrap()
  }

  /// Unreserved `Store` capacity (`admittable + retained`): invariant to pool extent claims and
  /// concurrent background `vcs_stores` retention charges (`git_derive::derive_behind`,
  /// `index_upkeep`) while still catching any 1-byte `ShardBudgetGuard`, `InFlightBatchGuard`, or
  /// request-charge leak.
  fn shard_unreserved_budget() -> u64 {
    crate::state::with_state(|s| {
      s.store
        .admittable()
        .saturating_add(s.store.budget.retained())
    })
    .unwrap()
  }

  /// Sums shard-local counter `name` across every shard of `daemon` (immune to concurrent tests).
  fn daemon_counter(daemon: &crate::daemon::Daemon, name: &'static str) -> u64 {
    (0..daemon.shards().len())
      .map(|partition| {
        crate::daemon::observe_at(daemon, partition, move |state| {
          state.refusals.get(name).copied().unwrap_or(0)
        })
      })
      .sum()
  }

  /// W13.2-A1 [P3]: Do call `frame_extent_in_place` with out-of-range raw span (`raw_end >
  /// pack_len`), oversized band cap (`> MAX_BAND_DATA`), and undersized `wire` buffer (both banded
  /// and raw). Expect: every malformed boundary input returns `Err(StoreError::BadRow)` without
  /// panicking.
  #[test]
  fn w13_2_a1_frame_extent_in_place_rejects_out_of_bounds_inputs() {
    use core::num::NonZeroUsize;
    use slates_store::store::StoreError;

    let valid_cap = NonZeroUsize::new(995);
    let mut wire = vec![0u8; 4096];
    assert!(
      matches!(
        frame_extent_in_place(&mut wire, 0, (100, 64, 150), valid_cap),
        Err(StoreError::BadRow)
      ),
      "raw_end > pack_len must return Err(BadRow)"
    );
    let huge_cap = NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA + 1);
    assert!(
      matches!(
        frame_extent_in_place(&mut wire, 0, (0, 64, 64), huge_cap),
        Err(StoreError::BadRow)
      ),
      "cap > MAX_BAND_DATA must return Err(BadRow)"
    );
    let mut short_wire = vec![0u8; 64];
    assert!(
      matches!(
        frame_extent_in_place(&mut short_wire, 0, (0, 64, 64), valid_cap),
        Err(StoreError::BadRow)
      ),
      "banded src_end > wire.len() must return Err(BadRow)"
    );
    assert!(
      matches!(
        frame_extent_in_place(&mut short_wire, 4, (0, 64, 64), None),
        Err(StoreError::BadRow)
      ),
      "raw out_pos + raw_len > wire.len() must return Err(BadRow)"
    );
  }

  /// W13.2-A1 (b): Do run `DirectPack` fetches with `keepalive_ns = 0` (triggering keepalive on
  /// every turn) across (1) local `DirectPackParallel`, (2) local fallback `Answer::write_within`
  /// (`depth == 0` / RAM-only), and (3) owner-side remote (`start_remote` ->
  /// `run_remote_upload_on_owner`), plus (4) an unfixed filtered fetch (`fixed_reply_len == None`).
  /// Expect: all fixed-length replies emit ZERO `0005\x01` keepalive packets and match exact
  /// `fixed_reply_len()`, while the unfixed reply still permits `0005\x01` keepalives when silent.
  #[test]
  fn w13_2_a1_keepalive_suppressed_on_fixed_len_local_and_remote_but_preserved_when_unfixed() {
    use crate::vcs_http::Exchange as HttpExchange;
    let (daemon, _, _, _) = setup_two_shard_http_daemon();
    let repo_name = (0u32..)
      .map(|serial| format!("w13-2-a1-keepalive-{serial}.git"))
      .find(|name| crate::verbs::owner_of_name(name, 2) == 0)
      .expect("name hashes to partition 0");
    let owner = crate::git_push::tests::owner();
    crate::test_store::create_on(
      &daemon,
      0,
      &owner,
      (
        &repo_name,
        slates_ipc::protocol::VcsTool::Git,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "main",
      ),
    );
    let repo_fb_name = (0u32..)
      .map(|serial| format!("w13-2-a1-keepalive-fb-{serial}.git"))
      .find(|name| crate::verbs::owner_of_name(name, 2) == 0)
      .expect("fb name hashes to partition 0");
    crate::test_store::create_on(
      &daemon,
      0,
      &owner,
      (
        &repo_fb_name,
        slates_ipc::protocol::VcsTool::Git,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "main",
      ),
    );
    let (owner_shard, repo_id, record, repo_fb_id, record_fb) =
      crate::daemon::observe_at(&daemon, 0, move |state| {
        let repos = state.db.partition().repositories();
        let record = repos.repository_named(&repo_name).cloned().expect("repo");
        let record_fb = repos
          .repository_named(&repo_fb_name)
          .cloned()
          .expect("repo_fb");
        (state.shard, record.id, record, record_fb.id, record_fb)
      });
    // Push a >1.2 MiB pack (> 2 live turns of ~524 KiB each) so `record_live_turn_output` runs
    // mid-pack (`Written::More`) with `keepalive_ns = 0` — making keepalive suppression 100%
    // non-vacuous!
    let (commit_id, expected_pack, cmd_req) = build_seeded_pack_push(16, 80_000);
    let _ = crate::git_push::tests::pushed_on(&daemon, repo_id, &cmd_req);
    let _ = crate::git_push::tests::pushed_on(&daemon, repo_fb_id, &cmd_req);
    let published = crate::test_store::run_on_first(
      &daemon,
      move || async move { ShardStores.publish_ref_snapshot(repo_id).is_some() },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    assert!(published, "RefSnapshot must publish for remote path");

    // (1) Local DirectPackParallel AND (2) local fallback `Answer::write_within` (tight depth == 0)
    // with `keepalive_ns = 0` on two distinct cold repos (both with `ofs-delta` so both hit
    // `DirectPack` and latch `fixed_reply_len() == Some(...)`).
    let req_par = v2_fetch_req(commit_id, true);
    let record_local = record.clone();
    let (local_par, local_fb, local_fb_turns, unfixed_fixed_len) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 0);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record_local,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let start_fb = Start {
          repository: &record_fb,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        // (1) Parallel DirectPack with keepalive_ns = 0.
        let mut ex1 = services.start(&start).unwrap();
        ex1.run_body_bytes(&req_par).await.unwrap();
        ex1.run_body_end().await.unwrap();
        let fixed1 = HttpExchange::fixed_reply_len(&ex1).expect("local parallel fixed_len");
        let mut wire1 = Vec::new();
        while ex1.run_reply(&mut wire1).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }

        // (2) Local fallback `Answer::write_within` by pinning ShardBudget so `depth == 0`
        // (bypassing `DirectPackParallel` so `record_live_turn_output` runs directly across
        // multiple turns!).
        let mut ex2 = services.start(&start_fb).unwrap();
        ex2.run_body_bytes(&req_par).await.unwrap();
        ex2.run_body_end().await.unwrap();
        let fixed2 = HttpExchange::fixed_reply_len(&ex2).expect("local fallback fixed_len");
        let tight_hold = crate::state::with_state(|s| {
          let wb = s.vcs_stores.content().unwrap().window();
          let avail = s.store.admittable();
          let keep = to_u64(wb);
          let take = avail.saturating_sub(keep);
          let _ = s.store.grow(take);
          take
        })
        .unwrap();
        let mut wire2 = Vec::new();
        let mut turns = 0usize;
        while ex2.run_reply(&mut wire2).await.unwrap() {
          turns += 1;
          slates_rt::futures::yield_now().await;
        }
        turns += 1;
        let _ = crate::state::with_state(|s| {
          s.store
            .budget
            .release(slates_mem::budget::Reservation { bytes: tight_hold });
        });

        // (4) Non-fixed filtered fetch (`filter blob:none`) has `fixed_reply_len() == None`.
        let mut filt_req = Vec::new();
        pktline::write(Packet::Data(b"command=fetch\n"), &mut filt_req).unwrap();
        pktline::write(Packet::Delim, &mut filt_req).unwrap();
        pktline::write(
          Packet::Data(format!("want {commit_id}\n").as_bytes()),
          &mut filt_req,
        )
        .unwrap();
        pktline::write(Packet::Data(b"filter blob:none\n"), &mut filt_req).unwrap();
        pktline::write(Packet::Data(b"done\n"), &mut filt_req).unwrap();
        pktline::write(Packet::Flush, &mut filt_req).unwrap();
        let mut ex3 = services.start(&start).unwrap();
        ex3.run_body_bytes(&filt_req).await.unwrap();
        ex3.run_body_end().await.unwrap();
        let unfixed = HttpExchange::fixed_reply_len(&ex3);
        let mut wire3 = Vec::new();
        while ex3.run_reply(&mut wire3).await.unwrap() {}
        ((fixed1, wire1), (fixed2, wire2), turns, unfixed)
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );

    // (3) Owner-side remote path on non-owner shard 1 with `keepalive_ns = 0` using `want-ref`
    // (or `sideband-all`? Here `include-tag` creates a distinct cold `PackCacheKey` on the same
    // repo while keeping `DirectPack` eligible!).
    let mut req_rem = Vec::new();
    pktline::write(Packet::Data(b"command=fetch\n"), &mut req_rem).unwrap();
    pktline::write(Packet::Delim, &mut req_rem).unwrap();
    pktline::write(
      Packet::Data(format!("want {commit_id}\n").as_bytes()),
      &mut req_rem,
    )
    .unwrap();
    pktline::write(Packet::Data(b"ofs-delta\n"), &mut req_rem).unwrap();
    pktline::write(Packet::Data(b"include-tag\n"), &mut req_rem).unwrap();
    pktline::write(Packet::Data(b"no-progress\n"), &mut req_rem).unwrap();
    pktline::write(Packet::Data(b"done\n"), &mut req_rem).unwrap();
    pktline::write(Packet::Flush, &mut req_rem).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 0);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let rem_hits_before =
          shard_counter(crate::vcs_http::git::upload::DIRECT_PACK_REMOTE_FIXED_LEN_HITS);
        let mut ex = services.start_remote(owner_shard, &start).unwrap();
        ex.run_body_bytes(&req_rem).await.unwrap();
        ex.run_body_end().await.unwrap();
        let fixed = HttpExchange::fixed_reply_len(&ex).expect("remote fixed_len");
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {}
        let rem_hits_after =
          shard_counter(crate::vcs_http::git::upload::DIRECT_PACK_REMOTE_FIXED_LEN_HITS);
        let _ = tx.send((fixed, wire, rem_hits_before, rem_hits_after));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (remote_fixed, remote_wire, rem_hits_before, rem_hits_after) =
      rx.recv().expect("remote keepalive test");
    daemon.stop();

    assert!(
      rem_hits_after > rem_hits_before,
      "non-vacuity: remote keepalive check must miss EdgeCache and run owner remote path"
    );

    assert!(
      local_fb_turns >= 2,
      "non-vacuity: local fallback must execute >= 2 turns mid-pack with keepalive_ns=0, got {local_fb_turns}"
    );
    for (label, fixed, wire) in [
      ("local_parallel", local_par.0, &local_par.1),
      ("local_fallback", local_fb.0, &local_fb.1),
      ("remote_owner", remote_fixed, &remote_wire),
    ] {
      assert_eq!(
        u64::try_from(wire.len()).unwrap(),
        fixed,
        "{label}: emitted byte count must equal fixed_reply_len (no keepalive overflow)"
      );
      assert_eq!(
        count_v2_keepalives(wire),
        0,
        "{label}: fixed-length stream must suppress 0005\\x01 keepalives even at keepalive_ns=0"
      );
      assert_eq!(extract_v2_pack(wire), expected_pack, "{label}: pack bytes");
    }
    assert_eq!(
      unfixed_fixed_len, None,
      "filtered fetch must remain unfixed (keepalive-eligible)"
    );
  }

  /// Mock `StoreLender` whose `spawn_remote_post` returns a stalled channel (never sends), used
  /// to verify `Upload::body_end` races remote `FixedLen` await against `ClientGone`.
  #[derive(Clone)]
  struct StalledRemoteLender;

  impl StoreLender for StalledRemoteLender {
    type Packs = ShardPacks;
    type Hold = GitGeneration;

    fn holds(&self, _id: RepositoryId) -> bool {
      false
    }

    fn room(&mut self, _id: RepositoryId) -> Option<u64> {
      Some(1 << 20)
    }

    fn hold(&mut self, _id: RepositoryId, _reader: &Principal) -> Option<Self::Hold> {
      None
    }

    fn lend_held<R>(
      &mut self,
      _hold: &Self::Hold,
      _step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
    ) -> Option<R> {
      None
    }

    fn lend<R>(
      &mut self,
      _asked: (RepositoryId, &Principal),
      _step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
    ) -> Option<R> {
      None
    }

    fn lend_objects<R>(
      &mut self,
      _id: RepositoryId,
      _step: impl FnOnce(&Served<'_>, &mut Self::Packs) -> R,
    ) -> Option<R> {
      None
    }

    fn spawn_remote_post(
      &mut self,
      _owner_shard: u16,
      _spec: crate::vcs_http::git::upload::RemoteUploadSpec,
    ) -> Option<slates_rt::sync::ChannelReceiver<crate::vcs_http::git::upload::RemoteReply>> {
      let (sender, receiver) = slates_rt::sync::channel(1).ok()?;
      // Keep sender alive in a detached pending future so the channel stays open and stalled
      // until the test drops `receiver`.
      if let Ok(task) = slates_rt::futures::spawn(async move {
        let _keep_open = sender;
        core::future::pending::<()>().await;
      }) {
        let _ = slates_rt::futures::detach(task);
      }
      Some(receiver)
    }
  }

  /// Runs a cold non-owner `start_remote` fetch with `allow_fixed_reply = false` on shard 1 and
  /// asserts `fixed_reply_len == None` plus ZERO shard-local `DIRECT_PACK_CONTENT_LENGTH_HITS` /
  /// `DIRECT_PACK_REMOTE_FIXED_LEN_HITS` increments across ALL shards of `daemon`.
  fn assert_remote_chunked_at_head_zero_hits(
    daemon: &crate::daemon::Daemon,
    owner_shard: u16,
    record: &slates_db::catalog::RepositoryRecord,
    commit_id: ObjectId,
  ) {
    use crate::vcs_http::Exchange as HttpExchange;
    use crate::vcs_http::git::upload::{
      DIRECT_PACK_CONTENT_LENGTH_HITS, DIRECT_PACK_REMOTE_FIXED_LEN_HITS,
    };

    let mut req_chunked = Vec::new();
    pktline::write(Packet::Data(b"command=fetch\n"), &mut req_chunked).unwrap();
    pktline::write(Packet::Delim, &mut req_chunked).unwrap();
    pktline::write(
      Packet::Data(format!("want {commit_id}\n").as_bytes()),
      &mut req_chunked,
    )
    .unwrap();
    pktline::write(Packet::Data(b"ofs-delta\n"), &mut req_chunked).unwrap();
    pktline::write(Packet::Data(b"include-tag\n"), &mut req_chunked).unwrap();
    pktline::write(Packet::Data(b"no-progress\n"), &mut req_chunked).unwrap();
    pktline::write(Packet::Data(b"done\n"), &mut req_chunked).unwrap();
    pktline::write(Packet::Flush, &mut req_chunked).unwrap();

    let cl_before = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
    let rem_before = daemon_counter(daemon, DIRECT_PACK_REMOTE_FIXED_LEN_HITS);
    let rec = record.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_at(daemon, 1, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let chunked_start = Start {
          repository: &rec,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: false,
        };
        let mut ex_chunked = services.start_remote(owner_shard, &chunked_start).unwrap();
        ex_chunked.run_body_bytes(&req_chunked).await.unwrap();
        ex_chunked.run_body_end().await.unwrap();
        let fixed = HttpExchange::fixed_reply_len(&ex_chunked);
        let mut wire_chunked = Vec::new();
        while ex_chunked.run_reply(&mut wire_chunked).await.unwrap() {}
        let _ = tx.send(fixed);
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let chunked_fixed = rx.recv().expect("remote chunked finished");
    let cl_after = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
    let rem_after = daemon_counter(daemon, DIRECT_PACK_REMOTE_FIXED_LEN_HITS);
    assert_eq!(
      chunked_fixed, None,
      "remote allow_fixed_reply=false must keep fixed_reply_len == None"
    );
    assert_eq!(
      cl_after, cl_before,
      "remote allow_fixed_reply=false must NOT count DIRECT_PACK_CONTENT_LENGTH_HITS"
    );
    assert_eq!(
      rem_after, rem_before,
      "remote allow_fixed_reply=false must NOT count DIRECT_PACK_REMOTE_FIXED_LEN_HITS"
    );
  }

  /// W13.2-A1 (d): On a real 2-shard HTTP daemon, Do (1) execute a cold non-owner `start_remote`
  /// `DirectPack` fetch, (1b) a cold non-owner `allow_fixed_reply=false` fetch, (2) forward a
  /// request for a missing repository (`RemoteReply::Failed`), and (3) disconnect a live loopback
  /// TCP peer while `body_end` awaits a stalled `RemoteReply`. Expect: (1) exact
  /// `fixed_reply_len() == Some(wire.len())`, `DIRECT_PACK_REMOTE_FIXED_LEN_HITS` increments, and
  /// byte-exact pack; (1b) `fixed_reply_len == None` and zero shard-local hits; (2) `body_end`
  /// returns `Err(Failed(Status::NOT_FOUND))` before status commits; (3) `body_end` aborts
  /// immediately with `Err(Failed(Status::SERVICE_UNAVAILABLE))` on peer disconnect instead of
  /// hanging.
  #[test]
  fn w13_2_a1_remote_shard_fixed_len_failed_and_client_gone() {
    use crate::vcs_http::git::upload::DIRECT_PACK_REMOTE_FIXED_LEN_HITS;
    use crate::vcs_http::{ClientGone, Exchange as HttpExchange, Failed};
    use slates_http::reply::Status;

    let (daemon, repo_id, commit_id, expected_pack) = setup_two_shard_http_daemon();
    let (owner_shard, record) = crate::daemon::observe_at(&daemon, 0, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .expect("repo record");
      (state.shard, record)
    });
    let published = crate::test_store::run_on_first(
      &daemon,
      move || async move { ShardStores.publish_ref_snapshot(repo_id).is_some() },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    assert!(published, "RefSnapshot must publish");

    let req = v2_fetch_req(commit_id, true);
    let remote_hits_before = daemon_counter(&daemon, DIRECT_PACK_REMOTE_FIXED_LEN_HITS);
    let record_for_shard1 = record.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record_for_shard1,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        // (1) Cold non-owner DirectPack fetch receives FixedLen(Some(len)) before chunks.
        let mut ex = services.start_remote(owner_shard, &start).unwrap();
        ex.run_body_bytes(&req).await.unwrap();
        ex.run_body_end().await.unwrap();
        let fixed_len = HttpExchange::fixed_reply_len(&ex);
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {}

        // (2) Missing repository propagates RemoteReply::Failed(NOT_FOUND) inside body_end.
        let mut missing_rec = record_for_shard1.clone();
        missing_rec.id = RepositoryId { bytes: [0xEE; 16] };
        missing_rec.name = "w13-2-a1-missing.git".to_owned();
        let missing_start = Start {
          repository: &missing_rec,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut missing_ex = services.start_remote(owner_shard, &missing_start).unwrap();
        missing_ex.run_body_bytes(&req).await.unwrap();
        let missing_res = missing_ex.run_body_end().await;

        // (3) Peer disconnect (`ClientGone`) aborts stalled `body_end` immediately.
        let (client, server) = loopback_tcp_pair().await;
        drop(client);
        let mut stalled_services =
          UploadServices::new(StalledRemoteLender, 256 << 10, 5_000_000_000);
        let mut gone_ex = stalled_services
          .start_remote(owner_shard, &missing_start)
          .unwrap();
        HttpExchange::body(&mut gone_ex, &req).await.unwrap();
        let gone_res = slates_rt::futures::within(
          crate::daemon::OBSERVE_BUDGET_NS,
          HttpExchange::body_end(&mut gone_ex, ClientGone::watching(&server)),
        )
        .await;
        let _ = tx.send((fixed_len, wire, missing_res, gone_res));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (fixed_len, wire, missing_res, gone_res) = rx.recv().expect("remote tests finished");
    let remote_hits_after = daemon_counter(&daemon, DIRECT_PACK_REMOTE_FIXED_LEN_HITS);
    assert_remote_chunked_at_head_zero_hits(&daemon, owner_shard, &record, commit_id);
    daemon.stop();

    assert_eq!(
      fixed_len,
      Some(u64::try_from(wire.len()).unwrap()),
      "non-owner cold DirectPack must emit exact FixedLen"
    );
    assert!(
      remote_hits_after > remote_hits_before,
      "DIRECT_PACK_REMOTE_FIXED_LEN_HITS non-vacuity: before={remote_hits_before} after={remote_hits_after}"
    );
    assert_eq!(extract_v2_pack(&wire), expected_pack);
    assert_eq!(
      missing_res,
      Err(Failed(Status::NOT_FOUND)),
      "RemoteReply::Failed(NOT_FOUND) must propagate inside body_end before HTTP status commits"
    );
    assert_eq!(
      gone_res,
      Ok(Some(Err(Failed(Status::SERVICE_UNAVAILABLE)))),
      "ClientGone must abort stalled remote body_end immediately"
    );
  }

  /// Flips one bit at physical byte `offset` in `log_path` using `hyper_block::file::DeviceFile`.
  fn flip_store_log_bit(log_path: &std::path::Path, offset: u64) -> u8 {
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};
    let file = DeviceFile::open(log_path, false, CachingRequest::Buffered, Alignment::BYTE)
      .expect("open LOG_FILE");
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, offset).expect("read byte");
    let original = byte[0];
    file
      .write_all_at(&[original ^ 0x01], offset)
      .expect("flip bit");
    original
  }

  /// Observed outputs from healthy parallel + R8 inline `DirectPack` runs on one shard.
  struct ParallelParityOutcome {
    par_fixed: Option<u64>,
    par_wire: Vec<u8>,
    inline_wire: Vec<u8>,
    par_bytes_delta: u64,
    cl_hits_delta: u64,
    budget_before: u64,
    budget_after_healthy: u64,
  }

  /// Observed outputs from flipping 1 bit in a landed packfile and re-running `DirectPack`.
  struct CorruptBlockOutcome {
    corrupt_res: Result<(), crate::vcs_http::Failed>,
    refused_delta: u64,
    upload_refused_delta: u64,
    budget_after_corrupt: u64,
  }

  /// Asserts healthy parallel `DirectPack` non-vacuity, R8 inline wire parity, and 0 budget leak.
  fn assert_parallel_and_inline_parity(out: &ParallelParityOutcome, expected_pack: &[u8]) {
    assert_eq!(
      out.par_fixed,
      Some(u64::try_from(out.par_wire.len()).unwrap())
    );
    assert_eq!(extract_v2_pack(&out.par_wire), expected_pack);
    assert_eq!(
      out.inline_wire, out.par_wire,
      "R8 inline mode (workers==0) must produce bit-identical framed wire output"
    );
    assert!(
      out.par_bytes_delta >= u64::try_from(expected_pack.len()).unwrap(),
      "DIRECT_PACK_PARALLEL_BYTES non-vacuity: delta={} pack_len={}",
      out.par_bytes_delta,
      expected_pack.len()
    );
    assert!(
      out.cl_hits_delta > 0,
      "DIRECT_PACK_CONTENT_LENGTH_HITS non-vacuity: delta={}",
      out.cl_hits_delta
    );
    assert_eq!(
      out.budget_after_healthy, out.budget_before,
      "healthy parallel DirectPack must return 100% of ShardBudget"
    );
  }

  /// Asserts 1-bit `LOG_FILE` corruption returns typed `500`, increments counters, and leaks 0 B.
  fn assert_corrupt_block_refusal(out: &CorruptBlockOutcome, budget_before: u64) {
    use crate::vcs_http::Failed;
    use slates_http::reply::Status;
    assert_eq!(
      out.corrupt_res,
      Err(Failed(Status::INTERNAL_SERVER_ERROR)),
      "1-bit store corruption must abort cleanly with typed INTERNAL_SERVER_ERROR"
    );
    assert!(
      out.refused_delta >= 1,
      "corrupt block must count RESIDENT_REFUSED"
    );
    assert!(
      out.upload_refused_delta >= 1,
      "corrupt block must count UPLOAD_REFUSED"
    );
    assert_eq!(
      out.budget_after_corrupt, budget_before,
      "corrupt block refusal must release 100% of ShardBudget"
    );
  }

  /// Flips 1 bit in the first landed pack extent of `repo_id` and drives `DirectPack` to observe
  /// typed refusal, refusal counters, and post-error `ShardBudget`.
  async fn run_corrupt_block_check_on_shard(
    services: &mut UploadServices<ShardStores>,
    start: &Start<'_>,
    repo_id: RepositoryId,
    req: &[u8],
    log_path: &std::path::Path,
  ) -> CorruptBlockOutcome {
    let (disk, identity, pack_len) = crate::state::with_state(|s| {
      let disk = s.vcs_disk.clone().expect("vcs_disk");
      let (pack_root, meta) = s
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack())
        .expect("single pack");
      let identity = s.vcs_stores.content().unwrap().object_identity(&pack_root);
      (disk, identity.0, meta.len)
    })
    .unwrap();
    let plan = disk
      .plan_payload_span(identity, pack_len, (0, pack_len), 256 << 10)
      .await
      .unwrap()
      .expect("landed pack plan");
    let flip_offset = plan.extents[0].log_offset + 128;
    drop(plan);
    let _orig = flip_store_log_bit(log_path, flip_offset);

    let refused_before = shard_counter(RESIDENT_REFUSED);
    let upload_refused_before = shard_counter(crate::vcs_http::git::upload::UPLOAD_REFUSED);
    let (_, _, corrupt_res) = drive_upload_reply_into(services, start, req).await;
    let refused_after = shard_counter(RESIDENT_REFUSED);
    let upload_refused_after = shard_counter(crate::vcs_http::git::upload::UPLOAD_REFUSED);
    let budget_after_corrupt = shard_unreserved_budget();
    CorruptBlockOutcome {
      corrupt_res,
      refused_delta: refused_after.saturating_sub(refused_before),
      upload_refused_delta: upload_refused_after.saturating_sub(upload_refused_before),
      budget_after_corrupt,
    }
  }

  /// W13.2-A1 (e): On a real store-backed daemon with a 2.4 MiB landed Away packfile, Do (1) run
  /// a healthy parallel `DirectPack` fetch via `Exchange::reply_into`, (2) re-run under R8 inline
  /// mode (`TestInlineGuard::disable()`, `worker_count() == 0`), and (3) flip 1 bit directly in
  /// `LOG_FILE` inside the landed pack payload and re-run `Exchange::reply_into`. Expect: (1)
  /// `DIRECT_PACK_PARALLEL_BYTES >= pack.len()`, `DIRECT_PACK_CONTENT_LENGTH_HITS > 0`, exact
  /// `fixed_reply_len()`, byte-exact pack, and 0 `ShardBudget` leak; (2) inline output is
  /// bit-for-bit identical to parallel output; (3) corrupt block triggers typed HTTP abort
  /// `Err(Failed(Status::INTERNAL_SERVER_ERROR))`, increments `RESIDENT_REFUSED` + `UPLOAD_REFUSED`,
  /// and leaks 0 `ShardBudget` bytes.
  #[test]
  fn w13_2_a1_direct_pack_parallel_bytes_inline_parity_and_corrupt_block_refusal() {
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    let (store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a1-corrupt", 24, 100_000);
    let log_path = store_dir.dir().join(slates_store::store::LOG_FILE);
    let req = v2_fetch_req(commit_id, true);

    let (parity, corrupt) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&TEST_FDS);
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo record")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let budget_before = shard_unreserved_budget();

        let par_bytes_before = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let cl_hits_before =
          shard_counter(crate::vcs_http::git::upload::DIRECT_PACK_CONTENT_LENGTH_HITS);
        let (par_fixed, par_wire, par_res) =
          drive_upload_reply_into(&mut services, &start, &req).await;
        assert_eq!(par_res, Ok(()));
        let par_bytes_after = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let cl_hits_after =
          shard_counter(crate::vcs_http::git::upload::DIRECT_PACK_CONTENT_LENGTH_HITS);
        let budget_after_healthy = shard_unreserved_budget();

        let inline_wire = {
          let _inline_guard = crate::bulk_pool::TestInlineGuard::disable();
          assert_eq!(crate::bulk_pool::worker_count(), 0);
          let (_, wire, inline_res) = drive_upload_reply_into(&mut services, &start, &req).await;
          assert_eq!(inline_res, Ok(()));
          wire
        };

        let corrupt =
          run_corrupt_block_check_on_shard(&mut services, &start, repo_id, &req, &log_path).await;
        (
          ParallelParityOutcome {
            par_fixed,
            par_wire,
            inline_wire,
            par_bytes_delta: par_bytes_after.saturating_sub(par_bytes_before),
            cl_hits_delta: cl_hits_after.saturating_sub(cl_hits_before),
            budget_before,
            budget_after_healthy,
          },
          corrupt,
        )
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    daemon.stop();

    assert_parallel_and_inline_parity(&parity, &expected_pack);
    assert_corrupt_block_refusal(&corrupt, parity.budget_before);
  }

  /// Pins `state.store.admittable()` down to `keep_bytes`, returning the reserved amount.
  fn pin_shard_admittable_to(keep_bytes: u64) -> u64 {
    crate::state::with_state(|s| {
      let avail = s.store.admittable();
      let take = avail.saturating_sub(keep_bytes);
      if take > 0 {
        s.store.grow(take).expect("pin shard budget");
      }
      take
    })
    .unwrap()
  }

  /// Releases bytes previously reserved by [`pin_shard_admittable_to`].
  fn release_shard_pin(held: u64) {
    if held > 0 {
      let _ = crate::state::with_state(|s| {
        s.store
          .budget
          .release(slates_mem::budget::Reservation { bytes: held });
      });
    }
  }

  /// Drives one `Upload` exchange through `body` + `body_end` + `reply_into`, returning
  /// `(fixed_reply_len, wire_bytes, terminal_result)`.
  async fn drive_upload_reply_into(
    services: &mut UploadServices<ShardStores>,
    start: &Start<'_>,
    req: &[u8],
  ) -> (Option<u64>, Vec<u8>, Result<(), crate::vcs_http::Failed>) {
    use crate::vcs_http::{ClientGone, Exchange as HttpExchange};
    let mut ex = services.start(start).unwrap();
    HttpExchange::body(&mut ex, req).await.unwrap();
    HttpExchange::body_end(&mut ex, ClientGone::never())
      .await
      .unwrap();
    let fixed = HttpExchange::fixed_reply_len(&ex);
    let mut wire = Vec::new();
    let mut scratch = Vec::new();
    let mut status = Ok(());
    loop {
      match HttpExchange::reply_into(&mut ex, &mut scratch, ClientGone::never(), |chunk| {
        wire.extend_from_slice(chunk);
      })
      .await
      {
        Ok(true) => {}
        Ok(false) => break,
        Err(err) => {
          status = Err(err);
          break;
        }
      }
    }
    drop(ex);
    (fixed, wire, status)
  }

  /// Captured result of one tight-budget or FD-saturated `DirectPack` upload run.
  struct TightBudgetRun {
    result: Result<(), crate::vcs_http::Failed>,
    fixed_len: Option<u64>,
    wire: Vec<u8>,
    parallel_delta: u64,
    leaked_budget: bool,
  }

  /// Asserts that `run` returned `Ok(())`, matched `fixed_len`, carried `expected_pack`, and
  /// leaked zero `ShardBudget` bytes.
  fn assert_tight_budget_run_succeeded(run: &TightBudgetRun, expected_pack: &[u8], label: &str) {
    assert_eq!(run.result, Ok(()), "{label}: must succeed (no 503)");
    assert_eq!(
      run.fixed_len,
      Some(u64::try_from(run.wire.len()).unwrap()),
      "{label}: fixed_len mismatch"
    );
    assert_eq!(extract_v2_pack(&run.wire), expected_pack, "{label}: pack");
    assert!(!run.leaked_budget, "{label}: must leak 0 ShardBudget bytes");
  }

  /// W13.2-A1 R1 (1): Do (a) run a `2.4 MiB` landed Away `DirectPack` fetch with live
  /// `ShardBudget::admittable() == 1 MiB` (`depth > 0`, `< 4 MiB` old peak), and (b) run the same
  /// cold fetch while an isolated per-test `ScopedTestFdCounter` is saturated at its full ceiling
  /// (never saturating process-global `ACTIVE_CLONED_FDS`). Expect: (a) caps `max_extent_bytes` +
  /// uses in-place framing to succeed with `Ok(())` (`200 OK`, ZERO `503`), exact
  /// `fixed_reply_len()`, `DIRECT_PACK_PARALLEL_BYTES >= pack.len()`, and `0` budget leak; (b)
  /// falls back pre-emission to `Answer::write_within` with `Ok(())` (`200 OK`, ZERO `503`), `0`
  /// shard-local `DIRECT_PACK_PARALLEL_BYTES` delta, `0` FD leak, and `0` budget leak.
  #[test]
  fn w13_2_a1_tight_budget_1mib_and_fd_ceiling_fallback_succeed_without_503() {
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use core::sync::atomic::Ordering;
    static TIGHT_TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    let (_store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a1-tight", 24, 100_000);
    let req = v2_fetch_req(commit_id, true);

    let (tight, fd, fds_after) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&TIGHT_TEST_FDS);
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);

        // (a) Tight 1 MiB budget (`depth > 0`, `< 4 MiB` old peak).
        let pin = pin_shard_admittable_to(1 << 20);
        let adm_before_a = crate::state::with_state(|s| s.store.admittable()).unwrap();
        assert_eq!(adm_before_a, 1 << 20);
        let unres_before_a = shard_unreserved_budget();
        let par_before_a = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let (tight_fixed, tight_wire, tight_res) =
          drive_upload_reply_into(&mut services, &start, &req).await;
        let par_after_a = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let unres_after_a = shard_unreserved_budget();
        release_shard_pin(pin);

        // (b) Saturated isolated per-test FD counter -> seamless pre-emit fallback.
        let ceiling = direct_fd_ceiling(crate::bulk_pool::worker_count());
        let held_fds =
          crate::vcs_store::parallel_read::FdPermitBatch::try_acquire_up_to(ceiling, ceiling);
        assert_eq!(
          held_fds.count(),
          ceiling,
          "must saturate isolated test FD ceiling"
        );
        let unres_before_b = shard_unreserved_budget();
        let par_before_b = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let (fd_fixed, fd_wire, fd_res) =
          drive_upload_reply_into(&mut services, &start, &req).await;
        let par_after_b = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let unres_after_b = shard_unreserved_budget();
        drop(held_fds);
        let fds_after = TIGHT_TEST_FDS.load(Ordering::Acquire);

        (
          TightBudgetRun {
            result: tight_res,
            fixed_len: tight_fixed,
            wire: tight_wire,
            parallel_delta: par_after_a.saturating_sub(par_before_a),
            leaked_budget: unres_before_a != unres_after_a,
          },
          TightBudgetRun {
            result: fd_res,
            fixed_len: fd_fixed,
            wire: fd_wire,
            parallel_delta: par_after_b.saturating_sub(par_before_b),
            leaked_budget: unres_before_b != unres_after_b,
          },
          fds_after,
        )
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    daemon.stop();

    assert_tight_budget_run_succeeded(&tight, &expected_pack, "1 MiB budget");
    assert!(
      tight.parallel_delta >= u64::try_from(expected_pack.len()).unwrap(),
      "1 MiB budget must still run DirectPackParallel (delta={})",
      tight.parallel_delta
    );
    assert_tight_budget_run_succeeded(&fd, &expected_pack, "FD saturation");
    assert_eq!(
      fd.parallel_delta, 0,
      "saturated FD ceiling must decline DirectPackParallel pre-emission"
    );
    assert_eq!(fds_after, 0, "isolated test FD counter must leak 0 permits");
  }

  /// Creates one connected loopback `(client, server)` TCP socket pair on the current shard.
  async fn loopback_tcp_pair() -> (std::net::TcpStream, slates_rt::tcp::TcpStream) {
    let listener = slates_rt::tcp::TcpListener::bind(
      std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0),
      8,
    )
    .expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    let client = std::net::TcpStream::connect(addr).expect("connect");
    let server = listener.accept().await.expect("accept");
    (client, server)
  }

  /// Deterministically proves `InFlightBatchGuard` cancellation defers release while helpers are
  /// live and recovers 100% on the very next `state::with_state` via `state.rs`'s
  /// `reclaim_settled_cancellations_in` (without touching `DirectPackParallel`).
  fn assert_deferred_cancel_reclaims_via_with_state(budget_before: u64) {
    use crate::vcs_store::parallel_read::{
      BatchCancelHandle, InFlightBatchGuard, ParallelReadBudget, ShardBudgetGuard,
    };
    let charge = 256_u64 << 10;
    let guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).expect("acquire");
    let (cancel, mut helpers) = BatchCancelHandle::claim(1).expect("claim");
    let helper = helpers.pop().expect("helper");
    let in_flight = InFlightBatchGuard::new(guard, cancel);
    drop(in_flight);
    let while_live = shard_unreserved_budget();
    assert_eq!(
      while_live,
      budget_before.saturating_sub(charge),
      "budget must stay charged while BulkPool helper is live"
    );
    drop(helper);
    let after_settle = shard_unreserved_budget();
    assert_eq!(
      after_settle, budget_before,
      "next state::with_state must reclaim settled cancellation via state.rs hook"
    );
  }

  /// W13.2-A1 R1 (3) + P3: Do (a1) start a multi-wave `DirectPackParallel` `Upload::reply_into`,
  /// complete Wave 1, poll Wave 2 into `BulkPool::run_batch` (asserting `Poll::Pending` AND live
  /// `ShardBudget` charge), drop the in-flight Wave 2 future while helpers are running, and verify
  /// ONLY `state::with_state` reclaims 100% of `ShardBudget` without starting another
  /// `DirectPackParallel`; (a2) start a second exchange, complete Wave 1, disconnect the TCP peer,
  /// and verify `ClientGone::watching(&server)` strictly returns `Err(Failed(SERVICE_UNAVAILABLE))`
  /// with 0 budget leak; (b) deterministically verify `InFlightBatchGuard` defers while a helper is
  /// live and reclaims on the very next `state::with_state`; and (c) hold `take_fetch(repo_id)` and
  /// verify a disconnected client in `Upload::body_end` cancels immediately via `gone`.
  #[test]
  fn w13_2_a1_mid_wave_client_gone_reclaims_budget_via_state_with_state() {
    use crate::vcs_http::{ClientGone, Exchange as HttpExchange, Failed};
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use slates_http::reply::Status;
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    let (_store_dir, daemon, repo_id, commit_id, _expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a1-cancel", 48, 100_000);
    let req = v2_fetch_req(commit_id, true);

    struct CancelCheck {
      shard_workers: usize,
      budget_before: u64,
      wave2_parked_with_charge: bool,
      recovered_after_mid_wave_drop: u64,
      wave2_gone_result: Result<bool, Failed>,
      recovered_after_gone: u64,
      take_fetch_cancelled: Result<Option<Result<(), Failed>>, slates_rt::error::RtError>,
    }

    let check = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&TEST_FDS);
        let shard_workers = crate::bulk_pool::worker_count();
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let budget_before = shard_unreserved_budget();

        // (b) Deterministic `state.rs` reclamation check before live multi-wave cancel.
        assert_deferred_cancel_reclaims_via_with_state(budget_before);

        // (a1) Live Wave-2 mid-flight drop while `BulkPool::run_batch` helpers are actively
        // executing on worker threads, then reclaim strictly via `state::with_state`.
        let pin = pin_shard_admittable_to(1 << 20);
        let mut ex = services.start(&start).unwrap();
        HttpExchange::body(&mut ex, &req).await.unwrap();
        HttpExchange::body_end(&mut ex, ClientGone::never())
          .await
          .unwrap();
        let mut scratch = Vec::new();
        let more_after_w1 =
          HttpExchange::reply_into(&mut ex, &mut scratch, ClientGone::never(), |_| {})
            .await
            .unwrap();
        assert!(
          more_after_w1,
          "Wave 1 must leave remaining extents for Wave 2"
        );
        release_shard_pin(pin);

        let wave2_parked_with_charge = {
          let mut wave2 = Box::pin(HttpExchange::reply_into(
            &mut ex,
            &mut scratch,
            ClientGone::never(),
            |_| {},
          ));
          let first_poll =
            core::future::poll_fn(|cx| core::task::Poll::Ready(wave2.as_mut().poll(cx))).await;
          let mid_adm = shard_unreserved_budget();
          drop(wave2);
          first_poll.is_pending() && mid_adm < budget_before
        };
        drop(ex);

        // Poll ONLY `state::with_state` (never calling `DirectPackParallel` or manual reclaim).
        let wait_cap = crate::daemon::OBSERVE_BUDGET_NS / 2;
        let started = slates_rt::futures::now_ns();
        let mut recovered = shard_unreserved_budget();
        while recovered < budget_before
          && slates_rt::futures::now_ns().saturating_sub(started) < wait_cap
        {
          slates_rt::futures::yield_now().await;
          recovered = shard_unreserved_budget();
        }

        // (a2) Live TCP `ClientGone::watching(&server)` on Wave 2 -> strict `503` + 0 leak.
        let pin2 = pin_shard_admittable_to(1 << 20);
        let mut ex_gone = services.start(&start).unwrap();
        HttpExchange::body(&mut ex_gone, &req).await.unwrap();
        HttpExchange::body_end(&mut ex_gone, ClientGone::never())
          .await
          .unwrap();
        scratch.clear();
        let more_after_w1_b =
          HttpExchange::reply_into(&mut ex_gone, &mut scratch, ClientGone::never(), |_| {})
            .await
            .unwrap();
        assert!(more_after_w1_b, "Wave 1b must leave Wave 2 extents");
        release_shard_pin(pin2);

        let (client, server) = loopback_tcp_pair().await;
        drop(client);
        assert_eq!(
          slates_rt::futures::within(wait_cap, ClientGone::watching(&server).gone()).await,
          Ok(Some(())),
          "TCP peer FIN must arrive promptly on loopback"
        );
        let wave2_gone_result = HttpExchange::reply_into(
          &mut ex_gone,
          &mut scratch,
          ClientGone::watching(&server),
          |_| {},
        )
        .await;
        drop(ex_gone);
        let started_gone = slates_rt::futures::now_ns();
        let mut recovered_after_gone = shard_unreserved_budget();
        while recovered_after_gone < budget_before
          && slates_rt::futures::now_ns().saturating_sub(started_gone) < wait_cap
        {
          slates_rt::futures::yield_now().await;
          recovered_after_gone = shard_unreserved_budget();
        }

        // (c) [P3] Disconnected client waiting in `take_fetch` cancels immediately via `gone`.
        let _held_turn = crate::vcs_share::turns::take_fetch(repo_id).await;
        let (client2, server2) = loopback_tcp_pair().await;
        drop(client2);
        let mut ex2 = services.start(&start).unwrap();
        HttpExchange::body(&mut ex2, &req).await.unwrap();
        let take_fetch_cancelled = slates_rt::futures::within(
          wait_cap,
          HttpExchange::body_end(&mut ex2, ClientGone::watching(&server2)),
        )
        .await;
        drop(ex2);
        drop(_held_turn);

        CancelCheck {
          shard_workers,
          budget_before,
          wave2_parked_with_charge,
          recovered_after_mid_wave_drop: recovered,
          wave2_gone_result,
          recovered_after_gone,
          take_fetch_cancelled,
        }
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS.saturating_mul(2)),
    );
    daemon.stop();

    if check.shard_workers > 0 {
      assert!(
        check.wave2_parked_with_charge,
        "Wave 2 must park in BulkPool::run_batch with live ShardBudget charged"
      );
    }
    assert_eq!(
      check.recovered_after_mid_wave_drop, check.budget_before,
      "ShardBudget must fully recover via state::with_state without another DirectPackParallel"
    );
    assert_eq!(
      check.wave2_gone_result,
      Err(Failed(Status::SERVICE_UNAVAILABLE)),
      "ClientGone on Wave 2 must strictly cancel with 503"
    );
    assert_eq!(
      check.recovered_after_gone, check.budget_before,
      "ClientGone on Wave 2 must leak 0 ShardBudget bytes"
    );
    assert_eq!(
      check.take_fetch_cancelled,
      Ok(Some(Err(Failed(Status::SERVICE_UNAVAILABLE)))),
      "ClientGone while queued in take_fetch must cancel immediately"
    );
  }

  /// W13.2-A1 R1 (4): On a real store-backed HTTP daemon with `EdgeCache` active, Do push a
  /// `2.4 MiB` Away pack, publish `RefSnapshot`, pin `admittable = 1 MiB` (forcing >= 2 waves),
  /// flip 1 bit in `LOG_FILE` inside the LAST extent (Wave 2+), and drive `Upload::reply_into`.
  /// Expect: Wave 1 emits non-empty framed bytes into `PackCapture`, Wave 2+ fails with
  /// `Err(Failed(Status::INTERNAL_SERVER_ERROR))`, `EdgeCache::try_open_pack == None` (partial
  /// corrupt pack aborted and never published), and `0` `ShardBudget` leak.
  #[test]
  fn w13_2_a1_wave2_corrupt_aborts_active_pack_capture_in_edge_cache() {
    use crate::vcs_http::Failed;
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use slates_http::reply::Status;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let profile = crate::daemon::test_profile();
    let instance = format!(
      "w13-2-a1-wave2-corrupt-{}-{}",
      std::process::id(),
      NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let store = crate::test_store::TestStore::start("w13-2-a1-wave2-corrupt");
    let log_path = store.dir().join(slates_store::store::LOG_FILE);
    let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(1));
    config.vcs_disk = Some(store.handle());
    config.vcs_http = Some(crate::config::VcsHttpConfig {
      address: slates_rt::tcp::SocketAddrV4::new(slates_rt::tcp::Ipv4Addr::LOCALHOST, 0),
      identity: None,
    });
    let daemon = crate::Daemon::start(
      &profile,
      config,
      crate::daemon::SegmentSource::Create { name: instance },
    )
    .expect("daemon starts");
    daemon.bootstrap(true).expect("bootstrap");
    let port = daemon.vcs_http_port().expect("vcs_http started");
    let shards: Vec<u16> = daemon.shards().iter().map(|s| s.0).collect();
    crate::test_patience::serving_at(port, &shards);

    let repo_id = crate::git_push::tests::git_repository_on(&daemon, "w13-wave2-corrupt.git");
    let (commit_id, pack, cmd_req) = build_seeded_pack_push(24, 100_000);
    let _ = crate::git_push::tests::pushed_on(&daemon, repo_id, &cmd_req);
    let pack_for_away = pack.clone();
    crate::daemon::observe_first(&daemon, move |state| {
      let content = state.vcs_stores.content().unwrap();
      let win_ids: Vec<slates_vcs::ContentId> = pack_for_away
        .chunks(content.window())
        .map(slates_vcs::ContentId::of)
        .collect();
      crate::vcs_store::homes::landed_pack_here(state, slates_vcs::ContentId::of(&pack_for_away));
      crate::vcs_store::within_budget(state, 0, |stores| {
        let c = stores.content_mut().unwrap();
        for id in &win_ids {
          c.mark_landed(id);
          let _ = c.let_go_landed(id, None);
        }
      });
    });

    let req = v2_fetch_req(commit_id, true);
    let (emitted_len, corrupt_res, cache_opened, leaked) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&TEST_FDS);
        assert!(
          ShardStores.publish_ref_snapshot(repo_id).is_some(),
          "EdgeCache RefSnapshot must publish"
        );
        let (record, disk, identity, pack_len) = crate::state::with_state(|s| {
          let record = s
            .db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo");
          let disk = s.vcs_disk.clone().expect("vcs_disk");
          let (pack_root, meta) = s
            .vcs_stores
            .git_ref(repo_id)
            .and_then(|(_, g)| g.repository.single_pack())
            .expect("single pack");
          let id = s.vcs_stores.content().unwrap().object_identity(&pack_root);
          (record, disk, id.0, meta.len)
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let (key, owner_p, owner_gen) = match crate::vcs_http::git::cache::lookup_cached_post(
          &record.name,
          &owner,
          (repo_id, Version::V2, req.as_slice(), 1 << 20),
        ) {
          Some(crate::vcs_http::git::cache::PostLookup::PackKey {
            key,
            owner_p,
            owner_gen,
          }) => (key, owner_p, owner_gen),
          _ => panic!("expected PackKey for cold EdgeCache fetch"),
        };

        // Flip 1 bit inside the LAST extent of a 448 KiB-capped plan (strictly Wave 2+).
        let plan = disk
          .plan_payload_span(identity, pack_len, (0, pack_len), 448 << 10)
          .await
          .unwrap()
          .expect("landed pack plan");
        assert!(plan.extents.len() >= 3, "must span multiple waves");
        let last_ext = plan.extents.last().expect("last extent");
        let flip_offset = last_ext.log_offset.saturating_add(128);
        drop(plan);
        let _orig = flip_store_log_bit(&log_path, flip_offset);

        let pin = pin_shard_admittable_to(1 << 20);
        let adm_before = shard_unreserved_budget();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let (_, wire, corrupt_res) = drive_upload_reply_into(&mut services, &start, &req).await;
        let adm_after = shard_unreserved_budget();
        release_shard_pin(pin);
        let cache_opened =
          crate::vcs_http::git::cache::try_open_pack(&key, owner_p, owner_gen).is_some();
        (
          wire.len(),
          corrupt_res,
          cache_opened,
          adm_before != adm_after,
        )
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    daemon.stop();
    drop(store);

    assert!(
      emitted_len > 0,
      "non-vacuity: Wave 1 must emit bytes into PackCapture before Wave 2+ fails"
    );
    assert_eq!(corrupt_res, Err(Failed(Status::INTERNAL_SERVER_ERROR)));
    assert!(
      !cache_opened,
      "Wave 2+ corruption must abort EdgeCache PackCapture so try_open_pack == None"
    );
    assert!(!leaked, "Wave 2+ corruption must leak 0 ShardBudget bytes");
  }

  /// Builds a protocol v0 stateless `POST /git-upload-pack` request with the given capabilities.
  fn v0_fetch_req(commit_id: ObjectId, caps: &str) -> Vec<u8> {
    let mut req = Vec::new();
    let want = format!("want {commit_id} {caps}\n");
    pktline::write(Packet::Data(want.as_bytes()), &mut req).unwrap();
    pktline::write(Packet::Flush, &mut req).unwrap();
    pktline::write(Packet::Data(b"done\n"), &mut req).unwrap();
    req
  }

  /// Builds a synthetic staged inline `VerifiedReadPlan` covering `pack` for slicing tests.
  fn make_staged_inline_plan(pack: &[u8]) -> slates_store::verify::VerifiedReadPlan {
    let pack_u32 = u32::try_from(pack.len()).unwrap();
    slates_store::verify::VerifiedReadPlan {
      seal: [0_u8; slates_store::log::SEAL_BYTES],
      durable_end: 0,
      reader: None,
      extents: Vec::new(),
      inline: vec![slates_store::verify::InlineSpan {
        span_index: 0,
        flat_offset: 0,
        bytes: pack.to_vec(),
      }],
      span_ranges: core::iter::once(0..pack_u32).collect(),
      total_bytes: pack.len(),
    }
  }

  /// Builds an empty `DirectPackParallel` configured for staged inline slicing tests.
  fn make_staged_inline_stream(
    disk: slates_store::owner::StoreHandle,
    pack_root: slates_vcs::ContentId,
    identity: slates_store::staging::Identity,
    pack_len: u64,
    window_bytes: usize,
    band_packet_cap: Option<core::num::NonZeroUsize>,
    head: Vec<u8>,
  ) -> DirectPackParallel {
    DirectPackParallel {
      disk,
      pack_root,
      identity,
      pack_len,
      window_bytes,
      band_packet_cap,
      pending_head: head,
      max_extent_bytes: window_bytes,
      segment_wave_cap: 1,
      next_plan_offset: 0,
      seal: [0_u8; slates_store::log::SEAL_BYTES],
      durable_end: 0,
      reader: None,
      remaining_extents: std::collections::VecDeque::new(),
      plan_budget: crate::vcs_store::parallel_read::ShardBudgetGuard::empty(),
      pending_inline: None,
      pending_wave: None,
      slab_pool: Vec::new(),
      ready_slabs: std::collections::VecDeque::new(),
      launched_first_wave: false,
      emitted_any: false,
    }
  }

  /// Drains `stream` after installing a staged inline segment, asserting every slab stays within
  /// `max_slab_wire`, emits `>= 3` slabs, matches independent framing, and leaks 0 `ShardBudget`.
  async fn assert_staged_inline_happy_slicing(
    mut stream: DirectPackParallel,
    pack: &[u8],
    cap: Option<core::num::NonZeroUsize>,
    head: &[u8],
    max_slab_wire: usize,
  ) {
    let pack_len = to_u64(pack.len());
    let adm_before = shard_unreserved_budget();
    let permit = acquire_reader_fd_permit(1, false).await.ok().unwrap();
    stream
      .install_segment(make_staged_inline_plan(pack), (0, pack_len), permit)
      .await
      .ok()
      .expect("install staged inline segment");
    let mut slabs = 0usize;
    let mut wire = Vec::new();
    let mut max_seen = 0usize;
    loop {
      let step = stream.next_slab().await.ok().expect("inline slab");
      slabs += 1;
      max_seen = max_seen.max(step.bytes.len());
      wire.extend_from_slice(&step.bytes);
      let more = step.more;
      drop(step);
      if !more {
        break;
      }
    }
    drop(stream);
    let adm_after = shard_unreserved_budget();
    assert!(
      max_seen <= max_slab_wire,
      "staged inline slab {max_seen} exceeded window bound {max_slab_wire}"
    );
    assert_eq!(
      adm_after, adm_before,
      "staged inline must leak 0 ShardBudget"
    );
    assert!(
      slabs >= 3,
      "non-vacuity: >2*window staged pack must slice into >= 3 slabs, got {slabs}"
    );
    let mut expected = head.to_vec();
    expected.extend_from_slice(&independent_pktline_frame(pack, cap));
    assert_eq!(wire, expected, "staged inline wire mismatch");
  }

  /// Asserts installing a staged inline segment larger than `ShardBudget::admittable()` falls back
  /// pre-emission with `FallbackPreEmit` and leaks 0 `ShardBudget`.
  async fn assert_staged_inline_tight_fallback(
    mut tight_stream: DirectPackParallel,
    pack: &[u8],
    window_bytes: usize,
  ) {
    let pack_len = to_u64(pack.len());
    let pin = pin_shard_admittable_to(to_u64(window_bytes));
    let tight_before = shard_unreserved_budget();
    let permit2 = acquire_reader_fd_permit(1, false).await.ok().unwrap();
    let tight_res = tight_stream
      .install_segment(make_staged_inline_plan(pack), (0, pack_len), permit2)
      .await;
    drop(tight_stream);
    let tight_after = shard_unreserved_budget();
    release_shard_pin(pin);
    assert!(
      matches!(tight_res, Err(DirectStepError::FallbackPreEmit)),
      "tight staged inline must fall back pre-emission"
    );
    assert_eq!(
      tight_after, tight_before,
      "fallback must leak 0 ShardBudget"
    );
  }

  /// Exercises staged `install_inline_segment` slicing through `DirectPackParallel` on a real
  /// shard thread (`> 2 * window_bytes` inline plan -> multiple bounded slabs, exact wire bytes,
  /// zero budget leak, and pre-emission tight-budget fallback).
  async fn assert_staged_inline_slicing_on_shard(
    disk: slates_store::owner::StoreHandle,
    pack_root: slates_vcs::ContentId,
    identity: slates_store::staging::Identity,
    pack: &[u8],
    window_bytes: usize,
  ) {
    use core::num::NonZeroUsize;
    let pack_len = to_u64(pack.len());
    let cap = NonZeroUsize::new(995);
    let head = b"0008NAK\n".to_vec();
    let max_slab_wire = head.len()
      + framed_range_wire_len((0, to_u64(window_bytes).min(pack_len), pack_len), cap).unwrap()
      + DIRECT_FLUSH_PKT.len();
    let happy_stream = make_staged_inline_stream(
      disk.clone(),
      pack_root,
      identity,
      pack_len,
      window_bytes,
      cap,
      head.clone(),
    );
    assert_staged_inline_happy_slicing(happy_stream, pack, cap, &head, max_slab_wire).await;
    let tight_stream =
      make_staged_inline_stream(disk, pack_root, identity, pack_len, window_bytes, cap, head);
    assert_staged_inline_tight_fallback(tight_stream, pack, window_bytes).await;
  }

  /// W13.2-A1 R1 (5c): On a real store-backed Away pack daemon (`~800 KiB` pack > `3 * 256 KiB`
  /// windows), Do (1) fetch via protocol v0 `Framing::Raw` (no side-band), (2) fetch via protocol
  /// v0 `Framing::Band { data: 995 }` (`side-band`), and (3) drive staged `install_inline_segment`
  /// slicing through `DirectPackParallel`. Expect: (1) & (2) increment `DIRECT_PACK_PARALLEL_BYTES`,
  /// match `fixed_reply_len()`, and pass round-trip `pktline::read`/`sideband::demux`; (3) slices
  /// staged inline packs into bounded `<= window_bytes` slabs with zero budget leak and clean
  /// pre-emission fallback.
  #[test]
  fn w13_2_a1_direct_pack_raw_band995_and_staged_inline_slicing() {
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use core::num::NonZeroUsize;
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    let (_store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a1-raw-b995", 8, 100_000);
    let raw_req = v0_fetch_req(commit_id, "ofs-delta no-progress");
    let band995_req = v0_fetch_req(commit_id, "side-band ofs-delta no-progress");
    let pack_for_inline = expected_pack.clone();

    let (raw_fixed, raw_wire, raw_delta, b995_fixed, b995_wire, b995_delta) =
      crate::test_store::run_on_first(
        &daemon,
        move || async move {
          let _fd_scope = ScopedTestFdCounter::install(&TEST_FDS);
          let (record, disk, pack_root, identity, window_bytes) = crate::state::with_state(|s| {
            let record = s
              .db
              .partition()
              .repositories()
              .repository(repo_id)
              .cloned()
              .expect("repo");
            let disk = s.vcs_disk.clone().expect("vcs_disk");
            let (pack_root, _) = s
              .vcs_stores
              .git_ref(repo_id)
              .and_then(|(_, g)| g.repository.single_pack())
              .expect("single pack");
            let content = s.vcs_stores.content().unwrap();
            let id = content.object_identity(&pack_root);
            (record, disk, pack_root, id.0, content.window())
          })
          .unwrap();
          let owner = crate::git_push::tests::owner();
          let start = Start {
            repository: &record,
            principal: &owner,
            service: Service::UploadPack,
            version: Version::V0,
            advertise: false,
            allow_fixed_reply: true,
          };
          let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);

          let p0 = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
          let (raw_fixed, raw_wire, raw_res) =
            drive_upload_reply_into(&mut services, &start, &raw_req).await;
          let p1 = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
          assert_eq!(raw_res, Ok(()));

          let (b995_fixed, b995_wire, b995_res) =
            drive_upload_reply_into(&mut services, &start, &band995_req).await;
          let p2 = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
          assert_eq!(b995_res, Ok(()));

          assert_staged_inline_slicing_on_shard(
            disk,
            pack_root,
            identity,
            &pack_for_inline,
            window_bytes,
          )
          .await;

          (
            raw_fixed,
            raw_wire,
            p1.saturating_sub(p0),
            b995_fixed,
            b995_wire,
            p2.saturating_sub(p1),
          )
        },
        std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
      );
    daemon.stop();

    let pack_len_u64 = u64::try_from(expected_pack.len()).unwrap();
    assert_eq!(raw_fixed, Some(u64::try_from(raw_wire.len()).unwrap()));
    assert!(raw_delta >= pack_len_u64, "Raw must hit DirectPackParallel");
    assert_eq!(&raw_wire[..8], b"0008NAK\n");
    assert_eq!(&raw_wire[8..], expected_pack.as_slice());

    assert_eq!(b995_fixed, Some(u64::try_from(b995_wire.len()).unwrap()));
    assert!(
      b995_delta >= pack_len_u64,
      "Band(995) must hit DirectPackParallel"
    );
    assert_eq!(&b995_wire[..8], b"0008NAK\n");
    verify_roundtrip_sideband_demux(&b995_wire[8..], &expected_pack, NonZeroUsize::new(995));
  }

  /// Drains `state.store` (including pool growth headroom) so `state.store.reserve(n)` fails for
  /// every `n > keep_bytes`, returning the total reserved bytes to pass to [`release_shard_pin`].
  fn pin_shard_reserve_room_to(keep_bytes: u64) -> u64 {
    crate::state::with_state(|s| {
      let mut held = 0u64;
      loop {
        let avail = s.store.admittable();
        if avail == 0 || s.store.grow(avail).is_err() {
          break;
        }
        held = held.saturating_add(avail);
      }
      let give = keep_bytes.min(held);
      if give > 0 {
        s.store
          .budget
          .release(slates_mem::budget::Reservation { bytes: give });
        held = held.saturating_sub(give);
      }
      held
    })
    .unwrap()
  }

  /// Exercises `prepare_wave_buckets_and_budget` shrinking to `single_buckets` + awaiting
  /// `acquire_direct_budget` on a `PIECE_BYTES` extent, proving extra wave FD permits drop
  /// strictly BEFORE parking on the budget wait.
  async fn assert_piece_budget_wait_drops_extra_fds_before_parking(
    stream: &mut DirectPackParallel,
    fd_counter: &'static crate::vcs_store::parallel_read::PaddedAtomicUsize,
  ) {
    use crate::vcs_store::parallel_read::FdPermitBatch;
    use core::sync::atomic::Ordering;
    let piece_wave = stream.pop_wave_extents(true);
    assert!(!piece_wave.is_empty());
    let mut extra_permits = Some(FdPermitBatch::try_acquire_up_to(3, 16));
    assert_eq!(extra_permits.as_ref().map_or(0, FdPermitBatch::count), 3);
    assert_eq!(fd_counter.load(Ordering::Acquire), 4);
    let zero_pin = pin_shard_reserve_room_to(0);
    let mut prep_fut =
      Box::pin(stream.prepare_wave_buckets_and_budget(piece_wave, 4, &mut extra_permits));
    let first_poll =
      core::future::poll_fn(|cx| core::task::Poll::Ready(prep_fut.as_mut().poll(cx))).await;
    assert!(first_poll.is_pending(), "0-budget PIECE_BYTES must park");
    assert_eq!(
      fd_counter.load(Ordering::Acquire),
      1,
      "extra wave FD permits must drop BEFORE awaiting acquire_direct_budget"
    );
    release_shard_pin(zero_pin);
    let ready = prep_fut.await.ok().expect("budget wait wakes");
    assert!(matches!(ready, WavePrep::Ready { .. }));
  }

  /// W13.2-A1 R2 [P2]+[P3]: Do run `DirectPackParallel::prepare_wave_buckets_and_budget` on Wave
  /// 2+ (`emitted_any == true`) under isolated `ScopedTestFdCounter` when (1) budget rejects a
  /// multi-extent wave of `> PIECE_BYTES` extents, then `replan_remaining_for_budget` runs after
  /// budget oscillates back wide, and (2) budget is 0 on a `PIECE_BYTES` extent so
  /// `acquire_direct_budget(..., true).await` parks. Expect: (1) extra FD permits drop to 0 BEFORE
  /// `ReplanFrom` and `max_extent_bytes` strictly shrinks by `>= PIECE_BYTES` despite wide
  /// budget; (2) extra FD permits drop to 0 BEFORE `acquire_direct_budget` parks, with 0 FD/budget
  /// leaks.
  #[test]
  fn w13_2_a1_wave2_budget_shrink_drops_extra_fd_permits_and_replan_converges() {
    use crate::vcs_store::parallel_read::{FdPermitBatch, PaddedAtomicUsize, ScopedTestFdCounter};
    use core::num::NonZeroUsize;
    use core::sync::atomic::Ordering;
    static SHRINK_TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    let (_store_dir, daemon, repo_id, _commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a1-fd-shrink", 16, 100_000);
    let pack_len = to_u64(expected_pack.len());
    let piece = slates_store::store::PIECE_BYTES;

    let (replan_fd_count, shrunk_cap, fds_after) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&SHRINK_TEST_FDS);
        let (disk, pack_root, identity, window_bytes) = crate::state::with_state(|s| {
          let disk = s.vcs_disk.clone().expect("vcs_disk");
          let (pack_root, _) = s
            .vcs_stores
            .git_ref(repo_id)
            .and_then(|(_, g)| g.repository.single_pack())
            .expect("single pack");
          let content = s.vcs_stores.content().unwrap();
          let id = content.object_identity(&pack_root);
          (disk, pack_root, id.0, content.window())
        })
        .unwrap();
        let initial_cap = piece * 2;
        let mut stream = make_staged_inline_stream(
          disk,
          pack_root,
          identity,
          pack_len,
          window_bytes,
          NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA),
          Vec::new(),
        );
        stream.max_extent_bytes = initial_cap;
        stream.emitted_any = true;
        stream.plan_next_segment().await.ok().expect("plan segment");
        let wave = stream.pop_wave_extents(true);
        let mut permits = Some(FdPermitBatch::try_acquire_up_to(3, 16));
        let pin = pin_shard_reserve_room_to(to_u64(piece));
        let prep = stream
          .prepare_wave_buckets_and_budget(wave, 4, &mut permits)
          .await
          .ok()
          .expect("replan outcome");
        let replan_fd_count = SHRINK_TEST_FDS.load(Ordering::Acquire);
        assert!(permits.is_none(), "permits must be None before ReplanFrom");
        // Restore wide budget before replanning (simulating oscillating pressure): cap must STILL
        // shrink strictly below `failed_extent_bytes` down to `PIECE_BYTES`.
        release_shard_pin(pin);
        let WavePrep::ReplanFrom {
          rewind_offset,
          failed_extent_bytes,
        } = prep
        else {
          panic!("expected WavePrep::ReplanFrom on > PIECE_BYTES extent");
        };
        stream
          .replan_remaining_for_budget(rewind_offset, failed_extent_bytes)
          .await
          .ok()
          .expect("replan to smaller cap");
        let shrunk_cap = stream.max_extent_bytes;
        assert_piece_budget_wait_drops_extra_fds_before_parking(&mut stream, &SHRINK_TEST_FDS)
          .await;
        drop(stream);
        (
          replan_fd_count,
          shrunk_cap,
          SHRINK_TEST_FDS.load(Ordering::Acquire),
        )
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    daemon.stop();

    assert_eq!(
      replan_fd_count, 1,
      "only self.reader's 1 FD permit may remain when returning ReplanFrom"
    );
    assert_eq!(
      shrunk_cap, piece,
      "replan must monotonically shrink 2*PIECE_BYTES -> PIECE_BYTES even if budget spikes wide"
    );
    assert_eq!(fds_after, 0, "must leak 0 isolated test FD permits");
  }

  /// Helper: waits up to `OBSERVE_BUDGET_NS / 2` polling `state::with_state` for cancelled
  /// `BulkPool` helpers to finish settling and reclaim deferred `ShardBudget`.
  async fn wait_for_budget_settle(expected_unreserved: u64) -> u64 {
    let wait_cap = crate::daemon::OBSERVE_BUDGET_NS / 2;
    let started = slates_rt::futures::now_ns();
    let mut now = shard_unreserved_budget();
    while now < expected_unreserved
      && slates_rt::futures::now_ns().saturating_sub(started) < wait_cap
    {
      slates_rt::futures::yield_now().await;
      now = shard_unreserved_budget();
    }
    now
  }

  /// Verifies Wave `N` and Wave `N+1` both hold real positive live charges while their summed
  /// live `ShardBudget` delta stays strictly `<= budget_cap` across every slab step.
  fn check_tight_wave_peak(
    (wave_n_live, wave_n1_live, slab0_released): (u64, u64, u64),
    (live_both_waves, peak_live_delta, budget_cap): (u64, u64, u64),
    wave2_launched: bool,
  ) -> bool {
    let basic = slab0_released > 0 && wave_n_live > 0;
    let overlap_charged = !wave2_launched || (wave_n1_live > 0 && live_both_waves > slab0_released);
    let within_cap =
      wave_n_live.saturating_add(wave_n1_live) <= budget_cap && peak_live_delta <= budget_cap;
    basic && overlap_charged && within_cap
  }

  /// Captured observations from the multi-wave `DirectPackParallel` overlap and `ClientGone`
  /// cancellation run.
  struct OverlapCheck {
    workers: usize,
    wave2_launched_before_emit: bool,
    tight_wave_peak_ok: bool,
    tight_pack_wire: Vec<u8>,
    overlap_hits: u64,
    gone_result: Result<bool, crate::vcs_http::Failed>,
    budget_before: u64,
    budget_after: u64,
    fds_after: usize,
  }

  /// Verifies a single-extent (1-wave) `Away` pack streams byte-exact pack bytes through
  /// `DirectPackParallel` without falsely incrementing `PREFETCH_OVERLAP_HITS`.
  fn assert_single_wave_away_pack_does_not_prefetch() {
    let (_tiny_dir, tiny_daemon, tiny_repo, tiny_commit, tiny_pack, _tiny_wins) =
      setup_away_pack_daemon("w13-2-a2-one-wave", 1, 8_192);
    let tiny_req = v2_fetch_req(tiny_commit, true);
    let (tiny_wire, tiny_streams, tiny_overlap) = crate::test_store::run_on_first(
      &tiny_daemon,
      move || async move {
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(tiny_repo)
            .cloned()
            .expect("tiny repo")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let mut ex = services.start(&start).unwrap();
        ex.run_body_bytes(&tiny_req).await.unwrap();
        ex.run_body_end().await.unwrap();
        let mut wire = Vec::new();
        while ex.run_reply(&mut wire).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        let (streams, overlap) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (c(DIRECT_PACK_STREAMS), c(PREFETCH_OVERLAP_HITS))
        })
        .unwrap();
        (wire, streams, overlap)
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    tiny_daemon.stop();
    assert_eq!(extract_v2_pack(&tiny_wire), tiny_pack);
    assert_eq!(tiny_streams, 1, "1-extent pack runs DirectPackParallel");
    assert_eq!(
      tiny_overlap, 0,
      "1-wave pack must NEVER increment PREFETCH_OVERLAP_HITS"
    );
  }

  /// Asserts multi-wave `DirectPackParallel` prefetch overlap launched wave `N+1` before emitting
  /// wave `N` slab 0, respected the half-budget ceiling, and streamed byte-exact pack bytes.
  fn assert_tight_wave_overlap_succeeded(check: &OverlapCheck, expected_pack: &[u8]) {
    if check.workers > 0 {
      assert!(
        check.wave2_launched_before_emit,
        "Wave N+1 must launch asynchronously onto BulkPool strictly before yielding Wave N slab 0"
      );
      assert!(
        check.overlap_hits > 0,
        "genuinely overlapped Wave N+1 must increment PREFETCH_OVERLAP_HITS: {}",
        check.overlap_hits
      );
    }
    assert!(
      check.tight_wave_peak_ok,
      "half-budget Wave N + N+1 must respect active ShardBudget ceiling"
    );
    assert_eq!(
      extract_v2_pack(&check.tight_pack_wire),
      expected_pack,
      "overlapped multi-wave DirectPack must emit byte-exact packfile"
    );
  }

  /// W13.2-A2 Deliverable 3: Proves true half-budget `DirectPackParallel` wave `N+1` overlap and
  /// strict cancellation on `ClientGone`:
  /// 1) A single-extent tiny `Away` pack (1 wave only) emits byte-exact pack bytes with
  ///    `PREFETCH_OVERLAP_HITS == 0` (non-vacuous: never increments when no wave `N+1` exists).
  /// 2) A multi-wave `Away` pack (`~4.8 MiB`) launches wave `N+1` asynchronously onto `BulkPool`
  ///    strictly BEFORE yielding wave `N`'s slab 0 (`stream.pending_wave.is_some()` immediately
  ///    after slab 0 returns!), strictly obeys the `512 KiB` half-pool cap under `TIGHT_BUDGET_CAP`
  ///    (`1 MiB`) so wave `N` + wave `N+1` stay within one clone's half-pool share, and increments
  ///    `PREFETCH_OVERLAP_HITS > 0`.
  /// 3) Live TCP `ClientGone::watching(&server)` mid-overlap cancels wave `N+1` immediately via
  ///    `BatchCancelHandle` returning `503` and leaking `0` `ShardBudget` bytes and `0` FD permits.
  #[test]
  fn direct_pack_prefetch_truly_overlaps_and_cancels_wave_n_plus_1_on_client_gone() {
    use crate::vcs_http::{ClientGone, Exchange as HttpExchange, Failed};
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use core::num::NonZeroUsize;
    use core::sync::atomic::Ordering;
    use slates_http::reply::Status;
    static OVERLAP_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    // (1) Tiny 1-extent pack: must NEVER falsely increment `PREFETCH_OVERLAP_HITS`.
    assert_single_wave_away_pack_does_not_prefetch();

    // (2) Multi-wave pack: genuine async Wave N+1 launch before yielding Wave N + half-budget cap
    //     + live TCP ClientGone cancellation with 0 budget & 0 FD leak.
    let (_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a2-overlap", 48, 100_000);
    let req = v2_fetch_req(commit_id, true);
    let pack_len = to_u64(expected_pack.len());

    let check = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&OVERLAP_FDS);
        let workers = crate::bulk_pool::worker_count();
        let budget_before = shard_unreserved_budget();
        let (disk, pack_root, identity, window_bytes) = crate::state::with_state(|s| {
          let disk = s.vcs_disk.clone().expect("vcs_disk");
          let (pack_root, _) = s
            .vcs_stores
            .git_ref(repo_id)
            .and_then(|(_, g)| g.repository.single_pack())
            .expect("single pack");
          let content = s.vcs_stores.content().unwrap();
          let id = content.object_identity(&pack_root);
          (disk, pack_root, id.0, content.window())
        })
        .unwrap();

        // DirectPackParallel under tight 1 MiB pin: prove Wave N+1 launches strictly before
        // returning Wave N slab 0 while Wave N + Wave N+1 live summed charges stay > 0 and <= the
        // 512 KiB half-pool cap (`derived_wave_budget_cap(TIGHT_BUDGET_CAP)`).
        /// Shape: 1 MiB tight shard budget ceiling verifying half-budget Wave N + N+1 capping.
        const TIGHT_BUDGET_CAP: u64 = 1 << 20;
        let pin = pin_shard_admittable_to(TIGHT_BUDGET_CAP);
        let committed_at_pin = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let mut stream = make_staged_inline_stream(
          disk,
          pack_root,
          identity,
          pack_len,
          window_bytes,
          NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA),
          b"000dpackfile\n".to_vec(),
        );
        stream.max_extent_bytes = budget_capped_extent_bytes(
          slates_store::store::PIECE_BYTES * 4,
          TIGHT_BUDGET_CAP,
          b"000dpackfile\n".len(),
          NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA),
        )
        .expect("tight budget extent cap");
        stream.plan_next_segment().await.ok().expect("plan segment");
        let first = stream.next_slab().await.ok().expect("wave 1 slab 0");
        let wave2_launched_before_emit = stream.pending_wave.is_some();
        let committed_both_waves =
          crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let live_both_waves = committed_both_waves.saturating_sub(committed_at_pin);
        let wave_n_live = to_u64(first.bytes.len()).saturating_add(stream.ready_held_bytes());
        let wave_n1_live = stream.pending_wave.as_ref().map_or(0_u64, |pending| {
          pending.retained_per_bucket.iter().copied().sum::<u64>()
        });
        let mut peak_live_delta = live_both_waves;
        let mut tight_pack_wire = first.bytes;
        let mut more = first.more;
        drop(first._budget);
        let committed_after_slab0 =
          crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let slab0_released = committed_both_waves.saturating_sub(committed_after_slab0);
        while more {
          let step = stream.next_slab().await.ok().expect("next slab");
          let cur_live = crate::state::with_state(|s| s.store.budget.committed())
            .unwrap()
            .saturating_sub(committed_at_pin);
          peak_live_delta = peak_live_delta.max(cur_live);
          tight_pack_wire.extend_from_slice(&step.bytes);
          more = step.more;
          drop(step._budget);
        }
        drop(stream);
        let clone_share_cap = derived_wave_budget_cap(TIGHT_BUDGET_CAP).get();
        let tight_wave_peak_ok = check_tight_wave_peak(
          (wave_n_live, wave_n1_live, slab0_released),
          (live_both_waves, peak_live_delta, clone_share_cap),
          wave2_launched_before_emit,
        );
        release_shard_pin(pin);
        let overlap_hits =
          crate::state::with_state(|s| s.refusals.get(PREFETCH_OVERLAP_HITS).copied().unwrap_or(0))
            .unwrap();

        // Live HTTP Upload with TCP ClientGone mid-overlap cancels Wave N+1 cleanly (503, 0 leak).
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let mut ex = services.start(&start).unwrap();
        HttpExchange::body(&mut ex, &req).await.unwrap();
        HttpExchange::body_end(&mut ex, ClientGone::never())
          .await
          .unwrap();
        let mut scratch = Vec::new();
        let more_after_slab0 =
          HttpExchange::reply_into(&mut ex, &mut scratch, ClientGone::never(), |_| {})
            .await
            .unwrap();
        assert!(more_after_slab0, "multi-wave pack has remaining slabs");

        let (client, server) = loopback_tcp_pair().await;
        drop(client);
        let wait_cap = crate::daemon::OBSERVE_BUDGET_NS / 2;
        assert_eq!(
          slates_rt::futures::within(wait_cap, ClientGone::watching(&server).gone()).await,
          Ok(Some(())),
          "TCP peer FIN observed"
        );
        let gone_result =
          HttpExchange::reply_into(&mut ex, &mut scratch, ClientGone::watching(&server), |_| {})
            .await;
        drop(ex);
        let budget_after = wait_for_budget_settle(budget_before).await;
        let fds_after = OVERLAP_FDS.load(Ordering::Acquire);

        OverlapCheck {
          workers,
          wave2_launched_before_emit,
          tight_wave_peak_ok,
          tight_pack_wire,
          overlap_hits,
          gone_result,
          budget_before,
          budget_after,
          fds_after,
        }
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS.saturating_mul(2)),
    );
    daemon.stop();

    assert_tight_wave_overlap_succeeded(&check, &expected_pack);
    assert_eq!(
      check.gone_result,
      Err(Failed(Status::SERVICE_UNAVAILABLE)),
      "ClientGone mid-overlap must cancel Wave N+1 with 503"
    );
    assert_eq!(
      check.budget_after, check.budget_before,
      "ClientGone cancellation of Wave N+1 must leak 0 ShardBudget bytes"
    );
    assert_eq!(
      check.fds_after, 0,
      "ClientGone cancellation of Wave N+1 must leak 0 cloned FD permits"
    );
  }

  /// W13.2-A2 P3 #4: Do fill ONLY the shard's own ledger (`state.store.budget.admittable() == 0`)
  /// while the shared pool still has claimable room (`state.store.admittable() > 0`), then run an
  /// unfiltered single-pack V2 clone over a landed Away pack. Expect: `DirectPackParallel` still
  /// fires (`DIRECT_PACK_PARALLEL_BYTES >= expected_pack.len()`), latches exact `Content-Length`,
  /// matches `expected_pack`, and leaks zero `ShardBudget` bytes.
  #[test]
  fn w13_2_a2_direct_pack_parallel_fires_while_shards_own_ledger_is_full() {
    let (_store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a2-direct-full-ledger", 12, 100_000);
    let req = v2_fetch_req(commit_id, true);

    let (own, with_pool, run) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);

        let (held, own, with_pool) = crate::state::with_state(|s| {
          let free = s.store.budget.admittable();
          s.store.grow(free).expect("fill shard own ledger");
          (free, s.store.budget.admittable(), s.store.admittable())
        })
        .unwrap();
        let before = crate::state::with_state(|s| {
          s.store
            .admittable()
            .saturating_add(s.store.budget.retained())
        })
        .unwrap();
        let par_before = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let (fixed_len, wire, result) = drive_upload_reply_into(&mut services, &start, &req).await;
        let par_after = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
        let after = crate::state::with_state(|s| {
          s.store
            .admittable()
            .saturating_add(s.store.budget.retained())
        })
        .unwrap();
        release_shard_pin(held);

        (
          own,
          with_pool,
          TightBudgetRun {
            result,
            fixed_len,
            wire,
            parallel_delta: par_after.saturating_sub(par_before),
            leaked_budget: before != after,
          },
        )
      },
      std::time::Duration::from_secs(120),
    );
    daemon.stop();

    assert_eq!(own, 0, "the shard's own ledger must hold nothing free");
    assert!(with_pool > 0, "the shared pool must still have room");
    assert_tight_budget_run_succeeded(&run, &expected_pack, "full-own-ledger direct clone");
    assert!(
      run.parallel_delta >= to_u64(expected_pack.len()),
      "DirectPackParallel must fire while shared pool has room: delta={} pack={}",
      run.parallel_delta,
      expected_pack.len()
    );
  }

  /// Leaves both shards with `0` own free bytes and `pool_left` free bytes in the shared pool,
  /// returning `(shard_1_own_free, shard_1_total_admittable)`.
  fn pin_two_shards_shared_pool(daemon: &crate::Daemon, pool_left: u64) -> (u64, u64) {
    crate::daemon::observe_at(daemon, 0, |s| {
      let own = s.store.budget.admittable();
      s.store.grow(own).expect("fill shard 0 own ledger");
    });
    crate::daemon::observe_at(daemon, 1, move |s| {
      let all = s.store.admittable();
      s.store.grow(all).expect("claim whole shared pool");
      s.store
        .budget
        .release(slates_mem::budget::Reservation { bytes: pool_left });
      s.store.release_idle();
      let own = s.store.budget.admittable();
      s.store.grow(own).expect("fill shard 1 own ledger");
      (s.store.budget.admittable(), s.store.admittable())
    })
  }

  /// Outcome returned by a stalled `DirectPackParallel` clone task on Shard 0.
  struct StalledCloneOutcome {
    fixed_len: Option<u64>,
    wire: Vec<u8>,
    status: Result<(), String>,
    parallel_bytes: u64,
  }

  /// Signals `stalled` and yields cooperatively until `go_on` is set.
  async fn wait_while_stalled(
    stalled: &'static core::sync::atomic::AtomicBool,
    go_on: &'static core::sync::atomic::AtomicBool,
  ) {
    use core::sync::atomic::Ordering;
    stalled.store(true, Ordering::Release);
    while !go_on.load(Ordering::Acquire) {
      let _ = slates_rt::futures::sleep(1_000_000).await;
    }
  }

  /// Drives one V2 `DirectPackParallel` clone on Shard 0, pausing on `go_on` as soon as the first
  /// parallel bytes are produced and signaling `stalled`.
  async fn drive_stalled_direct_clone(
    repo_id: RepositoryId,
    req: Vec<u8>,
    stalled: &'static core::sync::atomic::AtomicBool,
    go_on: &'static core::sync::atomic::AtomicBool,
  ) -> StalledCloneOutcome {
    use crate::vcs_http::{ClientGone, Exchange as HttpExchange};
    let record = crate::state::with_state(|s| {
      s.db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .expect("repo")
    })
    .unwrap();
    let owner = crate::git_push::tests::owner();
    let start = Start {
      repository: &record,
      principal: &owner,
      service: Service::UploadPack,
      version: Version::V2,
      advertise: false,
      allow_fixed_reply: true,
    };
    let parallel_before = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
    let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
    let mut ex = services.start(&start).unwrap();
    HttpExchange::body(&mut ex, &req).await.unwrap();
    HttpExchange::body_end(&mut ex, ClientGone::never())
      .await
      .unwrap();
    let fixed_len = HttpExchange::fixed_reply_len(&ex);
    let (mut wire, mut scratch) = (Vec::new(), Vec::new());
    let mut status = Ok(());
    let mut armed = true;
    loop {
      match HttpExchange::reply_into(&mut ex, &mut scratch, ClientGone::never(), |chunk| {
        wire.extend_from_slice(chunk);
      })
      .await
      {
        Ok(true) => {
          if armed && shard_counter(DIRECT_PACK_PARALLEL_BYTES) > parallel_before {
            armed = false;
            wait_while_stalled(stalled, go_on).await;
          }
        }
        Ok(false) => break,
        Err(err) => {
          status = Err(format!("{err:?}"));
          break;
        }
      }
    }
    drop(ex);
    let parallel_bytes = shard_counter(DIRECT_PACK_PARALLEL_BYTES).saturating_sub(parallel_before);
    StalledCloneOutcome {
      fixed_len,
      wire,
      status,
      parallel_bytes,
    }
  }

  /// W13.2-A2 P3 regression (`rev_v3_f`): Do leave both shards with `0` own free bytes and `2 MiB`
  /// in the shared pool, start one `DirectPackParallel` clone on Shard 0, and stall the client
  /// right after Wave 1 starts emitting. Expect: Shard 0's combined Wave `N` + Wave `N+1` stays
  /// within half the shared pool so Shard 1 still admits a `512 KiB` reservation while Shard 0 is
  /// stalled, and Shard 0's clone finishes byte-exact once resumed.
  #[test]
  fn stalled_direct_pack_parallel_on_shard_0_leaves_shared_pool_room_for_shard_1() {
    use core::sync::atomic::{AtomicBool, Ordering};
    /// Shape: 2 MiB shared pool left between two shards (`8 * 256 KiB` extents).
    const POOL_LEFT: u64 = 2 << 20;
    /// Shape: 512 KiB peer reservation (`1/4` of `POOL_LEFT`) Shard 1 must still admit.
    const PEER_RESERVE: u64 = 512 << 10;
    let (_store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_on_daemon(
        crate::test_store::audit_daemon_of_stored(2),
        "w13-2-a2-stalled-two-shards",
        24,
        100_000,
      );
    let req = v2_fetch_req(commit_id, true);
    let room_before = pin_two_shards_shared_pool(&daemon, POOL_LEFT);
    let stalled: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let go_on: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_at(&daemon, 0, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let outcome = drive_stalled_direct_clone(repo_id, req, stalled, go_on).await;
        let _ = tx.send(outcome);
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !stalled.load(Ordering::Acquire) && std::time::Instant::now() < until {
      std::thread::yield_now();
    }
    let was_stalled = stalled.load(Ordering::Acquire);
    let (room_while_stalled, peer_admitted) = crate::daemon::observe_at(&daemon, 1, |s| {
      let room = s.store.admittable();
      let admitted = s
        .store
        .reserve(PEER_RESERVE)
        .map(|held| s.store.budget.release(held))
        .is_ok();
      (room, admitted)
    });
    go_on.store(true, Ordering::Release);
    let outcome = rx
      .recv_timeout(std::time::Duration::from_secs(60))
      .expect("stalled Shard 0 clone finished");
    daemon.stop();

    assert!(was_stalled, "Shard 0 clone must reach stalled state");
    assert!(
      room_before.1 >= 1 << 20,
      "shared pool must start with room: {room_before:?}"
    );
    assert!(
      peer_admitted,
      "one stalled DirectPackParallel clone on Shard 0 left Shard 1 only {room_while_stalled} of {} bytes",
      room_before.1
    );
    assert_eq!(
      outcome.status,
      Ok(()),
      "resumed clone must complete cleanly"
    );
    assert_eq!(
      outcome.fixed_len,
      Some(to_u64(outcome.wire.len())),
      "Content-Length must match delivered bytes"
    );
    assert!(
      outcome.parallel_bytes > 0,
      "DirectPackParallel must have fired on Shard 0"
    );
    assert_eq!(
      extract_v2_pack(&outcome.wire),
      expected_pack,
      "resumed clone must be byte-exact"
    );
  }

  /// Observations from one framing mode run comparing `DirectPackParallel` (L1 64 KiB scratch +
  /// recycled wave slabs) against the serial `Answer::write_within` oracle.
  struct FramingModeResult {
    label: &'static str,
    fixed_len: Option<u64>,
    parallel_wire: Vec<u8>,
    oracle_wire: Vec<u8>,
    l1_bytes: u64,
    recycled_slabs: u64,
    budget_leaked: u64,
    fds_after: usize,
  }

  /// Runs one Git fetch request through both `DirectPackParallel` (`reply_into` with recycled
  /// slabs under a bounded `2 MiB` pin forcing multi-wave execution) and the independent serial
  /// `Answer::write_within` oracle (by saturating the isolated FD counter pre-emission).
  async fn run_l1_recycled_vs_oracle_mode(
    services: &mut UploadServices<ShardStores>,
    record: &slates_db::catalog::RepositoryRecord,
    (label, version, req): (&'static str, Version, &[u8]),
    fd_counter: &'static crate::vcs_store::parallel_read::PaddedAtomicUsize,
  ) -> FramingModeResult {
    use crate::vcs_store::parallel_read::FdPermitBatch;
    use core::sync::atomic::Ordering;
    let owner = crate::git_push::tests::owner();
    let start = Start {
      repository: record,
      principal: &owner,
      service: Service::UploadPack,
      version,
      advertise: false,
      allow_fixed_reply: true,
    };
    let budget_before = shard_unreserved_budget();
    /// Shape: 2 MiB shard pin forcing `>= 6` waves over a `4.8 MiB` pack so Waves `2..K` recycle.
    const MULTI_WAVE_PIN: u64 = 2 << 20;
    let pin = pin_shard_admittable_to(MULTI_WAVE_PIN);
    let l1_before = shard_counter(DIRECT_PACK_L1_FRAMED_BYTES);
    let recycled_before = shard_counter(DIRECT_PACK_RECYCLED_SLABS);
    let (fixed_len, parallel_wire, parallel_res) =
      drive_upload_reply_into(services, &start, req).await;
    assert_eq!(parallel_res, Ok(()), "{label}: DirectPackParallel failed");
    let l1_bytes = shard_counter(DIRECT_PACK_L1_FRAMED_BYTES).saturating_sub(l1_before);
    let recycled_slabs = shard_counter(DIRECT_PACK_RECYCLED_SLABS).saturating_sub(recycled_before);
    release_shard_pin(pin);
    let budget_after = shard_unreserved_budget();
    let fds_after = fd_counter.load(Ordering::Acquire);

    // Saturate the isolated FD ceiling so `DirectPackParallel` declines pre-emission and runs
    // the independent serial `Answer::write_within` oracle on the exact same request.
    let ceiling = direct_fd_ceiling(crate::bulk_pool::worker_count());
    let held_fds = FdPermitBatch::try_acquire_up_to(ceiling, ceiling);
    let l1_oracle_before = shard_counter(DIRECT_PACK_L1_FRAMED_BYTES);
    let (_, oracle_wire, oracle_res) = drive_upload_reply_into(services, &start, req).await;
    assert_eq!(oracle_res, Ok(()), "{label}: serial oracle failed");
    assert_eq!(
      shard_counter(DIRECT_PACK_L1_FRAMED_BYTES),
      l1_oracle_before,
      "{label}: serial oracle must NOT hit DirectPackParallel"
    );
    drop(held_fds);

    FramingModeResult {
      label,
      fixed_len,
      parallel_wire,
      oracle_wire,
      l1_bytes,
      recycled_slabs,
      budget_leaked: budget_before.saturating_sub(budget_after),
      fds_after,
    }
  }

  /// W13.2-A3a: Do stream a multi-wave Away packfile (`~4.8 MiB`) through `DirectPackParallel`
  /// across ALL four Git framing modes (`V2`, `Band(65515)`, `Band(995)`, `Raw`) and compare
  /// against the serial `Answer::write_within` oracle. Expect: byte-for-byte parity across every
  /// mode, exact `Content-Length`, `direct_pack_l1_framed_bytes >= pack.len()`,
  /// `direct_pack_recycled_slabs > 0`, Wave 1 ramp below steady waves, and `0` budget/FD leaks.
  #[test]
  fn direct_pack_l1_recycled_framing_matches_answer_write_within_all_modes() {
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use core::num::NonZeroUsize;
    static MODE_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

    // Verify R3 Wave 1 ramp sizing sits strictly below a full steady multi-extent wave on M5 Max.
    let max_ext = slates_mem::large::floor().saturating_mul(crate::bulk_pool::INBOX_SLOTS);
    let wave1_m5 = derived_direct_wave1_bytes(
      13,
      max_ext,
      NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA),
    )
    .get();
    assert!(
      wave1_m5 < to_u64(max_ext).saturating_mul(13),
      "Wave 1 ramp ({wave1_m5}) must stay strictly below 13-worker steady wave"
    );

    let (_store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w13-2-a3a-l1-recycled-modes", 48, 100_000);
    let pack_len_u64 = to_u64(expected_pack.len());
    let reqs = [
      ("V2", Version::V2, v2_fetch_req(commit_id, true)),
      (
        "Band(65515)",
        Version::V0,
        v0_fetch_req(commit_id, "side-band-64k ofs-delta no-progress"),
      ),
      (
        "Band(995)",
        Version::V0,
        v0_fetch_req(commit_id, "side-band ofs-delta no-progress"),
      ),
      (
        "Raw",
        Version::V0,
        v0_fetch_req(commit_id, "ofs-delta no-progress"),
      ),
    ];

    let results = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&MODE_FDS);
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo")
        })
        .unwrap();
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
        let mut out = Vec::with_capacity(reqs.len());
        for (label, version, req) in &reqs {
          out.push(
            run_l1_recycled_vs_oracle_mode(
              &mut services,
              &record,
              (label, *version, req),
              &MODE_FDS,
            )
            .await,
          );
        }
        out
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );
    daemon.stop();

    for res in results {
      assert_eq!(
        res.fixed_len,
        Some(to_u64(res.parallel_wire.len())),
        "{}: fixed_reply_len mismatch",
        res.label
      );
      assert_eq!(
        res.parallel_wire, res.oracle_wire,
        "{}: L1 recycled framing must match Answer::write_within byte-for-byte",
        res.label
      );
      assert!(
        res.l1_bytes >= pack_len_u64,
        "{}: DIRECT_PACK_L1_FRAMED_BYTES must cover full pack (got {} < {pack_len_u64})",
        res.label,
        res.l1_bytes
      );
      assert!(
        res.recycled_slabs > 0,
        "{}: DIRECT_PACK_RECYCLED_SLABS must be > 0 across multi-wave run",
        res.label
      );
      assert_eq!(res.budget_leaked, 0, "{}: 0 ShardBudget leak", res.label);
      assert_eq!(res.fds_after, 0, "{}: 0 FD permit leak", res.label);
    }
  }

  /// Opens a `DirectPackParallel` stream configured with `PIECE_BYTES` extents and plans its
  /// initial segment so multi-bucket overlapped waves always leave `remaining_extents` non-empty
  /// across every host worker count.
  async fn open_piece_direct_stream(repo_id: RepositoryId, pack_len: u64) -> DirectPackParallel {
    use core::num::NonZeroUsize;
    let (disk, pack_root, identity, window_bytes) = crate::state::with_state(|s| {
      let disk = s.vcs_disk.clone().expect("vcs_disk");
      let (pack_root, _) = s
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack())
        .expect("single pack");
      let content = s.vcs_stores.content().unwrap();
      let id = content.object_identity(&pack_root);
      (disk, pack_root, id.0, content.window())
    })
    .unwrap();
    let mut stream = make_staged_inline_stream(
      disk,
      pack_root,
      identity,
      pack_len,
      window_bytes,
      NonZeroUsize::new(slates_git::sideband::MAX_BAND_DATA),
      b"000dpackfile\n".to_vec(),
    );
    stream.max_extent_bytes = slates_store::store::PIECE_BYTES;
    stream.plan_next_segment().await.ok().expect("plan segment");
    stream
  }

  /// Waits cooperatively until `fd_counter <= target_max` (or a bounded safety deadline expires)
  /// WITHOUT polling any stalled stream's `InFlight` overlapped wave future.
  async fn wait_fd_count_at_most(
    fd_counter: &'static crate::vcs_store::parallel_read::PaddedAtomicUsize,
    target_max: usize,
  ) -> usize {
    use core::sync::atomic::Ordering;
    /// Shape: 2 s safety deadline so a stuck FD fails cleanly instead of hanging.
    const WAIT_DEADLINE_NS: u64 = 2_000_000_000;
    /// Shape: 5 ms cooperative check slice while background `BulkPool` helpers finish.
    const CHECK_SLICE_NS: u64 = 5_000_000;
    let started = slates_rt::futures::now_ns();
    loop {
      let held = fd_counter.load(Ordering::Acquire);
      if held <= target_max
        || slates_rt::futures::now_ns().saturating_sub(started) >= WAIT_DEADLINE_NS
      {
        return held;
      }
      let _ = slates_rt::futures::sleep(CHECK_SLICE_NS).await;
    }
  }

  /// Starts one `DirectPackParallel` clone, emits exactly its first slab (which launches Wave 2
  /// overlapped onto `BulkPool` while extents remain), and stalls WITHOUT polling `pending_wave`.
  async fn start_unpolled_stalled_direct_stream(
    repo_id: RepositoryId,
    pack_len: u64,
  ) -> (DirectPackParallel, Vec<u8>, bool) {
    let mut stream = open_piece_direct_stream(repo_id, pack_len).await;
    let first = stream.next_slab().await.ok().expect("wave 1 slab");
    assert!(
      !stream.remaining_extents.is_empty(),
      "stalled stream must still have remaining extents after Wave 2 launch"
    );
    if crate::bulk_pool::worker_count() >= 1 {
      assert!(
        stream.pending_wave.is_some(),
        "stalled stream must have launched an overlapped Wave 2"
      );
    }
    let more = first.more;
    let wire = first.bytes;
    drop(first._budget);
    (stream, wire, more)
  }

  /// Resumes a stalled `DirectPackParallel` stream to completion while recycling sent slabs.
  async fn drain_resumed_direct_stream(
    stream: &mut DirectPackParallel,
    wire: &mut Vec<u8>,
    mut more: bool,
  ) {
    while more {
      let step = stream.next_slab().await.ok().expect("resumed drain slab");
      wire.extend_from_slice(&step.bytes);
      more = step.more;
      let buf = step.bytes;
      drop(step._budget);
      if more {
        stream.recycle_slab(buf);
      }
    }
  }

  /// Drives a live healthy `Upload<ShardStores>` clone through `HttpExchange::reply_into` and
  /// asserts it runs fully in parallel (`DIRECT_PACK_PARALLEL_BYTES >= pack_len`) and byte-exact.
  async fn assert_healthy_clone_streams_parallel(
    repo_id: RepositoryId,
    commit_id: ObjectId,
    expected_pack: &[u8],
  ) {
    let record = crate::state::with_state(|s| {
      s.db
        .partition()
        .repositories()
        .repository(repo_id)
        .cloned()
        .expect("repo")
    })
    .unwrap();
    let owner = crate::git_push::tests::owner();
    let start = Start {
      repository: &record,
      principal: &owner,
      service: Service::UploadPack,
      version: Version::V2,
      advertise: false,
      allow_fixed_reply: true,
    };
    let req = v2_fetch_req(commit_id, true);
    let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
    let par_before = shard_counter(DIRECT_PACK_PARALLEL_BYTES);
    let (fixed_len, wire, res) = drive_upload_reply_into(&mut services, &start, &req).await;
    let par_bytes = shard_counter(DIRECT_PACK_PARALLEL_BYTES).saturating_sub(par_before);
    assert_eq!(res, Ok(()), "healthy clone must succeed");
    assert_eq!(
      fixed_len,
      Some(to_u64(wire.len())),
      "healthy clone Content-Length mismatch"
    );
    assert!(
      par_bytes >= to_u64(expected_pack.len()),
      "two stalled clones starved healthy clone: {par_bytes} of {} bytes in parallel",
      expected_pack.len()
    );
    assert_eq!(extract_v2_pack(&wire), expected_pack);
  }

  /// A stalled `DirectPackParallel` stream alongside its already-emitted Wave 1 wire bytes and
  /// remaining-data flag.
  type StalledDirectStream = (DirectPackParallel, Vec<u8>, bool);

  /// Stalls two concurrent unpolled `DirectPackParallel` streams under `STALL_WAVE_PIN` and
  /// asserts extra worker `FdPermit`s return immediately on worker completion (at most 1 base FD
  /// held per stalled clone).
  async fn stall_two_unpolled_direct_streams(
    repo_id: RepositoryId,
    pack_len: u64,
    fd_counter: &'static crate::vcs_store::parallel_read::PaddedAtomicUsize,
    filler_held: usize,
    small_pool: usize,
  ) -> [StalledDirectStream; 2] {
    /// Shape: 2 MiB budget pin keeping Wave 1 + Wave 2 bounded to ~7 x 64 KiB extents per wave.
    const STALL_WAVE_PIN: u64 = 2 << 20;

    let pin = pin_shard_admittable_to(STALL_WAVE_PIN);
    let first = start_unpolled_stalled_direct_stream(repo_id, pack_len).await;
    let held_after_1 = wait_fd_count_at_most(fd_counter, filler_held.saturating_add(1)).await;
    assert!(
      held_after_1 <= filler_held.saturating_add(1),
      "stalled unpolled clone 1 must hold <= 1 base FD (held {} of {small_pool} free FDs)",
      held_after_1.saturating_sub(filler_held)
    );
    let second = start_unpolled_stalled_direct_stream(repo_id, pack_len).await;
    let held_after_2 = wait_fd_count_at_most(fd_counter, filler_held.saturating_add(2)).await;
    assert!(
      held_after_2 <= filler_held.saturating_add(2),
      "two stalled unpolled clones must hold <= 2 base FDs total (held {} of {small_pool} free FDs)",
      held_after_2.saturating_sub(filler_held)
    );
    release_shard_pin(pin);
    [first, second]
  }

  /// Resumes both stalled `DirectPackParallel` streams to completion and asserts byte-exact pack
  /// output plus zero leaked `ShardBudget` and zero leaked `FdPermit`s.
  async fn resume_stalled_direct_streams_and_assert_zero_leaks(
    stalled: [StalledDirectStream; 2],
    expected_pack: &[u8],
    budget_before: u64,
    fd_counter: &'static crate::vcs_store::parallel_read::PaddedAtomicUsize,
  ) {
    use core::sync::atomic::Ordering;

    let [
      (mut first_stream, mut first_wire, first_more),
      (mut second_stream, mut second_wire, second_more),
    ] = stalled;
    drain_resumed_direct_stream(&mut first_stream, &mut first_wire, first_more).await;
    drain_resumed_direct_stream(&mut second_stream, &mut second_wire, second_more).await;
    drop((first_stream, second_stream));
    assert_eq!(extract_v2_pack(&first_wire), expected_pack);
    assert_eq!(extract_v2_pack(&second_wire), expected_pack);
    assert_eq!(
      shard_unreserved_budget(),
      budget_before,
      "stalled unpolled waves must leak 0 ShardBudget"
    );
    assert_eq!(
      fd_counter.load(Ordering::Acquire),
      0,
      "stalled unpolled waves must leak 0 FD permits"
    );
    let _ = crate::state::with_state(|s| s.store.release_idle());
  }

  /// Exercises a REAL unpolled `InFlight` stall across two concurrent `DirectPackParallel` clones
  /// on a 3-helper-equivalent FD budget (`workers.clamp(1, 3) * INBOX_SLOTS`): neither stalled
  /// wave is polled to `Ready`, extra worker `FdPermit`s must return immediately on worker
  /// completion (at most 1 base FD held per stalled clone), a 3rd healthy `Upload<ShardStores>`
  /// clone must still stream 100% in parallel, and resuming both stalled clones finishes
  /// byte-exact with 0 leaks.
  async fn assert_unpolled_stalled_clones_release_extra_fds(
    repo_id: RepositoryId,
    commit_id: ObjectId,
    expected_pack: &[u8],
    fd_counter: &'static crate::vcs_store::parallel_read::PaddedAtomicUsize,
  ) {
    use crate::vcs_store::parallel_read::FdPermitBatch;
    /// Shape: cap simulated small helper pool at 3 workers (`6` FDs) matching small CI runners.
    const SMALL_WORKERS_CAP: usize = 3;

    let budget_before = shard_unreserved_budget();
    let workers = crate::bulk_pool::worker_count();
    let ceiling = direct_fd_ceiling(workers);
    let small_pool = workers
      .clamp(1, SMALL_WORKERS_CAP)
      .saturating_mul(crate::bulk_pool::INBOX_SLOTS);
    let filler = FdPermitBatch::try_acquire_up_to(ceiling.saturating_sub(small_pool), ceiling);
    let filler_held = filler.count();
    let pack_len = to_u64(expected_pack.len());

    let stalled =
      stall_two_unpolled_direct_streams(repo_id, pack_len, fd_counter, filler_held, small_pool)
        .await;
    if small_pool > 2 {
      assert_healthy_clone_streams_parallel(repo_id, commit_id, expected_pack).await;
    }

    drop(filler);
    resume_stalled_direct_streams_and_assert_zero_leaks(
      stalled,
      expected_pack,
      budget_before,
      fd_counter,
    )
    .await;
  }

  /// W13.2-A3a: Do (1) stall two `DirectPackParallel` clones with unpolled `InFlight` overlapped
  /// waves on a 3-helper-equivalent FD pool and run a 3rd healthy `Upload<ShardStores>` clone
  /// concurrently, verifying extra worker FDs return immediately on worker completion and the 3rd
  /// clone runs 100% in parallel with 0 leaks, and (2) leave two shards with `0` own free bytes
  /// and `2 MiB` shared pool, stall a live `DirectPackParallel` clone on Shard 0, and check
  /// Shard 1's free share. Expect: <= 1 base FD per stalled clone, healthy clone parallel,
  /// Shard 1 admits `512 KiB`, `DIRECT_PACK_L1_FRAMED_BYTES > 0`, byte-exact packs, and `0` leaks.
  #[test]
  fn direct_pack_stalled_wave_releases_fd_permits_and_preserves_half_pool_fairness() {
    use crate::vcs_store::parallel_read::{PaddedAtomicUsize, ScopedTestFdCounter};
    use core::sync::atomic::{AtomicBool, Ordering};
    static STALLED_WAVE_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    /// Shape: 2 MiB shared pool left between two shards (`8 * 256 KiB` extents).
    const POOL_LEFT: u64 = 2 << 20;
    /// Shape: 512 KiB peer reservation Shard 1 must still admit while Shard 0 is stalled.
    const PEER_RESERVE: u64 = 512 << 10;

    let (_store_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_on_daemon(
        crate::test_store::audit_daemon_of_stored(2),
        "w13-2-a3a-stalled-fd-fairness",
        24,
        100_000,
      );
    let pack_for_check = expected_pack.clone();
    // (1) Unpolled stalled-wave extra-FD release + 3rd healthy clone parallel check.
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&STALLED_WAVE_FDS);
        assert_unpolled_stalled_clones_release_extra_fds(
          repo_id,
          commit_id,
          &pack_for_check,
          &STALLED_WAVE_FDS,
        )
        .await;
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS),
    );

    // (2) Live two-shard half-pool fairness check while Shard 0 is stalled after Wave 1 emit.
    let req = v2_fetch_req(commit_id, true);
    let room_before = pin_two_shards_shared_pool(&daemon, POOL_LEFT);
    let stalled: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let go_on: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_at(&daemon, 0, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let l1_before = shard_counter(DIRECT_PACK_L1_FRAMED_BYTES);
        let outcome = drive_stalled_direct_clone(repo_id, req, stalled, go_on).await;
        let l1_after = shard_counter(DIRECT_PACK_L1_FRAMED_BYTES);
        let _ = tx.send((outcome, l1_after.saturating_sub(l1_before)));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !stalled.load(Ordering::Acquire) && std::time::Instant::now() < until {
      std::thread::yield_now();
    }
    let was_stalled = stalled.load(Ordering::Acquire);
    let (room_while_stalled, peer_admitted) = crate::daemon::observe_at(&daemon, 1, |s| {
      let room = s.store.admittable();
      let admitted = s
        .store
        .reserve(PEER_RESERVE)
        .map(|held| s.store.budget.release(held))
        .is_ok();
      (room, admitted)
    });
    go_on.store(true, Ordering::Release);
    let (outcome, l1_delta) = rx
      .recv_timeout(std::time::Duration::from_secs(60))
      .expect("stalled Shard 0 clone finished");
    daemon.stop();

    assert!(was_stalled, "Shard 0 clone must reach stalled state");
    assert!(
      room_before.1 >= 1 << 20,
      "shared pool must start with room: {room_before:?}"
    );
    assert!(
      room_while_stalled >= room_before.1 / 2 || peer_admitted,
      "stalled Shard 0 clone must leave peer shard room: {room_while_stalled} of {}",
      room_before.1
    );
    assert!(
      peer_admitted,
      "Shard 1 must admit {PEER_RESERVE} bytes while Shard 0 is stalled"
    );
    assert_eq!(outcome.status, Ok(()));
    assert_eq!(outcome.fixed_len, Some(to_u64(outcome.wire.len())));
    assert!(l1_delta >= to_u64(expected_pack.len()));
    assert_eq!(extract_v2_pack(&outcome.wire), expected_pack);
  }
}
