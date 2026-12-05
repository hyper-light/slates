//! HTTPv2 commits (§4.17.4 item 5 "HTTP" and piece 13's write side; A-681 part C): what stock svn's `commit`, `mkdir`,
//! `copy`, `delete`, `import` and `propset` send over HTTP, answered as `mod_dav_svn` answers them, through the one
//! commit drive ra_svn's commits run ([`crate::commit::drive::Drive`], A-617).
//!
//! **The requests**, as ra_serf 1.15 sends them (`libsvn_ra_serf/commit.c`): a POST to `!svn/me` making the
//! transaction, its body the skel `( create-txn-with-props ( NAME VALUE ... ) )` (or `( create-txn )`), answered `201`
//! with `SVN-Txn-Name` (`posts/create_txn.c`); then, under the transaction's root `!svn/txr/NAME/PATH`, a PUT of each
//! file's text as svndiff (`X-SVN-Version-Name` naming an opened file's base revision, none for an added one;
//! `X-SVN-Base-Fulltext-MD5` and `X-SVN-Result-Fulltext-MD5` its checksums), a MKCOL of each added directory, a DELETE
//! of each deleted path (`X-SVN-Version-Name` its revision), a COPY of each copied path (`Destination` the
//! transaction path, the source a revision root's URL), a PROPPATCH of each node whose properties change; and last a
//! MERGE naming the transaction, which commits it, or a DELETE of `!svn/txn/NAME`, which aborts it.
//!
//! **The drive.** Each request becomes the editor commands ra_svn's client would send for it, handed to the drive
//! one at a time ([`Drive::edit`]), so every check, lock and refusal is the one ra_svn's commits meet: a path's parent
//! directories are opened once each (`open-dir`) and stay open until the MERGE closes them, deepest first, before
//! `close-edit`; a file is opened (`open-file` at the request's base revision, or with no revision where this
//! transaction added it) or added (`add-file`), its text applied as one delta whose chunks are the PUT's body, and
//! closed with the result checksum. A hook due is answered by the caller ([`Hooks`]), at once. A refusal is answered
//! with its first error, `dav_svn__convert_err`'s status, and ends the transaction: what follows is refused `404`, as
//! `mod_dav_svn` answers a transaction that no longer exists.
//!
//! A PUT's body is handed to the drive a run at a time as it arrives ([`DavCommit::begin_put`], [`DavCommit::put_chunk`],
//! [`DavCommit::end_put`]), as `mod_dav_svn` streams it into FSFS, so a commit never holds a body whole (§4.17.1 "A
//! push's intake").
//!
//! Stricter than `mod_dav_svn`, each stated: revision properties are taken from the POST alone (ra_serf 1.8
//! and later send them there; a PROPPATCH of `!svn/txn/NAME` is refused `501`).
//!
//! No I/O, no clock (the caller's instant in its setup), no randomness, no panic.

use std::collections::{BTreeMap, BTreeSet};

use super::locking::{HttpAnswer, convert_status, error_answer};
use super::xml::{Element, parse};
use super::{Bounds, CUSTOM_PROPS, DAV, DavRefusal, SVN_DAV, SVN_PROPS};
use crate::commit::drive::{
  Drive, DriveRefusal, Due, Edited, Green, SVN_ERR_FS_NOT_MUTABLE, SVN_ERR_REPOS_BAD_ARGS, Setup,
  TextSink, Work,
};
use crate::commit::edit::{CopiedFrom, EditCommand};
use crate::index::{Action, ContentIdentity, Index, NodeKind, PropertyPairs, Revision};
use crate::lock::LockTable;

/// `SVN_ERR_FS_NO_SUCH_TRANSACTION`: a request on a transaction that has ended.
/// Format: `svn_error_codes.h`.
const SVN_ERR_FS_NO_SUCH_TRANSACTION: u32 = 160_007;
/// `SVN_ERR_FS_NOT_FOUND`: a copy's source that does not exist.
/// Format: `svn_error_codes.h`.
const SVN_ERR_FS_NOT_FOUND: u32 = 160_013;
/// `SVN_ERR_UNSUPPORTED_FEATURE`: a request this site does not serve.
/// Format: `svn_error_codes.h`.
const SVN_ERR_UNSUPPORTED_FEATURE: u32 = 200_007;
/// `SVN_ERR_DAV_MALFORMED_DATA`: a body that cannot be read.
/// Format: `svn_error_codes.h`.
const SVN_ERR_DAV_MALFORMED_DATA: u32 = 175_009;
/// Created.
/// Format: RFC 9110 §15.3.2.
const HTTP_CREATED: u16 = 201;
/// No Content.
/// Format: RFC 9110 §15.3.5.
const HTTP_NO_CONTENT: u16 = 204;
/// Multi-Status.
/// Format: RFC 4918 §11.1.
const HTTP_MULTI_STATUS: u16 = 207;
/// Bad Request.
/// Format: RFC 9110 §15.5.1.
const HTTP_BAD_REQUEST: u16 = 400;
/// Not Found.
/// Format: RFC 9110 §15.5.5.
const HTTP_NOT_FOUND: u16 = 404;
/// Conflict.
/// Format: RFC 9110 §15.5.10.
const HTTP_CONFLICT: u16 = 409;
/// Internal Server Error.
/// Format: RFC 9110 §15.6.1.
const HTTP_INTERNAL_SERVER_ERROR: u16 = 500;
/// Not Implemented.
/// Format: RFC 9110 §15.6.2.
const HTTP_NOT_IMPLEMENTED: u16 = 501;
/// The token the edit's root is opened with.
/// Format: ra_svn's first directory token, `d0`.
const ROOT_TOKEN: &[u8] = b"d0";
/// `svn:author`, which the principal's name replaces (`serve.c` 1526-1541).
/// Format: `svn_props.h` `SVN_PROP_REVISION_AUTHOR`.
const REVISION_AUTHOR: &[u8] = b"svn:author";
/// `svn:date`, which the commit step stamps.
/// Format: `svn_props.h` `SVN_PROP_REVISION_DATE`.
const REVISION_DATE: &[u8] = b"svn:date";
/// The prefix a property in Subversion's namespace is named by.
/// Format: `svn_props.h` `SVN_PROP_PREFIX`.
const SVN_PREFIX: &str = "svn:";
/// The scheme every Subversion lock token is written in (`svn_fs_fs__generate_lock_token`).
/// Format: RFC 4918 §20's `opaquelocktoken` URI scheme.
const LOCK_TOKEN_SCHEME: &str = "opaquelocktoken:";
/// The negation keyword inside an RFC 4918 §10.4.2 `If` condition list (`Condition = ["Not"] ...`).
/// Format: RFC 4918 §10.4.2.
const IF_NOT_KEYWORD: &str = "Not";
/// The attribute naming a property value's encoding.
/// Format: `dav_svn__encode_xml`'s `V:encoding` (`SVN_DAV_PROP_NS_DAV`).
const ENCODING: &str = "encoding";

/// What a commit's drive reads: the index, the green and the locks as they stand for this request.
pub struct World<'a, G: ?Sized> {
  /// The index.
  pub index: &'a Index,
  /// The green.
  pub green: &'a G,
  /// The locks.
  pub locks: &'a LockTable,
}

/// The caller's answer to a hook due: passed, or its errors, outermost first.
pub type Hooks<'h> = &'h dyn Fn(&Due) -> Result<(), Vec<(u32, String)>>;

/// A PUT's text and headers.
#[derive(Clone, Copy, Debug)]
pub struct Put<'a> {
  /// The svndiff body.
  pub body: &'a [u8],
  /// `X-SVN-Base-Fulltext-MD5`.
  pub base_md5: Option<&'a str>,
  /// `X-SVN-Result-Fulltext-MD5`.
  pub result_md5: Option<&'a str>,
  /// `X-SVN-Version-Name`: an opened file's base revision.
  pub version_name: Option<u64>,
}

/// One non-negated lock token parsed from an RFC 4918 §10.4 `If` header (`A-947` Round-18
/// `R17-W2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentedIfToken<'a> {
  /// The `<Resource-Tag>` URI preceding the condition list, or `None` for a no-tag list (which
  /// applies to the request's own target path).
  pub resource: Option<&'a str>,
  /// The `<opaquelocktoken:...>` state token inside a non-negated condition.
  pub token: &'a str,
}

/// Refusal when an RFC 4918 §10.4 `If` header is syntactically malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedIfHeader;

/// What a MERGE came to.
#[derive(Debug)]
pub enum Merged {
  /// The work the verdict accepted, with the sink holding its texts: the caller commits it, reading its texts from the
  /// sink, and answers with [`super::response::merge`].
  Accepted(Box<Work>, Box<dyn TextSink>),
  /// Refused: this is the answer.
  Refused(HttpAnswer),
}

/// How far a MERGE went before its caller's hook (A-733): stopped at pre-commit, which the caller runs and answers with
/// [`DavCommit::resume_merge`]; or ended.
#[derive(Debug)]
pub enum MergeStep {
  /// pre-commit is due.
  Hook(Due),
  /// The MERGE ended.
  Done(Merged),
}

/// One editor command's step as far as its hook (A-733): what it made, or the hook due, which the caller runs and
/// answers with the drive's resume.
enum EditStep {
  /// What it made.
  Done(Edited),
  /// A hook is due.
  Hook(Due),
}

/// What a PUT's run made of its delta ([`DavCommit::put_chunk`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chunked {
  /// Taken.
  Taken,
  /// Waiting for its base, which the green holds no bytes of now (`Due::Text`): the caller brings it back and answers
  /// with [`DavCommit::resume_chunk`], which takes the run again; nothing of the run is taken meanwhile.
  Wants(ContentIdentity),
}

/// The revision properties a POST's skel names (`create_txn.c`: `( create-txn-with-props ( NAME VALUE ... ) )` or
/// `( create-txn )`), each name once, `svn:author` and `svn:date` dropped (the principal's and the commit's own), then
/// `svn:author` set to `user` where one is named; refused where the skel is malformed.
///
/// # Errors
/// [`DavRefusal::Malformed`] for a body that is no such skel.
pub fn transaction_properties(
  body: &[u8],
  user: Option<&str>,
) -> Result<PropertyPairs, DavRefusal> {
  let malformed = || DavRefusal::Malformed {
    element: "create-txn",
    text: String::from_utf8_lossy(body).into_owned(),
  };
  let skel = Skel::parse(body).ok_or_else(malformed)?;
  let Skel::List(items) = skel else {
    return Err(malformed());
  };
  let mut properties = BTreeMap::new();
  match items.as_slice() {
    [Skel::Atom(word)] if word.as_slice() == b"create-txn" => {}
    [Skel::Atom(word), Skel::List(pairs)] if word.as_slice() == b"create-txn-with-props" => {
      for pair in pairs.chunks(2) {
        let [Skel::Atom(name), Skel::Atom(value)] = pair else {
          return Err(malformed());
        };
        properties.insert(name.clone(), value.clone());
      }
    }
    _ => return Err(malformed()),
  }
  properties.remove(REVISION_AUTHOR);
  properties.remove(REVISION_DATE);
  if let Some(user) = user {
    properties.insert(REVISION_AUTHOR.to_vec(), user.as_bytes().to_vec());
  }
  Ok(properties.into_iter().collect())
}

