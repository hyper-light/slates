//! git's site on the HTTP edge (A-625 part 2; §4.17.2 "Transports" item 1 and "Access"): each request's head routed as
//! `git http-backend` routes it (`slates_git::http`, A-595), its credentials proved to a principal of §4.13 by an
//! authenticator ([`Authenticator`]), its repository found ([`Repositories`]), the principal's reach of it decided by the
//! repository's policy (`crate::vcs_policy::reaches`, A-597, A-622), and its service started ([`GitServices`]).
//!
//! **The order**, each refusal with its status and the three cache fields `http-backend` sends on every answer:
//! 1. The route. A path, method, service or content type `http-backend` refuses is refused as it refuses it, whoever
//!    asks: its syntax names no repository, so a client learns its mistake without credentials.
//! 2. The credentials. None, another scheme, or a credential that proves no principal (none held under its hash, past
//!    its expiry, a revoked consumer's, an SSH key's) is `401` with the edge's challenges, Basic's first and then
//!    Bearer's, on every connection (RFC 9110 §11.6.1: "A server generating a 401 (Unauthorized) response MUST send a
//!    WWW-Authenticate header field containing at least one challenge"; A-686: Basic is taken on the loopback cleartext
//!    edge as over TLS, `slates_http_edge::credential`'s module doc); a repeated or malformed `Authorization` is `400`;
//!    a credential record that did not answer is `503`. Nothing about a repository is answered to a client that has
//!    proved no one. The proof is the credential record's (`crate::credentials`, A-625 part 3).
//! 3. The repository. A name another shard's partition holds moves the connection there whole, its head undecided, and
//!    the head is decided again where the repository lives ([`Answer::Move`]; main's ruling, 2026-11-19, as the NFS
//!    export moves a mount's connection, §4.6), so its every step lends the store on its own shard. There, none of that
//!    name, or one of another tool, is `404` (§4.17.2: "No repository is `404`").
//! 4. The policy. A principal the repository's policy lets reach it for none of the service's rights is `403`
//!    (gitprotocol-http: "If there is a repository at `$GIT_URL`, but access is not currently permitted, the server MUST
//!    respond with the `403 Forbidden` HTTP status code"). upload-pack asks to read; receive-pack, its advertisement too,
//!    asks to submit, rewrite or delete, any of which a push may do. The gate admits a principal some rule lets reach the
//!    repository; which refs it then sees or changes is each ref's verdict, the service's (`vcs_policy::admit` for a
//!    push).
//! 5. The service. One whose server half has not landed, or whose repository's store is not held here, is `503` (RFC
//!    9110 §15.6.4: "the server is currently unable to handle the request"); when the repository failed recovery, the
//!    `503` carries a typed `text/plain; charset=utf-8` recovery diagnostic immediately at the head before `100 Continue`
//!    (A-945, [`Answer::RefuseWithBody`]). upload-pack is served from a repository's
//!    store by [`upload`] (A-640 part 2, A-625 part 3), the store lent from the owner shard's map a step at a time and
//!    the refs lent those the principal may read (A-682); receive-pack by [`receive`] through the push driver on the
//!    repository's owner shard (A-654 parts 2 and 3). [`Halves`] serves each from its own half. A service that cannot
//!    start its push is refused as its driver says: the repository gone `404`, its policy unreadable `500`, its
//!    advertisement unwritable `500`.
//!
//! Every refusal of steps 2 to 5 is typed ([`Refused`]) and counted under its kind in the shard's status counters.
//!
//! A served request is `200` with the service's content type and the cache fields, in `http-backend`'s order
//! (`slates_git::http::reply_fields`), its body the advertisement's `# service=` prelude for protocols v0 and v1
//! (gitprotocol-http: the first line "MUST be `# service=$servicename`") and then what the service writes.
//!
//! **Names.** A repository is the one whose name is the URL's repository path exactly, decoded and without its leading
//! slash (`slates_git::http::route`): a client reaches `name` at `/name/info/refs`, and one named `name.git` at
//! `/name.git/info/refs`. No second spelling is tried.
//!
//! **Git LFS** (A-629; §4.17.2 "Large files"): a request under `<repo>/info/lfs`, the LFS server URL git-lfs derives
//! from a remote (`<remote>.git/info/lfs` for a remote not ending `.git`, so a repository named without `.git` is reached
//! at its name with `.git` too, where no repository has that name: [`GitSite::lfs_named`]), is routed by
//! `slates_git::lfs::serve::route` (the batch API, the locks API and the basic adapter's
//! transfers this server hands out) and taken in the same order: its route refused whoever asks (`405` with `Allow`,
//! `400`, `414`, `415`, `406`), a request naming no authority `400`; its credentials, a `401` naming each challenge in
//! `LFS-Authenticate` too, as `slates_git::lfs::serve` answers one (A-629 part 1); its repository, moved to its shard
//! or `404`; the policy's gate for LFS's rights (a download or a listing reads, an upload or a lock submits, another's
//! lock rewrites; [`LFS_RIGHTS`]), else `403`; an unrecovered repository refused immediately `503` with its typed
//! recovery diagnostic before `100 Continue` (A-945, [`Answer::RefuseWithBody`]); and its service ([`LfsService`]),
//! `503` for an endpoint the site's service does not serve (every one, on a site without a service). Each endpoint's own right on the ref it names is
//! the answer's (`crate::lfs::LfsAccess`). A served LFS request decides its status after its body
//! (`StatusMode::AfterBody`, main's ruling, 2026-11-19): its body is kept whole within the request's room, which the
//! engine's admission already bounds, and answered once it ends, with the status, fields and body the service decided,
//! its hrefs under the authority the request named, and its actions expiring with the bearer token that asked
//! ([`Proven`]).

use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord, VcsTool};
use slates_git::http::{self, Field, Reply, Route, Service, Version};
use slates_git::lfs::Timestamp;
use slates_git::lfs::serve::{self as lfs_serve, Endpoint, RouteRefused, Routed};
use slates_http::Admission;
use slates_http::head::{Framing, Head, Target, Version as HttpVersion, media_type};
use slates_http::percent::{self, Plus};
use slates_http::reply::Status;
use slates_http_edge::connection::{Fields, StaticFields, StatusMode};
use slates_http_edge::credential::{self, Credential, CredentialRefused};

use super::{Answer, ClientGone, Decided, Exchange, Failed, FastPrepared, RouteStage, Site};
use crate::lfs::LfsCall;
use crate::vcs_policy::{self, Right};

/// Format: `http-backend`'s static reply fields for `git-upload-pack` advertisements (matches
/// `slates_git::http::reply_fields(Reply::Advertisement(Service::UploadPack))` byte-for-byte).
pub(crate) const UPLOAD_ADV_FIELDS: StaticFields = &[
  (b"Expires", b"Fri, 01 Jan 1980 00:00:00 GMT"),
  (b"Pragma", b"no-cache"),
  (b"Cache-Control", b"no-cache, max-age=0, must-revalidate"),
  (
    b"Content-Type",
    b"application/x-git-upload-pack-advertisement",
  ),
];

/// Format: `http-backend`'s static reply fields for `git-upload-pack` results (matches
/// `slates_git::http::reply_fields(Reply::Result(Service::UploadPack))` byte-for-byte).
pub(crate) const UPLOAD_RES_FIELDS: StaticFields = &[
  (b"Expires", b"Fri, 01 Jan 1980 00:00:00 GMT"),
  (b"Pragma", b"no-cache"),
  (b"Cache-Control", b"no-cache, max-age=0, must-revalidate"),
  (b"Content-Type", b"application/x-git-upload-pack-result"),
];

/// Format: expected request `Content-Type` essence for `POST /git-upload-pack`.
const UPLOAD_PACK_REQUEST_TYPE: &[u8] = b"application/x-git-upload-pack-request";

/// Format: exact `info/refs` query selecting `git-upload-pack` advertisements.
const UPLOAD_PACK_SERVICE_QUERY: &[u8] = b"service=git-upload-pack";

/// Format: bytes a percent-escape in a Git HTTP/LFS path may not decode to (slash or NUL).
const PATH_REFUSED: &[u8] = b"/\0";
/// Format: trailing segment pair separating repository name from Git LFS endpoints.
const LFS_SUFFIX: &[u8] = b"/info/lfs";

/// The rights a principal must hold on some name of a repository for Git LFS to answer it at all (the module doc): a
/// download or a listing reads, an upload, a lock or a verification submits, releasing another's lock rewrites
/// (`crate::lfs::LfsAccess`).
const LFS_RIGHTS: &[Right] = &[Right::Read, Right::Submit, Right::Rewrite];

/// Format: the field a `405` names its methods in (RFC 9110 §10.2.1).
const ALLOW: &[u8] = b"Allow";

/// Format: the field `slates_git::lfs::serve` names a `401`'s challenge in, beside `WWW-Authenticate` (A-629 part 1).
const LFS_AUTHENTICATE: &[u8] = b"LFS-Authenticate";

/// Format: nanoseconds in a second, the credential record's unit against an LFS action's.
const NS_PER_SECOND: u64 = 1_000_000_000;

