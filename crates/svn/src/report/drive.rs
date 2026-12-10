//! The editor drive that answers a finished report (§4.17.4 "4. Reads", the reporter, piece 7's
//! third part; A-616, its second part): the calls of Subversion's delta editor (`svn_delta.h`'s
//! `svn_delta_editor_t`) in the order `reporter.c` makes them, one value a call, and [`Drive`],
//! which makes them.
//!
//! One drive feeds every protocol that answers a report: ra_svn writes each call as `editorp.c`'s
//! command ([`super::editor`]), and HTTP writes it as `mod_dav_svn`'s `reports/update.c` does
//! (A-627's `dav::Drive`). So a call carries the editor's own arguments and the raw facts of the
//! node it names, never one protocol's words.
//!
//! The order a drive keeps, `reporter.c`'s (`drive`, `delta_dirs`, `update_entry`,
//! `delta_proplists`, `delta_files`; Subversion's `1.14.x` at `d434dc14`, 1.15.0 alike):
//! - [`Call::TargetRevision`], then [`Call::OpenRoot`];
//! - inside an open directory: [`Call::Delete`] and [`Call::Absent`] of its entries, and
//!   [`Call::Open`] or [`Call::Add`] of one, which opens it until its close;
//! - a node's properties ([`Call::ChangeProperty`]) right after its open or add, before anything
//!   inside it: the entry properties first, then the lock token's removal, then its own;
//! - a file's text last before its close: [`Call::ApplyTextDelta`], each [`Call::Window`] in order,
//!   then [`Call::TextDeltaEnd`];
//! - [`Call::CloseFile`] and [`Call::CloseDirectory`], innermost first, then [`Call::CloseEdit`];
//!   or [`Call::AbortEdit`] wherever the drive meets a refusal.
//!
//! So the nodes open at any moment are a stack, and a property change applies to the innermost one
//! still open.
//!
//! **The drive.** [`Drive`] walks the report and the two revisions as `reporter.c` does, over the
//! index (A-553) for every node's identity, kind, created revision, text and property list, the
//! green ([`Repository`]) for directories' entries, property lists, revision properties and texts,
//! A-602's lock table for the locks held ([`Sources::locks`] at [`Sources::now`], the one record of
//! a repository's locks, which a commit's and the lock verbs' checks read too), and the rules its
//! principal reads by ([`Sources::rules`],
//! the session's one read rule, which its read commands ask too). Its walk is an explicit stack of
//! frames, never recursion, so the depth of a path is data, not stack: the
//! anchor, each directory being compared (`delta_dirs`), each file being sent (`delta_files`). The
//! report's paths are read as `reporter.c` reads its spill buffer: one ahead, each consumed by the
//! directory it falls beneath (`fetch_path_info`, `skip_path_info`, `any_path_info`).
//!
//! **Bounded work.** A step does one bounded thing: one directory's entries read and its properties
//! compared, one entry of a directory decided, one deletion found, one node's properties, one
//! window of a text. [`Drive::next`] takes the steps its caller allows and pauses when they are
//! spent, so a large unchanged directory never holds the shard.
//!
//! **Where it differs from `svnserve`**, each in what a client reads alike:
//! - a directory's deletions and a node's own properties come in name order, where `svnserve`'s
//!   come in APR's per-table seeded hash order (three recordings of one repository gave three);
//! - property lists and texts are compared by their content identity, where FSFS compares a
//!   representation's place unless asked strictly (`svn_fs_props_changed`): a property list changed
//!   and changed back is the same list here, as rep-sharing makes a text.
//!
//! **Texts.** A changed text's windows are Subversion's deltifier's against the client's base
//! (A-652's [`deltas`](crate::svndiff::deltas), `txdelta_next_window` and `xdelta.c`), a window of up
//! to 102,400 bytes at a time, the very windows a stock server sends, stored or computed; an added
//! text's are new data.
//!
//! No I/O, no clock, no randomness, no panic.

pub mod batch;
#[cfg(test)]
pub(crate) mod green;
pub(crate) mod history;
pub mod replay;
#[cfg(test)]
pub(crate) mod tests;

pub use batch::{
  BatchEncodeError, BatchFileKind, BatchFileSpec, BatchFileWireInput, BatchOp, BatchSharedMeta,
  CollectedFusedBatch, CollectedWireBatch, FILE_WIRE_ENVELOPE_BYTES, FusedBatchOp, FusedFileSpec,
  PreparedBatchOp, RaSvnDriveEncoder, encode_batch_file_wire, encode_batch_ops_wire,
  encode_fused_file_into_slice, encode_fused_file_with_text, report_encoding,
};

use super::{Depth, PathInfo, Report, join_fspath, join_relpath};
use crate::authz::{PrincipalRules, may_read};
use crate::index::{
  ContentIdentity, DIR_MAP_FANOUT, DirDiff, Index, IndexRefusal, Node, NodeId, NodeKind,
  NodeRevisionId, PropertyList, Revision, Text,
};
use crate::lock::{AprTime, LockTable};
use crate::reads::{Repository, Wanted};
use crate::svndiff::{
  Compression, Encoder, Instruction, Made, Version, WINDOW_LIMIT, Window, WindowMaking,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;

/// The facts of the node an [`Call::OpenRoot`], [`Call::Open`] or [`Call::Add`] names, as the
/// repository holds them in the drive's target revision: what a protocol derives its own words from
/// (`update.c`'s checked-in href from the path and the created revision, an added directory's
/// `bc-url` from the path and the target revision, an added file's `sha1-checksum`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts<'a> {
  /// The node's path in the target revision, as the repository names it (`/trunk/a.txt`).
  pub repository_path: &'a str,
  /// The revision the node at that path was created in (`svn_fs_node_created_rev`).
  pub created_revision: Revision,
  /// A file's SHA-1 (`svn_fs_file_checksum`); none for a directory.
  pub sha1: Option<[u8; 20]>,
}

/// One call of the editor drive, with the editor's own arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call<'a> {
  /// `set_target_revision`: the revision the edit brings the working copy to.
  TargetRevision(Revision),
  /// `open_root`: the edit's root, the report's anchor, at the revision the client reported.
  OpenRoot {
    /// The anchor's revision in the working copy; none when the editor's caller gives none.
    base: Option<Revision>,
    /// The anchor in the target revision.
    node: Facts<'a>,
  },
  /// `open_directory` or `open_file`: an entry of the innermost open directory, changed.
  Open {
    /// Which of the two.
    kind: NodeKind,
    /// The editor path from the edit's root (`dir/b.txt`), as ra_svn sends it.
    path: &'a str,
    /// The entry's revision in the working copy.
    base: Option<Revision>,
    /// The entry in the target revision.
    node: Facts<'a>,
  },
  /// `add_directory` or `add_file`: an entry of the innermost open directory, new to the working
  /// copy.
  Add {
    /// Which of the two.
    kind: NodeKind,
    /// The editor path from the edit's root.
    path: &'a str,
    /// The copy source the client may fetch the entry's base from, when the client asked for
    /// copy sources and the entry has one it may read.
    copy_from: Option<(&'a str, Revision)>,
    /// The entry in the target revision.
    node: Facts<'a>,
  },
  /// `delete_entry`: an entry of the innermost open directory, gone.
  Delete {
    /// The editor path from the edit's root.
    path: &'a str,
    /// The revision it was deleted in (`svn_repos_deleted_rev`), when the drive found one.
    revision: Option<Revision>,
  },
  /// `absent_directory` or `absent_file`: an entry of the innermost open directory the principal
  /// may not read.
  Absent {
    /// Which of the two.
    kind: NodeKind,
    /// The editor path from the edit's root.
    path: &'a str,
  },
  /// `change_dir_prop` or `change_file_prop` on the innermost open node.
  ChangeProperty {
    /// The property's name.
    name: &'a str,
    /// Its new value; none removes it.
    value: Option<&'a [u8]>,
  },
  /// The four `svn:entry:*` properties of the innermost open node (`committed-rev`,
  /// `committed-date`, `last-author`, `uuid`), emitted together without per-property heap
  /// allocation.
  EntryProperties {
    /// `svn:entry:committed-rev`.
    committed_rev: Revision,
    /// `svn:entry:committed-date`: `Some(Some)` sets, `Some(None)` removes, `None` omits.
    committed_date: Option<Option<&'a [u8]>>,
    /// `svn:entry:last-author`: `Some(Some)` sets, `Some(None)` removes, `None` omits.
    last_author: Option<Option<&'a [u8]>>,
    /// `svn:entry:uuid`.
    uuid: &'a [u8],
  },
  /// `apply_textdelta` on the innermost open node, a file: its windows follow.
  ApplyTextDelta {
    /// The MD5 of the text the delta applies to; none for an added file's first text.
    base_md5: Option<[u8; 16]>,
  },
  /// One window of the open delta, in order. The consumer encodes it in the svndiff version it
  /// negotiated.
  Window(&'a Window),
  /// A piece of the open delta's svndiff stream, already encoded in the drive's version
  /// ([`Drive::with_encoding`]; A-751): `bytes` of one of `svndiff.c`'s writes, `write` bytes in all,
  /// from `at` within it. Pieces come in order; a write's first piece has `at` 0 and its last ends
  /// at `write`. The update report's drive sends its windows this way, a window made and written a
  /// step at a time.
  DeltaPiece {
    /// The bytes of the whole write this piece is of.
    write: usize,
    /// Where this piece starts within it.
    at: usize,
    /// The piece.
    bytes: &'a [u8],
  },
  /// One uncompressed `svndiff0` simple-insertion window of a fulltext file, emitted directly from
  /// borrowed repository bytes without intermediate copying or per-1KiB fragmentation.
  SimpleInsertion {
    /// Whether the 4-byte `SVN\0` svndiff0 stream header precedes the window.
    header: bool,
    /// The raw target bytes (`1..=WINDOW_LIMIT`).
    bytes: &'a [u8],
  },
  /// The end of the open delta: the window handler's last call, with no window.
  TextDeltaEnd,
  /// `close_file` on the innermost open node, a file.
  CloseFile {
    /// The MD5 of the file's text in the target revision.
    md5: [u8; 16],
  },
  /// `close_directory` on the innermost open node, a directory.
  CloseDirectory,
  /// `close_edit`: every node closed, the edit complete.
  CloseEdit,
  /// `abort_edit`: the drive met a refusal, which its caller answers after this.
  AbortEdit,
}

/// `svn:entry:committed-rev`, the revision a node was created in.
/// Format: `svn_props.h` `SVN_PROP_ENTRY_COMMITTED_REV`.
pub(crate) const COMMITTED_REV: &str = "svn:entry:committed-rev";

/// `svn:entry:committed-date`, that revision's date.
/// Format: `svn_props.h` `SVN_PROP_ENTRY_COMMITTED_DATE`.
pub(crate) const COMMITTED_DATE: &str = "svn:entry:committed-date";

/// `svn:entry:last-author`, that revision's author.
/// Format: `svn_props.h` `SVN_PROP_ENTRY_LAST_AUTHOR`.
pub(crate) const LAST_AUTHOR: &str = "svn:entry:last-author";

/// `svn:entry:uuid`, the repository's identity.
/// Format: `svn_props.h` `SVN_PROP_ENTRY_UUID`.
pub(crate) const ENTRY_UUID: &str = "svn:entry:uuid";

/// `svn:entry:lock-token`, removed from a file whose lock is gone.
/// Format: `svn_props.h` `SVN_PROP_ENTRY_LOCK_TOKEN`.
const LOCK_TOKEN: &str = "svn:entry:lock-token";

/// The revision property holding a revision's date.
/// Format: `svn_props.h` `SVN_PROP_REVISION_DATE`.
const REVISION_DATE: &[u8] = b"svn:date";

/// The revision property holding a revision's author.
/// Format: `svn_props.h` `SVN_PROP_REVISION_AUTHOR`.
const REVISION_AUTHOR: &[u8] = b"svn:author";

/// The MD5 of no bytes: the checksum of a file without a text.
/// Format: RFC 1321 A.5, `MD5 ("") = d41d8cd98f00b204e9800998ecf8427e`.
const EMPTY_MD5: [u8; 16] = *b"\xd4\x1d\x8c\xd9\x8f\x00\xb2\x04\xe9\x80\x09\x98\xec\xf8\x42\x7e";

/// `SVN_ERR_FS_CORRUPT`, for a green and an index that disagree.
/// Format: the filesystem category's start, 160,000, plus 4 (`svn_error_codes.h`).
const SVN_ERR_FS_CORRUPT: u32 = 160_004;

/// `SVN_ERR_FS_PATH_SYNTAX`, for a target that names no directory to edit.
/// Format: the filesystem category's start plus 5 (`svn_error_codes.h`).
const SVN_ERR_FS_PATH_SYNTAX: u32 = 160_005;

/// `SVN_ERR_FS_NO_SUCH_REVISION`, for a revision past the youngest.
/// Format: the filesystem category's start plus 6 (`svn_error_codes.h`).
const SVN_ERR_FS_NO_SUCH_REVISION: u32 = 160_006;

/// `SVN_ERR_FS_NOT_FOUND`, for a reported path the repository does not hold.
/// Format: the filesystem category's start plus 13 (`svn_error_codes.h`).
const SVN_ERR_FS_NOT_FOUND: u32 = 160_013;

/// `SVN_ERR_AUTHZ_ROOT_UNREADABLE`, for an edit whose root the principal may not read.
/// Format: the authorization category's start, 220,000, plus 0 (`svn_error_codes.h`).
const SVN_ERR_AUTHZ_ROOT_UNREADABLE: u32 = 220_000;

/// A refusal the drive met, answered after its [`Call::AbortEdit`]: Subversion's error number and
/// its message as the C code formats it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveFailure {
  /// The error number.
  pub code: u32,
  /// The message.
  pub message: String,
}

impl DriveFailure {
  /// A green and an index that disagree.
  fn corrupt() -> Self {
    Self {
      code: SVN_ERR_FS_CORRUPT,
      message: String::from("Filesystem is corrupt"),
    }
  }

  /// A revision past the youngest, in FSFS's words (`svn_fs_revision_root`).
  fn no_such_revision(revision: Revision) -> Self {
    Self::of_index(&IndexRefusal::NoSuchRevision { revision })
  }

  /// The refusal of an index refusal, in FSFS's words where FSFS has them.
  fn of_index(refusal: &IndexRefusal) -> Self {
    match refusal {
      IndexRefusal::NoSuchRevision { revision } => Self {
        code: SVN_ERR_FS_NO_SUCH_REVISION,
        message: format!("No such revision {revision}"),
      },
      IndexRefusal::NotFound { path, revision } => Self {
        code: SVN_ERR_FS_NOT_FOUND,
        message: format!("File not found: revision {revision}, path '{path}'"),
      },
      _ => Self::corrupt(),
    }
  }
}

impl From<IndexRefusal> for DriveFailure {
  fn from(refusal: IndexRefusal) -> Self {
    Self::of_index(&refusal)
  }
}

/// Why a step of a drive stopped short (C2 stage B part 2): a refusal, which ends the drive, or a text's piece its
/// source reads asynchronously ([`Repository::fetchable`]), which the drive waits for, keeping everything it made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Halt {
  /// The refusal.
  Failed(DriveFailure),
  /// The piece waited for.
  Waiting(Wanted),
}

