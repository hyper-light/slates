use std::borrow::Cow;
use std::future::Future;
use std::task::{Context, Poll, Waker};

use slates_db::HostId;
use slates_db::catalog::{
  ObjectFormat, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
  Principal, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
};
use slates_hg::compression::Engine;
use slates_hg::obsmarkers::Marker;
use slates_hg::phases::Phase;
use slates_hg::push::Outcome;
use slates_hg::push::reply::Reply;
use slates_hg::serve::getbundle::{Logged, Store};
use slates_hg::serve::http::{Compression, Compressor, Media};
use slates_hg::serve::{Repository, Rev};
use slates_hg::{Node, http as hg_wire};
use slates_http::Admission;
use slates_http::head::{Head, HeadReader, Progress};
use slates_http::reply::Status;
use slates_http_edge::connection::Fields;
use slates_http_edge::credential::Credential;

use super::super::git::{Authenticator, Located, Proven, Repositories, Unproven};
use super::{CompressionLearner, HgSite, HgStores, LearnedCompressor};
use crate::repository::hg_push::Pushing;
use crate::vcs_http::{Answer, ClientGone, Decided, Exchange, Failed, Site};

/// Shape: room enough for every request these tests send.
const ROOM: u64 = 1 << 20;
/// Shape: the realm the tests' site names.
const REALM: &str = "slates";
/// Shape: the uid of the tests' repositories' owner.
const OWNER: u32 = 1;
/// Shape: the uid of a principal the owner's rules may name.
const STRANGER: u32 = 2;
/// Shape: the token that proves the owner, as a bearer token.
const OWNER_TOKEN: &[u8] = b"owner-token";
/// Shape: the token that proves the stranger.
const STRANGER_TOKEN: &[u8] = b"stranger-token";
/// Shape: the owner's credentials as a bearer token.
const OWNER_BEARER: &str = "Authorization: Bearer owner-token";
/// Shape: the owner's token as Basic's password (`hg:owner-token`).
const OWNER_BASIC: &str = "Authorization: Basic aGc6b3duZXItdG9rZW4=";
/// Shape: the stranger's.
const STRANGER_BEARER: &str = "Authorization: Bearer stranger-token";
/// Shape: the challenges a `401` carries, in this order, on every connection.
const BASIC_CHALLENGE: &str = "Basic realm=\"slates\", charset=\"UTF-8\"";
/// Shape: as [`BASIC_CHALLENGE`].
const BEARER_CHALLENGE: &str = "Bearer realm=\"slates\"";
/// Shape: the id of the Mercurial repository `hg`, whose store the tests' shard holds.
const HG: RepositoryId = RepositoryId { bytes: [1; 16] };
/// Shape: the id of the Mercurial repository `bare`, whose store it does not.
const BARE: RepositoryId = RepositoryId { bytes: [2; 16] };
/// Shape: the id of the git repository `r.git`.
const GIT: RepositoryId = RepositoryId { bytes: [3; 16] };
/// Shape: credentials whose record did not answer (its partition quiet).
const UNANSWERED_BEARER: &str = "Authorization: Bearer unanswered-token";
/// Shape: the token they carry.
const UNANSWERED_TOKEN: &[u8] = b"unanswered-token";
/// Shape: a Mercurial repository another runtime shard holds.
const AWAY: &str = "away";
/// Shape: the runtime shard that holds it.
const AWAY_SHARD: u16 = 3;
/// Shape: an empty repository's `heads`: the null node, then a line end (7.2's `heads` of no changeset).
const EMPTY_HEADS: &[u8] = b"0000000000000000000000000000000000000000\n";

/// The principal with uid `uid` on host 0.
fn principal(uid: u32) -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid,
  }
}

/// Proves [`OWNER_TOKEN`] the owner and [`STRANGER_TOKEN`] the stranger, from a bearer token; its record does not
/// answer for [`UNANSWERED_TOKEN`].
struct Tokens;

impl Authenticator for Tokens {
  async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
    let secret = match credential {
      Credential::Basic { password, .. } => password.as_slice(),
      Credential::Bearer(token) => token.as_slice(),
    };
    if secret == UNANSWERED_TOKEN {
      return Err(Unproven::Unanswered);
    }
    [(OWNER_TOKEN, OWNER), (STRANGER_TOKEN, STRANGER)]
      .into_iter()
      .find(|(token, _)| *token == secret)
      .map(|(_, uid)| Proven {
        principal: principal(uid),
        bearer_expires_ns: None,
      })
      .ok_or(Unproven::Unknown)
  }
}

/// Holds the Mercurial repositories `hg` (the owner's, its policy `rules`) and `bare` (no store on this shard), and the
/// git repository `r.git`; [`AWAY`] lives on runtime shard [`AWAY_SHARD`].
struct Held {
  /// The rules of `hg`'s policy.
  rules: Vec<PolicyRule>,
}

impl Repositories for Held {
  fn locate(&self, name: &str) -> Located {
    if name == AWAY {
      Located::Elsewhere(AWAY_SHARD)
    } else {
      Located::Here
    }
  }

  fn find(&self, name: &str) -> Option<RepositoryRecord> {
    let (id, tool, rules) = match name {
      "hg" => (HG, VcsTool::Mercurial, self.rules.clone()),
      "bare" => (BARE, VcsTool::Mercurial, Vec::new()),
      "r.git" => (GIT, VcsTool::Git, Vec::new()),
      _ => return None,
    };
    Some(RepositoryRecord {
      index_bits: 0,
      id,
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
}

/// An empty repository's store: no changeset, no bookmark, no marker; publishing.
struct Empty;

impl Repository for Empty {
  fn markers(&self) -> impl Iterator<Item = Marker<'_>> {
    core::iter::empty()
  }

  fn count(&self) -> Rev {
    0
  }

  fn node(&self, _rev: Rev) -> Option<Node> {
    None
  }

  fn rev(&self, _node: &Node) -> Option<Rev> {
    None
  }

  fn parents(&self, _rev: Rev) -> [Option<Rev>; 2] {
    [None, None]
  }

  fn branch(&self, _rev: Rev) -> &[u8] {
    b"default"
  }

  fn closes(&self, _rev: Rev) -> bool {
    false
  }

  fn phase(&self, _rev: Rev) -> Phase {
    Phase::Public
  }

  fn publishing(&self) -> bool {
    true
  }

  fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
    std::iter::empty()
  }

  fn draft_roots(&self) -> impl Iterator<Item = Node> {
    std::iter::empty()
  }

  fn tags_file(
    &self,
    _rev: slates_hg::serve::Rev,
    _admission: &mut slates_hg::Admission,
  ) -> Result<Option<Node>, slates_hg::serve::Refusal> {
    Ok(None)
  }
}

impl Store for Empty {
  /// A test's store keeps no changeset store rows to batch: as many as the room holds.
  fn rows_a_step(&self) -> u64 {
    u64::MAX
  }

