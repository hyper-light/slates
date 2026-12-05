use std::collections::BTreeMap;
use std::future::Future;
use std::process::Command;
use std::task::{Context, Poll, Waker};

use aws_lc_rs::digest::{MD5_FOR_LEGACY_USE_ONLY, SHA1_FOR_LEGACY_USE_ONLY, SHA256, digest};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use slates_db::HostId;
use slates_db::catalog::{
  ObjectFormat, Principal, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
};
use slates_http::Admission;
use slates_http::head::{Head, HeadReader, Progress};
use slates_http::reply::Status;
use slates_http_edge::credential::Credential;
use slates_http_edge::tls::ServingIdentity;
use slates_rt::control::Control;
use slates_rt::runtime::{LocalRuntime, RuntimeConfig};
use slates_rt::tcp::{Ipv4Addr, SocketAddrV4, TcpListener};
use slates_svn::authz::{self, Authz, PrincipalRules};
use slates_svn::index::{
  Action, ChangedPath, ContentIdentity, Index, NodeKind, PropertyList, Revision, RevisionRecord,
  Text,
};
use slates_svn::lock::{AprTime, LockTable};
use slates_svn::mergeinfo::Contents;
use slates_svn::reads::Repository;

use super::super::git::{
  Authenticator, GitServices, GitSite, LfsService, Located, Proven, Repositories, ServiceRefused,
  Start as GitStart, Unproven,
};
use slates_svn::dav::site::{self, Answer as SiteAnswer, ReportProgress};

use super::{Lent, SvnExchange, SvnSite, SvnStores, served_of, xml_bounds};
use crate::vcs_http::{
  Answer, Bounds, ClientGone, Decided, EdgeState, Exchange, Fields, Site, ToolExchange, ToolSites,
  serve,
};
use crate::vcs_store::svn_view::ServedRecords;

/// Shape: room enough for every request these tests send.
const ROOM: u64 = 1 << 20;
/// Shape: the realm the tests' site names.
const REALM: &str = "slates";
/// Shape: the uid of the tests' repositories' owner, Subversion's `alice`.
const OWNER: u32 = 1;
/// Shape: the uid of a principal the repository's policy gives nothing, Subversion's `bob`.
const STRANGER: u32 = 2;
/// Shape: the token that proves the owner, a Basic credential's password.
const OWNER_TOKEN: &str = "alice-token";
/// Shape: the token that proves the stranger.
const STRANGER_TOKEN: &str = "bob-token";
/// Shape: the id of the Subversion repository `repo`, whose store the tests' shard holds.
const REPO: RepositoryId = RepositoryId { bytes: [1; 16] };
/// Shape: the id of the Subversion repository `bare`, whose store it does not.
const BARE: RepositoryId = RepositoryId { bytes: [2; 16] };
/// Shape: the id of the git repository `r.git`.
const GIT: RepositoryId = RepositoryId { bytes: [3; 16] };
/// Shape: the id of the Mercurial repository `hg`.
const HG: RepositoryId = RepositoryId { bytes: [4; 16] };
/// Shape: a repository another runtime shard holds, and that shard.
const AWAY: (&str, u16) = ("away", 3);
/// Shape: the repository's UUID.
const UUID: &str = "6b4a5e2c-1d3f-4a7b-9c8e-0f1a2b3c4d5e";
/// Shape: the repository's authorization file: alice and bob read everything but `/trunk/secret`, hidden from alice.
const AUTHZ: &[u8] = b"[/]\nalice = r\nbob = r\n[/trunk/secret]\nalice =\n";
/// Shape: the text of `/trunk/a.txt`.
const A_TEXT: &[u8] = b"hello, slates\n";
/// Shape: the bytes the tests' green hands over at once: fewer than a text, so a GET's reply takes several runs.
const PIECE: usize = 4;
/// Shape: revision 1's date, as stored.
const DATE: &str = "2026-11-19T00:00:01.000000Z";
/// Shape: the instant locks are judged at.
const NOW: AprTime = AprTime(1_800_000_000_000_000);
/// Shape: the PROPFIND `svn ls` sends at depth 1 where no `list` capability is listed (A-609's fixture).
const PROPFIND_KIND: &[u8] =
  b"<?xml version=\"1.0\" encoding=\"utf-8\"?><propfind xmlns=\"DAV:\"><prop>\
<resourcetype xmlns=\"DAV:\"/></prop></propfind>";

/// The principal with uid `uid` on host 0.
fn principal(uid: u32) -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid,
  }
}

/// Proves [`OWNER_TOKEN`] the owner and [`STRANGER_TOKEN`] the stranger, as a Basic password or a bearer token.
struct Tokens;

impl Authenticator for Tokens {
  async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
    let secret = match credential {
      Credential::Basic { password, .. } => password.as_slice(),
      Credential::Bearer(token) => token.as_slice(),
    };
    [(OWNER_TOKEN, OWNER), (STRANGER_TOKEN, STRANGER)]
      .into_iter()
      .find(|(token, _)| token.as_bytes() == secret)
      .map(|(_, uid)| Proven {
        principal: principal(uid),
        bearer_expires_ns: None,
      })
      .ok_or(Unproven::Unknown)
  }
}

/// Holds the Subversion repositories `repo` and `bare` (no store here) and the git repository `r.git`, each the owner's
/// with no rule; [`AWAY`] lives on another runtime shard.
struct Held;

impl Repositories for Held {
  fn locate(&self, name: &str) -> Located {
    if name == AWAY.0 {
      Located::Elsewhere(AWAY.1)
    } else {
      Located::Here
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    let (id, tool, format) = match name {
      "repo" => (REPO, VcsTool::Subversion, ObjectFormat::Revisions),
      "bare" => (BARE, VcsTool::Subversion, ObjectFormat::Revisions),
      "r.git" => (GIT, VcsTool::Git, ObjectFormat::Sha1),
      "hg" => (HG, VcsTool::Mercurial, ObjectFormat::Sha1),
      _ => return None,
    };
    Some(RepositoryRecord {
      index_bits: 0,
      id,
      name: name.to_owned(),
      tool,
      format,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules: Vec::new(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }
}

/// A digest of `bytes` as a fixed array.
fn digest_of<const N: usize>(
  algorithm: &'static aws_lc_rs::digest::Algorithm,
  bytes: &[u8],
) -> [u8; N] {
  digest(algorithm, bytes).as_ref().try_into().unwrap()
}

/// The text `bytes` as the index names it.
fn text_of(bytes: &[u8]) -> Text {
  Text {
    identity: digest_of(&SHA256, bytes),
    md5: digest_of(&MD5_FOR_LEGACY_USE_ONLY, bytes),
    sha1: digest_of(&SHA1_FOR_LEGACY_USE_ONLY, bytes),
    size: u64::try_from(bytes.len()).unwrap(),
  }
}

/// An addition's changed-path row.
fn added(
  path: &str,
  kind: NodeKind,
  text: Option<Text>,
  properties: Option<ContentIdentity>,
) -> ChangedPath {
  ChangedPath {
    path: path.to_owned(),
    action: Action::Add,
    kind,
    copy_from: None,
    text,
    properties: properties.map(|identity| PropertyList::Held {
      identity,
      has_mergeinfo: false,
    }),
    mergeinfo_modified: false,
  }
}

/// A property list: each property's name and value.
type Properties = Vec<(Vec<u8>, Vec<u8>)>;

/// The tests' repository: revision 1 by alice adds `/trunk/a.txt` (with `svn:eol-style`) and `/trunk/secret/s.txt`.
struct Repo {
  /// The index.
  index: Index,
  /// Each revision's tree: each path and whether it is a directory.
  trees: Vec<BTreeMap<String, bool>>,
  /// The property lists, by identity.
  lists: BTreeMap<ContentIdentity, Properties>,
  /// The texts, by identity.
  texts: BTreeMap<ContentIdentity, Vec<u8>>,
  /// Each revision's properties.
  revisions: Vec<Vec<(Vec<u8>, Vec<u8>)>>,
  /// The locks: none.
  locks: LockTable,
  /// The authorization file.
  authz: Authz,
}

impl Repo {
  /// The repository, built.
  fn build() -> Self {
    let secret: &[u8] = b"hidden\n";
    let list = vec![(b"svn:eol-style".to_vec(), b"native".to_vec())];
    let list_identity: ContentIdentity = digest_of(&SHA256, b"the list of /trunk/a.txt");
    let mut index = Index::new();
    let record = RevisionRecord {
      transaction: "0-1".to_owned(),
      changes: vec![
        added("/trunk", NodeKind::Directory, None, None),
        added(
          "/trunk/a.txt",
          NodeKind::File,
          Some(text_of(A_TEXT)),
          Some(list_identity),
        ),
        added("/trunk/secret", NodeKind::Directory, None, None),
        added(
          "/trunk/secret/s.txt",
          NodeKind::File,
          Some(text_of(secret)),
          None,
        ),
      ],
    };
    index
      .append(record, usize::try_from(ROOM).unwrap())
      .unwrap();
    let tree = |paths: &[(&str, bool)]| {
      paths
        .iter()
        .map(|(path, directory)| ((*path).to_owned(), *directory))
        .collect::<BTreeMap<_, _>>()
    };
    let date = |value: &str| (b"svn:date".to_vec(), value.as_bytes().to_vec());
    Self {
      index,
      trees: vec![
        tree(&[("/", true)]),
        tree(&[
          ("/", true),
          ("/trunk", true),
          ("/trunk/a.txt", false),
          ("/trunk/secret", true),
          ("/trunk/secret/s.txt", false),
        ]),
      ],
      lists: BTreeMap::from([(list_identity, list)]),
      texts: BTreeMap::from([
        (text_of(A_TEXT).identity, A_TEXT.to_vec()),
        (text_of(secret).identity, secret.to_vec()),
      ]),
      revisions: vec![
        vec![date("2026-11-18T00:00:00.000000Z")],
        vec![
          (b"svn:author".to_vec(), b"alice".to_vec()),
          date(DATE),
          (b"svn:log".to_vec(), b"the first".to_vec()),
        ],
      ],
      locks: LockTable::new(),
      authz: Authz::parse(AUTHZ, None, authz::Bounds::of(AUTHZ, None)).unwrap(),
    }
  }
}

impl Contents for Repo {
  fn entries(&self, directory: &str, revision: Revision) -> Option<Vec<String>> {
    let tree = self.trees.get(usize::try_from(revision).ok()?)?;
    if !*tree.get(directory)? {
      return None;
    }
    let prefix = if directory == "/" {
      String::from("/")
    } else {
      format!("{directory}/")
    };
    Some(
      tree
        .keys()
        .filter_map(|path| path.strip_prefix(&prefix))
        .filter(|rest| !rest.is_empty() && !rest.contains('/'))
        .map(str::to_owned)
        .collect(),
    )
  }

  fn mergeinfo_value(&self, _properties: &ContentIdentity) -> Option<&[u8]> {
    None
  }
}

impl Repository for Repo {
  fn revision_properties(&self, revision: Revision) -> Option<Vec<(&[u8], &[u8])>> {
    let properties = self.revisions.get(usize::try_from(revision).ok()?)?;
    Some(
      properties
        .iter()
        .map(|(name, value)| (name.as_slice(), value.as_slice()))
        .collect(),
    )
  }

  fn properties(&self, identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    let list = self.lists.get(identity)?;
    Some(
      list
        .iter()
        .map(|(name, value)| (name.as_slice(), value.as_slice()))
        .collect(),
    )
  }

  fn text(&self, identity: &ContentIdentity, offset: u64) -> Option<std::borrow::Cow<'_, [u8]>> {
    let text = self.texts.get(identity)?;
    let start = usize::try_from(offset).ok()?;
    text
      .get(start..start.saturating_add(PIECE).min(text.len()))
      .map(std::borrow::Cow::Borrowed)
  }
}

/// The Subversion user each principal is in the authorization file: the owner alice, the stranger bob.
fn user_of(principal: &Principal) -> Option<&'static [u8]> {
  match principal {
    Principal::Uid { uid: OWNER, .. } => Some(b"alice"),
    Principal::Uid { uid: STRANGER, .. } => Some(b"bob"),
    _ => None,
  }
}

/// Lends `repo`'s store, a principal's rules compiled from its authorization file.
#[derive(Clone, Copy)]
struct Stores {
  /// The repository, kept for the test's life.
  repo: &'static Repo,
}

impl SvnStores for Stores {
  type Repository<'a> = Repo;
  type Hold = RepositoryId;

  fn hold(&mut self, id: RepositoryId) -> Option<RepositoryId> {
    self.holds(id).then_some(id)
  }

  fn lend_held<T>(
    &mut self,
    hold: &RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Repo>) -> T,
  ) -> Option<T> {
    self.lend(*hold, principal, step)
  }

  fn holds(&self, id: RepositoryId) -> bool {
    id == REPO
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Repo>) -> T,
  ) -> Option<T> {
    if id != REPO {
      return None;
    }
    let rules: PrincipalRules = self
      .repo
      .authz
      .rules(b"repo", authz::Principal::named(user_of(principal)));
    Some(step(&Lent {
      index: &self.repo.index,
      repository: self.repo,
      uuid: UUID,
      locks: &self.repo.locks,
      rules: Some(&rules),
      now: NOW,
    }))
  }
}

/// The tests' site, its repository built and kept for the test's life.
fn site() -> SvnSite<Tokens, Held, Stores> {
  let repo: &'static Repo = Box::leak(Box::new(Repo::build()));
  SvnSite::new(REALM.to_owned(), ROOM, Tokens, Held, Stores { repo })
}

/// Reads `input` as a head.
fn head(input: &[u8]) -> Head<'_> {
  match HeadReader::new().read(input, &mut Admission::new(ROOM)) {
    Ok(Progress::Complete { value, .. }) => value,
    other => panic!("{:?} read {other:?}", String::from_utf8_lossy(input)),
  }
}

/// `method target` over HTTP/1.1 with `Host` and `fields`.
fn request(method: &str, target: &str, fields: &[&str]) -> Vec<u8> {
  let mut text = format!("{method} {target} HTTP/1.1\r\nHost: svn.example\r\n");
  for field in fields {
    text.push_str(field);
    text.push_str("\r\n");
  }
  text.push_str("\r\n");
  text.into_bytes()
}

/// The `Authorization` field of a Basic credential for `user` and `token`, as stock svn sends it.
fn basic(user: &str, token: &str) -> String {
  let mut encoded = String::new();
  let bytes = format!("{user}:{token}").into_bytes();
  let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  for chunk in bytes.chunks(3) {
    let word = chunk.iter().enumerate().fold(0u32, |word, (at, byte)| {
      word | (u32::from(*byte) << (16 - 8 * at))
    });
    for at in 0..4 {
      if at <= chunk.len() {
        let sextet = (word >> (18 - 6 * at)) & 0x3f;
        encoded.push(char::from(alphabet[usize::try_from(sextet).unwrap()]));
      } else {
        encoded.push('=');
      }
    }
  }
  format!("Authorization: Basic {encoded}")
}

/// Shape: the polls the tests give a future that yields between its slices, far more than any of theirs takes.
const POLLS: usize = 10_000;

/// Runs `future`, which the tests' sites and exchanges finish without waiting on anything but their own yields.
fn ready<F: Future>(future: F) -> F::Output {
  let mut context = Context::from_waker(Waker::noop());
  let mut future = std::pin::pin!(future);
  for _ in 0..POLLS {
    if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
      return value;
    }
  }
  panic!("the tests' exchanges answer within {POLLS} polls");
}

/// How the site decided `method target` with `fields`, on any connection (the site reads none since A-686): moved to a
/// shard, refused with a status, or served; and whether the credentials proved a principal.
fn decided(
  site: &mut SvnSite<Tokens, Held, Stores>,
  method: &str,
  target: &str,
  fields: &[&str],
) -> (String, bool) {
  let bytes = request(method, target, fields);
  let decided: Decided<SvnExchange<Stores>> = ready(site.answer(&head(&bytes)));
  let outcome = match decided.answer {
    Answer::Move { shard } => format!("moved {shard}"),
    Answer::Refuse { status, .. } => format!("refused {}", status.code),
    Answer::RefuseWithBody { status, .. } => format!("refused with body {}", status.code),
    Answer::Serve { head_only, .. } => format!("served, head alone {head_only}"),
  };
  (outcome, decided.proven)
}

/// A-681 (the module doc's order): do ask with no credentials, with a token proving no one, for the server's root, for
/// a repository another shard holds, for a missing repository, for git's, for one whose store is not here, as a
/// principal the policy gives nothing, and as the owner by OPTIONS and HEAD; expect `401` (unproven) before anything
/// about a repository, `404` for no name, the move once proven, `404`, `404`, `503`, `403`, and the owner's served.
#[test]
fn each_request_is_decided_in_the_module_docs_order() {
  let mut site = site();
  let owner = basic("alice", OWNER_TOKEN);
  let stranger = basic("bob", STRANGER_TOKEN);
  let nobody = basic("eve", "no-token");
  let asked = [
    decided(&mut site, "OPTIONS", "/repo/trunk", &[]),
    decided(&mut site, "OPTIONS", "/repo/trunk", &[nobody.as_str()]),
    decided(&mut site, "OPTIONS", "/", &[owner.as_str()]),
    decided(&mut site, "OPTIONS", "/away/trunk", &[owner.as_str()]),
    decided(&mut site, "OPTIONS", "/missing/trunk", &[owner.as_str()]),
    decided(&mut site, "OPTIONS", "/r.git/trunk", &[owner.as_str()]),
    decided(&mut site, "OPTIONS", "/bare/trunk", &[owner.as_str()]),
    decided(&mut site, "OPTIONS", "/repo/trunk", &[stranger.as_str()]),
    decided(&mut site, "OPTIONS", "/repo/trunk", &[owner.as_str()]),
    decided(&mut site, "HEAD", "/repo/trunk/a.txt", &[owner.as_str()]),
  ];
  let expected = [
    ("refused 401", false),
    ("refused 401", false),
    ("refused 404", false),
    ("moved 3", true),
    ("refused 404", true),
    ("refused 404", true),
    ("refused 503", true),
    ("refused 403", true),
    ("served, head alone false", true),
    ("served, head alone true", true),
  ];
  let expected: Vec<(String, bool)> = expected
    .iter()
    .map(|(outcome, proven)| ((*outcome).to_owned(), *proven))
    .collect();
  assert_eq!(asked.to_vec(), expected);
}

/// Shape: how long the lender's test waits for its task on the daemon's shard.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

/// Shape: the repository the lender's test makes on the daemon's shard.
const COMMITTED: &str = "committed";

/// Shape: a `log-report` of every revision with every property and the changed paths.
const LOG_EVERY: &[u8] = b"<S:log-report xmlns:S=\"svn:\"><S:start-revision>1</S:start-revision>\
<S:end-revision>0</S:end-revision><S:discover-changed-paths/><S:all-revprops/><S:path></S:path></S:log-report>";

/// The principal the daemon's test repository is made and read by.
fn daemon_owner() -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid: 1234,
  }
}

/// `bytes`' content identity as the records name content: BLAKE3.
fn blake(bytes: &[u8]) -> ContentIdentity {
  *blake3::hash(bytes).as_bytes()
}

/// An addition of the node of `kind` at `path` bringing `text`, as the owner's step takes a row (its digests are the
/// drive's to check).
fn added_row(path: &str, kind: NodeKind, text: Option<&[u8]>) -> ChangedPath {
  ChangedPath {
    path: path.to_owned(),
    action: Action::Add,
    kind,
    copy_from: None,
    text: text.map(|bytes| Text {
      identity: blake(bytes),
      md5: [0; 16],
      sha1: [0; 20],
      size: u64::try_from(bytes.len()).unwrap(),
    }),
    properties: None,
    mergeinfo_modified: false,
  }
}

/// Makes Subversion repository [`COMMITTED`] on a store-backed daemon's shard and lands its revision 1 through the
/// owner's step (A-655 part 2b; C2), from a history running as a task there: `/trunk`, `/trunk/a.txt`, `/trunk/sub` and
/// `/trunk/sub/b.txt`, by alice. Its id.
async fn committed_repository() -> RepositoryId {
  let asked = (
    COMMITTED,
    slates_ipc::protocol::VcsTool::Subversion,
    slates_ipc::protocol::ObjectFormat::Revisions,
    "main",
  );
  let (id, _) = crate::test_store::created(&daemon_owner(), asked).await;
  let committed =
    crate::repository::svn_commit::tests::commit((&daemon_owner(), id), first_revision(), None)
      .await;
  assert!(committed.is_ok(), "{committed:?}");
  id
}

/// [`committed_repository`]'s revision 1.
fn first_revision() -> slates_svn::commit::revision::Revision {
  let (a, b): (&[u8], &[u8]) = (b"alpha\n", b"beta\n");
  slates_svn::commit::revision::Revision {
    head: 0,
    record: RevisionRecord {
      transaction: "0-1".to_owned(),
      changes: vec![
        added_row("/trunk", NodeKind::Directory, None),
        added_row("/trunk/a.txt", NodeKind::File, Some(a)),
        added_row("/trunk/sub", NodeKind::Directory, None),
        added_row("/trunk/sub/b.txt", NodeKind::File, Some(b)),
      ],
    },
    properties: BTreeMap::from([
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:date".to_vec(), DATE.as_bytes().to_vec()),
      (b"svn:log".to_vec(), b"the first".to_vec()),
    ]),
    contents: [a, b]
      .iter()
      .map(|bytes| (blake(bytes), bytes.to_vec()))
      .collect(),
    stored: BTreeMap::new(),
    lock_entries: Vec::new(),
  }
}

/// What the site reads of [`COMMITTED`] through the daemon's lender, from a task on its shard: whether the lender holds
/// it and another repository; the PROPFIND of `/trunk` at depth 1; the text the GET of `/trunk/sub/b.txt` streams; the
/// `log-report` of every revision.
async fn read_through_the_lender(id: RepositoryId) -> (bool, bool, Vec<u8>, Vec<u8>, Vec<u8>) {
  let mut stores = ServedRecords;
  let held = (
    stores.holds(id),
    stores.holds(RepositoryId { bytes: [9; 16] }),
  );
  let (owner, root) = (daemon_owner(), format!("/{COMMITTED}"));
  let (bounds, room) = (xml_bounds(ROOM), usize::try_from(ROOM).unwrap());
  let mut answer = |method: &str, path: &str, depth: Option<&str>, body: &[u8]| {
    let request = site::Request {
      method,
      path,
      depth,
      label: None,
      body,
    };
    stores
      .lend(id, &owner, |lent| {
        site::answer(&served_of(lent, &root), &request, &bounds, room)
      })
      .expect("the records lent")
  };
  // A collection's depth-1 PROPFIND streams its children (A-893): its multistatus read a slice at a time.
  let SiteAnswer::Report(mut listed) = answer("PROPFIND", "/trunk", Some("1"), PROPFIND_KIND)
  else {
    panic!("no listing");
  };
  let SiteAnswer::Text {
    text: Some(text), ..
  } = answer("GET", "/trunk/sub/b.txt", None, b"")
  else {
    panic!("no text");
  };
  let SiteAnswer::Report(mut report) = answer("REPORT", "/", None, LOG_EVERY) else {
    panic!("no report");
  };
  let mut listing = Vec::new();
  while stores
    .lend(id, &owner, |lent| {
      listed.resume(
        &served_of(lent, &root),
        &mut listing,
        super::slice_budget(room, None),
      )
    })
    .expect("the records lent")
    == ReportProgress::More
  {}
  let mut fetched_piece = None;
  let fetched = match stores
    .lend(id, &owner, |lent| {
      slates_svn::reads::Repository::text(lent.repository, &text.identity, 0)
        .map(std::borrow::Cow::into_owned)
    })
    .flatten()
  {
    Some(bytes) => bytes,
    None => {
      fetched_piece = stores
        .fetch(
          id,
          slates_svn::reads::Wanted {
            text: text.identity,
            offset: 0,
          },
        )
        .await;
      assert!(fetched_piece.is_some(), "the stored text's piece");
      stores
        .lend(id, &owner, |lent| {
          slates_svn::reads::Repository::text(lent.repository, &text.identity, 0)
            .map(std::borrow::Cow::into_owned)
        })
        .flatten()
        .expect("the text after fetch")
    }
  };
  drop(fetched_piece);
  let mut log = Vec::new();
  while stores
    .lend(id, &owner, |lent| {
      report.resume(
        &served_of(lent, &root),
        &mut log,
        super::slice_budget(room, None),
      )
    })
    .expect("the records lent")
    == ReportProgress::More
  {}
  (held.0, held.1, listing, fetched, log)
}

/// A-681 (`crate::vcs_store::svn_view`, the daemon's lender; `Index::children`): do make a Subversion repository on a
/// daemon's shard and commit its revision 1 through the owner's step, then read it from a task on that shard through
/// the daemon's lender: whether it holds the repository and another, a PROPFIND of `/trunk` at depth 1, the GET of
/// `/trunk/sub/b.txt` and a `log-report` of every revision; expect the repository held and the other not, the trunk
/// listed with its two children (the index's listing, which no green lent before), the file's text, and revision 1 by
/// alice with its message and its four added paths, then revision 0.
#[test]
fn the_daemons_lender_serves_a_repositorys_committed_records() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  // The read below takes the text with one synchronous `Repository::text`, which can bring back no window: a landed
  // text's windows go once its changeset is durable (A-760 (b) 4d, main's ruling (B)), and every production reader
  // waits for such a piece through the node's store instead (`svn_texts::fetch_piece`). So the committed texts stay.
  crate::test_store::keep_landed(&daemon);
  let id = crate::test_store::run_on_first(
    &daemon,
    committed_repository,
    std::time::Duration::from_secs(60),
  );
  let (sent, outcome) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |_state| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(read_through_the_lender(id).await);
    })
    .expect("the reading task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let read = outcome.recv_timeout(PATIENCE);
  daemon.stop();
  let (held, other, listing, text, log) = read.expect("the lender's task answered");
  let (listing, log) = (
    String::from_utf8(listing).unwrap(),
    String::from_utf8(log).unwrap(),
  );
  let listed = [
    "/committed/trunk/",
    "/committed/trunk/a.txt",
    "/committed/trunk/sub/",
  ]
  .map(|href| listing.contains(&format!("<D:href>{href}</D:href>")));
  let logged = [
    "<D:version-name>1</D:version-name>",
    "<D:creator-displayname>alice</D:creator-displayname>",
    "<D:comment>the first</D:comment>",
    ">/trunk/sub/b.txt</S:added-path>",
    "<D:version-name>0</D:version-name>",
  ]
  .map(|line| log.contains(line));
  assert_eq!(
    (held, other, listed, text, logged),
    (true, false, [true; 3], b"beta\n".to_vec(), [true; 5]),
    "{listing}\n{log}"
  );
}

/// C2 stage B part 2 (a DAV GET reads a text RAM does not hold through the node's changeset store, R6). Do: on a
/// daemon whose repository `stored` has a revision 1 adding `/trunk/a.bin`, every hold RAM has on its text let go
/// (`crate::test_store::a_text_only_the_store_holds`), GET `/stored/trunk/a.bin` as its owner through the daemon's own
/// lender and finder (`ServedRecords`, `ShardRepositories`), on its shard. Expect `200` and the text whole, read
/// through the store a piece at a time (`vcs_store.svn_texts.piece_fetched` at least once), every fetched piece let go
/// after. Before, the reply's first piece RAM did not hold failed the GET `503`.
#[test]
fn a_get_reads_a_text_ram_does_not_hold_through_the_store() {
  let bytes = crate::test_store::noise(200 << 10);
  let (_store, daemon, _) =
    crate::test_store::a_text_only_the_store_holds(&principal(OWNER), "stored", &bytes);
  let (status, reply) = crate::test_store::run_on_first(
    &daemon,
    || async {
      let mut site = SvnSite::new(
        REALM.to_owned(),
        ROOM,
        Tokens,
        super::super::daemon_edge::ShardRepositories,
        ServedRecords,
      );
      let owner = basic("alice", OWNER_TOKEN);
      let asked = request("GET", "/stored/trunk/a.bin", &[owner.as_str()]);
      let Answer::Serve { mut exchange, .. } = site.answer(&head(&asked)).await.answer else {
        panic!("the GET not served");
      };
      exchange.body_end(ClientGone::never()).await.unwrap();
      let status = exchange.reply_status().code;
      let mut reply = Vec::new();
      while exchange
        .reply(&mut reply, ClientGone::never())
        .await
        .unwrap()
      {}
      (status, reply)
    },
    std::time::Duration::from_secs(60),
  );
  let (fetched, left) = crate::daemon::observe_first(&daemon, |state| {
    (
      state
        .refusals
        .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
        .copied()
        .unwrap_or(0),
      state.vcs_stores.svn_pieces_held(),
    )
  });
  daemon.stop();
  assert_eq!(status, 200);
  assert!(
    reply == bytes,
    "{} bytes answered of {}",
    reply.len(),
    bytes.len()
  );
  assert!(fetched >= 1, "no piece read through the store");
  let pieces = u64::try_from(bytes.len().div_ceil(slates_store::store::PIECE_BYTES)).unwrap();
  assert!(
    fetched <= pieces,
    "{fetched} pieces fetched through the store for a text of {pieces}"
  );
  assert_eq!(left, 0, "a fetched piece was kept");
}

/// Format: a `replay-report` in the 1.8 syntax, as ra_serf's `svnsync synchronize` sends it to `!svn/rev/REV`: the
/// root, every revision since 0, with deltas (`crates/svn/src/dav/fixtures/replay-report.xml`).
const REPLAY_1_8: &[u8] = b"<S:replay-report xmlns:S=\"svn:\"><S:include-path></S:include-path>\
<S:low-water-mark>0</S:low-water-mark><S:send-deltas>1</S:send-deltas></S:replay-report>";

/// Goal 93's svnsync over HTTP (A-876; 28.1 pieces fetched a revision in main's r70): a replay report reads a stored
/// text through the node's store a piece at a time, each piece fetched once. Do: on a daemon whose repository `stored`
/// has a revision 1 adding `/trunk/a.bin`, every hold RAM has on its text let go
/// (`crate::test_store::a_text_only_the_store_holds`), REPORT [`REPLAY_1_8`] at `/stored/!svn/rev/1`, as ra_serf's
/// `svnsync synchronize` sends it, as its owner through the daemon's own lender and finder, on its shard. Expect `200`
/// and the report whole (its `editor-report` closed), the text read through the store
/// (`vcs_store.svn_texts.piece_fetched` at least once) at most once a piece, and every fetched piece let go after.
#[test]
fn a_replay_report_fetches_each_piece_of_a_stored_text_once() {
  let bytes = crate::test_store::noise(200 << 10);
  let (_store, daemon, _) =
    crate::test_store::a_text_only_the_store_holds(&principal(OWNER), "stored", &bytes);
  let (status, reply) = crate::test_store::run_on_first(
    &daemon,
    || async {
      let mut site = SvnSite::new(
        REALM.to_owned(),
        ROOM,
        Tokens,
        super::super::daemon_edge::ShardRepositories,
        ServedRecords,
      );
      let owner = basic("alice", OWNER_TOKEN);
      let asked = request("REPORT", "/stored/!svn/rev/1", &[owner.as_str()]);
      let Answer::Serve { mut exchange, .. } = site.answer(&head(&asked)).await.answer else {
        panic!("the REPORT not served");
      };
      exchange.body(REPLAY_1_8).await.unwrap();
      exchange.body_end(ClientGone::never()).await.unwrap();
      let status = exchange.reply_status().code;
      let mut reply = Vec::new();
      while exchange
        .reply(&mut reply, ClientGone::never())
        .await
        .unwrap()
      {}
      (status, reply)
    },
    std::time::Duration::from_secs(60),
  );
  let (fetched, left) = crate::daemon::observe_first(&daemon, |state| {
    (
      state
        .refusals
        .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
        .copied()
        .unwrap_or(0),
      state.vcs_stores.svn_pieces_held(),
    )
  });
  daemon.stop();
  let tail = String::from_utf8_lossy(
    reply
      .get(reply.len().saturating_sub(300)..)
      .unwrap_or_default(),
  )
  .into_owned();
  assert_eq!(status, 200, "{tail}");
  assert!(reply.ends_with(b"</S:editor-report>\n"), "{tail}");
  assert!(fetched >= 1, "no piece read through the store");
  let pieces = u64::try_from(bytes.len().div_ceil(slates_store::store::PIECE_BYTES)).unwrap();
  assert!(
    fetched <= pieces,
    "{fetched} pieces fetched through the store for a text of {pieces}"
  );
  assert_eq!(left, 0, "a fetched piece was kept");
}

/// What the owner's served `method target` with `depth` and `body` answers: its status, its fields and its reply's
/// bytes, and how many reply runs it took.
fn exchanged(
  method: &str,
  target: &str,
  depth: Option<&str>,
  body: &[u8],
) -> (u16, Fields, Vec<u8>, usize) {
  let mut site = site();
  let owner = basic("alice", OWNER_TOKEN);
  let depth = depth.map(|depth| format!("Depth: {depth}"));
  let mut fields = vec![owner.as_str()];
  fields.extend(depth.as_deref());
  let bytes = request(method, target, &fields);
  let Answer::Serve { mut exchange, .. } = ready(site.answer(&head(&bytes))).answer else {
    panic!("{method} {target} not served");
  };
  if !body.is_empty() {
    ready(exchange.body(body)).unwrap();
  }
  ready(exchange.body_end(ClientGone::never())).unwrap();
  let status = exchange.reply_status().code;
  let fields = ready(exchange.reply_fields()).unwrap();
  let (mut reply, mut runs) = (Vec::new(), 1);
  while ready(exchange.reply(&mut reply, crate::vcs_http::ClientGone::never())).unwrap() {
    runs += 1;
  }
  (status, fields, reply, runs)
}

/// A-681 (`slates_svn::dav::site` through the edge's exchange; `mod_authz_svn`): do PROPFIND the trunk at depth 1 as the
/// owner, whose authorization file hides `/trunk/secret`, then GET `/trunk/secret/s.txt`; expect `207` named as the
/// reply begins, with its content type, listing the trunk and `a.txt` and leaving `secret` out; and the GET `403`.
#[test]
fn the_exchange_answers_from_the_lent_store_by_the_principals_rules() {
  let (status, fields, reply, _) = exchanged(
    "PROPFIND",
    "/repo/!svn/rvr/1/trunk",
    Some("1"),
    PROPFIND_KIND,
  );
  let body = String::from_utf8(reply).unwrap();
  let hrefs: Vec<&str> = body
    .split("<D:href>")
    .skip(1)
    .filter_map(|rest| rest.split("</D:href>").next())
    .collect();
  let (hidden, _, _, _) = exchanged("GET", "/repo/trunk/secret/s.txt", None, b"");
  assert_eq!(
    (status, fields, hrefs, hidden),
    (
      207,
      vec![(
        b"Content-Type".to_vec(),
        b"text/xml; charset=\"utf-8\"".to_vec()
      )],
      vec!["/repo/!svn/rvr/1/trunk/", "/repo/!svn/rvr/1/trunk/a.txt"],
      403
    )
  );
}

/// Shape: the `log-report` `svn log -v` sends for revision 1 down (A-609's fixture's form).
const LOG_VERBOSE: &[u8] = b"<S:log-report xmlns:S=\"svn:\"><S:start-revision>1</S:start-revision>\
<S:end-revision>0</S:end-revision><S:discover-changed-paths/><S:revprop>svn:author</S:revprop>\
<S:revprop>svn:date</S:revprop><S:revprop>svn:log</S:revprop><S:path></S:path><S:encode-binary-props/>\
</S:log-report>";

/// A-681 part 1's second slice (`reports/log.c` through the edge's exchange; `mod_authz_svn`'s questions): do REPORT
/// `svn log -v`'s body on the trunk's revision root as the owner, whose rules hide `/trunk/secret`, then a log naming a
/// missing path; expect `200`, `text/xml`, the one entry `log.c` writes with the secret's two changed paths left out and
/// the author and date alone (revision 1 is the owner's in part), and the second `404` with FSFS's "File not found".
#[test]
fn a_log_report_is_streamed_by_the_principals_rules() {
  let (status, fields, reply, _) = exchanged("REPORT", "/repo/!svn/rvr/1/trunk", None, LOG_VERBOSE);
  let expected = format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<S:log-report xmlns:S=\"svn:\" xmlns:D=\"DAV:\">\n\
<S:log-item>\n<S:added-path node-kind=\"dir\" text-mods=\"false\" prop-mods=\"false\">/trunk</S:added-path>\n\
<S:added-path node-kind=\"file\" text-mods=\"true\" prop-mods=\"true\">/trunk/a.txt</S:added-path>\n\
<D:version-name>1</D:version-name>\n<D:creator-displayname>alice</D:creator-displayname>\n<S:date>{DATE}</S:date>\n\
</S:log-item>\n</S:log-report>\n"
  );
  let content_type = (
    b"Content-Type".to_vec(),
    b"text/xml; charset=\"utf-8\"".to_vec(),
  );
  assert_eq!(
    (status, fields, String::from_utf8(reply).unwrap()),
    (200, vec![content_type], expected)
  );
  let missing = b"<S:log-report xmlns:S=\"svn:\"><S:path>missing</S:path></S:log-report>";
  let (status, _, reply, _) = exchanged("REPORT", "/repo/!svn/rvr/1/trunk", None, missing);
  let words = "File not found: revision 1, path '/trunk/missing'";
  assert_eq!(
    (status, String::from_utf8(reply).unwrap().contains(words)),
    (404, true)
  );
}