pub(crate) mod cache;
pub(crate) mod cache_wire;
mod receive;
pub(crate) mod upload;

pub(crate) use receive::{ReceiveServices, ShardLender, ThisShard};
pub(crate) use upload::{StoreLender, UploadServices};

/// What a request's credential proved (§4.13; A-625 part 3): its principal, and the expiry an LFS action carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Proven {
  /// The principal.
  pub(crate) principal: Principal,
  /// The credential's expiry on the wall clock (nanoseconds since the Unix epoch), for a bearer token that has one:
  /// what an LFS action's `expires_at` carries (A-629). None for Basic, whose transfers authenticate as their batch did,
  /// and for a token that never expires.
  pub(crate) bearer_expires_ns: Option<u64>,
}

/// Why a credential proved no one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unproven {
  /// No credential is held under its hash.
  Unknown,
  /// It is past its expiry.
  Expired,
  /// It is an enrolled consumer's, and a human revoked the consumer (§4.13: "every later effect refuses").
  Revoked,
  /// Its hash names an SSH key, which proves no one over HTTP.
  NotAToken,
  /// The partition its hash routes to did not answer.
  Unanswered,
}

/// What a request's credential proved alongside an optional generation-validated edge cache lease
/// enabling 0 ns keep-alive re-validation without re-hashing the token.
#[derive(Clone, Debug)]
pub(crate) struct ProvenTracked {
  /// The proven principal and optional bearer expiry.
  pub(crate) proven: Proven,
  /// Generation-validated edge cache lease, present when proved against a live `EdgeCache`.
  pub(crate) lease: Option<cache::CredentialLease>,
  /// Whether this proof was satisfied from the shard's L1 credential cache without crossing shards.
  pub(crate) from_l1: bool,
}

impl ProvenTracked {
  /// Wraps `proven` without a keep-alive cache lease (mock authenticators or uncached paths).
  pub(crate) fn untracked(proven: Proven) -> Self {
    Self {
      proven,
      lease: None,
      from_l1: false,
    }
  }
}

/// What proves a request's credentials to a principal (§4.13): the token a Basic credential carries as its password, or a
/// bearer token, looked up in the credential record (`crate::credentials`).
pub(crate) trait Authenticator {
  /// What `credential` proves.
  async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven>;

  /// What `credential` proves, along with an optional generation-validated edge cache lease.
  async fn prove_tracked(&self, credential: &Credential) -> Result<ProvenTracked, Unproven> {
    self.prove(credential).await.map(ProvenTracked::untracked)
  }
}

/// Where a repository's name lives (§4.17.1: a name is unique on the partition a stable hash of it chooses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Located {
  /// On this shard.
  Here,
  /// On runtime shard `shard`, where the connection moves.
  Elsewhere(u16),
}

/// Where a repository this node holds but no longer owns went (A-921 part 2): a takeover moved it while this node was
/// taken over, and admitted again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Elsewhere {
  /// Its owner's edge, as it announced it (A-925): the base a request's path and query follow (`scheme://host:port`).
  Edge(String),
  /// Its owner, found, which announced no edge a client reaches: named by member id.
  Owner(slates_db::HostId),
  /// No owner claimed it within the lookup's budget (`OwnerUnreachable`): moved, its owner unknown here.
  Unknown,
}

/// Pre-validated Mercurial small-cache lookup result returned by [`Repositories::try_hg_fast_lookup`]
/// inside a single `ShardState` borrow so warm keep-alive `GET` replies make zero allocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HgFastReady {
  /// Daemon cache namespace (`daemon_namespace`).
  pub(crate) namespace: u64,
  /// Whether this shard authoritatively owns the repository (for `ensure_shared_small_ref`).
  pub(crate) is_owner: bool,
  /// Pre-validated O(1) slot handle into `HG_SMALL_CACHE`.
  pub(crate) handle: super::hg_cache::SmallFastHandle,
}

/// Where a repository is found by its name.
pub(crate) trait Repositories {
  /// Where the repository named `name` authoritatively lives.
  fn locate(&self, name: &str) -> Located;
  /// The repository named `name` on this shard, if one is.
  fn find(&self, name: &str) -> Option<RepositoryRecord>;
  /// Whether this repository view is backed by the daemon's live shard `EdgeCache` and may serve
  /// zero-allocation cached Git reads directly via [`cache::fast_info_refs_bytes`] and
  /// [`cache::prepare_fast_ls_refs`].
  fn supports_fast_git_cache(&self) -> bool {
    false
  }
  /// Validates and counts one warm Mercurial small-cache hit in a single `ShardState` borrow
  /// (owner existence, tool, yield state, store hold, policy, and `HG_WIRE_CACHE_HITS`), returning
  /// an O(1) [`HgFastReady`] handle without cloning `RepositoryRecord` or allocating.
  fn try_hg_fast_lookup(
    &self,
    _repo_name: &str,
    _cmd: super::hg_cache::WireCmd,
    _args: &[u8],
    _principal: &Principal,
  ) -> Option<HgFastReady> {
    None
  }
  /// Whether a fresh read-anywhere Git smart HTTP cache snapshot is available for `name` on this
  /// shard. Strictly for Git smart HTTP `upload-pack` reads; never consulted by SSH, Mercurial,
  /// Subversion, Git `receive-pack`, or Git LFS.
  fn has_fresh_git_read_cache(&self, _name: &str) -> bool {
    false
  }
  /// The cached [`RepositoryRecord`] for `name` when serving a Git smart HTTP `upload-pack` read
  /// off-owner from a fresh edge cache snapshot.
  fn cached_git_read_record(&self, _name: &str) -> Option<RepositoryRecord> {
    None
  }
  /// Where `repository` went, where this node holds it but no longer owns it (A-921 part 2); `None` where it serves it.
  fn elsewhere(
    &self,
    _repository: &RepositoryRecord,
  ) -> impl std::future::Future<Output = Option<Elsewhere>> {
    std::future::ready(None)
  }
  /// Whether a takeover moved `repository` from this node (A-921 part 2), asked without the owner's lookup: the SSH
  /// edge's synchronous dispatch refuses it typed, never serving the stale copy.
  fn moved_here(&self, _repository: &RepositoryRecord) -> bool {
    false
  }
  /// Why repository `id`'s store failed recovery on this shard, if it did: defaults to querying the
  /// current shard's `VcsStores::unrecovered` map (returning `None` off a shard thread).
  fn unrecovered(&self, id: RepositoryId) -> Option<&'static str> {
    crate::vcs_store::unrecovered_reason(id)
  }
}

/// Why git's site refused a request, by kind: each answered with its status and counted under its name (A-625 part 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
  /// No credentials, or a scheme other than Basic and Bearer: `401`.
  NoCredentials,
  /// An `Authorization` field repeated or broken: `400`.
  MalformedCredentials,
  /// A credential that proved no one: `401`, or `503` when its record did not answer.
  Unproven(Unproven),
  /// No git repository of that name: `404`.
  NoRepository,
  /// The repository's policy lets the principal reach it for none of the service's rights: `403`.
  Forbidden,
  /// The repository's policy cannot be read: `500`.
  Unreadable,
  /// The service's server half, or the repository's store, is not here: `503`.
  Unavailable,
  /// The advertisement, its prelude or the service's own, could not be written: `500`.
  Unwritable,
}

impl Refused {
  /// The status it is answered with.
  pub(crate) fn status(self) -> Status {
    match self {
      Refused::NoCredentials
      | Refused::Unproven(
        Unproven::Unknown | Unproven::Expired | Unproven::Revoked | Unproven::NotAToken,
      ) => Status::UNAUTHORIZED,
      Refused::MalformedCredentials => Status::BAD_REQUEST,
      Refused::Unproven(Unproven::Unanswered) | Refused::Unavailable => Status::SERVICE_UNAVAILABLE,
      Refused::NoRepository => Status::NOT_FOUND,
      Refused::Forbidden => Status::FORBIDDEN,
      Refused::Unreadable | Refused::Unwritable => Status::INTERNAL_SERVER_ERROR,
    }
  }

  /// Format: the counter it is counted under in the shard's status report.
  pub(crate) fn counter(self) -> &'static str {
    match self {
      Refused::NoCredentials => "vcs_http.git.no_credentials",
      Refused::MalformedCredentials => "vcs_http.git.malformed_credentials",
      Refused::Unproven(Unproven::Unknown) => "vcs_http.git.unknown_credential",
      Refused::Unproven(Unproven::Expired) => "vcs_http.git.expired_credential",
      Refused::Unproven(Unproven::Revoked) => "vcs_http.git.revoked_consumer",
      Refused::Unproven(Unproven::NotAToken) => "vcs_http.git.not_a_token",
      Refused::Unproven(Unproven::Unanswered) => "vcs_http.git.credentials_unanswered",
      Refused::NoRepository => "vcs_http.git.no_repository",
      Refused::Forbidden => "vcs_http.git.forbidden",
      Refused::Unreadable => "vcs_http.git.policy_unreadable",
      Refused::Unavailable => "vcs_http.git.unavailable",
      Refused::Unwritable => "vcs_http.git.unwritable",
    }
  }
}

