//! The Subversion index (§4.17.4 "2. The Subversion index" and piece 4; A-553): every node-revision a stock client can
//! ask about, with the identities FSFS gives it, computed from each revision's changed-path record alone.
//!
//! A repository is one green whose version N is revision N (§4.17.1). What a client reads about a node beyond its bytes
//! is FSFS's bookkeeping, not the tree's: its created revision, which the out-of-date test, `stat` and
//! `svn:entry:committed-rev` read; whether two nodes are related, which the reporter and `svn_fs_node_relation` read;
//! its predecessor, copy source and copy root; and the count of nodes with `svn:mergeinfo` at and beneath a directory.
//! This module computes all of it as FSFS would have, from the revisions' changed-path rows (§4.17.4 item 3.5) and the
//! facts of the nodes they name. So a replica or a holder recomputes the index from what it already holds and never
//! receives it, and a holder whose recomputation differs is fatal and loud (§4.16).
//!
//! What it keeps:
//! - **Node rows**, one per node-revision (`structure` 551-588): its kind; its node identity, where its line of history
//!   was born, and its copy identity; its created path and revision; its predecessor and the count of predecessors; its
//!   copy source; its copy root; its text's content identity, MD5, SHA-1 and size; its property list's identity and
//!   whether it holds `svn:mergeinfo` (FSFS's `minfo-here`); and the count of nodes holding `svn:mergeinfo` at and
//!   beneath it (`minfo-cnt`).
//! - **History lists**, per path: the revisions at which a node-revision was created at the path, deletions included.
//! - **Shape lists**, per path: the revisions at which it was added, copied to, replaced or deleted, which decide what
//!   stands beneath it.
//! - **Revision rows**: each revision's changed-path rows sorted by path, and its transaction's name.
//!
//! How each row is made: by FSFS's own rules, read in its code (Subversion's `1.14.x` branch at `d434dc14`,
//! `libsvn_fs_fs`; `docs/wip/research/vcs-servers-subversion.md` §5):
//! - Every revision begins with a new node-revision of the root whose predecessor is the previous root, even a revision
//!   that changes nothing (`transaction.c` `create_new_txn_noderev_from_rev`, run when a transaction is made).
//! - A row is applied as FSFS applies the editor call it records. The path's directories are opened from the root, each
//!   one's copy-identity inheritance decided against its parent as that parent stands when opened (`tree.c`
//!   `open_path`, `get_copy_inheritance`); then each is made mutable from the root down, a new node-revision of the old
//!   one with the old as its predecessor (`make_path_mutable`, `dag.c` `svn_fs_fs__dag_clone_child`). That is FSFS's
//!   bubble-up: a directory's created revision is the last revision that changed anything beneath it. An addition is a
//!   new node with its parent's copy identity and copy root (`make_entry`); a copy keeps its source's node identity,
//!   takes a fresh copy identity and is its own copy root (`svn_fs_fs__dag_copy`); a deletion removes the path and
//!   everything beneath it; a modification sets the text or the property list of the node made mutable. A replacement
//!   is the deletion and then the addition, so a replacement by a copy of the very node-revision it replaces is a copy
//!   like any other: `copy_helper` (`tree.c`) records nothing only for a copy onto a node still standing at its
//!   destination, which no record holds (A-652).
//! - A revision's rows are applied in path order, parents first, against revision N - 1. That is the state FSFS's
//!   commit leaves (`tree.c` `merge()`): a directory changed both by the transaction and by the revisions since its base
//!   must keep its node and copy identity on both sides, or the commit is a conflict ("not a direct modification of
//!   ANCESTOR-ENTRY"), and its predecessor is then pointed at the newer revision's (`svn_fs_fs__dag_update_ancestry`).
//!   So for every commit FSFS accepts, the identities made against N - 1 are the ones FSFS committed.
//! - FSFS makes nodes mutable in its drive's order, and a stock client sends file texts last, in an order of its own,
//!   so an inheritance FSFS decides against a parent may meet that parent before or after the same transaction made it
//!   mutable. The oracle replays every generated revision in random drive orders as well as in path order, copies into
//!   their own subtrees among them, and every identity, copy root and predecessor comes out the same (module tests).
//! - A new node or copy identity is the revision and a number counted from zero within it, as FSFS's format 3 and later
//!   write `<number>-<revision>` (`structure`, "Node-revision IDs"). FSFS numbers in its drive's order and the index in
//!   path order; only equality between identities is ever read.
//!
//! Reading: the node at a path in a revision is the path's own last history entry at or before that revision, unless
//! one of its directories was added, copied to, replaced or deleted after that entry; then the latest such change
//! decides (a deeper directory's, when two share a revision, since path order applied it last). A deletion, or an
//! addition without history, leaves nothing at the path; a copy gives the node at the same place beneath the copy's
//! source, in the source's revision. So a file beneath a branch is its trunk node-revision, created on trunk, until it
//! changes on the branch, as FSFS shares it. The node relation follows (`svn_fs.h`'s three answers): the same
//! node-revision is unchanged, the same node identity a common ancestor, anything else unrelated. A directory's
//! listing (`Index::children`, `Index::listing`; A-759) is its node-revision's children map: every directory row
//! holds a persistent ordered map of its children's names and node-revisions (`children`), made as the row is made (a
//! clone keeps its predecessor's map and its parent's map points the name at it; an addition sets the name in its
//! parent's; a deletion removes it; a copy shares its source's map whole), its nodes shared between successors and
//! charged to the room. So a listing resolves the directory once and walks its live children; the oracle holds every
//! directory of every generated revision to the naive tree's, and each listed child to the node its path resolves to.
//!
//! Every record is checked whole before anything changes, and a refused record leaves the index as it was: a path out
//! of Subversion's canonical form; two rows for one path; a row naming a path its own revision leaves absent or present
//! against its action; a directory of a row's path that is a file; the root added, deleted or replaced; a kind that
//! differs from the node or copy source a row names; a copy whose source is past the previous revision or absent
//! there; a text on a directory; a row whose fields contradict each other, `svn:mergeinfo` gained or lost without the mergeinfo flag among
//! them; and an index that would outgrow the room its caller gives. Each refusal is typed and names the Subversion error
//! it is answered with ([`IndexRefusal::subversion_code`]). A record can be checked first ([`Index::plan`]) and
//! committed later ([`Index::commit_planned`]), as the owner's commit step checks a revision before its log records it
//! and commits it after (A-655); a plan committed after another revision was appended is refused, typed, with nothing
//! changed.
//!
//! The room is the caller's: the most entries (node rows and deletions) the index may hold, which the owner derives
//! from its shard's room (§4.17.4 item 12); every other table grows at most linearly in them. Holding the tables as
//! content with a mutable tail is §4.17.1's object store (shared piece 3), and slicing one large revision under a shard's
//! budget is the server's; this module is the rows and their rules.
//!
//! No I/O, no clock, no randomness, no panic.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// A directory's listing page: its entries (each name with its node-revision), and whether more follow.
pub type Listing = (Vec<(String, NodeRevisionId)>, bool);

/// Maximum entries per persistent directory child B-tree node (`children::MOST_ENTRIES`).
/// Derived: 32 entries × 8 bytes = 256 bytes (four cache lines).
pub const DIR_MAP_FANOUT: usize = children::MOST_ENTRIES;

/// One child entry difference between two directory node-revisions, in byte order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirDiff {
  /// Child present only in the source directory.
  Removed {
    /// Child name.
    name: String,
    /// Source node-revision.
    source: NodeRevisionId,
  },
  /// Child present only in the target directory.
  Added {
    /// Child name.
    name: String,
    /// Target node-revision.
    target: NodeRevisionId,
  },
  /// Child present in both directories with distinct node-revisions.
  Changed {
    /// Child name.
    name: String,
    /// Source node-revision.
    source: NodeRevisionId,
    /// Target node-revision.
    target: NodeRevisionId,
  },
}

/// One bounded structural diff page between two directory node-revisions ([`Index::dir_diff_after`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirDiffStep {
  /// Child differences discovered in byte order.
  pub diffs: Vec<DirDiff>,
  /// Cursor name for the next call when `more` is true.
  pub resume_after: Option<String>,
  /// Whether entries remain past `resume_after`.
  pub more: bool,
  /// Non-vacuity count of unchanged persistent B-tree subtrees skipped in O(1).
  pub skipped_subtrees: u64,
}

/// A revision number. Revision 0 is the empty root every repository starts with (`svn_fs.h` 1021-1104; notes §5).
pub type Revision = u64;

/// A content identity: the BLAKE3 digest the green names content by (§4.11).
pub type ContentIdentity = [u8; 32];

/// A property list as pairs: each property's name and value, in the list's order.
pub type PropertyPairs = Vec<(Vec<u8>, Vec<u8>)>;

/// The root directory's path, the one path with no parent.
/// Format: Subversion's canonical absolute path of the root (`svn_fspath__is_canonical`).
const ROOT: &str = "/";

/// The character between a path's names.
/// Format: Subversion's path separator (`svn_fspath__join`).
const SEPARATOR: char = '/';

/// The name that means the directory itself, which no stored path holds.
/// Format: `svn_fs__path_valid` refuses "'.' or '..' element\[s\]" (`libsvn_fs/fs-loader.c`).
const CURRENT_DIRECTORY: &str = ".";

/// The name that means the parent directory, which no stored path holds.
/// Format: `svn_fs__path_valid` (`libsvn_fs/fs-loader.c`).
const PARENT_DIRECTORY: &str = "..";

/// The characters no stored name holds: a line feed, which `svn_fs__path_valid` refuses because "svn:mergeinfo and
/// friends can't handle them", and a NUL, which ends a C string.
/// Format: `libsvn_fs/fs-loader.c` `svn_fs__path_valid`.
const FORBIDDEN_IN_NAMES: [char; 2] = ['\n', '\0'];

/// The bytes besides ASCII letters and digits a transaction's name may hold.
/// Format: "Transaction names are guaranteed to contain only letters (upper- and lower-case), digits, `-', and `.'"
/// (`svn_fs.h`; research notes §5).
const TRANSACTION_NAME_PUNCTUATION: [u8; 2] = *b"-.";

/// The node identity of the root directory, the same in every revision.
/// Format: FSFS's root node id `0` (`structure`, "Node-revision IDs"; `svn_fs_fs__id_part_is_root`).
const ROOT_NODE: NodeId = NodeId {
  revision: 0,
  number: 0,
};

/// The copy identity of everything never copied: the root's, which what is made beneath it inherits.
/// Format: FSFS's root copy id `0` (`structure`, "Copy-IDs and copy roots"; `svn_fs_fs__id_part_is_root`).
const ROOT_COPY: CopyId = CopyId {
  revision: 0,
  number: 0,
};

/// Revision 0's root, the index's first row: its own copy root, and every later root's.
/// Format: "if no ancestor directories derive from a copy operation, then the copyroot field identifies the root
/// directory of rev 0" (`structure`, "Copy-IDs and copy roots"); "For the transaction root, the copyroot never changes"
/// (`transaction.c` `create_new_txn_noderev_from_rev`).
const FIRST_ROOT: NodeRevisionId = NodeRevisionId(0);

/// What one node holding `svn:mergeinfo` adds to the count of every directory above it and its own.
/// Format: `minfo-cnt`, "The number of nodes under (and including) this node which have svn:mergeinfo" (`structure`).
const ONE_NODE: u64 = 1;

/// `SVN_ERR_FS_GENERAL`.
/// Format: the filesystem category's start, 120,000 + 8 × 5,000 = 160,000, plus 0 (`svn_error_codes.h` 121-122,
/// 581-582).
const SVN_ERR_FS_GENERAL: u32 = 160_000;

/// `SVN_ERR_FS_CORRUPT`.
/// Format: the filesystem category's start plus 4 (`svn_error_codes.h` 597-598).
const SVN_ERR_FS_CORRUPT: u32 = 160_004;

/// `SVN_ERR_FS_PATH_SYNTAX`.
/// Format: the filesystem category's start plus 5 (`svn_error_codes.h` 601-602).
const SVN_ERR_FS_PATH_SYNTAX: u32 = 160_005;

/// `SVN_ERR_FS_NO_SUCH_REVISION`.
/// Format: the filesystem category's start plus 6 (`svn_error_codes.h`).
const SVN_ERR_FS_NO_SUCH_REVISION: u32 = 160_006;

/// `SVN_ERR_FS_NOT_FOUND`.
/// Format: the filesystem category's start plus 13 (`svn_error_codes.h`).
const SVN_ERR_FS_NOT_FOUND: u32 = 160_013;

/// `SVN_ERR_FS_ID_NOT_FOUND`.
/// Format: the filesystem category's start plus 14 (`svn_error_codes.h`).
const SVN_ERR_FS_ID_NOT_FOUND: u32 = 160_014;

/// `SVN_ERR_FS_NOT_DIRECTORY`.
/// Format: the filesystem category's start plus 16 (`svn_error_codes.h`).
const SVN_ERR_FS_NOT_DIRECTORY: u32 = 160_016;

/// `SVN_ERR_FS_NOT_FILE`.
/// Format: the filesystem category's start plus 17 (`svn_error_codes.h`).
const SVN_ERR_FS_NOT_FILE: u32 = 160_017;

/// `SVN_ERR_FS_ALREADY_EXISTS`.
/// Format: the filesystem category's start plus 20 (`svn_error_codes.h`).
const SVN_ERR_FS_ALREADY_EXISTS: u32 = 160_020;

/// `SVN_ERR_FS_ROOT_DIR`, "Attempt to remove or recreate fs root dir".
/// Format: the filesystem category's start plus 21 (`svn_error_codes.h`).
const SVN_ERR_FS_ROOT_DIR: u32 = 160_021;

/// `SVN_ERR_FS_TXN_OUT_OF_DATE`, which FSFS's commit answers "Transaction out of date" when its transaction's base is
/// no longer the youngest revision (`transaction.c` `commit_body` 3784-3786).
/// Format: the filesystem category's start plus 28 (`svn_error_codes.h` 693-694).
const SVN_ERR_FS_TXN_OUT_OF_DATE: u32 = 160_028;

/// A node's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeKind {
  /// A file: bytes and properties.
  File,
  /// A directory: entries and properties.
  Directory,
}

/// A node identity: the line of history a node-revision belongs to, born at an addition and kept by every change and
/// every copy of it. FSFS writes it `<number>-<revision>` (`structure`, "Node-revision IDs").
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId {
  /// The revision the line was born in; 0 for the root's.
  pub revision: Revision,
  /// Its number among the lines born in that revision.
  pub number: u64,
}

/// A copy identity: which copy, true or soft, a node-revision descends through; FSFS writes it as a node identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CopyId {
  /// The revision the copy was made in; 0 for what was never copied.
  pub revision: Revision,
  /// Its number among the copy identities that revision made.
  pub number: u64,
}

/// A node-revision of one index: what FSFS's node-revision ID names, compared only for equality and order.
/// Stored as `u32` (matching `children::FlatNode` 32-bit map items and `EMPTY_SLOT` sentinel checking
/// in [`Index::check_plan`]), cutting `HistoryEntry` from 24 B to 16 B and compacting [`Row`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeRevisionId(u32);

impl NodeRevisionId {
  /// Row index as `usize`, checked for narrow pointer widths.
  fn index(self) -> Option<usize> {
    usize::try_from(self.0).ok()
  }
}

/// A file's text as the green holds it and a client checks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Text {
  /// The content identity the green holds the bytes by.
  pub identity: ContentIdentity,
  /// The MD5 digest `apply-textdelta` and `close-file` carry.
  pub md5: [u8; 16],
  /// The SHA-1 digest FSFS format 4 and later keep.
  pub sha1: [u8; 20],
  /// The text's length in bytes.
  pub size: u64,
}

/// A node's property list: none, or a sorted list held as content and named by its identity (§4.17.4 item 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyList {
  /// No properties; FSFS omits the representation.
  Empty,
  /// A list held as content.
  Held {
    /// The list's content identity.
    identity: ContentIdentity,
    /// Whether it holds `svn:mergeinfo` (FSFS's `minfo-here`).
    has_mergeinfo: bool,
  },
}

impl PropertyList {
  /// Whether the list holds `svn:mergeinfo`.
  pub fn has_mergeinfo(self) -> bool {
    matches!(
      self,
      Self::Held {
        has_mergeinfo: true,
        ..
      }
    )
  }
}

/// What a revision did to a path, as its changed-path row names it (`structure`, "The changed-path data").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
  /// The path was absent and now holds a new node, or a copy.
  Add,
  /// The path held a node and now holds nothing, nor does anything that was beneath it.
  Delete,
  /// The path held a node, which was deleted, and now holds a new node, or a copy.
  Replace,
  /// The path's node changed its text, its property list or both.
  Modify,
}

