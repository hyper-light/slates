//! Tests of the served view over an index (A-680 part 1). The golden: the two repositories stock 7.2 kept one history's
//! state in (`fixtures/state`), each imported from its store and viewed at its imported phase roots and bookmarks, held
//! to what stock 7.2's `served` filter serves of them (`fixtures/state/make-served-fixtures.sh`): the changesets, why
//! each other one is left out, and the answers `heads`, `branchmap` and `listkeys` give; and so `divergent`, a
//! divergent bookmark as stock 7.2 makes one (A-690), and `amended-root`, a draft root hidden by its amend (A-691). A
//! clone over the view, every text lent once and hashing to its node; texts longer than a window copied within the
//! room. The model: 7.2's filter stated literally (whole ancestor sets for the phases, `_revealancestors` with its
//! stack) on generated histories with phase roots of every phase, markers, prunes and bookmarks. And the refusals.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use slates_vcs::{ContentId, ContentStore};

use super::super::getbundle::{Store, changegroup};
use super::super::tests::{node_for, room};
use super::super::{Refusal, Repository, Rev, discovery, pull};
use super::{Census, Indexed, LeftOut, Lends, State};
use crate::changegroup::{Changegroup, Version};
use crate::filerev::MARKER;
use crate::fixtures::state;
use crate::import::{FileRefused, Imported, RepositoryFiles, import};
use crate::index::{HgIndex, Log, NewChangeset, NewRevision};
use crate::lines::lines;
use crate::obsmarkers::{self, Date, Format, Marker, Metadata};
use crate::phases::{Phase, PhaseHead};
use crate::{Admission, NULL_NODE, Node, PastAdmission, delta, node};
use proptest::prelude::*;

#[cfg(test)]
#[path = "rendered_tests.rs"]
mod rendered;

/// The window the tests' stores are made with: room for a few rows a table, and longer than every fixture's text.
const WINDOW: usize = 1 << 12;
/// Shape: a fetch's texts asked a want with no step bound but the room's, past every fixture's texts
/// ([`Store::text_bytes_a_step`]); the step's own test sets one.
const UNSTEPPED: crate::render::StepCopy = crate::render::StepCopy {
  bytes: u64::MAX,
  line: super::super::tests::TEST_LINE,
  row: 0,
  clock: None,
};

/// A store with room for every history the tests make, many times over.
fn store() -> ContentStore {
  ContentStore::new(1 << 24, WINDOW).unwrap()
}

/// A node's lower-case hexadecimal.
fn hex(node: &[u8]) -> String {
  node.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A repository's `.hg` in memory: each file's names under `.hg` joined by `/`, and its bytes.
struct Dot(BTreeMap<Vec<u8>, Vec<u8>>);

/// The host refusal an in-memory `.hg` never makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Never {}

impl RepositoryFiles for Dot {
  type Refused = Never;

  fn len(&mut self, path: &[&[u8]]) -> Result<Option<u64>, FileRefused<Never>> {
    let len = |bytes: &Vec<u8>| u64::try_from(bytes.len()).unwrap();
    Ok(self.0.get(&path.join(&b'/')).map(len))
  }

  fn read(
    &mut self,
    path: &[&[u8]],
    offset: u64,
    len: u64,
    room: &mut Admission,
  ) -> Result<Option<Vec<u8>>, FileRefused<Never>> {
    let Some(bytes) = self.0.get(&path.join(&b'/')) else {
      return Ok(None);
    };
    let at = |value: u64| usize::try_from(value).unwrap().min(bytes.len());
    let range = &bytes[at(offset)..at(offset.saturating_add(len))];
    room
      .charge(crate::read::to_u64(range.len()))
      .map_err(FileRefused::PastAdmission)?;
    Ok(Some(range.to_vec()))
  }
}

/// One of `fixtures/state`'s repositories as 7.2 kept it: its `.hg/requires`, its store, and its `.hg/bookmarks` where
/// it keeps them there.
fn dot(name: &str) -> Dot {
  let mut files = BTreeMap::new();
  let requires = state::file(&format!("{name}-hg-requires.txt"));
  files.insert(b"requires".to_vec(), requires.to_vec());
  if let Some(bookmarks) = state::find(&format!("{name}-bookmarks")) {
    files.insert(b"bookmarks".to_vec(), bookmarks.to_vec());
  }
  for line in lines(state::file(&format!("{name}-files.txt"))) {
    let file = core::str::from_utf8(line).unwrap();
    let bytes = state::file(&format!("{name}/{file}"));
    files.insert(format!("store/{file}").into_bytes(), bytes.to_vec());
  }
  Dot(files)
}

/// One of `fixtures/state`'s repositories imported into a new index, and the store holding its contents.
fn imported(name: &str) -> (Imported, ContentStore) {
  let mut store = store();
  let imported = import(&mut dot(name), &mut store, Admission::new(1 << 24)).unwrap();
  (imported, store)
}

/// The register's state an import answers: its phase roots and bookmarks, publishing off as 7.2 kept it.
fn state_of(imported: &Imported) -> State<'_> {
  State {
    roots: &imported.phase_roots,
    bookmarks: &imported.bookmarks,
    publishing: false,
    markers: &[],
  }
}

/// The lines of a fixture of `fixtures/state`.
fn listed(name: &str) -> Vec<String> {
  lines(state::file(name))
    .map(|line| String::from_utf8(line.to_vec()).unwrap())
    .collect()
}

/// An answer written by `answer` with all the room it needs.
fn answered(answer: impl FnOnce(&mut Admission, &mut Vec<u8>) -> Result<(), Refusal>) -> String {
  let mut out = Vec::new();
  answer(&mut room(), &mut out).unwrap();
  String::from_utf8(out).unwrap()
}

/// `listkeys`' lines for a fixture's `{key} {value}` lines: each key, a tab and its value.
fn listkeys_of(name: &str) -> String {
  let entries: Vec<String> = listed(name)
    .iter()
    .map(|line| line.replacen(' ', "\t", 1))
    .collect();
  entries.join("\n")
}

/// Holds the view of `name` to 7.2's `served` changesets: each in order with its phase, and its parents the view's
/// numbers of the changelog's parents.
fn check_served(name: &str, view: &Indexed<'_>, imported: &Imported, store: &ContentStore) {
  let served: Vec<String> = (0..view.count())
    .map(|rev| {
      let node = view.node(rev).unwrap();
      format!("{} {}", hex(&node), view.phase(rev).name())
    })
    .collect();
  assert_eq!(served, listed(&format!("{name}-served.txt")), "{name}");
  for rev in 0..view.count() {
    let row = imported
      .index
      .changeset(
        store,
        imported
          .index
          .rev(store, Log::Changelog, &view.node(rev).unwrap())
          .unwrap(),
      )
      .unwrap();
    let parent_node =
      |parent: Option<Rev>| parent.map_or(NULL_NODE, |parent| view.node(parent).unwrap());
    let changelog_node = |parent: u32| {
      imported
        .index
        .changeset(store, parent)
        .map_or(NULL_NODE, |row| row.node)
    };
    let [p1, p2] = view.parents(rev);
    assert_eq!(
      [parent_node(p1), parent_node(p2)],
      [changelog_node(row.p1), changelog_node(row.p2)],
      "{name} {rev}"
    );
    assert!(p1.is_none_or(|p1| p1 < rev) && p2.is_none_or(|p2| p2 < rev));
  }
}

/// Holds what the view of `name` leaves out to 7.2's listing: every changeset the changelog holds and the view does
/// not serve, in order, with why.
fn check_left_out(name: &str, view: &Indexed<'_>, imported: &Imported, store: &ContentStore) {
  let changelog = imported.index.len(store, Log::Changelog);
  let mut left = Vec::new();
  for rev in 0..changelog {
    let node = imported.index.changeset(store, rev).unwrap().node;
    match (view.rev(&node), view.left_out(&node)) {
      (Some(_), None) => {}
      (None, Some(LeftOut::Hidden)) => left.push(format!("{} hidden", hex(&node))),
      (None, Some(LeftOut::Secret)) => left.push(format!("{} secret", hex(&node))),
      unexpected => panic!("{name} {rev}: {unexpected:?}"),
    }
  }
  assert_eq!(left, listed(&format!("{name}-unserved.txt")), "{name}");
}

/// Holds the answers over the view of `name` to 7.2's, byte for byte: `heads`, `branchmap`, and `listkeys` of
/// `bookmarks` and `phases`.
fn check_answers(name: &str, view: &Indexed<'_>) {
  let heads = answered(|room, out| discovery::heads(view, room, out));
  let expected = format!(
    "{}\n",
    listed(&format!("{name}-served-heads.txt")).join(" ")
  );
  assert_eq!(heads, expected, "{name} heads");
  let branchmap = answered(|room, out| discovery::branchmap(view, room, out));
  let expected = listed(&format!("{name}-served-branchmap.txt")).join("\n");
  assert_eq!(branchmap, expected, "{name} branchmap");
  for namespace in ["bookmarks", "phases"] {
    let keys = answered(|room, out| pull::listkeys(view, namespace.as_bytes(), room, out));
    let expected = listkeys_of(&format!("{name}-served-{namespace}.txt"));
    assert_eq!(keys, expected, "{name} {namespace}");
  }
}

/// A-680 part 1 (golden): do serve the two repositories stock 7.2 kept one history's state in (`fixtures/state`: a
/// public root, a draft line, a draft amended so a marker hides it, a secret changeset, a bookmark on each of three
/// changesets, the secret one's among them, and a prune of a node never held), each imported from its store and viewed
/// at its imported phase roots and bookmarks. Expect what stock 7.2's `served` filter serves of each
/// (`make-served-fixtures.sh`): its three changesets in order with their phases and parents, the amended one left out
/// as hidden and the secret one as secret, and `heads`, `branchmap` and `listkeys` of `bookmarks` (the secret
/// changeset's bookmark not among them) and `phases`, each byte for byte; one hidden and one secret counted, nothing
/// pinned, revealed or dropped.
#[test]
fn the_states_repositories_are_served_as_7_2_serves_them() {
  for name in ["states", "states-store"] {
    let (imported, store) = imported(name);
    let view = Indexed::new(
      &imported.index,
      &store,
      state_of(&imported),
      (UNSTEPPED, &mut room()),
    )
    .unwrap();
    check_served(name, &view, &imported, &store);
    check_left_out(name, &view, &imported, &store);
    check_answers(name, &view);
    let census = Census {
      hidden: 1,
      secret: 1,
      ..Census::default()
    };
    assert_eq!(view.census(), census, "{name}");
  }
}

/// Bookmarks as `{name} {node}` lines, sorted, as the fixtures list them.
fn bookmark_lines<'a>(marks: impl Iterator<Item = (&'a [u8], Node)>) -> Vec<String> {
  let mut lines: Vec<String> = marks
    .map(|(name, node)| format!("{} {}", String::from_utf8_lossy(name), hex(&node)))
    .collect();
  lines.sort();
  lines
}

/// A-690 (golden): do serve `divergent`, which stock 7.2 made as a divergent bookmark is made (`feature` moved in a
/// clone and here, the clone pulled back, so 7.2 keeps the clone's as `feature@1`; and `@` on the root), imported from
/// its store and viewed at its imported phase roots and bookmarks. Expect the view to hold all three bookmarks, and to
/// serve what stock 7.2's `served` filter serves of it (`make-served-fixtures.sh`): its three changesets, none left out,
/// and `heads`, `branchmap` and `listkeys` of `bookmarks` and `phases` byte for byte, `bookmarks` holding `@` and
/// `feature` alone (`listbinbookmarks` leaves out a name `isdivergent` holds, an `@` not as its last byte, and keeps `@`,
/// whose `@` is its last byte); and the bookmarks a `getbundle`'s `bookmarks` part carries the same two.
#[test]
fn a_divergent_bookmark_is_served_as_7_2_serves_it() {
  let name = "divergent";
  let (imported, store) = imported(name);
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap();
  assert_eq!(
    bookmark_lines(view.bookmarks()),
    listed("divergent-bookmarks.txt")
  );
  check_served(name, &view, &imported, &store);
  check_left_out(name, &view, &imported, &store);
  check_answers(name, &view);
  let carried = pull::bookmark_entries(&view, &mut room()).unwrap();
  assert_eq!(
    bookmark_lines(
      carried
        .iter()
        .filter_map(|mark| Some((mark.name, mark.node?)))
    ),
    listed("divergent-served-bookmarks.txt")
  );
  assert_eq!(view.census(), Census::default());
}

/// A-691 (golden): do serve `amended-root`, which stock 7.2 made with a draft root amended under evolution (the old
/// changeset hidden by the marker, and both kept among the draft roots 7.2 stores) and another draft made secret
/// afterwards, imported from its store and viewed at its imported phase roots. Expect what stock 7.2's `served` filter
/// serves of it (`make-served-fixtures.sh`): the public root and the amended draft, the old draft left out as hidden
/// and the secret one as secret, and `heads`, `branchmap` and `listkeys` of `bookmarks` and `phases` byte for byte,
/// `phases` listing the hidden draft root beside the amended one, since 7.2's `listphases` reads the stored draft
/// roots from the unfiltered changelog (`phases.py` 1049-1058).
#[test]
fn a_hidden_draft_root_is_listed_as_7_2_lists_it() {
  let name = "amended-root";
  let (imported, store) = imported(name);
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap();
  check_served(name, &view, &imported, &store);
  check_left_out(name, &view, &imported, &store);
  check_answers(name, &view);
  let census = Census {
    hidden: 1,
    secret: 1,
    ..Census::default()
  };
  assert_eq!(view.census(), census);
}

/// The full texts of a group of a decoded changegroup, each delta applied against the base it
/// names (from `held` or already emitted earlier in this group) and checked against its node.
fn texts_of_over(
  changegroup: &Changegroup<'_>,
  revisions: &core::ops::Range<usize>,
  held: &BTreeMap<Node, Vec<u8>>,
) -> Vec<(Node, Vec<u8>)> {
  let mut known: BTreeMap<Node, Vec<u8>> = held.clone();
  changegroup
    .group(revisions)
    .iter()
    .map(|revision| {
      let base: &[u8] = if revision.base == NULL_NODE {
        &[]
      } else {
        known
          .get(&revision.base)
          .expect("delta base must be held common or sent earlier in this group")
          .as_slice()
      };
      let text = delta::apply(base, revision.data, &mut room()).unwrap();
      assert_eq!(
        node::compute(&revision.p1, &revision.p2, &text),
        Ok(revision.node)
      );
      known.insert(revision.node, text.clone());
      (revision.node, text)
    })
    .collect()
}

/// The full texts of a group of a decoded changegroup with no prior client-held revisions, each
/// held to its node.
fn texts_of(
  changegroup: &Changegroup<'_>,
  revisions: &core::ops::Range<usize>,
) -> Vec<(Node, Vec<u8>)> {
  texts_of_over(changegroup, revisions, &BTreeMap::new())
}

/// A-680 part 1: do pack the changesets a clone of `states` asks for over its served view, its store's window longer
/// than every text. Expect exactly the three served changesets, their three manifests and the file revisions they name
/// (`a`, `b`, and `c` as amended: neither the hidden changeset's `c` nor the secret one's `d`), every text hashing to
/// its node; the two markers lent when the view was made, each changeset's text lent once, each manifest lent while
/// planning (rebuilding the one manifest kept as a delta once), and emitted in place (the delta manifest lent in place
/// via `Named::manifest_resident_delta` without rebuilding its text a second time).
#[test]
fn a_clone_over_the_view_carries_its_changesets_each_text_lent_in_place() {
  let (imported, store) = imported("states");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap()
  .answering_from_its_texts();
  assert_eq!(
    view.lends(),
    Lends {
      in_place: 2,
      copied: 0,
      rebuilt: 0,
    }
  );
  let outgoing = pull::outgoing(&view, b"", b"", &mut room()).unwrap();
  assert_eq!(outgoing.missing.iter().collect::<Vec<_>>(), [0, 1, 2]);
  let packed = changegroup(&view, &outgoing, Version::V03, &mut room()).unwrap();
  let packed = Changegroup::decode(&packed, Version::V03, &mut room()).unwrap();
  let changesets: Vec<Node> = texts_of(&packed, &packed.changelog)
    .into_iter()
    .map(|(node, _)| node)
    .collect();
  let served: Vec<Node> = (0..view.count())
    .map(|rev| view.node(rev).unwrap())
    .collect();
  assert_eq!(changesets, served);
  assert_eq!(texts_of(&packed, &packed.manifests).len(), 3);
  let files: Vec<(&[u8], Vec<Vec<u8>>)> = packed
    .files
    .iter()
    .map(|group| {
      let texts = texts_of(&packed, &group.revisions);
      (
        group.name,
        texts.into_iter().map(|(_, text)| text).collect(),
      )
    })
    .collect();
  let expected: [(&[u8], Vec<Vec<u8>>); 3] = [
    (b"a", vec![b"a\n".to_vec()]),
    (b"b", vec![b"b\n".to_vec()]),
    (b"c", vec![b"c amended\n".to_vec()]),
  ];
  assert_eq!(files, expected);
  // Each changeset's text is lent once; manifests are lent while planning (rebuilding the one
  // delta-stored manifest once) and emitted in place (`Named::manifest_resident_delta` lends the
  // stored delta in place instead of copying and rebuilding fulltext a second time).
  assert_eq!(
    view.lends(),
    Lends {
      in_place: 13,
      copied: 1,
      rebuilt: 1,
    }
  );
}

/// The bytes of a text `len` long, every byte its offset's low bits, so no two windows of it are alike.
fn long_text(len: usize, salt: u8) -> Vec<u8> {
  (0..len)
    .map(|at| u8::try_from(at % 251).unwrap() ^ salt)
    .collect()
}

/// The index and store [`texts_longer_than_a_window_are_copied_within_the_room`] lends from: a changeset text of
/// 10,000 bytes (node 1), a manifest text of 8,200 (node 2), a file revision of `f` with a metadata block (node 3) and a
/// short one of `g` without (node 4); with the changeset's, the manifest's and the framed file's texts.
fn long_texts_indexed() -> (HgIndex, ContentStore, [Vec<u8>; 3]) {
  let mut store = store();
  let mut index = HgIndex::new();
  let changeset = long_text(10_000, 1);
  let manifest = long_text(8_200, 2);
  let (block, bytes) = (b"copy: a\ncopyrev: 0\n".to_vec(), long_text(5_000, 3));
  let framed = [MARKER, &block, MARKER, &bytes].concat();
  let len = |text: &[u8]| u64::try_from(text.len()).unwrap();
  let (node, manifest_node, f_node, g_node) = ([1; 20], [2; 20], [3; 20], [4; 20]);
  let text = store.put_object(&changeset).unwrap();
  let new = NewChangeset {
    node,
    p1: NULL_NODE,
    p2: NULL_NODE,
    flags: 0,
    len: len(&changeset),
    text,
    manifest: manifest_node,
    closed: false,
    branch: b"default",
  };
  index.append_changesets(&mut store, &[new]).unwrap();
  let revision = |store: &mut ContentStore, node: Node, bytes: &[u8], block: Option<&[u8]>| {
    let total = block.map_or(len(bytes), |block| {
      len(block) + len(bytes) + 2 * len(MARKER)
    });
    NewRevision {
      node,
      p1: NULL_NODE,
      p2: NULL_NODE,
      link: [1; 20],
      flags: 0,
      len: total,
      bytes: store.put_object(bytes).unwrap(),
      block: block.map(|block| store.put(block).unwrap()),
    }
  };
  let logs = [
    (
      Log::Manifest,
      revision(&mut store, manifest_node, &manifest[..], None),
    ),
    (
      Log::File(b"f"),
      revision(&mut store, f_node, &bytes[..], Some(&block[..])),
    ),
    (
      Log::File(b"g"),
      revision(&mut store, g_node, &b"g\n"[..], None),
    ),
  ];
  for (log, revision) in logs {
    index
      .append_revisions(&mut store, log, &[revision])
      .unwrap();
  }
  (index, store, [changeset, manifest, framed])
}

/// A-680 part 1: do lend, from a store whose window is 4,096 bytes, a changeset text of 10,000 bytes, a manifest text
/// of 8,200, a file revision with a metadata block (its bytes 5,000 long) and a short one without, first the
/// changeset's with a room a byte short. Expect the short room refused before anything is copied; then the long texts
/// copied exactly, each with its position, parents and link; the file revisions' rows read with no text (A-767 C1: the
/// served view lends no file's whole text, which a fetch reads from the changeset store); and nothing for a node no
/// log holds.
#[test]
fn texts_longer_than_a_window_are_copied_within_the_room() {
  let (node, manifest_node, f_node, g_node) = ([1; 20], [2; 20], [3; 20], [4; 20]);
  let (index, store, [changeset, manifest, _]) = long_texts_indexed();
  let no_state = State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = Indexed::new(&index, &store, no_state, (UNSTEPPED, &mut room())).unwrap();
  let short = view.changeset_text(0, &mut Admission::new(9_999));
  assert_eq!(
    short,
    Err(PastAdmission {
      asked: 10_000,
      left: 9_999
    })
  );
  assert_eq!(view.lends(), Lends::default());
  long_texts_are_copied(&view, [node, manifest_node], [changeset, manifest]);
  file_rows_are_read(&view, [f_node, g_node]);
  assert_eq!(
    view.lends(),
    Lends {
      in_place: 0,
      copied: 2,
      rebuilt: 0,
    }
  );
  assert_eq!(view.file_entry(b"g", &f_node), None);
  assert_eq!(view.manifest(&[9; 20], &mut room()), Ok(None));
}

/// The changeset's and the manifest's long texts of [`long_texts_indexed`] (`nodes` their nodes, `texts` their texts)
/// lent from `view` copied exactly, the manifest's with its position, parents and link.
fn long_texts_are_copied(view: &Indexed<'_>, nodes: [Node; 2], texts: [Vec<u8>; 2]) {
  let [node, manifest_node] = nodes;
  let [changeset, manifest] = texts;
  let lent = view.changeset_text(0, &mut room()).unwrap().unwrap();
  assert!(matches!(&lent, Cow::Owned(text) if *text == changeset));
  let logged = view.manifest(&manifest_node, &mut room()).unwrap().unwrap();
  assert!(matches!(&logged.text, Cow::Owned(text) if *text == manifest));
  assert_eq!(
    (logged.position, logged.parents, logged.link),
    (0, [NULL_NODE; 2], node)
  );
}

/// The file revisions of [`long_texts_indexed`] (`nodes` `f`'s and `g`'s) as `view`'s rows hold them, no text lent.
fn file_rows_are_read(view: &Indexed<'_>, [f_node, g_node]: [Node; 2]) {
  for (path, node) in [(&b"f"[..], f_node), (b"g", g_node)] {
    let entry = view.file_entry(path, &node).unwrap();
    assert_eq!(entry.parents, [NULL_NODE; 2], "{path:?}");
  }
}

/// What a generated changeset is: its parents (earlier revisions), the phase root at it, the marker naming it as a
/// predecessor (a prune, or one with a successor), and whether a bookmark names it.
#[derive(Clone, Copy, Debug)]
struct Made {
  parents: [Option<usize>; 2],
  root: Option<Phase>,
  marker: Option<Obsoleted>,
  bookmark: bool,
}

/// How a generated marker makes its changeset obsolete.
#[derive(Clone, Copy, Debug)]
enum Obsoleted {
  /// A prune: no successor.
  Pruned,
  /// Rewritten as the changeset at this revision.
  By(usize),
}

/// A generated repository: its index and the store holding its contents, its nodes by revision, and the register's
/// state: phase roots and bookmarks.
struct Built {
  index: HgIndex,
  store: ContentStore,
  nodes: Vec<Node>,
  roots: Vec<PhaseHead>,
  bookmarks: Vec<(Vec<u8>, Node)>,
}

/// The payload of one format 1 marker of `predecessor`, with `successors` (whole nodes, or none for a prune).
fn marker_of(predecessor: &Node, successors: &[u8]) -> Vec<u8> {
  let marker = Marker {
    flags: 0,
    predecessor,
    successors,
    parents: None,
    date: Some(Date {
      seconds_bits: 0,
      offset_minutes: 0,
    }),
    metadata: Metadata::Sized {
      sizes: &[],
      bytes: &[],
    },
  };
  let mut payload = Vec::new();
  obsmarkers::encode(Format::V1, &[marker], &mut payload).unwrap();
  payload
}

/// A node no changeset of a generated history has.
const STRANGER: Node = [0x11; 20];

/// The repository of `made`, its markers in revision order; with `strangers`, also a phase root, a prune and a
/// bookmark of a node it never held.
fn build(made: &[Made], strangers: bool) -> Built {
  build_on(made, strangers, &vec![&b"default"[..]; made.len()])
}

/// [`build`], each changeset on its branch of `branches`.
fn build_on(made: &[Made], strangers: bool, branches: &[&[u8]]) -> Built {
  let mut store = store();
  let mut index = HgIndex::new();
  let nodes: Vec<Node> = (0..made.len())
    .map(|rev| node_for(u64::try_from(rev).unwrap() + 7))
    .collect();
  let texts: Vec<Vec<u8>> = (0..made.len())
    .map(|rev| format!("changeset {rev}\n").into_bytes())
    .collect();
  let parent = |parent: Option<usize>| parent.map_or(NULL_NODE, |parent| nodes[parent]);
  let group: Vec<NewChangeset<'_>> = made
    .iter()
    .zip(&texts)
    .enumerate()
    .map(|(rev, (made, text))| NewChangeset {
      node: nodes[rev],
      p1: parent(made.parents[0]),
      p2: parent(made.parents[1]),
      flags: 0,
      len: u64::try_from(text.len()).unwrap(),
      text: store.put(text).unwrap(),
      manifest: NULL_NODE,
      closed: false,
      branch: branches[rev],
    })
    .collect();
  index.append_changesets(&mut store, &group).unwrap();
  let mut markers: Vec<Vec<u8>> = made
    .iter()
    .enumerate()
    .filter_map(|(rev, made)| match made.marker? {
      Obsoleted::Pruned => Some(marker_of(&nodes[rev], &[])),
      Obsoleted::By(successor) => Some(marker_of(&nodes[rev], &nodes[successor])),
    })
    .collect();
  let mut roots: Vec<PhaseHead> = made
    .iter()
    .enumerate()
    .filter_map(|(rev, made)| {
      Some(PhaseHead {
        phase: made.root?,
        node: nodes[rev],
      })
    })
    .collect();
  let mut bookmarks: Vec<(Vec<u8>, Node)> = made
    .iter()
    .enumerate()
    .filter(|(_, made)| made.bookmark)
    .map(|(rev, _)| (format!("mark{rev}").into_bytes(), nodes[rev]))
    .collect();
  if strangers {
    markers.push(marker_of(&STRANGER, &[]));
    roots.push(PhaseHead {
      phase: Phase::Secret,
      node: STRANGER,
    });
    bookmarks.push((b"stranger".to_vec(), STRANGER));
  }
  let ids: Vec<ContentId> = markers
    .iter()
    .map(|marker| store.put(marker).unwrap())
    .collect();
  index.append_markers(&mut store, &ids).unwrap();
  Built {
    index,
    store,
    nodes,
    roots,
    bookmarks,
  }
}

/// What 7.2's filter makes of a changeset: served in a phase, or left out and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
  Served(Phase),
  Left(LeftOut),
}

/// Every revision `rev` descends from, itself included, walked whole.
fn ancestors(made: &[Made], rev: usize) -> BTreeSet<usize> {
  let mut seen = BTreeSet::new();
  let mut stack = vec![rev];
  while let Some(next) = stack.pop() {
    if seen.insert(next) {
      stack.extend(made[next].parents.iter().flatten());
    }
  }
  seen
}

/// 7.2's `served` filter over a generated history, stated literally (`repoview.computeunserved`): each changeset's
/// phase the highest of the roots it descends from (`phases.py`); obsolete, a draft or secret one some marker names
/// (`_computeobsoleteset`); hideable, obsolete or archived or internal (`hideablerevs`); hidden, hideable and not a
/// bookmark's, then every hidden ancestor of a visible changeset that is not public revealed through hidden ones
/// with `_revealancestors`' stack; secret, of phase secret or above. Each changeset's fate, and the census.
fn model(made: &[Made]) -> (Vec<Fate>, Census) {
  let all = 0..made.len();
  let phase = phases(made);
  let obsolete =
    |rev: usize| made[rev].marker.is_some() && matches!(phase[rev], Phase::Draft | Phase::Secret);
  let hideable: BTreeSet<usize> = all
    .clone()
    .filter(|rev| obsolete(*rev) || matches!(phase[*rev], Phase::Archived | Phase::Internal))
    .collect();
  let pinned: BTreeSet<usize> = all.clone().filter(|rev| made[*rev].bookmark).collect();
  let mut hidden: BTreeSet<usize> = hideable.difference(&pinned).copied().collect();
  let before = hidden.clone();
  let mut stack: Vec<usize> = all
    .clone()
    .filter(|rev| phase[*rev] != Phase::Public && !hidden.contains(rev))
    .collect();
  while let Some(rev) = stack.pop() {
    for parent in made[rev].parents.iter().flatten() {
      if hidden.remove(parent) {
        stack.push(*parent);
      }
    }
  }
  let secret = |rev: usize| phase[rev] > Phase::Draft;
  let fates = all
    .clone()
    .map(|rev| match (hidden.contains(&rev), secret(rev)) {
      (true, _) => Fate::Left(LeftOut::Hidden),
      (false, true) => Fate::Left(LeftOut::Secret),
      (false, false) => Fate::Served(phase[rev]),
    })
    .collect();
  let count = |set: usize| u32::try_from(set).unwrap();
  let census = Census {
    hidden: count(hidden.len()),
    secret: count(
      all
        .clone()
        .filter(|rev| !hidden.contains(rev) && secret(*rev))
        .count(),
    ),
    pinned: count(hideable.intersection(&pinned).count()),
    revealed: count(before.difference(&hidden).count()),
    dropped_roots: 0,
  };
  (fates, census)
}

/// Each changeset's phase as 7.2 computes it (`phases.py`): the highest of the roots it descends from, itself included.
fn phases(made: &[Made]) -> Vec<Phase> {
  (0..made.len())
    .map(|rev| {
      let mine = ancestors(made, rev);
      made
        .iter()
        .enumerate()
        .filter(|(root, made)| made.root.is_some() && mine.contains(root))
        .filter_map(|(_, made)| made.root)
        .max()
        .unwrap_or(Phase::Public)
    })
    .collect()
}

/// 7.2's `listphases` over a generated history, stated literally (`phases.py` 1049-1058): the node of each changeset
/// holding a draft root whose phase is at most draft, whether the filter serves it or not, sorted (A-691).
fn listed_draft_roots(made: &[Made], nodes: &[Node]) -> Vec<Node> {
  let phase = phases(made);
  let mut roots: Vec<Node> = made
    .iter()
    .zip(nodes)
    .enumerate()
    .filter(|(rev, (made, _))| made.root == Some(Phase::Draft) && phase[*rev] <= Phase::Draft)
    .map(|(_, (_, node))| *node)
    .collect();
  roots.sort_unstable();
  roots
}

/// The draft roots the view lists, sorted.
fn draft_roots_of(view: &Indexed<'_>) -> Vec<Node> {
  let mut roots: Vec<Node> = view.draft_roots().collect();
  roots.sort_unstable();
  roots
}

/// The view's fate of each changeset of `built`, by changelog revision, each served one checked to be numbered
/// densely: the count of those served before it.
fn fates(view: &Indexed<'_>, built: &Built) -> Vec<Fate> {
  let mut served: Rev = 0;
  built
    .nodes
    .iter()
    .map(|node| match view.rev(node) {
      Some(rev) => {
        assert_eq!(rev, served);
        served += 1;
        Fate::Served(view.phase(rev))
      }
      None => Fate::Left(view.left_out(node).unwrap()),
    })
    .collect()
}

/// The view of `built` at its state, publishing as asked.
fn view_of(built: &Built, publishing: bool) -> Indexed<'_> {
  let state = State {
    roots: &built.roots,
    bookmarks: &built.bookmarks,
    publishing,
    markers: &[],
  };
  Indexed::new(&built.index, &built.store, state, (UNSTEPPED, &mut room())).unwrap()
}