/// What a decided request starts its service with.
pub(crate) struct Start<'a> {
  /// The repository.
  pub(crate) repository: &'a RepositoryRecord,
  /// Who asks.
  pub(crate) principal: &'a Principal,
  /// The service.
  pub(crate) service: Service,
  /// The protocol version asked for.
  pub(crate) version: Version,
  /// Whether the request asks for the service's advertisement (`GET info/refs`) rather than serves its request
  /// (`POST`).
  pub(crate) advertise: bool,
  /// Whether the HTTP response defers status until `body_end` (`StatusMode::Streamed`) and may
  /// emit an exact `Content-Length` (`false` on A-722 `StatusMode::AtHead` chunked POSTs and
  /// `git-receive-pack`, keeping side-band keepalives and band-3 `ABORT` packets intact).
  pub(crate) allow_fixed_reply: bool,
}

/// Why a service did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServiceRefused {
  /// The service's server half has not landed, or the repository's store is not here: `503`.
  Unavailable,
  /// The repository is gone, or serves another tool, by the time its service starts: `404`.
  NoRepository,
  /// The repository's policy cannot be read: `500`.
  Unreadable,
  /// The service's advertisement could not be written: `500`.
  Unwritable,
}

impl ServiceRefused {
  /// The site's refusal it is answered and counted as.
  fn kind(self) -> Refused {
    match self {
      ServiceRefused::Unavailable => Refused::Unavailable,
      ServiceRefused::NoRepository => Refused::NoRepository,
      ServiceRefused::Unreadable => Refused::Unreadable,
      ServiceRefused::Unwritable => Refused::Unwritable,
    }
  }
}

/// git's two services behind the site: upload-pack (fetch and clone) and receive-pack (push).
pub(crate) trait GitServices {
  /// The exchange a started service runs.
  type Exchange: Exchange;
  /// Starts the service `start` names, or refuses it.
  fn start(&mut self, start: &Start<'_>) -> Result<Self::Exchange, ServiceRefused>;
  /// Starts an upload-pack exchange on a non-owner shard using the read-anywhere edge cache,
  /// forwarding cache misses to `owner_shard`.
  fn start_remote(
    &mut self,
    _owner_shard: u16,
    _start: &Start<'_>,
  ) -> Result<Self::Exchange, ServiceRefused> {
    Err(ServiceRefused::Unavailable)
  }
}

/// git's two services, each from its own half: upload-pack's from `upload`, receive-pack's from `receive` (A-654 part
/// 3), so each half is built and replaced on its own.
#[derive(Clone, Debug)]
pub(crate) struct Halves<U, R> {
  /// upload-pack's half.
  upload: U,
  /// receive-pack's half.
  receive: R,
}

impl<U, R> Halves<U, R> {
  /// upload-pack from `upload`, receive-pack from `receive`.
  pub(crate) fn new(upload: U, receive: R) -> Self {
    Self { upload, receive }
  }
}

/// The exchange of the half a request started.
pub(crate) enum HalfExchange<U, R> {
  /// upload-pack's.
  Upload(U),
  /// receive-pack's.
  Receive(R),
}

impl<U: Exchange, R: Exchange> Exchange for HalfExchange<U, R> {
  fn body_room(&self) -> Option<u64> {
    match self {
      HalfExchange::Upload(upload) => upload.body_room(),
      HalfExchange::Receive(receive) => receive.body_room(),
    }
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    match self {
      HalfExchange::Upload(upload) => upload.body(run).await,
      HalfExchange::Receive(receive) => receive.body(run).await,
    }
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    match self {
      HalfExchange::Upload(upload) => upload.body_end(gone).await,
      HalfExchange::Receive(receive) => receive.body_end(gone).await,
    }
  }

  fn head_fields_complete(&self) -> bool {
    match self {
      HalfExchange::Upload(upload) => upload.head_fields_complete(),
      HalfExchange::Receive(receive) => receive.head_fields_complete(),
    }
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    match self {
      HalfExchange::Upload(upload) => upload.fixed_reply_len(),
      HalfExchange::Receive(receive) => receive.fixed_reply_len(),
    }
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    match self {
      HalfExchange::Upload(upload) => upload.fixed_reply_slices(),
      HalfExchange::Receive(receive) => receive.fixed_reply_slices(),
    }
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    match self {
      HalfExchange::Upload(upload) => upload.reply_fields().await,
      HalfExchange::Receive(receive) => receive.reply_fields().await,
    }
  }

  fn interim(&mut self, out: &mut Vec<u8>) {
    match self {
      HalfExchange::Upload(upload) => upload.interim(out),
      HalfExchange::Receive(receive) => receive.interim(out),
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self {
      HalfExchange::Upload(upload) => upload.reply(out, gone).await,
      HalfExchange::Receive(receive) => receive.reply(out, gone).await,
    }
  }

  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    match self {
      HalfExchange::Upload(upload) => upload.reply_into(scratch, gone, emit).await,
      HalfExchange::Receive(receive) => receive.reply_into(scratch, gone, emit).await,
    }
  }

  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    if let HalfExchange::Upload(upload) = self {
      upload.sent(sent);
    }
  }

  fn body_overdue(&mut self) {
    match self {
      HalfExchange::Upload(upload) => upload.body_overdue(),
      HalfExchange::Receive(receive) => receive.body_overdue(),
    }
  }

  fn reply_overdue(&mut self) {
    match self {
      HalfExchange::Upload(upload) => upload.reply_overdue(),
      HalfExchange::Receive(receive) => receive.reply_overdue(),
    }
  }
}

impl<U: GitServices, R: GitServices> GitServices for Halves<U, R> {
  type Exchange = HalfExchange<U::Exchange, R::Exchange>;

  fn start(&mut self, start: &Start<'_>) -> Result<Self::Exchange, ServiceRefused> {
    match start.service {
      Service::UploadPack => self.upload.start(start).map(HalfExchange::Upload),
      Service::ReceivePack => self.receive.start(start).map(HalfExchange::Receive),
    }
  }

  fn start_remote(
    &mut self,
    owner_shard: u16,
    start: &Start<'_>,
  ) -> Result<Self::Exchange, ServiceRefused> {
    match start.service {
      Service::UploadPack => self
        .upload
        .start_remote(owner_shard, start)
        .map(HalfExchange::Upload),
      Service::ReceivePack => Err(ServiceRefused::Unavailable),
    }
  }
}

/// A served request's exchange: the advertisement's prelude first, when it has one, then the service's.
pub(crate) struct GitExchange<E> {
  /// The prelude not yet given: `# service=<service>` and a flush for v0 and v1, nothing else.
  prelude: Vec<u8>,
  /// The service's exchange.
  service: E,
}

impl<E: Exchange> Exchange for GitExchange<E> {
  fn body_room(&self) -> Option<u64> {
    self.service.body_room()
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    self.service.body(run).await
  }

  fn head_fields_complete(&self) -> bool {
    self.service.head_fields_complete()
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    let body_len = self.service.fixed_reply_len()?;
    u64::try_from(self.prelude.len())
      .ok()?
      .checked_add(body_len)
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    let (first, second) = self.service.fixed_reply_slices()?;
    if self.prelude.is_empty() {
      Some((first, second))
    } else if second.is_empty() {
      Some((self.prelude.as_slice(), first))
    } else {
      None
    }
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    self.service.body_end(gone).await
  }

  fn interim(&mut self, out: &mut Vec<u8>) {
    // An advertisement's prelude goes first, with its reply; a result has none.
    if self.prelude.is_empty() {
      self.service.interim(out);
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    if !self.prelude.is_empty() {
      out.append(&mut self.prelude);
      return Ok(true);
    }
    self.service.reply(out, gone).await
  }

  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    if !self.prelude.is_empty() {
      let prelude = std::mem::take(&mut self.prelude);
      emit(&prelude);
      return Ok(true);
    }
    self.service.reply_into(scratch, gone, emit).await
  }

  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    self.service.sent(sent);
  }

  fn body_overdue(&mut self) {
    self.service.body_overdue();
  }

  fn reply_overdue(&mut self) {
    self.service.reply_overdue();
  }
}

/// Git LFS behind git's site (the module doc): what answers an LFS request the site has routed, proved and found the
/// repository of here, once its body is read whole. The daemon's answers on the repository's owner shard
/// (`crate::lfs::answer`, A-629 part 2b-ii).
pub(crate) trait LfsService {
  /// Whether it serves `endpoint`: the site answers one it does not `503` at its head, its body never read.
  fn serves(&self, endpoint: &Endpoint) -> bool;
  /// The answer to `call`.
  fn answer(&mut self, call: &LfsCall<'_>) -> lfs_serve::Answer;
}

/// A site's LFS service where it has none: it serves no endpoint, so it is never asked for an answer.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NoLfs;

impl LfsService for NoLfs {
  fn serves(&self, _endpoint: &Endpoint) -> bool {
    false
  }

