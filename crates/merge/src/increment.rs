//! The whole-volume deriver (§4.16 "Composition at seal", "Declared operations"). The content
//! deriver ([`crate::derive`]) composes one path's declared content; this module composes a work
//! volume's whole journal — content and the namespace operations create, unlink and rename — into
//! one [`OpsDoc`], the increment's declared operations whose BLAKE3 is half its identity.
//!
//! Replay tracks entities. Each file present in the work volume is an entity that carries its
//! origin (a base path, or nothing when it was created this increment), its base content length,
//! and the content operations declared against it; a create makes a new entity, an unlink kills
//! one, a rename moves one to another path, and content operations accumulate on whichever entity
//! is at the path. Composition follows §4.16:
//!
//! - A create then an unlink of a new file cancels — nothing is declared.
//! - A base file unlinked is one `Unlink`; a base file edited in place is its content net ops.
//! - A base path whose content was replaced (unlinked then recreated, or a create over it) is a
//!   delete of the base and the new content, with no create — the path existed at base.
//! - A new file that survives is one `Create` and its bytes as inserts.
//! - A base file renamed to a fresh path is one `Rename` (its source is the base path) plus its
//!   content; a base file renamed over another base file is one `Rename` that replaces the target.
//! - A new file renamed over a base file is the write-and-rename pattern: it composes to the base
//!   file's content being replaced (a delete and the new bytes), not a rename — the destination
//!   file simply has new content (§4.16).
//! - A base file written to and then removed, or replaced by renaming another base file onto it,
//!   while a hard link the base had to it still names its node, leaves the node to that link with
//!   the writes (A-669; A-646's decision, the heir takes the node as the work left it): the writes
//!   are declared at the link, where the node stands at seal and the seal reads them, beside the
//!   removal, and the engine makes the link the node's home with them. When only a link the work
//!   made still names the node, or the work made the file again at its name, the composition is
//!   owed: `Unsupported`, never the writes dropped. Until A-669 they were dropped, and the link
//!   kept the head's bytes.
//!
//! Composition is arithmetic on the declared operations, never a comparison of file states
//! (D-27's never-diff clause).
//!
//! The post-state layout. An op that adds content names its bytes by an offset into the
//! increment's post-state — the sealed work volume's final content. The post-state is the
//! surviving files' final contents concatenated in sorted final-path order; each occupies a
//! contiguous region, and an op's source offset is its offset within the file's final content plus
//! the region's base offset. Sorting makes the layout, and the identity, independent of the
//! journal's declaration order.
//!
//! Scope: content, create, unlink and rename of regular files, directory create and remove, and
//! the mode of a file or directory (`SetMode`), symbolic links (`Symlink`; the target is stored
//! in the path table), and extended attributes (`SetXattr`/`RemoveXattr`, composed against the
//! base value; the value is laid out in the post-state after the file content, the name in the
//! path table), and hard links (`Link`, composed like symlinks; the node a link names is a record
//! of the node table, the node at the target at the base or the one the increment makes there,
//! A-646). IPC creations (`Mknod`, A-26) carry canonical metadata without content; their
//! modes compose independently and a create/unlink cancels. Alias metadata declarations (`SetMode`,
//! `SetXattr`, `RemoveXattr`) through untouched base hard links (and xattr declarations through
//! non-promoted hard links) are typed refusals pending an inode-aware namespace journal. The
//! remaining edges — directory/symlink/IPC kind transitions at one path, cross-path xattr migration
//! across renames, symlink and IPC renames, writes through hard links to untouched base targets,
//! and the rare rename onto a base path already consumed this increment — are owed (GAPS §8f), each
//! a typed [`DeriveError`]. An operation a valid volume could not
//! have produced — content on a missing file, a create over an existing one, an unlink, rename or
//! rmdir of a missing one, a mkdir over an existing directory — is a typed [`DeriveError`] too,
//! never a panic. This module is pure: no I/O, no clock, no randomness.

use crate::derive::{ContentOp, compose_content_sized};
use crate::ops_doc::{NodeOrigin, NodeRef, Op, OpKind, OpsDoc};
use crate::pace::Ticks;
use std::collections::{BTreeMap, BTreeSet};

/// One declared operation, as the journal records it (§4.5). Content coordinates are current-file
/// at the moment the operation happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolumeOp {
  /// A `write` within a file: `[at, at + len)` replaced in place.
  Overwrite {
    /// The file.
    path: String,
    /// The offset.
    at: u64,
    /// The length.
    len: u64,
  },
  /// A `write` past the end: `len` bytes appended at `at` (the old end).
  Extend {
    /// The file.
    path: String,
    /// The old end.
    at: u64,
    /// The length.
    len: u64,
  },
  /// A `truncate` to `len`.
  Truncate {
    /// The file.
    path: String,
    /// The new length.
    len: u64,
  },
  /// An `edit`'s inserted bytes: `len` bytes inserted at `at`.
  Insert {
    /// The file.
    path: String,
    /// The offset.
    at: u64,
    /// The length.
    len: u64,
  },
  /// An `edit`'s deleted bytes: `[at, at + len)` removed.
  Delete {
    /// The file.
    path: String,
    /// The offset.
    at: u64,
    /// The length.
    len: u64,
  },
  /// A new, empty regular file created at `path`.
  Create {
    /// The file.
    path: String,
  },
  /// Create a FIFO or socket namespace inode, carrying metadata and no file contents.
  Mknod {
    /// The new name.
    path: String,
    /// The captured metadata; replay never consults a clock or live endpoint.
    node: crate::special::SpecialNode,
    /// Initial permission bits, composed in the independent mode dimension.
    mode: u32,
  },
  /// The name `path` removed.
  Unlink {
    /// The file.
    path: String,
  },
  /// The file at `from` renamed to `to` (replacing whatever was at `to`).
  Rename {
    /// The source name.
    from: String,
    /// The destination name.
    to: String,
  },
  /// A new, empty directory created at `path`.
  Mkdir {
    /// The directory.
    path: String,
  },
  /// The empty directory `path` removed.
  Rmdir {
    /// The directory.
    path: String,
  },
  /// The mode of a file or directory set to `mode`.
  SetMode {
    /// The path.
    path: String,
    /// The new mode.
    mode: u32,
  },
  /// A symbolic link created at `path` pointing at `target`.
  Symlink {
    /// The link's path.
    path: String,
    /// The link's target (an opaque byte string).
    target: String,
  },
  /// An extended attribute `name` on `path` set to `value`.
  SetXattr {
    /// The path.
    path: String,
    /// The attribute name.
    name: String,
    /// The attribute value (opaque bytes).
    value: Vec<u8>,
  },
  /// The extended attribute `name` removed from `path`.
  RemoveXattr {
    /// The path.
    path: String,
    /// The attribute name.
    name: String,
  },
  /// A hard link created at `path` to the existing file `target` (sharing its content).
  Link {
    /// The new name.
    path: String,
    /// The existing file it links to.
    target: String,
  },
  /// A path's tree at a committed version copied to another path by reference (A-586; A-626 part 4; Subversion's copy
  /// with history): `from`'s tree as version `version` of the green held it, at `to`, replacing what `to` holds when
  /// `replace` (A-626's `REPLACE`). What the work does in `to`'s tree after it composes against what it brings.
  Copy {
    /// The copied tree's root.
    from: String,
    /// Where it is copied to.
    to: String,
    /// The green's version it is copied from.
    version: u64,
    /// Whether it replaces what `to` holds.
    replace: bool,
  },
}

impl VolumeOp {
  /// The bytes this operation holds in memory: its own size and the heap its strings and value use. What a work
  /// volume's journal is charged per operation (a work is charged for what it keeps, §4.2).
  pub fn footprint(&self) -> u64 {
    let heap = match self {
      VolumeOp::Overwrite { path, .. }
      | VolumeOp::Extend { path, .. }
      | VolumeOp::Truncate { path, .. }
      | VolumeOp::Insert { path, .. }
      | VolumeOp::Delete { path, .. }
      | VolumeOp::Create { path }
      | VolumeOp::Mknod { path, .. }
      | VolumeOp::Unlink { path }
      | VolumeOp::Mkdir { path }
      | VolumeOp::Rmdir { path }
      | VolumeOp::SetMode { path, .. } => path.len(),
      VolumeOp::Rename { from, to } | VolumeOp::Copy { from, to, .. } => {
        from.len().saturating_add(to.len())
      }
      VolumeOp::Symlink { path, target } | VolumeOp::Link { path, target } => {
        path.len().saturating_add(target.len())
      }
      VolumeOp::SetXattr { path, name, value } => path
        .len()
        .saturating_add(name.len())
        .saturating_add(value.len()),
      VolumeOp::RemoveXattr { path, name } => path.len().saturating_add(name.len()),
    };
    u64::try_from(size_of::<VolumeOp>().saturating_add(heap)).unwrap_or(u64::MAX)
  }
}

impl VolumeOp {
  /// The path-free content operation, or `None` for a namespace operation.
  fn content(&self) -> Option<ContentOp> {
    match *self {
      VolumeOp::Overwrite { at, len, .. } => Some(ContentOp::Overwrite { at, len }),
      VolumeOp::Extend { at, len, .. } => Some(ContentOp::Extend { at, len }),
      VolumeOp::Truncate { len, .. } => Some(ContentOp::Truncate { len }),
      VolumeOp::Insert { at, len, .. } => Some(ContentOp::Insert { at, len }),
      VolumeOp::Delete { at, len, .. } => Some(ContentOp::Delete { at, len }),
      VolumeOp::Create { .. }
      | VolumeOp::Unlink { .. }
      | VolumeOp::Rename { .. }
      | VolumeOp::Mkdir { .. }
      | VolumeOp::Rmdir { .. }
      | VolumeOp::SetMode { .. }
      | VolumeOp::Symlink { .. }
      | VolumeOp::SetXattr { .. }
      | VolumeOp::RemoveXattr { .. }
      | VolumeOp::Link { .. }
      | VolumeOp::Mknod { .. }
      | VolumeOp::Copy { .. } => None,
    }
  }

  /// Every path this operation names: its path, a rename's two ends, and a hard link's target. A
  /// symlink's target is a string the link holds, not a path the composition looks up, so it is not
  /// named. What the deriver reads of a base is exactly these paths' entries (and the hard links
  /// aimed at them), so a base restricted to them composes the same document ([`compose_volume`]).
  pub fn names(&self) -> [Option<&str>; 2] {
    match self {
      VolumeOp::Overwrite { path, .. }
      | VolumeOp::Extend { path, .. }
      | VolumeOp::Truncate { path, .. }
      | VolumeOp::Insert { path, .. }
      | VolumeOp::Delete { path, .. }
      | VolumeOp::Create { path }
      | VolumeOp::Mknod { path, .. }
      | VolumeOp::Unlink { path }
      | VolumeOp::Mkdir { path }
      | VolumeOp::Rmdir { path }
      | VolumeOp::SetMode { path, .. }
      | VolumeOp::Symlink { path, .. }
      | VolumeOp::SetXattr { path, .. }
      | VolumeOp::RemoveXattr { path, .. } => [Some(path), None],
      VolumeOp::Rename { from, to } | VolumeOp::Copy { from, to, .. } => [Some(from), Some(to)],
      VolumeOp::Link { path, target } => [Some(path), Some(target)],
    }
  }

  /// The single file path a content, create or unlink operation targets (a rename has two, and a
  /// directory operation is not a file operation).
  fn single_path(&self) -> Option<&str> {
    match self {
      VolumeOp::Overwrite { path, .. }
      | VolumeOp::Extend { path, .. }
      | VolumeOp::Truncate { path, .. }
      | VolumeOp::Insert { path, .. }
      | VolumeOp::Delete { path, .. }
      | VolumeOp::Create { path }
      | VolumeOp::Unlink { path } => Some(path),
      VolumeOp::Rename { .. }
      | VolumeOp::Mkdir { .. }
      | VolumeOp::Rmdir { .. }
      | VolumeOp::SetMode { .. }
      | VolumeOp::Symlink { .. }
      | VolumeOp::SetXattr { .. }
      | VolumeOp::RemoveXattr { .. }
      | VolumeOp::Link { .. }
      | VolumeOp::Mknod { .. }
      | VolumeOp::Copy { .. } => None,
    }
  }
}

/// A refusal from the deriver: an operation a valid volume could not have produced, or one whose
/// composition is not yet implemented. Each names the offending path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeriveError {
  /// A content operation on a path with no file present.
  ContentOnMissing(String),
  /// A create on a path that already holds a file.
  CreateOverExisting(String),
  /// An unlink of a path with no file present.
  UnlinkMissing(String),
  /// A rename whose source path holds no file.
  RenameMissingSource(String),
  /// A namespace or metadata combination whose composition is owed: a consumed base rename target,
  /// a `B2a` surviving-link metadata split (or metadata on a renamed-away path), cross-path xattr
  /// migration, a `SetXattr` value shadowed by a later differing declaration at the same path
  /// (`last_declared` check in `seal_xattr_entry`), moving/removing a `NodeOrigin::Made` hard-link
  /// target (`made_target_moved`), writes on a dead linked base file with no surviving base heir or
  /// recreated at its own name (`heirs_of_writes` `made_again`), pre-copy operations targeting a
  /// copy's destination tree, or unlinking a special node still targeted by a hard link
  /// (`special.rs`).
  Unsupported(String),
  /// A `Mkdir` on a path that already holds a directory.
  MkdirOverExisting(String),
  /// An `Rmdir` of a path with no directory present.
  RmdirMissing(String),
  /// One path was used as both a file and a directory this increment (a file/directory transition
  /// at a path); its composition is owed.
  PathIsFileAndDirectory(String),
  /// A `SetMode` on a path with no file or directory present at seal.
  SetModeMissing(String),
  /// A `Symlink` on a path that already holds a symlink.
  SymlinkOverExisting(String),
  /// One path was used as conflicting kinds this increment (file, directory and/or symlink), a
  /// transition whose composition is owed.
  PathKindConflict(String),
  /// An xattr operation on a path with no file or directory present at seal.
  XattrMissing(String),
  /// A `Link` on a path that already holds a hard link.
  LinkOverExisting(String),
}

impl std::fmt::Display for DeriveError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::ContentOnMissing(path) => write!(f, "content operation on missing file {path}"),
      Self::CreateOverExisting(path) => write!(f, "create over existing file {path}"),
      Self::UnlinkMissing(path) => write!(f, "unlink of missing file {path}"),
      Self::RenameMissingSource(path) => write!(f, "rename of missing source {path}"),
      Self::Unsupported(path) => {
        write!(
          f,
          "a namespace combination on the reused base path {path} is not yet composed"
        )
      }
      Self::MkdirOverExisting(path) => write!(f, "mkdir over existing directory {path}"),
      Self::RmdirMissing(path) => write!(f, "rmdir of missing directory {path}"),
      Self::PathIsFileAndDirectory(path) => {
        write!(f, "path {path} is used as both a file and a directory")
      }
      Self::SetModeMissing(path) => write!(f, "set mode on missing path {path}"),
      Self::SymlinkOverExisting(path) => write!(f, "symlink over existing symlink {path}"),
      Self::PathKindConflict(path) => write!(f, "path {path} is used as conflicting kinds"),
      Self::XattrMissing(path) => write!(f, "xattr operation on missing path {path}"),
      Self::LinkOverExisting(path) => write!(f, "hard link over existing link {path}"),
    }
  }
}

impl std::error::Error for DeriveError {}

/// The base version's state the deriver composes against: the files present at base (with their
/// content lengths) and the directories present at base. A richer base (modes, xattrs, symlinks,
/// hard links) is the deriver's remaining metadata work (owed; GAPS §8f).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Base {
  /// The base files and their content lengths.
  pub files: Vec<(String, u64)>,
  /// The base IPC inodes, without endpoint state.
  pub specials: Vec<(String, crate::special::SpecialNode)>,
  /// The base directory paths.
  pub dirs: Vec<String>,
  /// The base mode of a path (file or directory), where known.
  pub modes: Vec<(String, u32)>,
  /// The base symlinks and their targets.
  pub symlinks: Vec<(String, String)>,
  /// The base extended attributes: `(path, name, value)`.
  pub xattrs: Vec<(String, String, Vec<u8>)>,
  /// The base hard links and their targets: `(path, target)`.
  pub hardlinks: Vec<(String, String)>,
}

impl Base {
  /// The restricted base of the paths `named` (`Green::base_for`), assembled from each path's own entries as
  /// `Green::path_base` gives them (A-247: a work's shard keeps the entries of the paths it touched, so it composes its
  /// increment without the green). In `base_for`'s order: each named path's entries in path order, then the hard links
  /// whose link or target is named, by link. `None` when a named path's entries are not in `per_path`: a base not
  /// known, never a smaller one.
  pub fn for_names(
    named: &std::collections::BTreeSet<&str>,
    per_path: &std::collections::BTreeMap<String, Base>,
  ) -> Option<Base> {
    let mut base = Base::of_files(Vec::new());
    let mut links: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for path in named {
      let entries = per_path.get(*path)?;
      base.files.extend(entries.files.iter().cloned());
      base.specials.extend(entries.specials.iter().cloned());
      base.dirs.extend(entries.dirs.iter().cloned());
      base.modes.extend(entries.modes.iter().cloned());
      base.symlinks.extend(entries.symlinks.iter().cloned());
      base.xattrs.extend(entries.xattrs.iter().cloned());
      for (link, target) in &entries.hardlinks {
        links.insert(link.as_str(), target.as_str());
      }
    }
    base.hardlinks = links
      .into_iter()
      .map(|(link, target)| (link.to_owned(), target.to_owned()))
      .collect();
    Some(base)
  }

  /// A base with the given files and no directories or recorded modes (the common file-only case).
  pub fn of_files(files: Vec<(String, u64)>) -> Base {
    Base {
      files,
      specials: Vec::new(),
      dirs: Vec::new(),
      modes: Vec::new(),
      symlinks: Vec::new(),
      xattrs: Vec::new(),
      hardlinks: Vec::new(),
    }
  }
}