/// A-681 (`repos.c` `deliver`; §4.17.4 item 11: a read streams from chunks): do GET a file whose green hands its text
/// over [`PIECE`] bytes at a time; expect `200`, the text whole, given over as many reply runs as pieces, and the
/// file's headers.
#[test]
fn a_get_streams_the_text_a_piece_a_reply_run() {
  let (status, fields, reply, runs) = exchanged("GET", "/repo/!svn/rvr/1/trunk/a.txt", None, b"");
  let names: Vec<&[u8]> = fields.iter().map(|(name, _)| name.as_slice()).collect();
  assert_eq!(
    (status, reply, runs, names),
    (
      200,
      A_TEXT.to_vec(),
      A_TEXT.len().div_ceil(PIECE),
      vec![b"Cache-Control".as_slice(), b"ETag", b"Content-Type"]
    )
  );
}

/// Shape: a runtime for one edge: one shard, room for its listener, its connections and their timers.
fn runtime() -> LocalRuntime {
  LocalRuntime::new(&RuntimeConfig {
    shards: 1,
    tasks_per_shard: 32,
    timers_per_shard: 32,
    ring_entries: 8,
    step_budget_ns: 1_000_000,
    timer_tick_ns: 100_000,
    batch: 8,
    pin: false,
    cores: Vec::new(),
    page_bytes: 4096,
    spin_ns: 0,
    wake_tracking: None,
  })
  .expect("a local runtime")
}

/// Stops shard `0` when dropped, however the client's thread ends, so a test never hangs on a shard nobody stops.
struct StopsShard(u16);

impl Drop for StopsShard {
  fn drop(&mut self) {
    let _ = slates_rt::registry::send_control(self.0, Control::Shutdown);
  }
}

/// A self-signed identity for `localhost` and `127.0.0.1`.
fn identity() -> ServingIdentity {
  let key = rcgen::KeyPair::generate().expect("a key");
  let names = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
  let certificate = rcgen::CertificateParams::new(names)
    .expect("parameters")
    .self_signed(&key)
    .expect("a self-signed certificate");
  let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
  ServingIdentity::new(vec![certificate.der().clone()], private).expect("an identity")
}

/// The test's scratch directory for svn's configuration, in the build output beside `CARGO_TARGET_TMPDIR`'s
/// (`<target>/tmp`), named with the process id, made empty; removed when dropped. Test code is outside the R1 wall: it
/// writes only into this directory.
struct Scratch(std::path::PathBuf);

