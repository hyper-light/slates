//! A-618's tests (§4.17.1 "A push is a work", shared piece 4): pushes built from trees in a content-addressed store,
//! submitted to a green and read back. The oracle walks both whole trees and compares them path by path; the build must
//! make its work, byte for byte, while reading only the subtrees whose ids changed, which its counters and the store's
//! own prove; and every accepted push must leave the green holding exactly what the client pushed (the client-fidelity
//! test, item 4).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::{
  Building, Built, DeferredPush, EntryKind, HEAD_ATTRIBUTE, ObjectKey, Push, PushObjects,
  PushRefused, ROOT, Reads, TreeEntry, Unavailable, build, identity,
};
use crate::engine::{Green, Increment, Outcome};
use crate::increment::{DeriveError, PostStatePlan, VolumeOp, compose_volume_planned};
use crate::ops_doc::{OpKind, OpsDoc};
use crate::special::{SpecialKind, SpecialNode};
use crate::verdict::MergeConflictClass;

/// An object of the store.
#[derive(Clone, Debug)]
enum Object {
  /// A tree's entries.
  Tree(Vec<TreeEntry>),
  /// A blob's bytes.
  Blob(Vec<u8>),
}

/// A content-addressed store, as a tool's is: an object's id is the hash of its kind and bytes, so a subtree that did
/// not change keeps its id. It counts what it is asked, so a test can prove from the store's side what a build read.
#[derive(Default)]
struct Store {
  /// The objects by id.
  objects: BTreeMap<ObjectKey, Object>,
  /// Trees given.
  trees_given: Cell<u64>,
  /// Blobs whose bytes were given.
  blobs_given: Cell<u64>,
}

/// An id of twenty bytes, as SHA-1's, from the hash of a kind and bytes.
fn key(kind: &[u8], bytes: &[u8]) -> ObjectKey {
  let mut hasher = blake3::Hasher::new();
  hasher.update(kind);
  hasher.update(&(bytes.len() as u64).to_le_bytes());
  hasher.update(bytes);
  ObjectKey::new(&hasher.finalize().as_bytes()[..20]).unwrap()
}

impl Store {
  /// Puts a blob; its id.
  fn put_blob(&mut self, bytes: &[u8]) -> ObjectKey {
    let id = key(b"blob", bytes);
    self.objects.insert(id, Object::Blob(bytes.to_vec()));
    id
  }

  /// Puts a tree of `entries`, whatever their order; its id, from its entries sorted by name.
  fn put_tree(&mut self, mut entries: Vec<TreeEntry>) -> ObjectKey {
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut encoded = Vec::new();
    for entry in &entries {
      encoded.push(entry.kind as u8);
      encoded.extend_from_slice(&entry.name);
      encoded.push(0);
      encoded.extend_from_slice(entry.id.as_bytes());
    }
    let id = key(b"tree", &encoded);
    self.objects.insert(id, Object::Tree(entries));
    id
  }
}

impl PushObjects for Store {
  fn tree(&self, id: ObjectKey) -> Result<Vec<TreeEntry>, Unavailable> {
    self.trees_given.set(self.trees_given.get() + 1);
    match self.objects.get(&id) {
      Some(Object::Tree(entries)) => Ok(entries.clone()),
      Some(Object::Blob(_)) => Err(Unavailable::NotATree),
      None => Err(Unavailable::Missing),
    }
  }

  fn blob_len(&self, id: ObjectKey) -> Result<u64, Unavailable> {
    match self.objects.get(&id) {
      Some(Object::Blob(bytes)) => Ok(bytes.len() as u64),
      Some(Object::Tree(_)) => Err(Unavailable::NotABlob),
      None => Err(Unavailable::Missing),
    }
  }

  fn blob(&self, id: ObjectKey) -> Result<Cow<'_, [u8]>, Unavailable> {
    self.blobs_given.set(self.blobs_given.get() + 1);
    match self.objects.get(&id) {
      Some(Object::Blob(bytes)) => Ok(Cow::Borrowed(bytes)),
      Some(Object::Tree(_)) => Err(Unavailable::NotABlob),
      None => Err(Unavailable::Missing),
    }
  }
}

/// What a path of a branch holds.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
  /// A file: its bytes, and whether it is executable.
  File(Vec<u8>, bool),
  /// A symbolic link and its target.
  Link(String),
  /// A submodule's link and the commit it stands at (A-637).
  Submodule(ObjectKey),
}

/// A branch's tree as its paths: files and links by path, each directory implied by the paths beneath it, as git's
/// trees hold them.
type Files = BTreeMap<String, Node>;

/// A tree of nested directories, as `put` builds it.
#[derive(Default)]
struct Dir {
  /// The entries by name.
  entries: BTreeMap<String, DirEntry>,
}

/// An entry of a [`Dir`].
enum DirEntry {
  /// A file or a link.
  Leaf(Node),
  /// A subtree.
  Dir(Dir),
}

/// Puts `files` in `store` as trees, one a directory: the root's id.
fn put(store: &mut Store, files: &Files) -> ObjectKey {
  let mut root = Dir::default();
  for (path, node) in files {
    let mut dir = &mut root;
    let mut parts: Vec<&str> = path.split('/').collect();
    let last = parts.pop().unwrap();
    for part in parts {
      let entry = dir
        .entries
        .entry(part.to_owned())
        .or_insert_with(|| DirEntry::Dir(Dir::default()));
      let DirEntry::Dir(inner) = entry else {
        panic!("{path} under a file");
      };
      dir = inner;
    }
    dir
      .entries
      .insert(last.to_owned(), DirEntry::Leaf(node.clone()));
  }
  put_dir(store, &root)
}

/// Puts one directory and everything beneath it; its id.
fn put_dir(store: &mut Store, dir: &Dir) -> ObjectKey {
  let mut entries = Vec::new();
  for (name, entry) in &dir.entries {
    let (kind, id) = match entry {
      DirEntry::Dir(inner) => (EntryKind::Directory, put_dir(store, inner)),
      DirEntry::Leaf(Node::File(bytes, false)) => (EntryKind::File, store.put_blob(bytes)),
      DirEntry::Leaf(Node::File(bytes, true)) => (EntryKind::Executable, store.put_blob(bytes)),
      DirEntry::Leaf(Node::Link(target)) => (EntryKind::Symlink, store.put_blob(target.as_bytes())),
      DirEntry::Leaf(Node::Submodule(commit)) => (EntryKind::Submodule, *commit),
    };
    entries.push(TreeEntry {
      name: name.as_bytes().to_vec(),
      kind,
      id,
    });
  }
  store.put_tree(entries)
}

/// Every path of the tree `root` and what it is, its subtrees included, by walking the whole tree (the oracle's way):
/// the root itself under the empty path.
fn flatten(store: &Store, root: Option<ObjectKey>) -> BTreeMap<String, (EntryKind, ObjectKey)> {
  let mut out = BTreeMap::new();
  let Some(root) = root else {
    return out;
  };
  out.insert(String::new(), (EntryKind::Directory, root));
  let mut pending = vec![(String::new(), root)];
  while let Some((path, id)) = pending.pop() {
    let Some(Object::Tree(entries)) = store.objects.get(&id) else {
      panic!("no tree {id:?}");
    };
    for entry in entries {
      let name = String::from_utf8(entry.name.clone()).unwrap();
      let child = if path.is_empty() {
        name
      } else {
        format!("{path}/{name}")
      };
      if entry.kind == EntryKind::Directory {
        pending.push((child.clone(), entry.id));
      }
      out.insert(child, (entry.kind, entry.id));
    }
  }
  out
}

/// The bytes of blob `id`, read past the counters.
fn bytes_of(store: &Store, id: ObjectKey) -> Vec<u8> {
  match store.objects.get(&id) {
    Some(Object::Blob(bytes)) => bytes.clone(),
    other => panic!("no blob {id:?}: {other:?}"),
  }
}

/// Whether two kinds are both files, executable or not.
fn files(a: EntryKind, b: EntryKind) -> bool {
  let file = |kind| matches!(kind, EntryKind::File | EntryKind::Executable);
  file(a) && file(b)
}

/// What the oracle expects of a push from `base` to `pushed`.
#[derive(Debug)]
enum Expected {
  /// The work, and what the build must have read.
  Work(Box<Increment>, Reads),
  /// A refusal for a path changing kind: the paths that do.
  KindChanged(BTreeSet<String>),
}

/// A tree flattened: each path's kind and object.
type Flat = BTreeMap<String, (EntryKind, ObjectKey)>;

/// What the oracle lays while it walks the two trees: the journal, the bytes of each added or changed file and the
/// encoding of each added or changed submodule link (the post-state is laid from them), and the reads a walk by
/// identity must make.
#[derive(Default)]
struct Laying {
  journal: Vec<VolumeOp>,
  contents: BTreeMap<String, Vec<u8>>,
  encoded: BTreeMap<String, Vec<u8>>,
  reads: Reads,
}

/// The oracle: compares the two whole trees path by path, with neither identity nor order taken from the build, and
/// makes the journal the design states (§4.17.1 item 2): removals deepest first, then additions and changes parents
/// first, then the head. It composes it against the green's base, lays the post-state from the trees' own bytes, and
/// counts the reads a walk by identity must make: both trees of each directory whose id changed, the one tree of a
/// directory on one side alone, a skip for each directory whose id stayed beneath one that was read.
fn oracle(store: &Store, green: &Green, push: &Push<'_>) -> Expected {
  let based = flatten(store, push.base_tree);
  let given = flatten(store, Some(push.tree));
  let changed_kind = changed_kinds(&based, &given);
  if !changed_kind.is_empty() {
    return Expected::KindChanged(changed_kind);
  }
  let mut laying = Laying::default();
  lay_removals(&based, &given, &mut laying.journal);
  for (path, (kind, id)) in &given {
    if !path.is_empty() {
      lay_entry(store, path, (*kind, *id), based.get(path), &mut laying);
    }
  }
  if let Some(head) = push.head {
    laying.journal.push(VolumeOp::SetXattr {
      path: ROOT.to_owned(),
      name: HEAD_ATTRIBUTE.to_owned(),
      value: head.to_vec(),
    });
  }
  count_tree_reads(&based, &given, &mut laying.reads);
  let base = green.base_for(push.base_version, &laying.journal);
  let (doc, plan) = compose_volume_planned(&base, &laying.journal).unwrap();
  let post = lay_post(&doc, &plan, &laying, push.head);
  let id = identity(&push.name, push.base_version, &doc, &post);
  Expected::Work(
    Box::new(Increment {
      id,
      base: push.base_version,
      doc,
      post_state: post,
      evidence: Vec::new(),
      named: Default::default(),
    }),
    laying.reads,
  )
}

