//! An import's revisions staged in RAM and landed as one changeset, committed as one register entry (C2 stage C, the
//! records' side; main's rulings of 2026-11-21 01:02 and 08:17; the green's side is A-814's `crate::import_batch`).
//!
//! **Why.** An import landed each revision as its own changeset, one store flush and one register commit each:
//! git-2000's 2,001 revisions took 24.5 s against 8.2 s before the store (GAPS, "C2 stage C waits").
//!
//! **What.** A [`Staging`] holds the repository's landing turn for its life, so no other landing moves the records it
//! advances. Each revision ([`Staging::stage`]) arrives with its texts in the content store already, put by the import's
//! sink as the dump was read and named stored (`crate::vcs_store::svn_import::texts`; goal 93, P7 finding (2)), their
//! holds handed to the batch (`svn_commit::stage_texts`); its copies from older revisions planned (`super::restore`); it is checked and applied to
//! the records in RAM, and its increment, built against the batch's scratch member, staged there (`ImportBatch::stage`).
//! [`Staging::land`] lands one changeset: every text the batch put as its `Payload` with `Texts` rows, then one `Record`
//! section a revision in order. Then it commits every version and the changeset's reference as one register entry
//! (`ImportBatch::commit`), and gives the content store's holds back.
//!
//! **A refusal** before the entry ([`Staging::abandon`]) gives the batch's scratch member and the content store's holds
//! back and makes the records again from the changesets the register names (`crate::vcs_store::rebuild`). The batch's
//! revisions were never committed, never answered, and never visible: a Subversion repository serves no reads while it
//! imports. A crash before the entry leaves a changeset no entry names, which the next landing replaces at its sequence.
//!
//! **Bounded by the import's admission** (main's ruling of 08:17). The batch's increments' post-state bytes are charged
//! to the shard as the import's holding (`vcs_store::svn_import`), beside the texts the content store charges as it
//! takes them. A revision that the shard could not admit flushes the batch first. So under concurrency the batch
//! shrinks by itself, and a flush's cost amortizes over what memory allows. A changeset holds at most [`MAX_RECORDS`]
//! records. And a batch holds no more of its green's retention than the green may: a revision whose reservation would
//! take it past its room (`ImportBatch::room`) is handed to the next batch whole ([`Deferred`], [`Flush::Retention`]),
//! and one past the room alone is refused (A-892; main's red of 2026-11-23, the Studio's git-2000 import); and its
//! chain entries take no more of the partition's green chains than their room when it began
//! (`ImportBatch::chain_room`): a revision whose entry would take it past is handed to the next batch whole
//! ([`Flush::Chain`], A-895).

use slates_db::catalog::{Principal, RepositoryId, VolumeId as DbVolumeId};
use slates_svn::commit::revision::Revision;
use slates_svn::index::ContentIdentity;

use slates_merge::engine::Increment;
use slates_svn::migration::{CheckStep, Checked};

use super::{Building, Uncommitted, brought, green_of, grown, landing, restore};
use crate::import_batch::ImportBatch;
use crate::repository::push::EntryParts;
use crate::state::ShardState;

/// Format: the most records one changeset holds: the store's sections are counted in a `u16` (`slates_store::log`),
/// and a changeset that brings texts spends two on its `Payload` and `Texts`.
pub(crate) const MAX_RECORDS: usize = (u16::MAX as usize) - 2;

/// Counter: a batch landed because the next revision's charge would not be admitted. Format: a counter name.
pub(crate) const FLUSHED_ADMISSION: &str = "repository.svn_import.flushed_admission";
/// Counter: a batch landed at [`MAX_RECORDS`]. Format: a counter name.
pub(crate) const FLUSHED_SECTIONS: &str = "repository.svn_import.flushed_sections";
/// Counter: a batch landed because the next revision's reservation would take it past the green's retention room
/// (`ImportBatch::room`). Format: a counter name.
pub(crate) const FLUSHED_RETENTION: &str = "repository.svn_import.flushed_retention";
/// Counter: a batch landed because the next revision's chain entry would take it past its chains' room
/// (`ImportBatch::chain_room`, A-895). Format: a counter name.
pub(crate) const FLUSHED_CHAIN: &str = "repository.svn_import.flushed_chain";
/// Counter: a batch landed at the import's end, or before a record that moves no version. Format: a counter name.
pub(crate) const FLUSHED_END: &str = "repository.svn_import.flushed_end";
/// Counter: a batch landed to its end ([`Staging::land`]): what its stages' times below are summed over (main 01a20182's
/// ruling of 2026-11-25: where an import's per-batch time goes, before any pipelining). Format: a counter name.
pub(crate) const LAND_BATCHES: &str = "repository.svn_import.land_batches";
/// Counter: the nanoseconds batches' changesets took to land durable on the node's store (`landing::land_changeset`,
/// one flush each), summed. Format: a counter name.
pub(crate) const LAND_FLUSH_NS: &str = "repository.svn_import.land_flush_ns";
/// Counter: the nanoseconds batches' entries took to commit to the register (the reference admitted, the batch
/// committed), summed. Format: a counter name.
pub(crate) const LAND_COMMIT_NS: &str = "repository.svn_import.land_commit_ns";
/// Counter: the nanoseconds batches' versions took to apply to the green, a slice a turn (`apply_slices`), summed.
/// Format: a counter name.
pub(crate) const LAND_APPLY_NS: &str = "repository.svn_import.land_apply_ns";
/// Counter: the nanoseconds batches' tails took (`Staging::land_tail`: the green checkpointed and folded, its held table
/// followed, its texts given back and let go, its landing turn given back), summed. Format: a counter name.
pub(crate) const LAND_TAIL_NS: &str = "repository.svn_import.land_tail_ns";
/// Counter: a batch landed because the texts it carries and the next revision's would pass the batch's bound
/// ([`texts_bound`]; goal 93 P7, main 01a20182's ruling of 2026-11-24). Format: a counter name.
pub(crate) const FLUSHED_TEXTS: &str = "repository.svn_import.flushed_texts";

#[cfg(test)]
thread_local! {
  /// A test's import with no texts bound ([`Staging::due_before`] passes over [`Flush::Texts`]), as an import was before
  /// it: the oracle's other leg, the same repository made with a batch's texts unbounded.
  pub(crate) static TEXTS_UNBOUNDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Derived: the most bytes of texts a batch carries before it lands (goal 93 P7; main's rulings of 2026-11-24 and
/// 2026-11-25), rent or buy at the daemon's own exchange of memory against time:
///
/// `bound = clamp(F × M, U, max(U, R / 2))`
///
/// - `F`, the device's durable flush ([`durable_flush_ns`]): what landing a batch costs, the store's own `sync_data` as
///   each batch this shard lands durably took it (`slates_store::owner::take_landed_flush_ns`; the landing's await holds
///   the owner's queue and the writes before the flush, which would overstate it, main's ruling of 2026-11-25), the
///   least so far (w-svn's review). Until one has landed, unknown, and the bound is `U`.
/// - `M`, the machine's memcpy rate, bytes a second, the boot profile's figure as every derived value takes it
///   (`DaemonConfig::memcpy_bytes_per_second`; the profile prices a byte of RAM at the time it takes to move it,
///   `CodecPolicy::byte_worth_from_memcpy`). Holding `B` bytes of texts is worth `B / M` of time, so a batch grows while
///   holding its bytes costs less than the flush it saves: `B < F × M`. Its swing across samples is the profile's.
/// - `U`, the node's changeset store's own unit, one trunk node of its memtable (`vcs_store::hg_import::segment_bytes`:
///   the content plane's chunk times SplinterDB's fanout; 512 KiB at a 4 KiB page, 2 MiB at 16 KiB): the floor, P7's
///   bound before.
/// - `R`, the import's admitted room on its shard ([`import_room`]), halved: the next revision's texts are put before
///   the batch is judged, so an import holds up to twice its bound, which stays within the room (w-svn's review). Under
///   load it shrinks the bound toward `U`.
///
/// Per operation: it scales with the device's flush and copy, never with the history's length or the shard's free
/// memory alone. Measured at git-2000 on a MacBook (F 23.5 ms, M 13.27 GB/s): 312 MB, 2 batches against 180 at `U`,
/// 415 MB resident against 224 MB (debug; main's release rows in BENCHMARKS). One revision's texts past the bound stay one
/// revision, since a revision is staged whole; a batch's texts are given back only once it lands, and the next
/// revision's are put as the dump is read, so an import holds at most twice the larger of the bound and its largest
/// revision's texts.
pub(crate) fn texts_bound(state: &mut ShardState, repository: RepositoryId) -> TextsBound {
  let unit = u64::try_from(crate::vcs_store::hg_import::segment_bytes(state)).unwrap_or(u64::MAX);
  let room = import_room(state, repository);
  let flush_ns = durable_flush_ns();
  let memcpy = state.config.memcpy_bytes_per_second;
  let rent_or_buy = flush_ns.map_or(unit, |flush_ns| {
    u64::try_from(u128::from(flush_ns).saturating_mul(u128::from(memcpy)) / NANOS_A_SECOND)
      .unwrap_or(u64::MAX)
  });
  let bytes = rent_or_buy.clamp(unit, (room / 2).max(unit));
  #[cfg(test)]
  let bytes = TEXTS_BOUND.with(std::cell::Cell::get).unwrap_or(bytes);
  TextsBound {
    bytes,
    flush_ns,
    memcpy,
    unit,
    room,
  }
}

/// Format: nanoseconds in a second, for a rate in bytes a second.
const NANOS_A_SECOND: u128 = 1_000_000_000;

/// A batch's texts bound ([`texts_bound`]) with the inputs it was derived from, logged once an import ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TextsBound {
  /// The bound, bytes of texts.
  pub(crate) bytes: u64,
  /// The device's durable flush, nanoseconds; none before this shard landed a batch.
  pub(crate) flush_ns: Option<u64>,
  /// The boot profile's memcpy rate, bytes a second.
  pub(crate) memcpy: u64,
  /// The changeset store's unit, the floor.
  pub(crate) unit: u64,
  /// The import's admitted room, whose half is the cap.
  pub(crate) room: u64,
}

impl std::fmt::Display for TextsBound {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self.flush_ns {
      Some(flush_ns) => write!(
        f,
        "{} B (a durable flush {flush_ns} ns x memcpy {} B/s, within the unit {} B and half the room {} B)",
        self.bytes, self.memcpy, self.unit, self.room
      ),
      None => write!(
        f,
        "{} B (the unit {} B: no durable flush measured yet; memcpy {} B/s, room {} B)",
        self.bytes, self.unit, self.memcpy, self.room
      ),
    }
  }
}

std::thread_local! {
  /// The device's durable flush as this shard measured it ([`durable_flush_ns`]): the least of its batches' changesets
  /// written and flushed on the node's store.
  static DURABLE_FLUSH_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The device's durable flush, nanoseconds ([`texts_bound`]'s `F`): the least the store's own flush took for a batch
/// this shard landed; none before it has.
pub(crate) fn durable_flush_ns() -> Option<u64> {
  #[cfg(test)]
  if let Some(forced) = FLUSH_NS.with(std::cell::Cell::get) {
    return Some(forced);
  }
  DURABLE_FLUSH_NS.with(std::cell::Cell::get)
}

/// Test support: forgets the device's flush this shard measured, and the last landing's await, so a test reads its own
/// batch's.
#[cfg(test)]
pub(crate) fn forget_durable_flush() {
  DURABLE_FLUSH_NS.with(|measured| measured.set(None));
  LANDING_AWAITED_NS.with(|awaited| awaited.set(None));
}

#[cfg(test)]
thread_local! {
  /// Test support: the last batch's changeset landing as its task awaited it, set as its flush is taken for `F`.
  pub(crate) static LANDING_AWAITED_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Records `flush_ns`, the store's flush of a batch's changeset, as the device's where it is the least this shard met.
fn flushed_in(flush_ns: u64) {
  DURABLE_FLUSH_NS.with(|measured| {
    let least = measured
      .get()
      .map_or(flush_ns, |least| least.min(flush_ns))
      .max(1);
    measured.set(Some(least));
  });
}

/// The room repository `repository`'s import is admitted on its shard now (`vcs_share::room`): alone there, what the
/// shard admits; beside other works, its claim's share of the shard's capacity as the room divides it.
fn import_room(state: &mut ShardState, repository: RepositoryId) -> u64 {
  #[cfg(test)]
  if let Some(room) = IMPORT_ROOM.with(std::cell::Cell::get) {
    return room;
  }
  crate::vcs_share::room(state, repository).bytes
}

#[cfg(test)]
thread_local! {
  /// A test's admitted room for an import in place of the shard's ([`import_room`]): a cut import's batches at a room
  /// it chooses, as a loaded shard's would be.
  pub(crate) static IMPORT_ROOM: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
  /// A test's durable flush in place of the device's ([`durable_flush_ns`]): the bound's `F` at a figure it chooses.
  pub(crate) static FLUSH_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
  /// A test's texts bound in place of the derived one ([`texts_bound`]): another host's, whose page, and so whose
  /// changeset store's unit, differs from this one's (a Linux runner's 4 KiB page makes it 512 KiB, a Mac's 16 KiB 2 MiB).
  pub(crate) static TEXTS_BOUND: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
  /// A test's import admission (main's oracle of 2026-11-21 08:17): what the shard would admit the import, less what its
  /// batch holds (its texts and its increments' post-state), where it is smaller than the shard's own. The shard's room
  /// in a test process is shared by every test's daemon, so a tight room made by withholding capacity moved under the
  /// import; this one does not. [`Staging::due_before`] reads it.
  pub(crate) static ADMISSION_CAP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
  /// A test's kill of a batch's landing once its changeset is durable on the node's store and before its entry is
  /// appended (A-760's crash oracle, main 01a20182's ruling of 2026-11-22 ~11:35): nothing after it runs, as after a
  /// `kill -9`; it clears itself as it fires.
  pub(crate) static KILL_BEFORE_ENTRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
  /// A test's kill of a batch's landing after this many slices of its recorded apply (the sliced commit's crash test):
  /// nothing after it runs, as after a `kill -9`; it clears itself as it fires.
  pub(crate) static KILL_AT_COMMIT_SLICE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The kill [`KILL_BEFORE_ENTRY`] sets, at its point in [`Staging::land`]: where set, it clears itself and never
/// returns.
#[cfg(test)]
async fn kill_before_entry_where_set() {
  if KILL_BEFORE_ENTRY.with(std::cell::Cell::get) {
    KILL_BEFORE_ENTRY.with(|kill| kill.set(false));
    // A kill: nothing after it runs, as after a `kill -9` between the changeset and its entry.
    std::future::pending::<()>().await;
  }
}

/// Counter: the bytes of the content arena's resident free pages an import's batches gave back past their bound
/// ([`give_back_past`]). Format: a counter name in the status report.
pub(crate) const PURGED_PAST_BOUND: &str = "repository.svn_import.purged_past_bound_bytes";
/// Counter: the bytes of free runs an import's give-back walked and kept resident, each shorter than the discard size
/// ([`give_back_past`]; the arena counts them out of its resident free bytes though their pages stay). Format: a counter
/// name in the status report.
pub(crate) const PURGE_KEPT_SHORT: &str = "repository.svn_import.purged_kept_short_bytes";

/// Runs `step` a slice a step, yielding between slices, until it answers that it is done: each slice within the shard's
/// budget, as the step bounds itself. Its last slice yields too, so what the caller runs next begins a step of its own
/// ([`super::section_yield`], A-920 7c). None where the shard's state is gone.
async fn until_done(mut step: impl FnMut(&mut ShardState) -> bool) -> Option<()> {
  while !crate::state::with_state(|state| step_off_cpu_kept(state, &mut step))? {
    slates_rt::futures::yield_now().await;
  }
  super::section_yield().await
}

/// One step of a landing's section, its time off its thread's CPU kept the most of ([`LANDING_OFF_CPU_MOST_NS`]), and in
/// tests whether the allocator handed pages back to the system during it (the test-only module `returned`). Release
/// probe 18 read copy's prepare at 2.0 ms of wall on 47 µs of CPU; debug logs put it in steps where one free returned
/// about 40 MB of pages (1.7-2.5 ms off the CPU; main's ruling of 2026-11-27 20:31). Whether the section is done.
fn step_off_cpu_kept<R>(state: &mut ShardState, step: impl FnOnce(&mut ShardState) -> R) -> R {
  #[cfg(test)]
  let footprint = slates_machine::facts::Facts::footprint_now();
  let (began, cpu) = (slates_rt::futures::now_ns(), thread_cpu_ns());
  let out = step(state);
  let wall = slates_rt::futures::now_ns().saturating_sub(began);
  let off = wall.saturating_sub(thread_cpu_ns().saturating_sub(cpu));
  if off
    > state
      .refusals
      .get(LANDING_OFF_CPU_MOST_NS)
      .copied()
      .unwrap_or(0)
  {
    state.refusals.insert(LANDING_OFF_CPU_MOST_NS, off);
    #[cfg(test)]
    returned::slowest(footprint, off);
  }
  #[cfg(test)]
  returned::step(footprint, off);
  out
}

/// Runs `step` on the shard state while updating [`LANDING_OFF_CPU_MOST_NS`] and test footprint
/// accounting ([`step_off_cpu_kept`]).
fn with_state_off_cpu<R>(step: impl FnOnce(&mut ShardState) -> R) -> Option<R> {
  crate::state::with_state(|state| step_off_cpu_kept(state, step))
}

/// Whether the allocator handed pages back to the system during a landing's steps (main's order of 2026-11-27 20:19,
/// which told the page return from a wait on the allocator's lock): each step whose process footprint fell (`Facts::footprint_now`, macOS's `phys_footprint`), how many and
/// their time off the CPU, and how far it fell in the step that spent the most off its CPU. Tests only: two reads of
/// the footprint a step, for the measurement.
#[cfg(test)]
pub(crate) mod returned {
  use std::cell::Cell;

  /// What the calling thread's landing steps saw of pages handed back ([`taken`]).
  #[derive(Clone, Copy, Debug, Default)]
  pub(crate) struct Returned {
    /// The steps the process footprint fell in.
    pub(crate) steps: u64,
    /// Their time off the CPU, nanoseconds.
    pub(crate) off_ns: u64,
    /// The bytes the footprint fell in all.
    pub(crate) bytes: u64,
    /// How far it fell in the step that spent the most off its CPU, and that step's off-CPU time.
    pub(crate) slowest: (u64, u64),
    /// The frees of `crate::counting::LARGE_BYTES` or more the landings' prepare steps made on the thread (A-920: none,
    /// since the increment buffer is kept and reserved once).
    pub(crate) prepare_large_frees: u64,
    /// The frees of `crate::counting::LARGE_BYTES` or more an import batch's measure steps made on the thread (A-920:
    /// none, since the commit's state goes to the reaper whole).
    pub(crate) measure_large_frees: u64,
    /// The frees of `crate::counting::LARGE_BYTES` or more a landing's apply made on the thread letting a version's run
    /// and step go (A-920: none, since they go to the reaper whole).
    pub(crate) apply_large_frees: u64,
    /// The most resident free bytes the arena held right after a publication's release was given back
    /// (`give_back_released`), whichever publication made it.
    pub(crate) most_after_release: u64,
  }

  std::thread_local! {
    static RETURNED: Cell<Returned> = const {
      Cell::new(Returned {
        steps: 0,
        off_ns: 0,
        bytes: 0,
        slowest: (0, 0),
        prepare_large_frees: 0,
        measure_large_frees: 0,
        apply_large_frees: 0,
        most_after_release: 0,
      })
    };
  }

  /// A publication's release given back, leaving `resident_free` bytes resident and free in the arena.
  pub(super) fn released(resident_free: usize) {
    RETURNED.with(|kept| {
      let mut now = kept.get();
      now.most_after_release = now
        .most_after_release
        .max(u64::try_from(resident_free).unwrap_or(u64::MAX));
      kept.set(now);
    });
  }

  /// The most resident free bytes after a release so far, cleared: what a test reads from the point it begins to look.
  pub(crate) fn take_most_after_release() -> u64 {
    RETURNED.with(|kept| {
      let mut now = kept.get();
      let most = core::mem::take(&mut now.most_after_release);
      kept.set(now);
      most
    })
  }

  /// A landing's apply that made `large` frees of `crate::counting::LARGE_BYTES` or more letting a version's run and step
  /// go.
  pub(crate) fn let_go(large: u64) {
    RETURNED.with(|kept| {
      let mut now = kept.get();
      now.apply_large_frees = now.apply_large_frees.saturating_add(large);
      kept.set(now);
    });
  }

  /// An import batch's measure step that made `large` frees of `crate::counting::LARGE_BYTES` or more.
  pub(crate) fn measured(large: u64) {
    RETURNED.with(|kept| {
      let mut now = kept.get();
      now.measure_large_frees = now.measure_large_frees.saturating_add(large);
      kept.set(now);
    });
  }

  /// A prepare step that made `large` frees of `crate::counting::LARGE_BYTES` or more.
  pub(super) fn prepared(large: u64) {
    RETURNED.with(|kept| {
      let mut now = kept.get();
      now.prepare_large_frees = now.prepare_large_frees.saturating_add(large);
      kept.set(now);
    });
  }

  /// How far the footprint read before a step as `before` has fallen now.
  fn fallen(before: Option<u64>) -> u64 {
    match (before, slates_machine::facts::Facts::footprint_now()) {
      (Some(before), Some(now)) => before.saturating_sub(now),
      _ => 0,
    }
  }

  /// A step that spent `off` nanoseconds off its CPU, the footprint `before` it.
  pub(super) fn step(before: Option<u64>, off: u64) {
    let fell = fallen(before);
    if fell == 0 {
      return;
    }
    RETURNED.with(|kept| {
      let mut now = kept.get();
      now.steps = now.steps.saturating_add(1);
      now.off_ns = now.off_ns.saturating_add(off);
      now.bytes = now.bytes.saturating_add(fell);
      kept.set(now);
    });
  }

  /// The step that spent the most off its CPU so far, `off`, the footprint `before` it.
  pub(super) fn slowest(before: Option<u64>, off: u64) {
    let fell = fallen(before);
    RETURNED.with(|kept| {
      let mut now = kept.get();
      now.slowest = (fell, off);
      kept.set(now);
    });
  }

  /// What the calling thread's landing steps saw so far, cleared.
  pub(crate) fn taken() -> Returned {
    RETURNED.with(|kept| kept.replace(Returned::default()))
  }
}

/// The calling thread's CPU time, nanoseconds; zero where the platform reads none.
fn thread_cpu_ns() -> u64 {
  slates_rt::registry::calling_thread_cpu().map_or(0, |reading| reading.spent_ns)
}

/// Gauge: the most nanoseconds one landing's step spent off its thread's CPU, whatever held it
/// ([`step_off_cpu_kept`]): the measure of the allocator's page return inside a step (main's ruling of 2026-11-27
/// 20:31), held to 84a's bar by the wide copy test. Format: a counter name in the daemon's status report.
pub(crate) const LANDING_OFF_CPU_MOST_NS: &str = "repository.svn_import.landing_off_cpu_most_ns";

/// Unpins `texts` from `at`, a text a unit, until the shard's clock passes `deadline_ns`, at least one: whether every one
/// is ([`Staging::land`]).
fn unpin_some(
  state: &mut ShardState,
  texts: &[ContentIdentity],
  (at, deadline_ns): (&mut usize, u64),
) -> bool {
  while let Some(text) = texts.get(*at) {
    *at = at.saturating_add(1);
    crate::vcs_store::name_holds::unpin_texts(state, core::slice::from_ref(text));
    if slates_rt::futures::now_ns() >= deadline_ns {
      break;
    }
  }
  *at >= texts.len()
}

/// Steps `release`, a retired scratch member's in `lineage`, until the shard's clock passes `deadline_ns`, at least one
/// unit: whether it is done ([`Staging::land`]); a lineage gone is done. What the units free is moved into `reaped`, for
/// the daemon's reaper, never dropped on the shard (A-920, main's ruling after release probe 17: one free among them
/// paid the allocator's return of a batch of pages, 1.2-1.3 ms of system time in release).
fn released_some(
  state: &mut ShardState,
  (lineage, release): (RepositoryId, &mut slates_merge::engine::Release),
  (reaped, deadline_ns): (&mut slates_merge::reaped::Reaped, u64),
) -> bool {
  loop {
    #[cfg(test)]
    let began = crate::vcs_store::svn_import::phase::release_unit_begun();
    let stepped = state.greens.release_step(lineage, release, reaped);
    // Each unit timed by the wall and the thread's CPU, the longest printed by the wide tests (A-920, main's order
    // after release probe 15: the release led copy's longest poll at 1.6 ms with no unit past 150 µs in debug).
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::release_unit(began);
    match stepped {
      Ok(true) => {}
      Ok(false) | Err(_) => return true,
    }
    if slates_rt::futures::now_ns() >= deadline_ns {
      return false;
    }
  }
}

/// A batch's versions being made ready for the register's op ([`Staging::prepared`]): the green's head they follow, the
/// versions ready so far, and where the next stands.
struct Preparing {
  head: u64,
  ready: Vec<crate::repository::push::Prepared>,
  phase: PreparePhase,
}

/// The buffer a shard's landings encode their versions' increments into ([`Staging::prepared`]), kept between them
/// (A-920, main's ruling of 2026-11-28 01:38 and its conditions of 01:46).
///
/// **Why.** Each version's increment was encoded into a buffer of its own that doubled as it went, and was dropped
/// once its hold had copied it: one import's 1,250,037-byte increment freed 64 KiB, 128 KiB, 256 KiB, 512 KiB and 1 MiB
/// as it grew, then its 2 MiB buffer, all on the shard. The 512 KiB one was freed inside the landing step whose
/// footprint fell 29.8 MB, 1.19 ms off its CPU (debug, the wide move import): one large free paying the allocator's
/// return of pages the shard had freed before. So the encoding is measured and its buffer reserved once at its exact
/// length (`slates_merge::engine::IncrementEncoding`), into the buffer the shard keeps.
///
/// **What.** A landing takes the kept buffer ([`IncrementBuffer::take`]) and writes into it when its room holds the
/// increment; otherwise the encoding makes one of the increment's exact length and the smaller one goes to the reaper
/// ([`IncrementBuffer::began`]). Given back emptied once its hold has copied it ([`IncrementBuffer::give_back`]), the
/// larger of it and any buffer kept meanwhile is kept, so the kept room is the largest increment the shard encoded,
/// and no buffer the landing let go is freed on the shard. An entry's index (a word a path and a word an op) is laid out
/// in a second kept room the same way, by a landing's entry and an import batch's measure in turn: it had been an
/// ordered map of each path's name to a list of its ops, 19,499 heap blocks freed in the step a 9,000-file entry ended in
/// (debug; `slates_merge::chain_entry::DeclaredIndex`). [`INCREMENT_BUFFER_REUSED`] and [`INCREMENT_BUFFER_MADE`]
/// count which way each encoding went, [`ENTRY_INDEX_REUSED`] and [`ENTRY_INDEX_MADE`] each index, so a reuse path that
/// never runs cannot pass for one that does.
///
/// **Its bound and charge.** The kept room is at most the partition's green-chain byte cap
/// (`merge_service::rejected_cache_budget`), the one merge byte bound: an increment's encoding is a chain entry's, and a
/// buffer past the cap is let go, not kept. While kept it is charged to the shard's budget as retention (the A-16
/// ledger's retention line, `slates_mem::budget::ShardBudget::charge_retention`), exactly its room; a landing that takes it credits the
/// charge back, the buffer then the landing's working memory as the buffer it replaces was. A charge refused lets the
/// buffer go to the reaper, counted ([`INCREMENT_BUFFER_LET_GO`]).
#[derive(Debug, Default)]
pub(crate) struct IncrementBuffer {
  /// The increment's encoding's buffer.
  bytes: Kept<u8>,
  /// The room an entry's index is laid out in (`slates_merge::chain_entry::DeclaredIndex`, A-920: no allocation a
  /// path), which a landing's entry and an import batch's measure take in turn: a word a path and a word an op.
  index: Kept<u32>,
}

/// One of the shard's kept buffers ([`IncrementBuffer`]): the buffer while nobody has it, and its charge.
#[derive(Debug)]
pub(crate) struct Kept<T> {
  /// The buffer, while no landing has it.
  kept: Option<Vec<T>>,
  /// The bytes charged to the shard's budget for it: its room while kept, else nothing.
  charged: u64,
}

// By hand: a derived `Default` would ask it of `T`.
impl<T> Default for Kept<T> {
  fn default() -> Self {
    Kept {
      kept: None,
      charged: 0,
    }
  }
}

/// What a kept buffer holds: its slot on the shard and its counters ([`IncrementBuffer`]).
pub(crate) trait KeptItem: Sized + Send + 'static {
  /// Counter: a use found the kept buffer with its room.
  const REUSED: &'static str;
  /// Counter: a use made a buffer of its exact length, none kept or the kept one too small.
  const MADE: &'static str;
  /// Counter: a buffer not kept, past the bound or its charge refused, sent to the reaper.
  const LET_GO: &'static str;
  /// The shard's buffer of these items.
  fn kept(state: &mut ShardState) -> &mut Kept<Self>;
}

impl KeptItem for u8 {
  const REUSED: &'static str = INCREMENT_BUFFER_REUSED;
  const MADE: &'static str = INCREMENT_BUFFER_MADE;
  const LET_GO: &'static str = INCREMENT_BUFFER_LET_GO;
  fn kept(state: &mut ShardState) -> &mut Kept<u8> {
    &mut state.increment_buffer.bytes
  }
}

impl KeptItem for u32 {
  const REUSED: &'static str = ENTRY_INDEX_REUSED;
  const MADE: &'static str = ENTRY_INDEX_MADE;
  const LET_GO: &'static str = ENTRY_INDEX_LET_GO;
  fn kept(state: &mut ShardState) -> &mut Kept<u32> {
    &mut state.increment_buffer.index
  }
}

impl IncrementBuffer {
  /// The kept buffer of `T`, its charge credited back; an empty one when none is kept (another use has it, or none
  /// was).
  pub(crate) fn take<T: KeptItem>(state: &mut ShardState) -> Vec<T> {
    let slot = T::kept(state);
    let Some(buffer) = slot.kept.take() else {
      return Vec::new();
    };
    let charged = core::mem::take(&mut slot.charged);
    state.store.budget.credit_retention(charged);
    buffer
  }

  /// A use begun in a buffer of `room` items has ended, setting `outgrown` aside where that buffer was too small:
  /// counted as reusing it, or as having made one of its exact length (none kept, or the kept one too small, which goes
  /// to the reaper).
  pub(crate) fn began<T: KeptItem>(state: &mut ShardState, outgrown: Option<Vec<T>>, room: usize) {
    let mut reaped = slates_merge::reaped::Reaped::default();
    Self::began_into(state, outgrown, room, &mut reaped);
    crate::reaper::reap(reaped);
  }

  /// [`Self::began`] collecting any `outgrown` buffer into a caller-managed `reaped` batch so one
  /// wave submits a single reaper send instead of overflowing `queue_bound(shards)`.
  fn began_into<T: KeptItem>(
    state: &mut ShardState,
    outgrown: Option<Vec<T>>,
    room: usize,
    reaped: &mut slates_merge::reaped::Reaped,
  ) {
    match outgrown {
      Some(outgrown) => {
        push_reaped(reaped, outgrown);
        state.count(T::MADE, 1);
      }
      None if room == 0 => state.count(T::MADE, 1),
      None => state.count(T::REUSED, 1),
    }
  }

  /// `buffer` given back emptied, its use ended: kept when it is larger than the buffer kept now, within the bound
  /// and charged (the smaller of the two let go to the reaper); else let go itself.
  pub(crate) fn give_back<T: KeptItem>(state: &mut ShardState, buffer: Vec<T>) {
    let mut reaped = slates_merge::reaped::Reaped::default();
    Self::give_back_into(state, buffer, &mut reaped);
    crate::reaper::reap(reaped);
  }

  /// [`Self::give_back`] collecting any unkept or displaced buffer into `reaped` for one batched
  /// reaper send per wave.
  fn give_back_into<T: KeptItem>(
    state: &mut ShardState,
    mut buffer: Vec<T>,
    reaped: &mut slates_merge::reaped::Reaped,
  ) {
    buffer.clear();
    let kept_room = T::kept(state).kept.as_ref().map_or(0, Vec::capacity);
    if buffer.capacity() <= kept_room {
      push_reaped(reaped, buffer);
      return;
    }
    let room = u64::try_from(buffer.capacity().saturating_mul(size_of::<T>())).unwrap_or(u64::MAX);
    let bound =
      u64::try_from(crate::merge_service::rejected_cache_budget(state)).unwrap_or(u64::MAX);
    if !charged_within(state, room, bound) {
      state.count(T::LET_GO, 1);
      push_reaped(reaped, buffer);
      return;
    }
    let slot = T::kept(state);
    let earlier = core::mem::replace(&mut slot.charged, room);
    let smaller = slot.kept.replace(buffer);
    state.store.budget.credit_retention(earlier);
    if let Some(smaller) = smaller {
      push_reaped(reaped, smaller);
    }
  }
}

/// Whether `room` bytes, at most `bound`, were charged to the shard's budget as retention ([`IncrementBuffer`]'s "Its
/// bound and charge"): refused, nothing charged, past the bound or past what the budget admits.
fn charged_within(state: &mut ShardState, room: u64, bound: u64) -> bool {
  if room > bound {
    return false;
  }
  state.store.make_room(room);
  state.store.budget.charge_retention(room).is_ok()
}

/// Adds `buffer` to `reaped` when it owns heap capacity, so it frees on the reaper thread.
fn push_reaped<T: Send + 'static>(reaped: &mut slates_merge::reaped::Reaped, buffer: Vec<T>) {
  if buffer.capacity() == 0 {
    return;
  }
  reaped.whole(Box::new(buffer));
}