/// The base's entries by path (A-752): what the deriver's lookups read, each O(log n), where a scan of the base's lists
/// made one operation's unit O(base). A path's first entry, as those scans found it.
struct BaseIndex<'b> {
  /// The base files' lengths.
  files: BTreeMap<&'b str, u64>,
  /// The base IPC nodes.
  specials: BTreeMap<&'b str, crate::special::SpecialNode>,
  /// The base directories.
  dirs: BTreeSet<&'b str>,
  /// The base modes.
  modes: BTreeMap<&'b str, u32>,
  /// The base symlinks' targets.
  symlinks: BTreeMap<&'b str, &'b str>,
  /// The base xattrs' values, by path then name.
  xattrs: BTreeMap<&'b str, BTreeMap<&'b str, &'b [u8]>>,
  /// The base hard links' targets.
  hardlinks: BTreeMap<&'b str, &'b str>,
  /// The paths a base hard link targets.
  link_targets: BTreeSet<&'b str>,
}

impl<'b> BaseIndex<'b> {
  /// `base` indexed, an entry a unit.
  async fn of(base: &'b Base, pace: &Ticks) -> BaseIndex<'b> {
    let mut index = BaseIndex {
      files: BTreeMap::new(),
      specials: BTreeMap::new(),
      dirs: BTreeSet::new(),
      modes: BTreeMap::new(),
      symlinks: BTreeMap::new(),
      xattrs: BTreeMap::new(),
      hardlinks: BTreeMap::new(),
      link_targets: BTreeSet::new(),
    };
    index.paths(base, pace).await;
    index.links(base, pace).await;
    index
  }

  /// The base's files, IPC nodes, directories and modes indexed, an entry a unit.
  async fn paths(&mut self, base: &'b Base, pace: &Ticks) {
    for (path, len) in &base.files {
      pace.tick().await;
      self.files.entry(path.as_str()).or_insert(*len);
    }
    for (path, node) in &base.specials {
      pace.tick().await;
      self.specials.entry(path.as_str()).or_insert(*node);
    }
    for dir in &base.dirs {
      pace.tick().await;
      self.dirs.insert(dir.as_str());
    }
    for (path, mode) in &base.modes {
      pace.tick().await;
      self.modes.entry(path.as_str()).or_insert(*mode);
    }
  }

  /// The base's symlinks, xattrs and hard links indexed, an entry a unit.
  async fn links(&mut self, base: &'b Base, pace: &Ticks) {
    for (path, target) in &base.symlinks {
      pace.tick().await;
      self
        .symlinks
        .entry(path.as_str())
        .or_insert(target.as_str());
    }
    for (path, name, value) in &base.xattrs {
      pace.tick().await;
      self
        .xattrs
        .entry(path.as_str())
        .or_default()
        .entry(name.as_str())
        .or_insert(value.as_slice());
    }
    for (link, target) in &base.hardlinks {
      pace.tick().await;
      self
        .hardlinks
        .entry(link.as_str())
        .or_insert(target.as_str());
    }
    for &target in self.hardlinks.values() {
      pace.tick().await;
      self.link_targets.insert(target);
    }
  }

  /// The base hard link target of `path`, if the base has a hard link there.
  fn hardlink_target(&self, path: &str) -> Option<&'b str> {
    self.hardlinks.get(path).copied()
  }

  /// The base value of the xattr `name` on `path`, if the base recorded one.
  fn xattr(&self, path: &str, name: &str) -> Option<&'b [u8]> {
    self.xattrs.get(path)?.get(name).copied()
  }

  /// The base symlink target of `path`, if the base has a symlink there.
  fn symlink_target(&self, path: &str) -> Option<&'b str> {
    self.symlinks.get(path).copied()
  }

  /// The base mode of `path`, if the base recorded one.
  fn mode_of(&self, path: &str) -> Option<u32> {
    self.modes.get(path).copied()
  }

  /// The base IPC node of `path`, if the base holds one.
  fn special(&self, path: &str) -> Option<crate::special::SpecialNode> {
    self.specials.get(path).copied()
  }

  /// Whether `base` records any mode or extended attribute on `path` (`A-947` Round-29 `R28-M3`).
  fn has_metadata(&self, path: &str) -> bool {
    self.modes.contains_key(path) || self.xattrs.contains_key(path)
  }
}

/// One file tracked during replay.
#[derive(Clone)]
struct Entity {
  /// The base path this file came from, or `None` when created this increment.
  origin: Option<String>,
  /// The base content length (0 when created).
  base_len: u64,
  /// The content operations declared against it, in current-file coordinates.
  content: Vec<ContentOp>,
  /// Whether it is still present at seal.
  live: bool,
  /// Its current path.
  final_path: String,
  /// Whether it was killed by a rename over it (so no `Unlink` is emitted — the rename replaces
  /// it).
  clobbered: bool,
  /// Whether this dead base entity must still emit `OpKind::Unlink` even when a freshly created
  /// file now occupies its path (required when a surviving hard link still names this old inode,
  /// `A-947` Round 25 `R24-P2` `B2a`).
  must_unlink: bool,
}

/// A replay's entities with the indexes its operations look them up by (A-752): the live entity at each path, the base
/// paths any entity came from, the base file at its own path that an unlink left (a recreate's target), and the base's
/// file lengths. Each operation looks up what it touches in O(log n), where a scan of every entity and every base file
/// made a push of n files cost O(n^2): a flat 3,500-file push composed in 127 ms, 7,000 in 458 ms (debug, Mac Studio,
/// 2026-11-20), past a shard's step.
struct Entities<'b> {
  /// The entities, in the order the replay made them (what the seal emits by).
  list: Vec<Entity>,
  /// The live entity at each path: at most one, since a create refuses over one and a rename clobbers its destination.
  live: std::collections::BTreeMap<String, usize>,
  /// Every base path an entity came from (a base file materialized, or re-rooted by a rename over it).
  origins: std::collections::BTreeSet<String>,
  /// Index of the most recent entity originating from each base path (O(log n) lookup for
  /// hardlink writes and consumed-base recreations, `A-752`, `A-947` Round-26 `R25-P1`/`R25-P4`).
  by_origin: std::collections::BTreeMap<String, usize>,
  /// The base file an unlink left at its own path, neither recreated nor clobbered: at most one a path.
  unlinked: std::collections::BTreeMap<String, usize>,
  /// The base's file lengths by path.
  base: &'b BTreeMap<&'b str, u64>,
}

impl<'b> Entities<'b> {
  /// None yet, over `base`.
  fn over(base: &'b BTreeMap<&'b str, u64>) -> Entities<'b> {
    Entities {
      list: Vec::new(),
      live: BTreeMap::new(),
      origins: BTreeSet::new(),
      by_origin: BTreeMap::new(),
      unlinked: BTreeMap::new(),
      base,
    }
  }

  /// The index of the live entity at `path`, if any.
  fn live_index(&self, path: &str) -> Option<usize> {
    self.live.get(path).copied()
  }

  /// The index of the most recent entity whose base origin is `origin`, if any.
  fn origin_index(&self, origin: &str) -> Option<usize> {
    self.by_origin.get(origin).copied()
  }

  /// The base content length of `path`, if it existed at base.
  fn base_len_of(&self, path: &str) -> Option<u64> {
    self.base.get(path).copied()
  }

  /// Whether `path`'s base file has already been materialized into an entity (so it cannot be materialized again).
  fn consumed(&self, path: &str) -> bool {
    self.origins.contains(path)
  }

  /// Adds `entity`, indexed; its index.
  fn push(&mut self, entity: Entity) -> usize {
    let index = self.list.len();
    if entity.live {
      self.live.insert(entity.final_path.clone(), index);
    }
    if let Some(origin) = &entity.origin {
      self.origins.insert(origin.clone());
      self.by_origin.insert(origin.clone(), index);
    }
    self.list.push(entity);
    index
  }

  /// Revives dead entity `index` as the live file at `path`, optionally appending `content`
  /// (`A-947` Round-26 `R25-P1`: content writes through a journal-made hardlink; Round-27
  /// `R26-M3`/`R26-M4`: unlink-relink via surviving alias and metadata on `LinkFromSurvivor`).
  fn revive_at(
    &mut self,
    index: usize,
    path: &str,
    content: Option<ContentOp>,
  ) -> Result<(), DeriveError> {
    let entity = self
      .list
      .get_mut(index)
      .ok_or_else(|| DeriveError::ContentOnMissing(path.to_owned()))?;
    if let Some(origin) = entity.origin.as_deref()
      && self.unlinked.get(origin) == Some(&index)
    {
      self.unlinked.remove(origin);
    }
    entity.live = true;
    entity.clobbered = false;
    entity.must_unlink = false;
    entity.final_path = path.to_owned();
    if let Some(op) = content {
      entity.content.push(op);
    }
    self.live.insert(path.to_owned(), index);
    Ok(())
  }

  /// Marks the entity at `index` unlinked: not live, and a recreate's target where it is a base file at its own path.
  fn unlink(&mut self, index: usize) {
    let Some(entity) = self.list.get_mut(index) else {
      return;
    };
    entity.live = false;
    if self.live.get(&entity.final_path) == Some(&index) {
      self.live.remove(&entity.final_path);
    }
    if !entity.clobbered && entity.origin.as_deref() == Some(entity.final_path.as_str()) {
      self.unlinked.insert(entity.final_path.clone(), index);
    }
  }

  /// Marks the entity at `index` clobbered (killed by a rename over it, or superseded by a recreate): not live, and no
  /// longer a recreate's target.
  fn clobber(&mut self, index: usize) {
    let Some(entity) = self.list.get_mut(index) else {
      return;
    };
    entity.live = false;
    entity.clobbered = true;
    entity.must_unlink = false;
    if self.live.get(&entity.final_path) == Some(&index) {
      self.live.remove(&entity.final_path);
    }
    if self.unlinked.get(&entity.final_path) == Some(&index) {
      self.unlinked.remove(&entity.final_path);
    }
  }

  /// Marks a zero-link dead base entity at `index` superseded by a recreated or re-rooted entity
  /// taking over its base origin, clearing its dead writes so [`heirs_of_writes`] never refuses a
  /// subsequent `Link` to the recreated path (`A-947` Round-32 `R31-S2`).
  fn supersede(&mut self, index: usize) {
    self.clobber(index);
    if let Some(entity) = self.list.get_mut(index) {
      entity.content.clear();
    }
  }

  /// Moves the live entity at `index` to `to`.
  fn move_to(&mut self, index: usize, to: &str) {
    let Some(entity) = self.list.get_mut(index) else {
      return;
    };
    if self.live.get(&entity.final_path) == Some(&index) {
      self.live.remove(&entity.final_path);
    }
    entity.final_path = to.to_owned();
    if entity.live {
      self.live.insert(to.to_owned(), index);
    }
  }

  /// Re-roots the entity at `index` at the base file `to` (a new file renamed over it, module docs of `apply_rename`).
  fn reroot(&mut self, index: usize, to: &str, base_len: u64) {
    let Some(entity) = self.list.get_mut(index) else {
      return;
    };
    entity.origin = Some(to.to_owned());
    entity.base_len = base_len;
    entity.content.insert(0, ContentOp::Truncate { len: 0 });
    self.origins.insert(to.to_owned());
    self.by_origin.insert(to.to_owned(), index);
  }
}

/// Materializes an untouched base file into a live entity and returns its index, or `None` when
/// `path` is not an untouched base file (not at base, or already consumed).
fn materialize_base(entities: &mut Entities<'_>, path: &str) -> Option<usize> {
  if entities.consumed(path) {
    return None;
  }
  let base_len = entities.base_len_of(path)?;
  Some(entities.push(Entity {
    origin: Some(path.to_owned()),
    base_len,
    content: Vec::new(),
    live: true,
    final_path: path.to_owned(),
    clobbered: false,
    must_unlink: false,
  }))
}

/// Applies one content operation to the live (or untouched base) entity at `path`.
fn apply_content(
  entities: &mut Entities<'_>,
  path: &str,
  content: ContentOp,
) -> Result<(), DeriveError> {
  let index = entities
    .live_index(path)
    .or_else(|| materialize_base(entities, path))
    .ok_or_else(|| DeriveError::ContentOnMissing(path.to_owned()))?;
  entities
    .list
    .get_mut(index)
    .ok_or_else(|| DeriveError::ContentOnMissing(path.to_owned()))?
    .content
    .push(content);
  Ok(())
}

/// Handles `Create(path)` over a base path that is not in `entities.unlinked`: refuses untouched
/// base files (`CreateOverExisting`), replaces a dead base entity in place when `!keep_separate`,
/// and otherwise pushes a fresh `origin: None` inode (marking any dead base entity `must_unlink`,
/// `A-947` Round-26 `R25-P4`/`R25-S1`, Round-29 `R28-M3`).
fn apply_create_base(
  entities: &mut Entities<'_>,
  path: &str,
  base_len: u64,
  keep_separate: bool,
) -> Result<(), DeriveError> {
  if !entities.consumed(path) {
    return Err(DeriveError::CreateOverExisting(path.to_owned()));
  }
  let dead_origin = entities
    .origin_index(path)
    .filter(|&idx| entities.list.get(idx).is_some_and(|entity| !entity.live));
  if let Some(orig_idx) = dead_origin {
    if !keep_separate {
      entities.supersede(orig_idx);
      entities.push(Entity {
        origin: Some(path.to_owned()),
        base_len,
        content: vec![ContentOp::Truncate { len: 0 }],
        live: true,
        final_path: path.to_owned(),
        clobbered: false,
        must_unlink: false,
      });
      return Ok(());
    }
    if let Some(dead) = entities.list.get_mut(orig_idx) {
      dead.must_unlink = true;
    }
  }
  entities.push(Entity {
    origin: None,
    base_len: 0,
    content: Vec::new(),
    live: true,
    final_path: path.to_owned(),
    clobbered: false,
    must_unlink: false,
  });
  Ok(())
}

/// A `Create`: refuses over a live or untouched-base file; recreates an in-place-unlinked base
/// file as a content replacement when `!keep_separate` (no surviving hard link and no base mode or
/// xattrs), or as a fresh `origin: None` inode beside the unlinked base entity when `keep_separate`
/// so `OpsDoc` emits `Unlink + Create` and `PathOrder::flush_replaced` drops old inode metadata
/// while preserving any surviving hard link (`A-947` Round 25 `R24-P2` `B2a`, Round 29 `R28-M3`);
/// handles consumed base paths via [`apply_create_base`] (`A-947` Round 26 `R25-P4`/`R25-S1`);
/// otherwise makes a fresh new file.
fn apply_create(
  entities: &mut Entities<'_>,
  path: &str,
  keep_separate: bool,
) -> Result<(), DeriveError> {
  if entities.live_index(path).is_some() {
    return Err(DeriveError::CreateOverExisting(path.to_owned()));
  }
  if let Some(unlinked) = entities.unlinked.get(path).copied() {
    if keep_separate {
      entities.unlinked.remove(path);
      if let Some(dead) = entities.list.get_mut(unlinked) {
        dead.must_unlink = true;
      }
      entities.push(Entity {
        origin: None,
        base_len: 0,
        content: Vec::new(),
        live: true,
        final_path: path.to_owned(),
        clobbered: false,
        must_unlink: false,
      });
      return Ok(());
    }
    let base_len = entities
      .list
      .get(unlinked)
      .map_or(0, |entity| entity.base_len);
    // The recreation supersedes the unlink: mark the dead entity superseded so seal emits no
    // stale `Unlink` and dead writes never trip `heirs_of_writes` on a later `Link`.
    entities.supersede(unlinked);
    entities.push(Entity {
      origin: Some(path.to_owned()),
      base_len,
      content: vec![ContentOp::Truncate { len: 0 }],
      live: true,
      final_path: path.to_owned(),
      clobbered: false,
      must_unlink: false,
    });
    return Ok(());
  }
  if let Some(base_len) = entities.base_len_of(path) {
    return apply_create_base(entities, path, base_len, keep_separate);
  }
  entities.push(Entity {
    origin: None,
    base_len: 0,
    content: Vec::new(),
    live: true,
    final_path: path.to_owned(),
    clobbered: false,
    must_unlink: false,
  });
  Ok(())
}

/// An `Unlink`: kills the live (or materialized-base) entity at `path`, returning its index. Its writes stay with it: a
/// hard link may still name its node, and then the seal declares them there ([`heirs_of_writes`], A-669). Until A-669
/// they were cleared here, and the green handed the link the head's bytes, so a write was lost with its file's name.
fn apply_unlink(entities: &mut Entities<'_>, path: &str) -> Result<usize, DeriveError> {
  let index = entities
    .live_index(path)
    .or_else(|| materialize_base(entities, path))
    .ok_or_else(|| DeriveError::UnlinkMissing(path.to_owned()))?;
  if entities.list.get(index).is_none() {
    return Err(DeriveError::UnlinkMissing(path.to_owned()));
  }
  entities.unlink(index);
  Ok(index)
}

/// Reconciles a rename overwriting `dst` against any dead base entity originally at `to`:
/// - When moving a fresh (`origin: None`) file onto a base path, either marks the dead base entity
///   `must_unlink` (`keep_separate`) so `PathOrder::flush_replaced` drops old base metadata and
///   surviving hard links keep their inode, or re-roots the fresh source onto `to`.
/// - When moving a non-fresh file onto `to`, clears any stale `must_unlink` on the dead base entity
///   because `OpKind::Rename(src -> to)` already replaces base `to` without a contradictory
///   `OpKind::Unlink(to)` (`A-947` Round-31 `R30-M1`).
fn reconcile_rename_dst_base(
  entities: &mut Entities<'_>,
  (source, dst, to): (usize, usize, &str),
  (moved_is_fresh, keep_separate): (bool, bool),
) -> Option<usize> {
  let dead_base = entities
    .base_len_of(to)
    .and_then(|_| entities.origin_index(to))
    .filter(|&idx| entities.list.get(idx).is_some_and(|entity| !entity.live));
  let Some(orig_idx) = dead_base else {
    return Some(dst);
  };
  if !moved_is_fresh {
    if let Some(dead) = entities.list.get_mut(orig_idx) {
      dead.must_unlink = false;
    }
    return Some(dst);
  }
  let base_len = entities.base_len_of(to).unwrap_or(0);
  if keep_separate {
    if let Some(dead) = entities.list.get_mut(orig_idx) {
      dead.must_unlink = true;
    }
  } else {
    entities.supersede(orig_idx);
    entities.reroot(source, to, base_len);
  }
  (dst != orig_idx).then_some(dst)
}