/// Where a copy was made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopySource {
  /// The source's path.
  pub path: String,
  /// The revision the source was read in, before the copy's own.
  pub revision: Revision,
}

/// One changed-path row of a revision, with the facts of the node it leaves (§4.17.4 item 3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedPath {
  /// The path, in Subversion's canonical form.
  pub path: String,
  /// What the revision did to it.
  pub action: Action,
  /// The kind of the node it leaves, or for a deletion the kind of the node deleted (FSFS format 4 and later).
  pub kind: NodeKind,
  /// The copy source of an addition or a replacement made by a copy.
  pub copy_from: Option<CopySource>,
  /// The text the row leaves when it changed the text (FSFS's `text-mod`); otherwise the node keeps its predecessor's
  /// or its copy source's text, and a new file without one is empty.
  pub text: Option<Text>,
  /// The property list the row leaves when it changed the properties (FSFS's `prop-mod`); otherwise the node keeps its
  /// predecessor's or its copy source's list, and a new node without one has none.
  pub properties: Option<PropertyList>,
  /// Whether `svn:mergeinfo` was set, changed or deleted (FSFS's `mergeinfo-mod`).
  pub mergeinfo_modified: bool,
}

/// One revision's record: what the index is computed from (§4.17.4 item 3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevisionRecord {
  /// The transaction's name (§4.17.4 item 3.1).
  pub transaction: String,
  /// The changed-path rows, in any order.
  pub changes: Vec<ChangedPath>,
}

/// How two node-revisions are related (`svn_fs.h` `svn_fs_node_relation_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeRelation {
  /// Different lines of history.
  Unrelated,
  /// The same node-revision.
  Unchanged,
  /// Different node-revisions of one line of history.
  CommonAncestor,
}

/// What happened at a path in one revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HistoryEvent {
  /// A node-revision was created at the path.
  Created(NodeRevisionId),
  /// The path's node-revision was deleted.
  Deleted(NodeRevisionId),
}

/// One entry of a path's history list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HistoryEntry {
  /// The revision.
  pub revision: Revision,
  /// What it did at the path.
  pub event: HistoryEvent,
}

impl HistoryEntry {
  /// The node-revision this entry left at its path, if any.
  fn created(self) -> Option<NodeRevisionId> {
    match self.event {
      HistoryEvent::Created(node) => Some(node),
      HistoryEvent::Deleted(_) => None,
    }
  }
}

/// Which of a row's own fields contradict each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowShape {
  /// A deletion carrying a copy source, a text or a property list.
  DeleteCarriesChange,
  /// A modification carrying a copy source.
  ModifyCopies,
  /// A modification changing neither the text nor the property list.
  ModifyChangesNothing,
  /// The mergeinfo flag on a row that does not change the property list.
  MergeinfoWithoutProperties,
  /// A node that gains or loses `svn:mergeinfo` without the mergeinfo flag.
  MergeinfoUnflagged,
}

/// Why the index refused a record or a question, each answered with a Subversion error
/// ([`IndexRefusal::subversion_code`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexRefusal {
  /// A path out of Subversion's canonical form (`SVN_ERR_FS_PATH_SYNTAX`).
  PathSyntax {
    /// The path.
    path: String,
  },
  /// A revision past the youngest, or a copy source not before its copy (`SVN_ERR_FS_NO_SUCH_REVISION`).
  NoSuchRevision {
    /// The revision.
    revision: Revision,
  },
  /// A path absent in a revision: a question's, a copy source's, or a row's or one of its directories' in the revision
  /// its record builds (`SVN_ERR_FS_NOT_FOUND`).
  NotFound {
    /// The path.
    path: String,
    /// The revision.
    revision: Revision,
  },
  /// A node-revision this index never made (`SVN_ERR_FS_ID_NOT_FOUND`).
  UnknownNodeRevision,
  /// An addition at a path its revision already holds (`SVN_ERR_FS_ALREADY_EXISTS`).
  AlreadyExists {
    /// The path.
    path: String,
  },
  /// A directory of a row's path that is a file (`SVN_ERR_FS_NOT_DIRECTORY`).
  NotDirectory {
    /// The file.
    path: String,
  },
  /// A text on a directory (`SVN_ERR_FS_NOT_FILE`).
  DirectoryText {
    /// The directory.
    path: String,
  },
  /// A row adding, deleting or replacing the root (`SVN_ERR_FS_ROOT_DIR`).
  RootChange,
  /// A row whose kind differs from the node it changes or deletes, or from its copy's source (`SVN_ERR_FS_CORRUPT`, as
  /// for every record no FSFS commit writes).
  KindMismatch {
    /// The row's path.
    path: String,
  },
  /// Two rows for one path (`SVN_ERR_FS_CORRUPT`).
  Duplicate {
    /// The path.
    path: String,
  },
  /// A row whose own fields contradict each other (`SVN_ERR_FS_CORRUPT`).
  Malformed {
    /// The row's path.
    path: String,
    /// How.
    shape: RowShape,
  },
  /// A transaction name that is empty or holds a byte `svn_fs.h` does not allow (`SVN_ERR_FS_CORRUPT`).
  TransactionName {
    /// The name.
    name: String,
  },
  /// The index would hold more entries than its caller's room (`SVN_ERR_FS_GENERAL`: Subversion has no closer error).
  Room {
    /// The entries it would hold.
    needed: usize,
    /// The room given.
    room: usize,
  },
  /// A plan committed after another revision was appended since it was made ([`Index::commit_planned`]): FSFS's
  /// commit of a transaction whose base is no longer the youngest (`SVN_ERR_FS_TXN_OUT_OF_DATE`).
  OutOfDate {
    /// The revision the plan makes.
    planned: Revision,
    /// The revision the index makes next.
    next: Revision,
  },
  /// A count or an identity past 2^64 - 1, or a row the index names and does not hold (`SVN_ERR_FS_CORRUPT`).
  Corrupt,
}

impl IndexRefusal {
  /// The number of the Subversion error a client is answered with.
  pub fn subversion_code(&self) -> u32 {
    match self {
      Self::PathSyntax { .. } => SVN_ERR_FS_PATH_SYNTAX,
      Self::NoSuchRevision { .. } => SVN_ERR_FS_NO_SUCH_REVISION,
      Self::NotFound { .. } => SVN_ERR_FS_NOT_FOUND,
      Self::UnknownNodeRevision => SVN_ERR_FS_ID_NOT_FOUND,
      Self::AlreadyExists { .. } => SVN_ERR_FS_ALREADY_EXISTS,
      Self::NotDirectory { .. } => SVN_ERR_FS_NOT_DIRECTORY,
      Self::DirectoryText { .. } => SVN_ERR_FS_NOT_FILE,
      Self::RootChange => SVN_ERR_FS_ROOT_DIR,
      Self::Room { .. } => SVN_ERR_FS_GENERAL,
      Self::OutOfDate { .. } => SVN_ERR_FS_TXN_OUT_OF_DATE,
      Self::KindMismatch { .. }
      | Self::Duplicate { .. }
      | Self::Malformed { .. }
      | Self::TransactionName { .. }
      | Self::Corrupt => SVN_ERR_FS_CORRUPT,
    }
  }
}

/// One node-revision's row (the module documentation's list), compacted to 88 bytes by storing
/// optional file texts, non-empty property lists, and copy sources in flat side tables on [`Index`]
/// (directories and propertyless nodes pay zero bytes in those tables).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
  /// Its kind.
  kind: NodeKind,
  /// Its line of history.
  node_id: NodeId,
  /// The copy it descends through.
  copy_id: CopyId,
  /// The number of the path it was created at.
  created_path: u32,
  /// The revision it was created in.
  created_revision: Revision,
  /// The node-revision it succeeds across copies, or [`EMPTY_SLOT`] when none.
  predecessor: u32,
  /// How many predecessors it has.
  predecessor_count: u64,
  /// Index into `Index::copy_sources`, or [`EMPTY_SLOT`] when not made by a copy.
  copy_from: u32,
  /// The node-revision made by the copy nearest above it in its history, or revision 0's root.
  copy_root: NodeRevisionId,
  /// Index into `Index::texts`, or [`EMPTY_SLOT`] for a directory or a file with no text.
  text: u32,
  /// Index into `Index::prop_lists`, or [`EMPTY_SLOT`] for [`PropertyList::Empty`].
  properties: u32,
  /// The nodes holding `svn:mergeinfo` at and beneath it.
  mergeinfo_count: u64,
  /// A directory's children, its map's handle ([`children`], A-759); [`children::EMPTY`] for a file and an empty
  /// directory.
  children: u32,
}

/// How a path's shape changed in one revision, which decides what stands beneath it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
  /// A new node without history: nothing beneath it but what is added after.
  Fresh,
  /// A copy: beneath it stands what stands beneath its source.
  Copied {
    /// The number of the source's path.
    from: u32,
    /// The source's revision.
    revision: Revision,
  },
  /// A deletion: nothing stands beneath it.
  Deleted,
}

/// One entry of a path's shape list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShapeEntry {
  /// The revision.
  revision: Revision,
  /// The change.
  shape: Shape,
}

/// Format: standard 64-bit FNV-1a offset basis (IETF draft-eastlake-fnv).
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Format: standard 64-bit FNV-1a prime (IETF draft-eastlake-fnv).
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Empty slot sentinel in [`PathTable`].
const EMPTY_SLOT: u32 = u32::MAX;

/// Computes the 64-bit FNV-1a hash of `bytes`.
fn fnv1a_64(bytes: &[u8]) -> u64 {
  let mut hash = FNV1A_OFFSET_BASIS;
  for &byte in bytes {
    hash ^= u64::from(byte);
    hash = hash.wrapping_mul(FNV1A_PRIME);
  }
  hash
}

/// Masks a 64-bit hash to a power-of-two table slot (`mask == slots.len() - 1`) before narrowing
/// to `W`, so 32-bit (`i686`) targets spread across all slots instead of collapsing hashes with
/// non-zero upper 32 bits onto slot `0`.
#[inline]
fn hash_slot_as<W: TryFrom<u64> + Default>(hash: u64, mask: u64) -> W {
  W::try_from(hash & mask).unwrap_or_default()
}

/// Flat open-addressed hash table mapping path strings in `Index::path_bytes` to their path numbers,
/// replacing `BTreeMap<Box<str>, usize>` to eliminate duplicate string allocations and tree nodes.
#[derive(Clone, Debug, Default)]
struct PathTable {
  /// Power-of-two slot array holding path numbers, or [`EMPTY_SLOT`] when unoccupied.
  slots: Vec<u32>,
  /// Number of occupied slots.
  count: usize,
}

impl PathTable {
  /// Looks up `path`'s number using `path_bytes` and `paths`.
  fn get(&self, path: &str, path_bytes: &str, paths: &[PathEntry]) -> Option<usize> {
    let mask = self.slots.len().checked_sub(1)?;
    let mut at: usize = hash_slot_as(
      fnv1a_64(path.as_bytes()),
      u64::try_from(mask).unwrap_or(u64::MAX),
    );
    for _ in 0..self.slots.len() {
      let slot = *self.slots.get(at)?;
      if slot == EMPTY_SLOT {
        return None;
      }
      let number = usize::try_from(slot).ok()?;
      if paths.get(number).and_then(|entry| entry.as_str(path_bytes)) == Some(path) {
        return Some(number);
      }
      at = (at.wrapping_add(1)) & mask;
    }
    None
  }

  /// Inserts `number` (whose string is already stored in `path_bytes`/`paths`) into the table.
  fn insert(&mut self, number: u32, path_bytes: &str, paths: &[PathEntry]) {
    if self.count.saturating_add(1).saturating_mul(2) > self.slots.len() {
      self.grow(path_bytes, paths);
    }
    let Some(path) = usize::try_from(number)
      .ok()
      .and_then(|idx| paths.get(idx))
      .and_then(|entry| entry.as_str(path_bytes))
    else {
      return;
    };
    Self::place(&mut self.slots, number, path);
    self.count = self.count.saturating_add(1);
  }

  /// Doubles slot capacity (starting from 16, one cache line of `u32` slots) and rehashes entries.
  fn grow(&mut self, path_bytes: &str, paths: &[PathEntry]) {
    /// Derived: 16 `u32` slots = 64 bytes, one cache line.
    const INITIAL_SLOTS: usize = 16;
    let next_len = self.slots.len().saturating_mul(2).max(INITIAL_SLOTS);
    let mut next = vec![EMPTY_SLOT; next_len];
    for &slot in &self.slots {
      if slot == EMPTY_SLOT {
        continue;
      }
      if let Some(path) = usize::try_from(slot)
        .ok()
        .and_then(|idx| paths.get(idx))
        .and_then(|entry| entry.as_str(path_bytes))
      {
        Self::place(&mut next, slot, path);
      }
    }
    self.slots = next;
  }

  /// Places `number` (with string `path`) into the first open slot in power-of-two slice `slots`.
  fn place(slots: &mut [u32], number: u32, path: &str) {
    let Some(mask) = slots.len().checked_sub(1) else {
      return;
    };
    let mut at: usize = hash_slot_as(
      fnv1a_64(path.as_bytes()),
      u64::try_from(mask).unwrap_or(u64::MAX),
    );
    for _ in 0..slots.len() {
      if let Some(slot) = slots.get_mut(at)
        && *slot == EMPTY_SLOT
      {
        *slot = number;
        return;
      }
      at = (at.wrapping_add(1)) & mask;
    }
  }
}

/// Inline-first entry list for per-path history and shape logs: stores 0 or 1 entry inline with
/// zero heap allocation (eliminating ~224 B + malloc metadata per single-event path), spilling to
/// `Vec<T>` only once a path accumulates two or more events.
#[derive(Clone, Debug, Default)]
enum CompactEntries<T> {
  /// No entries recorded yet.
  #[default]
  Empty,
  /// Single inline entry (zero heap allocation).
  One(T),
  /// Two or more entries on the heap.
  Many(Vec<T>),
}

impl<T> CompactEntries<T> {
  /// Borrows the entries as a contiguous slice.
  fn as_slice(&self) -> &[T] {
    match self {
      Self::Empty => &[],
      Self::One(entry) => core::slice::from_ref(entry),
      Self::Many(entries) => entries.as_slice(),
    }
  }

  /// Appends `entry` in order.
  fn push(&mut self, entry: T) {
    match core::mem::take(self) {
      Self::Empty => *self = Self::One(entry),
      Self::One(first) => *self = Self::Many(vec![first, entry]),
      Self::Many(mut entries) => {
        entries.push(entry);
        *self = Self::Many(entries);
      }
    }
  }
}

/// What the index holds about one path.
#[derive(Clone, Debug)]
struct PathEntry {
  /// Byte offset in `Index::path_bytes`.
  start: u32,
  /// Byte length in `Index::path_bytes`.
  len: u32,
  /// Its history list, by revision.
  history: CompactEntries<HistoryEntry>,
  /// Its shape list, by revision.
  shapes: CompactEntries<ShapeEntry>,
}

impl PathEntry {
  /// Borrows this path's string from `path_bytes`.
  fn as_str<'a>(&self, path_bytes: &'a str) -> Option<&'a str> {
    let start = usize::try_from(self.start).ok()?;
    let end = start.checked_add(usize::try_from(self.len).ok()?)?;
    path_bytes.get(start..end)
  }
}

/// What the index holds about one revision.
#[derive(Clone, Debug)]
struct RevisionEntry {
  /// Its transaction's name; revision 0 had none.
  transaction: Option<Box<str>>,
  /// Its changed-path rows, sorted by path.
  changes: Vec<ChangedPath>,
}

/// The entry at or before `at` that is last in `entries`, sorted by `revision_of`.
fn last_at_or_before<T>(
  entries: &[T],
  at: Revision,
  revision_of: impl Fn(&T) -> Revision,
) -> Option<&T> {
  let past = entries.partition_point(|entry| revision_of(entry) <= at);
  entries.get(past.checked_sub(1)?)
}

/// Whether `path` is in Subversion's canonical form for a repository path: `/` alone, or `/` followed by names joined
/// by `/` (`svn_fspath__is_canonical`; `svn_fs__path_valid`).
pub(crate) fn is_canonical(path: &str) -> bool {
  if path == ROOT {
    return true;
  }
  path
    .strip_prefix(SEPARATOR)
    .is_some_and(|names| names.split(SEPARATOR).all(is_valid_name))
}

/// Whether one name of a path is one FSFS stores: not empty, `.` or `..`, and holding no forbidden character.
fn is_valid_name(name: &str) -> bool {
  !name.is_empty()
    && name != CURRENT_DIRECTORY
    && name != PARENT_DIRECTORY
    && !name.contains(FORBIDDEN_IN_NAMES)
}

/// `path`, refused unless canonical.
fn checked_path(path: &str) -> Result<&str, IndexRefusal> {
  if is_canonical(path) {
    Ok(path)
  } else {
    Err(IndexRefusal::PathSyntax {
      path: path.to_owned(),
    })
  }
}