impl Scratch {
  /// Makes the directory.
  #[allow(clippy::disallowed_methods)] // The test's own scratch directory (the type's doc).
  fn new() -> Self {
    let executable = std::env::current_exe().expect("the test binary's path");
    let target = executable
      .ancestors()
      .nth(3)
      .expect("the build output above the test binary");
    let path = target
      .join("tmp")
      .join(format!("slates-svn-dav-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("the scratch directory");
    Self(path)
  }
}

impl Drop for Scratch {
  #[allow(clippy::disallowed_methods)] // The test's own scratch directory (the type's doc).
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}

/// Runs stock `svn` with `arguments` against the site, as alice: its exit status and its output, standard error after
/// standard output.
fn svn(config: &Scratch, arguments: &[&str]) -> (bool, String) {
  let config_dir = config.0.to_string_lossy().into_owned();
  let output = Command::new("svn")
    .args([
      "--non-interactive",
      "--no-auth-cache",
      "--config-dir",
      &config_dir,
      "--config-option",
      "servers:global:http-timeout=60",
      "--trust-server-cert-failures=unknown-ca,cn-mismatch",
      "--username",
      "alice",
      "--password",
      OWNER_TOKEN,
    ])
    .args(arguments)
    .output()
    .expect("svn runs");
  let text = format!(
    "{}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  (output.status.success(), text)
}

/// Whether stock `svn` is on this host.
fn svn_present() -> bool {
  Command::new("svn")
    .args(["--version", "--quiet"])
    .output()
    .is_ok_and(|output| output.status.success())
}

/// A-681, the stock client against the site (the brief's oracle): do serve the tests' repository over HTTPS on loopback
/// and run stock svn's `info`, `cat`, `ls`, `proplist -v` against it as alice, then `cat` a file her authorization file
/// hides, then `log` and `log -v` of the trunk; expect svn to read the file's node kind, revision, UUID and author, its
/// text, the trunk's listing without the hidden directory and the file's `svn:eol-style`, the hidden file refused as
/// forbidden, and revision 1's entry by alice with neither its message nor the hidden paths (she reads the revision in
/// part), its readable changed paths listed. Skips loudly where svn is not installed.
#[test]
fn stock_svn_reads_a_repository_through_the_site_over_https() {
  if !svn_present() {
    eprintln!(
      "SKIPPED stock_svn_reads_a_repository_through_the_site_over_https: no `svn` on this host"
    );
    return;
  }
  let runtime = runtime();
  let bounds = Bounds::of_shard(4, usize::try_from(ROOM).unwrap(), 100_000);
  let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog())
    .expect("a loopback listener");
  let address = listener.local_addr().expect("the listener's address");
  let state = runtime
    .context()
    .keep(EdgeState::new(bounds, Some(identity())))
    .expect("the edge's state kept on its shard");
  runtime
    .spawn(async move {
      let _ = serve(listener, state, site).await;
    })
    .expect("the listener's task");
  let shard = runtime.shard_id().0;
  let client = std::thread::spawn(move || {
    let _stops = StopsShard(shard);
    let config = Scratch::new();
    let url = |path: &str| format!("https://127.0.0.1:{}/repo{path}", address.port());
    [
      svn(&config, &["info", &url("/trunk/a.txt")]),
      svn(&config, &["cat", &url("/trunk/a.txt")]),
      svn(&config, &["ls", &url("/trunk")]),
      svn(&config, &["proplist", "-v", &url("/trunk/a.txt")]),
      svn(&config, &["cat", &url("/trunk/secret/s.txt")]),
      svn(&config, &["log", &url("/trunk")]),
      svn(&config, &["log", "-v", &url("/trunk")]),
    ]
  });
  runtime.context().run();
  let [info, cat, ls, proplist, hidden, log, verbose] = client.join().expect("the client's thread");
  for (ran, output) in [&info, &cat, &ls, &proplist, &hidden, &log, &verbose] {
    eprintln!("svn (success {ran}):\n{output}");
  }
  let read = |(ran, output): &(bool, String), wanted: &[&str]| {
    *ran && wanted.iter().all(|line| output.contains(line))
  };
  assert_eq!(
    (
      read(
        &info,
        &[
          "Node Kind: file",
          "Revision: 1",
          UUID,
          "Last Changed Author: alice"
        ]
      ),
      cat.clone(),
      ls.clone(),
      read(&proplist, &["svn:eol-style", "native"]),
      (
        hidden.0,
        hidden.1.contains("403") || hidden.1.contains("orbidden")
      ),
    ),
    (
      true,
      (true, String::from_utf8_lossy(A_TEXT).into_owned()),
      (true, String::from("a.txt\n")),
      true,
      (false, true),
    )
  );
  let unseen = |(_, output): &(bool, String), hidden: &[&str]| {
    hidden.iter().all(|word| !output.contains(word))
  };
  assert_eq!(
    (
      read(&log, &["r1 | alice |"]) && unseen(&log, &["the first"]),
      read(&verbose, &["r1 | alice |", "A /trunk", "A /trunk/a.txt"])
        && unseen(&verbose, &["secret", "the first"]),
    ),
    (true, true)
  );
}

/// A-681 (§4.17.4 item 5 "HTTP"; the daemon's [`crate::vcs_http::ToolSites`]): a request is Subversion's by its shape,
/// since stock svn sends what git's and Mercurial's clients never send. Do: ask [`super::dav_request`] of the heads
/// stock svn 1.15 sends (recorded, g297: OPTIONS, PROPFIND, REPORT on a public URL; a GET and a POST under `!svn`) and
/// of git's (`info/refs`, `git-upload-pack`, `git-receive-pack`) and Git LFS's. Expect svn's every one, and none of
/// git's.
#[test]
fn a_request_is_subversions_by_its_method_or_its_special_segment() {
  let asked = |method: &str, target: &str| {
    let input = request(method, target, &[]);
    super::dav_request(&head(&input), ROOM)
  };
  let svn = [
    asked("OPTIONS", "/project"),
    asked("PROPFIND", "/project/trunk"),
    asked("REPORT", "/project/!svn/me"),
    asked("GET", "/project/!svn/rvr/3/trunk/a.txt"),
    asked("POST", "/project/!svn/me"),
    asked("POST", "/project/%21svn/me"),
    asked("POST", "/project/%21%73%76%6e/me"),
    asked("GET", "/project/%21svn/rvr/3/trunk/a.txt"),
    asked("MERGE", "/project/trunk"),
  ];
  let others = [
    asked("GET", "/project/info/refs?service=git-upload-pack"),
    asked("POST", "/project/git-upload-pack"),
    asked("POST", "/project/git-receive-pack"),
    asked("POST", "/project.git/info/lfs/objects/batch"),
    asked("GET", "/project/svn/trunk"),
    asked("POST", "/project/%21Svn/me"),
    asked("POST", "/project/%21svn%2fme"),
  ];
  assert_eq!((svn, others), ([true; 9], [false; 7]));
}

/// Minimal stub site that marks which protocol site [`ToolSites`] dispatched to.
struct StubSite(u16);

struct StubExchange(u16);

impl Exchange for StubExchange {
  async fn body(&mut self, _run: &[u8]) -> Result<(), crate::vcs_http::Failed> {
    Ok(())
  }
  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), crate::vcs_http::Failed> {
    Ok(())
  }
  async fn reply_fields(&mut self) -> Result<Fields, crate::vcs_http::Failed> {
    Ok(Vec::new())
  }
  fn reply_status(&self) -> Status {
    Status {
      code: self.0,
      reason: "Stub",
    }
  }
  async fn reply(
    &mut self,
    _out: &mut Vec<u8>,
    _gone: ClientGone<'_>,
  ) -> Result<bool, crate::vcs_http::Failed> {
    Ok(false)
  }
}

impl Site for StubSite {
  type Exchange = StubExchange;
  async fn decide(&mut self, _head: &Head<'_>, _secure: bool) -> Decided<Self::Exchange> {
    Decided {
      answer: Answer::Refuse {
        status: Status {
          code: self.0,
          reason: "Stub",
        },
        fields: Vec::new(),
      },
      proven: false,
    }
  }
}

type TestToolSites = ToolSites<StubSite, StubSite, SvnSite<Tokens, Held, Stores>>;

fn assert_tool_sites_svn_get(tools: &mut TestToolSites, owner: &str) {
  let get_req = request("GET", "/repo/trunk/a.txt", &[owner]);
  let Answer::Serve {
    mut exchange,
    head_only,
    ..
  } = ready(tools.decide(&head(&get_req), false)).answer
  else {
    panic!("authenticated GET /repo/trunk/a.txt must be served by SVN");
  };
  assert!(!head_only);
  assert!(matches!(exchange, ToolExchange::Svn(_)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 200);
  let _ = ready(exchange.reply_fields()).unwrap();
  let mut body = Vec::new();
  while ready(exchange.reply(&mut body, ClientGone::never())).unwrap() {}
  assert_eq!(body.as_slice(), A_TEXT);
}

fn assert_tool_sites_svn_head(tools: &mut TestToolSites, owner: &str) {
  let head_req = request("HEAD", "/repo/trunk/a.txt", &[owner]);
  let Answer::Serve {
    mut exchange,
    head_only,
    ..
  } = ready(tools.decide(&head(&head_req), false)).answer
  else {
    panic!("authenticated HEAD /repo/trunk/a.txt must be served by SVN");
  };
  assert!(head_only);
  assert!(matches!(exchange, ToolExchange::Svn(_)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 200);
}

fn assert_tool_sites_svn_auth_and_missing(tools: &mut TestToolSites, owner: &str, stranger: &str) {
  let unauth_req = request("GET", "/repo/trunk/a.txt", &[]);
  let Answer::Refuse { status, fields } = ready(tools.decide(&head(&unauth_req), false)).answer
  else {
    panic!("unauthenticated GET must be refused 401");
  };
  assert_eq!(status.code, 401);
  assert!(
    fields
      .iter()
      .any(|(name, _)| name.eq_ignore_ascii_case(b"WWW-Authenticate")),
    "401 must carry WWW-Authenticate: {fields:?}"
  );

  let forbidden_req = request("GET", "/repo/trunk/a.txt", &[stranger]);
  let Answer::Refuse { status, .. } = ready(tools.decide(&head(&forbidden_req), false)).answer
  else {
    panic!("unshared principal GET must be refused 403");
  };
  assert_eq!(status.code, 403);

  let missing_req = request("GET", "/repo/trunk/no-such.txt", &[owner]);
  let Answer::Serve { mut exchange, .. } = ready(tools.decide(&head(&missing_req), false)).answer
  else {
    panic!("missing file GET must reach SVN exchange and answer 404");
  };
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 404);
}

fn assert_tool_sites_move_and_git_repo_isolation(tools: &mut TestToolSites, owner: &str) {
  let away_req = request("GET", "/away/trunk/a.txt", &[owner]);
  assert!(matches!(
    ready(tools.decide(&head(&away_req), false)).answer,
    Answer::Move { shard } if shard == AWAY.1
  ));

  let git_as_svn = request("GET", "/r.git/trunk/a.txt", &[owner]);
  let Answer::Refuse { status, .. } = ready(tools.decide(&head(&git_as_svn), false)).answer else {
    panic!("GET on a git repository path must dispatch to the Git site, never SvnSite");
  };
  assert_eq!(status.code, 418);
}

fn assert_tool_sites_stub_status(
  tools: &mut TestToolSites,
  method: &str,
  target: &str,
  owner: &str,
  expected_code: u16,
) {
  let req = request(method, target, &[owner]);
  assert!(matches!(
    ready(tools.decide(&head(&req), false)).answer,
    Answer::Refuse { status, .. } if status.code == expected_code
  ));
}

fn assert_tool_sites_protocol_isolation(tools: &mut TestToolSites, owner: &str) {
  assert_tool_sites_stub_status(
    tools,
    "GET",
    "/r.git/info/refs?service=git-upload-pack",
    owner,
    418,
  );
  assert_tool_sites_stub_status(tools, "GET", "/r.git/HEAD", owner, 418);
  assert_tool_sites_stub_status(
    tools,
    "PUT",
    "/r.git/info/lfs/objects/0000000000000000000000000000000000000000000000000000000000000000",
    owner,
    418,
  );
  assert_tool_sites_stub_status(tools, "GET", "/hg?cmd=capabilities", owner, 421);
}

/// SVN-5: Do send public `GET` and `HEAD` requests (no `!svn/` segment) through the full
/// [`crate::vcs_http::ToolSites`] router wrapping Git, Hg, and SVN sites. Expect:
/// - authenticated `GET /repo/trunk/a.txt` -> `200` with exact bytes `A_TEXT`
/// - authenticated `HEAD /repo/trunk/a.txt` -> `200` with `head_only == true`
/// - unauthenticated `GET /repo/trunk/a.txt` -> `401` with `WWW-Authenticate`
/// - unshared principal `GET /repo/trunk/a.txt` -> `403`
/// - missing file `GET /repo/trunk/missing.txt` -> `404`
/// - cross-shard `GET /away/trunk/a.txt` -> `Answer::Move { shard: AWAY.1 }`
/// - cross-protocol isolation: `GET /r.git/trunk/a.txt` -> routed to Git site (never served as SVN),
///   `GET /r.git/info/refs?service=git-upload-pack` -> routed to Git site,
///   `GET /r.git/HEAD` -> routed to Git site (dumb protocol `403`),
///   `GET /hg?cmd=capabilities` -> routed to Hg site,
///   `PUT /r.git/info/lfs/objects/0000000000000000000000000000000000000000000000000000000000000000` -> routed to Git site.
#[test]
fn tool_sites_routes_public_get_and_head_to_svn_preserving_auth_move_and_protocol_isolation() {
  // Distinct sentinel statuses for Git (418) and Hg (421) stub sites so we verify routing cleanly.
  let mut tools = ToolSites::new(StubSite(418), StubSite(421), site(), ROOM);
  let owner = basic("alice", OWNER_TOKEN);
  let stranger = basic("bob", STRANGER_TOKEN);

  assert_tool_sites_svn_get(&mut tools, &owner);
  assert_tool_sites_svn_head(&mut tools, &owner);
  assert_tool_sites_svn_auth_and_missing(&mut tools, &owner, &stranger);
  assert_tool_sites_move_and_git_repo_isolation(&mut tools, &owner);
  assert_tool_sites_protocol_isolation(&mut tools, &owner);
}

/// Minimal Git service exchange for testing real `GitSite` inside [`ToolSites`].
struct MockGitExchange;

impl Exchange for MockGitExchange {
  async fn body(&mut self, _run: &[u8]) -> Result<(), crate::vcs_http::Failed> {
    Ok(())
  }
  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), crate::vcs_http::Failed> {
    Ok(())
  }
  async fn reply(
    &mut self,
    out: &mut Vec<u8>,
    _gone: ClientGone<'_>,
  ) -> Result<bool, crate::vcs_http::Failed> {
    out.extend_from_slice(b"0000");
    Ok(false)
  }
}

/// Minimal `GitServices` serving every Git service for real `GitSite` routing tests.
struct MockGitServices;

impl GitServices for MockGitServices {
  type Exchange = MockGitExchange;
  fn start(&mut self, _start: &GitStart<'_>) -> Result<Self::Exchange, ServiceRefused> {
    Ok(MockGitExchange)
  }
}

/// Minimal `LfsService` serving every LFS endpoint with `200 OK` for real `GitSite` routing tests.
#[derive(Clone, Copy)]
struct MockLfs;

impl LfsService for MockLfs {
  fn serves(&self, _endpoint: &slates_git::lfs::serve::Endpoint) -> bool {
    true
  }
  fn answer(&mut self, _call: &crate::lfs::LfsCall<'_>) -> slates_git::lfs::serve::Answer {
    slates_git::lfs::serve::Answer {
      status: Status::OK,
      kind: slates_git::lfs::serve::Kind::Empty,
      challenge: None,
      body: b"{}".to_vec(),
    }
  }
}

/// Shape: 64-hex LFS OID used in SVN-5 path-suffix collision tests.
const LFS_OID_HEX: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Shape: 2+38 hex loose Git object path used in SVN-5 path-suffix collision tests.
const LOOSE_OBJ_PATH: &str = "/trunk/objects/ab/0123456789abcdef0123456789abcdef012345";
/// Shape: SVN file paths colliding with Git smart/dumb HTTP and Git LFS trailing suffixes.
const SVN_SUFFIX_FILES: &[(&str, &[u8])] = &[
  ("/trunk/HEAD", b"svn-head\n"),
  ("/trunk/info/refs", b"svn-info-refs\n"),
  ("/trunk/git-upload-pack", b"svn-upload-pack\n"),
  ("/trunk/git-receive-pack", b"svn-receive-pack\n"),
  ("/trunk/git-upload-archive", b"svn-upload-archive\n"),
  ("/trunk/objects/info/packs", b"svn-packs\n"),
  (LOOSE_OBJ_PATH, b"svn-loose\n"),
  (
    "/trunk/info/lfs/objects/0000000000000000000000000000000000000000000000000000000000000000",
    b"svn-lfs-obj\n",
  ),
  ("/trunk/info/lfs/objects/batch", b"svn-lfs-batch\n"),
];

/// Builds a test SVN [`Repo`] populated with files whose names match Git/LFS trailing path
/// suffixes plus an empty `/trunk/existing` directory (lacking `/trunk/existing/HEAD`).
fn repo_with_git_suffix_files() -> Repo {
  let dirs = [
    "/trunk",
    "/trunk/existing",
    "/trunk/info",
    "/trunk/info/lfs",
    "/trunk/info/lfs/objects",
    "/trunk/objects",
    "/trunk/objects/info",
    "/trunk/objects/ab",
  ];
  let mut changes: Vec<ChangedPath> = dirs
    .iter()
    .map(|path| added(path, NodeKind::Directory, None, None))
    .collect();
  let mut tree_r1 = BTreeMap::from([("/".to_owned(), true)]);
  for dir in dirs {
    tree_r1.insert(dir.to_owned(), true);
  }
  let mut texts = BTreeMap::new();
  for (path, bytes) in SVN_SUFFIX_FILES {
    let text = text_of(bytes);
    texts.insert(text.identity, bytes.to_vec());
    changes.push(added(path, NodeKind::File, Some(text), None));
    tree_r1.insert((*path).to_owned(), false);
  }
  let mut index = Index::new();
  index
    .append(
      RevisionRecord {
        transaction: "0-1".to_owned(),
        changes,
      },
      usize::try_from(ROOM).unwrap(),
    )
    .unwrap();
  let date = |value: &str| (b"svn:date".to_vec(), value.as_bytes().to_vec());
  Repo {
    index,
    trees: vec![BTreeMap::from([("/".to_owned(), true)]), tree_r1],
    lists: BTreeMap::new(),
    texts,
    revisions: vec![
      vec![date("2026-11-18T00:00:00.000000Z")],
      vec![
        (b"svn:author".to_vec(), b"alice".to_vec()),
        date(DATE),
        (b"svn:log".to_vec(), b"git-suffix files".to_vec()),
      ],
    ],
    locks: LockTable::new(),
    authz: Authz::parse(AUTHZ, None, authz::Bounds::of(AUTHZ, None)).unwrap(),
  }
}

type RealToolSites = ToolSites<
  GitSite<Tokens, Held, MockGitServices, MockLfs>,
  StubSite,
  SvnSite<Tokens, Held, Stores>,
>;

fn real_tool_sites_with_suffix_files() -> RealToolSites {
  let repo: &'static Repo = Box::leak(Box::new(repo_with_git_suffix_files()));
  let git = GitSite::new(REALM.to_owned(), ROOM, Tokens, Held, MockGitServices).with_lfs(MockLfs);
  let svn = SvnSite::new(REALM.to_owned(), ROOM, Tokens, Held, Stores { repo });
  ToolSites::new(git, StubSite(421), svn, ROOM)
}

fn assert_svn_get_returns_bytes(
  tools: &mut RealToolSites,
  owner: &str,
  target: &str,
  expected_bytes: &[u8],
) {
  let get_req = request("GET", target, &[owner]);
  let Answer::Serve {
    mut exchange,
    head_only,
    ..
  } = ready(tools.decide(&head(&get_req), false)).answer
  else {
    panic!("GET {target} must be served by SvnSite");
  };
  assert!(!head_only, "GET {target} must not be head_only");
  assert!(matches!(exchange, ToolExchange::Svn(_)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 200, "GET {target}");
  let _ = ready(exchange.reply_fields()).unwrap();
  let mut body = Vec::new();
  while ready(exchange.reply(&mut body, ClientGone::never())).unwrap() {}
  assert_eq!(body.as_slice(), expected_bytes, "GET {target} body");
}

fn assert_svn_head_status(
  tools: &mut RealToolSites,
  owner: &str,
  target: &str,
  expected_status: u16,
  serve_reason: &str,
) {
  let head_req = request("HEAD", target, &[owner]);
  let Answer::Serve {
    mut exchange,
    head_only,
    ..
  } = ready(tools.decide(&head(&head_req), false)).answer
  else {
    panic!("{serve_reason}");
  };
  assert!(head_only, "HEAD {target} must be head_only");
  assert!(matches!(exchange, ToolExchange::Svn(_)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(
    exchange.reply_status().code,
    expected_status,
    "HEAD {target}"
  );
}

fn assert_svn_dav_routes_to_svn_site(tools: &mut RealToolSites, owner: &str) {
  let trunk_lfs_object = format!("/repo/trunk/info/lfs/objects/{LFS_OID_HEX}");
  let txn_lfs_object = format!("/repo/!svn/txr/1-1/trunk/info/lfs/objects/{LFS_OID_HEX}");
  for (method, target) in [
    ("PROPFIND", "/repo/trunk/HEAD"),
    ("MKCOL", "/repo/trunk/existing/HEAD"),
    ("PUT", trunk_lfs_object.as_str()),
    ("PUT", txn_lfs_object.as_str()),
  ] {
    let req = request(method, target, &[owner]);
    let Answer::Serve { exchange, .. } = ready(tools.decide(&head(&req), false)).answer else {
      panic!("{method} {target} on SVN repo must route to SvnSite");
    };
    assert!(
      matches!(exchange, ToolExchange::Svn(_)),
      "{method} {target} must dispatch to SvnSite"
    );
  }
}

/// SVN-5: Do send authenticated `GET`, `HEAD`, and DAV requests on an SVN repository for files
/// whose names match Git smart/dumb HTTP and Git LFS trailing path suffixes, plus an absent
/// `HEAD /repo/trunk/existing/HEAD` (as `ra_serf` sends before `PUT`) and a `POST` to
/// `/repo/info/lfs/objects/batch`. Expect: every existing SVN file returns `200 OK` with exact
/// bytes on `GET` and `head_only == true` on `HEAD`; absent `HEAD /repo/trunk/existing/HEAD`
/// returns `404` from `SvnSite` (not `403` from `GitSite`); DAV `PUT`/`MKCOL`/`PROPFIND` route to
/// `SvnSite`; and `POST /repo/info/lfs/objects/batch` refuses `404` (never succeeds as LFS).
#[test]
fn svn5_tool_sites_serves_svn_paths_matching_git_and_lfs_suffixes() {
  let mut tools = real_tool_sites_with_suffix_files();
  let owner = basic("alice", OWNER_TOKEN);
  for (path, expected_bytes) in SVN_SUFFIX_FILES {
    let target = format!("/repo{path}");
    assert_svn_get_returns_bytes(&mut tools, &owner, &target, expected_bytes);
    assert_svn_head_status(
      &mut tools,
      &owner,
      &target,
      200,
      &format!("HEAD {target} must be served by SvnSite"),
    );
  }

  // Absent HEAD before DAV PUT (`svn commit` adding `trunk/existing/HEAD` via `ra_serf`).
  assert_svn_head_status(
    &mut tools,
    &owner,
    "/repo/trunk/existing/HEAD",
    404,
    "HEAD /repo/trunk/existing/HEAD must reach SvnSite, not GitSite 403",
  );

  // DAV PUT/MKCOL/PROPFIND on LFS/Git-suffix paths inside an SVN repo must go to SvnSite.
  assert_svn_dav_routes_to_svn_site(&mut tools, &owner);

  // POST LFS batch on an SVN repo must refuse cleanly (404), never succeed as LFS.
  let lfs_batch = request(
    "POST",
    "/repo/info/lfs/objects/batch",
    &[
      &owner,
      "Accept: application/vnd.git-lfs+json",
      "Content-Type: application/vnd.git-lfs+json",
    ],
  );
  let Answer::Refuse { status, .. } = ready(tools.decide(&head(&lfs_batch), false)).answer else {
    panic!("POST /repo/info/lfs/objects/batch on SVN repo must be refused");
  };
  assert_eq!(status.code, 404);
}

fn assert_real_git_http_routing(tools: &mut RealToolSites, owner: &str) {
  let info_refs = request("GET", "/r.git/info/refs?service=git-upload-pack", &[owner]);
  let Answer::Serve { exchange, .. } = ready(tools.decide(&head(&info_refs), false)).answer else {
    panic!("GET /r.git/info/refs must serve via GitSite");
  };
  assert!(matches!(exchange, ToolExchange::Git(_)));

  for method in ["GET", "HEAD"] {
    let dumb = request(method, "/r.git/HEAD", &[owner]);
    let Answer::Refuse { status, .. } = ready(tools.decide(&head(&dumb), false)).answer else {
      panic!("{method} /r.git/HEAD must be refused 403 by GitSite");
    };
    assert_eq!(status.code, 403);
  }

  let plain_git_get = request("GET", "/r.git/trunk/a.txt", &[owner]);
  let Answer::Refuse { status, .. } = ready(tools.decide(&head(&plain_git_get), false)).answer
  else {
    panic!("GET /r.git/trunk/a.txt must be refused 404");
  };
  assert_eq!(status.code, 404);
}

fn assert_git_lfs_serves_200(
  tools: &mut RealToolSites,
  method: &str,
  target: &str,
  headers: &[&str],
) {
  let req = request(method, target, headers);
  let Answer::Serve { mut exchange, .. } = ready(tools.decide(&head(&req), false)).answer else {
    panic!("{method} {target} must serve via GitSite");
  };
  assert!(matches!(exchange, ToolExchange::Git(_)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 200);
}

/// SVN-5: Do send Git smart HTTP, dumb HTTP, LFS (batch + basic PUT), and non-Git plain `GET`
/// against a real `VcsTool::Git` repo, plus wire and hgweb requests against `VcsTool::Mercurial`.
/// Expect: Git serves `info/refs` and LFS (`200`), refuses dumb `HEAD` (`403`), and rejects
/// `/r.git/trunk/a.txt` (`404`); Hg routes both `?cmd=` and hgweb to `HgSite`.
#[test]
fn svn5_tool_sites_preserves_real_git_and_hg_routing() {
  let mut tools = real_tool_sites_with_suffix_files();
  let owner = basic("alice", OWNER_TOKEN);

  assert_real_git_http_routing(&mut tools, &owner);

  let lfs_put_target = format!("/r.git/info/lfs/objects/{LFS_OID_HEX}");
  assert_git_lfs_serves_200(&mut tools, "PUT", &lfs_put_target, &[&owner]);
  assert_git_lfs_serves_200(
    &mut tools,
    "POST",
    "/r.git/info/lfs/objects/batch",
    &[
      &owner,
      "Accept: application/vnd.git-lfs+json",
      "Content-Type: application/vnd.git-lfs+json",
    ],
  );

  for target in ["/hg?cmd=capabilities", "/hg"] {
    let req = request("GET", target, &[&owner]);
    assert!(
      matches!(
        ready(tools.decide(&head(&req), false)).answer,
        Answer::Refuse { status, .. } if status.code == 421
      ),
      "GET {target} must route to HgSite"
    );
  }
}

/// SVN-5: Do send authenticated requests for a repository located on another shard (`AWAY`) across
/// SVN suffix paths (`/trunk/HEAD`, `/trunk/existing/HEAD`) and Git/LFS paths (`/info/refs`,
/// `/info/lfs/objects/...`), plus an unauthenticated request to `/away/trunk/HEAD`. Expect: every
/// authenticated request returns `Answer::Move { shard: AWAY.1 }` with `proven == true`, and the
/// unauthenticated request refuses `401` without moving.
#[test]
fn svn5_tool_sites_preserves_cross_shard_move_for_svn_and_git_suffix_paths() {
  let mut tools = real_tool_sites_with_suffix_files();
  let owner = basic("alice", OWNER_TOKEN);
  let lfs_obj = format!("/away/info/lfs/objects/{LFS_OID_HEX}");
  for (method, target) in [
    ("GET", "/away/trunk/HEAD"),
    ("HEAD", "/away/trunk/existing/HEAD"),
    ("GET", "/away/info/refs?service=git-upload-pack"),
    ("PUT", lfs_obj.as_str()),
  ] {
    let req = request(method, target, &[&owner]);
    let decided = ready(tools.decide(&head(&req), false));
    assert!(
      decided.proven && matches!(decided.answer, Answer::Move { shard } if shard == AWAY.1),
      "{method} {target} must Move to shard {} with proven=true",
      AWAY.1
    );
  }

  let unauth = request("GET", "/away/trunk/HEAD", &[]);
  let decided = ready(tools.decide(&head(&unauth), false));
  assert!(!decided.proven);
  assert!(matches!(
    decided.answer,
    Answer::Refuse { status, .. } if status.code == 401
  ));
}

/// SVN-5 (auth-before-existence): Do send unauthenticated and invalid-credential `GET` and `HEAD`
/// requests across nonexistent (`no-such`), private SVN (`repo`), and private Git (`r.git`)
/// repositories for plain paths and Git/LFS suffix paths. Expect: every single request refuses
/// `401 Unauthorized` with `WWW-Authenticate` and `proven == false`, leaking neither repository
/// existence nor registered VCS tool.
#[test]
fn svn5_tool_sites_unauthenticated_get_and_head_never_leak_existence_or_tool() {
  let mut tools = real_tool_sites_with_suffix_files();
  let lfs_obj = format!("/trunk/info/lfs/objects/{LFS_OID_HEX}");
  let paths = [
    "/trunk/HEAD",
    "/HEAD",
    "/trunk/info/refs",
    "/trunk/git-upload-pack",
    "/trunk/objects/info/packs",
    lfs_obj.as_str(),
    "/trunk/info/lfs/objects/batch",
    "/trunk/a.txt",
  ];
  let bad_creds: &[&[&str]] = &[&[], &["Authorization: Bearer invalid-token"]];
  for repo_name in ["no-such", "repo", "r.git"] {
    for suffix in paths {
      let target = format!("/{repo_name}{suffix}");
      for method in ["GET", "HEAD"] {
        for headers in bad_creds {
          let req = request(method, &target, headers);
          let decided = ready(tools.decide(&head(&req), false));
          assert!(!decided.proven, "{method} {target} {headers:?}");
          let Answer::Refuse { status, fields } = decided.answer else {
            panic!("{method} {target} {headers:?} must refuse 401");
          };
          assert_eq!(status.code, 401, "{method} {target} {headers:?}");
          assert!(
            fields
              .iter()
              .any(|(name, _)| name.eq_ignore_ascii_case(b"WWW-Authenticate")),
            "{method} {target} {headers:?} 401 must carry WWW-Authenticate"
          );
        }
      }
    }
  }
}

/// Shape: SVN-planted files under `/app/...` inside SVN repo `"team"` used to test dumb-HTTP
/// forgery defense when Git repo `"team/app"` is also registered.
const SPOOFED_SVN_FILES: &[(&str, &[u8])] = &[
  ("/app/HEAD", b"ref: refs/heads/spoofed\n"),
  (
    "/app/info/refs",
    b"0000000000000000000000000000000000000000\trefs/heads/spoofed\n",
  ),
  ("/app/objects/info/packs", b"P pack-spoofed.pack\n"),
  (
    "/app/info/lfs/objects/0000000000000000000000000000000000000000000000000000000000000000",
    b"spoofed-lfs\n",
  ),
  ("/trunk/hello.txt", b"hello-svn-team\n"),
];

/// Shape: remote shard id hosting `"team/remote-app"` in the multi-segment routing tests.
const REMOTE_APP_SHARD: u16 = 4;

/// Builds a test SVN [`Repo`] representing SVN `"team"` with attacker-planted `/app/HEAD`,
/// `/app/info/refs`, `/app/objects/info/packs`, `/app/info/lfs/objects/<64hex>`, and legitimate
/// `/trunk/hello.txt`.
fn repo_with_spoofed_git_paths() -> Repo {
  let dirs = [
    "/app",
    "/app/info",
    "/app/info/lfs",
    "/app/info/lfs/objects",
    "/app/objects",
    "/app/objects/info",
    "/trunk",
  ];
  let mut changes: Vec<ChangedPath> = dirs
    .iter()
    .map(|path| added(path, NodeKind::Directory, None, None))
    .collect();
  let mut tree_r1 = BTreeMap::from([("/".to_owned(), true)]);
  for dir in dirs {
    tree_r1.insert(dir.to_owned(), true);
  }
  let mut texts = BTreeMap::new();
  for (path, bytes) in SPOOFED_SVN_FILES {
    let text = text_of(bytes);
    texts.insert(text.identity, bytes.to_vec());
    changes.push(added(path, NodeKind::File, Some(text), None));
    tree_r1.insert((*path).to_owned(), false);
  }
  let mut index = Index::new();
  index
    .append(
      RevisionRecord {
        transaction: "0-1".to_owned(),
        changes,
      },
      usize::try_from(ROOM).unwrap(),
    )
    .unwrap();
  let date = |value: &str| (b"svn:date".to_vec(), value.as_bytes().to_vec());
  Repo {
    index,
    trees: vec![BTreeMap::from([("/".to_owned(), true)]), tree_r1],
    lists: BTreeMap::new(),
    texts,
    revisions: vec![
      vec![date("2026-11-18T00:00:00.000000Z")],
      vec![
        (b"svn:author".to_vec(), b"alice".to_vec()),
        date(DATE),
        (b"svn:log".to_vec(), b"spoofed git paths".to_vec()),
      ],
    ],
    locks: LockTable::new(),
    authz: Authz::parse(AUTHZ, None, authz::Bounds::of(AUTHZ, None)).unwrap(),
  }
}

/// Catalog fixture containing overlapping first-segment and multi-segment repositories across
/// SVN, Git, and Hg on a single shard (plus remote `"team/remote-app"` on [`REMOTE_APP_SHARD`]).
struct NestedRepos;

impl Repositories for NestedRepos {
  fn locate(&self, name: &str) -> Located {
    if name == "team/remote-app" {
      Located::Elsewhere(REMOTE_APP_SHARD)
    } else {
      Located::Here
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    let (id, tool, format) = match name {
      "team" => (REPO, VcsTool::Subversion, ObjectFormat::Revisions),
      "team/app" => (
        RepositoryId { bytes: [11; 16] },
        VcsTool::Git,
        ObjectFormat::Sha1,
      ),
      "hgroot" => (
        RepositoryId { bytes: [12; 16] },
        VcsTool::Mercurial,
        ObjectFormat::Sha1,
      ),
      "hgroot/app" => (
        RepositoryId { bytes: [13; 16] },
        VcsTool::Git,
        ObjectFormat::Sha1,
      ),
      "team/hgsub" => (
        RepositoryId { bytes: [14; 16] },
        VcsTool::Mercurial,
        ObjectFormat::Sha1,
      ),
      "org/hgrepo" => (
        RepositoryId { bytes: [15; 16] },
        VcsTool::Mercurial,
        ObjectFormat::Sha1,
      ),
      _ => return None,
    };
    Some(RepositoryRecord {
      index_bits: 0,
      id,
      name: name.to_owned(),
      tool,
      format,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules: Vec::new(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }
}

type NestedToolSites = ToolSites<
  GitSite<Tokens, NestedRepos, MockGitServices, MockLfs>,
  StubSite,
  SvnSite<Tokens, NestedRepos, Stores>,
>;

fn nested_tool_sites() -> NestedToolSites {
  let repo: &'static Repo = Box::leak(Box::new(repo_with_spoofed_git_paths()));
  let git =
    GitSite::new(REALM.to_owned(), ROOM, Tokens, NestedRepos, MockGitServices).with_lfs(MockLfs);
  let svn = SvnSite::new(REALM.to_owned(), ROOM, Tokens, NestedRepos, Stores { repo });
  ToolSites::new(git, StubSite(421), svn, ROOM)
}

fn assert_nested_git_serves(
  tools: &mut NestedToolSites,
  method: &str,
  target: &str,
  headers: &[&str],
) {
  let req = request(method, target, headers);
  let Answer::Serve { exchange, .. } = ready(tools.decide(&head(&req), false)).answer else {
    panic!("{method} {target} must serve via GitSite, not SVN/Hg");
  };
  assert!(
    matches!(exchange, ToolExchange::Git(_)),
    "{method} {target} must dispatch to GitSite"
  );
}

fn assert_nested_git_dumb_refused_403(tools: &mut NestedToolSites, target: &str, owner: &str) {
  let req = request("GET", target, &[owner]);
  let Answer::Refuse { status, .. } = ready(tools.decide(&head(&req), false)).answer else {
    panic!("GET {target} must be refused 403 by GitSite, never served from SVN");
  };
  assert_eq!(status.code, 403, "GET {target}");
}

fn assert_nested_hg_and_remote(tools: &mut NestedToolSites, owner: &str) {
  let hg_sub = request("GET", "/team/hgsub?cmd=capabilities", &[owner]);
  assert!(matches!(
    ready(tools.decide(&head(&hg_sub), false)).answer,
    Answer::Refuse { status, .. } if status.code == 421
  ));

  let remote = request(
    "GET",
    "/team/remote-app/info/refs?service=git-upload-pack",
    &[owner],
  );
  assert!(matches!(
    ready(tools.decide(&head(&remote), false)).answer,
    Answer::Move { shard } if shard == REMOTE_APP_SHARD
  ));
}

fn assert_nested_svn_file_200(tools: &mut NestedToolSites, target: &str, owner: &str) {
  let svn_file = request("GET", target, &[owner]);
  let Answer::Serve {
    mut exchange,
    head_only,
    ..
  } = ready(tools.decide(&head(&svn_file), false)).answer
  else {
    panic!("GET {target} must serve via SvnSite");
  };
  assert!(!head_only);
  assert!(matches!(exchange, ToolExchange::Svn(_)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 200);
}

/// Blocker 1: Do send Git smart HTTP, dumb HTTP, Git LFS (exact and `.git` alias), and Hg `?cmd=`
/// requests targeting multi-segment repos (`team/app`, `hgroot/app`, `team/hgsub`,
/// `team/remote-app`) while first-segment SVN `team` (holding attacker-planted `app/HEAD`,
/// `app/info/refs`, `app/objects/info/packs`, `app/info/lfs/objects/<64hex>`) and Hg `hgroot`
/// also exist. Expect: every multi-segment Git/LFS request routes to `GitSite` (never shadowed or
/// spoofed by SVN `team` or Hg `hgroot`), `team/hgsub?cmd=capabilities` routes to `HgSite`,
/// `team/remote-app` moves to shard 4, and non-repo `GET /team/trunk/hello.txt` stays on SVN.
#[test]
fn blocker1_multi_segment_git_lfs_and_hg_repos_not_shadowed_or_spoofed() {
  let mut tools = nested_tool_sites();
  let owner = basic("alice", OWNER_TOKEN);
  let lfs_headers = [
    owner.as_str(),
    "Accept: application/vnd.git-lfs+json",
    "Content-Type: application/vnd.git-lfs+json",
  ];
  let team_lfs_put = format!("/team/app/info/lfs/objects/{LFS_OID_HEX}");
  let team_dot_git_lfs_put = format!("/team/app.git/info/lfs/objects/{LFS_OID_HEX}");
  let hgroot_lfs_put = format!("/hgroot/app/info/lfs/objects/{LFS_OID_HEX}");

  assert_nested_git_serves(
    &mut tools,
    "GET",
    "/team/app/info/refs?service=git-upload-pack",
    &[&owner],
  );
  assert_nested_git_serves(&mut tools, "PUT", &team_lfs_put, &[&owner]);
  assert_nested_git_serves(
    &mut tools,
    "POST",
    "/team/app/info/lfs/objects/batch",
    &lfs_headers,
  );
  assert_nested_git_serves(&mut tools, "PUT", &team_dot_git_lfs_put, &[&owner]);
  assert_nested_git_serves(
    &mut tools,
    "POST",
    "/team/app.git/info/lfs/objects/batch",
    &lfs_headers,
  );
  assert_nested_git_serves(
    &mut tools,
    "GET",
    "/hgroot/app/info/refs?service=git-upload-pack",
    &[&owner],
  );
  assert_nested_git_serves(&mut tools, "PUT", &hgroot_lfs_put, &[&owner]);

  assert_nested_git_dumb_refused_403(&mut tools, "/team/app/HEAD", &owner);
  assert_nested_git_dumb_refused_403(&mut tools, "/team/app/info/refs", &owner);
  assert_nested_git_dumb_refused_403(&mut tools, "/team/app/objects/info/packs", &owner);

  assert_nested_hg_and_remote(&mut tools, &owner);
  assert_nested_svn_file_200(&mut tools, "/team/trunk/hello.txt", &owner);
}

fn assert_svn_propfind_207(tools: &mut RealToolSites, target: &str, owner: &str) {
  let propfind = request("PROPFIND", target, &[owner, "Depth: 0"]);
  let Answer::Serve { mut exchange, .. } = ready(tools.decide(&head(&propfind), false)).answer
  else {
    panic!("PROPFIND {target} must route to SvnSite");
  };
  assert!(matches!(exchange, ToolExchange::Svn(_)));
  ready(exchange.body(PROPFIND_KIND)).unwrap();
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(exchange.reply_status().code, 207);
}

fn assert_real_git_get_serves(tools: &mut RealToolSites, target: &str, owner: &str) {
  let git_cmd = request("GET", target, &[owner]);
  let Answer::Serve { exchange, .. } = ready(tools.decide(&head(&git_cmd), false)).answer else {
    panic!("GET {target} must route to GitSite");
  };
  assert!(matches!(exchange, ToolExchange::Git(_)));
}

/// Gemini Suggestion 1: Do send `?cmd=capabilities` on SVN `GET`/`PROPFIND` and Git
/// `info/refs?service=git-upload-pack&cmd=capabilities`, plus real Hg `org/hgrepo?cmd=capabilities`.
/// Expect: SVN stays on `SvnSite`, Git stays on `GitSite`, and Hg still reaches `HgSite`.
#[test]
fn suggestion1_cmd_query_does_not_hijack_svn_or_git_while_hg_reaches_hg() {
  let mut tools = real_tool_sites_with_suffix_files();
  let owner = basic("alice", OWNER_TOKEN);

  assert_svn_get_returns_bytes(
    &mut tools,
    &owner,
    "/repo/trunk/HEAD?cmd=capabilities",
    b"svn-head\n",
  );
  assert_svn_propfind_207(&mut tools, "/repo?cmd=capabilities", &owner);
  assert_real_git_get_serves(
    &mut tools,
    "/r.git/info/refs?service=git-upload-pack&cmd=capabilities",
    &owner,
  );

  let mut nested = nested_tool_sites();
  let hg_multi = request("GET", "/org/hgrepo?cmd=capabilities", &[&owner]);
  assert!(matches!(
    ready(nested.decide(&head(&hg_multi), false)).answer,
    Answer::Refuse { status, .. } if status.code == 421
  ));
}

/// Counting authenticator to verify `ToolSites` proves credentials at most once per request.
struct CountingTokens<'a>(&'a std::cell::Cell<usize>);

impl Authenticator for CountingTokens<'_> {
  async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
    self.0.set(self.0.get().saturating_add(1));
    Tokens.prove(credential).await
  }
}

type CountingToolSites<'a> = ToolSites<
  GitSite<CountingTokens<'a>, Held, MockGitServices, MockLfs>,
  StubSite,
  SvnSite<CountingTokens<'a>, Held, Stores>,
>;

fn assert_auth_calls_on_refusal(
  tools: &mut CountingToolSites<'_>,
  calls: &std::cell::Cell<usize>,
  target: &str,
  headers: &[&str],
  expected: (u16, usize),
) {
  calls.set(0);
  let req = request("GET", target, headers);
  let decided = ready(tools.decide(&head(&req), false));
  let Answer::Refuse { status, .. } = decided.answer else {
    panic!("GET {target} must be refused");
  };
  assert_eq!((status.code, calls.get()), expected, "GET {target}");
}

/// Gemini Nit 2: Do send invalid-credential, missing-credential, and malformed-credential
/// requests through `ToolSites` backed by a counting authenticator. Expect: invalid credentials
/// invoke `prove()` exactly ONCE (never twice), and missing/malformed invoke `prove()` zero times.
#[test]
fn nit2_unauthenticated_tool_sites_authenticates_at_most_once() {
  let calls = std::cell::Cell::new(0usize);
  let repo: &'static Repo = Box::leak(Box::new(Repo::build()));
  let git = GitSite::new(
    REALM.to_owned(),
    ROOM,
    CountingTokens(&calls),
    Held,
    MockGitServices,
  )
  .with_lfs(MockLfs);
  let svn = SvnSite::new(
    REALM.to_owned(),
    ROOM,
    CountingTokens(&calls),
    Held,
    Stores { repo },
  );
  let mut tools = ToolSites::new(git, StubSite(421), svn, ROOM);

  for target in [
    "/repo/trunk/a.txt",
    "/r.git/info/refs?service=git-upload-pack",
  ] {
    assert_auth_calls_on_refusal(
      &mut tools,
      &calls,
      target,
      &["Authorization: Bearer wrong-token"],
      (401, 1),
    );
    assert_auth_calls_on_refusal(
      &mut tools,
      &calls,
      target,
      &["Authorization: Bearer a", "Authorization: Bearer b"],
      (400, 0),
    );
  }
}

/// Gemini Suggestion 2: Do call `status_of` for `405` and `503`. Expect: `405 Method Not Allowed`
/// and `503 Service Unavailable` are preserved instead of collapsing to `500`.
#[test]
fn suggestion2_status_of_preserves_405_and_503() {
  assert_eq!(super::status_of(405), Status::METHOD_NOT_ALLOWED);
  assert_eq!(super::status_of(503), Status::SERVICE_UNAVAILABLE);
}

/// Repository fixture granting `STRANGER` (`bob`) `PolicyRight::Read` only on `/`.
struct ReadOnlyHeld;

impl Repositories for ReadOnlyHeld {
  fn locate(&self, _name: &str) -> Located {
    Located::Here
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    use slates_db::catalog::{
      PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
    };
    if name != "repo" {
      return None;
    }
    Some(RepositoryRecord {
      index_bits: 0,
      id: REPO,
      name: "repo".to_owned(),
      tool: VcsTool::Subversion,
      format: ObjectFormat::Revisions,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules: vec![PolicyRule {
          names: PolicyNames::Paths,
          pattern: "/".to_owned(),
          right: PolicyRight::Read,
          effect: PolicyEffect::Allow,
          who: PolicyWho::AnyOf {
            entries: vec![PolicyEntry::Is {
              principal: principal(STRANGER),
            }],
          },
        }],
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }
}

fn assert_dav_reads_allowed(svn: &mut SvnSite<Tokens, ReadOnlyHeld, Stores>, reader: &str) {
  for (method, target) in [
    ("GET", "/repo/trunk/a.txt"),
    ("HEAD", "/repo/trunk/a.txt"),
    ("OPTIONS", "/repo"),
    ("PROPFIND", "/repo"),
    ("REPORT", "/repo/!svn/me"),
  ] {
    let req = request(method, target, &[reader]);
    assert!(
      matches!(ready(svn.answer(&head(&req))).answer, Answer::Serve { .. }),
      "read-only principal must be allowed {method} {target}"
    );
  }
}

fn assert_dav_writes_gated(
  svn: &mut SvnSite<Tokens, ReadOnlyHeld, Stores>,
  reader: &str,
  owner: &str,
) {
  for (method, target) in [
    ("POST", "/repo/!svn/me"),
    ("MKACTIVITY", "/repo/!svn/act/act-1"),
    ("CHECKOUT", "/repo/!svn/vcc/default"),
    ("LOCK", "/repo/trunk/a.txt"),
    ("UNLOCK", "/repo/trunk/a.txt"),
    ("PROPPATCH", "/repo/!svn/rev/1"),
    ("PUT", "/repo/!svn/txr/1-1/trunk/a.txt"),
    ("DELETE", "/repo/!svn/txr/1-1/trunk/a.txt"),
    ("MKCOL", "/repo/!svn/txr/1-1/trunk/newdir"),
    ("COPY", "/repo/!svn/rvr/1/trunk/a.txt"),
    ("MOVE", "/repo/trunk/a.txt"),
    ("MERGE", "/repo"),
  ] {
    let req = request(method, target, &[reader]);
    let Answer::Refuse { status, .. } = ready(svn.answer(&head(&req))).answer else {
      panic!("read-only principal must be refused 403 on {method} {target}");
    };
    assert_eq!(status, Status::FORBIDDEN, "{method} {target}");
    let owner_req = request(method, target, &[owner]);
    assert!(
      matches!(
        ready(svn.answer(&head(&owner_req))).answer,
        Answer::Serve { .. }
      ),
      "owner must be allowed {method} {target}"
    );
  }
}

/// Gemini Suggestion 3 (`http://` WebDAV): Do send read-side and write-side DAV methods as a
/// principal granted only `PolicyRight::Read` (and compare against the owner). Expect: read-side
/// methods (`GET`, `HEAD`, `OPTIONS`, `PROPFIND`, `REPORT`) succeed (`Serve`), while every
/// write-side DAV method (`POST !svn/me`, `MKACTIVITY`, `CHECKOUT`, `LOCK`, `UNLOCK`, `PROPPATCH`,
/// `PUT`, `DELETE`, `MKCOL`, `COPY`, `MOVE`, `MERGE`) is refused `403 Forbidden` before opening
/// any transaction or exchange.
#[test]
fn suggestion3_read_only_principal_allowed_dav_reads_and_refused_403_on_dav_writes() {
  let repo: &'static Repo = Box::leak(Box::new(Repo::build()));
  let mut svn = SvnSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    ReadOnlyHeld,
    Stores { repo },
  );
  let reader = basic("bob", STRANGER_TOKEN);
  let owner = basic("alice", OWNER_TOKEN);
  assert_dav_reads_allowed(&mut svn, &reader);
  assert_dav_writes_gated(&mut svn, &reader, &owner);
}

/// Shape: upper bound on cross-shard hops through [`ToolSites`] before failing for ping-pong.
const MAX_TOOL_SITES_HOPS: usize = 4;

/// Two-shard catalog view for testing cross-shard [`ToolSites`] routing:
/// - Shard `0` owns `"alpha.git"` (absent), `"team/app.git"` (absent), `"ghost.git"` (absent),
///   and SVN `"team"` (present).
/// - Shard `1` owns Git `"alpha"` (present), Git `"team/app"` (present), and `"ghost"` (absent).
struct TwoShardToolCatalog {
  shard: u16,
}

impl TwoShardToolCatalog {
  fn owner_of(name: &str) -> u16 {
    if name.ends_with(".git") || name == "team" {
      0
    } else {
      1
    }
  }
}

impl Repositories for TwoShardToolCatalog {
  fn locate(&self, name: &str) -> Located {
    let owner = Self::owner_of(name);
    if owner == self.shard {
      Located::Here
    } else {
      Located::Elsewhere(owner)
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    let (id, tool, format) = match (self.shard, name) {
      (0, "team") => (REPO, VcsTool::Subversion, ObjectFormat::Revisions),
      (1, "alpha") => (
        RepositoryId { bytes: [21; 16] },
        VcsTool::Git,
        ObjectFormat::Sha1,
      ),
      (1, "team/app") => (
        RepositoryId { bytes: [22; 16] },
        VcsTool::Git,
        ObjectFormat::Sha1,
      ),
      _ => return None,
    };
    Some(RepositoryRecord {
      index_bits: 0,
      id,
      name: name.to_owned(),
      tool,
      format,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules: Vec::new(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }
}

type TwoShardTools = ToolSites<
  GitSite<Tokens, TwoShardToolCatalog, MockGitServices, MockLfs>,
  StubSite,
  SvnSite<Tokens, TwoShardToolCatalog, Stores>,
>;

/// Drives `req` across simulated shards `0` and `1` through full [`ToolSites`] carrying
/// `route_stage()` across every `Answer::Move`.
fn run_two_shard_tool_sites(
  start_shard: u16,
  req: &[u8],
  repo: &'static Repo,
) -> (usize, Decided<<TwoShardTools as Site>::Exchange>) {
  let mut shard = start_shard;
  let mut stage = crate::vcs_http::RouteStage::Initial;
  for hops in 0..=MAX_TOOL_SITES_HOPS {
    let git = GitSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      TwoShardToolCatalog { shard },
      MockGitServices,
    )
    .with_lfs(MockLfs);
    let svn = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      TwoShardToolCatalog { shard },
      Stores { repo },
    );
    let mut tools = ToolSites::new(git, StubSite(421), svn, ROOM);
    tools.set_route_stage(stage);
    let decided = ready(tools.decide(&head(req), false));
    match decided.answer {
      Answer::Move { shard: next } => {
        stage = tools.route_stage();
        shard = next;
      }
      _ => return (hops, decided),
    }
  }
  panic!(
    "ToolSites cross-shard routing ping-ponged past {MAX_TOOL_SITES_HOPS} hops from shard {start_shard}"
  );
}

fn assert_two_shard_git_alias_serves(req: &[u8], repo: &'static Repo, label: &str) {
  for start in [0_u16, 1_u16] {
    let (hops, decided) = run_two_shard_tool_sites(start, req, repo);
    assert!(hops <= 2, "{label} from shard {start} took {hops} hops");
    assert!(matches!(
      decided.answer,
      Answer::Serve {
        exchange: ToolExchange::Git(_),
        ..
      }
    ));
  }
}

/// Blocker 1 + Blocker 2 end-to-end across two shards in [`ToolSites`]:
/// Do send single-segment LFS alias `POST /alpha.git/info/lfs/objects/batch`, multi-segment LFS
/// alias `PUT /team/app.git/info/lfs/objects/<64hex>` while SVN `"team"` exists on Shard 0, and
/// absent `POST /ghost.git/info/lfs/objects/batch` from both Shard 0 and Shard 1.
/// Expect: every request terminates in `<= 2` moves with zero ping-pong, `"alpha.git"` and
/// `"team/app.git"` serve via `ToolExchange::Git`, and `"ghost.git"` refuses `404`.
#[test]
fn blocker2_tool_sites_cross_shard_lfs_dot_git_alias_terminates_without_ping_pong() {
  let repo: &'static Repo = Box::leak(Box::new(repo_with_spoofed_git_paths()));
  let owner = basic("alice", OWNER_TOKEN);
  let lfs_headers = [
    owner.as_str(),
    "Accept: application/vnd.git-lfs+json",
    "Content-Type: application/vnd.git-lfs+json",
  ];
  let alpha_req = request("POST", "/alpha.git/info/lfs/objects/batch", &lfs_headers);
  assert_two_shard_git_alias_serves(&alpha_req, repo, "alpha.git");

  let nested_put_target = format!("/team/app.git/info/lfs/objects/{LFS_OID_HEX}");
  let nested_req = request("PUT", &nested_put_target, &[&owner]);
  assert_two_shard_git_alias_serves(&nested_req, repo, "team/app.git");

  let ghost_req = request("POST", "/ghost.git/info/lfs/objects/batch", &lfs_headers);
  let (hops, decided) = run_two_shard_tool_sites(1, &ghost_req, repo);
  assert!(hops <= 2, "ghost.git took {hops} hops");
  let Answer::Refuse { status, .. } = decided.answer else {
    panic!("ghost.git must refuse 404");
  };
  assert_eq!(status, Status::NOT_FOUND);
}

fn assert_unauthenticated_401_with_challenge(
  tools: &mut RealToolSites,
  method: &str,
  target: &str,
) {
  let req = request(method, target, &[]);
  let decided = ready(tools.decide(&head(&req), false));
  assert!(!decided.proven, "{method} {target}");
  let Answer::Refuse { status, fields } = decided.answer else {
    panic!("{method} {target} must refuse 401");
  };
  assert_eq!(status.code, 401, "{method} {target}");
  assert!(
    fields
      .iter()
      .any(|(name, _)| name.eq_ignore_ascii_case(b"WWW-Authenticate")),
    "{method} {target} must carry WWW-Authenticate"
  );
}

/// Auth-before-existence parity with `?cmd=capabilities`: Do send unauthenticated `GET`,
/// `PROPFIND`, and Git `info/refs?service=git-upload-pack&cmd=capabilities` across nonexistent,
/// SVN, Git, and Hg repositories. Expect: identical `401 Unauthorized` with `WWW-Authenticate`
/// across all four repository states, leaking neither existence nor tool.
#[test]
fn suggestion1_unauthenticated_cmd_query_preserves_401_parity_across_all_repo_states() {
  let mut tools = real_tool_sites_with_suffix_files();
  let probes = [
    ("GET", "/trunk/hello.txt?cmd=capabilities"),
    ("PROPFIND", "?cmd=capabilities"),
    ("GET", "/info/refs?service=git-upload-pack&cmd=capabilities"),
  ];
  for (method, suffix) in probes {
    for repo_name in ["no-such", "repo", "r.git", "hg"] {
      let target = format!("/{repo_name}{suffix}");
      assert_unauthenticated_401_with_challenge(&mut tools, method, &target);
    }
  }
}

/// Shape: SVN-planted spoof files matching every Git/LFS suffix tested in Blocker 1.
const HG_SHADOW_SPOOF_FILES: &[(&str, &[u8])] = &[
  ("/HEAD", b"SPOOFED_SVN_HEAD\n"),
  ("/info/refs", b"SPOOFED_SVN_REFS\n"),
  ("/info/lfs/locks", b"SPOOFED_SVN_LFS_LOCKS\n"),
  ("/team/HEAD", b"SPOOFED_SVN_ORG_TEAM_HEAD\n"),
];

fn repo_with_hg_shadow_spoof_files() -> Repo {
  let dirs = ["/info", "/info/lfs", "/team"];
  let mut changes: Vec<ChangedPath> = dirs
    .iter()
    .map(|path| added(path, NodeKind::Directory, None, None))
    .collect();
  let mut tree_r1 = BTreeMap::from([("/".to_owned(), true)]);
  for dir in dirs {
    tree_r1.insert(dir.to_owned(), true);
  }
  let mut texts = BTreeMap::new();
  for (path, bytes) in HG_SHADOW_SPOOF_FILES {
    let text = text_of(bytes);
    texts.insert(text.identity, bytes.to_vec());
    changes.push(added(path, NodeKind::File, Some(text), None));
    tree_r1.insert((*path).to_owned(), false);
  }
  let mut index = Index::new();
  index
    .append(
      RevisionRecord {
        transaction: "0-1".to_owned(),
        changes,
      },
      usize::try_from(ROOM).unwrap(),
    )
    .unwrap();
  let date = |value: &str| (b"svn:date".to_vec(), value.as_bytes().to_vec());
  Repo {
    index,
    trees: vec![BTreeMap::from([("/".to_owned(), true)]), tree_r1],
    lists: BTreeMap::new(),
    texts,
    revisions: vec![
      vec![date("2026-11-18T00:00:00.000000Z")],
      vec![
        (b"svn:author".to_vec(), b"alice".to_vec()),
        date(DATE),
        (b"svn:log".to_vec(), b"spoof hg git suffixes".to_vec()),
      ],
    ],
    locks: LockTable::new(),
    authz: Authz::parse(AUTHZ, None, authz::Bounds::of(AUTHZ, None)).unwrap(),
  }
}

/// Multi-shard catalog spanning 8 distinct shards to test multi-segment Mercurial repos ending in
/// Git/LFS suffixes, Git/SVN coexistence, and strictly monotonic cross-shard hops.
struct EightShardHgShadowCatalog {
  shard: u16,
}

impl EightShardHgShadowCatalog {
  fn owner_of(name: &str) -> u16 {
    match name {
      "team/HEAD" | "team/info/refs" | "team/info/lfs/locks" | "team/git-upload-pack" => 0,
      "org/team/HEAD" | "team/missing.git/info/lfs/objects/batch" => 1,
      "gprefix/HEAD" | "team/missing.git" => 2,
      "ns/app/HEAD" | "team/missing" => 3,
      "team" | "org" | "plain" => 4,
      "gprefix" | "team/app" => 5,
      "ns/app" => 6,
      _ => 7,
    }
  }
}

impl Repositories for EightShardHgShadowCatalog {
  fn locate(&self, name: &str) -> Located {
    let owner = Self::owner_of(name);
    if owner == self.shard {
      Located::Here
    } else {
      Located::Elsewhere(owner)
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    if Self::owner_of(name) != self.shard {
      return None;
    }
    let (id_byte, tool, format) = match name {
      "team" | "org" | "plain" => (0, VcsTool::Subversion, ObjectFormat::Revisions),
      "gprefix" | "ns/app" | "team/app" => (31, VcsTool::Git, ObjectFormat::Sha1),
      "team/HEAD"
      | "team/info/refs"
      | "team/info/lfs/locks"
      | "team/git-upload-pack"
      | "org/team/HEAD"
      | "gprefix/HEAD"
      | "ns/app/HEAD" => (32, VcsTool::Mercurial, ObjectFormat::Sha1),
      _ => return None,
    };
    let id = if id_byte == 0 {
      REPO
    } else {
      RepositoryId {
        bytes: [id_byte; 16],
      }
    };
    Some(RepositoryRecord {
      index_bits: 0,
      id,
      name: name.to_owned(),
      tool,
      format,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules: Vec::new(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }
}

/// Shape: upper bound on cross-shard hops across the 6 monotonic `RouteStage` levels.
const MAX_EIGHT_SHARD_HOPS: usize = 6;

/// Minimal Mercurial site stub backed by `EightShardHgShadowCatalog` that mirrors real
/// `HgSite`'s cross-shard `locate`/`find` (`Move` -> `421` marker for Hg -> `404` if absent).
struct CatalogHgStub(EightShardHgShadowCatalog);

impl Site for CatalogHgStub {
  type Exchange = StubExchange;

  async fn decide(&mut self, head: &Head<'_>, _secure: bool) -> Decided<Self::Exchange> {
    let Some(name) = crate::vcs_http::hg::wire_repo_candidate(head, ROOM) else {
      return Decided {
        answer: Answer::Refuse {
          status: Status::NOT_FOUND,
          fields: Vec::new(),
        },
        proven: true,
      };
    };
    if let Located::Elsewhere(shard) = self.0.locate(&name) {
      return Decided {
        answer: Answer::Move { shard },
        proven: true,
      };
    }
    let status = if self
      .0
      .find(&name)
      .is_some_and(|record| record.tool == VcsTool::Mercurial)
    {
      Status {
        code: 421,
        reason: "HgMatched",
      }
    } else {
      Status::NOT_FOUND
    };
    Decided {
      answer: Answer::Refuse {
        status,
        fields: Vec::new(),
      },
      proven: true,
    }
  }
}

type EightShardTools = ToolSites<
  GitSite<Tokens, EightShardHgShadowCatalog, MockGitServices, MockLfs>,
  CatalogHgStub,
  SvnSite<Tokens, EightShardHgShadowCatalog, Stores>,
>;

fn run_eight_shard_tool_sites(
  start_shard: u16,
  req: &[u8],
  repo: &'static Repo,
) -> (usize, Decided<<EightShardTools as Site>::Exchange>) {
  let mut shard = start_shard;
  let mut stage = crate::vcs_http::RouteStage::Initial;
  for hops in 0..=MAX_EIGHT_SHARD_HOPS {
    let git = GitSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      EightShardHgShadowCatalog { shard },
      MockGitServices,
    )
    .with_lfs(MockLfs);
    let svn = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      EightShardHgShadowCatalog { shard },
      Stores { repo },
    );
    let mut tools = ToolSites::new(
      git,
      CatalogHgStub(EightShardHgShadowCatalog { shard }),
      svn,
      ROOM,
    );
    tools.set_route_stage(stage);
    let decided = ready(tools.decide(&head(req), false));
    match decided.answer {
      Answer::Move { shard: next } => {
        stage = tools.route_stage();
        shard = next;
      }
      _ => {
        assert_eq!(
          tools.route_stage(),
          crate::vcs_http::RouteStage::Initial,
          "terminal decision must reset route_stage to Initial"
        );
        return (hops, decided);
      }
    }
  }
  panic!(
    "ToolSites cross-shard routing exceeded {MAX_EIGHT_SHARD_HOPS} hops from shard {start_shard}"
  );
}

fn assert_eight_shard_hg_suffixes(repo: &'static Repo, owner: &str) {
  for (method, target) in [
    ("GET", "/team/HEAD?cmd=capabilities"),
    ("GET", "/team/info/refs?cmd=capabilities"),
    ("GET", "/team/info/lfs/locks?cmd=capabilities"),
    ("GET", "/team/git-upload-pack?cmd=capabilities"),
    ("POST", "/team/git-upload-pack?cmd=unbundle"),
    ("GET", "/org/team/HEAD?cmd=capabilities"),
    ("GET", "/gprefix/HEAD?cmd=capabilities"),
    ("GET", "/ns/app/HEAD?cmd=capabilities"),
  ] {
    let req = request(method, target, &[owner]);
    let (_hops, decided) = run_eight_shard_tool_sites(7, &req, repo);
    assert!(
      matches!(decided.answer, Answer::Refuse { status, .. } if status.code == 421),
      "{method} {target} must route to HgSite (421), never shadowed by SVN/Git"
    );
  }
}

fn assert_eight_shard_coexistence_and_missing(repo: &'static Repo, owner: &str) {
  let git_with_cmd = request(
    "GET",
    "/team/app/info/refs?service=git-upload-pack&cmd=capabilities",
    &[owner],
  );
  let (_hops, decided) = run_eight_shard_tool_sites(7, &git_with_cmd, repo);
  assert!(
    matches!(
      decided.answer,
      Answer::Serve {
        exchange: ToolExchange::Git(_),
        ..
      }
    ),
    "Git team/app must still serve when no Hg team/app/info/refs exists"
  );

  let git_dumb = request("GET", "/ns/app/HEAD", &[owner]);
  let (_hops, decided) = run_eight_shard_tool_sites(7, &git_dumb, repo);
  assert!(
    matches!(decided.answer, Answer::Refuse { status, .. } if status.code == 403),
    "non-cmd GET /ns/app/HEAD must stay on GitSite (403 DumbProtocol)"
  );

  let svn_fallback = request("GET", "/plain/HEAD?cmd=capabilities", &[owner]);
  let (_hops, decided) = run_eight_shard_tool_sites(7, &svn_fallback, repo);
  assert!(
    matches!(
      decided.answer,
      Answer::Serve {
        exchange: ToolExchange::Svn(_),
        ..
      }
    ),
    "SVN plain/HEAD?cmd=capabilities must serve from SvnSite when no Hg plain/HEAD exists"
  );
}

fn assert_eight_shard_missing_lfs_bounded(repo: &'static Repo, owner: &str) {
  let lfs_headers = [
    owner,
    "Accept: application/vnd.git-lfs+json",
    "Content-Type: application/vnd.git-lfs+json",
  ];
  for target in [
    "/team/missing.git/info/lfs/objects/batch",
    "/team/missing.git/info/lfs/objects/batch?cmd=capabilities",
  ] {
    let req = request("POST", target, &lfs_headers);
    let (hops, decided) = run_eight_shard_tool_sites(7, &req, repo);
    assert!(hops <= MAX_EIGHT_SHARD_HOPS, "{target} took {hops} hops");
    assert!(
      matches!(decided.answer, Answer::Refuse { status, .. } if status == Status::NOT_FOUND),
      "{target} must terminate 404 without livelock"
    );
  }
}

/// Round-4 Blocker 1: Do route 2/3/4-segment Mercurial repos ending in Git/LFS suffixes
/// (`team/HEAD`, `team/info/refs`, `team/info/lfs/locks`, `team/git-upload-pack`, `org/team/HEAD`,
/// `gprefix/HEAD`, `ns/app/HEAD`), Git smart/dumb coexistences, SVN fallback (`plain/HEAD`), and
/// absent `team/missing.git/info/lfs/objects/batch` across 8 distinct shards. Expect: every
/// registered Hg repo dispatches to `HgSite` (`421` stub), Git smart/dumb routes stay on `GitSite`,
/// SVN fallback serves SVN `/HEAD`, and missing LFS paths terminate `404` within bounded hops.
#[test]
fn round4_blocker1_multi_segment_hg_git_suffixes_and_eight_shard_monotonicity() {
  let repo: &'static Repo = Box::leak(Box::new(repo_with_hg_shadow_spoof_files()));
  let owner = basic("alice", OWNER_TOKEN);
  assert_eight_shard_hg_suffixes(repo, &owner);
  assert_eight_shard_coexistence_and_missing(repo, &owner);
  assert_eight_shard_missing_lfs_bounded(repo, &owner);
}

/// Round-4 Suggestion 1: Do send `POST /repo/%21svn/me` (percent-encoded `!svn`) through
/// `ToolSites` as the owner and unauthenticated. Expect: owner dispatches to `ToolExchange::Svn`
/// (identical to `POST /repo/!svn/me`, never `404` via `GitSite`) and unauthenticated gets `401`.
#[test]
fn round4_suggestion1_percent_encoded_special_segment_routes_to_svn() {
  let mut tools = real_tool_sites_with_suffix_files();
  let owner = basic("alice", OWNER_TOKEN);
  let req = request(
    "POST",
    "/repo/%21svn/me",
    &[&owner, "Content-Type: application/vnd.svn-skel"],
  );
  assert!(
    matches!(
      ready(tools.decide(&head(&req), false)).answer,
      Answer::Serve {
        exchange: ToolExchange::Svn(_),
        ..
      }
    ),
    "POST /repo/%21svn/me must route to SvnSite"
  );
  assert_unauthenticated_401_with_challenge(&mut tools, "POST", "/repo/%21svn/me");
}

/// Configurable policy fixture for HTTP WebDAV `PolicyEffect::Deny` and per-path authz tests.
struct PolicyHeld {
  rules: Vec<slates_db::catalog::PolicyRule>,
}

impl Repositories for PolicyHeld {
  fn locate(&self, _name: &str) -> Located {
    Located::Here
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    if name != "repo" {
      return None;
    }
    Some(RepositoryRecord {
      index_bits: 0,
      id: REPO,
      name: "repo".to_owned(),
      tool: VcsTool::Subversion,
      format: ObjectFormat::Revisions,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules: self.rules.clone(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }
}

fn svn_site_with_rules(
  repo: &'static Repo,
  rules: Vec<slates_db::catalog::PolicyRule>,
) -> SvnSite<Tokens, PolicyHeld, Stores> {
  SvnSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    PolicyHeld { rules },
    Stores { repo },
  )
}

fn assert_dav_status(
  svn: &mut SvnSite<Tokens, PolicyHeld, Stores>,
  auth: &str,
  method: &str,
  target: &str,
  expected_serve: bool,
) {
  let req = request(method, target, &[auth]);
  let answer = ready(svn.answer(&head(&req))).answer;
  if expected_serve {
    assert!(
      matches!(answer, Answer::Serve { .. }),
      "{method} {target} must be allowed"
    );
  } else {
    let Answer::Refuse { status, .. } = answer else {
      panic!("{method} {target} must be refused 403");
    };
    assert_eq!(status, Status::FORBIDDEN, "{method} {target}");
  }
}

/// Round-4 Blocker 2 + Suggestion 2 (HTTP WebDAV `PolicyEffect::Deny`, per-path `Deny`,
/// subpath `Allow` under root `Deny`, `Submit`-only, and owner `Deny Submit`): Do drive `SvnSite`
/// across all six policy shapes. Expect: `Deny Read /` and `Submit`-only refuse all methods `403`;
/// `Deny Submit /` (non-owner and owner) permits reads and refuses all writes `403`; per-path
/// `Deny Read /secret` refuses `GET`/`PROPFIND`/`!svn/rvr` under `/secret` while allowing `/trunk`;
/// subpath `Allow Read /trunk` under root `Deny Read /` allows `OPTIONS /repo` and `/trunk` reads
/// while refusing `/secret`.
#[test]
fn round4_blocker2_http_webdav_enforces_deny_rules_per_path_and_submit_only() {
  use slates_db::catalog::{
    PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
  };
  let repo: &'static Repo = Box::leak(Box::new(Repo::build()));
  let stranger = basic("bob", STRANGER_TOKEN);
  let owner = basic("alice", OWNER_TOKEN);
  let only = |uid: u32| PolicyWho::AnyOf {
    entries: vec![PolicyEntry::Is {
      principal: principal(uid),
    }],
  };
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect, who: PolicyWho| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who,
  };

  // 1. [Allow Read / Anyone, Deny Read / STRANGER] -> 403 on all reads & writes.
  let mut deny_read = svn_site_with_rules(
    repo,
    vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule("/", PolicyRight::Read, PolicyEffect::Deny, only(STRANGER)),
    ],
  );
  for (m, t) in [
    ("GET", "/repo/trunk/a.txt"),
    ("OPTIONS", "/repo"),
    ("PROPFIND", "/repo"),
    ("REPORT", "/repo/!svn/me"),
    ("POST", "/repo/!svn/me"),
  ] {
    assert_dav_status(&mut deny_read, &stranger, m, t, false);
  }

  // 2. [Allow Read / Anyone, Allow Submit / Anyone, Deny Submit / STRANGER] -> reads ok, writes 403.
  let mut deny_write = svn_site_with_rules(
    repo,
    vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule(
        "/",
        PolicyRight::Submit,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule("/", PolicyRight::Submit, PolicyEffect::Deny, only(STRANGER)),
    ],
  );
  assert_dav_status(&mut deny_write, &stranger, "GET", "/repo/trunk/a.txt", true);
  for (m, t) in [
    ("POST", "/repo/!svn/me"),
    ("MKACTIVITY", "/repo/!svn/act/a1"),
    ("LOCK", "/repo/trunk/a.txt"),
    ("UNLOCK", "/repo/trunk/a.txt"),
    ("PROPPATCH", "/repo/!svn/rev/1"),
    ("MERGE", "/repo"),
  ] {
    assert_dav_status(&mut deny_write, &stranger, m, t, false);
  }

  // 3. Submit-only [Allow Submit / STRANGER] (no Read) -> 403 on both reads & writes.
  let mut submit_only = svn_site_with_rules(
    repo,
    vec![rule(
      "/",
      PolicyRight::Submit,
      PolicyEffect::Allow,
      only(STRANGER),
    )],
  );
  assert_dav_status(
    &mut submit_only,
    &stranger,
    "GET",
    "/repo/trunk/a.txt",
    false,
  );
  assert_dav_status(&mut submit_only, &stranger, "POST", "/repo/!svn/me", false);

  // 4. Owner with explicit Deny Submit / owner -> reads ok, writes 403.
  let mut owner_ro = svn_site_with_rules(
    repo,
    vec![rule(
      "/",
      PolicyRight::Submit,
      PolicyEffect::Deny,
      only(OWNER),
    )],
  );
  assert_dav_status(&mut owner_ro, &owner, "GET", "/repo/trunk/a.txt", true);
  assert_dav_status(&mut owner_ro, &owner, "POST", "/repo/!svn/me", false);

  // 5. Per-path Deny Read /secret -> /trunk ok, /secret + !svn/rvr/1/secret 403.
  let mut path_deny = svn_site_with_rules(
    repo,
    vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule(
        "/secret",
        PolicyRight::Read,
        PolicyEffect::Deny,
        PolicyWho::Anyone,
      ),
    ],
  );
  assert_dav_status(&mut path_deny, &stranger, "GET", "/repo/trunk/a.txt", true);
  assert_dav_status(
    &mut path_deny,
    &stranger,
    "GET",
    "/repo/secret/b.txt",
    false,
  );
  assert_dav_status(
    &mut path_deny,
    &stranger,
    "GET",
    "/repo/!svn/rvr/1/secret/b.txt",
    false,
  );
  assert_dav_status(&mut path_deny, &stranger, "PROPFIND", "/repo/secret", false);

  // 6. Subpath Allow /trunk under root Deny / -> OPTIONS + /trunk ok, /secret 403.
  let mut sub_allow = svn_site_with_rules(
    repo,
    vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Deny,
        PolicyWho::Anyone,
      ),
      rule(
        "/trunk",
        PolicyRight::Read,
        PolicyEffect::Allow,
        only(STRANGER),
      ),
    ],
  );
  assert_dav_status(&mut sub_allow, &stranger, "OPTIONS", "/repo", true);
  assert_dav_status(&mut sub_allow, &stranger, "GET", "/repo/trunk/a.txt", true);
  assert_dav_status(
    &mut sub_allow,
    &stranger,
    "GET",
    "/repo/!svn/rvr/1/trunk/a.txt",
    true,
  );
  assert_dav_status(
    &mut sub_allow,
    &stranger,
    "GET",
    "/repo/secret/b.txt",
    false,
  );
}

/// Revision 1 for the Blocker-2 DAV per-path read-rule test: `/pub/ok.txt`, `/pub/secret/vault.txt`,
/// `/secret/top.txt`, and `/trunk/ok.txt`.
fn dav_deny_revision() -> slates_svn::commit::revision::Revision {
  let ok = b"public-ok\n";
  let vault = b"TOP-SECRET-VAULT\n";
  let root_secret = b"TOP-SECRET-ROOT\n";
  let trunk_ok = b"trunk-ok\n";
  slates_svn::commit::revision::Revision {
    head: 0,
    record: RevisionRecord {
      transaction: "0-1".to_owned(),
      changes: vec![
        added_row("/pub", NodeKind::Directory, None),
        added_row("/pub/ok.txt", NodeKind::File, Some(ok)),
        added_row("/pub/secret", NodeKind::Directory, None),
        added_row("/pub/secret/vault.txt", NodeKind::File, Some(vault)),
        added_row("/secret", NodeKind::Directory, None),
        added_row("/secret/top.txt", NodeKind::File, Some(root_secret)),
        added_row("/trunk", NodeKind::Directory, None),
        added_row("/trunk/ok.txt", NodeKind::File, Some(trunk_ok)),
      ],
    },
    properties: BTreeMap::from([
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:date".to_vec(), DATE.as_bytes().to_vec()),
      (
        b"svn:log".to_vec(),
        b"seed secret and public trees".to_vec(),
      ),
    ]),
    contents: [
      (blake(ok), ok.to_vec()),
      (blake(vault), vault.to_vec()),
      (blake(root_secret), root_secret.to_vec()),
      (blake(trunk_ok), trunk_ok.to_vec()),
    ]
    .into_iter()
    .collect(),
    stored: BTreeMap::new(),
    lock_entries: Vec::new(),
  }
}

/// Runs one HTTP request `(method, target, extra_headers, body)` against the live shard's
/// `SvnSite` (`ShardRepositories` + `ServedRecords`) and returns `(status_code, body_utf8)`.
async fn run_live_dav(
  method: &str,
  target: &str,
  extra_headers: &[&str],
  body: &[u8],
) -> (u16, String) {
  let mut site = SvnSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    super::super::daemon_edge::ShardRepositories,
    ServedRecords,
  );
  let raw = request(method, target, extra_headers);
  let decided = site.answer(&head(&raw)).await;
  match decided.answer {
    Answer::Refuse { status, .. } => (status.code, String::new()),
    Answer::RefuseWithBody { status, body, .. } => {
      (status.code, String::from_utf8_lossy(&body).into_owned())
    }
    Answer::Serve { mut exchange, .. } => {
      if !body.is_empty() {
        exchange.body(body).await.unwrap();
      }
      exchange.body_end(ClientGone::never()).await.unwrap();
      let status = exchange.reply_status().code;
      let mut out = Vec::new();
      while exchange.reply(&mut out, ClientGone::never()).await.unwrap() {}
      (status, String::from_utf8_lossy(&out).into_owned())
    }
    Answer::Move { shard } => panic!("unexpected shard move to {shard}"),
  }
}

fn ipc_path_rule(
  pattern: &str,
  right: slates_ipc::protocol::PolicyRight,
  effect: slates_ipc::protocol::PolicyEffect,
  who: slates_ipc::protocol::PolicyWho,
) -> slates_ipc::protocol::PolicyRule {
  slates_ipc::protocol::PolicyRule {
    names: slates_ipc::protocol::PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who,
  }
}

fn set_repo_policy_on_first(
  daemon: &crate::Daemon,
  name: &str,
  read: u64,
  rules: Vec<slates_ipc::protocol::PolicyRule>,
) {
  let owner = daemon_owner();
  let repo = name.to_owned();
  let reply = crate::daemon::observe_first(daemon, move |state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner,
      slates_ipc::protocol::RequestBody::SetRepositoryPolicy {
        repository: repo,
        read,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  });
  assert_eq!(reply, slates_ipc::protocol::ReplyBody::Acknowledged);
}

fn dav_update_report_body(src_path: &str) -> String {
  format!(
    "<S:update-report send-all=\"true\" xmlns:S=\"svn:\">\
     <S:src-path>{src_path}</S:src-path>\
     <S:target-revision>1</S:target-revision>\
     <S:entry rev=\"0\" start-empty=\"true\"></S:entry>\
     </S:update-report>"
  )
}

fn assert_dav_checkout_hides_denied(res: &(u16, String)) {
  assert_eq!(res.0, 200, "REPORT !svn/me checkout: {}", res.1);
  assert!(res.1.contains("ok.txt"), "public file missing: {}", res.1);
  assert!(
    !res.1.contains("TOP-SECRET"),
    "REPORT !svn/me leaked secret bytes: {}",
    res.1
  );
  assert!(
    !res.1.contains("vault.txt"),
    "REPORT !svn/me leaked denied paths: {}",
    res.1
  );
}

fn assert_dav_vcc_denied_root(res: &(u16, String)) {
  assert_eq!(
    res.0, 403,
    "REPORT !svn/vcc/default on /secret must be 403: {}",
    res.1
  );
  assert!(
    res.1.contains("220000"),
    "REPORT !svn/vcc/default must carry SVN_ERR_AUTHZ_ROOT_UNREADABLE: {}",
    res.1
  );
  assert!(
    !res.1.contains("TOP-SECRET"),
    "vcc leaked secret: {}",
    res.1
  );
}

fn assert_dav_propfind_hides_secret(res: &(u16, String), expected: &str, label: &str) {
  assert_eq!(res.0, 207, "{label} status: {}", res.1);
  assert!(res.1.contains(expected), "{label} missing entry: {}", res.1);
  assert!(!res.1.contains("secret"), "{label} leaked: {}", res.1);
}

fn assert_dav_log_hides_denied(res: &(u16, String)) {
  assert_eq!(res.0, 200, "REPORT log-report status: {}", res.1);
  assert!(
    res.1.contains("/pub/ok.txt"),
    "REPORT log-report missing allowed path: {}",
    res.1
  );
  assert!(
    !res.1.contains("/secret"),
    "REPORT log-report leaked /secret: {}",
    res.1
  );
  assert!(
    !res.1.contains("/pub/secret"),
    "REPORT log-report leaked /pub/secret: {}",
    res.1
  );
}

fn assert_dav_per_path_deny_checks(daemon: &crate::Daemon, name: &str) {
  let stranger = basic("bob", STRANGER_TOKEN);
  let update_root = dav_update_report_body(&format!("/{name}"));
  let update_secret = dav_update_report_body(&format!("/{name}/secret"));
  let me_target = format!("/{name}/!svn/me");
  let vcc_target = format!("/{name}/!svn/vcc/default");
  let root_target = format!("/{name}");
  let pub_target = format!("/{name}/pub");
  let (me_res, vcc_res, ls_root, ls_pub, log_res) = crate::test_store::run_on_first(
    daemon,
    move || async move {
      let auth = [stranger.as_str()];
      let depth1 = [stranger.as_str(), "Depth: 1"];
      let me = run_live_dav("REPORT", &me_target, &auth, update_root.as_bytes()).await;
      let vcc = run_live_dav("REPORT", &vcc_target, &auth, update_secret.as_bytes()).await;
      let pf_root = run_live_dav("PROPFIND", &root_target, &depth1, PROPFIND_KIND).await;
      let pf_pub = run_live_dav("PROPFIND", &pub_target, &depth1, PROPFIND_KIND).await;
      let log = run_live_dav("REPORT", &root_target, &auth, LOG_EVERY).await;
      (me, vcc, pf_root, pf_pub, log)
    },
    std::time::Duration::from_secs(60),
  );
  assert_dav_checkout_hides_denied(&me_res);
  assert_dav_vcc_denied_root(&vcc_res);
  assert_dav_propfind_hides_secret(&ls_root, "/pub/", "PROPFIND /");
  assert_dav_propfind_hides_secret(&ls_pub, "ok.txt", "PROPFIND /pub");
  assert_dav_log_hides_denied(&log_res);
}

fn assert_dav_subpath_allow_and_disjoint(daemon: &crate::Daemon, name: &str) {
  let stranger = basic("bob", STRANGER_TOKEN);
  let update_trunk = format!(
    "<S:update-report send-all=\"true\" xmlns:S=\"svn:\">\
     <S:src-path>/{name}/trunk</S:src-path>\
     <S:target-revision>1</S:target-revision>\
     <S:entry rev=\"1\" start-empty=\"true\"></S:entry>\
     </S:update-report>"
  );
  let trunk_target = format!("/{name}/trunk");
  let me_target = format!("/{name}/!svn/me");
  let (opt_res, co_res) = crate::test_store::run_on_first(
    daemon,
    move || async move {
      let auth = [stranger.as_str()];
      let opt = run_live_dav("OPTIONS", &trunk_target, &auth, b"").await;
      let co = run_live_dav("REPORT", &me_target, &auth, update_trunk.as_bytes()).await;
      (opt, co)
    },
    std::time::Duration::from_secs(60),
  );
  assert_eq!(opt_res.0, 200, "OPTIONS /trunk under Allow Read /trunk");
  assert_eq!(co_res.0, 200, "REPORT !svn/me /trunk: {}", co_res.1);
  assert!(
    co_res.1.contains("ok.txt"),
    "trunk checkout missing ok.txt: {}",
    co_res.1
  );
}

/// Round-4 Blocker 2 (HTTP WebDAV per-path `Deny Read` through real `ServedRecords`): Do serve
/// `REPORT /!svn/me` (`svn checkout`), `REPORT /!svn/vcc/default` targeting `/secret`,
/// `PROPFIND Depth: 1` on `/` and `/pub`, and `REPORT log-report` under `[Allow Read / Anyone,
/// Deny Read /secret STRANGER, Deny Read /pub/secret STRANGER]`, then test `[Deny Read /,
/// Allow Read /trunk]` checkout of `/trunk` and disjoint `[Allow Read /pub, Allow Submit /trunk]`
/// `POST /!svn/me`. Expect: zero denied paths or secret bytes leak on any DAV verb, subpath
/// `/trunk` checkout succeeds, and disjoint `POST /!svn/me` is refused `403`.
#[test]
fn round4_blocker2_http_dav_reports_and_propfind_enforce_per_path_deny_read() {
  use slates_ipc::protocol::{PolicyEffect, PolicyEntry, PolicyRight, PolicyWho};
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let name = "davdeny";
  let id = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let asked = (
        name,
        slates_ipc::protocol::VcsTool::Subversion,
        slates_ipc::protocol::ObjectFormat::Revisions,
        "main",
      );
      let (id, _) = crate::test_store::created(&daemon_owner(), asked).await;
      let committed = crate::repository::svn_commit::tests::commit(
        (&daemon_owner(), id),
        dav_deny_revision(),
        None,
      )
      .await;
      assert!(committed.is_ok(), "{committed:?}");
      id
    },
    std::time::Duration::from_secs(60),
  );
  let _ = id;
  let only_stranger = PolicyWho::AnyOf {
    entries: vec![PolicyEntry::Is {
      principal: slates_ipc::protocol::Principal::Uid {
        host: 0,
        uid: STRANGER,
      },
    }],
  };
  set_repo_policy_on_first(
    &daemon,
    name,
    0,
    vec![
      ipc_path_rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      ipc_path_rule(
        "/secret",
        PolicyRight::Read,
        PolicyEffect::Deny,
        only_stranger.clone(),
      ),
      ipc_path_rule(
        "/pub/secret",
        PolicyRight::Read,
        PolicyEffect::Deny,
        only_stranger.clone(),
      ),
    ],
  );
  assert_dav_per_path_deny_checks(&daemon, name);

  set_repo_policy_on_first(
    &daemon,
    name,
    1,
    vec![
      ipc_path_rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Deny,
        only_stranger.clone(),
      ),
      ipc_path_rule(
        "/trunk",
        PolicyRight::Read,
        PolicyEffect::Allow,
        only_stranger.clone(),
      ),
    ],
  );
  assert_dav_subpath_allow_and_disjoint(&daemon, name);

  set_repo_policy_on_first(
    &daemon,
    name,
    2,
    vec![
      ipc_path_rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Deny,
        only_stranger.clone(),
      ),
      ipc_path_rule(
        "/pub",
        PolicyRight::Read,
        PolicyEffect::Allow,
        only_stranger.clone(),
      ),
      ipc_path_rule(
        "/",
        PolicyRight::Submit,
        PolicyEffect::Deny,
        only_stranger.clone(),
      ),
      ipc_path_rule(
        "/trunk",
        PolicyRight::Submit,
        PolicyEffect::Allow,
        only_stranger,
      ),
    ],
  );
  let stranger = basic("bob", STRANGER_TOKEN);
  let post_target = format!("/{name}/!svn/me");
  let (post_status, _) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      run_live_dav(
        "POST",
        &post_target,
        &[stranger.as_str()],
        b"( create-txn ( ) )",
      )
      .await
    },
    std::time::Duration::from_secs(60),
  );
  daemon.stop();
  assert_eq!(
    post_status, 403,
    "disjoint Read/Submit POST /!svn/me must be 403"
  );
}

/// `Repositories` implementation backed directly by the active shard's live catalog.
#[derive(Clone, Copy)]
struct ShardCatalogRepos;

impl Repositories for ShardCatalogRepos {
  fn locate(&self, _name: &str) -> Located {
    Located::Here
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    crate::state::with_state(|state| {
      state
        .db
        .partition()
        .repositories()
        .repository_named(name)
        .cloned()
    })
    .flatten()
  }
}

/// Runs one HTTP request against `site` inside an async shard task, returning `(status, body)`.
async fn drive_shard_http<S: SvnStores + Clone>(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, S>,
  method: &str,
  target: &str,
  headers: &[&str],
  body: &[u8],
) -> (Status, String) {
  let req = request(method, target, headers);
  match site.answer(&head(&req)).await.answer {
    Answer::Serve { mut exchange, .. } => {
      let mut out = Vec::new();
      if !body.is_empty() {
        exchange.body(body).await.unwrap();
      }
      exchange.body_end(ClientGone::never()).await.unwrap();
      while exchange.reply(&mut out, ClientGone::never()).await.unwrap() {}
      (exchange.reply_status(), String::from_utf8(out).unwrap())
    }
    Answer::Refuse { status, .. } => (status, String::new()),
    Answer::RefuseWithBody { status, body, .. } => {
      (status, String::from_utf8_lossy(&body).into_owned())
    }
    Answer::Move { .. } => panic!("unexpected shard move"),
  }
}

/// Seeds `/pub/ok.txt`, `/pub/secret/vault.txt`, and `/trunk/ok.txt` at r1 on a shard SVN repo.
async fn seed_shard_svn_tree(id: RepositoryId) {
  let secret = b"TOP-SECRET-VALUE=42!\n";
  let ok = b"public-ok\n";
  let trunk = b"trunk-ok\n";
  let row = |path: &str, kind: NodeKind, bytes: Option<&[u8]>| slates_svn::index::ChangedPath {
    path: path.to_owned(),
    action: slates_svn::index::Action::Add,
    kind,
    copy_from: None,
    text: bytes.map(|body| slates_svn::index::Text {
      identity: *blake3::hash(body).as_bytes(),
      md5: [0; 16],
      sha1: [0; 20],
      size: u64::try_from(body.len()).unwrap(),
    }),
    properties: None,
    mergeinfo_modified: false,
  };
  let rev = slates_svn::commit::revision::Revision {
    head: 0,
    record: RevisionRecord {
      transaction: "0-1".to_owned(),
      changes: vec![
        row("/pub", NodeKind::Directory, None),
        row("/pub/ok.txt", NodeKind::File, Some(ok)),
        row("/pub/secret", NodeKind::Directory, None),
        row("/pub/secret/vault.txt", NodeKind::File, Some(secret)),
        row("/trunk", NodeKind::Directory, None),
        row("/trunk/ok.txt", NodeKind::File, Some(trunk)),
      ],
    },
    properties: BTreeMap::from([
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:date".to_vec(), DATE.as_bytes().to_vec()),
      (b"svn:log".to_vec(), b"seed".to_vec()),
    ]),
    contents: [ok.as_slice(), trunk.as_slice(), secret]
      .into_iter()
      .map(|b| (*blake3::hash(b).as_bytes(), b.to_vec()))
      .collect(),
    stored: BTreeMap::new(),
    lock_entries: Vec::new(),
  };
  let owner = crate::repository::svn_commit::tests::owner();
  let landed = crate::repository::svn_commit::land_revision((&owner, id), rev, None)
    .await
    .expect("shard alive");
  assert!(landed.is_ok(), "seed commit failed: {landed:?}");
}

/// Applies `SetRepositoryPolicy` on the active shard's `state.db`.
fn set_shard_policy(
  name: &str,
  read: u64,
  rules: Vec<slates_ipc::protocol::PolicyRule>,
  hooks: Vec<slates_ipc::protocol::HookConfig>,
) {
  let owner = crate::repository::svn_commit::tests::owner();
  let reply = crate::state::with_state(|state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner,
      slates_ipc::protocol::RequestBody::SetRepositoryPolicy {
        repository: name.to_owned(),
        read,
        rules,
        hooks,
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  })
  .expect("shard state");
  assert_eq!(reply, slates_ipc::protocol::ReplyBody::Acknowledged);
}

/// Round-5 Suggestion 1 + Round-11 Items 3 & 4 (HTTP `DELETE` & `MERGE` live authz before
/// `pre-commit` hook): Do configure a shard Subversion repository with `SvnPreCommit` hook,
/// `Allow Read /`, `Allow Submit /`, and `Deny Read /pub/secret`. Expect: (1) `DELETE /pub` while
/// `Deny Read /pub/secret` is active is refused immediately at `DELETE` (`403` / `220001`),
/// (2) if `Deny Read /pub/secret` is added mid-transaction after `DELETE /pub` succeeded and before
/// `MERGE`, `MERGE` STILL refuses `403` (`170001`) BEFORE running `SvnPreCommit`, and (3) deleting
/// `/trunk` passes `admit_svn_changes` and reaches `SvnPreCommit` (`501`/`200007` with no hook view).
#[test]
fn round5_suggestion1_http_merge_checks_authz_before_pre_commit_hook() {
  use slates_ipc::protocol::{
    HookConfig, HookPointName, PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
  };
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let pre_commit = vec![HookConfig {
    point: HookPointName::SvnPreCommit,
    name: "pre-commit".to_owned(),
    program: "/bin/true".to_owned(),
  }];
  let allow_all = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let deny_secret = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("repo").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("repo", 0, deny_secret.clone(), pre_commit.clone());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let stranger = basic("bob", STRANGER_TOKEN);

    // 1. Immediate mid-edit commit-drive refusal on DELETE /pub under Deny Read /pub/secret.
    let (post_status, _) = drive_shard_http(
      &mut site,
      "POST",
      "/repo/!svn/me",
      &[&stranger, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post_status, Status::CREATED);
    let (del_denied, del_body) = drive_shard_http(
      &mut site,
      "DELETE",
      "/repo/!svn/txr/1-1/pub",
      &[&stranger, "X-SVN-Version-Name: 1"],
      b"",
    )
    .await;
    assert_eq!(
      del_denied,
      Status::FORBIDDEN,
      "mid-edit DELETE /pub under Deny Read /pub/secret must refuse 403 immediately: {del_body}"
    );

    // 2. Allow DELETE /pub, then install Deny Read /pub/secret mid-txn before MERGE -> 403/170001 before pre-commit.
    set_shard_policy("repo", 1, allow_all, pre_commit.clone());
    let (post2, _) = drive_shard_http(
      &mut site,
      "POST",
      "/repo/!svn/me",
      &[&stranger, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post2, Status::CREATED);
    let (del_ok, _) = drive_shard_http(
      &mut site,
      "DELETE",
      "/repo/!svn/txr/1-2/pub",
      &[&stranger, "X-SVN-Version-Name: 1"],
      b"",
    )
    .await;
    assert_eq!(del_ok, Status::NO_CONTENT);
    set_shard_policy("repo", 2, deny_secret, pre_commit);
    let merge_pub = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
<D:source><D:href>/repo/!svn/txn/1-2</D:href></D:source><D:no-auto-merge/></D:merge>";
    let (denied_status, denied_body) = drive_shard_http(
      &mut site,
      "MERGE",
      "/repo",
      &[&stranger, "Content-Type: text/xml"],
      merge_pub,
    )
    .await;
    assert_eq!(
      denied_status,
      Status::FORBIDDEN,
      "denied subtree MERGE must return 403 before pre-commit hook: {denied_body}"
    );
    assert!(
      denied_body.contains("errcode=\"170001\""),
      "expected NOT_AUTHORIZED 170001, got: {denied_body}"
    );

    // 3. Allowed DELETE /trunk proceeds past admit_svn_changes to SvnPreCommit (501/200007).
    let (post3, _) = drive_shard_http(
      &mut site,
      "POST",
      "/repo/!svn/me",
      &[&stranger, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post3, Status::CREATED);
    let (del_trunk, _) = drive_shard_http(
      &mut site,
      "DELETE",
      "/repo/!svn/txr/1-3/trunk",
      &[&stranger, "X-SVN-Version-Name: 1"],
      b"",
    )
    .await;
    assert_eq!(del_trunk, Status::NO_CONTENT);
    let merge_trunk = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
<D:source><D:href>/repo/!svn/txn/1-3</D:href></D:source><D:no-auto-merge/></D:merge>";
    let (allowed_status, allowed_body) = drive_shard_http(
      &mut site,
      "MERGE",
      "/repo",
      &[&stranger, "Content-Type: text/xml"],
      merge_trunk,
    )
    .await;
    assert_eq!(
      allowed_status,
      Status::NOT_IMPLEMENTED,
      "allowed subtree MERGE must proceed to SvnPreCommit hook: {allowed_body}"
    );
    assert!(
      allowed_body.contains("errcode=\"200007\""),
      "expected hook refusal 200007 when authorized commit reaches pre-commit: {allowed_body}"
    );
  });
}

/// Repositories stand-in whose unheld `bare` Subversion repository failed recovery with `reason`.
struct UnrecoveredHeld {
  reason: &'static str,
}

impl Repositories for UnrecoveredHeld {
  fn locate(&self, name: &str) -> Located {
    Held.locate(name)
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    Held.find(name)
  }

  fn unrecovered(&self, id: RepositoryId) -> Option<&'static str> {
    (id == BARE).then_some(self.reason)
  }
}

/// Asserts that `decided` is a proven `503 Service Unavailable` `Answer::RefuseWithBody` with
/// `text/plain; charset=utf-8`, `Cache-Control: no-cache`, and `"{reason}\n"`.
fn assert_svn_unrecovered<E>(decided: Decided<E>, expected_reason: &str) {
  let expected_fields = vec![
    (
      b"Content-Type".to_vec(),
      b"text/plain; charset=utf-8".to_vec(),
    ),
    (b"Cache-Control".to_vec(), b"no-cache".to_vec()),
  ];
  let Answer::RefuseWithBody {
    status,
    fields,
    body,
  } = decided.answer
  else {
    panic!("expected immediate Answer::RefuseWithBody for unrecovered Subversion repository");
  };
  assert_eq!(
    (status, fields, decided.proven),
    (Status::SERVICE_UNAVAILABLE, expected_fields, true)
  );
  assert_eq!(
    String::from_utf8(body).unwrap(),
    format!("{expected_reason}\n")
  );
}

/// A-945: Do: ask an unrecovered Subversion repository (`bare`) for `OPTIONS`, `GET`, `HEAD`, and
/// `POST` (with `Expect: 100-continue`), plus unauthenticated (`401`), unauthorized (`403`), and
/// missing repository (`404`) requests.
/// Expect: authorized requests return immediate `Answer::RefuseWithBody` (`503`,
/// `Content-Type: text/plain; charset=utf-8`, `Cache-Control: no-cache`, `"{reason}\n"`; the edge
/// derives `HEAD` wire-body omission from `Request.head_only`), while `401`/`403`/`404` stay
/// bodyless `Answer::Refuse` strictly ahead of `503`.
#[test]
fn an_unrecovered_svn_repository_returns_503_with_typed_refusal_body() {
  let reason = crate::vcs_store::ReplayRefused::SvnReference.diagnostic();
  let repo: &'static Repo = Box::leak(Box::new(Repo::build()));
  let mut site = SvnSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    UnrecoveredHeld { reason },
    Stores { repo },
  );
  let owner = basic("alice", OWNER_TOKEN);
  let stranger = basic("bob", STRANGER_TOKEN);

  let options_repo = request("OPTIONS", "/bare/trunk", &[owner.as_str()]);
  assert_svn_unrecovered(ready(site.answer(&head(&options_repo))), reason);

  let get_file = request("GET", "/bare/trunk/a.txt", &[owner.as_str()]);
  assert_svn_unrecovered(ready(site.answer(&head(&get_file))), reason);

  let head_file = request("HEAD", "/bare/trunk/a.txt", &[owner.as_str()]);
  assert_svn_unrecovered(ready(site.answer(&head(&head_file))), reason);

  let post_me = request(
    "POST",
    "/bare/!svn/me",
    &[owner.as_str(), "Content-Length: 4", "Expect: 100-continue"],
  );
  assert_svn_unrecovered(ready(site.answer(&head(&post_me))), reason);

  let mut bare_status = |bytes: &[u8]| match ready(site.answer(&head(bytes))).answer {
    Answer::Refuse { status, .. } => status,
    _ => panic!("expected bodyless refusal, got unexpected answer variant"),
  };
  let anon = request("GET", "/bare/trunk/a.txt", &[]);
  let forbidden = request("GET", "/bare/trunk/a.txt", &[stranger.as_str()]);
  let missing = request("GET", "/missing/trunk/a.txt", &[owner.as_str()]);
  assert_eq!(
    (
      bare_status(&anon),
      bare_status(&forbidden),
      bare_status(&missing),
    ),
    (Status::UNAUTHORIZED, Status::FORBIDDEN, Status::NOT_FOUND)
  );
}

/// Minimal `HgStores` stand-in for testing real `HgSite` `405 Method Not Allowed` responses on
/// multi-segment Mercurial repositories inside `ToolSites`.
#[derive(Clone, Copy)]
struct NoopHgStores;

impl crate::vcs_http::hg::HgStores for NoopHgStores {
  type Store<'s> =
    <crate::vcs_store::hg_view::ServedViews as crate::vcs_http::hg::HgStores>::Store<'s>;
  type Hold = <crate::vcs_store::hg_view::ServedViews as crate::vcs_http::hg::HgStores>::Hold;

