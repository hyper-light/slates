//! A-662's tests (§4.17.1 "Durability and residency"): the record's encoding, its replay held to the live store over
//! generated histories recovered at generated points, each tool's arm on the owner shard, and a push's objects riding
//! its entry through A-635's append and made again from the partition's log.

use std::collections::BTreeMap;

use proptest::prelude::*;
use slates_db::catalog::{Principal, RepositoryId, VolumeId as DbVolumeId};
use slates_git::object_name::{Kind, ObjectFormat, ObjectId, name_of};
use slates_git::objects::tree::{Entry, Mode, compare, write_entries};
use slates_git::store::rows::ObjectRow;
use slates_git::store::{Incoming, Positions, Push, PushRefused, StoreRefused};
use slates_ipc::protocol::{ObjectFormat as WireFormat, Refusal, VcsTool};
use slates_merge::push as work;
use slates_vcs::{ContentId, ContentRefused, ContentStore};

use super::record::{Noted, Record, RecordRefused, RecordWriter, RecordedBase, RecordedMove};
use super::{
  GitPush, GitRefused, GitStore, ReplayRefused, RepositoryStore, Target, admit_object,
  commit_moves, green_key, replay_git, replay_into, seal_moves,
};
use crate::repository::push::{Appended, BranchAppended, BranchChange, EntryParts, StoreMove};
use crate::state::ShardState;

/// Shape: the window the store-level tests' content store holds content in, as A-614's view tests hold theirs: past the
/// longest row the store writes here with its table's frame (`slates_vcs::index` refuses one past it), and short, so a
/// generated blob is held as several windows under a list, as a large file is.
const WINDOW: usize = 1 << 8;

/// Shape: the longest generated blob: three windows, so blobs are held as one window and as several.
const BLOB_BYTES: usize = WINDOW * 3;

/// Shape: the store-level tests' content budget, room to spare.
const BUDGET: u64 = 1 << 26;

/// Shape: the refs the generated histories move.
const GREENS: u64 = 3;

/// Shape: the room a wiring test's work is built within, far past its trees.
const ROOM: u64 = 1 << 20;

/// Shape: the deepest delta chain a wiring test's pack carried: past zero, so its records carry a chain to replay.
const DEEP: u64 = 2;

/// Format: the format every test repository is in.
const FORMAT: ObjectFormat = ObjectFormat::Sha1;

/// Format: the first committer date the histories use, seconds since the epoch.
pub(crate) const FIRST_DATE: u64 = 1_700_000_000;

// ---------------------------------------------------------------------------------------------------------------------
// Objects as git writes them.

/// A blob of `bytes`: its id and content.
fn blob(bytes: &[u8]) -> (ObjectId, Vec<u8>) {
  (
    name_of(FORMAT, Kind::Blob, bytes).expect("named"),
    bytes.to_vec(),
  )
}

/// A tree of plain files, its entries in git's order: its id and content.
fn tree(files: &[(Vec<u8>, ObjectId)]) -> (ObjectId, Vec<u8>) {
  let mut entries: Vec<Entry<'_>> = files
    .iter()
    .map(|(name, id)| Entry::new(Mode::File, name, id.as_bytes()))
    .collect();
  entries.sort_by(compare);
  let mut out = Vec::new();
  write_entries(&entries, &mut out);
  (name_of(FORMAT, Kind::Tree, &out).expect("named"), out)
}

/// An id's lowercase hex, as a commit names its tree and parents.
pub(crate) fn hex(id: ObjectId) -> String {
  id.as_bytes()
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect()
}

/// A commit of `tree` with `parents`, committed at `date`: its id and content.
fn commit(tree: ObjectId, parents: &[ObjectId], date: u64) -> (ObjectId, Vec<u8>) {
  let mut text = format!("tree {}\n", hex(tree));
  for parent in parents {
    text.push_str(&format!("parent {}\n", hex(*parent)));
  }
  text.push_str(&format!(
    "author A U Thor <author@example.com> {date} +0000\ncommitter C O Mitter <committer@example.com> {date} \
     +0000\n\nA-662\n"
  ));
  (
    name_of(FORMAT, Kind::Commit, text.as_bytes()).expect("named"),
    text.into_bytes(),
  )
}

/// An annotated tag named `name` of the commit `target`, as a push brings it.
fn tag_of(target: ObjectId, name: &str) -> Brought {
  let text = format!(
    "object {}\ntype commit\ntag {name}\ntagger T A Gger <tagger@example.com> 0 +0000\n\nA-850\n",
    hex(target)
  );
  (
    Kind::Tag,
    name_of(FORMAT, Kind::Tag, text.as_bytes()).expect("named"),
    text.into_bytes(),
  )
}

/// One object a push brings: its type, id and content.
pub(crate) type Brought = (Kind, ObjectId, Vec<u8>);

/// `brought` as a source hands it in, claimed by its id, at `depth`.
fn incoming(brought: &Brought, depth: u64) -> Incoming<'_> {
  Incoming {
    kind: brought.0,
    claimed: Some(brought.1),
    content: &brought.2,
    depth,
  }
}

/// A commit of a tree of `files` over `parents` at `date`: its blobs, its tree and itself, in that order, and its id.
pub(crate) fn commit_of(
  files: &[(Vec<u8>, Vec<u8>)],
  parents: &[ObjectId],
  date: u64,
) -> (Vec<Brought>, ObjectId) {
  let mut brought = Vec::new();
  let mut named = Vec::new();
  for (name, bytes) in files {
    let (id, content) = blob(bytes);
    if !brought.iter().any(|(_, held, _)| *held == id) {
      brought.push((Kind::Blob, id, content));
    }
    named.push((name.clone(), id));
  }
  named.sort();
  named.dedup_by(|a, b| a.0 == b.0);
  let (tree_id, tree_bytes) = tree(&named);
  brought.push((Kind::Tree, tree_id, tree_bytes));
  let (commit_id, commit_bytes) = commit(tree_id, parents, date);
  brought.push((Kind::Commit, commit_id, commit_bytes));
  (brought, commit_id)
}

// ---------------------------------------------------------------------------------------------------------------------
// The record.

/// A content store holding `bytes` as an object: the store, and the object as a writer notes it.
fn holding(kind: Kind, bytes: &[u8]) -> (ContentStore, Noted) {
  let mut content = ContentStore::new(BUDGET, WINDOW).expect("a content store");
  let identity = content.put_object(bytes).expect("held");
  let id = name_of(FORMAT, kind, bytes).expect("named");
  let len = u64::try_from(bytes.len()).expect("a length");
  (
    content,
    Noted {
      kind,
      id,
      identity,
      len,
    },
  )
}

/// A-850's record v6 (it replaces A-767 C5's version 5, which replaced A-722's version 4 and A-724 piece 8c's version
/// 3). Do: write the record of one move made at a base and one object as version 6, its names put as one content first,
/// its pack named by an identity and a length, and the changeset the store landed them as; then read it back, and read
/// it with its version word made 3 and 5. Expect: the bytes the module's encoding states: the head at version 6, the
/// move with its base, the names' identity (the BLAKE3 of the names' rows) and their count, the pack's identity and its
/// length, the changeset's sequence, and nothing after; read back with the same move and base, the names, the pack and
/// the sequence named, none inline and no pack bytes; versions 3 and 5 refused typed, no shim reading either.
#[test]
fn t_a850_a_version_6_record_names_its_moves_bases_its_names_its_pack_and_its_changeset() {
  let head = ObjectId::from_bytes(FORMAT, &[0xab; 20]).expect("an id");
  let (mut content, noted) = holding(Kind::Blob, b"hi");
  let mut writer = RecordWriter::default();
  writer.object(noted);
  let moves: Vec<RecordedMove> = vec![(9, 5, Some(head))];
  let bases: Vec<RecordedBase> = vec![Some((4, 2))];
  let names = writer.names_of(|_| true);
  let (identity, count) =
    super::record_names::names_to_content(&mut content, &names).expect("names put");
  assert_eq!(count, 1);
  let mut rows = vec![Kind::Blob.pack_number()];
  rows.extend_from_slice(&noted.identity.0);
  rows.extend_from_slice(&2u64.to_le_bytes());
  assert_eq!(
    identity,
    slates_vcs::ContentId::of(&rows),
    "the names' identity is the BLAKE3 of their rows"
  );
  let pack = slates_vcs::ContentId::of(b"PACK-bytes");
  let bytes = RecordWriter::finish_packed(
    (3, &moves, &bases),
    Some((identity, count)),
    Some((pack, 10)),
    7,
  )
  .expect("written");
  let mut expected = Vec::new();
  expected.extend_from_slice(b"SGPR");
  expected.extend_from_slice(&6u32.to_le_bytes());
  expected.extend_from_slice(&3u64.to_le_bytes());
  expected.extend_from_slice(&1u64.to_le_bytes());
  expected.extend_from_slice(&9u64.to_le_bytes());
  expected.extend_from_slice(&5u64.to_le_bytes());
  expected.push(1);
  expected.extend_from_slice(&[0xab; 20]);
  expected.push(1);
  expected.extend_from_slice(&4u64.to_le_bytes());
  expected.extend_from_slice(&2u64.to_le_bytes());
  expected.extend_from_slice(&identity.0);
  expected.extend_from_slice(&1u64.to_le_bytes());
  expected.extend_from_slice(&pack.0);
  expected.extend_from_slice(&10u64.to_le_bytes());
  expected.extend_from_slice(&7u64.to_le_bytes());
  assert_eq!(bytes, expected);
  let read = Record {
    named: Some((identity, 1)),
    packed: Some((pack, 10)),
    sequence: 7,
    deepest: 3,
    moves,
    bases,
  };
  assert_eq!(Record::decode(&bytes, FORMAT), Ok(read));
  for older in [3u32, 5] {
    let mut old = bytes.clone();
    old.splice(4..8, older.to_le_bytes());
    assert_eq!(
      Record::decode(&old, FORMAT),
      Err(super::record::RecordRefused::Version { version: older }),
      "version {older} is no longer read (A-850: a version-5 record names no move's base)"
    );
  }
}

/// A-662 (hostile input on a parser of bytes the log holds), over a version-6 record. Do: read a record cut at every
/// length, one whose moves' count is `u64::MAX`, one of another magic, one of an unknown version and one of each retired
/// version (1 and 2, which carried a push's objects), one with a head marker and one with a base marker (A-850) of
/// neither kind, one read in another format, and one with a byte after its sequence. Expect: each refused by its kind,
/// never a panic, and no count allocated past what the bytes could hold.
#[test]
fn t_a662_hostile_records_are_refused_by_kind() {
  let head = ObjectId::from_bytes(FORMAT, &[0xcd; 20]).expect("an id");
  let names = (ContentId([3; 32]), 1);
  let pack = (ContentId([4; 32]), 9);
  let bytes = RecordWriter::finish_packed(
    (0, &[(1, 1, Some(head))], &[Some((2, 0))]),
    Some(names),
    Some(pack),
    2,
  )
  .expect("written");
  for cut in 0..bytes.len() {
    let read = Record::decode(bytes.get(..cut).expect("a prefix"), FORMAT);
    assert!(read.is_err(), "a record cut at {cut} was read");
  }
  assert_hostile_counts_and_words(&bytes);
  assert_hostile_marks(&bytes);
}

/// Main's ruling of 2026-11-21 on part 2 (w-svn's A-819 rule: a retired format is refused typed, never skipped or a
/// panic; A-824). Do: build a log of two records, a version-5 one a live push wrote and, after it, a version-2 one as a
/// segment written before C5 part 2b piece 3 holds it (its moves, its objects' names and an inline pack); replay the
/// version-5 record alone into an empty store, then the log in order into another. Expect: the version-5-only log
/// replayed whole, the same store as the live one; the log meeting the version-2 record refused `Retired { version: 2 }`
/// (and a version-1 record `Retired { version: 1 }`), the store as the version-5 record left it.
#[test]
fn t_a824_a_log_meeting_a_retired_record_version_is_refused_typed_and_a_version_5_log_replays_whole()
 {
  let mut live = Live::new();
  let (objects, head) = commit_of(&[(b"a".to_vec(), b"bytes".to_vec())], &[], FIRST_DATE);
  live
    .push(&objects, vec![(0, Some(head))], 0)
    .expect("pushed");
  let before = live.facts();
  assert_eq!(
    live.recovered().map(|store| store.facts()),
    Ok(before.clone()),
    "a version-5 log replays whole"
  );
  let mut old = Vec::new();
  old.extend_from_slice(b"SGPR");
  old.extend_from_slice(&2u32.to_le_bytes());
  old.extend_from_slice(&0u64.to_le_bytes());
  old.extend_from_slice(&1u64.to_le_bytes());
  old.extend_from_slice(&1u64.to_le_bytes());
  old.extend_from_slice(&2u64.to_le_bytes());
  old.push(1);
  old.extend_from_slice(head.as_bytes());
  old.extend_from_slice(&0u64.to_le_bytes());
  old.extend_from_slice(&4u64.to_le_bytes());
  old.extend_from_slice(b"PACK");
  let mut store = live.recovered().expect("recovered");
  assert_eq!(
    replay_git(&mut store.content, &mut store.store, &old),
    Err(ReplayRefused::Record(RecordRefused::Retired { version: 2 })),
    "a version-2 record refused typed, naming its version"
  );
  assert_eq!(
    store.facts(),
    before,
    "the store as the version-5 record left it"
  );
  let mut first = old.clone();
  first.splice(4..8, 1u32.to_le_bytes());
  assert_eq!(
    Record::decode(&first, FORMAT),
    Err(RecordRefused::Retired { version: 1 })
  );
}

/// Lets go of the region's holds this shard keeps that `kept` did not hold (the names and packs a test's pushes homed
/// here, a one-node daemon being each one's region home), as the home's own collection lets go of content no record
/// names: what a test comparing the repository's own bytes leaves out (C5 part 2b).
fn let_go_region_holds_since(state: &mut ShardState, kept: &[ContentId]) {
  for identity in super::homes::region_held_here() {
    if !kept.contains(&identity) {
      let _ = super::homes::let_go_for_region(state, &identity, None);
    }
  }
  super::settle(state);
}

/// The count of names `record` names (version 5 keeps them as a content, with their count).
fn named_count(record: &Record) -> usize {
  record
    .named
    .map_or(0, |(_, count)| usize::try_from(count).unwrap_or(usize::MAX))
}

/// The counts and the leading words of `bytes` made hostile, each refused by its kind.
fn assert_hostile_counts_and_words(bytes: &[u8]) {
  let with = |at: std::ops::Range<usize>, put: &[u8]| {
    let mut changed = bytes.to_vec();
    changed
      .get_mut(at)
      .expect("in the record")
      .copy_from_slice(put);
    changed
  };
  let moves_huge = with(16..24, &u64::MAX.to_le_bytes());
  assert_eq!(
    Record::decode(&moves_huge, FORMAT),
    Err(RecordRefused::Count)
  );
  let magic = with(0..4, b"GCHN");
  assert_eq!(Record::decode(&magic, FORMAT), Err(RecordRefused::Magic));
  let version = with(4..8, &7u32.to_le_bytes());
  assert_eq!(
    Record::decode(&version, FORMAT),
    Err(RecordRefused::Version { version: 7 })
  );
  for retired in [1u32, 2] {
    let old = with(4..8, &retired.to_le_bytes());
    assert_eq!(
      Record::decode(&old, FORMAT),
      Err(RecordRefused::Retired { version: retired }),
      "version {retired} is no longer read (C5 part 2b piece 3: no record carries a push's objects)"
    );
  }
}

/// The markers, the format, the type and the end of `bytes` made hostile, each refused by its kind.
fn assert_hostile_marks(bytes: &[u8]) {
  // Format: the move's head marker follows the header (24 bytes), its key and its version (16); its base marker follows
  // the head's id (20).
  for at in [24 + 16, 24 + 16 + 1 + 20] {
    let mut marker = bytes.to_vec();
    if let Some(byte) = marker.get_mut(at) {
      *byte = 2;
    }
    assert_eq!(Record::decode(&marker, FORMAT), Err(RecordRefused::Marker));
  }
  assert!(Record::decode(bytes, ObjectFormat::Sha256).is_err());
  let mut trailing = bytes.to_vec();
  trailing.push(0);
  assert_eq!(
    Record::decode(&trailing, FORMAT),
    Err(RecordRefused::Trailing)
  );
}

// ---------------------------------------------------------------------------------------------------------------------
// The store, live and replayed.

/// One ref's planned move: its key and its new head, none to delete it.
type Planned = (u64, Option<ObjectId>);

/// A store as a shard holds it, with the records its pushes made, in order, and what the test knows of it.
struct Live {
  content: ContentStore,
  store: GitStore,
  records: Vec<Vec<u8>>,
  /// Each ref's head, by its key.
  heads: BTreeMap<u64, ObjectId>,
  /// Each ref's green's version, by its key: what its moves name.
  greens: BTreeMap<u64, u64>,
  /// Every blob a push brought, to send one again.
  blobs: Vec<Brought>,
}

/// The record a commit of `moves` writes now as a client's push's append writes it once its edge homed and landed it
/// (version 6, C5 part 2b and A-850, each move with its base): the names of the objects `writer` noted that the store lacks now, by the predicate the
/// commit gives positions by, put as one content, and the push's pack held by its identity (a pack of whole objects
/// where the push kept none), as their homing leaves them in the content store; no changeset (the model holds no node
/// store). An append that brings no object names none.
fn landed_record(
  content: &mut ContentStore,
  store: &GitStore,
  (writer, deepest, pack): (&RecordWriter, u64, &[u8]),
  (moves, bases): (&[RecordedMove], &[RecordedBase]),
) -> Result<Vec<u8>, GitRefused> {
  let names = writer.names_of(|id| store.repository.object(content, id).is_none());
  if names.is_empty() {
    return RecordWriter::finish_packed((deepest, moves, bases), None, None, 0)
      .map_err(super::unwritten);
  }
  let named =
    super::record_names::names_to_content(content, &names).map_err(|_| GitRefused::Allocation)?;
  let whole;
  let pack = if pack.is_empty() {
    let mut objects = Vec::new();
    for (kind, identity, len) in &names {
      let bytes = content
        .object_bytes(identity, *len)
        .ok_or(GitRefused::Allocation)?;
      objects.push((*kind, bytes));
    }
    whole = slates_git::pack::of_whole_placed(
      store.repository.format(),
      objects
        .iter()
        .map(|(kind, bytes)| (*kind, bytes.as_slice())),
    )
    .map_err(|_| GitRefused::Allocation)?
    .0;
    whole.as_slice()
  } else {
    pack
  };
  let identity = content
    .put_object(pack)
    .map_err(|refused| GitRefused::Object(PushRefused::Content(refused)))?;
  let len = u64::try_from(pack.len()).unwrap_or(u64::MAX);
  RecordWriter::finish_packed(
    (deepest, moves, bases),
    Some(named),
    Some((identity, len)),
    0,
  )
  .map_err(super::unwritten)
}

/// A push admitted and not yet committed, as a sealed push waits for its appends: its quarantine and its record's
/// writer, the moves it plans, whether it commits them a ref at a time from the one push (a push without `atomic`, each
/// ref its own append), and every object it brought.
struct Pending {
  push: Push,
  /// The pack it put, as the model's record writes it (the push's own is in the content store, its put under way).
  pack: Vec<u8>,
  writer: RecordWriter,
  moves: Vec<Planned>,
  split: bool,
  brought: Vec<Brought>,
}

/// An empty content store of the tests' budget and window.
fn empty_content() -> ContentStore {
  ContentStore::new(BUDGET, WINDOW).expect("a content store")
}

impl Live {
  fn new() -> Live {
    Live {
      content: empty_content(),
      store: GitStore::new(FORMAT),
      records: Vec::new(),
      heads: BTreeMap::new(),
      greens: BTreeMap::new(),
      blobs: Vec::new(),
    }
  }

  /// Admits `objects` at `depth` as the live path does (`super::GitPush::admit_all`), for `moves` to commit later.
  fn begin(
    &mut self,
    objects: &[Brought],
    depth: u64,
    (moves, split): (Vec<Planned>, bool),
  ) -> Result<Pending, GitRefused> {
    let mut push = Push::new(FORMAT);
    let mut writer = RecordWriter::default();
    let arriving: Vec<Incoming<'_>> = objects
      .iter()
      .map(|brought| incoming(brought, depth))
      .collect();
    let (pack, offsets) = slates_git::pack::of_whole_placed(
      FORMAT,
      arriving
        .iter()
        .map(|incoming| (incoming.kind, incoming.content)),
    )
    .map_err(|_| GitRefused::Allocation)?;
    push
      .extend_pack(&mut self.content, &pack)
      .map_err(|refused| GitRefused::Object(PushRefused::Content(refused)))?;
    for (arriving, offset) in arriving.into_iter().zip(offsets) {
      admit_object(
        &mut self.content,
        &self.store,
        (&mut push, &mut writer),
        (arriving, Some(offset), super::Named::Here),
      )?;
    }
    Ok(Pending {
      push,
      pack,
      writer,
      moves,
      split,
      brought: objects.to_vec(),
    })
  }

  /// Commits `pending` as the live path appends it (`super::SealedPush`, `super::commit`): its moves at once, or a ref
  /// at a time from the one push, each commit's record written as it commits and each move's version read off the refs
  /// then.
  fn commit(&mut self, mut pending: Pending) -> Result<(), GitRefused> {
    let parts: Vec<Vec<Planned>> = if pending.split {
      pending
        .moves
        .iter()
        .map(|movement| vec![*movement])
        .collect()
    } else {
      vec![pending.moves.clone()]
    };
    for part in &parts {
      let moves = self.versioned(part);
      self.commit_part(&mut pending, &moves)?;
      self.moved(&moves);
    }
    pending
      .push
      .abandon(&mut self.content)
      .map_err(|refused| GitRefused::Object(PushRefused::Content(refused)))?;
    let blobs = pending
      .brought
      .into_iter()
      .filter(|(kind, ..)| *kind == Kind::Blob);
    self.blobs.extend(blobs);
    Ok(())
  }

  /// One append's commit of `moves`: admitted against the store as it is now, its record written, committed.
  fn commit_part(
    &mut self,
    pending: &mut Pending,
    moves: &[RecordedMove],
  ) -> Result<(), GitRefused> {
    let admitted = seal_moves(&mut self.content, &mut self.store, &mut pending.push, moves)?;
    let deepest = pending.push.deepest();
    let bases: Vec<RecordedBase> = admitted.iter().map(slates_git::store::Move::base).collect();
    let record = landed_record(
      &mut self.content,
      &self.store,
      (&pending.writer, deepest, &pending.pack),
      (moves, &bases),
    )?;
    commit_moves(
      &mut self.content,
      &mut self.store,
      &mut pending.push,
      (&admitted, moves),
    )?;
    pending.writer = RecordWriter::default();
    self.records.push(record);
    Ok(())
  }

  /// `moves` with each ref's green's version once moved: the next for a new head, its own for a delete.
  fn versioned(&self, moves: &[Planned]) -> Vec<RecordedMove> {
    moves
      .iter()
      .map(|(key, head)| {
        let now = self.greens.get(key).copied().unwrap_or(0);
        (*key, if head.is_some() { now + 1 } else { now }, *head)
      })
      .collect()
  }

  /// The refs and their greens' versions once `moves` committed.
  fn moved(&mut self, moves: &[RecordedMove]) {
    for (key, version, head) in moves {
      self.greens.insert(*key, *version);
      match head {
        Some(id) => self.heads.insert(*key, *id),
        None => self.heads.remove(key),
      };
    }
  }

  /// A push admitted and committed at once.
  fn push(
    &mut self,
    objects: &[Brought],
    moves: Vec<Planned>,
    depth: u64,
  ) -> Result<(), GitRefused> {
    let pending = self.begin(objects, depth, (moves, false))?;
    self.commit(pending)
  }

  /// The store made again from the records alone, as a recovery makes it.
  fn recovered(&self) -> Result<Live, ReplayRefused> {
    let mut content = empty_content();
    let mut store = GitStore::new(FORMAT);
    for record in &self.records {
      self.fetched_into(&mut content, record);
      replay_git(&mut content, &mut store, record)?;
    }
    Ok(Live {
      content,
      store,
      records: self.records.clone(),
      heads: self.heads.clone(),
      greens: self.greens.clone(),
      blobs: self.blobs.clone(),
    })
  }
}

impl Live {
  /// The names and the pack `record` names, put into `content` as a recovery's fetch from their region homes puts them
  /// (C5: a record holds neither; its fetch's hold is the record's), from this store's content where it holds them.
  fn fetched_into(&self, content: &mut ContentStore, record: &[u8]) {
    let Ok(read) = Record::decode(record, FORMAT) else {
      return;
    };
    if let Some((identity, count)) = read.named
      && let Ok(names) = super::record_names::names_from_content(&self.content, &identity, count)
    {
      let _ = super::record_names::names_to_content(content, &names);
    }
    if let Some((identity, len)) = read.packed
      && let Some(pack) = self.content.object_bytes(&identity, len)
    {
      let _ = content.put_object(&pack);
    }
  }
}

/// What a test compares of a version: D(k), its head and its root tree.
type VersionFacts = (Option<Positions>, Option<ObjectId>, Option<ObjectId>);

/// What a test compares of a ref: each version's facts, its reached set, and its green's version at each.
type RefFacts = (Vec<VersionFacts>, Option<Positions>, Vec<u64>);

/// Everything a store holds that a reader can ask (the module docs' "the store after a recovery equals the store
/// before"): every position's id and row, every ref's versions and reached set as the store serves them, every content
/// the content store holds with its holders, and the deepest chain the store learned from its pushes' packs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Facts {
  rows: Vec<(ObjectId, Option<ObjectRow>)>,
  refs: Vec<RefFacts>,
  contents: Vec<(ContentId, u64)>,
  /// The bytes the content store holds by identity: what it keeps here and what it let go to the node's store
  /// (`ContentCensus::away_bytes`), so a store made again that let its read pack go again equals the live one holding
  /// its own (main 01a20182's rule of 2026-11-27 10:33: judged whole by identity, never by residency).
  held: u64,
  depth: u64,
}

/// Waits, a yield at a time within a bound, until the shard's sliced let-go has nothing queued or under way and
/// repository `id` owes none (`VcsStores::letting_go`, `landed_owed`); then brings back from the node's store every
/// let-go window of its packs and of `packs`, as a read's driver brings back each it meets
/// (`upload::bring_back_within`): what a synchronous read after it reads whole, by identity.
pub(crate) async fn brought_back_settled(id: RepositoryId, packs: &[(ContentId, u64)]) {
  for _ in 0..LET_GO_SETTLE_YIELDS {
    let settled = on_state(|state| {
      state.vcs_stores.letting_go.0.is_empty()
        && !state.vcs_stores.letting_go.1
        && state
          .vcs_stores
          .landed_owed
          .get(&id)
          .is_none_or(Vec::is_empty)
    });
    if settled {
      break;
    }
    slates_rt::futures::yield_now().await;
  }
  let waits: Vec<slates_git::store::packed::Waited> = on_state(|state| {
    let Some((content, git)) = state.vcs_stores.git_ref(id) else {
      return Vec::new();
    };
    let window = u64::try_from(content.window()).unwrap_or(u64::MAX).max(1);
    git
      .repository
      .packs()
      .chain(packs.iter().copied())
      .flat_map(|(pack, len)| {
        (0..len.div_ceil(window))
          .map(move |at| slates_git::store::packed::Waited {
            pack,
            len,
            offset: at * window,
          })
          .filter(|waited| {
            content
              .away_number(&waited.pack, waited.len, waited.offset)
              .is_some()
          })
          .collect::<Vec<_>>()
      })
      .collect()
  });
  for waited in waits {
    let _ = crate::vcs_store::upload::bring_back_within(waited).await;
  }
}

