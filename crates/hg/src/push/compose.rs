//! Pure Mercurial `mpatch` delta composition (`W12-A1b` / Card W13-8; §4.17.3, R2, R4, R8).
//!
//! Composes two or more Mercurial deltas (`delta::hunks`, `mpatch.c` big-endian `>lll` hunks) into
//! one equivalent delta without materializing intermediate texts:
//! `delta::apply(base, compose_chain(deltas)) == fold(delta::apply, base, deltas)`.
//!
//! Used during parallel push intake to collapse each manifest or file-revision sub-chain's `K` raw
//! deltas into one composite anchor delta on `BulkPool`, reducing owner-shard sequential
//! `delta::apply_into` work by `~K`x while workers still apply every original individual delta
//! during verification (preserving exact refusal precedence, SHA-1DC checks, and manifest/file
//! validation).

use crate::delta::{HUNK_HEADER_LEN, Hunk, Hunks, Refusal, encode_hunk, hunks};
use crate::read::to_u64;
use crate::{Admission, PastAdmission};

/// Peekable validated cursor over the first delta's hunks (`mpatch_decode` + ascending order).
struct FirstCursor<'a> {
  iter: Hunks<'a>,
  peeked: Option<Hunk<'a>>,
  prev_end: u64,
}

impl<'a> FirstCursor<'a> {
  /// Starts a validated cursor over `first`.
  fn new(first: &'a [u8]) -> Self {
    Self {
      iter: hunks(first),
      peeked: None,
      prev_end: 0,
    }
  }

  /// Peeks the next validated hunk of `first`, enforcing `start >= prev_end`.
  fn peek(&mut self) -> Result<Option<Hunk<'a>>, Refusal> {
    if self.peeked.is_some() {
      return Ok(self.peeked);
    }
    let Some(next) = self.iter.next() else {
      return Ok(None);
    };
    let hunk = next?;
    let start = u64::from(hunk.start);
    if start < self.prev_end {
      return Err(Refusal::OutOfOrder {
        start,
        previous_end: self.prev_end,
      });
    }
    self.prev_end = u64::from(hunk.end);
    self.peeked = Some(hunk);
    Ok(self.peeked)
  }

  /// Consumes the currently peeked hunk.
  fn take(&mut self) -> Option<Hunk<'a>> {
    self.peeked.take()
  }
}

/// Active composed hunk being coalesced over base range `start..end`.
struct OpenHunk {
  start: u64,
  end: u64,
  data: Vec<u8>,
}

/// Streaming two-pointer merger composing `first` followed by `second`.
struct PairComposer<'a> {
  first: FirstCursor<'a>,
  /// Next unconsumed byte offset in the base text `B`.
  base_pos: u64,
  /// Corresponding byte offset in the intermediate text `M = apply(B, first)`.
  mid_pos: u64,
  /// Unconsumed tail of an active `first` hunk literal and that hunk's base end offset.
  cur_lit: Option<(u64, &'a [u8])>,
  /// Composed hunk currently accumulating across adjacent/overlapping edits.
  open: Option<OpenHunk>,
  /// Encoded output delta bytes.
  out: Vec<u8>,
}

impl<'a> PairComposer<'a> {
  /// Starts an empty composer over `first`.
  fn new(first: &'a [u8]) -> Self {
    Self {
      first: FirstCursor::new(first),
      base_pos: 0,
      mid_pos: 0,
      cur_lit: None,
      open: None,
      out: Vec::new(),
    }
  }

  /// Charges `bytes` to `admission`, mapping exhaustion to `Refusal::PastAdmission`.
  fn charge(admission: &mut Admission, bytes: u64) -> Result<(), Refusal> {
    admission.charge(bytes).map_err(Refusal::PastAdmission)
  }