  fn holds(&self, _: RepositoryId) -> bool {
    true
  }

  fn lend<R>(
    &mut self,
    _: RepositoryId,
    _: &mut slates_hg::Admission,
    _: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    None
  }

  async fn push(
    &mut self,
    _: RepositoryId,
    _: crate::repository::hg_push::Pushing<'_>,
    _: &mut slates_hg::Admission,
  ) -> Option<slates_hg::push::Outcome> {
    None
  }

  fn hold(&mut self, _: RepositoryId, _: &mut slates_hg::Admission) -> Option<Self::Hold> {
    None
  }

  fn lend_held<R>(
    &mut self,
    _: &Self::Hold,
    _: &mut slates_hg::Admission,
    _: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    None
  }
}

/// Round-9 Item 4 (multi-segment HTTP `HgSite` & `GitSite` disallowed-method routing hijack): Do
/// send disallowed HTTP methods targeting registered multi-segment Hg (`team/hgsub`), Git LFS
/// (`team/app` and `team/app.git`), and Git smart HTTP (`team/app`) repositories nested under
/// Subversion `team`, plus `PROPFIND /team/trunk/HEAD` targeting a non-registered SVN path.
/// Expect: every disallowed method on a registered multi-segment repo returns `405 Method Not
/// Allowed` (never hijacked to parent SVN `team`), while `PROPFIND /team/trunk/HEAD` still routes
/// to `SvnSite`.
#[test]
fn round9_item4_multiseg_disallowed_methods_return_405_and_preserve_unregistered_svn() {
  let repo: &'static Repo = Box::leak(Box::new(repo_with_spoofed_git_paths()));
  let git =
    GitSite::new(REALM.to_owned(), ROOM, Tokens, NestedRepos, MockGitServices).with_lfs(MockLfs);
  let hg =
    crate::vcs_http::hg::HgSite::new(REALM.to_owned(), ROOM, Tokens, NestedRepos, NoopHgStores);
  let svn = SvnSite::new(REALM.to_owned(), ROOM, Tokens, NestedRepos, Stores { repo });
  let mut tools = ToolSites::new(git, hg, svn, ROOM);
  let owner = basic("alice", OWNER_TOKEN);
  let lfs_headers = [
    owner.as_str(),
    "Content-Type: application/vnd.git-lfs+json",
    "Accept: application/vnd.git-lfs+json",
  ];

  for (method, target) in [
    ("HEAD", "/team/hgsub?cmd=capabilities"),
    ("PUT", "/team/hgsub?cmd=capabilities"),
    ("DELETE", "/team/hgsub?cmd=capabilities"),
    ("OPTIONS", "/team/hgsub?cmd=capabilities"),
    ("PROPFIND", "/team/hgsub?cmd=capabilities"),
    ("GET", "/team/app/info/lfs/objects/batch"),
    ("DELETE", "/team/app/info/lfs/locks"),
    ("DELETE", "/team/app.git/info/lfs/locks"),
    ("PUT", "/team/app/git-upload-pack"),
    ("DELETE", "/team/app/info/refs?service=git-upload-pack"),
  ] {
    tools.set_route_stage(crate::vcs_http::RouteStage::Initial);
    let req = request(method, target, &lfs_headers);
    let decided = ready(tools.decide(&head(&req), false));
    assert!(
      matches!(decided.answer, Answer::Refuse { status, .. } if status == Status::METHOD_NOT_ALLOWED),
      "{method} {target} must refuse with 405 Method Not Allowed, never hijack to parent SVN"
    );
  }

  tools.set_route_stage(crate::vcs_http::RouteStage::Initial);
  let svn_propfind = request("PROPFIND", "/team/trunk/HEAD", &[&owner, "Depth: 0"]);
  assert!(
    matches!(
      ready(tools.decide(&head(&svn_propfind), false)).answer,
      Answer::Serve {
        exchange: ToolExchange::Svn(_),
        ..
      }
    ),
    "unregistered PROPFIND /team/trunk/HEAD must still route to parent SVN repo `team`"
  );
}

/// Round-11 Item 3 (`R10-B3`, HTTP/DAV commit-drive authz + recursive `COPY` + `Destination`
/// authz): Do configure `Allow Read /`, `Deny Read /pub/secret`, `Allow Submit /trunk`, open an
/// HTTPv2 transaction, and attempt (1) `COPY /pub` -> `/trunk/exfil`, (2) `COPY /pub/ok.txt` ->
/// `/pub/denied.txt`, (3) `PUT /pub/secret/vault.txt` with bogus `X-SVN-Base-Fulltext-MD5`, and
/// (4) legitimate `COPY /pub/ok.txt` -> `/trunk/copied.txt` + `PUT /trunk/new.txt`. Expect:
/// (1)–(3) return `403 Forbidden` with zero `actual:` MD5 bytes leaked, while (4) returns `201`.
#[test]
fn round11_item3_http_dav_commit_and_copy_enforce_live_rules_without_md5_leak() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let rules = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
    rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r11b3").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r11b3", 0, rules, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    let (post_status, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r11b3/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post_status, Status::CREATED);