/// Shape: the yields [`brought_back_settled`] waits at most for a sliced let-go to end: a let-go is a slice a turn, so
/// a test's few packs end within far fewer.
const LET_GO_SETTLE_YIELDS: usize = 100_000;

/// [`Facts`] of `store` over `content`, for the refs keyed `greens`.
fn facts(content: &ContentStore, store: &GitStore, greens: &[u64]) -> Facts {
  let mut rows = Vec::new();
  let mut position = 0u64;
  while let Some(id) = store.repository.id_at(content, position) {
    rows.push((id, store.repository.object(content, &id)));
    position += 1;
  }
  let refs = greens
    .iter()
    .map(|green| ref_facts(content, store, *green))
    .collect();
  let mut contents: Vec<(ContentId, u64)> = content
    .identities()
    .map(|identity| (*identity, content.holders(identity)))
    .collect();
  contents.sort();
  Facts {
    rows,
    refs,
    contents,
    held: content.used().saturating_add(content.census().away_bytes),
    depth: store.repository.learned_depth(),
  }
}

/// [`RefFacts`] of the ref keyed `green`.
fn ref_facts(content: &ContentStore, store: &GitStore, green: u64) -> RefFacts {
  let versions = (0..store.repository.versions(green))
    .map(|at| {
      (
        store.repository.brought(content, green, at).ok(),
        store.repository.head(content, green, at),
        store.repository.tree(content, green, at),
      )
    })
    .collect();
  (
    versions,
    store
      .repository
      .versions(green)
      .checked_sub(1)
      .and_then(|newest| store.repository.reached(content, green, newest).ok()),
    store.versions(green).to_vec(),
  )
}

impl Live {
  fn facts(&self) -> Facts {
    let greens: Vec<u64> = (0..GREENS).collect();
    facts(&self.content, &self.store, &greens)
  }
}

/// One generated push (the oracle's docs): which ref it moves, what it does (`act`), the ref it reads, the files of its
/// new tree, whether it sends a blob again, one byte more ([`Extra`]) and its order ([`Order`]).
type Step = (u8, u8, u8, Vec<(u8, Vec<u8>)>, bool, u8, u8);

/// A step's sixth byte read as three choices: its objects reversed (bit 0), the delta depth its pack carried (bits 1 and
/// 2), and the store recovered after it (the bits above, one value in three).
struct Extra {
  reversed: bool,
  depth: u64,
  recover: bool,
}

impl Extra {
  fn of(byte: u8) -> Extra {
    Extra {
      reversed: byte & 1 == 1,
      depth: u64::from((byte >> 1) & 3),
      recover: (byte >> 3) % 3 == 1,
    }
  }
}

/// A step's last byte read as its order: a push moving two refs committed a ref at a time from its one push (bit 0, a
/// push without `atomic`); its commit held back until the next step's push has committed (bit 1, a hook's wait); and,
/// when it sends again what a push held back holds, every such object rather than one blob (bit 2: two clients pushing
/// one commit at once, the held one's record left with no object and its own chain).
struct Order {
  split: bool,
  defer: bool,
  whole: bool,
}

impl Order {
  fn of(byte: u8) -> Order {
    Order {
      split: byte & 1 == 1,
      defer: byte & 2 == 2,
      whole: byte & 4 == 4,
    }
  }
}

/// What a generated history did, for the census.
#[derive(Debug, Default)]
struct Census {
  fast_forwards: u64,
  roots: u64,
  branched: u64,
  moved_to_another: u64,
  deletes: u64,
  atomic: u64,
  resent: u64,
  split: u64,
  deferred: u64,
  shared: u64,
  shared_whole: u64,
  recoveries: u64,
}

/// The push one step makes against `live` at `date`: its objects and its moves; counted in `census`. A step that sends
/// objects again sends what the push `held` back holds and the repository lacks when there is any (one blob, or all of
/// it when the step's order says whole), so this push commits it first; else a blob the repository holds.
fn planned(
  live: &Live,
  (step, held): (&Step, Option<&Pending>),
  date: u64,
  census: &mut Census,
) -> (Vec<Brought>, Vec<Planned>) {
  let (target, act, other, files, resend, ..) = step;
  let target = u64::from(*target) % GREENS;
  let other = (target + 1 + u64::from(*other) % (GREENS - 1)) % GREENS;
  let files: Vec<(Vec<u8>, Vec<u8>)> = files
    .iter()
    .map(|(name, bytes)| (vec![b'a' + name % 6], bytes.clone()))
    .collect();
  let mine = live.heads.get(&target).copied();
  let theirs = live.heads.get(&other).copied();
  let (mut objects, moves) = match (act % 6, mine, theirs) {
    (3, _, Some(theirs)) => {
      census.moved_to_another += 1;
      (Vec::new(), vec![(target, Some(theirs))])
    }
    (4, Some(_), _) => {
      census.deletes += 1;
      (Vec::new(), vec![(target, None)])
    }
    (2, _, Some(theirs)) => {
      census.branched += 1;
      let (objects, id) = commit_of(&files, &[theirs], date);
      (objects, vec![(target, Some(id))])
    }
    (1, Some(mine), _) => {
      census.atomic += 1;
      let (objects, id) = commit_of(&files, &[mine], date);
      (objects, vec![(target, Some(id)), (other, Some(id))])
    }
    (_, Some(mine), _) => {
      census.fast_forwards += 1;
      let (objects, id) = commit_of(&files, &[mine], date);
      (objects, vec![(target, Some(id))])
    }
    _ => {
      census.roots += 1;
      let (objects, id) = commit_of(&files, &[], date);
      (objects, vec![(target, Some(id))])
    }
  };
  if *resend {
    let mut sent = sent_again(live, (held, Order::of(step.6).whole), census);
    sent.append(&mut objects);
    objects = sent;
  }
  (objects, moves)
}

/// What a step sends again: what the push `held` back holds and the repository lacks, every such object when `whole`
/// (counted shared whole) and else its first blob (counted shared); else the first blob the repository holds (counted
/// resent); nothing when none of these is.
fn sent_again(
  live: &Live,
  (held, whole): (Option<&Pending>, bool),
  census: &mut Census,
) -> Vec<Brought> {
  let lacks = |(kind, id, _): &&Brought| {
    (whole || *kind == Kind::Blob) && live.store.repository.object(&live.content, id).is_none()
  };
  let lacked: Vec<Brought> = held
    .map(|pending| pending.brought.iter().filter(lacks).cloned().collect())
    .unwrap_or_default();
  if whole && !lacked.is_empty() {
    census.shared_whole += 1;
    return lacked;
  }
  if let Some(blob) = lacked.into_iter().next() {
    census.shared += 1;
    return vec![blob];
  }
  let Some(blob) = live.blobs.first() else {
    return Vec::new();
  };
  census.resent += 1;
  vec![blob.clone()]
}

/// A failure of the oracle's own step, named.
fn fail(why: impl std::fmt::Debug) -> TestCaseError {
  TestCaseError::fail(format!("{why:?}"))
}

/// A generated history's two stores, taking the same pushes in the same order: a reference never recovered and a live
/// one recovered after the steps that ask; the push a step held back, in both; and the census.
struct History {
  reference: Live,
  live: Live,
  held: Option<(Pending, Pending)>,
  census: Census,
}

impl History {
  /// Runs `steps`, comparing both stores' records after every step, and both whole after every recovery and at the end.
  fn run(steps: &[Step]) -> Result<Census, TestCaseError> {
    let mut history = History {
      reference: Live::new(),
      live: Live::new(),
      held: None,
      census: Census::default(),
    };
    for (index, step) in steps.iter().enumerate() {
      history.step(step, FIRST_DATE + u64::try_from(index).unwrap_or(0))?;
    }
    history.end()
  }

  /// One step: its push planned against the reference and admitted to both stores, then committed now, or held back
  /// until the next step's push has committed; then the live store recovered when the step asks.
  fn step(&mut self, step: &Step, date: u64) -> Result<(), TestCaseError> {
    let (extra, order) = (Extra::of(step.5), Order::of(step.6));
    let begun = self.begin(step, date, &extra, &order)?;
    if order.defer && self.held.is_none() {
      self.census.deferred += 1;
      self.held = Some(begun);
      return Ok(());
    }
    self.commit(begun)?;
    if let Some(held) = self.held.take() {
      self.commit(held)?;
    }
    prop_assert_eq!(
      &self.live.records,
      &self.reference.records,
      "both stores record alike"
    );
    if extra.recover {
      self.recover()?;
    }
    Ok(())
  }

  /// A step's push admitted to both stores.
  fn begin(
    &mut self,
    step: &Step,
    date: u64,
    extra: &Extra,
    order: &Order,
  ) -> Result<(Pending, Pending), TestCaseError> {
    let held = self.held.as_ref().map(|(held, _)| held);
    let (objects, moves) = planned(&self.reference, (step, held), date, &mut self.census);
    let objects: Vec<Brought> = if extra.reversed {
      objects.into_iter().rev().collect()
    } else {
      objects
    };
    let split = order.split && moves.len() > 1;
    self.census.split += u64::from(split);
    let theirs = self
      .reference
      .begin(&objects, extra.depth, (moves.clone(), split))
      .map_err(fail)?;
    let ours = self
      .live
      .begin(&objects, extra.depth, (moves, split))
      .map_err(fail)?;
    Ok((theirs, ours))
  }

  /// A push committed to both stores.
  fn commit(&mut self, (theirs, ours): (Pending, Pending)) -> Result<(), TestCaseError> {
    self.reference.commit(theirs).map_err(fail)?;
    self.live.commit(ours).map_err(fail)
  }

  /// The live store made again from its records alone, equal whole to the reference.
  fn recover(&mut self) -> Result<(), TestCaseError> {
    self.census.recoveries += 1;
    self.live = self.live.recovered().map_err(fail)?;
    prop_assert_eq!(self.live.facts(), self.reference.facts());
    Ok(())
  }

  /// The push still held back committed; both stores' records alike, and the live store, and one made again from its
  /// records, equal whole to the reference.
  fn end(mut self) -> Result<Census, TestCaseError> {
    if let Some(held) = self.held.take() {
      self.commit(held)?;
    }
    prop_assert_eq!(
      &self.live.records,
      &self.reference.records,
      "both stores record alike"
    );
    let recovered = self.live.recovered().map_err(fail)?;
    prop_assert_eq!(recovered.facts(), self.reference.facts());
    prop_assert_eq!(self.live.facts(), self.reference.facts());
    Ok(self.census)
  }
}

/// A generated step.
fn step() -> impl Strategy<Value = Step> {
  (
    any::<u8>(),
    any::<u8>(),
    any::<u8>(),
    proptest::collection::vec(
      (
        any::<u8>(),
        proptest::collection::vec(any::<u8>(), 0..BLOB_BYTES),
      ),
      1..4,
    ),
    any::<bool>(),
    any::<u8>(),
    any::<u8>(),
  )
}

proptest! {
  // Shape: generated histories a run: 64 (4 under Miri), each of up to 24 pushes.
  #![proptest_config(slates_test_seeds::unseeded(ProptestConfig {
    cases: slates_test_seeds::cases(if cfg!(miri) { 4 } else { 64 }),
    ..ProptestConfig::default()
  }))]

  /// A-662 (§4.17.1 "Durability and residency": the store after a recovery equals the store before; guard then apply,
  /// as `crates/db/tests/model.rs` drops and recovers the database at random points). Do: run generated histories of
  /// pushes against three refs (commits on a head, roots, commits on another ref's head, a ref moved to another's head,
  /// deletes, one commit moving two refs at once or a ref at a time from one push, blobs the repository holds sent
  /// again, pushes held back while the next commits, sharing a blob with it or everything it holds, objects in pack
  /// order and reversed, packs of several depths), against a store never recovered and one made again from its records
  /// alone after the steps that ask. Expect: every push accepted on both; both make the same records; after every
  /// recovery and at the end the two stores are equal whole: every position's id and row, every ref's D(k), heads,
  /// trees, derived values, reached set and its greens' versions, every content held with its holders, and the learned
  /// depth.
  #[test]
  fn t_a662_the_store_after_a_recovery_equals_the_store_before(
    steps in proptest::collection::vec(step(), 1..24),
  ) {
    History::run(&steps)?;
  }
}

/// A-662 (the oracle's non-vacuity census, over one fixed history). Do: run a history that makes every kind of push,
/// commits a push moving two refs a ref at a time from a pack two deep, holds a push back while the next commits a blob
/// it holds, holds one from a pack three deep (deeper than any before) back while the next, from a pack whole, sends
/// every object it holds, and recovers three times. Expect: the stores equal as the oracle checks, the learned depth
/// too, and every kind counted, so a dead branch of the generator can never pass the oracle unseen.
#[test]
fn t_a662_a_fixed_history_makes_every_kind_of_push_and_recovers() {
  // Shape: each commit's files: a blob over three windows and one within one.
  let files = |byte: u8| {
    vec![
      (byte, vec![byte; WINDOW * 2 + WINDOW / 2]),
      (byte.wrapping_add(1), vec![byte; 7]),
    ]
  };
  // Each sixth byte (`Extra`): 9 reversed and recovered, 2 at depth 1, 8 recovered, 5 reversed at depth 2, 14
  // recovered at depth 3, 1 reversed, 6 at depth 3. Each last byte (`Order`): 1 a ref at a time, 2 held back, 4 what
  // the push held back holds sent whole.
  let steps: Vec<Step> = vec![
    (0, 0, 0, files(1), false, 0, 0),
    (0, 0, 0, files(2), true, 9, 0),
    (1, 2, 1, files(3), false, 2, 0),
    (2, 3, 0, files(4), true, 8, 0),
    (0, 1, 0, files(5), false, 5, 1),
    (1, 4, 0, files(6), true, 14, 0),
    (1, 0, 0, files(7), false, 0, 2),
    (2, 2, 1, files(8), true, 1, 0),
    (0, 0, 0, files(9), false, 6, 2),
    (1, 0, 0, files(10), true, 0, 4),
  ];
  let census = History::run(&steps).expect("the history holds");
  let kinds = [
    ("fast-forwards", census.fast_forwards),
    ("roots", census.roots),
    ("branched", census.branched),
    ("moved to another", census.moved_to_another),
    ("deletes", census.deletes),
    ("atomic", census.atomic),
    ("resent", census.resent),
    ("a ref at a time", census.split),
    ("held back", census.deferred),
    ("shared", census.shared),
    ("shared whole", census.shared_whole),
  ];
  let never: Vec<&str> = kinds
    .iter()
    .filter(|(_, count)| *count == 0)
    .map(|(kind, _)| *kind)
    .collect();
  assert!(never.is_empty(), "never made: {never:?} in {census:?}");
  assert_eq!(census.recoveries, 3, "{census:?}");
}

/// A-662 (guard then apply: a replay refuses what is not what its record names, and leaves nothing). Do: replay a
/// record whose names' identity was changed, one whose objects the store holds already (a record the live admission
/// would not have made), and one whose head names a commit nobody sent. Expect: refused `Names` (no content of that
/// identity), `Diverged` and the store's `Missing` in turn, and each refused replay leaves the store as it was.
#[test]
fn t_a662_a_record_not_what_it_names_is_refused_and_leaves_nothing() {
  let mut live = Live::new();
  let (objects, head) = commit_of(&[(b"a".to_vec(), b"bytes".to_vec())], &[], FIRST_DATE);
  live
    .push(&objects, vec![(0, Some(head))], 0)
    .expect("pushed");
  let before = live.facts();
  let record = live.records.first().expect("a record").clone();
  let mut changed = record.clone();
  // Format: the names' identity follows the head (24 bytes) and the one move (18 and its head's 20; it has no base).
  if let Some(byte) = changed.get_mut(24 + 18 + 20) {
    *byte ^= 1;
  }
  let mut store = live.recovered().expect("recovered");
  assert!(matches!(
    replay_git(&mut store.content, &mut store.store, &changed),
    Err(ReplayRefused::Names(_))
  ));
  assert_eq!(store.facts(), before);
  assert!(matches!(
    replay_git(&mut store.content, &mut store.store, &record),
    Err(ReplayRefused::Diverged)
  ));
  assert_eq!(store.facts(), before);
  assert_a_head_nobody_sent_is_refused_and_leaves_nothing(&mut store, &before);
}

/// Main 01a20182's ruling of 2026-11-24 01:36 (a git green's version commits with its made commit or not at all, so no
/// commit is owed). Do: replay, over a store made again from a push's log, an owed commit's record of green key 0's
/// version 2 as a server before the ruling staged one. Expect: refused `OwedCommit` naming the key and the version,
/// and the store left as the push's record left it.
#[test]
fn t_a664_an_owed_commits_record_is_refused_typed_naming_its_green_and_version() {
  let mut live = Live::new();
  let (objects, head) = commit_of(&[(b"a".to_vec(), b"bytes".to_vec())], &[], FIRST_DATE);
  live
    .push(&objects, vec![(0, Some(head))], 0)
    .expect("pushed");
  let before = live.facts();
  let owed = super::owed::Owed {
    key: 0,
    version: 2,
    seconds: FIRST_DATE,
    message: "owed".to_owned(),
    name: "A U Thor".to_owned(),
    email: "author@example.com".to_owned(),
  };
  let mut store = live.recovered().expect("recovered");
  assert_eq!(
    replay_git(&mut store.content, &mut store.store, &owed.encode()),
    Err(ReplayRefused::OwedCommit { key: 0, version: 2 })
  );
  assert_eq!(store.facts(), before);
}

/// What the tag ref keyed 1 brought at its first version, its sets derived first: the count of objects.
fn tag_brought(live: &mut Live) -> Result<u64, StoreRefused> {
  live.store.repository.derive(&mut live.content, 1, 0)?;
  Ok(live.store.repository.brought(&live.content, 1, 0)?.len())
}

/// A-850 (main's ruling of 2026-11-21 21:35: a created ref's first version records its base, and a recovery replays it
/// from the record). Do: push a commit as the ref keyed 0, then an annotated tag of it as the ref keyed 1; read the tag
/// push's record; make the store again from the records; then make it again with the tag's record rewritten to name no
/// base, to name a version its base green never had, and to name the tag's own green. Expect: the record names the tag
/// made at ref 0's version 0; live and recovered, the tag's first version brings its tag object alone and the stores are
/// alike; with no base recorded the replay takes none, though the heads it meets would give one, and the tag brings its
/// commit's whole history (the record decides, not the replay); each impossible base is refused typed, `Base`.
#[test]
fn t_a850_a_recovery_replays_each_moves_base_from_its_record() {
  let mut live = Live::new();
  let (objects, head) = commit_of(&[(b"a".to_vec(), b"bytes".to_vec())], &[], FIRST_DATE);
  live
    .push(&objects, vec![(0, Some(head))], 0)
    .expect("pushed");
  let tag = tag_of(head, "v0");
  live
    .push(std::slice::from_ref(&tag), vec![(1, Some(tag.1))], 0)
    .expect("tagged");
  let read =
    Record::decode(live.records.get(1).expect("the tag's record"), FORMAT).expect("a record");
  assert_eq!(read.bases, vec![Some((0, 0))], "made at ref 0's version 0");
  let mut recovered = live.recovered().expect("recovered");
  assert_eq!(recovered.facts(), live.facts());
  assert_eq!(tag_brought(&mut live), Ok(1), "live: its tag object alone");
  assert_eq!(
    tag_brought(&mut recovered),
    Ok(1),
    "recovered: its tag object alone"
  );
  let rewritten = |bases: &[RecordedBase]| {
    RecordWriter::finish_packed(
      (read.deepest, &read.moves, bases),
      read.named,
      read.packed,
      read.sequence,
    )
    .expect("written")
  };
  *live.records.get_mut(1).expect("the tag's record") = rewritten(&[None]);
  let mut unbased = live.recovered().expect("recovered with no base");
  let whole = u64::try_from(objects.len() + 1).expect("a count");
  assert_eq!(
    tag_brought(&mut unbased),
    Ok(whole),
    "no base recorded: none taken"
  );
  for (green, version) in [(0, 5), (1, 0)] {
    *live.records.get_mut(1).expect("the tag's record") = rewritten(&[Some((green, version))]);
    assert!(
      matches!(
        live.recovered(),
        Err(ReplayRefused::Git(GitRefused::Store(StoreRefused::Base { green: g, version: v })))
          if (g, v) == (green, version)
      ),
      "a base at ({green}, {version}) is refused"
    );
  }
}

/// A-767 C5's record v5 (A-722's pack homing; A-724 piece 8c's names): a replay reads a version-5 record's names and
/// pack by their identities, locally, else from their region homes, and holds them for the record. Do: push a commit,
/// write its record as version 5, and replay it into an empty store twice: once holding its names and pack (as a fetch
/// from the region leaves them, or a restart's restored windows held for no one), once without them. Expect: the first
/// made again equal to the live store, which holds the names' content and the pack as its homing left them; the second
/// refused `Names` (missing, to be fetched first), the store left as it was.
#[test]
fn t_a767_c5_a_version_5_record_replays_from_its_names_and_pack_by_identity_and_refuses_without_them()
 {
  let mut live = Live::new();
  let (objects, head) = commit_of(&[(b"a".to_vec(), b"bytes".to_vec())], &[], FIRST_DATE);
  live
    .push(&objects, vec![(0, Some(head))], 0)
    .expect("pushed");
  let before = live.facts();
  let v5 = live.records.first().expect("a record").clone();
  let read = Record::decode(&v5, FORMAT).expect("a version-5 record");
  let ((identity, _), (pack, _)) = (
    read.named.expect("names named"),
    read.packed.expect("a pack named"),
  );
  let mut content = empty_content();
  live.fetched_into(&mut content, &v5);
  let mut store = GitStore::new(FORMAT);
  replay_git(&mut content, &mut store, &v5).expect("replayed from its names and pack");
  assert!(
    content.holders(&identity) >= 1,
    "the names are held for the record"
  );
  assert!(
    content.holders(&pack) >= 2,
    "the pack is held for the record and by its rows"
  );
  let made = Live {
    content,
    store,
    records: vec![v5.clone()],
    heads: live.heads.clone(),
    greens: live.greens.clone(),
    blobs: live.blobs.clone(),
  };
  assert_eq!(made.facts(), before, "the same store as the live one");
  let mut bare = empty_content();
  let mut store = GitStore::new(FORMAT);
  assert!(matches!(
    replay_git(&mut bare, &mut store, &v5),
    Err(ReplayRefused::Names(
      super::record_names::NamesRefused::Rows(slates_vcs::rows::RowsRefused::Missing)
    ))
  ));
  assert!(
    store.versions(0).is_empty(),
    "a refused replay made nothing"
  );
}

/// The last case of [`t_a662_a_record_not_what_it_names_is_refused_and_leaves_nothing`]: a record whose head names a
/// commit nobody sent is refused by the store as `Missing`, and leaves `store`'s facts `before`.
fn assert_a_head_nobody_sent_is_refused_and_leaves_nothing(store: &mut Live, before: &Facts) {
  let nobody = ObjectId::from_bytes(FORMAT, &[0x5a; 20]).expect("an id");
  let missing = RecordWriter::finish_packed((0, &[(1, 1, Some(nobody))], &[None]), None, None, 0)
    .expect("written");
  assert!(matches!(
    replay_git(&mut store.content, &mut store.store, &missing),
    Err(ReplayRefused::Git(GitRefused::Store(_)))
  ));
  assert_eq!(&store.facts(), before);
}

// ---------------------------------------------------------------------------------------------------------------------
// The owner shard.

/// The principal every test repository is created by, and so its owner.
pub(crate) fn owner() -> Principal {
  Principal::Uid {
    host: slates_db::HostId(0),
    uid: 1234,
  }
}

/// What these tests ask a creation for: git repository `name`, its default `main`, made by [`owner`] as a client's
/// creation is made (`test_store::created`, awaited in a task of the shard), never landed on the shard's thread.
fn git(name: &str) -> crate::test_store::Asked<'_> {
  (name, VcsTool::Git, WireFormat::Sha1, "main")
}

/// A-662 (one map, each tool's arm, made with the record and freed with it), with A-655 part 2b's Subversion records.
/// Do: create a git, a Mercurial and a Subversion repository; replay bytes that are no record into the Mercurial and
/// Subversion stores; take the Mercurial one's refusal as a recovery takes it; free all three. Expect: each store made
/// on the owner shard as its tool's arm, git's in its record's format, Subversion's records at revision 0 from its
/// creation's record; Mercurial's replay refused by its record's magic (A-687: an import's record replays there),
/// and Subversion's refused by the record's kind; the refused store given back and named unrecovered with why; after the frees no store
/// is held, none unrecovered, and nothing is charged.
#[test]
fn t_a662_each_tool_has_its_arm_made_with_its_record_and_freed_with_it() {
  // Each made through a client's request on a store-backed daemon (A-767 item 7: a creation lands on the store before
  // it is recorded, and a Subversion repository needs the store, C2).
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let [git, hg, svn] = [
    ("git", VcsTool::Git),
    ("hg", VcsTool::Mercurial),
    ("svn", VcsTool::Subversion),
  ]
  .map(|(name, tool)| {
    crate::test_store::create_on(&daemon, 0, &owner(), (name, tool, WireFormat::Sha1, "main")).0
  });
  crate::daemon::observe_first(&daemon, move |state| {
    assert_each_tool_has_its_arm(state, [git, hg, svn]);
    assert_bytes_that_are_no_record_are_refused(state, hg, svn);
    assert!(!super::replayed(state, hg, Err(ReplayRefused::Diverged)));
    assert!(!state.vcs_stores.holds(hg));
    assert_eq!(
      state.vcs_stores.unrecovered(hg),
      Some(&ReplayRefused::Diverged)
    );
    for repository in [git, hg, svn] {
      super::free(state, repository);
      assert!(!state.vcs_stores.holds(repository));
      assert_eq!(state.vcs_stores.unrecovered(repository), None);
    }
    assert_eq!(state.vcs_stores.charged(), 0);
  });
  daemon.stop();
}

/// The stores of [`t_a662_each_tool_has_its_arm_made_with_its_record_and_freed_with_it`]: each its tool's arm, git's
/// in its record's format, Subversion's records at revision 0.
fn assert_each_tool_has_its_arm(state: &mut ShardState, [git, hg, svn]: [RepositoryId; 3]) {
  let stores = &state.vcs_stores;
  assert!(matches!(
    stores.store(git),
    Some(RepositoryStore::Git(store)) if store.repository.format() == FORMAT
  ));
  assert!(matches!(
    stores.store(hg),
    Some(RepositoryStore::Mercurial(_))
  ));
  assert!(matches!(
    stores.store(svn),
    Some(RepositoryStore::Subversion(_))
  ));
  assert!(state.vcs_stores.mercurial(hg).is_some());
  // Made with its record: Subversion's revision 0, an empty root.
  let youngest = state
    .vcs_stores
    .subversion_records(svn)
    .map(|records| records.youngest());
  assert_eq!(youngest, Some(0));
}