  /// Appends `bytes` into `open.data`, opening a hunk at `base_pos` if none is open.
  fn push_open_bytes(&mut self, bytes: &[u8], admission: &mut Admission) -> Result<(), Refusal> {
    if bytes.is_empty() {
      return Ok(());
    }
    Self::charge(admission, to_u64(bytes.len()))?;
    let open = self.ensure_open();
    open.data.extend_from_slice(bytes);
    Ok(())
  }

  /// Returns the active composed hunk, starting one at `base_pos..base_pos` if none is open.
  fn ensure_open(&mut self) -> &mut OpenHunk {
    let pos = self.base_pos;
    self.open.get_or_insert_with(|| OpenHunk {
      start: pos,
      end: pos,
      data: Vec::new(),
    })
  }

  /// Flushes any open composed hunk into `self.out`.
  fn flush_open(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    let Some(open) = self.open.take() else {
      return Ok(());
    };
    let start = u32::try_from(open.start).map_err(|_| Refusal::TooLong { value: open.start })?;
    let end = u32::try_from(open.end).map_err(|_| Refusal::TooLong { value: open.end })?;
    let encoded_len = to_u64(HUNK_HEADER_LEN).saturating_add(to_u64(open.data.len()));
    Self::charge(admission, encoded_len)?;
    encode_hunk(
      &Hunk {
        start,
        end,
        data: &open.data,
      },
      &mut self.out,
    )
  }

  /// Advances `base_pos` and `mid_pos` across `count` unchanged base bytes (flushing `open` first).
  fn copy_base_gap(&mut self, count: u64, admission: &mut Admission) -> Result<(), Refusal> {
    if count == 0 {
      return Ok(());
    }
    self.flush_open(admission)?;
    self.base_pos = self
      .base_pos
      .checked_add(count)
      .ok_or(Refusal::TooLong { value: u64::MAX })?;
    self.mid_pos = self
      .mid_pos
      .checked_add(count)
      .ok_or(Refusal::TooLong { value: u64::MAX })?;
    Ok(())
  }

  /// Keeps literal bytes from `cur_lit` up to `target_mid`.
  fn keep_active_lit(&mut self, target_mid: u64, admission: &mut Admission) -> Result<(), Refusal> {
    let Some((b_end, lit)) = self.cur_lit.take() else {
      return Ok(());
    };
    let need = target_mid.saturating_sub(self.mid_pos);
    let avail = to_u64(lit.len());
    if need < avail {
      let take = usize::try_from(need).map_err(|_| Refusal::TooLong { value: need })?;
      let (head, tail) = lit
        .split_at_checked(take)
        .ok_or(Refusal::TooLong { value: need })?;
      self.push_open_bytes(head, admission)?;
      self.cur_lit = Some((b_end, tail));
      self.mid_pos = target_mid;
      return Ok(());
    }
    self.push_open_bytes(lit, admission)?;
    self.base_pos = b_end;
    self.mid_pos = self.mid_pos.saturating_add(avail);
    Ok(())
  }

  /// Keeps intermediate text `M[mid_pos..target_mid]` unchanged before a `second` hunk.
  fn keep_until(&mut self, target_mid: u64, admission: &mut Admission) -> Result<(), Refusal> {
    self.keep_active_lit(target_mid, admission)?;
    while self.mid_pos < target_mid {
      let remaining = target_mid.saturating_sub(self.mid_pos);
      let Some(h1) = self.first.peek()? else {
        return self.copy_base_gap(remaining, admission);
      };
      let gap = u64::from(h1.start).saturating_sub(self.base_pos);
      if gap >= remaining {
        return self.copy_base_gap(remaining, admission);
      }
      self.copy_base_gap(gap, admission)?;
      let _ = self.first.take();
      let h1_end = u64::from(h1.end);
      self.ensure_open().end = h1_end;
      let need = target_mid.saturating_sub(self.mid_pos);
      let avail = to_u64(h1.data.len());
      if need < avail {
        let take = usize::try_from(need).map_err(|_| Refusal::TooLong { value: need })?;
        let (head, tail) = h1
          .data
          .split_at_checked(take)
          .ok_or(Refusal::TooLong { value: need })?;
        self.push_open_bytes(head, admission)?;
        self.cur_lit = Some((h1_end, tail));
        self.mid_pos = target_mid;
        return Ok(());
      }
      self.push_open_bytes(h1.data, admission)?;
      self.base_pos = h1_end;
      self.mid_pos = self.mid_pos.saturating_add(avail);
    }
    Ok(())
  }