  fn text_bytes_a_step(&self) -> u64 {
    u64::MAX
  }

  /// Shape: a stream over this store steps unbounded at Apple M-series' 128-byte line, its rows at their held form.
  fn step_copy(&self) -> slates_hg::render::StepCopy {
    slates_hg::render::StepCopy::unlearned(u64::MAX, 128)
  }

  fn changeset_text(
    &self,
    _rev: Rev,
    _room: &mut slates_hg::Admission,
  ) -> Result<Option<Cow<'_, [u8]>>, slates_hg::PastAdmission> {
    Ok(None)
  }

  fn manifest(
    &self,
    _node: &Node,
    _room: &mut slates_hg::Admission,
  ) -> Result<Option<Logged<'_>>, slates_hg::PastAdmission> {
    Ok(None)
  }

  fn file_entry(
    &self,
    _path: &[u8],
    _node: &Node,
  ) -> Option<slates_hg::serve::getbundle::FileEntry> {
    None
  }

  fn manifest_linked(&self, _position: u64) -> Option<slates_hg::serve::getbundle::Linked> {
    None
  }

  fn file_linked_from(
    &self,
    _from: (&[u8], u64),
  ) -> Option<(Vec<u8>, u64, slates_hg::serve::getbundle::Linked)> {
    None
  }

  fn holds_manifest(&self, _node: &Node) -> bool {
    false
  }

  fn serves_every_changeset(&self) -> bool {
    true
  }
}

/// The stores of this shard as the tests hold them: `hg`'s, empty; none for any other repository.
#[derive(Clone, Copy)]
struct OneStore;

impl HgStores for OneStore {
  type Store<'s> = Empty;
  type Hold = RepositoryId;

  fn hold(&mut self, id: RepositoryId, _room: &mut slates_hg::Admission) -> Option<RepositoryId> {
    self.holds(id).then_some(id)
  }

  fn lend_held<R>(
    &mut self,
    hold: &RepositoryId,
    room: &mut slates_hg::Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    self.lend(*hold, room, step)
  }

  fn holds(&self, id: RepositoryId) -> bool {
    id == HG
  }

  fn lend<R>(
    &mut self,
    id: RepositoryId,
    room: &mut slates_hg::Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    (id == HG).then(|| step(&Empty, room))
  }

  /// `hg`'s pushes are accepted with no reply part, as a push without `replycaps` is answered.
  async fn push(
    &mut self,
    id: RepositoryId,
    _pushing: Pushing<'_>,
    _room: &mut slates_hg::Admission,
  ) -> Option<Outcome> {
    (id == HG).then(|| Outcome::Accepted(Reply::accepted(&[], false)))
  }
}

/// The tests' site, `hg`'s policy `rules`.
fn site(rules: Vec<PolicyRule>) -> HgSite<Tokens, Held, OneStore> {
  HgSite::new(REALM.to_owned(), ROOM, Tokens, Held { rules }, OneStore)
}

/// The head `input` holds.
fn head(input: &[u8]) -> Head<'_> {
  match HeadReader::new().read(input, &mut Admission::new(ROOM)) {
    Ok(Progress::Complete { value, .. }) => value,
    other => panic!("{:?} read {other:?}", String::from_utf8_lossy(input)),
  }
}

/// `method target` over HTTP/1.1 with `Host` and `fields`.
fn request(method: &str, target: &str, fields: &[&str]) -> Vec<u8> {
  let mut text = format!("{method} {target} HTTP/1.1\r\nHost: hg.example\r\n");
  for field in fields {
    text.push_str(field);
    text.push_str("\r\n");
  }
  text.push_str("\r\n");
  text.into_bytes()
}

/// A bodyless refusal's status and fields, or `None` for any other answer.
fn refusal<E>(decided: &Decided<E>) -> Option<(Status, Fields)> {
  match &decided.answer {
    Answer::Refuse { status, fields } => Some((*status, fields.clone())),
    Answer::RefuseWithBody { .. } | Answer::Serve { .. } | Answer::Move { .. } => None,
  }
}

/// The status `site` refuses `method target` with, the request carrying `fields`, over cleartext; `None` if served.
fn refused_status(
  site: &mut HgSite<Tokens, Held, OneStore>,
  method: &str,
  target: &str,
  fields: &[&str],
) -> Option<Status> {
  let bytes = request(method, target, fields);
  refusal(&ready(site.decide(&head(&bytes), false))).map(|(status, _)| status)
}

/// A rule letting the stranger reach `hg` with `right` on every named branch.
fn stranger_may(right: PolicyRight) -> PolicyRule {
  PolicyRule {
    names: PolicyNames::Branches,
    pattern: "*".to_owned(),
    right,
    effect: PolicyEffect::Allow,
    who: PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: principal(STRANGER),
      }],
    },
  }
}

/// One case of [`each_step_of_hgwebs_order_refuses_with_its_status`]: the site (`open` or `strict`), the method, the
/// path, the credentials, and the refusal expected (`None`: served).
type StepCase = (
  &'static str,
  &'static str,
  &'static str,
  &'static [&'static str],
  Option<Status>,
);