/// The replays of [`t_a662_each_tool_has_its_arm_made_with_its_record_and_freed_with_it`]: bytes that are no record,
/// refused by the Mercurial record's magic and by the Subversion record's kind.
fn assert_bytes_that_are_no_record_are_refused(
  state: &mut ShardState,
  hg: RepositoryId,
  svn: RepositoryId,
) {
  let refused = [
    (
      hg,
      ReplayRefused::Mercurial(slates_hg::import::record::Refused::Magic),
    ),
    (
      svn,
      ReplayRefused::SvnRecord(slates_svn::commit::record::RecordRefused::Magic),
    ),
  ];
  for (repository, why) in refused {
    let room = slates_svn::migration::Room {
      entries: 0,
      bytes: 0,
    };
    assert_eq!(
      replay_into(&mut state.vcs_stores, repository, b"a record", Some(room)),
      Err(why)
    );
  }
}

/// A-662 (the wire's words for a store's refusal). Do: map a store's budget refusal, a record whose room the allocator
/// refused, and a moved green. Expect: `BudgetExceeded` with the room the budget had, then with what the shard could
/// admit now, then `ContentUnavailable`, counted.
#[test]
fn t_a662_a_store_refusal_reads_as_the_budget_or_unavailable() {
  crate::test_store::on_a_stored_shard(|state| {
    let budget = GitRefused::Store(StoreRefused::Content(ContentRefused::OverBudget {
      need: 10,
      room: 3,
    }));
    assert_eq!(
      super::refusal_of(state, &budget),
      Refusal::BudgetExceeded { available: 3 }
    );
    let available = state.store.admittable();
    assert_eq!(
      super::refusal_of(state, &GitRefused::Allocation),
      Refusal::BudgetExceeded { available }
    );
    let moved = GitRefused::Store(StoreRefused::Moved { green: 1 });
    assert_eq!(
      super::refusal_of(state, &moved),
      Refusal::ContentUnavailable
    );
    assert_eq!(state.refusals.get(super::COMMIT_REFUSED).copied(), Some(1));
  });
}

/// A push begun on the shard with `objects` admitted at `depth`.
fn begun_at(
  state: &mut ShardState,
  repository: RepositoryId,
  objects: &[Brought],
  depth: u64,
) -> GitPush {
  let mut push = GitPush::begin(&state.vcs_stores, repository).expect("a git store");
  let arriving: Vec<Incoming<'_>> = objects
    .iter()
    .map(|brought| incoming(brought, depth))
    .collect();
  push.admit_all(state, &arriving).expect("admitted");
  push
}

/// A push begun on the shard with `objects` admitted whole.
pub(crate) fn begun(
  state: &mut ShardState,
  repository: RepositoryId,
  objects: &[Brought],
) -> GitPush {
  begun_at(state, repository, objects, 0)
}

/// A-618's work for `push` on `green`, from `base` (a version and its tree) to `head`'s tree, read through A-638's view
/// with the room the shard lends the read.
pub(crate) fn work_of(
  state: &mut ShardState,
  (push, green): (&GitPush, DbVolumeId),
  (version, base): (u64, Option<ObjectId>),
  (head, tree_id): (ObjectId, ObjectId),
) -> slates_merge::engine::Increment {
  let key = |id: ObjectId| work::ObjectKey::new(id.as_bytes()).expect("a key");
  let ShardState {
    store,
    vcs_stores,
    greens,
    ..
  } = state;
  push
    .read((store, vcs_stores), |view| {
      let engine = greens.get(&green).expect("the green's engine");
      let asked = work::Push {
        name: *b"A-662 a push through its entry..",
        base_version: version,
        base_tree: base.map(key),
        tree: key(tree_id),
        head: Some(head.as_bytes()),
      };
      work::build(&asked, &engine, view, ROOM).map(|built| built.increment)
    })
    .expect("a view")
    .expect("the work")
}

/// The shard's state for `f`, in an awaiting history (a task of the shard: [`push_through_awaited`]).
pub(crate) fn on_state<T>(f: impl FnOnce(&mut ShardState) -> T) -> T {
  crate::state::with_state(f).expect("the shard's state")
}

/// `sealed`'s names and pack homed and landed (`vcs_store::commits::home_and_land`), asserted where it brings an object:
/// one that brings none has nothing to home, which `home_and_land` answers none for as it does a landing that fell
/// short, so the helpers asked it apart.
async fn landed_unless_empty(sealed: &mut super::SealedPush) {
  let brings = on_state(|state| {
    let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
    sealed
      .names_now(lent.stores)
      .is_ok_and(|(_, count)| count > 0)
  });
  let landed = crate::vcs_store::commits::home_and_land(sealed)
    .await
    .is_some();
  assert!(
    landed || !brings,
    "the push's names and pack homed and landed"
  );
}

/// `changes` appended with `sealed`'s objects and `moves` through A-635's append, from a task of the shard: its names
/// and pack homed and landed by awaiting (`vcs_store::commits::home_and_land`), never holding the shard through the
/// store's commit (main 01a20182's order of 2026-11-26, the shard-blocking allow-list).
pub(crate) async fn appended_awaited(
  repository: RepositoryId,
  changes: Vec<BranchChange>,
  (sealed, moves): (&mut super::SealedPush, &[StoreMove]),
) -> Result<Appended, crate::repository::push::AppendRefused> {
  // The landing's own answer, never dropped: a push whose names or pack fell short of landing is that test's failure,
  // named here, not a commit refused later for want of its changeset (main 01a20182's note of 2026-11-27 07:29). One
  // that brings no object has nothing to home (`home_and_land` answers none for it too).
  landed_unless_empty(sealed).await;
  on_state(|state| {
    let appended = crate::repository::push::push_sealed(
      state,
      (&owner(), repository),
      (changes, None),
      EntryParts::default(),
      (&mut *sealed, moves),
    );
    if appended.is_err() {
      sealed.release_homed(state);
    }
    crate::vcs_store::paths::whole_build::settle(state);
    appended
  })
}

/// One push through the shard, from a task of it: `objects` admitted, the work from `base` to the commit's tree, the
/// push sealed with its move and appended ([`appended_awaited`]). The version it made.
pub(crate) async fn push_through_awaited(
  (repository, green): (RepositoryId, DbVolumeId),
  objects: &[Brought],
  (base, head, tree_id): (Option<ObjectId>, ObjectId, ObjectId),
) -> u64 {
  let (mut sealed, built) = on_state(|state| {
    let push = begun(state, repository, objects);
    let version = state.greens.get(&green).expect("the green's engine").head();
    let built = work_of(state, (&push, green), (version, base), (head, tree_id));
    (push.seal(state).expect("sealed"), built)
  });
  let changes = vec![BranchChange::Update { green, work: built }];
  let moves = [(Target::Green(green), Some(head))];
  let made = appended_awaited(repository, changes, (&mut sealed, &moves))
    .await
    .expect("appended");
  // Committed, the push holds nothing: giving it back gives back nothing.
  on_state(|state| sealed.abandon(state));
  match made.changes.first() {
    Some(BranchAppended::Moved { version, .. }) => *version,
    other => panic!("not moved: {other:?}"),
  }
}

/// [`push_through_awaited`] with the push's whole map left to its build's task (A-664's live whole builds), as a push leaves it
/// when it is answered (the build is under way, not driven), from a task of the shard: its names and pack homed and
/// landed by awaiting
/// (`vcs_store::commits::home_and_land`), never holding the shard through the store's commit.
pub(crate) async fn push_unsettled_awaited(
  (repository, green): (RepositoryId, DbVolumeId),
  objects: &[Brought],
  (base, head, tree_id): (Option<ObjectId>, ObjectId, ObjectId),
) {
  let (mut sealed, built) = on_state(|state| {
    let push = begun(state, repository, objects);
    let version = state.greens.get(&green).expect("the green's engine").head();
    let built = work_of(state, (&push, green), (version, base), (head, tree_id));
    (push.seal(state).expect("sealed"), built)
  });
  let changes = vec![BranchChange::Update { green, work: built }];
  let moves = [(Target::Green(green), Some(head))];
  landed_unless_empty(&mut sealed).await;
  on_state(|state| {
    crate::repository::push::push_sealed(
      state,
      (&owner(), repository),
      (changes, None),
      EntryParts::default(),
      (&mut sealed, &moves),
    )
    .expect("appended");
    sealed.abandon(state);
  });
}

/// The root tree a commit's content names.
pub(crate) fn tree_of(objects: &[Brought]) -> ObjectId {
  objects
    .iter()
    .find(|(kind, ..)| *kind == Kind::Tree)
    .map(|(_, id, _)| *id)
    .expect("a tree")
}

/// Branch `topic` made at `version` of `from`, with no work of its own.
fn topic_at(from: DbVolumeId, version: u64) -> Vec<BranchChange> {
  vec![BranchChange::Create {
    name: "topic".to_owned(),
    from,
    version,
    work: None,
  }]
}

/// `topic`'s store move to `head`, named by its branch until its append makes its green.
fn topic_move(head: ObjectId) -> [StoreMove; 1] {
  [(Target::Created("topic".to_owned()), Some(head))]
}

/// The green an append made for its new branch.
fn created_green(made: &Appended) -> DbVolumeId {
  match made.changes.first() {
    Some(BranchAppended::Created { green, .. }) => *green,
    other => panic!("not created: {other:?}"),
  }
}

/// `repository`'s records, in the order its register received them.
pub(crate) fn records(state: &ShardState, repository: RepositoryId) -> Vec<Vec<u8>> {
  state
    .db
    .partition()
    .repositories()
    .objects(repository)
    .map(<[u8]>::to_vec)
    .collect()
}

/// Repository `repository`'s derivation turned to its end on this shard, in this step: every version's sets known.
fn derive_settled(state: &mut ShardState, repository: RepositoryId) {
  while super::git_derive::turn(state, repository) == super::git_derive::Turned::More {}
}

/// The store made again from the partition's log (`super::rebuild`, the recovery's own replay) equals the live one,
/// its whole builds settled, whole over the refs keyed `greens`, every record replayed and none refused: the rebuild
/// settled in this step ([`assert_made_again_whole_awaited`] awaits its task, which fills a let-go pack from the node's
/// store).
pub(crate) fn assert_made_again_whole(
  state: &mut ShardState,
  repository: RepositoryId,
  greens: &[u64],
) {
  let before = made_again_begun(state, repository, greens);
  super::settle_rebuild(state, repository);
  made_again_equal(state, (repository, greens), before);
}

/// [`assert_made_again_whole`], its rebuild run by its own task and awaited (`vcs_store::rebuilt`), as a recovery's
/// runs: the task reads a pack whose windows were let go from the node's store before its replay (A-767 C5), which a
/// rebuild settled in one step never does (main 01a20182's ruling of 2026-11-27 07:21, the landed let-go's flip).
pub(crate) async fn assert_made_again_whole_awaited(repository: RepositoryId, greens: &[u64]) {
  let before = on_state(|state| made_again_begun(state, repository, greens));
  super::rebuilt(repository).await;
  on_state(|state| made_again_equal(state, (repository, greens), before));
}

/// What the live store showed before its rebuild began, for [`made_again_equal`] to hold the store made again to: its
/// facts over `greens`, its records' count, and the replays counted so far.
type MadeAgainBefore = (Facts, u64, u64);

/// The live store's facts over `greens` settled, then its rebuild begun (`super::rebuild`): what it showed before.
fn made_again_begun(
  state: &mut ShardState,
  repository: RepositoryId,
  greens: &[u64],
) -> MadeAgainBefore {
  // The live store's whole builds run in slices after a push's answer, and a rebuild settles its own before it is
  // compared (`settle_rebuild`), so the live store is compared settled too: otherwise a build under way holds what it
  // has put so far and the two differ in holders and contents while their rows and refs agree.
  super::paths::whole_build::settle(state);
  // So are its derivations: a version admitted with no walk has its sets derived when first read, into the repository's
  // memo, never recorded (a fetch's read, or the derivation behind a push), which the store made again derives when it is
  // asked; each side is derived whole first (A-916).
  derive_settled(state, repository);
  // And its index's upkeep: a merge begun by a fetch's first lookups (`index_upkeep::looked_up`) or a rebuild's end
  // (`index_upkeep::built`) runs as a task of its own, so either side's tables are read merged whole, never mid-merge
  // (docs/bugs/2026-11-26-a-made-again-compare-read-the-index-mid-upkeep.md).
  super::index_upkeep::merged_whole(state, repository);
  // And its transient recent read-cache (never recorded in the log; populated by prior synchronous reads such as
  // `cloned` before the comparison).
  if let Some((content, store)) = state.vcs_stores.git(repository) {
    let _ = store.repository.let_go_recent(content);
  }
  let live = {
    let (content, store) = state.vcs_stores.git_ref(repository).expect("the store");
    facts(content, store, greens)
  };
  let count = u64::try_from(records(state, repository).len()).expect("a count");
  let replayed = state.refusals.get(super::REPLAYED).copied().unwrap_or(0);
  super::rebuild(state, repository);
  (live, count, replayed)
}

/// The store made again, its rebuild ended, equal to what the live one showed `before`: none refused, every record
/// replayed once more.
fn made_again_equal(
  state: &mut ShardState,
  (repository, greens): (RepositoryId, &[u64]),
  (live, count, replayed): MadeAgainBefore,
) {
  assert_eq!(state.vcs_stores.unrecovered(repository), None);
  derive_settled(state, repository);
  super::index_upkeep::merged_whole(state, repository);
  if let Some((content, store)) = state.vcs_stores.git(repository) {
    let _ = store.repository.let_go_recent(content);
  }
  let made = {
    let (content, store) = state
      .vcs_stores
      .git_ref(repository)
      .expect("the store made again");
    facts(content, store, greens)
  };
  assert_eq!(made, live);
  assert_eq!(
    state.refusals.get(super::REPLAYED).copied(),
    Some(replayed + count)
  );
}

/// A-662 (a push without `atomic`, a ref at a time from one sealed push, as `repository::push` appends each). Do: admit
/// a commit's objects from a pack whose chains were two deep and seal the push; append its move of the default branch;
/// then, from the same push, append `topic` made at that commit; make the store again from the log. Expect: the second
/// record holds the push's deepest chain and its move alone, the first append having committed every object; the store
/// made again equal whole, both records replayed and none refused.
#[test]
fn t_a662_a_push_appended_a_ref_at_a_time_is_made_again_from_its_records() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("split")).await;
    let files = [(b"README".to_vec(), b"one\n".to_vec())];
    let (objects, one) = commit_of(&files, &[], FIRST_DATE);
    let (mut sealed, work) = on_state(|state| {
      let push = begun_at(state, repository, &objects, DEEP);
      let work = work_of(state, (&push, root), (0, None), (one, tree_of(&objects)));
      (push.seal(state).expect("sealed"), work)
    });
    let main = vec![BranchChange::Update { green: root, work }];
    let moves = [(Target::Green(root), Some(one))];
    appended_awaited(repository, main, (&mut sealed, &moves))
      .await
      .expect("the default branch");
    let made = appended_awaited(
      repository,
      topic_at(root, 1),
      (&mut sealed, &topic_move(one)),
    )
    .await
    .expect("topic");
    on_state(|state| {
      sealed.abandon(state);
      let last = records(state, repository).pop().expect("a record");
      let read = Record::decode(&last, FORMAT).map(|record| (record.deepest, named_count(&record)));
      assert_eq!(read, Ok((DEEP, 0)));
      let greens = [green_key(root), green_key(created_green(&made))];
      assert_made_again_whole(state, repository, &greens);
    });
  });
}

/// A-662 (two pushes in flight at once, as a hook's wait allows: one commits what the other holds). Do: admit one
/// commit's objects into two pushes, the second from a pack whose chains were two deep, and seal both; append the
/// first, moving the default branch; then the second, making `topic` at that commit; make the store again from the
/// log. Expect: the second record holds no object, the first's commit having given every one its position, and the
/// second's chain; the store made again equal whole, its learned depth the second's chain, both records replayed.
#[test]
fn t_a662_a_push_whose_objects_another_committed_first_records_none_of_them() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("twice")).await;
    let files = [(b"README".to_vec(), b"one\n".to_vec())];
    let (objects, one) = commit_of(&files, &[], FIRST_DATE);
    let (mut first, mut second, work) = on_state(|state| {
      let first = begun(state, repository, &objects);
      let second = begun_at(state, repository, &objects, DEEP);
      let work = work_of(state, (&first, root), (0, None), (one, tree_of(&objects)));
      let first = first.seal(state).expect("sealed");
      (first, second.seal(state).expect("sealed"), work)
    });
    let main = vec![BranchChange::Update { green: root, work }];
    let moves = [(Target::Green(root), Some(one))];
    appended_awaited(repository, main, (&mut first, &moves))
      .await
      .expect("the first");
    on_state(|state| first.abandon(state));
    let made = appended_awaited(
      repository,
      topic_at(root, 1),
      (&mut second, &topic_move(one)),
    )
    .await
    .expect("the second");
    on_state(|state| {
      second.abandon(state);
      let last = records(state, repository).pop().expect("a record");
      let read = Record::decode(&last, FORMAT).map(|record| (record.deepest, named_count(&record)));
      assert_eq!(read, Ok((DEEP, 0)));
      let learned = state
        .vcs_stores
        .git_ref(repository)
        .map(|(_, store)| store.repository.learned_depth());
      assert_eq!(learned, Some(DEEP));
      let greens = [green_key(root), green_key(created_green(&made))];
      assert_made_again_whole(state, repository, &greens);
    });
  });
}

/// A-662 (a push without `atomic`: each ref its own append, the push kept whole by its caller). Do: push a first commit;
/// then admit a second push's objects, seal it and append it with a work made against the stale version 0, which the
/// verdict refuses; append it again with the work made against version 1. Expect: the stale append
/// refused with nothing applied, the store unmoved and the push still holding its objects; the second append accepted
/// as version 2, its record holding every object the push brought, and the store's ref at the new head.
#[test]
fn t_a662_a_refused_ref_leaves_the_push_whole_for_the_next() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("tree")).await;
    let files = [(b"README".to_vec(), b"one\n".to_vec())];
    let (first, one) = commit_of(&files, &[], FIRST_DATE);
    let first_tree = tree_of(&first);
    push_through_awaited((repository, root), &first, (None, one, first_tree)).await;
    let files = [(b"README".to_vec(), b"two\n".to_vec())];
    let (second, two) = commit_of(&files, &[one], FIRST_DATE + 1);
    let second_tree = tree_of(&second);
    let (mut sealed, (stale, fresh), (held, kept)) = on_state(|state| {
      let push = begun(state, repository, &second);
      let stale = work_of(state, (&push, root), (0, None), (two, second_tree));
      let fresh = work_of(
        state,
        (&push, root),
        (1, Some(first_tree)),
        (two, second_tree),
      );
      let sealed = push.seal(state).expect("sealed");
      let held = state.vcs_stores.content().map(ContentStore::used);
      (
        sealed,
        (stale, fresh),
        (held, super::homes::region_held_here()),
      )
    });
    let moves = [(Target::Green(root), Some(two))];
    let changes = vec![BranchChange::Update {
      green: root,
      work: stale,
    }];
    assert!(
      appended_awaited(repository, changes, (&mut sealed, &moves))
        .await
        .is_err()
    );
    // Landed, the refused push's pack may be let go by its home (`homes::landed_pack_here`), its reads bringing it
    // back: brought back here, as its next read's driver would, so its objects are judged by identity.
    let pack = sealed.push.stored_pack();
    brought_back_settled(repository, pack.as_slice()).await;
    on_state(|state| {
      // The refused push's homing left its names and pack with their region home (this shard): the home's, let go
      // here as the home lets go of content no record names; the repository holds nothing more.
      let_go_region_holds_since(state, &kept);
      // The push left whole as the design promises it, by identity: every object it brought read back whole through
      // its own view; and the store holding no more than before, as no record took a hold (the first push's landed
      // let-go between them may hold less, main's ruling of 2026-11-27 10:33: no resident-bytes equality).
      assert!(
        pushed_whole(state, (repository, &sealed), &second),
        "the refused push's objects read whole"
      );
      let used = state.vcs_stores.content().map(ContentStore::used);
      assert!(
        used <= held,
        "no more held after the refusal: {used:?} against {held:?}"
      );
      assert_eq!(records(state, repository).len(), 1);
    });
    let changes = vec![BranchChange::Update {
      green: root,
      work: fresh,
    }];
    let made = appended_awaited(repository, changes, (&mut sealed, &moves))
      .await
      .expect("appended");
    on_state(|state| {
      assert!(matches!(
        made.changes.first(),
        Some(BranchAppended::Moved { version: 2, .. })
      ));
      sealed.abandon(state);
      let last = records(state, repository).pop().expect("a record");
      let read = Record::decode(&last, FORMAT).expect("a record");
      assert_eq!(named_count(&read), second.len());
      let (content, store) = state.vcs_stores.git_ref(repository).expect("the store");
      let key = green_key(root);
      let newest = store
        .repository
        .versions(key)
        .checked_sub(1)
        .expect("a version");
      assert_eq!(store.repository.head(content, key, newest), Some(two));
    });
  });
}

/// A-662 (§4.17.1 "Durability and residency" over the owner shard; A-635's append). Do: create a git repository; admit
/// a push's objects and abandon it; push a first commit and a fast-forward through the append, each sealed into the
/// store; read the partition's register; make the store again from the log (`rebuild`, the recovery's own replay); free
/// the repository's store. Expect: the abandoned push leaves nothing held or charged; each push moves the root's green
/// and the store's ref; the register holds one record a push, in order, the second holding only the objects the first
/// did not bring; the store's charge is what its content store holds; the store made again equals the live one whole
/// and replayed both records; freeing gives every byte back.
#[test]
fn t_a662_a_pushs_objects_ride_its_entry_and_the_log_makes_the_same_store() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("kernel")).await;
    let files = [(b"README".to_vec(), b"one\n".to_vec())];
    let (first, one) = commit_of(&files, &[], FIRST_DATE);
    on_state(|state| assert_an_abandoned_push_leaves_nothing(state, repository, &first));
    let first_tree = tree_of(&first);
    assert_eq!(
      push_through_awaited((repository, root), &first, (None, one, first_tree)).await,
      1
    );
    let files = [
      (b"README".to_vec(), b"one\n".to_vec()),
      (b"src".to_vec(), b"two\n".to_vec()),
    ];
    let (second, two) = commit_of(&files, &[one], FIRST_DATE + 1);
    let second_tree = tree_of(&second);
    assert_eq!(
      push_through_awaited(
        (repository, root),
        &second,
        (Some(first_tree), two, second_tree)
      )
      .await,
      2
    );
    let key = green_key(root);
    on_state(|state| {
      assert_recorded_and_charged(state, repository, root, (first.len(), second.len()));
      let (content, store) = state.vcs_stores.git_ref(repository).expect("the store");
      assert_eq!(store.version_of(content, key, &one), Some((1, first_tree)));
      assert_eq!(store.version_of(content, key, &two), Some((2, second_tree)));
      assert_eq!(store.versions(key), &[1, 2]);
    });
    // Made again by its rebuild's own task, which fills a let-go pack from the node's store (the landed let-go's flip).
    assert_made_again_whole_awaited(repository, &[key]).await;
    on_state(|state| {
      // The records' own holds of their names and packs, which a free leaves (a rebuild replays the same records), let go
      // as a destroy of the repository lets them go with its records.
      super::release_record_holds(state, repository);
      super::free(state, repository);
      // The region's own holds of the pushes' names and packs (this shard their home) are the home's, not the
      // repository's: let go as the home lets go of content no record names, then nothing is held or charged.
      let_go_region_holds_since(state, &[]);
      assert_eq!(state.vcs_stores.charged(), 0);
      assert_eq!(state.vcs_stores.content().map(ContentStore::used), Some(0));
    });
  });
}

/// Whether every one of `objects` reads back whole, its type and bytes, by its id through `sealed`'s own view over
/// `repository` (`views::PushedObjects`, the index first and then the push), the shard's chunk store lent to the read
/// as every read of the repository's windows is (`vcs_store::Lent`).
fn pushed_whole(
  state: &mut ShardState,
  (repository, sealed): (RepositoryId, &super::SealedPush),
  objects: &[Brought],
) -> bool {
  use slates_git::receive::works::PushedBytes as _;
  let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
  let Some((content, git)) = lent.stores.git_ref(repository) else {
    return false;
  };
  let view = slates_git::store::views::PushedObjects::new(&git.repository, content, &sealed.push);
  objects.iter().all(|(kind, id, bytes)| {
    view
      .pushed_object(id)
      .is_some_and(|(read, got)| read == *kind && got.as_ref() == bytes.as_slice())
  })
}

/// A push of `objects` to `repository` admitted and abandoned leaves nothing held or charged.
fn assert_an_abandoned_push_leaves_nothing(
  state: &mut ShardState,
  repository: RepositoryId,
  objects: &[Brought],
) {
  let mut abandoned = GitPush::begin(&state.vcs_stores, repository).expect("a git store");
  let arriving: Vec<Incoming<'_>> = objects.iter().map(|brought| incoming(brought, 0)).collect();
  abandoned.admit_all(state, &arriving).expect("admitted");
  assert!(!abandoned.quarantine().is_empty());
  abandoned.abandon(state);
  assert_eq!(state.vcs_stores.content().map(ContentStore::used), Some(0));
  assert_eq!(state.vcs_stores.charged(), 0);
}

/// The register holds one record a push, the second holding only what the first did not bring, and the store's
/// charge is what its content store holds.
fn assert_recorded_and_charged(
  state: &ShardState,
  repository: RepositoryId,
  root: DbVolumeId,
  (first, second): (usize, usize),
) {
  let records = records(state, repository);
  let read: Vec<Record> = records
    .iter()
    .map(|bytes| Record::decode(bytes, FORMAT).expect("a record"))
    .collect();
  let counts: Vec<usize> = read.iter().map(named_count).collect();
  // The second push's README blob is the first's, already held, so only its new blob, tree and commit are recorded.
  assert_eq!(counts, vec![first, second - 1]);
  assert!(read.iter().all(|record| record.moves.len() == 1
    && record.moves.first().map(|movement| movement.0) == Some(green_key(root))));
  let used = state.vcs_stores.content().map_or(0, ContentStore::used);
  assert!(used > 0);
  assert_eq!(state.vcs_stores.charged(), used);
}

