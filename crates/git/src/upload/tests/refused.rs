//! Refusals, each answered in git's words (A-640 part 2; the module's **Refusals**), and hostile requests.

use super::{
  MAIN_REF, WholeObjects, WholePack, answer_of, answer_v2, command, naming, pkt, read_fetch,
  serving,
};
use crate::fixtures::{FETCH_CLONE_REQUEST, FETCH_HAVES_REQUEST};
use crate::http::Version;
use crate::negotiation;
use crate::object_name::ObjectFormat;
use crate::served::{self, FIRST, REFS, THIRD, id};
use crate::sideband::{self, Band};
use crate::store::NamedRef;
use crate::upload::{
  ABORT, Asked, PackPlan, PackRefused, PackSource, Refusal, Served, Written, serve,
};
use crate::v2::Line;
use crate::v2::fetch::{Event, Section, decode_response};
use crate::{Admission, PastAdmission};

/// Format: an id no object of the fixture has.
const UNKNOWN: &str = "1111111111111111111111111111111111111111";

/// The band-3 packet carrying `words`.
fn on_band_three(words: &[u8]) -> Vec<u8> {
  let mut bytes = Vec::new();
  sideband::write(Band::Error, words, &mut bytes);
  bytes
}

/// A-640 part 2 (`parse_want`, `packet_writer_error`): do want an object the repository lacks, plainly and under
/// `sideband-all`. Expect: `ERR upload-pack: not our ref <id>`, and the same words on band 3, git's.
#[test]
fn a_want_the_store_lacks_is_not_our_ref_plainly_or_on_band_three() {
  let fixture = served::served();
  let request = command("fetch", &[&naming("want", UNKNOWN), b"done"]);
  let (bytes, answer) = answer_v2(&fixture, &request);
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::Negotiation(negotiation::Refusal::NotOurs {
      id: id(UNKNOWN)
    }))
  );
  let words = format!("upload-pack: not our ref {UNKNOWN}");
  assert_eq!(bytes, pkt(&[b"ERR ", words.as_bytes()].concat()));
  let multiplexed = command(
    "fetch",
    &[b"sideband-all", &naming("want", UNKNOWN), b"done"],
  );
  let (bytes, _) = answer_v2(&fixture, &multiplexed);
  assert_eq!(bytes, on_band_three(words.as_bytes()));
}

/// A-640 part 2 (`parse_want_ref`; the document's rule on a ref wanted twice): do want a ref that does not exist, then
/// one ref twice. Expect: `ERR unknown ref refs/heads/nope`, git's words; then the second refused as sent twice.
#[test]
fn a_ref_wanted_by_name_must_exist_and_be_wanted_once() {
  let fixture = served::served();
  let unknown = command("fetch", &[b"want-ref refs/heads/nope", b"done"]);
  let (bytes, answer) = answer_v2(&fixture, &unknown);
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::UnknownRef {
      name: b"refs/heads/nope".to_vec()
    })
  );
  assert_eq!(bytes, pkt(b"ERR unknown ref refs/heads/nope"));
  let twice = command(
    "fetch",
    &[
      b"want-ref refs/heads/side",
      b"want-ref refs/heads/main",
      b"want-ref refs/heads/side",
      b"done",
    ],
  );
  let (_, answer) = answer_v2(&fixture, &twice);
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::WantRefTwice {
      name: b"refs/heads/side".to_vec()
    })
  );
}

/// A-640 part 2 (`process_deepen_not` through `expand_ref`): do cut at a name no ref has, then at `v1` where both a tag
/// and a branch are named so. Expect: git's "deepen-not is not a ref", then git's "ambiguous deepen-not".
#[test]
fn deepen_not_must_name_exactly_one_ref() {
  let mut fixture = served::served();
  let nowhere = command(
    "fetch",
    &[&naming("want", THIRD), b"deepen-not nowhere", b"done"],
  );
  let (bytes, answer) = answer_v2(&fixture, &nowhere);
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::DeepenNotRef {
      rev: b"nowhere".to_vec()
    })
  );
  assert_eq!(
    bytes,
    pkt(b"ERR git upload-pack: deepen-not is not a ref: deepen-not nowhere")
  );
  served::commit(
    &mut fixture.repository,
    &mut fixture.store,
    &[],
    &[(4, FIRST)],
  );
  let refs = [
    REFS[0],
    REFS[1],
    NamedRef {
      name: b"refs/heads/v1",
      green: 4,
    },
    REFS[2],
  ];
  let ambiguous = command(
    "fetch",
    &[&naming("want", THIRD), b"deepen-not v1", b"done"],
  );
  let (_, answer) = answer_of(
    &fixture,
    &refs,
    MAIN_REF,
    Version::V2,
    Asked::Request(&ambiguous),
  );
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::DeepenNotAmbiguous {
      rev: b"v1".to_vec()
    })
  );
}

/// A-640 part 2 and part 4: do send a filter git does not read; a `sparse:oid` filter whose name is a commit's; and one
/// within a combination. Expect: the first refused as an invalid spec; the second as git refuses a sparse blob that is
/// no blob, after the packfile section's header, its words on band 2 and git's band-3 words last; the third by the
/// negotiation, which serves `sparse:oid` alone.
#[test]
fn a_filter_git_does_not_read_is_refused_and_a_sparse_blob_that_is_no_blob_dies_as_git_dies() {
  let fixture = served::served();
  let nonsense = command(
    "fetch",
    &[&naming("want", THIRD), b"filter nonsense", b"done"],
  );
  let (bytes, answer) = answer_v2(&fixture, &nonsense);
  assert!(matches!(answer.refusal(), Some(Refusal::Filter(_))));
  assert_eq!(bytes, pkt(b"ERR upload-pack: invalid filter-spec"));
  let spec = format!("filter sparse:oid={THIRD}");
  let sparse = command("fetch", &[&naming("want", THIRD), spec.as_bytes(), b"done"]);
  let (bytes, answer) = answer_v2(&fixture, &sparse);
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::SparseData {
      id: crate::served::id(THIRD)
    })
  );
  let words = format!("\x02fatal: unable to parse sparse filter data in {THIRD}\n");
  let abort = b"\x03aborting due to possible repository corruption on the remote side.";
  assert_eq!(
    bytes,
    [pkt(b"packfile\n"), pkt(words.as_bytes()), pkt(abort)].concat()
  );
  let combined = command(
    "fetch",
    &[
      &naming("want", THIRD),
      b"filter combine:blob:none+sparse:oid=main:dir/file",
      b"done",
    ],
  );
  let (_, answer) = answer_v2(&fixture, &combined);
  assert!(
    matches!(
      answer.refusal(),
      Some(Refusal::Negotiation(negotiation::Refusal::Filter(_)))
    ),
    "{:?}",
    answer.refusal()
  );
}

/// A-745: the clone answered within 4 KiB is the same pack, every object of it, in more packets than answered whole.
fn assert_the_same_pack_within_4_kib(fixture: &served::Served) {
  let served = serving(fixture, &REFS, MAIN_REF);
  let (whole, answer) = answer_v2(fixture, FETCH_CLONE_REQUEST);
  assert_eq!(answer.refusal(), None);
  let mut source = WholeObjects::new(&fixture.objects);
  let mut admission = Admission::new(4096);
  let mut small = serve(
    &served,
    Version::V2,
    Asked::Request(FETCH_CLONE_REQUEST),
    &mut source,
    &mut admission,
  );
  let mut bytes = Vec::new();
  while small.write(&served, &mut source, &mut admission, &mut bytes, usize::MAX) == Written::More {
  }
  assert_eq!(small.refusal(), None);
  let (_, names) = read_fetch(&bytes, false, &fixture.objects);
  let (_, every) = read_fetch(&whole, false, &fixture.objects);
  assert_eq!(names, every, "the same pack within 4 KiB");
  assert!(
    bytes.len() > whole.len(),
    "in more packets: {} bytes against {}",
    bytes.len(),
    whole.len()
  );
}

/// A-640 part 2 (the request's admission bounds what the answer keeps): do answer the clone within admissions too
/// small for it. Expect: each refused as past its admission, in an `ERR` line; and the same request answered whole
/// with room enough. A-745 (§4.17.1 "A fetch's answer" rule 2: a request's room bounds a slice, never a repository): do
/// answer it within 4 KiB, which once fell short of the two whole packets the pack was framed through. Expect: the same
/// pack, every object of it, framed in packets a quarter of the room left at most, so more of them. A-745 (a request's
/// parsed lists are given back once its answer no longer needs them): the clone now answers within 384 bytes, where it
/// once needed more than 512, so the rooms too small for it are 0, 64 and 256.
#[test]
fn an_answer_past_its_admission_is_refused() {
  let fixture = served::served();
  let served = serving(&fixture, &REFS, MAIN_REF);
  for room in [0u64, 64, 256] {
    let mut source = WholeObjects::new(&fixture.objects);
    let mut admission = Admission::new(room);
    let mut answer = serve(
      &served,
      Version::V2,
      Asked::Request(FETCH_CLONE_REQUEST),
      &mut source,
      &mut admission,
    );
    assert!(
      matches!(
        answer.refusal(),
        Some(Refusal::PastAdmission(_) | Refusal::Wire(_) | Refusal::Negotiation(_))
      ),
      "room {room}: {:?}",
      answer.refusal()
    );
    let mut bytes = Vec::new();
    assert_eq!(
      answer.write(&served, &mut source, &mut admission, &mut bytes, usize::MAX),
      Written::End
    );
    assert!(
      bytes.get(4..).is_some_and(|data| data.starts_with(b"ERR ")),
      "room {room}"
    );
  }
  assert_the_same_pack_within_4_kib(&fixture);
}