/// AC-HG.9, A-650 part 1: do send `hg` requests that break each step of hgweb's order in turn: a wire command by `PUT`,
/// a path escaping a slash, no credentials, a repository of no name and one of git's, hgweb's own page, `unbundle` by
/// `GET`, `unbundle` by `POST` from a stranger who may only read, and a repository whose store this shard does not
/// hold; then, with no rule, the stranger's `heads`. Expect `405`, `400`, `401`, `404` twice, `503`, `405`, `403` and
/// `503`, and the owner's `heads` at `/hg/` served, by a bearer token and by Basic with the token as its password alike
/// (A-686: the loopback cleartext connection these tests decide on takes Basic); then the stranger `403` and the
/// owner's `heads` at `/hg` served. Every case is judged before any is compared, so a failing run names each that
/// differs.
#[test]
fn each_step_of_hgwebs_order_refuses_with_its_status() {
  let mut open = site(vec![stranger_may(PolicyRight::Read)]);
  let mut strict = site(Vec::new());
  let cases: [StepCase; 13] = [
    (
      "open",
      "PUT",
      "/hg?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::METHOD_NOT_ALLOWED),
    ),
    (
      "open",
      "GET",
      "/hg%2Fx?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=heads",
      &[],
      Some(Status::UNAUTHORIZED),
    ),
    (
      "open",
      "GET",
      "/nothing?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::NOT_FOUND),
    ),
    (
      "open",
      "GET",
      "/r.git?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::NOT_FOUND),
    ),
    (
      "open",
      "GET",
      "/hg",
      &[OWNER_BEARER],
      Some(Status::SERVICE_UNAVAILABLE),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=unbundle",
      &[OWNER_BEARER],
      Some(Status::METHOD_NOT_ALLOWED),
    ),
    (
      "open",
      "POST",
      "/hg?cmd=unbundle",
      &[STRANGER_BEARER],
      Some(Status::FORBIDDEN),
    ),
    (
      "open",
      "GET",
      "/bare?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::SERVICE_UNAVAILABLE),
    ),
    ("open", "GET", "/hg/?cmd=heads", &[OWNER_BEARER], None),
    ("open", "GET", "/hg/?cmd=heads", &[OWNER_BASIC], None),
    (
      "strict",
      "GET",
      "/hg?cmd=heads",
      &[STRANGER_BEARER],
      Some(Status::FORBIDDEN),
    ),
    ("strict", "GET", "/hg?cmd=heads", &[OWNER_BEARER], None),
  ];
  let (judged, expected): (Vec<_>, Vec<_>) = cases
    .into_iter()
    .map(|(which, method, target, fields, expected)| {
      let site = if which == "strict" {
        &mut strict
      } else {
        &mut open
      };
      let status = refused_status(site, method, target, fields);
      (
        (which, method, target, fields, status),
        (which, method, target, fields, expected),
      )
    })
    .unzip();
  assert_eq!(judged, expected);
}

/// AC-HG.9, A-650 part 1 and A-686: do send a wire command by `PUT`, the owner's `unbundle` by `GET`, and `heads` with
/// no credentials, on a loopback cleartext connection. Expect the first two's `Allow` naming the methods each may use,
/// and the `401` carrying Basic's challenge first and Bearer's second, as on every connection (stock Mercurial 7.2's
/// urllib reads the first challenge alone and crashed on a Bearer first); the first and the last decided before any
/// principal is proved, the second after the owner's proof.
#[test]
fn refusals_name_what_the_client_may_do_instead() {
  let mut site = site(Vec::new());
  let mut named = |method: &str, target: &str, fields: &[&str]| {
    let bytes = request(method, target, fields);
    let decided = ready(site.decide(&head(&bytes), false));
    (refusal(&decided).unwrap().1, decided.proven)
  };
  let allow = |methods: &str| vec![(b"Allow".to_vec(), methods.as_bytes().to_vec())];
  let challenge = [BASIC_CHALLENGE, BEARER_CHALLENGE]
    .map(|value| (b"WWW-Authenticate".to_vec(), value.as_bytes().to_vec()))
    .to_vec();
  assert_eq!(
    (
      named("PUT", "/hg?cmd=heads", &[OWNER_BEARER]),
      named("GET", "/hg?cmd=unbundle", &[OWNER_BEARER]),
      named("GET", "/hg?cmd=heads", &[]),
    ),
    (
      (allow("GET, POST"), false),
      (allow("POST"), true),
      (challenge, false)
    )
  );
}

/// Shape: a request's room in [`requests_past_their_room_and_a_damaged_policy_are_refused`].
const SMALL_ROOM: u64 = 256;
/// Shape: a run of bytes past [`SMALL_ROOM`].
const PAST_SMALL_ROOM: usize = 300;

/// AC-HG.9, A-650 part 1 and A-674: do send the owner's `heads`, to a site admitting each request 256 bytes, by a path
/// past them, by a query whose fields are past them, and with an argument header past them; then the owner's `heads` of
/// a Mercurial repository whose policy holds a rule only git reads (a damaged record). Expect `414` for the path and
/// the query alike, `431` for the header, and `500` for the damaged policy, which is never judged without its rule.
#[test]
fn requests_past_their_room_and_a_damaged_policy_are_refused() {
  let mut small = HgSite::new(
    REALM.to_owned(),
    SMALL_ROOM,
    Tokens,
    Held { rules: Vec::new() },
    OneStore,
  );
  let long = "x".repeat(PAST_SMALL_ROOM);
  let argument = format!("X-HgArg-1: pad={long}");
  let git_rule = PolicyRule {
    names: PolicyNames::Refs,
    pattern: "refs/heads/*".to_owned(),
    ..stranger_may(PolicyRight::Read)
  };
  let mut damaged = site(vec![git_rule]);
  let judged = [
    refused_status(
      &mut small,
      "GET",
      &format!("/{long}?cmd=heads"),
      &[OWNER_BEARER],
    ),
    refused_status(
      &mut small,
      "GET",
      &format!("/hg?cmd=heads&pad={long}"),
      &[OWNER_BEARER],
    ),
    refused_status(
      &mut small,
      "GET",
      "/hg?cmd=heads",
      &[OWNER_BEARER, argument.as_str()],
    ),
    refused_status(&mut damaged, "GET", "/hg?cmd=heads", &[OWNER_BEARER]),
  ];
  assert_eq!(
    judged,
    [
      Some(Status::URI_TOO_LONG),
      Some(Status::URI_TOO_LONG),
      Some(Status::FIELDS_TOO_LARGE),
      Some(Status::INTERNAL_SERVER_ERROR),
    ]
  );
}

/// A-650 part 1 on A-625 part 3's edge. Do: ask for [`AWAY`], a repository another runtime shard holds, as the owner,
/// with no credentials, and with a token the credential record did not answer for. Expect the owner's request moved to
/// that shard whole, proven (`Move`), and the others decided here before any move: `401`, and `503` for the record that
/// did not answer, as git's site answers them.
#[test]
fn a_request_for_a_repository_another_shard_holds_moves_there_once_proven() {
  let mut site = site(Vec::new());
  let mut decide = |fields: &[&str]| {
    let bytes = request("GET", "/away?cmd=capabilities", fields);
    let decided = ready(site.answer(&head(&bytes)));
    let refused = refusal(&decided).map(|(status, _)| status);
    let moved = match &decided.answer {
      Answer::Move { shard } => Some(*shard),
      Answer::Serve { .. } | Answer::Refuse { .. } | Answer::RefuseWithBody { .. } => None,
    };
    (moved, refused, decided.proven)
  };
  assert_eq!(
    [
      decide(&[OWNER_BEARER]),
      decide(&[]),
      decide(&[UNANSWERED_BEARER]),
    ],
    [
      (Some(AWAY_SHARD), None, true),
      (None, Some(Status::UNAUTHORIZED), false),
      (None, Some(Status::SERVICE_UNAVAILABLE), false),
    ]
  );
}