/// `buffer` sent to the daemon's reaper to be freed there, never on the shard ([`IncrementBuffer`]).
fn let_go<T: Send + 'static>(buffer: Vec<T>) {
  if buffer.capacity() == 0 {
    return;
  }
  let mut reaped = slates_merge::reaped::Reaped::default();
  push_reaped(&mut reaped, buffer);
  crate::reaper::reap(reaped);
}

/// Where the next version of a [`Preparing`] stands.
enum PreparePhase {
  /// Its increment's encoding not begun: it begins in the shard's kept buffer ([`IncrementBuffer`]).
  Begin,
  /// Its increment being encoded, and the room of the buffer it began in.
  Encoding(slates_merge::engine::IncrementEncoding, usize),
  /// Its increment's encoding being held.
  Holding(Vec<u8>, crate::merge_service::IncrementHold),
  /// Its chain entry being encoded, its increment held, and the room of the index room it began in.
  Entry(
    crate::merge_service::HeldIncrement,
    slates_merge::chain_entry::Encoding,
    usize,
  ),
}

/// [`Staging::prepared`]'s units until the shard's clock passes `deadline_ns`, at least one: whether every version of
/// `batch` is ready; what a hold was refused.
fn prepare_some(
  state: &mut ShardState,
  (batch, green): (&ImportBatch, DbVolumeId),
  preparing: &mut Preparing,
  deadline_ns: u64,
) -> Result<bool, slates_ipc::protocol::Refusal> {
  let mut spent = || slates_rt::futures::now_ns() >= deadline_ns;
  loop {
    let index = preparing.ready.len();
    let Some(staged) = batch.staged_works().get(index) else {
      return Ok(true);
    };
    let version = preparing
      .head
      .saturating_add(u64::try_from(index).unwrap_or(u64::MAX))
      .saturating_add(1);
    let chunk = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
    preparing.phase = match core::mem::replace(&mut preparing.phase, PreparePhase::Begin) {
      PreparePhase::Begin => {
        let buffer = IncrementBuffer::take::<u8>(state);
        let room = buffer.capacity();
        PreparePhase::Encoding(
          slates_merge::engine::IncrementEncoding::with_buffer(buffer),
          room,
        )
      }
      PreparePhase::Encoding(mut encoding, room) => {
        match staged
          .increment
          .encode_step(&mut encoding, chunk, &mut spent)
        {
          Some(encoded) => {
            IncrementBuffer::began(state, encoding.take_outgrown(), room);
            PreparePhase::Holding(
              encoded,
              crate::merge_service::IncrementHold::begin(green, version),
            )
          }
          None => PreparePhase::Encoding(encoding, room),
        }
      }
      PreparePhase::Holding(encoded, mut hold) => match hold.unit(state, (&encoded, chunk)) {
        Some(Ok(held)) => {
          IncrementBuffer::give_back(state, encoded);
          let room = IncrementBuffer::take::<u32>(state);
          let capacity = room.capacity();
          PreparePhase::Entry(
            held,
            slates_merge::chain_entry::encoding_in(held.inputs, staged.identity, room),
            capacity,
          )
        }
        Some(Err(refusal)) => {
          IncrementBuffer::give_back(state, encoded);
          return Err(refusal);
        }
        None => PreparePhase::Holding(encoded, hold),
      },
      PreparePhase::Entry(held, mut encoding, capacity) => {
        match slates_merge::chain_entry::encode_step(
          (&staged.increment, &staged.applied),
          &mut encoding,
          &mut spent,
        ) {
          Some(entry) => {
            let (room, outgrown) = encoding.into_room();
            IncrementBuffer::began(state, outgrown, capacity);
            IncrementBuffer::give_back(state, room);
            preparing.ready.push(crate::repository::push::Prepared {
              version,
              held,
              entry,
            });
            PreparePhase::Begin
          }
          None => PreparePhase::Entry(held, encoding, capacity),
        }
      }
    };
    if spent() {
      return Ok(false);
    }
  }
}

/// [`Staging::prepared`]'s units for `batch` run to their end in one call, for a test that commits a batch with no
/// landing: the versions ready, or what a hold was refused, the holds made before it given back.
#[cfg(test)]
pub(crate) fn prepared_whole(
  state: &mut ShardState,
  batch: &ImportBatch,
) -> Result<Vec<crate::repository::push::Prepared>, slates_ipc::protocol::Refusal> {
  let green = batch.green();
  let head = state.greens.get(&green).map_or(0, |engine| engine.head());
  let mut preparing = Preparing {
    head,
    ready: Vec::new(),
    phase: PreparePhase::Begin,
  };
  match prepare_some(state, (batch, green), &mut preparing, u64::MAX) {
    Ok(_) => Ok(preparing.ready),
    Err(refusal) => {
      crate::repository::push::release_prepared(state, green, preparing.ready);
      Err(refusal)
    }
  }
}

/// Counter: a landing's increment encoded into the shard's kept buffer, its room enough ([`IncrementBuffer`]). Format: a
/// counter name in the daemon's status report.
pub(crate) const INCREMENT_BUFFER_REUSED: &str = "repository.svn_commit.increment_buffer_reused";

/// Counter: a landing's increment encoded into a buffer made at its exact length, none kept or the kept one too small
/// ([`IncrementBuffer`]). Format: a counter name in the daemon's status report.
pub(crate) const INCREMENT_BUFFER_MADE: &str = "repository.svn_commit.increment_buffer_made";

/// Counter: a landing's increment buffer not kept, past the green-chain byte cap or its charge refused, and sent to the
/// reaper ([`IncrementBuffer`]). Format: a counter name in the daemon's status report.
pub(crate) const INCREMENT_BUFFER_LET_GO: &str = "repository.svn_commit.increment_buffer_let_go";

/// Counter: an entry's index laid out in the shard's kept room, its room enough ([`IncrementBuffer`]). Format: a counter
/// name in the daemon's status report.
pub(crate) const ENTRY_INDEX_REUSED: &str = "repository.svn_commit.entry_index_reused";

/// Counter: an entry's index laid out in a room made at its exact length, none kept or the kept one too small
/// ([`IncrementBuffer`]). Format: a counter name in the daemon's status report.
pub(crate) const ENTRY_INDEX_MADE: &str = "repository.svn_commit.entry_index_made";

/// Counter: an entry's index room not kept, past the green-chain byte cap or its charge refused, and sent to the reaper
/// ([`IncrementBuffer`]). Format: a counter name in the daemon's status report.
pub(crate) const ENTRY_INDEX_LET_GO: &str = "repository.svn_commit.entry_index_let_go";

/// Counter: a step of a landing's making its versions ready for the register's op ([`Staging::prepared`]): more than one
/// a landing shows it was sliced. Format: a counter name in the daemon's status report.
pub(crate) const LANDING_PREPARE_STEPS: &str = "repository.svn_commit.landing_prepare_steps";

/// Counter: a step of a landing's unpin of its texts ([`Staging::land`]): more than one a landing shows it was sliced.
/// Format: a counter name in the daemon's status report.
pub(crate) const LANDING_UNPIN_SLICES: &str = "repository.svn_commit.landing_unpin_slices";

/// Counter: a step of a landing's release of its scratch member ([`Staging::land`]): more than one a landing shows it was
/// sliced. Format: a counter name in the daemon's status report.
pub(crate) const LANDING_RELEASE_STEPS: &str = "repository.svn_commit.landing_release_steps";

/// One step of a batch's give-back: the content arena's resident free pages past `keep` bytes given back, an idle
/// purge's slice of blocks (`daemon::purge_slice_blocks`), counted. Whether more is left past `keep`.
fn give_back_past(state: &mut ShardState, keep: usize) -> bool {
  state.give_back_keep = Some(keep);
  let slice = crate::daemon::purge_slice_blocks(state);
  let purged = state.store.content.arena_mut().purge_past(keep, slice);
  state.count(
    PURGED_PAST_BOUND,
    u64::try_from(purged.bytes).unwrap_or(u64::MAX),
  );
  state.count(
    PURGE_KEPT_SHORT,
    u64::try_from(purged.kept_short).unwrap_or(u64::MAX),
  );
  purged.more && state.store.content.arena().resident_free_bytes() > keep
}

/// A publication's give-back of the `released` bytes of deferred frees it released (A-64) past the keep the arena's last
/// give-back held (`ShardState::give_back_keep`; goal 93 P7, main's ruling of 2026-11-25). An import's batch tail holds
/// the arena's resident free pages to its bound, but its let-go texts are deferred while a published image names them,
/// and the publication that releases them came after the tail: round 1's settled reading held 103.7 MB resident and
/// free over a bound of 91.9 until the next tail or an idle pass. Run in the same step as the release, slices of an idle
/// purge's walk ([`give_back_past`]), as many as the released bytes span and one more, so the work is bounded by what
/// the release itself scrubbed. Nothing given back with no keep held; every release counted either way
/// ([`DEFERRED_RELEASES`]).
pub(crate) fn give_back_released(state: &mut ShardState, released: usize) {
  if let Some(keep) = state.give_back_keep {
    let slice_bytes = crate::daemon::purge_slice_blocks(state)
      .saturating_mul(state.config.discard_from_bytes)
      .max(1);
    let slices = released.div_ceil(slice_bytes).saturating_add(1);
    for _ in 0..slices {
      if !give_back_past(state, keep) {
        break;
      }
    }
  }
  if released > 0 {
    state.count(DEFERRED_RELEASES, 1);
    #[cfg(test)]
    returned::released(state.store.content.arena().resident_free_bytes());
  }
}

/// Counter: a publication that released deferred frees ([`give_back_released`]), given back past the arena's keep where
/// one is held, whichever publication it was (a turn's, the daemon's idle sweep's): what a test of the keep after a
/// release waits on by count, never by which pass it expects to release (goal 93 P7; main's ruling of 2026-11-28
/// 09:36). Format: a counter name in the daemon's status report.
pub(crate) const DEFERRED_RELEASES: &str = "repository.svn_import.deferred_releases";

/// A stage of a batch's landing ([`Staging::land`]) a test may kill it at ([`KILL_AT_STAGE`]).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LandStage {
  /// Before its changeset is written on the node's store.
  BeforeChangeset,
  /// Its changeset durable, before its entry is appended.
  BeforeEntry,
  /// Its entry appended, before its versions are applied to the green.
  BeforeApply,
  /// Its versions applied, before its tail (the green's fold, its texts followed, given back and let go).
  BeforeTail,
  /// Landed whole, before the import goes on.
  Landed,
}

/// Every stage of [`LandStage`], in a landing's order.
#[cfg(test)]
pub(crate) const LAND_STAGES: [LandStage; 5] = [
  LandStage::BeforeChangeset,
  LandStage::BeforeEntry,
  LandStage::BeforeApply,
  LandStage::BeforeTail,
  LandStage::Landed,
];

#[cfg(test)]
thread_local! {
  /// A test's kill of a batch's landing at a stage, once as many batches as it names have passed that stage (the cut
  /// import's crash oracle, main's ruling of 2026-11-25): nothing after it runs, as after a `kill -9`; it clears itself
  /// as it fires.
  pub(crate) static KILL_AT_STAGE: std::cell::Cell<Option<(LandStage, usize)>> = const { std::cell::Cell::new(None) };
}

/// The kill [`KILL_AT_STAGE`] sets, at `stage` in [`Staging::land`]: once its batches have passed, it clears itself and
/// never returns.
#[cfg(test)]
async fn kill_at_stage_where_set(stage: LandStage) {
  let fires = KILL_AT_STAGE.with(|kill| match kill.get() {
    Some((at, 0)) if at == stage => {
      kill.set(None);
      true
    }
    Some((at, passing)) if at == stage => {
      kill.set(Some((at, passing - 1)));
      false
    }
    _ => false,
  });
  if fires {
    // A kill: nothing after it runs, as after a `kill -9` at this stage.
    std::future::pending::<()>().await;
  }
}

/// The kill [`KILL_AT_COMMIT_SLICE`] sets, at its point in [`Staging::land`] after `slices` slices of the recorded
/// apply: at that count, it clears itself and never returns.
#[cfg(test)]
async fn kill_at_commit_slice_where_set(slices: usize) {
  if KILL_AT_COMMIT_SLICE.with(|kill| kill.get() == Some(slices)) {
    KILL_AT_COMMIT_SLICE.with(|kill| kill.set(None));
    // A kill: nothing after it runs, as after a `kill -9` between two slices.
    std::future::pending::<()>().await;
  }
}

