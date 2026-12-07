//! The git object store (A-614, §4.17.2 piece 5 part 1): git's naming with its refusal in git's words, positions as runs,
//! rows read back, commit rows, D(k) for fast-forwards, creates, rewrites and deletes, a version read as a tree, and
//! every refusal leaving nothing behind; `oracle` holds the whole store to a map model over generated histories.

use std::collections::BTreeSet;
use std::convert::Infallible;

use slates_vcs::{ContentStore, Naming};

use crate::Admission;
use crate::negotiation::Filter;
use crate::object_name::{CollisionAttack, Hasher, Kind, ObjectFormat, ObjectId, name_of};
use crate::objects::tree::{Entry, Mode, compare, write_entries};
use crate::store::learn::{Clock, Exchange};
use crate::store::repository::{COMMIT_REFUSED_AT, CommitPoint, REFUSE_COMMIT_AT};
use crate::store::rows::{self, CommitRow, ObjectRow};
use crate::store::{
  Answered, COLLISION_WORDS, Derived, Entries, Found, GitNaming, Incoming, Move, NameRefused,
  Positions, Progress, Push, PushRefused, Repository, StoreRefused, Turn, Upload, UploadCounters,
  Versions,
};

mod deltas;
mod encoding;
mod fragments;
mod hook_view;
mod oracle;
mod packed;
mod protect;
mod reach;
mod upload;

mod commit_walk;

/// Shape: the window the tests' content store holds content in.
const WINDOW: usize = 1 << 10;

/// Shape: the tests' content budget, room to spare.
const BUDGET: u64 = 1 << 26;

/// The tests' clock: a nanosecond a reading.
struct Ticks(u64);

impl Clock for Ticks {
  fn now_ns(&mut self) -> u64 {
    self.0 += 1;
    self.0
  }
}

/// Shape: the tests' exchange, a byte saved worth a nanosecond.
/// Shape: the tests' exchange, a nanosecond a byte, and fixed rates (A-718: the encoder's time is the measured rates',
/// never a clock's), each level a nanosecond a KiB dearer than the one before.
const EXCHANGE: Exchange = Exchange {
  ns: 1,
  bytes: 1,
  rates: crate::store::learn::Rates {
    deflate_ns_per_kib: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
    deflate_saved_per_mille: [500; 10],
    search_ns_per_kib: 1,
  },
};

/// git's own t0013 vector, `shattered-1.pdf`, cut to the 320 bytes that hold both colliding blocks (A-600's fixture).
const SHATTERED_1: &[u8] = include_bytes!("../../../fixtures/objects/shattered-1.prefix.bin");

/// An object the tests made.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Made {
  kind: Kind,
  id: ObjectId,
  content: Vec<u8>,
}

fn made(format: ObjectFormat, kind: Kind, content: Vec<u8>) -> Made {
  let id = name_of(format, kind, &content).unwrap();
  Made { kind, id, content }
}

fn blob(format: ObjectFormat, bytes: &[u8]) -> Made {
  made(format, Kind::Blob, bytes.to_vec())
}

/// A tree of `entries`, written in git's order.
fn tree(format: ObjectFormat, entries: &[(Mode, &[u8], ObjectId)]) -> Made {
  let mut list: Vec<Entry<'_>> = entries
    .iter()
    .map(|(mode, name, id)| Entry::new(*mode, name, id.as_bytes()))
    .collect();
  list.sort_by(compare);
  let mut content = Vec::new();
  write_entries(&list, &mut content);
  made(format, Kind::Tree, content)
}

/// A commit of `tree` over `parents`, authored and committed at `seconds`.
fn commit(format: ObjectFormat, tree: ObjectId, parents: &[ObjectId], seconds: u64) -> Made {
  let mut text = format!("tree {tree}\n");
  for parent in parents {
    text.push_str(&format!("parent {parent}\n"));
  }
  text.push_str(&format!(
    "author A U Thor <author@example.com> {seconds} +0000\ncommitter C O Mitter <committer@example.com> {seconds} +0000\n\nmessage\n"
  ));
  made(format, Kind::Commit, text.into_bytes())
}

/// The tests' stand-in for a pack reader: objects handed in in order, each with its id claimed or not.
struct Source {
  objects: Vec<Made>,
  at: usize,
  claim: bool,
  /// The chain depth each object reports: a client that deltified its pack this deep.
  depth: u64,
}

impl Source {
  fn new(objects: Vec<Made>) -> Source {
    Source {
      objects,
      at: 0,
      claim: true,
      depth: 2,
    }
  }
}

impl Entries for Source {
  type Refused = Infallible;

  fn next_entry(&mut self) -> Option<Result<Incoming<'_>, Infallible>> {
    let object = self.objects.get(self.at)?;
    self.at += 1;
    Some(Ok(Incoming {
      kind: object.kind,
      claimed: self.claim.then_some(object.id),
      content: &object.content,
      depth: self.depth,
    }))
  }
}

fn store() -> ContentStore {
  ContentStore::new(BUDGET, WINDOW).unwrap()
}

/// A sealed push of `objects`.
fn sealed(repository: &Repository, store: &mut ContentStore, objects: Vec<Made>) -> Push {
  let mut push = Push::new(repository.format());
  push
    .admit_all(store, &repository.naming(), &mut Source::new(objects))
    .unwrap();
  repository.seal(store, &mut push).unwrap();
  push
}

/// Pushes `objects` and moves each green to its head in one commit; the versions made, or the refusal after the push
/// was abandoned.
fn push_and_move(
  repository: &mut Repository,
  store: &mut ContentStore,
  objects: Vec<Made>,
  moves: &[(u64, Option<ObjectId>)],
) -> Result<Vec<u64>, StoreRefused> {
  let mut push = sealed(repository, store, objects);
  let admitted: Result<Vec<Move>, StoreRefused> = moves
    .iter()
    .map(|(green, to)| repository.admit(store, &push, *green, *to))
    .collect();
  let committed = admitted.and_then(|admitted| repository.commit(store, &mut push, &admitted));
  if committed.is_err() {
    abandon(push, store);
  } else {
    derive_all(repository, store);
  }
  committed
}

/// [`push_and_move`], its commit refused first at each point after its plan in turn ([`CommitPoint`]), each refusal
/// held to leave the repository's records and its store's bytes as they were (P2, main 01a20182's condition of
/// 2026-11-27 19:22), until a point charges nothing and the commit is made there, or else made after every point
/// refused. The push is sealed and its moves admitted once: a refused commit's push and moves commit again as they
/// are. The points it was refused at, and the versions made.
fn push_and_move_refused_first(
  repository: &mut Repository,
  store: &mut ContentStore,
  objects: &[Made],
  moves: &[(u64, Option<ObjectId>)],
) -> (BTreeSet<CommitPoint>, Vec<u64>) {
  let mut push = sealed(repository, store, objects.to_vec());
  let admitted: Vec<Move> = moves
    .iter()
    .map(|(green, to)| repository.admit(store, &push, *green, *to).unwrap())
    .collect();
  let before = repository.commit_state(store);
  COMMIT_REFUSED_AT.with(|refused| refused.borrow_mut().clear());
  let mut made = None;
  for point in CommitPoint::ALL {
    REFUSE_COMMIT_AT.with(|at| at.set(Some(point)));
    let committed = repository.commit(store, &mut push, &admitted);
    REFUSE_COMMIT_AT.with(|at| at.set(None));
    if let Ok(versions) = committed {
      made = Some(versions);
      break;
    }
    assert_eq!(
      repository.commit_state(store),
      before,
      "refused at {point:?}"
    );
  }
  let versions = made.unwrap_or_else(|| repository.commit(store, &mut push, &admitted).unwrap());
  derive_all(repository, store);
  (COMMIT_REFUSED_AT.with(|refused| refused.take()), versions)
}

pub(super) use crate::served::derive_all;

/// Abandons `push`, which a test's store always lets go of: a refusal here is the test's own failure.
fn abandon(push: Push, store: &mut ContentStore) {
  push.abandon(store).unwrap();
}

/// The tests' answer to a fetch (A-639): its runs and objects, the client's capabilities, and its filter.
#[derive(Clone, Debug)]
struct Answer {
  runs: Vec<Versions>,
  objects: Positions,
  thin: bool,
  ofs: bool,
  filter: Option<Filter>,
}

impl Answer {
  /// `objects` one by one, for a client that reads offset deltas and asked no thin pack.
  fn objects(objects: &Positions) -> Answer {
    Answer {
      runs: Vec::new(),
      objects: objects.clone(),
      thin: false,
      ofs: true,
      filter: None,
    }
  }
}

impl Answered for Answer {
  fn runs(&self) -> &[Versions] {
    &self.runs
  }

  fn objects(&self) -> &Positions {
    &self.objects
  }

  fn thin(&self) -> bool {
    self.thin
  }

  fn ofs_delta(&self) -> bool {
    self.ofs
  }

  fn admits(&self, kind: Kind, size: u64) -> bool {
    self
      .filter
      .as_ref()
      .is_none_or(|filter| filter.admits(kind, size, 0))
  }
}

/// Shape: the turns a test's stream may take before the test calls it stuck.
const TURNS: u64 = 1 << 24;

/// The pack that answers `answer`, streamed in turns of `quantum` nanoseconds of the tests' clock, and what the stream
/// did; a refusal fails the test.
fn streamed(
  repository: &Repository,
  store: &ContentStore,
  answer: Answer,
  quantum: u64,
) -> (Vec<u8>, UploadCounters) {
  streamed_within(
    repository,
    store,
    answer,
    quantum,
    &mut Admission::new(u64::MAX),
  )
}

/// The pack that answers `answer` within the request's `admission`, streamed in turns of `quantum` nanoseconds of the
/// tests' clock, and what the stream did; a refusal fails the test.
fn streamed_within(
  repository: &Repository,
  store: &ContentStore,
  answer: Answer,
  quantum: u64,
  admission: &mut Admission,
) -> (Vec<u8>, UploadCounters) {
  let mut upload = Upload::new(answer, repository);
  let mut clock = Ticks(0);
  let mut pack = Vec::new();
  for _ in 0..TURNS {
    let turn = Turn {
      clock: &mut clock,
      exchange: EXCHANGE,
      quantum_ns: quantum,
    };
    if upload
      .advance(repository, store, turn, admission, &mut pack)
      .unwrap()
      == Progress::Done
    {
      return (pack, upload.counters());
    }
  }
  panic!("the stream took {TURNS} turns");
}

/// The pack of `objects` one by one, in one turn.
fn pack_of(repository: &Repository, store: &ContentStore, objects: &Positions) -> Vec<u8> {
  streamed(repository, store, Answer::objects(objects), u64::MAX).0
}

/// D(k) of `green`'s `versions`, joined.
fn brought_by(
  repository: &Repository,
  store: &ContentStore,
  green: u64,
  versions: impl IntoIterator<Item = usize>,
) -> Positions {
  versions.into_iter().fold(Positions::new(), |all, version| {
    all.union(&repository.brought(store, green, version).unwrap())
  })
}

/// The set `green`'s newest version's head reaches, as the store serves it.
fn reached_now(repository: &Repository, store: &ContentStore, green: u64) -> Positions {
  let newest = repository.versions(green).checked_sub(1).unwrap();
  repository.reached(store, green, newest).unwrap()
}

/// The ids of a set of positions.
fn ids(repository: &Repository, store: &ContentStore, positions: &Positions) -> Vec<ObjectId> {
  let mut ids: Vec<ObjectId> = positions
    .iter()
    .map(|position| repository.id_at(store, position).unwrap())
    .collect();
  ids.sort();
  ids
}

fn sorted(mut ids: Vec<ObjectId>) -> Vec<ObjectId> {
  ids.sort();
  ids
}

/// A stand-in for git's SHA-1 that hashes the raw bytes with collision detection on, as git's t0013 does: the only way
/// a published collision reaches the store's naming, since none survives git's object header.
struct RawSha1;

impl Naming for RawSha1 {
  type Id = ObjectId;
  type Refused = NameRefused;

  fn name(&self, _kind: u8, _context: &[u8], bytes: &[u8]) -> Result<ObjectId, NameRefused> {
    let mut hasher = Hasher::raw(ObjectFormat::Sha1);
    hasher.update(bytes);
    hasher.finish().map_err(NameRefused::CollisionAttack)
  }
}

/// A-614, §4.17.2 "The repository in git's terms" item 1. Do: name a blob through git's naming in both formats, a
/// number no type has, and push git's own SHAttered vector through a naming that hashes raw bytes with detection on.
/// Expect: the names `name_of` gives; the number refused in index-pack's words; the vector refused `NotNamed` with the
/// collision attack and git's own words naming the plain SHA-1, nothing stored and nothing held.
#[test]
fn git_names_each_object_and_a_collision_attack_is_refused_in_gits_words() {
  for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
    let naming = GitNaming { format };
    let named = naming.name(Kind::Blob.pack_number(), b"", b"hello\n");
    assert_eq!(named, Ok(name_of(format, Kind::Blob, b"hello\n").unwrap()));
  }
  let unknown = GitNaming {
    format: ObjectFormat::Sha1,
  }
  .name(9, b"", b"");
  assert_eq!(unknown, Err(NameRefused::UnknownKind { kind: 9 }));
  assert_eq!(
    NameRefused::UnknownKind { kind: 9 }.words(),
    "unknown object type 9"
  );
  let mut store = store();
  let mut push = Push::new(ObjectFormat::Sha1);
  let incoming = Incoming {
    kind: Kind::Blob,
    claimed: None,
    content: SHATTERED_1,
    depth: 0,
  };
  let refused: Result<_, PushRefused<Infallible>> = push.admit(&mut store, &RawSha1, incoming);
  let Err(PushRefused::NotNamed { reason }) = refused else {
    panic!("not refused by its naming");
  };
  let NameRefused::CollisionAttack(CollisionAttack { sha1 }) = reason else {
    panic!("not refused as an attack: {reason:?}");
  };
  assert_eq!(reason.words(), format!("{COLLISION_WORDS}{sha1}"));
  assert!(store.is_empty() && push.is_empty());
}

/// A-614, §4.17.2 item 3 (a set of positions kept compressed). Do: make a set of scattered positions, read it, and join
/// it with another. Expect: runs where positions touch, membership exact at every edge, the count and the order kept,
/// and a union whose touching runs become one.
#[test]
fn positions_are_kept_as_runs() {
  let set = Positions::of(vec![5, 3, 4, 10, 11, 1, 4]);
  assert_eq!((set.runs(), set.len()), (3, 6));
  assert_eq!(set.iter().collect::<Vec<_>>(), vec![1, 3, 4, 5, 10, 11]);
  let members: Vec<bool> = (0..13).map(|position| set.contains(position)).collect();
  assert_eq!(
    members,
    vec![
      false, true, false, true, true, true, false, false, false, false, true, true, false
    ]
  );
  let joined = set.union(&Positions::of(vec![2, 6, 7, 12]));
  assert_eq!((joined.runs(), joined.len()), (2, 10));
  assert!(Positions::new().is_empty() && !joined.is_empty());
}