/// A-640 part 2 (a flush alone; the served refs' order): do send a flush alone, then serve refs out of order. Expect:
/// nothing answered and the session's end; then a refusal naming the first ref out of place.
#[test]
fn a_flush_alone_ends_the_session_and_refs_must_be_in_order() {
  let fixture = served::served();
  let (bytes, answer) = answer_v2(&fixture, b"0000");
  assert!(bytes.is_empty() && answer.ends_session() && answer.refusal().is_none());
  let unordered = [REFS[1], REFS[0], REFS[2]];
  let (_, answer) = answer_of(
    &fixture,
    &unordered,
    MAIN_REF,
    Version::V2,
    Asked::Request(FETCH_CLONE_REQUEST),
  );
  assert_eq!(answer.refusal(), Some(&Refusal::Refs { at: 1 }));
}

/// A source that writes a whole-object pack until `before` of its bytes are written, then refuses with `refusal`.
struct Failing<'o> {
  /// The pack it writes until then.
  whole: WholeObjects<'o>,
  /// How many bytes it writes.
  before: usize,
  /// Its refusal.
  refusal: PackRefused,
}

impl PackSource for Failing<'_> {
  type Pack = WholePack;

  fn begin(
    &mut self,
    served: &Served<'_>,
    plan: &PackPlan<'_>,
    admission: &mut Admission,
  ) -> Result<WholePack, PackRefused> {
    self.whole.begin(served, plan, admission)
  }

  fn write(
    &mut self,
    served: &Served<'_>,
    pack: &mut WholePack,
    admission: &mut Admission,
    out: &mut Vec<u8>,
    room: usize,
  ) -> Result<bool, PackRefused> {
    if pack.1 >= self.before {
      return Err(self.refusal);
    }
    let room = room.min(self.before - pack.1);
    self.whole.write(served, pack, admission, out, room)
  }
}

/// A-640 part 2 (a pack that cannot be finished): do serve the clone from a source that refuses after 20 bytes, in
/// steps of 7 bytes. Expect: the 20 bytes on band 1, then git's band-3 words for a pack that could not be finished and
/// nothing after, and the source's refusal kept.
#[test]
fn a_pack_that_fails_midway_ends_with_gits_band_three_words() {
  let fixture = served::served();
  let served = serving(&fixture, &REFS, MAIN_REF);
  let past = PackRefused::PastAdmission(PastAdmission { asked: 1, left: 0 });
  let mut source = Failing {
    whole: WholeObjects::new(&fixture.objects),
    before: 20,
    refusal: past,
  };
  let mut admission = Admission::new(u64::MAX);
  let mut answer = serve(
    &served,
    Version::V2,
    Asked::Request(FETCH_CLONE_REQUEST),
    &mut source,
    &mut admission,
  );
  let mut bytes = Vec::new();
  while answer.write(&served, &mut source, &mut admission, &mut bytes, 7) == Written::More {}
  assert_eq!(answer.refusal(), Some(&Refusal::Pack(past)));
  assert!(bytes.ends_with(&on_band_three(ABORT)));
  let events = decode_response(
    &bytes,
    ObjectFormat::Sha1,
    false,
    &mut Admission::new(u64::MAX),
  )
  .unwrap();
  let packed: Vec<u8> = events
    .iter()
    .filter_map(|event| match event {
      Event::Pack(data) => Some(*data),
      _ => None,
    })
    .flatten()
    .copied()
    .collect();
  assert_eq!(packed.len(), 20);
  let others: Vec<&Event<'_>> = events
    .iter()
    .filter(|event| !matches!(event, Event::Pack(_)))
    .collect();
  assert_eq!(
    others,
    [
      &Event::Header(Line::lf(Section::Packfile)),
      &Event::Error(ABORT)
    ]
  );
}

/// A source that works without writing on every other call, as A-639's stream does while it counts the pack, and
/// otherwise writes a whole-object pack.
struct Pausing<'o> {
  /// The pack it writes.
  whole: WholeObjects<'o>,
  /// Whether its next call only works.
  pause: bool,
}

impl PackSource for Pausing<'_> {
  type Pack = WholePack;

  fn begin(
    &mut self,
    served: &Served<'_>,
    plan: &PackPlan<'_>,
    admission: &mut Admission,
  ) -> Result<WholePack, PackRefused> {
    self.whole.begin(served, plan, admission)
  }

  fn write(
    &mut self,
    served: &Served<'_>,
    pack: &mut WholePack,
    admission: &mut Admission,
    out: &mut Vec<u8>,
    room: usize,
  ) -> Result<bool, PackRefused> {
    self.pause = !self.pause;
    if self.pause {
      return Ok(true);
    }
    self.whole.write(served, pack, admission, out, room)
  }
}

/// A-640 part 3 (a source's call may work and write nothing yet): do serve the clone from a source that writes on every
/// other call, in steps of one byte, so a call that writes nothing has a step to itself (a step calls its source once,
/// and only when everything framed is written). Expect: the same answer as a source that always writes, and steps that
/// wrote nothing yet asked for more.
#[test]
fn a_source_that_works_without_writing_ends_the_step_and_is_asked_again() {
  let fixture = served::served();
  let (whole, _) = answer_v2(&fixture, FETCH_CLONE_REQUEST);
  let served = serving(&fixture, &REFS, MAIN_REF);
  let mut source = Pausing {
    whole: WholeObjects::new(&fixture.objects),
    pause: false,
  };
  let mut admission = Admission::new(u64::MAX);
  let mut answer = serve(
    &served,
    Version::V2,
    Asked::Request(FETCH_CLONE_REQUEST),
    &mut source,
    &mut admission,
  );
  let mut bytes = Vec::new();
  let mut empty = 0;
  loop {
    let before = bytes.len();
    let written = answer.write(&served, &mut source, &mut admission, &mut bytes, 1);
    if written == Written::End {
      break;
    }
    if bytes.len() == before {
      empty += 1;
    }
  }
  assert_eq!(bytes, whole);
  assert!(empty > 0 && answer.refusal().is_none());
}

/// A-640 part 2 (hostile input, §4.9): do send every cut of git's fetch request and every one of its bits flipped.
/// Expect: every answer written to its end without a panic; a cut or flipped request refused in an `ERR` line or
/// answered; and both outcomes met, so neither path is vacuous.
#[test]
fn every_cut_and_flip_of_a_request_is_refused_or_answered_whole() {
  let fixture = served::served();
  let served = serving(&fixture, &REFS, MAIN_REF);
  let mut requests: Vec<Vec<u8>> = (0..FETCH_HAVES_REQUEST.len())
    .map(|cut| FETCH_HAVES_REQUEST[..cut].to_vec())
    .collect();
  for bit in 0..FETCH_HAVES_REQUEST.len() * 8 {
    let mut flipped = FETCH_HAVES_REQUEST.to_vec();
    flipped[bit / 8] ^= 1 << (bit % 8);
    requests.push(flipped);
  }
  let (mut refused, mut answered) = (0, 0);
  for request in &requests {
    let mut source = WholeObjects::new(&fixture.objects);
    let mut admission = Admission::new(1 << 20);
    let mut answer = serve(
      &served,
      Version::V2,
      Asked::Request(request),
      &mut source,
      &mut admission,
    );
    let mut bytes = Vec::new();
    assert_eq!(
      answer.write(&served, &mut source, &mut admission, &mut bytes, usize::MAX),
      Written::End
    );
    match answer.refusal() {
      Some(_) => refused += 1,
      None => answered += 1,
    }
  }
  assert!(
    refused > 0 && answered > 0,
    "refused {refused}, answered {answered}"
  );
}

/// Verifies `object-info` with `attrs` returns `expected_first` for visible `FIRST` and unknown
/// (`<oid> `) for hidden `THIRD`.
fn assert_object_info_hides_hidden(
  fixture: &served::Served,
  visible: &[NamedRef<'_>],
  attrs: &[&[u8]],
  expected_first: &str,
) {
  let oid_third = naming("oid", THIRD);
  let oid_first = naming("oid", FIRST);
  let mut args: Vec<&[u8]> = attrs.to_vec();
  args.push(&oid_third);
  args.push(&oid_first);
  let info = command("object-info", &args);
  let (bytes, answer) = answer_of(
    fixture,
    visible,
    b"refs/heads/side",
    Version::V2,
    Asked::Request(&info),
  );
  let text = String::from_utf8_lossy(&bytes);
  assert_eq!(
    (
      answer.refusal(),
      text.contains(&format!("{FIRST} {expected_first}")),
      text.contains(&format!("002d{THIRD} ")),
    ),
    (None, true, true),
    "attrs={attrs:?}: {text}"
  );
}

/// §4.17.2 "Access" (hidden-ref reachability in upload-pack v2, v0, and object-info): hide `refs/heads/main` (whose
/// tip is `THIRD`) while keeping `refs/heads/side` (`FIRST`) and `refs/tags/v1` (`SECOND`) visible. Expect: `THIRD`
/// is refused `NotOurs` in both v2 and v0 fetch and omitted from `object-info`, while `SECOND` (reachable from the
/// visible tag `refs/tags/v1`) is still served.
#[test]
fn objects_only_reachable_from_hidden_refs_are_refused_in_v2_v0_and_object_info() {
  let fixture = served::served();
  let visible = [REFS[1], REFS[2]];
  // Protocol v2 fetch wanting `THIRD` (only reachable from hidden `main`) -> NotOurs.
  let v2_hidden = command("fetch", &[&naming("want", THIRD), b"done"]);
  let (_, answer) = answer_of(
    &fixture,
    &visible,
    b"refs/heads/side",
    Version::V2,
    Asked::Request(&v2_hidden),
  );
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::Negotiation(negotiation::Refusal::NotOurs {
      id: id(THIRD),
    }))
  );
  // Protocol v2 fetch wanting `SECOND` (reachable from visible `refs/tags/v1`) -> served!
  let v2_visible = command("fetch", &[&naming("want", crate::served::SECOND), b"done"]);
  let (_, answer) = answer_of(
    &fixture,
    &visible,
    b"refs/heads/side",
    Version::V2,
    Asked::Request(&v2_visible),
  );
  assert_eq!(answer.refusal(), None);
  // Protocol v0 fetch wanting `THIRD` -> NotOurs.
  let v0_hidden = [
    pkt(format!("want {THIRD} side-band-64k\n").as_bytes()),
    b"0000".to_vec(),
    pkt(b"done\n"),
  ]
  .concat();
  let (_, answer) = answer_of(
    &fixture,
    &visible,
    b"refs/heads/side",
    Version::V0,
    Asked::Request(&v0_hidden),
  );
  assert_eq!(
    answer.refusal(),
    Some(&Refusal::Negotiation(negotiation::Refusal::NotOurs {
      id: id(THIRD),
    }))
  );
  // Protocol v2 `object-info` across `size`, `type`, and `size`+`type` (stock Git 2.56.1 default).
  assert_object_info_hides_hidden(&fixture, &visible, &[b"size"], "152");
  assert_object_info_hides_hidden(&fixture, &visible, &[b"type"], "commit");
  assert_object_info_hides_hidden(&fixture, &visible, &[b"size", b"type"], "152 commit");
}

