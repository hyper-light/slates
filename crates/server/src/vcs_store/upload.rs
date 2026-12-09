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

/// Runs a forwarded upload-pack request on its repository's owner shard, populating `EdgeCache`
/// and streaming framed wire chunks back to the accepting shard until completion or disconnect.
/// Empty choosing/negotiation turns are never pushed across the cross-shard channel, and streaming
/// pack bytes are coalesced up to one client region (`edge_room`) after the first non-empty flush.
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
  let target_bytes = exchange.cached_chunk_bytes();
  let mut batch = Vec::new();
  let mut sent_first = false;
  loop {
    let before = batch.len();
    match exchange.run_reply(&mut batch).await {
      Ok(more) => {
        let stalled_with_data = batch.len() == before && !batch.is_empty();
        let should_flush = !more
          || stalled_with_data
          || (!batch.is_empty() && (!sent_first || batch.len() >= target_bytes));
        if should_flush {
          let chunk = core::mem::take(&mut batch);
          sent_first = true;
          if sender.send(RemoteReply::Chunk(chunk, more)).await.is_err() || !more {
            return;
          }
        }
        slates_rt::futures::yield_now().await;
      }
      Err(failed) => {
        let _ = sender.send(RemoteReply::Failed(failed)).await;
        return;
      }
    }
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
    let room = state.store.budget.admittable().saturating_add(already_held);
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
  handed_bytes: u64,
  charged_bytes: u64,
}

impl Drop for PackPrefetch {
  fn drop(&mut self) {
    self.slots.clear();
    self.layout = None;
    self.handed_bytes = 0;
    self.release_all_charged();
  }
}

impl PackPrefetch {
  /// Drops all in-flight futures and cached layout, returning 100% of `charged_bytes` to
  /// `ShardBudget`.
  pub(crate) fn clear(&mut self) {
    self.slots.clear();
    self.layout = None;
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

/// Launches the next bounded batch of Path B upcoming `Away` windows into `prefetch` and polls
/// once non-blockingly so `StoreHandle::piece` reads overlap the upcoming TCP write.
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
  let ask = depth.saturating_add(usize::try_from(LOOK_AHEAD_WINDOWS).unwrap_or(2));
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
  prefetch.prune_where(|slot| {
    specs
      .iter()
      .any(|spec| spec.pack == slot.pack && spec.index == slot.index)
  });
  for spec in specs {
    if prefetch.slots.len() >= depth {
      break;
    }
    if !prefetch.enqueue_spec(spec, true) {
      break;
    }
  }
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
#[derive(Clone, Copy, Debug)]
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
          )
        })
        .unwrap();
        let _ = tx_b.send((wire, stats));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (wire_b, (overlap_b, reused_b, peak_b)) = rx_b.recv().expect("Path B finished");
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
          // `ex` (with in-flight PackPrefetch futures) is dropped right here!
        };
        let committed_after = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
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
          let avail = s.store.budget.admittable();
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
  fn build_seeded_pack_push(blob_count: usize, blob_size: usize) -> (ObjectId, Vec<u8>, Vec<u8>) {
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
}
