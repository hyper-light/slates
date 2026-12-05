//! The commit's editor drive: each command checked as it arrives, then declared on the transaction, built a command at
//! a time, and `close-edit`'s verdict (§4.17.4 items 3.2 to 3.4 and "5. The wire", piece 7's commit; A-617).
//!
//! `svnserve` answers `commit` by driving Subversion's commit editor (`libsvn_repos/commit.c`) with the client's
//! editor commands (`libsvn_ra_svn/editorp.c`), over an FSFS transaction made with `SVN_FS_TXN_CHECK_LOCKS`, so that
//! FSFS checks the locks at each call that changes a path (`libsvn_fs_fs/tree.c`). This module is that drive with no
//! I/O, every check in `svnserve`'s order and every refusal in its words and numbers (Subversion's `1.14.x` branch at
//! `d434dc14`; the research notes' §14):
//! - **The tokens** (`editorp.c` 477-516): `open-root`, `add-dir` and `open-dir` name directory tokens, `add-file` and
//!   `open-file` file tokens; a token unknown or of the other kind is "Invalid file or dir token during edit", and a
//!   second `apply-textdelta` on one file, or a chunk or an end with none, is malformed data: each ends the connection
//!   ([`Step::Close`]). A file's token outlives its directory's `close-dir`, as a stock client's drive needs (it sends
//!   every text after closing the tree).
//! - **The checks** (`commit.c` 413-732, in its order): `open-root` past the youngest is "No such revision %ld (HEAD is
//!   %ld)", and the transaction's base is the youngest then. `delete-entry` of a path the transaction lacks is out of
//!   date; `delete-entry`, `open-file` and a directory's first property change carry the out-of-date test
//!   ([`check_out_of_date`]) when they name a revision. An add without a copy of a path the transaction holds is "File
//!   already exists"; a copy onto one is out of date unless its directory was itself copied in this drive, and then
//!   replaces it; a copy's source must lie in this repository and exist at its revision. `open-dir` of an absent path
//!   is "Path '%s' not present", `open-file` "File not found".
//! - **Locks at each call** (`tree.c`, `svn_fs_fs__allow_locked_operation`): a deletion, a directory's addition, a copy
//!   and a directory's property change meet every lock at or beneath the path; a file's addition, text and property
//!   change its own lock. Each is A-602's check ([`LockTable::verdict`]) over that one path, so a commit against
//!   another's lock is refused at the first call that meets it, before `close-edit`.
//! - **Texts** (`apply-textdelta`, its chunks, `textdelta-end`, `close-file`; `tree.c` `fs_apply_textdelta`): the
//!   base checksum, when sent, must equal the MD5 of the file's text in the transaction; the chunks are one svndiff
//!   stream, decoded and applied a window at a time as they arrive against that text (the svndiff codec, A-500), the
//!   new text's MD5 and SHA-1 taken as it is written; `close-file`'s checksum, when sent, must equal the MD5 of the
//!   file's text then (`E200014` otherwise, as `svn_checksum_mismatch_err` writes it).
//! - **Properties**: a change sets or deletes one property of the node's list; the new list is named by the green
//!   ([`Green::name_properties`]) and declared as one replacement of the node's list. First `svn_repos_fs_change_node_prop`'s
//!   checks (`fs-wrap.c` 297-338; A-655): `svn:mergeinfo` must hold no NUL and parse (A-605's parser; the parser's own
//!   words beneath `verify_mergeinfo`'s are owed with A-605's messages), a property `svn:wc:` or `svn:entry:` is never
//!   stored, and an `svn:` value must be UTF-8 without a carriage return, `svn:date` a date as `svn_time_from_cstring`
//!   reads one; a deletion is never refused.
//! - **Who may** (`commit.c` `check_authz`; A-655): each call asks A-606's rules, compiled for the principal
//!   ([`Setup::rules`]), what `svnserve`'s commit editor asks: a deletion a write at and beneath a directory and a write
//!   on its parent, an addition a write on the path and its parent and, for a copy, a read of the source, beneath it for
//!   a directory; `open-file` a read; a file's first change and a directory's a write. An added path holding a control
//!   character is refused first (`svn_repos__validate_new_path`).
//! - **The transaction**: each change is declared as it is checked, on the revision's changed-path rows, one per path,
//!   folded as FSFS folds them (a deletion then an addition is a replacement; a deletion drops the rows beneath it; an
//!   addition then a deletion leaves nothing). Every check reads the transaction as those rows leave it over the index
//!   at the base: a path's own row, else the nearest directory above it whose shape the drive changed (a deletion or a
//!   fresh directory hides it, a copy shows the source's), else the base's node; a node the drive changed, or changed
//!   beneath, has no created revision, as FSFS leaves a mutable node's unset. The drive borrows nothing between
//!   commands: the owner appends other commits to the index while drives run (the conflict case), so each command is
//!   handed the index, and reads at the base do not move. A-592's transaction ([`crate::index::Trial`]), every identity
//!   FSFS gives, is built from the rows once, by the verdict.
//! - **Hooks** (A-661): `open-root` checks its revision, then every revision property the transaction is begun with
//!   (`svn_repos_fs_change_txn_props`, `fs-wrap.c` 344-357, in name order where `svnserve` takes APR's hash order),
//!   then waits for start-commit ([`Step::Hook`], [`Due::StartCommit`]) before its root opens; `close-edit` waits for
//!   pre-commit ([`Due::PreCommit`]) before the verdict, as `svn_repos_fs_commit_txn` runs it before FSFS's merge. The
//!   caller runs the hook, which reads the transaction through [`Drive::pending`], and hands its answer to
//!   [`Drive::resume`]: passed, the command goes on; refused, the hook's errors are the command's failure, under the
//!   early-error rule.
//! - **`close-edit`** runs the verdict once pre-commit passed (A-592's [`verdict`]: FSFS's merge at commit against the
//!   head as it stands then, then the lock table's check with the commit's tokens, its releases decided). An accepted
//!   work, which names the head its verdict judged against and keeps no ephemeral `svn:txn-` property (`fs-wrap.c`
//!   72-89), is handed to the caller ([`Step::Accepted`]), who commits it ([`super::revision`]) and then writes
//!   `svnserve`'s answer ([`write_commit_info`]); a refusal is written.
//! - **The early-error rule** (`editorp.c` 1149-1208): a refused command's failure is written at once, the edit
//!   aborted, and every command after it read and dropped, malformed or not, until `abort-edit` or `success`, which end
//!   the drive without an answer. `abort-edit` while driving is answered `( success ( ) )`. A client's `failure` and
//!   `finish-replay` end the connection.
//!
//! Where this departs from `svnserve`, each for an input no stock client sends: a path that is not UTF-8 is refused
//! ([`DriveRefusal::PathSyntax`]), where FSFS stores any bytes; a copy source whose URL continues the repository's
//! root without a `/` is from a different repository, where `svnserve`'s prefix test reads the rest as a path; FSFS's
//! "already exists" message names its filesystem's directory on disk, and slates names the green
//! ([`Setup::filesystem`]); a file closed with its text delta still open keeps the text it had. The room the work's new
//! texts and property lists may hold is the caller's, derived from its admission, and refused past it.
//!
//! No I/O, no clock (the caller's instant), no randomness, no panic.

use std::collections::BTreeMap;

use aws_lc_rs::digest::{Context, MD5_FOR_LEGACY_USE_ONLY, SHA1_FOR_LEGACY_USE_ONLY};

use super::edit::{CommitRequest, CopiedFrom, EditCommand, EditRefusal, LockTokensRefusal};
use super::{CommitRefusal, check_out_of_date, verdict};
use crate::authz::{Access, Authz, Principal, PrincipalRules, RepositoryPath};
use crate::index::{
  Action, ChangedPath, ContentIdentity, CopySource, Index, IndexRefusal, NodeKind, NodeRevisionId,
  PropertyList, PropertyPairs, Revision, RevisionRecord, Text,
};
use crate::lock::{AprTime, CommitLocks, LockEntry, LockRefusal, LockTable};
use crate::mergeinfo::{Mergeinfo, MergeinfoRefusal};
use crate::ra_svn::{ItemError, Value, write};
use crate::svndiff::{self, Decoded, Decoder, InstructionFault, SvndiffError};

/// The word of a command's success.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_response`.
const SUCCESS: &str = "success";

/// The word of a command's failure.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_failure`.
const FAILURE: &str = "failure";

/// The command that ends a drive after a refusal, and the one a drive's abort is.
/// Format: `editorp.c` 1205-1206.
const ABORT_EDIT: &str = "abort-edit";

/// The root's path.
/// Format: Subversion's fspath of the root.
const ROOT: &str = "/";

/// A path's separator.
/// Format: Subversion's relpaths and fspaths.
const SEPARATOR: char = '/';

/// The segment that names its own directory, which `svn_relpath_canonicalize` drops.
/// Format: `dirent_uri.c` canonicalization.
const CURRENT: &str = ".";

/// The escape of a URL's percent-encoded byte.
/// Format: RFC 3986 §2.1, which `svn_path_uri_decode` reads.
const PERCENT: u8 = b'%';

/// The base of a percent escape's two digits, and of a checksum's.
/// Format: RFC 3986 §2.1; `svn_checksum_parse_hex`.
const HEX: u8 = 16;

/// A percent escape's bytes: `%` and two hexadecimal digits.
/// Format: RFC 3986 §2.1.
const ESCAPE_BYTES: usize = 3;

/// An MD5 digest's bytes, which a checksum's first 32 hexadecimal digits name.
/// Format: RFC 1321 §3.5; `svn_checksum_parse_hex` reads `DIGESTSIZE(svn_checksum_md5)` bytes and ignores the rest.
const MD5_BYTES: usize = 16;

/// The property whose changes FSFS flags as `mergeinfo-mod`.
/// Format: `svn_props.h` `SVN_PROP_MERGEINFO`.
const MERGEINFO: &[u8] = b"svn:mergeinfo";

/// The revision property a commit's log message is.
/// Format: `svn_props.h` `SVN_PROP_REVISION_LOG`; `serve.c` 1526-1534.
const REVISION_LOG: &[u8] = b"svn:log";

/// The revision property the commit's principal is.
/// Format: `svn_props.h` `SVN_PROP_REVISION_AUTHOR`; `serve.c` 1536-1541.
const REVISION_AUTHOR: &[u8] = b"svn:author";

/// `SVN_ERR_FS_GENERAL`: a copy from another repository.
/// Format: the filesystem category's start, 120,000 + 8 × 5,000 = 160,000 (`svn_error_codes.h` 581-582).
const SVN_ERR_FS_GENERAL: u32 = 160_000;
/// Format: `SVN_ERR_FS_CORRUPT`, the filesystem category's start plus 4 (`svn_error_codes.h`).
const SVN_ERR_FS_CORRUPT: u32 = 160_004;

/// `SVN_ERR_FS_PATH_SYNTAX`: a path slates cannot hold.
/// Format: the filesystem category's start plus 5 (`svn_error_codes.h`).
const SVN_ERR_FS_PATH_SYNTAX: u32 = 160_005;

/// `SVN_ERR_FS_NO_SUCH_REVISION`: `open-root` or a copy naming a revision past the youngest.
/// Format: the filesystem category's start plus 6.
const SVN_ERR_FS_NO_SUCH_REVISION: u32 = 160_006;

/// `SVN_ERR_FS_NOT_FOUND`: a path the transaction, or a copy's revision, does not hold.
/// Format: the filesystem category's start plus 13 (`svn_error_codes.h` 633-634).
const SVN_ERR_FS_NOT_FOUND: u32 = 160_013;

/// `SVN_ERR_FS_NOT_DIRECTORY`: `open-dir` of an absent or non-directory path, or `add-dir` copy from a file.
/// Format: the filesystem category's start plus 16 (`svn_error_codes.h` 645-646).
const SVN_ERR_FS_NOT_DIRECTORY: u32 = 160_016;

/// `SVN_ERR_FS_NOT_FILE`: `open-file` of a directory or `add-file` copy from a directory.
/// Format: the filesystem category's start plus 17 (`svn_error_codes.h` 649-650).
const SVN_ERR_FS_NOT_FILE: u32 = 160_017;

/// `SVN_ERR_FS_NOT_MUTABLE`: a mutation attempted after the transaction left `Phase::Driving`.
/// Format: the filesystem category's start plus 19 (`svn_error_codes.h` 673-675).
pub(crate) const SVN_ERR_FS_NOT_MUTABLE: u32 = 160_019;

/// `SVN_ERR_FS_ALREADY_EXISTS`: an add without a copy of a path the transaction holds.
/// Format: the filesystem category's start plus 20 (`svn_error_codes.h` 661-662).
const SVN_ERR_FS_ALREADY_EXISTS: u32 = 160_020;

/// `SVN_ERR_FS_REP_BEING_WRITTEN`: `close-file`, `close-edit`, or duplicate `apply-textdelta`
/// while a file still has an unclosed text delta (`A-947` Round 19 `R18-W1`).
/// Format: the filesystem category's start plus 44 (`svn_error_codes.h`).
const SVN_ERR_FS_REP_BEING_WRITTEN: u32 = 160_044;

/// `SVN_ERR_REPOS_BAD_ARGS`: `close-edit` before `open-root` or forbidden `svn:wc:`/`svn:entry:` prop.
/// Format: the repository category's start, 120,000 + 9 × 5,000 = 165,000, plus 2 (`svn_error_codes.h` 916-917).
pub(crate) const SVN_ERR_REPOS_BAD_ARGS: u32 = 165_002;

/// `SVN_ERR_BAD_CHECKSUM_PARSE`: a checksum that is not 32 hexadecimal digits.
/// Format: the bad-argument category's start, 120,000 + 5,000 = 125,000, plus 12 (`svn_error_codes.h` 219-220).
const SVN_ERR_BAD_CHECKSUM_PARSE: u32 = 125_012;

/// `SVN_ERR_CHECKSUM_MISMATCH`: a base or a resulting text whose MD5 is not the client's.
/// Format: the miscellaneous category's start, 120,000 + 16 × 5,000 = 200,000, plus 14 (`svn_error_codes.h` 1337).
const SVN_ERR_CHECKSUM_MISMATCH: u32 = 200_014;

/// `SVN_ERR_BASE`: the digest library failing, which no input causes.
/// Format: the miscellaneous category's start.
const SVN_ERR_BASE: u32 = 200_000;

/// `SVN_ERR_RA_SVN_UNKNOWN_CMD`: a command no handler has, answered as a command failure.
/// Format: the ra_svn category's start, 120,000 + 18 × 5,000 = 210,000, plus 1.
const SVN_ERR_RA_SVN_UNKNOWN_CMD: u32 = 210_001;

/// `SVN_ERR_RA_NOT_AUTHORIZED`: a commit the principal may not make.
/// Format: the ra category's start, 120,000 + 10 × 5,000 = 170,000, plus 1 (`svn_error_codes.h`).
const SVN_ERR_RA_NOT_AUTHORIZED: u32 = 170_001;

/// `SVN_ERR_RA_NOT_AUTHORIZED`'s own words, which `svnserve` writes for the error it makes without a message
/// (`error_create_and_log(SVN_ERR_RA_NOT_AUTHORIZED, NULL, NULL, b)`, `svn_err_best_message`).
const NOT_AUTHORIZED: &str = "Authorization failed";

/// `SVN_ERR_RA_SVN_REQUEST_SIZE`: a work past its room.
/// Format: the ra_svn category's start plus 9 (`svn_error_codes.h` 1601-1602).
const SVN_ERR_RA_SVN_REQUEST_SIZE: u32 = 210_009;

/// `SVN_ERR_BAD_DATE`: an `svn:date` that is no date.
/// Format: the bad-argument category's start plus 3 (`svn_error_codes.h`).
const SVN_ERR_BAD_DATE: u32 = 125_003;

/// `SVN_ERR_BAD_PROPERTY_VALUE`: an `svn:` property's value refused.
/// Format: the bad-argument category's start plus 5 (`svn_error_codes.h`).
const SVN_ERR_BAD_PROPERTY_VALUE: u32 = 125_005;

/// `SVN_ERR_BAD_PROPERTY_VALUE_EOL`: an `svn:` property's value holding a carriage return.
/// Format: the bad-argument category's start plus 17 (`svn_error_codes.h`).
const SVN_ERR_BAD_PROPERTY_VALUE_EOL: u32 = 125_017;

/// `SVN_ERR_MERGEINFO_PARSE_ERROR`: `svn:mergeinfo` refused at commit.
/// Format: the miscellaneous category's start plus 20 (`svn_error_codes.h`).
const SVN_ERR_MERGEINFO_PARSE_ERROR: u32 = 200_020;

/// `SVN_ERR_AUTHZ_UNREADABLE`: a read the rules deny.
/// Format: the authorization category's start, 120,000 + 20 × 5,000 = 220,000, plus 1 (`svn_error_codes.h`).
const SVN_ERR_AUTHZ_UNREADABLE: u32 = 220_001;

/// `SVN_ERR_AUTHZ_UNWRITABLE`: a write the rules deny.
/// Format: the authorization category's start plus 4 (`svn_error_codes.h`).
const SVN_ERR_AUTHZ_UNWRITABLE: u32 = 220_004;

/// The prefix of Subversion's own properties.
/// Format: `svn_props.h` `SVN_PROP_PREFIX`.
const SVN_PREFIX: &[u8] = b"svn:";

/// The prefix of the working copy's properties, which the repository never stores.
/// Format: `svn_props.h` `SVN_PROP_WC_PREFIX`; `properties.c` `svn_property_kind2`.
const WC_PREFIX: &[u8] = b"svn:wc:";

/// The prefix of the entry properties, which the repository makes and never stores as sent.
/// Format: `svn_props.h` `SVN_PROP_ENTRY_PREFIX`; `properties.c` `svn_property_kind2`.
const ENTRY_PREFIX: &[u8] = b"svn:entry:";

/// The property whose value must be a date.
/// Format: `svn_props.h` `SVN_PROP_REVISION_DATE`; `fs-wrap.c` 250.
const REVISION_DATE: &[u8] = b"svn:date";

/// What begins the name of an ephemeral transaction property, which the client sends with its revision properties
/// and no revision keeps (`svn:txn-user-agent`, `svn:txn-client-compat-version`).
/// Format: `SVN_PROP_TXN_PREFIX`, `SVN_PROP_PREFIX "txn-"` (`svn_props.h` 706).
const TXN_PREFIX: &[u8] = b"svn:txn-";

/// The carriage return an `svn:` property may not hold.
/// Format: `fs-wrap.c` 237, `strchr(value->data, '\r')`.
const CARRIAGE_RETURN: u8 = b'\r';

/// The byte that ends a C string.
/// Format: C's terminator, where `strchr`, `strlen` and `svn_time_from_cstring` stop.
const NUL: u8 = 0;

/// The separator after each number of a date, in order.
/// Format: `time.c` `TIMESTAMP_FORMAT`, `"%04d-%02d-%02dT%02d:%02d:%02d.%06dZ"`, as `svn_time_from_cstring` reads it.
const DATE_SEPARATORS: [u8; 7] = *b"--T::.Z";

/// How many numbers a date has: one before each separator.
const DATE_FIELDS: usize = DATE_SEPARATORS.len();

/// The base `svn__strtoul` reads in.
/// Format: decimal digits (`string.c` `svn__strtoul`).
const DECIMAL: u64 = 10;

/// The year `struct tm`'s years count from.
/// Format: `time.c`, `tm_year -= 1900`.
const TM_YEAR_BASE: i64 = 1900;

/// The days from the 1st of March to the 1st of each month, January first, as APR counts a year from March.
/// Format: APR 1.7.5 `time/unix/time.c` `apr_time_exp_get`'s `dayoffset`.
const DAY_OFFSET: [i64; 12] = [306, 337, 0, 31, 61, 92, 122, 153, 184, 214, 245, 275];

/// The days of a common year.
/// Format: the Gregorian calendar, as `apr_time_exp_get` counts.
const DAYS_PER_YEAR: i64 = 365;

/// The years between leap years.
/// Format: the Gregorian calendar, `year / 4` in `apr_time_exp_get`.
const LEAP_EVERY: i64 = 4;

/// The years of a century, whose first is no leap year unless the fourth.
/// Format: the Gregorian calendar, `year / 100` in `apr_time_exp_get`.
const CENTURY: i64 = 100;

/// The offset that counts 2000's leap day from 1900 in `(year / 100 + 3) / 4`.
/// Format: `apr_time_exp_get`.
const CENTURY_LEAP_OFFSET: i64 = 3;

/// The days from the 1st of March 1900 to the 1st of January 1970.
/// Format: `apr_time_exp_get`, "1 jan 1970 is 25508 days since 1 mar 1900".
const EPOCH_DAYS: i64 = 25_508;

/// The hours of a day.
/// Format: `apr_time_exp_get`.
const HOURS_PER_DAY: i64 = 24;

/// The minutes of an hour and the seconds of a minute.
/// Format: `apr_time_exp_get`.
const SIXTY: i64 = 60;

/// `SVN_ERR_FS_CONFLICT`'s message, as FSFS's merge writes it.
/// Format: `tree.c` `conflict_err`.
const CONFLICT_AT: &str = "Conflict at";

