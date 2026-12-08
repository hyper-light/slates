//! A version's tree in Mercurial's terms, as A-618's builder reads it (A-641 part 2; §4.17.1 "A push is a work" items 2
//! to 4; §4.17.3 decision 6): a flat manifest's files laid out under directories, which Mercurial does not have, each
//! named by what it holds, so the builder compares two versions' trees by identity and passes over every directory they
//! hold alike, as it passes over a git tree whose id did not change.
//!
//! **A directory's name.** BLAKE3 in key-derivation mode under a context of its own, over its entries in the order the
//! manifest lists them: each name's length and bytes, its kind, and its id's length and bytes. Thirty-two bytes, so a
//! directory's key is never a file node's twenty (A-618's `ObjectKey` keeps its length). Two directories holding the
//! same entries are the same lines of their sorted manifests in the same order, so they hash alike; the cost is one pass
//! over each manifest a work compares, the manifest's own decode's order (an index of directories kept with the
//! manifest log would make it the changed paths' alone: owed, with the index's rows of piece 3).
//!
//! **A file.** The blob of a manifest's entry is its file revision's bytes without the metadata block (`filerev`), found
//! in the push's revisions or the repository's by the path that names it; `x` is an executable, `l` a symbolic link
//! whose bytes are its target, as Mercurial's checkout writes them. The head A-618 sets is the changeset's node, its
//! twenty bytes, which the server reads back as the line's head (decision 6).

use std::borrow::Cow;
use std::collections::BTreeMap;

use slates_merge::Green;
use slates_merge::push::{
  self, Built, EntryKind, ObjectKey, Push, PushObjects, PushRefused, TreeEntry, Unavailable,
};

use super::verify::{Held, Verified, manifest_text};
use crate::manifest::{self, Flag};
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, PastAdmission, changeset, filerev};

/// Format: the BLAKE3 key-derivation context a laid-out directory's name is hashed under, so it is never another
/// identity's.
const DIRECTORY_CONTEXT: &str = "slates 2026-11-19 a Mercurial manifest's directory";

/// Format: the separator of a tracked path's components.
const SLASH: u8 = b'/';

/// Format: UTF-8 high-bit mask separating 7-bit ASCII bytes from multi-byte/non-UTF-8 bytes.
const NON_ASCII_BIT: u8 = 0x80;

/// The path of the root directory: no bytes.
const EMPTY: &[u8] = &[];

/// Format: each entry kind's byte in a directory's hashed form.
const KIND_BYTES: [(EntryKind, u8); 5] = [
  (EntryKind::File, 0),
  (EntryKind::Executable, 1),
  (EntryKind::Symlink, 2),
  // Format: then the two kinds a directory holds that are not files.
  (EntryKind::Directory, 3),
  (EntryKind::Submodule, 4),
];

/// Why a version's tree could not be laid out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutRefusal {
  /// A changeset neither the push brought nor the repository holds.
  MissingChangeset {
    /// The changeset.
    node: Node,
  },
  /// A changeset text 7.2's reader refuses.
  Changeset {
    /// The changeset.
    node: Node,
    /// What the reader found.
    fault: changeset::Refusal,
  },
  /// A manifest neither the push brought nor the repository holds.
  MissingManifest {
    /// The manifest.
    node: Node,
  },
  /// A manifest text 7.2's reader refuses.
  Manifest {
    /// The manifest.
    node: Node,
    /// What the reader found.
    fault: manifest::Refusal,
  },
  /// A directory's name A-618's key cannot hold: never met, every name being thirty-two bytes.
  Unnamed,
  /// A changeset or manifest the repository holds whose text is not at hand (goal 93, C1 (1): those logs' texts let go
  /// once landed): its owner reads it from the node's changeset store, brings it back and lays the tree out again.
  NotAtHand {
    /// Its log: the changelog or the manifest log.
    log: crate::index::Log<'static>,
    /// Its node.
    node: Node,
  },
  /// More than the request's admission had left.
  PastAdmission(PastAdmission),
}

impl From<PastAdmission> for LayoutRefusal {
  fn from(past: PastAdmission) -> Self {
    Self::PastAdmission(past)
  }
}

/// Why a push's work could not be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkRefused {
  /// A tree could not be laid out.
  Layout(LayoutRefusal),
  /// A-618's builder refused the work.
  Push(PushRefused),
}

/// Versions' trees laid out from their manifests, the push's revisions over the repository's, as A-618's builder reads
/// them.
pub struct Trees<'v, H: ?Sized> {
  /// What the push brought.
  verified: &'v Verified,
  /// What the repository holds.
  held: &'v H,
  /// Every directory laid out, by its name.
  dirs: BTreeMap<ObjectKey, Vec<TreeEntry>>,
  /// Each file node a laid-out manifest names, with the path naming it: where its revision is found.
  paths: BTreeMap<Node, Vec<u8>>,
  /// A line's owed push's trees, named by their changesets ([`changeset_tree`]), each with its root directory's name:
  /// what [`Layout::lay_out_owed`] resolved. Empty for a push's own works, which name their roots.
  roots: BTreeMap<ObjectKey, ObjectKey>,
  /// Count of manifest entries decoded/emitted while laying out trees (non-vacuity counter for
  /// [`begin_work`]'s `O(Delta)` manifest diff fast path).
  entries_touched: u64,
}

/// One directory being laid out: its path and its entries so far.
struct Open {
  /// The path, empty for the root.
  path: Vec<u8>,
  /// The entries, in the manifest's order.
  entries: Vec<TreeEntry>,
}

/// One open ancestor directory during the sorted two-pointer manifest diff (`W12-A1a`).
struct DiffDir {
  /// The directory path without trailing slash, empty for the root.
  path: Vec<u8>,
  /// Whether at least one entry inside this directory existed in `base`.
  seen_in_base: bool,
  /// Whether at least one entry inside this directory exists in `head`.
  seen_in_head: bool,
  /// Synthetic `base` tree entries for changed/deleted files and dirty child directories.
  base_entries: Vec<TreeEntry>,
  /// Synthetic `head` tree entries for changed/added files and dirty child directories.
  head_entries: Vec<TreeEntry>,
}

impl DiffDir {
  /// Empty root directory frame.
  fn root() -> Self {
    Self {
      path: Vec::new(),
      seen_in_base: false,
      seen_in_head: false,
      base_entries: Vec::new(),
      head_entries: Vec::new(),
    }
  }
}

/// Which side of the sorted two-pointer manifest diff a differing line came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffSide {
  /// Present only in `base` (deleted in `head`).
  BaseOnly,
  /// Present only in `head` (added in `head`).
  HeadOnly,
}

/// Two-pointer byte-slice scan cursor for [`Trees::try_diff_manifests`].
struct DiffCursor<'a> {
  /// Full `base` flat manifest text (for `O(log N)` sorted file-vs-directory collision checks).
  base_text: &'a [u8],
  /// Full `head` flat manifest text (for `O(log N)` sorted file-vs-directory collision checks).
  head_text: &'a [u8],
  /// Remaining unconsumed suffix of the `base` flat manifest.
  base_rest: &'a [u8],
  /// Remaining unconsumed suffix of the `head` flat manifest.
  head_rest: &'a [u8],
  /// Last validated path seen in `base` (for strict ascending order checks).
  prev_base_path: Option<&'a [u8]>,
  /// Last validated path seen in `head` (for strict ascending order checks).
  prev_head_path: Option<&'a [u8]>,
  /// Parent directory of the last skipped identical line (exact ancestor witness in sorted order).
  last_identical_dir: Option<&'a [u8]>,
}

impl<'v, H: Held + ?Sized> Trees<'v, H> {
  /// Nothing laid out yet, over the push's revisions and the repository's.
  pub fn new(verified: &'v Verified, held: &'v H) -> Self {
    Trees {
      verified,
      held,
      dirs: BTreeMap::new(),
      paths: BTreeMap::new(),
      roots: BTreeMap::new(),
      entries_touched: 0,
    }
  }

  /// Lays out the changeset `changeset`'s tree (module docs): its root directory's name.
  pub fn lay_out_changeset(
    &mut self,
    changeset: &Node,
    admission: &mut Admission,
  ) -> Result<ObjectKey, LayoutRefusal> {
    let text = match self.verified.changeset(changeset) {
      Some(arrived) => Cow::Borrowed(arrived.text.as_slice()),
      None => match self.held.changeset_text(changeset) {
        Some(text) => text,
        None if self.held.holds_changeset(changeset) => {
          return Err(LayoutRefusal::NotAtHand {
            log: crate::index::Log::Changelog,
            node: *changeset,
          });
        }
        None => return Err(LayoutRefusal::MissingChangeset { node: *changeset }),
      },
    };
    let manifest = changeset::decode(&text)
      .and_then(|read| read.manifest_node())
      .map_err(|fault| LayoutRefusal::Changeset {
        node: *changeset,
        fault,
      })?;
    self.lay_out(&manifest, admission)
  }

  /// Lays out the manifest `node`'s files as directories: the root directory's name.
  pub fn lay_out(
    &mut self,
    node: &Node,
    admission: &mut Admission,
  ) -> Result<ObjectKey, LayoutRefusal> {
    let verified = self.verified;
    let held = self.held;
    let text = match manifest_text(verified, held, node) {
      Some(text) => text,
      None if held.holds_manifest(node) => {
        return Err(LayoutRefusal::NotAtHand {
          log: crate::index::Log::Manifest,
          node: *node,
        });
      }
      None => return Err(LayoutRefusal::MissingManifest { node: *node }),
    };
    let entries =
      manifest::decode(&text).map_err(|fault| LayoutRefusal::Manifest { node: *node, fault })?;
    let mut stack = vec![Open {
      path: Vec::new(),
      entries: Vec::new(),
    }];
    for entry in entries {
      let (dir, name) = match entry.path.iter().rposition(|byte| *byte == SLASH) {
        Some(at) => (
          entry.path.get(..at).unwrap_or_default(),
          entry.path.get(at.saturating_add(1)..).unwrap_or_default(),
        ),
        None => (EMPTY, entry.path),
      };
      while stack.last().is_some_and(|open| !holds(&open.path, dir)) {
        self.close(&mut stack, admission)?;
      }
      open_down_to(&mut stack, dir, admission)?;
      admission.charge_items::<TreeEntry>(1)?;
      admission.charge(to_u64(name.len()).saturating_add(to_u64(entry.path.len())))?;
      if let (Some(open), Some(id)) = (stack.last_mut(), ObjectKey::new(&entry.node)) {
        open.entries.push(TreeEntry {
          name: name.to_vec(),
          kind: kind_of(entry.flag),
          id,
        });
      }
      self.entries_touched = self.entries_touched.saturating_add(1);
      self
        .paths
        .entry(entry.node)
        .or_insert_with(|| entry.path.to_vec());
    }
    while stack.len() > 1 {
      self.close(&mut stack, admission)?;
    }
    let root = stack.pop().map(|open| open.entries).unwrap_or_default();
    self.keep(root, admission)
  }

  /// Closes the innermost open directory: kept under its name, and entered in its parent.
  fn close(
    &mut self,
    stack: &mut Vec<Open>,
    admission: &mut Admission,
  ) -> Result<(), LayoutRefusal> {
    let Some(open) = stack.pop() else {
      return Ok(());
    };
    let name = open
      .path
      .rsplit(|byte| *byte == SLASH)
      .next()
      .unwrap_or_default()
      .to_vec();
    let id = self.keep(open.entries, admission)?;
    if let Some(parent) = stack.last_mut() {
      parent.entries.push(TreeEntry {
        name,
        kind: EntryKind::Directory,
        id,
      });
    }
    Ok(())
  }

  /// Keeps a directory's entries under their name, charged first.
  fn keep(
    &mut self,
    entries: Vec<TreeEntry>,
    admission: &mut Admission,
  ) -> Result<ObjectKey, LayoutRefusal> {
    admission.charge_items::<(ObjectKey, Vec<TreeEntry>)>(1)?;
    let id = directory_id(&entries).ok_or(LayoutRefusal::Unnamed)?;
    self.dirs.entry(id).or_insert(entries);
    Ok(id)
  }