  fn answer(&mut self, _call: &LfsCall<'_>) -> lfs_serve::Answer {
    lfs_serve::Answer {
      status: Status::SERVICE_UNAVAILABLE,
      kind: lfs_serve::Kind::Empty,
      challenge: None,
      body: Vec::new(),
    }
  }
}

/// An LFS request's exchange (the module doc): its body kept whole, then its service's answer, whose status and fields
/// the reply's head carries and whose body is the reply.
pub(crate) struct LfsExchange<L> {
  /// The service that answers it.
  service: L,
  /// What its route found.
  routed: Routed,
  /// Its query, without the `?`.
  query: Vec<u8>,
  /// The principal its credentials proved.
  principal: Principal,
  /// When that credential expires: its actions' expiry.
  credential_expiry: Option<Timestamp>,
  /// The scheme the client reached the server by.
  scheme: &'static str,
  /// The authority it named (`Host`).
  authority: String,
  /// The bytes its answer may build: the edge's request room.
  room: u64,
  /// Its body as it comes, bounded by the engine's admission to the request's room.
  body: Vec<u8>,
  /// The service's answer, once the body has ended; its body taken as the reply.
  answer: Option<lfs_serve::Answer>,
}

impl<L: LfsService> Exchange for LfsExchange<L> {
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    // The engine's admission bounds the body by the request's room; memory that cannot be had is the server's failure.
    self
      .body
      .try_reserve(run.len())
      .map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
    self.body.extend_from_slice(run);
    Ok(())
  }

  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
    let body = std::mem::take(&mut self.body);
    let call = LfsCall {
      routed: &self.routed,
      query: &self.query,
      body: &body,
      principal: Some(&self.principal),
      credential_expiry: self.credential_expiry,
      challenge: None,
      origin: (self.scheme, &self.authority),
      request_id: None,
      room: self.room,
    };
    self.answer = Some(self.service.answer(&call));
    Ok(())
  }

  fn reply_status(&self) -> Status {
    // The body's end always leaves an answer; a reply asked without one fails as the server's.
    self
      .answer
      .as_ref()
      .map_or(Status::INTERNAL_SERVER_ERROR, |answer| answer.status)
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    self
      .answer
      .as_ref()
      .and_then(|answer| u64::try_from(answer.body.len()).ok())
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    self
      .answer
      .as_ref()
      .map(|answer| (answer.body.as_slice(), &[][..]))
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    let fields = self.answer.as_ref().map(|answer| {
      let fields = answer.fields();
      fields
        .iter()
        .map(|(name, value)| (name.to_vec(), value.to_vec()))
        .collect()
    });
    Ok(fields.unwrap_or_default())
  }

  async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    if let Some(mut answer) = self.answer.take() {
      out.append(&mut answer.body);
    }
    Ok(false)
  }
}

/// What git's site serves a request with: one of git's services, or Git LFS.
pub(crate) enum SiteExchange<E, L> {
  /// git's service.
  Git(GitExchange<E>),
  /// Git LFS, boxed: its exchange is by far the larger.
  Lfs(Box<LfsExchange<L>>),
}

impl<E: Exchange, L: LfsService> Exchange for SiteExchange<E, L> {
  fn body_room(&self) -> Option<u64> {
    match self {
      SiteExchange::Git(git) => git.body_room(),
      SiteExchange::Lfs(lfs) => lfs.body_room(),
    }
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    match self {
      SiteExchange::Git(git) => git.body(run).await,
      SiteExchange::Lfs(lfs) => lfs.body(run).await,
    }
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    match self {
      SiteExchange::Git(git) => git.body_end(gone).await,
      SiteExchange::Lfs(lfs) => lfs.body_end(gone).await,
    }
  }

  fn reply_status(&self) -> Status {
    match self {
      SiteExchange::Git(git) => git.reply_status(),
      SiteExchange::Lfs(lfs) => lfs.reply_status(),
    }
  }

  fn head_fields_complete(&self) -> bool {
    match self {
      SiteExchange::Git(git) => git.head_fields_complete(),
      SiteExchange::Lfs(lfs) => lfs.head_fields_complete(),
    }
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    match self {
      SiteExchange::Git(git) => git.fixed_reply_len(),
      SiteExchange::Lfs(lfs) => lfs.fixed_reply_len(),
    }
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    match self {
      SiteExchange::Git(git) => git.fixed_reply_slices(),
      SiteExchange::Lfs(lfs) => lfs.fixed_reply_slices(),
    }
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    match self {
      SiteExchange::Git(git) => git.reply_fields().await,
      SiteExchange::Lfs(lfs) => lfs.reply_fields().await,
    }
  }

  fn interim(&mut self, out: &mut Vec<u8>) {
    if let SiteExchange::Git(git) = self {
      git.interim(out);
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self {
      SiteExchange::Git(git) => git.reply(out, gone).await,
      SiteExchange::Lfs(lfs) => lfs.reply(out, gone).await,
    }
  }

  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    match self {
      SiteExchange::Git(git) => git.reply_into(scratch, gone, emit).await,
      SiteExchange::Lfs(lfs) => lfs.reply_into(scratch, gone, emit).await,
    }
  }

  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    if let SiteExchange::Git(git) = self {
      git.sent(sent);
    }
  }

  fn body_overdue(&mut self) {
    if let SiteExchange::Git(git) = self {
      git.body_overdue();
    }
  }

  fn reply_overdue(&mut self) {
    if let SiteExchange::Git(git) = self {
      git.reply_overdue();
    }
  }
}

/// How an LFS request's repository stands with its principal (the module doc, steps 3 and 4).
enum Gate {
  /// Here, and the policy lets the principal reach it for some LFS right.
  Open(RepositoryId),
  /// On runtime shard `shard`, where the connection moves.
  Elsewhere(u16),
  /// Refused, by kind.
  Refused(Refused),
}

/// What a routed request asks for.
struct Asked {
  /// The repository's name.
  repository: String,
  /// The service.
  service: Service,
  /// The protocol version.
  version: Version,
  /// Whether it asks for the advertisement.
  advertise: bool,
  /// Whether its reply is the head alone (`HEAD`).
  head_only: bool,
}

impl Asked {
  /// What `route` asks for.
  fn of(route: Route) -> Asked {
    match route {
      Route::Advertise {
        repo,
        service,
        version,
        head_only,
      } => Asked {
        repository: repo,
        service,
        version,
        advertise: true,
        head_only,
      },
      Route::Serve {
        repo,
        service,
        version,
      } => Asked {
        repository: repo,
        service,
        version,
        advertise: false,
        head_only: false,
      },
    }
  }
}

/// git's site: the realm its challenges name, the room a route's decoded path is charged to, and the authenticator,
/// repositories, services and Git LFS service it decides with (the module doc).
pub(crate) struct GitSite<A, R, S, L = NoLfs> {
  /// The realm a `401`'s challenges name.
  realm: std::borrow::Cow<'static, str>,
  /// The room a request's decoded path is charged to: the edge's request room.
  room: u64,
  /// What proves credentials.
  authenticator: A,
  /// Where repositories are found.
  repositories: R,
  /// The services.
  services: S,
  /// Git LFS's service.
  lfs: L,
  /// Monotonic cross-shard routing stage carried across [`Answer::Move`].
  stage: RouteStage,
}

impl<A, R, S> GitSite<A, R, S, NoLfs> {
  /// A site naming `realm` in its challenges, charging each route's path to `room`; it serves no Git LFS endpoint until
  /// it is given a service ([`GitSite::with_lfs`]).
  pub(crate) fn new(
    realm: impl Into<std::borrow::Cow<'static, str>>,
    room: u64,
    authenticator: A,
    repositories: R,
    services: S,
  ) -> Self {
    Self {
      realm: realm.into(),
      room,
      authenticator,
      repositories,
      services,
      lfs: NoLfs,
      stage: RouteStage::Initial,
    }
  }
}

impl<A, R, S, L> GitSite<A, R, S, L> {
  /// The site serving Git LFS through `lfs`.
  pub(crate) fn with_lfs<M>(self, lfs: M) -> GitSite<A, R, S, M> {
    GitSite {
      realm: self.realm,
      room: self.room,
      authenticator: self.authenticator,
      repositories: self.repositories,
      services: self.services,
      lfs,
      stage: self.stage,
    }
  }
}

impl<A: Authenticator, R: Repositories, S: GitServices, L: LfsService + Clone> GitSite<A, R, S, L> {
  /// The answer to `head`, on a connection that is TLS when `secure`, in the module doc's order: refused by kind, moved to
  /// the shard its repository lives on, or served. `secure` is the scheme an LFS action's href is written in; no step
  /// that proves credentials reads it (A-686).
  pub(crate) async fn answer(
    &mut self,
    head: &Head<'_>,
    secure: bool,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    self.answer_with(head, secure, None).await
  }

  /// Reuses `pre_proven` when a router already proved credentials, otherwise proves `head`.
  async fn resolve_proof(
    &self,
    head: &Head<'_>,
    pre_proven: Option<Proven>,
  ) -> Result<Proven, Refused> {
    match pre_proven {
      Some(proven) => Ok(proven),
      None => self.proof(head).await,
    }
  }

