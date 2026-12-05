//! A gzip request body inflated incrementally as it arrives (RFC 9110 §8.4.1.3; RFC 1952), through flate2's own
//! streaming write decoder ([`flate2::write::MultiGzDecoder`]) over the workspace's one deflate engine, zlib-rs, which
//! main chose by measurement (A-607); nothing here names a backend.
//!
//! **Bounded slices and a bomb that stops at the room (A-948).** Every incremental step ([`Gunzip::inflate_step`])
//! inflates at most [`STEP_BYTES`] (`32 KiB`, RFC 1951 §3.2.5's deflate sliding window) through a bounded [`StepSink`]
//! and charges every byte made to the request's [`Admission`]. Callers driving a connection loop ([`Gunzip::push`],
//! [`Gunzip::mark_eof`], [`Gunzip::needs_input`], [`Gunzip::inflate_step`]) therefore hand each `<= 32 KiB` slice
//! straight to live shard admission before inflating the next, keeping both per-turn work and uncharged heap strictly
//! within one inflate window regardless of compression ratio, while draining all output already decodable from queued
//! compressed bytes before requesting more input. When a slice fills `STEP_BYTES`, `StepSink` pauses flate2 with
//! `WouldBlock` so remaining output stays untouched in flate2's fixed 32 KiB output buffer; outside a step, `StepSink`
//! is disarmed (`room == 0`) so dropping `Gunzip` mid-bomb aborts `zio::Writer::drop` in O(1) with zero allocation.
//! flate2 itself holds a fixed working set apart from the input's size: the inflate window, its 32 KiB output buffer,
//! and a header's optional fields (`FEXTRA` within its 16-bit length, RFC 1952 §2.3.1, and `FNAME`/`FCOMMENT` within
//! flate2's 65535-byte `MAX_HEADER_BUF` cap); the connections served at once bound those.
//!
//! **Every member, and nothing else.** A gzip body is "a series of members" (RFC 1952 §2.2), each inflated in turn, its
//! CRC-32 and length checked against what it made. Bytes after a member that do not start another, a member cut short,
//! and an empty body are refused. git's own reader stops at the first member (`http-backend.c`, `inflate_request`); git's
//! client writes one (`remote-curl.c`, `post_rpc`), so the two readings agree on everything git sends.

use std::io::{ErrorKind, Write as _};

use flate2::write::MultiGzDecoder;

use crate::reply::Status;
use crate::{Admission, PastAdmission, to_u64};

/// Format: RFC 1951 §3.2.5 deflate sliding-window size (32 KiB), bounding each incremental inflate step.
pub const STEP_BYTES: usize = 32 << 10;

/// Why a gzip body is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GzipRefused {
  /// Not gzip: a foreign magic, a malformed header or deflate stream, a CRC-32 or length that disagrees with the data,
  /// bytes after a member that start no member, or a body that ended inside a member (or before one).
  Malformed,
  /// More inflated bytes than the request's room: refused having made no more than the room.
  TooLarge(PastAdmission),
  /// Fed after its end or after a refusal.
  Ended,
}

impl GzipRefused {
  /// The status the refusal is answered with: `413 Content Too Large` past the room, `400 Bad Request` otherwise.
  pub fn status(self) -> Status {
    match self {
      GzipRefused::TooLarge(_) => Status::CONTENT_TOO_LARGE,
      GzipRefused::Malformed | GzipRefused::Ended => Status::BAD_REQUEST,
    }
  }
}

/// Outcome of one bounded [`Gunzip::inflate_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GunzipStep {
  /// Produced `1..=STEP_BYTES` inflated bytes in [`Gunzip::take`]; call [`Gunzip::inflate_step`]
  /// again to drain any remaining buffered output before asking for more compressed input.
  Data,
  /// Drained all output available from queued compressed bytes; caller must push more compressed
  /// bytes or call [`Gunzip::mark_eof`].
  NeedInput,
  /// Reached EOF cleanly with every member's CRC-32 and ISIZE trailer verified.
  Done,
}