/// The POST's answer (`create_txn.c`): `201` naming the transaction.
pub fn created(transaction: &str) -> HttpAnswer {
  HttpAnswer {
    status: HTTP_CREATED,
    headers: vec![("SVN-Txn-Name", transaction.to_owned())],
    body: Vec::new(),
  }
}

/// The answer to a request on a transaction that has ended or never was (`mod_dav_svn`'s "No such transaction").
pub fn no_such_transaction(transaction: &str) -> HttpAnswer {
  error_answer(
    HTTP_NOT_FOUND,
    true,
    SVN_ERR_FS_NO_SUCH_TRANSACTION,
    &format!("No such transaction '{transaction}'"),
  )
}

/// One HTTPv2 transaction's drive (the module doc).
pub struct DavCommit {
  /// The commit drive.
  drive: Drive,
  /// The repository's root URL, which a copy's source is named beneath.
  repository_url: String,
  /// The directories open, by path from the root (`""` the root), each with its token.
  directories: BTreeMap<String, Vec<u8>>,
  /// The paths this transaction added, files and directories.
  added: BTreeSet<String>,
  /// The tokens handed out.
  tokens: u64,
  /// Whether the transaction has ended: refused, aborted or merged.
  over: bool,
  /// The PUT whose text is being taken, between its body's runs ([`DavCommit::begin_put`]).
  putting: Option<Putting>,
  /// Monotonic identifier assigned to each streaming PUT so stale/concurrent requests cannot
  /// cross-feed chunks or abandon another PUT (`A-947` Round 19 `R18-W1`).
  next_put_id: u64,
  /// Where its new texts go, a window at a time (§4.17.1 rule 1; [`TextSink`]): the caller's, handed back with the
  /// accepted work, dropped with a commit that ends otherwise.
  texts: Box<dyn TextSink>,
  /// The DeltaV v1 activity it is, for a client without HTTPv2 (A-766 part 2, [`super::activity`]); none over HTTPv2.
  activity: Option<String>,
  /// The paths a DeltaV v1 client checked out, each with the revision of the version resource it checked out: what
  /// HTTPv2 sends as `X-SVN-Version-Name`, the base a later request on the working resource is judged against.
  checked_out: BTreeMap<String, Revision>,
}

/// A PUT whose delta is open: its monotonic identifier, its file's token, its path, whether it
/// adds the file, and the result checksum its close is judged by.
#[derive(Debug)]
struct Putting {
  /// Monotonic PUT identifier allocated by [`DavCommit::begin_put`].
  id: u64,
  /// The file's token.
  file: Vec<u8>,
  /// The editor's path.
  path: String,
  /// Whether this PUT adds the file.
  adds: bool,
  /// `X-SVN-Result-Fulltext-MD5`.
  result_md5: Option<String>,
}

/// A PUT's headers, which open its file before its body's first run (the module doc).
#[derive(Clone, Copy, Debug)]
pub struct PutStart<'a> {
  /// `X-SVN-Base-Fulltext-MD5`.
  pub base_md5: Option<&'a str>,
  /// `X-SVN-Result-Fulltext-MD5`.
  pub result_md5: Option<&'a str>,
  /// `X-SVN-Version-Name`: an opened file's base revision.
  pub version_name: Option<u64>,
}

impl std::fmt::Debug for DavCommit {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("DavCommit")
      .field("transaction", &self.drive.pending().transaction)
      .field("directories", &self.directories)
      .field("added", &self.added)
      .field("over", &self.over)
      .finish_non_exhaustive()
  }
}

impl DavCommit {
  /// Whether the transaction is open and actively accepting new edit mutations (`!self.over`,
  /// `self.drive.is_driving()`, and no streaming PUT active, `A-947` Round 16 `R15-B2`, Round 19
  /// `R18-W1`).
  pub fn is_driving(&self) -> bool {
    !self.over && self.drive.is_driving() && self.putting.is_none()
  }

  /// Whether this transaction is idle between client requests and eligible for idle-bound reaping
  /// (ended, or `Phase::Driving` with no active streaming PUT; never while awaiting a server-side
  /// hook, a text-base bring-back, or an active streaming PUT, `A-947` Round 21 `R20-W3`).
  pub fn is_idle_reapable(&self) -> bool {
    self.over || self.drive.is_closed() || (self.drive.is_driving() && self.putting.is_none())
  }

  /// Whether this transaction is open and currently streaming the PUT identified by `put_id`
  /// (`A-947` Round 19 `R18-W1`).
  pub fn is_putting(&self, put_id: u64) -> bool {
    !self.over
      && !self.drive.is_closed()
      && self
        .putting
        .as_ref()
        .is_some_and(|putting| putting.id == put_id)
  }

  /// Refusal returned when a transaction is paused in a hook, streaming PUT, or text-base wait
  /// (`409 Conflict`, `SVN_ERR_FS_NOT_MUTABLE`).
  fn not_mutable(&self) -> HttpAnswer {
    error_answer(
      HTTP_CONFLICT,
      true,
      SVN_ERR_FS_NOT_MUTABLE,
      &format!(
        "Transaction '{}' is not mutable",
        self.drive.pending().transaction
      ),
    )
  }

  /// Verifies the transaction is open and mutable: ended transactions answer `404 No such
  /// transaction` (`160007`), while transactions paused in a hook, text-base wait, or active
  /// streaming PUT answer `409 Conflict` (`160019`, `SVN_ERR_FS_NOT_MUTABLE`) without aborting or
  /// mutating the in-flight operation (`A-947` Round 16 `R15-B2`, Round 19 `R18-W1`).
  ///
  /// # Errors
  /// Returns `404` when ended or `409` when paused outside `Phase::Driving` or mid-PUT.
  pub fn check_mutable(&self) -> Result<(), HttpAnswer> {
    if self.over || self.drive.is_closed() {
      return Err(no_such_transaction(self.drive.pending().transaction));
    }
    if !self.drive.is_driving() || self.putting.is_some() {
      return Err(self.not_mutable());
    }
    Ok(())
  }

  /// Names this transaction DeltaV v1's `activity` (MKACTIVITY, A-766 part 2; reserved atomically
  /// at `begin_commit` time before `start-commit` runs so concurrent `MKACTIVITY` calls cannot
  /// evict an in-flight reservation, `A-947` Round 21 `R20-S1`): requests on the activity's
  /// working resources find it by that name.
  pub fn set_activity(&mut self, activity: &str) {
    if !self.over && !self.drive.is_closed() {
      self.activity = Some(activity.to_owned());
    }
  }

  /// The DeltaV v1 activity this transaction is, if it is one.
  pub fn activity(&self) -> Option<&str> {
    self.activity.as_deref()
  }

  /// Records a DeltaV v1 CHECKOUT of the version resource at `path` in `revision` (`version.c` `dav_svn__checkout`):
  /// the base later requests on its working resource are judged against, as HTTPv2's `X-SVN-Version-Name`. Charges
  /// newly recorded entries against `setup.room` before inserting (`A-947` Round 23 `R22-S3`).
  ///
  /// # Errors
  /// Returns `404` when ended, `409` when paused outside `Phase::Driving`, or `413` when `setup.room` is exceeded.
  pub fn check_out(&mut self, path: &str, revision: Revision) -> Result<(), HttpAnswer> {
    self.check_mutable()?;
    if !self.checked_out.contains_key(path) {
      let bytes = path.len().saturating_add(core::mem::size_of::<Revision>());
      self
        .drive
        .charge_meta_held(bytes)
        .map_err(|err| refusal(err.subversion_code(), &self.drive.message(&err)))?;
    }
    self.checked_out.insert(path.to_owned(), revision);
    Ok(())
  }

  /// Raises the transaction's commit-wide metadata room (`>= setup.room`, `A-947` Round-25 `R24-W3`).
  pub fn set_meta_room(&mut self, meta_room: usize) {
    self.drive.set_meta_room(meta_room);
  }

  /// The revision the version resource at `path` was checked out in, if it was.
  pub fn checked_out(&self, path: &str) -> Option<Revision> {
    self.checked_out.get(path).copied()
  }

  /// A DeltaV v1 PROPPATCH of the activity's working baseline (`!svn/wbl/ID/REV`; ra_serf's `open_root` sends the
  /// commit's revision properties there): validates mutability and every property via `validate_prop`
  /// atomically before mutating ([`DavCommit::change_revision_properties`]), answered as a node's
  /// PROPPATCH is (`A-947` Round 16 `R15-B2`).
  pub fn proppatch_revision_properties(&mut self, (body, bounds): (&[u8], &Bounds)) -> HttpAnswer {
    if let Err(refused) = self.check_mutable() {
      return refused;
    }
    let changes = match property_changes(body, bounds) {
      Ok(changes) => changes,
      Err(_) => {
        return error_answer(
          HTTP_BAD_REQUEST,
          true,
          SVN_ERR_DAV_MALFORMED_DATA,
          "The PROPPATCH body could not be read",
        );
      }
    };
    if let Err(refused) = self.change_revision_properties(&changes) {
      return refused;
    }
    proppatched(&changes)
  }

  /// Applies revision-property `changes` (`Some(value)` sets, `None` removes) in XML document
  /// order on the transaction (`deadprops.c` on a working baseline: `svn_repos_fs_change_txn_prop`):
  /// validates mutability and every property via `validate_prop` atomically before updating;
  /// `svn:author` is the principal's and stays (`A-947` Round 16 `R15-B2`, Round 17 `R16-S4`).
  ///
  /// # Errors
  /// Returns `404` when ended, `409` (`160019`) when paused outside `Phase::Driving`, or `400`
  /// with the typed `validate_prop` error code (`165002` / `125005`) on forbidden/invalid values.
  pub fn change_revision_properties(
    &mut self,
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
  ) -> Result<(), HttpAnswer> {
    self.check_mutable()?;
    self
      .drive
      .change_revision_properties(changes)
      .map_err(|err| {
        let default = match err {
          DriveRefusal::NotMutable => HTTP_CONFLICT,
          _ => HTTP_BAD_REQUEST,
        };
        let code = err.subversion_code();
        error_answer(
          convert_status(code, default),
          true,
          code,
          &self.drive.message(&err),
        )
      })
  }

  /// Begins a transaction over `world` with `setup` (its revision properties from [`transaction_properties`]): the
  /// edit's root opened at the youngest, start-commit answered by `hooks`.
  ///
  /// # Errors
  /// The answer to the POST where the drive refused it.
  pub fn begin<G: Green + ?Sized>(
    setup: Setup,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    texts: Box<dyn TextSink>,
  ) -> Result<Self, HttpAnswer> {
    let (mut commit, due) = Self::begin_hooked(setup, world, texts)?;
    if let Some(due) = due {
      commit.resume_begin(world, hooks(&due))?;
    }
    Ok(commit)
  }