/// What the drive reads from the green beyond the index, and how the green names what the work makes (§4.17.4 item 1:
/// texts and property lists are content, named by their identity).
pub trait Green {
  /// The text held as `identity`, borrowed where the green holds it in one piece, owned where it must copy it; `None`
  /// when the green does not hold it.
  fn text(&self, identity: &ContentIdentity) -> Option<std::borrow::Cow<'_, [u8]>>;

  /// The property list held as `identity`, every property, in any order; `None` when the green does not hold it.
  fn properties(&self, identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>>;

  /// The identity the green names `text` by.
  fn name_text(&self, text: &[u8]) -> ContentIdentity;

  /// The identity the green names a property list by, given sorted by name, each name once.
  fn name_properties(&self, properties: &[(Vec<u8>, Vec<u8>)]) -> ContentIdentity;
}

/// Path authorization rules enforced during a commit drive ([`Setup::rules`]).
///
/// Subversion's `authz` file couples read and write in one [`PrincipalRules`] lattice
/// (`Access::Write` implies read and write). Slates' `SvnPolicy` evaluates `Read`, `Submit`,
/// `Rewrite`, and `Delete` independently: every read requires `Read`, every non-delete write
/// requires `Read` and (`Submit` or `Rewrite`), and every delete requires `Read` and (`Delete`
/// when ruled, else `Submit`).
#[derive(Clone, Debug)]
pub enum CommitRules {
  /// Stock Subversion `authz` file rules where `Access::Write` implies read and write.
  Unified(PrincipalRules),
  /// Independent Slates `SvnPolicy` rule trees (owner default grants `Read` and `Submit`).
  Policy {
    /// Compiled `Read` rules (`Access::Read` = allowed, `Access::None` = denied).
    read: PrincipalRules,
    /// Compiled `Submit` rules (`Access::Read` = allowed, `Access::None` = denied).
    submit: PrincipalRules,
    /// Compiled `Rewrite` rules (`Access::Read` = allowed, `Access::None` = denied).
    rewrite: PrincipalRules,
    /// Compiled `Delete` rules (`Access::Write` = explicit allow, `Access::Read` = unruled
    /// fallback to `submit`, `Access::None` = explicit deny).
    delete: PrincipalRules,
  },
}

impl CommitRules {
  /// Fail-closed rules denying every read, write, and delete.
  pub fn deny_all() -> Self {
    Self::Unified(PrincipalRules::deny_all())
  }

  /// Read-guard rules built from compiled `read` rules alone (used when a caller configures
  /// per-path read rules without explicit write rules, ensuring denied paths are never readable or
  /// writable via delta/checksum oracles).
  pub fn from_read_guard(read: PrincipalRules) -> Self {
    Self::Policy {
      read,
      submit: PrincipalRules::from_read_rules(true, &[]),
      rewrite: PrincipalRules::deny_all(),
      delete: PrincipalRules::from_delete_rules(&[]),
    }
  }

  /// Evaluates `rules` at `path` (recursively when `recursive`).
  fn eval(rules: &PrincipalRules, path: RepositoryPath<'_>, recursive: bool) -> Access {
    if recursive {
      rules.access_beneath(path)
    } else {
      rules.access(path)
    }
  }

  /// Whether the principal may read `path` (and everything beneath it when `recursive`).
  pub fn may_read(&self, path: RepositoryPath<'_>, recursive: bool) -> bool {
    match self {
      Self::Unified(rules) => Self::eval(rules, path, recursive) >= Access::Read,
      Self::Policy { read, .. } => Self::eval(read, path, recursive) >= Access::Read,
    }
  }

  /// Whether the principal may read `path` itself or any descendant beneath `path` (`A-947`
  /// Round-18 `R17-W1`).
  pub fn may_read_any_beneath(&self, path: RepositoryPath<'_>) -> bool {
    match self {
      Self::Unified(rules) => rules.may_read_any_beneath(path),
      Self::Policy { read, .. } => read.may_read_any_beneath(path),
    }
  }

  /// Whether the principal may perform a non-delete write at `path` (recursively when
  /// `recursive`). Under [`Self::Policy`], writing always requires `Read` as well so a
  /// write-only-no-read principal cannot probe denied files via delta/checksum mismatch oracles.
  /// Note that `recursive = true` under [`Self::Policy`] is a conservative O(depth) sufficient
  /// fast-path (`(forall p Submit(p)) || (forall p Rewrite(p))`); [`Drive`] falls back to walking
  /// the actual existing copied subtree via `Index::listing` whenever `recursive = false` holds
  /// and `recursive = true` returns `false` (`A-947` Round 14 `R13-B2`).
  pub fn may_write(&self, path: RepositoryPath<'_>, recursive: bool) -> bool {
    match self {
      Self::Unified(rules) => Self::eval(rules, path, recursive) == Access::Write,
      Self::Policy {
        read,
        submit,
        rewrite,
        ..
      } => {
        Self::eval(read, path, recursive) >= Access::Read
          && (Self::eval(submit, path, recursive) >= Access::Read
            || Self::eval(rewrite, path, recursive) >= Access::Read)
      }
    }
  }

  /// Whether the principal may delete `path` (recursively when `recursive`). Under
  /// [`Self::Policy`], `recursive = true` is a conservative O(depth) sufficient fast-path;
  /// [`Drive`] falls back to walking the actual existing subtree via `Index::listing` whenever
  /// `recursive = false` holds and `recursive = true` returns `false` (`A-947` Round 14 `R13-B2`).
  pub fn may_delete(&self, path: RepositoryPath<'_>, recursive: bool) -> bool {
    match self {
      Self::Unified(rules) => Self::eval(rules, path, recursive) == Access::Write,
      Self::Policy {
        read,
        submit,
        delete,
        ..
      } => {
        if Self::eval(read, path, recursive) < Access::Read {
          return false;
        }
        match Self::eval(delete, path, recursive) {
          Access::Write => true,
          Access::None => false,
          Access::Read => Self::eval(submit, path, recursive) >= Access::Read,
        }
      }
    }
  }

  /// Whether `add` and `delete-entry` must also check write access on the parent directory
  /// (`true` for stock Subversion `authz` files; `false` for Slates `SvnPolicy`, where path rules
  /// govern target paths directly as in `admit_svn_changes`).
  fn checks_parent(&self) -> bool {
    matches!(self, Self::Unified(_))
  }
}

impl From<PrincipalRules> for CommitRules {
  fn from(rules: PrincipalRules) -> Self {
    Self::Unified(rules)
  }
}

/// What operation [`Drive::check_authz`] checks against [`Setup::rules`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckKind {
  /// Read access (copy source, `open-file`).
  Read,
  /// Non-delete write access (`add-dir`, `add-file`, `change-dir-prop`, `apply-textdelta`,
  /// `change-file-prop`, and stock `authz` parent-directory writes).
  Write,
  /// Delete access (`delete-entry` target).
  Delete,
}

/// What a drive runs with: what `commit` brought and the session it came on (`serve.c` `commit` 1470-1556).
#[derive(Clone, Debug)]
pub struct Setup {
  /// The session's path in the repository, canonical (`svnserve`'s `fs_path`): every editor path is joined to it.
  pub base_path: String,
  /// The repository's root URL, canonical and unencoded (never pre-percent-encoded, so
  /// `uri_encode` in `DavCommit::copy` never double-encodes): a copy's source must begin with it
  /// (`commit.c` 346-353).
  pub repository_url: String,
  /// The green's name, which FSFS's "File already exists" message names where FSFS names its directory on disk.
  pub filesystem: String,
  /// The transaction's name (§4.17.4 item 3.1), which FSFS's "File not found" message names.
  pub transaction: String,
  /// The principal, the lock tokens the commit presented with their full paths, and whether it keeps its locks.
  pub locks: CommitLocks,
  /// The owner's instant, at which locks are judged expired or not.
  pub now: AprTime,
  /// How many bytes the work's new texts and property lists may hold, with the deltas being read: the caller's room,
  /// derived from its admission.
  pub room: usize,
  /// The authorization rules the principal meets in this repository (A-606 or live `SvnPolicy`),
  /// compiled; `None` when the repository names no authz file and no policy rules, which `svnserve`
  /// takes as every path allowed (`serve.c` `authz_check_access`).
  pub rules: Option<CommitRules>,
  /// The revision properties the commit records but its date ([`revision_properties`]).
  pub revision_properties: Vec<(Vec<u8>, Vec<u8>)>,
}

/// The session a `commit` arrives on, as the svn:// connection task holds it (A-656): what `svnserve`'s
/// `must_have_access` and commit editor read from its server baton (`serve.c` 571-575, 760-850).
#[derive(Clone, Copy, Debug)]
pub struct Session<'s> {
  /// The session's path in the repository, canonical (`fs_path`).
  pub base_path: &'s str,
  /// The repository's root URL, canonical and decoded.
  pub repository_url: &'s str,
  /// The green's name ([`Setup::filesystem`]).
  pub filesystem: &'s str,
  /// The authenticated principal; `None` for an anonymous session.
  pub user: Option<&'s str>,
  /// What `svnserve.conf` gives an anonymous session (`anon-access`).
  pub anonymous: Access,
  /// What it gives an authenticated one (`auth-access`).
  pub authenticated: Access,
  /// Whether the client could authenticate: a tunnel's user, a password database or SASL (`serve.c` 834-835).
  pub can_authenticate: bool,
  /// The authorization rules and the name they know this repository by (`authz_repos_name`); `None` when the
  /// repository names no authz file.
  pub authz: Option<(&'s Authz, &'s [u8])>,
}

/// What the owner gives a commit as it begins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
  /// The transaction's name (§4.17.4 item 3.1).
  pub transaction: String,
  /// The owner's instant.
  pub now: AprTime,
  /// The room the work's texts and property lists may hold ([`Setup::room`]).
  pub room: usize,
  /// The room the work's metadata (non-`svn:author` revision properties and compact presented lock
  /// tokens) may hold (`A-947` Round-25 `R24-W3`).
  pub meta_room: usize,
  /// Whether the client has just authenticated for this commit ([`Begun::Authenticate`]): then no trivial
  /// authentication request is written (`serve.c` 832-849).
  pub authenticated_now: bool,
}

/// How a `commit` began ([`commit`]).
pub enum Begun {
  /// Its answer is written: hand the drive every item that follows ([`Drive::command`]).
  Driving(Box<Drive>),
  /// The client must authenticate for write first (`serve.c` 832-836), nothing written: run the authentication exchange
  /// (A-599's mechanisms) and call [`commit`] again with the session it proved, [`Start::authenticated_now`] set.
  Authenticate,
  /// Refused and over: its failure written.
  Answered,
  /// Parameters `svnserve` cannot read: the connection ends, nothing written.
  Close,
}

impl std::fmt::Debug for Begun {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(match self {
      Self::Driving(_) => "Driving",
      Self::Authenticate => "Authenticate",
      Self::Answered => "Answered",
      Self::Close => "Close",
    })
  }
}

/// The one entry point for `commit` (A-655; the svn:// connection task, A-656, calls it with the command's
/// parameters, then hands the drive every item that follows): reads them as `serve.c` reads them (A-617 part 2a);
/// decides the principal's access as `must_have_access` does (`serve.c` 807-850): allowed, the trivial authentication
/// request; an anonymous session that could authenticate for write, [`Begun::Authenticate`]; else "Authorization
/// failed"; then the lock tokens (`add_lock_tokens`), then `( success ( ) )`, the drive set up with the principal's
/// compiled rules and the revision properties.
///
/// # Errors
/// [`ItemError`] when an answer cannot be written, which none here can give.
pub fn commit(
  params: &[Value<'_>],
  session: &Session<'_>,
  start: Start,
  out: &mut Vec<u8>,
) -> Result<Begun, ItemError> {
  commit_with_rules(params, session, start, None, out)
}

/// [`commit`] with optional caller-supplied [`CommitRules`] (live `SvnPolicy` rules), taking
/// precedence over `session.authz` when present.
pub(crate) fn commit_with_rules(
  params: &[Value<'_>],
  session: &Session<'_>,
  start: Start,
  policy_rules: Option<CommitRules>,
  out: &mut Vec<u8>,
) -> Result<Begun, ItemError> {
  let Ok(request) = CommitRequest::read(params) else {
    return Ok(Begun::Close);
  };
  let sends_tokens = request
    .rest
    .as_ref()
    .is_some_and(|rest| !rest.lock_tokens.is_empty());
  if may_write(session, None, sends_tokens) {
    if !start.authenticated_now {
      write(&trivial_auth(), out)?;
    }
  } else if session.user.is_none()
    && session.authenticated == Access::Write
    && session.can_authenticate
    && !start.authenticated_now
  {
    return Ok(Begun::Authenticate);
  } else {
    write_failure_words(SVN_ERR_RA_NOT_AUTHORIZED, NOT_AUTHORIZED, out)?;
    return Ok(Begun::Answered);
  }
  let principal = Principal::named(session.user.map(str::as_bytes));
  let rules = policy_rules.or_else(|| {
    session
      .authz
      .map(|(authz, name)| CommitRules::Unified(authz.rules(name, principal)))
  });
  let revprops = revision_properties(&request, session.user);
  let revprop_bytes = revprop_footprint(&revprops);
  let Some(presented) = presented_locks(
    &request,
    session,
    rules.as_ref(),
    (revprop_bytes, start.meta_room),
    out,
  )?
  else {
    return Ok(Begun::Answered);
  };
  let setup = Setup {
    base_path: session.base_path.to_owned(),
    repository_url: session.repository_url.to_owned(),
    filesystem: session.filesystem.to_owned(),
    transaction: start.transaction,
    locks: CommitLocks {
      user: session.user.map(str::to_owned),
      presented: BTreeMap::new(),
      keep: request.keep_locks(),
    },
    now: start.now,
    room: start.room,
    rules,
    revision_properties: revprops,
  };
  let drive = match Drive::try_new_with_presented(setup, presented, start.meta_room) {
    Ok(drive) => drive,
    Err(refusal) => {
      write_failure(&refusal, out)?;
      return Ok(Begun::Answered);
    }
  };
  write(
    &Value::List(vec![Value::Word(SUCCESS), Value::List(Vec::new())]),
    out,
  )?;
  Ok(Begun::Driving(Box::new(drive)))
}

/// Why a command was refused, each written as `svnserve` writes it ([`DriveRefusal::subversion_code`],
/// [`Drive::message`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriveRefusal {
  /// The commit rule's refusals: out of date, no such revision, a conflict at `close-edit`, a lock in the way, or the
  /// index refusing a change (A-592).
  Commit(CommitRefusal),
  /// `open-root` naming a revision past the youngest (`commit.c` 428-431).
  PastHead {
    /// The revision named.
    revision: Revision,
    /// The youngest.
    youngest: Revision,
  },
  /// `open-dir` of a path the transaction does not hold (`commit.c` 550-554), named as the client named it.
  NotPresent {
    /// The path, relative to the session.
    path: String,
  },
  /// A path the transaction does not hold (`SVN_FS__NOT_FOUND`, `svn_fs_util.h` 82-91).
  NotFound {
    /// The full path.
    path: String,
  },
  /// A copy's source absent at its revision (`SVN_FS__NOT_FOUND` on a revision root).
  SourceNotFound {
    /// The source's path.
    path: String,
    /// The source's revision.
    revision: Revision,
  },
  /// A copy's revision past the youngest (`svn_fs_revision_root`).
  SourceRevision {
    /// The revision named.
    revision: Revision,
  },
  /// An add without a copy of a path the transaction holds (`SVN_FS__ALREADY_EXISTS`, `svn_fs_util.h` 98-107).
  AlreadyExists {
    /// The full path.
    path: String,
  },
  /// A copy whose source URL is not in this repository (`commit.c` 346-353).
  ForeignSource {
    /// The URL, decoded.
    url: String,
  },
  /// A base checksum that is not the MD5 of the file's text in the transaction (`tree.c` `fs_apply_textdelta`).
  BaseChecksum {
    /// The full path.
    path: String,
    /// The client's.
    expected: [u8; 16],
    /// The text's.
    actual: [u8; 16],
  },
  /// A resulting text whose MD5 is not `close-file`'s (`commit.c` 679-694).
  ResultChecksum {
    /// The full path.
    path: String,
    /// The client's.
    expected: [u8; 16],
    /// The text's.
    actual: [u8; 16],
  },
  /// A checksum that is not 32 hexadecimal digits (`svn_checksum_parse_hex`, which gives no message).
  ChecksumSyntax,
  /// The text delta refused by the svndiff codec, in `svndiff.c`'s words.
  Delta(SvndiffError),
  /// `close-edit` with no transaction, `open-root` never sent (`commit.c` 811-813).
  NoTransaction,
  /// A command no handler has (`editorp.c` 1127-1132).
  UnknownCommand {
    /// Its name.
    name: String,
  },
  /// The commit's lock tokens are not a list of pairs of strings (`serve.c` `add_lock_tokens` 1360-1409).
  LockTokens(LockTokensRefusal),
  /// A path slates cannot hold: not UTF-8 (module documentation).
  PathSyntax {
    /// The path, lossily.
    path: String,
  },
  /// The work's property lists and its open deltas' unread svndiff past [`Setup::room`].
  Room {
    /// The room.
    room: usize,
  },
  /// The shard has no room for a new text's bytes (§4.17.1 rule 2: refused by the shard's room, never a request's),
  /// answered as the commit step answers it (`repository::svn_commit`'s `Budget`).
  NoRoom {
    /// The bytes the shard could still take.
    available: u64,
  },
  /// The text sink refused a text: its table of held texts at its room, or a text it does not know.
  TextRefused,
  /// The digest library failed, which no input causes.
  DigestFailed,
  /// An added path holding a control character (`path.c` `svn_path_check_valid`).
  ControlCharacter {
    /// The first control character.
    byte: u8,
    /// The path as the client sent it.
    path: Vec<u8>,
  },
  /// A property Subversion keeps for itself, `svn:wc:` or `svn:entry:`, set through the repository (`fs-wrap.c` 213).
  NotRegular {
    /// Its name.
    name: String,
  },
  /// An `svn:` property's value that is not UTF-8 (`fs-wrap.c` 227).
  NotUtf8 {
    /// Its name.
    name: String,
  },
  /// An `svn:` property's value holding a carriage return (`fs-wrap.c` 237), two errors on the wire.
  NonLf {
    /// Its name.
    name: String,
  },
  /// An `svn:date` that is no date (`fs-wrap.c` 250-259), two errors on the wire.
  BadDate,
  /// `svn:mergeinfo` holding a NUL (`fs-wrap.c` `verify_mergeinfo` 311).
  MergeinfoTerminator {
    /// The node's path.
    path: String,
  },
  /// `svn:mergeinfo` that does not parse (`fs-wrap.c` `verify_mergeinfo` 317-322); the parser's own words, beneath
  /// these, are owed with A-605's messages.
  MergeinfoInvalid {
    /// The node's path.
    path: String,
    /// Why A-605's parser refused it.
    refusal: MergeinfoRefusal,
  },
  /// A write the authorization rules deny (`commit.c` `check_authz`).
  Unwritable,
  /// A read the authorization rules deny (`commit.c` `check_authz`).
  Unreadable,
  /// A file operation (`open-file`, `add-file` copy) targeting a non-file node (`SVN_ERR_FS_NOT_FILE`).
  NotFile {
    /// Its repository path.
    path: String,
  },
  /// A directory operation (`open-dir`, `add-dir` copy) targeting a non-directory node (`SVN_ERR_FS_NOT_DIRECTORY`).
  NotDirectory {
    /// Its repository path.
    path: String,
  },
  /// A text delta's base the green answered no bytes of even once its owner was asked to bring it back ([`Due::Text`]),
  /// as FSFS answers a representation it cannot read (`SVN_ERR_FS_CORRUPT`).
  BaseUnavailable {
    /// The base's identity.
    identity: ContentIdentity,
  },
  /// A mutation attempted while the drive is paused in a hook/wait or already ended
  /// (`SVN_ERR_FS_NOT_MUTABLE`).
  NotMutable,
  /// `close-file`, `close-edit`, or a duplicate `apply-textdelta` while a text delta on `path` is
  /// still open without `textdelta-end` (`SVN_ERR_FS_REP_BEING_WRITTEN`, `A-947` Round 19 `R18-W1`).
  OpenDelta {
    /// Its repository path.
    path: String,
  },
}

impl DriveRefusal {
  /// The number of the Subversion error this refusal is answered with.
  pub fn subversion_code(&self) -> u32 {
    match self {
      Self::Commit(refusal) => refusal.subversion_code(),
      Self::PastHead { .. } | Self::SourceRevision { .. } => SVN_ERR_FS_NO_SUCH_REVISION,
      Self::NotPresent { .. } | Self::NotDirectory { .. } => SVN_ERR_FS_NOT_DIRECTORY,
      Self::NotFile { .. } => SVN_ERR_FS_NOT_FILE,
      Self::NotFound { .. } | Self::SourceNotFound { .. } => SVN_ERR_FS_NOT_FOUND,
      Self::AlreadyExists { .. } => SVN_ERR_FS_ALREADY_EXISTS,
      Self::ForeignSource { .. } => SVN_ERR_FS_GENERAL,
      Self::BaseChecksum { .. } | Self::ResultChecksum { .. } => SVN_ERR_CHECKSUM_MISMATCH,
      Self::ChecksumSyntax => SVN_ERR_BAD_CHECKSUM_PARSE,
      Self::Delta(refusal) => refusal.subversion_code(),
      Self::NoTransaction => SVN_ERR_REPOS_BAD_ARGS,
      Self::UnknownCommand { .. } => SVN_ERR_RA_SVN_UNKNOWN_CMD,
      Self::LockTokens(refusal) => refusal.subversion_code(),
      Self::PathSyntax { .. } => SVN_ERR_FS_PATH_SYNTAX,
      Self::Room { .. } => SVN_ERR_RA_SVN_REQUEST_SIZE,
      Self::NoRoom { .. } | Self::TextRefused => SVN_ERR_FS_GENERAL,
      Self::DigestFailed => SVN_ERR_BASE,
      Self::ControlCharacter { .. } => SVN_ERR_FS_PATH_SYNTAX,
      Self::NotRegular { .. } => SVN_ERR_REPOS_BAD_ARGS,
      Self::NotUtf8 { .. } | Self::NonLf { .. } | Self::BadDate => SVN_ERR_BAD_PROPERTY_VALUE,
      Self::MergeinfoTerminator { .. } | Self::MergeinfoInvalid { .. } => {
        SVN_ERR_MERGEINFO_PARSE_ERROR
      }
      Self::Unwritable => SVN_ERR_AUTHZ_UNWRITABLE,
      Self::Unreadable => SVN_ERR_AUTHZ_UNREADABLE,
      Self::BaseUnavailable { .. } => SVN_ERR_FS_CORRUPT,
      Self::NotMutable => SVN_ERR_FS_NOT_MUTABLE,
      Self::OpenDelta { .. } => SVN_ERR_FS_REP_BEING_WRITTEN,
    }
  }
}

impl From<CommitRefusal> for DriveRefusal {
  fn from(refusal: CommitRefusal) -> Self {
    Self::Commit(refusal)
  }
}

impl From<IndexRefusal> for DriveRefusal {
  fn from(refusal: IndexRefusal) -> Self {
    Self::Commit(CommitRefusal::Index(refusal))
  }
}

impl From<LockRefusal> for DriveRefusal {
  fn from(refusal: LockRefusal) -> Self {
    Self::Commit(CommitRefusal::Locked(refusal))
  }
}

impl From<SvndiffError> for DriveRefusal {
  fn from(refusal: SvndiffError) -> Self {
    Self::Delta(refusal)
  }
}

/// What a command's handling stopped at.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stop {
  /// A command failure, written, the edit aborted.
  Refused(DriveRefusal),
  /// An error outside a command error: the connection ends (`editorp.c` 1110, 1175).
  Close,
}