/// A commit's row, as the tests write one.
fn commit_row() -> ObjectRow {
  ObjectRow {
    kind: Kind::Commit,
    len: 210,
    position: 7,
    pack: None,
    commit: Some(CommitRow {
      tree: 5,
      date: 1_700_000_000,
      generation: 4,
      parents: vec![1, 6],
    }),
    tag_target: None,
  }
}

/// Shape: the objects whose rows [`an_objects_rows_hold_at_most_r_in_a_real_index_and_more_than_half_of_it`] inserts:
/// enough tables for their fences and frames to count as they do in a repository.
const R_OBJECTS: u64 = 20_000;

/// Shape: that test's window: tables of tens of rows' worth and more, as a store's derived window gives (a window of a
/// few rows makes each table's fence and frame a row's share, which no repository's index pays).
const R_WINDOW: usize = 1 << 16;

/// C5's `R` (main's ruling B of 2026-11-26 and of 2026-11-27 07:02: a row's held cost from the index's own layout, held
/// to a real index). Do: put one pack's bytes; insert into a fresh index the object and position rows of
/// [`R_OBJECTS`] objects as a landing writes them, each an in-pack row naming that pack, every fourth a commit of two
/// parents, sealing as the tail fills and at the end; read the store's bytes used before and after. Expect: `R` the
/// figure its derivation states for each format; the index's growth at most `objects × R` and more than half of it, so
/// `R` bounds what a landed object's rows hold and is not slack.
#[test]
fn an_objects_rows_hold_at_most_r_in_a_real_index_and_more_than_half_of_it() {
  assert_eq!(
    (
      rows::held_bytes_per_object(ObjectFormat::Sha1),
      rows::held_bytes_per_object(ObjectFormat::Sha256)
    ),
    (205, 229),
    "R as its derivation states"
  );
  let format = ObjectFormat::Sha1;
  let mut store = ContentStore::new(BUDGET, R_WINDOW).unwrap();
  let pack = store.put_object(&[7; 4096]).unwrap();
  let mut index = slates_vcs::Index::new();
  let before = store.used();
  for position in 0..R_OBJECTS {
    let id = name_of(format, Kind::Blob, &position.to_le_bytes()).unwrap();
    let commit = position.is_multiple_of(4).then(|| CommitRow {
      tree: position,
      date: position,
      generation: position,
      parents: vec![position, position],
    });
    let row = ObjectRow {
      kind: if commit.is_some() {
        Kind::Commit
      } else {
        Kind::Blob
      },
      len: 1 << 12,
      position,
      pack: Some(rows::PackedRow {
        offset: position,
        len: 1 << 10,
        crc: 0,
        base: None,
      }),
      commit,
      tag_target: None,
    };
    let (object, payload) = (rows::object_key(&id), rows::encode(&row));
    let at = rows::position_key(position);
    for (key, contents, payload) in [
      (&object[..], &[pack][..], &payload[..]),
      (&at[..], &[][..], id.as_bytes()),
    ] {
      index
        .insert(
          &mut store,
          slates_vcs::NewRow {
            key,
            contents,
            payload,
          },
        )
        .unwrap();
    }
    if index.seal_due(&store) {
      index.seal(&mut store).unwrap();
    }
  }
  index.seal_all(&mut store).unwrap();
  let grown = store.used() - before;
  let bound = R_OBJECTS * rows::held_bytes_per_object(format);
  eprintln!(
    "R {}: {R_OBJECTS} objects' rows hold {grown} bytes, the bound {bound}",
    bound / R_OBJECTS
  );
  assert!(grown <= bound, "{grown} bytes past {bound}");
  assert!(grown > bound / 2, "{grown} bytes, R slack against {bound}");
}

/// A-614, §4.17.2 item 2. Do: write a blob's row, a tag's row (with and without target), and a commit's, read them back, and read hostile payloads: cut, an
/// unknown type, a byte left over, a commit's part after a blob's type; then order keys. Expect: each row as written;
/// every hostile payload refused; every object row's key before every position row's, and position rows in order.
#[test]
fn an_object_row_reads_back_and_a_hostile_one_is_refused() {
  let blob_row = ObjectRow {
    kind: Kind::Blob,
    commit: None,
    tag_target: None,
    ..commit_row()
  };
  let tag_row = |target| ObjectRow {
    kind: Kind::Tag,
    commit: None,
    tag_target: target,
    ..commit_row()
  };
  // A-864: a row of an object in a pack keeps its entry's place, raw length, CRC32 and base, a delta's and a whole one's.
  let in_pack = |base| ObjectRow {
    pack: Some(crate::store::rows::PackedRow {
      offset: 12,
      len: 345,
      crc: 0xDEAD_BEEF,
      base,
    }),
    ..blob_row.clone()
  };
  for row in [
    blob_row.clone(),
    commit_row(),
    tag_row(None),
    tag_row(Some(0)),
    tag_row(Some(42)),
    in_pack(None),
    in_pack(Some(0)),
    in_pack(Some(9)),
  ] {
    assert_eq!(rows::decode(&rows::encode(&row)), Some(row));
  }
  let encoded = rows::encode(&commit_row());
  assert_eq!(rows::decode(&encoded[..encoded.len() - 1]), None);
  let mut unknown = encoded.clone();
  unknown[0] = 9;
  let mut longer = encoded.clone();
  longer.push(0);
  let mut blob_with_commit = encoded.clone();
  blob_with_commit[0] = Kind::Blob.pack_number();
  assert!(
    [unknown, longer, blob_with_commit]
      .iter()
      .all(|payload| rows::decode(payload).is_none())
  );
  let id = name_of(ObjectFormat::Sha1, Kind::Blob, b"").unwrap();
  assert!(rows::object_key(&id) < rows::position_key(0));
  assert!(rows::position_key(255) < rows::position_key(256));
}

/// A small history: `c1` (a root), `c2` and `c3` over it, and `merge` over both; returned in the order a pack sends
/// commits, children first.
struct History {
  objects: Vec<Made>,
  c1: Made,
  c2: Made,
  c3: Made,
  merge: Made,
  t1: Made,
  t2: Made,
}

fn history(format: ObjectFormat) -> History {
  let (a, b) = (blob(format, b"a\n"), blob(format, b"b\n"));
  let t1 = tree(format, &[(Mode::File, b"a", a.id)]);
  let t2 = tree(
    format,
    &[(Mode::File, b"a", a.id), (Mode::File, b"b", b.id)],
  );
  let c1 = commit(format, t1.id, &[], 100);
  let c2 = commit(format, t2.id, &[c1.id], 200);
  let c3 = commit(format, t1.id, &[c1.id], 300);
  let merge = commit(format, t2.id, &[c2.id, c3.id], 400);
  let objects = vec![
    merge.clone(),
    c3.clone(),
    c2.clone(),
    c1.clone(),
    t2.clone(),
    t1.clone(),
    b,
    a,
  ];
  History {
    objects,
    c1,
    c2,
    c3,
    merge,
    t1,
    t2,
  }
}

/// A commit's part of its row, read back with its tree and parents as ids.
fn commit_of(
  repository: &Repository,
  store: &ContentStore,
  id: &ObjectId,
) -> (ObjectId, Vec<ObjectId>, u64, u64) {
  let commit = repository.object(store, id).unwrap().commit.unwrap();
  let tree = repository.id_at(store, commit.tree).unwrap();
  let parents = commit
    .parents
    .iter()
    .map(|parent| repository.id_at(store, *parent).unwrap())
    .collect();
  (tree, parents, commit.date, commit.generation)
}

/// A-614, §4.17.2 item 2. Do: push a merge history children first, as a pack sends it, in both formats. Expect: every
/// commit's row with its tree, its parents in its own order, its committer's date and its generation number (one for
/// the root, one more than the greatest parent's), each object a position of its own, and every row naming the green
/// and version that brought it.
#[test]
fn a_pushs_commits_get_rows_with_their_tree_parents_date_and_generation() {
  for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
    let mut store = store();
    let mut repository = Repository::new(format);
    let made = history(format);
    let versions = push_and_move(
      &mut repository,
      &mut store,
      made.objects.clone(),
      &[(1, Some(made.merge.id))],
    )
    .unwrap();
    assert_eq!(versions, vec![0]);
    assert_eq!(
      commit_of(&repository, &store, &made.c1.id),
      (made.t1.id, vec![], 100, 1)
    );
    assert_eq!(
      commit_of(&repository, &store, &made.c3.id),
      (made.t1.id, vec![made.c1.id], 300, 2)
    );
    let merge = commit_of(&repository, &store, &made.merge.id);
    assert_eq!(merge, (made.t2.id, vec![made.c2.id, made.c3.id], 400, 3));
    let rows: Vec<ObjectRow> = made
      .objects
      .iter()
      .map(|object| repository.object(&store, &object.id).unwrap())
      .collect();
    let positions = Positions::of(rows.iter().map(|row| row.position).collect());
    assert_eq!((positions.len(), positions.runs()), (8, 1));
    let brought: Vec<Option<(u64, u64)>> = rows
      .iter()
      .map(|row| repository.bringer_of(row.position))
      .collect();
    assert!(brought.iter().all(|by| *by == Some((1, 0))), "{brought:?}");
    assert_eq!(repository.counters().positions, 8);
    repository.release(&mut store).unwrap();
    assert!(store.is_empty() && store.used() == 0);
  }
}

/// A root commit over a wide directory `d` and a file `top`, and a second commit that changes `top` alone.
fn wide(format: ObjectFormat) -> (Vec<Made>, Vec<Made>, Made, Made) {
  let files: Vec<Made> = (0..8u8).map(|at| blob(format, &[b'f', at])).collect();
  let names: Vec<[u8; 1]> = (0..8u8).map(|at| [b'a' + at]).collect();
  let entries: Vec<(Mode, &[u8], ObjectId)> = names
    .iter()
    .zip(&files)
    .map(|(name, file)| (Mode::File, &name[..], file.id))
    .collect();
  let d = tree(format, &entries);
  let (top1, top2) = (blob(format, b"one\n"), blob(format, b"two\n"));
  let root1 = tree(
    format,
    &[(Mode::Directory, b"d", d.id), (Mode::File, b"top", top1.id)],
  );
  let root2 = tree(
    format,
    &[(Mode::Directory, b"d", d.id), (Mode::File, b"top", top2.id)],
  );
  let c1 = commit(format, root1.id, &[], 10);
  let c2 = commit(format, root2.id, &[c1.id], 20);
  let mut first = vec![c1.clone(), root1, d, top1];
  first.extend(files);
  (first, vec![c2.clone(), root2, top2], c1, c2)
}

/// A-614, §4.17.2 item 3. Do: make a ref at a root commit over a wide directory, then fast-forward it, changing one
/// file. Expect: D(0) everything the root reaches; D(1) only the new commit, its root tree and its new file, the
/// unchanged directory skipped whole (the counter moves) and never walked; the move a fast-forward; and the reached set
/// D(0) and D(1) together.
#[test]
fn a_fast_forward_brings_only_what_its_green_had_not_reached() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (first, second, c1, c2) = wide(format);
  let first_ids = sorted(first.iter().map(|object| object.id).collect());
  let second_ids = sorted(second.iter().map(|object| object.id).collect());
  push_and_move(&mut repository, &mut store, first, &[(1, Some(c1.id))]).unwrap();
  assert_eq!(
    ids(
      &repository,
      &store,
      &repository.brought(&store, 1, 0).unwrap()
    ),
    first_ids
  );
  let skipped = repository.counters().trees_skipped;
  push_and_move(&mut repository, &mut store, second, &[(1, Some(c2.id))]).unwrap();
  assert_eq!(
    ids(
      &repository,
      &store,
      &repository.brought(&store, 1, 1).unwrap()
    ),
    second_ids
  );
  assert!(repository.counters().trees_skipped > skipped);
  assert_eq!(repository.counters().fast_forwards, 1);
  let reached = repository
    .brought(&store, 1, 0)
    .unwrap()
    .union(&repository.brought(&store, 1, 1).unwrap());
  assert_eq!(repository.reached(&store, 1, 1), Ok(reached));
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// `objects` pushed, sealed and staged (A-722 part 3): its rows whole in its own fork, for its landing to adopt.
fn staged_push(repository: &mut Repository, store: &mut ContentStore, objects: Vec<Made>) -> Push {
  let mut push = sealed(repository, store, objects);
  repository.stage(store, &mut push).unwrap();
  push
}

/// Commits `push` moving `green` to `to`.
fn land(
  repository: &mut Repository,
  store: &mut ContentStore,
  mut push: Push,
  green: u64,
  to: ObjectId,
) {
  let admitted = repository.admit(store, &push, green, Some(to)).unwrap();
  repository.commit(store, &mut push, &[admitted]).unwrap();
  derive_all(repository, store);
}

/// A-722 part 3 (a push's rows written before it lands, its landing adopting them). Do: push the merge history, children
/// first, seal and stage it, then land it. Expect: every commit's row with its tree, parents, date and generation; every
/// object a position of its own, one run; every position brought by green 1's version 0.
#[test]
fn a_staged_push_lands_the_rows_it_wrote_before_its_landing() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let made = history(format);
  let push = staged_push(&mut repository, &mut store, made.objects.clone());
  land(&mut repository, &mut store, push, 1, made.merge.id);
  assert_eq!(
    commit_of(&repository, &store, &made.merge.id),
    (made.t2.id, vec![made.c2.id, made.c3.id], 400, 3)
  );
  assert_eq!(
    commit_of(&repository, &store, &made.c3.id),
    (made.t1.id, vec![made.c1.id], 300, 2)
  );
  let positions = Positions::of(
    made
      .objects
      .iter()
      .map(|object| repository.object(&store, &object.id).unwrap().position)
      .collect(),
  );
  assert_eq!((positions.len(), positions.runs()), (8, 1));
  assert_eq!(
    bringers(&repository, &positions),
    BTreeSet::from([Some((1, 0))])
  );
  repository.release(&mut store).unwrap();
  assert!(store.is_empty() && store.used() == 0);
}

/// A-722 part 3 (concurrent pushes to one repository, each staged in its own fork). Do: stage two pushes of the same
/// history to greens 1 and 2 at once, land the second, then the first. Expect: both land, the first, outrun, given its
/// rows at its landing; every object one position, read back; no position left unused (a stage's positions are
/// tentative), every one brought by green 2's version 0.
#[test]
fn two_pushes_staged_at_once_both_land_and_no_position_goes_unused() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let made = history(format);
  let first = staged_push(&mut repository, &mut store, made.objects.clone());
  let second = staged_push(&mut repository, &mut store, made.objects.clone());
  land(&mut repository, &mut store, second, 2, made.merge.id);
  land(&mut repository, &mut store, first, 1, made.merge.id);
  let positions = Positions::of(
    made
      .objects
      .iter()
      .map(|object| repository.object(&store, &object.id).unwrap().position)
      .collect(),
  );
  assert_eq!(positions, Positions::span(0, repository.next_position()));
  assert_eq!(positions.len(), 8);
  assert_eq!(
    bringers(&repository, &positions),
    BTreeSet::from([Some((2, 0))])
  );
  repository.release(&mut store).unwrap();
  assert!(store.is_empty() && store.used() == 0);
}

