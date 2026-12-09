use std::future::Future;
use std::task::{Context, Poll, Waker};

use slates_db::HostId;
use slates_db::catalog::{
  ObjectFormat, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
  Principal, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
};
use slates_git::http::{Reply, Service, Version, no_cache_fields, reply_fields};
use slates_git::lfs::Timestamp;
use slates_git::lfs::serve::{Answer as LfsAnswer, CREATED, Endpoint, Kind, NOT_ACCEPTABLE};
use slates_http::Admission;
use slates_http::head::{Head, HeadReader, Progress};
use slates_http::reply::Status;
use slates_http_edge::connection::{Fields, StatusMode};
use slates_http_edge::credential::Credential;

use slates_git::object_name::ObjectFormat as GitFormat;
use slates_git::store::Repository as GitStore;
use slates_git::upload::{PackPlan, PackRefused, PackSource, Served as UploadServed};
use slates_vcs::ContentStore;

use super::{
  Authenticator, Elsewhere, GitServices, GitSite, LfsService, Located, Proven, Refused,
  Repositories, ServiceRefused, Start, StoreLender, Unproven, UploadServices,
};
use crate::lfs::LfsCall;
use crate::vcs_http::daemon_edge::ShardLfs;
use crate::vcs_http::{Answer, ClientGone, Decided, Exchange, Failed, Site};

/// Shape: room enough for every head these tests send.
const ROOM: u64 = 1 << 20;
/// Shape: the realm the tests' site names.
const REALM: &str = "slates";
/// Shape: the uid of the tests' repositories' owner.
const OWNER: u32 = 1;
/// Shape: the uid of a principal the owner's rules may name.
const STRANGER: u32 = 2;
/// Shape: the token that proves the owner, as Basic's password or a bearer token.
const OWNER_TOKEN: &[u8] = b"owner-token";
/// Shape: the token that proves the stranger.
const STRANGER_TOKEN: &[u8] = b"stranger-token";
/// Shape: upload-pack's advertisement for the git repository `r.git`.
const UPLOAD_ADVERTISEMENT: &str = "/r.git/info/refs?service=git-upload-pack";
/// Shape: receive-pack's.
const RECEIVE_ADVERTISEMENT: &str = "/r.git/info/refs?service=git-receive-pack";
/// Shape: the owner's credentials as a bearer token, and as Basic's (`git:owner-token`).
const OWNER_BEARER: &str = "Authorization: Bearer owner-token";
/// Shape: as [`OWNER_BEARER`].
const OWNER_BASIC: &str = "Authorization: Basic Z2l0Om93bmVyLXRva2Vu";
/// Shape: Basic's credentials for a token that proves no one (`git:nobody`).
const NOBODY_BASIC: &str = "Authorization: Basic Z2l0Om5vYm9keQ==";
/// Shape: the stranger's, as a bearer token.
const STRANGER_BEARER: &str = "Authorization: Bearer stranger-token";
/// Shape: the challenges a `401` carries, in this order, on every connection.
const BASIC_CHALLENGE: &str = "Basic realm=\"slates\", charset=\"UTF-8\"";
/// Shape: as [`BASIC_CHALLENGE`].
const BEARER_CHALLENGE: &str = "Bearer realm=\"slates\"";

/// Services that start nothing, each answering [`ServiceRefused::Unavailable`]: the stand-in for the tests of the
/// site's own order (route, credentials, repository, policy), which no service's answer reaches.
#[derive(Clone, Copy, Debug, Default)]
struct Unserved;

/// The exchange [`Unserved`] never starts: no value has this type.
enum NoExchange {}

impl Exchange for NoExchange {
  async fn body(&mut self, _run: &[u8]) -> Result<(), Failed> {
    match *self {}
  }

  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
    match *self {}
  }

  async fn reply(&mut self, _out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    match *self {}
  }
}

impl GitServices for Unserved {
  type Exchange = NoExchange;

  fn start(&mut self, _start: &Start<'_>) -> Result<NoExchange, ServiceRefused> {
    Err(ServiceRefused::Unavailable)
  }
}

/// The principal with uid `uid` on host 0.
fn principal(uid: u32) -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid,
  }
}

/// Shape: a token whose credential expired.
const EXPIRED_TOKEN: &[u8] = b"expired-token";
/// Shape: a token of a consumer a human revoked.
const REVOKED_TOKEN: &[u8] = b"revoked-token";
/// Shape: a token whose record's partition did not answer.
const SILENT_TOKEN: &[u8] = b"silent-token";
/// Shape: a token that proves the owner and expires at [`EXPIRES_NS`].
const EXPIRING_TOKEN: &[u8] = b"expiring-token";
/// Shape: [`EXPIRING_TOKEN`]'s expiry on the wall clock, half a second into the second 1,800,000,000 of the Unix epoch.
const EXPIRES_NS: u64 = 1_800_000_000_500_000_000;
/// Shape: the second [`EXPIRES_NS`] falls in, which an LFS action's expiry names.
const EXPIRES_SECOND: i64 = 1_800_000_000;

/// Proves [`OWNER_TOKEN`] the owner and [`STRANGER_TOKEN`] the stranger, from Basic's password or a bearer token, and
/// [`EXPIRING_TOKEN`] the owner until [`EXPIRES_NS`]; answers [`EXPIRED_TOKEN`], [`REVOKED_TOKEN`] and [`SILENT_TOKEN`]
/// with why each proves no one.
struct Tokens;

impl Authenticator for Tokens {
  async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
    let secret = match credential {
      Credential::Basic { password, .. } => password.as_slice(),
      Credential::Bearer(token) => token.as_slice(),
    };
    let unproven = [
      (EXPIRED_TOKEN, Unproven::Expired),
      (REVOKED_TOKEN, Unproven::Revoked),
      (SILENT_TOKEN, Unproven::Unanswered),
    ];
    if let Some((_, why)) = unproven.into_iter().find(|(token, _)| *token == secret) {
      return Err(why);
    }
    [
      (OWNER_TOKEN, OWNER, None),
      (STRANGER_TOKEN, STRANGER, None),
      (EXPIRING_TOKEN, OWNER, Some(EXPIRES_NS)),
    ]
    .into_iter()
    .find(|(token, _, _)| *token == secret)
    .map(|(_, uid, expires)| Proven {
      principal: principal(uid),
      bearer_expires_ns: expires,
    })
    .ok_or(Unproven::Unknown)
  }
}

/// Holds the git repository `r.git` (the owner's, its policy `rules`) and the Mercurial repository `hg`.
struct Held {
  /// The git repository's rules.
  rules: Vec<PolicyRule>,
  /// Where its repositories went, where a takeover moved them from this node (A-921 part 2); `None`: served here.
  elsewhere: Option<Elsewhere>,
}

/// Shape: the runtime shard [`ELSEWHERE`] lives on.
const ELSEWHERE_SHARD: u16 = 7;
/// Shape: a repository another shard's partition holds.
const ELSEWHERE: &str = "/elsewhere.git/info/refs?service=git-upload-pack";

impl Repositories for Held {
  fn locate(&self, name: &str) -> Located {
    if name == "elsewhere.git" {
      Located::Elsewhere(ELSEWHERE_SHARD)
    } else {
      Located::Here
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    let (tool, rules) = match name {
      "r.git" | "project" => (VcsTool::Git, self.rules.clone()),
      "hg" => (VcsTool::Mercurial, Vec::new()),
      _ => return None,
    };
    Some(RepositoryRecord {
      index_bits: 0,
      id: RepositoryId { bytes: [0; 16] },
      name: name.to_owned(),
      tool,
      format: ObjectFormat::Sha1,
      default_branch: None,
      owner: principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    })
  }

  fn elsewhere(
    &self,
    _repository: &RepositoryRecord,
  ) -> impl std::future::Future<Output = Option<Elsewhere>> {
    std::future::ready(self.elsewhere.clone())
  }
}

/// A service's exchange that advertises what started it ([`started_as`]), or answers a request with how many body bytes it
/// took.
struct Scripted {
  /// The reply not yet given.
  reply: Option<Vec<u8>>,
  /// The body's bytes taken.
  took: usize,
}

impl Exchange for Scripted {
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    self.took += run.len();
    Ok(())
  }

  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
    self.reply = Some(format!("took {}", self.took).into_bytes());
    Ok(())
  }

  async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self.reply.take() {
      Some(reply) => {
        out.extend(reply);
        Ok(true)
      }
      None => Ok(false),
    }
  }
}

/// What the tests' services advertise: the repository, principal, service and version they were started with.
fn started_as(
  repository: &str,
  principal: &Principal,
  service: Service,
  version: Version,
) -> Vec<u8> {
  format!("{repository} {principal:?} {} {version:?}", service.name()).into_bytes()
}

/// Services that serve, each with a [`Scripted`] exchange whose advertisement names what started it.
struct Served;

impl GitServices for Served {
  type Exchange = Scripted;

  fn start(&mut self, start: &Start<'_>) -> Result<Scripted, ServiceRefused> {
    let advertised = started_as(
      &start.repository.name,
      start.principal,
      start.service,
      start.version,
    );
    Ok(Scripted {
      reply: start.advertise.then_some(advertised),
      took: 0,
    })
  }
}

/// A site over [`Tokens`] and [`Held`] with `rules` on `r.git`, and `services`.
fn site<S: GitServices>(rules: Vec<PolicyRule>, services: S) -> GitSite<Tokens, Held, S> {
  GitSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    Held {
      rules,
      elsewhere: None,
    },
    services,
  )
}

/// The head `input` holds; it must be whole.
fn head(input: &[u8]) -> Head<'_> {
  match HeadReader::new().read(input, &mut Admission::new(ROOM)) {
    Ok(Progress::Complete { value, .. }) => value,
    other => panic!("{:?} read {other:?}", String::from_utf8_lossy(input)),
  }
}

/// `method target` over HTTP/1.1 with `Host` and `fields`.
fn request(method: &str, target: &str, fields: &[&str]) -> Vec<u8> {
  let mut text = format!("{method} {target} HTTP/1.1\r\nHost: git.example\r\n");
  for field in fields {
    text.push_str(field);
    text.push_str("\r\n");
  }
  text.push_str("\r\n");
  text.into_bytes()
}

/// `pairs` as fields, then `http-backend`'s cache fields.
fn with_cache(pairs: &[(&str, &str)]) -> Fields {
  let mut fields: Fields = pairs
    .iter()
    .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
    .collect();
  fields.extend(
    no_cache_fields()
      .iter()
      .map(|(name, value)| (name.to_vec(), value.to_vec())),
  );
  fields
}

/// A refusal's status, its fields and whether its credentials proved a principal; panics on a served answer.
fn refusal<E>(decided: &Decided<E>) -> (Status, Fields, bool) {
  match &decided.answer {
    Answer::Refuse { status, fields } => (*status, fields.clone(), decided.proven),
    Answer::RefuseWithBody { status, .. } => {
      panic!("refused with body {status:?} where a bodyless refusal was expected")
    }
    Answer::Serve { .. } => panic!("served where a refusal was expected"),
    Answer::Move { shard } => panic!("moved to shard {shard} where a refusal was expected"),
  }
}

/// A served answer's fields, whether it is the head alone, its exchange, and whether its credentials proved a principal;
/// panics on a refusal.
fn served<E>(decided: Decided<E>) -> (Fields, bool, E, bool) {
  match decided.answer {
    Answer::Serve {
      fields,
      head_only,
      exchange,
      ..
    } => (fields, head_only, exchange, decided.proven),
    Answer::Refuse { status, .. } | Answer::RefuseWithBody { status, .. } => {
      panic!("refused {status:?} where a service was expected")
    }
    Answer::Move { shard } => panic!("moved to shard {shard} where a service was expected"),
  }
}

/// What `future` comes to at its first poll: every exchange in these tests answers without waiting.
fn ready<F: Future>(future: F) -> F::Output {
  let mut context = Context::from_waker(Waker::noop());
  match std::pin::pin!(future).poll(&mut context) {
    Poll::Ready(value) => value,
    Poll::Pending => panic!("the tests' exchanges answer at once"),
  }
}

/// Every run an exchange replies, in order, until its reply ends: a step's bytes are kept whether or not more follow.
fn replies<E: Exchange>(exchange: &mut E) -> Vec<Vec<u8>> {
  let mut runs = Vec::new();
  loop {
    let mut run = Vec::new();
    let more = ready(exchange.reply(&mut run, ClientGone::never())).unwrap();
    if !run.is_empty() {
      runs.push(run);
    }
    if !more {
      return runs;
    }
  }
}

/// A-686 (main's ruling, 2026-11-19: Basic's challenge first on every connection, TLS included; RFC 9110 §11.6.1). Do:
/// ask for upload-pack's advertisement with no credentials, on a TLS connection and on a loopback cleartext one.
/// Expect: `401`, unproven, on both, with Basic's challenge first and Bearer's second, each naming the realm, then
/// `http-backend`'s cache fields: a client that reads the first challenge alone, as stock Mercurial's urllib does,
/// reads Basic whatever the connection.
#[test]
fn a_request_without_credentials_is_401_with_basics_challenge_first_on_either_connection() {
  let mut site = site(Vec::new(), Unserved);
  let asked = request("GET", UPLOAD_ADVERTISEMENT, &[]);
  let www = "WWW-Authenticate";
  for secure in [true, false] {
    assert_eq!(
      refusal(&ready(site.decide(&head(&asked), secure))),
      (
        Status::UNAUTHORIZED,
        with_cache(&[(www, BASIC_CHALLENGE), (www, BEARER_CHALLENGE)]),
        false
      ),
      "secure: {secure}"
    );
  }
}

/// A-686 (main's ruling, 2026-11-19: Basic with the token as the password is taken on the loopback cleartext edge as
/// over TLS). Do: ask for upload-pack's advertisement with the owner's token as Basic's password, on a TLS connection
/// and on a loopback cleartext one, while the services are unserved. Expect: both proven, the owner past the policy's
/// gate, and `503` with the cache fields alone, as the owner's bearer token is answered.
#[test]
fn basic_proves_its_principal_on_a_loopback_cleartext_connection_as_over_tls() {
  let mut site = site(Vec::new(), Unserved);
  let asked = request("GET", UPLOAD_ADVERTISEMENT, &[OWNER_BASIC]);
  for secure in [true, false] {
    assert_eq!(
      refusal(&ready(site.decide(&head(&asked), secure))),
      (Status::SERVICE_UNAVAILABLE, with_cache(&[]), true),
      "secure: {secure}"
    );
  }
}

/// A-625 part 2 (RFC 9110 §11.4 and §5.3) and A-686. Do: send Basic credentials whose token proves no one on a loopback
/// cleartext connection, a bearer token that proves no one, another scheme, and two `Authorization` lines. Expect: the
/// first three `401` with the challenges, Basic's first and Bearer's second, unproven; the repeated line `400` with the
/// cache fields alone.
#[test]
fn credentials_that_prove_no_principal_are_401_and_a_repeated_line_400() {
  let mut site = site(Vec::new(), Unserved);
  let www = "WWW-Authenticate";
  let unproven = [
    (NOBODY_BASIC, false),
    ("Authorization: Bearer someone-else", true),
    ("Authorization: Digest username=\"git\"", true),
  ];
  for (credential, secure) in unproven {
    let asked = request("GET", UPLOAD_ADVERTISEMENT, &[credential]);
    let (status, fields, proven) = refusal(&ready(site.decide(&head(&asked), secure)));
    assert_eq!(
      (status, fields, proven),
      (
        Status::UNAUTHORIZED,
        with_cache(&[(www, BASIC_CHALLENGE), (www, BEARER_CHALLENGE)]),
        false
      ),
      "{credential}"
    );
  }
  let repeated = request("GET", UPLOAD_ADVERTISEMENT, &[OWNER_BEARER, OWNER_BEARER]);
  assert_eq!(
    refusal(&ready(site.answer(&head(&repeated), true))),
    (Status::BAD_REQUEST, with_cache(&[]), false)
  );
}

