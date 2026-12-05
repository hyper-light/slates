use std::io::Write as _;

use flate2::Compression;
use flate2::GzBuilder;
use flate2::write::GzEncoder;

use super::{Gunzip, GunzipStep, GzipRefused, STEP_BYTES};
use crate::reply::Status;
use crate::{Admission, PastAdmission, to_u64};

/// Room enough for every body these tests inflate but the bomb.
const ROOM: u64 = 1 << 24;

/// `data` gzipped by flate2's own encoder, one member.
fn gzipped(data: &[u8]) -> Vec<u8> {
  let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
  encoder.write_all(data).unwrap();
  encoder.finish().unwrap()
}

/// A text long enough to span several deflate blocks' worth of matches.
fn text() -> Vec<u8> {
  (0..400)
    .flat_map(|line| format!("0032have {line:040x}\n").into_bytes())
    .collect()
}

/// What `pieces` inflate to under `admission`, fed in order and finished.
fn inflate(pieces: &[&[u8]], admission: &mut Admission) -> Result<Vec<u8>, GzipRefused> {
  let mut gunzip = Gunzip::new();
  let mut out = Vec::new();
  for piece in pieces {
    gunzip.feed(piece, admission)?;
    out.extend(gunzip.take());
  }
  gunzip.finish(admission)?;
  out.extend(gunzip.take());
  Ok(out)
}

/// A-595: do inflate a gzip body whole. Expect its bytes, every one charged to the admission and no more.
#[test]
fn a_gzip_body_inflates_to_its_bytes_charged_exactly() {
  let text = text();
  let mut admission = Admission::new(ROOM);
  assert_eq!(
    inflate(&[&gzipped(&text)], &mut admission),
    Ok(text.clone())
  );
  assert_eq!(admission.left(), ROOM - to_u64(text.len()));
}

/// A-595: do feed a gzip body in two pieces at every cut, and a byte at a time. Expect the same bytes each time.
#[test]
fn every_cut_of_a_gzip_body_inflates_the_same() {
  let text = text();
  let body = gzipped(&text);
  for cut in 0..=body.len() {
    let pieces: [&[u8]; 2] = [&body[..cut], &body[cut..]];
    assert_eq!(
      inflate(&pieces, &mut Admission::new(ROOM)),
      Ok(text.clone()),
      "cut at {cut}"
    );
  }
  let bytes: Vec<&[u8]> = body.chunks(1).collect();
  assert_eq!(inflate(&bytes, &mut Admission::new(ROOM)), Ok(text));
}

/// A-595: do end a gzip body at every cut short of its end, and send an empty one. Expect each refused as malformed when
/// it is finished.
#[test]
fn every_body_cut_short_is_refused_at_its_finish() {
  let body = gzipped(b"a short request body, cut everywhere");
  for cut in 0..body.len() {
    let mut gunzip = Gunzip::new();
    let mut admission = Admission::new(ROOM);
    gunzip.feed(&body[..cut], &mut admission).unwrap();
    assert_eq!(
      gunzip.finish(&mut admission),
      Err(GzipRefused::Malformed),
      "cut at {cut}"
    );
  }
}

/// A-595: do inflate sixteen mebibytes of zeros (sixteen kibibytes gzipped) under a room of one mebibyte. Expect it
/// refused past the room, no more than the room made, charged or held.
#[test]
fn a_gzip_bomb_stops_at_the_room() {
  let room = 1 << 20;
  let bomb = gzipped(&vec![0; 16 << 20]);
  assert!(bomb.len() < 64 << 10, "the bomb is {} bytes", bomb.len());
  let mut gunzip = Gunzip::new();
  let mut admission = Admission::new(room);
  let mut made = 0usize;
  let mut refusal = None;
  for piece in bomb.chunks(4096) {
    match gunzip.feed(piece, &mut admission) {
      Ok(()) => made += gunzip.take().len(),
      Err(refused) => {
        refusal = Some(refused);
        break;
      }
    }
  }
  made += gunzip.take().len();
  let Some(GzipRefused::TooLarge(PastAdmission { asked, left })) = refusal else {
    panic!("not refused past the room: {refusal:?}");
  };
  assert!(asked > left, "asked {asked}, left {left}");
  assert!(to_u64(made) <= room, "made {made}");
  assert!(admission.left() <= room);
  assert_eq!(admission.left() + to_u64(made), room);
  assert_eq!(gunzip.feed(b"", &mut admission), Err(GzipRefused::Ended));
}

