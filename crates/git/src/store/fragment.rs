//! A pack fragment: objects encoded as a pack's entries (A-614 part 2; §4.17.2 "The repository in
//! git's terms", item 4; `gitformat-pack`). Each entry is written as `pack-objects` writes one,
//! through A-582's writers: its header (the type and size, then a delta's base) and its data
//! deflated by zlib through flate2 (A-607's engine), with the CRC32 of the whole entry kept, as a
//! pack index keeps it, so entries can be copied from pack to pack unchanged.
//!
//! **Deltas.** An object may be stored as a delta against an earlier entry of the fragment, named
//! by its offset back (`OBJ_OFS_DELTA`), or against the object its path held in the previous
//! version, named by its id (`OBJ_REF_DELTA`), which a fetch of the versions after it finds
//! earlier in its pack or, thin, held by the client. The previous version's object is tried first,
//! then the earlier entries of the same kind, nearest first, as many as the learned window says
//! ([`crate::store::learn`]); the smallest delta shorter than the object wins. A chain is at most
//! the learned depth: a REF delta's base lies outside the fragment, so it begins a chain, as the
//! client that completes a thin pack stores the base whole. Every trial is timed by the owner's
//! clock and taught to the window.
//!
//! **Offsets.** A fragment is written as if it began right after a pack's header
//! ([`entry::PACK_HEADER_LEN`]); an offset delta keeps only the distance back to its base, so the
//! fragment's bytes are valid wherever a pack places them after its header.
//!
//! **One object at a time (A-639).** The encoder ([`Encoder`]) takes one object at a time at any
//! place in a pack and keeps, of the entries before it, only those its learned window can try: for
//! each kind, the nearest ones whose chains have room, as many as the window holds now. The window
//! grows only by an object's own trials, which are recorded before the next object chooses, so the
//! entries let go are never ones the next object would try, and a fragment encoded so is the one
//! encoded with every earlier entry at hand. upload-pack's stream (`upload`) encodes the objects no
//! fragment covers with it, a turn's object at a time, naming an earlier entry by its id where the
//! client did not say `ofs-delta`. A version's fragments and a base pack are encoded with it an
//! object a unit too, under the owner's quantum (`encoding`, A-653 continued (2)).

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use flate2::{Compress, FlushCompress, Status};

use crate::entry::{self, Header, PACK_HEADER_LEN, Representation};
use crate::object_name::{Kind, ObjectId};

use super::deltas::{BlockIndex, Search, SearchStep};
use super::learn::{Clock, Exchange, LEVELS, Levels, Window};

/// Cooperative time budget for slicing one zlib level trial across buffered objects (A-718).
pub(crate) struct SampleBudget<'a> {
  pub(crate) clock: &'a mut dyn Clock,
  pub(crate) start_ns: u64,
  pub(crate) quantum_ns: u64,
}

impl<'a> SampleBudget<'a> {
  /// Starts a budget anchored at `clock.now_ns()` for `quantum_ns`.
  #[cfg(test)]
  pub(crate) fn start(clock: &'a mut dyn Clock, quantum_ns: u64) -> Self {
    let start_ns = clock.now_ns();
    Self {
      clock,
      start_ns,
      quantum_ns,
    }
  }

  /// Whether `clock` has elapsed at least `quantum_ns` since `start_ns`.
  fn spent(&mut self) -> bool {
    self.clock.now_ns().saturating_sub(self.start_ns) >= self.quantum_ns
  }
}

/// An object to encode: its id, position, type and bytes, and the object its path held in the
/// previous version, a base a REF delta may name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToEncode {
  pub(crate) id: ObjectId,
  pub(crate) position: u64,
  pub(crate) kind: Kind,
  pub(crate) bytes: Vec<u8>,
  pub(crate) named: Option<Named>,
}

/// The object a path held in the previous version: its id, its position and its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Named {
  pub(crate) id: ObjectId,
  pub(crate) position: u64,
  pub(crate) bytes: Vec<u8>,
}

/// How an entry holds its object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stored {
  /// Whole.
  Whole,
  /// As a delta against an earlier entry of the fragment.
  Offset,
  /// As a delta against an object named by its id.
  Reference,
}

/// One entry of a fragment: its object, where the entry begins in the fragment, the CRC32 of the
/// whole entry, its delta chain's depth (zero whole), how it holds its object, and its base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
  /// The object.
  pub id: ObjectId,
  /// The object's position in its repository.
  pub position: u64,
  /// The object's type.
  pub kind: Kind,
  /// Where its entry begins in the fragment.
  pub offset: u64,
  /// The CRC32 of its entry, header and data.
  pub crc: u32,
  /// Its delta chain's depth.
  pub depth: u64,
  /// How it holds its object.
  pub stored: Stored,
  /// Its delta's base: for an offset delta, where the base's entry begins, counted as `offset`
  /// is; for a reference delta, the base object's position; `None` for an object stored whole.
  pub base: Option<u64>,
}

/// Why a fragment could not be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FragmentRefused {
  /// zlib refused to deflate.
  Deflate,
  /// An entry's header could not be written (a size past what git reads).
  Entry(entry::Refusal),
}

/// The encoder's learned rules, with the owner's exchange (its measured rates among it).
pub(crate) struct Learning<'a> {
  pub(crate) window: &'a mut Window,
  pub(crate) levels: &'a mut Levels,
  /// The deepest chain to make; zero makes no delta.
  pub(crate) depth: u64,
  pub(crate) exchange: Exchange,
}

/// What an entry's base is.
enum Base {
  Whole,
  /// An earlier entry: where it begins in the pack, and its object's id and position.
  Earlier {
    at: u64,
    id: ObjectId,
    position: u64,
  },
  /// The object the path held before, by its id and position.
  Named {
    id: ObjectId,
    position: u64,
  },
}

/// The representation chosen for one object: its base, the delta when it has one, its depth.
struct Choice {
  base: Base,
  delta: Option<Vec<u8>>,
  depth: u64,
}

/// A candidate base an object's trials try: the object its path held before, or an earlier entry
/// of its kind, by its index among the encoder's recent entries of that kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Candidate {
  Named,
  Recent(usize),
}

/// Where an object's encoding stands (A-718).
enum PutStage {
  /// Trying its candidate bases, a step of a search at a time.
  Trials,
  /// Sampling the levels on the data's first window, `level` next.
  Sample { level: u32 },
  /// Deflating the data a window a step: the stream, the entry's CRC so far, the next byte to
  /// feed, and the entry's header, written with the first step.
  Deflate {
    compress: super::deflaters::Deflater,
    crc: crc32fast::Hasher,
    next: usize,
    header: Vec<u8>,
    level: u32,
  },
}

/// An object being encoded a step at a time ([`Encoder::begin`], [`Encoder::step`]).
pub(crate) struct Putting {
  object: ToEncode,
  /// Where its entry begins in its pack.
  at: u64,
  /// Whether an earlier entry is named by its offset back.
  by_offset: bool,
  /// The candidate bases, in the order they are tried.
  tries: Vec<Candidate>,
  /// The candidate being tried, by its index in `tries`.
  trying: usize,
  /// Its search.
  search: Search,
  /// The owner's nanoseconds its trial has taken so far.
  trial_ns: u64,
  /// The shortest representation so far: the object's length, or the best delta's.
  best: usize,
  /// The representation chosen so far.
  choice: Choice,
  stage: PutStage,
}

impl Putting {
  /// The bytes its entry holds: the delta chosen, or the object.
  fn data(&self) -> &[u8] {
    self.choice.delta.as_deref().unwrap_or(&self.object.bytes)
  }

  /// How its entry holds its object, as chosen.
  fn representation(&self) -> (Representation, Stored, Option<u64>) {
    match self.choice.base {
      Base::Whole => (Representation::Whole(self.object.kind), Stored::Whole, None),
      Base::Earlier { at: base, .. } if self.by_offset => (
        Representation::OfsDelta { base },
        Stored::Offset,
        Some(base),
      ),
      Base::Earlier { id, position, .. } | Base::Named { id, position } => (
        Representation::RefDelta { base: id },
        Stored::Reference,
        Some(position),
      ),
    }
  }