/// A history from per-revision choices: a first parent among the three before it (or none), a second now and then, a
/// phase root of any phase now and then, a marker (a prune, or a rewrite as a later or earlier changeset), a bookmark.
fn made_from(choices: &[Choice]) -> Vec<Made> {
  let count = choices.len();
  choices
    .iter()
    .enumerate()
    .map(|(rev, (first, second, root, marker, bookmark))| {
      let p1 = (rev > 0 && first % 6 != 0).then(|| rev - 1 - usize::from(*first) % rev.min(3));
      let p2 = (p1.is_some() && rev > 1 && second % 3 == 0)
        .then(|| usize::from(*second) % rev)
        .filter(|p2| Some(*p2) != p1);
      let root = match root % 10 {
        0 | 1 => Some(Phase::Draft),
        2 => Some(Phase::Secret),
        3 => Some(Phase::Archived),
        4 => Some(Phase::Internal),
        _ => None,
      };
      let marker = match marker % 8 {
        0 => Some(Obsoleted::Pruned),
        1 => Some(Obsoleted::By(usize::from(marker / 8) % count)),
        _ => None,
      };
      Made {
        parents: [p1, p2],
        root,
        marker,
        bookmark: bookmark % 5 == 0,
      }
    })
    .collect()
}

/// A generated changeset's choices: its first and second parent, its phase root, its marker and its bookmark
/// ([`made_from`]).
type Choice = (u8, u8, u8, u8, u8);

/// The choices of generated histories of one to nineteen changesets.
fn choices() -> impl Strategy<Value = Vec<Choice>> {
  proptest::collection::vec(any::<Choice>(), 1..20)
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

  /// Goal 93 (changeset evolution; main's ruling of 2026-11-23: the branch heads of a view that leaves changesets out
  /// kept, not walked). Do: view generated histories on three branches (merges across them, phase roots of every
  /// phase, prunes and rewrites, bookmarks), publishing or not. Expect the view's kept heads always to answer, equal to
  /// the walk of the served view (`walked_branch_head_revs`, the rule's own reading), each answer counted. Red before:
  /// a view that left any changeset out kept none (`maintained_branch_heads` none), so `branchmap`, `heads` and a
  /// branch's `lookup` walked the whole served view.
  #[test]
  fn a_views_kept_branch_heads_are_the_walks_whatever_it_leaves_out(
    choices in choices(),
    branches in proptest::collection::vec(0_u8..3, 20),
    publishing in any::<bool>(),
  ) {
    const NAMES: [&[u8]; 3] = [b"default", b"stable", b"b2"];
    let made = made_from(&choices);
    let on: Vec<&[u8]> = branches.iter().take(made.len()).map(|at| NAMES[usize::from(*at)]).collect();
    let built = build_on(&made, false, &on);
    let view = view_of(&built, publishing);
    let answered = built.index.branch_heads().answered();
    let kept = view.maintained_branch_heads();
    let walked = discovery::walked_branch_head_revs(&view, &mut room()).unwrap();
    prop_assert_eq!(kept, Some(walked));
    prop_assert_eq!(built.index.branch_heads().answered(), answered + 1);
  }

  /// A-680 part 1 (model): do view generated histories (merges, phase roots of every phase, prunes and rewrites,
  /// bookmarks, and now and then a root, a prune and a bookmark of a node the history never held). Expect each
  /// changeset's fate as 7.2's filter stated literally gives it, served ones numbered densely in order with their
  /// parents renumbered, the census equal (the stranger's root dropped), the publishing flag passed through, and the
  /// draft roots listed as 7.2's `listphases` stated literally lists them, hidden ones among them (A-691).
  #[test]
  fn the_view_serves_what_7_2s_served_filter_serves(
    choices in choices(),
    strangers in any::<bool>(),
    publishing in any::<bool>(),
  ) {
    let made = made_from(&choices);
    let built = build(&made, strangers);
    let view = view_of(&built, publishing);
    let (expected, mut census) = model(&made);
    census.dropped_roots = u32::from(strangers);
    prop_assert_eq!(fates(&view, &built), expected);
    prop_assert_eq!(view.census(), census);
    prop_assert_eq!(view.publishing(), publishing);
    prop_assert_eq!(draft_roots_of(&view), listed_draft_roots(&made, &built.nodes));
    let dense: BTreeMap<Node, Rev> =
      (0..view.count()).filter_map(|rev| Some((view.node(rev)?, rev))).collect();
    for (made, node) in made.iter().zip(&built.nodes) {
      let Some(served) = view.rev(node) else { continue };
      let renumbered = made.parents.map(|parent| dense.get(&built.nodes[parent?]).copied());
      prop_assert_eq!(view.parents(served), renumbered);
    }
  }
}

/// A-691 (7.2's `listphases`): do view a public root with two draft roots on it, the first rewritten as the second (a
/// marker hides it); then a public root, a secret root on it and a draft root on that. Expect the hidden draft root
/// listed beside the served one, though the view leaves it out; and the draft root under the secret one not listed,
/// its phase being secret.
#[test]
fn a_hidden_draft_root_is_listed_and_one_under_a_secret_root_is_not() {
  let rewritten = three(
    on(0, Some(Phase::Draft), Some(Obsoleted::By(2)), false),
    on(0, Some(Phase::Draft), None, false),
  );
  let built = build(&rewritten, false);
  let view = view_of(&built, false);
  assert_eq!(view.left_out(&built.nodes[1]), Some(LeftOut::Hidden));
  let mut both = vec![built.nodes[1], built.nodes[2]];
  both.sort_unstable();
  assert_eq!(draft_roots_of(&view), both);
  let under = three(
    on(0, Some(Phase::Secret), None, false),
    on(1, Some(Phase::Draft), None, false),
  );
  let built = build(&under, false);
  assert_eq!(draft_roots_of(&view_of(&built, false)), Vec::<Node>::new());
}

/// A history of three: a public root, a draft on it, and a changeset on that draft, each as asked.
fn three(second: Made, third: Made) -> Vec<Made> {
  let root = Made {
    parents: [None, None],
    root: None,
    marker: None,
    bookmark: false,
  };
  vec![root, second, third]
}

/// A changeset whose first parent is `parent`, with the root, marker and bookmark asked.
fn on(parent: usize, root: Option<Phase>, marker: Option<Obsoleted>, bookmark: bool) -> Made {
  Made {
    parents: [Some(parent), None],
    root,
    marker,
    bookmark,
  }
}

/// A-680 part 1 (7.2's `pinnedrevs` and `_revealancestors`): do view an obsolete draft under a secret changeset that
/// is not obsolete; then under one that is obsolete too; then the second history with a bookmark on its secret one;
/// then an archived changeset over a pruned draft, alone and bookmarked. Expect the first draft served and the secret
/// one left out as secret (revealed: one); both hidden in the second; in the third the bookmark pinning the secret one
/// (still never served) and so revealing the draft; in the fourth both hidden, and the bookmarked archived one pinned
/// and revealing the draft below it.
#[test]
fn a_visible_descendant_or_a_bookmark_keeps_an_obsolete_changeset_and_a_secret_one_never_serves() {
  let draft = |marker| on(0, Some(Phase::Draft), marker, false);
  let cases = [
    (
      three(
        draft(Some(Obsoleted::Pruned)),
        on(1, Some(Phase::Secret), None, false),
      ),
      (Fate::Served(Phase::Draft), LeftOut::Secret),
      (0, 1, 0, 1),
    ),
    (
      three(
        draft(Some(Obsoleted::Pruned)),
        on(1, Some(Phase::Secret), Some(Obsoleted::Pruned), false),
      ),
      (Fate::Left(LeftOut::Hidden), LeftOut::Hidden),
      (2, 0, 0, 0),
    ),
    (
      three(
        draft(Some(Obsoleted::Pruned)),
        on(1, Some(Phase::Secret), Some(Obsoleted::Pruned), true),
      ),
      (Fate::Served(Phase::Draft), LeftOut::Secret),
      (0, 1, 1, 1),
    ),
    (
      three(
        draft(Some(Obsoleted::Pruned)),
        on(1, Some(Phase::Archived), None, false),
      ),
      (Fate::Left(LeftOut::Hidden), LeftOut::Hidden),
      (2, 0, 0, 0),
    ),
    (
      three(
        draft(Some(Obsoleted::Pruned)),
        on(1, Some(Phase::Archived), None, true),
      ),
      (Fate::Served(Phase::Draft), LeftOut::Secret),
      (0, 1, 1, 1),
    ),
  ];
  for (case, (made, (draft_fate, top), (hidden, secret, pinned, revealed))) in
    cases.into_iter().enumerate()
  {
    let built = build(&made, false);
    let view = view_of(&built, false);
    let expected = vec![Fate::Served(Phase::Public), draft_fate, Fate::Left(top)];
    assert_eq!(fates(&view, &built), expected, "case {case}");
    let census = Census {
      hidden,
      secret,
      pinned,
      revealed,
      dropped_roots: 0,
    };
    assert_eq!(view.census(), census, "case {case}");
    assert_eq!(model(&made), (expected, census), "case {case}");
  }
}

/// A-680 part 1 (7.2's `_readroots`): do view `states` with one more phase root, secret, of a node its changelog never
/// held. Expect it dropped and counted, and the same changesets served.
#[test]
fn a_root_the_changelog_lacks_is_dropped_and_counted() {
  let (imported, store) = imported("states");
  let mut roots = imported.phase_roots.clone();
  roots.push(PhaseHead {
    phase: Phase::Secret,
    node: STRANGER,
  });
  let state = State {
    roots: &roots,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  check_served("states", &view, &imported, &store);
  assert_eq!(view.census().dropped_roots, 1);
}

/// A-680 part 1: do view a repository with every changeset public (no root), then one with none at all. Expect every
/// changeset served as the changelog numbers it, nothing walked or left out; and an empty view whose `heads` is the
/// null node, as 7.2 answers for an empty repository.
#[test]
fn a_public_history_is_served_whole_and_an_empty_one_answers_the_null_node() {
  let made: Vec<Made> = (0_usize..5)
    .map(|rev| Made {
      parents: [rev.checked_sub(1), None],
      root: None,
      marker: (rev == 2).then_some(Obsoleted::Pruned),
      bookmark: false,
    })
    .collect();
  let built = build(&made, false);
  let view = view_of(&built, true);
  assert_eq!(fates(&view, &built), vec![Fate::Served(Phase::Public); 5]);
  assert_eq!(view.census(), Census::default());
  let built = build(&[], false);
  let view = view_of(&built, true);
  assert_eq!(view.count(), 0);
  let heads = answered(|room, out| discovery::heads(&view, room, out));
  assert_eq!(heads, format!("{}\n", "0".repeat(40)));
}

/// AC-HG.9, A-680 part 1: do view a repository whose index holds a marker the store's bytes cannot read (an unknown
/// format's version byte). Expect the view refused naming the marker, as 7.2 aborts on an obsstore it cannot read.
#[test]
fn a_marker_the_store_cannot_read_refuses_the_view() {
  let made = three(
    on(0, Some(Phase::Draft), None, false),
    on(1, None, None, false),
  );
  let mut built = build(&made, false);
  let garbage = built.store.put(b"\x07garbage").unwrap();
  built
    .index
    .append_markers(&mut built.store, &[garbage])
    .unwrap();
  let state = State {
    roots: &built.roots,
    bookmarks: &built.bookmarks,
    publishing: false,
    markers: &[],
  };
  let refused = Indexed::new(&built.index, &built.store, state, (UNSTEPPED, &mut room())).err();
  assert_eq!(
    refused,
    Some(Refusal::Store {
      what: "an obsolescence marker"
    })
  );
}

/// AC-HG.9, A-680 part 1: do make the view of `states` with every room from nothing up to the least that holds it.
/// Expect each smaller room refused past its admission and the least one answering, never a panic.
#[test]
fn a_view_past_its_room_is_refused() {
  let (imported, store) = imported("states");
  let make = |room: u64| {
    Indexed::new(
      &imported.index,
      &store,
      state_of(&imported),
      (UNSTEPPED, &mut Admission::new(room)),
    )
    .map(|_| ())
  };
  let least = (0..1 << 16).find(|room| make(*room).is_ok()).unwrap();
  assert!(least > 0);
  for room in 0..least {
    assert!(
      matches!(make(room), Err(Refusal::PastAdmission(_))),
      "{room}"
    );
  }
}

/// A `stream_out` answer read back: its first line, then each file's name and bytes.
type Streamed = (Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>);

/// The files a `stream_out` answer sends, read back: its first line, then each name and bytes.
fn streamed(answer: &[u8]) -> Streamed {
  let mut rest = answer;
  let line = |rest: &mut &[u8]| {
    let end = rest.iter().position(|byte| *byte == b'\n').unwrap();
    let head = rest[..end].to_vec();
    *rest = &rest[end + 1..];
    head
  };
  let status = line(&mut rest);
  let counts = String::from_utf8(line(&mut rest)).unwrap();
  let (files, total) = counts.split_once(' ').unwrap();
  let (files, total): (usize, usize) = (files.parse().unwrap(), total.parse().unwrap());
  let mut sent = Vec::new();
  for _ in 0..files {
    let head = line(&mut rest);
    let nul = head.iter().position(|byte| *byte == 0).unwrap();
    let size: usize = std::str::from_utf8(&head[nul + 1..])
      .unwrap()
      .parse()
      .unwrap();
    let (bytes, tail) = rest.split_at(size);
    sent.push((head[..nul].to_vec(), bytes.to_vec()));
    rest = tail;
  }
  assert!(rest.is_empty(), "bytes after the last file");
  assert_eq!(
    sent.iter().map(|(_, bytes)| bytes.len()).sum::<usize>(),
    total
  );
  (status, sent)
}

/// A changeset store as a stream asks it, over an imported index: every revision kept whole, its place its raw text
/// under its text's own identity (the store's contract for a whole, A-767 C1), so the stream's bytes are the whole
/// rendering's (`render::revlogs`).
struct WholeTexts<'s> {
  index: &'s crate::index::HgIndex,
  store: &'s slates_vcs::ContentStore,
  texts: BTreeMap<[u8; 32], Vec<u8>>,
}

impl crate::render::StoredSource for WholeTexts<'_> {
  fn rows(
    &mut self,
    logs: &[(Vec<u8>, Vec<Node>)],
  ) -> Option<Vec<Vec<Option<crate::render::StoredRevision>>>> {
    logs
      .iter()
      .map(|(log, nodes)| self.log_rows(log, nodes))
      .collect()
  }

  fn chunks(&mut self, places: &[crate::render::StoredPlace]) -> Option<Vec<Vec<u8>>> {
    places
      .iter()
      .map(|place| self.texts.get(&place.payload).cloned())
      .collect()
  }
}

impl WholeTexts<'_> {
  /// One log's rows ([`crate::render::StoredSource::rows`]).
  fn log_rows(
    &mut self,
    log: &[u8],
    nodes: &[Node],
  ) -> Option<Vec<Option<crate::render::StoredRevision>>> {
    let log = match log {
      b"\0changelog" => crate::index::Log::Changelog,
      b"\0manifest" => crate::index::Log::Manifest,
      path => crate::index::Log::File(path),
    };
    let mut rows = Vec::with_capacity(nodes.len());
    for node in nodes {
      let rev = self.index.rev(self.store, log, node)?;
      let kept = crate::import::record::kept(self.index, self.store, log, rev)?;
      let mut text = Vec::new();
      crate::import::record::write_text(&mut text, self.store, &kept)?;
      let identity = *blake3::hash(&text).as_bytes();
      let len = u64::try_from(text.len()).ok()?;
      self.texts.insert(identity, text);
      rows.push(Some(crate::render::StoredRevision {
        text: identity,
        base: None,
        place: crate::render::StoredPlace {
          payload: identity,
          offset: 0,
          len,
          chunk: false,
        },
      }));
    }
    Some(rows)
  }
}

/// The whole-text store of `index`.
fn whole_texts<'s>(
  index: &'s crate::index::HgIndex,
  store: &'s slates_vcs::ContentStore,
) -> WholeTexts<'s> {
  WholeTexts {
    index,
    store,
    texts: BTreeMap::new(),
  }
}

/// The stream `stream_out` answers of `imported` with its secret roots dropped, from its whole texts.
fn public_stream(imported: &Imported, store: &ContentStore) -> Vec<u8> {
  let public: Vec<PhaseHead> = imported
    .phase_roots
    .iter()
    .filter(|root| root.phase != Phase::Secret)
    .copied()
    .collect();
  let state = State {
    roots: &public,
    ..state_of(imported)
  };
  let view = Indexed::new(&imported.index, store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut answer = Vec::new();
  super::super::stream::stream_out(
    &view,
    &mut whole_texts(&imported.index, store),
    &mut room(),
    &mut answer,
  )
  .unwrap();
  answer
}

/// What makes a test's changeset store over an index ([`sized_by`]).
type MakeSource<'m> =
  &'m dyn for<'a> Fn(&'a HgIndex, &'a ContentStore) -> Box<dyn crate::render::StoredSource + 'a>;

/// `index` sized from the changeset store `make` makes over it (goal 93, cut 2): what a landing keeps of each revision's
/// chunk ([`HgIndex::keep_sized`]), counted here by a [`crate::render::Recount`] over that store, its asks answered at
/// once, and kept once it ends. An import in a test names no place (the test's store does), so a test sizes the index it
/// streams first, by the store it streams from. The recount's own steps and reads.
fn sized_by(
  index: &mut HgIndex,
  store: &mut ContentStore,
  make: MakeSource<'_>,
) -> crate::render::StageTally {
  let mut recount = crate::render::Recount::new();
  {
    // One store for the whole count: a test's store keeps the texts it named a place by for its chunks' asks.
    let mut source = make(index, store);
    loop {
      crate::render::answer_want(&mut recount, &mut *source).unwrap();
      if !recount.step(index, store, &mut room()).unwrap() {
        break;
      }
    }
  }
  let tally = recount.take_tally();
  recount.keep_counted(index, store).unwrap();
  tally
}

/// `index` sized from its whole texts ([`sized_by`] over [`WholeTexts`]).
fn sized_whole(index: &mut HgIndex, store: &mut ContentStore) {
  sized_by(index, store, &|index, store| {
    Box::new(whole_texts(index, store))
  });
}

/// [`imported`], sized from its whole texts ([`sized_whole`]): what most stream tests stream.
fn imported_sized(name: &str) -> (Imported, ContentStore) {
  let (mut imported, mut store) = imported(name);
  sized_whole(&mut imported.index, &mut store);
  (imported, store)
}

/// Stream clones part 2 (A-712; 7.2's `generatev1wireproto`): do ask `stream_out` of the `states` repository, which
/// holds a secret changeset, and of the same repository with its secret root dropped. Expect the first answered `1\n`
/// and listing no `streamreqs`; the second `0\n`, then every non-empty revlog of `render::revlogs` in its order, each
/// named by its store path and holding its bytes, and the capabilities listing `streamreqs` with the rendered store's
/// requirements.
#[test]
fn stream_out_sends_the_rendered_revlogs_unless_a_changeset_is_secret() {
  use super::super::stream::stream_out;
  let (imported, store) = imported_sized("states");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap();
  let mut answer = Vec::new();
  stream_out(
    &view,
    &mut whole_texts(&imported.index, &store),
    &mut room(),
    &mut answer,
  )
  .unwrap();
  assert_eq!(answer, b"1\n");
  assert!(!view.streams());
  let public: Vec<PhaseHead> = imported
    .phase_roots
    .iter()
    .filter(|root| root.phase != Phase::Secret)
    .copied()
    .collect();
  let state = State {
    roots: &public,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut answer = Vec::new();
  stream_out(
    &view,
    &mut whole_texts(&imported.index, &store),
    &mut room(),
    &mut answer,
  )
  .unwrap();
  let (status, sent) = streamed(&answer);
  assert_eq!(status, b"0");
  let expected: Vec<(Vec<u8>, Vec<u8>)> =
    crate::render::revlogs(&imported.index, &store, &mut room())
      .unwrap()
      .into_iter()
      .filter(|(_, bytes)| !bytes.is_empty())
      .collect();
  assert_eq!(sent, expected);
  assert!(sent.iter().any(|(name, _)| name == b"00changelog.i"));
}

/// Reads one unsigned LEB128 varint from `payload` at `*at`.
fn read_stream2_varint(payload: &[u8], at: &mut usize) -> usize {
  let (mut val, mut shift) = (0_usize, 0_u32);
  loop {
    let b = payload[*at];
    *at += 1;
    val |= usize::from(b & 0x7f) << shift;
    if b & 0x80 == 0 {
      return val;
    }
    shift += 7;
  }
}

/// One file unpacked from a `STREAM2` bundle2 part payload.
struct Stream2File {
  source: u8,
  name: Vec<u8>,
  data: Vec<u8>,
}

/// Parses `filecount` entries from a `STREAM2` bundle2 part payload.
fn parse_stream2_entries(payload: &[u8], filecount: usize) -> (Vec<Stream2File>, usize) {
  let mut at = 0_usize;
  let mut files = Vec::with_capacity(filecount);
  let mut total_bytes = 0_usize;
  for _ in 0..filecount {
    let source = payload[at];
    assert!(
      matches!(source, b's' | b'c'),
      "unexpected stream2 source byte: {source:#x}"
    );
    at += 1;
    let name_len = read_stream2_varint(payload, &mut at);
    let data_len = read_stream2_varint(payload, &mut at);
    let name = payload[at..at + name_len].to_vec();
    at += name_len;
    let data = payload[at..at + data_len].to_vec();
    at += data_len;
    total_bytes += data.len();
    files.push(Stream2File { source, name, data });
  }
  assert_eq!(at, payload.len());
  (files, total_bytes)
}

/// Drives a streaming `Answering` to completion using `source`, returning the raw bundle2 wire bytes.
fn drive_stream2_answering(
  view: &Indexed<'_>,
  asked: &super::super::getbundle::Asked<'_>,
  source: &mut impl crate::render::StoredSource,
) -> Vec<u8> {
  use super::super::getbundle::{Answering, Given};
  let mut answering = Answering::begin(view, asked, &mut room()).unwrap();
  assert!(answering.is_stream2());
  let mut bytes = Vec::new();
  loop {
    while let Some(want) = answering.wants().cloned() {
      match want {
        crate::render::Want::Rows { logs } => {
          answering.give(Given::Rows(source.rows(&logs).unwrap()));
        }
        crate::render::Want::Chunks { places } => {
          answering.give(Given::Chunks(source.chunks(&places).unwrap()));
        }
        crate::render::Want::Texts { .. } => panic!("unexpected texts want in stream2"),
      }
    }
    if !answering.step(view, &mut room(), &mut bytes).unwrap() {
      return bytes;
    }
  }
}

/// Collects all payload chunks of the first part from a decoded bundle2 stream.
fn first_bundle2_part_payload(decoded: &crate::bundle2::Bundle2<'_>) -> Vec<u8> {
  let mut payload = Vec::new();
  let mut in_first = false;
  for event in &decoded.events {
    match event {
      crate::bundle2::Event::Open(0) => in_first = true,
      crate::bundle2::Event::Chunk(chunk) if in_first => payload.extend_from_slice(chunk),
      crate::bundle2::Event::Close if in_first => in_first = false,
      _ => {}
    }
  }
  payload
}

/// Mercurial 7.2 `stream=v2` bundle2 streaming clone (`getbundle` with `stream=1`): verifies the
/// server advertises `stream=v2` inside `bundle2` when streaming is allowed and answers `getbundle`
/// with a `STREAM2` mandatory part carrying `bytecount`, `filecount`, URL-quoted `requirements`,
/// and every unencoded store file framed with `'s'` + unsigned LEB128 varints.
#[test]
fn getbundle_stream2_sends_bundle2_stream2_part_with_unencoded_revlogs() {
  use super::super::getbundle::Asked;
  use crate::bundle2::Bundle2;
  let (imported, store) = imported_sized("states");
  let public: Vec<PhaseHead> = imported
    .phase_roots
    .iter()
    .filter(|root| root.phase != Phase::Secret)
    .copied()
    .collect();
  let state = State {
    roots: &public,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  // Advertised capabilities include `stream=v2` in `bundle2`.
  let (mut caps_out, mut caps_err) = (Vec::new(), Vec::new());
  super::super::session::serve(
    &view,
    b"capabilities\n",
    &mut room(),
    &mut caps_out,
    &mut caps_err,
  );
  let caps_text = String::from_utf8_lossy(&caps_out);
  assert!(
    caps_text.contains("stream%3Dv2"),
    "missing stream=v2 in {caps_text}"
  );
  // Request `getbundle` with `stream=1`, `cg=0`, `bookmarks=1`.
  let asked = Asked {
    heads: b"",
    common: b"",
    bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
    cg: Some(b"0"),
    stream: Some(b"1"),
    bookmarks: Some(b"1"),
    phases: None,
    obsmarkers: None,
    listkeys: None,
  };
  let mut source = whole_texts(&imported.index, &store);
  let bytes = drive_stream2_answering(&view, &asked, &mut source);
  let decoded = Bundle2::decode(&bytes, &mut room()).unwrap();
  let part = decoded.parts.first().expect("STREAM2 part");
  assert_eq!(part.kind, b"STREAM2");
  assert_eq!(part.mandatory_params, 3);
  let param = |k: &[u8]| part.params.iter().find(|p| p.key == k).unwrap().value;
  let mut expected_reqs = Vec::new();
  crate::quote::quote(
    crate::render::STREAM_REQUIREMENTS,
    crate::quote::PATH_SAFE,
    &mut expected_reqs,
  );
  assert_eq!(param(b"requirements"), expected_reqs.as_slice());
  let filecount: usize = std::str::from_utf8(param(b"filecount"))
    .unwrap()
    .parse()
    .unwrap();
  let bytecount: usize = std::str::from_utf8(param(b"bytecount"))
    .unwrap()
    .parse()
    .unwrap();
  let payload = first_bundle2_part_payload(&decoded);
  let (files, total_bytes) = parse_stream2_entries(&payload, filecount);
  assert_eq!(total_bytes, bytecount);
  let cl_len = usize::try_from(imported.index.len(&store, Log::Changelog)).unwrap();
  assert_stream2_has_store_and_cache_entries(&files, cl_len);
}

fn assert_stream2_has_store_and_cache_entries(files: &[Stream2File], cl_len: usize) {
  let has = |src: u8, name: &[u8]| {
    files
      .iter()
      .any(|file| file.source == src && file.name == name && !file.data.is_empty())
  };
  assert!(has(b's', b"00changelog.i"));
  assert!(has(b's', b"phaseroots"));
  assert!(has(b'c', b"branch2-base"));
  assert!(has(b'c', b"rbc-names-v2"));
  assert!(files.iter().any(|file| {
    file.source == b'c' && file.name == b"rbc-revs-v2" && file.data.len() == cl_len * 8
  }));
}

/// A changeset store whose changelog revisions after the first are kept as deltas, each against the revision `against`
/// names (a bdiff delta replacing its base's whole text), over [`WholeTexts`].
struct ChangelogDeltas<'s> {
  inner: WholeTexts<'s>,
  against: fn(usize) -> usize,
}

impl crate::render::StoredSource for ChangelogDeltas<'_> {
  fn rows(
    &mut self,
    logs: &[(Vec<u8>, Vec<Node>)],
  ) -> Option<Vec<Vec<Option<crate::render::StoredRevision>>>> {
    let mut answered = self.inner.rows(logs)?;
    for ((log, _), rows) in logs.iter().zip(&mut answered) {
      if log == b"\0changelog" {
        self.as_deltas(rows)?;
      }
    }
    Some(answered)
  }

  fn chunks(&mut self, places: &[crate::render::StoredPlace]) -> Option<Vec<Vec<u8>>> {
    self.inner.chunks(places)
  }
}

impl ChangelogDeltas<'_> {
  /// The changelog's rows after the first made deltas against `against`'s revision.
  fn as_deltas(&mut self, rows: &mut [Option<crate::render::StoredRevision>]) -> Option<()> {
    let whole: Vec<crate::render::StoredRevision> = rows.iter().copied().collect::<Option<_>>()?;
    for (rev, row) in rows.iter_mut().enumerate().skip(1) {
      let base = whole.get((self.against)(rev))?;
      let base_len = u32::try_from(base.place.len).ok()?;
      let text = self.inner.texts.get(&whole.get(rev)?.text)?.clone();
      let mut delta = [0_u32, base_len, u32::try_from(text.len()).ok()?]
        .iter()
        .flat_map(|field| field.to_be_bytes())
        .collect::<Vec<u8>>();
      delta.extend_from_slice(&text);
      let payload = *blake3::hash(&delta).as_bytes();
      let len = u64::try_from(delta.len()).ok()?;
      self.inner.texts.insert(payload, delta);
      let stored = row.as_mut()?;
      stored.base = Some(base.text);
      stored.place = crate::render::StoredPlace {
        payload,
        offset: 0,
        len,
        chunk: false,
      };
    }
    Some(())
  }
}

/// The `states` repository with its secret root dropped, so it streams: its import, its store and its public roots.
fn streaming_states() -> (Imported, ContentStore, Vec<PhaseHead>) {
  let (imported, store) = imported_sized("states");
  let public = imported
    .phase_roots
    .iter()
    .filter(|root| root.phase != Phase::Secret)
    .copied()
    .collect();
  (imported, store, public)
}

/// The changelog's files a stream of `states` sent from a store whose changelog revisions are deltas each against the
/// revision `against` names ([`ChangelogDeltas`]), its index sized by that store ([`sized_by`]): its status, and the
/// `.i` and `.d` (empty if none).
fn streamed_changelog(against: fn(usize) -> usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
  let (mut imported, mut store) = imported("states");
  sized_by(&mut imported.index, &mut store, &|index, store| {
    Box::new(ChangelogDeltas {
      inner: whole_texts(index, store),
      against,
    })
  });
  let public: Vec<PhaseHead> = imported
    .phase_roots
    .iter()
    .filter(|root| root.phase != Phase::Secret)
    .copied()
    .collect();
  let state = State {
    roots: &public,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut source = ChangelogDeltas {
    inner: whole_texts(&imported.index, &store),
    against,
  };
  let mut answer = Vec::new();
  super::super::stream::stream_out(&view, &mut source, &mut room(), &mut answer).unwrap();
  if answer == b"1\n" {
    return (b"1".to_vec(), Vec::new(), Vec::new());
  }
  let (status, sent) = streamed(&answer);
  let file = |name: &[u8]| {
    sent
      .iter()
      .find(|(sent_name, _)| sent_name == name)
      .map(|(_, bytes)| bytes.clone())
      .unwrap_or_default()
  };
  (status, file(b"00changelog.i"), file(b"00changelog.d"))
}

/// Goal 93 perf, the changelog's header (main's order of 2026-11-25: 7.2 writes a new changelog without generaldelta,
/// `changelog.py`). Do: stream the `states` repository from a changeset store whose changelog revisions after the
/// first are deltas against the revision before; then from one whose third revision is a delta against the first.
/// Expect the first stream served, its changelog's header `0x00000001` (version 1, no flag), each entry's base its
/// delta chain's start (0), and each revision's text read back by the revlog reader (no generaldelta: each delta
/// against the one before) hashing to its node; the second served no stream (`1\n`, the client clones), since a
/// changelog without generaldelta cannot hold that delta.
#[test]
fn a_streamed_changelog_has_no_generaldelta_and_its_deltas_name_their_chains_start() {
  let (status, index, data) = streamed_changelog(|rev| rev - 1);
  assert_eq!(status, b"0");
  assert_eq!(index[..4], [0, 0, 0, 1], "the changelog's header");
  let log = crate::revlog::Revlog::open(&index, &data, &mut room()).unwrap();
  assert!(log.len() > 2, "a changelog of {} revisions", log.len());
  for rev in 0..log.len() {
    assert_eq!(
      log.entry(rev).unwrap().base,
      0,
      "revision {rev}'s chain start"
    );
    log.text(rev, &mut room()).unwrap();
  }
  assert_eq!(
    streamed_changelog(|rev| if rev == 2 { 0 } else { rev - 1 }).0,
    b"1"
  );
}

/// A changeset store that keeps every revision as stock's revlog chunk of its whole (`Form::Chunk`, main's ruling (b)),
/// over [`WholeTexts`]: and the chunk places' bytes it was asked for, summed.
struct KeptAsChunks<'s> {
  /// The store the rows come from, whole.
  inner: WholeTexts<'s>,
  /// The bytes of chunk places asked for.
  chunk_bytes_asked: u64,
}

impl crate::render::StoredSource for KeptAsChunks<'_> {
  fn rows(
    &mut self,
    logs: &[(Vec<u8>, Vec<Node>)],
  ) -> Option<Vec<Vec<Option<crate::render::StoredRevision>>>> {
    let mut answered = self.inner.rows(logs)?;
    for row in answered.iter_mut().flatten().flatten() {
      let whole = self.inner.texts.get(&row.place.payload)?.clone();
      let mut chunk = Vec::new();
      crate::revlog_chunk::chunk(&whole, crate::revlog_chunk::Pass::Send, &mut chunk).ok()?;
      let payload = *blake3::hash(&chunk).as_bytes();
      row.place = crate::render::StoredPlace {
        payload,
        offset: 0,
        len: u64::try_from(chunk.len()).ok()?,
        chunk: true,
      };
      self.inner.texts.insert(payload, chunk);
    }
    Some(answered)
  }

  fn chunks(&mut self, places: &[crate::render::StoredPlace]) -> Option<Vec<Vec<u8>>> {
    for place in places.iter().filter(|place| place.chunk) {
      self.chunk_bytes_asked = self.chunk_bytes_asked.saturating_add(place.len);
    }
    self.inner.chunks(places)
  }
}