/// A `Rename`: moves the source entity to `to`, replacing whatever was there, and returns the
/// clobbered destination entity index if a base entity died without re-rooting.
fn apply_rename(
  entities: &mut Entities<'_>,
  from: &str,
  to: &str,
  keep_separate: bool,
) -> Result<Option<usize>, DeriveError> {
  if from == to {
    return Ok(None);
  }
  let source = entities
    .live_index(from)
    .or_else(|| materialize_base(entities, from))
    .ok_or_else(|| DeriveError::RenameMissingSource(from.to_owned()))?;
  let destination = resolve_rename_target(entities, to)?;
  let missing = || DeriveError::RenameMissingSource(from.to_owned());
  let mut clobbered_dst = None;
  if let Some(dst) = destination {
    if entities.list.get(dst).is_none() {
      return Err(missing());
    }
    entities.clobber(dst);
    let moved_is_fresh = entities
      .list
      .get(source)
      .ok_or_else(missing)?
      .origin
      .is_none();
    clobbered_dst =
      reconcile_rename_dst_base(entities, (source, dst, to), (moved_is_fresh, keep_separate));
  }
  if entities.list.get(source).is_none() {
    return Err(missing());
  }
  entities.move_to(source, to);
  Ok(clobbered_dst)
}

/// Resolves a rename's destination: a live entity there, or an untouched base file materialized
/// as the clobber target, or `None` when the path is free. A base path already consumed is a
/// typed refusal (owed).
fn resolve_rename_target(
  entities: &mut Entities<'_>,
  to: &str,
) -> Result<Option<usize>, DeriveError> {
  if let Some(index) = entities.live_index(to) {
    return Ok(Some(index));
  }
  if entities.base_len_of(to).is_some() {
    if entities.consumed(to) {
      return Err(DeriveError::Unsupported(to.to_owned()));
    }
    return Ok(materialize_base(entities, to));
  }
  Ok(None)
}

/// The directories present at seal: the base directories, with the journal's mkdir/rmdir applied,
/// and the root. (Validity — no mkdir over an existing directory, no rmdir of an absent one — is
/// checked by [`compose_directories`], which runs first.)
async fn present_directories(base: &Base, journal: &[VolumeOp], pace: &Ticks) -> BTreeSet<String> {
  let mut present: BTreeSet<String> = BTreeSet::new();
  for dir in &base.dirs {
    pace.tick().await;
    present.insert(dir.clone());
  }
  // The root, the empty path (the server keys a volume's `/` so), is always present: nothing makes or removes it, and
  // its mode and attributes compose as any directory's (A-618: a push's head is an attribute of the root, §4.17.1 "A
  // push is a work" item 3; and an agent's `chmod` or `setxattr` of a mount's root declares the same).
  present.insert(String::new());
  for op in journal {
    pace.tick().await;
    match op {
      VolumeOp::Mkdir { path } => {
        present.insert(path.clone());
      }
      VolumeOp::Rmdir { path } => {
        present.remove(path);
      }
      _ => {}
    }
  }
  present
}

/// Per-op metadata lifecycle event emitted by [`ReplayState`] and consumed by [`compose_modes`]
/// and [`compose_xattrs`] (`A-947` Round-27 `R26-M4`/`R26-M-S1`, Round-28 `R27-M1`–`R27-M3`).
enum MetaEvent {
  /// A `SetMode` on a live hard link redirected to its target entity's current path (never used
  /// for `SetXattr`/`RemoveXattr`, whose bytes `verbs.rs::declared_xattr` reads at the op's own
  /// path, `R27-M1`).
  ModeTarget(String),
  /// A `Create`, `Rename`, or `Mknod` replaced a base file or special while a surviving hard link
  /// kept its old inode alive (`B2a` split, `R26-M-S1`, `R35-M1`).
  B2aSplit,
  /// An `Unlink` destroyed a regular-file or special entity with no surviving base hard link
  /// (`origin: None`, renamed-in `origin: Some(other)`, journal-made special, or plain non-linked
  /// base file/special), clearing its mode/xattrs so dead metadata never leaks onto a revived base
  /// inode or fresh `Create`/`Mknod` (`R27-M3`, `R28-M2`, `R35-M1`).
  DeadUnlinked,
  /// An `Unlink` removed the last surviving hard link of an already-dead base file or special
  /// entity `origin`, so its stashed pre-unlink metadata dies with the inode (`R28-M2`, `R35-M1`).
  DeadLinkedBaseGone { origin: String },
  /// An `Unlink` killed a base file or special entity (`origin`) that still has a surviving hard
  /// link: stash its current metadata under `origin` for later revival, promotion, or split
  /// refusal, or move it straight onto `origin` when `promoted_to_origin` simultaneously promoted
  /// a self-link at `origin` (`R27-M2`, `R27-M3`, `R28-M4`, `R35-M1`).
  LinkedBaseUnlinked {
    origin: String,
    promoted_to_origin: bool,
  },
  /// A `Rename` clobbered a base entity (`origin`) that still has a surviving hard link: stash its
  /// pre-clobber metadata under `origin` (or move it straight onto `origin` when
  /// `promoted_to_origin`) before moving `from`'s metadata onto `to` (`R27-M2`, `R28-M4`, `R30-M5`).
  RenameClobberedLinkedBase {
    origin: String,
    promoted_to_origin: bool,
  },
  /// A `Link` revived dead base entity `origin` back at `origin` (`R26-M3`/`R27-M3`).
  Revive { origin: String },
  /// `promote_hardlink_to_entity` promoted hard link `to` into dead base entity `origin` before
  /// the triggering op at this index runs (`R27-M2`/`S3`).
  Promote { origin: String, to: String },
}

/// Mode tracked per path or stashed for a dead linked base entity.
#[derive(Clone, Copy)]
struct ModeEntry {
  mode: u32,
  explicit: bool,
}

/// Mode stashed for a dead linked base entity until revival, promotion, last-link unlink, or seal
/// (`A-947` Round-31 `R30-M5`).
struct StashedMode {
  entry: Option<ModeEntry>,
  split: bool,
}

/// Mutable state threaded through [`compose_modes`].
#[derive(Default)]
struct ModeState {
  final_mode: BTreeMap<String, ModeEntry>,
  moved: BTreeSet<String>,
  stashed: BTreeMap<String, StashedMode>,
}

impl ModeState {
  /// Removes and returns the effective mode at `path` (falling back to `base` if unmoved).
  fn take_mode(&mut self, base: &BaseIndex<'_>, path: &str) -> Option<ModeEntry> {
    self.final_mode.remove(path).or_else(|| {
      (!self.moved.contains(path))
        .then(|| base.mode_of(path))
        .flatten()
        .map(|mode| ModeEntry {
          mode,
          explicit: false,
        })
    })
  }

  /// Applies a synthetic hard-link promotion (`origin -> to`) before the triggering op runs.
  fn apply_promote(&mut self, base: &BaseIndex<'_>, origin: &str, to: &str) {
    let stash = self.stashed.remove(origin).map_or_else(
      || {
        (!self.moved.contains(origin))
          .then(|| base.mode_of(origin))
          .flatten()
          .map(|mode| ModeEntry {
            mode,
            explicit: false,
          })
      },
      |saved| saved.entry,
    );
    if origin != to {
      self.final_mode.remove(to);
      self.moved.insert(origin.to_owned());
      self.moved.insert(to.to_owned());
    }
    if let Some(entry) = stash {
      self.final_mode.insert(to.to_owned(), entry);
    }
  }

  /// Restores any stashed mode for dead base `origin` onto revived `path`.
  fn revive(&mut self, path: &str, origin: &str) {
    self.final_mode.remove(path);
    if let Some(StashedMode {
      entry: Some(entry), ..
    }) = self.stashed.remove(origin)
    {
      self.final_mode.insert(path.to_owned(), entry);
    }
  }

  /// Marks any stashed mode at `path` as belonging to a `B2a` split.
  fn mark_split(&mut self, path: &str) {
    if let Some(stash) = self.stashed.get_mut(path) {
      stash.split = true;
    }
  }
}

/// Seals one final `(path, ModeEntry)` into an optional `(path, mode)` emission.
fn seal_mode_entry(
  base: &BaseIndex<'_>,
  (path, entry): (String, ModeEntry),
  (survivors, renamed_away, present_dirs, recreated_base): (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
) -> Result<Option<(String, u32)>, DeriveError> {
  if !survivors.contains(&path) && !present_dirs.contains(&path) {
    if !entry.explicit {
      return Ok(None);
    }
    return Err(if renamed_away.contains(&path) {
      DeriveError::Unsupported(path)
    } else {
      DeriveError::SetModeMissing(path)
    });
  }
  if renamed_away.contains(&path) {
    return Err(DeriveError::Unsupported(path));
  }
  let base_mode = (!recreated_base.contains(&path))
    .then(|| base.mode_of(&path))
    .flatten();
  Ok((base_mode != Some(entry.mode)).then_some((path, entry.mode)))
}

/// Composes the `SetMode` operations into a mode per path (last one wins), emitting a `SetMode`
/// only where the mode differs from the base and the path is present at seal (a surviving file or
/// a present directory). A file's mode moves with its `Rename` and hard-link promotion, as POSIX
/// keeps it: a mode set before the rename, or a base file's own mode, is declared at the new path
/// (2026-11-20: keyed by its path alone, chmod then rename was refused and a renamed base file
/// lost its mode). A mode left on a renamed-away path or set before a `B2a` surviving-link split
/// is a typed `Unsupported` refusal; a mode on a path present nowhere is `SetModeMissing`.
async fn compose_modes(
  base: &BaseIndex<'_>,
  journal: &[VolumeOp],
  present: (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
  events: &BTreeMap<usize, MetaEvent>,
  pace: &Ticks,
) -> Result<Vec<(String, u32)>, DeriveError> {
  let (survivors, renamed_away, _, _) = present;
  let mut state = ModeState::default();
  for (op_idx, op) in journal.iter().enumerate() {
    pace.tick().await;
    step_mode_op(base, (op_idx, op), (survivors, events), &mut state);
  }
  for (origin, stash) in state.stashed {
    pace.tick().await;
    if let Some(entry) = stash.entry
      && entry.explicit
      && base.mode_of(&origin) != Some(entry.mode)
    {
      return Err(if stash.split || renamed_away.contains(&origin) {
        DeriveError::Unsupported(origin)
      } else {
        DeriveError::SetModeMissing(origin)
      });
    }
  }
  let mut emissions = Vec::new();
  for pair in state.final_mode {
    pace.tick().await;
    if let Some(emitted) = seal_mode_entry(base, pair, present)? {
      emissions.push(emitted);
    }
  }
  Ok(emissions)
}

/// Applies one `VolumeOp::Rename` to [`ModeState`].
fn step_mode_rename(
  base: &BaseIndex<'_>,
  (from, to): (&str, &str),
  event: Option<&MetaEvent>,
  state: &mut ModeState,
) {
  match event {
    Some(MetaEvent::RenameClobberedLinkedBase {
      origin,
      promoted_to_origin,
    }) => {
      let prev = state.take_mode(base, to);
      if *promoted_to_origin {
        state.final_mode.remove(origin);
        if let Some(entry) = prev {
          state.final_mode.insert(origin.clone(), entry);
        }
      } else {
        state.stashed.insert(
          origin.clone(),
          StashedMode {
            entry: prev,
            split: true,
          },
        );
      }
    }
    Some(MetaEvent::B2aSplit) => {
      if let Some(stash) = state.stashed.get_mut(to) {
        stash.split = true;
      }
    }
    _ => {}
  }
  let carried = state.take_mode(base, from);
  state.final_mode.remove(to);
  if let Some(entry) = carried {
    state.final_mode.insert(to.to_owned(), entry);
  }
  state.moved.insert(from.to_owned());
  state.moved.insert(to.to_owned());
}

/// Applies one `VolumeOp::Unlink` to [`ModeState`].
fn step_mode_unlink(
  base: &BaseIndex<'_>,
  path: &str,
  event: Option<&MetaEvent>,
  state: &mut ModeState,
) {
  match event {
    Some(MetaEvent::DeadUnlinked) => {
      state.final_mode.remove(path);
      state.moved.insert(path.to_owned());
    }
    Some(MetaEvent::DeadLinkedBaseGone { origin }) => {
      state.stashed.remove(origin);
    }
    Some(MetaEvent::LinkedBaseUnlinked {
      origin,
      promoted_to_origin,
    }) => {
      let prev = state.take_mode(base, path);
      if *promoted_to_origin {
        state.final_mode.remove(origin);
        if let Some(entry) = prev {
          state.final_mode.insert(origin.clone(), entry);
        }
      } else {
        state.stashed.insert(
          origin.clone(),
          StashedMode {
            entry: prev,
            split: false,
          },
        );
      }
      state.moved.insert(path.to_owned());
      state.moved.insert(origin.clone());
    }
    _ => {}
  }
}

/// Applies one `VolumeOp::Mknod` to [`ModeState`], marking any stashed linked-base special mode
/// on `B2aSplit` (`A-947` Round-36 `R35-M1`) and recording the created mode when `path` survives.
fn step_mode_mknod(
  (path, mode): (&str, u32),
  (survivors, event): (&BTreeSet<String>, Option<&MetaEvent>),
  state: &mut ModeState,
) {
  if matches!(event, Some(MetaEvent::B2aSplit)) {
    state.mark_split(path);
  }
  if survivors.contains(path) {
    state.final_mode.insert(
      path.to_owned(),
      ModeEntry {
        mode,
        explicit: true,
      },
    );
  }
}

/// Applies one journal operation to [`compose_modes`]'s per-path mode state (`A-947` Round-27
/// `R26-M4`/`R26-M-S1`, Round-28 `R27-M2`/`R27-M3`, Round-29 `R28-M2`/`R28-M4`, Round-31
/// `R30-M5`, Round-36 `R35-M1`).
fn step_mode_op(
  base: &BaseIndex<'_>,
  (op_idx, op): (usize, &VolumeOp),
  (survivors, events): (&BTreeSet<String>, &BTreeMap<usize, MetaEvent>),
  state: &mut ModeState,
) {
  let event = events.get(&op_idx);
  if let Some(MetaEvent::Promote { origin, to }) = event {
    state.apply_promote(base, origin, to);
  }
  match op {
    VolumeOp::SetMode { path, mode } => {
      let target = match event {
        Some(MetaEvent::ModeTarget(dst)) => dst.as_str(),
        _ => path.as_str(),
      };
      state.final_mode.insert(
        target.to_owned(),
        ModeEntry {
          mode: *mode,
          explicit: true,
        },
      );
    }
    VolumeOp::Mknod { path, mode, .. } => {
      step_mode_mknod((path, *mode), (survivors, event), state);
    }
    VolumeOp::Unlink { path } => step_mode_unlink(base, path, event, state),
    VolumeOp::Link { path, .. } => {
      if let Some(MetaEvent::Revive { origin }) = event {
        state.revive(path, origin);
      }
    }
    VolumeOp::Create { path } if matches!(event, Some(MetaEvent::B2aSplit)) => {
      state.mark_split(path);
    }
    VolumeOp::Rename { from, to } if from != to => {
      step_mode_rename(base, (from, to), event, state);
    }
    _ => {}
  }
}

/// An xattr the increment declares.
enum XattrEmission {
  /// Set the xattr `name` on the path to `value`.
  Set(String, String, Vec<u8>),
  /// Remove the xattr `name` from the path.
  Removed(String, String),
}

/// Per-path xattr map tracking `(declared_at_path, final_value)` so rename cycles returning an
/// inode to its declared path compose cleanly while cross-path xattr migration and pre-split `B2a`
/// xattrs refuse `DeriveError::Unsupported` (`A-947` Round-27 `R26-M5`/`R26-M-S1`).
type PathXattrs = BTreeMap<String, (String, Option<Vec<u8>>)>;

/// Xattr state stashed for a dead linked base entity (`A-947` Round-28 `R27-M2`/`R27-M3`, Round-31
/// `R30-M5`).
struct StashedXattrs {
  attrs: PathXattrs,
  has_base_xattrs: bool,
  split: bool,
}

/// Whether any stashed xattr entry on `origin` differs from `base`'s xattr state for `origin`
/// (`A-947` Round-31 `R30-M5`: cancelled `SetXattr + RemoveXattr` or no-op sets matching base are
/// unobservable and do not refuse).
fn stashed_xattrs_differ_from_base(base: &BaseIndex<'_>, origin: &str, attrs: &PathXattrs) -> bool {
  attrs
    .iter()
    .any(|(name, (_, final_value))| base.xattr(origin, name) != final_value.as_deref())
}

/// Records any explicit `RemoveXattr(path, name)` declared at `path` into `removed_before_clobber`
/// so a non-fresh `Rename(from -> path)` preserves base-path xattr removal under `A-618` without
/// attaching the removal to the moved inode (`A-947` Round-31 `R30-M4`).
fn record_removed_before_clobber(
  path: &str,
  attrs: &PathXattrs,
  removed: &mut BTreeMap<String, BTreeSet<String>>,
) {
  for (name, (declared_at, final_value)) in attrs {
    if declared_at == path && final_value.is_none() {
      removed
        .entry(path.to_owned())
        .or_default()
        .insert(name.clone());
    }
  }
}

/// Live metadata-bearing inode presence at a path during [`compose_xattrs`] (`A-947` Round-34
/// `R33-M3`, Round-35 `R34-M4`).
enum XattrOrigin {
  /// Path holds no live metadata-bearing entry (unlinked, removed, renamed away, symlink, or
  /// non-promoted hardlink).
  Absent,
  /// Path holds a freshly created inode (`Create`, brand-new `Mkdir`, brand-new/cross-kind
  /// `Mknod`, or a hardlink-split recreated base special) carrying zero base xattrs.
  Fresh,
  /// Path holds a same-type base special node recreated via `Unlink + Mknod` without a surviving
  /// hard link splitting it into `recreated_base`: POSIX starts the new inode with zero xattrs
  /// while `Green::commit_special` updates same-type specials in place, so any base xattr not
  /// re-set after the last `Mknod` seals as `OpKind::RemoveXattr` (`A-947` Round-35 `R34-M4`).
  RecreatedSpecial,
  /// Path holds a base-backed inode originally at `String`.
  Base(String),
}

/// Whether `base` holds a metadata-bearing entry at `path` (root directory, regular file,
/// directory, or IPC node — excluding symlinks and hard links).
fn base_has_meta(base: &BaseIndex<'_>, path: &str) -> bool {
  path.is_empty()
    || base.files.contains_key(path)
    || base.dirs.contains(path)
    || base.specials.contains_key(path)
}

/// Mutable state threaded through [`compose_xattrs`].
struct XattrReplay<'j> {
  state: BTreeMap<String, PathXattrs>,
  stashed: BTreeMap<String, StashedXattrs>,
  /// Live metadata-bearing inode presence and base origin at each touched path (`A-947` Round-32
  /// `R31-M2`, Round-34 `R33-M1`/`R33-M3`).
  origins: BTreeMap<String, XattrOrigin>,
  /// Path-level xattr removals declared at `path` before `path` was clobbered or unlinked,
  /// emitted at seal only when `path` survives non-recreated with `base.xattr(path, name).is_some()`
  /// and no final live entry in `state` overrides `(path, name)` (`A-947` Round-31 `R30-M4`,
  /// Round-32 `R31-S1`).
  removed_before_clobber: BTreeMap<String, BTreeSet<String>>,
  /// Last `VolumeOp::SetXattr` value declared in `journal` for `(path, name)`, mirroring
  /// `crates/server/src/verbs.rs::declared_xattr` so no emitted `OpKind::SetXattr` can ever pack
  /// missing or stale bytes (`A-947` Round-28 `R27-M1`).
  last_declared: BTreeMap<(&'j str, &'j str), &'j [u8]>,
}

impl XattrReplay<'_> {
  /// Live inode presence at `path`: `None` when absent or non-metadata-bearing, `Some(None)` when
  /// freshly created in this journal (including same-type recreated specials, whose absent base
  /// xattrs seal via [`emit_recreated_special_removals`]), or `Some(Some(orig))` when backed by
  /// base path `orig`.
  fn live_origin<'a>(&'a self, base: &BaseIndex<'_>, path: &'a str) -> Option<Option<&'a str>> {
    match self.origins.get(path) {
      Some(XattrOrigin::Absent) => None,
      Some(XattrOrigin::Fresh | XattrOrigin::RecreatedSpecial) => Some(None),
      Some(XattrOrigin::Base(orig)) => Some(Some(orig.as_str())),
      None => base_has_meta(base, path).then_some(Some(path)),
    }
  }

  /// Applies `RemoveXattr(path, name)`, dropping cancelled in-journal sets or pure no-op removals
  /// cleanly when `path` holds a live inode whose base origin and `path` both lacked `name` in
  /// `base` (`A-947` Round-32 `R31-M2`, Round-34 `R33-M3`). Missing or non-metadata-bearing paths
  /// still record the removal so sealing refuses `XattrMissing` / `Unsupported`.
  fn remove_xattr(&mut self, base: &BaseIndex<'_>, path: &str, name: &str) {
    let drop_without_tombstone = match self.live_origin(base, path) {
      None => false,
      Some(None) => true,
      Some(Some(orig)) => base.xattr(path, name).is_none() && base.xattr(orig, name).is_none(),
    };
    if drop_without_tombstone {
      if let Some(attrs) = self.state.get_mut(path) {
        attrs.remove(name);
        if attrs.is_empty() {
          self.state.remove(path);
        }
      }
      return;
    }
    self
      .state
      .entry(path.to_owned())
      .or_default()
      .insert(name.to_owned(), (path.to_owned(), None));
  }

  /// Applies a synthetic hard-link promotion (`origin -> to`) before the triggering op runs.
  fn apply_promote(
    &mut self,
    base: &BaseIndex<'_>,
    origin: &str,
    to: &str,
  ) -> Result<(), DeriveError> {
    let stash = self
      .stashed
      .remove(origin)
      .unwrap_or_else(|| StashedXattrs {
        attrs: BTreeMap::new(),
        has_base_xattrs: base.xattrs.contains_key(origin),
        split: false,
      });
    self
      .origins
      .insert(to.to_owned(), XattrOrigin::Base(origin.to_owned()));
    if origin == to {
      if !stash.attrs.is_empty() {
        self.state.insert(to.to_owned(), stash.attrs);
      }
      return Ok(());
    }
    if stash.has_base_xattrs || stashed_xattrs_differ_from_base(base, origin, &stash.attrs) {
      return Err(DeriveError::Unsupported(origin.to_owned()));
    }
    self.state.remove(to);
    Ok(())
  }
}

