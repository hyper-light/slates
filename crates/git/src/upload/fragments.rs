//! The pack from the store's fragments, as the service's pack source (A-640 part 3, joining A-639): the negotiation's
//! answer handed to A-639's stream through its [`Answered`], and the stream stepped a turn at a time on the owner's
//! clock, its bytes handed to the answer as it frames them.
//!
//! **One turn a call.** [`Fragments::write`] hands over what the last turn wrote, at most the room it is given; when
//! none is left it takes one turn of A-639's stream ([`Upload::advance`]): units of work until the owner's quantum is
//! spent, at least one. A turn may write nothing yet, while the stream reads the answer's handles and gathers what the
//! runs carry before the header counts them. The answer calls its source at most once a step, asking for what the
//! packet it fills still has room for, and frames the packet once turns have filled it or the pack has ended. So a step
//! does at most one turn of the stream's work, the packets are the same however the turns divide it, and the stream
//! holds no borrow of the store between turns, as A-639 keeps it.
//!
//! **Owned.** The plan is copied when the pack begins (its runs, its objects, its filter), each charged to the
//! request's admission first, since the stream outlives every lending of the store; what a turn wrote is kept until the
//! answer has taken it, one turn's bytes at most. Each call lends the stream the request's admission for its turn, so
//! a delta search over an object past a window holds its bytes on it while the search lasts (A-653 continued (4)).

use super::{PackPlan, PackRefused, PackSource, Served};
use crate::Admission;
use crate::negotiation::Filter;
use crate::object_name::Kind;
use crate::positions::Positions;
use crate::store::learn::{Clock, Exchange};
use crate::store::{Answered, Progress, Turn, Upload, UploadCounters, Versions};

/// The negotiation's answer as A-639's stream reads it, owned: its runs, its single objects, its filter, and what the
/// client reads.
#[derive(Clone, Debug)]
pub struct Planned {
  /// The runs of versions, in the negotiation's order.
  runs: Vec<Versions>,
  /// The single objects, by position, in the form the negotiation kept them (A-745).
  objects: Positions,
  /// Objects the client already holds that an unfiltered thin pack may reference as `REF_DELTA` bases.
  held: Positions,
  /// The request's filter, one that decides by an object's own row.
  filter: Option<Filter>,
  /// `thin-pack`.
  thin: bool,
  /// `ofs-delta`.
  ofs_delta: bool,
  /// Fresh single-tip `depth=1` shallow snapshot (`PackPlan::shallow_snapshot`).
  shallow_snapshot: bool,
  /// Single verified packfile streamed verbatim (Path A, `PackPlan::direct_pack`).
  direct_pack: Option<(slates_vcs::ContentId, u64)>,
  /// Whole-repository filtered fast path (Path B, `PackPlan::whole_repo_filtered`).
  whole_repo_filtered: bool,
}

impl Planned {
  /// The answer `plan` names, its lists charged to `admission` before they are copied.
  fn of(plan: &PackPlan<'_>, admission: &mut Admission) -> Result<Planned, PackRefused> {
    let held_bytes = plan.held.map_or(0, Positions::bytes);
    admission
      .charge_items::<Versions>(plan.runs.len())
      .and_then(|()| admission.charge(plan.objects.bytes()))
      .and_then(|()| admission.charge(held_bytes))
      .map_err(PackRefused::PastAdmission)?;
    Ok(Planned {
      runs: plan
        .runs
        .iter()
        .map(|run| Versions {
          green: run.green,
          after: run.after,
          through: run.through,
        })
        .collect(),
      objects: plan.objects.clone(),
      held: plan.held.cloned().unwrap_or_default(),
      filter: plan.filter.cloned(),
      thin: plan.thin,
      ofs_delta: plan.ofs_delta,
      shallow_snapshot: plan.shallow_snapshot,
      direct_pack: plan.direct_pack,
      whole_repo_filtered: plan.whole_repo_filtered,
    })
  }
}

impl Answered for Planned {
  fn runs(&self) -> &[Versions] {
    &self.runs
  }

  fn objects(&self) -> &Positions {
    &self.objects
  }

  fn held(&self) -> Option<&Positions> {
    (!self.held.is_empty()).then_some(&self.held)
  }

  fn thin(&self) -> bool {
    self.thin
  }

  fn ofs_delta(&self) -> bool {
    self.ofs_delta
  }

  fn shallow_snapshot(&self) -> bool {
    self.shallow_snapshot
  }

  fn direct_pack(&self) -> Option<(slates_vcs::ContentId, u64)> {
    self.direct_pack
  }

  fn whole_repo_filtered(&self) -> bool {
    self.whole_repo_filtered
  }

  fn admits(&self, kind: Kind, size: u64) -> bool {
    self
      .filter
      .as_ref()
      .is_none_or(|filter| filter.admits(kind, size, 0))
  }
}

/// A plain-BLAKE3-verified raw window of an `Away` packfile supplied by the streaming driver for
/// `Stage::DirectPack` (Path A bypass), skipping `ContentStore` insert/evict churn while
/// preserving cryptographic verification against `ContentStore::window_holding`.
#[derive(Debug)]
pub struct DirectWindow {
  /// The pack root content id (`PackPlan::direct_pack`).
  pub pack: slates_vcs::ContentId,
  /// Total byte length of the packfile.
  pub len: u64,
  /// Zero-based window index (`offset / store.window()`).
  pub index: u64,
  /// Non-forgeable plain-BLAKE3 verified window bytes (`HashedWindowBuilder::finish`).
  pub hashed: slates_vcs::Hashed<Vec<u8>>,
}

