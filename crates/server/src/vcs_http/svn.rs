//! Subversion's site on the HTTP edge (A-681 part 1; §4.17.4 item 5 "HTTP", item 10 and piece 13): each request's head
//! routed as `mod_dav_svn` routes a repository under `SVNParentPath` (the URL's first segment names the repository),
//! its credentials proved to a principal of §4.13 (git's [`Authenticator`]), its repository found ([`Repositories`]),
//! the principal's reach of it decided by the repository's policy (`crate::vcs_policy::svn_access`, A-597, A-622), and
//! the request answered by `slates_svn::dav::site` from the repository's index, green and lock table, which its owner
//! shard lends a step at a time ([`SvnStores`]) with the principal's compiled read rules (A-606), each path the answer
//! names judged by them (`mod_authz_svn`'s questions).
//!
//! **The order**, each refusal with its status:
//! 1. The route. A path whose escapes are malformed or name a slash or a NUL is `400`; a path past the request's room is
//!    `414`; a path naming no repository (the server's root) is `404`.
//! 2. The credentials, judged as git's and Mercurial's sites judge them: none, or none proving a principal, is `401`
//!    with the edge's challenges, Basic's first and then Bearer's, on every connection (stock svn sends Basic after one
//!    challenge and on every request after, as recorded; A-686: Basic with the token as the password is taken on the
//!    loopback cleartext edge as over TLS); a repeated or malformed `Authorization` is `400`; a credential record that
//!    did not answer is `503`.
//! 3. The repository's shard. A repository another shard holds moves the connection there whole (`Answer::Move`).
//! 4. The repository. None of that name, or one of another tool, is `404`.
//! 5. The policy. A principal the policy lets read none of the repository is `403`, for every request.
//! 6. The store. A repository whose store this shard does not hold is `503` (the daemon's lender:
//!    `crate::vcs_store::svn_view::ServedRecords`, the records of the repositories this shard's map holds), carrying a
//!    typed `text/plain; charset=utf-8` recovery diagnostic immediately at the head before `100 Continue` when the
//!    repository failed recovery (A-945, [`Answer::RefuseWithBody`]).
//!
//! A served request's body is read whole within the request's room (`413` past it), then answered at its end from the
//! store as `slates_svn::dav::site` decides: its status, which the reply names as it begins (`207` for a PROPFIND; the
//! route decides its status after its body, `StatusMode::AfterBody`, A-629 part 2c's engine rule), its headers and its
//! body; a file's text a piece a reply run, lent from the green each run, never held whole; a REPORT's answer a slice
//! of the room a reply run, the store lent again for each, its first slices stepped at the body's end (the task
//! yielding between them) until it has written its first bytes or ended, since they decide its status: a walk refused
//! before its first byte is answered with its error, as `mod_dav` answers one, and one refused after it ends the
//! connection (a refusal within those first slices after the first byte is `500`, nothing sent).
//!
//! **Commits** (A-681 part C, `slates_svn::dav::commit`). A POST to `!svn/me` begins a transaction over the
//! repository's records, named `REV-SEQ` and kept on the owner shard between its requests (`VcsStores`, one a
//! repository and principal, a new POST replacing the older); PUT, MKCOL, DELETE and PROPPATCH under `!svn/txr/NAME/`,
//! a COPY whose `Destination` is there, and a DELETE of `!svn/txn/NAME` each drive it a step; a MERGE naming it closes
//! it, the accepted work landed through the owner's commit step (`repository::svn_commit::land_work_authorized`) and answered
//! with the new revision. A hook the repository configures at start-commit or pre-commit refuses the commit, as the
//! svn+ssh tunnel refuses it, until hooks run. A commit presents its lock tokens as a stock client sends them: each
//! request's `If` header, then the MERGE's `S:lock-token-list` with `X-SVN-Options: keep-locks` deciding whether the
//! verdict releases them. A transaction idle past the edge's learned idle bound (`super::idle_bound_ns`) is released
//! at the table's next use, as are any its principal left when it begins another.
//!
//! **Locks** (A-681, over A-627's `slates_svn::dav::locking` and A-602's lock table): a LOCK or an UNLOCK of a public
//! path is read, judged by the repository's lock table at the owner's instant with a token drawn from the system's
//! generator, its entries landed through the owner's step as A-693 part 2's `Record::Locks` (durable as a revision
//! is), and answered as `mod_dav_svn` answers it; a landing the step refuses is answered as a commit's refusal.
//!
//! **Names.** A repository is the one named by the URL's first path segment, decoded; the rest of the path is below
//! its root (`/repo/!svn/rvr/5/trunk` is `repo`'s `/!svn/rvr/5/trunk`). A repository whose name holds a slash cannot be
//! reached over HTTP: `SVNParentPath`'s rule, which a name routed to its partition by its hash cannot widen to a
//! longest-prefix search without asking every partition (GAPS). A URL's query is not read: `mod_dav_svn`'s `?p=` and
//! `?r=` for a browser's GET are not served yet.
//!
//! **Bounds.** The exchange holds the request's path, its `Depth` and its body, each charged to the request's room
//! before it is held. The XML reader's bounds ([`xml_bounds`]) are derived from the same room: a body of the room's
//! bytes, and as many elements, nesting levels and attributes as parsed elements fit in the room, so the parsed body
//! holds at most the room again. An answer is written within the room; one past it is `500`.

use crate::repository::svn_commit::{Committed, Uncommitted};
use crate::vcs_hooks::{self, CommittedView, HookPoint, LockToken, PendingView};
use crate::vcs_store::svn_texts::SvnView;
use crate::vcs_store::svn_view::{BroughtBases, FetchedPiece};
use crate::vcs_svn::{HookSite, Hooked, MERGEINFO, NOT_AUTHORIZED, commit_meta_room, run_hook};
use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord, VcsTool};
use slates_http::Admission;
use slates_http::head::{Head, Target};
use slates_http::percent::{self, Plus};
use slates_http::reply::Status;
use slates_http_edge::connection::{Fields, StatusMode};
use slates_http_edge::credential;
use slates_rt::futures::yield_now;
use slates_svn::authz::PrincipalRules;
use slates_svn::commit::drive::{Due, Setup, Work};
use slates_svn::dav::Bounds as XmlBounds;
use slates_svn::dav::commit::{
  self as commit, Chunked, DavCommit, Hooks, MergeStep, Merged, PutStart, World as CommitWorld,
};
use slates_svn::dav::locking::{self, HttpAnswer, LockHttp, UnlockHttp};
use slates_svn::dav::response::MergeResponse;
use slates_svn::dav::revprops;
use slates_svn::dav::site::{
  self, Answer as SiteAnswer, Budget, Headers, Quantum, Report, ReportProgress, Request, Served,
};
use slates_svn::dav::xml::Element;
use slates_svn::index::NodeKind;
use slates_svn::index::{Index, Text};
use slates_svn::lock::CommitLocks;
use slates_svn::lock::{AprTime, LockTable};
use slates_svn::lock::{HeadView, LockEntry, UUID_BYTES};
use slates_svn::reads::Repository;
use std::collections::BTreeMap;

use super::git::{Authenticator, Located, Proven, Repositories, Unproven};
use super::{Answer, ClientGone, Decided, Exchange, Failed, Site, ToolLookup};
use crate::vcs_policy::{self, SvnAccess};

/// Format: the bytes an escape may not name in a repository's path: a slash, which would move a segment's boundary,
/// and NUL.
const PATH_REFUSED: &[u8] = b"/\0";

/// Format: the `Depth` header's name (RFC 4918 §10.2).
const DEPTH: &[u8] = b"depth";

/// Format: `SVN_INVALID_REVNUM` (`subversion/include/svn_types.h`, `-1`), which stock
/// `libsvn_ra_serf/commit.c` sends as `X-SVN-Version-Name: -1` on URL deletes (`A-947` Round-25
/// `R24-W2`).
const SVN_INVALID_REVNUM_TEXT: &str = "-1";

/// Format: `SVN_ERR_RA_SVN_REQUEST_SIZE`, the ra_svn category's start (210,000) plus 9
/// (`svn_error_codes.h`), mapped to HTTP `413 Content Too Large` (`A-947` Round-25 `S1`).
const SVN_ERR_RA_SVN_REQUEST_SIZE: u32 = 210_009;

/// Refusal answer (`413 Content Too Large` carrying `errcode="210009"`) when an HTTP commit
/// request's expanded metadata exceeds the configured room.
fn request_size_refusal() -> HttpAnswer {
  commit::refusal(
    SVN_ERR_RA_SVN_REQUEST_SIZE,
    "The client request size exceeds the configured limit",
  )
}

/// Expands `MERGE` lock-token paths under `target`, tracking cumulative expanded `(path, token)`
/// bytes incrementally against `request_room` BEFORE pushing so a long `MERGE` target URI cannot
/// amplify a small `S:lock-token-list` past `request_room` (`A-947` Round-25 `S1`).
fn expand_merge_tokens(
  target: &str,
  tokens: &[(String, String)],
  request_room: usize,
) -> Result<Vec<(String, String)>, HttpAnswer> {
  let prefix = target.trim_end_matches('/');
  let mut prefixed = Vec::new();
  let mut held: usize = 0;
  for (path, token) in tokens {
    let expanded_len = prefix.len().saturating_add(1).saturating_add(path.len());
    let next = held
      .saturating_add(expanded_len)
      .saturating_add(token.len());
    if next > request_room {
      return Err(request_size_refusal());
    }
    held = next;
    prefixed.push((format!("{prefix}/{path}"), token.clone()));
  }
  Ok(prefixed)
}

/// Returns the repository-level Subversion access required for HTTP `method`, failing closed to
/// [`SvnAccess::Write`] for any non-read method before opening transactions or running hooks.
fn required_access(method: &[u8]) -> SvnAccess {
  match method {
    b"GET" | b"HEAD" | b"OPTIONS" | b"PROPFIND" | b"REPORT" => SvnAccess::Read,
    _ => SvnAccess::Write,
  }
}

/// Extracts the repository tree path targeted by an HTTP WebDAV request (`method`, decoded
/// `routed_path` below the repository root), or `None` for capability discovery (`OPTIONS`),
/// transaction commit (`MERGE`, checked per changed path against `work.record.changes`), and
/// internal `!svn` endpoints without a tree path (`!svn/me`, `!svn/vcc`, `!svn/act`, `!svn/txn`,
/// `!svn/rev`).
fn dav_target_path(method: &[u8], routed_path: &str) -> Option<String> {
  if matches!(method, b"OPTIONS" | b"MERGE") {
    return None;
  }
  let segments: Vec<&str> = routed_path
    .split('/')
    .filter(|segment| !segment.is_empty())
    .collect();
  match segments.as_slice() {
    [first, kind, _id, rest @ ..]
      if *first == site::SPECIAL && matches!(*kind, "rvr" | "bc" | "ver" | "txr" | "wrk") =>
    {
      Some(format!("/{}", rest.join("/")))
    }
    [first, ..] if *first == site::SPECIAL => None,
    _ => Some(routed_path.to_owned()),
  }
}

/// Extracts the repository tree path targeted by a `COPY` request's `Destination` header when it
/// points inside `root` (`!svn/txr/...` or `!svn/wrk/...`). Returns `Ok(None)` when no
/// `Destination` header is present, or `Err(400)` when a present `Destination` header is malformed,
/// outside `root`, or contains rejected `%2F`/`%00`/`.`/`..` segments (`A-947` Round 15 `R14-S2`).
fn copy_destination_path(head: &Head<'_>, root: &str) -> Result<Option<String>, Status> {
  let Some(raw) = head
    .field(b"Destination")
    .map_err(|_| Status::BAD_REQUEST)?
  else {
    return Ok(None);
  };
  let dest = std::str::from_utf8(raw)
    .ok()
    .and_then(|text| below_root(text, root))
    .and_then(|below| dav_target_path(b"PUT", &below))
    .ok_or(Status::BAD_REQUEST)?;
  Ok(Some(dest))
}

/// Checks non-recursive source read permission and parsed `Destination` write permission at HTTP
/// head-time for an HTTP `COPY` request (A-947 Round 12 + Round 15 `R14-S2`; `DavCommit::copy` /
/// `Drive::copy_source` enforce recursive source read when the indexed node is a directory, and
/// `admit_svn_changes` re-checks all copied subtrees at `MERGE` and under the landing turn).
fn check_copy_policy(
  repository: &RepositoryRecord,
  principal: &Principal,
  head: &Head<'_>,
  routed: &Routed,
  source: &str,
) -> Option<Status> {
  match vcs_policy::svn_path_read_allowed(repository, principal, source.as_bytes()) {
    Ok(true) => {}
    Ok(false) => return Some(Status::FORBIDDEN),
    Err(_) => return Some(Status::INTERNAL_SERVER_ERROR),
  }
  let root = format!("/{}", routed.name);
  let dest = match copy_destination_path(head, &root) {
    Ok(Some(dest)) => dest,
    Ok(None) => return None,
    Err(status) => return Some(status),
  };
  match vcs_policy::svn_path_write_allowed(repository, principal, dest.as_bytes(), false) {
    Ok(true) => None,
    Ok(false) => Some(Status::FORBIDDEN),
    Err(_) => Some(Status::INTERNAL_SERVER_ERROR),
  }
}

/// Whether `principal` may `CHECKOUT` a DeltaV v1 version resource at `target`: allowed when
/// either write or delete access holds on `target` (matching HTTPv2 so delete-only principals can
/// check out a parent directory before sending `DELETE`, while per-verb `PUT`/`DELETE`/`PROPPATCH`
/// and `MERGE` enforce exact write/delete rights, `A-947` Round 13).
fn checkout_path_allowed(
  repository: &RepositoryRecord,
  principal: &Principal,
  target: &[u8],
) -> Result<bool, crate::vcs_policy::PushRefusal> {
  if vcs_policy::svn_path_write_allowed(repository, principal, target, false)? {
    return Ok(true);
  }
  vcs_policy::svn_path_write_allowed(repository, principal, target, true)
}

/// Checks repository-level and (when applicable) per-path Subversion policy for `(head, routed)`,
/// returning `None` when allowed or the HTTP refusal status (`403` / `500`) otherwise. For `COPY`,
/// checks non-recursive source read permission AND write permission on the parsed `Destination`
/// path at head-time (recursive source read for directories is enforced by `DavCommit::copy` /
/// `Drive::copy_source` once node kind is resolved, A-947 Round 12). For DeltaV v1 `CHECKOUT`,
/// allows either write or delete permission on the version target (`checkout_path_allowed`).
fn check_svn_policy(
  repository: &RepositoryRecord,
  principal: &Principal,
  head: &Head<'_>,
  routed: &Routed,
) -> Option<Status> {
  let method = head.method;
  let required = required_access(method);
  let access = match vcs_policy::svn_access(repository, principal) {
    Ok(access) => access,
    Err(_) => return Some(Status::INTERNAL_SERVER_ERROR),
  };
  if access < required {
    return Some(Status::FORBIDDEN);
  }
  let target = dav_target_path(method, &routed.path)?;
  if method == b"COPY" {
    return check_copy_policy(repository, principal, head, routed, &target);
  }
  let allowed = if required == SvnAccess::Read {
    vcs_policy::svn_path_read_allowed(repository, principal, target.as_bytes())
  } else if method == b"CHECKOUT" {
    checkout_path_allowed(repository, principal, target.as_bytes())
  } else {
    vcs_policy::svn_path_write_allowed(
      repository,
      principal,
      target.as_bytes(),
      method == b"DELETE",
    )
  };
  match allowed {
    Ok(true) => None,
    Ok(false) => Some(Status::FORBIDDEN),
    Err(_) => Some(Status::INTERNAL_SERVER_ERROR),
  }
}

/// A count as `u64`, saturating where it could not fit (no target slates ships has a wider `usize`).
fn to_u64(count: usize) -> u64 {
  u64::try_from(count).unwrap_or(u64::MAX)
}

/// A count as `usize`, saturating where it could not fit.
fn to_usize(count: u64) -> usize {
  usize::try_from(count).unwrap_or(usize::MAX)
}

/// Derived: the XML reader's bounds for a request of `room` bytes (the module doc): the body the room; a name the room;
/// elements, nesting levels and attributes as many as parsed elements (`size_of::<Element>()` each) fit in the room.
pub(crate) fn xml_bounds(room: u64) -> XmlBounds {
  let bytes = to_usize(room);
  let elements = bytes.checked_div(size_of::<Element>()).unwrap_or(bytes);
  XmlBounds {
    body_bytes: bytes,
    depth: elements,
    name_bytes: bytes,
    attributes: elements,
    elements,
  }
}

/// What a repository's store lends for one step: its index, its green, its UUID, its locks, the principal's
/// [`PrincipalRules`] compiled from the repository's `SvnPolicy` read rules (`None` only when a lender is not scoped
/// to a principal), and the instant locks are judged at.
pub(crate) struct Lent<'a, R: ?Sized> {
  /// The index.
  pub(crate) index: &'a Index,
  /// The green.
  pub(crate) repository: &'a R,
  /// The repository's UUID.
  pub(crate) uuid: &'a str,
  /// Its locks.
  pub(crate) locks: &'a LockTable,
  /// The principal's compiled read rules.
  pub(crate) rules: Option<&'a PrincipalRules>,
  /// The instant a lock's expiry is judged at, on the owner's clock.
  pub(crate) now: AprTime,
}