/// The paths both trees hold whose kind changed, other than between a file and an executable one.
fn changed_kinds(based: &Flat, given: &Flat) -> BTreeSet<String> {
  based
    .iter()
    .filter_map(|(path, (was, _))| {
      let (now, _) = given.get(path)?;
      (was != now && !files(*was, *now)).then(|| path.clone())
    })
    .collect()
}

/// The oracle's removals: each path the base holds and the push does not, deepest first.
fn lay_removals(based: &Flat, given: &Flat, journal: &mut Vec<VolumeOp>) {
  for (path, (kind, _)) in based.iter().rev() {
    if given.contains_key(path) {
      continue;
    }
    journal.push(match kind {
      EntryKind::Directory => VolumeOp::Rmdir { path: path.clone() },
      _ => VolumeOp::Unlink { path: path.clone() },
    });
  }
}

/// The oracle's addition or change of the pushed `entry` at `path`, which the base held as `was`.
fn lay_entry(
  store: &Store,
  path: &str,
  entry: (EntryKind, ObjectKey),
  was: Option<&(EntryKind, ObjectKey)>,
  laying: &mut Laying,
) {
  let (kind, id) = entry;
  let same = was == Some(&entry);
  match kind {
    EntryKind::Directory if was.is_none() => laying.journal.push(VolumeOp::Mkdir {
      path: path.to_owned(),
    }),
    EntryKind::Symlink if !same => lay_symlink(store, path, id, was.is_some(), laying),
    EntryKind::File | EntryKind::Executable => lay_file(store, path, entry, was, laying),
    EntryKind::Submodule if !same => lay_gitlink(path, id, was.is_some(), laying),
    EntryKind::Directory | EntryKind::Symlink | EntryKind::Submodule => {}
  }
}

/// A symbolic link added or changed (`replaces`: the base held something at its path).
fn lay_symlink(store: &Store, path: &str, id: ObjectKey, replaces: bool, laying: &mut Laying) {
  let target = String::from_utf8(bytes_of(store, id)).unwrap();
  laying.reads.blobs += 1;
  if replaces {
    laying.journal.push(VolumeOp::Unlink {
      path: path.to_owned(),
    });
  }
  laying.journal.push(VolumeOp::Symlink {
    path: path.to_owned(),
    target,
  });
}

/// A file, executable or not, the push holds: its bytes laid if they changed, its mode if it changed.
fn lay_file(
  store: &Store,
  path: &str,
  (kind, id): (EntryKind, ObjectKey),
  was: Option<&(EntryKind, ObjectKey)>,
  laying: &mut Laying,
) {
  let bytes = bytes_of(store, id);
  if was.is_none_or(|(_, was_id)| *was_id != id) {
    lay_bytes(path, bytes, was.is_some(), laying);
  }
  let executable = kind == EntryKind::Executable;
  let was_executable = was.is_some_and(|(kind, _)| *kind == EntryKind::Executable);
  if (was.is_none() && executable) || (was.is_some() && executable != was_executable) {
    laying.journal.push(VolumeOp::SetMode {
      path: path.to_owned(),
      mode: if executable { 0o755 } else { 0o644 },
    });
  }
}

/// A file's new bytes: created, or truncated when `replaces` (the base held it), then extended by its bytes if any.
fn lay_bytes(path: &str, bytes: Vec<u8>, replaces: bool, laying: &mut Laying) {
  laying.journal.push(if replaces {
    VolumeOp::Truncate {
      path: path.to_owned(),
      len: 0,
    }
  } else {
    VolumeOp::Create {
      path: path.to_owned(),
    }
  });
  if !bytes.is_empty() {
    laying.reads.blobs += 1;
    laying.journal.push(VolumeOp::Extend {
      path: path.to_owned(),
      at: 0,
      len: bytes.len() as u64,
    });
    laying.contents.insert(path.to_owned(), bytes);
  }
}

/// A submodule link added or changed (`replaces`: the base held something at its path).
fn lay_gitlink(path: &str, commit: ObjectKey, replaces: bool, laying: &mut Laying) {
  if replaces {
    laying.journal.push(VolumeOp::Unlink {
      path: path.to_owned(),
    });
  }
  let node = gitlink(commit);
  laying.encoded.insert(path.to_owned(), node.encode());
  laying.journal.push(VolumeOp::Mknod {
    path: path.to_owned(),
    node,
    mode: 0,
  });
}

/// Whether both trees hold `path` as the same object.
fn unchanged(based: &Flat, given: &Flat, path: &str) -> bool {
  let was = based.get(path);
  was.is_some() && was == given.get(path)
}

/// Whether a walk by identity reads the trees of `path`'s parent (the root always has its read).
fn parent_read(based: &Flat, given: &Flat, path: &str) -> bool {
  match path.rsplit_once('/') {
    _ if path.is_empty() => true,
    Some((parent, _)) => !unchanged(based, given, parent),
    None => !unchanged(based, given, ""),
  }
}

/// The reads a walk by identity makes: a directory's trees are read when its parent's were (the root always) and its
/// id changed; a directory whose id stayed beneath a read parent is one skip.
fn count_tree_reads(based: &Flat, given: &Flat, reads: &mut Reads) {
  let directories: BTreeSet<&String> = based
    .iter()
    .chain(given.iter())
    .filter(|(_, (kind, _))| *kind == EntryKind::Directory)
    .map(|(path, _)| path)
    .collect();
  for path in directories {
    if !parent_read(based, given, path) {
      continue;
    }
    if unchanged(based, given, path) {
      reads.skipped += 1;
    } else {
      reads.trees +=
        u64::from(based.contains_key(path.as_str())) + u64::from(given.contains_key(path.as_str()));
    }
  }
}

/// The post-state the oracle lays for `doc`: each run from the trees' own bytes, at the offset its op names.
fn lay_post(doc: &OpsDoc, plan: &PostStatePlan, laying: &Laying, head: Option<&[u8]>) -> Vec<u8> {
  let mut post = Vec::new();
  for op in doc.ops.iter().filter(|op| op.src != u64::MAX) {
    let path = doc.paths.path(op.path).unwrap();
    let run: &[u8] = match op.kind {
      OpKind::Insert | OpKind::Extend | OpKind::Overwrite => {
        let from = usize::try_from(plan[&op.src]).unwrap();
        &laying.contents[path][from..from + usize::try_from(op.len).unwrap()]
      }
      OpKind::SetXattr => head.unwrap(),
      OpKind::Mknod => laying.encoded[path].as_slice(),
      _ => continue,
    };
    let at = usize::try_from(op.src).unwrap();
    if post.len() < at + run.len() {
      post.resize(at + run.len(), 0);
    }
    post[at..at + run.len()].copy_from_slice(run);
  }
  post
}

/// The client-fidelity test (§4.17.1 item 4): `green` holds exactly `files`, each file's bytes and executable bit, each
/// link's target, each submodule link's commit, the directories they imply and nothing else, and its root's head is
/// `head`.
fn holds_exactly(green: &Green, files: &Files, head: &[u8]) {
  for (path, node) in files {
    holds_node(green, path, node);
  }
  holds_nothing_else(green, files);
  assert_eq!(green.xattr(ROOT, HEAD_ATTRIBUTE), Some(head), "the head");
}

/// The directories `files` imply: every proper prefix of each path that ends before a slash.
fn implied_dirs(files: &Files) -> BTreeSet<String> {
  let mut dirs = BTreeSet::new();
  for path in files.keys() {
    let mut at = path.as_str();
    while let Some((parent, _)) = at.rsplit_once('/') {
      at = parent;
      dirs.insert(at.to_owned());
    }
  }
  dirs
}

/// `green` holds `node` at `path`: a file's bytes and executable bit, a link's target, a submodule link's commit.
fn holds_node(green: &Green, path: &str, node: &Node) {
  match node {
    Node::File(bytes, executable) => {
      assert_eq!(
        green.content_bytes(path),
        Some(bytes.as_slice()),
        "{path}'s bytes"
      );
      let mode = green.mode(path).unwrap_or(0o644);
      assert_eq!(mode & 0o111 != 0, *executable, "{path}'s mode {mode:o}");
    }
    Node::Link(target) => assert_eq!(
      green.symlink(path),
      Some(target.as_str()),
      "{path}'s target"
    ),
    Node::Submodule(commit) => assert_eq!(
      green.special(path),
      Some(gitlink(*commit)),
      "{path}'s commit"
    ),
  }
}

/// `green` holds no file, link, submodule link or directory but those `files` name or imply.
fn holds_nothing_else(green: &Green, files: &Files) {
  let held_files: BTreeSet<String> = green.files_bytes().map(|(path, _)| path).collect();
  let wanted_files: BTreeSet<String> = files
    .iter()
    .filter(|(_, node)| matches!(node, Node::File(..)))
    .map(|(path, _)| path.clone())
    .collect();
  assert_eq!(held_files, wanted_files, "the files and nothing else");
  let base = green.current_base();
  let held_links: BTreeSet<&String> = base.symlinks.iter().map(|(path, _)| path).collect();
  let wanted_links: BTreeSet<&String> = files
    .iter()
    .filter(|(_, node)| matches!(node, Node::Link(_)))
    .map(|(path, _)| path)
    .collect();
  assert_eq!(held_links, wanted_links, "the links and nothing else");
  let held_gitlinks: BTreeSet<&String> = base.specials.iter().map(|(path, _)| path).collect();
  let wanted_gitlinks: BTreeSet<&String> = files
    .iter()
    .filter(|(_, node)| matches!(node, Node::Submodule(_)))
    .map(|(path, _)| path)
    .collect();
  assert_eq!(
    held_gitlinks, wanted_gitlinks,
    "the submodule links and nothing else"
  );
  let held_dirs: BTreeSet<String> = base.dirs.iter().cloned().collect();
  assert_eq!(
    held_dirs,
    implied_dirs(files),
    "the directories and nothing else"
  );
}