/// The directories above `path` other than the root, outermost first, each with where it ends in `path`: `/a/b/c`
/// gives `/a` ending at 2 and `/a/b` ending at 4.
fn inner_ancestors(path: &str) -> impl DoubleEndedIterator<Item = (&str, usize)> {
  path.match_indices(SEPARATOR).filter_map(move |(end, _)| {
    path
      .get(..end)
      .filter(|ancestor| !ancestor.is_empty())
      .map(|ancestor| (ancestor, end))
  })
}

/// The path at the same place beneath `source` as `path` stands beneath its directory ending at `end`.
fn beneath(source: &str, path: &str, end: usize) -> Result<String, IndexRefusal> {
  let rest = path.get(end..).ok_or(IndexRefusal::Corrupt)?;
  if source == ROOT {
    Ok(rest.to_owned())
  } else {
    Ok([source, rest].concat())
  }
}

/// The predecessor count of a node-revision's successor.
fn next_count(count: u64) -> Result<u64, IndexRefusal> {
  count.checked_add(1).ok_or(IndexRefusal::Corrupt)
}

/// `count` with the node's own `svn:mergeinfo`, which it `had`, now as it `has` it.
fn recounted(count: u64, had: bool, has: bool) -> Result<u64, IndexRefusal> {
  count
    .checked_sub(u64::from(had))
    .and_then(|rest| rest.checked_add(u64::from(has)))
    .ok_or(IndexRefusal::Corrupt)
}

/// Refuses `name` unless it is a transaction name `svn_fs.h` allows.
fn check_transaction_name(name: &str) -> Result<(), IndexRefusal> {
  let allowed =
    |byte: u8| byte.is_ascii_alphanumeric() || TRANSACTION_NAME_PUNCTUATION.contains(&byte);
  if !name.is_empty() && name.bytes().all(allowed) {
    Ok(())
  } else {
    Err(IndexRefusal::TransactionName {
      name: name.to_owned(),
    })
  }
}

/// A row's own contradiction, if it has one.
fn contradiction(change: &ChangedPath) -> Option<RowShape> {
  let changes_content = change.text.is_some() || change.properties.is_some();
  match change.action {
    Action::Delete if change.copy_from.is_some() || changes_content => {
      Some(RowShape::DeleteCarriesChange)
    }
    Action::Modify if change.copy_from.is_some() => Some(RowShape::ModifyCopies),
    Action::Modify if !changes_content => Some(RowShape::ModifyChangesNothing),
    _ if change.mergeinfo_modified && change.properties.is_none() => {
      Some(RowShape::MergeinfoWithoutProperties)
    }
    _ => None,
  }
}

/// Refuses a row out of shape on its own, before the revision is built.
fn check_row(change: &ChangedPath) -> Result<(), IndexRefusal> {
  checked_path(&change.path)?;
  if let Some(source) = &change.copy_from {
    checked_path(&source.path)?;
  }
  if change.kind == NodeKind::Directory && change.text.is_some() {
    return Err(IndexRefusal::DirectoryText {
      path: change.path.clone(),
    });
  }
  match contradiction(change) {
    Some(shape) => Err(IndexRefusal::Malformed {
      path: change.path.clone(),
      shape,
    }),
    None => Ok(()),
  }
}

/// The rows, each checked, sorted by path; refused if two name one path.
fn sorted_rows(mut changes: Vec<ChangedPath>) -> Result<Vec<ChangedPath>, IndexRefusal> {
  for change in &changes {
    check_row(change)?;
  }
  changes.sort_by(|first, second| first.path.cmp(&second.path));
  for pair in changes.windows(2) {
    if let [first, second] = pair
      && first.path == second.path
    {
      return Err(IndexRefusal::Duplicate {
        path: first.path.clone(),
      });
    }
  }
  Ok(changes)
}

/// Refuses a row whose `mergeinfo_modified` flag is clear while its node gains or loses `svn:mergeinfo`.
fn check_mergeinfo_flag(change: &ChangedPath, had: bool, has: bool) -> Result<(), IndexRefusal> {
  if had != has && !change.mergeinfo_modified {
    Err(IndexRefusal::Malformed {
      path: change.path.clone(),
      shape: RowShape::MergeinfoUnflagged,
    })
  } else {
    Ok(())
  }
}

/// A node-revision as the index answers it: its row, read through accessors.
#[derive(Clone, Copy, Debug)]
pub struct Node<'index> {
  /// Which node-revision.
  id: NodeRevisionId,
  /// Its row.
  row: &'index Row,
  /// The path it was created at.
  created_path: &'index str,
  /// Its copy source's path and revision.
  copy_from: Option<(&'index str, Revision)>,
  /// Its text, resolved from the index's text table.
  text: Option<Text>,
  /// Its property list, resolved from the index's property table.
  properties: PropertyList,
}

impl<'index> Node<'index> {
  /// Which node-revision this is: equal for one node-revision reached by any path.
  pub fn id(&self) -> NodeRevisionId {
    self.id
  }

  /// Its kind.
  pub fn kind(&self) -> NodeKind {
    self.row.kind
  }

  /// Its node identity.
  pub fn node_id(&self) -> NodeId {
    self.row.node_id
  }

  /// Its copy identity.
  pub fn copy_id(&self) -> CopyId {
    self.row.copy_id
  }

  /// The path it was created at, which differs from the path asked when it is reached beneath a copy.
  pub fn created_path(&self) -> &'index str {
    self.created_path
  }

  /// The revision it was created in: what the out-of-date test, `stat` and `svn:entry:committed-rev` read.
  pub fn created_revision(&self) -> Revision {
    self.row.created_revision
  }

  /// The node-revision it succeeds, across copies (`structure`: "The predecessor of a node-rev crosses both soft and
  /// true copies").
  pub fn predecessor(&self) -> Option<NodeRevisionId> {
    (self.row.predecessor != EMPTY_SLOT).then_some(NodeRevisionId(self.row.predecessor))
  }

  /// How many predecessors it has.
  pub fn predecessor_count(&self) -> u64 {
    self.row.predecessor_count
  }

  /// Its copy source's path and revision, when a copy made it.
  pub fn copy_from(&self) -> Option<(&'index str, Revision)> {
    self.copy_from
  }

  /// The node-revision of the copy nearest above it in its history, or revision 0's root; its created path and
  /// revision are FSFS's `copyroot`.
  pub fn copy_root(&self) -> NodeRevisionId {
    self.row.copy_root
  }

  /// Its text: `None` for a directory and for a file with no text.
  pub fn text(&self) -> Option<Text> {
    self.text
  }

  /// Its property list.
  pub fn properties(&self) -> PropertyList {
    self.properties
  }

  /// Whether it holds `svn:mergeinfo` (FSFS's `minfo-here`).
  pub fn has_mergeinfo(&self) -> bool {
    self.properties.has_mergeinfo()
  }

  /// The nodes holding `svn:mergeinfo` at and beneath it (FSFS's `minfo-cnt`).
  pub fn mergeinfo_count(&self) -> u64 {
    self.row.mergeinfo_count
  }
}

/// What decides the node at a path in a revision (module documentation, "Reading").
enum Decided {
  /// The node, or nothing.
  Node(Option<NodeRevisionId>),
  /// The node at this path in this revision.
  Copied {
    /// The path beneath the copy's source.
    source: String,
    /// The source's revision.
    revision: Revision,
  },
}

/// The Subversion index of one repository (module documentation).
#[derive(Clone, Debug)]
pub struct Index {
  /// Contiguous UTF-8 slab holding every interned path string back-to-back.
  path_bytes: String,
  /// Every path the index has named, by number.
  paths: Vec<PathEntry>,
  /// Flat open-addressed index from path string to path number.
  numbers: PathTable,
  /// Every node-revision, by [`NodeRevisionId`].
  rows: Vec<Row>,
  /// Side table of file texts referenced by [`Row::text`].
  texts: Vec<Text>,
  /// Side table of non-empty property lists referenced by [`Row::properties`].
  prop_lists: Vec<(ContentIdentity, bool)>,
  /// Side table of `(source_path_number, source_revision)` copy origins referenced by [`Row::copy_from`].
  copy_sources: Vec<(u32, Revision)>,
  /// Every revision's rows, by revision.
  revisions: Vec<RevisionEntry>,
  /// The youngest revision.
  youngest: Revision,
  /// The deletions the history lists hold.
  deletions: usize,
  /// Flat node descriptors for every directory row's children map (A-759).
  map_nodes: Vec<children::FlatNode>,
  /// Contiguous `(path_number, node_revision_or_child_handle)` item slab for all committed map nodes.
  map_items: Vec<(u32, u32)>,
  /// The bytes those nodes cost (`children::FlatNode::bytes`), charged to the room in [`Index::ENTRY_BYTES`] units.
  map_bytes: usize,
  /// Highest revision containing any path [`Shape`] event (`Fresh`, `Copied`, `Deleted`), or `None`
  /// when no path shape has ever changed, letting [`Index::shape_above`] return `None` in O(1)
  /// whenever `own` is at or after every shape change.
  latest_shape_revision: Option<Revision>,
  /// Whether any revision has ever recorded a [`Shape::Copied`] event, allowing copy-root walks
  /// (`youngest_copy_root`) to short-circuit in O(1) on repositories without copies.
  has_copies: bool,
}

impl Default for Index {
  fn default() -> Self {
    Self::new()
  }
}

impl Index {
  /// A repository at revision 0: an empty root directory.
  pub fn new() -> Self {
    let root = Row {
      kind: NodeKind::Directory,
      node_id: ROOT_NODE,
      copy_id: ROOT_COPY,
      created_path: 0,
      created_revision: 0,
      predecessor: EMPTY_SLOT,
      predecessor_count: 0,
      copy_from: EMPTY_SLOT,
      copy_root: FIRST_ROOT,
      text: EMPTY_SLOT,
      properties: EMPTY_SLOT,
      mergeinfo_count: 0,
      children: children::EMPTY,
    };
    let created = HistoryEntry {
      revision: 0,
      event: HistoryEvent::Created(FIRST_ROOT),
    };
    let path_bytes = ROOT.to_owned();
    let paths = vec![PathEntry {
      start: 0,
      len: u32::try_from(ROOT.len()).unwrap_or(1),
      history: CompactEntries::One(created),
      shapes: CompactEntries::Empty,
    }];
    let mut numbers = PathTable::default();
    numbers.insert(0, &path_bytes, &paths);
    Self {
      path_bytes,
      paths,
      numbers,
      rows: vec![root],
      texts: Vec::new(),
      prop_lists: Vec::new(),
      copy_sources: Vec::new(),
      revisions: vec![RevisionEntry {
        transaction: None,
        changes: Vec::new(),
      }],
      youngest: 0,
      deletions: 0,
      map_nodes: Vec::new(),
      map_items: Vec::new(),
      map_bytes: 0,
      latest_shape_revision: None,
      has_copies: false,
    }
  }

  /// The youngest revision.
  pub fn youngest(&self) -> Revision {
    self.youngest
  }

  /// Whether any revision in this index recorded a directory or file copy (`Shape::Copied`).
  pub fn has_copies(&self) -> bool {
    self.has_copies
  }

  /// Derived: the fewest bytes an entry of the index takes in memory, the smaller of a node row's and a deletion's
  /// history entry's as the compiler lays them out: what an owner deriving the room's entries from bytes divides by
  /// (A-655 part 2b), so that the entries alone can never pass the bytes the room was derived from.
  pub const ENTRY_BYTES: usize = if size_of::<Row>() < size_of::<HistoryEntry>() {
    size_of::<Row>()
  } else {
    size_of::<HistoryEntry>()
  };

  /// The entries the index holds, node rows and deletions, and the directory maps' bytes in [`Index::ENTRY_BYTES`]
  /// units (A-759): what the room given to [`Index::append`] bounds.
  pub fn entries(&self) -> usize {
    self
      .rows
      .len()
      .saturating_add(self.deletions)
      .saturating_add(map_units(self.map_bytes))
  }

  /// Applies the next revision's record and answers its number: [`Index::plan`], then [`Index::commit_planned`].
  /// Refused, typed, when the record is not one an FSFS commit writes against the youngest revision or when the index
  /// would hold more than `room` entries; a refused record changes nothing.
  pub fn append(&mut self, record: RevisionRecord, room: usize) -> Result<Revision, IndexRefusal> {
    let planned = self.plan(record, room)?;
    self.commit_planned(planned)
  }

  /// Checks the next revision's record against the youngest revision, every check [`Index::append`] makes, and
  /// changes nothing: the revision it makes, ready for [`Index::commit_planned`]. An owner checks a revision so
  /// before its log records it and commits it after, so a record the index refuses is never recorded (A-655).
  pub fn plan(&self, record: RevisionRecord, room: usize) -> Result<Planned, IndexRefusal> {
    let mut planning = self.plan_begin(record, room)?;
    loop {
      match self.plan_step(planning, &mut || false)? {
        PlanStep::More(more) => planning = *more,
        PlanStep::Planned(planned) => return Ok(*planned),
      }
    }
  }

  /// [`Index::plan`] begun (A-920 piece 2): the record's transaction name checked and its revision's new root made;
  /// its rows checked, put in path order and applied, and the revision built and checked, by [`Index::plan_step`] a
  /// unit at a time (A-920 2d).
  ///
  /// # Errors
  /// [`Index::plan`]'s, for the name and the youngest root.
  pub fn plan_begin(&self, record: RevisionRecord, room: usize) -> Result<Planning, IndexRefusal> {
    let revision = self.youngest.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    check_transaction_name(&record.transaction)?;
    let built = Builder::new(self, revision)?.detach();
    Ok(Planning {
      revision,
      transaction: record.transaction,
      changes: record.changes,
      phase: PlanPhase::Checking(0),
      order: RowOrder::default(),
      room,
      built,
      events: Vec::new(),
      path_bytes: String::new(),
      path_spans: Vec::new(),
      map_nodes: Vec::new(),
      map_items: Vec::new(),
      map_bytes: 0,
      units: 0,
    })
  }