/// Where Subversion repositories' stores are lent on this shard (A-662: each repository's tool store, kept on its owner
/// shard with its record), afresh for each step, as git's and Mercurial's sites lend theirs, so a shard's state is never
/// held across a wait.
pub(crate) trait SvnStores {
  /// The green a repository's requests are answered from, lent for one step (a view over the records and where their
  /// texts are read, `crate::vcs_store::svn_texts::SvnView`).
  type Repository<'a>: Repository + ?Sized;
  /// Whether the store of repository `id` is held here.
  fn holds(&self, id: RepositoryId) -> bool;
  /// A fetch's hold on the generation of a repository's records it began on (A-749, §4.17.1 "A fetch's answer" rule 4),
  /// given back as it is dropped.
  type Hold;
  /// Holds repository `id`'s records as they are now: taken in the step a report's answer began, so its later slices
  /// read what that one read; none when they are not held here.
  fn hold(&mut self, id: RepositoryId) -> Option<Self::Hold>;
  /// Runs `step` over the records `hold` holds as `principal` reads them; none when they are gone.
  fn lend_held<T>(
    &mut self,
    hold: &Self::Hold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T>;
  /// The time each slice of a fetch's answer may run (A-749, §4.17.1 "A fetch's answer" rule 3): the shard's step
  /// quantum; `None` where the lender names none, and a slice is as many steps as its room.
  fn fetch_quantum(&self) -> Option<u64> {
    None
  }
  /// Runs `step` over repository `id`'s store as `principal` reads it; none when it is not held here.
  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T>;

  /// Begins an HTTP commit in repository `id` for `principal` (A-681 part C): when `activity` is
  /// `Some`, atomically verifies that `activity` is unclaimed (returning `405 Method Not Allowed`
  /// without evicting any existing in-flight transaction or running `start-commit` if already
  /// reserved, `A-947` Round 21 `R20-S1`) and reserves `activity` on the begun `DavCommit` before
  /// storing it; otherwise behaves as HTTPv2 `POST`. Returns the transaction name and start-commit
  /// due, or `None` when this lender serves no commits or does not hold `id`'s records.
  fn begin_commit(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    activity: Option<&str>,
    setup_of: impl FnOnce(String, AprTime) -> Setup,
  ) -> Option<Result<(String, Option<Due>), HttpAnswer>> {
    let _unserved = (id, principal, activity, setup_of);
    None
  }

  /// The name of the transaction `principal` holds in repository `id` that is DeltaV v1's `activity` (A-766 part 2);
  /// none where this lender serves no commits or `principal` holds none by that activity.
  fn transaction_of_activity(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    activity: &str,
  ) -> Option<String> {
    let _ = (id, principal, activity);
    None
  }

  /// Runs `step` on repository `id`'s transaction `name`, which `principal` made, over the records, keeping it unless
  /// it ended: none where this lender serves no commits or does not hold `id`'s records, `Some(None)` where no such
  /// transaction is open for `principal`.
  fn on_commit<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    name: &str,
    step: impl FnOnce(&mut DavCommit, &CommitWorld<'_, SvnView<'_>>) -> T,
  ) -> Option<Option<T>> {
    let _unserved = (id, principal, name, step);
    None
  }

  /// Judges a lock verb over repository `id`'s lock table and lands the entries it makes through the owner's step
  /// (A-681; `Record::Locks`, durable as a revision is, A-693 part 2): `judge` has the records lent with a fresh token's
  /// draw, and gives the entries and the answer; a landing the step refuses is its refusal. None where this lender
  /// serves no locks.
  async fn lock_verb(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    path: &str,
    judge: impl FnOnce(
      &Lent<'_, SvnView<'_>>,
      &mut dyn FnMut() -> [u8; UUID_BYTES],
    ) -> (Vec<LockEntry>, HttpAnswer),
  ) -> Option<Result<HttpAnswer, Uncommitted>> {
    let _unserved = (id, principal, path, judge);
    None
  }

  /// Lands `change`, a revision property change its pre-revprop-change hook allowed, on repository `id` by `principal`
  /// through the owner's step (A-702 part 2's landing, as ra_svn's change lands): the landing turn taken, the
  /// revision's properties judged afresh over the records (`slates_svn::serve::changed_properties`: a revision not
  /// held, a held value other than the one expected) and landed as `Record::RevisionProperties` with no wait between,
  /// so no other change lands in between. The judgment's or the landing's refusal as its chain; none where this lender
  /// serves no changes or does not hold `id`'s records.
  async fn change_revision_property(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    change: &slates_svn::serve::RevisionPropertyChange,
  ) -> Option<Result<(), Vec<(u32, String)>>> {
    let _unserved = (id, principal, change);
    None
  }

  /// Reads the text piece `wanted` of repository `id` through the node's changeset store, where the repository's
  /// sources read it while the piece is held (C2 stage B part 2; `FetchedPiece`, given back by its drop); none where the
  /// store could not give it, or to read where the sources hold every text in memory (the default).
  async fn fetch(
    &mut self,
    id: RepositoryId,
    wanted: slates_svn::reads::Wanted,
  ) -> Option<FetchedPiece> {
    let _ = (id, wanted);
    None
  }

  /// Returns the live repository record for `(id, name)` from the owner shard's catalog (A-947
  /// Round 11: eliminates header-time `SvnExchange` policy snapshots).
  fn live_repository(&self, id: RepositoryId, name: &str) -> Option<RepositoryRecord> {
    crate::state::with_state(|state| {
      state
        .db
        .partition()
        .repositories()
        .repository_named(name)
        .filter(|record| record.id == id)
        .cloned()
    })
    .flatten()
  }

  /// Lands an accepted `work` on repository `id`'s logs by `principal` through the owner's commit step
  /// (`crate::repository::svn_commit::land_work_authorized`): none where this lender serves no commits.
  async fn land(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    work: Work,
    texts: &dyn slates_svn::commit::drive::TextSink,
  ) -> Option<Result<Committed, Uncommitted>> {
    let _unserved = (id, principal, work, texts);
    None
  }
}

/// What a routed head names: its repository, and the path below its root.
struct Routed {
  /// The repository's name.
  name: String,
  /// The decoded path below the repository's root.
  path: String,
}

/// What a request's credentials came to.
enum Proof {
  /// The principal they prove.
  Principal(Principal),
  /// None proved: `401` with the challenges.
  Unauthorized,
  /// None decided, with this status: the `Authorization` line itself refused (`400`), or a credential record that did
  /// not answer (`503`).
  Refused(Status),
}

/// Subversion's site: the realm its challenges name, the room a request is charged to, and the authenticator,
/// repositories and stores it decides and answers with (the module doc).
pub(crate) struct SvnSite<A, R, S> {
  /// The realm a `401`'s challenges name.
  realm: std::borrow::Cow<'static, str>,
  /// The room a request's route and exchange are each charged to: the edge's request room.
  room: u64,
  /// What proves credentials.
  authenticator: A,
  /// Where repositories are found.
  repositories: R,
  /// Where their stores are read.
  stores: S,
}

impl<A: Authenticator, R: Repositories, S: SvnStores + Clone> SvnSite<A, R, S> {
  /// A site naming `realm` in its challenges, charging each request to `room`.
  pub(crate) fn new(
    realm: impl Into<std::borrow::Cow<'static, str>>,
    room: u64,
    authenticator: A,
    repositories: R,
    stores: S,
  ) -> Self {
    Self {
      realm: realm.into(),
      room,
      authenticator,
      repositories,
      stores,
    }
  }

  /// The answer to `head`, on any connection, in the module doc's order.
  pub(crate) async fn answer(&mut self, head: &Head<'_>) -> Decided<SvnExchange<S>> {
    let routed = match route(head, self.room) {
      Ok(routed) => routed,
      Err(status) => return refused_with(status, Fields::new(), false),
    };
    let principal = match self.proof(head).await {
      Proof::Principal(principal) => principal,
      Proof::Unauthorized => return self.unauthorized(),
      Proof::Refused(status) => return refused_with(status, Fields::new(), false),
    };
    self.answer_with_principal(head, routed, principal).await
  }

  /// Resolves the repository, policy, and exchange for a routed Subversion request whose
  /// `principal` is already proved.
  async fn answer_with_principal(
    &mut self,
    head: &Head<'_>,
    routed: Routed,
    principal: Principal,
  ) -> Decided<SvnExchange<S>> {
    if let Located::Elsewhere(shard) = self.repositories.locate(&routed.name) {
      return Decided {
        answer: Answer::Move { shard },
        proven: true,
      };
    }
    let Some(repository) = self
      .repositories
      .find(&routed.name)
      .filter(|repository| repository.tool == VcsTool::Subversion)
    else {
      return refused_with(Status::NOT_FOUND, Fields::new(), true);
    };
    // A repository a takeover moved from this node is answered with where it went (A-921 part 2): Subversion does not
    // follow a `307` but names its target, "Repository moved temporarily to '<url>'" (measured, svn 1.15), for its user
    // to relocate to.
    if let Some(elsewhere) = self.repositories.elsewhere(&repository).await {
      return super::git::moved(head, elsewhere);
    }
    if let Some(status) = check_svn_policy(&repository, &principal, head, &routed) {
      return refused_with(status, Fields::new(), true);
    }
    if !self.stores.holds(repository.id) {
      return super::store_unavailable(self.repositories.unrecovered(repository.id));
    }
    let asked = Asked {
      head,
      routed,
      principal,
    };
    match SvnExchange::new(self.stores.clone(), &repository, asked, self.room) {
      Ok(exchange) => Decided {
        answer: Answer::Serve {
          fields: Fields::new(),
          head_only: head.method == super::HEAD,
          status: StatusMode::AfterBody,
          exchange,
        },
        proven: true,
      },
      Err(status) => refused_with(status, Fields::new(), true),
    }
  }

  /// What `head`'s credentials prove, as git's and Mercurial's sites read them.
  async fn proof(&self, head: &Head<'_>) -> Proof {
    let credential = match credential::credential(head) {
      Ok(Some(credential)) => credential,
      Ok(None) => return Proof::Unauthorized,
      Err(refused) if refused.status() == Status::UNAUTHORIZED => return Proof::Unauthorized,
      Err(refused) => return Proof::Refused(refused.status()),
    };
    match self.authenticator.prove(&credential).await {
      Ok(proven) => Proof::Principal(proven.principal),
      Err(Unproven::Unanswered) => Proof::Refused(Status::SERVICE_UNAVAILABLE),
      Err(Unproven::Unknown | Unproven::Expired | Unproven::Revoked | Unproven::NotAToken) => {
        Proof::Unauthorized
      }
    }
  }

  /// `401` with the challenges, Basic's first and then Bearer's.
  fn unauthorized(&self) -> Decided<SvnExchange<S>> {
    let Ok(challenges) = credential::challenges(&self.realm) else {
      // A realm a challenge cannot carry is the operator's misconfiguration, never the client's.
      return refused_with(Status::INTERNAL_SERVER_ERROR, Fields::new(), false);
    };
    let fields: Fields = challenges
      .into_iter()
      .map(|challenge| (credential::WWW_AUTHENTICATE.to_vec(), challenge))
      .collect();
    refused_with(Status::UNAUTHORIZED, fields, false)
  }
}

impl<A: Authenticator, R: Repositories, S: SvnStores + Clone> Site for SvnSite<A, R, S> {
  type Exchange = SvnExchange<S>;

  /// The site's answer, whatever the connection: no step of it reads whether the connection is TLS (A-686).
  async fn decide(&mut self, head: &Head<'_>, _secure: bool) -> Decided<Self::Exchange> {
    self.answer(head).await
  }

  async fn decide_proven(
    &mut self,
    head: &Head<'_>,
    _secure: bool,
    proven: &Proven,
  ) -> Decided<Self::Exchange> {
    let routed = match route(head, self.room) {
      Ok(routed) => routed,
      Err(status) => return refused_with(status, Fields::new(), true),
    };
    self
      .answer_with_principal(head, routed, proven.principal.clone())
      .await
  }

  async fn decide_unauthenticated(
    &mut self,
    head: &Head<'_>,
    _secure: bool,
    refused: super::git::Refused,
  ) -> Decided<Self::Exchange> {
    if let Err(status) = route(head, self.room) {
      return refused_with(status, Fields::new(), false);
    }
    if refused.status() == Status::UNAUTHORIZED {
      return self.unauthorized();
    }
    refused_with(refused.status(), Fields::new(), false)
  }
}

impl<A: Authenticator, R: Repositories, S> ToolLookup for SvnSite<A, R, S> {
  async fn prove_credential(
    &self,
    credential: &credential::Credential,
  ) -> Result<Proven, Unproven> {
    self.authenticator.prove(credential).await
  }

  async fn prove_credential_tracked(
    &self,
    credential: &credential::Credential,
  ) -> Result<super::git::ProvenTracked, Unproven> {
    self.authenticator.prove_tracked(credential).await
  }

  fn locate_repository(&self, name: &str) -> Located {
    self.repositories.locate(name)
  }

  fn find_repository(&self, name: &str) -> Option<RepositoryRecord> {
    self.repositories.find(name)
  }
}

/// Decodes the first path segment of `head` within `room` using the same path-decoding boundary
/// as [`route`], returning `None` when the target names no valid repository segment.
pub(crate) fn first_path_segment(head: &Head<'_>, room: u64) -> Option<String> {
  route(head, room).ok().map(|routed| routed.name)
}

/// Format: the methods git's and Mercurial's clients send (git's smart HTTP and Git LFS: GET, HEAD and POST; hg's wire
/// protocol: GET and POST), which a Subversion request needs its special segment to be told by.
const SHARED_METHODS: [&[u8]; 3] = [b"GET", b"HEAD", b"POST"];

/// Whether a raw path `segment` equals [`site::SPECIAL`] (`!svn`) either literally or after
/// percent-decoding within `room` (rejecting escaped `/` and NUL like [`route`]).
fn is_special_segment(segment: &[u8], room: u64) -> bool {
  let special = site::SPECIAL.as_bytes();
  if segment == special {
    return true;
  }
  if !segment.contains(&b'%') || percent::names_any(segment, PATH_REFUSED) {
    return false;
  }
  let Ok(length) = percent::decoded_len(segment) else {
    return false;
  };
  if length != special.len() || Admission::new(room).charge(to_u64(length)).is_err() {
    return false;
  }
  let mut decoded = Vec::with_capacity(length);
  percent::decode_into(segment, Plus::Plus, &mut decoded).is_ok() && decoded.as_slice() == special
}

/// Whether `head` is Subversion's (A-681; the daemon's `ToolSites` routes it here): a method no
/// other tool's client sends (`OPTIONS`, `PROPFIND`, `REPORT`, `MERGE`, `PUT`, ...), or a path
/// containing the special URI's segment ([`site::SPECIAL`], raw or percent-encoded such as
/// `%21svn`) decoded within `room`.
pub(crate) fn dav_request(head: &Head<'_>, room: u64) -> bool {
  if !SHARED_METHODS.contains(&head.method) {
    return true;
  }
  let Target::Path { path, .. } = head.target else {
    return false;
  };
  path
    .split(|byte| *byte == b'/')
    .any(|segment| is_special_segment(segment, room))
}

/// Whether `path` contains a `.` or `..` dot segment, rejected identically by [`route`] and
/// [`below_root`] (`A-947` Round 17 `R16-S1`).
fn has_dot_segment(path: &str) -> bool {
  path.split('/').any(|segment| matches!(segment, "." | ".."))
}

/// Routes `head` (the module doc's names): its repository's name and the path below its root, read within `room`;
/// refused `400` where the path's escapes cannot be read or contain `.`/`..` dot segments, `414` where it is past
/// `room`, and `404` where no repository is named.
fn route(head: &Head<'_>, room: u64) -> Result<Routed, Status> {
  let Target::Path { path, .. } = head.target else {
    return Err(Status::NOT_FOUND);
  };
  if percent::names_any(path, PATH_REFUSED) {
    return Err(Status::BAD_REQUEST);
  }
  let length = percent::decoded_len(path).map_err(|_| Status::BAD_REQUEST)?;
  Admission::new(room)
    .charge(to_u64(length))
    .map_err(|_| Status::URI_TOO_LONG)?;
  let mut decoded = Vec::with_capacity(length);
  percent::decode_into(path, Plus::Plus, &mut decoded).map_err(|_| Status::BAD_REQUEST)?;
  let decoded = String::from_utf8(decoded).map_err(|_| Status::NOT_FOUND)?;
  if has_dot_segment(&decoded) {
    return Err(Status::BAD_REQUEST);
  }
  let trimmed = decoded.trim_start_matches('/');
  let (name, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
  if name.is_empty() {
    return Err(Status::NOT_FOUND);
  }
  Ok(Routed {
    name: name.to_owned(),
    path: format!("/{rest}"),
  })
}

/// A refusal with `status` and `fields`; `proven` when the request's credentials proved a principal.
fn refused_with<E>(status: Status, fields: Fields, proven: bool) -> Decided<E> {
  Decided {
    answer: Answer::Refuse { status, fields },
    proven,
  }
}

/// What a decided head asks: the head itself, its route and the principal its credentials proved.
struct Asked<'h, 'b> {
  /// The head.
  head: &'h Head<'b>,
  /// Its route.
  routed: Routed,
  /// The principal.
  principal: Principal,
}

/// What a served request's answer is, once its body ended.
enum Answered {
  /// A whole answer; its body taken by the first reply run.
  Whole {
    /// The status.
    status: Status,
    /// The headers.
    headers: Headers,
    /// The body, until the reply takes it.
    body: Vec<u8>,
  },
  /// A file's text, read from the green a piece a reply run, from `offset`.
  Text {
    /// The headers.
    headers: Headers,
    /// The text, none for an empty file.
    text: Option<Text>,
    /// How much of it the reply has given.
    offset: u64,
  },
  /// A REPORT's answer, a slice a reply run.
  Report {
    /// The headers.
    headers: Headers,
    /// The report.
    report: Report,
    /// What its first slices wrote, until the first reply run takes it.
    pending: Vec<u8>,
    /// Whether the answer is whole.
    done: bool,
  },
}

/// One slice's budget of a report's answer (A-749, §4.17.1 "A fetch's answer"): `room` bytes, taken a step of the
/// drive at a time until `quantum` has run where the lender names one, else as many steps as the room.
fn slice_budget(room: usize, quantum: Option<u64>) -> Budget {
  match quantum {
    Some(ns) => Budget {
      room,
      steps: 1,
      quantum: Some(Quantum {
        now_ns: slates_rt::futures::now_ns,
        ns,
      }),
    },
    None => Budget {
      room,
      steps: room,
      quantum: None,
    },
  }
}

/// The repository as `site` reads it for one step: what `lent` lends, under the repository root's URL path `root`.
fn served_of<'a, R: ?Sized>(lent: &'a Lent<'a, R>, root: &'a str) -> Served<'a, R> {
  Served {
    index: lent.index,
    repository: lent.repository,
    root,
    uuid: lent.uuid,
    locks: lent.locks,
    rules: lent.rules,
    now: lent.now,
  }
}