impl From<DriveFailure> for Halt {
  fn from(failure: DriveFailure) -> Self {
    Self::Failed(failure)
  }
}

impl From<IndexRefusal> for Halt {
  fn from(refusal: IndexRefusal) -> Self {
    Self::Failed(DriveFailure::of_index(&refusal))
  }
}

/// What [`Drive::next`] made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next<'a> {
  /// The next call.
  Call(Call<'a>),
  /// The steps given were spent before a call was ready: call again.
  Paused,
  /// A text's piece the repository reads asynchronously is waited for (C2 stage B part 2): fetched and made readable to
  /// the repository, the drive is called again and reads on from there.
  Waiting(Wanted),
  /// The drive has ended: closed, or aborted with [`Drive::failure`].
  Ended,
}

/// The facts of a node, owned while its call waits.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OwnedFacts {
  /// The node's repository path.
  repository_path: String,
  /// Its created revision.
  created_revision: Revision,
  /// A file's SHA-1.
  sha1: Option<[u8; 20]>,
}

impl OwnedFacts {
  /// The facts lent to a call.
  fn lent(&self) -> Facts<'_> {
    Facts {
      repository_path: &self.repository_path,
      created_revision: self.created_revision,
      sha1: self.sha1,
    }
  }
}

/// A call made and not yet lent, holding what it names.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Owned {
  /// [`Call::TargetRevision`].
  TargetRevision(Revision),
  /// [`Call::OpenRoot`].
  OpenRoot(Option<Revision>, OwnedFacts),
  /// [`Call::Open`].
  Open(NodeKind, String, Option<Revision>, OwnedFacts),
  /// [`Call::Add`].
  Add(NodeKind, String, Option<(String, Revision)>, OwnedFacts),
  /// [`Call::Delete`]: editor-relative path, canonical repository target path, and revision.
  Delete(String, String, Option<Revision>),
  /// [`Call::Absent`].
  Absent(NodeKind, String),
  /// [`Call::ChangeProperty`].
  ChangeProperty(String, Option<Vec<u8>>),
  /// [`Call::ApplyTextDelta`].
  ApplyTextDelta(Option<[u8; 16]>),
  /// [`Call::DeltaPiece`]: the write's length, the piece's start in it, and the piece.
  DeltaPiece(usize, usize, Vec<u8>),
  /// [`Call::TextDeltaEnd`].
  TextDeltaEnd,
  /// [`Call::CloseFile`].
  CloseFile([u8; 16]),
  /// [`Call::CloseDirectory`].
  CloseDirectory,
  /// [`Call::CloseEdit`].
  CloseEdit,
  /// [`Call::AbortEdit`].
  AbortEdit,
}

impl Owned {
  /// The call, lent.
  fn lent(&self) -> Call<'_> {
    match self {
      Self::TargetRevision(revision) => Call::TargetRevision(*revision),
      Self::OpenRoot(base, node) => Call::OpenRoot {
        base: *base,
        node: node.lent(),
      },
      Self::Open(kind, path, base, node) => Call::Open {
        kind: *kind,
        path,
        base: *base,
        node: node.lent(),
      },
      Self::Add(kind, path, copy_from, node) => Call::Add {
        kind: *kind,
        path,
        copy_from: copy_from
          .as_ref()
          .map(|(source, revision)| (source.as_str(), *revision)),
        node: node.lent(),
      },
      Self::Delete(path, _, revision) => Call::Delete {
        path,
        revision: *revision,
      },
      Self::Absent(kind, path) => Call::Absent { kind: *kind, path },
      Self::ChangeProperty(name, value) => Call::ChangeProperty {
        name,
        value: value.as_deref(),
      },
      Self::ApplyTextDelta(base_md5) => Call::ApplyTextDelta {
        base_md5: *base_md5,
      },
      Self::DeltaPiece(write, at, bytes) => Call::DeltaPiece {
        write: *write,
        at: *at,
        bytes,
      },
      Self::TextDeltaEnd => Call::TextDeltaEnd,
      Self::CloseFile(md5) => Call::CloseFile { md5: *md5 },
      Self::CloseDirectory => Call::CloseDirectory,
      Self::CloseEdit => Call::CloseEdit,
      Self::AbortEdit => Call::AbortEdit,
    }
  }
}

/// A node as a directory's entry names it (`svn_fs_dirent_t`), with the facts the drive compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dirent {
  /// Its kind.
  kind: NodeKind,
  /// Its node-revision.
  id: NodeRevisionId,
  /// Its line of history.
  line: NodeId,
  /// Its property list.
  properties: PropertyList,
  /// Its text.
  text: Option<Text>,
  /// The revision it was created in.
  created: Revision,
}

impl Dirent {
  /// The entry of a node.
  fn of(node: &Node<'_>) -> Self {
    Self {
      kind: node.kind(),
      id: node.id(),
      line: node.node_id(),
      properties: node.properties(),
      text: node.text(),
      created: node.created_revision(),
    }
  }

  /// The facts a call carries of this node at `path`.
  fn facts(&self, path: &str) -> OwnedFacts {
    OwnedFacts {
      repository_path: path.to_owned(),
      created_revision: self.created,
      sha1: self.text.map(|text| text.sha1),
    }
  }

  /// The MD5 of its text.
  fn md5(&self) -> [u8; 16] {
    self.text.map_or(EMPTY_MD5, |text| text.md5)
  }

  /// Its text's content identity, none for no bytes.
  fn content(&self) -> Option<ContentIdentity> {
    self
      .text
      .filter(|text| text.size > 0)
      .map(|text| text.identity)
  }
}

/// How two entries of one kind are related (`svn_fs_compare_ids`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Distance {
  /// The same node-revision: 0.
  Same,
  /// One line of history: 1.
  Related,
  /// Different lines: -1.
  Unrelated,
}

impl Distance {
  /// The distance from `source` to `target`.
  fn between(source: &Dirent, target: &Dirent) -> Self {
    if source.id == target.id {
      Self::Same
    } else if source.line == target.line {
      Self::Related
    } else {
      Self::Unrelated
    }
  }
}

/// One entry to update, `update_entry`'s parameters.
#[derive(Clone, Debug)]
struct EntryUpdate {
  /// The revision the source is read at.
  s_rev: Revision,
  /// The source's repository path, none when the working copy holds nothing there.
  s_path: Option<String>,
  /// The source's node.
  s_entry: Option<Dirent>,
  /// The target's repository path.
  t_path: String,
  /// The target's node, none when the target revision holds nothing there.
  t_entry: Option<Dirent>,
  /// The editor path from the edit's root.
  e_path: String,
  /// The report's path for the entry, if the client reported it.
  info: Option<PathInfo>,
  /// The entry's depth in the working copy.
  wc_depth: Depth,
  /// The depth asked below the entry's directory.
  requested_depth: Depth,
}

/// Where a directory's comparison stands (`delta_dirs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectoryPhase {
  /// Its `svn:entry:*` properties are next (emitted zero-alloc via [`Call::EntryProperties`]).
  EntryProperties,
  /// Its own user properties are next.
  UserProperties,
  /// Its entries are being read, [`LIST_STEP`] a step (A-759).
  Listing,
  /// The report's paths beneath it are next.
  Report,
  /// Its source entries gone from the target are next.
  Deletions,
  /// Its target entries the report did not name are next.
  Targets,
  /// Its close is next.
  Close,
}

/// A directory being compared.
#[derive(Clone, Debug)]
struct DirectoryFrame {
  /// The revision its source is read at.
  s_rev: Revision,
  /// Its source path.
  s_path: Option<String>,
  /// Its target path.
  t_path: String,
  /// Its editor path.
  e_path: String,
  /// Whether the working copy holds none of its entries.
  start_empty: bool,
  /// Its depth in the working copy.
  wc_depth: Depth,
  /// The depth asked of it.
  requested_depth: Depth,
  /// Where it stands.
  phase: DirectoryPhase,
  /// Its source entries, by name.
  s_entries: BTreeMap<String, Dirent>,
  /// Its target entries not yet updated, by name.
  t_entries: BTreeMap<String, Dirent>,
  /// Source directory node-revision when `!start_empty` and present as a directory.
  s_dir_id: Option<NodeRevisionId>,
  /// Target directory node-revision when present as a directory.
  t_dir_id: Option<NodeRevisionId>,
  /// Cached source directory entry when `!start_empty` (avoids duplicate `dirent()` lookup in
  /// `user_properties`).
  s_entry: Option<Dirent>,
  /// Cached target directory entry (avoids duplicate `dirent()` lookups in
  /// `emit_directory_entry_properties` and `user_properties`).
  t_entry: Option<Dirent>,
  /// Whether `Listing` uses persistent B-tree structural diff ([`Index::dir_diff_after`]) to skip
  /// unchanged child subtrees instead of materializing all source and target children.
  diff_listing: bool,
  /// The last source entry the deletions looked at.
  deleted_after: Option<String>,
  /// Whether the listing reads the target's entries (else the source's, first).
  listing_target: bool,
  /// The last entry the listing read on its side.
  listed_after: Option<String>,
}

impl DirectoryFrame {
  /// A directory about to be compared from its properties.
  fn new(entry: &EntryUpdate, start_empty: bool) -> Self {
    let s_entry = (!start_empty && entry.s_path.is_some())
      .then_some(entry.s_entry)
      .flatten();
    let s_dir_id = s_entry
      .filter(|dir| dir.kind == NodeKind::Directory)
      .map(|dir| dir.id);
    let t_dir_id = entry
      .t_entry
      .filter(|dir| dir.kind == NodeKind::Directory)
      .map(|dir| dir.id);
    Self {
      s_rev: entry.s_rev,
      s_path: entry.s_path.clone(),
      t_path: entry.t_path.clone(),
      e_path: entry.e_path.clone(),
      start_empty,
      wc_depth: entry.wc_depth,
      requested_depth: entry.requested_depth,
      phase: DirectoryPhase::EntryProperties,
      s_entries: BTreeMap::new(),
      t_entries: BTreeMap::new(),
      s_dir_id,
      t_dir_id,
      s_entry,
      t_entry: entry.t_entry,
      diff_listing: false,
      deleted_after: None,
      listing_target: false,
      listed_after: None,
    }
  }
}

/// Where a file's sending stands (`delta_files`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilePhase {
  /// Its `svn:entry:*` properties are next (emitted zero-alloc via [`Call::EntryProperties`]).
  EntryProperties,
  /// Its lock-token removal and user properties are next.
  UserProperties,
  /// Whether its text is sent is next.
  Text,
  /// Its next window is next.
  Windows,
  /// The end of its delta is next.
  End,
  /// Its close is next.
  Close,
}

/// A file being sent.
#[derive(Clone, Debug)]
struct FileFrame {
  /// The revision its source is read at.
  s_rev: Revision,
  /// Its source path: what the working copy holds, or its copy source.
  s_path: Option<String>,
  /// Cached source node when opened against a related source entry (avoids redundant `dirent()`
  /// lookups in `user_properties` and `text`).
  s_entry: Option<Dirent>,
  /// Its target path.
  t_path: String,
  /// Its target node.
  target: Dirent,
  /// The lock token the working copy holds for it.
  lock_token: Option<Vec<u8>>,
  /// Where it stands.
  phase: FilePhase,
  /// The text its delta applies to, once the delta is begun against one.
  source: Option<Text>,
  /// How many bytes of its text the windows have sent.
  sent: u64,
  /// The window in the making, between its steps (A-751).
  window: Option<Box<WindowWork>>,
  /// Whether its delta's svndiff header is sent: with its first window's first write.
  header_sent: bool,
}

/// One window of a file's delta, made and sent a step at a time (A-751): its target piece and its
/// source piece read [`STEP_WORK`] bytes a step, the window made [`STEP_WORK`] units a step
/// ([`WindowMaking`]), then its writes sent [`STEP_WORK`] bytes a piece ([`Call::DeltaPiece`]).
#[derive(Clone, Debug)]
pub(crate) struct WindowWork {
  /// Where its source view starts in the source text.
  view: u64,
  /// The target piece, read so far.
  target: Vec<u8>,
  /// The target piece's length.
  target_len: usize,
  /// The source piece, read so far.
  source: Vec<u8>,
  /// The source piece's length.
  source_len: usize,
  /// The window, once both pieces are read.
  making: Option<WindowMaking>,
  /// Whether its first write carries the delta's svndiff header: decided as its first piece is
  /// sent (the delta's first window), and kept for its later pieces.
  header: Option<bool>,
  /// The write being sent, by its place among the window's writes.
  write: usize,
  /// How far into it.
  at: usize,
  /// The target's window its reads are in, made once and lent across its steps (main's order of 2026-11-20).
  target_cache: crate::reads::WindowCache,
  /// The source's window its reads are in, likewise.
  source_cache: crate::reads::WindowCache,
}

/// The units a drive's step takes of a window's making: bytes read or sent, or the maker's units
/// ([`WindowMaking::step`]).
/// Measured: the deltifier walks 102,400 positions in about 150 us on an M-series Mac (release,
/// 2026-11-20), 1.5 ns a unit, so 1,024 units are about 1.5 us, under half the shard's step quantum
/// there (about 3.7 us, `diag-w-bugs-svnfetch-6`); a byte read or sent costs less than a unit walked.
pub(crate) const STEP_WORK: usize = 1024;

/// One frame of the walk.
#[derive(Clone, Debug)]
enum Frame {
  /// The edit's root when the report has an operand: its close follows the operand's update.
  Anchor,
  /// A directory being compared.
  Directory(Box<DirectoryFrame>),
  /// A file being sent.
  File(Box<FileFrame>),
}

/// What a drive reads: the index, the green, the repository's locks at an instant and the session's
/// read rules.
#[derive(Debug)]
pub struct Sources<'s, R: ?Sized> {
  /// The index (A-553).
  pub index: &'s Index,
  /// The green: entries, property lists, revision properties and texts.
  pub repository: &'s R,
  /// The repository's lock table (A-602, §4.17.4 item 7), the one record of its locks: the drive
  /// reads a held lock's token there (`svn_fs_get_lock`).
  pub locks: &'s LockTable,
  /// The owner's instant at this call, at which a lock is judged expired or not.
  pub now: AprTime,
  /// The rules the session's principal reads by (A-606), the ones its read commands ask, compiled once
  /// for the principal by the connection: [`may_read`] judges every path the drive reads by them
  /// (`authz_check_access_cb`). None where the repository names no authorization file, and then
  /// every path is readable.
  pub rules: Option<&'s PrincipalRules>,
}