  /// Begins a transaction as [`DavCommit::begin`] does, as far as start-commit (A-733): the commit, and start-commit's
  /// due where the drive stopped for it, which the caller runs and answers with [`DavCommit::resume_begin`].
  ///
  /// # Errors
  /// The answer to the POST where the drive refused it.
  pub fn begin_hooked<G: Green + ?Sized>(
    setup: Setup,
    world: &World<'_, G>,
    texts: Box<dyn TextSink>,
  ) -> Result<(Self, Option<Due>), HttpAnswer> {
    let repository_url = setup.repository_url.clone();
    let drive = Drive::try_new(setup).map_err(|err| {
      refusal(
        err.subversion_code(),
        "The client request size exceeds the configured limit",
      )
    })?;
    let mut commit = Self {
      texts,
      repository_url,
      drive,
      directories: BTreeMap::new(),
      added: BTreeSet::new(),
      tokens: 0,
      over: false,
      putting: None,
      next_put_id: 0,
      activity: None,
      checked_out: BTreeMap::new(),
    };
    let opened = commit.edit_until_hook_with(
      world,
      &EditCommand::OpenRoot {
        revision: None,
        root: ROOT_TOKEN,
      },
      HTTP_BAD_REQUEST,
    )?;
    match opened {
      EditStep::Hook(due) => Ok((commit, Some(due))),
      EditStep::Done(edited) => {
        commit.root_opened(edited)?;
        Ok((commit, None))
      }
    }
  }

  /// Answers the start-commit the begun transaction stopped for (A-733): the root opened, or the POST's refusal.
  ///
  /// # Errors
  /// The answer to the POST where the hook or the drive refused it.
  pub fn resume_begin<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Result<(), HttpAnswer> {
    match self.resume_until_hook(world, answer)? {
      EditStep::Done(edited) => self.root_opened(edited),
      // `open-root` meets one hook alone: a second is no step this drive takes.
      EditStep::Hook(_) => {
        self.over = true;
        Err(no_such_transaction(self.drive.pending().transaction))
      }
    }
  }

  /// The root's `open-root` made `edited`: the root kept open until the MERGE, or the transaction ended.
  fn root_opened(&mut self, edited: Edited) -> Result<(), HttpAnswer> {
    if edited != Edited::Taken {
      self.over = true;
      return Err(no_such_transaction(self.drive.pending().transaction));
    }
    self.directories.insert(String::new(), ROOT_TOKEN.to_vec());
    Ok(())
  }

  /// Whether the transaction has ended.
  pub fn over(&self) -> bool {
    self.over
  }

  /// The revision the transaction was begun on: what its hooks' pending view names (A-733).
  pub fn pending_base(&self) -> Revision {
    self.drive.pending().base
  }

  /// The lock tokens the transaction presented, each by its repository path, as `mod_dav_svn` hands them to the
  /// filesystem (`svn_fs_access_add_lock_token2`) and so to pre-commit's standard input (A-733).
  pub fn pending_tokens(&self) -> Vec<(String, String)> {
    let pending = self.drive.pending();
    pending
      .presented
      .iter()
      .map(|(key, token)| {
        let mut full = String::new();
        crate::commit::drive::full_lock_path_into(pending.base_path, key, &mut full);
        (full, token.clone())
      })
      .collect()
  }

  /// The changed-path rows accumulated in this transaction so far, used to authorize commits
  /// against live policy before invoking `pre-commit` while the transaction stays open (`A-947`
  /// Round 15 `R14-S1`).
  pub fn pending_changes(&self) -> Vec<crate::index::ChangedPath> {
    self.drive.pending().rows.values().cloned().collect()
  }

  /// Whether the transaction keeps its presented locks (`X-SVN-Options: keep-locks`, `A-947`
  /// Round 17 `R16-B2`).
  pub fn pending_keep_locks(&self) -> bool {
    self.drive.pending().keep_locks
  }

  /// Atomically validates mutability and live `CommitRules` write or delete authorization for
  /// every `(path, token)` pair BEFORE recording any lock token on the transaction (`A-947`
  /// Round 19 `R18-S1`).
  ///
  /// # Errors
  /// Returns the DAV refusal answer (`404`/`409`/`403`/`400`) with zero tokens recorded.
  pub fn present_all(&mut self, tokens: &[(String, String)]) -> Result<(), HttpAnswer> {
    self.check_mutable()?;
    self
      .drive
      .present_dav_locks(tokens)
      .map_err(|err| refusal(err.subversion_code(), &self.drive.message(&err)))
  }

  /// Presents a lock's `token` for the transaction path `path` (an `If` header's, or a MERGE's `S:lock-token-list`,
  /// A-681), enforcing live `CommitRules` write or delete authorization on `path` before recording the token (`A-947`
  /// Round 15 `R14-B4`).
  ///
  /// # Errors
  /// Returns the DAV refusal answer (`404`/`409`/`403`/`400`) when the transaction is not mutable
  /// or the principal may not present a lock token at `path`.
  pub fn present(&mut self, path: &str, token: &str) -> Result<(), HttpAnswer> {
    self.present_all(&[(path.to_owned(), token.to_owned())])
  }

  /// Whether the commit keeps the locks it presented (`X-SVN-Options: keep-locks`), as the MERGE asks.
  ///
  /// # Errors
  /// Returns `404` when ended or `409` (`160019`) when paused outside `Phase::Driving`.
  pub fn keep_locks(&mut self, keep: bool) -> Result<(), HttpAnswer> {
    self.check_mutable()?;
    self.drive.keep_locks(keep).map_err(|err| {
      error_answer(
        HTTP_CONFLICT,
        true,
        err.subversion_code(),
        &self.drive.message(&err),
      )
    })
  }

  /// Replaces the transaction's compiled commit authorization rules with a fresh live snapshot.
  pub fn set_rules(&mut self, rules: Option<crate::commit::drive::CommitRules>) {
    self.drive.set_rules(rules);
  }

  /// Parses an RFC 4918 §10.4 `If` header into its non-negated `opaquelocktoken:` state tokens
  /// paired with their optional `<Resource-Tag>` URI (`A-947` Round-18 `R17-W2`).
  ///
  /// # Errors
  /// Returns [`MalformedIfHeader`] if the header mixes tagged and no-tag lists, leaves tags,
  /// lists, state tokens, or entity tags unclosed/empty, or contains unexpected tokens.
  pub fn if_lock_tokens(header: &str) -> Result<Vec<PresentedIfToken<'_>>, MalformedIfHeader> {
    let mut cursor = IfCursor { rest: header };
    cursor.skip_ws();
    if cursor.rest.is_empty() {
      return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if cursor.rest.starts_with('(') {
      cursor.parse_untagged_lists(&mut out)?;
    } else if cursor.rest.starts_with('<') {
      cursor.parse_tagged_lists(&mut out)?;
    } else {
      return Err(MalformedIfHeader);
    }
    Ok(out)
  }