  /// Skips literal bytes from `cur_lit` up to `target_mid` (discarded by a `second` hunk).
  fn skip_active_lit(&mut self, target_mid: u64) -> Result<(), Refusal> {
    let Some((b_end, lit)) = self.cur_lit.take() else {
      return Ok(());
    };
    let need = target_mid.saturating_sub(self.mid_pos);
    let avail = to_u64(lit.len());
    if need < avail {
      let skip = usize::try_from(need).map_err(|_| Refusal::TooLong { value: need })?;
      let tail = lit.get(skip..).ok_or(Refusal::TooLong { value: need })?;
      self.cur_lit = Some((b_end, tail));
      self.mid_pos = target_mid;
      return Ok(());
    }
    self.base_pos = b_end;
    self.ensure_open().end = b_end;
    self.mid_pos = self.mid_pos.saturating_add(avail);
    Ok(())
  }

  /// Discards intermediate text `M[mid_pos..target_mid]` replaced by a `second` hunk, extending
  /// `open.end` over every covered base byte.
  fn skip_until(&mut self, target_mid: u64) -> Result<(), Refusal> {
    let _ = self.ensure_open();
    self.skip_active_lit(target_mid)?;
    while self.mid_pos < target_mid {
      let remaining = target_mid.saturating_sub(self.mid_pos);
      let Some(h1) = self.first.peek()? else {
        self.base_pos = self
          .base_pos
          .checked_add(remaining)
          .ok_or(Refusal::TooLong { value: u64::MAX })?;
        self.ensure_open().end = self.base_pos;
        self.mid_pos = target_mid;
        return Ok(());
      };
      let gap = u64::from(h1.start).saturating_sub(self.base_pos);
      if gap >= remaining {
        self.base_pos = self
          .base_pos
          .checked_add(remaining)
          .ok_or(Refusal::TooLong { value: u64::MAX })?;
        self.ensure_open().end = self.base_pos;
        self.mid_pos = target_mid;
        return Ok(());
      }
      self.base_pos = u64::from(h1.start);
      self.mid_pos = self.mid_pos.saturating_add(gap);
      let _ = self.first.take();
      let h1_end = u64::from(h1.end);
      self.ensure_open().end = h1_end;
      let need = target_mid.saturating_sub(self.mid_pos);
      let avail = to_u64(h1.data.len());
      if need < avail {
        let skip = usize::try_from(need).map_err(|_| Refusal::TooLong { value: need })?;
        let tail = h1
          .data
          .get(skip..)
          .ok_or(Refusal::TooLong { value: need })?;
        self.cur_lit = Some((h1_end, tail));
        self.mid_pos = target_mid;
        return Ok(());
      }
      self.base_pos = h1_end;
      self.mid_pos = self.mid_pos.saturating_add(avail);
    }
    Ok(())
  }

  /// Flushes any active literal, open composed hunk, and all trailing `first` hunks.
  fn finish(mut self, admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
    if let Some((b_end, lit)) = self.cur_lit.take() {
      self.push_open_bytes(lit, admission)?;
      self.ensure_open().end = b_end;
      self.base_pos = b_end;
    }
    self.flush_open(admission)?;
    while let Some(h1) = self.first.peek()? {
      let _ = self.first.take();
      let encoded_len = to_u64(HUNK_HEADER_LEN).saturating_add(to_u64(h1.data.len()));
      Self::charge(admission, encoded_len)?;
      encode_hunk(&h1, &mut self.out)?;
    }
    Ok(self.out)
  }
}