impl From<DriveRefusal> for Stop {
  fn from(refusal: DriveRefusal) -> Self {
    Self::Refused(refusal)
  }
}

impl From<CommitRefusal> for Stop {
  fn from(refusal: CommitRefusal) -> Self {
    Self::Refused(refusal.into())
  }
}

impl From<IndexRefusal> for Stop {
  fn from(refusal: IndexRefusal) -> Self {
    Self::Refused(refusal.into())
  }
}

impl From<LockRefusal> for Stop {
  fn from(refusal: LockRefusal) -> Self {
    Self::Refused(refusal.into())
  }
}

impl From<SvndiffError> for Stop {
  fn from(refusal: SvndiffError) -> Self {
    Self::Refused(refusal.into())
  }
}

/// What one command a caller made itself came to ([`Drive::edit`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Edited {
  /// Taken; the drive goes on.
  Taken,
  /// `abort-edit` taken: the drive is over.
  Aborted,
  /// `close-edit`'s verdict accepted the work: the caller commits it.
  Accepted(Box<Work>),
  /// A hook is due: answer it with [`Drive::resume_edit`].
  Hook(Due),
  /// Refused, with `svnserve`'s errors, outermost first: the drive is over.
  Refused(Vec<(u32, String)>),
  /// The drive was over already, or the command could not be read: nothing more is taken.
  Closed,
}

/// What the drive made of one item.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
  /// The command was taken; nothing is written.
  Taken,
  /// The command was refused: its failure is written, and the drive reads and drops every item until `abort-edit`.
  Refused,
  /// An item read and dropped after a refusal.
  Dropped,
  /// The drive ended: at `abort-edit` while driving, its `( success ( ) )` written; or after a refusal, at `abort-edit`
  /// or `success`, nothing written.
  Ended,
  /// `close-edit` accepted the work. Nothing is written: the caller commits it, then writes the answer
  /// ([`write_commit_info`]).
  Accepted(Box<Work>),
  /// The command waits for a hook `svnserve` runs inside it (A-661): run it, then hand its answer to
  /// [`Drive::resume`] before any other item. Nothing is written.
  Hook(Due),
  /// An item `svnserve` refuses outside a command error: the connection ends, nothing written.
  Close,
}

/// A hook a command waits for, where `svnserve` runs it (A-661; the hook glue runs it and [`Drive::resume`] takes its
/// answer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Due {
  /// start-commit, which `open-root` runs once its revision is checked, as the transaction is made on the youngest
  /// revision (`commit.c` `open_root` 437-441, `fs-wrap.c` `svn_repos_fs_begin_txn_for_commit2` 151-178, the
  /// revision properties checked first).
  StartCommit {
    /// The transaction's name.
    transaction: String,
  },
  /// pre-commit, which `close-edit` runs before FSFS's merge and its lock check (`commit.c` `close_edit` 816,
  /// `fs-wrap.c` `svn_repos_fs_commit_txn` 69-71): the verdict judges the work against the head as it stands once the
  /// hook passed.
  PreCommit {
    /// The transaction's name.
    transaction: String,
  },
  /// A text delta's base the green holds no bytes of now (A-760 (b) 4d: a landed text's windows are let go once its
  /// changeset is durable, main's ruling (B)): its owner brings it back whole from the node's store and resumes the
  /// drive, which takes the `textdelta-chunk` that met it again ([`Drive::resume`]); a resume that refuses, or a base
  /// still missing after it, refuses the commit naming it. No `svnserve` waits here: FSFS reads every base from disk.
  Text {
    /// The base's identity.
    identity: ContentIdentity,
  },
}

/// What a hook reads of the transaction its command waits on ([`Drive::pending`], A-661): what FSFS's read-only view of
/// a transaction (`svnlook -t`'s, owed) is built over.
#[derive(Clone, Copy, Debug)]
pub struct Pending<'drive> {
  /// The transaction's name.
  pub transaction: &'drive str,
  /// The revision it was begun on: the youngest at `open-root`.
  pub base: Revision,
  /// The revision properties it was begun with, the client's ephemeral `svn:txn-` ones among them, each name once in
  /// name order.
  pub revision_properties: &'drive [(Vec<u8>, Vec<u8>)],
  /// Its changed-path rows so far, by path.
  pub rows: &'drive BTreeMap<String, ChangedPath>,
  /// The texts it made, by identity: their bytes are the caller's sink's ([`TextSink`]).
  pub texts: &'drive std::collections::BTreeSet<ContentIdentity>,
  /// The property lists it made, by identity, each sorted by name.
  pub property_lists: &'drive BTreeMap<ContentIdentity, PropertyPairs>,
  /// The session's path in the repository, which the client's paths are relative to.
  pub base_path: &'drive str,
  /// The lock tokens the commit presented, by full path.
  pub presented: &'drive BTreeMap<String, String>,
  /// Whether the commit keeps its presented locks (`keep-locks` / `X-SVN-Options: keep-locks`)
  /// rather than releasing them on accept (`A-947` Round 17 `R16-B2`).
  pub keep_locks: bool,
}

/// Whether `path` equals `ancestor` or lies strictly beneath `ancestor` as a directory child;
/// requires canonical `/`-prefixed repository paths and performs zero allocations.
fn path_at_or_beneath(path: &str, ancestor: &str) -> bool {
  if !path.starts_with('/') || !ancestor.starts_with('/') {
    return false;
  }
  if path == ancestor || ancestor == "/" {
    return true;
  }
  path
    .strip_prefix(ancestor)
    .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `path` (canonical `/`-prefixed repository path) is deleted or replaced by any entry in
/// `changes` — either directly or beneath a deleted/replaced ancestor directory (`A-947` Round 17
/// `R16-B2`).
pub fn path_deleted_or_replaced<'a>(
  path: &str,
  changes: impl IntoIterator<Item = &'a ChangedPath>,
) -> bool {
  changes.into_iter().any(|change| {
    matches!(change.action, Action::Delete | Action::Replace)
      && path_at_or_beneath(path, &change.path)
  })
}

impl Pending<'_> {
  /// The lock tokens the commit presented as pre-commit reads them (`hooks.c` `lock_token_content`; A-730): each path
  /// as the client gave it, relative to the commit's base (`serve.c` `add_lock_tokens` hands the filesystem the path as
  /// sent), with its token, in path order.
  pub fn lock_tokens(&self) -> Vec<(String, String)> {
    let base = self.base_path.trim_end_matches('/');
    let base_key = if base.is_empty() { ROOT } else { base };
    self
      .presented
      .iter()
      .map(|(key, token)| {
        let relative = if key.starts_with(SEPARATOR) {
          compact_lock_key(base_key, key).trim_start_matches(SEPARATOR)
        } else {
          key.as_str()
        };
        (relative.to_owned(), token.clone())
      })
      .collect()
  }
}

/// Expands a compact presented-lock `key` against `base_path` into canonical `/`-prefixed
/// repository path form inside `out` (reusing `out`'s buffer to avoid `base_path × N` cloning,
/// `A-947` Round-25 `R24-W3`).
pub fn full_lock_path_into(base_path: &str, key: &str, out: &mut String) {
  out.clear();
  if key.starts_with(SEPARATOR) {
    out.push_str(key);
  } else if key.is_empty() {
    out.push_str(base_path);
  } else if base_path == ROOT {
    out.push(SEPARATOR);
    out.push_str(key);
  } else {
    out.push_str(base_path);
    out.push(SEPARATOR);
    out.push_str(key);
  }
}

/// An accepted work: what the caller commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Work {
  /// The youngest revision its verdict judged it against: it commits as the revision after, and only while this is
  /// still the youngest (FSFS makes the head it merged the transaction's base, `tree.c` 2291, and its commit refuses
  /// a base no longer the youngest, `transaction.c` 3784-3786).
  pub head: Revision,
  /// The revision's record: the transaction's name and its changed-path rows.
  pub record: RevisionRecord,
  /// The lock entries the verdict decided, the presented locks released among them.
  pub lock_entries: Vec<LockEntry>,
  /// The revision's properties but its date: the client's, or `svn:log` alone, and `svn:author` the principal's
  /// (`serve.c` 1526-1541), each name once in name order; the ephemeral `svn:txn-` properties the client sent are
  /// dropped once pre-commit passed, as `svn_repos_fs_commit_txn` drops them before it commits (`fs-wrap.c` 72-89).
  pub revision_properties: Vec<(Vec<u8>, Vec<u8>)>,
  /// The texts the work made, by identity: sealed in the caller's sink ([`TextSink`]), which holds their bytes.
  pub texts: std::collections::BTreeSet<ContentIdentity>,
  /// The property lists the work made, by identity, each sorted by name.
  pub property_lists: BTreeMap<ContentIdentity, PropertyPairs>,
  /// The commit's locks: who commits, the tokens it presented and whether it keeps them, which the owner's step judges
  /// the work again with where its verdict's facts moved (A-655 part 2b; A-698).
  pub locks: CommitLocks,
}

/// Where the drive is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
  /// Taking commands.
  Driving,
  /// A command waiting for its hook's answer ([`Drive::resume`]).
  Waiting(Pause),
  /// After a refusal: reading and dropping until `abort-edit` or `success`.
  Dropping,
  /// Ended.
  Done,
}

/// The command a hook paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pause {
  /// `open-root`, for start-commit.
  OpenRoot,
  /// `close-edit`, for pre-commit.
  CloseEdit,
  /// A `textdelta-chunk` whose base was brought back ([`Due::Text`]): the chunk kept, taken again.
  Chunk,
}

/// The command `due` pauses.
fn pause_of(due: &Due) -> Pause {
  match due {
    Due::StartCommit { .. } => Pause::OpenRoot,
    Due::PreCommit { .. } => Pause::CloseEdit,
    Due::Text { .. } => Pause::Chunk,
  }
}

/// What `open-root` makes once start-commit passed: the root directory's token, and the revision the client holds it
/// at.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingRoot {
  /// The root's token.
  token: Vec<u8>,
  /// The revision the client holds the root at, when it said.
  revision: Option<Revision>,
}

/// A directory token's directory (`commit.c` `struct dir_baton`).
#[derive(Clone, Debug)]
struct Directory {
  /// Its full path.
  path: String,
  /// Whether this drive copied it, or a directory above it.
  copied: bool,
  /// The revision the client holds it at, when it said.
  base: Option<Revision>,
  /// Whether its first property change was checked (`checked_write`): from the start for one the drive added.
  checked: bool,
}

/// A text delta being read (`editorp.c`'s `dstream`).
struct Delta {
  /// The svndiff reader.
  decoder: Decoder,
  /// The bytes received and not yet read.
  pending: Vec<u8>,
  /// The text it applies to: its identity, or `None` for an empty one.
  source: Option<ContentIdentity>,
  /// The new text in the caller's sink, a window appended as each is applied.
  staged: StagedText,
  /// The new text's bytes so far.
  size: u64,
  /// The window being made, its room reused.
  window: Vec<u8>,
  /// Its MD5 and SHA-1, taken as it is written.
  digests: Digests,
  /// Its identity (BLAKE3, the records' rule), taken as it is written.
  namer: blake3::Hasher,
}

/// A file token's file (`commit.c` `struct file_baton`).
struct File {
  /// Its full path.
  path: String,
  /// Its text delta, while one is open.
  delta: Option<Box<Delta>>,
  /// Whether its write was checked (`checked_write`): from the start for one the drive added.
  checked: bool,
}

/// What a token names.
enum Baton {
  /// A directory.
  Directory(Directory),
  /// A file.
  File(File),
}

/// A running MD5 and SHA-1, through aws-lc-rs (the workspace's one cryptographic library).
struct Digests {
  md5: Context,
  sha1: Context,
}

impl Digests {
  /// Fresh digests.
  fn new() -> Result<Self, DriveRefusal> {
    Ok(Self {
      md5: Context::try_new(&MD5_FOR_LEGACY_USE_ONLY).map_err(|_| DriveRefusal::DigestFailed)?,
      sha1: Context::try_new(&SHA1_FOR_LEGACY_USE_ONLY).map_err(|_| DriveRefusal::DigestFailed)?,
    })
  }

  /// Takes `bytes` in.
  fn update(&mut self, bytes: &[u8]) -> Result<(), DriveRefusal> {
    self
      .md5
      .try_update(bytes)
      .map_err(|_| DriveRefusal::DigestFailed)?;
    self
      .sha1
      .try_update(bytes)
      .map_err(|_| DriveRefusal::DigestFailed)
  }

  /// The two digests.
  fn finish(self) -> Result<([u8; 16], [u8; 20]), DriveRefusal> {
    let md5 = self
      .md5
      .try_finish()
      .map_err(|_| DriveRefusal::DigestFailed)?;
    let sha1 = self
      .sha1
      .try_finish()
      .map_err(|_| DriveRefusal::DigestFailed)?;
    Ok((
      <[u8; 16]>::try_from(md5.as_ref()).map_err(|_| DriveRefusal::DigestFailed)?,
      <[u8; 20]>::try_from(sha1.as_ref()).map_err(|_| DriveRefusal::DigestFailed)?,
    ))
  }
}

/// `bytes` as a row names its text (A-664's Subversion objects: a revision the server makes of a submitted version):
/// its content identity, its MD5 and SHA-1 as the drive keeps them for a text a client sent, and its length.
///
/// # Errors
/// [`DriveRefusal::DigestFailed`] where the digests cannot be made.
pub fn text_of(bytes: &[u8]) -> Result<Text, DriveRefusal> {
  let mut digests = Digests::new()?;
  digests.update(bytes)?;
  let (md5, sha1) = digests.finish()?;
  Ok(Text {
    identity: *blake3::hash(bytes).as_bytes(),
    md5,
    sha1,
    size: u64::try_from(bytes.len()).map_err(|_| DriveRefusal::DigestFailed)?,
  })
}

/// The MD5 of `bytes`.
fn md5_of(bytes: &[u8]) -> Result<[u8; 16], DriveRefusal> {
  let mut digests = Digests::new()?;
  digests.update(bytes)?;
  Ok(digests.finish()?.0)
}

/// Total byte footprint of all non-`svn:author` revision properties in `properties`.
fn revprop_footprint(properties: &[(Vec<u8>, Vec<u8>)]) -> usize {
  properties
    .iter()
    .filter(|(name, _)| name != REVISION_AUTHOR)
    .fold(0_usize, |sum, (name, value)| {
      sum.saturating_add(name.len()).saturating_add(value.len())
    })
}

/// One-time `base_path` byte charge when `base_path` is non-root and at least one lock is held.
fn base_path_lock_charge(base_path: &str, has_locks: bool) -> usize {
  if has_locks && base_path != ROOT {
    base_path.len()
  } else {
    0
  }
}

/// Compact map key for canonical full repository `path` under `base_path`, never cloning
/// `base_path` into keys beneath a non-root `base_path` (`A-947` Round-25 `R24-W3`).
fn compact_lock_key<'a>(base_path: &str, full: &'a str) -> &'a str {
  if base_path == ROOT {
    return full;
  }
  if full == base_path {
    return "";
  }
  full
    .strip_prefix(base_path)
    .and_then(|rest| rest.strip_prefix(SEPARATOR))
    .unwrap_or(full)
}

/// Whether `path` is already a canonical `/`-prefixed repository path with no empty or `.` segments.
fn is_canonical_lock_path(path: &str) -> bool {
  if path == ROOT {
    return true;
  }
  let Some(rest) = path.strip_prefix(SEPARATOR) else {
    return false;
  };
  !rest.is_empty()
    && rest
      .split(SEPARATOR)
      .all(|seg| !seg.is_empty() && seg != CURRENT)
}

/// Normalizes a DAV lock path into canonical `/`-prefixed form, borrowing when already canonical.
fn canonical_lock_path(path: &str) -> std::borrow::Cow<'_, str> {
  if is_canonical_lock_path(path) {
    std::borrow::Cow::Borrowed(path)
  } else {
    std::borrow::Cow::Owned(joined(ROOT, &relative(path)))
  }
}

/// The lock tokens a commit presents, read as `add_lock_tokens` reads them (`serve.c` 1360-1409):
/// keys are stored compactly relative to `session.base_path` (avoiding `base_path × N` memory
/// amplification), checked for write/delete authorization via one reused full-path buffer, and
/// bounded incrementally against `meta_room` BEFORE inserting (`A-947` Round-25 `R24-W3`).
fn presented_locks(
  request: &CommitRequest<'_, '_>,
  session: &Session<'_>,
  rules: Option<&CommitRules>,
  (initial_revprop_bytes, meta_room): (usize, usize),
  out: &mut Vec<u8>,
) -> Result<Option<BTreeMap<String, String>>, ItemError> {
  let tokens = match request.lock_tokens() {
    Ok(tokens) => tokens,
    Err(refusal) => {
      write_failure(&DriveRefusal::LockTokens(refusal), out)?;
      return Ok(None);
    }
  };
  let mut presented: BTreeMap<String, String> = BTreeMap::new();
  let mut held = initial_revprop_bytes;
  let mut full = String::new();
  for (path, token) in tokens {
    let (Ok(path), Ok(token)) = (std::str::from_utf8(path), std::str::from_utf8(token)) else {
      write_failure(
        &DriveRefusal::LockTokens(LockTokensRefusal::PathNotString),
        out,
      )?;
      return Ok(None);
    };
    let rel = relative(path);
    let key = if session.base_path == ROOT {
      joined(ROOT, &rel)
    } else {
      rel
    };
    full_lock_path_into(session.base_path, &key, &mut full);
    if !lock_path_authorized(session, rules, &full) {
      write_failure_words(SVN_ERR_RA_NOT_AUTHORIZED, NOT_AUTHORIZED, out)?;
      return Ok(None);
    }
    let Some(next) = next_presented_held(
      held,
      session.base_path,
      &presented,
      (&key, token),
      meta_room,
    ) else {
      write_failure(&DriveRefusal::Room { room: meta_room }, out)?;
      return Ok(None);
    };
    held = next;
    presented.insert(key, token.to_owned());
  }
  Ok(Some(presented))
}

/// Whether `session` and `rules` authorize presenting a lock token at full repository path `full`.
fn lock_path_authorized(session: &Session<'_>, rules: Option<&CommitRules>, full: &str) -> bool {
  let policy_ok = rules.is_none_or(|rules| {
    RepositoryPath::new(full.as_bytes())
      .is_ok_and(|at| rules.may_write(at, false) || rules.may_delete(at, false))
  });
  may_write(session, Some(full), true) && policy_ok
}

/// Computes the updated metadata byte footprint after inserting `(key, token)` into `presented`,
/// returning `None` if it would exceed `meta_room`.
fn next_presented_held(
  held: usize,
  base_path: &str,
  presented: &BTreeMap<String, String>,
  (key, token): (&str, &str),
  meta_room: usize,
) -> Option<usize> {
  let base_add = if presented.is_empty() {
    base_path_lock_charge(base_path, true)
  } else {
    0
  };
  let prev = presented
    .get(key)
    .map_or(0, |old| key.len().saturating_add(old.len()));
  let next_entry = key.len().saturating_add(token.len());
  let candidate = held
    .saturating_sub(prev)
    .saturating_add(next_entry)
    .saturating_add(base_add);
  (candidate <= meta_room).then_some(candidate)
}