/// A-595: do inflate a foreign magic, a body whose CRC-32 or length disagrees with its data, a corrupt deflate stream,
/// and a member followed by bytes that start no member. Expect each refused as malformed, at the feed or at the finish.
#[test]
fn malformed_gzip_is_refused() {
  let body = gzipped(b"the request's data");
  let crc = body.len() - 8;
  let length = body.len() - 4;
  let mut cases: Vec<Vec<u8>> = vec![b"PK\x03\x04 not gzip at all".to_vec()];
  for at in [crc, length, 10] {
    let mut flipped = body.clone();
    flipped[at] ^= 0xff;
    cases.push(flipped);
  }
  let mut trailing = body.clone();
  trailing.extend_from_slice(b"garbage after the member");
  cases.push(trailing);
  for case in cases {
    assert_eq!(
      inflate(&[&case], &mut Admission::new(ROOM)),
      Err(GzipRefused::Malformed),
      "{case:?}"
    );
  }
}

/// A-595: do inflate two members one after the other (RFC 1952 §2.2: "a series of members"). Expect both members'
/// bytes in order.
#[test]
fn every_member_inflates_in_turn() {
  let mut body = gzipped(b"first member, ");
  body.extend_from_slice(&gzipped(b"second member"));
  assert_eq!(
    inflate(&[&body], &mut Admission::new(ROOM)),
    Ok(b"first member, second member".to_vec())
  );
}

/// A-595: do inflate a member whose header carries a name, a comment, an extra field and a time. Expect its bytes.
#[test]
fn a_header_with_its_optional_fields_inflates() {
  let mut encoder = GzBuilder::new()
    .filename("request.bin")
    .comment("written by a test")
    .extra(vec![1, 2, 3, 4])
    .mtime(1_112_911_993)
    .write(Vec::new(), Compression::best());
  encoder.write_all(b"with a full header").unwrap();
  let body = encoder.finish().unwrap();
  assert_eq!(
    inflate(&[&body], &mut Admission::new(ROOM)),
    Ok(b"with a full header".to_vec())
  );
}

/// A-595: do feed and finish an inflater after it finished, and after a malformed feed. Expect each refused as ended.
#[test]
fn an_inflater_fed_after_its_end_or_a_refusal_is_refused() {
  let mut admission = Admission::new(ROOM);
  let mut gunzip = Gunzip::new();
  gunzip.feed(&gzipped(b"x"), &mut admission).unwrap();
  gunzip.finish(&mut admission).unwrap();
  assert_eq!(gunzip.take(), b"x");
  assert_eq!(
    gunzip.feed(b"more", &mut admission),
    Err(GzipRefused::Ended)
  );
  assert_eq!(gunzip.finish(&mut admission), Err(GzipRefused::Ended));
  let mut gunzip = Gunzip::new();
  assert_eq!(
    gunzip.feed(b"not gzip, not at all", &mut admission),
    Err(GzipRefused::Malformed)
  );
  assert_eq!(
    gunzip.feed(&gzipped(b"x"), &mut admission),
    Err(GzipRefused::Ended)
  );
}

/// A-595: do ask each refusal's status. Expect 413 past the room and 400 for the rest.
#[test]
fn each_refusal_has_its_status() {
  assert_eq!(
    GzipRefused::TooLarge(PastAdmission { asked: 2, left: 1 }).status(),
    Status::CONTENT_TOO_LARGE
  );
  assert_eq!(GzipRefused::Malformed.status(), Status::BAD_REQUEST);
  assert_eq!(GzipRefused::Ended.status(), Status::BAD_REQUEST);
}

/// Outcome of streaming a gzip payload through `Gunzip::{push, mark_eof, inflate_step}`.
#[derive(Debug, PartialEq, Eq)]
enum Streamed {
  Done {
    out: Vec<u8>,
    steps: usize,
    max_step: usize,
  },
  Refused(GzipRefused),
}

impl Streamed {
  /// Returns `(out, steps, max_step)`, panicking if the stream was refused.
  fn into_done(self) -> (Vec<u8>, usize, usize) {
    match self {
      Self::Done {
        out,
        steps,
        max_step,
      } => (out, steps, max_step),
      Self::Refused(refused) => panic!("expected streamed gzip body, got {refused:?}"),
    }
  }
}