    let (copy_secret, copy_secret_body) = drive_shard_http(
      &mut site,
      "COPY",
      "/r11b3/!svn/rvr/1/pub",
      &[&bob, "Destination: /r11b3/!svn/txr/1-1/trunk/exfil"],
      b"",
    )
    .await;
    assert_eq!(
      copy_secret,
      Status::FORBIDDEN,
      "recursive COPY of /pub containing denied /pub/secret must be 403: {copy_secret_body}"
    );

    let (copy_dest_denied, _) = drive_shard_http(
      &mut site,
      "COPY",
      "/r11b3/!svn/rvr/1/pub/ok.txt",
      &[&bob, "Destination: /r11b3/!svn/txr/1-1/pub/denied.txt"],
      b"",
    )
    .await;
    assert_eq!(
      copy_dest_denied,
      Status::FORBIDDEN,
      "COPY to unwritable Destination /pub/denied.txt must be 403"
    );

    let (put_secret, put_secret_body) = drive_shard_http(
      &mut site,
      "PUT",
      "/r11b3/!svn/txr/1-1/pub/secret/vault.txt",
      &[
        &bob,
        "X-SVN-Version-Name: 1",
        "X-SVN-Base-Fulltext-MD5: 00000000000000000000000000000000",
      ],
      b"SVN\x00\x00\x00\x06\x01\x06\x86hello\n",
    )
    .await;
    assert_eq!(
      put_secret,
      Status::FORBIDDEN,
      "PUT on denied secret file must be 403: {put_secret_body}"
    );
    assert!(
      !put_secret_body.contains("actual:"),
      "denied PUT must never leak MD5 checksum: {put_secret_body}"
    );

    // The denied recursive directory COPY aborts transaction 1-1 inside DavCommit::copy; open a
    // fresh transaction 1-2 for the legitimate COPY + PUT positive controls.
    let (post_ok_status, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r11b3/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post_ok_status, Status::CREATED);

    let (copy_ok, copy_ok_body) = drive_shard_http(
      &mut site,
      "COPY",
      "/r11b3/!svn/rvr/1/pub/ok.txt",
      &[&bob, "Destination: /r11b3/!svn/txr/1-2/trunk/copied.txt"],
      b"",
    )
    .await;
    assert_eq!(
      copy_ok,
      Status::CREATED,
      "readable COPY into writable /trunk must succeed: {copy_ok_body}"
    );

    let (put_ok, put_ok_body) = drive_shard_http(
      &mut site,
      "PUT",
      "/r11b3/!svn/txr/1-2/trunk/new.txt",
      &[&bob],
      b"SVN\x00\x00\x00\x06\x01\x06\x86hello\n",
    )
    .await;
    assert_eq!(
      put_ok,
      Status::CREATED,
      "legitimate PUT under /trunk must succeed: {put_ok_body}"
    );
  });
}

/// `SvnStores` wrapper delegating to [`ServedRecords`] that clears `pre-revprop-change` from live
/// shard policy immediately after the first revision-property change lands (Item 4 Case A).
#[cfg(unix)]
#[derive(Clone)]
struct ClearHookAfterFirstRevprop {
  repo_name: &'static str,
  cleared: &'static std::cell::Cell<bool>,
  rules: Vec<slates_ipc::protocol::PolicyRule>,
}

#[cfg(unix)]
impl SvnStores for ClearHookAfterFirstRevprop {
  type Repository<'a> = <ServedRecords as SvnStores>::Repository<'a>;
  type Hold = <ServedRecords as SvnStores>::Hold;

  fn holds(&self, id: RepositoryId) -> bool {
    ServedRecords.holds(id)
  }

  fn hold(&mut self, id: RepositoryId) -> Option<Self::Hold> {
    ServedRecords.hold(id)
  }

  fn lend_held<T>(
    &mut self,
    hold: &Self::Hold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend_held(hold, principal, step)
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend(id, principal, step)
  }

  async fn change_revision_property(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    change: &slates_svn::serve::RevisionPropertyChange,
  ) -> Option<Result<(), Vec<(u32, String)>>> {
    let result = ServedRecords
      .change_revision_property(id, principal, change)
      .await;
    if !self.cleared.replace(true) {
      set_shard_policy(self.repo_name, 1, self.rules.clone(), Vec::new());
    }
    result
  }
}

/// Writes an executable shell hook script inside `dir` for Unix hook tests.
#[cfg(unix)]
fn write_http_hook_script(dir: &std::path::Path, name: &str, body: &str) -> String {
  use std::os::unix::fs::PermissionsExt;
  let path = dir.join(name);
  #[allow(clippy::disallowed_methods)] // test fixture script inside ScratchDir
  std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
  #[allow(clippy::disallowed_methods)] // mark test fixture script executable inside ScratchDir
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
  path.to_string_lossy().into_owned()
}

/// Round-11 Item 4 (`R10-B4`, live shard policy in HTTP/DAV — Case A & Case B):
/// - Case A: send a multi-property `PROPPATCH /!svn/rev/1` setting two properties while
///   `pre-revprop-change` is enabled, then clear `pre-revprop-change` from live shard policy
///   between prop #1 and prop #2. Expect: prop #2 is refused `403 Forbidden` with `errcode="165006"`
///   and never applied.
/// - Case B: send `POST /!svn/me` headers while no `start-commit` hook is configured, then install
///   a denying `start-commit` hook in live shard policy BEFORE the slow request body arrives.
///   Expect: `POST /!svn/me` runs the newly installed live hook and refuses with `165001`
///   (`DENIED_START_COMMIT`).
#[cfg(unix)]
#[test]
fn round11_item4_http_live_policy_case_a_revprop_and_case_b_start_commit() {
  use slates_ipc::protocol::{
    HookConfig, HookPointName, PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
  };
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let allow_script = write_http_hook_script(&dir.path, "allow-rp", "exit 0");
  let deny_script = write_http_hook_script(
    &dir.path,
    "deny-sc",
    "echo 'DENIED_START_COMMIT' >&2\nexit 1",
  );
  let hook_root = dir.path.clone();
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let allow_all = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];

  crate::repository::svn_commit::tests::stored(|| async move {
    let _spawner = crate::spawning::TestSpawner::installed();
    let _ = crate::state::with_state(|state| {
      state.hook_views = crate::vcs_store::svn_presenter::HookViews::Given(hook_root);
    });
    let (id, _) = crate::repository::svn_commit::tests::subversion("r11b4").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy(
      "r11b4",
      0,
      allow_all.clone(),
      vec![HookConfig {
        point: HookPointName::SvnPreRevpropChange,
        name: "pre-revprop-change".to_owned(),
        program: allow_script,
      }],
    );

    // Case A: multi-prop PROPPATCH where pre-revprop-change is cleared after prop #1 lands.
    let cleared: &'static std::cell::Cell<bool> = Box::leak(Box::new(std::cell::Cell::new(false)));
    let stores_a = ClearHookAfterFirstRevprop {
      repo_name: "r11b4",
      cleared,
      rules: allow_all.clone(),
    };
    let mut site_a = SvnSite::new(REALM.to_owned(), ROOM, Tokens, ShardCatalogRepos, stores_a);
    let bob = basic("bob", STRANGER_TOKEN);
    let multi_prop = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\" \
xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\">\
<D:set><D:prop><S:log>prop-one</S:log><C:second>prop-two</C:second></D:prop></D:set>\
</D:propertyupdate>";
    let (rp_status, rp_body) = drive_shard_http(
      &mut site_a,
      "PROPPATCH",
      "/r11b4/!svn/rev/1",
      &[&bob, "Content-Type: text/xml"],
      multi_prop,
    )
    .await;
    assert_eq!(
      rp_status,
      Status::FORBIDDEN,
      "cleared pre-revprop-change mid-PROPPATCH must refuse prop #2 with 403: {rp_body}"
    );
    assert!(
      rp_body.contains("errcode=\"165006\""),
      "cleared pre-revprop-change mid-PROPPATCH must return E165006: {rp_body}"
    );
    let (has_prop1, has_prop2) = crate::state::with_state(|state| {
      let props = state
        .vcs_stores
        .subversion_records(id)
        .and_then(|records| records.revision_properties(1))
        .cloned()
        .unwrap_or_default();
      (
        props.get(b"svn:log".as_slice()).map(Vec::as_slice) == Some(b"prop-one".as_slice()),
        props.contains_key(b"second".as_slice()),
      )
    })
    .expect("shard state");
    assert!(
      has_prop1 && !has_prop2,
      "prop #1 must land and prop #2 must NOT land"
    );

    // Case B: slow-body POST !svn/me where denying start-commit is installed after headers.
    let mut site_b = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let post_req = request(
      "POST",
      "/r11b4/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
    );
    let Answer::Serve { mut exchange, .. } = site_b.answer(&head(&post_req)).await.answer else {
      panic!("POST !svn/me headers must be accepted into SvnExchange");
    };
    set_shard_policy(
      "r11b4",
      2,
      allow_all,
      vec![HookConfig {
        point: HookPointName::SvnStartCommit,
        name: "start-commit".to_owned(),
        program: deny_script,
      }],
    );
    exchange.body(b"( create-txn )").await.unwrap();
    exchange.body_end(ClientGone::never()).await.unwrap();
    let mut out = Vec::new();
    while exchange.reply(&mut out, ClientGone::never()).await.unwrap() {}
    let post_body = String::from_utf8(out).unwrap();
    assert_ne!(
      exchange.reply_status(),
      Status::CREATED,
      "slow-body POST !svn/me must not bypass newly installed start-commit hook: {post_body}"
    );
    assert!(
      post_body.contains("errcode=\"165001\"") && post_body.contains("DENIED_START_COMMIT"),
      "slow-body POST !svn/me must run newly installed live start-commit hook: {post_body}"
    );
  });
}

/// Round-12 `R11-B2` (`check_copy_policy` non-recursive head-time read check under `**` deny):
/// Do configure `[Allow Read /, Deny Read :glob:/**/secret, Allow Submit /]` and drive live HTTP
/// `COPY` requests for (1) regular file `/pub/ok.txt` -> `/trunk/copied-ok.txt` + `MERGE`,
/// (2) directory `/pub` (which matches `**/secret` beneath) -> `/trunk/copied-pub`, and
/// (3) denied `/pub/secret` and `/secret`. Expect: (1) returns `201 Created` and lands cleanly on
/// `MERGE` (`200 OK`) with `/trunk/copied-ok.txt` present at r2, while (2) and (3) return `403`.
#[test]
fn round12_r11_b2_http_copy_regular_file_succeeds_under_glob_secret_deny() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let rules = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule(":glob:/**/secret", PolicyRight::Read, PolicyEffect::Deny),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r12b2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r12b2", 0, rules, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    // 1. Regular file COPY under `Deny Read :glob:/**/secret` must return 201 and land on MERGE.
    let (post1, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r12b2/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post1, Status::CREATED);
    let (copy_file, copy_file_body) = drive_shard_http(
      &mut site,
      "COPY",
      "/r12b2/!svn/rvr/1/pub/ok.txt",
      &[&bob, "Destination: /r12b2/!svn/txr/1-1/trunk/copied-ok.txt"],
      b"",
    )
    .await;
    assert_eq!(
      copy_file,
      Status::CREATED,
      "regular-file COPY /pub/ok.txt must succeed under :glob:/**/secret deny: {copy_file_body}"
    );
    let merge_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
<D:source><D:href>/r12b2/!svn/txn/1-1</D:href></D:source><D:no-auto-merge/></D:merge>";
    let (merged, merged_body) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r12b2",
      &[&bob, "Content-Type: text/xml"],
      merge_body,
    )
    .await;
    assert_eq!(
      merged,
      Status::OK,
      "MERGE after regular-file COPY must land cleanly: {merged_body}"
    );
    let landed_copy = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|records| {
          records
            .index()
            .node("/trunk/copied-ok.txt", 2)
            .ok()
            .flatten()
        })
        .is_some()
    })
    .expect("shard state");
    assert!(landed_copy, "/trunk/copied-ok.txt must exist at r2");

    // 2. Directory COPY of /pub (containing denied /pub/secret) must be refused 403.
    let (post2, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r12b2/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(post2, Status::CREATED);
    let (copy_dir, copy_dir_body) = drive_shard_http(
      &mut site,
      "COPY",
      "/r12b2/!svn/rvr/2/pub",
      &[&bob, "Destination: /r12b2/!svn/txr/2-2/trunk/copied-pub"],
      b"",
    )
    .await;
    assert_eq!(
      copy_dir,
      Status::FORBIDDEN,
      "directory COPY /pub containing /pub/secret must be refused 403: {copy_dir_body}"
    );

    // 3. Direct COPY of denied /pub/secret and /secret must be refused 403.
    for denied in ["/r12b2/!svn/rvr/2/pub/secret", "/r12b2/!svn/rvr/2/secret"] {
      let (status, body) = drive_shard_http(
        &mut site,
        "COPY",
        denied,
        &[&bob, "Destination: /r12b2/!svn/txr/2-2/trunk/exfil"],
        b"",
      )
      .await;
      assert_eq!(
        status,
        Status::FORBIDDEN,
        "COPY of denied {denied} must be refused 403: {body}"
      );
    }
  });
}

/// Round-12 P3 (DeltaV v1 `CHECKOUT` and `working_baseline_proppatch` enforce live write
/// revocation): Do open a DeltaV v1 activity while `bob` holds write access, begin a slow-body
/// `CHECKOUT` and `PROPPATCH` on the working baseline, revoke `bob` to read-only before `body_end`,
/// and verify both fail immediately with `403 Forbidden`.
#[test]
fn round12_p3_deltav_v1_checkout_and_working_baseline_proppatch_enforce_live_write() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let allow_write = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let read_only = vec![rule("/", PolicyRight::Read, PolicyEffect::Allow)];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r12p3").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r12p3", 0, allow_write.clone(), Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let (mkact, mkact_body) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      "/r12p3/!svn/act/act-live",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(mkact, Status::CREATED, "MKACTIVITY failed: {mkact_body}");

    // Case 1: CHECKOUT headers admitted while writable, write revoked before body_end.
    let checkout_req = request(
      "CHECKOUT",
      "/r12p3/!svn/vcc/default",
      &[&bob, "Content-Type: text/xml"],
    );
    let Answer::Serve {
      exchange: mut co_ex,
      ..
    } = site.answer(&head(&checkout_req)).await.answer
    else {
      panic!("CHECKOUT headers must enter SvnExchange while writable");
    };
    set_shard_policy("r12p3", 1, read_only.clone(), Vec::new());
    let co_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:checkout xmlns:D=\"DAV:\">\
<D:activity-set><D:href>/r12p3/!svn/act/act-live</D:href></D:activity-set>\
<D:apply-to-version/></D:checkout>";
    co_ex.body(co_body).await.unwrap();
    co_ex.body_end(ClientGone::never()).await.unwrap();
    let mut co_out = Vec::new();
    while co_ex.reply(&mut co_out, ClientGone::never()).await.unwrap() {}
    assert_eq!(
      co_ex.reply_status(),
      Status::FORBIDDEN,
      "revoked CHECKOUT must return 403: {}",
      String::from_utf8_lossy(&co_out)
    );

    // Case 2: working_baseline PROPPATCH headers admitted while writable, write revoked before body_end.
    set_shard_policy("r12p3", 2, allow_write, Vec::new());
    let wbl_req = request(
      "PROPPATCH",
      "/r12p3/!svn/wbl/act-live/1",
      &[&bob, "Content-Type: text/xml"],
    );
    let Answer::Serve {
      exchange: mut wbl_ex,
      ..
    } = site.answer(&head(&wbl_req)).await.answer
    else {
      panic!("working baseline PROPPATCH headers must enter SvnExchange while writable");
    };
    set_shard_policy("r12p3", 3, read_only, Vec::new());
    let wbl_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>revoked-log</S:log></D:prop></D:set></D:propertyupdate>";
    wbl_ex.body(wbl_body).await.unwrap();
    wbl_ex.body_end(ClientGone::never()).await.unwrap();
    let mut wbl_out = Vec::new();
    while wbl_ex
      .reply(&mut wbl_out, ClientGone::never())
      .await
      .unwrap()
    {}
    assert_eq!(
      wbl_ex.reply_status(),
      Status::FORBIDDEN,
      "revoked working_baseline_proppatch must return 403: {}",
      String::from_utf8_lossy(&wbl_out)
    );
  });
}

/// Round-13 P4 (DeltaV v1 `CHECKOUT` permits delete-only principals on deletable paths while
/// preserving per-verb `PUT`/`DELETE` enforcement): Do grant `bob` `Allow Read /` and `Allow
/// Delete /trunk` (with NO `Submit`/`Rewrite`), open a DeltaV v1 activity, then run `CHECKOUT
/// /r13p4/!svn/ver/1/trunk`, `DELETE /r13p4/!svn/wrk/act-del/trunk/ok.txt`, `PUT
/// /r13p4/!svn/wrk/act-del/trunk/new.txt`, and `CHECKOUT /r13p4/!svn/ver/1/pub`. Expect:
/// `MKACTIVITY` (`201`), `CHECKOUT /trunk` (`201`), and `DELETE /trunk/ok.txt` (`204`) succeed,
/// while `PUT /trunk/new.txt` and `CHECKOUT /pub` return `403 Forbidden`.
#[test]
fn round13_p4_deltav_v1_checkout_allows_delete_only_principal_and_denies_put() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect: PolicyEffect::Allow,
    who: PolicyWho::Anyone,
  };
  let delete_only_trunk = vec![
    rule("/", PolicyRight::Read),
    rule("/trunk", PolicyRight::Delete),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r13p4").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r13p4", 0, delete_only_trunk, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let (mkact, mkact_body) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      "/r13p4/!svn/act/act-del",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(mkact, Status::CREATED, "MKACTIVITY failed: {mkact_body}");

    let co_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:checkout xmlns:D=\"DAV:\">\
<D:activity-set><D:href>/r13p4/!svn/act/act-del</D:href></D:activity-set></D:checkout>";
    let (co_trunk, co_trunk_body) = drive_shard_http(
      &mut site,
      "CHECKOUT",
      "/r13p4/!svn/ver/1/trunk",
      &[&bob, "Content-Type: text/xml"],
      co_body,
    )
    .await;
    assert_eq!(
      co_trunk,
      Status::CREATED,
      "delete-only CHECKOUT /trunk must succeed: {co_trunk_body}"
    );

    let (del_status, del_body) = drive_shard_http(
      &mut site,
      "DELETE",
      "/r13p4/!svn/wrk/act-del/trunk/ok.txt",
      &[&bob, "X-SVN-Version-Name: 1"],
      b"",
    )
    .await;
    assert_eq!(
      del_status,
      Status::NO_CONTENT,
      "DELETE /trunk/ok.txt must succeed: {del_body}"
    );

    let (put_status, put_body) = drive_shard_http(
      &mut site,
      "PUT",
      "/r13p4/!svn/wrk/act-del/trunk/new.txt",
      &[&bob, "Content-Type: application/vnd.svn-svndiff"],
      b"SVN\x00\x00\x00\x01\x01\x01\x81x",
    )
    .await;
    assert_eq!(
      put_status,
      Status::FORBIDDEN,
      "delete-only PUT /trunk/new.txt must return 403: {put_body}"
    );

    let (co_pub, co_pub_body) = drive_shard_http(
      &mut site,
      "CHECKOUT",
      "/r13p4/!svn/ver/1/pub",
      &[&bob, "Content-Type: text/xml"],
      co_body,
    )
    .await;
    assert_eq!(
      co_pub,
      Status::FORBIDDEN,
      "CHECKOUT on non-deletable /pub must return 403: {co_pub_body}"
    );
  });
}

/// Round-14 P3 (`SvnExchange::checkout` re-checks `checkout_path_allowed` on the live shard
/// record after receiving the XML body): Do admit `CHECKOUT /r14p3/!svn/ver/1/trunk` headers while
/// `/trunk` and `/other` are writable, narrow the shard policy to deny `/trunk` while keeping
/// `/other` writable (so repo-level `SvnAccess::Write` still holds!), then deliver the XML body
/// and `body_end`. Expect: `403 Forbidden` instead of `201 Created`.
#[test]
fn round14_p3_checkout_rechecks_target_path_after_body() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let allow_both = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    rule("/other", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let deny_trunk_only = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/other", PolicyRight::Submit, PolicyEffect::Allow),
    rule("/trunk", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r14p3").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r14p3", 0, allow_both, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let (mkact, mkact_body) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      "/r14p3/!svn/act/act-r14",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(mkact, Status::CREATED, "MKACTIVITY failed: {mkact_body}");

    let co_req = request(
      "CHECKOUT",
      "/r14p3/!svn/ver/1/trunk",
      &[&bob, "Content-Type: text/xml"],
    );
    let Answer::Serve {
      exchange: mut co_ex,
      ..
    } = site.answer(&head(&co_req)).await.answer
    else {
      panic!("CHECKOUT headers must enter SvnExchange while /trunk is writable");
    };
    // Narrow /trunk while keeping /other writable so repo-level SvnAccess::Write remains true.
    set_shard_policy("r14p3", 1, deny_trunk_only, Vec::new());
    let co_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:checkout xmlns:D=\"DAV:\">\
<D:activity-set><D:href>/r14p3/!svn/act/act-r14</D:href></D:activity-set></D:checkout>";
    co_ex.body(co_body).await.unwrap();
    co_ex.body_end(ClientGone::never()).await.unwrap();
    let mut co_out = Vec::new();
    while co_ex.reply(&mut co_out, ClientGone::never()).await.unwrap() {}
    assert_eq!(
      co_ex.reply_status(),
      Status::FORBIDDEN,
      "mid-body path-narrowed CHECKOUT must return 403: {}",
      String::from_utf8_lossy(&co_out)
    );
  });
}

/// Round-15 `R14-B4` (HTTP DAV `MERGE <S:lock-token-list>` AND `PUT` with `If:` header refuse
/// unauthorized lock release on revoked paths): Do lock `/pub/secret` as Bob while allowed, revoke
/// `/pub/secret` while keeping `/trunk` writable, then (1) open a transaction, `PUT` `/trunk/ok.txt`,
/// and send `MERGE` carrying `<S:lock-token-list>` for `pub/secret`, and (2) send a `PUT` on
/// `/pub/secret` carrying `If: (<token>)` after header admission via mid-body policy revocation.
/// Expect: both return `403 Forbidden` and the lock on `/pub/secret` remains held in `LockTable`.
#[test]
fn round15_r14_b4_http_merge_and_put_if_reject_unauthorized_lock_release() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let allow_all = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let revoke_secret = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
    rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
    rule("/pub/secret", PolicyRight::Delete, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r15b4").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r15b4", 0, allow_all.clone(), Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let lock_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\">\
<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
    let (lock_st, lock_reply) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r15b4/pub/secret/vault.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(lock_st, Status::OK, "LOCK failed: {lock_reply}");
    let token = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|rec| {
          rec
            .locks()
            .get_lock("/pub/secret/vault.txt", slates_svn::lock::AprTime(0))
        })
        .map(|lock| lock.token.as_str().to_owned())
    })
    .flatten()
    .expect("lock must exist on /pub/secret/vault.txt");

    // Revoke /pub/secret while keeping /trunk writable.
    set_shard_policy("r15b4", 1, revoke_secret.clone(), Vec::new());

    // Case 1: MERGE <S:lock-token-list> naming revoked pub/secret/vault.txt must return 403 and
    // preserve lock.
    let (post_st, post_body) = drive_shard_http(
      &mut site,
      "POST",
      "/r15b4/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 r15b4 ) )",
    )
    .await;
    assert_eq!(post_st, Status::CREATED, "POST !svn/me failed: {post_body}");
    let delta = b"SVN\x00\x00\x00\x04\x01\x04\x84new\n";
    let (put_st, put_body) = drive_shard_http(
      &mut site,
      "PUT",
      "/r15b4/!svn/txr/1-1/trunk/new.txt",
      &[&bob, "Content-Type: application/vnd.svn-svndiff"],
      delta,
    )
    .await;
    assert_eq!(
      put_st,
      Status::CREATED,
      "PUT /trunk/new.txt failed: {put_body}"
    );
    let merge_xml = format!(
      "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
       <D:source><D:href>/r15b4/!svn/txn/1-1</D:href></D:source>\
       <D:no-auto-merge/><D:no-checkout/>\
       <S:lock-token-list xmlns:S=\"svn:\"><S:lock>\
       <S:lock-path>pub/secret/vault.txt</S:lock-path><S:lock-token>{token}</S:lock-token>\
       </S:lock></S:lock-token-list></D:merge>"
    );
    let (merge_st, merge_body) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r15b4",
      &[&bob, "Content-Type: text/xml"],
      merge_xml.as_bytes(),
    )
    .await;
    assert_eq!(
      merge_st,
      Status::FORBIDDEN,
      "MERGE with unauthorized lock-token-list must return 403: {merge_body}"
    );
    let still_locked = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|rec| {
          rec
            .locks()
            .get_lock("/pub/secret/vault.txt", slates_svn::lock::AprTime(0))
        })
        .is_some()
    })
    .unwrap_or(false);
    assert!(
      still_locked,
      "lock on /pub/secret/vault.txt must remain held after refused MERGE"
    );

    // Case 2: PUT with If: header on /pub/secret/vault.txt whose policy is revoked after header
    // admission must be rejected by put_step -> DavCommit::present with 403 and zero lock release.
    set_shard_policy("r15b4", 2, allow_all, Vec::new());
    let (post2_st, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r15b4/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 putif ) )",
    )
    .await;
    assert_eq!(post2_st, Status::CREATED);
    let if_hdr = format!("If: (<{token}>)");
    let put_req = request(
      "PUT",
      "/r15b4/!svn/txr/1-2/pub/secret/vault.txt",
      &[&bob, "Content-Type: application/vnd.svn-svndiff", &if_hdr],
    );
    let Answer::Serve {
      exchange: mut put_ex,
      ..
    } = site.answer(&head(&put_req)).await.answer
    else {
      panic!("PUT headers must enter exchange while allowed");
    };
    set_shard_policy("r15b4", 3, revoke_secret, Vec::new());
    put_ex.body(delta).await.unwrap();
    put_ex.body_end(ClientGone::never()).await.unwrap();
    let mut put_out = Vec::new();
    while put_ex
      .reply(&mut put_out, ClientGone::never())
      .await
      .unwrap()
    {}
    assert_eq!(
      put_ex.reply_status(),
      Status::FORBIDDEN,
      "PUT with If: header on revoked /pub/secret/vault.txt must return 403: {}",
      String::from_utf8_lossy(&put_out)
    );
  });
}

/// Round-15 `R14-S1` (HTTP DAV `MERGE` keeps `DavCommit` open in `dav_commits` and preserves
/// ephemeral `svn:txn-*` properties until `HookPoint::SvnPreCommit` finishes, calling
/// `resume_merge` only afterward): Do open a transaction with `svn:txn-user-agent`, `PUT`
/// `/trunk/ok.txt`, configure a live `SvnPreCommit` hook, and (1) step up to `SteppedMerge::Hook`,
/// verifying the transaction is still open in `dav_commits` before `pre-commit` runs, (2) run a
/// full `MERGE` with a rejecting `pre-commit` hook verifying refusal and clean eviction from
/// `dav_commits`, and (3) run a full `MERGE` with an accepting `pre-commit` hook verifying r2
/// commits with `svn:txn-user-agent` stripped after `pre-commit`.
#[cfg(unix)]
#[test]
fn round15_r14_s1_http_merge_keeps_transaction_open_until_after_pre_commit() {
  use slates_ipc::protocol::{
    HookConfig, HookPointName, PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
  };
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let deny_hook = write_http_hook_script(&dir.path, "deny-pc", "echo 'REJECTED_PC' >&2\nexit 1");
  let allow_hook = write_http_hook_script(&dir.path, "allow-pc", "exit 0");
  let hook_root = dir.path.clone();
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let allow_all = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];

  crate::repository::svn_commit::tests::stored(|| async move {
    let _spawner = crate::spawning::TestSpawner::installed();
    let _ = crate::state::with_state(|state| {
      state.hook_views = crate::vcs_store::svn_presenter::HookViews::Given(hook_root);
    });
    let (id, _) = crate::repository::svn_commit::tests::subversion("r15s1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy(
      "r15s1",
      0,
      allow_all.clone(),
      vec![HookConfig {
        point: HookPointName::SvnPreCommit,
        name: "pre-commit".to_owned(),
        program: deny_hook,
      }],
    );

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let bob_principal = principal(STRANGER);
    let (st1, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r15s1/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 hooks svn:txn-user-agent 6 tester ) )",
    )
    .await;
    assert_eq!(st1, Status::CREATED);
    let delta = b"SVN\x00\x00\x00\x04\x01\x04\x84new\n";
    let (put1, _) = drive_shard_http(
      &mut site,
      "PUT",
      "/r15s1/!svn/txr/1-1/trunk/ok.txt",
      &[&bob, "Content-Type: application/vnd.svn-svndiff"],
      delta,
    )
    .await;
    assert_eq!(put1, Status::NO_CONTENT);

    // 1. Stepping MERGE to Hook must keep transaction 1-1 open in dav_commits (is_over == false).
    let merge_req = request("MERGE", "/r15s1", &[&bob, "Content-Type: text/xml"]);
    let Answer::Serve {
      exchange: mut ex, ..
    } = site.answer(&head(&merge_req)).await.answer
    else {
      panic!("MERGE must enter exchange");
    };
    let stepped = ex
      .step_merge_transaction("1-1", "/", false, &[])
      .expect("step_merge_transaction must pause for pre-commit");
    assert!(matches!(stepped, super::SteppedMerge::Hook { .. }));
    let still_open = ServedRecords
      .on_commit(id, &bob_principal, "1-1", |commit, _| !commit.over())
      .flatten();
    assert_eq!(
      still_open,
      Some(true),
      "DavCommit must remain open in dav_commits while pre-commit is pending"
    );
    ex.abort_merge_transaction("1-1");
    assert_eq!(
      ServedRecords.on_commit(id, &bob_principal, "1-1", |_, _| ()),
      Some(None),
      "aborted transaction must be evicted from dav_commits"
    );

    // 2. Full MERGE with rejecting pre-commit returns 409/500 with REJECTED_PC and evicts txn.
    let (st2, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r15s1/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 deny1 svn:txn-user-agent 6 tester ) )",
    )
    .await;
    assert_eq!(st2, Status::CREATED);
    let (put2, _) = drive_shard_http(
      &mut site,
      "PUT",
      "/r15s1/!svn/txr/1-2/trunk/ok.txt",
      &[&bob, "Content-Type: application/vnd.svn-svndiff"],
      delta,
    )
    .await;
    assert_eq!(put2, Status::NO_CONTENT);
    let merge_xml_2 = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
<D:source><D:href>/r15s1/!svn/txn/1-2</D:href></D:source><D:no-auto-merge/><D:no-checkout/></D:merge>";
    let (m2_st, m2_body) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r15s1",
      &[&bob, "Content-Type: text/xml"],
      merge_xml_2,
    )
    .await;
    assert!(
      m2_st.code >= 400 && m2_body.contains("REJECTED_PC"),
      "{m2_st:?} {m2_body}"
    );
    assert_eq!(
      ServedRecords.on_commit(id, &bob_principal, "1-2", |_, _| ()),
      Some(None)
    );

    // 3. Full MERGE with accepting pre-commit resumes after hook, strips svn:txn-*, and lands r2.
    set_shard_policy(
      "r15s1",
      1,
      allow_all,
      vec![HookConfig {
        point: HookPointName::SvnPreCommit,
        name: "pre-commit".to_owned(),
        program: allow_hook,
      }],
    );
    let (st3, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r15s1/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 allow svn:txn-user-agent 6 tester ) )",
    )
    .await;
    assert_eq!(st3, Status::CREATED);
    let (put3, _) = drive_shard_http(
      &mut site,
      "PUT",
      "/r15s1/!svn/txr/1-3/trunk/ok.txt",
      &[&bob, "Content-Type: application/vnd.svn-svndiff"],
      delta,
    )
    .await;
    assert_eq!(put3, Status::NO_CONTENT);
    let merge_xml_3 = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
<D:source><D:href>/r15s1/!svn/txn/1-3</D:href></D:source><D:no-auto-merge/><D:no-checkout/></D:merge>";
    let (m3_st, m3_body) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r15s1",
      &[&bob, "Content-Type: text/xml"],
      merge_xml_3,
    )
    .await;
    assert_eq!(
      m3_st,
      Status::OK,
      "MERGE with accepting pre-commit must land r2: {m3_body}"
    );
    let has_txn_prop = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|rec| rec.revision_properties(2))
        .is_some_and(|props| props.contains_key(b"svn:txn-user-agent".as_slice()))
    })
    .unwrap_or(true);
    assert!(
      !has_txn_prop,
      "ephemeral svn:txn-* prop must be stripped after pre-commit"
    );
  });
}

/// Round-15 `R14-S2` (`below_root` rejects `%2F`/`%00` and `.`/`..` segments identically to
/// `route()`, blocking `./`-prefixed `Destination` headers at HTTP head time): Do check
/// `below_root` directly on `%2F`, `%00`, `.`, and `..` paths, and send HTTP `COPY` of a missing
/// source `/r15s2/!svn/rvr/1/pub/missing.txt` with `Destination: /r15s2/!svn/txr/1-1/./secret/pwn.txt`
/// (plus `..` and `%2F` variants). Expect: rejected at HTTP head time (`400 Bad Request`, never
/// `404 Not Found` on the missing source!).
#[test]
fn round15_r14_s2_below_root_and_copy_destination_reject_dot_and_escaped_segments() {
  assert_eq!(
    super::below_root("/repo/!svn/txr/1-1/trunk/a", "/repo"),
    Some("/!svn/txr/1-1/trunk/a".to_owned())
  );
  assert_eq!(
    super::below_root("/repo/!svn/txr/1-1/./secret/pwn.txt", "/repo"),
    None
  );
  assert_eq!(
    super::below_root("/repo/!svn/txr/1-1/../secret/pwn.txt", "/repo"),
    None
  );
  assert_eq!(
    super::below_root("/repo/!svn/txr/1-1/secret%2Fpwn.txt", "/repo"),
    None
  );
  assert_eq!(
    super::below_root("/repo/!svn/txr/1-1/secret%00pwn.txt", "/repo"),
    None
  );

  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let rules = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    rule("/secret", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r15s2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r15s2", 0, rules, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    for bad_dest in [
      "Destination: /r15s2/!svn/txr/1-1/./secret/pwn.txt",
      "Destination: /r15s2/!svn/txr/1-1/trunk/../secret/pwn.txt",
      "Destination: /r15s2/!svn/txr/1-1/secret%2Fpwn.txt",
      "Destination: /r15s2/!svn/txr/1-1/secret%00pwn.txt",
    ] {
      let req = request(
        "COPY",
        "/r15s2/!svn/rvr/1/pub/missing.txt",
        &[&bob, bad_dest],
      );
      let Answer::Refuse { status, .. } = site.answer(&head(&req)).await.answer else {
        panic!("bad Destination {bad_dest} must be refused at HTTP head time");
      };
      assert_eq!(
        status,
        Status::BAD_REQUEST,
        "bad Destination {bad_dest} must return 400 at head time, never 404"
      );
    }
  });
}

