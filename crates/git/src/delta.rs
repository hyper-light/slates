//! git's delta (A-582 part 3; §4.17.2 "Pieces (git)", piece 2, "delta instructions with an applier"): the
//! instructions that rebuild an object from a base, as a pack's OFS_DELTA and REF_DELTA entries carry them once
//! inflated.
//!
//! **Sources** (read 2026-11-19, git v2.50.1). The document \[B\], `Documentation/gitformat-pack.adoc`:
//! - "Deltified representation" (lines 95-126): the base's size and the target's in the size encoding (83-93), then
//!   instructions, each appending to the target;
//! - "Instruction to copy from base object" (128-156): a first byte with its top bit set, whose low seven bits say
//!   which of four little-endian offset bytes and three size bytes follow; "size zero is automatically converted to
//!   0x10000";
//! - "Instruction to add new data" (158-167): a first byte of 1 to 127 and that many bytes, "The size must be
//!   non-zero";
//! - "Reserved instruction" (169-175): the byte zero.
//!
//! The code \[C\]: `patch-delta.c`'s `patch_delta` (15-94), which every client runs to apply a delta, with `delta.h`'s
//! `DELTA_SIZE_MIN` (83) and `get_delta_hdr_size` (89-102), followed where the document leaves room; and
//! `diff-delta.c`'s `create_delta` (320-510), whose bytes the writers here match.
//!
//! [`sizes`] reads the two sizes; [`Instructions`] walks what follows; [`apply`] rebuilds a target into memory charged
//! to the caller's [`Admission`], and [`apply_to`] into any [`Out`]; [`write_sizes`], [`write_copy`] and
//! [`write_insert`] encode, as a pack writer will.
//!
//! **Hostile input (§4.9).** Every refusal of git's is one here, by kind, naming where in the delta it stopped:
//! - a delta shorter than git's four bytes (`TooShort`);
//! - a size, or an instruction's operands or bytes, past the delta's end (`Truncated`). git's `get_delta_hdr_size`
//!   stops a size at the delta's end even when its last byte says another follows; the document ends a size only at a
//!   byte whose top bit is clear, so this reader refuses one cut short;
//! - a size past 64 bits (`SizeTooLong`). git dies on a group that loses bits ("size_t overflow", `st_left_shift`) but
//!   leaves a group at a shift of 64 or more undefined; here any group there is refused, zero or not;
//! - the reserved byte zero (`Reserved`, git's "unexpected delta opcode 0");
//! - a source of another length than the delta names (`SourceSize`);
//! - a copy past the source's end (`CopyOutsideSource`);
//! - an instruction making bytes past the target's size (`PastTarget`), or instructions ending short of it
//!   (`ShortOfTarget`): both git's "delta replay has gone wild".
//!
//! The first rule broken in the delta's order is the refusal, and a copy past both the source's end and the target's is
//! `CopyOutsideSource`.
//!
//! **Bounds, none of them a literal.** [`apply_to`] walks the delta twice: once to check every instruction against the
//! source and the target's declared size, making nothing, and once to emit into `out`. [`apply`] and [`apply_into`]
//! replay in a single checked pass when `sizes.target` fits within `min(admission.left(), source.len() + delta.len())`
//! (or within the caller buffer's existing capacity and `admission.left()`), charging `admission` only after every
//! instruction validates and reaches the declared size exactly; if single-pass replay fails after growing `target`, the
//! newly grown buffer is dropped immediately so no uncharged heap capacity is retained. Amplifying deltas past
//! `source.len() + delta.len()` (without existing capacity), targets past `admission.left()`, or failed
//! pre-reservations fall back to the two-pass check-then-charge-then-allocate path, preserving exact refusal precedence
//! without unverified amplification allocations; and an allocation the system refuses is refused by kind
//! (`AllocationRefused`), never a panic. The format bounds each instruction: an insert's 127 bytes, a copy's 24-bit
//! size within the source.

use crate::out::Out;
use crate::{Admission, PastAdmission, to_u64};

/// Format: the shortest delta git applies, `DELTA_SIZE_MIN` (`delta.h` 83).
pub const MIN_LEN: usize = 4;

/// Format: the most one insert carries, its first byte's seven bits (`gitformat-pack.adoc` 158-167).
pub const INSERT_MAX: usize = 0x7f;

/// Format: the bit of a size's byte that says another follows, and of an instruction's first byte that makes it a copy
/// (`gitformat-pack.adoc` 83-93 and 128-156).
const HIGH: u8 = 0x80;