  /// Refuses `head` using an authentication failure already classified by [`super::ToolSites`]
  /// without parsing or proving credentials a second time.
  fn answer_unauthenticated(
    &self,
    head: &Head<'_>,
    refused: Refused,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    match lfs_serve::route(head, &mut Admission::new(self.room)) {
      Ok(_) => {
        if authority(head).is_none() {
          return refused_with(Status::BAD_REQUEST, cache_fields(), false);
        }
        return lfs_challenged(self.refuse(refused, false));
      }
      Err(RouteRefused::NotFound) => {}
      Err(route_refused) => return lfs_route_refused(route_refused, head.version, false),
    }
    match http::route(head, &mut Admission::new(self.room)) {
      Ok(_) => self.refuse(refused, false),
      Err(route_refused) => {
        let (status, fields) = http::refusal_parts(route_refused, head.version);
        refused_with(status, owned(&fields), false)
      }
    }
  }

  /// Like [`Self::answer`], reusing `pre_proven` when a router already proved the request's
  /// credentials before inspecting the repository catalog.
  async fn answer_with(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    pre_proven: Option<Proven>,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    match lfs_serve::route(head, &mut Admission::new(self.room)) {
      Ok(routed) => return self.answer_lfs(head, secure, routed, pre_proven).await,
      // Not an LFS path: git's own routes decide it.
      Err(RouteRefused::NotFound) => {}
      Err(refused) => return lfs_route_refused(refused, head.version, pre_proven.is_some()),
    }
    let route = match http::route(head, &mut Admission::new(self.room)) {
      Ok(route) => route,
      Err(refused) => {
        let (status, fields) = http::refusal_parts(refused, head.version);
        return refused_with(status, owned(&fields), pre_proven.is_some());
      }
    };
    let proven = match self.resolve_proof(head, pre_proven).await {
      Ok(proven) => proven,
      Err(refused) => return self.refuse(refused, false),
    };
    self
      .answer_git_proven(head, Asked::of(route), &proven.principal)
      .await
  }

  /// Resolves the repository and policy for a routed Git smart HTTP request with `principal`
  /// already proved. Read-only `upload-pack` requests with a fresh edge cache snapshot run on the
  /// accepting shard without moving; pushes, missing records, and policy refusals always route to
  /// the authoritative owner shard.
  async fn answer_git_proven(
    &mut self,
    head: &Head<'_>,
    asked: Asked,
    principal: &Principal,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    let (owner, repository) = match self.resolve_git_repository(&asked) {
      ResolvedGitRepo::Found(owner, repository) => (owner, repository),
      ResolvedGitRepo::Decided(decided) => return decided,
    };
    // A repository a takeover moved from this node is answered with where it went (A-921 part 2), never served here.
    if let Some(elsewhere) = self.repositories.elsewhere(&repository).await {
      return moved(head, elsewhere);
    }
    match vcs_policy::reaches(&repository, principal, rights(asked.service)) {
      Ok(true) => self.start_for_owner(owner, &asked, head.framing, &repository, principal),
      Ok(false) => self.refuse_or_move(owner, Refused::Forbidden),
      // A policy its tool cannot read is a damaged record (A-622's guard keeps such rules out): never judged without it.
      Err(_) => self.refuse_or_move(owner, Refused::Unreadable),
    }
  }

  /// Resolves `(owner, RepositoryRecord)` for a Git smart HTTP request. On the owner shard,
  /// resolves strictly from this shard's partition; on a non-owner shard, serves `upload-pack`
  /// reads directly when a fresh edge cache snapshot exists and moves everything else to `owner`.
  fn resolve_git_repository(&self, asked: &Asked) -> ResolvedGitRepo<SiteExchange<S::Exchange, L>> {
    let owner = self.repositories.locate(&asked.repository);
    let repository = match owner {
      Located::Here => self.repositories.find(&asked.repository),
      Located::Elsewhere(shard) if asked.service == Service::UploadPack => {
        match self.repositories.cached_git_read_record(&asked.repository) {
          Some(record) => Some(record),
          None => return ResolvedGitRepo::Decided(move_proven(shard)),
        }
      }
      Located::Elsewhere(shard) => return ResolvedGitRepo::Decided(move_proven(shard)),
    };
    let Some(repository) = repository.filter(|repository| repository.tool == VcsTool::Git) else {
      return ResolvedGitRepo::Decided(self.refuse_or_move(owner, Refused::NoRepository));
    };
    ResolvedGitRepo::Found(owner, repository)
  }

  /// Moves a decision to `owner` when evaluated off-owner, or refuses locally on the owner shard.
  fn refuse_or_move(
    &self,
    owner: Located,
    refused: Refused,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    match owner {
      Located::Elsewhere(shard) => move_proven(shard),
      Located::Here => self.refuse(refused, true),
    }
  }

  /// The answer to an LFS request routed to `routed` (the module doc): a request naming no authority `400`; its
  /// credentials, a `401` naming its challenges for git-lfs too; its repository and the policy's gate; an unrecovered
  /// repository answered immediately `503` with its typed `text/plain; charset=utf-8` recovery diagnostic before
  /// `100 Continue` (A-945); an endpoint the service does not serve `503`; then served, its status, fields and body
  /// its service's, decided once its body has ended.
  async fn answer_lfs(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    routed: Routed,
    pre_proven: Option<Proven>,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    let Some(authority) = authority(head) else {
      self.stage = RouteStage::Initial;
      return refused_with(Status::BAD_REQUEST, cache_fields(), pre_proven.is_some());
    };
    let proven = match self.resolve_proof(head, pre_proven).await {
      Ok(proven) => proven,
      Err(refused) => {
        self.stage = RouteStage::Initial;
        return lfs_challenged(self.refuse(refused, false));
      }
    };
    let routed = self.lfs_named(routed);
    let repository_id = match self.lfs_gate(&routed.repo, &proven.principal) {
      Gate::Open(id) => id,
      Gate::Elsewhere(shard) => {
        return Decided {
          answer: Answer::Move { shard },
          proven: true,
        };
      }
      Gate::Refused(refused) => {
        self.stage = RouteStage::Initial;
        return self.refuse(refused, true);
      }
    };
    self.stage = RouteStage::Initial;
    if let Some(reason) = self.repositories.unrecovered(repository_id) {
      return self.unavailable_body(reason);
    }
    if !self.lfs.serves(&routed.endpoint) {
      return self.refuse(Refused::Unavailable, true);
    }
    let exchange = LfsExchange {
      service: self.lfs.clone(),
      routed,
      query: query_of(head),
      principal: proven.principal,
      credential_expiry: expiry_of(proven.bearer_expires_ns),
      scheme: if secure { "https" } else { "http" },
      authority,
      room: self.room,
      body: Vec::new(),
      answer: None,
    };
    Decided {
      answer: Answer::Serve {
        fields: Fields::new(),
        head_only: false,
        status: StatusMode::AfterBody,
        exchange: SiteExchange::Lfs(Box::new(exchange)),
      },
      proven: true,
    }
  }

  /// Resolves `routed`'s repository name for Git LFS, preserving exact `.git` repository names
  /// while stripping `.git` to the bare repository when the exact `.git` name was confirmed absent
  /// on its owning shard. Advances `self.stage` to [`RouteStage::LfsBareFallback`] before moving
  /// to another shard for the bare name so arrival resolves the bare name directly without
  /// bouncing back to the `.git` shard.
  fn lfs_named(&mut self, mut routed: Routed) -> Routed {
    if self.stage == RouteStage::LfsBareFallback {
      if let Some(bare) = routed.repo.strip_suffix(".git") {
        routed.repo = bare.to_owned();
      }
      return routed;
    }
    if matches!(self.repositories.locate(&routed.repo), Located::Here)
      && self.repositories.find(&routed.repo).is_none()
    {
      self.lfs_strip_if_bare_known(&mut routed);
    }
    routed
  }

  /// Strips a trailing `.git` suffix from `routed.repo` when the bare repository lives elsewhere
  /// (setting [`RouteStage::LfsBareFallback`]) or exists locally.
  fn lfs_strip_if_bare_known(&mut self, routed: &mut Routed) {
    let Some(bare) = routed.repo.strip_suffix(".git") else {
      return;
    };
    match self.repositories.locate(bare) {
      Located::Elsewhere(_) => {
        self.stage = RouteStage::LfsBareFallback;
        routed.repo = bare.to_owned();
      }
      Located::Here if self.repositories.find(bare).is_some() => {
        routed.repo = bare.to_owned();
      }
      Located::Here => {}
    }
  }

  fn lfs_gate(&self, name: &str, principal: &Principal) -> Gate {
    if let Located::Elsewhere(shard) = self.repositories.locate(name) {
      return Gate::Elsewhere(shard);
    }
    let found = self.repositories.find(name);
    let Some(repository) = found.filter(|repository| repository.tool == VcsTool::Git) else {
      return Gate::Refused(Refused::NoRepository);
    };
    match vcs_policy::reaches(&repository, principal, LFS_RIGHTS) {
      Ok(true) => Gate::Open(repository.id),
      Ok(false) => Gate::Refused(Refused::Forbidden),
      // As for git's services: a policy its tool cannot read is never judged without.
      Err(_) => Gate::Refused(Refused::Unreadable),
    }
  }