/// Helper: asserts concurrent DeltaV v1 / transaction mutations during `SteppedMerge::Hook`
/// (`pre-commit`) all return `409 Conflict` (`160019`) without aborting the in-flight commit.
async fn assert_http_paused_merge_rejects_concurrent_mutations(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  act: &str,
  txn: &str,
) {
  let pp_race = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>MUTATED-DURING-HOOK</S:log></D:prop></D:set></D:propertyupdate>";
  let co_body = format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:checkout xmlns:D=\"DAV:\">\
<D:activity-set><D:href>/r16b2/!svn/act/{act}</D:href></D:activity-set>\
<D:apply-to-version/></D:checkout>"
  );
  let merge_xml = format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
<D:source><D:href>/r16b2/!svn/act/{act}</D:href></D:source></D:merge>"
  );
  let wbl_path = format!("/r16b2/!svn/wbl/{act}/1");
  let mkcol_path = format!("/r16b2/!svn/txr/{txn}/trunk/race-dir");
  struct HttpCase<'a>(&'a str, &'a str, &'a str, &'a [&'a str], &'a [u8]);
  let cases = [
    HttpCase(
      "wbl race",
      "PROPPATCH",
      &wbl_path,
      &[bob, "Content-Type: text/xml"],
      pp_race,
    ),
    HttpCase(
      "checkout race",
      "CHECKOUT",
      "/r16b2/!svn/vcc/default",
      &[bob, "Content-Type: text/xml"],
      co_body.as_bytes(),
    ),
    HttpCase("mkcol race", "MKCOL", &mkcol_path, &[bob], b""),
    HttpCase(
      "second merge race",
      "MERGE",
      "/r16b2",
      &[bob, "Content-Type: text/xml"],
      merge_xml.as_bytes(),
    ),
  ];
  for HttpCase(label, method, path, headers, body) in cases {
    let (status, reply) = drive_shard_http(site, method, path, headers, body).await;
    assert_eq!(status, Status::CONFLICT, "{label}: {reply}");
    assert!(reply.contains("160019"), "{label}: {reply}");
  }
}

/// Round-16 `R15-B2` (DeltaV v1 `PROPPATCH !svn/wbl` validates revprops via `validate_prop` AND
/// rejects concurrent mutations while `DavCommit` is paused in `HookPoint::SvnPreCommit`): Do
/// create an activity (`MKACTIVITY`), send forbidden `svn:entry:committed-rev` and `\r` in
/// `svn:log` via `PROPPATCH !svn/wbl`, then set valid `svn:log = APPROVED-R16`, `PUT` a file,
/// step `MERGE` to `SteppedMerge::Hook`, send concurrent `PROPPATCH !svn/wbl`, `CHECKOUT`,
/// `MKCOL`, and `MERGE`, then `resume_merge_transaction` and land r2. Expect: invalid revprops
/// return `400` without mutating; every mid-`pre-commit` request returns `409 Conflict` (`160019`)
/// without aborting the commit; r2 lands with `svn:log == "APPROVED-R16"` and zero `svn:entry:*`.
#[test]
fn round16_r15_b2_http_deltav_wbl_proppatch_rejects_mid_precommit_and_invalid_props() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: PolicyWho::Anyone,
  };
  let allow_all = vec![
    rule("/", PolicyRight::Read, PolicyEffect::Allow),
    rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];

  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r16b2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r16b2", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let act = "act-r16-b2";
    let (st_mk, _) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      &format!("/r16b2/!svn/act/{act}"),
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(st_mk, Status::CREATED);

    let bad_entry = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:entry:committed-rev>9999</S:entry:committed-rev></D:prop></D:set></D:propertyupdate>";
    let (st_entry, body_entry) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      &format!("/r16b2/!svn/wbl/{act}/1"),
      &[&bob, "Content-Type: text/xml"],
      bad_entry,
    )
    .await;
    assert_eq!(st_entry, Status::BAD_REQUEST, "svn:entry:*: {body_entry}");
    assert!(body_entry.contains("165002"), "svn:entry:*: {body_entry}");

    let bad_cr = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>LINE1&#13;&#10;LINE2</S:log></D:prop></D:set></D:propertyupdate>";
    let (st_cr, body_cr) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      &format!("/r16b2/!svn/wbl/{act}/1"),
      &[&bob, "Content-Type: text/xml"],
      bad_cr,
    )
    .await;
    assert_eq!(st_cr, Status::BAD_REQUEST, "CR log: {body_cr}");
    assert!(body_cr.contains("125005"), "CR log: {body_cr}");

    let good_pp = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propertyupdate xmlns:D=\"DAV:\" xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">\
<D:set><D:prop><S:log>APPROVED-R16</S:log></D:prop></D:set></D:propertyupdate>";
    let (st_ok, body_ok) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      &format!("/r16b2/!svn/wbl/{act}/1"),
      &[&bob, "Content-Type: text/xml"],
      good_pp,
    )
    .await;
    assert_eq!(st_ok.code, 207, "valid wbl proppatch: {body_ok}");

    let delta = b"SVN\x00\x00\x00\x04\x01\x04\x84new\n";
    let (st_put, _) = drive_shard_http(
      &mut site,
      "PUT",
      &format!("/r16b2/!svn/wrk/{act}/trunk/ok.txt"),
      &[&bob, "Content-Type: application/vnd.svn-svndiff"],
      delta,
    )
    .await;
    assert_eq!(st_put, Status::NO_CONTENT);

    let merge_req = request("MERGE", "/r16b2", &[&bob, "Content-Type: text/xml"]);
    let Answer::Serve {
      exchange: mut ex, ..
    } = site.answer(&head(&merge_req)).await.answer
    else {
      panic!("MERGE must enter exchange");
    };
    let txn = ex
      .transaction_of_activity(act)
      .expect("activity transaction open");
    let stepped = ex
      .step_merge_transaction(&txn, "/", false, &[])
      .expect("step_merge_transaction must pause for pre-commit");
    assert!(matches!(stepped, super::SteppedMerge::Hook { .. }));

    assert_http_paused_merge_rejects_concurrent_mutations(&mut site, &bob, act, &txn).await;

    let (work, texts) = ex
      .resume_merge_transaction(&txn)
      .expect("resume_merge_transaction must succeed after rejected concurrent mutations");
    let landed = ex.land_merged(*work, &*texts, ClientGone::never()).await;
    assert_eq!(landed.status, 200);
    let props = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|rec| rec.revision_properties(2))
        .cloned()
    })
    .flatten()
    .expect("r2 revision properties");
    assert_eq!(
      props.get(b"svn:log".as_slice()).map(Vec::as_slice),
      Some(b"APPROVED-R16".as_slice())
    );
    assert!(!props.contains_key(b"svn:entry:committed-rev".as_slice()));
  });
}

/// Test-only `SvnStores` wrapper that narrows live shard policy to `Delete`-only immediately
/// before delegating `lock_verb` to `ServedRecords`, deterministically exercising the mid-
/// `pre-unlock` policy narrowing window (`A-947` Round 17 `R16-B1`) with zero external hooks.
#[derive(Clone)]
struct NarrowPolicyBeforeLockVerb {
  repo_name: &'static str,
  narrowed_rules: Vec<slates_ipc::protocol::PolicyRule>,
}

impl SvnStores for NarrowPolicyBeforeLockVerb {
  type Repository<'a> = <ServedRecords as SvnStores>::Repository<'a>;
  type Hold = <ServedRecords as SvnStores>::Hold;

  fn holds(&self, id: RepositoryId) -> bool {
    ServedRecords.holds(id)
  }

  fn hold(&mut self, id: RepositoryId) -> Option<Self::Hold> {
    ServedRecords.hold(id)
  }

  fn lend_held<T>(
    &mut self,
    hold: &Self::Hold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend_held(hold, principal, step)
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend(id, principal, step)
  }

  async fn lock_verb(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    path: &str,
    judge: impl FnOnce(
      &Lent<'_, Self::Repository<'_>>,
      &mut dyn FnMut() -> [u8; slates_svn::lock::UUID_BYTES],
    ) -> (Vec<slates_svn::lock::LockEntry>, super::HttpAnswer),
  ) -> Option<Result<super::HttpAnswer, crate::repository::svn_commit::Uncommitted>> {
    set_shard_policy(self.repo_name, 1, self.narrowed_rules.clone(), Vec::new());
    ServedRecords.lock_verb(id, principal, path, judge).await
  }
}

/// Helper: reads whether `/pub/secret/vault.txt` currently holds a live lock on shard repo `id`.
fn secret_vault_locked(id: RepositoryId) -> bool {
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .subversion_records(id)
      .and_then(|rec| {
        rec
          .locks()
          .get_lock("/pub/secret/vault.txt", slates_svn::lock::AprTime(0))
      })
      .is_some()
  })
  .unwrap_or(false)
}

/// Helper: returns the lock token currently held on `/pub/secret/vault.txt`.
fn secret_vault_token(id: RepositoryId) -> String {
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .subversion_records(id)
      .and_then(|rec| {
        rec
          .locks()
          .get_lock("/pub/secret/vault.txt", slates_svn::lock::AprTime(0))
      })
      .map(|lock| lock.token.as_str().to_owned())
  })
  .flatten()
  .expect("lock must exist on /pub/secret/vault.txt")
}

/// Helper: constructs a path policy rule for `Anyone`.
fn anyone_path_rule(
  pattern: &str,
  right: slates_ipc::protocol::PolicyRight,
  effect: slates_ipc::protocol::PolicyEffect,
) -> slates_ipc::protocol::PolicyRule {
  slates_ipc::protocol::PolicyRule {
    names: slates_ipc::protocol::PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right,
    effect,
    who: slates_ipc::protocol::PolicyWho::Anyone,
  }
}

/// Round-17 `R16-B1` (standalone HTTP `UNLOCK` fails closed `403` under `authorize_record_in`
/// when policy narrows mid-`pre-unlock` to `Delete`-only): Do let Bob lock `/pub/secret/vault.txt`
/// under `Submit + Delete`, then send `UNLOCK` through `NarrowPolicyBeforeLockVerb` which narrows
/// policy to `Delete`-only before landing `Record::Locks`. Expect: `UNLOCK` returns `403` and
/// `/pub/secret/vault.txt` remains locked.
#[test]
fn round17_r16_b1_http_standalone_unlock_denies_mid_hook_narrowing_to_delete_only() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Delete, PolicyEffect::Allow),
  ];
  let delete_only_secret = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Delete, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r17b1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r17b1", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let lock_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\">\
<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
    let (lock_st, lock_reply) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r17b1/pub/secret/vault.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(lock_st, Status::OK, "LOCK failed: {lock_reply}");
    let token = secret_vault_token(id);

    let mut narrow_site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      NarrowPolicyBeforeLockVerb {
        repo_name: "r17b1",
        narrowed_rules: delete_only_secret,
      },
    );
    let tok_hdr = format!("Lock-Token: <{token}>");
    let (unlock_st, unlock_body) = drive_shard_http(
      &mut narrow_site,
      "UNLOCK",
      "/r17b1/pub/secret/vault.txt",
      &[&bob, &tok_hdr],
      b"",
    )
    .await;
    assert_eq!(
      unlock_st,
      Status::FORBIDDEN,
      "mid-hook narrowed UNLOCK must return 403, got: {unlock_body}"
    );
    assert!(
      secret_vault_locked(id),
      "lock on /pub/secret/vault.txt must stay held after narrowed UNLOCK"
    );
  });
}

/// Helper: runs an HTTPv2 transaction on `r17b2` putting `/trunk/{file}` and merging with
/// `<S:lock-token-list>` for `pub/secret/vault.txt` and optional extra `MERGE` headers.
async fn run_r17b2_trunk_merge_with_secret_token(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  txn: &str,
  file: &str,
  token: &str,
  extra_merge_hdr: Option<&str>,
) -> (Status, String) {
  let (post_st, post_body) = drive_shard_http(
    site,
    "POST",
    "/r17b2/!svn/me",
    &[bob, "Content-Type: application/vnd.svn-skel"],
    b"( create-txn-with-props ( svn:log 5 r17b2 ) )",
  )
  .await;
  assert_eq!(post_st, Status::CREATED, "POST failed: {post_body}");
  let delta = b"SVN\x00\x00\x00\x04\x01\x04\x84new\n";
  let (put_st, put_body) = drive_shard_http(
    site,
    "PUT",
    &format!("/r17b2/!svn/txr/{txn}/trunk/{file}"),
    &[bob, "Content-Type: application/vnd.svn-svndiff"],
    delta,
  )
  .await;
  assert_eq!(put_st, Status::CREATED, "PUT failed: {put_body}");
  let merge_xml = format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
     <D:source><D:href>/r17b2/!svn/txn/{txn}</D:href></D:source>\
     <D:no-auto-merge/><D:no-checkout/>\
     <S:lock-token-list xmlns:S=\"svn:\"><S:lock>\
     <S:lock-path>pub/secret/vault.txt</S:lock-path><S:lock-token>{token}</S:lock-token>\
     </S:lock></S:lock-token-list></D:merge>"
  );
  let mut hdrs = vec![bob, "Content-Type: text/xml"];
  if let Some(extra) = extra_merge_hdr {
    hdrs.push(extra);
  }
  drive_shard_http(site, "MERGE", "/r17b2", &hdrs, merge_xml.as_bytes()).await
}

/// Round-17 `R16-B2` (HTTP `MERGE <S:lock-token-list>` refuses stripping a lock on an untouched
/// `Delete`-only path while allowing `X-SVN-Options: keep-locks` and real `DELETE` + `MERGE`):
/// Do narrow Bob to `Delete`-only on `/pub/secret` + `Submit` on `/trunk`, then run (1) untouched
/// `MERGE` with `lock-token-list` -> `403` and lock held, (2) same `MERGE` with
/// `X-SVN-Options: keep-locks` -> `200` and lock held, and (3) real `DELETE /pub/secret/vault.txt`
/// + `MERGE` -> `200` and lock released.
#[test]
fn round17_r16_b2_http_merge_rejects_untouched_delete_only_and_allows_keep_or_delete() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Delete, PolicyEffect::Allow),
  ];
  let delete_only_secret = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Delete, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r17b2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r17b2", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let lock_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\">\
<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
    let (lock_st, _) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r17b2/pub/secret/vault.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(lock_st, Status::OK);
    let token = secret_vault_token(id);

    set_shard_policy("r17b2", 1, delete_only_secret, Vec::new());

    // (1) Untouched /pub/secret/vault.txt with default keep-locks = false -> 403, lock kept.
    let (st_bypass, body_bypass) =
      run_r17b2_trunk_merge_with_secret_token(&mut site, &bob, "1-1", "a.txt", &token, None).await;
    assert_eq!(st_bypass, Status::FORBIDDEN, "bypass MERGE: {body_bypass}");
    assert!(secret_vault_locked(id));

    // (2) Untouched /pub/secret/vault.txt with X-SVN-Options: keep-locks -> 200, lock kept.
    let (st_keep, body_keep) = run_r17b2_trunk_merge_with_secret_token(
      &mut site,
      &bob,
      "1-2",
      "b.txt",
      &token,
      Some("X-SVN-Options: keep-locks"),
    )
    .await;
    assert_eq!(st_keep, Status::OK, "keep-locks MERGE: {body_keep}");
    assert!(secret_vault_locked(id));

    // (3) Real DELETE /pub/secret/vault.txt + MERGE -> 200, lock released.
    let (post_st, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r17b2/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 6 delete ) )",
    )
    .await;
    assert_eq!(post_st, Status::CREATED);
    let if_hdr = format!("If: (<{token}>)");
    let (del_st, del_body) = drive_shard_http(
      &mut site,
      "DELETE",
      "/r17b2/!svn/txr/2-3/pub/secret/vault.txt",
      &[&bob, &if_hdr],
      b"",
    )
    .await;
    assert_eq!(del_st, Status::NO_CONTENT, "DELETE failed: {del_body}");
    let del_merge = format!(
      "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
       <D:source><D:href>/r17b2/!svn/txn/2-3</D:href></D:source>\
       <D:no-auto-merge/><D:no-checkout/>\
       <S:lock-token-list xmlns:S=\"svn:\"><S:lock>\
       <S:lock-path>pub/secret/vault.txt</S:lock-path><S:lock-token>{token}</S:lock-token>\
       </S:lock></S:lock-token-list></D:merge>"
    );
    let (st_del_merge, body_del_merge) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r17b2",
      &[&bob, "Content-Type: text/xml"],
      del_merge.as_bytes(),
    )
    .await;
    assert_eq!(
      st_del_merge,
      Status::OK,
      "Delete-only real DELETE MERGE must succeed: {body_del_merge}"
    );
    assert!(
      !secret_vault_locked(id),
      "lock must be released after deleting /pub/secret/vault.txt"
    );
  });
}

/// Round-17 `R16-B3` (HTTP `DELETE !svn/txn/<txn>` and `DELETE !svn/act/<act>` during paused
/// `pre-commit` return `409 Conflict` / `160019` without killing the in-flight `MERGE`, while
/// normal `DELETE !svn/txn/<txn>` in `Phase::Driving` returns `204`): Do pause a DeltaV v1
/// activity `MERGE` in `SteppedMerge::Hook`, send both `DELETE !svn/txn/<txn>` and
/// `DELETE !svn/act/<act>`, resume and land r2 (`200 OK`), and verify a fresh driving transaction
/// still aborts `204`.
#[test]
fn round17_r16_b3_http_delete_txn_and_act_refused_during_pre_commit() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r17b3").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r17b3", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let act = "act-r17-b3";
    let (mk_st, _) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      &format!("/r17b3/!svn/act/{act}"),
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(mk_st, Status::CREATED);
    let (dir_st, _) = drive_shard_http(
      &mut site,
      "MKCOL",
      &format!("/r17b3/!svn/wrk/{act}/trunk/r17-dir"),
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(dir_st, Status::CREATED);

    let merge_req = request("MERGE", "/r17b3", &[&bob, "Content-Type: text/xml"]);
    let Answer::Serve {
      exchange: mut ex, ..
    } = site.answer(&head(&merge_req)).await.answer
    else {
      panic!("MERGE must enter exchange");
    };
    let txn = ex
      .transaction_of_activity(act)
      .expect("activity transaction open");
    let stepped = ex
      .step_merge_transaction(&txn, "/", false, &[])
      .expect("step_merge_transaction must pause");
    assert!(matches!(stepped, super::SteppedMerge::Hook { .. }));

    for path in [
      format!("/r17b3/!svn/txn/{txn}"),
      format!("/r17b3/!svn/act/{act}"),
    ] {
      let (st, body) = drive_shard_http(&mut site, "DELETE", &path, &[&bob], b"").await;
      assert_eq!(st, Status::CONFLICT, "DELETE {path}: {body}");
      assert!(body.contains("160019"), "DELETE {path}: {body}");
    }

    let (work, texts) = ex
      .resume_merge_transaction(&txn)
      .expect("in-flight MERGE must survive concurrent DELETEs");
    let landed = ex.land_merged(*work, &*texts, ClientGone::never()).await;
    assert_eq!(landed.status, 200);

    // After commit ended, DELETE !svn/act/<act> returns idempotent 204.
    let (st_done_act, _) = drive_shard_http(
      &mut site,
      "DELETE",
      &format!("/r17b3/!svn/act/{act}"),
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(st_done_act, Status::NO_CONTENT);

    // Normal Phase::Driving DELETE !svn/txn/<txn> returns 204 and evicts txn.
    let (post_st, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r17b3/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 abort ) )",
    )
    .await;
    assert_eq!(post_st, Status::CREATED);
    let (abort_st, _) =
      drive_shard_http(&mut site, "DELETE", "/r17b3/!svn/txn/2-2", &[&bob], b"").await;
    assert_eq!(abort_st, Status::NO_CONTENT);
  });
}

/// Round-17 `R16-S1` (`vcs_http::svn::route()` rejects `.` and `..` segments uniformly with
/// `400 Bad Request` at HTTP head time, matching `below_root()`): Do send `COPY`, `GET`, and
/// percent-encoded `%2e%2e` requests containing `.` or `..` segments. Expect: every request is
/// refused `400 Bad Request` at `SvnSite::answer`.
#[test]
fn round17_r16_s1_http_route_rejects_dot_segments_uniformly() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r17s1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r17s1", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let cases = [
      (
        "COPY",
        "/r17s1/!svn/rvr/1/trunk/../pub/secret/vault.txt",
        vec![bob.as_str(), "Destination: /r17s1/!svn/txr/1-1/trunk/leak"],
      ),
      ("GET", "/r17s1/trunk/./ok.txt", vec![bob.as_str()]),
      (
        "GET",
        "/r17s1/trunk/%2e%2e/pub/secret/vault.txt",
        vec![bob.as_str()],
      ),
      ("PROPFIND", "/r17s1/..", vec![bob.as_str()]),
    ];
    for (method, path, hdrs) in cases {
      let req = request(method, path, &hdrs);
      let Answer::Refuse { status, .. } = site.answer(&head(&req)).await.answer else {
        panic!("{method} {path} must refuse 400 at head time");
      };
      assert_eq!(status, Status::BAD_REQUEST, "{method} {path}");
    }
  });
}

/// Round-17 `R16-S2` (`SvnExchange::copy` extracts `If:` header lock tokens and passes them into
/// `DavCommit::present` with live `CommitRules`): Do send `COPY` into `/trunk/copy.txt` carrying
/// `If: (<token>)` on an open transaction and verify the token is recorded on `pending_tokens()`
/// for `/trunk/copy.txt`.
#[test]
fn round17_r16_s2_http_copy_extracts_if_header_lock_tokens() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r17s2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r17s2", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let lock_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\">\
<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
    let (lock_st, _) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r17s2/pub/secret/vault.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(lock_st, Status::OK);
    let token = secret_vault_token(id);

    let (post_st, _) = drive_shard_http(
      &mut site,
      "POST",
      "/r17s2/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn-with-props ( svn:log 5 copyl ) )",
    )
    .await;
    assert_eq!(post_st, Status::CREATED);

    // COPY into /trunk/copy.txt carrying If: (<token>) must present the token on /trunk/copy.txt
    // so pending_tokens() records it (and COPY onto a locked path passes lock verification).
    let if_hdr = format!("If: (<{token}>)");
    let (copy_st, copy_body) = drive_shard_http(
      &mut site,
      "COPY",
      "/r17s2/!svn/rvr/1/pub/ok.txt",
      &[
        &bob,
        "Destination: /r17s2/!svn/txr/1-1/trunk/copy.txt",
        &if_hdr,
      ],
      b"",
    )
    .await;
    assert_eq!(copy_st, Status::CREATED, "COPY failed: {copy_body}");
    let bob_principal = Principal::Uid {
      host: slates_db::HostId(0),
      uid: STRANGER,
    };
    let presented_on_txn = ServedRecords
      .on_commit(id, &bob_principal, "1-1", |commit, _| {
        commit.pending_tokens()
      })
      .flatten()
      .expect("txn 1-1 must still be open");
    assert_eq!(
      presented_on_txn,
      vec![("/trunk/copy.txt".to_owned(), token)],
      "COPY must extract If: header lock token onto target path"
    );
  });
}

/// Seeds r1 for `R17-W2` with `/trunk/sub/{a.txt,b.txt,a b.txt,a%20b.txt}` and
/// `/pub/secret/vault.txt`.
async fn seed_r18_w2_tree(id: RepositoryId) {
  let row = |path: &str, kind: NodeKind, bytes: Option<&[u8]>| slates_svn::index::ChangedPath {
    path: path.to_owned(),
    action: slates_svn::index::Action::Add,
    kind,
    copy_from: None,
    text: bytes.map(|body| slates_svn::index::Text {
      identity: *blake3::hash(body).as_bytes(),
      md5: [0; 16],
      sha1: [0; 20],
      size: u64::try_from(body.len()).unwrap(),
    }),
    properties: None,
    mergeinfo_modified: false,
  };
  let rev = slates_svn::commit::revision::Revision {
    head: 0,
    record: RevisionRecord {
      transaction: "0-1".to_owned(),
      changes: vec![
        row("/trunk", NodeKind::Directory, None),
        row("/trunk/sub", NodeKind::Directory, None),
        row("/trunk/sub/a.txt", NodeKind::File, Some(b"a\n")),
        row("/trunk/sub/b.txt", NodeKind::File, Some(b"b\n")),
        row("/trunk/sub/a b.txt", NodeKind::File, Some(b"sp\n")),
        row("/trunk/sub/a%20b.txt", NodeKind::File, Some(b"pct\n")),
        row("/pub", NodeKind::Directory, None),
        row("/pub/secret", NodeKind::Directory, None),
        row("/pub/secret/vault.txt", NodeKind::File, Some(b"sec\n")),
      ],
    },
    properties: BTreeMap::from([
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:date".to_vec(), DATE.as_bytes().to_vec()),
      (b"svn:log".to_vec(), b"seed-r18-w2".to_vec()),
    ]),
    contents: [
      b"a\n".as_slice(),
      b"b\n".as_slice(),
      b"sp\n".as_slice(),
      b"pct\n".as_slice(),
      b"sec\n".as_slice(),
    ]
    .into_iter()
    .map(|b| (*blake3::hash(b).as_bytes(), b.to_vec()))
    .collect(),
    stored: BTreeMap::new(),
    lock_entries: Vec::new(),
  };
  let owner = crate::repository::svn_commit::tests::owner();
  let landed = crate::repository::svn_commit::land_revision((&owner, id), rev, None)
    .await
    .expect("shard alive");
  assert!(landed.is_ok(), "seed r18 w2 revision failed: {landed:?}");
}

/// Locks `repo_path` over HTTP and returns its lock token from shard state.
async fn lock_http_path(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  id: RepositoryId,
  repo_name: &str,
  repo_path: &str,
  auth: &str,
) -> String {
  let lock_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\">\
<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
  let (st, body) = drive_shard_http(
    site,
    "LOCK",
    &format!("/{repo_name}{repo_path}"),
    &[auth, "Content-Type: text/xml"],
    lock_body,
  )
  .await;
  assert_eq!(st, Status::OK, "LOCK {repo_path} failed: {body}");
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .subversion_records(id)
      .and_then(|records| records.locks().get_lock(repo_path, super::AprTime(0)))
      .map(|lock| lock.token.as_str().to_owned())
  })
  .flatten()
  .expect("lock must be recorded")
}

/// Opens a new HTTPv2 commit transaction and returns its transaction name (e.g. `"1-1"`).
async fn open_http_txn(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  repo_name: &str,
  auth: &str,
) -> String {
  let req = request(
    "POST",
    &format!("/{repo_name}/!svn/me"),
    &[auth, "Content-Type: application/vnd.svn-skel"],
  );
  let Answer::Serve { mut exchange, .. } = site.answer(&head(&req)).await.answer else {
    panic!("POST !svn/me must enter SvnExchange");
  };
  exchange.body(b"( create-txn )").await.unwrap();
  exchange.body_end(ClientGone::never()).await.unwrap();
  assert_eq!(exchange.reply_status(), Status::CREATED);
  let fields = exchange.reply_fields().await.unwrap();
  fields
    .into_iter()
    .find(|(k, _)| k.eq_ignore_ascii_case(b"SVN-Txn-Name"))
    .map(|(_, v)| String::from_utf8(v).unwrap())
    .expect("POST !svn/me must return SVN-Txn-Name")
}

/// Returns `pending_tokens()` on open transaction `txn` for Bob.
fn bob_pending_tokens(id: RepositoryId, txn: &str) -> Vec<(String, String)> {
  let bob = Principal::Uid {
    host: slates_db::HostId(0),
    uid: STRANGER,
  };
  ServedRecords
    .on_commit(id, &bob, txn, |commit, _| commit.pending_tokens())
    .flatten()
    .expect("txn must be open")
}

/// Verifies multi-resource combined tagged `If:` on `DELETE` preserves every tagged child lock.
async fn assert_r17_w2_tagged_if_combined_delete(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  id: RepositoryId,
  bob: &str,
  tok_a: &str,
  tok_b: &str,
) {
  let txn1 = open_http_txn(site, "r18w2", bob).await;
  let combined_if = format!(
    "If: <http://127.0.0.1:8080/r18w2/trunk/sub/a.txt> (<{tok_a}>) \
     <http://127.0.0.1:8080/r18w2/trunk/sub/b.txt> (<{tok_b}>)"
  );
  let (st_del, body_del) = drive_shard_http(
    site,
    "DELETE",
    &format!("/r18w2/!svn/txr/{txn1}/trunk/sub"),
    &[bob, &combined_if],
    b"",
  )
  .await;
  assert_eq!(st_del, Status::NO_CONTENT, "DELETE failed: {body_del}");
  assert_eq!(
    bob_pending_tokens(id, &txn1),
    vec![
      ("/trunk/sub/a.txt".to_owned(), tok_a.to_owned()),
      ("/trunk/sub/b.txt".to_owned(), tok_b.to_owned()),
    ]
  );
}

/// Verifies repeated `If:` headers, percent-encoded literal tags, `!svn/txr/<txn>` tags, ETag/Not
/// filtering on `COPY`, and no-tag fallback on `PUT`.
async fn assert_r17_w2_tagged_if_repeated_copy_and_untagged_put(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  id: RepositoryId,
  bob: &str,
  tok_a: &str,
  tok_b: &str,
) {
  // Repeated If: headers, percent-encoded paths (a%20b.txt & a%2520b.txt), !svn/txr tag,
  // quoted ETag carrying `<opaquelocktoken:fake>`, and negated `Not <opaquelocktoken:neg>`.
  let txn2 = open_http_txn(site, "r18w2", bob).await;
  let hdr_sp = format!(
    "If: </r18w2/trunk/sub/a%20b.txt> ([\"<opaquelocktoken:fake>\"] Not <opaquelocktoken:neg> <{tok_a}>)"
  );
  let hdr_pct = format!("If: <http://h/r18w2/trunk/sub/a%2520b.txt> (<{tok_b}>)");
  let hdr_txr = format!("If: </r18w2/!svn/txr/{txn2}/trunk/sub/b.txt> (<{tok_b}>)");
  let (st_cp, body_cp) = drive_shard_http(
    site,
    "COPY",
    "/r18w2/!svn/rvr/1/trunk/sub/a.txt",
    &[
      bob,
      &format!("Destination: /r18w2/!svn/txr/{txn2}/trunk/copied.txt"),
      &hdr_sp,
      &hdr_pct,
      &hdr_txr,
    ],
    b"",
  )
  .await;
  assert_eq!(st_cp, Status::CREATED, "COPY failed: {body_cp}");
  assert_eq!(
    bob_pending_tokens(id, &txn2),
    vec![
      ("/trunk/sub/a b.txt".to_owned(), tok_a.to_owned()),
      ("/trunk/sub/a%20b.txt".to_owned(), tok_b.to_owned()),
      ("/trunk/sub/b.txt".to_owned(), tok_b.to_owned()),
    ]
  );

  // No-tag fallback on PUT falls back to request path.
  let no_tag_if = format!("If: (<{tok_a}>)");
  let delta = b"SVN\x00\x00\x00\x04\x01\x04\x84new\n";
  let (st_put, body_put) = drive_shard_http(
    site,
    "PUT",
    &format!("/r18w2/!svn/txr/{txn2}/trunk/sub/a.txt"),
    &[bob, "Content-Type: application/vnd.svn-svndiff", &no_tag_if],
    delta,
  )
  .await;
  assert_eq!(st_put, Status::NO_CONTENT, "PUT failed: {body_put}");
  assert!(
    bob_pending_tokens(id, &txn2).contains(&("/trunk/sub/a.txt".to_owned(), tok_a.to_owned()))
  );
}

/// Verifies `R17-W2` malformed/hostile `If:` rejection (`400`) and tagged-path authz (`403`).
async fn assert_r17_w2_tagged_if_negative_cases(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  tok_a: &str,
) {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let txn = open_http_txn(site, "r18w2", bob).await;
  let bad_ifs = [
    format!("If: <http://127.0.0.1/other-repo/trunk/sub/a.txt> (<{tok_a}>)"),
    format!("If: </r18w2/trunk/../pub/secret/vault.txt> (<{tok_a}>)"),
    format!("If: </r18w2/trunk/sub/a%2Fb.txt> (<{tok_a}>)"),
    format!("If: </r18w2/trunk/sub/a%00b.txt> (<{tok_a}>)"),
    format!("If: </r18w2/!svn/txr/99-99/trunk/sub/a.txt> (<{tok_a}>)"),
    format!("If: </r18w2/trunk/sub/a.txt?q=1> (<{tok_a}>)"),
    "If: <http://127.0.0.1/r18w2/trunk/sub/a.txt>".to_owned(),
    format!("If: (<{tok_a}>) </r18w2/trunk/sub/b.txt> (<{tok_a}>)"),
  ];
  for bad in &bad_ifs {
    let (st, body) = drive_shard_http(
      site,
      "DELETE",
      &format!("/r18w2/!svn/txr/{txn}/trunk/sub/a.txt"),
      &[bob, bad],
      b"",
    )
    .await;
    assert_eq!(st, Status::BAD_REQUEST, "bad {bad} must return 400: {body}");
  }

  // Narrow Bob's policy to deny /pub/secret while allowing /trunk; tagging /pub/secret/vault.txt
  // on an allowed DELETE /trunk/sub/a.txt must check authz on the TAGGED path -> 403 Forbidden.
  set_shard_policy(
    "r18w2",
    1,
    vec![
      anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
      anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
      anyone_path_rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
      anyone_path_rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
    ],
    Vec::new(),
  );
  let denied_tag_if = format!("If: <http://127.0.0.1/r18w2/pub/secret/vault.txt> (<{tok_a}>)");
  let (st_403, body_403) = drive_shard_http(
    site,
    "DELETE",
    &format!("/r18w2/!svn/txr/{txn}/trunk/sub/a.txt"),
    &[bob, &denied_tag_if],
    b"",
  )
  .await;
  assert_eq!(
    st_403,
    Status::FORBIDDEN,
    "unauthorized tagged path must return 403: {body_403}"
  );
}

/// Round-18 `R17-W2` (RFC 4918 §10.4 `If:` tagged-list lock tokens across `DELETE`, `COPY`, and
/// `PUT`): Do test multi-resource combined and repeated `If:` headers, percent-encoded literal
/// filenames (`a%20b.txt`, `a%2520b.txt`), `!svn/txr/<txn>` tags, ETag/Not filtering, no-tag
/// fallback, hostile/malformed tags (`400`), and unauthorized tagged paths (`403`). Expect: every
/// valid lock token binds to its exact tagged path without overwriting siblings, hostile tags
/// return `400`, and unauthorized tagged paths return `403`.
#[test]
fn round18_r17_w2_http_if_tagged_lock_tokens_preserve_per_resource_paths_and_authz() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r18w2").await;
    seed_r18_w2_tree(id).await;
    set_shard_policy("r18w2", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let tok_a = lock_http_path(&mut site, id, "r18w2", "/trunk/sub/a.txt", &bob).await;
    let tok_b = lock_http_path(&mut site, id, "r18w2", "/trunk/sub/b.txt", &bob).await;
    assert_r17_w2_tagged_if_combined_delete(&mut site, id, &bob, &tok_a, &tok_b).await;
    assert_r17_w2_tagged_if_repeated_copy_and_untagged_put(&mut site, id, &bob, &tok_a, &tok_b)
      .await;
    assert_r17_w2_tagged_if_negative_cases(&mut site, &bob, &tok_a).await;
  });
}

/// Test `SvnStores` wrapper that revokes Bob's `Submit` permission right when `begin_transaction`
/// reads `pending_base()` before `start-commit` completes (`A-947` Round-18 `R17-S1`).
#[derive(Clone)]
struct RevokeWriteBeforeStartCommitResume {
  repo_name: &'static str,
  revoked: &'static std::cell::Cell<bool>,
}