/// A-662 (a new branch's move keyed by the green its append makes). Do: push a first commit to the default branch; then
/// create `topic` at a commit on it through the append, made at the default branch's version 1, its store move naming
/// the branch by name. Expect: the branch made as a new green at its version 1; its store keyed by that green, at
/// version 1 with the new head; the record naming that key.
#[test]
fn t_a662_a_created_branch_is_keyed_by_the_green_its_append_makes() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("made")).await;
    let files = [(b"README".to_vec(), b"one\n".to_vec())];
    let (first, one) = commit_of(&files, &[], FIRST_DATE);
    let first_tree = tree_of(&first);
    push_through_awaited((repository, root), &first, (None, one, first_tree)).await;
    let files = [(b"README".to_vec(), b"topic\n".to_vec())];
    let (topic, head) = commit_of(&files, &[one], FIRST_DATE + 1);
    let (mut sealed, work) = on_state(|state| {
      let push = begun(state, repository, &topic);
      let work = work_of(
        state,
        (&push, root),
        (1, Some(first_tree)),
        (head, tree_of(&topic)),
      );
      (push.seal(state).expect("sealed"), work)
    });
    let changes = vec![BranchChange::Create {
      name: "topic".to_owned(),
      from: root,
      version: 1,
      work: Some(work),
    }];
    let made = appended_awaited(repository, changes, (&mut sealed, &topic_move(head)))
      .await
      .expect("appended");
    on_state(|state| {
      sealed.abandon(state);
      let Some(BranchAppended::Created { green, version: 1 }) = made.changes.first().cloned()
      else {
        panic!("not created: {made:?}");
      };
      let key = green_key(green);
      let (content, store) = state.vcs_stores.git_ref(repository).expect("the store");
      assert_eq!(store.versions(key), &[1]);
      assert_eq!(store.repository.head(content, key, 0), Some(head));
      let last = records(state, repository).pop().expect("a record");
      let read = Record::decode(&last, FORMAT).expect("a record");
      assert_eq!(read.moves, vec![(key, 1, Some(head))]);
    });
  });
}

/// The files of the map the store holds for `green`, a green of `repository`, when it is of `version` (A-664 part 3).
fn kept_files(
  state: &ShardState,
  repository: RepositoryId,
  green: DbVolumeId,
  version: u64,
) -> Option<BTreeMap<Vec<u8>, slates_vcs::derived::paths::Entry>> {
  let (content, git) = state.vcs_stores.git_ref(repository)?;
  let paths = git.paths.as_ref()?;
  let head = git
    .heads
    .get(&green_key(green))
    .filter(|head| head.version == version)?;
  paths.files(content, head.root).ok()
}

/// A-664 part 3 (its first piece: a push's version keeps its map of paths to git's files, as a submit's does). Do: push
/// a commit of two files to a git repository's root green through A-635's append. Expect: the green's new version keeps
/// a map holding both, each a regular file whose content is its blob's bytes as an object, built whole (the green's
/// first version) and none refused.
#[test]
fn t_a664_p3_a_pushs_version_keeps_its_map_of_gits_files() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, green) = crate::test_store::created(&owner(), git("pushed")).await;
    let (a, a_bytes) = blob(b"alpha\n");
    let (b, b_bytes) = blob(b"beta\n");
    let (tree_id, tree_bytes) = tree(&[(b"a".to_vec(), a), (b"b".to_vec(), b)]);
    let (head, commit_bytes) = commit(tree_id, &[], FIRST_DATE);
    let objects: Vec<Brought> = vec![
      (Kind::Blob, a, a_bytes.clone()),
      (Kind::Blob, b, b_bytes.clone()),
      (Kind::Tree, tree_id, tree_bytes),
      (Kind::Commit, head, commit_bytes),
    ];
    let version = push_through_awaited((repository, green), &objects, (None, head, tree_id)).await;
    on_state(|state| {
      let files = kept_files(state, repository, green, version).expect("the version's map");
      let content = state.vcs_stores.content().expect("the content store");
      let file = |bytes: &[u8]| slates_vcs::derived::paths::Entry {
        class: slates_git::derived::FileClass::File.class(),
        content: content.object_id(bytes),
      };
      let expected = BTreeMap::from([
        (b"a".to_vec(), file(&a_bytes)),
        (b"b".to_vec(), file(&b_bytes)),
      ]);
      assert_eq!(files, expected);
      let counted = |name: &str| state.refusals.get(name).copied();
      assert_eq!(
        (counted(super::paths::BUILT), counted(super::paths::REFUSED)),
        (Some(1), None)
      );
    });
  });
}

/// A-681 (§4.17.2's reaping, applied to an HTTP commit's transaction). Do: keep a transaction begun at instant 1,000,
/// release idle ones at 1,500 against a bound of 1,000, take it and put it back then, release at 2,400, then at 2,600.
/// Expect it kept through the first two releases (its last step at 1,500 is within the bound at 2,400) and released by
/// the third, after which no take finds it.
#[test]
fn an_http_commit_idle_past_the_edges_idle_bound_is_released() {
  use slates_svn::commit::drive::Setup;
  use slates_svn::dav::commit::{DavCommit, World};
  use slates_svn::dump::Uuid;
  use slates_svn::lock::{AprTime, CommitLocks};
  use slates_svn::migration::{Repository, Room};

  let room = Room {
    entries: 1 << 20,
    bytes: 1 << 30,
  };
  let uuid = Uuid::parse(b"00000000-0000-4000-8000-000000000681").unwrap();
  let records = Repository::new(uuid, b"2026-11-20T00:00:00.000000Z", room).unwrap();
  let world = World {
    index: records.index(),
    green: &records,
    locks: records.locks(),
  };
  let setup = Setup {
    base_path: String::from("/"),
    repository_url: String::from("/project"),
    filesystem: String::from("project"),
    transaction: String::from("0-1"),
    locks: CommitLocks {
      user: Some(String::from("alice")),
      presented: BTreeMap::new(),
      keep: false,
    },
    now: AprTime(1),
    room: 1 << 20,
    rules: None,
    revision_properties: Vec::new(),
  };
  let texts = Box::new(slates_svn::commit::drive::HeldTexts::new());
  let commit = DavCommit::begin(setup, &world, &|_| Ok(()), texts).unwrap();
  let id = RepositoryId { bytes: [6; 16] };
  let mut stores = super::VcsStores::default();
  stores.begin_dav_commit(id, b"alice", String::from("0-1"), (commit, 1_000));
  stores.release_idle_dav_commits(1_500, Some(1_000));
  let taken = stores.take_dav_commit(id, b"alice", ("0-1", 1_500));
  let found = taken.is_some();
  if let Some(commit) = taken {
    stores.keep_dav_commit(id, b"alice", "0-1", (commit, 1_500));
  }
  stores.release_idle_dav_commits(2_400, Some(1_000));
  let kept = stores.dav_commits.len();
  stores.release_idle_dav_commits(2_600, Some(1_000));
  let after = stores
    .take_dav_commit(id, b"alice", ("0-1", 2_600))
    .is_some();
  assert_eq!((found, kept, after), (true, 1, false));
}

/// A git repository `name` of `pushes` pushes to its root green, each a commit changing `README` over the one before,
/// made and pushed from a task of the shard ([`push_through_awaited`]): its id and root.
async fn pushed_many_awaited(name: &str, pushes: u64) -> (RepositoryId, DbVolumeId) {
  let (repository, root) = crate::test_store::created(&owner(), git(name)).await;
  let mut parent: Option<(ObjectId, ObjectId)> = None;
  for push in 0..pushes {
    let files = [(b"README".to_vec(), format!("push {push}\n").into_bytes())];
    let parents: Vec<ObjectId> = parent.iter().map(|(commit, _)| *commit).collect();
    let (objects, commit) = commit_of(&files, &parents, FIRST_DATE.saturating_add(push));
    let tree = tree_of(&objects);
    let base = parent.map(|(_, tree)| tree);
    push_through_awaited((repository, root), &objects, (base, commit, tree)).await;
    parent = Some((commit, tree));
  }
  (repository, root)
}

/// A-732's sibling for git (main's ruling of 2026-11-20: a large repository's rebuild in one step spun past the
/// watchdog and crash-looped the daemon). Do: push five commits to a git repository; make its store again from the log.
/// Expect: the rebuild under way and the store lent to nothing; its five records replayed a turn each at least (a pack
/// record over as many as its units take, A-722 part 4); then the store
/// lent again and its green's map made again by its build. Red before the change: the store was made whole at once.
#[test]
fn t_a732_a_git_rebuild_lends_nothing_and_replays_a_record_a_turn() {
  let seen = crate::test_store::run_on_stored_shard(|| async {
    // Kind (3) (main's rule of 2026-11-27 10:33): it steps the rebuild's turns itself to count them, which a task's
    // fill of a let-go pack would take from it; made again over let-go windows:
    // `vcs_store::tests::t_a664_a_store_made_again_compares_its_index_tables_merged_whole_on_both_sides`.
    crate::test_store::keep_landed_here();
    let (repository, root) = pushed_many_awaited("sliced-rebuild", 5).await;
    on_state(|state| {
      let records = records(state, repository).len();
      super::rebuild(state, repository);
      let during = (
        state.vcs_stores.rebuilding(repository),
        state.vcs_stores.git_ref(repository).is_none(),
      );
      let mut turns = 0usize;
      while super::rebuild_turn_once(state, repository) {
        turns = turns.saturating_add(1);
      }
      let lent =
        state.vcs_stores.git_ref(repository).is_some() && !state.vcs_stores.rebuilding(repository);
      crate::vcs_store::paths::whole_build::settle(state);
      let mapped = state
        .vcs_stores
        .git_ref(repository)
        .is_some_and(|(_, git)| git.heads.contains_key(&green_key(root)));
      (during, turns >= records && records == 5, lent, mapped)
    })
  });
  assert_eq!(seen, ((true, true), true, true, true));
}

/// Shape: the files of the one commit whose push's record holds many objects: enough that a replay a unit a turn takes
/// many turns, few enough for a test's step.
const MANY_FILES: usize = 64;

/// A-722 part 4 (main's ruling 2026-11-20: a large pack record's replay ran in one turn and crash-looped the daemon). Do:
/// push one commit of [`MANY_FILES`] files to a git repository, one record whose pack holds every blob, the tree and the
/// commit; make its store again from the log, each turn held to no time at all. Expect: the one record replayed over
/// at least as many turns as its pack has objects, and the store made again holding the commit at the green's head.
/// Red before the change: the record was replayed whole in one turn.
#[test]
fn t_a722_p4_a_many_object_pack_record_is_replayed_over_many_turns() {
  let seen = crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("many-objects")).await;
    let files: Vec<(Vec<u8>, Vec<u8>)> = (0..MANY_FILES)
      .map(|n| {
        (
          format!("f{n}").into_bytes(),
          format!("file {n}\n").into_bytes(),
        )
      })
      .collect();
    let (objects, commit) = commit_of(&files, &[], FIRST_DATE);
    let tree = tree_of(&objects);
    push_through_awaited((repository, root), &objects, (None, commit, tree)).await;
    on_state(|state| {
      let held = records(state, repository).len();
      super::rebuild(state, repository);
      let mut turns = 0usize;
      while super::rebuild_turn_once_within(state, repository, 0) {
        turns = turns.saturating_add(1);
      }
      crate::vcs_store::paths::whole_build::settle(state);
      let key = green_key(root);
      let head = state
        .vcs_stores
        .git_ref(repository)
        .and_then(|(content, git)| {
          let newest = git.repository.versions(key).checked_sub(1)?;
          git.repository.head(content, key, newest)
        });
      (held, turns >= objects.len(), head == Some(commit))
    })
  });
  assert_eq!(seen, (1, true, true));
}

/// A-722 part 4 (a push's seal and stage a unit at a time on the owner, `GitPush::sealing`). Do: begin a push of one
/// commit of [`MANY_FILES`] files; seal it a turn at a time, each turn held to no time at all, counting the turns; land
/// it. Expect: more turns than the push holds objects; the push landed, its green's head the commit.
#[test]
fn t_a722_p4_a_pushs_seal_takes_many_turns_and_lands() {
  let seen = crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("many-sealed")).await;
    let files: Vec<(Vec<u8>, Vec<u8>)> = (0..MANY_FILES)
      .map(|n| {
        (
          format!("f{n}").into_bytes(),
          format!("file {n}\n").into_bytes(),
        )
      })
      .collect();
    let (objects, commit) = commit_of(&files, &[], FIRST_DATE);
    let tree = tree_of(&objects);
    let (mut sealed, built, turns) = on_state(|state| {
      let push = begun(state, repository, &objects);
      let version = state.greens.get(&root).expect("the green's engine").head();
      let built = work_of(state, (&push, root), (version, None), (commit, tree));
      let mut sealing = push.sealing(state).expect("sealing");
      let mut turns = 0usize;
      let sealed = loop {
        turns += 1;
        match sealing.turn(state, 0).expect("a turn") {
          super::SealTurn::More(more) => sealing = *more,
          super::SealTurn::Sealed(sealed) => break *sealed,
        }
      };
      (sealed, built, turns)
    });
    let changes = vec![BranchChange::Update {
      green: root,
      work: built,
    }];
    let moves = [(Target::Green(root), Some(commit))];
    appended_awaited(repository, changes, (&mut sealed, &moves))
      .await
      .expect("appended");
    on_state(|state| {
      sealed.abandon(state);
      let key = green_key(root);
      let head = state
        .vcs_stores
        .git_ref(repository)
        .and_then(|(content, git)| {
          let newest = git.repository.versions(key).checked_sub(1)?;
          git.repository.head(content, key, newest)
        });
      (turns > objects.len(), head == Some(commit))
    })
  });
  assert_eq!(seen, (true, true));
}

/// A-722 part 4c (a move admitted a turn at a time before its append, `SealedPush::admission_turn`). Do: seal a push of
/// one commit of [`MANY_FILES`] files; admit its green's move to the commit a turn at a time, each turn held to no time
/// at all, counting the turns; append it. Expect: more turns than the push holds objects; the append took the move
/// admitted before it (none left kept) and landed it, the green's head the commit.
#[test]
fn t_a722_p4_a_move_admitted_over_many_turns_is_the_one_its_append_lands() {
  let seen = crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("many-admitted")).await;
    let files: Vec<(Vec<u8>, Vec<u8>)> = (0..MANY_FILES)
      .map(|n| {
        (
          format!("f{n}").into_bytes(),
          format!("file {n}\n").into_bytes(),
        )
      })
      .collect();
    let (objects, commit) = commit_of(&files, &[], FIRST_DATE);
    let tree = tree_of(&objects);
    let key = green_key(root);
    let (mut sealed, built, turns) = on_state(|state| {
      let push = begun(state, repository, &objects);
      let version = state.greens.get(&root).expect("the green's engine").head();
      let built = work_of(state, (&push, root), (version, None), (commit, tree));
      let mut sealed = push.seal(state).expect("sealed");
      let (mut admitting, mut turns) = (None, 0usize);
      let waits = slates_git::away::Waits::default();
      loop {
        turns += 1;
        if sealed.admission_turn(state, (key, commit), (&mut admitting, 0), &waits) {
          break;
        }
      }
      (sealed, built, turns)
    });
    let kept = sealed.prepared_len();
    let changes = vec![BranchChange::Update {
      green: root,
      work: built,
    }];
    let moves = [(Target::Green(root), Some(commit))];
    appended_awaited(repository, changes, (&mut sealed, &moves))
      .await
      .expect("appended");
    let left = sealed.prepared_len();
    on_state(|state| {
      sealed.abandon(state);
      let head = state
        .vcs_stores
        .git_ref(repository)
        .and_then(|(content, git)| {
          let newest = git.repository.versions(key).checked_sub(1)?;
          git.repository.head(content, key, newest)
        });
      (turns, kept, left, head == Some(commit))
    })
  });
  // A create is admitted with no walk (A-614 amended), in one turn; its sets are its first reader's to derive.
  assert_eq!(seen, (1, 1, 0, true));
}

/// A-752 part 3 (main's order of 2026-11-20: a push changing every file of a 1,500-file head stepped its map in its
/// answer's step, 52 ms debug). Do: push a commit of [`MANY_FILES`] files and build its map; push a second changing every
/// file but one and removing one; step the map's change build a slice at a time, each slice given no budget (one path),
/// counting the slices; then build the head's map whole. Expect: the change build begun once, its first path put in the
/// push's own step and each other in a slice of its own (62 of the change's 63 paths: 62 changed, one removed), the map
/// at the first version until they ran; its map and trees derived (not built whole), and equal, roots and all, to the
/// ones built from the whole head.
#[test]
fn t_a752_p3_a_pushs_map_step_runs_a_path_a_slice_and_equals_the_whole_build() {
  let seen = crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("change-build")).await;
    let files = |word: &str, count: usize| -> Vec<(Vec<u8>, Vec<u8>)> {
      (0..count)
        .map(|n| {
          let bytes = if n == 0 {
            "kept\n".to_owned()
          } else {
            format!("{word} {n}\n")
          };
          (format!("f{n:03}").into_bytes(), bytes.into_bytes())
        })
        .collect()
    };
    let (objects, first) = commit_of(&files("first", MANY_FILES), &[], FIRST_DATE);
    let first_tree = tree_of(&objects);
    push_through_awaited((repository, root), &objects, (None, first, first_tree)).await;
    let (objects, second) = commit_of(&files("second", MANY_FILES - 1), &[first], FIRST_DATE + 1);
    let (begun_before, derived_before) = on_state(|state| {
      crate::vcs_store::paths::whole_build::settle(state);
      let begun_before = state
        .refusals
        .get(super::paths::whole_build::CHANGE_BEGUN)
        .copied();
      let derived_before = state
        .refusals
        .get(super::paths::DERIVED)
        .copied()
        .unwrap_or(0);
      (begun_before, derived_before)
    });
    push_unsettled_awaited(
      (repository, root),
      &objects,
      (Some(first_tree), second, tree_of(&objects)),
    )
    .await;
    on_state(|state| {
      let version = state.greens.get(&root).expect("the green's engine").head();
      let key = green_key(root);
      let head_version = |state: &ShardState| {
        state
          .vcs_stores
          .git_ref(repository)
          .and_then(|(_, git)| git.heads.get(&key).map(|head| head.version))
      };
      let pending = head_version(state) == Some(version - 1);
      let mut slices = 0usize;
      while super::paths::whole_build::building(state, root) {
        super::paths::whole_build::step_once(state);
        slices = slices.saturating_add(1);
      }
      let derived = state
        .refusals
        .get(super::paths::DERIVED)
        .copied()
        .unwrap_or(0)
        - derived_before;
      let begun = state
        .refusals
        .get(super::paths::whole_build::CHANGE_BEGUN)
        .copied()
        .unwrap_or(0)
        - begun_before.unwrap_or(0);
      let stepped = state
        .vcs_stores
        .git_ref(repository)
        .and_then(|(_, git)| git.heads.get(&key).copied())
        .expect("the change build's map");
      super::paths::remake_green(state, root);
      let whole = state
        .vcs_stores
        .git_ref(repository)
        .and_then(|(_, git)| git.heads.get(&key).copied())
        .expect("the whole build's map");
      (
        pending,
        begun,
        slices >= MANY_FILES - 2,
        derived,
        (stepped.version, stepped.root, stepped.trees) == (whole.version, whole.root, whole.trees),
      )
    })
  });
  assert_eq!(seen, (true, 1, true, 1, true));
}

/// The objects repository `id`'s store's walks have visited so far, read while a rebuild lends the store to nothing.
fn walked(state: &ShardState, id: RepositoryId) -> u64 {
  match state.vcs_stores.entries.get(&id) {
    Some(super::RepositoryStore::Git(git)) => git.repository.counters().walked,
    _ => 0,
  }
}

/// A-722 part 4g (main's report of 2026-11-20: after a restart, a daemon recovering a repository pushed git/git's v2.0.0
/// spun past the watchdog's window and was killed again, a crash loop); A-614 amended (main's ruling (A) of 2026-11-21,
/// its condition 3: a replay walks nothing, so a restart's cost stays flat in history). Do: push one commit of
/// [`MANY_FILES`] files; make the store again from the log, each turn held to no time at all, reading after each turn
/// how many objects the store's walks visited. Expect: the record replayed, and no object walked at all, by any turn:
/// the create is admitted with no walk, its sets its first reader's to derive. Red before A-614's amendment: the move's
/// admission walked every object the push brought, an object a turn (and before part 4g, the whole walk in one turn).
#[test]
fn t_a722_p4g_a_replayed_records_move_is_admitted_an_object_a_turn() {
  let (most, total, objects) = crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("admitted-in-turns")).await;
    let files: Vec<(Vec<u8>, Vec<u8>)> = (0..MANY_FILES)
      .map(|n| {
        (
          format!("f{n}").into_bytes(),
          format!("file {n}\n").into_bytes(),
        )
      })
      .collect();
    let (objects, commit) = commit_of(&files, &[], FIRST_DATE);
    let tree = tree_of(&objects);
    push_through_awaited((repository, root), &objects, (None, commit, tree)).await;
    on_state(|state| {
      super::rebuild(state, repository);
      let (mut most, mut before, begun) =
        (0u64, walked(state, repository), walked(state, repository));
      while super::rebuild_turn_once_within(state, repository, 0) {
        let now = walked(state, repository);
        most = most.max(now.saturating_sub(before));
        before = now;
      }
      (most, before.saturating_sub(begun), objects.len())
    })
  });
  assert!(objects > 0);
  assert_eq!((total, most), (0, 0), "a replay walks nothing");
}

/// main's ruling (b) on the identity rule's compatibility shim (banned item 7): a git record that names an object past
/// one window by this node's root of it, as records did before the rule, is refused, never read as the object. Do:
/// push a create of `main` whose one file is 512 KiB (its record version 5, naming its objects by its names' content);
/// take its record and name the file in that content by its root in place of its BLAKE3, the content put again; replay
/// the record so altered into the repository's store made again empty. Expect: the record as written
/// replays; the altered one refused, typed (`ReplayRefused::Diverged`: the objects the replay admits are named by
/// their BLAKE3, which the record does not name), never accepted.
#[test]
fn t_identity_rule_a_record_naming_an_object_by_its_old_root_is_refused_typed() {
  // Shape: a file past one window of the content store (its `assert_ne!` below holds it so), and within the room a
  // wiring test's work is built in ([`ROOM`]).
  const LARGE: usize = 1 << 19;
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, green) = crate::test_store::created(&owner(), git("old-form")).await;
    let blob: Vec<u8> = (0..LARGE)
      .map(|at| u8::try_from(at % 251).unwrap_or(u8::MAX))
      .collect();
    let (objects, head) = commit_of(&[(b"large".to_vec(), blob.clone())], &[], FIRST_DATE);
    push_through_awaited(
      (repository, green),
      &objects,
      (None, head, tree_of(&objects)),
    )
    .await;
    let identity = ContentId::of(&blob);
    on_state(|state| {
      // The root a record before the rule named the file by: the one this store would cut its bytes into (the file is
      // held where it lies in its push's pack now, A-722's record v4, so the store keeps no root of it).
      let window = state
        .vcs_stores
        .content()
        .map(ContentStore::window)
        .unwrap();
      let mut scratch = ContentStore::new(u64::try_from(4 * LARGE).unwrap(), window).unwrap();
      let held = scratch.put_object(&blob).unwrap();
      let root = scratch.root_of(&held);
      assert_ne!(root, identity, "the file is past one window");
      // A record names its objects by its names' content (version 5): the file's name in it rewritten to its old root,
      // the content put again, and the record written again naming that content.
      let names_of = |state: &mut ShardState, record: &[u8]| {
        let (named, count) = Record::decode(record, FORMAT).ok()?.named?;
        // Read with the shard's chunk store lent, where the names' windows are kept.
        let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
        super::record_names::names_from_content(lent.stores.content()?, &named, count).ok()
      };
      let written = records(state, repository)
        .into_iter()
        .find(|record| {
          names_of(state, record).is_some_and(|names| names.iter().any(|name| name.1 == identity))
        })
        .expect("a record naming the file");
      let read = Record::decode(&written, FORMAT).expect("a record");
      let mut names = names_of(state, &written).expect("its names");
      for name in &mut names {
        if name.1 == identity {
          name.1 = root;
        }
      }
      let renamed = {
        // The room the names' content needs, lent as a push's homing lends it (`vcs_store::put_names`).
        super::lend(
          &mut state.store,
          &mut state.vcs_stores,
          u64::try_from(written.len()).unwrap(),
        );
        let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
        let content = lent.stores.content.as_mut().expect("the content store");
        super::record_names::names_to_content(content, &names).expect("names put")
      };
      super::settle(state);
      let altered = RecordWriter::finish_packed(
        (read.deepest, &read.moves, &read.bases),
        Some(renamed),
        read.packed,
        read.sequence,
      )
      .expect("written");
      let record = state
        .db
        .partition()
        .repositories()
        .repository(repository)
        .cloned()
        .unwrap();
      let mut replayed = |bytes: &[u8]| {
        state.vcs_stores.entries.remove(&repository);
        super::make(state, &record);
        // The room a replay is lent, as `replay_record` lends it: the record's bytes.
        super::lend(
          &mut state.store,
          &mut state.vcs_stores,
          u64::try_from(bytes.len()).unwrap(),
        );
        let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
        super::replay_into(lent.stores, repository, bytes, None).map(|_| ())
      };
      assert_eq!(replayed(&written), Ok(()), "the record as written replays");
      assert_eq!(replayed(&altered), Err(super::ReplayRefused::Diverged));
    });
  });
}

/// Goal 93 item 2b (main 01a20182's orders of 2026-11-23: the let-go a push's end owed ran as one walk over its whole
/// pack inside `ReceivePack`'s drop, git/git's ~600 MB at once, a bounded-work breach; the shard's step quantum alone
/// ends a slice; each slice judged by the shard's own measures, never a test's wall time, so load cannot fail it). Do: on
/// an audit shard, put a landed pack of 131 windows in a git repository's content store and owe its let-go, then go idle
/// (`git_encode::give_back_idle`, as a push's end and an idle repository run it); then turn the shard's let-go queue a
/// slice at a time (`let_go_turn`) to its end, each slice's own record kept (`SliceTrace`: the quantum it read, each
/// window's span by its clock, its own past-the-quantum judgement). Expect: going idle lets nothing go itself, only
/// queues it; the let-go takes a slice to list the pack's windows and then more, every slice counted (`LET_GO_SLICES`)
/// and recorded; within a slice, each window after the first was taken only where the slice's elapsed and its longest
/// window so far still fit its quantum; the slices judged past the quantum each counted (`LET_GO_PAST_QUANTUM`); and at
/// its end the whole pack let go. Red before: the pack's every window let go within the idle give-back's one step; and,
/// with a test's wall time judging the slices, a spinning machine failed it (123 of 128 slices past by the shard's
/// counter, 128 by the test's clock).
#[test]
fn t_goal93_a_large_landed_packs_let_go_is_sliced_within_the_step_quantum_never_one_walk() {
  assert_let_go_sliced(&let_go_of_a_pack_of(131));
}

/// Main 01a20182's flake of 2026-11-24 13:36 (w-hg: 1 run in 3 at ffad3c6ae, "the listing and many slices: 3"). How many
/// slices 131 windows take is this machine's speed against its own quantum, so a bare count was a constant the machine
/// decided. Do: let go a landed pack of 3 windows, as the 131-window test does. Expect: the same rules held, with no
/// count of slices assumed: nothing let go in the step that owed it, the listing a slice of its own and at least one
/// more, every slice but the last ended only because its next window would not fit its quantum, and the whole pack let
/// go. Red with the old assertion (`counted >= 4`): 2 slices.
#[test]
fn t_goal93_a_small_landed_packs_let_go_holds_the_same_rules_whatever_its_slices() {
  assert_let_go_sliced(&let_go_of_a_pack_of(3));
}