/// Format: a size byte's seven bits.
const LOW: u8 = 0x7f;

/// Format: the bits one size byte carries.
const GROUP_BITS: u32 = 7;

/// Format: copy instruction bit saying offset byte 0 (bits 0..8) follows (`gitformat-pack.adoc`).
const COPY_OFF_0: u8 = 0x01;
/// Format: copy instruction bit saying offset byte 1 (bits 8..16) follows.
const COPY_OFF_1: u8 = 0x02;
/// Format: copy instruction bit saying offset byte 2 (bits 16..24) follows.
const COPY_OFF_2: u8 = 0x04;
/// Format: copy instruction bit saying offset byte 3 (bits 24..32) follows.
const COPY_OFF_3: u8 = 0x08;
/// Format: copy instruction bit saying length byte 0 (bits 0..8) follows.
const COPY_LEN_0: u8 = 0x10;
/// Format: copy instruction bit saying length byte 1 (bits 8..16) follows.
const COPY_LEN_1: u8 = 0x20;
/// Format: copy instruction bit saying length byte 2 (bits 16..24) follows.
const COPY_LEN_2: u8 = 0x40;
/// Format: bit shift for little-endian operand byte 1.
const SHIFT_BYTE_1: u32 = 8;
/// Format: bit shift for little-endian operand byte 2.
const SHIFT_BYTE_2: u32 = 16;
/// Format: bit shift for little-endian operand byte 3.
const SHIFT_BYTE_3: u32 = 24;

/// Format: a copy's operands, in the order they follow its first byte: the bit that says each is there, which number it
/// is part of, and the bits of that number it carries, little-endian (`gitformat-pack.adoc` 128-156; `patch-delta.c`
/// 49-55).
const COPY_OPERANDS: [(u8, Operand, u32); 7] = [
  (COPY_OFF_0, Operand::Offset, 0),
  (COPY_OFF_1, Operand::Offset, SHIFT_BYTE_1),
  (COPY_OFF_2, Operand::Offset, SHIFT_BYTE_2),
  (COPY_OFF_3, Operand::Offset, SHIFT_BYTE_3),
  (COPY_LEN_0, Operand::Len, 0),
  (COPY_LEN_1, Operand::Len, SHIFT_BYTE_1),
  (COPY_LEN_2, Operand::Len, SHIFT_BYTE_2),
];

/// Format: what a copy whose size bytes are all absent copies: "size zero is automatically converted to 0x10000"
/// (`gitformat-pack.adoc` 154-156).
const ZERO_LEN_COPY: u64 = 0x1_0000;

/// Format: the most a copy's three size bytes say.
const COPY_LEN_MAX: u64 = 0xff_ffff;

/// Format: the most a copy's four offset bytes say.
const COPY_OFFSET_MAX: u64 = 0xffff_ffff;

/// Format: one operand byte's bits.
const BYTE: u64 = 0xff;

/// Which number a copy's operand byte is part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operand {
  /// The offset in the source.
  Offset,
  /// The bytes to copy.
  Len,
}

/// A delta's two sizes: the source it applies to and the target it makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizes {
  /// The source's length.
  pub source: u64,
  /// The target's length.
  pub target: u64,
}

/// One instruction of a delta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instruction<'a> {
  /// Append `len` bytes of the source from `offset`.
  Copy {
    /// Where in the source.
    offset: u64,
    /// How many bytes.
    len: u64,
  },
  /// Append these bytes, carried in the delta itself.
  Insert(&'a [u8]),
}

/// Why bytes are not a delta, or not one for this source. Each refusal of the delta's own bytes names where in the
/// delta it stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
  /// Shorter than the four bytes git applies (`DELTA_SIZE_MIN`, `delta.h` 83).
  TooShort {
    /// The delta's length.
    len: u64,
  },
  /// A size, or an instruction's operands or bytes, past the delta's end.
  Truncated {
    /// Where the size or the instruction begins.
    at: u64,
  },
  /// A size past 64 bits.
  SizeTooLong {
    /// Where the size begins.
    at: u64,
  },
  /// The reserved instruction, the byte zero: an insert of nothing (git's "unexpected delta opcode 0").
  Reserved {
    /// Where it is.
    at: u64,
  },
  /// A source of another length than the delta was made for.
  SourceSize {
    /// The length the delta names.
    declared: u64,
    /// The source's length.
    source: u64,
  },
  /// A copy reaching past the source's end.
  CopyOutsideSource {
    /// Where the copy begins.
    at: u64,
    /// Its offset in the source.
    offset: u64,
    /// Its length.
    len: u64,
    /// The source's length.
    source: u64,
  },
  /// An instruction making bytes past the target's declared size.
  PastTarget {
    /// Where the instruction begins.
    at: u64,
    /// The target's declared size.
    target: u64,
  },
  /// The instructions end before they have made the target's declared size.
  ShortOfTarget {
    /// The bytes they made.
    made: u64,
    /// The target's declared size.
    target: u64,
  },
  /// The target would take more than the admission had left.
  PastAdmission(PastAdmission),
  /// The system refused the target's memory, though the admission held it.
  AllocationRefused {
    /// The target's declared size.
    target: u64,
  },
}