  /// Resolves `changeset`'s manifest node and resident manifest bytes, returning the exact
  /// [`LayoutRefusal`] (`NotAtHand`, `MissingChangeset`, `MissingManifest`, `Changeset`) on miss.
  fn resolve_changeset_manifest(
    &self,
    changeset: &Node,
  ) -> Result<(Node, Cow<'v, [u8]>), LayoutRefusal> {
    let text = match self.verified.changeset(changeset) {
      Some(arrived) => Cow::Borrowed(arrived.text.as_slice()),
      None => match self.held.changeset_text(changeset) {
        Some(text) => text,
        None if self.held.holds_changeset(changeset) => {
          return Err(LayoutRefusal::NotAtHand {
            log: crate::index::Log::Changelog,
            node: *changeset,
          });
        }
        None => return Err(LayoutRefusal::MissingChangeset { node: *changeset }),
      },
    };
    let manifest_node = changeset::decode(&text)
      .and_then(|read| read.manifest_node())
      .map_err(|fault| LayoutRefusal::Changeset {
        node: *changeset,
        fault,
      })?;
    let manifest_bytes = match manifest_text(self.verified, self.held, &manifest_node) {
      Some(bytes) => bytes,
      None if self.held.holds_manifest(&manifest_node) => {
        return Err(LayoutRefusal::NotAtHand {
          log: crate::index::Log::Manifest,
          node: manifest_node,
        });
      }
      None => {
        return Err(LayoutRefusal::MissingManifest {
          node: manifest_node,
        });
      }
    };
    Ok((manifest_node, manifest_bytes))
  }

  /// Lays out synthetic `O(Delta)` trees for `base` and `head` via a directory-aware sorted
  /// two-pointer byte-slice diff (`W12-A1a`), falling back cleanly to full layout without
  /// double-charging `admission` if any touched or boundary line is malformed or out of order.
  ///
  /// Interior bytes of byte-identical unchanged spans rely on intake-time validation
  /// (`manifest::decode`, `manifest::Checking`, `manifest::validate_delta`); every differing line
  /// and both boundary lines (`first_line`, `last_line`) of each skipped identical span are parsed
  /// and strictly order-checked before committing.
  fn lay_out_diff(
    &mut self,
    base: &Node,
    head: &Node,
    admission: &mut Admission,
  ) -> Result<(Option<ObjectKey>, ObjectKey), LayoutRefusal> {
    let (base_manifest, base_bytes) = self.resolve_changeset_manifest(base)?;
    let (head_manifest, head_bytes) = self.resolve_changeset_manifest(head)?;
    if manifest_terminated(&base_bytes) && manifest_terminated(&head_bytes) {
      let mut diff_admission = *admission;
      if (base_manifest == head_manifest || base_bytes.as_ref() == head_bytes.as_ref())
        && (base_bytes.is_empty()
          || parse_identical_block_bounds(&base_bytes, (None, None)).is_some())
      {
        let empty = self.keep(Vec::new(), &mut diff_admission)?;
        *admission = diff_admission;
        return Ok((Some(empty), empty));
      }
      match self.try_diff_manifests(&base_bytes, &head_bytes, &mut diff_admission) {
        Ok(Some((base_root, head_root))) => {
          *admission = diff_admission;
          return Ok((Some(base_root), head_root));
        }
        Ok(None) | Err(LayoutRefusal::PastAdmission(_)) => {}
        Err(other) => return Err(other),
      }
    }
    self.dirs.clear();
    self.paths.clear();
    self.entries_touched = 0;
    let base_root = self.lay_out(&base_manifest, admission)?;
    let head_root = self.lay_out(&head_manifest, admission)?;
    Ok((Some(base_root), head_root))
  }

  /// Linear two-pointer byte-slice scan over sorted `base_text` and `head_text`, skipping
  /// identical spans in 64-byte strides and emitting synthetic ancestor directories using exact
  /// `(seen_in_base, seen_in_head)` tracking. Returns `Ok(None)` if any encountered or boundary
  /// line is malformed, out of order, non-UTF8 inside a skipped span, or collides file-vs-dir so
  /// the caller falls back cleanly to full `manifest::decode`.
  fn try_diff_manifests(
    &mut self,
    base_text: &[u8],
    head_text: &[u8],
    admission: &mut Admission,
  ) -> Result<Option<(ObjectKey, ObjectKey)>, LayoutRefusal> {
    let mut stack = vec![DiffDir::root()];
    let mut cursor = DiffCursor {
      base_text,
      head_text,
      base_rest: base_text,
      head_rest: head_text,
      prev_base_path: None,
      prev_head_path: None,
      last_identical_dir: None,
    };

    while !cursor.base_rest.is_empty() || !cursor.head_rest.is_empty() {
      let (prefix_end, has_non_ascii) = identical_lines_prefix(cursor.base_rest, cursor.head_rest);
      if prefix_end > 0 {
        let identical = cursor.base_rest.get(..prefix_end).unwrap_or_default();
        if !self.skip_identical_block(
          &mut stack,
          (identical, has_non_ascii),
          &mut cursor,
          admission,
        )? {
          return Ok(None);
        }
        cursor.base_rest = cursor.base_rest.get(prefix_end..).unwrap_or_default();
        cursor.head_rest = cursor.head_rest.get(prefix_end..).unwrap_or_default();
        continue;
      }
      if !self.step_diff_lines(&mut stack, &mut cursor, admission)? {
        return Ok(None);
      }
    }

    while stack.len() > 1 {
      self.close_diff(&mut stack, admission)?;
    }
    let root = stack.pop().unwrap_or_else(DiffDir::root);
    let base_root = self.keep(root.base_entries, admission)?;
    let head_root = self.keep(root.head_entries, admission)?;
    Ok(Some((base_root, head_root)))
  }

  /// Parses and strictly order-checks both boundary lines (`first_line`, `last_line`) of a
  /// contiguous newline-terminated block of byte-identical manifest lines, updating open dirty
  /// directories on `stack` and advancing `cursor`'s path order witnesses. Returns `Ok(false)` on
  /// invalid UTF-8, malformed, or out-of-order lines so the caller falls back to full validation.
  fn skip_identical_block<'a>(
    &mut self,
    stack: &mut Vec<DiffDir>,
    (identical, has_non_ascii): (&'a [u8], bool),
    cursor: &mut DiffCursor<'a>,
    admission: &mut Admission,
  ) -> Result<bool, LayoutRefusal> {
    if has_non_ascii && core::str::from_utf8(identical).is_err() {
      return Ok(false);
    }
    let Some((first_path, last_path)) =
      parse_identical_block_bounds(identical, (cursor.prev_base_path, cursor.prev_head_path))
    else {
      return Ok(false);
    };
    let first_dir = split_dir_name(first_path).0;
    let last_dir = split_dir_name(last_path).0;
    if stack.len() > 1 {
      self.close_diff_not_holding(stack, first_dir, admission)?;
      mark_top_seen_both(stack);
    }
    self.close_diff_not_holding(stack, last_dir, admission)?;
    mark_top_seen_both(stack);
    cursor.prev_base_path = Some(last_path);
    cursor.prev_head_path = Some(last_path);
    cursor.last_identical_dir = Some(last_dir);
    Ok(true)
  }

  /// Processes the next differing line(s) from `cursor`, returning `Ok(false)` on malformed or
  /// out-of-order input so the caller falls back to full validation.
  fn step_diff_lines<'a>(
    &mut self,
    stack: &mut Vec<DiffDir>,
    cursor: &mut DiffCursor<'a>,
    admission: &mut Admission,
  ) -> Result<bool, LayoutRefusal> {
    let base_next = take_manifest_line(cursor.base_rest);
    let head_next = take_manifest_line(cursor.head_rest);
    match (base_next, head_next) {
      (Some((base_line, base_after)), Some((head_line, head_after))) => {
        let (Some(base_path), Some(head_path)) = (path_of_line(base_line), path_of_line(head_line))
        else {
          return Ok(false);
        };
        match base_path.cmp(head_path) {
          core::cmp::Ordering::Less => {
            cursor.base_rest = base_after;
            self.emit_single_diff(stack, base_line, DiffSide::BaseOnly, cursor, admission)
          }
          core::cmp::Ordering::Greater => {
            cursor.head_rest = head_after;
            self.emit_single_diff(stack, head_line, DiffSide::HeadOnly, cursor, admission)
          }
          core::cmp::Ordering::Equal => {
            cursor.base_rest = base_after;
            cursor.head_rest = head_after;
            self.emit_modified_diff(stack, (base_line, head_line), cursor, admission)
          }
        }
      }
      (Some((base_line, base_after)), None) => {
        cursor.base_rest = base_after;
        self.emit_single_diff(stack, base_line, DiffSide::BaseOnly, cursor, admission)
      }
      (None, Some((head_line, head_after))) => {
        cursor.head_rest = head_after;
        self.emit_single_diff(stack, head_line, DiffSide::HeadOnly, cursor, admission)
      }
      (None, None) => Ok(cursor.base_rest.is_empty() && cursor.head_rest.is_empty()),
    }
  }

  /// Emits one added (`HeadOnly`) or deleted (`BaseOnly`) manifest line into `stack`, verifying
  /// strict ascending path order against `cursor`.
  fn emit_single_diff<'a>(
    &mut self,
    stack: &mut Vec<DiffDir>,
    line: &'a [u8],
    side: DiffSide,
    cursor: &mut DiffCursor<'a>,
    admission: &mut Admission,
  ) -> Result<bool, LayoutRefusal> {
    let Some(entry) = manifest::parse(line) else {
      return Ok(false);
    };
    let prev = match side {
      DiffSide::BaseOnly => &mut cursor.prev_base_path,
      DiffSide::HeadOnly => &mut cursor.prev_head_path,
    };
    if prev.is_some_and(|before| before >= entry.path) {
      return Ok(false);
    }
    *prev = Some(entry.path);
    let side_text = match side {
      DiffSide::BaseOnly => cursor.base_text,
      DiffSide::HeadOnly => cursor.head_text,
    };
    if has_dir_collision((side_text, None), entry.path) {
      return Ok(false);
    }
    let (dir, name) = split_dir_name(entry.path);
    self.close_diff_not_holding(stack, dir, admission)?;
    if !open_diff_down_to(
      stack,
      dir,
      cursor.last_identical_dir,
      (side_text, None),
      admission,
    )? {
      return Ok(false);
    }
    admission.charge_items::<TreeEntry>(1)?;
    admission.charge(to_u64(name.len()).saturating_add(to_u64(entry.path.len())))?;
    let Some(id) = ObjectKey::new(&entry.node) else {
      return Err(LayoutRefusal::Unnamed);
    };
    let tree_entry = TreeEntry {
      name: name.to_vec(),
      kind: kind_of(entry.flag),
      id,
    };
    if let Some(open) = stack.last_mut() {
      match side {
        DiffSide::BaseOnly => {
          open.seen_in_base = true;
          open.base_entries.push(tree_entry);
        }
        DiffSide::HeadOnly => {
          open.seen_in_head = true;
          open.head_entries.push(tree_entry);
          self.paths.insert(entry.node, entry.path.to_vec());
        }
      }
    }
    self.entries_touched = self.entries_touched.saturating_add(1);
    Ok(true)
  }

  /// Emits one path present in both `base` and `head` with differing node or flag, verifying
  /// strict ascending path order on both sides against `cursor`.
  fn emit_modified_diff<'a>(
    &mut self,
    stack: &mut Vec<DiffDir>,
    (base_line, head_line): (&'a [u8], &'a [u8]),
    cursor: &mut DiffCursor<'a>,
    admission: &mut Admission,
  ) -> Result<bool, LayoutRefusal> {
    let (Some(base_entry), Some(head_entry)) =
      (manifest::parse(base_line), manifest::parse(head_line))
    else {
      return Ok(false);
    };
    if cursor
      .prev_base_path
      .is_some_and(|before| before >= base_entry.path)
      || cursor
        .prev_head_path
        .is_some_and(|before| before >= head_entry.path)
    {
      return Ok(false);
    }
    cursor.prev_base_path = Some(base_entry.path);
    cursor.prev_head_path = Some(head_entry.path);
    let both = (cursor.base_text, Some(cursor.head_text));
    if has_dir_collision(both, head_entry.path) {
      return Ok(false);
    }
    let (dir, name) = split_dir_name(head_entry.path);
    self.close_diff_not_holding(stack, dir, admission)?;
    if !open_diff_down_to(stack, dir, cursor.last_identical_dir, both, admission)? {
      return Ok(false);
    }
    admission.charge_items::<TreeEntry>(2)?;
    admission.charge(
      to_u64(name.len())
        .saturating_mul(2)
        .saturating_add(to_u64(head_entry.path.len())),
    )?;
    let (Some(base_id), Some(head_id)) = (
      ObjectKey::new(&base_entry.node),
      ObjectKey::new(&head_entry.node),
    ) else {
      return Err(LayoutRefusal::Unnamed);
    };
    if let Some(open) = stack.last_mut() {
      open.seen_in_base = true;
      open.seen_in_head = true;
      open.base_entries.push(TreeEntry {
        name: name.to_vec(),
        kind: kind_of(base_entry.flag),
        id: base_id,
      });
      open.head_entries.push(TreeEntry {
        name: name.to_vec(),
        kind: kind_of(head_entry.flag),
        id: head_id,
      });
      self.paths.insert(head_entry.node, head_entry.path.to_vec());
    }
    self.entries_touched = self.entries_touched.saturating_add(2);
    Ok(true)
  }

  /// Closes every open non-root directory on `stack` that does not hold `dir`.
  fn close_diff_not_holding(
    &mut self,
    stack: &mut Vec<DiffDir>,
    dir: &[u8],
    admission: &mut Admission,
  ) -> Result<(), LayoutRefusal> {
    while stack.len() > 1 && stack.last().is_some_and(|open| !holds(&open.path, dir)) {
      self.close_diff(stack, admission)?;
    }
    Ok(())
  }

  /// Closes the innermost open [`DiffDir`], emitting synthetic `Directory` entries into its parent
  /// according to `(seen_in_base, seen_in_head)` so `slates_merge::push::Walker` emits exact
  /// `Mkdir`/`Rmdir`/descent operations.
  fn close_diff(
    &mut self,
    stack: &mut Vec<DiffDir>,
    admission: &mut Admission,
  ) -> Result<(), LayoutRefusal> {
    let Some(open) = stack.pop() else {
      return Ok(());
    };
    let name = open
      .path
      .rsplit(|byte| *byte == SLASH)
      .next()
      .unwrap_or_default()
      .to_vec();
    let base_id = if open.seen_in_base {
      Some(self.keep(open.base_entries, admission)?)
    } else {
      None
    };
    let head_id = if open.seen_in_head {
      Some(self.keep(open.head_entries, admission)?)
    } else {
      None
    };
    if let Some(parent) = stack.last_mut() {
      parent.seen_in_base |= open.seen_in_base;
      parent.seen_in_head |= open.seen_in_head;
      if let Some(id) = base_id {
        parent.base_entries.push(TreeEntry {
          name: name.clone(),
          kind: EntryKind::Directory,
          id,
        });
      }
      if let Some(id) = head_id {
        parent.head_entries.push(TreeEntry {
          name,
          kind: EntryKind::Directory,
          id,
        });
      }
    }
    Ok(())
  }

  /// The text of the file revision `node`: the push's or the repository's, by the path a laid-out manifest named it at.
  /// A revision the repository holds whose text is not at hand (let go to the node's changeset store, A-767 C1) is
  /// [`Unavailable::NotYet`]: the build waits for it while its owner reads it from the store.
  fn file_text(&self, node: &Node) -> Result<Cow<'v, [u8]>, Unavailable> {
    let path = self.paths.get(node).ok_or(Unavailable::Missing)?;
    match self.verified.file(path, node) {
      Some(arrived) => Ok(Cow::Borrowed(arrived.text.as_slice())),
      None => self.held.file_text(path, node).ok_or_else(|| {
        if self.held.file_names(path, node).is_some() {
          Unavailable::NotYet
        } else {
          Unavailable::Missing
        }
      }),
    }
  }

  /// The length of the file revision `id`'s bytes: the push's from its text, the repository's from its row, never its
  /// text read (a walk's unit asks it, and cannot wait).
  fn bytes_len(&self, id: ObjectKey) -> Result<u64, Unavailable> {
    let node = Node::try_from(id.as_bytes()).map_err(|_| Unavailable::NotABlob)?;
    let path = self.paths.get(&node).ok_or(Unavailable::Missing)?;
    match self.verified.file(path, &node) {
      Some(arrived) => {
        let split = filerev::split(&arrived.text).map_err(|_| Unavailable::Malformed)?;
        Ok(to_u64(split.bytes.len()))
      }
      None => self
        .held
        .file_bytes_len(path, &node)
        .ok_or(Unavailable::Missing),
    }
  }

  /// The bytes of the file revision `id`: its text without its metadata block.
  fn bytes(&self, id: ObjectKey) -> Result<Cow<'v, [u8]>, Unavailable> {
    let node = Node::try_from(id.as_bytes()).map_err(|_| Unavailable::NotABlob)?;
    match self.file_text(&node)? {
      Cow::Borrowed(text) => {
        let split = filerev::split(text).map_err(|_| Unavailable::Malformed)?;
        Ok(Cow::Borrowed(split.bytes))
      }
      Cow::Owned(text) => {
        let split = filerev::split(&text).map_err(|_| Unavailable::Malformed)?;
        Ok(Cow::Owned(split.bytes.to_vec()))
      }
    }
  }
}