/// Runs `future`, which the tests' sites and exchanges finish without waiting.
fn ready<F: Future>(future: F) -> F::Output {
  let mut context = Context::from_waker(Waker::noop());
  match std::pin::pin!(future).poll(&mut context) {
    Poll::Ready(value) => value,
    Poll::Pending => panic!("the tests' exchanges answer at once"),
  }
}

/// What an exchange gives the engine for a request with body `body`: its reply's fields and its reply's bytes.
fn exchanged<E: Exchange>(mut exchange: E, body: &[u8]) -> (Result<Fields, Failed>, Vec<u8>) {
  if !body.is_empty() {
    ready(exchange.body(body)).unwrap();
  }
  ready(exchange.body_end(ClientGone::never())).unwrap();
  let fields = ready(exchange.reply_fields());
  let mut reply = Vec::new();
  while ready(exchange.reply(&mut reply, crate::vcs_http::ClientGone::never())).unwrap() {}
  (fields, reply)
}

/// The exchange `site` starts for `method target` with `fields`, by the owner.
fn served<S: HgStores + Clone>(
  site: &mut HgSite<Tokens, Held, S>,
  method: &str,
  target: &str,
  fields: &[&str],
) -> super::HgExchange<S> {
  let mut all = vec![OWNER_BEARER];
  all.extend_from_slice(fields);
  let bytes = request(method, target, &all);
  match ready(site.answer(&head(&bytes))).answer {
    Answer::Serve {
      fields,
      head_only,
      exchange,
      ..
    } => {
      assert!(fields.is_empty() && !head_only);
      exchange
    }
    Answer::Refuse { status, .. } | Answer::RefuseWithBody { status, .. } => {
      panic!("{method} {target} refused {status:?}")
    }
    Answer::Move { shard } => panic!("{method} {target} moved to shard {shard}"),
  }
}

/// The `Content-Type` field naming `media_type`.
fn media(media_type: &[u8]) -> Result<Fields, Failed> {
  Ok(vec![(b"Content-Type".to_vec(), media_type.to_vec())])
}

/// AC-HG.1, A-650 part 1: do serve the owner's `heads`, `capabilities`, and `known` without its nodes (by `POST`, the
/// arguments in the body behind `X-HgArgs-Post`) of the empty repository `hg`. Expect each answer's media type named as
/// its reply begins, after its body: `heads` the null node in `application/mercurial-0.1`, the capabilities naming
/// `httpheader=8000` (the edge's line bound), and `known` refused out of band in `application/hg-error`.
#[test]
fn a_served_command_names_its_media_type_as_its_reply_begins() {
  let mut site = site(Vec::new());
  let heads = exchanged(served(&mut site, "GET", "/hg?cmd=heads", &[]), b"");
  let caps = exchanged(served(&mut site, "GET", "/hg?cmd=capabilities", &[]), b"");
  let known = exchanged(
    served(
      &mut site,
      "POST",
      "/hg?cmd=known",
      &["X-HgArgs-Post: 4", "Content-Length: 4"],
    ),
    b"a=b&",
  );
  assert_eq!(
    (heads, &caps.0, &known.0),
    (
      (media(hg_wire::MEDIA_TYPE_V1), EMPTY_HEADS.to_vec()),
      &media(hg_wire::MEDIA_TYPE_V1),
      &media(hg_wire::MEDIA_TYPE_ERROR)
    )
  );
  let line = String::from_utf8_lossy(&caps.1);
  assert!(
    line.split(' ').any(|cap| cap == "httpheader=8000"),
    "{line}"
  );
}

/// AC-HG.9, A-650 part 1: do hand an exchange admitted a small room a body past it, and serve a repository whose store
/// is gone when its body ends. Expect the body refused `413`, and the answer `503`, neither held.
#[test]
fn an_exchange_holds_nothing_past_its_room_or_its_store() {
  let mut small = HgSite::new(
    REALM.to_owned(),
    256,
    Tokens,
    Held { rules: Vec::new() },
    OneStore,
  );
  let mut exchange = served(
    &mut small,
    "POST",
    "/hg?cmd=heads",
    &["Content-Length: 512"],
  );
  let past = ready(exchange.body(&[b'x'; 512]));
  let mut gone = HgSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    Held { rules: Vec::new() },
    Vanishing,
  );
  let mut orphan = served(&mut gone, "GET", "/hg?cmd=heads", &[]);
  assert_eq!(
    (past, ready(orphan.body_end(ClientGone::never()))),
    (
      Err(Failed(Status::CONTENT_TOO_LARGE)),
      Err(Failed(Status::SERVICE_UNAVAILABLE))
    )
  );
}

/// Stores that say they hold `hg`'s when the site decides and lend nothing when the exchange answers: a repository
/// released between its decision and its answer.
#[derive(Clone)]
struct Vanishing;

impl HgStores for Vanishing {
  type Store<'s> = Empty;
  type Hold = RepositoryId;

  fn hold(&mut self, id: RepositoryId, _room: &mut slates_hg::Admission) -> Option<RepositoryId> {
    self.holds(id).then_some(id)
  }

  fn lend_held<R>(
    &mut self,
    hold: &RepositoryId,
    room: &mut slates_hg::Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    self.lend(*hold, room, step)
  }

  fn holds(&self, id: RepositoryId) -> bool {
    id == HG
  }

  fn lend<R>(
    &mut self,
    _id: RepositoryId,
    _room: &mut slates_hg::Admission,
    _step: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    None
  }

  async fn push(
    &mut self,
    _id: RepositoryId,
    _pushing: Pushing<'_>,
    _room: &mut slates_hg::Admission,
  ) -> Option<Outcome> {
    None
  }
}