  /// One step of `planning` ([`Index::plan_begin`]): its units taken, one at least, until `spent` says the step's slice
  /// is spent (A-920 2d; whole, the rows' sort and the revision's finish had each been one step's unit, 3.4 and 4.4 ms
  /// at 9,000 files in debug, 1,013-1,122 µs in release). Its rows checked a row a unit, as [`Index::plan`] checks them;
  /// their sorted runs found a row a unit and merged by a heap of the runs a row a unit, a path met twice refused
  /// [`IndexRefusal::Duplicate`] where its two rows meet ([`RowOrder`]); the rows applied in that order a row a unit;
  /// the revision's paths numbered a path a unit, each event checked against the paths numbered so far; its maps'
  /// bytes summed a map a unit; then the rows put in path order in place, a swap a unit, and the plan checked against
  /// the room. The index stands where the plan began between its steps: a revision appended since is refused out of
  /// date, as [`Index::commit_planned`] refuses one.
  ///
  /// # Errors
  /// [`Index::plan`]'s, and [`IndexRefusal::OutOfDate`] where a revision was appended since the plan began.
  pub fn plan_step(
    &self,
    mut planning: Planning,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<PlanStep, IndexRefusal> {
    let next = self.youngest.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    if planning.revision != next {
      return Err(IndexRefusal::OutOfDate {
        planned: planning.revision,
        next,
      });
    }
    loop {
      if planning.phase == PlanPhase::Done {
        return self
          .planned_at_end(planning)
          .map(|planned| PlanStep::Planned(Box::new(planned)));
      }
      self.plan_unit(&mut planning)?;
      planning.units = planning.units.saturating_add(1);
      if planning.phase != PlanPhase::Done && spent() {
        return Ok(PlanStep::More(Box::new(planning)));
      }
    }
  }

  /// One unit of `planning`'s phase ([`Index::plan_step`]).
  fn plan_unit(&self, planning: &mut Planning) -> Result<(), IndexRefusal> {
    let len = planning.changes.len();
    planning.phase = match planning.phase {
      PlanPhase::Checking(at) => match planning.changes.get(at) {
        Some(change) => {
          check_row(change)?;
          PlanPhase::Checking(at.saturating_add(1))
        }
        None if len == 0 => PlanPhase::Applying(0),
        None => PlanPhase::Runs(0),
      },
      PlanPhase::Runs(at) => {
        if planning.order.find_run(&planning.changes, at) {
          PlanPhase::Merging
        } else {
          PlanPhase::Runs(at.saturating_add(1))
        }
      }
      PlanPhase::Merging => {
        if planning.order.merge_one(&planning.changes)? {
          PlanPhase::Merging
        } else {
          PlanPhase::Applying(0)
        }
      }
      PlanPhase::Applying(at) => self.apply_unit(planning, at)?,
      PlanPhase::Interning => self.intern_unit(planning)?,
      PlanPhase::PackingPaths(at) => Self::pack_path_unit(planning, at)?,
      PlanPhase::FlatteningMaps(at) => Self::flatten_map_unit(planning, at)?,
      PlanPhase::Sorting(at) => {
        if planning.order.sort_one(&mut planning.changes, at) {
          PlanPhase::Sorting(at.saturating_add(1))
        } else {
          PlanPhase::Done
        }
      }
      PlanPhase::Done => PlanPhase::Done,
    };
    Ok(())
  }

  /// Packs one newly interned path into `path_bytes` and `path_spans`; advances to map flattening once all are packed.
  fn pack_path_unit(planning: &mut Planning, at: usize) -> Result<PlanPhase, IndexRefusal> {
    let Some(path) = planning.built.new_paths.get(at) else {
      return Ok(PlanPhase::FlatteningMaps(0));
    };
    let start = u32::try_from(planning.path_bytes.len()).map_err(|_| IndexRefusal::Corrupt)?;
    let len = u32::try_from(path.len()).map_err(|_| IndexRefusal::Corrupt)?;
    planning.path_bytes.push_str(path);
    planning.path_spans.push((start, len));
    Ok(PlanPhase::PackingPaths(at.saturating_add(1)))
  }

  /// Flattens one staged children-map node into `map_nodes` and `map_items`, summing its byte cost.
  fn flatten_map_unit(planning: &mut Planning, at: usize) -> Result<PlanPhase, IndexRefusal> {
    let Some(slot) = planning.built.maps.get_mut(at) else {
      return Ok(PlanPhase::Sorting(0));
    };
    let node = core::mem::replace(slot, children::MapNode::Leaf(Vec::new()));
    let flat = node
      .into_flat(&mut planning.map_items)
      .ok_or(IndexRefusal::Corrupt)?;
    planning.map_bytes = planning
      .map_bytes
      .checked_add(flat.bytes())
      .ok_or(IndexRefusal::Corrupt)?;
    planning.map_nodes.push(flat);
    Ok(PlanPhase::FlatteningMaps(at.saturating_add(1)))
  }

  /// The row ranked `at` in path order applied to the revision being built; once every one is, the paths' numbering
  /// next.
  fn apply_unit(&self, planning: &mut Planning, at: usize) -> Result<PlanPhase, IndexRefusal> {
    let row = planning
      .order
      .order
      .get(at)
      .and_then(|row| usize::try_from(*row).ok())
      .and_then(|row| planning.changes.get(row));
    let Some(change) = row else {
      return Ok(PlanPhase::Interning);
    };
    let built = core::mem::take(&mut planning.built);
    let mut builder = Builder::attach(self, built);
    let applied = builder.apply(change);
    planning.built = builder.detach();
    applied?;
    Ok(PlanPhase::Applying(at.saturating_add(1)))
  }

  /// The next path the revision did something at numbered ([`Builder::intern`]) and its event kept, checked against the
  /// paths numbered so far, as [`Index::check_plan`] checks a plan's bounds; once every one is, new paths are packed next.
  fn intern_unit(&self, planning: &mut Planning) -> Result<PlanPhase, IndexRefusal> {
    let Some((path, done)) = planning.built.staged.pop_first() else {
      return Ok(PlanPhase::PackingPaths(0));
    };
    let built = core::mem::take(&mut planning.built);
    let mut builder = Builder::attach(self, built);
    let numbered = builder.intern(&path);
    let named = self.paths.len().checked_add(builder.new_paths.len());
    planning.built = builder.detach();
    let number = numbered?;
    if named.is_none_or(|named| number >= named) {
      return Err(IndexRefusal::Corrupt);
    }
    planning.events.push((number, done));
    Ok(PlanPhase::Interning)
  }

  /// `planning` at its end: its plan made of what it built and checked against the room ([`Index::planned`]).
  fn planned_at_end(&self, planning: Planning) -> Result<Planned, IndexRefusal> {
    let Planning {
      revision,
      transaction,
      changes,
      room,
      built,
      events,
      path_bytes,
      path_spans,
      map_nodes,
      map_items,
      map_bytes,
      units,
      ..
    } = planning;
    let plan = Plan {
      rows: built.rows,
      texts: built.texts,
      prop_lists: built.prop_lists,
      copy_sources: built.copy_sources,
      path_bytes,
      path_spans,
      events,
      deletions: built.deletions,
      map_nodes,
      map_items,
      map_bytes,
    };
    self.planned(plan, room).map(|plan| Planned {
      revision,
      plan,
      transaction,
      changes,
      units,
    })
  }

  /// A revision's plan built ([`Index::plan_step`]) checked against the room and 32-bit slab bounds: the plan.
  fn planned(&self, plan: Plan, room: usize) -> Result<Plan, IndexRefusal> {
    self.check_plan(&plan)?;
    let needed = self
      .rows
      .len()
      .checked_add(self.deletions)
      .and_then(|entries| entries.checked_add(plan.rows.len()))
      .and_then(|entries| entries.checked_add(plan.deletions))
      .and_then(|entries| {
        entries.checked_add(map_units(self.map_bytes.checked_add(plan.map_bytes)?))
      })
      .ok_or(IndexRefusal::Corrupt)?;
    if needed > room {
      return Err(IndexRefusal::Room { needed, room });
    }
    Ok(plan)
  }

  /// Refuses a plan overflowing 32-bit slab indices or byte buffers, so [`Index::commit_step`] cannot truncate.
  fn check_plan(&self, plan: &Plan) -> Result<(), IndexRefusal> {
    let _ = check_u32_slot_len(self.paths.len(), plan.path_spans.len())?;
    let _ = check_u32_slot_len(self.rows.len(), plan.rows.len())?;
    let _ = check_u32_slot_len(self.texts.len(), plan.texts.len())?;
    let _ = check_u32_slot_len(self.prop_lists.len(), plan.prop_lists.len())?;
    let _ = check_u32_slot_len(self.copy_sources.len(), plan.copy_sources.len())?;
    let _ = check_u32_slot_len(self.map_nodes.len(), plan.map_nodes.len())?;
    let total_path_bytes = self
      .path_bytes
      .len()
      .checked_add(plan.path_bytes.len())
      .ok_or(IndexRefusal::Corrupt)?;
    if u32::try_from(total_path_bytes).is_err() {
      return Err(IndexRefusal::Corrupt);
    }
    let total_map_items = self
      .map_items
      .len()
      .checked_add(plan.map_items.len())
      .ok_or(IndexRefusal::Corrupt)?;
    if u32::try_from(total_map_items).is_err() {
      return Err(IndexRefusal::Corrupt);
    }
    Ok(())
  }

  /// Commits a revision [`Index::plan`] checked, and answers its number. Refused with nothing changed when a revision
  /// was appended since the plan was made ([`IndexRefusal::OutOfDate`]): the plan numbers its rows and paths after the
  /// index as it was then.
  pub fn commit_planned(&mut self, planned: Planned) -> Result<Revision, IndexRefusal> {
    let mut committing = self.commit_begin(planned)?;
    loop {
      if let Some(revision) = self.commit_step(&mut committing, &mut || false)? {
        return Ok(revision);
      }
    }
  }

  /// [`Index::commit_planned`] begun (A-920 piece 5b): refused with nothing changed where a revision was appended since
  /// the plan was made; its paths and their events then added by [`Index::commit_step`] a slice at a time.
  ///
  /// # Errors
  /// [`IndexRefusal::OutOfDate`] where a revision was appended since the plan was made.
  pub fn commit_begin(&self, planned: Planned) -> Result<Committing, IndexRefusal> {
    self.next_is(planned.revision)?;
    let Planned {
      revision,
      plan,
      transaction,
      changes,
      ..
    } = planned;
    Ok(Committing {
      revision,
      path_bytes: Some(plan.path_bytes),
      path_base: 0,
      path_spans: plan.path_spans.into_iter(),
      slabs: Some(CommitSlabs {
        rows: plan.rows,
        texts: plan.texts,
        prop_lists: plan.prop_lists,
        copy_sources: plan.copy_sources,
        map_nodes: plan.map_nodes,
        map_items: plan.map_items,
      }),
      events: plan.events.into_iter(),
      has_shape: false,
      has_copies: false,
      deletions: plan.deletions,
      map_bytes: plan.map_bytes,
      entry: Some(RevisionEntry {
        transaction: Some(transaction.into_boxed_str()),
        changes,
      }),
    })
  }

  /// One step of `committing` ([`Index::commit_begin`]), a unit at least, until `spent`: its new paths named, a path a
  /// unit; its node-revisions and maps added; its events recorded at its paths, an event a unit; then, in its last
  /// step, the revision itself, which no read reached before. Until then the index reads as it did before the commit
  /// began: what a step adds is reached only through the revision, and every read is at or below the youngest. The
  /// revision once committed; none while more remains.
  ///
  /// # Errors
  /// [`IndexRefusal::OutOfDate`] where a revision was appended since the commit began.
  pub fn commit_step(
    &mut self,
    committing: &mut Committing,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Revision>, IndexRefusal> {
    self.next_is(committing.revision)?;
    loop {
      if !self.commit_unit(committing) {
        return Ok(Some(self.commit_end(committing)));
      }
      if spent() {
        return Ok(None);
      }
    }
  }

  /// The next unit of `committing`: path bytes appended, a path named, its slabs added, or an event recorded. Whether
  /// one was left to take.
  fn commit_unit(&mut self, committing: &mut Committing) -> bool {
    if let Some(path_bytes) = committing.path_bytes.take() {
      committing.path_base = u32::try_from(self.path_bytes.len()).unwrap_or(0);
      self.path_bytes.push_str(&path_bytes);
      return true;
    }
    if let Some((rel_start, len)) = committing.path_spans.next() {
      let number = u32::try_from(self.paths.len()).unwrap_or(0);
      self.paths.push(PathEntry {
        start: committing.path_base.saturating_add(rel_start),
        len,
        history: CompactEntries::Empty,
        shapes: CompactEntries::Empty,
      });
      self.numbers.insert(number, &self.path_bytes, &self.paths);
      return true;
    }
    if let Some(slabs) = committing.slabs.take() {
      self.append_slabs(slabs);
      return true;
    }
    let Some((number, staged)) = committing.events.next() else {
      return false;
    };
    if let Some(shape) = staged.shape {
      committing.has_shape = true;
      if matches!(shape, Shape::Copied { .. }) {
        committing.has_copies = true;
      }
    }
    if let Some(entry) = self.paths.get_mut(number) {
      entry.record(committing.revision, staged);
    }
    true
  }

  /// Appends a planned revision's slab payloads to the index's contiguous tables.
  fn append_slabs(&mut self, slabs: CommitSlabs) {
    self.rows.extend(slabs.rows);
    self.texts.extend(slabs.texts);
    self.prop_lists.extend(slabs.prop_lists);
    self.copy_sources.extend(slabs.copy_sources);
    let item_base = u32::try_from(self.map_items.len()).unwrap_or(0);
    self.map_items.extend_from_slice(&slabs.map_items);
    self
      .map_nodes
      .extend(slabs.map_nodes.into_iter().map(|node| children::FlatNode {
        start: item_base.saturating_add(node.start),
        len: node.len,
        inner: node.inner,
      }));
  }

  /// `committing`'s last step: the revision, its shape flags, its deletions and its maps' bytes counted. The revision.
  fn commit_end(&mut self, committing: &mut Committing) -> Revision {
    if let Some(entry) = committing.entry.take() {
      self.revisions.push(entry);
    }
    if committing.has_shape {
      self.latest_shape_revision = Some(committing.revision);
    }
    if committing.has_copies {
      self.has_copies = true;
    }
    self.map_bytes = self.map_bytes.saturating_add(committing.map_bytes);
    self.deletions = self.deletions.saturating_add(committing.deletions);
    self.youngest = committing.revision;
    committing.revision
  }

  /// Refused out of date unless `revision` is the next.
  fn next_is(&self, revision: Revision) -> Result<(), IndexRefusal> {
    let next = self.youngest.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    if revision == next {
      Ok(())
    } else {
      Err(IndexRefusal::OutOfDate {
        planned: revision,
        next,
      })
    }
  }

  /// The transaction `work` makes on revision `base` (§4.17.4 item 3), as FSFS builds it from the drive, never
  /// committed: each node it made, cloned, copied or left, with the identities FSFS gives them, for the commit verdict to
  /// compare with the base's and the head's (`crate::commit`). Its rows are checked as a record's are against the
  /// youngest revision ([`Index::append`]), here against `base`, and its new identities are the next revision's numbers,
  /// so none equals one the index holds. Refused, typed, as a record is.
  pub fn trial(&self, base: Revision, work: &RevisionRecord) -> Result<Trial<'_>, IndexRefusal> {
    self.check_revision(base)?;
    check_transaction_name(&work.transaction)?;
    let revision = self.youngest.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    let changes = sorted_rows(work.changes.clone())?;
    let mut builder = Builder::new_on(self, revision, base)?;
    for change in &changes {
      builder.apply(change)?;
    }
    Ok(Trial { builder })
  }

  /// The node at `path` in `revision`, or `None` when the path is absent there.
  pub fn node(&self, path: &str, revision: Revision) -> Result<Option<Node<'_>>, IndexRefusal> {
    let path = checked_path(path)?;
    self.node_canonical(path, revision)
  }