/// A drive answering one finished report (module documentation).
#[derive(Clone, Debug)]
pub struct Drive {
  /// The repository path of the working copy's anchor.
  anchor: String,
  /// The anchor-relative target.
  operand: String,
  /// The repository path the edit brings the target to.
  target_path: String,
  /// The revision the edit brings the working copy to.
  target_revision: Revision,
  /// The revision the working copy's anchor is at.
  source_revision: Revision,
  /// The depth the command asked for.
  requested_depth: Depth,
  /// Whether file texts are sent.
  text_deltas: bool,
  /// Whether an added file names what it was copied from.
  send_copyfrom_args: bool,
  /// Whether two nodes of one kind are related whatever their history.
  ignore_ancestry: bool,
  /// Whether the edit brings the target to another path.
  is_switch: bool,
  /// The report of the target itself, until the drive starts.
  target_info: Option<PathInfo>,
  /// The report's other paths not yet consumed, the next first.
  lookahead: VecDeque<PathInfo>,
  /// The repository's UUID.
  uuid: Vec<u8>,
  /// The walk.
  frames: Vec<Frame>,
  /// The calls made and not yet lent.
  pending: VecDeque<Owned>,
  /// The call lent last.
  current: Option<Owned>,
  /// Whether the walk has begun.
  started: bool,
  /// Whether the walk has made its last call.
  ended: bool,
  /// The refusal the drive met.
  failure: Option<DriveFailure>,
  /// The svndiff version and compression its deltas are encoded in.
  encoding: (Version, Compression),
  /// Whether modified files over uncompressed `svndiff0` (loopback links) stream target bytes
  /// directly via [`Call::SimpleInsertion`] with exact `base_md5` / `target_md5` headers instead
  /// of reading historical base texts from disk and running xdelta.
  direct_updates: bool,
  /// Derived copy-slice size (`1..=WINDOW_LIMIT`) for delta reads and piece writes.
  copy_step: usize,
  /// Reusable scratch buffer for owned fulltext runs or multi-part delta writes, eliminating
  /// per-piece `Vec` heap allocations.
  direct_scratch: Vec<u8>,
  /// Non-vacuity counter: uncompressed `svndiff0` fulltext simple-insertion windows streamed
  /// directly by this drive without intermediate `WindowWork` / `piece_of` copies.
  direct_svndiff0_windows: u64,
  /// Non-vacuity counter: unchanged persistent B-tree subtrees skipped in O(1) by structural
  /// directory diffs ([`Index::dir_diff_after`]).
  dir_diff_skips: u64,
  /// Non-vacuity counter: changed/added/removed directory entries materialized by structural
  /// directory diffs.
  dir_diff_entries: u64,
}

/// Direct zero-allocation call available at the top frame of [`Drive::frames`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectStep {
  /// File `svn:entry:*` properties borrowed directly from repository and UUID.
  FileEntryProperties,
  /// Directory `svn:entry:*` properties borrowed directly from repository and UUID.
  DirectoryEntryProperties,
  /// Uncompressed `svndiff0` fulltext window borrowed directly from repository bytes.
  SimpleInsertion,
  /// Piece of an already-made delta window emitted into [`Drive::direct_scratch`].
  MadeDeltaPiece,
}

impl Drive {
  /// A drive answering `report` for a repository whose UUID is `uuid`.
  pub fn new(report: Report, uuid: &[u8]) -> Self {
    Self {
      anchor: report.anchor,
      operand: report.operand,
      target_path: report.target_path,
      target_revision: report.target_revision,
      source_revision: report.source_revision,
      requested_depth: report.requested_depth,
      text_deltas: report.text_deltas,
      send_copyfrom_args: report.send_copyfrom_args,
      ignore_ancestry: report.ignore_ancestry,
      is_switch: report.is_switch,
      target_info: Some(report.target_info),
      lookahead: report.paths.into(),
      uuid: uuid.to_vec(),
      frames: Vec::new(),
      pending: VecDeque::new(),
      current: None,
      started: false,
      ended: false,
      failure: None,
      encoding: (Version::Zero, Compression::Stored),
      direct_updates: false,
      copy_step: STEP_WORK,
      direct_scratch: Vec::new(),
      direct_svndiff0_windows: 0,
      dir_diff_skips: 0,
      dir_diff_entries: 0,
    }
  }

  /// Non-vacuity counter: uncompressed `svndiff0` fulltext simple-insertion windows streamed
  /// directly by this drive without intermediate `WindowWork` / `piece_of` copies.
  pub fn direct_svndiff0_windows(&self) -> u64 {
    self.direct_svndiff0_windows
  }

  /// Non-vacuity counter: unchanged persistent B-tree subtrees skipped in O(1) by structural
  /// directory diffs.
  pub fn dir_diff_skips(&self) -> u64 {
    self.dir_diff_skips
  }

  /// Non-vacuity counter: changed/added/removed directory entries materialized by structural
  /// directory diffs.
  pub fn dir_diff_entries(&self) -> u64 {
    self.dir_diff_entries
  }

  /// The drive with its deltas encoded in `version` with `compression`, as its consumer negotiated
  /// (version 0, stored, unless set).
  pub fn with_encoding(mut self, version: Version, compression: Compression) -> Self {
    self.encoding = (version, compression);
    self
  }

  /// Configures whether modified files under `(Version::Zero, Compression::Stored)` stream
  /// target bytes directly via [`Call::SimpleInsertion`] (preserving `ApplyTextDelta.base_md5`
  /// and `CloseFile.md5` verification while eliminating historical base reads and xdelta CPU on
  /// local loopback links).
  pub fn with_direct_updates(mut self, enabled: bool) -> Self {
    self.direct_updates = enabled;
    self
  }

  /// Sets the derived copy-slice byte step (clamped to `1..=WINDOW_LIMIT`) for delta window reads
  /// and piece writes, replacing the 1 KiB default when a live shard supplies its measured copy
  /// slice.
  pub fn with_copy_step(mut self, bytes: usize) -> Self {
    let limit = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
    self.copy_step = bytes.clamp(1, limit);
    self
  }

  /// Peeks at upcoming file base/target content identities in open directory frames so the server
  /// can batch-prefetch evicted historical base texts from the changeset store in one round-trip.
  /// Inspects at most `min(max_items * TEXTS_PER_FILE, UPCOMING_SCAN_CEILING)` directory entries
  /// across open frames so sparse updates in large directories stay bounded per shard turn.
  pub fn upcoming_texts(&self, max_items: usize, max_bytes: u64) -> Vec<ContentIdentity> {
    self.collect_upcoming(
      (None, None),
      (max_items, max_bytes),
      UPCOMING_SCAN_CEILING,
      |_| false,
    )
  }

  /// Peeks at upcoming file text identities in exact DFS traversal order across open and child
  /// directories via `index`, bounding total inspected entries to
  /// `min(max_items * TEXTS_PER_FILE, UPCOMING_SCAN_CEILING)` so batch prefetches never thrash
  /// past subdirectories.
  pub fn upcoming_texts_with_index(
    &self,
    index: &Index,
    max_items: usize,
    max_bytes: u64,
  ) -> Vec<ContentIdentity> {
    self.collect_upcoming(
      (Some(index), None),
      (max_items, max_bytes),
      UPCOMING_SCAN_CEILING,
      |_| false,
    )
  }

  /// Peeks at upcoming non-resident file text identities in exact DFS traversal order across open
  /// and child directories via `index`, skipping authz-denied paths (`rules`), pending reported
  /// subtrees (`self.lookahead`), and any identity for which `skip` returns `true` without
  /// charging it to `(max_items, max_bytes)`. Used by 1-deep double-buffered prefetch to collect
  /// batch `K + 1` past an already-resident batch `K` within a bounded
  /// `UPCOMING_SCAN_CEILING × TEXTS_PER_FILE` entry scan ceiling.
  pub fn upcoming_texts_filtered(
    &self,
    index: &Index,
    rules: Option<&PrincipalRules>,
    (max_items, max_bytes): (usize, u64),
    skip: impl Fn(&ContentIdentity) -> bool,
  ) -> Vec<ContentIdentity> {
    let double_ceiling = UPCOMING_SCAN_CEILING.saturating_mul(TEXTS_PER_FILE);
    self.collect_upcoming(
      (Some(index), rules),
      (max_items, max_bytes),
      double_ceiling,
      skip,
    )
  }

  /// Whether this drive emits modified files directly via [`DirectStep::SimpleInsertion`] without
  /// reading historical base texts (only active for uncompressed `svndiff0` / `Stored` encoding).
  fn uses_direct_updates(&self) -> bool {
    self.direct_updates && self.encoding == (Version::Zero, Compression::Stored)
  }

  /// Unified DFS collector for [`Self::upcoming_texts`], [`Self::upcoming_texts_with_index`], and
  /// [`Self::upcoming_texts_filtered`].
  fn collect_upcoming<F: Fn(&ContentIdentity) -> bool>(
    &self,
    (index, rules): (Option<&Index>, Option<&PrincipalRules>),
    (max_items, max_bytes): (usize, u64),
    scan_ceiling: usize,
    skip: F,
  ) -> Vec<ContentIdentity> {
    if max_items == 0 || max_bytes == 0 {
      note_upcoming_scanned(0);
      note_upcoming_listed(0);
      return Vec::new();
    }
    let scan_cap = max_items.saturating_mul(TEXTS_PER_FILE).min(scan_ceiling);
    let reported = sorted_reported_paths(&self.lookahead);
    let mut collector = UpcomingCollector {
      index,
      rules,
      reported,
      direct_updates: self.uses_direct_updates(),
      max_items,
      max_bytes,
      scan_left: scan_cap,
      listed_entries: 0,
      seen: BTreeSet::new(),
      out: Vec::new(),
      bytes: 0,
      skip,
    };
    for frame in self.frames.iter().rev() {
      if let Frame::Directory(dir) = frame
        && !collector.collect_frame(dir)
      {
        break;
      }
    }
    note_upcoming_scanned(scan_cap.saturating_sub(collector.scan_left));
    note_upcoming_listed(collector.listed_entries);
    collector.out
  }