/// The special node a submodule's link to `commit` is (A-637): the commit, and no owner or time, since git records
/// none.
fn gitlink(commit: ObjectKey) -> SpecialNode {
  SpecialNode {
    kind: SpecialKind::Gitlink { commit },
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  }
}

/// A head for the `n`th push of a history, twenty bytes as git's SHA-1 commit ids.
fn head(n: u64) -> Vec<u8> {
  blake3::hash(&n.to_le_bytes()).as_bytes()[..20].to_vec()
}

/// A push of `tree` over `base_tree` at `base_version`, named for its head.
fn push<'a>(
  base_version: u64,
  base_tree: Option<ObjectKey>,
  tree: ObjectKey,
  head: &'a [u8],
) -> Push<'a> {
  Push {
    name: *blake3::hash(head).as_bytes(),
    base_version,
    base_tree,
    tree,
    head: Some(head),
  }
}

/// `files` from pairs.
fn files_of(pairs: &[(&str, Node)]) -> Files {
  pairs
    .iter()
    .map(|(path, node)| ((*path).to_owned(), node.clone()))
    .collect()
}

/// A file of `bytes`, not executable.
fn file(bytes: &[u8]) -> Node {
  Node::File(bytes.to_vec(), false)
}

/// Builds and submits a push of `files` over the branch `green` holds at its head, whose tree is `base_tree`: the
/// build, its outcome, and the pushed tree's id. Every build is held to the oracle's work and reads first.
fn land(
  store: &mut Store,
  green: &mut Green,
  base_tree: Option<ObjectKey>,
  files: &Files,
  head: &[u8],
) -> (Built, Outcome, ObjectKey) {
  let tree = put(store, files);
  let push = push(green.head(), base_tree, tree, head);
  let built = build(&push, green, store, u64::MAX).unwrap();
  assert_eq!(
    built_in_turns(&push, green, store, 3).0.unwrap(),
    built,
    "built in turns"
  );
  let Expected::Work(increment, reads) = oracle(store, green, &push) else {
    panic!("the oracle refused what the build made");
  };
  assert_eq!(built.increment, *increment, "the oracle's work");
  assert_eq!(built.reads, reads, "the oracle's reads");
  let outcome = green.submit(&built.increment);
  (built, outcome, tree)
}

/// The kinds of a document's operations, in its order.
fn kinds(increment: &Increment) -> Vec<(String, OpKind, u64, u64)> {
  increment
    .doc
    .ops
    .iter()
    .map(|op| {
      (
        increment.doc.paths.path(op.path).unwrap().to_owned(),
        op.kind,
        op.at,
        op.len,
      )
    })
    .collect()
}

/// A-618 (§4.17.1 items 2 to 4). Do: push a branch's first tree to an empty green: nested directories, an empty file,
/// an executable and a symbolic link. Expect: one work the oracle makes too, every directory read once and none
/// skipped, accepted as version 1, and the green holding exactly the pushed tree with its head.
#[test]
fn a_first_push_creates_every_path_and_sets_the_head() {
  let mut store = Store::default();
  let mut green = Green::new();
  let files = files_of(&[
    ("README", file(b"read me\n")),
    ("empty", file(b"")),
    ("run.sh", Node::File(b"#!/bin/sh\n".to_vec(), true)),
    ("src/lib.rs", file(b"fn main() {}\n")),
    ("src/deep/mod.rs", file(b"mod deep;\n")),
    ("latest", Node::Link("src/lib.rs".to_owned())),
  ]);
  let (built, outcome, _) = land(&mut store, &mut green, None, &files, &head(1));
  assert_eq!(outcome, Outcome::Accepted { version: 1 });
  assert_eq!(
    built.reads,
    Reads {
      trees: 3,
      blobs: 5,
      skipped: 0,
      named: 0
    }
  );
  holds_exactly(&green, &files, &head(1));
}

/// A-618 (§4.17.1 item 2: "never walking unchanged subtrees"). Do: push a tree that changes one file in one of three
/// directories, the other two each holding a deep subtree. Expect: the root's two trees and the changed directory's two
/// read, both unchanged directories skipped unread, by the build's count and by the store's; one blob read; the work
/// one `Delete` of the base length and one `Insert` of the new bytes at that file, and the head.
#[test]
fn a_push_reads_only_the_subtrees_whose_ids_changed() {
  let mut store = Store::default();
  let mut green = Green::new();
  let mut files = files_of(&[
    ("a/x/y/z", file(b"deep\n")),
    ("a/x/w", file(b"w\n")),
    ("b/f", file(b"twelve bytes")),
    ("c/x/y/z", file(b"also deep\n")),
  ]);
  let (_, outcome, base_tree) = land(&mut store, &mut green, None, &files, &head(1));
  assert_eq!(outcome, Outcome::Accepted { version: 1 });
  files.insert("b/f".to_owned(), file(b"seven b"));
  let tree = put(&mut store, &files);
  let second_head = head(2);
  let push = push(1, Some(base_tree), tree, &second_head);
  store.trees_given.set(0);
  store.blobs_given.set(0);
  let built = build(&push, &green, &store, u64::MAX).unwrap();
  assert_eq!(
    built.reads,
    Reads {
      trees: 4,
      blobs: 1,
      skipped: 2,
      named: 0
    }
  );
  assert_eq!(
    (store.trees_given.get(), store.blobs_given.get()),
    (4, 1),
    "the store's own count"
  );
  let ops: BTreeSet<(String, String, u64, u64)> = kinds(&built.increment)
    .into_iter()
    .map(|(path, kind, at, len)| {
      // A `SetXattr`'s `at` is its name's place in the path table, which says nothing of the file.
      let at = if kind == OpKind::SetXattr { 0 } else { at };
      (path, format!("{kind:?}"), at, len)
    })
    .collect();
  let expected: BTreeSet<(String, String, u64, u64)> = [
    (String::new(), format!("{:?}", OpKind::SetXattr), 0, 20),
    ("b/f".to_owned(), format!("{:?}", OpKind::Delete), 0, 12),
    ("b/f".to_owned(), format!("{:?}", OpKind::Insert), 0, 7),
  ]
  .into_iter()
  .collect();
  assert_eq!(ops, expected, "the head, and the file replaced whole");
  assert_eq!(
    green.submit(&built.increment),
    Outcome::Accepted { version: 2 }
  );
  holds_exactly(&green, &files, &head(2));
}

/// A-618 (§4.17.1 item 2). Do: push the executable bit alone onto a file, then off it, then a symbolic link's new
/// target, then the removal of a directory with a file and a subdirectory in it. Expect: a `SetMode` 0755 and no
/// content, then a `SetMode` 0644, then one `Symlink`, then the directory's files unlinked and both directories
/// removed; each accepted and the green holding exactly each pushed tree.
#[test]
fn modes_links_and_removed_directories_are_the_operations_the_design_names() {
  let mut store = Store::default();
  let mut green = Green::new();
  let mut files = files_of(&[
    ("tool", file(b"#!/bin/sh\n")),
    ("link", Node::Link("tool".to_owned())),
    ("gone/a", file(b"a\n")),
    ("gone/deeper/b", file(b"b\n")),
    ("kept", file(b"kept\n")),
  ]);
  let (_, _, mut tree) = land(&mut store, &mut green, None, &files, &head(1));
  let mut step = |files: &Files, n: u64, tree: &mut ObjectKey| {
    let (built, outcome, pushed) = land(&mut store, &mut green, Some(*tree), files, &head(n));
    assert_eq!(outcome, Outcome::Accepted { version: n });
    holds_exactly(&green, files, &head(n));
    *tree = pushed;
    kinds(&built.increment)
      .into_iter()
      .filter(|(path, ..)| !path.is_empty())
      .map(|(path, kind, _, len)| (path, kind, len))
      .collect::<Vec<_>>()
  };
  files.insert("tool".to_owned(), Node::File(b"#!/bin/sh\n".to_vec(), true));
  assert_eq!(
    step(&files, 2, &mut tree),
    [("tool".to_owned(), OpKind::SetMode, 0o755)]
  );
  files.insert("tool".to_owned(), file(b"#!/bin/sh\n"));
  assert_eq!(
    step(&files, 3, &mut tree),
    [("tool".to_owned(), OpKind::SetMode, 0o644)]
  );
  files.insert("link".to_owned(), Node::Link("kept".to_owned()));
  let ops = step(&files, 4, &mut tree);
  assert_eq!(ops.len(), 1);
  assert_eq!((ops[0].0.as_str(), ops[0].1), ("link", OpKind::Symlink));
  files.remove("gone/a");
  files.remove("gone/deeper/b");
  let removed: BTreeSet<(String, String)> = step(&files, 5, &mut tree)
    .into_iter()
    .map(|(path, kind, _)| (path, format!("{kind:?}")))
    .collect();
  let expected: BTreeSet<(String, String)> = [
    ("gone", OpKind::Rmdir),
    ("gone/a", OpKind::Unlink),
    ("gone/deeper", OpKind::Rmdir),
    ("gone/deeper/b", OpKind::Unlink),
  ]
  .into_iter()
  .map(|(path, kind)| (path.to_owned(), format!("{kind:?}")))
  .collect();
  assert_eq!(removed, expected);
}