/// A test clock that steps one nanosecond per reading.
struct TestTicks(u64);

impl crate::store::learn::Clock for TestTicks {
  fn now_ns(&mut self) -> u64 {
    self.0 += 1;
    self.0
  }
}

/// Shape: fixed test exchange rates (one nanosecond per byte) for deferred visibility tests.
const TEST_EXCHANGE: crate::store::learn::Exchange = crate::store::learn::Exchange {
  ns: 1,
  bytes: 1,
  rates: crate::store::learn::Rates {
    deflate_ns_per_kib: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
    deflate_saved_per_mille: [500; 10],
    search_ns_per_kib: 1,
  },
};

/// Encodes `objects` as a raw pack v2 and returns `(pack_bytes, entry_offsets)`.
fn encode_whole_pack(objects: &[(crate::object_name::Kind, Vec<u8>)]) -> (Vec<u8>, Vec<u64>) {
  use std::io::Write as _;
  let mut pack = crate::pack::SIGNATURE.to_vec();
  pack.extend_from_slice(&2u32.to_be_bytes());
  pack.extend_from_slice(&u32::try_from(objects.len()).unwrap().to_be_bytes());
  let mut offsets = Vec::with_capacity(objects.len());
  for (kind, content) in objects {
    let offset = u64::try_from(pack.len()).unwrap();
    offsets.push(offset);
    let header = crate::entry::Header {
      representation: crate::entry::Representation::Whole(*kind),
      size: u64::try_from(content.len()).unwrap(),
    };
    crate::entry::write(header, offset, &mut pack).unwrap();
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(content).unwrap();
    pack.extend_from_slice(&enc.finish().unwrap());
  }
  let sum = crate::pack::checksum_of(ObjectFormat::Sha1, &pack).unwrap();
  pack.extend_from_slice(sum.as_bytes());
  (pack, offsets)
}

/// Builds a blob, single-entry tree, and commit on top of `parent`.
fn push_commit_objects(
  objects: &mut Vec<(crate::object_name::Kind, Vec<u8>)>,
  blob: Vec<u8>,
  entry_name: &[u8],
  parent: Option<crate::object_name::ObjectId>,
  stamp: usize,
  message: &str,
) -> (crate::object_name::ObjectId, crate::object_name::ObjectId) {
  let blob_id =
    crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Blob, &blob).unwrap();
  let mut tree = [b"100644 ", entry_name, b"\0"].concat();
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id =
    crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Tree, &tree).unwrap();
  let parent_line = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
  let commit = format!(
    "tree {tree_id}\n{parent_line}author A <a@example.com> {stamp} +0000\n\
     committer A <a@example.com> {stamp} +0000\n\n{message}\n"
  )
  .into_bytes();
  let commit_id = crate::object_name::name_of(
    ObjectFormat::Sha1,
    crate::object_name::Kind::Commit,
    &commit,
  )
  .unwrap();
  objects.push((crate::object_name::Kind::Blob, blob));
  objects.push((crate::object_name::Kind::Tree, tree));
  objects.push((crate::object_name::Kind::Commit, commit));
  (blob_id, commit_id)
}

/// Builds a fresh pushed pack holding a 12-commit visible branch (green 1) and a hidden branch
/// (green 2) WITHOUT deriving reach sets, returning `(repo, store, pack, visible_blobs, hidden_blob)`.
fn deferred_hidden_pack_repo() -> (
  crate::store::Repository,
  slates_vcs::ContentStore,
  Vec<u8>,
  Vec<crate::object_name::ObjectId>,
  crate::object_name::ObjectId,
) {
  use core::convert::Infallible;
  let mut objects = Vec::new();
  let mut visible_blobs = Vec::new();
  let mut parent = None;
  for step in 0..12usize {
    let (blob_id, commit_id) = push_commit_objects(
      &mut objects,
      format!("deferred-visible-blob-{step}\n").into_bytes(),
      b"f",
      parent,
      1_700_000_000 + step,
      &format!("c{step}"),
    );
    parent = Some(commit_id);
    visible_blobs.push(blob_id);
  }
  let (hidden_blob_id, hidden_commit_id) = push_commit_objects(
    &mut objects,
    b"deferred-hidden-only-blob\n".to_vec(),
    b"secret",
    None,
    1_700_000_099,
    "hidden",
  );
  let (pack, offsets) = encode_whole_pack(&objects);
  let mut store = slates_vcs::ContentStore::new(1 << 24, 1 << 12).unwrap();
  let mut repo = crate::store::Repository::new(ObjectFormat::Sha1);
  let naming = crate::store::GitNaming {
    format: ObjectFormat::Sha1,
  };
  let mut push = crate::store::Push::new(ObjectFormat::Sha1);
  push.extend_pack(&mut store, &pack).unwrap();
  for ((kind, content), offset) in objects.iter().zip(offsets) {
    let incoming = crate::store::Incoming {
      kind: *kind,
      content,
      claimed: None,
      depth: 0,
    };
    push
      .admit_placed::<_, Infallible>(&store, &naming, (incoming, offset))
      .unwrap();
  }
  repo.seal(&store, &mut push).unwrap();
  repo.stage(&mut store, &mut push).unwrap();
  let vis_mv = repo.admit(&store, &push, 1, parent).unwrap();
  let hid_mv = repo
    .admit(&store, &push, 2, Some(hidden_commit_id))
    .unwrap();
  repo
    .commit(&mut store, &mut push, &[vis_mv, hid_mv])
    .unwrap();
  push.abandon(&mut store).unwrap();
  (repo, store, pack, visible_blobs, hidden_blob_id)
}