/// Validates a single delta's hunks (`mpatch_decode` + ascending order) and copies it into a `Vec`
/// charged to `admission`.
fn copy_checked_delta(delta: &[u8], admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
  let mut cursor = FirstCursor::new(delta);
  while cursor.peek()?.is_some() {
    let _ = cursor.take();
  }
  admission
    .charge(to_u64(delta.len()))
    .map_err(Refusal::PastAdmission)?;
  let mut out = Vec::new();
  out.try_reserve_exact(delta.len()).map_err(|_| {
    Refusal::PastAdmission(PastAdmission {
      asked: to_u64(delta.len()),
      left: 0,
    })
  })?;
  out.extend_from_slice(delta);
  Ok(out)
}

/// Composes two Mercurial `mpatch` deltas (`first` followed by `second`) into one delta satisfying
/// `delta::apply(base, compose_pair(first, second)) == delta::apply(delta::apply(base, first), second)`.
///
/// # Errors
/// Returns [`delta::Refusal`] if either delta is undecodable, has out-of-order hunks, overflows
/// 32-bit hunk bounds, or exceeds `admission`.
pub fn compose_pair(
  first: &[u8],
  second: &[u8],
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  if second.is_empty() {
    return copy_checked_delta(first, admission);
  }
  if first.is_empty() {
    return copy_checked_delta(second, admission);
  }
  let mut composer = PairComposer::new(first);
  let mut prev_s2_end: u64 = 0;
  for hunk in hunks(second) {
    let hunk = hunk?;
    let start = u64::from(hunk.start);
    let end = u64::from(hunk.end);
    if start < prev_s2_end {
      return Err(Refusal::OutOfOrder {
        start,
        previous_end: prev_s2_end,
      });
    }
    prev_s2_end = end;
    composer.keep_until(start, admission)?;
    composer.skip_until(end)?;
    composer.push_open_bytes(hunk.data, admission)?;
  }
  composer.finish(admission)
}

/// Reduces one pairwise level of owned deltas into half as many composed deltas.
fn reduce_level(level: Vec<Vec<u8>>, admission: &mut Admission) -> Result<Vec<Vec<u8>>, Refusal> {
  let mut next = Vec::with_capacity(level.len().div_ceil(2));
  let mut iter = level.into_iter();
  while let Some(left) = iter.next() {
    match iter.next() {
      Some(right) => next.push(compose_pair(&left, &right, admission)?),
      None => next.push(left),
    }
  }
  Ok(next)
}

/// Composes a sequence of Mercurial `mpatch` deltas in order using iterative balanced pairwise
/// reduction (`O(K * avg_len * log K)` with zero recursion, §4.9).
///
/// # Errors
/// Returns [`delta::Refusal`] if any delta is malformed, out-of-order, overflows 32-bit hunk
/// bounds, or exceeds `admission`.
pub fn compose_chain(deltas: &[&[u8]], admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
  match deltas {
    [] => Ok(Vec::new()),
    [single] => copy_checked_delta(single, admission),
    [first, second] => compose_pair(first, second, admission),
    many => {
      let mut level = Vec::with_capacity(many.len().div_ceil(2));
      let (pairs, remainder) = many.as_chunks::<2>();
      for [first, second] in pairs {
        level.push(compose_pair(first, second, admission)?);
      }
      if let Some(tail) = remainder.first() {
        level.push(copy_checked_delta(tail, admission)?);
      }
      while level.len() > 1 {
        level = reduce_level(level, admission)?;
      }
      Ok(level.pop().unwrap_or_default())
    }
  }
}

/// Composes a slice of owned delta buffers via [`compose_chain`].
pub fn compose_owned_chain(
  deltas: &[Vec<u8>],
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  let refs: Vec<&[u8]> = deltas.iter().map(Vec::as_slice).collect();
  compose_chain(&refs, admission)
}