  /// A PUT of `path`'s text (the module doc): `201` for a file this request adds, `204` for one it changes.
  pub fn put<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    put: &Put<'_>,
  ) -> HttpAnswer {
    self
      .put_file(world, hooks, &relpath(path), put)
      .unwrap_or_else(|refused| refused)
  }

  /// A MKCOL of `path`: the directory added, open until the MERGE; `201`.
  pub fn mkcol<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
  ) -> HttpAnswer {
    if let Err(refused) = self.check_mutable() {
      return refused;
    }
    let path = relpath(path);
    self
      .add_directory(world, hooks, &path, None)
      .map(|()| bare(HTTP_CREATED))
      .unwrap_or_else(|refused| refused)
  }

  /// A DELETE of `path` at `revision` (`X-SVN-Version-Name`); `204`.
  pub fn delete<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    revision: Option<u64>,
  ) -> HttpAnswer {
    if let Err(refused) = self.check_mutable() {
      return refused;
    }
    let path = relpath(path);
    let deleted = self
      .close_open_directories_at(world, hooks, &path)
      .and_then(|()| self.open_parents(world, hooks, &path))
      .and_then(|parent| {
        self.step(
          world,
          hooks,
          &EditCommand::DeleteEntry {
            path: path.as_bytes(),
            revision,
            directory: &parent,
          },
        )
      });
    match deleted {
      Ok(()) => {
        self.added.retain(|entry| !same_or_descendant(entry, &path));
        bare(HTTP_NO_CONTENT)
      }
      Err(refused) => refused,
    }
  }

  /// A COPY of the repository path `source` in `source_revision` to the transaction path `destination`: a directory
  /// added copied and left open, a file added copied and closed; `201`.
  pub fn copy<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    (source, source_revision): (&str, Revision),
    destination: &str,
  ) -> HttpAnswer {
    if let Err(refused) = self.check_mutable() {
      return refused;
    }
    if let Err(unreadable) = self.drive.check_read(source, false) {
      self.over = true;
      return read_refusal(&unreadable);
    }
    let destination = relpath(destination);
    let kind = match world.index.node(source, source_revision) {
      Ok(Some(node)) => node.kind(),
      Ok(None) => {
        self.over = true;
        return error_answer(
          HTTP_NOT_FOUND,
          true,
          SVN_ERR_FS_NOT_FOUND,
          &format!("File not found: revision {source_revision}, path '{source}'"),
        );
      }
      Err(err) => {
        self.over = true;
        return refusal(
          err.subversion_code(),
          &crate::commit::drive::index_refusal_message(&err),
        );
      }
    };
    // Percent-encode `source` (and `repository_url`) once so `Drive::source_path`'s `uri_decoded`
    // restores the exact repository path without double-decoding `%XX` names (`A-947` Round 13
    // `R12-B3`).
    let url = format!(
      "{}{}",
      super::drive::uri_encode(self.repository_url.trim_end_matches('/')),
      super::drive::uri_encode(source),
    );
    let copied_from = CopiedFrom {
      path: url.as_bytes(),
      revision: source_revision,
    };
    let copied = match kind {
      NodeKind::Directory => self.add_directory(world, hooks, &destination, Some(copied_from)),
      _ => self.add_copied_file(world, hooks, &destination, copied_from),
    };
    copied
      .map(|()| bare(HTTP_CREATED))
      .unwrap_or_else(|refused| refused)
  }

  /// A PROPPATCH of `path` with `body` read within `bounds`: each property set or removed on the node, `207` with
  /// each property's `200` (`mod_dav`'s answer to a PROPPATCH that succeeds whole).
  pub fn proppatch<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    (path, revision): (&str, Option<u64>),
    (body, bounds): (&[u8], &Bounds),
  ) -> HttpAnswer {
    if let Err(refused) = self.check_mutable() {
      return refused;
    }
    let changes = match property_changes(body, bounds) {
      Ok(changes) => changes,
      Err(_) => {
        return error_answer(
          HTTP_BAD_REQUEST,
          true,
          SVN_ERR_DAV_MALFORMED_DATA,
          "The PROPPATCH body could not be read",
        );
      }
    };
    let path = relpath(path);
    let changed = self.change_properties(world, hooks, (&path, revision), &changes);
    match changed {
      Ok(()) => proppatched(&changes),
      Err(refused) => refused,
    }
  }

  /// The MERGE: every directory closed, deepest first, then `close-edit`, pre-commit answered by `hooks`.
  pub fn merge<G: Green + ?Sized>(&mut self, world: &World<'_, G>, hooks: Hooks<'_>) -> Merged {
    match self.merge_hooked(world) {
      MergeStep::Done(merged) => merged,
      MergeStep::Hook(due) => {
        let answer = hooks(&due);
        self.resume_merge(world, answer)
      }
    }
  }

  /// The MERGE as [`DavCommit::merge`] makes it, as far as pre-commit (A-733): its outcome, or pre-commit's due, which
  /// the caller runs and answers with [`DavCommit::resume_merge`].
  pub fn merge_hooked<G: Green + ?Sized>(&mut self, world: &World<'_, G>) -> MergeStep {
    if let Err(refused) = self.check_mutable() {
      return MergeStep::Done(Merged::Refused(refused));
    }
    let mut open: Vec<(String, Vec<u8>)> =
      std::mem::take(&mut self.directories).into_iter().collect();
    open.sort_by_key(|(path, _)| {
      std::cmp::Reverse(
        path
          .matches('/')
          .count()
          .saturating_add(usize::from(!path.is_empty())),
      )
    });
    for (_, token) in &open {
      match self.edit_until_hook(world, &EditCommand::CloseDir { directory: token }) {
        Ok(EditStep::Done(Edited::Taken)) => {}
        // `close-dir` meets no hook: anything else ends the transaction.
        Ok(_) => {
          self.over = true;
          return MergeStep::Done(Merged::Refused(no_such_transaction(
            self.drive.pending().transaction,
          )));
        }
        Err(refused) => return MergeStep::Done(Merged::Refused(refused)),
      }
    }
    match self.edit_until_hook(world, &EditCommand::CloseEdit) {
      Ok(EditStep::Hook(due)) => MergeStep::Hook(due),
      Ok(EditStep::Done(edited)) => MergeStep::Done(self.merged(Ok(edited))),
      Err(refused) => MergeStep::Done(Merged::Refused(refused)),
    }
  }

  /// Answers the pre-commit the MERGE stopped for (A-733): the work accepted, or the MERGE's refusal.
  pub fn resume_merge<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Merged {
    match self.resume_until_hook(world, answer) {
      Ok(EditStep::Done(edited)) => self.merged(Ok(edited)),
      // `close-edit` meets pre-commit alone: a second hook is no step this drive takes.
      Ok(EditStep::Hook(_)) => self.merged(Ok(Edited::Closed)),
      Err(refused) => Merged::Refused(refused),
    }
  }

  /// What `close-edit` made of the transaction.
  fn merged(&mut self, edited: Result<Edited, HttpAnswer>) -> Merged {
    match edited {
      Ok(Edited::Accepted(work)) => {
        self.over = true;
        let texts = std::mem::replace(
          &mut self.texts,
          Box::new(crate::commit::drive::HeldTexts::new()),
        );
        Merged::Accepted(work, texts)
      }
      Ok(_) => {
        self.over = true;
        Merged::Refused(error_answer(
          HTTP_INTERNAL_SERVER_ERROR,
          true,
          SVN_ERR_FS_NO_SUCH_TRANSACTION,
          "The commit did not reach a verdict",
        ))
      }
      Err(refused) => Merged::Refused(refused),
    }
  }

  /// A DELETE of the transaction (`!svn/txn/<txn>` or `!svn/act/<act>`): refuses `409 Conflict`
  /// (`160019`, `SVN_ERR_FS_NOT_MUTABLE`) without setting `self.over` when paused outside
  /// `Phase::Driving` (`start-commit`, `pre-commit`, `Due::Text`) or while a streaming PUT is
  /// active (`A-947` Round 19 `R18-W1`); aborts an active driving transaction (`abort-edit`) with
  /// `204`; returns `204` idempotently when already closed (`A-947` Round 17 `R16-B3`).
  pub fn abort<G: Green + ?Sized>(&mut self, world: &World<'_, G>, hooks: Hooks<'_>) -> HttpAnswer {
    if !self.over && !self.drive.is_closed() && (!self.drive.is_driving() || self.putting.is_some())
    {
      return self.not_mutable();
    }
    if !self.over && self.drive.is_driving() {
      let _aborted = self.edit(world, hooks, &EditCommand::AbortEdit);
    }
    self.over = true;
    bare(HTTP_NO_CONTENT)
  }

  /// Abandons an interrupted streaming PUT identified by `put_id` (for example when its HTTP
  /// connection drops mid-body), aborting the drive and closing the transaction so a subsequent
  /// `MERGE` refuses `404` rather than committing an incomplete file; no-op if `put_id` does not
  /// match the active PUT (`A-947` Round 19 `R18-W1`).
  pub fn abandon_put<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    put_id: u64,
  ) {
    if !self
      .putting
      .as_ref()
      .is_some_and(|putting| putting.id == put_id)
    {
      return;
    }
    self.putting = None;
    if !self.over && self.drive.is_driving() {
      let _aborted = self.edit(world, hooks, &EditCommand::AbortEdit);
    }
    self.over = true;
  }

  /// A PUT's file: begun, its whole body one chunk, ended.
  fn put_file<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    put: &Put<'_>,
  ) -> Result<HttpAnswer, HttpAnswer> {
    let start = PutStart {
      base_md5: put.base_md5,
      result_md5: put.result_md5,
      version_name: put.version_name,
    };
    let put_id = self.begin_put(world, hooks, path, &start)?;
    // A whole body in one call: a base it waits for is answered by `hooks`, as every hook here is.
    if let Chunked::Wants(identity) = self.put_chunk(world, hooks, put_id, put.body)? {
      self.resume_chunk(world, hooks, put_id, hooks(&Due::Text { identity }))?;
    }
    Ok(self.end_put(world, hooks, put_id))
  }

  /// Checks non-recursive read access at `path` (resolved against the drive's base path) before
  /// probing node kind, returning `220001 Access denied` uniformly on unreadable paths so a
  /// principal cannot distinguish files from directories (`A-947` Round 13).
  fn require_read(&mut self, path: &str) -> Result<(), HttpAnswer> {
    let full = full_path(self.drive.pending().base_path, path);
    if let Err(err) = self.drive.check_read(&full, false) {
      self.over = true;
      return Err(read_refusal(&err));
    }
    Ok(())
  }

  /// Validates that `put_id` matches the active streaming PUT on an open transaction (and that the
  /// drive is in `Phase::Driving` when `require_driving`), returning its file baton token.
  fn check_putting(&self, put_id: u64, require_driving: bool) -> Result<Vec<u8>, HttpAnswer> {
    if self.over || self.drive.is_closed() {
      return Err(no_such_transaction(self.drive.pending().transaction));
    }
    if require_driving && !self.drive.is_driving() {
      return Err(self.not_mutable());
    }
    match self.putting.as_ref() {
      Some(putting) if putting.id == put_id => Ok(putting.file.clone()),
      Some(_) => Err(self.not_mutable()),
      None => Err(unserved("A PUT's body with no PUT begun")),
    }
  }

  /// Begins a PUT of `path`'s text before its body's first run (§4.17.1 "A push's intake": a body is taken as it
  /// arrives, never held whole): its parents opened, the file opened at the request's base revision or added, its delta
  /// opened with the base checksum, returning the monotonic `put_id` identifying this PUT stream.
  ///
  /// # Errors
  /// The answer to the PUT where the drive refused it, or `409` when another PUT/hook is active.
  pub fn begin_put<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    start: &PutStart<'_>,
  ) -> Result<u64, HttpAnswer> {
    self.check_mutable()?;
    let path = relpath(path);
    self.require_read(&path)?;
    let parent = self.open_parents(world, hooks, &path)?;
    let file = self.token(b'c');
    let adds =
      start.version_name.is_none() && self.node_kind(world, &path)? != Some(NodeKind::File);
    let command = if adds {
      EditCommand::AddFile {
        path: path.as_bytes(),
        directory: &parent,
        file: &file,
        copied_from: None,
      }
    } else {
      EditCommand::OpenFile {
        path: path.as_bytes(),
        directory: &parent,
        file: &file,
        revision: start.version_name,
      }
    };
    self.step(world, hooks, &command)?;
    self.step(
      world,
      hooks,
      &EditCommand::ApplyTextdelta {
        file: &file,
        base_checksum: start.base_md5.map(str::as_bytes),
      },
    )?;
    let id = self.next_put_id.saturating_add(1);
    self.next_put_id = id;
    self.putting = Some(Putting {
      id,
      file,
      path,
      adds,
      result_md5: start.result_md5.map(str::to_owned),
    });
    Ok(id)
  }

  /// One run of the PUT `put_id`'s body, handed to the drive as the delta's next chunk and held no
  /// longer: the drive applies each window as it completes.
  ///
  /// # Errors
  /// The answer to the PUT where the drive refused the chunk, `404` when ended, or `409`/unserved
  /// when `put_id` is not the active PUT.
  pub fn put_chunk<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    put_id: u64,
    chunk: &[u8],
  ) -> Result<Chunked, HttpAnswer> {
    let file = self.check_putting(put_id, true)?;
    let result = self
      .drive_command_with(
        world,
        &EditCommand::TextdeltaChunk { file: &file, chunk },
        HTTP_INTERNAL_SERVER_ERROR,
      )
      .and_then(|step| self.chunk_step(world, hooks, step));
    if result.is_err() {
      self.putting = None;
    }
    result
  }

  /// The last refusal its drive answered, described, once ([`crate::commit::drive::Drive::take_refused`]): what its owner
  /// logs, since the client is told Subversion's words alone.
  pub fn take_refused(&mut self) -> Option<String> {
    self.drive.take_refused()
  }

  /// The run [`DavCommit::put_chunk`] left waiting for its base, taken again once the caller's
  /// `answer` came: `Ok` once the base is brought back, or the errors the PUT is refused with.
  ///
  /// # Errors
  /// The answer to the PUT where the drive refused the run, `404` when ended, or `409`/unserved
  /// when `put_id` does not match the active PUT.
  pub fn resume_chunk<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    put_id: u64,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Result<Chunked, HttpAnswer> {
    let _file = self.check_putting(put_id, false)?;
    let result = self
      .resume_until_hook(world, answer)
      .and_then(|step| self.chunk_step(world, hooks, step));
    if result.is_err() {
      self.putting = None;
    }
    result
  }

  /// What a run's step made: taken, its base wanted, or refused; every hook it meets but a base answered by `hooks`.
  fn chunk_step<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    mut step: EditStep,
  ) -> Result<Chunked, HttpAnswer> {
    loop {
      match step {
        EditStep::Done(Edited::Taken) => return Ok(Chunked::Taken),
        EditStep::Done(_) => {
          self.over = true;
          return Err(no_such_transaction(self.drive.pending().transaction));
        }
        EditStep::Hook(Due::Text { identity }) => return Ok(Chunked::Wants(identity)),
        EditStep::Hook(due) => step = self.resume_until_hook(world, hooks(&due))?,
      }
    }
  }

  /// Ends the PUT `put_id`: its delta ended and its file closed with the result checksum; `201`
  /// for a file it added, `204` for one it changed.
  pub fn end_put<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    put_id: u64,
  ) -> HttpAnswer {
    if let Err(refused) = self.check_putting(put_id, true) {
      return refused;
    }
    let Some(putting) = self.putting.take() else {
      return unserved("A PUT's end with no PUT begun");
    };
    let ended = self
      .step(
        world,
        hooks,
        &EditCommand::TextdeltaEnd {
          file: &putting.file,
        },
      )
      .and_then(|()| {
        self.step(
          world,
          hooks,
          &EditCommand::CloseFile {
            file: &putting.file,
            text_checksum: putting.result_md5.as_deref().map(str::as_bytes),
          },
        )
      });
    match ended {
      Ok(()) if putting.adds => {
        self.added.insert(putting.path);
        bare(HTTP_CREATED)
      }
      Ok(()) => bare(HTTP_NO_CONTENT),
      Err(refused) => refused,
    }
  }

  /// A directory added at `path`, copied from `copied_from` where one is named, and left open.
  fn add_directory<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    copied_from: Option<CopiedFrom<'_>>,
  ) -> Result<(), HttpAnswer> {
    self.close_open_directories_at(world, hooks, path)?;
    let parent = self.open_parents(world, hooks, path)?;
    let child = self.token(b'd');
    self.step(
      world,
      hooks,
      &EditCommand::AddDir {
        path: path.as_bytes(),
        parent: &parent,
        child: &child,
        copied_from,
      },
    )?;
    self.directories.insert(path.to_owned(), child);
    self.added.insert(path.to_owned());
    Ok(())
  }

  /// A file added at `path`, copied from `copied_from`, and closed.
  fn add_copied_file<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    copied_from: CopiedFrom<'_>,
  ) -> Result<(), HttpAnswer> {
    let parent = self.open_parents(world, hooks, path)?;
    let file = self.token(b'c');
    self.step(
      world,
      hooks,
      &EditCommand::AddFile {
        path: path.as_bytes(),
        directory: &parent,
        file: &file,
        copied_from: Some(copied_from),
      },
    )?;
    self.step(
      world,
      hooks,
      &EditCommand::CloseFile {
        file: &file,
        text_checksum: None,
      },
    )?;
    self.added.insert(path.to_owned());
    Ok(())
  }

  /// Each of `changes` made on a directory at `path` (opened at `revision`).
  fn change_directory_properties<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    (path, revision): (&str, Option<u64>),
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
  ) -> Result<(), HttpAnswer> {
    let token = self.open_directory(world, hooks, path, revision)?;
    for (name, value) in changes {
      self.step_prop(
        world,
        hooks,
        &EditCommand::ChangeDirProp {
          directory: &token,
          name,
          value: value.as_deref(),
        },
      )?;
    }
    Ok(())
  }

  /// Each of `changes` made on the node at `path`: a directory's on its open token, a file's on it opened for them.
  fn change_properties<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    (path, revision): (&str, Option<u64>),
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
  ) -> Result<(), HttpAnswer> {
    self.check_mutable()?;
    self.require_read(path)?;
    if self.node_kind(world, path)? == Some(NodeKind::Directory) {
      return self.change_directory_properties(world, hooks, (path, revision), changes);
    }
    let parent = self.open_parents(world, hooks, path)?;
    let file = self.token(b'c');
    let revision = if self.added.contains(path) {
      if let Some(rev) = revision
        && rev > world.index.youngest()
      {
        self.over = true;
        let err =
          DriveRefusal::from(crate::commit::CommitRefusal::RevisionPastBase { revision: rev });
        return Err(refused_with(
          &self.drive.errors(&err),
          HTTP_INTERNAL_SERVER_ERROR,
        ));
      }
      None
    } else {
      revision
    };
    self.step(
      world,
      hooks,
      &EditCommand::OpenFile {
        path: path.as_bytes(),
        directory: &parent,
        file: &file,
        revision,
      },
    )?;
    for (name, value) in changes {
      self.step_prop(
        world,
        hooks,
        &EditCommand::ChangeFileProp {
          file: &file,
          name,
          value: value.as_deref(),
        },
      )?;
    }
    self.step(
      world,
      hooks,
      &EditCommand::CloseFile {
        file: &file,
        text_checksum: None,
      },
    )
  }

  /// The node kind currently visible at `path` inside the pending transaction: reflects pending
  /// adds, deletes, replaces, and inherited subtrees of copied directories before falling back to
  /// the transaction's base revision (mirroring `Drive::view`), propagating index errors typed.
  fn node_kind<G: ?Sized>(
    &self,
    world: &World<'_, G>,
    path: &str,
  ) -> Result<Option<NodeKind>, HttpAnswer> {
    let pending = self.drive.pending();
    let full = full_path(pending.base_path, path);
    if let Some(row) = pending.rows.get(&full) {
      return Ok((row.action != Action::Delete).then_some(row.kind));
    }
    let mut ancestor = full.as_str();
    while let Some(end) = ancestor.rfind('/') {
      ancestor = if end == 0 {
        "/"
      } else {
        ancestor.get(..end).unwrap_or("/")
      };
      if let Some(row) = pending.rows.get(ancestor) {
        match (row.action, &row.copy_from) {
          (Action::Delete, _) | (Action::Add | Action::Replace, None) => return Ok(None),
          (Action::Add | Action::Replace, Some(source)) => {
            if row.kind != NodeKind::Directory {
              return Ok(None);
            }
            let inside = copied_source_path(&source.path, ancestor, &full);
            return index_node_kind(world, &inside, source.revision);
          }
          (Action::Modify, _) => {}
        }
      }
      if ancestor == "/" {
        break;
      }
    }
    index_node_kind(world, &full, pending.base)
  }

  /// Closes any open directory tokens at or beneath `path` (deepest first) before `path` is
  /// deleted, so deleted directory batons are never closed twice or overwritten.
  fn close_open_directories_at<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
  ) -> Result<(), HttpAnswer> {
    if path.is_empty() {
      return Ok(());
    }
    let mut victims: Vec<(String, Vec<u8>)> = self
      .directories
      .iter()
      .filter(|(entry, _)| same_or_descendant(entry, path))
      .map(|(entry, token)| (entry.clone(), token.clone()))
      .collect();
    victims.sort_by_key(|(entry, _)| std::cmp::Reverse(entry.matches('/').count()));
    for (entry, token) in victims {
      self.directories.remove(&entry);
      self.step(world, hooks, &EditCommand::CloseDir { directory: &token })?;
    }
    Ok(())
  }

  /// Validates a directory property operation's base `revision` against `world.index.youngest()`
  /// (`E160006` / `404`) and the directory's pre-mutation created revision (`E160028` / `409`),
  /// ending the transaction on refusal (`A-947` Round-25 `R24-W1`).
  fn check_directory_base<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    path: &str,
    revision: Revision,
  ) -> Result<(), HttpAnswer> {
    if let Err(err) = self.drive.check_directory_base(world.index, path, revision) {
      self.over = true;
      return Err(refused_with(
        &self.drive.errors(&err),
        HTTP_INTERNAL_SERVER_ERROR,
      ));
    }
    Ok(())
  }

  /// The token of the directory at `path`, opened (with its parents) where it is not yet; always
  /// validates `revision` when `Some` even if `path` is already cached in `self.directories`
  /// (`A-947` Round-25 `R24-W1`).
  fn open_directory<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
    revision: Option<u64>,
  ) -> Result<Vec<u8>, HttpAnswer> {
    if let Some(token) = self.directories.get(path).cloned() {
      if let Some(revision) = revision {
        self.check_directory_base(world, path, revision)?;
      }
      return Ok(token);
    }
    let parent = self.open_parents(world, hooks, path)?;
    let child = self.token(b'd');
    self.step(
      world,
      hooks,
      &EditCommand::OpenDir {
        path: path.as_bytes(),
        parent: &parent,
        child: &child,
        revision,
      },
    )?;
    self.directories.insert(path.to_owned(), child.clone());
    if let Some(revision) = revision {
      self.check_directory_base(world, path, revision)?;
    }
    Ok(child)
  }

  /// The token of `path`'s parent directory, every directory from the root down to it opened where it is not yet.
  fn open_parents<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    path: &str,
  ) -> Result<Vec<u8>, HttpAnswer> {
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    if parent.is_empty() {
      return Ok(ROOT_TOKEN.to_vec());
    }
    self.open_directory(world, hooks, parent, None)
  }

  /// A fresh token, `kind` its first byte (`d` a directory's, `c` a file's, as ra_svn's client names them).
  fn token(&mut self, kind: u8) -> Vec<u8> {
    self.tokens = self.tokens.saturating_add(1);
    let mut token = vec![kind];
    token.extend_from_slice(self.tokens.to_string().as_bytes());
    token
  }

  /// One command that must be taken.
  fn step<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    command: &EditCommand<'_>,
  ) -> Result<(), HttpAnswer> {
    match self.edit(world, hooks, command)? {
      Edited::Taken => Ok(()),
      _ => {
        self.over = true;
        Err(no_such_transaction(self.drive.pending().transaction))
      }
    }
  }

  /// One property-change command (`ChangeDirProp` / `ChangeFileProp`), mapping
  /// `SVN_ERR_REPOS_BAD_ARGS` (`165002`, e.g. `svn:wc:*`/`svn:entry:*`) to HTTP `400 Bad Request`
  /// consistent with `POST !svn/me` and `PROPPATCH !svn/wbl` while preserving `500` for other
  /// unmapped internal errors (`A-947` Round 19 `R18-S2`).
  fn step_prop<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    command: &EditCommand<'_>,
  ) -> Result<(), HttpAnswer> {
    self.check_mutable()?;
    let edited = self
      .drive
      .edit(world.index, world.green, world.locks, &*self.texts, command);
    let step = match edited {
      Edited::Refused(errors) => {
        self.over = true;
        let default = if errors
          .first()
          .is_some_and(|(code, _)| *code == SVN_ERR_REPOS_BAD_ARGS)
        {
          HTTP_BAD_REQUEST
        } else {
          HTTP_INTERNAL_SERVER_ERROR
        };
        return Err(refused_with(&errors, default));
      }
      other => self.edit_step_with(other, HTTP_INTERNAL_SERVER_ERROR)?,
    };
    let mut step = step;
    let edited = loop {
      match step {
        EditStep::Done(done) => break done,
        EditStep::Hook(due) => step = self.resume_until_hook(world, hooks(&due))?,
      }
    };
    match edited {
      Edited::Taken => Ok(()),
      _ => {
        self.over = true;
        Err(no_such_transaction(self.drive.pending().transaction))
      }
    }
  }

  /// One command, every hook it meets answered by `hooks`: what it made, or its refusal's answer, which ends the
  /// transaction.
  fn edit<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    hooks: Hooks<'_>,
    command: &EditCommand<'_>,
  ) -> Result<Edited, HttpAnswer> {
    let mut step = self.edit_until_hook(world, command)?;
    loop {
      match step {
        EditStep::Done(edited) => return Ok(edited),
        EditStep::Hook(due) => step = self.resume_until_hook(world, hooks(&due))?,
      }
    }
  }

  /// One command as far as its hook (A-733): what it made, the hook due, or its refusal's answer, which ends the
  /// transaction.
  fn edit_until_hook<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    command: &EditCommand<'_>,
  ) -> Result<EditStep, HttpAnswer> {
    self.edit_until_hook_with(world, command, HTTP_INTERNAL_SERVER_ERROR)
  }

  /// [`Self::edit_until_hook`] with an explicit `default_status` for unmapped refusal codes.
  fn edit_until_hook_with<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    command: &EditCommand<'_>,
    default_status: u16,
  ) -> Result<EditStep, HttpAnswer> {
    self.check_mutable()?;
    self.drive_command_with(world, command, default_status)
  }

  /// Executes `command` against `self.drive` after caller-specific mutability/putting validation.
  fn drive_command_with<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    command: &EditCommand<'_>,
    default_status: u16,
  ) -> Result<EditStep, HttpAnswer> {
    let edited = self
      .drive
      .edit(world.index, world.green, world.locks, &*self.texts, command);
    self.edit_step_with(edited, default_status)
  }

  /// The drive resumed with a hook's `answer` (A-733): what the command made, another hook due, or its refusal's answer.
  fn resume_until_hook<G: Green + ?Sized>(
    &mut self,
    world: &World<'_, G>,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Result<EditStep, HttpAnswer> {
    if self.over {
      return Err(no_such_transaction(self.drive.pending().transaction));
    }
    let edited =
      self
        .drive
        .resume_edit(world.index, world.green, world.locks, &*self.texts, answer);
    self.edit_step_with(edited, HTTP_INTERNAL_SERVER_ERROR)
  }

  /// What the drive's `edited` makes of the transaction: a refusal or a close ends it.
  fn edit_step_with(
    &mut self,
    edited: Edited,
    default_status: u16,
  ) -> Result<EditStep, HttpAnswer> {
    match edited {
      Edited::Hook(due) => Ok(EditStep::Hook(due)),
      Edited::Refused(errors) => {
        self.over = true;
        Err(refused_with(&errors, default_status))
      }
      Edited::Closed => {
        self.over = true;
        Err(no_such_transaction(self.drive.pending().transaction))
      }
      other => Ok(EditStep::Done(other)),
    }
  }
}