/// Main 01a20182's flake of 2026-11-28 10:49 (its whole server suite at load 75 to 110, and w-git's focused run at 30
/// to 53: "a slice ended before its quantum with windows left", five windows of about 10 µs ending at about 68 µs
/// against a 500 µs quantum). The slicer ends a slice at its quantum or once it has freed its byte budget (half the
/// quantum at the measured memcpy rate, main's 57k of 2026-11-27 19:00); the tests judged the quantum alone, and a
/// loaded machine measures a slower rate, so the budget ended its slices first: the tests' premise, not the slicer. Do:
/// let go a landed pack of [`BUDGET_PACK_WINDOWS`] windows as the 131-window test does, each slice's budget brought
/// down to at most one window's bytes (`let_go_of_a_pack_within`). Expect: the let-go's rules held, each slice judged
/// by both its ends; and the slices before the last each ended with its budget spent. Red with the quantum-alone
/// assertion: "a slice ended before its quantum with windows left".
#[test]
fn t_goal93_a_let_go_slice_ends_at_its_byte_budget_as_at_its_quantum() {
  let seen = let_go_of_a_pack_within(BUDGET_PACK_WINDOWS, true);
  assert_let_go_sliced(&seen);
  let trace = &seen.1;
  let spent = |slice: &&super::SliceTrace| {
    slice
      .freed
      .last()
      .is_some_and(|freed| *freed >= slice.budget)
  };
  let before_the_last = &trace[1..trace.len() - 1];
  assert!(
    !before_the_last.is_empty() && before_the_last.iter().all(|slice| spent(&slice)),
    "each slice before the last ended with its budget spent: {trace:?}"
  );
}

/// Shape: the windows of [`t_goal93_a_let_go_slice_ends_at_its_byte_budget_as_at_its_quantum`]'s pack: a window a
/// slice, several slices.
const BUDGET_PACK_WINDOWS: usize = 12;

/// The landed let-go's flip, t_c1's rule under a pin (main 01a20182's ruling of 2026-11-27 17:55: a pin delays a
/// replay's let-go again at the image's number, never renumbers it). Do: put a landed window in a git repository's
/// content store and let it go as a landed pack's is, at a number; bring it back, as a warm restart's replay reads it
/// back, and owe its let-go again at that number (`VcsStores::replay_aways`); pin it as an unlanded push of the same
/// bytes pins it (`ContentStore::pin_unlanded`) and run the repository's owed let-go; then unpin it and run it again.
/// Expect: pinned, the window held and its let-go counted waited, still owed; unpinned, let go at its first number,
/// counted let go again; none renumbered (`REPLAY_KEPT_AGAIN` 0).
#[test]
fn a_replays_owed_window_a_push_pins_waits_and_is_let_go_at_its_image_number() {
  let seen = crate::git_push::tests::on_stored_shard_with(["owed-pinned"], move |state, [id]| {
    let bytes = vec![3u8; 900];
    let window = super::within_budget(state, 900, |stores| {
      let content = stores.content_mut().unwrap();
      let window = content.put(&bytes).unwrap();
      assert!(content.mark_landed(&window));
      content.let_go_landed(&window, None).unwrap();
      window
    });
    let at = *state
      .vcs_stores
      .content()
      .unwrap()
      .aways_of(&window)
      .first()
      .expect("let go at a number");
    super::within_budget(state, 900, |stores| {
      let content = stores.content_mut().unwrap();
      content.bring_back(&window, &bytes).unwrap();
      content.pin_unlanded(&window).unwrap();
    });
    state
      .vcs_stores
      .replay_aways
      .entry(id)
      .or_default()
      .push(at);
    let count =
      |state: &crate::state::ShardState, name: &str| state.refusals.get(name).copied().unwrap_or(0);
    super::let_go_owed(state, id);
    let pinned = (
      state.vcs_stores.content().unwrap().is_away(&window),
      count(state, super::REPLAY_LET_GO_WAITED),
      state.vcs_stores.replay_aways.get(&id).cloned(),
    );
    super::within_budget(state, 0, |stores| {
      stores.content_mut().unwrap().unpin_unlanded(&window)
    });
    super::let_go_owed(state, id);
    let unpinned = (
      state.vcs_stores.content().unwrap().aways_of(&window),
      count(state, super::REPLAY_LET_GO_AGAIN),
      count(state, super::REPLAY_KEPT_AGAIN),
    );
    (at, pinned, unpinned)
  });
  let (at, pinned, unpinned) = seen;
  assert_eq!(
    pinned,
    (false, 1, Some(vec![at])),
    "held, waited, still owed at its number"
  );
  assert_eq!(
    unpinned,
    (vec![at], 1, 0),
    "let go at its image number, none renumbered"
  );
}

/// What [`let_go_of_a_pack_of`] saw: the bytes let go in the step that owed it; each slice's record; the slices counted
/// and those judged past the quantum; the bytes freed, the windows still pinned and the pack's length; whether the pack
/// is held whole after; and the pack's windows.
type LetGoSeen = (
  u64,
  Vec<super::SliceTrace>,
  (u64, u64),
  (u64, u64, u64),
  bool,
  usize,
);

/// On an audit shard, a landed pack of `windows` windows put in a git repository's content store and its let-go owed,
/// then the repository gone idle (`git_encode::give_back_idle`, as a push's end runs it) and the shard's let-go queue
/// turned a slice at a time (`let_go_turn`) to its end, each slice's own record kept (`SliceTrace`).
fn let_go_of_a_pack_of(windows: usize) -> LetGoSeen {
  let_go_of_a_pack_within(windows, false)
}

/// [`let_go_of_a_pack_of`], each slice's byte budget (`DaemonConfig::copy_slice_bytes`) brought down, where
/// `budget_below_a_window` asks, to at most one window's bytes and more than half of them, so a slice's budget is spent
/// by its first window whatever its quantum: the shard's measured memcpy rate taken from one byte a second and doubled
/// past a window's budget, then halved once, as a loaded machine measures a slower rate.
fn let_go_of_a_pack_within(windows: usize, budget_below_a_window: bool) -> LetGoSeen {
  use super::{
    LANDED_LET_GO_BYTES, LANDED_PINNED, LET_GO_PAST_QUANTUM, LET_GO_SLICES, LET_GO_TRACE,
  };
  crate::git_push::tests::on_stored_shard_with(["let-go-sliced"], move |state, [id]| {
    let window = state
      .vcs_stores
      .content()
      .map_or(1 << 18, ContentStore::window);
    if budget_below_a_window {
      let window_bytes = u64::try_from(window).unwrap();
      state.config.memcpy_bytes_per_second = 1;
      while state.config.copy_slice_bytes() <= window_bytes {
        state.config.memcpy_bytes_per_second *= 2;
      }
      state.config.memcpy_bytes_per_second /= 2;
    }
    let bytes: Vec<u8> = (0..windows * window)
      .map(|at| u8::try_from((at / 7) % 251).unwrap())
      .collect();
    let len = u64::try_from(bytes.len()).unwrap();
    let pack = super::within_budget(state, len, |stores| {
      stores.content_mut().unwrap().put_object(&bytes).unwrap()
    });
    state
      .vcs_stores
      .landed_owed
      .entry(id)
      .or_default()
      .push(pack);
    let count =
      |state: &crate::state::ShardState, name: &str| state.refusals.get(name).copied().unwrap_or(0);
    let freed = |state: &crate::state::ShardState| count(state, LANDED_LET_GO_BYTES);
    let before = (
      freed(state),
      count(state, LET_GO_SLICES),
      count(state, LET_GO_PAST_QUANTUM),
    );
    LET_GO_TRACE.with(|trace| trace.borrow_mut().clear());
    super::git_encode::give_back_idle(state, id);
    let in_the_step = freed(state) - before.0;
    while super::let_go_turn(state) {}
    let trace = LET_GO_TRACE.with(|trace| trace.borrow().clone());
    let whole_after = state
      .vcs_stores
      .content()
      .is_some_and(|content| content.holds_whole(&pack));
    (
      in_the_step,
      trace,
      (
        count(state, LET_GO_SLICES) - before.1,
        count(state, LET_GO_PAST_QUANTUM) - before.2,
      ),
      (freed(state) - before.0, count(state, LANDED_PINNED), len),
      whole_after,
      windows,
    )
  })
}

/// The let-go's rules (goal 93 item 2b; module docs of `vcs_store`'s let-go), judged by each slice's own record, never
/// a count of slices this machine's speed decides: nothing let go in the step that owed it; the listing a slice of its
/// own (no window) and at least one slice after it; every slice recorded and each judged past the quantum counted;
/// within a slice, each window after the first taken only where the slice's elapsed and its longest window so far still
/// fit its quantum and what it freed was still under its byte budget; every slice but the last ended only because its
/// next window would not have fit, or its budget was spent; the slices' windows the pack's, each once; and the whole
/// pack let go.
fn assert_let_go_sliced(seen: &LetGoSeen) {
  let (in_the_step, trace, (counted, past), (freed, pinned, len), whole_after, windows) = seen;
  let taken: usize = trace.iter().map(|slice| slice.windows.len()).sum();
  eprintln!(
    "let-go: {counted} slices, {past} past the quantum, {taken} windows, freed {freed} of {len} bytes"
  );
  assert_eq!(
    *in_the_step, 0,
    "nothing let go within the step that owes it"
  );
  assert_eq!(
    *counted,
    u64::try_from(trace.len()).unwrap(),
    "every slice recorded"
  );
  assert!(*counted >= 2, "the listing and a slice after it: {counted}");
  assert!(
    trace[0].windows.is_empty(),
    "the listing a slice of its own: {:?}",
    trace[0]
  );
  assert_eq!(taken, *windows, "every window let go once");
  assert_slices_fit_their_quantum(trace);
  assert_whole_pack_let_go(trace, (*past, (*freed, *pinned, *len), *whole_after));
}

/// [`assert_let_go_sliced`]'s slices after the listing: each lets a window go; each window after a slice's first was
/// taken only where the slice's elapsed and its longest window so far still fit its quantum; and every slice but the
/// last ended only because its next window would not have fit.
fn assert_slices_fit_their_quantum(trace: &[super::SliceTrace]) {
  let letting: Vec<_> = trace.iter().skip(1).collect();
  for (at, slice) in letting.iter().enumerate() {
    assert!(
      !slice.windows.is_empty(),
      "a slice after the listing lets a window go: {slice:?}"
    );
    let mut longest = 0;
    for (index, (begun, ended)) in slice.windows.iter().enumerate() {
      longest = longest.max(ended - begun);
      let fits = ended + longest <= slice.quantum_ns && slice.freed[index] < slice.budget;
      let last_of_slice = index + 1 == slice.windows.len();
      if !last_of_slice {
        assert!(
          fits,
          "a window taken past the quantum or the bytes by the slice's own measure: {slice:?}"
        );
      } else if at + 1 < letting.len() {
        assert!(
          !fits,
          "a slice ended before its quantum and its bytes with windows left: {slice:?}"
        );
      }
    }
  }
}

/// [`assert_let_go_sliced`]'s end: each slice judged past the quantum counted (`past`), and the whole pack let go, none
/// of it pinned and none held whole.
fn assert_whole_pack_let_go(
  trace: &[super::SliceTrace],
  (past, (freed, pinned, len), whole_after): (u64, (u64, u64, u64), bool),
) {
  let judged_past = trace.iter().filter(|slice| slice.past).count();
  assert_eq!(
    past,
    u64::try_from(judged_past).unwrap(),
    "each slice judged past the quantum counted"
  );
  assert_eq!((freed, pinned), (len, 0), "the whole pack let go");
  assert!(!whole_after, "the pack held whole no more");
}

/// Regression: `lend` gives `ContentStore` `store.admittable()`, which includes extents claimable
/// from the shared pool beyond the shard's current mapped arena capacity. When a step charges
/// retention (e.g., `Recent::true_up` or index metadata) past the current mapped capacity while
/// still inside `admittable()`, `settle` must grow the arena from the pool instead of failing
/// `charge_retention` and counting `CHARGE_SHORT`.
#[test]
fn t_wave6c3_settle_grows_from_pool_when_lend_promised_pool_room() {
  use super::CHARGE_SHORT;
  let (charged, short, used) = crate::git_push::tests::on_stored_shard_with(
    ["settle-grows-pool"],
    |state, [_id]| {
      let current_cap = state.store.budget.capacity();
      let pool_room = state.store.admittable();
      assert!(
        pool_room > current_cap,
        "audit shard pool must offer room beyond initial arena capacity ({pool_room} <= {current_cap})"
      );
      let charge_bytes = current_cap.saturating_add(1 << 20).min(pool_room);
      super::within_budget(state, 0, |stores| {
        stores
          .content_mut()
          .expect("content store")
          .charge(charge_bytes)
          .expect("within lent pool room");
      });
      let charged = state.vcs_stores.charged;
      let used = state.vcs_stores.content().map_or(0, ContentStore::used);
      let short = state.refusals.get(CHARGE_SHORT).copied().unwrap_or(0);
      // Clean up the charge before shard teardown.
      super::within_budget(state, 0, |stores| {
        let _ = stores
          .content_mut()
          .expect("content store")
          .discharge(charge_bytes);
      });
      (charged, short, used)
    },
  );
  assert_eq!(
    short, 0,
    "settle must not record CHARGE_SHORT when pool has room"
  );
  assert_eq!(
    charged, used,
    "shard charge must match content store used bytes"
  );
}

/// The guard on room asked inside a lend (main 01a20182's ruling of 2026-11-23 21:30; w-tsan found six steps asking for
/// room inside `lent_state`, where the pool is out of reach, each refused `OverBudget` only once the arena's slack ran
/// out). Do: on a store-backed shard holding a repository's content store, grow the arena by a window's room outside
/// any lend, so it holds slack; put a window within room asked inside `lent_state`, then within room asked outside one.
/// Expect: inside, the slack able to take the put, yet the put refused `ContentRefused::OutOfReach` with its need,
/// nothing kept, and the ask counted once (`vcs_store.room_out_of_reach`); outside, the put taken and nothing more
/// counted. Red without the guard: the put inside taken from the slack, the misuse unseen (2026-11-23).
#[test]
fn room_asked_inside_a_lend_is_refused_out_of_reach_at_its_first_put() {
  let bytes = b"a window put within the room asked for it".to_vec();
  let need = u64::try_from(bytes.len()).unwrap();
  let (slack_inside, inside, held_after, outside, counted) =
    crate::git_push::tests::on_stored_shard_with(["room-out-of-reach"], move |state, [_]| {
      let window = u64::try_from(state.store.content.chunk_bytes()).unwrap();
      super::within_budget(state, window, |_| ());
      let put =
        |stores: &mut super::VcsStores| stores.content_mut().map(|content| content.put(&bytes));
      let (slack_inside, inside) = super::lent_state(state, |state| {
        (
          state.store.admittable(),
          super::within_budget(state, need, put),
        )
      });
      let held_after = state
        .vcs_stores
        .content()
        .is_some_and(|content| content.contains(&ContentId::of(&bytes)));
      let outside = super::within_budget(state, need, put);
      let counted = state
        .refusals
        .get(super::ROOM_OUT_OF_REACH)
        .copied()
        .unwrap_or(0);
      (slack_inside, inside, held_after, outside, counted)
    });
  assert!(
    slack_inside >= need,
    "the slack inside the lend could take the put ({slack_inside} bytes), so the kind alone refuses"
  );
  assert_eq!(
    inside,
    Some(Err(ContentRefused::OutOfReach { need })),
    "room asked inside a lend refused by its own kind at the first put"
  );
  assert!(!held_after, "nothing kept by the refused put");
  assert!(
    matches!(outside, Some(Ok(_))),
    "the same put within room asked outside the lend taken: {outside:?}"
  );
  assert_eq!(counted, 1, "the ask inside the lend counted once");
}

/// Bytes no deflate shortens (a xorshift's stream), `len` of them: a file whose pack is as long as it.
pub(crate) fn incompressible(len: usize) -> Vec<u8> {
  let mut word = 0x9e37_79b9_7f4a_7c15u64;
  (0..len)
    .map(|_| {
      word ^= word << 13;
      word ^= word >> 7;
      word ^= word << 17;
      word.to_le_bytes()[0]
    })
    .collect()
}

/// Shape: how many times a replay's pack bound (`vcs_store::replay_pack_bound`) the C2 test's pack is: past it by more
/// than its pieces' rounding.
const STREAMED_PACKS: usize = 4;

/// Repository `id`'s one record's pack, its identity and length, and its bytes as the content store holds them, then
/// every window of it let go (marked landed, as goal 93's landed let-go leaves a landed pack): the content store holds
/// it whole no more.
fn pack_let_go(state: &mut ShardState, id: RepositoryId) -> ((ContentId, u64), Vec<u8>) {
  let record = records(state, id).pop().expect("a record");
  let packed = Record::decode(&record, FORMAT)
    .expect("a record")
    .packed
    .expect("a pack named");
  let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
  let content = lent.stores.content_mut().expect("the content store");
  let root = content.root_of(&packed.0);
  let bytes = content
    .object_bytes(&root, packed.1)
    .expect("the pack held whole");
  for window in bytes.chunks(content.window()).map(ContentId::of) {
    if !content.is_away(&window) && content.mark_landed(&window) {
      let _ = content.let_go(&window);
    }
  }
  assert!(!content.holds_whole(&packed.0), "the pack let go");
  (packed, bytes)
}

/// Awaits `ended` of the shard's state, a yield between looks, within the stored runner's patience.
async fn awaited(ended: impl Fn(&ShardState) -> bool) {
  let deadline = slates_rt::futures::now_ns().saturating_add(
    u64::try_from(crate::test_store::HISTORY_PATIENCE.as_nanos()).unwrap_or(u64::MAX),
  );
  while !on_state(|state| ended(state)) {
    assert!(slates_rt::futures::now_ns() < deadline, "never ended");
    slates_rt::futures::yield_now().await;
  }
}

/// The pack `packed` read back from the node's store (`StorePacks`, one fill of its whole length), its windows the
/// content store holds let go brought back from those bytes, and the pack the content store names then read whole.
async fn pack_read_back(packed: (ContentId, u64)) -> Option<Vec<u8>> {
  let disk = on_state(|state| state.vcs_disk.clone())?;
  let len = usize::try_from(packed.1).ok()?;
  let mut pieces = super::store_packs::StorePacks::new(disk, len.saturating_add(1 << 16));
  pieces.fill(&packed.0, packed.1, 0, packed.1).await.ok()?;
  let mut bytes = Vec::new();
  while bytes.len() < len {
    let at = u64::try_from(bytes.len()).ok()?;
    let piece = slates_git::store::packed::PackSource::piece(&pieces, &packed.0, packed.1, at)?;
    bytes.extend_from_slice(&piece);
  }
  on_state(|state| {
    let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let content = lent.stores.content_mut()?;
    content.bring_back_object(&packed.0, &bytes).ok()?;
    let root = content.root_of(&packed.0);
    content.object_bytes(&root, packed.1)
  })
}

/// Main's order of 2026-11-26 (C2: a replay reads its record's pack from the node's store a piece at a time,
/// cancellation safe and idempotent). Do: push a create whose one file is incompressible and [`STREAMED_PACKS`] times a
/// replay's pack bound; let go every window of its pack; rebuild the repository, held between two of its pack's pieces
/// after its first fill (`vcs_store::REPLAY_FILLS_BEFORE_HOLD`), and there rebuild it again, the first cancelled; let
/// the second run to its end. Expect: neither the held nor the cancelled replay names the pack whole; the second ends,
/// no replay refused, the store made again the live one (its rows, refs and learned depth), and the pack it names read
/// back byte for byte.
#[test]
fn t_c2_a_rebuild_cancelled_between_two_pieces_names_no_pack_and_the_next_reads_it_whole() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("streamed")).await;
    let bound =
      on_state(|state| super::replay_pack_bound(&state.config, state.config.step_quantum_ns()));
    let files = [(b"f".to_vec(), incompressible(bound * STREAMED_PACKS))];
    let (objects, head) = commit_of(&files, &[], FIRST_DATE);
    push_through_awaited(
      (repository, root),
      &objects,
      (None, head, tree_of(&objects)),
    )
    .await;
    let key = green_key(root);
    // The store's rows, refs and learned depth: what its records make again. Its contents' residency is not (the pack
    // let go here, put again by the replay that reads it, as a whole read put it).
    let made_of = |state: &ShardState| {
      state
        .vcs_stores
        .git_ref(repository)
        .map(|(content, store)| facts(content, store, &[key]))
        .map(|facts| (facts.rows, facts.refs, facts.depth))
    };
    let (live, (packed, bytes)) =
      on_state(|state| (made_of(state), pack_let_go(state, repository)));
    let held = &super::REPLAY_FILLS_BEFORE_HOLD;
    held.with(|left| left.set(Some(1)));
    on_state(|state| super::rebuild(state, repository));
    awaited(|state| {
      held.with(|left| left.get() == Some(0))
        && state.vcs_stores.replay_packs.contains_key(&repository)
    })
    .await;
    let whole = |state: &ShardState| {
      state
        .vcs_stores
        .content()
        .is_some_and(|content| content.holds_whole(&packed.0))
    };
    let cancelled = on_state(|state| {
      let held_whole = whole(state);
      super::rebuild(state, repository);
      held.with(|left| left.set(None));
      (held_whole, whole(state))
    });
    assert_eq!(
      cancelled,
      (false, false),
      "a pack named whole held or cancelled"
    );
    awaited(|state| {
      !state.vcs_stores.rebuilding(repository) && state.vcs_stores.unrecovered(repository).is_none()
    })
    .await;
    assert_eq!(
      on_state(|state| made_of(state)),
      live,
      "the store made again the live one"
    );
    let (refused, held_most) = on_state(|state| {
      let count = |name: &str| state.refusals.get(name).copied();
      (
        count(super::REPLAY_REFUSED),
        count(super::REPLAY_PACK_HELD_MOST),
      )
    });
    assert_eq!(refused, None, "no replay refused");
    assert!(
      held_most.is_some_and(|most| most > 0 && most <= u64::try_from(bound).unwrap()),
      "the rebuild read its pack within its bound {bound} B: {held_most:?}"
    );
    assert_eq!(
      pack_read_back(packed).await,
      Some(bytes),
      "the pack read back whole"
    );
  });
}

/// The made-again flake (main's 100-a-side A/B of 2026-11-26: 5 and 4 in 100 under load, before and after C3 (b); its
/// diagnostic run: the made-again store holding two index tables the live one did not, and lacking one it held; docs/bugs/
/// 2026-11-26-a-made-again-compare-read-the-index-mid-upkeep.md). Do: push three commits, the repository's index three
/// runs; merge the live index whole first, as a fetch's first lookups merge it by a task of its own
/// (`index_upkeep::looked_up`), the shape the flake met when that task had ended; then make the store again from the log
/// and compare (`assert_made_again_whole`). Expect: the store made again the live one, its index tables too, and both
/// merges counted (`vcs_store.index_upkeep.merged`). Red before the compare merged each side's index whole: the made-again
/// store's merge, begun by its rebuild's end (`index_upkeep::built`), was a task the compare's one step never ran, its
/// runs' tables beside the live store's one merged run.
#[test]
fn t_a664_a_store_made_again_compares_its_index_tables_merged_whole_on_both_sides() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repository, root) = crate::test_store::created(&owner(), git("merged")).await;
    let mut parent: Option<(ObjectId, ObjectId)> = None;
    for push in 0..3u64 {
      let files = [(b"README".to_vec(), format!("push {push}\n").into_bytes())];
      let parents: Vec<ObjectId> = parent.iter().map(|(commit, _)| *commit).collect();
      let (objects, commit) = commit_of(&files, &parents, FIRST_DATE.saturating_add(push));
      let tree = tree_of(&objects);
      push_through_awaited(
        (repository, root),
        &objects,
        (parent.map(|(_, tree)| tree), commit, tree),
      )
      .await;
      parent = Some((commit, tree));
    }
    let merged = |state: &ShardState| {
      state
        .refusals
        .get(super::index_upkeep::MERGED)
        .copied()
        .unwrap_or(0)
    };
    let before = on_state(|state| {
      let before = merged(state);
      super::index_upkeep::merged_whole(state, repository);
      assert_eq!(merged(state), before + 1, "the live index merged whole");
      before
    });
    // Made again by its rebuild's own task, which fills a let-go pack from the node's store (the landed let-go's flip).
    assert_made_again_whole_awaited(repository, &[green_key(root)]).await;
    on_state(|state| {
      assert_eq!(
        merged(state),
        before + 2,
        "the made-again index merged whole too"
      );
    });
  });
}

/// A-936's replay half: a rebuild's progress is the records it replayed and the names it fetched, rising as either does,
/// and none once it ends. Do: a rebuild of a repository at its second record, two names fetched; then a third record;
/// then ended. Expect 4, 5, none.
#[test]
fn a_rebuilds_steps_are_its_records_replayed_and_names_fetched() {
  let id = RepositoryId { bytes: [7; 16] };
  let mut stores = super::VcsStores::default();
  stores.rebuild_turns.insert(id, (1, 2));
  stores.rebuild_fetched.insert(id, 2);
  assert_eq!(stores.rebuild_steps(id), Some(4));
  stores.rebuild_turns.insert(id, (1, 3));
  assert_eq!(stores.rebuild_steps(id), Some(5));
  stores.rebuild_turns.remove(&id);
  assert_eq!(stores.rebuild_steps(id), None);
}

/// Establishes the content store and claims the initial arena extent by putting one granule object.
fn put_initial_granule(state: &mut ShardState) -> ContentId {
  let window = state.store.content.chunk_bytes();
  state.vcs_stores.content_made(window).unwrap();
  let granule = state.store.content.arena().granule();
  let need = u64::try_from(granule).unwrap();
  super::within_budget(state, need, |stores| {
    let mut text = b"granule 0 filling the arena\n".to_vec();
    text.resize(granule, b'f');
    stores.content_mut().unwrap().put_object(&text).unwrap()
  })
}

/// Fills every remaining free granule in `state`'s already-mapped arena via `within_budget(0, ...)`
/// (`put_object`, zero non-arena `charged_bytes`).
fn fill_remaining_granules(state: &mut ShardState) -> Vec<ContentId> {
  let granule = state.store.content.arena().granule();
  let room = state.store.content.arena().free_bytes() / granule;
  super::within_budget(state, 0, |stores| {
    let content = stores.content_mut().unwrap();
    (1..=room)
      .map(|at| {
        let mut text = format!("granule {at} filling the arena\n").into_bytes();
        text.resize(granule, b'f');
        content.put_object(&text).unwrap()
      })
      .collect()
  })
}