impl SvnStores for RevokeWriteBeforeStartCommitResume {
  type Repository<'a> = <ServedRecords as SvnStores>::Repository<'a>;
  type Hold = <ServedRecords as SvnStores>::Hold;

  fn holds(&self, id: RepositoryId) -> bool {
    ServedRecords.holds(id)
  }

  fn hold(&mut self, id: RepositoryId) -> Option<Self::Hold> {
    ServedRecords.hold(id)
  }

  fn lend_held<T>(
    &mut self,
    hold: &Self::Hold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend_held(hold, principal, step)
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend(id, principal, step)
  }

  fn begin_commit(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    activity: Option<&str>,
    setup_of: impl FnOnce(String, super::AprTime) -> super::Setup,
  ) -> Option<Result<(String, Option<super::Due>), super::HttpAnswer>> {
    ServedRecords.begin_commit(id, principal, activity, setup_of)
  }

  fn on_commit<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    name: &str,
    step: impl FnOnce(&mut super::DavCommit, &super::CommitWorld<'_, super::SvnView<'_>>) -> T,
  ) -> Option<Option<T>> {
    let result = ServedRecords.on_commit(id, principal, name, step);
    if !self.revoked.replace(true) {
      use slates_ipc::protocol::{PolicyEffect, PolicyRight};
      set_shard_policy(
        self.repo_name,
        1,
        vec![anyone_path_rule(
          "/",
          PolicyRight::Read,
          PolicyEffect::Allow,
        )],
        Vec::new(),
      );
    }
    result
  }
}

/// Round-18 `R17-S1` (`SvnExchange::begin_transaction` re-checks `live_write_repo()` after async
/// `start-commit` completes): Do start `POST /r18s1/!svn/me` while Bob holds `Submit`, revoke
/// Bob's `Submit` during the `start-commit` pause before `resume_begin`, and check the response
/// and open transaction table. Expect: `POST !svn/me` returns `403 Forbidden` and evicts the
/// paused transaction (`DELETE !svn/txn/1-1` returns `404`).
#[test]
fn round18_r17_s1_http_begin_transaction_rechecks_live_write_after_start_commit() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r18s1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r18s1", 0, allow_all, Vec::new());

    let revoked: &'static std::cell::Cell<bool> = Box::leak(Box::new(std::cell::Cell::new(false)));
    let stores = RevokeWriteBeforeStartCommitResume {
      repo_name: "r18s1",
      revoked,
    };
    let mut site = SvnSite::new(REALM.to_owned(), ROOM, Tokens, ShardCatalogRepos, stores);
    let bob = basic("bob", STRANGER_TOKEN);
    let (st_post, body_post) = drive_shard_http(
      &mut site,
      "POST",
      "/r18s1/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert!(
      revoked.get(),
      "non-vacuity: write policy must have been revoked"
    );
    assert_eq!(
      st_post,
      Status::FORBIDDEN,
      "revoked write during start-commit must return 403: {body_post}"
    );
    let bob_principal = Principal::Uid {
      host: slates_db::HostId(0),
      uid: STRANGER,
    };
    let still_open = ServedRecords
      .on_commit(id, &bob_principal, "1-1", |commit, _| !commit.over())
      .flatten();
    assert_eq!(
      still_open, None,
      "aborted transaction must be evicted after post-start-commit 403"
    );
  });
}

/// Round-18 `R17-S2` (`POST !svn/me` invalid revprops align with DeltaV v1 `PROPPATCH !svn/wbl`
/// HTTP `400 Bad Request`): Do send `POST /r18s2/!svn/me` with `\r` in `svn:log` (`125005`),
/// bogus `svn:date` (`125005`), and forbidden `svn:entry:committed-rev` (`165002`). Expect: every
/// request returns HTTP `400 Bad Request` with its typed `errcode`.
#[test]
fn round18_r17_s2_http_post_me_invalid_revprops_return_400_bad_request() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r18s2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r18s2", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let cases: [(&[u8], &str, &str); 3] = [
      (
        b"( create-txn-with-props ( svn:log 5 a\r\nb ) )",
        "125005",
        "CR in svn:log",
      ),
      (
        b"( create-txn-with-props ( svn:log 2 \xff\xfe ) )",
        "125005",
        "non-UTF-8 svn:log",
      ),
      (
        b"( create-txn-with-props ( svn:entry:committed-rev 2 99 ) )",
        "165002",
        "svn:entry:*",
      ),
    ];
    for (skel, code, label) in cases {
      let (st, body) = drive_shard_http(
        &mut site,
        "POST",
        "/r18s2/!svn/me",
        &[&bob, "Content-Type: application/vnd.svn-skel"],
        skel,
      )
      .await;
      assert_eq!(st, Status::BAD_REQUEST, "{label} must return 400: {body}");
      assert!(
        body.contains(&format!("errcode=\"{code}\"")),
        "{label} must carry errcode={code}: {body}"
      );
    }
  });
}

/// Helper: builds a minimal `MERGE` XML body for `/{repo}/!svn/txn/{txn}`.
fn merge_txn_xml(repo: &str, txn: &str) -> Vec<u8> {
  format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:merge xmlns:D=\"DAV:\">\
     <D:source><D:href>/{repo}/!svn/txn/{txn}</D:href></D:source>\
     <D:no-auto-merge/><D:no-checkout/></D:merge>"
  )
  .into_bytes()
}

/// Helper: starts a streaming `PUT` exchange and sends `first_chunk` without calling `body_end`.
async fn start_streaming_put(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  path: &str,
  auth: &str,
  first_chunk: &[u8],
) -> SvnExchange<ServedRecords> {
  let req = request(
    "PUT",
    path,
    &[auth, "Content-Type: application/vnd.svn-svndiff"],
  );
  let Answer::Serve { mut exchange, .. } = site.answer(&head(&req)).await.answer else {
    panic!("PUT {path} must enter SvnExchange");
  };
  exchange
    .body(first_chunk)
    .await
    .expect("first streaming PUT chunk must succeed");
  exchange
}

/// Helper: asserts concurrent `PUT`, `MERGE`, and `DELETE !svn/txn` all return `409 / 160019`
/// while an active streaming `PUT` holds `txn`, without disturbing the active stream.
async fn assert_concurrent_ops_blocked_while_streaming_put(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  repo: &str,
  txn: &str,
  auth: &str,
) {
  let (st_put2, body_put2) = drive_shard_http(
    site,
    "PUT",
    &format!("/{repo}/!svn/txr/{txn}/trunk/other.txt"),
    &[auth, "Content-Type: application/vnd.svn-svndiff"],
    b"SVN\x00\x00\x00\x04\x01\x04\x84bad\n",
  )
  .await;
  assert_eq!(st_put2, Status::CONFLICT, "concurrent PUT: {body_put2}");
  assert!(body_put2.contains("160019"), "concurrent PUT: {body_put2}");

  let (st_merge, body_merge) = drive_shard_http(
    site,
    "MERGE",
    &format!("/{repo}"),
    &[auth, "Content-Type: text/xml"],
    &merge_txn_xml(repo, txn),
  )
  .await;
  assert_eq!(st_merge, Status::CONFLICT, "concurrent MERGE: {body_merge}");
  assert!(
    body_merge.contains("160019"),
    "concurrent MERGE: {body_merge}"
  );

  let (st_del, body_del) = drive_shard_http(
    site,
    "DELETE",
    &format!("/{repo}/!svn/txn/{txn}"),
    &[auth],
    b"",
  )
  .await;
  assert_eq!(st_del, Status::CONFLICT, "concurrent DELETE: {body_del}");
  assert!(body_del.contains("160019"), "concurrent DELETE: {body_del}");
}

/// Round-19 `R18-W1` (HTTP streaming `PUT` `Drop` cleanup, concurrent `PUT`/`MERGE`/`DELETE`
/// exclusion, and healthy completion): Do (1) start a streaming `PUT` with partial svndiff bytes
/// and drop the `SvnExchange` mid-stream -> txn is aborted and `MERGE` returns `404`; (2) start a
/// streaming `PUT` on a fresh txn, hit it concurrently with `PUT #2`, `MERGE`, and `DELETE
/// !svn/txn` -> all return `409 / 160019` without disturbing `PUT #1`; finish `PUT #1` -> `201`
/// and `MERGE` -> `200`, reading back exact committed bytes.
#[test]
fn round19_r18_w1_http_streaming_put_drop_concurrent_put_and_merge() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r19w1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r19w1", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    // (1) Dropped mid-stream PUT aborts and evicts the transaction.
    let txn1 = open_http_txn(&mut site, "r19w1", &bob).await;
    let dropped = start_streaming_put(
      &mut site,
      &format!("/r19w1/!svn/txr/{txn1}/trunk/dropped.txt"),
      &bob,
      b"SVN\x00",
    )
    .await;
    drop(dropped);
    let (st_after_drop, body_after_drop) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r19w1",
      &[&bob, "Content-Type: text/xml"],
      &merge_txn_xml("r19w1", &txn1),
    )
    .await;
    assert_eq!(
      st_after_drop,
      Status::NOT_FOUND,
      "MERGE after dropped streaming PUT must return 404: {body_after_drop}"
    );

    // (2) Active streaming PUT blocks concurrent PUT/MERGE/DELETE (409 / 160019), then finishes.
    let txn2 = open_http_txn(&mut site, "r19w1", &bob).await;
    let delta = b"SVN\x00\x00\x00\x06\x01\x06\x86hello\n";
    let mut active = start_streaming_put(
      &mut site,
      &format!("/r19w1/!svn/txr/{txn2}/trunk/live.txt"),
      &bob,
      &delta[..5],
    )
    .await;
    assert_concurrent_ops_blocked_while_streaming_put(&mut site, "r19w1", &txn2, &bob).await;
    active.body(&delta[5..]).await.unwrap();
    active.body_end(ClientGone::never()).await.unwrap();
    assert_eq!(active.reply_status(), Status::CREATED);

    let (st_ok, body_ok) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r19w1",
      &[&bob, "Content-Type: text/xml"],
      &merge_txn_xml("r19w1", &txn2),
    )
    .await;
    assert_eq!(st_ok, Status::OK, "MERGE after completed PUT: {body_ok}");
    let (st_get, body_get) =
      drive_shard_http(&mut site, "GET", "/r19w1/trunk/live.txt", &[&bob], b"").await;
    assert_eq!(st_get, Status::OK);
    assert_eq!(body_get, "hello\n");
  });
}

/// Helper: asserts `R18-S1` atomic multi-resource tagged `If:` authz leaves zero tokens on `403`.
async fn assert_r18_s1_http_atomic_if_authz(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  id: RepositoryId,
  bob: &str,
  tok_a: &str,
  tok_sec: &str,
) {
  let txn = open_http_txn(site, "r19s", bob).await;
  let mixed_if =
    format!("If: </r19s/trunk/sub/a.txt> (<{tok_a}>) </r19s/pub/secret/vault.txt> (<{tok_sec}>)");
  let (st, body) = drive_shard_http(
    site,
    "DELETE",
    &format!("/r19s/!svn/txr/{txn}/trunk/sub/a.txt"),
    &[bob, &mixed_if],
    b"",
  )
  .await;
  assert_eq!(st, Status::FORBIDDEN, "mixed If must return 403: {body}");
  assert!(
    bob_pending_tokens(id, &txn).is_empty(),
    "atomic present_all must leave zero tokens after 403"
  );
}

/// Helper: asserts `R18-S3` malformed `X-SVN-Version-Name` returns HTTP `400 Bad Request`.
async fn assert_r18_s3_malformed_version_name(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  txn: &str,
) {
  let path = format!("/r19s/!svn/txr/{txn}/trunk/sub/a.txt");
  let cases: [(&str, &[&str], &[u8]); 3] = [
    (
      "PUT",
      &[
        bob,
        "Content-Type: application/vnd.svn-svndiff",
        "X-SVN-Version-Name: bogus",
      ],
      b"SVN\x00\x00\x00\x04\x01\x04\x84new\n",
    ),
    ("DELETE", &[bob, "X-SVN-Version-Name: -2"], b""),
    (
      "PROPPATCH",
      &[bob, "Content-Type: text/xml", "X-SVN-Version-Name: 99999999999999999999999"],
      b"<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\" xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\"><D:set><D:prop><C:k>v</C:k></D:prop></D:set></D:propertyupdate>",
    ),
  ];
  for (method, hdrs, body) in cases {
    let (st, reply) = drive_shard_http(site, method, &path, hdrs, body).await;
    assert_eq!(
      st,
      Status::BAD_REQUEST,
      "{method} with malformed X-SVN-Version-Name must return 400: {reply}"
    );
  }
}

/// Helper: asserts `R18-S4` query (`?`) and fragment (`#`) rejection in `below_root` and `COPY`.
async fn assert_r18_s4_below_root_and_copy(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  txn: &str,
) {
  assert_eq!(super::below_root("/r19s/trunk/a?x=1", "/r19s"), None);
  assert_eq!(super::below_root("/r19s/trunk/a#frag", "/r19s"), None);
  assert_eq!(
    super::below_root("http://127.0.0.1/r19s/!svn/txn/1-1?x=1", "/r19s"),
    None
  );
  for dst in [
    format!("Destination: /r19s/!svn/txr/{txn}/trunk/q.txt?x=1"),
    format!("Destination: /r19s/!svn/txr/{txn}/trunk/f.txt#frag"),
  ] {
    let (st, body) = drive_shard_http(
      site,
      "COPY",
      "/r19s/!svn/rvr/1/trunk/sub/a.txt",
      &[bob, &dst],
      b"",
    )
    .await;
    assert_eq!(
      st,
      Status::BAD_REQUEST,
      "COPY {dst} must return 400: {body}"
    );
  }
}

/// Helper: asserts `R18-S4` query (`?`) and fragment (`#`) rejection in `MERGE` and `CHECKOUT`.
async fn assert_r18_s4_below_root_query_and_fragment_rejected(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  txn: &str,
) {
  assert_r18_s4_below_root_and_copy(site, bob, txn).await;

  let merge_q = format!(
    "<?xml version=\"1.0\"?><D:merge xmlns:D=\"DAV:\">\
     <D:source><D:href>/r19s/!svn/txn/{txn}?x=1</D:href></D:source>\
     <D:no-auto-merge/><D:no-checkout/></D:merge>"
  );
  let (st_m, body_m) = drive_shard_http(
    site,
    "MERGE",
    "/r19s",
    &[bob, "Content-Type: text/xml"],
    merge_q.as_bytes(),
  )
  .await;
  assert_eq!(
    st_m,
    Status::NOT_IMPLEMENTED,
    "MERGE ?query must refuse via below_root (501): {body_m}"
  );

  let checkout_q = b"<?xml version=\"1.0\"?><D:checkout xmlns:D=\"DAV:\">\
    <D:activity-set><D:href>/r19s/!svn/act/a#frag</D:href></D:activity-set></D:checkout>";
  let (st_c, body_c) = drive_shard_http(
    site,
    "CHECKOUT",
    "/r19s/!svn/ver/1/trunk/sub/a.txt",
    &[bob, "Content-Type: text/xml"],
    checkout_q,
  )
  .await;
  assert_eq!(
    st_c,
    Status::CONFLICT,
    "CHECKOUT #frag must refuse via below_root (409): {body_c}"
  );
}

/// Round-19 `R18-S1`, `R18-S3`, `R18-S4` (atomic multi-resource tagged `If:` authz, malformed
/// `X-SVN-Version-Name` -> `400`, and `below_root` `?`/`#` rejection across `COPY`/`MERGE`/
/// `CHECKOUT`): Do verify all three over live HTTP shard state. Expect: atomic `403` with zero
/// leaked tokens, `400` on every malformed `X-SVN-Version-Name`, and `400` on every `?`/`#`
/// location header or XML href.
#[test]
fn round19_r18_s1_s3_s4_http_atomic_if_version_name_and_below_root_query_fragment() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let deny_secret = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
    anyone_path_rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r19s").await;
    seed_r18_w2_tree(id).await;
    set_shard_policy("r19s", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let tok_a = lock_http_path(&mut site, id, "r19s", "/trunk/sub/a.txt", &bob).await;
    let tok_sec = lock_http_path(&mut site, id, "r19s", "/pub/secret/vault.txt", &bob).await;

    set_shard_policy("r19s", 1, deny_secret, Vec::new());
    assert_r18_s1_http_atomic_if_authz(&mut site, id, &bob, &tok_a, &tok_sec).await;
    let txn = open_http_txn(&mut site, "r19s", &bob).await;
    assert_r18_s3_malformed_version_name(&mut site, &bob, &txn).await;
    assert_r18_s4_below_root_query_and_fragment_rejected(&mut site, &bob, &txn).await;
  });
}

/// Round-19 `R18-S5` (`ServedRecords::lock_verb` enforces live path `Submit` authorization BEFORE
/// `judge` even when `entries.is_empty()`): Do let Alice lock `/pub/secret/vault.txt`, then send
/// Bob's non-stealing `LOCK` through `NarrowPolicyBeforeLockVerb` which revokes `Submit` on
/// `/pub/secret` mid-hook before `lock_verb`. Expect: HTTP `403 Forbidden` (not `423 Locked`),
/// closing the post-revocation lock-state oracle.
#[test]
fn round19_r18_s5_lock_verb_denies_403_not_423_when_revoked_mid_hook_with_empty_entries() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let revoke_secret = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r19s5").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r19s5", 0, allow_all, Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let alice = basic("alice", OWNER_TOKEN);
    let bob = basic("bob", STRANGER_TOKEN);
    let lock_body = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\">\
<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
    let (alice_st, alice_body) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r19s5/pub/secret/vault.txt",
      &[&alice, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(alice_st, Status::OK, "Alice LOCK failed: {alice_body}");

    let mut narrow_site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      NarrowPolicyBeforeLockVerb {
        repo_name: "r19s5",
        narrowed_rules: revoke_secret,
      },
    );
    let (bob_st, bob_body) = drive_shard_http(
      &mut narrow_site,
      "LOCK",
      "/r19s5/pub/secret/vault.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(
      bob_st,
      Status::FORBIDDEN,
      "mid-hook revoked LOCK on already-locked path must return 403 (not 423): {bob_body}"
    );
    assert!(
      secret_vault_locked(id),
      "Alice's lock must remain intact on /pub/secret/vault.txt"
    );
  });
}

/// Helper: runs `SvnSite::answer` on a raw HTTP head buffer (allowing non-UTF-8 `obs-text` bytes
/// in single-valued control headers for `R19-W3`).
async fn answer_status_raw<S: SvnStores + Clone>(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, S>,
  raw: &[u8],
) -> Status {
  match site.answer(&head(raw)).await.answer {
    Answer::Serve { .. } => Status::OK,
    Answer::Refuse { status, .. } | Answer::RefuseWithBody { status, .. } => status,
    Answer::Move { .. } => panic!("unexpected shard move"),
  }
}

/// Round-20 `R19-W2` (HTTP `ServedRecords::change_revision_property` post-hook live authz before
/// comparing `old_value_p`): Do seed r1 with a secret `svn:log`, revoke `bob`'s write access
/// (then read access on `/pub/secret` while keeping write), and call `change_revision_property`
/// with both a wrong `old_value` guess and the exact `old_value`. Expect: write revocation returns
/// `170001` identically for wrong and exact guesses, and read revocation returns `220001`
/// identically — never `160049` (eliminating the secret-revprop equality oracle).
#[test]
fn round20_r19_w2_http_change_revprop_revoked_mid_hook_closes_old_value_oracle() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  use slates_svn::serve::RevisionPropertyChange;

  let deny_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Deny),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Deny),
  ];
  let deny_secret_read = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    anyone_path_rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
  ];
  let bob_principal = principal(STRANGER);
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r20w2").await;
    seed_shard_svn_tree(id).await;
    let secret = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|records| records.revision_properties(1))
        .and_then(|props| props.get(b"svn:log".as_slice()).cloned())
    })
    .flatten()
    .unwrap_or_default();
    let wrong = RevisionPropertyChange {
      revision: 1,
      name: b"svn:log".to_vec(),
      value: Some(b"mutated".to_vec()),
      expected: Some(Some(b"WRONG_GUESS".to_vec())),
    };
    let exact = RevisionPropertyChange {
      revision: 1,
      name: b"svn:log".to_vec(),
      value: Some(b"mutated".to_vec()),
      expected: Some(Some(secret)),
    };

    set_shard_policy("r20w2", 0, deny_all, Vec::new());
    for (label, change) in [("wrong", &wrong), ("exact", &exact)] {
      let err = ServedRecords
        .change_revision_property(id, &bob_principal, change)
        .await
        .expect("store held")
        .expect_err("revoked write must refuse");
      assert_eq!(
        err.first().map(|(code, _)| *code),
        Some(crate::vcs_svn::NOT_AUTHORIZED),
        "write revoked ({label}) must return E170001 (never E160049): {err:?}"
      );
    }

    set_shard_policy("r20w2", 1, deny_secret_read, Vec::new());
    for (label, change) in [("wrong", &wrong), ("exact", &exact)] {
      let err = ServedRecords
        .change_revision_property(id, &bob_principal, change)
        .await
        .expect("store held")
        .expect_err("unreadable revision must refuse");
      assert_eq!(
        err.first().map(|(code, _)| *code),
        Some(crate::vcs_svn::AUTHZ_UNREADABLE),
        "read revoked ({label}) must return E220001 (never E160049): {err:?}"
      );
    }
  });
}

/// Helper: asserts every duplicate single-valued DAV/SVN control header returns `400 Bad Request`.
async fn assert_r19_w3_duplicate_headers(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  txn: &str,
) {
  let txr = format!("/r20w3/!svn/txr/{txn}/trunk/ok.txt");
  let cases: [(&str, &str, &[&str]); 9] = [
    (
      "LOCK",
      "/r20w3/trunk/ok.txt",
      &[bob, "X-SVN-Version-Name: 0", "X-SVN-Version-Name: 0"],
    ),
    (
      "PUT",
      &txr,
      &[bob, "X-SVN-Version-Name: 1", "X-SVN-Version-Name: 1"],
    ),
    (
      "PUT",
      &txr,
      &[
        bob,
        "X-SVN-Result-Fulltext-MD5: 11111111111111111111111111111111",
        "X-SVN-Result-Fulltext-MD5: 11111111111111111111111111111111",
      ],
    ),
    (
      "PUT",
      &txr,
      &[
        bob,
        "X-SVN-Base-Fulltext-MD5: 11111111111111111111111111111111",
        "X-SVN-Base-Fulltext-MD5: 11111111111111111111111111111111",
      ],
    ),
    (
      "MERGE",
      "/r20w3",
      &[
        bob,
        "X-SVN-Options: keep-locks",
        "X-SVN-Options: keep-locks",
      ],
    ),
    (
      "COPY",
      "/r20w3/!svn/rvr/1/trunk/ok.txt",
      &[
        bob,
        "Destination: /r20w3/!svn/txr/1-1/trunk/a.txt",
        "Destination: /r20w3/!svn/txr/1-1/trunk/b.txt",
      ],
    ),
    (
      "LOCK",
      "/r20w3/trunk/ok.txt",
      &[bob, "Timeout: Second-60", "Timeout: Second-60"],
    ),
    (
      "UNLOCK",
      "/r20w3/trunk/ok.txt",
      &[
        bob,
        "Lock-Token: <opaquelocktoken:a>",
        "Lock-Token: <opaquelocktoken:b>",
      ],
    ),
    (
      "PROPFIND",
      "/r20w3/trunk/ok.txt",
      &[bob, "Label: 1", "Label: 1"],
    ),
  ];
  for (method, target, hdrs) in cases {
    let (st, body) = drive_shard_http(site, method, target, hdrs, b"").await;
    assert_eq!(
      st,
      Status::BAD_REQUEST,
      "{method} {target} duplicate header {hdrs:?} must return 400: {body}"
    );
  }
}

/// Helper: asserts non-UTF-8 (`0xFF`) single-valued DAV/SVN control headers return `400 Bad
/// Request`.
async fn assert_r19_w3_non_utf8_headers(
  site: &mut SvnSite<Tokens, ShardCatalogRepos, ServedRecords>,
  bob: &str,
  txn: &str,
) {
  let txr = format!("/r20w3/!svn/txr/{txn}/trunk/ok.txt");
  let cases: [(&str, &str, &str); 9] = [
    ("LOCK", "/r20w3/trunk/ok.txt", "X-SVN-Version-Name"),
    ("PUT", &txr, "X-SVN-Base-Fulltext-MD5"),
    ("PUT", &txr, "X-SVN-Result-Fulltext-MD5"),
    ("MERGE", "/r20w3", "X-SVN-Options"),
    ("COPY", "/r20w3/!svn/rvr/1/trunk/ok.txt", "Destination"),
    ("LOCK", "/r20w3/trunk/ok.txt", "Timeout"),
    ("UNLOCK", "/r20w3/trunk/ok.txt", "Lock-Token"),
    ("PROPFIND", "/r20w3/trunk/ok.txt", "Label"),
    ("PROPFIND", "/r20w3/trunk/ok.txt", "Depth"),
  ];
  for (method, target, name) in cases {
    let mut raw =
      format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n{bob}\r\n{name}: ").into_bytes();
    raw.push(0xFF);
    raw.extend_from_slice(b"\r\nContent-Length: 0\r\n\r\n");
    let st = answer_status_raw(site, &raw).await;
    assert_eq!(
      st,
      Status::BAD_REQUEST,
      "{method} non-UTF-8 {name} must return 400"
    );
  }
}

/// Round-20 `R19-W3` (fail-closed `400 Bad Request` on duplicate or non-UTF-8 single-valued
/// DAV/SVN headers): Do send duplicate and invalid-UTF-8 `X-SVN-Version-Name`,
/// `X-SVN-Base-Fulltext-MD5`, `X-SVN-Result-Fulltext-MD5`, `X-SVN-Options`, `Destination`,
/// `Timeout`, `Lock-Token`, `Label`, and `Depth` headers. Expect: every single request returns
/// HTTP `400 Bad Request` (never silently coercing to `None` or returning `431`).
#[test]
fn round20_r19_w3_http_duplicate_and_non_utf8_single_valued_headers_return_400() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r20w3").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r20w3", 0, allow_all, Vec::new());
    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let txn = open_http_txn(&mut site, "r20w3", &bob).await;
    assert_r19_w3_duplicate_headers(&mut site, &bob, &txn).await;
    assert_r19_w3_non_utf8_headers(&mut site, &bob, &txn).await;
  });
}

/// Round-21 `R20-S1` / `R20-S3` (atomic `MKACTIVITY` reservation inside `begin_commit` before
/// `start-commit`): Do begin a transaction reserving `"act-dup"` paused in `start-commit`
/// (`begin_commit` with `Some("act-dup")`), send a concurrent `MKACTIVITY` for `"act-dup"`, then
/// resume the first transaction and send another `MKACTIVITY` for `"act-dup"`. Expect: the
/// concurrent `MKACTIVITY` immediately returns `405 Method Not Allowed` without evicting the first
/// in-flight transaction or running a second `start-commit`, the first transaction finishes cleanly
/// as the sole owner of `"act-dup"`, and subsequent duplicate `MKACTIVITY` also returns `405`.
#[test]
fn round20_r19_s1_http_make_activity_atomic_uniqueness_rejects_concurrent_loser() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  use slates_svn::commit::drive::Setup;
  use slates_svn::lock::CommitLocks;

  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let bob_principal = principal(STRANGER);
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r20s1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r20s1", 0, allow_all, Vec::new());

    // Begin txn 1 paused at `Due::StartCommit`, reserving `"act-dup"` atomically before the hook.
    let (txn1, due1) = ServedRecords
      .begin_commit(id, &bob_principal, Some("act-dup"), |name, now| Setup {
        base_path: "/".to_owned(),
        repository_url: "/r20s1".to_owned(),
        filesystem: "r20s1".to_owned(),
        transaction: name,
        locks: CommitLocks {
          user: Some("bob".to_owned()),
          presented: std::collections::BTreeMap::new(),
          keep: false,
        },
        now,
        room: 1 << 20,
        rules: None,
        revision_properties: Vec::new(),
      })
      .expect("store held")
      .expect("first activity reserved");
    assert!(due1.is_some(), "txn 1 must pause for start-commit");
    assert_eq!(
      ServedRecords.transaction_of_activity(id, &bob_principal, "act-dup"),
      Some(txn1.clone()),
      "activity must be reserved immediately before start-commit finishes"
    );

    // Concurrent `begin_commit` (and HTTP `MKACTIVITY`) for the same activity while txn 1 is still
    // in `start-commit` MUST fail immediately with 405 without evicting txn 1!
    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let (st_race, _) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      "/r20s1/!svn/act/act-dup",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(st_race, Status::METHOD_NOT_ALLOWED);

    let direct_race = ServedRecords
      .begin_commit(id, &bob_principal, Some("act-dup"), |name, now| Setup {
        base_path: "/".to_owned(),
        repository_url: "/r20s1".to_owned(),
        filesystem: "r20s1".to_owned(),
        transaction: name,
        locks: CommitLocks {
          user: Some("bob".to_owned()),
          presented: std::collections::BTreeMap::new(),
          keep: false,
        },
        now,
        room: 1 << 20,
        rules: None,
        revision_properties: Vec::new(),
      })
      .expect("store held");
    assert_eq!(
      direct_race
        .expect_err("duplicate activity must fail")
        .status,
      Status::METHOD_NOT_ALLOWED.code,
      "begin_commit must refuse duplicate activity atomically with 405"
    );

    // Verify txn 1 was NOT evicted and resumes cleanly as the sole owner of `"act-dup"`.
    let resumed = ServedRecords
      .on_commit(id, &bob_principal, &txn1, |commit, world| {
        commit.resume_begin(world, Ok(()))
      })
      .expect("store held")
      .expect("txn 1 must remain open and un-evicted");
    assert!(resumed.is_ok(), "txn 1 resume_begin failed: {resumed:?}");
    assert_eq!(
      ServedRecords.transaction_of_activity(id, &bob_principal, "act-dup"),
      Some(txn1),
      "txn 1 must remain bound to act-dup"
    );
  });
}

/// [`SvnStores`] wrapper counting `lock_verb` entries and optionally mutating state just before
/// `lock_verb` runs (`A-947` Round 21 `R20-W1`).
#[derive(Clone)]
struct CountingLockVerbStores {
  calls: &'static std::cell::Cell<usize>,
  before_verb: Option<&'static dyn Fn(RepositoryId)>,
}

impl SvnStores for CountingLockVerbStores {
  type Repository<'a> = <ServedRecords as SvnStores>::Repository<'a>;
  type Hold = <ServedRecords as SvnStores>::Hold;

  fn holds(&self, id: RepositoryId) -> bool {
    ServedRecords.holds(id)
  }

  fn hold(&mut self, id: RepositoryId) -> Option<Self::Hold> {
    ServedRecords.hold(id)
  }

  fn lend_held<T>(
    &mut self,
    hold: &Self::Hold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend_held(hold, principal, step)
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend(id, principal, step)
  }

  async fn lock_verb(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    path: &str,
    judge: impl FnOnce(
      &Lent<'_, super::SvnView<'_>>,
      &mut dyn FnMut() -> [u8; 16],
    ) -> (Vec<slates_svn::lock::LockEntry>, super::HttpAnswer),
  ) -> Option<Result<super::HttpAnswer, super::Uncommitted>> {
    self.calls.set(self.calls.get().saturating_add(1));
    if let Some(hook) = self.before_verb {
      hook(id);
    }
    ServedRecords.lock_verb(id, principal, path, judge).await
  }
}

/// Round-21 `R20-W1` (`SvnExchange::{lock, unlock}` return initial `lock_request`/`unlock_request`
/// refusals immediately without entering `lock_verb`, and `unlock` verifies the live lock token
/// still matches the token authorized by `SvnPreUnlock`): Do send `LOCK` on a nonexistent file and
/// `UNLOCK` on an unlocked file through `CountingLockVerbStores`, then lock `/trunk/ok.txt` and
/// swap its live lock token before `lock_verb` during a `lock-break` `UNLOCK`. Expect: initial
/// refusals never invoke `lock_verb` (`calls == 0`), and a token swap mid-`pre-unlock` refuses
/// without clearing the new lock.
#[test]
fn round21_r20_w1_http_lock_and_unlock_refuse_before_lock_verb_and_verify_token() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  let lock_body = br#"<?xml version="1.0" encoding="utf-8"?><D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>bob</D:owner></D:lockinfo>"#;
  crate::repository::svn_commit::tests::stored(move || async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r21w1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r21w1", 0, allow_all, Vec::new());

    let calls: &'static std::cell::Cell<usize> = Box::leak(Box::new(std::cell::Cell::new(0)));
    let stores = CountingLockVerbStores {
      calls,
      before_verb: None,
    };
    let mut site = SvnSite::new(REALM.to_owned(), ROOM, Tokens, ShardCatalogRepos, stores);
    let bob = basic("bob", STRANGER_TOKEN);

    let (st_lock, _) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r21w1/trunk/nonexistent.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert!(
      st_lock.code >= 400,
      "LOCK nonexistent must refuse: {st_lock:?}"
    );
    assert_eq!(calls.get(), 0, "LOCK refusal must not enter lock_verb");

    let (st_unlock, _) = drive_shard_http(
      &mut site,
      "UNLOCK",
      "/r21w1/trunk/ok.txt",
      &[
        &bob,
        "Lock-Token: <opaquelocktoken:00000000-0000-4000-8000-000000000001>",
      ],
      b"",
    )
    .await;
    assert!(
      st_unlock.code >= 400,
      "UNLOCK unlocked must refuse: {st_unlock:?}"
    );
    assert_eq!(calls.get(), 0, "UNLOCK refusal must not enter lock_verb");

    // Create a real lock on `/trunk/ok.txt`, then swap its token before `lock_verb` during UNLOCK.
    let (st_ok, _) = drive_shard_http(
      &mut site,
      "LOCK",
      "/r21w1/trunk/ok.txt",
      &[&bob, "Content-Type: text/xml"],
      lock_body,
    )
    .await;
    assert_eq!(st_ok, Status::OK);
    let orig_tok = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|rec| {
          rec
            .locks()
            .get_lock("/trunk/ok.txt", slates_svn::lock::AprTime(0))
        })
        .map(|lock| lock.token.as_str().to_owned())
    })
    .flatten()
    .expect("initial lock must exist");
    let swap_calls: &'static std::cell::Cell<usize> = Box::leak(Box::new(std::cell::Cell::new(0)));
    let swap_fn: &'static dyn Fn(RepositoryId) = Box::leak(Box::new(|repo_id: RepositoryId| {
      use slates_svn::lock::{AprTime, LockRequest, LockTarget};
      let _ = crate::state::with_state(|state| {
        if let Some((records, _)) = state.vcs_stores.subversion_with_content(repo_id) {
          let req = LockRequest {
            user: Some("alice".to_owned()),
            comment: None,
            steal: true,
            targets: std::collections::BTreeMap::from([(
              "/trunk/ok.txt".to_owned(),
              LockTarget {
                current: None,
                token: Some("opaquelocktoken:00000000-0000-4000-8000-000000000099".to_owned()),
              },
            )]),
            ..LockRequest::default()
          };
          if let Ok(decision) = records.locks().lock(
            &req,
            &super::IndexHead(records.index()),
            AprTime(9_000_000),
            usize::try_from(ROOM).unwrap(),
            &mut || [9u8; 16],
          ) {
            let _ = records.apply_lock_entries(&decision.entries);
          }
        }
      });
    }));
    let mut swap_site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      CountingLockVerbStores {
        calls: swap_calls,
        before_verb: Some(swap_fn),
      },
    );
    let lock_tok_hdr = format!("Lock-Token: <{orig_tok}>");
    let (st_swap, _) = drive_shard_http(
      &mut swap_site,
      "UNLOCK",
      "/r21w1/trunk/ok.txt",
      &[&bob, &lock_tok_hdr, "X-SVN-Options: lock-break"],
      b"",
    )
    .await;
    assert_eq!(swap_calls.get(), 1);
    assert!(
      st_swap.code >= 400,
      "UNLOCK must refuse when live lock token changed after pre-unlock: {st_swap:?}"
    );
    let live_tok = crate::state::with_state(|state| {
      state
        .vcs_stores
        .subversion_records(id)
        .and_then(|rec| {
          rec
            .locks()
            .get_lock("/trunk/ok.txt", slates_svn::lock::AprTime(0))
        })
        .map(|lock| lock.token.as_str().to_owned())
    })
    .flatten();
    assert!(
      live_tok.is_some() && live_tok.as_deref() != Some(orig_tok.as_str()),
      "new lock must survive rejected stale-token UNLOCK: live={live_tok:?}, orig={orig_tok:?}"
    );
  });
}