/// Cursor parsing RFC 4918 §10.4.2 `If` headers without indexing or slicing panics.
struct IfCursor<'a> {
  rest: &'a str,
}

impl<'a> IfCursor<'a> {
  /// Advances past horizontal ASCII whitespace (`SP` / `HTAB`).
  fn skip_ws(&mut self) {
    self.rest = self.rest.trim_start_matches([' ', '\t']);
  }

  /// Parses `1*No-tag-list`.
  fn parse_untagged_lists(
    &mut self,
    out: &mut Vec<PresentedIfToken<'a>>,
  ) -> Result<(), MalformedIfHeader> {
    while !self.rest.is_empty() {
      self.parse_list(None, out)?;
      self.skip_ws();
    }
    Ok(())
  }

  /// Parses `1*Tagged-list`, each a `<Resource-Tag>` followed by `1*List`.
  fn parse_tagged_lists(
    &mut self,
    out: &mut Vec<PresentedIfToken<'a>>,
  ) -> Result<(), MalformedIfHeader> {
    while !self.rest.is_empty() {
      let tag = self.take_angle()?;
      self.skip_ws();
      let mut lists = 0usize;
      while self.rest.starts_with('(') {
        self.parse_list(Some(tag), out)?;
        lists = lists.saturating_add(1);
        self.skip_ws();
      }
      if lists == 0 {
        return Err(MalformedIfHeader);
      }
    }
    Ok(())
  }