/// Applies one `VolumeOp::Rename` to [`XattrReplay`].
fn step_xattr_rename(
  base: &BaseIndex<'_>,
  (from, to): (&str, &str),
  event: Option<&MetaEvent>,
  replay: &mut XattrReplay<'_>,
) {
  let moved_origin = match replay.origins.insert(from.to_owned(), XattrOrigin::Absent) {
    Some(origin) => origin,
    None if base_has_meta(base, from) => XattrOrigin::Base(from.to_owned()),
    None => XattrOrigin::Absent,
  };
  let old_to = replay.state.remove(to).unwrap_or_default();
  record_removed_before_clobber(to, &old_to, &mut replay.removed_before_clobber);
  match event {
    Some(MetaEvent::RenameClobberedLinkedBase {
      origin,
      promoted_to_origin,
    }) => {
      if *promoted_to_origin {
        replay.state.remove(origin);
        replay
          .origins
          .insert(origin.clone(), XattrOrigin::Base(origin.clone()));
        if !old_to.is_empty() {
          replay.state.insert(origin.clone(), old_to);
        }
      } else {
        let has_base_xattrs = base.xattrs.contains_key(origin.as_str());
        replay.stashed.insert(
          origin.clone(),
          StashedXattrs {
            attrs: old_to,
            has_base_xattrs,
            split: true,
          },
        );
      }
    }
    Some(MetaEvent::B2aSplit) => {
      if let Some(stash) = replay.stashed.get_mut(to) {
        stash.split = true;
      }
    }
    _ => {}
  }
  replay.origins.insert(to.to_owned(), moved_origin);
  if let Some(moved_attrs) = replay.state.remove(from) {
    replay.state.insert(to.to_owned(), moved_attrs);
  }
}

/// Applies one `VolumeOp::Unlink` to [`XattrReplay`].
fn step_xattr_unlink(
  base: &BaseIndex<'_>,
  path: &str,
  event: Option<&MetaEvent>,
  replay: &mut XattrReplay<'_>,
) {
  replay.origins.insert(path.to_owned(), XattrOrigin::Absent);
  match event {
    Some(MetaEvent::DeadUnlinked) => {
      if let Some(old) = replay.state.remove(path) {
        record_removed_before_clobber(path, &old, &mut replay.removed_before_clobber);
      }
    }
    Some(MetaEvent::DeadLinkedBaseGone { origin }) => {
      replay.stashed.remove(origin);
    }
    Some(MetaEvent::LinkedBaseUnlinked {
      origin,
      promoted_to_origin,
    }) => {
      let attrs = replay.state.remove(path).unwrap_or_default();
      record_removed_before_clobber(path, &attrs, &mut replay.removed_before_clobber);
      if *promoted_to_origin {
        replay.state.remove(origin);
        replay
          .origins
          .insert(origin.clone(), XattrOrigin::Base(origin.clone()));
        if !attrs.is_empty() {
          replay.state.insert(origin.clone(), attrs);
        }
      } else {
        let has_base_xattrs = base.xattrs.contains_key(origin.as_str());
        replay.stashed.insert(
          origin.clone(),
          StashedXattrs {
            attrs,
            has_base_xattrs,
            split: false,
          },
        );
      }
    }
    _ => {}
  }
}

/// Applies one `VolumeOp::Mknod` to [`XattrReplay`]: starts the new special node with zero xattrs,
/// marks any stashed linked-base special xattrs on `B2aSplit` (`A-947` Round-36 `R35-M1`), clears
/// pre-unlink `removed_before_clobber` tombstones superseded by `RecreatedSpecial`, and marks
/// non-split same-type base recreations as [`XattrOrigin::RecreatedSpecial`] so un-reset base
/// xattrs seal as `OpKind::RemoveXattr` (`R33-M1`, `R34-M4`).
fn step_xattr_mknod(
  base: &BaseIndex<'_>,
  (path, node): (&str, crate::special::SpecialNode),
  (event, recreated_base): (Option<&MetaEvent>, &BTreeSet<String>),
  replay: &mut XattrReplay<'_>,
) {
  replay.state.remove(path);
  replay.removed_before_clobber.remove(path);
  if matches!(event, Some(MetaEvent::B2aSplit))
    && let Some(stash) = replay.stashed.get_mut(path)
  {
    stash.split = true;
  }
  let origin = if !recreated_base.contains(path)
    && base
      .special(path)
      .is_some_and(|standing| standing.kind.same_type(node.kind))
  {
    XattrOrigin::RecreatedSpecial
  } else {
    XattrOrigin::Fresh
  };
  replay.origins.insert(path.to_owned(), origin);
}

/// Applies one journal operation to [`compose_xattrs`]'s per-path xattr state.
fn step_xattr_op<'j>(
  base: &BaseIndex<'_>,
  (op_idx, op): (usize, &'j VolumeOp),
  (events, recreated_base): (&BTreeMap<usize, MetaEvent>, &BTreeSet<String>),
  replay: &mut XattrReplay<'j>,
) -> Result<(), DeriveError> {
  let event = events.get(&op_idx);
  if let Some(MetaEvent::Promote { origin, to }) = event {
    replay.apply_promote(base, origin, to)?;
  }
  match op {
    VolumeOp::SetXattr { path, name, value } => {
      replay
        .last_declared
        .insert((path.as_str(), name.as_str()), value.as_slice());
      replay
        .state
        .entry(path.clone())
        .or_default()
        .insert(name.clone(), (path.clone(), Some(value.clone())));
    }
    VolumeOp::RemoveXattr { path, name } => replay.remove_xattr(base, path, name),
    VolumeOp::Unlink { path } => step_xattr_unlink(base, path, event, replay),
    VolumeOp::Rmdir { path } | VolumeOp::Symlink { path, .. } => {
      replay.origins.insert(path.clone(), XattrOrigin::Absent);
    }
    VolumeOp::Link { path, .. } => {
      if let Some(MetaEvent::Revive { origin }) = event {
        replay.state.remove(path);
        replay
          .origins
          .insert(path.clone(), XattrOrigin::Base(origin.clone()));
        if let Some(stash) = replay.stashed.remove(origin)
          && !stash.attrs.is_empty()
        {
          replay.state.insert(path.clone(), stash.attrs);
        }
      } else {
        replay.origins.insert(path.clone(), XattrOrigin::Absent);
      }
    }
    VolumeOp::Create { path } => {
      replay.origins.insert(path.clone(), XattrOrigin::Fresh);
      if matches!(event, Some(MetaEvent::B2aSplit))
        && let Some(stash) = replay.stashed.get_mut(path)
      {
        stash.split = true;
      }
    }
    VolumeOp::Mkdir { path } => {
      // `compose_directories` collapses `Rmdir(d) + Mkdir(d)` on a standing base dir to unchanged,
      // so retain `Base(path)` when recreating a base dir (`A-947` Round-33 `R32-S1`).
      let origin = if base.dirs.contains(path.as_str()) {
        XattrOrigin::Base(path.clone())
      } else {
        XattrOrigin::Fresh
      };
      replay.origins.insert(path.clone(), origin);
    }
    VolumeOp::Mknod { path, node, .. } => {
      step_xattr_mknod(base, (path, *node), (event, recreated_base), replay);
    }
    VolumeOp::Rename { from, to } if from != to => {
      step_xattr_rename(base, (from, to), event, replay);
    }
    _ => {}
  }
  Ok(())
}