/// A copy that cannot be written: empty, longer than its three size bytes say, or from past what its four offset bytes
/// say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyRefusal {
  /// A copy of no bytes, which the format cannot say: a size whose bytes are all absent means 0x10000.
  Empty,
  /// A copy longer than 0xffffff bytes.
  TooLong {
    /// Its length.
    len: u64,
  },
  /// A copy from past 0xffffffff.
  OffsetTooFar {
    /// Its offset.
    offset: u64,
  },
}

/// The delta's two sizes and where its instructions begin. Refused for a delta shorter than git applies, and for a size
/// past the delta's end or past 64 bits.
pub fn sizes(delta: &[u8]) -> Result<(Sizes, usize), Refusal> {
  if delta.len() < MIN_LEN {
    return Err(Refusal::TooShort {
      len: to_u64(delta.len()),
    });
  }
  let (source, at) = size(delta, 0)?;
  let (target, at) = size(delta, at)?;
  Ok((Sizes { source, target }, at))
}

/// The size encoded at `at` in `delta`, seven bits a byte with later bytes more significant: the number and where the
/// next field begins.
fn size(delta: &[u8], at: usize) -> Result<(u64, usize), Refusal> {
  let mut value = 0u64;
  let mut shift = 0u32;
  let mut next = at;
  loop {
    let byte = *delta
      .get(next)
      .ok_or(Refusal::Truncated { at: to_u64(at) })?;
    next = next.saturating_add(1);
    let group = u64::from(byte & LOW);
    let placed = group
      .checked_shl(shift)
      .filter(|placed| placed.checked_shr(shift) == Some(group))
      .ok_or(Refusal::SizeTooLong { at: to_u64(at) })?;
    value |= placed;
    if byte & HIGH == 0 {
      return Ok((value, next));
    }
    shift = shift.saturating_add(GROUP_BITS);
  }
}

/// The instructions of a delta, each with where it begins. A refused instruction ends the walk.
#[derive(Clone, Debug)]
pub struct Instructions<'a> {
  delta: &'a [u8],
  at: usize,
}

impl<'a> Instructions<'a> {
  /// The instructions of `delta` from `at`, where [`sizes`] said they begin.
  pub fn new(delta: &'a [u8], at: usize) -> Self {
    Self { delta, at }
  }

  /// A copy whose first byte is `first`, at `at`; its operands follow, bounds-checked in one shot.
  #[inline]
  fn copy(&mut self, first: u8, at: u64) -> Result<Instruction<'a>, Refusal> {
    let need = usize::try_from((first & LOW).count_ones()).unwrap_or(0);
    let end = self.at.checked_add(need).ok_or(Refusal::Truncated { at })?;
    let ops = self
      .delta
      .get(self.at..end)
      .ok_or(Refusal::Truncated { at })?;
    self.at = end;
    let mut iter = ops.iter().copied();
    let offset = decode_copy_offset(first, &mut iter);
    let len = decode_copy_len(first, &mut iter);
    Ok(Instruction::Copy { offset, len })
  }

  /// An insert of `count` bytes, at `at`; they follow.
  #[inline]
  fn insert(&mut self, count: u8, at: u64) -> Result<Instruction<'a>, Refusal> {
    let end = self
      .at
      .checked_add(usize::from(count))
      .ok_or(Refusal::Truncated { at })?;
    let bytes = self
      .delta
      .get(self.at..end)
      .ok_or(Refusal::Truncated { at })?;
    self.at = end;
    Ok(Instruction::Insert(bytes))
  }
}