  /// Parses `List = "(" 1*Condition ")"`, collecting non-negated `opaquelocktoken:` state tokens.
  fn parse_list(
    &mut self,
    resource: Option<&'a str>,
    out: &mut Vec<PresentedIfToken<'a>>,
  ) -> Result<(), MalformedIfHeader> {
    self.rest = self.rest.strip_prefix('(').ok_or(MalformedIfHeader)?;
    let mut count = 0usize;
    loop {
      self.skip_ws();
      if let Some(tail) = self.rest.strip_prefix(')') {
        self.rest = tail;
        return if count > 0 {
          Ok(())
        } else {
          Err(MalformedIfHeader)
        };
      }
      self.parse_condition(resource, out)?;
      count = count.saturating_add(1);
    }
  }

  /// Parses `Condition = ["Not"] (State-token | "[" entity-tag "]")`.
  fn parse_condition(
    &mut self,
    resource: Option<&'a str>,
    out: &mut Vec<PresentedIfToken<'a>>,
  ) -> Result<(), MalformedIfHeader> {
    let negated = self.take_not_prefix();
    self.skip_ws();
    if self.rest.starts_with('<') {
      let token = self.take_angle()?;
      let is_lock_token = token
        .get(..LOCK_TOKEN_SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(LOCK_TOKEN_SCHEME));
      if !negated && is_lock_token {
        out.push(PresentedIfToken { resource, token });
      }
      Ok(())
    } else if self.rest.starts_with('[') {
      self.skip_entity_tag()
    } else {
      Err(MalformedIfHeader)
    }
  }

  /// Consumes a case-insensitive `"Not"` prefix only when delimited by whitespace, `<`, or `[`.
  fn take_not_prefix(&mut self) -> bool {
    let len = IF_NOT_KEYWORD.len();
    let matches_word = self
      .rest
      .get(..len)
      .is_some_and(|head| head.eq_ignore_ascii_case(IF_NOT_KEYWORD));
    let delimited = matches!(
      self.rest.as_bytes().get(len),
      Some(b' ' | b'\t' | b'<' | b'[')
    );
    if matches_word && delimited {
      self.rest = self.rest.get(len..).unwrap_or_default();
      true
    } else {
      false
    }
  }

  /// Consumes `<...>` rejecting empty values, ASCII control chars, whitespace, and nested `<`.
  fn take_angle(&mut self) -> Result<&'a str, MalformedIfHeader> {
    let after = self.rest.strip_prefix('<').ok_or(MalformedIfHeader)?;
    let (inside, tail) = after.split_once('>').ok_or(MalformedIfHeader)?;
    if inside.is_empty()
      || inside
        .bytes()
        .any(|byte| byte.is_ascii_control() || matches!(byte, b' ' | b'\t' | b'<'))
    {
      return Err(MalformedIfHeader);
    }
    self.rest = tail;
    Ok(inside)
  }

  /// Skips `[entity-tag]` per RFC 4918 §10.4.2 and RFC 9110 §8.8.3
  /// (`["W/"] DQUOTE *etagc DQUOTE`, `etagc = %x21 / %x23-7E / obs-text`): `\` is an ordinary
  /// literal `etagc` with no escaping, so `["foo\"]` is valid while empty `[]`, unquoted tags,
  /// control/space bytes, or trailing bytes before `]` fail closed (`A-947` Round 20 `R19-N1`).
  fn skip_entity_tag(&mut self) -> Result<(), MalformedIfHeader> {
    let inner = self.rest.strip_prefix('[').ok_or(MalformedIfHeader)?;
    let after_weak = inner.strip_prefix("W/").unwrap_or(inner);
    let quoted = after_weak.strip_prefix('"').ok_or(MalformedIfHeader)?;
    let (opaque, tail) = quoted.split_once('"').ok_or(MalformedIfHeader)?;
    if !opaque
      .bytes()
      .all(|byte| !byte.is_ascii() || (b'!'..=b'~').contains(&byte))
    {
      return Err(MalformedIfHeader);
    }
    self.rest = tail.strip_prefix(']').ok_or(MalformedIfHeader)?;
    Ok(())
  }
}

/// A transaction path (`/trunk/a.txt`) as the editor's path from the root (`trunk/a.txt`).
fn relpath(path: &str) -> String {
  path
    .split('/')
    .filter(|name| !name.is_empty())
    .collect::<Vec<_>>()
    .join("/")
}

/// An answer with `status` and nothing else.
fn bare(status: u16) -> HttpAnswer {
  HttpAnswer {
    status,
    headers: Vec::new(),
    body: Vec::new(),
  }
}

/// Formats a read-check [`crate::commit::drive::DriveRefusal`] into its DAV error answer:
/// `"Invalid filesystem path syntax: '<path>'"` for `160005`, uniform `"Access denied"` for
/// authorization refusals (`A-947` Round 14 P3).
fn read_refusal(err: &crate::commit::drive::DriveRefusal) -> HttpAnswer {
  let message = match err {
    crate::commit::drive::DriveRefusal::PathSyntax { path } => {
      format!("Invalid filesystem path syntax: '{path}'")
    }
    _ => String::from("Access denied"),
  };
  refusal(err.subversion_code(), &message)
}

/// The answer to a Subversion error `code` with `message` (`dav_svn__convert_err`: its status from the error, `500`
/// where the error names none, `400` for `SVN_ERR_BAD_PROPERTY_VALUE`).
pub fn refusal(code: u32, message: &str) -> HttpAnswer {
  error_answer(
    convert_status(code, HTTP_INTERNAL_SERVER_ERROR),
    true,
    code,
    message,
  )
}

/// The answer to a refused command: its outermost error, with `convert_status`'s status.
fn refused_with(errors: &[(u32, String)], default: u16) -> HttpAnswer {
  let (code, message) = errors.first().cloned().unwrap_or((
    SVN_ERR_UNSUPPORTED_FEATURE,
    String::from("The commit was refused"),
  ));
  error_answer(convert_status(code, default), true, code, &message)
}

/// A `400 Bad Request` DAV error answer for malformed client request headers or bodies.
pub fn bad_request(message: &str) -> HttpAnswer {
  error_answer(HTTP_BAD_REQUEST, true, SVN_ERR_DAV_MALFORMED_DATA, message)
}

/// The answer to a request on a transaction resource this site does not serve.
pub fn unserved(what: &str) -> HttpAnswer {
  error_answer(
    HTTP_NOT_IMPLEMENTED,
    true,
    SVN_ERR_UNSUPPORTED_FEATURE,
    &format!("{what} is not served here"),
  )
}

/// Looks up the node kind at `path` and `revision` in `world.index`, turning any typed index
/// refusal into a DAV error answer rather than masking it as absent.
fn index_node_kind<G: ?Sized>(
  world: &World<'_, G>,
  path: &str,
  revision: Revision,
) -> Result<Option<NodeKind>, HttpAnswer> {
  world
    .index
    .node(path, revision)
    .map(|found| found.map(|node| node.kind()))
    .map_err(|err| {
      refusal(
        err.subversion_code(),
        &crate::commit::drive::index_refusal_message(&err),
      )
    })
}