impl<H: Held + ?Sized> PushObjects for Trees<'_, H> {
  /// The directory `id` names; a changeset's tree an owed push names ([`changeset_tree`]) is its root directory.
  fn tree(&self, id: ObjectKey) -> Result<Vec<TreeEntry>, Unavailable> {
    let dir = self.roots.get(&id).copied().unwrap_or(id);
    self.dirs.get(&dir).cloned().ok_or(Unavailable::Missing)
  }

  fn blob_len(&self, id: ObjectKey) -> Result<u64, Unavailable> {
    self.bytes_len(id)
  }

  fn blob(&self, id: ObjectKey) -> Result<Cow<'_, [u8]>, Unavailable> {
    self.bytes(id)
  }

  /// The file revision `id`'s bytes named by their identity (A-887): the repository's content store holds a revision's
  /// bytes as an object of their own, its metadata block apart (`verify::FileNames`, A-767 C1), so a file written whole
  /// from them is named for that object, with or without a copy's metadata. A revision the push brought is named from
  /// its text; one the repository holds, by its names, unread.
  fn blob_named(&self, id: ObjectKey) -> Option<slates_merge::named::Identity> {
    if !self.held.stores_bytes() {
      return None;
    }
    let node = Node::try_from(id.as_bytes()).ok()?;
    let path = self.paths.get(&node)?;
    let names = match self.verified.file(path, &node) {
      Some(arrived) => crate::push::verify::FileNames::of(&arrived.text)?,
      None => self.held.file_names(path, &node)?,
    };
    let len = self.bytes_len(id).ok()?;
    Some(slates_merge::named::Identity {
      hash: names.bytes.0,
      len,
    })
  }
}

/// Whether the directory `open` holds the directory `dir`: it is `dir`, or the root, or one of `dir`'s ancestors.
fn holds(open: &[u8], dir: &[u8]) -> bool {
  open.is_empty() || open == dir || (dir.starts_with(open) && dir.get(open.len()) == Some(&SLASH))
}

/// Opens the directories between the innermost open one and `dir`, outermost first.
fn open_down_to(
  stack: &mut Vec<Open>,
  dir: &[u8],
  admission: &mut Admission,
) -> Result<(), PastAdmission> {
  let top = stack
    .last()
    .map(|open| open.path.clone())
    .unwrap_or_default();
  if top.as_slice() == dir {
    return Ok(());
  }
  let rest = if top.is_empty() {
    dir
  } else {
    dir.get(top.len().saturating_add(1)..).unwrap_or_default()
  };
  let mut path = top;
  for component in rest.split(|byte| *byte == SLASH) {
    if !path.is_empty() {
      path.push(SLASH);
    }
    path.extend_from_slice(component);
    admission.charge_items::<Open>(1)?;
    admission.charge(to_u64(path.len()))?;
    stack.push(Open {
      path: path.clone(),
      entries: Vec::new(),
    });
  }
  Ok(())
}

/// Opens the directories between the innermost open [`DiffDir`] and `dir`, seeding each newly
/// opened directory's `(seen_in_base, seen_in_head)` from `last_identical_dir` (exact witness in
/// sorted path order because all entries inside a directory form a single contiguous interval).
/// Returns `Ok(false)` if any newly opened directory path collides with a file entry in
/// `check_texts` (triggering clean fallback to full layout for exact `DuplicateName` parity).
fn open_diff_down_to(
  stack: &mut Vec<DiffDir>,
  dir: &[u8],
  last_identical_dir: Option<&[u8]>,
  check_texts: (&[u8], Option<&[u8]>),
  admission: &mut Admission,
) -> Result<bool, PastAdmission> {
  let top = stack
    .last()
    .map(|open| open.path.clone())
    .unwrap_or_default();
  if top.as_slice() == dir {
    return Ok(true);
  }
  let rest = if top.is_empty() {
    dir
  } else {
    dir.get(top.len().saturating_add(1)..).unwrap_or_default()
  };
  let mut path = top;
  for component in rest.split(|byte| *byte == SLASH) {
    if !path.is_empty() {
      path.push(SLASH);
    }
    path.extend_from_slice(component);
    if has_file_collision(check_texts, &path) {
      return Ok(false);
    }
    let witnessed = last_identical_dir.is_some_and(|prev| holds(&path, prev));
    admission.charge_items::<DiffDir>(1)?;
    admission.charge(to_u64(path.len()))?;
    stack.push(DiffDir {
      path: path.clone(),
      seen_in_base: witnessed,
      seen_in_head: witnessed,
      base_entries: Vec::new(),
      head_entries: Vec::new(),
    });
  }
  Ok(true)
}

/// Binary-searches newline-terminated sorted flat manifest `text` in `O(log N)` for the first
/// line whose path satisfies `cmp(path) != Ordering::Less`. Returns `Err(())` if any probed line
/// is malformed so the caller falls back to full validation.
fn lower_bound_manifest_path<'a>(
  text: &'a [u8],
  cmp: impl Fn(&[u8]) -> core::cmp::Ordering,
) -> Result<Option<&'a [u8]>, ()> {
  let mut lo = 0_usize;
  let mut hi = text.len();
  while lo < hi {
    let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
    let line_start = text
      .get(lo..mid)
      .and_then(|before| before.iter().rposition(|byte| *byte == b'\n'))
      .map_or(lo, |rel| lo.saturating_add(rel).saturating_add(1));
    let line_end_rel = text
      .get(line_start..hi)
      .and_then(|rest| rest.iter().position(|byte| *byte == b'\n'))
      .ok_or(())?;
    let line_end = line_start.saturating_add(line_end_rel);
    let line = text.get(line_start..line_end).ok_or(())?;
    let path = path_of_line(line).ok_or(())?;
    if cmp(path).is_lt() {
      lo = line_end.saturating_add(1);
    } else {
      hi = line_start;
    }
  }
  if lo >= text.len() {
    return Ok(None);
  }
  let (line, _) = take_manifest_line(text.get(lo..).unwrap_or_default()).ok_or(())?;
  path_of_line(line).map(Some).ok_or(())
}

/// Compares `path` against `dir + "/"` without allocating.
fn cmp_path_with_dir_slash(path: &[u8], dir: &[u8]) -> core::cmp::Ordering {
  match path.get(..dir.len()) {
    Some(prefix) if prefix == dir => match path.get(dir.len()) {
      Some(&byte) => byte.cmp(&SLASH),
      None => core::cmp::Ordering::Less,
    },
    _ => path.cmp(dir),
  }
}

/// Whether sorted flat manifest `text` contains an exact file entry at `path` (or a malformed
/// probed line requiring full-layout fallback).
fn manifest_has_file(text: &[u8], path: &[u8]) -> bool {
  match lower_bound_manifest_path(text, |candidate| candidate.cmp(path)) {
    Ok(Some(found)) => found == path,
    Ok(None) => false,
    Err(()) => true,
  }
}

/// Whether sorted flat manifest `text` contains any entry with directory prefix `dir/` (or a
/// malformed probed line requiring full-layout fallback).
fn manifest_has_dir_prefix(text: &[u8], dir: &[u8]) -> bool {
  match lower_bound_manifest_path(text, |candidate| cmp_path_with_dir_slash(candidate, dir)) {
    Ok(Some(found)) => found.starts_with(dir) && found.get(dir.len()) == Some(&SLASH),
    Ok(None) => false,
    Err(()) => true,
  }
}

/// Whether either manifest in `texts` contains an exact file entry colliding with directory `dir`.
fn has_file_collision((first, second): (&[u8], Option<&[u8]>), dir: &[u8]) -> bool {
  manifest_has_file(first, dir) || second.is_some_and(|text| manifest_has_file(text, dir))
}

/// Whether either manifest in `texts` contains a `path/` directory colliding with file `path`.
fn has_dir_collision((first, second): (&[u8], Option<&[u8]>), path: &[u8]) -> bool {
  manifest_has_dir_prefix(first, path)
    || second.is_some_and(|text| manifest_has_dir_prefix(text, path))
}

/// Splits a manifest file path into `(parent_dir, basename)`.
fn split_dir_name(path: &[u8]) -> (&[u8], &[u8]) {
  match path.iter().rposition(|byte| *byte == SLASH) {
    Some(at) => (
      path.get(..at).unwrap_or_default(),
      path.get(at.saturating_add(1)..).unwrap_or_default(),
    ),
    None => (EMPTY, path),
  }
}

/// Whether `text` is empty or terminates with `\n` (valid flat manifest termination).
fn manifest_terminated(text: &[u8]) -> bool {
  text.is_empty() || text.ends_with(b"\n")
}

/// Bitwise-OR fold of all bytes in `bytes` so callers detect non-ASCII bytes in one register pass.
fn or_bytes(bytes: &[u8]) -> u8 {
  bytes.iter().fold(0_u8, |acc, &byte| acc | byte)
}