/// A-650 part 1 / §4.17.3: on an unpaced link, the learned compressor picks `none`, zstd at libzstd's fastest level,
/// and zlib at level 0 (stored). When link backpressure is observed and zstd's measured bandwidth saving beats its CPU
/// cost, it switches to zstd level 1; when the link is fast relative to CPU, uncompressed stays the winner.
#[test]
fn streams_take_the_fastest_form_the_client_reads() {
  let mut learned = LearnedCompressor;
  let chosen = [
    learned.choose(Media::V2, &[Engine::Zstd, Engine::Uncompressed], 1),
    learned.choose(Media::V2, &[Engine::Zstd, Engine::Zlib], 1),
    learned.choose(Media::V1, &[Engine::Zlib], 1),
  ];
  let fastest_zstd = *Engine::Zstd.levels().start();
  assert_eq!(
    chosen,
    [
      Compression {
        engine: Engine::Uncompressed,
        level: 0
      },
      Compression {
        engine: Engine::Zstd,
        level: fastest_zstd
      },
      Compression {
        engine: Engine::Zlib,
        level: 0
      },
    ]
  );

  // Slow link (10 MB/s = 100 ns/byte): zstd (5 ns/byte encode, 3:1 ratio -> 38 ns/byte total) beats uncompressed (100 ns/byte).
  let mut slow = CompressionLearner::default();
  slow.learn_link((200_000_000, 2 << 20));
  assert_eq!(
    slow.choose(Media::V2, &[Engine::Zstd, Engine::Uncompressed]),
    Compression {
      engine: Engine::Zstd,
      level: 1
    }
  );
  slow.learn_engine(Engine::Zstd, 5_000_000, 1_000_000, 333_333);
  slow.learn_engine(Engine::Uncompressed, 100_000, 1_000_000, 1_000_000);
  assert_eq!(
    slow.choose(Media::V2, &[Engine::Zstd, Engine::Uncompressed]),
    Compression {
      engine: Engine::Zstd,
      level: 1
    }
  );
  assert_eq!(
    slow.choose(Media::V1, &[Engine::Zlib]),
    Compression {
      engine: Engine::Zlib,
      level: 1
    }
  );
}

/// Format: a batch of `heads` and a `pushkey` of bookmark `k`, as `X-HgArgs-Post` carries it (`cmds`, form-encoded).
const BATCHED_PUSHKEY: &[u8] =
  b"cmds=heads+%3Bpushkey+namespace%3Dbookmarks%2Ckey%3Dk%2Cold%3D%2Cnew%3D";

/// A-758 (7.2's `wireprotov1server.batch` checks a batched call's `push` permission, which over HTTP needs `POST`). Do:
/// send the owner's batch of `heads` and a `pushkey` by `POST`, its arguments in the body; then the same batch by `GET`,
/// its arguments in `X-HgArg-1`. Expect the `POST` answered in `application/mercurial-0.1` with both calls' answers in
/// order, the null head, then `0` (the tests' lender lands every push with no reply part, so no key is reported
/// moved), and the `GET` refused `405` once its batch reaches the `pushkey`.
#[test]
fn a_batched_pushkey_is_landed_over_post_and_refused_over_get() {
  let mut site = site(Vec::new());
  let length = BATCHED_PUSHKEY.len();
  let posted = exchanged(
    served(
      &mut site,
      "POST",
      "/hg?cmd=batch",
      &[
        &format!("X-HgArgs-Post: {length}"),
        &format!("Content-Length: {length}"),
      ],
    ),
    BATCHED_PUSHKEY,
  );
  let header = format!("X-HgArg-1: {}", String::from_utf8_lossy(BATCHED_PUSHKEY));
  let mut got = served(&mut site, "GET", "/hg?cmd=batch", &[&header]);
  let refused = ready(got.body_end(ClientGone::never())).err();
  assert_eq!(
    (posted, refused),
    (
      (
        media(hg_wire::MEDIA_TYPE_V1),
        [EMPTY_HEADS, b";0\n"].concat()
      ),
      Some(Failed(Status::METHOD_NOT_ALLOWED))
    )
  );
}

/// Shape: what one head's `.hgtags` lookup charges in [`Charging`]: hg's own history's manifest at its tip, 179,155
/// bytes, which w-hg's r15 found refused with 85,302 bytes of the request's room left.
const TAG_READ: u64 = 179_155;

/// A repository of one changeset on `default` whose head's `.hgtags` lookup charges [`TAG_READ`] to the room it is
/// lent (as reading the head's manifest does) and finds none.
struct Charging;

/// Shape: [`Charging`]'s one changeset's node.
const CHARGING_NODE: Node = [7; 20];

impl Repository for Charging {
  fn markers(&self) -> impl Iterator<Item = Marker<'_>> {
    core::iter::empty()
  }

  fn count(&self) -> Rev {
    1
  }

  fn node(&self, rev: Rev) -> Option<Node> {
    (rev == 0).then_some(CHARGING_NODE)
  }

  fn rev(&self, node: &Node) -> Option<Rev> {
    (*node == CHARGING_NODE).then_some(0)
  }

  fn parents(&self, _rev: Rev) -> [Option<Rev>; 2] {
    [None, None]
  }

  fn branch(&self, _rev: Rev) -> &[u8] {
    b"default"
  }

  fn closes(&self, _rev: Rev) -> bool {
    false
  }

  fn phase(&self, _rev: Rev) -> Phase {
    Phase::Public
  }

  fn publishing(&self) -> bool {
    true
  }

  fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
    std::iter::empty()
  }

  fn draft_roots(&self) -> impl Iterator<Item = Node> {
    std::iter::empty()
  }

  fn tags_file(
    &self,
    _rev: slates_hg::serve::Rev,
    admission: &mut slates_hg::Admission,
  ) -> Result<Option<Node>, slates_hg::serve::Refusal> {
    admission.charge(TAG_READ)?;
    Ok(None)
  }
}

impl Store for Charging {
  /// A test's store keeps no changeset store rows to batch: as many as the room holds.
  fn rows_a_step(&self) -> u64 {
    u64::MAX
  }

  fn text_bytes_a_step(&self) -> u64 {
    u64::MAX
  }

  /// Shape: a stream over this store steps unbounded at Apple M-series' 128-byte line, its rows at their held form.
  fn step_copy(&self) -> slates_hg::render::StepCopy {
    slates_hg::render::StepCopy::unlearned(u64::MAX, 128)
  }

  fn changeset_text(
    &self,
    _rev: Rev,
    _room: &mut slates_hg::Admission,
  ) -> Result<Option<Cow<'_, [u8]>>, slates_hg::PastAdmission> {
    Ok(None)
  }

  fn manifest(
    &self,
    _node: &Node,
    _room: &mut slates_hg::Admission,
  ) -> Result<Option<Logged<'_>>, slates_hg::PastAdmission> {
    Ok(None)
  }

  fn file_entry(
    &self,
    _path: &[u8],
    _node: &Node,
  ) -> Option<slates_hg::serve::getbundle::FileEntry> {
    None
  }

  fn manifest_linked(&self, _position: u64) -> Option<slates_hg::serve::getbundle::Linked> {
    None
  }

  fn file_linked_from(
    &self,
    _from: (&[u8], u64),
  ) -> Option<(Vec<u8>, u64, slates_hg::serve::getbundle::Linked)> {
    None
  }

  fn holds_manifest(&self, _node: &Node) -> bool {
    false
  }

  fn serves_every_changeset(&self) -> bool {
    true
  }
}