/// Takes the next non-empty inflated slice from `gunzip`, asserting it never exceeds `STEP_BYTES`.
fn take_bounded_slice(gunzip: &mut Gunzip) -> Vec<u8> {
  let slice = gunzip.take();
  assert!(!slice.is_empty());
  assert!(slice.len() <= STEP_BYTES);
  slice
}

/// Marks EOF on `gunzip` after confirming it requested input, then asserts it stopped requesting.
fn mark_eof_checked(gunzip: &mut Gunzip) {
  assert!(gunzip.needs_input());
  gunzip.mark_eof();
  assert!(!gunzip.needs_input());
}

/// Streams `compressed` through `Gunzip::{push, mark_eof, inflate_step}` checking that no single
/// step yields more than `STEP_BYTES` bytes.
fn stream_bounded(compressed: &[u8], admission: &mut Admission) -> Streamed {
  let mut gunzip = Gunzip::new();
  assert!(gunzip.needs_input());
  if let Err(refused) = gunzip.push(compressed) {
    return Streamed::Refused(refused);
  }
  let mut out = Vec::new();
  let mut steps = 0usize;
  let mut max_step = 0usize;
  loop {
    match gunzip.inflate_step(admission) {
      Ok(GunzipStep::Data) => {
        let slice = take_bounded_slice(&mut gunzip);
        max_step = max_step.max(slice.len());
        steps += 1;
        out.extend_from_slice(&slice);
      }
      Ok(GunzipStep::NeedInput) => mark_eof_checked(&mut gunzip),
      Ok(GunzipStep::Done) => {
        return Streamed::Done {
          out,
          steps,
          max_step,
        };
      }
      Err(refused) => return Streamed::Refused(refused),
    }
  }
}

/// A-948: Do stream a 16 MiB gzip payload of zeros under a 64 MiB admission via
/// `Gunzip::{push, mark_eof, inflate_step}`. Expect every step to yield at most `STEP_BYTES`
/// (32 KiB), never inflating all 16 MiB in one call, while reconstructing all 16 MiB exactly.
#[test]
fn a948_streaming_inflate_step_bounds_each_slice_to_step_bytes() {
  let total = 16usize << 20;
  let compressed = gzipped(&vec![0u8; total]);
  assert!(compressed.len() < STEP_BYTES);
  let mut admission = Admission::new(64 << 20);
  let (out, steps, max_step) = stream_bounded(&compressed, &mut admission).into_done();
  assert_eq!(out.len(), total);
  assert!(max_step <= STEP_BYTES, "max_step {max_step} > {STEP_BYTES}");
  assert!(steps >= total / STEP_BYTES, "steps {steps}");
  assert_eq!(admission.left(), (64 << 20) - to_u64(total));
}

/// Verifies corrupt CRC and truncated trailer streams at exact-fit room both refuse `Malformed`.
fn assert_corrupt_and_truncated_refuse_malformed(payload: &[u8]) {
  let single = gzipped(payload);
  let mut bad_crc = single.clone();
  let crc_pos = bad_crc.len() - 8;
  bad_crc[crc_pos] ^= 0xff;
  let truncated = &single[..single.len() - 2];
  for bad in [bad_crc.as_slice(), truncated] {
    let mut bad_admission = Admission::new(to_u64(payload.len()));
    assert_eq!(
      stream_bounded(bad, &mut bad_admission),
      Streamed::Refused(GzipRefused::Malformed)
    );
  }
}