/// `lookup_access` for a write (`serve.c` 760-791): the session's level from `svnserve.conf`, then the rules, at
/// `path` or, for none, anywhere in the repository (`svn_repos_authz_check_access` with no path), then a name when
/// one is needed.
pub(crate) fn may_write(session: &Session<'_>, path: Option<&str>, needs_username: bool) -> bool {
  let level = if session.user.is_some() {
    session.authenticated
  } else {
    session.anonymous
  };
  let ruled = session.authz.is_none_or(|(authz, name)| {
    let rules = authz.rules(name, Principal::named(session.user.map(str::as_bytes)));
    let granted = match path {
      None => rules.access_anywhere(),
      Some(path) => {
        RepositoryPath::new(path.as_bytes()).map_or(Access::None, |at| rules.access(at))
      }
    };
    granted == Access::Write
  });
  level == Access::Write && ruled && (!needs_username || session.user.is_some())
}

/// The revision properties a commit records but its date (`serve.c` 1526-1541): the client's, or its log message
/// alone when it sent none; `svn:author` always the principal, never the client's word, and absent for none.
pub fn revision_properties(
  request: &CommitRequest<'_, '_>,
  user: Option<&str>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
  let mut properties: BTreeMap<Vec<u8>, Vec<u8>> = match request
    .rest
    .as_ref()
    .and_then(|rest| rest.revision_properties.as_ref())
  {
    Some(sent) => sent
      .iter()
      .map(|(name, value)| (name.to_vec(), value.to_vec()))
      .collect(),
    None => BTreeMap::from([(REVISION_LOG.to_vec(), request.log_message.to_vec())]),
  };
  properties.remove(REVISION_AUTHOR);
  if let Some(user) = user {
    properties.insert(REVISION_AUTHOR.to_vec(), user.as_bytes().to_vec());
  }
  properties.into_iter().collect()
}

/// Writes `svnserve`'s answer to an accepted commit once the caller committed it (`editorp.c` 905, `serve.c`
/// 1562-1576): `close-edit`'s `( success ( ) )`, the trivial authentication request, then the new revision, its date,
/// its author and post-commit's words if its hook failed.
///
/// # Errors
/// [`ItemError`] when an answer cannot be written, which none here can give.
pub fn write_commit_info(
  revision: Revision,
  date: &str,
  author: Option<&str>,
  post_commit_error: Option<&str>,
  out: &mut Vec<u8>,
) -> Result<(), ItemError> {
  write(
    &Value::List(vec![Value::Word(SUCCESS), Value::List(Vec::new())]),
    out,
  )?;
  write(&trivial_auth(), out)?;
  write(
    &Value::List(vec![
      Value::Number(revision),
      optional_string(Some(date)),
      optional_string(author),
      optional_string(post_commit_error),
    ]),
    out,
  )
}

/// An optional C string as `"(?c)"` writes it: a list of it, or an empty list.
fn optional_string(text: Option<&str>) -> Value<'_> {
  Value::List(
    text
      .map(|text| Value::String(text.as_bytes()))
      .into_iter()
      .collect(),
  )
}

/// `trivial_auth_request`: `( success ( ( ) 0: ) )`.
fn trivial_auth() -> Value<'static> {
  Value::List(vec![
    Value::Word(SUCCESS),
    Value::List(vec![Value::List(Vec::new()), Value::String(b"")]),
  ])
}

/// Writes a refusal that needs nothing of a drive's, before the drive begins.
fn write_failure(refusal: &DriveRefusal, out: &mut Vec<u8>) -> Result<(), ItemError> {
  write_failure_words(refusal.subversion_code(), &default_message(refusal), out)
}

/// The words of the commit rule's refusals for a commit by `user` (`commit.c` 164-198; `tree.c` `conflict_err`;
/// `lock.c` `verify_lock` 605-630): what the drive writes at `close-edit`, and what the owner's step writes for a work
/// it judged again where its verdict's facts moved (A-655 part 2b; [`super::revision::StepRefusal::Verdict`]).
pub fn commit_words(refusal: &CommitRefusal, user: Option<&str>) -> String {
  match refusal {
    CommitRefusal::OutOfDate { path, kind } => match kind {
      Some(NodeKind::Directory) => format!("Directory '{path}' is out of date"),
      Some(NodeKind::File) => format!("File '{path}' is out of date"),
      None => format!("'{path}' is out of date"),
    },
    CommitRefusal::RevisionPastBase { revision } => format!("No such revision {revision}"),
    CommitRefusal::Conflict { path, .. } => format!("{CONFLICT_AT} '{path}'"),
    CommitRefusal::Locked(refusal) => lock_words(refusal, user),
    CommitRefusal::Index(refusal) => index_refusal_message(refusal),
  }
}

/// Exhaustive Subversion-style prose for an [`IndexRefusal`], shared across `ra_svn`, commit step,
/// and DAV error formatting so no raw Rust `Debug` representation leaks onto the wire (`A-947`
/// Round 15 `R14-B3`).
pub(crate) fn index_refusal_message(refusal: &IndexRefusal) -> String {
  match refusal {
    IndexRefusal::PathSyntax { path } => format!("Invalid filesystem path syntax: '{path}'"),
    IndexRefusal::NoSuchRevision { revision } => format!("No such revision {revision}"),
    IndexRefusal::NotFound { path, revision } => {
      format!("File not found: revision {revision}, path '{path}'")
    }
    IndexRefusal::UnknownNodeRevision => String::from("No such node-revision"),
    IndexRefusal::AlreadyExists { path } => format!("File already exists: path '{path}'"),
    IndexRefusal::NotDirectory { path } => format!("'{path}' is not a directory"),
    IndexRefusal::DirectoryText { path } => format!("'{path}' is not a file"),
    IndexRefusal::RootChange => String::from("Root directory cannot be modified"),
    IndexRefusal::OutOfDate { planned, .. } => {
      format!("Transaction out of date at revision {planned}")
    }
    IndexRefusal::Room { .. } => String::from("Repository index capacity exceeded"),
    IndexRefusal::KindMismatch { path } => format!("Unexpected node kind at path '{path}'"),
    IndexRefusal::Duplicate { .. }
    | IndexRefusal::Malformed { .. }
    | IndexRefusal::TransactionName { .. }
    | IndexRefusal::Corrupt => String::from("Filesystem is corrupt"),
  }
}

/// FSFS's words for a lock in the way of a commit by `user` (`lock.c` `verify_lock` 605-630).
pub(crate) fn lock_words(refusal: &LockRefusal, user: Option<&str>) -> String {
  match refusal {
    LockRefusal::NoUser { path: Some(path) } => {
      format!("Cannot verify lock on path '{path}'; no username available")
    }
    LockRefusal::NoUser { path: None } => String::from("Cannot verify lock; no username available"),
    LockRefusal::OwnerMismatch { path, owner } => format!(
      "User '{}' does not own lock on path '{path}' (currently locked by '{owner}')",
      user.unwrap_or_default()
    ),
    LockRefusal::TokenNotPresented { path } => {
      format!("Cannot verify lock on path '{path}'; no matching lock-token available")
    }
    other => crate::dav::locking::lock_error_message(other, "")
      .unwrap_or_else(|| String::from("Lock verification failed")),
  }
}

/// The words of a refusal that needs nothing of the drive's (`serve.c` `add_lock_tokens` 1374-1395).
/// Canonical parent directory of absolute repository path `path` (`"/"` for `"/"` and direct
/// children of `"/"`, `A-947` Round 19 `R18-N1`).
fn parent_of(path: &str) -> &str {
  match path.rfind('/') {
    Some(0) | None => "/",
    Some(at) => path.get(..at).unwrap_or("/"),
  }
}

fn default_message(refusal: &DriveRefusal) -> String {
  match refusal {
    DriveRefusal::LockTokens(LockTokensRefusal::NotListOfLists) => {
      "Lock tokens aren't a list of lists".to_owned()
    }
    DriveRefusal::LockTokens(LockTokensRefusal::TokenNotString | LockTokensRefusal::ShortPair) => {
      "Lock token isn't a string".to_owned()
    }
    DriveRefusal::LockTokens(_) => "Lock path isn't a string".to_owned(),
    DriveRefusal::Room { .. } => "The client request size exceeds the configured limit".to_owned(),
    other => format!("{other:?}"),
  }
}

/// A relpath as `svn_relpath_canonicalize` leaves it: no empty or `.` segment.
fn relative(path: &str) -> String {
  path
    .split(SEPARATOR)
    .filter(|segment| !segment.is_empty() && *segment != CURRENT)
    .collect::<Vec<_>>()
    .join("/")
}

/// `relative` joined to `base` (`svn_fspath__join`).
fn joined(base: &str, relative: &str) -> String {
  if relative.is_empty() {
    base.to_owned()
  } else if base == ROOT {
    format!("{ROOT}{relative}")
  } else {
    format!("{base}{SEPARATOR}{relative}")
  }
}

/// The value of one hexadecimal digit.
fn hex_digit(byte: u8) -> Option<u8> {
  char::from(byte)
    .to_digit(u32::from(HEX))
    .and_then(|digit| u8::try_from(digit).ok())
}

/// A byte from its two hexadecimal digits.
fn hex_byte(high: u8, low: u8) -> Option<u8> {
  hex_digit(high)?
    .checked_mul(HEX)?
    .checked_add(hex_digit(low)?)
}

/// A URL percent-decoded as `svn_path_uri_decode` decodes it: an escape that is not two hexadecimal digits is kept.
fn uri_decoded(url: &[u8]) -> Vec<u8> {
  let mut decoded = Vec::with_capacity(url.len());
  let mut rest = url;
  while let [byte, after @ ..] = rest {
    let escaped = match rest {
      [PERCENT, high, low, ..] => hex_byte(*high, *low),
      _ => None,
    };
    match escaped {
      Some(value) => {
        decoded.push(value);
        rest = rest.get(ESCAPE_BYTES..).unwrap_or_default();
      }
      None => {
        decoded.push(*byte);
        rest = after;
      }
    }
  }
  decoded
}

/// A checksum read as `svn_checksum_parse_hex` reads an MD5: its first 32 hexadecimal digits, the rest ignored; `None`
/// for the all-zero digest, which Subversion reads as no checksum at all and so matches any text.
fn parsed_md5(checksum: &[u8]) -> Result<Option<[u8; 16]>, DriveRefusal> {
  let mut digest = [0_u8; MD5_BYTES];
  let mut pairs = checksum.chunks(2);
  for byte in &mut digest {
    let Some([high, low]) = pairs.next() else {
      return Err(DriveRefusal::ChecksumSyntax);
    };
    *byte = hex_byte(*high, *low).ok_or(DriveRefusal::ChecksumSyntax)?;
  }
  Ok(digest.iter().any(|byte| *byte != 0).then_some(digest))
}

/// A digest as `svn_checksum_to_cstring_display` writes it: lower-case hexadecimal.
fn displayed(digest: &[u8]) -> String {
  digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `svn_checksum_mismatch_err`'s words after its description (`checksum.c` 688-694).
fn mismatch(description: &str, expected: &[u8], actual: &[u8]) -> String {
  format!(
    "{description}:\n   expected:  {}\n     actual:  {}\n",
    displayed(expected),
    displayed(actual)
  )
}

/// `svndiff.c`'s words for a refused delta (`svndiff.c` 495-539, 658-959; `compress_lz4.c` 117-122;
/// `text_delta.c` 785). Of the three refusals of a version-2 section's length, which the codec reads as one, the
/// last's words are written.
fn delta_message(refusal: SvndiffError) -> String {
  match refusal {
    SvndiffError::InvalidHeader | SvndiffError::VersionNotOffered => {
      "Svndiff has invalid header".to_owned()
    }
    SvndiffError::WindowTooLarge => "Svndiff contains a too-large window".to_owned(),
    SvndiffError::CorruptWindowHeader => "Svndiff contains corrupt window header".to_owned(),
    SvndiffError::BackwardSourceView => "Svndiff has backwards-sliding source views".to_owned(),
    SvndiffError::InvalidInstruction { index, fault } => instruction_message(index, fault),
    SvndiffError::TargetNotFilled => "Delta does not fill the target window".to_owned(),
    SvndiffError::NewDataUnused => "Delta does not contain enough new data".to_owned(),
    SvndiffError::UnexpectedEnd => "Unexpected end of svndiff input".to_owned(),
    SvndiffError::InvalidCompressedData => {
      "Size of uncompressed data does not match stored original length".to_owned()
    }
    SvndiffError::Lz4 => "LZ4 decompression failed".to_owned(),
    SvndiffError::SourceShort => "Delta source ended unexpectedly".to_owned(),
  }
}

/// `svndiff.c`'s words for a refused instruction (495-526).
fn instruction_message(index: usize, fault: InstructionFault) -> String {
  let what = match fault {
    InstructionFault::Undecodable => "insn {} cannot be decoded",
    InstructionFault::ZeroLength => "insn {} has length zero",
    InstructionFault::PastTarget => "insn {} overflows the target view",
    InstructionFault::PastSource => "[src] insn {} overflows the source view",
    InstructionFault::TargetNotBehind => "[tgt] insn {} starts beyond the target view position",
    InstructionFault::PastNewData => "[new] insn {} overflows the new data section",
  };
  format!(
    "Invalid diff stream: {}",
    what.replacen("{}", &index.to_string(), 1)
  )
}

/// A node as the transaction holds it when a command arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct View {
  /// Its kind.
  kind: NodeKind,
  /// Its created revision; `None` once the drive changed it or anything beneath it.
  created: Option<Revision>,
  /// Its text.
  text: Option<Text>,
  /// Its property list.
  properties: PropertyList,
}

impl View {
  /// The view of a node the index holds.
  fn of(node: &crate::index::Node<'_>) -> Self {
    Self {
      kind: node.kind(),
      created: Some(node.created_revision()),
      text: node.text(),
      properties: node.properties(),
    }
  }
}

/// One commit's drive (module documentation).
pub struct Drive {
  /// What it runs with.
  setup: Setup,
  /// Where it is.
  phase: Phase,
  /// Whether `open-root` came and its start-commit passed.
  opened: bool,
  /// What `open-root` makes once its start-commit passes.
  pending_root: Option<PendingRoot>,
  /// The transaction's base: the youngest at `open-root`.
  base: Revision,
  /// The tokens the client named, by their bytes.
  tokens: BTreeMap<Vec<u8>, Baton>,
  /// The changed-path rows, one per path, folded as FSFS folds them.
  rows: BTreeMap<String, ChangedPath>,
  /// The texts the work made, sealed in the caller's sink.
  texts: std::collections::BTreeSet<ContentIdentity>,
  /// The property lists the work made.
  property_lists: BTreeMap<ContentIdentity, PropertyPairs>,
  /// Pending svndiff bytes (`textdelta_chunk`) plus distinct uncommitted node property lists
  /// (`change_file_prop`, `change_dir_prop`), bounded by `self.setup.room` (`A-947` Round-25 `R24-W3`).
  text_held: usize,
  /// Commit-wide metadata bytes: non-`svn:author` revision properties, un-amplified presented lock
  /// tokens (with non-root `base_path` counted once), and DeltaV v1 `checked_out` paths, bounded
  /// by `self.meta_room` (`A-947` Round-25 `R24-W3`).
  meta_held: usize,
  /// Upper bound on [`Self::meta_held`] (`>= self.setup.room`).
  meta_room: usize,
  /// Lock tokens presented by this commit, stored compactly relative to `setup.base_path` without
  /// cloning `base_path` per entry (`A-947` Round-25 `R24-W3`).
  presented_locks: BTreeMap<String, String>,
  /// The kinds of the nodes the drive deleted and then replaced, by path, for a deletion of the replacement.
  replaced: BTreeMap<String, NodeKind>,
  /// The `textdelta-chunk` waiting for its base to be brought back ([`Due::Text`]): the file's token and the chunk,
  /// taken again on [`Drive::resume`].
  paused_chunk: Option<(Vec<u8>, Vec<u8>)>,
  /// The last refusal the drive answered, described for its owner's log ([`Drive::take_refused`]): the client is told
  /// Subversion's words alone.
  refused: Option<String>,
}

impl Drive {
  /// Whether the drive is actively accepting edit commands (`Phase::Driving`), neither paused in
  /// a hook/text-base wait nor closed (`A-947` Round 16 `R15-B2`).
  pub(crate) fn is_driving(&self) -> bool {
    self.phase == Phase::Driving
  }

  /// Whether the drive has permanently ended (`Phase::Dropping | Phase::Done`).
  pub(crate) fn is_closed(&self) -> bool {
    matches!(self.phase, Phase::Dropping | Phase::Done)
  }

  /// Charges or releases the net metadata byte delta `after - before` against `self.meta_room`
  /// atomically, returning [`DriveRefusal::Room`] without changing `self.meta_held` when the
  /// growth exceeds `meta_room` (`A-947` Round-23 `R22-S3`, Round-25 `R24-W3`).
  pub(crate) fn adjust_meta_held(
    &mut self,
    before: usize,
    after: usize,
  ) -> Result<(), DriveRefusal> {
    if let Some(growth) = after.checked_sub(before) {
      let held = self.meta_held.saturating_add(growth);
      if held > self.meta_room {
        return Err(DriveRefusal::Room {
          room: self.meta_room,
        });
      }
      self.meta_held = held;
    } else {
      self.meta_held = self.meta_held.saturating_sub(before.saturating_sub(after));
    }
    Ok(())
  }

  /// Charges `bytes` of per-transaction metadata state against `self.meta_room` (`A-947` Round-23
  /// `R22-S3`, Round-25 `R24-W3`).
  pub(crate) fn charge_meta_held(&mut self, bytes: usize) -> Result<(), DriveRefusal> {
    self.adjust_meta_held(0, bytes)
  }

  /// Raises this drive's commit-wide metadata room (`>= self.setup.room`, preserving `Drive::new`'s
  /// `meta_held > meta_room` first-command refusal invariant, `A-947` Round-25 `R24-W3`, Round-26
  /// `R25-W-N4`).
  pub(crate) fn set_meta_room(&mut self, meta_room: usize) {
    self.meta_room = meta_room.max(self.setup.room);
  }

  /// Net `(before, after)` byte footprint for all distinct non-`svn:author` keys touched by
  /// `changes`.
  fn revprop_delta(&self, changes: &[(Vec<u8>, Option<Vec<u8>>)]) -> (usize, usize) {
    let mut final_sizes: BTreeMap<&[u8], usize> = BTreeMap::new();
    for (name, value) in changes.iter().filter(|(name, _)| name != b"svn:author") {
      let size = value
        .as_ref()
        .map_or(0, |bytes| name.len().saturating_add(bytes.len()));
      final_sizes.insert(name.as_slice(), size);
    }
    let before = self
      .setup
      .revision_properties
      .iter()
      .filter(|(name, _)| final_sizes.contains_key(name.as_slice()))
      .fold(0_usize, |sum, (name, value)| {
        sum.saturating_add(name.len()).saturating_add(value.len())
      });
    let after = final_sizes
      .values()
      .fold(0_usize, |sum, &size| sum.saturating_add(size));
    (before, after)
  }

  /// Applies revision-property `changes` (`Some(value)` sets, `None` removes) in slice order on
  /// the transaction, keeping `svn:author` as the principal's (`serve.c` 1526-1541;
  /// `svn_repos_fs_change_txn_prop` on DeltaV v1's working-baseline PROPPATCH). Rejects calls
  /// outside `Phase::Driving` (`DriveRefusal::NotMutable`), validates every property via
  /// `validate_prop`, and charges net byte growth against `meta_room` atomically before mutating
  /// (`A-947` Round 16 `R15-B2`, Round 17 `R16-S4`, Round 23 `R22-S3`, Round 26 `R25-W-N4`).
  ///
  /// # Errors
  /// [`DriveRefusal::NotMutable`] when paused in a hook/wait or closed; [`DriveRefusal::Room`]
  /// when net property growth exceeds `meta_room`; [`validate_prop`]'s typed property refusal
  /// (`NotRegular`, `NotUtf8`, `NonLf`, `BadDate`) on invalid properties.
  pub fn change_revision_properties(
    &mut self,
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
  ) -> Result<(), DriveRefusal> {
    if !self.is_driving() {
      return Err(DriveRefusal::NotMutable);
    }
    for (name, value) in changes {
      validate_prop(name, value.as_deref())?;
    }
    let (before, after) = self.revprop_delta(changes);
    self.adjust_meta_held(before, after)?;
    let properties = &mut self.setup.revision_properties;
    for (name, value) in changes.iter().filter(|(name, _)| name != b"svn:author") {
      match value {
        Some(value) => match properties.iter_mut().find(|(held, _)| held == name) {
          Some((_, held)) => held.clone_from(value),
          None => properties.push((name.clone(), value.clone())),
        },
        None => properties.retain(|(held, _)| held != name),
      }
    }
    Ok(())
  }