/// `hg`'s store as [`Charging`], its owner shard naming a fetch's room of [`ROOM`] (`HgStores::fetch_turn`, what the
/// daemon's `crate::vcs_share::room` names).
#[derive(Clone, Copy)]
struct Roomy;

impl HgStores for Roomy {
  type Store<'s> = Charging;
  type Hold = RepositoryId;

  fn hold(&mut self, id: RepositoryId, _room: &mut slates_hg::Admission) -> Option<RepositoryId> {
    self.holds(id).then_some(id)
  }

  fn lend_held<R>(
    &mut self,
    hold: &RepositoryId,
    room: &mut slates_hg::Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    self.lend(*hold, room, step)
  }

  fn holds(&self, id: RepositoryId) -> bool {
    id == HG
  }

  fn lend<R>(
    &mut self,
    id: RepositoryId,
    room: &mut slates_hg::Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut slates_hg::Admission) -> R,
  ) -> Option<R> {
    (id == HG).then(|| step(&Charging, room))
  }

  fn fetch_turn(&self, _repository: RepositoryId) -> Option<(u64, u64)> {
    Some((ROOM, 0))
  }

  async fn push(
    &mut self,
    _id: RepositoryId,
    _pushing: Pushing<'_>,
    _room: &mut slates_hg::Admission,
  ) -> Option<Outcome> {
    None
  }
}

/// A-745 rule 2 for a whole answer (found by use: w-hg's r15 at 1d4909821, `hg clone -r default` of hg's own history
/// aborted `PastAdmission { asked: 179155, left: 85302 }`, its `lookup` reading each head's manifest for `.hgtags`
/// within what its request left of the edge's room). Do serve the owner's `lookup default` over a site whose request
/// room is smaller than one head's tag read, the store's owner naming a fetch's room past it. Expect `default` resolved
/// to its one changeset: a whole answer is admitted the room a fetch's turn is, never what its request's bytes left.
#[test]
fn a_lookup_is_answered_within_a_fetchs_room_not_its_requests() {
  let mut site = HgSite::new(
    REALM.to_owned(),
    TAG_READ / 2,
    Tokens,
    Held { rules: Vec::new() },
    Roomy,
  );
  let (fields, body) = exchanged(
    served(
      &mut site,
      "GET",
      "/hg?cmd=lookup",
      &["X-HgArg-1: key=default"],
    ),
    b"",
  );
  let hex: String = CHARGING_NODE
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  assert_eq!(
    (fields, String::from_utf8_lossy(&body).into_owned()),
    (media(hg_wire::MEDIA_TYPE_V1), format!("1 {hex}\n"))
  );
}

/// Red-team `rt1-hg-claude` (`wirefuzz.py` rows `unknown-cmd`, `empty-cmd`; AC-HG.9): do send unknown (`?cmd=rt_unknown`),
/// empty (`?cmd=` and bare `?cmd`), duplicate-ending-unknown (`?cmd=heads&cmd=rt_unknown`, `?cmd=heads&cmd=`), and
/// `POST ?cmd=rt_unknown` wire requests, alongside unauthenticated/unauthorized unknown commands, a browsing page
/// (`/hg`), an unheld store (`/bare?cmd=heads`), and duplicate-ending-known (`?cmd=rt_unknown&cmd=heads`). Expect
/// `400 Bad Request` for unknown or empty `cmd` (never `503`), while auth (`401`), policy (`403`), hgweb browsing pages
/// (`503`), and genuine unheld-store unavailability (`503`) keep their statuses.
#[test]
fn unknown_and_empty_wire_commands_are_refused_400_while_pages_and_unheld_stores_stay_503() {
  let mut open = site(vec![stranger_may(PolicyRight::Read)]);
  let mut strict = site(Vec::new());
  let cases: [StepCase; 11] = [
    (
      "open",
      "GET",
      "/hg?cmd=rt_unknown",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=heads&cmd=rt_unknown",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=heads&cmd=",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "POST",
      "/hg?cmd=rt_unknown",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=rt_unknown",
      &[],
      Some(Status::UNAUTHORIZED),
    ),
    (
      "strict",
      "GET",
      "/hg?cmd=rt_unknown",
      &[STRANGER_BEARER],
      Some(Status::FORBIDDEN),
    ),
    (
      "open",
      "GET",
      "/hg",
      &[OWNER_BEARER],
      Some(Status::SERVICE_UNAVAILABLE),
    ),
    (
      "open",
      "GET",
      "/bare?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::SERVICE_UNAVAILABLE),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=rt_unknown&cmd=heads",
      &[OWNER_BEARER],
      None,
    ),
  ];
  let (judged, expected): (Vec<_>, Vec<_>) = cases
    .into_iter()
    .map(|(which, method, target, fields, expected)| {
      let site = if which == "strict" {
        &mut strict
      } else {
        &mut open
      };
      let status = refused_status(site, method, target, fields);
      (
        (which, method, target, fields, status),
        (which, method, target, fields, expected),
      )
    })
    .unzip();
  assert_eq!(judged, expected);
}