/// Fills `state`'s mapped admittable budget room (`budget.admittable()`) with one-granule objects
/// without crossing into operation headroom, so `settle_in` charges whole with zero pool growth.
fn fill_admittable_granules(state: &mut ShardState) -> Vec<ContentId> {
  let mut put = vec![put_initial_granule(state)];
  let granule = state.store.content.arena().granule();
  let room = usize::try_from(state.store.budget.admittable()).unwrap_or(0) / granule;
  put.extend(super::within_budget(state, 0, |stores| {
    let content = stores.content_mut().unwrap();
    (1..=room)
      .map(|at| {
        let mut text = format!("granule {at} filling budget room\n").into_bytes();
        text.resize(granule, b'f');
        content.put_object(&text).unwrap()
      })
      .collect::<Vec<_>>()
  }));
  put
}

/// Marks every object in `ids` landed and lets it go without running `borrow_closed`, so their
/// freed blocks remain deferred and uncharged until the next admission boundary runs `charge_held`.
fn let_go_granules(state: &mut ShardState, ids: &[ContentId]) {
  super::within_budget(state, 0, |stores| {
    let content = stores.content_mut().unwrap();
    for id in ids {
      assert!(content.mark_landed(id));
      content.let_go_landed(id, None).unwrap();
    }
  });
}

/// §4.2 atomic admission on the `within_known_room` / `observed_in_room` path (upload.rs):
/// `admittable_room` must charge held image frees (`content_holder::charge_held`) before reading
/// `store.admittable()`, so a put past held frees under full pressure debt is refused `OverBudget`
/// with zero arena growth and zero `CHARGE_SHORT`, matching `within_budget`.
#[test]
fn t_m3c_within_known_room_charges_held_frees_before_lending() {
  let ((held_before, raw_before), (room, granule), (answer, grown, charge_short, held_short)) =
    crate::daemon::audit_on_shard(|state| {
      let ids = fill_admittable_granules(state);
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      crate::verbs::publish_shard(state).unwrap();
      let_go_granules(state, &ids);
      let held_before = crate::content_holder::held_now(state);
      let claimable = u64::try_from(state.store.content.arena().claimable()).unwrap();
      let _ = state.store.budget.mark_room();
      state.store.budget.set_pressure(0, claimable);
      let raw_before = state.store.admittable();
      let before_cap = state.store.content.arena().capacity();
      let granule = state.store.content.arena().granule();
      let room = super::admittable_room(state);
      let id = RepositoryId { bytes: [1; 16] };
      let now = slates_rt::futures::now_ns();
      let answer = super::observed_in_room(state, id, (room, now), |state| {
        super::within_known_room(state, room, |stores| {
          let mut text = b"granule past held frees via within_known_room\n".to_vec();
          text.resize(granule, b'p');
          stores.content_mut().unwrap().put_object(&text)
        })
      });
      let grown = state.store.content.arena().capacity() - before_cap;
      let charge_short = state
        .refusals
        .get(super::CHARGE_SHORT)
        .copied()
        .unwrap_or(0);
      let held_short = state
        .refusals
        .get(crate::content_holder::IMAGE_HELD_CHARGE_SHORT)
        .copied()
        .unwrap_or(0);
      (
        (held_before, raw_before),
        (room.bytes(), u64::try_from(granule).unwrap()),
        (answer, grown, charge_short, held_short),
      )
    });
  assert!(held_before > 0, "frees held for the committed image");
  assert!(
    raw_before > 0,
    "non-vacuity: bypassing charge_held would have exposed false admittable room ({raw_before})"
  );
  assert_eq!(
    room, 0,
    "admittable room must drop to zero once held frees and pressure debt are counted"
  );
  assert_eq!(
    answer,
    Err(ContentRefused::OverBudget {
      need: granule,
      room: 0,
    }),
    "put past held frees via within_known_room must refuse OverBudget"
  );
  assert_eq!(grown, 0, "arena must not grow past pressure debt");
  assert_eq!(charge_short, 0, "settle_in charged every byte whole");
  assert_eq!(held_short, 0, "charge_held reserved every held free");
}

/// §4.2 atomic admission in `settle_in`: pure `Form::Window` `put_object` puts filling existing
/// arena free blocks past mapped `budget.admittable()` (within lent `store.admittable()`) must
/// grow from the pool and charge retention whole with zero `CHARGE_SHORT`, both on the fill and on
/// a subsequent pool-grown put.
#[test]
fn t_m3e_settle_in_charges_pure_put_object_fill_past_ledger_room_whole() {
  let (
    (free_before, ledger_room_before),
    (grown_fill, short_fill, charged_fill, used_fill),
    (short_next, charged_next, used_next),
  ) = crate::daemon::audit_on_shard(|state| {
    let _first = put_initial_granule(state);
    let cap_before = state.store.content.arena().capacity();
    let free_before = u64::try_from(state.store.content.arena().free_bytes()).unwrap();
    let ledger_room_before = state.store.budget.admittable();
    let _ids = fill_remaining_granules(state);
    let grown_fill = state.store.content.arena().capacity() - cap_before;
    let short_fill = state
      .refusals
      .get(super::CHARGE_SHORT)
      .copied()
      .unwrap_or(0);
    let charged_fill = state.vcs_stores.charged;
    let used_fill = state.vcs_stores.content().map_or(0, ContentStore::used);
    let granule = state.store.content.arena().granule();
    let need = u64::try_from(granule).unwrap();
    let _next = super::within_budget(state, need, |stores| {
      let mut text = b"follow-up granule past full arena\n".to_vec();
      text.resize(granule, b'n');
      stores.content_mut().unwrap().put_object(&text).unwrap()
    });
    let short_next = state
      .refusals
      .get(super::CHARGE_SHORT)
      .copied()
      .unwrap_or(0);
    let charged_next = state.vcs_stores.charged;
    let used_next = state.vcs_stores.content().map_or(0, ContentStore::used);
    (
      (free_before, ledger_room_before),
      (grown_fill, short_fill, charged_fill, used_fill),
      (short_next, charged_next, used_next),
    )
  });
  assert!(
    free_before > ledger_room_before,
    "non-vacuity: filling the arena crosses mapped budget.admittable() ({free_before} <= {ledger_room_before})"
  );
  assert!(
    grown_fill > 0,
    "settle_in must grow from the pool to cover retention past headroom"
  );
  assert_eq!(
    (short_fill, charged_fill),
    (0, used_fill),
    "pure put_object fill past ledger room must settle whole with zero CHARGE_SHORT"
  );
  assert_eq!(
    (short_next, charged_next),
    (0, used_next),
    "follow-up put must stay charged whole with zero CHARGE_SHORT"
  );
}

/// Puts enough heap-backed `Form::Derived` nodes (never calling `ContentStore::charge`) inside
/// `within_budget(0, ...)` to exceed mapped `budget.admittable()`, returning
/// `(added_bytes, ledger_room_before, grown, charge_short, charged, used, non_arena_charged)`.
fn put_derived_past_ledger_room(state: &mut ShardState) -> (u64, u64, usize, u64, u64, u64, u64) {
  let window = state.store.content.chunk_bytes();
  let ledger_room = state.store.budget.admittable();
  let cap_before = state.store.content.arena().capacity();
  let used_before = state.vcs_stores.content().map_or(0, ContentStore::used);
  let count = usize::try_from(ledger_room / u64::try_from(window).unwrap()).unwrap() + 2;
  // Format: `encode_derived(&[], payload)` prepends a 4-byte `u32` name count.
  let payload_len = window.saturating_sub(4);
  super::within_budget(state, 0, |stores| {
    let content = stores.content_mut().unwrap();
    for at in 0..count {
      let mut payload = format!("derived node {at}\n").into_bytes();
      payload.resize(payload_len, b'd');
      content.put_derived(&[], &payload).unwrap();
    }
  });
  let used_after = state.vcs_stores.content().map_or(0, ContentStore::used);
  let non_arena = state.vcs_stores.content().map_or(0, ContentStore::charged);
  (
    used_after.saturating_sub(used_before),
    ledger_room,
    state.store.content.arena().capacity() - cap_before,
    state
      .refusals
      .get(super::CHARGE_SHORT)
      .copied()
      .unwrap_or(0),
    state.vcs_stores.charged,
    used_after,
    non_arena,
  )
}

/// Puts enough heap-backed `Form::Table` entries (`put_tables(..., 0, 0)`, never calling
/// `ContentStore::charge`) inside `within_budget(0, ...)` to exceed mapped `budget.admittable()`.
fn put_tables_past_ledger_room(state: &mut ShardState) -> (u64, u64, usize, u64, u64, u64, u64) {
  let window = state.store.content.chunk_bytes();
  let ledger_room = state.store.budget.admittable();
  let cap_before = state.store.content.arena().capacity();
  let used_before = state.vcs_stores.content().map_or(0, ContentStore::used);
  let count = usize::try_from(ledger_room / u64::try_from(window).unwrap()).unwrap() + 2;
  super::within_budget(state, 0, |stores| {
    let content = stores.content_mut().unwrap();
    for at in 0..count {
      let mut table = format!("table entry {at}\n").into_bytes();
      table.resize(window, b't');
      content.put_tables(&[table.as_slice()], 0, 0).unwrap();
    }
  });
  let used_after = state.vcs_stores.content().map_or(0, ContentStore::used);
  let non_arena = state.vcs_stores.content().map_or(0, ContentStore::charged);
  (
    used_after.saturating_sub(used_before),
    ledger_room,
    state.store.content.arena().capacity() - cap_before,
    state
      .refusals
      .get(super::CHARGE_SHORT)
      .copied()
      .unwrap_or(0),
    state.vcs_stores.charged,
    used_after,
    non_arena,
  )
}

/// Asserts that a heap-backed content form (`Form::Derived` or `Form::Table`) exceeded mapped
/// `budget.admittable()` without touching `ContentStore::charged()`, grew from the pool, and
/// settled whole with zero `CHARGE_SHORT`.
fn assert_heap_form_settled(
  label: &str,
  (added, room, grown, short, charged, used, non_arena): (u64, u64, usize, u64, u64, u64, u64),
) {
  assert!(
    added > room,
    "non-vacuity ({label}): added {added} must exceed mapped budget room {room}"
  );
  assert_eq!(
    non_arena, 0,
    "non-vacuity ({label}): form must not touch ContentStore::charged()"
  );
  assert!(grown > 0, "{label} past ledger room must grow from pool");
  assert_eq!(
    (short, charged),
    (0, used),
    "{label} past ledger room must settle whole with zero CHARGE_SHORT"
  );
}

/// §4.2 atomic admission in `settle_in`: heap-backed `Form::Derived` (`put_derived`) and
/// `Form::Table` (`put_tables`) increment `content_bytes` without calling `ChunkWindows::seal` or
/// `ContentStore::charge`. When they exceed mapped `budget.admittable()` within lent pool room,
/// `settle_in` must grow from the pool and charge retention whole with zero `CHARGE_SHORT`.
#[test]
fn t_m3e_settle_in_charges_heap_backed_derived_and_tables_past_ledger_room() {
  let (derived, tables) = crate::daemon::audit_on_shard(|state| {
    let window = state.store.content.chunk_bytes();
    state.vcs_stores.content_made(window).unwrap();
    let derived = put_derived_past_ledger_room(state);
    let tables = put_tables_past_ledger_room(state);
    (derived, tables)
  });
  assert_heap_form_settled("Form::Derived", derived);
  assert_heap_form_settled("Form::Table", tables);
}

/// §4.2 atomic admission in `settle_in`: when a volume reservation consumes all mapped
/// `budget.admittable()` while the arena still has free blocks and the pool has room, a
/// `put_object` into those free blocks must grow from the pool at settle and charge retention
/// whole with zero `CHARGE_SHORT`.
#[test]
fn t_m3e_settle_in_charges_put_object_behind_volume_reservation() {
  let ((free_before, granule, room_after_reserve), (grown, short, charged, used)) =
    crate::daemon::audit_on_shard(|state| {
      let _first = put_initial_granule(state);
      let granule = state.store.content.arena().granule();
      let ledger_room = state.store.budget.admittable();
      let reserved = state.store.reserve(ledger_room).unwrap();
      let room_after_reserve = state.store.budget.admittable();
      let free_before = state.store.content.arena().free_bytes();
      let cap_before = state.store.content.arena().capacity();
      super::within_budget(state, 0, |stores| {
        let mut text = b"granule behind volume reservation\n".to_vec();
        text.resize(granule, b'r');
        stores.content_mut().unwrap().put_object(&text).unwrap();
      });
      let grown = state.store.content.arena().capacity() - cap_before;
      let short = state
        .refusals
        .get(super::CHARGE_SHORT)
        .copied()
        .unwrap_or(0);
      let charged = state.vcs_stores.charged;
      let used = state.vcs_stores.content().map_or(0, ContentStore::used);
      state.store.budget.release(reserved);
      (
        (free_before, granule, room_after_reserve),
        (grown, short, charged, used),
      )
    });
  assert!(
    free_before >= granule,
    "non-vacuity: arena has a free block before put ({free_before} < {granule})"
  );
  assert_eq!(
    room_after_reserve, 0,
    "non-vacuity: volume reservation consumed mapped budget.admittable()"
  );
  assert!(
    grown > 0,
    "settle_in must grow from pool when volume reservation occupies mapped budget room"
  );
  assert_eq!(
    (short, charged),
    (0, used),
    "put_object behind volume reservation must settle whole with zero CHARGE_SHORT"
  );
}

/// Runs `git_derive` and `git_encode` to completion while a volume reservation consumes mapped
/// `budget.admittable()`, verifying both do real work and `settle` runs after `lent_state` hands
/// back the real arena (zero `CHARGE_SHORT`, `charged == used`).
fn assert_derive_and_encode_settle_after_lend(state: &mut ShardState, repository: RepositoryId) {
  let due_before = state
    .vcs_stores
    .git_ref(repository)
    .is_some_and(|(_, store)| store.repository.derivations_due());
  let unencoded_before = state
    .vcs_stores
    .git_ref(repository)
    .is_some_and(|(_, store)| store.repository.first_unencoded().is_some());
  assert!(due_before, "non-vacuity: repository has derivations due");
  assert!(
    unencoded_before,
    "non-vacuity: repository has unencoded version"
  );
  let derived_before = state
    .refusals
    .get(super::git_derive::DERIVED)
    .copied()
    .unwrap_or(0);
  let encoded_before = state
    .refusals
    .get(super::git_encode::ENCODED)
    .copied()
    .unwrap_or(0);
  let ledger_room = state.store.budget.admittable();
  let reserved = state.store.reserve(ledger_room).unwrap();
  assert_eq!(state.store.budget.admittable(), 0);
  derive_settled(state, repository);
  while super::git_encode::turn(state, repository) == super::git_encode::Turned::More {}
  let derived_after = state
    .refusals
    .get(super::git_derive::DERIVED)
    .copied()
    .unwrap_or(0);
  let encoded_after = state
    .refusals
    .get(super::git_encode::ENCODED)
    .copied()
    .unwrap_or(0);
  let short = state
    .refusals
    .get(super::CHARGE_SHORT)
    .copied()
    .unwrap_or(0);
  let charged = state.vcs_stores.charged;
  let used = state.vcs_stores.content().map_or(0, ContentStore::used);
  state.store.budget.release(reserved);
  assert!(
    derived_after > derived_before,
    "non-vacuity: git_derive derived at least one version"
  );
  assert!(
    encoded_after > encoded_before,
    "non-vacuity: git_encode encoded at least one version"
  );
  assert_eq!(
    (short, charged),
    (0, used),
    "git_derive/git_encode must settle after lent_state returns the real pool"
  );
}

/// Leaves held image frees uncharged under full pressure debt and asserts `turn` invokes
/// `charge_held` before lending room so `store.admittable()` drops below one granule.
fn assert_turn_charges_held_frees(
  state: &mut ShardState,
  label: &str,
  turn: impl FnOnce(&mut ShardState),
) {
  let ids = fill_admittable_granules(state);
  let granule = u64::try_from(state.store.content.arena().granule()).unwrap();
  state.image_encoder.ask();
  while !crate::content_holder::image_turn(state).caught_up {}
  crate::verbs::publish_shard(state).unwrap();
  let_go_granules(state, &ids);
  let held_before = crate::content_holder::held_now(state);
  let claimable = u64::try_from(state.store.content.arena().claimable()).unwrap();
  let _ = state.store.budget.mark_room();
  state.store.budget.set_pressure(0, claimable);
  let raw_before = state.store.admittable();
  assert!(
    held_before >= granule && raw_before >= held_before,
    "non-vacuity ({label}): held frees ({held_before}) uncharged before turn (raw {raw_before})"
  );
  turn(state);
  let room_after = state.store.admittable();
  let held_short = state
    .refusals
    .get(crate::content_holder::IMAGE_HELD_CHARGE_SHORT)
    .copied()
    .unwrap_or(0);
  state.store.budget.set_pressure(0, 0);
  state.image_encoder.ask();
  while !crate::content_holder::image_turn(state).caught_up {}
  crate::verbs::publish_shard(state).unwrap();
  crate::content_holder::borrow_closed(state);
  assert!(
    room_after <= raw_before.saturating_sub(held_before) && room_after < granule,
    "{label} must charge held image frees before lending room (after {room_after}, before {raw_before}, held {held_before})"
  );
  assert_eq!(
    held_short, 0,
    "{label}: all held frees reserved without shortfall"
  );
}

/// §4.2 admission ordering in `git_derive::turn` and `git_encode::turn`: `settle` must run after
/// `lent_state` returns the real chunk arena (so `make_room` can claim pool room when mapped
/// `budget.admittable()` is consumed by a volume reservation, with zero `CHARGE_SHORT`), and
/// `charge_held` must run before `lend` so deferred image frees count against admission.
#[test]
fn t_m3e_git_derive_and_encode_charge_held_frees_and_settle_after_lend() {
  crate::test_store::run_on_stored_shard(|| async {
    let (repo_settle, root1) = crate::test_store::created(&owner(), git("derive-settle")).await;
    let files1 = [(b"README".to_vec(), vec![b'x'; 8192])];
    let (objects1, commit1) = commit_of(&files1, &[], FIRST_DATE);
    let tree1 = tree_of(&objects1);
    push_through_awaited((repo_settle, root1), &objects1, (None, commit1, tree1)).await;
    on_state(|state| assert_derive_and_encode_settle_after_lend(state, repo_settle));

    let (repo_held, root2) = crate::test_store::created(&owner(), git("derive-held")).await;
    let files2 = [(b"README".to_vec(), vec![b'y'; 8192])];
    let (objects2, commit2) = commit_of(&files2, &[], FIRST_DATE.saturating_add(1));
    let tree2 = tree_of(&objects2);
    push_through_awaited((repo_held, root2), &objects2, (None, commit2, tree2)).await;
    on_state(|state| {
      assert!(
        state
          .vcs_stores
          .git_ref(repo_held)
          .is_some_and(|(_, store)| store.repository.derivations_due()),
        "non-vacuity: fresh repo has derivations due"
      );
      assert_turn_charges_held_frees(state, "git_derive::turn", |state| {
        let _ = super::git_derive::turn(state, repo_held);
      });
      derive_settled(state, repo_held);
      assert!(
        state
          .vcs_stores
          .git_ref(repo_held)
          .is_some_and(|(_, store)| store.repository.first_unencoded().is_some()),
        "non-vacuity: derived repo has unencoded version"
      );
      assert_turn_charges_held_frees(state, "git_encode::turn", |state| {
        let _ = super::git_encode::turn(state, repo_held);
      });
    });
  });
}