  /// What `head`'s credentials prove, or why they prove no one.
  async fn proof(&self, head: &Head<'_>) -> Result<Proven, Refused> {
    let credential = match credential::credential(head) {
      Ok(Some(credential)) => credential,
      Ok(None) | Err(CredentialRefused::UnknownScheme) => return Err(Refused::NoCredentials),
      Err(CredentialRefused::Repeated | CredentialRefused::Malformed) => {
        return Err(Refused::MalformedCredentials);
      }
    };
    self
      .authenticator
      .prove(&credential)
      .await
      .map_err(Refused::Unproven)
  }

  /// `refused`'s answer, counted under its kind: `401` with the challenges, any other status with the cache fields.
  /// `proven` when the credentials proved a principal.
  fn refuse(&self, refused: Refused, proven: bool) -> Decided<SiteExchange<S::Exchange, L>> {
    crate::fleet::count_refusal(refused.counter());
    let status = refused.status();
    if status == Status::UNAUTHORIZED {
      return self.unauthorized();
    }
    refused_with(status, cache_fields(), proven)
  }

  /// `401` with the challenges, Basic's first and then Bearer's, then the cache fields.
  fn unauthorized(&self) -> Decided<SiteExchange<S::Exchange, L>> {
    let Ok(challenges) = credential::challenges(&self.realm) else {
      // A realm a challenge cannot carry is the operator's misconfiguration, never the client's.
      return refused_with(Status::INTERNAL_SERVER_ERROR, cache_fields(), false);
    };
    let mut fields: Fields = challenges
      .into_iter()
      .map(|challenge| (credential::WWW_AUTHENTICATE.to_vec(), challenge))
      .collect();
    fields.extend(cache_fields());
    refused_with(Status::UNAUTHORIZED, fields, false)
  }

  /// `503 Service Unavailable` with `Content-Type: text/plain; charset=utf-8`, the cache fields,
  /// and `reason` as its immediate refusal body for an unrecovered repository (sent in place of
  /// `100 Continue` and without reading any request body), counted under [`Refused::Unavailable`].
  fn unavailable_body(&self, reason: &'static str) -> Decided<SiteExchange<S::Exchange, L>> {
    crate::fleet::count_refusal(Refused::Unavailable.counter());
    super::unavailable_body(reason, cache_fields())
  }

  /// `503 Service Unavailable` when a repository's service is unavailable: returns a typed
  /// diagnostic body if the repository failed recovery, or the bodyless `503` otherwise.
  fn unavailable(&self, repository_id: RepositoryId) -> Decided<SiteExchange<S::Exchange, L>> {
    match self.repositories.unrecovered(repository_id) {
      Some(reason) => self.unavailable_body(reason),
      None => self.refuse(Refused::Unavailable, true),
    }
  }

  /// Starts the service `asked` names for `principal` on `repository`, locally when `owner` is
  /// [`Located::Here`] or via [`GitServices::start_remote`] when serving a cached read off-owner.
  fn start_for_owner(
    &mut self,
    owner: Located,
    asked: &Asked,
    request_framing: Framing,
    repository: &RepositoryRecord,
    principal: &Principal,
  ) -> Decided<SiteExchange<S::Exchange, L>> {
    // `GET /info/refs?service=git-upload-pack` and bounded `Content-Length` `POST /git-upload-pack`
    // requests defer status until `body_end` (`StatusMode::Streamed`) so cold clones, large-`want`
    // POSTs (> 16,645 B), and remote-forwarded cache misses emit exact `Content-Length` + cleartext
    // `writev`. `Transfer-Encoding: chunked` POSTs and `git-receive-pack` preserve A-722
    // `StatusMode::AtHead`.
    let status = if asked.service == Service::UploadPack
      && (asked.advertise || matches!(request_framing, Framing::Length(_) | Framing::None))
    {
      StatusMode::Streamed
    } else {
      StatusMode::AtHead
    };
    let start = Start {
      repository,
      principal,
      service: asked.service,
      version: asked.version,
      advertise: asked.advertise,
      allow_fixed_reply: status == StatusMode::Streamed,
    };
    let started = match owner {
      Located::Here => self.services.start(&start),
      Located::Elsewhere(owner_shard) => self.services.start_remote(owner_shard, &start),
    };
    let service = match started {
      Ok(service) => service,
      Err(ServiceRefused::Unavailable) => return self.unavailable(repository.id),
      Err(refused) => return self.refuse(refused.kind(), true),
    };
    let mut prelude = Vec::new();
    let reply = if asked.advertise {
      if http::advertisement_prelude(asked.service, asked.version, &mut prelude).is_err() {
        return self.refuse(Refused::Unwritable, true);
      }
      Reply::Advertisement(asked.service)
    } else {
      Reply::Result(asked.service)
    };
    Decided {
      answer: Answer::Serve {
        fields: owned(&http::reply_fields(reply)),
        head_only: asked.head_only,
        status,
        exchange: SiteExchange::Git(GitExchange { prelude, service }),
      },
      proven: true,
    }
  }
}

impl<A: Authenticator, R: Repositories, S: GitServices, L: LfsService + Clone> Site
  for GitSite<A, R, S, L>
{
  type Exchange = SiteExchange<S::Exchange, L>;

  async fn decide(&mut self, head: &Head<'_>, secure: bool) -> Decided<Self::Exchange> {
    self.answer(head, secure).await
  }

  async fn decide_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &Proven,
  ) -> Decided<Self::Exchange> {
    self.answer_with(head, secure, Some(proven.clone())).await
  }

  async fn decide_unauthenticated(
    &mut self,
    head: &Head<'_>,
    _secure: bool,
    refused: Refused,
  ) -> Decided<Self::Exchange> {
    self.answer_unauthenticated(head, refused)
  }

  fn route_stage(&self) -> RouteStage {
    self.stage
  }

  fn set_route_stage(&mut self, stage: RouteStage) {
    self.stage = stage;
  }

  fn can_serve_cached_read(&self, name: &str) -> bool {
    self.repositories.has_fresh_git_read_cache(name)
  }

  fn try_prepare_fast_proven(
    &self,
    head: &Head<'_>,
    buffered_body: Option<&[u8]>,
    proven: &Proven,
  ) -> Option<FastPrepared> {
    if !self.repositories.supports_fast_git_cache() {
      return None;
    }
    if let Some((repo, version, head_only)) = parse_fast_git_info_refs(head, self.room) {
      if head.framing != Framing::None {
        return None;
      }
      let body = cache::fast_info_refs_bytes(repo, &proven.principal, version, self.room)?;
      return Some(FastPrepared::Static {
        fields: UPLOAD_ADV_FIELDS,
        head_only,
        body,
      });
    }
    if let Some(body) = buffered_body
      && let Some(repo) = parse_fast_git_ls_refs(head, self.room)
    {
      let handle = cache::prepare_fast_ls_refs(repo, &proven.principal, body, self.room)?;
      return Some(FastPrepared::GitLsRefs {
        fields: UPLOAD_RES_FIELDS,
        handle,
      });
    }
    None
  }
}

/// Validates a borrowed unescaped repository path slice (non-empty UTF-8 with no empty, `.`, or
/// `..` segments), mirroring `slates_git::http::route` without allocating a `String`.
fn valid_repo_name_borrowed(bytes: &[u8]) -> Option<&str> {
  if bytes.is_empty()
    || bytes
      .split(|byte| *byte == b'/')
      .any(|segment| matches!(segment, b"" | b"." | b".."))
  {
    return None;
  }
  std::str::from_utf8(bytes).ok()
}

/// Zero-allocation fast parser for `GET`/`HEAD /<repo>/info/refs?service=git-upload-pack` without
/// percent/plus escapes in the path; returns `None` on any edge case so full `http::route` runs.
fn parse_fast_git_info_refs<'a>(head: &Head<'a>, room: u64) -> Option<(&'a str, Version, bool)> {
  let head_only = match head.method {
    b"GET" => false,
    b"HEAD" => true,
    _ => return None,
  };
  let Target::Path {
    path,
    query: Some(UPLOAD_PACK_SERVICE_QUERY),
  } = head.target
  else {
    return None;
  };
  let relative = path.strip_prefix(b"/")?;
  if u64::try_from(relative.len()).ok()? > room
    || relative.contains(&b'%')
    || relative.contains(&b'+')
  {
    return None;
  }
  let repo = valid_repo_name_borrowed(relative.strip_suffix(b"/info/refs")?)?;
  let version = http::version(head.field(b"git-protocol").ok()?);
  Some((repo, version, head_only))
}