/// Post-review blocker 2 (§4.17.3 piece 12, AC-HG.9): do send every stock Mercurial 7.2.4 hgweb
/// browsing view (`?cmd=changelog`, `?cmd=shortlog`, `?cmd=graph`, and the rest of
/// `webcommands.__all__` not intercepted by the wire protocol), alongside `?cmd=branches` (wire
/// command precedence per `wireprotoserver.handlewsgirequest`), unknown/empty commands
/// (`?cmd=rt_unknown`, `?cmd=`, `?cmd`), and auth/policy/404/405 precedence checks. Expect `503`
/// for stock hgweb views, `400` for unknown/empty `cmd`, served (`None`) for wire commands, and
/// preserved `401`/`403`/`404`/`405` precedence.
#[test]
fn stock_hgweb_view_commands_stay_503_while_unknown_and_empty_cmd_return_400() {
  let mut open = site(vec![stranger_may(PolicyRight::Read)]);
  let mut strict = site(Vec::new());
  let web_views = [
    "annotate",
    "archive",
    "bookmarks",
    "changelog",
    "changeset",
    "comparison",
    "diff",
    "file",
    "filediff",
    "filelog",
    "graph",
    "help",
    "log",
    "manifest",
    "rawfile",
    "rev",
    "shortlog",
    "static",
    "summary",
    "tags",
  ];
  for view in web_views {
    let target = format!("/hg?cmd={view}");
    assert_eq!(
      refused_status(&mut open, "GET", &target, &[OWNER_BEARER]),
      Some(Status::SERVICE_UNAVAILABLE),
      "stock hgweb view {target} must stay 503"
    );
  }
  let cases: [StepCase; 12] = [
    ("open", "GET", "/hg?cmd=branches", &[OWNER_BEARER], None),
    (
      "open",
      "GET",
      "/hg?cmd=rt_unknown",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=heads&cmd=changelog",
      &[OWNER_BEARER],
      Some(Status::SERVICE_UNAVAILABLE),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=changelog&cmd=rt_unknown",
      &[OWNER_BEARER],
      Some(Status::BAD_REQUEST),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=changelog&cmd=heads",
      &[OWNER_BEARER],
      None,
    ),
    (
      "open",
      "GET",
      "/hg?cmd=changelog",
      &[],
      Some(Status::UNAUTHORIZED),
    ),
    (
      "strict",
      "GET",
      "/hg?cmd=shortlog",
      &[STRANGER_BEARER],
      Some(Status::FORBIDDEN),
    ),
    (
      "open",
      "GET",
      "/nothing?cmd=graph",
      &[OWNER_BEARER],
      Some(Status::NOT_FOUND),
    ),
    (
      "open",
      "PUT",
      "/hg?cmd=heads",
      &[OWNER_BEARER],
      Some(Status::METHOD_NOT_ALLOWED),
    ),
    (
      "open",
      "GET",
      "/hg?cmd=unbundle",
      &[OWNER_BEARER],
      Some(Status::METHOD_NOT_ALLOWED),
    ),
  ];
  let (judged, expected): (Vec<_>, Vec<_>) = cases
    .into_iter()
    .map(|(which, method, target, fields, expected)| {
      let site = if which == "strict" {
        &mut strict
      } else {
        &mut open
      };
      let status = refused_status(site, method, target, fields);
      (
        (which, method, target, fields, status),
        (which, method, target, fields, expected),
      )
    })
    .unzip();
  assert_eq!(judged, expected);
}

/// Repositories stand-in whose unheld `bare` Mercurial repository failed recovery with `reason`.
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
    (id == BARE).then_some(self.reason)
  }
}

/// Asserts that `decided` is a proven `503 Service Unavailable` `Answer::RefuseWithBody` with
/// `text/plain; charset=utf-8`, `Cache-Control: no-cache`, and `"{reason}\n"`.
fn assert_hg_unrecovered<E>(decided: Decided<E>, expected_reason: &str) {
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
    panic!("expected immediate Answer::RefuseWithBody for unrecovered Mercurial repository");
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

/// A-945: Do: ask an unrecovered Mercurial repository (`bare`) for `GET /bare?cmd=heads` and
/// `POST /bare?cmd=unbundle` (with `Expect: 100-continue`), plus unauthenticated (`401`),
/// unauthorized (`403`), and disallowed wire methods (`HEAD /bare?cmd=capabilities` and
/// `DELETE /bare?cmd=heads`, per A-650's `WIRE_METHODS = "GET, POST"`).
/// Expect: authorized `GET`/`POST` wire requests return immediate `Answer::RefuseWithBody` (`503`,
/// `Content-Type: text/plain; charset=utf-8`, `Cache-Control: no-cache`, `"{reason}\n"`), while
/// `401`/`403`/`405` (including `HEAD` with `Allow: GET, POST`) stay bodyless `Answer::Refuse`
/// strictly ahead of `503`.
#[test]
fn an_unrecovered_hg_repository_returns_503_with_typed_refusal_body() {
  let reason = crate::vcs_store::ReplayRefused::Unlanded.diagnostic();
  let mut site = HgSite::new(
    REALM.to_owned(),
    ROOM,
    Tokens,
    UnrecoveredHeld {
      inner: Held { rules: Vec::new() },
      reason,
    },
    OneStore,
  );

  let get_heads = request("GET", "/bare?cmd=heads", &[OWNER_BEARER]);
  assert_hg_unrecovered(ready(site.answer(&head(&get_heads))), reason);

  let post_unbundle = request(
    "POST",
    "/bare?cmd=unbundle",
    &[OWNER_BEARER, "Content-Length: 4", "Expect: 100-continue"],
  );
  assert_hg_unrecovered(ready(site.answer(&head(&post_unbundle))), reason);

  let anon = request("GET", "/bare?cmd=heads", &[]);
  let stranger = request("GET", "/bare?cmd=heads", &[STRANGER_BEARER]);
  let head_caps = request("HEAD", "/bare?cmd=capabilities", &[OWNER_BEARER]);
  let bad_method = request("DELETE", "/bare?cmd=heads", &[OWNER_BEARER]);
  assert_eq!(
    (
      refusal(&ready(site.answer(&head(&anon)))).map(|(s, _)| s),
      refusal(&ready(site.answer(&head(&stranger)))).map(|(s, _)| s),
      refusal(&ready(site.answer(&head(&head_caps)))),
      refusal(&ready(site.answer(&head(&bad_method)))).map(|(s, _)| s),
    ),
    (
      Some(Status::UNAUTHORIZED),
      Some(Status::FORBIDDEN),
      Some((
        Status::METHOD_NOT_ALLOWED,
        vec![(b"Allow".to_vec(), b"GET, POST".to_vec())],
      )),
      Some(Status::METHOD_NOT_ALLOWED),
    )
  );
}

/// R1 P4 (`parse_fast_hg_small_request` Admission parity at tight `room`):
/// Do: construct `GET /hg?a&b&c&d&cmd=heads` whose raw path+query length (20 B) is far below
/// `route` / `hg_http::command`'s structural `Admission` charge (`path + field_bytes + 5 *
/// size_of::<(&[u8], &[u8])>()`), and test at `charge - 1` and `charge`.
/// Expect: at `charge - 1` both `route` (`414`) and `parse_fast_hg_small_request` (`None`) refuse;
/// at `charge` both succeed and agree with `head_small_wire_key`.
#[test]
fn parse_fast_hg_small_request_matches_admission_at_tight_room() {
  let raw = request("GET", "/hg?a&b&c&d&cmd=heads", &[OWNER_BEARER]);
  let parsed = head(&raw);
  let exact_room = u64::try_from(
    3usize
      .saturating_add(12)
      .saturating_add(5usize.saturating_mul(core::mem::size_of::<(&[u8], &[u8])>())),
  )
  .expect("room");
  assert!(
    20 < exact_room,
    "non-vacuity: raw length < structural charge"
  );
  assert_eq!(
    super::route(&parsed, exact_room - 1).err(),
    Some(Status::URI_TOO_LONG)
  );
  assert_eq!(
    super::parse_fast_hg_small_request(&parsed, exact_room - 1),
    None,
    "fast Hg parser must refuse when structural Admission charge exceeds room"
  );
  let routed = super::route(&parsed, exact_room).expect("exact room routes");
  let fast = super::parse_fast_hg_small_request(&parsed, exact_room)
    .expect("fast Hg parser admits at exact structural room");
  let key = super::head_small_wire_key(7, &routed.name, &parsed, exact_room)
    .expect("canonical wire key at exact room");
  assert_eq!(
    (fast.0, fast.1, fast.2),
    (key.repo_name.as_str(), key.cmd, key.args.as_slice())
  );
}

/// Builds a synthetic `Head` and verifies soundness + plain-subset completeness between
/// `parse_fast_hg_small_request` and canonical `route` + `head_small_wire_key`.
fn assert_hg_fast_parser_agrees(
  method: &[u8],
  framing: slates_http::head::Framing,
  path: &[u8],
  query: Option<&[u8]>,
  fields: Vec<(&[u8], &[u8])>,
  room: u64,
) {
  use super::hg_cache::WireCmd;

  let head = Head {
    method,
    target: slates_http::head::Target::Path { path, query },
    version: slates_http::head::Version::Http11,
    authority: Some(b"localhost"),
    fields,
    framing,
    coding: slates_http::head::Coding::Identity,
    keep_alive: true,
    expect_continue: false,
  };
  let ns = 42u64;
  let fast = super::parse_fast_hg_small_request(&head, room);
  let routed = super::route(&head, room).ok();
  let canonical = routed
    .as_ref()
    .filter(|r| !r.name.is_empty())
    .and_then(|r| super::head_small_wire_key(ns, &r.name, &head, room));
  if let Some((repo, cmd, args)) = fast {
    assert!(
      super::wire_request(&head, room),
      "fast Hg hit must satisfy wire_request"
    );
    let key = canonical.expect("fast Hg parser admitted a request canonical refused");
    assert_eq!(
      (repo, cmd, args),
      (key.repo_name.as_str(), key.cmd, key.args.as_slice())
    );
    return;
  }
  let plain_eligible = method == b"GET"
    && framing == slates_http::head::Framing::None
    && query.is_some_and(|q| !q.contains(&b'%') && !q.contains(&b'+'))
    && !path.contains(&b'%')
    && !path.contains(&b'+')
    && !head.fields.iter().any(|(name, _)| {
      name
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"x-hg"))
    });
  if plain_eligible
    && let Some(key) = canonical
    && key.cmd != WireCmd::Batch
  {
    panic!("fast Hg parser missed plain eligible small request: {key:?}");
  }
}