/// A clock that moves on a nanosecond each time it is read: with a quantum of none, a turn takes one unit alone.
struct Ticking(u64);

impl Clock for Ticking {
  fn now_ns(&mut self) -> u64 {
    self.0 += 1;
    self.0
  }
}

/// A-722 part 4 (a push sealed and staged a unit at a time). Do: push the merge history into two repositories over two
/// stores; seal and stage one whole, and the other a unit a turn, each turn's quantum none, counting the turns; land
/// both. Expect: more turns than the push holds objects; every object's row alike in both, positions by type then id;
/// both stores holding and charging alike; each given back whole.
#[test]
fn a_push_sealed_and_staged_a_unit_a_turn_lands_as_one_staged_whole() {
  let format = ObjectFormat::Sha1;
  let made = history(format);
  let (mut whole_store, mut stepped_store) = (store(), store());
  let (mut whole, mut stepped) = (Repository::new(format), Repository::new(format));
  let push = staged_push(&mut whole, &mut whole_store, made.objects.clone());
  land(&mut whole, &mut whole_store, push, 1, made.merge.id);
  let mut push = Push::new(format);
  push
    .admit_all(
      &mut stepped_store,
      &stepped.naming(),
      &mut Source::new(made.objects.clone()),
    )
    .unwrap();
  let mut staging = stepped.sealing(&mut stepped_store, &mut push).unwrap();
  let (mut clock, mut turns) = (Ticking(0), 0usize);
  loop {
    turns += 1;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    if stepped
      .stage_turn(&mut stepped_store, &mut push, &mut staging, quantum)
      .unwrap()
    {
      break;
    }
  }
  assert!(staging.is_ended());
  land(&mut stepped, &mut stepped_store, push, 1, made.merge.id);
  assert!(turns > made.objects.len(), "{turns} turns");
  for object in &made.objects {
    assert_eq!(
      stepped.object(&stepped_store, &object.id),
      whole.object(&whole_store, &object.id),
      "{}",
      object.id
    );
  }
  assert_eq!(
    (stepped_store.used(), stepped_store.charged()),
    (whole_store.used(), whole_store.charged())
  );
  stepped.release(&mut stepped_store).unwrap();
  whole.release(&mut whole_store).unwrap();
  assert!(stepped_store.is_empty() && whole_store.is_empty());
}

/// A-722 part 4b's race (found by reading after the 100-push run): a staging that a landing overtakes must be staged
/// again, whatever step it was in. Do: push the merge history and stage it a unit a turn until it has given two of its
/// positions; meanwhile land a push of its first commit (with its tree and blob) and the wide history's first version;
/// finish the staging and land it. Expect: every object of the three pushes at a position of its own, each position
/// naming its object back, and one row a key.
#[test]
fn a_push_landed_while_another_is_staged_takes_no_position_of_the_others() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let made = history(format);
  let (first, _, c1, _) = wide(format);
  let shared: Vec<Made> = made
    .objects
    .iter()
    .filter(|object| {
      [made.c1.id, made.t1.id].contains(&object.id)
        || (object.kind == Kind::Blob && object.content == b"a\n")
    })
    .cloned()
    .collect();
  let mut push = Push::new(format);
  push
    .admit_all(
      &mut store,
      &repository.naming(),
      &mut Source::new(made.objects.clone()),
    )
    .unwrap();
  let mut staging = repository.sealing(&mut store, &mut push).unwrap();
  let mut clock = Ticking(0);
  let mut turn = |repository: &mut Repository, store: &mut ContentStore, push: &mut Push| {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    repository
      .stage_turn(store, push, &mut staging, quantum)
      .unwrap()
  };
  // Four commits numbered and the push sealed; eight objects checked and the positions begun; two positions given.
  for _ in 0..(4 + 1 + 8 + 1 + 2) {
    assert!(!turn(&mut repository, &mut store, &mut push));
  }
  push_and_move(
    &mut repository,
    &mut store,
    shared.clone(),
    &[(3, Some(made.c1.id))],
  )
  .unwrap();
  push_and_move(
    &mut repository,
    &mut store,
    first.clone(),
    &[(2, Some(c1.id))],
  )
  .unwrap();
  while !turn(&mut repository, &mut store, &mut push) {}
  land(&mut repository, &mut store, push, 1, made.merge.id);
  let mut positions = BTreeSet::new();
  for object in made.objects.iter().chain(&first) {
    let position = repository.object(&store, &object.id).unwrap().position;
    assert_eq!(
      repository.id_at(&store, position),
      Some(object.id),
      "{}",
      object.id
    );
    positions.insert(position);
  }
  assert_eq!(positions.len(), made.objects.len() + first.len());
  assert_eq!(
    repository.next_position(),
    u64::try_from(positions.len()).unwrap()
  );
  repository.release(&mut store).unwrap();
}

/// `green`'s move to `to` admitted a unit a turn, each turn's quantum none: the move, and the turns it took.
fn admitted_in_turns(
  repository: &Repository,
  store: &ContentStore,
  push: &Push,
  (green, to): (u64, ObjectId),
) -> (crate::store::Move, usize) {
  let mut admitting = repository.admitting(store, push, green, to).unwrap();
  let (mut clock, mut turns) = (Ticking(0), 0usize);
  loop {
    turns += 1;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    if repository
      .admit_turn(store, push, &mut admitting, quantum)
      .unwrap()
    {
      return (admitting.admitted().unwrap(), turns);
    }
  }
}

/// A-722 part 4c (a move admitted a unit at a time), A-614 amended (a create is admitted with no walk). Do: push the
/// wide history's first version and admit green 1's create of it whole and a unit a turn; land it and derive its sets;
/// push its second version and admit green 1's fast-forward to it whole and a unit a turn. Expect: each move admitted a
/// unit a turn the move admitted whole; the create in one turn, walking nothing; the fast-forward, over sets known, its
/// walk of what it brings over more turns than one.
#[test]
fn a_move_admitted_a_unit_a_turn_is_the_move_admitted_whole() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (first, second, c1, c2) = wide(format);
  let push = sealed(&repository, &mut store, first);
  let whole = repository.admit(&store, &push, 1, Some(c1.id)).unwrap();
  let walked = repository.counters().walked;
  let (stepped, turns) = admitted_in_turns(&repository, &store, &push, (1, c1.id));
  assert_eq!(stepped, whole);
  assert_eq!((turns, repository.counters().walked), (1, walked));
  let mut push = push;
  repository.commit(&mut store, &mut push, &[whole]).unwrap();
  derive_all(&repository, &mut store);
  let push = sealed(&repository, &mut store, second);
  let whole = repository.admit(&store, &push, 1, Some(c2.id)).unwrap();
  let (stepped, turns) = admitted_in_turns(&repository, &store, &push, (1, c2.id));
  assert_eq!(stepped, whole);
  assert!(turns > 1, "{turns} turns");
  push.abandon(&mut store).unwrap();
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Shape: the commits of [`line_with_old_tags`]'s line: enough that a walk of it for each tag is many walks of it.
const TAGGED_LINE: usize = 48;

/// Shape: an annotated tag every this many commits along [`line_with_old_tags`]'s line.
const TAG_EVERY: usize = 6;

/// A line of [`TAGGED_LINE`] commits, each changing one file, and an annotated tag of every [`TAG_EVERY`]-th commit,
/// oldest first: the line's objects, its tip, and the tags.
fn line_with_old_tags(format: ObjectFormat) -> (Vec<Made>, ObjectId, Vec<Made>) {
  let (mut objects, mut tags) = (Vec::new(), Vec::new());
  let mut parent: Option<ObjectId> = None;
  for at in 0..TAGGED_LINE {
    let file = blob(format, format!("line {at}\n").as_bytes());
    let root = tree(format, &[(Mode::File, b"file", file.id)]);
    let made_commit = commit(
      format,
      root.id,
      &parent.into_iter().collect::<Vec<_>>(),
      1 + at as u64,
    );
    parent = Some(made_commit.id);
    if at % TAG_EVERY == 0 {
      let text = format!(
        "object {}\ntype commit\ntag v{at}\ntagger A <a@example.com> {at} +0000\n\nv{at}\n",
        made_commit.id
      );
      tags.push(made(format, Kind::Tag, text.into_bytes()));
    }
    objects.extend([file, root, made_commit]);
  }
  (objects, parent.unwrap(), tags)
}

/// A-614 amended (main's ruling (A) of 2026-11-21, its condition 2: a set derived on first read is sliced under the step
/// budget and memoized; git/git's whole history, 1,027 refs mostly tags at old commits, was decided in about refs times
/// history). Do: push a line of [`TAGGED_LINE`] commits as green 0's create, then in one push an annotated tag of every
/// [`TAG_EVERY`]-th commit as the creates of greens 1 on; derive every version due a unit a turn, each turn's quantum
/// none, keeping each as it comes; then derive each version again alone from nothing. Expect: the pushes walk nothing;
/// more turns than versions; each version derived once, and each but the oldest tag's from a base found back along the
/// line; fewer objects walked than twice the line holds (each segment once, where a walk from nothing a tag walks the
/// line's history each); and every version's sets those derived from nothing.
#[test]
fn t_a614a_tags_at_old_commits_derive_each_from_the_one_before_a_unit_a_turn() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (line, tip, tags) = line_with_old_tags(format);
  let line_objects = u64::try_from(line.len()).unwrap();
  let mut push = sealed(&repository, &mut store, line);
  let created = repository.admit(&store, &push, 0, Some(tip)).unwrap();
  repository
    .commit(&mut store, &mut push, &[created])
    .unwrap();
  let ids: Vec<ObjectId> = tags.iter().map(|tag| tag.id).collect();
  let mut push = sealed(&repository, &mut store, tags);
  let moves: Vec<Move> = (1..)
    .zip(&ids)
    .map(|(green, id)| repository.admit(&store, &push, green, Some(*id)).unwrap())
    .collect();
  repository.commit(&mut store, &mut push, &moves).unwrap();
  assert_eq!(repository.counters().walked, 0, "the pushes walk nothing");
  let before = repository.counters();
  let mut deriving = repository.deriving_due(&store);
  let (mut clock, mut turns) = (Ticking(0), 0usize);
  loop {
    turns += 1;
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    match repository
      .derive_turn(&store, &mut deriving, quantum)
      .unwrap()
    {
      Derived::More => {}
      Derived::Sets {
        green,
        version,
        sets,
      } => repository
        .keep_derived(&mut store, (green, version), &sets)
        .unwrap(),
      Derived::Done => break,
    }
  }
  let after = repository.counters();
  let versions = 1 + ids.len();
  assert!(turns > versions, "{turns} turns for {versions} versions");
  assert_eq!(after.derived - before.derived, versions as u64);
  assert_eq!(after.bases_found - before.bases_found, ids.len() as u64);
  let walked = after.walked - before.walked;
  assert!(
    walked < 2 * line_objects,
    "{walked} objects walked, the line holds {line_objects}"
  );
  let known: Vec<(Positions, Positions)> = (0..u64::try_from(versions).unwrap())
    .map(|green| {
      (
        repository.reached(&store, green, 0).unwrap(),
        repository.brought(&store, green, 0).unwrap(),
      )
    })
    .collect();
  for (green, (reached, brought)) in (0..).zip(&known) {
    repository.forget_derived(&mut store).unwrap();
    let alone = repository.derive(&mut store, green, 0).unwrap();
    assert_eq!(
      (&alone.reached, &alone.brought),
      (reached, brought),
      "green {green}"
    );
  }
  repository.forget_derived(&mut store).unwrap();
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Main 01a20182's sample of 2026-11-25 (git/git's clone waiting on the encoding behind its push, a third of it in
/// `Repository::derivations_due`, which walked every chain's versions on every turn). Do: push [`line_with_old_tags`]'s
/// line as green 0's create and its tags as the creates of greens 1 on, every version left for its first reader; ask
/// whether derivations are due; derive every version; ask again, then let the derived sets go and ask once more.
/// Expect: due, then not, then due again; and once every version is known, the question looks at no version, however
/// many the repository holds (`StoreCounters::due_looked`). Red before: each ask looked at every version.
#[test]
fn t_a614a_whether_derivations_are_due_is_answered_without_walking_the_versions() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (line, tip, tags) = line_with_old_tags(format);
  let mut push = sealed(&repository, &mut store, line);
  let created = repository.admit(&store, &push, 0, Some(tip)).unwrap();
  repository
    .commit(&mut store, &mut push, &[created])
    .unwrap();
  let ids: Vec<ObjectId> = tags.iter().map(|tag| tag.id).collect();
  let mut push = sealed(&repository, &mut store, tags);
  let moves: Vec<Move> = (1..)
    .zip(&ids)
    .map(|(green, id)| repository.admit(&store, &push, green, Some(*id)).unwrap())
    .collect();
  repository.commit(&mut store, &mut push, &moves).unwrap();
  assert!(
    repository.derivations_due(),
    "every version left for its reader"
  );
  derive_all(&repository, &mut store);
  let before = repository.counters().due_looked;
  assert!(!repository.derivations_due(), "every version known");
  let looked = repository.counters().due_looked - before;
  assert_eq!(
    looked,
    0,
    "the question looked at {looked} of {} versions",
    1 + ids.len()
  );
  repository.forget_derived(&mut store).unwrap();
  assert!(
    repository.derivations_due(),
    "due again once the sets are let go"
  );
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Every version due derived as a fetch's request derives it (`slates_server::vcs_store::git_derive`): one
/// [`Repository::deriving_due`] queue, a unit a turn, each version kept as it comes; the refusal that ended it, if one did.
fn derived_due_in_turns(
  repository: &Repository,
  store: &mut ContentStore,
) -> Result<(), StoreRefused> {
  let mut deriving = repository.deriving_due(store);
  let mut clock = Ticking(0);
  loop {
    let quantum = crate::store::hook_view::Quantum {
      clock: &mut clock,
      ns: 0,
    };
    match repository.derive_turn(store, &mut deriving, quantum)? {
      Derived::More => {}
      Derived::Sets {
        green,
        version,
        sets,
      } => repository.keep_derived(store, (green, version), &sets)?,
      Derived::Done => return Ok(()),
    }
  }
}

/// Shape: the commit of [`line_with_old_tags`]'s line that green 1 is rewound to, well behind its tip.
const REWOUND_TO: usize = 10;