/// Why a batch lands now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flush {
  /// The next revision's charge would not be admitted.
  Admission,
  /// The changeset holds [`MAX_RECORDS`].
  Sections,
  /// The next revision's reservation would take the batch past the green's retention room.
  Retention,
  /// The next revision's chain entry would take the batch past its chains' room.
  Chain,
  /// The import's end, or a record that moves no version next.
  End,
  /// The texts the batch carries and the next revision's would pass its bound ([`texts_bound`]).
  Texts,
}

impl Flush {
  /// The counter this cause is counted under.
  fn counter(self) -> &'static str {
    match self {
      Flush::Admission => FLUSHED_ADMISSION,
      Flush::Sections => FLUSHED_SECTIONS,
      Flush::Retention => FLUSHED_RETENTION,
      Flush::Chain => FLUSHED_CHAIN,
      Flush::End => FLUSHED_END,
      Flush::Texts => FLUSHED_TEXTS,
    }
  }
}

/// What [`Staging::stage_in`] did with a revision.
enum StagedIn {
  /// Staged: checked, its version judged into the scratch member, the records applied.
  Staged,
  /// Not staged: its reservation would take the batch past the green's retention room (`ImportBatch::room`), or its
  /// chain entry past the batch's chains' room (`ImportBatch::chain_room`): the cause the batch lands for, paired with
  /// the already-encoded record bytes so `stage_deferred` reconstructs `Revision` via `Record::decode` only on this
  /// rare branch (zero happy-path `Revision::clone`, W13.2-D1).
  PastRoom(Flush, Vec<u8>),
}

/// A revision whose texts are put, not yet staged ([`Staging::stage_deferred`]): what a batch with no room for it hands
/// the next, its texts' holds with it.
pub(crate) struct Deferred {
  /// The revision, its texts named stored.
  revision: Revision,
  /// The texts it put into the content store, one hold each.
  put: Vec<ContentIdentity>,
  /// Those of `put` its import's sink pinned unlanded (`svn_import::texts`), unpinned before their holds go.
  pinned: Vec<ContentIdentity>,
  /// What its changeset carries of them.
  carried: Vec<landing::LandedText>,
  /// Why the batch before had no room for it: what that batch lands for.
  cause: Flush,
}

impl Deferred {
  /// Why the batch before had no room for it.
  pub(crate) fn cause(&self) -> Flush {
    self.cause
  }

  /// Gives its texts' holds back: the import refused before it was staged.
  pub(crate) fn give_back(self, state: &mut ShardState) {
    crate::vcs_store::name_holds::unpin_texts(state, &self.pinned);
    super::release_texts(state, None, &self.put);
  }
}

/// The lengths of the texts `revision` names stored.
fn stored_bytes(revision: &Revision) -> u64 {
  revision
    .stored
    .values()
    .fold(0u64, |total, len| total.saturating_add(*len))
}

/// What staging `revision` asks of the shard beyond what it holds already ([`Staging::due_before`]): its contents twice,
/// into the content store and again in its increment's post-state; its texts once more, in the post-state, since the
/// import's sink put them into the content store as the dump was read (A-862), where the shard charged them already,
/// so its admittable bytes count them now. Charged twice, a batch that fits was landed early and the admission's
/// figures lied (main 01a20182's ruling of 2026-11-22 06:22).
fn admission_charge(revision: &Revision) -> u64 {
  brought(revision)
    .saturating_mul(2)
    .saturating_add(stored_bytes(revision))
}

/// Counter: a slice of an import batch's landing tail ([`Staging::land`]): the green's held table followed and the
/// batch's texts given back, each a slice of the shard's budget a step; more than one a landing shows its tail was
/// sliced. Format: a counter name in the daemon's status report.
pub(crate) const TAIL_SLICES: &str = "repository.svn_commit.landing_tail_slices";

#[cfg(test)]
thread_local! {
  /// Test-only switch forcing `slice_deadline_ns()` and `StagingPace::maybe_yield()` to yield
  /// after every single prepare/hold unit so cancellation tests stop deterministically at exact
  /// intermediate phases without wall-clock races.
  static SLICE_STEP_ONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the test-only single-step yield switch is active.
fn force_test_yield() -> bool {
  #[cfg(test)]
  {
    SLICE_STEP_ONE.with(std::cell::Cell::get)
  }
  #[cfg(not(test))]
  {
    false
  }
}

/// Where a slice of the shard's step budget begun now ends, on its clock.
fn slice_deadline_ns() -> u64 {
  if force_test_yield() {
    return 0;
  }
  slates_rt::futures::now_ns().saturating_add(slates_rt::futures::step_budget_ns().unwrap_or(0))
}

/// Brings green `green`'s identity to its head a key at a time (`Green::fold_identity_step`) until the shard's clock
/// passes `deadline_ns`, at least one: whether no key is left (so for a green the shard does not hold).
fn identity_some(state: &mut ShardState, green: DbVolumeId, deadline_ns: u64) -> bool {
  let Some(mut engine) = state.greens.get_mut(&green) else {
    return true;
  };
  loop {
    if engine.fold_identity_step(1) {
      return true;
    }
    if slates_rt::futures::now_ns() >= deadline_ns {
      return false;
    }
  }
}

/// Gives back the landing's hold of each of `put` from `at`, and lets its windows go, until the shard's clock passes
/// `deadline_ns`, at least one: durable on the node's store since the changeset landed, RAM holds nothing of the batch's
/// texts, the green's holds keep their entries (A-760 (b) 4d, main's (B)). `at` moved past those given back; whether
/// every one is.
fn give_back_put_some(
  state: &mut ShardState,
  put: &[ContentIdentity],
  (at, deadline_ns): (&mut usize, u64),
) -> bool {
  while let Some(text) = put.get(*at) {
    *at = at.saturating_add(1);
    let one = core::slice::from_ref(text);
    super::release_texts(state, None, one);
    crate::vcs_store::name_holds::let_go_landed_texts(state, one);
    if slates_rt::futures::now_ns() >= deadline_ns {
      break;
    }
  }
  *at >= put.len()
}

/// Counter: a landing whose versions' held increments were published ahead of the register's op ([`Staging::land`],
/// A-920 13b): many a wide import shows the op found them published, its own publication nothing to do. Format: a counter
/// name in the status report.
pub(crate) const LANDING_PUBLISHED_AHEAD: &str = "repository.svn_commit.published_ahead";

/// Counter: a step of an imported revision's staging ([`Staging::stage_in`]): its check, its build, each slice of its
/// named texts' read, and its judge with the records' apply; four or more a revision shows its staging was split.
/// Format: a counter name in the daemon's status report.
pub(crate) const STAGING_STEPS: &str = "repository.svn_commit.staging_steps";

/// Counter: idle cooperative yields skipped by A-783 adaptive pacing ([`StagingPace`]) when no
/// sibling task waited on the shard and the turn stayed under its ceiling (W13.2-D1 non-vacuity).
/// Format: a counter name in the daemon's status report.
pub(crate) const SVN_STAGING_IDLE_YIELDS_SKIPPED: &str =
  "repository.svn_commit.staging_idle_yields_skipped";

/// Counter: staged revision increments and chain entries encoded across the two-stage `BulkPool`
/// parallel prepare path in [`Staging::prepared`] (W13.2-D1 non-vacuity). Format: a counter name in
/// the daemon's status report.
pub(crate) const SVN_STAGING_PARALLEL_ENCODED: &str =
  "repository.svn_commit.staging_parallel_encoded";

/// A-783 adaptive pacer for [`Staging::stage_deferred`] / [`Staging::stage_in`]: runs one
/// [`crate::vcs_store::paced_turn`] across staging steps, probing `others_waiting()` at quantum
/// boundaries and yielding immediately whenever another task waits (preserving R9 `< 50 us`) or
/// the shard ceiling is reached. When the shard is idle and under ceiling, skips the idle
/// `yield_now()` and counts [`SVN_STAGING_IDLE_YIELDS_SKIPPED`].
struct StagingPace {
  step: slates_pace::Step,
  costs: crate::vcs_store::TurnCosts,
  quantum_ns: u64,
}

impl StagingPace {
  /// Starts a paced turn at the shard's current step quantum.
  fn begin() -> Self {
    let quantum_ns = slates_rt::futures::step_budget_ns().unwrap_or(0);
    let began = slates_rt::futures::now_ns();
    Self {
      step: crate::vcs_store::paced_turn(quantum_ns, began),
      costs: crate::vcs_store::TurnCosts::ZERO,
      quantum_ns,
    }
  }

  /// Continues without yielding while `paced_turn` grants another unit (probing
  /// `others_waiting()` strictly once per quantum boundary inside `slates_pace`, never per unit;
  /// A-783, D-7/D-8), otherwise closes the turn, yields cooperatively to any waiting sibling task,
  /// and starts a fresh turn.
  async fn maybe_yield(&mut self) -> Option<()> {
    if !force_test_yield()
      && self
        .step
        .more(crate::vcs_store::ANSWER_STEP, &mut self.costs)
    {
      crate::state::with_state(|state| state.count(SVN_STAGING_IDLE_YIELDS_SKIPPED, 1))?;
      return Some(());
    }
    self
      .step
      .close(slates_rt::futures::now_ns(), &mut self.costs);
    slates_rt::futures::yield_now().await;
    let resumed = slates_rt::futures::now_ns();
    self.step = crate::vcs_store::paced_turn(self.quantum_ns, resumed);
    Some(())
  }
}

/// One step of a revision's staging (`Staging::stage_in`) under A-783 adaptive pacing, counted:
/// `step` within the records' room lent for `lent` bytes, the room settled after. None where the
/// shard's state is gone.
async fn within_records<T>(
  repository: RepositoryId,
  lent: u64,
  pace: &mut StagingPace,
  step: impl FnOnce(&mut ShardState) -> Result<T, Uncommitted>,
) -> Option<Result<T, Uncommitted>> {
  pace.maybe_yield().await?;
  crate::state::with_state(|state| {
    state.count(STAGING_STEPS, 1);
    if !crate::vcs_store::lend_svn(state, repository, lent) {
      return Err(Uncommitted::NotHeld);
    }
    let stepped = step(state);
    crate::vcs_store::settle_svn(state, repository);
    stepped
  })
}

/// Where a revision's build stands between its steps ([`build_some_in`]).
enum BuildAt {
  /// Not begun: the restores of its copies.
  Begin(restore::CopyPlans),
  /// Begun.
  Going(Box<super::BuildState>),
  /// Taken by the step under way.
  Taken,
}

/// One step of `checked`'s increment's build against the batch's scratch member (A-920 piece 4c: its rows 12.3 ms at
/// 9,000 files whole, debug): begun where `at` has not, then its rows built a row a unit until the step's clock passes
/// its quantum, a row at least; the increment once built, identified by `work_identity`. Refused where the records no
/// longer stand at the batch's head.
fn build_some_in(
  state: &mut ShardState,
  (repository, batch): (RepositoryId, &mut ImportBatch),
  (checked, at, work_identity): (&Checked, &mut BuildAt, [u8; 32]),
) -> Result<Option<Increment>, Uncommitted> {
  let head = batch.head();
  let deadline = slice_deadline_ns();
  crate::vcs_store::lent_state(state, |state| {
    let ShardState {
      greens, vcs_stores, ..
    } = state;
    let records = vcs_stores
      .subversion_records(repository)
      .ok_or(Uncommitted::NotHeld)?;
    if records.youngest() != head {
      return Err(Uncommitted::Diverged);
    }
    batch
      .with_engine_in(greens, |engine| {
        // Begun once, its state kept in place from then on: no step moves or boxes it.
        if matches!(at, BuildAt::Begin(_)) {
          let BuildAt::Begin(plans) = core::mem::replace(at, BuildAt::Taken) else {
            return Err(Uncommitted::NotHeld);
          };
          let begun = Building::begin(records, engine, (checked, plans))?;
          *at = BuildAt::Going(Box::new(begun));
        }
        let BuildAt::Going(building) = at else {
          return Err(Uncommitted::NotHeld);
        };
        let mut spent = || build_spent(slates_rt::futures::now_ns() >= deadline);
        let stepped = Building::step(
          (records, engine, checked),
          building,
          &mut spent,
          (head, work_identity),
        );
        Ok((stepped, (building.most_gone(), building.most_listed())))
      })
      .ok_or(Uncommitted::NotHeld)?
  })
  .and_then(|(stepped, mosts)| {
    build_gauges_kept(state, mosts);
    stepped
  })
}

/// A build step's most gone paths a unit and most nodes listed whole a unit kept in the shard's gauges, each its largest
/// ([`super::BUILD_MOST_GONE_A_UNIT`], [`super::BUILD_MOST_LISTED_A_UNIT`]).
fn build_gauges_kept(state: &mut ShardState, (most_gone, most_listed): (u64, u64)) {
  for (gauge, value) in [
    (super::BUILD_MOST_GONE_A_UNIT, most_gone),
    (super::BUILD_MOST_LISTED_A_UNIT, most_listed),
  ] {
    let most = state.refusals.entry(gauge).or_insert(0);
    *most = (*most).max(value);
  }
}

/// Whether a build step's slice is spent ([`build_some_in`]): `by_clock`, but in the tests that take every build a unit a
/// step or whole (`BUILD_SPENT`).
fn build_spent(by_clock: bool) -> bool {
  #[cfg(test)]
  {
    BUILD_SPENT.with(std::cell::Cell::get).unwrap_or(by_clock)
  }
  #[cfg(not(test))]
  {
    by_clock
  }
}

#[cfg(test)]
std::thread_local! {
  /// Test support: every import build's step spent after each unit (`Some(true)`, a unit a step) or never (`Some(false)`,
  /// the build whole in one step), whatever its clock says; none, by its clock (A-920 9b's oracle).
  pub(crate) static BUILD_SPENT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// A revision's record's identity (`svn_commit::identity`), the record hashed a slice a step under
/// A-783 adaptive pacing, each counted ([`STAGING_STEPS`]; A-920 piece 4b: 13.4 ms of the build
/// step whole at 9,000 files, debug): each step hashes slices of half its quantum at the machine's
/// measured BLAKE3 rate (`DaemonConfig::archive_slice_bytes_within`, R3) until the step's clock
/// passes its quantum, a slice at least. None where the shard's state is gone.
async fn identified_in(record: &[u8], pace: &mut StagingPace) -> Option<[u8; 32]> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("stage.identify");
  let mut hasher = blake3::Hasher::new_derive_key(super::IDENTITY_CONTEXT);
  let mut rest = record;
  loop {
    pace.maybe_yield().await?;
    let done = crate::state::with_state(|state| {
      state.count(STAGING_STEPS, 1);
      let deadline = slice_deadline_ns();
      let slice = state
        .config
        .archive_slice_bytes_within(state.config.step_quantum_ns());
      let slice = usize::try_from(slice).unwrap_or(usize::MAX);
      hash_some((&mut hasher, &mut rest), slice, &mut || {
        slates_rt::futures::now_ns() >= deadline
      })
    })?;
    if done {
      return Some(*hasher.finalize().as_bytes());
    }
  }
}

/// `rest` hashed into `hasher` `slice` bytes at a time (one at least), a slice at least, until `spent`: whether all of
/// it is, `rest` what remains.
pub(super) fn hash_some(
  (hasher, rest): (&mut blake3::Hasher, &mut &[u8]),
  slice: usize,
  spent: &mut dyn FnMut() -> bool,
) -> bool {
  loop {
    let (now, later) = rest.split_at(slice.max(1).min(rest.len()));
    hasher.update(now);
    *rest = later;
    if rest.is_empty() {
      return true;
    }
    if spent() {
      return false;
    }
  }
}

/// `built`, a revision's increment as its build left it, readied for its judge a slice a step under
/// A-783 adaptive pacing: its document put into canonical order ([`canonical_in`]), then the texts
/// it names read (A-760), a copy slice a step, held as its post-state is. None where the shard's
/// state is gone.
async fn readied_in(
  mut built: Increment,
  pace: &mut StagingPace,
) -> Option<Result<Increment, Uncommitted>> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("stage.ready");
  built.doc = canonical_in(std::mem::take(&mut built.doc), pace).await?;
  loop {
    pace.maybe_yield().await?;
    let read = crate::state::with_state(|state| {
      state.count(STAGING_STEPS, 1);
      super::read_named_slice(state, &mut built)
    })?;
    match read {
      Ok(true) => return Some(Ok(built)),
      Ok(false) => {}
      Err(refused) => return Some(Err(refused)),
    }
  }
}

/// `doc`, a revision's increment's document as its build left it (`Building::build_unordered`), put into canonical order
/// a slice a step under A-783 adaptive pacing, each counted ([`STAGING_STEPS`]; A-920 piece 4a: 27 ms of the build step
/// at 9,000 files, debug), a unit at least a step. None where the shard's state is gone.
async fn canonical_in(
  doc: slates_merge::ops_doc::OpsDoc,
  staging_pace: &mut StagingPace,
) -> Option<slates_merge::ops_doc::OpsDoc> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("stage.canonical");
  let pace = slates_merge::pace::Pace::new(slates_rt::futures::now_ns);
  let mut canonical = core::pin::pin!(slates_merge::ops_doc::OpsDoc::canonicalized(doc));
  loop {
    staging_pace.maybe_yield().await?;
    let polled = crate::state::with_state(|state| {
      state.count(STAGING_STEPS, 1);
      pace.turn(slice_deadline_ns());
      pace.drive(canonical.as_mut())
    })?;
    if let core::task::Poll::Ready(doc) = polled {
      return Some(doc);
    }
  }
}

/// A revision's records waiting to be applied once its verdict is committed ([`Staging::staged_in`]): its check, its
/// encoded record, and the bytes its increment adds ([`post_bytes`]); taken when they are applied.
type ToRecord = Option<Recording>;

/// A kept revision's records being applied and the batch's held table followed a slice at a time
/// ([`Staging::record_some`], A-920 piece 5).
struct Recording {
  /// The checked revision, until the records' apply of it begins.
  checked: Option<Checked>,
  /// The records' apply of it, between its steps.
  applying: Option<slates_svn::migration::Applying>,
  /// Its changed-path rows, which the held table's walks read.
  changes: Vec<slates_svn::index::ChangedPath>,
  /// Its record.
  record: Vec<u8>,
  /// The post-state bytes its increment holds.
  post: u64,
  /// Where it stands.
  phase: RecordPhase,
  /// The texts it lets go, each path once (its last row's), found before the records apply it.
  before: std::collections::BTreeMap<String, ContentIdentity>,
  /// The texts it holds, each path once, found once they do.
  after: std::collections::BTreeMap<String, ContentIdentity>,
  /// The units its walks took ([`RECORDING_WALK_UNITS`]).
  walked: u64,
  /// The most files one unit of its walks found ([`RECORDING_WALK_MOST_FILES`]).
  most_found: u64,
  /// The walk of the row the phase stands at, where a step ended part-way through it.
  walking: Option<crate::vcs_store::svn_texts::FilesWalk>,
}

/// Counter: a unit of a kept revision's walks of the texts its rows let go and hold ([`Staging::record_some`], A-920
/// 9a): many a wide copy's or move's revision shows its walk was taken a file a unit, never a copied or deleted tree in
/// one. Format: a counter name in the daemon's status report.
pub(crate) const RECORDING_WALK_UNITS: &str = "repository.svn_commit.recording_walk_units";

/// Gauge: the most files one unit of a kept revision's walks found (A-920 9a), the shard's longest so far: one where a
/// tree is walked a node a unit, a copied or deleted tree's every file where a row was one unit. Format: a counter name
/// in the daemon's status report, its largest value.
pub(crate) const RECORDING_WALK_MOST_FILES: &str =
  "repository.svn_commit.recording_walk_most_files";

/// Where a [`Recording`] stands.
#[derive(Clone, Copy)]
enum RecordPhase {
  /// The texts its rows let go, found from this row.
  Before(usize),
  /// The records to apply.
  Apply,
  /// The texts its rows hold at its revision, found from this row.
  After(usize, u64),
  /// The held table to follow.
  Fold,
}

/// How far a phase of [`Staging::record_some`] came.
enum Recorded {
  /// Its phase ended and the step goes on.
  More,
  /// The step is spent.
  Spent,
  /// The record kept: the revision staged.
  Kept,
}

impl Recorded {
  /// A phase ended: the step goes on unless `spent`.
  fn after(spent: &mut dyn FnMut() -> bool) -> Recorded {
    if spent() {
      Recorded::Spent
    } else {
      Recorded::More
    }
  }
}

impl Recording {
  /// `checked`'s recording, `record` its record and `post` its increment's post-state bytes: nothing found yet.
  fn new((checked, record, post): (Checked, Vec<u8>, u64)) -> Recording {
    Recording {
      changes: checked.changes().to_vec(),
      checked: Some(checked),
      applying: None,
      record,
      post,
      phase: RecordPhase::Before(0),
      before: std::collections::BTreeMap::new(),
      after: std::collections::BTreeMap::new(),
      walked: 0,
      most_found: 0,
      walking: None,
    }
  }

  /// The phase's walk of the rows from `at`, over `records` at `revision`, a node a unit until `spent` (A-920 9a: a row a
  /// unit walked a copied or deleted tree's every file in one): the texts each lets go (before the records apply it) or
  /// holds (after), each path once, its last row's. A row's walk left part-way is taken up where it stopped.
  fn walk(
    &mut self,
    (records, revision, mut at): (&slates_svn::migration::Repository, u64, usize),
    spent: &mut dyn FnMut() -> bool,
  ) -> Recorded {
    use crate::vcs_store::svn_texts::{held_walk, released_walk};
    let applied = matches!(self.phase, RecordPhase::After(..));
    let mut found = Vec::new();
    while let Some(change) = self.changes.get(at) {
      let walk = self.walking.take().or_else(|| {
        if applied {
          held_walk(change, revision)
        } else {
          released_walk(change, revision)
        }
      });
      let row_done = match walk {
        None => true,
        Some(mut walk) => {
          let ended = walk.step(records.index(), &mut found);
          if !ended {
            self.walking = Some(walk);
          }
          ended
        }
      };
      self.most_found = self
        .most_found
        .max(u64::try_from(found.len()).unwrap_or(u64::MAX));
      let into = if applied {
        &mut self.after
      } else {
        &mut self.before
      };
      into.extend(found.drain(..).map(|(identity, path)| (path, identity)));
      self.walked = self.walked.saturating_add(1);
      if row_done {
        at = at.saturating_add(1);
      }
      if (at < self.changes.len() || self.walking.is_some()) && spent() {
        self.phase = if applied {
          RecordPhase::After(at, revision)
        } else {
          RecordPhase::Before(at)
        };
        return Recorded::Spent;
      }
    }
    self.phase = if applied {
      RecordPhase::Fold
    } else {
      RecordPhase::Apply
    };
    Recorded::after(spent)
  }
}

/// The texts a kept revision's walks let go and those they hold, each path once, its last row's
/// ([`walked_a_unit_a_step`]).
#[cfg(test)]
pub(crate) type WalkedTexts = (
  std::collections::BTreeMap<String, ContentIdentity>,
  std::collections::BTreeMap<String, ContentIdentity>,
);

