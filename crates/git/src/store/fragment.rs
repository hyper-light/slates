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
use super::learn::{Exchange, LEVELS, Levels, Window};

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

/// Aggregates representative bytes per object [`Kind`] up to [`DEFLATE_WINDOW_BYTES`] (32 KiB)
/// before sampling zlib levels `0..LEVELS` into [`Levels`], preventing one tiny or incompressible
/// initial object from locking in a distorted compression level for the repository.
#[derive(Default)]
pub(crate) struct LevelSampler {
  buffers: BTreeMap<Kind, Vec<u8>>,
}

impl LevelSampler {
  /// Appends up to the remaining capacity toward [`DEFLATE_WINDOW_BYTES`] from `sample` for
  /// `kind`; returns `true` once the accumulated sample has reached [`DEFLATE_WINDOW_BYTES`].
  pub(crate) fn feed(&mut self, kind: Kind, sample: &[u8]) -> bool {
    let buf = self.buffers.entry(kind).or_default();
    let room = DEFLATE_WINDOW_BYTES.saturating_sub(buf.len());
    if room > 0 && !sample.is_empty() {
      let take = sample.len().min(room);
      if let Some(prefix) = sample.get(..take) {
        buf.extend_from_slice(prefix);
      }
    }
    buf.len() >= DEFLATE_WINDOW_BYTES
  }

  /// Borrows the accumulated sample bytes for `kind`, if any.
  fn bytes(&self, kind: Kind) -> Option<&[u8]> {
    self.buffers.get(&kind).map(Vec::as_slice)
  }