  /// The deflate stage at `level`: the entry's header written, its CRC begun.
  fn deflating(&self, level: u32) -> Result<PutStage, FragmentRefused> {
    let (representation, _, _) = self.representation();
    let header = Header {
      representation,
      size: to_u64(self.data().len()),
    };
    let mut written = Vec::new();
    entry::write(header, self.at, &mut written).map_err(FragmentRefused::Entry)?;
    Ok(PutStage::Deflate {
      compress: super::deflaters::deflater(level),
      crc: crc32fast::Hasher::new(),
      next: 0,
      header: written,
      level,
    })
  }

  /// The bytes its next step is given (A-718, main's ruling of 2026-11-21 07:30: a unit sized from its measured cost
  /// within the step budget, never a fixed count): a search step or a deflate step the bytes the machine's measured
  /// rate for that work does in `quantum_ns` ([`Rates`](super::learn::Rates)), one at least and `window` at most (the
  /// most a step holds); a level's sample its whole window, the bytes a level is chosen on. A search or deflate step a
  /// window's work at a quantum of a few microseconds ran past it nearly every time: 844,380 of 992,574 turns on git/git
  /// (w-git's r52).
  pub(crate) fn unit_bytes(
    &self,
    rates: &crate::store::learn::Rates,
    quantum_ns: u64,
    window: usize,
  ) -> usize {
    let per_kib = match self.stage {
      PutStage::Trials => rates.search_ns_per_kib,
      PutStage::Sample { .. } => return window.max(1),
      PutStage::Deflate { level, .. } => usize::try_from(level)
        .ok()
        .and_then(|level| rates.deflate_ns_per_kib.get(level))
        .copied()
        .unwrap_or(0),
    };
    let bytes = if per_kib == 0 {
      window.max(1)
    } else {
      let bought = u128::from(quantum_ns)
        .saturating_mul(u128::from(crate::store::learn::KIB))
        .checked_div(u128::from(per_kib))
        .unwrap_or(0);
      usize::try_from(bought)
        .unwrap_or(usize::MAX)
        .clamp(1, window.max(1))
    };
    // A deflate step is a whole number of pieces, one at least, so every step begins where a piece does.
    match self.stage {
      PutStage::Deflate { .. } => (bytes / DEFLATE_PIECE).max(1).saturating_mul(DEFLATE_PIECE),
      _ => bytes,
    }
  }

  /// Whether its next step samples a level ([`Putting::unit_bytes`]: its window's bytes, the bytes a level is chosen
  /// on, at most ten steps a kind a repository).
  pub(crate) fn sampling(&self) -> bool {
    matches!(self.stage, PutStage::Sample { .. })
  }

  /// Aborts pending level sampling when request `Admission` cannot hold the sampler buffer,
  /// transitioning `PutStage::Sample` straight to `PutStage::Deflate` at the provisional level.
  pub(crate) fn abort_sampling(&mut self, exchange: Exchange) -> Result<(), FragmentRefused> {
    if self.sampling() {
      self.stage = self.deflating(provisional_level(exchange))?;
    }
    Ok(())
  }

  /// Object kind being encoded by this [`Putting`].
  pub(crate) fn kind(&self) -> Kind {
    self.object.kind
  }
}

/// Format: the bytes a deflate stream is fed at a time, whoever feeds it and however long their step (zlib's
/// `MIN_LOOKAHEAD`: the longest match, 258 bytes, the shortest, 3, and one, RFC 1951 §3.2.5 and zlib's `deflate.h`).
/// zlib-rs's output depends on how its input is cut (measured 2026-11-21: one call 10,367 bytes, a byte at a time
/// 10,385, 258-byte pieces 10,410), so every stream is cut here, and a step sized by its time (A-718) is a number of
/// pieces: one input, one output, on every machine. Within 0.6% of one call's ratio at levels 1, 6 and 9 for any piece
/// from 64 bytes; a piece took 0.28, 0.85 and 1.70 us at those levels on an M4 Max, inside the step budget's 2.2 us.
/// Format: 258 + 3 + 1, zlib's `MIN_LOOKAHEAD` as above.
pub(crate) const DEFLATE_PIECE: usize = 262;

/// What a step of an object's encoding gave.
pub(crate) enum Put {
  /// The entry's next bytes, and more to come.
  More(Vec<u8>),
  /// The entry's last bytes, and its record.
  Done(Vec<u8>, Placed),
}

/// An earlier entry a delta may name: its object, its incrementally built block index (built at
/// most once across every trial that tests it), where its entry begins, and its chain's depth.
struct Recent {
  id: ObjectId,
  position: u64,
  bytes: Vec<u8>,
  index: RefCell<BlockIndex>,
  at: u64,
  depth: u64,
}

/// Cooperative progress across one zlib level trial over [`KindSample::lens`] (A-718).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrialProgress {
  level: u32,
  cap: usize,
  obj_idx: usize,
  byte_offset: usize,
  remaining: usize,
  total_in: u64,
  total_out: u64,
}

impl TrialProgress {
  fn new(level: u32, cap: usize) -> Self {
    Self {
      level,
      cap,
      obj_idx: 0,
      byte_offset: 0,
      remaining: cap,
      total_in: 0,
      total_out: 0,
    }
  }

  fn advance(&mut self, taken: usize, full: usize, out_len: usize) {
    self.total_in = self.total_in.saturating_add(to_u64(taken));
    self.total_out = self.total_out.saturating_add(to_u64(out_len));
    self.byte_offset = self.byte_offset.saturating_add(full);
    self.remaining = self.remaining.saturating_sub(taken);
    self.obj_idx = self.obj_idx.saturating_add(1);
  }
}

/// Grows `vec` geometrically up to `needed`, clamped so capacity never exceeds `max_cap`.
fn reserve_bounded<T>(vec: &mut Vec<T>, needed: usize, max_cap: usize) {
  if needed > vec.capacity() {
    let target = vec.capacity().saturating_mul(2).max(needed).min(max_cap);
    vec.reserve_exact(target.saturating_sub(vec.len()));
  }
}

/// Buffered individual object samples for one [`Kind`], keeping object boundaries intact so zlib
/// sampling deflates each object in its own independent stream without cross-object LZ77 bias.
#[derive(Default)]
struct KindSample {
  bytes: Vec<u8>,
  lens: Vec<u16>,
  trial: Option<TrialProgress>,
}

impl KindSample {
  fn held_bytes(&self) -> u64 {
    let data = to_u64(self.bytes.capacity());
    let meta = to_u64(self.lens.capacity()).saturating_mul(to_u64(core::mem::size_of::<u16>()));
    data.saturating_add(meta)
  }

  fn take_or_start_trial(&mut self, level: u32, cap: usize) -> TrialProgress {
    match self.trial.take() {
      Some(progress) if progress.level == level && progress.cap == cap => progress,
      _ => TrialProgress::new(level, cap),
    }
  }

  fn next_piece(&self, progress: &TrialProgress) -> Option<(&[u8], usize)> {
    if progress.remaining == 0 {
      return None;
    }
    let full = usize::from(*self.lens.get(progress.obj_idx)?);
    let take = full.min(progress.remaining);
    let end = progress.byte_offset.saturating_add(take);
    let piece = self.bytes.get(progress.byte_offset..end)?;
    Some((piece, full))
  }
}

/// Aggregates individual object samples per [`Kind`] up to [`DEFLATE_WINDOW_BYTES`] (32 KiB)
/// before sampling zlib levels `0..LEVELS` into [`Levels`], preventing one tiny or incompressible
/// initial object from locking in a distorted compression level while matching real per-object
/// packfile deflate framing 1:1.
#[derive(Default)]
pub(crate) struct LevelSampler {
  buffers: BTreeMap<Kind, KindSample>,
}