/// Emits preserved pre-clobber base xattr removals for surviving non-recreated paths whose live
/// xattr map does not override `(path, name)` (`A-947` Round-31 `R30-M4`).
async fn emit_removed_before_clobber(
  base: &BaseIndex<'_>,
  removed: BTreeMap<String, BTreeSet<String>>,
  live: &BTreeMap<String, PathXattrs>,
  (survivors, renamed_away, present_dirs, recreated_base): (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
  emissions: &mut Vec<XattrEmission>,
  pace: &Ticks,
) {
  for (path, names) in removed {
    pace.tick().await;
    if (!survivors.contains(&path) && !present_dirs.contains(&path))
      || renamed_away.contains(&path)
      || recreated_base.contains(&path)
    {
      continue;
    }
    for name in names {
      pace.tick().await;
      let overridden = live
        .get(&path)
        .is_some_and(|attrs| attrs.contains_key(&name));
      if !overridden && base.xattr(&path, &name).is_some() {
        emissions.push(XattrEmission::Removed(path.clone(), name));
      }
    }
  }
}

/// Emits a `SetXattr` or `RemoveXattr` when `final_value` differs from `base_value`, refusing
/// cross-path emissions (`path != declared_at`) or shadowed `SetXattr` declarations.
fn seal_xattr_value(
  last_declared: &BTreeMap<(&str, &str), &[u8]>,
  (path, name, declared_at): (&str, String, String),
  final_value: Option<Vec<u8>>,
  base_value: Option<&[u8]>,
) -> Result<Option<XattrEmission>, DeriveError> {
  match final_value {
    Some(value) if base_value != Some(value.as_slice()) => {
      if last_declared.get(&(path, name.as_str())).copied() != Some(value.as_slice()) {
        return Err(DeriveError::Unsupported(declared_at));
      }
      Ok(Some(XattrEmission::Set(path.to_owned(), name, value)))
    }
    None if base_value.is_some() => {
      if path != declared_at.as_str() {
        return Err(DeriveError::Unsupported(declared_at));
      }
      Ok(Some(XattrEmission::Removed(path.to_owned(), name)))
    }
    _ => Ok(None),
  }
}

/// Seals one `(path, name, declared_at, final_value)` entry into an optional [`XattrEmission`].
/// A cross-path `RemoveXattr` whose inode's base origin has no surviving base hard link and whose
/// destination `path` has `base_value == None` produces zero discrepancy under `A-618` and seals
/// cleanly to `Ok(None)` (`A-947` Round-34 `R33-M3`).
fn seal_xattr_entry(
  base: &BaseIndex<'_>,
  last_declared: &BTreeMap<(&str, &str), &[u8]>,
  (path, name, declared_at, final_value, origin_linked): (
    &str,
    String,
    String,
    Option<Vec<u8>>,
    bool,
  ),
  (survivors, renamed_away, present_dirs, recreated_base): (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
) -> Result<Option<XattrEmission>, DeriveError> {
  if path != declared_at.as_str() && (final_value.is_some() || origin_linked) {
    return Err(DeriveError::Unsupported(declared_at));
  }
  if renamed_away.contains(path) {
    return Err(DeriveError::Unsupported(path.to_owned()));
  }
  if !survivors.contains(path) && !present_dirs.contains(path) {
    return Err(DeriveError::XattrMissing(path.to_owned()));
  }
  let base_value = (!recreated_base.contains(path))
    .then(|| base.xattr(path, &name))
    .flatten();
  seal_xattr_value(
    last_declared,
    (path, name, declared_at),
    final_value,
    base_value,
  )
}

/// Refuses at seal if any dead linked base still has a surviving hard link whose effective xattrs
/// differ from `base` (`A-947` Round-31 `R30-M5`).
async fn check_stashed_xattrs(
  base: &BaseIndex<'_>,
  stashed: BTreeMap<String, StashedXattrs>,
  renamed_away: &BTreeSet<String>,
  pace: &Ticks,
) -> Result<(), DeriveError> {
  for (origin, stash) in stashed {
    pace.tick().await;
    if stashed_xattrs_differ_from_base(base, &origin, &stash.attrs) {
      return Err(if stash.split || renamed_away.contains(&origin) {
        DeriveError::Unsupported(origin)
      } else {
        DeriveError::XattrMissing(origin)
      });
    }
  }
  Ok(())
}

/// Emits `OpKind::RemoveXattr` for every base xattr on a surviving `XattrOrigin::RecreatedSpecial`
/// path that was not re-set after its final `Mknod` (`A-947` Round-35 `R34-M4`).
async fn emit_recreated_special_removals(
  base: &BaseIndex<'_>,
  origins: &BTreeMap<String, XattrOrigin>,
  live: &BTreeMap<String, PathXattrs>,
  (survivors, recreated_base): (&BTreeSet<String>, &BTreeSet<String>),
  emissions: &mut Vec<XattrEmission>,
  pace: &Ticks,
) {
  for (path, origin) in origins {
    pace.tick().await;
    if !matches!(origin, XattrOrigin::RecreatedSpecial)
      || !survivors.contains(path)
      || recreated_base.contains(path)
    {
      continue;
    }
    for name in base
      .xattrs
      .get(path.as_str())
      .into_iter()
      .flat_map(|attrs| attrs.keys())
    {
      pace.tick().await;
      let overridden = live
        .get(path)
        .is_some_and(|attrs| attrs.contains_key(*name));
      if !overridden {
        emissions.push(XattrEmission::Removed(path.clone(), (*name).to_owned()));
      }
    }
  }
}

/// Seals all live per-path xattr state entries from `replay` into `emissions`.
async fn seal_live_xattrs(
  base: &BaseIndex<'_>,
  replay: XattrReplay<'_>,
  present: (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
  emissions: &mut Vec<XattrEmission>,
  pace: &Ticks,
) -> Result<(), DeriveError> {
  for (path, attrs) in replay.state {
    let origin_linked = match replay.origins.get(&path) {
      Some(XattrOrigin::Base(orig)) => base.link_targets.contains(orig.as_str()),
      None => base.link_targets.contains(path.as_str()),
      Some(XattrOrigin::Absent | XattrOrigin::Fresh | XattrOrigin::RecreatedSpecial) => false,
    };
    if attrs.is_empty() {
      pace.tick().await;
      continue;
    }
    for (name, (declared_at, final_value)) in attrs {
      pace.tick().await;
      if let Some(emitted) = seal_xattr_entry(
        base,
        &replay.last_declared,
        (&path, name, declared_at, final_value, origin_linked),
        present,
      )? {
        emissions.push(emitted);
      }
    }
  }
  Ok(())
}

/// Composes the xattr operations into a final state per `(path, name)`, emitting a `SetXattr` only
/// where the value differs from the base and matches the last `VolumeOp::SetXattr` declared at
/// that path (`verbs.rs::declared_xattr`, `R27-M1`), and a `RemoveXattr` only where a base xattr
/// is removed, and only where the path is present at seal (a surviving file or a present
/// directory). An xattr left on a renamed-away path, migrated across a rename or cross-path
/// hardlink promotion, or set before a `B2a` surviving-link split is the owed `Unsupported`
/// refusal; one on a path present nowhere is `XattrMissing`.
async fn compose_xattrs(
  base: &BaseIndex<'_>,
  journal: &[VolumeOp],
  present: (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
  events: &BTreeMap<usize, MetaEvent>,
  pace: &Ticks,
) -> Result<Vec<XattrEmission>, DeriveError> {
  let mut replay = XattrReplay {
    state: BTreeMap::new(),
    stashed: BTreeMap::new(),
    origins: BTreeMap::new(),
    removed_before_clobber: BTreeMap::new(),
    last_declared: BTreeMap::new(),
  };
  for (op_idx, op) in journal.iter().enumerate() {
    pace.tick().await;
    step_xattr_op(base, (op_idx, op), (events, present.3), &mut replay)?;
  }
  check_stashed_xattrs(base, replay.stashed, present.1, pace).await?;
  let mut emissions = Vec::new();
  emit_removed_before_clobber(
    base,
    replay.removed_before_clobber,
    &replay.state,
    present,
    &mut emissions,
    pace,
  )
  .await;
  emit_recreated_special_removals(
    base,
    &replay.origins,
    &replay.state,
    (present.0, present.3),
    &mut emissions,
    pace,
  )
  .await;
  let replay_live = XattrReplay {
    state: replay.state,
    stashed: BTreeMap::new(),
    origins: replay.origins,
    removed_before_clobber: BTreeMap::new(),
    last_declared: replay.last_declared,
  };
  seal_live_xattrs(base, replay_live, present, &mut emissions, pace).await?;
  Ok(emissions)
}

/// A `SetXattr` op: `path` is the file's index, `at` the name's index into the table, and the
/// value is `len` bytes at post-state offset `src`.
fn set_xattr_op(path: u64, name: u64, value_offset: u64, value_len: u64) -> Op {
  Op {
    kind: OpKind::SetXattr,
    flags: 0,
    path,
    at: name,
    len: value_len,
    src: value_offset,
  }
}

/// A `RemoveXattr` op: `path` is the file's index, `at` the name's index into the table.
fn remove_xattr_op(path: u64, name: u64) -> Op {
  Op {
    kind: OpKind::RemoveXattr,
    flags: 0,
    path,
    at: name,
    len: 0,
    src: u64::MAX,
  }
}

/// A `SetMode` op: the new mode is carried in `len` (§4.16 `OpRecord`).
fn set_mode_op(path: u64, mode: u32) -> Op {
  Op {
    kind: OpKind::SetMode,
    flags: 0,
    path,
    at: 0,
    len: u64::from(mode),
    src: u64::MAX,
  }
}

/// A symlink the increment declares.
enum SymlinkEmission {
  /// A symlink at this path pointing at this target (a new or retargeted symlink).
  Made(String, String),
  /// A base symlink removed at this path.
  Removed(String),
}

/// The paths this increment treats as symlinks: those a `Symlink` op names, and the base symlinks.
async fn symlink_paths(base: &Base, journal: &[VolumeOp], pace: &Ticks) -> BTreeSet<String> {
  let mut paths: BTreeSet<String> = BTreeSet::new();
  for (path, _) in &base.symlinks {
    pace.tick().await;
    paths.insert(path.clone());
  }
  for op in journal {
    pace.tick().await;
    if let VolumeOp::Symlink { path, .. } = op {
      paths.insert(path.clone());
    }
  }
  paths
}

/// Composes the symlink operations — `Symlink`, and `Unlink` on a symlink path — per symlink path.
/// A new or retargeted symlink is one `Symlink`; a base symlink removed is one `Unlink`; a symlink
/// created then unlinked, or a base symlink removed then recreated to the same target, is nothing.
/// A symlink over a present symlink, or an unlink of an absent one, is a typed refusal.
async fn compose_symlinks(
  base: &BaseIndex<'_>,
  journal: &[VolumeOp],
  paths: &BTreeSet<String>,
  pace: &Ticks,
) -> Result<Vec<SymlinkEmission>, DeriveError> {
  // Per symlink path: whether it is present and, if so, its target.
  let mut state: BTreeMap<String, (bool, String)> = BTreeMap::new();
  let initial = |path: &str| -> (bool, String) {
    match base.symlink_target(path) {
      Some(target) => (true, target.to_owned()),
      None => (false, String::new()),
    }
  };
  for op in journal {
    pace.tick().await;
    match op {
      VolumeOp::Symlink { path, target } => {
        let here = state.entry(path.clone()).or_insert_with(|| initial(path));
        if here.0 {
          return Err(DeriveError::SymlinkOverExisting(path.clone()));
        }
        here.0 = true;
        here.1 = target.clone();
      }
      VolumeOp::Unlink { path } if paths.contains(path) => {
        let here = state.entry(path.clone()).or_insert_with(|| initial(path));
        if !here.0 {
          return Err(DeriveError::UnlinkMissing(path.clone()));
        }
        here.0 = false;
      }
      _ => {}
    }
  }
  let mut emissions = Vec::new();
  for (path, (here, target)) in state {
    pace.tick().await;
    let base_target = base.symlink_target(&path);
    if here {
      if base_target != Some(target.as_str()) {
        emissions.push(SymlinkEmission::Made(path, target));
      }
    } else if base_target.is_some() {
      emissions.push(SymlinkEmission::Removed(path));
    }
  }
  Ok(emissions)
}

/// A `Symlink` op: `path` is the link's index, `src` the target string's index into the table.
fn symlink_op(link: u64, target: u64) -> Op {
  Op {
    kind: OpKind::Symlink,
    flags: 0,
    path: link,
    at: 0,
    len: 0,
    src: target,
  }
}

/// A hard link the increment declares.
enum LinkEmission {
  /// A hard link at this path to the node at this target, the one at the base or the one the
  /// increment makes there (A-646): a new or retargeted link.
  Made(String, String, NodeOrigin),
  /// A base hard link removed at this path.
  Removed(String),
}

/// A link path's state as the journal composes it: whether a link stands there, the target it
/// names, and where that target's node is (A-646).
type LinkState = (bool, String, NodeOrigin);

/// Whether a standing hard link at `path` targeting `(target, origin)` matches its base entry
/// unchanged and will therefore be omitted from the composed `OpsDoc` by [`link_emissions`].
fn link_is_unchanged(base: &BaseIndex<'_>, path: &str, target: &str, origin: NodeOrigin) -> bool {
  origin == NodeOrigin::Base && base.hardlink_target(path) == Some(target)
}

/// Initial [`LinkState`] of `path` from `base`.
fn initial_link_state(base: &BaseIndex<'_>, path: &str) -> LinkState {
  match base.hardlink_target(path) {
    Some(target) => (true, target.to_owned(), NodeOrigin::Base),
    None => (false, String::new(), NodeOrigin::Base),
  }
}

/// The path a journal operation removes or moves, or moves something onto, when a link the
/// increment made earlier names the node the increment made there (A-646; `A-947` Round 25
/// `R24-P6` guards `from != to` on no-op self-renames): that link's node record names the path, so
/// its later move is a composition owed (`DeriveError::Unsupported`).
fn made_target_moved<'a>(
  op: &'a VolumeOp,
  linked_made: &std::collections::BTreeSet<String>,
) -> Option<&'a str> {
  match op {
    VolumeOp::Unlink { path } => linked_made.contains(path).then_some(path.as_str()),
    VolumeOp::Rename { from, to } if from != to => [from, to]
      .into_iter()
      .find(|path| linked_made.contains(*path))
      .map(String::as_str),
    _ => None,
  }
}

/// Current per-path file-or-hardlink occupancy tracked during unified replay (`A-947` Round 25
/// `R24-P2`/`R24-P4`/`R24-P5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
  Absent,
  File,
  Hardlink,
}

/// Unified single-pass regular-file and hard-link journal replay state (`A-947` Round 25
/// `R24-P2`/`R24-P4`/`R24-P5`/`R24-P6`): tracks per-step `File`/`Hardlink`/`Absent` occupancy,
/// surviving hard-link reference counts per base file, regular-file entities, hard-link states,
/// and exact `NodeOrigin::Made` vs `NodeOrigin::Base` provenance from one source of truth.
struct ReplayState<'b> {
  index: &'b BaseIndex<'b>,
  entities: Entities<'b>,
  kinds: BTreeMap<String, EntryKind>,
  link_state: BTreeMap<String, LinkState>,
  link_nodes: LinkedNodes,
  /// Entity index targeted by a hard link pointing at a `Made` regular-file entity (`A-947`
  /// Round-26 `R25-P1`).
  link_entities: BTreeMap<String, usize>,
  base_link_counts: BTreeMap<String, usize>,
  linked_made: BTreeSet<String>,
  made_specials: BTreeSet<String>,
  /// Standing base special paths removed by `VolumeOp::Unlink` (retained across later `Mknod`
  /// recreations so `unlink_hardlink` still emits [`MetaEvent::DeadLinkedBaseGone`] if the last
  /// surviving hard link to that base special inode is later unlinked, `A-947` Round-36 `R35-M1`).
  unlinked_base_specials: BTreeSet<String>,
  /// Per-op metadata lifecycle events consumed by [`compose_modes`] and [`compose_xattrs`]
  /// (`A-947` Round-27 `R26-M4`/`R26-M-S1`, Round-28 `R27-M1`–`R27-M3`, Round-36 `R35-M1`).
  meta_events: BTreeMap<usize, MetaEvent>,
}

/// Output of unified regular-file and hard-link replay.
struct Replayed {
  entities: Vec<Entity>,
  link_state: BTreeMap<String, LinkState>,
  link_nodes: LinkedNodes,
  meta_events: BTreeMap<usize, MetaEvent>,
}