  /// The next call, made within `steps` steps of the walk; [`Next::Paused`] when they are spent
  /// first, [`Next::Ended`] after the last call.
  pub fn next<'a, R: Repository + ?Sized>(
    &'a mut self,
    sources: &'a Sources<'a, R>,
    steps: usize,
  ) -> Next<'a> {
    self.current = None;
    let mut left = steps;
    while self.pending.is_empty() && !self.ended {
      let Some(rest) = left.checked_sub(1) else {
        return Next::Paused;
      };
      left = rest;
      self.advance_empty_fulltext_window();
      if let Some(kind) = self.peek_direct_step() {
        return self.emit_direct_step(kind, sources);
      }
      match self.step(sources) {
        Ok(()) => {}
        Err(Halt::Failed(failure)) => self.fail(failure),
        Err(Halt::Waiting(wanted)) => return Next::Waiting(wanted),
      }
    }
    self.current = self.pending.pop_front();
    self
      .current
      .as_ref()
      .map_or(Next::Ended, |owned| Next::Call(owned.lent()))
  }

  /// Transitions an active fulltext file whose text has reached its end to [`FilePhase::End`] so
  /// [`Self::peek_direct_step`] only advertises non-empty windows.
  fn advance_empty_fulltext_window(&mut self) {
    if let Some(Frame::File(file)) = self.frames.last_mut()
      && file.phase == FilePhase::Windows
      && file.window.is_none()
      && file.target.text.is_none_or(|text| file.sent >= text.size)
    {
      file.phase = FilePhase::End;
    }
  }

  /// Inspects the top frame for a direct zero-allocation call ([`DirectStep`]).
  fn peek_direct_step(&self) -> Option<DirectStep> {
    match self.frames.last()? {
      Frame::Directory(dir) if dir.phase == DirectoryPhase::EntryProperties => {
        Some(DirectStep::DirectoryEntryProperties)
      }
      Frame::File(file) if file.phase == FilePhase::EntryProperties => {
        Some(DirectStep::FileEntryProperties)
      }
      Frame::File(file) if file.phase == FilePhase::Windows => self.peek_file_window_step(file),
      _ => None,
    }
  }

  /// Checks whether `file` at [`FilePhase::Windows`] can emit a direct simple-insertion window or a
  /// zero-alloc made delta piece.
  fn peek_file_window_step(&self, file: &FileFrame) -> Option<DirectStep> {
    if ((file.source.is_none() && self.encoding == (Version::Zero, Compression::Stored))
      || self.uses_direct_updates())
      && file.window.is_none()
      && file.target.text.is_some_and(|text| file.sent < text.size)
    {
      return Some(DirectStep::SimpleInsertion);
    }
    if file
      .window
      .as_ref()
      .and_then(|work| work.making.as_ref())
      .and_then(WindowMaking::made)
      .is_some()
    {
      return Some(DirectStep::MadeDeltaPiece);
    }
    None
  }

  /// Executes the direct zero-allocation step selected by [`Self::peek_direct_step`].
  fn emit_direct_step<'a, R: Repository + ?Sized>(
    &'a mut self,
    kind: DirectStep,
    sources: &'a Sources<'a, R>,
  ) -> Next<'a> {
    match kind {
      DirectStep::FileEntryProperties => self.emit_file_entry_properties(sources),
      DirectStep::DirectoryEntryProperties => self.emit_directory_entry_properties(sources),
      DirectStep::SimpleInsertion => self.emit_simple_insertion(sources),
      DirectStep::MadeDeltaPiece => self.emit_made_delta_piece(),
    }
  }

  /// Fails the drive and yields [`Call::AbortEdit`] directly from a direct step.
  fn fail_direct(&mut self, failure: DriveFailure) -> Next<'_> {
    self.fail(failure);
    self.current = self.pending.pop_front();
    self
      .current
      .as_ref()
      .map_or(Next::Ended, |owned| Next::Call(owned.lent()))
  }

  /// Emits [`Call::EntryProperties`] for the top file frame with zero heap allocations.
  fn emit_file_entry_properties<'a, R: Repository + ?Sized>(
    &'a mut self,
    sources: &'a Sources<'a, R>,
  ) -> Next<'a> {
    let Some(Frame::File(file)) = self.frames.last_mut() else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let created = file.target.created;
    let has_source = file.s_path.is_some();
    let Ok(revprops) = entry_revprops(sources, created, has_source) else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let (committed_date, last_author) = (revprops.committed_date, revprops.last_author);
    file.phase = if !has_source
      && file.lock_token.is_none()
      && file.target.properties == PropertyList::Empty
    {
      FilePhase::Text
    } else {
      FilePhase::UserProperties
    };
    Next::Call(Call::EntryProperties {
      committed_rev: created,
      committed_date,
      last_author,
      uuid: &self.uuid,
    })
  }

  /// Emits [`Call::EntryProperties`] for the top directory frame with zero heap allocations.
  fn emit_directory_entry_properties<'a, R: Repository + ?Sized>(
    &'a mut self,
    sources: &'a Sources<'a, R>,
  ) -> Next<'a> {
    let Some(Frame::Directory(directory)) = self.frames.last_mut() else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let target = match directory.t_entry {
      Some(target) => target,
      None => match dirent(sources, &directory.t_path, self.target_revision) {
        Ok(Some(target)) => {
          directory.t_entry = Some(target);
          target
        }
        Ok(None) => return self.fail_direct(DriveFailure::corrupt()),
        Err(failure) => return self.fail_direct(failure),
      },
    };
    let has_source = !directory.start_empty && directory.s_path.is_some();
    let Ok(revprops) = entry_revprops(sources, target.created, has_source) else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let (committed_date, last_author) = (revprops.committed_date, revprops.last_author);
    if !has_source && target.properties == PropertyList::Empty {
      let has_reported = self
        .lookahead
        .front()
        .is_some_and(|next| beneath(&next.path, &directory.e_path).is_some());
      advance_directory_past_properties(directory, has_reported);
    } else {
      directory.phase = DirectoryPhase::UserProperties;
    }
    Next::Call(Call::EntryProperties {
      committed_rev: target.created,
      committed_date,
      last_author,
      uuid: &self.uuid,
    })
  }

  /// Streams one `svndiff0` fulltext window directly from `sources.repository.text` without
  /// `WindowWork`, `WindowMaking::Fresh`, or per-1KiB `piece_of` allocations.
  fn emit_simple_insertion<'a, R: Repository + ?Sized>(
    &'a mut self,
    sources: &'a Sources<'a, R>,
  ) -> Next<'a> {
    let Some(Frame::File(file)) = self.frames.last_mut() else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let Some(text) = file.target.text.filter(|text| file.sent < text.size) else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let Some(run) = sources
      .repository
      .text(&text.identity, file.sent)
      .filter(|run| !run.is_empty())
    else {
      if sources.repository.fetchable(&text.identity, file.sent) {
        return Next::Waiting(Wanted {
          text: text.identity,
          offset: file.sent,
        });
      }
      return self.fail_direct(DriveFailure::corrupt());
    };
    let remaining = usize::try_from(text.size.saturating_sub(file.sent)).unwrap_or(usize::MAX);
    let cap = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
    let take = run.len().min(remaining).min(cap);
    let Ok(take_u64) = u64::try_from(take) else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let header = !file.header_sent;
    file.header_sent = true;
    file.sent = file.sent.saturating_add(take_u64);
    if file.sent >= text.size {
      file.phase = FilePhase::End;
    }
    self.direct_svndiff0_windows = self.direct_svndiff0_windows.saturating_add(1);
    match run {
      Cow::Borrowed(slice) => Next::Call(Call::SimpleInsertion {
        header,
        bytes: slice.get(..take).unwrap_or_default(),
      }),
      Cow::Owned(bytes) => {
        self.direct_scratch.clear();
        self
          .direct_scratch
          .extend_from_slice(bytes.get(..take).unwrap_or_default());
        Next::Call(Call::SimpleInsertion {
          header,
          bytes: &self.direct_scratch,
        })
      }
    }
  }

  /// Emits up to `self.copy_step` bytes of a made delta window's current write directly via
  /// [`Self::direct_scratch`] with zero per-piece heap allocation.
  fn emit_made_delta_piece(&mut self) -> Next<'_> {
    let Some(Frame::File(file)) = self.frames.last_mut() else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let Some(work) = file.window.as_mut() else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    let version = self.encoding.0;
    let copy_step = self.copy_step;
    let Ok(Some((total, at, done))) = send_piece_into(
      work,
      &mut file.header_sent,
      version,
      copy_step,
      &mut self.direct_scratch,
    ) else {
      return self.fail_direct(DriveFailure::corrupt());
    };
    note_units(self.direct_scratch.len());
    if done {
      let Ok(length) = u64::try_from(work.target_len) else {
        return self.fail_direct(DriveFailure::corrupt());
      };
      file.sent = file.sent.saturating_add(length);
      file.window = None;
    }
    Next::Call(Call::DeltaPiece {
      write: total,
      at,
      bytes: &self.direct_scratch,
    })
  }

  /// The refusal the drive met, once it has made its [`Call::AbortEdit`].
  pub fn failure(&self) -> Option<&DriveFailure> {
    self.failure.as_ref()
  }

  /// Whether the drive has emitted its terminal call (`CloseEdit` or `AbortEdit`) and has no
  /// further work queued.
  pub fn is_ended(&self) -> bool {
    self.ended && self.pending.is_empty()
  }

  /// Ends the walk with a refusal: the calls already made, then the abort.
  fn fail(&mut self, failure: DriveFailure) {
    self.frames.clear();
    self.pending.push_back(Owned::AbortEdit);
    self.failure = Some(failure);
    self.ended = true;
  }

  /// One step of the walk.
  fn step<R: Repository + ?Sized>(&mut self, sources: &Sources<'_, R>) -> Result<(), Halt> {
    match self.frames.pop() {
      None if !self.started => Ok(self.start(sources)?),
      None => {
        self.pending.push_back(Owned::CloseEdit);
        self.ended = true;
        Ok(())
      }
      Some(Frame::Anchor) => {
        self.pending.push_back(Owned::CloseDirectory);
        Ok(())
      }
      Some(Frame::Directory(directory)) => Ok(self.step_directory(directory, sources)?),
      Some(Frame::File(file)) => self.step_file(file, sources),
    }
  }

  /// `drive`: the anchor checked, the target revision and the root, then the target compared.
  fn start<R: Repository + ?Sized>(
    &mut self,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    self.started = true;
    let info = self.target_info.take().ok_or_else(DriveFailure::corrupt)?;
    let t_anchor = if self.operand.is_empty() {
      self.target_path.clone()
    } else {
      dirname(&self.target_path).to_owned()
    };
    if !may_read(sources.rules, &t_anchor) {
      return Err(DriveFailure {
        code: SVN_ERR_AUTHZ_ROOT_UNREADABLE,
        message: String::from("Not authorized to open root of edit operation"),
      });
    }
    let s_fullpath = join_fspath(&self.anchor, &self.operand);
    let s_entry = dirent(sources, &s_fullpath, self.source_revision)?;
    let t_entry = dirent(sources, &self.target_path, self.target_revision)?;
    let set_path = info.revision.is_some() && info.link_path.is_none();
    let s_path = (!set_path || s_entry.is_some()).then_some(s_fullpath);
    self.check_operand(s_entry, t_entry)?;
    let anchor = dirent(sources, &t_anchor, self.target_revision)?;
    self.open_root(&t_anchor, anchor);
    let entry = EntryUpdate {
      s_rev: self.source_revision,
      s_path,
      s_entry,
      t_path: self.target_path.clone(),
      t_entry,
      e_path: self.operand.clone(),
      wc_depth: info.depth,
      info: Some(info),
      requested_depth: self.requested_depth,
    };
    self.enter_target(entry, sources)
  }

  /// `drive`'s refusals of a report without an operand: the target must be a directory in both
  /// revisions.
  fn check_operand(
    &self,
    s_entry: Option<Dirent>,
    t_entry: Option<Dirent>,
  ) -> Result<(), DriveFailure> {
    if !self.operand.is_empty() {
      return Ok(());
    }
    let Some(t_entry) = t_entry else {
      return Err(DriveFailure {
        code: SVN_ERR_FS_PATH_SYNTAX,
        message: format!("Target path '{}' does not exist", self.target_path),
      });
    };
    let directories = s_entry.is_some_and(|entry| entry.kind == NodeKind::Directory)
      && t_entry.kind == NodeKind::Directory;
    if directories {
      Ok(())
    } else {
      Err(DriveFailure {
        code: SVN_ERR_FS_PATH_SYNTAX,
        message: String::from("Cannot replace a directory from within"),
      })
    }
  }

  /// `set_target_revision` and `open_root`, with the anchor's facts in the target revision.
  fn open_root(&mut self, t_anchor: &str, anchor: Option<Dirent>) {
    let facts = anchor.map_or_else(
      || OwnedFacts {
        repository_path: t_anchor.to_owned(),
        created_revision: self.target_revision,
        sha1: None,
      },
      |anchor| anchor.facts(t_anchor),
    );
    self
      .pending
      .push_back(Owned::TargetRevision(self.target_revision));
    self
      .pending
      .push_back(Owned::OpenRoot(Some(self.source_revision), facts));
  }

  /// The target compared within the root: as a directory when the anchor is the target, else as
  /// one entry of the anchor, whose close follows it.
  fn enter_target<R: Repository + ?Sized>(
    &mut self,
    entry: EntryUpdate,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    if self.operand.is_empty() {
      let start_empty = entry.info.as_ref().is_some_and(|info| info.start_empty);
      self
        .frames
        .push(Frame::Directory(Box::new(DirectoryFrame::new(
          &entry,
          start_empty,
        ))));
      Ok(())
    } else {
      self.frames.push(Frame::Anchor);
      self.update_entry(entry, sources)
    }
  }

  /// One step of a directory's comparison.
  fn step_directory<R: Repository + ?Sized>(
    &mut self,
    directory: Box<DirectoryFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    match directory.phase {
      DirectoryPhase::EntryProperties | DirectoryPhase::UserProperties => {
        self.directory_properties(directory, sources)
      }
      DirectoryPhase::Listing => self.list_entries(directory, sources),
      DirectoryPhase::Report => self.report_entry(directory, sources),
      DirectoryPhase::Deletions => self.deletion(directory, sources),
      DirectoryPhase::Targets => self.target_entry(directory, sources),
      DirectoryPhase::Close => {
        self.pending.push_back(Owned::CloseDirectory);
        Ok(())
      }
    }
  }

  /// `delta_dirs`' user properties compared (entry properties already emitted via
  /// [`Call::EntryProperties`]), then both revisions' entries read when the depth asked reaches
  /// them.
  fn directory_properties<R: Repository + ?Sized>(
    &mut self,
    mut directory: Box<DirectoryFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let target = match directory.t_entry {
      Some(target) => target,
      None => dirent(sources, &directory.t_path, self.target_revision)?
        .ok_or_else(DriveFailure::corrupt)?,
    };
    let source = (!directory.start_empty)
      .then_some(directory.s_path.as_deref())
      .flatten();
    let source_entry = (!directory.start_empty)
      .then_some(directory.s_entry)
      .flatten();
    self.user_properties(
      sources,
      (directory.s_rev, source, source_entry),
      (&directory.t_path, target),
      None,
    )?;
    let has_reported = self.any_path_info(&directory.e_path);
    advance_directory_past_properties(&mut directory, has_reported);
    self.frames.push(Frame::Directory(directory));
    Ok(())
  }

  /// `delta_dirs`' entries, both revisions' as the depth asked reaches them: uses persistent
  /// B-tree structural diff ([`Index::dir_diff_after`]) when comparing two directory node-revisions
  /// with no nested reported paths or depth upgrades, otherwise reads [`LIST_STEP`] entries per
  /// step via [`Index::dir_entries_after`] without repeating path resolution (A-759).
  fn list_entries<R: Repository + ?Sized>(
    &mut self,
    mut directory: Box<DirectoryFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    if directory.diff_listing {
      self.diff_directory_entries(&mut directory, sources)?;
      self.frames.push(Frame::Directory(directory));
      return Ok(());
    }
    let target = directory.listing_target;
    let (part, more) = self.read_directory_page(&directory, target, sources)?;
    note_listed(part.len());
    for (name, id) in part {
      let node = sources
        .index
        .node_revision(id)
        .map_err(|_| DriveFailure::corrupt())?;
      directory.listed_after = Some(name.clone());
      let entries = if target {
        &mut directory.t_entries
      } else {
        &mut directory.s_entries
      };
      entries.insert(name, Dirent::of(&node));
    }
    if !more {
      directory.listed_after = None;
      if target {
        directory.phase = DirectoryPhase::Report;
      } else {
        directory.listing_target = true;
      }
    }
    self.frames.push(Frame::Directory(directory));
    Ok(())
  }

  /// Reads one [`LIST_STEP`] page of a directory's children by cached [`NodeRevisionId`] when
  /// known, avoiding per-chunk path resolution from `/`.
  fn read_directory_page<R: Repository + ?Sized>(
    &self,
    directory: &DirectoryFrame,
    target: bool,
    sources: &Sources<'_, R>,
  ) -> Result<crate::index::Listing, DriveFailure> {
    let dir_id = if target {
      directory.t_dir_id
    } else {
      directory.s_dir_id
    };
    if let Some(id) = dir_id {
      return sources
        .index
        .dir_entries_after(id, directory.listed_after.as_deref(), LIST_STEP)
        .map_err(|_| DriveFailure::corrupt())?
        .ok_or_else(DriveFailure::corrupt);
    }
    let (path, revision) = if target {
      (directory.t_path.as_str(), self.target_revision)
    } else {
      let s_path = directory
        .s_path
        .as_deref()
        .ok_or_else(DriveFailure::corrupt)?;
      (s_path, directory.s_rev)
    };
    sources
      .index
      .listing_after(path, revision, directory.listed_after.as_deref(), LIST_STEP)
      .map_err(|_| DriveFailure::corrupt())?
      .ok_or_else(DriveFailure::corrupt)
  }

  /// Advances a directory's structural persistent B-tree diff by at most [`LIST_STEP`] diffs and
  /// [`DIFF_STEP_BUDGET`] units, skipping unchanged child subtrees in O(1).
  fn diff_directory_entries<R: Repository + ?Sized>(
    &mut self,
    directory: &mut DirectoryFrame,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let (Some(s_id), Some(t_id)) = (directory.s_dir_id, directory.t_dir_id) else {
      return Err(DriveFailure::corrupt());
    };
    let step = sources
      .index
      .dir_diff_after(
        (s_id, t_id),
        directory.listed_after.as_deref(),
        (LIST_STEP, DIFF_STEP_BUDGET),
      )
      .map_err(|_| DriveFailure::corrupt())?
      .ok_or_else(DriveFailure::corrupt)?;
    note_listed(step.diffs.len());
    self.dir_diff_skips = self.dir_diff_skips.saturating_add(step.skipped_subtrees);
    self.dir_diff_entries = self
      .dir_diff_entries
      .saturating_add(u64::try_from(step.diffs.len()).unwrap_or(u64::MAX));
    for diff in step.diffs {
      apply_dir_diff(directory, sources.index, diff)?;
    }
    if step.more {
      directory.listed_after = step.resume_after;
    } else {
      directory.listed_after = None;
      directory.phase = DirectoryPhase::Report;
    }
    Ok(())
  }

  /// `delta_dirs`' report loop, one path beneath the directory at a time: a reported deletion only
  /// noted, every other path updated, its name then done in both revisions' entries.
  fn report_entry<R: Repository + ?Sized>(
    &mut self,
    mut directory: Box<DirectoryFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let Some((name, info)) = self.fetch_path_info(&directory.e_path) else {
      directory.phase = DirectoryPhase::Deletions;
      self.frames.push(Frame::Directory(directory));
      return Ok(());
    };
    let deleted = info
      .as_ref()
      .is_some_and(|info| info.revision.is_none() && info.depth != Depth::Exclude);
    if deleted {
      directory.s_entries.remove(&name);
      self.frames.push(Frame::Directory(directory));
      return Ok(());
    }
    let entry = reported_entry(&mut directory, name, info);
    self.frames.push(Frame::Directory(directory));
    match entry {
      Some(entry) => self.update_entry(entry, sources),
      None => Ok(()),
    }
  }

  /// `delta_dirs`' deletions, one source entry at a time in name order: each the target no longer
  /// holds, within the working copy's depth, deleted with the revision it was deleted in.
  fn deletion<R: Repository + ?Sized>(
    &mut self,
    mut directory: Box<DirectoryFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let next = match &directory.deleted_after {
      None => directory.s_entries.iter().next(),
      Some(after) => directory
        .s_entries
        .range::<str, _>((Bound::Excluded(after.as_str()), Bound::Unbounded))
        .next(),
    }
    .map(|(name, entry)| (name.clone(), *entry));
    let Some((name, s_entry)) = next else {
      directory.phase = DirectoryPhase::Targets;
      self.frames.push(Frame::Directory(directory));
      return Ok(());
    };
    let doomed = !directory.t_entries.contains_key(&name)
      && within_depth(s_entry.kind, directory.wc_depth, directory.requested_depth);
    let deleted = doomed.then(|| {
      (
        join_relpath(&directory.e_path, &name),
        join_fspath(&directory.t_path, &name),
        directory.s_rev,
      )
    });
    directory.deleted_after = Some(name);
    self.frames.push(Frame::Directory(directory));
    if let Some((e_path, t_path, s_rev)) = deleted {
      let revision =
        history::deleted_revision(sources.index, &t_path, s_rev, self.target_revision)?;
      self
        .pending
        .push_back(Owned::Delete(e_path, t_path, revision));
    }
    Ok(())
  }

  /// `delta_dirs`' target loop, one entry the report did not name at a time in name order: each
  /// within the depths updated, its source forgotten when the working copy is being made deeper.
  fn target_entry<R: Repository + ?Sized>(
    &mut self,
    mut directory: Box<DirectoryFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let Some((name, t_entry)) = directory.t_entries.pop_first() else {
      directory.phase = DirectoryPhase::Close;
      self.frames.push(Frame::Directory(directory));
      return Ok(());
    };
    let entry = target_update(&directory, &name, t_entry);
    self.frames.push(Frame::Directory(directory));
    match entry {
      Some(entry) => self.update_entry(entry, sources),
      None => Ok(()),
    }
  }

  /// `update_entry`: the source and target followed where the report sends them, the entry left
  /// alone when nothing changed, deleted when unrelated, then made absent, opened or added.
  fn update_entry<R: Repository + ?Sized>(
    &mut self,
    mut entry: EntryUpdate,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    self.follow_report(&mut entry, sources)?;
    if entry.s_path.is_some() && entry.s_entry.is_none() {
      return Err(DriveFailure {
        code: SVN_ERR_FS_NOT_FOUND,
        message: format!(
          "Working copy path '{}' does not exist in repository",
          entry.e_path
        ),
      });
    }
    let Some(related) = self.relate(&entry, sources) else {
      return Ok(());
    };
    if entry.s_entry.is_some() && !related {
      self.delete_unrelated(&entry, sources)?;
      entry.s_path = None;
    }
    let Some(t_entry) = entry.t_entry else {
      self.skip_path_info(&entry.e_path);
      return Ok(());
    };
    if !may_read(sources.rules, &entry.t_path) {
      self
        .pending
        .push_back(Owned::Absent(t_entry.kind, entry.e_path.clone()));
      self.skip_path_info(&entry.e_path);
      return Ok(());
    }
    match t_entry.kind {
      NodeKind::Directory => {
        self.enter_directory(&entry, t_entry, related);
        Ok(())
      }
      NodeKind::File => self.enter_file(entry, t_entry, related, sources),
    }
  }

  /// `update_entry`'s following of the report: a link's target outside a switch, and the reported
  /// revision and link for the source.
  fn follow_report<R: Repository + ?Sized>(
    &self,
    entry: &mut EntryUpdate,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let Some(info) = entry.info.as_ref() else {
      return Ok(());
    };
    if let (Some(link), false) = (&info.link_path, self.is_switch) {
      entry.t_path = link.clone();
      entry.t_entry = dirent(sources, link, self.target_revision)?;
    }
    match (info.revision, entry.s_path.is_some()) {
      (None, _) => {
        entry.s_path = None;
        entry.s_entry = None;
      }
      (Some(revision), true) => {
        if let Some(link) = &info.link_path {
          entry.s_path = Some(link.clone());
        }
        entry.s_rev = revision;
        let s_path = entry.s_path.as_deref().unwrap_or_default();
        entry.s_entry = dirent(sources, s_path, revision)?;
      }
      (Some(_), false) => {}
    }
    Ok(())
  }

  /// `update_entry`'s relation of source and target: none when the entry needs nothing, else
  /// whether the two are related.
  fn relate<R: Repository + ?Sized>(
    &self,
    entry: &EntryUpdate,
    sources: &Sources<'_, R>,
  ) -> Option<bool> {
    let (Some(source), Some(target)) = (entry.s_entry, entry.t_entry) else {
      return Some(false);
    };
    if source.kind != target.kind {
      return Some(false);
    }
    let distance = Distance::between(&source, &target);
    let changed = distance != Distance::Related
      || self.ignore_ancestry
      || target.kind != NodeKind::File
      || source.properties != target.properties
      || source.content() != target.content();
    let quiet = (distance == Distance::Same || !changed)
      && !self.any_path_info(&entry.e_path)
      && (entry.requested_depth <= entry.wc_depth || target.kind == NodeKind::File);
    if quiet && self.left_alone(entry, sources) {
      return None;
    }
    Some(distance != Distance::Unrelated || self.ignore_ancestry)
  }

  /// Whether an unchanged entry needs nothing: unreported, or reported with its entries and with no
  /// lock token, or with the token of the lock held now.
  fn left_alone<R: Repository + ?Sized>(
    &self,
    entry: &EntryUpdate,
    sources: &Sources<'_, R>,
  ) -> bool {
    match &entry.info {
      None => true,
      Some(info) if info.start_empty => false,
      Some(info) => info
        .lock_token
        .as_deref()
        .is_none_or(|token| held_token(sources, &entry.t_path) == Some(token)),
    }
  }

  /// `update_entry`'s deletion of a source unrelated to its target, with the revision it was
  /// deleted in, or the one before the target's when the path still holds a node.
  fn delete_unrelated<R: Repository + ?Sized>(
    &mut self,
    entry: &EntryUpdate,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let deleted = history::deleted_revision(
      sources.index,
      &entry.t_path,
      entry.s_rev,
      self.target_revision,
    )?;
    let revision = match deleted {
      Some(revision) => Some(revision),
      None => dirent(sources, &entry.t_path, self.target_revision)?
        .and_then(|_| self.target_revision.checked_sub(1)),
    };
    self.pending.push_back(Owned::Delete(
      entry.e_path.clone(),
      entry.t_path.clone(),
      revision,
    ));
    Ok(())
  }

  /// A directory opened when related, else added, then compared.
  fn enter_directory(&mut self, entry: &EntryUpdate, t_entry: Dirent, related: bool) {
    let facts = t_entry.facts(&entry.t_path);
    let call = if related {
      Owned::Open(
        NodeKind::Directory,
        entry.e_path.clone(),
        Some(entry.s_rev),
        facts,
      )
    } else {
      Owned::Add(NodeKind::Directory, entry.e_path.clone(), None, facts)
    };
    self.pending.push_back(call);
    let start_empty = entry.info.as_ref().is_some_and(|info| info.start_empty);
    self
      .frames
      .push(Frame::Directory(Box::new(DirectoryFrame::new(
        entry,
        start_empty,
      ))));
  }

  /// A file opened when related, else added (`add_file_smartly`, with its copy source when the
  /// client asked for them), then sent against its source or its copy source.
  fn enter_file<R: Repository + ?Sized>(
    &mut self,
    entry: EntryUpdate,
    t_entry: Dirent,
    related: bool,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let facts = t_entry.facts(&entry.t_path);
    let (s_rev, s_path, s_entry) = if related {
      self.pending.push_back(Owned::Open(
        NodeKind::File,
        entry.e_path.clone(),
        Some(entry.s_rev),
        facts,
      ));
      (entry.s_rev, entry.s_path, entry.s_entry)
    } else {
      let copy = self.copy_source(&entry.t_path, sources)?;
      self.pending.push_back(Owned::Add(
        NodeKind::File,
        entry.e_path.clone(),
        copy.clone(),
        facts,
      ));
      copy.map_or((entry.s_rev, entry.s_path, None), |(path, revision)| {
        (revision, Some(path), None)
      })
    };
    self.frames.push(Frame::File(Box::new(FileFrame {
      s_rev,
      s_path,
      s_entry,
      t_path: entry.t_path,
      target: t_entry,
      lock_token: entry.info.and_then(|info| info.lock_token),
      phase: FilePhase::EntryProperties,
      source: None,
      sent: 0,
      window: None,
      header_sent: false,
    })));
    Ok(())
  }

  /// `add_file_smartly`'s copy source: the file's own copy, when the client asked for copy sources
  /// and may read the source.
  fn copy_source<R: Repository + ?Sized>(
    &self,
    t_path: &str,
    sources: &Sources<'_, R>,
  ) -> Result<Option<(String, Revision)>, DriveFailure> {
    if !self.send_copyfrom_args {
      return Ok(None);
    }
    let Some((copied_in, copy_path)) =
      history::closest_copy(sources.index, t_path, self.target_revision)?
    else {
      return Ok(None);
    };
    if copy_path != t_path {
      return Ok(None);
    }
    let copy = history::present(sources.index, &copy_path, copied_in)?;
    let source = copy.and_then(|node| {
      let (path, revision) = node.copy_from()?;
      Some((path.to_owned(), revision))
    });
    Ok(source.filter(|(path, _)| may_read(sources.rules, path)))
  }

  /// One step of a file's sending.
  fn step_file<R: Repository + ?Sized>(
    &mut self,
    mut file: Box<FileFrame>,
    sources: &Sources<'_, R>,
  ) -> Result<(), Halt> {
    match file.phase {
      FilePhase::EntryProperties | FilePhase::UserProperties => {
        let token = file.lock_token.as_deref();
        self.user_properties(
          sources,
          (file.s_rev, file.s_path.as_deref(), file.s_entry),
          (&file.t_path, file.target),
          token,
        )?;
        file.phase = FilePhase::Text;
      }
      FilePhase::Text => self.text(&mut file, sources)?,
      FilePhase::Windows => {
        if let Err(halt) = self.window(&mut file, sources) {
          // A wait keeps the file where it was: its window's work is back in `file.window`.
          if matches!(halt, Halt::Waiting(_)) {
            self.frames.push(Frame::File(file));
          }
          return Err(halt);
        }
      }
      FilePhase::End => {
        self.pending.push_back(Owned::TextDeltaEnd);
        file.phase = FilePhase::Close;
      }
      FilePhase::Close => {
        self.pending.push_back(Owned::CloseFile(file.target.md5()));
        return Ok(());
      }
    }
    self.frames.push(Frame::File(file));
    Ok(())
  }

  /// `delta_files`' text: none when the source's is the same, else the delta begun against the
  /// source's MD5, its windows next when the client asked for texts.
  fn text<R: Repository + ?Sized>(
    &mut self,
    file: &mut FileFrame,
    sources: &Sources<'_, R>,
  ) -> Result<(), DriveFailure> {
    let base = match file.s_path.as_deref() {
      Some(s_path) => {
        let source = match file.s_entry {
          Some(source) => source,
          None => dirent(sources, s_path, file.s_rev)?.ok_or_else(DriveFailure::corrupt)?,
        };
        if source.content() == file.target.content() {
          file.phase = FilePhase::Close;
          return Ok(());
        }
        file.source = source.text;
        Some(source.md5())
      }
      None => None,
    };
    self.pending.push_back(Owned::ApplyTextDelta(base));
    file.phase = if self.text_deltas {
      FilePhase::Windows
    } else {
      FilePhase::End
    };
    Ok(())
  }

  /// One step of the delta's next window, `txdelta_next_window`'s ([`window_unit_with`]); at the
  /// text's end, the delta's end next.
  fn window<R: Repository + ?Sized>(
    &mut self,
    file: &mut FileFrame,
    sources: &Sources<'_, R>,
  ) -> Result<(), Halt> {
    let Some(text) = file.target.text.filter(|text| file.sent < text.size) else {
      file.phase = FilePhase::End;
      return Ok(());
    };
    let delta = Delta {
      text,
      source: file.source,
      sent: &mut file.sent,
      header_sent: &mut file.header_sent,
    };
    let pending = &mut self.pending;
    window_unit_with(
      &mut file.window,
      delta,
      (self.encoding, sources.repository),
      self.copy_step,
      &mut |write, at, piece| pending.push_back(Owned::DeltaPiece(write, at, piece)),
    )
  }

  /// `delta_proplists` after [`Call::EntryProperties`]: the lock token's removal when the lock is
  /// gone, then the node's own properties against the source's, or all of them when there is no
  /// source. Uses the already-fetched `target` (and cached `source_entry` when present), avoiding
  /// redundant `dirent()` path lookups on every file and directory.
  fn user_properties<R: Repository + ?Sized>(
    &mut self,
    sources: &Sources<'_, R>,
    (s_rev, s_path, s_entry): (Revision, Option<&str>, Option<Dirent>),
    (t_path, target): (&str, Dirent),
    lock_token: Option<&[u8]>,
  ) -> Result<(), DriveFailure> {
    if let Some(token) = lock_token
      && held_token(sources, t_path) != Some(token)
    {
      self
        .pending
        .push_back(Owned::ChangeProperty(LOCK_TOKEN.to_owned(), None));
    }
    let source = match s_path {
      Some(s_path) => {
        let source = match s_entry {
          Some(source) => source,
          None => dirent(sources, s_path, s_rev)?.ok_or_else(DriveFailure::corrupt)?,
        };
        if source.properties == target.properties {
          return Ok(());
        }
        property_list(sources.repository, source.properties)?
      }
      None => Vec::new(),
    };
    let target_props = property_list(sources.repository, target.properties)?;
    for (name, value) in property_changes(&source, &target_props) {
      self.pending.push_back(Owned::ChangeProperty(name, value));
    }
    Ok(())
  }

  /// `fetch_path_info`: the next report path beneath `prefix`, as its child's name and, when it is
  /// the child itself, the path, consumed.
  fn fetch_path_info(&mut self, prefix: &str) -> Option<(String, Option<PathInfo>)> {
    let rest = beneath(&self.lookahead.front()?.path, prefix)?;
    match rest.split_once('/') {
      Some((child, _)) => Some((child.to_owned(), None)),
      None => {
        let name = rest.to_owned();
        Some((name, self.lookahead.pop_front()))
      }
    }
  }

  /// `skip_path_info`: every report path beneath `prefix` consumed.
  fn skip_path_info(&mut self, prefix: &str) {
    while self.any_path_info(prefix) {
      self.lookahead.pop_front();
    }
  }

  /// `any_path_info`: whether the next report path is beneath `prefix`.
  fn any_path_info(&self, prefix: &str) -> bool {
    self
      .lookahead
      .front()
      .is_some_and(|next| beneath(&next.path, prefix).is_some())
  }
}