impl LevelSampler {
  /// Records up to the remaining capacity toward `cap.min(DEFLATE_WINDOW_BYTES)` from `sample`
  /// as an independent object slice for `kind`; returns `true` once accumulated bytes reach `cap`.
  pub(crate) fn feed_up_to(&mut self, kind: Kind, sample: &[u8], cap: usize) -> bool {
    let cap = cap.clamp(1, DEFLATE_WINDOW_BYTES);
    let entry = self.buffers.entry(kind).or_default();
    let room = cap.saturating_sub(entry.bytes.len());
    if room > 0 && !sample.is_empty() {
      let take = sample.len().min(room);
      let needed_bytes = entry.bytes.len().saturating_add(take);
      reserve_bounded(&mut entry.bytes, needed_bytes, cap);
      let needed_lens = entry.lens.len().saturating_add(1);
      let max_lens = needed_lens
        .saturating_add(cap.saturating_sub(needed_bytes))
        .min(cap);
      reserve_bounded(&mut entry.lens, needed_lens, max_lens);
      if let Some(prefix) = sample.get(..take) {
        entry.bytes.extend_from_slice(prefix);
        if let Ok(len) = u16::try_from(take) {
          entry.lens.push(len);
        }
        entry.trial = None;
      }
    }
    entry.bytes.len() >= cap
  }

  /// Mutably borrows the accumulated per-object sample buffer for `kind`, if non-empty.
  fn sample_of_mut(&mut self, kind: Kind) -> Option<&mut KindSample> {
    self
      .buffers
      .get_mut(&kind)
      .filter(|entry| !entry.bytes.is_empty())
  }

  /// Total heap capacity currently held by buffered per-kind samples and object lengths (for
  /// A-856 / `Admission` accounting).
  pub(crate) fn held_bytes(&self) -> u64 {
    self
      .buffers
      .values()
      .fold(0_u64, |sum, entry| sum.saturating_add(entry.held_bytes()))
  }

  /// Drops any buffered sample bytes for `kind`.
  fn clear_kind(&mut self, kind: Kind) {
    self.buffers.remove(&kind);
  }

  /// Drops all buffered sample bytes across every kind.
  pub(crate) fn clear(&mut self) {
    self.buffers.clear();
  }
}

/// Outcome of querying the zlib level for an object kind before deflating
/// ([`Encoder::prepare_level`], [`Encoder::sample_step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LevelChoice {
  /// Deflate immediately at this learned or provisional level.
  Ready(u32),
  /// Sample zlib levels `0..LEVELS` cooperatively one trial level per step, starting at `level`.
  Sample { level: u32 },
}

/// Provisional zlib level derived purely from the machine's measured reference corpus (`Rates`) at
/// the live `exchange` while [`LevelSampler`] aggregates representative bytes up to
/// [`DEFLATE_WINDOW_BYTES`] (zero hardcoded level literals, R3).
pub(crate) fn provisional_level(exchange: Exchange) -> u32 {
  let mut best: Option<(i128, u32)> = None;
  for trial in 0..LEVELS {
    let idx = usize::try_from(trial).unwrap_or(0);
    let ns_per_kib = exchange
      .rates
      .deflate_ns_per_kib
      .get(idx)
      .copied()
      .unwrap_or(0);
    let saved_pm = exchange
      .rates
      .deflate_saved_per_mille
      .get(idx)
      .copied()
      .unwrap_or(0);
    let saved = saved_pm.saturating_mul(super::learn::KIB);
    let ns = ns_per_kib.saturating_mul(super::learn::PER_MILLE);
    let net = exchange.net(saved, ns);
    if best.is_none_or(|(value, _)| net > value) {
      best = Some((net, trial));
    }
  }
  best.map_or(0, |(_, trial)| trial)
}

/// The incremental encoder (module docs): the earlier entries a delta may name, kept per kind.
pub(crate) struct Encoder {
  /// Whether a delta names an earlier entry by its offset back, as `ofs-delta` allows, or by id.
  by_offset: bool,
  /// For each kind, the entries a delta may name, the nearest last.
  recent: BTreeMap<Kind, VecDeque<Recent>>,
  /// Per-kind sample accumulator aggregating up to [`DEFLATE_WINDOW_BYTES`] before sampling levels.
  sampler: LevelSampler,
}

impl Encoder {
  /// An encoder with nothing before it; `by_offset` names earlier entries by offset.
  pub(crate) fn new(by_offset: bool) -> Encoder {
    Encoder {
      by_offset,
      recent: BTreeMap::new(),
      sampler: LevelSampler::default(),
    }
  }

  /// Total heap capacity held by buffered level samples for A-856 and request `Admission`.
  pub(crate) fn sampler_bytes(&self) -> u64 {
    self.sampler.held_bytes()
  }

  /// Drops all buffered level samples across every kind.
  pub(crate) fn clear_sampler(&mut self) {
    self.sampler.clear();
  }

  /// Prepares the zlib level for `kind` from `learning.levels` or [`LevelSampler`]: returns
  /// [`LevelChoice::Ready`] with the learned (or provisional) level, or [`LevelChoice::Sample`]
  /// once the sampler reaches `cap.min(DEFLATE_WINDOW_BYTES)` so the caller drives one trial level
  /// per cooperative step via [`Self::sample_step`] (A-718).
  pub(crate) fn prepare_level(
    &mut self,
    kind: Kind,
    sample: &[u8],
    cap: usize,
    learning: &Learning<'_>,
  ) -> LevelChoice {
    if let Some(level) = learning.levels.level(kind, learning.exchange) {
      self.sampler.clear_kind(kind);
      return LevelChoice::Ready(level);
    }
    if self.sampler.feed_up_to(kind, sample, cap) {
      LevelChoice::Sample { level: 0 }
    } else {
      LevelChoice::Ready(provisional_level(learning.exchange))
    }
  }

  /// Runs one cooperative slice of zlib trial `level` independently across `kind`'s recorded
  /// object slices (clamped to `window.min(DEFLATE_WINDOW_BYTES)` total input bytes), yielding
  /// back to the shard scheduler once `budget` elapses after at least one object advances, and
  /// returning either the current/next trial level or the chosen learned level once all `0..LEVELS`
  /// finish (A-718).
  pub(crate) fn sample_step(
    &mut self,
    kind: Kind,
    fallback: &[u8],
    (level, window): (u32, usize),
    learning: &mut Learning<'_>,
    budget: &mut SampleBudget<'_>,
  ) -> Result<LevelChoice, FragmentRefused> {
    let cap = window.clamp(1, DEFLATE_WINDOW_BYTES);
    if let Some(entry) = self.sampler.sample_of_mut(kind) {
      if !sample_level_objects_step(kind, entry, (level, cap), learning, budget)? {
        return Ok(LevelChoice::Sample { level });
      }
    } else {
      let slice = fallback.get(..cap.min(fallback.len())).unwrap_or_default();
      sample_level(kind, slice, level, learning)?;
    }
    let next = level.saturating_add(1);
    if next < LEVELS {
      return Ok(LevelChoice::Sample { level: next });
    }
    self.sampler.clear_kind(kind);
    Ok(LevelChoice::Ready(
      learning.levels.level(kind, learning.exchange).unwrap_or(0),
    ))
  }

  /// Begins encoding `object` as the entry beginning `at` bytes into its pack (A-718: an object a
  /// window's work a step, [`Encoder::step`]): its candidate bases chosen now, the named base first,
  /// then the window's earlier entries of its kind, the nearest first, whose chains have room.
  pub(crate) fn begin(&mut self, object: ToEncode, at: u64, learning: &Learning<'_>) -> Putting {
    let mut tries = Vec::new();
    if learning.depth > 0 {
      if object.named.is_some() {
        tries.push(Candidate::Named);
      }
      let recent = self.recent.get(&object.kind).map_or(0, VecDeque::len);
      let window = learning.window.size(learning.exchange, recent);
      tries.extend((0..recent).rev().take(window).map(Candidate::Recent));
    }
    let best = object.bytes.len();
    Putting {
      object,
      at,
      by_offset: self.by_offset,
      tries,
      trying: 0,
      search: Search::new(),
      trial_ns: 0,
      best,
      choice: Choice {
        base: Base::Whole,
        delta: None,
        depth: 0,
      },
      stage: PutStage::Trials,
    }
  }