impl<'b> ReplayState<'b> {
  /// Initializes unified replay state from `base` and `index`, a base hard link a unit.
  async fn new(base: &Base, index: &'b BaseIndex<'b>, pace: &Ticks) -> Self {
    let mut link_nodes: LinkedNodes = BTreeMap::new();
    for (link, target) in &base.hardlinks {
      pace.tick().await;
      link_nodes.insert(link.clone(), Some(target.clone()));
    }
    let mut base_link_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_, target) in &base.hardlinks {
      pace.tick().await;
      let count = base_link_counts.entry(target.clone()).or_insert(0);
      *count = count.saturating_add(1);
    }
    Self {
      index,
      entities: Entities::over(&index.files),
      kinds: BTreeMap::new(),
      link_state: BTreeMap::new(),
      link_nodes,
      link_entities: BTreeMap::new(),
      base_link_counts,
      linked_made: BTreeSet::new(),
      made_specials: BTreeSet::new(),
      unlinked_base_specials: BTreeSet::new(),
      meta_events: BTreeMap::new(),
    }
  }

  /// Current file-or-hardlink kind standing at `path`.
  fn kind_of(&self, path: &str) -> EntryKind {
    if let Some(&kind) = self.kinds.get(path) {
      return kind;
    }
    if self.index.files.contains_key(path) {
      EntryKind::File
    } else if self.index.hardlinks.contains_key(path) {
      EntryKind::Hardlink
    } else {
      EntryKind::Absent
    }
  }

  /// Whether at least one standing hard link currently names the base node originally at `path`.
  fn has_base_link(&self, path: &str) -> bool {
    self.base_link_counts.get(path).copied().unwrap_or(0) > 0
  }

  /// Records a standing hard link at `path` naming `node`, updating `base_link_counts`.
  fn add_link_node(&mut self, path: String, node: Option<String>) {
    if let Some(ref origin) = node {
      let count = self.base_link_counts.entry(origin.clone()).or_insert(0);
      *count = count.saturating_add(1);
    }
    self.link_nodes.insert(path, node);
  }

  /// Removes a standing hard link at `path`, updating `base_link_counts`.
  fn remove_link_node(&mut self, path: &str) {
    if let Some(Some(origin)) = self.link_nodes.remove(path)
      && let Some(count) = self.base_link_counts.get_mut(&origin)
    {
      *count = count.saturating_sub(1);
    }
  }

  /// Whether `path` currently holds a hard link created or retargeted by this journal (not an
  /// untouched base hard link).
  fn is_journal_made_link(&self, path: &str) -> bool {
    self
      .link_state
      .get(path)
      .is_some_and(|(here, tgt, orig)| *here && !link_is_unchanged(self.index, path, tgt, *orig))
  }

  /// Resolves `(NodeOrigin, base_node, made_entity)` for a `VolumeOp::Link` targeting `target`
  /// directly from the live entity, hardlink, and special tables so `NodeOrigin::Made(p)` is
  /// emitted if and only if `p` will be emitted as a `Create`, `Rename`, `Mknod`, or changed
  /// `Link` in `OpsDoc` (`A-947` Round 25 `R24-P4`, Round 26 `R25-P1`).
  fn resolve_link_target(&self, target: &str) -> (NodeOrigin, Option<String>, Option<usize>) {
    match self.kind_of(target) {
      EntryKind::Hardlink => {
        let origin = if self.is_journal_made_link(target) {
          NodeOrigin::Made
        } else {
          NodeOrigin::Base
        };
        (
          origin,
          self.link_nodes.get(target).cloned().flatten(),
          self.link_entities.get(target).copied(),
        )
      }
      EntryKind::File => {
        let live_idx = self.entities.live_index(target);
        let is_made = live_idx
          .and_then(|idx| self.entities.list.get(idx))
          .is_some_and(|entity| entity.origin.as_deref() != Some(target));
        if is_made {
          (NodeOrigin::Made, None, live_idx)
        } else {
          (NodeOrigin::Base, Some(target.to_owned()), None)
        }
      }
      EntryKind::Absent => {
        if self.made_specials.contains(target) {
          (NodeOrigin::Made, None, None)
        } else {
          (NodeOrigin::Base, Some(target.to_owned()), None)
        }
      }
    }
  }

  /// Applies one `VolumeOp::Link { path, target }`, refusing over an occupied file or hard link.
  /// Linking `path` back to its own dead base entity via a distinct surviving alias (`target !=
  /// path`) revives that base entity at `path` directly — whether it died in place or after a
  /// rename — so `Unlink(b) + Link(b, hb)` and `Rename(a -> d) + Unlink(d) + Link(a, c)` stay
  /// minimal (`A-202`) and avoid self-home `Link` conflicts (`A-947` Round-27 `R26-M3`, Round-29
  /// `R28-M4`).
  fn step_link(&mut self, op_idx: usize, path: &str, target: &str) -> Result<(), DeriveError> {
    match self.kind_of(path) {
      EntryKind::Hardlink => return Err(DeriveError::LinkOverExisting(path.to_owned())),
      EntryKind::File => return Err(DeriveError::PathKindConflict(path.to_owned())),
      EntryKind::Absent => {}
    }
    let (origin, node, entity_idx) = self.resolve_link_target(target);
    if node.as_deref() == Some(path)
      && target != path
      && let Some(index) = self.entities.origin_index(path)
      && self
        .entities
        .list
        .get(index)
        .is_some_and(|entity| !entity.live)
    {
      self.kinds.insert(path.to_owned(), EntryKind::File);
      self.meta_events.insert(
        op_idx,
        MetaEvent::Revive {
          origin: path.to_owned(),
        },
      );
      return self.entities.revive_at(index, path, None);
    }
    if origin == NodeOrigin::Made {
      self.linked_made.insert(target.to_owned());
    }
    self
      .link_state
      .insert(path.to_owned(), (true, target.to_owned(), origin));
    self.add_link_node(path.to_owned(), node);
    if let Some(idx) = entity_idx {
      self.link_entities.insert(path.to_owned(), idx);
    } else {
      self.link_entities.remove(path);
    }
    self.kinds.insert(path.to_owned(), EntryKind::Hardlink);
    Ok(())
  }

  /// Removes a special path from `made_specials` and records its metadata lifecycle event:
  /// unlinking a standing base special records `path` in `unlinked_base_specials` and emits
  /// [`MetaEvent::LinkedBaseUnlinked`] while a hard link still names its base inode, or
  /// [`MetaEvent::DeadUnlinked`] otherwise (`A-947` Round-36 `R35-M1`).
  fn unlink_special(&mut self, op_idx: usize, path: &str) {
    let was_made = self.made_specials.remove(path);
    let event = if !was_made && self.index.specials.contains_key(path) {
      self.unlinked_base_specials.insert(path.to_owned());
      if self.has_base_link(path) {
        MetaEvent::LinkedBaseUnlinked {
          origin: path.to_owned(),
          promoted_to_origin: false,
        }
      } else {
        MetaEvent::DeadUnlinked
      }
    } else {
      MetaEvent::DeadUnlinked
    };
    self.meta_events.insert(op_idx, event);
  }

  /// Whether the base regular file or base special originally at `origin` has already been unlinked.
  fn base_origin_dead(&self, origin: &str) -> bool {
    self.unlinked_base_specials.contains(origin)
      || self
        .entities
        .origin_index(origin)
        .and_then(|idx| self.entities.list.get(idx))
        .is_some_and(|entity| !entity.live)
  }

  /// Applies one `VolumeOp::Unlink { path }` to whichever entry kind currently stands at `path`.
  fn step_unlink(
    &mut self,
    op_idx: usize,
    path: &str,
    (sym_paths, special_paths): (&BTreeSet<String>, &BTreeSet<String>),
  ) -> Result<(), DeriveError> {
    if sym_paths.contains(path) {
      return Ok(());
    }
    if special_paths.contains(path) {
      self.unlink_special(op_idx, path);
      return Ok(());
    }
    if self.kind_of(path) == EntryKind::Hardlink {
      self.unlink_hardlink(op_idx, path);
      return Ok(());
    }
    let dead_idx = apply_unlink(&mut self.entities, path)?;
    let linked_origin = self
      .entities
      .list
      .get(dead_idx)
      .and_then(|entity| entity.origin.clone())
      .filter(|origin| self.has_base_link(origin));
    self.kinds.insert(path.to_owned(), EntryKind::Absent);
    let promoted = self.reconcile_vacated_origin(dead_idx)?;
    if let Some(origin) = linked_origin {
      self.meta_events.insert(
        op_idx,
        MetaEvent::LinkedBaseUnlinked {
          origin,
          promoted_to_origin: promoted,
        },
      );
    } else {
      self.meta_events.insert(op_idx, MetaEvent::DeadUnlinked);
    }
    Ok(())
  }

  /// Removes a standing hard link at `path`, emitting [`MetaEvent::DeadLinkedBaseGone`] if that
  /// removes the final surviving link of an already-dead base file or special (`A-947` Round-29
  /// `R28-M2`, Round-36 `R35-M1`).
  fn unlink_hardlink(&mut self, op_idx: usize, path: &str) {
    let origin = self.link_nodes.get(path).cloned().flatten();
    let here = self
      .link_state
      .entry(path.to_owned())
      .or_insert_with(|| initial_link_state(self.index, path));
    here.0 = false;
    self.remove_link_node(path);
    self.link_entities.remove(path);
    self.kinds.insert(path.to_owned(), EntryKind::Absent);
    if let Some(origin) = origin
      && !self.has_base_link(&origin)
      && self.base_origin_dead(&origin)
    {
      self
        .meta_events
        .insert(op_idx, MetaEvent::DeadLinkedBaseGone { origin });
    }
  }

  /// Reconciles a base entity that just died at another path (`origin != final_path`):
  /// - If a journal-made hard link standing at `origin` already names this base entity (`origin`),
  ///   promotes that link directly back into `dead_idx` at `origin` so no self-home `Unlink(origin)
  ///   + Link(origin, ...)` conflict is emitted (`A-947` Round-29 `R28-M4`), returning `Ok(true)`;
  /// - Else if a fresh `origin: None` live entity re-occupied `origin` (`A-947` Round-26 `R25-P4`,
  ///   Round-29 `R28-M3`), marks `dead.must_unlink = true` when surviving base links, `Made` links,
  ///   or base mode/xattrs exist on `origin`, or re-roots the fresh entity onto `origin`.
  fn reconcile_vacated_origin(&mut self, dead_idx: usize) -> Result<bool, DeriveError> {
    let Some((origin, base_len)) = self.entities.list.get(dead_idx).and_then(|dead| {
      let origin = dead.origin.as_deref()?;
      (!dead.live && origin != dead.final_path.as_str()).then(|| (origin.to_owned(), dead.base_len))
    }) else {
      return Ok(false);
    };
    if self.kind_of(&origin) == EntryKind::Hardlink
      && self.link_nodes.get(&origin).and_then(Option::as_deref) == Some(origin.as_str())
      && self.is_journal_made_link(&origin)
    {
      self.revive_link_as_entity(&origin, &origin, dead_idx, None)?;
      return Ok(true);
    }
    let Some(recreated_idx) = self.entities.live_index(&origin) else {
      return Ok(false);
    };
    let is_fresh = self
      .entities
      .list
      .get(recreated_idx)
      .is_some_and(|entity| entity.origin.is_none());
    if !is_fresh {
      return Ok(false);
    }
    if self.has_base_link(&origin)
      || self.linked_made.contains(&origin)
      || self.index.has_metadata(&origin)
    {
      if let Some(dead) = self.entities.list.get_mut(dead_idx) {
        dead.must_unlink = true;
      }
    } else {
      self.entities.supersede(dead_idx);
      self.entities.reroot(recreated_idx, &origin, base_len);
    }
    Ok(false)
  }

  /// Replaces a standing journal-made hard link at `path` with the revived regular-file entity
  /// `index` (`origin`), clearing stale `link_state`/`linked_made` entries and restoring `Base`
  /// targets when `path == origin` (`A-947` Round-26 `R25-P1`, Round-27 `R26-M4`/`R26-M-S4`,
  /// Round-28 `R27-M2`, Round-29 `R28-M4`).
  fn revive_link_as_entity(
    &mut self,
    path: &str,
    origin: &str,
    index: usize,
    content: Option<ContentOp>,
  ) -> Result<(), DeriveError> {
    let prev_made_target = self.link_state.get(path).and_then(|(here, target, orig)| {
      (*here && *orig == NodeOrigin::Made).then(|| target.clone())
    });
    self.remove_link_node(path);
    self.link_entities.remove(path);
    if self.index.hardlinks.contains_key(path) {
      self
        .link_state
        .insert(path.to_owned(), (false, String::new(), NodeOrigin::Base));
    } else {
      self.link_state.remove(path);
    }
    if let Some(old_target) = prev_made_target
      && !self
        .link_state
        .values()
        .any(|(here, target, orig)| *here && *orig == NodeOrigin::Made && target == &old_target)
    {
      self.linked_made.remove(&old_target);
    }
    self.kinds.insert(path.to_owned(), EntryKind::File);
    self.entities.revive_at(index, path, content)?;
    if path == origin {
      for (here, target, node_origin) in self.link_state.values_mut() {
        if *here && target == path && *node_origin == NodeOrigin::Made {
          *node_origin = NodeOrigin::Base;
        }
      }
      self.linked_made.remove(path);
    }
    Ok(())
  }

  /// Promotes a journal-made hard link at `path` targeting dead base entity `index` (`origin`) into
  /// that entity's live regular-file home and records [`MetaEvent::Promote`] (`A-947` Round-26
  /// `R25-P1`, Round-27 `R26-M4`/`R26-M-S4`, Round-28 `R27-M2`).
  fn promote_hardlink_to_entity(
    &mut self,
    op_idx: usize,
    path: &str,
    origin: &str,
    index: usize,
    content: Option<ContentOp>,
  ) -> Result<(), DeriveError> {
    self.revive_link_as_entity(path, origin, index, content)?;
    self.meta_events.insert(
      op_idx,
      MetaEvent::Promote {
        origin: origin.to_owned(),
        to: path.to_owned(),
      },
    );
    Ok(())
  }

  /// Resolves a `SetMode`/`SetXattr`/`RemoveXattr` on a standing hard link at `path` (`A-947`
  /// Round-27 `R26-M4`, Round-28 `R27-M1`): resolves only against an already-materialized entity in
  /// `self.entities` (preserving `A-247` `base_for` equivalence: an untouched base target never
  /// named in `journal` is absent from a restricted base, so we never materialize it via a link);
  /// promotes a journal-made link targeting a dead base entity into its live regular-file home;
  /// routes ONLY `SetMode` (inline in `Op.len`) on a live hard link to its target entity's current
  /// home; and refuses `SetXattr`/`RemoveXattr` on any non-promoted hard link (`XattrMissing`) so
  /// `verbs.rs::declared_xattr` can never pack zero or stale xattr bytes.
  fn step_meta_op(&mut self, op_idx: usize, path: &str, is_mode: bool) -> Result<(), DeriveError> {
    if self.kind_of(path) != EntryKind::Hardlink {
      return Ok(());
    }
    if let Some(origin) = self.link_nodes.get(path).cloned().flatten()
      && let Some(index) = self.entities.origin_index(&origin)
      && self.is_journal_made_link(path)
    {
      if self
        .entities
        .list
        .get(index)
        .is_some_and(|entity| !entity.live)
      {
        return self.promote_hardlink_to_entity(op_idx, path, &origin, index, None);
      }
      if is_mode && self.record_live_mode_target(op_idx, index) {
        return Ok(());
      }
    } else if is_mode
      && let Some(&index) = self.link_entities.get(path)
      && self.record_live_mode_target(op_idx, index)
    {
      return Ok(());
    }
    Err(if is_mode {
      DeriveError::SetModeMissing(path.to_owned())
    } else {
      DeriveError::XattrMissing(path.to_owned())
    })
  }

  /// Records `MetaEvent::ModeTarget(entity.final_path)` when `self.entities.list[index]` is live.
  fn record_live_mode_target(&mut self, op_idx: usize, index: usize) -> bool {
    let Some(target) = self
      .entities
      .list
      .get(index)
      .filter(|entity| entity.live)
      .map(|entity| entity.final_path.clone())
    else {
      return false;
    };
    self
      .meta_events
      .insert(op_idx, MetaEvent::ModeTarget(target));
    true
  }

  /// Applies one content operation written through a standing hard link at `path`, resolving to an
  /// already-materialized regular-file entity in `self.entities` (preserving `A-247` `base_for`
  /// equivalence: an untouched base target never named in `journal` is not in a restricted base, so
  /// we never materialize it via a link; promoting a journal-made link onto an unhomed dead base
  /// entity makes `LinkFromSurvivor` + edits recompose and submit cleanly, `A-947` Round-26
  /// `R25-P1`).
  fn step_content_on_hardlink(
    &mut self,
    op_idx: usize,
    path: &str,
    content: ContentOp,
  ) -> Result<(), DeriveError> {
    if let Some(origin) = self.link_nodes.get(path).cloned().flatten() {
      let index = self
        .entities
        .origin_index(&origin)
        .ok_or_else(|| DeriveError::PathIsFileAndDirectory(path.to_owned()))?;
      if self
        .entities
        .list
        .get(index)
        .is_some_and(|entity| !entity.live)
        && self.is_journal_made_link(path)
      {
        return self.promote_hardlink_to_entity(op_idx, path, &origin, index, Some(content));
      }
      self
        .entities
        .list
        .get_mut(index)
        .ok_or_else(|| DeriveError::PathIsFileAndDirectory(path.to_owned()))?
        .content
        .push(content);
      return Ok(());
    }
    if let Some(&index) = self.link_entities.get(path)
      && let Some(entity) = self.entities.list.get_mut(index)
      && entity.live
    {
      entity.content.push(content);
      return Ok(());
    }
    Err(DeriveError::PathIsFileAndDirectory(path.to_owned()))
  }

  /// Base origin of the entity clobbered at `to` by `Rename(from -> to)` when that entity still
  /// has a surviving hard link (`A-947` Round-28 `R27-M2`).
  fn clobbered_linked_base_origin(&self, from: &str, to: &str) -> Option<String> {
    if from == to {
      return None;
    }
    let dst_origin = match self.entities.live_index(to) {
      Some(idx) => self
        .entities
        .list
        .get(idx)
        .and_then(|entity| entity.origin.as_deref()),
      None => (self.index.files.contains_key(to) && !self.entities.consumed(to)).then_some(to),
    };
    dst_origin
      .filter(|origin| self.has_base_link(origin))
      .map(str::to_owned)
  }

  /// Whether renaming onto `to` replaces a base file still standing at its own base path while a
  /// surviving hard link names that old inode (`B2a` split, `A-947` Round-27 `R26-M-S1`).
  fn rename_splits_linked_base(&self, from: &str, to: &str, has_link: bool) -> bool {
    if from == to || !has_link || !self.index.files.contains_key(to) {
      return false;
    }
    self
      .entities
      .live_index(to)
      .and_then(|idx| self.entities.list.get(idx))
      .map_or(!self.entities.consumed(to), |entity| {
        entity.origin.as_deref() == Some(to)
      })
  }

  /// Applies one regular-file `Rename { from, to }`, refusing when either endpoint is a live hard link.
  fn step_rename(&mut self, op_idx: usize, from: &str, to: &str) -> Result<(), DeriveError> {
    if self.kind_of(from) == EntryKind::Hardlink {
      return Err(DeriveError::PathIsFileAndDirectory(from.to_owned()));
    }
    if self.kind_of(to) == EntryKind::Hardlink {
      return Err(DeriveError::PathIsFileAndDirectory(to.to_owned()));
    }
    let has_link = self.has_base_link(to);
    let splits_base = self.rename_splits_linked_base(from, to, has_link);
    let clobbered_linked = self.clobbered_linked_base_origin(from, to);
    let keep_separate = has_link || self.index.has_metadata(to);
    let clobbered = apply_rename(&mut self.entities, from, to, keep_separate)?;
    if from != to {
      self.kinds.insert(from.to_owned(), EntryKind::Absent);
      self.kinds.insert(to.to_owned(), EntryKind::File);
    }
    let promoted = match clobbered {
      Some(dead_idx) => self.reconcile_vacated_origin(dead_idx)?,
      None => false,
    };
    if let Some(origin) = clobbered_linked {
      self.meta_events.insert(
        op_idx,
        MetaEvent::RenameClobberedLinkedBase {
          origin,
          promoted_to_origin: promoted,
        },
      );
    } else if splits_base {
      self.meta_events.insert(op_idx, MetaEvent::B2aSplit);
    }
    Ok(())
  }

  /// Applies one regular-file create, rename, or content op, routing content writes on a standing
  /// hard link to its underlying regular-file entity while still refusing `Create`/`Rename` over a
  /// live hard link (`A-947` Round-26 `R25-P1`).
  fn step_file_op(&mut self, op_idx: usize, op: &VolumeOp) -> Result<(), DeriveError> {
    if let Some(content) = op.content() {
      let path = op.single_path().unwrap_or("");
      if self.kind_of(path) == EntryKind::Hardlink {
        return self.step_content_on_hardlink(op_idx, path, content);
      }
      return apply_content(&mut self.entities, path, content);
    }
    match op {
      VolumeOp::Create { path } => {
        if self.kind_of(path) == EntryKind::Hardlink {
          return Err(DeriveError::PathIsFileAndDirectory(path.clone()));
        }
        let has_link = self.has_base_link(path);
        let splits_base = has_link && self.index.files.contains_key(path.as_str());
        let keep_separate = has_link || self.index.has_metadata(path);
        apply_create(&mut self.entities, path, keep_separate)?;
        if splits_base {
          self.meta_events.insert(op_idx, MetaEvent::B2aSplit);
        }
        self.kinds.insert(path.clone(), EntryKind::File);
        Ok(())
      }
      VolumeOp::Rename { from, to } => self.step_rename(op_idx, from, to),
      _ => Ok(()),
    }
  }

  /// Advances the unified file and hard-link state by one journal operation.
  fn step(
    &mut self,
    op_idx: usize,
    op: &VolumeOp,
    non_file: (&BTreeSet<String>, &BTreeSet<String>),
  ) -> Result<(), DeriveError> {
    if let Some(moved) = made_target_moved(op, &self.linked_made) {
      return Err(DeriveError::Unsupported(moved.to_owned()));
    }
    match op {
      VolumeOp::Mknod { path, .. } => {
        self.made_specials.insert(path.clone());
        if self.has_base_link(path) && self.index.specials.contains_key(path.as_str()) {
          self.meta_events.insert(op_idx, MetaEvent::B2aSplit);
        }
        Ok(())
      }
      VolumeOp::Link { path, target } => self.step_link(op_idx, path, target),
      VolumeOp::Unlink { path } => self.step_unlink(op_idx, path, non_file),
      VolumeOp::Create { .. } | VolumeOp::Rename { .. } => self.step_file_op(op_idx, op),
      VolumeOp::SetMode { path, .. } => self.step_meta_op(op_idx, path, true),
      VolumeOp::SetXattr { path, .. } | VolumeOp::RemoveXattr { path, .. } => {
        self.step_meta_op(op_idx, path, false)
      }
      _ if op.content().is_some() => self.step_file_op(op_idx, op),
      _ => Ok(()),
    }
  }

  /// Finishes unified replay, returning the sealed entity list, hard-link states, and node map.
  fn finish(self) -> Replayed {
    Replayed {
      entities: self.entities.list,
      link_state: self.link_state,
      link_nodes: self.link_nodes,
      meta_events: self.meta_events,
    }
  }
}

/// Replays regular-file and hard-link operations together over `base` and `index`, a unit per op.
async fn replay_files_and_links(
  base: &Base,
  index: &BaseIndex<'_>,
  journal: &[VolumeOp],
  non_file: (&BTreeSet<String>, &BTreeSet<String>),
  pace: &Ticks,
) -> Result<Replayed, DeriveError> {
  let mut state = ReplayState::new(base, index, pace).await;
  for (op_idx, op) in journal.iter().enumerate() {
    pace.tick().await;
    state.step(op_idx, op, non_file)?;
  }
  Ok(state.finish())
}

/// Where the writes of a removed or replaced base file go, by its entity's index (A-669; A-646's decision: a removed
/// or replaced home leaves its node to its least surviving link, and the node is as the work left it). A base file the
/// journal wrote to and then removed, or replaced by renaming another file onto it, keeps its node while a hard link
/// still names it, and a volume reads the writes at that link. So the seal declares them at the link ([`classify`]),
/// where the seal's reader finds the node's bytes, beside the file's removal, and the engine makes the link the node's
/// home with them (`Green::merge_handed`). The heir is the least of the base's links to the file that the journal left
/// as they were. Refused, typed (`Unsupported`, owed), never accepted without the writes: writes whose node only links
/// the journal made still name, and writes to a file the journal made again at its own name, whose new node is
/// composed as an edit of the old one (GAPS). Until A-669 the writes were dropped with the file, and the green handed
/// the link the head's bytes.
async fn heirs_of_writes(
  base: &BaseIndex<'_>,
  entities: &[Entity],
  (links, nodes): (&BTreeMap<String, LinkState>, &LinkedNodes),
  pace: &Ticks,
) -> Result<BTreeMap<usize, String>, DeriveError> {
  let (live_origins, live_created_paths, by_node) = heir_indexes(entities, nodes, pace).await;
  let mut heirs = BTreeMap::new();
  for (index, entity) in entities.iter().enumerate() {
    pace.tick().await;
    let Some(origin) = entity.origin.as_deref().filter(|_| !entity.live) else {
      continue;
    };
    let (writes, _) = compose_content_sized(entity.base_len, &entity.content);
    if writes.is_empty() {
      continue;
    }
    let named = by_node.get(origin).map(Vec::as_slice).unwrap_or_default();
    let (kept, made) = node_names(base, links, named, origin);
    if kept.is_empty() && made.is_empty() {
      // The node goes with its last name, and its writes with it.
      continue;
    }
    let made_again = live_origins.contains(origin) || live_created_paths.contains(origin);
    match kept.into_iter().next() {
      Some(heir) if !made_again => {
        heirs.insert(index, heir);
      }
      _ => return Err(DeriveError::Unsupported(origin.to_owned())),
    }
  }
  Ok(heirs)
}

/// [`heirs_of_writes`]'s indexes, built once (A-752) so no entity's unit scans every entity or every link: the base
/// paths a live entity came from, the paths of newly created live entities, and each base node's standing links.
async fn heir_indexes<'e>(
  entities: &'e [Entity],
  nodes: &'e LinkedNodes,
  pace: &Ticks,
) -> (
  BTreeSet<&'e str>,
  BTreeSet<&'e str>,
  BTreeMap<&'e str, Vec<&'e String>>,
) {
  let mut live_origins: BTreeSet<&str> = BTreeSet::new();
  let mut live_created_paths: BTreeSet<&str> = BTreeSet::new();
  for entity in entities {
    pace.tick().await;
    if entity.live {
      if let Some(origin) = entity.origin.as_deref() {
        live_origins.insert(origin);
      } else {
        live_created_paths.insert(entity.final_path.as_str());
      }
    }
  }
  let mut by_node: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
  for (path, node) in nodes {
    pace.tick().await;
    if let Some(node) = node.as_deref() {
      by_node.entry(node).or_default().push(path);
    }
  }
  (live_origins, live_created_paths, by_node)
}