/// git/git's `git fetch` after a push answered `Pack(Store(Deferred))` (`slates_server::vcs_store::git_derive` dropped a
/// derivation refused as a cycle). Do: push [`line_with_old_tags`]'s line as green 1's create at its tip, then rewind
/// green 1 to the line's [`REWOUND_TO`]-th commit, both versions left for their first reader; derive every version due in
/// one queue, as a fetch's request does. Expect: no refusal; every version known; the rewound version reaching exactly
/// its commit's history and the first the whole line. Red before: the rewound version, its head the older commit, came
/// off the queue first, needed the first version still queued behind it, and the queue refused that as a version asked
/// twice (`StoreRefused::NoVersion`), leaving both unknown.
#[test]
fn a_version_due_that_another_needs_first_is_derived_first_never_refused_as_a_cycle() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (line, tip, _) = line_with_old_tags(format);
  let commit_ids: Vec<ObjectId> = line.iter().skip(2).step_by(3).map(|made| made.id).collect();
  let mut push = sealed(&repository, &mut store, line.clone());
  let created = repository.admit(&store, &push, 1, Some(tip)).unwrap();
  repository
    .commit(&mut store, &mut push, &[created])
    .unwrap();
  let mut push = sealed(&repository, &mut store, Vec::new());
  let rewound = repository
    .admit(&store, &push, 1, Some(commit_ids[REWOUND_TO]))
    .unwrap();
  repository
    .commit(&mut store, &mut push, &[rewound])
    .unwrap();
  assert_eq!(
    repository.counters().walked,
    0,
    "both left for their reader"
  );
  assert_eq!(derived_due_in_turns(&repository, &mut store), Ok(()));
  assert!(!repository.derivations_due(), "every version known");
  let whole = sorted(line.iter().map(|made| made.id).collect());
  let history = sorted(
    line[..3 * (REWOUND_TO + 1)]
      .iter()
      .map(|made| made.id)
      .collect(),
  );
  assert_eq!(
    ids(
      &repository,
      &store,
      &repository.reached(&store, 1, 0).unwrap()
    ),
    whole
  );
  assert_eq!(
    ids(
      &repository,
      &store,
      &repository.reached(&store, 1, 1).unwrap()
    ),
    history
  );
  repository.forget_derived(&mut store).unwrap();
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// The green and version the landing map gives each position of `positions`.
fn bringers(repository: &Repository, positions: &Positions) -> BTreeSet<Option<(u64, u64)>> {
  let mut found = BTreeSet::new();
  let mut from = 0;
  while let Some(position) = positions.next_from(from) {
    found.insert(repository.bringer_of(position));
    from = position + 1;
  }
  found
}

/// A-722 part 2 (a row holds nothing known only once its push lands; the version that brought an object is the
/// landing map's). Do: push a branch's first version, then a fast-forward to its second. Expect: every position the
/// first brought answered by green 1's version 0, every one the second brought by its version 1, and a position no
/// landing gave by none.
#[test]
fn the_landing_map_answers_the_version_that_brought_each_position() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (first, second, c1, c2) = wide(format);
  push_and_move(&mut repository, &mut store, first, &[(1, Some(c1.id))]).unwrap();
  push_and_move(&mut repository, &mut store, second, &[(1, Some(c2.id))]).unwrap();
  let d0 = repository.brought(&store, 1, 0).unwrap();
  let d1 = repository.brought(&store, 1, 1).unwrap();
  assert_eq!(bringers(&repository, &d0), BTreeSet::from([Some((1, 0))]));
  assert_eq!(bringers(&repository, &d1), BTreeSet::from([Some((1, 1))]));
  assert_eq!(repository.bringer_of(repository.next_position()), None);
  repository.release(&mut store).unwrap();
  assert!(store.is_empty() && store.used() == 0);
}

/// The positions of `objects`' rows.
fn positions_of(repository: &Repository, store: &ContentStore, objects: &[&Made]) -> Positions {
  Positions::of(
    objects
      .iter()
      .map(|object| repository.object(store, &object.id).unwrap().position)
      .collect(),
  )
}

/// A-614, §4.17.2 item 3 (a set made again from the newest green head below). Do: make ref 1 at a two-commit history,
/// make ref 2 at ref 1's head with nothing pushed, then make ref 3 at a new commit over that head. Expect: ref 2's
/// reached set ref 1's, found as a base with no object walked, and its D(0) empty, relative to the version it was made
/// at (A-850); ref 3's reached set ref 1's and the new commit's own three objects, the walk visiting only those, and
/// its D(0) those three alone (its base, ref 1's version 0, met by its admission's search back from the new commit).
#[test]
fn a_ref_made_at_another_refs_head_reuses_its_set_without_a_walk() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (mut objects, second, _, c2) = wide(format);
  objects.extend(second);
  push_and_move(&mut repository, &mut store, objects, &[(1, Some(c2.id))]).unwrap();
  let walked = repository.counters().walked;
  push_and_move(&mut repository, &mut store, Vec::new(), &[(2, Some(c2.id))]).unwrap();
  assert_eq!(repository.counters().walked, walked);
  assert_eq!(
    (
      repository.reached(&store, 2, 0),
      repository.brought(&store, 2, 0)
    ),
    (repository.reached(&store, 1, 0), Ok(Positions::new()))
  );
  let top3 = blob(format, b"three\n");
  let root4 = tree(format, &[(Mode::File, b"top", top3.id)]);
  let c4 = commit(format, root4.id, &[c2.id], 40);
  let pushed = vec![c4.clone(), root4.clone(), top3.clone()];
  push_and_move(&mut repository, &mut store, pushed, &[(3, Some(c4.id))]).unwrap();
  assert_eq!(repository.counters().walked, walked + 3);
  assert_eq!(repository.counters().bases_found, 2);
  let own = positions_of(&repository, &store, &[&c4, &root4, &top3]);
  let expected = repository.reached(&store, 1, 0).unwrap().union(&own);
  assert_eq!(
    (
      repository.brought(&store, 3, 0),
      repository.reached(&store, 3, 0)
    ),
    (Ok(own), Ok(expected))
  );
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Three commits in a line and a fourth over the first, each tree adding a file: `c1` to `c3`, then `c2b` over `c1`.
fn line_and_branch(format: ObjectFormat) -> [Vec<Made>; 4] {
  let (a, b, c, x) = (
    blob(format, b"a"),
    blob(format, b"b"),
    blob(format, b"c"),
    blob(format, b"x"),
  );
  let t1 = tree(format, &[(Mode::File, b"a", a.id)]);
  let t2 = tree(
    format,
    &[(Mode::File, b"a", a.id), (Mode::File, b"b", b.id)],
  );
  let t3 = tree(
    format,
    &[
      (Mode::File, b"a", a.id),
      (Mode::File, b"b", b.id),
      (Mode::File, b"c", c.id),
    ],
  );
  let t2b = tree(
    format,
    &[(Mode::File, b"a", a.id), (Mode::File, b"x", x.id)],
  );
  let c1 = commit(format, t1.id, &[], 1);
  let c2 = commit(format, t2.id, &[c1.id], 2);
  let c3 = commit(format, t3.id, &[c2.id], 3);
  let c2b = commit(format, t2b.id, &[c1.id], 4);
  [
    vec![c1, t1, a],
    vec![c2, t2, b],
    vec![c3, t3, c],
    vec![c2b, t2b, x],
  ]
}

/// A-614, §4.17.2 item 3 (a rewrite). Do: ref 1 at c1, c2, c3 in turn; ref 2 at c1; then ref 1 rewritten to c2b, a
/// commit over c1. Expect: the rewrite no fast-forward; D(3) only c2b and what it alone names; ref 1's reached set made
/// again from ref 2's (a base found), exactly what c2b reaches, c2's and c3's own objects gone from it.
#[test]
fn a_rewrite_brings_what_its_old_head_did_not_reach_and_makes_its_set_again() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let [first, second, third, rewritten] = line_and_branch(format);
  let heads: Vec<ObjectId> = [&first, &second, &third, &rewritten]
    .iter()
    .map(|objects| objects[0].id)
    .collect();
  for (objects, head) in [first.clone(), second, third].into_iter().zip(&heads) {
    push_and_move(&mut repository, &mut store, objects, &[(1, Some(*head))]).unwrap();
  }
  push_and_move(
    &mut repository,
    &mut store,
    Vec::new(),
    &[(2, Some(heads[0]))],
  )
  .unwrap();
  let before = repository.counters();
  let rewritten_ids = sorted(rewritten.iter().map(|object| object.id).collect());
  push_and_move(
    &mut repository,
    &mut store,
    rewritten.clone(),
    &[(1, Some(heads[3]))],
  )
  .unwrap();
  let after = repository.counters();
  assert_eq!(
    (after.fast_forwards, after.remade, after.bases_found),
    (
      before.fast_forwards,
      before.remade + 1,
      before.bases_found + 1
    )
  );
  assert_eq!(
    ids(
      &repository,
      &store,
      &repository.brought(&store, 1, 3).unwrap()
    ),
    rewritten_ids
  );
  let reaches = sorted(
    first
      .iter()
      .chain(&rewritten)
      .map(|object| object.id)
      .collect(),
  );
  assert_eq!(
    ids(&repository, &store, &reached_now(&repository, &store, 1)),
    reaches
  );
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// A-614, §4.17.2 item 6 (a deleted ref), A-850 (a version is made at the nearest version back, its own earlier ones
/// too). Do: make ref 1 at a commit, delete it, then make it again at the same commit. Expect: the deletion a version
/// with no head, nothing brought and nothing reached; made again at its own version 0, its reached set everything its
/// head reaches, D(2) nothing beyond that base, and its head and tree read back.
#[test]
fn a_deleted_ref_reaches_nothing_and_made_again_at_its_old_version_brings_nothing_beyond_it() {
  let format = ObjectFormat::Sha256;
  let mut store = store();
  let mut repository = Repository::new(format);
  let [first, ..] = line_and_branch(format);
  let (head, root) = (first[0].id, first[1].id);
  push_and_move(
    &mut repository,
    &mut store,
    first.clone(),
    &[(1, Some(head))],
  )
  .unwrap();
  assert_eq!(
    push_and_move(&mut repository, &mut store, Vec::new(), &[(1, None)]),
    Ok(vec![1])
  );
  assert_eq!(
    (
      repository.head(&store, 1, 1),
      repository.brought(&store, 1, 1).map(|set| set.len())
    ),
    (None, Ok(0))
  );
  assert!(repository.reached(&store, 1, 1).unwrap().is_empty());
  push_and_move(&mut repository, &mut store, Vec::new(), &[(1, Some(head))]).unwrap();
  let all = sorted(first.iter().map(|object| object.id).collect());
  assert_eq!(
    (
      ids(
        &repository,
        &store,
        &repository.brought(&store, 1, 2).unwrap()
      ),
      ids(
        &repository,
        &store,
        &repository.reached(&store, 1, 2).unwrap()
      )
    ),
    (Vec::new(), all)
  );
  assert_eq!(
    (repository.head(&store, 1, 2), repository.tree(&store, 1, 2)),
    (Some(head), Some(root))
  );
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// A commit over `d/e/z` (holding `deep`) and `top`.
fn nested(
  format: ObjectFormat,
  deep: &Made,
  top: &Made,
  parents: &[ObjectId],
  seconds: u64,
) -> Vec<Made> {
  let e = tree(format, &[(Mode::File, b"z", deep.id)]);
  let d = tree(format, &[(Mode::Directory, b"e", e.id)]);
  let root = tree(
    format,
    &[(Mode::Directory, b"d", d.id), (Mode::File, b"top", top.id)],
  );
  let head = commit(format, root.id, parents, seconds);
  vec![head, root, d, e, deep.clone(), top.clone()]
}

/// A-614, §4.17.2 item 5's read (a version's tree, no walk). Do: make a ref at a commit over nested directories, then
/// change one file deep in them; read each version's head and tree, and resolve paths. Expect: each version's head and
/// root tree as pushed; the deep path resolved to the old blob at version 0 and the new at version 1; a directory to
/// its subtree; a missing path, and one through a file, to nothing.
#[test]
fn a_versions_tree_is_read_from_its_rows_and_a_path_resolves_one_tree_a_component() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let (old, new, top) = (
    blob(format, b"old\n"),
    blob(format, b"new\n"),
    blob(format, b"top\n"),
  );
  let first = nested(format, &old, &top, &[], 1);
  let second = nested(format, &new, &top, &[first[0].id], 2);
  push_and_move(
    &mut repository,
    &mut store,
    first.clone(),
    &[(1, Some(first[0].id))],
  )
  .unwrap();
  push_and_move(
    &mut repository,
    &mut store,
    second.clone(),
    &[(1, Some(second[0].id))],
  )
  .unwrap();
  assert_eq!(
    (repository.head(&store, 1, 1), repository.tree(&store, 1, 1)),
    (Some(second[0].id), Some(second[1].id))
  );
  let file = |id: ObjectId| {
    Ok(Some(Found {
      mode: Mode::File.bits(),
      id,
    }))
  };
  assert_eq!(repository.entry(&store, 1, 0, b"d/e/z"), file(old.id));
  assert_eq!(repository.entry(&store, 1, 1, b"/d/e/z"), file(new.id));
  let directory = Found {
    mode: Mode::Directory.bits(),
    id: second[2].id,
  };
  assert_eq!(repository.entry(&store, 1, 1, b"d"), Ok(Some(directory)));
  assert_eq!(repository.entry(&store, 1, 1, b"d/missing"), Ok(None));
  assert_eq!(repository.entry(&store, 1, 1, b"top/inside"), Ok(None));
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// A-614, §4.17.1 "Objects" items 4 and 5. Do: abandon an admitted push, and admit an object under a false id. Expect:
/// the abandoned push leaves the store empty and the repository without a row or a version; the false id refused
/// `IdMismatch` naming the id claimed, with nothing stored.
#[test]
fn an_abandoned_push_leaves_nothing_and_a_false_claim_is_refused() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let repository = Repository::new(format);
  let [first, second, ..] = line_and_branch(format);
  let push = sealed(&repository, &mut store, first.clone());
  let admitted = repository.admit(&store, &push, 1, Some(first[0].id));
  assert!(admitted.is_ok() && !store.is_empty());
  push.abandon(&mut store).unwrap();
  assert!(store.is_empty());
  assert_eq!(
    (
      repository.versions(1),
      repository.object(&store, &first[0].id)
    ),
    (0, None)
  );
  let mut push = Push::new(format);
  let incoming = Incoming {
    kind: second[2].kind,
    claimed: Some(first[2].id),
    content: &second[2].content,
    depth: 0,
  };
  let refused: Result<_, PushRefused<Infallible>> =
    push.admit(&mut store, &repository.naming(), incoming);
  assert_eq!(refused, Err(PushRefused::IdMismatch { id: first[2].id }));
  assert!(store.is_empty() && push.is_empty());
}

/// A-614. Do: seal a push whose commit names a parent neither it nor the repository holds; admit a move before sealing;
/// seal a push made for the other format. Expect: `Missing` naming the parent; `Unsealed`; `ForeignPush`.
#[test]
fn a_missing_parent_an_unsealed_push_and_a_foreign_push_are_refused() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let repository = Repository::new(format);
  let [first, second, ..] = line_and_branch(format);
  let mut push = Push::new(format);
  push
    .admit_all(
      &mut store,
      &repository.naming(),
      &mut Source::new(second.clone()),
    )
    .unwrap();
  assert_eq!(
    repository.admit(&store, &push, 1, Some(second[0].id)),
    Err(StoreRefused::Unsealed)
  );
  assert_eq!(
    repository.seal(&store, &mut push),
    Err(StoreRefused::Missing { id: first[0].id })
  );
  push.abandon(&mut store).unwrap();
  let mut foreign = Push::new(ObjectFormat::Sha256);
  assert_eq!(
    repository.seal(&store, &mut foreign),
    Err(StoreRefused::ForeignPush)
  );
  assert!(store.is_empty());
}