  /// One step of `putting`, at most `unit` bytes of search/deflate work and level sampling
  /// bounded by `store_window.min(DEFLATE_WINDOW_BYTES)` (A-718; `learn.rs`): a step of one
  /// candidate's delta search, one level sampled on the kind's accumulated sample, or a slice of
  /// the data deflated; the entry's bytes made so far, and once done its record. The object is
  /// then kept as a candidate.
  pub(crate) fn step(
    &mut self,
    putting: &mut Putting,
    learning: &mut Learning<'_>,
    (unit, store_window): (usize, usize),
    budget: &mut SampleBudget<'_>,
  ) -> Result<Put, FragmentRefused> {
    let unit = unit.max(1);
    let store_window = store_window.max(1);
    match putting.stage {
      PutStage::Trials => {
        self.trial_step(putting, learning, (unit, store_window))?;
        Ok(Put::More(Vec::new()))
      }
      PutStage::Sample { level } => {
        let kind = putting.object.kind;
        putting.stage = match self.sample_step(
          kind,
          putting.data(),
          (level, store_window),
          learning,
          budget,
        )? {
          LevelChoice::Sample { level: next } => PutStage::Sample { level: next },
          LevelChoice::Ready(chosen) => putting.deflating(chosen)?,
        };
        Ok(Put::More(Vec::new()))
      }
      PutStage::Deflate { .. } => self.deflate_step(putting, learning, unit),
    }
  }

  /// A step of the trials: a step of the current candidate's search (bounded by `unit`), or, with
  /// none left, the level chosen: the one its kind's levels learned, or, once [`LevelSampler`] has
  /// aggregated [`DEFLATE_WINDOW_BYTES`] of representative bytes for that kind, sampled into
  /// `Levels` (clamped to `store_window.min(DEFLATE_WINDOW_BYTES)` in [`Self::sample_step`]);
  /// before the window fills, uses [`provisional_level`] so one tiny or incompressible object
  /// cannot lock in a biased level.
  fn trial_step(
    &mut self,
    putting: &mut Putting,
    learning: &mut Learning<'_>,
    (unit, store_window): (usize, usize),
  ) -> Result<(), FragmentRefused> {
    let Some(candidate) = putting.tries.get(putting.trying).copied() else {
      let kind = putting.object.kind;
      putting.stage = match self.prepare_level(kind, putting.data(), store_window, learning) {
        LevelChoice::Sample { level } => PutStage::Sample { level },
        LevelChoice::Ready(level) => putting.deflating(level)?,
      };
      return Ok(());
    };
    let (base_len, step) = match candidate {
      Candidate::Named => {
        let base: &[u8] = putting
          .object
          .named
          .as_ref()
          .map_or(&[][..], |named| &named.bytes);
        let step = putting
          .search
          .step_bounded(base, &putting.object.bytes, unit, putting.best);
        (base.len(), step)
      }
      Candidate::Recent(index) => match self
        .recent
        .get(&putting.object.kind)
        .and_then(|recent| recent.get(index))
      {
        Some(recent) => {
          let mut block_index = recent.index.borrow_mut();
          let step = putting.search.step_indexed(
            &recent.bytes,
            &mut block_index,
            &putting.object.bytes,
            unit,
            putting.best,
          );
          (recent.bytes.len(), step)
        }
        None => {
          let step = putting
            .search
            .step_bounded(&[], &putting.object.bytes, unit, putting.best);
          (0, step)
        }
      },
    };
    let SearchStep::Done(delta) = step else {
      return Ok(());
    };
    // The trial's time is the machine's measured rate over the bytes it searched (`Rates`), never the clock's.
    putting.trial_ns = learning
      .exchange
      .rates
      .search_ns(to_u64(base_len), to_u64(putting.object.bytes.len()));
    let rank = putting.trying.saturating_add(1);
    let len = delta.as_ref().map_or(usize::MAX, Vec::len);
    let saved = u64::try_from(putting.best.saturating_sub(len)).unwrap_or(u64::MAX);
    learning.window.record(rank, saved, putting.trial_ns);
    if len < putting.best {
      putting.best = len;
      putting.choice = match candidate {
        Candidate::Named => Choice {
          base: putting
            .object
            .named
            .as_ref()
            .map_or(Base::Whole, |named| Base::Named {
              id: named.id,
              position: named.position,
            }),
          delta,
          depth: 1,
        },
        Candidate::Recent(index) => {
          let recent = self
            .recent
            .get(&putting.object.kind)
            .and_then(|recent| recent.get(index));
          match recent {
            Some(recent) => Choice {
              base: Base::Earlier {
                at: recent.at,
                id: recent.id,
                position: recent.position,
              },
              delta,
              depth: recent.depth.saturating_add(1),
            },
            None => Choice {
              base: Base::Whole,
              delta: None,
              depth: 0,
            },
          }
        }
      };
    }
    putting.trying = putting.trying.saturating_add(1);
    putting.search = Search::new();
    putting.trial_ns = 0;
    Ok(())
  }

  /// A step of the deflate: the entry's header first, then a window of the data; once the last is
  /// fed, the entry's record, and the object kept as a candidate.
  fn deflate_step(
    &mut self,
    putting: &mut Putting,
    learning: &mut Learning<'_>,
    window: usize,
  ) -> Result<Put, FragmentRefused> {
    let PutStage::Deflate {
      ref mut compress,
      ref mut crc,
      ref mut next,
      ref mut header,
      ..
    } = putting.stage
    else {
      return Ok(Put::More(Vec::new()));
    };
    let mut bytes = core::mem::take(header);
    let data = match &putting.choice.delta {
      Some(delta) => delta.as_slice(),
      None => putting.object.bytes.as_slice(),
    };
    let from = (*next).min(data.len());
    let to = from.saturating_add(window).min(data.len());
    let last = to >= data.len();
    bytes.extend_from_slice(&deflate_more(
      compress.state()?,
      data.get(from..to).unwrap_or_default(),
      last,
    )?);
    *next = to;
    crc.update(&bytes);
    if !last {
      return Ok(Put::More(bytes));
    }
    let crc = crc.clone().finalize();
    let (_, stored, base) = putting.representation();
    let placed = Placed {
      id: putting.object.id,
      position: putting.object.position,
      kind: putting.object.kind,
      offset: putting.at,
      crc,
      depth: putting.choice.depth,
      stored,
      base,
    };
    let object = core::mem::replace(
      &mut putting.object,
      ToEncode {
        id: placed.id,
        position: placed.position,
        kind: placed.kind,
        bytes: Vec::new(),
        named: None,
      },
    );
    self.remember(object, (putting.at, putting.choice.depth), learning);
    Ok(Put::Done(bytes, placed))
  }

  /// Keeps `object`, written at `at` with a chain `depth` deep, as a candidate while its chain has
  /// room, and lets go of the candidates of its kind past what the window tries now.
  pub(crate) fn remember(
    &mut self,
    object: ToEncode,
    (at, depth): (u64, u64),
    learning: &Learning<'_>,
  ) {
    if depth >= learning.depth {
      return;
    }
    let keep = learning.window.size(learning.exchange, usize::MAX);
    let recent = self.recent.entry(object.kind).or_default();
    recent.push_back(Recent {
      id: object.id,
      position: object.position,
      bytes: object.bytes,
      index: RefCell::new(BlockIndex::default()),
      at,
      depth,
    });
    while recent.len() > keep {
      recent.pop_front();
    }
  }

  /// Drops every kept window candidate, its block index, and buffered level samples once no
  /// further object will be encoded.
  pub(crate) fn clear_recent(&mut self) {
    self.recent.clear();
    self.sampler.clear();
  }
}

/// A fragment's bytes and entries.
pub(crate) type Encoded = (Vec<u8>, Vec<Placed>);

/// A record's offsets moved from its pack's count to its fragment's: its own, and an offset
/// delta's base.
pub(crate) fn in_fragment(mut record: Placed) -> Placed {
  record.offset = record.offset.saturating_sub(PACK_HEADER_LEN);
  if record.stored == Stored::Offset {
    record.base = record.base.map(|base| base.saturating_sub(PACK_HEADER_LEN));
  }
  record
}

/// Format: RFC 1951 §3.2.5 deflate LZ77 sliding window size (32 KiB). Sampling beyond one deflate
/// window adds no history-window compression accuracy while multiplying cold-sample CPU work.
const DEFLATE_WINDOW_BYTES: usize = 1 << 15;

/// One level sampled on `sample`: deflated at `level`, timed and taught to `kind`'s levels.
fn sample_level(
  kind: Kind,
  sample: &[u8],
  level: u32,
  learning: &mut Learning<'_>,
) -> Result<(), FragmentRefused> {
  let output = deflate(sample, level)?;
  let ns = learning
    .exchange
    .rates
    .deflate_ns(level, to_u64(sample.len()));
  learning.levels.record(
    kind,
    level,
    (to_u64(sample.len()), to_u64(output.len()), ns),
  );
  Ok(())
}