/// A pack A-639's stream is writing: the stream, and what its last turn wrote that the answer has not taken.
pub struct Streamed {
  /// The stream.
  upload: Upload<Planned>,
  /// What the last turn wrote.
  written: Vec<u8>,
  /// How much of it the answer has taken.
  taken: usize,
  /// Whether the stream wrote the pack's last bytes, its trailer.
  done: bool,
}

impl Streamed {
  /// What the stream did so far (A-639's counters, A-653): which of the store's paths wrote the pack, the kept parts
  /// copied whole or read entry by entry and the objects encoded afresh.
  pub fn counters(&self) -> UploadCounters {
    self.upload.counters()
  }

  /// Whether the stream's last turn stopped at a let-go window not yet taken by [`Self::pack_reads`].
  pub fn is_waiting(&self) -> bool {
    self.upload.is_waiting()
  }

  /// Where the stream's next turn begins to read a pushed pack, and the let-go window its last turn stopped at, taken
  /// (A-864 piece 2, `store::Upload::reading_next` and `store::Upload::waiting`): what its driver brings back before
  /// the next turn.
  pub fn pack_reads(
    &self,
  ) -> (
    Option<crate::store::packed::Waited>,
    Option<crate::store::packed::Waited>,
  ) {
    (self.upload.reading_next(), self.upload.waiting())
  }

  /// Returns the current `Stage::DirectPack` cursor `(pack, len, offset)` while verbatim pack
  /// bytes remain, even before any `Away` stop has occurred.
  pub fn direct_pack_cursor(&self) -> Option<crate::store::packed::Waited> {
    self.upload.direct_pack_cursor()
  }

  /// Queues a BLAKE3-verified `Away` pack window for Path A `DirectPack` bypass without inserting
  /// it into `ContentStore`.
  pub fn supply_direct_window(&mut self, window: DirectWindow) {
    self.upload.supply_direct_window(window);
  }

  /// Whether a verified bypass [`DirectWindow`] for `index` of the active `Stage::DirectPack`
  /// stream is already queued.
  pub fn has_direct_window(&self, index: u64) -> bool {
    self.upload.has_direct_window(index)
  }

  /// Marks an unrecoverable `DirectPack` bypass integrity failure so the next turn refuses with
  /// `StoreRefused::FragmentUnreadable`.
  pub fn reject_direct_window(&mut self) {
    self.upload.reject_direct_window();
  }

  /// Total bytes currently held by queued [`DirectWindow`] buffers awaiting consumption.
  pub fn direct_window_queued_bytes(&self) -> u64 {
    self.upload.direct_window_queued_bytes()
  }

  /// Returns the next `DirectPack` window index after any already-queued [`DirectWindow`]s.
  pub fn direct_window_next_index(&self, store_window: usize) -> Option<u64> {
    self.upload.direct_window_next_index(store_window)
  }

  /// Returns up to `max_windows` distinct upcoming pack windows in exact read order for pipelined
  /// prefetch across Path A (`DirectPack`) and Path B (`Loose`/`Copy`/`Checking`).
  pub fn upcoming_pack_windows(
    &self,
    store: &slates_vcs::ContentStore,
    max_windows: usize,
  ) -> Vec<crate::store::packed::Waited> {
    self.upload.upcoming_pack_windows(store, max_windows)
  }
}

/// A-639's stream as the service's [`PackSource`]: each turn on the owner's clock, at its exchange (what a saved byte
/// is worth in time, §4.11), within its quantum (§4.3's step budget); all three the owner's to derive.
pub struct Fragments<'c> {
  /// The owner's clock.
  pub clock: &'c mut dyn Clock,
  /// What a saved byte is worth in time.
  pub exchange: Exchange,
  /// The nanoseconds a turn may spend.
  pub quantum_ns: u64,
}

impl PackSource for Fragments<'_> {
  type Pack = Streamed;

  fn begin(
    &mut self,
    served: &Served<'_>,
    plan: &PackPlan<'_>,
    admission: &mut Admission,
  ) -> Result<Streamed, PackRefused> {
    Ok(Streamed {
      upload: Upload::new(Planned::of(plan, admission)?, served.repository),
      written: Vec::new(),
      taken: 0,
      done: false,
    })
  }

  fn write(
    &mut self,
    served: &Served<'_>,
    pack: &mut Streamed,
    admission: &mut Admission,
    out: &mut Vec<u8>,
    room: usize,
  ) -> Result<bool, PackRefused> {
    if pack.taken >= pack.written.len() && !pack.done {
      pack.written.clear();
      pack.taken = 0;
      let turn = Turn {
        clock: &mut *self.clock,
        exchange: self.exchange,
        quantum_ns: self.quantum_ns,
      };
      let progress = pack
        .upload
        .advance_into_vec(
          served.repository,
          served.store,
          turn,
          admission,
          &mut pack.written,
        )
        .map_err(PackRefused::Store)?;
      pack.done = progress == Progress::Done;
    }
    let rest = pack.written.get(pack.taken..).unwrap_or_default();
    let chunk = rest.get(..room).unwrap_or(rest);
    out.extend_from_slice(chunk);
    pack.taken = pack.taken.saturating_add(chunk.len());
    Ok(!pack.done || pack.taken < pack.written.len())
  }
}