/// Goal 93, main's ruling (b), its owed half (2026-11-25). Do: stream the `states` repository from a changeset store
/// keeping each revision as its stock chunk, then from one keeping each whole. Expect: the two streams byte for byte the
/// same (a chunk sent as it lies is the chunk the stream made of the whole); the chunk places' bytes asked for once
/// each, by the send pass, the count pass sizing each by its place's length (non-vacuity: some asked). Red before: the
/// count pass read every chunk place's bytes too, twice the store's reads.
#[test]
fn a_streams_count_pass_sizes_a_chunk_place_by_its_length_never_reading_it() {
  use super::super::stream::stream_out;
  let (imported, store, public) = streaming_states();
  let state = State {
    roots: &public,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut chunked = KeptAsChunks {
    inner: whole_texts(&imported.index, &store),
    chunk_bytes_asked: 0,
  };
  let mut from_chunks = Vec::new();
  stream_out(&view, &mut chunked, &mut room(), &mut from_chunks).unwrap();
  let mut from_wholes = Vec::new();
  stream_out(
    &view,
    &mut whole_texts(&imported.index, &store),
    &mut room(),
    &mut from_wholes,
  )
  .unwrap();
  assert!(from_chunks.starts_with(b"0\n"), "the stream served");
  assert_eq!(from_chunks, from_wholes, "the same stream either way");
  let sent = sent_chunk_bytes(&from_chunks);
  assert!(sent > 0, "chunks streamed");
  assert_eq!(
    chunked.chunk_bytes_asked, sent,
    "each chunk place read once, by the send pass"
  );
}

/// The bytes of the revlog chunks a version 1 stream carried: each `.d` file whole, and each inline `.i` file less its
/// entries (one [`ENTRY_BYTES`](crate::render) each).
fn sent_chunk_bytes(answer: &[u8]) -> u64 {
  let (_, sent) = streamed(answer);
  sent
    .iter()
    .map(|(name, bytes)| {
      if name.ends_with(b".d") {
        return u64::try_from(bytes.len()).unwrap();
      }
      if !name.ends_with(b".i") {
        return 0;
      }
      let log = crate::revlog::Revlog::open(bytes, &[], &mut room()).unwrap();
      let entries = u64::from(log.len()) * 64;
      if log.outline().inline() {
        u64::try_from(bytes.len()).unwrap() - entries
      } else {
        0
      }
    })
    .sum()
}

/// Each manifest and file revision a changegroup carries, with its link, as a set: what a fetch brings, whatever the
/// order its packer took.
fn carried(packed: &[u8]) -> BTreeSet<(Vec<u8>, Node, Node)> {
  let packed = Changegroup::decode(packed, Version::V03, &mut room()).unwrap();
  let mut carried: BTreeSet<(Vec<u8>, Node, Node)> = packed
    .group(&packed.manifests)
    .iter()
    .map(|revision| (Vec::new(), revision.node, revision.link))
    .collect();
  for group in &packed.files {
    carried.extend(
      packed
        .group(&group.revisions)
        .iter()
        .map(|revision| (group.name.to_vec(), revision.node, revision.link)),
    );
  }
  carried
}

/// A-745 (the link walk over a real index). Do: import each of `fixtures/state`'s repositories and clone each view
/// that serves every changeset its changelog holds, by its links (`changegroup`, walking the manifest log and the file
/// logs from row to row) and by the changesets that name each revision (`getbundle::Named`, 7.2's slow path). Expect
/// the two to carry the same revisions with the same links, and at least one view walked by its links.
#[test]
fn a_full_clone_walked_by_its_links_carries_what_the_namers_name() {
  let mut walked = 0;
  for name in ["amended-root", "divergent", "states"] {
    let (imported, store) = imported(name);
    let view = Indexed::new(
      &imported.index,
      &store,
      state_of(&imported),
      (UNSTEPPED, &mut room()),
    )
    .unwrap()
    .answering_from_its_texts();
    if !view.serves_every_changeset() {
      continue;
    }
    walked += 1;
    let outgoing = pull::outgoing(&view, b"", b"", &mut room()).unwrap();
    let by_links = changegroup(&view, &outgoing, Version::V03, &mut room()).unwrap();
    let named =
      super::super::getbundle::named_changegroup_whole(&view, &outgoing, Version::V03, &mut room())
        .unwrap();
    assert_eq!(carried(&by_links), carried(&named), "{name}");
    assert!(!carried(&by_links).is_empty(), "{name}");
  }
  assert!(walked > 0, "no view was walked by its links");
}

/// Shape: the changesets of [`a_streams_index_rows_are_written_a_run_a_step`]'s history, each changing two of
/// [`LONG_FILES`] files: every log long enough that a row a step and a search a row show against a run a step.
const LONG_CHANGESETS: usize = 300;
/// Shape: the files those changesets change.
const LONG_FILES: usize = 8;
/// Shape: the bytes a step's gathering may touch, as a daemon derives its copy budget (`copy_slice_bytes`: half the step
/// quantum at the measured memcpy rate): 1 MiB, half of a 500 µs quantum at about 4 GB/s, the order of a laptop's.
const STEP_BYTES: u64 = 1 << 20;

/// A history stock `hg` makes in a scratch directory beside the test binary, named with the process: [`LONG_CHANGESETS`]
/// changesets, each appending a line to two of [`LONG_FILES`] files. Its `.hg` read as an import takes it ([`Dot`]:
/// `requires` and the store's revlogs, `fncache`, `phaseroots` and `requires`), the directory removed. None where
/// stock `hg` does not run here.
#[allow(clippy::disallowed_methods)] // test code: its own scratch directory and stock `hg`
fn stock_history(name: &str) -> Option<Dot> {
  let dir = std::env::current_exe()
    .ok()?
    .parent()?
    .join(format!("scratch-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).ok()?;
  let hg = |args: &[&str]| {
    std::process::Command::new("hg")
      .args(args)
      .current_dir(&dir)
      .env("HGPLAIN", "1")
      .env("HGUSER", "slates-test")
      .env("HGRCPATH", "")
      .output()
      .ok()
      .filter(|out| out.status.success())
  };
  hg(&["init"])?;
  for changeset in 0..LONG_CHANGESETS {
    append_changeset_lines(&dir, changeset)?;
    let message = format!("changeset {changeset}");
    hg(&[
      "commit",
      "-q",
      "-A",
      "-d",
      "2026-11-27 00:00 +0000",
      "-m",
      &message,
    ])?;
  }
  let files = dot_files(&dir)?;
  let _ = std::fs::remove_dir_all(&dir);
  Some(Dot(files))
}

/// Appends changeset `changeset`'s line to the two of [`LONG_FILES`] files it changes, in [`stock_history`]'s directory.
#[allow(clippy::disallowed_methods)] // test code: its own scratch directory
fn append_changeset_lines(dir: &std::path::Path, changeset: usize) -> Option<()> {
  for touched in [changeset % LONG_FILES, (changeset * 3 + 1) % LONG_FILES] {
    let path = dir.join(format!("f{touched}.txt"));
    let mut text = std::fs::read(&path).unwrap_or_default();
    text.extend_from_slice(format!("changeset {changeset}\n").as_bytes());
    std::fs::write(&path, text).ok()?;
  }
  Some(())
}

/// The files of `dir`'s `.hg` an import takes ([`Dot`]): `requires`, and the store's revlogs, `fncache`, `phaseroots`
/// and `requires`.
#[allow(clippy::disallowed_methods)] // test code: reads its own scratch directory
fn dot_files(dir: &std::path::Path) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
  let mut files = BTreeMap::new();
  files.insert(
    b"requires".to_vec(),
    std::fs::read(dir.join(".hg/requires")).ok()?,
  );
  let store = dir.join(".hg/store");
  let mut walk = vec![store.clone()];
  while let Some(at) = walk.pop() {
    for entry in std::fs::read_dir(&at).ok()? {
      let path = entry.ok()?.path();
      if path.is_dir() {
        walk.push(path);
        continue;
      }
      let relative = path.strip_prefix(&store).ok()?.to_str()?.to_owned();
      let kept = relative.ends_with(".i")
        || relative.ends_with(".d")
        || ["fncache", "phaseroots", "requires"].contains(&relative.as_str());
      if kept {
        files.insert(
          format!("store/{relative}").into_bytes(),
          std::fs::read(&path).ok()?,
        );
      }
    }
  }
  Some(files)
}

/// Goal 93, hg's whole-history gap, the cut after the stage counts (main 01a20182's ruling of 2026-11-27 16:23, its
/// order's second): a stream's index rows written a run a step, one search of the index a run, not a step and two
/// searches a row. Do: import a history stock `hg` makes ([`stock_history`]: 300 changesets over 8 files), seal its index
/// into runs (so its rows are read from the content store, as a landed repository's are), and stream it a step at a
/// time to its end in one room, each step's gathering held to a copy budget's bytes ([`STEP_BYTES`]). Expect the index
/// rows' steps under half the revisions, and their content store reads at most one a revision, on the import's own
/// layout of 48 runs of one table each. Red before: a row a step (the index steps the revisions) and two searches a row (`numbers`, then
/// `entry_of`'s own); on a 600-changeset history through the server, 4.2 reads a revision. Skips, saying so, where stock
/// `hg` does not run.
#[test]
fn a_streams_index_rows_are_written_a_run_a_step() {
  let Some(streamed) = stock_streamed("index-runs") else {
    eprintln!("SKIPPED a_streams_index_rows_are_written_a_run_a_step: no `hg` here");
    return;
  };
  let (revisions, tally) = (streamed.revisions, streamed.tally);
  assert!(revisions > 600, "a long history: {revisions} revisions");
  assert!(streamed.out.starts_with(b"0\n"), "the stream served");
  assert_eq!(
    tally.count,
    crate::render::Tally::default(),
    "no count walk: the head named from what the index kept (goal 93, cut 2)"
  );
  assert!(
    tally.index.steps * 2 < revisions,
    "index rows a run a step: {} steps for {revisions} revisions",
    tally.index.steps
  );
  assert!(
    tally.index.reads <= revisions,
    "at most a read a revision: {} reads for {revisions} revisions",
    tally.index.reads
  );
}

/// Goal 93, hg's whole-history gap, the cut after the kept rendered length (main 01a20182's reading of 2026-11-27 19:39
/// and its order of 20:30: hg-src's data stage moved 529 bytes a step, 139,403 steps for 73.8 MB, about 30 µs a step).
/// Do: stream a history stock `hg` makes ([`stock_streamed`]) a step at a time to its end in one room, each step held to
/// a copy budget's bytes ([`STEP_BYTES`]). Expect the data files' chunks written a run a step: the data stage's steps
/// under half the chunks the data files carry (each split log's revisions), and the answer read back whole. Red before:
/// a chunk a step (the data stage stepped each chunk). Skips, saying so, where stock `hg` does not run.
#[test]
fn a_streams_data_chunks_are_written_a_run_a_step() {
  let Some(stock) = stock_streamed("data-runs") else {
    eprintln!("SKIPPED a_streams_data_chunks_are_written_a_run_a_step: no `hg` here");
    return;
  };
  let (_, sent) = streamed(&stock.out);
  let chunks: u64 = sent
    .iter()
    .filter(|(name, _)| name.ends_with(b".d"))
    .map(|(name, data)| {
      let index_name = [&name[..name.len() - 2], b".i"].concat();
      let (_, index) = sent
        .iter()
        .find(|(sent_name, _)| *sent_name == index_name)
        .unwrap();
      u64::from(
        crate::revlog::Revlog::open(index, data, &mut room())
          .unwrap()
          .len(),
      )
    })
    .sum();
  let tally = stock.tally;
  assert!(chunks > 200, "split logs' chunks: {chunks}");
  assert!(
    tally.data.steps * 2 < chunks,
    "data chunks a run a step: {} steps for {chunks} chunks",
    tally.data.steps
  );
}

/// What [`stock_streamed`] streamed: the history's revisions, the stream's answer, its tally by stage and each
/// gathering step's trace.
struct StockStreamed {
  revisions: u64,
  out: Vec<u8>,
  tally: crate::render::StageTally,
  gathered: Vec<crate::render::GatherTraced>,
}

/// Shape: the layout the server streams over (main 01a20182's ruling of 2026-11-27 22:13): its content window (16 KiB
/// pages times 16, `slates_vfs::content::chunk_bytes` on an Apple M-series Mac) and main's bench's copy budget
/// (`copy_slice_bytes`, 94,797 B), at the Mac's 128-byte line.
const SERVER_LAYOUT: (usize, crate::render::StepCopy) = (
  1 << 18,
  crate::render::StepCopy {
    bytes: 94_797,
    line: super::super::tests::TEST_LINE,
    row: 0,
    clock: None,
  },
);

/// The red's layout: the tests' [`WINDOW`] (a few rows a table, so a sealed history is 48 runs and more) and
/// [`STEP_BYTES`].
const TEST_LAYOUT: (usize, crate::render::StepCopy) = (
  WINDOW,
  crate::render::StepCopy {
    bytes: STEP_BYTES,
    line: super::super::tests::TEST_LINE,
    row: 0,
    clock: None,
  },
);

/// A history stock `hg` makes ([`stock_history`]: 300 changesets over 8 files) imported, sized from its whole texts
/// ([`sized_by`]), its index sealed into runs (so its rows are read from the content store, as a landed repository's
/// are: 48 runs of one table each), and streamed a step at a time to its end in one room, each step held to
/// [`STEP_BYTES`]. None where `hg` does not run.
fn stock_streamed(name: &str) -> Option<StockStreamed> {
  let mut dot = stock_history(name)?;
  Some(stock_streamed_at(&mut dot, TEST_LAYOUT))
}

/// [`stock_streamed`] of `dot` over a store of `window`'s windows, each step held to `copy`.
fn stock_streamed_at(
  dot: &mut Dot,
  (window, copy): (usize, crate::render::StepCopy),
) -> StockStreamed {
  let mut store = ContentStore::new(1 << 26, window).unwrap();
  let mut imported = import(dot, &mut store, Admission::new(1 << 26)).unwrap();
  let recount = sized_by(&mut imported.index, &mut store, &|index, store| {
    Box::new(whole_texts(index, store))
  });
  eprintln!("window {window}: sized once, {recount:?}");
  imported.index.rows().seal_all(&mut store).unwrap();
  let revisions: u64 = [Log::Changelog, Log::Manifest]
    .iter()
    .map(|log| imported.index.len(&store, *log))
    .chain(
      imported
        .index
        .file_logs(&store)
        .map(|path| imported.index.len(&store, Log::File(path))),
    )
    .map(u64::from)
    .sum();
  let mut streaming = crate::render::Streaming::default();
  streaming.set_step_copy(copy);
  let mut source = whole_texts(&imported.index, &store);
  let mut out = Vec::new();
  loop {
    crate::render::answer_want(&mut streaming, &mut source).unwrap();
    if !streaming
      .step(&imported.index, &store, &mut room(), &mut out)
      .unwrap()
    {
      break;
    }
  }
  let tally = streaming.take_tally();
  let gathered = streaming.take_gather_trace();
  check_gathered((&store, copy), &gathered);
  eprintln!(
    "window {window}, {copy:?}: {revisions} revisions over {} runs; {tally:?}; {} gathering steps",
    imported.index.rows().run_tables().len(),
    gathered.len()
  );
  StockStreamed {
    revisions,
    out,
    tally,
    gathered,
  }
}

/// The gathering's rule (main 01a20182's ruling of 2026-11-27 22:13), held of every step in `gathered` over `store` and
/// `copy`: a step its budget ended spent at least the budget less one row's or one read's charge (`render::row_charge`,
/// `render::read_charge`: no step ends early); and every step read at most one table its walks met.
fn check_gathered(
  (store, copy): (&ContentStore, crate::render::StepCopy),
  gathered: &[crate::render::GatherTraced],
) {
  let (row, read) = (
    copy.row.max(crate::render::row_charge()),
    crate::render::read_charge(store, copy.line),
  );
  for (at, step) in gathered.iter().enumerate() {
    if step.ended == crate::render::GatherEnd::Budget {
      let spent = step.rows * row + step.reads * read;
      assert!(
        spent >= copy.bytes.saturating_sub(row.max(read)),
        "step {at} ended early: {spent} B of {} ({step:?}, a row {row} B, a read {read} B)",
        copy.bytes
      );
    }
    assert!(
      step.reads <= step.tables,
      "step {at} read a table twice: {step:?}"
    );
  }
}

/// Measured: a stream's gathering in release on the MacBook at 1eed2782a (main 01a20182's ask of 2026-11-27 22:13; the
/// scratch probe's log `~/.local/state/w-interop-logs/probe-step-time2.log`): the 25 gathering steps its budget ended
/// over five streams of [`stock_history`] at the server's layout, 5,205 rows in 439,955 ns (84.5 ns a row, reads among
/// them), the copy rate 57.1 GB/s (the best of eight copies of 64 MiB).
const MEASURED_GATHERING: (u64, u64, u64) = (5_205, 439_955, 57_090_000_000);

/// Goal 93, hg's whole-history gap, the row's learned cost (main 01a20182's ruling of 2026-11-27 23:39: a measured gap
/// fixed now; its red, a gathering step past its slice by more than one row's learned cost). Do: learn a row's cost from
/// the measured gathering ([`MEASURED_GATHERING`], `render::RowCost`) and stream a history stock `hg` makes at the
/// server's layout, each row charged that cost. Expect every gathering step its budget ended to take, at the measured
/// cost a row and a read's charge at the measured copy rate, its slice (94,797 B at that rate) and one row's or one
/// read's cost at most (a step judges each row before it, so only a table its last row's walk opens passes the budget);
/// and the gathering's rule held ([`check_gathered`]). Red before: a row charged its held form's 180 bytes, so a
/// step gathered about 158 rows, about 13 µs against a 1.66 µs slice. Skips, saying so, where stock `hg` does not run.
#[test]
fn a_streams_gathering_steps_are_held_to_their_slice_at_the_learned_row_cost() {
  let Some(mut dot) = stock_history("learned-rows") else {
    eprintln!(
      "SKIPPED a_streams_gathering_steps_are_held_to_their_slice_at_the_learned_row_cost: no `hg` here"
    );
    return;
  };
  let (rows, ns, rate) = MEASURED_GATHERING;
  let mut cost = crate::render::RowCost::default();
  cost.observe((rows, ns));
  let (window, unlearned) = SERVER_LAYOUT;
  let line = unlearned.line;
  let copy = crate::render::StepCopy {
    row: cost.row_bytes(0, (rate, unlearned.bytes)),
    ..unlearned
  };
  let streamed = stock_streamed_at(&mut dot, (window, copy));
  let store = ContentStore::new(1 << 26, window).unwrap();
  let read_ns = crate::render::read_charge(&store, line) * 1_000_000_000 / rate;
  let (row_ns, slice_ns) = (ns / rows, copy.bytes * 1_000_000_000 / rate);
  eprintln!(
    "learned: a row {} B ({row_ns} ns), a read {read_ns} ns, the slice {slice_ns} ns",
    copy.row
  );
  let budgeted: Vec<_> = streamed
    .gathered
    .iter()
    .filter(|step| step.ended == crate::render::GatherEnd::Budget)
    .collect();
  assert!(!budgeted.is_empty(), "some step its budget ended");
  for step in budgeted {
    let took = step.rows * row_ns + step.reads * read_ns;
    assert!(
      took <= slice_ns + row_ns.max(read_ns),
      "a gathering step past its slice: {took} ns at the measured costs against {slice_ns} ns ({step:?})"
    );
  }
}

/// The tests' clock in nanoseconds, from its first reading: what a timed stream's steps are timed by
/// (`render::StepCopy::clock`).
fn test_now_ns() -> u64 {
  static BEGAN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
  let elapsed = BEGAN.get_or_init(std::time::Instant::now).elapsed();
  u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// This machine's memcpy rate, bytes a second: the best of eight copies of 64 MiB, as the boot profile measures one.
fn memcpy_rate() -> u64 {
  let (source, mut target) = (vec![7_u8; 64 << 20], vec![0_u8; 64 << 20]);
  let best = (0..8)
    .map(|_| {
      let began = std::time::Instant::now();
      target.copy_from_slice(&source);
      std::hint::black_box(&target);
      began.elapsed().as_nanos()
    })
    .min()
    .unwrap();
  u64::try_from((64_u128 << 20) * 1_000_000_000 / best.max(1)).unwrap()
}

/// The boot probe's first cost a row, nanoseconds, measured as the daemon measures it (`config::hg_gather_row_ns`):
/// the probe history in `window`'s windows gathered in steps of `copy` at the copy rate `rate`
/// ([`crate::gather_probe::GatherProbe::learn`]), timed by the tests' clock.
fn probe_row_ns(window: usize, copy: crate::render::StepCopy, rate: u64) -> u64 {
  let probe = crate::gather_probe::GatherProbe::new(window).unwrap();
  let timed = crate::render::StepCopy {
    clock: Some(test_now_ns),
    ..copy
  };
  probe.learn(timed, rate).unwrap().ns_a_row().unwrap()
}

/// Goal 93, the row cost's first value (main 01a20182's ruling of 2026-11-28 00:46: a measured gap fixed now; its red, a
/// fresh daemon's first gathering step held to its slice plus one row's cost). Do: measure the boot probe's cost a row
/// ([`probe_row_ns`], `gather_probe`) and this machine's copy rate; stream a history stock `hg` makes at the server's
/// layout, a fresh shard's first stream (no step of its own measured), each row charged the probe's cost, every step
/// timed. Expect the gathering steps its budget ended to take, at their median, their slice (94,797 B at the copy rate)
/// and one row's probed cost at most. Red before: the first value derived from a row's cache lines (640 B), about ten
/// times low, the first stream's p50 11,792 ns against a 2,428 ns slice (release, the MacBook). Skips, saying so, where
/// stock `hg` does not run.
#[test]
fn a_shards_first_gathering_steps_are_held_to_their_slice_at_the_probes_first_cost() {
  let Some(mut dot) = stock_history("first-cost") else {
    eprintln!(
      "SKIPPED a_shards_first_gathering_steps_are_held_to_their_slice_at_the_probes_first_cost: no `hg` here"
    );
    return;
  };
  let (window, base) = SERVER_LAYOUT;
  let rate = memcpy_rate();
  let first_ns = probe_row_ns(window, base, rate);
  let copy = crate::render::StepCopy {
    row: crate::render::RowCost::default().row_bytes(first_ns, (rate, base.bytes)),
    clock: Some(test_now_ns),
    ..base
  };
  let mut store = ContentStore::new(1 << 26, window).unwrap();
  let mut imported = import(&mut dot, &mut store, Admission::new(1 << 26)).unwrap();
  sized_by(&mut imported.index, &mut store, &|index, store| {
    Box::new(whole_texts(index, store))
  });
  imported.index.rows().seal_all(&mut store).unwrap();
  let mut streaming = crate::render::Streaming::default();
  streaming.set_step_copy(copy);
  let mut source = whole_texts(&imported.index, &store);
  let (mut out, mut timed) = (Vec::new(), Vec::new());
  loop {
    crate::render::answer_want(&mut streaming, &mut source).unwrap();
    let began = test_now_ns();
    let more = streaming
      .step(&imported.index, &store, &mut room(), &mut out)
      .unwrap();
    let took = test_now_ns() - began;
    let budgeted = streaming
      .take_gather_trace()
      .iter()
      .any(|step| step.ended == crate::render::GatherEnd::Budget);
    if budgeted {
      timed.push(took);
    }
    if !more {
      break;
    }
  }
  timed.sort_unstable();
  let slice_ns = base.bytes * 1_000_000_000 / rate;
  let p50 = timed[timed.len() / 2];
  eprintln!(
    "first cost: {first_ns} ns a row ({} B at {rate} B/s); {} budget-ended gathering steps, p50 {p50} ns, most {:?}; \
     the slice {slice_ns} ns",
    copy.row,
    timed.len(),
    timed.last()
  );
  assert!(
    p50 <= slice_ns + first_ns,
    "a fresh shard's gathering steps past their slice: p50 {p50} ns against {slice_ns} ns and a row's {first_ns}"
  );
}

/// Goal 93, hg's whole-history gap (main 01a20182's ruling of 2026-11-27 22:13: hg-src's index stage took a step a row,
/// 238,557 steps and 524,131 reads, its gathering charged a whole window a read). Do: stream a history stock `hg`
/// makes, sized and sealed, at the server's layout ([`SERVER_LAYOUT`]: a 256 KiB window, a 94,797-byte step) and at the
/// tests' window (48 runs and more) at that step. Expect at each: every gathering step its budget ended to have spent the
/// budget less one charge at least, and every step to read a table its walks met once at most ([`check_gathered`]); at
/// the server's layout, the index stage's steps under half the revisions and its reads at most one a revision. Red
/// before: a read charged the window, so at the server's layout a step gathered one row (1,221 index steps, 3,755
/// reads for 1,200 revisions), and on the tests' layout each log's end searched every run for the next log (971
/// reads). Skips, saying so, where stock `hg` does not run.
#[test]
fn a_streams_gathering_spends_each_step_and_reads_a_table_once() {
  let Some(mut dot) = stock_history("gathering") else {
    eprintln!("SKIPPED a_streams_gathering_spends_each_step_and_reads_a_table_once: no `hg` here");
    return;
  };
  let server = stock_streamed_at(&mut dot, SERVER_LAYOUT);
  // The tests' window at the server's budget: 55 runs and steps its budget ends (at [`STEP_BYTES`] one step gathers it
  // all).
  let test = stock_streamed_at(&mut dot, (WINDOW, SERVER_LAYOUT.1));
  for streamed in [&server, &test] {
    assert!(streamed.out.starts_with(b"0\n"), "the stream served");
    assert!(
      streamed
        .gathered
        .iter()
        .any(|step| step.ended == crate::render::GatherEnd::Budget),
      "some step ended by its budget: the rule held of some"
    );
  }
  let (revisions, index) = (server.revisions, server.tally.index);
  assert!(
    index.steps * 2 < revisions && index.reads <= revisions,
    "at the server's layout, {index:?} for {revisions} revisions"
  );
}

/// Goal 93, hg's whole-history gap (main 01a20182's ruling of 2026-11-27 16:23): a stream's steps and the content
/// store's reads, counted by stage (`render::StageTally`). Do: with each of `fixtures/state`'s repositories imported and
/// its secret roots dropped, stream it a step at a time to its end in one room, then take the tally. Expect every step
/// counted once in some stage; the count walk a step a revision, and the index rows no more steps (a run a step since
/// the cut after these counts); and every content store read made inside a step counted in its stage (`ContentStore::reads`, which
/// counts contents and windows, not an index's rows; here the chunks come from the test's texts, so none). What the
/// tally is for: the per-revision cost of each walk, which the cuts after it bound.
#[test]
fn a_streams_steps_and_reads_are_counted_by_stage() {
  for name in ["amended-root", "divergent", "states"] {
    let (imported, store) = imported_sized(name);
    let mut streaming = crate::render::Streaming::default();
    let mut source = whole_texts(&imported.index, &store);
    let mut out = Vec::new();
    let (mut steps, mut read) = (0u64, 0u64);
    loop {
      crate::render::answer_want(&mut streaming, &mut source).unwrap();
      steps += 1;
      let before = store.reads();
      let more = streaming
        .step(&imported.index, &store, &mut room(), &mut out)
        .unwrap();
      read += store.reads() - before;
      if !more {
        break;
      }
    }
    let tally = streaming.take_tally();
    let counted = tally.count.steps + tally.index.steps + tally.data.steps + tally.other.steps;
    eprintln!("{name}: {steps} steps; {tally:?}");
    assert_eq!(counted, steps, "{name}: every step counted once");
    assert_eq!(
      tally.count,
      crate::render::Tally::default(),
      "{name}: no count walk, the head named from what the index kept (goal 93, cut 2)"
    );
    assert!(
      tally.index.steps > 0,
      "{name}: the index rows counted: {tally:?}"
    );
    assert_eq!(
      tally.count.reads + tally.index.reads + tally.data.reads + tally.other.reads,
      read,
      "{name}: every read inside a step counted in its stage"
    );
    assert_eq!(
      streaming.take_tally(),
      crate::render::StageTally::default(),
      "{name}: taken whole"
    );
  }
}

/// A-745 (stream clones in slices). Do: with each of `fixtures/state`'s repositories imported and its secret roots
/// dropped, ask `stream_out` whole within one room and a step at a time (`render::Streaming`), each step given a room of
/// its own; find the least room each way. Expect each step to need less room than the whole answer, and the steps'
/// bytes the whole answer's, byte for byte.
#[test]
fn a_stream_clone_is_sent_a_row_at_a_time_each_within_its_own_room() {
  use super::super::stream::stream_out;
  for name in ["amended-root", "divergent", "states"] {
    let (imported, store) = imported_sized(name);
    let public: Vec<PhaseHead> = imported
      .phase_roots
      .iter()
      .filter(|root| root.phase != Phase::Secret)
      .copied()
      .collect();
    let state = State {
      roots: &public,
      ..state_of(&imported)
    };
    let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
    let mut whole = Vec::new();
    stream_out(
      &view,
      &mut whole_texts(&imported.index, &store),
      &mut room(),
      &mut whole,
    )
    .unwrap();
    let stepped = |each: u64| -> Option<Vec<u8>> {
      let mut streaming = crate::render::Streaming::default();
      let mut source = whole_texts(&imported.index, &store);
      let mut out = Vec::new();
      loop {
        crate::render::answer_want(&mut streaming, &mut source).ok()?;
        if !streaming
          .step(&imported.index, &store, &mut Admission::new(each), &mut out)
          .ok()?
        {
          break;
        }
      }
      Some(out)
    };
    let least = |takes: &dyn Fn(u64) -> bool| {
      let (mut low, mut high) = (0_u64, 1_u64 << 24);
      while high - low > 1 {
        let middle = low + (high - low) / 2;
        if takes(middle) {
          high = middle;
        } else {
          low = middle;
        }
      }
      high
    };
    let whole_room = least(&|each| {
      stream_out(
        &view,
        &mut whole_texts(&imported.index, &store),
        &mut Admission::new(each),
        &mut Vec::new(),
      )
      .is_ok()
    });
    let step_room = least(&|each| stepped(each).is_some());
    assert!(
      step_room < whole_room,
      "{name}: a step took {step_room}, the whole {whole_room}"
    );
    assert_eq!(stepped(step_room).unwrap(), whole, "{name}");
  }
}

/// Ada's no-allocation rule and goal 93's clone (found in the code, 2026-11-20: a clone sent every manifest as its whole
/// text against the null base, about 57,000 texts of up to 179 KB for hg's own history, each rebuilt from its chain on
/// the server and diffed again by the client). Do: import each of `fixtures/state`'s repositories, its manifests kept
/// as deltas (A-729), and clone each view that serves every changeset by its links; rebuild every manifest the answer
/// carries from its base as a client does, each checked against its node. Expect every text to rebuild to its node,
/// and some manifest sent as its stored delta against the one sent before it rather than whole.
#[test]
fn a_clone_sends_a_manifest_kept_as_a_delta_as_that_delta() {
  let mut deltas = 0usize;
  for name in ["amended-root", "divergent", "states"] {
    let (imported, store) = imported(name);
    let view = Indexed::new(
      &imported.index,
      &store,
      state_of(&imported),
      (UNSTEPPED, &mut room()),
    )
    .unwrap()
    .answering_from_its_texts();
    if !view.serves_every_changeset() {
      continue;
    }
    let outgoing = pull::outgoing(&view, b"", b"", &mut room()).unwrap();
    let packed = changegroup(&view, &outgoing, Version::V03, &mut room()).unwrap();
    let packed = Changegroup::decode(&packed, Version::V03, &mut room()).unwrap();
    let mut texts: BTreeMap<Node, Vec<u8>> = BTreeMap::new();
    for revision in packed.group(&packed.manifests) {
      let base: &[u8] = if revision.base == NULL_NODE {
        &[]
      } else {
        deltas += 1;
        texts
          .get(&revision.base)
          .map(Vec::as_slice)
          .expect("a base sent before")
      };
      let text = delta::apply(base, revision.data, &mut room()).unwrap();
      node::check(&revision.node, &revision.p1, &revision.p2, &text).unwrap();
      texts.insert(revision.node, text);
    }
  }
  assert!(deltas > 0, "every manifest was sent whole");
}

/// A changeset store keeping each revision after a log's first as a delta against the one before it: one hunk replacing
/// the bytes the two texts do not share at their ends (an `mpatch` edit, the store's one form), the first whole.
struct Deltas<'s> {
  whole: WholeTexts<'s>,
  edits: BTreeMap<[u8; 32], Vec<u8>>,
  delta_bytes: u64,
}

impl crate::render::StoredSource for Deltas<'_> {
  fn rows(
    &mut self,
    logs: &[(Vec<u8>, Vec<Node>)],
  ) -> Option<Vec<Vec<Option<crate::render::StoredRevision>>>> {
    logs
      .iter()
      .map(|(log, nodes)| self.log_rows(log, nodes))
      .collect()
  }

  fn chunks(&mut self, places: &[crate::render::StoredPlace]) -> Option<Vec<Vec<u8>>> {
    places
      .iter()
      .map(|place| {
        self
          .edits
          .get(&place.payload)
          .cloned()
          .or_else(|| self.whole.texts.get(&place.payload).cloned())
      })
      .collect()
  }
}

impl Deltas<'_> {
  /// One log's rows ([`crate::render::StoredSource::rows`]): after its first, each revision kept as an edit against the
  /// one before it.
  fn log_rows(
    &mut self,
    log: &[u8],
    nodes: &[Node],
  ) -> Option<Vec<Option<crate::render::StoredRevision>>> {
    let wholes = self.whole.log_rows(log, nodes)?;
    let mut rows = Vec::with_capacity(wholes.len());
    let mut before: Option<([u8; 32], Vec<u8>)> = None;
    for row in wholes {
      let row = row?;
      let text = self.whole.texts.get(&row.text)?.clone();
      let stored = match &before {
        Some((base, base_text)) if *base != row.text => {
          let start = base_text
            .iter()
            .zip(&text)
            .take_while(|(a, b)| a == b)
            .count();
          let tail = base_text[start..]
            .iter()
            .rev()
            .zip(text[start..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
          let (end, data) = (base_text.len() - tail, &text[start..text.len() - tail]);
          let mut edit = Vec::new();
          for field in [start, end, data.len()] {
            edit.extend_from_slice(&u32::try_from(field).ok()?.to_be_bytes());
          }
          edit.extend_from_slice(data);
          let place = *blake3::hash(&edit).as_bytes();
          let len = u64::try_from(edit.len()).ok()?;
          self.edits.insert(place, edit);
          crate::render::StoredRevision {
            text: row.text,
            base: Some(*base),
            place: crate::render::StoredPlace {
              payload: place,
              offset: 0,
              len,
              chunk: false,
            },
          }
        }
        _ => row,
      };
      self.delta_bytes = self.delta_bytes.saturating_add(stored.place.len);
      before = Some((row.text, text));
      rows.push(Some(stored));
    }
    Some(rows)
  }
}

/// Goal 93 perf (main's ruling of 2026-11-21 00:30: a stream sends each revision as its stored delta against its stored
/// base, read in place, never a text made whole). Do: stream the `states` repository (its secret root dropped) from a
/// store keeping each revision after a log's first as a delta, and from one keeping every revision whole; read every
/// streamed revlog back with the revlog reader, each text held to its node. Expect: the delta stream's chunk bytes the
/// store's delta bytes plus one marker a chunk (so its bytes within the deltas, the entries and the file lines), fewer
/// bytes than the whole stream, and every revision read back.
#[test]
fn a_stream_sends_each_revision_as_the_store_keeps_it_within_its_delta_bytes() {
  use super::super::stream::stream_out;
  let (whole_imported, whole_store) = imported_sized("states");
  let whole = public_stream(&whole_imported, &whole_store);
  let (mut imported, mut store) = imported("states");
  sized_by(&mut imported.index, &mut store, &|index, store| {
    Box::new(Deltas {
      whole: whole_texts(index, store),
      edits: BTreeMap::new(),
      delta_bytes: 0,
    })
  });
  let public: Vec<PhaseHead> = imported
    .phase_roots
    .iter()
    .filter(|root| root.phase != Phase::Secret)
    .copied()
    .collect();
  let state = State {
    roots: &public,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut deltas = Deltas {
    whole: whole_texts(&imported.index, &store),
    edits: BTreeMap::new(),
    delta_bytes: 0,
  };
  let mut answer = Vec::new();
  stream_out(&view, &mut deltas, &mut room(), &mut answer).unwrap();
  let (status, sent) = streamed(&answer);
  assert_eq!(status, b"0");
  let entries: usize = sent
    .iter()
    .filter(|(name, _)| name.ends_with(b".i"))
    .map(|(_, bytes)| bytes.len())
    .sum();
  let chunks: usize = sent
    .iter()
    .filter(|(name, _)| name.ends_with(b".d"))
    .map(|(_, bytes)| bytes.len())
    .sum();
  let revisions = entries / 64;
  // Read once, by the writing: the count walk is the sizing's, before (goal 93, cut 2).
  let delta_bytes = usize::try_from(deltas.delta_bytes).unwrap();
  assert!(
    chunks <= delta_bytes + revisions,
    "chunks {chunks}, deltas {delta_bytes}, revisions {revisions}"
  );
  assert!(
    answer.len() < whole.len(),
    "{} against the whole {}",
    answer.len(),
    whole.len()
  );
  // Every revlog read back: each text rebuilt through its chain and held to its node by the reader.
  for (name, index_bytes) in sent.iter().filter(|(name, _)| name.ends_with(b".i")) {
    let data_name = [&name[..name.len() - 2], b".d"].concat();
    let data = sent
      .iter()
      .find(|(sent_name, _)| *sent_name == data_name)
      .map_or(&[][..], |(_, bytes)| bytes.as_slice());
    let log = crate::revlog::Revlog::open(index_bytes, data, &mut room()).unwrap();
    for rev in 0..log.len() {
      log.text(rev, &mut room()).unwrap_or_else(|refused| {
        panic!("{:?} rev {rev}: {refused:?}", String::from_utf8_lossy(name))
      });
    }
  }
}

/// A changeset store that counts what a stream asks of it, answering through `inner`.
struct Counted<S> {
  inner: S,
  rows: usize,
  chunks: usize,
}

impl<S: crate::render::StoredSource> crate::render::StoredSource for Counted<S> {
  fn rows(
    &mut self,
    logs: &[(Vec<u8>, Vec<Node>)],
  ) -> Option<Vec<Vec<Option<crate::render::StoredRevision>>>> {
    self.rows += 1;
    self.inner.rows(logs)
  }

  fn chunks(&mut self, places: &[crate::render::StoredPlace]) -> Option<Vec<Vec<u8>>> {
    self.chunks += 1;
    self.inner.chunks(places)
  }
}

/// Shape: the file logs of [`a_stream_asks_the_store_by_the_room_not_by_the_log`]'s repository, many beside its three
/// other logs, so an ask a log stands out.
const MANY_LOGS: u64 = 64;

/// Goal 93 perf (main's order of 2026-11-21 05:06: the stream clone ~37x slower than stock; r20 on 94c1696bb, hg-src:
/// the serving shard idle half the stream, waiting on one store ask a log, both passes, about 12,000 of them, each a turn
/// with its view made afresh). Do: build a repository of one changeset and [`MANY_LOGS`] file logs of one revision
/// each, sized as a landing sizes it ([`sized_whole`]); stream it whole, in a room that holds it, from a store that
/// counts its asks. Expect the store asked for rows once and for chunks once, by the writing (the count walk, a second
/// pass of each, is gone from the stream: goal 93, cut 2), whatever the logs; and the same bytes as the stream
/// made a step at a time in a room that holds one log's rows or one chunk (which asks more).
#[test]
fn a_stream_asks_the_store_by_the_room_not_by_the_log() {
  use super::super::stream::stream_out;
  let mut built = build(
    &[Made {
      parents: [None, None],
      root: None,
      marker: None,
      bookmark: false,
    }],
    false,
  );
  for at in 0..MANY_LOGS {
    let path = format!("file-{at:03}").into_bytes();
    let text = format!("text of file {at}\n").into_bytes();
    let revision = NewRevision {
      node: node::compute(&NULL_NODE, &NULL_NODE, &text).unwrap(),
      p1: NULL_NODE,
      p2: NULL_NODE,
      link: built.nodes[0],
      flags: 0,
      len: u64::try_from(text.len()).unwrap(),
      bytes: built.store.put(&text).unwrap(),
      block: None,
    };
    built
      .index
      .append_revisions(&mut built.store, Log::File(&path), &[revision])
      .unwrap();
  }
  sized_whole(&mut built.index, &mut built.store);
  let view = view_of(&built, true);
  let mut counted = Counted {
    inner: whole_texts(&built.index, &built.store),
    rows: 0,
    chunks: 0,
  };
  let mut answer = Vec::new();
  stream_out(&view, &mut counted, &mut room(), &mut answer).unwrap();
  let (status, sent) = streamed(&answer);
  assert_eq!(status, b"0");
  // The same stream a step at a time in a small room, its batches a log or a chunk each: the same bytes.
  let mut streaming = crate::render::Streaming::default();
  let mut small = Counted {
    inner: whole_texts(&built.index, &built.store),
    rows: 0,
    chunks: 0,
  };
  let mut stepped = Vec::new();
  loop {
    crate::render::answer_want(&mut streaming, &mut small).unwrap();
    if !streaming
      .step(
        &built.index,
        &built.store,
        &mut Admission::new(SMALL_ROOM),
        &mut stepped,
      )
      .unwrap()
    {
      break;
    }
  }
  assert_eq!(stepped, answer, "the stream asked a log at a time");
  assert!(
    small.rows > counted.rows,
    "a small room asked {} times",
    small.rows
  );
  assert_eq!(
    (
      sent
        .iter()
        .filter(|(name, _)| name.ends_with(b".i"))
        .count(),
      counted.rows,
      counted.chunks
    ),
    // The file logs and the changelog: `build`'s changesets name no manifest, so no manifest log is written. One ask
    // of each kind: the send's alone, the count walk gone from the stream (goal 93, cut 2; two of each before).
    (usize::try_from(MANY_LOGS).unwrap() + 1, 1, 1),
    "(index files, row asks, chunk asks)"
  );
}

/// Shape: a step's room small enough that a batch holds one log's rows or one chunk, large enough for an entry.
const SMALL_ROOM: u64 = 1 << 8;

/// A-767 C1 (main's ruling (A) of 2026-11-21: lookup's `.hgtags` through the changeset store). Do: over `hidden-tag`
/// (`make-state-fixtures.sh`: a visible head whose `.hgtags` tags the root `seen`, and a pruned, hidden head whose
/// `.hgtags` alone tags `hidden-only`), read the heads' `.hgtags` from the store and look up both names. Expect one want
/// of rows naming only the visible head's `.hgtags` revision, then one of texts; `seen` the root, as stock 7.2's `hg log
/// -r seen` resolved it; `hidden-only` unknown, its hidden head's `.hgtags` never read.
#[test]
fn a_tag_only_a_hidden_head_carries_is_unknown_and_the_tags_are_read_in_one_round() {
  use super::super::lookup::{TagsRead, lookup};
  use crate::render::Want;
  let (imported, store) = imported("hidden-tag");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap()
  .answering_from_its_texts();
  let mut tags = TagsRead::begin(&view, &mut room()).unwrap();
  let mut asks = Vec::new();
  while let Some(want) = tags.wants().cloned() {
    tags.give(view.stored_now(&want).unwrap());
    asks.push(want);
  }
  assert_eq!(asks.len(), 2, "one want of rows, one of texts: {asks:?}");
  match &asks[0] {
    Want::Rows { logs } => {
      assert_eq!(logs.len(), 1);
      assert_eq!(logs[0].0, b".hgtags");
      assert_eq!(logs[0].1.len(), 1, "the visible head's .hgtags alone");
    }
    other => panic!("rows first, not {other:?}"),
  }
  let answer = |key: &str| {
    let mut out = Vec::new();
    lookup(&view, Some(&tags), key.as_bytes(), &mut room(), &mut out).unwrap();
    String::from_utf8(out).unwrap()
  };
  assert_eq!(
    answer("seen"),
    "1 c3daaa7ea5f5d20902f12c53611fefce7e15cefa\n"
  );
  assert_eq!(answer("hidden-only"), "0 unknown revision 'hidden-only'\n");
}

/// A-767 C1 (main's ruling (A)). Do: over `states`, whose heads hold no `.hgtags`, begin reading the tags over a view
/// that answers the store only between steps, and look up a name nothing has, in a whole answer too. Expect nothing
/// asked of the store and the name unknown in 7.2's words.
#[test]
fn a_repository_without_hgtags_asks_the_store_nothing_for_a_lookup() {
  use super::super::lookup::{TagsRead, lookup};
  let (imported, store) = imported("states");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap();
  let tags = TagsRead::begin(&view, &mut room()).unwrap();
  assert_eq!(tags.wants(), None);
  let mut out = Vec::new();
  lookup(&view, Some(&tags), b"nothing", &mut room(), &mut out).unwrap();
  assert_eq!(out, b"0 unknown revision 'nothing'\n");
  let whole = TagsRead::now(&view, &mut room()).unwrap();
  assert_eq!(whole.wants(), None);
}

/// A-767 C1 (main's ruling (A): one round of wants for all the names a batch looks up). Do: over `hidden-tag`, answer
/// a `batch` of two lookups that reach the tags, its view answering the store only between steps, its wants answered by
/// the caller. Expect the batch to wait on the store once, two asks in all (rows, texts) for both lookups, and its
/// answer `seen`'s node then `nope` unknown.
#[test]
fn a_batch_of_lookups_reads_the_tags_once() {
  use super::super::session::{Batch, BatchStep, Transport};
  use crate::render::StoreWants;
  let (imported, store) = imported("hidden-tag");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap();
  let answering = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap()
  .answering_from_its_texts();
  let mut batch = Batch::begin(b"lookup key=seen;lookup key=nope", &mut room()).unwrap();
  let mut waits = 0;
  let mut asks = 0;
  let answer = loop {
    match batch.step(&view, Transport::Ssh, &mut room()).unwrap() {
      BatchStep::Store => {
        waits += 1;
        while let Some(want) = batch.wants().cloned() {
          asks += 1;
          match answering.stored_now(&want).unwrap() {
            super::super::getbundle::Given::Rows(rows) => batch.give_rows(rows),
            super::super::getbundle::Given::Texts(texts) => batch.give_texts(texts),
            other => panic!("a .hgtags read is given rows or texts, not {other:?}"),
          }
        }
      }
      BatchStep::Answered(answer) => break answer,
      BatchStep::Push(_) => panic!("no pushkey call"),
    }
  };
  assert_eq!((waits, asks), (1, 2));
  assert_eq!(
    String::from_utf8(answer).unwrap(),
    "1 c3daaa7ea5f5d20902f12c53611fefce7e15cefa\n;0 unknown revision 'nope'\n"
  );
}

/// Main 01a20182's order of 2026-11-22 10:40 (CI 45037561866: a stream clone of Mercurial's 57,054-changeset history
/// spun its shard past a second, the changelog's nodes gathered for one ask in one step). Do: build a line of five
/// times [`crate::render::rows_a_step`] changesets; stream it whole, and again a step at a time. Expect the same bytes;
/// and at least four steps that only gather an ask's nodes (no bytes written, nothing asked yet), so no step reads more
/// than a content window's worth of rows. Red before: none, the whole changelog gathered in one step.
#[test]
fn a_streams_ask_for_a_long_logs_rows_is_gathered_a_window_a_step() {
  use super::super::stream::stream_out;
  let probe = build(&[], false);
  let long = usize::try_from(crate::render::rows_a_step(&probe.store) * 5).unwrap();
  let line: Vec<Made> = (0..long)
    .map(|rev| Made {
      parents: [rev.checked_sub(1), None],
      root: None,
      marker: None,
      bookmark: false,
    })
    .collect();
  let mut built = build(&line, false);
  sized_whole(&mut built.index, &mut built.store);
  let view = view_of(&built, true);
  let mut whole = Vec::new();
  stream_out(
    &view,
    &mut whole_texts(&built.index, &built.store),
    &mut room(),
    &mut whole,
  )
  .unwrap();
  let mut streaming = crate::render::Streaming::default();
  let mut source = whole_texts(&built.index, &built.store);
  let (mut stepped, mut gathering) = (Vec::new(), 0);
  loop {
    crate::render::answer_want(&mut streaming, &mut source).unwrap();
    let before = stepped.len();
    let more = streaming
      .step(&built.index, &built.store, &mut room(), &mut stepped)
      .unwrap();
    if !more {
      break;
    }
    if stepped.len() == before && streaming.wants().is_none() {
      gathering += 1;
    }
  }
  assert_eq!(stepped, whole);
  assert!(
    gathering >= 4,
    "{gathering} steps gathered a {long}-changeset log's ask"
  );
}

/// Main 01a20182's order of 2026-11-22 10:40 (CI 45037561866: a clone of some heads of Mercurial's 57,054-changeset
/// history made its changesets' and manifests' groups whole in its walk's begin, 4.1 s in a debug build, and its shard
/// was killed for spinning). Do: over `states`' served view, begin the walk of a pull whose client holds the first
/// changeset (by the changesets that name each revision, not the links), then step it to its end. Expect the begin to
/// lend no text; no step to lend more than two (a changeset's and its manifest's); and the changegroup the one the
/// oracle makes whole. Red before: the begin lent every missing changeset's and manifest's text.
#[test]
fn a_pull_walked_by_its_changesets_lends_no_text_in_its_begin_and_two_at_most_a_step() {
  let (imported, store) = imported("states");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap()
  .answering_from_its_texts();
  let lent = |view: &Indexed<'_>| {
    let lends = view.lends();
    lends.in_place + lends.copied
  };
  let outgoing = pull::Outgoing {
    heads: vec![view.count() - 1],
    common: vec![0],
    missing: (1..view.count()).map(|rev| rev..rev + 1).collect(),
  };
  let before = lent(&view);
  let mut walk =
    super::super::getbundle::Walk::begin(&view, &outgoing, Version::V03, &mut room()).unwrap();
  assert_eq!(lent(&view), before, "the begin lent no text");
  let (mut out, mut most) = (Vec::new(), 0);
  loop {
    let at = lent(&view);
    let more = walk.step(&view, &mut room(), &mut out).unwrap();
    most = most.max(lent(&view) - at);
    if !more {
      break;
    }
  }
  assert!(most <= 2, "a step lent {most} texts");
  let whole =
    super::super::getbundle::named_changegroup_whole(&view, &outgoing, Version::V03, &mut room())
      .unwrap();
  assert_eq!(out, whole);
}

/// A view's reads of its history counted: each revision's node, parents, branch or close a step asked for.
struct ReadCounted<'v> {
  /// The view read.
  view: &'v Indexed<'v>,
  /// The reads.
  reads: core::cell::Cell<u64>,
  /// Whether a node prefix is read by node through the view (`Repository::changesets_prefixed`), else walked.
  by_node: bool,
}

impl ReadCounted<'_> {
  /// Counts one read.
  fn read(&self) {
    self.reads.set(self.reads.get() + 1);
  }
}