/// Property changes in order: each name, and its new value or none for a removal.
type PropertyChanges = Vec<(Vec<u8>, Option<Vec<u8>>)>;

/// A PROPPATCH body's changes (`mod_dav.c` `dav_method_proppatch`): each `D:set` property with its value (base64
/// where `V:encoding` says so) and each `D:remove` property with none, in order, named as Subversion names them (its
/// own namespace `svn:`, the custom namespace bare).
fn property_changes(body: &[u8], bounds: &Bounds) -> Result<PropertyChanges, DavRefusal> {
  let malformed = || DavRefusal::Malformed {
    element: "propertyupdate",
    text: String::new(),
  };
  let root = parse(body, bounds).map_err(DavRefusal::Xml)?;
  if !root.is(DAV, "propertyupdate") {
    return Err(malformed());
  }
  let mut changes = Vec::new();
  for action in root.elements() {
    let set = action.is(DAV, "set");
    if !set && !action.is(DAV, "remove") {
      continue;
    }
    for prop in action.elements().filter(|element| element.is(DAV, "prop")) {
      for property in prop.elements() {
        let name = property_name(property).ok_or_else(malformed)?;
        let value = if set {
          Some(property_value(property).ok_or_else(malformed)?)
        } else {
          None
        };
        changes.push((name, value));
      }
    }
  }
  Ok(changes)
}

/// A property element's Subversion name; none for a namespace Subversion does not keep properties in.
pub(super) fn property_name(property: &Element) -> Option<Vec<u8>> {
  match property.namespace.as_str() {
    SVN_PROPS => Some(format!("{SVN_PREFIX}{}", property.name).into_bytes()),
    CUSTOM_PROPS => Some(property.name.clone().into_bytes()),
    _ => None,
  }
}

/// A set property's value: its text, decoded from base64 where its `encoding` attribute says so.
fn property_value(property: &Element) -> Option<Vec<u8>> {
  let text = property.text();
  match property.attribute(ENCODING) {
    Some("base64") => base64_decode(&text),
    Some(_) => None,
    None => Some(text.into_bytes()),
  }
}

/// `207` with each changed property's `200`, as `mod_dav` answers a PROPPATCH that succeeds whole.
pub(super) fn proppatched(changes: &[(Vec<u8>, Option<Vec<u8>>)]) -> HttpAnswer {
  let mut body = String::from(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\" xmlns:ns1=\"",
  );
  body.push_str(SVN_PROPS);
  body.push_str("\" xmlns:ns2=\"");
  body.push_str(CUSTOM_PROPS);
  body.push_str("\" xmlns:V=\"");
  body.push_str(SVN_DAV);
  body.push_str("\">\n<D:response>\n<D:propstat>\n<D:prop>\n");
  for (name, _) in changes {
    let name = String::from_utf8_lossy(name);
    match name.strip_prefix(SVN_PREFIX) {
      Some(local) => body.push_str(&format!("<ns1:{local}/>\n")),
      None => body.push_str(&format!("<ns2:{name}/>\n")),
    }
  }
  body.push_str("</D:prop>\n<D:status>HTTP/1.1 200 OK</D:status>\n</D:propstat>\n</D:response>\n</D:multistatus>\n");
  HttpAnswer {
    status: HTTP_MULTI_STATUS,
    headers: vec![("Content-Type", String::from("text/xml; charset=\"utf-8\""))],
    body: body.into_bytes(),
  }
}

/// Format: base64's alphabet, each letter's value its place (RFC 4648 §4, Table 1).
const BASE64_ALPHABET: &[u8; 64] =
  b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// Format: the bits one base64 letter carries (RFC 4648 §4).
const BASE64_BITS: u32 = 6;

/// `text` decoded from base64 (RFC 4648 §4, whitespace skipped, as `svn_base64_decode_string` reads it); none where
/// it holds a byte outside the alphabet.
pub(super) fn base64_decode(text: &str) -> Option<Vec<u8>> {
  let mut out = Vec::new();
  let mut buffer = 0u32;
  let mut held = 0u32;
  for byte in text.bytes() {
    if matches!(byte, b'=' | b' ' | b'\t' | b'\r' | b'\n') {
      continue;
    }
    let value = BASE64_ALPHABET.iter().position(|letter| *letter == byte)?;
    buffer = (buffer << BASE64_BITS) | u32::try_from(value).ok()?;
    held = held.saturating_add(BASE64_BITS);
    if held >= u8::BITS {
      held = held.saturating_sub(u8::BITS);
      out.push(u8::try_from((buffer >> held) & u32::from(u8::MAX)).ok()?);
    }
  }
  Some(out)
}

/// A skel (`libsvn_subr/skel.c`): an atom, or a list of skels.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Skel {
  /// An atom's bytes.
  Atom(Vec<u8>),
  /// A list.
  List(Vec<Skel>),
}

impl Skel {
  /// The one skel `bytes` hold, whitespace around it allowed; none where they hold anything else.
  fn parse(bytes: &[u8]) -> Option<Self> {
    let (skel, rest) = Self::one(bytes)?;
    rest.iter().all(|byte| is_space(*byte)).then_some(skel)
  }

  /// The skel at the start of `bytes` (whitespace skipped) and what follows it.
  fn one(bytes: &[u8]) -> Option<(Self, &[u8])> {
    let at = bytes.iter().position(|byte| !is_space(*byte))?;
    let bytes = bytes.get(at..)?;
    match bytes.first()? {
      b'(' => Self::list(bytes.get(1..)?),
      first if first.is_ascii_digit() => Self::explicit_atom(bytes),
      _ => Self::implicit_atom(bytes),
    }
  }

  /// The list whose items start `rest`, just after its `(`, and what follows its `)`.
  fn list(mut rest: &[u8]) -> Option<(Self, &[u8])> {
    let mut items = Vec::new();
    loop {
      let at = rest.iter().position(|byte| !is_space(*byte))?;
      rest = rest.get(at..)?;
      if rest.first() == Some(&b')') {
        return Some((Self::List(items), rest.get(1..)?));
      }
      let (item, after) = Self::one(rest)?;
      items.push(item);
      rest = after;
    }
  }

  /// The explicit-length atom at the start of `bytes` (its length in digits, a space, then its
  /// bytes) and what follows it.
  fn explicit_atom(bytes: &[u8]) -> Option<(Self, &[u8])> {
    let digits = bytes
      .iter()
      .take_while(|byte| byte.is_ascii_digit())
      .count();
    let length: usize = std::str::from_utf8(bytes.get(..digits)?)
      .ok()?
      .parse()
      .ok()?;
    let start = digits.checked_add(1)?;
    if !is_space(*bytes.get(digits)?) {
      return None;
    }
    let end = start.checked_add(length)?;
    Some((
      Self::Atom(bytes.get(start..end)?.to_vec()),
      bytes.get(end..)?,
    ))
  }

  /// The implicit-length atom at the start of `bytes` (up to a space or a parenthesis) and what
  /// follows it.
  fn implicit_atom(bytes: &[u8]) -> Option<(Self, &[u8])> {
    let length = bytes
      .iter()
      .take_while(|byte| !is_space(**byte) && **byte != b'(' && **byte != b')')
      .count();
    Some((
      Self::Atom(bytes.get(..length)?.to_vec()),
      bytes.get(length..)?,
    ))
  }
}