/// §4.2 pressure-debt enforcement in `settle_in` for non-arena `ContentStore::charge`: when
/// pressure debt equals the pool's claimable bytes, `settle_in` must not grow the arena past the
/// debt (leaving `charged` unchanged and counting `CHARGE_SHORT`); once pressure clears, the next
/// `settle` grows from the pool and trues up `charged` to `ContentStore::used()`.
#[test]
fn t_m3c_settle_in_charge_respects_pressure_debt_and_recovers_when_cleared() {
  let (
    initial_charged,
    (grown_debt, short_debt, charged_debt),
    (grown_clear, short_clear, charged_clear, used_clear, charged_after, used_after),
  ) = crate::git_push::tests::on_stored_shard_with(["settle-debt"], |state, [_id]| {
    let current_cap = state.store.budget.capacity();
    let pool_room = state.store.admittable();
    assert!(
      pool_room > current_cap,
      "audit shard pool must offer room beyond initial arena capacity ({pool_room} <= {current_cap})"
    );
    let chunk = u64::try_from(state.store.content.chunk_bytes()).unwrap();
    let charge_bytes = current_cap.saturating_add(chunk).min(pool_room);
    let initial_charged = state.vcs_stores.charged;
    let budget = initial_charged.saturating_add(pool_room);
    let content = state.vcs_stores.content_mut().expect("content store");
    content.set_budget(budget);
    content.charge(charge_bytes).expect("within lent pool room");
    let claimable = u64::try_from(state.store.content.arena().claimable()).unwrap();
    let _ = state.store.budget.mark_room();
    state.store.budget.set_pressure(0, claimable);
    let cap_before = state.store.content.arena().capacity();
    super::settle(state);
    let grown_debt = state.store.content.arena().capacity() - cap_before;
    let short_debt = state
      .refusals
      .get(super::CHARGE_SHORT)
      .copied()
      .unwrap_or(0);
    let charged_debt = state.vcs_stores.charged;
    state.store.budget.set_pressure(0, 0);
    super::settle(state);
    let grown_clear = state.store.content.arena().capacity() - cap_before;
    let short_clear = state
      .refusals
      .get(super::CHARGE_SHORT)
      .copied()
      .unwrap_or(0);
    let charged_clear = state.vcs_stores.charged;
    let used_clear = state.vcs_stores.content().map_or(0, ContentStore::used);
    super::within_budget(state, 0, |stores| {
      stores
        .content_mut()
        .expect("content store")
        .discharge(charge_bytes)
        .expect("discharge test charge");
    });
    let charged_after = state.vcs_stores.charged;
    let used_after = state.vcs_stores.content().map_or(0, ContentStore::used);
    (
      initial_charged,
      (grown_debt, short_debt, charged_debt),
      (
        grown_clear,
        short_clear,
        charged_clear,
        used_clear,
        charged_after,
        used_after,
      ),
    )
  });
  assert_eq!(grown_debt, 0, "settle_in must not grow past pressure debt");
  assert_eq!(
    short_debt, 1,
    "refused settle under debt counts CHARGE_SHORT"
  );
  assert_eq!(
    charged_debt, initial_charged,
    "failed charge_retention leaves charged unchanged"
  );
  assert!(
    grown_clear > 0,
    "clearing pressure allows settle_in to grow from the pool for pending charge"
  );
  assert_eq!(short_clear, 1, "no further CHARGE_SHORT after recovery");
  assert_eq!(
    charged_clear, used_clear,
    "shard charge matches content store used bytes after recovery"
  );
  assert_eq!(
    (charged_after, used_after),
    (initial_charged, initial_charged),
    "shard charge credits cleanly on discharge"
  );
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves [`super::WaitingScope`] clears any stale wait on
/// entry, captures a turn's wait synchronously on `take()`, and drains any unconsumed wait on
/// `Drop` for both `&Repository` (HTTP/SSH upload) and `&mut Repository` (`restage_turn`,
/// `git_encode::advance_encoding`).
#[test]
fn t_rt_git_waiting_scope_clears_stale_and_drains_on_drop() {
  use slates_git::object_name::ObjectFormat;
  use slates_git::store::Repository;
  use slates_git::store::packed::Waited;

  let stale = Waited {
    pack: slates_vcs::ContentId::of(b"stale-wait-scope"),
    len: 64,
    offset: 8,
  };
  let turn_wait = Waited {
    pack: slates_vcs::ContentId::of(b"turn-wait-scope"),
    len: 128,
    offset: 16,
  };
  let dropped_wait = Waited {
    pack: slates_vcs::ContentId::of(b"drop-wait-scope"),
    len: 256,
    offset: 32,
  };
  let mut repository = Repository::new(ObjectFormat::Sha1);

  repository.wait_for(stale);
  let scope = super::WaitingScope::enter(&repository);
  let cleared_on_enter = repository.peek_waiting();
  repository.wait_for(turn_wait);
  let captured = scope.take();
  let after_take = repository.peek_waiting();

  repository.wait_for(stale);
  {
    let mut scope_mut = super::WaitingScope::enter(&mut repository);
    scope_mut.repository_mut().wait_for(dropped_wait);
  }
  let after_drop = repository.peek_waiting();

  assert_eq!(
    (cleared_on_enter, captured, after_take, after_drop),
    (None, Some(turn_wait), None, None)
  );
}

/// Shape: deterministic xorshift64 seed for incompressible multi-window blob test payloads.
const MULTI_WINDOW_SEED: u64 = 0x0051_a7e5_2026_1129;

/// Shape: incompressible blob size in content-store windows so a packed blob spans more than three
/// windows even after zlib compression.
const MULTI_WINDOW_BLOBS: usize = 5;

/// Shape: non-empty garbage pack bytes with invalid entry header type/varint bits so `entry_of`
/// refuses a resident non-away pack as malformed.
const CORRUPT_PACK_BYTES: usize = 64;

/// Shape: standard Git pack header length (magic + version + count) where the first entry starts.
const PACK_FIRST_ENTRY_OFFSET: u64 = 12;

/// Generates `len` deterministic pseudo-random bytes so zlib compression leaves the packed entry
/// spanning multiple content-store windows.
fn incompressible_blob(mut state: u64, len: usize) -> Vec<u8> {
  let mut out = Vec::with_capacity(len);
  while out.len() < len {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    out.extend_from_slice(&state.to_le_bytes());
  }
  out.truncate(len);
  out
}

/// Builds a commit, single-file tree, and blob for `restage_turn` tests.
fn commit_objects_for_restage(
  name: &[u8],
  body: &[u8],
  date: u64,
) -> (ObjectId, Vec<(Kind, Vec<u8>)>) {
  let (blob_id, blob_bytes) = blob(body);
  let (tree_id, tree_bytes) = tree(&[(name.to_vec(), blob_id)]);
  let (commit_id, commit_bytes) = commit(tree_id, &[], date);
  (
    commit_id,
    vec![
      (Kind::Commit, commit_bytes),
      (Kind::Tree, tree_bytes),
      (Kind::Blob, blob_bytes),
    ],
  )
}

/// Admits, seals, stages, and unpins a push on `repository` into a [`super::SealedPush`],
/// returning `(sealed, pack_id, pack_bytes)`.
fn seal_pack_push_on_shard(
  state: &mut ShardState,
  repository: RepositoryId,
  objects: &[(Kind, Vec<u8>)],
) -> (super::SealedPush, ContentId, Vec<u8>) {
  let (pack, offsets) = crate::git_push::tests::whole_pack_with_offsets(objects);
  let pack_len = u64::try_from(pack.len()).unwrap();
  let (push, pack_id) = super::within_budget(state, pack_len.saturating_mul(2), |stores| {
    let (content, store) = stores.git(repository).expect("git store");
    let naming = slates_git::store::GitNaming { format: FORMAT };
    let mut push = Push::new(FORMAT);
    push.extend_pack(content, &pack).unwrap();
    for ((kind, bytes), offset) in objects.iter().zip(offsets) {
      let incoming = Incoming {
        kind: *kind,
        content: bytes.as_slice(),
        claimed: None,
        depth: 0,
      };
      push
        .admit_placed::<_, core::convert::Infallible>(content, &naming, (incoming, offset))
        .unwrap();
    }
    store.repository.seal(content, &mut push).unwrap();
    store.repository.stage(content, &mut push).unwrap();
    push.landed(content);
    let pack_id = push.stored_pack().expect("stored pack").0;
    (push, pack_id)
  });
  let sealed = super::SealedPush {
    repository,
    push,
    moves: Vec::new(),
    keyed: Vec::new(),
    objects: RecordWriter::default(),
    prepared_by_slot: std::collections::HashMap::new(),
    unslotted_prepared: Vec::new(),
    pending_slots: Vec::new(),
    admitted_meta: None,
    committed_slots: std::collections::HashMap::new(),
    admission_seen: slates_git::away::WaitOnce::default(),
    restage_seen: slates_git::away::WaitOnce::default(),
    named: None,
    packed: None,
    landed: 0,
    attempt: super::homes::AttemptHolds::default(),
  };
  (sealed, pack_id, pack)
}

/// Commits a small overtaking push on `repository` so an already-sealed push requires restaging.
fn commit_overtaking_on_shard(state: &mut ShardState, repository: RepositoryId) {
  let (head, objects) = commit_objects_for_restage(b"overtake.txt", b"overtake\n", FIRST_DATE);
  let (pack, offsets) = crate::git_push::tests::whole_pack_with_offsets(&objects);
  let pack_len = u64::try_from(pack.len()).unwrap();
  super::within_budget(state, pack_len.saturating_mul(2), |stores| {
    let (content, store) = stores.git(repository).expect("git store");
    let naming = slates_git::store::GitNaming { format: FORMAT };
    let mut push = Push::new(FORMAT);
    push.extend_pack(content, &pack).unwrap();
    for ((kind, bytes), offset) in objects.iter().zip(offsets) {
      let incoming = Incoming {
        kind: *kind,
        content: bytes.as_slice(),
        claimed: None,
        depth: 0,
      };
      push
        .admit_placed::<_, core::convert::Infallible>(content, &naming, (incoming, offset))
        .unwrap();
    }
    store.repository.seal(content, &mut push).unwrap();
    store.repository.stage(content, &mut push).unwrap();
    let mv = store
      .repository
      .admit(content, &push, 0, Some(head))
      .unwrap();
    store.repository.commit(content, &mut push, &[mv]).unwrap();
    push.abandon(content).unwrap();
  });
}

/// Marks and lets go every window of `pack` after window 0 (leaving window 0 resident), returning
/// `(evicted_count, chunks)`.
fn evict_pack_body_windows(state: &mut ShardState, pack: &[u8]) -> (usize, Vec<Vec<u8>>) {
  let window = state.vcs_stores.content().expect("content store").window();
  let chunks: Vec<Vec<u8>> = pack.chunks(window).map(<[u8]>::to_vec).collect();
  let evicted = super::within_budget(state, 0, |stores| {
    let content = stores.content_mut().expect("content store");
    let mut count = 0_usize;
    for chunk in chunks.iter().skip(1) {
      let id = ContentId::of(chunk);
      assert!(content.mark_landed(&id));
      content.let_go_landed(&id, None).unwrap();
      count += 1;
    }
    assert!(
      !content.is_away(&ContentId::of(&chunks[0])),
      "non-vacuity: window 0 stays resident while body/tail windows are away"
    );
    count
  });
  (evicted, chunks)
}

/// Restores the single away window named by `waited` from `chunks` back into `state`'s store.
fn restore_pack_chunk(
  state: &mut ShardState,
  chunks: &[Vec<u8>],
  waited: slates_git::store::packed::Waited,
) {
  let window = u64::try_from(state.vcs_stores.content().expect("content").window()).unwrap();
  let index = usize::try_from(waited.offset / window).unwrap();
  let bytes = &chunks[index];
  let id = ContentId::of(bytes);
  super::within_budget(state, u64::try_from(bytes.len()).unwrap(), |stores| {
    stores
      .content_mut()
      .expect("content store")
      .bring_back(&id, bytes)
      .unwrap();
  });
}

/// Verifies `SealedPush::restage_turn` discovers and recovers every let-go middle/tail body window
/// across a multi-window (> 3 windows) pushed blob when window 0 (entry header) stays resident.
fn assert_multi_window_restage_recovers(state: &mut ShardState, repository: RepositoryId) {
  let window = state.vcs_stores.content().expect("content store").window();
  let body = incompressible_blob(MULTI_WINDOW_SEED, window * MULTI_WINDOW_BLOBS);
  let (_, objects) = commit_objects_for_restage(b"large.bin", &body, FIRST_DATE + 1);
  let (mut sealed, pack_id, pack) = seal_pack_push_on_shard(state, repository, &objects);
  commit_overtaking_on_shard(state, repository);
  assert!(
    pack.len() > window * 3,
    "non-vacuity: packed multi-window blob must span > 3 windows (len={}, window={window})",
    pack.len()
  );
  let (evicted, chunks) = evict_pack_body_windows(state, &pack);
  assert!(
    evicted >= 3,
    "non-vacuity: expected >= 3 evicted body/tail windows, got {evicted}"
  );

  let waits = slates_git::away::Waits::default();
  let mut staging = None;
  let mut recovered = 0_usize;
  let window_u64 = u64::try_from(window).unwrap();
  while !sealed.restage_turn(state, (&mut staging, u64::MAX), &waits) {
    let waited = waits
      .take()
      .expect("restage_turn returning false must note the exact away body/tail window");
    assert_eq!(waited.pack, pack_id);
    assert!(
      waited.offset >= window_u64,
      "expected middle/tail body window offset >= {window_u64}, got {}",
      waited.offset
    );
    let leaked = state
      .vcs_stores
      .git_ref(repository)
      .and_then(|(_, store)| store.repository.peek_waiting());
    assert_eq!(
      leaked, None,
      "restage_turn must not strand shared Repository::waiting"
    );
    restore_pack_chunk(state, &chunks, waited);
    recovered += 1;
  }
  let needs_after = state
    .vcs_stores
    .git_ref(repository)
    .is_some_and(|(_, store)| store.repository.needs_stage(sealed.quarantine()));
  let final_wait = waits.take();
  let final_leaked = state
    .vcs_stores
    .git_ref(repository)
    .and_then(|(_, store)| store.repository.peek_waiting());
  sealed.abandon(state);

  assert_eq!(
    (recovered, needs_after, final_wait, final_leaked),
    (evicted, false, None, None),
    "restage_turn must discover and recover every away middle/tail window until needs_stage == false"
  );
}

/// Verifies a genuinely corrupt (non-away, resident) pack entry fails `SealedPush::restage_turn`
/// cleanly with `needs_stage == true` and ZERO wait noted.
fn assert_corrupt_non_away_pack_fails_without_wait(
  state: &mut ShardState,
  repository: RepositoryId,
) {
  let (_, objects) =
    commit_objects_for_restage(b"corrupt.txt", b"resident corrupt\n", FIRST_DATE + 2);
  let corrupt_pack = vec![0xff_u8; CORRUPT_PACK_BYTES];
  let push = super::within_budget(
    state,
    u64::try_from(CORRUPT_PACK_BYTES * 2).unwrap(),
    |stores| {
      let (content, store) = stores.git(repository).expect("git store");
      let naming = slates_git::store::GitNaming { format: FORMAT };
      let mut push = Push::new(FORMAT);
      push.extend_pack(content, &corrupt_pack).unwrap();
      let (kind, bytes) = &objects[2];
      let incoming = Incoming {
        kind: *kind,
        content: bytes.as_slice(),
        claimed: None,
        depth: 0,
      };
      push
        .admit_placed::<_, core::convert::Infallible>(
          content,
          &naming,
          (incoming, PACK_FIRST_ENTRY_OFFSET),
        )
        .unwrap();
      store.repository.seal(content, &mut push).unwrap();
      push
    },
  );
  let mut sealed = super::SealedPush {
    repository,
    push,
    moves: Vec::new(),
    keyed: Vec::new(),
    objects: RecordWriter::default(),
    prepared_by_slot: std::collections::HashMap::new(),
    unslotted_prepared: Vec::new(),
    pending_slots: Vec::new(),
    admitted_meta: None,
    committed_slots: std::collections::HashMap::new(),
    admission_seen: slates_git::away::WaitOnce::default(),
    restage_seen: slates_git::away::WaitOnce::default(),
    named: None,
    packed: None,
    landed: 0,
    attempt: super::homes::AttemptHolds::default(),
  };
  let waits = slates_git::away::Waits::default();
  let mut staging = None;
  let done = sealed.restage_turn(state, (&mut staging, u64::MAX), &waits);
  let noted = waits.take();
  let leaked = state
    .vcs_stores
    .git_ref(repository)
    .and_then(|(_, store)| store.repository.peek_waiting());
  let needs_after = state
    .vcs_stores
    .git_ref(repository)
    .is_some_and(|(_, store)| store.repository.needs_stage(sealed.quarantine()));
  sealed.abandon(state);

  assert_eq!(
    (done, noted, leaked, needs_after),
    (true, None, None, true),
    "genuinely corrupt non-away pack must fail restage with zero wait noted"
  );
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves `SealedPush::restage_turn` propagates exact away
/// windows from `Push::entry_of` across the full body `[offset, end)` of multi-window (> 3
/// windows) blobs when window 0 stays resident, and still fails genuinely corrupt non-away packs
/// with zero wait noted.
#[test]
fn t_rt_git_restage_turn_recovers_multi_window_body_and_rejects_corrupt_pack() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = crate::git_push::tests::git_repository_on(&daemon, "restage-body-away");
  crate::daemon::observe_first(&daemon, move |state| {
    assert_multi_window_restage_recovers(state, repository);
    assert_corrupt_non_away_pack_fails_without_wait(state, repository);
  });
  daemon.stop();
}

/// A-945: Do: create a repository on a stored daemon's owner shard, record a real replay refusal
/// via `replayed(state, id, Err(ReplayRefused::Unlanded))`, query
/// `ShardRepositories.unrecovered(id)` on the shard thread, then clear it via `free(state, id)`
/// and query `ShardRepositories.unrecovered(id)` again.
/// Expect: `None` before refusal, the exact `Unlanded` operator recovery diagnostic while
/// unrecovered, and `None` once freed.
#[test]
fn t_a945_shard_repositories_unrecovered_tracks_replay_refusal_until_freed() {
  use crate::vcs_http::ShardRepositories;
  use crate::vcs_http::git::Repositories as _;

  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::test_store::create_on(&daemon, 0, &owner(), git("unrecovered-probe")).0;
  let patience = std::time::Duration::from_secs(30);

  let before = crate::test_store::run_on_first(
    &daemon,
    move || async move { ShardRepositories.unrecovered(id) },
    patience,
  );
  assert_eq!(before, None);

  crate::daemon::observe_first(&daemon, move |state| {
    assert!(!super::replayed(state, id, Err(ReplayRefused::Unlanded)));
    assert!(!state.vcs_stores.holds(id));
  });

  let while_unrecovered = crate::test_store::run_on_first(
    &daemon,
    move || async move { ShardRepositories.unrecovered(id) },
    patience,
  );
  assert_eq!(
    while_unrecovered,
    Some(
      "repository recovery failed: Unlanded (changeset log unreadable, or changeset missing or damaged); ask the server operator to run a reviewed recovery"
    )
  );

  crate::daemon::observe_first(&daemon, move |state| {
    super::free(state, id);
  });

  let after_free = crate::test_store::run_on_first(
    &daemon,
    move || async move { ShardRepositories.unrecovered(id) },
    patience,
  );
  assert_eq!(after_free, None);
  daemon.stop();
}

/// Drives a stepped [`super::git_replay::GitReplay`] to completion over `content` and `store`.
fn replay_git_stepped(
  content: &mut slates_vcs::ContentStore,
  store: &mut GitStore,
  record: &[u8],
) -> Result<(), ReplayRefused> {
  if !super::git_replay::stepped(record, FORMAT) {
    return replay_git(content, store, record);
  }
  let mut replay = super::git_replay::GitReplay::begin(content, FORMAT, record)?;
  let mut ticks = 0_u64;
  loop {
    let mut now = || {
      ticks = ticks.saturating_add(1);
      ticks
    };
    let turn = super::git_replay::Turn {
      deadline_ns: 0,
      chunk: content.window(),
    };
    match replay.step((content, store), (turn, &mut now), None)? {
      super::git_replay::Stepped::More(next) => replay = next,
      super::git_replay::Stepped::Wants(_, _) => return Err(ReplayRefused::Unlanded),
      super::git_replay::Stepped::Done => return Ok(()),
    }
  }
}

/// Replays one persisted record through either single-pass `replay_git` or stepped `GitReplay`.
fn replay_one(content: &mut ContentStore, store: &mut GitStore, record: &[u8], stepped: bool) {
  if stepped {
    replay_git_stepped(content, store, record).expect("stepped replay");
  } else {
    replay_git(content, store, record).expect("single-pass replay");
  }
}

/// Checks single-ref clean push replay recovers `whole_repo_reachable == true` and exact
/// `PackMeta` across both single-pass and stepped replay paths.
fn assert_replay_clean_single_ref(live: &Live, entry_count: u64) {
  let v5 = live.records.first().expect("record").clone();
  for stepped in [false, true] {
    let mut content = empty_content();
    live.fetched_into(&mut content, &v5);
    let mut store = GitStore::new(FORMAT);
    replay_one(&mut content, &mut store, &v5, stepped);
    assert!(
      store.repository.whole_repo_reachable(),
      "clean push replay (stepped={stepped}) must recover whole_repo_reachable == true"
    );
    let (_, meta) = store
      .repository
      .single_pack()
      .expect("single pack after replay");
    assert_eq!(meta.entry_count, entry_count);
    assert!(!meta.has_external_ref_deltas);
  }
}

/// Checks non-atomic 2-ref push replay stays `false` mid-push and recovers `true` once complete.
fn assert_replay_non_atomic_two_ref() {
  let mut live_na = Live::new();
  let (mut objs_a, head_a) = commit_of(&[(b"a".to_vec(), b"alpha".to_vec())], &[], FIRST_DATE);
  let (objs_b, head_b) = commit_of(&[(b"b".to_vec(), b"beta".to_vec())], &[], FIRST_DATE + 10);
  objs_a.extend(objs_b);
  live_na
    .push(&objs_a, vec![(0, Some(head_a))], 0)
    .expect("ref 0");
  live_na
    .push(&[], vec![(1, Some(head_b))], 0)
    .expect("ref 1");
  for stepped in [false, true] {
    let mut content = empty_content();
    for rec in &live_na.records {
      live_na.fetched_into(&mut content, rec);
    }
    let mut store = GitStore::new(FORMAT);
    replay_one(&mut content, &mut store, &live_na.records[0], stepped);
    assert!(
      !store.repository.whole_repo_reachable(),
      "mid non-atomic replay (stepped={stepped}) must stay false while ref 1 is uncovered"
    );
    replay_one(&mut content, &mut store, &live_na.records[1], stepped);
    assert!(
      store.repository.whole_repo_reachable(),
      "completed non-atomic replay (stepped={stepped}) must recover whole_repo_reachable == true"
    );
  }
}

/// Checks a push containing one unreachable orphan blob replays to `whole_repo_reachable == false`.
fn assert_replay_orphan_blob() {
  let mut live_orphan = Live::new();
  let (mut objs_orphan, head_o) = commit_of(&[(b"a".to_vec(), b"ok".to_vec())], &[], FIRST_DATE);
  let orphan_bytes = b"unreachable-orphan-blob".to_vec();
  let orphan_id = slates_git::object_name::name_of(FORMAT, Kind::Blob, &orphan_bytes).unwrap();
  objs_orphan.push((Kind::Blob, orphan_id, orphan_bytes));
  live_orphan
    .push(&objs_orphan, vec![(0, Some(head_o))], 0)
    .expect("orphan push");
  for stepped in [false, true] {
    let mut content = empty_content();
    live_orphan.fetched_into(&mut content, &live_orphan.records[0]);
    let mut store = GitStore::new(FORMAT);
    replay_one(&mut content, &mut store, &live_orphan.records[0], stepped);
    assert!(
      !store.repository.whole_repo_reachable(),
      "orphan blob replay (stepped={stepped}) must yield whole_repo_reachable == false"
    );
  }
}

/// Checks a push containing one unreachable orphan commit replays to `whole_repo_reachable == false`
/// and stays `false` across a subsequent clean fast-forward push on `ref 0`.
fn assert_replay_orphan_commit_stays_false_across_clean_push() {
  let mut live = Live::new();
  let (mut objs1, head1) = commit_of(&[(b"a".to_vec(), b"v1".to_vec())], &[], FIRST_DATE);
  let (orphan_objs, _) = commit_of(
    &[(b"orphan".to_vec(), b"unreferenced".to_vec())],
    &[],
    FIRST_DATE + 5,
  );
  objs1.extend(orphan_objs);
  live
    .push(&objs1, vec![(0, Some(head1))], 0)
    .expect("push 1");
  let (objs2, head2) = commit_of(
    &[(b"a".to_vec(), b"v2".to_vec())],
    &[head1],
    FIRST_DATE + 10,
  );
  live
    .push(&objs2, vec![(0, Some(head2))], 0)
    .expect("push 2");
  for stepped in [false, true] {
    let mut content = empty_content();
    for rec in &live.records {
      live.fetched_into(&mut content, rec);
    }
    let mut store = GitStore::new(FORMAT);
    replay_one(&mut content, &mut store, &live.records[0], stepped);
    assert!(
      !store.repository.whole_repo_reachable(),
      "orphan commit replay (stepped={stepped}) must yield whole_repo_reachable == false"
    );
    replay_one(&mut content, &mut store, &live.records[1], stepped);
    assert!(
      !store.repository.whole_repo_reachable(),
      "uncovered orphan commit (stepped={stepped}) must remain false after clean FF push"
    );
  }
}

/// Checks a clean push followed by a ref delete replays to `whole_repo_reachable == false`.
fn assert_replay_after_delete(live: &Live) {
  for stepped in [false, true] {
    let mut content = empty_content();
    for rec in &live.records {
      live.fetched_into(&mut content, rec);
    }
    let mut store = GitStore::new(FORMAT);
    for rec in &live.records {
      replay_one(&mut content, &mut store, rec, stepped);
    }
    assert!(
      !store.repository.whole_repo_reachable(),
      "delete replay (stepped={stepped}) must yield whole_repo_reachable == false"
    );
  }
}

/// R4 / Wave-4B Commit 1. Do: replay (both single-pass `replay_git` and stepped `GitReplay`) a
/// clean single-ref push, a clean non-atomic 2-ref push, a push carrying an unreachable orphan
/// blob, a push carrying an unreachable orphan commit followed by a clean FF push, and a push
/// followed by a ref delete. Expect: both replay paths recover identical exact
/// `whole_repo_reachable` (`true` on clean single-ref and completed non-atomic push, `false`
/// mid-non-atomic push, `false` on orphan blob, orphan commit, or delete) and exact `PackMeta`
/// (`entry_count` and `has_external_ref_deltas`).
#[test]
fn replay_recovers_whole_repo_reachable_and_pack_meta_deterministically() {
  let mut live = Live::new();
  let (objects, head) = commit_of(&[(b"a".to_vec(), b"bytes".to_vec())], &[], FIRST_DATE);
  live
    .push(&objects, vec![(0, Some(head))], 0)
    .expect("pushed");
  assert_eq!(live.records.len(), 1);
  assert_replay_clean_single_ref(&live, u64::try_from(objects.len()).unwrap());
  assert_replay_non_atomic_two_ref();
  assert_replay_orphan_blob();
  assert_replay_orphan_commit_stays_false_across_clean_push();

  live.push(&[], vec![(0, None)], 0).expect("delete");
  assert_eq!(live.records.len(), 2);
  assert_replay_after_delete(&live);
}

/// Polls until `pred` returns true on shard state or `limit` elapses, returning whether `pred`
/// became true.
async fn poll_until(
  limit: std::time::Duration,
  mut pred: impl FnMut(&mut ShardState) -> bool,
) -> bool {
  let deadline = slates_rt::futures::now_ns()
    .saturating_add(u64::try_from(limit.as_nanos()).unwrap_or(u64::MAX));
  loop {
    if on_state(&mut pred) {
      return true;
    }
    if slates_rt::futures::now_ns() >= deadline {
      return false;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// Creates a VFS work on `green` editing `/a` and dispatches a recorded authored submit on `state`.
fn submit_edit_recorded(
  state: &mut ShardState,
  green: slates_ipc::protocol::VolumeId,
  serial: u32,
) {
  let ask = super::paths::tests::ask;
  let made = ask(
    state,
    slates_ipc::protocol::RequestBody::CreateWork {
      green,
      name: format!("work-f1-{serial}"),
    },
  );
  let slates_ipc::protocol::ReplyBody::WorkCreated { id: work, .. } = made else {
    panic!("expected WorkCreated: {made:?}");
  };
  let edited = ask(
    state,
    slates_ipc::protocol::RequestBody::Edit {
      work,
      path: "/a".to_owned(),
      at: 0,
      delete_len: 0,
      bytes: b"edit-".to_vec(),
    },
  );
  assert!(
    !matches!(edited, slates_ipc::protocol::ReplyBody::Refused { .. }),
    "{edited:?}"
  );
  let id = slates_wire::request::RequestId {
    client: 77,
    sequence: serial,
  };
  let _ = crate::verbs::run_recorded_for_test(
    state,
    (77, id),
    &owner(),
    crate::identities::authored(work, "head-first edit"),
  );
}

/// W4-B F1 (`event-driven`, `blast-radius`): a made commit whose version hits
/// `OverPreviewStep::HeadFirst` (starting a `whole_build` with `parked` empty) must complete
/// cleanly while a live Git fetch holds a `GitGeneration` fork, without `whole_build::drive`
/// parking behind the fork or `made_before_step` busy-spinning.
/// Do: push commit 1 to a Git repo, forget its kept head map so version 2 hits `HeadFirst`, hold a
/// `GitGeneration` fork via `upload::hold_in`, submit a VFS work for version 2, and wait while the
/// fork stays held.
/// Expect: the `HeadFirst` build runs and the made commit lands (`head == 2`, `MADE >= 1`,
/// `whole_build::BEGUN >= 1`) while the `GitGeneration` fork is still held.
#[test]
fn t_w4b_f1_head_first_made_commit_completes_while_git_fork_held() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repository, green) = super::paths::tests::git_made("f1-head-first").await;
      let root = crate::verbs::to_db_volume(green);
      let (objects, pushed) = commit_of(&[(b"a".to_vec(), b"one\n".to_vec())], &[], FIRST_DATE);
      push_through_awaited(
        (repository, root),
        &objects,
        (None, pushed, tree_of(&objects)),
      )
      .await;
      // Forget version 1's map so version 2's preview hits `OverPreviewStep::HeadFirst`.
      let (fork, begun_before, made_before) = on_state(|state| {
        super::paths::forget_preview_head(state, root, 1);
        let fork = super::upload::hold_in(state, repository, &owner()).expect("fork held");
        let begun = state
          .refusals
          .get(super::paths::whole_build::BEGUN)
          .copied()
          .unwrap_or(0);
        let made = state
          .refusals
          .get(super::commits::MADE)
          .copied()
          .unwrap_or(0);
        submit_edit_recorded(state, green, 1);
        (fork, begun, made)
      });
      // Safety timeout: fast failure (~2s) if parked/spinning, completes in <50ms when fixed.
      let finished = poll_until(std::time::Duration::from_secs(2), |state| {
        state.greens.get(&root).map(|g| g.head()) == Some(2)
      })
      .await;
      let snapshot = on_state(|state| {
        (
          finished,
          state.greens.get(&root).map(|g| g.head()),
          state
            .refusals
            .get(super::paths::whole_build::BEGUN)
            .copied()
            .unwrap_or(0)
            .saturating_sub(begun_before),
          state
            .refusals
            .get(super::commits::MADE)
            .copied()
            .unwrap_or(0)
            .saturating_sub(made_before),
          state.vcs_stores.git_forks.contains_key(&repository),
          super::paths::whole_build::building(state, root),
        )
      });
      drop(fork);
      snapshot
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (finished, head, begun, made, fork_still_held, still_building) = seen;
  assert!(
    finished,
    "HeadFirst made commit must finish while GitGeneration fork is held: {seen:?}"
  );
  assert_eq!(head, Some(2));
  assert!(begun >= 1, "HeadFirst must have started a whole_build");
  assert_eq!(made, 1, "made commit must land while fork is held");
  assert!(
    fork_still_held,
    "non-vacuity: fork remained live throughout"
  );
  assert!(!still_building);
}

/// Yields the current shard task `turns` times so any ready background tasks get polled.
async fn yield_turns(turns: usize) {
  for _ in 0..turns {
    slates_rt::futures::yield_now().await;
  }
}

/// Reads counter `name` from `state` (0 when absent).
fn counter_of(state: &ShardState, name: &str) -> u64 {
  state.refusals.get(name).copied().unwrap_or(0)
}

/// Whether `repository` still has underived versions on `state`.
fn has_derivations_due(state: &ShardState, repository: RepositoryId) -> bool {
  state
    .vcs_stores
    .git_ref(repository)
    .is_some_and(|(_, store)| store.repository.derivations_due())
}

/// Creates a Git repo with one pushed commit whose version has underived reachability sets.
async fn make_repo_with_derivation_due(
  name: &str,
) -> (RepositoryId, slates_ipc::protocol::VolumeId) {
  let (repository, green) = super::paths::tests::git_made(name).await;
  let root = crate::verbs::to_db_volume(green);
  let (objects, pushed) = commit_of(
    &[
      (b"README".to_vec(), b"one\n".to_vec()),
      (b"a".to_vec(), b"alpha\n".to_vec()),
    ],
    &[],
    FIRST_DATE,
  );
  push_through_awaited(
    (repository, root),
    &objects,
    (None, pushed, tree_of(&objects)),
  )
  .await;
  assert!(
    on_state(|state| has_derivations_due(state, repository)),
    "pushed commit must leave derivations due"
  );
  (repository, green)
}

/// W4-B F2 test 1 (`tests-assert-behaviour`, `event-driven`): `derive_behind` must park
/// event-driven while any `GitGeneration` fork is held (`BEHIND_DEFERRED >= 1`), remain parked
/// while a second fork is still held, and wake and finish cleanly when the last fork drops.
#[test]
fn t_w4b_f2_derive_behind_parks_on_live_forks_and_wakes_on_last_drop() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repository, _) = make_repo_with_derivation_due("f2-park-wake").await;
      let (fork1, fork2, deferred_before) = on_state(|state| {
        let f1 = super::upload::hold_in(state, repository, &owner()).expect("fork 1");
        let f2 = super::upload::hold_in(state, repository, &owner()).expect("fork 2");
        let before = counter_of(state, super::git_derive::BEHIND_DEFERRED);
        super::git_derive::derive_behind(state, repository);
        (f1, f2, before)
      });
      let parked = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::git_derive::BEHIND_DEFERRED) > deferred_before
      })
      .await;
      // Shape: 16 yields prove the parked task takes no turn while forks stay held.
      yield_turns(16).await;
      let while_two = on_state(|state| {
        (
          super::git_derive::behind_and_under_way(state, repository).0,
          has_derivations_due(state, repository),
        )
      });
      drop(fork1);
      yield_turns(16).await;
      let while_one = on_state(|state| {
        (
          super::git_derive::behind_and_under_way(state, repository).0,
          has_derivations_due(state, repository),
        )
      });
      drop(fork2);
      let resumed = poll_until(std::time::Duration::from_secs(5), |state| {
        !super::git_derive::behind_and_under_way(state, repository).0
      })
      .await;
      let after = on_state(|state| {
        (
          counter_of(state, super::git_derive::BEHIND_DEFERRED).saturating_sub(deferred_before),
          has_derivations_due(state, repository),
        )
      });
      (parked, while_two, while_one, resumed, after)
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (parked, while_two, while_one, resumed, (deferred, due_after)) = seen;
  assert!(parked, "derive_behind must park while forks are held");
  assert_eq!(while_two, (true, true), "must stay parked with two forks");
  assert_eq!(while_one, (true, true), "must stay parked with one fork");
  assert!(resumed, "dropping last fork must wake derive_behind");
  assert!(deferred >= 1, "BEHIND_DEFERRED non-vacuity counter moved");
  assert!(!due_after, "derive_behind must finish all due derivations");
}