/// Decodes a copy instruction's up-to-4 little-endian offset bytes from pre-checked `iter`.
#[inline(always)]
fn decode_copy_offset(first: u8, iter: &mut core::iter::Copied<core::slice::Iter<'_, u8>>) -> u64 {
  let mut offset = 0_u64;
  if first & COPY_OFF_0 != 0 {
    offset |= u64::from(iter.next().unwrap_or(0));
  }
  if first & COPY_OFF_1 != 0 {
    offset |= u64::from(iter.next().unwrap_or(0)) << SHIFT_BYTE_1;
  }
  if first & COPY_OFF_2 != 0 {
    offset |= u64::from(iter.next().unwrap_or(0)) << SHIFT_BYTE_2;
  }
  if first & COPY_OFF_3 != 0 {
    offset |= u64::from(iter.next().unwrap_or(0)) << SHIFT_BYTE_3;
  }
  offset
}

/// Decodes a copy instruction's up-to-3 little-endian length bytes from pre-checked `iter`,
/// applying git's `0 -> 0x10000` rule.
#[inline(always)]
fn decode_copy_len(first: u8, iter: &mut core::iter::Copied<core::slice::Iter<'_, u8>>) -> u64 {
  let mut len = 0_u64;
  if first & COPY_LEN_0 != 0 {
    len |= u64::from(iter.next().unwrap_or(0));
  }
  if first & COPY_LEN_1 != 0 {
    len |= u64::from(iter.next().unwrap_or(0)) << SHIFT_BYTE_1;
  }
  if first & COPY_LEN_2 != 0 {
    len |= u64::from(iter.next().unwrap_or(0)) << SHIFT_BYTE_2;
  }
  if len == 0 { ZERO_LEN_COPY } else { len }
}