impl Repository for ReadCounted<'_> {
  fn count(&self) -> Rev {
    self.view.count()
  }
  fn markers(&self) -> impl Iterator<Item = crate::obsmarkers::Marker<'_>> {
    self.view.markers()
  }
  fn node(&self, rev: Rev) -> Option<Node> {
    self.read();
    self.view.node(rev)
  }
  fn rev(&self, node: &Node) -> Option<Rev> {
    self.view.rev(node)
  }
  fn parents(&self, rev: Rev) -> [Option<Rev>; 2] {
    self.read();
    self.view.parents(rev)
  }
  fn branch(&self, rev: Rev) -> &[u8] {
    self.read();
    self.view.branch(rev)
  }
  fn closes(&self, rev: Rev) -> bool {
    self.read();
    self.view.closes(rev)
  }
  fn maintained_branch_heads(&self) -> Option<Vec<Rev>> {
    self.view.maintained_branch_heads()
  }
  fn changesets_prefixed(&self, prefix: (&[u8], Option<u8>), most: usize) -> Option<Vec<Node>> {
    if self.by_node {
      self.view.changesets_prefixed(prefix, most)
    } else {
      None
    }
  }
  fn phase(&self, rev: Rev) -> Phase {
    self.view.phase(rev)
  }
  fn publishing(&self) -> bool {
    self.view.publishing()
  }
  fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
    self.view.bookmarks()
  }
  fn draft_roots(&self) -> impl Iterator<Item = Node> {
    self.view.draft_roots()
  }
  fn tags_file(&self, rev: Rev, admission: &mut Admission) -> Result<Option<Node>, Refusal> {
    self.view.tags_file(rev, admission)
  }
}

/// Shape: the reads of the history a branch-heads answer on one branch takes at most, whatever the history's length:
/// a few for each head (its node, its branch, whether it closes it).
const READS_A_HEAD: u64 = 8;

/// A line of five times [`crate::render::rows_a_step`] public changesets on `default`, built into an index.
fn a_long_line() -> Built {
  let probe = build(&[], false);
  let long = usize::try_from(crate::render::rows_a_step(&probe.store) * 5).unwrap();
  let line: Vec<Made> = (0..long)
    .map(|rev| Made {
      parents: [rev.checked_sub(1), None],
      root: None,
      marker: None,
      bookmark: false,
    })
    .collect();
  build(&line, false)
}

/// Goal 93 (main's ruling of 2026-11-23, CI 45127535742: a `lookup` of a branch name ran one 348 ms step on x86, the
/// whole history walked for its branch heads). Do: over a long line, look up `default`, counting the view's reads of
/// the history. Expect the line's tip; at most [`READS_A_HEAD`] reads; the index's kept heads answering. Red before:
/// `branch_tip` read every revision's branch, then walked every revision's parents.
#[test]
fn a_lookup_of_a_branch_name_reads_its_heads_not_the_history() {
  let built = a_long_line();
  let view = view_of(&built, true);
  let tags = super::super::lookup::TagsRead::now(&view, &mut room()).unwrap();
  let counted = ReadCounted {
    view: &view,
    reads: core::cell::Cell::new(0),
    by_node: true,
  };
  let answered = built.index.branch_heads().answered();
  let mut out = Vec::new();
  super::super::lookup::lookup(&counted, Some(&tags), b"default", &mut room(), &mut out).unwrap();
  let tip = view.node(view.count() - 1).unwrap();
  assert_eq!(out, format!("1 {}\n", hex(&tip)).into_bytes());
  assert!(
    counted.reads.get() <= READS_A_HEAD,
    "{} reads of a {}-changeset line",
    counted.reads.get(),
    view.count()
  );
  assert!(
    built.index.branch_heads().answered() > answered,
    "the kept heads answered"
  );
}

/// Goal 93 (main's ruling of 2026-11-23: `branchmap` whole took 155-161 ms of CPU a call on x86). Do: over a long line,
/// answer `branchmap`, counting the view's reads of the history. Expect the answer the walk gives; at most
/// [`READS_A_HEAD`] reads; the index's kept heads answering. Red before: every revision's parents and branch read.
#[test]
fn branchmap_over_a_long_line_reads_its_heads_not_the_history() {
  let built = a_long_line();
  let view = view_of(&built, true);
  let counted = ReadCounted {
    view: &view,
    reads: core::cell::Cell::new(0),
    by_node: true,
  };
  let answered = built.index.branch_heads().answered();
  let mut out = Vec::new();
  discovery::branchmap(&counted, &mut room(), &mut out).unwrap();
  let walked = discovery::walked_branch_head_revs(&view, &mut room()).unwrap();
  assert_eq!(walked, vec![view.count() - 1], "the line's one head");
  let tip = view.node(view.count() - 1).unwrap();
  assert_eq!(out, format!("default {}", hex(&tip)).into_bytes());
  assert!(
    counted.reads.get() <= READS_A_HEAD,
    "{} reads of a {}-changeset line",
    counted.reads.get(),
    view.count()
  );
  assert!(
    built.index.branch_heads().answered() > answered,
    "the kept heads answered"
  );
}

/// Goal 93 (changeset evolution: the kept heads of a view that leaves changesets out, read back past sealed chunks of
/// the index's endings). Do: build 9,000 changesets on three branches, merges and side heads among them, a draft root
/// at 5,000 (inside the second sealed chunk), a prune at 6,000 with draft descendants, and a secret root at 7,000;
/// view it, publishing and not. Expect the kept heads to answer, equal to the walk of the served view, and changesets
/// left out (the secret ones). Red before: no kept heads for such a view.
#[test]
fn a_long_views_kept_heads_read_back_past_sealed_endings() {
  const NAMES: [&[u8]; 3] = [b"default", b"stable", b"b2"];
  let count = 9_000_usize;
  let made: Vec<Made> = (0..count)
    .map(|rev| Made {
      parents: [
        (rev > 0).then(|| {
          if rev % 13 == 0 && rev > 1 {
            rev - 2
          } else {
            rev - 1
          }
        }),
        (rev % 7 == 0 && rev > 5).then(|| rev - 5),
      ],
      root: match rev {
        5_000 => Some(Phase::Draft),
        7_000 => Some(Phase::Secret),
        _ => None,
      },
      marker: (rev == 6_000).then_some(Obsoleted::Pruned),
      bookmark: false,
    })
    .collect();
  let branches: Vec<&[u8]> = (0..count).map(|rev| NAMES[rev / 50 % 3]).collect();
  let built = build_on(&made, false, &branches);
  for publishing in [false, true] {
    let view = view_of(&built, publishing);
    assert!(
      view.count() < u32::try_from(count).unwrap(),
      "the secret ones left out"
    );
    let walked = discovery::walked_branch_head_revs(&view, &mut room()).unwrap();
    assert!(!walked.is_empty());
    assert_eq!(view.maintained_branch_heads(), Some(walked));
  }
}

/// `key`'s `lookup` answer over `view`, its node prefixes read by node (`by_node`) or walked, and the reads it made.
fn looked_up(view: &Indexed<'_>, key: &[u8], by_node: bool) -> (Vec<u8>, u64) {
  let tags = super::super::lookup::TagsRead::now(view, &mut room()).unwrap();
  let counted = ReadCounted {
    view,
    reads: core::cell::Cell::new(0),
    by_node,
  };
  let mut out = Vec::new();
  super::super::lookup::lookup(&counted, Some(&tags), key, &mut room(), &mut out).unwrap();
  (out, counted.reads.get())
}

/// Shape: the longest node prefix [`a_node_prefixs_lookup_read_by_node_is_the_walks`] asks, in hexadecimal digits.
const PREFIX_DIGITS: usize = 12;

/// Goal 93 (main's order on CI arena-7: a `lookup`'s scan of every node, 91 ms wall of a begin on x86). Do: over a
/// long line, look up a prefix of every length from one to [`PREFIX_DIGITS`] digits of several nodes, the null node's
/// zeros, and a prefix nothing has, each read by node (`Repository::changesets_prefixed`) and walked. Expect the two
/// answers byte for byte the same, ambiguous ones among them.
#[test]
fn a_node_prefixs_lookup_read_by_node_is_the_walks() {
  let built = a_long_line();
  let view = view_of(&built, true);
  let mut keys: Vec<Vec<u8>> = vec![b"0".to_vec(), b"000".to_vec(), b"fffffffffff".to_vec()];
  for rev in (0..view.count()).step_by(17) {
    let node = hex(&view.node(rev).unwrap());
    for digits in 1..=PREFIX_DIGITS {
      keys.push(node.as_bytes()[..digits].to_vec());
    }
  }
  let mut ambiguous = 0;
  for key in &keys {
    let (by_node, _) = looked_up(&view, key, true);
    let (walked, _) = looked_up(&view, key, false);
    assert_eq!(by_node, walked, "lookup {}", String::from_utf8_lossy(key));
    ambiguous +=
      usize::from(walked.starts_with(b"0") && walked.windows(9).any(|w| w == b"ambiguous"));
  }
  assert!(ambiguous > 0, "some prefix was ambiguous");
}

/// Goal 93 (same). Do: over a long line, look up a twelve-digit prefix of its last node, read by node, then walked,
/// counting the view's reads of the history. Expect the same answer, the node; at most [`READS_A_HEAD`] reads by node;
/// and the walk reading every revision (the red before: `prefixed` walked every node).
#[test]
fn a_node_prefixs_lookup_reads_its_matches_not_the_history() {
  let built = a_long_line();
  let view = view_of(&built, true);
  let last = view.node(view.count() - 1).unwrap();
  let key = hex(&last).get(..PREFIX_DIGITS).unwrap().to_owned();
  let (by_node, reads) = looked_up(&view, key.as_bytes(), true);
  let (walked, walked_reads) = looked_up(&view, key.as_bytes(), false);
  assert_eq!(by_node, format!("1 {}\n", hex(&last)).into_bytes());
  assert_eq!(by_node, walked);
  assert!(
    reads <= READS_A_HEAD,
    "{reads} reads by node of a {}-changeset line",
    view.count()
  );
  assert!(
    walked_reads >= u64::from(view.count()),
    "the walk read every revision: {walked_reads}"
  );
}

/// What a fetch of `outgoing` over a view sent, each group's texts in order: the changesets', the manifests', and each
/// file group's name and texts.
type Sent = (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<(Vec<u8>, Vec<Vec<u8>>)>);

/// The texts a changegroup of `outgoing` in 7.2's third version carries over `view`, applying
/// manifest deltas against client-held `held_manifests` or manifests sent earlier in the group.
fn sent_over(
  view: &Indexed<'_>,
  outgoing: &pull::Outgoing,
  held_manifests: &BTreeMap<Node, Vec<u8>>,
) -> (Sent, BTreeMap<Node, Vec<u8>>) {
  let packed = changegroup(view, outgoing, Version::V03, &mut room()).unwrap();
  let packed = Changegroup::decode(&packed, Version::V03, &mut room()).unwrap();
  let texts = |revisions| {
    texts_of(&packed, revisions)
      .into_iter()
      .map(|(_, text)| text)
      .collect::<Vec<_>>()
  };
  let manifest_pairs = texts_of_over(&packed, &packed.manifests, held_manifests);
  let manifest_map: BTreeMap<Node, Vec<u8>> = manifest_pairs.iter().cloned().collect();
  let manifests: Vec<Vec<u8>> = manifest_pairs.into_iter().map(|(_, text)| text).collect();
  let files = packed
    .files
    .iter()
    .map(|group| (group.name.to_vec(), texts(&group.revisions)))
    .collect();
  ((texts(&packed.changelog), manifests, files), manifest_map)
}