/// Materializes one [`DirDiff`] entry into `directory`'s `s_entries` / `t_entries` maps.
fn apply_dir_diff(
  directory: &mut DirectoryFrame,
  index: &Index,
  diff: DirDiff,
) -> Result<(), DriveFailure> {
  match diff {
    DirDiff::Removed { name, source } => {
      let node = index
        .node_revision(source)
        .map_err(|_| DriveFailure::corrupt())?;
      directory.s_entries.insert(name, Dirent::of(&node));
    }
    DirDiff::Added { name, target } => {
      let node = index
        .node_revision(target)
        .map_err(|_| DriveFailure::corrupt())?;
      directory.t_entries.insert(name, Dirent::of(&node));
    }
    DirDiff::Changed {
      name,
      source,
      target,
    } => {
      let s_node = index
        .node_revision(source)
        .map_err(|_| DriveFailure::corrupt())?;
      let t_node = index
        .node_revision(target)
        .map_err(|_| DriveFailure::corrupt())?;
      directory
        .s_entries
        .insert(name.clone(), Dirent::of(&s_node));
      directory.t_entries.insert(name, Dirent::of(&t_node));
    }
  }
  Ok(())
}

/// Advances `directory` past its properties into [`DirectoryPhase::Listing`] or
/// [`DirectoryPhase::Close`] according to its requested depth, enabling structural persistent
/// B-tree diff when both sides are known directories with no nested report paths or depth upgrade.
fn advance_directory_past_properties(directory: &mut DirectoryFrame, has_reported: bool) {
  let deeper = directory.requested_depth > Depth::Empty;
  if deeper || directory.requested_depth == Depth::Unknown {
    directory.diff_listing = !directory.start_empty
      && !has_reported
      && directory.s_dir_id.is_some()
      && directory.t_dir_id.is_some()
      && directory.requested_depth <= directory.wc_depth
      && below(directory.requested_depth) <= below(directory.wc_depth);
    directory.listing_target = directory.s_path.is_none() || directory.start_empty;
    directory.listed_after = None;
    directory.phase = DirectoryPhase::Listing;
  } else {
    directory.phase = DirectoryPhase::Close;
  }
}