#[cfg(test)]
mod tests {
  use proptest::prelude::*;

  use super::{compose_chain, compose_pair};
  use crate::Admission;
  use crate::delta::{self, Hunk, Refusal, encode_hunk};

  /// Generous admission ceiling for oracle tests.
  const TEST_ROOM: u64 = 64 << 20;

  /// Encodes a slice of `(start, end, data)` tuples into an mpatch delta.
  fn encode_delta(hunks: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (start, end, data) in hunks {
      encode_hunk(
        &Hunk {
          start: *start,
          end: *end,
          data,
        },
        &mut out,
      )
      .expect("encode hunk");
    }
    out
  }

  /// Independent sequential reference oracle: folds `delta::apply` step by step.
  fn apply_sequential(base: &[u8], deltas: &[Vec<u8>]) -> Vec<u8> {
    let mut cur = base.to_vec();
    for d in deltas {
      let mut room = Admission::new(TEST_ROOM);
      cur = delta::apply(&cur, d, &mut room).expect("valid sequential delta");
    }
    cur
  }

  /// Builds a deterministic valid delta over a text of length `len` from raw random commands.
  fn build_valid_delta(mut len: usize, specs: &[(u8, u8, Vec<u8>)]) -> (Vec<u8>, usize) {
    let mut hunks = Vec::new();
    let mut pos: usize = 0;
    let mut out_len: usize = 0;
    for (gap_raw, del_raw, data) in specs {
      if pos > len {
        break;
      }
      let avail = len.saturating_sub(pos);
      let gap = if avail == 0 {
        0
      } else {
        usize::from(*gap_raw) % (avail + 1)
      };
      let start = pos + gap;
      let rem = len.saturating_sub(start);
      let del = if rem == 0 {
        0
      } else {
        usize::from(*del_raw) % (rem + 1)
      };
      let end = start + del;
      out_len = out_len + gap + data.len();
      hunks.push((
        u32::try_from(start).expect("start u32"),
        u32::try_from(end).expect("end u32"),
        data.clone(),
      ));
      pos = end;
    }
    out_len += len.saturating_sub(pos);
    len = out_len;
    (encode_delta(&hunks), len)
  }

  /// W12-A1b / Card W13-8 edge-case oracle: empty deltas, pure inserts at same offset, interior
  /// splits, full deletions, boundary edits at 0 and `base.len()`, and multi-hunk overlaps.
  #[test]
  fn compose_edge_cases_match_sequential_apply() {
    let base = b"0123456789abcdef".to_vec();
    let cases: Vec<Vec<Vec<u8>>> = vec![
      vec![],
      vec![vec![]],
      vec![vec![], vec![]],
      // Pure insert at 5, then pure insert BEFORE it at 5, then delete spanning into it.
      vec![
        encode_delta(&[(5, 5, b"ABC".to_vec())]),
        encode_delta(&[(5, 5, b"XY".to_vec()), (5, 7, b"Z".to_vec())]),
      ],
      // Insert inside a previous insert, then delete the whole range.
      vec![
        encode_delta(&[(2, 4, b"HELLO_WORLD".to_vec())]),
        encode_delta(&[(7, 8, b"-RUST-".to_vec())]),
        encode_delta(&[(1, 20, b"!".to_vec())]),
      ],
      // Boundary edits at 0 and exact end across 4 deltas.
      vec![
        encode_delta(&[(0, 0, b"head:".to_vec()), (16, 16, b":tail".to_vec())]),
        encode_delta(&[(0, 5, Vec::new()), (21, 26, b":END".to_vec())]),
        encode_delta(&[(0, 20, Vec::new())]),
        encode_delta(&[(0, 0, b"reborn".to_vec())]),
      ],
      // Touching hunks with zero base gap between them.
      vec![
        encode_delta(&[(0, 3, b"aa".to_vec()), (3, 6, b"bbb".to_vec())]),
        encode_delta(&[(1, 4, b"X".to_vec()), (4, 5, b"YY".to_vec())]),
      ],
    ];
    for (idx, chain) in cases.iter().enumerate() {
      let expected = apply_sequential(&base, chain);
      let refs: Vec<&[u8]> = chain.iter().map(Vec::as_slice).collect();
      let mut room = Admission::new(TEST_ROOM);
      let composed = compose_chain(&refs, &mut room).expect("compose edge case");
      let mut apply_room = Admission::new(TEST_ROOM);
      let actual = delta::apply(&base, &composed, &mut apply_room).expect("apply composed");
      assert_eq!(actual, expected, "edge case {idx} diverged");
    }
  }