impl<'a> Iterator for Instructions<'a> {
  type Item = Result<(u64, Instruction<'a>), Refusal>;

  fn next(&mut self) -> Option<Self::Item> {
    let first = *self.delta.get(self.at)?;
    let at = to_u64(self.at);
    self.at = self.at.saturating_add(1);
    let instruction = match first {
      0 => Err(Refusal::Reserved { at }),
      copy if copy & HIGH != 0 => self.copy(copy, at),
      count => self.insert(count, at),
    };
    if instruction.is_err() {
      self.at = self.delta.len();
    }
    Some(instruction.map(|instruction| (at, instruction)))
  }
}

/// Checks `delta` against `source`, making nothing: its sizes, the source's length, and that its instructions stay
/// inside the source and make exactly the target's bytes. The sizes and where the instructions begin.
fn check(source: &[u8], delta: &[u8]) -> Result<(Sizes, usize), Refusal> {
  let (sizes, start) = sizes(delta)?;
  let source_len = to_u64(source.len());
  if sizes.source != source_len {
    return Err(Refusal::SourceSize {
      declared: sizes.source,
      source: source_len,
    });
  }
  let mut made = 0u64;
  for item in Instructions::new(delta, start) {
    let (at, instruction) = item?;
    made = made
      .checked_add(made_by(instruction, at, source_len)?)
      .filter(|made| *made <= sizes.target)
      .ok_or(Refusal::PastTarget {
        at,
        target: sizes.target,
      })?;
  }
  if made != sizes.target {
    return Err(Refusal::ShortOfTarget {
      made,
      target: sizes.target,
    });
  }
  Ok((sizes, start))
}

/// The bytes `instruction`, at `at`, appends: refused for a copy reaching past a source of `source_len` bytes.
fn made_by(instruction: Instruction<'_>, at: u64, source_len: u64) -> Result<u64, Refusal> {
  match instruction {
    Instruction::Copy { offset, len } => {
      if offset.checked_add(len).is_none_or(|end| end > source_len) {
        return Err(Refusal::CopyOutsideSource {
          at,
          offset,
          len,
          source: source_len,
        });
      }
      Ok(len)
    }
    Instruction::Insert(bytes) => Ok(to_u64(bytes.len())),
  }
}

/// The source's bytes a copy takes, which [`check`] has held inside it.
fn copied(source: &[u8], offset: u64, len: u64, at: u64) -> Result<&[u8], Refusal> {
  let outside = Refusal::CopyOutsideSource {
    at,
    offset,
    len,
    source: to_u64(source.len()),
  };
  let start = usize::try_from(offset).map_err(|_| outside)?;
  let end = start
    .checked_add(usize::try_from(len).map_err(|_| outside)?)
    .ok_or(outside)?;
  source.get(start..end).ok_or(outside)
}

/// Rebuilds the target `delta` makes from `source` into `out`, after checking all of it: nothing is written for a delta
/// that is refused. The delta's sizes.
pub fn apply_to(source: &[u8], delta: &[u8], out: &mut impl Out) -> Result<Sizes, Refusal> {
  let (sizes, start) = check(source, delta)?;
  make(source, delta, start, out)?;
  Ok(sizes)
}

/// Rebuilds the target `delta` makes from `source`, charging its declared size to `admission`.
///
/// Replays in a single checked pass into a bounded pre-reservation up to `min(admission.left(),
/// source.len() + delta.len())` and drops any newly grown buffer on refusal with nothing charged;
/// larger amplifying targets or targets past `admission.left()` use the two-pass check-first path.
/// Refused, nothing charged, for a delta that is not one for this source or a target past the
/// admission; refused by kind (`AllocationRefused`), the charge kept, if the system will not give
/// the memory.
pub fn apply(source: &[u8], delta: &[u8], admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
  let mut target = Vec::new();
  apply_into(source, delta, admission, &mut target)?;
  Ok(target)
}

/// [`apply`] into `target`, a buffer its caller reuses delta after delta (a push's intake, main 01a20182's ruling of
/// 2026-11-28 01:23: one buffer an object was 2.3 GB made and freed for git/git v2.0.0): emptied, grown only where the
/// target is longer than any before, then made. On any refusal, `target` is empty, nothing is charged (except
/// `AllocationRefused`, where the charge is kept as in [`apply`]), and any single-pass buffer growth past the caller's
/// prior capacity is dropped immediately rather than retained uncharged.
pub fn apply_into(
  source: &[u8],
  delta: &[u8],
  admission: &mut Admission,
  target: &mut Vec<u8>,
) -> Result<(), Refusal> {
  target.clear();
  let (sizes, start) = sizes(delta)?;
  let source_len = to_u64(source.len());
  if sizes.source != source_len {
    return Err(Refusal::SourceSize {
      declared: sizes.source,
      source: source_len,
    });
  }
  let prev_cap = target.capacity();
  let input_bound = source_len.saturating_add(to_u64(delta.len()));
  if sizes.target <= admission.left()
    && let Ok(len) = usize::try_from(sizes.target)
    && (prev_cap >= len || sizes.target <= input_bound)
    && target.try_reserve_exact(len).is_ok()
  {
    let plan = SinglePassPlan {
      start,
      target_len: sizes.target,
      prev_cap,
    };
    return apply_single_pass(source, delta, plan, admission, target);
  }
  apply_into_two_pass(source, delta, admission, target)
}

/// Parameters for [`apply_single_pass`], capturing the instruction offset, declared length, and the
/// caller buffer's pre-reservation capacity so any error drops uncharged growth.
struct SinglePassPlan {
  start: usize,
  target_len: u64,
  prev_cap: usize,
}

/// Single-pass checked delta replay into pre-reserved `target`, charging `admission` only after
/// every instruction validates and reaches `plan.target_len` exactly, and dropping any growth past
/// `plan.prev_cap` on error so no uncharged heap capacity is retained.
fn apply_single_pass(
  source: &[u8],
  delta: &[u8],
  plan: SinglePassPlan,
  admission: &mut Admission,
  target: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let outcome = apply_instructions_into(source, delta, plan.start, plan.target_len, target)
    .and_then(|()| {
      admission
        .charge(plan.target_len)
        .map_err(Refusal::PastAdmission)
    });
  if let Err(refusal) = outcome {
    if target.capacity() > plan.prev_cap {
      *target = Vec::new();
    } else {
      target.clear();
    }
    return Err(refusal);
  }
  Ok(())
}

/// Two-pass checked replay used when `sizes.target` exceeds `admission`, exceeds `source + delta`
/// without existing capacity, or fails pre-reservation, preserving exact refusal precedence and
/// avoiding unverified amplification allocations.
#[cold]
fn apply_into_two_pass(
  source: &[u8],
  delta: &[u8],
  admission: &mut Admission,
  target: &mut Vec<u8>,
) -> Result<(), Refusal> {
  target.clear();
  let (sizes, start) = check(source, delta)?;
  let refused = Refusal::AllocationRefused {
    target: sizes.target,
  };
  let len = usize::try_from(sizes.target).map_err(|_| refused)?;
  admission
    .charge(sizes.target)
    .map_err(Refusal::PastAdmission)?;
  target.try_reserve_exact(len).map_err(|_| refused)?;
  make(source, delta, start, target)
}

/// Checks and replays every instruction from `start` into `target` in one pass with identical
/// refusal precedence (`CopyOutsideSource` before `PastTarget`, then `ShortOfTarget`).
fn apply_instructions_into(
  source: &[u8],
  delta: &[u8],
  start: usize,
  target_len: u64,
  target: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let mut made = 0_u64;
  for item in Instructions::new(delta, start) {
    let (at, instruction) = item?;
    match instruction {
      Instruction::Copy { offset, len } => {
        let slice = copied(source, offset, len, at)?;
        made = checked_advance(made, len, target_len, at)?;
        target.extend_from_slice(slice);
      }
      Instruction::Insert(bytes) => {
        made = checked_advance(made, to_u64(bytes.len()), target_len, at)?;
        target.extend_from_slice(bytes);
      }
    }
  }
  if made != target_len {
    return Err(Refusal::ShortOfTarget {
      made,
      target: target_len,
    });
  }
  Ok(())
}

/// Advances `made` by `step` while enforcing `made + step <= target_len`.
#[inline(always)]
fn checked_advance(made: u64, step: u64, target: u64, at: u64) -> Result<u64, Refusal> {
  made
    .checked_add(step)
    .filter(|next| *next <= target)
    .ok_or(Refusal::PastTarget { at, target })
}

/// Makes the target into `out` by the instructions from `start`, which [`check`] has passed whole.
fn make(source: &[u8], delta: &[u8], start: usize, out: &mut impl Out) -> Result<(), Refusal> {
  for item in Instructions::new(delta, start) {
    match item? {
      (at, Instruction::Copy { offset, len }) => out.put(copied(source, offset, len, at)?),
      (_, Instruction::Insert(bytes)) => out.put(bytes),
    }
  }
  Ok(())
}

/// Writes a delta's two sizes, its first bytes, each in the fewest bytes, as `create_delta` does (`diff-delta.c`
/// 344-358).
pub fn write_sizes(sizes: Sizes, out: &mut impl Out) {
  write_size(sizes.source, out);
  write_size(sizes.target, out);
}

/// Writes one size, seven bits a byte, lowest first.
fn write_size(value: u64, out: &mut impl Out) {
  let mut rest = value;
  loop {
    let group = u8::try_from(rest & u64::from(LOW)).unwrap_or(0);
    rest = rest.checked_shr(GROUP_BITS).unwrap_or(0);
    if rest == 0 {
      out.put(&[group]);
      return;
    }
    out.put(&[group | HIGH]);
  }
}

/// Writes a copy of `len` bytes from `offset` in the source as git's `create_delta` writes one (`diff-delta.c`
/// 434-466): only the operand bytes that are not zero, each named by its bit, so a copy of 0x10000 bytes has no size
/// bytes at all. git writes no copy longer than that ("limited to 64KB (pack v2)", 434); the format's three size bytes
/// say up to 0xffffff, which `patch-delta.c` reads (55), so this writes up to that. Refused, nothing written, for a
/// copy the format cannot say.
pub fn write_copy(offset: u64, len: u64, out: &mut impl Out) -> Result<(), CopyRefusal> {
  if len == 0 {
    return Err(CopyRefusal::Empty);
  }
  if len > COPY_LEN_MAX {
    return Err(CopyRefusal::TooLong { len });
  }
  if offset > COPY_OFFSET_MAX {
    return Err(CopyRefusal::OffsetTooFar { offset });
  }
  // A size whose bytes are all absent reads as 0x10000, so that size is written as none.
  let len_written = if len == ZERO_LEN_COPY { 0 } else { len };
  let mut first = HIGH;
  let mut operands = [0u8; COPY_OPERANDS.len()];
  let mut count = 0usize;
  for (bit, operand, shift) in COPY_OPERANDS {
    let number = match operand {
      Operand::Offset => offset,
      Operand::Len => len_written,
    };
    let byte = u8::try_from(number.checked_shr(shift).unwrap_or(0) & BYTE).unwrap_or(0);
    if byte != 0 {
      first |= bit;
      if let Some(slot) = operands.get_mut(count) {
        *slot = byte;
      }
      count = count.saturating_add(1);
    }
  }
  out.put(&[first]);
  out.put(operands.get(..count).unwrap_or_default());
  Ok(())
}

/// Writes `bytes` as inserts, as many as their length needs at [`INSERT_MAX`] each, and nothing for no bytes, since an
/// insert of nothing is the reserved instruction.
pub fn write_insert(bytes: &[u8], out: &mut impl Out) {
  for run in bytes.chunks(INSERT_MAX) {
    out.put(&[u8::try_from(run.len()).unwrap_or(0)]);
    out.put(run);
  }
}

#[cfg(test)]
#[path = "tests/delta.rs"]
mod tests;

#[cfg(test)]
mod w9_oracle_tests {
  use proptest::prelude::*;