/// A kept revision's walks of `changes` taken a unit a step, as [`Staging::record_some`] takes them with every step
/// spent: the texts they let go over `records` at `youngest`, then those they hold at `revision`, each path once, its
/// last row's; and the units the walks took. For a test that holds them to the whole walks (`svn_texts::released_before`,
/// `held_after`; A-920 9a).
#[cfg(test)]
pub(crate) fn walked_a_unit_a_step(
  records: &slates_svn::migration::Repository,
  changes: &[slates_svn::index::ChangedPath],
  (youngest, revision): (u64, u64),
) -> (WalkedTexts, u64) {
  let mut recording = Recording {
    checked: None,
    applying: None,
    changes: changes.to_vec(),
    record: Vec::new(),
    post: 0,
    phase: RecordPhase::Before(0),
    before: std::collections::BTreeMap::new(),
    after: std::collections::BTreeMap::new(),
    walked: 0,
    most_found: 0,
    walking: None,
  };
  let mut spent = || true;
  while let RecordPhase::Before(at) = recording.phase {
    recording.walk((records, youngest, at), &mut spent);
  }
  recording.phase = RecordPhase::After(0, revision);
  while let RecordPhase::After(at, revision) = recording.phase {
    recording.walk((records, revision, at), &mut spent);
  }
  ((recording.before, recording.after), recording.walked)
}

/// Where a revision's staging stands between its steps ([`Staging::staged_in`]).
enum StagingAt {
  /// Built, to be judged (boxed: an increment is far larger than the other states).
  Judging(Box<Increment>),
  /// Its verdict being committed into the scratch member.
  Committing,
  /// Kept in the batch, the records to apply.
  Recording,
}

/// [`Staging::stage_in`]'s record check, a slice a step each lending the records' room (A-920 piece 2: the index's
/// plan of a revision's rows one call of 87 ms at 9,000 files, debug): the record encoded first in steps of its own
/// ([`encoded_in`]), then every other check made in the next, and the rows planned as far as each step's slice holds.
/// The landing turn keeps every other commit out between steps, and the index refuses a plan's step once a revision was
/// committed since it began. None where the shard's state is gone.
async fn checked_in(
  repository: RepositoryId,
  lent: u64,
  revision: Revision,
  pace: &mut StagingPace,
) -> Option<Result<(Checked, Vec<u8>), Uncommitted>> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("stage.check");
  let (revision, record) = encoded_in(revision, pace).await?;
  let mut at = CheckAt::Begin(revision);
  loop {
    let stepped = within_records(repository, lent, pace, |state| {
      check_slice(state, repository, at)
    })
    .await?;
    match stepped {
      Ok(CheckStep::Checked(checked)) => return Some(Ok((*checked, record))),
      Ok(CheckStep::More(more)) => at = CheckAt::Going(more),
      Err(refused) => return Some(Err(refused)),
    }
  }
}

/// `revision`'s record encoded a unit at a time under A-783 adaptive pacing, a slice of the shard's
/// budget a step, a content's bytes a copy slice a unit ([`slates_svn::commit::record::RevisionEncoding`];
/// A-920: a revision of 9,000 rows, 1.2 MB, encoded whole in its check's first step, 3.8 ms debug):
/// the revision and its record's bytes. None where the shard's state is gone.
async fn encoded_in(revision: Revision, pace: &mut StagingPace) -> Option<(Revision, Vec<u8>)> {
  let mut encoding = slates_svn::commit::record::RevisionEncoding::default();
  loop {
    let encoded = crate::state::with_state(|state| {
      state.count(RECORD_ENCODE_STEPS, 1);
      let slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
      let deadline = slice_deadline_ns();
      loop {
        if encoding.step(&revision, slice) {
          break true;
        }
        if slates_rt::futures::now_ns() >= deadline {
          break false;
        }
      }
    })?;
    if encoded {
      return Some((revision, encoding.into_bytes()));
    }
    pace.maybe_yield().await?;
  }
}

/// Counter: a step of a revision's record encoding ([`encoded_in`], A-920): many a wide revision shows its record was
/// encoded a slice a step, never whole in its check's first. Format: a counter name in the daemon's status report.
pub(crate) const RECORD_ENCODE_STEPS: &str = "repository.svn_commit.record_encode_steps";

/// One of [`checked_in`]'s steps, from `at`, until the shard's clock passes its quantum.
fn check_slice(
  state: &mut ShardState,
  repository: RepositoryId,
  at: CheckAt,
) -> Result<CheckStep, Uncommitted> {
  let records = state
    .vcs_stores
    .subversion_records(repository)
    .ok_or(Uncommitted::NotHeld)?;
  let deadline = slice_deadline_ns();
  let checking = match at {
    CheckAt::Begin(revision) => records.check_begin(revision).map_err(Uncommitted::Step)?,
    CheckAt::Going(checking) => *checking,
  };
  records
    .check_step(checking, &mut || slates_rt::futures::now_ns() >= deadline)
    .map_err(Uncommitted::Step)
}

/// Where a revision's record check stands between its steps ([`checked_in`]).
enum CheckAt {
  /// Not begun.
  Begin(Revision),
  /// Begun, its rows planned in part.
  Going(Box<slates_svn::migration::Checking>),
}

/// What a revision's judge or commit step left ([`Staging::judged_in`], [`Staging::commit_in`]).
enum JudgedIn {
  /// Kept in the batch, its commit ended.
  Kept,
  /// Its verdict's commit going on.
  Committing,
  /// Past the batch's room: nothing of it staged, for the next batch.
  PastRoom(Flush),
}

/// What a refused staging of a revision comes to (`ImportBatch::stage_begin`, `stage_step`), its records' reservation
/// `growth` given back: past the green's retention room, for the next batch, or refused alone past it; past the batch's
/// chains' room, for the next batch; any other refusal logged and counted as the records' divergence.
fn stage_refused(
  state: &mut ShardState,
  (repository, growth): (RepositoryId, u64),
  refused: crate::import_batch::StageRefused,
) -> Result<Flush, Uncommitted> {
  crate::vcs_store::unreserve_svn(state, repository, growth);
  match refused {
    crate::import_batch::StageRefused::PastRoom {
      reserved: 0,
      work,
      room,
      ..
    } => Err(Uncommitted::PastRetention {
      reserved: work,
      room,
    }),
    crate::import_batch::StageRefused::PastRoom { .. } => Ok(Flush::Retention),
    crate::import_batch::StageRefused::PastChainRoom { .. } => Ok(Flush::Chain),
    refused => {
      slates_machine::log_line!(
        "slates-server: partition {}: an imported revision's version was not staged: {refused:?}",
        state.partition
      );
      state.count(super::DIVERGED, 1);
      Err(Uncommitted::Diverged)
    }
  }
}

/// The post-state bytes `built` holds beside the content store's own charge: its inline bytes and its named runs'.
fn post_bytes(built: &Increment) -> u64 {
  let named = built
    .named
    .runs
    .iter()
    .fold(0u64, |total, run| total.saturating_add(run.len));
  u64::try_from(built.post_state.len())
    .unwrap_or(u64::MAX)
    .saturating_add(named)
}

/// An import's revisions staged since its last landing (module docs).
pub(crate) struct Staging {
  /// The repository's landing turn, held for the batch's life.
  turn: Option<landing::Turn>,
  /// The green's side: the revisions' versions, staged in a scratch member.
  batch: Option<ImportBatch>,
  /// The repository.
  repository: RepositoryId,
  /// The green.
  green: DbVolumeId,
  /// Each revision's record, in order.
  records: Vec<Vec<u8>>,
  /// The texts the batch put into the content store, one hold each, given back once it lands or is abandoned.
  put: Vec<ContentIdentity>,
  /// Those of `put` the import's sink pinned unlanded (`svn_import::texts`): unpinned once the batch's changeset is
  /// durable (its texts landed), or as the batch is abandoned before.
  pinned: Vec<ContentIdentity>,
  /// What the changeset carries of them: a path and a length each.
  carried: Vec<landing::LandedText>,
  /// The staged increments' post-state bytes: the batch's holding beside the content store's own charge.
  held: u64,
  /// The revisions staged since the batch began (what an abandon makes the records again for).
  staged: usize,
  /// The texts the green's held table holds at the paths the batch changes, as it held them before the batch: let go
  /// once the batch commits (S4 c1, `vcs_store::svn_texts`).
  released: Vec<(ContentIdentity, String)>,
  /// The paths of `released`, looked up as the held table is followed ([`Staging::fold_some`]): a scan of `released`
  /// a path cost a batch removing N paths N² (A-920 piece 5: 246 ms at 9,000, debug).
  released_paths: std::collections::BTreeSet<String>,
  /// The text each path the batch changed holds after it, by path: held once the batch commits.
  holding: std::collections::BTreeMap<String, ContentIdentity>,
  /// The most bytes of texts the batch carries before it lands, read as it began, with its inputs ([`texts_bound`]).
  bound: TextsBound,
}

impl Staging {
  /// A batch of repository `repository`'s import: its landing turn taken and the green's scratch member made. None
  /// where the shard's state is gone; refused `NotHeld` where the green cannot be staged in.
  pub(crate) async fn begin(repository: RepositoryId) -> Option<Result<Staging, Uncommitted>> {
    let turn = landing::turn(repository).await?;
    crate::state::with_state(|state| {
      let bound = texts_bound(state, repository);
      let begun = green_of(state, repository).and_then(|green| {
        ImportBatch::begin(state, green)
          .map(|batch| (green, batch))
          .map_err(|_| Uncommitted::NotHeld)
      });
      match begun {
        Ok((green, batch)) => Ok(Staging {
          turn: Some(turn),
          batch: Some(batch),
          repository,
          green,
          records: Vec::new(),
          put: Vec::new(),
          pinned: Vec::new(),
          carried: Vec::new(),
          held: 0,
          staged: 0,
          released: Vec::new(),
          released_paths: std::collections::BTreeSet::new(),
          holding: std::collections::BTreeMap::new(),
          bound,
        }),
        Err(refused) => {
          turn.give_back(state);
          Err(refused)
        }
      }
    })
  }

  /// The green's retention the batch may reserve (`ImportBatch::room`); none where its batch is gone.
  pub(crate) fn room(&self) -> u64 {
    self.batch.as_ref().map_or(0, ImportBatch::room)
  }

  /// The batch's holding beyond what the content store charges: its increments' post-state bytes.
  pub(crate) fn held(&self) -> u64 {
    self.held
  }

  /// Why the batch must land before `revision` is staged, if it must: the changeset is full; the texts the batch
  /// carries and the revision's would pass the batch's bound ([`texts_bound`], derived: an import holds at most twice
  /// the larger of it and its largest revision's texts); or the shard could not admit what the revision brings twice
  /// (its texts in the content store, and again in its increment's post-state). An empty batch never flushes, so a
  /// revision past the bound alone is one batch.
  /// Whether the texts the batch carries and `revision`'s would pass the batch's bound ([`texts_bound`]); never in a
  /// test that unbounds them (`TEXTS_UNBOUNDED`).
  fn texts_past_bound(&self, revision: &Revision) -> bool {
    #[cfg(test)]
    if TEXTS_UNBOUNDED.with(std::cell::Cell::get) {
      return false;
    }
    let carried = self
      .carried
      .iter()
      .fold(0u64, |total, text| total.saturating_add(text.len));
    carried.saturating_add(stored_bytes(revision)) > self.bound.bytes
  }

  pub(crate) fn due_before(&self, state: &ShardState, revision: &Revision) -> Option<Flush> {
    if self.records.is_empty() {
      return None;
    }
    if self.records.len() >= MAX_RECORDS {
      return Some(Flush::Sections);
    }
    if self.texts_past_bound(revision) {
      return Some(Flush::Texts);
    }
    let charge = admission_charge(revision);
    let admittable = state.store.admittable();
    // A test's cap counts what the batch holds as the shard's charge does: its texts, its post-state, and the texts
    // the open revision put into the content store already.
    #[cfg(test)]
    let admittable = ADMISSION_CAP
      .with(std::cell::Cell::get)
      .map_or(admittable, |cap| {
        let carried = self
          .carried
          .iter()
          .fold(0u64, |total, text| total.saturating_add(text.len));
        let holds = carried
          .saturating_add(self.held)
          .saturating_add(stored_bytes(revision));
        admittable.min(cap.saturating_sub(holds))
      });
    (charge > admittable).then_some(Flush::Admission)
  }

  /// Stages `revision` (module docs): the texts the import put for it, `imported`, taken with their holds, any of its
  /// contents put into the content store and named stored, its copies planned, then checked, applied to the records in
  /// RAM and its version staged in the batch. None where the shard's state is gone; refused as `land_revision` refuses,
  /// the batch then to be abandoned.
  pub(crate) async fn stage(
    &mut self,
    revision: Revision,
    imported: Vec<ContentIdentity>,
  ) -> Option<Result<Option<Deferred>, Uncommitted>> {
    let repository = self.repository;
    let mut revision = revision;
    let (storing, carried) = match super::stage_texts(repository, &mut revision, imported).await? {
      Ok(staged) => staged,
      Err(refused) => return Some(Err(refused)),
    };
    let deferred = Deferred {
      revision,
      put: storing.put,
      pinned: storing.pinned,
      carried,
      cause: Flush::End,
    };
    self.stage_deferred(deferred).await
  }

  /// Stages `deferred`, a revision whose texts are put already ([`Staging::stage`], or a batch before this one that
  /// had no room for it): the deferred revision again where its reservation would take the batch past the green's
  /// retention room ([`Flush::Retention`]), nothing of it staged, for the caller to land this batch and stage it in the
  /// next. Refused, its texts are the batch's, given back with it.
  pub(crate) async fn stage_deferred(
    &mut self,
    deferred: Deferred,
  ) -> Option<Result<Option<Deferred>, Uncommitted>> {
    let repository = self.repository;
    let Deferred {
      revision,
      put,
      pinned,
      carried,
      ..
    } = deferred;
    // A stored text a row names that the content store let go, and the texts its copies set back, are brought back
    // whole for the increment, and given back once it is built.
    let BroughtForStaging {
      texts: brought_texts,
      plans,
      restoring,
    } = match brought_for_staging(repository, &revision).await? {
      Ok(brought) => brought,
      Err(refused) => {
        self.put.extend(put);
        self.pinned.extend(pinned);
        self.carried.extend(carried);
        return Some(Err(refused));
      }
    };
    // A-783 adaptive pacing across the staging steps (W13.2-D1): `slates_pace` probes
    // `others_waiting()` strictly once per quantum boundary (preserving R9 < 50 us) and yields at
    // waiting or ceiling while skipping idle yields on a quiet shard. Zero happy-path
    // `revision.clone()`: `revision` moves by value into `stage_in`, and the rare
    // `StagedIn::PastRoom` branch reconstructs it via `Record::decode`.
    let mut pace = StagingPace::begin();
    let staged = self
      .stage_in(repository, (revision, plans), &mut pace)
      .await;
    // The greens' pending holds, the revision's every named text's among them, applied a slice a step before the free
    // decision that releases what was brought, which applies them whole otherwise (A-920: a wide revision's 9,000 in
    // one step, 4.72 ms debug, with no text brought to release).
    while !crate::state::with_state(|state| {
      crate::vcs_store::name_holds::apply_some(state, slice_deadline_ns())
    })? {
      pace.maybe_yield().await?;
    }
    let released = crate::state::with_state(|state| {
      super::release_texts(state, None, &brought_texts);
      super::release_texts(state, None, &restoring);
    });
    let staged = released.and(staged)?;
    match staged {
      Ok(StagedIn::Staged) => {
        self.put.extend(put);
        self.pinned.extend(pinned);
        self.carried.extend(carried);
        Some(Ok(None))
      }
      Ok(StagedIn::PastRoom(cause, record)) => match decode_deferred_revision(&record) {
        Ok(revision) => Some(Ok(Some(Deferred {
          revision,
          put,
          pinned,
          carried,
          cause,
        }))),
        Err(refused) => {
          self.put.extend(put);
          self.pinned.extend(pinned);
          self.carried.extend(carried);
          Some(Err(refused))
        }
      },
      Err(refused) => {
        self.put.extend(put);
        self.pinned.extend(pinned);
        self.carried.extend(carried);
        Some(Err(refused))
      }
    }
  }

  /// [`Staging::stage`]'s steps, each a step of the shard's own and counted ([`STAGING_STEPS`]; goal 93: a revision of
  /// 9,000 files staged in one step of 476 ms on a debug build): the record checked; the increment built against the
  /// scratch member; the texts it names read a copy slice a step; then the increment judged, its verdict committed into
  /// the scratch member a slice a step, and the records applied with the held table followed (A-920). A drop between
  /// steps drops the batch, its scratch member given back unread; a refusal abandons it. Each step lends the records'
  /// room and settles it. The landing turn keeps every other commit out between steps, so the records stand unchanged
  /// from the judge to their apply, and the build and the judge each check they still stand where the batch does. None
  /// where the shard's state is gone.
  async fn stage_in(
    &mut self,
    repository: RepositoryId,
    (revision, plans): (Revision, restore::CopyPlans),
    pace: &mut StagingPace,
  ) -> Option<Result<StagedIn, Uncommitted>> {
    let lent = brought(&revision);
    let (checked, record) = match checked_in(repository, lent, revision, pace).await? {
      Ok(checked) => checked,
      Err(refused) => return Some(Err(refused)),
    };
    let built = match self
      .built_in(repository, lent, (&checked, plans, &record), pace)
      .await?
    {
      Ok(built) => built,
      Err(refused) => return Some(Err(refused)),
    };
    self
      .staged_in(repository, lent, (checked, record, built), pace)
      .await
  }

  /// The increment of `checked` built against the batch's scratch member and readied for its judge, a slice a step:
  /// named by its record `record`'s identity, hashed a slice a step ([`identified_in`], A-920 piece 4b); built
  /// ([`build_some_in`]); then its document put in order and the texts it names read ([`readied_in`]). None where the
  /// shard's state is gone.
  async fn built_in(
    &mut self,
    repository: RepositoryId,
    lent: u64,
    (checked, plans, record): (&Checked, restore::CopyPlans, &[u8]),
    pace: &mut StagingPace,
  ) -> Option<Result<Increment, Uncommitted>> {
    let work_identity = identified_in(record, pace).await?;
    let mut at = BuildAt::Begin(plans);
    let built = loop {
      let Some(batch) = self.batch.as_mut() else {
        return Some(Err(Uncommitted::NotHeld));
      };
      #[cfg(test)]
      crate::vcs_store::svn_import::phase::tag("stage.build");
      let stepped = within_records(repository, lent, pace, |state| {
        build_some_in(
          state,
          (repository, batch),
          (checked, &mut at, work_identity),
        )
      })
      .await?;
      match stepped {
        Ok(Some(built)) => break built,
        Ok(None) => {}
        Err(refused) => return Some(Err(refused)),
      }
    };
    readied_in(built, pace).await
  }

  /// [`Staging::stage_in`]'s last steps, each a slice of the shard's budget lending the records' room (A-920 piece 1:
  /// the judge's commit one call of 110 ms at 9,000 files, debug): the increment judged, its verdict committed into the
  /// scratch member a slice at a time, then the records applied and the held table followed, as many of them a step as
  /// its slice holds, so a revision that fits one stages in one step. None where the shard's state is gone.
  async fn staged_in(
    &mut self,
    repository: RepositoryId,
    lent: u64,
    (checked, record, built): (Checked, Vec<u8>, Increment),
    pace: &mut StagingPace,
  ) -> Option<Result<StagedIn, Uncommitted>> {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("stage.judge");
    let growth = grown(&checked);
    let post = post_bytes(&built);
    let mut at = StagingAt::Judging(Box::new(built));
    let mut recording = Some(Recording::new((checked, record, post)));
    loop {
      let stepped = within_records(repository, lent, pace, |state| {
        self.staging_step(state, (repository, growth), (&mut at, &mut recording))
      })
      .await?;
      if let Some(ended) = stepped.transpose() {
        return Some(ended);
      }
    }
  }

  /// One of [`Staging::staged_in`]'s steps, from `at`: None while the revision is not yet staged, `at` where it goes
  /// on; else staged, or past the batch's room. The records are applied in the step the commit ends in where its slice
  /// is not spent, else in a step of their own.
  fn staging_step(
    &mut self,
    state: &mut ShardState,
    (repository, growth): (RepositoryId, u64),
    (at, recording): (&mut StagingAt, &mut ToRecord),
  ) -> Result<Option<StagedIn>, Uncommitted> {
    let deadline = slice_deadline_ns();
    let (judged, recording_now) = match std::mem::replace(at, StagingAt::Committing) {
      StagingAt::Judging(built) => (
        self.judged_in(state, (repository, growth, deadline), *built)?,
        false,
      ),
      StagingAt::Committing => (
        self.commit_in(state, (repository, growth, deadline))?,
        false,
      ),
      StagingAt::Recording => (JudgedIn::Kept, true),
    };
    match judged {
      JudgedIn::Committing => Ok(None),
      JudgedIn::PastRoom(cause) => {
        let record = recording.take().map(|rec| rec.record).unwrap_or_default();
        Ok(Some(StagedIn::PastRoom(cause, record)))
      }
      JudgedIn::Kept if !recording_now && slates_rt::futures::now_ns() >= deadline => {
        *at = StagingAt::Recording;
        Ok(None)
      }
      JudgedIn::Kept => {
        let recording = recording.as_mut().ok_or(Uncommitted::NotHeld)?;
        let recorded = self.record_some(state, repository, (recording, deadline))?;
        if recorded.is_none() {
          *at = StagingAt::Recording;
        }
        Ok(recorded)
      }
    }
  }

  /// [`Staging::staged_in`]'s judge begun, within the records' lent room: the records' room for the revision reserved
  /// and its increment's staging begun in the batch, then stepped until `deadline` ([`Staging::commit_in`]).
  fn judged_in(
    &mut self,
    state: &mut ShardState,
    (repository, growth, deadline): (RepositoryId, u64, u64),
    built: Increment,
  ) -> Result<JudgedIn, Uncommitted> {
    let batch = self.batch.as_mut().ok_or(Uncommitted::NotHeld)?;
    crate::vcs_store::reserve_svn(state, repository, growth)
      .map_err(|available| Uncommitted::Budget { available })?;
    match batch.stage_begin(state, built) {
      Ok(()) => self.commit_in(state, (repository, growth, deadline)),
      Err(refused) => stage_refused(state, (repository, growth), refused).map(JudgedIn::PastRoom),
    }
  }

  /// The staging [`Staging::judged_in`] began (the increment's reservation a slice at a time, its judge, then its
  /// verdict's commit into the scratch member a slice at a time; A-920), stepped until the shard's clock passes
  /// `deadline`, a unit at least: whether it goes on, or ended, the work kept or past the batch's room.
  fn commit_in(
    &mut self,
    state: &mut ShardState,
    (repository, growth, deadline): (RepositoryId, u64, u64),
  ) -> Result<JudgedIn, Uncommitted> {
    let batch = self.batch.as_mut().ok_or(Uncommitted::NotHeld)?;
    match batch.stage_step(state, &mut || slates_rt::futures::now_ns() >= deadline) {
      None => Ok(JudgedIn::Committing),
      Some(Ok(_)) => Ok(JudgedIn::Kept),
      Some(Err(refused)) => {
        stage_refused(state, (repository, growth), refused).map(JudgedIn::PastRoom)
      }
    }
  }