/// What a clone and a pull of every changeset past the first sent over `imported`'s view, its changeset store answering
/// the changelog's and the manifests' texts from `saved`, and how many of those it answered.
fn clone_and_pull(
  imported: &Imported,
  store: &ContentStore,
  saved: BTreeMap<(Vec<u8>, Node), Vec<u8>>,
) -> (Sent, Sent, u64) {
  let view = Indexed::new(
    &imported.index,
    store,
    state_of(imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap()
  .answering_log_texts(saved);
  let clone = pull::outgoing(&view, b"", b"", &mut room()).unwrap();
  let common = hex(&view.node(0).unwrap());
  let pulled = pull::outgoing(&view, b"", common.as_bytes(), &mut room()).unwrap();
  let (clone_sent, clone_manifests) = sent_over(&view, &clone, &BTreeMap::new());
  let mut held_manifests = BTreeMap::new();
  if let Some((mf_node, _)) = view.changeset_meta(0)
    && let Some(mf_text) = clone_manifests.get(&mf_node)
  {
    held_manifests.insert(mf_node, mf_text.clone());
  }
  let (pull_sent, _) = sent_over(&view, &pulled, &held_manifests);
  (clone_sent, pull_sent, view.log_texts_answered())
}

/// Every changeset's and manifest's text `index` holds, by (log path, node), and the objects their rows name.
fn log_texts_and_objects(
  index: &HgIndex,
  store: &ContentStore,
) -> (super::LogTexts, Vec<ContentId>) {
  let (mut texts, mut objects) = (BTreeMap::new(), Vec::new());
  for rev in 0..index.len(store, Log::Changelog) {
    let row = index.changeset(store, rev).unwrap();
    let text = store.object_bytes(&row.text, row.len).unwrap();
    texts.insert(
      (crate::push::intake::CHANGELOG_PATH.to_vec(), row.node),
      text,
    );
    objects.push(row.text);
  }
  for rev in 0..index.len(store, Log::Manifest) {
    let row = index.revision(store, Log::Manifest, rev).unwrap();
    let text = index.revision_text(store, Log::Manifest, rev).unwrap();
    texts.insert(
      (crate::push::intake::MANIFEST_PATH.to_vec(), row.node),
      text,
    );
    objects.push(row.bytes);
  }
  (texts, objects)
}

/// Goal 93, C1 (1) P2 (main's ruling of 2026-11-23 20:53: the changelog's and the manifests' texts off the content
/// store, a fetch reading one not at hand from the changeset store as it reads a file revision). Do: clone `states`
/// and pull every changeset past its first over its served view; save every changeset's and manifest's text; let go
/// every object those rows name; clone and pull again, the tests' changeset store answering those logs' texts from what
/// was saved. Expect: objects let go; each fetch sending the same texts as before (a manifest whose stored delta was let
/// go sent whole, the same text); texts answered by the store (the non-vacuity count). Red before: refused, no
/// changeset text.
#[test]
fn a_fetch_reads_a_changelog_or_manifest_text_let_go_from_the_changeset_store() {
  let (imported, mut store) = imported("states");
  let (before_clone, before_pull, _) = clone_and_pull(&imported, &store, BTreeMap::new());
  let (saved, objects) = log_texts_and_objects(&imported.index, &store);
  let let_go: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(let_go > 0, "objects let go");
  let (clone, pulled, answered) = clone_and_pull(&imported, &store, saved);
  assert_eq!(clone, before_clone, "the clone sends the same texts");
  assert_eq!(pulled, before_pull, "the pull sends the same texts");
  assert!(answered > 0, "texts answered by the changeset store");
}

/// Goal 93 (main's ruling of 2026-11-25: a fetch's batch of let-go changelog and manifest texts sized by what one step
/// copies, not by the fetch's room; at hg's 57k clone a room's batch held gigabytes of texts at once, the system
/// allocator keeping 5.25 GB of them after). Do: over `divergent` (every changeset served, so a clone is walked by its
/// links as a clone of hg's own history is), save every changeset's and manifest's text and let go every object those
/// rows name; clone through a view whose fetch asks at most `step` bytes of texts a want, `step` twice the longest such
/// text, walked a step at a time, the tests' store answering from what was saved; and clone again with no step but the
/// room's. Expect: the same changegroup both times; with the step, every want of texts holding at most `step` bytes, or
/// one text alone, and more than one want made. Red before: one want of a whole log's texts, as many as the room held.
#[test]
fn a_fetchs_wants_of_let_go_texts_hold_a_steps_bytes() {
  let (imported, mut store) = imported("divergent");
  let (saved, objects) = log_texts_and_objects(&imported.index, &store);
  let longest = saved.values().map(Vec::len).max().unwrap() as u64;
  let step = 2 * longest;
  let freed: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(freed > 0, "the log texts let go");
  let clone_within = |step: u64| {
    let view = Indexed::new(
      &imported.index,
      &store,
      state_of(&imported),
      (
        crate::render::StepCopy {
          bytes: step,
          ..UNSTEPPED
        },
        &mut room(),
      ),
    )
    .unwrap()
    .answering_log_texts(saved.clone());
    let clone = pull::outgoing(&view, b"", b"", &mut room()).unwrap();
    let mut walk =
      super::super::getbundle::Walk::begin(&view, &clone, Version::V03, &mut room()).unwrap();
    let mut out = Vec::new();
    while walk.step(&view, &mut room(), &mut out).unwrap() {}
    (out, view.texts_asked())
  };
  let (unstepped, whole) = clone_within(UNSTEPPED.bytes);
  let (stepped, asked) = clone_within(step);
  assert_eq!(stepped, unstepped, "the same changegroup within the step");
  let total: u64 = saved.values().map(|text| text.len() as u64).sum();
  println!(
    "indexed: {} log texts, {total} B, longest {longest} B, step {step} B: wants {asked:?} (the room's {whole:?})",
    saved.len()
  );
  assert!(asked.len() > 1, "more than one want of texts: {asked:?}");
  assert!(
    asked
      .iter()
      .all(|(texts, bytes)| *bytes <= step || *texts == 1),
    "every want of texts within {step} B or one text alone: {asked:?}"
  );
}

/// Goal 93, C1 (1) P2 (lookup's half). Do: over `hidden-tag` (a visible head whose `.hgtags` tags the root `seen`), save
/// every changeset's and manifest's text; let go every object those rows name; read the heads' `.hgtags` through a view
/// whose changeset store answers those logs' texts from what was saved, and look up `seen`. Expect: objects let go; the
/// first want the rows of every served head's manifest under the manifest log's path, then their texts, then the one
/// `.hgtags` revision's row and text (one head's manifest names none); `seen` the root, as stock 7.2 resolves it. Red before: refused `tags`, the head's manifest
/// read from the content store at the read's begin.
#[test]
fn a_lookup_reads_a_heads_manifest_let_go_from_the_changeset_store() {
  use super::super::lookup::{TagsRead, lookup};
  use crate::render::Want;
  let (imported, mut store) = imported("hidden-tag");
  let (saved, objects) = log_texts_and_objects(&imported.index, &store);
  let let_go: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(let_go > 0, "objects let go");
  let view = Indexed::new(
    &imported.index,
    &store,
    state_of(&imported),
    (UNSTEPPED, &mut room()),
  )
  .unwrap()
  .answering_log_texts(saved);
  let mut tags = TagsRead::begin(&view, &mut room()).unwrap();
  let mut asks = Vec::new();
  while let Some(want) = tags.wants().cloned() {
    tags.give(view.stored_now(&want).unwrap());
    asks.push(want);
  }
  let rows_of = |want: &Want| match want {
    Want::Rows { logs } => logs
      .iter()
      .map(|(path, nodes)| (path.clone(), nodes.len()))
      .collect(),
    _ => Vec::new(),
  };
  assert_eq!(
    asks.len(),
    4,
    "manifest rows, manifest text, .hgtags rows, .hgtags text: {asks:?}"
  );
  let heads = super::super::discovery::head_revs(&view, &mut room())
    .unwrap()
    .len();
  assert_eq!(
    rows_of(&asks[0]),
    [(crate::push::intake::MANIFEST_PATH.to_vec(), heads)],
    "every served head's manifest, its text not at hand"
  );
  assert_eq!(rows_of(&asks[2]), [(b".hgtags".to_vec(), 1)]);
  let mut out = Vec::new();
  lookup(&view, Some(&tags), b"seen", &mut room(), &mut out).unwrap();
  assert_eq!(
    String::from_utf8(out).unwrap(),
    "1 c3daaa7ea5f5d20902f12c53611fefce7e15cefa\n"
  );
}

/// A `stream2` part's payload read back (7.2's `consumev2`): each file's source, name and bytes.
fn stream2_files(mut payload: &[u8]) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
  let uvarint = |rest: &mut &[u8]| {
    let (mut value, mut shift) = (0_u64, 0_u32);
    loop {
      let (byte, tail) = rest.split_first().unwrap();
      *rest = tail;
      value |= u64::from(byte & 0x7f) << shift;
      if byte & 0x80 == 0 {
        return usize::try_from(value).unwrap();
      }
      shift += 7;
    }
  };
  let mut files = Vec::new();
  while let Some((source, tail)) = payload.split_first() {
    payload = tail;
    let (name_len, size) = (uvarint(&mut payload), uvarint(&mut payload));
    let (name, tail) = payload.split_at(name_len);
    let (bytes, tail) = tail.split_at(size);
    files.push((*source, name.to_vec(), bytes.to_vec()));
    payload = tail;
  }
  files
}

/// `getbundle`'s answer to `asked`, its store wants answered by `source` between steps, as an edge answers them.
fn answered_getbundle(
  view: &Indexed<'_>,
  asked: &super::super::getbundle::Asked<'_>,
  source: &mut impl crate::render::StoredSource,
) -> Result<Vec<u8>, Refusal> {
  use super::super::getbundle::{Answering, Given};
  let mut answering = Answering::begin(view, asked, &mut room())?;
  let mut out = Vec::new();
  loop {
    match answering.wants().cloned() {
      Some(crate::render::Want::Rows { logs }) => {
        answering.give(Given::Rows(source.rows(&logs).unwrap()));
      }
      Some(crate::render::Want::Chunks { places }) => {
        answering.give(Given::Chunks(source.chunks(&places).unwrap()));
      }
      // A stream and a clone of stored deltas read no text whole: a want of one is this stand-in's refusal.
      Some(crate::render::Want::Texts { .. }) => {
        return Err(Refusal::Store {
          what: "a text whole, which this stand-in does not make",
        });
      }
      None => {}
    }
    if !answering.step(view, &mut room(), &mut out)? {
      return Ok(out);
    }
  }
}

/// The `states` repository imported, its secret roots dropped as `keep_secret` says, served as a view.
fn states_view(keep_secret: bool) -> (Imported, ContentStore, Vec<PhaseHead>) {
  let (imported, store) = imported_sized("states");
  let roots: Vec<PhaseHead> = imported
    .phase_roots
    .iter()
    .filter(|root| keep_secret || root.phase != Phase::Secret)
    .copied()
    .collect();
  (imported, store, roots)
}

/// A client's `getbundle` asking a stream clone (7.2's `_pullbundle2` streaming: `cg=0`, `stream=1`), its bundle2
/// capabilities `blob`.
fn stream_asked(bundlecaps: &[u8]) -> super::super::getbundle::Asked<'_> {
  super::super::getbundle::Asked {
    bundlecaps,
    cg: Some(b"0"),
    stream: Some(b"1"),
    ..super::super::getbundle::Asked::default()
  }
}

/// A `getbundle` capability list: `HG20`, then the bundle2 capability blob `blob`, quoted.
fn stream_caps(blob: &[u8]) -> Vec<u8> {
  let mut caps = b"HG20,bundle2=".to_vec();
  crate::quote::quote(blob, b"", &mut caps);
  caps
}

/// Stream clones part 3 (main 01a20182's order of 2026-11-25: w-interop's comparison found 7.2's client falling back to
/// `stream_out` against slates, where stock serves a `stream2` part). Do: ask `capabilities` over SSH of the `states`
/// repository with its secret changeset and without it. Expect `bundle2`'s blob to list `stream=v2` only while a stream
/// is served, beside `streamreqs`.
#[test]
fn bundle2_lists_stream_v2_only_while_a_stream_is_served() {
  for keep_secret in [true, false] {
    let (imported, store, roots) = states_view(keep_secret);
    let state = State {
      roots: &roots,
      ..state_of(&imported)
    };
    let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let _ = super::super::session::serve(
      &view,
      b"capabilities\n",
      &mut room(),
      &mut stdout,
      &mut stderr,
    );
    let line = stdout.splitn(2, |byte| *byte == b'\n').nth(1).unwrap();
    let listed = crate::capabilities::decode(line);
    let quoted = listed.get(b"bundle2").flatten().unwrap();
    let mut blob = Vec::new();
    crate::quote::unquote(quoted, &mut blob);
    let lists_v2 = blob
      .split(|byte| *byte == b'\n')
      .any(|cap| cap == b"stream=v2");
    assert_eq!(lists_v2, !keep_secret, "secret kept: {keep_secret}");
    assert_eq!(listed.get(b"streamreqs").is_some(), !keep_secret);
  }
}

/// Stream clones part 3 (7.2's `addpartbundlestream2`, version `v2`). Do: ask a `getbundle` stream clone of the
/// `states` repository, its secret root dropped, from a client listing `stream=v2`, the repository publishing and not.
/// Expect one `STREAM2` part, its mandatory `bytecount`, `filecount` and quoted `requirements` naming what its payload
/// carries; the payload every non-empty revlog of `render::revlogs` in its order, each from the store (`s`), named by
/// its store path before encoding, its bytes byte for byte; then, not publishing, `phaseroots` with each draft root
/// sorted (7.2's `_writeroots`), which its client takes for its phases; no changegroup beside it.
#[test]
fn a_stream_clone_over_bundle2_sends_the_rendered_revlogs_as_a_stream2_part() {
  for publishing in [true, false] {
    stream2_of_states(publishing);
  }
}

/// [`a_stream_clone_over_bundle2_sends_the_rendered_revlogs_as_a_stream2_part`] of a repository `publishing` or not.
fn stream2_of_states(publishing: bool) {
  let (imported, store, roots) = states_view(false);
  let state = State {
    roots: &roots,
    publishing,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let caps = stream_caps(b"HG20\nbookmarks\nchangegroup=01,02,03\nstream=v2");
  let answer = answered_getbundle(
    &view,
    &stream_asked(&caps),
    &mut whole_texts(&imported.index, &store),
  )
  .unwrap();
  let bundle = crate::bundle2::Bundle2::decode(&answer, &mut room()).unwrap();
  let parts: Vec<_> = bundle.top_level().collect();
  assert_eq!(parts.len(), 1, "the stream alone");
  let (index, part) = parts[0];
  assert_eq!(part.kind, b"STREAM2");
  assert_eq!(part.mandatory_params, 3);
  let payload = bundle.payload_bytes(index, &mut room()).unwrap();
  let files = stream2_files(&payload);
  let mut expected: Vec<(u8, Vec<u8>, Vec<u8>)> =
    crate::render::revlogs(&imported.index, &store, &mut room())
      .unwrap()
      .into_iter()
      .filter(|(_, bytes)| !bytes.is_empty())
      .map(|(name, bytes)| (b's', name, bytes))
      .collect();
  let mut draft_roots: Vec<Node> = Vec::new();
  if !publishing {
    let mut drafts: Vec<Node> = view.draft_roots().collect();
    assert!(!drafts.is_empty(), "a draft root to send (non-vacuity)");
    drafts.sort_unstable();
    drafts.dedup();
    let mut lines = Vec::new();
    for root in &drafts {
      lines.extend_from_slice(b"1 ");
      crate::pushkey::encode_hex(root, &mut lines);
      lines.push(b'\n');
    }
    expected.push((b's', b"phaseroots".to_vec(), lines));
    draft_roots = drafts;
  }
  expected.extend(expected_stream2_caches(
    &imported.index,
    &store,
    &draft_roots,
    view.markers().next().is_some() || imported.index.markers_len(&store) > 0,
  ));
  assert_eq!(files, expected, "publishing: {publishing}");
  assert_stream2_non_vacuity(&files);
  stream2_params_name(part, &files);
}

fn assert_stream2_non_vacuity(files: &[(u8, Vec<u8>, Vec<u8>)]) {
  for (src, name, label) in [
    (b's', &b"00changelog.i"[..], "the changelog"),
    (b'c', &b"branch2-base"[..], "branch2-base cache"),
    (b'c', &b"rbc-revs-v2"[..], "rbc-revs-v2 cache"),
  ] {
    assert!(
      files.iter().any(|(s, n, _)| *s == src && n == name),
      "{label} sent (non-vacuity)"
    );
  }
}

/// Independent DAG oracle for branch heads over `0..prefix` computed directly from
/// `index.changeset(store, rev)` parents without calling production `HgIndex::branch_heads()`.
fn oracle_branch_heads(index: &HgIndex, store: &ContentStore, prefix: u32) -> Vec<u32> {
  use std::collections::BTreeSet;
  let rows: Vec<_> = (0..prefix)
    .map(|rev| index.changeset(store, rev).unwrap())
    .collect();
  let mut ancestors: Vec<BTreeSet<u32>> = Vec::with_capacity(rows.len());
  for row in &rows {
    let mut set = BTreeSet::new();
    for parent in [row.p1, row.p2] {
      if parent != crate::index::NONE && parent < prefix {
        set.insert(parent);
        set.extend(&ancestors[usize::try_from(parent).unwrap()]);
      }
    }
    ancestors.push(set);
  }
  let mut ended = BTreeSet::new();
  for (rev_idx, row) in rows.iter().enumerate() {
    for &anc in &ancestors[rev_idx] {
      if rows[usize::try_from(anc).unwrap()].branch == row.branch {
        ended.insert(anc);
      }
    }
  }
  (0..prefix).filter(|rev| !ended.contains(rev)).collect()
}

/// Formats an expected `BranchCacheV2` file from `oracle_branch_heads` over `0..prefix`.
fn format_oracle_branch2(index: &HgIndex, store: &ContentStore, prefix: u32) -> Vec<u8> {
  if prefix == 0 {
    return b"0000000000000000000000000000000000000000 -1\n".to_vec();
  }
  let tip = prefix - 1;
  let tip_node = index.changeset(store, tip).unwrap().node;
  let mut by_branch: BTreeMap<Vec<u8>, Vec<(Node, bool)>> = BTreeMap::new();
  for rev in oracle_branch_heads(index, store, prefix) {
    let row = index.changeset(store, rev).unwrap();
    by_branch
      .entry(row.branch.to_vec())
      .or_default()
      .push((row.node, row.closed));
  }
  let mut out = Vec::new();
  crate::pushkey::encode_hex(&tip_node, &mut out);
  out.extend_from_slice(format!(" {tip}\n").as_bytes());
  for (branch, nodes) in &by_branch {
    for &(node, closed) in nodes {
      crate::pushkey::encode_hex(&node, &mut out);
      out.extend_from_slice(if closed { b" c " } else { b" o " });
      out.extend_from_slice(branch);
      out.push(b'\n');
    }
  }
  out
}

/// Independent oracle for `stream2` `[c]` cache files (`branch2-base`, optional `branch2-served`,
/// `rbc-names-v2`, `rbc-revs-v2`) computed directly by walking changelog parents and rows.
fn expected_stream2_caches(
  index: &HgIndex,
  store: &ContentStore,
  draft_roots: &[Node],
  has_markers: bool,
) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
  let cl_len = index.len(store, Log::Changelog);
  let first_mutable = draft_roots
    .iter()
    .filter_map(|root| index.rev(store, Log::Changelog, root))
    .min()
    .unwrap_or(cl_len);
  let mut out = vec![(
    b'c',
    b"branch2-base".to_vec(),
    format_oracle_branch2(index, store, first_mutable),
  )];
  if first_mutable < cl_len && !has_markers {
    out.push((
      b'c',
      b"branch2-served".to_vec(),
      format_oracle_branch2(index, store, cl_len),
    ));
  }
  let mut names_set = std::collections::BTreeSet::new();
  for rev in 0..cl_len {
    names_set.insert(index.changeset(store, rev).unwrap().branch.to_vec());
  }
  let names: Vec<Vec<u8>> = names_set.into_iter().collect();
  let rbc_names = names.join(&0u8);
  let mut rbc_revs = Vec::with_capacity(usize::try_from(cl_len).unwrap() * 8);
  for rev in 0..cl_len {
    let row = index.changeset(store, rev).unwrap();
    let idx = u32::try_from(
      names
        .iter()
        .position(|n| n.as_slice() == row.branch)
        .unwrap(),
    )
    .unwrap();
    let info = idx | if row.closed { 0x8000_0000 } else { 0 };
    rbc_revs.extend_from_slice(&row.node[..4]);
    rbc_revs.extend_from_slice(&info.to_be_bytes());
  }
  out.push((b'c', b"rbc-names-v2".to_vec(), rbc_names));
  out.push((b'c', b"rbc-revs-v2".to_vec(), rbc_revs));
  out
}

/// `part`'s parameters name `files`: their count, their bytes, and the rendered store's requirements, quoted.
fn stream2_params_name(part: &crate::bundle2::Part<'_>, files: &[(u8, Vec<u8>, Vec<u8>)]) {
  let bytes: usize = files.iter().map(|(_, _, bytes)| bytes.len()).sum();
  assert_eq!(
    part.param(b"filecount"),
    Some(files.len().to_string().as_bytes())
  );
  assert_eq!(part.param(b"bytecount"), Some(bytes.to_string().as_bytes()));
  assert_eq!(
    part.param(b"requirements"),
    Some(&b"generaldelta%2Crevlog-compression-zstd%2Crevlogv1%2Csparserevlog"[..])
  );
}

/// Stream clones part 3, hostile asks (7.2's `addpartbundlestream2` aborts). Do: ask a stream clone from a client that
/// lists no stream version, and one of the `states` repository with its secret changeset. Expect each refused before
/// anything is written: no common stream version; no stream served.
#[test]
fn a_stream_clone_over_bundle2_is_refused_without_a_common_version_or_a_served_stream() {
  let (imported, store, roots) = states_view(false);
  let state = State {
    roots: &roots,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let old = stream_caps(b"HG20\nchangegroup=01,02,03");
  let refused = answered_getbundle(
    &view,
    &stream_asked(&old),
    &mut whole_texts(&imported.index, &store),
  );
  assert!(matches!(refused, Err(Refusal::NoCommonExchange { .. })));
  let (imported, store, roots) = states_view(true);
  let state = State {
    roots: &roots,
    ..state_of(&imported)
  };
  let view = Indexed::new(&imported.index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let caps = stream_caps(b"HG20\nchangegroup=01,02,03\nstream=v2");
  let refused = answered_getbundle(
    &view,
    &stream_asked(&caps),
    &mut whole_texts(&imported.index, &store),
  );
  assert!(matches!(refused, Err(Refusal::Store { .. })));
}

/// A repository of the stock bundle and `count` changesets made over it in a line, each pushed through the intake as a
/// client's push of one (its manifest kept as the push keeps one: a diff on the manifest before it, A-729): the index.
fn a_pushed_line(store: &mut ContentStore, count: usize) -> HgIndex {
  a_pushed_lines(store, (count, 1))
}

/// A repository of the stock bundle and `lines` lines of `count` changesets each, every line made over the stock tip
/// (so each line after the first is a branch whose first manifest's parent is not the manifest before it), each changeset
/// pushed through the intake as a client's push of one: the index.
fn a_pushed_lines(store: &mut ContentStore, (count, lines): (usize, usize)) -> HgIndex {
  use crate::push::made::{CHANGEGROUP_VERSION, changegroup};
  let bundle = crate::bundle2::Bundle2::decode(crate::fixtures::CG03, &mut room()).unwrap();
  let stock = crate::push::read(&bundle, &mut room())
    .unwrap()
    .changegroup()
    .unwrap()
    .1
    .clone();
  let mut index = taken_whole_into(&mut HgIndex::new(), store, (stock.version, &stock.payload));
  let stock_tip = index
    .changeset(store, index.len(store, Log::Changelog) - 1)
    .unwrap()
    .node;
  for line in 0..lines {
    let mut tip = stock_tip;
    for at in 0..count {
      let verified = made_one(&index, store, tip, (line, at));
      tip = verified.changesets[0].node;
      let payload = changegroup(&verified, &mut room()).unwrap();
      index = taken_whole_into(&mut index, store, (CHANGEGROUP_VERSION, &payload));
    }
  }
  index
}

/// `payload` taken whole into a fork of `index` through the push's intake, its store's asks answered from the fork.
fn taken_whole_into(
  index: &mut HgIndex,
  store: &mut ContentStore,
  (version, payload): (crate::changegroup::Version, &[u8]),
) -> HgIndex {
  use crate::push::intake::{Intake, Stepped};
  let mut intake = Intake::begin((version, payload), index, store, &mut room()).unwrap();
  loop {
    match intake.step(payload, store, &mut room()).unwrap() {
      Stepped::Store => intake.answer_from_fork(store),
      Stepped::More => {}
      _ => break,
    }
  }
  intake.finish().ok().unwrap().0
}

/// Changeset `at` of line `line`, made over `tip`: one new file of its own.
fn made_one(
  index: &HgIndex,
  store: &ContentStore,
  tip: Node,
  (line, at): (usize, usize),
) -> crate::push::verify::Verified {
  let path = format!("line{line}/{at:04}.txt");
  let text = format!("revision {at} of line {line}\n");
  let authored = crate::push::made::Authored {
    user: b"Client <c@example.com>",
    seconds: 1,
    branch: b"default",
    message: b"a line",
  };
  crate::push::made::made(
    &crate::push::held::IndexHeld::new(index, store),
    tip,
    &[crate::push::made::Change {
      path: path.as_bytes(),
      after: Some((text.as_bytes(), crate::manifest::Flag::Regular)),
      copied_from: None,
    }],
    &authored,
    &mut room(),
  )
  .unwrap()
}

/// Main's churn at fed0b8164 (2026-11-25: a 57k clone's system churn 40.89 GB, 30.7% of it manifests rebuilt whole from
/// their chains, `object_text` under `revision_text`). Do: push a line of changesets over the stock bundle's repository,
/// each manifest kept as a diff on the one before; clone it whole (`getbundle`, nothing common). Expect: every manifest
/// sent as the delta its row keeps on the one sent before it, none rebuilt from its chain (`Lends::rebuilt`), the
/// changegroup carrying every manifest (non-vacuity: the line's manifests are deltas).
#[test]
fn a_clone_sends_each_manifest_kept_as_a_delta_as_that_delta_never_rebuilt() {
  let mut store = store();
  let index = a_pushed_line(&mut store, 12);
  let deltas = (0..index.len(&store, Log::Manifest))
    .filter(|rev| index.revision(&store, Log::Manifest, *rev).unwrap().base != crate::index::NONE)
    .count();
  assert!(
    deltas >= 12,
    "the line's manifests kept as deltas: {deltas}"
  );
  let state = State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = Indexed::new(&index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let caps = stream_caps(b"HG20\nchangegroup=01,02,03");
  let asked = super::super::getbundle::Asked {
    bundlecaps: &caps,
    ..super::super::getbundle::Asked::default()
  };
  let answer = answered_getbundle(&view, &asked, &mut whole_texts(&index, &store)).unwrap();
  assert!(!answer.is_empty());
  assert_eq!(
    view.lends().rebuilt,
    0,
    "no manifest rebuilt whole: {:?}",
    view.lends()
  );
}

/// A changeset store as it keeps a pushed repository's manifests (stand-in): each manifest's row its text's identity, its
/// delta's base (the text of the row before it, as the push keeps a manifest, A-729) or none for a whole, and its place,
/// the stored delta or whole as the index holds it; nothing else.
struct StoredManifests<'s> {
  rows: BTreeMap<Node, crate::render::StoredRevision>,
  places: BTreeMap<[u8; 32], Vec<u8>>,
  /// Every other log's revisions, whole ([`WholeTexts`]).
  files: WholeTexts<'s>,
}

/// A [`StoredManifests`]' manifests: each row by node and each place's bytes.
type StoredRows = (
  BTreeMap<Node, crate::render::StoredRevision>,
  BTreeMap<[u8; 32], Vec<u8>>,
);

impl StoredManifests<'_> {
  /// The manifests of `index`, read before their objects are let go.
  fn rows_of(index: &HgIndex, store: &ContentStore) -> StoredRows {
    let mut rows = BTreeMap::new();
    let mut places = BTreeMap::new();
    for rev in 0..index.len(store, Log::Manifest) {
      let row = index.revision(store, Log::Manifest, rev).unwrap();
      let text = index.revision_text(store, Log::Manifest, rev).unwrap();
      let (base, bytes) = if row.base == crate::index::NONE {
        (None, text.clone())
      } else {
        let base = index.revision_text(store, Log::Manifest, row.base).unwrap();
        (
          Some(*blake3::hash(&base).as_bytes()),
          store.object_bytes(&row.bytes, row.stored).unwrap(),
        )
      };
      let payload = *blake3::hash(&bytes).as_bytes();
      let len = bytes.len() as u64;
      places.insert(payload, bytes);
      rows.insert(
        row.node,
        crate::render::StoredRevision {
          text: *blake3::hash(&text).as_bytes(),
          base,
          place: crate::render::StoredPlace {
            payload,
            offset: 0,
            len,
            chunk: false,
          },
        },
      );
    }
    (rows, places)
  }
}

impl crate::render::StoredSource for StoredManifests<'_> {
  fn rows(
    &mut self,
    logs: &[(Vec<u8>, Vec<Node>)],
  ) -> Option<Vec<Vec<Option<crate::render::StoredRevision>>>> {
    let mut rows = Vec::new();
    for (path, nodes) in logs {
      if path.as_slice() == crate::push::intake::MANIFEST_PATH {
        rows.push(
          nodes
            .iter()
            .map(|node| self.rows.get(node).copied())
            .collect(),
        );
      } else {
        rows.extend(self.files.rows(&[(path.clone(), nodes.clone())])?);
      }
    }
    Some(rows)
  }

  fn chunks(&mut self, places: &[crate::render::StoredPlace]) -> Option<Vec<Vec<u8>>> {
    places
      .iter()
      .map(|place| match self.places.get(&place.payload) {
        Some(bytes) => Some(bytes.clone()),
        None => self.files.chunks(core::slice::from_ref(place))?.pop(),
      })
      .collect()
  }
}

/// A [`StoredManifests`]' manifests as a client's generaldelta push keeps them (stock 7.2's packer: each manifest's
/// delta on its first parent), each made with the server's own manifest diff: what the changeset store keeps of a
/// pushed branch or merge, whose first parent is not the manifest before it.
fn rows_on_p1(index: &HgIndex, store: &ContentStore) -> StoredRows {
  let mut rows = BTreeMap::new();
  let mut places = BTreeMap::new();
  for rev in 0..index.len(store, Log::Manifest) {
    let row = index.revision(store, Log::Manifest, rev).unwrap();
    let text = index.revision_text(store, Log::Manifest, rev).unwrap();
    let (base, bytes) = if row.p1 == crate::index::NONE {
      (None, text.clone())
    } else {
      let parent = index.revision_text(store, Log::Manifest, row.p1).unwrap();
      let diff = crate::push::manifest_row::diff_of(&parent, &text, store.window()).unwrap();
      (Some(*blake3::hash(&parent).as_bytes()), diff)
    };
    let payload = *blake3::hash(&bytes).as_bytes();
    let len = bytes.len() as u64;
    places.insert(payload, bytes);
    rows.insert(
      row.node,
      crate::render::StoredRevision {
        text: *blake3::hash(&text).as_bytes(),
        base,
        place: crate::render::StoredPlace {
          payload,
          offset: 0,
          len,
          chunk: false,
        },
      },
    );
  }
  (rows, places)
}

/// Main's ruling of 2026-11-25 (the rule's exact form: a let-go manifest's stored delta sent where the client holds its
/// base, sent earlier in the changegroup). Do: push two lines over the stock tip, the second a branch whose first
/// manifest's first parent is the stock tip's, not the manifest before it; let every manifest go; clone it whole, the
/// store keeping each manifest as a client's generaldelta push does, a delta on its first parent. Expect: the branch's
/// first manifest sent as its stored delta on its first parent (`stored_parent_delta`), the rest on the one before,
/// none made whole (no want of a text); and every manifest the changegroup carries, applied on the base it names, the
/// repository's text. Red before: the branch's first manifest asked whole of the store.
#[test]
fn a_clone_sends_a_let_go_manifest_on_its_first_parent_sent_earlier() {
  let mut store = store();
  let index = a_pushed_lines(&mut store, (4, 2));
  let (answer, saved, paths) = cloned_let_go_on_p1(&index, &mut store);
  assert!(
    paths.stored_parent_delta >= 1,
    "the branch's first manifest on its first parent: {paths:?}"
  );
  assert_eq!(paths.stored_fallback, 0, "none made whole: {paths:?}");
  assert_manifests_carried(&answer, &saved);
}

/// Do: clone a repository of one changeset pushed by a client, its manifest let go, so the walk's first batch read ahead
/// is the root alone, whose parents are null. Expect: the clone answered, its manifest sent as the whole the store keeps
/// and the repository's text. Red before: the root's batch asked an empty log of parents beside its own, the read ahead
/// took the answer's two logs for one asked as a store that lost a row, and the clone was refused "a manifest revision"
/// (so were the daemon's edge and ssh clones of more than a request's room, whose first batch held the root alone).
#[test]
fn a_clone_whose_first_manifest_batch_is_the_root_alone_sends_it() {
  let mut store = store();
  let verified = made_one(&HgIndex::new(), &store, NULL_NODE, (0, 0));
  let payload = crate::push::made::changegroup(&verified, &mut room()).unwrap();
  let index = taken_whole_into(
    &mut HgIndex::new(),
    &mut store,
    (crate::push::made::CHANGEGROUP_VERSION, &payload),
  );
  assert_eq!(index.len(&store, Log::Manifest), 1, "one manifest");
  let (answer, saved, paths) = cloned_let_go_on_p1(&index, &mut store);
  assert_eq!(
    paths.stored_whole, 1,
    "the root as its stored whole: {paths:?}"
  );
  assert_manifests_carried(&answer, &saved);
}