/// [`SvnStores`] wrapper that revokes `/pub/secret` (leaving `/trunk` writable) and locks
/// `/pub/secret/vault.txt` as `alice` right after `step_merge_transaction` pauses at `pre-commit`
/// (`A-947` Round 21 `R20-W2`).
#[derive(Clone)]
struct PartialRevokeAndLockDuringPreCommit {
  repo_name: &'static str,
  triggered: &'static std::cell::Cell<bool>,
}

impl SvnStores for PartialRevokeAndLockDuringPreCommit {
  type Repository<'a> = <ServedRecords as SvnStores>::Repository<'a>;
  type Hold = <ServedRecords as SvnStores>::Hold;

  fn holds(&self, id: RepositoryId) -> bool {
    ServedRecords.holds(id)
  }

  fn hold(&mut self, id: RepositoryId) -> Option<Self::Hold> {
    ServedRecords.hold(id)
  }

  fn lend_held<T>(
    &mut self,
    hold: &Self::Hold,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend_held(hold, principal, step)
  }

  fn lend<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    step: impl FnOnce(&Lent<'_, Self::Repository<'_>>) -> T,
  ) -> Option<T> {
    ServedRecords.lend(id, principal, step)
  }

  fn begin_commit(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    activity: Option<&str>,
    setup_of: impl FnOnce(String, super::AprTime) -> super::Setup,
  ) -> Option<Result<(String, Option<super::Due>), super::HttpAnswer>> {
    ServedRecords.begin_commit(id, principal, activity, setup_of)
  }

  fn on_commit<T>(
    &mut self,
    id: RepositoryId,
    principal: &Principal,
    name: &str,
    step: impl FnOnce(&mut super::DavCommit, &super::CommitWorld<'_, super::SvnView<'_>>) -> T,
  ) -> Option<Option<T>> {
    let mut paused_in_hook = false;
    let result = ServedRecords.on_commit(id, principal, name, |commit, world| {
      let out = step(commit, world);
      paused_in_hook = !commit.is_driving();
      out
    });
    if paused_in_hook && !self.triggered.replace(true) {
      use slates_ipc::protocol::{PolicyEffect, PolicyRight};
      use slates_svn::lock::{AprTime, LockRequest, LockTarget};
      set_shard_policy(
        self.repo_name,
        1,
        vec![
          anyone_path_rule("/trunk", PolicyRight::Read, PolicyEffect::Allow),
          anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
          anyone_path_rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
          anyone_path_rule("/pub/secret", PolicyRight::Submit, PolicyEffect::Deny),
        ],
        Vec::new(),
      );
      let _ = crate::state::with_state(|state| {
        if let Some((records, _)) = state.vcs_stores.subversion_with_content(id) {
          let req = LockRequest {
            user: Some("alice".to_owned()),
            comment: None,
            steal: false,
            targets: std::collections::BTreeMap::from([(
              "/pub/secret/vault.txt".to_owned(),
              LockTarget {
                current: None,
                token: None,
              },
            )]),
            ..LockRequest::default()
          };
          if let Ok(decision) = records.locks().lock(
            &req,
            &super::IndexHead(records.index()),
            AprTime(5_000_000),
            usize::try_from(ROOM).unwrap(),
            &mut || [5u8; 16],
          ) {
            let _ = records.apply_lock_entries(&decision.entries);
          }
        }
      });
    }
    result
  }
}

/// Round-21 `R20-W2` (HTTP `MERGE` post-`pre-commit` partial per-path revocation oracle): Do stage
/// a modification to `/pub/secret/vault.txt` while Bob holds `/`, then mid-`pre-commit` revoke
/// `/pub/secret` (keeping `/trunk` writable so whole-repo `live_write_repo()` still succeeds) and
/// concurrently lock `/pub/secret/vault.txt` as `alice`. Expect: `MERGE` refuses `403 Forbidden`,
/// never disclosing `423`/`160039`/`160035`/`160024`.
#[test]
fn round21_r20_w2_http_merge_post_pre_commit_partial_revocation_returns_403_before_lock_oracle() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r21w2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r21w2", 0, allow_all, Vec::new());

    let mut setup_site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let (st_post, post_body) = drive_shard_http(
      &mut setup_site,
      "POST",
      "/r21w2/!svn/me",
      &[&bob, "Content-Type: application/vnd.svn-skel"],
      b"( create-txn )",
    )
    .await;
    assert_eq!(st_post, Status::CREATED, "POST failed: {post_body}");
    let txn = "1-1";
    let proppatch = br#"<?xml version="1.0" encoding="utf-8"?><D:propertyupdate xmlns:D="DAV:" xmlns:C="http://subversion.tigris.org/xmlns/custom/"><D:set><D:prop><C:foo>bar</C:foo></D:prop></D:set></D:propertyupdate>"#;
    let (st_pp, pp_body) = drive_shard_http(
      &mut setup_site,
      "PROPPATCH",
      &format!("/r21w2/!svn/txr/{txn}/pub/secret/vault.txt"),
      &[&bob, "Content-Type: text/xml"],
      proppatch,
    )
    .await;
    assert!(st_pp.code < 300, "PROPPATCH failed: {st_pp:?} {pp_body}");

    let triggered: &'static std::cell::Cell<bool> =
      Box::leak(Box::new(std::cell::Cell::new(false)));
    let mut race_site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      PartialRevokeAndLockDuringPreCommit {
        repo_name: "r21w2",
        triggered,
      },
    );
    let merge_body = format!(
      r#"<?xml version="1.0" encoding="utf-8"?><D:merge xmlns:D="DAV:"><D:source><D:href>/r21w2/!svn/txn/{txn}</D:href></D:source></D:merge>"#
    );
    let (st_merge, merge_resp) = drive_shard_http(
      &mut race_site,
      "MERGE",
      "/r21w2",
      &[&bob, "Content-Type: text/xml"],
      merge_body.as_bytes(),
    )
    .await;
    assert!(triggered.get(), "pre-commit revocation trigger must fire");
    assert_eq!(
      st_merge,
      Status::FORBIDDEN,
      "partial per-path revocation must return 403 Forbidden: {merge_resp}"
    );
    assert!(
      !merge_resp.contains("160039")
        && !merge_resp.contains("160035")
        && !merge_resp.contains("160024"),
      "must not leak lock or out-of-date oracle: {merge_resp}"
    );
  });
}

/// Round-21 `R20-W3` (`VcsStores::release_idle_dav_commits` spares transactions awaiting
/// `start-commit`, awaiting `pre-commit`, or actively streaming a `PUT`, while reaping truly idle
/// between-request transactions past `idle_ns`): Do insert all four transaction states into
/// `VcsStores` at `t = 1_000`, run `release_idle_dav_commits(20_000, Some(1_000))`, and verify
/// which entries survive. Expect: the three active transactions survive and only the idle
/// between-request transaction is reaped.
#[test]
fn round21_r20_w3_release_idle_dav_commits_spares_hooking_and_putting_transactions() {
  use slates_svn::commit::drive::{HeldTexts, Setup};
  use slates_svn::dav::commit::{DavCommit, Hooks, MergeStep, PutStart, World};
  use slates_svn::lock::{AprTime, CommitLocks};

  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r21w3").await;
    seed_shard_svn_tree(id).await;
    let make_setup = |txn: &str| Setup {
      base_path: "/".to_owned(),
      repository_url: "/r21w3".to_owned(),
      filesystem: "r21w3".to_owned(),
      transaction: txn.to_owned(),
      locks: CommitLocks {
        user: Some("bob".to_owned()),
        presented: std::collections::BTreeMap::new(),
        keep: false,
      },
      now: AprTime(1),
      room: 1 << 20,
      rules: None,
      revision_properties: Vec::new(),
    };
    let hooks: Hooks<'_> = &|_| Ok(());
    crate::state::with_state(|state| {
      let (t_start, t_put, t_pre, t_idle) =
        crate::vcs_store::svn_view::lend_in(state, id, |lent| {
          let world = World {
            index: lent.index,
            green: lent.repository,
            locks: lent.locks,
          };
          let (c_start, _) =
            DavCommit::begin_hooked(make_setup("1-start"), &world, Box::new(HeldTexts::new()))
              .expect("c_start");
          let mut c_put = DavCommit::begin(
            make_setup("1-put"),
            &world,
            hooks,
            Box::new(HeldTexts::new()),
          )
          .expect("c_put");
          let start = PutStart {
            base_md5: None,
            result_md5: None,
            version_name: None,
          };
          let _ = c_put
            .begin_put(&world, hooks, "/trunk/stream.txt", &start)
            .expect("begin_put");
          let mut c_pre = DavCommit::begin(
            make_setup("1-pre"),
            &world,
            hooks,
            Box::new(HeldTexts::new()),
          )
          .expect("c_pre");
          assert!(matches!(c_pre.merge_hooked(&world), MergeStep::Hook(_)));
          let c_idle = DavCommit::begin(
            make_setup("1-idle"),
            &world,
            hooks,
            Box::new(HeldTexts::new()),
          )
          .expect("c_idle");
          (c_start, c_put, c_pre, c_idle)
        })
        .expect("store held");

      state
        .vcs_stores
        .keep_dav_commit(id, b"p-start", "1-start", (t_start, 1_000));
      state
        .vcs_stores
        .keep_dav_commit(id, b"p-put", "1-put", (t_put, 1_000));
      state
        .vcs_stores
        .keep_dav_commit(id, b"p-pre", "1-pre", (t_pre, 1_000));
      state
        .vcs_stores
        .keep_dav_commit(id, b"p-idle", "1-idle", (t_idle, 1_000));

      state
        .vcs_stores
        .release_idle_dav_commits(20_000, Some(1_000));

      assert!(
        state
          .vcs_stores
          .take_dav_commit(id, b"p-start", ("1-start", 20_000))
          .is_some(),
        "start-commit transaction must be spared"
      );
      assert!(
        state
          .vcs_stores
          .take_dav_commit(id, b"p-put", ("1-put", 20_000))
          .is_some(),
        "streaming-PUT transaction must be spared"
      );
      assert!(
        state
          .vcs_stores
          .take_dav_commit(id, b"p-pre", ("1-pre", 20_000))
          .is_some(),
        "pre-commit transaction must be spared"
      );
      assert!(
        state
          .vcs_stores
          .take_dav_commit(id, b"p-idle", ("1-idle", 20_000))
          .is_none(),
        "truly idle between-request transaction must be reaped"
      );
    });
  });
}

/// Clears `crate::vcs_http::HERE` when dropped so shard-local edge state never leaks across tests.
struct ClearHttpHere;

impl Drop for ClearHttpHere {
  fn drop(&mut self) {
    crate::vcs_http::HERE.with(|here| here.set(None));
  }
}

/// Installs a shard-local HTTP edge with a trained `Phase::Idle` bound (`bound_ns = Some(...)`)
/// and returns its bound plus an RAII guard clearing `HERE` on drop.
fn install_trained_idle_edge() -> (u64, ClearHttpHere) {
  let bounds = crate::vcs_http::Bounds::of_shard(4, 1 << 20, 1_000_000);
  let kept = crate::vcs_http::keep_here(crate::vcs_http::EdgeState::new(bounds, None))
    .expect("keep HTTP edge state on test shard");
  let _ = kept.with(|edge| {
    edge
      .waits
      .borrow_mut()
      .completed(slates_http_edge::connection::Phase::Idle, 1_000_000);
  });
  let idle_ns = crate::vcs_http::idle_bound_ns().expect("trained idle bound");
  (idle_ns, ClearHttpHere)
}

/// Seeds one idle DeltaV v1 activity owned by `bob` in `repo_id` at timestamp `touched_ns`.
fn seed_idle_activity(
  id: RepositoryId,
  repo_name: &str,
  txn: &str,
  activity: &str,
  touched_ns: u64,
) {
  use slates_svn::commit::drive::{HeldTexts, Setup};
  use slates_svn::dav::commit::{DavCommit, Hooks, World};
  use slates_svn::lock::{AprTime, CommitLocks};
  let bob_principal = principal(STRANGER);
  let key = bob_principal.key();
  let setup = Setup {
    base_path: "/".to_owned(),
    repository_url: format!("/{repo_name}"),
    filesystem: repo_name.to_owned(),
    transaction: txn.to_owned(),
    locks: CommitLocks {
      user: Some("bob".to_owned()),
      presented: std::collections::BTreeMap::new(),
      keep: false,
    },
    now: AprTime(1),
    room: 1 << 20,
    rules: None,
    revision_properties: Vec::new(),
  };
  let hooks: Hooks<'_> = &|_| Ok(());
  let _ = crate::state::with_state(|state| {
    let mut commit = crate::vcs_store::svn_view::lend_in(state, id, |lent| {
      let world = World {
        index: lent.index,
        green: lent.repository,
        locks: lent.locks,
      };
      DavCommit::begin(setup, &world, hooks, Box::new(HeldTexts::new())).expect("begin dav commit")
    })
    .expect("store held");
    commit.set_activity(activity);
    state
      .vcs_stores
      .begin_dav_commit(id, &key, txn.to_owned(), (commit, touched_ns));
  });
}

fn checkout_activity_xml(repo: &str, activity: &str) -> Vec<u8> {
  format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:checkout xmlns:D=\"DAV:\"><D:activity-set><D:href>/{repo}/!svn/act/{activity}</D:href></D:activity-set><D:apply-to-version/></D:checkout>"
  )
  .into_bytes()
}

/// Round-22 `R21-W1` (idle-expired DeltaV v1 activities reaped consistently across `MKACTIVITY`,
/// `DELETE !svn/act`, and `CHECKOUT`): Do seed three idle-expired activities (past `idle_bound_ns`)
/// and one fresh live activity, then drive real HTTP `MKACTIVITY` (+ immediate `CHECKOUT`),
/// `DELETE !svn/act`, and `CHECKOUT`. Expect: expired `MKACTIVITY` recreates with `201` (and
/// immediate `CHECKOUT` succeeds `201`), expired `DELETE !svn/act` answers `204`, expired
/// `CHECKOUT` answers `409 Conflict` with `errcode="190002"` (`SVN_ERR_APMOD_ACTIVITY_NOT_FOUND`),
/// and live duplicate `MKACTIVITY` still refuses `405`.
#[test]
fn round22_r21_w1_idle_expired_activity_mkactivity_delete_and_checkout() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  use slates_vfs::clock::Clock;
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(move || async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r22w1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r22w1", 0, allow_all, Vec::new());

    let (idle_ns, _guard) = install_trained_idle_edge();
    let now_ns = crate::state::with_state(|state| state.clock.monotonic_ns()).expect("shard");
    let expired_ns = now_ns.saturating_sub(idle_ns.saturating_add(1_000_000));

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    // Cycle 1: expired MKACTIVITY must recreate (201) and immediate CHECKOUT must succeed (201).
    seed_idle_activity(id, "r22w1", "1-101", "act-recreate", expired_ns);
    let (st_mk, _) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      "/r22w1/!svn/act/act-recreate",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(st_mk, Status::CREATED, "expired MKACTIVITY must return 201");
    let (st_co1, _) = drive_shard_http(
      &mut site,
      "CHECKOUT",
      "/r22w1/!svn/vcc/default",
      &[&bob, "Content-Type: text/xml"],
      &checkout_activity_xml("r22w1", "act-recreate"),
    )
    .await;
    assert_eq!(
      st_co1,
      Status::CREATED,
      "CHECKOUT immediately after recreating expired activity must succeed"
    );

    // Cycle 2: expired DELETE !svn/act must answer 204 No Content (idempotent delete).
    seed_idle_activity(id, "r22w1", "1-102", "act-delete", expired_ns);
    let (st_del, _) = drive_shard_http(
      &mut site,
      "DELETE",
      "/r22w1/!svn/act/act-delete",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(
      st_del,
      Status::NO_CONTENT,
      "expired DELETE !svn/act must return 204"
    );

    // Cycle 3: expired CHECKOUT must answer 409 Conflict / 190002 (activity not found).
    seed_idle_activity(id, "r22w1", "1-103", "act-checkout", expired_ns);
    let (st_co3, body_co3) = drive_shard_http(
      &mut site,
      "CHECKOUT",
      "/r22w1/!svn/vcc/default",
      &[&bob, "Content-Type: text/xml"],
      &checkout_activity_xml("r22w1", "act-checkout"),
    )
    .await;
    assert_eq!(
      st_co3,
      Status::CONFLICT,
      "expired CHECKOUT must return 409 Conflict: {body_co3}"
    );
    assert!(
      body_co3.contains("190002"),
      "expired CHECKOUT must report SVN_ERR_APMOD_ACTIVITY_NOT_FOUND (190002): {body_co3}"
    );

    // Cycle 4: fresh live activity must still refuse duplicate MKACTIVITY with 405.
    let live_now = crate::state::with_state(|state| state.clock.monotonic_ns()).expect("shard");
    seed_idle_activity(id, "r22w1", "1-104", "act-live", live_now);
    let (st_dup, _) = drive_shard_http(
      &mut site,
      "MKACTIVITY",
      "/r22w1/!svn/act/act-live",
      &[&bob],
      b"",
    )
    .await;
    assert_eq!(
      st_dup,
      Status::METHOD_NOT_ALLOWED,
      "fresh live duplicate MKACTIVITY must still refuse 405"
    );
  });
}

/// Round-22 `R21-S1` (empty HTTP `PROPPATCH !svn/rev/<rev>` validates write access, revision
/// existence, and whole-revision readability before returning `207`): Do send an empty
/// `<D:propertyupdate><D:set><D:prop/></D:set></D:propertyupdate>` to (1) nonexistent
/// `!svn/rev/999999`, (2) partially unreadable `!svn/rev/1` (write on `/trunk`, `/pub/secret`
/// denied), (3) read-only repo (write revoked), and (4) fully readable + writable `!svn/rev/1`.
/// Expect: (1) `404` with `160006`, (2) `403` with `220001`, (3) `403`, and (4) `207 Multi-Status`.
#[test]
fn round22_r21_s1_empty_revision_proppatch_validates_existence_readability_and_write() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let empty_pp = br#"<?xml version="1.0" encoding="utf-8"?><D:propertyupdate xmlns:D="DAV:"><D:set><D:prop/></D:set></D:propertyupdate>"#;
  crate::repository::svn_commit::tests::stored(move || async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r22s1").await;
    seed_shard_svn_tree(id).await;
    let allow_all = vec![
      anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
      anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    ];
    set_shard_policy("r22s1", 0, allow_all.clone(), Vec::new());

    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    let (st_missing, body_missing) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r22s1/!svn/rev/999999",
      &[&bob, "Content-Type: text/xml"],
      empty_pp,
    )
    .await;
    assert_eq!(st_missing, Status::NOT_FOUND, "missing rev must return 404");
    assert!(
      body_missing.contains("160006"),
      "missing rev must report 160006: {body_missing}"
    );

    set_shard_policy(
      "r22s1",
      1,
      vec![
        anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
        anyone_path_rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
        anyone_path_rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
      ],
      Vec::new(),
    );
    let (st_unreadable, body_unreadable) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r22s1/!svn/rev/1",
      &[&bob, "Content-Type: text/xml"],
      empty_pp,
    )
    .await;
    assert_eq!(
      st_unreadable,
      Status::FORBIDDEN,
      "unreadable rev must return 403"
    );
    assert!(
      body_unreadable.contains("220001"),
      "unreadable rev must report 220001: {body_unreadable}"
    );

    set_shard_policy(
      "r22s1",
      2,
      vec![anyone_path_rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
      )],
      Vec::new(),
    );
    let (st_ro, _) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r22s1/!svn/rev/1",
      &[&bob, "Content-Type: text/xml"],
      empty_pp,
    )
    .await;
    assert_eq!(st_ro, Status::FORBIDDEN, "read-only repo must return 403");

    set_shard_policy("r22s1", 3, allow_all, Vec::new());
    let (st_ok, _) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r22s1/!svn/rev/1",
      &[&bob, "Content-Type: text/xml"],
      empty_pp,
    )
    .await;
    assert_eq!(st_ok.code, 207, "readable+writable rev must return 207");
  });
}

/// Helper: reads stored revision-1 property map for `id` on the current shard.
fn shard_rev1_props(id: RepositoryId) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .subversion_records(id)
      .and_then(|records| records.revision_properties(1))
      .cloned()
      .unwrap_or_default()
  })
  .expect("shard state")
}

/// Helper: builds a stock `ra_serf` `D:propertyupdate` body wrapping `inner`.
fn r23_revprop_xml(inner: &str) -> Vec<u8> {
  format!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:propertyupdate xmlns:D=\"DAV:\" \
     xmlns:V=\"http://subversion.tigris.org/xmlns/dav/\" \
     xmlns:C=\"http://subversion.tigris.org/xmlns/custom/\" \
     xmlns:S=\"http://subversion.tigris.org/xmlns/svn/\">{inner}</D:propertyupdate>"
  )
  .into_bytes()
}

/// Round-23 `R22-W1` (HTTP `svn propdel --revprop` uses `V:absent="1"` per
/// `SVN_DAV__OLD_VALUE__ABSENT`, invokes `pre-revprop-change` with `ACTION=D`, actually deletes
/// ordinary, binary, and `svn:date` revprops in the shared store, and enforces atomic
/// `<V:old-value V:absent="1"/>` creation): Do install a strict `pre-revprop-change` hook that
/// allows ONLY exact `(prop, action)` pairs (`A` on create, `D` on delete — rejecting `M` with
/// exit 1), set ordinary + binary revprops, then send real `ra_serf` `V:absent="1"` `PROPPATCH`
/// deletions for `custom`, `binary`, and `svn:date`, plus atomic `<V:old-value V:absent="1"/>`
/// creation (succeeds once, then `412` on duplicate). Expect: all three deletions return `207`,
/// invoke `ACTION=D`, and remove the keys from the shared store; atomic absent creation returns
/// `207` then `412`.
#[cfg(unix)]
#[test]
fn round23_r22_w1_http_revprop_propdel_action_d_date_and_atomic_absent() {
  use slates_ipc::protocol::{HookConfig, HookPointName, PolicyEffect, PolicyRight};
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let strict_hook = write_http_hook_script(
    &dir.path,
    "strict-revprop",
    "case \"$4:$5\" in\n  custom:A|binary:A|atomic:A|custom:D|binary:D|svn:date:D) exit 0 ;;\n  *) echo \"BAD_ACTION:$4:$5\" >&2; exit 1 ;;\nesac",
  );
  let hook_root = dir.path.clone();
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];

  crate::repository::svn_commit::tests::stored(|| async move {
    let _spawner = crate::spawning::TestSpawner::installed();
    let _ = crate::state::with_state(|state| {
      state.hook_views = crate::vcs_store::svn_presenter::HookViews::Given(hook_root);
    });
    let (id, _) = crate::repository::svn_commit::tests::subversion("r23w1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy(
      "r23w1",
      0,
      allow_all,
      vec![HookConfig {
        point: HookPointName::SvnPreRevpropChange,
        name: "pre-revprop-change".to_owned(),
        program: strict_hook,
      }],
    );
    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let hdrs = [bob.as_str(), "Content-Type: text/xml"];

    let set_body = r23_revprop_xml(
      "<D:set><D:prop><C:custom>val1</C:custom>\
       <C:binary V:encoding=\"base64\">AP8NCg==\n</C:binary></D:prop></D:set>",
    );
    let (st_set, body_set) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r23w1/!svn/rev/1",
      &hdrs,
      &set_body,
    )
    .await;
    assert_eq!(st_set.code, 207, "initial set failed: {body_set}");
    let props_before = shard_rev1_props(id);
    let date_val = String::from_utf8(
      props_before
        .get(b"svn:date".as_slice())
        .cloned()
        .unwrap_or_default(),
    )
    .expect("utf8 svn:date");
    assert!(!date_val.is_empty(), "seeded r1 must have svn:date");

    // Delete ordinary, binary, and svn:date via stock ra_serf `V:absent="1"`.
    let del_cases = [
      (
        "custom",
        "<D:set><D:prop><C:custom V:absent=\"1\"><V:old-value>val1</V:old-value></C:custom></D:prop></D:set>".to_owned(),
      ),
      (
        "binary",
        "<D:set><D:prop><C:binary V:absent=\"1\"><V:old-value V:encoding=\"base64\">AP8NCg==\n</V:old-value></C:binary></D:prop></D:set>".to_owned(),
      ),
      (
        "svn:date",
        format!(
          "<D:set><D:prop><S:date V:absent=\"1\"><V:old-value>{date_val}</V:old-value></S:date></D:prop></D:set>"
        ),
      ),
    ];
    for (prop, xml) in del_cases {
      let body = r23_revprop_xml(&xml);
      let (st, resp) =
        drive_shard_http(&mut site, "PROPPATCH", "/r23w1/!svn/rev/1", &hdrs, &body).await;
      assert_eq!(st.code, 207, "delete {prop} failed ({st:?}): {resp}");
    }
    let props_after = shard_rev1_props(id);
    assert!(!props_after.contains_key(b"custom".as_slice()));
    assert!(!props_after.contains_key(b"binary".as_slice()));
    assert!(!props_after.contains_key(b"svn:date".as_slice()));

    // Atomic create expecting absent (`<V:old-value V:absent="1"/>`): 207 first, 412 second.
    let atomic_body = r23_revprop_xml(
      "<D:set><D:prop><C:atomic><V:old-value V:absent=\"1\"/>fresh</C:atomic></D:prop></D:set>",
    );
    let (st_a1, body_a1) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r23w1/!svn/rev/1",
      &hdrs,
      &atomic_body,
    )
    .await;
    assert_eq!(st_a1.code, 207, "first atomic create failed: {body_a1}");
    let (st_a2, body_a2) = drive_shard_http(
      &mut site,
      "PROPPATCH",
      "/r23w1/!svn/rev/1",
      &hdrs,
      &atomic_body,
    )
    .await;
    assert_eq!(
      st_a2,
      Status::PRECONDITION_FAILED,
      "second atomic create must fail 412: {body_a2}"
    );
  });
}

/// Round-23 `R22-S4` (`PROPPATCH !svn/rev/<N>` returns HTTP `400 Bad Request` — not `500` — on
/// client validation errors `125005` and `165002`, without incrementing `SERVER_REFUSALS`): Do
/// send `PROPPATCH !svn/rev/1` with CRLF `svn:log` (`125005`), bogus `svn:date` (`125005`), and
/// forbidden `svn:wc:foo` / `svn:entry:committed-rev` (`165002`). Expect: every response is HTTP
/// `400 Bad Request` with the matching Subversion error code.
#[test]
fn round23_r22_s4_http_revprop_validation_errors_return_400_not_500() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r23s4").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r23s4", 0, allow_all, Vec::new());
    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let hdrs = [bob.as_str(), "Content-Type: text/xml"];

    let cases = [
      (
        "CRLF svn:log",
        "<D:set><D:prop><S:log V:encoding=\"base64\">YVxydw0K</S:log></D:prop></D:set>",
        "125005",
      ),
      (
        "bogus svn:date",
        "<D:set><D:prop><S:date>not-a-date</S:date></D:prop></D:set>",
        "125005",
      ),
      (
        "forbidden svn:wc:*",
        "<D:set><D:prop><S:wc:foo>bar</S:wc:foo></D:prop></D:set>",
        "165002",
      ),
      (
        "forbidden svn:entry:*",
        "<D:set><D:prop><S:entry:committed-rev>1</S:entry:committed-rev></D:prop></D:set>",
        "165002",
      ),
    ];
    for (label, inner, expected_code) in cases {
      let body = r23_revprop_xml(inner);
      let (st, resp) =
        drive_shard_http(&mut site, "PROPPATCH", "/r23s4/!svn/rev/1", &hdrs, &body).await;
      assert_eq!(
        st,
        Status::BAD_REQUEST,
        "{label} must return 400 (not 500): {resp}"
      );
      assert!(
        resp.contains(expected_code),
        "{label} must carry {expected_code}: {resp}"
      );
    }
  });
}

/// Round-25 `R24-W2` (`X-SVN-Version-Name: -1` `SVN_INVALID_REVNUM` sent by stock `svn delete <URL>`
/// is treated as absent, while `"-2"`, `""`, `"abc"`, overflow, and duplicate headers stay `400`):
/// Do delete `/trunk/ok.txt` via `DELETE !svn/txr/<txn>/trunk/ok.txt` with `X-SVN-Version-Name: -1`
/// and merge the commit; then verify malformed values and duplicate `X-SVN-Version-Name` headers
/// still return HTTP `400 Bad Request`.
#[test]
fn round25_r24_w2_http_url_delete_accepts_invalid_revnum_minus_one_and_rejects_malformed() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r25w2").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r25w2", 0, allow_all, Vec::new());
    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    // (1) DELETE with X-SVN-Version-Name: -1 must succeed (204) and MERGE cleanly.
    let txn = open_http_txn(&mut site, "r25w2", &bob).await;
    let del_path = format!("/r25w2/!svn/txr/{txn}/trunk/ok.txt");
    let (st_del, body_del) = drive_shard_http(
      &mut site,
      "DELETE",
      &del_path,
      &[bob.as_str(), "X-SVN-Version-Name: -1"],
      b"",
    )
    .await;
    assert_eq!(
      st_del,
      Status::NO_CONTENT,
      "DELETE with X-SVN-Version-Name: -1 must succeed: {body_del}"
    );
    let merge_body = format!(
      "<?xml version=\"1.0\"?><D:merge xmlns:D=\"DAV:\"><D:source>\
       <D:href>/r25w2/!svn/txn/{txn}</D:href></D:source>\
       <D:no-auto-merge/><D:no-checkout/></D:merge>"
    );
    let (st_mg, body_mg) = drive_shard_http(
      &mut site,
      "MERGE",
      "/r25w2",
      &[bob.as_str(), "Content-Type: text/xml"],
      merge_body.as_bytes(),
    )
    .await;
    assert_eq!(st_mg, Status::OK, "MERGE after -1 DELETE failed: {body_mg}");

    // (2) Malformed values (`-2`, empty, `abc`, overflow) and duplicate headers must return 400.
    let txn2 = open_http_txn(&mut site, "r25w2", &bob).await;
    let path2 = format!("/r25w2/!svn/txr/{txn2}/pub/ok.txt");
    let bad_cases: [&[&str]; 5] = [
      &[bob.as_str(), "X-SVN-Version-Name: -2"],
      &[bob.as_str(), "X-SVN-Version-Name: "],
      &[bob.as_str(), "X-SVN-Version-Name: abc"],
      &[bob.as_str(), "X-SVN-Version-Name: 99999999999999999999999"],
      &[
        bob.as_str(),
        "X-SVN-Version-Name: -1",
        "X-SVN-Version-Name: -1",
      ],
    ];
    for hdrs in bad_cases {
      let (st, resp) = drive_shard_http(&mut site, "DELETE", &path2, hdrs, b"").await;
      assert_eq!(
        st,
        Status::BAD_REQUEST,
        "malformed/duplicate X-SVN-Version-Name {hdrs:?} must return 400: {resp}"
      );
    }
  });
}

/// Round-25 `S1` (incremental HTTP `If:` header and `MERGE` lock-token expansion bound against
/// `request_room`): Do send (1) a single `If:` header repeating a 1,000-byte `<Resource-Tag>`
/// across 40 lock tokens (~40 KiB expanded from a ~2 KiB header) against a site with
/// `request_room = 8 KiB`, and (2) a `MERGE` on a 1,000-byte target path with 20 lock tokens
/// (~20 KiB expanded from a ~1.5 KiB body) against the same 8 KiB site. Expect: both return HTTP
/// `413 Content Too Large` carrying `errcode="210009"`.
#[test]
fn round25_s1_http_if_header_and_merge_lock_expansion_bounded_by_request_room() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r25s1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r25s1", 0, allow_all, Vec::new());
    let mut site = SvnSite::new(
      REALM.to_owned(),
      8 * 1024,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);

    // (1) Single-header If: expansion amplification -> 413 / 210009.
    let txn = open_http_txn(&mut site, "r25s1", &bob).await;
    let long_seg = "a".repeat(1000);
    let token_list: String = (0..40)
      .map(|n| format!("<opaquelocktoken:t{n:02}>"))
      .collect::<Vec<_>>()
      .join(" ");
    let if_hdr = format!("If: </r25s1/{long_seg}> ({token_list})");
    let mkcol_path = format!("/r25s1/!svn/txr/{txn}/trunk/sub_s1");
    let (st_if, body_if) = drive_shard_http(
      &mut site,
      "MKCOL",
      &mkcol_path,
      &[bob.as_str(), if_hdr.as_str()],
      b"",
    )
    .await;
    assert_eq!(
      st_if,
      Status::CONTENT_TOO_LARGE,
      "amplified If header must return 413: {body_if}"
    );
    assert!(
      body_if.contains("errcode=\"210009\""),
      "amplified If header must carry 210009: {body_if}"
    );

    // (2) MERGE target-path x lock-token expansion -> 413 / 210009.
    let txn2 = open_http_txn(&mut site, "r25s1", &bob).await;
    let locks_xml: String = (0..20)
      .map(|n| {
        format!(
          "<S:lock><S:lock-path>f{n:02}</S:lock-path>\
           <S:lock-token>opaquelocktoken:m{n:02}</S:lock-token></S:lock>"
        )
      })
      .collect();
    let merge_body = format!(
      "<?xml version=\"1.0\"?><D:merge xmlns:D=\"DAV:\" \
       xmlns:S=\"svn:\"><D:source>\
       <D:href>/r25s1/!svn/txn/{txn2}</D:href></D:source>\
       <D:no-auto-merge/><D:no-checkout/>\
       <S:lock-token-list>{locks_xml}</S:lock-token-list></D:merge>"
    );
    let merge_target = format!("/r25s1/{long_seg}");
    let (st_mg, body_mg) = drive_shard_http(
      &mut site,
      "MERGE",
      &merge_target,
      &[bob.as_str(), "Content-Type: text/xml"],
      merge_body.as_bytes(),
    )
    .await;
    assert_eq!(
      st_mg,
      Status::CONTENT_TOO_LARGE,
      "amplified MERGE lock-token-list must return 413: {body_mg}"
    );
    assert!(
      body_mg.contains("errcode=\"210009\""),
      "amplified MERGE lock-token-list must carry 210009: {body_mg}"
    );
  });
}

/// Round-26 `R25-W-N1` (`X-SVN-Version-Name` rejects leading `'+'` such as `"+1"`/`"+4"` with HTTP
/// `400 Bad Request` while `"-1"` remains absent and `"1"` remains valid): Do send `DELETE` with
/// `"+1"` and `"+4"` (expect `400`), then `DELETE` with `"1"` and `"-1"` on distinct files (expect
/// `204`).
#[test]
fn round26_r25_w_n1_version_name_rejects_leading_plus() {
  use slates_ipc::protocol::{PolicyEffect, PolicyRight};
  let allow_all = vec![
    anyone_path_rule("/", PolicyRight::Read, PolicyEffect::Allow),
    anyone_path_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
  ];
  crate::repository::svn_commit::tests::stored(|| async move {
    let (id, _) = crate::repository::svn_commit::tests::subversion("r26wn1").await;
    seed_shard_svn_tree(id).await;
    set_shard_policy("r26wn1", 0, allow_all, Vec::new());
    let mut site = SvnSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      ShardCatalogRepos,
      ServedRecords,
    );
    let bob = basic("bob", STRANGER_TOKEN);
    let txn = open_http_txn(&mut site, "r26wn1", &bob).await;
    let target = format!("/r26wn1/!svn/txr/{txn}/trunk/ok.txt");
    for bad in ["X-SVN-Version-Name: +1", "X-SVN-Version-Name: +4"] {
      let (st, body) =
        drive_shard_http(&mut site, "DELETE", &target, &[bob.as_str(), bad], b"").await;
      assert_eq!(
        st,
        Status::BAD_REQUEST,
        "leading plus {bad} must return 400: {body}"
      );
    }
    let (st_ok, body_ok) = drive_shard_http(
      &mut site,
      "DELETE",
      &target,
      &[bob.as_str(), "X-SVN-Version-Name: 1"],
      b"",
    )
    .await;
    assert_eq!(st_ok, Status::NO_CONTENT, "valid rev 1 failed: {body_ok}");
    let target2 = format!("/r26wn1/!svn/txr/{txn}/pub/ok.txt");
    let (st_neg1, body_neg1) = drive_shard_http(
      &mut site,
      "DELETE",
      &target2,
      &[bob.as_str(), "X-SVN-Version-Name: -1"],
      b"",
    )
    .await;
    assert_eq!(st_neg1, Status::NO_CONTENT, "-1 failed: {body_neg1}");
  });
}