/// Zero-allocation fast parser for protocol v2 `POST /<repo>/git-upload-pack` (no query, no
/// percent/plus escapes, matching `Content-Type` essence, `Git-Protocol` = v2).
fn parse_fast_git_ls_refs<'a>(head: &Head<'a>, room: u64) -> Option<&'a str> {
  if head.method != b"POST" {
    return None;
  }
  let Target::Path { path, query: None } = head.target else {
    return None;
  };
  let relative = path.strip_prefix(b"/")?;
  if u64::try_from(relative.len()).ok()? > room
    || relative.contains(&b'%')
    || relative.contains(&b'+')
  {
    return None;
  }
  let repo = valid_repo_name_borrowed(relative.strip_suffix(b"/git-upload-pack")?)?;
  let ct = head.field(b"content-type").ok()??;
  if !media_type(ct).eq_ignore_ascii_case(UPLOAD_PACK_REQUEST_TYPE) {
    return None;
  }
  let version = http::version(head.field(b"git-protocol").ok()?);
  (version == Version::V2).then_some(repo)
}

/// Whether `head` parses as a valid Git smart HTTP `upload-pack` request (advertisement or
/// service POST) targeting repository `repo` within `room`.
pub(crate) fn is_upload_pack_for(head: &Head<'_>, room: u64, repo: &str) -> bool {
  matches!(
    http::route(head, &mut Admission::new(room)),
    Ok(
      Route::Advertise {
        repo: routed,
        service: Service::UploadPack,
        ..
      } | Route::Serve {
        repo: routed,
        service: Service::UploadPack,
        ..
      }
    ) if routed == repo
  )
}

/// Decodes `head`'s path without its leading slash within `room`, rejecting malformed escapes and
/// escaped slashes or NULs (matching `slates_git::http::route` and `slates_git::lfs::serve::route`).
fn decode_relative_path(head: &Head<'_>, room: u64) -> Option<Vec<u8>> {
  let Target::Path { path, .. } = head.target else {
    return None;
  };
  let relative = path.strip_prefix(b"/")?;
  if percent::names_any(relative, PATH_REFUSED) {
    return None;
  }
  decode_charged(relative, room)
}

/// Charges `relative`'s decoded length against `room` and percent-decodes it.
fn decode_charged(relative: &[u8], room: u64) -> Option<Vec<u8>> {
  let length = percent::decoded_len(relative).ok()?;
  Admission::new(room)
    .charge(u64::try_from(length).ok()?)
    .ok()?;
  let mut decoded = Vec::new();
  decoded.try_reserve_exact(length).ok()?;
  percent::decode_into(relative, Plus::Plus, &mut decoded).ok()?;
  Some(decoded)
}

/// Validates a decoded repository path prefix (non-empty UTF-8 with no empty, `.`, or `..` segments).
fn valid_repo_name(bytes: &[u8]) -> Option<String> {
  if bytes.is_empty()
    || bytes
      .split(|byte| *byte == b'/')
      .any(|segment| matches!(segment, b"" | b"." | b".."))
  {
    return None;
  }
  String::from_utf8(bytes.to_vec()).ok()
}

/// Strips a Git smart/dumb HTTP endpoint suffix already validated by `slates_git::http::route`.
fn strip_git_http_suffix(decoded: &[u8]) -> Option<&[u8]> {
  let mut segments = decoded.rsplit(|byte| *byte == b'/');
  let last = segments.next()?;
  let second = segments.next();
  let third = segments.next();
  let span = match (third, second, last) {
    (_, Some(b"info"), b"refs") => b"/info/refs".len(),
    (_, _, b"HEAD" | b"git-upload-pack" | b"git-receive-pack" | b"git-upload-archive") => {
      last.len().saturating_add(1)
    }
    (Some(b"objects"), Some(middle), file) => b"/objects/"
      .len()
      .saturating_add(middle.len())
      .saturating_add(1)
      .saturating_add(file.len()),
    _ => return None,
  };
  let prefix_len = decoded.len().checked_sub(span)?;
  decoded.get(..prefix_len)
}

/// Returns the syntactic repository name targeted by a Git LFS request within `room` (including
/// disallowed HTTP methods so registered multi-segment Git repositories return `405 Method Not
/// Allowed` instead of falling through to a parent repository), or `None` when `head` does not
/// name a Git LFS endpoint.
pub(crate) fn lfs_repo_candidate(head: &Head<'_>, room: u64) -> Option<String> {
  match lfs_serve::route(head, &mut Admission::new(room)) {
    Ok(routed) => Some(routed.repo),
    Err(
      RouteRefused::MethodNotAllowed(_)
      | RouteRefused::UnsupportedMediaType
      | RouteRefused::NotAcceptable
      | RouteRefused::Head(_),
    ) => {
      let decoded = decode_relative_path(head, room)?;
      let at = decoded
        .windows(LFS_SUFFIX.len())
        .rposition(|window| window == LFS_SUFFIX)?;
      valid_repo_name(decoded.get(..at)?)
    }
    Err(RouteRefused::NotFound | RouteRefused::BadPath | RouteRefused::PastRoom) => None,
  }
}

/// Returns the syntactic repository name targeted by a Git smart or dumb HTTP request within
/// `room` (including disallowed HTTP methods so registered multi-segment Git repositories return
/// `405 Method Not Allowed` instead of falling through to a parent repository), or `None` when
/// `head` does not match a Git HTTP route.
pub(crate) fn http_repo_candidate(head: &Head<'_>, room: u64) -> Option<String> {
  match http::route(head, &mut Admission::new(room)) {
    Ok(Route::Advertise { repo, .. } | Route::Serve { repo, .. }) => Some(repo),
    Err(
      http::RouteRefused::MethodNotAllowed(_)
      | http::RouteRefused::DumbProtocol
      | http::RouteRefused::UnsupportedService
      | http::RouteRefused::ServiceNotServed
      | http::RouteRefused::UnsupportedMediaType
      | http::RouteRefused::LengthRequired
      | http::RouteRefused::Head(_),
    ) => {
      let decoded = decode_relative_path(head, room)?;
      valid_repo_name(strip_git_http_suffix(&decoded)?)
    }
    Err(
      http::RouteRefused::NotFound | http::RouteRefused::BadPath | http::RouteRefused::PastRoom,
    ) => None,
  }
}

/// The rights a principal must hold on some name of a repository for `service` to start (the module doc, step 4).
fn rights(service: Service) -> &'static [Right] {
  match service {
    Service::UploadPack => &[Right::Read],
    Service::ReceivePack => &[Right::Submit, Right::Rewrite, Right::Delete],
  }
}

/// Result of resolving a Git smart HTTP request's repository and authoritative owner shard.
enum ResolvedGitRepo<E> {
  /// Repository resolved with its authoritative owner shard.
  Found(Located, RepositoryRecord),
  /// Early move or refusal decision.
  Decided(Decided<E>),
}

/// A proven cross-shard move to `shard`.
fn move_proven<E>(shard: u16) -> Decided<E> {
  Decided {
    answer: Answer::Move { shard },
    proven: true,
  }
}

/// A refusal with `status` and `fields`; `proven` when the request's credentials proved a principal.
fn refused_with<E>(status: Status, fields: Fields, proven: bool) -> Decided<E> {
  Decided {
    answer: Answer::Refuse { status, fields },
    proven,
  }
}

/// The answer to a request for a repository a takeover moved from this node (A-921 part 2, main 01a20182's ruling of
/// 2026-11-25): `307 Temporary Redirect` to its owner's edge with the request's own path and query (git follows a
/// redirect at its first request, `http.followRedirects`'s `initial`; temporary, since a takeover may move it again);
/// where its owner announced no edge, `503` naming it by member id ([`MOVED_OWNER_FIELD`]); where no owner claimed it,
/// `503` "moved, owner unknown here". Each counted.
pub(crate) fn moved<E>(head: &Head<'_>, elsewhere: Elsewhere) -> Decided<E> {
  let mut fields = cache_fields();
  match elsewhere {
    Elsewhere::Edge(base) => {
      crate::fleet::count_refusal(MOVED_REDIRECTED);
      let mut location = base.into_bytes();
      if let slates_http::head::Target::Path { path, query } = head.target {
        location.extend_from_slice(path);
        if let Some(query) = query {
          location.push(b'?');
          location.extend_from_slice(query);
        }
      }
      fields.push((b"Location".to_vec(), location));
      refused_with(Status::TEMPORARY_REDIRECT, fields, true)
    }
    Elsewhere::Owner(member) => {
      crate::fleet::count_refusal(MOVED_NO_EDGE);
      fields.push((
        MOVED_OWNER_FIELD.to_vec(),
        format!("member {:016x}", member.0).into_bytes(),
      ));
      refused_with(Status::SERVICE_UNAVAILABLE, fields, true)
    }
    Elsewhere::Unknown => {
      crate::fleet::count_refusal(MOVED_OWNER_UNKNOWN);
      fields.push((
        MOVED_OWNER_FIELD.to_vec(),
        b"moved, owner unknown here".to_vec(),
      ));
      refused_with(Status::SERVICE_UNAVAILABLE, fields, true)
    }
  }
}