/// Each changed file entry yields at most two text identities (source base and target).
/// Shape: `[s_entry.text, t_entry.text]` — two text slots per file.
const TEXTS_PER_FILE: usize = 2;

/// Maximum structural B-tree diff units (O(1) shared subtree skips or leaf comparisons) spent per
/// directory listing step: two persistent B-tree leaves (`DIR_MAP_FANOUT × TEXTS_PER_FILE` = 64),
/// keeping worst-case work under 1 µs (< 1/3 of the ~3.7 µs shard quantum) while completing a
/// single-file update on a ~600-entry directory in one step.
/// Derived: `DIR_MAP_FANOUT × TEXTS_PER_FILE` from [`DIR_MAP_FANOUT`] and [`TEXTS_PER_FILE`].
const DIFF_STEP_BUDGET: usize = DIR_MAP_FANOUT * TEXTS_PER_FILE;

/// Maximum directory entries scanned in one [`Drive::upcoming_texts`] call: `LIST_STEP * LIST_STEP`
/// (256 in-memory `BTreeMap::get` lookups), bounding sparse-directory prefetch scans to one shard
/// turn regardless of directory size or `max_items`.
/// Derived: `LIST_STEP × LIST_STEP` from [`LIST_STEP`] (A-759).
pub const UPCOMING_SCAN_CEILING: usize = LIST_STEP * LIST_STEP;

/// One pending `lookahead` report path with whether its exact entry excludes the path.
#[derive(Clone, Copy)]
struct ReportedEntry<'a> {
  /// Editor-relative report path.
  path: &'a str,
  /// Whether this exact path was reported with `Depth::Exclude`.
  excluded: bool,
}

/// Classification of a candidate child path against pending `lookahead` report entries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportedKind {
  /// Neither the path nor any descendant is pending in `lookahead`.
  None,
  /// The exact path is reported with `Depth::Exclude` and has no reported descendants.
  Excluded,
  /// The path is reported with a non-excluded depth, or has reported descendants beneath it.
  Reported,
}

/// Collects sorted references to pending `lookahead` report paths (zero allocation when empty) so
/// [`UpcomingCollector`] distinguishes exact `Depth::Exclude` paths from non-excluded reported
/// subtrees in `O(log L)`.
fn sorted_reported_paths(lookahead: &VecDeque<PathInfo>) -> Vec<ReportedEntry<'_>> {
  if lookahead.is_empty() {
    return Vec::new();
  }
  let mut entries: Vec<ReportedEntry<'_>> = lookahead
    .iter()
    .map(|info| ReportedEntry {
      path: info.path.as_str(),
      excluded: info.depth == Depth::Exclude,
    })
    .collect();
  entries.sort_unstable_by(|left, right| left.path.cmp(right.path));
  entries.dedup_by(|dup, kept| {
    if dup.path == kept.path {
      kept.excluded &= dup.excluded;
      true
    } else {
      false
    }
  });
  entries
}

/// Lexicographical comparison of `path` against `"{prefix}/"` without heap allocation, returning
/// `Equal` iff `path` lies strictly beneath `prefix`.
fn cmp_beneath_prefix(path: &str, prefix: &str) -> std::cmp::Ordering {
  let path_bytes = path.as_bytes();
  let prefix_bytes = prefix.as_bytes();
  let common = path_bytes.len().min(prefix_bytes.len());
  match path_bytes.get(..common).cmp(&prefix_bytes.get(..common)) {
    std::cmp::Ordering::Equal => match path_bytes.get(prefix_bytes.len()) {
      None => std::cmp::Ordering::Less,
      Some(&byte) => byte.cmp(&b'/'),
    },
    other => other,
  }
}

/// Bounded DFS state for collecting upcoming changed-file text identities in exact [`Drive`]
/// visit order without prefetching past unexpanded subdirectories or into denied/reported paths.
struct UpcomingCollector<'a, F> {
  /// Optional index for descending into upcoming child directories.
  index: Option<&'a Index>,
  /// Optional per-path read authorization rules (`None` means all paths readable).
  rules: Option<&'a PrincipalRules>,
  /// Sorted pending `lookahead` report paths for `O(log L)` reported-subtree handling.
  reported: Vec<ReportedEntry<'a>>,
  /// Whether loopback direct updates skip reading historical `s_entry` base texts.
  direct_updates: bool,
  /// Maximum text identities to collect.
  max_items: usize,
  /// Maximum combined text bytes to collect.
  max_bytes: u64,
  /// Remaining directory entries permitted to inspect.
  scan_left: usize,
  /// Total directory entries materialized from `Index::dir_entries_after` during this collection.
  listed_entries: usize,
  /// Deduplication set for collected identities.
  seen: BTreeSet<ContentIdentity>,
  /// Collected identities in traversal order.
  out: Vec<ContentIdentity>,
  /// Combined byte size of collected identities.
  bytes: u64,
  /// Predicate returning `true` for identities already resident in RAM (skipped without charging).
  skip: F,
}

/// One pending subdirectory cursor on the DFS prefetch stack.
struct PendingDir {
  /// Corresponding source directory node-revision (if present and a directory).
  source: Option<NodeRevisionId>,
  /// Target directory node-revision.
  target: NodeRevisionId,
  /// Target repository fspath (for `may_read` authorization checks).
  t_path: String,
  /// Editor relative path (for pending `lookahead` report checks).
  e_path: String,
  /// Working-copy depth of this directory.
  wc_depth: Depth,
  /// Requested depth of this directory.
  requested_depth: Depth,
  /// Last child name fetched from the index (cursor for the next `Index::dir_entries_after` refill).
  after: Option<String>,
  /// Unvisited entries fetched in the current [`LIST_STEP`] chunk, reversed so `pop()` yields byte order.
  buffered: Vec<(String, NodeRevisionId)>,
  /// Whether `target` has more entries beyond `after`.
  more: bool,
}

/// Outcome of advancing one entry in a [`PendingDir`].
enum PendingStep {
  /// Next unvisited `(name, target_id)` entry in byte order.
  Child(String, NodeRevisionId),
  /// Directory finished all children cleanly.
  Done,
  /// Index query failed; stop descending.
  Stop,
}

/// Disposition of one child entry visited via `index` during [`UpcomingCollector`] DFS.
enum IndexChild {
  /// Entry collected or skipped (file, unchanged dir, authz-denied, or exact `Depth::Exclude`);
  /// continue to the next sibling in this directory.
  Continue,
  /// Unreported changed subdirectory; descend into it before continuing siblings.
  Descend(PendingDir),
  /// Non-excluded reported directory or directory with reported descendants; halt lookahead so
  /// siblings past it are not prefetched out of order before [`Drive`] descends into it.
  Stop,
}

impl<F: Fn(&ContentIdentity) -> bool> UpcomingCollector<'_, F> {
  /// Whether any collection bound (item count, byte cap, or scan ceiling) is reached.
  fn full(&self) -> bool {
    self.out.len() >= self.max_items || self.bytes >= self.max_bytes || self.scan_left == 0
  }

  /// Whether `(parent_t_path, name)` is readable under `self.rules` (zero allocation when `None`).
  fn path_readable(&self, parent_t_path: &str, name: &str) -> bool {
    let Some(rules) = self.rules else {
      return true;
    };
    may_read(Some(rules), &join_fspath(parent_t_path, name))
  }

  /// Classifies `(parent_e_path, name)` against pending `lookahead` report entries (zero
  /// allocation when `self.reported` is empty).
  fn report_kind(&self, parent_e_path: &str, name: &str) -> ReportedKind {
    if self.reported.is_empty() {
      return ReportedKind::None;
    }
    let e_path = join_relpath(parent_e_path, name);
    if self
      .reported
      .binary_search_by(|entry| cmp_beneath_prefix(entry.path, &e_path))
      .is_ok()
    {
      return ReportedKind::Reported;
    }
    match self
      .reported
      .binary_search_by(|entry| entry.path.cmp(e_path.as_str()))
    {
      Ok(idx) if self.reported.get(idx).is_some_and(|entry| entry.excluded) => {
        ReportedKind::Excluded
      }
      Ok(_) => ReportedKind::Reported,
      Err(_) => ReportedKind::None,
    }
  }

  /// Appends `candidate` if non-empty, not skipped, unique, and within `(max_items, max_bytes)`.
  /// Deduplicates before checking `max_bytes` so zero-cost duplicate identities never prematurely
  /// halt lookahead; stops collecting the moment a new batch-fitting candidate overflows
  /// `max_bytes`, skipping only a single oversized file (`candidate.size > max_bytes`) when the
  /// batch is still empty.
  fn push(&mut self, candidate: Text) {
    if candidate.size == 0
      || (self.skip)(&candidate.identity)
      || self.out.len() >= self.max_items
      || self.seen.contains(&candidate.identity)
    {
      return;
    }
    if self.bytes.saturating_add(candidate.size) > self.max_bytes {
      if candidate.size <= self.max_bytes || !self.out.is_empty() {
        self.scan_left = 0;
      }
      return;
    }
    self.seen.insert(candidate.identity);
    self.out.push(candidate.identity);
    self.bytes = self.bytes.saturating_add(candidate.size);
  }

  /// Collects upcoming texts from an open [`DirectoryFrame`]. Returns `true` only when the entire
  /// frame finished cleanly without hitting a cap or an unexpanded subdirectory.
  fn collect_frame(&mut self, dir: &DirectoryFrame) -> bool {
    if skips_target_entries(dir.wc_depth, dir.requested_depth) {
      return true;
    }
    for (name, t_entry) in &dir.t_entries {
      if self.full() {
        return false;
      }
      self.scan_left = self.scan_left.saturating_sub(1);
      if t_entry.kind == NodeKind::File {
        self.collect_frame_file(dir, name, *t_entry);
        continue;
      }
      if !self.collect_frame_subdir(dir, name, *t_entry) {
        return false;
      }
    }
    !self.full()
  }

  /// Records a changed file entry from an open [`DirectoryFrame`], skipping denied or reported
  /// files.
  fn collect_frame_file(&mut self, dir: &DirectoryFrame, name: &str, t_entry: Dirent) {
    if !self.path_readable(&dir.t_path, name)
      || self.report_kind(&dir.e_path, name) != ReportedKind::None
    {
      return;
    }
    let upgrade = is_depth_upgrade(dir.wc_depth, dir.requested_depth, NodeKind::File);
    let s_entry = (!upgrade)
      .then(|| dir.s_entries.get(name).filter(|s| s.kind == NodeKind::File))
      .flatten();
    if s_entry.is_some_and(|s| s.text == t_entry.text) {
      return;
    }
    if !self.direct_updates
      && let Some(source) = s_entry.and_then(|s| s.text)
    {
      self.push(source);
    }
    if let Some(target) = t_entry.text {
      self.push(target);
    }
  }

  /// Handles a subdirectory entry in an open [`DirectoryFrame`]: skips authz-denied, exact
  /// `Depth::Exclude`, unchanged, or depth-excluded directories; stops (`false`) on non-excluded
  /// reported directories or directories with reported descendants (or when `index` is absent) so
  /// siblings past it are never prefetched out of order before [`Drive`] descends into it;
  /// otherwise descends via `index`.
  fn collect_frame_subdir(&mut self, dir: &DirectoryFrame, name: &str, t_entry: Dirent) -> bool {
    if !self.path_readable(&dir.t_path, name) {
      return true;
    }
    match self.report_kind(&dir.e_path, name) {
      ReportedKind::None => {}
      ReportedKind::Excluded => return true,
      ReportedKind::Reported => return false,
    }
    let upgrade = is_depth_upgrade(dir.wc_depth, dir.requested_depth, NodeKind::Directory);
    if !upgrade && (dir.wc_depth < Depth::Immediates || dir.requested_depth == Depth::Files) {
      return true;
    }
    let s_entry = (!upgrade)
      .then(|| {
        dir
          .s_entries
          .get(name)
          .filter(|s| s.kind == NodeKind::Directory)
          .copied()
      })
      .flatten();
    let child_wc = below(dir.wc_depth);
    let child_req = below(dir.requested_depth);
    if s_entry.is_some_and(|s| s.id == t_entry.id) && child_req <= child_wc {
      return true;
    }
    let Some(index) = self.index else {
      return false;
    };
    self.descend_dir(
      index,
      PendingDir {
        source: s_entry.map(|s| s.id),
        target: t_entry.id,
        t_path: join_fspath(&dir.t_path, name),
        e_path: join_relpath(&dir.e_path, name),
        wc_depth: child_wc,
        requested_depth: child_req,
        after: None,
        buffered: Vec::new(),
        more: true,
      },
    )
  }

  /// Iteratively descends into `root` in exact byte-order DFS via `index`, respecting depth and
  /// all collection/scan caps. Returns `true` if the entire subtree completed within budget.
  fn descend_dir(&mut self, index: &Index, root: PendingDir) -> bool {
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
      if self.full() {
        return false;
      }
      if !self.step_pending_dir(index, cur, &mut stack) {
        return false;
      }
    }
    !self.full()
  }

  /// Refills `cur.buffered` with up to `LIST_STEP.min(self.scan_left)` entries from `index`,
  /// keeping unvisited siblings across child directory descents so listing stays `O(scan_cap)`.
  fn refill_pending_dir(&mut self, index: &Index, cur: &mut PendingDir) -> bool {
    let limit = LIST_STEP.min(self.scan_left);
    let Ok(Some((mut listed, more))) =
      index.dir_entries_after(cur.target, cur.after.as_deref(), limit)
    else {
      return false;
    };
    self.listed_entries = self.listed_entries.saturating_add(listed.len());
    cur.after = listed.last().map(|(name, _)| name.clone());
    cur.more = more;
    listed.reverse();
    cur.buffered = listed;
    true
  }

  /// Pops the next child from `cur`, refilling one bounded [`LIST_STEP`] chunk when needed.
  fn next_pending_child(&mut self, index: &Index, cur: &mut PendingDir) -> PendingStep {
    if cur.buffered.is_empty() && (!cur.more || !self.refill_pending_dir(index, cur)) {
      return if cur.more {
        PendingStep::Stop
      } else {
        PendingStep::Done
      };
    }
    match cur.buffered.pop() {
      Some((name, t_id)) => PendingStep::Child(name, t_id),
      None => PendingStep::Done,
    }
  }

  /// Processes buffered children of `cur`, refilling in bounded [`LIST_STEP`] chunks and pushing
  /// continuations and child subdirectories onto `stack` in exact DFS order.
  fn step_pending_dir(
    &mut self,
    index: &Index,
    mut cur: PendingDir,
    stack: &mut Vec<PendingDir>,
  ) -> bool {
    if skips_target_entries(cur.wc_depth, cur.requested_depth) {
      return true;
    }
    while !self.full() {
      let (name, t_id) = match self.next_pending_child(index, &mut cur) {
        PendingStep::Child(name, t_id) => (name, t_id),
        PendingStep::Done => return true,
        PendingStep::Stop => return false,
      };
      self.scan_left = self.scan_left.saturating_sub(1);
      match self.visit_index_child(index, &cur, (&name, t_id)) {
        IndexChild::Continue => {}
        IndexChild::Descend(child) => {
          push_pending_descent(cur, child, stack);
          return true;
        }
        IndexChild::Stop => return false,
      }
    }
    false
  }

  /// Visits one child `(name, t_id)` inside `cur`, skipping authz-denied entries, exact
  /// `Depth::Exclude` entries, and reported files while stopping lookahead on non-excluded
  /// reported directories or directories with reported descendants.
  fn visit_index_child(
    &mut self,
    index: &Index,
    cur: &PendingDir,
    (name, t_id): (&str, NodeRevisionId),
  ) -> IndexChild {
    if !self.path_readable(&cur.t_path, name) {
      return IndexChild::Continue;
    }
    let reported = self.report_kind(&cur.e_path, name);
    if reported == ReportedKind::Excluded {
      return IndexChild::Continue;
    }
    let Ok(t_node) = index.node_revision(t_id) else {
      return IndexChild::Continue;
    };
    if reported == ReportedKind::Reported {
      return match t_node.kind() {
        NodeKind::Directory => IndexChild::Stop,
        NodeKind::File => IndexChild::Continue,
      };
    }
    self.visit_unreported_index_child(index, cur, (name, t_id, &t_node))
  }

  /// Processes an unreported, readable index child `(name, t_id, t_node)` inside `cur`.
  fn visit_unreported_index_child(
    &mut self,
    index: &Index,
    cur: &PendingDir,
    (name, t_id, t_node): (&str, NodeRevisionId, &Node<'_>),
  ) -> IndexChild {
    let upgrade = is_depth_upgrade(cur.wc_depth, cur.requested_depth, t_node.kind());
    let s_id = (!upgrade)
      .then(|| {
        cur
          .source
          .and_then(|s| index.dir_child(s, name).ok().flatten())
      })
      .flatten();
    if t_node.kind() == NodeKind::File {
      self.visit_index_file(index, s_id, t_node);
      return IndexChild::Continue;
    }
    let child_wc = below(cur.wc_depth);
    let child_req = below(cur.requested_depth);
    if (s_id == Some(t_id) && child_req <= child_wc)
      || (!upgrade && (cur.wc_depth < Depth::Immediates || cur.requested_depth == Depth::Files))
    {
      return IndexChild::Continue;
    }
    let s_dir = s_id.filter(|&sid| {
      index
        .node_revision(sid)
        .is_ok_and(|node| node.kind() == NodeKind::Directory)
    });
    IndexChild::Descend(PendingDir {
      source: s_dir,
      target: t_id,
      t_path: join_fspath(&cur.t_path, name),
      e_path: join_relpath(&cur.e_path, name),
      wc_depth: child_wc,
      requested_depth: child_req,
      after: None,
      buffered: Vec::new(),
      more: true,
    })
  }

  /// Records changed file text identities for one child visited via `index`.
  fn visit_index_file(&mut self, index: &Index, s_id: Option<NodeRevisionId>, t_node: &Node<'_>) {
    let s_text = s_id
      .and_then(|sid| index.node_revision(sid).ok())
      .filter(|node| node.kind() == NodeKind::File)
      .and_then(|node| node.text());
    let t_text = t_node.text();
    if s_text == t_text {
      return;
    }
    if !self.direct_updates
      && let Some(source) = s_text
    {
      self.push(source);
    }
    if let Some(target) = t_text {
      self.push(target);
    }
  }
}