/// A-618 (§4.17.1 item 3, the head operation; the root, `""`, always present). Do: land a push at version 2, then
/// submit two more pushes from version 1: one with another head that changes a different file, and one with the head
/// and the tree of the push that landed. Expect: the first meets the landed push on the root's head and is a `MetaMeta`
/// conflict there, the green unchanged; the second accepts with nothing changed, as the push already happened.
#[test]
fn two_pushes_from_one_base_meet_on_the_roots_head() {
  let mut store = Store::default();
  let mut green = Green::new();
  let base_files = files_of(&[("a", file(b"a\n")), ("b", file(b"b\n"))]);
  let (_, _, base_tree) = land(&mut store, &mut green, None, &base_files, &head(1));
  let mut first = base_files.clone();
  first.insert("a".to_owned(), file(b"first\n"));
  let first_tree = put(&mut store, &first);
  let landed = build(
    &push(1, Some(base_tree), first_tree, &head(2)),
    &green,
    &store,
    u64::MAX,
  )
  .unwrap();
  assert_eq!(
    green.submit(&landed.increment),
    Outcome::Accepted { version: 2 }
  );
  let mut second = base_files.clone();
  second.insert("b".to_owned(), file(b"second\n"));
  let second_tree = put(&mut store, &second);
  let other = build(
    &push(1, Some(base_tree), second_tree, &head(3)),
    &green,
    &store,
    u64::MAX,
  )
  .unwrap();
  let Outcome::Conflict { windows } = green.submit(&other.increment) else {
    panic!("another head from the same base must conflict");
  };
  assert_eq!(windows.len(), 1);
  assert_eq!(
    (windows[0].path.as_str(), windows[0].class),
    (ROOT, MergeConflictClass::MetaMeta)
  );
  holds_exactly(&green, &first, &head(2));
  let landed_head = head(2);
  let mut again = push(1, Some(base_tree), first_tree, &landed_head);
  again.name = [7; 32];
  let same = build(&again, &green, &store, u64::MAX).unwrap();
  assert_ne!(
    same.increment.id, landed.increment.id,
    "another submit of the same commits"
  );
  assert_eq!(
    green.submit(&same.increment),
    Outcome::Identical { version: 3 }
  );
  holds_exactly(&green, &first, &head(2));
}

/// A-618 (the green's root is the empty path, always present for modes and attributes: what the head operation
/// needs, and what an agent's `setxattr` or `chmod` on a mount's root declares). Do: compose and submit an attribute
/// and a mode on the root to an empty green. Expect: both compose, land as version 1, and read back.
#[test]
fn an_attribute_and_a_mode_on_the_root_compose_and_land() {
  let mut green = Green::new();
  let journal = [
    VolumeOp::SetXattr {
      path: ROOT.to_owned(),
      name: "user.note".to_owned(),
      value: b"root".to_vec(),
    },
    VolumeOp::SetMode {
      path: ROOT.to_owned(),
      mode: 0o700,
    },
  ];
  let base = green.base_for(0, &journal);
  let (doc, plan) = compose_volume_planned(&base, &journal).expect("the root is present");
  assert!(plan.is_empty());
  let xattr = doc
    .ops
    .iter()
    .find(|op| op.kind == OpKind::SetXattr)
    .unwrap();
  let at = usize::try_from(xattr.src).unwrap();
  let mut post = vec![0; at + usize::try_from(xattr.len).unwrap()];
  post[at..].copy_from_slice(b"root");
  let increment = Increment {
    id: [9; 32],
    base: 0,
    doc,
    post_state: post,
    evidence: Vec::new(),
    named: Default::default(),
  };
  assert_eq!(green.submit(&increment), Outcome::Accepted { version: 1 });
  assert_eq!(green.xattr(ROOT, "user.note"), Some(&b"root"[..]));
  assert_eq!(green.mode(ROOT), Some(0o700));
}

/// A-618 (a file's mode and attributes are the file's: the engine drops a special node's with it, `remove_special`, and
/// a regular file's and a directory's must go too, or a path made again takes the removed one's; found by the
/// client-fidelity test). Do: land an executable file with an attribute, and a directory with a mode; remove both in a
/// later version; make a plain file and the directory again in a third. Expect: after the removal no mode or attribute
/// stands at either path; the file made again is not executable and has no attribute; the directory has no mode.
#[test]
fn a_removed_file_and_directory_take_their_mode_and_attributes_with_them() {
  let mut green = Green::new();
  let submit = |green: &mut Green, journal: &[VolumeOp], bytes: &[u8], id: u8| {
    let base = green.base_for(green.head(), journal);
    let (doc, plan) = compose_volume_planned(&base, journal).unwrap();
    let mut post = Vec::new();
    for op in doc.ops.iter().filter(|op| op.src != u64::MAX) {
      let at = usize::try_from(op.src).unwrap();
      let run: &[u8] = match op.kind {
        OpKind::SetXattr => b"note",
        _ => {
          let from = usize::try_from(plan[&op.src]).unwrap();
          &bytes[from..from + usize::try_from(op.len).unwrap()]
        }
      };
      post.resize(post.len().max(at + run.len()), 0);
      post[at..at + run.len()].copy_from_slice(run);
    }
    let version = green.head() + 1;
    let increment = Increment {
      id: [id; 32],
      base: green.head(),
      doc,
      post_state: post,
      evidence: Vec::new(),
      named: Default::default(),
    };
    assert_eq!(green.submit(&increment), Outcome::Accepted { version });
  };
  let made = [
    VolumeOp::Create {
      path: "tool".to_owned(),
    },
    VolumeOp::Extend {
      path: "tool".to_owned(),
      at: 0,
      len: 3,
    },
    VolumeOp::SetMode {
      path: "tool".to_owned(),
      mode: 0o755,
    },
    VolumeOp::SetXattr {
      path: "tool".to_owned(),
      name: "user.note".to_owned(),
      value: b"note".to_vec(),
    },
    VolumeOp::Mkdir {
      path: "dir".to_owned(),
    },
    VolumeOp::SetMode {
      path: "dir".to_owned(),
      mode: 0o700,
    },
  ];
  submit(&mut green, &made, b"old", 1);
  assert_eq!(green.mode("tool"), Some(0o755));
  let removed = [
    VolumeOp::Unlink {
      path: "tool".to_owned(),
    },
    VolumeOp::Rmdir {
      path: "dir".to_owned(),
    },
  ];
  submit(&mut green, &removed, b"", 2);
  assert_eq!(
    (
      green.mode("tool"),
      green.xattr("tool", "user.note"),
      green.mode("dir")
    ),
    (None, None, None)
  );
  let again = [
    VolumeOp::Create {
      path: "tool".to_owned(),
    },
    VolumeOp::Extend {
      path: "tool".to_owned(),
      at: 0,
      len: 3,
    },
    VolumeOp::Mkdir {
      path: "dir".to_owned(),
    },
  ];
  submit(&mut green, &again, b"new", 3);
  assert_eq!(green.content_bytes("tool"), Some(&b"new"[..]));
  assert_eq!(
    (
      green.mode("tool"),
      green.xattr("tool", "user.note"),
      green.mode("dir")
    ),
    (None, None, None)
  );
}

/// A store of one root tree with `entries`, beside the objects they name.
fn tree_with(store: &mut Store, entries: Vec<TreeEntry>) -> ObjectKey {
  store.put_tree(entries)
}

/// An entry named `name` of `kind` naming `id`.
fn entry(name: &[u8], kind: EntryKind, id: ObjectKey) -> TreeEntry {
  TreeEntry {
    name: name.to_vec(),
    kind,
    id,
  }
}

/// `push`'s refusal to an empty green.
fn refusal(store: &Store, tree: ObjectKey) -> PushRefused {
  build(
    &push(0, None, tree, &head(1)),
    &Green::new(),
    store,
    u64::MAX,
  )
  .unwrap_err()
}

/// A-618 (§4.17.1 objects items 3 to 5). Do: push trees naming a blob the store lacks, a tree it lacks, and a blob as a
/// tree. Expect: each refused naming the path and the id, `Missing` or `NotATree`.
#[test]
fn an_object_the_store_cannot_give_is_refused_with_its_path() {
  let mut store = Store::default();
  let absent = key(b"blob", b"never put");
  let tree = tree_with(&mut store, vec![entry(b"lost", EntryKind::File, absent)]);
  assert_eq!(
    refusal(&store, tree),
    PushRefused::Object {
      path: "lost".to_owned(),
      id: absent,
      why: Unavailable::Missing
    }
  );
  let blob = store.put_blob(b"not a tree");
  let tree = tree_with(&mut store, vec![entry(b"dir", EntryKind::Directory, blob)]);
  assert_eq!(
    refusal(&store, tree),
    PushRefused::Object {
      path: "dir".to_owned(),
      id: blob,
      why: Unavailable::NotATree
    }
  );
  let gone = key(b"tree", b"never put");
  assert_eq!(
    refusal(&store, gone),
    PushRefused::Object {
      path: String::new(),
      id: gone,
      why: Unavailable::Missing
    }
  );
}

/// A-618. Do: push a tree holding each name slates cannot hold in a path (not UTF-8, empty, `.`, `..`, holding `/`,
/// holding NUL), one at a time and once beneath a directory; a tree holding one name twice; links whose targets are not
/// UTF-8 or hold NUL. Expect: each refused by kind with its path.
#[test]
fn names_and_targets_slates_cannot_hold_are_refused_by_kind() {
  let mut store = Store::default();
  let blob = store.put_blob(b"x");
  for name in [&b"\xff"[..], b"", b".", b"..", b"a/b", b"a\0b"] {
    let tree = tree_with(&mut store, vec![entry(name, EntryKind::File, blob)]);
    assert_eq!(
      refusal(&store, tree),
      PushRefused::NameNotHeld {
        path: name.to_vec()
      },
      "{name:?}"
    );
  }
  let inner = tree_with(&mut store, vec![entry(b"\xc3\x28", EntryKind::File, blob)]);
  let tree = tree_with(&mut store, vec![entry(b"dir", EntryKind::Directory, inner)]);
  assert_eq!(
    refusal(&store, tree),
    PushRefused::NameNotHeld {
      path: b"dir/\xc3\x28".to_vec()
    }
  );
  let twice = tree_with(
    &mut store,
    vec![
      entry(b"same", EntryKind::File, blob),
      entry(b"same", EntryKind::Symlink, blob),
    ],
  );
  assert_eq!(
    refusal(&store, twice),
    PushRefused::DuplicateName {
      path: "same".to_owned()
    }
  );
  for target in [&b"\xff\xfe"[..], b"a\0b"] {
    let link = store.put_blob(target);
    let tree = tree_with(&mut store, vec![entry(b"link", EntryKind::Symlink, link)]);
    assert_eq!(
      refusal(&store, tree),
      PushRefused::TargetNotHeld {
        path: "link".to_owned()
      }
    );
  }
}