  use super::{Refusal, Sizes, apply, apply_into, apply_to, write_copy, write_insert, write_sizes};
  use crate::Admission;

  /// Independent two-pass reference oracle for `apply`/`apply_into` built strictly on `apply_to`.
  fn ref_apply(source: &[u8], delta: &[u8], admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
    let mut out = Vec::new();
    let sizes = apply_to(source, delta, &mut out)?;
    admission
      .charge(sizes.target)
      .map_err(Refusal::PastAdmission)?;
    Ok(out)
  }

  /// Verifies an amplifying delta (`target > source + delta`) through both `apply` (two-pass) and
  /// pre-sized `apply_into` (single-pass).
  fn assert_amplifying_and_reuse_parity(source: &[u8]) {
    let mut amp_delta = Vec::new();
    write_sizes(
      Sizes {
        source: 16,
        target: 64,
      },
      &mut amp_delta,
    );
    for _ in 0..4 {
      write_copy(0, 16, &mut amp_delta).unwrap();
    }
    let mut adm_ref = Admission::new(1024);
    let mut adm_got = Admission::new(1024);
    let expected = ref_apply(source, &amp_delta, &mut adm_ref);
    assert_eq!(apply(source, &amp_delta, &mut adm_got), expected);
    assert_eq!(adm_got.left(), adm_ref.left());

    let mut reuse = Vec::with_capacity(128);
    reuse.extend_from_slice(b"stale bytes");
    let mut adm_into = Admission::new(1024);
    apply_into(source, &amp_delta, &mut adm_into, &mut reuse).unwrap();
    assert_eq!(Ok(reuse), expected);
    assert_eq!(adm_into.left(), adm_ref.left());
  }