/// Deflates `data` into `out` in [`DEFLATE_PIECE`] chunks, finishing the stream when `last`.
fn deflate_more_into(
  compress: &mut Compress,
  data: &[u8],
  last: bool,
  out: &mut Vec<u8>,
) -> Result<(), FragmentRefused> {
  let mut pieces = data.chunks(DEFLATE_PIECE).peekable();
  if pieces.peek().is_none() {
    deflate_piece(compress, &[], last, out)?;
  }
  while let Some(piece) = pieces.next() {
    deflate_piece(compress, piece, last && pieces.peek().is_none(), out)?;
  }
  Ok(())
}

/// Deflates one sampled object `piece` into cleared reusable buffer `out`, returning its
/// compressed byte length.
fn deflate_object_into(
  compress: &mut Compress,
  piece: &[u8],
  out: &mut Vec<u8>,
) -> Result<usize, FragmentRefused> {
  out.clear();
  let want = piece.len().saturating_add(1);
  if out.capacity() < want {
    out.reserve(want);
  }
  deflate_more_into(compress, piece, true, out)?;
  Ok(out.len())
}

/// Runs one cooperative slice of sampling `level` independently across `entry`'s recorded object
/// slices up to `cap` total input bytes, borrowing one TLS `Deflater` and reusable scratch buffer
/// per step and yielding once `budget` elapses after advancing at least one object (A-718).
/// Returns `true` once `level` has completed all slices and recorded into `learning.levels`.
fn sample_level_objects_step(
  kind: Kind,
  entry: &mut KindSample,
  (level, cap): (u32, usize),
  learning: &mut Learning<'_>,
  budget: &mut SampleBudget<'_>,
) -> Result<bool, FragmentRefused> {
  let mut progress = entry.take_or_start_trial(level, cap);
  let mut deflater = super::deflaters::deflater(level);
  let compress = deflater.state()?;
  let mut scratch = Vec::new();
  let mut ran = 0usize;
  while let Some((piece, full)) = entry.next_piece(&progress) {
    if ran > 0 {
      compress.reset();
    }
    let out_len = deflate_object_into(compress, piece, &mut scratch)?;
    progress.advance(piece.len(), full, out_len);
    ran = ran.saturating_add(1);
    if entry.next_piece(&progress).is_some() && budget.spent() {
      entry.trial = Some(progress);
      return Ok(false);
    }
  }
  let ns = learning.exchange.rates.deflate_ns(level, progress.total_in);
  learning
    .levels
    .record(kind, level, (progress.total_in, progress.total_out, ns));
  Ok(true)
}

fn to_u64(len: usize) -> u64 {
  u64::try_from(len).unwrap_or(u64::MAX)
}

/// `data` deflated as a zlib stream at `level`, through flate2.
pub(crate) fn deflate(data: &[u8], level: u32) -> Result<Vec<u8>, FragmentRefused> {
  deflate_more(super::deflaters::deflater(level).state()?, data, true)
}

/// `data` fed to `compress` whole, and what it gave out: all of it once `last`, the stream ended;
/// otherwise what it gave so far, the rest kept for the input after.
pub(crate) fn deflate_more(
  compress: &mut Compress,
  data: &[u8],
  last: bool,
) -> Result<Vec<u8>, FragmentRefused> {
  // Fed a piece at a time whatever the call's length, so a stream fed by steps of any size is fed as one call feeds it,
  // writing directly into one output buffer with zero per-piece allocations.
  let mut out = Vec::with_capacity(data.len().saturating_add(1));
  deflate_more_into(compress, data, last, &mut out)?;
  Ok(out)
}

/// One piece of a deflate stream ([`deflate_more`]): `data` fed whole into `out`, the stream finished after it where `last`.
fn deflate_piece(
  compress: &mut Compress,
  data: &[u8],
  last: bool,
  out: &mut Vec<u8>,
) -> Result<(), FragmentRefused> {
  let flush = if last {
    FlushCompress::Finish
  } else {
    FlushCompress::None
  };
  let before = compress.total_in();
  loop {
    let consumed = compress.total_in().saturating_sub(before);
    let consumed = usize::try_from(consumed).map_err(|_| FragmentRefused::Deflate)?;
    let rest = data.get(consumed..).unwrap_or_default();
    if out.len() == out.capacity() {
      let grow = out.capacity().max(data.len().saturating_add(1)).max(1);
      out.reserve(grow);
    }
    let status = compress
      .compress_vec(rest, out, flush)
      .map_err(|_| FragmentRefused::Deflate)?;
    let taken = compress.total_in().saturating_sub(before);
    if status == Status::StreamEnd || (!last && taken == to_u64(data.len())) {
      return Ok(());
    }
    let grow = out.capacity().max(1);
    out.reserve(grow);
  }
}

#[cfg(test)]
mod w_perf_probe {
  #[test]
  fn probe_deflate_feeding() {
    use flate2::{Compress, Compression};
    // A text-like corpus: lines of words, as a pushed source file.
    let mut data = Vec::new();
    for i in 0..4000u32 {
      data.extend_from_slice(
        format!(
          "line {i}: the quick brown fox {} jumps over {} lazy dogs\n",
          i % 37,
          i % 11
        )
        .as_bytes(),
      );
    }
    for level in [1u32, 6, 9] {
      let feed = |piece: usize| {
        let mut c = Compress::new(Compression::new(level), true);
        let mut out = Vec::new();
        let mut at = 0;
        let start = std::time::Instant::now();
        let mut pieces = 0u32;
        while at < data.len() {
          let to = (at + piece).min(data.len());
          out.extend(super::deflate_more(&mut c, &data[at..to], to == data.len()).unwrap());
          at = to;
          pieces += 1;
        }
        (out.len(), start.elapsed().as_nanos() as f64 / pieces as f64)
      };
      let whole = feed(data.len());
      let mut line = format!(
        "W-PERF-PROBE level {level} input {} whole {}",
        data.len(),
        whole.0
      );
      for piece in [16usize, 32, 64, 128, 262, 1024, 32768] {
        let (len, ns) = feed(piece);
        line.push_str(&format!(
          " | {piece}: {len} ({:+.2}%) {ns:.0} ns/piece",
          (len as f64 / whole.0 as f64 - 1.0) * 100.0
        ));
      }
      eprintln!("{line}");
    }
  }
}

#[cfg(test)]
mod w12d_sampling_tests {
  use super::*;
  use crate::store::learn::{Exchange, Levels, Rates, Window};

  const TEST_RATES: Rates = Rates {
    deflate_ns_per_kib: [
      2_000, 8_000, 9_000, 11_000, 14_000, 17_000, 20_000, 26_000, 40_000, 60_000,
    ],
    deflate_saved_per_mille: [0, 520, 540, 560, 580, 590, 600, 605, 608, 610],
    search_ns_per_kib: 4_000,
  };