/// The link paths standing at the seal that name `origin`'s base node (`nodes`, [`linked_nodes`]): those the base had
/// to the file and the journal left as they were (`links`, each link path the journal touched), the first set, and the
/// others.
fn node_names(
  base: &BaseIndex<'_>,
  links: &BTreeMap<String, LinkState>,
  named: &[&String],
  origin: &str,
) -> (BTreeSet<String>, BTreeSet<String>) {
  let as_based = |path: &&String| {
    base.hardlink_target(path) == Some(origin)
      && links
        .get(path.as_str())
        .is_none_or(|(here, target, node)| *here && target == origin && *node == NodeOrigin::Base)
  };
  let (kept, made): (Vec<&String>, Vec<&String>) = named.iter().copied().partition(as_based);
  (
    kept.into_iter().cloned().collect(),
    made.into_iter().cloned().collect(),
  )
}

/// Each hard link standing at the seal and the base node it names, by link path: `None` for a node the journal made
/// or moved.
type LinkedNodes = std::collections::BTreeMap<String, Option<String>>;

/// The links a composed state declares: a link standing where the base had none, or another, or
/// one naming a node the increment made (another node, whatever its path); a base link no longer
/// standing, removed.
async fn link_emissions(
  base: &BaseIndex<'_>,
  state: BTreeMap<String, LinkState>,
  pace: &Ticks,
) -> Vec<LinkEmission> {
  let mut emissions = Vec::new();
  for (path, (here, target, origin)) in state {
    pace.tick().await;
    if here {
      if !link_is_unchanged(base, &path, &target, origin) {
        emissions.push(LinkEmission::Made(path, target, origin));
      }
    } else if base.hardlink_target(&path).is_some() {
      emissions.push(LinkEmission::Removed(path));
    }
  }
  emissions
}

/// A `Link` op: `path` is the link's index, `src` the index of the node it names in the node table
/// (A-646).
fn link_op(link: u64, node: u64) -> Op {
  Op {
    kind: OpKind::Link,
    flags: 0,
    path: link,
    at: 0,
    len: 0,
    src: node,
  }
}

/// A namespace op with a path index and empty coordinates.
fn namespace_op(kind: OpKind, path: u64) -> Op {
  Op {
    kind,
    flags: 0,
    path,
    at: 0,
    len: 0,
    src: u64::MAX,
  }
}

/// A `Rename` op: `path` is the destination index, `src` the source path index into the table.
fn rename_op(destination: u64, source: u64) -> Op {
  Op {
    kind: OpKind::Rename,
    flags: 0,
    path: destination,
    at: 0,
    len: 0,
    src: source,
  }
}

/// Whether an op kind adds content (so its `src` names a post-state offset that must be shifted
/// into the path's region).
fn adds_content(kind: OpKind) -> bool {
  matches!(kind, OpKind::Overwrite | OpKind::Insert | OpKind::Extend)
}

/// Composes a work volume's journal into one increment's ops document, or refuses with a typed
/// error. `base` gives the base content length of every path that existed at the increment's base
/// version.
pub fn compose_volume(base: &Base, journal: &[VolumeOp]) -> Result<OpsDoc, DeriveError> {
  compose_volume_planned(base, journal).map(|(doc, _)| doc)
}

/// Where each run of an increment's post-state comes from: for the post-state offset (`src`) of each content op that
/// adds bytes, the offset of those bytes in the work's file at the seal, under the op's path. The seal copies each run
/// from there ([`compose_volume_planned`]).
pub type PostStatePlan = std::collections::BTreeMap<u64, u64>;

/// [`compose_volume`], with the plan the seal fills the post-state by (W2). The post-state is laid out compactly: each
/// added run at the next offset, in the document's file order, then the xattr values and the special nodes, so an
/// increment carries the bytes its ops add and nothing else. Until 2026-11-07 each edited file's whole final content
/// was a region of it, zero-filled but for the runs (a 64-byte overwrite at offset 640 KiB carried 640 KiB), and the
/// seal read each run at its op's offset in base coordinates rather than where the work's file holds it, so a run
/// after an earlier length change in the same file merged zeros into the green (`green_post_state.rs`).
pub fn compose_volume_planned(
  base: &Base,
  journal: &[VolumeOp],
) -> Result<(OpsDoc, PostStatePlan), DeriveError> {
  crate::pace::finish(compose_paced(base, journal, &Ticks))
}

/// [`compose_volume_planned`] a unit at a time under `pace` (A-752; §4.3's step budget): an entry of the base, an
/// operation of the journal, an entity, an emission or a path a unit, its sorts paced merge sorts, so a push's work
/// over any number of files composes over turns, no unit O(files). The same document and plan, whatever the pace.
pub async fn compose_paced(
  base: &Base,
  journal: &[VolumeOp],
  pace: &Ticks,
) -> Result<(OpsDoc, PostStatePlan), DeriveError> {
  let index = BaseIndex::of(base, pace).await;
  let checked = Checked::of(base, &index, journal, pace).await?;
  let replayed = replay_files_and_links(
    base,
    &index,
    journal,
    (&checked.sym_paths, &checked.specials.paths),
    pace,
  )
  .await?;
  let linked_recreated_specials =
    linked_recreated_specials(&checked.specials.recreated, &replayed.link_nodes, pace).await;
  let (survivors, renamed_away, recreated_base) = present_at_seal(
    base,
    &index,
    &replayed.entities,
    (&checked.specials.survivors, &linked_recreated_specials),
    pace,
  )
  .await;
  let present_dirs = present_directories(base, journal, pace).await;
  let present = (&survivors, &renamed_away, &present_dirs, &recreated_base);
  let (modes, xattrs) = attributes(&index, journal, present, &replayed.meta_events, pace).await?;
  let heirs = heirs_of_writes(
    &index,
    &replayed.entities,
    (&replayed.link_state, &replayed.link_nodes),
    pace,
  )
  .await?;
  Ok(
    sealed(
      &index,
      journal,
      (replayed.entities, &heirs),
      SealedNamespace {
        checked,
        link_state: replayed.link_state,
        linked_recreated_specials,
        modes,
        xattrs,
      },
      pace,
    )
    .await,
  )
}

/// Namespace emissions passed into [`sealed`].
struct SealedNamespace {
  checked: Checked,
  link_state: BTreeMap<String, LinkState>,
  linked_recreated_specials: BTreeSet<String>,
  modes: Vec<(String, u32)>,
  xattrs: Vec<XattrEmission>,
}

/// The document and plan of what was composed: the hard links' emissions, the seal, the IPC nodes' and the copies'
/// operations.
async fn sealed(
  index: &BaseIndex<'_>,
  journal: &[VolumeOp],
  files: (Vec<Entity>, &BTreeMap<usize, String>),
  namespace: SealedNamespace,
  pace: &Ticks,
) -> (OpsDoc, PostStatePlan) {
  let SealedNamespace {
    checked: Checked {
      specials,
      directories,
      symlinks,
      ..
    },
    link_state,
    linked_recreated_specials,
    modes,
    xattrs,
  } = namespace;
  let hardlinks = link_emissions(index, link_state, pace).await;
  let mut plan = PostStatePlan::new();
  let mut doc = seal(
    files,
    (directories, modes, symlinks, xattrs, hardlinks),
    &mut plan,
    pace,
  )
  .await;
  specials
    .emit(&mut doc, &linked_recreated_specials, pace)
    .await;
  emit_copies(&mut doc, journal, pace).await;
  (doc, plan)
}

/// The modes and xattrs composed ([`compose_modes`], [`compose_xattrs`]) over what is present at the seal.
async fn attributes(
  index: &BaseIndex<'_>,
  journal: &[VolumeOp],
  present: (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
  events: &BTreeMap<usize, MetaEvent>,
  pace: &Ticks,
) -> Result<(Vec<(String, u32)>, Vec<XattrEmission>), DeriveError> {
  let modes = compose_modes(index, journal, present, events, pace).await?;
  let xattrs = compose_xattrs(index, journal, present, events, pace).await?;
  Ok((modes, xattrs))
}

/// What a composition checks and composes before it replays files and hard links: the IPC nodes,
/// symlink paths, directories, and symlinks, each refusal typed.
struct Checked {
  /// The IPC nodes' composition.
  specials: crate::special::Composition,
  /// The paths the increment treats as symlinks.
  sym_paths: BTreeSet<String>,
  /// The directories it declares.
  directories: Vec<DirectoryEmission>,
  /// The symlinks it declares.
  symlinks: Vec<SymlinkEmission>,
}

impl Checked {
  /// `journal` checked and composed over `base`, a unit an entry or an operation.
  async fn of(
    base: &Base,
    index: &BaseIndex<'_>,
    journal: &[VolumeOp],
    pace: &Ticks,
  ) -> Result<Checked, DeriveError> {
    let specials =
      crate::special::Composition::of(base, (&index.link_targets, journal), pace).await?;
    check_copies(journal, pace).await?;
    let sym_paths = symlink_paths(base, journal, pace).await;
    check_no_file_directory_collision(index, journal, (&sym_paths, &specials.paths), pace).await?;
    let directories = compose_directories(index, journal, pace).await?;
    let symlinks = compose_symlinks(index, journal, &sym_paths, pace).await?;
    Ok(Checked {
      specials,
      sym_paths,
      directories,
      symlinks,
    })
  }
}

/// Recreated base special paths still named by a standing hard link at seal, paced one link entry
/// a unit (`A-947` Round-37 `R36-P3`; returns in O(1) when no base special was recreated).
async fn linked_recreated_specials(
  recreated: &BTreeMap<String, crate::special::SpecialNode>,
  link_nodes: &LinkedNodes,
  pace: &Ticks,
) -> BTreeSet<String> {
  let mut linked = BTreeSet::new();
  if recreated.is_empty() {
    return linked;
  }
  for node in link_nodes.values() {
    pace.tick().await;
    if let Some(origin) = node.as_deref()
      && recreated.contains_key(origin)
    {
      linked.insert(origin.to_owned());
    }
  }
  linked
}

/// Copies `paths` into a fresh set, a path a unit (`A-947` Round-37 `R36-P3`).
async fn copy_paths_paced(paths: &BTreeSet<String>, pace: &Ticks) -> BTreeSet<String> {
  let mut copied = BTreeSet::new();
  for path in paths {
    pace.tick().await;
    copied.insert(path.clone());
  }
  copied
}

/// Filters `renamed_away` to paths not re-occupied by `survivors`, a path a unit (`A-947`
/// Round-26 `R25-P4`, Round-37 `R36-P3`).
async fn absent_renamed_away(
  renamed_away: BTreeSet<String>,
  survivors: &BTreeSet<String>,
  pace: &Ticks,
) -> BTreeSet<String> {
  let mut kept = BTreeSet::new();
  for path in renamed_away {
    pace.tick().await;
    if !survivors.contains(&path) {
      kept.insert(path);
    }
  }
  kept
}

/// Records one live entity into `survivors`, `renamed_away`, and `recreated_base` at seal.
fn record_live_entity(
  index: &BaseIndex<'_>,
  entity: &Entity,
  (survivors, renamed_away, recreated_base): (
    &mut BTreeSet<String>,
    &mut BTreeSet<String>,
    &mut BTreeSet<String>,
  ),
) {
  survivors.insert(entity.final_path.clone());
  match &entity.origin {
    Some(origin) if origin != &entity.final_path => {
      renamed_away.insert(origin.clone());
    }
    None
      if index.files.contains_key(entity.final_path.as_str())
        || index.hardlinks.contains_key(entity.final_path.as_str()) =>
    {
      recreated_base.insert(entity.final_path.clone());
    }
    _ => {}
  }
}

/// The files present at seal, a unit an entity or a base file: the live entities' final paths, base files no entity
/// ever touched (still present, e.g. a base file that was only chmod'd) and the surviving IPC nodes; the base paths
/// live files were renamed away from; and base file/hardlink paths recreated as fresh new inodes.
async fn present_at_seal(
  base: &Base,
  index: &BaseIndex<'_>,
  entities: &[Entity],
  (special_survivors, linked_recreated_specials): (&BTreeSet<String>, &BTreeSet<String>),
  pace: &Ticks,
) -> (BTreeSet<String>, BTreeSet<String>, BTreeSet<String>) {
  let mut entity_origins: BTreeSet<&str> = BTreeSet::new();
  let mut survivors: BTreeSet<String> = BTreeSet::new();
  let mut renamed_away: BTreeSet<String> = BTreeSet::new();
  let mut recreated_base = copy_paths_paced(linked_recreated_specials, pace).await;
  for entity in entities {
    pace.tick().await;
    if let Some(origin) = entity.origin.as_deref() {
      entity_origins.insert(origin);
    }
    if entity.live {
      record_live_entity(
        index,
        entity,
        (&mut survivors, &mut renamed_away, &mut recreated_base),
      );
    }
  }
  untouched(
    base,
    &entity_origins,
    special_survivors,
    (&mut survivors, pace),
  )
  .await;
  // A renamed-away base path subsequently re-occupied by a fresh or moved live entity is present
  // at seal, so metadata (`SetMode`/`SetXattr`) on the occupying survivor composes cleanly (`A-947`
  // Round-26 `R25-P4`).
  let renamed_away = absent_renamed_away(renamed_away, &survivors, pace).await;
  (survivors, renamed_away, recreated_base)
}

/// The base files no entity came from and the surviving IPC nodes, added to `survivors`, a unit a path.
async fn untouched(
  base: &Base,
  entity_origins: &BTreeSet<&str>,
  special_survivors: &BTreeSet<String>,
  (survivors, pace): (&mut BTreeSet<String>, &Ticks),
) {
  for (path, _) in &base.files {
    pace.tick().await;
    if !entity_origins.contains(path.as_str()) {
      survivors.insert(path.clone());
    }
  }
  for path in special_survivors {
    pace.tick().await;
    survivors.insert(path.clone());
  }
}

/// Whether `path` lies in `root`'s tree: `root` itself or beneath it; every path, for the root (the empty path).
fn within(path: &str, root: &str) -> bool {
  root.is_empty()
    || path == root
    || path
      .strip_prefix(root)
      .is_some_and(|rest| rest.starts_with('/'))
}

/// Refuses a journal that names a path in a copy's destination tree before the copy (A-626 part 4). The base a
/// journal holding copies is composed against holds each copied tree where its copy puts it (`Green::base_for`), so an
/// earlier operation there would be composed against what the copy brings, not what it changed: owed
/// (`DeriveError::Unsupported`), as the deriver's other compositions over a reused name are.
async fn check_copies(journal: &[VolumeOp], pace: &Ticks) -> Result<(), DeriveError> {
  // Each name the journal has named so far, and where it was first named: a copy's refusal names the earliest
  // operation's name in its tree, as a scan of the operations before it found it, each lookup a range of the names.
  let mut named: BTreeMap<&str, usize> = BTreeMap::new();
  for (index, op) in journal.iter().enumerate() {
    pace.tick().await;
    if let VolumeOp::Copy { to, .. } = op {
      let mut earliest: Option<(usize, &str)> = None;
      for (name, at) in named.range(to.as_str()..) {
        pace.tick().await;
        if !name.starts_with(to.as_str()) {
          break;
        }
        if within(name, to) && earliest.is_none_or(|(first, _)| *at < first) {
          earliest = Some((*at, name));
        }
      }
      if let Some((_, name)) = earliest {
        return Err(DeriveError::Unsupported((*name).to_owned()));
      }
    }
    for (slot, name) in op.names().into_iter().enumerate() {
      if let Some(name) = name {
        named
          .entry(name)
          .or_insert(index.saturating_mul(2).saturating_add(slot));
      }
    }
  }
  Ok(())
}

/// Emits the journal's copies (A-626 part 4) by destination, so their order is not the journal's: each one `Copy`,
/// its destination the op's path, its source the `src`, the source's version the `at`, and `REPLACE` where it replaces
/// what its destination holds.
async fn emit_copies(doc: &mut OpsDoc, journal: &[VolumeOp], pace: &Ticks) {
  let mut copies: Vec<(&str, &str, u64, bool)> = Vec::new();
  for op in journal {
    pace.tick().await;
    if let VolumeOp::Copy {
      from,
      to,
      version,
      replace,
    } = op
    {
      copies.push((to.as_str(), from.as_str(), *version, *replace));
    }
  }
  let copies = crate::pace::sort_by(copies, pace, Ord::cmp).await;
  for (to, from, version, replace) in copies {
    pace.tick().await;
    let path = doc.paths.intern(to);
    let src = doc.paths.intern(from);
    doc.ops.push(Op {
      kind: OpKind::Copy,
      flags: if replace { crate::ops_doc::REPLACE } else { 0 },
      path,
      at: version,
      len: 0,
      src,
    });
  }
}

/// A directory the increment declares: a create or a remove.
enum DirectoryEmission {
  /// A new directory at this path.
  Made(String),
  /// A base directory removed at this path.
  Removed(String),
}

/// Refuses when any path is used across disjoint non-file/non-hardlink kinds this increment
/// (directory, symlink, or IPC node vs any other kind). Per-step transitions between regular files
/// and hard links after explicit `Unlink` or `Rename` are enforced dynamically by [`ReplayState`]
/// (`A-947` Round 25 `R24-P2` `B2c`, `R24-P5` `B4`).
async fn check_no_file_directory_collision(
  base: &BaseIndex<'_>,
  journal: &[VolumeOp],
  removals: (&BTreeSet<String>, &BTreeSet<String>),
  pace: &Ticks,
) -> Result<(), DeriveError> {
  let special_paths = removals.1;
  let intents = Intents::of(journal, removals, pace).await;
  let Intents {
    files,
    dirs,
    syms,
    links,
  } = &intents;
  let base_file = |path: &str| base.files.contains_key(path);
  let base_dir = |path: &str| base.dirs.contains(path);
  let base_sym = |path: &str| base.symlinks.contains_key(path);
  let base_link = |path: &str| base.hardlinks.contains_key(path);
  let any_kind = |path: &str| {
    files.contains(path)
      || dirs.contains(path)
      || syms.contains(path)
      || links.contains(path)
      || base_file(path)
      || base_dir(path)
      || base_sym(path)
      || base_link(path)
  };
  let kind_conflict = DeriveError::PathKindConflict;
  let file_and_dir = DeriveError::PathIsFileAndDirectory;
  let specials = special_paths.iter().map(String::as_str);
  refuse_any(specials, any_kind, kind_conflict, pace).await?;
  // A file operation must not fall on a base directory or symlink; live hard-link collisions are
  // checked per step in `ReplayState`.
  let on_dir = |path: &str| dirs.contains(path) || base_dir(path) || base_sym(path);
  refuse_any(files.iter().copied(), on_dir, file_and_dir, pace).await?;
  // A directory operation must not fall on a base file or symlink, nor share a path with one.
  let on_file = |path: &str| files.contains(path) || base_file(path) || base_sym(path);
  refuse_any(dirs.iter().copied(), on_file, file_and_dir, pace).await?;
  // A symlink create must not fall on a base file, directory, or hard link, nor share a path with
  // a file, directory, or hard-link operation.
  let sym_clash = |path: &str| {
    files.contains(path)
      || dirs.contains(path)
      || links.contains(path)
      || base_file(path)
      || base_dir(path)
      || base_link(path)
  };
  refuse_any(syms.iter().copied(), sym_clash, kind_conflict, pace).await?;
  let link_clash = |path: &str| dirs.contains(path) || base_dir(path) || base_sym(path);
  refuse_any(links.iter().copied(), link_clash, kind_conflict, pace).await
}

/// The first of `paths` that `clashes`, refused as `refusal` names it, a unit a path.
async fn refuse_any<'p>(
  paths: impl Iterator<Item = &'p str>,
  clashes: impl Fn(&str) -> bool,
  refusal: fn(String) -> DeriveError,
  pace: &Ticks,
) -> Result<(), DeriveError> {
  for path in paths {
    pace.tick().await;
    if clashes(path) {
      return Err(refusal(path.to_owned()));
    }
  }
  Ok(())
}