  /// [`Staging::stage_in`]'s last steps, within the records' lent room, until the shard's clock passes `deadline`, a
  /// unit at least (A-920 piece 5: 31 ms at 9,000 files, debug, one call): the texts the revision lets go found a row a
  /// unit, the records applied, the texts it holds found a row a unit, then the held table followed a path a unit and
  /// the record kept. None while more remains.
  fn record_some(
    &mut self,
    state: &mut ShardState,
    repository: RepositoryId,
    (recording, deadline): (&mut Recording, u64),
  ) -> Result<Option<StagedIn>, Uncommitted> {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("stage.recording");
    let mut spent = || slates_rt::futures::now_ns() >= deadline;
    loop {
      match self.record_phase(state, repository, (recording, &mut spent))? {
        Recorded::More => {}
        Recorded::Spent => return Ok(None),
        Recorded::Kept => return Ok(Some(StagedIn::Staged)),
      }
    }
  }

  /// One phase of [`Staging::record_some`], as far as `spent` lets it go.
  fn record_phase(
    &mut self,
    state: &mut ShardState,
    repository: RepositoryId,
    (recording, spent): (&mut Recording, &mut dyn FnMut() -> bool),
  ) -> Result<Recorded, Uncommitted> {
    let records = || {
      state
        .vcs_stores
        .subversion_records(repository)
        .ok_or(Uncommitted::NotHeld)
    };
    let walked = recording.walked;
    let phase = match recording.phase {
      RecordPhase::Before(at) => {
        let records = records()?;
        recording.walk((records, records.youngest(), at), spent)
      }
      RecordPhase::Apply => self.apply_records(state, repository, (recording, spent))?,
      RecordPhase::After(at, revision) => recording.walk((records()?, revision, at), spent),
      RecordPhase::Fold => self.fold_some(recording, spent),
    };
    state.count(
      RECORDING_WALK_UNITS,
      recording.walked.saturating_sub(walked),
    );
    let most = state.refusals.entry(RECORDING_WALK_MOST_FILES).or_insert(0);
    *most = (*most).max(recording.most_found);
    Ok(phase)
  }

  /// The records applied with `recording`'s checked revision a slice at a time until `spent`, a unit at least (A-920
  /// piece 5b: 12-12.5 ms whole at 9,000 files, debug; `Repository::apply_begin`, `apply_step`), counted staged once
  /// applied: the phase after, or the step spent.
  fn apply_records(
    &mut self,
    state: &mut ShardState,
    repository: RepositoryId,
    (recording, spent): (&mut Recording, &mut dyn FnMut() -> bool),
  ) -> Result<Recorded, Uncommitted> {
    let records = state
      .vcs_stores
      .subversion(repository)
      .and_then(|svn| svn.records.as_mut())
      .ok_or(Uncommitted::NotHeld)?;
    let mut applying = match (recording.applying.take(), recording.checked.take()) {
      (Some(applying), _) => applying,
      (None, Some(checked)) => records.apply_begin(checked).map_err(Uncommitted::Step)?,
      (None, None) => return Err(Uncommitted::NotHeld),
    };
    let Some(revision) = records
      .apply_step(&mut applying, spent)
      .map_err(Uncommitted::Step)?
    else {
      recording.applying = Some(applying);
      return Ok(Recorded::Spent);
    };
    self.staged = self.staged.saturating_add(1);
    recording.phase = RecordPhase::After(0, revision);
    Ok(Recorded::after(spent))
  }

  /// The held table following the batch's net effect, a path a unit until `spent`: a path's text from before the batch
  /// let go the first time the batch reaches it; each path's last text held. Then the record kept.
  fn fold_some(&mut self, recording: &mut Recording, spent: &mut dyn FnMut() -> bool) -> Recorded {
    while let Some((path, identity)) = recording.before.pop_first() {
      if self.holding.remove(&path).is_none() && self.released_paths.insert(path.clone()) {
        self.released.push((identity, path));
      }
      if spent() {
        return Recorded::Spent;
      }
    }
    while let Some((path, identity)) = recording.after.pop_first() {
      self.holding.insert(path, identity);
      if spent() {
        return Recorded::Spent;
      }
    }
    self.records.push(core::mem::take(&mut recording.record));
    self.held = self.held.saturating_add(recording.post);
    Recorded::Kept
  }

  /// Lands the batch (module docs) for `cause`, counted: one changeset, then one register entry by `principal`, its
  /// owner. The revisions it committed; refused, the batch abandoned ([`Staging::abandon`]). None where the shard's
  /// state is gone.
  pub(crate) async fn land(
    mut self,
    principal: &Principal,
    cause: Flush,
  ) -> Option<Result<usize, Uncommitted>> {
    let revisions = self.records.len();
    let (mut recorded, timings) = match self.recorded(principal).await? {
      Ok(recorded) => recorded,
      Err(refused) => {
        let _ = crate::state::with_state(|state| self.abandon(state));
        return Some(Err(refused));
      }
    };
    self.applied(&mut recorded, cause, timings).await?;
    #[cfg(test)]
    kill_at_stage_where_set(LandStage::Landed).await;
    Some(Ok(revisions))
  }

  /// The landing's changeset made durable, its texts and scratch member let go and its register entry recorded
  /// ([`Staging::land`]), with when the flush and the commit began. Refused, the refusal, for the caller to abandon the
  /// batch on. None where the shard's state is gone.
  async fn recorded(
    &mut self,
    principal: &Principal,
  ) -> Option<Result<(crate::repository::push::RecordedBatch, (u64, u64)), Uncommitted>> {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.place");
    let repository = self.repository;
    let place = crate::state::with_state(|state| landing::landing_place(state, repository))?;
    let (disk, sequence) = match place {
      Ok(place) => place,
      Err(refused) => return Some(Err(refused)),
    };
    let (landed, flushing, committing) = self
      .land_changeset_timed(&disk, (repository, sequence))
      .await;
    self.let_go(landed.is_ok()).await?;
    let prepared = match self.prepared_if_landed(&landed).await? {
      Ok(prepared) => prepared,
      Err(refused) => return Some(Err(refused)),
    };
    // The versions' held increments published ahead of the register's op, in a step of their own (A-920 13b: inside
    // the op, 5.8 ms of its 10.5 at 9,000 files, debug; published before recorded all the same). A kill between the
    // two leaves an increment no record names, which a recovery gives back as any unnamed hold.
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.publish");
    if landed.is_ok() {
      crate::state::with_state(|state| {
        if crate::verbs::publish_held_ahead(state) {
          state.count(LANDING_PUBLISHED_AHEAD, 1);
        }
      })?;
      super::section_yield().await?;
    }
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.record");
    let recorded = crate::state::with_state(|state| {
      self.record_landed(state, landed, principal, ((repository, sequence), prepared))
    })?;
    Some(recorded.map(|recorded| (recorded, (flushing, committing))))
  }

  /// The batch's texts unpinned where its changeset `landed`, and its scratch member let go, each a unit at a time, a
  /// slice of the shard's budget a step (A-920 6a). None where the shard's state is gone.
  async fn let_go(&mut self, landed: bool) -> Option<()> {
    // Landed: the changeset holding every text the batch put is durable on the node's store, so its texts are no
    // unlanded holders now (ruling (B)), whatever the register answers next. Unpinned before the entry, not at the tail:
    // a kill after the entry never reaches the tail, and the texts are landed all the same (w-perf's red at a55d7cfa6,
    // `store_tests::a_subversion_restart_replays_a_named_text_with_one_released_window`). A text a unit, a slice of the
    // shard's budget a step (A-920 6a: 9,000 texts unpinned in one step, 14.3 ms debug); a kill between slices leaves
    // texts unpinned whose changeset is durable, which is what the landing makes true.
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.unpin");
    if landed {
      let pinned = std::mem::take(&mut self.pinned);
      let mut at = 0usize;
      until_done(|state| {
        state.count(LANDING_UNPIN_SLICES, 1);
        unpin_some(state, &pinned, (&mut at, slice_deadline_ns()))
      })
      .await?;
    }
    // The scratch member let go a unit at a time before the append (A-920 6a: released whole in one step, 16.9 ms
    // debug at 9,000 files): landed or not, its batch commits or abandons next, and neither retires it again.
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.release");
    let begun = crate::state::with_state(|state| {
      self
        .batch
        .as_mut()
        .and_then(|batch| batch.retire_begun(state))
    })?;
    if let Some((lineage, mut release)) = begun {
      // What its units free, gathered over its slices and handed to the daemon's reaper once at its end (A-920): a batch
      // a slice was thousands of small sends, and a reaper slow to wake met them at its bound, which dropped them here.
      let mut reaped = slates_merge::reaped::Reaped::default();
      until_done(|state| {
        state.count(LANDING_RELEASE_STEPS, 1);
        released_some(
          state,
          (lineage, &mut release),
          (&mut reaped, slice_deadline_ns()),
        )
      })
      .await?;
      crate::reaper::reap(reaped);
    }
    Some(())
  }

  /// Each version made ready for the register's op a unit a step where the changeset `landed` (A-920 6b): its increment
  /// encoded, held and its chain entry encoded, never whole in the entry's step ([`Staging::prepared`]). None made where
  /// the changeset did not land; a hold refused, the refusal as the entry's. None where the shard's state is gone.
  async fn prepared_if_landed(
    &mut self,
    landed: &Result<(), Uncommitted>,
  ) -> Option<Result<Vec<crate::repository::push::Prepared>, Uncommitted>> {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.prepare");
    if landed.is_err() {
      return Some(Ok(Vec::new()));
    }
    let prepared = self.prepared().await?;
    Some(prepared.map_err(|refused| Uncommitted::Append(super::AppendRefused::Entry(refused))))
  }

  /// The recorded batch applied and the landing's tail run (each a slice of the shard's budget a step), then the
  /// landing's parts counted from `(flushing, committing)`, when its flush and its commit began. None where the shard's
  /// state is gone.
  async fn applied(
    &mut self,
    recorded: &mut crate::repository::push::RecordedBatch,
    cause: Flush,
    (flushing, committing): (u64, u64),
  ) -> Option<()> {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.apply");
    let (applying, tailing) = apply_recorded(recorded).await?;
    self.land_tail(cause).await?;
    let ended = slates_rt::futures::now_ns();
    crate::state::with_state(|state| {
      state.count(LAND_BATCHES, 1);
      state.count(LAND_FLUSH_NS, committing.saturating_sub(flushing));
      state.count(LAND_COMMIT_NS, applying.saturating_sub(committing));
      state.count(LAND_APPLY_NS, tailing.saturating_sub(applying));
      state.count(LAND_TAIL_NS, ended.saturating_sub(tailing));
    })
  }

  /// Each of the batch's versions made ready for the register's op (A-920 6b, W13.2-D1): single-revision
  /// batches or hosts without a batch-available `BulkPool` helper run the sliced on-shard path
  /// (`prepared_serial`); multi-revision batches with live batch-available helpers run bounded
  /// `O(workers)` waves of zero-clone two-stage parallel preparation (`Increment::encode_step` ->
  /// sequential on-shard `IncrementHold::unit` -> `chain_entry::encode_step`), falling back cleanly
  /// to `prepared_serial_from` if helpers become dedicated/unavailable mid-batch. What a hold was
  /// refused, the holds made before it given back. None where the shard's state is gone.
  async fn prepared(
    &mut self,
  ) -> Option<Result<Vec<crate::repository::push::Prepared>, slates_ipc::protocol::Refusal>> {
    let green = self.green;
    let head =
      crate::state::with_state(|state| state.greens.get(&green).map(|engine| engine.head()))??;
    let staged_len = self.batch.as_ref().map_or(0, ImportBatch::staged);
    if staged_len > 1 && crate::bulk_pool::has_batch_available_worker() {
      return self.prepared_parallel(green, head).await;
    }
    self.prepared_serial(green, head).await
  }

  /// Sliced on-shard preparation for a single-revision batch or 0-worker/occupied host (R8 unified
  /// fallback).
  async fn prepared_serial(
    &self,
    green: DbVolumeId,
    head: u64,
  ) -> Option<Result<Vec<crate::repository::push::Prepared>, slates_ipc::protocol::Refusal>> {
    self.prepared_serial_from(green, head, Vec::new()).await
  }

  /// Sliced on-shard preparation resuming after `ready` already-prepared prefix versions (also used
  /// for mid-batch fallback from [`Self::prepared_parallel`] when `BulkPool` helpers become
  /// unavailable). Cancel-safe via [`SerialPrepareGuard`].
  async fn prepared_serial_from(
    &self,
    green: DbVolumeId,
    head: u64,
    ready: Vec<crate::repository::push::Prepared>,
  ) -> Option<Result<Vec<crate::repository::push::Prepared>, slates_ipc::protocol::Refusal>> {
    let mut guard = SerialPrepareGuard {
      green,
      preparing: Preparing {
        head,
        ready,
        phase: PreparePhase::Begin,
      },
      armed: true,
    };
    let mut refused = None;
    until_done(|state| {
      state.count(LANDING_PREPARE_STEPS, 1);
      let Some(batch) = self.batch.as_ref() else {
        return true;
      };
      #[cfg(test)]
      let large = crate::counting::large_frees();
      let prepared = prepare_some(
        state,
        (batch, green),
        &mut guard.preparing,
        slice_deadline_ns(),
      );
      #[cfg(test)]
      returned::prepared(crate::counting::large_frees().saturating_sub(large));
      match prepared {
        Ok(done) => done,
        Err(refusal) => {
          refused = Some(refusal);
          true
        }
      }
    })
    .await?;
    if let Some(refusal) = refused {
      #[cfg(test)]
      let large = crate::counting::large_frees();
      guard.release_now();
      #[cfg(test)]
      returned::prepared(crate::counting::large_frees().saturating_sub(large));
      return Some(Err(refusal));
    }
    guard.armed = false;
    Some(Ok(core::mem::take(&mut guard.preparing.ready)))
  }

  /// Zero-clone two-stage parallel preparation for multi-revision batches (`W13.2-D1`):
  /// processes staged works in bounded `O(workers)` waves, re-checking
  /// `bulk_pool::has_batch_available_worker()` before each wave, batching reaper sends once per
  /// wave, and holding every live `HeldIncrement` inside a cancel-safe [`ParallelPrepareGuard`].
  async fn prepared_parallel(
    &mut self,
    green: DbVolumeId,
    head: u64,
  ) -> Option<Result<Vec<crate::repository::push::Prepared>, slates_ipc::protocol::Refusal>> {
    #[cfg(test)]
    {
      measure_prepared_large_frees(self.prepared_parallel_inner(green, head)).await
    }
    #[cfg(not(test))]
    {
      self.prepared_parallel_inner(green, head).await
    }
  }

  /// Body of [`Self::prepared_parallel`], wrapped by [`measure_prepared_large_frees`] in tests.
  async fn prepared_parallel_inner(
    &mut self,
    green: DbVolumeId,
    head: u64,
  ) -> Option<Result<Vec<crate::repository::push::Prepared>, slates_ipc::protocol::Refusal>> {
    let mut guard = ParallelPrepareGuard::begin(&mut self.batch, green)?;
    let mut parallel_encoded: u64 = 0;
    while !guard.remaining.is_empty() {
      if !crate::bulk_pool::has_batch_available_worker() {
        let ready = guard.handoff_to_serial();
        if parallel_encoded > 0 {
          crate::state::with_state(|state| {
            state.count(SVN_STAGING_PARALLEL_ENCODED, parallel_encoded);
          })?;
        }
        return self.prepared_serial_from(green, head, ready).await;
      }
      let wave_len = parallel_prepare_wave_len().min(guard.remaining.len());
      let wave_base = head.saturating_add(u64::try_from(guard.ready.len()).unwrap_or(u64::MAX));
      let wave_works: Vec<_> = guard.remaining.drain(..wave_len).collect();
      match run_parallel_prepare_wave(&mut guard, green, wave_base, wave_works).await? {
        Ok(count) => parallel_encoded = parallel_encoded.saturating_add(count),
        Err(refusal) => {
          guard.unwind_now();
          return Some(Err(refusal));
        }
      }
    }
    super::section_yield().await?;
    let ready = guard.finish_into_ready();
    crate::state::with_state(|state| {
      state.count(SVN_STAGING_PARALLEL_ENCODED, parallel_encoded);
    })?;
    Some(Ok(ready))
  }

  /// Lands the batch's changeset at `place` on `disk`: every text the batch's entry names in its Payload is durable
  /// before the entry is appended, so a named text outlives every entry naming it (A-760;
  /// `vcs_store::svn_texts::bring_back_named` relies on it). The landing's outcome, and when its flush began and ended.
  async fn land_changeset_timed(
    &mut self,
    disk: &slates_store::owner::StoreHandle,
    place: (RepositoryId, u64),
  ) -> (Result<(), Uncommitted>, u64, u64) {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.changeset");
    let records = std::mem::take(&mut self.records);
    #[cfg(test)]
    kill_at_stage_where_set(LandStage::BeforeChangeset).await;
    let flushing = slates_rt::futures::now_ns();
    let landed = landing::land_changeset(disk, place, records, &self.carried).await;
    let committing = slates_rt::futures::now_ns();
    // The device's durable flush, the least this shard meets: the bound's `F` (`texts_bound`), as the store's own
    // `sync_data` took it, never the landing's await, which holds the owner's queue and the writes before it.
    if landed.is_ok()
      && let Some(flush_ns) = slates_store::owner::take_landed_flush_ns()
    {
      #[cfg(test)]
      LANDING_AWAITED_NS.with(|awaited| awaited.set(Some(committing.saturating_sub(flushing))));
      flushed_in(flush_ns);
    }
    #[cfg(test)]
    kill_before_entry_where_set().await;
    #[cfg(test)]
    kill_at_stage_where_set(LandStage::BeforeEntry).await;
    (landed, flushing, committing)
  }

  /// The batch's register entry by `principal`, once its changeset `landed` at `sequence`: the batch's texts unpinned
  /// first, then the entry appended, refused `Diverged` where the register moved past `sequence`. The recorded batch,
  /// whose versions are applied next.
  fn record_landed(
    &mut self,
    state: &mut ShardState,
    landed: Result<(), Uncommitted>,
    principal: &Principal,
    ((repository, sequence), prepared): (
      (RepositoryId, u64),
      Vec<crate::repository::push::Prepared>,
    ),
  ) -> Result<crate::repository::push::RecordedBatch, Uncommitted> {
    let green = self.green;
    let give_back = |state: &mut ShardState, prepared, refusal| {
      crate::repository::push::release_prepared(state, green, prepared);
      Err(refusal)
    };
    // Its texts were unpinned once landed, and its scratch member retired, a unit at a time ([`Staging::land`]).
    if let Err(unlanded) = landed {
      return give_back(state, prepared, unlanded);
    }
    if landing::next_sequence(state, repository) != sequence {
      state.count(super::DIVERGED, 1);
      return give_back(state, prepared, Uncommitted::Diverged);
    }
    let reference = landing::reference(sequence);
    if let Err(available) = crate::vcs_store::admit_objects(state, reference.len()) {
      return give_back(state, prepared, Uncommitted::Budget { available });
    }
    let Some(batch) = self.batch.take() else {
      return give_back(state, prepared, Uncommitted::NotHeld);
    };
    let parts = EntryParts {
      objects: reference,
      ..EntryParts::default()
    };
    batch
      .commit(state, (principal, repository), (parts, prepared))
      .map_err(Uncommitted::Append)
  }

  /// A landed batch's tail, once its versions are applied: counted, its green checkpointed and folded to its readers;
  /// then the per-text work a slice of the shard's budget a step, counted (goal 93: a revision of 9,000 files ran its
  /// tail in one step of 580 ms on a debug build): the green's held table follows the batch, then the batch's texts are
  /// given back and let go; then its landing turn given back. None where the shard's state is gone.
  async fn land_tail(&mut self, cause: Flush) -> Option<()> {
    self.tail_folded(cause).await?;
    self.tail_let_go().await
  }

  /// [`Staging::land_tail`]'s first part: the green's identity brought to its head, the batch counted and checkpointed,
  /// and the green folded to its readers' floor, each a slice of the shard's budget a step. None where the shard's
  /// state is gone.
  async fn tail_folded(&mut self, cause: Flush) -> Option<()> {
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.identity");
    let green = self.green;
    // The green's identity brought to its head a slice of the shard's budget a step, counted, before the fold reads it
    // (A-910; goal 93: the fold brought 9,000 changed keys' identity to the head in one step of 482 ms, debug).
    until_done(|state| {
      state.count(TAIL_SLICES, 1);
      identity_some(state, green, slice_deadline_ns())
    })
    .await?;
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.tail_end");
    crate::state::with_state(|state| {
      state.count(cause.counter(), 1);
      crate::vcs_store::svn_import::batch_landed(state, self.repository, (cause, self.bound));
      crate::merge_service::checkpoint_green_in_turns(state, green);
      super::fold_to_readers_begin(state, green);
    })?;
    // The green's fold to its readers' floor a slice of the shard's budget a step (A-920 11a: whole in this section,
    // 7.5-23.4 ms for a landing of 9,001 paths, debug, the release leader of a wide move's landing).
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.fold");
    until_done(|state| super::fold_to_readers_some(state, green, slice_deadline_ns())).await
  }

  /// [`Staging::land_tail`]'s per-text part, a slice of the shard's budget a step: the green's held table follows the
  /// batch, the greens' pending holds applied, the batch's texts given back and the content arena's free pages past the
  /// batch's bound given back; then its landing turn given back. None where the shard's state is gone.
  async fn tail_let_go(&mut self) -> Option<()> {
    let green = self.green;
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.follow");
    let holding: Vec<(ContentIdentity, String)> = std::mem::take(&mut self.holding)
      .into_iter()
      .map(|(path, identity)| (identity, path))
      .collect();
    let mut at = 0usize;
    until_done(|state| {
      state.count(TAIL_SLICES, 1);
      crate::vcs_store::svn_texts::follow_some(
        state,
        green,
        (&self.released, &holding),
        (&mut at, slice_deadline_ns()),
      )
    })
    .await?;
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.holds");
    // The greens' pending holds applied a slice at a time before the first text is given back, so that free decision
    // applies none whole (A-920 7c: the batch's 9,000 named texts' holds, 7.8 ms of its first step, debug).
    until_done(|state| crate::vcs_store::name_holds::apply_some(state, slice_deadline_ns()))
      .await?;
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.give_back");
    let mut at = 0usize;
    until_done(|state| {
      state.count(TAIL_SLICES, 1);
      give_back_put_some(state, &self.put, (&mut at, slice_deadline_ns()))
    })
    .await?;
    // The content arena's resident free pages past what the next batch refills given back, a slice a step (goal 93,
    // main's ruling of 2026-11-25: A-742's rule for the content plane; an import never leaves its shard idle, so the idle
    // purge never ran under it, and git-2000's let-go texts stayed resident as free pages, 204 MB of a 438 MB daemon).
    // The keep is the batch's own bound: a batch takes at most that before it lands, so pages kept past it are pages no
    // batch of this import refills (`texts_bound`).
    #[cfg(test)]
    crate::vcs_store::svn_import::phase::tag("landing.purge");
    let keep = usize::try_from(self.bound.bytes).unwrap_or(usize::MAX);
    until_done(|state| !give_back_past(state, keep)).await?;
    crate::state::with_state(|state| {
      self.put.clear();
      if let Some(turn) = self.turn.take() {
        turn.give_back(state);
      }
    })
  }