  /// Initial metadata bytes held across non-`svn:author` revision properties and compact presented
  /// lock tokens (charging a non-root `base_path` once, `A-947` Round-24 `R23-S2`, Round-25 `R24-W3`).
  fn initial_meta_held(
    base_path: &str,
    revision_properties: &[(Vec<u8>, Vec<u8>)],
    presented_locks: &BTreeMap<String, String>,
  ) -> usize {
    let base_bytes = revprop_footprint(revision_properties).saturating_add(base_path_lock_charge(
      base_path,
      !presented_locks.is_empty(),
    ));
    presented_locks
      .iter()
      .fold(base_bytes, |sum, (key, token)| {
        sum.saturating_add(key.len()).saturating_add(token.len())
      })
  }

  /// Compacts `setup.locks.presented` into relative-to-`base_path` keys without retaining full
  /// `base_path` copies inside `setup.locks.presented`.
  fn drain_compact_locks(setup: &mut Setup) -> BTreeMap<String, String> {
    let raw = std::mem::take(&mut setup.locks.presented);
    let mut compact = BTreeMap::new();
    for (path, token) in raw {
      let key = compact_lock_key(&setup.base_path, &path).to_owned();
      compact.insert(key, token);
    }
    compact
  }

  /// Constructs a drive enforcing `initial_meta_held <= meta_room` immediately (`A-947` Round-25
  /// `R24-W3`), taking pre-compacted `presented_locks`.
  fn try_new_with_presented(
    setup: Setup,
    presented_locks: BTreeMap<String, String>,
    meta_room: usize,
  ) -> Result<Self, DriveRefusal> {
    let meta_held = Self::initial_meta_held(
      &setup.base_path,
      &setup.revision_properties,
      &presented_locks,
    );
    if meta_held > meta_room {
      return Err(DriveRefusal::Room { room: meta_room });
    }
    Ok(Self::from_parts(
      setup,
      presented_locks,
      meta_held,
      meta_room,
    ))
  }

  /// Builds a `Drive` from precomputed parts.
  fn from_parts(
    setup: Setup,
    presented_locks: BTreeMap<String, String>,
    meta_held: usize,
    meta_room: usize,
  ) -> Self {
    Self {
      setup,
      phase: Phase::Driving,
      opened: false,
      pending_root: None,
      base: 0,
      tokens: BTreeMap::new(),
      rows: BTreeMap::new(),
      texts: std::collections::BTreeSet::new(),
      property_lists: BTreeMap::new(),
      text_held: 0,
      meta_held,
      meta_room,
      presented_locks,
      replaced: BTreeMap::new(),
      paused_chunk: None,
      refused: None,
    }
  }

  /// Fallibly constructs a drive with `meta_room == setup.room`, refusing immediately with
  /// [`DriveRefusal::Room`] if initial metadata exceeds `setup.room` (`A-947` Round-25 `R24-W3`).
  ///
  /// # Errors
  /// [`DriveRefusal::Room`] when initial non-`svn:author` revision properties plus compact
  /// presented locks exceed `setup.room`.
  pub fn try_new(setup: Setup) -> Result<Self, DriveRefusal> {
    let meta_room = setup.room;
    Self::try_new_with_meta_room(setup, meta_room)
  }

  /// Fallibly constructs a drive with an explicit `meta_room` (`A-947` Round-25 `R24-W3`).
  ///
  /// # Errors
  /// [`DriveRefusal::Room`] when initial non-`svn:author` revision properties plus compact
  /// presented locks exceed `meta_room`.
  pub fn try_new_with_meta_room(mut setup: Setup, meta_room: usize) -> Result<Self, DriveRefusal> {
    let presented_locks = Self::drain_compact_locks(&mut setup);
    Self::try_new_with_presented(setup, presented_locks, meta_room)
  }

  /// A drive about to read its first editor command (prefers [`Self::try_new`] on all fallible
  /// entry points; any drive constructed here with `meta_held > meta_room` refuses on its first
  /// command in [`Self::run`]).
  pub fn new(mut setup: Setup) -> Self {
    let meta_room = setup.room;
    let presented_locks = Self::drain_compact_locks(&mut setup);
    let meta_held = Self::initial_meta_held(
      &setup.base_path,
      &setup.revision_properties,
      &presented_locks,
    );
    Self::from_parts(setup, presented_locks, meta_held, meta_room)
  }

  /// The last refusal the drive answered, described (its typed cause, or the errors a hook's or its owner's answer
  /// refused with), once: what its owner logs, so no refusal goes unexplained.
  pub fn take_refused(&mut self) -> Option<String> {
    self.refused.take()
  }

  /// Takes one item the client sent during the drive, writing what `svnserve` writes for it. An item handed in while a
  /// hook is due ([`Step::Hook`]) ends the drive ([`Step::Close`]): `svnserve` reads nothing while its hook runs.
  ///
  /// # Errors
  /// [`ItemError`] when an answer cannot be written, which none here can give.
  pub fn command<G: Green + ?Sized>(
    &mut self,
    index: &Index,
    green: &G,
    locks: &LockTable,
    texts: &dyn TextSink,
    item: &Value<'_>,
    out: &mut Vec<u8>,
  ) -> Result<Step, ItemError> {
    match self.phase {
      Phase::Done => return Ok(Step::Close),
      Phase::Waiting(_) => {
        self.phase = Phase::Done;
        return Ok(Step::Close);
      }
      Phase::Dropping => return Ok(self.drop_one(item)),
      Phase::Driving => {}
    }
    let command = match EditCommand::read(item) {
      Ok(command) => command,
      Err(EditRefusal::Malformed(_)) => return Ok(Step::Close),
      Err(EditRefusal::UnknownCommand { name }) => {
        return self.refuse(&DriveRefusal::UnknownCommand { name }, out);
      }
    };
    let world = World {
      index,
      green,
      locks,
      texts,
    };
    let outcome = self.run(&world, &command);
    self.answer(outcome, out)
  }

  /// Takes the answer of the hook the last command waits for (A-661): `Ok` goes on with the command, `open-root`'s
  /// transaction made and the command taken, `close-edit`'s verdict judged against `index` and `locks` as they stand
  /// now; `Err` holds the errors `svnserve` writes for the hook's refusal, outermost first, and refuses the command
  /// with them under the early-error rule (written, then every item dropped until `abort-edit`). Called with no hook
  /// due, the drive ends ([`Step::Close`]).
  ///
  /// # Errors
  /// [`ItemError`] when an answer cannot be written, which none here can give.
  pub fn resume<G: Green + ?Sized>(
    &mut self,
    index: &Index,
    green: &G,
    locks: &LockTable,
    texts: &dyn TextSink,
    answer: Result<(), Vec<(u32, String)>>,
    out: &mut Vec<u8>,
  ) -> Result<Step, ItemError> {
    let Phase::Waiting(pause) = self.phase else {
      self.phase = Phase::Done;
      return Ok(Step::Close);
    };
    self.phase = Phase::Driving;
    if let Err(errors) = answer {
      self.refused = Some(format!("{pause:?} answered {errors:?}"));
      write_failure_errors(&errors, out)?;
      self.phase = Phase::Dropping;
      return Ok(Step::Refused);
    }
    let outcome = self.resumed(
      pause,
      &World {
        index,
        green,
        locks,
        texts,
      },
    );
    self.answer(outcome, out)
  }

  /// Net `(before, after)` metadata byte footprint for all distinct compact lock keys touched by
  /// `entries`, charging a non-root `base_path` once when transitioning from empty to non-empty.
  fn present_locks_delta(&self, entries: &[(&str, &str)]) -> (usize, usize) {
    let mut final_tokens: BTreeMap<&str, &str> = BTreeMap::new();
    for &(key, token) in entries {
      final_tokens.insert(key, token);
    }
    let before_base =
      base_path_lock_charge(&self.setup.base_path, !self.presented_locks.is_empty());
    let after_base = base_path_lock_charge(
      &self.setup.base_path,
      !self.presented_locks.is_empty() || !final_tokens.is_empty(),
    );
    let before = final_tokens.keys().fold(before_base, |sum, key| {
      let old = self
        .presented_locks
        .get(*key)
        .map_or(0, |token| key.len().saturating_add(token.len()));
      sum.saturating_add(old)
    });
    let after = final_tokens.iter().fold(after_base, |sum, (key, token)| {
      sum.saturating_add(key.len()).saturating_add(token.len())
    });
    (before, after)
  }

  /// Atomically validates mutability, live [`Setup::rules`] write/delete authorization, and
  /// `meta_room` byte budget for every `(path, token)` pair BEFORE inserting any token into
  /// `presented_locks` (`A-947` Round-19 `R18-S1`, Round-23 `R22-S3`, Round-25 `R24-W3`).
  ///
  /// # Errors
  /// [`DriveRefusal::NotMutable`] outside `Phase::Driving`, [`DriveRefusal::Room`] when net lock
  /// growth exceeds `meta_room`, or the first path's authz/syntax refusal with zero tokens
  /// recorded.
  pub fn present_locks(&mut self, tokens: &[(String, String)]) -> Result<(), DriveRefusal> {
    if !self.is_driving() {
      return Err(DriveRefusal::NotMutable);
    }
    for (path, _) in tokens {
      self.check_lock_path_authz(path, true)?;
    }
    let compact: Vec<(&str, &str)> = tokens
      .iter()
      .map(|(path, token)| {
        (
          compact_lock_key(&self.setup.base_path, path),
          token.as_str(),
        )
      })
      .collect();
    let (before, after) = self.present_locks_delta(&compact);
    self.adjust_meta_held(before, after)?;
    for (key, token) in compact {
      self
        .presented_locks
        .insert(key.to_owned(), token.to_owned());
    }
    Ok(())
  }

  /// Like [`Self::present_locks`], normalizing DAV paths inline via `Cow<str>` without a redundant
  /// second `Vec<(String, String)>` clone (`A-947` Round-25 `S1`).
  pub(crate) fn present_dav_locks(
    &mut self,
    tokens: &[(String, String)],
  ) -> Result<(), DriveRefusal> {
    if !self.is_driving() {
      return Err(DriveRefusal::NotMutable);
    }
    let normalized: Vec<(std::borrow::Cow<'_, str>, &str)> = tokens
      .iter()
      .map(|(path, token)| (canonical_lock_path(path), token.as_str()))
      .collect();
    for (path, _) in &normalized {
      self.check_lock_path_authz(path, true)?;
    }
    let compact: Vec<(&str, &str)> = normalized
      .iter()
      .map(|(path, token)| (compact_lock_key(&self.setup.base_path, path), *token))
      .collect();
    let (before, after) = self.present_locks_delta(&compact);
    self.adjust_meta_held(before, after)?;
    for (key, token) in compact {
      self
        .presented_locks
        .insert(key.to_owned(), token.to_owned());
    }
    Ok(())
  }

  /// Presents `token` for the repository path `path` while the drive runs (A-681: an HTTP client presents a lock's token
  /// with each request that changes the path, in its `If` header, and every token again in its MERGE's
  /// `S:lock-token-list`), enforcing live [`Setup::rules`] write or delete authorization on `path` before recording
  /// the token (`A-947` Round 15 `R14-B4`).
  pub fn present_lock(&mut self, path: String, token: String) -> Result<(), DriveRefusal> {
    self.present_locks(&[(path, token)])
  }

  /// Whether the commit keeps the locks it presented (`X-SVN-Options: keep-locks`, ra_svn's `keep-locks`), decided
  /// before `close-edit`.
  ///
  /// # Errors
  /// [`DriveRefusal::NotMutable`] when the drive has left `Phase::Driving`.
  pub fn keep_locks(&mut self, keep: bool) -> Result<(), DriveRefusal> {
    if !self.is_driving() {
      return Err(DriveRefusal::NotMutable);
    }
    self.setup.locks.keep = keep;
    Ok(())
  }

  /// Takes one editor command a caller made itself (A-681: the HTTP site's commits, which arrive as requests, not as
  /// ra_svn items), answering what it made typed, with no ra_svn bytes: a refusal comes back as `svnserve`'s errors,
  /// outermost first ([`Drive::errors`]), and ends the drive, as the early-error rule leaves nothing after it.
  pub fn edit<G: Green + ?Sized>(
    &mut self,
    index: &Index,
    green: &G,
    locks: &LockTable,
    texts: &dyn TextSink,
    command: &EditCommand<'_>,
  ) -> Edited {
    if self.phase != Phase::Driving {
      self.phase = Phase::Done;
      return Edited::Closed;
    }
    let world = World {
      index,
      green,
      locks,
      texts,
    };
    let outcome = self.run(&world, command);
    self.edited(outcome)
  }

  /// Takes the answer of the hook the last [`Drive::edit`] waits for, as [`Drive::resume`] takes it, answering typed.
  pub fn resume_edit<G: Green + ?Sized>(
    &mut self,
    index: &Index,
    green: &G,
    locks: &LockTable,
    texts: &dyn TextSink,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Edited {
    let Phase::Waiting(pause) = self.phase else {
      self.phase = Phase::Done;
      return Edited::Closed;
    };
    self.phase = Phase::Driving;
    if let Err(errors) = answer {
      self.refused = Some(format!("{pause:?} answered {errors:?}"));
      self.phase = Phase::Done;
      return Edited::Refused(errors);
    }
    let outcome = self.resumed(
      pause,
      &World {
        index,
        green,
        locks,
        texts,
      },
    );
    self.edited(outcome)
  }

  /// The paused command taken again once its wait was answered `Ok`: `open-root`'s transaction made, `close-edit`'s
  /// verdict judged, or the `textdelta-chunk` whose base was brought back applied (a base still missing refused).
  fn resumed<G: Green + ?Sized>(
    &mut self,
    pause: Pause,
    world: &World<'_, G>,
  ) -> Result<Outcome, Stop> {
    match pause {
      Pause::OpenRoot => self.make_root(),
      Pause::CloseEdit => self.judge(world),
      Pause::Chunk => match self.paused_chunk.take() {
        Some((token, chunk)) => self.textdelta_chunk(world, &token, &chunk, false),
        None => Err(Stop::Close),
      },
    }
  }

  /// What a command's outcome made, typed ([`Drive::edit`]).
  fn edited(&mut self, outcome: Result<Outcome, Stop>) -> Edited {
    match outcome {
      Ok(Outcome::Taken) => Edited::Taken,
      Ok(Outcome::Aborted) => {
        self.phase = Phase::Done;
        Edited::Aborted
      }
      Ok(Outcome::Accepted(work)) => {
        self.phase = Phase::Done;
        Edited::Accepted(work)
      }
      Ok(Outcome::Hook(due)) => {
        self.phase = Phase::Waiting(pause_of(&due));
        Edited::Hook(due)
      }
      Err(Stop::Close) => {
        self.phase = Phase::Done;
        Edited::Closed
      }
      Err(Stop::Refused(refusal)) => {
        self.refused = Some(format!("{refusal:?}"));
        let errors = self.errors(&refusal);
        self.phase = Phase::Done;
        Edited::Refused(errors)
      }
    }
  }

  /// The transaction as a hook reads it while its command waits ([`Step::Hook`]): its name, base, revision properties,
  /// rows, texts and property lists so far.
  pub fn pending(&self) -> Pending<'_> {
    Pending {
      transaction: &self.setup.transaction,
      base: self.base,
      revision_properties: &self.setup.revision_properties,
      rows: &self.rows,
      texts: &self.texts,
      property_lists: &self.property_lists,
      base_path: &self.setup.base_path,
      presented: &self.presented_locks,
      keep_locks: self.setup.locks.keep,
    }
  }

  /// What a command's outcome makes of the drive, and its step.
  fn answer(
    &mut self,
    outcome: Result<Outcome, Stop>,
    out: &mut Vec<u8>,
  ) -> Result<Step, ItemError> {
    match outcome {
      Ok(Outcome::Taken) => Ok(Step::Taken),
      Ok(Outcome::Aborted) => {
        self.phase = Phase::Done;
        write(
          &Value::List(vec![Value::Word(SUCCESS), Value::List(Vec::new())]),
          out,
        )?;
        Ok(Step::Ended)
      }
      Ok(Outcome::Accepted(work)) => {
        self.phase = Phase::Done;
        Ok(Step::Accepted(work))
      }
      Ok(Outcome::Hook(due)) => {
        self.phase = Phase::Waiting(pause_of(&due));
        Ok(Step::Hook(due))
      }
      Err(Stop::Close) => {
        self.phase = Phase::Done;
        Ok(Step::Close)
      }
      Err(Stop::Refused(refusal)) => self.refuse(&refusal, out),
    }
  }

  /// The words `svnserve` writes for `refusal` in this drive.
  pub fn message(&self, refusal: &DriveRefusal) -> String {
    match refusal {
      DriveRefusal::Commit(refusal) => commit_words(refusal, self.setup.locks.user.as_deref()),
      DriveRefusal::PastHead { revision, youngest } => {
        format!("No such revision {revision} (HEAD is {youngest})")
      }
      DriveRefusal::NotPresent { path } => format!("Path '{path}' not present"),
      DriveRefusal::NotFound { path } => {
        format!(
          "File not found: transaction '{}', path '{path}'",
          self.setup.transaction
        )
      }
      DriveRefusal::SourceNotFound { path, revision } => {
        format!("File not found: revision {revision}, path '{path}'")
      }
      DriveRefusal::SourceRevision { revision } => format!("No such revision {revision}"),
      DriveRefusal::AlreadyExists { path } => format!(
        "File already exists: filesystem '{}', transaction '{}', path '{path}'",
        self.setup.filesystem, self.setup.transaction
      ),
      DriveRefusal::ForeignSource { url } => {
        format!("Source url '{url}' is from different repository")
      }
      DriveRefusal::BaseChecksum {
        path,
        expected,
        actual,
      } => mismatch(
        &format!("Base checksum mismatch on '{path}'"),
        expected,
        actual,
      ),
      DriveRefusal::ResultChecksum {
        path,
        expected,
        actual,
      } => mismatch(
        &format!("Checksum mismatch for resulting fulltext\n({path})"),
        expected,
        actual,
      ),
      DriveRefusal::ChecksumSyntax => "Invalid character in hex checksum".to_owned(),
      DriveRefusal::Delta(refusal) => delta_message(*refusal),
      DriveRefusal::NoTransaction => "No valid transaction supplied to close_edit".to_owned(),
      DriveRefusal::UnknownCommand { name } => format!("Unknown editor command '{name}'"),
      DriveRefusal::ControlCharacter { byte, path } => format!(
        "Invalid control character '0x{byte:02x}' in path '{}'",
        escaped(path)
      ),
      DriveRefusal::NotRegular { .. }
      | DriveRefusal::NotUtf8 { .. }
      | DriveRefusal::NonLf { .. }
      | DriveRefusal::BadDate => property_message(refusal),
      DriveRefusal::MergeinfoTerminator { path } => format!(
        "Commit rejected because mergeinfo on '{path}' contains unexpected string terminator"
      ),
      DriveRefusal::MergeinfoInvalid { path, .. } => {
        format!("Commit rejected because mergeinfo on '{path}' is syntactically invalid")
      }
      DriveRefusal::Unwritable | DriveRefusal::Unreadable => "Access denied".to_owned(),
      DriveRefusal::NotFile { path } => format!("'{path}' is not a file"),
      DriveRefusal::NotDirectory { path } => format!("'{path}' is not a directory"),
      DriveRefusal::NoRoom { available } => {
        format!("No room for the commit: {available} bytes available")
      }
      DriveRefusal::TextRefused => "The repository could not keep a new text".to_owned(),
      DriveRefusal::Room { .. } => {
        "The client request size exceeds the configured limit".to_owned()
      }
      DriveRefusal::BaseUnavailable { identity } => {
        let named: String = identity.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("The text {named} a delta is based on could not be read")
      }
      DriveRefusal::NotMutable => {
        format!("Transaction '{}' is not mutable", self.setup.transaction)
      }
      DriveRefusal::OpenDelta { path } => {
        format!("Cannot write to '{path}': representation is still being written")
      }
      other => default_message(other),
    }
  }

  /// The errors `svnserve` writes for `refusal`, outermost first: one, or a chain where Subversion wraps an error in
  /// another (`marshal.c` `svn_ra_svn__write_cmd_failure` writes each).
  pub fn errors(&self, refusal: &DriveRefusal) -> Vec<(u32, String)> {
    match refusal {
      DriveRefusal::NonLf { .. } | DriveRefusal::BadDate => property_errors(refusal),
      other => vec![(other.subversion_code(), self.message(other))],
    }
  }

  /// Writes a refusal's failure and turns to dropping (`editorp.c` 1149-1174).
  fn refuse(&mut self, refusal: &DriveRefusal, out: &mut Vec<u8>) -> Result<Step, ItemError> {
    self.refused = Some(format!("{refusal:?}"));
    write_failure_errors(&self.errors(refusal), out)?;
    self.phase = Phase::Dropping;
    Ok(Step::Refused)
  }

  /// One item after a refusal: `abort-edit` or `success` ends the drive, anything else is dropped unread
  /// (`editorp.c` 1193-1208).
  fn drop_one(&mut self, item: &Value<'_>) -> Step {
    let ends = match item {
      Value::List(parts) => {
        matches!(parts.first(), Some(Value::Word(word)) if *word == ABORT_EDIT || *word == SUCCESS)
      }
      _ => false,
    };
    if ends {
      self.phase = Phase::Done;
      Step::Ended
    } else {
      Step::Dropped
    }
  }

  /// Runs one command.
  fn run<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    command: &EditCommand<'_>,
  ) -> Result<Outcome, Stop> {
    if self.meta_held > self.meta_room && !matches!(*command, EditCommand::AbortEdit) {
      return Err(
        DriveRefusal::Room {
          room: self.meta_room,
        }
        .into(),
      );
    }
    match *command {
      EditCommand::TargetRev { .. } => Ok(Outcome::Taken),
      EditCommand::OpenRoot { revision, root } => self.open_root(world.index, revision, root),
      EditCommand::DeleteEntry {
        path,
        revision,
        directory,
      } => self.delete_entry(world, path, revision, directory),
      EditCommand::AddDir {
        path,
        parent,
        child,
        copied_from,
      } => self.add(
        world,
        Added {
          path,
          parent,
          child,
          copied_from,
          kind: NodeKind::Directory,
        },
      ),
      EditCommand::AddFile {
        path,
        directory,
        file,
        copied_from,
      } => self.add(
        world,
        Added {
          path,
          parent: directory,
          child: file,
          copied_from,
          kind: NodeKind::File,
        },
      ),
      EditCommand::OpenDir {
        path,
        parent,
        child,
        revision,
      } => self.open_dir(world, path, parent, child, revision),
      EditCommand::ChangeDirProp {
        directory,
        name,
        value,
      } => self.change_dir_prop(world, directory, name, value),
      EditCommand::CloseDir { directory } => self.close_dir(directory),
      EditCommand::AbsentDir { parent, .. } | EditCommand::AbsentFile { parent, .. } => {
        self.directory(parent).map(|_| Outcome::Taken)
      }
      EditCommand::OpenFile {
        path,
        directory,
        file,
        revision,
      } => self.open_file(world, path, directory, file, revision),
      EditCommand::ApplyTextdelta {
        file,
        base_checksum,
      } => self.apply_textdelta(world, file, base_checksum),
      EditCommand::TextdeltaChunk { file, chunk } => self.textdelta_chunk(world, file, chunk, true),
      EditCommand::TextdeltaEnd { file } => self.textdelta_end(world, file),
      EditCommand::ChangeFileProp { file, name, value } => {
        let path = self.file(file)?.path.clone();
        self.check_written(file, &path)?;
        self.change_property(world, &path, name, value)
      }
      EditCommand::CloseFile {
        file,
        text_checksum,
      } => self.close_file(world, file, text_checksum),
      EditCommand::CloseEdit => self.close_edit(),
      EditCommand::AbortEdit => Ok(Outcome::Aborted),
      EditCommand::FinishReplay | EditCommand::Failure => Err(Stop::Close),
    }
  }