  /// Verifies malformed deltas under both two-pass (`target > admission`) and single-pass bounds
  /// return exact refusals, leave admission untouched, and clear `reuse`.
  fn assert_malformed_precedence_and_clear(source: &[u8]) {
    let mut reuse = Vec::with_capacity(128);
    reuse.extend_from_slice(b"stale");
    let mut bad_big = Vec::new();
    write_sizes(
      Sizes {
        source: 16,
        target: 1_000_000,
      },
      &mut bad_big,
    );
    bad_big.push(0x00);
    let mut tight = Admission::new(10);
    let err = apply_into(source, &bad_big, &mut tight, &mut reuse).unwrap_err();
    assert!(matches!(err, Refusal::Reserved { .. }));
    assert!(reuse.is_empty());
    assert_eq!(tight.left(), 10);

    let mut bad_small = Vec::new();
    write_sizes(
      Sizes {
        source: 16,
        target: 10,
      },
      &mut bad_small,
    );
    write_copy(0, 5, &mut bad_small).unwrap();
    write_insert(b"xy", &mut bad_small);
    reuse.extend_from_slice(b"dirty");
    let mut roomy = Admission::new(100);
    let err = apply_into(source, &bad_small, &mut roomy, &mut reuse).unwrap_err();
    assert_eq!(
      err,
      Refusal::ShortOfTarget {
        made: 7,
        target: 10
      }
    );
    assert!(reuse.is_empty());
    assert_eq!(roomy.left(), 100);

    let mut both = Vec::new();
    write_sizes(
      Sizes {
        source: 16,
        target: 4,
      },
      &mut both,
    );
    write_copy(12, 8, &mut both).unwrap();
    let mut roomy2 = Admission::new(100);
    let mut roomy2_ref = Admission::new(100);
    assert_eq!(
      apply(source, &both, &mut roomy2),
      ref_apply(source, &both, &mut roomy2_ref)
    );
    assert_eq!(roomy2.left(), 100);
  }

  /// W9 delta oracle: verifies single-pass and two-pass (`target > source + delta`, tight
  /// admission, pre-sized reuse buffer, and hostile error clearing) match `apply_to` bit for bit.
  #[test]
  fn apply_and_apply_into_match_reference_on_amplifying_tight_and_malformed_deltas() {
    let source = b"abcdef0123456789";
    assert_amplifying_and_reuse_parity(source);
    assert_malformed_precedence_and_clear(source);
  }

  /// Builds the malformed 9-byte delta claiming `65_536` target bytes against a `65_536`-byte
  /// source and failing at byte 8 on the reserved opcode `0x00`.
  fn malformed_nine_byte_delta() -> Vec<u8> {
    let mut bad = Vec::new();
    write_sizes(
      Sizes {
        source: 65_536,
        target: 65_536,
      },
      &mut bad,
    );
    write_insert(b"x", &mut bad);
    bad.push(0x00);
    assert_eq!(bad.len(), 9);
    bad
  }