  /// Removes and returns the accumulated sample buffer for `kind`.
  fn take(&mut self, kind: Kind) -> Vec<u8> {
    self.buffers.remove(&kind).unwrap_or_default()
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

/// Format: thousandths, matching [`crate::store::learn::Rates::deflate_saved_per_mille`].
const PER_MILLE: u64 = 1000;

/// Provisional zlib level derived purely from the machine's measured reference corpus (`Rates`) at
/// the live `exchange` while [`LevelSampler`] aggregates representative bytes up to
/// [`DEFLATE_WINDOW_BYTES`] (zero hardcoded level literals, R3).
fn provisional_level(exchange: Exchange) -> u32 {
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
    let ns = ns_per_kib.saturating_mul(PER_MILLE);
    let worth = i128::from(saved).saturating_mul(i128::from(exchange.ns));
    let cost = i128::from(ns).saturating_mul(i128::from(exchange.bytes));
    let net = worth.saturating_sub(cost);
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

  /// Selects the zlib level for `kind` using this encoder's [`LevelSampler`] to aggregate up to
  /// [`DEFLATE_WINDOW_BYTES`] before committing `Levels`.
  pub(crate) fn level_for(
    &mut self,
    kind: Kind,
    sample: &[u8],
    learning: &mut Learning<'_>,
  ) -> Result<u32, FragmentRefused> {
    level(kind, sample, &mut self.sampler, learning)
  }

  /// Encodes `object` as the entry beginning `at` bytes into its pack: the entry's bytes, and its
  /// record, whose offset and offset base are the pack's. [`Encoder::begin`]'s steps, driven to
  /// their end in one call, `window` bytes a step.
  pub(crate) fn put(
    &mut self,
    object: ToEncode,
    at: u64,
    learning: &mut Learning<'_>,
  ) -> Result<(Vec<u8>, Placed), FragmentRefused> {
    let window = object.bytes.len().max(1);
    let mut putting = self.begin(object, at, learning);
    let mut entry = Vec::new();
    loop {
      match self.step(&mut putting, learning, window)? {
        Put::More(bytes) => entry.extend_from_slice(&bytes),
        Put::Done(bytes, placed) => {
          entry.extend_from_slice(&bytes);
          return Ok((entry, placed));
        }
      }
    }
  }

  /// Begins encoding `object` as the entry beginning `at` bytes into its pack (A-718: an object a
  /// window's work a step, [`Encoder::step`]): its candidate bases chosen now, as [`Encoder::put`]
  /// tries them, the named base first, then the window's earlier entries of its kind, the nearest
  /// first, whose chains have room.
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

  /// One step of `putting`, at most `window` bytes of work (A-718): a step of one candidate's delta
  /// search, one level sampled on the data's first window, or a window of the data deflated; the
  /// entry's bytes made so far, and once done its record. The object is then kept as a candidate.
  pub(crate) fn step(
    &mut self,
    putting: &mut Putting,
    learning: &mut Learning<'_>,
    window: usize,
  ) -> Result<Put, FragmentRefused> {
    let window = window.max(1);
    match putting.stage {
      PutStage::Trials => {
        self.trial_step(putting, learning, window)?;
        Ok(Put::More(Vec::new()))
      }
      PutStage::Sample { level } => {
        let kind = putting.object.kind;
        let sample = self.sampler.bytes(kind).unwrap_or_else(|| {
          let data = putting.data();
          let cap = window.min(DEFLATE_WINDOW_BYTES).min(data.len());
          data.get(..cap).unwrap_or_default()
        });
        sample_level(kind, sample, level, learning)?;
        let next = level.saturating_add(1);
        putting.stage = if next < LEVELS {
          PutStage::Sample { level: next }
        } else {
          self.sampler.clear_kind(kind);
          let chosen = learning.levels.level(kind, learning.exchange).unwrap_or(0);
          putting.deflating(chosen)?
        };
        Ok(Put::More(Vec::new()))
      }
      PutStage::Deflate { .. } => self.deflate_step(putting, learning, window),
    }
  }

  /// A step of the trials: a step of the current candidate's search, or, with none left, the level
  /// chosen: the one its kind's levels learned, or, once [`LevelSampler`] has aggregated
  /// [`DEFLATE_WINDOW_BYTES`] of representative bytes for that kind, sampled into `Levels`; before
  /// the window fills, uses [`provisional_level`] so one tiny or incompressible object cannot lock
  /// in a biased level.
  fn trial_step(
    &mut self,
    putting: &mut Putting,
    learning: &mut Learning<'_>,
    window: usize,
  ) -> Result<(), FragmentRefused> {
    let Some(candidate) = putting.tries.get(putting.trying).copied() else {
      let kind = putting.object.kind;
      if let Some(level) = learning.levels.level(kind, learning.exchange) {
        self.sampler.clear_kind(kind);
        putting.stage = putting.deflating(level)?;
        return Ok(());
      }
      putting.stage = if self.sampler.feed(kind, putting.data()) {
        PutStage::Sample { level: 0 }
      } else {
        putting.deflating(provisional_level(learning.exchange))?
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
          .step_bounded(base, &putting.object.bytes, window, putting.best);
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
            window,
            putting.best,
          );
          (recent.bytes.len(), step)
        }
        None => {
          let step = putting
            .search
            .step_bounded(&[], &putting.object.bytes, window, putting.best);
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

/// The level to deflate an object of `kind` at whose first bytes are `sample` (A-639: a stream
/// deflating an object a window at a time): the learned one; with none learned yet, aggregates
/// representative bytes into `sampler` up to one RFC 1951 deflate window
/// ([`DEFLATE_WINDOW_BYTES`], 32 KiB) before sampling all `0..LEVELS` into `learning.levels`,
/// returning [`provisional_level`] until the representative window fills so one tiny or
/// incompressible blob cannot bias the repository's level choice.
pub(crate) fn level(
  kind: Kind,
  sample: &[u8],
  sampler: &mut LevelSampler,
  learning: &mut Learning<'_>,
) -> Result<u32, FragmentRefused> {
  if let Some(level) = learning.levels.level(kind, learning.exchange) {
    sampler.clear_kind(kind);
    return Ok(level);
  }
  if !sampler.feed(kind, sample) {
    return Ok(provisional_level(learning.exchange));
  }
  let aggregated = sampler.take(kind);
  for trial in 0..LEVELS {
    sample_level(kind, &aggregated, trial, learning)?;
  }
  Ok(learning.levels.level(kind, learning.exchange).unwrap_or(0))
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
  let mut pieces = data.chunks(DEFLATE_PIECE).peekable();
  if pieces.peek().is_none() {
    deflate_piece(compress, &[], last, &mut out)?;
  }
  while let Some(piece) = pieces.next() {
    deflate_piece(compress, piece, last && pieces.peek().is_none(), &mut out)?;
  }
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
    let mut sampler = LevelSampler::default();
    let random_blob = pseudo_random_bytes(300);
    let source = sample_source_bytes();
    assert!(source.len() > DEFLATE_WINDOW_BYTES);

    let mut learning = Learning {
      window: &mut window,
      levels: &mut levels,
      depth: 0,
      exchange: slow_wan,
    };
    let l1 = level(Kind::Blob, b"v1.0\n", &mut sampler, &mut learning).expect("tiny blob");
    assert!(!learning.levels.has_kind(Kind::Blob));
    assert!(l1 > 0, "slow WAN provisional level compresses: {l1}");

    let l2 = level(Kind::Blob, &random_blob, &mut sampler, &mut learning).expect("random blob");
    assert!(!learning.levels.has_kind(Kind::Blob));
    assert!(l2 > 0, "slow WAN provisional level compresses: {l2}");

    let l3 = level(Kind::Blob, &source, &mut sampler, &mut learning).expect("source blob");
    assert!(learning.levels.has_kind(Kind::Blob));
    assert!(l3 > 0, "slow WAN learned level must compress source: {l3}");
    assert_eq!(learning.levels.level(Kind::Blob, fast_loopback), Some(0));
  }
}