/// Length of the longest common byte prefix of `left` and `right` plus whether any matched byte
/// had its high bit set (non-ASCII), scanning in 64-byte strides.
fn common_prefix_len(left: &[u8], right: &[u8]) -> (usize, bool) {
  /// Shape: 64-byte SIMD/chunk comparison stride so unchanged manifest spans scan at memory speed.
  const STRIDE: usize = 64;
  let mut matched = 0_usize;
  let mut seen_bits = 0_u8;
  let (left_chunks, _) = left.as_chunks::<STRIDE>();
  let (right_chunks, _) = right.as_chunks::<STRIDE>();
  for (left_chunk, right_chunk) in left_chunks.iter().zip(right_chunks.iter()) {
    if left_chunk != right_chunk {
      let diff = left_chunk
        .iter()
        .zip(right_chunk.iter())
        .position(|(left_byte, right_byte)| left_byte != right_byte)
        .unwrap_or(0);
      seen_bits |= or_bytes(left_chunk.get(..diff).unwrap_or_default());
      return (matched.saturating_add(diff), seen_bits & NON_ASCII_BIT != 0);
    }
    seen_bits |= or_bytes(left_chunk);
    matched = matched.saturating_add(STRIDE);
  }
  let tail_left = left.get(matched..).unwrap_or_default();
  let tail_right = right.get(matched..).unwrap_or_default();
  let tail_diff = tail_left
    .iter()
    .zip(tail_right.iter())
    .position(|(left_byte, right_byte)| left_byte != right_byte)
    .unwrap_or_else(|| tail_left.len().min(tail_right.len()));
  seen_bits |= or_bytes(tail_left.get(..tail_diff).unwrap_or_default());
  (
    matched.saturating_add(tail_diff),
    seen_bits & NON_ASCII_BIT != 0,
  )
}

/// Byte length of the leading complete newline-terminated identical lines shared by `left` and
/// `right`, plus whether any matched byte had its high bit set (non-ASCII).
fn identical_lines_prefix(left: &[u8], right: &[u8]) -> (usize, bool) {
  let (matched, has_non_ascii) = common_prefix_len(left, right);
  if matched == 0 {
    return (0, false);
  }
  let end = left
    .get(..matched)
    .and_then(|prefix| prefix.iter().rposition(|byte| *byte == b'\n'))
    .map_or(0, |newline| newline.saturating_add(1));
  (end, has_non_ascii)
}

/// First line (without `\n`) of a non-empty newline-terminated manifest slice.
fn first_manifest_line(block: &[u8]) -> &[u8] {
  block
    .iter()
    .position(|byte| *byte == b'\n')
    .and_then(|end| block.get(..end))
    .unwrap_or(block)
}

/// Last line (without `\n`) of a non-empty newline-terminated manifest slice.
fn last_manifest_line(block: &[u8]) -> &[u8] {
  let trimmed = block.strip_suffix(b"\n").unwrap_or(block);
  trimmed
    .iter()
    .rposition(|byte| *byte == b'\n')
    .and_then(|prev| trimmed.get(prev.saturating_add(1)..))
    .unwrap_or(trimmed)
}

/// Splits the first `\n`-terminated line (without `\n`) from `rest`.
fn take_manifest_line(rest: &[u8]) -> Option<(&[u8], &[u8])> {
  if rest.is_empty() {
    return None;
  }
  let end = rest.iter().position(|byte| *byte == b'\n')?;
  let line = rest.get(..end)?;
  let after = rest.get(end.saturating_add(1)..).unwrap_or_default();
  Some((line, after))
}

/// Path slice (before `\0`) of one manifest line, returning `None` if empty or missing `\0`.
fn path_of_line(line: &[u8]) -> Option<&[u8]> {
  let nul = line.iter().position(|byte| *byte == 0)?;
  line.get(..nul).filter(|path| !path.is_empty())
}

/// Parses both boundary lines (`first_line`, `last_line`) of a non-empty newline-terminated
/// identical manifest block and verifies strict ascending path order against `prev_base` and
/// `prev_head` (and between `first_line` and `last_line` when the block holds more than one line).
/// Interior lines of byte-identical spans rely on intake-time validation (`manifest::decode`,
/// `manifest::Checking`, `manifest::validate_delta`).
fn parse_identical_block_bounds<'a>(
  identical: &'a [u8],
  (prev_base, prev_head): (Option<&[u8]>, Option<&[u8]>),
) -> Option<(&'a [u8], &'a [u8])> {
  let first_line = first_manifest_line(identical);
  let last_line = last_manifest_line(identical);
  let first = manifest::parse(first_line)?;
  let last = manifest::parse(last_line)?;
  if prev_base.is_some_and(|before| before >= first.path)
    || prev_head.is_some_and(|before| before >= first.path)
  {
    return None;
  }
  let multi_line = first_line.len().saturating_add(1) < identical.len();
  if multi_line && first.path >= last.path {
    return None;
  }
  Some((first.path, last.path))
}

/// Marks the innermost open directory on `stack` as present in both `base` and `head`.
fn mark_top_seen_both(stack: &mut [DiffDir]) {
  if let Some(top) = stack.last_mut() {
    top.seen_in_base = true;
    top.seen_in_head = true;
  }
}

/// What a manifest entry's flag makes of it in a tree.
fn kind_of(flag: Flag) -> EntryKind {
  match flag {
    Flag::Regular => EntryKind::File,
    Flag::Executable => EntryKind::Executable,
    Flag::Link => EntryKind::Symlink,
  }
}

/// A laid-out directory's name (module docs).
fn directory_id(entries: &[TreeEntry]) -> Option<ObjectKey> {
  let mut hasher = blake3::Hasher::new_derive_key(DIRECTORY_CONTEXT);
  for entry in entries {
    hasher.update(&to_u64(entry.name.len()).to_le_bytes());
    hasher.update(&entry.name);
    let kind = KIND_BYTES
      .iter()
      .find(|(kind, _)| *kind == entry.kind)
      .map_or(u8::MAX, |(_, byte)| *byte);
    hasher.update(&[kind]);
    let id = entry.id.as_bytes();
    hasher.update(&to_u64(id.len()).to_le_bytes());
    hasher.update(id);
  }
  let digest: [u8; blake3::OUT_LEN] = *hasher.finalize().as_bytes();
  ObjectKey::new(&digest)
}

/// One move a push makes of a line or a bookmark: the push's name (two submits of one push carry the same), the version
/// it is based on and that version's head changeset (none for a green with nothing in it yet), and the new head.
#[derive(Clone, Copy, Debug)]
pub struct Move<'a> {
  /// The push's name.
  pub name: [u8; 32],
  /// The version the move is based on.
  pub base_version: u64,
  /// That version's head changeset.
  pub base: Option<&'a Node>,
  /// The new head changeset.
  pub head: &'a Node,
}

/// The work a push makes of one line's or bookmark's move (§4.17.1 "A push is a work"): from the move's base version to
/// its head changeset, whose node is the head the work sets; both trees laid out from their manifests, the push's
/// revisions over the repository's, and compared by A-618's builder within `room`.
pub fn work(
  moved: &Move<'_>,
  green: &Green,
  revisions: (&Verified, &(impl Held + ?Sized)),
  room: u64,
  admission: &mut Admission,
) -> Result<Built, WorkRefused> {
  let (verified, held) = revisions;
  let mut trees = Trees::new(verified, held);
  let base_tree = match moved.base.filter(|base| **base != NULL_NODE) {
    Some(base) => Some(
      trees
        .lay_out_changeset(base, admission)
        .map_err(WorkRefused::Layout)?,
    ),
    None => None,
  };
  let tree = trees
    .lay_out_changeset(moved.head, admission)
    .map_err(WorkRefused::Layout)?;
  let push = Push {
    name: moved.name,
    base_version: moved.base_version,
    base_tree,
    tree,
    head: Some(moved.head.as_slice()),
  };
  push::build(&push, green, &trees, room).map_err(WorkRefused::Push)
}

/// A version's trees laid out, owned (A-767 C1, the push spin w-balance found): what a work's build keeps between its
/// turns, so its manifests are laid out once, not a turn at a time.
#[derive(Default)]
pub struct Layout {
  /// Every directory laid out, by its name.
  dirs: BTreeMap<ObjectKey, Vec<TreeEntry>>,
  /// Each file node a laid-out manifest names, with the path naming it.
  paths: BTreeMap<Node, Vec<u8>>,
  /// The changesets laid out for a line's owed push, each with its root directory's name ([`Trees::roots`]).
  roots: BTreeMap<ObjectKey, ObjectKey>,
  /// The file revisions it names whose bytes were let go and not yet asked for, each with its text's length: found
  /// once, at the build's first wait, and asked for a batch at a time ([`Layout::waited_batch`]).
  let_go: Option<std::collections::VecDeque<(Node, u64)>>,
}

/// The name a line's owed push gives changeset `node`'s tree (P2 for Mercurial, main's ruling (A) of 2026-11-26): the
/// changeset's own node, so the push owes its trees by what Mercurial names them and lays none out when it lands; its
/// materialization lays out both and resolves each to its root directory ([`Layout::lay_out_owed`]). Twenty bytes, so
/// never a directory's thirty-two; a file node is twenty too, but a builder asks a tree only of what it holds as a tree.
/// None only for a node no key can hold, which a twenty-byte node never is.
pub fn changeset_tree(node: &Node) -> Option<ObjectKey> {
  ObjectKey::new(node.as_slice())
}

impl Layout {
  /// Lays out changeset `changeset`'s tree for a line's owed push, over `revisions` (the repository's, through the
  /// materialization's lend), its root resolved from the changeset's name ([`changeset_tree`]): one changeset a call, so
  /// a materialization lays out its base's and its head's a turn each. A text not at hand is refused
  /// ([`LayoutRefusal::NotAtHand`]) for its owner to read from the node's changeset store and give back, then call again.
  pub fn lay_out_owed(
    &mut self,
    changeset: &Node,
    revisions: (&Verified, &(impl Held + ?Sized)),
    admission: &mut Admission,
  ) -> Result<(), LayoutRefusal> {
    let key =
      changeset_tree(changeset).ok_or(LayoutRefusal::MissingChangeset { node: *changeset })?;
    if self.roots.contains_key(&key) {
      return Ok(());
    }
    let (verified, held) = revisions;
    let mut trees = Trees {
      verified,
      held,
      dirs: core::mem::take(&mut self.dirs),
      paths: core::mem::take(&mut self.paths),
      roots: core::mem::take(&mut self.roots),
      entries_touched: 0,
    };
    let root = trees.lay_out_changeset(changeset, admission);
    self.dirs = trees.dirs;
    self.paths = trees.paths;
    self.roots = trees.roots;
    self.roots.insert(key, root?);
    Ok(())
  }

  /// Whether changeset `changeset`'s tree is laid out ([`Layout::lay_out_owed`]).
  pub fn laid_out(&self, changeset: &Node) -> bool {
    changeset_tree(changeset).is_some_and(|key| self.roots.contains_key(&key))
  }

  /// These trees over `revisions` (the repository's, lent for one turn of a line's owed build) handed to `read` as the
  /// objects the build reads ([`PushObjects`]), as a push's work's turn reads them ([`WorkBuild::advance`]): what the
  /// materializer's lend gives the green's own owed build (`slates_merge::Green::materializing`), so one builder makes
  /// every tool's owed push.
  pub fn lend(
    &mut self,
    (verified, held): (&Verified, &(impl Held + ?Sized)),
    read: &mut dyn FnMut(&dyn PushObjects),
  ) {
    let trees = Trees {
      verified,
      held,
      dirs: core::mem::take(&mut self.dirs),
      paths: core::mem::take(&mut self.paths),
      roots: core::mem::take(&mut self.roots),
      entries_touched: 0,
    };
    read(&trees);
    self.dirs = trees.dirs;
    self.paths = trees.paths;
    self.roots = trees.roots;
  }