/// Steps `report` until its first bytes or its end, the records `hold` holds lent for each slice of `room` and the task yielding
/// between them (§4.3), a piece its walk waited for held in `fetched` (the exchange's, so the later slices read on in
/// it): what they come to decides the status the reply begins with, as `dav_method_report` answers a
/// report's error only while it has sent nothing. A refusal after its first bytes, within these slices, fails the
/// request `500` before any of it is sent, where `mod_dav` would have sent the bytes and ended the connection.
async fn first_slices<S: SvnStores>(
  stores: &mut S,
  asker: (&S::Hold, &Principal, &str, RepositoryId),
  mut report: Report,
  (room, fetched): (usize, &mut Option<FetchedPiece>),
) -> Result<Answered, Failed> {
  let (hold, principal, root, repository) = asker;
  let mut pending = Vec::new();
  loop {
    let budget = slice_budget(room, stores.fetch_quantum());
    let progress = stores
      .lend_held(hold, principal, |lent| {
        report.resume(&served_of(lent, root), &mut pending, budget)
      })
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    // The piece the last wait fetched stays held while the walk reads on in it, since a slice reads only a quantum of
    // the walk's steps (goal 93): the exchange's, so the later slices read on in it too, until the walk waits for
    // another or ends.
    let done = match progress {
      ReportProgress::Waiting(wanted) => {
        *fetched = None;
        // A piece the node's store cannot give fails the request: the walk would wait for it again.
        let Some(piece) = stores.fetch(repository, wanted).await else {
          let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
          return Err(Failed(Status::SERVICE_UNAVAILABLE));
        };
        *fetched = Some(piece);
        if pending.is_empty() {
          continue;
        }
        false
      }
      ReportProgress::More if pending.is_empty() => {
        yield_now().await;
        continue;
      }
      ReportProgress::More => false,
      ReportProgress::Done => {
        *fetched = None;
        let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
        true
      }
      ReportProgress::Refused(answer) => {
        *fetched = None;
        let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
        return Ok(Answered::Whole {
          status: status_of(answer.status),
          headers: answer.headers,
          body: answer.body,
        });
      }
      ReportProgress::Broken => {
        *fetched = None;
        let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
        return Err(Failed(Status::INTERNAL_SERVER_ERROR));
      }
    };
    return Ok(Answered::Report {
      headers: report.headers(),
      report,
      pending,
      done,
    });
  }
}

/// A served request's exchange (the module doc's bounds): its route, method and depth copied from the head, its body,
/// and its answer once the body has ended.
pub(crate) struct SvnExchange<S: SvnStores> {
  /// Where the repository's store is read.
  stores: S,
  /// A report's hold on the generation of the records it began on (A-749 rule 4), from the step that made it to the
  /// exchange's end.
  generation: Option<S::Hold>,
  /// The repository.
  repository: RepositoryId,
  /// The repository root's URL path, decoded (`/repo`).
  root: String,
  /// Who asks.
  principal: Principal,
  /// The method.
  method: String,
  /// The decoded path below the repository's root.
  path: String,
  /// The `Depth` header's value, if one was sent.
  depth: Option<String>,
  /// The `Label` header's value, if one was sent: DeltaV v1 names a revision of the VCC by it (`slates_svn::dav::site`'s
  /// `labelled`).
  label: Option<String>,
  /// The request's body.
  body: Vec<u8>,
  /// The room the exchange may still hold.
  room: Admission,
  /// The room the request was given, from which the XML reader's bounds and an answer's room are derived.
  request_room: u64,
  /// The answer, once made.
  answered: Option<Answered>,
  /// The text piece a report's walk or a GET's read waited for and the exchange fetched (C2 stage B part 2): a GET's
  /// until the next call has read it, which reads it whole; a walk's while it reads on in it, until it waits for another
  /// or ends; and with the exchange.
  fetched: Option<FetchedPiece>,
  /// The repository's name, the green's name a commit's messages name.
  name: String,
  /// The HTTPv2 commit headers the request sent ([`CommitHeaders`]).
  commit_headers: CommitHeaders,
  /// A PUT on a transaction's root, its body streamed into the transaction's drive run by run and never held
  /// (§4.17.1 "A push's intake"); none for every other request.
  streamed: Option<Streamed>,
}

/// A PUT whose body is streamed into its transaction (A-681): the transaction, the path below its
/// root, whether its file is begun, its active `DavCommit` PUT id (for safe abandonment on TCP
/// drop, `A-947` Round 19 `R18-W1`), and the refusal its drive met, after which the body's runs
/// are read and dropped.
struct Streamed {
  /// The transaction's name; DeltaV v1's activity where `activity` (A-766 part 2).
  transaction: String,
  /// Whether `transaction` names a DeltaV v1 activity, whose transaction is found at the PUT's first step.
  activity: bool,
  /// The path below the transaction's root.
  path: String,
  /// Whether the file's delta is open.
  begun: bool,
  /// Active `DavCommit::begin_put` identifier owned by this HTTP exchange; `None` before
  /// `begin_put` succeeds or after failure so failed concurrent PUTs never abandon another PUT.
  put_id: Option<u64>,
  /// The refusal met, which the PUT is answered with.
  refused: Option<HttpAnswer>,
  /// The base its delta waited for and the exchange brought back (`Due::Text`), held while the PUT's runs read it and
  /// given back as it ends (its drop).
  brought: BroughtBases,
}

/// The streamed PUT `method` on `path` names, when it is a PUT under a transaction's root (`!svn/txr/NAME/...`) or a
/// DeltaV v1 working resource (`!svn/wrk/ID/...`, A-766 part 2).
fn streamed_put(method: &str, path: &str) -> Option<Streamed> {
  if method != "PUT" {
    return None;
  }
  let segments: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
  let (name, rest, activity) = match segments.as_slice() {
    [first, "txr", name, rest @ ..] if *first == site::SPECIAL => (*name, rest, false),
    [first, "wrk", activity, rest @ ..] if *first == site::SPECIAL => (*activity, rest, true),
    _ => return None,
  };
  Some(Streamed {
    transaction: name.to_owned(),
    activity,
    path: format!("/{}", rest.join("/")),
    begun: false,
    put_id: None,
    refused: None,
    brought: BroughtBases::default(),
  })
}

/// Parsed `X-SVN-Version-Name` header on write/commit requests (`A-947` Round 19 `R18-S3`):
/// malformed values fail closed with HTTP `400 Bad Request` rather than silently coercing to `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VersionName {
  #[default]
  Absent,
  Valid(u64),
  Malformed,
}

/// The headers an HTTPv2 commit's requests carry (`libsvn_ra_serf/commit.c`), copied from the head.
#[derive(Clone, Debug, Default)]
struct CommitHeaders {
  /// `X-SVN-Version-Name`: an opened node's base revision.
  version_name: VersionName,
  /// `X-SVN-Base-Fulltext-MD5`.
  base_md5: Option<String>,
  /// `X-SVN-Result-Fulltext-MD5`.
  result_md5: Option<String>,
  /// `Destination`: a COPY's target URL.
  destination: Option<String>,
  /// `X-SVN-Version-Name` as sent, which a LOCK reads itself.
  version_text: Option<String>,
  /// `If`: every `If` header value presented on the request (RFC 4918 §10.4; kept raw until
  /// commit-time boundary parsing so repeated headers and UTF-8 failures are handled cleanly).
  presented: Vec<Vec<u8>>,
  /// `X-SVN-Options`: `lock-steal`, `lock-break`, `keep-locks`.
  options: Option<String>,
  /// `Timeout`: a LOCK's.
  timeout: Option<String>,
  /// `Lock-Token`: an UNLOCK's.
  lock_token: Option<String>,
}

/// Extracts an optional single-valued UTF-8 HTTP header from `head`, failing closed with
/// `400 Bad Request` on duplicate occurrences or invalid UTF-8 (`A-947` Round 20 `R19-W3`).
fn single_utf8_header(head: &Head<'_>, name: &[u8]) -> Result<Option<String>, Status> {
  match head.field(name) {
    Ok(None) => Ok(None),
    Ok(Some(value)) => String::from_utf8(value.to_vec())
      .map(Some)
      .map_err(|_| Status::BAD_REQUEST),
    Err(_) => Err(Status::BAD_REQUEST),
  }
}

impl CommitHeaders {
  /// Parses all write/commit control headers from `head`, failing closed with `400 Bad Request`
  /// if any single-valued header is duplicated or non-UTF-8 (`A-947` Round 20 `R19-W3`).
  fn parse(head: &Head<'_>, read_only: bool) -> Result<Self, Status> {
    if read_only {
      return Ok(Self::default());
    }
    let version_text = single_utf8_header(head, b"X-SVN-Version-Name")?;
    let version_name = match version_text.as_deref().map(str::trim) {
      None | Some(SVN_INVALID_REVNUM_TEXT) => VersionName::Absent,
      Some(value) if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => value
        .parse::<u64>()
        .map_or(VersionName::Malformed, VersionName::Valid),
      Some(_) => VersionName::Malformed,
    };
    Ok(Self {
      version_name,
      base_md5: single_utf8_header(head, b"X-SVN-Base-Fulltext-MD5")?,
      result_md5: single_utf8_header(head, b"X-SVN-Result-Fulltext-MD5")?,
      destination: single_utf8_header(head, b"Destination")?,
      version_text,
      presented: head.fields_named(b"If").map(<[u8]>::to_vec).collect(),
      options: single_utf8_header(head, b"X-SVN-Options")?,
      timeout: single_utf8_header(head, b"Timeout")?,
      lock_token: single_utf8_header(head, b"Lock-Token")?,
    })
  }

  /// Total header bytes held in `self` for request-room admission accounting.
  fn byte_len(&self) -> u64 {
    let text_bytes = [
      &self.base_md5,
      &self.result_md5,
      &self.destination,
      &self.version_text,
      &self.options,
      &self.timeout,
      &self.lock_token,
    ]
    .into_iter()
    .flatten()
    .fold(0u64, |acc, value| acc.saturating_add(to_u64(value.len())));
    self.presented.iter().fold(text_bytes, |acc, value| {
      acc.saturating_add(to_u64(value.len()))
    })
  }

  /// Validates `X-SVN-Version-Name` for write/commit verbs, refusing malformed values with `400`.
  fn checked_version_name(&self) -> Result<Option<u64>, HttpAnswer> {
    match self.version_name {
      VersionName::Absent => Ok(None),
      VersionName::Valid(rev) => Ok(Some(rev)),
      VersionName::Malformed => Err(commit::bad_request(
        "The X-SVN-Version-Name header is not a valid revision number",
      )),
    }
  }
}

impl<S: SvnStores> SvnExchange<S> {
  /// The exchange for `asked` on `repository`, its route, method, and single-valued control
  /// headers validated strictly (`400 Bad Request` on duplicate or non-UTF-8 single-valued
  /// headers, `431` past `room`; `A-947` Round 20 `R19-W3`).
  fn new(
    stores: S,
    repository: &RepositoryRecord,
    asked: Asked<'_, '_>,
    room: u64,
  ) -> Result<Self, Status> {
    let mut admission = Admission::new(room);
    let method = String::from_utf8(asked.head.method.to_vec()).map_err(|_| Status::BAD_REQUEST)?;
    let depth = single_utf8_header(asked.head, DEPTH)?;
    let label = single_utf8_header(asked.head, b"Label")?;
    let read_only = matches!(
      method.as_str(),
      "GET" | "HEAD" | "OPTIONS" | "PROPFIND" | "REPORT"
    );
    let commit_headers = CommitHeaders::parse(asked.head, read_only)?;
    let held = to_u64(asked.routed.path.len())
      .saturating_add(to_u64(asked.routed.name.len()))
      .saturating_add(to_u64(method.len()))
      .saturating_add(to_u64(depth.as_ref().map_or(0, String::len)))
      .saturating_add(to_u64(label.as_ref().map_or(0, String::len)))
      .saturating_add(commit_headers.byte_len());
    admission
      .charge(held)
      .map_err(|_| Status::FIELDS_TOO_LARGE)?;
    Ok(Self {
      streamed: streamed_put(&method, &asked.routed.path),
      name: asked.routed.name.clone(),
      commit_headers,
      stores,
      repository: repository.id,
      root: format!("/{}", asked.routed.name),
      principal: asked.principal,
      method,
      path: asked.routed.path,
      depth,
      label,
      body: Vec::new(),
      room: admission,
      request_room: room,
      answered: None,
      fetched: None,
      generation: None,
    })
  }
}

/// Format: `X-SVN-Options`' word asking a commit to keep the locks it presented (`SVN_DAV_OPTION_KEEP_LOCKS`).
const KEEP_LOCKS: &str = "keep-locks";
/// Format: `SVN_ERR_FS_GENERAL`, the error a lock answer that cannot be written is refused with.
const LOCK_UNWRITABLE: u32 = 160_000;
/// Format: `SVN_ERR_FS_NO_SUCH_REVISION` (`svn_error_codes.h`: filesystem category 160,000 + 6).
const NO_SUCH_REVISION: u32 = 160_006;
/// Format: `SVN_ERR_AUTHZ_UNREADABLE` (`svn_error_codes.h`: authorization category 220,000 + 1).
const AUTHZ_UNREADABLE: u32 = 220_001;
/// Format: `SVN_ERR_REPOS_BAD_ARGS` (repos category 165,000 + 2; `svn_error_codes.h`), returned on
/// forbidden `svn:wc:*`/`svn:entry:*` revision property names (`A-947` Round 23 `R22-S4`).
const SVN_ERR_REPOS_BAD_ARGS: u32 = 165_002;
/// Format: `SVN_ERR_REPOS_DISABLED_FEATURE` (repos category 165,000 + 6; `svn_error_codes.h`),
/// returned when `pre-revprop-change` is absent and mapped to HTTP `403 Forbidden` by
/// `mod_dav_svn/deadprops.c`.
const SVN_ERR_REPOS_DISABLED_FEATURE: u32 = 165_006;
/// Format: `SVN_ERR_UNSUPPORTED_FEATURE`, the error a commit meeting a configured hook is refused with.
const UNSUPPORTED_FEATURE: u32 = 200_007;
/// `SVN_ERR_INCOMPLETE_DATA`: a DeltaV v1 CHECKOUT naming no activity.
/// Format: `svn_error_codes.h`, the miscellaneous category's start (200,000) plus 3.
const SVN_ERR_INCOMPLETE_DATA: u32 = 200_003;
/// `SVN_ERR_INCORRECT_PARAMS`: a DeltaV v1 CHECKOUT naming more than one activity, or an href that is none.
/// Format: `svn_error_codes.h`, the miscellaneous category's start plus 4.
const SVN_ERR_INCORRECT_PARAMS: u32 = 200_004;
/// `SVN_ERR_APMOD_ACTIVITY_NOT_FOUND`: a DeltaV v1 CHECKOUT into an activity that does not exist.
/// Format: `svn_error_codes.h`, the `mod_dav_svn` category's start (190,000) plus 2.
const SVN_ERR_APMOD_ACTIVITY_NOT_FOUND: u32 = 190_002;
/// `SVN_ERR_APMOD_BAD_BASELINE`: a DeltaV v1 CHECKOUT of a baseline that is not the youngest.
/// Format: `svn_error_codes.h`, the `mod_dav_svn` category's start plus 3.
const SVN_ERR_APMOD_BAD_BASELINE: u32 = 190_003;
/// No Content.
/// Format: RFC 9110 §15.3.5.
const HTTP_NO_CONTENT: u16 = 204;
/// Bad Request.
/// Format: RFC 9110 §15.5.1.
const HTTP_BAD_REQUEST: u16 = 400;
/// Conflict.
/// Format: RFC 9110 §15.5.10.
const HTTP_CONFLICT: u16 = 409;
/// Not Implemented.
/// Format: RFC 9110 §15.6.2.
const HTTP_NOT_IMPLEMENTED: u16 = 501;
/// Service Unavailable: a repository whose store this shard no longer holds (module documentation, step 6).
/// Format: RFC 9110 §15.6.4.
const HTTP_SERVICE_UNAVAILABLE: u16 = 503;
/// A request body `mod_dav_svn` cannot read (`SVN_ERR_DAV_MALFORMED_DATA`).
/// Format: `svn_error_codes.h`, the DAV category's start, 175,000, plus 9.
const DAV_MALFORMED_DATA: u32 = 175_009;
/// The words a commit is refused with at a point where the repository configures a hook, which this site does not run
/// yet, as the svn+ssh tunnel words it.
const HOOK_NOT_RUN_WORDS: &str = "This server does not run this repository's hooks yet";
/// The words a change is refused with where its client hung up before its hook ended (A-733): the change does not go
/// on, and no one reads them.
const CLIENT_LEFT_WORDS: &str = "The client left before the repository's hook ended";
/// The words a LOCK is refused with where its pre-lock hook wrote more before any NUL than the site keeps of its output:
/// the token is not all here, so no lock is made with it.
const TOKEN_PAST_CAP_WORDS: &str =
  "The pre-lock hook's token is longer than the server keeps of its output";