/// A-637 (§4.17.2 "Trees as a volume" item 5). Do: push a tree with a submodule's link beside a file; then move the
/// link to another commit; then remove it. Expect: each the oracle's work, accepted; the green holding the link as a
/// special node of its commit (an `Mknod`), then of the other commit, then nothing at the path or its directory.
#[test]
fn a_submodule_link_lands_as_a_special_node_holding_its_commit() {
  let mut store = Store::default();
  let mut green = Green::new();
  let first = key(b"commit", b"another repository's first");
  let second = key(b"commit", b"another repository's second");
  let linked = |commit| files_of(&[("f", file(b"f\n")), ("vendor/lib", Node::Submodule(commit))]);
  let (built, outcome, tree) = land(&mut store, &mut green, None, &linked(first), &head(1));
  assert_eq!(outcome, Outcome::Accepted { version: 1 });
  let made = kinds(&built.increment)
    .into_iter()
    .any(|(path, kind, _, _)| path == "vendor/lib" && kind == OpKind::Mknod);
  assert!(made, "{:?}", kinds(&built.increment));
  holds_exactly(&green, &linked(first), &head(1));
  assert_eq!(green.special("vendor/lib"), Some(gitlink(first)));
  let (_, outcome, tree) = land(
    &mut store,
    &mut green,
    Some(tree),
    &linked(second),
    &head(2),
  );
  assert_eq!(outcome, Outcome::Accepted { version: 2 });
  holds_exactly(&green, &linked(second), &head(2));
  let unlinked = files_of(&[("f", file(b"f\n"))]);
  let (_, outcome, _) = land(&mut store, &mut green, Some(tree), &unlinked, &head(3));
  assert_eq!(outcome, Outcome::Accepted { version: 3 });
  holds_exactly(&green, &unlinked, &head(3));
  assert_eq!(green.special("vendor/lib"), None);
}

/// A push from version 1 over `base_tree` of the link `vendor/lib` at `commit`, named `name` and moving no head.
fn moved_link(
  store: &mut Store,
  green: &Green,
  base_tree: ObjectKey,
  commit: ObjectKey,
  name: u8,
) -> Built {
  let tree = put(store, &files_of(&[("vendor/lib", Node::Submodule(commit))]));
  let push = Push {
    name: [name; 32],
    base_version: 1,
    base_tree: Some(base_tree),
    tree,
    head: None,
  };
  build(&push, green, store, u64::MAX).unwrap()
}

/// A-637 (the engine: a link's commit is what it holds, as a symbolic link's target is). Do: land a submodule's link;
/// then submit, each from that version and moving no head, a push moving it to a second commit, one moving it to a
/// third, and one moving it to the second as the first did. Expect: the first accepted; the second a `CreateCreate`
/// conflict at the link, another push having moved it since its base; the third accepted, the link at the second.
#[test]
fn a_link_two_pushes_move_from_one_base_conflicts_unless_they_agree() {
  let mut store = Store::default();
  let mut green = Green::new();
  let commits: Vec<ObjectKey> = (0..3_u8).map(|n| key(b"commit", &[n])).collect();
  let linked = files_of(&[("vendor/lib", Node::Submodule(commits[0]))]);
  let (_, outcome, base_tree) = land(&mut store, &mut green, None, &linked, &head(1));
  assert_eq!(outcome, Outcome::Accepted { version: 1 });
  let first = moved_link(&mut store, &green, base_tree, commits[1], 1);
  assert_eq!(
    green.submit(&first.increment),
    Outcome::Accepted { version: 2 }
  );
  let other = moved_link(&mut store, &green, base_tree, commits[2], 2);
  let Outcome::Conflict { windows } = green.submit(&other.increment) else {
    panic!("a link two pushes moved apart must conflict");
  };
  let at: Vec<(&str, MergeConflictClass)> = windows
    .iter()
    .map(|window| (window.path.as_str(), window.class))
    .collect();
  assert_eq!(at, [("vendor/lib", MergeConflictClass::CreateCreate)]);
  let agreeing = moved_link(&mut store, &green, base_tree, commits[1], 3);
  assert!(matches!(
    green.submit(&agreeing.increment),
    Outcome::Accepted { .. } | Outcome::Identical { .. }
  ));
  assert_eq!(green.special("vendor/lib"), Some(gitlink(commits[1])));
}

/// A-618 and A-637 (GAPS §8f: the deriver's composition of a path that changes kind is owed). Do: over a landed tree,
/// push a file becoming a directory, a directory becoming a link, a link becoming a file, a file becoming a submodule's
/// link, and a submodule's link becoming a directory. Expect: `KindChanged` naming each path; the green unchanged.
#[test]
fn a_path_changing_kind_is_refused_until_its_composition_exists() {
  let mut store = Store::default();
  let mut green = Green::new();
  let commit = key(b"commit", b"another repository's");
  let base: [(&str, Node); 4] = [
    ("f", file(b"f\n")),
    ("d/x", file(b"x\n")),
    ("l", Node::Link("f".to_owned())),
    ("s", Node::Submodule(commit)),
  ];
  let base_files = files_of(&base);
  let (_, _, base_tree) = land(&mut store, &mut green, None, &base_files, &head(1));
  let changes: [(&str, &str, Node); 5] = [
    ("f", "f/inner", file(b"f\n")),
    ("d", "d", Node::Link("f".to_owned())),
    ("l", "l", file(b"now a file\n")),
    ("f", "f", Node::Submodule(commit)),
    ("s", "s/inner", file(b"s\n")),
  ];
  for (path, changed, node) in changes {
    let mut files: Files = base
      .iter()
      .filter(|(at, _)| at.split('/').next() != Some(path))
      .map(|(at, kept)| ((*at).to_owned(), kept.clone()))
      .collect();
    files.insert(changed.to_owned(), node);
    let tree = put(&mut store, &files);
    assert_eq!(
      build(
        &push(1, Some(base_tree), tree, &head(2)),
        &green,
        &store,
        u64::MAX
      ),
      Err(PushRefused::KindChanged {
        path: path.to_owned()
      }),
      "{path}"
    );
  }
  holds_exactly(&green, &base_files, &head(1));
}

/// A-618 (§4.9; the work charged as it is made). Do: push a tree holding a file of a mebibyte under a room of half a
/// mebibyte; a base version past the green's head; a store whose root tree names itself. Expect: `PastRoom` before the
/// file's bytes are read (the store gave none), `UnknownBase`, and `PastRoom` for the endless tree under a room of a
/// kibibyte.
#[test]
fn a_push_past_its_room_or_its_green_is_refused_before_it_is_held() {
  let mut store = Store::default();
  let large = store.put_blob(&vec![b'x'; 1 << 20]);
  let tree = tree_with(&mut store, vec![entry(b"large", EntryKind::File, large)]);
  let room = 1 << 19;
  let refused = build(&push(0, None, tree, &head(1)), &Green::new(), &store, room).unwrap_err();
  assert!(
    matches!(refused, PushRefused::PastRoom { asked, room: given } if asked > room && given == room),
    "{refused:?}"
  );
  assert_eq!(store.blobs_given.get(), 0, "no byte of the file was read");
  assert_eq!(
    build(
      &push(5, None, tree, &head(1)),
      &Green::new(),
      &store,
      u64::MAX
    ),
    Err(PushRefused::UnknownBase { base: 5, head: 0 })
  );
  let endless = key(b"tree", b"itself");
  store.objects.insert(
    endless,
    Object::Tree(vec![entry(b"again", EntryKind::Directory, endless)]),
  );
  assert!(matches!(
    build(
      &push(0, None, endless, &head(1)),
      &Green::new(),
      &store,
      1 << 10
    ),
    Err(PushRefused::PastRoom { .. })
  ));
}

/// A-618 with A-621 (an ops document names as many paths as its work declares; a `u16` table held 65,535). Do: push a
/// first tree of 70,000 files in one directory, past what a `u16` path table held, to an empty green. Expect: one work,
/// one tree read, accepted as version 1, and the green holding every file and the head.
#[test]
fn a_push_of_more_paths_than_a_u16_table_held_lands_as_one_work() {
  let mut store = Store::default();
  let empty = store.put_blob(b"");
  let many: Vec<TreeEntry> = (0..70_000)
    .map(|n| entry(format!("f{n}").as_bytes(), EntryKind::File, empty))
    .collect();
  let wide = tree_with(&mut store, many);
  let mut green = Green::new();
  let built = build(&push(0, None, wide, &head(1)), &green, &store, u64::MAX).unwrap();
  assert_eq!(
    built.reads,
    Reads {
      trees: 1,
      blobs: 0,
      skipped: 0,
      named: 0
    }
  );
  assert_eq!(
    green.submit(&built.increment),
    Outcome::Accepted { version: 1 }
  );
  assert_eq!(green.files_bytes().count(), 70_000);
  assert_eq!(green.content_bytes("f69999"), Some(&b""[..]));
  assert_eq!(green.xattr(ROOT, HEAD_ATTRIBUTE), Some(&head(1)[..]));
}

/// A-618. Do: push, over a landed tree, a tree that removes a file the base tree names and the green does not hold (a
/// base the green disagrees with). Expect: the deriver's refusal, typed (`UnlinkMissing`), and nothing landed.
#[test]
fn a_base_the_green_disagrees_with_is_refused_by_the_deriver() {
  let mut store = Store::default();
  let mut green = Green::new();
  let files = files_of(&[("kept", file(b"kept\n"))]);
  let (_, _, _) = land(&mut store, &mut green, None, &files, &head(1));
  let claimed = put(
    &mut store,
    &files_of(&[
      ("kept", file(b"kept\n")),
      ("ghost", file(b"never landed\n")),
    ]),
  );
  let tree = put(&mut store, &files);
  assert_eq!(
    build(
      &push(1, Some(claimed), tree, &head(2)),
      &green,
      &store,
      u64::MAX
    ),
    Err(PushRefused::Compose(DeriveError::UnlinkMissing(
      "ghost".to_owned()
    )))
  );
  holds_exactly(&green, &files, &head(1));
}

/// Format: the paths generated histories write: deep and shallow, beside one another, so a push changes some subtrees
/// and leaves others.
const SLOTS: [&str; 12] = [
  "f", "g", "l", "a/f", "a/g", "a/b/f", "a/b/l", "c/f", "c/d/f", "c/d/e/f", "c/d/e/g", "h",
];