/// Explicit lifecycle state of [`Gunzip`] so invalid combinations (such as requesting input after
/// EOF or writing after refusal) are unrepresentable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
  /// Waiting for more compressed bytes ([`Gunzip::push`]) or [`Gunzip::mark_eof`]; decoder flushed.
  NeedInput,
  /// Has queued compressed bytes or unflushed output before EOF.
  Active { flushed: bool },
  /// Caller signalled EOF via [`Gunzip::mark_eof`]; draining remaining bytes and verifying trailers.
  Closing,
  /// Final member trailers verified after yielding a final `Data` slice; next step yields `Done`.
  Finished,
  /// Terminal state after `Done` or a refusal.
  Ended,
}

/// Outcome of one bounded decode loop before settling admission and disarming [`StepSink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriveOutcome {
  /// Produced bytes or paused at [`STEP_BYTES`]; caller checks `made` to yield `Data` or `NeedInput`.
  Paused,
  /// Completed `try_finish()` with all trailers verified.
  Finished,
  /// Hit an I/O or format error (`StepSink::refused` distinguishes `TooLarge` from `Malformed`).
  Failed,
}

/// Action returned by one `write` or `flush` call inside [`Gunzip::drive_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepAction {
  /// Made progress; keep advancing within this step's [`STEP_BYTES`] budget.
  Continue,
  /// Hit [`ErrorKind::WouldBlock`] at the [`STEP_BYTES`] slice boundary.
  Pause,
  /// Hit a fatal refusal or malformed gzip stream.
  Fail,
}

/// Queued compressed input awaiting incremental writes into [`MultiGzDecoder`].
#[derive(Debug, Default)]
struct CompressedBuf {
  /// Queued compressed bytes, unread from `pos..`.
  bytes: Vec<u8>,
  /// Cursor of the next unread compressed byte.
  pos: usize,
}

impl CompressedBuf {
  /// Remaining unread compressed bytes.
  fn unread(&self) -> &[u8] {
    self.bytes.get(self.pos..).unwrap_or_default()
  }

  /// Appends `compressed` after compacting consumed prefix bytes so steady-state memory stays
  /// bounded by one unread input chunk.
  fn push(&mut self, compressed: &[u8]) -> Result<(), ()> {
    if self.pos > 0 {
      if self.pos >= self.bytes.len() {
        self.bytes.clear();
      } else {
        self.bytes.drain(..self.pos);
      }
      self.pos = 0;
    }
    self.bytes.try_reserve(compressed.len()).map_err(|_| ())?;
    self.bytes.extend_from_slice(compressed);
    Ok(())
  }

  /// Advances past `amt` consumed compressed bytes and reclaims buffer capacity when drained.
  fn consume(&mut self, amt: usize) {
    self.pos = self.pos.saturating_add(amt).min(self.bytes.len());
    self.clear_consumed();
  }

  /// Reclaims consumed prefix once the buffer drains, dropping capacity above [`STEP_BYTES`].
  fn clear_consumed(&mut self) {
    if self.pos >= self.bytes.len() {
      if self.bytes.capacity() > STEP_BYTES {
        self.bytes = Vec::new();
      } else {
        self.bytes.clear();
      }
      self.pos = 0;
    }
  }

  /// Releases all queued bytes and heap capacity on stream end or refusal.
  fn release(&mut self) {
    self.bytes = Vec::new();
    self.pos = 0;
  }
}

/// Bounded sink receiving inflated bytes from [`MultiGzDecoder`] one [`STEP_BYTES`] slice at a time.
///
/// Outside [`Gunzip::inflate_step`], `room`, `step_room`, and `made` stay `0`, so dropping
/// [`Gunzip`] mid-stream causes flate2's `zio::Writer::drop` (`finish()`) to fail on the first
/// write in O(1) with zero expansion or allocation.
#[derive(Debug, Default)]
struct StepSink {
  /// Inflated bytes made and not yet taken.
  bytes: Vec<u8>,
  /// Remaining admission room for the step under way (`0` outside a step).
  room: u64,
  /// Remaining slice budget for the step under way (`0..=STEP_BYTES`, `0` outside a step).
  step_room: usize,
  /// Maximum vector capacity `bytes` may reserve during the step under way.
  limit: usize,
  /// Bytes written into `bytes` during the step under way.
  made: u64,
  /// Refusal recorded when a write would exceed `room` or fail allocation.
  refused: Option<PastAdmission>,
  /// Set when `step_room` reached `0` with more bytes waiting in flate2's output buffer.
  step_paused: bool,
}