/// The first status that is no success: a lock answered below it was made (RFC 9110 §15.4).
/// Format: RFC 9110 §15.4, the 3xx class.
const HTTP_REDIRECTION: u16 = 300;
/// The status a refused pre-hook is answered with where `dav_svn__convert_err` maps its error to none.
/// Format: `lock.c`, `HTTP_INTERNAL_SERVER_ERROR`.
const HTTP_INTERNAL_SERVER_ERROR: u16 = 500;
/// Counter: a post-lock hook that failed, its lock standing; logged as `mod_dav_svn` logs it, never told.
const POST_LOCK_FAILED: &str = "vcs_http.svn_post_lock_failed";
/// Counter: a post-unlock hook that failed, the lock gone; logged as `mod_dav_svn` logs it, never told.
const POST_UNLOCK_FAILED: &str = "vcs_http.svn_post_unlock_failed";

impl<S: SvnStores> SvnExchange<S> {
  /// The answer to an HTTPv2 commit's request (A-681 part C; `slates_svn::dav::commit`): a POST to `!svn/me`, a
  /// request on a transaction's root (`!svn/txr/NAME/...`) or on the transaction itself (`!svn/txn/NAME`), a COPY
  /// whose destination is in a transaction, or a MERGE; none for every other request, which the read side answers.
  async fn commit_side(&mut self, gone: ClientGone<'_>) -> Option<HttpAnswer> {
    if let Some(streamed) = self.streamed.take() {
      return Some(self.end_stream(streamed));
    }
    let path = self.path.clone();
    let segments: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
    let method = self.method.clone();
    match revision_resource(method.as_str(), &segments) {
      Some(revision) => Some(self.revision_proppatch(&revision, gone).await),
      None => self.commit_request(method.as_str(), &segments, gone).await,
    }
  }

  /// [`SvnExchange::commit_side`]'s requests on a commit's own paths and verbs: a transaction's or a working resource's
  /// special path first (`on_special_path`), then a POST to `!svn/me`, a DeltaV v1 MKACTIVITY, a CHECKOUT, a MERGE, a
  /// LOCK or an UNLOCK; none for every other request.
  async fn commit_request(
    &mut self,
    method: &str,
    segments: &[&str],
    gone: ClientGone<'_>,
  ) -> Option<HttpAnswer> {
    if let Some(answer) = self.on_special_path(method, segments) {
      return Some(answer);
    }
    Some(match (method, segments) {
      ("POST", [first, "me"]) if *first == site::SPECIAL => self.post(gone).await,
      ("MKACTIVITY", [first, "act", activity]) if *first == site::SPECIAL => {
        let activity = (*activity).to_owned();
        self.make_activity(&activity, gone).await
      }
      ("CHECKOUT", _) => self.checkout(segments),
      ("MERGE", _) => self.merge(gone).await,
      ("LOCK", _) => self.lock(gone).await,
      ("UNLOCK", _) => self.unlock(gone).await,
      _ => return None,
    })
  }

  /// The answer to a request on a transaction (`!svn/txn/NAME`: a DELETE aborts it, anything else is unserved), a COPY
  /// from a revision (`!svn/rvr` or `!svn/bc`), or any request on a transaction's root (`!svn/txr/NAME/...`); none for
  /// every other path. Asked before the commit's own POST, MERGE, LOCK and UNLOCK, as `commit_side` matched them.
  fn on_special_path(&mut self, method: &str, segments: &[&str]) -> Option<HttpAnswer> {
    let special = |segment: &str| segment == site::SPECIAL;
    Some(match (method, segments) {
      ("DELETE", [first, "txn", name]) if special(first) => {
        self.on_transaction(name, |commit, world, hooks| commit.abort(world, hooks))
      }
      (_, [first, "txn", _]) if special(first) => commit::unserved("This request on a transaction"),
      ("COPY", [first, "rvr" | "bc", revision, source @ ..]) if special(first) => {
        self.copy(revision, &format!("/{}", source.join("/")))
      }
      (method, [first, "txr", name, rest @ ..]) if special(first) => {
        self.on_transaction_root(method, name, &format!("/{}", rest.join("/")))
      }
      _ => return self.on_deltav_v1_path(method, segments),
    })
  }

  /// DeltaV v1's special paths (A-766 part 2): an activity's DELETE ends it; its working baseline takes the revision
  /// properties; a working resource is its transaction's root. None for every other path.
  fn on_deltav_v1_path(&mut self, method: &str, segments: &[&str]) -> Option<HttpAnswer> {
    let special = |segment: &str| segment == site::SPECIAL;
    Some(match (method, segments) {
      ("DELETE", [first, "act", activity]) if special(first) => self.delete_activity(activity),
      ("PROPPATCH", [first, "wbl", activity, _]) if special(first) => {
        self.working_baseline_proppatch(activity)
      }
      (_, [first, "wbl", _, _]) if special(first) => {
        commit::unserved("This request on a working baseline")
      }
      (method, [first, "wrk", activity, rest @ ..]) if special(first) => {
        match self.transaction_of_activity(activity) {
          Some(name) => self.on_transaction_root(method, &name, &format!("/{}", rest.join("/"))),
          None => commit::no_such_transaction(activity),
        }
      }
      _ => return None,
    })
  }

  /// The hook answer of a request that meets no hook: the transaction's own requests between its POST and its MERGE
  /// (a PUT, a MKCOL, a DELETE, a COPY, a PROPPATCH), where the drive pauses for none; the POST and the MERGE run theirs
  /// (A-733). Refused, never passed, were one ever due.
  fn hooks(&self) -> impl Fn(&Due) -> Result<(), Vec<(u32, String)>> + use<S> {
    |_due: &Due| Err(vec![(UNSUPPORTED_FEATURE, HOOK_NOT_RUN_WORDS.to_owned())])
  }

  /// What this repository's hooks need of it (A-733): its id, name and REPOS.
  fn hooked(&self) -> Hooked {
    Hooked::new(self.repository, &self.name, Hooked::shard_views())
  }

  /// Refusal answer (`403 Forbidden` / `E170001` `"Authorization failed"`).
  fn forbidden_answer() -> HttpAnswer {
    locking::error_answer(
      Status::FORBIDDEN.code,
      true,
      NOT_AUTHORIZED,
      "Authorization failed",
    )
  }

  /// Fetches the live repository record and verifies repository-level [`SvnAccess::Write`] for
  /// `self.principal` right now (A-947 Round 11: no stale header-time policy snapshot).
  fn live_write_repo(&self) -> Result<RepositoryRecord, HttpAnswer> {
    let Some(live) = self.stores.live_repository(self.repository, &self.name) else {
      return Err(Self::forbidden_answer());
    };
    match vcs_policy::svn_access(&live, &self.principal) {
      Ok(SvnAccess::Write) => Ok(live),
      _ => Err(Self::forbidden_answer()),
    }
  }

  /// Fetches the live repository record and verifies per-path write permission on `path` right now.
  fn live_path_write_allowed(&self, path: &str) -> Result<(), HttpAnswer> {
    let live = self.live_write_repo()?;
    match vcs_policy::svn_path_write_allowed(&live, &self.principal, path.as_bytes(), false) {
      Ok(true) => Ok(()),
      _ => Err(Self::forbidden_answer()),
    }
  }

  /// Compiles live commit-drive rules from the shard's current repository record, failing closed
  /// to deny-all when absent or replaced.
  fn live_commit_rules(&self) -> slates_svn::commit::drive::CommitRules {
    let live = self.stores.live_repository(self.repository, &self.name);
    vcs_policy::svn_commit_rules_for(live.as_ref(), &self.principal)
  }

  /// A POST making a transaction: its revision properties from the body's skel, the principal its author.
  async fn post(&mut self, gone: ClientGone<'_>) -> HttpAnswer {
    let user = crate::lfs::owner_name(&self.principal);
    let properties = match commit::transaction_properties(&self.body, Some(&user)) {
      Ok(properties) => properties,
      Err(_) => return commit::unserved("A POST whose body is no create-txn skel"),
    };
    match self.begin_transaction(properties, None, gone).await {
      Ok(transaction) => commit::created(&transaction),
      Err(refused) => refused,
    }
  }

  /// Begins a transaction with the revision properties `properties` (a POST's, or a DeltaV v1
  /// MKACTIVITY's author alone, `dav_svn__create_txn`), atomically reserving `activity` when
  /// `Some` before running `start-commit` (`A-947` Round 21 `R20-S1`); returns its name or the
  /// answer that refused it.
  async fn begin_transaction(
    &mut self,
    properties: Vec<(Vec<u8>, Vec<u8>)>,
    activity: Option<&str>,
    gone: ClientGone<'_>,
  ) -> Result<String, HttpAnswer> {
    let live = self.live_write_repo()?;
    let commit_rules = vcs_policy::svn_commit_rules(&live, &self.principal);
    let user = crate::lfs::owner_name(&self.principal);
    let hook_user = user.clone();
    let (root, name, room) = (
      self.root.clone(),
      self.name.clone(),
      to_usize(self.request_room),
    );
    let setup_of = move |transaction: String, now: AprTime| Setup {
      base_path: String::from("/"),
      repository_url: root,
      filesystem: name,
      transaction,
      locks: CommitLocks {
        user: Some(user),
        presented: BTreeMap::new(),
        keep: false,
      },
      now,
      room,
      rules: Some(commit_rules),
      revision_properties: properties,
    };
    let (transaction, due) =
      match self
        .stores
        .begin_commit(self.repository, &self.principal, activity, setup_of)
      {
        Some(Ok(begun)) => begun,
        Some(Err(refused)) => return Err(refused),
        None => return Err(commit::unserved("Commits")),
      };
    let meta_room = commit_meta_room(room);
    let _ = self.stores.on_commit(
      self.repository,
      &self.principal,
      &transaction,
      |commit, _| {
        commit.set_meta_room(meta_room);
      },
    );
    let Some(due) = due else {
      return Ok(transaction);
    };
    // start-commit, run where `mod_dav_svn` runs it: once the transaction is made (A-733). Its capabilities are
    // `mergeinfo`, which every stock client announces in its requests' `DAV` header.
    let base = self
      .stores
      .on_commit(
        self.repository,
        &self.principal,
        &transaction,
        |commit, _| commit.pending_base(),
      )
      .flatten()
      .unwrap_or_default();
    let named = match &due {
      Due::StartCommit { transaction } => transaction.clone(),
      Due::PreCommit { .. } => {
        return Err(commit::unserved(
          "Unexpected pre-commit hook at transaction start",
        ));
      }
      // Only a PUT's run waits for a base (`put_step`).
      Due::Text { .. } => return Err(commit::unserved("A base waited for outside a PUT")),
    };
    let ran = run_hook(
      HookSite::Http(gone),
      &self.hooked(),
      to_usize(self.request_room),
      HookPoint::SvnStartCommit,
      |env, repos| {
        vcs_hooks::svn_start_commit(
          PendingView(base),
          env,
          repos,
          &hook_user,
          &[MERGEINFO],
          &named,
        )
      },
    )
    .await;
    let answer = ran
      .verdict
      .unwrap_or_else(|| Err(vec![(UNSUPPORTED_FEATURE, CLIENT_LEFT_WORDS.to_owned())]));
    self.resume_begin_transaction(&transaction, answer)
  }