  /// Verifies a pre-sized reuse buffer drops uncharged growth past `prev_cap` on error while
  /// preserving already-admitted capacity when the failing delta fits within `prev_cap`.
  fn assert_pre_sized_reuse_capacity_policy(source: &[u8], bad_large: &[u8], budget: u64) {
    let mut adm = Admission::new(budget);
    let mut grown_reuse = Vec::with_capacity(64);
    let small_cap = grown_reuse.capacity();
    grown_reuse.extend_from_slice(b"prior");
    let err = apply_into(source, bad_large, &mut adm, &mut grown_reuse).unwrap_err();
    assert_eq!(err, Refusal::Reserved { at: 8 });
    assert!(grown_reuse.is_empty());
    assert!(grown_reuse.capacity() <= small_cap);
    assert_eq!(adm.left(), budget);

    let mut kept_reuse = Vec::with_capacity(64);
    let kept_cap = kept_reuse.capacity();
    let mut small_bad = Vec::new();
    write_sizes(
      Sizes {
        source: 65_536,
        target: 32,
      },
      &mut small_bad,
    );
    small_bad.push(0x00);
    let err = apply_into(source, &small_bad, &mut adm, &mut kept_reuse).unwrap_err();
    assert!(matches!(err, Refusal::Reserved { .. }));
    assert!(kept_reuse.is_empty());
    assert_eq!(kept_reuse.capacity(), kept_cap);
    assert_eq!(adm.left(), budget);
  }

  /// W9 P3 regression: a malformed 9-byte delta against a 64 KiB source into a reused `Vec` must
  /// not retain uncharged heap growth on error (`capacity == prev_cap` when starting empty,
  /// `capacity <= prev_cap` when growing past an existing buffer, and `capacity == prev_cap` when
  /// staying within existing capacity).
  #[test]
  fn malformed_single_pass_delta_releases_uncharged_capacity_growth() {
    let source = vec![b'a'; 65_536];
    let bad_nine_byte = malformed_nine_byte_delta();
    let budget = 128 * 1024;
    let mut adm = Admission::new(budget);
    let mut reuse = Vec::new();
    let prev_cap = reuse.capacity();
    let err = apply_into(&source, &bad_nine_byte, &mut adm, &mut reuse).unwrap_err();
    assert_eq!(err, Refusal::Reserved { at: 8 });
    assert!(reuse.is_empty());
    assert_eq!(reuse.capacity(), prev_cap);
    assert_eq!(adm.left(), budget);

    assert_pre_sized_reuse_capacity_policy(&source, &bad_nine_byte, budget);
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config {
      cases: 1024,
      ..proptest::test_runner::Config::default()
    }))]

    /// W9 differential delta oracle: compares `apply` and `apply_into` (fresh + pre-sized reuse)
    /// against `apply_to` reference across arbitrary bytes and varied admission budgets.
    #[test]
    fn apply_and_apply_into_equal_apply_to_on_arbitrary_deltas(
      source in proptest::collection::vec(any::<u8>(), 0..64),
      raw_tail in proptest::collection::vec(any::<u8>(), 0..64),
      declared_target in 0_u64..160,
      budget in 0_u64..200,
    ) {
      let mut d = Vec::new();
      write_sizes(
        Sizes {
          source: u64::try_from(source.len()).unwrap(),
          target: declared_target,
        },
        &mut d,
      );
      d.extend_from_slice(&raw_tail);

      let mut adm_ref = Admission::new(budget);
      let mut adm_apply = Admission::new(budget);
      let mut adm_into = Admission::new(budget);
      let expected = ref_apply(&source, &d, &mut adm_ref);
      let got_apply = apply(&source, &d, &mut adm_apply);
      prop_assert_eq!(&got_apply, &expected);
      prop_assert_eq!(adm_apply.left(), adm_ref.left());

      let mut reuse = Vec::with_capacity(64);
      let prev_cap = reuse.capacity();
      reuse.extend_from_slice(b"junk");
      let got_into = apply_into(&source, &d, &mut adm_into, &mut reuse).map(|()| reuse.clone());
      prop_assert_eq!(&got_into, &expected);
      prop_assert_eq!(adm_into.left(), adm_ref.left());
      if got_into.is_err() {
        prop_assert!(reuse.is_empty());
        prop_assert!(reuse.capacity() <= prev_cap);
      }
    }
  }
}