/// A-614, §4.2. Do: admit two creates of one ref and commit both; then commit a push into a store whose budget has no
/// room left. Expect: the second create refused `Moved` (its ref moved since it was admitted); the commit past the
/// budget refused by the budget, with no row and no version written and the push still holding its objects, and the
/// store back as it was once the push is abandoned.
#[test]
fn a_stale_move_and_a_commit_past_the_budget_change_nothing() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let [first, second, ..] = line_and_branch(format);
  let mut one = sealed(&repository, &mut store, first.clone());
  let mut two = sealed(&repository, &mut store, first.clone());
  let move_one = repository
    .admit(&store, &one, 1, Some(first[0].id))
    .unwrap();
  let move_two = repository
    .admit(&store, &two, 1, Some(first[0].id))
    .unwrap();
  repository
    .commit(&mut store, &mut one, &[move_one])
    .unwrap();
  let stale = repository.commit(&mut store, &mut two, &[move_two]);
  assert_eq!(stale, Err(StoreRefused::Moved { green: 1 }));
  two.abandon(&mut store).unwrap();
  let used = store.used();
  let mut tight = sealed(&repository, &mut store, second.clone());
  let advance = repository
    .admit(&store, &tight, 1, Some(second[0].id))
    .unwrap();
  store.set_budget(store.used());
  let refused = repository.commit(&mut store, &mut tight, &[advance]);
  assert!(matches!(
    refused,
    Err(StoreRefused::Content(_) | StoreRefused::Index(_))
  ));
  assert_eq!(
    (
      repository.versions(1),
      repository.object(&store, &second[0].id)
    ),
    (1, None)
  );
  assert_eq!(tight.len(), second.len());
  tight.abandon(&mut store).unwrap();
  assert_eq!(store.used(), used);
  store.set_budget(BUDGET);
  repository.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Builds a packfile of whole entries (`(Kind, &[u8])`) plus optional `REF_DELTA` entries
/// (`(base_id, base_bytes, target_bytes)`) for reachability and `PackMeta` tests.
fn test_pack_bytes(
  format: ObjectFormat,
  whole: &[(Kind, &[u8])],
  ref_deltas: &[(ObjectId, &[u8], &[u8])],
) -> Vec<u8> {
  use std::io::Write as _;
  let count = u32::try_from(whole.len() + ref_deltas.len()).unwrap();
  let mut pack = Vec::new();
  crate::pack::put_header(count, &mut pack);
  for &(kind, content) in whole {
    let mut header = Vec::new();
    crate::entry::write(
      crate::entry::Header {
        representation: crate::entry::Representation::Whole(kind),
        size: u64::try_from(content.len()).unwrap(),
      },
      u64::try_from(pack.len()).unwrap(),
      &mut header,
    )
    .unwrap();
    pack.extend_from_slice(&header);
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(content).unwrap();
    pack.extend_from_slice(&enc.finish().unwrap());
  }
  for &(base_id, base_bytes, target_bytes) in ref_deltas {
    let delta = crate::store::delta_of(base_bytes, target_bytes).expect("delta");
    let mut header = Vec::new();
    crate::entry::write(
      crate::entry::Header {
        representation: crate::entry::Representation::RefDelta { base: base_id },
        size: u64::try_from(delta.len()).unwrap(),
      },
      u64::try_from(pack.len()).unwrap(),
      &mut header,
    )
    .unwrap();
    pack.extend_from_slice(&header);
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&delta).unwrap();
    pack.extend_from_slice(&enc.finish().unwrap());
  }
  let mut hasher = Hasher::pack_checksum(format);
  hasher.update(&pack);
  let trailer = hasher.finish().unwrap();
  pack.extend_from_slice(trailer.as_bytes());
  pack
}

/// Runs `receive::check` on a pack with `commands` against `repository`, admits every unpacked
/// object into a `Push`, transfers `Checked::reachability` and `has_external_ref_deltas`, and
/// returns `(checked, push)`.
fn check_and_load_pack(
  store: &mut ContentStore,
  repository: &Repository,
  pack: &[u8],
  commands: Vec<crate::receive::Command>,
) -> (crate::receive::Checked, Push) {
  let format = repository.format();
  let mut admission = Admission::new(u64::MAX);
  let mut reader = crate::unpack::Reader::new(format, &crate::unpack::NoIndex);
  reader.read(pack, &mut admission).unwrap();
  struct OutsideView<'a>(crate::store::views::IndexedObjects<'a>);
  impl crate::unpack::Outside for OutsideView<'_> {
    fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])> {
      crate::receive::Repository::object(&self.0, id)
    }
  }
  impl crate::receive::Repository for OutsideView<'_> {
    fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])> {
      crate::receive::Repository::object(&self.0, id)
    }
  }
  struct TestContents(Vec<Vec<u8>>);
  impl crate::unpack::Contents for TestContents {
    fn content(&self, at: usize, _id: &ObjectId) -> Option<std::borrow::Cow<'_, [u8]>> {
      self
        .0
        .get(at)
        .map(|b| std::borrow::Cow::Borrowed(b.as_slice()))
    }
  }
  let unpacked = {
    let outside = OutsideView(crate::store::views::IndexedObjects::new(
      repository,
      store,
      store.room(),
    ));
    reader.finish_with(&outside, &mut admission).unwrap()
  };
  let mut contents = TestContents(Vec::with_capacity(unpacked.objects.len()));
  let mut placed = Vec::with_capacity(unpacked.objects.len());
  let mut push = Push::new(format);
  push.extend_pack(store, pack).unwrap();
  for object in &unpacked.objects {
    placed.push(crate::unpack::Placed {
      offset: object.offset,
      kind: object.kind,
      id: object.id,
      stored: object.stored,
      chain: object.chain,
    });
    contents.0.push(object.content.clone());
    if repository.object(store, &object.id).is_some() {
      push.entry_at(object.offset, object.id);
    } else {
      let incoming = Incoming {
        kind: object.kind,
        claimed: Some(object.id),
        content: &object.content,
        depth: object.chain.as_ref().map_or(0, |c| c.depth),
      };
      push
        .admit_placed_named::<Infallible>(store, (incoming, object.offset), object.id)
        .unwrap();
    }
  }
  let kept = crate::unpack::Kept {
    objects: placed,
    checksum: unpacked.checksum,
    has_external_ref_deltas: unpacked.has_external_ref_deltas,
  };
  let request = crate::receive::Request {
    format,
    commands,
    requested: crate::receive::Requested::default(),
    shallow: Vec::new(),
    options: Vec::new(),
  };
  let outside = OutsideView(crate::store::views::IndexedObjects::new(
    repository,
    store,
    store.room(),
  ));
  let checked = crate::receive::check(
    request,
    Some(Ok(kept)),
    (&outside, &contents),
    &crate::receive::NoneHidden,
    &mut admission,
  )
  .unwrap();
  push.set_reachability(checked.reachability.clone());
  push.note_external_ref_deltas(checked.has_external_ref_deltas());
  (checked, push)
}

/// Commits a single-ref pack and returns the checked verdict plus committed [`Push`].
fn commit_single_ref_pack(
  store: &mut ContentStore,
  repository: &mut Repository,
  pack: &[u8],
  green: u64,
  command: crate::receive::Command,
) -> (crate::receive::Checked, Push) {
  let tip = command.new;
  let (checked, mut push) = check_and_load_pack(store, repository, pack, vec![command]);
  repository.seal(store, &mut push).unwrap();
  let mv = repository.admit(store, &push, green, Some(tip)).unwrap();
  repository.commit(store, &mut push, &[mv]).unwrap();
  (checked, push)
}

/// Checks clean initial push metadata and `whole_repo_reachable == true`.
fn assert_initial_clean_push(
  store: &mut ContentStore,
  repository: &mut Repository,
  c1: &Made,
  pack1: &[u8],
) {
  let zero = ObjectId::null(c1.id.format());
  let (checked1, _) = commit_single_ref_pack(
    store,
    repository,
    pack1,
    1,
    crate::receive::Command {
      old: zero,
      new: c1.id,
      name: b"refs/heads/main".to_vec(),
    },
  );
  assert_eq!(
    checked1.reachability,
    crate::store::PushReachability::Roots(vec![c1.id])
  );
  assert!(!checked1.has_external_ref_deltas());
  assert!(repository.whole_repo_reachable());
  let (_, meta1) = repository.single_pack().expect("single pack");
  assert_eq!(meta1.entry_count, 3);
  assert!(!meta1.has_external_ref_deltas);
}

/// Checks a fast-forward thin push with an external `REF_DELTA` against `b1`, returning `c2.id`.
fn assert_ff_thin_push_records_external_ref_delta(
  store: &mut ContentStore,
  repository: &mut Repository,
  b1: &Made,
  c1: &Made,
) -> ObjectId {
  let format = c1.id.format();
  let b2 = blob(
    format,
    b"alpha-content-0123456789abcdefghijklmnopqrstuvwxyz+2\n",
  );
  let t2 = tree(format, &[(Mode::File, b"a.txt", b2.id)]);
  let c2 = commit(format, t2.id, &[c1.id], 1_700_000_010);
  let pack2 = test_pack_bytes(
    format,
    &[(Kind::Tree, &t2.content), (Kind::Commit, &c2.content)],
    &[(b1.id, &b1.content, &b2.content)],
  );
  let (checked2, _) = commit_single_ref_pack(
    store,
    repository,
    &pack2,
    1,
    crate::receive::Command {
      old: c1.id,
      new: c2.id,
      name: b"refs/heads/main".to_vec(),
    },
  );
  assert!(checked2.has_external_ref_deltas());
  assert!(repository.whole_repo_reachable());
  assert!(repository.single_pack().is_none());
  assert!(
    repository
      .pack_metas()
      .any(|(_, meta)| meta.has_external_ref_deltas && meta.entry_count == 3)
  );
  c2.id
}

/// Checks a non-atomic two-ref push (false mid-push, true on completion) and force-push rewrite.
fn assert_non_atomic_push_and_force_rewrite(
  store: &mut ContentStore,
  repository: &mut Repository,
  c1_id: ObjectId,
  c2_id: ObjectId,
) {
  let format = c1_id.format();
  let zero = ObjectId::null(format);
  let b3 = blob(format, b"branch-a");
  let t3 = tree(format, &[(Mode::File, b"a", b3.id)]);
  let c3 = commit(format, t3.id, &[c2_id], 1_700_000_020);
  let b4 = blob(format, b"branch-b");
  let t4 = tree(format, &[(Mode::File, b"b", b4.id)]);
  let c4 = commit(format, t4.id, &[c2_id], 1_700_000_030);
  let pack3 = test_pack_bytes(
    format,
    &[
      (Kind::Blob, &b3.content),
      (Kind::Tree, &t3.content),
      (Kind::Commit, &c3.content),
      (Kind::Blob, &b4.content),
      (Kind::Tree, &t4.content),
      (Kind::Commit, &c4.content),
    ],
    &[],
  );
  let (_, mut push3) = check_and_load_pack(
    store,
    repository,
    &pack3,
    vec![
      crate::receive::Command {
        old: zero,
        new: c3.id,
        name: b"refs/heads/a".to_vec(),
      },
      crate::receive::Command {
        old: zero,
        new: c4.id,
        name: b"refs/heads/b".to_vec(),
      },
    ],
  );
  repository.seal(store, &mut push3).unwrap();
  let mv_a = repository.admit(store, &push3, 2, Some(c3.id)).unwrap();
  repository.commit(store, &mut push3, &[mv_a]).unwrap();
  assert!(
    !repository.whole_repo_reachable(),
    "mid non-atomic push must stay false while ref b's tip is still uncovered"
  );
  let mv_b = repository.admit(store, &push3, 3, Some(c4.id)).unwrap();
  repository.commit(store, &mut push3, &[mv_b]).unwrap();
  assert!(
    repository.whole_repo_reachable(),
    "completed non-atomic push must recover whole_repo_reachable == true"
  );

  // Force-push (non-FF rewrite) flips to false permanently.
  let mv_rewrite = repository.admit(store, &push3, 2, Some(c1_id)).unwrap();
  repository.commit(store, &mut push3, &[mv_rewrite]).unwrap();
  assert!(!repository.whole_repo_reachable());
}

/// Checks that deleting a ref flips a clean repository's `whole_repo_reachable` to false.
fn assert_delete_flips_whole_repo_reachable(format: ObjectFormat, c1_id: ObjectId, pack1: &[u8]) {
  let zero = ObjectId::null(format);
  let mut store_del = store_with_budget();
  let mut repo_del = Repository::new(format);
  let (_, mut push_d) = commit_single_ref_pack(
    &mut store_del,
    &mut repo_del,
    pack1,
    1,
    crate::receive::Command {
      old: zero,
      new: c1_id,
      name: b"refs/heads/main".to_vec(),
    },
  );
  assert!(repo_del.whole_repo_reachable());
  let mv_del = repo_del.admit(&store_del, &push_d, 1, None).unwrap();
  repo_del
    .commit(&mut store_del, &mut push_d, &[mv_del])
    .unwrap();
  assert!(!repo_del.whole_repo_reachable());
  repo_del.release(&mut store_del).unwrap();
}

/// Checks that a single unreachable orphan object in a pushed pack flips `whole_repo_reachable` to
/// false.
fn assert_orphan_object_flips_whole_repo_reachable(
  format: ObjectFormat,
  b1: &Made,
  t1: &Made,
  c1: &Made,
  orphan: &Made,
) {
  let zero = ObjectId::null(format);
  let mut st = store_with_budget();
  let mut rp = Repository::new(format);
  let pack = test_pack_bytes(
    format,
    &[
      (Kind::Blob, &b1.content),
      (Kind::Tree, &t1.content),
      (Kind::Commit, &c1.content),
      (orphan.kind, &orphan.content),
    ],
    &[],
  );
  let (checked, _) = commit_single_ref_pack(
    &mut st,
    &mut rp,
    &pack,
    1,
    crate::receive::Command {
      old: zero,
      new: c1.id,
      name: b"refs/heads/main".to_vec(),
    },
  );
  assert_eq!(
    checked.reachability,
    crate::store::PushReachability::HasUnreachable,
    "orphan {:?} must be detected by zero-indegree check",
    orphan.kind
  );
  assert!(!rp.whole_repo_reachable());
  rp.release(&mut st).unwrap();
}