  /// Finishes [`Self::begin_transaction`] once `start-commit` completes: re-verifies live write
  /// access before calling `commit.resume_begin`, aborting and evicting the transaction with `403`
  /// if write access was revoked during the hook (`A-947` Round-18 `R17-S1`).
  fn resume_begin_transaction(
    &mut self,
    name: &str,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Result<String, HttpAnswer> {
    let live = match self.live_write_repo() {
      Ok(live) => live,
      Err(refused) => {
        let _ = self
          .stores
          .on_commit(self.repository, &self.principal, name, |commit, world| {
            let _ = commit.resume_begin(
              world,
              Err(vec![(
                UNSUPPORTED_FEATURE,
                "Commit aborted after write access revocation".to_owned(),
              )]),
            );
          });
        return Err(refused);
      }
    };
    let fresh_rules = vcs_policy::svn_commit_rules(&live, &self.principal);
    match self
      .stores
      .on_commit(self.repository, &self.principal, name, |commit, world| {
        commit.resume_begin(world, answer)?;
        commit.set_rules(Some(fresh_rules));
        Ok(())
      }) {
      Some(Some(Ok(()))) => Ok(name.to_owned()),
      Some(Some(Err(refused))) => Err(refused),
      Some(None) => Err(commit::no_such_transaction(name)),
      None => Err(commit::unserved("Commits")),
    }
  }

  /// `step` on transaction `name`: `404` where no such transaction is open for the principal.
  fn on_transaction(
    &mut self,
    name: &str,
    step: impl FnOnce(&mut DavCommit, &CommitWorld<'_, SvnView<'_>>, Hooks<'_>) -> HttpAnswer,
  ) -> HttpAnswer {
    let hooks = self.hooks();
    let rules = self.live_commit_rules();
    match self
      .stores
      .on_commit(self.repository, &self.principal, name, |commit, world| {
        if commit.is_driving() {
          commit.set_rules(Some(rules));
        }
        step(commit, world, &hooks)
      }) {
      Some(Some(answer)) => answer,
      Some(None) => commit::no_such_transaction(name),
      None => commit::unserved("Commits"),
    }
  }

  /// The transaction this principal holds that is DeltaV v1's `activity` (A-766 part 2), if any.
  fn transaction_of_activity(&mut self, activity: &str) -> Option<String> {
    self
      .stores
      .transaction_of_activity(self.repository, &self.principal, activity)
  }

  /// DeltaV v1's MKACTIVITY of `activity` (`activity.c`, `version.c` `make_activity`): delegates
  /// atomically to [`SvnStores::begin_commit`] (where `ServedRecords::begin_commit` reaps idle
  /// activities first and refuses any live duplicate or in-flight reservation with `405` before
  /// `start-commit`, `A-947` Round 21 `R20-S1`, Round 22 `R21-W1`/`R21-N1`), runs `start-commit`,
  /// and answers `201` ("Activity ... has been created.").
  async fn make_activity(&mut self, activity: &str, gone: ClientGone<'_>) -> HttpAnswer {
    let user = crate::lfs::owner_name(&self.principal);
    let Ok(properties) = commit::transaction_properties(b"( create-txn )", Some(&user)) else {
      return commit::unserved("An activity's transaction");
    };
    if let Err(refused) = self
      .begin_transaction(properties, Some(activity), gone)
      .await
    {
      return refused;
    }
    let _ = crate::state::with_state(|state| state.count(V1_ACTIVITIES, 1));
    let uri = format!(
      "{}/{}/act/{}",
      self.root.trim_end_matches('/'),
      site::SPECIAL,
      activity
    );
    slates_svn::dav::response::created("Activity", &uri, &uri)
  }

  /// Parses a DeltaV v1 `CHECKOUT` request body and returns `(apply_to_version, activity_id)`.
  fn parse_checkout_activity(&self) -> Result<(bool, String), HttpAnswer> {
    let bounds = xml_bounds(self.request_room);
    let Ok(request) = slates_svn::dav::request::checkout(&self.body, &bounds) else {
      return Err(bare_status(HTTP_BAD_REQUEST));
    };
    if request.new_activity {
      return Err(slates_svn::dav::locking::error_answer(
        HTTP_NOT_IMPLEMENTED,
        true,
        UNSUPPORTED_FEATURE,
        "CHECKOUT cannot create an activity at this time. Use MKACTIVITY first",
      ));
    }
    let href = match request.activities.as_slice() {
      [] => {
        return Err(v1_conflict(
          SVN_ERR_INCOMPLETE_DATA,
          "An activity must be provided for checkout",
        ));
      }
      [href] => href.as_str(),
      _ => {
        return Err(v1_conflict(
          SVN_ERR_INCORRECT_PARAMS,
          "Only one activity may be specified within the CHECKOUT",
        ));
      }
    };
    let activity = below_root(href, &self.root).and_then(|path| {
      let parts: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
      match parts.as_slice() {
        [first, "act", id] if *first == site::SPECIAL => Some((*id).to_owned()),
        _ => None,
      }
    });
    let Some(activity) = activity else {
      return Err(v1_conflict(
        SVN_ERR_INCORRECT_PARAMS,
        "The provided href is not an activity URI",
      ));
    };
    Ok((request.apply_to_version, activity))
  }

  /// DeltaV v1's CHECKOUT (`mod_dav.c` `dav_method_checkout`, `version.c` `dav_svn__checkout`) of the resource at
  /// `segments` into the activity its body names: the VCC (with `DAV:apply-to-version`) or the youngest baseline into
  /// the activity's working baseline, a version resource `!svn/ver/REV/PATH` into the working resource of `PATH`, its
  /// revision kept as the base its later requests are judged against; each answered `201` with the working resource's
  /// URL. Refused as `mod_dav_svn` refuses: revoked write access (`403`), no activity, more than one, one that does
  /// not exist, a baseline not the youngest, any other resource.
  fn checkout(&mut self, segments: &[&str]) -> HttpAnswer {
    let live = match self.live_write_repo() {
      Ok(live) => live,
      Err(refused) => return refused,
    };
    let (apply_to_version, activity) = match self.parse_checkout_activity() {
      Ok(parsed) => parsed,
      Err(refused) => return refused,
    };
    let target = checkout_target(segments, apply_to_version);
    if let Some(CheckoutTarget::Version(_, ref path)) = target
      && !matches!(
        checkout_path_allowed(&live, &self.principal, path.as_bytes()),
        Ok(true)
      )
    {
      return Self::forbidden_answer();
    }
    let Some(transaction) = self.transaction_of_activity(&activity) else {
      return v1_conflict(
        SVN_ERR_APMOD_ACTIVITY_NOT_FOUND,
        "The specified activity does not exist",
      );
    };
    let root = self.root.clone();
    self.on_transaction(&transaction, |commit, world, _| {
      if let Err(refused) = commit.check_mutable() {
        return refused;
      }
      let youngest = world.index.youngest();
      let working = match target {
        Some(CheckoutTarget::Baseline(revision)) => {
          if revision.unwrap_or(youngest) != youngest {
            return v1_conflict(
              SVN_ERR_APMOD_BAD_BASELINE,
              "The specified baseline is not the latest baseline, so it may not be checked out",
            );
          }
          slates_svn::dav::activity::working_baseline_uri(&root, &activity, youngest)
        }
        Some(CheckoutTarget::Version(revision, path)) => {
          if let Err(refused) = commit.check_out(&path, revision) {
            return refused;
          }
          slates_svn::dav::activity::working_uri(&root, &activity, &path)
        }
        None => {
          return v1_conflict(
            UNSUPPORTED_FEATURE,
            "CHECKOUT can only be performed on a version resource",
          );
        }
      };
      slates_svn::dav::response::created("Checked-out resource", &working, &working)
    })
  }

  /// DeltaV v1's PROPPATCH of `activity`'s working baseline: the commit's revision properties
  /// (`DavCommit::proppatch_revision_properties`), verifying live write authorization up front.
  fn working_baseline_proppatch(&mut self, activity: &str) -> HttpAnswer {
    if let Err(refused) = self.live_write_repo() {
      return refused;
    }
    let Some(transaction) = self.transaction_of_activity(activity) else {
      return commit::no_such_transaction(activity);
    };
    let body = std::mem::take(&mut self.body);
    let bounds = xml_bounds(self.request_room);
    self.on_transaction(&transaction, |commit, _, _| {
      commit.proppatch_revision_properties((&body, &bounds))
    })
  }

  /// DeltaV v1's DELETE of `activity` (`activity.c` `dav_svn__delete_activity`): its transaction aborted where it is
  /// still open, `204` either way, a merged activity's transaction being already gone.
  fn delete_activity(&mut self, activity: &str) -> HttpAnswer {
    match self.transaction_of_activity(activity) {
      Some(transaction) => self.on_transaction(&transaction, |commit, world, hooks| {
        commit.abort(world, hooks)
      }),
      None => bare_status(HTTP_NO_CONTENT),
    }
  }

  /// Resolves one RFC 4918 §10.4 `<Resource-Tag>` URI into a canonical repository path for
  /// transaction `txn_name`, accepting public repo paths and `!svn/txr/<txn>/...` or
  /// `!svn/wrk/<activity>/...` paths belonging to `txn_name`, and rejecting foreign, malformed,
  /// dot-segment, or `%2F`/`%00`-encoded tags (`A-947` Round-18 `R17-W2`).
  fn resolve_if_resource_tag(&mut self, txn_name: &str, tag: &str) -> Option<String> {
    if !valid_if_tag_syntax(tag) {
      return None;
    }
    let below = below_root(tag, &self.root)?;
    let segments: Vec<&str> = below.split('/').filter(|part| !part.is_empty()).collect();
    match segments.as_slice() {
      [first, "txr", tagged_txn, rest @ ..] if *first == site::SPECIAL => {
        (*tagged_txn == txn_name).then(|| format!("/{}", rest.join("/")))
      }
      [first, "wrk", activity, rest @ ..] if *first == site::SPECIAL => {
        (self.transaction_of_activity(activity).as_deref() == Some(txn_name))
          .then(|| format!("/{}", rest.join("/")))
      }
      [first, ..] if *first == site::SPECIAL => None,
      _ => Some(public_path(&below)),
    }
  }

  /// Parses one raw `If` header value into `(canonical_path, lock_token)` pairs appended to `out`,
  /// tracking cumulative expanded bytes incrementally against `self.request_room` BEFORE pushing
  /// (`A-947` Round-25 `S1`).
  fn resolve_one_if_header(
    &mut self,
    txn_name: &str,
    default_path: &str,
    raw: &[u8],
    out: &mut Vec<(String, String)>,
    held_bytes: &mut usize,
  ) -> Result<(), HttpAnswer> {
    let text = std::str::from_utf8(raw)
      .map_err(|_| commit::bad_request("The If header is not valid UTF-8"))?;
    let parsed = DavCommit::if_lock_tokens(text)
      .map_err(|_| commit::bad_request("The If header could not be read"))?;
    let room = to_usize(self.request_room);
    for entry in parsed {
      let target = match entry.resource {
        Some(tag) => self
          .resolve_if_resource_tag(txn_name, tag)
          .ok_or_else(|| commit::bad_request("An If header resource tag is invalid"))?,
        None => default_path.to_owned(),
      };
      let next = held_bytes
        .saturating_add(target.len())
        .saturating_add(entry.token.len());
      if next > room {
        return Err(request_size_refusal());
      }
      *held_bytes = next;
      out.push((target, entry.token.to_owned()));
    }
    Ok(())
  }

  /// Parses all `If` header values into `(canonical_path, lock_token)` pairs for transaction
  /// `txn_name`, using `default_path` for no-tag lists, returning `400 Bad Request` on malformed
  /// syntax or invalid `<Resource-Tag>` URIs (`A-947` Round-18 `R17-W2`), and returning `413`
  /// (`210009`) if cumulative expanded `(path, token)` bytes exceed `self.request_room` (`A-947`
  /// Round-25 `S1`).
  fn resolve_if_tokens(
    &mut self,
    txn_name: &str,
    default_path: &str,
    raw_headers: &[Vec<u8>],
  ) -> Result<Vec<(String, String)>, HttpAnswer> {
    let mut resolved = Vec::new();
    let mut held_bytes: usize = 0;
    for raw in raw_headers {
      self.resolve_one_if_header(txn_name, default_path, raw, &mut resolved, &mut held_bytes)?;
    }
    Ok(resolved)
  }

  /// A request on transaction `name`'s root at `path`: PUT, MKCOL, DELETE or PROPPATCH.
  fn on_transaction_root(&mut self, method: &str, name: &str, path: &str) -> HttpAnswer {
    let headers = self.commit_headers.clone();
    let version_name = match headers.checked_version_name() {
      Ok(version) => version,
      Err(refused) => return refused,
    };
    let tokens = match self.resolve_if_tokens(name, path, &headers.presented) {
      Ok(tokens) => tokens,
      Err(refused) => return refused,
    };
    let body = std::mem::take(&mut self.body);
    let bounds = xml_bounds(self.request_room);
    let method = method.to_owned();
    self.on_transaction(name, |commit, world, hooks| {
      if let Err(refused) = commit.present_all(&tokens) {
        return refused;
      }
      transaction_root_step(
        commit,
        (world, hooks),
        (&method, path),
        (version_name, &body, &bounds),
      )
    })
  }

  /// A COPY of the repository path `source` in `revision` to its `Destination` in a transaction.
  fn copy(&mut self, revision: &str, source: &str) -> HttpAnswer {
    let Ok(revision) = revision.parse::<u64>() else {
      return commit::unserved("A COPY from a revision that is no number");
    };
    let destination = self
      .commit_headers
      .destination
      .as_deref()
      .and_then(|destination| below_root(destination, &self.root));
    let Some(destination) = destination else {
      return commit::unserved("A COPY whose Destination is outside this repository");
    };
    let segments: Vec<&str> = destination
      .split('/')
      .filter(|name| !name.is_empty())
      .collect();
    let (name, rest) = match segments.as_slice() {
      [first, "txr", name, rest @ ..] if *first == site::SPECIAL => ((*name).to_owned(), rest),
      // DeltaV v1's COPY names a working resource (A-766 part 2).
      [first, "wrk", activity, rest @ ..] if *first == site::SPECIAL => {
        match self.transaction_of_activity(activity) {
          Some(name) => (name, rest),
          None => return commit::no_such_transaction(activity),
        }
      }
      _ => return commit::unserved("A COPY whose Destination is no transaction's"),
    };
    let name = name.as_str();
    let target = format!("/{}", rest.join("/"));
    let presented = self.commit_headers.presented.clone();
    let tokens = match self.resolve_if_tokens(name, &target, &presented) {
      Ok(tokens) => tokens,
      Err(refused) => return refused,
    };
    self.on_transaction(name, |commit, world, hooks| {
      if let Err(refused) = commit.present_all(&tokens) {
        return refused;
      }
      commit.copy(world, hooks, (source, revision), &target)
    })
  }

  /// Executes one revision-property change against the live repository policy and live shard
  /// hooks (A-947 Round 11: re-verified on every property of a multi-property `PROPPATCH`).
  async fn revision_proppatch_one(
    &mut self,
    change: &slates_svn::serve::RevisionPropertyChange,
    user: &str,
    room: usize,
    gone: ClientGone<'_>,
  ) -> Result<(), HttpAnswer> {
    let live = self.live_write_repo()?;
    let live_read_rules = vcs_policy::svn_read_rules(&live, &self.principal);
    let judged = self.stores.lend(self.repository, &self.principal, |lent| {
      match slates_svn::serve::revision_property_refused(lent.index, Some(&live_read_rules), change)
      {
        Some(chain) => Err(chain),
        None => slates_svn::serve::pre_revprop_change(
          lent.index,
          lent.repository,
          change,
          user.to_owned(),
        ),
      }
    });
    let (old, mut call) = match judged {
      Some(Ok(judged)) => judged,
      Some(Err(chain)) => return Err(revprop_refused(&chain)),
      None => return Err(bare_status(HTTP_SERVICE_UNAVAILABLE)),
    };
    if !live
      .policy
      .hooks
      .iter()
      .any(|hook| HookPoint::of(hook.point) == HookPoint::SvnPreRevpropChange)
    {
      return Err(pre_revprop_disabled_answer());
    }
    let hooked = self.hooked();
    match crate::vcs_svn::revision_property_hook(
      HookSite::Http(gone),
      &hooked,
      room,
      HookPoint::SvnPreRevpropChange,
      &call,
    )
    .await
    {
      Some(Ok(())) => {}
      Some(Err(chain)) => return Err(hook_refused(&chain)),
      None => {
        return Err(hook_refused(&[(
          UNSUPPORTED_FEATURE,
          CLIENT_LEFT_WORDS.to_owned(),
        )]));
      }
    }
    match self
      .stores
      .change_revision_property(self.repository, &self.principal, change)
      .await
    {
      Some(Ok(())) => {}
      Some(Err(chain)) => return Err(revprop_refused(&chain)),
      None => return Err(bare_status(HTTP_SERVICE_UNAVAILABLE)),
    }
    call.value = old.unwrap_or_default();
    match crate::vcs_svn::revision_property_hook(
      HookSite::Http(gone),
      &hooked,
      room,
      HookPoint::SvnPostRevpropChange,
      &call,
    )
    .await
    {
      Some(Ok(())) => Ok(()),
      // The change stands: `svn_repos_fs_change_rev_prop4` returns post-revprop-change's failure after it.
      Some(Err(chain)) => Err(hook_refused(&chain)),
      None => Err(hook_refused(&[(
        UNSUPPORTED_FEATURE,
        CLIENT_LEFT_WORDS.to_owned(),
      )])),
    }
  }

  /// Validates live write authorization, revision existence (`404`/`160006`), and whole-revision
  /// readability (`403`/`220001`) for `PROPPATCH !svn/rev/<revision>` ahead of any property loop
  /// so an empty `<D:propertyupdate>` cannot return `207` on a nonexistent or unreadable revision
  /// (`A-947` Round 22 `R21-S1`).
  fn validate_revision_proppatch_target(&mut self, revision: u64) -> Result<(), HttpAnswer> {
    let live = self.live_write_repo()?;
    let live_read_rules = vcs_policy::svn_read_rules(&live, &self.principal);
    let checked = self.stores.lend(self.repository, &self.principal, |lent| {
      if revision > lent.index.youngest() {
        return Err(vec![(
          NO_SUCH_REVISION,
          format!("No such revision {revision}"),
        )]);
      }
      match slates_svn::reads::revision_wholly_readable(
        lent.index,
        Some(&live_read_rules),
        revision,
      ) {
        Ok(true) => Ok(()),
        Ok(false) => Err(vec![(
          AUTHZ_UNREADABLE,
          format!("Write denied:  not authorized to read all of revision {revision}"),
        )]),
        Err(failure) => Err(vec![failure]),
      }
    });
    match checked {
      Some(Ok(())) => Ok(()),
      Some(Err(chain)) => Err(hook_refused(&chain)),
      None => Err(bare_status(HTTP_SERVICE_UNAVAILABLE)),
    }
  }

  /// A PROPPATCH of revision `revision`'s resource (`slates_svn::dav::revprops`; `deadprops.c` `save_value`, each
  /// property one `svn_repos_fs_change_rev_prop4`): validates write access, revision existence,
  /// and whole-revision readability up front (even on empty property updates, `A-947` Round 22
  /// `R21-S1`), then each change in the body's order re-reads the live repository policy and
  /// verifies live authorization + `pre-revprop-change` presence (refusing `403`/`E165006` when
  /// cleared), runs `pre-revprop-change`, lands through the owner's step, then runs
  /// `post-revprop-change` with the old value; `207` with each property's `200` once all are made.
  async fn revision_proppatch(&mut self, revision: &str, gone: ClientGone<'_>) -> HttpAnswer {
    let Ok(revision) = revision.parse::<u64>() else {
      return commit::unserved("A PROPPATCH of a revision that is no number");
    };
    let bounds = xml_bounds(self.request_room);
    let changes = match revprops::revision_property_changes(revision, &self.body, &bounds) {
      Ok(changes) => changes,
      Err(_) => {
        return locking::error_answer(
          HTTP_BAD_REQUEST,
          true,
          DAV_MALFORMED_DATA,
          "The PROPPATCH body could not be read",
        );
      }
    };
    if let Err(refused) = self.validate_revision_proppatch_target(revision) {
      return refused;
    }
    let user = crate::lfs::owner_name(&self.principal);
    let room = to_usize(self.request_room);
    for change in &changes {
      if let Err(refused) = self.revision_proppatch_one(change, &user, room, gone).await {
        return refused;
      }
    }
    revprops::revision_proppatched(&changes)
  }

  /// Resolves the transaction name from a MERGE `<D:source>` path (`!svn/txn/NAME` or DeltaV v1
  /// `!svn/act/ACTIVITY`).
  fn merge_transaction_name(&mut self, source: &str) -> Result<String, HttpAnswer> {
    let segments: Vec<&str> = source.split('/').filter(|name| !name.is_empty()).collect();
    match segments.as_slice() {
      [first, "txn", name] if *first == site::SPECIAL => Ok((*name).to_owned()),
      // DeltaV v1 merges its activity (A-766 part 2).
      [first, "act", activity] if *first == site::SPECIAL => self
        .transaction_of_activity(activity)
        .ok_or_else(|| commit::no_such_transaction(activity)),
      _ => Err(commit::unserved(
        "A MERGE of something but a transaction or an activity",
      )),
    }
  }

  /// Runs `HookPoint::SvnPreCommit` for an authorized HTTP MERGE transaction, verifying live shard
  /// authorization immediately beforehand and returning `Some` refusal when rejected or disconnected.
  async fn run_pre_commit_hook(
    &self,
    due: Due,
    base: u64,
    presented: Vec<(String, String)>,
    gone: ClientGone<'_>,
  ) -> Option<HttpAnswer> {
    if let Err(refused) = self.live_write_repo() {
      return Some(refused);
    }
    let named = match due {
      Due::PreCommit { transaction } => transaction,
      Due::StartCommit { .. } => {
        return Some(commit::unserved("Unexpected start-commit hook at MERGE"));
      }
      // Only a PUT's run waits for a base (`put_step`).
      Due::Text { .. } => return Some(commit::unserved("A base waited for outside a PUT")),
    };
    let tokens: Vec<LockToken> = presented
      .into_iter()
      .map(|(path, token)| LockToken { path, token })
      .collect();
    let ran = run_hook(
      HookSite::Http(gone),
      &self.hooked(),
      to_usize(self.request_room),
      HookPoint::SvnPreCommit,
      |env, repos| vcs_hooks::svn_pre_commit(PendingView(base), env, repos, &named, &tokens),
    )
    .await;
    match ran.verdict {
      Some(Ok(())) => None,
      Some(Err(chain)) => Some(hook_refused(&chain)),
      None => Some(hook_refused(&[(
        UNSUPPORTED_FEATURE,
        CLIENT_LEFT_WORDS.to_owned(),
      )])),
    }
  }

  /// Inner step executed on the open `commit` during [`Self::step_merge_transaction`].
  fn step_merge_in(
    live: &RepositoryRecord,
    principal: &Principal,
    commit: &mut DavCommit,
    world: &CommitWorld<'_, SvnView<'_>>,
    (target, keep, tokens, request_room): (&str, bool, &[(String, String)], usize),
  ) -> Result<SteppedMerge, HttpAnswer> {
    commit.check_mutable()?;
    let commit_rules = vcs_policy::svn_commit_rules(live, principal);
    commit.set_rules(Some(commit_rules));
    let presented = expand_merge_tokens(target, tokens, request_room)
      .and_then(|prefixed| commit.present_all(&prefixed));
    if let Err(refused) = presented {
      let _ = commit.abort(world, &|_| Ok(()));
      return Err(refused);
    }
    commit.keep_locks(keep)?;
    let step = commit.merge_hooked(world);
    let base = commit.pending_base();
    let presented = commit.pending_tokens();
    let paths: Vec<String> = presented.iter().map(|(path, _)| path.clone()).collect();
    match step {
      MergeStep::Done(Merged::Accepted(work, texts)) => {
        if crate::vcs_svn::admit_pending_changes(
          live,
          principal,
          world.index,
          base,
          &work.record.changes,
          (&paths, keep),
        )
        .is_err()
        {
          return Err(Self::forbidden_answer());
        }
        Ok(SteppedMerge::Done(work, texts))
      }
      MergeStep::Done(Merged::Refused(refused)) => Err(refused),
      // Only a PUT's run waits for a base (`put_step`).
      MergeStep::Hook(Due::Text { .. }) => {
        let _ = commit.resume_merge(
          world,
          Err(vec![(
            UNSUPPORTED_FEATURE,
            "A base waited for outside a PUT".to_owned(),
          )]),
        );
        Err(commit::unserved("A base waited for outside a PUT"))
      }
      MergeStep::Hook(due) => {
        let changes = commit.pending_changes();
        if crate::vcs_svn::admit_pending_changes(
          live,
          principal,
          world.index,
          base,
          &changes,
          (&paths, keep),
        )
        .is_err()
        {
          let _ = commit.resume_merge(
            world,
            Err(vec![(
              crate::vcs_svn::NOT_AUTHORIZED,
              "Authorization failed".to_owned(),
            )]),
          );
          return Err(Self::forbidden_answer());
        }
        Ok(SteppedMerge::Hook {
          due,
          base,
          presented,
        })
      }
    }
  }

  /// Presents MERGE lock tokens on `commit` (enforcing live `CommitRules` per path) and closes up
  /// to `pre-commit` while keeping `commit` open in `dav_commits` when `HookPoint::SvnPreCommit`
  /// is due, verifying live `admit_pending_changes` (including presented lock paths) BEFORE any
  /// `pre-commit` hook runs (`A-947` Round 15 `R14-B4`, `R14-S1`).
  fn step_merge_transaction(
    &mut self,
    name: &str,
    target: &str,
    keep: bool,
    tokens: &[(String, String)],
  ) -> Result<SteppedMerge, HttpAnswer> {
    let live = self.live_write_repo()?;
    let request_room = to_usize(self.request_room);
    let stepped = self
      .stores
      .on_commit(self.repository, &self.principal, name, |commit, world| {
        Self::step_merge_in(
          &live,
          &self.principal,
          commit,
          world,
          (target, keep, tokens, request_room),
        )
      });
    match stepped {
      Some(Some(result)) => result,
      Some(None) => Err(commit::no_such_transaction(name)),
      None => Err(commit::unserved("Commits")),
    }
  }

  /// Finishes an open HTTP `MERGE` transaction after `HookPoint::SvnPreCommit` succeeds, re-loading
  /// live shard rules and policy before invoking `commit.resume_merge(world, Ok(()))` (`A-947`
  /// Round 15 `R14-S1`, `R14-B4`).
  fn resume_merge_transaction(&mut self, name: &str) -> Result<AcceptedMerge, HttpAnswer> {
    let live = match self.live_write_repo() {
      Ok(live) => live,
      Err(refused) => {
        self.abort_merge_transaction(name);
        return Err(refused);
      }
    };
    let commit_rules = vcs_policy::svn_commit_rules(&live, &self.principal);
    let resumed = self
      .stores
      .on_commit(self.repository, &self.principal, name, |commit, world| {
        commit.set_rules(Some(commit_rules));
        let base = commit.pending_base();
        let keep_locks = commit.pending_keep_locks();
        let presented_paths: Vec<String> = commit
          .pending_tokens()
          .into_iter()
          .map(|(path, _)| path)
          .collect();
        let pending_changes = commit.pending_changes();
        if crate::vcs_svn::admit_pending_changes(
          &live,
          &self.principal,
          world.index,
          base,
          &pending_changes,
          (&presented_paths, keep_locks),
        )
        .is_err()
        {
          let _ = commit.resume_merge(
            world,
            Err(vec![(
              crate::vcs_svn::NOT_AUTHORIZED,
              "Authorization failed".to_owned(),
            )]),
          );
          return Err(Self::forbidden_answer());
        }
        match commit.resume_merge(world, Ok(())) {
          Merged::Accepted(work, texts) => {
            if crate::vcs_svn::admit_pending_changes(
              &live,
              &self.principal,
              world.index,
              base,
              &work.record.changes,
              (&presented_paths, keep_locks),
            )
            .is_err()
            {
              return Err(Self::forbidden_answer());
            }
            Ok((work, texts))
          }
          Merged::Refused(refused) => Err(refused),
        }
      });
    match resumed {
      Some(Some(result)) => result,
      Some(None) => Err(commit::no_such_transaction(name)),
      None => Err(commit::unserved("Commits")),
    }
  }

  /// Closes and removes an open HTTP `MERGE` transaction when `HookPoint::SvnPreCommit` rejects
  /// or live write access is revoked during the hook (`A-947` Round 15 `R14-S1`).
  fn abort_merge_transaction(&mut self, name: &str) {
    let _ = self
      .stores
      .on_commit(self.repository, &self.principal, name, |commit, world| {
        let _ = commit.resume_merge(
          world,
          Err(vec![(
            UNSUPPORTED_FEATURE,
            "Commit aborted after pre-commit refusal".to_owned(),
          )]),
        );
      });
  }

  /// A MERGE of the transaction its body names: lock tokens validated, authorized per-path BEFORE
  /// `HookPoint::SvnPreCommit` while keeping the open transaction and `svn:txn-*` properties alive
  /// during the hook, resumed with fresh live policy after the hook succeeds, landed through the
  /// owner's step (which re-checks live shard authorization synchronously inside
  /// `authorize_commit_in`), and answered with the new revision (`merge.c` `dav_svn__merge_response`).
  async fn merge(&mut self, gone: ClientGone<'_>) -> HttpAnswer {
    let bounds = xml_bounds(self.request_room);
    let Ok(request) = slates_svn::dav::request::merge(&self.body, &bounds) else {
      return commit::unserved("A MERGE whose body cannot be read");
    };
    let Some(source) = below_root(&request.source, &self.root) else {
      return commit::unserved("A MERGE of something outside this repository");
    };
    let name = match self.merge_transaction_name(&source) {
      Ok(name) => name,
      Err(refused) => return refused,
    };
    let target = self.path.clone();
    let keep = self
      .commit_headers
      .options
      .as_deref()
      .is_some_and(|options| options.contains(KEEP_LOCKS));
    let (work, texts) =
      match self.step_merge_transaction(&name, &target, keep, &request.lock_tokens) {
        Ok(SteppedMerge::Done(work, texts)) => (work, texts),
        Ok(SteppedMerge::Hook {
          due,
          base,
          presented,
        }) => {
          if let Some(refused) = self.run_pre_commit_hook(due, base, presented, gone).await {
            self.abort_merge_transaction(&name);
            return refused;
          }
          match self.resume_merge_transaction(&name) {
            Ok(accepted) => accepted,
            Err(refused) => return refused,
          }
        }
        Err(refused) => return refused,
      };
    self.land_merged(*work, &*texts, gone).await
  }

  /// Lands authorized `work` on the owner shard (where `authorize_work_in` re-checks the live
  /// shard policy and index before committing), runs `post-commit`, and formats the MERGE reply.
  async fn land_merged(
    &mut self,
    work: Work,
    texts: &dyn slates_svn::commit::drive::TextSink,
    gone: ClientGone<'_>,
  ) -> HttpAnswer {
    if let Err(refused) = self.live_write_repo() {
      return refused;
    }
    let transaction = work.record.transaction.clone();
    // A-740: a shard stuck landing a revision names it.
    let landing = slates_rt::futures::doing("vcs_http::svn::land");
    let landed = self
      .stores
      .land(self.repository, &self.principal, work, texts)
      .await;
    drop(landing);
    match landed {
      Some(Ok(committed)) => {
        // post-commit, once the revision stands: its failure is the MERGE response's `S:post-commit-err` (A-733).
        let revision = committed.revision;
        let post = run_hook(
          HookSite::Http(gone),
          &self.hooked(),
          to_usize(self.request_room),
          HookPoint::SvnPostCommit,
          |env, repos| {
            vcs_hooks::svn_post_commit(CommittedView(revision), env, repos, revision, &transaction)
          },
        )
        .await;
        merged_answer(
          &self.root,
          &committed,
          to_usize(self.request_room),
          post.post_commit_error,
        )
      }
      Some(Err(uncommitted)) => not_committed(&uncommitted),
      None => commit::unserved("Commits"),
    }
  }
}

/// Accepted HTTP `MERGE` work and its held texts ready to land on the owner shard.
type AcceptedMerge = (Box<Work>, Box<dyn slates_svn::commit::drive::TextSink>);

/// Explicit outcome of stepping an HTTP `MERGE` transaction up to `pre-commit` (`A-947` Round 15
/// `R14-S1`).
enum SteppedMerge {
  /// No `pre-commit` hook configured; work is already judged and authorized.
  Done(Box<Work>, Box<dyn slates_svn::commit::drive::TextSink>),
  /// `HookPoint::SvnPreCommit` must run while the transaction stays open in `dav_commits`.
  Hook {
    /// Pending `pre-commit` hook.
    due: Due,
    /// Transaction base revision supplied to `SvnPreCommit`.
    base: u64,
    /// Lock tokens presented by the transaction for `SvnPreCommit`.
    presented: Vec<(String, String)>,
  },
}

impl<S: SvnStores> Drop for SvnExchange<S> {
  /// Releases any pinned text piece and reclaims idle cached base-text retention back to the shard
  /// budget (`A-955` R3 follow-up #1), then abandons an active streaming PUT if the HTTP exchange
  /// is dropped mid-body (e.g. client TCP disconnect), closing its transaction so a later `MERGE`
  /// never commits an incomplete file; does nothing for PUT abandonment when `put_id` is `None`
  /// (failed concurrent PUT or completed `end_stream`, `A-947` Round 19 `R18-W1`).
  fn drop(&mut self) {
    self.reclaim_fetched();
    let Some(streamed) = self.streamed.take() else {
      return;
    };
    let Some(put_id) = streamed.put_id else {
      return;
    };
    let Ok(name) = self.streamed_transaction(&streamed) else {
      return;
    };
    let hooks = self.hooks();
    let _ = self
      .stores
      .on_commit(self.repository, &self.principal, &name, |commit, world| {
        commit.abandon_put(world, &hooks, put_id);
      });
  }
}

impl<S: SvnStores> SvnExchange<S> {
  /// Drops any pinned piece held by this exchange and reclaims idle `Pieces::cached` retention on
  /// the owning shard back to zero (`A-955` R3 follow-up #1).
  fn reclaim_fetched(&mut self) {
    self.fetched = None;
    let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
  }

  /// One run of a streamed PUT's body handed to its transaction's drive (the file begun at the first run, its `If`
  /// tokens presented then), and held no longer; a run after a refusal is dropped. A run whose delta's base was let go
  /// (A-760 (b) 4d) waits while the base is brought back whole, then is taken again: once, since the run taken again
  /// waits for nothing. Keeps `self.streamed` populated across `.await` so cancellation/TCP drop
  /// during `Due::Text` still triggers [`Drop`] cleanup (`A-947` Round 19 `R18-W1`).
  async fn stream(&mut self, run: &[u8]) {
    let Some(mut streamed) = self.streamed.take() else {
      return;
    };
    if streamed.refused.is_none() {
      let mut outcome = self.put_step(&mut streamed, Some(run));
      streamed.begun = true;
      if let Ok(Chunked::Wants(identity)) = outcome {
        let mut brought = std::mem::take(&mut streamed.brought);
        self.streamed = Some(streamed);
        let answer = brought.bring(self.repository, identity).await;
        let Some(mut resumed) = self.streamed.take() else {
          return;
        };
        resumed.brought = brought;
        outcome = self.resume_put(&mut resumed, answer);
        streamed = resumed;
      }
      streamed.refused = match outcome {
        Ok(Chunked::Taken) => None,
        Ok(Chunked::Wants(_)) => {
          streamed.put_id = None;
          Some(commit::unserved("A base waited for twice"))
        }
        Err(refused) => {
          streamed.put_id = None;
          Some(refused)
        }
      };
    }
    self.streamed = Some(streamed);
  }

  /// The run a streamed PUT left waiting for its base, taken again with `answer` (`DavCommit::resume_chunk`).
  fn resume_put(
    &mut self,
    streamed: &mut Streamed,
    answer: Result<(), Vec<(u32, String)>>,
  ) -> Result<Chunked, HttpAnswer> {
    let Some(put_id) = streamed.put_id else {
      return Err(commit::unserved("A PUT resume with no active PUT"));
    };
    let name = self.streamed_transaction(streamed)?;
    let hooks = self.hooks();
    let rules = self.live_commit_rules();
    match self
      .stores
      .on_commit(self.repository, &self.principal, &name, |commit, world| {
        if commit.is_putting(put_id) {
          commit.set_rules(Some(rules));
        }
        commit.resume_chunk(world, &hooks, put_id, answer)
      }) {
      Some(Some(resumed)) => resumed,
      Some(None) => Err(commit::no_such_transaction(&name)),
      None => Err(commit::unserved("Commits")),
    }
  }

  /// A streamed PUT's end: its refusal, or its file begun (a body with no run) and ended.
  fn end_stream(&mut self, mut streamed: Streamed) -> HttpAnswer {
    if let Some(refused) = streamed.refused {
      return refused;
    }
    let started = if streamed.begun {
      Ok(())
    } else {
      self.put_step(&mut streamed, None).map(|_| ())
    };
    if let Err(refused) = started {
      return refused;
    }
    let Some(put_id) = streamed.put_id else {
      return commit::unserved("A PUT end with no active PUT");
    };
    let hooks = self.hooks();
    let name = match self.streamed_transaction(&streamed) {
      Ok(name) => name,
      Err(refused) => return refused,
    };
    let rules = self.live_commit_rules();
    match self
      .stores
      .on_commit(self.repository, &self.principal, &name, |commit, world| {
        if commit.is_putting(put_id) {
          commit.set_rules(Some(rules));
        }
        commit.end_put(world, &hooks, put_id)
      }) {
      Some(Some(answer)) => answer,
      Some(None) => commit::no_such_transaction(&name),
      None => commit::unserved("Commits"),
    }
  }

  /// The transaction a streamed PUT is on: its own name, or the one DeltaV v1's activity names (A-766 part 2).
  fn streamed_transaction(&mut self, streamed: &Streamed) -> Result<String, HttpAnswer> {
    if !streamed.activity {
      return Ok(streamed.transaction.clone());
    }
    self
      .stores
      .transaction_of_activity(self.repository, &self.principal, &streamed.transaction)
      .ok_or_else(|| commit::no_such_transaction(&streamed.transaction))
  }

  /// One step of a streamed PUT on its transaction: validates headers, begins the file where not
  /// yet begun (recording its `put_id` immediately), then hands `run` as the delta's next chunk.
  fn put_step(
    &mut self,
    streamed: &mut Streamed,
    run: Option<&[u8]>,
  ) -> Result<Chunked, HttpAnswer> {
    let name = self.streamed_transaction(streamed)?;
    let headers = self.commit_headers.clone();
    let version_name = headers.checked_version_name()?;
    let (begun, path) = (streamed.begun, streamed.path.as_str());
    let tokens = if begun {
      Vec::new()
    } else {
      self.resolve_if_tokens(&name, path, &headers.presented)?
    };
    let hooks = self.hooks();
    let rules = self.live_commit_rules();
    let mut put_id = streamed.put_id;
    let stepped =
      self
        .stores
        .on_commit(self.repository, &self.principal, &name, |commit, world| {
          let active_id = if !begun {
            if commit.is_driving() {
              commit.set_rules(Some(rules));
            }
            commit.present_all(&tokens)?;
            let start = PutStart {
              base_md5: headers.base_md5.as_deref(),
              result_md5: headers.result_md5.as_deref(),
              version_name: version_name.or_else(|| commit.checked_out(path)),
            };
            let id = commit.begin_put(world, &hooks, path, &start)?;
            put_id = Some(id);
            id
          } else {
            let Some(id) = put_id else {
              return Err(commit::unserved("A PUT chunk with no active PUT"));
            };
            if commit.is_putting(id) {
              commit.set_rules(Some(rules));
            }
            id
          };
          run.map_or(Ok(Chunked::Taken), |run| {
            commit.put_chunk(world, &hooks, active_id, run)
          })
        });
    streamed.put_id = put_id;
    match stepped {
      Some(Some(stepped)) => stepped,
      Some(None) => Err(commit::no_such_transaction(&name)),
      None => Err(commit::unserved("Commits")),
    }
  }

  /// A LOCK of the public path the request names (`slates_svn::dav::locking`, A-627): verifies
  /// live authorization, reads and runs `pre-lock` against live shard policy, judges by the lock
  /// table at the owner's instant with a fresh token, lands entries, and runs `post-lock`.
  async fn lock(&mut self, gone: ClientGone<'_>) -> HttpAnswer {
    let user = crate::lfs::owner_name(&self.principal);
    let path = public_path(&self.path);
    if let Err(refused) = self.live_path_write_allowed(&path) {
      return refused;
    }
    let headers = self.commit_headers.clone();
    let body = std::mem::take(&mut self.body);
    let bounds = xml_bounds(self.request_room);
    let (filesystem, room, depth) = (
      self.name.clone(),
      to_usize(self.request_room),
      self.depth.clone(),
    );
    // pre-lock, run where `svn_repos_fs_lock` runs it: once the request reads as a lock, before the table judges it
    // (A-733). Any initial refusal returns immediately without falling through to `lock_verb`, so concurrent commits
    // can never turn a skipped-hook refusal into an unhooked lock (`A-947` Round 21 `R20-W1`).
    let (comment, steal) = match self.stores.lend(self.repository, &self.principal, |lent| {
      let asked = LockHttp {
        path: &path,
        user: Some(&user),
        body: &body,
        depth: depth.as_deref(),
        timeout: headers.timeout.as_deref(),
        options: headers.options.as_deref(),
        version_name: headers.version_text.as_deref(),
      };
      let head = IndexHead(lent.index);
      locking::lock_request(&asked, &head, lent.now, &bounds)
        .map(|plan| (plan.request.comment, plan.request.steal))
        .map_err(|refused| refused.answer())
    }) {
      Some(Ok(planned)) => planned,
      Some(Err(refused)) => return refused,
      None => return commit::unserved("Locks"),
    };
    let mut token = None;
    let comment = comment
      .map(|comment| String::from_utf8_lossy(&comment).into_owned())
      .unwrap_or_default();
    let ran = run_hook(
      HookSite::Http(gone),
      &self.hooked(),
      room,
      HookPoint::SvnPreLock,
      |env, repos| {
        vcs_hooks::svn_pre_lock(CommittedView(0), env, repos, &path, &user, &comment, steal)
      },
    )
    .await;
    match (ran.verdict, ran.token) {
      (Some(Err(chain)), _) => return hook_refused(&chain),
      (None, _) => return hook_refused(&[(UNSUPPORTED_FEATURE, CLIENT_LEFT_WORDS.to_owned())]),
      (Some(Ok(())), Some(vcs_hooks::SvnLockToken::Given(given))) => {
        token = Some(String::from_utf8_lossy(&given).into_owned());
      }
      (Some(Ok(())), Some(vcs_hooks::SvnLockToken::PastCap)) => {
        return hook_refused(&[(LOCK_UNWRITABLE, TOKEN_PAST_CAP_WORDS.to_owned())]);
      }
      (Some(Ok(())), Some(vcs_hooks::SvnLockToken::Made) | None) => {}
    }
    let judged = self
      .stores
      .lock_verb(self.repository, &self.principal, &path, |lent, draw| {
        let asked = LockHttp {
          path: &path,
          user: Some(&user),
          body: &body,
          depth: depth.as_deref(),
          timeout: headers.timeout.as_deref(),
          options: headers.options.as_deref(),
          version_name: headers.version_text.as_deref(),
        };
        let head = IndexHead(lent.index);
        let mut plan = match locking::lock_request(&asked, &head, lent.now, &bounds) {
          Ok(plan) => plan,
          Err(refused) => return (Vec::new(), refused.answer()),
        };
        // pre-lock's token, where it gave one, is the lock's, judged as a client's is (`hooks.c`; A-733).
        if let Some(token) = &token
          && let Some(target) = plan.request.targets.get_mut(&path)
        {
          target.token = Some(token.clone());
        }
        let decision = match lent
          .locks
          .lock(&plan.request, &head, lent.now, room, &mut || draw())
        {
          Ok(decision) => decision,
          Err(refused) => {
            return (
              Vec::new(),
              answer_or_unwritable(locking::lock_answer(
                &plan,
                Err(&refused),
                lent.now,
                &filesystem,
              )),
            );
          }
        };
        let decided = decision
          .answers
          .iter()
          .find(|(named, _)| *named == path)
          .map(|(_, answer)| answer.as_ref());
        match decided {
          Some(decided) => {
            let answer =
              answer_or_unwritable(locking::lock_answer(&plan, decided, lent.now, &filesystem));
            (
              if decided.is_ok() {
                decision.entries
              } else {
                Vec::new()
              },
              answer,
            )
          }
          None => (
            Vec::new(),
            commit::unserved("A LOCK the table did not answer"),
          ),
        }
      })
      .await;
    let answered = landed(judged);
    if answered.status < HTTP_REDIRECTION {
      // post-lock once the lock stands; its failure is logged, never told: the lock is made and its answer stands
      // (`lock.c` `append_locks`, SVN_ERR_REPOS_POST_LOCK_HOOK_FAILED).
      let ran = run_hook(
        HookSite::Http(gone),
        &self.hooked(),
        room,
        HookPoint::SvnPostLock,
        |env, repos| {
          vcs_hooks::svn_post_lock(CommittedView(0), env, repos, &user, &[path.as_str()])
        },
      )
      .await;
      if let Some(Err(_)) = ran.verdict {
        crate::fleet::count_refusal(POST_LOCK_FAILED);
      }
    }
    answered
  }

  /// An UNLOCK of the public path the request names, judged and landed as [`Self::lock`] is.
  ///
  /// Standalone `UNLOCK` and untouched commit-time lock releases both require `Submit`
  /// authorization (`deleting = false`), enforced at request entry (`live_path_write_allowed`),
  /// pre-commit (`admit_pending_changes` / `Drive::judge`), and under the landing turn
  /// (`authorize_record_in` / `authorize_commit_in`); `Delete`-only permits releasing a lock ONLY
  /// when the commit deletes or replaces that path (`A-947` Round 17 `R16-B1`, `R16-B2`).
  async fn unlock(&mut self, gone: ClientGone<'_>) -> HttpAnswer {
    let user = crate::lfs::owner_name(&self.principal);
    let path = public_path(&self.path);
    if let Err(refused) = self.live_path_write_allowed(&path) {
      return refused;
    }
    let headers = self.commit_headers.clone();
    let filesystem = self.name.clone();
    let room = to_usize(self.request_room);
    // pre-unlock, run where `svn_repos_fs_unlock` runs it: once the request reads as an unlock, before the table judges
    // it (A-733). Any initial refusal returns immediately without falling through to `lock_verb`, where
    // `locking::unlock_request` re-validates the request's `Lock-Token` against the live lock table and enforces
    // `MethodRefusal::TokenMismatch` (`400`) if the lock changed while `SvnPreUnlock` ran (`A-947` Round 21 `R20-W1`).
    let (authorized_token, break_lock) =
      match self.stores.lend(self.repository, &self.principal, |lent| {
        let asked = UnlockHttp {
          path: &path,
          user: Some(&user),
          lock_token: headers.lock_token.as_deref(),
          options: headers.options.as_deref(),
        };
        locking::unlock_request(&asked, lent.locks, lent.now)
          .map(|request| {
            let token = request.targets.get(&path).cloned().flatten();
            (token.unwrap_or_default(), request.break_lock)
          })
          .map_err(|refused| refused.answer())
      }) {
        Some(Ok(planned)) => planned,
        Some(Err(refused)) => return refused,
        None => return commit::unserved("Locks"),
      };
    let ran = run_hook(
      HookSite::Http(gone),
      &self.hooked(),
      room,
      HookPoint::SvnPreUnlock,
      |env, repos| {
        vcs_hooks::svn_pre_unlock(
          CommittedView(0),
          env,
          repos,
          &path,
          &user,
          &authorized_token,
          break_lock,
        )
      },
    )
    .await;
    match ran.verdict {
      Some(Err(chain)) => return hook_refused(&chain),
      None => return hook_refused(&[(UNSUPPORTED_FEATURE, CLIENT_LEFT_WORDS.to_owned())]),
      Some(Ok(())) => {}
    }
    let judged = self
      .stores
      .lock_verb(self.repository, &self.principal, &path, |lent, _| {
        let asked = UnlockHttp {
          path: &path,
          user: Some(&user),
          lock_token: headers.lock_token.as_deref(),
          options: headers.options.as_deref(),
        };
        let request = match locking::unlock_request(&asked, lent.locks, lent.now) {
          Ok(request) => request,
          Err(refused) => return (Vec::new(), refused.answer()),
        };
        match lent.locks.unlock(&request, lent.now) {
          Err(refused) => (
            Vec::new(),
            locking::unlock_answer(&request, Err(&refused), &filesystem),
          ),
          Ok(decision) => {
            let decided = decision
              .answers
              .iter()
              .find(|(named, _)| *named == path)
              .map(|(_, answer)| answer.as_ref().map(|_unit| ()));
            match decided {
              Some(decided) => {
                let answer = locking::unlock_answer(&request, decided, &filesystem);
                (
                  if decided.is_ok() {
                    decision.entries
                  } else {
                    Vec::new()
                  },
                  answer,
                )
              }
              None => (
                Vec::new(),
                commit::unserved("An UNLOCK the table did not answer"),
              ),
            }
          }
        }
      })
      .await;
    let answered = landed(judged);
    if answered.status < HTTP_REDIRECTION {
      // post-unlock once the lock is gone; its failure is logged, never told (`lock.c` `remove_lock`,
      // SVN_ERR_REPOS_POST_UNLOCK_HOOK_FAILED).
      let ran = run_hook(
        HookSite::Http(gone),
        &self.hooked(),
        room,
        HookPoint::SvnPostUnlock,
        |env, repos| {
          vcs_hooks::svn_post_unlock(CommittedView(0), env, repos, &user, &[path.as_str()])
        },
      )
      .await;
      if let Some(Err(_)) = ran.verdict {
        crate::fleet::count_refusal(POST_UNLOCK_FAILED);
      }
    }
    answered
  }
}

/// The revision a revision property change names (`deadprops.c` `save_value` on a revision resource: HTTPv2's
/// `!svn/rev/N`, DeltaV v1's baseline `!svn/bln/N`), for a PROPPATCH of one; none for any other request.
fn revision_resource(method: &str, segments: &[&str]) -> Option<String> {
  match (method, segments) {
    ("PROPPATCH", [first, "rev" | "bln", revision]) if *first == site::SPECIAL => {
      Some((*revision).to_owned())
    }
    _ => None,
  }
}

/// Refusal (`403 Forbidden` / `E165006`) when a repository has no live `pre-revprop-change` hook.
fn pre_revprop_disabled_answer() -> HttpAnswer {
  let chain = match vcs_hooks::svn_told_unconfigured(HookPoint::SvnPreRevpropChange) {
    Some(vcs_hooks::SvnTold::Failure(errors)) => errors
      .into_iter()
      .map(|error| (error.code, error.message))
      .collect::<Vec<_>>(),
    _ => vec![(
      SVN_ERR_REPOS_DISABLED_FEATURE,
      "Repository has not been enabled to accept revision propchanges; ask the administrator to create a pre-revprop-change hook".to_owned(),
    )],
  };
  hook_refused(&chain)
}

/// A revision-property validation or storage refusal on `PROPPATCH !svn/rev/<N>`: maps client
/// property-name rejection (`SVN_ERR_REPOS_BAD_ARGS`, `165002`) to HTTP `400 Bad Request` while
/// keeping actual hook-spawn `165002` failures in [`hook_refused`] at `500` (`A-947` Round 23
/// `R22-S4`); `SVN_ERR_BAD_PROPERTY_VALUE` (`125005`) already maps to `400` in `convert_status`.
fn revprop_refused(chain: &[(u32, String)]) -> HttpAnswer {
  let mut answer = hook_refused(chain);
  if chain
    .first()
    .is_some_and(|(code, _)| *code == SVN_ERR_REPOS_BAD_ARGS)
  {
    answer.status = Status::BAD_REQUEST.code;
  }
  answer
}

/// A lock verb refused by its pre-hook, `chain` its errors, outermost first: answered as `dav_svn__convert_err` answers
/// the hook's error, its status from the error, `500` where it names none ("Failed to create new lock.", A-733).
fn hook_refused(chain: &[(u32, String)]) -> HttpAnswer {
  // The chain's own code, worded by its best message: the first that says anything (`svn_err_best_message`), so a chain
  // whose head carries no words of its own still tells the client the hook's.
  let code = chain.first().map_or(UNSUPPORTED_FEATURE, |(code, _)| *code);
  let message = chain
    .iter()
    .map(|(_, message)| message)
    .find(|message| !message.is_empty())
    .cloned()
    .unwrap_or_default();
  let status = if code == SVN_ERR_REPOS_DISABLED_FEATURE {
    Status::FORBIDDEN.code
  } else {
    locking::convert_status(code, HTTP_INTERNAL_SERVER_ERROR)
  };
  locking::error_answer(status, true, code, &message)
}

/// A lock verb's answer once its entries landed: the step's refusal answered as a commit's is.
fn landed(judged: Option<Result<HttpAnswer, Uncommitted>>) -> HttpAnswer {
  match judged {
    Some(Ok(answer)) => answer,
    Some(Err(uncommitted)) => not_committed(&uncommitted),
    None => commit::unserved("Locks"),
  }
}

/// An answer the lock writers could write; one holding a value no header can carry is `500`, as httpd refuses it.
fn answer_or_unwritable(written: Result<HttpAnswer, slates_svn::dav::DavRefusal>) -> HttpAnswer {
  written
    .unwrap_or_else(|_| commit::refusal(LOCK_UNWRITABLE, "The lock's answer could not be written"))
}

/// Whether `tag` has valid RFC 4918 `Simple-ref` URI syntax for an HTTP/DAV repository resource
/// (`http://`/`https://` absolute URI or single-slash abs-path without raw query/fragment).
fn valid_if_tag_syntax(tag: &str) -> bool {
  if tag.contains(['?', '#']) {
    return false;
  }
  match tag.split_once("://") {
    Some((scheme, _)) => {
      scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }
    None => tag.starts_with('/') && !tag.starts_with("//"),
  }
}

/// A public URL's repository path, canonical: `/` for the root, no slash at the end.
fn public_path(path: &str) -> String {
  let names: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
  format!("/{}", names.join("/"))
}

/// The head as the lock guard reads it: the index's youngest revision and its nodes (as `slates_svn::serve`'s lock
/// verbs read it).
struct IndexHead<'i>(&'i Index);

impl HeadView for IndexHead<'_> {
  fn youngest(&self) -> u64 {
    self.0.youngest()
  }