/// Format: the bytes a generated file holds, one of them none.
const CONTENTS: [&[u8]; 4] = [b"one\n", b"two\n", b"", b"a longer line of bytes\n"];

/// Format: the targets a generated link holds.
const TARGETS: [&str; 2] = ["f", "../c/f"];

/// What one slot becomes at a step: removed (0), a file of [`CONTENTS`] (1 to 4, with its executable bit), a link to a
/// target of [`TARGETS`] (5 and 6), or a submodule's link to one of two commits (7 and 8).
fn apply(files: &Files, step: &[Option<(u8, bool)>]) -> Files {
  let mut next = files.clone();
  for (slot, change) in SLOTS.iter().zip(step) {
    let Some((choice, executable)) = change else {
      continue;
    };
    let path = (*slot).to_owned();
    match choice {
      0 => {
        next.remove(&path);
      }
      1..=4 => {
        next.insert(
          path,
          Node::File(CONTENTS[usize::from(*choice) - 1].to_vec(), *executable),
        );
      }
      5..=6 => {
        next.insert(
          path,
          Node::Link(TARGETS[usize::from(*choice) - 5].to_owned()),
        );
      }
      _ => {
        next.insert(path, Node::Submodule(key(b"commit", &[*choice])));
      }
    }
  }
  next
}

/// What the generated histories met, so the oracle's agreement is shown to cover every case it states.
#[derive(Default)]
struct Census {
  /// Pushes accepted.
  accepted: Cell<u64>,
  /// Subtrees left unread, the base's and the push's ids equal.
  skipped: Cell<u64>,
  /// Pushes refused for a path changing kind.
  kind_changes: Cell<u64>,
  /// Directories removed.
  removed_dirs: Cell<u64>,
  /// Modes set.
  modes: Cell<u64>,
  /// Links made or retargeted.
  links: Cell<u64>,
  /// Files replaced whole: a `Delete` of the base's bytes.
  replaced: Cell<u64>,
  /// Submodule links made or moved to another commit.
  gitlinks: Cell<u64>,
}

impl Census {
  /// Counts what `built` holds.
  fn count(&self, built: &Built) {
    let add = |cell: &Cell<u64>, n: u64| cell.set(cell.get() + n);
    add(&self.accepted, 1);
    add(&self.skipped, built.reads.skipped);
    for op in &built.increment.doc.ops {
      match op.kind {
        OpKind::Rmdir => add(&self.removed_dirs, 1),
        OpKind::SetMode => add(&self.modes, 1),
        OpKind::Symlink => add(&self.links, 1),
        OpKind::Delete => add(&self.replaced, 1),
        OpKind::Mknod => add(&self.gitlinks, 1),
        _ => {}
      }
    }
  }
}

/// Runs one generated history (the test below): each push built, held to the oracle, submitted and read back.
fn history(steps: &[Vec<Option<(u8, bool)>>], census: &Census) {
  let mut store = Store::default();
  let mut green = Green::new();
  let mut landed = Files::new();
  let mut landed_tree = None;
  for (n, step) in steps.iter().enumerate() {
    let files = apply(&landed, step);
    let tree = put(&mut store, &files);
    let head = head(n as u64 + 1);
    let push = push(green.head(), landed_tree, tree, &head);
    let built = build(&push, &green, &store, u64::MAX);
    match oracle(&store, &green, &push) {
      Expected::KindChanged(paths) => {
        let Err(PushRefused::KindChanged { path }) = built else {
          panic!("expected a kind change at one of {paths:?}, built {built:?}");
        };
        assert!(paths.contains(&path), "{path} is not one of {paths:?}");
        census.kind_changes.set(census.kind_changes.get() + 1);
      }
      Expected::Work(increment, reads) => {
        let built = built.unwrap();
        assert_eq!(built.increment, *increment, "the oracle's work");
        assert_eq!(built.reads, reads, "the oracle's reads");
        let version = green.head() + 1;
        assert_eq!(
          green.submit(&built.increment),
          Outcome::Accepted { version }
        );
        holds_exactly(&green, &files, &head);
        census.count(&built);
        landed = files;
        landed_tree = Some(tree);
      }
    }
  }
}

/// A-618 (§4.17.1 items 2 to 4; the oracle and the client-fidelity test). Do: run 256 generated histories of up to
/// seven pushes, each changing, adding or removing any of twelve paths, deep and shallow, as files of four contents
/// (one empty) with or without the executable bit, as links of two targets, or as submodule links to two commits; each
/// pushed over the last landed tree.
/// Expect: each build the oracle's work byte for byte, with exactly the reads a walk by identity makes; a path changing
/// kind refused naming one of the paths that do, the green unchanged; every other push accepted, leaving the green
/// holding exactly what was pushed and its head; and the histories, counted, reaching every case: subtrees skipped,
/// kind changes refused, directories removed, modes set, links made, files replaced whole, submodule links made.
#[test]
fn every_push_is_the_oracles_work_and_leaves_the_client_where_it_is() {
  let census = Census::default();
  let mut runner = proptest::test_runner::TestRunner::new(slates_test_seeds::unseeded(
    proptest::test_runner::Config::default(),
  ));
  let histories = proptest::collection::vec(
    proptest::collection::vec(proptest::option::of((0u8..9, any::<bool>())), SLOTS.len()),
    1..8,
  );
  runner
    .run(&histories, |steps| {
      history(&steps, &census);
      Ok(())
    })
    .unwrap();
  let met = [
    ("accepted", census.accepted.get()),
    ("skipped", census.skipped.get()),
    ("kind changes", census.kind_changes.get()),
    ("removed directories", census.removed_dirs.get()),
    ("modes", census.modes.get()),
    ("links", census.links.get()),
    ("replaced", census.replaced.get()),
    ("submodule links", census.gitlinks.get()),
  ];
  for (case, count) in met {
    assert!(count > 0, "the histories never met {case}: {met:?}");
  }
}

/// A test clock: each read a nanosecond later.
static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether anyone waits: always, in a build in turns.
fn someone_waits() -> bool {
  true
}