  fn pseudo_random_bytes(count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count);
    let mut state: u64 = 0x517c_c1b7_2722_0a95;
    for _ in 0..count {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      out.push((state & 0xFF) as u8);
    }
    out
  }

  fn sample_source_bytes() -> Vec<u8> {
    let mut source = Vec::new();
    for line in 0..1000u32 {
      source.extend_from_slice(
        format!(
          "fn handler_{line}(input: &[u8]) -> usize {{ input.len() + {} }}\n",
          line % 17
        )
        .as_bytes(),
      );
    }
    source
  }

  struct StillClock;

  impl Clock for StillClock {
    fn now_ns(&mut self) -> u64 {
      0
    }
  }

  struct StepClock {
    now: u64,
    step_ns: u64,
  }

  impl Clock for StepClock {
    fn now_ns(&mut self) -> u64 {
      let current = self.now;
      self.now = self.now.saturating_add(self.step_ns);
      current
    }
  }

  fn run_cooperative_sample(
    encoder: &mut Encoder,
    kind: Kind,
    sample: &[u8],
    learning: &mut Learning<'_>,
  ) -> (u32, u32) {
    let mut choice = encoder.prepare_level(kind, sample, DEFLATE_WINDOW_BYTES, learning);
    let mut steps = 0u32;
    let mut clock = StillClock;
    loop {
      match choice {
        LevelChoice::Ready(chosen) => return (chosen, steps),
        LevelChoice::Sample { level } => {
          steps = steps.saturating_add(1);
          let mut budget = SampleBudget::start(&mut clock, u64::MAX);
          choice = encoder
            .sample_step(
              kind,
              sample,
              (level, DEFLATE_WINDOW_BYTES),
              learning,
              &mut budget,
            )
            .expect("sample step");
        }
      }
    }
  }

  /// W12-D first-blob sampling bias: a tiny 5-byte blob and a 300-byte incompressible blob must
  /// not prematurely lock `Levels` to zero compression; once aggregated samples reach
  /// `DEFLATE_WINDOW_BYTES` (32 KiB) of representative source text, a slow WAN exchange selects
  /// compression (`level > 0`) while a fast loopback exchange selects level `0`.
  #[test]
  fn tiny_and_incompressible_initial_blobs_do_not_bias_learned_levels() {
    let slow_wan = Exchange {
      ns: 1_000,
      bytes: 1,
      rates: TEST_RATES,
    };
    let fast_loopback = Exchange {
      ns: 1,
      bytes: 10,
      rates: TEST_RATES,
    };
    let mut window = Window::default();
    let mut levels = Levels::default();
    let mut encoder = Encoder::new(true);
    let random_blob = pseudo_random_bytes(300);
    let source = sample_source_bytes();
    assert!(source.len() > DEFLATE_WINDOW_BYTES);
    let mut learning = Learning {
      window: &mut window,
      levels: &mut levels,
      depth: 0,
      exchange: slow_wan,
    };
    let (l1, s1) = run_cooperative_sample(&mut encoder, Kind::Blob, b"v1.0\n", &mut learning);
    let (l2, s2) = run_cooperative_sample(&mut encoder, Kind::Blob, &random_blob, &mut learning);
    assert_eq!(
      (s1, s2, learning.levels.has_kind(Kind::Blob)),
      (0, 0, false)
    );
    assert!(l1 > 0 && l2 > 0, "provisional levels compress: {l1}, {l2}");
    let (l3, steps) = run_cooperative_sample(&mut encoder, Kind::Blob, &source, &mut learning);
    assert_eq!((steps, encoder.sampler_bytes()), (LEVELS, 0));
    assert!(learning.levels.has_kind(Kind::Blob) && l3 > 0);
    assert_eq!(learning.levels.level(Kind::Blob, fast_loopback), Some(0));
  }

  /// W12-D Blocker #5(a) red-first: `Encoder::step` with `window = 4096` after feeding 32 KiB
  /// must clamp the sampled slice to `window.min(DEFLATE_WINDOW_BYTES)` so recorded `input <= 4096`.
  #[test]
  fn r1_blocker5a_encoder_step_clamps_sample_to_window() {
    let source = sample_source_bytes();
    assert!(source.len() > DEFLATE_WINDOW_BYTES);
    let mut encoder = Encoder::new(true);
    let mut window = Window::default();
    let mut levels = Levels::default();
    let exchange = Exchange {
      ns: 1_000,
      bytes: 1,
      rates: TEST_RATES,
    };
    let mut learning = Learning {
      window: &mut window,
      levels: &mut levels,
      depth: 0,
      exchange,
    };
    let obj = ToEncode {
      id: crate::object_name::name_of(crate::object_name::ObjectFormat::Sha1, Kind::Blob, &source)
        .unwrap(),
      position: 0,
      kind: Kind::Blob,
      bytes: source,
      named: None,
    };
    let mut putting = encoder.begin(obj, PACK_HEADER_LEN, &learning);
    let mut clock = StillClock;
    while !matches!(
      {
        let mut budget = SampleBudget::start(&mut clock, u64::MAX);
        encoder
          .step(
            &mut putting,
            &mut learning,
            (DEFLATE_PIECE, 4096),
            &mut budget,
          )
          .unwrap()
      },
      Put::Done(_, _)
    ) {}
    let (input, _, _) = learning
      .levels
      .recorded(Kind::Blob, 0)
      .expect("level 0 recorded");
    assert_eq!(
      input, 4096,
      "Encoder::step with store_window=4096 must sample exactly 4096 B, got {input}"
    );
  }

  fn assert_identical_incompressible_blobs_no_lz77(slow_wan: Exchange) {
    let chunk = pseudo_random_bytes(512);
    let exact_l0 = u64::try_from(deflate(&chunk, 0).unwrap().len()).unwrap() * 64;
    let exact_l1 = u64::try_from(deflate(&chunk, 1).unwrap().len()).unwrap() * 64;
    let mut encoder = Encoder::new(true);
    let mut window = Window::default();
    let mut levels = Levels::default();
    let mut learning = Learning {
      window: &mut window,
      levels: &mut levels,
      depth: 0,
      exchange: slow_wan,
    };
    let mut sampled_steps = 0u32;
    for _ in 0..64 {
      let (_, steps) = run_cooperative_sample(&mut encoder, Kind::Blob, &chunk, &mut learning);
      sampled_steps = sampled_steps.saturating_add(steps);
    }
    assert_eq!(sampled_steps, LEVELS, "exact 1 level trial per step");
    assert_eq!(encoder.sampler_bytes(), 0, "sampler cleared after sampling");
    let rec0 = learning.levels.recorded(Kind::Blob, 0).unwrap();
    let rec1 = learning.levels.recorded(Kind::Blob, 1).unwrap();
    assert_eq!(
      (rec0.0, rec0.1),
      (32_768, exact_l0),
      "level 0 output must equal 64 independent per-object streams"
    );
    assert_eq!(
      rec1.1, exact_l1,
      "level 1 output must NOT hallucinate cross-object LZ77 matches across identical blobs"
    );
    assert_eq!(
      learning.levels.level(Kind::Blob, slow_wan),
      Some(0),
      "incompressible individual 512 B blobs must pick level 0 even on slow WAN"
    );
  }

  fn assert_compressible_blobs_window_clamped(slow_wan: Exchange, fast_loopback: Exchange) {
    let text_blob: Vec<u8> = sample_source_bytes().into_iter().take(512).collect();
    let expected_clamped_l1 = deflate(&text_blob, 1).unwrap().len()
      + deflate(&text_blob, 1).unwrap().len()
      + deflate(&text_blob[..176], 1).unwrap().len();
    let mut enc = Encoder::new(true);
    let mut win = Window::default();
    let mut lvls = Levels::default();
    let mut learn = Learning {
      window: &mut win,
      levels: &mut lvls,
      depth: 0,
      exchange: slow_wan,
    };
    let mut last_choice = LevelChoice::Ready(0);
    for _ in 0..64 {
      last_choice = enc.prepare_level(Kind::Blob, &text_blob, DEFLATE_WINDOW_BYTES, &learn);
    }
    assert_eq!(last_choice, LevelChoice::Sample { level: 0 });
    let mut lvl = 0u32;
    let mut clock = StillClock;
    while let LevelChoice::Sample { level } = {
      let mut budget = SampleBudget::start(&mut clock, u64::MAX);
      enc
        .sample_step(
          Kind::Blob,
          &text_blob,
          (lvl, 1_200),
          &mut learn,
          &mut budget,
        )
        .unwrap()
    } {
      lvl = level;
    }
    let (in_b, out_b, _) = learn.levels.recorded(Kind::Blob, 1).unwrap();
    assert_eq!(
      (in_b, out_b),
      (1_200, u64::try_from(expected_clamped_l1).unwrap()),
      "window-clamped per-object output must match independent 512+512+176 streams"
    );
    assert!(learn.levels.level(Kind::Blob, slow_wan).unwrap() > 0);
    assert_eq!(learn.levels.level(Kind::Blob, fast_loopback), Some(0));
  }

  /// Per-object `LevelSampler` oracle (W12-D shallow regression fix): feeding 64 identical
  /// 512-byte high-entropy blobs (`32 KiB` total) must deflate each object in its own independent
  /// zlib stream (zero cross-object LZ77 matches), matching `64 * deflate(blob, lvl).len()`
  /// byte-for-byte and keeping level `0` even on slow WAN. Also verifies per-object exactness on
  /// compressible blobs and partial-object window clamping (`window = 1200`).
  #[test]
  fn per_object_level_sampler_does_not_hallucinate_cross_object_lz77_matches() {
    let slow_wan = Exchange {
      ns: 1_000,
      bytes: 1,
      rates: TEST_RATES,
    };
    let fast_loopback = Exchange {
      ns: 1,
      bytes: 10,
      rates: TEST_RATES,
    };
    assert_identical_incompressible_blobs_no_lz77(slow_wan);
    assert_compressible_blobs_window_clamped(slow_wan, fast_loopback);
  }

  /// Feeds `16_384` unique 2-byte blobs into `encoder` and checks bounded `lens` capacity.
  fn feed_sixteen_k_tiny_blobs(encoder: &mut Encoder, learning: &Learning<'_>) -> LevelChoice {
    let mut choice = LevelChoice::Ready(0);
    for idx in 0u16..16_384 {
      let blob = idx.to_le_bytes();
      choice = encoder.prepare_level(Kind::Blob, &blob, DEFLATE_WINDOW_BYTES, learning);
    }
    let entry = encoder.sampler.buffers.get(&Kind::Blob).expect("buffered");
    assert_eq!((entry.bytes.len(), entry.lens.len()), (32_768, 16_384));
    assert!(
      entry.lens.capacity() <= 16_384,
      "lens capacity {} must not overshoot max possible entries (16,384)",
      entry.lens.capacity()
    );
    assert_eq!(
      encoder.sampler_bytes(),
      to_u64(entry.bytes.capacity())
        .saturating_add(to_u64(entry.lens.capacity()).saturating_mul(2))
    );
    choice
  }

  /// Asserts that `LevelSampler::feed_up_to` never geometrically overshoots `cap` entries on
  /// non-power-of-two caps (`cap = 10_000` with 1-byte objects).
  fn assert_lens_capacity_capped_at_non_power_of_two() {
    let mut sampler = LevelSampler::default();
    for idx in 0u16..10_000 {
      let byte = [u8::try_from(idx & 0xFF).unwrap()];
      let _ = sampler.feed_up_to(Kind::Blob, &byte, 10_000);
    }
    let entry = sampler.buffers.get(&Kind::Blob).expect("buffered");
    assert_eq!(entry.lens.len(), 10_000);
    assert!(
      entry.lens.capacity() <= 10_000,
      "lens capacity {} must not overshoot cap 10,000",
      entry.lens.capacity()
    );
  }

  /// Drives cooperative sampling across all 10 levels on `16_384 x 2 B` blobs with a 50 us step
  /// quantum (`StepClock(2_000 ns)`), returning `(chosen, steps, max_objs_per_step, borrows)`.
  fn drive_sixteen_k_cooperative(
    encoder: &mut Encoder,
    learning: &mut Learning<'_>,
    mut choice: LevelChoice,
  ) -> (u32, u32, usize, u64) {
    let mut step_clock = StepClock {
      now: 0,
      step_ns: 2_000,
    };
    let _ = super::super::deflaters::take_counts();
    let mut steps = 0u32;
    let mut max_objs_per_step = 0usize;
    let mut prev_level = 0u32;
    let mut prev_idx = 0usize;
    let chosen = loop {
      let level = match choice {
        LevelChoice::Ready(lvl) => break lvl,
        LevelChoice::Sample { level } => level,
      };
      steps = steps.saturating_add(1);
      let mut budget = SampleBudget::start(&mut step_clock, 50_000);
      choice = encoder
        .sample_step(
          Kind::Blob,
          &[],
          (level, DEFLATE_WINDOW_BYTES),
          learning,
          &mut budget,
        )
        .expect("sample step");
      let progressed = match choice {
        LevelChoice::Sample { level: next } if next == prev_level => {
          let now_idx = encoder
            .sampler
            .buffers
            .get(&Kind::Blob)
            .and_then(|e| e.trial)
            .map_or(16_384, |t| t.obj_idx);
          let delta = now_idx.saturating_sub(prev_idx);
          prev_idx = now_idx;
          delta
        }
        LevelChoice::Sample { level: next } => {
          let delta = 16_384usize.saturating_sub(prev_idx);
          prev_level = next;
          prev_idx = 0;
          delta
        }
        LevelChoice::Ready(_) => 16_384usize.saturating_sub(prev_idx),
      };
      assert!(progressed >= 1, "each step must advance >= 1 object");
      max_objs_per_step = max_objs_per_step.max(progressed);
    };
    let counts = super::super::deflaters::take_counts();
    let borrows = counts.made.saturating_add(counts.reused);
    (chosen, steps, max_objs_per_step, borrows)
  }

  /// Runs a full single-pass (`StillClock`) reference sampling over `16_384 x 2 B` blobs and
  /// asserts byte-for-byte parity with `actual` across every level `0..LEVELS`.
  fn assert_sixteen_k_matches_full_reference(
    slow_wan: Exchange,
    actual_chosen: u32,
    actual_levels: &Levels,
  ) {
    let mut ref_enc = Encoder::new(true);
    let mut ref_win = Window::default();
    let mut ref_levels = Levels::default();
    let mut ref_learn = Learning {
      window: &mut ref_win,
      levels: &mut ref_levels,
      depth: 0,
      exchange: slow_wan,
    };
    let mut ref_choice = feed_sixteen_k_tiny_blobs(&mut ref_enc, &ref_learn);
    let mut still = StillClock;
    let ref_chosen = loop {
      match ref_choice {
        LevelChoice::Ready(lvl) => break lvl,
        LevelChoice::Sample { level } => {
          let mut budget = SampleBudget::start(&mut still, u64::MAX);
          ref_choice = ref_enc
            .sample_step(
              Kind::Blob,
              &[],
              (level, DEFLATE_WINDOW_BYTES),
              &mut ref_learn,
              &mut budget,
            )
            .expect("ref sample step");
        }
      }
    };
    assert_eq!(
      actual_chosen, ref_chosen,
      "selected level matches full reference"
    );
    for lvl in 0..LEVELS {
      assert_eq!(
        actual_levels.recorded(Kind::Blob, lvl),
        ref_learn.levels.recorded(Kind::Blob, lvl),
        "level {lvl} (total_in, total_out, ns) must match reference byte-for-byte"
      );
    }
    let expected_l0: u64 = (0u16..16_384)
      .map(|i| to_u64(deflate(&i.to_le_bytes(), 0).unwrap().len()))
      .sum();
    let (in0, out0, _) = actual_levels.recorded(Kind::Blob, 0).unwrap();
    assert_eq!((in0, out0), (32_768, expected_l0));
  }

  /// Runs 3 cooperative slices into level 0, then aborts via `clear_sampler`, asserting zero
  /// residual sampler bytes and zero partial level totals recorded.
  fn assert_sixteen_k_mid_trial_abort_cleans_up(slow_wan: Exchange) {
    let mut abort_enc = Encoder::new(true);
    let mut abort_win = Window::default();
    let mut abort_levels = Levels::default();
    let mut abort_learn = Learning {
      window: &mut abort_win,
      levels: &mut abort_levels,
      depth: 0,
      exchange: slow_wan,
    };
    let mut abort_choice = feed_sixteen_k_tiny_blobs(&mut abort_enc, &abort_learn);
    let mut abort_clock = StepClock {
      now: 0,
      step_ns: 2_000,
    };
    for _ in 0..3 {
      let LevelChoice::Sample { level } = abort_choice else {
        panic!("expected mid-trial Sample");
      };
      let mut budget = SampleBudget::start(&mut abort_clock, 50_000);
      abort_choice = abort_enc
        .sample_step(
          Kind::Blob,
          &[],
          (level, DEFLATE_WINDOW_BYTES),
          &mut abort_learn,
          &mut budget,
        )
        .expect("abort sample slice");
    }
    assert!(
      abort_enc
        .sampler
        .buffers
        .get(&Kind::Blob)
        .and_then(|e| e.trial)
        .is_some(),
      "trial in progress before abort"
    );
    abort_enc.clear_sampler();
    assert_eq!(abort_enc.sampler_bytes(), 0);
    assert_eq!(abort_learn.levels.recorded(Kind::Blob, 0), None);
  }

  /// W12-D R4 P2 Blocker #1 + P3 #1: 16,384 unique 2-byte blobs filling 32 KiB slice cooperatively
  /// across multiple `sample_step` calls per level (`steps > LEVELS`, `max_objs_per_step <= 25`),
  /// cap `lens` capacity growth, hoist one TLS `Deflater` per step, match a single-pass full
  /// reference run byte-for-byte across every level `0..LEVELS`, and release `sampler_bytes` to 0
  /// on both completion and mid-trial abort.
  #[test]
  fn r4_p2_blocker1_tiny_objects_sample_cooperatively_with_bounded_lens_and_hoisted_deflater() {
    assert_lens_capacity_capped_at_non_power_of_two();
    let slow_wan = Exchange {
      ns: 1_000,
      bytes: 1,
      rates: TEST_RATES,
    };
    let mut encoder = Encoder::new(true);
    let mut window = Window::default();
    let mut levels = Levels::default();
    let mut learning = Learning {
      window: &mut window,
      levels: &mut levels,
      depth: 0,
      exchange: slow_wan,
    };
    let initial = feed_sixteen_k_tiny_blobs(&mut encoder, &learning);
    assert_eq!(initial, LevelChoice::Sample { level: 0 });
    let (chosen, steps, max_objs_per_step, borrows) =
      drive_sixteen_k_cooperative(&mut encoder, &mut learning, initial);
    assert!(
      steps > LEVELS,
      "16,384 x 2 B blobs must slice cooperatively across > {LEVELS} steps (got {steps})"
    );
    assert!(
      max_objs_per_step <= 25,
      "bounded objects per 50 us quantum step (got {max_objs_per_step})"
    );
    assert_eq!(
      borrows,
      u64::from(steps),
      "one hoisted TLS Deflater borrow per step, not 163,840 per object"
    );
    assert_eq!(encoder.sampler_bytes(), 0, "sampler cleared on completion");
    assert_sixteen_k_matches_full_reference(slow_wan, chosen, learning.levels);
    assert_sixteen_k_mid_trial_abort_cleans_up(slow_wan);
  }

  /// Drives `Encoder::step` to completion on one blob and counts how many steps entered
  /// `PutStage::Sample`.
  fn step_blob_and_count_sample_steps(
    encoder: &mut Encoder,
    learning: &mut Learning<'_>,
    bytes: Vec<u8>,
  ) -> u32 {
    let obj = ToEncode {
      id: crate::object_name::name_of(crate::object_name::ObjectFormat::Sha1, Kind::Blob, &bytes)
        .unwrap(),
      position: 0,
      kind: Kind::Blob,
      bytes,
      named: None,
    };
    let mut putting = encoder.begin(obj, PACK_HEADER_LEN, learning);
    let mut clock = StillClock;
    let mut sample_steps = 0u32;
    loop {
      if putting.sampling() {
        sample_steps = sample_steps.saturating_add(1);
      }
      let mut budget = SampleBudget::start(&mut clock, u64::MAX);
      let put = encoder
        .step(
          &mut putting,
          learning,
          (DEFLATE_PIECE, DEFLATE_WINDOW_BYTES),
          &mut budget,
        )
        .expect("step");
      if matches!(put, Put::Done(_, _)) {
        return sample_steps;
      }
    }
  }

  /// W12-D shallow-clone lazy-level skip: on `fast_loopback` where stored level `0` algebraically
  /// dominates every compressed level `1..LEVELS`, `run_cooperative_sample` and `Encoder::step`
  /// return level `0` with zero sampling (`steps == 0`, `sampler_bytes == 0`,
  /// `sampled_count == 0`, `has_kind == false`), leaving `Levels` unsampled so a later `slow_wan`
  /// client on the exact same `Levels` still aggregates 32 KiB, runs all `LEVELS` trials, and
  /// picks a compressed level `> 0`, while re-querying `fast_loopback` still returns `Some(0)`.
  #[test]
  fn fast_loopback_skips_level_sampling_and_later_slow_wan_still_samples_all_levels() {
    let fast_loopback = Exchange {
      ns: 1,
      bytes: 10,
      rates: TEST_RATES,
    };
    let slow_wan = Exchange {
      ns: 1_000,
      bytes: 1,
      rates: TEST_RATES,
    };
    let source = sample_source_bytes();
    assert!(source.len() > DEFLATE_WINDOW_BYTES);

    let mut window = Window::default();
    let mut levels = Levels::default();
    let mut encoder = Encoder::new(true);
    let mut learning = Learning {
      window: &mut window,
      levels: &mut levels,
      depth: 0,
      exchange: fast_loopback,
    };
    let (chosen_fast, fast_steps) =
      run_cooperative_sample(&mut encoder, Kind::Blob, &source, &mut learning);
    assert_eq!(
      (
        chosen_fast,
        fast_steps,
        encoder.sampler_bytes(),
        learning.levels.sampled_count(Kind::Blob),
        learning.levels.has_kind(Kind::Blob),
      ),
      (0, 0, 0, 0, false),
      "fast_loopback must return level 0 with zero sampling"
    );
    let step_samples =
      step_blob_and_count_sample_steps(&mut encoder, &mut learning, source.clone());
    assert_eq!(
      (
        step_samples,
        encoder.sampler_bytes(),
        learning.levels.sampled_count(Kind::Blob),
        learning.levels.has_kind(Kind::Blob),
      ),
      (0, 0, 0, false),
      "Encoder::step on fast_loopback must never enter PutStage::Sample"
    );

    learning.exchange = slow_wan;
    let (chosen_wan, wan_steps) =
      run_cooperative_sample(&mut encoder, Kind::Blob, &source, &mut learning);
    assert_eq!(
      (
        wan_steps,
        encoder.sampler_bytes(),
        learning.levels.sampled_count(Kind::Blob),
        learning.levels.has_kind(Kind::Blob),
      ),
      (LEVELS, 0, LEVELS, true),
      "later slow_wan on the same Levels must sample all {LEVELS} levels"
    );
    assert!(
      chosen_wan > 0,
      "slow_wan on compressible source must select compressed level > 0 (got {chosen_wan})"
    );
    assert_eq!(
      learning.levels.level(Kind::Blob, fast_loopback),
      Some(0),
      "fast_loopback still selects level 0 after slow_wan populates Levels"
    );
  }

  /// W12-D R5 P4 #1: `deflate_object_into` must reserve `want = piece.len() + 1` after
  /// `out.clear()` when pre-existing `out.capacity()` is smaller than `want` (including when
  /// `want - capacity <= capacity`, where subtracting `capacity` made `Vec::reserve` a no-op),
  /// and emit valid zlib streams that inflate back to the exact input bytes.
  #[test]
  fn deflate_object_into_grows_preexisting_smaller_capacity_to_want() {
    use std::io::Read as _;

    let inflate = |bytes: &[u8]| {
      let mut out = Vec::new();
      flate2::read::ZlibDecoder::new(bytes)
        .read_to_end(&mut out)
        .expect("inflate");
      out
    };
    let mut deflater = super::super::deflaters::deflater(6);
    let compress = deflater.state().expect("deflater");
    let mut out = Vec::with_capacity(64);
    assert_eq!(out.capacity(), 64);

    let first = vec![b'a'; 100];
    let want_first = first.len().saturating_add(1);
    let len_first = deflate_object_into(compress, &first, &mut out).expect("deflate first");
    assert_eq!(len_first, out.len());
    assert!(
      out.capacity() >= want_first,
      "out.capacity() {} must be >= want {want_first}",
      out.capacity()
    );
    assert_eq!(inflate(&out), first);

    compress.reset();
    let prior_cap = out.capacity();
    let second_len = prior_cap.saturating_add(prior_cap / 2).max(180);
    let second = vec![b'b'; second_len];
    let want_second = second.len().saturating_add(1);
    let len_second = deflate_object_into(compress, &second, &mut out).expect("deflate second");
    assert_eq!(len_second, out.len());
    assert!(
      out.capacity() >= want_second,
      "out.capacity() {} must grow to >= want {want_second} from prior_cap {prior_cap}",
      out.capacity()
    );
    assert_eq!(inflate(&out), second);
  }
}