  /// Like [`Index::node`] for an internal caller whose `path` is already validated canonical.
  pub(crate) fn node_canonical(
    &self,
    path: &str,
    revision: Revision,
  ) -> Result<Option<Node<'_>>, IndexRefusal> {
    self.check_revision(revision)?;
    match self.resolve(path, revision)? {
      Some(id) => self.node_revision(id).map(Some),
      None => Ok(None),
    }
  }

  /// The names of the directory at `path` in `revision` in byte order (`svn_fs_dir_entries`' keys), none when no
  /// directory stands there. A-759: the directory resolved once and its children map walked, O(live children).
  ///
  /// # Errors
  /// [`IndexRefusal`] for a path out of canonical form, a revision past the youngest, and an index whose map does
  /// not hold together.
  pub fn children(
    &self,
    path: &str,
    revision: Revision,
  ) -> Result<Option<Vec<String>>, IndexRefusal> {
    Ok(
      self
        .listing(path, revision)?
        .map(|listed| listed.into_iter().map(|(name, _)| name).collect()),
    )
  }

  /// The children of the directory at `path` in `revision` in byte order, each with its node-revision (A-759): what
  /// a drive makes each child's entry from with no second resolve. None when no directory stands there.
  ///
  /// # Errors
  /// [`Index::children`]'s.
  pub fn listing(
    &self,
    path: &str,
    revision: Revision,
  ) -> Result<Option<Vec<(String, NodeRevisionId)>>, IndexRefusal> {
    Ok(
      self
        .listing_after(path, revision, None, usize::MAX)?
        .map(|(listed, _)| listed),
    )
  }

  /// Up to `most` children of the directory at `path` in `revision` whose names come after `after` (all, without one),
  /// in byte order with their node-revisions, and whether more follow: a cursor a caller reads a very large directory
  /// through a few entries a step (A-759). None when no directory stands there.
  ///
  /// # Errors
  /// [`Index::children`]'s.
  pub fn listing_after(
    &self,
    path: &str,
    revision: Revision,
    after: Option<&str>,
    most: usize,
  ) -> Result<Option<Listing>, IndexRefusal> {
    let path = checked_path(path)?;
    self.check_revision(revision)?;
    let Some(id) = self.resolve(path, revision)? else {
      return Ok(None);
    };
    let row = id
      .index()
      .and_then(|at| self.rows.get(at))
      .ok_or(IndexRefusal::Corrupt)?;
    if row.kind != NodeKind::Directory {
      return Ok(None);
    }
    let (held, more) =
      children::entries_after(self, row.children, after, most).ok_or(IndexRefusal::Corrupt)?;
    let mut listed = Vec::with_capacity(held.len());
    for (key, child) in held {
      let key = u32::try_from(key).map_err(|_| IndexRefusal::Corrupt)?;
      let name = children::MapRead::key_name(self, key).ok_or(IndexRefusal::Corrupt)?;
      listed.push((name.to_owned(), child));
    }
    Ok(Some((listed, more)))
  }

  /// Up to `most` children of directory node-revision `id` whose names come after `after`, in
  /// byte order without re-resolving any path (`A-759`, DFS batch prefetch). Returns `Ok(None)`
  /// when `id` is not a directory.
  ///
  /// # Errors
  /// [`IndexRefusal::UnknownNodeRevision`] or [`IndexRefusal::Corrupt`] on an invalid map.
  pub fn dir_entries_after(
    &self,
    id: NodeRevisionId,
    after: Option<&str>,
    most: usize,
  ) -> Result<Option<Listing>, IndexRefusal> {
    let row = id
      .index()
      .and_then(|at| self.rows.get(at))
      .ok_or(IndexRefusal::UnknownNodeRevision)?;
    if row.kind != NodeKind::Directory {
      return Ok(None);
    }
    let (held, more) =
      children::entries_after(self, row.children, after, most).ok_or(IndexRefusal::Corrupt)?;
    let mut listed = Vec::with_capacity(held.len());
    for (key, child) in held {
      let key = u32::try_from(key).map_err(|_| IndexRefusal::Corrupt)?;
      let name = children::MapRead::key_name(self, key).ok_or(IndexRefusal::Corrupt)?;
      listed.push((name.to_owned(), child));
    }
    Ok(Some((listed, more)))
  }

  /// Structurally diffs two directory node-revisions `(source, target)` strictly after `after` in
  /// byte order, skipping unchanged persistent child subtrees in O(1) by handle equality. Stops
  /// once `most` differences are collected or `step_budget` diff units are spent. Returns
  /// `Ok(None)` if either node-revision is not a directory.
  ///
  /// # Errors
  /// [`IndexRefusal::UnknownNodeRevision`] or [`IndexRefusal::Corrupt`] on an invalid map.
  pub fn dir_diff_after(
    &self,
    (source, target): (NodeRevisionId, NodeRevisionId),
    after: Option<&str>,
    (most, step_budget): (usize, usize),
  ) -> Result<Option<DirDiffStep>, IndexRefusal> {
    let s_row = source
      .index()
      .and_then(|at| self.rows.get(at))
      .ok_or(IndexRefusal::UnknownNodeRevision)?;
    let t_row = target
      .index()
      .and_then(|at| self.rows.get(at))
      .ok_or(IndexRefusal::UnknownNodeRevision)?;
    if s_row.kind != NodeKind::Directory || t_row.kind != NodeKind::Directory {
      return Ok(None);
    }
    let step = children::diff_after(
      self,
      (s_row.children, t_row.children),
      after,
      (most, step_budget),
    )
    .ok_or(IndexRefusal::Corrupt)?;
    let mut diffs = Vec::with_capacity(step.diffs.len());
    for raw in step.diffs {
      diffs.push(self.materialize_dir_diff(raw)?);
    }
    let resume_after = if step.more {
      let key = step.resume_key.ok_or(IndexRefusal::Corrupt)?;
      Some(
        children::MapRead::key_name(self, key)
          .ok_or(IndexRefusal::Corrupt)?
          .to_owned(),
      )
    } else {
      None
    };
    Ok(Some(DirDiffStep {
      diffs,
      resume_after,
      more: step.more,
      skipped_subtrees: step.skipped_subtrees,
    }))
  }

  /// Resolves a [`children::RawDiff`]'s interned path key into a child name [`DirDiff`].
  fn materialize_dir_diff(&self, raw: children::RawDiff) -> Result<DirDiff, IndexRefusal> {
    let name_of = |key| {
      children::MapRead::key_name(self, key)
        .ok_or(IndexRefusal::Corrupt)
        .map(str::to_owned)
    };
    Ok(match raw {
      children::RawDiff::Removed { key, source } => DirDiff::Removed {
        name: name_of(key)?,
        source,
      },
      children::RawDiff::Added { key, target } => DirDiff::Added {
        name: name_of(key)?,
        target,
      },
      children::RawDiff::Changed {
        key,
        source,
        target,
      } => DirDiff::Changed {
        name: name_of(key)?,
        source,
        target,
      },
    })
  }

  /// Looks up child `name` directly in directory node-revision `id` without path resolution.
  ///
  /// # Errors
  /// [`IndexRefusal::UnknownNodeRevision`] or [`IndexRefusal::Corrupt`] on an invalid map.
  pub fn dir_child(
    &self,
    id: NodeRevisionId,
    name: &str,
  ) -> Result<Option<NodeRevisionId>, IndexRefusal> {
    let row = id
      .index()
      .and_then(|at| self.rows.get(at))
      .ok_or(IndexRefusal::UnknownNodeRevision)?;
    if row.kind != NodeKind::Directory {
      return Ok(None);
    }
    children::get(self, row.children, name).ok_or(IndexRefusal::Corrupt)
  }

  /// The node-revision `id`, as [`Node::predecessor`] and [`Node::copy_root`] name one.
  pub fn node_revision(&self, id: NodeRevisionId) -> Result<Node<'_>, IndexRefusal> {
    let row = id
      .index()
      .and_then(|at| self.rows.get(at))
      .ok_or(IndexRefusal::UnknownNodeRevision)?;
    let created_path = self.path_name_u32(row.created_path)?;
    let copy_from = match self.copy_source_at(row.copy_from)? {
      Some((from, revision)) => Some((self.path_name_u32(from)?, revision)),
      None => None,
    };
    let text = self.text_at(row.text)?;
    let properties = self.props_at(row.properties)?;
    Ok(Node {
      id,
      row,
      created_path,
      copy_from,
      text,
      properties,
    })
  }

  /// Resolves a text slot from `self.texts`.
  fn text_at(&self, slot: u32) -> Result<Option<Text>, IndexRefusal> {
    if slot == EMPTY_SLOT {
      return Ok(None);
    }
    usize::try_from(slot)
      .ok()
      .and_then(|at| self.texts.get(at).copied())
      .map(Some)
      .ok_or(IndexRefusal::Corrupt)
  }

  /// Resolves a property list slot from `self.prop_lists`.
  fn props_at(&self, slot: u32) -> Result<PropertyList, IndexRefusal> {
    if slot == EMPTY_SLOT {
      return Ok(PropertyList::Empty);
    }
    usize::try_from(slot)
      .ok()
      .and_then(|at| self.prop_lists.get(at).copied())
      .map(|(identity, has_mergeinfo)| PropertyList::Held {
        identity,
        has_mergeinfo,
      })
      .ok_or(IndexRefusal::Corrupt)
  }

  /// Resolves a copy-source slot from `self.copy_sources`.
  fn copy_source_at(&self, slot: u32) -> Result<Option<(u32, Revision)>, IndexRefusal> {
    if slot == EMPTY_SLOT {
      return Ok(None);
    }
    usize::try_from(slot)
      .ok()
      .and_then(|at| self.copy_sources.get(at).copied())
      .map(Some)
      .ok_or(IndexRefusal::Corrupt)
  }

  /// The node-revisions `revision` created, in the order the index made them: what FSFS's revision file for it holds
  /// (A-738). Each revision's rows are appended together and no row is created in a revision before its own, so they
  /// are one run of the rows.
  pub fn created_in(&self, revision: Revision) -> Result<Vec<Node<'_>>, IndexRefusal> {
    self.check_revision(revision)?;
    let start = self
      .rows
      .partition_point(|row| row.created_revision < revision);
    let end = self
      .rows
      .partition_point(|row| row.created_revision <= revision);
    (start..end)
      .map(|number| {
        let id = u32::try_from(number).map_err(|_| IndexRefusal::Corrupt)?;
        self.node_revision(NodeRevisionId(id))
      })
      .collect()
  }

  /// The revision the node at `path` in `revision` was created in, or `None` when the path is absent there.
  pub fn created_revision(
    &self,
    path: &str,
    revision: Revision,
  ) -> Result<Option<Revision>, IndexRefusal> {
    Ok(
      self
        .node(path, revision)?
        .map(|node| node.created_revision()),
    )
  }

  /// How the nodes at two places are related (`svn_fs_node_relation`); refused when either is absent.
  pub fn relation(
    &self,
    first: (&str, Revision),
    second: (&str, Revision),
  ) -> Result<NodeRelation, IndexRefusal> {
    let first = self.present(first)?;
    let second = self.present(second)?;
    Ok(if first.id() == second.id() {
      NodeRelation::Unchanged
    } else if first.node_id() == second.node_id() {
      NodeRelation::CommonAncestor
    } else {
      NodeRelation::Unrelated
    })
  }

  /// Like [`Index::relation`] for already-validated canonical paths and revisions, avoiding
  /// redundant [`is_canonical`] scans on internal checks such as `safe_created`.
  pub(crate) fn relation_canonical(
    &self,
    first: (&str, Revision),
    second: (&str, Revision),
  ) -> Result<NodeRelation, IndexRefusal> {
    let first = self
      .node_canonical(first.0, first.1)?
      .ok_or_else(|| IndexRefusal::NotFound {
        path: first.0.to_owned(),
        revision: first.1,
      })?;
    let second =
      self
        .node_canonical(second.0, second.1)?
        .ok_or_else(|| IndexRefusal::NotFound {
          path: second.0.to_owned(),
          revision: second.1,
        })?;
    Ok(if first.id() == second.id() {
      NodeRelation::Unchanged
    } else if first.node_id() == second.node_id() {
      NodeRelation::CommonAncestor
    } else {
      NodeRelation::Unrelated
    })
  }

  /// The history list of `path`: the revisions at which a node-revision was created there, deletions included,
  /// oldest first; empty for a path no revision named.
  pub fn history(&self, path: &str) -> Result<&[HistoryEntry], IndexRefusal> {
    let path = checked_path(path)?;
    Ok(
      self
        .entry(path)
        .map(|entry| entry.history.as_slice())
        .unwrap_or_default(),
    )
  }

  /// The changed-path rows of `revision`, sorted by path.
  pub fn changes(&self, revision: Revision) -> Result<&[ChangedPath], IndexRefusal> {
    Ok(&self.revision_entry(revision)?.changes)
  }

  /// The transaction name `revision` was committed from; revision 0 had none.
  pub fn transaction(&self, revision: Revision) -> Result<Option<&str>, IndexRefusal> {
    Ok(self.revision_entry(revision)?.transaction.as_deref())
  }

  /// The node at a place, refused when absent.
  fn present(&self, (path, revision): (&str, Revision)) -> Result<Node<'_>, IndexRefusal> {
    self
      .node(path, revision)?
      .ok_or_else(|| IndexRefusal::NotFound {
        path: path.to_owned(),
        revision,
      })
  }

  /// Refuses a revision past the youngest.
  fn check_revision(&self, revision: Revision) -> Result<(), IndexRefusal> {
    if revision > self.youngest {
      Err(IndexRefusal::NoSuchRevision { revision })
    } else {
      Ok(())
    }
  }

  /// What the index holds about `revision`.
  fn revision_entry(&self, revision: Revision) -> Result<&RevisionEntry, IndexRefusal> {
    self.check_revision(revision)?;
    usize::try_from(revision)
      .ok()
      .and_then(|position| self.revisions.get(position))
      .ok_or(IndexRefusal::Corrupt)
  }

  /// What the index holds about `path`, if it named it.
  fn entry(&self, path: &str) -> Option<&PathEntry> {
    self
      .numbers
      .get(path, &self.path_bytes, &self.paths)
      .and_then(|number| self.paths.get(number))
  }

  /// The path numbered `number`.
  fn path_name(&self, number: usize) -> Result<&str, IndexRefusal> {
    self
      .paths
      .get(number)
      .and_then(|entry| entry.as_str(&self.path_bytes))
      .ok_or(IndexRefusal::Corrupt)
  }

  /// The path numbered `number` (`u32` slab index).
  fn path_name_u32(&self, number: u32) -> Result<&str, IndexRefusal> {
    let at = usize::try_from(number).map_err(|_| IndexRefusal::Corrupt)?;
    self.path_name(at)
  }

  /// The node-revision at `path` in `revision`, following copies (module documentation, "Reading").
  fn resolve(
    &self,
    path: &str,
    revision: Revision,
  ) -> Result<Option<NodeRevisionId>, IndexRefusal> {
    let mut place = Cow::Borrowed(path);
    let mut at = revision;
    loop {
      match self.decide(&place, at)? {
        Decided::Node(node) => return Ok(node),
        // A copy's source revision is before the copy's (refused otherwise at its append), so each step goes back.
        Decided::Copied { source, revision } => {
          place = Cow::Owned(source);
          at = revision;
        }
      }
    }
  }

  /// What decides the node at `path` in revision `at`: its own last history entry, or the latest shape change above
  /// it after that entry.
  fn decide(&self, path: &str, at: Revision) -> Result<Decided, IndexRefusal> {
    let own = self
      .entry(path)
      .and_then(|entry| last_at_or_before(entry.history.as_slice(), at, |entry| entry.revision))
      .copied();
    match self.shape_above(path, at, own.map(|entry| entry.revision)) {
      None => Ok(Decided::Node(own.and_then(HistoryEntry::created))),
      Some((
        ShapeEntry {
          shape: Shape::Copied { from, revision },
          ..
        },
        end,
      )) => Ok(Decided::Copied {
        source: beneath(self.path_name_u32(from)?, path, end)?,
        revision,
      }),
      Some(_) => Ok(Decided::Node(None)),
    }
  }

  /// The latest shape change at or before `at` of a directory above `path`, later than `own` (the path's own last
  /// entry), with where that directory ends in `path`; between two of one revision, the deeper.
  fn shape_above(
    &self,
    path: &str,
    at: Revision,
    own: Option<Revision>,
  ) -> Option<(ShapeEntry, usize)> {
    let latest_shape = self.latest_shape_revision?;
    if own.is_some_and(|own| latest_shape <= own) {
      return None;
    }
    let mut latest: Option<(ShapeEntry, usize)> = None;
    for (ancestor, end) in inner_ancestors(path) {
      let Some(&change) = self
        .entry(ancestor)
        .and_then(|entry| last_at_or_before(entry.shapes.as_slice(), at, |shape| shape.revision))
      else {
        continue;
      };
      let after_own = own.is_none_or(|own| change.revision > own);
      let not_older = latest.is_none_or(|(kept, _)| change.revision >= kept.revision);
      if after_own && not_older {
        latest = Some((change, end));
      }
    }
    latest
  }
}

impl PathEntry {
  /// Records what one revision did at the path.
  fn record(&mut self, revision: Revision, staged: Staged) {
    let event = match (staged.node, staged.deleted) {
      (Some(node), _) => Some(HistoryEvent::Created(node)),
      (None, Some(deleted)) => Some(HistoryEvent::Deleted(deleted)),
      (None, None) => None,
    };
    if let Some(event) = event {
      self.history.push(HistoryEntry { revision, event });
    }
    if let Some(shape) = staged.shape {
      self.shapes.push(ShapeEntry { revision, shape });
    }
  }
}

/// What a revision being built did at one path so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Staged {
  /// The node-revision this revision made there, which is mutable until the revision is done.
  node: Option<NodeRevisionId>,
  /// The node-revision this revision deleted there.
  deleted: Option<NodeRevisionId>,
  /// The shape change this revision made there.
  shape: Option<Shape>,
}

/// A revision's record checked against the youngest revision by [`Index::plan`]: what [`Index::commit_planned`]
/// commits, so long as no revision was appended since.
#[derive(Debug)]
pub struct Planned {
  /// The revision it makes.
  revision: Revision,
  /// What it makes: its node-revisions, its new paths and what it did at each path.
  plan: Plan,
  /// The transaction's name.
  transaction: String,
  /// The changed-path rows, sorted by path.
  changes: Vec<ChangedPath>,
  /// The units its plan took ([`Index::plan_step`], A-920 2d's non-vacuity count): a row's check, its run's look, its
  /// merge, its apply and its sort, each path's numbering and each map's bytes.
  units: u64,
}

impl Planned {
  /// The units its plan took ([`Planned::units`]'s field).
  pub fn units(&self) -> u64 {
    self.units
  }
}

impl Committing {
  /// The changed-path rows of the revision it commits, sorted by path.
  pub fn changes(&self) -> &[ChangedPath] {
    self
      .entry
      .as_ref()
      .map_or(&[][..], |entry| entry.changes.as_slice())
  }
}

impl Planned {
  /// The revision it makes.
  pub fn revision(&self) -> Revision {
    self.revision
  }

  /// Its changed-path rows, sorted by path.
  pub fn changes(&self) -> &[ChangedPath] {
    &self.changes
  }
}

/// Checks that `current + added` stays strictly below [`EMPTY_SLOT`] (`u32::MAX`) so every 32-bit
/// slab slot remains distinguishable from the empty sentinel.
fn check_u32_slot_len(current: usize, added: usize) -> Result<usize, IndexRefusal> {
  let total = current.checked_add(added).ok_or(IndexRefusal::Corrupt)?;
  if u32::try_from(total).is_err() || total >= usize::try_from(EMPTY_SLOT).unwrap_or(usize::MAX) {
    return Err(IndexRefusal::Corrupt);
  }
  Ok(total)
}