/// The paths a journal's operations use as each kind ([`check_no_file_directory_collision`]).
struct Intents<'j> {
  /// The paths a file operation names.
  files: BTreeSet<&'j str>,
  /// The paths a directory is made or removed at.
  dirs: BTreeSet<&'j str>,
  /// The paths a symlink is made at.
  syms: BTreeSet<&'j str>,
  /// The paths a hard link is made at.
  links: BTreeSet<&'j str>,
}

impl<'j> Intents<'j> {
  /// `journal`'s paths by kind, an operation a unit: an unlink of a path a symlink or IPC node
  /// composition removes (`removals`) is that removal, not a file operation.
  async fn of(
    journal: &'j [VolumeOp],
    (sym_paths, special_paths): (&BTreeSet<String>, &BTreeSet<String>),
    pace: &Ticks,
  ) -> Intents<'j> {
    let mut intents = Intents {
      files: BTreeSet::new(),
      dirs: BTreeSet::new(),
      syms: BTreeSet::new(),
      links: BTreeSet::new(),
    };
    for op in journal {
      pace.tick().await;
      match op {
        VolumeOp::Mkdir { path } | VolumeOp::Rmdir { path } => {
          intents.dirs.insert(path);
        }
        VolumeOp::Symlink { path, .. } => {
          intents.syms.insert(path);
        }
        VolumeOp::Link { path, .. } => {
          intents.links.insert(path);
        }
        VolumeOp::Rename { from, to } => {
          intents.files.insert(from);
          intents.files.insert(to);
        }
        VolumeOp::Unlink { path }
          if sym_paths.contains(path.as_str()) || special_paths.contains(path) => {}
        other => {
          intents.files.extend(other.single_path());
        }
      }
    }
    intents
  }
}

/// Composes the directory operations into a create or remove per touched directory path: a base
/// directory removed is a `Rmdir`; a new directory that survives is a `Mkdir`; a mkdir then an
/// rmdir cancels, and a base directory removed then recreated is unchanged (directories have no
/// content). A mkdir over a present directory, or an rmdir of an absent one, is a typed refusal.
async fn compose_directories(
  base: &BaseIndex<'_>,
  journal: &[VolumeOp],
  pace: &Ticks,
) -> Result<Vec<DirectoryEmission>, DeriveError> {
  let mut present: BTreeMap<String, bool> = BTreeMap::new();
  for op in journal {
    pace.tick().await;
    let (path, making) = match op {
      VolumeOp::Mkdir { path } => (path, true),
      VolumeOp::Rmdir { path } => (path, false),
      _ => continue,
    };
    let base_is_dir = base.dirs.contains(path.as_str());
    let here = present.entry(path.clone()).or_insert(base_is_dir);
    if making {
      if *here {
        return Err(DeriveError::MkdirOverExisting(path.clone()));
      }
      *here = true;
    } else {
      if !*here {
        return Err(DeriveError::RmdirMissing(path.clone()));
      }
      *here = false;
    }
  }
  let mut emissions = Vec::new();
  for (path, here) in present {
    pace.tick().await;
    let base_is_dir = base.dirs.contains(path.as_str());
    if here && !base_is_dir {
      emissions.push(DirectoryEmission::Made(path));
    } else if !here && base_is_dir {
      emissions.push(DirectoryEmission::Removed(path));
    }
  }
  Ok(emissions)
}

/// One surviving file's emission: what it declares and the bytes it contributes to the post-state.
struct Emission {
  /// The file's final path.
  final_path: String,
  /// The rename source, when this file was renamed from another path.
  source: Option<String>,
  /// Whether this file was created this increment (declares a `Create`).
  created: bool,
  /// The composed content net ops (their `src` the run's offset in the final file until laid into the post-state at
  /// emit, [`push_content`]).
  ops: Vec<Op>,
}

/// Collects sorted, deduplicated base paths to unlink: a gone base path is unlinked only when no
/// live entity carries that base origin (`A-947` Round-30 `R29-M2`) and either no surviving file
/// occupies it or `must_unlink` is set beside a fresh (`origin: None`) `Create` (`A-947` Round-31
/// `R30-M1`, never emitting `Unlink(origin)` beside a non-fresh `Rename(a -> origin)`).
async fn collect_unlinks(
  gone: Vec<(String, bool)>,
  (survivors, fresh_survivors, live_origins): (
    &BTreeSet<String>,
    &BTreeSet<String>,
    &BTreeSet<String>,
  ),
  pace: &Ticks,
) -> Vec<String> {
  let mut removed: Vec<String> = Vec::new();
  for (origin, must_unlink) in gone {
    pace.tick().await;
    let covered =
      survivors.contains(&origin) && !(must_unlink && fresh_survivors.contains(&origin));
    if !live_origins.contains(&origin) && !covered {
      removed.push(origin);
    }
  }
  sorted_names(removed, pace).await
}

/// Classifies the sealed entity set into the surviving files' emissions and the base paths to
/// unlink. A base file edited to no net change is dropped (so a touched-then-reverted file leaves
/// no trace and the identity stays minimal); a gone base path is unlinked only when no live entity
/// still carries that base origin (preventing contradictory `Unlink(origin)` + `Rename(origin ->
/// dst)` after recreating and renaming a base file, `A-947` Round-30 `R29-M2`) and either no
/// surviving file occupies it or `must_unlink` is set beside a fresh `origin: None` `Create`
/// (`A-947` Round-31 `R30-M1`: a rename or content replacement onto that path covers its removal).
/// A gone base file whose writes a link inherits (`heirs`, by entity index, [`heirs_of_writes`])
/// is also an emission at that link: the writes, which the seal reads there (A-669).
async fn classify(
  entities: Vec<Entity>,
  heirs: &BTreeMap<usize, String>,
  pace: &Ticks,
) -> (Vec<Emission>, Vec<String>) {
  let mut emissions: Vec<Emission> = Vec::new();
  let mut survivors: BTreeSet<String> = BTreeSet::new();
  let mut fresh_survivors: BTreeSet<String> = BTreeSet::new();
  let mut live_origins: BTreeSet<String> = BTreeSet::new();
  let mut gone: Vec<(String, bool)> = Vec::new();
  for (index, entity) in entities.into_iter().enumerate() {
    pace.tick().await;
    if let Some(heir) = heirs.get(&index) {
      let (ops, _) = compose_content_sized(entity.base_len, &entity.content);
      emissions.push(Emission {
        final_path: heir.clone(),
        source: None,
        created: false,
        ops,
      });
    }
    if entity.live {
      survivors.insert(entity.final_path.clone());
      if entity.origin.is_none() {
        fresh_survivors.insert(entity.final_path.clone());
      }
      live_origins.extend(entity.origin.iter().cloned());
      emissions.extend(survivor_emission(entity));
    } else if let Some(origin) = entity.origin {
      gone.push((origin, entity.must_unlink));
    }
  }
  let removed = collect_unlinks(gone, (&survivors, &fresh_survivors, &live_origins), pace).await;
  (emissions, removed)
}

/// A live entity's emission: none for a base file edited to no net change.
fn survivor_emission(entity: Entity) -> Option<Emission> {
  let (ops, _) = compose_content_sized(entity.base_len, &entity.content);
  let created = entity.origin.is_none();
  let renamed = matches!(&entity.origin, Some(origin) if origin != &entity.final_path);
  if !created && !renamed && ops.is_empty() {
    return None;
  }
  let source = if renamed { entity.origin } else { None };
  Some(Emission {
    final_path: entity.final_path,
    source,
    created,
    ops,
  })
}

/// `names` sorted and deduplicated, a unit a name (A-752): what `sort_unstable` then `dedup` gave.
async fn sorted_names(names: Vec<String>, pace: &Ticks) -> Vec<String> {
  let sorted = crate::pace::sort_by(names, pace, Ord::cmp).await;
  let mut unique: Vec<String> = Vec::with_capacity(sorted.len());
  for name in sorted {
    pace.tick().await;
    if unique.last() != Some(&name) {
      unique.push(name);
    }
  }
  unique
}

/// Every path the document names — the emissions' final paths, their rename sources, the removed
/// paths, and the directory paths — sorted and deduplicated, so the path table is sorted and the
/// indices are stable (a rename's source index is a table index, which the sorted table keeps
/// valid).
async fn document_names(
  (emissions, removed): (&[Emission], &[String]),
  (directories, modes, symlinks, xattrs, hardlinks): NamespaceRefs<'_>,
  pace: &Ticks,
) -> Vec<String> {
  let mut names: Vec<String> = Vec::new();
  for emission in emissions {
    pace.tick().await;
    names.push(emission.final_path.clone());
    names.extend(emission.source.iter().cloned());
  }
  for path in removed {
    pace.tick().await;
    names.push(path.clone());
  }
  directory_names((directories, modes), &mut names, pace).await;
  link_names((symlinks, xattrs, hardlinks), &mut names, pace).await;
  sorted_names(names, pace).await
}

/// The names the directories and modes declare, added to `names`, a unit an emission.
async fn directory_names(
  (directories, modes): (&[DirectoryEmission], &[(String, u32)]),
  names: &mut Vec<String>,
  pace: &Ticks,
) {
  for directory in directories {
    pace.tick().await;
    let (DirectoryEmission::Made(path) | DirectoryEmission::Removed(path)) = directory;
    names.push(path.clone());
  }
  for (path, _) in modes {
    pace.tick().await;
    names.push(path.clone());
  }
}

/// The names the symlinks, xattrs and hard links declare, added to `names`, a unit an emission.
async fn link_names(
  (symlinks, xattrs, hardlinks): (&[SymlinkEmission], &[XattrEmission], &[LinkEmission]),
  names: &mut Vec<String>,
  pace: &Ticks,
) {
  for symlink in symlinks {
    pace.tick().await;
    match symlink {
      SymlinkEmission::Made(path, target) => names.extend([path.clone(), target.clone()]),
      SymlinkEmission::Removed(path) => names.push(path.clone()),
    }
  }
  for xattr in xattrs {
    pace.tick().await;
    let (XattrEmission::Set(path, name, _) | XattrEmission::Removed(path, name)) = xattr;
    names.extend([path.clone(), name.clone()]);
  }
  for link in hardlinks {
    pace.tick().await;
    match link {
      LinkEmission::Made(path, target, _) => names.extend([path.clone(), target.clone()]),
      LinkEmission::Removed(path) => names.push(path.clone()),
    }
  }
}

/// The namespace emissions a document names, borrowed: directories, modes, symlinks, xattrs and hard links.
type NamespaceRefs<'n> = (
  &'n [DirectoryEmission],
  &'n [(String, u32)],
  &'n [SymlinkEmission],
  &'n [XattrEmission],
  &'n [LinkEmission],
);

/// The namespace operations [`emit_namespace`] lays: the removed base files, directories, modes, symlinks and hard
/// links.
type NamespaceOps = (
  Vec<String>,
  Vec<DirectoryEmission>,
  Vec<(String, u32)>,
  Vec<SymlinkEmission>,
  Vec<LinkEmission>,
);

/// Emits the namespace operations — unlinks of removed base files, directory create/remove, mode
/// changes, and symlink create/remove — into the document, resolving each path to its table index.
async fn emit_namespace(
  doc: &mut OpsDoc,
  names: &[String],
  (removed, directories, modes, symlinks, hardlinks): NamespaceOps,
  pace: &Ticks,
) {
  for origin in removed {
    pace.tick().await;
    doc
      .ops
      .push(namespace_op(OpKind::Unlink, index_in(names, &origin)));
  }
  for directory in directories {
    pace.tick().await;
    let op = match directory {
      DirectoryEmission::Made(path) => namespace_op(OpKind::Mkdir, index_in(names, &path)),
      DirectoryEmission::Removed(path) => namespace_op(OpKind::Rmdir, index_in(names, &path)),
    };
    doc.ops.push(op);
  }
  for (path, mode) in modes {
    pace.tick().await;
    doc.ops.push(set_mode_op(index_in(names, &path), mode));
  }
  emit_links(doc, names, (symlinks, hardlinks), pace).await;
}

/// The symlink and hard link operations laid into `doc`, a unit an emission.
async fn emit_links(
  doc: &mut OpsDoc,
  names: &[String],
  (symlinks, hardlinks): (Vec<SymlinkEmission>, Vec<LinkEmission>),
  pace: &Ticks,
) {
  for symlink in symlinks {
    pace.tick().await;
    let op = match symlink {
      SymlinkEmission::Made(path, target) => {
        symlink_op(index_in(names, &path), index_in(names, &target))
      }
      SymlinkEmission::Removed(path) => namespace_op(OpKind::Unlink, index_in(names, &path)),
    };
    doc.ops.push(op);
  }
  for link in hardlinks {
    pace.tick().await;
    let op = match link {
      LinkEmission::Made(path, target, origin) => {
        let node = doc.nodes.intern(NodeRef {
          path: index_in(names, &target),
          origin,
        });
        link_op(index_in(names, &path), node)
      }
      LinkEmission::Removed(path) => namespace_op(OpKind::Unlink, index_in(names, &path)),
    };
    doc.ops.push(op);
  }
}

/// A name's index: its place among the sorted `names`; one not among them is `u64::MAX`, which names no path, never
/// another's (A-621: a 16-bit index answered `u16::MAX`, the 65,536th name's, for both).
fn index_in(names: &[String], name: &str) -> u64 {
  names
    .binary_search_by(|candidate| candidate.as_str().cmp(name))
    .map_or(u64::MAX, |position| {
      u64::try_from(position).unwrap_or(u64::MAX)
    })
}

/// The namespace emissions a seal lays out besides the files: directories, modes, symlinks, xattrs and hard links.
type Namespace = (
  Vec<DirectoryEmission>,
  Vec<(String, u32)>,
  Vec<SymlinkEmission>,
  Vec<XattrEmission>,
  Vec<LinkEmission>,
);

async fn seal(
  (entities, heirs): (Vec<Entity>, &BTreeMap<usize, String>),
  (directories, modes, symlinks, xattrs, hardlinks): Namespace,
  plan: &mut PostStatePlan,
  pace: &Ticks,
) -> OpsDoc {
  let (emissions, removed) = classify(entities, heirs, pace).await;
  let names = document_names(
    (&emissions, &removed),
    (&directories, &modes, &symlinks, &xattrs, &hardlinks),
    pace,
  )
  .await;
  let mut doc = OpsDoc::new();
  for name in &names {
    pace.tick().await;
    doc.paths.intern(name);
  }
  let region_offset = emit_files(&mut doc, &names, (emissions, plan), pace).await;
  emit_xattrs(&mut doc, &names, (xattrs, region_offset), pace).await;
  emit_namespace(
    &mut doc,
    &names,
    (removed, directories, modes, symlinks, hardlinks),
    pace,
  )
  .await;
  doc.canonicalize_paced(pace).await;
  doc
}

/// The files' operations laid into `doc`, a unit an emission, in sorted final-path order: the post-state's runs follow
/// it, each at the next offset, planned in `plan`. The offset past the last run.
async fn emit_files(
  doc: &mut OpsDoc,
  names: &[String],
  (emissions, plan): (Vec<Emission>, &mut PostStatePlan),
  pace: &Ticks,
) -> u64 {
  let emissions =
    crate::pace::sort_by(emissions, pace, |a, b| a.final_path.cmp(&b.final_path)).await;
  let mut region_offset = 0u64;
  for emission in emissions {
    pace.tick().await;
    let destination = index_in(names, &emission.final_path);
    if let Some(source) = &emission.source {
      doc
        .ops
        .push(rename_op(destination, index_in(names, source)));
    } else if emission.created {
      doc.ops.push(namespace_op(OpKind::Create, destination));
    }
    push_content(doc, emission.ops, destination, (&mut region_offset, plan));
  }
  region_offset
}

/// The xattr operations laid into `doc`, a unit an emission: a set's value in the post-state after the file content,
/// from `region_offset`, in sorted order.
async fn emit_xattrs(
  doc: &mut OpsDoc,
  names: &[String],
  (xattrs, mut region_offset): (Vec<XattrEmission>, u64),
  pace: &Ticks,
) {
  for xattr in xattrs {
    pace.tick().await;
    let op = match xattr {
      XattrEmission::Set(path, name, value) => {
        let value_len = value.len() as u64;
        let op = set_xattr_op(
          index_in(names, &path),
          index_in(names, &name),
          region_offset,
          value_len,
        );
        region_offset = region_offset.saturating_add(value_len);
        op
      }
      XattrEmission::Removed(path, name) => {
        remove_xattr_op(index_in(names, &path), index_in(names, &name))
      }
    };
    doc.ops.push(op);
  }
}

/// Pushes a file's content ops into the document, setting their path index and giving each content-adding op the
/// next post-state offset at `cursor`, its offset in the work's file (the deriver's `src`) planned under it.
fn push_content(
  doc: &mut OpsDoc,
  ops: Vec<Op>,
  index: u64,
  (cursor, plan): (&mut u64, &mut PostStatePlan),
) {
  for mut op in ops {
    op.path = index;
    if adds_content(op.kind) {
      plan.insert(*cursor, op.src);
      op.src = *cursor;
      *cursor = cursor.saturating_add(op.len);
    }
    doc.ops.push(op);
  }
}

#[cfg(test)]
mod tests;