/// Whether a directory at `(wc_depth, requested_depth)` skips all unreported target entries
/// (`advance_directory_past_properties` + `target_update`).
fn skips_target_entries(wc_depth: Depth, requested_depth: Depth) -> bool {
  requested_depth == Depth::Empty
    || requested_depth == Depth::Exclude
    || (requested_depth == Depth::Unknown && wc_depth < Depth::Files)
}

/// Pushes `cur` back onto `stack` when siblings remain, followed by `child` for immediate DFS descent.
fn push_pending_descent(cur: PendingDir, child: PendingDir, stack: &mut Vec<PendingDir>) {
  if !cur.buffered.is_empty() || cur.more {
    stack.push(cur);
  }
  stack.push(child);
}

/// Revision date and author prepared for [`Call::EntryProperties`].
struct EntryRevProps<'a> {
  /// `svn:entry:committed-date`: `Some(Some)` set, `Some(None)` delete, `None` omit.
  committed_date: Option<Option<&'a [u8]>>,
  /// `svn:entry:last-author`: `Some(Some)` set, `Some(None)` delete, `None` omit.
  last_author: Option<Option<&'a [u8]>>,
}

/// Looks up `svn:date` and `svn:author` of `created` without allocating the full property list,
/// formatted for [`Call::EntryProperties`] (`Some(Some)` set, `Some(None)` delete when `has_source`,
/// `None` omit).
fn entry_revprops<'a, R: Repository + ?Sized>(
  sources: &'a Sources<'a, R>,
  created: Revision,
  has_source: bool,
) -> Result<EntryRevProps<'a>, DriveFailure> {
  let date = sources
    .repository
    .revision_property(created, REVISION_DATE)
    .ok_or_else(DriveFailure::corrupt)?;
  let author = sources
    .repository
    .revision_property(created, REVISION_AUTHOR)
    .ok_or_else(DriveFailure::corrupt)?;
  Ok(EntryRevProps {
    committed_date: (date.is_some() || has_source).then_some(date),
    last_author: (author.is_some() || has_source).then_some(author),
  })
}

/// `relevant`: what of `path` lies beneath `prefix` (all of it beneath the anchor's `""`); none
/// when `path` is not beneath it.
fn beneath<'p>(path: &'p str, prefix: &str) -> Option<&'p str> {
  if prefix.is_empty() {
    Some(path)
  } else {
    path.strip_prefix(prefix)?.strip_prefix('/')
  }
}

/// The parent of a repository path, `svn_fspath__dirname`'s: `/` for the root and its children.
fn dirname(path: &str) -> &str {
  match path.rsplit_once('/') {
    Some(("", _)) | None => "/",
    Some((parent, _)) => parent,
  }
}

/// `DEPTH_BELOW_HERE`: the depth one level down, `empty` below `immediates`.
fn below(depth: Depth) -> Depth {
  if depth == Depth::Immediates {
    Depth::Empty
  } else {
    depth
  }
}

/// Whether a source entry of `kind` lies within the working copy's depth and the depth asked, as
/// `delta_dirs`' deletions test it.
fn within_depth(kind: NodeKind, wc_depth: Depth, requested_depth: Depth) -> bool {
  match kind {
    NodeKind::File => wc_depth >= Depth::Files,
    NodeKind::Directory => wc_depth >= Depth::Immediates && requested_depth != Depth::Files,
  }
}

/// `is_depth_upgrade`: whether the entry is new to a working copy being made deeper, so its source
/// is ignored.
fn is_depth_upgrade(wc_depth: Depth, requested_depth: Depth, kind: NodeKind) -> bool {
  let no_deeper = requested_depth == Depth::Unknown
    || requested_depth <= wc_depth
    || wc_depth == Depth::Immediates;
  let files_held = kind == NodeKind::File && wc_depth == Depth::Files;
  let files_only =
    kind == NodeKind::Directory && wc_depth == Depth::Empty && requested_depth == Depth::Files;
  !(no_deeper || files_held || files_only)
}

/// The update of a reported path's child, or none when the depth asked is `files` and either side
/// is a directory, or the path is excluded; the name is done in the directory's entries either way.
fn reported_entry(
  directory: &mut DirectoryFrame,
  name: String,
  info: Option<PathInfo>,
) -> Option<EntryUpdate> {
  let t_entry = directory.t_entries.remove(&name);
  let excluded = info
    .as_ref()
    .is_some_and(|info| info.depth == Depth::Exclude);
  let s_entry = if !excluded || t_entry.is_some() {
    directory.s_entries.remove(&name)
  } else {
    directory.s_entries.get(&name).copied()
  };
  let is_directory =
    |entry: Option<Dirent>| entry.is_some_and(|entry| entry.kind == NodeKind::Directory);
  let files_only =
    directory.requested_depth == Depth::Files && (is_directory(t_entry) || is_directory(s_entry));
  if files_only || excluded {
    return None;
  }
  Some(EntryUpdate {
    s_rev: directory.s_rev,
    s_path: directory
      .s_path
      .as_ref()
      .map(|s_path| join_fspath(s_path, &name)),
    s_entry,
    t_path: join_fspath(&directory.t_path, &name),
    t_entry,
    e_path: join_relpath(&directory.e_path, &name),
    wc_depth: info
      .as_ref()
      .map_or(below(directory.wc_depth), |info| info.depth),
    info,
    requested_depth: below(directory.requested_depth),
  })
}

/// The update of a target entry the report did not name, or none outside the depths.
fn target_update(directory: &DirectoryFrame, name: &str, t_entry: Dirent) -> Option<EntryUpdate> {
  let upgrade = is_depth_upgrade(directory.wc_depth, directory.requested_depth, t_entry.kind);
  let outside = match t_entry.kind {
    NodeKind::File => {
      directory.requested_depth == Depth::Unknown && directory.wc_depth < Depth::Files
    }
    NodeKind::Directory => {
      directory.wc_depth < Depth::Immediates || directory.requested_depth == Depth::Files
    }
  };
  if !upgrade && outside {
    return None;
  }
  let s_entry = (!upgrade)
    .then(|| directory.s_entries.get(name).copied())
    .flatten();
  let s_path = s_entry
    .and(directory.s_path.as_ref())
    .map(|s_path| join_fspath(s_path, name));
  Some(EntryUpdate {
    s_rev: directory.s_rev,
    s_path,
    s_entry,
    t_path: join_fspath(&directory.t_path, name),
    t_entry: Some(t_entry),
    e_path: join_relpath(&directory.e_path, name),
    info: None,
    wc_depth: below(directory.wc_depth),
    requested_depth: below(directory.requested_depth),
  })
}

/// The token of the lock held on `path` at the sources' instant (`svn_fs_get_lock`: an expired lock
/// is none), read from A-602's lock table.
fn held_token<'s, R: ?Sized>(sources: &Sources<'s, R>, path: &str) -> Option<&'s [u8]> {
  sources
    .locks
    .get_lock(path, sources.now)
    .map(|lock| lock.token.as_str().as_bytes())
}

/// The node at `path` in `revision` as an entry; none when absent there or out of canonical form.
fn dirent<R: ?Sized>(
  sources: &Sources<'_, R>,
  path: &str,
  revision: Revision,
) -> Result<Option<Dirent>, DriveFailure> {
  Ok(history::present(sources.index, path, revision)?.map(|node| Dirent::of(&node)))
}

/// The entries a directory's listing reads a step (A-759).
/// Measured: the drive made a 9,001-entry directory's entries in 0.98 ms (`listing_times`, release, M-series Mac,
/// 2026-11-20), 109 ns an entry, so 16 entries are about 1.7 us, under half the shard's ~3.7 us step quantum.
pub(crate) const LIST_STEP: usize = 16;