/// `index`'s manifests kept as deltas on their first parents ([`rows_on_p1`]) and let go from `store`, then cloned
/// through the changeset store's stand-in ([`StoredManifests`]): the answer, each manifest's text by node as it was
/// before, and the ways the manifests went.
fn cloned_let_go_on_p1(
  index: &HgIndex,
  store: &mut ContentStore,
) -> (
  Vec<u8>,
  BTreeMap<Node, Vec<u8>>,
  super::super::getbundle::ManifestPaths,
) {
  let saved: BTreeMap<Node, Vec<u8>> = (0..index.len(store, Log::Manifest))
    .map(|rev| {
      let node = index.revision(store, Log::Manifest, rev).unwrap().node;
      (
        node,
        index.revision_text(store, Log::Manifest, rev).unwrap(),
      )
    })
    .collect();
  let (rows, places) = rows_on_p1(index, store);
  let objects: Vec<ContentId> = (0..index.len(store, Log::Manifest))
    .map(|rev| index.revision(store, Log::Manifest, rev).unwrap().bytes)
    .collect();
  let freed: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(freed > 0, "the manifests let go");
  let state = State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = Indexed::new(index, store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut source = StoredManifests {
    rows,
    places,
    files: whole_texts(index, store),
  };
  let caps = stream_caps(b"HG20\nchangegroup=01,02,03");
  let asked = super::super::getbundle::Asked {
    bundlecaps: &caps,
    ..super::super::getbundle::Asked::default()
  };
  let _ = super::super::getbundle::take_manifest_paths();
  let answer = answered_getbundle(&view, &asked, &mut source).unwrap();
  (
    answer,
    saved,
    super::super::getbundle::take_manifest_paths(),
  )
}

/// Each revision of `revisions` in `changegroup` made whole, its delta applied to the text of the base it names (one
/// sent before it, or none), its node checked against its text: by node.
fn texts_by_base(
  changegroup: &Changegroup<'_>,
  revisions: &core::ops::Range<usize>,
) -> BTreeMap<Node, Vec<u8>> {
  let mut texts: BTreeMap<Node, Vec<u8>> = BTreeMap::new();
  for revision in changegroup.group(revisions) {
    let base = texts.get(&revision.base).cloned().unwrap_or_default();
    let text = delta::apply(&base, revision.data, &mut room()).unwrap();
    assert_eq!(
      node::compute(&revision.p1, &revision.p2, &text),
      Ok(revision.node)
    );
    texts.insert(revision.node, text);
  }
  texts
}

/// Main's ruling of 2026-11-25 (the read-path cut: a clone's let-go manifests sent as the changeset store keeps them,
/// never made whole; its conditions 1 and 2). Do: push a line of changesets over the stock bundle's repository, each
/// manifest kept as a diff on the one before; let go every manifest's object; clone it whole (`getbundle`, nothing
/// common), the store's asks answered as a changeset store keeps the manifests (`StoredManifests`), which makes no text
/// whole. Expect: all but the first let-go manifest sent as its stored delta on the manifest sent before it, none whole
/// from a text the store made (no want of a text at all); and every manifest the changegroup carries, each applied on the
/// base it names, the repository's own text, its node holding. Red before: each let-go manifest asked whole of the store.
#[test]
fn a_clone_sends_each_let_go_manifest_as_its_stored_delta_on_the_one_before() {
  let mut store = store();
  let index = a_pushed_line(&mut store, 12);
  let saved: BTreeMap<Node, Vec<u8>> = (0..index.len(&store, Log::Manifest))
    .map(|rev| {
      let node = index.revision(&store, Log::Manifest, rev).unwrap().node;
      (
        node,
        index.revision_text(&store, Log::Manifest, rev).unwrap(),
      )
    })
    .collect();
  let (rows, places) = StoredManifests::rows_of(&index, &store);
  let objects: Vec<ContentId> = (0..index.len(&store, Log::Manifest))
    .map(|rev| index.revision(&store, Log::Manifest, rev).unwrap().bytes)
    .collect();
  let freed: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(freed > 0, "the manifests let go");
  let state = State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = Indexed::new(&index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut source = StoredManifests {
    rows,
    places,
    files: whole_texts(&index, &store),
  };
  let caps = stream_caps(b"HG20\nchangegroup=01,02,03");
  let asked = super::super::getbundle::Asked {
    bundlecaps: &caps,
    ..super::super::getbundle::Asked::default()
  };
  let _ = super::super::getbundle::take_manifest_paths();
  let answer = answered_getbundle(&view, &asked, &mut source).unwrap();
  let paths = super::super::getbundle::take_manifest_paths();
  assert!(
    paths.stored_delta >= 12,
    "the line's manifests sent as stored deltas: {paths:?}"
  );
  assert_eq!(paths.stored_fallback, 0, "none made whole: {paths:?}");
  assert_manifests_carried(&answer, &saved);
}

/// The changegroup in `answer` carries every manifest of `saved`, each made from the base it names its text there.
fn assert_manifests_carried(answer: &[u8], saved: &BTreeMap<Node, Vec<u8>>) {
  let bundle = crate::bundle2::Bundle2::decode(answer, &mut room()).unwrap();
  let (index, part) = bundle
    .top_level()
    .find(|(_, part)| part.is(b"changegroup"))
    .unwrap();
  let version = Version::from_part_param(part.param(b"version")).unwrap();
  let payload = bundle.payload_bytes(index, &mut room()).unwrap();
  let packed = Changegroup::decode(&payload, version, &mut room()).unwrap();
  let carried = texts_by_base(&packed, &packed.manifests);
  assert_eq!(carried.len(), saved.len(), "every manifest carried");
  for (node, text) in saved {
    assert_eq!(carried.get(node), Some(text), "manifest {node:?}'s text");
  }
}

/// Non-parent earlier manifest delta (W6-HG-CG): Mercurial revlogs store deltas against earlier
/// non-parent manifests ("deltas against other" / inter-snapshots). Do: clone a let-go history
/// where a later manifest's stored delta rests on revision 0 (an earlier non-parent manifest).
/// Expect: sent directly as a stored delta (`stored_parent_delta >= 1`, `stored_fallback == 0`),
/// and every manifest reconstructed from its named base matches the store's text and SHA-1 hash.
#[test]
fn a_clone_emits_let_go_manifest_stored_delta_against_non_parent_earlier_manifest() {
  let mut store = store();
  let index = a_pushed_line(&mut store, 8);
  let total = index.len(&store, Log::Manifest);
  assert!(total >= 8);
  let saved: BTreeMap<Node, Vec<u8>> = (0..total)
    .map(|rev| {
      let node = index.revision(&store, Log::Manifest, rev).unwrap().node;
      (
        node,
        index.revision_text(&store, Log::Manifest, rev).unwrap(),
      )
    })
    .collect();
  let (mut rows, mut places) = StoredManifests::rows_of(&index, &store);
  // Rewrite the tip manifest's stored delta to rest on rev 0 (non-parent, non-previous).
  let rev0_text = index.revision_text(&store, Log::Manifest, 0).unwrap();
  let tip = total - 1;
  let tip_row = index.revision(&store, Log::Manifest, tip).unwrap();
  let tip_text = index.revision_text(&store, Log::Manifest, tip).unwrap();
  let diff = crate::push::manifest_row::diff_of(&rev0_text, &tip_text, store.window()).unwrap();
  let payload = *blake3::hash(&diff).as_bytes();
  let len = u64::try_from(diff.len()).unwrap();
  places.insert(payload, diff);
  rows.insert(
    tip_row.node,
    crate::render::StoredRevision {
      text: *blake3::hash(&tip_text).as_bytes(),
      base: Some(*blake3::hash(&rev0_text).as_bytes()),
      place: crate::render::StoredPlace {
        payload,
        offset: 0,
        len,
        chunk: false,
      },
    },
  );
  let objects: Vec<ContentId> = (0..total)
    .map(|rev| index.revision(&store, Log::Manifest, rev).unwrap().bytes)
    .collect();
  let freed: u64 = objects.iter().map(|o| store.let_go_object(o)).sum();
  assert!(freed > 0);
  let state = State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = Indexed::new(&index, &store, state, (UNSTEPPED, &mut room())).unwrap();
  let mut source = StoredManifests {
    rows,
    places,
    files: whole_texts(&index, &store),
  };
  let caps = stream_caps(b"HG20\nchangegroup=01,02,03");
  let asked = super::super::getbundle::Asked {
    bundlecaps: &caps,
    ..super::super::getbundle::Asked::default()
  };
  let _ = super::super::getbundle::take_manifest_paths();
  let answer = answered_getbundle(&view, &asked, &mut source).unwrap();
  let paths = super::super::getbundle::take_manifest_paths();
  assert!(
    paths.stored_parent_delta >= 1,
    "non-parent earlier manifest base reused as stored delta: {paths:?}"
  );
  assert_eq!(paths.stored_fallback, 0, "zero fallbacks: {paths:?}");
  assert_manifests_carried(&answer, &saved);
}

/// `RowCost` feedback stability on multi-run sealed stores (W6-HG-CG). Do: stream a sealed stock
/// history while updating `RowCost` on every step from `Streaming::take_tally().gathered` at a
/// copy rate whose slice holds ~20 rows at the build's own `first_ns` (matching release's 1.66 µs /
/// 85 ns ratio without failing under unoptimized debug speed or host load). Expect: `RowCost`
/// stays strictly below `step_bytes` (never collapsing into the 1-row/step death spiral), and the
/// median budget-ended step gathers > 1 row.
#[test]
fn a_streams_gathering_row_cost_does_not_collapse_to_one_row_per_step_on_sealed_runs() {
  let Some(mut dot) = stock_history("rowcost-stable") else {
    eprintln!(
      "SKIPPED a_streams_gathering_row_cost_does_not_collapse_to_one_row_per_step_on_sealed_runs: no `hg` here"
    );
    return;
  };
  let (window, base) = SERVER_LAYOUT;
  let (rows_m, ns_m, rate_m) = MEASURED_GATHERING;
  let first_ns = probe_row_ns(window, base, rate_m).max(1);
  // Scale copy rate to this build's probed per-row speed so the slice ratio matches release (`MEASURED_GATHERING`).
  let release_row_ns = (ns_m / rows_m).max(1);
  let rate =
    u64::try_from((u128::from(rate_m) * u128::from(release_row_ns) / u128::from(first_ns)).max(1))
      .unwrap_or(u64::MAX);
  let mut store = ContentStore::new(1 << 26, window).unwrap();
  let mut imported = import(&mut dot, &mut store, Admission::new(1 << 26)).unwrap();
  sized_by(&mut imported.index, &mut store, &|index, store| {
    Box::new(whole_texts(index, store))
  });
  imported.index.rows().seal_all(&mut store).unwrap();
  let mut streaming = crate::render::Streaming::default();
  let mut cost = crate::render::RowCost::default();
  let mut source = whole_texts(&imported.index, &store);
  let mut out = Vec::new();
  let mut budget_rows = Vec::new();
  loop {
    crate::render::answer_want(&mut streaming, &mut source).unwrap();
    let copy = crate::render::StepCopy {
      row: cost.row_bytes(first_ns, (rate, base.bytes)),
      clock: Some(test_now_ns),
      ..base
    };
    streaming.set_step_copy(copy);
    let more = streaming
      .step(&imported.index, &store, &mut room(), &mut out)
      .unwrap();
    let (rows, ns) = streaming.take_tally().gathered;
    if rows > 0 {
      cost.observe((rows, ns));
    }
    for traced in streaming.take_gather_trace() {
      if traced.ended == crate::render::GatherEnd::Budget {
        budget_rows.push(traced.rows);
      }
    }
    if !more {
      break;
    }
  }
  let learned = cost.row_bytes(first_ns, (rate, base.bytes));
  assert!(
    learned < base.bytes,
    "RowCost collapsed to step_bytes ({learned} >= {}, first_ns={first_ns}, rate={rate})",
    base.bytes
  );
  assert!(
    !budget_rows.is_empty(),
    "expected budget-ended gathering steps"
  );
  budget_rows.sort_unstable();
  let median = budget_rows[budget_rows.len() / 2];
  assert!(
    median > 1,
    "gathering collapsed to 1 row/step (median={median}, sample={budget_rows:?})"
  );
}

mod r1_regression {
  use std::collections::BTreeMap;

  use slates_vcs::{ContentId, ContentStore, NewRow};

  use super::{Indexed, State, hex};
  use crate::bundle2::Bundle2;
  use crate::changegroup::{Changegroup, Version};
  use crate::index::{HgIndex, Log, NewChangeset, NewRevision, ToSize};
  use crate::push::intake::{CHANGELOG_PATH, MANIFEST_PATH};
  use crate::render::{StepCopy, StoredPlace, StoredRevision, Streaming, Want};
  use crate::revlog_chunk::{self, Pass};
  use crate::serve::Refusal;
  use crate::serve::getbundle::{Answering, Asked, Given};
  use crate::{Admission, NULL_NODE, Node, delta, node};

  struct RepoFixture {
    store: ContentStore,
    index: HgIndex,
    cs_nodes: Vec<Node>,
    objects: Vec<ContentId>,
    rows: BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: BTreeMap<[u8; 32], Vec<u8>>,
    texts: BTreeMap<[u8; 32], Vec<u8>>,
  }

  struct FixtureSpec {
    commits: usize,
    body_len: usize,
    window: usize,
    chunk_stored: bool,
    cs_deltas: bool,
    skip_manifest_rev: Option<usize>,
    cs_flags: u16,
  }

  fn big_room() -> Admission {
    Admission::new(64 * 1024 * 1024)
  }

  fn record_stored_row(
    fixture: &mut RepoFixture,
    (log_path, rev_node): (&[u8], Node),
    (text, prev_text): (&[u8], Option<&[u8]>),
    (chunk_stored, make_delta): (bool, bool),
  ) {
    let text_id = ContentId::of(text).0;
    fixture.texts.insert(text_id, text.to_vec());
    let (base, plain) = match (make_delta, prev_text) {
      (true, Some(prev)) => {
        let mut encoded = Vec::new();
        delta::encode_lines(prev, text, &mut encoded).unwrap();
        (Some(ContentId::of(prev).0), encoded)
      }
      _ => (None, text.to_vec()),
    };
    let stored_bytes = if chunk_stored {
      let mut chunk = Vec::new();
      revlog_chunk::chunk(&plain, Pass::Send, &mut chunk).unwrap();
      chunk
    } else {
      plain
    };
    let payload = ContentId::of(&stored_bytes).0;
    let len = u64::try_from(stored_bytes.len()).unwrap();
    fixture.chunks.insert(payload, stored_bytes);
    fixture.rows.insert(
      (log_path.to_vec(), rev_node),
      StoredRevision {
        text: text_id,
        base,
        place: StoredPlace {
          payload,
          offset: 0,
          len,
          chunk: chunk_stored,
        },
      },
    );
  }

  fn make_file_text(rev: usize, body_len: usize) -> Vec<u8> {
    let mut text = format!("commit-{rev:04}:").into_bytes();
    for idx in 0..body_len {
      let ch = u8::try_from((rev * 13 + idx * 7) % 26).unwrap();
      text.push(b'a' + ch);
    }
    text.push(b'\n');
    text
  }

  struct PrevCommit {
    cs_node: Node,
    mf_node: Node,
    file_node: Node,
    cs_text: Option<Vec<u8>>,
    mf_text: Option<Vec<u8>>,
    file_text: Option<Vec<u8>>,
  }

  fn append_one_commit(
    fixture: &mut RepoFixture,
    spec: &FixtureSpec,
    rev: usize,
    prev: &mut PrevCommit,
  ) {
    let ftext = make_file_text(rev, spec.body_len);
    let fnode = node::compute(&prev.file_node, &NULL_NODE, &ftext).unwrap();
    let f_id = fixture.store.put_object(&ftext).unwrap();
    let mf_text = format!("f.txt\0{}\n", hex(&fnode)).into_bytes();
    let mf_node = node::compute(&prev.mf_node, &NULL_NODE, &mf_text).unwrap();
    let mf_id = fixture.store.put_object(&mf_text).unwrap();
    let cs_text = format!(
      "{}\nreviewer\n{rev} 0\nf.txt\n\ncommit {rev:04} {}\n",
      hex(&mf_node),
      "x".repeat(spec.body_len),
    )
    .into_bytes();
    let cs_node = node::compute(&prev.cs_node, &NULL_NODE, &cs_text).unwrap();
    let cs_id = fixture.store.put_object(&cs_text).unwrap();
    fixture
      .index
      .append_changesets(
        &mut fixture.store,
        &[NewChangeset {
          node: cs_node,
          p1: prev.cs_node,
          p2: NULL_NODE,
          flags: spec.cs_flags,
          len: u64::try_from(cs_text.len()).unwrap(),
          text: cs_id,
          manifest: mf_node,
          closed: false,
          branch: b"default",
        }],
      )
      .unwrap();
    if spec.skip_manifest_rev != Some(rev) {
      fixture
        .index
        .append_revisions(
          &mut fixture.store,
          Log::Manifest,
          &[NewRevision {
            node: mf_node,
            p1: prev.mf_node,
            p2: NULL_NODE,
            link: cs_node,
            flags: 0,
            len: u64::try_from(mf_text.len()).unwrap(),
            bytes: mf_id,
            block: None,
          }],
        )
        .unwrap();
    }
    fixture
      .index
      .append_revisions(
        &mut fixture.store,
        Log::File(b"f.txt"),
        &[NewRevision {
          node: fnode,
          p1: prev.file_node,
          p2: NULL_NODE,
          link: cs_node,
          flags: 0,
          len: u64::try_from(ftext.len()).unwrap(),
          bytes: f_id,
          block: None,
        }],
      )
      .unwrap();
    record_stored_row(
      fixture,
      (CHANGELOG_PATH, cs_node),
      (&cs_text, prev.cs_text.as_deref()),
      (spec.chunk_stored, spec.cs_deltas),
    );
    record_stored_row(
      fixture,
      (MANIFEST_PATH, mf_node),
      (&mf_text, prev.mf_text.as_deref()),
      (spec.chunk_stored, true),
    );
    record_stored_row(
      fixture,
      (b"f.txt", fnode),
      (&ftext, prev.file_text.as_deref()),
      (spec.chunk_stored, true),
    );
    fixture.cs_nodes.push(cs_node);
    fixture.objects.extend([cs_id, mf_id, f_id]);
    prev.cs_node = cs_node;
    prev.cs_text = Some(cs_text);
    if spec.skip_manifest_rev != Some(rev) {
      prev.mf_node = mf_node;
      prev.mf_text = Some(mf_text);
    }
    prev.file_node = fnode;
    prev.file_text = Some(ftext);
  }

  fn build_fixture(spec: &FixtureSpec) -> RepoFixture {
    let mut fixture = RepoFixture {
      store: ContentStore::new(32 * 1024 * 1024, spec.window).unwrap(),
      index: HgIndex::new(),
      cs_nodes: Vec::new(),
      objects: Vec::new(),
      rows: BTreeMap::new(),
      chunks: BTreeMap::new(),
      texts: BTreeMap::new(),
    };
    let mut prev = PrevCommit {
      cs_node: NULL_NODE,
      mf_node: NULL_NODE,
      file_node: NULL_NODE,
      cs_text: None,
      mf_text: None,
      file_text: None,
    };
    for rev in 0..spec.commits {
      append_one_commit(&mut fixture, spec, rev, &mut prev);
    }
    fixture
  }

  fn let_go_all(fixture: &mut RepoFixture) {
    let mut freed = 0_u64;
    for id in &fixture.objects {
      freed = freed.saturating_add(fixture.store.let_go_object_landed(id, &|_| None).0);
    }
    assert!(freed > 0, "expected let_go_object_landed to free objects");
  }

  fn answer_wants(answering: &mut Answering, fixture: &RepoFixture) {
    while let Some(want) = answering.wants().cloned() {
      match want {
        Want::Rows { logs } => {
          let out = logs
            .iter()
            .map(|(path, nodes)| {
              nodes
                .iter()
                .map(|n| fixture.rows.get(&(path.clone(), *n)).copied())
                .collect()
            })
            .collect();
          answering.give(Given::Rows(out));
        }
        Want::Chunks { places } => {
          let out = places
            .iter()
            .map(|p| fixture.chunks.get(&p.payload).cloned().unwrap_or_default())
            .collect();
          answering.give(Given::Chunks(out));
        }
        Want::Texts { texts: asked, most } => give_texts(answering, fixture, &asked, most),
      }
    }
  }

  fn give_texts(answering: &mut Answering, fixture: &RepoFixture, asked: &[[u8; 32]], most: u64) {
    let mut total = 0_u64;
    let mut out = Vec::new();
    for id in asked {
      let text = fixture.texts.get(id).cloned().unwrap_or_default();
      total = total.saturating_add(u64::try_from(text.len()).unwrap());
      if total > most {
        answering.give(Given::TextsPast);
        return;
      }
      out.push(text);
    }
    answering.give(Given::Texts(out));
  }

  fn drive_turns(
    answering: &mut Answering,
    view: &Indexed<'_>,
    fixture: &RepoFixture,
    turn_room: u64,
  ) -> Result<Vec<u8>, Refusal> {
    let mut wire = Vec::new();
    for _ in 0..10_000 {
      answer_wants(answering, fixture);
      let mut room = Admission::new(turn_room);
      if !answering.step(view, &mut room, &mut wire)? {
        return Ok(wire);
      }
    }
    Err(Refusal::Store {
      what: "exceeded turn bound",
    })
  }

  fn decode_cg_from_bundle(wire: &[u8]) -> (Version, Changegroup<'static>) {
    let bundle = Bundle2::decode(wire, &mut big_room()).unwrap();
    let (idx, part) = bundle
      .top_level()
      .find(|(_, part)| part.is(b"changegroup"))
      .expect("changegroup part");
    let version = Version::from_part_param(part.param(b"version")).unwrap();
    let payload = bundle.payload_bytes(idx, &mut big_room()).unwrap();
    let leaked: &'static [u8] = Box::leak(payload.into_boxed_slice());
    let cg = Changegroup::decode(leaked, version, &mut big_room()).unwrap();
    (version, cg)
  }

  fn default_state() -> State<'static> {
    State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    }
  }

  /// W6-HG-CG R1 repro1: `Answering::step_walk` coalescing on `Named` pulls under bounded
  /// `turn_room < StepCopy.bytes` must never drop `self.named` or partially mutate `seen_*` on
  /// `PastAdmission`. Expect complete, decodable changegroup with all 9 changesets, 9 manifests,
  /// and 1 file group.
  #[test]
  fn r1_repro1_named_pull_bounded_turn_room_stays_complete_and_atomic() {
    let fixture = build_fixture(&FixtureSpec {
      commits: 10,
      body_len: 128,
      window: 64 * 1024,
      chunk_stored: false,
      cs_deltas: false,
      skip_manifest_rev: None,
      cs_flags: 0,
    });
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      default_state(),
      (StepCopy::unlearned(94_797, 128), &mut big_room()),
    )
    .unwrap();
    let heads = hex(fixture.cs_nodes.last().unwrap());
    let common = hex(&fixture.cs_nodes[0]);
    let asked = Asked {
      heads: heads.as_bytes(),
      common: common.as_bytes(),
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
      ..Asked::default()
    };
    let mut answering = Answering::begin(&view, &asked, &mut big_room()).unwrap();
    let wire = drive_turns(&mut answering, &view, &fixture, 1024).unwrap();
    let (_, cg) = decode_cg_from_bundle(&wire);
    assert_eq!(cg.changelog.len(), 9);
    assert_eq!(cg.manifests.len(), 9);
    assert_eq!(cg.files.len(), 1);
    assert_eq!(cg.files[0].revisions.len(), 9);
  }

  /// W6-HG-CG R1 repro2: chunk-stored (`place.chunk == true`) clones and pulls under bounded
  /// `turn_room < StepCopy.bytes` must yield cleanly on `PastAdmission` instead of failing with
  /// `Refusal::Store`, while a genuinely corrupt chunk still refuses with `Refusal::Store`.
  #[test]
  fn r1_repro2_chunk_stored_clone_and_pull_under_bounded_turn_room() {
    let mut fixture = build_fixture(&FixtureSpec {
      commits: 12,
      body_len: 400,
      window: 4096,
      chunk_stored: true,
      cs_deltas: true,
      skip_manifest_rev: None,
      cs_flags: 0,
    });
    let_go_all(&mut fixture);
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      default_state(),
      (StepCopy::unlearned(94_797, 128), &mut big_room()),
    )
    .unwrap();
    let clone_asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
      ..Asked::default()
    };
    let mut clone_ans = Answering::begin(&view, &clone_asked, &mut big_room()).unwrap();
    let clone_wire = drive_turns(&mut clone_ans, &view, &fixture, 1800).unwrap();
    let (_, clone_cg) = decode_cg_from_bundle(&clone_wire);
    assert_eq!(clone_cg.changelog.len(), 12);
    assert_eq!(clone_cg.manifests.len(), 12);
    assert_eq!(clone_cg.files.len(), 1);

    let heads = hex(fixture.cs_nodes.last().unwrap());
    let common = hex(&fixture.cs_nodes[0]);
    let pull_asked = Asked {
      heads: heads.as_bytes(),
      common: common.as_bytes(),
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
      ..Asked::default()
    };
    let mut pull_ans = Answering::begin(&view, &pull_asked, &mut big_room()).unwrap();
    let pull_wire = drive_turns(&mut pull_ans, &view, &fixture, 1800).unwrap();
    let (_, pull_cg) = decode_cg_from_bundle(&pull_wire);
    assert_eq!(pull_cg.changelog.len(), 11);
    assert_eq!(pull_cg.manifests.len(), 11);
    assert_eq!(pull_cg.files.len(), 1);

    // Corrupt a chunk header: must still refuse with Refusal::Store, never PastAdmission.
    if let Some(first_chunk) = fixture.chunks.values_mut().next() {
      *first_chunk = vec![b'?', 0x01, 0x02, 0x03];
    }
    let mut corrupt_ans = Answering::begin(&view, &clone_asked, &mut big_room()).unwrap();
    let err = drive_turns(&mut corrupt_ans, &view, &fixture, 64 * 1024).unwrap_err();
    assert!(matches!(err, Refusal::Store { .. }), "got {err:?}");
  }

  /// W6-HG-CG R1 repro4: a stored-delta changeset whose manifest is missing from `HgIndex` must
  /// refuse with `Refusal::Store { what: "a manifest revision" }`, never emit a broken changegroup.
  #[test]
  fn r1_repro4_stored_delta_changeset_refuses_missing_manifest() {
    let mut fixture = build_fixture(&FixtureSpec {
      commits: 8,
      body_len: 300,
      window: 4096,
      chunk_stored: false,
      cs_deltas: true,
      skip_manifest_rev: Some(2),
      cs_flags: 0,
    });
    let_go_all(&mut fixture);
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      default_state(),
      (StepCopy::unlearned(u64::MAX, 128), &mut big_room()),
    )
    .unwrap();
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
      ..Asked::default()
    };
    let mut answering = Answering::begin(&view, &asked, &mut big_room()).unwrap();
    let err = drive_turns(&mut answering, &view, &fixture, 64 * 1024 * 1024).unwrap_err();
    assert_eq!(
      err,
      Refusal::Store {
        what: "a manifest revision",
      }
    );
  }

  struct InlineStreamFixture {
    store: ContentStore,
    index: HgIndex,
    rows: BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: BTreeMap<[u8; 32], Vec<u8>>,
  }

  fn add_sized_chunk(
    fixture: &mut InlineStreamFixture,
    log: Log<'_>,
    log_path: &[u8],
    rev_node: Node,
    text: &[u8],
  ) {
    let mut chunk = Vec::new();
    revlog_chunk::chunk(text, Pass::Send, &mut chunk).unwrap();
    let len = u32::try_from(chunk.len()).unwrap();
    let payload = ContentId::of(&chunk).0;
    fixture.chunks.insert(payload, chunk);
    fixture.rows.insert(
      (log_path.to_vec(), rev_node),
      StoredRevision {
        text: ContentId::of(text).0,
        base: None,
        place: StoredPlace {
          payload,
          offset: 0,
          len: u64::from(len),
          chunk: true,
        },
      },
    );
    fixture
      .index
      .keep_sized(
        &mut fixture.store,
        log,
        ToSize {
          from: 0,
          lengths: &[len],
          streamable: true,
        },
      )
      .unwrap();
  }

  fn build_inline_stream_fixture(num_files: usize) -> InlineStreamFixture {
    let mut fixture = InlineStreamFixture {
      store: ContentStore::new(16 * 1024 * 1024, 64 * 1024).unwrap(),
      index: HgIndex::new(),
      rows: BTreeMap::new(),
      chunks: BTreeMap::new(),
    };
    let mut mf_text = Vec::new();
    let mut entries = Vec::new();
    for idx in 0..num_files {
      let path = format!("f{idx:02}.txt").into_bytes();
      let ftext = format!("small inline file {idx:02}\n").into_bytes();
      let fnode = node::compute(&NULL_NODE, &NULL_NODE, &ftext).unwrap();
      let fid = fixture.store.put_object(&ftext).unwrap();
      mf_text.extend_from_slice(&path);
      mf_text.push(0);
      mf_text.extend_from_slice(hex(&fnode).as_bytes());
      mf_text.push(b'\n');
      entries.push((path, fnode, ftext, fid));
    }
    let mf_node = node::compute(&NULL_NODE, &NULL_NODE, &mf_text).unwrap();
    let mf_id = fixture.store.put_object(&mf_text).unwrap();
    let cs_text = format!("{}\nreviewer\n0 0\n\ninitial\n", hex(&mf_node)).into_bytes();
    let cs_node = node::compute(&NULL_NODE, &NULL_NODE, &cs_text).unwrap();
    let cs_id = fixture.store.put_object(&cs_text).unwrap();
    fixture
      .index
      .append_changesets(
        &mut fixture.store,
        &[NewChangeset {
          node: cs_node,
          p1: NULL_NODE,
          p2: NULL_NODE,
          flags: 0,
          len: u64::try_from(cs_text.len()).unwrap(),
          text: cs_id,
          manifest: mf_node,
          closed: false,
          branch: b"default",
        }],
      )
      .unwrap();
    fixture
      .index
      .append_revisions(
        &mut fixture.store,
        Log::Manifest,
        &[NewRevision {
          node: mf_node,
          p1: NULL_NODE,
          p2: NULL_NODE,
          link: cs_node,
          flags: 0,
          len: u64::try_from(mf_text.len()).unwrap(),
          bytes: mf_id,
          block: None,
        }],
      )
      .unwrap();
    for (path, fnode, ftext, fid) in &entries {
      fixture
        .index
        .append_revisions(
          &mut fixture.store,
          Log::File(path),
          &[NewRevision {
            node: *fnode,
            p1: NULL_NODE,
            p2: NULL_NODE,
            link: cs_node,
            flags: 0,
            len: u64::try_from(ftext.len()).unwrap(),
            bytes: *fid,
            block: None,
          }],
        )
        .unwrap();
      add_sized_chunk(&mut fixture, Log::File(path), path, *fnode, ftext);
    }
    add_sized_chunk(
      &mut fixture,
      Log::Manifest,
      MANIFEST_PATH,
      mf_node,
      &mf_text,
    );
    add_sized_chunk(
      &mut fixture,
      Log::Changelog,
      CHANGELOG_PATH,
      cs_node,
      &cs_text,
    );
    fixture
  }

  fn run_stream_with_budget(
    fixture: &InlineStreamFixture,
    budget: u64,
    turn_room: u64,
  ) -> (Vec<u8>, u64) {
    let mut streaming = Streaming::v2();
    streaming.set_step_copy(StepCopy::unlearned(budget, 128));
    let mut out = Vec::new();
    let mut index_emit_steps = 0_u64;
    loop {
      while let Some(want) = streaming.wants().cloned() {
        match want {
          Want::Rows { logs } => {
            let rows = logs
              .iter()
              .map(|(p, ns)| {
                ns.iter()
                  .map(|n| fixture.rows.get(&(p.clone(), *n)).copied())
                  .collect()
              })
              .collect();
            streaming.give_rows(rows);
          }
          Want::Chunks { places } => {
            let chunks = places
              .iter()
              .map(|p| fixture.chunks[&p.payload].clone())
              .collect();
            streaming.give_chunks(chunks);
          }
          Want::Texts { .. } => panic!("unexpected Want::Texts"),
        }
      }
      let before_out = out.len();
      let mut room = Admission::new(turn_room);
      let more = streaming
        .step(&fixture.index, &fixture.store, &mut room, &mut out)
        .unwrap();
      if out.len() > before_out {
        assert!(
          streaming.wants().is_none(),
          "step wrote bytes and also set wants()"
        );
      }
      let tally = streaming.take_tally();
      if out.len() > before_out && tally.index.steps > 0 {
        index_emit_steps = index_emit_steps.saturating_add(1);
      }
      if !more {
        return (out, index_emit_steps);
      }
    }
  }

  /// W6-HG-CG R1 repro3: consecutive held inline file logs coalesce within `StepCopy` budget
  /// (`index_emit_steps < num_inline_files`), producing byte-identical stream output to uncoalesced
  /// emission while never emitting bytes on the same step that sets `wants()`.
  #[test]
  fn r1_repro3_streaming_coalesces_consecutive_held_inline_logs() {
    let num_files = 16_usize;
    let fixture = build_inline_stream_fixture(num_files);
    let (coalesced_out, coalesced_steps) =
      run_stream_with_budget(&fixture, 65_536, 64 * 1024 * 1024);
    let (uncoalesced_out, _) = run_stream_with_budget(&fixture, 1, 64 * 1024 * 1024);
    assert_eq!(coalesced_out, uncoalesced_out);
    assert!(
      coalesced_steps < u64::try_from(num_files).unwrap(),
      "expected inline log coalescing (index_emit_steps={coalesced_steps} < {num_files})"
    );
  }

  /// W6-HG-CG R1 repro3 hardening: a multi-revision inline log whose second chunk is unbuffered
  /// must NOT coalesce into a prior log's step (never writing bytes and setting `wants()` in the
  /// same step), and a stale-length second inline log must refuse cleanly on its own step.
  #[test]
  fn r1_repro3_multi_rev_partial_chunk_and_stale_second_log_stay_clean() {
    let mut fixture = build_inline_stream_fixture(2);
    // Add a second revision to f01.txt so f01.txt has 2 revisions (0 and 1).
    let path1 = b"f01.txt";
    let f0_node = fixture
      .index
      .revision(&fixture.store, Log::File(path1), 0)
      .unwrap()
      .node;
    let f1_text = b"second inline revision of f01\n";
    let f1_node = node::compute(&f0_node, &NULL_NODE, f1_text).unwrap();
    let f1_id = fixture.store.put_object(f1_text).unwrap();
    let cs0 = fixture.index.changeset(&fixture.store, 0).unwrap().node;
    fixture
      .index
      .append_revisions(
        &mut fixture.store,
        Log::File(path1),
        &[NewRevision {
          node: f1_node,
          p1: f0_node,
          p2: NULL_NODE,
          link: cs0,
          flags: 0,
          len: u64::try_from(f1_text.len()).unwrap(),
          bytes: f1_id,
          block: None,
        }],
      )
      .unwrap();
    let mut chunk1 = Vec::new();
    revlog_chunk::chunk(f1_text, Pass::Send, &mut chunk1).unwrap();
    let len1 = u32::try_from(chunk1.len()).unwrap();
    let payload1 = ContentId::of(&chunk1).0;
    fixture.chunks.insert(payload1, chunk1);
    fixture.rows.insert(
      (path1.to_vec(), f1_node),
      StoredRevision {
        text: ContentId::of(f1_text).0,
        base: None,
        place: StoredPlace {
          payload: payload1,
          offset: 0,
          len: u64::from(len1),
          chunk: true,
        },
      },
    );
    fixture
      .index
      .keep_sized(
        &mut fixture.store,
        Log::File(path1),
        ToSize {
          from: 1,
          lengths: &[len1],
          streamable: true,
        },
      )
      .unwrap();

    // Tight turn_room forces chunks of f01.txt to arrive across separate Want::Chunks batches;
    // run_stream_with_budget asserts no step both writes bytes and sets wants().
    let (tight_out, _) = run_stream_with_budget(&fixture, 65_536, 400);
    let (wide_out, _) = run_stream_with_budget(&fixture, 1, 64 * 1024 * 1024);
    assert_eq!(tight_out, wide_out);

    // Corrupt f01.txt rev 1 chunk length in the store: f00.txt must emit cleanly and f01.txt
    // must refuse Refused::StaleLength on its own step (never desynchronizing stage/current).
    if let Some(bytes) = fixture.chunks.get_mut(&payload1) {
      bytes.push(0x00);
    }
    let mut streaming = Streaming::v2();
    streaming.set_step_copy(StepCopy::unlearned(65_536, 128));
    let mut out = Vec::new();
    let mut err = None;
    for _ in 0..100 {
      while let Some(want) = streaming.wants().cloned() {
        match want {
          Want::Rows { logs } => {
            let rows = logs
              .iter()
              .map(|(p, ns)| {
                ns.iter()
                  .map(|n| fixture.rows.get(&(p.clone(), *n)).copied())
                  .collect()
              })
              .collect();
            streaming.give_rows(rows);
          }
          Want::Chunks { places } => {
            let chunks = places
              .iter()
              .map(|p| fixture.chunks[&p.payload].clone())
              .collect();
            streaming.give_chunks(chunks);
          }
          Want::Texts { .. } => panic!("unexpected Want::Texts"),
        }
      }
      match streaming.step(&fixture.index, &fixture.store, &mut big_room(), &mut out) {
        Ok(true) => {}
        Ok(false) => break,
        Err(refused) => {
          err = Some(refused);
          break;
        }
      }
    }
    assert!(
      matches!(err, Some(crate::render::Refused::StaleLength { .. })),
      "expected clean StaleLength refusal on second inline log, got {err:?}"
    );
  }

  /// W6-HG-CG R1 P3: corrupt index rows in changelog, manifest, and file logs must refuse with
  /// `Refusal::Store` instead of being silently skipped via `.flatten()`.
  #[test]
  fn r1_corrupt_index_row_refuses_store_instead_of_silently_skipping() {
    for (label, key, expected_what) in [
      (
        "changelog",
        vec![b'L', b'c', 0, 0, 0, 4],
        "a changeset's node",
      ),
      (
        "manifest",
        vec![b'L', b'm', 0, 0, 0, 4],
        "a manifest revision",
      ),
      (
        "file",
        vec![b'L', b'f', b'f', b'.', b't', b'x', b't', 0, 0, 0, 0, 4],
        "a file revision",
      ),
    ] {
      let mut fixture = build_fixture(&FixtureSpec {
        commits: 4,
        body_len: 64,
        window: 4096,
        chunk_stored: false,
        cs_deltas: false,
        skip_manifest_rev: None,
        cs_flags: 0,
      });
      // Overwrite row 2 with a truncated 3-byte payload that fails `decode_numbers`.
      fixture
        .index
        .rows()
        .insert(
          &mut fixture.store,
          NewRow {
            key: &key,
            contents: &[],
            payload: &[0xde, 0xad, 0xbe],
          },
        )
        .unwrap();
      let view = Indexed::new(
        &fixture.index,
        &fixture.store,
        default_state(),
        (StepCopy::unlearned(u64::MAX, 128), &mut big_room()),
      )
      .unwrap();
      let asked = Asked {
        bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
        ..Asked::default()
      };
      let mut answering = Answering::begin(&view, &asked, &mut big_room()).unwrap();
      let err = drive_turns(&mut answering, &view, &fixture, 64 * 1024 * 1024).unwrap_err();
      assert_eq!(
        err,
        Refusal::Store {
          what: expected_what,
        },
        "corrupt {label} row must refuse Store"
      );
    }
  }

  /// W6-HG-CG R1 P5: `Named::changeset` forwards real changelog revision flags in CG03 and masks
  /// them to zero in CG02.
  #[test]
  fn r1_named_changeset_forwards_real_flags_in_cg03_and_masks_in_cg02() {
    let fixture = build_fixture(&FixtureSpec {
      commits: 3,
      body_len: 32,
      window: 4096,
      chunk_stored: false,
      cs_deltas: false,
      skip_manifest_rev: None,
      cs_flags: 0x0002,
    });
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      default_state(),
      (StepCopy::unlearned(u64::MAX, 128), &mut big_room()),
    )
    .unwrap();
    let heads = hex(fixture.cs_nodes.last().unwrap());
    let common = hex(&fixture.cs_nodes[0]);
    for (caps, expected_flags) in [
      (&b"HG20,bundle2=HG20%0Achangegroup%3D03%0A"[..], 0x0002_u16),
      (&b"HG20,bundle2=HG20%0Achangegroup%3D02%0A"[..], 0_u16),
    ] {
      let asked = Asked {
        heads: heads.as_bytes(),
        common: common.as_bytes(),
        bundlecaps: caps,
        ..Asked::default()
      };
      let mut answering = Answering::begin(&view, &asked, &mut big_room()).unwrap();
      let wire = drive_turns(&mut answering, &view, &fixture, 64 * 1024 * 1024).unwrap();
      let (_, cg) = decode_cg_from_bundle(&wire);
      assert_eq!(cg.changelog.len(), 2);
      for rev in cg.group(&cg.changelog) {
        assert_eq!(rev.flags, expected_flags);
      }
    }
  }

  #[derive(Default)]
  struct WantTally {
    texts_answered: u64,
    texts_past: u64,
  }

  fn answer_wants_counted(answering: &mut Answering, fixture: &RepoFixture, tally: &mut WantTally) {
    while let Some(want) = answering.wants().cloned() {
      match want {
        Want::Rows { logs } => {
          let out = logs
            .iter()
            .map(|(path, nodes)| {
              nodes
                .iter()
                .map(|n| fixture.rows.get(&(path.clone(), *n)).copied())
                .collect()
            })
            .collect();
          answering.give(Given::Rows(out));
        }
        Want::Chunks { places } => {
          let out = places
            .iter()
            .map(|p| fixture.chunks.get(&p.payload).cloned().unwrap_or_default())
            .collect();
          answering.give(Given::Chunks(out));
        }
        Want::Texts { texts: asked, most } => {
          give_texts_counted(answering, fixture, &asked, most, tally);
        }
      }
    }
  }

  fn give_texts_counted(
    answering: &mut Answering,
    fixture: &RepoFixture,
    asked: &[[u8; 32]],
    most: u64,
    tally: &mut WantTally,
  ) {
    let mut total = 0_u64;
    let mut out = Vec::new();
    for id in asked {
      let text = fixture.texts.get(id).cloned().unwrap_or_default();
      total = total.saturating_add(u64::try_from(text.len()).unwrap());
      if total > most {
        tally.texts_past += 1;
        answering.give(Given::TextsPast);
        return;
      }
      out.push(text);
    }
    tally.texts_answered += u64::try_from(out.len()).unwrap();
    answering.give(Given::Texts(out));
  }

  fn drive_turns_counted(
    answering: &mut Answering,
    view: &Indexed<'_>,
    fixture: &RepoFixture,
    turn_room: u64,
  ) -> Result<(Vec<u8>, WantTally), Refusal> {
    let mut wire = Vec::new();
    let mut tally = WantTally::default();
    for _ in 0..10_000 {
      answer_wants_counted(answering, fixture, &mut tally);
      let mut room = Admission::new(turn_room);
      if !answering.step(view, &mut room, &mut wire)? {
        return Ok((wire, tally));
      }
    }
    Err(Refusal::Store {
      what: "exceeded turn bound",
    })
  }

  fn verify_file_group_sha1s(
    cg: &Changegroup<'_>,
    expected_count: usize,
    initial_known: Option<(Node, Vec<u8>)>,
  ) {
    assert_eq!(cg.files.len(), 1);
    assert_eq!(cg.files[0].revisions.len(), expected_count);
    let mut texts: BTreeMap<Node, Vec<u8>> = BTreeMap::new();
    if let Some((node, text)) = initial_known {
      texts.insert(node, text);
    }
    for rev in cg.group(&cg.files[0].revisions) {
      let base = if rev.base == NULL_NODE {
        Vec::new()
      } else {
        texts[&rev.base].clone()
      };
      let text = delta::apply(&base, rev.data, &mut big_room()).unwrap();
      assert_eq!(node::compute(&rev.p1, &rev.p2, &text).unwrap(), rev.node);
      texts.insert(rev.node, text);
    }
  }

  fn build_mixed_stored_and_whole_pull_fixture(
    body_len: usize,
    window: usize,
  ) -> (RepoFixture, Node, Vec<u8>) {
    let mut fixture = build_fixture(&FixtureSpec {
      commits: 6,
      body_len,
      window,
      chunk_stored: false,
      cs_deltas: false,
      skip_manifest_rev: None,
      cs_flags: 0,
    });
    let mut file_nodes = Vec::new();
    for rev in 0..6_u32 {
      let row = fixture
        .index
        .revision(&fixture.store, Log::File(b"f.txt"), rev)
        .unwrap();
      file_nodes.push(row.node);
    }
    let base_file_row = fixture.rows[&(b"f.txt".to_vec(), file_nodes[0])];
    let base_file_text = fixture.texts[&base_file_row.text].clone();
    // Revs 1..=3: stored whole so coalescing packs 3 revisions in one turn.
    for &fnode in &file_nodes[1..=3] {
      let row = fixture.rows.get_mut(&(b"f.txt".to_vec(), fnode)).unwrap();
      let ftext = fixture.texts[&row.text].clone();
      let payload = ContentId::of(&ftext).0;
      fixture.chunks.insert(payload, ftext.clone());
      row.base = None;
      row.place = StoredPlace {
        payload,
        offset: 0,
        len: u64::try_from(ftext.len()).unwrap(),
        chunk: false,
      };
    }
    // Revs 4..=5: stored delta against an unheld base -> `Pull` chooses `Sending::Whole`.
    for &fnode in &file_nodes[4..=5] {
      fixture
        .rows
        .get_mut(&(b"f.txt".to_vec(), fnode))
        .unwrap()
        .base = Some([0xcd; 32]);
    }
    let_go_all(&mut fixture);
    (fixture, file_nodes[0], base_file_text)
  }

  /// W6-HG-CG R2 P1: `Answering::step_walk` coalescing followed by a `Sending::Whole` file
  /// revision must never issue `Want::Texts` with a spent `room.left()` or permanently poison
  /// `Pull.past`, both when `turn_room < StepCopy.bytes` and when `turn_room > StepCopy.bytes`.
  #[test]
  fn r2_repro1_pull_coalescing_whole_file_revs_succeed_below_and_above_stepcopy() {
    for (body_len, window, turn_room) in [(600, 4096, 2_000_u64), (30_000, 64 * 1024, 100_000_u64)]
    {
      let (fixture, base_node, base_text) =
        build_mixed_stored_and_whole_pull_fixture(body_len, window);
      let view = Indexed::new(
        &fixture.index,
        &fixture.store,
        default_state(),
        (StepCopy::unlearned(94_797, 128), &mut big_room()),
      )
      .unwrap();
      let heads = hex(fixture.cs_nodes.last().unwrap());
      let common = hex(&fixture.cs_nodes[0]);
      let asked = Asked {
        heads: heads.as_bytes(),
        common: common.as_bytes(),
        bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
        ..Asked::default()
      };
      let mut answering = Answering::begin(&view, &asked, &mut big_room()).unwrap();
      let (wire, tally) = drive_turns_counted(&mut answering, &view, &fixture, turn_room).unwrap();
      assert_eq!(
        tally.texts_past, 0,
        "coalescing must not waste Want::Texts -> TextsPast round-trips (turn_room={turn_room})"
      );
      assert!(
        tally.texts_answered >= 2,
        "expected >= 2 whole file revisions served via Want::Texts, got {}",
        tally.texts_answered
      );
      let (_, cg) = decode_cg_from_bundle(&wire);
      assert_eq!((cg.changelog.len(), cg.manifests.len()), (5, 5));
      verify_file_group_sha1s(&cg, 5, Some((base_node, base_text)));
    }
  }

  fn drive_texts_past_recovery(
    answering: &mut Answering,
    view: &Indexed<'_>,
    fixture: &RepoFixture,
  ) -> (Vec<u8>, WantTally, bool) {
    let mut wire = Vec::new();
    let mut tally = WantTally::default();
    let mut hit_past = false;
    for _ in 0..10_000 {
      answer_wants_counted(answering, fixture, &mut tally);
      let turn = if hit_past { 4_000 } else { 300 };
      match answering.step(view, &mut Admission::new(turn), &mut wire) {
        Ok(true) => {}
        Ok(false) => break,
        Err(Refusal::PastAdmission(_)) if !hit_past && tally.texts_past > 0 => {
          let again = answering.step(view, &mut Admission::new(300), &mut wire);
          assert!(matches!(again, Err(Refusal::PastAdmission(_))));
          hit_past = true;
        }
        Err(Refusal::PastAdmission(_)) if !hit_past => {
          if !answering
            .step(view, &mut Admission::new(4_000), &mut wire)
            .unwrap()
          {
            break;
          }
        }
        Err(err) => panic!("unexpected refusal: {err:?}"),
      }
    }
    (wire, tally, hit_past)
  }

  /// W6-HG-CG R2 P1 layer (a): when `Pull` genuinely hits `Given::TextsPast` on a turn too small
  /// for a `Sending::Whole` file revision (`before == 0`), retrying at the same room refuses
  /// `PastAdmission`, and retrying on a later turn with strictly more room clears `Pull.past` and
  /// completes cleanly.
  #[test]
  fn r2_p1_pull_texts_past_clears_and_retries_on_larger_turn_room() {
    let (fixture, base_node, base_text) = build_mixed_stored_and_whole_pull_fixture(600, 4096);
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      default_state(),
      (StepCopy::unlearned(u64::MAX, 128), &mut big_room()),
    )
    .unwrap();
    let heads = hex(fixture.cs_nodes.last().unwrap());
    let common = hex(&fixture.cs_nodes[0]);
    let asked = Asked {
      heads: heads.as_bytes(),
      common: common.as_bytes(),
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
      ..Asked::default()
    };
    let mut answering = Answering::begin(&view, &asked, &mut big_room()).unwrap();
    let (wire, tally, hit_past) = drive_texts_past_recovery(&mut answering, &view, &fixture);
    assert!(
      hit_past,
      "expected Pull to trigger and recover from TextsPast"
    );
    assert_eq!(tally.texts_past, 1);
    let (_, cg) = decode_cg_from_bundle(&wire);
    assert_eq!((cg.changelog.len(), cg.manifests.len()), (5, 5));
    verify_file_group_sha1s(&cg, 5, Some((base_node, base_text)));
  }

  /// W6-HG-CG R2 P3 (`repro2` + evicted `files.sent` fallback): cloning a 30-rev single-file
  /// history under `begin_room = 1024 B` succeeds without `PastAdmission`, and when non-consecutive
  /// file deltas rest on a base evicted from `files.sent`, `Walk` falls back cleanly to
  /// `Want::Texts` (preserving exact SHA-1s and zero wasted `TextsPast` under coalescing).
  #[test]
  fn r2_repro2_tight_begin_room_single_file_clone_and_evicted_file_base_fallback() {
    let mut linear = build_fixture(&FixtureSpec {
      commits: 30,
      body_len: 64,
      window: 4096,
      chunk_stored: true,
      cs_deltas: true,
      skip_manifest_rev: None,
      cs_flags: 0,
    });
    let_go_all(&mut linear);
    let view = Indexed::new(
      &linear.index,
      &linear.store,
      default_state(),
      (StepCopy::unlearned(94_797, 128), &mut big_room()),
    )
    .unwrap();
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%2C03%0A",
      ..Asked::default()
    };
    let mut ans = Answering::begin(&view, &asked, &mut Admission::new(1024)).unwrap();
    let (wire, tally) = drive_turns_counted(&mut ans, &view, &linear, 64 * 1024 * 1024).unwrap();
    assert_eq!(tally.texts_past, 0);
    let (_, cg) = decode_cg_from_bundle(&wire);
    assert_eq!((cg.changelog.len(), cg.manifests.len()), (30, 30));
    verify_file_group_sha1s(&cg, 30, None);

    // Now point file revs 15..30 as stored deltas against rev 0 so FIFO eviction of rev 0 from
    // `files.sent` under `begin_room = 1024` forces `FileWhole` `Want::Texts` fallback!
    let f0 = linear
      .index
      .revision(&linear.store, Log::File(b"f.txt"), 0)
      .unwrap()
      .node;
    let f0_row = linear.rows[&(b"f.txt".to_vec(), f0)];
    let f0_text = linear.texts[&f0_row.text].clone();
    for rev in 15..30_u32 {
      let fnode = linear
        .index
        .revision(&linear.store, Log::File(b"f.txt"), rev)
        .unwrap()
        .node;
      let row = linear.rows.get_mut(&(b"f.txt".to_vec(), fnode)).unwrap();
      let ftext = linear.texts[&row.text].clone();
      let mut d = Vec::new();
      delta::encode_lines(&f0_text, &ftext, &mut d).unwrap();
      let mut chunk = Vec::new();
      revlog_chunk::chunk(&d, Pass::Send, &mut chunk).unwrap();
      let payload = ContentId::of(&chunk).0;
      let len = u64::try_from(chunk.len()).unwrap();
      linear.chunks.insert(payload, chunk);
      row.base = Some(f0_row.text);
      row.place = StoredPlace {
        payload,
        offset: 0,
        len,
        chunk: true,
      };
    }
    let view2 = Indexed::new(
      &linear.index,
      &linear.store,
      default_state(),
      (StepCopy::unlearned(94_797, 128), &mut big_room()),
    )
    .unwrap();
    for turn_room in [64 * 1024 * 1024_u64, 2_000_u64] {
      let mut ans2 = Answering::begin(&view2, &asked, &mut Admission::new(1024)).unwrap();
      let (wire2, tally2) = drive_turns_counted(&mut ans2, &view2, &linear, turn_room).unwrap();
      assert_eq!(
        tally2.texts_past, 0,
        "coalescing must not waste Want::Texts -> TextsPast on evicted file base (turn_room={turn_room})"
      );
      assert!(
        tally2.texts_answered > 0,
        "expected Want::Texts fallback to fire for evicted files.sent base"
      );
      let (_, cg2) = decode_cg_from_bundle(&wire2);
      assert_eq!((cg2.changelog.len(), cg2.manifests.len()), (30, 30));
      verify_file_group_sha1s(&cg2, 30, None);
    }
  }
}