/// A revision's record being planned a slice at a time ([`Index::plan_begin`], [`Index::plan_step`]; A-920 pieces 2 and
/// 2d): its rows checked, put in path order and applied, the revision built and checked, a unit at a time.
#[derive(Debug)]
pub struct Planning {
  /// The revision it makes.
  revision: Revision,
  /// The transaction's name.
  transaction: String,
  /// The changed-path rows, as the record listed them until put in path order at the plan's end.
  changes: Vec<ChangedPath>,
  /// Where it stands.
  phase: PlanPhase,
  /// The rows' path order.
  order: RowOrder,
  /// The entries the index may hold with it.
  room: usize,
  /// The revision built so far.
  built: Built,
  /// What it did at each path numbered so far, in path order.
  events: Vec<(usize, Staged)>,
  /// New path bytes packed so far.
  path_bytes: String,
  /// `(relative_start, len)` spans in `path_bytes` packed so far.
  path_spans: Vec<(u32, u32)>,
  /// Flattened children-map node descriptors built so far.
  map_nodes: Vec<children::FlatNode>,
  /// Contiguous `(key, val)` entries for `map_nodes`.
  map_items: Vec<(u32, u32)>,
  /// Its maps' bytes summed so far.
  map_bytes: usize,
  /// The units taken so far ([`Planned::units`]).
  units: u64,
}

/// Where a [`Planning`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanPhase {
  /// Its rows checked, from this one.
  Checking(usize),
  /// Its rows' sorted runs found, from this row.
  Runs(usize),
  /// The runs merged in path order, a row a unit.
  Merging,
  /// Its rows applied in path order, from this rank.
  Applying(usize),
  /// The paths the revision did something at numbered, a path a unit.
  Interning,
  /// Its new paths packed into `path_bytes` and `path_spans`, from this path.
  PackingPaths(usize),
  /// Its maps flattened into `map_nodes` and `map_items` and their bytes summed, from this map.
  FlatteningMaps(usize),
  /// Its rows put in path order in place, from this rank.
  Sorting(usize),
  /// Built and checked; its plan made at the next step.
  Done,
}

/// The rows' path order, found a unit at a time with no sort of the whole (A-920 2d): the rows' sorted runs found a row
/// a unit (a dump lists a revision's paths in path order, so its rows are few runs), then merged by a heap of the runs,
/// least path first, a row a unit, a path met twice refused where its two rows meet. The order then puts the rows in
/// place a swap a unit.
#[derive(Debug, Default)]
struct RowOrder {
  /// Each run's next row and its end.
  runs: Vec<(usize, usize)>,
  /// The runs' indices not yet merged out, a heap by each one's next path, least at the top.
  heap: Vec<usize>,
  /// The rows in path order, by their place in the record.
  order: Vec<u32>,
  /// Each row's rank in `order`, by its place now (filled once the merge ends; kept through the sort).
  rank_of: Vec<u32>,
  /// Where the run being found begins.
  run_start: usize,
}

impl RowOrder {
  /// The path of run `run`'s next row.
  fn key<'c>(&self, changes: &'c [ChangedPath], run: usize) -> Option<&'c str> {
    let (next, _) = *self.runs.get(run)?;
    changes.get(next).map(|change| change.path.as_str())
  }

  /// Whether the heap's entry at `a` goes before the one at `b`.
  fn before(&self, changes: &[ChangedPath], (a, b): (usize, usize)) -> bool {
    let (Some(&a), Some(&b)) = (self.heap.get(a), self.heap.get(b)) else {
      return false;
    };
    self.key(changes, a) < self.key(changes, b)
  }

  /// Run `run` added to the heap.
  fn push(&mut self, changes: &[ChangedPath], run: usize) {
    self.heap.push(run);
    let mut at = self.heap.len().saturating_sub(1);
    while at > 0 {
      let parent = at.saturating_sub(1) / 2;
      if !self.before(changes, (at, parent)) {
        break;
      }
      self.heap.swap(at, parent);
      at = parent;
    }
  }

  /// The heap's top moved down to its place.
  fn sift_down(&mut self, changes: &[ChangedPath]) {
    let mut at = 0usize;
    loop {
      let left = at.saturating_mul(2).saturating_add(1);
      let right = left.saturating_add(1);
      let mut least = at;
      if left < self.heap.len() && self.before(changes, (left, least)) {
        least = left;
      }
      if right < self.heap.len() && self.before(changes, (right, least)) {
        least = right;
      }
      if least == at {
        return;
      }
      self.heap.swap(at, least);
      at = least;
    }
  }

  /// Row `at` met in the runs' walk: a run ends before it where its path goes before the one before it. Whether it was
  /// the last row.
  fn find_run(&mut self, changes: &[ChangedPath], at: usize) -> bool {
    let earlier = at.checked_sub(1).and_then(|before| changes.get(before));
    if let (Some(earlier), Some(change)) = (earlier, changes.get(at))
      && change.path < earlier.path
    {
      self.close_run(changes, at);
    }
    let last = at.saturating_add(1) >= changes.len();
    if last {
      self.close_run(changes, changes.len());
    }
    last
  }

  /// The run being found ends before `end`, a run of the heap where it holds any row.
  fn close_run(&mut self, changes: &[ChangedPath], end: usize) {
    if end > self.run_start {
      let run = self.runs.len();
      self.runs.push((self.run_start, end));
      self.push(changes, run);
    }
    self.run_start = end;
  }

  /// The row of least path left put next in the order: whether any was left. Its path met twice is refused.
  ///
  /// # Errors
  /// [`IndexRefusal::Duplicate`] where the row's path is the one before it in the order.
  fn merge_one(&mut self, changes: &[ChangedPath]) -> Result<bool, IndexRefusal> {
    let Some(&top) = self.heap.first() else {
      self.ranked(changes.len())?;
      return Ok(false);
    };
    let (next, end) = *self.runs.get(top).ok_or(IndexRefusal::Corrupt)?;
    let row = changes.get(next).ok_or(IndexRefusal::Corrupt)?;
    let last = self
      .order
      .last()
      .and_then(|last| usize::try_from(*last).ok())
      .and_then(|last| changes.get(last));
    if last.is_some_and(|last| last.path == row.path) {
      return Err(IndexRefusal::Duplicate {
        path: row.path.clone(),
      });
    }
    self
      .order
      .push(u32::try_from(next).map_err(|_| IndexRefusal::Corrupt)?);
    let after = next.saturating_add(1);
    if let Some(run) = self.runs.get_mut(top) {
      run.0 = after;
    }
    if after >= end {
      self.heap.swap_remove(0);
    }
    self.sift_down(changes);
    Ok(true)
  }

  /// The merge ended: each row's rank, by its place (one allocation for every row).
  fn ranked(&mut self, rows: usize) -> Result<(), IndexRefusal> {
    self.rank_of = vec![0; rows];
    for (rank, row) in self.order.iter().enumerate() {
      let rank = u32::try_from(rank).map_err(|_| IndexRefusal::Corrupt)?;
      let row = usize::try_from(*row).map_err(|_| IndexRefusal::Corrupt)?;
      *self.rank_of.get_mut(row).ok_or(IndexRefusal::Corrupt)? = rank;
    }
    Ok(())
  }

  /// The row ranked `at` swapped into its place in `changes`, the one there moved to where the ranked one stood: whether
  /// any was left. `order` then names where each rank's row stands now.
  fn sort_one(&mut self, changes: &mut [ChangedPath], at: usize) -> bool {
    let Some(from) = self
      .order
      .get(at)
      .and_then(|from| usize::try_from(*from).ok())
    else {
      return false;
    };
    if from != at && from < changes.len() && at < changes.len() {
      changes.swap(at, from);
      // The row that stood at `at` now stands at `from`: its rank's place is `from`.
      if let Some(moved) = self.rank_of.get(at).copied() {
        if let Some(place) = usize::try_from(moved)
          .ok()
          .and_then(|moved| self.order.get_mut(moved))
        {
          *place = u32::try_from(from).unwrap_or(u32::MAX);
        }
        if let Some(rank) = self.rank_of.get_mut(from) {
          *rank = moved;
        }
      }
    }
    true
  }
}

/// What a step of [`Index::plan_step`] left.
#[derive(Debug)]
pub enum PlanStep {
  /// Rows left to apply, at the next step.
  More(Box<Planning>),
  /// Every row applied: the revision planned, for [`Index::commit_planned`].
  Planned(Box<Planned>),
}

/// A [`Builder`]'s revision without its index, held between a plan's steps ([`Builder::detach`]).
#[derive(Debug, Default)]
struct Built {
  /// The revision being built.
  revision: Revision,
  /// The revision it is built against.
  previous: Revision,
  /// The node-revisions made so far.
  rows: Vec<Row>,
  /// File texts added during this revision, numbered after `index.texts`.
  texts: Vec<Text>,
  /// Non-empty property lists added during this revision, numbered after `index.prop_lists`.
  prop_lists: Vec<(ContentIdentity, bool)>,
  /// Copy origins added during this revision, numbered after `index.copy_sources`.
  copy_sources: Vec<(u32, Revision)>,
  /// What has been done at each path so far.
  staged: BTreeMap<String, Staged>,
  /// The paths named so far that the index has not named, in number order.
  new_paths: Vec<Box<str>>,
  /// Their numbers.
  new_numbers: BTreeMap<Box<str>, usize>,
  /// The next node identity's number.
  next_node: u64,
  /// The next copy identity's number.
  next_copy: u64,
  /// The deletions made so far.
  deletions: usize,
  /// The children maps' nodes made so far, numbered after the index's (A-759).
  maps: Vec<children::MapNode>,
}

/// Slab payloads moved from a [`Plan`] into [`Index`] in one unit of [`Index::commit_step`].
#[derive(Debug)]
struct CommitSlabs {
  /// The node-revisions to append.
  rows: Vec<Row>,
  /// File texts to append to `Index::texts`.
  texts: Vec<Text>,
  /// Non-empty property lists to append to `Index::prop_lists`.
  prop_lists: Vec<(ContentIdentity, bool)>,
  /// Copy origins to append to `Index::copy_sources`.
  copy_sources: Vec<(u32, Revision)>,
  /// Flattened children-map node descriptors to append.
  map_nodes: Vec<children::FlatNode>,
  /// Contiguous `(key, val)` entries for `map_nodes`.
  map_items: Vec<(u32, u32)>,
}

/// A planned revision being committed a slice at a time ([`Index::commit_begin`], [`Index::commit_step`]; A-920 piece
/// 5b).
#[derive(Debug)]
pub struct Committing {
  /// The revision it commits.
  revision: Revision,
  /// New path bytes to append to `Index::path_bytes` before recording `path_spans`.
  path_bytes: Option<String>,
  /// Byte offset in `Index::path_bytes` where this revision's new paths start.
  path_base: u32,
  /// `(relative_start, len)` spans in `path_bytes`, not yet added to `Index::paths`.
  path_spans: std::vec::IntoIter<(u32, u32)>,
  /// Its node-revisions, side tables, and flattened children maps, until added.
  slabs: Option<CommitSlabs>,
  /// Its events at its paths, not yet recorded.
  events: std::vec::IntoIter<(usize, Staged)>,
  /// Whether any event recorded a shape change in this revision.
  has_shape: bool,
  /// Whether any event recorded a copy shape in this revision.
  has_copies: bool,
  /// Its deletions.
  deletions: usize,
  /// Its maps' bytes.
  map_bytes: usize,
  /// The revision's own entry, until its last step.
  entry: Option<RevisionEntry>,
}

/// A revision built and checked, ready to be committed.
#[derive(Debug)]
struct Plan {
  /// The node-revisions it made, numbered after the index's.
  rows: Vec<Row>,
  /// File texts created by this revision, appended to `Index::texts`.
  texts: Vec<Text>,
  /// Non-empty property lists created by this revision, appended to `Index::prop_lists`.
  prop_lists: Vec<(ContentIdentity, bool)>,
  /// Copy origins created by this revision, appended to `Index::copy_sources`.
  copy_sources: Vec<(u32, Revision)>,
  /// New path bytes added by this revision, to be appended to `Index::path_bytes`.
  path_bytes: String,
  /// `(relative_start, len)` spans in `path_bytes`, numbered after the index's paths.
  path_spans: Vec<(u32, u32)>,
  /// What it did at each path, by number.
  events: Vec<(usize, Staged)>,
  /// The deletions it made.
  deletions: usize,
  /// Flattened children-map node descriptors (A-759), numbered after the index's.
  map_nodes: Vec<children::FlatNode>,
  /// Contiguous `(key, val)` entries for `map_nodes`, with `start` relative to this vec.
  map_items: Vec<(u32, u32)>,
  /// The bytes they cost.
  map_bytes: usize,
}

/// How a node takes its copy identity when it is made mutable (`tree.c` `copy_id_inherit_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inherit {
  /// It keeps its own (`copy_id_inherit_self`).
  Itself,
  /// It takes its parent's, as the parent stands once mutable (`copy_id_inherit_parent`).
  Parent,
  /// It takes a fresh one: a soft copy (`copy_id_inherit_new`).
  Fresh,
}

/// A work applied to a base revision as FSFS builds its transaction, never committed ([`Index::trial`]).
pub struct Trial<'index> {
  builder: Builder<'index>,
}

/// A node of a trial's transaction: its node-revision (one the index holds when the work left it, or one the work
/// made), its kind, its identities and its property list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrialNode {
  /// Its node-revision.
  pub id: NodeRevisionId,
  /// Its kind.
  pub kind: NodeKind,
  /// Its node identity.
  pub node_id: NodeId,
  /// Its copy identity.
  pub copy_id: CopyId,
  /// Its property list.
  pub properties: PropertyList,
}

impl Trial<'_> {
  /// The revision the transaction's new identities are numbered in: one past the youngest, which no node-revision of
  /// the index was created in.
  pub fn revision(&self) -> Revision {
    self.builder.revision
  }

  /// The revision the transaction was made on.
  pub fn base(&self) -> Revision {
    self.builder.previous
  }

  /// The node-revisions the transaction made, in the order it made them: what FSFS's transaction directory holds
  /// (A-738 part 2).
  pub fn made(&self) -> Result<Vec<Node<'_>>, IndexRefusal> {
    let first = self.builder.index.rows.len();
    (0..self.builder.rows.len())
      .map(|made| {
        let id = first
          .checked_add(made)
          .and_then(|at| u32::try_from(at).ok())
          .ok_or(IndexRefusal::Corrupt)?;
        self.node_revision(NodeRevisionId(id))
      })
      .collect()
  }

  /// Node-revision `id`, the index's or one the transaction made.
  pub fn node_revision(&self, id: NodeRevisionId) -> Result<Node<'_>, IndexRefusal> {
    let row = self.builder.row(id)?;
    let created_path = self.builder.path_name_u32(row.created_path)?;
    let copy_from = match self.builder.copy_source_at(row.copy_from)? {
      Some((from, revision)) => Some((self.builder.path_name_u32(from)?, revision)),
      None => None,
    };
    let text = self.builder.text_at(row.text)?;
    let properties = self.builder.props_at(row.properties)?;
    Ok(Node {
      id,
      row,
      created_path,
      copy_from,
      text,
      properties,
    })
  }

  /// The transaction's node at `path`, or `None` when the work left the path absent.
  pub fn node(&self, path: &str) -> Result<Option<TrialNode>, IndexRefusal> {
    let path = checked_path(path)?;
    let Some(current) = self.builder.current(path)? else {
      return Ok(None);
    };
    let row = self.builder.row(current.node)?;
    let properties = self.builder.props_at(row.properties)?;
    Ok(Some(TrialNode {
      id: current.node,
      kind: row.kind,
      node_id: row.node_id,
      copy_id: row.copy_id,
      properties,
    }))
  }
}

/// A node as the revision being built stands now.
#[derive(Clone, Copy, Debug)]
struct Current {
  /// Its node-revision.
  node: NodeRevisionId,
  /// Whether this revision made it.
  mutable: bool,
}

/// One directory on a row's path, or the path itself, as opened from the root (`tree.c` `open_path`).
#[derive(Clone, Copy, Debug)]
struct Element {
  /// Where its path ends in the row's path.
  end: usize,
  /// Its node-revision now.
  node: NodeRevisionId,
  /// Whether this revision made it.
  mutable: bool,
  /// How it takes its copy identity when made mutable, decided when it was opened.
  inherit: Inherit,
}

/// A row's path opened from the root.
struct Opened {
  /// The root and every directory down to the path's parent; empty for the root itself.
  ancestors: Vec<Element>,
  /// The path itself, when present.
  own: Option<Element>,
}

/// One revision being built against the index (the module documentation's rules).
struct Builder<'index> {
  /// The index as of the previous revision.
  index: &'index Index,
  /// The revision being built.
  revision: Revision,
  /// The revision it is built against.
  previous: Revision,
  /// The node-revisions made so far.
  rows: Vec<Row>,
  /// File texts added during this revision, numbered after `index.texts`.
  texts: Vec<Text>,
  /// Non-empty property lists added during this revision, numbered after `index.prop_lists`.
  prop_lists: Vec<(ContentIdentity, bool)>,
  /// Copy origins added during this revision, numbered after `index.copy_sources`.
  copy_sources: Vec<(u32, Revision)>,
  /// What has been done at each path so far.
  staged: BTreeMap<String, Staged>,
  /// The paths named so far that the index has not named, in number order.
  new_paths: Vec<Box<str>>,
  /// Their numbers.
  new_numbers: BTreeMap<Box<str>, usize>,
  /// The next node identity's number.
  next_node: u64,
  /// The next copy identity's number.
  next_copy: u64,
  /// The deletions made so far.
  deletions: usize,
  /// The children maps' nodes made so far, numbered after the index's (A-759).
  maps: Vec<children::MapNode>,
}