impl StepSink {
  /// Arms the sink for one bounded inflate step within `left` admission bytes.
  fn begin_step(&mut self, left: u64) {
    let left_usize = usize::try_from(left).unwrap_or(usize::MAX);
    let cap_budget = if self.bytes.is_empty() {
      left_usize.min(STEP_BYTES)
    } else {
      left_usize
    };
    self.room = left;
    self.step_room = STEP_BYTES;
    self.limit = self.bytes.len().saturating_add(cap_budget);
    self.made = 0;
    self.refused = None;
    self.step_paused = false;
  }

  /// Disarms the sink after a step so `Drop` never expands or allocates, returning
  /// `(made, refused)` produced during the step.
  fn end_step(&mut self) -> (u64, Option<PastAdmission>) {
    let made = self.made;
    let refused = self.refused.take();
    self.room = 0;
    self.step_room = 0;
    self.limit = 0;
    self.made = 0;
    self.step_paused = false;
    (made, refused)
  }

  /// Whether the sink can still accept more bytes in the current step.
  fn has_step_room(&self) -> bool {
    !self.step_paused && self.step_room > 0
  }

  /// Drops unused capacity when `bytes` is empty.
  fn clear_empty(&mut self) {
    if self.bytes.is_empty() {
      self.bytes = Vec::new();
    }
  }
}

impl std::io::Write for StepSink {
  fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
    if data.is_empty() {
      return Ok(0);
    }
    if self.made >= self.room {
      self.refused = Some(PastAdmission {
        asked: self.made.saturating_add(to_u64(data.len())),
        left: self.room,
      });
      return Err(std::io::Error::from(ErrorKind::Other));
    }
    if self.step_room == 0 {
      self.step_paused = true;
      return Err(std::io::Error::from(ErrorKind::WouldBlock));
    }
    let take = data.len().min(self.step_room);
    let asked = self.made.saturating_add(to_u64(take));
    if asked > self.room {
      self.refused = Some(PastAdmission {
        asked,
        left: self.room,
      });
      return Err(std::io::Error::from(ErrorKind::Other));
    }
    if reserve_within(&mut self.bytes, take, self.limit).is_err() {
      self.refused = Some(PastAdmission {
        asked: to_u64(take),
        left: 0,
      });
      return Err(std::io::Error::from(ErrorKind::Other));
    }
    let slice = data.get(..take).unwrap_or_default();
    self.bytes.extend_from_slice(slice);
    self.made = asked;
    self.step_room = self.step_room.saturating_sub(take);
    Ok(take)
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

/// Grows `bytes` for `more` bytes by doubling, as a vector grows, but never past `limit`, so the
/// buffer holds no more than its admission room.
fn reserve_within(bytes: &mut Vec<u8>, more: usize, limit: usize) -> Result<(), ()> {
  let needed = bytes.len().checked_add(more).ok_or(())?;
  if needed <= bytes.capacity() {
    return Ok(());
  }
  let doubled = bytes.capacity().saturating_mul(2).max(needed);
  let target = doubled.min(limit.max(needed));
  bytes
    .try_reserve_exact(target.saturating_sub(bytes.len()))
    .map_err(|_| ())
}

/// A gzip body inflated incrementally as it arrives.
#[derive(Debug)]
pub struct Gunzip {
  /// flate2's multi-member write decoder writing into the bounded [`StepSink`].
  decoder: MultiGzDecoder<StepSink>,
  /// Queued compressed input bytes waiting to be written into `decoder`.
  input: CompressedBuf,
  /// Current lifecycle phase.
  phase: Phase,
}

impl Default for Gunzip {
  fn default() -> Self {
    Self {
      decoder: MultiGzDecoder::new(StepSink::default()),
      input: CompressedBuf::default(),
      phase: Phase::NeedInput,
    }
  }
}

impl Gunzip {
  /// An inflater of a new body.
  pub fn new() -> Self {
    Self::default()
  }