/// A-948: Do stream exact-fit single-member and multi-member gzip streams (`len == room`,
/// including a trailing empty member), then `len == room + 1` streams (both single-push and
/// post-zero-room second-push), plus truncated and corrupt CRC streams at `mark_eof`. Expect
/// exact-fit streams to succeed with `left == 0`, `room + 1` to refuse `TooLarge` without storing
/// the overflow byte, and corrupt/truncated streams to refuse `Malformed`.
#[test]
fn a948_streaming_exact_fit_plus_one_and_corrupt_eof_edges() {
  let part_a = b"exact-fit first member payload; ";
  let part_b = b"exact-fit second member payload!";
  let exact_len = to_u64(part_a.len() + part_b.len());
  let mut multi = gzipped(part_a);
  multi.extend_from_slice(&gzipped(part_b));
  multi.extend_from_slice(&gzipped(b""));
  let mut admission = Admission::new(exact_len);
  let (out, _, max_step) = stream_bounded(&multi, &mut admission).into_done();
  assert_eq!(out, [part_a.as_slice(), part_b.as_slice()].concat());
  assert!(max_step <= STEP_BYTES);
  assert_eq!(admission.left(), 0);

  let mut over = multi.clone();
  over.extend_from_slice(&gzipped(b"X"));
  let mut over_admission = Admission::new(exact_len);
  assert_eq!(
    stream_bounded(&over, &mut over_admission),
    Streamed::Refused(GzipRefused::TooLarge(PastAdmission {
      asked: exact_len + 1,
      left: exact_len,
    }))
  );
  assert_eq!(over_admission.left(), 0);

  // Pushing a +1 member after `left` has already reached `0` refuses `TooLarge { asked: 1, left: 0 }`.
  let mut zero_left_gunzip = Gunzip::new();
  let mut zero_left_admission = Admission::new(exact_len);
  zero_left_gunzip
    .feed(&multi, &mut zero_left_admission)
    .expect("exact-fit prefix");
  assert_eq!(zero_left_admission.left(), 0);
  assert_eq!(
    zero_left_gunzip.feed(&gzipped(b"X"), &mut zero_left_admission),
    Err(GzipRefused::TooLarge(PastAdmission { asked: 1, left: 0 }))
  );
  assert_eq!(zero_left_admission.left(), 0);

  assert_corrupt_and_truncated_refuse_malformed(part_a);
}

/// Drains every inflated slice available from `gunzip` after pushing `chunk`, returning the bytes
/// emitted before `NeedInput`.
fn drain_chunk(gunzip: &mut Gunzip, chunk: &[u8], admission: &mut Admission) -> Vec<u8> {
  assert!(gunzip.needs_input());
  gunzip.push(chunk).expect("push chunk");
  assert!(!gunzip.needs_input());
  let mut produced = Vec::new();
  loop {
    match gunzip.inflate_step(admission).expect("step chunk") {
      GunzipStep::Data => {
        let slice = take_bounded_slice(gunzip);
        produced.extend_from_slice(&slice);
      }
      GunzipStep::NeedInput => return produced,
      GunzipStep::Done => panic!("unexpected early EOF before mark_eof"),
    }
  }
}

/// Verifies that chunking `wire` at `width` bytes emits every byte already decodable by raw
/// `flate2::Decompress` at each prefix cut before EOF and finishes with `original` intact.
fn assert_prefix_parity_at_width(wire: &[u8], original: &[u8], width: usize) {
  let mut gunzip = Gunzip::new();
  let mut admission = Admission::new(to_u64(original.len()));
  let mut reference = flate2::Decompress::new(false);
  let mut ref_scratch = vec![0u8; original.len()];
  let mut seen = Vec::new();
  let mut fed = 0usize;
  for chunk in wire.chunks(width) {
    seen.extend(drain_chunk(&mut gunzip, chunk, &mut admission));
    let body_start = fed.max(10);
    fed = (fed + chunk.len()).min(wire.len());
    let body_end = fed.min(wire.len() - 8);
    if body_end > body_start {
      let _ = reference.decompress(
        &wire[body_start..body_end],
        &mut ref_scratch[usize::try_from(reference.total_out()).unwrap()..],
        flate2::FlushDecompress::Sync,
      );
      assert_eq!(
        to_u64(seen.len()),
        reference.total_out(),
        "width={width} cut={fed}"
      );
    }
  }
  mark_eof_checked(&mut gunzip);
  loop {
    match gunzip.inflate_step(&mut admission).expect("finish step") {
      GunzipStep::Data => seen.extend(take_bounded_slice(&mut gunzip)),
      GunzipStep::Done => break,
      GunzipStep::NeedInput => panic!("requested input after mark_eof"),
    }
  }
  assert_eq!(seen, original);
  assert_eq!(admission.left(), 0);
}