#[cfg(test)]
thread_local! {
  /// The most entries one listing step read on this thread since [`take_most_listed`].
  static MOST_LISTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
  /// Entries inspected by the last [`Drive::upcoming_texts`] call on this thread.
  static LAST_UPCOMING_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
  /// B-tree entries materialized from `Index::dir_entries_after` during the last [`Drive::upcoming_texts_with_index`] call.
  static LAST_UPCOMING_LISTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Notes a listing step's entries, for the tests that hold every step to [`LIST_STEP`].
#[cfg(test)]
fn note_listed(entries: usize) {
  MOST_LISTED.with(|most| most.set(most.get().max(entries)));
}

/// A listing step's entries are no one's to note outside the tests.
#[cfg(not(test))]
fn note_listed(_entries: usize) {}

/// Notes how many entries [`Drive::upcoming_texts`] inspected, for bounded-scan tests.
#[cfg(test)]
fn note_upcoming_scanned(entries: usize) {
  LAST_UPCOMING_SCANNED.with(|last| last.set(entries));
}

/// Outside tests, prefetch scan counts are not tracked.
#[cfg(not(test))]
fn note_upcoming_scanned(_entries: usize) {}

/// Notes how many entries [`Drive::upcoming_texts_with_index`] materialized via `dir_entries_after`.
#[cfg(test)]
fn note_upcoming_listed(entries: usize) {
  LAST_UPCOMING_LISTED.with(|last| last.set(entries));
}

/// Outside tests, prefetch listing counts are not tracked.
#[cfg(not(test))]
fn note_upcoming_listed(_entries: usize) {}

/// The most entries one listing step read on this thread since the last call, and the tally begun again.
#[cfg(test)]
pub(crate) fn take_most_listed() -> usize {
  MOST_LISTED.with(|most| most.replace(0))
}

/// How many directory entries the last [`Drive::upcoming_texts`] call inspected on this thread.
#[cfg(test)]
pub(crate) fn take_last_upcoming_scanned() -> usize {
  LAST_UPCOMING_SCANNED.with(|last| last.replace(0))
}

/// How many B-tree entries the last [`Drive::upcoming_texts_with_index`] call materialized on this thread.
#[cfg(test)]
pub(crate) fn take_last_upcoming_listed() -> usize {
  LAST_UPCOMING_LISTED.with(|last| last.replace(0))
}

/// A property list's properties in name order, each name UTF-8 as every property name is.
fn property_list<R: Repository + ?Sized>(
  repository: &R,
  list: PropertyList,
) -> Result<Vec<(String, Vec<u8>)>, DriveFailure> {
  let PropertyList::Held { identity, .. } = list else {
    return Ok(Vec::new());
  };
  let held = repository
    .properties(&identity)
    .ok_or_else(DriveFailure::corrupt)?;
  let mut properties = Vec::with_capacity(held.len());
  for (name, value) in held {
    let name = std::str::from_utf8(name).map_err(|_| DriveFailure::corrupt())?;
    properties.push((name.to_owned(), value.to_vec()));
  }
  properties.sort_unstable_by(|left, right| left.0.cmp(&right.0));
  Ok(properties)
}

/// `svn_prop_diffs` from `source` to `target`, both in name order: each source property removed or
/// changed, then each property new to the target.
fn property_changes(
  source: &[(String, Vec<u8>)],
  target: &[(String, Vec<u8>)],
) -> Vec<(String, Option<Vec<u8>>)> {
  let find = |list: &[(String, Vec<u8>)], wanted: &str| {
    list
      .binary_search_by(|(name, _)| name.as_str().cmp(wanted))
      .ok()
      .and_then(|at| list.get(at))
      .map(|(_, value)| value.clone())
  };
  let mut changes = Vec::new();
  for (name, value) in source {
    match find(target, name) {
      None => changes.push((name.clone(), None)),
      Some(now) if now != *value => changes.push((name.clone(), Some(now))),
      Some(_) => {}
    }
  }
  for (name, value) in target {
    if find(source, name).is_none() {
      changes.push((name.clone(), Some(value.clone())));
    }
  }
  changes
}

/// The whole-window path the drive took before A-751, kept as its tests' oracle.
#[cfg(test)]
/// The one window that makes `target`, at most a window's room, from `source`, at most as much: the
/// target as new data when the source is empty (`compute_window`), else the deltifier's window, its
/// source view counted from the source piece's start.
fn window_of(source: &[u8], target: &[u8]) -> Result<Window, DriveFailure> {
  use crate::svndiff::deltas;
  use std::num::NonZeroUsize;
  let length = u64::try_from(target.len()).map_err(|_| DriveFailure::corrupt())?;
  if source.is_empty() {
    return Ok(Window {
      source_offset: 0,
      source_len: 0,
      target_len: length,
      instructions: vec![Instruction::New { length }],
      new_data: target.to_vec(),
    });
  }
  let room = usize::try_from(WINDOW_LIMIT)
    .ok()
    .and_then(NonZeroUsize::new)
    .ok_or_else(DriveFailure::corrupt)?;
  deltas(source, target, room)
    .map_err(|_| DriveFailure::corrupt())?
    .next()
    .ok_or_else(DriveFailure::corrupt)
}

/// A text delta a drive is sending, as one step of its window takes it ([`window_unit`]).
pub(crate) struct Delta<'a> {
  /// The target text.
  pub(crate) text: Text,
  /// The text the delta applies to, if any.
  pub(crate) source: Option<Text>,
  /// How many bytes of the target the windows have sent.
  pub(crate) sent: &'a mut u64,
  /// Whether the delta's svndiff header is sent.
  pub(crate) header_sent: &'a mut bool,
}

/// One step of a delta's next window, `txdelta_next_window`'s (A-751), using the default
/// [`STEP_WORK`] slice for callers without a derived shard copy slice.
pub(crate) fn window_unit<R: Repository + ?Sized>(
  work_held: &mut Option<Box<WindowWork>>,
  delta: Delta<'_>,
  encoding_and_repo: ((Version, Compression), &R),
  sink: &mut dyn FnMut(usize, usize, Vec<u8>),
) -> Result<(), Halt> {
  window_unit_with(work_held, delta, encoding_and_repo, STEP_WORK, sink)
}

/// One step of a delta's next window, `txdelta_next_window`'s (A-751), reading and writing up to
/// `copy_step` bytes per step (derived from the shard's copy slice up to [`WINDOW_LIMIT`]) while
/// keeping xdelta CPU work bounded by [`STEP_WORK`].
pub(crate) fn window_unit_with<R: Repository + ?Sized>(
  work_held: &mut Option<Box<WindowWork>>,
  delta: Delta<'_>,
  (encoding, repository): ((Version, Compression), &R),
  copy_step: usize,
  sink: &mut dyn FnMut(usize, usize, Vec<u8>),
) -> Result<(), Halt> {
  let mut work = match work_held.take() {
    Some(work) => work,
    None => Box::new(begun_window(*delta.sent, delta.source, &delta.text)?),
  };
  let read = if work.target.len() < work.target_len {
    let piece = (*delta.sent, work.target_len);
    Some(read_piece(
      repository,
      &delta.text,
      piece,
      copy_step,
      (&mut work.target, &mut work.target_cache),
    ))
  } else if work.source.len() < work.source_len {
    let source = delta.source.ok_or_else(DriveFailure::corrupt)?;
    let piece = (work.view, work.source_len);
    Some(read_piece(
      repository,
      &source,
      piece,
      copy_step,
      (&mut work.source, &mut work.source_cache),
    ))
  } else {
    None
  };
  let units = if let Some(read) = read {
    match read {
      Ok(units) => units,
      // A wait keeps the window's work, the pieces read so far among it, for the step that reads on.
      Err(halt @ Halt::Waiting(_)) => {
        *work_held = Some(work);
        return Err(halt);
      }
      Err(halt) => return Err(halt),
    }
  } else if work.making.as_ref().and_then(WindowMaking::made).is_none() {
    make_window(&mut work, encoding)?
  } else {
    let (sent, done) = send_piece(&mut work, delta.header_sent, encoding.0, copy_step, sink)?;
    note_units(sent);
    if done {
      let length = u64::try_from(work.target_len).map_err(|_| DriveFailure::corrupt())?;
      *delta.sent = delta.sent.saturating_add(length);
      return Ok(());
    }
    *work_held = Some(work);
    return Ok(());
  };
  note_units(units);
  *work_held = Some(work);
  Ok(())
}

/// The most units a window step takes: [`STEP_WORK`] bytes read or sent, or [`STEP_WORK`] of the maker's units and its
/// overrun ([`crate::svndiff::STEP_OVERRUN`]).
#[cfg(test)]
pub(crate) const WINDOW_STEP_UNITS: usize = STEP_WORK + crate::svndiff::STEP_OVERRUN;

#[cfg(test)]
thread_local! {
  /// The most units one window step took on this thread since [`take_most_window_units`] (A-751's bound, by test).
  static MOST_WINDOW_UNITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Notes a window step's units, for the tests that hold every step to [`WINDOW_STEP_UNITS`].
#[cfg(test)]
fn note_units(units: usize) {
  MOST_WINDOW_UNITS.with(|most| most.set(most.get().max(units)));
}

/// A window step's units are no one's to note outside the tests.
#[cfg(not(test))]
fn note_units(_units: usize) {}

/// The most units one window step took on this thread since the last call, and the tally begun again.
#[cfg(test)]
pub(crate) fn take_most_window_units() -> usize {
  MOST_WINDOW_UNITS.with(|most| most.replace(0))
}

/// [`STEP_WORK`] units of the window's making, begun once both pieces are read.
fn make_window(
  work: &mut WindowWork,
  (version, compression): (Version, Compression),
) -> Result<usize, DriveFailure> {
  let making = match &mut work.making {
    Some(making) => making,
    None => work.making.insert(
      WindowMaking::new(
        (work.view, work.source_len),
        work.target_len,
        version,
        compression,
      )
      .map_err(|_| DriveFailure::corrupt())?,
    ),
  };
  let before = making.units_taken();
  making
    .step(&work.source, &work.target, STEP_WORK)
    .map_err(|_| DriveFailure::corrupt())?;
  usize::try_from(making.units_taken().saturating_sub(before)).map_err(|_| DriveFailure::corrupt())
}

/// The made window's next piece, up to `copy_step` bytes of its current write, written into
/// `scratch` (cleared first, reusing its allocation across pieces). Returns `Some((total, at, done))`
/// or `None` when no non-empty write remains.
fn send_piece_into(
  work: &mut WindowWork,
  header_sent: &mut bool,
  version: Version,
  copy_step: usize,
  scratch: &mut Vec<u8>,
) -> Result<Option<(usize, usize, bool)>, DriveFailure> {
  let made = work
    .making
    .as_ref()
    .and_then(WindowMaking::made)
    .ok_or_else(DriveFailure::corrupt)?;
  let header = Encoder::new(version).header();
  let owed = *work.header.get_or_insert(!*header_sent);
  let writes = window_writes(&made, owed.then_some(&header[..]), version);
  let Some(write) = writes.get(work.write) else {
    return Ok(None);
  };
  let total = write.iter().map(|part| part.len()).sum::<usize>();
  let at = work.at;
  piece_into(write, at, copy_step.max(1), scratch);
  *header_sent = true;
  work.at = work.at.saturating_add(copy_step.max(1)).min(total);
  if work.at >= total {
    work.write = work.write.saturating_add(1);
    work.at = 0;
  }
  Ok(Some((total, at, work.write >= writes.len)))
}

/// The made window's next piece, up to `copy_step` bytes of its current write, passed to `sink`.
fn send_piece(
  work: &mut WindowWork,
  header_sent: &mut bool,
  version: Version,
  copy_step: usize,
  sink: &mut dyn FnMut(usize, usize, Vec<u8>),
) -> Result<(usize, bool), DriveFailure> {
  let mut piece = Vec::new();
  let Some((total, at, done)) = send_piece_into(work, header_sent, version, copy_step, &mut piece)?
  else {
    return Ok((0, true));
  };
  let sent = piece.len();
  sink(total, at, piece);
  Ok((sent, done))
}

/// The window `txdelta_next_window` makes next of `text` with `sent` bytes of it sent: its target
/// piece's length, and its source piece's, viewed where the target piece starts, or where the source
/// ended.
fn begun_window(sent: u64, source: Option<Text>, text: &Text) -> Result<WindowWork, DriveFailure> {
  let corrupt = |_| DriveFailure::corrupt();
  let target_len =
    usize::try_from(text.size.saturating_sub(sent).min(WINDOW_LIMIT)).map_err(corrupt)?;
  let source_size = source.map_or(0, |source| source.size);
  let view = sent.min(source_size);
  let source_len =
    usize::try_from(source_size.saturating_sub(view).min(WINDOW_LIMIT)).map_err(corrupt)?;
  Ok(WindowWork {
    view,
    target: Vec::with_capacity(target_len),
    target_len,
    source: Vec::with_capacity(source_len),
    source_len,
    making: None,
    header: None,
    write: 0,
    at: 0,
    target_cache: crate::reads::WindowCache::new(),
    source_cache: crate::reads::WindowCache::new(),
  })
}

/// Up to `copy_step` more bytes of `text`'s piece from `offset` read into `piece`, short of `want`:
/// the bytes read.
fn read_piece<R: Repository + ?Sized>(
  repository: &R,
  text: &Text,
  (offset, want): (u64, usize),
  copy_step: usize,
  (piece, cache): (&mut Vec<u8>, &mut crate::reads::WindowCache),
) -> Result<usize, Halt> {
  let at = u64::try_from(piece.len())
    .ok()
    .and_then(|read| offset.checked_add(read))
    .ok_or_else(DriveFailure::corrupt)?;
  let Some(run) = repository
    .text_in(&text.identity, at, cache)
    .filter(|run| !run.is_empty())
  else {
    // A piece the repository reads asynchronously is waited for; any other text it lacks is corrupt.
    if repository.fetchable(&text.identity, at) {
      return Err(Halt::Waiting(Wanted {
        text: text.identity,
        offset: at,
      }));
    }
    return Err(Halt::Failed(DriveFailure::corrupt()));
  };
  let take = run
    .len()
    .min(want.saturating_sub(piece.len()))
    .min(copy_step.max(1));
  piece.extend_from_slice(run.get(..take).ok_or_else(DriveFailure::corrupt)?);
  Ok(take)
}

/// Maximum writes emitted per svndiff window (header, integers, instructions, new data).
/// Shape: `svndiff.c` `window_handler` issues at most four stream writes per window.
const MAX_WINDOW_WRITES: usize = 4;

/// Maximum slice parts concatenated into one svndiff write (header + integers + prefix + body).
/// Shape: `send_simple_insertion_window`'s first write joins up to four slices.
const MAX_WRITE_PARTS: usize = 4;

/// Stack-allocated non-empty stream writes for one made svndiff window (zero heap allocations).
struct WindowWrites<'a> {
  /// Non-empty writes in order, each padded with empty trailing slices.
  writes: [[&'a [u8]; MAX_WRITE_PARTS]; MAX_WINDOW_WRITES],
  /// Count of populated writes (`0..=MAX_WINDOW_WRITES`).
  len: usize,
}

impl<'a> WindowWrites<'a> {
  /// Returns the `index`-th non-empty write's parts slice, if present.
  fn get(&self, index: usize) -> Option<&[&'a [u8]]> {
    (index < self.len)
      .then(|| {
        self
          .writes
          .get(index)
          .map(<[&[u8]; MAX_WRITE_PARTS]>::as_slice)
      })
      .flatten()
  }

  /// Appends `parts` when at least one slice is non-empty.
  fn push(&mut self, parts: [&'a [u8]; MAX_WRITE_PARTS]) {
    if parts.iter().any(|part| !part.is_empty())
      && let Some(slot) = self.writes.get_mut(self.len)
    {
      *slot = parts;
      self.len = self.len.saturating_add(1);
    }
  }
}

/// A made window's writes as `svndiff.c` makes them (`crate::report::editor`'s `DeltaWrites`),
/// assembled on the stack with zero heap allocations.
fn window_writes<'a>(
  made: &Made<'a>,
  header: Option<&'a [u8]>,
  version: Version,
) -> WindowWrites<'a> {
  let header = header.unwrap_or_default();
  let [instruction_prefix, instructions] = made.instructions;
  let [new_prefix, new_data] = made.new_data;
  let simple = version == Version::Zero && matches!(made.ops, [Instruction::New { .. }]);
  let mut writes = WindowWrites {
    writes: [[&[]; MAX_WRITE_PARTS]; MAX_WINDOW_WRITES],
    len: 0,
  };
  if simple {
    writes.push([header, made.integers, instruction_prefix, instructions]);
    writes.push([new_prefix, new_data, &[], &[]]);
  } else {
    writes.push([header, &[], &[], &[]]);
    writes.push([made.integers, &[], &[], &[]]);
    writes.push([instruction_prefix, instructions, &[], &[]]);
    writes.push([new_prefix, new_data, &[], &[]]);
  }
  writes
}

/// Copies up to `most` bytes of the write made of `parts`, starting at `at`, into `piece` (cleared
/// first so callers reuse capacity across delta pieces).
fn piece_into(parts: &[&[u8]], at: usize, most: usize, piece: &mut Vec<u8>) {
  piece.clear();
  let mut skip = at;
  for part in parts {
    if piece.len() >= most {
      break;
    }
    if skip >= part.len() {
      skip = skip.saturating_sub(part.len());
      continue;
    }
    let rest = part.get(skip..).unwrap_or_default();
    let take = rest.len().min(most.saturating_sub(piece.len()));
    piece.extend_from_slice(rest.get(..take).unwrap_or_default());
    skip = 0;
  }
}