  /// `open-root` (`commit.c` 413-466): the revision checked, then the transaction begun on the youngest as
  /// `svn_repos_fs_begin_txn_for_commit2` begins it (`fs-wrap.c` 132-184): its revision properties checked
  /// (`svn_repos_fs_change_txn_props`, 344-357), then start-commit ([`Due::StartCommit`]); the root is opened once
  /// the hook passed ([`Drive::resume`]).
  fn open_root(
    &mut self,
    index: &Index,
    revision: Option<u64>,
    root: &[u8],
  ) -> Result<Outcome, Stop> {
    let youngest = index.youngest();
    if let Some(revision) = revision.filter(|revision| *revision > youngest) {
      return Err(DriveRefusal::PastHead { revision, youngest }.into());
    }
    for (name, value) in &self.setup.revision_properties {
      validate_prop(name, Some(value.as_slice()))?;
    }
    self.base = youngest;
    self.pending_root = Some(PendingRoot {
      token: root.to_vec(),
      revision,
    });
    Ok(Outcome::Hook(Due::StartCommit {
      transaction: self.setup.transaction.clone(),
    }))
  }

  /// The root opened once start-commit passed: the transaction made on the youngest `open-root` read.
  fn make_root(&mut self) -> Result<Outcome, Stop> {
    let PendingRoot { token, revision } = self.pending_root.take().ok_or(Stop::Close)?;
    self.opened = true;
    self.rows.clear();
    let directory = Directory {
      path: self.setup.base_path.clone(),
      copied: false,
      base: revision,
      checked: false,
    };
    self.tokens.insert(token, Baton::Directory(directory));
    Ok(Outcome::Taken)
  }