/// Format: the field a refusal for a moved repository names its owner in (A-921 part 2).
pub(crate) const MOVED_OWNER_FIELD: &[u8] = b"Slates-Repository-Owner";
/// Counter: requests for a moved repository redirected to its owner's edge (A-921 part 2). Format: a counter name.
pub(crate) const MOVED_REDIRECTED: &str = "vcs_http.git.moved_redirected";
/// Counter: requests for a moved repository whose owner announced no edge (A-921 part 2). Format: a counter name.
pub(crate) const MOVED_NO_EDGE: &str = "vcs_http.git.moved_no_edge";
/// Counter: requests for a moved repository no owner claimed (A-921 part 2). Format: a counter name.
pub(crate) const MOVED_OWNER_UNKNOWN: &str = "vcs_http.git.moved_owner_unknown";

/// The cache fields `http-backend` sends on every answer, as the edge's fields.
fn cache_fields() -> Fields {
  owned(&http::no_cache_fields())
}

/// `fields` as the edge's fields.
fn owned(fields: &[Field]) -> Fields {
  fields
    .iter()
    .map(|(name, value)| (name.to_vec(), value.to_vec()))
    .collect()
}

/// An LFS route's refusal, whoever asks (the module doc): its status, `Allow` naming the endpoint's methods on a `405`,
/// then the cache fields every refusal of the site carries, as git's own routes' do.
fn lfs_route_refused<E>(refused: RouteRefused, version: HttpVersion, proven: bool) -> Decided<E> {
  let status = refused.status(version);
  let mut fields = match refused {
    RouteRefused::MethodNotAllowed(allow) if status == Status::METHOD_NOT_ALLOWED => {
      vec![(ALLOW.to_vec(), allow.methods().to_vec())]
    }
    _ => Fields::new(),
  };
  fields.extend(cache_fields());
  refused_with(status, fields, proven)
}

/// `decided`, a `401`'s every `WWW-Authenticate` challenge named again in `LFS-Authenticate` (the module doc).
fn lfs_challenged<E>(mut decided: Decided<E>) -> Decided<E> {
  if let Answer::Refuse { status, fields } = &mut decided.answer
    && *status == Status::UNAUTHORIZED
  {
    let challenges: Fields = fields
      .iter()
      .filter(|(name, _)| name.eq_ignore_ascii_case(credential::WWW_AUTHENTICATE))
      .map(|(_, value)| (LFS_AUTHENTICATE.to_vec(), value.clone()))
      .collect();
    fields.extend(challenges);
  }
  decided
}

/// The authority `head` names, which an LFS answer's hrefs are made under: an absolute-form target's, else `Host`'s, as
/// slates-http read and checked it (RFC 9112 §3.2, RFC 3986 §3.2); none for an HTTP/1.0 request that named none, or an
/// empty one.
fn authority(head: &Head<'_>) -> Option<String> {
  let authority = std::str::from_utf8(head.authority?).ok()?;
  (!authority.is_empty()).then(|| authority.to_owned())
}

/// `head`'s query, without its `?`.
fn query_of(head: &Head<'_>) -> Vec<u8> {
  match head.target {
    Target::Path { query, .. } => query.unwrap_or_default().to_vec(),
    Target::Asterisk => Vec::new(),
  }
}

/// An LFS action's expiry for a credential expiring at `ns` on the wall clock (the module doc): the second it falls in,
/// so no action outlives its credential; none for a credential that never expires, or for one past RFC 3339's years,
/// which no action's `expires_at` can name.
fn expiry_of(ns: Option<u64>) -> Option<Timestamp> {
  let seconds = ns?.checked_div(NS_PER_SECOND)?;
  Timestamp::from_unix(i64::try_from(seconds).ok()?)
}

#[cfg(test)]
mod stage_tests {
  use std::future::Future;
  use std::pin::pin;
  use std::task::{Context, Poll, Waker};

  use slates_db::catalog::{RepositoryId, RepositoryRecord};
  use slates_git::lfs::serve::{Answer as LfsAnswer, Endpoint, Kind};
  use slates_http::Admission;
  use slates_http::head::{HeadReader, Progress};
  use slates_http::reply::Status;
  use slates_http_edge::credential::Credential;

  use super::{
    Authenticator, Elsewhere, GitServices, GitSite, LfsService, Located, Proven, Repositories,
    ServiceRefused, Start, Unproven,
  };
  use crate::lfs::LfsCall;
  use crate::vcs_http::{Answer, ClientGone, Exchange, Failed, RouteStage, Site};

  /// Shape: room large enough for one LFS request head.
  const ROOM: u64 = 1 << 16;

  enum NeverExchange {}
  impl Exchange for NeverExchange {
    async fn body(&mut self, _: &[u8]) -> Result<(), Failed> {
      match *self {}
    }
    async fn body_end(&mut self, _: ClientGone<'_>) -> Result<(), Failed> {
      match *self {}
    }
    async fn reply(&mut self, _: &mut Vec<u8>, _: ClientGone<'_>) -> Result<bool, Failed> {
      match *self {}
    }
  }

  #[derive(Clone, Copy)]
  struct DummyGit;
  impl GitServices for DummyGit {
    type Exchange = NeverExchange;
    fn start(&mut self, _: &Start<'_>) -> Result<NeverExchange, ServiceRefused> {
      Err(ServiceRefused::Unavailable)
    }
  }

  #[derive(Clone, Copy)]
  struct DummyLfs;
  impl LfsService for DummyLfs {
    fn serves(&self, _: &Endpoint) -> bool {
      true
    }
    fn answer(&mut self, _: &LfsCall<'_>) -> LfsAnswer {
      LfsAnswer {
        status: Status::OK,
        kind: Kind::Json,
        challenge: None,
        body: Vec::new(),
      }
    }
  }

  #[derive(Clone, Copy)]
  struct RejectAuth;
  impl Authenticator for RejectAuth {
    async fn prove(&self, _: &Credential) -> Result<Proven, Unproven> {
      Err(Unproven::Unknown)
    }
  }

  #[derive(Clone, Copy)]
  struct EmptyRepos;
  impl Repositories for EmptyRepos {
    fn locate(&self, _: &str) -> Located {
      Located::Here
    }
    fn find(&self, _: &str) -> Option<RepositoryRecord> {
      None
    }
    fn unrecovered(&self, _: RepositoryId) -> Option<&'static str> {
      None
    }
    async fn elsewhere(&self, _: &RepositoryRecord) -> Option<Elsewhere> {
      None
    }
  }

  fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
      Poll::Ready(value) => value,
      Poll::Pending => panic!("stage test future must resolve immediately"),
    }
  }

  /// Round-14 P4 (`GitSite::answer_lfs` resets `RouteStage` before early `400`/`401` returns): Do
  /// prime a `GitSite` with `RouteStage::LfsBareFallback`, then send an LFS request with no `Host`
  /// (`400`) and an LFS request without credentials (`401`). Expect: both return their refusal
  /// status and reset `route_stage()` to `RouteStage::Initial`.
  #[test]
  fn round14_p4_answer_lfs_resets_route_stage_on_early_400_and_401() {
    let mut site =
      GitSite::new("slates".to_owned(), ROOM, RejectAuth, EmptyRepos, DummyGit).with_lfs(DummyLfs);

    // Case 1: HTTP/1.0 LFS request with no Host -> 400 Bad Request must reset stage.
    site.set_route_stage(RouteStage::LfsBareFallback);
    let no_host = b"POST /demo.git/info/lfs/objects/batch HTTP/1.0\r\nContent-Type: application/vnd.git-lfs+json\r\nAccept: application/vnd.git-lfs+json\r\n\r\n";
    let mut reader = HeadReader::new();
    let mut admission = Admission::new(ROOM);
    let Progress::Complete { value: head, .. } = reader.read(no_host, &mut admission).unwrap()
    else {
      panic!("head must parse");
    };
    let decided = ready(site.answer(&head, false));
    assert!(
      matches!(
        decided.answer,
        Answer::Refuse {
          status: Status::BAD_REQUEST,
          ..
        }
      ),
      "expected 400 Bad Request"
    );
    assert_eq!(
      site.route_stage(),
      RouteStage::Initial,
      "early 400 in answer_lfs must reset route_stage to Initial"
    );

    // Case 2: HTTP/1.1 LFS request with no Authorization -> 401 Unauthorized must reset stage.
    site.set_route_stage(RouteStage::LfsBareFallback);
    let no_auth = b"POST /demo.git/info/lfs/objects/batch HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/vnd.git-lfs+json\r\nAccept: application/vnd.git-lfs+json\r\n\r\n";
    let mut reader2 = HeadReader::new();
    let mut admission2 = Admission::new(ROOM);
    let Progress::Complete { value: head2, .. } = reader2.read(no_auth, &mut admission2).unwrap()
    else {
      panic!("head2 must parse");
    };
    let decided2 = ready(site.answer(&head2, false));
    assert!(
      matches!(
        decided2.answer,
        Answer::Refuse {
          status: Status::UNAUTHORIZED,
          ..
        }
      ),
      "expected 401 Unauthorized"
    );
    assert_eq!(
      site.route_stage(),
      RouteStage::Initial,
      "early 401 in answer_lfs must reset route_stage to Initial"
    );
  }
}

#[cfg(test)]
#[path = "tests/git.rs"]
mod tests;