  /// Asserts `compose_pair(a, b)` fails with `Refusal::OutOfOrder` or `Refusal::Undecodable`.
  fn assert_compose_malformed(a: &[u8], b: &[u8], expect_order: bool) {
    let mut room = Admission::new(TEST_ROOM);
    let err = compose_pair(a, b, &mut room).expect_err("malformed delta must be refused");
    if expect_order {
      assert!(matches!(err, Refusal::OutOfOrder { .. }), "got {err:?}");
    } else {
      assert!(matches!(err, Refusal::Undecodable { .. }), "got {err:?}");
    }
  }

  /// W12-A1b hostile-input oracle: out-of-order hunks, truncated headers, negative lengths, and
  /// tight admission exhaustion must return typed `delta::Refusal` without panicking.
  #[test]
  fn compose_refuses_hostile_and_out_of_order_deltas() {
    let valid = encode_delta(&[(0, 1, b"a".to_vec())]);
    let out_of_order = encode_delta(&[(5, 8, b"x".to_vec()), (4, 6, b"y".to_vec())]);
    let truncated = vec![0u8, 0, 0, 0, 0, 0, 0];
    let neg_len = [0i32, 0i32, -1i32]
      .iter()
      .flat_map(|v| v.to_be_bytes())
      .collect::<Vec<u8>>();

    assert_compose_malformed(&out_of_order, &valid, true);
    assert_compose_malformed(&valid, &out_of_order, true);
    assert_compose_malformed(&truncated, &valid, false);
    assert_compose_malformed(&valid, &neg_len, false);

    let mut tight = Admission::new(4);
    let big = encode_delta(&[(0, 0, vec![b'z'; 64])]);
    assert!(matches!(
      compose_pair(&valid, &big, &mut tight),
      Err(Refusal::PastAdmission(_))
    ));
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

    /// W12-A1b / Card W13-8 proptest oracle: composing any chain of 0..=16 valid random mpatch
    /// deltas (including empty, insert-only, delete-only, overlapping, and boundary hunks) matches
    /// sequential `delta::apply` byte for byte.
    #[test]
    fn compose_chain_proptest_matches_sequential_apply(
      base in proptest::collection::vec(any::<u8>(), 0..256),
      steps in proptest::collection::vec(
        proptest::collection::vec((any::<u8>(), any::<u8>(), proptest::collection::vec(any::<u8>(), 0..24)), 0..8),
        0..=16,
      ),
    ) {
      let mut len = base.len();
      let mut deltas = Vec::with_capacity(steps.len());
      for specs in &steps {
        let (d, next_len) = build_valid_delta(len, specs);
        deltas.push(d);
        len = next_len;
      }
      let expected = apply_sequential(&base, &deltas);
      let refs: Vec<&[u8]> = deltas.iter().map(Vec::as_slice).collect();
      let mut room = Admission::new(TEST_ROOM);
      let composed = compose_chain(&refs, &mut room).expect("compose random chain");
      let mut apply_room = Admission::new(TEST_ROOM);
      let actual = delta::apply(&base, &composed, &mut apply_room).expect("apply composed chain");
      prop_assert_eq!(actual, expected);
    }
  }
}