  /// The ask of the node's changeset store for the file revision `building`'s last turn waited for and the others these
  /// trees name whose bytes were let go, as many as `batch` bytes of texts hold (the first whatever its length), every
  /// row in one want and every text in one, the texts within `most` bytes together ([`super::held::FilesAsk`]; goal 93,
  /// main 01a20182's ruling of 2026-11-28 03:47: an owed build reads every file its line holds, and asked them a text an
  /// ask). The let-go revisions are found once, over `index`'s rows in `store` (each revision's bytes object with a
  /// window away), then taken a batch an ask. None where it waited for nothing these trees name.
  pub fn waited_batch(
    &mut self,
    building: &push::Building,
    (index, store): (&crate::index::HgIndex, &slates_vcs::ContentStore),
    (batch, most): (u64, u64),
  ) -> Option<(super::held::FilesAsk, Batched)> {
    let node = building
      .waiting()
      .and_then(|id| Node::try_from(id.as_bytes()).ok())?;
    let path = self.paths.get(&node).cloned()?;
    let paths = &self.paths;
    let let_go = self
      .let_go
      .get_or_insert_with(|| let_go_of(paths, (index, store)));
    // The waited revision first, its length counted, and out of the queue so no later batch asks it again.
    let waited_len = let_go
      .iter()
      .position(|(queued, _)| *queued == node)
      .and_then(|at| let_go.remove(at))
      .map_or(0, |(_, len)| len);
    let bound = batch.min(most);
    let mut asked = vec![(path, node)];
    let mut tally = waited_len;
    let stop = loop {
      let Some((next, len)) = let_go.front().copied() else {
        break BatchStop::Drained;
      };
      if tally.saturating_add(len) > bound {
        break if batch <= most {
          BatchStop::Step
        } else {
          BatchStop::Room
        };
      }
      let_go.pop_front();
      tally = tally.saturating_add(len);
      if let Some(path) = paths.get(&next) {
        asked.push((path.clone(), next));
      }
    };
    let (bytes, held) = asked_counted(&asked, (index, store));
    let batched = Batched {
      stop,
      bound,
      left: to_u64(let_go.len()),
      asked: to_u64(asked.len()),
      bytes,
      held,
    };
    Some((super::held::FilesAsk::new(asked, most), batched))
  }
}

/// Why a batch of let-go texts ([`Layout::waited_batch`]) stopped where it did: what its owner counts, so a round reads
/// which bound held a batch to its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchStop {
  /// Every let-go revision the trees name was asked.
  Drained,
  /// The next would take its texts past the step's bytes.
  Step,
  /// The next would take its texts past the room, the lesser bound.
  Room,
}

/// What [`Layout::waited_batch`] asked: why its batch stopped, the bytes it was held to, and the let-go revisions left
/// unasked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batched {
  /// Why it stopped.
  pub stop: BatchStop,
  /// The bytes it was held to: the lesser of the step's and the room.
  pub bound: u64,
  /// The let-go revisions left unasked.
  pub left: u64,
  /// The revisions asked.
  pub asked: u64,
  /// Their texts' bytes, the waited revision's counted, by their rows.
  pub bytes: u64,
  /// The revisions asked whose bytes were at hand already or that it named twice, by their rows (none where nothing is
  /// asked twice).
  pub held: u64,
}

/// File revision `node` of `path`'s text's length by `index`'s row, and whether its bytes object has a window let go in
/// `store`; none where `index` has no such row.
fn row_of(
  node: Node,
  path: &[u8],
  (index, store): (&crate::index::HgIndex, &slates_vcs::ContentStore),
) -> Option<(u64, bool)> {
  let log = crate::index::Log::File(path);
  index
    .rev(store, log, &node)
    .and_then(|rev| index.revision(store, log, rev))
    .filter(|row| row.node == node)
    .map(|row| (row.len, !store.aways_of(&row.bytes).is_empty()))
}

/// The bytes `asked`'s texts take and how many of them it need not have asked (their bytes at hand already, or named
/// earlier in it), each read from the texts' rows alone, never from the batch's own running count, so a batch that
/// passed its bound or asked a text twice shows in [`Batched`] whatever the count it was made by.
fn asked_counted(
  asked: &[(Vec<u8>, Node)],
  (index, store): (&crate::index::HgIndex, &slates_vcs::ContentStore),
) -> (u64, u64) {
  let mut named = std::collections::BTreeSet::new();
  asked.iter().fold((0, 0), |(bytes, held), (path, node)| {
    let (len, away) = row_of(*node, path, (index, store)).unwrap_or((0, false));
    let again = !named.insert(*node);
    (
      bytes.saturating_add(len),
      held.saturating_add(u64::from(again || !away)),
    )
  })
}

/// The file revisions `paths` names whose bytes object `store` holds with a window let go, each with its text's length
/// (its row's), by `index`'s rows: what a line's owed build will wait for, in node order.
fn let_go_of(
  paths: &BTreeMap<Node, Vec<u8>>,
  (index, store): (&crate::index::HgIndex, &slates_vcs::ContentStore),
) -> std::collections::VecDeque<(Node, u64)> {
  paths
    .iter()
    .filter_map(|(node, path)| {
      let log = crate::index::Log::File(path);
      let row = index
        .rev(store, log, node)
        .and_then(|rev| index.revision(store, log, rev))
        .filter(|row| row.node == *node)?;
      (!store.aways_of(&row.bytes).is_empty()).then_some((*node, row.len))
    })
    .collect()
}

/// A push's work built a unit a turn (A-767 C1, the push spin: a 64 MiB file's work built in one step spun its shard
/// past the watchdog; main's ruling of 2026-11-21 13:26, (1)): both trees laid out once ([`begin_work`]), then A-618's
/// sliced builder advanced over them a turn at a time, the push's revisions and the repository's lent each turn
/// ([`WorkBuild::advance`]). The work is the push's own until its landing takes it: nothing else reads it.
pub struct WorkBuild {
  /// The trees laid out.
  layout: Layout,
  /// The builder.
  building: push::Building,
  /// The repository's file revision the build waits for, read from the node's changeset store between turns
  /// ([`WorkBuild::ask_waited`]).
  asked: Option<super::held::TextAsk>,
  /// Count of manifest entries decoded/emitted during [`begin_work`] (non-vacuity counter).
  diff_entries_touched: u64,
}

/// Begins building the work of `moved` (as [`work`] builds it whole): when `moved.base` is set
/// (not `NULL_NODE`), builds minimal directory-aware `O(Delta)` synthetic trees (`W12-A1a`) over
/// the two resident manifests (`base` vs `head`), falling back cleanly to full layout only on
/// malformed/unsorted lines; then constructs the paced builder within `room`.
pub fn begin_work(
  moved: &Move<'_>,
  revisions: (&Verified, &(impl Held + ?Sized)),
  (room, pace): (u64, slates_merge::pace::Pace),
  admission: &mut Admission,
) -> Result<WorkBuild, WorkRefused> {
  let (verified, held) = revisions;
  let mut trees = Trees::new(verified, held);
  let (base_tree, tree) = match moved.base.filter(|base| **base != NULL_NODE) {
    Some(base) => trees
      .lay_out_diff(base, moved.head, admission)
      .map_err(WorkRefused::Layout)?,
    None => (
      None,
      trees
        .lay_out_changeset(moved.head, admission)
        .map_err(WorkRefused::Layout)?,
    ),
  };
  let pushed = Push {
    name: moved.name,
    base_version: moved.base_version,
    base_tree,
    tree,
    head: Some(moved.head.as_slice()),
  };
  let building = push::Building::new(&pushed, room, pace);
  Ok(WorkBuild {
    layout: Layout {
      dirs: trees.dirs,
      paths: trees.paths,
      roots: trees.roots,
      let_go: None,
    },
    building,
    asked: None,
    diff_entries_touched: trees.entries_touched,
  })
}

impl WorkBuild {
  /// Number of manifest entries decoded/emitted while constructing this work's trees
  /// (non-vacuity counter: `<= 2` for a single-file incremental edit on a resident manifest).
  pub fn diff_entries_touched(&self) -> u64 {
    self.diff_entries_touched
  }
  /// Begins asking the node's changeset store for the file revision the last turn waited for ([`push::Building::waiting`],
  /// A-767 C1), its text within `most` bytes: whether one was waited for. Its owner answers the ask
  /// ([`crate::render::StoreWants`]), then takes the text ([`WorkBuild::take_given`]) into its content store before the next
  /// turn.
  pub fn ask_waited(&mut self, most: u64) -> bool {
    let Some(node) = self
      .building
      .waiting()
      .and_then(|id| Node::try_from(id.as_bytes()).ok())
    else {
      return false;
    };
    let Some(path) = self.layout.paths.get(&node).cloned() else {
      return false;
    };
    self.asked = Some(super::held::TextAsk::new(path, node, most));
    true
  }

  /// The text the store gave for the revision asked ([`WorkBuild::ask_waited`]), taken with its path and node; none when
  /// the store kept no such revision or gave no text.
  pub fn take_given(&mut self) -> Option<(Vec<u8>, Node, Vec<u8>)> {
    self.asked.take()?.taken()
  }

  /// The pace its turns run under: its owner begins each turn on it.
  pub fn pace(&self) -> &slates_merge::pace::Pace {
    self.building.pace()
  }

  /// One turn over `green`, its objects the trees laid out over `revisions` (the push's and the repository's, lent for
  /// the turn): the work or the refusal once built; none while units remain.
  pub fn advance<H: Held + ?Sized>(
    &mut self,
    green: &Green,
    (verified, held): (&Verified, &H),
  ) -> Option<Result<Built, WorkRefused>> {
    let trees = Trees {
      verified,
      held,
      dirs: core::mem::take(&mut self.layout.dirs),
      paths: core::mem::take(&mut self.layout.paths),
      roots: core::mem::take(&mut self.layout.roots),
      entries_touched: 0,
    };
    let advanced = self.building.advance(green, &trees);
    self.layout = Layout {
      dirs: trees.dirs,
      paths: trees.paths,
      roots: trees.roots,
      let_go: self.layout.let_go.take(),
    };
    advanced.map(|built| built.map_err(WorkRefused::Push))
  }
}

impl crate::render::StoreWants for WorkBuild {
  fn wants(&self) -> Option<&crate::render::Want> {
    self.asked.as_ref()?.wants()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    if let Some(asked) = self.asked.as_mut() {
      asked.give_rows(rows);
    }
  }

  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    if let Some(asked) = self.asked.as_mut() {
      asked.give_chunks(chunks);
    }
  }

  fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
    if let Some(asked) = self.asked.as_mut() {
      asked.give_texts(texts);
    }
  }

  fn reads_bases(&self) -> bool {
    true
  }
}

#[cfg(test)]
mod diff_tests {
  use std::borrow::Cow;
  use std::collections::BTreeMap;

  use slates_merge::{Green, Outcome};

  use super::{Move, WorkRefused, begin_work, work};
  use crate::push::verify::{Arrived, Held, Verified};
  use crate::{Admission, NULL_NODE, Node, node};

  /// Shape: generous work room for diff parity tests.
  const TEST_WORK_ROOM: u64 = 1 << 28;
  /// Shape: deterministic push name for diff parity tests.
  const TEST_NAME: [u8; 32] = [0x42; 32];

  /// In-memory repository fixture storing changesets, manifests, and raw filerev texts by node.
  #[derive(Default)]
  struct MemHeld {
    changesets: BTreeMap<Node, Vec<u8>>,
    manifests: BTreeMap<Node, Vec<u8>>,
    files: BTreeMap<(Vec<u8>, Node), Vec<u8>>,
  }

  impl Held for MemHeld {
    fn changeset_text(&self, node: &Node) -> Option<Cow<'_, [u8]>> {
      self
        .changesets
        .get(node)
        .map(|text| Cow::Borrowed(text.as_slice()))
    }