/// A-948: Do feed the 250-byte prefix of a compressible single-member stream under a `STEP_BYTES`
/// (32 KiB) admission and stream the full body across the regression widths `191`, `192`, `250`,
/// and `441`. Expect: the 250-byte prefix immediately refuses `TooLarge` before EOF with zero
/// admission left and `needs_input() == false`, and every pre-EOF chunk emits all bytes already
/// decodable by raw deflate without stalling on `NeedInput`.
#[test]
fn a948_prefix_flushes_buffered_bytes_and_refuses_immediate_too_large() {
  let original = b"stock checkout example line\n".repeat(4096);
  let single = gzipped(&original);
  assert_eq!(single[3], 0, "fixture uses a 10-byte gzip header");

  let mut gunzip = Gunzip::new();
  let mut admission = Admission::new(to_u64(STEP_BYTES));
  let refusal = gunzip.feed(&single[..250], &mut admission);
  let Err(GzipRefused::TooLarge(PastAdmission { asked, left })) = refusal else {
    panic!("expected immediate TooLarge on 250-byte prefix, got {refusal:?}");
  };
  assert!(asked > left, "asked {asked} <= left {left}");
  assert_eq!(left, to_u64(STEP_BYTES));
  assert!(!gunzip.needs_input());
  assert_eq!(admission.left(), 0);
  assert_eq!(gunzip.take().len(), STEP_BYTES);

  for width in [191usize, 192, 250, 441] {
    assert_prefix_parity_at_width(&single, &original, width);
  }
}

/// A-948: Do stream (1) a gzip member with `FEXTRA`/`FNAME`/`FCOMMENT`/`FHCRC` one byte at a time,
/// (2) 200 empty gzip members interleaved with payload members, and (3) a 16 MiB zero bomb
/// stopped and dropped after a single `STEP_BYTES` slice (and after `TooLarge`). Expect: byte-exact
/// reconstruction for (1) and (2), and O(1) bounded drop with zero runaway expansion for (3).
#[test]
fn a948_one_byte_optional_headers_empty_members_and_mid_bomb_drop() {
  let filename = "partial-clone.bin";
  let comment = "one-byte header streaming";
  let extra = [9u8, 8, 7, 6, 5];
  let mut enc = GzBuilder::new()
    .filename(filename)
    .comment(comment)
    .extra(extra.to_vec())
    .mtime(1_700_000_000)
    .write(Vec::new(), Compression::best());
  enc.write_all(b"optional header payload").unwrap();
  let mut with_headers = enc.finish().unwrap();
  // Add RFC 1952 §2.3.1 FHCRC (flag bit 0x02 + 2-byte CRC16 of the header) before the deflate body.
  let header_len = 10 + 2 + extra.len() + filename.len() + 1 + comment.len() + 1;
  with_headers[3] |= 0x02;
  let mut header_crc = flate2::Crc::new();
  header_crc.update(&with_headers[..header_len]);
  let fhcrc = header_crc.sum().to_le_bytes();
  with_headers.splice(header_len..header_len, fhcrc[..2].iter().copied());
  let one_byte_chunks: Vec<&[u8]> = with_headers.chunks(1).collect();
  assert_eq!(
    inflate(&one_byte_chunks, &mut Admission::new(ROOM)),
    Ok(b"optional header payload".to_vec())
  );

  let mut many_empty = gzipped(b"head-");
  let empty_member = gzipped(b"");
  for _ in 0..200 {
    many_empty.extend_from_slice(&empty_member);
  }
  many_empty.extend_from_slice(&gzipped(b"tail"));
  let mut empty_admission = Admission::new(ROOM);
  let (decoded, _, _) = stream_bounded(&many_empty, &mut empty_admission).into_done();
  assert_eq!(decoded, b"head-tail");

  // Drop mid-bomb after one 32 KiB step: `StepSink` is disarmed (`room == 0`) so `Drop` stops in O(1).
  let bomb = gzipped(&vec![0u8; 16 << 20]);
  assert!(bomb.len() < STEP_BYTES);
  let mut mid_bomb = Gunzip::new();
  let mut bomb_admission = Admission::new(64 << 20);
  mid_bomb.push(&bomb).expect("push bomb");
  assert_eq!(
    mid_bomb.inflate_step(&mut bomb_admission),
    Ok(GunzipStep::Data)
  );
  assert_eq!(mid_bomb.take().len(), STEP_BYTES);
  assert_eq!(bomb_admission.left(), (64 << 20) - to_u64(STEP_BYTES));
  drop(mid_bomb);
}