  /// `delete-entry` (`commit.c` 470-516; `tree.c` `fs_delete_node`).
  fn delete_entry<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    path: &[u8],
    revision: Option<u64>,
    directory: &[u8],
  ) -> Result<Outcome, Stop> {
    let _ = self.directory(directory)?;
    let full = self.full_path(path)?;
    let node = self.view(world.index, &full)?;
    let is_dir = node.is_some_and(|node| node.kind == NodeKind::Directory);
    self.check_delete_authz(world.index, &full, is_dir)?;
    self.check_parent_write(parent_of(&full))?;
    let Some(node) = node else {
      return Err(
        CommitRefusal::OutOfDate {
          path: full,
          kind: None,
        }
        .into(),
      );
    };
    if let Some(revision) = revision {
      check_out_of_date(&full, node.kind, revision, node.created, self.base)?;
    }
    self.check_lock(world.locks, &full, true)?;
    self.delete(&full, node.kind);
    Ok(Outcome::Taken)
  }

  /// `add-dir` and `add-file` (`commit.c` 296-407; `tree.c` `fs_make_dir`, `fs_make_file`, `copy_helper`).
  fn add<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    added: Added<'_>,
  ) -> Result<Outcome, Stop> {
    let copied = self.directory(added.parent)?.copied;
    if added.kind == NodeKind::File {
      self.tokens.insert(
        added.child.to_vec(),
        Baton::File(File {
          path: String::new(),
          delta: None,
          checked: false,
        }),
      );
    }
    validate_new_path(added.path)?;
    let full = self.full_path(added.path)?;
    let directory = added.kind == NodeKind::Directory;
    let recursive_write = directory
      && added.copied_from.is_some()
      && self
        .setup
        .rules
        .as_ref()
        .is_some_and(CommitRules::checks_parent);
    self.check_authz(&full, CheckKind::Write, recursive_write)?;
    self.check_parent_write(parent_of(&full))?;
    let present = self.view(world.index, &full)?;
    let copy_from = match added.copied_from {
      Some(source) => {
        Some(self.copy_source(world, &full, present.as_ref(), copied, (source, added.kind))?)
      }
      None => {
        if present.is_some() {
          return Err(DriveRefusal::AlreadyExists { path: full }.into());
        }
        self.check_lock(world.locks, &full, added.kind == NodeKind::Directory)?;
        None
      }
    };
    self.place(&full, added.kind, copy_from.clone(), present.is_some());
    let baton = match added.kind {
      NodeKind::Directory => Baton::Directory(Directory {
        path: full,
        copied: copied || copy_from.is_some(),
        base: None,
        checked: true,
      }),
      NodeKind::File => Baton::File(File {
        path: full,
        delta: None,
        checked: true,
      }),
    };
    self.tokens.insert(added.child.to_vec(), baton);
    Ok(Outcome::Taken)
  }

  /// A copy's checks (`commit.c` 323-366; `tree.c` `copy_helper`): the target absent unless its directory was copied,
  /// the source in this repository and present at its revision, then the target's locks.
  fn copy_source<G: Green + ?Sized>(
    &self,
    world: &World<'_, G>,
    full: &str,
    present: Option<&View>,
    copied: bool,
    (source, kind): (CopiedFrom<'_>, NodeKind),
  ) -> Result<CopySource, Stop> {
    if let Some(node) = present {
      if !copied {
        return Err(
          CommitRefusal::OutOfDate {
            path: full.to_owned(),
            kind: Some(node.kind),
          }
          .into(),
        );
      }
      self.check_delete_authz(world.index, full, node.kind == NodeKind::Directory)?;
    }
    let path = self.source_path(source.path)?;
    if source.revision > world.index.youngest() {
      return Err(
        DriveRefusal::SourceRevision {
          revision: source.revision,
        }
        .into(),
      );
    }
    // Check non-recursive read before probing existence, then authorize directory subtrees using
    // the indexed source kind before verifying kind parity so denied descendants always return
    // uniform `220001 Access denied` without disclosing directory kind (`A-947` Round 15 `R14-B3`).
    self.check_authz(&path, CheckKind::Read, false)?;
    let Some(source_node) = world.index.node(&path, source.revision)? else {
      return Err(
        DriveRefusal::SourceNotFound {
          path,
          revision: source.revision,
        }
        .into(),
      );
    };
    let source_kind = source_node.kind();
    if source_kind == NodeKind::Directory {
      self.check_copy_read_authz(world.index, &path, source.revision)?;
    }
    if source_kind != kind {
      return Err(
        match kind {
          NodeKind::File => DriveRefusal::NotFile { path },
          NodeKind::Directory => DriveRefusal::NotDirectory { path },
        }
        .into(),
      );
    }
    if source_kind == NodeKind::Directory {
      self.check_copy_write_authz(world.index, full, &path, source.revision)?;
    }
    self.check_lock(world.locks, full, true)?;
    Ok(CopySource {
      path,
      revision: source.revision,
    })
  }

  /// A copy source's path in the repository: its URL decoded, less the repository's root URL (`commit.c` 346-353).
  fn source_path(&self, url: &[u8]) -> Result<String, Stop> {
    let decoded = uri_decoded(url);
    let Ok(decoded) = String::from_utf8(decoded) else {
      return Err(
        DriveRefusal::PathSyntax {
          path: String::from_utf8_lossy(url).into_owned(),
        }
        .into(),
      );
    };
    let foreign = || {
      Stop::Refused(DriveRefusal::ForeignSource {
        url: decoded.clone(),
      })
    };
    let rest = decoded
      .strip_prefix(self.setup.repository_url.as_str())
      .ok_or_else(foreign)?;
    if rest.is_empty() {
      return Ok(ROOT.to_owned());
    }
    let inner = rest.strip_prefix(SEPARATOR).ok_or_else(foreign)?;
    Ok(joined(ROOT, &relative(inner)))
  }

  /// `open-dir` (`commit.c` 532-560): enforces [`CommitRules::may_read_any_beneath`] before
  /// consulting the index so denied subtrees with no readable descendants never disclose
  /// file-vs-directory kind or existence (`A-947` Round-18 `R17-W1`).
  fn open_dir<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    path: &[u8],
    parent: &[u8],
    child: &[u8],
    revision: Option<u64>,
  ) -> Result<Outcome, Stop> {
    let copied = self.directory(parent)?.copied;
    let full = self.full_path(path)?;
    self.check_read_any_beneath(&full)?;
    match self.view(world.index, &full)? {
      None => {
        let path = relative(&String::from_utf8_lossy(path));
        return Err(DriveRefusal::NotPresent { path }.into());
      }
      Some(node) if node.kind != NodeKind::Directory => {
        return Err(DriveRefusal::NotDirectory { path: full }.into());
      }
      Some(_) => {}
    }
    let directory = Directory {
      path: full,
      copied,
      base: revision,
      checked: false,
    };
    self
      .tokens
      .insert(child.to_vec(), Baton::Directory(directory));
    Ok(Outcome::Taken)
  }

  /// Pre-mutation created revision of directory `path` in this transaction: reads through
  /// `beneath_rows` even after child edits or prior `Modify` rows made `path` mutable, while
  /// returning `Ok(None)` for a directory newly added/replaced in this transaction (`A-947`
  /// Round-25 `R24-W1`).
  fn directory_base_created(
    &self,
    index: &Index,
    path: &str,
  ) -> Result<Option<Revision>, DriveRefusal> {
    match self.rows.get(path) {
      Some(row) if row.action == Action::Delete => Err(DriveRefusal::NotFound {
        path: path.to_owned(),
      }),
      Some(row) if matches!(row.action, Action::Add | Action::Replace) => {
        if row.kind != NodeKind::Directory {
          return Err(DriveRefusal::NotDirectory {
            path: path.to_owned(),
          });
        }
        Ok(None)
      }
      _ => {
        let view = self
          .beneath_rows(index, path)?
          .ok_or_else(|| DriveRefusal::NotFound {
            path: path.to_owned(),
          })?;
        if view.kind != NodeKind::Directory {
          return Err(DriveRefusal::NotDirectory {
            path: path.to_owned(),
          });
        }
        Ok(view.created)
      }
    }
  }

  /// Validates `revision` against `index.youngest()` / `self.base` (`E160006`) and the directory's
  /// pre-mutation created revision (`E160028`, `A-947` Round-25 `R24-W1`).
  fn verify_directory_revision(
    &self,
    index: &Index,
    full: &str,
    revision: Revision,
  ) -> Result<(), DriveRefusal> {
    if revision > index.youngest() {
      return Err(CommitRefusal::RevisionPastBase { revision }.into());
    }
    let created = self.directory_base_created(index, full)?;
    check_out_of_date(full, NodeKind::Directory, revision, created, self.base)?;
    Ok(())
  }

  /// Checks write authorization and base-revision freshness for a DAV directory property operation
  /// at editor-relative `path` (`A-947` Round-25 `R24-W1`).
  pub(crate) fn check_directory_base(
    &self,
    index: &Index,
    path: &str,
    revision: Revision,
  ) -> Result<(), DriveRefusal> {
    let full = self.full_path(path.as_bytes())?;
    self.check_authz(&full, CheckKind::Write, false)?;
    self.verify_directory_revision(index, &full, revision)
  }

  /// `change-dir-prop` (`commit.c` 700-732; `tree.c` `fs_change_node_prop`): the out-of-date test at the first change,
  /// then the locks at or beneath.
  fn change_dir_prop<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    token: &[u8],
    name: &[u8],
    value: Option<&[u8]>,
  ) -> Result<Outcome, Stop> {
    let directory = self.directory(token)?.clone();
    if !directory.checked {
      self.check_authz(&directory.path, CheckKind::Write, false)?;
      if let Some(base) = directory.base {
        self.verify_directory_revision(world.index, &directory.path, base)?;
      }
      if let Some(Baton::Directory(directory)) = self.tokens.get_mut(token) {
        directory.checked = true;
      }
    }
    self.change_property(world, &directory.path, name, value)
  }

  /// `close-dir`: its token let go (`editorp.c` 661-678).
  fn close_dir(&mut self, token: &[u8]) -> Result<Outcome, Stop> {
    self.directory(token)?;
    self.tokens.remove(token);
    Ok(Outcome::Taken)
  }

  /// `open-file` (`commit.c` 604-647): the file present, then the out-of-date test.
  fn open_file<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    path: &[u8],
    directory: &[u8],
    file: &[u8],
    revision: Option<u64>,
  ) -> Result<Outcome, Stop> {
    self.directory(directory)?;
    self.tokens.insert(
      file.to_vec(),
      Baton::File(File {
        path: String::new(),
        delta: None,
        checked: false,
      }),
    );
    let full = self.full_path(path)?;
    self.check_authz(&full, CheckKind::Read, false)?;
    let Some(node) = self.view(world.index, &full)? else {
      return Err(DriveRefusal::NotFound { path: full }.into());
    };
    if node.kind != NodeKind::File {
      return Err(DriveRefusal::NotFile { path: full }.into());
    }
    if let Some(revision) = revision {
      check_out_of_date(&full, NodeKind::File, revision, node.created, self.base)?;
    }
    self.tokens.insert(
      file.to_vec(),
      Baton::File(File {
        path: full,
        delta: None,
        checked: false,
      }),
    );
    Ok(Outcome::Taken)
  }

  /// `apply-textdelta` (`editorp.c` 762-785; `tree.c` `fs_apply_textdelta`): the file's own lock, then the base
  /// checksum; the delta opened on the file's text.
  fn apply_textdelta<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    token: &[u8],
    base_checksum: Option<&[u8]>,
  ) -> Result<Outcome, Stop> {
    let path = match self.file(token)? {
      File {
        delta: Some(_),
        path,
        ..
      } => return Err(DriveRefusal::OpenDelta { path: path.clone() }.into()),
      File { path, .. } => path.clone(),
    };
    self.check_written(token, &path)?;
    let expected = base_checksum.map(parsed_md5).transpose()?.flatten();
    let Some(node) = self.view(world.index, &path)? else {
      return Err(DriveRefusal::NotFound { path }.into());
    };
    self.check_lock(world.locks, &path, false)?;
    if let (Some(expected), Some(text)) = (expected, node.text)
      && expected != text.md5
    {
      return Err(
        DriveRefusal::BaseChecksum {
          path,
          expected,
          actual: text.md5,
        }
        .into(),
      );
    }
    // A delta's result: its length is known only once its last window is applied.
    let staged = world.texts.stage(None).map_err(DriveRefusal::from)?;
    let delta = Delta {
      decoder: Decoder::new(),
      pending: Vec::new(),
      source: node.text.map(|text| text.identity),
      staged,
      size: 0,
      window: Vec::new(),
      digests: Digests::new()?,
      namer: blake3::Hasher::new(),
    };
    if let Some(Baton::File(file)) = self.tokens.get_mut(token) {
      file.delta = Some(Box::new(delta));
    }
    Ok(Outcome::Taken)
  }

  /// `textdelta-chunk` (`editorp.c` 788-805): the chunk read on, every whole window applied to the file's text. A
  /// base the green holds no bytes of now pauses the drive for it ([`Due::Text`]) where `may_wait`, nothing of the
  /// chunk taken, and is refused `Corrupt` where it is still missing once brought back.
  fn textdelta_chunk<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    token: &[u8],
    chunk: &[u8],
    may_wait: bool,
  ) -> Result<Outcome, Stop> {
    let held = self.text_held;
    let room = self.setup.room;
    if held.saturating_add(chunk.len()) > room {
      return Err(DriveRefusal::Room { room }.into());
    }
    let Some(Baton::File(File {
      delta: Some(delta), ..
    })) = self.tokens.get(token)
    else {
      return Err(Stop::Close);
    };
    // The base first, before anything of the chunk is taken, so a chunk that waits for it is taken whole again.
    let source = match delta.source {
      Some(identity) if self.texts.contains(&identity) => world.texts.sealed(&identity),
      Some(identity) => match world.green.text(&identity) {
        Some(bytes) => Some(bytes),
        None if may_wait => {
          self.paused_chunk = Some((token.to_vec(), chunk.to_vec()));
          return Ok(Outcome::Hook(Due::Text { identity }));
        }
        None => None,
      },
      None => Some(std::borrow::Cow::Borrowed(&[][..])),
    };
    let source = match (source, delta.source) {
      (Some(source), _) => source,
      (None, Some(identity)) => return Err(DriveRefusal::BaseUnavailable { identity }.into()),
      (None, None) => {
        return Err(DriveRefusal::Commit(CommitRefusal::Index(IndexRefusal::Corrupt)).into());
      }
    };
    let Some(Baton::File(File {
      delta: Some(delta), ..
    })) = self.tokens.get_mut(token)
    else {
      return Err(Stop::Close);
    };
    let before = delta.pending.len();
    delta.pending.extend_from_slice(chunk);
    read_windows(delta, &source, world.texts)?;
    let after = delta.pending.len();
    let held = held.saturating_sub(before).saturating_add(after);
    if held > room {
      return Err(DriveRefusal::Room { room }.into());
    }
    self.text_held = held;
    Ok(Outcome::Taken)
  }

  /// `textdelta-end` (`editorp.c` 808-826): the delta must end whole; the new text named, kept and declared.
  fn textdelta_end<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    token: &[u8],
  ) -> Result<Outcome, Stop> {
    let Some(Baton::File(file)) = self.tokens.get_mut(token) else {
      return Err(Stop::Close);
    };
    let Some(delta) = file.delta.take() else {
      return Err(Stop::Close);
    };
    let path = file.path.clone();
    delta.decoder.finish(&delta.pending)?;
    let (md5, sha1) = delta.digests.finish()?;
    let identity = *delta.namer.finalize().as_bytes();
    world
      .texts
      .seal(delta.staged, identity)
      .map_err(DriveRefusal::from)?;
    let text = Text {
      identity,
      md5,
      sha1,
      size: delta.size,
    };
    self.text_held = self.text_held.saturating_sub(delta.pending.len());
    self.texts.insert(identity);
    self.record(&path, NodeKind::File, |row| row.text = Some(text));
    Ok(Outcome::Taken)
  }

  /// `close-file` (`commit.c` 672-697): refuses unclosed text deltas (`SVN_ERR_FS_REP_BEING_WRITTEN`,
  /// `A-947` Round 19 `R18-W1`), then checks the resulting text's MD5 against the client's.
  fn close_file<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    token: &[u8],
    text_checksum: Option<&[u8]>,
  ) -> Result<Outcome, Stop> {
    let file = self.file(token)?;
    if file.delta.is_some() {
      return Err(
        DriveRefusal::OpenDelta {
          path: file.path.clone(),
        }
        .into(),
      );
    }
    let path = file.path.clone();
    if let Some(checksum) = text_checksum {
      let node = self
        .view(world.index, &path)?
        .ok_or_else(|| DriveRefusal::NotFound { path: path.clone() })?;
      let actual = match node.text {
        Some(text) => text.md5,
        None => md5_of(&[])?,
      };
      if let Some(expected) = parsed_md5(checksum)?
        && expected != actual
      {
        return Err(
          DriveRefusal::ResultChecksum {
            path,
            expected,
            actual,
          }
          .into(),
        );
      }
    }
    self.tokens.remove(token);
    Ok(Outcome::Taken)
  }

  /// Least repository path of any open file baton that still has an unfinished text delta
  /// (`apply-textdelta` without `textdelta-end`).
  fn open_delta_path(&self) -> Option<String> {
    self
      .tokens
      .values()
      .filter_map(|baton| match baton {
        Baton::File(file) if file.delta.is_some() => Some(file.path.as_str()),
        _ => None,
      })
      .min()
      .map(str::to_owned)
  }

  /// `close-edit` (`commit.c` 798-882): with no transaction refused (811-813), with any unclosed
  /// text delta refused `SVN_ERR_FS_REP_BEING_WRITTEN` (`A-947` Round 19 `R18-W1`), else
  /// pre-commit first ([`Due::PreCommit`]), as `svn_repos_fs_commit_txn` runs it before FSFS's
  /// merge; the verdict follows once the hook passed ([`Drive::resume`]).
  fn close_edit(&mut self) -> Result<Outcome, Stop> {
    if !self.opened {
      return Err(DriveRefusal::NoTransaction.into());
    }
    if let Some(path) = self.open_delta_path() {
      return Err(DriveRefusal::OpenDelta { path }.into());
    }
    for (name, value) in &self.setup.revision_properties {
      validate_prop(name, Some(value.as_slice()))?;
    }
    Ok(Outcome::Hook(Due::PreCommit {
      transaction: self.setup.transaction.clone(),
    }))
  }

  /// `close-edit` once pre-commit passed: the verdict against the head as it stands now (A-592's: FSFS's merge, then
  /// the lock table's check), and the accepted work without the ephemeral `svn:txn-` properties, which
  /// `svn_repos_fs_commit_txn` drops after pre-commit and before it commits (`fs-wrap.c` 72-89).
  fn judge<G: Green + ?Sized>(&mut self, world: &World<'_, G>) -> Result<Outcome, Stop> {
    for (name, value) in &self.setup.revision_properties {
      validate_prop(name, Some(value.as_slice()))?;
    }
    let keep_locks = self.setup.locks.keep;
    let mut full = String::new();
    for key in self.presented_locks.keys() {
      full_lock_path_into(&self.setup.base_path, key, &mut full);
      let allow_delete = keep_locks || path_deleted_or_replaced(&full, self.rows.values());
      self.check_lock_path_authz(&full, allow_delete)?;
    }
    self.check_pending_rows_authz(world.index)?;
    let record = RevisionRecord {
      transaction: self.setup.transaction.clone(),
      changes: self.rows.values().cloned().collect(),
    };
    let commit = self.locks_for_table(world.locks);
    let now = self.setup.now;
    let lock_entries = verdict(world.index, self.base, &record, |changes| {
      world.locks.verdict(
        changes
          .iter()
          .map(|change| (change.path.as_str(), change.action)),
        &commit,
        now,
      )
    })?;
    let mut revision_properties = std::mem::take(&mut self.setup.revision_properties);
    revision_properties.retain(|(name, _)| !name.starts_with(TXN_PREFIX));
    Ok(Outcome::Accepted(Box::new(Work {
      head: world.index.youngest(),
      record,
      lock_entries,
      revision_properties,
      texts: std::mem::take(&mut self.texts),
      property_lists: std::mem::take(&mut self.property_lists),
      locks: commit,
    })))
  }

  /// Materializes a [`CommitLocks`] for `locks.verdict` and [`Work::locks`] containing only
  /// presented entries relevant to locks currently held in `locks`, avoiding `base_path × N`
  /// expansion for unlocked/bogus paths (`A-947` Round-25 `R24-W3`).
  fn locks_for_table(&self, locks: &LockTable) -> CommitLocks {
    let mut lock_paths = std::collections::BTreeSet::new();
    let mut lock_tokens = std::collections::BTreeSet::new();
    for lock in locks.locks() {
      lock_paths.insert(lock.path.as_str());
      lock_tokens.insert(lock.token.as_str());
    }
    let mut presented = BTreeMap::new();
    if !lock_paths.is_empty() {
      let mut full = String::new();
      for (key, token) in &self.presented_locks {
        full_lock_path_into(&self.setup.base_path, key, &mut full);
        if lock_paths.contains(full.as_str()) || lock_tokens.contains(token.as_str()) {
          presented.insert(full.clone(), token.clone());
        }
      }
    }
    CommitLocks {
      user: self.setup.locks.user.clone(),
      presented,
      keep: self.setup.locks.keep,
    }
  }

  /// A property set or deleted on the node at `path`, its locks met first (`tree.c` `fs_change_node_prop`).
  fn change_property<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    path: &str,
    name: &[u8],
    value: Option<&[u8]>,
  ) -> Result<Outcome, Stop> {
    validate_property(path, name, value)?;
    let node = self
      .view(world.index, path)?
      .ok_or_else(|| DriveRefusal::NotFound {
        path: path.to_owned(),
      })?;
    self.check_lock(world.locks, path, node.kind == NodeKind::Directory)?;
    let mut list = self.property_list(world.green, node.properties)?;
    list.retain(|(held, _)| held.as_slice() != name);
    if let Some(value) = value {
      list.push((name.to_vec(), value.to_vec()));
      list.sort();
    }
    let properties = self.held_list(world.green, list)?;
    let mergeinfo_modified = name == MERGEINFO;
    self.record(path, node.kind, |row| {
      row.properties = Some(properties);
      row.mergeinfo_modified |= mergeinfo_modified;
    });
    Ok(Outcome::Taken)
  }

  /// The property list held as `properties`, from the work's own or the green's.
  fn property_list<G: Green + ?Sized>(
    &self,
    green: &G,
    properties: PropertyList,
  ) -> Result<PropertyPairs, DriveRefusal> {
    let PropertyList::Held { identity, .. } = properties else {
      return Ok(Vec::new());
    };
    if let Some(list) = self.property_lists.get(&identity) {
      return Ok(list.clone());
    }
    let list = green.properties(&identity).ok_or(IndexRefusal::Corrupt)?;
    let mut list: Vec<(Vec<u8>, Vec<u8>)> = list
      .into_iter()
      .map(|(name, value)| (name.to_vec(), value.to_vec()))
      .collect();
    list.sort();
    Ok(list)
  }

  /// A new property list named by the green and kept within `self.setup.room`, charging
  /// `self.text_held` only when `identity` is not already held in `self.property_lists` (`A-947`
  /// Round-25 `R24-W3`).
  fn held_list<G: Green + ?Sized>(
    &mut self,
    green: &G,
    list: Vec<(Vec<u8>, Vec<u8>)>,
  ) -> Result<PropertyList, DriveRefusal> {
    if list.is_empty() {
      return Ok(PropertyList::Empty);
    }
    let identity = green.name_properties(&list);
    let has_mergeinfo = list.iter().any(|(name, _)| name.as_slice() == MERGEINFO);
    if self.property_lists.contains_key(&identity) {
      return Ok(PropertyList::Held {
        identity,
        has_mergeinfo,
      });
    }
    let bytes = list.iter().fold(0_usize, |sum, (name, value)| {
      sum.saturating_add(name.len()).saturating_add(value.len())
    });
    let held = self.text_held.saturating_add(bytes);
    if held > self.setup.room {
      return Err(DriveRefusal::Room {
        room: self.setup.room,
      });
    }
    self.text_held = held;
    self.property_lists.insert(identity, list);
    Ok(PropertyList::Held {
      identity,
      has_mergeinfo,
    })
  }

  /// A path deleted, folded into the rows as FSFS folds its changes (module documentation): what the drive added
  /// there and beneath is gone with it, and a replacement becomes the deletion of what it replaced, whose kind the
  /// drive kept.
  fn delete(&mut self, path: &str, kind: NodeKind) {
    let beneath = format!("{path}{SEPARATOR}");
    let prior = self.rows.remove(path);
    self.rows.retain(|row, _| !row.starts_with(&beneath));
    let deleted_kind = match prior {
      Some(ChangedPath {
        action: Action::Add,
        ..
      }) => None,
      Some(ChangedPath {
        action: Action::Replace,
        ..
      }) => self.replaced.remove(path).or(Some(kind)),
      _ => Some(kind),
    };
    if let Some(kind) = deleted_kind {
      self.rows.insert(path.to_owned(), deletion(path, kind));
    }
  }

  /// A node or a copy placed at `path`, folded into the rows: an addition, or a replacement of what the drive deleted
  /// there or of what a copied directory brought.
  fn place(&mut self, path: &str, kind: NodeKind, copy_from: Option<CopySource>, replaces: bool) {
    let deleted = match self.rows.get(path) {
      Some(row) if row.action == Action::Delete => Some(row.kind),
      _ => None,
    };
    if let Some(replaced) = deleted {
      self.replaced.insert(path.to_owned(), replaced);
    }
    let action = if replaces || deleted.is_some() {
      Action::Replace
    } else {
      Action::Add
    };
    self.rows.insert(
      path.to_owned(),
      ChangedPath {
        path: path.to_owned(),
        action,
        kind,
        copy_from,
        text: None,
        properties: None,
        mergeinfo_modified: false,
      },
    );
  }

  /// Sets what a row carries, making it a modification when the drive had none at `path`.
  fn record(&mut self, path: &str, kind: NodeKind, set: impl FnOnce(&mut ChangedPath)) {
    let row = self
      .rows
      .entry(path.to_owned())
      .or_insert_with(|| ChangedPath {
        path: path.to_owned(),
        action: Action::Modify,
        kind,
        copy_from: None,
        text: None,
        properties: None,
        mergeinfo_modified: false,
      });
    set(row);
  }

  /// Replaces the drive's compiled commit authorization rules with a fresh live snapshot.
  pub fn set_rules(&mut self, rules: Option<CommitRules>) {
    self.setup.rules = rules;
  }

  /// Checks read authorization at `path` (recursively when `recursive`) against [`Setup::rules`],
  /// used by `DavCommit::copy` before inspecting a copy source node in the index.
  pub(crate) fn check_read(&self, path: &str, recursive: bool) -> Result<(), DriveRefusal> {
    self.check_authz(path, CheckKind::Read, recursive)
  }

  /// Checks write access on `parent` when [`CommitRules::checks_parent`] applies (stock `authz`).
  fn check_parent_write(&self, parent: &str) -> Result<(), DriveRefusal> {
    if self
      .setup
      .rules
      .as_ref()
      .is_some_and(CommitRules::checks_parent)
    {
      self.check_authz(parent, CheckKind::Write, false)?;
    }
    Ok(())
  }

  /// Checks delete authorization on `path` (and its existing subtree when `is_dir`). Under stock
  /// `authz` ([`CommitRules::Unified`]), uses `may_delete(path, is_dir)`. Under
  /// [`CommitRules::Policy`], checks `path` itself, takes the O(depth) `may_delete(path, true)`
  /// fast-path when it allows, and otherwise iteratively walks the actual existing subtree under
  /// `path` (backing revision/copied tree plus live non-delete transaction rows) (`A-947` Round 14
  /// `R13-B2`).
  fn check_delete_authz(
    &self,
    index: &Index,
    path: &str,
    is_dir: bool,
  ) -> Result<(), DriveRefusal> {
    let Some(rules) = self.setup.rules.as_ref() else {
      return Ok(());
    };
    if !is_dir || matches!(rules, CommitRules::Unified(_)) {
      return self.check_authz(path, CheckKind::Delete, is_dir);
    }
    self.check_authz(path, CheckKind::Delete, false)?;
    if self.check_authz(path, CheckKind::Delete, true).is_ok() {
      return Ok(());
    }
    if let Some((src_root, rev)) = self.backing_tree(path) {
      self.check_subtree_authz(index, &src_root, rev, path, CheckKind::Delete, true)?;
    }
    self.check_live_rows_delete(index, path)
  }

  /// Checks authorization for a presented lock token at `path` against live [`Setup::rules`]:
  /// `may_delete` is accepted only when `allow_delete` holds (at edit-start presentation before
  /// deletions arrive, when `keep_locks` preserves locks, or when the commit deletes or replaces
  /// `path`); otherwise releasing an untouched path's lock requires `may_write` (`A-947` Round 15
  /// `R14-B4`, Round 17 `R16-B2`).
  fn check_lock_path_authz(&self, path: &str, allow_delete: bool) -> Result<(), DriveRefusal> {
    let Some(rules) = self.setup.rules.as_ref() else {
      return Ok(());
    };
    let at = RepositoryPath::new(path.as_bytes()).map_err(|_| DriveRefusal::PathSyntax {
      path: path.to_owned(),
    })?;
    if rules.may_write(at, false) || (allow_delete && rules.may_delete(at, false)) {
      Ok(())
    } else {
      Err(DriveRefusal::Unwritable)
    }
  }

  /// Checks read authorization across a directory copy source `(src, rev)`: takes the O(depth)
  /// `may_read(src, true)` fast-path when it allows, denies under stock `authz`
  /// ([`CommitRules::Unified`]), and walks the actual existing source subtree via `Index::listing`
  /// under [`CommitRules::Policy`] (`A-947` Round 15 `R14-B3`).
  fn check_copy_read_authz(
    &self,
    index: &Index,
    src: &str,
    rev: Revision,
  ) -> Result<(), DriveRefusal> {
    let Some(rules) = self.setup.rules.as_ref() else {
      return Ok(());
    };
    if self.check_authz(src, CheckKind::Read, true).is_ok() {
      return Ok(());
    }
    if matches!(rules, CommitRules::Unified(_)) {
      return Err(DriveRefusal::Unreadable);
    }
    self.check_subtree_authz(index, src, rev, src, CheckKind::Read, false)
  }

  /// Checks destination write authorization for a directory copy from `(src, rev)` onto `dst`
  /// under [`CommitRules::Policy`]: takes the O(depth) `may_write(dst, true)` fast-path when it
  /// allows, and otherwise iteratively walks the actual existing source subtree mapped beneath
  /// `dst` (`A-947` Round 14 `R13-B2`).
  fn check_copy_write_authz(
    &self,
    index: &Index,
    dst: &str,
    src: &str,
    rev: Revision,
  ) -> Result<(), DriveRefusal> {
    if !matches!(self.setup.rules, Some(CommitRules::Policy { .. })) {
      return Ok(());
    }
    if self.check_authz(dst, CheckKind::Write, true).is_ok() {
      return Ok(());
    }
    self.check_subtree_authz(index, src, rev, dst, CheckKind::Write, false)
  }

  /// Re-authorizes every pending row in `self.rows` (writes, deletes, replaces, copy-from sources,
  /// and deleted/replaced directory subtrees) against live [`Setup::rules`] before `Drive::judge`
  /// runs FSFS conflict or lock checks (`A-947` Round 21 `R20-W2`).
  fn check_pending_rows_authz(&self, index: &Index) -> Result<(), DriveRefusal> {
    let Some(rules) = self.setup.rules.as_ref() else {
      return Ok(());
    };
    for (path, row) in &self.rows {
      self.check_row_authz(index, path, row, rules)?;
    }
    Ok(())
  }

  /// Checks live commit authorization for one accumulated row in `self.rows` (`R20-W2`).
  fn check_row_authz(
    &self,
    index: &Index,
    path: &str,
    row: &ChangedPath,
    rules: &CommitRules,
  ) -> Result<(), DriveRefusal> {
    match row.action {
      Action::Delete => {
        self.check_row_delete_authz(index, path, row.kind == NodeKind::Directory, rules)?;
        self.check_parent_write(parent_of(path))
      }
      Action::Modify => self.check_authz(path, CheckKind::Write, false),
      Action::Add | Action::Replace => self.check_row_add_or_replace(index, path, row, rules),
    }
  }

  /// Checks live delete/write/copy authorization for an `Add` or `Replace` row in `self.rows`.
  fn check_row_add_or_replace(
    &self,
    index: &Index,
    path: &str,
    row: &ChangedPath,
    rules: &CommitRules,
  ) -> Result<(), DriveRefusal> {
    if row.action == Action::Replace {
      let old_is_dir = self.replaced_is_dir(index, path);
      self.check_row_delete_authz(index, path, old_is_dir, rules)?;
    }
    let recursive_write =
      row.kind == NodeKind::Directory && row.copy_from.is_some() && rules.checks_parent();
    self.check_authz(path, CheckKind::Write, recursive_write)?;
    self.check_parent_write(parent_of(path))?;
    if let Some(source) = &row.copy_from {
      self.check_authz(&source.path, CheckKind::Read, false)?;
      if row.kind == NodeKind::Directory {
        self.check_copy_read_authz(index, &source.path, source.revision)?;
        self.check_copy_write_authz(index, path, &source.path, source.revision)?;
      }
    }
    Ok(())
  }

  /// Whether the old node replaced at `path` was a directory.
  fn replaced_is_dir(&self, index: &Index, path: &str) -> bool {
    if let Some(kind) = self.replaced.get(path) {
      return *kind == NodeKind::Directory;
    }
    self
      .backing_tree_above(path)
      .and_then(|(src, rev)| index.node(&src, rev).ok().flatten())
      .is_some_and(|node| node.kind() == NodeKind::Directory)
  }

  /// Checks delete authorization for an already-recorded `Delete` or `Replace` row, walking the
  /// replaced/deleted directory's pre-row backing tree (`backing_tree_above`) under
  /// [`CommitRules::Policy`].
  fn check_row_delete_authz(
    &self,
    index: &Index,
    path: &str,
    is_dir: bool,
    rules: &CommitRules,
  ) -> Result<(), DriveRefusal> {
    if !is_dir || matches!(rules, CommitRules::Unified(_)) {
      return self.check_authz(path, CheckKind::Delete, is_dir);
    }
    self.check_authz(path, CheckKind::Delete, false)?;
    if self.check_authz(path, CheckKind::Delete, true).is_ok() {
      return Ok(());
    }
    if let Some((src_root, rev)) = self.backing_tree_above(path) {
      self.check_subtree_authz(index, &src_root, rev, path, CheckKind::Delete, false)?;
    }
    Ok(())
  }

  /// Resolves the index tree `(src_root, rev)` backing `path` before any row at `path` itself
  /// (walking strict ancestors in `self.rows`, falling back to `self.base`).
  fn backing_tree_above(&self, path: &str) -> Option<(String, Revision)> {
    if path == ROOT {
      return Some((ROOT.to_owned(), self.base));
    }
    self.backing_tree_from(path, parent_of(path))
  }

  /// Resolves the index tree `(src_root, rev)` backing `path` in the current transaction view
  /// (checking `path` itself and each strict ancestor in `self.rows`, falling back to `self.base`).
  /// Only descends into a strict ancestor's `copy_from` when that row is a directory (`A-947`
  /// Round 15 `R14-B3`).
  fn backing_tree(&self, path: &str) -> Option<(String, Revision)> {
    self.backing_tree_from(path, path)
  }

  /// Walks `self.rows` upward from `start` to resolve the backing `(src_root, rev)` of `path`.
  fn backing_tree_from(&self, path: &str, mut ancestor: &str) -> Option<(String, Revision)> {
    loop {
      if let Some(row) = self.rows.get(ancestor) {
        match (row.action, &row.copy_from) {
          (Action::Delete, _) | (Action::Add | Action::Replace, None) => return None,
          (Action::Add | Action::Replace, Some(source)) => {
            if ancestor != path && row.kind != NodeKind::Directory {
              return None;
            }
            let rest = path.get(ancestor.len()..).unwrap_or_default();
            let inside = joined(&source.path, rest.trim_start_matches(SEPARATOR));
            return Some((inside, source.revision));
          }
          (Action::Modify, _) => {}
        }
      }
      if ancestor == ROOT {
        break;
      }
      ancestor = match ancestor.rfind(SEPARATOR) {
        Some(0) | None => ROOT,
        Some(end) => ancestor.get(..end).unwrap_or(ROOT),
      };
    }
    Some((path.to_owned(), self.base))
  }

  /// Iteratively walks every existing descendant of `(src_root, rev)` mapped beneath `dst_root`
  /// using an explicit stack, checking `kind` (non-recursive) on each existing descendant. When
  /// `skip_txn_overrides` is true, descendants deleted or replaced in `self.rows` are skipped.
  fn check_subtree_authz(
    &self,
    index: &Index,
    src_root: &str,
    rev: Revision,
    dst_root: &str,
    kind: CheckKind,
    skip_txn_overrides: bool,
  ) -> Result<(), DriveRefusal> {
    let mut stack = vec![(src_root.to_owned(), dst_root.to_owned())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
      let Some(entries) = index.listing(&src_dir, rev)? else {
        continue;
      };
      self.visit_subtree_entries(
        index,
        (&src_dir, &dst_dir),
        entries,
        (&mut stack, kind, skip_txn_overrides),
      )?;
    }
    Ok(())
  }

  /// Checks one directory listing's immediate children for [`Self::check_subtree_authz`] and
  /// pushes subdirectories onto `stack`.
  fn visit_subtree_entries(
    &self,
    index: &Index,
    (src_dir, dst_dir): (&str, &str),
    entries: Vec<(String, NodeRevisionId)>,
    (stack, kind, skip_txn_overrides): (&mut Vec<(String, String)>, CheckKind, bool),
  ) -> Result<(), DriveRefusal> {
    for (name, node_id) in entries {
      let src_child = joined(src_dir, &name);
      let dst_child = joined(dst_dir, &name);
      if skip_txn_overrides
        && self
          .rows
          .get(&dst_child)
          .is_some_and(|row| matches!(row.action, Action::Delete | Action::Add | Action::Replace))
      {
        continue;
      }
      self.check_authz(&dst_child, kind, false)?;
      if index.node_revision(node_id)?.kind() == NodeKind::Directory {
        stack.push((src_child, dst_child));
      }
    }
    Ok(())
  }

  /// Checks delete authorization on any live non-delete rows strictly beneath `path` in
  /// `self.rows` (and on any directory copy sources those rows introduce).
  fn check_live_rows_delete(&self, index: &Index, path: &str) -> Result<(), DriveRefusal> {
    let prefix = if path == ROOT {
      ROOT.to_owned()
    } else {
      format!("{path}{SEPARATOR}")
    };
    for (row_path, row) in self.rows.range(prefix.clone()..) {
      if !row_path.starts_with(&prefix) {
        break;
      }
      if row_path == path || row.action == Action::Delete {
        continue;
      }
      self.check_authz(row_path, CheckKind::Delete, false)?;
      if let Some(source) = &row.copy_from
        && row.kind == NodeKind::Directory
      {
        self.check_subtree_authz(
          index,
          &source.path,
          source.revision,
          row_path,
          CheckKind::Delete,
          true,
        )?;
      }
    }
    Ok(())
  }

  /// Checks whether the principal may read `path` or any descendant beneath it before `open-dir`
  /// probes the index (`A-947` Round-18 `R17-W1`).
  fn check_read_any_beneath(&self, path: &str) -> Result<(), DriveRefusal> {
    let Some(rules) = self.setup.rules.as_ref() else {
      return Ok(());
    };
    let at = RepositoryPath::new(path.as_bytes()).map_err(|_| DriveRefusal::PathSyntax {
      path: path.to_owned(),
    })?;
    if rules.may_read_any_beneath(at) {
      Ok(())
    } else {
      Err(DriveRefusal::Unreadable)
    }
  }

  /// `check_authz` (`commit.c` 243-262) by A-606's rules or live Slates `SvnPolicy`: read, write,
  /// or delete at `path`, and beneath it when `recursive`.
  fn check_authz(&self, path: &str, kind: CheckKind, recursive: bool) -> Result<(), DriveRefusal> {
    let Some(rules) = self.setup.rules.as_ref() else {
      return Ok(());
    };
    let at = RepositoryPath::new(path.as_bytes()).map_err(|_| DriveRefusal::PathSyntax {
      path: path.to_owned(),
    })?;
    let allowed = match kind {
      CheckKind::Read => rules.may_read(at, recursive),
      CheckKind::Write => rules.may_write(at, recursive),
      CheckKind::Delete => rules.may_delete(at, recursive),
    };
    match (kind, allowed) {
      (_, true) => Ok(()),
      (CheckKind::Read, false) => Err(DriveRefusal::Unreadable),
      (CheckKind::Write | CheckKind::Delete, false) => Err(DriveRefusal::Unwritable),
    }
  }

  /// A file's first change: its write checked once (`checked_write`, `commit.c` 573-579 and 659-665).
  fn check_written(&mut self, token: &[u8], path: &str) -> Result<(), DriveRefusal> {
    if matches!(
      self.tokens.get(token),
      Some(Baton::File(File { checked: true, .. }))
    ) {
      return Ok(());
    }
    self.check_authz(path, CheckKind::Write, false)?;
    if let Some(Baton::File(file)) = self.tokens.get_mut(token) {
      file.checked = true;
    }
    Ok(())
  }

  /// Whether `token` was presented by this commit, probing the O(log N) compact key for `path`
  /// first before checking cross-path presented tokens (`lock.c` `verify_lock`).
  fn has_presented_token(&self, path: &str, token: &str) -> bool {
    let key = compact_lock_key(&self.setup.base_path, path);
    self
      .presented_locks
      .get(key)
      .is_some_and(|held| held.as_str() == token)
      || self
        .presented_locks
        .values()
        .any(|held| held.as_str() == token)
  }

  /// A path's locks met as FSFS meets them at a call (`svn_fs_fs__allow_locked_operation`): at or
  /// beneath it when `recursive`, its own otherwise, checked directly against `presented_locks`
  /// without cloning `CommitLocks` per operation (`A-947` Round-25 `R24-W3`).
  fn check_lock(&self, locks: &LockTable, path: &str, recursive: bool) -> Result<(), DriveRefusal> {
    let mut met: Vec<&crate::lock::Lock> = if recursive {
      locks.get_locks(path, crate::lock::Depth::Infinity, self.setup.now)
    } else {
      locks.get_lock(path, self.setup.now).into_iter().collect()
    };
    if met.len() > 1 {
      met.sort_by(|first, second| {
        first
          .path
          .split(SEPARATOR)
          .cmp(second.path.split(SEPARATOR))
      });
    }
    let user = self.setup.locks.user.as_deref();
    for lock in met {
      let Some(user) = user else {
        return Err(
          CommitRefusal::Locked(LockRefusal::NoUser {
            path: Some(lock.path.clone()),
          })
          .into(),
        );
      };
      if user != lock.owner {
        return Err(
          CommitRefusal::Locked(LockRefusal::OwnerMismatch {
            path: lock.path.clone(),
            owner: lock.owner.clone(),
          })
          .into(),
        );
      }
      if !self.has_presented_token(&lock.path, lock.token.as_str()) {
        return Err(
          CommitRefusal::Locked(LockRefusal::TokenNotPresented {
            path: lock.path.clone(),
          })
          .into(),
        );
      }
    }
    Ok(())
  }

  /// The transaction's node at `path`, as its rows leave it over the index at the base (module documentation).
  fn view(&self, index: &Index, path: &str) -> Result<Option<View>, DriveRefusal> {
    let changed_beneath = self.changed_beneath(path);
    let Some(row) = self.rows.get(path) else {
      let found = self.beneath_rows(index, path)?;
      return Ok(found.map(|view| View {
        created: if changed_beneath { None } else { view.created },
        ..view
      }));
    };
    let under = match (row.action, &row.copy_from) {
      (Action::Delete, _) => return Ok(None),
      (Action::Add | Action::Replace, None) => None,
      (Action::Add | Action::Replace, Some(source)) => index
        .node(&source.path, source.revision)?
        .map(|node| View::of(&node)),
      (Action::Modify, _) => self.beneath_rows(index, path)?,
    };
    let kind = under.map_or(row.kind, |under| under.kind);
    Ok(Some(View {
      kind,
      created: None,
      text: row.text.or_else(|| under.and_then(|under| under.text)),
      properties: row
        .properties
        .or_else(|| under.map(|under| under.properties))
        .unwrap_or(PropertyList::Empty),
    }))
  }

  /// The node at `path` that the rows of the directories above it leave, the path's own row aside: hidden by the
  /// nearest deleted or fresh directory, read through the nearest copied one, else the base's.
  fn beneath_rows(&self, index: &Index, path: &str) -> Result<Option<View>, DriveRefusal> {
    let mut ancestor = path;
    while let Some(end) = ancestor.rfind(SEPARATOR) {
      ancestor = if end == 0 {
        ROOT
      } else {
        ancestor.get(..end).unwrap_or(ROOT)
      };
      if let Some(row) = self.rows.get(ancestor) {
        match (row.action, &row.copy_from) {
          (Action::Delete, _) | (Action::Add | Action::Replace, None) => return Ok(None),
          (Action::Add | Action::Replace, Some(source)) => {
            if row.kind != NodeKind::Directory {
              return Ok(None);
            }
            let rest = path.get(ancestor.len()..).unwrap_or_default();
            let inside = joined(&source.path, rest.trim_start_matches(SEPARATOR));
            return Ok(
              index
                .node(&inside, source.revision)?
                .map(|node| View::of(&node)),
            );
          }
          (Action::Modify, _) => {}
        }
      }
      if ancestor == ROOT {
        break;
      }
    }
    Ok(index.node(path, self.base)?.map(|node| View::of(&node)))
  }

  /// Whether the drive changed anything at or beneath `path`, which FSFS has made mutable.
  fn changed_beneath(&self, path: &str) -> bool {
    if path == ROOT {
      return !self.rows.is_empty();
    }
    let beneath = format!("{path}{SEPARATOR}");
    self
      .rows
      .range(beneath.clone()..)
      .next()
      .is_some_and(|(row, _)| row.starts_with(&beneath))
  }

  /// An editor path joined to the session's (`svn_relpath_canonicalize`, `svn_fspath__join`).
  fn full_path(&self, path: &[u8]) -> Result<String, DriveRefusal> {
    let Ok(path) = std::str::from_utf8(path) else {
      return Err(DriveRefusal::PathSyntax {
        path: String::from_utf8_lossy(path).into_owned(),
      });
    };
    Ok(joined(&self.setup.base_path, &relative(path)))
  }

  /// A directory token's directory, or the connection's end (`editorp.c` `lookup_token`).
  fn directory(&self, token: &[u8]) -> Result<&Directory, Stop> {
    match self.tokens.get(token) {
      Some(Baton::Directory(directory)) => Ok(directory),
      _ => Err(Stop::Close),
    }
  }

  /// A file token's file, or the connection's end (`editorp.c` `lookup_token`).
  fn file(&self, token: &[u8]) -> Result<&File, Stop> {
    match self.tokens.get(token) {
      Some(Baton::File(file)) => Ok(file),
      _ => Err(Stop::Close),
    }
  }
}