/// Whether `byte` separates skels (`skel.c`'s space class).
fn is_space(byte: u8) -> bool {
  matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

/// Joins `base_path` (with leading `/`) and `relative` (without leading `/`) into a canonical
/// repository path.
fn full_path(base_path: &str, relative: &str) -> String {
  let base = base_path.trim_end_matches('/');
  if relative.is_empty() {
    if base.is_empty() {
      String::from("/")
    } else {
      base.to_owned()
    }
  } else {
    format!("{base}/{relative}")
  }
}

/// Maps `full` beneath copied `ancestor` back to its source path beneath `source`.
fn copied_source_path(source: &str, ancestor: &str, full: &str) -> String {
  let suffix = full
    .strip_prefix(ancestor)
    .unwrap_or("")
    .trim_start_matches('/');
  let base = source.trim_end_matches('/');
  if suffix.is_empty() {
    if base.is_empty() {
      String::from("/")
    } else {
      base.to_owned()
    }
  } else {
    format!("{base}/{suffix}")
  }
}

/// Whether `entry` equals `prefix` or is a strict path descendant of `prefix`.
fn same_or_descendant(entry: &str, prefix: &str) -> bool {
  entry == prefix
    || entry
      .strip_prefix(prefix)
      .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod redteam_tests {
  use super::*;
  use crate::commit::revision::Revision as RevisionToCommit;
  use crate::dump::Uuid;
  use crate::lock::{AprTime, CommitLocks};
  use crate::migration::{Repository, Room, Standalone};

  /// Shape: room large enough for test commits.
  const ROOM: usize = 1 << 20;
  /// Shape: XML bounds for test PROPPATCH bodies.
  const BOUNDS: Bounds = Bounds {
    body_bytes: ROOM,
    depth: 16,
    name_bytes: 256,
    attributes: 1 << 12,
    elements: 1 << 12,
  };
  /// Shape: test repository UUID.
  const UUID: &[u8] = b"00000000-0000-4000-8000-000000000684";
  /// Shape: test repository creation timestamp.
  const CREATED: &[u8] = b"2026-11-20T00:00:00.000000Z";
  /// Shape: test commit instant.
  const NOW: AprTime = AprTime(1_795_100_000_000_000);
  /// Shape: svndiff making `hello\n` (6 bytes) from empty.
  const HELLO_DELTA: &[u8] = b"SVN\x00\x00\x00\x06\x01\x06\x86hello\n";
  /// Shape: svndiff making `world!\n` (7 bytes) via new-data instruction.
  const WORLD_DELTA: &[u8] = b"SVN\x00\x00\x00\x07\x01\x07\x87world!\n";
  /// Shape: PROPPATCH setting a custom property.
  const PROPPATCH_PROP: &[u8] = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
<D:set><D:prop><C:tag>v2</C:tag></D:prop></D:set></D:propertyupdate>";

  fn passed(_: &Due) -> Result<(), Vec<(u32, String)>> {
    Ok(())
  }

  fn setup(txn: &str) -> Setup {
    Setup {
      base_path: String::from("/"),
      repository_url: String::from("http://svn.example/repo"),
      filesystem: String::from("repo"),
      transaction: txn.to_owned(),
      locks: CommitLocks {
        user: Some(String::from("alice")),
        presented: BTreeMap::new(),
        keep: false,
      },
      now: NOW,
      room: ROOM,
      rules: None,
      revision_properties: vec![
        (b"svn:author".to_vec(), b"alice".to_vec()),
        (b"svn:log".to_vec(), b"redteam".to_vec()),
      ],
    }
  }

  /// Commits accepted DAV `work` with its sealed `sink` texts into standalone `repo`.
  fn land(repo: &mut Standalone, work: Work, sink: Box<dyn TextSink>) -> Revision {
    let mut revision = RevisionToCommit::of_work(work, NOW).unwrap();
    let identities: Vec<_> = revision.stored.keys().copied().collect();
    for identity in identities {
      if let Some(bytes) = sink.sealed(&identity) {
        revision.stored.remove(&identity);
        revision.contents.insert(identity, bytes.into_owned());
      }
    }
    repo.commit(revision).unwrap()
  }

  /// Creates r1 with `/trunk`, `/trunk/child` (`hello\n`), and `/trunk/sub`.
  fn seeded_repository() -> Standalone {
    let room = Room {
      entries: ROOM,
      bytes: 1 << 30,
    };
    let mut repo =
      Standalone::new(Repository::new(Uuid::parse(UUID).unwrap(), CREATED, room).unwrap());
    let hooks: Hooks<'_> = &passed;
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup("0-1"),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(commit.mkcol(&world, hooks, "/trunk").status, 201);
    assert_eq!(commit.mkcol(&world, hooks, "/trunk/sub").status, 201);
    let put = Put {
      body: HELLO_DELTA,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    assert_eq!(commit.put(&world, hooks, "/trunk/child", &put).status, 201);
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("seed merge refused");
    };
    assert_eq!(land(&mut repo, *work, sink), 1);
    repo
  }

  /// SVN-4: Do COPY `/trunk` -> `/branch` and PUT `/branch/child` with `version_name = None` in
  /// the same transaction, then MERGE. Expect: `201` on COPY, `204` on PUT (not `E160020`),
  /// revision 2 committed with `/branch/child` holding `world!\n` while `/trunk/child` stays `hello\n`.
  #[test]
  fn dav_copy_dir_then_put_inherited_child_succeeds() {
    let mut repo = seeded_repository();
    let hooks: Hooks<'_> = &passed;
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup("1-1"),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(
      commit.copy(&world, hooks, ("/trunk", 1), "/branch").status,
      201
    );
    let edit = Put {
      body: WORLD_DELTA,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    let answer = commit.put(&world, hooks, "/branch/child", &edit);
    assert_eq!(
      answer.status,
      204,
      "PUT of inherited child failed: {}",
      String::from_utf8_lossy(&answer.body)
    );
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("merge after copy+put refused");
    };
    assert_eq!(land(&mut repo, *work, sink), 2);
    let branch_text = repo
      .index()
      .node("/branch/child", 2)
      .unwrap()
      .unwrap()
      .text()
      .unwrap();
    assert_eq!(
      repo.text(&branch_text.identity).as_deref(),
      Some(b"world!\n".as_slice())
    );
    let trunk_text = repo
      .index()
      .node("/trunk/child", 2)
      .unwrap()
      .unwrap()
      .text()
      .unwrap();
    assert_eq!(
      repo.text(&trunk_text.identity).as_deref(),
      Some(b"hello\n".as_slice())
    );
  }

  /// SVN-4 edge + siblings: Do COPY `/trunk` -> `/branch`, then:
  /// (a) DELETE `/branch/child` + PUT `/branch/child` (`201`, replaced),
  /// (b) PROPPATCH `/branch/sub` (inherited subdirectory! `207`),
  /// (c) DELETE `/branch/sub` + MKCOL `/branch/sub` (`204` then `201`, no stale open dir token).
  /// Expect: every step succeeds and MERGE lands revision 2 cleanly.
  #[test]
  fn dav_copy_dir_delete_readd_child_and_proppatch_copied_subdir_succeed() {
    let mut repo = seeded_repository();
    let hooks: Hooks<'_> = &passed;
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup("1-1"),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(
      commit.copy(&world, hooks, ("/trunk", 1), "/branch").status,
      201
    );
    assert_eq!(
      commit.delete(&world, hooks, "/branch/child", None).status,
      204
    );
    let readd = Put {
      body: WORLD_DELTA,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    assert_eq!(
      commit.put(&world, hooks, "/branch/child", &readd).status,
      201
    );
    let prop = commit.proppatch(
      &world,
      hooks,
      ("/branch/sub", None),
      (PROPPATCH_PROP, &BOUNDS),
    );
    assert_eq!(
      prop.status,
      207,
      "PROPPATCH of copied subdir failed: {}",
      String::from_utf8_lossy(&prop.body)
    );
    assert_eq!(
      commit.delete(&world, hooks, "/branch/sub", None).status,
      204
    );
    assert_eq!(commit.mkcol(&world, hooks, "/branch/sub").status, 201);
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("merge after copy+delete+readd+proppatch refused");
    };
    assert_eq!(land(&mut repo, *work, sink), 2);
  }

  /// SVN-4 sibling: Do COPY `/trunk` -> `/branch` and PROPPATCH `/branch/sub` (inherited
  /// subdirectory), then MERGE; also DELETE `/trunk/sub`, PUT `/trunk/sub`, and PROPPATCH
  /// `/trunk/sub` (replaced dir -> file). Expect: `/branch/sub` commits as a `Directory` carrying
  /// `tag=v2`, and `/trunk/sub` commits as a `File` carrying `world!\n` and `tag=v2`.
  #[test]
  fn dav_proppatch_on_copied_subdir_and_replaced_dir_to_file_uses_pending_node_kind() {
    let mut repo = seeded_repository();
    let hooks: Hooks<'_> = &passed;
    let world = World {
      index: repo.index(),
      green: &repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup("1-1"),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(
      commit.copy(&world, hooks, ("/trunk", 1), "/branch").status,
      201
    );
    let prop_dir = commit.proppatch(
      &world,
      hooks,
      ("/branch/sub", None),
      (PROPPATCH_PROP, &BOUNDS),
    );
    assert_eq!(
      prop_dir.status,
      207,
      "{}",
      String::from_utf8_lossy(&prop_dir.body)
    );
    assert_eq!(commit.delete(&world, hooks, "/trunk/sub", None).status, 204);
    let replace_put = Put {
      body: WORLD_DELTA,
      base_md5: None,
      result_md5: None,
      version_name: None,
    };
    assert_eq!(
      commit.put(&world, hooks, "/trunk/sub", &replace_put).status,
      201
    );
    let prop_file = commit.proppatch(
      &world,
      hooks,
      ("/trunk/sub", None),
      (PROPPATCH_PROP, &BOUNDS),
    );
    assert_eq!(
      prop_file.status,
      207,
      "{}",
      String::from_utf8_lossy(&prop_file.body)
    );
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("merge after proppatch on copied subdir + replaced dir->file refused");
    };
    assert_eq!(land(&mut repo, *work, sink), 2);
    let copied_sub = repo.index().node("/branch/sub", 2).unwrap().unwrap();
    assert_eq!(copied_sub.kind(), NodeKind::Directory);
    let replaced_sub = repo.index().node("/trunk/sub", 2).unwrap().unwrap();
    assert_eq!(replaced_sub.kind(), NodeKind::File);
    let text = replaced_sub.text().unwrap();
    assert_eq!(
      repo.text(&text.identity).as_deref(),
      Some(b"world!\n".as_slice())
    );
  }

  fn assert_non_canonical_node_kind_refused(commit: &DavCommit, world: &World<'_, Standalone>) {
    // Index errors (e.g. non-canonical path) must propagate as typed DAV refusals, never `None`.
    let refused = commit
      .node_kind(world, "/trunk//bad")
      .expect_err("non-canonical path must propagate IndexRefusal::PathSyntax");
    let refused_body = String::from_utf8_lossy(&refused.body);
    assert!(
      refused_body.contains("160005"),
      "expected SVN_ERR_FS_PATH_SYNTAX (160005) in DAV error body: {refused_body}"
    );
  }

  fn assert_proppatch_delete_readd_directory_commits(repo: &mut Standalone, hooks: Hooks<'_>) {
    let world = World {
      index: repo.index(),
      green: repo,
      locks: repo.locks(),
    };
    let mut commit = DavCommit::begin(
      setup("1-2"),
      &world,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_non_canonical_node_kind_refused(&commit, &world);

    // Open `/trunk/sub` via PROPPATCH, delete it, then re-create `/trunk/sub` via MKCOL and add
    // a nested child `/trunk/sub/fresh` (exercising open baton cleanup across delete + add + merge).
    assert_eq!(
      commit
        .proppatch(
          &world,
          hooks,
          ("/trunk/sub", None),
          (PROPPATCH_PROP, &BOUNDS)
        )
        .status,
      207
    );
    assert_eq!(commit.delete(&world, hooks, "/trunk/sub", None).status, 204);
    assert_eq!(commit.mkcol(&world, hooks, "/trunk/sub").status, 201);
    assert_eq!(commit.mkcol(&world, hooks, "/trunk/sub/fresh").status, 201);
    let Merged::Accepted(work, sink) = commit.merge(&world, hooks) else {
      panic!("merge after delete + mkcol must succeed");
    };
    assert_eq!(land(repo, *work, sink), 2);
    assert_eq!(
      repo
        .index()
        .node("/trunk/sub/fresh", 2)
        .unwrap()
        .unwrap()
        .kind(),
      NodeKind::Directory
    );
  }

  fn assert_duplicate_mkcol_closes_existing_baton(repo: &Standalone, hooks: Hooks<'_>) {
    // On a fresh transaction, MKCOL `/trunk/dup` opens its baton in `directories`; calling
    // `add_directory` again at `/trunk/dup` must close that open baton before attempting AddDir
    // rather than overwriting or leaking it.
    let world2 = World {
      index: repo.index(),
      green: repo,
      locks: repo.locks(),
    };
    let mut commit2 = DavCommit::begin(
      setup("2-1"),
      &world2,
      hooks,
      Box::new(crate::commit::drive::HeldTexts::new()),
    )
    .unwrap();
    assert_eq!(commit2.mkcol(&world2, hooks, "/trunk/dup").status, 201);
    assert!(commit2.directories.contains_key("trunk/dup"));
    let dup = commit2.mkcol(&world2, hooks, "/trunk/dup");
    assert_ne!(dup.status, 201);
    assert!(!commit2.directories.contains_key("trunk/dup"));
  }

  /// Do: (a) open a directory baton via PROPPATCH, delete a descendant or the directory, and
  /// re-add via `add_directory` (MKCOL/COPY) so `add_directory` closes any pre-existing open
  /// directory baton before inserting the new one; and (b) call `node_kind` with a non-canonical
  /// path (`//bad`) that `world.index.node` refuses with `IndexRefusal::PathSyntax`. Expect:
  /// (a) MERGE commits cleanly without double-closing or leaking batons, and (b) `node_kind`
  /// propagates the typed DAV refusal (`SVN_ERR_FS_PATH_SYNTAX` = 160005) rather than masking it
  /// as `Ok(None)`.
  #[test]
  fn dav_add_directory_closes_existing_baton_and_node_kind_propagates_index_errors() {
    let mut repo = seeded_repository();
    let hooks: Hooks<'_> = &passed;
    assert_proppatch_delete_readd_directory_commits(&mut repo, hooks);
    assert_duplicate_mkcol_closes_existing_baton(&repo, hooks);
  }
}