/// Runs `serve` and `serve_in_turns` (stepped one unit per call) on `served` with `request` and
/// asserts identical wire output and refusal.
fn assert_deferred_visibility_parity(
  served: &Served<'_>,
  version: Version,
  request: &[u8],
  expected_refusal: Option<Refusal>,
) {
  let mut clock_a = TestTicks(0);
  let mut packs_a = crate::upload::Fragments {
    clock: &mut clock_a,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut adm_a = Admission::new(u64::MAX);
  let mut whole = serve(
    served,
    version,
    Asked::Request(request),
    &mut packs_a,
    &mut adm_a,
  );
  let mut bytes_a = Vec::new();
  while whole.write(served, &mut packs_a, &mut adm_a, &mut bytes_a, 65_536) == Written::More {}
  let mut clock_b = TestTicks(0);
  let mut packs_b = crate::upload::Fragments {
    clock: &mut clock_b,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut adm_b = Admission::new(u64::MAX);
  let mut stepped = crate::upload::serve_in_turns(
    served,
    version,
    Asked::Request(request),
    &mut packs_b,
    &mut adm_b,
  );
  let mut bytes_b = Vec::new();
  let mut turns = 0usize;
  while stepped.write_within(
    served,
    &mut packs_b,
    &mut adm_b,
    &mut bytes_b,
    65_536,
    &mut || true,
  ) == Written::More
  {
    turns += 1;
  }
  assert_eq!(bytes_b, bytes_a, "serve_in_turns must match serve");
  assert_eq!(whole.refusal(), expected_refusal.as_ref());
  assert_eq!(stepped.refusal(), expected_refusal.as_ref());
  assert!(
    turns > 1,
    "non-vacuity: deferred visibility stepped in turns"
  );
}

/// Evicts all windows of `pack` and verifies `WantVisibility` pauses in place and resumes via
/// `resume_away` without restarting the request.
fn assert_deferred_visibility_resumes_let_go_windows(
  repo: &mut crate::store::Repository,
  store: &mut slates_vcs::ContentStore,
  pack: &[u8],
  visible_refs: &[NamedRef<'_>],
  request: &[u8],
) {
  for window in pack.chunks(1 << 12).map(slates_vcs::ContentId::of) {
    assert!(store.mark_landed(&window));
    store.let_go_landed(&window, None).unwrap();
  }
  repo.let_go_recent(store);
  let mut clock = TestTicks(0);
  let mut packs = crate::upload::Fragments {
    clock: &mut clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut admission = Admission::new(u64::MAX);
  let served_evicted = Served {
    repository: repo,
    store,
    refs: visible_refs,
    head: b"refs/heads/main",
  };
  let mut answer = crate::upload::serve_in_turns(
    &served_evicted,
    Version::V2,
    Asked::Request(request),
    &mut packs,
    &mut admission,
  )
  .holding();
  let mut out = Vec::new();
  let mut resumed = 0usize;
  loop {
    let served_now = Served {
      repository: repo,
      store,
      refs: visible_refs,
      head: b"refs/heads/main",
    };
    let written = answer.write_within(
      &served_now,
      &mut packs,
      &mut admission,
      &mut out,
      65_536,
      &mut || true,
    );
    if let Some(waited) = answer.held_away() {
      let (window, start, len) = store
        .away_window(&waited.pack, waited.len, waited.offset)
        .expect("waited window let go");
      let from = usize::try_from(start).unwrap();
      let to = from + usize::try_from(len).unwrap();
      store.bring_back(&window, &pack[from..to]).unwrap();
      assert!(
        answer.resume_away(),
        "deferred visibility must pause and resume in place without restarting"
      );
      resumed += 1;
      continue;
    }
    if written == Written::End {
      break;
    }
  }
  assert!(
    resumed > 0,
    "non-vacuity: evicted pack triggered resume_away"
  );
  assert_eq!(answer.refusal(), None);
}

/// §4.17.2 "Access" & A-958 (cooperatively-sliced `WantVisibility` with hidden ref, deferred reach
/// sets, exact refusal order, v2/v0 parity, and let-go pack window pause-in-place resume).
#[test]
fn deferred_want_visibility_verifies_many_blobs_in_turns_and_pauses_on_let_go_windows() {
  let (mut repo, mut store, pack, visible_blobs, hidden_blob) = deferred_hidden_pack_repo();
  let visible_refs = [NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];
  let served = Served {
    repository: &repo,
    store: &store,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let v2_args: Vec<Vec<u8>> = visible_blobs
    .iter()
    .map(|oid| format!("want {oid}").into_bytes())
    .chain([b"filter blob:none".to_vec(), b"done".to_vec()])
    .collect();
  let v2_refs: Vec<&[u8]> = v2_args.iter().map(Vec::as_slice).collect();
  let v2_visible = command("fetch", &v2_refs);
  assert_deferred_visibility_parity(&served, Version::V2, &v2_visible, None);
  let missing = id(UNKNOWN);
  let v2_precedence = command(
    "fetch",
    &[
      format!("want {}", visible_blobs[0]).as_bytes(),
      format!("want {hidden_blob}").as_bytes(),
      format!("want {missing}").as_bytes(),
      b"done",
    ],
  );
  assert_deferred_visibility_parity(
    &served,
    Version::V2,
    &v2_precedence,
    Some(Refusal::Negotiation(negotiation::Refusal::NotOurs {
      id: hidden_blob,
    })),
  );
  let mut v0_visible = Vec::new();
  for (idx, oid) in visible_blobs.iter().enumerate() {
    let line = if idx == 0 {
      format!("want {oid} side-band-64k\n")
    } else {
      format!("want {oid}\n")
    };
    v0_visible.extend(pkt(line.as_bytes()));
  }
  v0_visible.extend_from_slice(b"0000");
  v0_visible.extend(pkt(b"done\n"));
  assert_deferred_visibility_parity(&served, Version::V0, &v0_visible, None);
  let v0_hidden = [
    pkt(format!("want {} side-band-64k\n", visible_blobs[0]).as_bytes()),
    pkt(format!("want {hidden_blob}\n").as_bytes()),
    b"0000".to_vec(),
    pkt(b"done\n"),
  ]
  .concat();
  assert_deferred_visibility_parity(
    &served,
    Version::V0,
    &v0_hidden,
    Some(Refusal::Negotiation(negotiation::Refusal::NotOurs {
      id: hidden_blob,
    })),
  );
  assert_deferred_visibility_resumes_let_go_windows(
    &mut repo,
    &mut store,
    &pack,
    &visible_refs,
    &v2_visible,
  );
}

/// Builds a repository whose visible branch (`green = 1`) has `commits` commits (one blob each)
/// and a hidden branch (`green = 2`), with reach sets deferred (not derived).
fn deferred_line_repo(
  commits: usize,
) -> (
  crate::store::Repository,
  slates_vcs::ContentStore,
  Vec<crate::object_name::ObjectId>,
) {
  use core::convert::Infallible;
  let mut objects = Vec::new();
  let mut visible_blobs = Vec::new();
  let mut parent = None;
  for step in 0..commits {
    let (blob_id, commit_id) = push_commit_objects(
      &mut objects,
      format!("review-visible-blob-{step}\n").into_bytes(),
      b"f",
      parent,
      1_700_000_000 + step,
      &format!("c{step}"),
    );
    parent = Some(commit_id);
    visible_blobs.push(blob_id);
  }
  let (_, hidden_commit_id) = push_commit_objects(
    &mut objects,
    b"review-hidden-only-blob\n".to_vec(),
    b"secret",
    None,
    1_600_000_000,
    "hidden",
  );
  let (pack, offsets) = encode_whole_pack(&objects);
  let mut store = slates_vcs::ContentStore::new(1 << 26, 1 << 12).unwrap();
  let mut repo = crate::store::Repository::new(ObjectFormat::Sha1);
  let naming = crate::store::GitNaming {
    format: ObjectFormat::Sha1,
  };
  let mut push = crate::store::Push::new(ObjectFormat::Sha1);
  push.extend_pack(&mut store, &pack).unwrap();
  for ((kind, content), offset) in objects.iter().zip(offsets) {
    let incoming = crate::store::Incoming {
      kind: *kind,
      content,
      claimed: None,
      depth: 0,
    };
    push
      .admit_placed::<_, Infallible>(&store, &naming, (incoming, offset))
      .unwrap();
  }
  repo.seal(&store, &mut push).unwrap();
  repo.stage(&mut store, &mut push).unwrap();
  let vis_mv = repo.admit(&store, &push, 1, parent).unwrap();
  let hid_mv = repo
    .admit(&store, &push, 2, Some(hidden_commit_id))
    .unwrap();
  repo
    .commit(&mut store, &mut push, &[vis_mv, hid_mv])
    .unwrap();
  push.abandon(&mut store).unwrap();
  (repo, store, visible_blobs)
}

/// `PackSource` wrapper that records deterministic [`crate::store::PositionCounts`] across every
/// cooperative step.
struct CountingPacks<P> {
  inner: P,
  total_lookups: u64,
  total_hits: u64,
  max_step_resolutions: u64,
  read_cache_budget_most: u64,
  read_cache_widened: u64,
  read_cache_refused: u64,
}

impl<P> CountingPacks<P> {
  /// Wraps `inner` with zeroed position and read-cache counters.
  fn new(inner: P) -> Self {
    Self {
      inner,
      total_lookups: 0,
      total_hits: 0,
      max_step_resolutions: 0,
      read_cache_budget_most: 0,
      read_cache_widened: 0,
      read_cache_refused: 0,
    }
  }
}

impl<P: PackSource> PackSource for CountingPacks<P> {
  type Pack = P::Pack;

  fn begin(
    &mut self,
    served: &Served<'_>,
    plan: &PackPlan<'_>,
    admission: &mut Admission,
  ) -> Result<Self::Pack, PackRefused> {
    self.inner.begin(served, plan, admission)
  }

  fn write(
    &mut self,
    served: &Served<'_>,
    pack: &mut Self::Pack,
    admission: &mut Admission,
    out: &mut Vec<u8>,
    room: usize,
  ) -> Result<bool, PackRefused> {
    self.inner.write(served, pack, admission, out, room)
  }

  fn chose(&mut self, counts: crate::store::PositionCounts) {
    let step_resolutions = counts.lookups.saturating_add(counts.hits);
    self.total_lookups = self.total_lookups.saturating_add(counts.lookups);
    self.total_hits = self.total_hits.saturating_add(counts.hits);
    self.max_step_resolutions = self.max_step_resolutions.max(step_resolutions);
    self.read_cache_budget_most = self
      .read_cache_budget_most
      .max(counts.read_cache_budget_most);
    self.read_cache_widened = self
      .read_cache_widened
      .saturating_add(counts.read_cache_widened);
    self.read_cache_refused = self
      .read_cache_refused
      .saturating_add(counts.read_cache_refused);
    self.inner.chose(counts);
  }
}

/// Deterministic work counters captured while stepping `serve_in_turns` + `write_within`.
struct TurnWork {
  calls: usize,
  total_resolutions: u64,
  max_step_resolutions: u64,
  read_cache_widened: u64,
  answered_ok: bool,
  output_bytes: usize,
}

/// Runs `serve_in_turns` + `write_within` with a spent-at-once quantum, returning deterministic
/// work and lookup counts without depending on wall-clock scheduling.
fn count_turn_work(served: &Served<'_>, request: &[u8]) -> TurnWork {
  let mut clock = TestTicks(0);
  let mut packs = CountingPacks::new(crate::upload::Fragments {
    clock: &mut clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  });
  let mut admission = Admission::new(u64::MAX);
  let mut answer = crate::upload::serve_in_turns(
    served,
    Version::V2,
    Asked::Request(request),
    &mut packs,
    &mut admission,
  );
  let mut calls = 1usize;
  let mut out = Vec::new();
  loop {
    let written = answer.write_within(
      served,
      &mut packs,
      &mut admission,
      &mut out,
      65_536,
      &mut || true,
    );
    calls += 1;
    if written == Written::End {
      break;
    }
  }
  TurnWork {
    calls,
    total_resolutions: packs.total_lookups.saturating_add(packs.total_hits),
    max_step_resolutions: packs.max_step_resolutions,
    read_cache_widened: packs.read_cache_widened,
    answered_ok: answer.refusal().is_none(),
    output_bytes: out.len(),
  }
}

/// Measures `object-info` and `fetch` cooperative work on a `commits`-long deferred line
/// repository and asserts per-size slicing, O(1) per-step resolution, and zero read-cache widening.
fn measure_deferred_line_work(commits: usize) -> (TurnWork, TurnWork) {
  let (repo, store, blobs) = deferred_line_repo(commits);
  let visible_refs = [NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];
  let served = Served {
    repository: &repo,
    store: &store,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let info_args: Vec<Vec<u8>> = core::iter::once(b"size".to_vec())
    .chain(blobs.iter().map(|oid| format!("oid {oid}").into_bytes()))
    .collect();
  let info_refs: Vec<&[u8]> = info_args.iter().map(Vec::as_slice).collect();
  let info = command("object-info", &info_refs);
  let fetch_args: Vec<Vec<u8>> = blobs
    .iter()
    .map(|oid| format!("want {oid}").into_bytes())
    .chain([b"filter blob:none".to_vec(), b"done".to_vec()])
    .collect();
  let fetch_refs: Vec<&[u8]> = fetch_args.iter().map(Vec::as_slice).collect();
  let fetch = command("fetch", &fetch_refs);
  let oi = count_turn_work(&served, &info);
  let fe = count_turn_work(&served, &fetch);
  assert!(oi.answered_ok && fe.answered_ok && oi.output_bytes > 0 && fe.output_bytes > 0);
  assert!(oi.calls > commits && fe.calls > commits);
  assert!(oi.max_step_resolutions <= 1);
  assert!(oi.total_resolutions >= commits as u64);
  assert_eq!((oi.read_cache_widened, fe.read_cache_widened), (0, 0));
  (oi, fe)
}

/// §4.17.2 "Access" & A-958 (protocol v2 `object-info` cooperative slicing complexity gate): do
/// ask `object-info` and `fetch` for every visible blob across deferred histories of 150, 300, and
/// 600 commits with a hidden branch present, stepping `serve_in_turns`/`write_within` one unit per
/// call. Expect: `object-info` slices cooperatively (`calls > commits`), resolves at most one tree
/// entry per verification step (`max_step_resolutions <= 1`), does zero read-cache widenings, and
/// total index/cache resolutions scale linearly (`<= 5x` for 4x history, never quadratic ~16x).
#[test]
fn deferred_object_info_visibility_slices_cooperatively_without_quadratic_blowup() {
  let runs: Vec<(TurnWork, TurnWork)> = [150usize, 300, 600]
    .into_iter()
    .map(measure_deferred_line_work)
    .collect();
  assert!(
    runs[2].0.total_resolutions <= runs[0].0.total_resolutions.saturating_mul(5),
    "object-info tree-entry resolutions must scale linearly (150->{}, 600->{})",
    runs[0].0.total_resolutions,
    runs[2].0.total_resolutions,
  );
  assert!(
    runs[2].1.total_resolutions <= runs[0].1.total_resolutions.saturating_mul(5),
    "fetch tree-entry resolutions must scale linearly (150->{}, 600->{})",
    runs[0].1.total_resolutions,
    runs[2].1.total_resolutions,
  );
  assert!(
    runs[2].0.calls <= runs[0].0.calls.saturating_mul(5),
    "object-info turn count must scale linearly (150->{}, 600->{})",
    runs[0].0.calls,
    runs[2].0.calls,
  );
}

/// Builds a multi-commit deferred repository with `files_per_tree` entries per tree and learned
/// delta depth `depth`, returning `(repo, store, step_blobs)`.
fn deferred_multi_entry_repo(
  commits: usize,
  files_per_tree: usize,
  depth: u64,
) -> (
  crate::store::Repository,
  slates_vcs::ContentStore,
  Vec<crate::object_name::ObjectId>,
) {
  use core::convert::Infallible;
  let mut objects = Vec::new();
  let mut filler = Vec::with_capacity(files_per_tree.saturating_sub(1));
  for idx in 0..files_per_tree.saturating_sub(1) {
    let content = format!("filler-blob-{idx:04}\n").into_bytes();
    let blob_id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Blob, &content)
        .unwrap();
    objects.push((crate::object_name::Kind::Blob, content));
    filler.push((format!("f{idx:04}.txt"), blob_id));
  }
  let mut parent = None;
  let mut step_blobs = Vec::with_capacity(commits);
  for step in 0..commits {
    let blob = format!("step-blob-{step:04}\n").into_bytes();
    let blob_id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Blob, &blob)
        .unwrap();
    step_blobs.push(blob_id);
    objects.push((crate::object_name::Kind::Blob, blob));
    let mut tree = Vec::new();
    for (name, id) in &filler {
      tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
      tree.extend_from_slice(id.as_bytes());
    }
    tree.extend_from_slice(b"100644 z_step.txt\0");
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Tree, &tree)
        .unwrap();
    objects.push((crate::object_name::Kind::Tree, tree));
    let parent_line = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
    let stamp = 1_700_000_000 + step;
    let commit = format!(
      "tree {tree_id}\n{parent_line}author A <a@example.com> {stamp} +0000\n\
       committer A <a@example.com> {stamp} +0000\n\nc{step}\n"
    )
    .into_bytes();
    let commit_id = crate::object_name::name_of(
      ObjectFormat::Sha1,
      crate::object_name::Kind::Commit,
      &commit,
    )
    .unwrap();
    objects.push((crate::object_name::Kind::Commit, commit));
    parent = Some(commit_id);
  }
  let (_, hidden_commit_id) = push_commit_objects(
    &mut objects,
    b"secret-multi-entry-blob\n".to_vec(),
    b"secret",
    None,
    1_600_000_000,
    "hidden",
  );
  let (pack, offsets) = encode_whole_pack(&objects);
  let mut store = slates_vcs::ContentStore::new(1 << 26, 1 << 12).unwrap();
  let mut repo = crate::store::Repository::new(ObjectFormat::Sha1);
  let naming = crate::store::GitNaming {
    format: ObjectFormat::Sha1,
  };
  let mut push = crate::store::Push::new(ObjectFormat::Sha1);
  push.extend_pack(&mut store, &pack).unwrap();
  for ((kind, content), offset) in objects.iter().zip(offsets) {
    let incoming = crate::store::Incoming {
      kind: *kind,
      content,
      claimed: None,
      depth,
    };
    push
      .admit_placed::<_, Infallible>(&store, &naming, (incoming, offset))
      .unwrap();
  }
  repo.seal(&store, &mut push).unwrap();
  repo.stage(&mut store, &mut push).unwrap();
  let vis_mv = repo.admit(&store, &push, 1, parent).unwrap();
  let hid_mv = repo
    .admit(&store, &push, 2, Some(hidden_commit_id))
    .unwrap();
  repo
    .commit(&mut store, &mut push, &[vis_mv, hid_mv])
    .unwrap();
  push.abandon(&mut store).unwrap();
  (repo, store, step_blobs)
}

/// Drives `serve_in_turns` under `budget` with [`CountingPacks`], returning `(refusal, out_len,
/// admission_left, packs)`.
fn run_budgeted_turns<'a>(
  served: &Served<'_>,
  request: &[u8],
  budget: u64,
  clock: &'a mut TestTicks,
) -> (
  Option<Refusal>,
  usize,
  u64,
  CountingPacks<crate::upload::Fragments<'a>>,
) {
  let mut packs = CountingPacks::new(crate::upload::Fragments {
    clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  });
  let mut admission = Admission::new(budget);
  let mut answer = crate::upload::serve_in_turns(
    served,
    Version::V2,
    Asked::Request(request),
    &mut packs,
    &mut admission,
  );
  let mut out = Vec::new();
  while answer.write_within(
    served,
    &mut packs,
    &mut admission,
    &mut out,
    65_536,
    &mut || true,
  ) == Written::More
  {}
  (
    answer.refusal().cloned(),
    out.len(),
    admission.left(),
    packs,
  )
}

/// Asserts that stepping `request` on a 300-commit deferred multi-entry repo under `budget`
/// succeeds without widening the read cache, leaving `(admission_left, position_cache_hits)`.
fn assert_bounded_deferred_budget(
  served: &Served<'_>,
  request: &[u8],
  budget: u64,
  min_bytes: usize,
) -> (u64, u64) {
  let mut clock = TestTicks(0);
  let (refusal, bytes, left, packs) = run_budgeted_turns(served, request, budget, &mut clock);
  assert_eq!(refusal, None, "4 MiB Admission must not refuse request");
  assert!(bytes >= min_bytes, "short reply ({bytes} < {min_bytes} B)");
  assert_eq!((packs.read_cache_widened, packs.read_cache_refused), (0, 0));
  assert!(packs.read_cache_budget_most <= (1 << 20));
  (left, packs.total_hits)
}

/// §4.17.2 "Access" & A-958 (bounded `Admission` and `read_cache_budget_most` across multi-hundred
/// commit deferred walks): do serve a 4,500-oid v2 `object-info` (~211.5 KiB reply) and a 300-blob
/// v2 `fetch` over a 300-commit deferred repository with 100-entry trees (~3.7 KiB each) and delta
/// depth 10 under a 4 MiB `Admission`. Expect: both succeed with `refusal == None`, zero
/// read-cache widenings (`read_cache_widened == 0`), `read_cache_budget_most <= 1 MiB`, over
/// 3 MiB of `Admission` remaining, and `PositionCache` hits > 0 (confirming `commit_begun` resets
/// per-commit breadth and grows the position cache once).
#[test]
fn deferred_visibility_bounds_admission_and_read_cache_across_many_commits() {
  let commits = 300usize;
  let budget = 4u64 * (1 << 20);
  let visible_refs = [NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];

  let (repo_oi, store_oi, blobs_oi) = deferred_multi_entry_repo(commits, 100, 10);
  let served_oi = Served {
    repository: &repo_oi,
    store: &store_oi,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let oi_args: Vec<Vec<u8>> = core::iter::once(b"size".to_vec())
    .chain(
      (0..15)
        .flat_map(|_| blobs_oi.iter())
        .map(|oid| format!("oid {oid}").into_bytes()),
    )
    .collect();
  let oi_refs: Vec<&[u8]> = oi_args.iter().map(Vec::as_slice).collect();
  let oi_req = command("object-info", &oi_refs);
  let (oi_left, oi_hits) = assert_bounded_deferred_budget(&served_oi, &oi_req, budget, 200_000);
  assert!(
    oi_left > 3 * (1 << 20) && oi_hits > 0,
    "object-info Admission left={oi_left} B, PositionCache hits={oi_hits}"
  );

  let (repo_fe, store_fe, blobs_fe) = deferred_multi_entry_repo(commits, 100, 10);
  let served_fe = Served {
    repository: &repo_fe,
    store: &store_fe,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let fe_args: Vec<Vec<u8>> = blobs_fe
    .iter()
    .map(|oid| format!("want {oid}").into_bytes())
    .chain([b"filter blob:none".to_vec(), b"done".to_vec()])
    .collect();
  let fe_refs: Vec<&[u8]> = fe_args.iter().map(Vec::as_slice).collect();
  let fe_req = command("fetch", &fe_refs);
  let (fe_left, fe_hits) = assert_bounded_deferred_budget(&served_fe, &fe_req, budget, 1);
  assert!(
    fe_left > 3 * (1 << 20) && fe_hits > 0,
    "fetch Admission left={fe_left} B, PositionCache hits={fe_hits}"
  );
}

/// Drives `serve_in_turns` WITHOUT `.holding()` on `request` over evicted pack windows and asserts
/// immediate termination (`Written::End`) with a typed refusal and zero stale wait state.
fn assert_non_holding_evicted_refuses_cleanly(served: &Served<'_>, request: &[u8], label: &str) {
  let mut clock = TestTicks(0);
  let mut packs = crate::upload::Fragments {
    clock: &mut clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut admission = Admission::new(u64::MAX);
  let mut answer = crate::upload::serve_in_turns(
    served,
    Version::V2,
    Asked::Request(request),
    &mut packs,
    &mut admission,
  );
  let mut out = Vec::new();
  let mut ended = false;
  for _ in 0..64 {
    if answer.write(served, &mut packs, &mut admission, &mut out, 65_536) == Written::End {
      ended = true;
      break;
    }
  }
  assert!(ended, "{label}: non-holding serve_in_turns must terminate");
  assert!(
    matches!(
      answer.refusal(),
      Some(Refusal::Store(_) | Refusal::WindowAway(_))
    ),
    "{label}: expected Refusal::Store/WindowAway, got {:?}",
    answer.refusal(),
  );
  assert_eq!(
    answer.held_away(),
    None,
    "{label}: non-holding answer must never set held_away"
  );
  assert!(
    !out.is_empty(),
    "{label}: non-holding refusal must write wire error bytes"
  );
  assert_eq!(
    served.repository.peek_waiting(),
    None,
    "{label}: repository waiting cell must be drained"
  );
}

/// §4.17.2 "Access" & A-958 (non-`.holding()` `serve_in_turns` termination on let-go pack windows):
/// do evict all pack windows from a deferred repository and drive `serve_in_turns` WITHOUT
/// `.holding()` for `object-info`, non-tip `fetch` (`verifying`), and tip `fetch` (`choosing`).
/// Expect: every call terminates at `Written::End` with `Refusal::Store` / `Refusal::WindowAway`,
/// `held_away() == None`, non-empty error bytes, and `repository.peek_waiting() == None`.
#[test]
fn serve_in_turns_without_holding_refuses_evicted_windows_without_looping() {
  let (repo, mut store, pack, visible_blobs, _) = deferred_hidden_pack_repo();
  for window in pack.chunks(1 << 12).map(slates_vcs::ContentId::of) {
    assert!(store.mark_landed(&window));
    store.let_go_landed(&window, None).unwrap();
  }
  repo.let_go_recent(&mut store);
  let visible_refs = [NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];
  let served = Served {
    repository: &repo,
    store: &store,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let oi_req = command(
    "object-info",
    &[b"size", format!("oid {}", visible_blobs[0]).as_bytes()],
  );
  assert_non_holding_evicted_refuses_cleanly(&served, &oi_req, "object-info");

  let fetch_blob_req = command(
    "fetch",
    &[format!("want {}", visible_blobs[0]).as_bytes(), b"done"],
  );
  assert_non_holding_evicted_refuses_cleanly(&served, &fetch_blob_req, "fetch non-tip verifying");

  let tip_id = repo.head(&store, 1, 0).expect("visible tip");
  let fetch_tip_req = command("fetch", &[format!("want {tip_id}").as_bytes(), b"done"]);
  assert_non_holding_evicted_refuses_cleanly(&served, &fetch_tip_req, "fetch tip choosing");
}

/// Builds a protocol v2 `object-info` request asking for `size` and `type` of `oids`.
fn object_info_size_type_request(oids: &[crate::object_name::ObjectId]) -> Vec<u8> {
  let args: Vec<Vec<u8>> = [b"size".to_vec(), b"type".to_vec()]
    .into_iter()
    .chain(oids.iter().map(|oid| format!("oid {oid}").into_bytes()))
    .collect();
  let refs: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
  command("object-info", &refs)
}

/// §4.17.2 "Access" & A-958 (`object-info` parity, hidden/missing isolation, empty visible refs,
/// derived-ref zero-alloc slicing, and let-go pack window pause-in-place resume).
#[test]
fn object_info_visibility_matches_serve_on_deferred_and_derived_refs_and_resumes_let_go_windows() {
  let (mut repo, mut store, pack, visible_blobs, hidden_blob) = deferred_hidden_pack_repo();
  let visible_refs = [NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];
  let missing = id(UNKNOWN);
  let mut oids = visible_blobs.clone();
  oids.push(hidden_blob);
  oids.push(missing);
  oids.push(visible_blobs[0]);
  let request = object_info_size_type_request(&oids);

  // 1. Deferred reach sets: serve vs serve_in_turns parity, visible answered, hidden/missing hidden.
  let served = Served {
    repository: &repo,
    store: &store,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  assert_deferred_visibility_parity(&served, Version::V2, &request, None);
  let mut clock = TestTicks(0);
  let mut packs = crate::upload::Fragments {
    clock: &mut clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut admission = Admission::new(u64::MAX);
  let mut ans = serve(
    &served,
    Version::V2,
    Asked::Request(&request),
    &mut packs,
    &mut admission,
  );
  let mut out = Vec::new();
  while ans.write(&served, &mut packs, &mut admission, &mut out, 65_536) == Written::More {}
  let text = String::from_utf8_lossy(&out);
  assert!(
    text.contains(&format!("{} 24 blob", visible_blobs[0])),
    "{text}"
  );
  assert!(
    text.contains(&format!("{hidden_blob} ")),
    "hidden must be unknown: {text}"
  );
  assert!(
    !text.contains(&format!("{hidden_blob} 27")),
    "hidden size leaked: {text}"
  );
  assert!(
    text.contains(&format!("{missing} ")),
    "missing must be unknown: {text}"
  );

  // 2. Empty visible refs: every oid answers as unknown, never refused.
  let empty_served = Served {
    repository: &repo,
    store: &store,
    refs: &[],
    head: b"refs/heads/main",
  };
  let mut empty_ans = crate::upload::serve_in_turns(
    &empty_served,
    Version::V2,
    Asked::Request(&request),
    &mut packs,
    &mut admission,
  );
  let mut empty_out = Vec::new();
  while empty_ans.write_within(
    &empty_served,
    &mut packs,
    &mut admission,
    &mut empty_out,
    65_536,
    &mut || true,
  ) == Written::More
  {}
  assert_eq!(empty_ans.refusal(), None);
  let empty_text = String::from_utf8_lossy(&empty_out);
  assert!(
    empty_text.contains(&format!("{} ", visible_blobs[0])),
    "{empty_text}"
  );
  assert!(!empty_text.contains("blob"), "{empty_text}");

  // 3. Let-go pack window pauses object-info visibility in place and resumes via resume_away.
  assert_deferred_visibility_resumes_let_go_windows(
    &mut repo,
    &mut store,
    &pack,
    &visible_refs,
    &request,
  );

  // 4. Derived reach sets: Phase::DerivedRefs checks one (ref, position) per unit with zero-alloc
  // reached_has and slices across multiple turns for both object-info and fetch.
  crate::served::derive_all(&repo, &mut store);
  let derived_served = Served {
    repository: &repo,
    store: &store,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  assert_deferred_visibility_parity(&derived_served, Version::V2, &request, None);
  let fetch_args: Vec<Vec<u8>> = visible_blobs
    .iter()
    .map(|oid| format!("want {oid}").into_bytes())
    .chain([b"filter blob:none".to_vec(), b"done".to_vec()])
    .collect();
  let fetch_refs: Vec<&[u8]> = fetch_args.iter().map(Vec::as_slice).collect();
  let fetch_req = command("fetch", &fetch_refs);
  assert_deferred_visibility_parity(&derived_served, Version::V2, &fetch_req, None);
}

/// Builds a single-commit repository with one large `entries`-file root tree (at delta `depth`)
/// plus a hidden branch so `!all_objects_visible`, returning `(repo, store, pack, tip, blobs)`.
fn single_large_tree_repo(
  entries: usize,
  depth: u64,
) -> (
  crate::store::Repository,
  slates_vcs::ContentStore,
  Vec<u8>,
  crate::object_name::ObjectId,
  Vec<crate::object_name::ObjectId>,
) {
  use core::convert::Infallible;
  let mut objects = Vec::new();
  let mut tree = Vec::new();
  let mut blobs = Vec::with_capacity(entries);
  for idx in 0..entries {
    let content = format!("blob-content-{idx:04}-{:020}\n", idx * 17).into_bytes();
    let id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Blob, &content)
        .unwrap();
    blobs.push(id);
    objects.push((crate::object_name::Kind::Blob, content));
    tree.extend_from_slice(format!("100644 file_{idx:04}.txt\0").as_bytes());
    tree.extend_from_slice(id.as_bytes());
  }
  let tree_id =
    crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Tree, &tree).unwrap();
  objects.push((crate::object_name::Kind::Tree, tree));
  let commit =
    format!("tree {tree_id}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nsingle\n")
      .into_bytes();
  let commit_id = crate::object_name::name_of(
    ObjectFormat::Sha1,
    crate::object_name::Kind::Commit,
    &commit,
  )
  .unwrap();
  objects.push((crate::object_name::Kind::Commit, commit));
  let (_, hidden_commit_id) =
    push_commit_objects(&mut objects, b"secret".to_vec(), b"h", None, 2, "hidden");
  let (pack, offsets) = encode_whole_pack(&objects);
  let mut store = slates_vcs::ContentStore::new(1 << 26, 1 << 12).unwrap();
  let mut repo = crate::store::Repository::new(ObjectFormat::Sha1);
  let naming = crate::store::GitNaming {
    format: ObjectFormat::Sha1,
  };
  let mut push = crate::store::Push::new(ObjectFormat::Sha1);
  push.extend_pack(&mut store, &pack).unwrap();
  for ((kind, content), offset) in objects.iter().zip(offsets) {
    let incoming = crate::store::Incoming {
      kind: *kind,
      content,
      claimed: None,
      depth,
    };
    push
      .admit_placed::<_, Infallible>(&store, &naming, (incoming, offset))
      .unwrap();
  }
  repo.seal(&store, &mut push).unwrap();
  repo.stage(&mut store, &mut push).unwrap();
  let m1 = repo.admit(&store, &push, 1, Some(commit_id)).unwrap();
  let m2 = repo
    .admit(&store, &push, 2, Some(hidden_commit_id))
    .unwrap();
  repo.commit(&mut store, &mut push, &[m1, m2]).unwrap();
  push.abandon(&mut store).unwrap();
  (repo, store, pack, commit_id, blobs)
}

/// Evicts all windows of `pack` and drives `serve_in_turns(...).holding()` with `resume_away`
/// under `budget`, returning `(refusal, out_len, left, pauses, budget_most, widened, refused)`.
fn run_evicted_budgeted_turns(
  repo: &mut crate::store::Repository,
  store: &mut slates_vcs::ContentStore,
  pack: &[u8],
  visible_refs: &[NamedRef<'_>],
  request: &[u8],
  budget: u64,
) -> (Option<Refusal>, usize, u64, usize, u64, u64, u64) {
  for window in pack.chunks(1 << 12).map(slates_vcs::ContentId::of) {
    assert!(store.mark_landed(&window));
    store.let_go_landed(&window, None).unwrap();
  }
  repo.let_go_recent(store);
  let mut clock = TestTicks(0);
  let mut packs = CountingPacks::new(crate::upload::Fragments {
    clock: &mut clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  });
  let mut admission = Admission::new(budget);
  let mut answer = {
    let served = Served {
      repository: repo,
      store,
      refs: visible_refs,
      head: b"refs/heads/main",
    };
    crate::upload::serve_in_turns(
      &served,
      Version::V2,
      Asked::Request(request),
      &mut packs,
      &mut admission,
    )
    .holding()
  };
  let mut out = Vec::new();
  let mut pauses = 0usize;
  loop {
    let written = {
      let served = Served {
        repository: repo,
        store,
        refs: visible_refs,
        head: b"refs/heads/main",
      };
      answer.write_within(
        &served,
        &mut packs,
        &mut admission,
        &mut out,
        65_536,
        &mut || true,
      )
    };
    if let Some(waited) = answer.held_away() {
      let (window, start, len) = store
        .away_window(&waited.pack, waited.len, waited.offset)
        .expect("waited window let go");
      let from = usize::try_from(start).unwrap();
      let to = from + usize::try_from(len).unwrap();
      store.bring_back(&window, &pack[from..to]).unwrap();
      assert!(answer.resume_away());
      pauses += 1;
      continue;
    }
    if written == Written::End || answer.held().is_some() {
      break;
    }
  }
  (
    answer.refusal().cloned(),
    out.len(),
    admission.left(),
    pauses,
    packs.read_cache_budget_most,
    packs.read_cache_widened,
    packs.read_cache_refused,
  )
}

/// §4.17.2 "Access" & A-958 (paused-tree `opening_tree` deduplication in both `WantVisibility`
/// and negotiation `Sets::open_one`): do serve a 50 KiB (`1,220`-entry, `depth = 10`) single-commit
/// tree under a 4 MiB `Admission` once resident and once after letting every pack window go, for
/// both v2 `object-info` (exercising `WantVisibility::open_tree_for_objects`) and v2 tip `fetch`
/// (exercising `Sets::open_one`). Expect: evicted runs pause multiple times (`pauses > 1`),
/// succeed with `refusal == None`, and match resident `read_cache_budget_most`, `read_cache_widened`,
/// `read_cache_refused == 0`, and `Admission::left()` without inflating the read cache.
#[test]
fn paused_evicted_tree_does_not_double_charge_opening_tree_in_verifying_or_choosing() {
  let budget = 4u64 * (1 << 20);
  let visible_refs = [NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];
  let (repo_res, store_res, _, tip_id, blobs) = single_large_tree_repo(1_220, 10);
  let oi_args: Vec<Vec<u8>> = core::iter::once(b"size".to_vec())
    .chain(
      (0..16)
        .flat_map(|_| blobs.iter())
        .map(|oid| format!("oid {oid}").into_bytes()),
    )
    .collect();
  let oi_refs: Vec<&[u8]> = oi_args.iter().map(Vec::as_slice).collect();
  let oi_req = command("object-info", &oi_refs);

  let served_res = Served {
    repository: &repo_res,
    store: &store_res,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let mut clock_res = TestTicks(0);
  let (oi_ref_res, oi_out_res, oi_left_res, oi_packs_res) =
    run_budgeted_turns(&served_res, &oi_req, budget, &mut clock_res);
  assert_eq!(oi_ref_res, None);

  let (mut repo_ev, mut store_ev, pack_ev, _, _) = single_large_tree_repo(1_220, 10);
  let (oi_ref_ev, oi_out_ev, oi_left_ev, oi_pauses, oi_budget_ev, oi_widened_ev, oi_refused_ev) =
    run_evicted_budgeted_turns(
      &mut repo_ev,
      &mut store_ev,
      &pack_ev,
      &visible_refs,
      &oi_req,
      budget,
    );
  assert!(oi_pauses > 1, "non-vacuity: evicted tree must pause >1x");
  assert_eq!(oi_ref_ev, None);
  assert_eq!((oi_out_ev, oi_left_ev), (oi_out_res, oi_left_res));
  assert_eq!(
    (oi_budget_ev, oi_widened_ev, oi_refused_ev),
    (
      oi_packs_res.read_cache_budget_most,
      oi_packs_res.read_cache_widened,
      0
    ),
  );

  // Also verify Sets::open_one in choosing phase (tip commit want skips WantVisibility).
  let tip_fetch = command(
    "fetch",
    &[
      format!("want {tip_id}").as_bytes(),
      b"filter blob:none",
      b"done",
    ],
  );
  let (repo_c_res, store_c_res, _, _, _) = single_large_tree_repo(1_220, 10);
  let served_c_res = Served {
    repository: &repo_c_res,
    store: &store_c_res,
    refs: &visible_refs,
    head: b"refs/heads/main",
  };
  let mut clock_c = TestTicks(0);
  let (fe_ref_res, _, _, fe_packs_res) =
    run_budgeted_turns(&served_c_res, &tip_fetch, budget, &mut clock_c);
  assert_eq!(fe_ref_res, None);

  let (mut repo_c_ev, mut store_c_ev, pack_c_ev, _, _) = single_large_tree_repo(1_220, 10);
  let (fe_ref_ev, _, _, fe_pauses, fe_budget_ev, fe_widened_ev, fe_refused_ev) =
    run_evicted_budgeted_turns(
      &mut repo_c_ev,
      &mut store_c_ev,
      &pack_c_ev,
      &visible_refs,
      &tip_fetch,
      budget,
    );
  assert!(
    fe_pauses > 1,
    "non-vacuity: choosing evicted tree must pause >1x"
  );
  assert_eq!(fe_ref_ev, None);
  assert_eq!(
    (fe_budget_ev, fe_widened_ev, fe_refused_ev),
    (
      fe_packs_res.read_cache_budget_most,
      fe_packs_res.read_cache_widened,
      0
    ),
  );
}

/// Builds a repository with `tree_refs` direct-tree lightweight tag refs (`refs/tags/t0000..`,
/// each pointing directly to a `Kind::Tree` with `files_per_tree` entries at delta `depth`) plus
/// one hidden commit ref so `!all_objects_visible`.
fn direct_tree_tags_repo(
  tree_refs: usize,
  files_per_tree: usize,
  depth: u64,
) -> (
  crate::store::Repository,
  slates_vcs::ContentStore,
  Vec<Vec<u8>>,
  Vec<crate::object_name::ObjectId>,
  crate::object_name::ObjectId,
) {
  use core::convert::Infallible;
  let mut objects = Vec::new();
  let mut filler = Vec::with_capacity(files_per_tree.saturating_sub(1));
  for idx in 0..files_per_tree.saturating_sub(1) {
    let content = format!("filler-blob-{idx:04}\n").into_bytes();
    let id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Blob, &content)
        .unwrap();
    objects.push((crate::object_name::Kind::Blob, content));
    filler.push((format!("f{idx:04}.txt"), id));
  }
  let mut tree_ids = Vec::with_capacity(tree_refs);
  let mut step_blobs = Vec::with_capacity(tree_refs);
  for step in 0..tree_refs {
    let blob = format!("tree-tag-blob-{step:04}\n").into_bytes();
    let blob_id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Blob, &blob)
        .unwrap();
    step_blobs.push(blob_id);
    objects.push((crate::object_name::Kind::Blob, blob));
    let mut tree = Vec::new();
    for (name, id) in &filler {
      tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
      tree.extend_from_slice(id.as_bytes());
    }
    tree.extend_from_slice(b"100644 z_step.txt\0");
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id =
      crate::object_name::name_of(ObjectFormat::Sha1, crate::object_name::Kind::Tree, &tree)
        .unwrap();
    objects.push((crate::object_name::Kind::Tree, tree));
    tree_ids.push(tree_id);
  }
  let (hidden_blob_id, hidden_commit_id) = push_commit_objects(
    &mut objects,
    b"secret-direct-tree-blob\n".to_vec(),
    b"secret",
    None,
    1_600_000_000,
    "hidden",
  );
  let (pack, offsets) = encode_whole_pack(&objects);
  let mut store = slates_vcs::ContentStore::new(1 << 26, 1 << 12).unwrap();
  let mut repo = crate::store::Repository::new(ObjectFormat::Sha1);
  let naming = crate::store::GitNaming {
    format: ObjectFormat::Sha1,
  };
  let mut push = crate::store::Push::new(ObjectFormat::Sha1);
  push.extend_pack(&mut store, &pack).unwrap();
  for ((kind, content), offset) in objects.iter().zip(offsets) {
    let incoming = crate::store::Incoming {
      kind: *kind,
      content,
      claimed: None,
      depth,
    };
    push
      .admit_placed::<_, Infallible>(&store, &naming, (incoming, offset))
      .unwrap();
  }
  repo.seal(&store, &mut push).unwrap();
  repo.stage(&mut store, &mut push).unwrap();
  let mut moves = Vec::with_capacity(tree_refs + 1);
  let mut ref_names = Vec::with_capacity(tree_refs);
  for (idx, tid) in tree_ids.iter().enumerate() {
    let green = u64::try_from(idx + 1).unwrap();
    ref_names.push(format!("refs/tags/t{idx:04}").into_bytes());
    moves.push(repo.admit(&store, &push, green, Some(*tid)).unwrap());
  }
  let hid_green = u64::try_from(tree_refs + 1).unwrap();
  moves.push(
    repo
      .admit(&store, &push, hid_green, Some(hidden_commit_id))
      .unwrap(),
  );
  repo.commit(&mut store, &mut push, &moves).unwrap();
  push.abandon(&mut store).unwrap();
  (repo, store, ref_names, step_blobs, hidden_blob_id)
}

/// §4.17.2 "Access" & A-958 (direct-tree lightweight tag refs trigger `commit_begun` uniformly):
/// do serve v2 `object-info` (4,500 oids) and v2 `fetch` (300 blobs) over 300 lightweight tags
/// pointing directly to 100-entry trees (`depth = 10`) alongside a hidden ref under 4 MiB
/// `Admission`. Expect: both succeed with `refusal == None`, `read_cache_widened == 0`,
/// `read_cache_refused == 0`, `read_cache_budget_most <= 1 MiB`, `Admission::left() > 3 MiB`,
/// `PositionCache` hits > 0, and hidden-only blob refused `NotOurs`.
#[test]
fn direct_tree_lightweight_tags_bound_admission_and_populate_position_cache() {
  let tree_refs = 300usize;
  let budget = 4u64 * (1 << 20);
  let (repo_oi, store_oi, ref_names_oi, blobs_oi, hidden_blob) =
    direct_tree_tags_repo(tree_refs, 100, 10);
  let visible_oi: Vec<NamedRef<'_>> = ref_names_oi
    .iter()
    .enumerate()
    .map(|(i, name)| NamedRef {
      name: name.as_slice(),
      green: u64::try_from(i + 1).unwrap(),
    })
    .collect();
  let served_oi = Served {
    repository: &repo_oi,
    store: &store_oi,
    refs: &visible_oi,
    head: b"refs/heads/main",
  };
  let oi_args: Vec<Vec<u8>> = core::iter::once(b"size".to_vec())
    .chain(
      (0..15)
        .flat_map(|_| blobs_oi.iter())
        .map(|oid| format!("oid {oid}").into_bytes()),
    )
    .collect();
  let oi_refs: Vec<&[u8]> = oi_args.iter().map(Vec::as_slice).collect();
  let oi_req = command("object-info", &oi_refs);
  let (oi_left, oi_hits) = assert_bounded_deferred_budget(&served_oi, &oi_req, budget, 200_000);
  assert!(
    oi_left > 3 * (1 << 20) && oi_hits > 0,
    "direct-tree object-info left={oi_left} B, hits={oi_hits}"
  );

  let (repo_fe, store_fe, ref_names_fe, blobs_fe, _) = direct_tree_tags_repo(tree_refs, 100, 10);
  let visible_fe: Vec<NamedRef<'_>> = ref_names_fe
    .iter()
    .enumerate()
    .map(|(i, name)| NamedRef {
      name: name.as_slice(),
      green: u64::try_from(i + 1).unwrap(),
    })
    .collect();
  let served_fe = Served {
    repository: &repo_fe,
    store: &store_fe,
    refs: &visible_fe,
    head: b"refs/heads/main",
  };
  let fe_args: Vec<Vec<u8>> = blobs_fe
    .iter()
    .map(|oid| format!("want {oid}").into_bytes())
    .chain([b"filter blob:none".to_vec(), b"done".to_vec()])
    .collect();
  let fe_refs: Vec<&[u8]> = fe_args.iter().map(Vec::as_slice).collect();
  let fe_req = command("fetch", &fe_refs);
  let (fe_left, fe_hits) = assert_bounded_deferred_budget(&served_fe, &fe_req, budget, 1);
  assert!(
    fe_left > 3 * (1 << 20) && fe_hits > 0,
    "direct-tree fetch left={fe_left} B, hits={fe_hits}"
  );

  // Hidden blob remains unreachable and refused NotOurs.
  let hidden_req = command(
    "fetch",
    &[format!("want {hidden_blob}").as_bytes(), b"done"],
  );
  let mut clock = TestTicks(0);
  let (hid_refusal, _, _, _) = run_budgeted_turns(&served_oi, &hidden_req, budget, &mut clock);
  assert_eq!(
    hid_refusal,
    Some(Refusal::Negotiation(negotiation::Refusal::NotOurs {
      id: hidden_blob,
    }))
  );
}

/// Steps a `.holding()` request under `room` and, if `choose` transitions to `held` with zero
/// head bytes written yet, asserts `give_up()` drains the refusal and returns the `Written` value
/// observed at the transition.
fn probe_undecided_choosing_hold(served: &Served<'_>, fetch: &[u8], room: u64) -> Option<Written> {
  let mut clock = TestTicks(0);
  let mut packs = crate::upload::Fragments {
    clock: &mut clock,
    exchange: TEST_EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut admission = Admission::new(room);
  let mut answer = crate::upload::serve_in_turns(
    served,
    Version::V2,
    Asked::Request(fetch),
    &mut packs,
    &mut admission,
  )
  .holding();
  if answer.held().is_some() {
    return None;
  }
  let mut out = Vec::new();
  let mut held_return = None;
  for _ in 0..64 {
    let written = answer.write_within(
      served,
      &mut packs,
      &mut admission,
      &mut out,
      65_536,
      &mut || true,
    );
    if answer.held().is_some() {
      held_return = Some(written);
      break;
    }
    if written == Written::End {
      break;
    }
  }
  let written = held_return.filter(|_| out.is_empty())?;
  answer.give_up();
  while answer.write_within(
    served,
    &mut packs,
    &mut admission,
    &mut out,
    65_536,
    &mut || true,
  ) == Written::More
  {}
  assert!(matches!(answer.refusal(), Some(Refusal::PastAdmission(_))));
  assert!(!out.is_empty());
  Some(written)
}

/// A-958 (`Answer::write_within` returns `Written::More` when undecided `choosing` transitions
/// into `self.held` on `PastAdmission`): do step a `.holding()` v2 `fetch` whose `choose` step
/// runs past a tight `Admission` before sections are written (so `refuse_before` clears
/// `self.choosing` and `hold_refused` moves the refusal words into `self.held`). Expect: that
/// `write_within` call returns `Written::More` (never `Written::End`) with `answer.held().is_some()`,
/// and calling `give_up()` then drains the refusal bytes and ends with `Written::End`.
#[test]
fn write_within_returns_more_when_undecided_choosing_holds_past_admission() {
  let fixture = served::served();
  let served = Served {
    repository: &fixture.repository,
    store: &fixture.store,
    refs: &REFS,
    head: b"refs/heads/main",
  };
  let fetch = command("fetch", &[&naming("want", THIRD), b"deepen 2", b"done"]);
  let found = (1u64..=10_000).find_map(|room| {
    probe_undecided_choosing_hold(&served, &fetch, room).map(|written| (room, written))
  });
  let (room, written) = found.expect(
    "non-vacuity: must hit PastAdmission inside undecided choosing before writing head bytes",
  );
  assert_eq!(
    written,
    Written::More,
    "room={room}: write_within must return Written::More when choosing transitions to held"
  );
}