/// [`NOW`], read.
fn now() -> u64 {
  NOW.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// `push` built over turns of `units` units each (A-752), the green and the store lent a turn at a time: what it built,
/// and the turns it took.
fn built_in_turns(
  push: &Push<'_>,
  green: &Green,
  store: &Store,
  units: u64,
) -> (Result<Built, PushRefused>, u64) {
  let mut building = Building::new(push, u64::MAX, crate::pace::Pace::new(now));
  let mut turns = 0u64;
  loop {
    turns += 1;
    // The clock is read once a unit after the turn's first: a deadline `units` reads on.
    // Units of a few bytes too, so a unit's copy and hash slices are held to the one-call build.
    let at = NOW.load(std::sync::atomic::Ordering::Relaxed);
    let slices = crate::pace::Slices {
      copy_bytes: 7,
      hash_bytes: 5,
    };
    // Someone always waits, so each turn yields at its quantum of `units` reads.
    let env = slates_pace::Env {
      clock: now,
      waiting: someone_waits,
      quantum_ns: units,
      ceiling_ns: units,
      target_ppm: 1,
    };
    building.pace().turn_from(at, (env, slices));
    if let Some(built) = building.advance(green, store) {
      return (built, turns);
    }
  }
}

/// A-752 (w-git's measure: a push over a flat 3,500-file tree built its work in one step, 374 to 642 ms debug). Do:
/// land a flat tree of 2,000 files, then build a push changing every one over turns of a few units each. Expect: the
/// work the one-call build makes, byte for byte, over more turns than there are files, so no turn built a file's
/// share twice or the whole tree once; the same over turns shorter than any unit, one unit a turn.
#[test]
fn a_push_over_a_flat_tree_is_built_a_unit_at_a_time_over_many_turns() {
  const FILES: usize = 2_000;
  let mut store = Store::default();
  let mut green = Green::new();
  let named = |word: &str| -> Files {
    (0..FILES)
      .map(|at| (format!("f{at:05}"), file(format!("{word} {at}").as_bytes())))
      .collect()
  };
  let (_, outcome, tree) = land(&mut store, &mut green, None, &named("base"), &head(1));
  assert!(
    matches!(
      outcome,
      Outcome::Accepted { .. } | Outcome::Identical { .. }
    ),
    "{outcome:?}"
  );
  let pushed = put(&mut store, &named("next"));
  let second = head(2);
  let push = push(green.head(), Some(tree), pushed, &second);
  let whole = build(&push, &green, &store, u64::MAX).unwrap();
  let (built, turns) = built_in_turns(&push, &green, &store, 4);
  assert_eq!(built.unwrap(), whole);
  assert!(turns > FILES as u64, "{turns} turns for {FILES} files");
  // A turn shorter than any unit runs one unit, and the build still ends (the composition's ticks take it).
  let (built, turns) = built_in_turns(&push, &green, &store, 0);
  assert_eq!(built.unwrap(), whole);
  assert!(turns > FILES as u64, "{turns} turns for {FILES} files");
}

/// A green's reads, as [`reads_of`] takes them: its head, its head identity, its files at every version, the paths
/// each version changed, the history it retains, and its checkpoint at the head.
type GreenReads = (
  u64,
  [u8; 32],
  Vec<Vec<(String, Vec<u8>)>>,
  Vec<Vec<String>>,
  usize,
  Option<Vec<u8>>,
);

/// What a green reads as, for P2's oracle: its head, its head identity, its files at every version, the paths each
/// version changed, the history it retains, and its checkpoint at the head.
fn reads_of(green: &mut Green) -> GreenReads {
  let head = green.head();
  let files = (0..=head)
    .map(|version| {
      green
        .files_at_bytes(version)
        .into_iter()
        .map(|(path, bytes)| (path, bytes.into_owned()))
        .collect()
    })
    .collect();
  let changed = (1..=head)
    .map(|version| green.changed_between(version - 1, version))
    .collect();
  let checkpoint = green.checkpoint(head).map(|checkpoint| checkpoint.encode());
  (
    head,
    green.head_identity(),
    files,
    changed,
    green.retained_bytes().history,
    checkpoint,
  )
}

/// P2 (main's ruling of 2026-11-21 05:12; w-git's request, inbox/w-rewrite-ops-from-w-git-p2.md). Do: over generated
/// histories of pushes, land each push eagerly on one green (built, then submitted) and deferred on its twin
/// (`Green::defer` of the same push; read while owed; then `Green::materializing` built over turns of a few units and
/// `Green::materialize`), every few pushes folding both; and replay the twin's pushes from their records into a third
/// green. Expect:
/// - while the push is owed, the twin reads as before it (its head and files its base's), is not materialized, and its
///   checkpoint and fold are nothing;
/// - once materialized, the twin reads as the eager green: head, identity, every version's files and changed paths,
///   retained history, checkpoint at the head;
/// - a fold leaves them equal;
/// - every record decodes to its push, and the replayed green, deferred from records and materialized, reads the same.
#[test]
fn a_green_that_owes_a_push_materializes_to_the_eager_create() {
  let mut runner = proptest::test_runner::TestRunner::new(slates_test_seeds::unseeded(
    proptest::test_runner::Config::default(),
  ));
  let histories = proptest::collection::vec(
    proptest::collection::vec(proptest::option::of((1u8..9, any::<bool>())), SLOTS.len()),
    1..6,
  );
  runner
    .run(&histories, |steps| {
      owed_history(&steps);
      Ok(())
    })
    .unwrap();
}

/// `push`'s record round-trips; `owing` defers it at `version`, reads its base meanwhile (no checkpoint, no fold), and
/// materializes it, built in turns. The record.
fn owing_took_the_record(
  owing: &mut Green,
  (push, version): (&Push<'_>, u64),
  store: &Store,
) -> Vec<u8> {
  let record = DeferredPush::of(push).encode();
  let owed = DeferredPush::decode(&record).expect("the record decodes");
  assert_eq!(owed, DeferredPush::of(push), "the record round-trips");
  let before = reads_of(owing);
  assert_eq!(owing.defer(owed.clone()), Some(version));
  assert!(!owing.is_materialized());
  assert!(
    owing.checkpoint(owing.head()).is_none(),
    "an owing green's checkpoint is nothing"
  );
  assert_eq!(
    owing.fold_history_before(owing.head()),
    0,
    "an owing green's fold is nothing"
  );
  assert_eq!(owing.head(), before.0, "the owing green reads its base");
  assert_eq!(
    owing.files_at_bytes(before.0).len(),
    before.2.last().unwrap().len()
  );
  let (made, _) = built_in_turns(&owing.deferred().unwrap().push(), owing, store, 3);
  assert_eq!(owing.materialize(&made.unwrap().increment), Ok(version));
  assert!(owing.is_materialized());
  record
}

/// `replayed` defers the push its `record` holds at `version` and materializes it as a replay does, a pace's advances
/// to the end; a second materialization owes nothing.
fn replayed_from_record(replayed: &mut Green, record: &[u8], version: u64, store: &Store) {
  assert_eq!(
    replayed.defer(DeferredPush::decode(record).unwrap()),
    Some(version)
  );
  let mut building = replayed
    .materializing(crate::pace::Pace::unbounded(), u64::MAX)
    .unwrap();
  let made = loop {
    if let Some(made) = building.advance(replayed, store) {
      break made.unwrap();
    }
  };
  assert_eq!(replayed.materialize(&made.increment), Ok(version));
  assert_eq!(
    replayed.materialize(&made.increment),
    Err(crate::engine::Unmaterialized::NothingOwed)
  );
}

/// One history of [`a_green_that_owes_a_push_materializes_to_the_eager_create`].
fn owed_history(steps: &[Vec<Option<(u8, bool)>>]) {
  let mut store = Store::default();
  let (mut eager, mut owing, mut replayed) = (Green::new(), Green::new(), Green::new());
  let mut landed = Files::new();
  let mut landed_tree = None;
  for (n, step) in steps.iter().enumerate() {
    let files = apply(&landed, step);
    let tree = put(&mut store, &files);
    let head = head(n as u64 + 1);
    let push = push(eager.head(), landed_tree, tree, &head);
    let Ok(built) = build(&push, &eager, &store, u64::MAX) else {
      // A push the build refuses (a kind change) is refused alike, owed or not: neither green takes it.
      continue;
    };
    let version = eager.head() + 1;
    assert_eq!(
      eager.submit(&built.increment),
      Outcome::Accepted { version }
    );

    let record = owing_took_the_record(&mut owing, (&push, version), &store);
    replayed_from_record(&mut replayed, &record, version, &store);

    if n % 3 == 2 {
      let floor = eager.head();
      eager.fold_history_before(floor);
      owing.fold_history_before(floor);
      replayed.fold_history_before(floor);
    }
    let expected = reads_of(&mut eager);
    assert_eq!(
      reads_of(&mut owing),
      expected,
      "materialized as the eager green at version {version}"
    );
    assert_eq!(
      reads_of(&mut replayed),
      expected,
      "replayed from records at version {version}"
    );
    landed = files;
    landed_tree = Some(tree);
  }
}

/// P2's record (`DeferredPush::encode`). Do: decode a record cut at every length, with any byte flipped, with a byte
/// past its end, with another record kind's magic, and as version 1, whole (A-857: it recorded its push's room). Expect:
/// every one refused (`None`), never a panic, and the whole record decoded to its push; `is_record` true for it and
/// false for a chain entry's magic.
#[test]
fn a_deferred_push_record_refuses_every_damaged_form() {
  let mut store = Store::default();
  let tree = put(&mut store, &files_of(&[("a", file(b"x"))]));
  let head = head(1);
  let owed = DeferredPush::of(&push(0, None, tree, &head));
  let record = owed.encode();
  assert_eq!(DeferredPush::decode(&record), Some(owed));
  assert!(DeferredPush::is_record(&record));
  assert!(!DeferredPush::is_record(b"GCHN\x05\0\0\0"));
  for cut in 0..record.len() {
    assert_eq!(DeferredPush::decode(&record[..cut]), None, "cut at {cut}");
  }
  for at in 0..record.len() {
    let mut flipped = record.clone();
    flipped[at] ^= 0x40;
    assert_eq!(DeferredPush::decode(&flipped), None, "flipped at {at}");
  }
  let mut longer = record.clone();
  longer.push(0);
  assert_eq!(DeferredPush::decode(&longer), None, "a byte past the end");
  // A-857: a version-1 record, whole and digested, which recorded its push's room: refused, never read.
  let mut body = record[..record.len() - 32].to_vec();
  body[4..8].copy_from_slice(&1u32.to_le_bytes());
  let digest = *blake3::hash(&body).as_bytes();
  body.extend_from_slice(&digest);
  assert_eq!(DeferredPush::decode(&body), None, "version 1 refused");
}

/// P2's replay tail. Do: land two pushes eagerly on one green; on its twin, defer the first from its record and apply
/// the second's chain entry while the first is still owed (a chain that went on after a materialization, replayed after
/// a restart), then materialize. Expect: the entry answers its version while owed, the twin owes until materialized, and
/// once materialized it reads as the eager green.
#[test]
fn a_version_recorded_after_an_owed_push_is_applied_once_it_is_materialized() {
  let mut store = Store::default();
  let mut eager = Green::new();
  let first = files_of(&[("a", file(b"one\n")), ("b/c", file(b"two\n"))]);
  let (head1, head2) = (head(1), head(2));
  let tree1 = put(&mut store, &first);
  let push1 = push(0, None, tree1, &head1);
  let built1 = build(&push1, &eager, &store, u64::MAX).unwrap();
  assert_eq!(
    eager.submit(&built1.increment),
    Outcome::Accepted { version: 1 }
  );
  let second = files_of(&[
    ("a", file(b"one, changed\n")),
    ("b/c", file(b"two\n")),
    ("d", file(b"new\n")),
  ]);
  let tree2 = put(&mut store, &second);
  let push2 = push(1, Some(tree1), tree2, &head2);
  let built2 = build(&push2, &eager, &store, u64::MAX).unwrap();
  let (outcome, applied) = eager.submit_resolved(&built2.increment);
  assert_eq!(outcome, Outcome::Accepted { version: 2 });
  let mut twin = Green::new();
  assert_eq!(
    twin.defer(DeferredPush::decode(&DeferredPush::of(&push1).encode()).unwrap()),
    Some(1)
  );
  assert_eq!(
    twin.apply_recorded(&mut built2.increment.clone(), &applied.unwrap()),
    2,
    "the later version answered while owed"
  );
  assert!(!twin.is_materialized());
  assert_eq!(twin.head(), 0, "nothing applied while owed");
  let made = build(&twin.deferred().unwrap().push(), &twin, &store, u64::MAX).unwrap();
  assert_eq!(
    twin.materialize(&made.increment),
    Ok(2),
    "the owed version, then the later one"
  );
  assert_eq!(reads_of(&mut twin), reads_of(&mut eager));
}

/// P2's tail signatures (main's order of 05:51: a lost signature is a lost audit fact). Do: on a green that owes its
/// first push, apply the second push's chain entry into the tail as a replay does, record that version's signature
/// verdict as the replay records it, then materialize. Expect: the verdict is taken while owed (its version is one the
/// green stands for) and answered for that version once made, as the eager green answers it.
#[test]
fn a_signature_recorded_on_a_version_in_the_owed_tail_is_kept() {
  let mut store = Store::default();
  let mut eager = Green::new();
  let (head1, head2) = (head(1), head(2));
  let tree1 = put(&mut store, &files_of(&[("a", file(b"one\n"))]));
  let push1 = push(0, None, tree1, &head1);
  let built1 = build(&push1, &eager, &store, u64::MAX).unwrap();
  assert_eq!(
    eager.submit(&built1.increment),
    Outcome::Accepted { version: 1 }
  );
  let tree2 = put(&mut store, &files_of(&[("a", file(b"two\n"))]));
  let built2 = build(
    &push(1, Some(tree1), tree2, &head2),
    &eager,
    &store,
    u64::MAX,
  )
  .unwrap();
  let (outcome, applied) = eager.submit_resolved(&built2.increment);
  assert_eq!(outcome, Outcome::Accepted { version: 2 });
  let verdict = crate::chain_entry::Signature {
    kind: 1,
    detail: 0,
    fingerprint: [7; 32],
  };
  assert!(eager.record_signature(2, verdict));
  let mut twin = Green::new();
  assert_eq!(twin.defer(DeferredPush::of(&push1)), Some(1));
  assert_eq!(
    twin.apply_recorded(&mut built2.increment.clone(), &applied.unwrap()),
    2
  );
  assert!(
    twin.record_signature(2, verdict),
    "the verdict of a version the owing green stands for is taken"
  );
  let made = build(&twin.deferred().unwrap().push(), &twin, &store, u64::MAX).unwrap();
  assert_eq!(twin.materialize(&made.increment), Ok(2));
  assert_eq!(
    twin.signature(2),
    eager.signature(2),
    "kept through the materialization"
  );
  assert_eq!(twin.signature(2), Some(verdict));
}

/// A store whose blobs are not at hand until fetched ([`Unavailable::NotYet`]): a text let go from RAM to the node's
/// changeset store, as an imported Mercurial repository's are (A-767 C1). It counts the waits a build reported.
struct Away<'s> {
  /// The store whose bytes it gives once fetched.
  store: &'s Store,
  /// The blobs fetched so far.
  fetched: std::cell::RefCell<std::collections::BTreeSet<ObjectKey>>,
}

impl PushObjects for Away<'_> {
  fn tree(&self, id: ObjectKey) -> Result<Vec<TreeEntry>, Unavailable> {
    self.store.tree(id)
  }

  fn blob_len(&self, id: ObjectKey) -> Result<u64, Unavailable> {
    self.store.blob_len(id)
  }

  fn blob(&self, id: ObjectKey) -> Result<Cow<'_, [u8]>, Unavailable> {
    if !self.fetched.borrow().contains(&id) {
      return Err(Unavailable::NotYet);
    }
    self.store.blob(id)
  }
}