/// R4 / Wave-4B Commit 1. Do: push a clean pack, a fast-forward thin pack with an external
/// `REF_DELTA`, a non-atomic two-ref pack committed one green at a time, then test orphan blob,
/// orphan tree, orphan commit, non-FF rewrite, and delete. Expect: `whole_repo_reachable` stays
/// true across clean/FF/completed non-atomic pushes (false mid-non-atomic push), `PackMeta`
/// records exact `entry_count` and `has_external_ref_deltas`, and any orphan, non-FF rewrite, or
/// delete flips `whole_repo_reachable` to false.
#[test]
fn whole_repo_reachable_and_pack_meta_track_clean_non_atomic_orphan_and_rewrite() {
  let format = ObjectFormat::Sha1;

  // 1. Clean initial push + fast-forward thin push + non-atomic 2-ref push + force-push rewrite.
  let mut store = store();
  let mut repository = Repository::new(format);
  assert!(repository.whole_repo_reachable());
  let b1 = blob(
    format,
    b"alpha-content-0123456789abcdefghijklmnopqrstuvwxyz\n",
  );
  let t1 = tree(format, &[(Mode::File, b"a.txt", b1.id)]);
  let c1 = commit(format, t1.id, &[], 1_700_000_000);
  let pack1 = test_pack_bytes(
    format,
    &[
      (Kind::Blob, &b1.content),
      (Kind::Tree, &t1.content),
      (Kind::Commit, &c1.content),
    ],
    &[],
  );
  assert_initial_clean_push(&mut store, &mut repository, &c1, &pack1);
  let c2_id = assert_ff_thin_push_records_external_ref_delta(&mut store, &mut repository, &b1, &c1);
  assert_non_atomic_push_and_force_rewrite(&mut store, &mut repository, c1.id, c2_id);
  assert!(!repository.whole_repo_reachable());
  repository.release(&mut store).unwrap();

  // 2. Delete flips clean repo to false.
  assert_delete_flips_whole_repo_reachable(format, c1.id, &pack1);

  // 3. Single unreachable orphan blob / tree / commit in pushed pack flips to false.
  let orphan_blob = blob(format, b"secret-orphan-blob");
  let orphan_tree = tree(format, &[(Mode::File, b"o", b1.id)]);
  let orphan_commit = commit(format, t1.id, &[], 1_700_000_999);
  for orphan in [&orphan_blob, &orphan_tree, &orphan_commit] {
    assert_orphan_object_flips_whole_repo_reachable(format, &b1, &t1, &c1, orphan);
  }
}

fn store_with_budget() -> ContentStore {
  ContentStore::new(BUDGET, WINDOW).expect("store")
}

/// R4 / Wave-4B Commit 1. Do: negotiate an incremental fetch (`have c1`, `want c2`) before
/// `derive_for_read` has derived version 0/1's `D(k)` sets. Expect: `one_round` skips underived
/// versions (`one_round == 0`) without failing `Deferred`, falling back to `Selecting` and
/// returning the exact objects after `c1`.
#[test]
fn one_round_skips_underived_versions_and_falls_back_cleanly() {
  let format = ObjectFormat::Sha1;
  let mut store = store();
  let mut repository = Repository::new(format);
  let [first, second, ..] = line_and_branch(format);
  let mut p1 = sealed(&repository, &mut store, first.clone());
  let mv1 = repository.admit(&store, &p1, 1, Some(first[0].id)).unwrap();
  repository.commit(&mut store, &mut p1, &[mv1]).unwrap();
  let mut p2 = sealed(&repository, &mut store, second.clone());
  let mv2 = repository
    .admit(&store, &p2, 1, Some(second[0].id))
    .unwrap();
  repository.commit(&mut store, &mut p2, &[mv2]).unwrap();
  assert!(
    repository.derivations_due(),
    "versions must still be underived before incremental fetch"
  );
  let refs = [crate::store::NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];
  let graph = crate::store::StoreGraph::new(&repository, &store, &refs);
  let request = crate::negotiation::Request {
    wants: &[second[0].id],
    haves: &[first[0].id],
    done: true,
    wait_for_done: false,
    shallow: &[],
    deepen: None,
    filter: None,
    sparse: None,
    include_tag: false,
    thin: false,
  };
  let outcome =
    crate::negotiation::negotiate(&graph, &request, &mut Admission::new(u64::MAX)).unwrap();
  assert!(
    graph.fault().is_none(),
    "no Deferred fault on underived graph"
  );
  assert_eq!(outcome.counters.one_round, 0);
  let crate::negotiation::Answer::Pack(pack) = outcome.answer else {
    panic!("expected Pack answer");
  };
  let sent_ids: BTreeSet<ObjectId> = pack
    .objects
    .iter()
    .map(|pos| repository.id_at(&store, pos).unwrap())
    .collect();
  let expected: BTreeSet<ObjectId> = second.iter().map(|m| m.id).collect();
  assert_eq!(sent_ids, expected);
  repository.release(&mut store).unwrap();
}

/// Encodes a protocol v2 `fetch` request body for tests, with optional `have` lines.
fn v2_fetch_request_with_haves(
  wants: &[ObjectId],
  haves: &[ObjectId],
  filter: Option<&str>,
  ofs_delta: bool,
) -> Vec<u8> {
  let mut req = Vec::new();
  crate::pktline::write(crate::pktline::Packet::Data(b"command=fetch\n"), &mut req).unwrap();
  crate::pktline::write(
    crate::pktline::Packet::Data(b"object-format=sha1\n"),
    &mut req,
  )
  .unwrap();
  crate::pktline::write(crate::pktline::Packet::Delim, &mut req).unwrap();
  if ofs_delta {
    crate::pktline::write(crate::pktline::Packet::Data(b"ofs-delta\n"), &mut req).unwrap();
  }
  if let Some(spec) = filter {
    let line = format!("filter {spec}\n");
    crate::pktline::write(crate::pktline::Packet::Data(line.as_bytes()), &mut req).unwrap();
  }
  for want in wants {
    let line = format!("want {want}\n");
    crate::pktline::write(crate::pktline::Packet::Data(line.as_bytes()), &mut req).unwrap();
  }
  for have in haves {
    let line = format!("have {have}\n");
    crate::pktline::write(crate::pktline::Packet::Data(line.as_bytes()), &mut req).unwrap();
  }
  crate::pktline::write(crate::pktline::Packet::Data(b"done\n"), &mut req).unwrap();
  crate::pktline::write(crate::pktline::Packet::Flush, &mut req).unwrap();
  req
}

/// Encodes a protocol v2 `fetch` request body for tests.
fn v2_fetch_request(wants: &[ObjectId], filter: Option<&str>, ofs_delta: bool) -> Vec<u8> {
  v2_fetch_request_with_haves(wants, &[], filter, ofs_delta)
}