  /// Gives the batch up (module docs): its scratch member and the content store's holds given back, the records made
  /// again from what the register names, the landing turn given back.
  pub(crate) fn abandon(mut self, state: &mut ShardState) {
    let repository = self.repository;
    if let Some(batch) = self.batch.take() {
      batch.abandon(state);
    }
    crate::vcs_store::name_holds::unpin_texts(state, &std::mem::take(&mut self.pinned));
    super::release_texts(state, None, &self.put);
    self.put.clear();
    if self.staged > 0 {
      crate::vcs_store::rebuild(state, repository);
    }
    if let Some(turn) = self.turn.take() {
      turn.give_back(state);
    }
  }
}

/// Reconstructs `Revision` from its already-encoded `Record::Revision` bytes on the rare
/// `StagedIn::PastRoom` deferral branch, eliminating happy-path `Revision::clone()` (W13.2-D1).
fn decode_deferred_revision(record: &[u8]) -> Result<Revision, Uncommitted> {
  match slates_svn::commit::record::Record::decode(record) {
    Ok(slates_svn::commit::record::Record::Revision(revision)) => Ok(revision),
    _ => Err(Uncommitted::Diverged),
  }
}

/// Measures every Shard 0 large free (`>= LARGE_BYTES`) made across all polls and cancellation
/// drop of `fut` without attributing unrelated sibling tasks that run while `fut` is parked.
#[cfg(test)]
async fn measure_prepared_large_frees<F: core::future::Future>(fut: F) -> F::Output {
  struct Finish(core::cell::Cell<Option<u64>>);
  impl Drop for Finish {
    fn drop(&mut self) {
      if let Some(before) = self.0.get() {
        returned::prepared(crate::counting::large_frees().saturating_sub(before));
      }
    }
  }
  struct Begin<'a>(&'a Finish);
  impl Drop for Begin<'_> {
    fn drop(&mut self) {
      self.0.0.set(Some(crate::counting::large_frees()));
    }
  }
  let finish = Finish(core::cell::Cell::new(None));
  let mut fut = core::pin::pin!(fut);
  let _begin = Begin(&finish);
  core::future::poll_fn(|cx| {
    let large = crate::counting::large_frees();
    let poll = fut.as_mut().poll(cx);
    returned::prepared(crate::counting::large_frees().saturating_sub(large));
    poll
  })
  .await
}

/// Owned heap buffer whose `Drop` routes any non-empty allocation to the daemon's reaper instead of
/// freeing `>= 64 KiB` inline on Shard 0 (A-920), including on `BatchRunner::finish`, inline
/// fallback, or mid-await task cancellation.
struct ReapedBuf<T: Send + 'static>(Vec<T>);

impl<T: Send + 'static> Default for ReapedBuf<T> {
  fn default() -> Self {
    Self(Vec::new())
  }
}

impl<T: Send + 'static> ReapedBuf<T> {
  fn take(&mut self) -> Vec<T> {
    core::mem::take(&mut self.0)
  }
}

impl<T: Send + 'static> Drop for ReapedBuf<T> {
  fn drop(&mut self) {
    let_go(core::mem::take(&mut self.0));
  }
}

/// Accumulates freed wave buffers and guarantees a single batched [`crate::reaper::reap`] send on
/// normal exit, refusal, or mid-await cancellation (never overflowing `reaper::queue_bound`).
#[derive(Default)]
struct ReapOnDrop(slates_merge::reaped::Reaped);

impl Drop for ReapOnDrop {
  fn drop(&mut self) {
    crate::reaper::reap(core::mem::take(&mut self.0));
  }
}

/// Releases an opened increment stage (strictly scoped to `active_stage`) and any already-held
/// increments in `to_release` back into `ShardState`.
fn release_prepare_state(
  green: DbVolumeId,
  active_stage: Option<[u8; 32]>,
  to_release: Vec<crate::repository::push::Prepared>,
) {
  if active_stage.is_none() && to_release.is_empty() {
    return;
  }
  let _ = crate::state::with_state_counted(|state| {
    if let Some(manifest) = active_stage {
      crate::merge_service::abandon_increment_stage(state, green, &manifest);
    }
    if !to_release.is_empty() {
      crate::repository::push::release_prepared(state, green, to_release);
    }
  });
}

/// Cancel-safe RAII guard for [`Staging::prepared_serial_from`]: releases already-prepared
/// `HeldIncrement`s and any opened increment stage on refusal or mid-await cancellation.
struct SerialPrepareGuard {
  green: DbVolumeId,
  preparing: Preparing,
  armed: bool,
}

impl SerialPrepareGuard {
  fn release_now(&mut self) {
    self.armed = false;
    let mut reaped = ReapOnDrop::default();
    let mut to_release = core::mem::take(&mut self.preparing.ready);
    let mut active_stage = None;
    match core::mem::replace(&mut self.preparing.phase, PreparePhase::Begin) {
      PreparePhase::Begin => {}
      PreparePhase::Encoding(encoding, _) => reaped.0.whole(Box::new(encoding)),
      PreparePhase::Holding(encoded, hold) => {
        active_stage = hold.opened_manifest();
        push_reaped(&mut reaped.0, encoded);
        reaped.0.whole(Box::new(hold));
      }
      PreparePhase::Entry(held, encoding, _) => {
        let version = self
          .preparing
          .head
          .saturating_add(u64::try_from(to_release.len()).unwrap_or(u64::MAX))
          .saturating_add(1);
        to_release.push(crate::repository::push::Prepared {
          version,
          held,
          entry: Vec::new(),
        });
        reaped.0.whole(Box::new(encoding));
      }
    }
    for item in &mut to_release {
      push_reaped(&mut reaped.0, core::mem::take(&mut item.entry));
    }
    release_prepare_state(self.green, active_stage, to_release);
  }
}

impl Drop for SerialPrepareGuard {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    #[cfg(test)]
    let large = crate::counting::large_frees();
    self.release_now();
    #[cfg(test)]
    returned::prepared(crate::counting::large_frees().saturating_sub(large));
  }
}

/// Cancel-safe RAII guard for [`Staging::prepared_parallel`]: owns the moved-out staged works,
/// every completed [`crate::repository::push::Prepared`] from prior waves, every in-flight
/// `(version, HeldIncrement)` of the active wave (kept on Shard 0 even while `BulkPool` encodes
/// chain entries), the manifest identity of any open increment stage, and any unheld wave buffers.
/// On drop-without-disarm, releases every held increment and its opened stage into `ShardState`,
/// reaps remaining buffers in one batch, and restores staged works.
struct ParallelPrepareGuard<'a> {
  batch: &'a mut Option<ImportBatch>,
  green: DbVolumeId,
  done_staged: Vec<crate::import_batch::Staged>,
  ready: Vec<crate::repository::push::Prepared>,
  wave_held: Vec<(u64, crate::merge_service::HeldIncrement)>,
  wave_staged: Vec<crate::import_batch::Staged>,
  wave_encoded: std::collections::VecDeque<(crate::import_batch::Staged, ReapedBuf<u8>)>,
  remaining: std::collections::VecDeque<crate::import_batch::Staged>,
  active_stage_manifest: Option<[u8; 32]>,
  armed: bool,
}

impl<'a> ParallelPrepareGuard<'a> {
  fn begin(batch: &'a mut Option<ImportBatch>, green: DbVolumeId) -> Option<Self> {
    let staged_works = batch.as_mut()?.take_staged_works();
    Some(Self {
      batch,
      green,
      done_staged: Vec::with_capacity(staged_works.len()),
      ready: Vec::with_capacity(staged_works.len()),
      wave_held: Vec::new(),
      wave_staged: Vec::new(),
      wave_encoded: std::collections::VecDeque::new(),
      remaining: staged_works.into(),
      active_stage_manifest: None,
      armed: true,
    })
  }

  /// Restores all works currently on Shard 0 into `self.batch` in original order and collects any
  /// unheld wave buffers into `reaped`.
  fn restore_into_batch(&mut self, reaped: &mut slates_merge::reaped::Reaped) {
    let mut restored = core::mem::take(&mut self.done_staged);
    restored.append(&mut self.wave_staged);
    for (staged, mut buf) in self.wave_encoded.drain(..) {
      push_reaped(reaped, buf.take());
      restored.push(staged);
    }
    restored.extend(self.remaining.drain(..));
    if let Some(batch) = self.batch.as_mut() {
      batch.restore_staged_works(restored);
    }
  }

  /// Releases all held increments across completed waves and the active wave, abandons this
  /// guard's opened increment stage if any, reaps remaining buffers in one batch, restores staged
  /// works, and disarms the guard.
  fn unwind_now(&mut self) {
    self.armed = false;
    let mut reaped = ReapOnDrop::default();
    self.restore_into_batch(&mut reaped.0);
    let mut to_release = core::mem::take(&mut self.ready);
    for (version, held) in self.wave_held.drain(..) {
      to_release.push(crate::repository::push::Prepared {
        version,
        held,
        entry: Vec::new(),
      });
    }
    for item in &mut to_release {
      push_reaped(&mut reaped.0, core::mem::take(&mut item.entry));
    }
    release_prepare_state(self.green, self.active_stage_manifest.take(), to_release);
  }

  /// Restores all staged works in exact original order and hands the already-prepared prefix to
  /// [`Staging::prepared_serial_from`] when `BulkPool` helpers become unavailable mid-batch.
  fn handoff_to_serial(mut self) -> Vec<crate::repository::push::Prepared> {
    let mut reaped = ReapOnDrop::default();
    self.restore_into_batch(&mut reaped.0);
    self.armed = false;
    core::mem::take(&mut self.ready)
  }

  /// Restores all completed staged works into `self.batch`, disarms the guard, and returns `ready`.
  fn finish_into_ready(mut self) -> Vec<crate::repository::push::Prepared> {
    if let Some(batch) = self.batch.as_mut() {
      batch.restore_staged_works(core::mem::take(&mut self.done_staged));
    }
    self.armed = false;
    core::mem::take(&mut self.ready)
  }
}

impl Drop for ParallelPrepareGuard<'_> {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    #[cfg(test)]
    let large = crate::counting::large_frees();
    self.unwind_now();
    #[cfg(test)]
    returned::prepared(crate::counting::large_frees().saturating_sub(large));
  }
}

/// Derived: bounded `O(workers)` wave width for [`Staging::prepared_parallel`], keeping peak
/// uncharged encoded increment buffers bounded while double-buffering every live helper worker
/// (`INBOX_SLOTS`, R3).
fn parallel_prepare_wave_len() -> usize {
  crate::bulk_pool::worker_count()
    .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
    .max(crate::bulk_pool::INBOX_SLOTS)
}

/// Runs one bounded `O(workers)` wave of two-stage parallel preparation: parallel increment encode
/// -> sequential paced on-shard holds -> parallel chain-entry encode.
async fn run_parallel_prepare_wave(
  guard: &mut ParallelPrepareGuard<'_>,
  green: DbVolumeId,
  wave_base: u64,
  wave_works: Vec<crate::import_batch::Staged>,
) -> Option<Result<u64, slates_ipc::protocol::Refusal>> {
  let wave_len = wave_works.len();
  if let Err(refusal) = parallel_encode_increments(guard, wave_works).await? {
    return Some(Err(refusal));
  }
  if let Err(refusal) = hold_encoded_increments(guard, green, wave_base).await? {
    return Some(Err(refusal));
  }
  if let Err(refusal) = parallel_encode_entries(guard).await? {
    return Some(Err(refusal));
  }
  Some(Ok(u64::try_from(wave_len).unwrap_or(u64::MAX)))
}

/// Output of one Stage 1 [`BulkPool`] increment-encoding job.
struct EncodedIncrementItem {
  idx: usize,
  item: crate::import_batch::Staged,
  encoded: ReapedBuf<u8>,
  outgrown: Option<ReapedBuf<u8>>,
}

/// Output of one Stage 2 [`BulkPool`] chain-entry-encoding job.
struct EncodedEntryItem {
  idx: usize,
  staged: crate::import_batch::Staged,
  entry: Vec<u8>,
  room: ReapedBuf<u32>,
  outgrown: Option<ReapedBuf<u32>>,
}

/// Stage 1 of one parallel prepare wave: encodes every staged [`Increment`] in `wave_works` across
/// `BulkPool`, seeding item 0 with the shard's kept [`IncrementBuffer`] (`u8`) and batching any
/// outgrown buffers into one reaper send.
async fn parallel_encode_increments(
  guard: &mut ParallelPrepareGuard<'_>,
  wave_works: Vec<crate::import_batch::Staged>,
) -> Option<Result<(), slates_ipc::protocol::Refusal>> {
  let expected_len = wave_works.len();
  let (kept_buf, kept_room) = with_state_off_cpu(|state| {
    let buf = IncrementBuffer::take::<u8>(state);
    let room = buf.capacity();
    (buf, room)
  })?;
  let mut kept_slot = Some(ReapedBuf(kept_buf));
  let jobs: Vec<_> = wave_works
    .into_iter()
    .enumerate()
    .map(|(idx, item)| {
      let seed = if idx == 0 {
        kept_slot.take().unwrap_or_default()
      } else {
        ReapedBuf::default()
      };
      (idx, item, seed)
    })
    .collect();
  let results = crate::bulk_pool::run_batch(jobs, |(idx, item, mut seed)| {
    let mut encoding = slates_merge::engine::IncrementEncoding::with_buffer(seed.take());
    let encoded = loop {
      if let Some(done) = item
        .increment
        .encode_step(&mut encoding, usize::MAX, &mut || false)
      {
        break done;
      }
    };
    let outgrown = encoding.take_outgrown().map(ReapedBuf);
    EncodedIncrementItem {
      idx,
      item,
      encoded: ReapedBuf(encoded),
      outgrown,
    }
  })
  .await;
  settle_encoded_increments(guard, expected_len, kept_room, results)
}

/// Settles Stage 1 [`BulkPool`] increment-encoding results on Shard 0, batching any excess outgrown
/// buffers into one [`ReapOnDrop`] send and verifying `results.len() == expected_len`.
fn settle_encoded_increments(
  guard: &mut ParallelPrepareGuard<'_>,
  expected_len: usize,
  kept_room: usize,
  results: Vec<EncodedIncrementItem>,
) -> Option<Result<(), slates_ipc::protocol::Refusal>> {
  let mut reaped = ReapOnDrop::default();
  let mut first_outgrown = None;
  let results_len = results.len();
  for finished in results {
    collect_wave_outgrown(
      finished.idx,
      finished.outgrown,
      &mut first_outgrown,
      &mut reaped.0,
    );
    guard
      .wave_encoded
      .push_back((finished.item, finished.encoded));
  }
  with_state_off_cpu(|state| {
    IncrementBuffer::began_into(state, first_outgrown, kept_room, &mut reaped.0);
  })?;
  if results_len != expected_len {
    return Some(Err(slates_ipc::protocol::Refusal::ContentUnavailable));
  }
  Some(Ok(()))
}

/// Routes an optional worker `outgrown` buffer either into `first_outgrown` (`idx == 0`, the seeded
/// shard buffer) or into the wave's batched `reaped` queue (`idx > 0`).
fn collect_wave_outgrown<T: Send + 'static>(
  idx: usize,
  outgrown: Option<ReapedBuf<T>>,
  first_outgrown: &mut Option<Vec<T>>,
  reaped: &mut slates_merge::reaped::Reaped,
) {
  let Some(mut extra) = outgrown else {
    return;
  };
  if idx == 0 {
    *first_outgrown = Some(extra.take());
  } else {
    push_reaped(reaped, extra.take());
  }
}

/// Middle stage of one parallel prepare wave: holds each encoded increment sequentially on Shard 0
/// via [`crate::merge_service::IncrementHold::unit`] under A-783 adaptive pacing, keeping every
/// unheld `(Staged, ReapedBuf)` inside `guard.wave_encoded` across `.await` points and every live
/// `HeldIncrement` inside `guard.wave_held`, collecting displaced/unkept buffers into one batched
/// reaper send per wave.
async fn hold_encoded_increments(
  guard: &mut ParallelPrepareGuard<'_>,
  green: DbVolumeId,
  wave_base: u64,
) -> Option<Result<(), slates_ipc::protocol::Refusal>> {
  let mut pace = StagingPace::begin();
  let mut reaped = ReapOnDrop::default();
  let mut idx = 0usize;
  while !guard.wave_encoded.is_empty() {
    let version = wave_base
      .saturating_add(u64::try_from(idx).unwrap_or(u64::MAX))
      .saturating_add(1);
    idx = idx.saturating_add(1);
    let held = match hold_front_encoded(guard, green, version, &mut pace).await? {
      Ok(held) => held,
      Err(refusal) => return Some(Err(refusal)),
    };
    finish_held_encoded(guard, version, held, &mut reaped.0)?;
    if !guard.wave_encoded.is_empty() {
      pace.maybe_yield().await?;
    }
  }
  Some(Ok(()))
}

/// Borrows the front encoded buffer in `guard.wave_encoded` (leaving its `Staged` owned by `guard`
/// across every `.await` so mid-await cancellation restores it without Shard-0 large frees) and
/// drives [`hold_one_encoded`] for `version`.
async fn hold_front_encoded(
  guard: &mut ParallelPrepareGuard<'_>,
  green: DbVolumeId,
  version: u64,
  pace: &mut StagingPace,
) -> Option<Result<crate::merge_service::HeldIncrement, slates_ipc::protocol::Refusal>> {
  let Some((_, encoded)) = guard.wave_encoded.front() else {
    return Some(Err(slates_ipc::protocol::Refusal::ContentUnavailable));
  };
  hold_one_encoded(
    green,
    version,
    &encoded.0,
    &mut guard.active_stage_manifest,
    pace,
  )
  .await
}

/// Moves the held front `(Staged, ReapedBuf)` from `guard.wave_encoded` into `guard.wave_staged`,
/// records `(version, held)` in `guard.wave_held`, and returns its encoded buffer to the shard's
/// kept buffer or `reaped`.
fn finish_held_encoded(
  guard: &mut ParallelPrepareGuard<'_>,
  version: u64,
  held: crate::merge_service::HeldIncrement,
  reaped: &mut slates_merge::reaped::Reaped,
) -> Option<()> {
  let Some((staged, mut encoded)) = guard.wave_encoded.pop_front() else {
    return Some(());
  };
  guard.wave_held.push((version, held));
  guard.wave_staged.push(staged);
  with_state_off_cpu(|state| {
    IncrementBuffer::give_back_into(state, encoded.take(), reaped);
  })
}

/// Drives [`crate::merge_service::IncrementHold::unit`] for one encoded increment under A-783 pacing,
/// mirroring the hold's currently opened stage manifest into `active_stage_manifest` so
/// [`ParallelPrepareGuard::unwind_now`] abandons only the stage opened by this hold.
async fn hold_one_encoded(
  green: DbVolumeId,
  version: u64,
  encoded: &[u8],
  active_stage_manifest: &mut Option<[u8; 32]>,
  pace: &mut StagingPace,
) -> Option<Result<crate::merge_service::HeldIncrement, slates_ipc::protocol::Refusal>> {
  *active_stage_manifest = None;
  let mut hold = crate::merge_service::IncrementHold::begin(green, version);
  loop {
    let stepped = with_state_off_cpu(|state| {
      state.count(LANDING_PREPARE_STEPS, 1);
      let chunk = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
      hold.unit(state, (encoded, chunk))
    })?;
    *active_stage_manifest = hold.opened_manifest();
    if let Some(done) = stepped {
      *active_stage_manifest = None;
      return Some(done);
    }
    pace.maybe_yield().await?;
  }
}

/// Stage 2 of one parallel prepare wave: encodes every chain entry in parallel across `BulkPool`
/// using only `Copy` `held.inputs` (keeping every live `HeldIncrement` inside `guard.wave_held` on
/// Shard 0 for cancel-safety), wrapping worker scratch and returned rooms in [`ReapedBuf<u32>`],
/// and batching all excess index rooms into one reaper send.
async fn parallel_encode_entries(
  guard: &mut ParallelPrepareGuard<'_>,
) -> Option<Result<(), slates_ipc::protocol::Refusal>> {
  let expected_len = guard.wave_staged.len();
  let (kept_idx, kept_room) = with_state_off_cpu(|state| {
    let room = IncrementBuffer::take::<u32>(state);
    let capacity = room.capacity();
    (room, capacity)
  })?;
  let mut kept_slot = Some(ReapedBuf(kept_idx));
  let jobs: Vec<_> = guard
    .wave_staged
    .drain(..)
    .zip(guard.wave_held.iter().map(|(_, held)| held.inputs))
    .enumerate()
    .map(|(idx, (staged, inputs))| {
      let seed = if idx == 0 { kept_slot.take() } else { None };
      (idx, staged, inputs, seed)
    })
    .collect();
  let results = crate::bulk_pool::run_batch_with_state::<_, _, ReapedBuf<u32>, _>(
    jobs,
    |scratch, (idx, staged, inputs, seed)| {
      let room = seed.map_or_else(|| scratch.take(), |mut seeded| seeded.take());
      let mut encoding = slates_merge::chain_entry::encoding_in(inputs, staged.identity, room);
      let entry = loop {
        if let Some(done) = slates_merge::chain_entry::encode_step(
          (&staged.increment, &staged.applied),
          &mut encoding,
          &mut || false,
        ) {
          break done;
        }
      };
      let (returned_room, outgrown) = encoding.into_room();
      EncodedEntryItem {
        idx,
        staged,
        entry,
        room: ReapedBuf(returned_room),
        outgrown: outgrown.map(ReapedBuf),
      }
    },
  )
  .await;
  settle_encoded_entries(guard, expected_len, kept_room, results)
}

/// Completes Stage 2 of one parallel prepare wave on Shard 0: validates `results.len() == expected`,
/// pairs entries with `guard.wave_held`, returns the largest `u32` room to [`IncrementBuffer`], and
/// sends all other rooms/outgrown buffers in one batched [`ReapOnDrop`].
fn settle_encoded_entries(
  guard: &mut ParallelPrepareGuard<'_>,
  expected_len: usize,
  kept_room: usize,
  results: Vec<EncodedEntryItem>,
) -> Option<Result<(), slates_ipc::protocol::Refusal>> {
  let mut reaped = ReapOnDrop::default();
  if results.len() != expected_len || guard.wave_held.len() != expected_len {
    unwind_mismatched_entries(guard, results, &mut reaped.0);
    return Some(Err(slates_ipc::protocol::Refusal::ContentUnavailable));
  }
  let mut first_outgrown = None;
  let mut rooms = Vec::with_capacity(results.len());
  for (mut finished, (version, held)) in results.into_iter().zip(guard.wave_held.drain(..)) {
    collect_wave_outgrown(
      finished.idx,
      finished.outgrown,
      &mut first_outgrown,
      &mut reaped.0,
    );
    rooms.push(finished.room.take());
    guard.done_staged.push(finished.staged);
    guard.ready.push(crate::repository::push::Prepared {
      version,
      held,
      entry: finished.entry,
    });
  }
  with_state_off_cpu(|state| {
    IncrementBuffer::began_into(state, first_outgrown, kept_room, &mut reaped.0);
    for room in rooms {
      IncrementBuffer::give_back_into(state, room, &mut reaped.0);
    }
  })?;
  Some(Ok(()))
}