impl<'index> Builder<'index> {
  /// A revision begun with its new root (`transaction.c` `create_new_txn_noderev_from_rev`).
  fn new(index: &'index Index, revision: Revision) -> Result<Self, IndexRefusal> {
    Self::new_on(index, revision, index.youngest)
  }

  /// A transaction numbered `revision` begun on revision `previous`, its new root's predecessor that revision's root:
  /// the next revision when `previous` is the youngest, and a work's transaction on its base otherwise ([`Trial`]).
  fn new_on(
    index: &'index Index,
    revision: Revision,
    previous: Revision,
  ) -> Result<Self, IndexRefusal> {
    let mut builder = Self {
      index,
      revision,
      previous,
      rows: Vec::new(),
      texts: Vec::new(),
      prop_lists: Vec::new(),
      copy_sources: Vec::new(),
      staged: BTreeMap::new(),
      new_paths: Vec::new(),
      new_numbers: BTreeMap::new(),
      next_node: 0,
      next_copy: 0,
      deletions: 0,
      maps: Vec::new(),
    };
    let old_root = index
      .resolve(ROOT, previous)?
      .ok_or(IndexRefusal::Corrupt)?;
    let old = *builder.row(old_root)?;
    let root = Row {
      created_revision: revision,
      predecessor: old_root.0,
      predecessor_count: next_count(old.predecessor_count)?,
      copy_from: EMPTY_SLOT,
      ..old
    };
    let id = builder.push(root)?;
    builder.staged.entry(ROOT.to_owned()).or_default().node = Some(id);
    Ok(builder)
  }

  /// The revision built so far, its index let go, to be taken up again by [`Builder::attach`] against the same index.
  fn detach(self) -> Built {
    Built {
      revision: self.revision,
      previous: self.previous,
      rows: self.rows,
      texts: self.texts,
      prop_lists: self.prop_lists,
      copy_sources: self.copy_sources,
      staged: self.staged,
      new_paths: self.new_paths,
      new_numbers: self.new_numbers,
      next_node: self.next_node,
      next_copy: self.next_copy,
      deletions: self.deletions,
      maps: self.maps,
    }
  }

  /// The revision [`Builder::detach`] let go, built on against `index`, the index it was built against.
  fn attach(index: &'index Index, built: Built) -> Self {
    Self {
      index,
      revision: built.revision,
      previous: built.previous,
      rows: built.rows,
      texts: built.texts,
      prop_lists: built.prop_lists,
      copy_sources: built.copy_sources,
      staged: built.staged,
      new_paths: built.new_paths,
      new_numbers: built.new_numbers,
      next_node: built.next_node,
      next_copy: built.next_copy,
      deletions: built.deletions,
      maps: built.maps,
    }
  }

  /// Applies one row, as FSFS applies the editor call it records.
  fn apply(&mut self, change: &ChangedPath) -> Result<(), IndexRefusal> {
    if change.path == ROOT && change.action != Action::Modify {
      return Err(IndexRefusal::RootChange);
    }
    let Opened { mut ancestors, own } = self.open(&change.path)?;
    match change.action {
      Action::Add => self.add(change, &mut ancestors, own),
      Action::Replace => self.replace(change, &mut ancestors, own),
      Action::Delete => self.delete(change, &mut ancestors, own),
      Action::Modify => self.modify(change, ancestors, own),
    }
  }

  /// `Add`: a new node or a copy at an absent path, its directories made mutable first.
  fn add(
    &mut self,
    change: &ChangedPath,
    ancestors: &mut [Element],
    own: Option<Element>,
  ) -> Result<(), IndexRefusal> {
    if own.is_some() {
      return Err(IndexRefusal::AlreadyExists {
        path: change.path.clone(),
      });
    }
    self.make_mutable(&change.path, ancestors)?;
    self.place(change, ancestors, None)
  }

  /// `Replace`: the present node deleted, then a new node or a copy placed.
  fn replace(
    &mut self,
    change: &ChangedPath,
    ancestors: &mut [Element],
    own: Option<Element>,
  ) -> Result<(), IndexRefusal> {
    let own = own.ok_or_else(|| self.absent(&change.path))?;
    self.make_mutable(&change.path, ancestors)?;
    let count = self.row(own.node)?.mergeinfo_count;
    self.lower(ancestors, count)?;
    self.place(change, ancestors, Some(own.node))
  }

  /// `Delete`: the present node and everything beneath it removed.
  fn delete(
    &mut self,
    change: &ChangedPath,
    ancestors: &mut [Element],
    own: Option<Element>,
  ) -> Result<(), IndexRefusal> {
    let own = own.ok_or_else(|| self.absent(&change.path))?;
    self.check_kind(change, own.node)?;
    self.make_mutable(&change.path, ancestors)?;
    let count = self.row(own.node)?.mergeinfo_count;
    self.lower(ancestors, count)?;
    let parent = ancestors.last().ok_or(IndexRefusal::Corrupt)?.node;
    self.unset_child(parent, &change.path)?;
    let staged = self.staged.entry(change.path.clone()).or_default();
    staged.deleted = Some(own.node);
    staged.shape = Some(Shape::Deleted);
    self.deletions = self.deletions.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    Ok(())
  }

  /// `Modify`: the present node made mutable, then its text or property list set.
  fn modify(
    &mut self,
    change: &ChangedPath,
    mut chain: Vec<Element>,
    own: Option<Element>,
  ) -> Result<(), IndexRefusal> {
    let own = own.ok_or_else(|| self.absent(&change.path))?;
    self.check_kind(change, own.node)?;
    chain.push(own);
    self.make_mutable(&change.path, &mut chain)?;
    let node = chain.last().ok_or(IndexRefusal::Corrupt)?.node;
    let (had, has) = self.set_content(node, change)?;
    check_mergeinfo_flag(change, had, has)?;
    match (had, has) {
      (false, true) => self.raise(&chain, ONE_NODE),
      (true, false) => self.lower(&chain, ONE_NODE),
      _ => Ok(()),
    }
  }

  /// Places the row's new node or copy under its parent, the last of `ancestors`, now mutable.
  fn place(
    &mut self,
    change: &ChangedPath,
    ancestors: &[Element],
    replaced: Option<NodeRevisionId>,
  ) -> Result<(), IndexRefusal> {
    let parent = *self.row(ancestors.last().ok_or(IndexRefusal::Corrupt)?.node)?;
    let id = self.next_id()?;
    let (row, shape) = match &change.copy_from {
      None => (self.fresh_row(change, &parent)?, Shape::Fresh),
      Some(source) => self.copied_row(change, source, id)?,
    };
    self.raise(ancestors, row.mergeinfo_count)?;
    // The row takes `id`: nothing was pushed since it was read.
    self.rows.push(row);
    let parent_id = ancestors.last().ok_or(IndexRefusal::Corrupt)?.node;
    self.set_child(parent_id, &change.path, id)?;
    let staged = self.staged.entry(change.path.clone()).or_default();
    staged.node = Some(id);
    staged.deleted = replaced;
    staged.shape = Some(shape);
    Ok(())
  }

  /// A new node without history: its parent's copy identity and copy root (`dag.c` `make_entry`).
  fn fresh_row(&mut self, change: &ChangedPath, parent: &Row) -> Result<Row, IndexRefusal> {
    let properties = change.properties.unwrap_or(PropertyList::Empty);
    check_mergeinfo_flag(change, false, properties.has_mergeinfo())?;
    let created_path = self.intern_u32(&change.path)?;
    let text = self.push_text(change.text)?;
    let prop_slot = self.push_props(properties)?;
    Ok(Row {
      kind: change.kind,
      node_id: self.fresh_node()?,
      copy_id: parent.copy_id,
      created_path,
      created_revision: self.revision,
      predecessor: EMPTY_SLOT,
      predecessor_count: 0,
      copy_from: EMPTY_SLOT,
      copy_root: parent.copy_root,
      text,
      properties: prop_slot,
      mergeinfo_count: u64::from(properties.has_mergeinfo()),
      children: children::EMPTY,
    })
  }

  /// A copy: its source's node identity, a fresh copy identity, itself (`id`) as its copy root, its source as its
  /// predecessor (`dag.c` `svn_fs_fs__dag_copy`), and the row's own text and property list over its source's.
  fn copied_row(
    &mut self,
    change: &ChangedPath,
    source: &CopySource,
    id: NodeRevisionId,
  ) -> Result<(Row, Shape), IndexRefusal> {
    let (source_id, source_row) = self.copy_source(change, source)?;
    let had = self.props_at(source_row.properties)?.has_mergeinfo();
    let (prop_slot, has) = match change.properties {
      Some(props) => (self.push_props(props)?, props.has_mergeinfo()),
      None => (source_row.properties, had),
    };
    check_mergeinfo_flag(change, had, has)?;
    let from = self.intern_u32(&source.path)?;
    let created_path = self.intern_u32(&change.path)?;
    let copy_from = self.push_copy_source((from, source.revision))?;
    let text = match change.text {
      Some(text) => self.push_text(Some(text))?,
      None => source_row.text,
    };
    let row = Row {
      kind: source_row.kind,
      node_id: source_row.node_id,
      copy_id: self.fresh_copy()?,
      created_path,
      created_revision: self.revision,
      predecessor: source_id.0,
      predecessor_count: next_count(source_row.predecessor_count)?,
      copy_from,
      copy_root: id,
      text,
      properties: prop_slot,
      mergeinfo_count: recounted(source_row.mergeinfo_count, had, has)?,
      // A copy's children are its source's, the very node-revisions resolution finds beneath it (A-759).
      children: source_row.children,
    };
    Ok((
      row,
      Shape::Copied {
        from,
        revision: source.revision,
      },
    ))
  }

  /// A copy's source: in a revision before this one, present there, and of the row's kind; the very node-revision the
  /// copy replaces among them, since the replacement's deletion comes first (A-652).
  fn copy_source(
    &self,
    change: &ChangedPath,
    source: &CopySource,
  ) -> Result<(NodeRevisionId, Row), IndexRefusal> {
    // A copy reads any committed revision (`svn_fs_copy` takes any revision root): past the youngest is none. A record's
    // base is the youngest, so a record's source is at most the previous revision; a work's on an older base may be
    // newer than its base ([`Index::trial`]).
    if source.revision > self.index.youngest {
      return Err(IndexRefusal::NoSuchRevision {
        revision: source.revision,
      });
    }
    let source_id = self
      .index
      .resolve(&source.path, source.revision)?
      .ok_or_else(|| IndexRefusal::NotFound {
        path: source.path.clone(),
        revision: source.revision,
      })?;
    let source_row = *self.row(source_id)?;
    if source_row.kind != change.kind {
      return Err(IndexRefusal::KindMismatch {
        path: change.path.clone(),
      });
    }
    Ok((source_id, source_row))
  }

  /// Sets a mutable node's text and property list from the row; answers whether it held `svn:mergeinfo` before and
  /// after.
  fn set_content(
    &mut self,
    node: NodeRevisionId,
    change: &ChangedPath,
  ) -> Result<(bool, bool), IndexRefusal> {
    let old_props = self.row(node)?.properties;
    let had = self.props_at(old_props)?.has_mergeinfo();
    let new_text = match change.text {
      Some(text) => Some(self.push_text(Some(text))?),
      None => None,
    };
    let (new_props, has) = match change.properties {
      Some(props) => (Some(self.push_props(props)?), props.has_mergeinfo()),
      None => (None, had),
    };
    let row = self.row_mut(node)?;
    if let Some(slot) = new_text {
      row.text = slot;
    }
    if let Some(slot) = new_props {
      row.properties = slot;
    }
    Ok((had, has))
  }

  /// Refuses a row whose kind differs from the node it names.
  fn check_kind(&self, change: &ChangedPath, node: NodeRevisionId) -> Result<(), IndexRefusal> {
    if self.row(node)?.kind == change.kind {
      Ok(())
    } else {
      Err(IndexRefusal::KindMismatch {
        path: change.path.clone(),
      })
    }
  }

  /// The refusal for a row naming a path this revision leaves absent.
  fn absent(&self, path: &str) -> IndexRefusal {
    IndexRefusal::NotFound {
      path: path.to_owned(),
      revision: self.revision,
    }
  }

  /// Opens `path` from the root: each directory present and a directory, each one's inheritance decided against the
  /// one above it as that one stands now (`tree.c` `open_path`, `get_copy_inheritance`).
  fn open(&self, path: &str) -> Result<Opened, IndexRefusal> {
    let root_node = self
      .staged
      .get(ROOT)
      .and_then(|staged| staged.node)
      .ok_or(IndexRefusal::Corrupt)?;
    let root = Element {
      end: ROOT.len(),
      node: root_node,
      mutable: true,
      inherit: Inherit::Itself,
    };
    if path == ROOT {
      return Ok(Opened {
        ancestors: Vec::new(),
        own: Some(root),
      });
    }
    let mut ancestors = vec![root];
    for (directory, end) in inner_ancestors(path) {
      let element = self.open_directory(directory, end, &ancestors)?;
      ancestors.push(element);
    }
    let own = self.open_element(path, path.len(), &ancestors)?;
    Ok(Opened { ancestors, own })
  }

  /// Opens a directory of a row's path: refused when absent or a file.
  fn open_directory(
    &self,
    directory: &str,
    end: usize,
    above: &[Element],
  ) -> Result<Element, IndexRefusal> {
    let element = self
      .open_element(directory, end, above)?
      .ok_or_else(|| self.absent(directory))?;
    if self.row(element.node)?.kind == NodeKind::Directory {
      Ok(element)
    } else {
      Err(IndexRefusal::NotDirectory {
        path: directory.to_owned(),
      })
    }
  }

  /// Opens the node at `path` beneath the last of `above`, if present.
  fn open_element(
    &self,
    path: &str,
    end: usize,
    above: &[Element],
  ) -> Result<Option<Element>, IndexRefusal> {
    let Some(current) = self.current(path)? else {
      return Ok(None);
    };
    let parent = above.last().ok_or(IndexRefusal::Corrupt)?.node;
    let inherit = self.inheritance(current, parent, path)?;
    Ok(Some(Element {
      end,
      node: current.node,
      mutable: current.mutable,
      inherit,
    }))
  }

  /// How `child`, at `path`, takes its copy identity when made mutable (`tree.c` `get_copy_inheritance`).
  fn inheritance(
    &self,
    child: Current,
    parent: NodeRevisionId,
    path: &str,
  ) -> Result<Inherit, IndexRefusal> {
    if child.mutable {
      return Ok(Inherit::Itself);
    }
    let child_row = self.row(child.node)?;
    if child_row.copy_id == ROOT_COPY || child_row.copy_id == self.row(parent)?.copy_id {
      return Ok(Inherit::Parent);
    }
    if self.row(child_row.copy_root)?.node_id != child_row.node_id {
      return Ok(Inherit::Parent);
    }
    if self.path_name_u32(child_row.created_path)? == path {
      Ok(Inherit::Itself)
    } else {
      Ok(Inherit::Fresh)
    }
  }

  /// Makes every element of `chain` mutable from the root down, each a successor of its old node-revision
  /// (`tree.c` `make_path_mutable`).
  fn make_mutable(&mut self, path: &str, chain: &mut [Element]) -> Result<(), IndexRefusal> {
    let mut parent: Option<NodeRevisionId> = None;
    for element in chain.iter_mut() {
      if !element.mutable {
        let above = parent.ok_or(IndexRefusal::Corrupt)?;
        let place = path.get(..element.end).ok_or(IndexRefusal::Corrupt)?;
        element.node = self.clone_child(element.node, above, element.inherit, place)?;
        element.mutable = true;
      }
      parent = Some(element.node);
    }
    Ok(())
  }

  /// The successor of `old` at `path` under the mutable `parent` (`dag.c` `svn_fs_fs__dag_clone_child`): its copy
  /// identity by `inherit`, its copy root its parent's unless it is a node-revision of its own copy root's node.
  fn clone_child(
    &mut self,
    old: NodeRevisionId,
    parent: NodeRevisionId,
    inherit: Inherit,
    path: &str,
  ) -> Result<NodeRevisionId, IndexRefusal> {
    let old_row = *self.row(old)?;
    let parent_row = *self.row(parent)?;
    let copy_id = match inherit {
      Inherit::Itself => old_row.copy_id,
      Inherit::Parent => parent_row.copy_id,
      Inherit::Fresh => self.fresh_copy()?,
    };
    let copy_root = if self.row(old_row.copy_root)?.node_id == old_row.node_id {
      old_row.copy_root
    } else {
      parent_row.copy_root
    };
    let row = Row {
      copy_id,
      copy_root,
      created_path: self.intern_u32(path)?,
      created_revision: self.revision,
      predecessor: old.0,
      predecessor_count: next_count(old_row.predecessor_count)?,
      copy_from: EMPTY_SLOT,
      ..old_row
    };
    let id = self.push(row)?;
    self.staged.entry(path.to_owned()).or_default().node = Some(id);
    self.set_child(parent, path, id)?;
    Ok(id)
  }