/// W9 R1 regressions guarding `bug1` (duplicate `STREAM2` file header on `PastAdmission` retry),
/// `bug2` (`finish_streamed_phaseroots` dropping `phaseroots` on `before == 0` multi-step turn
/// retry), `bug3` (cross-turn uncharged `stream.scratch` HTTP 500 aborts), and `streamed_head`
/// atomicity on `room.charge` failure.
mod stream2_r1_regression {
  use std::collections::BTreeMap;

  use slates_vcs::{ContentId, ContentStore};

  use crate::bundle2::{Bundle2, Event};
  use crate::compression::{self, Engine};
  use crate::http::Request as HgRequest;
  use crate::index::{HgIndex, Log, NewChangeset, NewRevision, ToSize};
  use crate::phases::{Phase, PhaseHead};
  use crate::render::{StepCopy, StoreWants, StoredPlace, StoredRevision, Streaming, Want};
  use crate::revlog_chunk::{self, Pass};
  use crate::serve::getbundle::{Answering, Asked, Given};
  use crate::serve::http::{self as hg_http, Begun, Compression, Compressor, Media};
  use crate::serve::indexed::{Indexed, State};
  use crate::serve::{Refusal, session};
  use crate::{Admission, NULL_NODE, Node, node};

  struct Stream2Fixture {
    store: ContentStore,
    index: HgIndex,
    rows: BTreeMap<Node, StoredRevision>,
    chunks: BTreeMap<[u8; 32], Vec<u8>>,
    lengths: Vec<u32>,
    tip: Node,
  }