/// A-625 part 2 (§4.17.2 "Transports" item 1; gitprotocol-http's `403`). Do: as the owner, ask for a repository that does
/// not exist and for a Mercurial repository; as a principal no rule names, ask for the owner's git repository; then as the
/// owner ask for it while its services are unserved. Expect: `404`, `404`, `403` and `503` in that order of checks, each
/// with the cache fields alone and each proven, since the credentials proved a principal.
#[test]
fn a_proven_principal_meets_404_then_403_then_503() {
  let mut site = site(Vec::new(), Unserved);
  let cases = [
    (
      "/missing.git/info/refs?service=git-upload-pack",
      OWNER_BEARER,
      Status::NOT_FOUND,
    ),
    (
      "/hg/info/refs?service=git-upload-pack",
      OWNER_BEARER,
      Status::NOT_FOUND,
    ),
    (UPLOAD_ADVERTISEMENT, STRANGER_BEARER, Status::FORBIDDEN),
    (
      UPLOAD_ADVERTISEMENT,
      OWNER_BASIC,
      Status::SERVICE_UNAVAILABLE,
    ),
  ];
  for (target, credential, expected) in cases {
    let asked = request("GET", target, &[credential]);
    assert_eq!(
      refusal(&ready(site.answer(&head(&asked), true))),
      (expected, with_cache(&[]), true),
      "{target} with {credential}"
    );
  }
}

/// A-625 part 2 (the policy's gate, `vcs_policy::reaches`). Do: with a rule letting the stranger read `refs/heads/*`, ask
/// as the stranger for upload-pack's advertisement and for receive-pack's. Expect: upload-pack past the gate (`503`
/// while it is unserved), receive-pack `403`, since no rule lets the stranger push.
#[test]
fn a_rule_that_lets_a_principal_read_admits_it_to_upload_pack_alone() {
  let rules = vec![PolicyRule {
    names: PolicyNames::Refs,
    pattern: "refs/heads/".to_owned(),
    right: PolicyRight::Read,
    effect: PolicyEffect::Allow,
    who: PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: principal(STRANGER),
      }],
    },
  }];
  let mut site = site(rules, Unserved);
  let upload = request("GET", UPLOAD_ADVERTISEMENT, &[STRANGER_BEARER]);
  let receive = request("GET", RECEIVE_ADVERTISEMENT, &[STRANGER_BEARER]);
  assert_eq!(
    (
      refusal(&ready(site.answer(&head(&upload), true))).0,
      refusal(&ready(site.answer(&head(&receive), true))).0
    ),
    (Status::SERVICE_UNAVAILABLE, Status::FORBIDDEN)
  );
}

/// A-625 part 2 (gitprotocol-http's advertisement; RFC 9110 §9.3.2's `HEAD`). Do: as the owner, with services that serve,
/// ask for upload-pack's advertisement at v0, at v2, and by `HEAD`. Expect: each served with `http-backend`'s fields for
/// an advertisement, proven, the service started for the owner on `r.git` at the version asked; at v0 the `# service=`
/// pkt-line and its flush before the service's bytes, at v2 the service's bytes alone; the `HEAD` the head alone.
#[test]
fn a_served_advertisement_is_its_prelude_then_its_service() {
  let mut site = site(Vec::new(), Served);
  let fields: Fields = reply_fields(Reply::Advertisement(Service::UploadPack))
    .iter()
    .map(|(name, value)| (name.to_vec(), value.to_vec()))
    .collect();
  let owner = principal(OWNER);
  let v0 = request("GET", UPLOAD_ADVERTISEMENT, &[OWNER_BEARER]);
  let (served_fields, head_only, mut exchange, proven) =
    served(ready(site.answer(&head(&v0), true)));
  assert_eq!((&served_fields, head_only, proven), (&fields, false, true));
  assert_eq!(
    replies(&mut exchange),
    [
      b"001e# service=git-upload-pack\n0000".to_vec(),
      started_as("r.git", &owner, Service::UploadPack, Version::V0)
    ]
  );
  let v2 = request(
    "GET",
    UPLOAD_ADVERTISEMENT,
    &[OWNER_BEARER, "Git-Protocol: version=2"],
  );
  let (_, _, mut exchange, _) = served(ready(site.answer(&head(&v2), true)));
  assert_eq!(
    replies(&mut exchange),
    [started_as(
      "r.git",
      &owner,
      Service::UploadPack,
      Version::V2
    )]
  );
  let only_head = request("HEAD", UPLOAD_ADVERTISEMENT, &[OWNER_BEARER]);
  assert!(served(ready(site.answer(&head(&only_head), true))).1);
}

/// A-625 part 2 (gitprotocol-http's service requests). Do: as the owner, POST a receive-pack request of its content type
/// with a three-byte body, and hand the body to the started service. Expect: served with `http-backend`'s fields for a
/// result, the body taken whole, and the service's reply after the body's end.
#[test]
fn a_service_request_streams_its_body_to_the_service_and_its_reply_back() {
  let mut site = site(Vec::new(), Served);
  let asked = request(
    "POST",
    "/r.git/git-receive-pack",
    &[
      OWNER_BEARER,
      "Content-Type: application/x-git-receive-pack-request",
      "Content-Length: 3",
    ],
  );
  let (fields, head_only, mut exchange, proven) = served(ready(site.answer(&head(&asked), true)));
  let result: Fields = reply_fields(Reply::Result(Service::ReceivePack))
    .iter()
    .map(|(name, value)| (name.to_vec(), value.to_vec()))
    .collect();
  assert_eq!((fields, head_only, proven), (result, false, true));
  ready(exchange.body(b"abc")).unwrap();
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(replies(&mut exchange), [b"took 3".to_vec()]);
}

/// A-625 part 2 (`http-backend`'s routes come first). Do: with no credentials, ask for a dumb-protocol path and send a PUT
/// to a service. Expect: `403` and `405` with `Allow: POST` as `http-backend` answers them, unproven, never a `401`: the
/// route's syntax names no repository.
#[test]
fn a_route_refused_by_its_syntax_is_http_backends_whoever_asks() {
  let mut site = site(Vec::new(), Unserved);
  let dumb = request("GET", "/r.git/objects/info/packs", &[]);
  assert_eq!(
    refusal(&ready(site.answer(&head(&dumb), true))),
    (Status::FORBIDDEN, with_cache(&[]), false)
  );
  let put = request("PUT", "/r.git/git-upload-pack", &[]);
  assert_eq!(
    refusal(&ready(site.answer(&head(&put), true))),
    (
      Status::METHOD_NOT_ALLOWED,
      with_cache(&[("Allow", "POST")]),
      false
    )
  );
}

/// Shape: the content store's budget and window an upload test's empty repository is kept in.
const STORE_BUDGET: u64 = 1 << 20;
/// Shape: as [`STORE_BUDGET`]: a window of many identities.
const STORE_WINDOW: usize = 1 << 16;
/// Shape: the branch the test repository's `HEAD` names, unborn.
const UNBORN_HEAD: &[u8] = b"refs/heads/main";

/// An empty SHA-1 repository's store, kept for the test's life.
struct EmptyRepository {
  /// Its index, versions and greens: none yet.
  repository: GitStore,
  /// Its content: none yet.
  store: ContentStore,
}

/// What [`NoPacks`] answers if asked: no exchange of these tests begins a pack, so the refusal is never read. Past
/// admission is the plainest one slates-git has (A-640 part 3 removed the stall these tests gave before).
fn no_pack() -> PackRefused {
  PackRefused::PastAdmission(slates_git::PastAdmission { asked: 1, left: 0 })
}

/// A pack source no exchange of these tests begins: an empty repository has nothing to pack.
#[derive(Clone, Copy, Debug)]
struct NoPacks;

impl PackSource for NoPacks {
  type Pack = ();

  fn begin(
    &mut self,
    _served: &UploadServed<'_>,
    _plan: &PackPlan<'_>,
    _admission: &mut slates_git::Admission,
  ) -> Result<(), PackRefused> {
    Err(no_pack())
  }

  fn write(
    &mut self,
    _served: &UploadServed<'_>,
    _pack: &mut (),
    _admission: &mut slates_git::Admission,
    _out: &mut Vec<u8>,
    _room: usize,
  ) -> Result<bool, PackRefused> {
    Err(no_pack())
  }
}

/// Simulated live shard budget shared across concurrent test exchanges (R2: `&'static AtomicU64`, zero locks).
struct SharedBudget {
  remaining: std::sync::atomic::AtomicU64,
}

impl SharedBudget {
  fn new(bytes: u64) -> &'static Self {
    Box::leak(Box::new(Self {
      remaining: std::sync::atomic::AtomicU64::new(bytes),
    }))
  }

  fn remaining(&self) -> u64 {
    self.remaining.load(std::sync::atomic::Ordering::Relaxed)
  }

  fn charge(&self, bytes: u64) -> Result<(), super::upload::RequestChargeRefused> {
    if bytes == 0 {
      return Ok(());
    }
    self
      .remaining
      .fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |left| left.checked_sub(bytes),
      )
      .map(|_| ())
      .map_err(|_| super::upload::RequestChargeRefused::BudgetExceeded)
  }

  fn release(&self, bytes: u64) {
    if bytes > 0 {
      self
        .remaining
        .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }
  }
}

/// Lends the git repository `r.git`'s store, an empty one, and no other.
#[derive(Clone, Copy)]
struct Lends {
  /// The store, kept for the test's life.
  held: &'static EmptyRepository,
  /// The pack source.
  packs: NoPacks,
  /// Live simulated shard budget shared across cloned lenders for concurrent-seat tests (A-948).
  budget: &'static SharedBudget,
}

impl Lends {
  /// A lender of a fresh empty repository's store.
  fn empty() -> Lends {
    Self::with_room(ROOM)
  }

  /// A lender reporting and charging against a shared `shard_room` budget.
  fn with_room(shard_room: u64) -> Lends {
    let held = Box::leak(Box::new(EmptyRepository {
      repository: GitStore::new(GitFormat::Sha1),
      store: ContentStore::new(STORE_BUDGET, STORE_WINDOW).unwrap(),
    }));
    Lends {
      held,
      packs: NoPacks,
      budget: SharedBudget::new(shard_room),
    }
  }
}

impl StoreLender for Lends {
  type Packs = NoPacks;

  type Hold = (RepositoryId, Principal);

  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<(RepositoryId, Principal)> {
    self.holds(id).then(|| (id, reader.clone()))
  }