  fn node(&self, path: &str) -> Option<(NodeKind, u64)> {
    let node = self.0.node(path, self.0.youngest()).ok()??;
    Some((node.kind(), node.created_revision()))
  }
}

/// Counter: DeltaV v1 activities made (MKACTIVITY, A-766): the by-use test's proof that a stock client committed over
/// v1, not HTTPv2.
pub(crate) const V1_ACTIVITIES: &str = "vcs_http.svn_v1_activities";

/// The name prefix of a test repository whose OPTIONS withholds HTTPv2's headers, so a stock 1.7+ client speaks DeltaV
/// v1 to it (ra_serf takes HTTPv2 only where `SVN-Me-Resource` is sent, `options.c`): the by-use test of A-766 part 4.
/// Compiled into tests alone, so no daemon has a mode to switch.
#[cfg(test)]
pub(crate) const V1_ONLY_PREFIX: &str = "v1-only-";

/// `headers` as OPTIONS answers them for repository `name`: unchanged, but in a test for a repository named with
/// [`V1_ONLY_PREFIX`], whose HTTPv2 headers are withheld.
#[cfg(test)]
fn v1_only_headers(
  name: &str,
  method: &str,
  headers: Vec<(&'static str, String)>,
) -> Vec<(&'static str, String)> {
  if method != "OPTIONS" || !name.starts_with(V1_ONLY_PREFIX) {
    return headers;
  }
  headers
    .into_iter()
    // What `version.c` `get_option` sends only `if (resource->info->repos->v2_protocol)`.
    .filter(|(field, _)| {
      !matches!(
        *field,
        "SVN-Repository-Root"
          | "SVN-Me-Resource"
          | "SVN-Allow-Bulk-Updates"
          | "SVN-Supported-Posts"
      ) && !field.ends_with("-Stub")
    })
    .collect()
}

/// `headers` as OPTIONS answers them: unchanged outside the tests.
#[cfg(not(test))]
fn v1_only_headers(
  _name: &str,
  _method: &str,
  headers: Vec<(&'static str, String)>,
) -> Vec<(&'static str, String)> {
  headers
}

/// An answer of `status` alone, with no body.
fn bare_status(status: u16) -> HttpAnswer {
  HttpAnswer {
    status,
    headers: Vec::new(),
    body: Vec::new(),
  }
}

/// What a DeltaV v1 CHECKOUT names (A-766 part 2): a baseline (the VCC's checked-in one, `None`, or `!svn/bln/REV`), or
/// a version resource's revision and path.
enum CheckoutTarget {
  /// A baseline: of the revision named, or the youngest's.
  Baseline(Option<u64>),
  /// A version resource: its revision and repository path.
  Version(u64, String),
}

/// What a CHECKOUT of `segments` (the request's path below the repository root) checks out; none for a resource no
/// CHECKOUT takes (`version.c`: "CHECKOUT can only be performed on a version resource").
fn checkout_target(segments: &[&str], apply_to_version: bool) -> Option<CheckoutTarget> {
  let (first, rest) = segments.split_first()?;
  if *first != site::SPECIAL {
    return None;
  }
  match rest {
    ["vcc", "default"] if apply_to_version => Some(CheckoutTarget::Baseline(None)),
    ["bln", revision] => Some(CheckoutTarget::Baseline(Some(revision.parse().ok()?))),
    ["ver", revision, path @ ..] => Some(CheckoutTarget::Version(
      revision.parse().ok()?,
      format!("/{}", path.join("/")),
    )),
    _ => None,
  }
}

/// `409` with Subversion's error `code` and `message`, as `mod_dav_svn` refuses a DeltaV v1 CHECKOUT
/// (`dav_svn__new_error_svn(..., HTTP_CONFLICT, ...)`).
fn v1_conflict(code: u32, message: &str) -> HttpAnswer {
  slates_svn::dav::locking::error_answer(HTTP_CONFLICT, true, code, message)
}

/// One request on a transaction's root (a MKCOL, DELETE or PROPPATCH at `path`; a PUT is streamed), its headers' tokens
/// presented.
fn transaction_root_step(
  commit: &mut DavCommit,
  (world, hooks): (&CommitWorld<'_, SvnView<'_>>, Hooks<'_>),
  (method, path): (&str, &str),
  (version_name, body, bounds): (Option<u64>, &[u8], &XmlBounds),
) -> HttpAnswer {
  // A DeltaV v1 working resource's base is the revision it was checked out in (A-766 part 2).
  let version = version_name.or_else(|| commit.checked_out(path));
  match method {
    "MKCOL" => commit.mkcol(world, hooks, path),
    "DELETE" => commit.delete(world, hooks, path, version),
    "PROPPATCH" => commit.proppatch(world, hooks, (path, version), (body, bounds)),
    _ => commit::unserved("This method on a transaction"),
  }
}

/// The path of `location`, a URL or a path, below the repository root `root`, decoded; none outside
/// it or containing raw `?`/`#` query/fragment suffixes (`A-947` Round 19 `R18-S4`), rejected
/// `%2F`/`%00` escapes, or `.`/`..` dot segments (`A-947` Round 15 `R14-S2`, matching `route()`).
fn below_root(location: &str, root: &str) -> Option<String> {
  if location.contains(['?', '#']) {
    return None;
  }
  let path = match location.split_once("://") {
    Some((_, rest)) => rest.find('/').and_then(|at| rest.get(at..)).unwrap_or("/"),
    None => location,
  };
  if percent::names_any(path.as_bytes(), PATH_REFUSED) {
    return None;
  }
  let mut decoded = Vec::with_capacity(path.len());
  percent::decode_into(path.as_bytes(), Plus::Plus, &mut decoded).ok()?;
  let decoded = String::from_utf8(decoded).ok()?;
  if has_dot_segment(&decoded) {
    return None;
  }
  let rest = decoded.strip_prefix(root)?;
  (rest.is_empty() || rest.starts_with('/')).then(|| rest.to_owned())
}

/// The MERGE's answer for `committed` (`dav_svn__merge_response`), `200` with the new baseline's facts.
fn merged_answer(
  root: &str,
  committed: &Committed,
  room: usize,
  post_commit_error: Option<String>,
) -> HttpAnswer {
  let response = MergeResponse {
    vcc: format!("{root}/{}/vcc/default", site::SPECIAL),
    revision: committed.revision,
    date: committed.date.clone(),
    author: committed.author.clone(),
    post_commit_error,
  };
  match slates_svn::dav::response::merge(&response, room) {
    Ok(body) => HttpAnswer {
      status: Status::OK.code,
      headers: vec![("Content-Type", String::from("text/xml; charset=\"utf-8\""))],
      body,
    },
    Err(_) => commit::unserved("A MERGE answer past the room"),
  }
}

/// The MERGE's answer where the owner's step did not commit the work: its Subversion error, `409` for one out of
/// date, else as `dav_svn__convert_err` answers it.
fn not_committed(uncommitted: &Uncommitted) -> HttpAnswer {
  let (code, message) = match uncommitted.answered() {
    slates_svn::serve::Uncommitted::Step(refusal) => (refusal.subversion_code(), refusal.message()),
    slates_svn::serve::Uncommitted::NotServed => (
      UNSUPPORTED_FEATURE,
      String::from("This server does not make commits yet"),
    ),
    slates_svn::serve::Uncommitted::Refused { code, message } => (code, message),
  };
  commit::refusal(code, &message)
}

/// Logs a request the site refused with a server error (`5xx`): the method, the path and the cause its body names
/// (`site::refused_body`), so the daemon's log says why (main's ruling of 2026-11-24: a bare `500` over git-2000's
/// `trunk/t` named nothing). Counted [`SERVER_REFUSALS`]; one line a refused request, which a client's request bounds.
fn server_refusal_logged(method: &str, path: &str, answer: &HttpAnswer) {
  let cause = String::from_utf8_lossy(&answer.body);
  slates_machine::log_line!(
    "slates-server: svn over HTTP answered {} to {method} {path}: {}",
    answer.status,
    cause.trim()
  );
  let _ = crate::state::with_state(|state| state.count(SERVER_REFUSALS, 1));
}

/// Counter: a request over HTTP the Subversion site refused with a server error (`5xx`), logged with its cause.
/// Format: a counter name in the status report.
pub(crate) const SERVER_REFUSALS: &str = "vcs.svn.http_server_refusals";

/// The status a site's answer names, by its code (RFC 9110 §15, RFC 4918 §11.1); a code this site never answers is
/// `500`.
fn status_of(code: u16) -> Status {
  [
    Status::OK,
    Status::CREATED,
    Status::NO_CONTENT,
    Status::MULTI_STATUS,
    Status::BAD_REQUEST,
    Status::FORBIDDEN,
    Status::NOT_FOUND,
    Status::METHOD_NOT_ALLOWED,
    Status::CONFLICT,
    Status::PRECONDITION_FAILED,
    Status::LOCKED,
    Status::CONTENT_TOO_LARGE,
    Status::NOT_IMPLEMENTED,
    Status::SERVICE_UNAVAILABLE,
  ]
  .into_iter()
  .find(|status| status.code == code)
  .unwrap_or(Status::INTERNAL_SERVER_ERROR)
}

impl<S: SvnStores> Exchange for SvnExchange<S> {
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    if self.streamed.is_some() {
      self.stream(run).await;
      return Ok(());
    }
    self
      .room
      .charge(to_u64(run.len()))
      .map_err(|_| Failed(Status::CONTENT_TOO_LARGE))?;
    self.body.extend_from_slice(run);
    Ok(())
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    if let Some(answer) = self.commit_side(gone).await {
      self.answered = Some(Answered::Whole {
        status: status_of(answer.status),
        headers: answer.headers,
        body: answer.body,
      });
      return Ok(());
    }
    let request = Request {
      method: &self.method,
      path: &self.path,
      depth: self.depth.as_deref(),
      label: self.label.as_deref(),
      body: &self.body,
    };
    let bounds = xml_bounds(self.request_room);
    let room = to_usize(self.request_room);
    let root = self.root.as_str();
    let answer = self
      .stores
      .lend(self.repository, &self.principal, |lent| {
        site::answer(&served_of(lent, root), &request, &bounds, room)
      })
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    let answered = match answer {
      SiteAnswer::Whole(whole) => {
        if whole.status >= HTTP_INTERNAL_SERVER_ERROR {
          server_refusal_logged(&self.method, &self.path, &whole);
        }
        Answered::Whole {
          status: status_of(whole.status),
          headers: v1_only_headers(&self.name, &self.method, whole.headers),
          body: whole.body,
        }
      }
      SiteAnswer::Text { headers, text } => Answered::Text {
        headers,
        text,
        offset: 0,
      },
      SiteAnswer::Report(report) => {
        let hold = self
          .stores
          .hold(self.repository)
          .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
        let held = self.generation.insert(hold);
        first_slices(
          &mut self.stores,
          (held, &self.principal, root, self.repository),
          report,
          (room, &mut self.fetched),
        )
        .await?
      }
    };
    self.answered = Some(answered);
    Ok(())
  }

  fn reply_status(&self) -> Status {
    match &self.answered {
      Some(Answered::Whole { status, .. }) => *status,
      Some(Answered::Text { .. }) => Status::OK,
      // A REPORT's `200`, a PROPFIND's multistatus `207`.
      Some(Answered::Report { report, .. }) => status_of(report.status()),
      None => Status::INTERNAL_SERVER_ERROR,
    }
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    let headers = match &self.answered {
      Some(
        Answered::Whole { headers, .. }
        | Answered::Text { headers, .. }
        | Answered::Report { headers, .. },
      ) => headers,
      None => return Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    };
    Ok(
      headers
        .iter()
        .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect(),
    )
  }

  async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    let result = self.reply_step(out).await;
    if !matches!(result, Ok(true)) {
      self.reclaim_fetched();
    }
    result
  }
}

impl<S: SvnStores> SvnExchange<S> {
  /// One streaming reply slice for [`Exchange::reply`]; caller reclaims idle base-text cache on
  /// every terminal `Ok(false)` or `Err(_)` outcome.
  async fn reply_step(&mut self, out: &mut Vec<u8>) -> Result<bool, Failed> {
    match &mut self.answered {
      Some(Answered::Whole { body, .. }) => {
        out.append(body);
        Ok(false)
      }
      Some(Answered::Text { text, offset, .. }) => {
        let Some(text) = *text else {
          return Ok(false);
        };
        let at = *offset;
        let read = self
          .stores
          .lend(self.repository, &self.principal, |lent| {
            match lent.repository.text(&text.identity, at) {
              Some(piece) => {
                out.extend_from_slice(&piece);
                TextRead::Written(piece.len())
              }
              None if lent.repository.fetchable(&text.identity, at) => TextRead::Waiting,
              None => TextRead::Missing,
            }
          })
          .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
        // The piece the last wait fetched was read whole by this call (C2 stage B part 2).
        self.fetched = None;
        let written = match read {
          TextRead::Written(written) => written,
          TextRead::Waiting => {
            let wanted = slates_svn::reads::Wanted {
              text: text.identity,
              offset: at,
            };
            // A piece the node's store cannot give ends the answer: the read would wait for it again.
            let Some(piece) = self.stores.fetch(self.repository, wanted).await else {
              return Err(Failed(Status::INTERNAL_SERVER_ERROR));
            };
            self.fetched = Some(piece);
            return Ok(true);
          }
          TextRead::Missing => return Err(Failed(Status::SERVICE_UNAVAILABLE)),
        };
        *offset = at.saturating_add(to_u64(written));
        Ok(written > 0 && *offset < text.size)
      }
      Some(Answered::Report {
        report,
        pending,
        done,
        ..
      }) => {
        if !pending.is_empty() || *done {
          out.append(pending);
          return Ok(!*done);
        }
        let root = self.root.as_str();
        let budget = slice_budget(to_usize(self.request_room), self.stores.fetch_quantum());
        let hold = self
          .generation
          .as_ref()
          .ok_or(Failed(Status::INTERNAL_SERVER_ERROR))?;
        let progress = self
          .stores
          .lend_held(hold, &self.principal, |lent| {
            report.resume(&served_of(lent, root), out, budget)
          })
          .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
        // The piece the last wait fetched stays held while the walk reads on in it, since a slice reads only a quantum
        // of the walk's steps (goal 93), and goes when the walk waits for another or is done.
        match progress {
          ReportProgress::More => Ok(true),
          ReportProgress::Waiting(wanted) => {
            self.fetched = None;
            // A piece the node's store cannot give ends the answer: the walk would wait for it again.
            let Some(piece) = self.stores.fetch(self.repository, wanted).await else {
              return Err(Failed(Status::INTERNAL_SERVER_ERROR));
            };
            self.fetched = Some(piece);
            Ok(true)
          }
          ReportProgress::Done => {
            self.fetched = None;
            *done = true;
            Ok(false)
          }
          // Its first slices wrote its header, so a refusal now can only end the connection.
          ReportProgress::Refused(_) | ReportProgress::Broken => {
            Err(Failed(Status::INTERNAL_SERVER_ERROR))
          }
        }
      }
      None => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    }
  }
}

/// What a GET's read of its text's next piece came to.
enum TextRead {
  /// The piece was appended directly into the reply buffer, with its byte length.
  Written(usize),
  /// The piece is the node's store's to read (C2 stage B part 2): fetch it, then read again.
  Waiting,
  /// Nothing holds the text.
  Missing,
}

#[cfg(test)]
#[path = "tests/svn.rs"]
mod tests;

#[cfg(test)]
mod reclaim_tests {
  use std::time::Duration;

  use slates_db::HostId;
  use slates_db::catalog::Principal;
  use slates_http::head::{Head, HeadReader, Progress};
  use slates_http_edge::credential::Credential;

  use super::super::git::{Authenticator, Proven, Unproven};
  use super::super::{Answer, ClientGone, Exchange};
  use super::{SvnExchange, SvnSite};
  use crate::vcs_store::svn_view::ServedRecords;

  /// Shape: room enough for the DAV reclaim test requests.
  const TEST_ROOM: u64 = 1 << 20;
  /// Shape: synthetic owner uid for the DAV reclaim test repository.
  const OWNER_UID: u32 = 1;
  /// Shape: synthetic Basic token for the DAV reclaim test (not a real credential).
  const TEST_TOKEN: &str = "test-token-not-real";
  /// Shape: generous hang-guard timeout for shard task completion in debug builds.
  const TEST_WAIT: Duration = Duration::from_secs(60);
  /// Format: SVN 1.8 replay-report body (`crates/svn/src/dav/fixtures/replay-report.xml`).
  const REPLAY_BODY: &[u8] = b"<S:replay-report xmlns:S=\"svn:\"><S:include-path></S:include-path>\
<S:low-water-mark>0</S:low-water-mark><S:send-deltas>1</S:send-deltas></S:replay-report>";

  fn owner() -> Principal {
    Principal::Uid {
      host: HostId(0),
      uid: OWNER_UID,
    }
  }

  struct TestAuth;

  impl Authenticator for TestAuth {
    async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
      let secret = match credential {
        Credential::Basic { password, .. } => password.as_slice(),
        Credential::Bearer(token) => token.as_slice(),
      };
      if secret == TEST_TOKEN.as_bytes() {
        Ok(Proven {
          principal: owner(),
          bearer_expires_ns: None,
        })
      } else {
        Err(Unproven::Unknown)
      }
    }
  }

  fn request_bytes(method: &str, target: &str) -> Vec<u8> {
    format!(
      "{method} {target} HTTP/1.1\r\nHost: local\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\r\n"
    )
    .into_bytes()
  }

  fn parse_head(bytes: &[u8]) -> Head<'_> {
    match HeadReader::new().read(bytes, &mut slates_http::Admission::new(TEST_ROOM)) {
      Ok(Progress::Complete { value, .. }) => value,
      other => panic!("unexpected head parse: {other:?}"),
    }
  }

  fn dav_site() -> SvnSite<TestAuth, super::super::daemon_edge::ShardRepositories, ServedRecords> {
    SvnSite::new(
      "slates".to_owned(),
      TEST_ROOM,
      TestAuth,
      super::super::daemon_edge::ShardRepositories,
      ServedRecords,
    )
  }

  async fn open_exchange(
    site: &mut SvnSite<TestAuth, super::super::daemon_edge::ShardRepositories, ServedRecords>,
    method: &str,
    target: &str,
    body: Option<&[u8]>,
  ) -> SvnExchange<ServedRecords> {
    let asked = request_bytes(method, target);
    let Answer::Serve { mut exchange, .. } = site.answer(&parse_head(&asked)).await.answer else {
      panic!("expected Answer::Serve for {method} {target}");
    };
    if let Some(payload) = body {
      exchange.body(payload).await.unwrap();
    }
    exchange.body_end(ClientGone::never()).await.unwrap();
    exchange
  }

  fn shard_retention() -> (usize, u64) {
    crate::state::with_state(|state| {
      (
        state.vcs_stores.svn_pieces_held(),
        state.store.budget.retained(),
      )
    })
    .expect("on shard")
  }

  /// A-955 R3 follow-up #1 (DAV `reclaim_if_idle` parity): Do run (1) a completed DAV `GET`,
  /// (2) a completed DAV `REPORT` (`replay-report`), (3) a DAV `GET` dropped mid-transfer after
  /// demoting piece 1 into `Pieces::cached`, and (4) a DAV `GET` dropped while holding an active
  /// pinned `FetchedPiece` over a 200 KiB stored text held only on disk. Expect: non-vacuous
  /// mid-request cache retention and pinning, followed by exact return to `(0 pinned, baseline
  /// retained)` on completion (even before `SvnExchange` drops) and on every mid-request drop.
  #[test]
  fn t_a955_dav_reclaims_cached_base_text_retention_on_complete_and_drop() {
    let bytes = crate::test_store::noise(200 << 10);
    let (_store, daemon, _) =
      crate::test_store::a_text_only_the_store_holds(&owner(), "stored", &bytes);
    let (
      before_retained,
      after_get_pre_drop,
      after_report_pre_drop,
      mid_demoted,
      after_demoted_drop,
      mid_pinned,
      after_pinned_drop,
      fetched,
    ) = crate::test_store::run_on_first(
      &daemon,
      || async {
        let before = shard_retention().1;
        let mut site = dav_site();

        // 1. Completed GET reclaims before exchange drop.
        let mut get_ex = open_exchange(&mut site, "GET", "/stored/trunk/a.bin", None).await;
        let mut out = Vec::new();
        while get_ex.reply(&mut out, ClientGone::never()).await.unwrap() {}
        let get_pre_drop = shard_retention();
        drop(get_ex);

        // 2. Completed REPORT reclaims before exchange drop.
        let mut rep_ex =
          open_exchange(&mut site, "REPORT", "/stored/!svn/rev/1", Some(REPLAY_BODY)).await;
        out.clear();
        while rep_ex.reply(&mut out, ClientGone::never()).await.unwrap() {}
        let rep_pre_drop = shard_retention();
        drop(rep_ex);

        // 3. Mid-GET drop after piece 1 was fetched, read, and demoted into Pieces::cached.
        let mut drop_cached = open_exchange(&mut site, "GET", "/stored/trunk/a.bin", None).await;
        out.clear();
        // First reply waits & fetches piece 1; second reply reads piece 1 and demotes it.
        assert!(
          drop_cached
            .reply(&mut out, ClientGone::never())
            .await
            .unwrap()
        );
        assert!(
          drop_cached
            .reply(&mut out, ClientGone::never())
            .await
            .unwrap()
        );
        let mid_demoted = shard_retention();
        drop(drop_cached);
        let after_demoted = shard_retention();

        // 4. Mid-GET drop while piece 1 is actively pinned.
        let mut drop_pinned = open_exchange(&mut site, "GET", "/stored/trunk/a.bin", None).await;
        out.clear();
        assert!(
          drop_pinned
            .reply(&mut out, ClientGone::never())
            .await
            .unwrap()
        );
        let mid_pinned = shard_retention();
        drop(drop_pinned);
        let after_pinned = shard_retention();

        let fetched = crate::state::with_state(|state| {
          state
            .refusals
            .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        (
          before,
          get_pre_drop,
          rep_pre_drop,
          mid_demoted,
          after_demoted,
          mid_pinned,
          after_pinned,
          fetched,
        )
      },
      TEST_WAIT,
    );
    daemon.stop();
    assert!(fetched >= 1, "expected at least one stored piece fetch");
    assert_eq!(
      after_get_pre_drop,
      (0, before_retained),
      "completed DAV GET must reclaim idle cache before drop"
    );
    assert_eq!(
      after_report_pre_drop,
      (0, before_retained),
      "completed DAV REPORT must reclaim idle cache before drop"
    );
    assert!(
      mid_demoted.1 > before_retained,
      "non-vacuity: mid-GET demoted piece must charge retention ({} <= {before_retained})",
      mid_demoted.1
    );
    assert_eq!(
      after_demoted_drop,
      (0, before_retained),
      "mid-GET drop after demotion must reclaim idle cache"
    );
    assert_eq!(
      mid_pinned.0, 1,
      "non-vacuity: mid-GET fetch must pin 1 piece"
    );
    assert_eq!(
      after_pinned_drop,
      (0, before_retained),
      "mid-GET drop while pinned must unpin and reclaim idle cache"
    );
  }
}