/// Drives `upload::serve_in_turns` to completion, returning the raw pack bytes and final
/// `UploadCounters`.
fn run_v2_clone(
  repository: &Repository,
  store: &ContentStore,
  refs: &[crate::store::NamedRef<'_>],
  request: &[u8],
) -> (Vec<u8>, UploadCounters) {
  let served = crate::upload::Served {
    repository,
    store,
    refs,
    head: b"refs/heads/main",
  };
  let mut clock = Ticks(0);
  let mut packs = crate::upload::Fragments {
    clock: &mut clock,
    exchange: EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut admission = Admission::new(u64::MAX);
  let mut answer = crate::upload::serve_in_turns(
    &served,
    crate::http::Version::V2,
    crate::upload::Asked::Request(request),
    &mut packs,
    &mut admission,
  );
  assert_eq!(answer.refusal(), None, "unexpected refusal");
  let mut wire = Vec::new();
  loop {
    let mut chunk = Vec::new();
    let written = answer.write(&served, &mut packs, &mut admission, &mut chunk, 1 << 20);
    wire.extend_from_slice(&chunk);
    if written == crate::upload::Written::End {
      break;
    }
  }
  assert_eq!(answer.refusal(), None, "refusal mid-stream");
  let counters = answer
    .pack_source()
    .map_or_else(UploadCounters::default, |p| p.counters());
  let pack = extract_v2_pack_bytes(&wire);
  (pack, counters)
}

/// Extracts band-1 pack bytes from a protocol v2 `fetch` response.
fn extract_v2_pack_bytes(wire: &[u8]) -> Vec<u8> {
  let mut rest = wire;
  let mut offset = 0_u64;
  let mut in_pack = false;
  let mut pack = Vec::new();
  while !rest.is_empty() {
    let (packet, consumed) = crate::pktline::read(rest, offset).unwrap().unwrap();
    offset = offset.saturating_add(u64::try_from(consumed).unwrap());
    rest = rest.get(consumed..).unwrap();
    if let crate::pktline::Packet::Data(data) = packet {
      if !in_pack {
        if data == b"packfile\n" {
          in_pack = true;
        }
      } else if data.first() == Some(&1) {
        pack.extend_from_slice(&data[1..]);
      }
    }
  }
  pack
}

/// Unpacks raw pack bytes and returns the set of object ids and their kinds.
fn unpack_ids_and_kinds(format: ObjectFormat, pack: &[u8]) -> Vec<(ObjectId, Kind)> {
  let unpacked = crate::unpack::read_whole(
    pack,
    format,
    &crate::unpack::NoIndex,
    &mut Admission::new(u64::MAX),
  )
  .expect("valid pack");
  unpacked
    .objects
    .into_iter()
    .map(|o| (o.id, o.kind))
    .collect()
}

/// Unpacks raw pack bytes and returns the set of object ids.
fn unpacked_id_set(format: ObjectFormat, pack: &[u8]) -> BTreeSet<ObjectId> {
  unpack_ids_and_kinds(format, pack)
    .into_iter()
    .map(|(id, _)| id)
    .collect()
}

/// Shared two-commit clean fixture for Wave-4B Path A / Path B trap verification.
struct TrapFixture {
  format: ObjectFormat,
  b1: Made,
  t1: Made,
  c1: Made,
  b2: Made,
  t2: Made,
  c2: Made,
  pack1: Vec<u8>,
  full_objs: BTreeSet<ObjectId>,
  blobless_ids: BTreeSet<ObjectId>,
}

impl TrapFixture {
  fn build(format: ObjectFormat) -> Self {
    let b1 = blob(format, b"hello-world-file-body-0123456789\n");
    let t1 = tree(format, &[(Mode::File, b"readme.txt", b1.id)]);
    let c1 = commit(format, t1.id, &[], 1_700_000_000);
    let b2 = blob(format, b"hello-world-file-body-0123456789-v2\n");
    let t2 = tree(format, &[(Mode::File, b"readme.txt", b2.id)]);
    let c2 = commit(format, t2.id, &[c1.id], 1_700_000_010);
    let pack1 = test_pack_bytes(
      format,
      &[
        (Kind::Blob, &b1.content),
        (Kind::Tree, &t1.content),
        (Kind::Commit, &c1.content),
        (Kind::Blob, &b2.content),
        (Kind::Tree, &t2.content),
        (Kind::Commit, &c2.content),
      ],
      &[],
    );
    let full_objs = [b1.id, t1.id, c1.id, b2.id, t2.id, c2.id]
      .into_iter()
      .collect();
    let blobless_ids = [t1.id, c1.id, t2.id, c2.id].into_iter().collect();
    Self {
      format,
      b1,
      t1,
      c1,
      b2,
      t2,
      c2,
      pack1,
      full_objs,
      blobless_ids,
    }
  }
}

/// Verifies Path A (verbatim direct pack stream), Path B (`--filter=blob:none`), and Trap 7a
/// (`!ofs-delta` fallback) on a clean single-pack repository.
fn assert_single_pack_paths_and_no_ofs_delta(
  fx: &TrapFixture,
  repo: &Repository,
  st: &ContentStore,
  visible_all: &[crate::store::NamedRef<'_>],
) {
  let (full_pack, full_counters) = run_v2_clone(
    repo,
    st,
    visible_all,
    &v2_fetch_request(&[fx.c2.id], None, true),
  );
  assert_eq!(full_counters.direct_pack_streams, 1, "Path A must fire");
  assert_eq!(full_counters.whole_repo_filtered_clones, 0);
  assert_eq!(
    full_pack, fx.pack1,
    "Path A streams verified pack bytes verbatim"
  );
  assert_eq!(unpacked_id_set(fx.format, &full_pack), fx.full_objs);

  let (blobless_pack, blobless_counters) = run_v2_clone(
    repo,
    st,
    visible_all,
    &v2_fetch_request(&[fx.c2.id], Some("blob:none"), true),
  );
  assert_eq!(blobless_counters.direct_pack_streams, 0);
  assert_eq!(
    blobless_counters.whole_repo_filtered_clones, 1,
    "Path B must fire on cold blobless clone"
  );
  assert!(
    blobless_counters.single_window_reused > 0,
    "single-window fast reuse must fire on cold blobless clone; got {blobless_counters:?}"
  );
  let blobless_objs = unpack_ids_and_kinds(fx.format, &blobless_pack);
  assert!(
    blobless_objs.iter().all(|(_, kind)| *kind != Kind::Blob),
    "blobless pack must contain zero blobs"
  );
  let blobless_ids: BTreeSet<ObjectId> = blobless_objs.into_iter().map(|(id, _)| id).collect();
  assert_eq!(blobless_ids, fx.blobless_ids);
}

/// Verifies Trap 7a: `!ofs-delta` bypasses Path A while still emitting every object.
fn assert_no_ofs_delta_bypasses_path_a(
  fx: &TrapFixture,
  repo: &Repository,
  st: &ContentStore,
  visible_all: &[crate::store::NamedRef<'_>],
) {
  let (no_ofs_pack, no_ofs_counters) = run_v2_clone(
    repo,
    st,
    visible_all,
    &v2_fetch_request(&[fx.c2.id], None, false),
  );
  assert_eq!(no_ofs_counters.direct_pack_streams, 0);
  assert_eq!(unpacked_id_set(fx.format, &no_ofs_pack), fx.full_objs);
}

/// Drains `answer` into `wire` until `Written::End`.
fn drain_v2_answer<P: crate::upload::PackSource>(
  answer: &mut crate::upload::Answer<P::Pack>,
  served: &crate::upload::Served<'_>,
  packs: &mut P,
  admission: &mut Admission,
  wire: &mut Vec<u8>,
) {
  loop {
    let mut chunk = Vec::new();
    let written = answer.write(served, packs, admission, &mut chunk, 1 << 20);
    wire.extend_from_slice(&chunk);
    if written == crate::upload::Written::End {
      break;
    }
  }
}

/// Verifies Trap 7b: an evicted `Away` pack window stops Path A cleanly and resumes verbatim once
/// brought back.
fn assert_evicted_away_window_resumes_path_a(
  fx: &TrapFixture,
  repo: &Repository,
  st: &mut ContentStore,
  visible_all: &[crate::store::NamedRef<'_>],
) {
  let (pack_id, pack_meta) = repo.single_pack().expect("single pack");
  let first_win = st.object_layout(&pack_id)[0].0;
  let first_bytes = st
    .window_at(&pack_id, pack_meta.len, 0)
    .unwrap()
    .into_owned();
  assert!(st.mark_landed(&first_win));
  st.let_go_landed(&first_win, None).unwrap();

  let served_away = crate::upload::Served {
    repository: repo,
    store: st,
    refs: visible_all,
    head: b"refs/heads/main",
  };
  let mut clock = Ticks(0);
  let mut packs_away = crate::upload::Fragments {
    clock: &mut clock,
    exchange: EXCHANGE,
    quantum_ns: u64::MAX,
  };
  let mut admission = Admission::new(u64::MAX);
  let req_away = v2_fetch_request(&[fx.c2.id], None, true);
  let mut answer_away = crate::upload::serve_in_turns(
    &served_away,
    crate::http::Version::V2,
    crate::upload::Asked::Request(&req_away),
    &mut packs_away,
    &mut admission,
  );
  let mut wire_away = Vec::new();
  let mut chunk = Vec::new();
  let status = answer_away.write(
    &served_away,
    &mut packs_away,
    &mut admission,
    &mut chunk,
    1 << 20,
  );
  wire_away.extend_from_slice(&chunk);
  let stopped = (status != crate::upload::Written::End)
    .then(|| answer_away.pack_source())
    .flatten()
    .filter(|pack_stream| pack_stream.is_waiting())
    .and_then(|pack_stream| pack_stream.pack_reads().1);
  assert!(
    stopped.is_some(),
    "evicted pack window must trigger Away stop and Waited token on Path A"
  );

  st.bring_back(&first_win, &first_bytes).unwrap();
  let served_back = crate::upload::Served {
    repository: repo,
    store: st,
    refs: visible_all,
    head: b"refs/heads/main",
  };
  drain_v2_answer(
    &mut answer_away,
    &served_back,
    &mut packs_away,
    &mut admission,
    &mut wire_away,
  );
  assert_eq!(answer_away.refusal(), None);
  assert_eq!(extract_v2_pack_bytes(&wire_away), fx.pack1);
}

/// Verifies Traps 7c, 3, and 2: multi-pack clean FF, `PolicyHidden` ref isolation on full and
/// blobless clones, and force-push orphan exclusion.
fn assert_multipack_hidden_ref_and_force_push_traps(
  fx: &TrapFixture,
  repo: &mut Repository,
  st: &mut ContentStore,
  visible_all: &[crate::store::NamedRef<'_>],
) {
  let zero = ObjectId::null(fx.format);
  let b_sec = blob(fx.format, b"top-secret-branch-data");
  let t_sec = tree(fx.format, &[(Mode::File, b"secret.txt", b_sec.id)]);
  let c_sec = commit(fx.format, t_sec.id, &[fx.c2.id], 1_700_000_020);
  let pack2 = test_pack_bytes(
    fx.format,
    &[
      (Kind::Blob, &b_sec.content),
      (Kind::Tree, &t_sec.content),
      (Kind::Commit, &c_sec.content),
    ],
    &[],
  );
  let (_, mut push2) = commit_single_ref_pack(
    st,
    repo,
    &pack2,
    2,
    crate::receive::Command {
      old: zero,
      new: c_sec.id,
      name: b"refs/heads/secret".to_vec(),
    },
  );
  assert!(repo.whole_repo_reachable());

  let visible_both = [
    crate::store::NamedRef {
      name: b"refs/heads/main",
      green: 1,
    },
    crate::store::NamedRef {
      name: b"refs/heads/secret",
      green: 2,
    },
  ];
  let (multi_pack, multi_counters) = run_v2_clone(
    repo,
    st,
    &visible_both,
    &v2_fetch_request(&[fx.c2.id, c_sec.id], None, true),
  );
  assert_eq!(multi_counters.direct_pack_streams, 0);
  assert_eq!(unpacked_id_set(fx.format, &multi_pack).len(), 9);

  assert_hidden_ref_isolation(fx, repo, st, visible_all);

  // Trap 2: Force-push resets `secret` back to c1 -> c_sec/t_sec/b_sec must not be emitted.
  let mv_ff_back = repo.admit(st, &push2, 2, Some(fx.c1.id)).unwrap();
  repo.commit(st, &mut push2, &[mv_ff_back]).unwrap();
  assert!(!repo.whole_repo_reachable());
  let (post_fp, post_fp_c) = run_v2_clone(
    repo,
    st,
    &visible_both,
    &v2_fetch_request(&[fx.c2.id, fx.c1.id], None, true),
  );
  assert_eq!(post_fp_c.direct_pack_streams, 0);
  assert_eq!(
    unpacked_id_set(fx.format, &post_fp),
    fx.full_objs,
    "orphaned post-force-push objects must not be emitted"
  );
}

/// Verifies Trap 3 (`PolicyHidden`): omitting `secret` from `served.refs` disables whole-repo fast
/// paths and never leaks hidden objects on full or blobless clones.
fn assert_hidden_ref_isolation(
  fx: &TrapFixture,
  repo: &Repository,
  st: &ContentStore,
  visible_all: &[crate::store::NamedRef<'_>],
) {
  let (hid_full, hid_full_c) = run_v2_clone(
    repo,
    st,
    visible_all,
    &v2_fetch_request(&[fx.c2.id], None, true),
  );
  assert_eq!(hid_full_c.direct_pack_streams, 0);
  assert_eq!(
    unpacked_id_set(fx.format, &hid_full),
    fx.full_objs,
    "hidden ref objects must never leak"
  );
  let (hid_bl, hid_bl_c) = run_v2_clone(
    repo,
    st,
    visible_all,
    &v2_fetch_request(&[fx.c2.id], Some("blob:none"), true),
  );
  assert_eq!(hid_bl_c.whole_repo_filtered_clones, 0);
  assert_eq!(
    unpacked_id_set(fx.format, &hid_bl),
    fx.blobless_ids,
    "hidden ref trees/commits must never leak"
  );
}

/// Verifies Trap 1: unreachable orphan blob and commit in a pushed pack are never emitted on full
/// or blobless clones.
fn assert_orphan_pack_exclusion(fx: &TrapFixture, visible_all: &[crate::store::NamedRef<'_>]) {
  let zero = ObjectId::null(fx.format);
  let orphan_blob = blob(fx.format, b"orphan-secret-blob");
  let orphan_commit = commit(fx.format, fx.t1.id, &[], 1_700_000_999);
  let pack_orphan = test_pack_bytes(
    fx.format,
    &[
      (Kind::Blob, &fx.b1.content),
      (Kind::Tree, &fx.t1.content),
      (Kind::Commit, &fx.c1.content),
      (Kind::Blob, &orphan_blob.content),
      (Kind::Commit, &orphan_commit.content),
    ],
    &[],
  );
  let mut st_o = store_with_budget();
  let mut repo_o = Repository::new(fx.format);
  let _ = commit_single_ref_pack(
    &mut st_o,
    &mut repo_o,
    &pack_orphan,
    1,
    crate::receive::Command {
      old: zero,
      new: fx.c1.id,
      name: b"refs/heads/main".to_vec(),
    },
  );
  assert!(!repo_o.whole_repo_reachable());
  let (o_full, o_full_c) = run_v2_clone(
    &repo_o,
    &st_o,
    visible_all,
    &v2_fetch_request(&[fx.c1.id], None, true),
  );
  assert_eq!(o_full_c.direct_pack_streams, 0);
  assert_eq!(
    unpacked_id_set(fx.format, &o_full),
    [fx.b1.id, fx.t1.id, fx.c1.id].into_iter().collect()
  );
  let (o_bl, o_bl_c) = run_v2_clone(
    &repo_o,
    &st_o,
    visible_all,
    &v2_fetch_request(&[fx.c1.id], Some("blob:none"), true),
  );
  assert_eq!(o_bl_c.whole_repo_filtered_clones, 0);
  assert_eq!(
    unpacked_id_set(fx.format, &o_bl),
    [fx.t1.id, fx.c1.id].into_iter().collect()
  );
  repo_o.release(&mut st_o).unwrap();
}

/// Verifies `object:type={blob,tree,tag}` parity between Path B and the negotiation slow path
/// (forced by an unknown `have`), matching Git 2.56.1's `NOT_USER_GIVEN` rule: wanted tip commits
/// and wanted tag chains (plus their peeled commit) are always included when sent, while
/// `have c2` omits `c2` from the pack.
fn assert_object_type_path_b_matches_slow_path(
  fx: &TrapFixture,
  repo: &Repository,
  st: &ContentStore,
  visible_all: &[crate::store::NamedRef<'_>],
) {
  let unknown = blob(fx.format, b"unknown-have-forcing-slow-path\n").id;
  let all_objs = unpack_ids_and_kinds(fx.format, &fx.pack1);
  let cases = [
    ("object:type=blob", Kind::Blob),
    ("object:type=tree", Kind::Tree),
    ("object:type=tag", Kind::Tag),
  ];
  for (spec, kept_kind) in cases {
    let mut expected: BTreeSet<ObjectId> = all_objs
      .iter()
      .filter(|(_, kind)| *kind == kept_kind)
      .map(|(id, _)| *id)
      .collect();
    expected.insert(fx.c2.id);
    let (fast, fast_c) = run_v2_clone(
      repo,
      st,
      visible_all,
      &v2_fetch_request(&[fx.c2.id], Some(spec), true),
    );
    let (slow, slow_c) = run_v2_clone(
      repo,
      st,
      visible_all,
      &v2_fetch_request_with_haves(&[fx.c2.id], &[unknown], Some(spec), true),
    );
    assert_eq!(fast_c.whole_repo_filtered_clones, 1, "{spec}: Path B");
    assert_eq!(slow_c.whole_repo_filtered_clones, 0, "{spec}: slow path");
    assert_eq!(unpacked_id_set(fx.format, &fast), expected, "{spec} fast");
    assert_eq!(unpacked_id_set(fx.format, &slow), expected, "{spec} slow");
  }
  assert_object_type_wanted_tag_peels_to_sent_commit(fx);
}

/// Verifies `object:type=blob` parity for a wanted annotated tag pointing to a commit: Path B and
/// the slow path both send tag + peeled commit + blobs, whereas adding `have c2` sends only the
/// tag (matching `git 2.56.1` `pack-objects --revs`).
fn assert_object_type_wanted_tag_peels_to_sent_commit(fx: &TrapFixture) {
  let zero = ObjectId::null(fx.format);
  let tag_text = format!(
    "object {}\ntype commit\ntag v1\ntagger A U Thor <author@example.com> 1700000030 +0000\n\nrelease\n",
    fx.c2.id
  );
  let tag = made(fx.format, Kind::Tag, tag_text.into_bytes());
  let pack = test_pack_bytes(
    fx.format,
    &[
      (Kind::Blob, &fx.b1.content),
      (Kind::Tree, &fx.t1.content),
      (Kind::Commit, &fx.c1.content),
      (Kind::Blob, &fx.b2.content),
      (Kind::Tree, &fx.t2.content),
      (Kind::Commit, &fx.c2.content),
      (Kind::Tag, &tag.content),
    ],
    &[],
  );
  let mut st = store_with_budget();
  let mut repo = Repository::new(fx.format);
  let _ = commit_single_ref_pack(
    &mut st,
    &mut repo,
    &pack,
    1,
    crate::receive::Command {
      old: zero,
      new: tag.id,
      name: b"refs/tags/v1".to_vec(),
    },
  );
  let refs = [crate::store::NamedRef {
    name: b"refs/tags/v1",
    green: 1,
  }];
  let unknown = blob(fx.format, b"unknown-tag-have\n").id;
  let (fast, fast_c) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request(&[tag.id], Some("object:type=blob"), true),
  );
  let (slow, slow_c) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request_with_haves(&[tag.id], &[unknown], Some("object:type=blob"), true),
  );
  let (had, _) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request_with_haves(&[tag.id], &[fx.c2.id], Some("object:type=blob"), true),
  );
  let expected: BTreeSet<ObjectId> = [fx.b1.id, fx.b2.id, fx.c2.id, tag.id].into_iter().collect();
  assert_eq!(fast_c.whole_repo_filtered_clones, 1);
  assert_eq!(slow_c.whole_repo_filtered_clones, 0);
  assert_eq!(unpacked_id_set(fx.format, &fast), expected);
  assert_eq!(unpacked_id_set(fx.format, &slow), expected);
  assert_eq!(
    unpacked_id_set(fx.format, &had),
    [tag.id].into_iter().collect(),
    "have c2 must omit peeled commit even when wanted via tag"
  );
  repo.release(&mut st).unwrap();
  assert_object_type_nested_tag_peels_to_sent_commit(fx);
}

/// N3 (`w4b-r2-claude`): verifies `object:type=blob` parity for a nested annotated tag chain
/// (`v2 -> v1 -> c2`): Path B and the slow path both send `{b1, b2, c2, v1, v2}`, whereas adding
/// `have c2` sends only `{v1, v2}` and omits `c2` (matching real `git 2.56.1` `pack-objects
/// --revs`).
fn assert_object_type_nested_tag_peels_to_sent_commit(fx: &TrapFixture) {
  let zero = ObjectId::null(fx.format);
  let v1_text = format!(
    "object {}\ntype commit\ntag v1\ntagger A U Thor <author@example.com> 1700000030 +0000\n\ninner\n",
    fx.c2.id
  );
  let v1 = made(fx.format, Kind::Tag, v1_text.into_bytes());
  let v2_text = format!(
    "object {}\ntype tag\ntag v2\ntagger A U Thor <author@example.com> 1700000040 +0000\n\nouter\n",
    v1.id
  );
  let v2 = made(fx.format, Kind::Tag, v2_text.into_bytes());
  let pack = test_pack_bytes(
    fx.format,
    &[
      (Kind::Blob, &fx.b1.content),
      (Kind::Tree, &fx.t1.content),
      (Kind::Commit, &fx.c1.content),
      (Kind::Blob, &fx.b2.content),
      (Kind::Tree, &fx.t2.content),
      (Kind::Commit, &fx.c2.content),
      (Kind::Tag, &v1.content),
      (Kind::Tag, &v2.content),
    ],
    &[],
  );
  let mut st = store_with_budget();
  let mut repo = Repository::new(fx.format);
  let _ = commit_single_ref_pack(
    &mut st,
    &mut repo,
    &pack,
    1,
    crate::receive::Command {
      old: zero,
      new: v2.id,
      name: b"refs/tags/v2".to_vec(),
    },
  );
  let refs = [crate::store::NamedRef {
    name: b"refs/tags/v2",
    green: 1,
  }];
  let unknown = blob(fx.format, b"unknown-nested-tag-have\n").id;
  let (fast, fast_c) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request(&[v2.id], Some("object:type=blob"), true),
  );
  let (slow, slow_c) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request_with_haves(&[v2.id], &[unknown], Some("object:type=blob"), true),
  );
  let (had, _) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request_with_haves(&[v2.id], &[fx.c2.id], Some("object:type=blob"), true),
  );
  let expected: BTreeSet<ObjectId> = [fx.b1.id, fx.b2.id, fx.c2.id, v1.id, v2.id]
    .into_iter()
    .collect();
  assert_eq!(fast_c.whole_repo_filtered_clones, 1);
  assert_eq!(slow_c.whole_repo_filtered_clones, 0);
  assert_eq!(unpacked_id_set(fx.format, &fast), expected);
  assert_eq!(unpacked_id_set(fx.format, &slow), expected);
  assert_eq!(
    unpacked_id_set(fx.format, &had),
    [v1.id, v2.id].into_iter().collect(),
    "nested tag V2 ^C2 must send only tags V2 and V1, omitting C2 (git 2.56.1 parity)"
  );
  repo.release(&mut st).unwrap();
}

/// R4 / Wave-4B Commit 2 (Traps 1, 2, 3, 5, 6, 7). Do: exercise Path A (direct verified pack
/// stream), Path B (`--filter=blob:none` and `object:type={blob,tree,tag}` via `Repository::kinds`,
/// sequential `OrderScan`, and 0-lookup `Stage::Loose`), multi-pack, `!ofs-delta`, evicted `Away`
/// pack window, orphan object, force-push, ref delete, and `PolicyHidden` ref omission. Expect:
/// exact object sets and non-vacuity counters on every path with zero leaks.
#[test]
fn whole_repo_direct_pack_and_filtered_clone_preserve_exact_semantics_across_all_traps() {
  let fx = TrapFixture::build(ObjectFormat::Sha1);
  let zero = ObjectId::null(fx.format);
  let mut st = store_with_budget();
  let mut repo = Repository::new(fx.format);
  let _ = commit_single_ref_pack(
    &mut st,
    &mut repo,
    &fx.pack1,
    1,
    crate::receive::Command {
      old: zero,
      new: fx.c2.id,
      name: b"refs/heads/main".to_vec(),
    },
  );
  assert!(repo.whole_repo_reachable());
  let visible_all = [crate::store::NamedRef {
    name: b"refs/heads/main",
    green: 1,
  }];

  assert_single_pack_paths_and_no_ofs_delta(&fx, &repo, &st, &visible_all);
  assert_object_type_path_b_matches_slow_path(&fx, &repo, &st, &visible_all);
  assert_no_ofs_delta_bypasses_path_a(&fx, &repo, &st, &visible_all);
  assert_evicted_away_window_resumes_path_a(&fx, &repo, &mut st, &visible_all);
  assert_multipack_hidden_ref_and_force_push_traps(&fx, &mut repo, &mut st, &visible_all);
  assert!(!repo.whole_repo_reachable());
  repo.release(&mut st).unwrap();
  assert_orphan_pack_exclusion(&fx, &visible_all);
}

/// R4 / Wave-4B Commit 3 (Trap 4). Do: clone a single branch (`--single-branch --filter=blob:none`)
/// from a multi-branch repository whose trees hold 60 distinct blobs across root and subdirectory
/// commits, exercising both plain tree reads and tree-diff reads. Expect: whole-repo fast paths stay
/// inactive, the pack contains the exact commit/tree subset with zero blobs and zero objects from
/// other branches, and `StoreGraph::take_position_counts().lookups` stays strictly bounded by
/// subtrees (skipping all 60 blobs before probing the object index).
#[test]
fn single_branch_blobless_clone_skips_blob_entries_before_index_lookup() {
  let format = ObjectFormat::Sha1;
  let (mut st, repo, main_tip, expected_ids) = build_single_branch_blobless_repo(format);
  let refs = [
    crate::store::NamedRef {
      name: b"refs/heads/main",
      green: 1,
    },
    crate::store::NamedRef {
      name: b"refs/heads/other",
      green: 2,
    },
  ];
  let (single_pack, single_counters) = run_v2_clone(
    &repo,
    &st,
    &refs,
    &v2_fetch_request(&[main_tip], Some("blob:none"), true),
  );
  assert_eq!(single_counters.direct_pack_streams, 0);
  assert_eq!(
    single_counters.whole_repo_filtered_clones, 0,
    "partial wants must fall back to Selecting"
  );
  let single_objs = unpack_ids_and_kinds(format, &single_pack);
  assert!(
    single_objs.iter().all(|(_, kind)| *kind != Kind::Blob),
    "blobless single-branch pack must contain zero blobs"
  );
  let single_ids: BTreeSet<ObjectId> = single_objs.into_iter().map(|(id, _)| id).collect();
  assert_eq!(single_ids, expected_ids);

  // Non-vacuity check on fallback tree-walk index lookups: `blob:none` skips all 60 blobs before
  // `Index::get`, whereas `blob:limit=1024` resolves them.
  let run_selecting_lookups = |filter: crate::negotiation::Filter| -> u64 {
    let graph = crate::store::StoreGraph::new(&repo, &st, &refs);
    let wants = [main_tip];
    let request = crate::negotiation::Request {
      wants: &wants,
      haves: &[],
      done: true,
      wait_for_done: false,
      shallow: &[],
      deepen: None,
      filter: Some(&filter),
      sparse: None,
      thin: false,
      include_tag: false,
    };
    let mut admission = Admission::new(u64::MAX);
    let _ = crate::negotiation::negotiate(&graph, &request, &mut admission).unwrap();
    graph.take_position_counts().lookups
  };
  let blob_none_lookups = run_selecting_lookups(crate::negotiation::Filter::BlobNone);
  let blob_limit_lookups = run_selecting_lookups(crate::negotiation::Filter::BlobLimit(1024));
  assert!(
    blob_none_lookups <= 8,
    "blob:none must skip blob entries before Index::get; got {blob_none_lookups} lookups"
  );
  assert!(
    blob_limit_lookups >= 55,
    "non-vacuity: blob:limit must still resolve blob entries; got {blob_limit_lookups} lookups"
  );
  repo.release(&mut st).unwrap();
}

/// Builds a two-branch repository holding 60 blobs across root and `sub/` commits on `main` plus a
/// separate `other` branch, returning `(store, repo, main_tip, expected_blobless_ids)`.
fn build_single_branch_blobless_repo(
  format: ObjectFormat,
) -> (ContentStore, Repository, ObjectId, BTreeSet<ObjectId>) {
  let zero = ObjectId::null(format);
  let mut pack_objs: Vec<(Kind, Vec<u8>)> = Vec::new();
  let mut sub1_entries = Vec::new();
  let mut sub1_names: Vec<Vec<u8>> = Vec::new();
  for idx in 0..15_u32 {
    let b = blob(format, format!("sub-blob-{idx:03}\n").as_bytes());
    pack_objs.push((Kind::Blob, b.content));
    sub1_names.push(format!("s{idx:03}.txt").into_bytes());
    sub1_entries.push((Mode::File, idx as usize, b.id));
  }
  let sub1_refs: Vec<(Mode, &[u8], ObjectId)> = sub1_entries
    .iter()
    .map(|(m, i, id)| (*m, sub1_names[*i].as_slice(), *id))
    .collect();
  let sub1 = tree(format, &sub1_refs);
  pack_objs.push((Kind::Tree, sub1.content.clone()));

  let mut root1_blobs = Vec::new();
  let mut root1_names: Vec<Vec<u8>> = Vec::new();
  for idx in 0..40_u32 {
    let b = blob(format, format!("root-blob-{idx:03}\n").as_bytes());
    pack_objs.push((Kind::Blob, b.content));
    root1_names.push(format!("f{idx:03}.txt").into_bytes());
    root1_blobs.push((Mode::File, idx as usize, b.id));
  }
  let mut root1_refs: Vec<(Mode, &[u8], ObjectId)> = root1_blobs
    .iter()
    .map(|(m, i, id)| (*m, root1_names[*i].as_slice(), *id))
    .collect();
  root1_refs.push((Mode::Directory, b"sub", sub1.id));
  let root1 = tree(format, &root1_refs);
  pack_objs.push((Kind::Tree, root1.content.clone()));
  let c1 = commit(format, root1.id, &[], 1_700_000_000);
  pack_objs.push((Kind::Commit, c1.content.clone()));

  // Second commit on main modifies one blob in `sub/` and adds 5 blobs in root (exercises diff).
  let sub_changed = blob(format, b"sub-blob-changed\n");
  pack_objs.push((Kind::Blob, sub_changed.content));
  let mut sub2_refs = sub1_refs.clone();
  sub2_refs[0].2 = sub_changed.id;
  let sub2 = tree(format, &sub2_refs);
  pack_objs.push((Kind::Tree, sub2.content.clone()));
  let mut extra_names: Vec<Vec<u8>> = Vec::new();
  let mut extra_ids = Vec::new();
  for idx in 0..5_u32 {
    let b = blob(format, format!("extra-blob-{idx:03}\n").as_bytes());
    pack_objs.push((Kind::Blob, b.content));
    extra_names.push(format!("z{idx:03}.txt").into_bytes());
    extra_ids.push(b.id);
  }
  let mut root2_refs: Vec<(Mode, &[u8], ObjectId)> = root1_blobs
    .iter()
    .map(|(m, i, id)| (*m, root1_names[*i].as_slice(), *id))
    .collect();
  root2_refs.push((Mode::Directory, b"sub", sub2.id));
  for (name, id) in extra_names.iter().zip(extra_ids.iter()) {
    root2_refs.push((Mode::File, name.as_slice(), *id));
  }
  let root2 = tree(format, &root2_refs);
  pack_objs.push((Kind::Tree, root2.content.clone()));
  let c2 = commit(format, root2.id, &[c1.id], 1_700_000_010);
  pack_objs.push((Kind::Commit, c2.content.clone()));

  // Second branch `other` so requesting only `main` is a partial `--single-branch` clone.
  let b_other = blob(format, b"other-branch-only\n");
  pack_objs.push((Kind::Blob, b_other.content));
  let t_other = tree(format, &[(Mode::File, b"other.txt", b_other.id)]);
  pack_objs.push((Kind::Tree, t_other.content.clone()));
  let c_other = commit(format, t_other.id, &[c1.id], 1_700_000_020);
  pack_objs.push((Kind::Commit, c_other.content.clone()));

  let pack_slices: Vec<(Kind, &[u8])> = pack_objs.iter().map(|(k, b)| (*k, b.as_slice())).collect();
  let pack = test_pack_bytes(format, &pack_slices, &[]);
  let mut st = store_with_budget();
  let mut repo = Repository::new(format);
  let (_, mut push) = check_and_load_pack(
    &mut st,
    &repo,
    &pack,
    vec![
      crate::receive::Command {
        old: zero,
        new: c2.id,
        name: b"refs/heads/main".to_vec(),
      },
      crate::receive::Command {
        old: zero,
        new: c_other.id,
        name: b"refs/heads/other".to_vec(),
      },
    ],
  );
  repo.seal(&st, &mut push).unwrap();
  let mv1 = repo.admit(&st, &push, 1, Some(c2.id)).unwrap();
  let mv2 = repo.admit(&st, &push, 2, Some(c_other.id)).unwrap();
  repo.commit(&mut st, &mut push, &[mv1, mv2]).unwrap();
  let expected_ids = [c1.id, c2.id, root1.id, sub1.id, root2.id, sub2.id]
    .into_iter()
    .collect();
  (st, repo, c2.id, expected_ids)
}

/// S1 (`w4b-r2-claude` / `A-958`): Do: seed a clean wire-pushed repository (`c1 <- c2`), then
/// commit (1) a clean server-sealed loose fast-forward commit `c3`, (2) a loose fast-forward commit
/// carrying an extra dangling blob, and (3) a loose fast-forward commit carrying a malformed tree.
/// Expect: (1) preserves `whole_repo_reachable() == true` and `can_be_whole_repo_reachable() ==
/// true`, (2) yields `whole_repo_reachable() == false`, and (3) fails closed to
/// `(false, false)`.
#[test]
fn server_sealed_loose_fast_forward_keeps_reachability_and_refuses_dangling_or_malformed() {
  let fx = TrapFixture::build(ObjectFormat::Sha1);
  let zero = ObjectId::null(fx.format);
  let seed_repo = || {
    let mut st = store_with_budget();
    let mut repo = Repository::new(fx.format);
    let _ = commit_single_ref_pack(
      &mut st,
      &mut repo,
      &fx.pack1,
      1,
      crate::receive::Command {
        old: zero,
        new: fx.c2.id,
        name: b"refs/heads/main".to_vec(),
      },
    );
    assert!(repo.whole_repo_reachable());
    assert!(repo.can_be_whole_repo_reachable());
    (st, repo)
  };

  // 1. Clean loose fast-forward preserves whole-repo reachability.
  let (mut st, mut repo) = seed_repo();
  let b3 = blob(fx.format, b"clean-loose-ff-body\n");
  let t3 = tree(fx.format, &[(Mode::File, b"readme.txt", b3.id)]);
  let c3 = commit(fx.format, t3.id, &[fx.c2.id], 1_700_000_020);
  assert!(
    push_and_move(
      &mut repo,
      &mut st,
      vec![b3, t3, c3.clone()],
      &[(1, Some(c3.id))]
    )
    .is_ok()
  );
  assert!(
    repo.whole_repo_reachable(),
    "clean sealed loose fast-forward must keep whole_repo_reachable == true"
  );
  assert!(repo.can_be_whole_repo_reachable());
  repo.release(&mut st).unwrap();

  // 2. Dangling extra loose blob keeps whole_repo_reachable == false.
  let (mut st, mut repo) = seed_repo();
  let b4 = blob(fx.format, b"dangling-ff-body\n");
  let t4 = tree(fx.format, &[(Mode::File, b"readme.txt", b4.id)]);
  let c4 = commit(fx.format, t4.id, &[fx.c2.id], 1_700_000_025);
  let dangling = blob(fx.format, b"dangling-extra-loose-object\n");
  assert!(
    push_and_move(
      &mut repo,
      &mut st,
      vec![b4, t4, c4.clone(), dangling],
      &[(1, Some(c4.id))],
    )
    .is_ok()
  );
  assert!(
    !repo.whole_repo_reachable(),
    "dangling extra loose object must keep whole_repo_reachable == false"
  );
  repo.release(&mut st).unwrap();

  // 3. Malformed tree in a loose push fails closed to HasUnreachable / Unknown (cannot recover).
  let (mut st, mut repo) = seed_repo();
  let bad_tree = made(
    fx.format,
    Kind::Tree,
    b"100644 truncated-no-nul-or-oid".to_vec(),
  );
  let c5 = commit(fx.format, bad_tree.id, &[fx.c2.id], 1_700_000_030);
  let mut bad_push = sealed(&repo, &mut st, vec![bad_tree, c5.clone()]);
  assert_eq!(
    bad_push.reachability(),
    &crate::store::PushReachability::HasUnreachable,
    "malformed loose tree must seal to HasUnreachable"
  );
  let mv = repo.admit(&st, &bad_push, 1, Some(c5.id)).unwrap();
  repo.commit(&mut st, &mut bad_push, &[mv]).unwrap();
  assert!(
    !repo.whole_repo_reachable() && !repo.can_be_whole_repo_reachable(),
    "malformed loose tree must fail closed to Unknown"
  );
  repo.release(&mut st).unwrap();
}