  fn incompressible_ascii(seed: u64, len: usize) -> String {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
      state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
      let mut z = state;
      z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
      z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
      let byte = u8::try_from((z ^ (z >> 31)) % 94).unwrap() + 0x21;
      out.push(char::from(byte));
    }
    out
  }

  fn add_sized_file(fixture: &mut Stream2Fixture, path: &[u8], link: Node, seed: u64, len: usize) {
    let ftext = incompressible_ascii(seed, len).into_bytes();
    let fid = fixture.store.put_object(&ftext).unwrap();
    let fnode = node::compute(&NULL_NODE, &NULL_NODE, &ftext).unwrap();
    fixture
      .index
      .append_revisions(
        &mut fixture.store,
        Log::File(path),
        &[NewRevision {
          node: fnode,
          p1: NULL_NODE,
          p2: NULL_NODE,
          link,
          flags: 0,
          len: u64::try_from(ftext.len()).unwrap(),
          bytes: fid,
          block: None,
        }],
      )
      .unwrap();
    let mut fchunk = Vec::new();
    revlog_chunk::chunk(&ftext, Pass::Send, &mut fchunk).unwrap();
    let flen = u64::try_from(fchunk.len()).unwrap();
    let fpayload = ContentId::of(&fchunk).0;
    fixture.rows.insert(
      fnode,
      StoredRevision {
        text: fid.0,
        base: None,
        place: StoredPlace {
          payload: fpayload,
          offset: 0,
          len: flen,
          chunk: true,
        },
      },
    );
    fixture.chunks.insert(fpayload, fchunk);
    fixture
      .index
      .keep_sized(
        &mut fixture.store,
        Log::File(path),
        ToSize {
          from: 0,
          lengths: &[u32::try_from(flen).unwrap()],
          streamable: true,
        },
      )
      .unwrap();
  }

  fn make_fixture(count: u32, body_len: usize, extra_files: &[(&[u8], usize)]) -> Stream2Fixture {
    let mut fixture = Stream2Fixture {
      store: ContentStore::new(16 * 1024 * 1024, 16 * 1024).unwrap(),
      index: HgIndex::new(),
      rows: BTreeMap::new(),
      chunks: BTreeMap::new(),
      lengths: Vec::new(),
      tip: NULL_NODE,
    };
    let mut first_cs = NULL_NODE;
    for revision in 0..count {
      let body = incompressible_ascii(u64::from(revision), body_len);
      let text = format!(
        "{}\nreviewer\n{revision} 0\n\nreview revision {revision}{body}\n",
        "0".repeat(40)
      )
      .into_bytes();
      let id = fixture.store.put_object(&text).unwrap();
      let hash = node::compute(&fixture.tip, &NULL_NODE, &text).unwrap();
      if revision == 0 {
        first_cs = hash;
      }
      fixture
        .index
        .append_changesets(
          &mut fixture.store,
          &[NewChangeset {
            node: hash,
            p1: fixture.tip,
            p2: NULL_NODE,
            flags: 0,
            len: u64::try_from(text.len()).unwrap(),
            text: id,
            manifest: NULL_NODE,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      let mut chunk = Vec::new();
      revlog_chunk::chunk(&text, Pass::Send, &mut chunk).unwrap();
      let len = u64::try_from(chunk.len()).unwrap();
      let payload = ContentId::of(&chunk).0;
      fixture.rows.insert(
        hash,
        StoredRevision {
          text: id.0,
          base: None,
          place: StoredPlace {
            payload,
            offset: 0,
            len,
            chunk: true,
          },
        },
      );
      fixture.chunks.insert(payload, chunk);
      fixture.lengths.push(u32::try_from(len).unwrap());
      fixture.tip = hash;
    }
    for (idx, (path, len)) in extra_files.iter().enumerate() {
      add_sized_file(
        &mut fixture,
        path,
        first_cs,
        u64::try_from(idx + 1000).unwrap(),
        *len,
      );
    }
    fixture
      .index
      .keep_sized(
        &mut fixture.store,
        Log::Changelog,
        ToSize {
          from: 0,
          lengths: &fixture.lengths,
          streamable: true,
        },
      )
      .unwrap();
    fixture
  }

  fn feed_answering(answer: &mut Answering, f: &Stream2Fixture) {
    match answer.wants().cloned() {
      Some(Want::Rows { logs }) => answer.give(Given::Rows(
        logs
          .iter()
          .map(|(_, nodes)| nodes.iter().map(|n| f.rows.get(n).copied()).collect())
          .collect(),
      )),
      Some(Want::Chunks { places }) => answer.give(Given::Chunks(
        places
          .iter()
          .map(|p| f.chunks[&p.payload].clone())
          .collect(),
      )),
      Some(Want::Texts { .. }) => panic!("unexpected whole-text read"),
      None => {}
    }
  }

  fn feed_http(streamed: &mut hg_http::Streamed, f: &Stream2Fixture) {
    match streamed.wants().cloned() {
      Some(Want::Rows { logs }) => streamed.give_rows(
        logs
          .iter()
          .map(|(_, nodes)| nodes.iter().map(|n| f.rows.get(n).copied()).collect())
          .collect(),
      ),
      Some(Want::Chunks { places }) => streamed.give_chunks(
        places
          .iter()
          .map(|p| f.chunks[&p.payload].clone())
          .collect(),
      ),
      Some(Want::Texts { .. }) => panic!("unexpected whole-text read"),
      None => {}
    }
  }

  fn read_uvarint(payload: &[u8], at: &mut usize) -> Result<usize, String> {
    let (mut val, mut shift) = (0_u64, 0_u32);
    loop {
      let Some(&b) = payload.get(*at) else {
        return Err(format!("truncated varint at offset {}", *at));
      };
      *at += 1;
      val |= u64::from(b & 0x7f) << shift;
      if b & 0x80 == 0 {
        return usize::try_from(val).map_err(|_| "varint overflow".to_string());
      }
      shift += 7;
      if shift >= 64 {
        return Err("varint too long".to_string());
      }
    }
  }

  fn verify_stream2_wire_bytes(wire: &[u8]) -> Result<Vec<(u8, String, Vec<u8>)>, String> {
    let mut adm = Admission::new(64 * 1024 * 1024);
    let decoded = Bundle2::decode(wire, &mut adm).map_err(|e| format!("decode failed: {e:?}"))?;
    let (part_idx, part) = decoded
      .parts
      .iter()
      .enumerate()
      .find(|(_, p)| p.kind.eq_ignore_ascii_case(b"stream2"))
      .ok_or_else(|| "missing stream2 part".to_string())?;
    let filecount: usize = part
      .param(b"filecount")
      .and_then(|v| core::str::from_utf8(v).ok())
      .and_then(|s| s.parse().ok())
      .ok_or("missing filecount")?;
    let bytecount: usize = part
      .param(b"bytecount")
      .and_then(|v| core::str::from_utf8(v).ok())
      .and_then(|s| s.parse().ok())
      .ok_or("missing bytecount")?;
    let payload = collect_part_payload(&decoded, part_idx);
    parse_stream2_entries_bytes(&payload, filecount, bytecount)
  }

  fn verify_stream2_wire(wire: &[u8]) -> Result<Vec<(u8, String, usize)>, String> {
    verify_stream2_wire_bytes(wire).map(|files| {
      files
        .into_iter()
        .map(|(src, name, data)| (src, name, data.len()))
        .collect()
    })
  }

  fn collect_part_payload(decoded: &Bundle2<'_>, part_idx: usize) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut inside = false;
    for ev in &decoded.events {
      match ev {
        Event::Open(i) if *i == part_idx => inside = true,
        Event::Chunk(chunk) if inside => payload.extend_from_slice(chunk),
        Event::Close if inside => inside = false,
        _ => {}
      }
    }
    payload
  }

  fn parse_stream2_entries_bytes(
    payload: &[u8],
    filecount: usize,
    bytecount: usize,
  ) -> Result<Vec<(u8, String, Vec<u8>)>, String> {
    let mut at = 0usize;
    let mut files = Vec::new();
    let mut sum_bytes = 0usize;
    for idx in 0..filecount {
      let &src = payload
        .get(at)
        .ok_or_else(|| format!("truncated stream2 at file #{idx}"))?;
      if src != b's' && src != b'c' {
        return Err(format!("invalid source 0x{src:02x} at file #{idx}"));
      }
      at += 1;
      let namelen = read_uvarint(payload, &mut at)?;
      let datalen = read_uvarint(payload, &mut at)?;
      if at + namelen + datalen > payload.len() {
        return Err(format!("truncated entry #{idx}"));
      }
      let name = String::from_utf8_lossy(&payload[at..at + namelen]).into_owned();
      let data = payload[at + namelen..at + namelen + datalen].to_vec();
      at += namelen + datalen;
      sum_bytes += datalen;
      files.push((src, name, data));
    }
    if at != payload.len() {
      return Err(format!("trailing bytes: {at} != {}", payload.len()));
    }
    if sum_bytes != bytecount {
      return Err(format!("bytecount mismatch: {bytecount} != {sum_bytes}"));
    }
    Ok(files)
  }

  fn stream2_asked() -> Asked<'static> {
    Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
      cg: Some(b"0"),
      stream: Some(b"1"),
      ..Default::default()
    }
  }

  /// Drives `answer` through the exact multi-step turn loop from `vcs_http/hg.rs::turn`
  /// (`taken == true` catches `PastAdmission` and retries on the next turn). Returns
  /// `Ok(Some((wire, past_retries)))` on completion, `Ok(None)` if it exceeded 4000 turns, or
  /// `Err(refusal)` on a `taken == false` refusal.
  fn drive_multi_step_turns(
    answer: &mut Answering,
    view: &Indexed<'_>,
    f: &Stream2Fixture,
    room_for_turn: impl Fn(usize) -> u64,
  ) -> Result<Option<(Vec<u8>, usize)>, Refusal> {
    let mut wire = Vec::new();
    let mut past_retries = 0usize;
    for turn in 0..4000 {
      feed_answering(answer, f);
      let mut room = Admission::new(room_for_turn(turn));
      let mut taken = false;
      loop {
        if answer.wants().is_some() {
          break;
        }
        match answer.step(view, &mut room, &mut wire) {
          Ok(true) if answer.wants().is_some() => break,
          Ok(true) => taken = true,
          Ok(false) => return Ok(Some((wire, past_retries))),
          Err(Refusal::PastAdmission(_)) if taken => {
            past_retries += 1;
            break;
          }
          Err(err) => return Err(err),
        }
      }
    }
    Ok(None)
  }

  struct PlainCompressor;
  impl Compressor for PlainCompressor {
    fn choose(&mut self, _media: Media, engines: &[Engine], _length: u64) -> Compression {
      Compression {
        engine: if engines.contains(&Engine::Uncompressed) {
          Engine::Uncompressed
        } else {
          engines[0]
        },
        level: 0,
      }
    }
  }

  fn drive_http_one_step_turns(view: &Indexed<'_>, f: &Stream2Fixture, turn_room: u64) -> Vec<u8> {
    let headers: &[(&[u8], &[u8])] = &[
      (b"X-HgProto-1", b"0.1 0.2 comp=none,zstd,zlib"),
      (
        b"X-HgArg-1",
        b"bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&stream=1",
      ),
    ];
    let req = HgRequest {
      query: b"cmd=getbundle",
      headers,
      body: &[],
    };
    let mut comp = PlainCompressor;
    let mut init_room = Admission::new(8 * 1024 * 1024);
    let mut streamed = match hg_http::begin(view, &req, 1024, &mut comp, &mut init_room) {
      Begun::Streamed(s) => s,
      Begun::Answered(a) => panic!("unexpected non-streamed answer: {:?}", a.refused),
    };
    let mut out = Vec::new();
    for _ in 0..4000 {
      feed_http(&mut streamed, f);
      let mut room = Admission::new(turn_room);
      if streamed.wants().is_some() {
        continue;
      }
      match streamed.step(view, &mut room, &mut out) {
        Ok(true) => {}
        Ok(false) => return out,
        Err(refused) => panic!("HTTP stream aborted on fresh turn: {refused:?}"),
      }
    }
    panic!("HTTP stream did not complete in 4000 turns");
  }

  /// W9 R1 P1 (`bug1`): sweeping tight `turn_room` across `data/a.txt.i` + `00changelog.i` under
  /// `vcs_http/hg.rs::turn` multi-step retry semantics must NEVER emit duplicate `STREAM2` file
  /// headers when `Streaming::index_row` hits `PastAdmission` at `rev == 0`.
  #[test]
  fn stream2_bug1_no_duplicate_file_header_on_past_admission_retry() {
    let f = make_fixture(4, 128, &[(b"a.txt", 36)]);
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut init_room = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &f.index,
      &f.store,
      state,
      (StepCopy::unlearned(65_536, 64), &mut init_room),
    )
    .unwrap();
    let asked = stream2_asked();
    let mut total_past_retries = 0usize;
    let mut completed = 0usize;
    for turn_room in 120u64..420u64 {
      let mut answer =
        Answering::begin(&view, &asked, &mut Admission::new(8 * 1024 * 1024)).unwrap();
      let Ok(done) = drive_multi_step_turns(&mut answer, &view, &f, |turn| {
        if turn < 2 { 8 * 1024 * 1024 } else { turn_room }
      }) else {
        continue;
      };
      let (wire, retries) = done.expect("stream completed in 4000 turns");
      completed += 1;
      total_past_retries += retries;
      let files = verify_stream2_wire(&wire)
        .unwrap_or_else(|err| panic!("corrupt stream2 at turn_room={turn_room}: {err}"));
      assert!(
        files
          .iter()
          .any(|(s, n, _)| *s == b's' && n == "00changelog.i")
      );
    }
    assert!(completed > 0, "at least one tight turn_room completed");
    assert!(
      total_past_retries > 0,
      "sweep must actually exercise PastAdmission retries (non-vacuity)"
    );
  }

  /// W9 R1 P2 (`bug2`): under `vcs_http/hg.rs::turn` multi-step semantics (`Deferred -> retry on
  /// same exhausted room with before == 0 -> next turn`), `finish_streamed_phaseroots` must
  /// restore `stream.phaseroots` on `PastAdmission` and deliver every file including `phaseroots`.
  #[test]
  fn stream2_bug2_phaseroots_preserved_across_multi_step_turn_exhaustion() {
    let f = make_fixture(32, 320, &[]);
    let max_chunk = u64::from(f.lengths.iter().copied().max().unwrap());
    let turn_room = max_chunk + 10;
    let roots = [PhaseHead {
      phase: Phase::Draft,
      node: f.tip,
    }];
    let state = State {
      roots: &roots,
      bookmarks: &[],
      publishing: false,
      markers: &[],
    };
    let mut init_room = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &f.index,
      &f.store,
      state,
      (StepCopy::unlearned(max_chunk, 64), &mut init_room),
    )
    .unwrap();
    let mut answer = Answering::begin(&view, &stream2_asked(), &mut init_room).unwrap();
    let (wire, retries) = drive_multi_step_turns(&mut answer, &view, &f, |_| turn_room)
      .unwrap()
      .expect("stream completed in 4000 turns");
    assert!(
      retries > 0,
      "multi-step turn must actually retry past exhausted room (non-vacuity)"
    );
    let files = verify_stream2_wire(&wire).expect("valid stream2 wire");
    assert!(
      files
        .iter()
        .any(|(s, n, _)| *s == b's' && n == "phaseroots"),
      "phaseroots must not be dropped: {files:?}"
    );
    assert!(
      files
        .iter()
        .any(|(s, n, _)| *s == b'c' && n == "branch2-served"),
      "branch2-served present: {files:?}"
    );
  }

  /// W9 R1 P1 (`bug3`): HTTP `hg_http::Streamed::step` yielding after 1 step per turn must NEVER
  /// accumulate uncharged bytes across turns or overshoot half of `turn_room` on coalescing
  /// (tested on both ~50 KiB split chunks and consecutive ~40 KiB inline files under 120 KiB room).
  #[test]
  fn stream2_bug3_http_quantum_yield_never_aborts_on_coalesced_chunks() {
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let step_bytes = 65_536u64;
    let turn_room = 120 * 1024u64;

    // Case A: 4 split changelog chunks of ~50 KiB each.
    let split = make_fixture(4, 60 * 1024, &[]);
    let mut init = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &split.index,
      &split.store,
      state,
      (StepCopy::unlearned(step_bytes, 64), &mut init),
    )
    .unwrap();
    let wire_a = drive_http_one_step_turns(&view, &split, turn_room);
    let body_a = wire_a
      .strip_prefix(b"\x04none")
      .expect("HTTP v0.2 none engine prefix");
    let files_a = verify_stream2_wire(body_a).expect("valid split HTTP stream2");
    assert!(
      files_a
        .iter()
        .any(|(s, n, _)| *s == b's' && n == "00changelog.d")
    );

    // Case B: two consecutive ~40 KiB inline filelogs (2 * 40 KiB = 80 KiB > half of 120 KiB).
    let inline = make_fixture(2, 64, &[(b"a.bin", 40 * 1024), (b"b.bin", 40 * 1024)]);
    let mut init2 = Admission::new(8 * 1024 * 1024);
    let view2 = Indexed::new(
      &inline.index,
      &inline.store,
      state,
      (StepCopy::unlearned(step_bytes, 64), &mut init2),
    )
    .unwrap();
    let wire_b = drive_http_one_step_turns(&view2, &inline, turn_room);
    let body_b = wire_b
      .strip_prefix(b"\x04none")
      .expect("HTTP v0.2 none engine prefix");
    let files_b = verify_stream2_wire(body_b).expect("valid inline HTTP stream2");
    assert!(
      files_b
        .iter()
        .any(|(s, n, _)| *s == b's' && n == "data/a.bin.i")
    );
    assert!(
      files_b
        .iter()
        .any(|(s, n, _)| *s == b's' && n == "data/b.bin.i")
    );
  }

  /// W9 R1 P4: `streamed_head` must truncate `written` when `room.charge` fails so retrying on a
  /// subsequent turn with sufficient room emits a single clean `HG20` + `STREAM2` part header.
  #[test]
  fn stream2_head_is_atomic_on_room_charge_failure() {
    let f = make_fixture(2, 64, &[]);
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut init = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &f.index,
      &f.store,
      state,
      (StepCopy::unlearned(65_536, 64), &mut init),
    )
    .unwrap();
    let mut answer = Answering::begin(&view, &stream2_asked(), &mut init).unwrap();
    let mut wire = Vec::new();
    // Advance past Counted::Counting (Kept -> Head) into streamed_head with tiny room.
    let mut tiny = Admission::new(16);
    let refused = answer.step(&view, &mut tiny, &mut wire);
    assert!(
      matches!(refused, Err(Refusal::PastAdmission(_))),
      "expected streamed_head PastAdmission on 16 B room, got {refused:?}"
    );
    assert!(wire.is_empty(), "refused streamed_head must write nothing");

    // Retry with generous room and verify single clean STREAM2 part header.
    let (rest, _) = drive_multi_step_turns(&mut answer, &view, &f, |_| 8 * 1024 * 1024)
      .unwrap()
      .expect("stream completed in 4000 turns");
    wire.extend_from_slice(&rest);
    let files = verify_stream2_wire(&wire).expect("valid stream2 after streamed_head retry");
    assert!(
      files
        .iter()
        .any(|(s, n, _)| *s == b's' && n == "00changelog.i")
    );
    assert!(
      files
        .iter()
        .any(|(s, n, _)| *s == b'c' && n == "branch2-base")
    );
  }

  struct ChoiceCompressor {
    engine: Engine,
    level: i32,
  }

  impl Compressor for ChoiceCompressor {
    fn choose(&mut self, _media: Media, engines: &[Engine], _length: u64) -> Compression {
      let engine = if engines.contains(&self.engine) {
        self.engine
      } else {
        engines[0]
      };
      let level = match engine {
        Engine::Uncompressed => 0,
        Engine::Bzip2 => self.level.max(1),
        _ => self.level,
      };
      Compression { engine, level }
    }
  }

  fn make_branched_fixture(
    count: u32,
    distinct_branches: bool,
    compressible_body: bool,
  ) -> Stream2Fixture {
    let mut f = Stream2Fixture {
      store: ContentStore::new(64 * 1024 * 1024, 16 * 1024).unwrap(),
      index: HgIndex::new(),
      rows: BTreeMap::new(),
      chunks: BTreeMap::new(),
      lengths: Vec::new(),
      tip: NULL_NODE,
    };
    for revision in 0..count {
      let branch_owned = if distinct_branches {
        format!("feature/team-alpha/release-branch-{revision:05}")
      } else {
        "default".to_string()
      };
      let text = if compressible_body {
        format!(
          "{}\nreviewer\n{revision} 0\n\ncommit {revision}\n",
          "0".repeat(40)
        )
        .into_bytes()
      } else {
        format!(
          "{}\nreviewer\n{revision} 0\nbranch:{branch_owned}\n\nreview revision {revision}\n",
          "0".repeat(40)
        )
        .into_bytes()
      };
      let id = f.store.put_object(&text).unwrap();
      let hash = node::compute(&f.tip, &NULL_NODE, &text).unwrap();
      f.index
        .append_changesets(
          &mut f.store,
          &[NewChangeset {
            node: hash,
            p1: f.tip,
            p2: NULL_NODE,
            flags: 0,
            len: u64::try_from(text.len()).unwrap(),
            text: id,
            manifest: NULL_NODE,
            closed: false,
            branch: branch_owned.as_bytes(),
          }],
        )
        .unwrap();
      let mut chunk = Vec::new();
      revlog_chunk::chunk(&text, Pass::Send, &mut chunk).unwrap();
      let len = u64::try_from(chunk.len()).unwrap();
      let payload = ContentId::of(&chunk).0;
      f.rows.insert(
        hash,
        StoredRevision {
          text: id.0,
          base: None,
          place: StoredPlace {
            payload,
            offset: 0,
            len,
            chunk: true,
          },
        },
      );
      f.chunks.insert(payload, chunk);
      f.lengths.push(u32::try_from(len).unwrap());
      f.tip = hash;
    }
    f.index
      .keep_sized(
        &mut f.store,
        Log::Changelog,
        ToSize {
          from: 0,
          lengths: &f.lengths,
          streamable: true,
        },
      )
      .unwrap();
    f
  }

  fn add_file_revs(f: &mut Stream2Fixture, path: &[u8], link: Node, texts: &[Vec<u8>]) {
    let mut parent = NULL_NODE;
    let mut flens = Vec::new();
    for ftext in texts {
      let fid = f.store.put_object(ftext).unwrap();
      let fnode = node::compute(&parent, &NULL_NODE, ftext).unwrap();
      f.index
        .append_revisions(
          &mut f.store,
          Log::File(path),
          &[NewRevision {
            node: fnode,
            p1: parent,
            p2: NULL_NODE,
            link,
            flags: 0,
            len: u64::try_from(ftext.len()).unwrap(),
            bytes: fid,
            block: None,
          }],
        )
        .unwrap();
      let mut fchunk = Vec::new();
      revlog_chunk::chunk(ftext, Pass::Send, &mut fchunk).unwrap();
      let flen = u64::try_from(fchunk.len()).unwrap();
      let fpayload = ContentId::of(&fchunk).0;
      f.rows.insert(
        fnode,
        StoredRevision {
          text: fid.0,
          base: None,
          place: StoredPlace {
            payload: fpayload,
            offset: 0,
            len: flen,
            chunk: true,
          },
        },
      );
      f.chunks.insert(fpayload, fchunk);
      flens.push(u32::try_from(flen).unwrap());
      parent = fnode;
    }
    f.index
      .keep_sized(
        &mut f.store,
        Log::File(path),
        ToSize {
          from: 0,
          lengths: &flens,
          streamable: true,
        },
      )
      .unwrap();
  }

  fn inflate_http_stream2(
    streamed: &hg_http::Streamed,
    proto_header: Option<&[u8]>,
    out: &[u8],
  ) -> Vec<u8> {
    let chosen = streamed.engine();
    let mut plain = Vec::new();
    let mut adm = Admission::new(128 * 1024 * 1024);
    if proto_header.is_some() && streamed.media_type() == b"application/mercurial-0.2" {
      let nlen = usize::from(out[0]);
      let body = &out[1 + nlen..];
      if chosen == Engine::Uncompressed {
        return body.to_vec();
      }
      compression::inflate(chosen, body, &mut adm, &mut plain).expect("inflate v0.2 stream");
    } else {
      compression::inflate(Engine::Zlib, out, &mut adm, &mut plain).expect("inflate v0.1 zlib");
    }
    plain
  }

  fn drive_http_engine_plain(
    view: &Indexed<'_>,
    f: &Stream2Fixture,
    (proto_header, engine): (Option<&[u8]>, Engine),
    (turn_room, one_step_per_turn): (u64, bool),
  ) -> Vec<u8> {
    let mut headers: Vec<(&[u8], &[u8])> = Vec::new();
    if let Some(proto) = proto_header {
      headers.push((b"X-HgProto-1", proto));
    }
    headers.push((
      b"X-HgArg-1",
      b"bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&stream=1",
    ));
    let req = HgRequest {
      query: b"cmd=getbundle",
      headers: &headers,
      body: &[],
    };
    let mut comp = ChoiceCompressor { engine, level: 1 };
    let mut init_room = Admission::new(64 * 1024 * 1024);
    let mut streamed = match hg_http::begin(view, &req, 1024, &mut comp, &mut init_room) {
      Begun::Streamed(s) => s,
      Begun::Answered(a) => panic!("unexpected non-streamed answer: {:?}", a.refused),
    };
    assert_eq!(streamed.engine(), engine);
    let mut out = Vec::new();
    for _ in 0..20_000 {
      feed_http(&mut streamed, f);
      let mut room = Admission::new(turn_room);
      let mut taken = false;
      loop {
        if streamed.wants().is_some() {
          break;
        }
        match streamed.step(view, &mut room, &mut out) {
          Ok(true) if streamed.wants().is_some() => break,
          Ok(true) => {
            taken = true;
            if one_step_per_turn {
              break;
            }
          }
          Ok(false) => {
            return inflate_http_stream2(&streamed, proto_header, &out);
          }
          Err(session::Refused::Serve(Refusal::PastAdmission(_))) if taken => break,
          Err(refused) => {
            panic!(
              "HTTP 500 abort (engine={engine:?}, room={turn_room}, taken={taken}): {refused:?}"
            )
          }
        }
      }
    }
    panic!("HTTP stream2 did not finish in 20000 turns");
  }

  fn drive_http_engine(
    view: &Indexed<'_>,
    f: &Stream2Fixture,
    (proto_header, engine): (Option<&[u8]>, Engine),
    (turn_room, one_step_per_turn): (u64, bool),
  ) -> Vec<(u8, String, usize)> {
    let plain = drive_http_engine_plain(
      view,
      f,
      (proto_header, engine),
      (turn_room, one_step_per_turn),
    );
    verify_stream2_wire(&plain).expect("valid stream2 wire")
  }

  /// W9 R2 P1 (`compressed_coalescing`): engine-aware coalescing must succeed across all 4
  /// compressed HTTP modes (`http_v1_zlib`, `http_v2_zstd`, `http_v2_zlib`, `http_v2_bzip2`) with
  /// both `one_step = false` and `one_step = true`, never exceeding `compression::bound`.
  #[test]
  fn stream2_r2_compressed_coalescing_across_all_http_engines() {
    let f = make_branched_fixture(500, false, true);
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut init_room = Admission::new(16 * 1024 * 1024);
    let view = Indexed::new(
      &f.index,
      &f.store,
      state,
      (StepCopy::unlearned(65_536, 64), &mut init_room),
    )
    .unwrap();
    let cases: &[(Option<&[u8]>, Engine)] = &[
      (None, Engine::Zlib),
      (Some(b"0.1 0.2 comp=zstd,zlib"), Engine::Zstd),
      (Some(b"0.1 0.2 comp=zlib"), Engine::Zlib),
      (Some(b"0.1 0.2 comp=bzip2"), Engine::Bzip2),
    ];
    for &(proto, engine) in cases {
      for one_step in [false, true] {
        let files = drive_http_engine(&view, &f, (proto, engine), (50_000, one_step));
        assert_eq!(files.len(), 5, "engine={engine:?} one_step={one_step}");
      }
    }
  }

  /// W9 R2 P1 (`unsliced_branch2`): a 2,000-branch repo (`branch2-base` ~ 166 KiB) under
  /// `step_copy = 64 KiB`, `turn_room = 256 KiB` must slice `SmallCacheFile` cleanly across turns
  /// for both default uncompressed HTTP v0.2 (`one_step = false/true`) and compressed engines.
  #[test]
  fn stream2_r2_sliced_branch2_multi_branch_uncompressed_and_compressed() {
    let f = make_branched_fixture(2000, true, false);
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut init_room = Admission::new(64 * 1024 * 1024);
    let view = Indexed::new(
      &f.index,
      &f.store,
      state,
      (StepCopy::unlearned(65_536, 64), &mut init_room),
    )
    .unwrap();
    let cases: &[(Option<&[u8]>, Engine, bool)] = &[
      (
        Some(b"0.1 0.2 comp=none,zstd,zlib"),
        Engine::Uncompressed,
        false,
      ),
      (
        Some(b"0.1 0.2 comp=none,zstd,zlib"),
        Engine::Uncompressed,
        true,
      ),
      (Some(b"0.1 0.2 comp=zstd,zlib"), Engine::Zstd, true),
      (Some(b"0.1 0.2 comp=zlib"), Engine::Zlib, true),
      (Some(b"0.1 0.2 comp=bzip2"), Engine::Bzip2, true),
    ];
    for &(proto, engine, one_step) in cases {
      let files = drive_http_engine(&view, &f, (proto, engine), (256 * 1024, one_step));
      assert_eq!(files.len(), 5);
      let branch2_len = files
        .iter()
        .find(|(s, n, _)| *s == b'c' && n == "branch2-base")
        .map(|(_, _, len)| *len)
        .expect("branch2-base present");
      assert!(
        branch2_len > 128 * 1024,
        "non-vacuity: branch2-base ({branch2_len}) must exceed half of 256 KiB turn room"
      );
    }
  }

  /// W9 R2 P3 (`r2_before0_inline` & `r2_before0_rbc`): multi-item batching on `before == 0`
  /// (`can_coalesce_inline_log`, `index_entry_log`, `data_chunk_log`, `emit_rbc_batch`) must cap
  /// at the engine's safe plain-byte target so `http::Streamed::step` never aborts with HTTP 500.
  #[test]
  fn stream2_r2_before0_multi_item_batching_respects_safe_plain_cap() {
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let proto = Some(b"0.1 0.2 comp=none,zstd,zlib".as_slice());

    // Case A: two ~36 KiB inline files under 100-120 KiB room.
    let f_a = make_fixture(2, 64, &[(b"a.bin", 36 * 1024), (b"b.bin", 36 * 1024)]);
    let view_a = Indexed::new(
      &f_a.index,
      &f_a.store,
      state,
      (
        StepCopy::unlearned(65_536, 64),
        &mut Admission::new(16 * 1024 * 1024),
      ),
    )
    .unwrap();
    for room in [100 * 1024_u64, 110 * 1024, 120 * 1024] {
      let files = drive_http_engine(&view_a, &f_a, (proto, Engine::Uncompressed), (room, true));
      assert!(files.iter().any(|(_, n, _)| n == "data/b.bin.i"));
    }

    // Case B: single inline file with 80 revisions of ~1.2 KiB each under 100-140 KiB room.
    let mut f_b = make_fixture(2, 64, &[]);
    let link_b = f_b.index.changeset(&f_b.store, 0).unwrap().node;
    let revs: Vec<Vec<u8>> = (0..80)
      .map(|i| incompressible_ascii(i + 500, 1200).into_bytes())
      .collect();
    add_file_revs(&mut f_b, b"multi.bin", link_b, &revs);
    let view_b = Indexed::new(
      &f_b.index,
      &f_b.store,
      state,
      (
        StepCopy::unlearned(65_536, 64),
        &mut Admission::new(16 * 1024 * 1024),
      ),
    )
    .unwrap();
    for room in [100 * 1024_u64, 120 * 1024, 140 * 1024] {
      let files = drive_http_engine(&view_b, &f_b, (proto, Engine::Uncompressed), (room, true));
      assert!(files.iter().any(|(_, n, _)| n == "data/multi.bin.i"));
    }

    // Case C: split changelog (100 chunks x 1.2 KiB) under 100-120 KiB room.
    let f_c = make_fixture(100, 1200, &[]);
    let view_c = Indexed::new(
      &f_c.index,
      &f_c.store,
      state,
      (
        StepCopy::unlearned(65_536, 64),
        &mut Admission::new(16 * 1024 * 1024),
      ),
    )
    .unwrap();
    for room in [100 * 1024_u64, 120 * 1024] {
      let files = drive_http_engine(&view_c, &f_c, (proto, Engine::Uncompressed), (room, true));
      assert!(files.iter().any(|(_, n, _)| n == "00changelog.d"));
    }

    // Case D: `rbc-revs-v2` (3,000 commits) under 10-16 KiB room (`one_step = false` and `true`).
    let f_d = make_fixture(3000, 32, &[]);
    let view_d = Indexed::new(
      &f_d.index,
      &f_d.store,
      state,
      (
        StepCopy::unlearned(65_536, 64),
        &mut Admission::new(16 * 1024 * 1024),
      ),
    )
    .unwrap();
    for room in [10_000_u64, 12_000, 14_000, 16_000] {
      for one_step in [false, true] {
        let files = drive_http_engine(
          &view_d,
          &f_d,
          (proto, Engine::Uncompressed),
          (room, one_step),
        );
        assert!(
          files
            .iter()
            .any(|(s, n, _)| *s == b'c' && n == "rbc-revs-v2")
        );
      }
    }
  }

  /// W9 R2 P4: in `Streaming::data_one`, emitting an empty (`length == 0`) chunk at `rev == 0`
  /// followed by `admission.left() < rev1_length` must advance cleanly to `rev == 1` (`Ok(None)`)
  /// without throwing `PastAdmission`, clearing `self.chunks`, or issuing a redundant `Want::Chunks`.
  #[test]
  fn stream2_r2_data_one_empty_chunk_avoids_redundant_chunk_want() {
    let mut f = make_fixture(2, 64, &[]);
    let link = f.index.changeset(&f.store, 0).unwrap().node;
    let big = incompressible_ascii(99, 175 * 1024).into_bytes();
    add_file_revs(&mut f, b"split_empty.bin", link, &[Vec::new(), big]);

    let mut streaming = Streaming::v2();
    streaming.set_step_copy(StepCopy::unlearned(65_536, 64));
    let mut out = Vec::new();
    let mut chunk_wants = 0_usize;
    let mut tight_data_tested = false;
    for _ in 0..200 {
      if let Some(want) = streaming.wants().cloned() {
        match want {
          Want::Rows { logs } => streaming.give_rows(
            logs
              .iter()
              .map(|(_, nodes)| nodes.iter().map(|n| f.rows.get(n).copied()).collect())
              .collect(),
          ),
          Want::Chunks { places } => {
            chunk_wants += 1;
            streaming.give_chunks(
              places
                .iter()
                .map(|p| f.chunks[&p.payload].clone())
                .collect(),
            );
          }
          Want::Texts { .. } => panic!("unexpected whole-text read"),
        }
      }
      // Once chunks are prefetched for `Stage::Data(0)` (empty rev 0 + ~148 KiB rev 1), step once
      // with a tight 1 KiB room: rev 0 (0 B) must commit and rev 1 must defer cleanly (`Ok(true)`)
      // while keeping rev 1 buffered in `self.chunks`.
      let use_tight = streaming.in_data() && chunk_wants == 1 && !tight_data_tested;
      let mut room = Admission::new(if use_tight { 1024 } else { 16 * 1024 * 1024 });
      let more = streaming
        .step(&f.index, &f.store, &mut room, &mut out)
        .expect("empty rev 0 + tight rev 1 must defer cleanly without PastAdmission");
      if use_tight {
        tight_data_tested = true;
        assert!(
          streaming.wants().is_none(),
          "tight step after empty rev 0 must NOT trigger a redundant Want::Chunks"
        );
      }
      if !more {
        break;
      }
    }
    assert!(
      tight_data_tested,
      "non-vacuity: tight Stage::Data(0) step ran"
    );
    assert_eq!(
      chunk_wants, 1,
      "all chunks fit in the single initial Want::Chunks prefetch; expected 0 redundant round-trips"
    );
  }

  fn append_draft_changeset(f: &mut Stream2Fixture, p1: Node, rev: u32) -> Node {
    let text = format!("{}\nreviewer\n{rev} 0\n\ncommit {rev}\n", "0".repeat(40)).into_bytes();
    let id = f.store.put_object(&text).unwrap();
    let hash = node::compute(&p1, &NULL_NODE, &text).unwrap();
    f.index
      .append_changesets(
        &mut f.store,
        &[NewChangeset {
          node: hash,
          p1,
          p2: NULL_NODE,
          flags: 0,
          len: u64::try_from(text.len()).unwrap(),
          text: id,
          manifest: NULL_NODE,
          closed: false,
          branch: b"default",
        }],
      )
      .unwrap();
    let mut chunk = Vec::new();
    revlog_chunk::chunk(&text, Pass::Send, &mut chunk).unwrap();
    let len = u64::try_from(chunk.len()).unwrap();
    let payload = ContentId::of(&chunk).0;
    f.rows.insert(
      hash,
      StoredRevision {
        text: id.0,
        base: None,
        place: StoredPlace {
          payload,
          offset: 0,
          len,
          chunk: true,
        },
      },
    );
    f.chunks.insert(payload, chunk);
    f.lengths.push(u32::try_from(len).unwrap());
    f.tip = hash;
    hash
  }

  fn make_draft_roots_fixture(n_roots: u32) -> (Stream2Fixture, Vec<PhaseHead>) {
    let mut f = Stream2Fixture {
      store: ContentStore::new(128 * 1024 * 1024, 16 * 1024).unwrap(),
      index: HgIndex::new(),
      rows: BTreeMap::new(),
      chunks: BTreeMap::new(),
      lengths: Vec::new(),
      tip: NULL_NODE,
    };
    let root = append_draft_changeset(&mut f, NULL_NODE, 0);
    let mut draft_roots = Vec::with_capacity(usize::try_from(n_roots).unwrap());
    for i in 0..n_roots {
      let node = append_draft_changeset(&mut f, root, i + 1);
      draft_roots.push(PhaseHead {
        phase: Phase::Draft,
        node,
      });
    }
    f.index
      .keep_sized(
        &mut f.store,
        Log::Changelog,
        ToSize {
          from: 0,
          lengths: &f.lengths,
          streamable: true,
        },
      )
      .unwrap();
    (f, draft_roots)
  }

  fn expected_phaseroots_oracle(draft_roots: &[PhaseHead]) -> Vec<u8> {
    use std::io::Write;
    let mut nodes: Vec<Node> = draft_roots.iter().map(|h| h.node).collect();
    nodes.sort_unstable();
    nodes.dedup();
    let mut out = Vec::with_capacity(nodes.len() * 43);
    for node in nodes {
      out.extend_from_slice(b"1 ");
      for byte in node {
        write!(&mut out, "{byte:02x}").unwrap();
      }
      out.push(b'\n');
    }
    out
  }

  /// W9 R3 P2 (`unsliced_phaseroots`): a non-publishing repo with 3,100 draft roots (`phaseroots`
  /// = 133,300 B > half of 256 KiB turn room) under `step_copy = 64 KiB`, `turn_room = 256 KiB`
  /// must slice `phaseroots` cleanly through the shared `SlicedFile` cursor across all 4 engines
  /// (`Uncompressed`, `Zstd`, `Zlib`, `Bzip2`) with both `one_step = false` and `one_step = true`,
  /// delivering exact `[s] phaseroots` bytes and trailing `[c]` caches without HTTP 500 aborts.
  #[test]
  fn stream2_r3_sliced_phaseroots_large_draft_roots_all_engines() {
    let (f, draft_roots) = make_draft_roots_fixture(3100);
    let expected_roots = expected_phaseroots_oracle(&draft_roots);
    assert_eq!(expected_roots.len(), 3100 * 43);
    assert!(
      expected_roots.len() > 128 * 1024,
      "non-vacuity: phaseroots ({}) must exceed half of 256 KiB turn room",
      expected_roots.len()
    );
    let state = State {
      roots: &draft_roots,
      bookmarks: &[],
      publishing: false,
      markers: &[],
    };
    let mut init_room = Admission::new(64 * 1024 * 1024);
    let view = Indexed::new(
      &f.index,
      &f.store,
      state,
      (StepCopy::unlearned(65_536, 64), &mut init_room),
    )
    .unwrap();
    let engines: &[(Option<&[u8]>, Engine)] = &[
      (Some(b"0.1 0.2 comp=none,zstd,zlib"), Engine::Uncompressed),
      (Some(b"0.1 0.2 comp=zstd,zlib"), Engine::Zstd),
      (Some(b"0.1 0.2 comp=zlib"), Engine::Zlib),
      (Some(b"0.1 0.2 comp=bzip2"), Engine::Bzip2),
    ];
    for &(proto, engine) in engines {
      for one_step in [false, true] {
        let plain = drive_http_engine_plain(&view, &f, (proto, engine), (256 * 1024, one_step));
        let files = verify_stream2_wire_bytes(&plain).unwrap_or_else(|e| {
          panic!("corrupt stream2 (engine={engine:?} one_step={one_step}): {e}")
        });
        let phaseroots = files
          .iter()
          .find(|(src, name, _)| *src == b's' && name == "phaseroots")
          .map(|(_, _, data)| data.as_slice())
          .expect("phaseroots entry present");
        assert_eq!(
          phaseroots,
          expected_roots.as_slice(),
          "sliced phaseroots byte mismatch (engine={engine:?} one_step={one_step})"
        );
        assert!(
          files
            .iter()
            .any(|(src, name, _)| *src == b'c' && name == "branch2-base"),
          "branch2-base present after sliced phaseroots"
        );
        assert!(
          files
            .iter()
            .any(|(src, name, _)| *src == b'c' && name == "branch2-served"),
          "branch2-served present after sliced phaseroots"
        );
      }
    }
  }
}