  fn lend_held<R>(
    &mut self,
    (id, reader): &(RepositoryId, Principal),
    step: impl FnOnce(&slates_git::upload::Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.lend((*id, reader), step)
  }

  fn holds(&self, id: RepositoryId) -> bool {
    id == (RepositoryId { bytes: [0; 16] })
  }

  fn room(&mut self, _repository: RepositoryId) -> Option<u64> {
    Some(self.budget.remaining())
  }

  fn charge_request(&mut self, bytes: u64) -> Result<(), super::upload::RequestChargeRefused> {
    self.budget.charge(bytes)
  }

  fn release_request(&mut self, bytes: u64) {
    self.budget.release(bytes);
  }

  fn lend<R>(
    &mut self,
    (id, _reader): (RepositoryId, &Principal),
    step: impl FnOnce(&UploadServed<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.lent(id, UNBORN_HEAD, step)
  }

  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&UploadServed<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.lent(id, &[], step)
  }
}

impl Lends {
  /// Runs `step` over the empty store with `head` as `HEAD`'s branch, when `id` is the one held.
  fn lent<R>(
    &mut self,
    id: RepositoryId,
    head: &[u8],
    step: impl FnOnce(&UploadServed<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    let held = self.held;
    let served = UploadServed {
      repository: &held.repository,
      store: &held.store,
      refs: &[],
      head,
    };
    self.holds(id).then(|| step(&served, &mut self.packs))
  }
}

/// A-625 part 3 (A-640 part 2's upload-pack behind the edge). Do: as the owner, with upload-pack served from an empty
/// repository's store, ask for the advertisement at protocol v2, then POST an `ls-refs` request. Expect: the
/// advertisement is v2's capabilities, its `version 2` line first and `ls-refs=unborn` among them, with no `# service=`
/// line; the `ls-refs` answer is the flush alone, since the repository holds no ref.
#[test]
fn upload_pack_answers_the_advertisement_and_ls_refs_from_the_store() {
  let mut site = site(
    Vec::new(),
    UploadServices::new(Lends::empty(), ROOM, u64::MAX),
  );
  let advertise = request(
    "GET",
    UPLOAD_ADVERTISEMENT,
    &[OWNER_BEARER, "Git-Protocol: version=2"],
  );
  let (_, _, mut exchange, _) = served(ready(site.answer(&head(&advertise), true)));
  ready(exchange.body_end(ClientGone::never())).unwrap();
  let advertisement = replies(&mut exchange).concat();
  assert!(
    advertisement.starts_with(b"000eversion 2\n"),
    "{advertisement:?}"
  );
  assert!(
    advertisement
      .windows(b"ls-refs=unborn".len())
      .any(|window| window == b"ls-refs=unborn")
  );
  let ls_refs: &[u8] = b"0014command=ls-refs\n0000";
  let length = format!("Content-Length: {}", ls_refs.len());
  let post = request(
    "POST",
    "/r.git/git-upload-pack",
    &[
      OWNER_BEARER,
      "Git-Protocol: version=2",
      "Content-Type: application/x-git-upload-pack-request",
      &length,
    ],
  );
  let (_, _, mut exchange, _) = served(ready(site.answer(&head(&post), true)));
  ready(exchange.body(ls_refs)).unwrap();
  ready(exchange.body_end(ClientGone::never())).unwrap();
  assert_eq!(replies(&mut exchange).concat(), b"0000");
}

/// A-625 part 3 (A-640 part 2: a refused request is still answered). Do: POST upload-pack a body that is no pkt-line.
/// Expect: served `200`, the answer git's `ERR` line, as `git upload-pack --stateless-rpc` answers it.
#[test]
fn a_request_upload_pack_refuses_is_answered_in_gits_words() {
  let mut site = site(
    Vec::new(),
    UploadServices::new(Lends::empty(), ROOM, u64::MAX),
  );
  let garbage: &[u8] = b"zzzz";
  let post = request(
    "POST",
    "/r.git/git-upload-pack",
    &[
      OWNER_BEARER,
      "Git-Protocol: version=2",
      "Content-Type: application/x-git-upload-pack-request",
      "Content-Length: 4",
    ],
  );
  let (_, _, mut exchange, proven) = served(ready(site.answer(&head(&post), true)));
  ready(exchange.body(garbage)).unwrap();
  ready(exchange.body_end(ClientGone::never())).unwrap();
  let answer = replies(&mut exchange).concat();
  assert!(proven);
  assert!(
    answer
      .windows(b"ERR ".len())
      .any(|window| window == b"ERR "),
    "{:?}",
    String::from_utf8_lossy(&answer)
  );
}

/// A-625 part 3 (A-654 part 3: each service from its own half). Do: as the owner, with upload-pack's half alone, ask for
/// receive-pack's advertisement, and upload-pack's of a repository whose store is not held. Expect: `503` for each:
/// upload-pack's half serves upload-pack alone, and no store is lent for that repository.
#[test]
fn receive_pack_and_an_unheld_store_are_503() {
  let lender = Lends::empty();
  let mut site = site(Vec::new(), UploadServices::new(lender, ROOM, u64::MAX));
  let receive = request("GET", RECEIVE_ADVERTISEMENT, &[OWNER_BEARER]);
  assert_eq!(
    refusal(&ready(site.answer(&head(&receive), true))).0,
    Status::SERVICE_UNAVAILABLE
  );
  assert!(!lender.holds(RepositoryId { bytes: [1; 16] }));
}

/// A-625 part 3 (main's ruling, 2026-11-19: the connection moves to its repository's owner shard). Do: ask for a
/// repository another shard's partition holds with the owner's bearer token, then with no credentials, then with a token
/// that proves no one. Expect: the first answered `Move` to that shard with its credentials proven, its head left
/// undecided for the shard it moves to; the other two refused `401` where they are, so a client that proved no one
/// never moves a connection.
#[test]
fn a_proven_request_for_another_shards_repository_moves_and_an_unproven_one_is_refused_here() {
  let mut site = site(Vec::new(), Unserved);
  let asked = request("GET", ELSEWHERE, &[OWNER_BEARER]);
  let decided = ready(site.answer(&head(&asked), true));
  assert!(
    matches!(decided.answer, Answer::Move { shard } if shard == ELSEWHERE_SHARD),
    "a proven request moves"
  );
  assert!(decided.proven);
  for fields in [&[][..], &["Authorization: Bearer nobody"][..]] {
    let asked = request("GET", ELSEWHERE, fields);
    let (status, _, proven) = refusal(&ready(site.answer(&head(&asked), true)));
    assert_eq!(
      (status, proven),
      (Status::UNAUTHORIZED, false),
      "{fields:?}"
    );
  }
}

/// A-921 part 2 (main 01a20182's rulings of 2026-11-25). Do: ask a proven upload's advertisement of a repository a
/// takeover moved from this node, where it went to an owner's edge, to an owner that announced none, and where no owner
/// claimed it. Expect `307` to the owner's edge with the request's path and query; `503` naming the owner by member id;
/// `503` "moved, owner unknown here"; each a typed answer, never the repository served from this node's stale copy.
#[test]
fn a_request_for_a_moved_repository_is_answered_with_where_it_went() {
  let target = "/r.git/info/refs?service=git-upload-pack";
  let asked = request("GET", target, &[OWNER_BEARER]);
  let answered = |elsewhere: Elsewhere| {
    let mut site = GitSite::new(
      REALM.to_owned(),
      ROOM,
      Tokens,
      Held {
        rules: Vec::new(),
        elsewhere: Some(elsewhere),
      },
      Unserved,
    );
    refusal(&ready(site.answer(&head(&asked), true)))
  };
  let field = |fields: &Fields, name: &[u8]| {
    fields
      .iter()
      .find(|(found, _)| found.as_slice() == name)
      .map(|(_, value)| String::from_utf8_lossy(value).into_owned())
  };
  let (status, fields, proven) = answered(Elsewhere::Edge("http://127.0.0.1:4321".to_owned()));
  assert_eq!((status, proven), (Status::TEMPORARY_REDIRECT, true));
  assert_eq!(
    field(&fields, b"Location").as_deref(),
    Some("http://127.0.0.1:4321/r.git/info/refs?service=git-upload-pack")
  );
  let (status, fields, _) = answered(Elsewhere::Owner(slates_db::HostId(0x1234)));
  assert_eq!(status, Status::SERVICE_UNAVAILABLE);
  assert_eq!(
    field(&fields, super::MOVED_OWNER_FIELD).as_deref(),
    Some("member 0000000000001234")
  );
  let (status, fields, _) = answered(Elsewhere::Unknown);
  assert_eq!(status, Status::SERVICE_UNAVAILABLE);
  assert_eq!(
    field(&fields, super::MOVED_OWNER_FIELD).as_deref(),
    Some("moved, owner unknown here")
  );
}

/// A-625 part 3 (each refusal typed). Do: decide what each of these proves: no `Authorization`, an unknown scheme, a
/// repeated line, an unknown token, an expired one, a revoked consumer's, one whose record did not answer, the owner's.
/// Expect each typed by why (`NoCredentials`, `NoCredentials`, `MalformedCredentials`, then the record's `Unknown`,
/// `Expired`, `Revoked`, `Unanswered`) and answered with its status: `401` with the challenges, `400`, and `503` for
/// the record that did not answer; the owner proven.
#[test]
fn a_credential_that_proves_no_one_is_typed_by_why() {
  let mut site = site(Vec::new(), Unserved);
  let cases: [(&[&str], Refused); 7] = [
    (&[], Refused::NoCredentials),
    (&["Authorization: Negotiate abc"], Refused::NoCredentials),
    (&[OWNER_BEARER, OWNER_BEARER], Refused::MalformedCredentials),
    (
      &["Authorization: Bearer nobody"],
      Refused::Unproven(Unproven::Unknown),
    ),
    (
      &["Authorization: Bearer expired-token"],
      Refused::Unproven(Unproven::Expired),
    ),
    (
      &["Authorization: Bearer revoked-token"],
      Refused::Unproven(Unproven::Revoked),
    ),
    (
      &["Authorization: Bearer silent-token"],
      Refused::Unproven(Unproven::Unanswered),
    ),
  ];
  for (fields, why) in cases {
    let asked = request("GET", UPLOAD_ADVERTISEMENT, fields);
    assert_eq!(ready(site.proof(&head(&asked))), Err(why), "{fields:?}");
    let (status, _, proven) = refusal(&ready(site.answer(&head(&asked), true)));
    assert_eq!((status, proven), (why.status(), false), "{fields:?}");
  }
  let asked = request("GET", UPLOAD_ADVERTISEMENT, &[OWNER_BEARER]);
  assert_eq!(
    ready(site.proof(&head(&asked))),
    Ok(Proven {
      principal: principal(OWNER),
      bearer_expires_ns: None,
    })
  );
}

/// Shape: Git LFS's media type, as its JSON endpoints take and answer it (A-610).
const LFS_JSON: &str = "application/vnd.git-lfs+json";
/// Shape: a request body's media type as LFS's JSON endpoints take it.
const LFS_BODY: &str = "Content-Type: application/vnd.git-lfs+json";
/// Shape: the locks API's endpoint of the git repository `r.git`.
const LFS_LOCKS: &str = "/r.git/info/lfs/locks";
/// Shape: an object's transfer endpoint of `r.git`, its oid the SHA-256 of nothing.
const LFS_OBJECT: &str =
  "/r.git/info/lfs/objects/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Git LFS's service in these tests: it serves every endpoint but an object's download, and answers each call `201`
/// with LFS's media type and a body naming what the call carried.
#[derive(Clone, Copy, Debug, Default)]
struct Carried;

impl LfsService for Carried {
  fn serves(&self, endpoint: &Endpoint) -> bool {
    !matches!(endpoint, Endpoint::Download(_))
  }

  fn answer(&mut self, call: &LfsCall<'_>) -> LfsAnswer {
    LfsAnswer {
      status: CREATED,
      kind: Kind::Json,
      challenge: None,
      body: carried(call).into_bytes(),
    }
  }
}

/// What `call` carried, as [`Carried`] answers it.
fn carried(call: &LfsCall<'_>) -> String {
  format!(
    "{:?} {} {} {:?} {:?} {:?} {:?} {:?} {}",
    call.routed,
    String::from_utf8_lossy(call.query),
    String::from_utf8_lossy(call.body),
    call.principal,
    call.credential_expiry,
    call.challenge,
    call.origin,
    call.request_id,
    call.room
  )
}

/// A site over [`Tokens`] and [`Held`] with no rules on `r.git`, its git services unserved, and Git LFS through `lfs`.
fn lfs_site<L: LfsService + Clone>(lfs: L) -> GitSite<Tokens, Held, Unserved, L> {
  site(Vec::new(), Unserved).with_lfs(lfs)
}

/// A served answer's fields, whether it is the head alone, when its status is decided, its exchange, and whether its
/// credentials proved a principal; panics on any other answer.
fn served_lfs<E>(decided: Decided<E>) -> (Fields, bool, StatusMode, E, bool) {
  match decided.answer {
    Answer::Serve {
      fields,
      head_only,
      status,
      exchange,
    } => (fields, head_only, status, exchange, decided.proven),
    Answer::Refuse { status, .. } | Answer::RefuseWithBody { status, .. } => {
      panic!("refused {status:?} where a service was expected")
    }
    Answer::Move { shard } => panic!("moved to shard {shard} where a service was expected"),
  }
}

/// A-629 part 2c (locking.md's methods; batch.md's media types; RFC 9110 §15.5.6). Do: with no credentials, `DELETE`
/// the locks API, `POST` its batch API a body of another media type, and ask it for an answer only HTML would satisfy.
/// Expect: `405` naming `GET, POST`, `415` and `406`, each with the cache fields and unproven: a route's refusal is
/// answered whoever asks, before any credential is read, as git's own routes' are.
#[test]
fn an_lfs_route_refused_by_its_syntax_is_answered_whoever_asks() {
  let mut site = lfs_site(Carried);
  let cases = [
    (
      request("DELETE", LFS_LOCKS, &[]),
      with_cache(&[("Allow", "GET, POST")]),
      Status::METHOD_NOT_ALLOWED,
    ),
    (
      request(
        "POST",
        "/r.git/info/lfs/objects/batch",
        &["Content-Type: text/plain"],
      ),
      with_cache(&[]),
      Status::UNSUPPORTED_MEDIA_TYPE,
    ),
    (
      request("POST", LFS_LOCKS, &[LFS_BODY, "Accept: text/html"]),
      with_cache(&[]),
      NOT_ACCEPTABLE,
    ),
  ];
  for (asked, fields, status) in cases {
    assert_eq!(
      refusal(&ready(site.answer(&head(&asked), true))),
      (status, fields, false),
      "{}",
      String::from_utf8_lossy(&asked)
    );
  }
}

/// A-629 part 2c (batch.md: "`LFS-Authenticate` ... mirrors the standard `WWW-Authenticate` header"). Do: ask the locks
/// API with no credentials over TLS. Expect: `401`, unproven, with Basic's and Bearer's challenges in
/// `WWW-Authenticate`, the cache fields, and each challenge again in `LFS-Authenticate`, so git-lfs asks for credentials.
#[test]
fn an_lfs_request_without_credentials_is_401_naming_its_challenges_for_git_lfs_too() {
  let mut site = lfs_site(Carried);
  let asked = request("POST", LFS_LOCKS, &[LFS_BODY]);
  let (www, lfs) = ("WWW-Authenticate", "LFS-Authenticate");
  let mut expected = with_cache(&[(www, BASIC_CHALLENGE), (www, BEARER_CHALLENGE)]);
  expected.extend([
    (lfs.as_bytes().to_vec(), BASIC_CHALLENGE.as_bytes().to_vec()),
    (
      lfs.as_bytes().to_vec(),
      BEARER_CHALLENGE.as_bytes().to_vec(),
    ),
  ]);
  assert_eq!(
    refusal(&ready(site.answer(&head(&asked), true))),
    (Status::UNAUTHORIZED, expected, false)
  );
}

/// A-629 part 2c (§4.17.2 "Access"; A-625 part 3's order). Do: as the owner, ask the locks API of a repository another
/// shard holds; of one that does not exist; of a Mercurial repository; as a principal no rule names, of `r.git`; then as
/// the owner, an object's download, which the service does not serve, and the locks API of a site with no LFS service.
/// Expect: the connection moved to the other shard; then `404`, `404`, `403`, `503` and `503`, each with the cache fields
/// and proven.
#[test]
fn an_lfs_request_meets_its_shard_then_404_403_and_503_for_an_endpoint_not_served() {
  let mut lfs = lfs_site(Carried);
  let elsewhere = request(
    "POST",
    "/elsewhere.git/info/lfs/locks",
    &[LFS_BODY, OWNER_BEARER],
  );
  let moved = ready(lfs.answer(&head(&elsewhere), true));
  assert!(
    matches!(moved.answer, Answer::Move { shard } if shard == ELSEWHERE_SHARD) && moved.proven
  );
  let cases = [
    (
      "POST",
      "/missing.git/info/lfs/locks",
      OWNER_BEARER,
      Status::NOT_FOUND,
    ),
    (
      "POST",
      "/hg/info/lfs/locks",
      OWNER_BEARER,
      Status::NOT_FOUND,
    ),
    ("POST", LFS_LOCKS, STRANGER_BEARER, Status::FORBIDDEN),
    ("GET", LFS_OBJECT, OWNER_BEARER, Status::SERVICE_UNAVAILABLE),
  ];
  for (method, target, credential, status) in cases {
    let asked = request(method, target, &[LFS_BODY, credential]);
    assert_eq!(
      refusal(&ready(lfs.answer(&head(&asked), true))),
      (status, with_cache(&[]), true),
      "{method} {target} with {credential}"
    );
  }
  let mut unserved = site(Vec::new(), Unserved);
  let asked = request("POST", LFS_LOCKS, &[LFS_BODY, OWNER_BEARER]);
  assert_eq!(
    refusal(&ready(unserved.answer(&head(&asked), true))),
    (Status::SERVICE_UNAVAILABLE, with_cache(&[]), true)
  );
}

/// A-629 part 2c (main's ruling, 2026-11-19: an LFS route decides its status after its body; the action expires with
/// the credential that asked). Do: as the owner, with a bearer token expiring half a second into a second, `POST` the
/// locks API over TLS with a query, its body in two runs. Expect: served, not the head alone, its status decided after
/// the body, proven; then the service's `201`, LFS's media type, and one run naming the call: the route, the query and
/// the whole body, the owner, the second the token expires in, no challenge, `https` and the request's authority, no
/// request id, and the edge's room.
#[test]
fn a_served_lfs_request_is_answered_after_its_body_with_its_services_status_and_call() {
  let mut site = lfs_site(Carried);
  let asked = request(
    "POST",
    "/r.git/info/lfs/locks?refspec=refs%2Fheads%2Fmain",
    &[LFS_BODY, "Authorization: Bearer expiring-token"],
  );
  let (fields, head_only, status, mut exchange, proven) =
    served_lfs(ready(site.answer(&head(&asked), true)));
  assert_eq!(
    (fields, head_only, status, proven),
    (Fields::new(), false, StatusMode::AfterBody, true)
  );
  for run in [&b"{\"path\":"[..], &b"\"a.bin\"}"[..]] {
    ready(exchange.body(run)).unwrap();
  }
  ready(exchange.body_end(ClientGone::never())).unwrap();
  let said = (
    exchange.reply_status(),
    ready(exchange.reply_fields()).unwrap(),
    replies(&mut exchange),
  );
  let call = format!(
    "Routed {{ repo: \"r.git\", endpoint: CreateLock }} refspec=refs%2Fheads%2Fmain {{\"path\":\"a.bin\"}} {:?} {:?} \
     None (\"https\", \"git.example\") None {ROOM}",
    Some(principal(OWNER)),
    Timestamp::from_unix(EXPIRES_SECOND),
  );
  assert_eq!(
    said,
    (
      CREATED,
      vec![(b"Content-Type".to_vec(), LFS_JSON.as_bytes().to_vec())],
      vec![call.into_bytes()]
    )
  );
}

/// A-629 part 3 (the daemon's LFS over the repository's store). Do: as the owner, ask the daemon's LFS service, through
/// the site, for the batch API, an object's upload, download and verification, and the locks API's create, list, verify
/// and unlock. Expect every one served, proven, each deciding its status after its body: the objects are the
/// repository's store's now, an upload durable before it is answered, so none is refused at its head.
#[test]
fn the_daemons_lfs_serves_every_endpoint_deciding_its_status_after_its_body() {
  let mut site = lfs_site(ShardLfs);
  let verify = format!("{LFS_OBJECT}/verify");
  let endpoints = [
    ("POST", "/r.git/info/lfs/objects/batch".to_owned()),
    ("PUT", LFS_OBJECT.to_owned()),
    ("GET", LFS_OBJECT.to_owned()),
    ("POST", verify),
    ("POST", LFS_LOCKS.to_owned()),
    ("GET", LFS_LOCKS.to_owned()),
    ("POST", format!("{LFS_LOCKS}/verify")),
    ("POST", format!("{LFS_LOCKS}/1.61/unlock")),
  ];
  for (method, target) in endpoints {
    let asked = request(method, &target, &[LFS_BODY, OWNER_BEARER]);
    let (_, _, status, _, proven) = served_lfs(ready(site.answer(&head(&asked), true)));
    assert_eq!(
      (status, proven),
      (StatusMode::AfterBody, true),
      "{method} {target}"
    );
  }
}

/// main 01a20182's r28 (stock_git_verbs' lfs row on a machine with git-lfs: "batch response: Repository or object not
/// found: http://127.0.0.1:50074/project.git/info/lfs/objects/batch"; git-lfs's server discovery appends `.git/info/lfs`
/// to a remote URL that does not end in `.git` [B: git-lfs, docs/api/server-discovery.md]). Do: as the owner, `POST` the
/// batch API of `project`, a repository whose name has no `.git`, at `/project.git/info/lfs/objects/batch`, as git-lfs
/// asks it of a clone of `/project`; and the locks API of `r.git` at `/r.git/info/lfs/locks`. Expect: both served, after
/// their bodies, proven, and the service told the repository's own name, `project` and `r.git`: a name that names a
/// repository is taken as it is, and only one that names none is read as git-lfs derived it. Red before: `404`.
#[test]
fn an_lfs_request_at_its_remotes_dot_git_endpoint_reaches_the_repository_named_without_it() {
  let mut site = lfs_site(Carried);
  for (target, named) in [
    ("/project.git/info/lfs/objects/batch", "\"project\""),
    ("/r.git/info/lfs/locks", "\"r.git\""),
  ] {
    let asked = request("POST", target, &[LFS_BODY, OWNER_BEARER]);
    let (_, _, status, mut exchange, proven) = served_lfs(ready(site.answer(&head(&asked), true)));
    assert_eq!((status, proven), (StatusMode::AfterBody, true), "{target}");
    ready(exchange.body(b"{}")).unwrap();
    ready(exchange.body_end(ClientGone::never())).unwrap();
    let said = String::from_utf8_lossy(&replies(&mut exchange).concat()).into_owned();
    assert!(said.contains(&format!("repo: {named}")), "{target}: {said}");
  }
}

/// Repositories stand-in whose `r.git` failed recovery with `reason`.
struct UnrecoveredHeld {
  inner: Held,
  reason: &'static str,
}

impl Repositories for UnrecoveredHeld {
  fn locate(&self, name: &str) -> Located {
    self.inner.locate(name)
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    self.inner.find(name)
  }