fn hg_query_piece_from_idx(idx: u8) -> &'static [u8] {
  const PIECES: [&[u8]; 21] = [
    b"cmd=heads",
    b"cmd=capabilities",
    b"cmd=branchmap",
    b"cmd=listkeys",
    b"cmd=batch",
    b"cmd=known",
    b"cmd=unbundle",
    b"cmd=%68eads",
    b"cmd=",
    b"cmd",
    b"namespace=bookmarks",
    b"namespace=phases",
    b"namespace=a+b",
    b"namespace=a%20b",
    b"namespace=",
    b"namespace",
    b"cmds=heads+",
    b"a=1",
    b"k",
    b"x=y=z",
    b"",
  ];
  PIECES[usize::from(idx) % PIECES.len()]
}

fn hg_path_from_idx(idx: u8) -> &'static [u8] {
  const PATHS: [&[u8]; 8] = [
    b"/hg",
    b"/hg/",
    b"//org/repo//",
    b"/",
    b"/repo%20name",
    b"/repo+name",
    b"/bad%2fname",
    &[b'/', 0xff, b'a'],
  ];
  PATHS[usize::from(idx) % PATHS.len()]
}

proptest::proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config {
    cases: slates_test_seeds::cases(if cfg!(miri) { 4 } else { 256 }),
    ..proptest::test_runner::Config::default()
  }))]

  /// R1 P5 (differential oracle: `parse_fast_hg_small_request` == `route` + `head_small_wire_key`
  /// across arbitrary methods, framing, paths, duplicate/empty params, `X-Hg*` headers,
  /// percent-encoding, and tight `room` limits).
  #[test]
  fn parse_fast_hg_small_request_matches_canonical_wire_key_proptest(
    method_idx in 0u8..3,
    framing_idx in 0u8..4,
    path_idx in 0u8..8,
    has_query in proptest::bool::ANY,
    piece_idxs in proptest::collection::vec(0u8..21, 0..8),
    header_idx in 0u8..4,
    tight_room in proptest::bool::ANY,
    raw_room in 0u64..=512,
  ) {
    let method: &[u8] = match method_idx {
      0 => b"GET",
      1 => b"POST",
      _ => b"HEAD",
    };
    let framing = match framing_idx {
      0 => slates_http::head::Framing::None,
      1 => slates_http::head::Framing::Length(0),
      2 => slates_http::head::Framing::Length(4),
      _ => slates_http::head::Framing::Chunked,
    };
    let path = hg_path_from_idx(path_idx);
    let pieces: Vec<&[u8]> = piece_idxs.into_iter().map(hg_query_piece_from_idx).collect();
    let joined = pieces.join(&b'&');
    let query = has_query.then_some(joined.as_slice());
    let fields: Vec<(&[u8], &[u8])> = match header_idx {
      0 => vec![(b"Host", b"localhost")],
      1 => vec![(b"Host", b"localhost"), (b"X-HgArg-1", b"namespace=phases")],
      2 => vec![(b"Host", b"localhost"), (b"x-hgproto-1", b"0.1 0.2")],
      _ => vec![(b"Host", b"localhost"), (b"X-HgArgs-Post", b"0")],
    };
    let room = if tight_room { raw_room } else { 1u64 << 20 };
    assert_hg_fast_parser_agrees(method, framing, path, query, fields, room);
  }
}