  /// Queues `compressed` bytes for incremental inflation via [`Self::inflate_step`]. Refused with
  /// [`GzipRefused::Ended`] once the stream has finished, reached EOF, or been refused.
  pub fn push(&mut self, compressed: &[u8]) -> Result<(), GzipRefused> {
    if matches!(self.phase, Phase::Closing | Phase::Finished | Phase::Ended) {
      return Err(GzipRefused::Ended);
    }
    if compressed.is_empty() {
      return Ok(());
    }
    if self.input.push(compressed).is_err() {
      self.finish_ended();
      return Err(GzipRefused::TooLarge(PastAdmission {
        asked: to_u64(compressed.len()),
        left: 0,
      }));
    }
    self.phase = Phase::Active { flushed: false };
    Ok(())
  }

  /// Signals that the compressed body has ended; subsequent [`Self::inflate_step`] calls drain any
  /// remaining inflated output and verify the final member's CRC-32 and ISIZE trailer.
  pub fn mark_eof(&mut self) {
    if matches!(self.phase, Phase::NeedInput | Phase::Active { .. }) {
      self.phase = Phase::Closing;
    }
  }

  /// Whether the decoder currently needs more compressed bytes ([`Self::push`]) or
  /// [`Self::mark_eof`] before [`Self::inflate_step`] can make further progress.
  pub fn needs_input(&self) -> bool {
    matches!(self.phase, Phase::NeedInput)
  }

  /// Inflates at most [`STEP_BYTES`] (`32 KiB`) from queued compressed bytes, charging every byte
  /// produced to `admission` and appending it to [`Self::take`]. When `admission.left() == 0`,
  /// exact-fit members still verify their CRC-32 and ISIZE trailers cleanly while a single byte
  /// past the room refuses [`GzipRefused::TooLarge`] without storing the overflow byte.
  pub fn inflate_step(&mut self, admission: &mut Admission) -> Result<GunzipStep, GzipRefused> {
    match self.phase {
      Phase::Ended => return Err(GzipRefused::Ended),
      Phase::NeedInput => return Ok(GunzipStep::NeedInput),
      Phase::Finished => {
        self.finish_ended();
        return Ok(GunzipStep::Done);
      }
      Phase::Active { .. } | Phase::Closing => {}
    }
    self.decoder.get_mut().begin_step(admission.left());
    let outcome = self.drive_step();
    let (made, refused) = self.decoder.get_mut().end_step();
    self.settle_step(outcome, made, refused, admission)
  }

  /// Inflates `compressed`, the body's next bytes, adding what it makes to the bytes not yet taken;
  /// every byte made is charged to `admission`, and a feed that would make more than its room is
  /// refused.
  pub fn feed(&mut self, compressed: &[u8], admission: &mut Admission) -> Result<(), GzipRefused> {
    self.push(compressed)?;
    if self.needs_input() {
      return Ok(());
    }
    loop {
      match self.inflate_step(admission)? {
        GunzipStep::Data => {}
        GunzipStep::NeedInput | GunzipStep::Done => return Ok(()),
      }
    }
  }

  /// Ends the body: whatever is left is inflated and charged, and the last member's CRC-32 and
  /// length are checked. A body that ended inside a member is refused here.
  pub fn finish(&mut self, admission: &mut Admission) -> Result<(), GzipRefused> {
    if matches!(self.phase, Phase::Ended) {
      return Err(GzipRefused::Ended);
    }
    self.mark_eof();
    loop {
      match self.inflate_step(admission)? {
        GunzipStep::Data => {}
        GunzipStep::Done => return Ok(()),
        GunzipStep::NeedInput => {
          self.finish_ended();
          return Err(GzipRefused::Malformed);
        }
      }
    }
  }

  /// The inflated bytes made so far and not yet taken.
  pub fn take(&mut self) -> Vec<u8> {
    core::mem::take(&mut self.decoder.get_mut().bytes)
  }