    fn manifest_text(&self, node: &Node) -> Option<Cow<'_, [u8]>> {
      self
        .manifests
        .get(node)
        .map(|text| Cow::Borrowed(text.as_slice()))
    }

    fn file_text(&self, path: &[u8], node: &Node) -> Option<Cow<'_, [u8]>> {
      self
        .files
        .get(&(path.to_vec(), *node))
        .map(|text| Cow::Borrowed(text.as_slice()))
    }

    fn stores_bytes(&self) -> bool {
      false
    }
  }

  impl MemHeld {
    /// Commits a snapshot of `(path, filerev_text, flag)` with parents `(p1, p2)` into `self`,
    /// returning `(changeset_node, Arrived)`.
    fn commit(
      &mut self,
      parents: (Node, Node),
      files: &[(&str, &[u8], &str)],
      desc: &str,
    ) -> (Node, Arrived) {
      let mut entries: Vec<(&str, Node, &str)> = Vec::with_capacity(files.len());
      for &(path, raw_text, flag) in files {
        let fnode = node::compute(&NULL_NODE, &NULL_NODE, raw_text).expect("sha1 file");
        self
          .files
          .entry((path.as_bytes().to_vec(), fnode))
          .or_insert_with(|| raw_text.to_vec());
        entries.push((path, fnode, flag));
      }
      entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
      let mut mf_text = Vec::new();
      for (path, fnode, flag) in &entries {
        mf_text.extend_from_slice(path.as_bytes());
        mf_text.push(0);
        mf_text.extend_from_slice(hex_of(fnode).as_bytes());
        mf_text.extend_from_slice(flag.as_bytes());
        mf_text.push(b'\n');
      }
      let mf_node = node::compute(&NULL_NODE, &NULL_NODE, &mf_text).expect("sha1 manifest");
      self.manifests.insert(mf_node, mf_text);
      let cs_text = format!("{}\ntest\n0 0\n\n{desc}", hex_of(&mf_node)).into_bytes();
      let cs_node = node::compute(&parents.0, &parents.1, &cs_text).expect("sha1 cs");
      self.changesets.insert(cs_node, cs_text.clone());
      let arrived = Arrived {
        node: cs_node,
        p1: parents.0,
        p2: parents.1,
        link: cs_node,
        text: cs_text,
      };
      (cs_node, arrived)
    }

    /// Commits a snapshot with arbitrary byte paths (including non-UTF8) into `self`.
    fn commit_bytes(
      &mut self,
      parents: (Node, Node),
      files: &[(&[u8], &[u8], &[u8])],
      desc: &str,
    ) -> Node {
      let mut entries: Vec<(&[u8], Node, &[u8])> = Vec::with_capacity(files.len());
      for &(path, raw_text, flag) in files {
        let fnode = node::compute(&NULL_NODE, &NULL_NODE, raw_text).expect("sha1 file");
        self
          .files
          .entry((path.to_vec(), fnode))
          .or_insert_with(|| raw_text.to_vec());
        entries.push((path, fnode, flag));
      }
      entries.sort_by(|left, right| left.0.cmp(right.0));
      let mut mf_text = Vec::new();
      for (path, fnode, flag) in &entries {
        mf_text.extend_from_slice(path);
        mf_text.push(0);
        mf_text.extend_from_slice(hex_of(fnode).as_bytes());
        mf_text.extend_from_slice(flag);
        mf_text.push(b'\n');
      }
      self.commit_raw_manifest(parents.0, mf_text, desc).0
    }

    /// Commits an arbitrary raw manifest payload (for unsorted/duplicate/malformed fallback tests),
    /// returning `(changeset_node, manifest_node)`.
    fn commit_raw_manifest(&mut self, parent: Node, mf_text: Vec<u8>, desc: &str) -> (Node, Node) {
      let mf_node = node::compute(&NULL_NODE, &NULL_NODE, &mf_text).expect("sha1 raw manifest");
      self.manifests.insert(mf_node, mf_text);
      let cs_text = format!("{}\ntest\n0 0\n\n{desc}", hex_of(&mf_node)).into_bytes();
      let cs_node = node::compute(&parent, &NULL_NODE, &cs_text).expect("sha1 raw cs");
      self.changesets.insert(cs_node, cs_text);
      (cs_node, mf_node)
    }
  }

  /// Lower-case hex encoding of a 20-byte Mercurial node.
  fn hex_of(node: &Node) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(40);
    for &byte in node {
      out.push(char::from(HEX[usize::from(byte >> 4)]));
      out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
  }

  /// Builds a work via `begin_work` + `advance` and returns `(Result<Built, WorkRefused>, touched)`.
  fn run_begin_work(
    moved: &Move<'_>,
    green: &Green,
    verified: &Verified,
    held: &MemHeld,
  ) -> (Result<slates_merge::push::Built, WorkRefused>, u64) {
    let mut room = Admission::new(u64::MAX);
    let pace = slates_merge::pace::Pace::unbounded();
    let mut building = match begin_work(moved, (verified, held), (TEST_WORK_ROOM, pace), &mut room)
    {
      Ok(building) => building,
      Err(err) => return (Err(err), 0),
    };
    let touched = building.diff_entries_touched();
    loop {
      if let Some(built) = building.advance(green, (verified, held)) {
        return (built, touched);
      }
    }
  }

  /// Builds a fresh `Green` seeded at `base_node`.
  fn green_at(held: &MemHeld, base_node: &Node) -> Green {
    let empty = Verified::default();
    let mut green = Green::new();
    let init = Move {
      name: TEST_NAME,
      base_version: 0,
      base: None,
      head: base_node,
    };
    let init_built = work(
      &init,
      &green,
      (&empty, held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    )
    .expect("init work");
    assert!(matches!(
      green.submit(&init_built.increment),
      Outcome::Accepted { .. }
    ));
    green
  }

  /// Submits both `full` and `diff` built increments onto independent greens and asserts
  /// byte-identical `Increment`, `named`, resulting file maps, and `touched <= max_touched`.
  fn assert_ok_parity(
    label: &str,
    (mut green_full, mut green_diff): (Green, Green),
    (full, diff): (slates_merge::push::Built, slates_merge::push::Built),
    (touched, max_touched): (u64, u64),
  ) -> Green {
    assert_eq!(
      diff.increment, full.increment,
      "{label}: increment must match full layout byte-for-byte"
    );
    assert_eq!(diff.named, full.named, "{label}: named objects must match");
    assert!(
      touched <= max_touched,
      "{label}: touched {touched} entries, expected <= {max_touched}"
    );
    assert!(matches!(
      green_full.submit(&full.increment),
      Outcome::Accepted { .. }
    ));
    assert!(matches!(
      green_diff.submit(&diff.increment),
      Outcome::Accepted { .. }
    ));
    let full_files: BTreeMap<String, Vec<u8>> = green_full
      .files_bytes()
      .map(|(path, bytes)| (path, bytes.to_vec()))
      .collect();
    let diff_files: BTreeMap<String, Vec<u8>> = green_diff
      .files_bytes()
      .map(|(path, bytes)| (path, bytes.to_vec()))
      .collect();
    assert_eq!(diff_files, full_files, "{label}: green files must match");
    green_diff
  }

  /// Lands `base_node` onto a fresh `Green`, then compares `begin_work` against full-layout
  /// `tree::work` moving `base_node -> head_node`.
  fn assert_parity(
    label: &str,
    held: &MemHeld,
    verified: &Verified,
    (base_node, head_node): (Node, Node),
    max_touched: u64,
  ) -> Green {
    let green_full = green_at(held, &base_node);
    let green_diff = green_at(held, &base_node);
    let moved = Move {
      name: TEST_NAME,
      base_version: green_full.head(),
      base: Some(&base_node),
      head: &head_node,
    };
    let full = work(
      &moved,
      &green_full,
      (verified, held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    );
    let (diff, touched) = run_begin_work(&moved, &green_diff, verified, held);
    match (full, diff) {
      (Ok(full), Ok(diff)) => assert_ok_parity(
        label,
        (green_full, green_diff),
        (full, diff),
        (touched, max_touched),
      ),
      (Err(full_err), Err(diff_err)) => {
        assert_eq!(
          diff_err, full_err,
          "{label}: refusal must match full layout"
        );
        green_diff
      }
      (full, diff) => panic!("{label}: parity mismatch full={full:?} diff={diff:?}"),
    }
  }

  /// Checks flag flips, copy metadata, and 2-parent merge commits against full layout.
  fn check_flags_copy_and_merge(
    held: &mut MemHeld,
    base: Node,
    base_files: &[(&str, &[u8], &str)],
    partial_add: &[(&str, &[u8], &str)],
  ) {
    let empty = Verified::default();
    let flag_flip: Vec<(&str, &[u8], &str)> = base_files
      .iter()
      .map(|&(path, bytes, flag)| match path {
        "flags/run.sh" => (path, bytes, "x"),
        "flags/link" => (path, b"dir/b.txt".as_slice(), flag),
        _ => (path, bytes, flag),
      })
      .collect();
    let (h_flag, _) = held.commit((base, NULL_NODE), &flag_flip, "flag-flip");
    let g_e = assert_parity("(e) x/l flag flip", held, &empty, (base, h_flag), 4);
    assert_eq!(g_e.mode("flags/run.sh"), Some(0o755));
    assert_eq!(g_e.symlink("flags/link"), Some("dir/b.txt"));

    let copy_raw =
      b"\x01\ncopy: dir/a.txt\ncopyrev: 0000000000000000000000000000000000000000\n\x01\nalpha\n";
    let mut with_copy = base_files.to_vec();
    with_copy.push(("dir/a_copy.txt", copy_raw.as_slice(), ""));
    let (h_copy, _) = held.commit((base, NULL_NODE), &with_copy, "copy-meta");
    let g_f = assert_parity("(f) copy metadata", held, &empty, (base, h_copy), 1);
    assert_eq!(
      g_f
        .files_bytes()
        .find(|(p, _)| p == "dir/a_copy.txt")
        .map(|(_, b)| b),
      Some(b"alpha\n".as_slice())
    );

    let (branch_p2, _) = held.commit((base, NULL_NODE), partial_add, "branch-p2");
    let mut merged_files = partial_add.to_vec();
    merged_files.retain(|(p, ..)| *p != "solo/only.txt");
    let (h_merge, merge_arrived) = held.commit((base, branch_p2), &merged_files, "merge-2p");
    let verified_merge = Verified::of(vec![merge_arrived], Vec::new(), Vec::new());
    assert_parity(
      "(g) 2-parent merge via Held",
      held,
      &empty,
      (base, h_merge),
      2,
    );
    assert_parity(
      "(g) 2-parent merge via Verified",
      held,
      &verified_merge,
      (base, h_merge),
      2,
    );
  }

  /// Checks nested dirs `a/b/c/d.txt`, kind conflicts, identical-node rename, and zero-diff.
  fn check_nested_and_kind_edges(
    held: &mut MemHeld,
    base: Node,
    base_files: &[(&str, &[u8], &str)],
  ) {
    let empty = Verified::default();
    let nested_edit: Vec<(&str, &[u8], &str)> = base_files
      .iter()
      .map(|&(path, bytes, flag)| {
        if path == "a/b/c/d.txt" {
          (path, b"deep2\n".as_slice(), flag)
        } else {
          (path, bytes, flag)
        }
      })
      .collect();
    let (h_nested_edit, _) = held.commit((base, NULL_NODE), &nested_edit, "nested-edit");
    assert_parity(
      "(h1) nested 1-file edit",
      held,
      &empty,
      (base, h_nested_edit),
      2,
    );

    let mut nested_partial = base_files.to_vec();
    nested_partial.retain(|(p, ..)| *p != "a/b/c/d.txt");
    let (h_nested_partial, _) = held.commit((base, NULL_NODE), &nested_partial, "nested-partial");
    assert_parity(
      "(h2) nested partial-dir delete",
      held,
      &empty,
      (base, h_nested_partial),
      1,
    );

    let mut nested_empty = base_files.to_vec();
    nested_empty.retain(|(p, ..)| *p != "a/b/c/d.txt" && *p != "a/b/c/stay.txt");
    let (h_nested_empty, _) = held.commit((base, NULL_NODE), &nested_empty, "nested-empty");
    assert_parity(
      "(h3) nested full-dir unwind",
      held,
      &empty,
      (base, h_nested_empty),
      2,
    );

    let file_to_link: Vec<(&str, &[u8], &str)> = base_files
      .iter()
      .map(|&(path, bytes, flag)| (path, bytes, if path == "dir/a.txt" { "l" } else { flag }))
      .collect();
    let (h_kind_link, _) = held.commit((base, NULL_NODE), &file_to_link, "file-to-link");
    assert_parity(
      "(i1) file-to-symlink KindChanged",
      held,
      &empty,
      (base, h_kind_link),
      2,
    );

    let mut file_to_dir = base_files.to_vec();
    file_to_dir.retain(|(p, ..)| *p != "dir/a.txt");
    file_to_dir.push(("dir/a.txt/child.txt", b"child\n", ""));
    let (h_kind_dir, _) = held.commit((base, NULL_NODE), &file_to_dir, "file-to-dir");
    assert_parity(
      "(i2) file-to-dir KindChanged",
      held,
      &empty,
      (base, h_kind_dir),
      2,
    );

    let mut rename_same = base_files.to_vec();
    rename_same.retain(|(p, ..)| *p != "dir/b.txt");
    rename_same.push(("dir/b_renamed.txt", b"beta\n", ""));
    let (h_rename, _) = held.commit((base, NULL_NODE), &rename_same, "rename-same-node");
    assert_parity(
      "(i3) identical-node rename",
      held,
      &empty,
      (base, h_rename),
      2,
    );

    let (h_same, _) = held.commit((base, NULL_NODE), base_files, "no-change");
    assert_parity("(i4) identical manifest", held, &empty, (base, h_same), 0);
  }

  /// W12-A1a oracle parity test: compares `begin_work`'s directory-aware `O(Delta)` manifest diff
  /// against full `tree::work` layout across:
  /// (a) partial-dir delete (NO `Rmdir`), (b) partial-dir add (NO `Mkdir`),
  /// (c) last-file delete (`Rmdir`), (d) first-file add (`Mkdir`),
  /// (e) `x`/`l` flag flips + symlink update + kind conflict,
  /// (f) copy metadata (`filerev` header),
  /// (g) 2-parent merge commit,
  /// (h) nested dirs `a/b/c/d.txt` + ASCII ordering (`a/b-file` vs `a/b/c.txt`) + non-vacuity
  ///     `diff_entries_touched <= 2`.
  #[test]
  fn tree_diff_partial_dir_edges() {
    let mut held = MemHeld::default();
    let empty = Verified::default();
    let mut bg_paths: Vec<String> = (0..60).map(|idx| format!("bg/f{idx:03}.txt")).collect();
    bg_paths.push("a/b-file".to_owned());
    let mut base_files: Vec<(&str, &[u8], &str)> = bg_paths
      .iter()
      .map(|path| (path.as_str(), b"keep\n".as_slice(), ""))
      .collect();
    base_files.extend_from_slice(&[
      ("dir/a.txt", b"alpha\n", ""),
      ("dir/b.txt", b"beta\n", ""),
      ("solo/only.txt", b"only\n", ""),
      ("flags/run.sh", b"#!/bin/sh\n", ""),
      ("flags/link", b"dir/a.txt", "l"),
      ("a/b/c/d.txt", b"deep1\n", ""),
      ("a/b/c/stay.txt", b"stay\n", ""),
    ]);
    let (base, _) = held.commit((NULL_NODE, NULL_NODE), &base_files, "base");

    let mut partial_del = base_files.clone();
    partial_del.retain(|(p, ..)| *p != "dir/b.txt");
    let (h_partial_del, _) = held.commit((base, NULL_NODE), &partial_del, "partial-del");
    let g_a = assert_parity(
      "(a) partial-dir delete",
      &held,
      &empty,
      (base, h_partial_del),
      1,
    );
    assert_eq!(
      g_a
        .files_bytes()
        .find(|(p, _)| p == "dir/a.txt")
        .map(|(_, b)| b),
      Some(b"alpha\n".as_slice())
    );
    assert!(g_a.files_bytes().find(|(p, _)| p == "dir/b.txt").is_none());

    let mut partial_add = base_files.clone();
    partial_add.push(("dir/c.txt", b"gamma\n", ""));
    let (h_partial_add, _) = held.commit((base, NULL_NODE), &partial_add, "partial-add");
    assert_parity(
      "(b) partial-dir add",
      &held,
      &empty,
      (base, h_partial_add),
      1,
    );

    let mut last_del = base_files.clone();
    last_del.retain(|(p, ..)| *p != "solo/only.txt");
    let (h_last_del, _) = held.commit((base, NULL_NODE), &last_del, "last-del");
    assert_parity("(c) last-file delete", &held, &empty, (base, h_last_del), 1);

    let mut first_add = base_files.clone();
    first_add.push(("fresh/new/file.txt", b"fresh\n", ""));
    let (h_first_add, _) = held.commit((base, NULL_NODE), &first_add, "first-add");
    assert_parity("(d) first-file add", &held, &empty, (base, h_first_add), 1);

    check_flags_copy_and_merge(&mut held, base, &base_files, &partial_add);
    check_nested_and_kind_edges(&mut held, base, &base_files);
  }

  /// Builds one valid flat manifest line `<path>\0<40-hex><flag>\n`.
  fn mf_line(path: &[u8], node_hex: &str, flag: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len() + 44);
    out.extend_from_slice(path);
    out.push(0);
    out.extend_from_slice(node_hex.as_bytes());
    out.extend_from_slice(flag.as_bytes());
    out.push(b'\n');
    out
  }

  /// W12-A1a R1 (i): unsorted, duplicate, and boundary-malformed manifests fall back cleanly to
  /// full `manifest::decode` and emit exact `LayoutRefusal::Manifest` parity with `tree::work`.
  #[test]
  fn tree_diff_unsorted_and_duplicate_lines_fallback() {
    use super::LayoutRefusal;
    use crate::manifest;
    let mut held = MemHeld::default();
    let empty = Verified::default();
    let h1 = "1".repeat(40);
    let h2 = "2".repeat(40);
    let (base, _) = held.commit(
      (NULL_NODE, NULL_NODE),
      &[
        ("a.txt", b"a\n", ""),
        ("b.txt", b"b\n", ""),
        ("c.txt", b"c\n", ""),
      ],
      "sorted-base",
    );
    let mut unsorted = Vec::new();
    unsorted.extend_from_slice(&mf_line(b"a.txt", &h1, ""));
    unsorted.extend_from_slice(&mf_line(b"c.txt", &h1, ""));
    unsorted.extend_from_slice(&mf_line(b"b.txt", &h2, ""));
    let (cs_unsorted, mf_unsorted) = held.commit_raw_manifest(base, unsorted.clone(), "unsorted");
    let moved_unsorted = Move {
      name: TEST_NAME,
      base_version: 1,
      base: Some(&base),
      head: &cs_unsorted,
    };
    let (err_unsorted, _) = run_begin_work(&moved_unsorted, &Green::new(), &empty, &held);
    assert_eq!(
      err_unsorted,
      Err(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_unsorted,
        fault: manifest::Refusal::Order { line: 2 },
      }))
    );

    let mut duplicate = Vec::new();
    duplicate.extend_from_slice(&mf_line(b"a.txt", &h1, ""));
    duplicate.extend_from_slice(&mf_line(b"b.txt", &h1, ""));
    duplicate.extend_from_slice(&mf_line(b"b.txt", &h2, ""));
    let (cs_dup, mf_dup) = held.commit_raw_manifest(base, duplicate, "dup");
    let moved_dup = Move {
      name: TEST_NAME,
      base_version: 1,
      base: Some(&base),
      head: &cs_dup,
    };
    let (err_dup, _) = run_begin_work(&moved_dup, &Green::new(), &empty, &held);
    assert_eq!(
      err_dup,
      Err(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_dup,
        fault: manifest::Refusal::Order { line: 2 },
      }))
    );

    // Identical base == head carrying unsorted boundary lines must NOT silently return empty diff.
    let mut same_unsorted = Vec::new();
    same_unsorted.extend_from_slice(&mf_line(b"z.txt", &h1, ""));
    same_unsorted.extend_from_slice(&mf_line(b"a.txt", &h2, ""));
    let (cs_same_a, mf_same) = held.commit_raw_manifest(NULL_NODE, same_unsorted.clone(), "sa");
    let (cs_same_b, _) = held.commit_raw_manifest(cs_same_a, same_unsorted, "sb");
    let moved_same = Move {
      name: TEST_NAME,
      base_version: 1,
      base: Some(&cs_same_a),
      head: &cs_same_b,
    };
    let (err_same, _) = run_begin_work(&moved_same, &Green::new(), &empty, &held);
    assert_eq!(
      err_same,
      Err(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_same,
        fault: manifest::Refusal::Order { line: 1 },
      }))
    );

    // Malformed identical block boundary (invalid hex) must fall back to Refusal::Line.
    let mut bad_ident = Vec::new();
    bad_ident.extend_from_slice(&mf_line(b"a.txt", &"Z".repeat(40), ""));
    let mut bad_head = bad_ident.clone();
    bad_head.extend_from_slice(&mf_line(b"b.txt", &h1, ""));
    let (cs_bad_b, mf_bad_b) = held.commit_raw_manifest(NULL_NODE, bad_ident, "bad-b");
    let (cs_bad_h, _) = held.commit_raw_manifest(cs_bad_b, bad_head, "bad-h");
    let moved_bad = Move {
      name: TEST_NAME,
      base_version: 1,
      base: Some(&cs_bad_b),
      head: &cs_bad_h,
    };
    let (err_bad, _) = run_begin_work(&moved_bad, &Green::new(), &empty, &held);
    assert_eq!(
      err_bad,
      Err(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_bad_b,
        fault: manifest::Refusal::Line { line: 0 },
      }))
    );
  }

  /// W12-A1a R1 (ii): falling back from `try_diff_manifests` to full `self.lay_out` must NEVER
  /// double-charge `Admission` (trial copy committed only on `Ok(Some(...))`).
  #[test]
  fn tree_diff_fallback_does_not_double_charge_admission() {
    use super::LayoutRefusal;
    use crate::manifest;
    let mut held = MemHeld::default();
    let empty = Verified::default();
    let files: Vec<(String, Vec<u8>)> = (0..12)
      .map(|idx| {
        (
          format!("dir/f{idx:02}.txt"),
          format!("v{idx}\n").into_bytes(),
        )
      })
      .collect();
    let file_refs: Vec<(&str, &[u8], &str)> = files
      .iter()
      .map(|(p, b)| (p.as_str(), b.as_slice(), ""))
      .collect();
    let (base, _) = held.commit((NULL_NODE, NULL_NODE), &file_refs, "valid-base");
    let h1 = "1".repeat(40);
    let h2 = "2".repeat(40);
    let mut head_unsorted = Vec::new();
    // Early differing entries charge diff_admission before hitting the unsorted line well before
    // exhausting diff_admission (`Ok(None)` fallback), AND a later unsorted tail also tests
    // `PastAdmission` fallback.
    head_unsorted.extend_from_slice(&mf_line(b"dir/a_early_diff.txt", &h1, ""));
    head_unsorted.extend_from_slice(&mf_line(b"dir/b_early_diff.txt", &h1, ""));
    head_unsorted.extend_from_slice(&mf_line(b"dir/a_unsorted.txt", &h2, ""));
    let (head, mf_head) = held.commit_raw_manifest(base, head_unsorted, "unsorted-head");
    let moved = Move {
      name: TEST_NAME,
      base_version: 1,
      base: Some(&base),
      head: &head,
    };
    // Measure exact admission consumed by full `tree::work` (which lays out `base` then hits Order on `head`).
    let initial = 1_u64 << 20;
    let mut full_admission = Admission::new(initial);
    let full_res = work(
      &moved,
      &Green::new(),
      (&empty, &held),
      TEST_WORK_ROOM,
      &mut full_admission,
    );
    assert_eq!(
      full_res,
      Err(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_head,
        fault: manifest::Refusal::Order { line: 2 },
      }))
    );
    let exact_needed = initial.saturating_sub(full_admission.left());
    assert!(exact_needed > 0, "non-vacuity: full layout charged base");

    // Supplying exact `exact_needed` bytes must produce exact Manifest::Order (never PastAdmission!)
    // and leave 0 bytes remaining — proving zero double-charging from aborted `try_diff_manifests`.
    let mut tight = Admission::new(exact_needed);
    let pace = slates_merge::pace::Pace::unbounded();
    let diff_res = begin_work(&moved, (&empty, &held), (TEST_WORK_ROOM, pace), &mut tight);
    assert_eq!(
      diff_res.err(),
      Some(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_head,
        fault: manifest::Refusal::Order { line: 2 },
      }))
    );
    assert_eq!(
      tight.left(),
      0,
      "fallback must charge identical bytes to full layout"
    );
  }

  /// W12-A1a R1 (iii): empty <-> non-empty manifest transitions match full layout byte-for-byte.
  #[test]
  fn tree_diff_empty_and_non_empty_transitions() {
    let mut held = MemHeld::default();
    let empty = Verified::default();
    let (c_empty_1, _) = held.commit((NULL_NODE, NULL_NODE), &[], "empty-1");
    let (c_empty_2, _) = held.commit((c_empty_1, NULL_NODE), &[], "empty-2");
    let non_empty: [(&str, &[u8], &str); 2] =
      [("a/one.txt", b"one\n", ""), ("b/two.txt", b"two\n", "x")];
    let (c_full, _) = held.commit((c_empty_1, NULL_NODE), &non_empty, "non-empty");
    let (c_cleared, _) = held.commit((c_full, NULL_NODE), &[], "cleared");

    assert_parity("empty -> empty", &held, &empty, (c_empty_1, c_empty_2), 0);
    assert_parity("empty -> non-empty", &held, &empty, (c_empty_1, c_full), 2);
    assert_parity("non-empty -> empty", &held, &empty, (c_full, c_cleared), 2);
  }

  /// W12-A1a R1 (iv): >64B mid-line shared prefix rewind, last-nibble hash diff, and flag-only
  /// diff on >64B lines match full layout with O(Delta) entries touched.
  #[test]
  fn tree_diff_long_lines_over_stride_and_nibble_flag_edges() {
    let mut held = MemHeld::default();
    let empty = Verified::default();
    let prefix =
      "long_directory_segment_one/long_directory_segment_two/shared_prefix_past_64_bytes";
    let p_a = format!("{prefix}/alpha_file_name.txt");
    let p_b = format!("{prefix}/beta_file_name.txt");
    let p_c = format!("{prefix}/gamma_file_name.txt");
    let base_files: Vec<(&str, &[u8], &str)> = vec![
      (p_a.as_str(), b"aaa\n", ""),
      (p_b.as_str(), b"bbb\n", ""),
      (p_c.as_str(), b"ccc\n", ""),
    ];
    let (base, _) = held.commit((NULL_NODE, NULL_NODE), &base_files, "long-base");

    // 1. Mid-line >64B shared prefix rewind: modify middle file only.
    let mod_b = vec![
      (p_a.as_str(), b"aaa\n".as_slice(), ""),
      (p_b.as_str(), b"bbb-changed\n".as_slice(), ""),
      (p_c.as_str(), b"ccc\n".as_slice(), ""),
    ];
    let (h_mod_b, _) = held.commit((base, NULL_NODE), &mod_b, "long-mod-b");
    assert_parity(
      ">64B shared prefix mid-line diff",
      &held,
      &empty,
      (base, h_mod_b),
      2,
    );

    // 2. Flag-only diff on >64B line (`"" -> "x"` and `"" -> "l"`).
    let flag_x = vec![
      (p_a.as_str(), b"aaa\n".as_slice(), ""),
      (p_b.as_str(), b"bbb\n".as_slice(), "x"),
      (p_c.as_str(), b"ccc\n".as_slice(), ""),
    ];
    let (h_flag_x, _) = held.commit((base, NULL_NODE), &flag_x, "long-flag-x");
    let g_x = assert_parity(">64B flag-only x diff", &held, &empty, (base, h_flag_x), 2);
    assert_eq!(g_x.mode(&p_b), Some(0o755));

    // 3. Last-nibble hash diff on >64B line (bytes identical through hex nibble 39, differ at nibble 40).
    let base_hex = "a".repeat(40);
    let diff_last_nibble_hex = format!("{}b", "a".repeat(39));
    let mut raw_base = Vec::new();
    raw_base.extend_from_slice(&mf_line(p_a.as_bytes(), &base_hex, ""));
    raw_base.extend_from_slice(&mf_line(p_b.as_bytes(), &base_hex, ""));
    let mut raw_head = Vec::new();
    raw_head.extend_from_slice(&mf_line(p_a.as_bytes(), &base_hex, ""));
    raw_head.extend_from_slice(&mf_line(p_b.as_bytes(), &diff_last_nibble_hex, ""));
    let (cs_nb, _) = held.commit_raw_manifest(NULL_NODE, raw_base, "nibble-base");
    let (cs_nh, _) = held.commit_raw_manifest(cs_nb, raw_head, "nibble-head");
    let mut t_diff = super::Trees::new(&empty, &held);
    let mut adm_d = Admission::new(u64::MAX);
    let (b_root, h_root) = t_diff
      .lay_out_diff(&cs_nb, &cs_nh, &mut adm_d)
      .expect("last-nibble lay_out_diff");
    assert_ne!(
      b_root,
      Some(h_root),
      "last-nibble difference must produce distinct roots"
    );
    assert_eq!(
      t_diff.entries_touched, 2,
      "only the 1 modified entry touched"
    );
  }

  /// W12-A1a R1 (v)+(vi): ASCII sandwich (`a/b-file` < `a/b.txt` < `a/b/c.txt` < `a/b0`) with
  /// unchanged files before and after diff, plus non-UTF8 manifest paths.
  #[test]
  fn tree_diff_ascii_sandwich_and_non_utf8_paths() {
    let mut held = MemHeld::default();
    let empty = Verified::default();
    let base_files: Vec<(&str, &[u8], &str)> = vec![
      ("a/a_before.txt", b"before\n", ""),
      ("a/b-file", b"dash\n", ""),
      ("a/b.txt", b"dot\n", ""),
      ("a/b/c.txt", b"inside-c\n", ""),
      ("a/b/keep.txt", b"inside-keep\n", ""),
      ("a/b0", b"zero\n", ""),
      ("a/z_after.txt", b"after\n", ""),
    ];
    let (base, _) = held.commit((NULL_NODE, NULL_NODE), &base_files, "sandwich-base");

    // Partial delete inside `a/b/` surrounded by `a/b-file`, `a/b.txt`, and `a/b0`.
    let mut del_c = base_files.clone();
    del_c.retain(|(p, ..)| *p != "a/b/c.txt");
    let (h_del_c, _) = held.commit((base, NULL_NODE), &del_c, "sandwich-del-c");
    assert_parity("sandwich partial-del", &held, &empty, (base, h_del_c), 1);

    // Full removal of `a/b/` while `a/b-file`, `a/b.txt`, and `a/b0` stay untouched!
    let mut del_dir = base_files.clone();
    del_dir.retain(|(p, ..)| !p.starts_with("a/b/"));
    let (h_del_dir, _) = held.commit((base, NULL_NODE), &del_dir, "sandwich-rmdir");
    assert_parity("sandwich full-rmdir", &held, &empty, (base, h_del_dir), 2);

    // Re-creation of `a/b/c.txt` while `a/b-file`, `a/b.txt`, and `a/b0` surround it.
    assert_parity("sandwich mkdir", &held, &empty, (h_del_dir, h_del_c), 1);

    // Edit `a/b-file` and `a/b0` while `a/b/*` stays unchanged between them.
    let edit_flanks: Vec<(&str, &[u8], &str)> = base_files
      .iter()
      .map(|&(p, b, f)| match p {
        "a/b-file" => (p, b"dash-2\n".as_slice(), f),
        "a/b0" => (p, b"zero-2\n".as_slice(), f),
        _ => (p, b, f),
      })
      .collect();
    let (h_flanks, _) = held.commit((base, NULL_NODE), &edit_flanks, "sandwich-flanks");
    assert_parity("sandwich edit flanks", &held, &empty, (base, h_flanks), 4);

    // Valid non-ASCII UTF-8 paths stay on the O(Delta) fast path (`entries_touched <= 2`).
    let utf8_base = held.commit_bytes(
      (NULL_NODE, NULL_NODE),
      &[
        ("dir/café/keep.txt".as_bytes(), b"keep\n", b""),
        ("dir/café/old.txt".as_bytes(), b"old\n", b""),
      ],
      "utf8-base",
    );
    let utf8_head = held.commit_bytes(
      (utf8_base, NULL_NODE),
      &[
        ("dir/café/keep.txt".as_bytes(), b"keep\n", b""),
        ("dir/café/new.txt".as_bytes(), b"new\n", b""),
      ],
      "utf8-head",
    );
    assert_parity(
      "valid non-ASCII UTF-8",
      &held,
      &empty,
      (utf8_base, utf8_head),
      2,
    );

    // Invalid non-UTF8 paths fall back cleanly to full layout and match `tree::work` refusal.
    let non_utf8_base = held.commit_bytes(
      (NULL_NODE, NULL_NODE),
      &[
        (b"dir/\xff/keep.bin", b"keep\n", b""),
        (b"dir/\xff/old\xfe.bin", b"old\n", b""),
      ],
      "non-utf8-base",
    );
    let non_utf8_head = held.commit_bytes(
      (non_utf8_base, NULL_NODE),
      &[
        (b"dir/\xff/keep.bin", b"keep\n", b""),
        (b"dir/\xff/new\xfd.bin", b"new\n", b""),
      ],
      "non-utf8-head",
    );
    let moved_non_utf8 = Move {
      name: TEST_NAME,
      base_version: 0,
      base: Some(&non_utf8_base),
      head: &non_utf8_head,
    };
    let full_non_utf8 = work(
      &moved_non_utf8,
      &Green::new(),
      (&empty, &held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    );
    let (diff_non_utf8, _) = run_begin_work(&moved_non_utf8, &Green::new(), &empty, &held);
    assert_eq!(
      diff_non_utf8, full_non_utf8,
      "invalid non-UTF8 refusal must match full layout"
    );
  }

  /// W12-A1a R2 P2 Blocker #3 + P4 #1 red-first oracle parity test:
  /// (1) file-vs-dir collisions with ASCII sandwich (`a/b`, `a/b-file` -> `a/b`, `a/b-file`, `a/b/c.txt`)
  ///     and reverse (`a/b/keep.txt` -> `a/b`, `a/b/keep.txt`) must match full `tree::work`'s exact
  ///     `WorkRefused::Push(PushRefused::DuplicateName { path: "a/b" })`;
  /// (2) unchanged non-UTF8 sibling inside a modified directory must match full `tree::work`'s
  ///     exact `WorkRefused::Push(PushRefused::NameNotHeld)`;
  /// (3) `!manifest_terminated(&head_bytes)` when `base` has a line fault must report `base`'s
  ///     fault first, matching `tree::work`.
  #[test]
  fn tree_diff_file_vs_dir_collision_and_boundary_parity() {
    use super::{LayoutRefusal, PushRefused};
    use crate::manifest;
    let mut held = MemHeld::default();
    let empty = Verified::default();

    // Case 1: existing file `a/b` + ASCII sibling `a/b-file`, head adds `a/b/c.txt`.
    let base1_files: [(&str, &[u8], &str); 2] = [("a/b", b"f\n", ""), ("a/b-file", b"dash\n", "")];
    let head1_files: [(&str, &[u8], &str); 3] = [
      ("a/b", b"f\n", ""),
      ("a/b-file", b"dash\n", ""),
      ("a/b/c.txt", b"c\n", ""),
    ];
    let (b1, _) = held.commit((NULL_NODE, NULL_NODE), &base1_files, "b1");
    let (h1, _) = held.commit((b1, NULL_NODE), &head1_files, "h1");
    let moved1 = Move {
      name: TEST_NAME,
      base_version: 0,
      base: Some(&b1),
      head: &h1,
    };
    let green1 = Green::new();
    let full1 = work(
      &moved1,
      &green1,
      (&empty, &held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    );
    assert_eq!(
      full1,
      Err(WorkRefused::Push(PushRefused::DuplicateName {
        path: "a/b".to_owned()
      })),
      "non-vacuity: full work refuses DuplicateName(a/b) for file+dir"
    );
    assert_parity("file-vs-dir add child", &held, &empty, (b1, h1), u64::MAX);

    // Case 2: existing dir `a/b/keep.txt`, head adds file `a/b`.
    let base2_files: [(&str, &[u8], &str); 1] = [("a/b/keep.txt", b"k\n", "")];
    let head2_files: [(&str, &[u8], &str); 2] = [("a/b", b"f\n", ""), ("a/b/keep.txt", b"k\n", "")];
    let (b2, _) = held.commit((NULL_NODE, NULL_NODE), &base2_files, "b2");
    let (h2, _) = held.commit((b2, NULL_NODE), &head2_files, "h2");
    let moved2 = Move {
      name: TEST_NAME,
      base_version: 0,
      base: Some(&b2),
      head: &h2,
    };
    let full2 = work(
      &moved2,
      &Green::new(),
      (&empty, &held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    );
    assert_eq!(
      full2,
      Err(WorkRefused::Push(PushRefused::DuplicateName {
        path: "a/b".to_owned()
      })),
      "non-vacuity: full work refuses DuplicateName(a/b) for dir+file"
    );
    assert_parity("dir-vs-file add file", &held, &empty, (b2, h2), u64::MAX);

    // Case 3: unchanged non-UTF8 sibling in a modified directory via public `begin_work`.
    let sib_base = held.commit_bytes(
      (NULL_NODE, NULL_NODE),
      &[
        (b"dir/a.txt", b"v1\n", b""),
        (b"dir/keep_\xff.bin", b"k\n", b""),
      ],
      "sib-base",
    );
    let sib_head = held.commit_bytes(
      (sib_base, NULL_NODE),
      &[
        (b"dir/a.txt", b"v2\n", b""),
        (b"dir/keep_\xff.bin", b"k\n", b""),
      ],
      "sib-head",
    );
    let moved_sib = Move {
      name: TEST_NAME,
      base_version: 0,
      base: Some(&sib_base),
      head: &sib_head,
    };
    let full_sib = work(
      &moved_sib,
      &Green::new(),
      (&empty, &held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    );
    let (diff_sib, _) = run_begin_work(&moved_sib, &Green::new(), &empty, &held);
    assert_eq!(
      full_sib,
      Err(WorkRefused::Push(PushRefused::NameNotHeld {
        path: b"dir/keep_\xff.bin".to_vec(),
      })),
      "non-vacuity: full work refuses NameNotHeld on unchanged non-UTF8 sibling"
    );
    assert_eq!(
      diff_sib, full_sib,
      "begin_work must match full work on unchanged non-UTF8 sibling in modified dir"
    );

    // Case 4 (P4 #1): malformed `base` line + unterminated `head` must report `base` fault first.
    let bad_base = mf_line(b"a.txt", &"Z".repeat(40), "");
    let mut unterm_head = mf_line(b"a.txt", &"1".repeat(40), "");
    unterm_head.pop();
    let (cs_bb, mf_bb) = held.commit_raw_manifest(NULL_NODE, bad_base, "bad-base-p4");
    let (cs_uh, _) = held.commit_raw_manifest(cs_bb, unterm_head, "unterm-head-p4");
    let moved_p4 = Move {
      name: TEST_NAME,
      base_version: 0,
      base: Some(&cs_bb),
      head: &cs_uh,
    };
    let full_p4 = work(
      &moved_p4,
      &Green::new(),
      (&empty, &held),
      TEST_WORK_ROOM,
      &mut Admission::new(u64::MAX),
    );
    let (diff_p4, _) = run_begin_work(&moved_p4, &Green::new(), &empty, &held);
    assert_eq!(
      full_p4,
      Err(WorkRefused::Layout(LayoutRefusal::Manifest {
        node: mf_bb,
        fault: manifest::Refusal::Line { line: 0 },
      }))
    );
    assert_eq!(
      diff_p4, full_p4,
      "begin_work must report base manifest fault before head Unterminated"
    );
  }
}