/// Restores staged works and batches worker buffers into `reaped` when Stage 2 returned fewer
/// entries than submitted.
fn unwind_mismatched_entries(
  guard: &mut ParallelPrepareGuard<'_>,
  results: Vec<EncodedEntryItem>,
  reaped: &mut slates_merge::reaped::Reaped,
) {
  for mut finished in results {
    push_reaped(reaped, finished.room.take());
    if let Some(mut extra) = finished.outgrown {
      push_reaped(reaped, extra.take());
    }
    guard.wave_staged.push(finished.staged);
  }
}

/// What a revision's staging brings back whole before it stages ([`brought_for_staging`]).
struct BroughtForStaging {
  /// The stored texts its rows name that the content store had let go.
  texts: Vec<ContentIdentity>,
  /// Its copies' restore plans.
  plans: restore::CopyPlans,
  /// The texts those plans set back.
  restoring: Vec<ContentIdentity>,
}

/// What staging `revision` brings back whole first ([`Staging::stage_deferred`]): the stored texts its rows name that the
/// content store let go, its copies' restore plans, and the texts those plans set back, in that order. A refusal gives
/// back what was brought before it; `None` where the store went away.
async fn brought_for_staging(
  repository: RepositoryId,
  revision: &Revision,
) -> Option<Result<BroughtForStaging, Uncommitted>> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("stage.bringing");
  let texts = match super::bring_stored(repository, &revision.record.changes).await? {
    Ok(brought) => brought,
    Err(refused) => return Some(Err(refused)),
  };
  let plans = match restore::plan(repository, &revision.record.changes).await? {
    Ok(plans) => plans,
    Err(refused) => {
      let _ = crate::state::with_state(|state| super::release_texts(state, None, &texts));
      return Some(Err(refused));
    }
  };
  match super::bring_texts(repository, restore::texts_of(&plans).into_iter()).await? {
    Ok(restoring) => Some(Ok(BroughtForStaging {
      texts,
      plans,
      restoring,
    })),
    Err(refused) => {
      let _ = crate::state::with_state(|state| super::release_texts(state, None, &texts));
      Some(Err(refused))
    }
  }
}

/// A recorded batch applied: the batch is the register's now, its versions applied to the green a slice a turn
/// (`RecordedBatch`), the landing turn and the import's read gate held until the last; a kill between slices recovers
/// from the record. When the apply began and ended; None where the shard's state is gone.
async fn apply_recorded(
  recorded: &mut crate::repository::push::RecordedBatch,
) -> Option<(u64, u64)> {
  #[cfg(test)]
  kill_at_stage_where_set(LandStage::BeforeApply).await;
  let applying = slates_rt::futures::now_ns();
  apply_slices(recorded).await?;
  slates_rt::futures::yield_now().await;
  #[cfg(test)]
  kill_at_stage_where_set(LandStage::BeforeTail).await;
  Some((applying, slates_rt::futures::now_ns()))
}

/// Applies a recorded batch's versions to its green ([`crate::repository::push::RecordedBatch::apply_slice`]), each slice
/// a step of its own and the first apart from the commit (goal 93: a revision of 9,000 files applied its last slice and
/// ran the tail in one poll of 833 ms on a debug build). None where the shard's state is gone.
async fn apply_slices(recorded: &mut crate::repository::push::RecordedBatch) -> Option<()> {
  let mut slices = 0usize;
  loop {
    #[cfg(test)]
    kill_at_commit_slice_where_set(slices).await;
    slates_rt::futures::yield_now().await;
    if crate::state::with_state(|state| recorded.apply_slice(state))?.is_some() {
      return Some(());
    }
    slices = slices.saturating_add(1);
  }
}

#[cfg(test)]
mod charge_tests {
  use std::collections::BTreeMap;

  use slates_svn::commit::revision::Revision;
  use slates_svn::index::RevisionRecord;

  /// Shape: a revision's property bytes, its contents' bytes and its stored texts' lengths, each apart from the others.
  const PROPERTY: (&[u8], &[u8]) = (b"svn:log", b"one");
  /// Shape: see [`PROPERTY`].
  const CONTENT: usize = 100;
  /// Shape: see [`PROPERTY`].
  const STORED: [u64; 2] = [1_000, 10_000];

  /// Goal 93, A-862 (main 01a20182's ruling of 2026-11-22 06:22: a double charge refuses a batch that fits and makes
  /// the admission's figures lie). Do: charge a revision bringing a property, a content of [`CONTENT`] bytes and two
  /// texts named stored, as the import's sink put them into the content store before its batch judges it. Expect: its
  /// property and content twice (into the store and again in its increment's post-state), its texts once (the
  /// post-state alone: the shard charged them in the content store already). Failing first: f159578c3 charged the
  /// texts twice too.
  #[test]
  fn a_revisions_texts_already_in_the_store_are_charged_once() {
    let revision = Revision {
      head: 0,
      record: RevisionRecord {
        transaction: "0-0".to_owned(),
        changes: Vec::new(),
      },
      properties: BTreeMap::from([(PROPERTY.0.to_vec(), PROPERTY.1.to_vec())]),
      contents: BTreeMap::from([([1; 32], vec![0; CONTENT])]),
      stored: BTreeMap::from([([2; 32], STORED[0]), ([3; 32], STORED[1])]),
      lock_entries: Vec::new(),
    };
    let brought = u64::try_from(PROPERTY.0.len() + PROPERTY.1.len() + CONTENT).unwrap();
    assert_eq!(
      super::admission_charge(&revision),
      2 * brought + STORED[0] + STORED[1]
    );
  }
}

#[cfg(test)]
mod w13_2_d1_staging_tests {
  use std::collections::BTreeMap;

  use slates_svn::commit::record::{Record, RevisionEncoding};
  use slates_svn::commit::revision::Revision;
  use slates_svn::index::{
    Action, ChangedPath, ContentIdentity, CopySource, NodeKind, PropertyList, RevisionRecord, Text,
  };
  use slates_svn::lock::{AprTime, Lock, LockEntry, LockToken};

  use super::{
    SVN_STAGING_IDLE_YIELDS_SKIPPED, SVN_STAGING_PARALLEL_ENCODED, StagingPace,
    decode_deferred_revision, returned,
  };
  use crate::repository::svn_commit::Uncommitted;
  use crate::repository::svn_commit::tests::{on, stored};
  use crate::vcs_store::svn_import::tests::{FULL, FULL_LAST, imported, subversion};

  /// Shape: a non-empty property list payload for the `StagedIn::PastRoom` round-trip test.
  const PROP_BYTES: &[u8] = b"K 13\nsvn:mergeinfo\nV 8\n/trunk:1\nEND\n";

  /// Shape: a stored text body whose BLAKE3 identity and size are referenced by a row.
  const TEXT_BYTES: &[u8] = b"staging-past-room-round-trip-payload";

  /// Shape: a content slice size used to drive `RevisionEncoding::step` across multiple steps.
  const ENCODE_SLICE: usize = 7;

  /// W13.2-D1 (c): Do: build a rich `Revision` exercising every encoded field (head, transaction,
  /// copyfrom, text, held property list with mergeinfo, empty/unchanged property lists, rev props,
  /// contents, stored texts, set and removed lock entries), encode it with `RevisionEncoding` as
  /// `stage_in` does, and decode via `decode_deferred_revision`; also feed truncated, corrupt, and
  /// non-revision (`Record::Uuid`) bytes. Expect: `decode_deferred_revision` reproduces `Revision`
  /// identically without cloning on the happy path, and every hostile or wrong-kind payload
  /// refuses with `Err(Uncommitted::Diverged)`.
  #[test]
  fn w13_2_d1_past_room_record_decode_reproduces_revision() {
    let prop_id: ContentIdentity = *blake3::hash(PROP_BYTES).as_bytes();
    let text_id: ContentIdentity = *blake3::hash(TEXT_BYTES).as_bytes();
    let token_a = LockToken::drawn([0xA1; 16]);
    let token_b = LockToken::drawn([0xB2; 16]);
    let revision = Revision {
      head: 42,
      record: RevisionRecord {
        transaction: "42-1a".to_owned(),
        changes: vec![
          ChangedPath {
            path: "trunk/doc.txt".to_owned(),
            action: Action::Add,
            kind: NodeKind::File,
            copy_from: None,
            text: Some(Text {
              identity: text_id,
              md5: [0x11; 16],
              sha1: [0x22; 20],
              size: u64::try_from(TEXT_BYTES.len()).unwrap(),
            }),
            properties: Some(PropertyList::Held {
              identity: prop_id,
              has_mergeinfo: true,
            }),
            mergeinfo_modified: true,
          },
          ChangedPath {
            path: "branches/copy.txt".to_owned(),
            action: Action::Replace,
            kind: NodeKind::File,
            copy_from: Some(CopySource {
              path: "trunk/old.txt".to_owned(),
              revision: 7,
            }),
            text: None,
            properties: Some(PropertyList::Empty),
            mergeinfo_modified: false,
          },
          ChangedPath {
            path: "branches/dir".to_owned(),
            action: Action::Modify,
            kind: NodeKind::Directory,
            copy_from: None,
            text: None,
            properties: None,
            mergeinfo_modified: false,
          },
          ChangedPath {
            path: "trunk/gone.txt".to_owned(),
            action: Action::Delete,
            kind: NodeKind::File,
            copy_from: None,
            text: None,
            properties: None,
            mergeinfo_modified: false,
          },
        ],
      },
      properties: BTreeMap::from([
        (b"svn:author".to_vec(), b"ada".to_vec()),
        (
          b"svn:date".to_vec(),
          b"2026-12-09T17:00:00.000000Z".to_vec(),
        ),
        (b"svn:log".to_vec(), b"past-room zero-clone check".to_vec()),
      ]),
      contents: BTreeMap::from([(prop_id, PROP_BYTES.to_vec())]),
      stored: BTreeMap::from([(text_id, u64::try_from(TEXT_BYTES.len()).unwrap())]),
      lock_entries: vec![
        LockEntry::Set(Lock {
          path: "trunk/doc.txt".to_owned(),
          token: token_a,
          owner: "ada".to_owned(),
          comment: Some("locked".to_owned()),
          is_dav_comment: true,
          created: AprTime(1_796_835_600_000_000),
          expires: Some(AprTime(1_796_839_200_000_000)),
        }),
        LockEntry::Removed {
          path: "trunk/gone.txt".to_owned(),
          token: token_b,
        },
      ],
    };

    let mut encoding = RevisionEncoding::default();
    while !encoding.step(&revision, ENCODE_SLICE) {}
    let encoded = encoding.into_bytes();

    let decoded = decode_deferred_revision(&encoded).expect("valid encoded revision");
    assert_eq!(decoded, revision);

    let truncated = &encoded[..encoded.len() / 2];
    assert!(matches!(
      decode_deferred_revision(truncated),
      Err(Uncommitted::Diverged)
    ));
    let mut flipped = encoded;
    let last = flipped.len() - 1;
    flipped[last] ^= 0xFF;
    assert!(matches!(
      decode_deferred_revision(&flipped),
      Err(Uncommitted::Diverged)
    ));
    let uuid = slates_svn::dump::Uuid::parse(b"00000000-0000-4000-8000-00000000d109").unwrap();
    let wrong_kind = Record::Uuid(uuid).encode();
    assert!(matches!(
      decode_deferred_revision(&wrong_kind),
      Err(Uncommitted::Diverged)
    ));
  }