/// An `add-dir` or `add-file`'s parameters.
struct Added<'a> {
  /// The path, relative to the session.
  path: &'a [u8],
  /// The directory's token.
  parent: &'a [u8],
  /// The new token.
  child: &'a [u8],
  /// The copy's source.
  copied_from: Option<CopiedFrom<'a>>,
  /// The node's kind.
  kind: NodeKind,
}

/// What a command reads besides the drive: the index, the green and the lock table, each the owner's as the command
/// arrives.
struct World<'w, G: ?Sized> {
  /// The index.
  index: &'w Index,
  /// The green.
  green: &'w G,
  /// The lock table.
  locks: &'w LockTable,
  /// Where its new texts go.
  texts: &'w dyn TextSink,
}

/// What a command came to.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
  /// Taken.
  Taken,
  /// `abort-edit`.
  Aborted,
  /// `close-edit`, accepted.
  Accepted(Box<Work>),
  /// Waiting for a hook.
  Hook(Due),
}

/// A deletion's row.
fn deletion(path: &str, kind: NodeKind) -> ChangedPath {
  ChangedPath {
    path: path.to_owned(),
    action: Action::Delete,
    kind,
    copy_from: None,
    text: None,
    properties: None,
    mergeinfo_modified: false,
  }
}

/// Reads every whole part of a delta's pending bytes, applying each window to `source` into one window's room, taking
/// its new bytes into the digests and the name, and handing them to `texts` at once (§4.17.1 rule 1: the drive holds a
/// window, never the text).
fn read_windows(
  delta: &mut Delta,
  source: &[u8],
  texts: &dyn TextSink,
) -> Result<(), DriveRefusal> {
  let mut consumed_total = 0_usize;
  loop {
    let rest = delta.pending.get(consumed_total..).unwrap_or_default();
    match delta.decoder.decode(rest)? {
      Decoded::Header { consumed, .. } => consumed_total = consumed_total.saturating_add(consumed),
      Decoded::Window { window, consumed } => {
        let offset =
          usize::try_from(window.source_offset).map_err(|_| SvndiffError::SourceShort)?;
        let view = source.get(offset..).unwrap_or_default();
        delta.window.clear();
        svndiff::apply(&window, view, &mut delta.window)?;
        delta.digests.update(&delta.window)?;
        delta.namer.update(&delta.window);
        texts
          .append(delta.staged, &delta.window)
          .map_err(DriveRefusal::from)?;
        let made = u64::try_from(delta.window.len()).map_err(|_| SvndiffError::SourceShort)?;
        delta.size = delta.size.saturating_add(made);
        consumed_total = consumed_total.saturating_add(consumed);
      }
      Decoded::NeedMore { .. } => break,
    }
  }
  delta
    .pending
    .drain(..consumed_total.min(delta.pending.len()));
  Ok(())
}

/// `svn_repos__validate_new_path` (`repos.c` 2097; `path.c` `svn_path_check_valid`): an added path holds no control
/// character.
fn validate_new_path(path: &[u8]) -> Result<(), DriveRefusal> {
  match path.iter().find(|byte| byte.is_ascii_control()) {
    Some(&byte) => Err(DriveRefusal::ControlCharacter {
      byte,
      path: path.to_vec(),
    }),
    None => Ok(()),
  }
}

/// A path as `svn_path_illegal_path_escape` writes it in a message: each control character as `\` and three octal
/// digits (`path.c`).
fn escaped(path: &[u8]) -> String {
  let mut out = Vec::with_capacity(path.len());
  for &byte in path {
    if byte.is_ascii_control() {
      out.extend_from_slice(format!("\\{byte:03o}").as_bytes());
    } else {
      out.push(byte);
    }
  }
  String::from_utf8_lossy(&out).into_owned()
}

/// `svn_repos_fs_change_node_prop`'s checks before FSFS's (`fs-wrap.c` 327-338): `svn:mergeinfo` verified, then
/// `svn_repos__validate_prop` (202-263). A deletion is never refused.
fn validate_property(path: &str, name: &[u8], value: Option<&[u8]>) -> Result<(), DriveRefusal> {
  if let Some(value) = value
    && name == MERGEINFO
  {
    verify_mergeinfo(path, value)?;
  }
  validate_prop(name, value)
}

/// `svn_repos__validate_prop` (`fs-wrap.c` 202-263), which a node's property change meets and so does every revision
/// property `open-root` begins the transaction with (`svn_repos_fs_change_txn_props`, 344-357): a deletion never
/// refused; a property `svn:wc:` or `svn:entry:` never stored; an `svn:` value UTF-8 without a carriage return, and
/// `svn:date` a date.
fn validate_prop(name: &[u8], value: Option<&[u8]>) -> Result<(), DriveRefusal> {
  let Some(value) = value else {
    return Ok(());
  };
  let named = || String::from_utf8_lossy(name).into_owned();
  if name.starts_with(WC_PREFIX) || name.starts_with(ENTRY_PREFIX) {
    return Err(DriveRefusal::NotRegular { name: named() });
  }
  if !name.starts_with(SVN_PREFIX) {
    return Ok(());
  }
  if std::str::from_utf8(value).is_err() {
    return Err(DriveRefusal::NotUtf8 { name: named() });
  }
  let c_string = value.split(|byte| *byte == NUL).next().unwrap_or_default();
  if c_string.contains(&CARRIAGE_RETURN) {
    return Err(DriveRefusal::NonLf { name: named() });
  }
  if name == REVISION_DATE && !is_date(c_string) {
    return Err(DriveRefusal::BadDate);
  }
  Ok(())
}

/// `svn_repos__validate_prop`'s refusal of revision property `name` set to `value` (none deletes it), as `svnserve`
/// writes it, outermost first: what a revision property's change meets before its hook (`svn_repos_fs_change_rev_prop4`,
/// A-702); none where the property validates.
pub(crate) fn revision_property_errors(
  name: &[u8],
  value: Option<&[u8]>,
) -> Option<Vec<(u32, String)>> {
  validate_prop(name, value)
    .err()
    .map(|refusal| property_errors(&refusal))
}

/// The errors `svnserve` writes for a property `validate_prop` refused, outermost first: one, or Subversion's chain.
fn property_errors(refusal: &DriveRefusal) -> Vec<(u32, String)> {
  match refusal {
    DriveRefusal::NonLf { name } => vec![
      (SVN_ERR_BAD_PROPERTY_VALUE, property_message(refusal)),
      (
        SVN_ERR_BAD_PROPERTY_VALUE_EOL,
        format!("Cannot accept non-LF line endings in '{name}' property"),
      ),
    ],
    DriveRefusal::BadDate => vec![
      (SVN_ERR_BAD_PROPERTY_VALUE, property_message(refusal)),
      (SVN_ERR_BAD_DATE, "Bogus date".to_owned()),
    ],
    other => vec![(other.subversion_code(), property_message(other))],
  }
}

/// The words of a property `validate_prop` refused (`fs-wrap.c` 202-263).
fn property_message(refusal: &DriveRefusal) -> String {
  match refusal {
    DriveRefusal::NotRegular { name } => format!(
      "Storage of non-regular property '{name}' is disallowed through the repository interface, and could indicate \
       a bug in your client"
    ),
    DriveRefusal::NotUtf8 { name } => {
      format!("Cannot accept '{name}' property because it is not encoded in UTF-8")
    }
    DriveRefusal::NonLf { .. } => "Invalid property value".to_owned(),
    DriveRefusal::BadDate => "Wrong or unexpected property value".to_owned(),
    other => format!("{other:?}"),
  }
}

/// `verify_mergeinfo` (`fs-wrap.c` 297-324): no NUL, then A-605's parser.
fn verify_mergeinfo(path: &str, value: &[u8]) -> Result<(), DriveRefusal> {
  if value.contains(&NUL) {
    return Err(DriveRefusal::MergeinfoTerminator {
      path: path.to_owned(),
    });
  }
  Mergeinfo::parse(value)
    .map(|_| ())
    .map_err(|refusal| DriveRefusal::MergeinfoInvalid {
      path: path.to_owned(),
      refusal,
    })
}

/// Whether `text` reads as a date the way `svn_time_from_cstring` reads one (`time.c`): `YYYY-MM-DDTHH:MM:SS.uuuuuuZ`,
/// each number `svn__strtoul`'s digits, then APR's check (`apr_time_exp_gmt_get`): a month from 1 to 12, and a time
/// not before 1970. The format `svn` stopped writing in 2002 is refused (module documentation).
fn is_date(text: &[u8]) -> bool {
  let mut fields = [0_i64; DATE_FIELDS];
  let mut rest = text;
  for (field, separator) in fields.iter_mut().zip(DATE_SEPARATORS) {
    let (value, after) = strtoul(rest);
    let Some((&next, after)) = after.split_first() else {
      return false;
    };
    if next != separator {
      return false;
    }
    *field = value;
    rest = after;
  }
  let [year, month, day, hour, minute, second, _] = fields;
  epoch_seconds([year, month, day], [hour, minute, second]).is_some_and(|seconds| seconds >= 0)
}

/// `svn__strtoul`'s leading decimal digits, wrapping as C's unsigned long does, then cast to `apr_int32_t` as `time.c`
/// casts them.
fn strtoul(text: &[u8]) -> (i64, &[u8]) {
  let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
  let (number, rest) = text.split_at_checked(digits).unwrap_or((text, &[]));
  let value = number.iter().fold(0_u64, |value, digit| {
    value
      .wrapping_mul(DECIMAL)
      .wrapping_add(u64::from(digit.wrapping_sub(b'0')))
  });
  let low = u32::try_from(value & u64::from(u32::MAX)).unwrap_or_default();
  (i64::from(i32::from_ne_bytes(low.to_ne_bytes())), rest)
}

/// The seconds since 1970 `apr_time_exp_get` computes for a date, or `None` for a month outside the year.
fn epoch_seconds(date: [i64; 3], [hour, minute, second]: [i64; 3]) -> Option<i64> {
  epoch_days(date)?
    .checked_mul(HOURS_PER_DAY)?
    .checked_add(hour)?
    .checked_mul(SIXTY)?
    .checked_add(minute)?
    .checked_mul(SIXTY)?
    .checked_add(second)
}

/// The days since 1970 `apr_time_exp_get` computes for a date, or `None` for a month outside the year.
fn epoch_days([year, month, day]: [i64; 3]) -> Option<i64> {
  let month = month.checked_sub(1)?;
  let offset = *DAY_OFFSET.get(usize::try_from(month).ok()?)?;
  let mut year = year.checked_sub(TM_YEAR_BASE)?;
  if month < 2 {
    year = year.checked_sub(1)?;
  }
  let centuries = year.checked_div(CENTURY)?;
  year
    .checked_mul(DAYS_PER_YEAR)?
    .checked_add(year.checked_div(LEAP_EVERY)?)?
    .checked_sub(centuries)?
    .checked_add(
      centuries
        .checked_add(CENTURY_LEAP_OFFSET)?
        .checked_div(LEAP_EVERY)?,
    )?
    .checked_add(offset)?
    .checked_add(day)?
    .checked_sub(1)?
    .checked_sub(EPOCH_DAYS)
}

/// Writes a failure with every error of its chain, outermost first, each with a release build's empty file and zero
/// line.
fn write_failure_errors(errors: &[(u32, String)], out: &mut Vec<u8>) -> Result<(), ItemError> {
  let items = errors.iter().map(|(code, message)| {
    Value::List(vec![
      Value::Number(u64::from(*code)),
      Value::String(message.as_bytes()),
      Value::String(b""),
      Value::Number(0),
    ])
  });
  write(
    &Value::List(vec![Value::Word(FAILURE), Value::List(items.collect())]),
    out,
  )
}

/// Writes a failure of one error.
fn write_failure_words(code: u32, message: &str, out: &mut Vec<u8>) -> Result<(), ItemError> {
  let error = Value::List(vec![
    Value::Number(u64::from(code)),
    Value::String(message.as_bytes()),
    Value::String(b""),
    Value::Number(0),
  ]);
  write(
    &Value::List(vec![Value::Word(FAILURE), Value::List(vec![error])]),
    out,
  )
}

mod texts;
pub use texts::{HeldTexts, StagedText, TextRefused, TextSink};

impl From<TextRefused> for DriveRefusal {
  fn from(refused: TextRefused) -> Self {
    match refused {
      TextRefused::Room { available } => DriveRefusal::NoRoom { available },
      TextRefused::Held | TextRefused::Unknown => DriveRefusal::TextRefused,
    }
  }
}

#[cfg(test)]
mod tests;