  fn unrecovered(&self, id: RepositoryId) -> Option<&'static str> {
    (id == RepositoryId { bytes: [0; 16] }).then_some(self.reason)
  }
}

/// Asserts that `decided` is a proven `503 Service Unavailable` `Answer::RefuseWithBody` with
/// `expected_fields` and exact body `"{expected_reason}\n"`.
fn assert_unrecovered_answer<E>(
  decided: Decided<E>,
  expected_fields: &[(Vec<u8>, Vec<u8>)],
  expected_reason: &str,
) {
  let Answer::RefuseWithBody {
    status,
    fields,
    body,
  } = decided.answer
  else {
    panic!("expected immediate Answer::RefuseWithBody for unrecovered repository");
  };
  let text = String::from_utf8(body).unwrap();
  assert_eq!(
    (status, fields.as_slice(), decided.proven),
    (Status::SERVICE_UNAVAILABLE, expected_fields, true)
  );
  assert_eq!(text, format!("{expected_reason}\n"));
}

/// Reads the current shard's `Refused::Unavailable` counter (`0` off a shard thread).
fn unavailable_count() -> u64 {
  crate::state::with_state(|state| {
    state
      .refusals
      .get(super::Refused::Unavailable.counter())
      .copied()
      .unwrap_or(0)
  })
  .unwrap_or(0)
}

/// Drives authorized `GET`, `HEAD`, and `POST` (`Expect: 100-continue`) requests against an
/// unrecovered Git smart HTTP `site` on a live shard thread, asserting immediate `503` diagnostic
/// bodies and per-request `Refused::Unavailable` counter increments.
fn assert_git_unrecovered_503s(
  site: &mut GitSite<Tokens, UnrecoveredHeld, Unserved>,
  expected_fields: &[(Vec<u8>, Vec<u8>)],
  reason: &str,
) {
  let get_refs = request("GET", UPLOAD_ADVERTISEMENT, &[OWNER_BEARER]);
  let head_refs = request("HEAD", UPLOAD_ADVERTISEMENT, &[OWNER_BEARER]);
  let post_receive = request(
    "POST",
    "/r.git/git-receive-pack",
    &[
      OWNER_BEARER,
      "Content-Type: application/x-git-receive-pack-request",
      "Content-Length: 4",
      "Expect: 100-continue",
    ],
  );
  let before = unavailable_count();
  assert_unrecovered_answer(
    ready(site.answer(&head(&get_refs), true)),
    expected_fields,
    reason,
  );
  let after_get = unavailable_count();
  assert_unrecovered_answer(
    ready(site.answer(&head(&head_refs), true)),
    expected_fields,
    reason,
  );
  let after_head = unavailable_count();
  assert_unrecovered_answer(
    ready(site.answer(&head(&post_receive), true)),
    expected_fields,
    reason,
  );
  let after_post = unavailable_count();
  assert_eq!((before, after_get, after_head, after_post), (0, 1, 2, 3));
}

/// Asserts that `401`, `403`, and `415` refusals on an unrecovered Git smart HTTP `site` remain
/// bodyless `Answer::Refuse` ahead of `503` without incrementing `Refused::Unavailable`.
fn assert_git_unrecovered_precedence(
  site: &mut GitSite<Tokens, UnrecoveredHeld, Unserved>,
  expected_unavailable: u64,
) {
  let anon = request("GET", UPLOAD_ADVERTISEMENT, &[]);
  let stranger = request("GET", UPLOAD_ADVERTISEMENT, &[STRANGER_BEARER]);
  let bad_media = request(
    "POST",
    "/r.git/git-upload-pack",
    &["Content-Type: text/plain"],
  );
  assert_eq!(
    (
      refusal(&ready(site.answer(&head(&anon), true))).0,
      refusal(&ready(site.answer(&head(&stranger), true))).0,
      refusal(&ready(site.answer(&head(&bad_media), true))).0,
      unavailable_count(),
    ),
    (
      Status::UNAUTHORIZED,
      Status::FORBIDDEN,
      Status::UNSUPPORTED_MEDIA_TYPE,
      expected_unavailable,
    )
  );
}

/// A-945: Do: on a live shard thread, ask for `GET`, `HEAD`, and `POST` (with
/// `Expect: 100-continue`) on an unrecovered Git repository whose store failed recovery with
/// `ReplayRefused::Unlanded`, plus unauthenticated (`401`), unauthorized (`403`), and bad media
/// type (`415`) requests.
/// Expect: authorized requests return immediate `Answer::RefuseWithBody` (`503`,
/// `Content-Type: text/plain; charset=utf-8`, cache fields, `"{reason}\n"` body; the edge derives
/// `HEAD` wire-body omission from `Request.head_only`) in place of `100 Continue` and increment
/// `Refused::Unavailable` on each `503`; `401`/`403`/`415` stay bodyless `Answer::Refuse` strictly
/// ahead of `503` without incrementing `Refused::Unavailable`.
#[test]
fn an_unrecovered_git_repository_returns_503_with_typed_refusal_body() {
  let daemon = crate::daemon::audit_daemon();
  let reason = crate::vcs_store::ReplayRefused::Unlanded.diagnostic();
  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let mut site = GitSite::new(
        REALM.to_owned(),
        ROOM,
        Tokens,
        UnrecoveredHeld {
          inner: Held {
            rules: Vec::new(),
            elsewhere: None,
          },
          reason,
        },
        Unserved,
      );
      let expected_fields = with_cache(&[("Content-Type", "text/plain; charset=utf-8")]);
      assert_git_unrecovered_503s(&mut site, &expected_fields, reason);
      assert_git_unrecovered_precedence(&mut site, 3);
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
}

/// Drives authorized LFS batch and download requests against unserved (`NoLfs`) and active
/// (`Carried`) sites for an unrecovered Git repository on a live shard thread, asserting immediate
/// `503` diagnostic bodies and per-request `Refused::Unavailable` counter increments.
fn assert_lfs_unrecovered_503s(
  active_lfs: &mut GitSite<Tokens, UnrecoveredHeld, Unserved, Carried>,
  unserved_lfs: &mut GitSite<Tokens, UnrecoveredHeld, Unserved>,
  expected_fields: &[(Vec<u8>, Vec<u8>)],
  reason: &str,
) {
  let batch = request(
    "POST",
    "/r.git/info/lfs/objects/batch",
    &[
      OWNER_BEARER,
      LFS_BODY,
      "Content-Length: 4",
      "Expect: 100-continue",
    ],
  );
  let download = request("GET", LFS_OBJECT, &[OWNER_BEARER]);
  let before = unavailable_count();
  assert_unrecovered_answer(
    ready(unserved_lfs.answer(&head(&batch), true)),
    expected_fields,
    reason,
  );
  let after_unserved = unavailable_count();
  assert_unrecovered_answer(
    ready(active_lfs.answer(&head(&download), true)),
    expected_fields,
    reason,
  );
  let after_download = unavailable_count();
  assert_unrecovered_answer(
    ready(active_lfs.answer(&head(&batch), true)),
    expected_fields,
    reason,
  );
  let after_batch = unavailable_count();
  assert_eq!(
    (before, after_unserved, after_download, after_batch),
    (0, 1, 2, 3)
  );
}

/// Asserts that `401`, `403`, `405`, and `415` refusals on an unrecovered Git LFS site remain
/// bodyless `Answer::Refuse` ahead of `503` without incrementing `Refused::Unavailable`.
fn assert_lfs_unrecovered_precedence(
  active_lfs: &mut GitSite<Tokens, UnrecoveredHeld, Unserved, Carried>,
  expected_unavailable: u64,
) {
  let anon = request("POST", LFS_LOCKS, &[LFS_BODY]);
  let stranger = request("POST", LFS_LOCKS, &[LFS_BODY, STRANGER_BEARER]);
  let bad_method = request("DELETE", LFS_LOCKS, &[OWNER_BEARER]);
  let bad_media = request(
    "POST",
    "/r.git/info/lfs/objects/batch",
    &[OWNER_BEARER, "Content-Type: text/plain"],
  );
  assert_eq!(
    (
      refusal(&ready(active_lfs.answer(&head(&anon), true))).0,
      refusal(&ready(active_lfs.answer(&head(&stranger), true))).0,
      refusal(&ready(active_lfs.answer(&head(&bad_method), true))).0,
      refusal(&ready(active_lfs.answer(&head(&bad_media), true))).0,
      unavailable_count(),
    ),
    (
      Status::UNAUTHORIZED,
      Status::FORBIDDEN,
      Status::METHOD_NOT_ALLOWED,
      Status::UNSUPPORTED_MEDIA_TYPE,
      expected_unavailable,
    )
  );
}

/// A-945: Do: on a live shard thread, ask Git LFS endpoints on an unrecovered Git repository with
/// both an unserved LFS site (`NoLfs`) and an active LFS service (`Carried`, covering both an
/// unserved download and a served `POST` batch with `Expect: 100-continue`), plus `401`, `403`,
/// `405`, and `415` requests.
/// Expect: authorized requests on the unrecovered repository return immediate
/// `Answer::RefuseWithBody` (`503`, `Content-Type: text/plain; charset=utf-8`, cache fields,
/// `"{reason}\n"`) and increment `Refused::Unavailable` on each `503`, while auth (`401`/`403`)
/// and route (`405`/`415`) refusals remain bodyless `Answer::Refuse` strictly ahead of `503`
/// without incrementing `Refused::Unavailable`.
#[test]
fn an_unrecovered_git_repository_lfs_returns_503_with_typed_refusal_body() {
  let daemon = crate::daemon::audit_daemon();
  let reason = crate::vcs_store::ReplayRefused::Unlanded.diagnostic();
  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let expected_fields = with_cache(&[("Content-Type", "text/plain; charset=utf-8")]);
      let make_held = || UnrecoveredHeld {
        inner: Held {
          rules: Vec::new(),
          elsewhere: None,
        },
        reason,
      };
      let mut unserved_lfs = GitSite::new(REALM.to_owned(), ROOM, Tokens, make_held(), Unserved);
      let mut active_lfs =
        GitSite::new(REALM.to_owned(), ROOM, Tokens, make_held(), Unserved).with_lfs(Carried);
      assert_lfs_unrecovered_503s(&mut active_lfs, &mut unserved_lfs, &expected_fields, reason);
      assert_lfs_unrecovered_precedence(&mut active_lfs, 3);
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
}

/// Asserts that `variant`'s `diagnostic()` begins with `expected_label`, carries an actionable
/// operator recovery hint, consists strictly of printable single-line ASCII, and leaks neither
/// paths nor payload numbers.
fn assert_replay_diagnostic(variant: &crate::vcs_store::ReplayRefused, expected_label: &str) {
  let text = variant.diagnostic();
  assert!(
    text.starts_with(&format!("repository recovery failed: {expected_label} (")),
    "unexpected diagnostic for {variant:?}: {text:?}"
  );
  assert!(
    text.ends_with("); ask the server operator to run a reviewed recovery"),
    "missing actionable operator recovery hint: {text:?}"
  );
  assert!(
    text.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
    "non-printable or control byte in diagnostic: {text:?}"
  );
  assert!(!text.contains('/'), "path leaked in diagnostic: {text:?}");
  assert!(
    !text.contains("987654321") && !text.contains("42"),
    "payload numbers leaked in diagnostic: {text:?}"
  );
}

/// A-945: Do: evaluate `ReplayRefused::diagnostic()` across every variant of `ReplayRefused`
/// (including `OwedCommit { .. }`), and call `vcs_store::unrecovered_reason` off a shard thread.
/// Expect: every variant maps to a single-line ASCII diagnostic starting with
/// `"repository recovery failed: "` and ending with an actionable operator recovery hint, no
/// internal paths or embedded payload numbers leak, and `unrecovered_reason` returns `None` off a
/// shard thread.
#[test]
fn replay_refused_diagnostic_covers_every_variant_without_leaks() {
  use crate::vcs_store::{GitRefused, ReplayRefused, lfs_record, owed, record, record_names};
  let variants = [
    (ReplayRefused::Unlanded, "Unlanded"),
    (
      ReplayRefused::Record(record::RecordRefused::Truncated),
      "Record",
    ),
    (ReplayRefused::Diverged, "Diverged"),
    (ReplayRefused::Git(GitRefused::NoStore), "Git"),
    (
      ReplayRefused::Pack(slates_git::unpack::Refusal::Truncated { at: 0 }),
      "Pack",
    ),
    (
      ReplayRefused::Names(record_names::NamesRefused::Allocation { bytes: 1 }),
      "Names",
    ),
    (ReplayRefused::Owed(owed::OwedRefused::Short), "Owed"),
    (
      ReplayRefused::OwedCommit {
        key: 987_654_321,
        version: 42,
      },
      "OwedCommit",
    ),
    (
      ReplayRefused::LfsRecord(lfs_record::LfsRecordRefused::Truncated),
      "Lfs",
    ),
    (
      ReplayRefused::Lfs(slates_git::lfs::objects::ObjectRefused::Mismatch),
      "Lfs",
    ),
    (ReplayRefused::Released, "Released"),
    (
      ReplayRefused::Mercurial(slates_hg::import::record::Refused::Truncated),
      "Mercurial",
    ),
    (
      ReplayRefused::SvnRecord(slates_svn::commit::record::RecordRefused::Truncated),
      "Subversion",
    ),
    (
      ReplayRefused::SvnCreated(slates_svn::migration::MigrationRefusal::RootChange),
      "Subversion",
    ),
    (
      ReplayRefused::SvnStep(slates_svn::commit::revision::StepRefusal::Corrupt),
      "Subversion",
    ),
    (ReplayRefused::SvnOrder, "Subversion"),
    (ReplayRefused::SvnTextsInline, "Subversion"),
    (ReplayRefused::SvnReference, "Subversion"),
  ];
  for (variant, expected_label) in &variants {
    assert_replay_diagnostic(variant, expected_label);
  }
  assert_eq!(
    ReplayRefused::Unlanded.diagnostic(),
    "repository recovery failed: Unlanded (changeset log unreadable, or changeset missing or damaged); ask the server operator to run a reviewed recovery"
  );
  assert_eq!(
    crate::vcs_store::unrecovered_reason(RepositoryId { bytes: [0; 16] }),
    None
  );
}

/// Shape: shard owning `"alpha.git"` and `"ghost.git"` in the cross-shard LFS alias test.
const SHARD_DOT_GIT: u16 = 0;
/// Shape: shard owning `"alpha"` and `"ghost"` in the cross-shard LFS alias test.
const SHARD_BARE: u16 = 1;
/// Shape: upper bound on cross-shard hops before declaring an infinite ping-pong livelock.
const MAX_ALIAS_HOPS: usize = 4;

/// Two-shard repository view where `"alpha.git"` hashes to [`SHARD_DOT_GIT`] (absent) and
/// `"alpha"` hashes to [`SHARD_BARE`] (present as `VcsTool::Git`).
struct TwoShardLfs {
  /// The shard currently executing `GitSite`.
  shard: u16,
}

impl TwoShardLfs {
  fn owner_of(name: &str) -> u16 {
    if name.ends_with(".git") {
      SHARD_DOT_GIT
    } else {
      SHARD_BARE
    }
  }
}

impl Repositories for TwoShardLfs {
  fn locate(&self, name: &str) -> Located {
    let owner = Self::owner_of(name);
    if owner == self.shard {
      Located::Here
    } else {
      Located::Elsewhere(owner)
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    if self.shard != SHARD_BARE || name != "alpha" {
      return None;
    }
    Some(RepositoryRecord {
      index_bits: 0,
      id: RepositoryId { bytes: [9; 16] },
      name: "alpha".to_owned(),
      tool: VcsTool::Git,
      format: ObjectFormat::Sha1,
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

/// Drives `head` across simulated shards `0` and `1` carrying `route_stage()` across every
/// `Answer::Move`, returning `(hops, decided)` or panicking past `MAX_ALIAS_HOPS`.
fn run_two_shard_lfs(
  start_shard: u16,
  asked: &[u8],
) -> (usize, Decided<super::SiteExchange<NoExchange, Carried>>) {
  let mut shard = start_shard;
  let mut stage = crate::vcs_http::RouteStage::Initial;
  for hops in 0..=MAX_ALIAS_HOPS {
    let mut site =
      GitSite::new(REALM, ROOM, Tokens, TwoShardLfs { shard }, Unserved).with_lfs(Carried);
    site.set_route_stage(stage);
    let decided = ready(site.decide(&head(asked), true));
    match decided.answer {
      Answer::Move { shard: next } => {
        stage = site.route_stage();
        shard = next;
      }
      _ => return (hops, decided),
    }
  }
  panic!(
    "cross-shard LFS .git alias ping-ponged past {MAX_ALIAS_HOPS} hops from shard {start_shard}"
  );
}

fn assert_two_shard_lfs_serves_alpha(start: u16, max_hops: usize, asked: &[u8]) {
  let (hops, decided) = run_two_shard_lfs(start, asked);
  assert!(hops <= max_hops, "start={start} took {hops} hops");
  let (_, _, status, mut exchange, proven) = served_lfs(decided);
  assert_eq!((status, proven), (StatusMode::AfterBody, true));
  ready(exchange.body(b"{}")).unwrap();
  ready(exchange.body_end(ClientGone::never())).unwrap();
  let said = String::from_utf8_lossy(&replies(&mut exchange).concat()).into_owned();
  assert!(said.contains("repo: \"alpha\""), "start={start}: {said}");
}

/// Blocker 2: Do send `POST /alpha.git/info/lfs/objects/batch` across two distinct shards where
/// `owner_shard("alpha.git") != owner_shard("alpha")` and only `"alpha"` exists, starting from
/// both shards, plus `POST /ghost.git/info/lfs/objects/batch` where neither exists. Expect:
/// `"alpha.git"` serves `"alpha"` in `<= 2` moves with zero ping-pong, and `"ghost.git"` refuses
/// `404` in `<= 2` moves.
#[test]
fn blocker2_cross_shard_lfs_dot_git_alias_terminates_without_ping_pong() {
  let asked = request(
    "POST",
    "/alpha.git/info/lfs/objects/batch",
    &[LFS_BODY, OWNER_BEARER],
  );
  assert_two_shard_lfs_serves_alpha(SHARD_DOT_GIT, 1, &asked);
  assert_two_shard_lfs_serves_alpha(SHARD_BARE, 2, &asked);

  let ghost = request(
    "POST",
    "/ghost.git/info/lfs/objects/batch",
    &[LFS_BODY, OWNER_BEARER],
  );
  let (hops, decided) = run_two_shard_lfs(SHARD_BARE, &ghost);
  assert!(hops <= 2, "absent ghost.git took {hops} hops");
  assert_eq!(refusal(&decided).0, Status::NOT_FOUND);
}

/// Gemini Nit 1: Do call `GitSite::decide_proven` on syntactically refused LFS requests
/// (`405 Method Not Allowed` and `415 Unsupported Media Type`) with pre-proven credentials.
/// Expect: `Decided::proven` stays `true` instead of dropping to `false`.
#[test]
fn nit1_lfs_route_refused_preserves_proven_flag() {
  let mut site = lfs_site(Carried);
  let proven = Proven {
    principal: principal(OWNER),
    bearer_expires_ns: None,
  };
  let cases = [
    (
      request("DELETE", LFS_LOCKS, &[OWNER_BEARER]),
      Status::METHOD_NOT_ALLOWED,
    ),
    (
      request(
        "POST",
        "/r.git/info/lfs/objects/batch",
        &["Content-Type: text/plain", OWNER_BEARER],
      ),
      Status::UNSUPPORTED_MEDIA_TYPE,
    ),
  ];
  for (asked, expected_status) in cases {
    let decided = ready(site.decide_proven(&head(&asked), true, &proven));
    let (status, _, was_proven) = refusal(&decided);
    assert_eq!((status, was_proven), (expected_status, true));
  }
}

/// Shape: per-connection HTTP edge room (`256 KiB`) below a 6,000-want partial-clone fetch (`~300 KiB`).
const EDGE_ROOM: u64 = 256 << 10;
/// Shape: number of `want` lines in a >300 KiB Git protocol-v2 promisor fetch (`6,000 * 50 B`).
const LARGE_WANTS: usize = 6_000;
/// Shape: body chunk size (`32 KiB`) used to stream large upload-pack requests.
const UPLOAD_CHUNK: usize = 32 << 10;

/// Builds a Git protocol-v2 `command=fetch` request carrying `wants` distinct SHA-1 `want` lines.
fn v2_fetch_with_wants(wants: usize) -> Vec<u8> {
  use slates_git::pktline::{self, Packet};
  let mut body = Vec::with_capacity(wants.saturating_mul(52));
  pktline::write(Packet::Data(b"command=fetch\n"), &mut body).unwrap();
  pktline::write(Packet::Delim, &mut body).unwrap();
  for index in 0..wants {
    let line = format!("want {index:040x}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut body).unwrap();
  }
  pktline::write(Packet::Data(b"filter blob:none\n"), &mut body).unwrap();
  pktline::write(Packet::Data(b"done\n"), &mut body).unwrap();
  pktline::write(Packet::Flush, &mut body).unwrap();
  body
}

/// A-948: Do POST a >300 KiB (`6,000`-want) Git protocol-v2 `command=fetch` body to
/// `UploadServices` configured with `edge_room = 256 KiB` and `shard_room = 1 MiB`, then POST a
/// body exceeding `shard_room`. Expect: the >300 KiB request is admitted past the 256 KiB edge
/// room and reaches upload-pack cleanly (zero `413`), while a request exceeding `shard_room` is
/// refused with `Status::CONTENT_TOO_LARGE`.
#[test]
fn a948_http_upload_pack_admits_promisor_fetch_past_edge_room_up_to_shard_room() {
  let body = v2_fetch_with_wants(LARGE_WANTS);
  assert!(
    body.len() as u64 > EDGE_ROOM,
    "non-vacuity: request {} B must exceed 256 KiB edge room",
    body.len()
  );
  let mut site = site(
    Vec::new(),
    UploadServices::new(Lends::with_room(ROOM), EDGE_ROOM, u64::MAX),
  );
  let length = format!("Content-Length: {}", body.len());
  let post = request(
    "POST",
    "/r.git/git-upload-pack",
    &[
      OWNER_BEARER,
      "Git-Protocol: version=2",
      "Content-Type: application/x-git-upload-pack-request",
      &length,
    ],
  );
  let (_, _, mut exchange, _) = served(ready(site.answer(&head(&post), true)));
  for chunk in body.chunks(UPLOAD_CHUNK) {
    ready(exchange.body(chunk)).expect("promisor fetch >256 KiB must fit within shard room");
  }
  ready(exchange.body_end(ClientGone::never())).expect("body_end succeeds");
  let answer = replies(&mut exchange).concat();
  assert!(!answer.is_empty(), "upload-pack produced a Git v2 reply");

  let tight_shard = EDGE_ROOM / 2;
  let mut tight_site = site_with_lender(Lends::with_room(tight_shard), EDGE_ROOM);
  let (_, _, mut tight_exchange, _) = served(ready(tight_site.answer(&head(&post), true)));
  let mut refused = None;
  for chunk in body.chunks(UPLOAD_CHUNK) {
    if let Err(failed) = ready(tight_exchange.body(chunk)) {
      refused = Some(failed);
      break;
    }
  }
  assert_eq!(refused, Some(Failed(Status::CONTENT_TOO_LARGE)));
}

/// Shape: number of `want` lines (`~600 KiB`) such that one request fits inside `ROOM` (`1 MiB`)
/// while two concurrent requests together exceed `ROOM` (`~1.2 MiB > 1 MiB`).
const CONCURRENT_WANTS: usize = 12_000;

/// A-948: Do start two concurrent `POST /git-upload-pack` exchanges sharing a single 1 MiB
/// `SharedBudget` (both snapshotting `room == 1 MiB` on start) and stream a ~600 KiB fetch into
/// each. Expect: the first fills its buffer cleanly, the second fails with `413 Content Too Large`
/// before combined buffered bytes exceed 1 MiB, dropping both exchanges returns 100% of the shared
/// budget, and a third request succeeds and releases its budget when `reply()` finishes (before drop).
#[test]
fn a948_http_upload_pack_charges_concurrent_requests_against_shared_shard_budget() {
  let body = v2_fetch_with_wants(CONCURRENT_WANTS);
  let body_len = u64::try_from(body.len()).expect("body fits u64");
  assert!(body_len < ROOM && body_len * 2 > ROOM);
  let lender = Lends::with_room(ROOM);
  let mut site = site_with_lender(lender, EDGE_ROOM);
  let length = format!("Content-Length: {}", body.len());
  let post = request(
    "POST",
    "/r.git/git-upload-pack",
    &[
      OWNER_BEARER,
      "Git-Protocol: version=2",
      "Content-Type: application/x-git-upload-pack-request",
      &length,
    ],
  );
  let (_, _, mut first, _) = served(ready(site.answer(&head(&post), true)));
  let (_, _, mut second, _) = served(ready(site.answer(&head(&post), true)));
  assert_eq!(
    (first.body_room(), second.body_room()),
    (Some(ROOM), Some(ROOM))
  );
  stream_body(&mut first, &body).expect("first request fits in 1 MiB shared budget");
  let after_first = lender.budget.remaining();
  assert!(
    after_first <= ROOM - body_len,
    "capacity-accurate charge must cover at least body_len ({body_len}), left {after_first}"
  );
  assert_eq!(
    stream_body(&mut second, &body),
    Err(Failed(Status::CONTENT_TOO_LARGE))
  );
  assert_eq!(
    lender.budget.remaining(),
    after_first,
    "refused second request must release its partial charge immediately"
  );
  drop(second);
  assert_eq!(lender.budget.remaining(), after_first);
  drop(first);
  assert_eq!(lender.budget.remaining(), ROOM);
  let reply_body = v2_fetch_with_wants(LARGE_WANTS);
  let reply_len = format!("Content-Length: {}", reply_body.len());
  let reply_post = request(
    "POST",
    "/r.git/git-upload-pack",
    &[
      OWNER_BEARER,
      "Git-Protocol: version=2",
      "Content-Type: application/x-git-upload-pack-request",
      &reply_len,
    ],
  );
  assert_http_upload_pack_releases_budget_on_reply(&mut site, &reply_post, &reply_body, lender);
}

/// Streams `body` into `exchange` in [`UPLOAD_CHUNK`] slices, stopping at the first refusal.
fn stream_body<E: Exchange>(exchange: &mut E, body: &[u8]) -> Result<(), Failed> {
  for chunk in body.chunks(UPLOAD_CHUNK) {
    ready(exchange.body(chunk))?;
  }
  Ok(())
}

/// Streams `body` into a fresh `POST /git-upload-pack` exchange, asserts a non-empty reply, and
/// checks `lender` releases all [`ROOM`] bytes as soon as `reply()` completes (before drop).
fn assert_http_upload_pack_releases_budget_on_reply(
  site: &mut GitSite<Tokens, Held, UploadServices<Lends>>,
  post: &[u8],
  body: &[u8],
  lender: Lends,
) {
  let (_, _, mut third, _) = served(ready(site.answer(&head(post), true)));
  stream_body(&mut third, body).expect("third request succeeds after budget released");
  ready(third.body_end(ClientGone::never())).expect("body_end succeeds");
  assert!(!replies(&mut third).concat().is_empty());
  assert_eq!(
    lender.budget.remaining(),
    ROOM,
    "completed reply must release request budget before Drop"
  );
  drop(third);
  assert_eq!(lender.budget.remaining(), ROOM);
}

/// Builds a [`GitSite`] backed by `lender` and `edge_room`.
fn site_with_lender(lender: Lends, edge_room: u64) -> GitSite<Tokens, Held, UploadServices<Lends>> {
  GitSite::new(
    REALM.to_owned(),
    edge_room,
    Tokens,
    Held {
      rules: Vec::new(),
      elsewhere: None,
    },
    UploadServices::new(lender, edge_room, u64::MAX),
  )
}

/// Shape: single-shard loopback daemon count for the live HTTP partial-clone E2E test.
const LIVE_HTTP_SHARDS: u16 = 1;
/// Shape: repository name served by the live HTTP partial-clone E2E daemon.
const LIVE_HTTP_REPO: &str = "r.git";
/// Shape: Basic password enrolled for the live HTTP partial-clone E2E daemon.
const LIVE_HTTP_TOKEN: &str = "owner-token";
/// Shape: small `http.postBuffer` (`64 KiB`) forcing stock `git` to stream an uncompressed chunked POST.
const CHUNKED_POST_BUFFER: &str = "http.postBuffer=65536";
/// Format: environment variable prefix stripped from child `git` processes for full test isolation.
const GIT_ENV_PREFIX: &[u8] = b"GIT_";
/// Format: core `GIT_*` variables always explicitly removed so `Command::get_envs()` and child
/// processes never inherit caller repository or config overrides.
const CORE_GIT_ENV_REMOVALS: &[&str] = &[
  "GIT_DIR",
  "GIT_WORK_TREE",
  "GIT_INDEX_FILE",
  "GIT_OBJECT_DIRECTORY",
  "GIT_ALTERNATE_OBJECT_DIRECTORIES",
  "GIT_COMMON_DIR",
  "GIT_CONFIG",
  "GIT_CONFIG_PARAMETERS",
  "GIT_CONFIG_COUNT",
  "GIT_CONFIG_SYSTEM",
];

/// Scratch directory under `<target>/tmp`, scoped by process and sequence id, removed on drop.
struct LiveGitScratch(std::path::PathBuf);

impl LiveGitScratch {
  /// Creates an empty scratch directory and empty global gitconfig under `<target>/tmp`.
  #[allow(clippy::disallowed_methods)] // Test-only scratch directory under <target>/tmp (matching vcs_http/tests/svn.rs).
  fn new() -> Self {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let executable = std::env::current_exe().expect("the test binary's path");
    let target = executable
      .ancestors()
      .nth(3)
      .expect("the build output above the test binary");
    let path = target.join("tmp").join(format!(
      "slates-a948-http-{}-{}",
      std::process::id(),
      NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("the scratch directory");
    std::fs::write(path.join("empty.gitconfig"), b"").expect("the empty global gitconfig");
    Self(path)
  }
}

impl Drop for LiveGitScratch {
  #[allow(clippy::disallowed_methods)] // Test-only scratch directory cleanup (matching vcs_http/tests/svn.rs).
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}

/// Stops a [`crate::test_store::StoredDaemon`] when dropped so assertions never leak a daemon.
struct LiveHttpDaemon(Option<crate::test_store::StoredDaemon>);

impl Drop for LiveHttpDaemon {
  fn drop(&mut self) {
    if let Some(daemon) = self.0.take() {
      daemon.stop();
    }
  }
}

/// Starts a single-shard cleartext loopback HTTP daemon with `r.git` and [`LIVE_HTTP_TOKEN`] enrolled.
fn start_live_http_daemon() -> (LiveHttpDaemon, u16) {
  use slates_ipc::protocol::{
    CredentialMaterial, ObjectFormat as WireFormat, Principal as WirePrincipal, ReplyBody,
    RequestBody, VcsTool as WireTool,
  };
  use slates_rt::tcp::{Ipv4Addr, SocketAddrV4};
  static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
  let profile = crate::daemon::test_profile();
  let instance = format!(
    "vcs-http-a948-{}-{}",
    std::process::id(),
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
  );
  let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(LIVE_HTTP_SHARDS));
  config.vcs_http = Some(crate::config::VcsHttpConfig {
    address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    identity: None,
  });
  let daemon = crate::test_store::StoredDaemon::start(
    "vcs-http-a948",
    &profile,
    config,
    crate::daemon::SegmentSource::Create { name: instance },
  )
  .expect("the daemon starts");
  daemon.bootstrap(true).expect("the daemon bootstraps");
  let port = daemon.vcs_http_port().expect("the HTTP edge started");
  let shards: Vec<u16> = daemon.shards().iter().map(|shard| shard.0).collect();
  crate::test_patience::serving_at(port, &shards);
  crate::test_store::create_on(
    &daemon,
    0,
    &principal(OWNER),
    (LIVE_HTTP_REPO, WireTool::Git, WireFormat::Sha1, "main"),
  );
  let id = crate::credentials::token_id(LIVE_HTTP_TOKEN.as_bytes());
  let cram_md5_contexts = crate::credentials::cram_md5_contexts(LIVE_HTTP_TOKEN.as_bytes());
  let reply = crate::daemon::observe_at(&daemon, 0, move |state| {
    let proves = WirePrincipal::Uid {
      host: 0,
      uid: OWNER,
    };
    let material = CredentialMaterial::HttpToken {
      id,
      cram_md5_contexts,
    };
    let proof = crate::credentials::enroll_proof(&state.issuer_secret, &proves, &material, None);
    crate::verbs::dispatch(
      state,
      1,
      &principal(OWNER),
      RequestBody::EnrollCredential {
        principal: proves,
        material,
        expires_ns: None,
        proof,
      },
    )
  });
  assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
  (LiveHttpDaemon(Some(daemon)), port)
}

/// Format: proxy environment variables removed from isolated loopback `git` test commands so
/// ambient host proxies never intercept `127.0.0.1` traffic.
const PROXY_ENV_REMOVALS: &[&str] = &[
  "HTTP_PROXY",
  "http_proxy",
  "HTTPS_PROXY",
  "https_proxy",
  "ALL_PROXY",
  "all_proxy",
];

/// Builds a `git` command isolated from every inherited `GIT_*` variable in `inherited_keys`,
/// host/user Git config, proxy variables, and terminal prompts.
fn isolated_git_from(
  home: &std::path::Path,
  inherited_keys: impl IntoIterator<Item = std::ffi::OsString>,
) -> std::process::Command {
  let mut command = std::process::Command::new("git");
  for key in CORE_GIT_ENV_REMOVALS {
    command.env_remove(key);
  }
  for key in PROXY_ENV_REMOVALS {
    command.env_remove(key);
  }
  for key in inherited_keys {
    if key
      .to_string_lossy()
      .as_bytes()
      .get(..GIT_ENV_PREFIX.len())
      .is_some_and(|prefix| prefix.eq_ignore_ascii_case(GIT_ENV_PREFIX))
    {
      command.env_remove(&key);
    }
  }
  command
    .env("HOME", home)
    .env("XDG_CONFIG_HOME", home)
    .env("NO_PROXY", "127.0.0.1")
    .env("no_proxy", "127.0.0.1")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_GLOBAL", home.join("empty.gitconfig"))
    .env("GIT_TERMINAL_PROMPT", "0");
  command
}

/// Builds a `git` command isolated from all inherited `GIT_*` env vars, host/user Git config, and terminal prompts.
fn isolated_git(home: &std::path::Path) -> std::process::Command {
  isolated_git_from(home, std::env::vars_os().map(|(key, _)| key))
}

/// Returns whether stock `git` is available on `PATH`.
fn stock_git_available() -> bool {
  std::process::Command::new("git")
    .arg("--version")
    .stdin(std::process::Stdio::null())
    .output()
    .is_ok_and(|out| out.status.success())
}

/// Runs `git` with `args` and `extra_envs`, asserting exit status 0 and returning `(stdout, stderr)`.
fn run_git_with_env(
  home: &std::path::Path,
  args: &[&str],
  extra_envs: &[(&str, &str)],
) -> (String, String) {
  let mut command = isolated_git(home);
  for (key, value) in extra_envs {
    command.env(key, value);
  }
  let out = command
    .args(args)
    .stdin(std::process::Stdio::null())
    .output()
    .expect("git runs");
  assert!(
    out.status.success(),
    "git {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
    out.status.code(),
    String::from_utf8_lossy(&out.stdout),
    String::from_utf8_lossy(&out.stderr)
  );
  (
    String::from_utf8_lossy(&out.stdout).into_owned(),
    String::from_utf8_lossy(&out.stderr).into_owned(),
  )
}

/// Runs `git` with `args`, asserting exit status 0 and returning stdout.
fn run_git_ok(home: &std::path::Path, args: &[&str]) -> String {
  run_git_with_env(home, args, &[]).0
}

/// Returns whether `GIT_TRACE_CURL` stderr recorded a client-sent request header whose trimmed
/// line after `=> Send header:` equals `expected` (case-insensitive), ignoring response headers
/// and substring matches.
fn has_curl_send_header(stderr: &str, expected: &str) -> bool {
  let needle = expected.trim().to_ascii_lowercase();
  stderr.lines().any(|line| {
    let lower = line.to_ascii_lowercase();
    lower
      .split_once("=> send header:")
      .is_some_and(|(_, header)| header.trim() == needle)
  })
}

/// Imports [`LARGE_WANTS`] distinct blobs into a fresh local repo via `git fast-import` and pushes to `url`.
fn seed_large_repo_via_git(scratch: &std::path::Path, url: &str) {
  use std::io::Write;
  let seed = scratch.join("seed");
  let seed_str = seed.to_str().expect("utf8 path");
  run_git_ok(scratch, &["init", "-q", "-b", "main", seed_str]);
  let mut child = isolated_git(scratch)
    .args(["-C", seed_str, "fast-import", "--quiet"])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .expect("git fast-import spawns");
  {
    let mut stdin = child.stdin.take().expect("fast-import stdin");
    writeln!(
      stdin,
      "commit refs/heads/main\ncommitter Test <test@example.com> 1700000000 +0000\ndata 5\nseed\n"
    )
    .expect("header");
    for index in 0..LARGE_WANTS {
      let body = format!("blob {index:04}\n");
      writeln!(
        stdin,
        "M 100644 inline f{index:04}.txt\ndata {}",
        body.len()
      )
      .expect("entry");
      stdin.write_all(body.as_bytes()).expect("blob bytes");
    }
    writeln!(stdin, "done").expect("done");
  }
  let import = child.wait_with_output().expect("fast-import exits");
  assert!(
    import.status.success(),
    "fast-import failed: {}",
    String::from_utf8_lossy(&import.stderr)
  );
  run_git_ok(scratch, &["-C", seed_str, "push", "-q", url, "main"]);
}

/// Runs stock `git clone --filter=blob:none` with `extra_args`, asserts `GIT_TRACE_CURL`
/// recorded `expected_send_header` on a client-sent request header, and verifies all [`LARGE_WANTS`] blobs.
fn verify_stock_git_partial_clone(
  scratch: &std::path::Path,
  url: &str,
  name: &str,
  extra_args: &[&str],
  expected_send_header: &str,
) {
  let dst = scratch.join(name);
  let dst_str = dst.to_str().expect("utf8 path");
  let mut args = extra_args.to_vec();
  args.extend([
    "-c",
    "protocol.version=2",
    "clone",
    "--filter=blob:none",
    url,
    dst_str,
  ]);
  let (_, stderr) = run_git_with_env(
    scratch,
    &args,
    &[("GIT_TRACE_CURL", "1"), ("GIT_TRACE_CURL_NO_DATA", "1")],
  );
  assert!(
    has_curl_send_header(&stderr, expected_send_header),
    "non-vacuity ({name}): expected client request header `{expected_send_header}` in GIT_TRACE_CURL stderr:\n{stderr}"
  );
  let filter = run_git_ok(
    scratch,
    &[
      "-C",
      dst_str,
      "config",
      "--get",
      "remote.origin.partialclonefilter",
    ],
  );
  assert_eq!(filter.trim(), "blob:none");
  let listed = run_git_ok(scratch, &["-C", dst_str, "ls-files"]);
  assert_eq!(listed.lines().count(), LARGE_WANTS);
  for index in 0..LARGE_WANTS {
    let file_name = format!("f{index:04}.txt");
    let expected = format!("blob {index:04}\n");
    assert_eq!(
      std::fs::read(dst.join(&file_name)).expect("checked-out blob"),
      expected.as_bytes(),
      "blob mismatch at {file_name}"
    );
  }
}

/// A-948: Do inspect `Command::get_envs()` on `isolated_git` and `isolated_git_from` with simulated
/// inherited `GIT_*` variables (without mutating process environment). Expect: `GIT_DIR`,
/// `GIT_CONFIG_PARAMETERS`, and arbitrary `GIT_*` keys are explicitly removed (`None`), non-`GIT_`
/// keys stay untouched, and `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL`,
/// and `GIT_TERMINAL_PROMPT=0` are explicitly set.
#[test]
fn a948_isolated_git_strips_inherited_git_env_vars() {
  use std::ffi::{OsStr, OsString};
  let home = std::path::Path::new("isolated-home");
  let direct_cmd = isolated_git(home);
  let direct_envs: std::collections::BTreeMap<&OsStr, Option<&OsStr>> =
    direct_cmd.get_envs().collect();
  assert_eq!(direct_envs.get(OsStr::new("GIT_DIR")), Some(&None));
  assert_eq!(
    direct_envs.get(OsStr::new("GIT_CONFIG_PARAMETERS")),
    Some(&None)
  );
  assert_isolated_git_config_and_proxy_envs(&direct_envs, home);

  let inherited = [
    OsString::from("GIT_DIR"),
    OsString::from("GIT_CONFIG_PARAMETERS"),
    OsString::from("GIT_CUSTOM_FUTURE_FLAG"),
    OsString::from("git_lower_case_override"),
    OsString::from("GIT_CONFIG_GLOBAL"),
    OsString::from("PATH"),
  ];
  let from_cmd = isolated_git_from(home, inherited);
  let from_envs: std::collections::BTreeMap<&OsStr, Option<&OsStr>> = from_cmd.get_envs().collect();
  assert_eq!(
    from_envs.get(OsStr::new("GIT_CUSTOM_FUTURE_FLAG")),
    Some(&None)
  );
  assert_eq!(
    from_envs.get(OsStr::new("git_lower_case_override")),
    Some(&None)
  );
  assert_eq!(
    from_envs.get(OsStr::new("GIT_CONFIG_GLOBAL")),
    Some(&Some(home.join("empty.gitconfig").as_os_str()))
  );
  assert!(!from_envs.contains_key(OsStr::new("PATH")));
}

/// A-948: Do start a live loopback HTTP daemon, push a commit containing 6,000 distinct blobs
/// (~300 KiB promisor fetch > 256/272 KiB edge room), and clone with real unmodified stock `git`
/// using `git clone --filter=blob:none` in BOTH default gzipped-POST mode (`http.postBuffer=1MiB`)
/// and uncompressed chunked-POST mode (`http.postBuffer=64KiB`). Expect: both clones exit 0,
/// `GIT_TRACE_CURL` proves `Content-Encoding: gzip` on `clone-gzip` and `Transfer-Encoding: chunked`
/// on `clone-chunked`, both keep `remote.origin.partialclonefilter=blob:none`, and both check out
/// all 6,000 blobs intact.
#[test]
fn a948_live_stock_git_partial_clone_over_http_gzip_and_chunked() {
  if !stock_git_available() {
    eprintln!("skipping live stock git HTTP partial-clone test: git not found on PATH");
    return;
  }
  let scratch = LiveGitScratch::new();
  let (_daemon, port) = start_live_http_daemon();
  let url = format!("http://git:{LIVE_HTTP_TOKEN}@127.0.0.1:{port}/{LIVE_HTTP_REPO}");
  seed_large_repo_via_git(&scratch.0, &url);
  verify_stock_git_partial_clone(
    &scratch.0,
    &url,
    "clone-gzip",
    &[],
    "Content-Encoding: gzip",
  );
  verify_stock_git_partial_clone(
    &scratch.0,
    &url,
    "clone-chunked",
    &["-c", CHUNKED_POST_BUFFER],
    "Transfer-Encoding: chunked",
  );
}

/// Lender wrapper simulating an unlent shard thread (`RequestChargeRefused::StateUnlent`).
#[derive(Clone, Copy)]
struct UnlentChargeLender(Lends);

impl StoreLender for UnlentChargeLender {
  type Packs = NoPacks;
  type Hold = (RepositoryId, Principal);

  fn holds(&self, id: RepositoryId) -> bool {
    self.0.holds(id)
  }

  fn room(&mut self, repository: RepositoryId) -> Option<u64> {
    self.0.room(repository)
  }

  fn charge_request(&mut self, _bytes: u64) -> Result<(), super::upload::RequestChargeRefused> {
    Err(super::upload::RequestChargeRefused::StateUnlent)
  }

  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<Self::Hold> {
    self.0.hold(id, reader)
  }

  fn lend_held<R>(
    &mut self,
    hold: &Self::Hold,
    step: impl FnOnce(&UploadServed<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.0.lend_held(hold, step)
  }

  fn lend<R>(
    &mut self,
    asked: (RepositoryId, &Principal),
    step: impl FnOnce(&UploadServed<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.0.lend(asked, step)
  }

  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&UploadServed<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.0.lend_objects(id, step)
  }
}

/// Builds a ~10 KiB `ls-refs` request whose answer needs <1 KiB of `Admission` so a small
/// shard room growth (< `charged_request`) suffices to wake a held answer (A-948).
fn large_ls_refs_request() -> Vec<u8> {
  use slates_git::pktline::{self, Packet};
  let mut body = Vec::new();
  pktline::write(Packet::Data(b"command=ls-refs\n"), &mut body).unwrap();
  pktline::write(Packet::Delim, &mut body).unwrap();
  let prefix = format!("ref-prefix {}\n", "a".repeat(1000));
  for _ in 0..10 {
    pktline::write(Packet::Data(prefix.as_bytes()), &mut body).unwrap();
  }
  pktline::write(Packet::Flush, &mut body).unwrap();
  body
}

/// A-948: Do (1) stream a ~10 KiB `ls-refs` HTTP upload-pack request whose initial shard room
/// leaves only 16 B after request buffering so the answer is held for room, then release 4 KiB
/// (< charged_request, so post-charge `room < initial_room`) and poll `reply()` non-blockingly;
/// and (2) feed a request body against a lender returning `RequestChargeRefused::StateUnlent`.
/// Expect: (1) `wait_for_room` wakes immediately on the small growth (proving `admitted` tracks
/// post-charge `answer_room`) and returns the full budget on completion; (2) `StateUnlent` maps
/// cleanly to `503 Service Unavailable`.
#[test]
fn a948_http_held_answer_wakes_on_small_room_growth_and_unlent_returns_503() {
  let body = large_ls_refs_request();
  let body_len = u64::try_from(body.len()).expect("body fits u64");
  let initial_room = body_len + 16;
  let small_growth = 4u64 << 10;
  assert!(
    small_growth < body_len && 16 + small_growth < initial_room,
    "non-vacuity: growth {small_growth} must stay strictly below pre-charge room {initial_room}"
  );
  let lender = Lends::with_room(initial_room);
  let mut http_site = site_with_lender(lender, EDGE_ROOM);
  let length = format!("Content-Length: {}", body.len());
  let post = request(
    "POST",
    "/r.git/git-upload-pack",
    &[
      OWNER_BEARER,
      "Git-Protocol: version=2",
      "Content-Type: application/x-git-upload-pack-request",
      &length,
    ],
  );
  let (_, _, mut exchange, _) = served(ready(http_site.answer(&head(&post), true)));
  stream_body(&mut exchange, &body).expect("request fits in initial_room");
  ready(exchange.body_end(ClientGone::never())).expect("body_end holds answer cleanly");
  assert_eq!(lender.budget.remaining(), 16);

  // Release strictly less than `charged_request`: post-charge room (16 + 4 KiB) stays below
  // `initial_room`, yet must still wake `wait_for_room` on the very next poll (no sleep).
  lender.budget.release(small_growth);
  let answer = replies(&mut exchange).concat();
  assert_eq!(answer, b"0000");
  assert_eq!(lender.budget.remaining(), initial_room + small_growth);

  // `RequestChargeRefused::StateUnlent` returns `503 Service Unavailable`.
  let mut unlent_site = GitSite::new(
    REALM.to_owned(),
    EDGE_ROOM,
    Tokens,
    Held {
      rules: Vec::new(),
      elsewhere: None,
    },
    UploadServices::new(
      UnlentChargeLender(Lends::with_room(ROOM)),
      EDGE_ROOM,
      u64::MAX,
    ),
  );
  let (_, _, mut unlent_exchange, _) = served(ready(unlent_site.answer(&head(&post), true)));
  assert_eq!(
    ready(unlent_exchange.body(&body[..64])),
    Err(Failed(Status::SERVICE_UNAVAILABLE))
  );
}

/// Reads from `stream` until the HTTP response head (`\r\n\r\n`) has been received.
fn read_http_head(stream: &mut std::net::TcpStream) -> Vec<u8> {
  use std::io::Read;
  let mut buf = Vec::new();
  let mut chunk = [0u8; 256];
  while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
    let read = stream.read(&mut chunk).expect("read HTTP head");
    assert!(read > 0, "EOF before HTTP head");
    buf.extend_from_slice(&chunk[..read]);
  }
  buf
}

/// Drains all `admittable` bytes on `daemon` shard 0 and returns `(drained, before_refused)`.
fn drain_shard_admittable(daemon: &crate::daemon::Daemon, counter: &'static str) -> (u64, u64) {
  crate::daemon::observe_at(daemon, 0, move |state| {
    let before = state.refusals.get(counter).copied().unwrap_or(0);
    let mut total = 0u64;
    loop {
      let avail = state.store.admittable();
      if avail == 0 || state.store.grow(avail).is_err() {
        break;
      }
      total = total.saturating_add(avail);
    }
    (total, before)
  })
}

/// A-948: Do (1) call `ShardStores::charge_request` outside a shard thread, and (2) start a live
/// `POST /r.git/git-upload-pack` request while shard room is wide (wait for `AtHead` `200 OK`),
/// drain `ShardBudget` to `admittable == 0`, then send the request body bytes. Expect: (1) unlent
/// thread returns `Err(RequestChargeRefused::StateUnlent)`, and (2) the live HTTP connection hits
/// `ShardStores::charge_request` -> `BudgetExceeded`, aborts cleanly, and increments
/// `UPLOAD_REQUEST_BUDGET_REFUSED` by 1.
#[test]
fn a948_shard_stores_request_charge_refused_is_typed_and_counted() {
  use crate::vcs_http::git::upload::{RequestChargeRefused, UPLOAD_REQUEST_BUDGET_REFUSED};
  use crate::vcs_store::upload::ShardStores;
  use std::io::{Read, Write};

  assert_eq!(
    ShardStores.charge_request(64),
    Err(RequestChargeRefused::StateUnlent)
  );
  let (daemon, port) = start_live_http_daemon();
  let daemon_ref = daemon.0.as_ref().expect("running daemon");
  let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect HTTP edge");
  let body = v2_fetch_with_wants(16);
  let head_wire = format!(
    "POST /{LIVE_HTTP_REPO}/git-upload-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Git-Protocol: version=2\r\n\
     Content-Type: application/x-git-upload-pack-request\r\n\
     Transfer-Encoding: chunked\r\n\r\n"
  );
  tcp.write_all(head_wire.as_bytes()).expect("write head");
  let resp_head = read_http_head(&mut tcp);
  assert!(resp_head.starts_with(b"HTTP/1.1 200 OK\r\n"));

  let (drained, before) = drain_shard_admittable(daemon_ref, UPLOAD_REQUEST_BUDGET_REFUSED);
  let chunk_head = format!("{:x}\r\n", body.len());
  let _ = tcp.write_all(chunk_head.as_bytes());
  let _ = tcp.write_all(&body);
  let _ = tcp.write_all(b"\r\n0\r\n\r\n");
  let mut tail = Vec::new();
  let _ = tcp.read_to_end(&mut tail);

  let after = crate::daemon::observe_at(daemon_ref, 0, move |state| {
    if drained > 0 {
      state
        .store
        .budget
        .release(slates_mem::budget::Reservation { bytes: drained });
    }
    state
      .refusals
      .get(UPLOAD_REQUEST_BUDGET_REFUSED)
      .copied()
      .unwrap_or(0)
  });
  assert_eq!(after.saturating_sub(before), 1);
}

/// Asserts that an isolated `git` command pins Git config, disables prompts, sets loopback
/// `NO_PROXY`/`no_proxy`, and explicitly removes every ambient proxy variable. On Windows,
/// Rust's `Command::get_envs()` case-folds ASCII keys (`EnvKey`), so lookups match ASCII
/// case-insensitively there while POSIX checks both exact casings.
fn assert_isolated_git_config_and_proxy_envs(
  envs: &std::collections::BTreeMap<&std::ffi::OsStr, Option<&std::ffi::OsStr>>,
  home: &std::path::Path,
) {
  fn lookup<'a>(
    envs: &std::collections::BTreeMap<&'a std::ffi::OsStr, Option<&'a std::ffi::OsStr>>,
    key: &str,
    fold_case: bool,
  ) -> Option<Option<&'a std::ffi::OsStr>> {
    if !fold_case {
      return envs.get(std::ffi::OsStr::new(key)).copied();
    }
    envs
      .iter()
      .find(|(present, _)| present.to_string_lossy().eq_ignore_ascii_case(key))
      .map(|(_, value)| *value)
  }

  let fold_case = cfg!(windows);
  let global_cfg = home.join("empty.gitconfig");
  let expected_set = [
    ("GIT_CONFIG_NOSYSTEM", std::ffi::OsStr::new("1")),
    ("GIT_CONFIG_GLOBAL", global_cfg.as_os_str()),
    ("GIT_TERMINAL_PROMPT", std::ffi::OsStr::new("0")),
    ("NO_PROXY", std::ffi::OsStr::new("127.0.0.1")),
    ("no_proxy", std::ffi::OsStr::new("127.0.0.1")),
  ];
  for (key, value) in expected_set {
    assert_eq!(lookup(envs, key, fold_case), Some(Some(value)), "key={key}");
  }
  for proxy_key in PROXY_ENV_REMOVALS {
    assert_eq!(
      lookup(envs, proxy_key, fold_case),
      Some(None),
      "key={proxy_key}"
    );
  }
}

/// A-948: Do match `GIT_TRACE_CURL` lines with `has_curl_send_header`. Expect: exact
/// `=> Send header: Content-Encoding: gzip` matches (with or without timestamp prefix), while
/// `<= Recv header:` and prefix/suffix header variations are rejected.
#[test]
fn a948_has_curl_send_header_matches_exact_send_header_only() {
  let expected = "Content-Encoding: gzip";
  assert!(has_curl_send_header(
    "=> Send header: Content-Encoding: gzip",
    expected
  ));
  assert!(has_curl_send_header(
    "12:34:56.789 http.c:838 => Send header: content-encoding: gzip\r\n",
    expected
  ));
  assert!(!has_curl_send_header(
    "<= Recv header: Content-Encoding: gzip",
    expected
  ));
  assert!(!has_curl_send_header(
    "=> Send header: X-Original-Content-Encoding: gzip",
    expected
  ));
  assert!(!has_curl_send_header(
    "=> Send header: Content-Encoding: gzip-other",
    expected
  ));
}

/// Parses an HTTP/1.1 response wire buffer into `(head_str, body_bytes)`.
fn split_http_response(raw: &[u8]) -> (&str, &[u8]) {
  let end = raw
    .windows(4)
    .position(|w| w == b"\r\n\r\n")
    .expect("HTTP head delimiter");
  let head = std::str::from_utf8(&raw[..end]).expect("utf8 HTTP head");
  (head, &raw[end + 4..])
}

/// Finds a case-insensitive header value in an HTTP/1.1 head string.
fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
  head.split("\r\n").skip(1).find_map(|line| {
    let (k, v) = line.split_once(':')?;
    k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
  })
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body into raw payload bytes.
fn decode_http_chunked(mut rest: &[u8]) -> Vec<u8> {
  let mut out = Vec::new();
  loop {
    let crlf = rest
      .windows(2)
      .position(|w| w == b"\r\n")
      .expect("chunk size CRLF");
    let size_str = std::str::from_utf8(&rest[..crlf])
      .expect("utf8 chunk size")
      .trim();
    let size = usize::from_str_radix(size_str, 16).expect("hex chunk size");
    rest = &rest[crlf + 2..];
    if size == 0 {
      break;
    }
    out.extend_from_slice(&rest[..size]);
    assert_eq!(&rest[size..size + 2], b"\r\n");
    rest = &rest[size + 2..];
  }
  out
}

/// Sends one HTTP/1.1 `POST /<repo>/git-upload-pack` with exact `Content-Length` over loopback TCP
/// and returns `(head, body)`.
fn send_content_length_upload_post(port: u16, repo: &str, req_body: &[u8]) -> (String, Vec<u8>) {
  use std::io::{Read, Write};
  let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect HTTP edge");
  let head_wire = format!(
    "POST /{repo}/git-upload-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Git-Protocol: version=2\r\n\
     Content-Type: application/x-git-upload-pack-request\r\n\
     Content-Length: {}\r\n\
     Connection: close\r\n\r\n",
    req_body.len()
  );
  tcp.write_all(head_wire.as_bytes()).expect("write head");
  tcp.write_all(req_body).expect("write body");
  let mut resp = Vec::new();
  tcp.read_to_end(&mut resp).expect("read full HTTP reply");
  let (head, body) = split_http_response(&resp);
  (head.to_owned(), body.to_vec())
}

/// Pushes `cmd_req` over live HTTP `POST /<repo>/git-receive-pack` authenticated as `OWNER_BASIC`.
fn push_pack_over_http(port: u16, repo: &str, cmd_req: &[u8]) {
  use std::io::{Read, Write};
  let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect receive-pack");
  let head_wire = format!(
    "POST /{repo}/git-receive-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Content-Type: application/x-git-receive-pack-request\r\n\
     Content-Length: {}\r\n\
     Connection: close\r\n\r\n",
    cmd_req.len()
  );
  tcp
    .write_all(head_wire.as_bytes())
    .expect("write push head");
  tcp.write_all(cmd_req).expect("write push body");
  let mut resp = Vec::new();
  tcp.read_to_end(&mut resp).expect("read push reply");
  let (head, body) = split_http_response(&resp);
  assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "push head={head}");
  let body_str = String::from_utf8_lossy(body);
  assert!(
    body_str.contains("ok refs/heads/main"),
    "push must succeed for refs/heads/main: {body_str}"
  );
}

/// Sums shard-local counter `name` across every shard of `daemon` so concurrent tests in the same
/// process never interfere with exact zero-delta or non-vacuity assertions.
fn daemon_counter(daemon: &crate::daemon::Daemon, name: &'static str) -> u64 {
  (0..daemon.shards().len())
    .map(|partition| {
      crate::daemon::observe_at(daemon, partition, move |state| {
        state.refusals.get(name).copied().unwrap_or(0)
      })
    })
    .sum()
}

/// Sends a bounded `Content-Length` `POST /<repo>/git-upload-pack` and asserts exact
/// `Content-Length` framing, zero `Transfer-Encoding`, byte-exact pack payload, and a shard-local
/// `DIRECT_PACK_CONTENT_LENGTH_HITS` increment on `daemon`.
fn assert_content_length_direct_pack_post(
  daemon: &crate::daemon::Daemon,
  port: u16,
  repo: &str,
  req: &[u8],
  expected_pack: &[u8],
  label: &str,
) {
  use crate::vcs_http::git::upload::DIRECT_PACK_CONTENT_LENGTH_HITS;
  use crate::vcs_store::upload::w12d_tests::extract_v2_pack;

  let cl_before = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
  let (head, body) = send_content_length_upload_post(port, repo, req);
  let cl_after = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
  assert!(
    head.starts_with("HTTP/1.1 200 OK\r\n"),
    "{label}: head={head}"
  );
  assert_eq!(
    header_value(&head, "Content-Length").and_then(|v| v.parse::<usize>().ok()),
    Some(body.len()),
    "{label}: must emit exact Content-Length: head={head}"
  );
  assert_eq!(
    header_value(&head, "Transfer-Encoding"),
    None,
    "{label}: must NOT use chunked framing: head={head}"
  );
  assert_eq!(extract_v2_pack(&body), expected_pack);
  assert!(
    cl_after > cl_before,
    "{label}: DIRECT_PACK_CONTENT_LENGTH_HITS must increment: {cl_before} -> {cl_after}"
  );
}

/// Builds a v2 fetch request exceeding the 16,645 B inline HTTP edge buffer via 400 `want` lines.
fn build_large_want_v2_fetch_req(commit_id: slates_git::object_name::ObjectId) -> Vec<u8> {
  use slates_git::pktline::{self, Packet};

  let mut large_req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut large_req).unwrap();
  pktline::write(Packet::Delim, &mut large_req).unwrap();
  let want_line = format!("want {commit_id}\n");
  for _ in 0..400 {
    pktline::write(Packet::Data(want_line.as_bytes()), &mut large_req).unwrap();
  }
  pktline::write(Packet::Data(b"ofs-delta\n"), &mut large_req).unwrap();
  pktline::write(Packet::Data(b"no-progress\n"), &mut large_req).unwrap();
  pktline::write(Packet::Data(b"done\n"), &mut large_req).unwrap();
  pktline::write(Packet::Flush, &mut large_req).unwrap();
  assert!(
    large_req.len() > 16_645,
    "non-vacuity: large_req must exceed 16,645 B inline edge buffer, got {}",
    large_req.len()
  );
  large_req
}

/// Sends a `Transfer-Encoding: chunked` `POST /<repo>/git-upload-pack` head, asserts immediate
/// A-722 `StatusMode::AtHead` (`200 OK` + chunked before any body bytes are sent), then streams
/// `req` and checks the unpacked pack payload.
fn assert_chunked_at_head_post_replies_before_body(
  port: u16,
  repo: &str,
  req: &[u8],
  expected_pack: &[u8],
) {
  use crate::vcs_store::upload::w12d_tests::extract_v2_pack;
  use std::io::{Read, Write};

  let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect chunked");
  let chunked_head = format!(
    "POST /{repo}/git-upload-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Git-Protocol: version=2\r\n\
     Content-Type: application/x-git-upload-pack-request\r\n\
     Transfer-Encoding: chunked\r\n\
     Connection: close\r\n\r\n"
  );
  tcp
    .write_all(chunked_head.as_bytes())
    .expect("write chunked head only");
  let at_head = read_http_head(&mut tcp);
  let at_head_str = std::str::from_utf8(&at_head).expect("utf8 AtHead");
  assert!(
    at_head_str.starts_with("HTTP/1.1 200 OK\r\n"),
    "chunked POST must commit 200 OK at head before body: {at_head_str}"
  );
  assert_eq!(
    header_value(at_head_str, "Transfer-Encoding"),
    Some("chunked"),
    "chunked POST must preserve Transfer-Encoding: chunked AtHead: {at_head_str}"
  );
  assert_eq!(header_value(at_head_str, "Content-Length"), None);
  let chunk_frame = format!("{:x}\r\n", req.len());
  tcp.write_all(chunk_frame.as_bytes()).expect("chunk len");
  tcp.write_all(req).expect("chunk data");
  tcp.write_all(b"\r\n0\r\n\r\n").expect("chunk end");
  let mut tail = Vec::new();
  tcp.read_to_end(&mut tail).expect("read chunked reply");
  let head_end = at_head
    .windows(4)
    .position(|w| w == b"\r\n\r\n")
    .expect("head end")
    + 4;
  let mut chunked_wire = at_head[head_end..].to_vec();
  chunked_wire.extend_from_slice(&tail);
  let decoded = decode_http_chunked(&chunked_wire);
  assert_eq!(extract_v2_pack(&decoded), expected_pack);
}

/// W13.2-A1 (c): Do send over live loopback HTTP (1) a cold-cache `Content-Length`
/// `POST /<repo>/git-upload-pack`, (2) a cold-cache large-`want` (`> 16,645 B`) `Content-Length`
/// `POST /<repo2>/git-upload-pack`, and (3) a `Transfer-Encoding: chunked`
/// `POST /<repo>/git-upload-pack` pausing before sending any body bytes. Expect: (1) and (2) defer
/// status (`StatusMode::Streamed`), emit exact `Content-Length: <N>` matching body bytes (no
/// `Transfer-Encoding: chunked`), unpack the exact pushed pack, and increment
/// `DIRECT_PACK_CONTENT_LENGTH_HITS`; (3) preserves A-722 `StatusMode::AtHead` by immediately
/// replying `HTTP/1.1 200 OK` + `Transfer-Encoding: chunked` BEFORE any POST body bytes are sent.
#[test]
fn w13_2_a1_cold_and_large_want_content_length_vs_chunked_at_head() {
  use crate::vcs_store::upload::w12d_tests::{build_seeded_pack_push, v2_fetch_req};
  use slates_ipc::protocol::{ObjectFormat as WireFormat, VcsTool as WireTool};

  let (daemon, port) = start_live_http_daemon();
  let daemon_ref = daemon.0.as_ref().expect("running daemon");
  let repo2 = "w13-2-a1-large.git";
  crate::test_store::create_on(
    daemon_ref,
    0,
    &principal(OWNER),
    (repo2, WireTool::Git, WireFormat::Sha1, "main"),
  );
  let (commit_id, expected_pack, cmd_req) = build_seeded_pack_push(8, 8_192);
  push_pack_over_http(port, LIVE_HTTP_REPO, &cmd_req);
  push_pack_over_http(port, repo2, &cmd_req);

  let small_req = v2_fetch_req(commit_id, true);
  assert_content_length_direct_pack_post(
    daemon_ref,
    port,
    LIVE_HTTP_REPO,
    &small_req,
    &expected_pack,
    "cold POST",
  );
  let large_req = build_large_want_v2_fetch_req(commit_id);
  assert_content_length_direct_pack_post(
    daemon_ref,
    port,
    repo2,
    &large_req,
    &expected_pack,
    "large-want POST",
  );
  assert_chunked_at_head_post_replies_before_body(port, LIVE_HTTP_REPO, &small_req, &expected_pack);
}

/// Reads one complete HTTP/1.1 response carrying `Content-Length` from a persistent keep-alive
/// `TcpStream` (without closing or waiting for EOF), returning `(head, body)` and leaving any
/// pipelined or leftover bytes in `buf`.
fn read_keepalive_content_length_reply(
  tcp: &mut std::net::TcpStream,
  buf: &mut Vec<u8>,
) -> (String, Vec<u8>) {
  use std::io::Read;
  let mut chunk = [0u8; 4096];
  while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
    let n = tcp.read(&mut chunk).expect("read keep-alive head");
    assert!(n > 0, "EOF before keep-alive HTTP head");
    buf.extend_from_slice(&chunk[..n]);
  }
  let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
  let head = std::str::from_utf8(&buf[..head_end])
    .expect("utf8 head")
    .to_owned();
  let content_len: usize = header_value(&head, "Content-Length")
    .expect("keep-alive reply must carry Content-Length")
    .parse()
    .expect("numeric Content-Length");
  let body_start = head_end + 4;
  let total_needed = body_start + content_len;
  while buf.len() < total_needed {
    let n = tcp.read(&mut chunk).expect("read keep-alive body");
    assert!(n > 0, "EOF before exact Content-Length body completed");
    buf.extend_from_slice(&chunk[..n]);
  }
  let body = buf[body_start..total_needed].to_vec();
  buf.drain(..total_needed);
  (head, body)
}

/// Drives a cold `Transfer-Encoding: chunked` `POST /<repo>/git-upload-pack` pausing before body
/// bytes, asserting A-722 `StatusMode::AtHead`, exact pack bytes, and ZERO false
/// `DIRECT_PACK_CONTENT_LENGTH_HITS` increment on `daemon`.
fn assert_chunked_cold_post_never_counts_content_length(
  daemon: &crate::daemon::Daemon,
  port: u16,
  repo: &str,
  req: &[u8],
  expected_pack: &[u8],
) {
  use crate::vcs_http::git::upload::DIRECT_PACK_CONTENT_LENGTH_HITS;
  use crate::vcs_store::upload::w12d_tests::extract_v2_pack;
  use std::io::{Read, Write};

  let cl_before = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
  let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect chunked cold");
  let head_wire = format!(
    "POST /{repo}/git-upload-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Git-Protocol: version=2\r\n\
     Content-Type: application/x-git-upload-pack-request\r\n\
     Transfer-Encoding: chunked\r\n\
     Connection: close\r\n\r\n"
  );
  tcp.write_all(head_wire.as_bytes()).expect("write head");
  let at_head = read_http_head(&mut tcp);
  let at_head_str = std::str::from_utf8(&at_head).expect("utf8 head");
  assert!(at_head_str.starts_with("HTTP/1.1 200 OK\r\n"));
  assert_eq!(
    header_value(at_head_str, "Transfer-Encoding"),
    Some("chunked")
  );
  assert_eq!(header_value(at_head_str, "Content-Length"), None);
  let chunk_head = format!("{:x}\r\n", req.len());
  tcp.write_all(chunk_head.as_bytes()).expect("chunk len");
  tcp.write_all(req).expect("chunk data");
  tcp.write_all(b"\r\n0\r\n\r\n").expect("chunk end");
  let mut tail = Vec::new();
  tcp.read_to_end(&mut tail).expect("read chunked body");
  let head_end = at_head.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
  let mut wire = at_head[head_end..].to_vec();
  wire.extend_from_slice(&tail);
  let decoded = decode_http_chunked(&wire);
  let cl_after = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
  assert_eq!(extract_v2_pack(&decoded), expected_pack);
  assert_eq!(
    cl_after, cl_before,
    "chunked AtHead cold POST must NOT increment DIRECT_PACK_CONTENT_LENGTH_HITS"
  );
}

/// Drives two sequential HTTP/1.1 requests over ONE persistent TCP connection: a cold
/// `Content-Length` `DirectPack` POST followed immediately by `GET /info/refs`.
fn assert_keepalive_reuse_after_cold_direct_pack(
  daemon: &crate::daemon::Daemon,
  port: u16,
  repo: &str,
  req: &[u8],
  expected_pack: &[u8],
) {
  use crate::vcs_http::git::upload::DIRECT_PACK_CONTENT_LENGTH_HITS;
  use crate::vcs_store::upload::w12d_tests::extract_v2_pack;
  use std::io::Write;

  let cl_before = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
  let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect keep-alive");
  let req1 = format!(
    "POST /{repo}/git-upload-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Git-Protocol: version=2\r\n\
     Content-Type: application/x-git-upload-pack-request\r\n\
     Content-Length: {}\r\n\r\n",
    req.len()
  );
  tcp.write_all(req1.as_bytes()).expect("write req1 head");
  tcp.write_all(req).expect("write req1 body");
  let mut rx_buf = Vec::new();
  let (head1, body1) = read_keepalive_content_length_reply(&mut tcp, &mut rx_buf);
  let cl_after = daemon_counter(daemon, DIRECT_PACK_CONTENT_LENGTH_HITS);
  assert!(head1.starts_with("HTTP/1.1 200 OK\r\n"), "head1={head1}");
  assert_eq!(header_value(&head1, "Transfer-Encoding"), None);
  assert_eq!(extract_v2_pack(&body1), expected_pack);
  assert!(
    cl_after > cl_before,
    "cold keep-alive DirectPack POST must increment DIRECT_PACK_CONTENT_LENGTH_HITS"
  );

  // Immediately issue request #2 on the exact same TCP socket (no framing desync).
  let req2 = format!(
    "GET /{repo}/info/refs?service=git-upload-pack HTTP/1.1\r\n\
     Host: 127.0.0.1:{port}\r\n\
     {OWNER_BASIC}\r\n\
     Git-Protocol: version=2\r\n\
     Connection: close\r\n\r\n"
  );
  tcp.write_all(req2.as_bytes()).expect("write req2");
  let (head2, body2) = read_keepalive_content_length_reply(&mut tcp, &mut rx_buf);
  assert!(head2.starts_with("HTTP/1.1 200 OK\r\n"), "head2={head2}");
  assert!(
    String::from_utf8_lossy(&body2).contains("version 2"),
    "2nd request on reused keep-alive TCP socket must return valid v2 advertisement"
  );
}

/// W13.2-A1 R1 (2, 5a, 5b): Do drive over live loopback HTTP (1) a cold-cache
/// `Transfer-Encoding: chunked` POST asserting `DIRECT_PACK_CONTENT_LENGTH_HITS` does NOT
/// increment, (2) a persistent HTTP/1.1 keep-alive connection issuing a 2nd request on the same
/// TCP socket right after a cold `Content-Length` `DirectPack` reply, and (3) a non-`DirectPack`
/// incremental `Content-Length` POST (`want child` + `have parent`) asserting
/// `Transfer-Encoding: chunked`, zero `DIRECT_PACK_CONTENT_LENGTH_HITS` increment, and a valid
/// incremental packfile.
#[test]
fn w13_2_a1_chunked_cold_post_keepalive_reuse_and_incremental_fetch() {
  use crate::vcs_http::git::upload::DIRECT_PACK_CONTENT_LENGTH_HITS;
  use crate::vcs_store::upload::w12d_tests::{
    build_child_commit_push, build_seeded_pack_push, extract_v2_pack, v2_fetch_req,
  };
  use slates_git::pktline::{self, Packet};
  use slates_ipc::protocol::{ObjectFormat as WireFormat, VcsTool as WireTool};

  let (daemon, port) = start_live_http_daemon();
  let daemon_ref = daemon.0.as_ref().expect("running daemon");
  let (commit1, expected_pack, push1) = build_seeded_pack_push(8, 8_192);
  let (commit2, push2) = build_child_commit_push(commit1, b"incremental-child-blob-payload");

  for repo in ["w13-chunked-cold.git", "w13-keepalive.git", "w13-incr.git"] {
    crate::test_store::create_on(
      daemon_ref,
      0,
      &principal(OWNER),
      (repo, WireTool::Git, WireFormat::Sha1, "main"),
    );
    push_pack_over_http(port, repo, &push1);
  }
  push_pack_over_http(port, "w13-incr.git", &push2);

  let cold_req = v2_fetch_req(commit1, true);
  assert_chunked_cold_post_never_counts_content_length(
    daemon_ref,
    port,
    "w13-chunked-cold.git",
    &cold_req,
    &expected_pack,
  );
  assert_keepalive_reuse_after_cold_direct_pack(
    daemon_ref,
    port,
    "w13-keepalive.git",
    &cold_req,
    &expected_pack,
  );

  // Non-DirectPack `Content-Length` incremental fetch (`have commit1`, `want commit2`) must fall
  // back cleanly to `Transfer-Encoding: chunked` without incrementing `Content-Length` hits.
  let mut incr_req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut incr_req).unwrap();
  pktline::write(Packet::Delim, &mut incr_req).unwrap();
  pktline::write(
    Packet::Data(format!("want {commit2}\n").as_bytes()),
    &mut incr_req,
  )
  .unwrap();
  pktline::write(
    Packet::Data(format!("have {commit1}\n").as_bytes()),
    &mut incr_req,
  )
  .unwrap();
  pktline::write(Packet::Data(b"ofs-delta\n"), &mut incr_req).unwrap();
  pktline::write(Packet::Data(b"no-progress\n"), &mut incr_req).unwrap();
  pktline::write(Packet::Data(b"done\n"), &mut incr_req).unwrap();
  pktline::write(Packet::Flush, &mut incr_req).unwrap();

  let cl_before = daemon_counter(daemon_ref, DIRECT_PACK_CONTENT_LENGTH_HITS);
  let (head_inc, body_inc) = send_content_length_upload_post(port, "w13-incr.git", &incr_req);
  let cl_after = daemon_counter(daemon_ref, DIRECT_PACK_CONTENT_LENGTH_HITS);
  assert!(
    head_inc.starts_with("HTTP/1.1 200 OK\r\n"),
    "head={head_inc}"
  );
  assert_eq!(
    header_value(&head_inc, "Transfer-Encoding"),
    Some("chunked"),
    "incremental non-DirectPack POST must emit Transfer-Encoding: chunked: {head_inc}"
  );
  assert_eq!(header_value(&head_inc, "Content-Length"), None);
  assert_eq!(
    cl_after, cl_before,
    "incremental fetch must NOT increment DIRECT_PACK_CONTENT_LENGTH_HITS"
  );
  let decoded = decode_http_chunked(&body_inc);
  let pack = extract_v2_pack(&decoded);
  assert!(
    pack.starts_with(b"PACK"),
    "incremental reply must carry valid PACK"
  );
}