  /// Advances `self.decoder` until one [`STEP_BYTES`] slice is full, input is drained and flushed,
  /// EOF finishes, or an error occurs.
  fn drive_step(&mut self) -> DriveOutcome {
    while self.decoder.get_ref().has_step_room() {
      if !self.input.unread().is_empty() {
        match self.step_write() {
          StepAction::Continue => {}
          StepAction::Pause => return DriveOutcome::Paused,
          StepAction::Fail => return DriveOutcome::Failed,
        }
        continue;
      }
      match self.phase {
        Phase::Closing => return self.step_finish(),
        Phase::Active { flushed: false } => match self.step_flush() {
          StepAction::Continue => self.phase = Phase::Active { flushed: true },
          StepAction::Pause => return DriveOutcome::Paused,
          StepAction::Fail => return DriveOutcome::Failed,
        },
        Phase::Active { flushed: true } | Phase::NeedInput | Phase::Finished | Phase::Ended => {
          return DriveOutcome::Paused;
        }
      }
    }
    DriveOutcome::Paused
  }

  /// Writes queued compressed bytes into `self.decoder` and consumes what flate2 accepted.
  fn step_write(&mut self) -> StepAction {
    match self.decoder.write(self.input.unread()) {
      Ok(0) => StepAction::Fail,
      Ok(consumed) => {
        self.input.consume(consumed);
        StepAction::Continue
      }
      Err(err) if err.kind() == ErrorKind::WouldBlock => StepAction::Pause,
      Err(_) => StepAction::Fail,
    }
  }

  /// Flushes buffered deflate output before EOF once the current member header is complete.
  fn step_flush(&mut self) -> StepAction {
    if self.decoder.header().is_none() {
      return StepAction::Continue;
    }
    match self.decoder.flush() {
      Ok(()) => StepAction::Continue,
      Err(err) if err.kind() == ErrorKind::WouldBlock => StepAction::Pause,
      Err(_) => StepAction::Fail,
    }
  }

  /// Finishes the gzip stream at EOF and verifies the final member's CRC-32 and ISIZE trailer.
  fn step_finish(&mut self) -> DriveOutcome {
    match self.decoder.try_finish() {
      Ok(()) => DriveOutcome::Finished,
      Err(err) if err.kind() == ErrorKind::WouldBlock => DriveOutcome::Paused,
      Err(_) => DriveOutcome::Failed,
    }
  }

  /// Charges `made` bytes to `admission` and turns `(outcome, made, refused)` into the caller's
  /// [`GunzipStep`] or terminal [`GzipRefused`].
  fn settle_step(
    &mut self,
    outcome: DriveOutcome,
    made: u64,
    refused: Option<PastAdmission>,
    admission: &mut Admission,
  ) -> Result<GunzipStep, GzipRefused> {
    let charged = admission.charge(made);
    if let Some(past) = refused.or_else(|| charged.err()) {
      self.finish_ended();
      return Err(GzipRefused::TooLarge(past));
    }
    match outcome {
      DriveOutcome::Failed => {
        self.finish_ended();
        Err(GzipRefused::Malformed)
      }
      DriveOutcome::Finished => {
        if made > 0 {
          self.phase = Phase::Finished;
          Ok(GunzipStep::Data)
        } else {
          self.finish_ended();
          Ok(GunzipStep::Done)
        }
      }
      DriveOutcome::Paused if made > 0 => Ok(GunzipStep::Data),
      DriveOutcome::Paused if matches!(self.phase, Phase::Closing) => {
        self.finish_ended();
        Err(GzipRefused::Malformed)
      }
      DriveOutcome::Paused => {
        self.phase = Phase::NeedInput;
        Ok(GunzipStep::NeedInput)
      }
    }
  }

  /// Moves the inflater into [`Phase::Ended`], releasing queued compressed input and any empty
  /// output buffer capacity.
  fn finish_ended(&mut self) {
    self.phase = Phase::Ended;
    self.input.release();
    self.decoder.get_mut().clear_empty();
  }
}

#[cfg(test)]
#[path = "tests/gzip.rs"]
mod tests;