  /// The mutable directory `parent`'s map with `path`'s name set to `id` (A-759).
  fn set_child(
    &mut self,
    parent: NodeRevisionId,
    path: &str,
    id: NodeRevisionId,
  ) -> Result<(), IndexRefusal> {
    let key = self.intern(path)?;
    let root = self.row(parent)?.children;
    let made = children::set(self, root, key, id).ok_or(IndexRefusal::Corrupt)?;
    self.row_mut(parent)?.children = made;
    Ok(())
  }

  /// The mutable directory `parent`'s map with `path`'s name removed (A-759).
  fn unset_child(&mut self, parent: NodeRevisionId, path: &str) -> Result<(), IndexRefusal> {
    let name = path.rsplit(SEPARATOR).next().ok_or(IndexRefusal::Corrupt)?;
    let root = self.row(parent)?.children;
    let made = children::remove(self, root, name).ok_or(IndexRefusal::Corrupt)?;
    self.row_mut(parent)?.children = made;
    Ok(())
  }

  /// The node at `path` in the revision as built so far: made or deleted by this revision, beneath a shape change this
  /// revision made above it, or as the previous revision left it.
  fn current(&self, path: &str) -> Result<Option<Current>, IndexRefusal> {
    if let Some(staged) = self.staged.get(path) {
      if let Some(node) = staged.node {
        return Ok(Some(Current {
          node,
          mutable: true,
        }));
      }
      if staged.deleted.is_some() {
        return Ok(None);
      }
    }
    let shaped = inner_ancestors(path).rev().find_map(|(ancestor, end)| {
      self
        .staged
        .get(ancestor)
        .and_then(|staged| staged.shape)
        .map(|shape| (shape, end))
    });
    let found = match shaped {
      Some((Shape::Copied { from, revision }, end)) => {
        let source = beneath(self.path_name_u32(from)?, path, end)?;
        self.index.resolve(&source, revision)?
      }
      Some((Shape::Fresh | Shape::Deleted, _)) => None,
      None => self.index.resolve(path, self.previous)?,
    };
    Ok(found.map(|node| Current {
      node,
      mutable: false,
    }))
  }

  /// Adds `count` to the mergeinfo count of every element of `chain`, each mutable.
  fn raise(&mut self, chain: &[Element], count: u64) -> Result<(), IndexRefusal> {
    for element in chain {
      let row = self.row_mut(element.node)?;
      row.mergeinfo_count = row
        .mergeinfo_count
        .checked_add(count)
        .ok_or(IndexRefusal::Corrupt)?;
    }
    Ok(())
  }

  /// Takes `count` from the mergeinfo count of every element of `chain`, each mutable.
  fn lower(&mut self, chain: &[Element], count: u64) -> Result<(), IndexRefusal> {
    for element in chain {
      let row = self.row_mut(element.node)?;
      row.mergeinfo_count = row
        .mergeinfo_count
        .checked_sub(count)
        .ok_or(IndexRefusal::Corrupt)?;
    }
    Ok(())
  }

  /// The row of `id`, the index's or this revision's.
  fn row(&self, id: NodeRevisionId) -> Result<&Row, IndexRefusal> {
    let at = id.index().ok_or(IndexRefusal::Corrupt)?;
    match at.checked_sub(self.index.rows.len()) {
      None => self.index.rows.get(at),
      Some(made) => self.rows.get(made),
    }
    .ok_or(IndexRefusal::Corrupt)
  }

  /// The row of `id`, which this revision made.
  fn row_mut(&mut self, id: NodeRevisionId) -> Result<&mut Row, IndexRefusal> {
    let at = id.index().ok_or(IndexRefusal::Corrupt)?;
    let made = at
      .checked_sub(self.index.rows.len())
      .ok_or(IndexRefusal::Corrupt)?;
    self.rows.get_mut(made).ok_or(IndexRefusal::Corrupt)
  }

  /// The id the next row pushed takes.
  fn next_id(&self) -> Result<NodeRevisionId, IndexRefusal> {
    let total = check_u32_slot_len(self.index.rows.len(), self.rows.len())?;
    u32::try_from(total)
      .map(NodeRevisionId)
      .map_err(|_| IndexRefusal::Corrupt)
  }

  /// Appends an optional text to the side table and returns its slot (or [`EMPTY_SLOT`] for `None`).
  fn push_text(&mut self, text: Option<Text>) -> Result<u32, IndexRefusal> {
    let Some(text) = text else {
      return Ok(EMPTY_SLOT);
    };
    let slot = check_u32_slot_len(self.index.texts.len(), self.texts.len())?;
    self.texts.push(text);
    u32::try_from(slot).map_err(|_| IndexRefusal::Corrupt)
  }

  /// Appends a non-empty property list to the side table and returns its slot (or [`EMPTY_SLOT`]).
  fn push_props(&mut self, props: PropertyList) -> Result<u32, IndexRefusal> {
    let PropertyList::Held {
      identity,
      has_mergeinfo,
    } = props
    else {
      return Ok(EMPTY_SLOT);
    };
    let slot = check_u32_slot_len(self.index.prop_lists.len(), self.prop_lists.len())?;
    self.prop_lists.push((identity, has_mergeinfo));
    u32::try_from(slot).map_err(|_| IndexRefusal::Corrupt)
  }

  /// Appends a copy origin to the side table and returns its slot.
  fn push_copy_source(&mut self, source: (u32, Revision)) -> Result<u32, IndexRefusal> {
    let slot = check_u32_slot_len(self.index.copy_sources.len(), self.copy_sources.len())?;
    self.copy_sources.push(source);
    u32::try_from(slot).map_err(|_| IndexRefusal::Corrupt)
  }

  /// Resolves a text slot from the index or this revision's side table.
  fn text_at(&self, slot: u32) -> Result<Option<Text>, IndexRefusal> {
    if slot == EMPTY_SLOT {
      return Ok(None);
    }
    let at = usize::try_from(slot).map_err(|_| IndexRefusal::Corrupt)?;
    match at.checked_sub(self.index.texts.len()) {
      None => self.index.texts.get(at).copied(),
      Some(made) => self.texts.get(made).copied(),
    }
    .map(Some)
    .ok_or(IndexRefusal::Corrupt)
  }

  /// Resolves a property list slot from the index or this revision's side table.
  fn props_at(&self, slot: u32) -> Result<PropertyList, IndexRefusal> {
    if slot == EMPTY_SLOT {
      return Ok(PropertyList::Empty);
    }
    let at = usize::try_from(slot).map_err(|_| IndexRefusal::Corrupt)?;
    let (identity, has_mergeinfo) = match at.checked_sub(self.index.prop_lists.len()) {
      None => self.index.prop_lists.get(at).copied(),
      Some(made) => self.prop_lists.get(made).copied(),
    }
    .ok_or(IndexRefusal::Corrupt)?;
    Ok(PropertyList::Held {
      identity,
      has_mergeinfo,
    })
  }

  /// Resolves a copy-source slot from the index or this revision's side table.
  fn copy_source_at(&self, slot: u32) -> Result<Option<(u32, Revision)>, IndexRefusal> {
    if slot == EMPTY_SLOT {
      return Ok(None);
    }
    let at = usize::try_from(slot).map_err(|_| IndexRefusal::Corrupt)?;
    match at.checked_sub(self.index.copy_sources.len()) {
      None => self.index.copy_sources.get(at).copied(),
      Some(made) => self.copy_sources.get(made).copied(),
    }
    .map(Some)
    .ok_or(IndexRefusal::Corrupt)
  }

  /// Interns `path` as a 32-bit slab index.
  fn intern_u32(&mut self, path: &str) -> Result<u32, IndexRefusal> {
    let number = self.intern(path)?;
    if number >= usize::try_from(EMPTY_SLOT).unwrap_or(usize::MAX) {
      return Err(IndexRefusal::Corrupt);
    }
    u32::try_from(number).map_err(|_| IndexRefusal::Corrupt)
  }

  /// The path numbered `number` (`u32` slab index), the index's or a new one.
  fn path_name_u32(&self, number: u32) -> Result<&str, IndexRefusal> {
    let at = usize::try_from(number).map_err(|_| IndexRefusal::Corrupt)?;
    self.path_name(at)
  }

  /// Pushes a row and answers its id.
  fn push(&mut self, row: Row) -> Result<NodeRevisionId, IndexRefusal> {
    let id = self.next_id()?;
    self.rows.push(row);
    Ok(id)
  }

  /// A node identity no node-revision has had.
  fn fresh_node(&mut self) -> Result<NodeId, IndexRefusal> {
    let number = self.next_node;
    self.next_node = number.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    Ok(NodeId {
      revision: self.revision,
      number,
    })
  }

  /// A copy identity no node-revision has had.
  fn fresh_copy(&mut self) -> Result<CopyId, IndexRefusal> {
    let number = self.next_copy;
    self.next_copy = number.checked_add(1).ok_or(IndexRefusal::Corrupt)?;
    Ok(CopyId {
      revision: self.revision,
      number,
    })
  }

  /// The number of `path`, the index's or a new one.
  fn intern(&mut self, path: &str) -> Result<usize, IndexRefusal> {
    if let Some(number) = self
      .index
      .numbers
      .get(path, &self.index.path_bytes, &self.index.paths)
      .or_else(|| self.new_numbers.get(path).copied())
    {
      return Ok(number);
    }
    let number = self
      .index
      .paths
      .len()
      .checked_add(self.new_paths.len())
      .ok_or(IndexRefusal::Corrupt)?;
    self.new_paths.push(path.into());
    self.new_numbers.insert(path.into(), number);
    Ok(number)
  }

  /// The path numbered `number`, the index's or a new one.
  fn path_name(&self, number: usize) -> Result<&str, IndexRefusal> {
    match number.checked_sub(self.index.paths.len()) {
      None => self.index.path_name(number),
      Some(new) => self
        .new_paths
        .get(new)
        .map(|path| &**path)
        .ok_or(IndexRefusal::Corrupt),
    }
  }
}

/// The room units `bytes` of directory maps take: [`Index::ENTRY_BYTES`] bytes a unit, rounded up (A-759).
fn map_units(bytes: usize) -> usize {
  bytes.div_ceil(Index::ENTRY_BYTES)
}

impl children::MapRead for Index {
  fn map_node(&self, handle: u32) -> Option<children::NodeRef<'_>> {
    self
      .map_nodes
      .get(usize::try_from(handle).ok()?)?
      .as_ref(&self.map_items)
  }

  fn key_path(&self, key: usize) -> Option<&str> {
    self
      .paths
      .get(key)
      .and_then(|entry| entry.as_str(&self.path_bytes))
  }
}

impl children::MapRead for Builder<'_> {
  fn map_node(&self, handle: u32) -> Option<children::NodeRef<'_>> {
    let at = usize::try_from(handle).ok()?;
    match at.checked_sub(self.index.map_nodes.len()) {
      None => self.index.map_nodes.get(at)?.as_ref(&self.index.map_items),
      Some(made) => self.maps.get(made).map(children::MapNode::as_ref),
    }
  }

  fn key_path(&self, key: usize) -> Option<&str> {
    self.path_name(key).ok()
  }
}

impl children::MapWrite for Builder<'_> {
  fn push_map_node(&mut self, node: children::MapNode) -> Option<u32> {
    let handle = u32::try_from(self.index.map_nodes.len().checked_add(self.maps.len())?).ok()?;
    if handle == children::EMPTY {
      return None;
    }
    self.maps.push(node);
    Some(handle)
  }

  fn staged(&self, handle: u32) -> bool {
    usize::try_from(handle)
      .ok()
      .and_then(|at| at.checked_sub(self.index.map_nodes.len()))
      .is_some_and(|made| made < self.maps.len())
  }

  fn map_node_mut(&mut self, handle: u32) -> Option<&mut children::MapNode> {
    let made = usize::try_from(handle)
      .ok()?
      .checked_sub(self.index.map_nodes.len())?;
    self.maps.get_mut(made)
  }
}

mod children;

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod path_table_hash_slot_tests {
  use std::collections::BTreeSet;

  use super::{CompactEntries, EMPTY_SLOT, PathEntry, PathTable, fnv1a_64, hash_slot_as};

  /// Verifies 64 real Subversion paths hash above `u32::MAX` and spread across slots under
  /// `hash_slot_as::<u32>` (`i686` model), and round-trip through live `PathTable::insert`/`get`.
  fn assert_live_paths_spread_and_round_trip() {
    let mut path_bytes = String::new();
    let mut paths = Vec::new();
    let mut table = PathTable::default();
    let mut high_bit_count = 0_usize;
    let mut slots_32 = BTreeSet::new();

    for idx in 0..64_u32 {
      let path = format!("/trunk/src/module_{idx:02}.rs");
      let hash = fnv1a_64(path.as_bytes());
      if hash > u64::from(u32::MAX) {
        high_bit_count += 1;
      }
      let slot_32 = hash_slot_as::<u32>(hash, 63);
      let slot_host: usize = hash_slot_as(hash, 63);
      assert_eq!(usize::try_from(slot_32).unwrap(), slot_host);
      slots_32.insert(slot_32);

      let start = u32::try_from(path_bytes.len()).unwrap();
      let len = u32::try_from(path.len()).unwrap();
      path_bytes.push_str(&path);
      paths.push(PathEntry {
        start,
        len,
        history: CompactEntries::Empty,
        shapes: CompactEntries::Empty,
      });
      table.insert(idx, &path_bytes, &paths);
    }

    assert!(
      high_bit_count >= 50,
      "non-vacuity: FNV-1a hashes exceed u32::MAX"
    );
    assert!(
      slots_32.len() >= 24,
      "high-bit FNV-1a hashes must spread across 32-bit slots instead of collapsing onto slot 0"
    );
    for (idx, entry) in paths.iter().enumerate() {
      let path = entry.as_str(&path_bytes).unwrap();
      assert_eq!(table.get(path, &path_bytes, &paths), Some(idx));
    }
    assert_eq!(table.get("/trunk/absent.rs", &path_bytes, &paths), None);
  }

  /// W9 sibling regression (`PathTable::{get,place}` 32-bit `i686` hash-slot narrowing):
  /// Do: evaluate `hash_slot_as::<u32>` across explicit high-bit 64-bit hashes, verify 64 real
  /// Subversion path FNV-1a hashes spread across slots under `W = u32` and round-trip through
  /// `PathTable`, and confirm `PathTable::place` lands a single high-bit path directly at its
  /// masked slot rather than slot `0`.
  /// Expect: masking happens BEFORE narrowing so 32-bit (`i686`) builds preserve low masked bits
  /// instead of collapsing onto slot `0`.
  #[test]
  fn path_table_masks_fnv1a_hash_before_narrowing_for_32bit_targets() {
    let cases = [
      (0xdead_beef_0000_002a_u64, 63_u64, 0x2a_u32),
      (u64::MAX, 63, 63),
      ((1_u64 << 63) | 0x15, 127, 0x15),
      ((1_u64 << 32) | 0x07, 4095, 0x07),
      (0xffff_ffff_8000_0001_u64, u64::from(u32::MAX), 0x8000_0001),
      (0x1234_5678_9abc_def0_u64, 0, 0),
    ];
    for (hash, mask, expected) in cases {
      assert_eq!(hash_slot_as::<u32>(hash, mask), expected);
      assert_eq!(
        hash_slot_as::<usize>(hash, mask),
        usize::try_from(expected).unwrap()
      );
    }

    assert_live_paths_spread_and_round_trip();

    // Direct slot placement check on an empty 64-slot table for a path with high 64-bit FNV-1a
    // bits and a non-zero masked slot.
    let probe_path = "/trunk/src/module_00.rs";
    let probe_hash = fnv1a_64(probe_path.as_bytes());
    let expected_slot: usize = hash_slot_as(probe_hash, 63);
    assert!(probe_hash > u64::from(u32::MAX));
    assert_ne!(
      expected_slot, 0,
      "choose a probe path whose masked slot is non-zero"
    );
    let mut slots = vec![EMPTY_SLOT; 64];
    PathTable::place(&mut slots, 7, probe_path);
    assert_eq!(slots[expected_slot], 7);
    assert_eq!(slots[0], EMPTY_SLOT);
  }
}