/// A-767 C1 step 2a (main 01a20182's ruling of 2026-11-22 00:05: a push over an import reads its held file texts
/// through the changeset store, never whole in a step). Do: land a tree of 40 files, then build a push changing each of
/// them over a store that gives no blob's bytes until the build's owner fetches the blob it waits for
/// ([`Building::waiting`]), a turn at a time. Expect: the work the one-call build makes over the whole store, byte for
/// byte; one wait for each file the push changed, each naming a blob the push holds; and no turn ending with no wait and
/// no work while a blob is owed.
#[test]
fn a_build_waits_for_each_blob_not_at_hand_and_takes_its_unit_again() {
  const FILES: usize = 40;
  let mut store = Store::default();
  let mut green = Green::new();
  let named = |word: &str| -> Files {
    (0..FILES)
      .map(|at| (format!("f{at:03}"), file(format!("{word} {at}").as_bytes())))
      .collect()
  };
  let (_, outcome, tree) = land(&mut store, &mut green, None, &named("base"), &head(1));
  assert!(
    matches!(
      outcome,
      Outcome::Accepted { .. } | Outcome::Identical { .. }
    ),
    "{outcome:?}"
  );
  let pushed = put(&mut store, &named("next"));
  let second = head(2);
  let push = push(green.head(), Some(tree), pushed, &second);
  let whole = build(&push, &green, &store, u64::MAX).unwrap();
  let away = Away {
    store: &store,
    fetched: std::cell::RefCell::new(std::collections::BTreeSet::new()),
  };
  let mut building = Building::new(&push, u64::MAX, crate::pace::Pace::unbounded());
  let mut waits = 0usize;
  let built = loop {
    if let Some(built) = building.advance(&green, &away) {
      break built;
    }
    let id = building
      .waiting()
      .expect("an unbounded turn ends for a blob it waits for");
    assert!(
      store.objects.contains_key(&id) && !away.fetched.borrow().contains(&id),
      "the wait names a blob the store holds and the build has not been given"
    );
    away.fetched.borrow_mut().insert(id);
    waits += 1;
  };
  assert_eq!(built.unwrap(), whole, "the same work as the one-call build");
  assert_eq!(waits, FILES, "one wait for each file the push changed");
}

/// A store exposing plain-BLAKE3 whole-file identities through [`PushObjects::blob_named`] (A-760)
/// and serving those bytes as a [`crate::named::Objects`] plane.
struct NamedStore<'a> {
  store: &'a Store,
}

impl PushObjects for NamedStore<'_> {
  fn tree(&self, id: ObjectKey) -> Result<Vec<TreeEntry>, Unavailable> {
    self.store.tree(id)
  }

  fn blob_len(&self, id: ObjectKey) -> Result<u64, Unavailable> {
    self.store.blob_len(id)
  }

  fn blob(&self, id: ObjectKey) -> Result<Cow<'_, [u8]>, Unavailable> {
    self.store.blob(id)
  }

  fn blob_named(&self, id: ObjectKey) -> Option<crate::named::Identity> {
    let bytes = self.store.blob(id).ok()?;
    Some(crate::named::Identity {
      hash: *blake3::hash(&bytes).as_bytes(),
      len: bytes.len() as u64,
    })
  }
}

impl crate::named::Objects for NamedStore<'_> {
  fn read(
    &self,
    identity: &crate::named::Identity,
    at: u64,
    into: &mut [u8],
  ) -> Result<(), crate::named::ObjectMissing> {
    let missing = crate::named::ObjectMissing {
      identity: *identity,
    };
    let bytes = self
      .store
      .objects
      .values()
      .find_map(|obj| match obj {
        Object::Blob(b)
          if b.len() as u64 == identity.len && *blake3::hash(b).as_bytes() == identity.hash =>
        {
          Some(b.as_slice())
        }
        _ => None,
      })
      .ok_or(missing)?;
    let from = usize::try_from(at).map_err(|_| missing)?;
    let slice = bytes
      .get(from..from.saturating_add(into.len()))
      .ok_or(missing)?;
    into.copy_from_slice(slice);
    Ok(())
  }
}

/// Asserts that `path` in `green` stores no inline content bytes and holds `Content::Named` of `len`.
fn assert_named_file(green: &Green, path: &str, len: u64) {
  assert!(
    green.content_bytes(path).is_none(),
    "{path} holds no inline bytes"
  );
  assert!(
    matches!(green.content(path), Some(crate::engine::Content::Named(id)) if id.len == len),
    "{path} stored as Content::Named({len})"
  );
}

/// A-760 / A-887: do build a push through a `PushObjects` whose `blob_named` returns a named
/// identity for regular files (like Mercurial/Git file blobs in `ContentStore`) while leaving
/// symlinks inline. Expect the unified A-887 path to extract all three regular-file runs out of
/// `post_state` into named runs (leaving only `tip.len()` inline), record all three in
/// `reads.named` and `built.named`, and `submit_named` to store every regular file as
/// `Content::Named` with zero inline file bytes.
#[test]
fn a_push_over_blob_named_names_whole_files_and_keeps_green_content_bytes_zero() {
  let mut store = Store::default();
  let mut green = Green::new();
  let big_a = vec![b'A'; 16_384];
  let big_b = vec![b'B'; 8_192];
  let mut files = Files::new();
  files.insert("a.bin".to_owned(), file(&big_a));
  files.insert("a_dup.bin".to_owned(), file(&big_a));
  files.insert("b.bin".to_owned(), file(&big_b));
  files.insert("link".to_owned(), Node::Link("a.bin".to_owned()));
  let tree = put(&mut store, &files);
  let tip = head(9);
  let pushed = push(green.head(), None, tree, &tip);
  let named_store = NamedStore { store: &store };
  let mut built = build(&pushed, &green, &named_store, u64::MAX).expect("named push builds");
  assert_eq!(
    (
      built.increment.post_state.len(),
      built.reads.named,
      built.named.len(),
    ),
    (tip.len(), 3, 3),
    "only head xattr stays inline and all three regular files are named"
  );
  assert!(built.increment.encode().len() < 2_048);
  while !built
    .increment
    .read_step(&named_store, 4_096)
    .expect("read named runs")
  {}
  let (outcome, _) = green.submit_named(&mut built.increment);
  assert!(matches!(outcome, Outcome::Accepted { version: 1 }));
  assert_named_file(&green, "a.bin", big_a.len() as u64);
  assert_named_file(&green, "a_dup.bin", big_a.len() as u64);
  assert_named_file(&green, "b.bin", big_b.len() as u64);
  assert_eq!(green.symlink("link"), Some("a.bin"));
}

/// A-752 part 3c Unit B, B3 (main's ruling of 2026-11-28 05:15, W3): a deferral claims the version after the head, a
/// standing stage's own. Do: on a green at its first push's version, stand the stage of a second push's verdict and step
/// it once, then defer a third push based at the head. Expect: deferred as the version after the head; the stage given
/// up (its ticket finds none), counted once for the deferral, no bytes standing. Red with the deferral's give-up
/// removed: the stage stands on under the version the deferral claimed.
#[test]
fn a_deferral_gives_a_standing_stage_up() {
  let mut store = Store::default();
  let mut green = Green::new();
  let tree1 = put(&mut store, &files_of(&[("a", file(b"one\n"))]));
  let built1 = build(&push(0, None, tree1, &head(1)), &green, &store, u64::MAX).unwrap();
  assert_eq!(
    green.submit(&built1.increment),
    Outcome::Accepted { version: 1 }
  );
  let tree2 = put(&mut store, &files_of(&[("a", file(b"two\n"))]));
  let built2 = build(
    &push(1, Some(tree1), tree2, &head(2)),
    &green,
    &store,
    u64::MAX,
  )
  .unwrap();
  let crate::engine::Judgment::Accepted(held) = green.judge(&built2.increment) else {
    panic!("the second push's verdict accepted");
  };
  let ticket = green.begin_standing(held);
  assert!(
    green.standing_step(ticket, &mut || true).is_some(),
    "the stage stood a step"
  );
  let tree3 = put(&mut store, &files_of(&[("a", file(b"three\n"))]));
  let head3 = head(3);
  let third = push(1, Some(tree1), tree3, &head3);
  assert_eq!(green.defer(DeferredPush::of(&third)), Some(2));
  assert!(
    green.take_standing(ticket).is_none(),
    "the stage stood on past the deferral"
  );
  assert_eq!(
    green.stages_given_up(),
    crate::engine::GivenUp {
      defer: 1,
      ..crate::engine::GivenUp::default()
    }
  );
  assert_eq!(green.standing_bytes(), 0);
}