/// W4-B F2 test 2 (`tests-assert-behaviour`, `event-driven`): a foreground `derive_for_read`
/// arriving while `derive_behind` is parked behind a live fork must wake `derive_behind` and hand
/// off cleanly (`BEHIND_HANDED >= 1`), finishing derivation even while the fork stays held.
#[test]
fn t_w4b_f2_derive_for_read_wakes_and_hands_off_parked_derive_behind() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repository, _) = make_repo_with_derivation_due("f2-handoff").await;
      let (fork, deferred_before, handed_before) = on_state(|state| {
        let fork = super::upload::hold_in(state, repository, &owner()).expect("fork");
        let deferred = counter_of(state, super::git_derive::BEHIND_DEFERRED);
        let handed = counter_of(state, super::git_derive::BEHIND_HANDED);
        super::git_derive::derive_behind(state, repository);
        (fork, deferred, handed)
      });
      let parked = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::git_derive::BEHIND_DEFERRED) > deferred_before
      })
      .await;
      super::git_derive::derive_for_read(repository).await;
      let ended = poll_until(std::time::Duration::from_secs(5), |state| {
        !super::git_derive::behind_and_under_way(state, repository).0
      })
      .await;
      let result = on_state(|state| {
        (
          parked,
          ended,
          counter_of(state, super::git_derive::BEHIND_DEFERRED).saturating_sub(deferred_before),
          counter_of(state, super::git_derive::BEHIND_HANDED).saturating_sub(handed_before),
          has_derivations_due(state, repository),
          state.vcs_stores.git_forks.contains_key(&repository),
        )
      });
      drop(fork);
      result
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (parked, ended, deferred, handed, due_after, fork_held) = seen;
  assert!(parked && ended);
  assert!(deferred >= 1, "BEHIND_DEFERRED must move");
  assert!(handed >= 1, "BEHIND_HANDED must move on reader handoff");
  assert!(!due_after, "reader must finish due derivations");
  assert!(fork_held, "non-vacuity: fork stayed live during handoff");
}

/// W4-B F2 test 3 (`tests-assert-behaviour`, `event-driven`): `git_derive::abandon` while
/// `derive_behind` is parked behind a live fork must wake and terminate the background task cleanly
/// without waiting for the fork to drop.
#[test]
fn t_w4b_f2_abandon_wakes_and_ends_parked_derive_behind() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repository, _) = make_repo_with_derivation_due("f2-abandon").await;
      let (fork, deferred_before) = on_state(|state| {
        let fork = super::upload::hold_in(state, repository, &owner()).expect("fork");
        let deferred = counter_of(state, super::git_derive::BEHIND_DEFERRED);
        super::git_derive::derive_behind(state, repository);
        (fork, deferred)
      });
      let parked = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::git_derive::BEHIND_DEFERRED) > deferred_before
      })
      .await;
      on_state(|state| super::git_derive::abandon(state, repository));
      let ended = poll_until(std::time::Duration::from_secs(5), |state| {
        super::git_derive::behind_and_under_way(state, repository) == (false, false)
      })
      .await;
      let result = on_state(|state| {
        (
          parked,
          ended,
          counter_of(state, super::git_derive::BEHIND_DEFERRED).saturating_sub(deferred_before),
          super::git_derive::behind_and_under_way(state, repository),
          state.vcs_stores.git_forks.contains_key(&repository),
        )
      });
      drop(fork);
      result
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (parked, ended, deferred, behind_state, fork_held) = seen;
  assert!(parked && ended);
  assert!(deferred >= 1, "BEHIND_DEFERRED must move");
  assert_eq!(behind_state, (false, false));
  assert!(fork_held, "non-vacuity: fork stayed live during abandon");
}

/// W4-B F2 test 4 (`tests-assert-behaviour`, `event-driven`): `whole_build::drive` parked behind a
/// live `git_fork` must stay paused (`SLICES == 0`) while `parked` is empty, and wake immediately
/// when a VFS submit arrives and calls `whole_build::park()`, finishing both the build and the
/// submit while the fork stays held.
#[test]
fn t_w4b_f2_whole_build_parked_on_live_fork_wakes_on_vfs_submit_park() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repository, green) = super::paths::tests::git_made("f2-build-park").await;
      let root = crate::verbs::to_db_volume(green);
      let (fork, slices_before, parked_before) = on_state(|state| {
        let fork = super::upload::hold_in(state, repository, &owner()).expect("fork");
        (
          fork,
          counter_of(state, super::paths::whole_build::SLICES),
          counter_of(state, super::paths::whole_build::PARKED),
        )
      });
      let (objects, pushed) = commit_of(
        &[
          (b"a".to_vec(), b"alpha\n".to_vec()),
          (b"b".to_vec(), b"beta\n".to_vec()),
          (b"c".to_vec(), b"gamma\n".to_vec()),
        ],
        &[],
        FIRST_DATE,
      );
      push_unsettled_awaited(
        (repository, root),
        &objects,
        (None, pushed, tree_of(&objects)),
      )
      .await;
      // Shape: 16 yields prove `whole_build::drive` stays parked behind the live fork with 0 slices.
      yield_turns(16).await;
      let paused = on_state(|state| {
        (
          super::paths::whole_build::building(state, root),
          counter_of(state, super::paths::whole_build::SLICES).saturating_sub(slices_before),
        )
      });
      on_state(|state| submit_edit_recorded(state, green, 1));
      let finished = poll_until(std::time::Duration::from_secs(5), |state| {
        state.greens.get(&root).map(|g| g.head()) == Some(2)
      })
      .await;
      let after = on_state(|state| {
        (
          finished,
          super::paths::whole_build::building(state, root),
          counter_of(state, super::paths::whole_build::PARKED).saturating_sub(parked_before),
          counter_of(state, super::paths::whole_build::SLICES).saturating_sub(slices_before),
          state.vcs_stores.git_forks.contains_key(&repository),
        )
      });
      drop(fork);
      (paused, after)
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (
    (building_while_paused, slices_while_paused),
    (finished, still_building, parked, slices, fork_held),
  ) = seen;
  assert!(
    building_while_paused && slices_while_paused == 0,
    "whole_build::drive must park with 0 slices while fork is held and parked is empty"
  );
  assert!(finished && !still_building, "submit park() must wake drive");
  assert!(parked >= 1, "PARKED non-vacuity counter must move");
  assert!(slices >= 1, "SLICES must move once woken");
  assert!(fork_held, "non-vacuity: fork stayed live throughout");
}

/// Appends branch `branch_name` at `head` with `objects` onto `repository` off `root` version 0.
async fn push_branch_off_root(
  (repository, root): (RepositoryId, DbVolumeId),
  branch_name: &str,
  objects: &[Brought],
  head: ObjectId,
) {
  let mut sealed = on_state(|state| {
    begun(state, repository, objects)
      .seal(state)
      .expect("seal branch")
  });
  landed_unless_empty(&mut sealed).await;
  let change = vec![BranchChange::Create {
    name: branch_name.to_owned(),
    from: root,
    version: 0,
    work: None,
  }];
  let mv = [(Target::Created(branch_name.to_owned()), Some(head))];
  on_state(|state| {
    crate::repository::push::push_sealed(
      state,
      (&owner(), repository),
      (change, None),
      EntryParts::default(),
      (&mut sealed, &mv),
    )
    .expect("branch appended");
    sealed.abandon(state);
  });
}

/// Pushes a multi-branch repository with separate landed packs and lets go all landed pack
/// windows, returning `(repository, window_ids)` so callers can observe `derive_behind`
/// read-through and release-on-park behavior.
async fn setup_away_multi_branch_repo(name: &str) -> (RepositoryId, Vec<slates_vcs::ContentId>) {
  let (repository, green) = super::paths::tests::git_made(name).await;
  let root = crate::verbs::to_db_volume(green);
  let window = on_state(|state| {
    state
      .vcs_stores
      .content()
      .map_or(1 << 18, slates_vcs::ContentStore::window)
  });
  let big_a: Vec<u8> = (0..window + 128)
    .map(|i| u8::try_from(i % 251).unwrap())
    .collect();
  let (objs_a, head_a) = commit_of(&[(b"a".to_vec(), big_a)], &[], FIRST_DATE);
  push_through_awaited(
    (repository, root),
    &objs_a,
    (None, head_a, tree_of(&objs_a)),
  )
  .await;
  // Shape: 4 extra branches in separate landed packs guarantee multiple away bring-backs.
  for idx in 0_u64..4 {
    let payload: Vec<u8> = (0..window + 128)
      .map(|i| u8::try_from((i + usize::try_from(idx).unwrap() * 13 + 7) % 241).unwrap())
      .collect();
    let file = format!("f{idx}").into_bytes();
    let (objs, head) = commit_of(&[(file, payload)], &[], FIRST_DATE + 10 + idx);
    push_branch_off_root((repository, root), &format!("topic-{idx}"), &objs, head).await;
  }

  let windows = on_state(|state| {
    let here = state.shard;
    let packs: Vec<(slates_vcs::ContentId, u64)> = state
      .vcs_stores
      .git_ref(repository)
      .map(|(_, store)| store.repository.packs().collect())
      .unwrap_or_default();
    let mut ids = Vec::new();
    for (pack, len) in &packs {
      super::let_go_landed_pack_among(state, pack, &[here]);
      if let Some(content) = state.vcs_stores.content() {
        let w = u64::try_from(content.window()).unwrap_or(1).max(1);
        for idx in 0..len.div_ceil(w) {
          if let Some((wid, _, _)) = content.window_holding(pack, *len, idx * w) {
            ids.push(wid);
          }
        }
      }
    }
    ids
  });
  (repository, windows)
}

/// W4-B F3 (`never-trade-functionality`): `derive_behind` must drop its `Reading` pin, release its
/// `BroughtBack` pack windows (`WRITE_PATH_LET_GO`), and release idle `reading.recent` before
/// parking behind a live `GitGeneration` fork, then resume cleanly once the fork drops.
#[test]
fn t_w4b_f3_derive_behind_releases_windows_before_parking() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repository, windows) = setup_away_multi_branch_repo("f3-release-on-park").await;
      assert!(!windows.is_empty());
      let all_away_before = on_state(|state| {
        state
          .vcs_stores
          .content()
          .is_some_and(|c| windows.iter().all(|w| c.is_away(w)))
      });
      assert!(all_away_before, "pack windows must start away");
      let (brought_before, let_go_before, deferred_before) = on_state(|state| {
        let b = counter_of(state, super::read_through::BROUGHT_BACK);
        let l = counter_of(state, super::read_through::WRITE_PATH_LET_GO);
        let d = counter_of(state, super::git_derive::BEHIND_DEFERRED);
        super::git_derive::derive_behind(state, repository);
        (b, l, d)
      });
      // Wait for at least one window bring-back while other packs remain away, then hold fork.
      let brought_one = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::read_through::BROUGHT_BACK) > brought_before
      })
      .await;
      let fork =
        on_state(|state| super::upload::hold_in(state, repository, &owner()).expect("fork"));
      let parked = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::git_derive::BEHIND_DEFERRED) > deferred_before
      })
      .await;
      let while_parked = on_state(|state| {
        let resident = state.vcs_stores.content().map_or(usize::MAX, |c| {
          windows.iter().filter(|w| !c.is_away(w)).count()
        });
        (
          resident,
          counter_of(state, super::read_through::WRITE_PATH_LET_GO).saturating_sub(let_go_before),
          counter_of(state, super::git_derive::BEHIND_DEFERRED).saturating_sub(deferred_before),
          super::git_derive::behind_and_under_way(state, repository).0,
        )
      });
      drop(fork);
      let finished = poll_until(std::time::Duration::from_secs(5), |state| {
        !super::git_derive::behind_and_under_way(state, repository).0
      })
      .await;
      let due_after = on_state(|state| has_derivations_due(state, repository));
      (brought_one, parked, while_parked, finished, due_after)
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (
    brought_one,
    parked,
    (resident_while_parked, let_go_moved, deferred_moved, behind_while_parked),
    finished,
    due_after,
  ) = seen;
  assert!(brought_one && parked && finished);
  assert!(
    deferred_moved >= 1 && behind_while_parked,
    "non-vacuity: derive_behind must actually park mid-derivation after bringing back a window"
  );
  assert_eq!(
    resident_while_parked, 0,
    "all brought-back windows must be released before parking (zero resident)"
  );
  assert!(
    let_go_moved >= 1,
    "WRITE_PATH_LET_GO non-vacuity counter must move BEFORE derive_behind ends"
  );
  assert!(!due_after, "derive_behind must finish after fork drops");
}

/// W11-A (`tests-assert-behaviour`, `event-driven`, `data-structures-first`): verifies
/// `ForegroundTurn` and `WaiterRegistration` are `!Send + !Sync`, nested RAII counts drop cleanly
/// on early `Err` return, `wait_idle` invokes `on_park` once on first `Poll::Pending` (not again on
/// spurious re-polls), and cancelled `wait_idle` futures leak zero wakers.
#[test]
fn t_w11a_foreground_gate_error_cancel_drops_and_waiter_cleanup() {
  use core::cell::Cell;
  use core::future::Future;
  use core::task::{Context, Poll, Waker};

  // Compile-time `!Send + !Sync` checks matching `vcs_http/hg_cache.rs`: moving either guard
  // across threads would corrupt thread-local `GATE` counts/waiters.
  trait AmbiguousIfSend<A> {
    fn check_not_send() {}
  }
  impl<T: ?Sized> AmbiguousIfSend<()> for T {}
  struct IfSend;
  impl<T: Send + ?Sized> AmbiguousIfSend<IfSend> for T {}
  <super::foreground_gate::ForegroundTurn as AmbiguousIfSend<_>>::check_not_send();
  <super::foreground_gate::WaiterRegistration as AmbiguousIfSend<_>>::check_not_send();

  trait AmbiguousIfSync<A> {
    fn check_not_sync() {}
  }
  impl<T: ?Sized> AmbiguousIfSync<()> for T {}
  struct IfSync;
  impl<T: Sync + ?Sized> AmbiguousIfSync<IfSync> for T {}
  <super::foreground_gate::ForegroundTurn as AmbiguousIfSync<_>>::check_not_sync();
  <super::foreground_gate::WaiterRegistration as AmbiguousIfSync<_>>::check_not_sync();

  fn nested_error_turn() -> Result<u64, u64> {
    let _g2 = super::foreground_turn();
    Err(super::foreground_gate::active_count())
  }

  let initial = (
    super::foreground_gate::active_count(),
    super::foreground_gate::waiter_count(),
  );
  let g1 = super::foreground_turn();
  let after_g1 = super::foreground_gate::active_count();
  let err_active = nested_error_turn();
  let after_err = super::foreground_gate::active_count();

  // Poll `wait_idle` twice while `g1` is held so `on_park` fires once on first `Poll::Pending`,
  // then cancel (drop) the future and assert the waiter slot is reclaimed with zero leaks.
  let park_calls = Cell::new(0_u64);
  let mut parked = Box::pin(super::foreground_gate::wait_idle(|| {
    park_calls.set(park_calls.get().saturating_add(1));
  }));
  let mut cx = Context::from_waker(Waker::noop());
  let polled_first = parked.as_mut().poll(&mut cx);
  let parks_after_first = park_calls.get();
  let polled_second = parked.as_mut().poll(&mut cx);
  let parks_after_second = park_calls.get();
  let waiters_parked = super::foreground_gate::waiter_count();
  drop(parked);
  let waiters_cancelled = super::foreground_gate::waiter_count();
  drop(g1);
  assert_eq!(
    (
      initial,
      after_g1,
      err_active,
      after_err,
      polled_first,
      parks_after_first,
      polled_second,
      parks_after_second,
      waiters_parked,
      waiters_cancelled,
      super::foreground_gate::active_count(),
      super::foreground_gate::waiter_count(),
    ),
    (
      (0, 0),
      1,
      Err(2),
      1,
      Poll::Pending,
      1,
      Poll::Pending,
      1,
      1,
      0,
      0,
      0,
    )
  );
}

/// Seeds four uncompacted runs on Mercurial repository `id` so `index_upkeep::looked_up` starts a
/// merge task.
fn seed_four_hg_runs(state: &mut ShardState, id: RepositoryId) {
  let room = state.store.admittable();
  super::within_budget(state, room, |stores| {
    let (content, store) = stores.mercurial(id).expect("hg store");
    let index = store.index.rows();
    for batch in 0..4u8 {
      for at in 0..64u8 {
        index
          .insert(
            content,
            slates_vcs::NewRow {
              key: &[b'Z', batch, at],
              contents: &[],
              payload: &[7; 512],
            },
          )
          .unwrap();
      }
      index.seal_all(content).unwrap();
    }
  });
}

/// W11-A (`tests-assert-behaviour`, `event-driven`, `observable-by-default`): verifies
/// `index_upkeep::drive` parks event-driven while any shard `ForegroundTurn` is active (taking zero
/// merge steps and incrementing `DEFERRED` immediately ON PARK while the foreground turn is still
/// held), then wakes immediately when the turn drops and compacts to 1 run without double-counting.
#[test]
fn t_w11a_index_upkeep_drive_parks_on_foreground_turn_and_wakes_on_drop() {
  use slates_ipc::protocol::{ObjectFormat as WireFormat, VcsTool};

  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (id, _) = crate::test_store::created(
        &owner(),
        (
          "fg-upkeep",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await;
      let (steps_before, merged_before, deferred_before) = on_state(|state| {
        seed_four_hg_runs(state, id);
        (
          counter_of(state, super::index_upkeep::STEPS),
          counter_of(state, super::index_upkeep::MERGED),
          counter_of(state, super::index_upkeep::DEFERRED),
        )
      });

      let fg = super::foreground_turn();
      on_state(|state| super::index_upkeep::looked_up(state, id, 1_000));
      yield_turns(16).await;
      let while_active = on_state(|state| {
        (
          counter_of(state, super::index_upkeep::STEPS).saturating_sub(steps_before),
          counter_of(state, super::index_upkeep::MERGED).saturating_sub(merged_before),
          counter_of(state, super::index_upkeep::DEFERRED).saturating_sub(deferred_before),
          super::foreground_gate::waiter_count(),
        )
      });
      drop(fg);

      let finished = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::index_upkeep::MERGED) > merged_before
      })
      .await;
      let after = on_state(|state| {
        let runs = state
          .vcs_stores
          .mercurial(id)
          .map_or(usize::MAX, |(_, store)| {
            store.index.rows().run_tables().len()
          });
        (
          counter_of(state, super::index_upkeep::DEFERRED).saturating_sub(deferred_before),
          counter_of(state, super::index_upkeep::MERGED).saturating_sub(merged_before),
          runs,
          super::foreground_gate::waiter_count(),
        )
      });
      (while_active, finished, after)
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (
    (steps_active, merged_active, deferred_active, waiters_active),
    finished,
    (deferred_after, merged, runs, waiters_after),
  ) = seen;
  assert_eq!(
    (steps_active, merged_active),
    (0, 0),
    "index_upkeep::drive must take zero steps while a foreground turn is active"
  );
  assert!(
    deferred_active >= 1,
    "DEFERRED must increment ON PARK while the foreground turn is still held"
  );
  assert!(
    waiters_active >= 1,
    "non-vacuity: index_upkeep::drive must be parked in foreground_gate"
  );
  assert!(
    finished,
    "dropping foreground turn must wake index_upkeep::drive"
  );
  assert_eq!(
    deferred_after, deferred_active,
    "waking from foreground_gate must not double-count DEFERRED"
  );
  assert_eq!((merged, runs, waiters_after), (1, 1, 0));
}

/// W11-A (`tests-assert-behaviour`, `event-driven`): verifies (1) `git_derive::derive_behind` on
/// repo A parks event-driven while an active `ForegroundTurn` runs on the shard (zero turns stolen
/// across repos) and wakes immediately when the turn drops; (2) foreground
/// `git_derive::derive_for_read` is NEVER blocked by an active `ForegroundTurn`.
#[test]
fn t_w11a_derive_behind_parks_on_sibling_foreground_and_derive_for_read_never_blocks() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (repo_a, _) = make_repo_with_derivation_due("fg-derive-a").await;
      let (repo_b, _) = make_repo_with_derivation_due("fg-derive-b").await;
      let active_turn = super::foreground_turn();
      let deferred_before = on_state(|state| {
        let before = counter_of(state, super::git_derive::BEHIND_DEFERRED);
        super::git_derive::derive_behind(state, repo_a);
        before
      });
      let parked = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::git_derive::BEHIND_DEFERRED) > deferred_before
      })
      .await;
      yield_turns(16).await;
      let while_sibling_active = on_state(|state| {
        (
          super::git_derive::behind_and_under_way(state, repo_a).0,
          has_derivations_due(state, repo_a),
          state.vcs_stores.git_forks.contains_key(&repo_a),
        )
      });
      drop(active_turn);
      let resumed = poll_until(std::time::Duration::from_secs(5), |state| {
        !super::git_derive::behind_and_under_way(state, repo_a).0
      })
      .await;
      let due_a_after = on_state(|state| has_derivations_due(state, repo_a));

      // Foreground `derive_for_read` must run to completion even while a `ForegroundTurn` is held.
      let fg = super::foreground_turn();
      super::git_derive::derive_for_read(repo_b).await;
      let fg_still_active = super::foreground_active();
      let due_b_after = on_state(|state| has_derivations_due(state, repo_b));
      drop(fg);

      (
        parked,
        while_sibling_active,
        resumed,
        due_a_after,
        fg_still_active,
        due_b_after,
        super::foreground_gate::waiter_count(),
      )
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (
    parked,
    (behind_alive, due_while_active, repo_a_has_fork),
    resumed,
    due_a_after,
    fg_still_active,
    due_b_after,
    waiters_after,
  ) = seen;
  assert!(parked && resumed);
  assert!(
    !repo_a_has_fork,
    "non-vacuity: repo A had no git_fork; deferral came from the active foreground turn"
  );
  assert_eq!((behind_alive, due_while_active), (true, true));
  assert!(
    !due_a_after,
    "repo A must finish deriving once active foreground turn drops"
  );
  assert!(
    fg_still_active,
    "foreground turn stayed held during derive_for_read"
  );
  assert!(
    !due_b_after,
    "derive_for_read must never block on ForegroundGate"
  );
  assert_eq!(waiters_after, 0);
}

/// W11-A R1 (`fail-safely`, `tests-assert-behaviour`): proves holding idle session/stream-lifetime
/// structs (`GitPush`, `SealedPush`, `GitGeneration`, `hg_view::Generation`) keeps
/// `foreground_gate::active_count() == 0` and NEVER starves `git_derive::derive_behind` or
/// `index_upkeep::drive` on sibling repositories on the same shard.
#[test]
fn t_w11a_idle_session_and_generation_structs_do_not_starve_sibling_background_work() {
  use slates_ipc::protocol::{ObjectFormat as WireFormat, VcsTool};

  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let (idle_git, _) = make_repo_with_derivation_due("idle-git-holder").await;
      let (sibling_git, _) = make_repo_with_derivation_due("sibling-git-derive").await;
      let (idle_hg, _) = crate::test_store::created(
        &owner(),
        (
          "idle-hg-holder",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await;
      let (sibling_hg, _) = crate::test_store::created(
        &owner(),
        (
          "sibling-hg-upkeep",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await;

      let (idle_push, idle_sealed, idle_git_gen, idle_hg_gen, merged_before) = on_state(|state| {
        seed_four_hg_runs(state, sibling_hg);
        let push = GitPush::begin(&state.vcs_stores, idle_git).expect("idle GitPush");
        let sealed = GitPush::begin(&state.vcs_stores, idle_git)
          .expect("push to seal")
          .seal(state)
          .expect("idle SealedPush");
        let git_gen =
          super::upload::hold_in(state, idle_git, &owner()).expect("idle GitGeneration");
        let mut hg_room = slates_hg::Admission::new(state.store.admittable());
        let hg_gen =
          super::hg_view::hold_in(state, idle_hg, &mut hg_room).expect("idle hg Generation");
        let merged = counter_of(state, super::index_upkeep::MERGED);
        (push, sealed, git_gen, hg_gen, merged)
      });

      let active_while_idle = super::foreground_gate::active_count();
      on_state(|state| {
        super::git_derive::derive_behind(state, sibling_git);
        super::index_upkeep::looked_up(state, sibling_hg, 1_000);
      });

      let derive_done = poll_until(std::time::Duration::from_secs(5), |state| {
        !has_derivations_due(state, sibling_git)
      })
      .await;
      let upkeep_done = poll_until(std::time::Duration::from_secs(5), |state| {
        counter_of(state, super::index_upkeep::MERGED) > merged_before
      })
      .await;

      let runs_after = on_state(|state| {
        idle_push.abandon(state);
        idle_sealed.abandon(state);
        idle_hg_gen.give_back(state);
        state
          .vcs_stores
          .mercurial(sibling_hg)
          .map_or(usize::MAX, |(_, store)| {
            store.index.rows().run_tables().len()
          })
      });
      drop(idle_git_gen);

      (
        active_while_idle,
        derive_done,
        upkeep_done,
        runs_after,
        super::foreground_gate::active_count(),
        super::foreground_gate::waiter_count(),
      )
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  let (active_while_idle, derive_done, upkeep_done, runs_after, active_after, waiters_after) = seen;
  assert_eq!(
    active_while_idle, 0,
    "idle GitPush, SealedPush, GitGeneration, and hg_view::Generation must not pin foreground_gate"
  );
  assert!(
    derive_done,
    "sibling git_derive::derive_behind must finish while session/generation structs sit idle"
  );
  assert!(
    upkeep_done && runs_after == 1,
    "sibling index_upkeep::drive must compact while session/generation structs sit idle"
  );
  assert_eq!((active_after, waiters_after), (0, 0));
}