  /// W13.2-D1 (d): Do: (1) verify `StagingPace::maybe_yield` skips yields when idle (advancing
  /// `SVN_STAGING_IDLE_YIELDS_SKIPPED`) and yields immediately to a spawned sibling task when
  /// `others_waiting()` is true (R9 preemption); (2) import `FULL` (13 revisions) under live
  /// `BulkPool` and under `TestInlineGuard::disable()` (`0` helpers). Expect: live `BulkPool`
  /// runs two-stage parallel encode (`SVN_STAGING_PARALLEL_ENCODED == 13`, zero large frees via
  /// `returned::taken().prepare_large_frees == 0`), inline fallback encodes `0` in parallel, and
  /// the resulting green head identity and encoded checkpoint match byte-for-byte across every
  /// revision.
  #[test]
  fn w13_2_d1_two_stage_parallel_encode_determinism_and_pacing() {
    stored(|| async {
      // (1) Idle shard skips yield; waiting sibling task preempts at the quantum boundary
      // (`slates_pace` 1-probe-per-quantum invariant, A-783/D-7).
      let quantum_began = slates_rt::futures::now_ns();
      let quantum_ns = slates_rt::futures::step_budget_ns().unwrap_or(0);
      let mut pace = StagingPace::begin();
      let skipped_before = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_IDLE_YIELDS_SKIPPED)
          .copied()
          .unwrap_or(0)
      });
      pace.maybe_yield().await.expect("idle pace");
      let skipped_after = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_IDLE_YIELDS_SKIPPED)
          .copied()
          .unwrap_or(0)
      });
      assert!(
        skipped_after > skipped_before,
        "idle shard must skip yield and count SVN_STAGING_IDLE_YIELDS_SKIPPED"
      );

      let (tx, mut rx) = slates_rt::sync::channel_with::<bool>(1, 1).expect("channel");
      let handle = slates_rt::futures::spawn(async move {
        let _ = tx.try_send(true);
      })
      .expect("spawn sibling");
      slates_rt::futures::detach(handle).expect("detach sibling");
      let boundary = quantum_began.saturating_add(quantum_ns);
      while slates_rt::futures::now_ns() <= boundary {
        core::hint::spin_loop();
      }
      let skipped_pre = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_IDLE_YIELDS_SKIPPED)
          .copied()
          .unwrap_or(0)
      });
      pace.maybe_yield().await.expect("preempted pace");
      let skipped_post = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_IDLE_YIELDS_SKIPPED)
          .copied()
          .unwrap_or(0)
      });
      assert_eq!(
        skipped_post, skipped_pre,
        "waiting sibling task must force yield rather than skipping"
      );
      assert_eq!(
        rx.try_recv().ok().flatten(),
        Some(true),
        "sibling task must execute on the immediate R9 yield"
      );

      // (2) Two-stage parallel encode vs 0-worker serial fallback determinism & A-920 zero frees.
      let workers = crate::bulk_pool::worker_count();
      let _ = returned::taken();
      let par_before = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_PARALLEL_ENCODED)
          .copied()
          .unwrap_or(0)
      });
      let (par_repo, par_green) = subversion("w13-d1-par-stage").await;
      let (par_loaded, _) = imported(par_repo, FULL).await;
      assert_eq!(par_loaded.map(|l| l.youngest), Ok(FULL_LAST));
      let par_delta = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_PARALLEL_ENCODED)
          .copied()
          .unwrap_or(0)
      })
      .saturating_sub(par_before);
      let par_frees = returned::taken().prepare_large_frees;
      assert_eq!(
        par_frees, 0,
        "two-stage parallel prepare must preserve A-920 zero large frees on Shard 0"
      );
      if workers > 0 {
        assert_eq!(
          par_delta, FULL_LAST,
          "all {FULL_LAST} revisions of FULL must parallel-encode with {workers} BulkPool workers"
        );
      }

      let (serial_head, serial_id, serial_checkpoint) = {
        let _inline = crate::bulk_pool::TestInlineGuard::disable();
        let serial_before = on(|state| {
          state
            .refusals
            .get(SVN_STAGING_PARALLEL_ENCODED)
            .copied()
            .unwrap_or(0)
        });
        let (serial_repo, serial_green) = subversion("w13-d1-serial-stage").await;
        let (serial_loaded, _) = imported(serial_repo, FULL).await;
        assert_eq!(serial_loaded.map(|l| l.youngest), Ok(FULL_LAST));
        let serial_delta = on(|state| {
          state
            .refusals
            .get(SVN_STAGING_PARALLEL_ENCODED)
            .copied()
            .unwrap_or(0)
        })
        .saturating_sub(serial_before);
        assert_eq!(serial_delta, 0, "0-worker fallback must run serial prepare");
        on(|state| {
          let mut engine = state.greens.get_mut(&serial_green).expect("serial green");
          let head = engine.head();
          let id = engine.head_identity();
          let ckpt = engine.checkpoint(head).expect("serial checkpoint").encode();
          (head, id, ckpt)
        })
      };
      let (par_head, par_id, par_checkpoint) = on(|state| {
        let mut engine = state.greens.get_mut(&par_green).expect("parallel green");
        let head = engine.head();
        let id = engine.head_identity();
        let ckpt = engine
          .checkpoint(head)
          .expect("parallel checkpoint")
          .encode();
        (head, id, ckpt)
      });
      assert_eq!(par_head, FULL_LAST);
      assert_eq!(par_head, serial_head);
      assert_eq!(
        par_id, serial_id,
        "parallel and serial two-stage prepare must produce identical green head identity"
      );
      assert_eq!(
        par_checkpoint, serial_checkpoint,
        "parallel and serial two-stage prepare must produce byte-identical green checkpoints"
      );
    });
  }

  /// Builds a 2-revision format-2 dump: Rev 1 adds one tiny file and Rev 2 adds `files` small
  /// files so item 1's `DeclaredIndex` `Vec<u32>` exceeds `64 KiB` (`LARGE_BYTES`).
  fn small_then_wide_dump(files: usize) -> Vec<u8> {
    let mut dump =
      b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-00000000d301\n\n".to_vec();
    let rev0 = b"K 8\nsvn:date\nV 27\n2026-12-09T00:00:00.000000Z\nPROPS-END\n";
    let rev1 = b"K 8\nsvn:date\nV 27\n2026-12-09T00:00:01.000000Z\nPROPS-END\n";
    let rev2 = b"K 8\nsvn:date\nV 27\n2026-12-09T00:00:02.000000Z\nPROPS-END\n";
    for (num, props) in [(0u64, rev0), (1u64, rev1)] {
      dump.extend_from_slice(
        format!(
          "Revision-number: {num}\nProp-content-length: {0}\nContent-length: {0}\n\n",
          props.len()
        )
        .as_bytes(),
      );
      dump.extend_from_slice(props);
      dump.extend_from_slice(b"\n");
    }
    dump.extend_from_slice(
      b"Node-path: small.txt\nNode-kind: file\nNode-action: add\n\
        Text-content-length: 5\nContent-length: 5\n\nhello\n\n",
    );
    dump.extend_from_slice(
      format!(
        "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n",
        rev2.len()
      )
      .as_bytes(),
    );
    dump.extend_from_slice(rev2);
    dump.extend_from_slice(
      b"\nNode-path: wide\nNode-kind: dir\nNode-action: add\n\
      Prop-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n",
    );
    let body = b"x";
    for idx in 0..files {
      dump.extend_from_slice(
        format!(
          "Node-path: wide/f{idx:05}.txt\nNode-kind: file\nNode-action: add\n\
           Text-content-length: 1\nContent-length: 1\n\n"
        )
        .as_bytes(),
      );
      dump.extend_from_slice(body);
      dump.extend_from_slice(b"\n\n");
    }
    dump
  }

  /// W13.2-D1 R1 P1: Do: import a multi-revision wide batch `[small r1, 9000-file r2]` (item 0
  /// small, item 1's `DeclaredIndex` `Vec<u32>` > 64 KiB) under live `BulkPool` with full per-poll
  /// `measure_prepared_large_frees` instrumentation. Expect: both revisions encode in parallel
  /// (`SVN_STAGING_PARALLEL_ENCODED == 2` when workers > 0), `youngest == 2`, and
  /// `returned::taken().prepare_large_frees == 0` (zero Shard 0 large frees across all stages).
  #[test]
  fn w13_2_d1_r1_p1_wide_batch_parallel_prepare_zero_large_frees() {
    let dump = small_then_wide_dump(9_000);
    stored(move || async move {
      let workers = crate::bulk_pool::worker_count();
      let _ = returned::taken();
      let par_before = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_PARALLEL_ENCODED)
          .copied()
          .unwrap_or(0)
      });
      let (repo, _) = subversion("w13-r1-wide-batch").await;
      let (loaded, _) = imported(repo, &dump).await;
      assert_eq!(loaded.map(|l| l.youngest), Ok(2));
      let par_delta = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_PARALLEL_ENCODED)
          .copied()
          .unwrap_or(0)
      })
      .saturating_sub(par_before);
      let frees = returned::taken().prepare_large_frees;
      assert_eq!(
        frees, 0,
        "wide [small r1, 9000-file r2] parallel prepare must make zero large frees on Shard 0"
      );
      if workers > 0 {
        assert_eq!(
          par_delta, 2,
          "both revisions of [small r1, 9000-file r2] must encode via prepared_parallel"
        );
      }
    });
  }

  /// W13.2-D1 R1 P1: Do: install a 1-worker `BulkPool`, occupy its sole helper with a
  /// `DedicatedWorker` (so `worker_count() == 1` while `has_batch_available_worker() == false`),
  /// and import multi-revision `FULL`. Expect: `Staging::prepared` detects zero batch-available
  /// workers, falls back cleanly to `prepared_serial` (`SVN_STAGING_PARALLEL_ENCODED` delta == 0),
  /// commits all 13 revisions cleanly, and frees nothing large on Shard 0.
  #[test]
  fn w13_2_d1_r1_p1_dedicated_worker_occupied_falls_back_to_serial() {
    stored(|| async {
      let saved_pool = crate::bulk_pool::TestInlineGuard::disable();
      let mut single_pool = crate::bulk_pool::BulkPool::start_with(
        slates_machine::derived!(
          1usize,
          "single helper for dedicated occupancy test",
          ["test"]
        ),
        slates_machine::derived!(8usize, "test inbox waiters", ["test"]),
      );
      crate::bulk_pool::install(single_pool.end());
      let (tx_done, rx_done) = std::sync::mpsc::sync_channel::<()>(1);
      let dedicated = crate::bulk_pool::spawn_dedicated(move || {
        let _ = rx_done.recv();
      })
      .await
      .ok()
      .expect("single worker must reserve as dedicated");

      assert_eq!(crate::bulk_pool::worker_count(), 1);
      assert!(!crate::bulk_pool::has_batch_available_worker());

      let _ = returned::taken();
      let par_before = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_PARALLEL_ENCODED)
          .copied()
          .unwrap_or(0)
      });
      let (repo, _) = subversion("w13-r1-dedicated-fallback").await;
      let (loaded, _) = imported(repo, FULL).await;
      assert_eq!(loaded.map(|l| l.youngest), Ok(FULL_LAST));
      let par_delta = on(|state| {
        state
          .refusals
          .get(SVN_STAGING_PARALLEL_ENCODED)
          .copied()
          .unwrap_or(0)
      })
      .saturating_sub(par_before);
      assert_eq!(
        par_delta, 0,
        "occupied DedicatedWorker pool must fall back to prepared_serial"
      );
      assert_eq!(returned::taken().prepare_large_frees, 0);

      let _ = tx_done.send(());
      let _ = dedicated.join().await;
      crate::bulk_pool::install(None);
      single_pool.stop();
      drop(saved_pool);
    });
  }

  /// Builds a minimal valid `Revision` adding `/file_{head}.txt` with distinct body bytes.
  fn synthetic_revision(head: u64) -> Revision {
    let body = format!("cancel-safety-revision-payload-{head}-unique").into_bytes();
    let id: ContentIdentity = *blake3::hash(&body).as_bytes();
    let mut dig = slates_svn::dump::Digests::new().expect("digests");
    dig.update(&body).expect("update");
    let (md5, sha1) = dig.finish().expect("finish");
    Revision {
      head,
      record: RevisionRecord {
        transaction: format!("{head}-1"),
        changes: vec![ChangedPath {
          path: format!("/file_{head}.txt"),
          action: Action::Add,
          kind: NodeKind::File,
          copy_from: None,
          text: Some(Text {
            identity: id,
            md5,
            sha1,
            size: u64::try_from(body.len()).unwrap(),
          }),
          properties: None,
          mergeinfo_modified: false,
        }],
      },
      properties: BTreeMap::from([(
        b"svn:date".to_vec(),
        format!("2026-12-09T00:00:{head:02}.000000Z").into_bytes(),
      )]),
      contents: BTreeMap::from([(id, body)]),
      stored: BTreeMap::new(),
      lock_entries: Vec::new(),
    }
  }

  /// W13.2-D1 R1 P2: Do: stage 3 distinct revisions into a `Staging` batch, poll
  /// `staging.prepared()` until `INPUTS_HELD_BY_OWNER` advances and the future suspends at
  /// `Poll::Pending` (mid-await inside Stage 2 `BulkPool` await), and drop the future without
  /// completing. Expect: `ParallelPrepareGuard::drop` releases every live `HeldIncrement` into
  /// `ShardState` (`manifest_count`, `charged_bytes` return to baseline and `CHAIN_INPUTS_RELEASED`
  /// advances by the exact held count) with zero Shard 0 large frees.
  #[test]
  fn w13_2_d1_r1_p2_prepared_parallel_mid_await_cancel_zero_held_leak() {
    stored(|| async {
      if !crate::bulk_pool::has_batch_available_worker() {
        return;
      }
      let (repo, _) = subversion("w13-r1-cancel-leak").await;
      let mut staging = super::Staging::begin(repo)
        .await
        .expect("shard alive")
        .expect("begin staging");
      for head in 0..3u64 {
        let deferred = staging
          .stage(synthetic_revision(head), Vec::new())
          .await
          .expect("shard alive")
          .expect("stage revision");
        assert!(deferred.is_none());
      }

      let (manifests_before, charged_before, held_before, released_before) = on(|state| {
        (
          state.held_content.manifest_count(),
          state.held_content.charged_bytes(),
          state
            .refusals
            .get(crate::merge_service::INPUTS_HELD_BY_OWNER)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(crate::merge_service::CHAIN_INPUTS_RELEASED)
            .copied()
            .unwrap_or(0),
        )
      });
      let _ = returned::taken();

      let mut cancelled_with_live_holds = false;
      {
        let mut fut = core::pin::pin!(staging.prepared());
        core::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
          core::task::Poll::Pending => {
            let held_now = on(|state| {
              state
                .refusals
                .get(crate::merge_service::INPUTS_HELD_BY_OWNER)
                .copied()
                .unwrap_or(0)
            });
            if held_now > held_before {
              cancelled_with_live_holds = true;
              return core::task::Poll::Ready(());
            }
            core::task::Poll::Pending
          }
          core::task::Poll::Ready(_) => core::task::Poll::Ready(()),
        })
        .await;
      }

      let (manifests_after, charged_after, held_after, released_after) = on(|state| {
        (
          state.held_content.manifest_count(),
          state.held_content.charged_bytes(),
          state
            .refusals
            .get(crate::merge_service::INPUTS_HELD_BY_OWNER)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(crate::merge_service::CHAIN_INPUTS_RELEASED)
            .copied()
            .unwrap_or(0),
        )
      });
      assert!(
        cancelled_with_live_holds,
        "test must cancel prepared_parallel while HeldIncrements are live mid-await"
      );
      let held_delta = held_after.saturating_sub(held_before);
      let released_delta = released_after.saturating_sub(released_before);
      assert!(
        held_delta > 0,
        "at least one HeldIncrement must have been held"
      );
      assert_eq!(
        released_delta, held_delta,
        "every live HeldIncrement must be released on mid-await cancellation"
      );
      assert_eq!(
        manifests_after, manifests_before,
        "zero held_content manifests may leak after prepared_parallel cancellation"
      );
      assert_eq!(
        charged_after, charged_before,
        "zero held_content charged bytes may leak after prepared_parallel cancellation"
      );
      assert_eq!(returned::taken().prepare_large_frees, 0);

      on(|state| staging.abandon(state));
    });
  }

  /// RAII guard enabling `SLICE_STEP_ONE` so prepare/hold futures yield after every unit.
  struct SliceStepOneGuard(bool);

  impl SliceStepOneGuard {
    fn enable() -> Self {
      Self(super::SLICE_STEP_ONE.with(|cell| cell.replace(true)))
    }
  }

  impl Drop for SliceStepOneGuard {
    fn drop(&mut self) {
      super::SLICE_STEP_ONE.with(|cell| cell.set(self.0));
    }
  }

  /// Snapshot of shard `held_content` counts and increment hold/release counters.
  #[derive(Clone, Copy, Debug)]
  struct HeldSnapshot {
    manifests: usize,
    charged: u64,
    stages: usize,
    held: u64,
    released: u64,
  }

  fn held_snapshot() -> HeldSnapshot {
    on(|state| HeldSnapshot {
      manifests: state.held_content.manifest_count(),
      charged: state.held_content.charged_bytes(),
      stages: state.held_content.stage_count(),
      held: state
        .refusals
        .get(crate::merge_service::INPUTS_HELD_BY_OWNER)
        .copied()
        .unwrap_or(0),
      released: state
        .refusals
        .get(crate::merge_service::CHAIN_INPUTS_RELEASED)
        .copied()
        .unwrap_or(0),
    })
  }

  /// Builds a valid single `Revision` adding `files` distinct files so `DeclaredIndex` and entry
  /// buffers exceed `64 KiB` (`LARGE_BYTES`).
  fn wide_synthetic_revision(head: u64, files: usize) -> Revision {
    let body = format!("serial-cancel-wide-body-{head}").into_bytes();
    let id: ContentIdentity = *blake3::hash(&body).as_bytes();
    let mut dig = slates_svn::dump::Digests::new().expect("digests");
    dig.update(&body).expect("update");
    let (md5, sha1) = dig.finish().expect("finish");
    let size = u64::try_from(body.len()).unwrap();
    let changes = (0..files)
      .map(|idx| ChangedPath {
        path: format!("/wide_{head}_f{idx:05}.txt"),
        action: Action::Add,
        kind: NodeKind::File,
        copy_from: None,
        text: Some(Text {
          identity: id,
          md5,
          sha1,
          size,
        }),
        properties: None,
        mergeinfo_modified: false,
      })
      .collect();
    Revision {
      head,
      record: RevisionRecord {
        transaction: format!("{head}-wide"),
        changes,
      },
      properties: BTreeMap::from([(
        b"svn:date".to_vec(),
        format!("2026-12-09T00:00:{head:02}.000000Z").into_bytes(),
      )]),
      contents: BTreeMap::from([(id, body)]),
      stored: BTreeMap::new(),
      lock_entries: Vec::new(),
    }
  }

  /// W13.2-D1 R2 P1: Do: stage 1 wide revision (forcing `prepared_serial_from`), enable
  /// single-unit slicing, poll `staging.prepared()` until `INPUTS_HELD_BY_OWNER` advances while
  /// `Poll::Pending` (deterministically inside `PreparePhase::Entry` with `ready.is_empty()`), and
  /// drop the future. Expect: `SerialPrepareGuard::release_now` releases the held increment even
  /// when `ready` is empty (`manifest_count` and `charged_bytes` return strictly to baseline,
  /// `CHAIN_INPUTS_RELEASED` advances by 1) and reaps owned encoding buffers with zero Shard-0
  /// large frees.
  #[test]
  fn w13_2_d1_r2_p1_prepared_serial_entry_phase_cancel_zero_leak_and_zero_large_frees() {
    stored(|| async {
      let (repo, _) = subversion("w13-r2-serial-entry-cancel").await;
      let mut staging = super::Staging::begin(repo)
        .await
        .expect("shard alive")
        .expect("begin staging");
      let deferred = staging
        .stage(wide_synthetic_revision(0, 2_500), Vec::new())
        .await
        .expect("shard alive")
        .expect("stage wide revision");
      assert!(deferred.is_none());

      let before = held_snapshot();
      let _ = returned::taken();
      let _step = SliceStepOneGuard::enable();

      let mut cancelled_in_entry = false;
      {
        let mut fut = core::pin::pin!(staging.prepared());
        core::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
          core::task::Poll::Pending => {
            if held_snapshot().held > before.held {
              cancelled_in_entry = true;
              return core::task::Poll::Ready(());
            }
            core::task::Poll::Pending
          }
          core::task::Poll::Ready(_) => core::task::Poll::Ready(()),
        })
        .await;
      }

      let after = held_snapshot();
      assert!(
        cancelled_in_entry,
        "must cancel prepared_serial_from inside PreparePhase::Entry while ready is empty"
      );
      assert_eq!(after.held.saturating_sub(before.held), 1);
      assert_eq!(after.released.saturating_sub(before.released), 1);
      assert_eq!(after.manifests, before.manifests);
      assert_eq!(after.charged, before.charged);
      assert_eq!(after.stages, before.stages);
      assert_eq!(returned::taken().prepare_large_frees, 0);

      on(|state| staging.abandon(state));
    });
  }

  /// Cancels `staging.prepared()` on a 2-revision batch right after version 2 opens a stage
  /// (`stage_fetched` at `placed.sequence = 2`), abandons `staging`, asserts zero stage/manifest/
  /// `charged_bytes` leaks, and verifies a fresh version-1 prepare on the same repo succeeds.
  async fn assert_mid_hold_cancel_clears_stage(name: &str) {
    let (repo, green) = subversion(name).await;
    let mut staging = super::Staging::begin(repo)
      .await
      .expect("shard alive")
      .expect("begin staging");
    for head in 0..2u64 {
      let deferred = staging
        .stage(synthetic_revision(head), Vec::new())
        .await
        .expect("shard alive")
        .expect("stage revision");
      assert!(deferred.is_none());
    }

    let before = held_snapshot();
    let step_guard = SliceStepOneGuard::enable();
    let mut cancelled_mid_v2_stage = false;
    {
      let mut fut = core::pin::pin!(staging.prepared());
      core::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
        core::task::Poll::Pending => {
          let now = held_snapshot();
          if now.held == before.held.saturating_add(1) && now.stages > before.stages {
            cancelled_mid_v2_stage = true;
            return core::task::Poll::Ready(());
          }
          core::task::Poll::Pending
        }
        core::task::Poll::Ready(_) => core::task::Poll::Ready(()),
      })
      .await;
    }
    drop(step_guard);
    on(|state| staging.abandon(state));
    crate::vcs_store::rebuilt(repo).await;

    let after = held_snapshot();
    assert!(
      cancelled_mid_v2_stage,
      "must cancel mid-hold on version 2 after stage_fetched opened stage ({name})"
    );
    assert_eq!(after.stages, before.stages);
    assert_eq!(after.manifests, before.manifests);
    assert_eq!(after.charged, before.charged);

    let mut fresh = super::Staging::begin(repo)
      .await
      .expect("shard alive")
      .expect("begin fresh staging");
    let deferred = fresh
      .stage(synthetic_revision(0), Vec::new())
      .await
      .expect("shard alive")
      .expect("stage fresh rev 1");
    assert!(deferred.is_none());
    let prepared = fresh
      .prepared()
      .await
      .expect("shard alive")
      .expect("subsequent version-1 prepare must not wedge on StaleStage");
    assert_eq!(prepared.len(), 1);
    on(|state| {
      crate::repository::push::release_prepared(state, green, prepared);
      fresh.abandon(state);
    });
    let final_snap = held_snapshot();
    assert_eq!(final_snap.stages, before.stages);
    assert_eq!(final_snap.manifests, before.manifests);
    assert_eq!(final_snap.charged, before.charged);
  }

  /// Refuses `IncrementHold::unit` mid-hold on version 2 via pinched shard budget after
  /// `stage_fetched` opens a stage at `placed.sequence = 2`, asserting stage cleanup and a clean
  /// subsequent version-1 hold on the same green.
  async fn assert_mid_hold_refusal_clears_stage(name: &str) {
    let (_, green) = subversion(name).await;
    let before = held_snapshot();
    let v2_payload = vec![b'V'; 4096];
    let v1_payload = vec![b'O'; 4096];

    let refusal = on(|state| {
      let chunk = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
      let mut hold = crate::merge_service::IncrementHold::begin(green, 2);
      while state.held_content.stage_count() == before.stages {
        assert!(hold.unit(state, (&v2_payload, chunk)).is_none());
      }
      let pinch = state.store.admittable();
      if pinch > 0 {
        state.store.make_room(pinch);
        state
          .store
          .budget
          .charge_retention(pinch)
          .expect("pinch budget");
      }
      let result = hold.unit(state, (&v2_payload, chunk));
      if pinch > 0 {
        state.store.budget.credit_retention(pinch);
      }
      result
    });
    assert!(
      matches!(
        refusal,
        Some(Err(slates_ipc::protocol::Refusal::BudgetExceeded { .. }))
      ),
      "mid-hold stage_lent_piece under pinched budget must refuse BudgetExceeded, got {refusal:?}"
    );
    let after_err = held_snapshot();
    assert_eq!(after_err.stages, before.stages);
    assert_eq!(after_err.charged, before.charged);

    let v1_held = on(|state| {
      let chunk = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
      let mut hold = crate::merge_service::IncrementHold::begin(green, 1);
      loop {
        if let Some(done) = hold.unit(state, (&v1_payload, chunk)) {
          return done;
        }
      }
    })
    .expect("version-1 hold after refused version-2 stage must succeed without StaleStage");
    on(|state| crate::merge_service::release_refused_increment(state, green, v1_held));
    let final_snap = held_snapshot();
    assert_eq!(final_snap.stages, before.stages);
    assert_eq!(final_snap.manifests, before.manifests);
    assert_eq!(final_snap.charged, before.charged);
  }

  /// W13.2-D1 R2 P2: Do: cancel `prepared()` mid-hold on version 2 (both parallel
  /// `hold_one_encoded` and 0-worker serial `PreparePhase::Holding`) AND refuse
  /// `IncrementHold::unit` mid-hold on version 2 after `stage_fetched` opens a stage at
  /// `placed.sequence = 2`. Expect: open stages are abandoned cleanly (`stage_count` and
  /// `charged_bytes` return strictly to baseline) and a subsequent version-1 hold/prepare on the
  /// same green succeeds with zero `StaleStage` / `ContentUnavailable` wedge.
  #[test]
  fn w13_2_d1_r2_p2_mid_hold_cancel_and_refusal_clears_stage_no_stale_wedge() {
    stored(|| async {
      if crate::bulk_pool::has_batch_available_worker() {
        assert_mid_hold_cancel_clears_stage("w13-r2-mid-hold-cancel-par").await;
      }
      {
        let _inline = crate::bulk_pool::TestInlineGuard::disable();
        assert_mid_hold_cancel_clears_stage("w13-r2-mid-hold-cancel-serial").await;
      }
      assert_mid_hold_refusal_clears_stage("w13-r2-mid-hold-refusal").await;
    });
  }

  /// Asserts `held_content`'s `stage_count`, `manifest_count`, and `charged_bytes` equal `before`.
  fn assert_held_baseline(before: HeldSnapshot) {
    let now = held_snapshot();
    assert_eq!(now.stages, before.stages);
    assert_eq!(now.manifests, before.manifests);
    assert_eq!(now.charged, before.charged);
  }

  /// Stages `count` wide synthetic revisions (`files` entries each) into `staging`.
  async fn stage_wide_revisions(staging: &mut super::Staging, count: u64, files: usize) {
    for head in 0..count {
      let deferred = staging
        .stage(wide_synthetic_revision(head, files), Vec::new())
        .await
        .expect("shard alive")
        .expect("stage wide revision");
      assert!(deferred.is_none());
    }
  }

  /// Polls `staging.prepared()` under single-unit slicing until version 2 opens a stage inside
  /// `hold_one_encoded`, drops the future mid-await, and returns `(cancelled, drop_large_frees)`.
  async fn cancel_mid_v2_stage_measuring_drop(
    staging: &mut super::Staging,
    before: HeldSnapshot,
  ) -> (bool, u64) {
    let _step = SliceStepOneGuard::enable();
    let mut cancelled = false;
    let drop_start = {
      let mut fut = core::pin::pin!(staging.prepared());
      core::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
        core::task::Poll::Pending => {
          let now = held_snapshot();
          if now.held == before.held.saturating_add(1) && now.stages > before.stages {
            cancelled = true;
            return core::task::Poll::Ready(());
          }
          core::task::Poll::Pending
        }
        core::task::Poll::Ready(_) => core::task::Poll::Ready(()),
      })
      .await;
      crate::counting::large_frees()
    };
    let drop_frees = crate::counting::large_frees().saturating_sub(drop_start);
    (cancelled, drop_frees)
  }

  /// W13.2-D1 R3 P3 #1: Do: stage 2 wide revisions (`2_500` files each) and cancel
  /// `Staging::prepared()` mid-await inside `hold_one_encoded` after version 2 opens its stage.
  /// Expect: `ParallelPrepareGuard` keeps the active `Staged` owned by `guard.wave_encoded` across
  /// the `.await` so cancelling incurs zero Shard-0 large frees (`drop_frees == 0` and
  /// `prepare_large_frees == 0`), restores both staged revisions into `staging.batch`, clears the
  /// open stage so re-preparing the restored batch from version 1 succeeds without `StaleStage`,
  /// and leaves zero stage/manifest/`charged_bytes` leaks.
  #[test]
  fn w13_2_d1_r3_p3_wide_mid_hold_cancel_preserves_batch_zero_large_frees_and_clears_stage() {
    stored(|| async {
      if !crate::bulk_pool::has_batch_available_worker() {
        return;
      }
      let (repo, green) = subversion("w13-r3-wide-mid-hold-cancel").await;
      let mut staging = super::Staging::begin(repo)
        .await
        .expect("shard alive")
        .expect("begin staging");
      stage_wide_revisions(&mut staging, 2, 2_500).await;

      let before = held_snapshot();
      let _ = returned::taken();
      let (cancelled, drop_frees) = cancel_mid_v2_stage_measuring_drop(&mut staging, before).await;

      assert!(
        cancelled,
        "must cancel prepared_parallel mid-await inside hold_one_encoded on version 2"
      );
      assert_eq!(drop_frees, 0);
      assert_eq!(returned::taken().prepare_large_frees, 0);
      assert_eq!(
        staging.batch.as_ref().map_or(0, super::ImportBatch::staged),
        2
      );
      assert_held_baseline(before);

      let prepared = staging
        .prepared()
        .await
        .expect("shard alive")
        .expect("restored wide batch must prepare cleanly from version 1 without StaleStage");
      assert_eq!(prepared.len(), 2);
      on(|state| {
        crate::repository::push::release_prepared(state, green, prepared);
        staging.abandon(state);
      });
      assert_held_baseline(before);
    });
  }

  /// Opens a stage on `green` at `sequence` via `IncrementHold::unit` and returns the in-progress
  /// hold once `opened_manifest()` is `Some`.
  fn open_foreign_stage(
    green: super::DbVolumeId,
    sequence: u64,
    payload: &[u8],
  ) -> crate::merge_service::IncrementHold {
    on(|state| {
      let chunk = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
      let mut hold = crate::merge_service::IncrementHold::begin(green, sequence);
      while hold.opened_manifest().is_none() {
        assert!(hold.unit(state, (payload, chunk)).is_none());
      }
      hold
    })
  }

  /// Runs `Staging::prepared()` for `revisions` against `repo` while a higher-sequence foreign
  /// stage is open, expecting `Refusal::ContentUnavailable` (`StaleStage`) and verifying the
  /// foreign stage remains intact in `held_content`.
  async fn assert_stale_prepare_preserves_foreign_stage(
    repo: super::RepositoryId,
    revisions: u64,
    expected_stages: usize,
  ) {
    let mut staging = super::Staging::begin(repo)
      .await
      .expect("shard alive")
      .expect("begin staging");
    for head in 0..revisions {
      let deferred = staging
        .stage(synthetic_revision(head), Vec::new())
        .await
        .expect("shard alive")
        .expect("stage revision");
      assert!(deferred.is_none());
    }
    let result = staging.prepared().await.expect("shard alive");
    assert_eq!(
      result.err(),
      Some(slates_ipc::protocol::Refusal::ContentUnavailable)
    );
    assert_eq!(held_snapshot().stages, expected_stages);
    on(|state| staging.abandon(state));
    crate::vcs_store::rebuilt(repo).await;
  }

  /// W13.2-D1 R3 P3 #2: Do: open an unrelated stage on `green` at sequence 10, then let both
  /// parallel (`ParallelPrepareGuard`) and serial (`SerialPrepareGuard`) `Staging::prepared()` fail
  /// `stage_fetched` with `StaleStage` before opening a stage of their own. Expect: neither guard
  /// abandons the foreign stage, and the foreign `IncrementHold` still completes cleanly.
  #[test]
  fn w13_2_d1_r3_p3_unopened_guard_unwind_does_not_abandon_foreign_stage() {
    stored(|| async {
      let (repo, green) = subversion("w13-r3-foreign-stage-safe").await;
      let before = held_snapshot();
      let payload = vec![b'F'; 4096];
      let mut foreign = open_foreign_stage(green, 10, &payload);
      let expected_stages = before.stages.saturating_add(1);

      assert_stale_prepare_preserves_foreign_stage(repo, 2, expected_stages).await;
      {
        let _inline = crate::bulk_pool::TestInlineGuard::disable();
        assert_stale_prepare_preserves_foreign_stage(repo, 1, expected_stages).await;
      }

      let held = on(|state| {
        let chunk = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
        loop {
          if let Some(done) = foreign.unit(state, (&payload, chunk)) {
            return done;
          }
        }
      })
      .expect("foreign stage must survive unrelated prepare refusal and complete cleanly");
      assert!(foreign.opened_manifest().is_none());
      on(|state| crate::merge_service::release_refused_increment(state, green, held));
      assert_held_baseline(before);
    });
  }
}
