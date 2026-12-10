//! The version-control servers' stores on their owner shard (A-662; §4.17.1 "Durability and residency" and shared
//! pieces 2, 3 and 7; §4.17.2 "The repository in git's terms"; A-581, A-588, A-553, A-614, A-645, A-647).
//!
//! **One map.** A shard holds one content store for every repository of its partition (`slates_vcs::ContentStore`:
//! content by identity once, whichever repository and tool brought it, A-581), and one entry a repository, its tool's
//! store with what is derived from it beside it ([`RepositoryStore`]):
//! - git: A-614's store (`slates_git::store::Repository`) with its derived values (`slates_vcs::Derivations`), the first
//!   of them A-647 part 2's reach sets, kept as each version commits;
//! - Mercurial: A-588's index (`slates_hg::index::HgIndex`) with its derived values;
//! - Subversion: the repository's records (`slates_svn::migration::Repository`: A-553's index, every revision's
//!   properties, every text and property list by content identity, the lock table and the UUID) beside its one green
//!   (A-655 part 2b), made from the record its creation's entry holds.
//!
//! The entry is made with the repository's record by `CreateRepository` on its owner shard ([`make`]), freed with the
//! repository ([`free`]), and made again by a recovery ([`recover`]). The servers reach a store only through this map,
//! a step at a time, and keep no store of their own. A Mercurial store made empty takes the history of a repository
//! directory on the host through an import ([`hg_import`], A-675), which lives in the map between its turns, one a
//! repository, and is given back with the repository.
//!
//! **Budget (§4.2).** Every byte the content store counts (objects, rows, tables, the versions' records, derived values)
//! is charged to the shard's memory budget as retention, as a green's history is (`merge_service`). A step that grows the
//! store is lent the room the shard's budget could admit now, the arena first grown from its pool by what the step
//! brings, as a green's retention grows it; after the step the shard's charge is trued up to what the store holds, and
//! the store's own budget set back to what is charged ([`settle`]). A step past what the shard can lend is refused by
//! the store (`OverBudget`), typed, with nothing changed. No figure here is a tuning constant.
//!
//! **Durable as greens are.** A push's objects are its changeset; everything the store computes from them (positions,
//! rows, D(k), reached sets, derived values, pack fragments) is derived. A git push's one entry (A-635's append) holds
//! its record ([`record`]), written as the append commits: the names of the objects of the push that the repository
//! lacks then, by the predicate the store's commit gives positions by ([`SealedPush::names_now`]), and the changeset
//! on the node's store their pack landed in (version 5, A-767 C5; no record carries a push's objects since C5 part 2b
//! piece 3); the moves the store committed them with; and the deepest chain the push's pack carried, which every record
//! of the push carries. The partition's register keeps each entry's objects for as long as the repository lives
//! and a snapshot carries them (`slates_db`, A-662). The store commits between the register's guard and the entry's
//! apply ([`commit`], called by the append), so a push the guard or a verdict refuses never reaches the store. A
//! recovery makes each store again and replays every record, in log order, through the live path's own steps:
//! admission, seal, the moves, the commit and the derived values kept ([`replay_git`]), and refuses a record whose
//! objects are not the contents it names or whose admission would record other objects. That is guard then apply, as
//! `slates_db::partition` replays its log, so the store after a recovery equals the store before. A commit whose entry
//! was then not made durable leaves the store ahead of the log, so the store is made again from the log the same way
//! ([`rebuild`]). A Mercurial import's entry (A-687, [`hg_import`]) holds its record, every revision it kept, whole,
//! and its markers: replayed through the import's own steps into the same index ([`replay_hg`]), on this node or a
//! successor, which never reads the importing host's directory (R8).
//!
//! **Keys.** A-614's store names a green by a `u64` ([`green_key`]): the half of its volume id that holds its partition
//! and counter, which `verbs::fresh_volume_id` and `verbs::fresh_family_id_at` make unique among the partition's volumes
//! (a family id's family bit, tag and number in the counter's place, its number unique on the partition), so a recovery
//! keys each green as before.
//!
//! **Git LFS objects** (A-629 part 3). A git repository's LFS objects live in its store's LFS index (`GitStore::lfs`,
//! `slates_git::lfs::objects`): each object's bytes in the shared content store, one row under its oid, apart from the
//! git objects' index. An upload is one entry of the repository's logs holding the object's record ([`lfs_record`]: the
//! oid and the bytes); the index keeps the object between the register's guard and the entry's apply ([`admit_lfs`],
//! the bytes checked against the oid there), so an upload a guard refuses keeps nothing and one acknowledged is
//! durable as the entry is. A recovery replays the record into the index through the same check ([`replay_lfs`]), told
//! from a push's record by its first word.
//!
//! **Subversion** (A-655 part 2b; C2 of Ada's close list, A-767 item 1). A Subversion repository's history is the
//! node's changeset store: each record (`slates_svn::commit::record`: its creation, a revision, a lock verb's entries, a
//! revision's properties, the UUID, a deltified text) lands there as one changeset, and the register's entry names it
//! by its sequence alone (`repository::svn_commit::landing`), with the green's version where the record moves one. A
//! recovery or a rebuild reads each changeset the register names back from the store, in sequence order, before its
//! replay ([`svn_to_fetch`], [`fetch_svn`]), and replays it through the step's own check and apply (`replay_svn`, a
//! revision a row at a time), so the records after it equal the records before; a changeset landed past the last the
//! register names was never committed and is dropped. A new repository's store is made from its creation record in
//! hand ([`make_created`]), which lands on the store as `CreateRepository` is answered. The records are charged to the shard's budget by the bytes they hold
//! (their texts, property lists and revision properties) as retention: a step is lent the room the shard could admit
//! ([`lend_svn`]), the growth it checked is charged before its append ([`reserve_svn`]), and the charge is trued up after
//! it ([`settle_svn`]); their index's entries are bounded by the room's bytes over the fewest an entry takes
//! (`Index::ENTRY_BYTES`). A dump's import ([`svn_import`], A-652 part 3) commits each record it makes through the same
//! steps: a revision moves the green, and the UUID and revision 0's properties it sets are each an entry of their own
//! that moves no green, replayed by the step's own apply (`commit_record`).
//!
//! **Owed** (each in GAPS' §4.17 entry). A snapshot carrying each store's sealed tables by identity, so a recovery
//! replays only the log's suffix; a git or Subversion record's replay, and a rebuild's, sliced a unit at a time within a
//! record (a Mercurial record's recovery replay is, a revision a unit since A-732, `replay_hg_sliced`); a Mercurial push's obsmarkers in its record (its revisions replay since
//! A-680 part 2c, as an import's since A-687, [`replay_hg`]); the Subversion index charged by the bytes it holds, once
//! slates-svn measures them (its entries are bounded meanwhile); a version's pack fragments encoded again after a
//! recovery, off the answer's path as a live version's are (A-654); and the fleet half, holders replaying the same
//! records (A-636).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;

use slates_db::catalog::{
  ObjectFormat as DbFormat, RepositoryId, RepositoryRecord, VcsTool, VolumeId as DbVolumeId,
};
use slates_git::lfs::Oid;
use slates_git::lfs::objects::{LfsObjects, ObjectRefused};
use slates_git::object_name::{ObjectFormat, ObjectId};
use slates_git::store::views::PushedObjects;
use slates_git::store::{
  Incoming, Move, Push, PushRefused, Repository, StagedBase, StagedPeeled, StoreRefused,
};
use slates_hg::index::HgIndex;
use slates_ipc::protocol::Refusal;
use slates_svn::commit::record::{Record as SvnRecord, RecordRefused as SvnRecordRefused};
use slates_svn::commit::revision::StepRefusal;
use slates_svn::dav::commit::DavCommit;
use slates_svn::index::Index as SvnIndex;
use slates_svn::migration::{Repository as SvnRecords, Room as SvnRoom};
use slates_vcs::{Admitted, ContentCounters, ContentRefused, ContentStore};
use slates_vfs::volume::Store;

use crate::state::ShardState;

pub(crate) mod arena_windows;
pub(crate) mod commits;
pub(crate) mod durable;
#[allow(unused_imports)] // `ContentTicket` names the barrier's term for its callers.
pub(crate) use durable::{BarrierRefused, ContentTicket, content_durable, content_ticket};
pub(crate) mod foreground_gate {
  //! Shard-local event-driven foreground gate pausing background VCS maintenance
  //! (`index_upkeep::drive` and `git_derive::derive_behind`) whenever an interactive VCS
  //! request turn is active on this shard (R2: zero locks, zero atomics, thread-local
  //! `RefCell` outside `ShardState` so RAII drops remain sound even while `ShardState` is
  //! borrowed).

  use core::cell::RefCell;
  use core::future::poll_fn;
  use core::task::{Poll, Waker};
  use std::collections::BTreeMap;

  struct Gate {
    active: u64,
    next_waiter: u64,
    waiters: BTreeMap<u64, Waker>,
  }

  std::thread_local! {
    static GATE: RefCell<Gate> = const { RefCell::new(Gate {
      active: 0,
      next_waiter: 0,
      waiters: BTreeMap::new(),
    }) };
  }

  /// RAII guard marking one active interactive VCS foreground turn on this shard.
  /// Dropping the last active guard wakes every parked background maintenance task immediately.
  /// `!Send + !Sync`: strictly pinned to the shard thread whose thread-local [`GATE`] it updates.
  #[derive(Debug)]
  pub(crate) struct ForegroundTurn {
    held: bool,
    _local: core::marker::PhantomData<*const ()>,
  }

  /// Acquires one foreground turn guard on the current shard thread.
  pub(crate) fn acquire() -> ForegroundTurn {
    let held = GATE
      .try_with(|gate| {
        if let Ok(mut gate) = gate.try_borrow_mut() {
          gate.active = gate.active.saturating_add(1);
          return true;
        }
        false
      })
      .unwrap_or(false);
    ForegroundTurn {
      held,
      _local: core::marker::PhantomData,
    }
  }

  impl Drop for ForegroundTurn {
    fn drop(&mut self) {
      if !self.held {
        return;
      }
      self.held = false;
      let to_wake = GATE
        .try_with(|gate| {
          let Ok(mut gate) = gate.try_borrow_mut() else {
            return BTreeMap::new();
          };
          gate.active = gate.active.saturating_sub(1);
          if gate.active == 0 && !gate.waiters.is_empty() {
            core::mem::take(&mut gate.waiters)
          } else {
            BTreeMap::new()
          }
        })
        .unwrap_or_default();
      for waker in to_wake.into_values() {
        waker.wake();
      }
    }
  }

  /// Whether any interactive VCS foreground turn is currently active on this shard.
  pub(crate) fn is_active() -> bool {
    GATE
      .try_with(|gate| gate.try_borrow().is_ok_and(|gate| gate.active > 0))
      .unwrap_or(false)
  }

  /// Current active foreground turn count on this shard (unit tests).
  #[cfg(test)]
  pub(crate) fn active_count() -> u64 {
    GATE
      .try_with(|gate| gate.try_borrow().map_or(0, |gate| gate.active))
      .unwrap_or(0)
  }

  /// Current parked waiter count on this shard (unit tests checking cancellation cleanup).
  #[cfg(test)]
  pub(crate) fn waiter_count() -> usize {
    GATE
      .try_with(|gate| gate.try_borrow().map_or(0, |gate| gate.waiters.len()))
      .unwrap_or(0)
  }

  /// Cancellation-safe waiter slot in [`GATE`]: dropping removes any registered waker.
  /// `!Send + !Sync`: strictly pinned to the shard thread whose thread-local [`GATE`] it updates.
  #[derive(Default)]
  pub(crate) struct WaiterRegistration {
    id: Option<u64>,
    _local: core::marker::PhantomData<*const ()>,
  }

  impl WaiterRegistration {
    /// Registers or refreshes `waker` while foreground work is active.
    pub(crate) fn register(&mut self, waker: &Waker) {
      let _ = GATE.try_with(|gate| {
        let Ok(mut gate) = gate.try_borrow_mut() else {
          return;
        };
        let id = match self.id {
          Some(existing) => existing,
          None => {
            let allocated = gate.next_waiter;
            gate.next_waiter = allocated.wrapping_add(1);
            self.id = Some(allocated);
            allocated
          }
        };
        gate.waiters.insert(id, waker.clone());
      });
    }

    /// Removes any registered waker from [`GATE`].
    pub(crate) fn clear(&mut self) {
      let Some(id) = self.id.take() else {
        return;
      };
      let _ = GATE.try_with(|gate| {
        if let Ok(mut gate) = gate.try_borrow_mut() {
          gate.waiters.remove(&id);
        }
      });
    }
  }

  impl Drop for WaiterRegistration {
    fn drop(&mut self) {
      self.clear();
    }
  }

  /// Parks event-driven until zero interactive foreground turns are active on this shard,
  /// invoking `on_park` once on the first `Poll::Pending` so live observability counters reflect
  /// an active deferral while parked rather than only after wakeup.
  pub(crate) async fn wait_idle(mut on_park: impl FnMut()) {
    let mut waiter = WaiterRegistration::default();
    let mut parked = false;
    poll_fn(|cx| {
      if !is_active() {
        waiter.clear();
        return Poll::Ready(());
      }
      waiter.register(cx.waker());
      if !is_active() {
        waiter.clear();
        return Poll::Ready(());
      }
      if !parked {
        parked = true;
        on_park();
      }
      Poll::Pending
    })
    .await;
  }
}
pub(crate) use foreground_gate::{acquire as foreground_turn, is_active as foreground_active};
pub(crate) mod git_derive;
pub(crate) mod git_encode;
pub(crate) mod git_replay;
pub(crate) mod hg_import;
pub(crate) mod hg_made;
pub(crate) mod hg_named;
pub(crate) mod hg_sized;
pub(crate) mod hg_tags;
pub(crate) mod hg_view;
pub(crate) mod homes;
pub(crate) mod index_upkeep;
pub(crate) mod lfs_record;
pub(crate) mod name_holds;
pub(crate) mod named_objects;
pub(crate) mod owed;
pub(crate) mod parallel_read;
pub(crate) mod paths;
pub(crate) mod read_through;
pub(crate) mod record;
#[cfg_attr(not(test), allow(dead_code))] // Owed caller: record v3 (w-perf's A-727 (b)).
pub(crate) mod record_names;
pub(crate) mod replica;
// Owed caller: A-645 P3's presenter, which makes a hook's view of referenced files.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod referenced;
#[cfg_attr(not(test), allow(dead_code))]
// Owed caller: w-git's C5 (the push landed on the store, its replay).
pub(crate) mod store_packs;
pub(crate) mod svn_import;
pub(crate) mod svn_made;
pub(crate) mod svn_presenter;
pub(crate) mod svn_texts;
pub(crate) mod svn_view;
// Its push helpers serve the hooks' tests too (`crate::git_hooks`, A-665 part 2).
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod upload;

use lfs_record::LfsRecordRefused;
use record::{
  Noted, Record, RecordRefused, RecordWriter, RecordedBase, RecordedMove, WriteRefused,
};

/// Counter: a repository whose store could not be made (a window too short for two identities, or a git repository
/// recorded in no git format): zero on every machine. Format: a counter name in the status report.
pub(crate) const STORE_UNMADE: &str = "vcs_store.unmade";
/// Counter: a refusal met while a store was given back; the rest was given back. Format: a counter name.
pub(crate) const RELEASE_REFUSED: &str = "vcs_store.release_refused";
/// Counter: bytes a step held that the shard's budget would not take, which the next step's settle charges: zero in every
/// correct use, since a step uses only the room it was lent. Format: a counter name.
pub(crate) const CHARGE_SHORT: &str = "vcs_store.charge_short";
/// Counter: room asked for a step while the shard's chunk store was lent ([`lent_state`]), so out of reach and refused
/// by its kind ([`lend`]): zero in every correct use. Format: a counter name.
pub(crate) const ROOM_OUT_OF_REACH: &str = "vcs_store.room_out_of_reach";
/// Counter: a record replayed into its store by a recovery or a rebuild: the replay's non-vacuity counter. Format: a
/// counter name.
pub(crate) const REPLAYED: &str = "vcs_store.replayed";
/// Figure: the reads the shard's content store has served by identity (`ContentStore::reads`), a let-go window's among
/// them: with [`CONTENT_LET_GO`] and `svn_texts::PIECE_FETCHED`, how many of a session's reads the store lent and how
/// many went to the node's store. Format: a counter name in the status report.
pub(crate) const CONTENT_READS: &str = "vcs_store.content.reads";
/// Figure: contents the shard's content store stored new (`ContentCounters::stored`). Format: a counter name.
pub(crate) const CONTENT_STORED: &str = "vcs_store.content.stored";
/// Figure: contents the shard's content store freed with their last holder (`ContentCounters::freed`). Format: a counter
/// name.
pub(crate) const CONTENT_FREED: &str = "vcs_store.content.freed";
/// Figure: windows the shard's content store let go to the node's store (`ContentCounters::let_go`): what a later read
/// finds no bytes of. Format: a counter name.
pub(crate) const CONTENT_LET_GO: &str = "vcs_store.content.let_go";
/// Figure: let-go windows the shard's content store brought back (`ContentCounters::brought_back`). Format: a counter
/// name.
pub(crate) const CONTENT_BROUGHT_BACK: &str = "vcs_store.content.brought_back";

/// Figure: windows a let-go kept because an unlanded object named them (`ContentCounters::kept_unlanded`; goal 93, main's
/// ruling (B) of 2026-11-24: a push's kept-but-unlanded revisions pin their windows, `ContentStore::pin_unlanded`).
/// Format: a counter name.
pub(crate) const CONTENT_KEPT_UNLANDED: &str = "vcs_store.content.kept_unlanded";

/// Figure: windows found let go as their unlanded holder pinned them (`ContentCounters::pinned_away`; ruling (B)): that
/// holder's bytes gone before it landed, a bug signal that must stay 0. Format: a counter name.
pub(crate) const CONTENT_PINNED_AWAY: &str = "vcs_store.content.pinned_away";

/// The shard's content store's figures for its status report, each named ([`CONTENT_READS`] and the six after it); none
/// where the shard made no content store.
pub(crate) fn content_figures(stores: &VcsStores) -> [(&'static str, u64); 7] {
  let (reads, counters) = stores
    .content()
    .map_or((0, ContentCounters::default()), |content| {
      (content.reads(), content.counters())
    });
  [
    (CONTENT_READS, reads),
    (CONTENT_STORED, counters.stored),
    (CONTENT_FREED, counters.freed),
    (CONTENT_LET_GO, counters.let_go),
    (CONTENT_BROUGHT_BACK, counters.brought_back),
    (CONTENT_KEPT_UNLANDED, counters.kept_unlanded),
    (CONTENT_PINNED_AWAY, counters.pinned_away),
  ]
}
/// Counter (A-727 slice a3): repository windows a recovery took back from the shard image, their chunks claimed.
pub(crate) const WINDOWS_RESTORED: &str = "vcs_store.windows_restored";
/// Counter (A-727 slice a3): window pieces of the shard image a recovery could not take back (put again by replay).
pub(crate) const WINDOWS_UNRESTORED: &str = "vcs_store.windows_unrestored";
/// Counter (A-727 slice a3): restored windows no replayed record named, freed once the records were replayed.
pub(crate) const WINDOWS_UNHELD: &str = "vcs_store.windows_unheld";
/// Counter (A-727 slice a3b): a content store's lists and names a recovery took back from the shard image.
pub(crate) const NODES_RESTORED: &str = "vcs_store.nodes_restored";
/// Counter (A-727 slice a3b): lists and names of the shard image a recovery could not take back.
pub(crate) const NODES_UNRESTORED: &str = "vcs_store.nodes_unrestored";
/// Counter (A-923): windows let go a shard image carried in the form before their let-go numbers, taken back numbered
/// at its restore (`ContentStore::restore_away_renumbered`).
pub(crate) const AWAYS_RENUMBERED: &str = "vcs_store.image.aways_renumbered";
/// Counter (A-724 piece 8c): region holds of the shard image a recovery held again.
pub(crate) const REGION_HOLDS_RESTORED: &str = "vcs_store.region_holds_restored";
/// Counter (goal 93 item 2b; main 01a20182's ruling of 2026-11-22 07:33): region holds of the shard image a recovery
/// could not take back (its window gone, its hold refused, or the set borrowed), logged: never skipped unseen, since a
/// region hold pins a landed window in RAM.
pub(crate) const REGION_HOLDS_UNRESTORED: &str = "vcs_store.region_holds_unrestored";
/// Counter: a store a recovery could not make again from its records: zero in every correct use. Format: a counter name.
pub(crate) const REPLAY_REFUSED: &str = "vcs_store.replay_refused";
/// Counter: a store made again from the log after its commit's entry was not made durable. Format: a counter name.
pub(crate) const REBUILT: &str = "vcs_store.rebuilt";
/// Counter: a store that refused a commit its entry's guard and verdicts passed, for a reason other than the budget:
/// zero in every correct use. Format: a counter name.
pub(crate) const COMMIT_REFUSED: &str = "vcs_store.commit_refused";

/// Counter: an HTTP commit's transaction released idle past the edge's learned idle bound (A-681).
const DAV_COMMITS_RELEASED: &str = "vcs_store.dav_commits_released";

/// An HTTP commit kept between its requests: who made it, the monotonic instant of its last step, and its drive.
#[derive(Debug)]
pub(crate) struct DavHeld {
  /// The key of the principal that made it.
  principal: Vec<u8>,
  /// The monotonic instant of its last step.
  last_ns: u64,
  /// Its drive.
  commit: DavCommit,
}

/// The stores of every repository on this shard's partition (module docs).
#[derive(Debug, Default)]
pub(crate) struct VcsStores {
  /// The content every store holds, made at the first repository with the content plane's window.
  content: Option<ContentStore>,
  /// Each repository's store.
  entries: BTreeMap<RepositoryId, RepositoryStore>,
  /// The repositories whose stores a recovery could not make again, and why: each is served no more until a reviewed
  /// recovery; bounded by the partition's repositories.
  unrecovered: BTreeMap<RepositoryId, ReplayRefused>,
  /// The windows brought back on the shard (`replica::brought_back_here`) when each replica store was begun
  /// (`replica::begin`): a refused replica is begun again from the same records only once this has moved. Bounded by
  /// the repositories this node holds a replica of; [`free`] forgets it.
  replica_begun: BTreeMap<RepositoryId, u64>,
  /// What the content store holds of the shard's budget, charged as retention.
  charged: u64,
  /// What the frees held for an image hold of the shard's budget, taken as a reservation is
  /// (`content_holder::charge_held`): at most the held frees, their blocks still allocated.
  pub(crate) held_charged: u64,
  /// The last generation a Mercurial store's index was given ([`HgStore::generation`]); counts up.
  generations: u64,
  /// The Mercurial repositories whose stores are being made again from their records a step at a time ([`rebuild`],
  /// A-732): not lent to a read, a push or a made changeset until they are whole; bounded by the partition's
  /// repositories.
  rebuilding: std::collections::BTreeSet<RepositoryId>,
  /// The git and Subversion repositories whose stores are being made again from their records a record a turn
  /// ([`rebuild`], A-732's sibling): each with its rebuild's generation and the next record to replay. Their stores are
  /// lent to nothing ([`VcsStores::git`], [`VcsStores::subversion`] and their kin answer none) until the last record is
  /// replayed; bounded by the partition's repositories.
  rebuild_turns: BTreeMap<RepositoryId, (u64, usize)>,
  /// The names each repository's rebuild fetched from the region so far (A-936's replay half, main 01a20182's ruling of
  /// 2026-11-27 20:11): with the records it replayed, its progress ([`VcsStores::rebuild_steps`]), which a replica build
  /// waiting on it reports so a push's barrier sees it move. Reset at each rebuild's start; bounded by the partition's
  /// repositories.
  rebuild_fetched: BTreeMap<RepositoryId, u64>,
  /// The last rebuild's generation: a rebuild started again ends the turns of the one before.
  rebuild_generations: u64,
  /// The git records whose replay is under way a turn at a time (A-722 part 4, [`git_replay`]): at most one a
  /// repository, the record its rebuild or recovery replays now; bounded by the partition's repositories.
  git_replays: BTreeMap<RepositoryId, Box<git_replay::GitReplay>>,
  /// The packs those replays read from the node's store a piece at a time, where the content store holds none of them
  /// whole (C2 of w-git's close list, [`ReplayPack`]): at most one a repository; bounded as `git_replays` is.
  replay_packs: BTreeMap<RepositoryId, ReplayPack>,
  /// The Subversion revision records whose replay is under way a turn at a time (R4 of Ada's close list,
  /// `slates_svn::migration::RevisionReplay`): at most one a repository, the record its rebuild or recovery replays
  /// now; bounded by the partition's repositories.
  svn_replays: BTreeMap<RepositoryId, slates_svn::migration::RevisionReplay>,
  /// Each Subversion repository's landing turn (C2 of Ada's close list, `svn_commit::landing`): one changeset landing
  /// a repository at a time, from its check to its register's commit.
  pub(crate) svn_landings: crate::repository::svn_commit::landing::Gates,
  /// The Subversion records read back from the node's store for the register record a rebuild or recovery replays
  /// next (C2), by repository, with the register's index they are for, in their changeset's order (a commit's one, an
  /// import's batch's revisions, C2 stage C): at most one changeset's a repository.
  svn_fetched: BTreeMap<RepositoryId, (usize, std::collections::VecDeque<Vec<u8>>)>,
  /// The text pieces read through the node's store for drives waiting on them (C2 stage B part 2,
  /// [`svn_texts::Pieces`]).
  pub(crate) svn_pieces: svn_texts::Pieces,
  /// The generations git fetches hold, by repository (A-745 rule 4, [`upload::GitGeneration`]): one fork a stamp the
  /// repository stood at when a fetch began, shared by every fetch that began there, given back with its last holder;
  /// bounded by the fetches the shard's edges seat.
  git_forks: BTreeMap<RepositoryId, Vec<upload::GitFork>>,
  /// The generations Mercurial fetches hold, by repository (A-745 rule 4, [`hg_view::Generation`]):
  /// one fork per `(store.generation, index.stamp())`, shared across all concurrent fetches on that
  /// unchanged index state and released with its last holder.
  hg_forks: BTreeMap<RepositoryId, Vec<hg_view::HgFork>>,
  /// The price of a byte git's fetches send over this shard's links, learned from the time their writes waited for the
  /// peer (A-859 part A, [`upload::LinkPrice`]).
  pub(crate) git_link: upload::LinkPrice,
  /// What each repository's entries' objects, which the partition's register keeps (A-662), hold of the shard's budget,
  /// charged as retention ([`settle_objects`]): bounded by the partition's repositories.
  objects_charged: BTreeMap<RepositoryId, u64>,
  /// Each Mercurial repository's import under way, between its turns ([`hg_import`]): one a repository, so bounded by
  /// the partition's repositories.
  imports: BTreeMap<RepositoryId, hg_import::Importing>,
  /// Each Subversion repository's import of a dump under way, between its turns ([`svn_import`], A-652 part 3): one a
  /// repository, so bounded by the partition's repositories.
  svn_imports: BTreeMap<RepositoryId, svn_import::Importing>,
  /// The request each import's end answers, by repository (A-678; `crate::repository::import`): one an import, so
  /// bounded as the imports are.
  answers: BTreeMap<RepositoryId, crate::repository::import::Answer>,
  /// Where the content store keeps its windows once it is made (A-727 slice a2): the shard's repository arena, given by
  /// the shard's start; none in a test's stores, whose content store keeps them in memory.
  window_storage: Option<Box<dyn slates_vcs::WindowStorage>>,
  /// Whether the shard's chunk store is lent to the content store, or to the storage it will be made over, now
  /// ([`lent_state`], [`Lent`]): room asked then is out of reach, since the arena and its pool went with the chunks
  /// ([`lend`]).
  chunks_lent: bool,
  /// A recovery's lists and names of the content store (A-727 slice a3b), taken in when the store is made.
  restored_nodes: Option<RestoredNodes>,
  /// A recovery's windows let go of the content store, each with its length (A-767 C1 step 2b), taken in before the
  /// lists when the store is made.
  restored_aways: Vec<(slates_vcs::AwayAt, u64)>,
  /// A recovery's windows let go in the form before A-923, with no let-go number, taken in numbered after
  /// [`VcsStores::restored_aways`].
  restored_aways_unnumbered: Vec<(slates_vcs::ContentId, u64)>,
  /// What the content store took back of them: restored, refused (counted by the recovery).
  nodes_restored: (u64, u64),
  /// Of [`VcsStores::restored_aways_unnumbered`], those taken back numbered (counted by the recovery,
  /// [`AWAYS_RENUMBERED`]).
  aways_renumbered: u64,
  /// A recovery's region holds (A-724 piece 8c), held again when the content store is made over the restored windows.
  restored_region: Vec<(slates_vcs::ContentId, Vec<slates_cluster::homes::HomeOwner>)>,
  /// What the content store took back of them: held, and the ones it could not take (counted and logged by the
  /// recovery, [`REGION_HOLDS_UNRESTORED`]).
  region_restored: (u64, Vec<slates_vcs::ContentId>),
  /// Landed pushes' packs owed a let-go (goal 93 item 2b), by repository: committed while a fetch of it was answered or
  /// its encoding was under way, let go once it goes idle ([`let_go_owed`]); bounded by the repository's landed pushes
  /// since then.
  landed_owed: BTreeMap<RepositoryId, Vec<slates_vcs::ContentId>>,
  /// The windows of those packs a recovery's or a rebuild's replay found let go before it read the pack back from the
  /// node's store ([`put_changeset`]), at their let-go numbers: let go again at the same numbers when the owed let-go
  /// runs ([`let_go_owed`]), so a warm restart's image keeps its aways as it published them (main 01a20182's rulings of
  /// 2026-11-27 11:09 and 17:22; t_c1). Bounded: one entry a window of each pack a replay of the repository read back
  /// whole from the node's store, at most the windows of the packs `landed_owed` names for it; taken whole by the owed
  /// let-go, and forgotten with the repository ([`free`]).
  replay_aways: BTreeMap<RepositoryId, Vec<slates_vcs::AwayAt>>,
  /// Landed packs being let go a slice of windows a turn ([`LettingGo`]), and whether the task that turns them runs:
  /// bounded by the packs owed a let-go.
  letting_go: (std::collections::VecDeque<LettingGo>, bool),
  /// The git repositories whose landings of several moves a task maps by position now ([`settle_landings_sliced`]):
  /// bounded by the partition's repositories.
  settling_landings: std::collections::BTreeSet<RepositoryId>,
  /// Landed pushes' maps by object being freed a slice a turn ([`shed_sliced`]), and whether the task that frees them
  /// runs: bounded by the pushes landed since it last ran.
  shedding: (
    std::collections::VecDeque<slates_git::store::Shedding>,
    bool,
  ),
  /// Each git repository's version being encoded as its fragments, between its turns ([`git_encode`], A-718): one a
  /// repository, so bounded by the partition's repositories.
  encodings: git_encode::Encodings,
  /// Each git repository's derivation of the sets its versions admitted with no walk reach, between its turns
  /// ([`git_derive`], A-614 amended): one a repository, so bounded by the partition's repositories.
  derivings: git_derive::Derivings,
  /// Each git green's whole map built in slices after a push, between its slices ([`paths::whole_build`], A-664's live
  /// whole builds): one a green, so bounded by the partition's greens.
  whole_builds: paths::whole_build::Builds,
  /// Each repository's index merge under way between its slices ([`index_upkeep`]): one a repository, so bounded by the
  /// partition's repositories.
  index_upkeep: index_upkeep::Upkeep,
  /// Each Mercurial repository's recount of its kept rendered length under way after a rebuild ([`hg_sized`]): one a
  /// repository, so bounded by the partition's repositories.
  pub(crate) hg_recounts: hg_sized::Recounts,
  /// The shard's learned cost of a gathered Mercurial row (`slates_hg::render::RowCost`; main 01a20182's ruling of
  /// 2026-11-27 23:39): what each stream's and recount's gathering steps took, which every step's row charge is learned
  /// from ([`hg_view::step_copy`]).
  pub(crate) hg_row_cost: slates_hg::render::RowCost,
  /// Shard-owned Mercurial active branch-head tip-chain window residency table (`W12-A1a`, R2:
  /// hosted on `ShardState.vcs_stores` so `state::take()` tears it down cleanly on shard shutdown
  /// with zero cross-shard thread-local leakage).
  pub(crate) hg_tip_residency: crate::repository::hg_run::TipResidency,
  /// Each HTTP commit under way (A-681 part C: a transaction a POST made, between its requests), by repository and
  /// transaction name, with the key of the principal that made it and the monotonic instant of its last step: at most
  /// one a repository and principal, a new POST replacing the older ([`VcsStores::begin_dav_commit`]), so bounded by the
  /// partition's repositories and principals; and one idle past the edge's learned idle bound is released at the
  /// table's next use ([`VcsStores::release_idle_dav_commits`]).
  dav_commits: BTreeMap<(RepositoryId, String), DavHeld>,
  /// The HTTP transactions this shard has named, which a transaction's name counts.
  dav_named: u64,
  /// How many fetches hold each Subversion store's generation (A-749, §4.17.1 "A fetch's answer" rule 4,
  /// [`hold_svn`]): bounded by the fetches in flight.
  svn_holders: BTreeMap<u64, usize>,
  /// The records of each Subversion store freed while a fetch held its generation ([`free`]), by that generation, with
  /// their repository and what they hold of the shard's budget, until the last hold is given back
  /// ([`release_svn_hold`]): bounded by the fetches in flight.
  svn_held: BTreeMap<u64, (RepositoryId, SvnRecords, u64)>,
}

/// One repository's store, by its tool (module docs).
#[derive(Debug)]
pub(crate) enum RepositoryStore {
  /// git's. Each arm is boxed: their stores differ in size by hundreds of bytes.
  Git(Box<GitStore>),
  /// Mercurial's.
  Mercurial(Box<HgStore>),
  /// Subversion's.
  Subversion(Box<SvnStore>),
}

/// A git repository's store: A-614's store and the values derived from it (A-647).
#[derive(Debug)]
pub(crate) struct GitStore {
  /// The store.
  pub(crate) repository: Repository,
  /// The path map's type over the repository's greens (A-664 part 3, [`paths`]): what each green's map of its head in
  /// `heads` is made and read by. Declared with the content store's window when the store is made ([`made`]); `None`
  /// for a window too small for the map's branches, which no content plane's window is.
  pub(crate) paths: Option<paths::GreenPaths>,
  /// The git trees' type over the repository's greens (A-664 part 3, [`paths`]): what each head's trees in `heads` are
  /// made and read by, declared beside `paths` in the repository's format; `None` as `paths` is.
  pub(crate) trees: Option<paths::GreenTrees>,
  /// The commits' type the server makes its commits by (A-664 part 3, [`commits`]), declared beside `paths`; `None` as
  /// `paths` is.
  pub(crate) commits: Option<commits::GreenCommits>,
  /// Each green's map and git trees of its head, by the green's key (A-664 part 3, [`paths`]): one a member green that
  /// committed a version, its two roots held once by the store, replaced as each version commits, given back as the
  /// green leaves its lineage and made again by a recovery.
  pub(crate) heads: BTreeMap<u64, paths::Head>,
  /// For each green's key, the green's version at each of the store's versions of it, in order: what a push's old
  /// value is read back to (`version_of`), as each record names it.
  versions: BTreeMap<u64, Vec<u64>>,
  /// What `versions` holds of the content store's budget (`ContentStore::charge`), charged before a commit keeps a
  /// version and given back with the store ([`versions_cost`]).
  charged: u64,
  /// The repository's Git LFS objects (A-629 part 3): each upload's bytes in the content store under its oid, one row
  /// of an index apart from the git objects', put there by its entry's append ([`admit_lfs`]) and by a recovery's
  /// replay of that entry's record ([`lfs_record`]), and given back with the store.
  pub(crate) lfs: LfsObjects,
  /// The sequence of the changeset this repository landed last on the node's changeset log (A-767 C5): 0 its creation's
  /// (046628f88), then each push's, taken in turn on this shard ([`VcsStores::next_changeset`]) and read back from the
  /// register's records at recovery, so the next push after a crash lands at the last one named + 1.
  pub(crate) landed: u64,
  /// Monotonic shard-local revision bumped on Git store creation and every `commit_moves`
  /// application so atomic pushes detect concurrent ref-head or rebuild changes in O(1).
  pub(crate) store_rev: u64,
}

impl GitStore {
  /// An empty store of `format`.
  fn new(format: ObjectFormat) -> GitStore {
    GitStore {
      repository: Repository::new(format),
      paths: None,
      trees: None,
      commits: None,
      heads: BTreeMap::new(),
      versions: BTreeMap::new(),
      charged: 0,
      lfs: LfsObjects::new(),
      landed: 0,
      store_rev: 1,
    }
  }

  /// The green's version, and the tree, of the newest of the store's versions of the green keyed `key` whose head is
  /// `head`: a push's base (§4.17.1 item 1). Read from the holders' map (`Repository::holders`), no version walked.
  pub(crate) fn version_of(
    &self,
    content: &ContentStore,
    key: u64,
    head: &ObjectId,
  ) -> Option<(u64, ObjectId)> {
    let (_, at) = self
      .repository
      .holders(content, head)
      .into_iter()
      .find(|(green, _)| *green == key)?;
    self.version_at(content, key, at)
  }

  /// The greens holding `head` (`Repository::holders`): each one's key and its newest store version whose head is
  /// `head`, in key order. What a push's search for a create's base reads (goal 93).
  pub(crate) fn holders(&self, content: &ContentStore, head: &ObjectId) -> Vec<(u64, usize)> {
    self.repository.holders(content, head)
  }

  /// The green's version, and the tree, of the store's version `at` of the green keyed `key`.
  pub(crate) fn version_at(
    &self,
    content: &ContentStore,
    key: u64,
    at: usize,
  ) -> Option<(u64, ObjectId)> {
    let number = *self.versions.get(&key)?.get(at)?;
    let tree = self.repository.tree(content, key, at)?;
    Some((number, tree))
  }

  /// The green's versions at each of the store's versions of the green keyed `key`.
  pub(crate) fn versions(&self, key: u64) -> &[u64] {
    self.versions.get(&key).map_or(&[], Vec::as_slice)
  }
}

/// Which green a push's move names: one the repository holds, or the one its append makes for a new branch, named by its
/// branch's name until the append makes it (`repository::push::push_sealed` resolves it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
  /// A green of the repository.
  Green(DbVolumeId),
  /// The green the append makes for the branch of this name.
  Created(String),
}

/// A Mercurial repository's store: A-588's index and the values derived from it.
#[derive(Debug, Default)]
pub(crate) struct HgStore {
  /// The index.
  pub(crate) index: HgIndex,
  /// The changeset the server made of each green's newest made version (A-731, `hg_made`): by the green's key, the
  /// version and the changeset; a green's newest only, so bounded by the repository's greens, and made again by a
  /// recovery from the made records.
  pub(crate) made: BTreeMap<u64, (u64, slates_hg::Node)>,
  /// The index's generation (A-720): a number of the shard's, taken afresh whenever the store is made or its index
  /// replaced, so a push's fork made from one index is known stale once another landed ([`VcsStores::generation_of`]).
  pub(crate) generation: u64,
  /// The sequence of the changeset this repository landed last on the node's changeset log (A-767 C4): 0 its creation's
  /// (046628f88), then each push's, taken in turn on this shard ([`VcsStores::next_changeset`]) and read back from the
  /// register's references at recovery.
  pub(crate) landed: u64,
  /// The revisions its replays kept from texts the node's changeset store gave them (let go once landed, or never known
  /// here: a takeover's successor's, A-636 part 2c-2), let go again once the replay ends ([`replay_ended`]), as a landed
  /// push's are (goal 93, C1 (1) P5).
  pub(crate) brought_back: Vec<slates_hg::filerev::FileContents>,
}

/// A Subversion repository's store: its records, beside its one green (A-655 part 2b; module docs, "Subversion").
#[derive(Debug, Default)]
pub(crate) struct SvnStore {
  /// The generation the store was made as: a store made again (a rebuild) is another, which a fetch's hold on this one
  /// never reads (A-749 rule 4, [`hold_svn`]).
  pub(crate) generation: u64,
  /// The records: none until the creation's record is replayed.
  pub(crate) records: Option<SvnRecords>,
  /// What the records hold of the shard's budget, charged as retention.
  pub(crate) charged: u64,
}

/// Why a recovery could not make a store again from its records. Each leaves the store unserved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReplayRefused {
  /// A record's bytes.
  Record(RecordRefused),
  /// The admission made another record than the one the log holds: the recomputation differs (§4.16).
  Diverged,
  /// The store refused what it took before.
  Git(GitRefused),
  /// A Subversion record's bytes (A-655 part 2b).
  SvnRecord(SvnRecordRefused),
  /// A Subversion repository's records not made from its creation's record: past the room (A-655 part 2b).
  SvnCreated(slates_svn::migration::MigrationRefusal),
  /// A Subversion revision the commit step refused again (A-655 part 2b).
  SvnStep(StepRefusal),
  /// A Subversion record out of its order: a creation once the records are made, or a revision before them.
  SvnOrder,
  /// A Subversion revision whose record carries a text its rows name inline, not named stored: the form a log held
  /// before C2 stage B part 2 (b) (2026-11-21, main's ruling of 09:20, retiring the records' RAM texts). A repository's
  /// texts are its changesets' on the node's store, and records a daemon keeps hold none in RAM.
  SvnTextsInline,
  /// A Mercurial import's record refused by its replay (A-687): its bytes, a text not its node's, or the import's own
  /// step.
  Mercurial(slates_hg::import::record::Refused),
  /// The index a replayed one took the place of was not given back whole: the content store's count of holds is off.
  Released,
  /// An LFS object's record's bytes (A-629 part 3).
  LfsRecord(LfsRecordRefused),
  /// An LFS object the repository's LFS index refused again: bytes that are not their oid's, or past the budget.
  Lfs(ObjectRefused),
  /// A version-2 git record's pack (A-723) that git's reader refuses: its bytes, or a base outside it the store lacks.
  Pack(slates_git::unpack::Refusal),
  /// An owed commit's record's bytes (A-664's live whole builds, part 2).
  Owed(owed::OwedRefused),
  /// An owed commit's record, read whole: a version of the green keyed `key` committed before its commit was made,
  /// which no server writes since main 01a20182's ruling of 2026-11-24 01:36 ([`owed`]), so nothing makes it.
  OwedCommit {
    /// The green's key in the store.
    key: u64,
    /// The version the commit was owed of.
    version: u64,
  },
  /// A version-3 git record's names (A-724 piece 8c) not read: the store holds no content of their identity whole (not
  /// yet fetched from their region homes), or its rows are refused.
  Names(record_names::NamesRefused),
  /// A Mercurial record naming a changeset on the changeset log (record v7, A-767 C4), or a git record version 5 (C5),
  /// the node cannot read back: no log held, its owner busy or gone, the changeset missing, or its names or payload not
  /// the identities and lengths the record names.
  Unlanded,
  /// A Subversion register record that is not a changeset's reference, or names another sequence than its place
  /// (C2: the register names each changeset in sequence order).
  SvnReference,
}

impl ReplayRefused {
  /// Concise typed refusal diagnostic for HTTP `503 Service Unavailable` bodies when a repository
  /// failed recovery; covers every [`ReplayRefused`] variant exhaustively with an operator recovery
  /// hint and without exposing internal paths, credentials, or repository contents.
  pub(crate) fn diagnostic(&self) -> &'static str {
    match self {
      Self::Unlanded => {
        "repository recovery failed: Unlanded (changeset log unreadable, or changeset missing or damaged); ask the server operator to run a reviewed recovery"
      }
      Self::Record(_) => {
        "repository recovery failed: Record (malformed push record); ask the server operator to run a reviewed recovery"
      }
      Self::Diverged => {
        "repository recovery failed: Diverged (replayed objects differ); ask the server operator to run a reviewed recovery"
      }
      Self::Git(_) => {
        "repository recovery failed: Git (store refused replayed commit); ask the server operator to run a reviewed recovery"
      }
      Self::Pack(_) => {
        "repository recovery failed: Pack (pack unreadable or missing base); ask the server operator to run a reviewed recovery"
      }
      Self::Names(_) => {
        "repository recovery failed: Names (object names unreadable); ask the server operator to run a reviewed recovery"
      }
      Self::Owed(_) => {
        "repository recovery failed: Owed (malformed owed-commit record); ask the server operator to run a reviewed recovery"
      }
      Self::OwedCommit { .. } => {
        "repository recovery failed: OwedCommit (legacy owed-commit record unsupported); ask the server operator to run a reviewed recovery"
      }
      Self::LfsRecord(_) | Self::Lfs(_) => {
        "repository recovery failed: Lfs (LFS object record refused); ask the server operator to run a reviewed recovery"
      }
      Self::Released => {
        "repository recovery failed: Released (index release mismatch); ask the server operator to run a reviewed recovery"
      }
      Self::Mercurial(_) => {
        "repository recovery failed: Mercurial (Mercurial replay refused); ask the server operator to run a reviewed recovery"
      }
      Self::SvnRecord(_)
      | Self::SvnCreated(_)
      | Self::SvnStep(_)
      | Self::SvnOrder
      | Self::SvnTextsInline
      | Self::SvnReference => {
        "repository recovery failed: Subversion (Subversion replay refused); ask the server operator to run a reviewed recovery"
      }
    }
  }
}

/// Concise typed recovery refusal for repository `id` on the current shard, if its store failed
/// recovery.
pub(crate) fn unrecovered_reason(id: RepositoryId) -> Option<&'static str> {
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .unrecovered(id)
      .map(ReplayRefused::diagnostic)
  })
  .flatten()
}

/// The repository's objects as the bases a replayed pack's reference deltas may name (A-723), read through the index view
/// a live push reads them by.
struct StoreBases<'a>(slates_git::store::views::IndexedObjects<'a>);

impl slates_git::unpack::Outside for StoreBases<'_> {
  fn object(&self, id: &ObjectId) -> Option<(slates_git::object_name::Kind, &[u8])> {
    slates_git::receive::Repository::object(&self.0, id)
  }
}

/// No pack index: a replayed pack names its own objects and the store's (A-723).
static NO_INDEX: slates_git::unpack::NoIndex = slates_git::unpack::NoIndex;

/// Why a git push's step was refused. Each leaves the store as it was, and the push holding what it held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GitRefused {
  /// No git store of the repository is held here.
  NoStore,
  /// An object refused on arrival: git's naming, its claimed id, a commit git's parser refuses, or the budget.
  Object(PushRefused<Infallible>),
  /// The store refused: an object neither the push nor the repository holds, a green moved, or the budget.
  Store(StoreRefused),
  /// The allocator refused a record's room, or its length is past what an address can hold.
  Allocation,
  /// A push's names and pack were homed and landed, but they are no longer what its record would name (another push
  /// committed one of its objects since): the push is refused, for its client's retry, never written inline (C5 part 2b).
  Unlanded,
  /// A record's moves and their bases (A-850) are not one each: written so, or replayed so.
  Unaligned,
}

/// A record not written, in a push's terms: an object whose bytes the content store does not hold whole is one the
/// store cannot read, as its own refusal names it; a pack not made or a room refused, the record's room.
fn unwritten(refused: WriteRefused) -> GitRefused {
  match refused {
    WriteRefused::Allocation => GitRefused::Allocation,
    WriteRefused::Unaligned => GitRefused::Unaligned,
  }
}

/// A content store's refusal, in a push's terms.
fn content_refused(refused: ContentRefused) -> GitRefused {
  GitRefused::Store(StoreRefused::Content(refused))
}

/// The records of each repository this node holds a replica store of and does not own (A-813's limit, main 01a20182's
/// ruling of 2026-11-23 20:00; [`replica`]): its push records as the names log's parts its acceptors hold carry them, in
/// order, read in place of the partition's, which holds none for a repository another node owns ([`object_record`]).
/// Bounded by the repositories this node holds a replica of; a takeover adopts the store, the partition's records then
/// standing for them.
pub(crate) type ReplicaRecords = BTreeMap<RepositoryId, Vec<Vec<u8>>>;

/// Repository `id`'s record `index`: a replica store's held records where this node holds one ([`ReplicaRecords`]),
/// else the partition's. Every replay reads its records here, so a replica store is
/// made by the same steps as the owner's (the equality oracle, `replica`'s tests).
pub(crate) fn object_record<'a>(
  db: &'a slates_db::Db,
  replicas: &'a ReplicaRecords,
  id: RepositoryId,
  index: usize,
) -> Option<&'a [u8]> {
  match replicas.get(&id) {
    Some(records) => records.get(index).map(Vec::as_slice),
    None => db.partition().repositories().object_record(id, index),
  }
}

/// Every record of repository `id`, in order, read as [`object_record`] reads one.
pub(crate) fn object_records<'a>(
  db: &'a slates_db::Db,
  replicas: &'a ReplicaRecords,
  id: RepositoryId,
) -> Box<dyn Iterator<Item = &'a [u8]> + 'a> {
  match replicas.get(&id) {
    Some(records) => Box::new(records.iter().map(Vec::as_slice)),
    None => Box::new(db.partition().repositories().objects(id)),
  }
}

impl VcsStores {
  /// Stores whose content store, once made, keeps its windows in `storage` (A-727 slice a2: the shard's repository
  /// arena).
  pub(crate) fn with_windows(storage: Box<dyn slates_vcs::WindowStorage>) -> VcsStores {
    VcsStores {
      window_storage: Some(storage),
      ..VcsStores::default()
    }
  }

  /// The shard's next generation for a Mercurial store's index (A-720).
  fn next_generation(&mut self) -> u64 {
    self.generations = self.generations.saturating_add(1);
    self.generations
  }

  /// Repository `id`'s Mercurial index's generation, while its store is held here (A-720).
  pub(crate) fn generation_of(&self, id: RepositoryId) -> Option<u64> {
    match self.entries.get(&id) {
      Some(RepositoryStore::Mercurial(store)) => Some(store.generation),
      _ => None,
    }
  }

  /// Notes that repository `id`'s Mercurial index was replaced: a fork made from the one before is stale (A-720).
  pub(crate) fn index_changed(&mut self, id: RepositoryId) {
    let generation = self.next_generation();
    if let Some(RepositoryStore::Mercurial(store)) = self.entries.get_mut(&id) {
      store.generation = generation;
    }
  }

  /// Whether repository `id`'s store is held here.
  pub(crate) fn holds(&self, id: RepositoryId) -> bool {
    self.entries.contains_key(&id)
  }

  /// Whether an import of repository `id` is under way ([`hg_import`], [`svn_import`]).
  pub(crate) fn importing(&self, id: RepositoryId) -> bool {
    self.imports.contains_key(&id) || self.svn_imports.contains_key(&id)
  }

  /// Whether repository `id`'s Mercurial store is being made again from its records (A-732), and so lent to nothing.
  pub(crate) fn rebuilding(&self, id: RepositoryId) -> bool {
    self.rebuilding.contains(&id)
  }

  /// Holds `answer` as the request repository `id`'s import's end answers (A-678): the answer it replaces.
  pub(crate) fn hold_answer(
    &mut self,
    id: RepositoryId,
    answer: crate::repository::import::Answer,
  ) -> Option<crate::repository::import::Answer> {
    self.answers.insert(id, answer)
  }

  /// The request repository `id`'s import's end answers, if one is held.
  pub(crate) fn answer(&self, id: RepositoryId) -> Option<&crate::repository::import::Answer> {
    self.answers.get(&id)
  }

  /// Takes the request repository `id`'s import's end answers, if one is held.
  pub(crate) fn take_answer(
    &mut self,
    id: RepositoryId,
  ) -> Option<crate::repository::import::Answer> {
    self.answers.remove(&id)
  }

  /// Why repository `id`'s store was not made again by the recovery, if it was not.
  pub(crate) fn unrecovered(&self, id: RepositoryId) -> Option<&ReplayRefused> {
    self.unrecovered.get(&id)
  }

  /// The content store, once a repository made it.
  pub(crate) fn content(&self) -> Option<&ContentStore> {
    self.content.as_ref()
  }

  /// The memory status's gauges for the repositories' stores (main's ruling of 2026-11-22 03:46): the content store's
  /// census (`ContentStore::census`), and over every git repository its read scratch, the objects it read lately, its
  /// maps' entries and the heads of its greens' maps. A walk of the content store's entries, so only a memory status
  /// asks.
  pub(crate) fn memory_rows(&self) -> Vec<(&'static str, u64)> {
    let mut rows = Vec::new();
    if let Some(content) = &self.content {
      let census = content.census();
      rows.extend([
        ("mem.gauge.vcs_content.stored", census.stored),
        ("mem.gauge.vcs_content.stored_bytes", census.stored_bytes),
        ("mem.gauge.vcs_content.away", census.away),
        ("mem.gauge.vcs_content.away_bytes", census.away_bytes),
        ("mem.gauge.vcs_content.here_windows", census.here_windows),
        (
          "mem.gauge.vcs_content.here_window_bytes",
          census.here_window_bytes,
        ),
        ("mem.gauge.vcs_content.lists", census.lists),
        ("mem.gauge.vcs_content.list_bytes", census.list_bytes),
        ("mem.gauge.vcs_content.tables", census.tables),
        ("mem.gauge.vcs_content.table_bytes", census.table_bytes),
        ("mem.gauge.vcs_content.derived", census.derived),
        ("mem.gauge.vcs_content.derived_bytes", census.derived_bytes),
        ("mem.gauge.vcs_content.objects", census.objects),
        ("mem.gauge.vcs_content.used_bytes", census.used),
        ("mem.gauge.vcs_content.charged_bytes", census.charged),
        (
          "mem.gauge.vcs_content.pinned_unlanded",
          census.pinned_unlanded,
        ),
      ]);
    }
    // The chunks the windows lie in and the windows let go from slabs still held (goal 93; `arena_windows`, "Slabs").
    if let Some(windows) = chunk_windows(self) {
      let slabs = windows.slab_census();
      rows.extend([
        ("mem.gauge.vcs_content.slabs", slabs.slabs),
        ("mem.gauge.vcs_content.slab_freed_kept", slabs.freed_kept),
        (
          "mem.gauge.vcs_content.slab_freed_kept_bytes",
          slabs.freed_kept_bytes,
        ),
      ]);
    }
    let mut git = slates_git::store::RepositoryHeld::default();
    let (mut repositories, mut heads) = (0u64, 0u64);
    for store in self.entries.values() {
      if let RepositoryStore::Git(store) = store {
        let held = store.repository.held();
        git.scratch = git.scratch.saturating_add(held.scratch);
        git.recent = git.recent.saturating_add(held.recent);
        git.map_entries = git.map_entries.saturating_add(held.map_entries);
        git.charged = git.charged.saturating_add(held.charged);
        repositories = repositories.saturating_add(1);
        heads = heads.saturating_add(u64::try_from(store.heads.len()).unwrap_or(u64::MAX));
      }
    }
    // What homes hold beside the content store: region holds, their windows' pins, landed records (goal 93 item 2b(b)).
    let homes = homes::held();
    rows.extend([
      ("mem.gauge.homes.region_holds", homes.region_holds),
      ("mem.gauge.homes.region_windows", homes.region_windows),
      ("mem.gauge.homes.landed_records", homes.landed_records),
      (
        "mem.gauge.homes.landed_record_bytes",
        homes.landed_record_bytes,
      ),
    ]);
    rows.extend([
      ("mem.gauge.git.repositories", repositories),
      ("mem.gauge.git.scratch_bytes", git.scratch),
      ("mem.gauge.git.recent_bytes", git.recent),
      ("mem.gauge.git.map_entries", git.map_entries),
      ("mem.gauge.git.charged_bytes", git.charged),
      ("mem.gauge.git.green_heads", heads),
    ]);
    rows
  }

  /// The content store, lent for one step that gives back what something beside a repository's
  /// store holds in it: a hook's view, whose holds outlive no repository entry
  /// (`crate::git_hooks`, A-665 part 2).
  pub(crate) fn content_mut(&mut self) -> Option<&mut ContentStore> {
    self.content.as_mut()
  }

  /// Disjoint mutable borrow of the shard's content store and Mercurial tip-residency table
  /// (`W12-A1a`, R2: zero `RefCell` or detached thread-local state).
  pub(crate) fn content_and_hg_tip_residency_mut(
    &mut self,
  ) -> (
    Option<&mut ContentStore>,
    &mut crate::repository::hg_run::TipResidency,
  ) {
    (self.content.as_mut(), &mut self.hg_tip_residency)
  }

  /// What the stores hold of the shard's budget.
  pub(crate) fn charged(&self) -> u64 {
    self.charged
  }

  /// Repository `id`'s rebuild's progress while it runs: the records it replayed and the names it fetched from the
  /// region, rising as it moves; `None` with no rebuild under way.
  pub(crate) fn rebuild_steps(&self, id: RepositoryId) -> Option<u64> {
    let (_, replayed) = self.rebuild_turns.get(&id)?;
    let replayed = u64::try_from(*replayed).unwrap_or(u64::MAX);
    Some(replayed.saturating_add(self.rebuild_fetched.get(&id).copied().unwrap_or(0)))
  }

  /// Whether repository `id`'s store is being made again from its records, lent to nothing until it is whole.
  pub(crate) fn is_rebuilding(&self, id: RepositoryId) -> bool {
    self.rebuilding.contains(&id)
  }

  /// Repository `id`'s store, if held.
  pub(crate) fn store(&self, id: RepositoryId) -> Option<&RepositoryStore> {
    if self.rebuild_turns.contains_key(&id) {
      return None;
    }
    self.entries.get(&id)
  }

  /// The repositories whose git store this shard holds: a test's way to its repository's id from the shard.
  #[cfg(test)]
  pub(crate) fn git_repositories(&self) -> Vec<RepositoryId> {
    self
      .entries
      .iter()
      .filter(|(_, store)| matches!(store, RepositoryStore::Git(_)))
      .map(|(id, _)| *id)
      .collect()
  }

  /// Repository `id`'s git store with the content store, lent for one step.
  pub(crate) fn git(&mut self, id: RepositoryId) -> Option<(&mut ContentStore, &mut GitStore)> {
    if self.rebuild_turns.contains_key(&id) {
      return None;
    }
    let content = self.content.as_mut()?;
    match self.entries.get_mut(&id)? {
      RepositoryStore::Git(store) => Some((content, store)),
      _ => None,
    }
  }

  /// Repository `id`'s git store with the content store, read.
  pub(crate) fn git_ref(&self, id: RepositoryId) -> Option<(&ContentStore, &GitStore)> {
    if self.rebuild_turns.contains_key(&id) {
      return None;
    }
    let content = self.content.as_ref()?;
    match self.entries.get(&id)? {
      RepositoryStore::Git(store) => Some((content, store)),
      _ => None,
    }
  }

  /// Repository `id`'s Mercurial store with the content store, lent for one step.
  pub(crate) fn mercurial(
    &mut self,
    id: RepositoryId,
  ) -> Option<(&mut ContentStore, &mut HgStore)> {
    let content = self.content.as_mut()?;
    match self.entries.get_mut(&id)? {
      RepositoryStore::Mercurial(store) => Some((content, store)),
      _ => None,
    }
  }

  /// The sequence repository `id`'s next changeset lands at on the changeset log (A-767 C4, C5), taken now so two pushes
  /// landing side by side never share one; none where the repository has no Mercurial or git store here.
  pub(crate) fn next_changeset(&mut self, id: RepositoryId) -> Option<u64> {
    let landed = match self.entries.get_mut(&id)? {
      RepositoryStore::Mercurial(store) => &mut store.landed,
      RepositoryStore::Git(store) => &mut store.landed,
      _ => return None,
    };
    *landed = landed.checked_add(1)?;
    Some(*landed)
  }

  /// The last changeset repository `id`'s store counts landed; none for a store keeping no changeset log's count.
  pub(crate) fn landed_of(&self, id: RepositoryId) -> Option<u64> {
    match self.entries.get(&id)? {
      RepositoryStore::Mercurial(store) => Some(store.landed),
      RepositoryStore::Git(store) => Some(store.landed),
      _ => None,
    }
  }

  /// Counts repository `id`'s landed changesets back to `sequence`: an import given back, its segments unnamed (main's
  /// ruling, decision 2: the next landing takes the last the register names, plus one).
  pub(crate) fn set_landed(&mut self, id: RepositoryId, sequence: u64) {
    match self.entries.get_mut(&id) {
      Some(RepositoryStore::Mercurial(store)) => store.landed = sequence,
      Some(RepositoryStore::Git(store)) => store.landed = sequence,
      _ => {}
    }
  }

  /// Notes that repository `id` landed changeset `sequence` (a recovery reading the register's records).
  pub(crate) fn landed_changeset(&mut self, id: RepositoryId, sequence: u64) {
    match self.entries.get_mut(&id) {
      Some(RepositoryStore::Mercurial(store)) => store.landed = store.landed.max(sequence),
      Some(RepositoryStore::Git(store)) => store.landed = store.landed.max(sequence),
      _ => {}
    }
  }

  /// Repository `id`'s Mercurial store with the content store, read (A-680 part 2: the served view lends from it).
  pub(crate) fn mercurial_ref(&self, id: RepositoryId) -> Option<(&ContentStore, &HgStore)> {
    let content = self.content.as_ref()?;
    match self.entries.get(&id)? {
      RepositoryStore::Mercurial(store) => Some((content, store)),
      _ => None,
    }
  }

  /// How many text pieces read through the node's store are held for waiting drives (C2 stage B part 2).
  #[cfg(test)]
  pub(crate) fn svn_pieces_held(&self) -> usize {
    self.svn_pieces.len()
  }

  /// Repository `id`'s Subversion store, lent for one step.
  pub(crate) fn subversion(&mut self, id: RepositoryId) -> Option<&mut SvnStore> {
    if self.rebuild_turns.contains_key(&id) {
      return None;
    }
    self.svn_unlent(id)
  }

  /// Repository `id`'s Subversion records and the shard's content store, lent together for one step: an import's call,
  /// which reads the records and puts its texts into the store as it reads (`svn_import::texts`). None as
  /// [`VcsStores::subversion`] answers none, or where either is not made.
  pub(crate) fn subversion_with_content(
    &mut self,
    id: RepositoryId,
  ) -> Option<(&mut SvnRecords, &mut ContentStore)> {
    if self.rebuild_turns.contains_key(&id) {
      return None;
    }
    let content = self.content.as_mut()?;
    match self.entries.get_mut(&id)? {
      RepositoryStore::Subversion(store) => Some((store.records.as_mut()?, content)),
      _ => None,
    }
  }

  /// [`VcsStores::subversion`] whether or not the store is lent: a rebuild's own replay reaches it this way.
  fn svn_unlent(&mut self, id: RepositoryId) -> Option<&mut SvnStore> {
    match self.entries.get_mut(&id)? {
      RepositoryStore::Subversion(store) => Some(store),
      _ => None,
    }
  }

  /// Repository `id`'s Subversion records, read; none before its creation's record is replayed.
  /// A fresh HTTP transaction's name in repository `id` (§4.17.4 item 3.1: `svnserve`'s `REV-SEQ`): the youngest
  /// revision it is based on, then this shard's count of the transactions it has named.
  pub(crate) fn dav_transaction_name(&mut self, youngest: u64) -> String {
    self.dav_named = self.dav_named.saturating_add(1);
    format!("{youngest}-{}", self.dav_named)
  }

  /// The name of the HTTP commit the principal keyed `principal` holds in repository `id` that is DeltaV v1's
  /// `activity` (A-766 part 2); none where it holds none by that activity.
  pub(crate) fn dav_commit_of_activity(
    &self,
    id: RepositoryId,
    principal: &[u8],
    activity: &str,
  ) -> Option<String> {
    self
      .dav_commits
      .iter()
      .find(|((repository, _), held)| {
        *repository == id && held.principal == principal && held.commit.activity() == Some(activity)
      })
      .map(|((_, name), _)| name.clone())
  }

  /// Keeps `commit`, named `name`, for repository `id` and the principal keyed `principal`, dropping any other the
  /// same principal left open in it (the field's bound).
  pub(crate) fn begin_dav_commit(
    &mut self,
    id: RepositoryId,
    principal: &[u8],
    name: String,
    (commit, now_ns): (DavCommit, u64),
  ) {
    self.release_idle_dav_commits(now_ns, crate::vcs_http::idle_bound_ns());
    self
      .dav_commits
      .retain(|(repository, _), held| !(*repository == id && held.principal == principal));
    self.dav_commits.insert(
      (id, name),
      DavHeld {
        principal: principal.to_vec(),
        last_ns: now_ns,
        commit,
      },
    );
  }

  /// Releases every HTTP commit idle past `idle_ns` at `now_ns`, the edge's learned idle bound (§4.17.2's reaping, a
  /// client's silence between requests): its client has lost the connection it committed over, as the edge judges a
  /// silence that long, and nothing it made has landed. With no bound learned yet, none is released. Each release is
  /// counted ([`DAV_COMMITS_RELEASED`]).
  pub(crate) fn release_idle_dav_commits(&mut self, now_ns: u64, idle_ns: Option<u64>) {
    let Some(idle_ns) = idle_ns else {
      return;
    };
    let before = self.dav_commits.len();
    self.dav_commits.retain(|_, held| {
      !held.commit.is_idle_reapable() || now_ns.saturating_sub(held.last_ns) <= idle_ns
    });
    for _ in self.dav_commits.len()..before {
      crate::fleet::count_refusal(DAV_COMMITS_RELEASED);
    }
  }

  /// Takes out repository `id`'s transaction `name`, made by the principal keyed `principal`; none for another's.
  pub(crate) fn take_dav_commit(
    &mut self,
    id: RepositoryId,
    principal: &[u8],
    (name, now_ns): (&str, u64),
  ) -> Option<DavCommit> {
    self.release_idle_dav_commits(now_ns, crate::vcs_http::idle_bound_ns());
    let key = (id, name.to_owned());
    if self
      .dav_commits
      .get(&key)
      .is_none_or(|held| held.principal != principal)
    {
      return None;
    }
    self.dav_commits.remove(&key).map(|held| held.commit)
  }

  /// Puts back what [`VcsStores::take_dav_commit`] took, unless it has ended.
  pub(crate) fn keep_dav_commit(
    &mut self,
    id: RepositoryId,
    principal: &[u8],
    name: &str,
    (commit, now_ns): (DavCommit, u64),
  ) {
    if !commit.over() {
      self.dav_commits.insert(
        (id, name.to_owned()),
        DavHeld {
          principal: principal.to_vec(),
          last_ns: now_ns,
          commit,
        },
      );
    }
  }

  /// The git repository whose store here holds pack `pack`, where one does: whose cache a window of it a read brought
  /// back is (`vcs_share::read_backs`, §4.17.5 "The cold trigger"). A scan of this shard's git stores' packs,
  /// `O(repositories × packs)`, asked only on a bring-back, which has already waited on the node's store.
  pub(crate) fn git_holding_pack(&self, pack: &slates_vcs::ContentId) -> Option<RepositoryId> {
    self.entries.iter().find_map(|(id, entry)| match entry {
      RepositoryStore::Git(store) if store.repository.packs().any(|(held, _)| held == *pack) => {
        Some(*id)
      }
      _ => None,
    })
  }

  /// The Subversion repository whose records keep the text `identity` stored on the node's store (C2 stage B), where
  /// one held here does: whose changesets a let-go window of it is read back from (A-760 (b) 4d).
  pub(crate) fn subversion_storing(&self, identity: &[u8; 32]) -> Option<RepositoryId> {
    self.entries.iter().find_map(|(id, entry)| match entry {
      RepositoryStore::Subversion(store)
        if !self.rebuild_turns.contains_key(id)
          && store
            .records
            .as_ref()
            .is_some_and(|records| records.stored_len(identity).is_some()) =>
      {
        Some(*id)
      }
      _ => None,
    })
  }

  /// Every live Mercurial repository on this shard (excluding any currently rebuilding): whose
  /// changesets a let-go window of a named Mercurial file text can be read back from (A-760).
  pub(crate) fn mercurial_repositories(&self) -> Vec<RepositoryId> {
    self
      .entries
      .iter()
      .filter_map(|(id, entry)| match entry {
        RepositoryStore::Mercurial(_) if !self.rebuild_turns.contains_key(id) => Some(*id),
        _ => None,
      })
      .collect()
  }

  pub(crate) fn subversion_records(&self, id: RepositoryId) -> Option<&SvnRecords> {
    if self.rebuild_turns.contains_key(&id) {
      return None;
    }
    match self.entries.get(&id)? {
      RepositoryStore::Subversion(store) => store.records.as_ref(),
      _ => None,
    }
  }
}

/// The git format a repository's record names: SHA-1 or SHA-256; none for the revisions Subversion numbers.
pub(crate) fn git_format(format: DbFormat) -> Option<ObjectFormat> {
  match format {
    DbFormat::Sha1 => Some(ObjectFormat::Sha1),
    DbFormat::Sha256 => Some(ObjectFormat::Sha256),
    DbFormat::Revisions => None,
  }
}

/// The key a green has in its repository's git store (module docs): its volume id's partition and counter, the id's
/// serial (`slates_db::catalog::VolumeId::serial`), so the repository index finds the member a key names
/// (`Repositories::member_keyed`) without a walk.
pub(crate) fn green_key(green: DbVolumeId) -> u64 {
  green.serial()
}

/// Makes `record`'s store on its owner shard, beside its record (module docs): empty, so it charges nothing yet but
/// the objects its entries hold in the partition's register, which a recovery finds there ([`settle_objects`]). A store
/// held already is kept.
pub(crate) fn make(state: &mut ShardState, record: &RepositoryRecord) {
  let window = state.store.content.chunk_bytes();
  if made(&mut state.vcs_stores, record, window).is_err() {
    state.count(STORE_UNMADE, 1);
  }
  settle_objects(state, record.id);
}

/// [`make`]'s step over the stores, the content store made at the first repository with the content plane's `window`.
fn made(stores: &mut VcsStores, record: &RepositoryRecord, window: usize) -> Result<(), Unmade> {
  stores.content_made(window).map_err(|_| Unmade)?;
  let window = stores.content.as_ref().map_or(window, ContentStore::window);
  let store = match record.tool {
    VcsTool::Git => {
      let format = git_format(record.format).ok_or(Unmade)?;
      let mut git = GitStore::new(format);
      git.store_rev = stores.next_generation();
      // The map, the trees and the commits split by the content store's own window, which their types' names carry
      // (A-647, A-664 part 2).
      git.paths = paths::declare(window);
      git.trees = paths::declare_trees(format, window);
      git.commits = Some(commits::declare(format, window));
      RepositoryStore::Git(Box::new(git))
    }
    VcsTool::Mercurial => RepositoryStore::Mercurial(Box::new(HgStore {
      generation: stores.next_generation(),
      ..HgStore::default()
    })),
    VcsTool::Subversion => RepositoryStore::Subversion(Box::new(SvnStore {
      generation: stores.next_generation(),
      ..SvnStore::default()
    })),
  };
  stores.entries.entry(record.id).or_insert(store);
  Ok(())
}

/// A store not made ([`made`]).
struct Unmade;

mod room {
  use crate::state::ShardState;

  /// Bytes the shard's budget could admit after charging held image frees (§4.2).
  /// Constructible only through [`admittable_room`], so callers sharing one pool scan across
  /// [`super::observed_in_room`] and [`super::within_known_room`] cannot bypass
  /// `content_holder::charge_held`.
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub(crate) struct AdmittableRoom(u64);

  impl AdmittableRoom {
    /// The admittable byte count measured after charging held image frees.
    pub(crate) const fn bytes(self) -> u64 {
      self.0
    }
  }

  /// Charges held image frees to the shard's budget (§4.2) and reads the resulting admittable room
  /// once so callers can share a single pool scan between [`super::observed_in_room`] and
  /// [`super::within_known_room`] without bypassing `content_holder::charge_held`.
  pub(crate) fn admittable_room(state: &mut ShardState) -> AdmittableRoom {
    crate::content_holder::charge_held(state);
    AdmittableRoom(state.store.admittable())
  }
}

pub(crate) use room::{AdmittableRoom, admittable_room};

/// Runs `step` with repository `id`'s miss-ratio curve lent to the shard's content store, so every content its step
/// reads is noted in it (A-724 piece 2d; §4.17.5 "Learned demand"): taken from its usage row, bounded to the windows
/// its floor holds ([`curve_keys_in_room`]), lent for the step and given back, the curve lent before restored, so a
/// step inside a step is noted in its own repository's. Uses an [`AdmittableRoom`] measured via [`admittable_room`]
/// and clock reading `now`, avoiding a second cross-shard pool scan and clock read when the caller also lends that
/// room. With no content store made yet, `step` runs unobserved.
pub(crate) fn observed_in_room<R>(
  state: &mut ShardState,
  id: RepositoryId,
  (admittable, now): (AdmittableRoom, u64),
  step: impl FnOnce(&mut ShardState) -> R,
) -> R {
  let Some(granule) = state
    .vcs_stores
    .content()
    .map(|content| u64::try_from(content.window()).unwrap_or(u64::MAX))
  else {
    return step(state);
  };
  let capacity = curve_keys_in_room(state, admittable);
  let curve = state.vcs_usage.take_curve(&id, (capacity, granule), now);
  let before = state
    .vcs_stores
    .content()
    .and_then(|content| content.observe(Some(curve)));
  let answer = step(state);
  let lent = state
    .vcs_stores
    .content()
    .and_then(|content| content.observe(before));
  if let Some(curve) = lent {
    state.vcs_usage.put_curve(&id, curve);
  }
  answer
}

/// The sampled keys a repository's curve keeps (A-724 piece 2d): the content windows its floor of the shard's room
/// holds, `room / (repositories served × window)`, at least one, computed from an [`AdmittableRoom`] measured via
/// [`admittable_room`]. A curve need resolve no more than its floor could cache: a working set that fits it is sampled
/// whole, a larger one at that resolution, the curve costing about `56 / window` of the floor (0.09% at a 64 KiB
/// window). Measured accuracy (`slates_vcs::mrc`): 8,000 keys, a floor of about 512 MiB, erred 0.008 to 0.049; a
/// smaller floor's curve is coarser.
fn curve_keys_in_room(state: &ShardState, admittable: AdmittableRoom) -> usize {
  let served = u64::try_from(state.vcs_usage.rows().count())
    .unwrap_or(u64::MAX)
    .max(1);
  let window = state
    .vcs_stores
    .content()
    .map_or(1, |content| {
      u64::try_from(content.window()).unwrap_or(u64::MAX)
    })
    .max(1);
  let keys = admittable
    .bytes()
    .checked_div(served)
    .and_then(|floor| floor.checked_div(window))
    .unwrap_or(0);
  usize::try_from(keys).unwrap_or(usize::MAX).max(1)
}

/// Frees repository `id`'s store with the repository (module docs): an import of it under way given back first
/// ([`hg_import::abandon`], [`svn_import::abandon`]), then every hold of its rows, tables, versions and derived values
/// given back to the content store, then the shard's charge trued up to what remains. A refusal while giving back is
/// counted, and the rest is given back.
pub(crate) fn free(state: &mut ShardState, id: RepositoryId) {
  state.vcs_replica_records.remove(&id);
  // A git or Subversion rebuild under way ends with its store: its task finds its turns gone and stops.
  if state.vcs_stores.rebuild_turns.remove(&id).is_some() {
    state.vcs_stores.rebuilding.remove(&id);
  }
  abandon_git_replay(state, id);
  state.vcs_stores.svn_replays.remove(&id);
  state.vcs_stores.svn_fetched.remove(&id);
  paths::whole_build::abandon(state, id);
  hg_import::abandon(state, id);
  git_encode::abandon(state, id);
  git_derive::abandon(state, id);
  svn_import::abandon(state, id);
  if let Some(charged) = state.vcs_stores.objects_charged.remove(&id) {
    state.store.budget.credit_retention(charged);
  }
  state.vcs_stores.unrecovered.remove(&id);
  state.vcs_stores.replica_begun.remove(&id);
  state.vcs_stores.replay_aways.remove(&id);
  state.vcs_usage.forget(&id);
  keep_held_svn(&mut state.vcs_stores, id);
  if !release_charged(state, id) {
    state.count(RELEASE_REFUSED, 1);
  }
  settle(state);
  crate::repository::hg_run::release_repo_tip_residency(state, id);
}

/// The holds repository `id`'s git records keep of the names and the packs they name (version 5, A-767 C5; A-824):
/// each record holds one of each, taken when it was written (`put_names`, `hold_for_record`) or replayed. The records'
/// own, so never [`free`]'s, which a rebuild runs before it replays the same records: a repository's destroy reads them
/// here while its register still names them, and lets them go once its destroy is recorded (A-843,
/// `crate::repository::destroy_repository`). Nothing for a repository of another tool, or one whose store is not held
/// here.
pub(crate) fn record_holds(state: &ShardState, id: RepositoryId) -> Vec<slates_vcs::ContentId> {
  let Some(format) = state
    .vcs_stores
    .git_ref(id)
    .map(|(_, git)| git.repository.format())
  else {
    return Vec::new();
  };
  object_records(&state.db, &state.vcs_replica_records, id)
    .filter(|bytes| !owed::is_owed(bytes) && !lfs_record::is_lfs(bytes))
    .filter_map(|bytes| Record::decode(bytes, format).ok())
    .flat_map(|record| {
      record
        .named
        .into_iter()
        .chain(record.packed)
        .map(|(identity, _)| identity)
    })
    .collect()
}

/// Lets go of every hold [`record_holds`] names for repository `id`, as its destroy does.
#[cfg(test)]
pub(crate) fn release_record_holds(state: &mut ShardState, id: RepositoryId) {
  for identity in record_holds(state, id) {
    release_names(state, &identity);
  }
}

/// Trues the shard's charge for repository `id`'s entries' objects up to what the partition's register holds of them
/// (A-662; `Repositories::objects_bytes`): the repository's content is charged to its owner shard's memory budget, as
/// its tool store is, so a repository's bound is what its shard can hold, never the partition's merge budget. A charge
/// the budget would not take is counted ([`CHARGE_SHORT`]) and kept as charged, as the store's own true-up keeps it.
pub(crate) fn settle_objects(state: &mut ShardState, id: RepositoryId) {
  // A replica store's records are charged as the owner's are (`replica`): what this node holds of them.
  let held = match state.vcs_replica_records.get(&id) {
    Some(records) => records
      .iter()
      .map(Vec::len)
      .fold(0usize, usize::saturating_add),
    None => state.db.partition().repositories().objects_bytes(id),
  };
  let held = u64::try_from(held).unwrap_or(u64::MAX);
  let charged = state
    .vcs_stores
    .objects_charged
    .get(&id)
    .copied()
    .unwrap_or(0);
  if held > charged {
    let more = held.saturating_sub(charged);
    state.store.make_room(more);
    if state.store.budget.charge_retention(more).is_err() {
      state.count(CHARGE_SHORT, 1);
    }
  } else {
    state
      .store
      .budget
      .credit_retention(charged.saturating_sub(held));
  }
  if held == 0 {
    state.vcs_stores.objects_charged.remove(&id);
  } else {
    state.vcs_stores.objects_charged.insert(id, held);
  }
}

impl VcsStores {
  /// What repository `id`'s entries' objects hold of the shard's budget ([`settle_objects`]).
  pub(crate) fn objects_charged(&self, id: RepositoryId) -> u64 {
    self.objects_charged.get(&id).copied().unwrap_or(0)
  }
}

/// Whether the shard's budget could admit `bytes` more of a repository's entries' objects now ([`settle_objects`]):
/// what an append asks before its entry is judged; the bytes it could admit otherwise.
pub(crate) fn admit_objects(state: &ShardState, bytes: usize) -> Result<(), u64> {
  let room = state.store.admittable();
  if u64::try_from(bytes).unwrap_or(u64::MAX) > room {
    return Err(room);
  }
  Ok(())
}

/// Subversion repository `id`'s records kept aside with their charge as its store is freed, where a fetch holds their
/// generation (A-749, §4.17.1 "A fetch's answer" rule 4): the fetch ends on the records it began on, whatever rebuilds
/// or removes the store meanwhile, and the last hold's release gives them and their charge back ([`release_svn_hold`]).
fn keep_held_svn(stores: &mut VcsStores, id: RepositoryId) {
  let Some(RepositoryStore::Subversion(store)) = stores.entries.get_mut(&id) else {
    return;
  };
  if !stores.svn_holders.contains_key(&store.generation) {
    return;
  }
  if let Some(records) = store.records.take() {
    let charged = core::mem::take(&mut store.charged);
    stores
      .svn_held
      .insert(store.generation, (id, records, charged));
  }
}

/// A fetch's hold on Subversion repository `id`'s store as it is now (A-749 rule 4): its generation, counted held;
/// none when its records are not lent here.
pub(crate) fn hold_svn(stores: &mut VcsStores, id: RepositoryId) -> Option<u64> {
  stores.subversion_records(id)?;
  let generation = stores.subversion(id)?.generation;
  let holders = stores.svn_holders.entry(generation).or_insert(0);
  *holders = holders.saturating_add(1);
  Some(generation)
}

/// Gives back one hold on `generation` ([`hold_svn`]): at the last, the records kept aside for it, if its store was
/// freed meanwhile, are dropped and their charge given back to the shard's budget.
pub(crate) fn release_svn_hold(state: &mut ShardState, generation: u64) {
  let stores = &mut state.vcs_stores;
  match stores.svn_holders.get_mut(&generation) {
    Some(holders) if *holders > 1 => {
      *holders = holders.saturating_sub(1);
      return;
    }
    Some(_) => {
      stores.svn_holders.remove(&generation);
    }
    None => return,
  }
  if let Some((_, _, charged)) = stores.svn_held.remove(&generation) {
    state.store.budget.credit_retention(charged);
  }
}

/// The records a fetch's hold on repository `id`'s `generation` reads (A-749 rule 4): those kept aside when its store
/// was freed, else the store's own while it is that generation and lent; none otherwise.
pub(crate) fn held_svn_records(
  stores: &VcsStores,
  id: RepositoryId,
  generation: u64,
) -> Option<&SvnRecords> {
  if let Some((held, records, _)) = stores.svn_held.get(&generation) {
    return (*held == id).then_some(records);
  }
  let records = stores.subversion_records(id)?;
  match stores.entries.get(&id)? {
    RepositoryStore::Subversion(store) if store.generation == generation => Some(records),
    _ => None,
  }
}

/// [`release`], the Subversion records' charge given back to the shard's budget first (A-655 part 2b).
fn release_charged(state: &mut ShardState, id: RepositoryId) -> bool {
  if let Some(store) = state.vcs_stores.subversion(id) {
    let charged = core::mem::take(&mut store.charged);
    state.store.budget.credit_retention(charged);
  }
  release(&mut state.vcs_stores, id)
}

/// Gives back everything repository `id`'s store holds; whether every hold went back.
fn release(stores: &mut VcsStores, id: RepositoryId) -> bool {
  let (Some(entry), Some(content)) = (stores.entries.remove(&id), stores.content.as_mut()) else {
    return true;
  };
  match entry {
    RepositoryStore::Git(store) => {
      stores.generations = stores.generations.max(store.store_rev);
      let versions = content.discharge(store.charged).is_ok();
      // Every head's map is released, whichever fails: no short circuit.
      let mut maps = true;
      for head in store.heads.values() {
        maps &= paths::release_head(content, head);
      }
      let lfs = store.lfs.release(content).is_ok();
      store.repository.release(content).is_ok() && versions && maps && lfs
    }
    RepositoryStore::Mercurial(store) => store.index.release(content).is_ok(),
    RepositoryStore::Subversion(_) => true,
  }
}

/// Lends the stores room for one step (module docs): the arena grown by `bytes` from its pool where it can be, then
/// every byte the shard's budget could admit now given to the content store as room beside what it holds.
///
/// Room asked while the shard's chunk store is lent ([`lent_state`]) is out of reach: the store left in its place is a
/// placeholder whose arena has no pool, so it could grow nothing, and the step would have only the arena's slack, which a
/// publication's give-back (`Store::release_idle`) shrinks. So every put of the step is refused
/// `ContentRefused::OutOfReach` instead, at its first byte, and the caller makes its room outside the lend
/// ([`within_budget`] lends the chunks itself). Before 2026-11-23 a home's bring-back and the works' read-backs asked
/// inside one and were refused `OverBudget` only once the slack ran out (w-tsan: 2 runs of 100 at a load of 47).
fn lend(store: &mut Store, stores: &mut VcsStores, bytes: u64) {
  if bytes > 0 && stores.chunks_lent {
    let charged = stores.charged;
    if let Some(content) = stores.content.as_mut() {
      content.set_budget_out_of_reach(charged);
    }
    return;
  }
  store.make_room(bytes);
  let room = store.admittable();
  let budget = stores.charged.saturating_add(room);
  if let Some(content) = stores.content.as_mut() {
    content.set_budget(budget);
  }
}

/// Trues the shard's charge up to what the content store holds after a step, and sets the content store's budget back
/// to what is charged (module docs). Whether the shard took every byte the step held ([`CHARGE_SHORT`] otherwise).
fn settle_in(store: &mut Store, stores: &mut VcsStores) -> bool {
  let used = stores.content.as_ref().map_or(0, ContentStore::used);
  let mut whole = true;
  if used > stores.charged {
    let more = used.saturating_sub(stores.charged);
    store.make_room(more);
    if store.budget.charge_retention(more).is_ok() {
      stores.charged = used;
    } else {
      whole = false;
    }
  } else {
    store
      .budget
      .credit_retention(stores.charged.saturating_sub(used));
    stores.charged = used;
  }
  let charged = stores.charged;
  if let Some(content) = stores.content.as_mut() {
    content.set_budget(charged);
  }
  whole
}

/// [`settle_in`] over the shard's state, counting a charge the budget would not take.
pub(crate) fn settle(state: &mut ShardState) {
  if !settle_in(&mut state.store, &mut state.vcs_stores) {
    state.count(CHARGE_SHORT, 1);
  }
  count_region_restored(state);
}

/// Counts what the content store's making took back of a recovery's region holds ([`VcsStores::content_made`], which may
/// run in any step after the recovery: the store is made by its first use), and logs the ones it could not: a region
/// hold is the pin that keeps a landed window in RAM (goal 93 item 2b, main 01a20182's ruling of 2026-11-22 07:33).
fn count_region_restored(state: &mut ShardState) {
  if state.vcs_stores.region_restored.0 == 0 && state.vcs_stores.region_restored.1.is_empty() {
    return;
  }
  let (held, unheld) = std::mem::take(&mut state.vcs_stores.region_restored);
  state.count(REGION_HOLDS_RESTORED, held);
  if let Some(first) = unheld.first() {
    state.count(
      REGION_HOLDS_UNRESTORED,
      u64::try_from(unheld.len()).unwrap_or(u64::MAX),
    );
    slates_machine::log_line!(
      "slates-server: partition {}: {} region holds of the shard image not taken back (the first {first:?}): their windows \
       are no longer pinned for the region",
      state.partition,
      unheld.len()
    );
  }
}

/// The room a Subversion repository's records may grow into now: what they hold, charged, and every byte the shard's
/// budget could admit; their index's entries those it holds and as many more as those bytes could hold at the fewest
/// an entry takes (`Index::ENTRY_BYTES`, module docs).
fn svn_room(store: &Store, charged: u64, entries: usize) -> SvnRoom {
  let room = store.admittable();
  let more = usize::try_from(room)
    .unwrap_or(usize::MAX)
    .checked_div(SvnIndex::ENTRY_BYTES)
    .unwrap_or(0);
  SvnRoom {
    entries: entries.saturating_add(more),
    bytes: charged.saturating_add(room),
  }
}

/// Lends repository `id`'s Subversion records room for one step that brings `bytes` (A-655 part 2b; module docs,
/// "Subversion"): the arena grown by them from its pool where it can be, then the room [`svn_room`] derives. Whether
/// its records are held here.
pub(crate) fn lend_svn(state: &mut ShardState, id: RepositoryId, bytes: u64) -> bool {
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  let Some(svn) = vcs_stores.subversion(id) else {
    return false;
  };
  let Some(records) = svn.records.as_mut() else {
    return false;
  };
  store.make_room(bytes);
  records.set_room(svn_room(store, svn.charged, records.index().entries()));
  true
}

/// Charges `bytes` repository `id`'s Subversion records are about to hold to the shard's budget, before the step that
/// grows them appends (A-655 part 2b), so its append is lent only what remains; refused with the bytes the budget could
/// admit, nothing charged.
pub(crate) fn reserve_svn(state: &mut ShardState, id: RepositoryId, bytes: u64) -> Result<(), u64> {
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  let Some(svn) = vcs_stores.subversion(id) else {
    return Err(0);
  };
  store.make_room(bytes);
  if store.budget.charge_retention(bytes).is_err() {
    return Err(store.admittable());
  }
  svn.charged = svn.charged.saturating_add(bytes);
  Ok(())
}

/// Gives back a reservation ([`reserve_svn`]) whose step was refused before its records grew.
pub(crate) fn unreserve_svn(state: &mut ShardState, id: RepositoryId, bytes: u64) {
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  if let Some(svn) = vcs_stores.subversion(id) {
    let given = bytes.min(svn.charged);
    svn.charged = svn.charged.saturating_sub(given);
    store.budget.credit_retention(given);
  }
}

/// Trues the shard's charge up to what repository `id`'s Subversion records hold after a step, and sets their room back
/// to what they hold (A-655 part 2b), counting a charge the budget would not take ([`CHARGE_SHORT`]).
pub(crate) fn settle_svn(state: &mut ShardState, id: RepositoryId) {
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  let whole = vcs_stores
    .subversion(id)
    .is_none_or(|svn| settle_records(store, svn));
  if !whole {
    state.count(CHARGE_SHORT, 1);
  }
}

/// [`settle_svn`]'s step over one store: whether the shard took every byte the records hold.
fn settle_records(store: &mut Store, svn: &mut SvnStore) -> bool {
  let Some(records) = svn.records.as_mut() else {
    return true;
  };
  let held = records.held();
  let mut whole = true;
  if held > svn.charged {
    let more = held.saturating_sub(svn.charged);
    store.make_room(more);
    if store.budget.charge_retention(more).is_ok() {
      svn.charged = held;
    } else {
      whole = false;
    }
  } else {
    store
      .budget
      .credit_retention(svn.charged.saturating_sub(held));
    svn.charged = held;
  }
  records.set_room(SvnRoom {
    entries: records.index().entries(),
    bytes: svn.charged,
  });
  whole
}

/// Runs `step` over the stores with the room [`lend`] gives for `bytes`, then settles: a push's
/// steps here, and a hook's view opened and sealed over the store (`crate::git_hooks`, A-665
/// part 2).
pub(crate) fn within_budget<T>(
  state: &mut ShardState,
  bytes: u64,
  step: impl FnOnce(&mut VcsStores) -> T,
) -> T {
  // The frees held for an image counted before the room is lent (§4.2: their blocks are resident).
  crate::content_holder::charge_held(state);
  if bytes > 0 && state.vcs_stores.chunks_lent {
    state.count(ROOM_OUT_OF_REACH, 1);
  }
  lend(&mut state.store, &mut state.vcs_stores, bytes);
  let answer = {
    let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
    step(&mut *lent.stores)
  };
  settle(state);
  answer
}

/// Like [`within_budget`] with `bytes = 0`, reusing an [`AdmittableRoom`] measured via
/// [`admittable_room`] (so held image frees are charged before room is read, §4.2) while sharing
/// a single pool scan with [`observed_in_room`].
pub(crate) fn within_known_room<T>(
  state: &mut ShardState,
  admittable: AdmittableRoom,
  step: impl FnOnce(&mut VcsStores) -> T,
) -> T {
  let budget = state.vcs_stores.charged.saturating_add(admittable.bytes());
  if let Some(content) = state.vcs_stores.content.as_mut() {
    content.set_budget(budget);
  }
  let answer = {
    let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
    step(&mut *lent.stores)
  };
  settle(state);
  answer
}

impl VcsStores {
  /// Makes the shard's content store if it has none, over the windows' storage it was given (`with_windows`) or the
  /// heap's, with the content plane's `window`: what a first repository, or a first window homed here, makes.
  pub(crate) fn content_made(&mut self, window: usize) -> Result<(), slates_vcs::ContentRefused> {
    if self.content.is_none() {
      let content = match self.window_storage.take() {
        Some(storage) => ContentStore::with_storage(self.charged, window, storage),
        None => ContentStore::new(self.charged, window),
      }?;
      self.content = Some(content);
      // A recovery's windows let go, then its lists and names (a3b), over the windows the storage handed back: counted
      // by the owner. The windows let go first, since a list holds the nodes it names.
      let aways = std::mem::take(&mut self.restored_aways);
      let unnumbered = std::mem::take(&mut self.restored_aways_unnumbered);
      let unnumbered_offered = u64::try_from(unnumbered.len()).unwrap_or(u64::MAX);
      let (mut offered, mut refused) = (
        u64::try_from(aways.len())
          .unwrap_or(u64::MAX)
          .saturating_add(unnumbered_offered),
        0u64,
      );
      if let Some(content) = self.content.as_mut() {
        refused = content.restore_away(aways);
        let left_out = content.restore_away_renumbered(unnumbered);
        refused = refused.saturating_add(left_out);
        self.aways_renumbered = unnumbered_offered.saturating_sub(left_out);
      }
      if let (Some((lists, names)), Some(content)) =
        (self.restored_nodes.take(), self.content.as_mut())
      {
        offered = offered.saturating_add(
          u64::try_from(lists.len().saturating_add(names.len())).unwrap_or(u64::MAX),
        );
        refused = refused.saturating_add(content.restore_nodes(lists, names));
      }
      if offered > 0 {
        self.nodes_restored = (offered.saturating_sub(refused), refused);
      }
      if let Some(content) = self.content.as_mut() {
        let region = std::mem::take(&mut self.restored_region);
        let (held, refused) = homes::restore_region_holds(content, &region);
        self.region_restored = (held, refused);
      }
    }
    Ok(())
  }

  /// Whether the shard's chunk store is lent to the content store now ([`Lent`]): inside a step's lend.
  pub(crate) fn chunks_lent(&self) -> bool {
    self.chunks_lent
  }

  /// Lends `chunks` to the content store's windows, or to the storage a content store not made yet will keep them in,
  /// so a store made inside the step finds it lent (`Lent`): whether it took them.
  fn lend_in(&mut self, chunks: &mut slates_vfs::content::ChunkStore) -> bool {
    let took = match (self.content.as_mut(), self.window_storage.as_mut()) {
      (Some(content), _) => content.lend_in(chunks),
      (None, Some(storage)) => storage.lend_in(chunks),
      (None, None) => false,
    };
    self.chunks_lent |= took;
    took
  }

  /// Hands back what [`VcsStores::lend_in`] took, from the content store or the storage not made into one yet.
  fn hand_back(&mut self, chunks: &mut slates_vfs::content::ChunkStore) -> bool {
    let handed = match (self.content.as_mut(), self.window_storage.as_mut()) {
      (Some(content), _) => content.hand_back(chunks),
      (None, Some(storage)) => storage.hand_back(chunks),
      (None, None) => false,
    };
    self.chunks_lent &= !handed;
    handed
  }
}

/// A content store's lists, each by identity with its bytes, and its names, an object's identity with its root, as a
/// shard image carried them (A-727 slice a3b).
type RestoredNodes = (
  Vec<(slates_vcs::ContentId, Vec<u8>)>,
  Vec<(slates_vcs::ContentId, slates_vcs::ContentId)>,
);

/// The shard's chunk store lent to the repository content store for one step (A-727 slice a2, `arena_windows`): taken
/// in when made, handed back when dropped, so no path out of the step keeps it, and the shard budget extended by what
/// the step's puts grew the arena from its pool. A lend inside a lend takes nothing and hands nothing back; with no
/// content store made yet, the storage it will be made over is lent.
pub(crate) struct Lent<'a> {
  /// The shard's chunk store, or the placeholder the content store left in its place while it is lent.
  chunks: &'a mut slates_vfs::content::ChunkStore,
  /// The shard's budget, extended by the arena's growth at the end.
  budget: &'a mut slates_mem::budget::ShardBudget,
  /// The stores the step runs over.
  pub(crate) stores: &'a mut VcsStores,
  /// The arena's capacity when lent, if this lend took the chunk store in.
  took: Option<usize>,
}

impl<'a> Lent<'a> {
  /// Lends the chunk store of `store` to the content store of `stores` for as long as this lives.
  pub(crate) fn new(store: &'a mut Store, stores: &'a mut VcsStores) -> Lent<'a> {
    let Store {
      content, budget, ..
    } = store;
    let took = lend_chunks(content, stores, budget.debt());
    Lent {
      chunks: content,
      budget,
      stores,
      took,
    }
  }
}

impl Drop for Lent<'_> {
  fn drop(&mut self) {
    hand_chunks_back(self.chunks, self.budget, self.stores, self.took);
  }
}

/// The shard's chunk store taken in by [`take_chunks`], for [`give_chunks`] to hand back.
#[derive(Debug)]
#[must_use = "a chunk store taken in is handed back by give_chunks"]
pub(crate) struct Taken(Option<usize>);

/// Lends the shard's chunk store to its content store for a caller that holds the state across a serving call whose
/// reads are `&self` (`lfs::ShardObjects`): handed back by [`give_chunks`].
pub(crate) fn take_chunks(state: &mut ShardState) -> Taken {
  let debt = state.store.budget.debt();
  Taken(lend_chunks(
    &mut state.store.content,
    &mut state.vcs_stores,
    debt,
  ))
}

/// Hands back what [`take_chunks`] took, the shard budget extended by the arena's growth.
pub(crate) fn give_chunks(state: &mut ShardState, taken: Taken) {
  let ShardState {
    store, vcs_stores, ..
  } = state;
  hand_chunks_back(&mut store.content, &mut store.budget, vcs_stores, taken.0);
}

/// Lends `chunks` to `stores`: the arena's capacity then, if taken. A put the arena has no block for may grow it during
/// the lend by what its pool could give less the pressure `debt` any growth takes on (§4.2 atomic admission,
/// `ChunkArena::make_room`'s rule; `arena_windows::ChunkWindows::set_growth_room`).
fn lend_chunks(
  chunks: &mut slates_vfs::content::ChunkStore,
  stores: &mut VcsStores,
  debt: u64,
) -> Option<usize> {
  let capacity = chunks.arena().capacity();
  let room = u64::try_from(chunks.arena().claimable())
    .unwrap_or(u64::MAX)
    .saturating_sub(debt);
  let took = stores.lend_in(chunks);
  if took && let Some(windows) = chunk_windows_mut(stores) {
    windows.set_growth_room(room);
  }
  took.then_some(capacity)
}

/// Hands back what [`lend_chunks`] took, `budget` extended by what the arena grew meanwhile, the debt taken on.
fn hand_chunks_back(
  chunks: &mut slates_vfs::content::ChunkStore,
  budget: &mut slates_mem::budget::ShardBudget,
  stores: &mut VcsStores,
  took: Option<usize>,
) {
  let Some(before) = took else {
    return;
  };
  stores.hand_back(chunks);
  let grown = chunks.arena().capacity().saturating_sub(before);
  if grown > 0 {
    // As `ChunkArena::make_room` does: the growth extends the budget and takes the pressure debt on as hold.
    budget.extend(u64::try_from(grown).unwrap_or(u64::MAX));
    budget.absorb_debt();
  }
}

/// Runs `read` over the stores, read only, with the room [`lend`] gives: what a step that parses objects needs, since
/// A-614's store lists a tree, a tag or a commit within the content store's room (`ContentStore::room`), as A-638's view
/// does, and a settled store has none, its budget being what it holds. Read only, the stores hold after it what they
/// held before, so the room lent is given back and nothing is charged.
pub(crate) fn lent_to_read<T>(
  (store, stores): (&mut Store, &mut VcsStores),
  read: impl FnOnce(&VcsStores) -> T,
) -> T {
  lend(store, stores, 0);
  let answer = {
    let lent = Lent::new(&mut *store, stores);
    read(&*lent.stores)
  };
  set_back(stores);
  answer
}

/// [`lent_to_read`] over the whole shard's state: what a step needs that reads the stores beside the shard's greens and
/// records, as git's push judges each command over the greens, its repository's store and its quarantine at once
/// (A-654). Read only, so the room lent is given back and nothing is charged.
pub(crate) fn with_room<T>(state: &mut ShardState, read: impl FnOnce(&ShardState) -> T) -> T {
  lend(&mut state.store, &mut state.vcs_stores, 0);
  let answer = lent_state(state, |state| read(state));
  set_back(&mut state.vcs_stores);
  answer
}

/// Runs `step` over the whole shard state with the shard's chunk store lent to the repository content store (`Lent`'s
/// rule, for a step that needs more of the state than the stores): taken in before and handed back after, nothing
/// between the two able to leave another way. Within it the volume store's chunk store is the placeholder, so the step
/// grows nothing and reads no volume chunk; [`lend`] runs before it, and room asked within it (a [`within_budget`] of
/// any byte) is refused `ContentRefused::OutOfReach` at its first put, since the pool went with the chunks.
pub(crate) fn lent_state<T>(state: &mut ShardState, step: impl FnOnce(&mut ShardState) -> T) -> T {
  let debt = state.store.budget.debt();
  let took = lend_chunks(&mut state.store.content, &mut state.vcs_stores, debt);
  let answer = step(state);
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  hand_chunks_back(&mut store.content, &mut store.budget, vcs_stores, took);
  answer
}

/// Scoped owner of a git [`Repository`]'s shared `waiting` cell for one synchronous shard turn:
/// clears any stale wait on entry, captures the current turn's own
/// [`slates_git::store::packed::Waited`] via [`Self::take`], and drains the cell on drop so early
/// returns never leak a wait across concurrent tasks.
#[must_use = "the scope guards Repository::waiting only while held"]
pub(crate) struct WaitingScope<R: core::borrow::Borrow<Repository>> {
  repository: R,
}

impl<R: core::borrow::Borrow<Repository>> WaitingScope<R> {
  /// Clears any stale wait on `repository` and guards the remainder of the current shard turn.
  pub(crate) fn enter(repository: R) -> Self {
    let _ = repository.borrow().waiting();
    Self { repository }
  }

  /// Synchronously drains and returns the let-go window noted during this turn, if any.
  pub(crate) fn take(self) -> Option<slates_git::store::packed::Waited> {
    self.repository.borrow().waiting()
  }
}

impl WaitingScope<&mut Repository> {
  /// Borrows the guarded repository mutably for operations that take `&mut Repository` (such as
  /// `Repository::stage_turn` and `Encoding::advance`).
  pub(crate) fn repository_mut(&mut self) -> &mut Repository {
    self.repository
  }
}

impl<R: core::borrow::Borrow<Repository>> Drop for WaitingScope<R> {
  fn drop(&mut self) {
    let _ = self.repository.borrow().waiting();
  }
}

/// A lender of a shard's state its caller holds already (`crate::vcs_http::git::ShardLender`): a recovery's, which owns
/// the state through its replays and has no thread-local state to lend from, so a step that the daemon runs over
/// `ThisShard` runs over the same state there (an hg revision's bring-back, `hg_push::bring_back_on`).
pub(crate) struct HeldShard<'s>(pub(crate) &'s mut ShardState);

impl crate::vcs_http::git::ShardLender for HeldShard<'_> {
  fn lend<R>(&mut self, step: impl FnOnce(&mut ShardState) -> R) -> Option<R> {
    Some(step(self.0))
  }
}

/// Sets the content store's budget back to what is charged after a read lent room ([`lent_to_read`], [`with_room`]).
fn set_back(stores: &mut VcsStores) {
  let charged = stores.charged;
  if let Some(content) = stores.content.as_mut() {
    content.set_budget(charged);
  }
}

/// A git push in its quarantine (§4.17.2 "A push" item 3): each object admitted to the repository's store as it comes
/// and noted for the push's record, which an append writes as it commits ([`SealedPush::record`]).
#[derive(Debug)]
pub(crate) struct GitPush {
  /// The repository.
  repository: RepositoryId,
  /// The objects, in quarantine.
  push: Push,
  /// The record, as written so far.
  record: RecordWriter,
}

/// Origin metadata kept parallel to [`SealedPush::moves`] so [`SealedPush::restore_uncommitted_prepared`]
/// restores pre-admitted moves with their original [`StagedBase`] without cloning on the happy path
/// or leaking retired minted green ids from a failed batch.
#[derive(Clone, Copy, Debug)]
struct AdmittedOrigin {
  slot: Option<u64>,
  base: Option<StagedBase>,
  from_prepared: bool,
}

/// Rollback and diagnostic telemetry metadata for the currently admitted (uncommitted) batch in
/// [`SealedPush::moves`], paired 1-to-1 with `moves` via `origins` and cleared on commit, clear,
/// or rollback.
#[derive(Debug)]
struct AdmittedMeta {
  origins: Vec<AdmittedOrigin>,
  intra_batch_hits: u64,
  committed_slot_hits: u64,
  sync_readmits: u64,
}

/// How a single move's base was resolved during [`SealedPush::admit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BaseResolution {
  /// Kept as pre-admitted (committed or none) or a delete.
  Direct,
  /// Resolved `StagedBase::Pending(slot)` to an earlier surviving move `j < i` in this batch.
  IntraBatchHit,
  /// Resolved `StagedBase::Pending(slot)` in O(1) via [`SealedPush::committed_slots`] from an
  /// earlier committed flush of this push (zero synchronous history re-walk).
  CommittedSlotHit,
  /// Required a synchronous `admit_with_staged` call inside [`SealedPush::admit`].
  SyncReadmit { hit_surviving: bool },
}

/// Staged post-commit slot bindings and base-resolution counters returned by [`commit`] so callers
/// promote them into [`SealedPush::committed_slots`] strictly after the durable DB log append
/// succeeds (preventing rolled-back commits from leaking stale slot bindings across `rebuild`).
#[derive(Debug, Default)]
pub(crate) struct CommittedSlotsPending {
  slots: Vec<(u64, (u64, usize, ObjectId))>,
  intra_batch_hits: u64,
  committed_slot_hits: u64,
  sync_readmits: u64,
}

/// Pending base slots still referenced by [`SealedPush::prepared_by_slot`], avoiding heap
/// allocation on the common 0-entry and 1-entry cross-flush paths.
enum NeededSlots {
  None,
  One(u64),
  Many(BTreeSet<u64>),
}

impl NeededSlots {
  /// Collects pending base slots referenced by `prepared_by_slot`, using a stack `One` fast path
  /// when at most one prepared move remains.
  fn collect(prepared_by_slot: &HashMap<u64, Move>) -> Self {
    if prepared_by_slot.is_empty() {
      return Self::None;
    }
    if prepared_by_slot.len() == 1 {
      return match prepared_by_slot.values().next().and_then(Move::staged_base) {
        Some(StagedBase::Pending(base_slot)) => Self::One(base_slot),
        _ => Self::None,
      };
    }
    let set: BTreeSet<u64> = prepared_by_slot
      .values()
      .filter_map(|movement| match movement.staged_base() {
        Some(StagedBase::Pending(base_slot)) => Some(base_slot),
        _ => None,
      })
      .collect();
    if set.is_empty() {
      Self::None
    } else {
      Self::Many(set)
    }
  }

  fn is_empty(&self) -> bool {
    matches!(self, Self::None)
  }

  fn contains(&self, slot: u64) -> bool {
    match self {
      Self::None => false,
      Self::One(only) => *only == slot,
      Self::Many(set) => set.contains(&slot),
    }
  }
}

/// Read-only intra-batch and cross-flush base resolution context for [`resolve_or_admit_move`].
struct AdmitBatchContext<'a> {
  resolved_slots: &'a HashMap<u64, (u64, usize)>,
  resolved_versions: &'a HashSet<(u64, usize)>,
  committed_slots: &'a HashMap<u64, (u64, usize, ObjectId)>,
  surviving_staged: &'a StagedPeeled,
}

/// A git push sealed: what A-635's append commits beside its entry, with the moves that append admits
/// (`repository::push::push_sealed`, [`SealedPush::admit`], [`commit`]). Its caller keeps it across appends: a push
/// without `atomic` appends each ref on its own, and a refused append leaves it whole for the next. The first commit
/// gives the store every object the push brought, so later records hold their moves alone.
#[derive(Debug)]
pub(crate) struct SealedPush {
  /// The repository.
  repository: RepositoryId,
  /// The objects, in quarantine until a commit takes them.
  push: Push,
  /// The moves the current append admitted, in the order the store commits them.
  moves: Vec<Move>,
  /// The same moves as the record names them: key, the green's version, head.
  keyed: Vec<RecordedMove>,
  /// The record's objects, until a commit takes them.
  objects: RecordWriter,
  /// Pre-admitted cooperative moves keyed by monotonic per-push `batch_slot` (O(1) lookup and
  /// removal, bounded to currently active/staged commands).
  prepared_by_slot: HashMap<u64, Move>,
  /// Pre-admitted cooperative moves for `slot: None` callers (e.g., direct test harnesses).
  unslotted_prepared: Vec<Move>,
  /// 1-to-1 `batch_slot` correlation table for the next [`SealedPush::admit`] call.
  pending_slots: Vec<Option<u64>>,
  /// Rollback and diagnostic metadata for the uncommitted moves in [`Self::moves`].
  admitted_meta: Option<AdmittedMeta>,
  /// Committed `slot -> (green, repo_version, expected_head)` mappings promoted strictly after
  /// durable DB commit succeeds and pruned to slots still referenced by `prepared_by_slot` so
  /// cross-flush `StagedBase::Pending(slot)` resolves in O(1) with head-OID verification and
  /// bounded memory.
  committed_slots: HashMap<u64, (u64, usize, ObjectId)>,
  /// The let-go, by its number, an admission's turn last stopped at ([`SealedPush::admission_turn`],
  /// `slates_git::away`'s one rule): met again with nothing read between, the turn answers its refusal's way.
  admission_seen: slates_git::away::WaitOnce<u64>,
  /// The let-go, by its number, a restaging turn last stopped at ([`SealedPush::restage_turn`],
  /// `slates_git::away`'s one rule): met again with nothing read between, the turn ends so the append refuses typed.
  restage_seen: slates_git::away::WaitOnce<u64>,
  /// The names homed in the region at `f + 1` before the record (A-724 piece 8c): their content's identity and count, so
  /// the record is written as version 4 if they are still the names it would write and its pack is homed too; none for
  /// version 2.
  named: Option<(slates_vcs::ContentId, u64)>,
  /// The push's pack homed in the region at `f + 1` before the record (A-722's record v4): the identity and length of
  /// the content its staging put it in, held for the record; none for version 2.
  packed: Option<(slates_vcs::ContentId, u64)>,
  /// The sequence of the changeset the node's store landed the names and the pack as, before the record names it
  /// (A-767 C5); 0 for none.
  landed: u64,
  /// Its holds in the region and the attempt they are for until its record commits (A-727 (d1a)): made at its homing's
  /// first ask ([`SealedPush::home_owner`]), let go if the push is dropped in flight (`homes::AttemptHolds`).
  attempt: homes::AttemptHolds,
}

/// The names a record of a push would write, as its repository stood when they were asked ([`SealedPush::names_now`]).
pub(crate) struct NamesRows {
  /// Their rows, encoded.
  pub(crate) bytes: Vec<u8>,
  /// Whether there are some and the repository's index was asked for none of them, it having given no position: what
  /// the caller counts ([`EMPTY_REPO_NAMES_SKIPS`]), the shard's counters out of reach where its stores are lent.
  pub(crate) skipped: bool,
}

/// Puts a push's names' rows `bytes` into the shard's content store as one content, held for its record (A-724 piece
/// 8c), lent the room the shard can admit for the step and settled after: its identity; none where refused.
pub(crate) fn put_names(state: &mut ShardState, bytes: &[u8]) -> Option<slates_vcs::ContentId> {
  put_rows(state, bytes, slates_vcs::rows::put)
}

/// [`put_names`], each window of it the store holds let go brought back from `bytes` (`rows::put_whole`): what a
/// recovery that read the content from the node's store or the region puts, so it reads whole by its identity
/// (codex-review, 2026-11-22: a pack read from disk was put, answered its identity, and read as none). A record's replay
/// over content the image restored puts it with [`put_names`], which keeps the windows the image let go out of RAM
/// (A-767 C1 step 2b).
pub(crate) fn put_names_whole(
  state: &mut ShardState,
  bytes: &[u8],
) -> Option<slates_vcs::ContentId> {
  put_rows(state, bytes, slates_vcs::rows::put_whole)
}

/// [`put_names`]' body, its put `put`.
fn put_rows(
  state: &mut ShardState,
  bytes: &[u8],
  put: fn(&mut ContentStore, &[u8]) -> Result<slates_vcs::ContentId, slates_vcs::rows::RowsRefused>,
) -> Option<slates_vcs::ContentId> {
  let need = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  lend(&mut state.store, &mut state.vcs_stores, need);
  let kept = {
    let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
    lent
      .stores
      .content
      .as_mut()
      .map(|content| put(content, bytes))
  };
  settle(state);
  kept.and_then(Result::ok)
}

/// Takes a hold of the content `identity` for the record that will name it (A-722's record v4: the push's pack, held by
/// its record as a version 4 record's names are): whether the store holds it.
pub(crate) fn hold_for_record(state: &mut ShardState, identity: &slates_vcs::ContentId) -> bool {
  let held = {
    let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
    lent
      .stores
      .content
      .as_mut()
      .is_some_and(|content| content.hold(identity).is_ok())
  };
  settle(state);
  held
}

/// Gives back the hold [`put_names`] or [`hold_for_record`] took of the content `identity`, where no record names it
/// (its homing fell short).
pub(crate) fn release_names(state: &mut ShardState, identity: &slates_vcs::ContentId) {
  {
    let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
    if let Some(content) = lent.stores.content.as_mut() {
      let _ = content.release(identity);
    }
  }
  settle(state);
}

impl SealedPush {
  /// The rows of the names the record would write now (A-724 piece 8c): each object the repository lacks, as
  /// `record::RecordWriter::names_of` names it, encoded (`record_names::encode_names`), and their count. A repository
  /// that has given no position holds no object, so it lacks each of them with no look in its index
  /// ([`NamesRows::skipped`]).
  pub(crate) fn names_now(&self, stores: &VcsStores) -> Result<(NamesRows, u64), GitRefused> {
    let (content, store) = stores.git_ref(self.repository).ok_or(GitRefused::NoStore)?;
    // Read here, at every writing of the names: another push may have landed since this one's last.
    let empty = store.repository.next_position() == 0;
    let names = if empty {
      self.objects.names_of(|_| true)
    } else {
      self.objects.names_of(lacks(content, store))
    };
    let count = u64::try_from(names.len()).unwrap_or(u64::MAX);
    let bytes = record_names::encode_names(&names).map_err(|_| GitRefused::NoStore)?;
    let skipped = empty && count > 0;
    Ok((NamesRows { bytes, skipped }, count))
  }

  /// The names homed in the region at `f + 1` under `named` (their identity and count): the record is version 4 while
  /// they are still its names and its pack is homed too.
  pub(crate) fn homed_as(&mut self, named: (slates_vcs::ContentId, u64)) {
    self.named = Some(named);
    self.attempt.homed(named.0);
  }

  /// The push's pack to home in the region for a version 4 record (A-722's record v4): held whole in the content store
  /// it was put in as it arrived, by the identity and length its staging finished it under, its bytes read only where a
  /// home needs them (b2a, main's order of 2026-11-26: `homes::HomeSource::Held`); none for a push that put no pack.
  pub(crate) fn pack_to_home(&self) -> Option<(homes::HomeSource, (slates_vcs::ContentId, u64))> {
    let stored = self.push.stored_pack()?;
    Some((homes::HomeSource::Held(stored.0, stored.1), stored))
  }

  /// Keeps `packed`, the push's pack homed in the region under its identity and length: the record is version 5 while
  /// it is still the push's stored pack and the names homed are still its names.
  pub(crate) fn pack_homed_as(&mut self, packed: (slates_vcs::ContentId, u64)) {
    self.packed = Some(packed);
    self.attempt.homed(packed.0);
  }

  /// Keeps `sequence`, the changeset the node's store landed the homed names and pack as (A-767 C5): the version 5 record
  /// names it. Its pack's windows, pinned against a let-go while no store held them, are unpinned now the node's store
  /// does (`slates_git::store::Push::landed`; B10 of the landed let-go's lift).
  pub(crate) fn landed_as(&mut self, state: &mut ShardState, sequence: u64) {
    self.landed = sequence;
    within_budget(state, 0, |stores| {
      if let Some(content) = stores.content_mut() {
        self.push.landed(content);
      }
    });
  }

  /// Gives back the hold the store took of `identity` for a record that will never name it (its homing fell short), and
  /// the attempt's holds of it in the region, let go at every home that kept it (A-727 (d1a)).
  pub(crate) fn release_unhomed(
    &mut self,
    state: &mut ShardState,
    identity: &slates_vcs::ContentId,
  ) {
    release_names(state, identity);
    self.attempt.release_one(*identity);
  }

  /// The attempt its holds in the region are for, once its homing began ([`SealedPush::home_owner`]).
  pub(crate) fn owner_now(&self) -> Option<slates_cluster::homes::HomeOwner> {
    self.attempt.owner_now()
  }

  /// Who the push's holds in the region are for while it is in flight (A-727 (d1a)): this attempt, made once.
  pub(crate) fn home_owner(
    &mut self,
    state: &mut ShardState,
  ) -> Result<slates_cluster::homes::HomeOwner, homes::HomeRefused> {
    self.attempt.owner(state, self.repository.bytes)
  }

  /// Gives back the holds the homed names and pack took for a record that will never name them (a push refused after
  /// its homing: its changeset unlanded), and the attempt's holds in the region (A-727 (d1a)), let go at every home.
  pub(crate) fn release_homed(&mut self, state: &mut ShardState) {
    for (identity, _) in [self.named.take(), self.packed.take()]
      .into_iter()
      .flatten()
    {
      release_names(state, &identity);
    }
    self.attempt.released();
  }

  /// The push's record committed (A-727 (d1a)): its holds in the region moved from the attempt to the repository's
  /// records, at every home.
  fn homed_committed(&mut self) {
    self.attempt.committed(self.repository.bytes);
  }

  /// The repository it is a push to.
  pub(crate) fn repository(&self) -> RepositoryId {
    self.repository
  }

  /// The objects it holds in quarantine, read only: what a ref's work is read from beside the repository's index
  /// (A-638's `PushedObjects`), and how a move changes its ref (A-644's `Repository::change`), as git's push judges
  /// each command (A-654). Also what a hook's view shows of the push (`crate::git_hooks`, A-665
  /// part 2): in git's quarantine for `pre-receive`, among the repository's packs for `update`.
  pub(crate) fn quarantine(&self) -> &Push {
    &self.push
  }

  /// The record the entry holds (`RepositoryEntry::objects`): the moves now admitted and the objects not yet committed,
  /// written now, as the append commits (C5 part 2b). An append that brings no object the repository lacks names none,
  /// version 5. One whose names and pack its edge homed and landed names them and its changeset, version 5, while they
  /// are still the names it would write (another push may have committed one of its objects since: refused, for the
  /// client's retry, never written inline). One bringing objects nobody homed and landed is refused `Unlanded`: no record
  /// carries a push's objects (C5 part 2b piece 3; a server-made commit lands as a client's push does,
  /// `commits::make_deferred`). With it, whether its names asked the index nothing ([`NamesRows::skipped`]).
  pub(crate) fn record(&self, stores: &VcsStores) -> Result<(Vec<u8>, bool), GitRefused> {
    let (NamesRows { bytes, skipped }, now) = self.names_now(stores)?;
    // A-850: each move's base, the version it was made at, as its admission found it, so a replay takes the same.
    let bases: Vec<RecordedBase> = self.moves.iter().map(Move::base).collect();
    let moves = (self.push.deepest(), self.keyed.as_slice(), bases.as_slice());
    if now == 0 {
      let record = RecordWriter::finish_packed(moves, None, None, 0).map_err(unwritten)?;
      return Ok((record, skipped));
    }
    if let Some((identity, count)) = self.named {
      return match self.packed {
        Some(packed)
          if self.push.stored_pack() == Some(packed)
            && now == count
            && slates_vcs::ContentId::of(&bytes) == identity
            && self.landed > 0 =>
        {
          RecordWriter::finish_packed(moves, Some((identity, count)), Some(packed), self.landed)
            .map(|record| (record, skipped))
            .map_err(unwritten)
        }
        _ => Err(GitRefused::Unlanded),
      };
    }
    // Objects nobody homed and landed: no record carries a push's objects (C5 part 2b piece 3).
    Err(GitRefused::Unlanded)
  }

  /// Sets the 1-to-1 `batch_slot` correlation table for the next [`SealedPush::admit`] call
  /// immediately before `push_sealed_in_place` (Wave 12-C).
  pub(crate) fn set_pending_slots(&mut self, slots: Vec<Option<u64>>) {
    self.pending_slots = slots;
  }

  /// Peeled commit of the pre-admitted move stored under `slot`, if present (O(1) map lookup).
  pub(crate) fn prepared_peeled_for_slot(&self, slot: u64) -> Option<ObjectId> {
    self.prepared_by_slot.get(&slot).and_then(Move::peeled)
  }

  /// Discards the pre-admitted move stored under `slot` when its command is declined or evicted,
  /// preventing leaked entries in [`Self::prepared_by_slot`].
  pub(crate) fn discard_prepared_slot(&mut self, slot: u64) {
    let _ = self.prepared_by_slot.remove(&slot);
  }

  /// Clears uncommitted moves and transient batch metadata after a permanent solo or atomic
  /// refusal without re-inserting dead moves into [`Self::prepared_by_slot`], returning the
  /// uncommitted `pending_slots` so callers discard prepared slots without happy-path cloning.
  pub(crate) fn clear_uncommitted_prepared(&mut self) -> Vec<Option<u64>> {
    self.moves.clear();
    self.keyed.clear();
    self.admitted_meta = None;
    core::mem::take(&mut self.pending_slots)
  }

  /// Restores any uncommitted non-delete moves from a refused multi-ref batch `push_sealed`
  /// attempt back into `prepared_by_slot` / `unslotted_prepared` with their original
  /// [`StagedBase`] (erasing failed-batch minted green ids) so per-ref fallback retains
  /// pre-admitted moves without synchronous re-walks or dangling bases, returning the
  /// uncommitted `pending_slots` for slot correlation on fallback.
  pub(crate) fn restore_uncommitted_prepared(&mut self) -> Vec<Option<u64>> {
    let uncommitted = core::mem::take(&mut self.moves);
    let origins = self
      .admitted_meta
      .take()
      .map_or_else(Vec::new, |meta| meta.origins);
    let pending_slots = core::mem::take(&mut self.pending_slots);
    self.keyed.clear();
    restore_prepared(
      (&mut self.prepared_by_slot, &mut self.unslotted_prepared),
      uncommitted,
      origins,
    );
    pending_slots
  }

  /// Promotes staged post-commit slot bindings and resolution counters strictly after durable DB
  /// persistence succeeds (`repository::push::landed_planned`).
  pub(crate) fn apply_committed_slots(
    &mut self,
    state: &mut ShardState,
    pending: CommittedSlotsPending,
  ) {
    record_committed_slots(self, pending.slots);
    if pending.intra_batch_hits > 0 {
      state.count(INTRA_BATCH_BASES_HIT, pending.intra_batch_hits);
    }
    if pending.committed_slot_hits > 0 {
      state.count(COMMITTED_SLOT_HITS, pending.committed_slot_hits);
    }
    if pending.sync_readmits > 0 {
      state.count(SYNC_READMITS, pending.sync_readmits);
    }
  }

  /// Clears committed and uncommitted slot state, and the positions the push's landing gave, after `apply_planned`
  /// fails and triggers [`rebuild`], guaranteeing no rolled-back store commit can leak into [`Self::committed_slots`]
  /// or be read as the push's own.
  pub(crate) fn discard_rolled_back_commit(&mut self) {
    self.push.forget_landing();
    self.committed_slots.clear();
    let _ = self.clear_uncommitted_prepared();
  }

  /// Seeds a `committed_slots` mapping in tests to verify O(1) head-OID mismatch rejection.
  #[cfg(test)]
  pub(crate) fn seed_committed_slot_for_test(&mut self, slot: u64, entry: (u64, usize, ObjectId)) {
    self.committed_slots.insert(slot, entry);
  }

  /// Non-vacuity check: whether any pre-admitted move currently targets `to` (used by fallback
  /// retention tests).
  #[cfg(test)]
  pub(crate) fn has_prepared_for(&self, to: ObjectId) -> bool {
    self
      .prepared_by_slot
      .values()
      .chain(self.unslotted_prepared.iter())
      .any(|movement| movement.to() == Some(to))
  }

  /// Total pre-admitted moves currently retained (slotted + unslotted; test diagnostic).
  #[cfg(test)]
  pub(crate) fn prepared_len(&self) -> usize {
    self
      .prepared_by_slot
      .len()
      .saturating_add(self.unslotted_prepared.len())
  }

  /// Number of slotted pre-admitted moves retained in [`Self::prepared_by_slot`] (test diagnostic).
  #[cfg(test)]
  pub(crate) fn prepared_by_slot_len(&self) -> usize {
    self.prepared_by_slot.len()
  }

  /// Number of cross-flush committed slot mappings retained in [`Self::committed_slots`] (test
  /// diagnostic).
  #[cfg(test)]
  pub(crate) fn committed_slots_len(&self) -> usize {
    self.committed_slots.len()
  }

  /// Admits `moves` (each a green's key, its version once the entry moves it, and its new head) in place of any
  /// admitted before, against the store as it is now: what one append commits. The admission walks the push's trees
  /// and tags within the room lent for it ([`lent_to_read`]). Refused, the push keeps what it holds.
  pub(crate) fn admit(
    &mut self,
    stores: (&mut Store, &mut VcsStores),
    moves: Vec<RecordedMove>,
  ) -> Result<(), GitRefused> {
    let pending_slots = core::mem::take(&mut self.pending_slots);
    let _ = self.restore_uncommitted_prepared();
    let slots = if pending_slots.len() == moves.len() {
      pending_slots.as_slice()
    } else {
      &[]
    };
    let Self {
      repository,
      push,
      prepared_by_slot,
      unslotted_prepared,
      committed_slots,
      ..
    } = self;
    let repository = *repository;
    let admitted_res = lent_to_read(stores, |stores| {
      let (content, store) = stores.git_ref(repository).ok_or(GitRefused::NoStore)?;
      admit_moves_preserving_prepared(
        (content, store, push),
        (prepared_by_slot, unslotted_prepared),
        committed_slots,
        (&moves, slots),
      )
    });
    self.pending_slots = pending_slots;
    let (admitted, meta) = admitted_res?;
    self.moves = admitted;
    self.admitted_meta = Some(meta);
    self.keyed = moves;
    Ok(())
  }

  /// Gives back every hold the push took: a push no append committed. One a commit took holds nothing.
  pub(crate) fn abandon(self, state: &mut ShardState) {
    abandon_push(state, self.push);
  }

  /// One turn of the push's stage made again where a landing overtook it since its seal (A-722 part 4e), begun where
  /// `staging` holds none, for `ns` of the shard's clock and a unit at least: whether it is current, so its append's
  /// commit adopts it rather than staging it again whole. A let-go pack window met by the turn is noted in `waits`
  /// (keyed by [`Self::restage_seen`]) and returns `false` so the push driver brings it back; any other refusal, or
  /// the same let-go met twice with nothing read between, ends the stage so the commit surfaces the typed refusal.
  pub(crate) fn restage_turn(
    &mut self,
    state: &mut ShardState,
    (staging, ns): (&mut Option<slates_git::store::Staging>, u64),
    waits: &slates_git::away::Waits,
  ) -> bool {
    let repository = self.repository;
    let push = &mut self.push;
    // Nothing to stage again, and none under way: current at once, no room reckoned (each decision step asks).
    let room = match state.vcs_stores.git_ref(repository) {
      Some((_, store)) if staging.is_none() && !store.repository.needs_stage(push) => {
        self.restage_seen.answered();
        return true;
      }
      Some((_, store)) => store.repository.stage_room(push),
      None => 0,
    };
    let (turned, met) = within_budget(state, room, |stores| {
      let Some((content, store)) = stores.git(repository) else {
        return (Err(GitRefused::NoStore), None);
      };
      let mut waiting = WaitingScope::enter(&mut store.repository);
      let turned = restage_unit_turn(content, waiting.repository_mut(), push, (staging, ns));
      let met = waiting.take();
      let number =
        met.and_then(|waited| content.away_number(&waited.pack, waited.len, waited.offset));
      (turned, met.map(|waited| (waited, number)))
    });
    match (turned, met) {
      (Ok(done), _) => {
        self.restage_seen.answered();
        done
      }
      (Err(_), Some((waited, number))) if self.restage_seen.waits(number) => {
        waits.note(waited);
        false
      }
      (Err(_), _) => true,
    }
  }

  /// Gives back what a stage under way ([`SealedPush::restage_turn`]) holds: a push dropped mid-decision.
  pub(crate) fn abandon_staging(state: &mut ShardState, staging: slates_git::store::Staging) {
    let given = {
      let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
      lent
        .stores
        .content
        .as_mut()
        .map_or(Ok(()), |content| staging.abandon(content))
    };
    if given.is_err() {
      state.count(RELEASE_REFUSED, 1);
    }
  }

  /// The rank a push without `atomic` decides a command moving a ref to `to` by (A-850, `receive::Judge::rank`): the
  /// generation number of the commit `to` peels to, read through the push and the repository's index, so its moves are
  /// admitted oldest first and each create's search back meets the one below. 0 for an object neither holds or one that
  /// peels to no commit (refused, or decided, in its turn as before).
  pub(crate) fn rank(&self, state: &mut ShardState, to: ObjectId) -> u64 {
    let (repository, push) = (self.repository, &self.push);
    lent_to_read((&mut state.store, &mut state.vcs_stores), |stores| {
      stores
        .git_ref(repository)
        .and_then(|(content, store)| {
          store
            .repository
            .reading_quietly(|| store.repository.peeled_generation(content, push, to))
            .0
        })
        .unwrap_or(0)
    })
  }

  /// One turn of the admission of the move of the green keyed `green` to `to` (A-722 part 4c), begun where `admitting`
  /// holds none, for `ns` of the shard's clock and a unit at least: whether it is done, its move kept for its append
  /// ([`SealedPush::admit`]). A refusal ends it, the append admitting the move again and answering the refusal there.
  #[cfg(test)]
  pub(crate) fn admission_turn(
    &mut self,
    state: &mut ShardState,
    (green, to): (u64, ObjectId),
    (admitting, ns): (&mut Option<slates_git::store::Admitting>, u64),
    waits: &slates_git::away::Waits,
  ) -> bool {
    self.admission_turn_staged(state, (green, to, None), (admitting, ns), None, waits)
  }

  /// [`SealedPush::admission_turn`] keyed by monotonic per-push `slot` with cooperative
  /// intra-batch `staged_peeled` visibility (Wave 12-C).
  pub(crate) fn admission_turn_staged(
    &mut self,
    state: &mut ShardState,
    (green, to, slot): (u64, ObjectId, Option<u64>),
    (admitting, ns): (&mut Option<slates_git::store::Admitting>, u64),
    staged_peeled: Option<&StagedPeeled>,
    waits: &slates_git::away::Waits,
  ) -> bool {
    let already_prepared = match slot {
      Some(s) => self
        .prepared_by_slot
        .get(&s)
        .is_some_and(|movement| movement.to() == Some(to)),
      None => self
        .unslotted_prepared
        .iter()
        .rev()
        .any(|movement| movement.to() == Some(to)),
    };
    if already_prepared {
      return true;
    }
    let Self {
      repository,
      push,
      prepared_by_slot,
      unslotted_prepared,
      admission_seen,
      ..
    } = self;
    let repository = *repository;
    // B3 (main's ruling of 2026-11-26: a ready answered over a swallowed refusal is a lost error): the turn's reads are
    // quiet, so a let-go window one meets is the push's own to bring back and never the repository's shared slot's.
    let (turned, met) = lent_to_read((&mut state.store, &mut state.vcs_stores), |stores| {
      let Some((content, store)) = stores.git_ref(repository) else {
        return (Err(GitRefused::NoStore), None);
      };
      let (turned, met) = store.repository.reading_quietly(|| {
        admission_unit_turn(
          content,
          store,
          (push, prepared_by_slot, unslotted_prepared),
          (green, to, slot),
          (admitting, ns, staged_peeled),
        )
      });
      let number =
        met.and_then(|waited| content.away_number(&waited.pack, waited.len, waited.offset));
      (turned, met.map(|waited| (waited, number)))
    });
    match (turned, met) {
      (Ok(done), _) => {
        admission_seen.answered();
        done
      }
      // Its read met a let-go window: noted in the push's own slot for its driver to bring back, the turn not ready;
      // the same let-go met again with nothing read between answers ready, the append's own admission refusing typed.
      (Err(_), Some((waited, number))) if admission_seen.waits(number) => {
        waits.note(waited);
        false
      }
      (Err(_), _) => true,
    }
  }
}

/// Inserts a pre-admitted [`Move`] into `prepared_by_slot` (O(1) by slot) or `unslotted_prepared`.
fn put_prepared_move(
  prepared_by_slot: &mut HashMap<u64, Move>,
  unslotted_prepared: &mut Vec<Move>,
  slot: Option<u64>,
  movement: Move,
) {
  if let Some(s) = slot {
    prepared_by_slot.insert(s, movement);
  } else {
    unslotted_prepared.push(movement);
  }
}

/// Restores uncommitted non-delete moves back into `prepared_by_slot` / `unslotted_prepared`,
/// reverting any resolved intra-batch base back to its original [`StagedBase`] and never retaining
/// freshly-admitted moves that pointed at a retired green from the failed batch.
fn restore_prepared(
  (prepared_by_slot, unslotted_prepared): (&mut HashMap<u64, Move>, &mut Vec<Move>),
  moves: Vec<Move>,
  origins: Vec<AdmittedOrigin>,
) {
  let batch_greens: BTreeSet<u64> = moves.iter().map(Move::green).collect();
  for (mut admitted, origin) in moves.into_iter().zip(origins) {
    let Some(to) = admitted.to() else {
      continue;
    };
    if origin.from_prepared {
      admitted.restore_staged_base(origin.base);
    } else if admitted
      .base()
      .is_some_and(|(base_green, _)| batch_greens.contains(&base_green))
    {
      continue;
    }
    if let Some(slot) = origin.slot {
      prepared_by_slot.entry(slot).or_insert(admitted);
    } else {
      let duplicate = unslotted_prepared
        .iter()
        .any(|kept| kept.to() == Some(to) && kept.from_head() == admitted.from_head());
      if !duplicate {
        unslotted_prepared.push(admitted);
      }
    }
  }
}

/// Pops a matching pre-admitted [`Move`] for `(slot, to, current_head)`.
fn take_prepared_move(
  prepared_by_slot: &mut HashMap<u64, Move>,
  unslotted_prepared: &mut Vec<Move>,
  slot: Option<u64>,
  to: ObjectId,
  current: Option<u64>,
) -> Option<Move> {
  if let Some(expected) = slot {
    let movement = prepared_by_slot.remove(&expected)?;
    return (movement.to() == Some(to) && movement.from_head() == current).then_some(movement);
  }
  let at = unslotted_prepared.iter().position(|movement| {
    !matches!(movement.staged_base(), Some(StagedBase::Pending(_)))
      && movement.to() == Some(to)
      && movement.from_head() == current
  })?;
  Some(unslotted_prepared.swap_remove(at))
}

/// Whether `movement`'s resolved base names an earlier surviving move `(green, version)` in this
/// batch (`j < i`), distinguishing intra-batch hits from pre-existing committed versions.
fn matches_surviving_base(movement: &Move, resolved_versions: &HashSet<(u64, usize)>) -> bool {
  movement.base().is_some_and(|(base_green, base_version)| {
    usize::try_from(base_version).is_ok_and(|ver| resolved_versions.contains(&(base_green, ver)))
  })
}

/// Resolves a pre-admitted move whose `StagedBase` is `Pending(base_slot)` against
/// `resolved_slots` (intra-batch) first, then `committed_slots` (cross-flush O(1)), falling back
/// to synchronous `admit_with_staged` only when `base_slot` was evicted or failed.
fn resolve_pending_prepared_move(
  (content, store, push): (&ContentStore, &GitStore, &Push),
  (green, head, base_slot): (u64, ObjectId, u64),
  (prep_move, origin): (Move, AdmittedOrigin),
  ctx: &AdmitBatchContext<'_>,
) -> Result<(Move, AdmittedOrigin, BaseResolution), (Box<Move>, StoreRefused)> {
  if let Some(&(base_green, base_version)) = ctx.resolved_slots.get(&base_slot)
    && base_green != green
  {
    let resolved = prep_move
      .of_green(green)
      .resolve_pending_base((base_green, base_version));
    return Ok((resolved, origin, BaseResolution::IntraBatchHit));
  }
  if let Some(&(base_green, base_version, expected_head)) = ctx.committed_slots.get(&base_slot)
    && base_green != green
    && store.repository.head(content, base_green, base_version) == Some(expected_head)
  {
    let resolved = prep_move
      .of_green(green)
      .resolve_pending_base((base_green, base_version));
    return Ok((resolved, origin, BaseResolution::CommittedSlotHit));
  }
  match store
    .repository
    .admit_with_staged(content, push, green, Some(head), ctx.surviving_staged)
  {
    Ok(readmitted) => {
      let hit_surviving = matches_surviving_base(&readmitted, ctx.resolved_versions);
      let fresh_origin = AdmittedOrigin {
        slot: origin.slot,
        base: readmitted.staged_base(),
        from_prepared: false,
      };
      Ok((
        readmitted,
        fresh_origin,
        BaseResolution::SyncReadmit { hit_surviving },
      ))
    }
    Err(err) => Err((Box::new(prep_move), err)),
  }
}

/// Resolves a single move from `prepared_by_slot` / `unslotted_prepared` (remapping
/// `StagedBase::Pending(slot)` against earlier surviving moves or committed prior flushes in O(1),
/// re-admitting against `surviving_staged` only if evicted/failed) or admits fresh.
fn resolve_or_admit_move(
  (content, store, push): (&ContentStore, &GitStore, &Push),
  (green, head, slot): (u64, Option<ObjectId>, Option<u64>),
  (prepared_by_slot, unslotted_prepared): (&mut HashMap<u64, Move>, &mut Vec<Move>),
  ctx: &AdmitBatchContext<'_>,
) -> Result<(Move, AdmittedOrigin, BaseResolution), StoreRefused> {
  let Some(to) = head else {
    let entry =
      store
        .repository
        .admit_with_staged(content, push, green, None, ctx.surviving_staged)?;
    return Ok((
      entry,
      AdmittedOrigin {
        slot,
        base: None,
        from_prepared: false,
      },
      BaseResolution::Direct,
    ));
  };
  let current = store.repository.current_head(green);
  let Some(prep_move) = take_prepared_move(prepared_by_slot, unslotted_prepared, slot, to, current)
  else {
    let entry =
      store
        .repository
        .admit_with_staged(content, push, green, Some(to), ctx.surviving_staged)?;
    let orig_base = entry.staged_base();
    let hit_surviving = matches_surviving_base(&entry, ctx.resolved_versions);
    return Ok((
      entry,
      AdmittedOrigin {
        slot,
        base: orig_base,
        from_prepared: false,
      },
      BaseResolution::SyncReadmit { hit_surviving },
    ));
  };
  let orig_base = prep_move.staged_base();
  let origin = AdmittedOrigin {
    slot,
    base: orig_base,
    from_prepared: true,
  };
  match orig_base {
    Some(StagedBase::Pending(base_slot)) => resolve_pending_prepared_move(
      (content, store, push),
      (green, to, base_slot),
      (prep_move, origin),
      ctx,
    )
    .map_err(|(restored, err)| {
      put_prepared_move(prepared_by_slot, unslotted_prepared, slot, *restored);
      err
    }),
    _ => Ok((prep_move.of_green(green), origin, BaseResolution::Direct)),
  }
}

/// Tallies one move's [`BaseResolution`] into batch diagnostic counters.
fn tally_resolution(
  resolution: BaseResolution,
  (intra_hits, committed_hits, sync_readmits): (&mut u64, &mut u64, &mut u64),
) {
  match resolution {
    BaseResolution::Direct => {}
    BaseResolution::IntraBatchHit => *intra_hits = intra_hits.saturating_add(1),
    BaseResolution::CommittedSlotHit => *committed_hits = committed_hits.saturating_add(1),
    BaseResolution::SyncReadmit { hit_surviving } => {
      *sync_readmits = sync_readmits.saturating_add(1);
      if hit_surviving {
        *intra_hits = intra_hits.saturating_add(1);
      }
    }
  }
}

/// Admits every move in `moves`, resolving intra-batch [`StagedBase::Pending`] references against
/// earlier surviving moves (`j < i`) and cross-flush `committed_slots` in O(1), restoring all taken
/// prepared entries on any error.
fn admit_moves_preserving_prepared(
  (content, store, push): (&ContentStore, &GitStore, &Push),
  (prepared_by_slot, unslotted_prepared): (&mut HashMap<u64, Move>, &mut Vec<Move>),
  committed_slots: &HashMap<u64, (u64, usize, ObjectId)>,
  (moves, slots): (&[RecordedMove], &[Option<u64>]),
) -> Result<(Vec<Move>, AdmittedMeta), GitRefused> {
  let mut admitted = Vec::with_capacity(moves.len());
  let mut origins = Vec::with_capacity(moves.len());
  let mut resolved_slots: HashMap<u64, (u64, usize)> = HashMap::new();
  let mut resolved_versions: HashSet<(u64, usize)> = HashSet::new();
  let mut surviving_staged = StagedPeeled::default();
  let (mut intra_hits, mut committed_hits, mut sync_readmits) = (0u64, 0u64, 0u64);
  for (idx, &(green, _, head)) in moves.iter().enumerate() {
    let slot = slots.get(idx).copied().flatten();
    let ctx = AdmitBatchContext {
      resolved_slots: &resolved_slots,
      resolved_versions: &resolved_versions,
      committed_slots,
      surviving_staged: &surviving_staged,
    };
    let (entry, origin, resolution) = match resolve_or_admit_move(
      (content, store, push),
      (green, head, slot),
      (prepared_by_slot, unslotted_prepared),
      &ctx,
    ) {
      Ok(done) => done,
      Err(err) => {
        restore_prepared((prepared_by_slot, unslotted_prepared), admitted, origins);
        return Err(GitRefused::Store(err));
      }
    };
    tally_resolution(
      resolution,
      (&mut intra_hits, &mut committed_hits, &mut sync_readmits),
    );
    if head.is_some() {
      let repo_version = store.repository.versions(green);
      resolved_versions.insert((green, repo_version));
      if let Some(s) = slot {
        resolved_slots.insert(s, (green, repo_version));
      }
      if let Some(peeled) = entry.peeled() {
        surviving_staged.insert_if_absent(peeled, StagedBase::Committed(green, repo_version));
      }
    }
    admitted.push(entry);
    origins.push(origin);
  }
  Ok((
    admitted,
    AdmittedMeta {
      origins,
      intra_batch_hits: intra_hits,
      committed_slot_hits: committed_hits,
      sync_readmits,
    },
  ))
}

/// One lent restage unit turn for [`SealedPush::restage_turn`]: starts or resumes `staging` for
/// `ns` nanoseconds and returns whether the push's stage is current against `repository`.
fn restage_unit_turn(
  content: &mut ContentStore,
  repository: &mut Repository,
  push: &mut Push,
  (staging, ns): (&mut Option<slates_git::store::Staging>, u64),
) -> Result<bool, GitRefused> {
  let mut begun = match staging.take() {
    Some(begun) => begun,
    None if !repository.needs_stage(push) => return Ok(true),
    None => repository
      .staging(content, push)
      .map_err(GitRefused::Store)?,
  };
  let mut clock = crate::git_push::ShardClock;
  let quantum = slates_git::store::hook_view::Quantum {
    clock: &mut clock,
    ns,
  };
  let done = repository
    .stage_turn(content, push, &mut begun, quantum)
    .map_err(GitRefused::Store)?;
  if !done {
    *staging = Some(begun);
  }
  // A stage that a landing overtook while it was made is made again from the next turn.
  Ok(done && !repository.needs_stage(push))
}

/// One turn of the admission of the move of the green keyed `green` to `to` in `push`, begun where `admitting` holds
/// none, for `ns` of the shard's clock ([`SealedPush::admission_turn_staged`]): whether it is done, its move kept in
/// `prepared_by_slot` under `slot` (or `unslotted_prepared` when `slot` is `None`).
fn admission_unit_turn(
  content: &ContentStore,
  store: &GitStore,
  (push, prepared_by_slot, unslotted_prepared): (&Push, &mut HashMap<u64, Move>, &mut Vec<Move>),
  (green, to, slot): (u64, ObjectId, Option<u64>),
  (admitting, ns, staged_peeled): (
    &mut Option<slates_git::store::Admitting>,
    u64,
    Option<&StagedPeeled>,
  ),
) -> Result<bool, GitRefused> {
  let mut begun = match admitting.take() {
    Some(begun) => begun,
    None => match staged_peeled {
      Some(staged) => store
        .repository
        .admitting_with_staged(content, push, green, to, staged)
        .map_err(GitRefused::Store)?,
      None => store
        .repository
        .admitting(content, push, green, to)
        .map_err(GitRefused::Store)?,
    },
  };
  let mut clock = crate::git_push::ShardClock;
  let quantum = slates_git::store::hook_view::Quantum {
    clock: &mut clock,
    ns,
  };
  let done = match staged_peeled {
    Some(staged) => store
      .repository
      .admit_turn_with_staged(content, push, &mut begun, staged, quantum)
      .map_err(GitRefused::Store)?,
    None => store
      .repository
      .admit_turn(content, push, &mut begun, quantum)
      .map_err(GitRefused::Store)?,
  };
  if done {
    if let Some(movement) = begun.admitted() {
      put_prepared_move(prepared_by_slot, unslotted_prepared, slot, movement);
    }
  } else {
    *admitting = Some(begun);
  }
  Ok(done)
}

impl GitPush {
  /// An empty push into repository `repository`'s git store, in its format; none when no git store of it is held here.
  pub(crate) fn begin(stores: &VcsStores, repository: RepositoryId) -> Option<GitPush> {
    let (_, store) = stores.git_ref(repository)?;
    Some(GitPush {
      repository,
      push: Push::new(store.repository.format()),
      record: RecordWriter::default(),
    })
  }

  /// The objects admitted so far, in quarantine, read only: what a pack being read reads a delta's base back from and a
  /// push's checks read its objects from (A-719 part 3).
  pub(crate) fn quarantine(&self) -> &Push {
    &self.push
  }

  /// Notes whether the push's incoming pack resolved any `REF_DELTA` against an external base
  /// outside the packfile.
  pub(crate) fn note_external_ref_deltas(&mut self, external: bool) {
    self.push.note_external_ref_deltas(external);
  }

  /// Records the exact zero-indegree DAG reachability summary proven during connectivity checking.
  pub(crate) fn set_reachability(&mut self, reachability: slates_git::store::PushReachability) {
    self.push.set_reachability(reachability);
  }

  /// Puts the pack the client sent as far as `sent` bytes in the content store as it arrives, the push's objects' one
  /// copy (`Push::extend_pack`; main's order of 2026-11-26, C3: content once on arrival): what it lacks of it is the end
  /// of `input`, the bytes of the call that brought them, put within the room the shard lends the step. The most the
  /// push itself held of its pack then counted ([`PUSH_PACK_BUFFER_MOST`]). Refused (the budget, the storage), the push
  /// keeps what it put, for its caller to abandon.
  pub(crate) fn keep_pack_to(
    &mut self,
    state: &mut ShardState,
    sent: u64,
    input: &[u8],
  ) -> Result<(), GitRefused> {
    self.put_pack_to(state, (sent, input), Push::extend_pack)
  }

  /// [`GitPush::keep_pack_to`], the shard hashing none of the pack: each window of it `input` fills is handed out to be
  /// hashed on the bulk helpers (`Push::extend_pack_prehashed`) and kept once its hash comes back
  /// ([`GitPush::keep_pack_windows`]), its bytes the push's to read meanwhile.
  pub(crate) fn keep_pack_to_prehashed(
    &mut self,
    state: &mut ShardState,
    sent: u64,
    input: &[u8],
  ) -> Result<Vec<slates_vcs::content::WindowWork>, GitRefused> {
    self.put_pack_to(state, (sent, input), Push::extend_pack_prehashed)
  }

  /// Hands out the pack's last window to be hashed as the others were, every byte of the pack put
  /// (`Push::end_pack_prehashed`).
  pub(crate) fn end_pack_prehashed(
    &mut self,
    state: &mut ShardState,
  ) -> Result<Option<slates_vcs::content::WindowWork>, GitRefused> {
    let left = u64::try_from(self.push.pack_held()).unwrap_or(u64::MAX);
    let push = &mut self.push;
    within_budget(state, left, |stores| {
      let content = stores.content_mut().ok_or(GitRefused::NoStore)?;
      push.end_pack_prehashed(content).map_err(content_refused)
    })
  }

  /// Keeps the pack's windows whose hashes came back, `digests` in the order their windows were handed out
  /// ([`GitPush::keep_pack_to_prehashed`]), and counts them ([`crate::git_push::PREHASHED_PACK_WINDOWS`]). Refused, the
  /// push keeps what it put, for its caller to abandon.
  pub(crate) fn keep_pack_windows(
    &mut self,
    state: &mut ShardState,
    digests: Vec<slates_vcs::content::WindowDigest>,
  ) -> Result<(), GitRefused> {
    let windows = u64::try_from(digests.len()).unwrap_or(u64::MAX);
    let window = u64::try_from(state.store.content.chunk_bytes()).unwrap_or(u64::MAX);
    let push = &mut self.push;
    let kept = within_budget(state, windows.saturating_mul(window), |stores| {
      let content = stores.content_mut().ok_or(GitRefused::NoStore)?;
      let before = content.counters().prehashed_windows;
      for digest in digests {
        push
          .keep_pack_window(content, digest)
          .map_err(content_refused)?;
      }
      Ok(content.counters().prehashed_windows.saturating_sub(before))
    })?;
    state.count(crate::git_push::PREHASHED_PACK_WINDOWS, kept);
    Ok(())
  }

  /// Puts what the push lacks of the `sent` bytes of its pack, the end of `input`, through `put`
  /// ([`GitPush::keep_pack_to`]).
  fn put_pack_to<T>(
    &mut self,
    state: &mut ShardState,
    (sent, input): (u64, &[u8]),
    put: impl FnOnce(&mut Push, &mut ContentStore, &[u8]) -> Result<T, slates_vcs::ContentRefused>,
  ) -> Result<T, GitRefused> {
    let owed = usize::try_from(sent.saturating_sub(self.push.pack_len())).unwrap_or(usize::MAX);
    let from = input.len().saturating_sub(owed);
    let piece = input.get(from..).unwrap_or_default();
    let push = &mut self.push;
    let put = within_budget(
      state,
      u64::try_from(piece.len()).unwrap_or(u64::MAX),
      |stores| {
        let content = stores.content_mut().ok_or(GitRefused::NoStore)?;
        put(push, content, piece).map_err(content_refused)
      },
    );
    state.count_max(
      PUSH_PACK_BUFFER_MOST,
      u64::try_from(self.push.pack_held()).unwrap_or(u64::MAX),
    );
    put
  }

  /// Widens what the push's reads keep of the objects read lately for the chains its pack carries, within what the
  /// shard grants now (`Push::widen_reading`, the fetch's widening's rule): its growth asked of the room the shard can
  /// admit (`Store::admittable`), never of the reading's own admission, which is the room its reader holds objects in;
  /// what the cache keeps is charged on the store's room as it keeps it (A-861, `Push::true_up_recent`). Counted
  /// [`PUSH_READ_CACHE_WIDENED`], [`PUSH_READ_CACHE_REFUSED`] past the grant, and the budget's most
  /// ([`PUSH_READ_CACHE_BUDGET_MOST`]).
  pub(crate) fn widen_reading(&self, state: &mut ShardState) {
    let mut grant = slates_git::Admission::new(state.store.admittable());
    match self.push.widen_reading(&mut grant) {
      slates_git::store::Widening::Grown => state.count(PUSH_READ_CACHE_WIDENED, 1),
      slates_git::store::Widening::Refused => state.count(PUSH_READ_CACHE_REFUSED, 1),
      slates_git::store::Widening::Enough => {}
    }
    state.count_max(
      PUSH_READ_CACHE_BUDGET_MOST,
      u64::try_from(self.push.reading_budget()).unwrap_or(u64::MAX),
    );
  }

  /// Admits `settled`, pre-verified and pre-hashed on worker shards
  /// (`slates_git::receive::verify_unpacked_group`), skipping SHA-1DC, BLAKE3, and commit/tag
  /// parsing on the owner shard, and releases every admission hold even on early refusal.
  pub(crate) fn admit_precomputed_all(
    &mut self,
    state: &mut ShardState,
    settled: Vec<slates_git::receive::SettledObject>,
    admission: &mut slates_git::Admission,
  ) -> Result<(), GitRefused> {
    let mut iter = settled.into_iter();
    let admitted = within_budget(state, 0, |stores| {
      let (content, store) = stores.git(self.repository).ok_or(GitRefused::NoStore)?;
      for item in &mut iter {
        let offset = item.placed.offset;
        let kind = item.placed.kind;
        let expected_len = item.placed.len;
        let admitted = admit_precomputed_object(
          content,
          store,
          (&mut self.push, &mut self.record),
          item.placed,
        );
        admission.release(item.hold);
        admitted?;
        // Git packfiles order commits -> trees -> blobs; caching blobs here copies gigabytes of
        // blob bytes into `Recent` only to evict every commit and tree right before connectivity
        // checking (`Checking::turn`, which never reads blobs). Keep commits/trees/tags hot while
        // any cross-batch blob delta base inflates on demand from the in-RAM pack; skip caching
        // when the worker dropped non-blob bytes to respect `worker_admission` so `Recent` is
        // never poisoned with empty bytes for a non-empty object.
        if kind != slates_git::object_name::Kind::Blob
          && u64::try_from(item.content.len()).ok() == Some(expected_len)
        {
          self.push.keep_read(offset, kind, item.content);
        }
      }
      self.push.true_up_recent(content);
      Ok(())
    });
    for item in iter {
      admission.release(item.hold);
    }
    admitted
  }

  /// Admits `objects`, a pack's as its reader resolved them, queued with their bytes in `bytes`, each held where its
  /// entry lies in the push's pack ([`GitPush::keep_pack_to`]): its bytes named and checked, then kept only as read
  /// lately (`Push::keep_read_lent`, copied where they are kept). Refused at the first object refused; the push keeps
  /// what it admitted before, for its caller to abandon.
  pub(crate) fn admit_placed_all(
    &mut self,
    state: &mut ShardState,
    (objects, bytes): (
      &[(slates_git::unpack::QueuedObject, slates_git::Hold)],
      &[u8],
    ),
  ) -> Result<(), GitRefused> {
    within_budget(state, 0, |stores| {
      let (content, store) = stores.git(self.repository).ok_or(GitRefused::NoStore)?;
      for (queued, _) in objects {
        let object = queued.object(bytes);
        let incoming = Incoming {
          kind: object.kind,
          claimed: Some(object.id),
          content: object.content,
          depth: object.chain.as_ref().map_or(0, |chain| chain.depth),
        };
        let entry = (
          object.stored,
          object.crc,
          object.chain.map(|chain| chain.base),
        );
        admit_object_with_entry(
          content,
          store,
          (&mut self.push, &mut self.record),
          (incoming, Some(object.offset), Some(entry), Named::ByReader),
        )?;
        self
          .push
          .keep_read_lent(object.offset, object.kind, object.content);
      }
      // What it keeps read lately is charged on the store's room (A-861).
      self.push.true_up_recent(content);
      Ok(())
    })
  }

  /// Admits `objects`, handed whole (the server's own commits), in the order the push brought them: written first as a
  /// pack of whole objects (`slates_git::pack::of_whole_placed`, as git's `pack-objects` writes an object it finds no
  /// delta for), which the push holds as its own, each admitted where its entry lies there as a client's is (A-722's
  /// record v4: every push's objects are a pack's, so its record is that pack and a replay makes the store the live
  /// one made). Refused at the first object refused; the push keeps what it admitted before, for its caller to
  /// abandon.
  pub(crate) fn admit_all(
    &mut self,
    state: &mut ShardState,
    objects: &[Incoming<'_>],
  ) -> Result<(), GitRefused> {
    let format = self.push.format();
    let (pack, offsets) = slates_git::pack::of_whole_placed(
      format,
      objects
        .iter()
        .map(|incoming| (incoming.kind, incoming.content)),
    )
    .map_err(|_| GitRefused::Allocation)?;
    let base = self.push.pack_len();
    let sent = base.saturating_add(u64::try_from(pack.len()).unwrap_or(u64::MAX));
    self.keep_pack_to(state, sent, &pack)?;
    within_budget(state, 0, |stores| {
      let (content, store) = stores.git(self.repository).ok_or(GitRefused::NoStore)?;
      for (incoming, offset) in objects.iter().zip(offsets) {
        admit_object(
          content,
          store,
          (&mut self.push, &mut self.record),
          (*incoming, Some(base.saturating_add(offset)), Named::Here),
        )?;
      }
      Ok(())
    })
  }

  /// Admits `objects` each held whole in the content store, as a push no pack brought holds them (a test's).
  #[cfg(test)]
  pub(crate) fn admit_whole_for_test(
    &mut self,
    state: &mut ShardState,
    objects: &[(slates_git::object_name::Kind, Vec<u8>)],
  ) -> Result<(), GitRefused> {
    within_budget(state, 0, |stores| {
      let (content, store) = stores.git(self.repository).ok_or(GitRefused::NoStore)?;
      for (kind, bytes) in objects {
        let incoming = Incoming {
          kind: *kind,
          claimed: None,
          content: bytes,
          depth: 0,
        };
        let into = (&mut self.push, &mut self.record);
        admit_object(content, store, into, (incoming, None, Named::Here))?;
      }
      Ok(())
    })
  }

  /// Seals the push whole: [`GitPush::sealing`]'s turns run to their end in one step (a commit the server makes, whose
  /// push is a version's few objects), all of it in them, since a step that waited for a helper would hold its shard.
  /// Refused, the push is abandoned and its holds given back.
  pub(crate) fn seal(self, state: &mut ShardState) -> Result<SealedPush, GitRefused> {
    let mut sealing = self.sealing_beside(state, None)?;
    loop {
      match sealing.turn(state, u64::MAX)? {
        SealTurn::More(more) => sealing = *more,
        SealTurn::Sealed(sealed) => return Ok(*sealed),
      }
    }
  }

  /// The push's seal begun (A-722 part 4, `slates_git::store::Repository::sealing`): every commit's generation number,
  /// its parents read from the push or the repository (A-614), then its rows written for its landing to adopt (A-722
  /// part 3), a turn at a time ([`SealingPush::turn`]), its sort and its index's tables on the bulk helpers where the
  /// shard has any (`slates_git::store::Staging::helped_by`). Each append then admits its own moves
  /// ([`SealedPush::admit`]). Refused, the push is abandoned and its holds given back.
  pub(crate) fn sealing(self, state: &mut ShardState) -> Result<SealingPush, GitRefused> {
    self.sealing_beside(state, crate::git_push::seal_helpers())
  }

  /// [`GitPush::sealing`] with `helpers`, or in its turns alone for none.
  fn sealing_beside(
    mut self,
    state: &mut ShardState,
    helpers: Option<Box<dyn slates_vcs::index::Helpers>>,
  ) -> Result<SealingPush, GitRefused> {
    let repository = self.repository;
    let push = &mut self.push;
    let begun = within_budget(state, 0, |stores| match stores.git(repository) {
      Some((content, store)) => {
        push.trim_for_sealing(content);
        store
          .repository
          .sealing(content, push)
          .map(|staging| {
            let helped = staging.helped_by(helpers);
            let staging = store.repository.number_apart(push, helped);
            (staging, store.repository.stage_room(push))
          })
          .map_err(GitRefused::Store)
      }
      None => Err(GitRefused::NoStore),
    });
    match begun {
      Ok((staging, room)) => {
        let mut sealing = SealingPush {
          push: self,
          staging,
          room,
          numbering: None,
        };
        sealing.number_beside();
        Ok(sealing)
      }
      Err(refused) => {
        abandon_push(state, self.push);
        Err(refused)
      }
    }
  }

  /// Gives back every hold the push took.
  pub(crate) fn abandon(self, state: &mut ShardState) {
    abandon_push(state, self.push);
  }

  /// Runs `read` over the repository's objects and this push's, the index first (A-638's view), as a ref's work is
  /// built from them (A-618), within the room lent for it: the view lists a tree within the content store's room
  /// ([`lent_to_read`]). None when no git store of the repository is held here.
  pub(crate) fn read<R>(
    &self,
    stores: (&mut Store, &mut VcsStores),
    read: impl FnOnce(&PushedObjects<'_>) -> R,
  ) -> Option<R> {
    lent_to_read(stores, |stores| {
      let (content, git) = stores.git_ref(self.repository)?;
      Some(read(&PushedObjects::new(
        &git.repository,
        content,
        &self.push,
      )))
    })
  }
}

/// A git push being sealed a turn at a time (A-722 part 4; [`GitPush::sealing`]).
pub(crate) struct SealingPush {
  /// The push.
  push: GitPush,
  /// Its seal and stage under way.
  staging: slates_git::store::Staging,
  /// Derived: the most its rows could charge the store, lent each turn (`Repository::stage_room`).
  room: u64,
  /// Its commits being numbered beside its turns, once a bulk helper has them.
  numbering: Option<crate::git_push::NumberedBeside>,
}

/// What a turn of a push's seal left.
pub(crate) enum SealTurn {
  /// More turns remain (boxed: the push is most of its size).
  More(Box<SealingPush>),
  /// Sealed and staged (boxed too: a sealed push is hundreds of bytes).
  Sealed(Box<SealedPush>),
}

impl SealingPush {
  /// Whether its last turn ended with nothing to do until a bulk helper ends a job of it: its turns wait for
  /// [`SealingPush::poll_helped`].
  pub(crate) fn is_waiting(&self) -> bool {
    self.staging.is_waiting()
  }

  /// Whether a bulk helper has its commits to number, or has numbered them (test diagnostic).
  #[cfg(test)]
  pub(crate) fn is_numbered_beside(&self) -> bool {
    self.numbering.is_some()
  }

  /// Ready once its next turn has something to do: the helper that numbers its commits has ended, where they are what it
  /// waits for, or a job of its staging's has (`slates_git::store::Staging::poll_helped`).
  pub(crate) fn poll_helped(
    &mut self,
    waiting: &mut core::task::Context<'_>,
  ) -> core::task::Poll<()> {
    match &mut self.numbering {
      Some(numbering) if self.staging.awaits_numbering() => numbering.poll_ended(waiting),
      _ => self.staging.poll_helped(waiting),
    }
  }

  /// Gives a bulk helper the push's commits to number beside its turns (`slates_git::store::Staging::take_numbering`),
  /// where its staging has them to give and a helper has room now: asked again after each turn until its turns come to
  /// number them.
  fn number_beside(&mut self) {
    if !self.staging.has_numbering() {
      return;
    }
    let (push, staging) = (&mut self.push.push, &mut self.staging);
    self.numbering = crate::git_push::NumberedBeside::begun(|| staging.take_numbering(push));
  }

  /// One turn of the seal, held to `ns` of the shard's clock and a unit at least, its rows' room lent. Refused, the push
  /// and its staging are given back.
  pub(crate) fn turn(mut self, state: &mut ShardState, ns: u64) -> Result<SealTurn, GitRefused> {
    let repository = self.push.repository;
    let (push, staging) = (&mut self.push.push, &mut self.staging);
    let turned = within_budget(state, self.room, |stores| match stores.git(repository) {
      Some((content, store)) => {
        let mut clock = crate::git_push::ShardClock;
        let quantum = slates_git::store::hook_view::Quantum {
          clock: &mut clock,
          ns,
        };
        store
          .repository
          .stage_turn(content, push, staging, quantum)
          .map_err(GitRefused::Store)
      }
      None => Err(GitRefused::NoStore),
    });
    match turned {
      Ok(false) => {
        self.number_beside();
        Ok(SealTurn::More(Box::new(self)))
      }
      Ok(true) => {
        state.count(
          PUSH_PRECOMPUTED_ENTRY_CRCS,
          self.push.push.precomputed_entry_crcs(),
        );
        state.count(HELPER_GENERATIONS_COMMITS, self.staging.numbered_apart());
        Ok(SealTurn::Sealed(Box::new(SealedPush {
          repository,
          push: self.push.push,
          moves: Vec::new(),
          keyed: Vec::new(),
          objects: self.push.record,
          prepared_by_slot: HashMap::new(),
          unslotted_prepared: Vec::new(),
          pending_slots: Vec::new(),
          admitted_meta: None,
          committed_slots: HashMap::new(),
          admission_seen: slates_git::away::WaitOnce::default(),
          restage_seen: slates_git::away::WaitOnce::default(),
          named: None,
          packed: None,
          landed: 0,
          attempt: homes::AttemptHolds::default(),
        })))
      }
      Err(refused) => {
        self.abandon(state);
        Err(refused)
      }
    }
  }

  /// Gives back every hold the push and its staging took.
  pub(crate) fn abandon(self, state: &mut ShardState) {
    let given = {
      let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
      lent
        .stores
        .content
        .as_mut()
        .map_or(Ok(()), |content| self.staging.abandon(content))
    };
    if given.is_err() {
      state.count(RELEASE_REFUSED, 1);
    }
    abandon_push(state, self.push.push);
  }
}

/// Gives back `push`'s holds, then settles.
fn abandon_push(state: &mut ShardState, push: Push) {
  let given = match state.vcs_stores.content.as_mut() {
    Some(content) => push.abandon(content).is_ok(),
    None => true,
  };
  if !given {
    state.count(RELEASE_REFUSED, 1);
  }
  settle(state);
}

/// Who named an object [`admit_object`] admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named {
  /// The pack's reader, by git's rule from the bytes handed over, in the repository's format: its claimed id is that
  /// name, so it is not hashed again (gate r870: every pushed object was SHA-1'd twice).
  ByReader,
  /// Another source: the object is named here and checked against the id it claims.
  Here,
}

/// Admits an object already pre-verified and hashed on worker shards
/// (`slates_git::receive::verify_unpacked`) without re-hashing or re-parsing on the owner shard.
fn admit_precomputed_object(
  content: &ContentStore,
  store: &GitStore,
  (push, record): (&mut Push, &mut RecordWriter),
  placed: slates_git::store::PrecomputedPlaced,
) -> Result<(), GitRefused> {
  if store.repository.object(content, &placed.id).is_some() {
    push.entry_at(placed.offset, placed.id);
    return Ok(());
  }
  let kind = placed.kind;
  let (id, admitted) = push
    .admit_precomputed::<Infallible>(placed)
    .map_err(GitRefused::Object)?;
  if admitted == Admitted::New {
    let held = push
      .object(&id)
      .ok_or(GitRefused::Store(StoreRefused::Unreadable { id }))?;
    record.object(Noted {
      kind,
      id,
      identity: held.identity,
      len: held.len,
    });
  }
  Ok(())
}

/// Admits one object into `push`: named by git's rule and checked against the id its source claims (A-614), or, named
/// by the pack's reader from these bytes ([`Named::ByReader`]), taken under that name. An object
/// arriving under a claimed id the repository indexes already is passed over, since the store reads an indexed object
/// from its index before any push (A-638's order). Every object new to the push is noted for the record by the root its
/// quarantine holds it under, whether or not the repository holds it now: which of them the record holds is decided
/// when an append commits ([`SealedPush::names_now`]), by the predicate that commit gives positions by, since another push can
/// commit an object this one holds between its admission and its append, and a store made again from the log can lose
/// one. So the record names exactly the objects its commit positions.
fn admit_object(
  content: &mut ContentStore,
  store: &GitStore,
  (push, record): (&mut Push, &mut RecordWriter),
  (incoming, offset, named): (Incoming<'_>, Option<u64>, Named),
) -> Result<(), GitRefused> {
  admit_object_with_entry(
    content,
    store,
    (push, record),
    (incoming, offset, None, named),
  )
}

/// Precomputed pack entry span, IEEE CRC32, and optional delta base id captured during unpack.
type PackEntryMeta = (u64, u32, Option<ObjectId>);

/// Inner implementation of [`admit_object`] optionally carrying unpack-captured `(raw_len, crc32,
/// base)` pack metadata so sealing does not re-read headers or re-hash raw entry bytes.
fn admit_object_with_entry(
  content: &mut ContentStore,
  store: &GitStore,
  (push, record): (&mut Push, &mut RecordWriter),
  (incoming, offset, entry, named): (Incoming<'_>, Option<u64>, Option<PackEntryMeta>, Named),
) -> Result<(), GitRefused> {
  if let Some(claimed) = incoming.claimed
    && store.repository.object(content, &claimed).is_some()
  {
    // A-864: its entry is still noted, so the one before it ends where it begins and a delta against it is named.
    if let Some(offset) = offset {
      push.entry_at(offset, claimed);
    }
    return Ok(());
  }
  let naming = store.repository.naming();
  // An object of the push's own pack is held where it lies there (`slates_git::store::Push::admit_placed`); one no pack
  // brought (the server's own commits, a replay's) in the content store.
  let (id, admitted) = match (offset, named, incoming.claimed, entry) {
    // Named by the pack's reader from these bytes: not hashed again (`Push::admit_placed_named_with_entry`).
    (Some(offset), Named::ByReader, Some(id), Some(entry)) => {
      push.admit_placed_named_with_entry::<Infallible>(content, (incoming, offset), id, entry)
    }
    (Some(offset), Named::ByReader, Some(id), None) => {
      push.admit_placed_named::<Infallible>(content, (incoming, offset), id)
    }
    (Some(offset), _, _, _) => {
      push.admit_placed::<_, Infallible>(content, &naming, (incoming, offset))
    }
    (None, _, _, _) => push.admit::<_, Infallible>(content, &naming, incoming),
  }
  .map_err(GitRefused::Object)?;
  if admitted == Admitted::New {
    let held = push
      .object(&id)
      .ok_or(GitRefused::Store(StoreRefused::Unreadable { id }))?;
    record.object(Noted {
      kind: incoming.kind,
      id,
      identity: held.identity,
      len: held.len,
    });
  }
  Ok(())
}

/// Whether the repository lacks an object: the predicate a commit gives positions by ([`SealedPush::names_now`]).
fn lacks<'s>(content: &'s ContentStore, store: &'s GitStore) -> impl Fn(&ObjectId) -> bool + 's {
  move |id| store.repository.object(content, id).is_none()
}

/// Seals `push` and admits each of `moves` against the store, in order (A-614's `seal` and `admit`).
#[cfg(test)]
fn seal_moves(
  content: &mut ContentStore,
  store: &mut GitStore,
  push: &mut Push,
  moves: &[RecordedMove],
) -> Result<Vec<Move>, GitRefused> {
  store
    .repository
    .seal(content, push)
    .and_then(|()| store.repository.stage(content, push))
    .map_err(GitRefused::Store)?;
  admit_moves(content, store, push, moves)
}

/// Admits each of `moves` against the store and the sealed `push`, in order (A-614's `admit`).
#[cfg(test)]
fn admit_moves(
  content: &ContentStore,
  store: &GitStore,
  push: &Push,
  moves: &[RecordedMove],
) -> Result<Vec<Move>, GitRefused> {
  moves
    .iter()
    .map(|(green, _, head)| {
      store
        .repository
        .admit(content, push, *green, *head)
        .map_err(GitRefused::Store)
    })
    .collect()
}

/// Seals `push` and admits each of `moves` for warm-restart replay, skipping redundant `Phase::Base`
/// history walks because [`based_moves`] validates and installs the record's recorded bases next.
fn seal_moves_for_replay(
  content: &mut ContentStore,
  store: &mut GitStore,
  push: &mut Push,
  moves: &[RecordedMove],
) -> Result<Vec<Move>, GitRefused> {
  store
    .repository
    .seal(content, push)
    .and_then(|()| store.repository.stage(content, push))
    .map_err(GitRefused::Store)?;
  moves
    .iter()
    .map(|(green, _, head)| {
      store
        .repository
        .admit_for_replay(content, push, *green, *head)
        .map_err(GitRefused::Store)
    })
    .collect()
}

/// A replay's admitted `moves`, each made at the base its record names in place of the one the heads the replay met
/// gave (A-850, `Repository::based_with_prior`), including intra-record bases from earlier moves `j < i` of the same
/// batched `Record` (Wave 12-C). Refused [`GitRefused::Unaligned`] unless there is one base for each move, and as the
/// store refuses any base it could not have been made at.
pub(super) fn based_moves(
  content: &ContentStore,
  store: &GitStore,
  push: &Push,
  (moves, bases): (Vec<Move>, &[RecordedBase]),
) -> Result<Vec<Move>, GitRefused> {
  if moves.len() != bases.len() {
    return Err(GitRefused::Unaligned);
  }
  let mut prior_by_key: HashMap<(u64, usize), ObjectId> = HashMap::with_capacity(moves.len());
  let mut out = Vec::with_capacity(moves.len());
  for (admitted, base) in moves.into_iter().zip(bases) {
    let green = admitted.green();
    let to = admitted.to();
    let prior_entry = base.and_then(|(base_green, base_version)| {
      let at = usize::try_from(base_version).ok()?;
      let prior_to = *prior_by_key.get(&(base_green, at))?;
      Some((base_green, at, prior_to))
    });
    let based = store
      .repository
      .based_with_prior(content, push, admitted, *base, prior_entry.as_slice())
      .map_err(GitRefused::Store)?;
    if let Some(head) = to {
      let repo_version = store.repository.versions(green);
      prior_by_key.entry((green, repo_version)).or_insert(head);
    }
    out.push(based);
  }
  Ok(out)
}

/// Promotes staged `(slot -> (green, repo_version, expected_head))` mappings into
/// `committed_slots` strictly for pending base slots still referenced by remaining
/// `prepared_by_slot` entries, pruning any older mappings no longer referenced so
/// `committed_slots.len() <= prepared_by_slot.len()` always holds and drops to 0 whenever
/// `prepared_by_slot` is empty.
fn record_committed_slots(
  sealed: &mut SealedPush,
  pending_slots: Vec<(u64, (u64, usize, ObjectId))>,
) {
  let needed = NeededSlots::collect(&sealed.prepared_by_slot);
  if needed.is_empty() {
    sealed.committed_slots.clear();
    return;
  }
  sealed
    .committed_slots
    .retain(|slot, _| needed.contains(*slot));
  for (slot, entry) in pending_slots {
    if needed.contains(slot) {
      sealed.committed_slots.insert(slot, entry);
    }
  }
}

/// Captures post-commit `committed_slots` candidates and resolution counters from `sealed` before
/// `sealed.moves` is cleared, without mutating `sealed.committed_slots` until durable DB commit
/// succeeds.
fn take_committed_slots_pending(
  sealed: &mut SealedPush,
  committed_versions: &[u64],
) -> CommittedSlotsPending {
  let meta = sealed.admitted_meta.take();
  sealed.pending_slots.clear();
  let Some(meta) = meta else {
    return CommittedSlotsPending::default();
  };
  let needed = NeededSlots::collect(&sealed.prepared_by_slot);
  let mut slots = Vec::new();
  if !needed.is_empty() {
    for ((movement, origin), &version) in sealed
      .moves
      .iter()
      .zip(&meta.origins)
      .zip(committed_versions)
    {
      if let (Some(head), Some(slot), Ok(ver)) =
        (movement.to(), origin.slot, usize::try_from(version))
        && needed.contains(slot)
      {
        slots.push((slot, (movement.green(), ver, head)));
      }
    }
  }
  CommittedSlotsPending {
    slots,
    intra_batch_hits: meta.intra_batch_hits,
    committed_slot_hits: meta.committed_slot_hits,
    sync_readmits: meta.sync_readmits,
  }
}

/// Commits `sealed` into its repository's store (module docs), once the entry that holds its record has passed the
/// register's guard and before anything of the entry is applied: positions, rows and versions as A-614's commit makes
/// them, then each moved green's derived value kept. Committed, the store holds the push's objects and later records
/// hold its moves alone; returns staged [`CommittedSlotsPending`] for the caller to apply via
/// [`SealedPush::apply_committed_slots`] strictly after durable DB persistence succeeds. Refused, nothing of the store
/// changed and the push still holds its objects.
pub(crate) fn commit(
  state: &mut ShardState,
  sealed: &mut SealedPush,
) -> Result<CommittedSlotsPending, GitRefused> {
  let repository = sealed.repository;
  // The pack the staging put in the content store, where its changeset landed on the node's store (A-767 C5).
  let landed_pack = (sealed.landed > 0)
    .then(|| sealed.push.stored_pack())
    .flatten();
  let committed_versions = within_budget(state, 0, |stores| {
    let (content, store) = stores.git(repository).ok_or(GitRefused::NoStore)?;
    commit_moves_returning_versions(
      content,
      store,
      &mut sealed.push,
      (&sealed.moves, &sealed.keyed),
    )
  })?;
  let pending = take_committed_slots_pending(sealed, &committed_versions);
  sealed.moves.clear();
  sealed.keyed.clear();
  sealed.objects = RecordWriter::default();
  sealed.homed_committed();
  settle_landings_sliced(state, repository);
  let shedding = sealed.push.take_shedding();
  shed_sliced(state, shedding);
  // A synchronous audit shard's history can bring nothing back (a bring-back awaits the node's store), so its landed
  // packs stay resident ([`KEEP_LANDED`]); a daemon's edges and tasks, and every let-go test, let them go.
  #[cfg(test)]
  let landed_pack = landed_pack.filter(|_| !KEEP_LANDED.with(core::cell::Cell::get));
  // Goal 93 item 2b, lifted again (main 01a20182's order of 2026-11-23, after r165): every read of a let-go window
  // stops at a unit boundary and is brought back (w-git's 0c3f42cea and 7f7793c58: the fetch stream's and the
  // encoding's reads where an object lies, besides A-864's readers), and the let-go is sliced off the owing step
  // (3e1588a54). Never under a fetch's answer or an encoding, nor under a push still deciding its refs (a non-atomic
  // push's later refs read its objects): owed until the push ends or the repository goes idle, then let go a slice a
  // turn ([`let_go_sliced`]).
  if LANDED_LET_GO && let Some((pack, _)) = landed_pack {
    if landed_let_go_may(state, repository, 0) {
      let_go_sliced(state, pack);
    } else {
      state
        .vcs_stores
        .landed_owed
        .entry(repository)
        .or_default()
        .push(pack);
    }
  }
  Ok(pending)
}

/// Starts the task that maps repository `id`'s landings of several moves by position a slice a turn
/// ([`slates_git::store::Repository::settle_landings_turn`], P2 piece 2), where it has any and no task maps them yet:
/// never in the landing's step, whose commit records each move's brought set and maps no position. Unspawned, counted
/// [`LANDINGS_UNSETTLED_UNSPAWNED`], they wait for the repository's next commit to start one; meanwhile a look-up reads
/// the moves' sets.
fn settle_landings_sliced(state: &mut ShardState, id: RepositoryId) {
  let unsettled = state
    .vcs_stores
    .git_ref(id)
    .is_some_and(|(_, store)| store.repository.landings_unsettled());
  if !unsettled || !state.vcs_stores.settling_landings.insert(id) {
    return;
  }
  let turns = async move {
    loop {
      // Each slice waits while a publication of the shard's image is owed past its bound (A-870 piece 2), as the
      // landed let-go's do.
      crate::content_holder::image_resumed().await;
      if crate::state::with_state_counted(|state| settle_landings_turn(state, id)) != Some(false) {
        break;
      }
      slates_rt::futures::yield_now().await;
    }
    let _ =
      crate::state::with_state_counted(|state| state.vcs_stores.settling_landings.remove(&id));
  };
  let spawned = slates_rt::futures::spawn(turns).and_then(slates_rt::futures::detach);
  if spawned.is_err() {
    state.vcs_stores.settling_landings.remove(&id);
    state.count(LANDINGS_UNSETTLED_UNSPAWNED, 1);
  }
}

impl VcsStores {
  /// Whether a task maps repository `id`'s landings of several moves now ([`settle_landings_sliced`]).
  #[cfg(test)]
  pub(crate) fn settles(&self, id: RepositoryId) -> bool {
    self.settling_landings.contains(&id)
  }

  /// The landed pushes' maps by object still queued to be freed ([`shed_sliced`]), and whether its task runs.
  #[cfg(test)]
  pub(crate) fn sheds(&self) -> (usize, bool) {
    (self.shedding.0.len(), self.shedding.1)
  }
}

/// One turn of repository `id`'s landings mapped by position, for the shard's step quantum, a unit at least: whether
/// they are all mapped, or its store gone. A refusal of the store's room for a landing's runs ends the task, counted
/// [`LANDINGS_SETTLE_REFUSED`]: the landing stays answered by its moves' sets, for the next commit's task.
fn settle_landings_turn(state: &mut ShardState, id: RepositoryId) -> bool {
  let ns = state.config.step_quantum_ns();
  let room = state
    .vcs_stores
    .git_ref(id)
    .map_or(0, |(_, store)| store.repository.settle_room());
  let settled = within_budget(state, room, |stores| {
    let (content, store) = stores.git(id)?;
    let mut clock = crate::git_push::ShardClock;
    let quantum = slates_git::store::hook_view::Quantum {
      clock: &mut clock,
      ns,
    };
    Some(store.repository.settle_landings_turn(content, quantum))
  });
  match settled {
    Some(Ok(done)) => done,
    None => true,
    Some(Err(_)) => {
      state.count(LANDINGS_SETTLE_REFUSED, 1);
      true
    }
  }
}

/// Queues what a landed push gave up of its maps by object (`slates_git::store::Shedding`, P2 piece 3) to be freed a
/// slice a turn, never in the landing's step, and starts the task that frees the queue where none runs. Unspawned,
/// counted [`SHED_UNSPAWNED`], the queue waits for the next landing to start one.
fn shed_sliced(state: &mut ShardState, shedding: slates_git::store::Shedding) {
  if shedding.is_empty() {
    return;
  }
  state.vcs_stores.shedding.0.push_back(shedding);
  if state.vcs_stores.shedding.1 {
    return;
  }
  state.vcs_stores.shedding.1 = true;
  let turns = async {
    loop {
      // Each slice waits while a publication of the shard's image is owed past its bound (A-870 piece 2), as the
      // landed let-go's do.
      crate::content_holder::image_resumed().await;
      if crate::state::with_state_counted(shed_turn) != Some(false) {
        break;
      }
      slates_rt::futures::yield_now().await;
    }
    let _ = crate::state::with_state_counted(|state| state.vcs_stores.shedding.1 = false);
  };
  let spawned = slates_rt::futures::spawn(turns).and_then(slates_rt::futures::detach);
  if spawned.is_err() {
    state.vcs_stores.shedding.1 = false;
    state.count(SHED_UNSPAWNED, 1);
  }
}

/// One turn of the queue [`shed_sliced`] keeps: the oldest landed push's maps freed an entry a unit for the shard's
/// step quantum, a unit at least, counted [`SHED_ENTRIES`]. Whether the queue is empty.
fn shed_turn(state: &mut ShardState) -> bool {
  let ns = state.config.step_quantum_ns();
  let mut clock = crate::git_push::ShardClock;
  let queue = &mut state.vcs_stores.shedding.0;
  let Some(oldest) = queue.front_mut() else {
    return true;
  };
  let (done, freed) = oldest.turn(slates_git::store::hook_view::Quantum {
    clock: &mut clock,
    ns,
  });
  if done {
    queue.pop_front();
  }
  let empty = queue.is_empty();
  state.count(SHED_ENTRIES, freed);
  empty
}

/// Format: the status counter of the entries of landed pushes' maps by object freed after their landings' steps
/// (`shed_turn`).
pub(crate) const SHED_ENTRIES: &str = "vcs_store.landed.shed_entries";

/// Format: the status counter of the tasks to free landed pushes' maps that could not be spawned (`shed_sliced`).
pub(crate) const SHED_UNSPAWNED: &str = "vcs_store.landed.shed_unspawned";

/// Format: the status counter of the tasks to map a repository's landings of several moves that could not be spawned
/// (`settle_landings_sliced`): the landings wait for the repository's next commit.
pub(crate) const LANDINGS_UNSETTLED_UNSPAWNED: &str = "vcs_store.landings.unsettled_unspawned";

/// Format: the status counter of the turns refused the store's room for a landing's runs (`settle_landings_turn`).
pub(crate) const LANDINGS_SETTLE_REFUSED: &str = "vcs_store.landings.settle_refused";

// The tests' switch, kept on the shard that serves the history, so a test's daemon alone meets it.
#[cfg(test)]
thread_local! {
  /// Whether a push's commit keeps its landed pack resident on this shard (true: the guard's old behaviour): set by
  /// `test_store::keep_landed` for a history whose point is residency, or whose reads are the store's own calls with no driver
  /// to bring a let-go window back, as the edges', the green build's and the rebuild's do.
  pub(crate) static KEEP_LANDED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Lets go again the window `window` a read brought back ([`read_through::bring_back`]) once the read has passed it (w-git's
/// fetch look-ahead, goal 93): by the same rules as a landed pack's let-go, a landed window whatever its holders, unless a
/// home holds it here ([`landed_pin`], refused `Pinned`, which its caller leaves). The bytes freed. A window a second
/// fetch still needs is brought back again by that fetch's own read: a read again, never another's bytes.
pub(crate) fn let_go_read(
  state: &mut ShardState,
  window: &slates_vcs::ContentId,
) -> Result<u64, slates_vcs::LetGoRefused> {
  let pin = landed_pin(window);
  let freed = within_budget(state, 0, |stores| {
    stores
      .content_mut()
      .ok_or(slates_vcs::LetGoRefused::NotHeld)?
      .let_go_landed(window, pin)
  });
  if let Ok(bytes) = freed {
    state.count(LANDED_LET_GO_BYTES, bytes);
  }
  freed
}

/// Whether any work on repository `id` beyond the caller's own (`own_intakes`, `own_fetches`) is active now
/// (another fetch, another intake, or an encoding under way). While sibling works are live on the same repository,
/// a finishing push or fetch unpins its resident pack windows without evicting them back to disk so concurrent peers
/// reuse the already-resident windows instead of re-reading and re-hashing them; the last work to finish lets every
/// resident landed window go (`let_go_behind`, `let_go_owed_as_push_ends`, `give_back_idle`).
pub(crate) fn other_works_live(
  state: &ShardState,
  id: RepositoryId,
  own_intakes: u64,
  own_fetches: u64,
) -> bool {
  crate::vcs_share::fetches_live(id) > own_fetches
    || crate::vcs_share::intakes_live(id) > own_intakes
    || git_encode::ahead_under_way(state, id)
}

/// Whether repository `id`'s landed packs may be let go now (goal 93 item 2b): no fetch of it answered, no encoding of
/// it under way, and no intake of it under way but `own` (a push's own, as it ends): a push still deciding its refs
/// reads the objects its pack staged (w-git and main 01a20182, 2026-11-22: a non-atomic many-ref push's later refs).
fn landed_let_go_may(state: &ShardState, id: RepositoryId, own: u64) -> bool {
  !other_works_live(state, id, own, 0)
}

/// Lets go of the landed packs repository `id` owes a let-go ([`VcsStores`]'s `landed_owed`): what its going idle runs
/// (`git_encode::give_back_idle`), no fetch of it answered and no encoding under way. Kept owed while a push of it is
/// under way, whose later refs read their objects: its end lets them go ([`let_go_owed_as_push_ends`]).
pub(crate) fn let_go_owed(state: &mut ShardState, id: RepositoryId) {
  if crate::vcs_share::intakes_live(id) > 0 {
    return;
  }
  let_go_owed_now(state, id);
}

/// Lets go of the landed packs repository `id` owes a let-go as a push of it ends (its `ReceivePack` dropped, its own
/// intake still counted): where no other intake, no fetch and no encoding of it is under way, also releases the
/// repository's recent delta-base cache, kept zlib states, and any excess idle arena extents; else the last of them to
/// end does, or its going idle.
pub(crate) fn let_go_owed_as_push_ends(state: &mut ShardState, id: RepositoryId) {
  if !landed_let_go_may(state, id, 1) {
    return;
  }
  if state.vcs_stores.landed_owed.contains_key(&id) {
    let_go_owed_now(state, id);
  }
  let_go_resident_packs(state, id, 1);
  let recent = state.vcs_stores.git(id).map_or(0, |(content, store)| {
    store.repository.let_go_recent(content)
  });
  if recent > 0 {
    state.count(git_encode::GIVEN_BACK_IDLE, recent);
  }
  slates_git::store::deflaters::let_go();
  upload::count_deflaters(state);
  settle(state);
  release_excess_extents(state);
}

/// Re-lets-go any landed pack of git repository `id` that still has resident windows in RAM (for example brought back
/// by `git_derive`, `git_encode`, `ls-refs`, or a subsequent push's `peel_away`/thin-base read), once no fetch,
/// encoding, or intake past `own` is active on `id`.
pub(crate) fn let_go_resident_packs(state: &mut ShardState, id: RepositoryId, own: u64) {
  if !LANDED_LET_GO || !landed_let_go_may(state, id, own) {
    return;
  }
  #[cfg(test)]
  if KEEP_LANDED.with(core::cell::Cell::get) {
    return;
  }
  let resident: Vec<slates_vcs::ContentId> = match state.vcs_stores.git_ref(id) {
    Some((content, store)) => store
      .repository
      .packs()
      .map(|(pack, _)| pack)
      .filter(|pack| content.has_resident_landed_window(pack))
      .collect(),
    None => Vec::new(),
  };
  for pack in resident {
    let_go_sliced(state, pack);
  }
}

/// [`let_go_owed`]'s let-go, its conditions met: each pack queued to be let go a slice a turn ([`let_go_sliced`]), never
/// walked whole within the step that owes it (a push's drop, a repository's idle give-back).
fn let_go_owed_now(state: &mut ShardState, id: RepositoryId) {
  // The windows a replay found let go, at their numbers, first: let go again at the same numbers as the image
  // published them ([`VcsStores::replay_aways`]); the owed packs' let-go then lets go what is still held.
  let aways = state
    .vcs_stores
    .replay_aways
    .remove(&id)
    .unwrap_or_default();
  let mut waiting = Vec::new();
  for at in aways {
    // A landed pack's window, let go whatever its holders by the landed let-go's own rule (`landed_pin`: a home
    // holding it here without its record pins it); the home's record of where it lies came back with the image
    // (`homes::restore_landed`), so the home needs nothing more.
    let pin = landed_pin(&at.identity);
    let again = within_budget(state, 0, |stores| match stores.content_mut() {
      Some(content) => content.let_go_landed_again(at, pin),
      None => Err(slates_vcs::LetGoRefused::NotHeld),
    });
    match again {
      Ok(freed) => {
        state.count(REPLAY_LET_GO_AGAIN, 1);
        state.count(LANDED_LET_GO_BYTES, freed);
      }
      // Away already (the replay read it where it lay) is as it was published.
      Err(slates_vcs::LetGoRefused::Away) => {}
      // A pin delays it, never renumbers it (main 01a20182's ruling of 2026-11-27 17:55): an unlanded push of the same
      // bytes (`ContentStore::pin_unlanded`), or a home holding the window here without its record, holds it now; it
      // stays owed at its image number, which is still free (numbers are never reused, and the store's next starts
      // past the image's), and the repository's next owed let-go lets it go there. The sliced let-go leaves it alone
      // meanwhile ([`owed_at_its_number`]).
      Err(slates_vcs::LetGoRefused::Unlanded | slates_vcs::LetGoRefused::Pinned { .. }) => {
        state.count(REPLAY_LET_GO_WAITED, 1);
        waiting.push(at);
      }
      // Any other refusal is a bug signal, not a case: numbers are never reused and restore keeps the image's, so the
      // window is left to its pack's owed let-go, which renumbers it, and that is counted and logged for the oracle to
      // fail on (t_c1 holds `REPLAY_KEPT_AGAIN` to 0; main 01a20182's ruling of 2026-11-27 17:54, CLAUDE.md §2 item 7).
      Err(refused) => {
        state.count(REPLAY_KEPT_AGAIN, 1);
        slates_machine::log_line!(
          "slates-server: partition {}: a window a replay brought back was not let go again at its number \
           ({refused:?}): let go by its pack's owed let-go instead",
          state.partition
        );
      }
    }
  }
  if !waiting.is_empty() {
    state.vcs_stores.replay_aways.insert(id, waiting);
  }
  let owed = state.vcs_stores.landed_owed.remove(&id).unwrap_or_default();
  for pack in owed {
    let_go_sliced(state, pack);
  }
}

/// Whether `window` waits to be let go at the number a warm restart's image had it at ([`VcsStores::replay_aways`]):
/// the sliced let-go leaves it alone, which would give it a new one.
fn owed_at_its_number(state: &ShardState, window: &slates_vcs::ContentId) -> bool {
  state
    .vcs_stores
    .replay_aways
    .values()
    .any(|aways| aways.iter().any(|at| at.identity == *window))
}

/// Counter: a window a replay brought back whose let-go again at its image number waited for a pin to go (an unlanded
/// push of the same bytes, or a home holding it here without its record): a legitimate event, the window let go at the
/// same number by the repository's next owed let-go ([`let_go_owed_now`]). Format: a counter name in the daemon's
/// status report.
pub(crate) const REPLAY_LET_GO_WAITED: &str = "vcs_store.replay_let_go_waited";

/// Counter: a window a replay brought back let go again at the let-go number the image had it at ([`let_go_owed_now`],
/// `ContentStore::let_go_landed_again`): the rule's non-vacuity count (t_c1). Format: a counter name in the daemon's
/// status report.
pub(crate) const REPLAY_LET_GO_AGAIN: &str = "vcs_store.replay_let_go_again";

/// Counter: a window a replay brought back that was not let go again at its let-go number ([`let_go_owed_now`]),
/// left to its pack's owed let-go, which gives it a new one: zero in every correct use, each logged. Format: a counter
/// name in the daemon's status report.
pub(crate) const REPLAY_KEPT_AGAIN: &str = "vcs_store.replay_kept_again";

/// A landed pack's let-go under way on this shard (goal 93 item 2b; main 01a20182's order of 2026-11-23: one walk over
/// a 600 MB pack inside a push's step is a bounded-work breach): its windows listed on its first slice, then let go a
/// slice a turn within the shard's step quantum (main's ruling of 2026-11-23: the quantum alone ends a slice, never a
/// fixed count, R3).
#[derive(Debug)]
pub(crate) struct LettingGo {
  /// The pack.
  pack: slates_vcs::ContentId,
  /// Whether this shard is the pack's home in the region: each window recorded where it lies on the node's store and
  /// let go unpinned (`homes::record_landed_here`), as `homes::landed_pack_here` does whole.
  home: bool,
  /// Whether this shard holds the pack for its repository: each window let go unless a home holds it here
  /// ([`landed_pin`]).
  owner: bool,
  /// The pack's windows, each with its offset, and the pack's length: listed on the first slice.
  layout: Option<(Vec<(slates_vcs::ContentId, u64)>, u64)>,
  /// The next window to let go.
  next: usize,
  /// Whether the pack's names are released once its every window is let go: a landed Mercurial push segment's
  /// sections, which its push held until they landed (`hg_run::give_back_sections`).
  release: bool,
}

/// Counter: slices of landed packs' let-go run ([`let_go_turn`]): its non-vacuity, a large pack taking many. Format: a
/// counter name.
pub(crate) const LET_GO_SLICES: &str = "vcs_store.landed.let_go_slices";
/// Counter: slices of landed packs' let-go that ran past the shard's step quantum ([`let_go_turn`]): each one window,
/// the unit a slice takes at least, whose let-go alone outlasted the quantum. Format: a counter name.
pub(crate) const LET_GO_PAST_QUANTUM: &str = "vcs_store.landed.let_go_past_quantum";

/// Queues `pack`'s let-go on this shard as its repository's owner, and on its home in the region as that ([`LettingGo`]):
/// the home here queued with it, another shard's told to queue its own. The task that turns them is started where none
/// runs.
fn let_go_sliced(state: &mut ShardState, pack: slates_vcs::ContentId) {
  let_go_sliced_releasing(state, pack, false);
}

/// Queues `pack`'s let-go a slice a turn as [`let_go_sliced`] does, its names released once every window is let go: a
/// landed Mercurial push segment's section, which its push gives back (`hg_run::give_back_sections`; main's 57k of
/// 2026-11-27 19:00: given back whole in one borrow, 264.5 MB into the frees held for the committed image).
pub(crate) fn let_go_sliced_then_release(state: &mut ShardState, pack: slates_vcs::ContentId) {
  let_go_sliced_releasing(state, pack, true);
}

/// [`let_go_sliced`], the owner's share releasing the pack's names at its end where `release`.
fn let_go_sliced_releasing(state: &mut ShardState, pack: slates_vcs::ContentId, release: bool) {
  let shard = state.shard;
  let home = homes::home_of(&state.shards, &pack);
  if let Some(other) = home.filter(|home| *home != shard) {
    let budget_ns = crate::fleet::live_budget().max_deadline_ns();
    let told = slates_rt::futures::spawn(async move {
      let _ = crate::xshard::call_in_shard_time(
        shard,
        other,
        move |state| queue_let_go(state, pack, (true, false, false)),
        budget_ns,
      )
      .await;
    })
    .and_then(slates_rt::futures::detach);
    if told.is_err() {
      state.count(LANDED_HOME_UNTOLD, 1);
    }
  }
  queue_let_go(state, pack, (home == Some(shard), true, release));
}

/// Queues `pack`'s let-go here, as its home and as its owner where each is true, and starts the task that turns the
/// queue where none runs. A home's share is queued only where the region holds the pack here.
fn queue_let_go(
  state: &mut ShardState,
  pack: slates_vcs::ContentId,
  (home, owner, release): (bool, bool, bool),
) {
  let home = home && homes::region_holds_here(&pack) > 0;
  if !home && !owner {
    return;
  }
  state.vcs_stores.letting_go.0.push_back(LettingGo {
    pack,
    home,
    owner,
    layout: None,
    next: 0,
    release: release && owner,
  });
  if state.vcs_stores.letting_go.1 {
    return;
  }
  state.vcs_stores.letting_go.1 = true;
  let turns = async {
    loop {
      // Each slice waits while a publication of the shard's image is owed past its bound (A-870 piece 2, main's
      // progress rule), woken by the publication that carries it up.
      crate::content_holder::image_resumed().await;
      if crate::state::with_state_counted(let_go_turn) != Some(true) {
        break;
      }
      slates_rt::futures::yield_now().await;
    }
    let _ = crate::state::with_state_counted(|state| {
      state.vcs_stores.letting_go.1 = false;
      release_excess_extents(state);
    });
  };
  match slates_rt::futures::spawn(turns) {
    Ok(task) => {
      let _ = slates_rt::futures::detach(task);
    }
    // No task to spare: the queue is turned by the next let-go that starts one.
    Err(_) => state.vcs_stores.letting_go.1 = false,
  }
}

/// Releases wholly free (and deferred-free-only) content-arena extents back to the pool and OS
/// when the arena holds excess capacity past `state.store.demand()` (A-98, A-848). Publishes the
/// shard image once so deferred captures settle before `Store::release_idle()` unmaps/unlinks or
/// hole-punches the empty extents.
pub(crate) fn release_excess_extents(state: &mut ShardState) {
  if state.store.has_releasable_extents() {
    let _ = crate::verbs::publish_shard(state);
  }
}

/// One slice of the landed packs' let-go queued here ([`LettingGo`]): the first pack's windows listed, or its windows let
/// go while the next, at the longest a window of the slice took, still ends within the shard's step quantum, at least
/// one; counted [`LET_GO_SLICES`], and [`LET_GO_PAST_QUANTUM`] where it ran past. Whether more is queued.
pub(crate) fn let_go_turn(state: &mut ShardState) -> bool {
  let quantum_ns = state.config.step_quantum_ns();
  let started_ns = slates_rt::futures::now_ns();
  #[cfg(test)]
  LET_GO_TRACE.with(|trace| {
    trace.borrow_mut().push(SliceTrace {
      quantum_ns,
      budget: 0,
      windows: Vec::new(),
      freed: Vec::new(),
      past: false,
    });
  });
  let Some(more) = let_go_slice(state, (started_ns, quantum_ns)) else {
    #[cfg(test)]
    LET_GO_TRACE.with(|trace| trace.borrow_mut().pop());
    return false;
  };
  state.count(LET_GO_SLICES, 1);
  let past = slates_rt::futures::now_ns().saturating_sub(started_ns) > quantum_ns;
  if past {
    state.count(LET_GO_PAST_QUANTUM, 1);
  }
  #[cfg(test)]
  LET_GO_TRACE.with(|trace| {
    if let Some(slice) = trace.borrow_mut().last_mut() {
      slice.past = past;
    }
  });
  more
}

/// What a slice of the let-go measured and judged by its own clock ([`let_go_turn`]): the tests' record, so a slice is
/// judged by the shard's own measures, never a test's wall time around it.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct SliceTrace {
  /// The step quantum the slice read.
  pub(crate) quantum_ns: u64,
  /// The bytes it may free (`DaemonConfig::copy_slice_bytes`), past which it ends as it ends at its quantum.
  pub(crate) budget: u64,
  /// Each window it let go: when it began and ended, from the slice's start.
  pub(crate) windows: Vec<(u64, u64)>,
  /// The bytes it had freed once each window was let go, in the same order.
  pub(crate) freed: Vec<u64>,
  /// Whether it judged itself past the quantum (counted [`LET_GO_PAST_QUANTUM`]).
  pub(crate) past: bool,
}

#[cfg(test)]
thread_local! {
  /// Every slice of the let-go this thread ran ([`SliceTrace`]).
  pub(crate) static LET_GO_TRACE: core::cell::RefCell<Vec<SliceTrace>> =
    const { core::cell::RefCell::new(Vec::new()) };
}

/// [`let_go_turn`]'s slice, begun at `started_ns` within `quantum_ns`: none where nothing is queued, else whether more is.
fn let_go_slice(state: &mut ShardState, (started_ns, quantum_ns): (u64, u64)) -> Option<bool> {
  let mut letting = state.vcs_stores.letting_go.0.pop_front()?;
  let Some((layout, len)) = letting.layout.take() else {
    // The listing is a slice of its own: the pack's windows, read from its root, no window let go.
    let layout = state
      .vcs_stores
      .content()
      .map_or_else(Vec::new, |content| content.object_layout(&letting.pack));
    let len = state.vcs_stores.content().map_or(0, |content| {
      layout.last().map_or(0, |(window, offset)| {
        offset.saturating_add(content.len_of(window).unwrap_or(0))
      })
    });
    letting.layout = Some((layout, len));
    state.vcs_stores.letting_go.0.push_front(letting);
    return Some(true);
  };
  let mut longest_ns = 0;
  // The bytes a slice may free into the frees held for the committed image: a copy slice, what a step moves at the
  // measured memcpy rate in half its quantum (`DaemonConfig::copy_slice_bytes`). A window's let-go costs the same
  // whatever its length, so a quantum alone let one slice free hundreds of MB (main's 57k of 2026-11-27 19:00).
  let budget = state.config.copy_slice_bytes();
  #[cfg(test)]
  LET_GO_TRACE.with(|trace| {
    if let Some(slice) = trace.borrow_mut().last_mut() {
      slice.budget = budget;
    }
  });
  let mut freed = 0u64;
  while let Some((window, offset)) = layout.get(letting.next).copied() {
    let before_ns = slates_rt::futures::now_ns();
    freed = freed.saturating_add(let_go_window(state, &letting, (window, offset, len)));
    letting.next = letting.next.saturating_add(1);
    let now_ns = slates_rt::futures::now_ns();
    longest_ns = longest_ns.max(now_ns.saturating_sub(before_ns));
    #[cfg(test)]
    LET_GO_TRACE.with(|trace| {
      if let Some(slice) = trace.borrow_mut().last_mut() {
        slice.windows.push((
          before_ns.saturating_sub(started_ns),
          now_ns.saturating_sub(started_ns),
        ));
        slice.freed.push(freed);
      }
    });
    // The next window taken only where it ends within the quantum, at the slice's longest so far, and the slice has
    // not freed its bytes.
    if now_ns.saturating_sub(started_ns).saturating_add(longest_ns) > quantum_ns || freed >= budget
    {
      break;
    }
  }
  if letting.next < layout.len() {
    letting.layout = Some((layout, len));
    state.vcs_stores.letting_go.0.push_front(letting);
  } else if letting.release {
    release_names(state, &letting.pack);
  }
  Some(!state.vcs_stores.letting_go.0.is_empty())
}

/// Lets go of `window`, at `offset` in `letting`'s pack of `len` bytes: recorded and let go as its home, then let go as
/// its owner where no home holds it here; counted as [`let_go_landed_pack_among`] counts its windows.
fn let_go_window(
  state: &mut ShardState,
  letting: &LettingGo,
  (window, offset, len): (slates_vcs::ContentId, u64, u64),
) -> u64 {
  // A window owed at its image number is the owed let-go's to let go there ([`owed_at_its_number`]).
  if owed_at_its_number(state, &window) {
    return 0;
  }
  if letting.home {
    let at = homes::LandedAt {
      pack: letting.pack,
      len,
      offset,
    };
    homes::record_landed_here(state, &[(window, at)]);
  }
  if !letting.owner {
    return 0;
  }
  let pin = landed_pin(&window);
  let freed = within_budget(state, 0, |stores| {
    let Some(content) = stores.content_mut() else {
      return Err(slates_vcs::LetGoRefused::NotHeld);
    };
    if !content.mark_landed(&window) {
      return Err(slates_vcs::LetGoRefused::NotHeld);
    }
    content.let_go_landed(&window, pin)
  });
  match freed {
    Ok(bytes) if bytes > 0 => {
      state.count(LANDED_LET_GO_BYTES, bytes);
      bytes
    }
    Err(slates_vcs::LetGoRefused::Pinned { .. }) => {
      state.count(LANDED_PINNED, 1);
      0
    }
    _ => 0,
  }
}

/// A landed pack let go whole in one call with the node's shards `shards`, which rank the pack's home, each window kept where this shard
/// holds it for the region ([`landed_pin`]). The pack's
/// home on the node told first (goal 93 item 2b(b), [`homes::landed_pack_here`]): where it holds the pack for the region,
/// it records where each window lies in the pack and lets its copy go, brought back by the record on a read; on this
/// shard before the let-go, so those windows need no pin, on another by a task of its own, whose answer nothing waits on.
pub(crate) fn let_go_landed_pack_among(
  state: &mut ShardState,
  pack: &slates_vcs::ContentId,
  shards: &[u16],
) {
  let shard = state.shard;
  match homes::home_of(shards, pack) {
    Some(home) if home == shard => {
      homes::landed_pack_here(state, *pack);
    }
    Some(home) => {
      let pack = *pack;
      let budget_ns = crate::fleet::live_budget().max_deadline_ns();
      let told = slates_rt::futures::spawn(async move {
        let _ = crate::xshard::call_in_shard_time(
          shard,
          home,
          move |state| homes::landed_pack_here(state, pack),
          budget_ns,
        )
        .await;
      })
      .and_then(slates_rt::futures::detach);
      if told.is_err() {
        state.count(LANDED_HOME_UNTOLD, 1);
      }
    }
    None => {}
  }
  let (freed, pinned) = within_budget(state, 0, |stores| {
    stores.content_mut().map_or((0, 0), |content| {
      content.let_go_object_landed(pack, &landed_pin)
    })
  });
  if freed > 0 {
    state.count(LANDED_LET_GO_BYTES, freed);
  }
  if pinned > 0 {
    state.count(LANDED_PINNED, pinned);
  }
}

/// The holder of `window` on this shard that pins it once landed: a home, which reads by identity alone what it holds
/// for the region and cannot bring a window back without a record (`homes::read_here`, the region's serve and the
/// healer; main 01a20182's rulings of 2026-11-22 07:00 (ii) and 21:15), where this shard holds the window for the region,
/// itself or as a window of an object the region holds here. Read from the region holds, which the shard image carries,
/// so it holds across a restart. None for a window whose home recorded what brings it back, and for any other window:
/// where an identity ranks pins nothing, since nothing is homed by that rank but what the region holds.
pub(crate) fn landed_pin(window: &slates_vcs::ContentId) -> Option<&'static str> {
  // A live reader brought it back or pinned it and reads it still (A-760 (b) 4d, A-864): kept until every
  // concurrent reader drops its pin. Asked before a home's landed note: until 2026-11-24 the note was asked first,
  // so a read-pinned window with a note was let go mid-read.
  if named_objects::read_pinned(window) {
    return Some("reader");
  }
  // A window whose home recorded what brings it back (its place in a landed pack, or its Mercurial file revision) is
  // brought back by that record (goal 93 item 2b(b)).
  if homes::landed(window).is_some() {
    return None;
  }
  // Held for the region here, itself or as a window of an object the region holds (a region hold names its object).
  (homes::region_holds_here(window) > 0 || homes::region_holds_window(window)).then_some("homes")
}

/// Format: the status counter of the bytes of landed pushes' packs let go from the shard's content store (goal 93 item
/// 2b), each brought back by a read that meets it.
pub(crate) const LANDED_LET_GO_BYTES: &str = "vcs_store.landed.let_go_bytes";
/// Format: the status counter of landed packs whose home on another shard no task could be spawned to tell (goal 93
/// item 2b(b)): its copy stays held.
pub(crate) const LANDED_HOME_UNTOLD: &str = "vcs_store.landed.home_untold";
/// Format: the status counter of landed packs' windows kept because a home holds them here ([`landed_pin`]).
pub(crate) const LANDED_PINNED: &str = "vcs_store.landed.pinned";

/// A-614's commit of `push` with `moves`, each green's version kept with its key, charged first ([`versions_cost`]).
/// Refused, the charge is given back and nothing of the store changed. The sets a version's admission walked are its
/// value in the store, which serves them; a version admitted with no walk has its sets derived when first read
/// (A-614 amended, `git_derive`). No second copy is kept: the copy under (type, version) that A-647 part 2 kept was read
/// by nothing (A-916).
fn commit_moves(
  content: &mut ContentStore,
  store: &mut GitStore,
  push: &mut Push,
  (moves, keyed): (&[Move], &[RecordedMove]),
) -> Result<(), GitRefused> {
  commit_moves_returning_versions(content, store, push, (moves, keyed)).map(|_| ())
}

/// [`commit_moves`] returning the exact version index committed for each move in `moves`,
/// used by [`commit`] to populate `SealedPush::committed_slots` strictly after commit succeeds.
fn commit_moves_returning_versions(
  content: &mut ContentStore,
  store: &mut GitStore,
  push: &mut Push,
  (moves, keyed): (&[Move], &[RecordedMove]),
) -> Result<Vec<u64>, GitRefused> {
  let cost = versions_cost(&store.versions, keyed);
  content.charge(cost).map_err(content_refused)?;
  let versions = match store.repository.commit(content, push, moves) {
    Ok(versions) => versions,
    Err(refused) => {
      content.discharge(cost).map_err(content_refused)?;
      return Err(GitRefused::Store(refused));
    }
  };
  store.charged = store.charged.saturating_add(cost);
  store.store_rev = store.store_rev.saturating_add(1);
  for (key, version, _) in keyed {
    store.versions.entry(*key).or_default().push(*version);
  }
  Ok(versions)
}

/// Derived: the bytes a kept version takes in its green's list, one word.
const VERSION_BYTES: usize = size_of::<u64>();

/// Derived: the bytes a green's first kept version adds besides its word: its key's word and its list's header.
const KEY_BYTES: usize = size_of::<u64>() + size_of::<Vec<u64>>();

/// What keeping `keyed`'s versions adds to a store's `versions`, by the types it holds, as A-614's store charges its
/// chains by their entries: a version's word each, and a key's word and a list's header for a green it holds no version
/// of yet (`GitStore::charged`).
fn versions_cost(versions: &BTreeMap<u64, Vec<u64>>, keyed: &[RecordedMove]) -> u64 {
  let mut cost = 0usize;
  for (at, (key, ..)) in keyed.iter().enumerate() {
    cost = cost.saturating_add(VERSION_BYTES);
    let earlier = keyed
      .get(..at)
      .unwrap_or_default()
      .iter()
      .any(|(other, ..)| other == key);
    if !versions.contains_key(key) && !earlier {
      cost = cost.saturating_add(KEY_BYTES);
    }
  }
  u64::try_from(cost).unwrap_or(u64::MAX)
}

/// The wire's refusal for a store that refused a commit: the shard's budget, by the room it had (a record's room the
/// allocator refused, by what the shard could admit now, as `staging` answers one); anything else is a store not
/// available, which [`COMMIT_REFUSED`] counts, since a store kept beside its greens has no other reason to refuse a
/// commit their verdicts passed.
pub(crate) fn refusal_of(state: &mut ShardState, refused: &GitRefused) -> Refusal {
  let budget = match refused {
    GitRefused::Store(StoreRefused::Content(ContentRefused::OverBudget { room, .. }))
    | GitRefused::Object(PushRefused::Content(ContentRefused::OverBudget { room, .. })) => {
      Some(*room)
    }
    GitRefused::Allocation => Some(state.store.admittable()),
    _ => None,
  };
  match budget {
    Some(available) => Refusal::BudgetExceeded { available },
    None => {
      state.count(COMMIT_REFUSED, 1);
      Refusal::ContentUnavailable
    }
  }
}

/// Replays one record into `store` (module docs): every object checked against the content identity the record names
/// before it is admitted, then the live path's own steps in its order; the objects the admission would record must be
/// the record's. A refused replay gives back what it held. The derived values not kept, as [`commit_moves`] answers
/// them.
fn replay_git(
  content: &mut ContentStore,
  store: &mut GitStore,
  bytes: &[u8],
) -> Result<(), ReplayRefused> {
  // An owed commit's record (A-664's live whole builds, part 2), which no server since main 01a20182's ruling of
  // 2026-11-24 01:36 writes: a git green's version commits with its made commit or not at all, so a log holding one has
  // a version whose commit nothing will make. Refused typed, naming the green's key and the version ([`owed`]).
  if owed::is_owed(bytes) {
    let owed = owed::Owed::decode(bytes).map_err(ReplayRefused::Owed)?;
    return Err(ReplayRefused::OwedCommit {
      key: owed.key,
      version: owed.version,
    });
  }
  let format = store.repository.format();
  let record = Record::decode(bytes, format).map_err(ReplayRefused::Record)?;
  let mut push = Push::new(format);
  let replayed = replay_push(content, store, &mut push, &record);
  // A committed push holds nothing, so this gives back only what a refused replay held.
  let given = push.abandon(content);
  replayed?;
  given.map_err(|refused| ReplayRefused::Git(GitRefused::Object(PushRefused::Content(refused))))?;
  Ok(())
}

/// [`replay_git`]'s steps over `push`: the record's deepest chain carried (every record of a push carries it, the ones
/// holding no object too, `Push::carried`), the objects, the objects the admission would record compared with the
/// record's, the seal and the moves, the commit.
fn replay_push(
  content: &mut ContentStore,
  store: &mut GitStore,
  push: &mut Push,
  record: &Record,
) -> Result<(), ReplayRefused> {
  push.carried(record.deepest);
  // A version-4 record's names and pack (A-724 piece 8c; A-722's record v4): read by their identity before anything is
  // admitted, and held for the record when nothing holds them (a3: a window restored from the shard image is held for
  // no one until a record holds it again; one fetched from its region homes is held by its fetch).
  if let Some((identity, count)) = record.named {
    record_names::names_from_content(content, &identity, count).map_err(ReplayRefused::Names)?;
  }
  for identity in [record.named, record.packed]
    .into_iter()
    .flatten()
    .map(|(identity, _)| identity)
  {
    // The region's own hold (this shard its home, restored with the image) is not the record's: the record's hold is
    // taken again unless a fetch for this replay put the content, whose hold is the record's (a hold lost at every
    // restart of a home before, found by `daemon::tests::t_a727_repository_windows_survive_a_warm_restart_in_the_shard_image`).
    if content.holders(&identity) <= homes::region_holds_here(&identity) {
      content
        .hold(&identity)
        .map_err(|refused| ReplayRefused::Git(GitRefused::Object(PushRefused::Content(refused))))?;
    }
  }
  let mut remade = RecordWriter::default();
  replay_objects(content, store, (&mut *push, &mut remade), record)?;
  if !recorded_alike(content, store, &remade, record) {
    return Err(ReplayRefused::Diverged);
  }
  let moves = seal_moves_for_replay(content, store, push, &record.moves)
    .and_then(|moves| based_moves(content, store, push, (moves, &record.bases)))
    .map_err(ReplayRefused::Git)?;
  commit_moves(content, store, push, (&moves, &record.moves)).map_err(ReplayRefused::Git)
}

/// Whether the objects the replay's admission would record now, by the predicate the live append wrote its record by
/// ([`SealedPush::names_now`]), are the names the record's content holds, by type, content identity and length, as sets
/// ([`names_alike`]); none where it names none. This compares the record written again without copying its bytes: a
/// recomputation that differs is refused (§4.16).
fn recorded_alike(
  content: &ContentStore,
  store: &GitStore,
  remade: &RecordWriter,
  record: &Record,
) -> bool {
  if let Some((identity, count)) = record.named {
    return record_names::names_from_content(content, &identity, count)
      .is_ok_and(|names| names_alike(content, store, remade, &names));
  }
  // A record that names none: the replay must admit nothing the repository lacks either.
  names_alike(content, store, remade, &[])
}

/// Whether the objects the replay's admission would record now are `names`, a pack record's ([`recorded_alike`]), as
/// sets: the live push admitted its pack's objects as they resolved (those read whole or from a base already read in
/// pack order as the client's bytes arrived, a thin pack's waiting deltas once the pack was whole, in the turns that
/// resolved them), and a replay resolves them in turns of its own, so the same objects can come in another order (A-722:
/// a thin pack whose waiting delta came first was refused as diverged, and its repository's store with it). A push
/// holds an object once, so each name is once on each side. The two lists are kept to sort them: one name an object.
fn names_alike(
  content: &ContentStore,
  store: &GitStore,
  remade: &RecordWriter,
  names: &[(slates_git::object_name::Kind, slates_vcs::ContentId, u64)],
) -> bool {
  let mut made: Vec<(u8, slates_vcs::ContentId, u64)> = remade
    .lacked(lacks(content, store))
    .map(|noted| (noted.kind.pack_number(), noted.identity, noted.len))
    .collect();
  if made.len() != names.len() {
    return false;
  }
  let mut named: Vec<(u8, slates_vcs::ContentId, u64)> = names
    .iter()
    .map(|(kind, identity, len)| (kind.pack_number(), *identity, *len))
    .collect();
  made.sort_unstable();
  named.sort_unstable();
  made == named
}

/// Admits a record's objects, each checked against its identity first, at the record's deepest chain.
fn replay_objects(
  content: &mut ContentStore,
  store: &GitStore,
  (push, remade): (&mut Push, &mut RecordWriter),
  record: &Record,
) -> Result<(), ReplayRefused> {
  if let Some((identity, len)) = record.packed {
    // A version-4 record's pack is read from the store by its identity (A-722's record v4).
    let pack = content
      .object_bytes(&identity, len)
      .ok_or(ReplayRefused::Pack(
        slates_git::unpack::Refusal::Truncated { at: 0 },
      ))?;
    return replay_pack(content, store, (push, remade), &pack);
  }
  // A record that names no pack brought no object.
  Ok(())
}

/// Admits a record's objects (A-723, version 5): its pack read through git's own reader, a reference delta's base from the
/// pack or the store, within the room the content store has left; then each object admitted as a live push admits it,
/// at its place in its chain. The names the record holds are compared after ([`recorded_alike`]), so a pack that makes
/// other objects than the live push recorded is refused.
fn replay_pack(
  content: &mut ContentStore,
  store: &GitStore,
  (push, remade): (&mut Push, &mut RecordWriter),
  pack: &[u8],
) -> Result<(), ReplayRefused> {
  let unpacked = {
    let room = content.room();
    let bases = StoreBases(slates_git::store::views::IndexedObjects::new(
      &store.repository,
      content,
      room,
    ));
    let mut admission = slates_git::Admission::new(room);
    let mut reader = slates_git::unpack::Reader::new(store.repository.format(), &NO_INDEX);
    reader
      .read(pack, &mut admission)
      .map_err(ReplayRefused::Pack)?;
    reader
      .finish_with(&bases, &mut admission)
      .map_err(ReplayRefused::Pack)?
  };
  // Each object is held where it lies in the record's pack, as the live push held it (A-722's record v4: rows by pack
  // place), so the store made again from the log is the live one; its windows a landed push let go brought back.
  push.bringing_back();
  push.note_external_ref_deltas(unpacked.has_external_ref_deltas);
  push
    .extend_pack(content, pack)
    .map_err(|refused| ReplayRefused::Git(content_refused(refused)))?;
  for object in &unpacked.objects {
    let incoming = Incoming {
      kind: object.kind,
      claimed: Some(object.id),
      content: &object.content,
      depth: object.chain.as_ref().map_or(0, |chain| chain.depth),
    };
    admit_object(
      content,
      store,
      (&mut *push, &mut *remade),
      (incoming, Some(object.offset), Named::ByReader),
    )
    .map_err(ReplayRefused::Git)?;
  }
  if store.repository.can_be_whole_repo_reachable() && push.has_placed() {
    let reachability = push.reachability_from_objects(&unpacked.objects, content.room());
    push.set_reachability(reachability);
  }
  Ok(())
}

/// Replays repository `id`'s record at `index` into its store, with the room the record's bytes take lent for the step;
/// none when it has no record there.
fn replay_record(
  state: &mut ShardState,
  id: RepositoryId,
  index: usize,
) -> Option<Result<(), ReplayRefused>> {
  if matches!(
    state.vcs_stores.entries.get(&id),
    Some(RepositoryStore::Subversion(_))
  ) {
    loop {
      let replayed =
        svn_fetched_record(state, id, index)?.and_then(|bytes| replay_bytes(state, id, &bytes));
      if replayed.is_err() || !svn_more(state, id, index) {
        return Some(replayed);
      }
    }
  }
  let ShardState {
    db,
    store,
    vcs_stores,
    vcs_replica_records,
    ..
  } = &mut *state;
  let bytes = object_record(db, vcs_replica_records, id, index)?;
  let brought = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  lend(store, vcs_stores, brought);
  let room = vcs_stores.svn_unlent(id).map(|svn| {
    let entries = svn
      .records
      .as_ref()
      .map_or(0, |records| records.index().entries());
    svn_room(store, svn.charged, entries)
  });
  let replayed = {
    let lent = Lent::new(&mut *store, vcs_stores);
    replay_into(lent.stores, id, bytes, room)
  };
  let mut whole = settle_in(store, vcs_stores);
  if let Some(svn) = vcs_stores.svn_unlent(id) {
    whole &= settle_records(store, svn);
  }
  if !whole {
    state.count(CHARGE_SHORT, 1);
  }
  Some(replayed)
}

/// Replays `bytes`, a record read back from the node's store, into repository `id`'s store, as [`replay_record`]
/// replays one the register holds.
fn replay_bytes(
  state: &mut ShardState,
  id: RepositoryId,
  bytes: &[u8],
) -> Result<(), ReplayRefused> {
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  let brought = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  lend(store, vcs_stores, brought);
  let room = vcs_stores.svn_unlent(id).map(|svn| {
    let entries = svn
      .records
      .as_ref()
      .map_or(0, |records| records.index().entries());
    svn_room(store, svn.charged, entries)
  });
  let replayed = {
    let lent = Lent::new(&mut *store, vcs_stores);
    replay_into(lent.stores, id, bytes, room)
  };
  let mut whole = settle_in(store, vcs_stores);
  if let Some(svn) = vcs_stores.svn_unlent(id) {
    whole &= settle_records(store, svn);
  }
  if !whole {
    state.count(CHARGE_SHORT, 1);
  }
  replayed
}

/// Repository `id`'s Subversion record at register `index`, as read back from the node's store before its replay
/// (C2, [`fetch_svn`]): none past the register's last; refused `SvnReference` where the register's record is not the
/// reference to changeset `index`, and `Unlanded` where it was not read back.
fn svn_fetched_record(
  state: &mut ShardState,
  id: RepositoryId,
  index: usize,
) -> Option<Result<Vec<u8>, ReplayRefused>> {
  let named = object_record(&state.db, &state.vcs_replica_records, id, index)?;
  let sequence = crate::repository::svn_commit::landing::sequence_of(named);
  if sequence != u64::try_from(index).ok() {
    return Some(Err(ReplayRefused::SvnReference));
  }
  let fetched = state.vcs_stores.svn_fetched.get_mut(&id);
  let next = match fetched {
    Some((at, queue)) if *at == index => queue.pop_front(),
    _ => None,
  };
  if !svn_more(state, id, index) {
    state.vcs_stores.svn_fetched.remove(&id);
  }
  Some(next.ok_or(ReplayRefused::Unlanded))
}

/// Whether repository `id`'s changeset for register `index` holds a record read back and not yet replayed (an import's
/// batch, C2 stage C): its replay goes on before the next register record's.
fn svn_more(state: &ShardState, id: RepositoryId, index: usize) -> bool {
  state
    .vcs_stores
    .svn_fetched
    .get(&id)
    .is_some_and(|(at, queue)| *at == index && !queue.is_empty())
}

/// What repository `id`'s rebuild or recovery must read back from the node's store before its record at register
/// `index` replays (C2): the store, where the daemon holds one, and the changeset's sequence; none for another tool's
/// repository, a revision's replay under way, a record read back already, or past the register's last.
fn svn_to_fetch(
  state: &ShardState,
  id: RepositoryId,
  index: usize,
) -> Option<(Option<slates_store::owner::StoreHandle>, u64)> {
  if !matches!(
    state.vcs_stores.entries.get(&id),
    Some(RepositoryStore::Subversion(_))
  ) || state.vcs_stores.svn_replays.contains_key(&id)
    || state
      .vcs_stores
      .svn_fetched
      .get(&id)
      .is_some_and(|(at, _)| *at == index)
  {
    return None;
  }
  let named = object_record(&state.db, &state.vcs_replica_records, id, index)?;
  let sequence = crate::repository::svn_commit::landing::sequence_of(named)?;
  Some((state.vcs_disk.clone(), sequence))
}

/// Reads repository `id`'s changeset `sequence`'s records back from the node's store `disk` for its record at register
/// `index` (C2): every `Record` section in order (an import's batch lands its revisions' together, C2 stage C), the
/// creation's changeset its last alone (the store's own creation record comes first); nothing kept where they could not
/// be read, and the replay then refuses it `Unlanded`, counted.
async fn fetch_svn(
  id: RepositoryId,
  index: usize,
  (disk, sequence): (Option<slates_store::owner::StoreHandle>, u64),
) -> Option<(usize, std::collections::VecDeque<Vec<u8>>)> {
  let disk = disk?;
  let read = if sequence == 0 {
    crate::repository::svn_commit::landing::changeset_record(&disk, id, sequence)
      .await
      .map(|record| vec![record])
  } else {
    crate::repository::svn_commit::landing::changeset_records(&disk, id, sequence).await
  };
  match read {
    Ok(records) => Some((index, records.into())),
    Err(why) => {
      match crate::state::with_state(|state| state.partition) {
        Some(partition) => slates_machine::log_line!(
          "slates-server: partition {partition}: a Subversion changeset was not read back from the store: repository={:032x} sequence={sequence} why={why:?}",
          u128::from_be_bytes(id.bytes)
        ),
        None => slates_machine::log_line!(
          "slates-server: a Subversion changeset was not read back from the store: repository={:032x} sequence={sequence} why={why:?}",
          u128::from_be_bytes(id.bytes)
        ),
      }
      None
    }
  }
}

/// A paced turn (A-783, the one primitive every paced path uses: a fetch's answer, A-745 rule 2; a git version's
/// encoding, A-718): its steps run while the
/// turn's quantum has room for the next one's estimated cost, and at the quantum's end it asks once whether anyone else
/// waits on the shard: if someone does it yields there; if no one does it takes another quantum, up to the shard's
/// ceiling (the watchdog's look). The quantum is a few microseconds (2.2 us on an M4 Max), and a stream's step is one
/// index entry or one chunk, so a turn that yielded at its first quantum took one step: hg-src's stream was about
/// 460,000 turns of 64 bytes or a chunk each, each with its view made and its bytes written (r23 on bbcf0f72f: 15.8 s
/// against stock's 0.44-0.50 s, the serving shard idle two thirds of it). A step's unit is one answer step; its cost
/// is measured across the exchange's turns (`costs`).
pub(crate) fn paced_turn(quantum_ns: u64, began: u64) -> slates_pace::Step {
  let env = slates_pace::Env {
    clock: slates_rt::futures::now_ns,
    waiting: slates_rt::futures::others_waiting,
    quantum_ns,
    ceiling_ns: slates_rt::futures::step_ceiling_ns().unwrap_or(quantum_ns),
    target_ppm: crate::git_push::target_ppm(slates_rt::futures::scheduler_overrun_ns(), quantum_ns),
  };
  slates_pace::Step::begin(env, began)
}

/// The unit kinds a paced turn measures ([`paced_turn`]): one, the turn's step.
pub(crate) type TurnCosts = slates_pace::Costs<1>;

/// The one unit kind of a paced turn: its step (an answer's step, an encoding's advance).
pub(crate) const ANSWER_STEP: usize = 0;

/// Counter: the units a Mercurial record's sliced replay ran (A-732 part 5), each under one lend of the stores and one
/// settle of the charge, as many of the record's steps as its time allowed. Format: a counter name in the status report.
pub(crate) const HG_REPLAY_TURNS: &str = "vcs_store.hg_replay_turns";

/// Replays repository `id`'s Mercurial record at `index` a unit at a time, a unit of `slices` each (A-732; the
/// record's `Replay`): its bytes read from the register afresh at each unit, the room its bytes take lent once and the
/// shard's charge settled after each unit. A unit takes the record's steps until a slice's budget is spent (part 5:
/// found by use, a restart of hg's history ran 259,321 units of one revision each, each lending the stores and settling
/// the charge); none when it has no record there.
async fn replay_hg_sliced(
  state: &mut ShardState,
  id: RepositoryId,
  index: usize,
  slices: &mut crate::recovery_slices::RecoverySlices,
) -> Option<Result<(), ReplayRefused>> {
  let begun = hg_record_step(state, id, index, None, slices.budget_ns())?;
  let mut replay = match begun {
    Ok(HgStep::Begun(replay) | HgStep::Asked(replay)) => replay,
    Ok(HgStep::Stepped(..)) => return Some(Ok(())),
    Err(refused) => return Some(Err(refused)),
  };
  loop {
    match hg_record_step(state, id, index, Some(replay), slices.budget_ns())? {
      Ok(HgStep::Stepped(Some(more))) => {
        replay = more;
        slices.unit_done("a Mercurial record's revision").await;
      }
      Ok(HgStep::Asked(mut more)) => {
        let Some(disk) = state.vcs_disk.clone() else {
          let _ = with_released(state, more);
          return Some(Err(ReplayRefused::Unlanded));
        };
        let step = hg_view::text_bytes_a_step(state);
        let Some(asked) = replay_answered(&disk, id, (&mut more, step)).await else {
          let _ = with_released(state, more);
          return Some(Err(ReplayRefused::Unlanded));
        };
        count_asked(state, asked);
        replay = more;
      }
      Ok(HgStep::Stepped(None) | HgStep::Begun(_)) => return Some(Ok(())),
      Err(refused) => return Some(Err(refused)),
    }
  }
}

/// One step of a Mercurial record's sliced replay: begun, or advanced (the replay back while more follow, none once it
/// finished and the fork took the index's place); a refusal gives the fork back.
enum HgStep {
  /// The replay begun.
  Begun(slates_hg::import::record::Replay),
  /// A unit replayed: the replay while more follow.
  Stepped(Option<slates_hg::import::record::Replay>),
  /// The replay asks the node's changeset store for texts let go once landed (goal 93, C1 (1)): answered between units
  /// ([`replay_answered`]), then stepped again.
  Asked(slates_hg::import::record::Replay),
}

/// Counter: the changesets' and manifests' texts a Mercurial replay asked of the node's changeset store, let go once
/// landed (goal 93, C1 (1); main's ruling of 2026-11-24 03:17): what a recovery read back, the number main's restart round
/// reads. Format: a counter name in the status report.
pub(crate) const HG_REPLAY_TEXTS_ASKED: &str = "vcs_store.hg_replay_texts_asked";

/// Counter: the changesets' texts and the manifests' and file revisions' rows a Mercurial replay asked of the node's
/// changeset store for identities its content store never knew (A-636 part 2c-2; main 01a20182's ruling of 2026-11-24
/// 12:25: a takeover's successor makes the store again over a content store that never held them), apart from those let
/// go once landed ([`HG_REPLAY_TEXTS_ASKED`]). Format: a counter name in the status report.
pub(crate) const HG_REPLAY_UNKNOWN_ASKED: &str = "vcs_store.hg_replay_unknown_asked";

/// Counts what [`replay_answered`] answered: `(asked, unknown)`, the texts asked and those of them for identities the
/// store never knew.
fn count_asked(state: &mut ShardState, (asked, unknown, asks): (u64, u64, hg_view::TextAsks)) {
  state.count(HG_REPLAY_TEXTS_ASKED, asked.saturating_sub(unknown));
  state.count(HG_REPLAY_UNKNOWN_ASKED, unknown);
  state.count(hg_view::TEXT_REQUESTS, asks.requests);
  state.count_max(hg_view::TEXT_COPIED_MOST_BYTES, asks.most_copied);
}

/// Answers `replay`'s ask of the node's changeset store (`Replay::store_wants`) over `disk`, the owner copying at most
/// `step` bytes a request (the replaying shard's `hg_view::text_bytes_a_step`): the texts it asked, counted by its first
/// want (their rows), those of them for identities the content store never knew, and what it asked of the owner; none
/// where the store did not answer.
async fn replay_answered(
  disk: &slates_store::owner::StoreHandle,
  id: RepositoryId,
  (replay, step): (&mut slates_hg::import::record::Replay, u64),
) -> Option<(u64, u64, hg_view::TextAsks)> {
  let repository = u128::from_be_bytes(id.bytes);
  let unknown = replay.asked_unknown();
  let wants = replay.store_wants()?;
  let asked = match wants.wants() {
    Some(slates_hg::render::Want::Rows { logs }) => logs.iter().fold(0_u64, |asked, (_, nodes)| {
      asked.saturating_add(u64::try_from(nodes.len()).unwrap_or(u64::MAX))
    }),
    _ => 0,
  };
  let asks = hg_view::answer_wants_over(disk, repository, wants, step).await?;
  Some((asked, unknown, asks))
}

/// [`replay_hg_sliced`]'s one unit over the shard's state (its type's docs): the record's steps taken under one lend
/// until `ns` of the shard's clock pass or the record ends, the first always; none when the register holds no record
/// at `index`. Each unit counted ([`HG_REPLAY_TURNS`]).
fn hg_record_step(
  state: &mut ShardState,
  id: RepositoryId,
  index: usize,
  replay: Option<slates_hg::import::record::Replay>,
  ns: u64,
) -> Option<Result<HgStep, ReplayRefused>> {
  let deadline_ns = slates_rt::futures::now_ns().saturating_add(ns);
  let ShardState {
    db,
    store,
    vcs_stores,
    vcs_replica_records,
    ..
  } = &mut *state;
  let bytes = object_record(db, vcs_replica_records, id, index)?;
  let lent = if replay.is_none() {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
  } else {
    0
  };
  lend(store, vcs_stores, lent);
  let stepped = {
    let lent = Lent::new(&mut *store, vcs_stores);
    hg_step_in(
      lent.stores,
      id,
      HgSource::Record(bytes),
      replay,
      deadline_ns,
    )
  };
  let whole = settle_in(store, vcs_stores);
  if !whole {
    state.count(CHARGE_SHORT, 1);
  }
  state.count(HG_REPLAY_TURNS, 1);
  Some(stepped)
}

/// Counter: the times a changeset's replay wanted payload bytes its window did not hold, each answered by reading the
/// store's pieces (A-767 C1, the piece-reading intake); more than the changesets replayed shows the payload was read a
/// piece at a time, never whole. Format: a counter name in the status report.
pub(crate) const HG_REPLAY_WANTS: &str = "vcs_store.hg_replay_wants";
/// Counter: the most payload bytes a changeset's replay window held at once on this shard, raised to each new high
/// (A-767 C1; R2: a replay holds at most its longest delta and a piece, never its payload whole). Format: a counter name.
pub(crate) const HG_REPLAY_WINDOW_MOST: &str = "vcs_store.hg_replay_window_most";

/// What a changeset's replay step came to ([`hg_piece_step`]).
enum PieceStep {
  /// More follows: the replay under way.
  More(slates_hg::import::record::Replay),
  /// The step needs these bytes of the payload: the replay under way, the window to be filled
  /// ([`fill_window`]).
  Wanted(slates_hg::import::record::Replay, core::ops::Range<u64>),
  /// The step needs a file delta's base from the node's changeset store (A-767 C1): the replay under way, its wants to
  /// be answered ([`crate::vcs_store::hg_view::answer_wants_over`]).
  Store(slates_hg::import::record::Replay),
  /// The changeset is replayed into the store.
  Done,
}

/// [`hg_record_step`] for a changeset on the changeset log (A-767 C4, C1): its `record`, and its payload as far as
/// `window` holds it, framed and taken through the live push's intake under one lend until `ns` of the shard's clock
/// pass, the payload's length (`len`) lent at its first step.
fn hg_piece_step(
  state: &mut ShardState,
  id: RepositoryId,
  (record, window, len): (&[u8], &slates_hg::framing::Window, u64),
  replay: Option<slates_hg::import::record::Replay>,
  ns: u64,
) -> Result<PieceStep, ReplayRefused> {
  let deadline_ns = slates_rt::futures::now_ns().saturating_add(ns);
  let lent = if replay.is_none() { len } else { 0 };
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  lend(store, vcs_stores, lent);
  let stepped = {
    let lent = Lent::new(&mut *store, vcs_stores);
    hg_piece_in(lent.stores, id, (record, window), replay, deadline_ns)
  };
  if !settle_in(store, vcs_stores) {
    state.count(CHARGE_SHORT, 1);
  }
  state.count(HG_REPLAY_TURNS, 1);
  stepped
}

/// [`hg_piece_step`] over the stores.
fn hg_piece_in(
  stores: &mut VcsStores,
  id: RepositoryId,
  (record, window): (&[u8], &slates_hg::framing::Window),
  replay: Option<slates_hg::import::record::Replay>,
  deadline_ns: u64,
) -> Result<PieceStep, ReplayRefused> {
  use slates_hg::import::record::{Progress, Replay};
  let unheld = ReplayRefused::Git(GitRefused::NoStore);
  let content = stores.content.as_mut().ok_or(unheld.clone())?;
  let Some(RepositoryStore::Mercurial(store)) = stores.entries.get_mut(&id) else {
    return Err(unheld);
  };
  let mut replay = match replay {
    Some(replay) => replay,
    None => Replay::begin_sectioned(record).map_err(ReplayRefused::Mercurial)?,
  };
  loop {
    match replay.step_sectioned(window, &mut store.index, content) {
      Ok(Progress::More) if slates_rt::futures::now_ns() < deadline_ns => {}
      Ok(Progress::More) => return Ok(PieceStep::More(replay)),
      Ok(Progress::Wanted(range)) => return Ok(PieceStep::Wanted(replay, range)),
      Ok(Progress::Store) => return Ok(PieceStep::Store(replay)),
      Ok(Progress::Done) => {
        let brought_back = replay.take_brought_back();
        let replayed = replay
          .finish(&mut store.index, content)
          .map_err(ReplayRefused::Mercurial)?;
        store.brought_back.extend(brought_back);
        return replayed_hg(store, &replayed).map(|_| PieceStep::Done);
      }
      Err(refused) => {
        if replay.abandon(content).is_err() {
          return Err(ReplayRefused::Released);
        }
        return Err(ReplayRefused::Mercurial(refused));
      }
    }
  }
}

/// Puts `wanted` of changeset `reference`'s payload into `window`, read from the node's changeset log a piece at a time
/// (`StoreHandle::piece`, by the payload's identity and length), the bytes before it let go: each fill charged to `room`
/// as it is put in, so the window holds at most its step's bytes and a piece. None where the store cannot give them.
async fn fill_window(
  disk: &slates_store::owner::StoreHandle,
  reference: &slates_hg::import::record::Reference,
  window: &mut slates_hg::framing::Window,
  (wanted, room): (core::ops::Range<u64>, u64),
) -> Option<()> {
  window.keep_from(wanted.start);
  let mut admission = slates_hg::Admission::new(room);
  while window.end() < wanted.end {
    let piece = disk
      .piece(reference.payload, reference.len, window.end())
      .await
      .ok()??;
    if piece.is_empty() {
      return None;
    }
    window.put(&piece, &mut admission).ok()?;
  }
  Some(())
}

/// A filled window counted: one want more, and the window's bytes the shard's new high where they pass it.
fn count_fill(state: &mut ShardState, window: &slates_hg::framing::Window) {
  state.count(HG_REPLAY_WANTS, 1);
  let most = state
    .refusals
    .get(HG_REPLAY_WINDOW_MOST)
    .copied()
    .unwrap_or(0);
  if window.held() > most {
    state.count(HG_REPLAY_WINDOW_MOST, window.held().saturating_sub(most));
  }
}

/// What a git record version 5 names on the node's changeset store (A-767 C5), read before its replay: the changeset,
/// its names' and pack's identities and sizes, and which of them this node's content store already holds.
#[derive(Clone, Copy, Debug)]
struct ChangesetWanted {
  /// The repository's 128-bit id, as the store keys it.
  repository: u128,
  /// The changeset's sequence.
  sequence: u64,
  /// The names' content: identity and count.
  named: (slates_vcs::ContentId, u64),
  /// The pack's content: identity and length.
  packed: (slates_vcs::ContentId, u64),
  /// Whether the content store holds the names already.
  names_held: bool,
  /// Whether the content store holds the pack already.
  pack_held: bool,
}

/// Repository `id`'s record at `index` where it is version 5 naming a changeset (A-767 C5): always for a recovery
/// (`always`, so the changeset the register names is found on the store whatever the shard image restored), else only
/// where the content store lacks its names or its pack (a rebuild).
fn changeset_wanted(
  state: &ShardState,
  id: RepositoryId,
  index: usize,
  always: bool,
) -> Option<ChangesetWanted> {
  let Some(RepositoryStore::Git(git)) = state.vcs_stores.entries.get(&id) else {
    return None;
  };
  let bytes = object_record(&state.db, &state.vcs_replica_records, id, index)?;
  let record = Record::decode(bytes, git.repository.format()).ok()?;
  if record.sequence == 0 {
    return None;
  }
  let (named, packed) = (record.named?, record.packed?);
  let content = state.vcs_stores.content.as_ref();
  let holds =
    |identity: &slates_vcs::ContentId| content.is_some_and(|content| content.contains(identity));
  let wanted = ChangesetWanted {
    repository: u128::from_be_bytes(id.bytes),
    sequence: record.sequence,
    named,
    packed,
    names_held: holds(&named.0),
    // A pack whose windows a landed push let go (goal 93 item 2b) is not held whole: read again from the node's store,
    // its put bringing them back, so its replay reads every object.
    pack_held: content.is_some_and(|content| content.holds_whole(&packed.0)),
  };
  (always || !wanted.names_held || !wanted.pack_held).then_some(wanted)
}

/// What [`read_changeset`] read: the names' rows where the content store lacks them, and whether the pack is to be read
/// from the node's store a piece at a time as its replay reads it ([`ReplayPack`]).
#[derive(Debug, Default)]
struct ChangesetRead {
  /// The names' rows.
  names: Option<Vec<u8>>,
  /// Whether the content store holds the pack whole: if not, its replay reads it a piece at a time.
  pack_held: bool,
}

/// A git record's pack its replay reads from the node's store a piece at a time (C2 of w-git's close list; main's
/// order of 2026-11-26: read whole, one buffer as long as the pack): the store's pieces it holds (`StorePacks`, within
/// [`replay_pack_bound`]), the pack, and the bytes its replay's last turn wanted, which its recovery's or rebuild's
/// loop fills off the step ([`filled`]) before the next.
#[derive(Debug)]
struct ReplayPack {
  /// The pieces held.
  pieces: store_packs::StorePacks,
  /// The pack: its identity and length.
  pack: (slates_vcs::ContentId, u64),
  /// The range its replay wants next: from an offset, its turn's chunk long.
  wanted: Option<(u64, u64)>,
}

/// Reads an entire [`slates_store::owner::SectionAt`] through
/// [`slates_store::owner::StoreHandle::read_section`] (verifying accumulated CRC-32C for
/// multi-piece sections), logging the repository, sequence, section offset, length, and refusal on
/// error rather than silently collapsing corruption into `None` or `Unlanded`.
async fn read_section_logged(
  disk: &slates_store::owner::StoreHandle,
  (repository, sequence): (u128, u64),
  at: slates_store::owner::SectionAt,
) -> Result<Vec<u8>, slates_store::owner::OwnerError> {
  let (kind, offset, len) = (at.section.kind, at.section.offset, at.section.len);
  disk.read_section(at).await.inspect_err(|error| {
    slates_machine::log_line!(
      "slates-server: failed reading {kind:?} section repository={repository:032x} sequence={sequence} offset={offset} len={len}: {error}"
    );
  })
}

/// Extracts the first `Names` section and the first `Payload` section length from `sections`.
fn take_names_and_payload_len(
  sections: Vec<slates_store::owner::SectionAt>,
) -> Option<(slates_store::owner::SectionAt, u64)> {
  let mut names_at = None;
  let mut payload_len = None;
  for section in sections {
    if section.section.kind == slates_store::log::SectionKind::Names && names_at.is_none() {
      names_at = Some(section);
    } else if section.section.kind == slates_store::log::SectionKind::Payload
      && payload_len.is_none()
    {
      payload_len = Some(section.section.len);
    }
  }
  Some((names_at?, payload_len?))
}

/// Reads `wanted`'s changeset from the node's store (A-767 C5): its row and sections, its `Names` section checked
/// against the record's identity, its `Payload` found under the pack's identity and length (the store keys a payload by
/// the plain BLAKE3 of its bytes, which the record's pack identity is); the names read only where the content store
/// lacks them. The pack is never read whole here: where the content store does not hold it whole, its replay reads it a
/// piece at a time ([`ReplayPack`], C2). Refused `Unlanded` where any of it is missing or differs.
async fn read_changeset(
  disk: &slates_store::owner::StoreHandle,
  wanted: &ChangesetWanted,
) -> Result<ChangesetRead, ReplayRefused> {
  let unlanded = || ReplayRefused::Unlanded;
  let row = disk
    .changesets(wanted.repository, wanted.sequence, 1)
    .await
    .inspect_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed reading changesets repository={:032x} sequence={}: {error}",
        wanted.repository,
        wanted.sequence
      );
    })
    .map_err(|_| unlanded())?
    .into_iter()
    .find(|row| row.sequence == wanted.sequence)
    .ok_or_else(unlanded)?;
  let sections = disk
    .sections(row)
    .await
    .inspect_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed reading changeset sections repository={:032x} sequence={} offset={}: {error}",
        wanted.repository,
        wanted.sequence,
        row.offset
      );
    })
    .map_err(|_| unlanded())?;
  let (names_at, payload_len) = take_names_and_payload_len(sections).ok_or_else(unlanded)?;
  if payload_len != wanted.packed.1 {
    return Err(unlanded());
  }
  let names = read_section_logged(disk, (wanted.repository, wanted.sequence), names_at)
    .await
    .map_err(|_| unlanded())?;
  if slates_vcs::ContentId::of(&names) != wanted.named.0 {
    return Err(unlanded());
  }
  // The store's payload row under the record's identity is the check; the pack itself is read a piece at a time as
  // its replay reads it, where the content store does not hold it whole ([`ReplayPack`]).
  disk
    .piece(wanted.packed.0.0, wanted.packed.1, 0)
    .await
    .inspect_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed reading changeset payload piece repository={:032x} sequence={}: {error}",
        wanted.repository,
        wanted.sequence
      );
    })
    .map_err(|_| unlanded())?
    .ok_or_else(unlanded)?;
  Ok(ChangesetRead {
    names: (!wanted.names_held).then_some(names),
    pack_held: wanted.pack_held,
  })
}

#[cfg(test)]
thread_local! {
  /// The fills of their packs' pieces this shard's rebuilds make before they hold between two pieces, until a test sets
  /// it again (none: never held): a test cancelling a rebuild between two pieces (C2) holds it there to do so.
  pub(crate) static REPLAY_FILLS_BEFORE_HOLD: core::cell::Cell<Option<u32>> = const { core::cell::Cell::new(None) };
}

/// Repository `id`'s replay's wanted range of its pack filled ([`filled`]) by a recovery holding the shard's state:
/// whether the replay goes on. Refused, the replay is given back and its refusal recorded.
async fn filled_here(state: &mut ShardState, id: RepositoryId) -> bool {
  let Some(pack) = state.vcs_stores.replay_packs.remove(&id) else {
    return true;
  };
  let (pack, fill) = filled(pack).await;
  pack_filled(state, id, (pack, fill))
}

/// What a fill of repository `id`'s replay's pack left, taken back by the shard: its pieces' most held counted, and
/// kept for the next turn; refused, the replay given back and its refusal recorded. Whether the replay goes on.
fn pack_filled(
  state: &mut ShardState,
  id: RepositoryId,
  (pack, fill): (ReplayPack, Result<(), ReplayRefused>),
) -> bool {
  state.count_max(
    REPLAY_PACK_HELD_MOST,
    u64::try_from(pack.pieces.held_bytes()).unwrap_or(u64::MAX),
  );
  match fill {
    Ok(()) => {
      state.vcs_stores.replay_packs.insert(id, pack);
      true
    }
    Err(refused) => {
      abandon_git_replay(state, id);
      let _ = replayed(state, id, Err(refused));
      false
    }
  }
}

/// `pack`'s next wanted range read from the node's store into its pieces (`StorePacks::fill`), awaited by its
/// recovery's or rebuild's loop between two steps of its replay, never in one; its pieces' most held counted
/// ([`REPLAY_PACK_HELD_MOST`]). Refused `Unlanded` where the store lacks a piece or the range passes the bound.
async fn filled(mut pack: ReplayPack) -> (ReplayPack, Result<(), ReplayRefused>) {
  let Some((offset, until)) = pack.wanted.take() else {
    return (pack, Ok(()));
  };
  let (identity, len) = pack.pack;
  let fill = pack.pieces.fill(&identity, len, offset, until).await;
  (pack, fill.map_err(|_| ReplayRefused::Unlanded))
}

/// Whether a landed push's pack may be let go once landed (goal 93 item 2b): lifted (main 01a20182's order of
/// 2026-11-26, w-git). Held from 2026-11-23 after r18, when with it on a push of a tag of a let-go tag was declined by
/// its peel's read, a shallow fetch over HTTP refused `Pack(Store(Unreadable))`, and git/git's HTTP mirror clone
/// stalled; lifted once every reader that meets a let-go window stops and has it brought back, each precondition
/// landed alone, red first through the store's own let-go (GAPS, the landed let-go's lift): (a) the tag-of-a-tag peel,
/// (b) the shallow fetch, B1 to B8 of the read sweep (each reader keyed by the let-go's number,
/// `slates_git::away::WaitOnce`, its waits in its owner's own slot), and (d) found unreachable on holders. The let-go
/// still waits while a fetch, an encoding or another intake of the repository is under way ([`landed_let_go_may`]).
/// One switch for every path that lets a landed pack go: a commit's ([`commit`]) and a recovery's or a rebuild's of the
/// pack it read whole ([`put_changeset`]).
pub(crate) const LANDED_LET_GO: bool = true;

/// Puts what [`read_changeset`] read into the shard's content store, each checked against the record's identity and
/// held by its put as one fetched from the region is, and notes the changeset's sequence as landed, so the next push
/// lands at the last one named + 1 (main's ruling of 2026-11-20: a changeset landed past the register's head is
/// dropped, and the next landing takes its sequence). Counted.
fn put_changeset(
  state: &mut ShardState,
  id: RepositoryId,
  wanted: &ChangesetWanted,
  read: ChangesetRead,
) -> Result<(), ReplayRefused> {
  let pack_read = !read.pack_held;
  if let Some(bytes) = read.names
    && put_names_whole(state, &bytes) != Some(wanted.named.0)
  {
    return Err(ReplayRefused::Unlanded);
  }
  if pack_read {
    let disk = state.vcs_disk.clone().ok_or(ReplayRefused::Unlanded)?;
    let bound = replay_pack_bound(&state.config, state.config.step_quantum_ns());
    state.vcs_stores.replay_packs.insert(
      id,
      ReplayPack {
        pieces: store_packs::StorePacks::new(disk, bound),
        pack: wanted.packed,
        wanted: None,
      },
    );
  }
  // The pack its replay reads from the node's store is a landed push's, as its commit lets it go (goal 93 item 2b):
  // owed its let-go again, run once a recovery ends (`recover_repository`), so a warm restart leaves out of RAM what
  // its predecessor let go; a live rebuild's owes it to the repository's idle give-back, as a live commit under a push
  // does. Never while the landed let-go is held ([`LANDED_LET_GO`]): this is the same let-go a commit's is.
  #[cfg(test)]
  let pack_read = pack_read && !KEEP_LANDED.with(core::cell::Cell::get);
  if pack_read && LANDED_LET_GO {
    let aways = state
      .vcs_stores
      .content()
      .map(|content| content.aways_of(&wanted.packed.0))
      .unwrap_or_default();
    state
      .vcs_stores
      .replay_aways
      .entry(id)
      .or_default()
      .extend(aways);
    state
      .vcs_stores
      .landed_owed
      .entry(id)
      .or_default()
      .push(wanted.packed.0);
  }
  state.vcs_stores.landed_changeset(id, wanted.sequence);
  state.count(CHANGESET_READ, 1);
  Ok(())
}

/// Counter: git changesets a recovery or rebuild read from the node's store before replaying the record naming them
/// (A-767 C5). Format: a counter name.
pub(crate) const CHANGESET_READ: &str = "vcs_store.git_changeset_read";

/// Counted most: the most bytes a git push itself held of its own pack at once: its put's window being filled, the pack
/// put in the content store as it arrives (main's order of 2026-11-26, C3; `Push::pack_held`). At most a window. Format: a
/// counter name.
pub(crate) const PUSH_PACK_BUFFER_MOST: &str = "git_push.pack_buffer_most";
/// Counter: the times a git push's reads widened what they keep of the objects read lately (`Push::widen_reading`).
/// Format: a counter name.
pub(crate) const PUSH_READ_CACHE_WIDENED: &str = "git_push.read_cache_widened";
/// Counter: the times a git push's admission refused its read cache the room its chains asked: its reads past the grant
/// rebuilt from their bases, never refused. Format: a counter name.
pub(crate) const PUSH_READ_CACHE_REFUSED: &str = "git_push.read_cache_refused";
/// Counted most: the most bytes a git push's read cache was allowed to keep. Format: a counter name.
pub(crate) const PUSH_READ_CACHE_BUDGET_MOST: &str = "git_push.read_cache_budget_most";
/// Counter: pack entries staged from unpack-captured `(raw_len, crc32, base)` metadata without
/// re-reading pack headers or re-hashing raw entry bytes during sealing. Format: a counter name.
pub(crate) const PUSH_PRECOMPUTED_ENTRY_CRCS: &str = "git_push.precomputed_entry_crcs";
/// Counter: commits of pushes given their generation numbers by a bulk helper beside their seal's turns
/// ([`SealingPush::number_beside`]). Format: a counter name.
pub(crate) const HELPER_GENERATIONS_COMMITS: &str = "vcs.git.push.helper_generations_commits";
/// Counter: the times a push's names, one at least, were written with no look in its repository's index, the repository
/// holding no object as they were ([`NamesRows::skipped`]). Format: a counter name.
pub(crate) const EMPTY_REPO_NAMES_SKIPS: &str = "vcs.git.push.empty_repo_names_skips";
/// Counter: non-atomic batch moves whose A-850 base resolved to an earlier move staged in the same
/// batch (Wave 12-C non-vacuity counter). Format: a counter name.
pub(crate) const INTRA_BATCH_BASES_HIT: &str = "git_push.intra_batch_bases_hit";
/// Counter: non-atomic batch moves whose `StagedBase::Pending(slot)` resolved in O(1) via
/// `SealedPush::committed_slots` across a prior flush without synchronous history re-walk
/// (Wave 12-C R1 non-vacuity counter). Format: a counter name.
pub(crate) const COMMITTED_SLOT_HITS: &str = "git_push.committed_slot_hits";
/// Counter: non-delete moves that required a synchronous `admit_with_staged` call inside
/// `SealedPush::admit` (Wave 12-C R1 diagnostic counter; expected 0 on uncontended pushes).
/// Format: a counter name.
pub(crate) const SYNC_READMITS: &str = "git_push.sync_readmits";

/// Counted most: the most bytes of its record's pack a git replay held at once while reading it from the node's store
/// (C2 of w-git's close list, main's order of 2026-11-26: read whole, one buffer as long as the pack, a working set
/// that grows with the push, §2 item 8). Within [`replay_pack_bound`]. Format: a counter name.
pub(crate) const REPLAY_PACK_HELD_MOST: &str = "vcs_store.git_replay_pack_held_most";

/// The most bytes of its record's pack a git replay reading it from the node's store holds at once (`StorePacks`'
/// bound): the store's pieces that cover one turn's read of the pack, a chunk of `quantum_ns`
/// (`DaemonConfig::archive_slice_bytes_within`, what a replay's turn reads, [`record_turn`]), and one piece more, since
/// a chunk need not begin at a piece's start.
///
/// Derived: (the chunk over a piece, rounded up, and one) pieces of `slates_store::store::PIECE_BYTES`.
pub(crate) fn replay_pack_bound(config: &crate::DaemonConfig, quantum_ns: u64) -> usize {
  let piece = slates_store::store::PIECE_BYTES;
  let chunk = usize::try_from(config.archive_slice_bytes_within(quantum_ns)).unwrap_or(usize::MAX);
  chunk
    .div_ceil(piece.max(1))
    .saturating_add(1)
    .saturating_mul(piece)
}

/// Repository `id`'s record at `index` where it names a changeset on the changeset log (record v7, A-767 C4).
fn hg_reference(
  state: &ShardState,
  id: RepositoryId,
  index: usize,
) -> Option<slates_hg::import::record::Reference> {
  let bytes = object_record(&state.db, &state.vcs_replica_records, id, index)?;
  slates_hg::import::record::reference_of(bytes)
}

/// Replays changeset `reference` from the node's changeset log into repository `id`'s store, a unit of `slices` a step
/// (A-767 C4; A-732's slicing): its payload read back a piece at a time as the replay wants it (A-767 C1,
/// [`fill_window`]), framed and taken again through the live push's intake.
async fn replay_hg_referenced(
  state: &mut ShardState,
  id: RepositoryId,
  reference: slates_hg::import::record::Reference,
  slices: &mut crate::recovery_slices::RecoverySlices,
) -> Result<(), ReplayRefused> {
  let disk = state.vcs_disk.clone().ok_or(ReplayRefused::Unlanded)?;
  state.vcs_stores.landed_changeset(id, reference.sequence);
  let record = reference.record();
  let mut window = slates_hg::framing::Window::new(reference.len);
  let mut replay = None;
  loop {
    let stepped = hg_piece_step(
      state,
      id,
      (&record, &window, reference.len),
      replay.take(),
      slices.budget_ns(),
    )?;
    match stepped {
      PieceStep::More(more) => {
        replay = Some(more);
        slices.unit_done("a Mercurial changeset's revision").await;
      }
      PieceStep::Wanted(more, wanted) => {
        let room = crate::vcs_share::room(state, id).bytes;
        if fill_window(&disk, &reference, &mut window, (wanted, room))
          .await
          .is_none()
        {
          let _ = with_released(state, more);
          return Err(ReplayRefused::Unlanded);
        }
        count_fill(state, &window);
        replay = Some(more);
      }
      PieceStep::Store(mut more) => {
        let repository = u128::from_be_bytes(id.bytes);
        let answered = match more.store_wants() {
          Some(wants) => {
            let step = hg_view::text_bytes_a_step(state);
            hg_view::answer_wants_over(&disk, repository, wants, step)
              .await
              .map(|asks| {
                state.count(hg_view::TEXT_REQUESTS, asks.requests);
                state.count_max(hg_view::TEXT_COPIED_MOST_BYTES, asks.most_copied);
              })
              .is_some()
          }
          None => false,
        };
        if !answered {
          let _ = with_released(state, more);
          return Err(ReplayRefused::Unlanded);
        }
        replay = Some(more);
      }
      PieceStep::Done => return Ok(()),
    }
  }
}

/// Gives a replay under way back: the store's index as it was before it.
fn with_released(
  state: &mut ShardState,
  replay: slates_hg::import::record::Replay,
) -> Result<(), ReplayRefused> {
  let content = state
    .vcs_stores
    .content
    .as_mut()
    .ok_or(ReplayRefused::Released)?;
  replay.abandon(content).map_err(|_| ReplayRefused::Released)
}

/// What a Mercurial replay reads: a register record whole (a changeset on the changeset log is replayed from its
/// payload's pieces, [`hg_piece_step`]).
#[derive(Clone, Copy)]
enum HgSource<'a> {
  /// A record the register holds whole, or an import's segment record read back from the changeset log (A-767 C1 step
  /// 3).
  Record(&'a [u8]),
}

/// [`hg_record_step`] over the stores.
fn hg_step_in(
  stores: &mut VcsStores,
  id: RepositoryId,
  source: HgSource<'_>,
  replay: Option<slates_hg::import::record::Replay>,
  deadline_ns: u64,
) -> Result<HgStep, ReplayRefused> {
  let HgSource::Record(bytes) = source;
  let unheld = ReplayRefused::Git(GitRefused::NoStore);
  let content = stores.content.as_mut().ok_or(unheld.clone())?;
  let Some(RepositoryStore::Mercurial(store)) = stores.entries.get_mut(&id) else {
    return Err(unheld);
  };
  let Some(mut replay) = replay else {
    let begun = slates_hg::import::record::Replay::begin(bytes, &mut store.index, content);
    return begun.map(HgStep::Begun).map_err(ReplayRefused::Mercurial);
  };
  let mut stepped = replay.step(bytes, content);
  while matches!(stepped, Ok(true))
    && slates_rt::futures::now_ns() < deadline_ns
    && !replay.asking()
  {
    stepped = replay.step(bytes, content);
  }
  match stepped {
    Ok(true) if replay.asking() => Ok(HgStep::Asked(replay)),
    Ok(true) => Ok(HgStep::Stepped(Some(replay))),
    Ok(false) => {
      let brought_back = replay.take_brought_back();
      let replayed = replay
        .finish(&mut store.index, content)
        .map_err(ReplayRefused::Mercurial)?;
      store.brought_back.extend(brought_back);
      replayed_hg(store, &replayed).map(|_| HgStep::Stepped(None))
    }
    Err(refused) => {
      if replay.abandon(content).is_err() {
        return Err(ReplayRefused::Released);
      }
      Err(ReplayRefused::Mercurial(refused))
    }
  }
}

/// Replays `bytes` into repository `id`'s store, by its tool, a Subversion record within `svn_room`: the derived values
/// not kept.
fn replay_into(
  stores: &mut VcsStores,
  id: RepositoryId,
  bytes: &[u8],
  svn_room: Option<SvnRoom>,
) -> Result<(), ReplayRefused> {
  let unheld = ReplayRefused::Git(GitRefused::NoStore);
  let content = stores.content.as_mut().ok_or(unheld.clone())?;
  match stores.entries.get_mut(&id) {
    Some(RepositoryStore::Git(store)) if lfs_record::is_lfs(bytes) => {
      replay_lfs(content, store, bytes)
    }
    Some(RepositoryStore::Git(store)) => replay_git(content, store, bytes),
    Some(RepositoryStore::Subversion(store)) => replay_svn(store, bytes, svn_room.ok_or(unheld)?),
    Some(RepositoryStore::Mercurial(store)) => replay_hg(content, store, bytes),
    None => Err(unheld),
  }
}

/// Replays a Mercurial record into `store` (A-687; module docs): its revisions appended to the store's index through
/// the import's own steps, in a fork that takes the index's place once the whole record is in
/// (`slates_hg::import::record::replay`, the one entry point for an import's record and a push's); an import's record
/// replays only into an empty index, as the live landing takes only an empty store. Refused, the store is as it was;
/// the index replaced not given back whole is refused too, the content store's count of holds being off. No derived
/// value is kept with it.
fn replay_hg(
  content: &mut ContentStore,
  store: &mut HgStore,
  bytes: &[u8],
) -> Result<(), ReplayRefused> {
  let replayed = slates_hg::import::record::replay(bytes, &mut store.index, content)
    .map_err(ReplayRefused::Mercurial)?;
  replayed_hg(store, &replayed)
}

/// What a replayed Mercurial record leaves beside the index: a made changeset's node noted from the record alone
/// (A-731); refused where the index replaced was not given back whole.
fn replayed_hg(
  store: &mut HgStore,
  replayed: &slates_hg::import::record::Replayed,
) -> Result<(), ReplayRefused> {
  if let Some((green, version, node)) = replayed.made {
    let newer = store
      .made
      .get(&green)
      .is_none_or(|(held, _)| *held < version);
    if newer {
      store.made.insert(green, (version, node));
    }
  }
  if replayed.whole {
    Ok(())
  } else {
    Err(ReplayRefused::Released)
  }
}

/// Replays one LFS object's record (A-629 part 3; [`lfs_record`]) into the repository's LFS index through the path its
/// upload took: the bytes checked against the oid before they are kept. An object the index holds already is kept as
/// it is, so a record replayed twice holds one object.
fn replay_lfs(
  content: &mut ContentStore,
  store: &mut GitStore,
  bytes: &[u8],
) -> Result<(), ReplayRefused> {
  let record = lfs_record::decode(bytes).map_err(ReplayRefused::LfsRecord)?;
  store
    .lfs
    .admit(content, &record.oid, record.bytes)
    .map(drop)
    .map_err(ReplayRefused::Lfs)
}

/// Keeps the LFS object `oid` of repository `id` with `bytes` in its LFS index (A-629 part 3), the step its upload's
/// append takes between the register's guard and the entry's apply (`crate::repository::push::push_lfs`), lent the room
/// the bytes take: checked against the oid first, so bytes that are not the oid's are refused with nothing kept, and
/// past the budget refused typed. An object held already is kept as it is.
pub(crate) fn admit_lfs(
  state: &mut ShardState,
  id: RepositoryId,
  (oid, bytes): (&Oid, &[u8]),
) -> Result<Admitted, LfsAdmitRefused> {
  let brought = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  within_budget(state, brought, |stores| {
    let (content, store) = stores.git(id).ok_or(LfsAdmitRefused::NoStore)?;
    store
      .lfs
      .admit(content, oid, bytes)
      .map_err(LfsAdmitRefused::Object)
  })
}

/// Why [`admit_lfs`] kept nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LfsAdmitRefused {
  /// No git store of the repository is held here.
  NoStore,
  /// The LFS index refused the object: bytes that are not its oid's, or past the budget.
  Object(ObjectRefused),
}

/// The refusal an LFS upload's append answers when the LFS index kept nothing ([`admit_lfs`]): past the budget the room
/// the shard's budget had, otherwise content that cannot be had, counted as a store's refused commit is.
pub(crate) fn lfs_refusal_of(state: &mut ShardState, refused: &LfsAdmitRefused) -> Refusal {
  match refused {
    LfsAdmitRefused::Object(ObjectRefused::Store(ContentRefused::OverBudget { room, .. })) => {
      Refusal::BudgetExceeded { available: *room }
    }
    // Bytes that are not their oid's are the client's to send again; the caller answers them in LFS's words.
    LfsAdmitRefused::Object(ObjectRefused::Mismatch) => Refusal::BadRequest {
      reason: "the object's bytes are not its oid's".to_owned(),
    },
    LfsAdmitRefused::NoStore | LfsAdmitRefused::Object(_) => {
      state.count(COMMIT_REFUSED, 1);
      Refusal::ContentUnavailable
    }
  }
}

/// The LFS object `oid`'s size in repository `id`'s LFS index, when it holds it (A-629 part 3).
pub(crate) fn lfs_held(stores: &VcsStores, id: RepositoryId, oid: &Oid) -> Option<u64> {
  let (content, store) = stores.git_ref(id)?;
  store.lfs.held(content, oid)
}

/// The LFS object `oid`'s bytes in repository `id`'s LFS index, when it holds it (A-629 part 3).
pub(crate) fn lfs_bytes(stores: &VcsStores, id: RepositoryId, oid: &Oid) -> Option<Vec<u8>> {
  let (content, store) = stores.git_ref(id)?;
  store.lfs.bytes(content, oid)
}

/// Replays one Subversion record (A-655 part 2b; module docs, "Subversion") within `room`: a creation makes the
/// records, revision 0 dated as recorded; every later record is committed by the step its live one took
/// (`commit_record`): a revision checked and applied, its lock entries as recorded; the UUID and a revision's properties
/// an import set (A-652 part 3). A record out of its order is refused, and so is one the step refuses; either leaves
/// the records as they were.
fn replay_svn(store: &mut SvnStore, bytes: &[u8], room: SvnRoom) -> Result<(), ReplayRefused> {
  match SvnRecord::decode(bytes).map_err(ReplayRefused::SvnRecord)? {
    SvnRecord::Created { uuid, date } => {
      if store.records.is_some() {
        return Err(ReplayRefused::SvnOrder);
      }
      let records = SvnRecords::new(uuid, &date, room).map_err(ReplayRefused::SvnCreated)?;
      store.records = Some(records);
      Ok(())
    }
    SvnRecord::Revision(revision) if svn_texts_inline(&revision) => {
      Err(ReplayRefused::SvnTextsInline)
    }
    record => {
      let records = store.records.as_mut().ok_or(ReplayRefused::SvnOrder)?;
      records.set_room(room);
      // A revision's stored texts are its changeset's on the node's store, read through it (C2 stage B part 2 (b)): the
      // content store holds none of them for the records.
      records
        .commit_record(record)
        .map_err(ReplayRefused::SvnStep)
    }
  }
}

/// Whether `revision`'s record carries a text its rows name inline, not named stored ([`ReplayRefused::SvnTextsInline`]):
/// the form logs held before C2 stage B part 2 (b). A text whose bytes a row also names as a property list is named
/// stored beside them, so it is not one.
fn svn_texts_inline(revision: &slates_svn::commit::revision::Revision) -> bool {
  revision
    .record
    .changes
    .iter()
    .filter_map(|change| change.text)
    .any(|text| {
      revision.contents.contains_key(&text.identity)
        && !revision.stored.contains_key(&text.identity)
    })
}

/// Replay's end for repository `id`: its index, built whole, merged a slice at a time ([`index_upkeep::built`]), and a
/// Mercurial one's kept rendered length recounted ([`hg_sized::rebuilt`]); a
/// Mercurial store's revisions its replays kept from texts the node's changeset store gave noted for a home and let go,
/// a turn at a time, as a landed push's are ([`let_go_brought_back`]). A Subversion repository's stored texts are not
/// held again: they are its changesets' on the node's store, read through it (C2 stage B part 2 (b)). A git store's
/// rebuild holds what its records name, as its live store does: nothing brought back to let go.
fn replay_ended(state: &mut ShardState, id: RepositoryId) {
  index_upkeep::built(state, id);
  // A replay names no chunk length: a Mercurial index rebuilt serves no stream until its recount ends.
  hg_sized::rebuilt(state, id);
  let brought_back = match state.vcs_stores.entries.get_mut(&id) {
    Some(RepositoryStore::Mercurial(store)) => core::mem::take(&mut store.brought_back),
    _ => return,
  };
  if brought_back.is_empty() {
    crate::repository::hg_run::refresh_tip_residency_async(state, id);
    return;
  }
  let letting = let_go_brought_back(id, brought_back);
  if slates_rt::futures::spawn_detached(letting).is_err() {
    crate::repository::hg_run::refresh_tip_residency_async(state, id);
    state.count(HG_BROUGHT_BACK_UNLET, 1);
  }
}

/// Counter: the revisions a Mercurial replay kept from texts the node's changeset store gave (let go once landed, or
/// never known here: a takeover's successor's, A-636 part 2c-2) and let go again once the replay ended, through the
/// landed let-go (`hg_run::let_go_committed`; main 01a20182's ruling of 2026-11-24 13:12). Format: a counter name in the
/// status report.
pub(crate) const HG_BROUGHT_BACK_LET_GO: &str = "vcs_store.hg_brought_back_let_go";
/// Counter: the bytes those revisions' let-go freed. Format: a counter name.
pub(crate) const HG_BROUGHT_BACK_BYTES_LET_GO: &str = "vcs_store.hg_brought_back_bytes_let_go";
/// Counter: their windows kept, a home holding them here. Format: a counter name.
pub(crate) const HG_BROUGHT_BACK_PINNED: &str = "vcs_store.hg_brought_back_pinned";
/// Counter: a replay's brought-back revisions with no task to let them go: they stay held. Format: a counter name.
pub(crate) const HG_BROUGHT_BACK_UNLET: &str = "vcs_store.hg_brought_back_unlet";

/// Lets go of repository `id`'s `brought_back` revisions ([`HgStore::brought_back`]), a turn at a time, then counts
/// them ([`HG_BROUGHT_BACK_LET_GO`]).
async fn let_go_brought_back(
  id: RepositoryId,
  brought_back: Vec<slates_hg::filerev::FileContents>,
) {
  let revisions = u64::try_from(brought_back.len()).unwrap_or(u64::MAX);
  crate::repository::hg_run::let_go_committed(
    id,
    brought_back,
    (HG_BROUGHT_BACK_BYTES_LET_GO, HG_BROUGHT_BACK_PINNED),
  )
  .await;
  let _ = crate::state::with_state(|state| state.count(HG_BROUGHT_BACK_LET_GO, revisions));
}

/// The outcome of one record's replay, counted; a refused one leaves repository `id`'s store unserved, given back, with
/// why. Whether to go on.
fn replayed(state: &mut ShardState, id: RepositoryId, outcome: Result<(), ReplayRefused>) -> bool {
  match outcome {
    Ok(()) => {
      state.count(REPLAYED, 1);
      true
    }
    Err(why) => {
      slates_machine::log_line!(
        "slates-server: partition {}: a repository's store was not made again from its records: {why:?}",
        state.partition
      );
      state.count(REPLAY_REFUSED, 1);
      if !release_charged(state, id) {
        state.count(RELEASE_REFUSED, 1);
      }
      settle(state);
      state.vcs_stores.unrecovered.insert(id, why);
      false
    }
  }
}

/// Makes `record`'s store and replays the records its register holds, in log order (module docs), in one step: what
/// `CreateRepository` does on its owner shard, where a Subversion repository's creation's entry holds its first record
/// (A-655 part 2b), and what a rebuild does.
pub(crate) fn make_from_log(state: &mut ShardState, record: &RepositoryRecord) {
  make(state, record);
  replay_all(state, record.id);
}

/// Makes a new Subversion repository's store from its creation record `created`, in hand (C2): what
/// `CreateRepository` does on its owner shard, where the creation lands on the node's store as the verb is answered,
/// and a recovery reads it back from there.
pub(crate) fn make_created(state: &mut ShardState, record: &RepositoryRecord, created: &[u8]) {
  make(state, record);
  let outcome = replay_bytes(state, record.id, created);
  if replayed(state, record.id, outcome) {
    replay_ended(state, record.id);
  }
}

/// Replays every record repository `id`'s register holds into its store, in log order, stopping at a refused one.
fn replay_all(state: &mut ShardState, id: RepositoryId) {
  let mut index = 0usize;
  while let Some(outcome) = replay_record(state, id, index) {
    if !replayed(state, id, outcome) {
      return;
    }
    index = index.saturating_add(1);
  }
  replay_ended(state, id);
}

/// Makes every repository's store of this shard's partition again, and replays each one's records in log order (module
/// docs), a record a unit of the recovery's slices.
pub(crate) async fn recover(
  state: &mut ShardState,
  slices: &mut crate::recovery_slices::RecoverySlices,
) {
  let records: Vec<RepositoryRecord> = state
    .db
    .partition()
    .repositories()
    .repositories()
    .cloned()
    .collect();
  for record in records {
    recover_repository(state, &record, slices).await;
  }
  release_unheld_windows(state);
}

/// The repository windows kept as chunks of the shard's chunk store (A-727, `arena_windows`), whether the content store
/// is made over them yet or not; none where the stores keep their windows elsewhere (a test's heap).
pub(crate) fn chunk_windows(stores: &VcsStores) -> Option<&arena_windows::ChunkWindows> {
  let storage = match stores.content.as_ref() {
    Some(content) => content.storage(),
    None => &**stores.window_storage.as_ref()?,
  };
  storage.as_any()?.downcast_ref()
}

/// [`chunk_windows`], mutably.
pub(crate) fn chunk_windows_mut(
  stores: &mut VcsStores,
) -> Option<&mut arena_windows::ChunkWindows> {
  let storage = match stores.content.as_mut() {
    Some(content) => content.storage_mut(),
    None => &mut **stores.window_storage.as_mut()?,
  };
  storage.as_any_mut()?.downcast_mut()
}

/// A content store's lists (each identity with its bytes), names (each identity with its root) and region holds, as a
/// restart restores them.
pub(crate) type NodesToRestore<'a> = (
  &'a [(slates_vcs::ContentId, Vec<u8>)],
  &'a [(slates_vcs::ContentId, slates_vcs::ContentId)],
  &'a [(slates_vcs::ContentId, Vec<slates_cluster::homes::HomeOwner>)],
  &'a [(slates_vcs::AwayAt, u64)],
  &'a [(slates_vcs::ContentId, u64)],
);

/// Takes the repository windows the shard image names back (A-727 slice a3), before the volumes and the records: each
/// chunk's block claimed in the shard's chunk store and its chunk recorded, the windows handed to the content store the
/// first repository's replay makes. Only before a content store is made; counted restored and not.
pub(crate) fn restore_windows(
  state: &mut ShardState,
  pieces: &[(u64, Vec<u8>)],
  (lists, names, region, aways, unnumbered): NodesToRestore<'_>,
) {
  if state.vcs_stores.content.is_some() {
    return;
  }
  // The region holds are taken back with the lists and names, when the content store is made (A-724 piece 8c).
  state.vcs_stores.restored_region = region.to_vec();
  // The windows let go are taken in before the lists that name them, when the content store is made (A-767 C1 step 2b).
  state.vcs_stores.restored_aways = aways.to_vec();
  state.vcs_stores.restored_aways_unnumbered = unnumbered.to_vec();
  // The lists and names are taken in when the content store is made over the windows (`VcsStores::content_made`).
  if !lists.is_empty() || !names.is_empty() {
    state.vcs_stores.restored_nodes = Some((lists.to_vec(), names.to_vec()));
  }
  if pieces.is_empty() {
    return;
  }
  let (windows, refused) =
    arena_windows::ChunkWindows::restore(state.config.page, pieces, &mut state.store.content);
  let restored = u64::try_from(pieces.len())
    .unwrap_or(u64::MAX)
    .saturating_sub(refused);
  state.vcs_stores.window_storage = Some(Box::new(windows));
  state.count(WINDOWS_RESTORED, restored);
  state.count(WINDOWS_UNRESTORED, refused);
}

/// Frees the restored windows no replayed record named (A-727 slice a3), once every record is replayed, and settles the
/// shard's charge.
fn release_unheld_windows(state: &mut ShardState) {
  let (restored, refused) = std::mem::take(&mut state.vcs_stores.nodes_restored);
  state.count(NODES_RESTORED, restored);
  state.count(NODES_UNRESTORED, refused);
  let renumbered = std::mem::take(&mut state.vcs_stores.aways_renumbered);
  state.count(AWAYS_RENUMBERED, renumbered);
  count_region_restored(state);
  // The free decision: the replayed greens' holds on their named objects taken first (A-760 (b) 4d), so no window a
  // green names is freed as unheld.
  let freed = name_holds::freeing(state, |content| {
    content.map_or(0, ContentStore::release_unheld)
  });
  if freed > 0 {
    state.count(WINDOWS_UNHELD, freed);
  }
}

/// A Mercurial record `index` replayed a revision a unit (A-732): by the changeset its reference names, or sliced from
/// the register's record. None past the last.
async fn hg_record_replayed(
  state: &mut ShardState,
  (id, index): (RepositoryId, usize),
  slices: &mut crate::recovery_slices::RecoverySlices,
) -> Option<Result<(), ReplayRefused>> {
  if let Some(run) = hg_run(state, id, index) {
    return Some(replay_hg_run(state, id, run, slices).await);
  }
  match hg_reference(state, id, index) {
    Some(reference) => Some(replay_hg_referenced(state, id, reference, slices).await),
    None => replay_hg_sliced(state, id, index, slices).await,
  }
}

/// Counter: an import's segment record a replay read back from the changeset log and replayed by identity (A-767 C1
/// step 3), no text rebuilt and no payload read. Format: a counter name in the status report.
pub(crate) const HG_REPLAY_SEGMENTS: &str = "vcs_store.hg_replay_segments";
/// Counter: the bytes of the segment records a replay read back: the index's rows by identity, never a text. Format: a
/// counter name.
pub(crate) const HG_REPLAY_RECORD_BYTES: &str = "vcs_store.hg_replay_record_bytes";

/// A run of segment changesets a Mercurial record names (A-767 C1 step 3): an import's, by its sequences (record v9), or
/// a push's, by its segment list homed and landed (record v12, ruling R).
enum HgRun {
  /// An import's run.
  Import(slates_hg::import::record::Run),
  /// A push's run.
  Push(slates_hg::import::record::HomedRun),
}

/// Repository `id`'s record at `index` where it names a run of segment changesets ([`HgRun`]).
fn hg_run(state: &ShardState, id: RepositoryId, index: usize) -> Option<HgRun> {
  let bytes = object_record(&state.db, &state.vcs_replica_records, id, index)?;
  slates_hg::import::record::run_of(bytes)
    .map(HgRun::Import)
    .or_else(|| slates_hg::import::record::homed_run_of(bytes).map(HgRun::Push))
}

/// The sequences of `run`'s segments in order, and the last sequence the run landed (a push's, its list's own): an
/// import's from its record, a push's from its segment list read back from the node's store `disk` by its identity
/// ([`keyed_bytes`]). None where the list is not there whole, or does not read as one.
async fn run_sequences(
  disk: &slates_store::owner::StoreHandle,
  run: HgRun,
) -> Option<(Vec<u64>, u64)> {
  match run {
    HgRun::Import(run) => Some((run.sequences().collect(), run.last()?)),
    HgRun::Push(homed) => {
      let bytes = keyed_bytes(disk, homed.list, homed.len).await?;
      let entries = slates_hg::import::record::segment_list_of(&bytes)?;
      Some((
        entries.iter().map(|entry| entry.sequence).collect(),
        homed.sequence,
      ))
    }
  }
}

/// Counter: a push's segment, or its segment list, read from its region homes by identity and landed on this node's
/// store at the owner's sequence, verbatim, before a rebuild replays it (ruling R piece (ii): a holder's replica).
/// Format: a counter name.
pub(crate) const HG_RUN_FETCHED: &str = "vcs_store.hg_run_fetched";
/// Counter: one that could not be had: a section no home answered with bytes of its identity, or a landing the store
/// refused; the rebuild is refused `Unlanded`. Format: a counter name.
pub(crate) const HG_RUN_UNFETCHED: &str = "vcs_store.hg_run_unfetched";

/// A push's run `homed` (record v12) of repository `id` made whole on this node's store `disk` (ruling R piece (ii),
/// main 01a20182's ruling of 2026-11-26: the segment homed as it landed): its segment list, and each segment it names,
/// kept where the store holds it at its sequence by its `Record`'s identity, else each of its three sections read from
/// their region homes by identity ([`homes::read_in_region`], which takes only bytes of the identity asked) and landed
/// verbatim at the owner's sequence. So a holder's replica replays the owner's changesets, the same bytes under the same
/// identities (A-767 item 5). A section at a time is held, one segment's at most. The run's sequences and its last;
/// none where any of it could not be had, counted. Off a shard (a recovery's replay, which reads its own store), the
/// region is not asked.
pub(crate) async fn homed_run_on_store(
  disk: &slates_store::owner::StoreHandle,
  id: RepositoryId,
  homed: slates_hg::import::record::HomedRun,
) -> Option<(Vec<u64>, u64)> {
  let list = segment_list_on_store(disk, id, &homed).await?;
  let entries = slates_hg::import::record::segment_list_of(&list)?;
  for entry in &entries {
    segment_on_store(disk, id, entry).await?;
  }
  Some((
    entries.iter().map(|entry| entry.sequence).collect(),
    homed.sequence,
  ))
}

/// [`homed_run_on_store`]'s segment list: where `disk` holds it by its identity, else read from its region homes and
/// landed verbatim at the run's sequence. None where it could not be had, counted.
async fn segment_list_on_store(
  disk: &slates_store::owner::StoreHandle,
  id: RepositoryId,
  homed: &slates_hg::import::record::HomedRun,
) -> Option<Vec<u8>> {
  if let Some(bytes) = keyed_bytes(disk, homed.list, homed.len).await {
    return Some(bytes);
  }
  let bytes = fetched(homed.list).await?;
  landed_verbatim(
    disk,
    (id, homed.sequence),
    vec![(slates_store::log::SectionKind::Record, bytes.clone())],
  )
  .await?;
  Some(bytes)
}

/// [`homed_run_on_store`]'s segment `entry`: kept where `disk` holds it at its sequence by its `Record`'s identity, else
/// each of its three sections read from their region homes by identity and landed verbatim at the owner's sequence.
/// None where any of it could not be had, counted.
async fn segment_on_store(
  disk: &slates_store::owner::StoreHandle,
  id: RepositoryId,
  entry: &slates_hg::import::record::SegmentEntry,
) -> Option<()> {
  use slates_store::log::SectionKind;
  let repository = u128::from_be_bytes(id.bytes);
  let held = segment_record(disk, repository, entry.sequence)
    .await
    .is_some_and(|record| blake3::hash(&record).as_bytes() == &entry.record.0);
  if held {
    return Some(());
  }
  let mut parts = Vec::new();
  for (kind, (identity, _)) in [
    (SectionKind::Record, entry.record),
    (SectionKind::Payload, entry.payload),
    (SectionKind::Texts, entry.texts),
  ] {
    parts.push((kind, fetched(identity).await?));
  }
  landed_verbatim(disk, (id, entry.sequence), parts).await
}

/// The object `identity` read from its region homes ([`homes::read_in_region`]) from this shard; none where no home
/// answered with its bytes, counted [`HG_RUN_UNFETCHED`].
async fn fetched(identity: [u8; 32]) -> Option<Vec<u8>> {
  let (origin, shards) = crate::state::with_state(|state| (state.shard, state.shards.clone()))?;
  let bytes = homes::read_in_region(
    origin,
    &shards,
    slates_vcs::ContentId(identity),
    crate::fleet::live_budget(),
  )
  .await;
  if bytes.is_none() {
    crate::state::with_state(|state| state.count(HG_RUN_UNFETCHED, 1));
  }
  bytes
}

/// `parts`, a changeset's sections as its owner landed them, landed on `disk` as repository `id`'s changeset `sequence`
/// (the owner's), counted [`HG_RUN_FETCHED`]; none where the store refused it, counted [`HG_RUN_UNFETCHED`].
async fn landed_verbatim(
  disk: &slates_store::owner::StoreHandle,
  (id, sequence): (RepositoryId, u64),
  parts: Vec<slates_store::owner::Part>,
) -> Option<()> {
  let header = slates_store::log::Header {
    tool: slates_store::log::Tool::Mercurial,
    repository: u128::from_be_bytes(id.bytes),
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 0,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  };
  let landed = disk.land(header, parts).await.is_ok();
  crate::state::with_state(|state| {
    state.count(
      if landed {
        HG_RUN_FETCHED
      } else {
        HG_RUN_UNFETCHED
      },
      1,
    );
  });
  landed.then_some(())
}

/// The `len` bytes the node's store `disk` keeps under `identity` (a keyed section:
/// `SectionKind::keyed`), resolved via [`slates_store::owner::StoreHandle::plan_payload_span`],
/// verified across `BulkPool` helpers under budget admission (falling back piecewise via
/// [`slates_store::owner::StoreHandle::piece`] on `OverBudget`, `len > u32::MAX`, or
/// `StoreError::Sizing`), and held to their whole-payload 256-bit BLAKE3 `identity` before anyone
/// decodes them; `None` where the store refuses or reports a different length/absence, the heap
/// refuses room for them, or they hash to another identity.
pub(crate) async fn keyed_bytes(
  disk: &slates_store::owner::StoreHandle,
  identity: [u8; 32],
  len: u64,
) -> Option<Vec<u8>> {
  parallel_read::read_keyed_payload(disk, identity, len).await
}

/// The `Record` section of repository `repository`'s changeset `sequence`, read back from the node's changeset log
/// through [`slates_store::owner::StoreHandle::read_section`] (verifying accumulated CRC-32C for multi-piece sections
/// and logging any error with offset/length); none where the log holds no such changeset or section, or verification
/// refuses it.
async fn segment_record(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  sequence: u64,
) -> Option<Vec<u8>> {
  let row = disk
    .changesets(repository, sequence, 1)
    .await
    .inspect_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed listing changeset repository={repository:032x} sequence={sequence}: {error}"
      );
    })
    .ok()?
    .into_iter()
    .find(|row| row.sequence == sequence)?;
  let section = disk
    .sections(row)
    .await
    .inspect_err(|error| {
      slates_machine::log_line!(
        "slates-server: failed reading sections repository={repository:032x} sequence={sequence} offset={}: {error}",
        row.offset
      );
    })
    .ok()?
    .into_iter()
    .find(|at| at.section.kind == slates_store::log::SectionKind::Record)?;
  read_section_logged(disk, (repository, sequence), section)
    .await
    .ok()
}

/// [`hg_record_step`] for an import's segment record read back from the changeset log (`bytes`), its length lent at
/// its first step.
fn hg_segment_step(
  state: &mut ShardState,
  id: RepositoryId,
  bytes: &[u8],
  replay: Option<slates_hg::import::record::Replay>,
  ns: u64,
) -> Result<HgStep, ReplayRefused> {
  let deadline_ns = slates_rt::futures::now_ns().saturating_add(ns);
  let lent = if replay.is_none() {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
  } else {
    0
  };
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  lend(store, vcs_stores, lent);
  let stepped = {
    let lent = Lent::new(&mut *store, vcs_stores);
    hg_step_in(
      lent.stores,
      id,
      HgSource::Record(bytes),
      replay,
      deadline_ns,
    )
  };
  if !settle_in(store, vcs_stores) {
    state.count(CHARGE_SHORT, 1);
  }
  state.count(HG_REPLAY_TURNS, 1);
  stepped
}

/// Replays an import's `run` of segment changesets into repository `id`'s store (A-767 C1 step 3; main's ruling of
/// 2026-11-21 01:16): each segment's record read back from the changeset log and its rows appended by identity, a unit
/// of `slices` a step, so a restart reads the index's rows, never a text nor a payload, whatever the history's size.
async fn replay_hg_run(
  state: &mut ShardState,
  id: RepositoryId,
  run: HgRun,
  slices: &mut crate::recovery_slices::RecoverySlices,
) -> Result<(), ReplayRefused> {
  let disk = state.vcs_disk.clone().ok_or(ReplayRefused::Unlanded)?;
  let repository = u128::from_be_bytes(id.bytes);
  let (sequences, last) = run_sequences(&disk, run)
    .await
    .ok_or(ReplayRefused::Unlanded)?;
  for sequence in sequences {
    let bytes = segment_record(&disk, repository, sequence)
      .await
      .ok_or(ReplayRefused::Unlanded)?;
    state.count(HG_REPLAY_SEGMENTS, 1);
    state.count(
      HG_REPLAY_RECORD_BYTES,
      u64::try_from(bytes.len()).unwrap_or(u64::MAX),
    );
    let mut replay = None;
    loop {
      match hg_segment_step(state, id, &bytes, replay.take(), slices.budget_ns())? {
        HgStep::Begun(begun) | HgStep::Stepped(Some(begun)) => {
          replay = Some(begun);
          slices.unit_done("a Mercurial segment's step").await;
        }
        HgStep::Asked(mut more) => {
          let step = hg_view::text_bytes_a_step(state);
          let Some(asked) = replay_answered(&disk, id, (&mut more, step)).await else {
            let _ = with_released(state, more);
            return Err(ReplayRefused::Unlanded);
          };
          count_asked(state, asked);
          replay = Some(more);
        }
        HgStep::Stepped(None) => break,
      }
    }
  }
  state.vcs_stores.landed_changeset(id, last);
  Ok(())
}

/// [`replay_hg_run`] for a rebuild's task, which reaches the shard's state a step at a time.
async fn rebuild_hg_run(id: RepositoryId, run: HgRun) -> Unit {
  let Some((disk, step)) = crate::state::with_state(|state| {
    let step = hg_view::text_bytes_a_step(state);
    state.vcs_disk.clone().map(|disk| (disk, step))
  })
  .flatten() else {
    return Unit::Refused(ReplayRefused::Unlanded);
  };
  let repository = u128::from_be_bytes(id.bytes);
  // A push's run made whole on this node's store first, its segments a holder lacks fetched from their homes.
  let sequences = match run {
    HgRun::Push(homed) => homed_run_on_store(&disk, id, homed).await,
    run => run_sequences(&disk, run).await,
  };
  let Some((sequences, last)) = sequences else {
    return Unit::Refused(ReplayRefused::Unlanded);
  };
  for sequence in sequences {
    let Some(bytes) = segment_record(&disk, repository, sequence).await else {
      return Unit::Refused(ReplayRefused::Unlanded);
    };
    crate::state::with_state(|state| {
      state.count(HG_REPLAY_SEGMENTS, 1);
      state.count(
        HG_REPLAY_RECORD_BYTES,
        u64::try_from(bytes.len()).unwrap_or(u64::MAX),
      );
    })
    .unwrap_or_default();
    let mut replay = None;
    loop {
      let stepped = crate::state::with_state(|state| {
        let ns = state.config.step_quantum_ns();
        hg_segment_step(state, id, &bytes, replay.take(), ns)
      });
      match stepped {
        Some(Ok(HgStep::Begun(begun) | HgStep::Stepped(Some(begun)))) => replay = Some(begun),
        Some(Ok(HgStep::Asked(mut more))) => {
          match replay_answered(&disk, id, (&mut more, step)).await {
            Some(asked) => {
              crate::state::with_state(|state| count_asked(state, asked)).unwrap_or_default();
              replay = Some(more);
            }
            None => {
              crate::state::with_state(|state| {
                let _ = with_released(state, more);
              })
              .unwrap_or_default();
              return Unit::Refused(ReplayRefused::Unlanded);
            }
          }
        }
        Some(Ok(HgStep::Stepped(None))) => break,
        Some(Err(refused)) => return Unit::Refused(refused),
        None => return Unit::Gone,
      }
      slates_rt::futures::yield_now().await;
    }
  }
  crate::state::with_state(|state| state.vcs_stores.landed_changeset(id, last)).unwrap_or_default();
  Unit::Replayed
}

/// What [`recover_repository`] reads from the node's store before record `index`'s turn: a Subversion record's bytes
/// (C2: the register names it alone), and a version-5 record's changeset, once, before its first turn (A-767 C5: the
/// register names it, so it is there, or the replay is refused). False once refused: the replay stops.
async fn fetched_before_turn(
  state: &mut ShardState,
  (id, index): (RepositoryId, usize),
  read_index: &mut Option<usize>,
) -> bool {
  if let Some(place) = svn_to_fetch(state, id, index)
    && let Some(fetched) = fetch_svn(id, index, place).await
  {
    state.vcs_stores.svn_fetched.insert(id, fetched);
  }
  if *read_index == Some(index) {
    return true;
  }
  *read_index = Some(index);
  let Some(wanted) = changeset_wanted(state, id, index, true) else {
    return true;
  };
  let read = match state.vcs_disk.clone() {
    Some(disk) => read_changeset(&disk, &wanted).await,
    None => Err(ReplayRefused::Unlanded),
  };
  if let Err(refused) = read.and_then(|read| put_changeset(state, id, &wanted, read)) {
    let _ = replayed(state, id, Err(refused));
    return false;
  }
  true
}

/// Makes `record`'s store again and replays its records in log order, a record a unit of the recovery's slices, then
/// makes each green's map of its head again, a green a unit.
async fn recover_repository(
  state: &mut ShardState,
  record: &RepositoryRecord,
  slices: &mut crate::recovery_slices::RecoverySlices,
) {
  make(state, record);
  let mut index = 0usize;
  // The git record whose changeset was read from the node's store (A-767 C5), so it is read once, before its first turn.
  let mut read_index = None;
  loop {
    // A Mercurial record is replayed a revision a unit (A-732): whole in one unit, a large repository's held its
    // shard past the watchdog's window at every restart.
    let outcome = if record.tool == VcsTool::Mercurial {
      hg_record_replayed(state, (record.id, index), slices).await
    } else {
      match git_recovery_turn(state, (record.id, index), &mut read_index, slices).await {
        Recovering::Again => continue,
        Recovering::Stopped => break,
        Recovering::Turned(outcome) => outcome,
      }
    };
    let Some(outcome) = outcome else {
      replay_ended(state, record.id);
      break;
    };
    if !replayed(state, record.id, outcome) {
      break;
    }
    index = index.saturating_add(1);
    slices.unit_done("a repository record's turn").await;
  }
  remake_greens(state, record, slices).await;
  // The landed packs its replay read whole from the node's store, let go again as their commits let them go
  // ([`put_changeset`]), once its greens' maps are made again: a warm restart leaves out of RAM what its predecessor
  // let go.
  let_go_owed(state, record.id);
}

/// What one turn of a git record's replay left its recovery ([`git_recovery_turn`]).
enum Recovering {
  /// The record replayed, or refused; none where it has no record there.
  Turned(Option<Result<(), ReplayRefused>>),
  /// More of the record to turn.
  Again,
  /// Its changeset's read or its pack's fill refused: the recovery stops.
  Stopped,
}

/// One turn of repository `id`'s git record at `index` in its recovery: its changeset read from the node's store before
/// its first turn ([`fetched_before_turn`]), then a turn's units a unit of the recovery (A-722 part 4), its pack's
/// wanted range filled between two turns where it reads the pack a piece at a time (C2, [`filled_here`]).
async fn git_recovery_turn(
  state: &mut ShardState,
  (id, index): (RepositoryId, usize),
  read_index: &mut Option<usize>,
  slices: &mut crate::recovery_slices::RecoverySlices,
) -> Recovering {
  if !fetched_before_turn(state, (id, index), read_index).await {
    return Recovering::Stopped;
  }
  let ns = state.config.step_quantum_ns();
  match record_turn(state, (id, index), ns) {
    Some(RecordTurn::More) => {
      slices.unit_done("a git record's turn").await;
      Recovering::Again
    }
    Some(RecordTurn::Wants) => {
      if filled_here(state, id).await {
        Recovering::Again
      } else {
        Recovering::Stopped
      }
    }
    Some(RecordTurn::Replayed(outcome)) => Recovering::Turned(Some(outcome)),
    None => Recovering::Turned(None),
  }
}

/// Each of `record`'s greens' map of its head made again as the live store holds it (A-664 part 3), and a Subversion
/// green's head texts held again (S4 c1), a green a unit of the recovery's slices.
async fn remake_greens(
  state: &mut ShardState,
  record: &RepositoryRecord,
  slices: &mut crate::recovery_slices::RecoverySlices,
) {
  // Each green's map of its head, made again as the live store holds it (A-664 part 3), a green a unit.
  let greens: Vec<DbVolumeId> = state
    .db
    .partition()
    .repositories()
    .members_of(record.id)
    .map(|member| member.green)
    .collect();
  for green in greens {
    paths::remake_green_sliced(state, green, slices).await;
    // A Subversion green made again holds none of its head's texts (S4 c1): every one held again, in byte order. And it
    // keeps no version its readers do not name (A-820): a replay past its checkpoint made each one again (P7's finding
    // (2): 434 MB of git-2000's versions kept after a recovery).
    if record.tool == VcsTool::Subversion {
      svn_texts::rehold_head(state, record.id, green);
      crate::repository::svn_commit::fold_to_readers(state, green);
    }
    slices.unit_done("a repository's green made again").await;
  }
}

/// Makes repository `id`'s store again from the log (module docs): what a commit whose entry was not made durable left
/// ahead of the log is given back, and every record replayed, as a recovery replays them, in one step.
pub(crate) fn rebuild(state: &mut ShardState, id: RepositoryId) {
  let mercurial = state
    .db
    .partition()
    .repositories()
    .repository(id)
    .is_some_and(|record| record.tool == VcsTool::Mercurial);
  if !mercurial {
    rebuild_sliced(state, id);
    return;
  }
  // A Mercurial repository's records replayed whole in one step held a large repository's shard past the watchdog's
  // window (A-732): its store made empty now, lent to nothing, and its records replayed a step a turn by a task. Its
  // records name contents by identity (A-729 part 2), so the index it had is set aside, holding them, until the replay
  // ends.
  let aside = set_aside(state, id);
  free(state, id);
  let Some(record) = state.db.partition().repositories().repository(id).cloned() else {
    release_aside(state, aside);
    return;
  };
  make(state, &record);
  state.vcs_stores.rebuilding.insert(id);
  let task =
    slates_rt::futures::spawn(replay_sliced(id, aside)).and_then(slates_rt::futures::detach);
  if task.is_err() {
    // No task to run it: the store stays lent to nothing, and the next recovery makes it again a unit at a time.
    state.count(REPLAY_REFUSED, 1);
  }
  state.count(REBUILT, 1);
}

/// [`rebuild`] of a git or Subversion repository (A-732's sibling; main's ruling of 2026-11-20): a large repository's
/// records replayed in one step held its shard past the watchdog's window and crash-looped the daemon, as Mercurial's did.
/// Its store made empty now and lent to nothing ([`VcsStores::rebuild_turns`]), its records replayed a record a turn by
/// a task ([`rebuild_turn`]), and once the last is in, each green's map made again in slices by its build
/// (`paths::whole_build`).
fn rebuild_sliced(state: &mut ShardState, id: RepositoryId) {
  free(state, id);
  let Some(record) = state.db.partition().repositories().repository(id).cloned() else {
    return;
  };
  rebuild_sliced_from(state, &record);
}

/// [`rebuild_sliced`] of the repository `record` names, its store freed first by the caller: its records read through
/// [`object_record`], the partition's or a replica's ([`replica`]).
fn rebuild_sliced_from(state: &mut ShardState, record: &RepositoryRecord) {
  let id = record.id;
  make(state, record);
  let generation = state.vcs_stores.rebuild_generations.wrapping_add(1);
  state.vcs_stores.rebuild_generations = generation;
  state.vcs_stores.rebuild_turns.insert(id, (generation, 0));
  state.vcs_stores.rebuild_fetched.insert(id, 0);
  state.vcs_stores.rebuilding.insert(id);
  let task =
    slates_rt::futures::spawn(rebuild_turns(id, generation)).and_then(slates_rt::futures::detach);
  if task.is_err() {
    // No task to run it: the store stays lent to nothing, and the next recovery makes it again a unit at a time.
    state.count(REPLAY_REFUSED, 1);
  }
  state.count(REBUILT, 1);
}

/// Repository `id`'s rebuild of `generation` driven a turn at a time, a yield between, until it ends or is replaced.
/// Before a version-4 record's replay begins, its names and its pack are read from the region where this node does not
/// hold them (A-724 piece 8c; A-722's record v4; [`names_to_fetch`]): each put into the content store, so the replay
/// finds them held. One that no home answers is left missing, and the replay refuses it typed.
async fn rebuild_turns(id: RepositoryId, generation: u64) {
  loop {
    changeset_read_for_rebuild(id, generation).await;
    names_fetched_for_rebuild(id, generation).await;
    svn_fetched_for_rebuild(id, generation).await;
    if !pack_filled_for_rebuild(id, generation).await {
      return;
    }
    if crate::state::with_state(|state| rebuild_turn(state, id, generation)) != Some(true) {
      return;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// A version-5 record's names and pack read from the node's store where this node lacks them, before its replay begins
/// in repository `id`'s rebuild of `generation` (A-767 C5; [`read_changeset`], [`put_changeset`]). The node's store is
/// the first source, not the only one: a changeset it does not hold (a holder's of its owner's pushes, GAPS (d)) leaves
/// what the content store lacks to the region's homes, asked next ([`names_fetched_for_rebuild`]), and a pack neither
/// can fill is refused by the replay itself, `Unlanded` (`git_replay`). So a refused read or put here is not the
/// rebuild's refusal; it is counted ([`CHANGESET_UNREAD`]), never dropped unseen (main 01a20182's ruling of 2026-11-27
/// 06:00, (d)'s first standing defect; CLAUDE.md §2 item 9: ending the rebuild here refused every holder's replica).
async fn changeset_read_for_rebuild(id: RepositoryId, generation: u64) {
  let Some(Some((wanted, disk))) = crate::state::with_state(|state| {
    let under_way = state.vcs_stores.rebuild_turns.get(&id).copied()?;
    if under_way.0 != generation || state.vcs_stores.git_replays.contains_key(&id) {
      return None;
    }
    let wanted = changeset_wanted(state, id, under_way.1, false)?;
    Some((wanted, state.vcs_disk.clone()?))
  }) else {
    return;
  };
  let read = read_changeset(&disk, &wanted).await;
  let _ = crate::state::with_state(|state| {
    if read
      .and_then(|read| put_changeset(state, id, &wanted, read))
      .is_err()
    {
      state.count(CHANGESET_UNREAD, 1);
    }
  });
}

/// Counter: a changeset a rebuild wanted that the node's store did not give ([`changeset_read_for_rebuild`]): left to
/// the region's homes, and refused by the replay where they cannot give it either. Format: a counter name in the
/// daemon's status report.
pub(crate) const CHANGESET_UNREAD: &str = "vcs_store.changeset_unread";

/// A version-4 record's names and pack read from their region homes where this node does not hold them, before its
/// replay begins in repository `id`'s rebuild of `generation` (A-724 piece 8c; [`names_to_fetch`]): each put into the
/// content store, so the replay finds them held; one no home answers left missing, which the replay refuses typed.
async fn names_fetched_for_rebuild(id: RepositoryId, generation: u64) {
  while let Some(Some((origin, shards, identity))) =
    crate::state::with_state(|state| names_to_fetch(state, id, generation))
  {
    let fetched =
      homes::read_in_region(origin, &shards, identity, crate::fleet::live_budget()).await;
    let put = crate::state::with_state(|state| match fetched {
      Some(bytes) if put_names_whole(state, &bytes) == Some(identity) => {
        state.count(NAMES_FETCHED, 1);
        if let Some(fetched) = state.vcs_stores.rebuild_fetched.get_mut(&id) {
          *fetched = fetched.saturating_add(1);
        }
        true
      }
      _ => {
        state.count(NAMES_UNFETCHED, 1);
        // Logged, the replica build's stall's evidence (main 01a20182's order of 2026-11-27 18:08): the names a rebuild
        // could not fetch, which leave its replay refused.
        slates_machine::log_line!(
          "slates-server: partition {}: repository {:?}'s rebuild could not fetch the names {identity:?} from the region \
           at {} ns",
          state.partition,
          id,
          slates_rt::futures::now_ns()
        );
        false
      }
    });
    if put != Some(true) {
      return;
    }
  }
}

/// A Subversion record read back from the node's store before its replay in repository `id`'s rebuild of `generation`
/// (C2: the register names it alone).
async fn svn_fetched_for_rebuild(id: RepositoryId, generation: u64) {
  let place = crate::state::with_state(|state| {
    let (current, index) = state.vcs_stores.rebuild_turns.get(&id).copied()?;
    (current == generation)
      .then(|| svn_to_fetch(state, id, index).map(|place| (index, place)))
      .flatten()
  })
  .flatten();
  if let Some((index, place)) = place
    && let Some(fetched) = fetch_svn(id, index, place).await
  {
    crate::state::with_state(|state| state.vcs_stores.svn_fetched.insert(id, fetched));
  }
}

/// A git record's pack read from the node's store a piece at a time (C2): the range its replay's last turn wanted in
/// repository `id`'s rebuild of `generation`, filled here, off the step, and taken back only while this rebuild is
/// still the repository's (a rebuild begun meanwhile gave this one's replay back). Whether the rebuild goes on.
async fn pack_filled_for_rebuild(id: RepositoryId, generation: u64) -> bool {
  #[cfg(test)]
  while REPLAY_FILLS_BEFORE_HOLD.with(|left| left.get() == Some(0)) {
    slates_rt::futures::yield_now().await;
  }
  let current = |state: &ShardState| {
    state
      .vcs_stores
      .rebuild_turns
      .get(&id)
      .is_some_and(|(at, _)| *at == generation)
  };
  let wanting = crate::state::with_state(|state| {
    let wants = current(state)
      && state
        .vcs_stores
        .replay_packs
        .get(&id)
        .is_some_and(|pack| pack.wanted.is_some());
    wants
      .then(|| state.vcs_stores.replay_packs.remove(&id))
      .flatten()
  })
  .flatten();
  let Some(pack) = wanting else {
    return true;
  };
  let left = filled(pack).await;
  #[cfg(test)]
  REPLAY_FILLS_BEFORE_HOLD.with(|left| left.set(left.get().map(|n| n.saturating_sub(1))));
  crate::state::with_state(|state| {
    if !current(state) {
      return false;
    }
    let goes_on = pack_filled(state, id, left);
    if !goes_on {
      rebuild_ended(state, id);
    }
    goes_on
  }) == Some(true)
}

/// Counter: a version-4 record's names or pack read from their region homes before its replay (A-724 piece 8c; A-722's
/// record v4). Format: a counter name.
pub(crate) const NAMES_FETCHED: &str = "vcs_store.names_fetched";
/// Counter: a version-4 record's names or pack no region home answered; its replay is refused typed. Format: a counter
/// name.
pub(crate) const NAMES_UNFETCHED: &str = "vcs_store.names_unfetched";

/// A content repository `id`'s rebuild of `generation` must read from the region before its next record's replay begins
/// (A-724 piece 8c; A-722's record v4): the identity of that record's names, else its pack, when it is version 4 and
/// this node's content store does not hold it, with the shard asking and the node's shards; none otherwise (a replay
/// under way, a version-2 record, both held).
fn names_to_fetch(
  state: &ShardState,
  id: RepositoryId,
  generation: u64,
) -> Option<(u16, Vec<u16>, slates_vcs::ContentId)> {
  let (current, index) = state.vcs_stores.rebuild_turns.get(&id).copied()?;
  if current != generation || state.vcs_stores.git_replays.contains_key(&id) {
    return None;
  }
  let Some(RepositoryStore::Git(git)) = state.vcs_stores.entries.get(&id) else {
    return None;
  };
  let bytes = object_record(&state.db, &state.vcs_replica_records, id, index)?;
  let record = Record::decode(bytes, git.repository.format()).ok()?;
  let content = state.vcs_stores.content.as_ref();
  let identity = [record.named, record.packed]
    .into_iter()
    .flatten()
    .map(|(identity, _)| identity)
    .find(|identity| !content.is_some_and(|content| content.contains(identity)))?;
  Some((state.shard, state.shards.clone(), identity))
}

/// One turn of repository `id`'s rebuild of `generation`: its next record replayed, or, past the last or at a refusal,
/// the rebuild ended ([`rebuild_ended`]). Whether more turns remain; none for a rebuild ended or replaced.
fn rebuild_turn(state: &mut ShardState, id: RepositoryId, generation: u64) -> bool {
  let ns = state.config.step_quantum_ns();
  rebuild_turn_within(state, (id, generation), ns)
}

/// [`rebuild_turn`] held to `ns` of the shard's clock: a git record's replay takes a turn's units at least one
/// ([`git_replay`], A-722 part 4), any other record whole.
fn rebuild_turn_within(
  state: &mut ShardState,
  (id, generation): (RepositoryId, u64),
  ns: u64,
) -> bool {
  let Some((current, index)) = state.vcs_stores.rebuild_turns.get(&id).copied() else {
    return false;
  };
  if current != generation {
    return false;
  }
  let advanced = match record_turn(state, (id, index), ns) {
    Some(RecordTurn::More | RecordTurn::Wants) => return true,
    Some(RecordTurn::Replayed(outcome)) => replayed(state, id, outcome),
    None => false,
  };
  if advanced {
    state
      .vcs_stores
      .rebuild_turns
      .insert(id, (generation, index.saturating_add(1)));
    return true;
  }
  rebuild_ended(state, id);
  false
}

/// What a turn of a record's replay left.
enum RecordTurn {
  /// A git record's replay under way: more turns remain.
  More,
  /// A git record's replay under way, wanting its pack's next range read from the node's store
  /// ([`ReplayPack::wanted`], filled by its loop before the next turn).
  Wants,
  /// The record replayed, or refused.
  Replayed(Result<(), ReplayRefused>),
}

/// One turn of repository `id`'s record at `index`, held to `ns` of the shard's clock (A-722 part 4): a git record
/// carrying a pack replayed a turn's units by its [`git_replay::GitReplay`], begun at its first turn with the room its
/// bytes take lent, kept between turns; any other record replayed whole ([`replay_record`]). None when it has no record
/// there.
fn record_turn(
  state: &mut ShardState,
  (id, index): (RepositoryId, usize),
  ns: u64,
) -> Option<RecordTurn> {
  if matches!(
    state.vcs_stores.entries.get(&id),
    Some(RepositoryStore::Subversion(_))
  ) {
    return svn_record_turn(state, (id, index), ns);
  }
  let chunk = usize::try_from(state.config.archive_slice_bytes_within(ns)).unwrap_or(usize::MAX);
  let deadline_ns = slates_rt::futures::now_ns().saturating_add(ns);
  let under_way = state.vcs_stores.git_replays.remove(&id);
  let ShardState {
    db,
    store,
    vcs_stores,
    vcs_replica_records,
    ..
  } = &mut *state;
  let bytes = object_record(db, vcs_replica_records, id, index)?;
  let format = match vcs_stores.entries.get(&id) {
    Some(RepositoryStore::Git(git)) => Some(git.repository.format()),
    _ => None,
  };
  let stepped =
    under_way.is_some() || format.is_some_and(|format| git_replay::stepped(bytes, format));
  if !stepped {
    return replay_record(state, id, index).map(RecordTurn::Replayed);
  }
  let lent = if under_way.is_none() {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
  } else {
    0
  };
  lend(store, vcs_stores, lent);
  let turned = {
    let lent = Lent::new(&mut *store, vcs_stores);
    git_turn_in(lent.stores, id, bytes, under_way, (deadline_ns, chunk))
  };
  let chunk_bytes = u64::try_from(chunk).unwrap_or(u64::MAX);
  if !settle_in(store, vcs_stores) {
    state.count(CHARGE_SHORT, 1);
  }
  Some(match turned {
    Ok(git_replay::Stepped::More(replay)) => {
      state.vcs_stores.git_replays.insert(id, replay);
      RecordTurn::More
    }
    Ok(git_replay::Stepped::Wants(replay, offset)) => {
      state.vcs_stores.git_replays.insert(id, replay);
      if let Some(pack) = state.vcs_stores.replay_packs.get_mut(&id) {
        pack.wanted = Some((offset, offset.saturating_add(chunk_bytes)));
      }
      RecordTurn::Wants
    }
    Ok(git_replay::Stepped::Done) => {
      state.vcs_stores.replay_packs.remove(&id);
      RecordTurn::Replayed(Ok(()))
    }
    Err(refused) => {
      state.vcs_stores.replay_packs.remove(&id);
      RecordTurn::Replayed(Err(refused))
    }
  })
}

/// [`record_turn`]'s turn of a git record's replay over the stores: begun where none is `under_way`.
fn git_turn_in(
  stores: &mut VcsStores,
  id: RepositoryId,
  bytes: &[u8],
  under_way: Option<Box<git_replay::GitReplay>>,
  (deadline_ns, chunk): (u64, usize),
) -> Result<git_replay::Stepped, ReplayRefused> {
  let unheld = ReplayRefused::Git(GitRefused::NoStore);
  let content = stores.content.as_mut().ok_or(unheld.clone())?;
  let Some(RepositoryStore::Git(store)) = stores.entries.get_mut(&id) else {
    return Err(unheld);
  };
  let replay = match under_way {
    Some(replay) => replay,
    None => git_replay::GitReplay::begin(content, store.repository.format(), bytes)?,
  };
  let turn = git_replay::Turn { deadline_ns, chunk };
  let mut now = slates_rt::futures::now_ns;
  let pieces = stores.replay_packs.get(&id).map(|pack| &pack.pieces);
  replay.step((content, store), (turn, &mut now), pieces)
}

/// Counter: the turns a Subversion revision record's replay took (R4 of Ada's close list), each its rows' texts kept until
/// the turn's time ran, one row at least. Format: a counter name in the status report.
pub(crate) const SVN_REPLAY_TURNS: &str = "vcs_store.svn_replay_turns";

/// One turn of repository `id`'s Subversion record at `index`, held to `ns` of the shard's clock (R4: a recovery
/// replayed a revision's record whole, every text it brought deltified in one step): a revision's replay begun at its
/// first turn (`RevisionReplay`, checked, the room its bytes take lent), kept between turns, its rows' texts kept
/// until the turn's time runs, one row at least; any other record replayed whole ([`replay_record`]). None when it has no
/// record there.
fn svn_record_turn(
  state: &mut ShardState,
  (id, index): (RepositoryId, usize),
  ns: u64,
) -> Option<RecordTurn> {
  let deadline_ns = slates_rt::futures::now_ns().saturating_add(ns);
  let (pending, brought) = match state.vcs_stores.svn_replays.remove(&id) {
    Some(replay) => (SvnPending::UnderWay(replay), 0),
    None => {
      let bytes = match svn_fetched_record(state, id, index)? {
        Ok(bytes) => bytes,
        Err(refused) => return Some(RecordTurn::Replayed(Err(refused))),
      };
      let brought = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
      match SvnRecord::decode(&bytes) {
        Ok(SvnRecord::Revision(revision)) if svn_texts_inline(&revision) => {
          return Some(RecordTurn::Replayed(Err(ReplayRefused::SvnTextsInline)));
        }
        Ok(SvnRecord::Revision(revision)) => (SvnPending::Begin(revision), brought),
        _ => {
          let replayed = replay_bytes(state, id, &bytes);
          return Some(match replayed {
            Ok(()) if svn_more(state, id, index) => RecordTurn::More,
            replayed => RecordTurn::Replayed(replayed),
          });
        }
      }
    }
  };
  let ShardState {
    store, vcs_stores, ..
  } = &mut *state;
  lend(store, vcs_stores, brought);
  let room = vcs_stores.svn_unlent(id).map(|svn| {
    let entries = svn
      .records
      .as_ref()
      .map_or(0, |records| records.index().entries());
    svn_room(store, svn.charged, entries)
  });
  let stepped = {
    let lent = Lent::new(&mut *store, vcs_stores);
    svn_step_in(lent.stores, id, (pending, room), deadline_ns)
  };
  let mut whole = settle_in(store, vcs_stores);
  if let Some(svn) = vcs_stores.svn_unlent(id) {
    whole &= settle_records(store, svn);
  }
  if !whole {
    state.count(CHARGE_SHORT, 1);
  }
  state.count(SVN_REPLAY_TURNS, 1);
  Some(match stepped {
    // The changeset's next revision replays at the next turn (an import's batch, C2 stage C).
    Ok(None) if svn_more(state, id, index) => RecordTurn::More,
    Ok(None) => RecordTurn::Replayed(Ok(())),
    Ok(Some(replay)) => {
      state.vcs_stores.svn_replays.insert(id, replay);
      RecordTurn::More
    }
    Err(refused) => RecordTurn::Replayed(Err(refused)),
  })
}

/// A Subversion revision record's replay as a turn takes it up: to begin from its decoded revision, or under way.
enum SvnPending {
  /// The revision, to check and begin once the turn's room is set.
  Begin(slates_svn::commit::revision::Revision),
  /// Its replay under way.
  UnderWay(slates_svn::migration::RevisionReplay),
}

/// [`svn_record_turn`]'s steps over the stores, within `room` (set first, as [`replay_svn`] sets it before a record's
/// check): the replay while steps remain, none once the revision is whole.
fn svn_step_in(
  stores: &mut VcsStores,
  id: RepositoryId,
  (pending, room): (SvnPending, Option<SvnRoom>),
  deadline_ns: u64,
) -> Result<Option<slates_svn::migration::RevisionReplay>, ReplayRefused> {
  let Some(RepositoryStore::Subversion(store)) = stores.entries.get_mut(&id) else {
    return Err(ReplayRefused::Git(GitRefused::NoStore));
  };
  let records = store.records.as_mut().ok_or(ReplayRefused::SvnOrder)?;
  if let Some(room) = room {
    records.set_room(room);
  }
  let mut replay = match pending {
    SvnPending::UnderWay(replay) => replay,
    SvnPending::Begin(revision) => records
      .replay_revision(revision)
      .map_err(ReplayRefused::SvnStep)?,
  };
  loop {
    match records.replay_step(&mut replay) {
      Ok(Some(_)) => return Ok(None),
      Ok(None) if slates_rt::futures::now_ns() >= deadline_ns => return Ok(Some(replay)),
      Ok(None) => {}
      Err(refusal) => return Err(ReplayRefused::SvnStep(refusal)),
    }
  }
}

/// Gives back what repository `id`'s git record's replay under way holds, where one is: its rebuild ended or replaced.
fn abandon_git_replay(state: &mut ShardState, id: RepositoryId) {
  state.vcs_stores.replay_packs.remove(&id);
  let Some(replay) = state.vcs_stores.git_replays.remove(&id) else {
    return;
  };
  let given = {
    let lent = Lent::new(&mut state.store, &mut state.vcs_stores);
    lent
      .stores
      .content
      .as_mut()
      .map(|content| replay.abandon(content))
  };
  if !matches!(given, Some(Ok(()))) {
    state.count(RELEASE_REFUSED, 1);
  }
}

/// A git or Subversion rebuild's end: the store lent again (the landed packs its replay read whole owed their let-go,
/// [`put_changeset`], as a live commit owes one, to the repository's idle give-back), then each git green's map made
/// again in slices by its build (`paths::whole_build`), whose end makes any commit a submit owed of it.
fn rebuild_ended(state: &mut ShardState, id: RepositoryId) {
  state.vcs_stores.rebuild_turns.remove(&id);
  state.vcs_stores.rebuilding.remove(&id);
  if !matches!(state.vcs_stores.store(id), Some(RepositoryStore::Git(_))) {
    return;
  }
  let greens: Vec<DbVolumeId> = state
    .db
    .partition()
    .repositories()
    .members_of(id)
    .map(|member| member.green)
    .collect();
  for green in greens {
    let head = state.greens.get(&green).map(|engine| engine.head());
    if let Some(head) = head.filter(|head| *head > 0) {
      paths::whole_build::start_remade(state, id, green, head);
    }
  }
}

/// Runs repository `id`'s git or Subversion rebuild under way to its end in this step, then every map build: what a test
/// that makes a store again and reads it does, since a test's step runs no other task between its calls.
#[cfg(test)]
pub(crate) fn settle_rebuild(state: &mut ShardState, id: RepositoryId) {
  if let Some((generation, _)) = state.vcs_stores.rebuild_turns.get(&id).copied() {
    while rebuild_turn(state, id, generation) {}
  }
  paths::whole_build::settle(state);
}

/// Waits for repository `id`'s rebuild under way to end, its task reading each Subversion record back from the node's
/// store (C2), then runs every map build: what a test's history running as a task on the shard awaits once it
/// rebuilt a store.
#[cfg(test)]
pub(crate) async fn rebuilt(id: RepositoryId) {
  while crate::state::with_state(|state| state.vcs_stores.rebuild_turns.contains_key(&id))
    == Some(true)
  {
    slates_rt::futures::yield_now().await;
  }
  let _ = crate::state::with_state(paths::whole_build::settle);
}

/// One turn of repository `id`'s git or Subversion rebuild under way: whether more remain.
#[cfg(test)]
pub(crate) fn rebuild_turn_once(state: &mut ShardState, id: RepositoryId) -> bool {
  state
    .vcs_stores
    .rebuild_turns
    .get(&id)
    .copied()
    .is_some_and(|(generation, _)| rebuild_turn(state, id, generation))
}

/// One turn of repository `id`'s git or Subversion rebuild under way, held to `ns` of the shard's clock: whether more
/// remain.
#[cfg(test)]
pub(crate) fn rebuild_turn_once_within(state: &mut ShardState, id: RepositoryId, ns: u64) -> bool {
  state
    .vcs_stores
    .rebuild_turns
    .get(&id)
    .copied()
    .is_some_and(|(generation, _)| rebuild_turn_within(state, (id, generation), ns))
}

/// Repository `id`'s Mercurial index taken out of its store, still holding every content it names (A-729 part 2): its
/// records name contents by identity, never their bytes, so a rebuild that replays them must find them held, and this
/// holds them until the replay ends ([`release_aside`]). None for another tool's store, or none at all.
pub(crate) fn set_aside(
  state: &mut ShardState,
  id: RepositoryId,
) -> Option<slates_hg::index::HgIndex> {
  match state.vcs_stores.entries.get_mut(&id) {
    Some(RepositoryStore::Mercurial(store)) => Some(core::mem::replace(
      &mut store.index,
      slates_hg::index::HgIndex::new(),
    )),
    _ => None,
  }
}

/// Gives back an index [`set_aside`] kept, its holds released; a refused release counted.
pub(crate) fn release_aside(state: &mut ShardState, aside: Option<slates_hg::index::HgIndex>) {
  let Some(index) = aside else {
    return;
  };
  let released = within_budget(state, 0, |stores| {
    stores
      .content_mut()
      .map_or(Ok(()), |content| index.release(content))
  });
  if released.is_err() {
    state.count(RELEASE_REFUSED, 1);
  }
  settle(state);
}

/// What [`open_record`] made of record `index` before its units.
enum Opened {
  /// A run of segment changesets replayed whole: the next record is due.
  Ran,
  /// The replay ends here: refused, gone, or every record replayed.
  Stop,
  /// Its units are to be replayed (a sectioned record opened, or one held whole).
  Units,
}

/// Record `index` of repository `id` opened for [`replay_sliced`]: a run of segment changesets replayed whole (A-767 C1
/// step 3); or a record naming a changeset on the changeset log, its reference, the store and the window its payload is
/// read into opened as `sectioned` (A-767 C4, C1); or neither, its units replayed from the register.
async fn open_record(id: RepositoryId, index: usize, sectioned: &mut Option<Sectioned>) -> Opened {
  let run = crate::state::with_state(|state| hg_run(state, id, index)).flatten();
  if let Some(run) = run {
    return match rebuild_hg_run(id, run).await {
      Unit::Replayed => {
        if crate::state::with_state(|state| replayed(state, id, Ok(()))).unwrap_or(false) {
          Opened::Ran
        } else {
          Opened::Stop
        }
      }
      Unit::Refused(refused) => {
        crate::state::with_state(|state| {
          let _ = replayed(state, id, Err(refused));
        })
        .unwrap_or_default();
        Opened::Stop
      }
      Unit::More | Unit::Gone => Opened::Stop,
    };
  }
  let found = crate::state::with_state(|state| {
    hg_reference(state, id, index).map(|reference| (reference, state.vcs_disk.clone()))
  })
  .flatten();
  let Some((reference, disk)) = found else {
    return Opened::Units;
  };
  let Some(disk) = disk else {
    crate::state::with_state(|state| {
      let _ = replayed(state, id, Err(ReplayRefused::Unlanded));
    })
    .unwrap_or_default();
    return Opened::Stop;
  };
  crate::state::with_state(|state| state.vcs_stores.landed_changeset(id, reference.sequence));
  *sectioned = Some(Sectioned {
    record: reference.record(),
    window: slates_hg::framing::Window::new(reference.len),
    reference,
    disk,
  });
  Opened::Units
}

/// Repository `id`'s Mercurial records replayed into its store a step a turn, a yield between (A-732: [`rebuild`]'s
/// task); then the store lent again, its index's generation moved, so a push forked from the store before is re-based.
async fn replay_sliced(id: RepositoryId, aside: Option<slates_hg::index::HgIndex>) {
  let mut index = 0usize;
  let mut replay = None;
  // A record naming a changeset on the changeset log (A-767 C4): its record, its reference, the store and the window
  // its payload is read into a piece at a time as the replay wants it (A-767 C1).
  let mut sectioned: Option<Sectioned> = None;
  loop {
    if replay.is_none() && sectioned.is_none() {
      match open_record(id, index, &mut sectioned).await {
        Opened::Ran => {
          index = index.saturating_add(1);
          slates_rt::futures::yield_now().await;
          continue;
        }
        Opened::Stop => break,
        Opened::Units => {}
      }
    }
    let outcome = next_unit(id, index, &mut sectioned, &mut replay).await;
    if !unit_taken(id, outcome, (&mut sectioned, &mut index)) {
      break;
    }
    slates_rt::futures::yield_now().await;
  }
  crate::state::with_state(|state| {
    state.vcs_stores.rebuilding.remove(&id);
    replay_ended(state, id);
    state.vcs_stores.index_changed(id);
    release_aside(state, aside);
  })
  .unwrap_or_default();
}

/// [`replay_sliced`]'s next unit: of the changeset under way read from the changeset log, else of the register's record
/// at `index`.
async fn next_unit(
  id: RepositoryId,
  index: usize,
  sectioned: &mut Option<Sectioned>,
  replay: &mut Option<slates_hg::import::record::Replay>,
) -> Unit {
  match sectioned.as_mut() {
    Some(changeset) => sectioned_unit(id, changeset, replay).await,
    None => record_unit(id, index, replay).await,
  }
}

/// What a unit's `outcome` leaves [`replay_sliced`] to do: whether the rebuild goes on, a record replayed moving it to
/// the next (`index`), a refusal or a state gone ending it, either counted.
fn unit_taken(
  id: RepositoryId,
  outcome: Unit,
  (sectioned, index): (&mut Option<Sectioned>, &mut usize),
) -> bool {
  match outcome {
    Unit::More => true,
    Unit::Replayed => {
      *sectioned = None;
      let next = crate::state::with_state(|state| replayed(state, id, Ok(()))).unwrap_or(false);
      if next {
        *index = index.saturating_add(1);
      }
      next
    }
    Unit::Refused(refused) => {
      crate::state::with_state(|state| {
        let _ = replayed(state, id, Err(refused));
      })
      .unwrap_or_default();
      false
    }
    Unit::Gone => false,
  }
}

/// A changeset of the changeset log a rebuild is replaying (A-767 C4, C1).
struct Sectioned {
  /// Its `Record` section.
  record: Vec<u8>,
  /// Its reference, as the register's entry names it.
  reference: slates_hg::import::record::Reference,
  /// The node's store.
  disk: slates_store::owner::StoreHandle,
  /// Its payload's bytes as far as the replay has wanted them.
  window: slates_hg::framing::Window,
}

/// What one unit of a rebuild's replay came to.
enum Unit {
  /// More follows in the record or changeset under way.
  More,
  /// The record or changeset is replayed.
  Replayed,
  /// The replay is refused.
  Refused(ReplayRefused),
  /// The shard's state is gone.
  Gone,
}

/// One unit of a changeset's replay in a rebuild ([`hg_piece_step`]), its window filled from the store where the step
/// wants bytes.
async fn sectioned_unit(
  id: RepositoryId,
  changeset: &mut Sectioned,
  replay: &mut Option<slates_hg::import::record::Replay>,
) -> Unit {
  let Sectioned {
    record,
    reference,
    disk,
    window,
  } = changeset;
  let stepped = crate::state::with_state(|state| {
    let ns = state.config.step_quantum_ns();
    hg_piece_step(
      state,
      id,
      (record, window, reference.len),
      replay.take(),
      ns,
    )
  });
  match stepped {
    Some(Ok(PieceStep::More(more))) => {
      *replay = Some(more);
      Unit::More
    }
    Some(Ok(PieceStep::Wanted(more, wanted))) => {
      let room =
        crate::state::with_state(|state| crate::vcs_share::room(state, id).bytes).unwrap_or(0);
      if fill_window(disk, reference, window, (wanted, room))
        .await
        .is_none()
      {
        crate::state::with_state(|state| {
          let _ = with_released(state, more);
        })
        .unwrap_or_default();
        return Unit::Refused(ReplayRefused::Unlanded);
      }
      crate::state::with_state(|state| count_fill(state, window)).unwrap_or_default();
      *replay = Some(more);
      Unit::More
    }
    Some(Ok(PieceStep::Store(mut more))) => {
      let repository = u128::from_be_bytes(id.bytes);
      let answered = match more.store_wants() {
        Some(wants) => {
          let step = crate::state::with_state(|state| hg_view::text_bytes_a_step(state));
          match step {
            Some(step) => match hg_view::answer_wants_over(disk, repository, wants, step).await {
              Some(asks) => {
                crate::state::with_state(|state| {
                  state.count(hg_view::TEXT_REQUESTS, asks.requests);
                  state.count_max(hg_view::TEXT_COPIED_MOST_BYTES, asks.most_copied);
                })
                .unwrap_or_default();
                true
              }
              None => false,
            },
            None => false,
          }
        }
        None => false,
      };
      if !answered {
        crate::state::with_state(|state| {
          let _ = with_released(state, more);
        })
        .unwrap_or_default();
        return Unit::Refused(ReplayRefused::Unlanded);
      }
      *replay = Some(more);
      Unit::More
    }
    Some(Ok(PieceStep::Done)) => Unit::Replayed,
    Some(Err(refused)) => Unit::Refused(refused),
    None => Unit::Gone,
  }
}

/// One unit of a register-held record's replay in a rebuild ([`hg_record_step`]), an ask of the node's changeset store
/// answered after it ([`replay_answered`]).
async fn record_unit(
  id: RepositoryId,
  index: usize,
  replay: &mut Option<slates_hg::import::record::Replay>,
) -> Unit {
  let stepped = crate::state::with_state(|state| {
    let ns = state.config.step_quantum_ns();
    hg_record_step(state, id, index, replay.take(), ns)
  });
  match stepped.flatten() {
    Some(Ok(HgStep::Begun(begun) | HgStep::Stepped(Some(begun)))) => {
      *replay = Some(begun);
      Unit::More
    }
    Some(Ok(HgStep::Asked(mut more))) => {
      let Some((disk, step)) = crate::state::with_state(|state| {
        let step = hg_view::text_bytes_a_step(state);
        state.vcs_disk.clone().map(|disk| (disk, step))
      })
      .flatten() else {
        crate::state::with_state(|state| {
          let _ = with_released(state, more);
        })
        .unwrap_or_default();
        return Unit::Refused(ReplayRefused::Unlanded);
      };
      match replay_answered(&disk, id, (&mut more, step)).await {
        Some(asked) => {
          crate::state::with_state(|state| count_asked(state, asked)).unwrap_or_default();
          *replay = Some(more);
          Unit::More
        }
        None => {
          crate::state::with_state(|state| {
            let _ = with_released(state, more);
          })
          .unwrap_or_default();
          Unit::Refused(ReplayRefused::Unlanded)
        }
      }
    }
    Some(Ok(HgStep::Stepped(None))) => Unit::Replayed,
    Some(Err(refused)) => Unit::Refused(refused),
    None => Unit::Gone,
  }
}

/// Hands `read` the objects a green's owed push reads (P2, `crate::green_ready`): the store of the tool `repository` is
/// in, as a push's work is built from it, handed over rather than returned so a view borrowing the shard's state
/// outlives nothing. For git, the push's own view over an empty push (`PushedObjects`), which reads every object from
/// the repository's committed index once the push that brought them landed: the objects the eager create's build read
/// from the same index and the push's quarantine. For Mercurial, `layout`, the owed line's trees its materialization
/// laid out (`hg_push::owed_layout`, main's ruling (A) of 2026-11-26), over the repository's committed index and content
/// store (`hg_push::lend_owed`); none laid out, none lent. Its caller lends the stores room and the shard's chunk store
/// first (`vcs_store::with_room`), as a push's build has them: the pack's windows are read from that chunk store, and its
/// parses are admitted the lent room. None for another tool's repository, or a store not held here, whose owing green
/// answers its readers `ContentUnavailable`. Whether there were any.
pub(crate) fn with_owed_push_objects(
  state: &crate::state::ShardState,
  (repository, layout): (
    Option<RepositoryId>,
    Option<&mut slates_hg::push::tree::Layout>,
  ),
  read: &mut dyn FnMut(&dyn slates_merge::push::PushObjects),
) -> bool {
  let Some(repository) = repository else {
    return false;
  };
  if let Some((content, git)) = state.vcs_stores.git_ref(repository) {
    let empty = Push::new(git.repository.format());
    let objects = slates_git::store::views::PushedObjects::new(&git.repository, content, &empty);
    read(&objects);
    return true;
  }
  match layout {
    Some(layout) => crate::repository::hg_push::lend_owed(state, repository, layout, read),
    None => false,
  }
}

#[cfg(test)]
mod section_corruption_tests {
  use slates_rt::runtime::{LocalRuntime, RuntimeConfig};
  use slates_store::log::{Header, SectionKind, Tool};
  use slates_store::store::{LOG_FILE, PIECE_BYTES};

  use super::{ChangesetWanted, ReplayRefused, read_changeset, segment_record};

  /// Shape: one shard for async store section-corruption tests.
  fn runtime() -> LocalRuntime {
    LocalRuntime::new(&RuntimeConfig {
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

  /// Flips one bit at `offset` in `LOG_FILE` under `dir` using `DeviceFile` (zero `std::fs`).
  fn flip_log_byte(dir: &std::path::Path, offset: u64) {
    let log_file = hyper_block::file::DeviceFile::adopt(
      crate::test_store::root(dir).open_file(LOG_FILE).unwrap(),
      &dir.join(LOG_FILE),
      hyper_block::file::CachingRequest::Buffered,
      hyper_block::buf::Alignment::BYTE,
    )
    .unwrap();
    let mut byte = [0u8; 1];
    log_file.read_exact_at(&mut byte, offset).unwrap();
    byte[0] ^= 0x01;
    log_file.write_all_at(&byte, offset).unwrap();
    log_file.sync_data().unwrap();
  }

  /// Round-1 Item 4 (`[P3]`): Do: land a multi-piece (`> PIECE_BYTES`) Mercurial segment `Record`
  /// section, read it back via `vcs_store::segment_record`, stop the owner (checkpointing `rows`),
  /// flip 1 body byte past `PIECE_BYTES` in `changesets`, restart the owner, and call
  /// `segment_record`.
  /// Expect: exact bytes before the flip, and `None` after the flip (removing `crc.finish()` in
  /// `StoreHandle::read_section` turns this test red).
  #[test]
  fn multi_piece_hg_segment_record_corruption_refused_by_segment_record() {
    let mut store = crate::test_store::TestStore::start("hg-multi-record-crc");
    let repository = 42u128;
    let record_bytes: Vec<u8> = (0..(PIECE_BYTES + 1_024))
      .map(|at| u8::try_from((at * 23 + 11) % 251).unwrap())
      .collect();

    let sec_offset = {
      let handle = store.handle();
      let landing = record_bytes.clone();
      let expected = record_bytes.clone();
      runtime()
        .block_on(async move {
          handle
            .land(
              Header {
                tool: Tool::Mercurial,
                repository,
                sequence: 1,
                judged_over: 0,
                grant: handle.grant(),
                work: 0,
                time_ns: 1,
                sections: 0,
              },
              vec![(SectionKind::Record, landing)],
            )
            .await
            .unwrap();
          let got = segment_record(&handle, repository, 1).await;
          assert_eq!(got, Some(expected));
          let rows = handle.changesets(repository, 1, 1).await.unwrap();
          let sections = handle.sections(rows[0]).await.unwrap();
          assert!(sections[0].inline.is_none());
          sections[0].section.offset
        })
        .unwrap()
    };

    store.stop_owner();
    flip_log_byte(
      store.dir(),
      sec_offset + u64::try_from(PIECE_BYTES + 41).unwrap(),
    );
    store.restart_owner();

    let handle = store.handle();
    let after = runtime()
      .block_on(async move {
        let rows = handle.changesets(repository, 1, 1).await.unwrap();
        assert_eq!(
          rows.len(),
          1,
          "changeset row must still be indexed after restart"
        );
        let sections = handle.sections(rows[0]).await.unwrap();
        assert_eq!(sections.len(), 1);
        assert!(sections[0].inline.is_none());
        segment_record(&handle, repository, 1).await
      })
      .unwrap();
    assert_eq!(after, None);
  }

  /// Round-1 Item 4 (`[P3]`): Do: land a Git changeset carrying a multi-piece (`> PIECE_BYTES`)
  /// `Names` section and a `Payload` section, verify `vcs_store::read_changeset` succeeds before
  /// fault injection, stop the owner (checkpointing `rows`), flip 1 body byte inside `Names` past
  /// `PIECE_BYTES`, restart the owner, and call `read_changeset`.
  /// Expect: `Ok` with exact `Names` bytes before the flip, and `Err(ReplayRefused::Unlanded)`
  /// after the flip.
  #[test]
  fn multi_piece_git_names_section_corruption_refused_by_read_changeset() {
    let mut store = crate::test_store::TestStore::start("git-multi-names-crc");
    let repository = 99u128;
    let names_bytes: Vec<u8> = (0..(PIECE_BYTES + 2_048))
      .map(|at| u8::try_from((at * 31 + 7) % 251).unwrap())
      .collect();
    let pack_bytes = b"pack-payload-bytes".to_vec();
    let wanted = ChangesetWanted {
      repository,
      sequence: 1,
      named: (
        slates_vcs::ContentId::of(&names_bytes),
        u64::try_from(names_bytes.len()).unwrap(),
      ),
      packed: (
        slates_vcs::ContentId::of(&pack_bytes),
        u64::try_from(pack_bytes.len()).unwrap(),
      ),
      names_held: false,
      pack_held: false,
    };

    let names_offset = {
      let handle = store.handle();
      let landing_names = names_bytes.clone();
      let landing_pack = pack_bytes.clone();
      let expected_names = names_bytes.clone();
      let wanted_ok = wanted;
      runtime()
        .block_on(async move {
          handle
            .land(
              Header {
                tool: Tool::Git,
                repository,
                sequence: 1,
                judged_over: 0,
                grant: handle.grant(),
                work: 0,
                time_ns: 1,
                sections: 0,
              },
              vec![
                (SectionKind::Names, landing_names),
                (SectionKind::Payload, landing_pack),
              ],
            )
            .await
            .unwrap();
          let ok = read_changeset(&handle, &wanted_ok).await.unwrap();
          assert_eq!(ok.names, Some(expected_names));
          let rows = handle.changesets(repository, 1, 1).await.unwrap();
          let sections = handle.sections(rows[0]).await.unwrap();
          assert!(sections[0].inline.is_none());
          sections[0].section.offset
        })
        .unwrap()
    };

    store.stop_owner();
    flip_log_byte(
      store.dir(),
      names_offset + u64::try_from(PIECE_BYTES + 53).unwrap(),
    );
    store.restart_owner();

    let handle = store.handle();
    let after = runtime()
      .block_on(async move {
        let rows = handle.changesets(repository, 1, 1).await.unwrap();
        assert_eq!(
          rows.len(),
          1,
          "changeset row must still be indexed after restart"
        );
        let sections = handle.sections(rows[0]).await.unwrap();
        assert_eq!(sections.len(), 2);
        assert!(sections[0].inline.is_none());
        read_changeset(&handle, &wanted).await
      })
      .unwrap();
    assert!(matches!(after, Err(ReplayRefused::Unlanded)));
  }
}

#[cfg(test)]
mod w12c_r1_tests {
  use super::*;
  use slates_git::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  use slates_git::store::hook_view::Quantum;
  use slates_git::store::{Derived, GitNaming, Incoming, Push, StoreRefused};
  use slates_vcs::ContentStore;

  /// Builds a blob+tree+commit triple with optional parent commit.
  fn make_commit(label: &str, parent: Option<ObjectId>) -> (ObjectId, Vec<(Kind, Vec<u8>)>) {
    let blob = format!("blob-{label}\n").into_bytes();
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).expect("blob");
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 file.txt\0");
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).expect("tree");
    let mut commit = format!("tree {tree_id}\n");
    if let Some(p) = parent {
      commit.push_str(&format!("parent {p}\n"));
    }
    commit.push_str(&format!(
      "author Test <t@example.com> 1700000000 +0000\ncommitter Test <t@example.com> 1700000000 +0000\n\n{label}\n"
    ));
    let commit_bytes = commit.into_bytes();
    let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit_bytes).expect("commit");
    (
      commit_id,
      vec![
        (Kind::Blob, blob),
        (Kind::Tree, tree),
        (Kind::Commit, commit_bytes),
      ],
    )
  }

  /// Seals and stages `objects` into a `Push` against `store`.
  fn sealed_push_for(
    content: &mut ContentStore,
    store: &mut GitStore,
    objects: &[(Kind, Vec<u8>)],
  ) -> Push {
    let naming = GitNaming {
      format: ObjectFormat::Sha1,
    };
    let mut push = Push::new(ObjectFormat::Sha1);
    for (kind, bytes) in objects {
      push
        .admit::<_, Infallible>(
          content,
          &naming,
          Incoming {
            kind: *kind,
            claimed: None,
            content: bytes.as_slice(),
            depth: 0,
          },
        )
        .expect("admit object");
    }
    store.repository.seal(content, &mut push).expect("seal");
    store.repository.stage(content, &mut push).expect("stage");
    push
  }

  /// Derives `green` version `version` fully so subsequent fast-forwards produce `Reach::Grown`.
  fn derive_green_version(
    content: &mut ContentStore,
    store: &mut GitStore,
    green: u64,
    version: usize,
  ) {
    let mut clock = crate::git_push::ShardClock;
    let mut deriving = store.repository.deriving(green, version).expect("deriving");
    loop {
      let quantum = Quantum {
        clock: &mut clock,
        ns: u64::MAX,
      };
      match store
        .repository
        .derive_turn(content, &mut deriving, quantum)
        .expect("derive_turn")
      {
        Derived::More => {}
        Derived::Sets {
          green: g,
          version: v,
          sets,
        } => {
          store
            .repository
            .keep_derived(content, (g, v), &sets)
            .expect("keep_derived");
        }
        Derived::Done => break,
      }
    }
  }

  /// Asserts forged bases on fast-forward (`Grown`, `GrownUnwalked`), delete (`Emptied`), and
  /// `Unaligned` length mismatches are rejected by [`based_moves`].
  fn assert_forged_non_remade_and_unaligned(
    content: &ContentStore,
    store: &GitStore,
    push: &Push,
    (g_walked, g_deferred, g_del): (u64, u64, u64),
    c1: ObjectId,
  ) {
    let grown = store
      .repository
      .admit_for_replay(content, push, g_walked, Some(c1))
      .expect("grown");
    assert_eq!(
      based_moves(content, store, push, (vec![grown.clone()], &[])),
      Err(GitRefused::Unaligned)
    );
    assert_eq!(
      based_moves(content, store, push, (vec![grown.clone()], &[None, None])),
      Err(GitRefused::Unaligned)
    );
    assert_eq!(
      based_moves(
        content,
        store,
        push,
        (vec![grown.clone()], &[Some((g_deferred, 0))])
      ),
      Err(GitRefused::Store(StoreRefused::Base {
        green: g_deferred,
        version: 0,
      }))
    );
    assert!(based_moves(content, store, push, (vec![grown], &[None])).is_ok());

    let grown_unwalked = store
      .repository
      .admit_for_replay(content, push, g_deferred, Some(c1))
      .expect("grown_unwalked");
    assert_eq!(
      based_moves(
        content,
        store,
        push,
        (vec![grown_unwalked.clone()], &[Some((g_walked, 0))])
      ),
      Err(GitRefused::Store(StoreRefused::Base {
        green: g_walked,
        version: 0,
      }))
    );
    assert!(based_moves(content, store, push, (vec![grown_unwalked], &[None])).is_ok());

    let emptied = store
      .repository
      .admit_for_replay(content, push, g_del, None)
      .expect("emptied");
    assert_eq!(
      based_moves(
        content,
        store,
        push,
        (vec![emptied.clone()], &[Some((g_walked, 0))])
      ),
      Err(GitRefused::Store(StoreRefused::Base {
        green: g_walked,
        version: 0,
      }))
    );
    assert!(based_moves(content, store, push, (vec![emptied], &[None])).is_ok());
  }

  /// Asserts forward references (`j > i`), deleted prior moves (same-batch and committed),
  /// non-monotonic generations, and self-references are rejected, while valid `j < i` succeeds.
  fn assert_forged_order_and_deleted_prior(
    content: &mut ContentStore,
    store: &mut GitStore,
    push: &mut Push,
    g_del: u64,
    (c1, c2): (ObjectId, ObjectId),
  ) {
    let (g_new0, g_new1) = (40u64, 41u64);
    let m_c1 = store
      .repository
      .admit_for_replay(content, push, g_new0, Some(c1))
      .expect("m_c1");
    let m_c2 = store
      .repository
      .admit_for_replay(content, push, g_new1, Some(c2))
      .expect("m_c2");
    // Forward ref `j > i` even when target generation is higher than move 1's generation.
    let m_c2_first = store
      .repository
      .admit_for_replay(content, push, g_new0, Some(c2))
      .expect("m_c2_first");
    let m_c1_second = store
      .repository
      .admit_for_replay(content, push, g_new1, Some(c1))
      .expect("m_c1_second");
    assert_eq!(
      based_moves(
        content,
        store,
        push,
        (vec![m_c2_first, m_c1_second], &[Some((g_new1, 0)), None])
      ),
      Err(GitRefused::Store(StoreRefused::Base {
        green: g_new1,
        version: 0,
      }))
    );
    // Deleted prior move in the same batch (`g_del` moves to version 1 = None): must refuse!
    let del_move = store
      .repository
      .admit_for_replay(content, push, g_del, None)
      .expect("del_move");
    assert_eq!(
      based_moves(
        content,
        store,
        push,
        (
          vec![del_move.clone(), m_c1.clone()],
          &[None, Some((g_del, 1))]
        )
      ),
      Err(GitRefused::Store(StoreRefused::Base {
        green: g_del,
        version: 1,
      }))
    );
    // Valid intra-record base `j < i` succeeds and bumps `bases_found`.
    let before_bases = store.repository.counters().bases_found;
    let ok = based_moves(
      content,
      store,
      push,
      (vec![m_c1.clone(), m_c2], &[None, Some((g_new0, 0))]),
    )
    .expect("valid j < i base");
    assert_eq!(ok[1].base(), Some((g_new0, 0)));
    assert_eq!(store.repository.counters().bases_found, before_bases + 1);
    // Committed deleted version `(g_del, 1)` also refuses as a base.
    commit_moves(content, store, push, (&[del_move], &[(g_del, 1, None)])).expect("commit del");
    assert_eq!(
      based_moves(content, store, push, (vec![m_c1], &[Some((g_del, 1))])),
      Err(GitRefused::Store(StoreRefused::Base {
        green: g_del,
        version: 1,
      }))
    );
  }

  /// Wave 12-C R1 P3(d): forged `Record.bases` are rejected across `Unaligned` length mismatches,
  /// `Some` bases on fast-forward `Grown` / `GrownUnwalked` and delete `Emptied`, forward refs
  /// (`j > i`), and deleted prior moves (same-batch and committed).
  #[test]
  fn t_forged_record_bases_rejected() {
    let mut content = ContentStore::new(1 << 20, 4096).expect("content");
    let mut store = GitStore::new(ObjectFormat::Sha1);
    let (c0, objs0) = make_commit("c0", None);
    let (c1, objs1) = make_commit("c1", Some(c0));
    let (c2, objs2) = make_commit("c2", Some(c1));
    let (g_walked, g_deferred, g_del) = (10u64, 20u64, 30u64);

    let mut seed_push = sealed_push_for(&mut content, &mut store, &objs0);
    let seed_moves: Vec<Move> = [g_walked, g_deferred, g_del]
      .into_iter()
      .map(|g| {
        store
          .repository
          .admit(&content, &seed_push, g, Some(c0))
          .expect("seed admit")
      })
      .collect();
    let seed_keyed = [
      (g_walked, 0, Some(c0)),
      (g_deferred, 0, Some(c0)),
      (g_del, 0, Some(c0)),
    ];
    commit_moves(
      &mut content,
      &mut store,
      &mut seed_push,
      (&seed_moves, &seed_keyed),
    )
    .expect("seed commit");
    seed_push.abandon(&mut content).expect("abandon seed");
    // Derive g_walked so its fast-forward produces Reach::Grown; leave g_deferred unwalked for Reach::GrownUnwalked.
    derive_green_version(&mut content, &mut store, g_walked, 0);

    let mut next_objs = objs1;
    next_objs.extend(objs2);
    let mut push = sealed_push_for(&mut content, &mut store, &next_objs);
    assert_forged_non_remade_and_unaligned(
      &content,
      &store,
      &push,
      (g_walked, g_deferred, g_del),
      c1,
    );
    assert_forged_order_and_deleted_prior(&mut content, &mut store, &mut push, g_del, (c1, c2));
    push.abandon(&mut content).expect("abandon push");
  }
}
