//! The daemon's HTTP edge (A-625 part 3; §4.17.2 "Transports" item 1 and "Access"): started beside the NFS transport,
//! its listener on the control shard and every shard keeping its own edge state, git's site deciding with the credential
//! record and each repository's own partition.
//!
//! **The start** ([`start`]). With an address in `DaemonConfig::vcs_http`, every shard keeps its edge state, its seats
//! and request room derived from its own budget ([`Bounds::of_shard`]), and the control shard binds the listener and
//! serves it ([`serve`]). Without an identity the edge serves cleartext, on a loopback address alone (RFC 7617 §4, RFC
//! 6750 §5.3). The identity is the node's own, the one its RPC-with-TLS export presents, handed in by the command that
//! read the operator's files (main's ruling, 2026-11-19; R1: the daemon reads none). An identity that makes no TLS
//! configuration, an address that does not bind, and cleartext off loopback each leave the daemon serving everything
//! else, logged, as a Shards route that cannot bind does.
//!
//! **Who** ([`RecordedCredentials`]). A request's token, Basic's password or a bearer token, proves the principal the
//! credential record holds under its hash (`crate::credentials`): looked up on the partition the hash routes to, held as
//! an HTTP token (an SSH key's hash proves no one here), live on the wall clock, and, for an enrolled consumer's, the
//! consumer not revoked (§4.13: "every later effect refuses"), asked of the consumer's own partition. A bearer token's
//! expiry goes with its principal, for LFS's actions (A-629); Basic's transfers authenticate as their batch did, so none
//! goes with Basic.
//!
//! **Where** ([`ShardRepositories`]). A repository's name is located on the partition it routes to
//! (`verbs::owner_of_name`, as `CreateRepository` routes it): a name another shard holds moves the connection there
//! (`Answer::Move`), so a repository is found, judged and served on its own shard, its partition read with no crossing.
//!
//! **What is served.** git's services as the server has them, each from its own half: upload-pack from each
//! repository's store on its owner shard, lent from A-662's map a step at a time with the refs the principal may read
//! (`crate::vcs_store::upload::ShardStores`, A-682), each request admitted the edge's room; receive-pack through the
//! push driver on the shard the connection moved to, its state lent for each step (A-654 parts 2 and 3). Git LFS
//! ([`ShardLfs`]), answered on the repository's owner shard (`crate::lfs::answer`): the locks API over its locks log
//! (A-629 part 2c), the batch API and the transfers over its store's LFS index, an upload answered once its entry is
//! durable (A-629 part 3). Mercurial's commands, a request whose query names one ([`ToolSites`]), from each
//! repository's served view over its store on the shard the connection moved to, lent for each step (`ServedViews`,
//! A-680 part 2); its pushes (`unbundle`) landed there by the same lender into the repository's store
//! (A-680 part 2b).

use slates_db::catalog::{CredentialKind, Principal, RepositoryRecord};
use slates_git::lfs::serve::{Answer as LfsAnswer, Endpoint};
use slates_http::reply::Status;
use slates_http_edge::credential::Credential;
use slates_rt::control::Control;
use slates_rt::shard::Kept;
use slates_rt::task::SpawnRequest;
use slates_rt::tcp::{OwnedStream, SocketAddrV4, TcpListener, TcpStream};
use slates_rt::{RtError, Runtime, ShardId, futures};
use slates_vfs::clock::Clock;

use super::git::cache;
use super::git::{
  Authenticator, GitSite, Halves, LfsService, Located, Proven, ProvenTracked, ReceiveServices,
  Repositories, ThisShard, Unproven, UploadServices,
};
use super::hg::HgSite;
use super::svn::SvnSite;
use super::waits::Tracker;
use super::{
  Bounds, EdgeRefused, EdgeState, Listening, NO_SESSION, NOT_DETACHED, RouteStage, SPAWN_REFUSED,
  Seat, Site, ToolSites, admits_cleartext, drive, here, keep_here, seat_arrival, serve,
  try_seat_now,
};
use crate::config::DaemonConfig;
use crate::lfs::LfsCall;
use crate::vcs_store::hg_view::ServedViews;
use crate::vcs_store::svn_view::ServedRecords;
use crate::vcs_store::upload::ShardStores;

/// Counter: an edge whose listener's task the control shard's arena refused.
const NOT_STARTED: &str = "vcs_http.not_started";
/// Counter: a shard that could not keep its edge state, so a connection that moves there is lost.
const NOT_KEPT: &str = "vcs_http.not_kept";
/// Counter: accepted connections on the balanced accept loop ([`serve_balanced`]) served locally
/// via [`try_seat_now`] without a `Control::Spawn` cross-shard bounce because occupied local seats
/// were below [`local_fast_fairness_cap`], no peer-rotation fairness debt was owed, and no other
/// work waited on the accepting shard.
/// Format: a counter name.
pub(crate) const LOCAL_FAST_ACCEPTS: &str = "vcs_http.daemon_edge.local_fast_accepts";

/// Proves a request's token by the credential record (the module doc), checking the accepting
/// shard's generation-validated L1 credential cache first so hot Git, Mercurial, and Subversion
/// HTTP reads avoid cross-shard hops.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RecordedCredentials;

impl Authenticator for RecordedCredentials {
  async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
    self
      .prove_tracked(credential)
      .await
      .map(|tracked| tracked.proven)
  }

  async fn prove_tracked(&self, credential: &Credential) -> Result<ProvenTracked, Unproven> {
    let (token, bearer) = match credential {
      Credential::Basic { password, .. } => (password.as_slice(), false),
      Credential::Bearer(token) => (token.as_slice(), true),
    };
    let id = crate::credentials::token_id(token);
    if let Some(cached) = cache::lookup_cached_credential(&id, wall_clock_ns) {
      super::record_cred_l1_hit();
      return Ok(ProvenTracked {
        proven: Proven {
          principal: cached.principal,
          bearer_expires_ns: if bearer {
            cached.lease.expires_ns
          } else {
            None
          },
        },
        lease: Some(cached.lease),
        from_l1: true,
      });
    }
    prove_from_record_tracked(id, bearer).await
  }
}

/// Reads the current shard's wall clock in nanoseconds as `u64`.
pub(super) fn wall_clock_ns() -> Option<u64> {
  crate::state::with_state(|state| state.clock.wall_ns()).and_then(|ns| u64::try_from(ns).ok())
}

/// Resolves `id` from its authoritative credential partition (and consumer partition when needed),
/// caching positive live proofs in this shard's generation-validated L1 table and returning an
/// optional edge lease for connection-local keep-alive reuse.
pub(super) async fn prove_from_record_tracked(
  id: [u8; 32],
  bearer: bool,
) -> Result<ProvenTracked, Unproven> {
  let cred_partition = crate::state::with_state(|state| {
    usize::from(crate::credentials::owner_of(&id, state.shards.len()))
  });
  let cred_gen = cred_partition.map_or(0, cache::partition_gen);
  let record = crate::credentials::find(id)
    .await
    .map_err(|_| Unproven::Unanswered)?
    .ok_or(Unproven::Unknown)?;
  if !matches!(record.kind, CredentialKind::HttpToken { .. }) {
    return Err(Unproven::NotAToken);
  }
  let now_ns = wall_clock_ns().ok_or(Unproven::Unanswered)?;
  if !record.live_at(now_ns) {
    return Err(Unproven::Expired);
  }
  let consumer_info = check_consumer_live(&record.principal).await?;
  let lease = match (cred_partition, cache::edge_id_here()) {
    (Some(cred_p), Some(edge_id)) if cred_gen > 0 => {
      cache::store_cached_credential(
        id,
        (cred_p, cred_gen),
        consumer_info,
        record.principal.clone(),
        record.expires_ns,
      );
      Some(cache::CredentialLease {
        edge_id,
        cred_partition: cred_p,
        cred_part_gen: cred_gen,
        consumer_partition: consumer_info,
        expires_ns: record.expires_ns,
      })
    }
    _ => None,
  };
  Ok(ProvenTracked {
    proven: Proven {
      principal: record.principal,
      bearer_expires_ns: if bearer { record.expires_ns } else { None },
    },
    lease,
    from_l1: false,
  })
}

/// Verifies that an enrolled consumer principal has not been revoked and captures its partition
/// generation snapshot prior to querying the consumer partition.
async fn check_consumer_live(principal: &Principal) -> Result<Option<(usize, u64)>, Unproven> {
  let Principal::Consumer { consumer, .. } = principal else {
    return Ok(None);
  };
  let partition = usize::from(crate::verbs::owner_of_consumer(*consumer));
  let part_gen = cache::partition_gen(partition);
  if crate::credentials::consumer_revoked(*consumer)
    .await
    .map_err(|_| Unproven::Unanswered)?
  {
    return Err(Unproven::Revoked);
  }
  Ok(Some((partition, part_gen)))
}

/// Locates and finds repositories on the partitions their names route to (the module doc), and
/// exposes fresh read-anywhere [`cache::EdgeCache`] metadata strictly for Git smart HTTP reads.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShardRepositories;

impl Repositories for ShardRepositories {
  fn locate(&self, name: &str) -> Located {
    crate::state::with_state(|state| {
      let partition = crate::verbs::owner_of_name(name, state.shards.len());
      match crate::verbs::shard_of_partition(state, partition) {
        Some(shard) if shard != state.shard => Located::Elsewhere(shard),
        // The partition is this shard's, or names none here, where the name finds nothing: `404`.
        _ => Located::Here,
      }
    })
    .unwrap_or(Located::Here)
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

  fn has_fresh_git_read_cache(&self, name: &str) -> bool {
    cache::has_fresh_ref_snapshot(name)
  }

  fn supports_fast_git_cache(&self) -> bool {
    true
  }

  fn try_hg_fast_lookup(
    &self,
    repo_name: &str,
    cmd: super::hg_cache::WireCmd,
    args: &[u8],
    principal: &Principal,
  ) -> Option<super::git::HgFastReady> {
    crate::state::with_state(|state| try_hg_fast_lookup_in(state, repo_name, cmd, args, principal))
      .flatten()
  }

  fn cached_git_read_record(&self, name: &str) -> Option<RepositoryRecord> {
    cache::cached_record(name)
  }

  fn moved_here(&self, repository: &RepositoryRecord) -> bool {
    crate::state::with_state(|state| state.yielded_repositories.contains(&repository.id))
      .unwrap_or(false)
  }

  fn elsewhere(
    &self,
    repository: &RepositoryRecord,
  ) -> impl std::future::Future<Output = Option<super::git::Elsewhere>> {
    let id = repository.id;
    async move { moved_elsewhere(id).await }
  }
}

/// Validates and counts one warm Mercurial small-cache hit inside a single `ShardState` borrow
/// without cloning `RepositoryRecord` or allocating: checks owner liveness, store availability,
/// policy verdict, and increments `HG_WIRE_CACHE_HITS` in place on hit.
fn try_hg_fast_lookup_in(
  state: &mut crate::state::ShardState,
  repo_name: &str,
  cmd: super::hg_cache::WireCmd,
  args: &[u8],
  principal: &Principal,
) -> Option<super::git::HgFastReady> {
  use super::hg_cache::{self, SmallFastCheck, WireKeyRef};
  let namespace = hg_cache::daemon_namespace(state);
  let small_cap = hg_cache::small_cache_cap_bytes(state);
  let partition = crate::verbs::owner_of_name(repo_name, state.shards.len());
  let is_owner = !matches!(
    crate::verbs::shard_of_partition(state, partition),
    Some(shard) if shard != state.shard
  );
  let owner_live = if is_owner {
    let repo = state
      .db
      .partition()
      .repositories()
      .repository_named(repo_name)
      .filter(|r| r.tool == slates_db::catalog::VcsTool::Mercurial)?;
    let store_held = state.vcs_stores.mercurial_ref(repo.id).is_some()
      && !state.vcs_stores.importing(repo.id)
      && !state.vcs_stores.rebuilding(repo.id);
    if state.yielded_repositories.contains(&repo.id) || !store_held {
      hg_cache::invalidate_repo_in(state, repo.id);
      return None;
    }
    Some((repo.id, repo.policy.version))
  } else {
    None
  };
  let key = WireKeyRef {
    namespace,
    repo_name,
    cmd,
    args,
  };
  match hg_cache::check_small_fast(key, small_cap, owner_live, principal) {
    SmallFastCheck::Ready {
      handle,
      post_push_cap_hit,
    } => {
      hg_cache::record_wire_hit_in(state);
      if post_push_cap_hit {
        hg_cache::record_capabilities_post_push_hit_in(state);
      }
      Some(super::git::HgFastReady {
        namespace,
        is_owner,
        handle,
      })
    }
    SmallFastCheck::Invalidate(id) => {
      hg_cache::invalidate_repo_in(state, id);
      None
    }
    SmallFastCheck::Miss => None,
  }
}

/// Where the repository `id` went, where this shard's partition holds it but a takeover moved it from this node
/// (A-921 part 2, `ShardState::yielded_repositories`): its owner found on the control shard by the one owner lookup
/// (`owner_location::locate_owner`, its full budget), then its announced edge (A-925); `None` where it is this node's.
async fn moved_elsewhere(id: slates_db::catalog::RepositoryId) -> Option<super::git::Elsewhere> {
  use super::git::Elsewhere;
  let (origin, control, moved) = crate::state::with_state(|state| {
    (
      state.shard,
      state.shards.first().copied().unwrap_or(state.shard),
      state.yielded_repositories.contains(&id),
    )
  })?;
  if !moved {
    return None;
  }
  // The lookup's own bound (the failover SLO or the membership horizon, whichever is longer) and one more round.
  let budget = crate::state::with_state(|state| state.failover_ns)
    .unwrap_or_default()
    .max(crate::lease::horizon_ns())
    .saturating_add(crate::fleet::record_exchange_budget_ns());
  let found = crate::xshard::task_in_shard_time(
    origin,
    control,
    move || async move {
      let object = slates_db::register::ObjectId(id.bytes);
      let query =
        crate::state::with_state(|state| crate::owner_location::home_query(state, object))?;
      let owner = crate::owner_location::locate_owner(query, None).await?;
      crate::state::with_state(|state| {
        crate::edges::owner_edge(state, owner, false).map_err(|refused| refused.member)
      })
    },
    budget,
  )
  .await
  .flatten();
  Some(match found {
    None => Elsewhere::Unknown,
    Some(Err(member)) => Elsewhere::Owner(member),
    Some(Ok(edge)) => {
      let host = if edge.host.contains(':') {
        format!("[{}]", edge.host)
      } else {
        edge.host
      };
      Elsewhere::Edge(format!("{}://{}:{}", edge.scheme.text(), host, edge.port))
    }
  })
}

/// Git LFS as the daemon serves it, on the shard its connection reached the repository's owner on (the module doc):
/// every endpoint, the locks API over the repository's locks log and the batch API and the transfers over its store's
/// LFS index (A-629 part 3).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShardLfs;

impl LfsService for ShardLfs {
  fn serves(&self, _endpoint: &Endpoint) -> bool {
    true
  }

  fn answer(&mut self, call: &LfsCall<'_>) -> LfsAnswer {
    // A borrow of the shard's state refused is counted where it is refused; the request fails as the server's.
    crate::state::with_state_counted(|state| crate::lfs::answer(state, call))
      .unwrap_or_else(|| crate::lfs::bare(Status::INTERNAL_SERVER_ERROR))
  }
}

/// git's services as the daemon serves them (the module doc, "What is served").
pub(crate) type DaemonServices = Halves<UploadServices<ShardStores>, ReceiveServices<ThisShard>>;

/// git's site as the daemon serves it, Git LFS's among its routes (the module doc, "What is served").
pub(crate) type DaemonGitSite =
  GitSite<RecordedCredentials, ShardRepositories, DaemonServices, ShardLfs>;

/// Mercurial's site as the daemon serves it (the module doc, "What is served").
pub(crate) type DaemonHgSite = HgSite<RecordedCredentials, ShardRepositories, ServedViews>;

/// Subversion's site as the daemon serves it: each repository's records lent on its owner shard (`ServedRecords`).
pub(crate) type DaemonSvnSite = SvnSite<RecordedCredentials, ShardRepositories, ServedRecords>;

/// The daemon's sites on its edge: each request to its tool's (the module doc, "What is served").
pub(crate) type DaemonSite = ToolSites<DaemonGitSite, DaemonHgSite, DaemonSvnSite>;

/// What makes the daemon's sites on any shard: their challenges name `realm`, each request's route and exchange are
/// charged to the request's `room`, and each git service admits each request that room.
fn site(
  realm: &'static str,
  room: u64,
  keepalive_ns: u64,
) -> impl Fn() -> DaemonSite + Clone + Send + 'static {
  move || {
    let git = GitSite::new(
      realm,
      room,
      RecordedCredentials,
      ShardRepositories,
      Halves::new(
        UploadServices::new(ShardStores, room, keepalive_ns),
        ReceiveServices::new(ThisShard, keepalive_ns),
      ),
    )
    .with_lfs(ShardLfs);
    let hg = HgSite::new(
      realm,
      room,
      RecordedCredentials,
      ShardRepositories,
      ServedViews,
    );
    let svn = SvnSite::new(
      realm,
      room,
      RecordedCredentials,
      ShardRepositories,
      ServedRecords,
    );
    ToolSites::new(git, hg, svn, room).with_l1_fast_auth()
  }
}

/// Starts the HTTP edge `config` names, if it names one (the module doc): every shard of `shards` keeps its edge state
/// and the `control` shard serves the listener. The port the edge listens on; none when no edge is asked for or it did
/// not start, which is logged.
pub(crate) fn start(
  runtime: &Runtime,
  control: ShardId,
  shards: &[ShardId],
  config: &DaemonConfig,
) -> Result<Option<u16>, RtError> {
  let Some(edge) = &config.vcs_http else {
    return Ok(None);
  };
  let bounds = bounds_of(config);
  let identity = match edge
    .identity
    .as_ref()
    .map(|identity| identity.serving())
    .transpose()
  {
    Ok(identity) => identity,
    Err(refused) => {
      return Ok(not_started(&format!(
        "its identity makes no TLS configuration: {refused:?}"
      )));
    }
  };
  if identity.is_none() && !admits_cleartext(edge.address) {
    return Ok(not_started(
      "it has no identity, and serves cleartext on a loopback address alone",
    ));
  }
  let listener = match crate::daemon::held_or_bound_listener(
    slates_anchor::ENV_VCS_HTTP,
    edge.address,
    bounds.backlog(),
  ) {
    Ok(listener) => listener,
    Err(why) => return Ok(not_started(&why)),
  };
  let port = match listener.local_addr() {
    Ok(address) => address.port(),
    Err(error) => return Ok(not_started(&format!("its address is unread: {error}"))),
  };
  // The listener's life, logged with the process's monotonic time at each end (main 01a20182's ask of 2026-11-27 17:05:
  // a914's run 3 was refused a connect at 0 ms on a live node's own port), so a refused connect's time places it.
  slates_machine::log_line!(
    "slates-server: the version-control HTTP edge listens on port {port} at {} ns",
    slates_machine::clock::monotonic_ns()
  );
  // Process-lifetime singleton realm string (`Box::leak`, AGENTS.md §3) so every accepted HTTP connection
  // borrows `&'static str` across its three tool sites with zero per-connection heap allocations.
  let realm: &'static str = Box::leak(format!("slates {}", config.instance).into_boxed_str());
  let make = site(realm, bounds.room, config.git_keepalive_ns);
  let mut edge_caches: Vec<Option<cache::EdgeCache>> =
    match cache::EdgeCache::create_for_edge(shards.len(), config) {
      Some(caches) => caches.into_iter().map(Some).collect(),
      None => (0..shards.len()).map(|_| None).collect(),
    };
  let balanced = balance_accept(shards.len());
  let shard_ids: Vec<u16> = shards.iter().map(|shard| shard.0).collect();
  let per_shard = match prepare_shards(
    shards,
    control,
    listener,
    identity,
    &mut edge_caches,
    bounds.backlog(),
    balanced,
  ) {
    Ok(prepared) => prepared,
    Err(why) => return Ok(not_started(&why)),
  };
  for setup in per_shard {
    let make = make.clone();
    let shard_ids = shard_ids.clone();
    runtime.spawn_on(setup.shard, async move {
      start_shard_edge(setup, bounds, make, shard_ids, balanced);
    })?;
  }
  Ok(Some(port))
}

/// Per-shard startup bundle moved onto each shard thread by [`start`].
struct ShardEdgeSetup {
  partition: usize,
  shard: ShardId,
  listener: Option<TcpListener>,
  identity: Option<slates_http_edge::tls::ServingIdentity>,
  cache: Option<cache::EdgeCache>,
}

/// Whether this platform distributes accepted HTTP connections from `control` across all shards
/// in round-robin instead of duplicating one listening fd onto every shard's poller. On Linux,
/// per-shard `SO_REUSEPORT` sockets balance in kernel space; on macOS/non-Linux, duplicating one
/// fd across N `kqueue`s wakes all shards or starves sibling shards under bursts.
#[cfg(target_os = "linux")]
const fn balance_accept(_shards: usize) -> bool {
  false
}

/// See Linux counterpart.
#[cfg(not(target_os = "linux"))]
const fn balance_accept(shards: usize) -> bool {
  shards > 1
}

/// Clones TLS identities and pairs each shard in partition order with its optional listener and
/// [`cache::EdgeCache`] handle.
fn prepare_shards(
  shards: &[ShardId],
  control: ShardId,
  listener: TcpListener,
  identity: Option<slates_http_edge::tls::ServingIdentity>,
  edge_caches: &mut [Option<cache::EdgeCache>],
  backlog: i32,
  balanced: bool,
) -> Result<Vec<ShardEdgeSetup>, String> {
  let mut listener_holder = Some(listener);
  let mut identity_holder = identity;
  let mut prepared = Vec::with_capacity(shards.len());
  for (partition, &shard) in shards.iter().enumerate() {
    if shard == control {
      continue;
    }
    let shard_cache = edge_caches.get_mut(partition).and_then(Option::take);
    let shard_identity = identity_holder
      .as_ref()
      .map(|id| id.try_clone())
      .transpose()
      .map_err(|refused| {
        format!(
          "its identity could not be cloned for shard {}: {refused:?}",
          shard.0
        )
      })?;
    let shard_listener = if balanced {
      None
    } else {
      listener_holder
        .as_ref()
        .and_then(|l| l.share_for_shard(backlog).ok())
    };
    prepared.push(ShardEdgeSetup {
      partition,
      shard,
      listener: shard_listener,
      identity: shard_identity,
      cache: shard_cache,
    });
  }
  let control_partition = shards
    .iter()
    .position(|shard| *shard == control)
    .unwrap_or(0);
  let control_cache = edge_caches
    .get_mut(control_partition)
    .and_then(Option::take);
  prepared.push(ShardEdgeSetup {
    partition: control_partition,
    shard: control,
    listener: listener_holder.take(),
    identity: identity_holder.take(),
    cache: control_cache,
  });
  Ok(prepared)
}

/// Initializes edge state, read-anywhere cache, generation poller, and listener task on one shard.
fn start_shard_edge<S, M>(
  setup: ShardEdgeSetup,
  bounds: Bounds,
  make: M,
  shard_ids: Vec<u16>,
  balanced: bool,
) where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Ok(state) = keep_here(EdgeState::new(bounds, setup.identity)) else {
    crate::fleet::count_refusal(NOT_KEPT);
    return;
  };
  if let Some(edge_cache) = setup.cache {
    let _ = cache::keep_cache_here(edge_cache);
    cache::spawn_generation_poller(setup.partition);
  }
  let Some(shard_listener) = setup.listener else {
    return;
  };
  let served = futures::spawn(async move {
    let outcome = if balanced {
      serve_balanced(shard_listener, state, make, setup.shard.0, shard_ids).await
    } else {
      serve(shard_listener, state, make).await
    };
    if let Err(refused) = outcome {
      slates_machine::log_line!("slates-server: the HTTP edge stopped: {refused}");
    }
  });
  match served {
    Ok(task) => {
      let _ = futures::detach(task);
    }
    Err(_) => {
      crate::fleet::count_refusal(NOT_STARTED);
    }
  }
}

/// Derived: maximum occupied local HTTP seats on the accepting shard before [`serve_balanced`]
/// skips the local-first shortcut and spills arrivals to peer shards (R3, D-7).
///
/// [`serve_balanced`] runs only when [`balance_accept`] selects multi-shard distribution
/// (`shards > 1`). Capping local-first at `min(1, seats)` serves an uncontended sequential short
/// connection on the accepting shard without a `Control::Spawn` cross-shard bounce while spilling
/// arrivals to peer shards whenever a local seat is already occupied (including an idle keep-alive
/// seat) without invoking `futures::others_waiting()`.
fn local_fast_fairness_cap(seats: usize) -> slates_machine::Derived<usize> {
  slates_machine::derived!(
    seats.min(1),
    "multi-shard thread-per-core fairness: at most 1 occupied local seat admits the \
     local-first shortcut before spilling to peer shards (min(1, seats))",
    ["edge.bounds.connections"]
  )
}

/// Derived: quiet inter-accept gap required before [`serve_balanced`] clears its peer-rotation
/// fairness debt (`peer_owed`) and re-enables consecutive local-first accepts (R3, R9, A-326).
///
/// Equal to one closed-loop R9 cycle (`2 * rt.idle_window_ns`, matching
/// [`crate::config::CLOSED_LOOP_CYCLE_NS`]): back-to-back short-connection arrivals spaced below
/// one closed-loop cycle belong to a concurrent burst and pay a full `shards - 1` peer rotation
/// (`<= 1 / shards` control-shard share), while isolated sequential `N = 1` requests cross the
/// quiet gap with zero occupied seats and stay local.
fn local_fast_burst_window_ns() -> slates_machine::Derived<u64> {
  let idle = futures::idle_window_ns().unwrap_or(crate::config::PROVISION_FLOOR_NS);
  slates_machine::derived!(
    idle.saturating_add(idle),
    "one closed-loop R9 cycle (2 * rt.idle_window_ns, matching CLOSED_LOOP_CYCLE_NS)",
    ["rt.idle_window_ns", "PROVISION_FLOOR_NS"]
  )
}

/// Per-acceptor fairness state for [`serve_balanced`] (R3, D-7, R9).
///
/// Each local accept arms `peer_owed = shards - 1` so sustained short-connection bursts spread
/// evenly across all peer shards (`~1 / shards` share per shard) even when each short connection
/// closes before the next `accept()`. Once arrivals go quiet for at least `burst_window_ns` with
/// zero occupied local seats, `peer_owed` clears so isolated `N = 1` sequential requests run
/// locally without `Control::Spawn` bounces.
#[derive(Clone, Copy, Debug, Default)]
struct LocalBurstFairness {
  peer_owed: usize,
  last_accept_ns: u64,
  has_accepted: bool,
}

impl LocalBurstFairness {
  /// Updates inter-accept timing and clears `peer_owed` only after a quiet gap with zero occupied
  /// local seats.
  fn note_accept(&mut self, now_ns: u64, serving: usize, burst_window_ns: u64) {
    if self.has_accepted
      && serving == 0
      && now_ns.saturating_sub(self.last_accept_ns) >= burst_window_ns
    {
      self.peer_owed = 0;
    }
    self.last_accept_ns = now_ns;
    self.has_accepted = true;
  }

  /// Cheap local gate checked BEFORE `futures::others_waiting()`: admits local-first only when no
  /// peer-rotation turns are owed and occupied local seats are below [`local_fast_fairness_cap`].
  fn admits_local_fast(&self, serving: usize, seats: usize) -> bool {
    self.peer_owed == 0 && serving < local_fast_fairness_cap(seats).get()
  }

  /// Arms one full peer rotation (`shards - 1` peer dispatches) after accepting locally on
  /// `self_shard`.
  fn on_local_accept(&mut self, shards: usize) {
    self.peer_owed = shards.saturating_sub(1);
  }

  /// Pays down one owed peer dispatch after handing a connection to a sibling shard.
  fn on_peer_dispatch(&mut self) {
    self.peer_owed = self.peer_owed.saturating_sub(1);
  }

  /// Picks the next balanced shard index from `next_index`, skipping `self_pos` whenever peer
  /// rotation turns remain owed so bursts never double up on the accepting shard.
  fn pick_balanced_index(&self, self_pos: usize, next_index: &mut usize, len: usize) -> usize {
    let mut idx = next_index.checked_rem(len).unwrap_or(0);
    if self.peer_owed > 0 && idx == self_pos && len > 1 {
      idx = idx.wrapping_add(1).checked_rem(len).unwrap_or(0);
      *next_index = idx.wrapping_add(1);
    } else {
      *next_index = next_index.wrapping_add(1);
    }
    idx
  }
}

/// Accepts connections on `control` and distributes them across `shard_ids`: when occupied local
/// seats are below [`local_fast_fairness_cap`], no peer-rotation fairness debt is owed, and no
/// other work waits on `control`, claims a local seat via [`try_seat_now`] and serves directly via
/// [`drive`] with `RouteStage::Initial` (no `Control::Spawn` cross-shard bounce, preserving
/// TLS/cleartext authz); otherwise distributes round-robin across `shard_ids`, spilling to peer
/// shards via bounded control channels (`send_control_or_return` + `kick_if_parked`) so concurrent
/// bursts spread across every shard (`~1 / shards` share) without piling onto `control`.
async fn serve_balanced<S, M>(
  listener: TcpListener,
  state: Kept<EdgeState>,
  site: M,
  self_shard: u16,
  shard_ids: Vec<u16>,
) -> Result<(), EdgeRefused>
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let address = listener.local_addr().map_err(EdgeRefused::Listener)?;
  let _listening = Listening {
    port: address.port(),
  };
  let secure = state
    .with(|edge| edge.identity.is_some())
    .ok_or(EdgeRefused::StateGone)?;
  if !secure && !admits_cleartext(address) {
    return Err(EdgeRefused::CleartextOffLoopback);
  }
  let self_pos: usize = shard_ids
    .iter()
    .position(|&shard| shard == self_shard)
    .unwrap_or(0);
  let len = shard_ids.len().max(1);
  // Start round-robin on the first peer after `self_shard` so an immediate concurrent arrival after
  // a local-first accept spills straight to a peer core instead of doubling up on `self_shard`.
  let mut next_index: usize = self_pos.wrapping_add(1).checked_rem(len).unwrap_or(0);
  let mut fairness = LocalBurstFairness::default();
  let burst_window_ns = local_fast_burst_window_ns().get();
  let mut batch_start_ns = futures::now_ns();
  loop {
    let stream = match listener.accept_now().map_err(EdgeRefused::Listener)? {
      Some(stream) => stream,
      None => {
        listener
          .wait_readable()
          .await
          .map_err(EdgeRefused::Listener)?;
        batch_start_ns = futures::now_ns();
        continue;
      }
    };
    route_balanced_stream(
      stream,
      state,
      site.clone(),
      (self_shard, self_pos, &mut next_index, &shard_ids),
      (&mut fairness, burst_window_ns),
    )?;
    if futures::step_budget_ns()
      .is_some_and(|budget| futures::now_ns().saturating_sub(batch_start_ns) >= budget)
    {
      futures::yield_now().await;
      batch_start_ns = futures::now_ns();
    }
  }
}

/// Attempts the local-first path for [`route_balanced_stream`] without a `Control::Spawn`
/// cross-shard bounce: checks cheap local seat and burst-fairness gates first (skipping
/// `futures::others_waiting()` whenever local-first is already disallowed), then claims a seat via
/// [`try_seat_now`] and hands off to [`serve_local_seated`] (`drive` with `RouteStage::Initial`).
/// Returns `Ok(None)` when seated locally or `Ok(Some(stream))` for round-robin dispatch.
fn try_serve_local_fast<S, M>(
  stream: TcpStream,
  state: Kept<EdgeState>,
  site: &M,
  shards: usize,
  (fairness, burst_window_ns): (&mut LocalBurstFairness, u64),
) -> Result<Option<TcpStream>, EdgeRefused>
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let (serving, seats) = state
    .with(|edge| (edge.serving(), edge.bounds.connections))
    .ok_or(EdgeRefused::StateGone)?;
  fairness.note_accept(futures::now_ns(), serving, burst_window_ns);
  if !fairness.admits_local_fast(serving, seats) {
    return Ok(Some(stream));
  }
  if futures::others_waiting() {
    return Ok(Some(stream));
  }
  let Some(seat) = try_seat_now(state)? else {
    return Ok(Some(stream));
  };
  if serve_local_seated(stream, state, seat, site.clone())? {
    fairness.on_local_accept(shards);
    let _ = crate::state::with_state(|shard| shard.count(LOCAL_FAST_ACCEPTS, 1));
  }
  Ok(None)
}

/// Routes one accepted stream in [`serve_balanced`]: takes the seated local-first shortcut when
/// uncontended, below [`local_fast_fairness_cap`], and with zero peer-rotation debt, otherwise
/// distributes round-robin across `shard_ids`, paying down `peer_owed` and spilling to sibling
/// shards via [`dispatch_balanced`] whenever `self_shard`'s seats are full or fairness debt holds.
fn route_balanced_stream<S, M>(
  stream: TcpStream,
  state: Kept<EdgeState>,
  site: M,
  (self_shard, self_pos, next_index, shard_ids): (u16, usize, &mut usize, &[u16]),
  (fairness, burst_window_ns): (&mut LocalBurstFairness, u64),
) -> Result<(), EdgeRefused>
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let len = shard_ids.len().max(1);
  let Some(stream) = try_serve_local_fast(stream, state, &site, len, (fairness, burst_window_ns))?
  else {
    return Ok(());
  };
  let idx = fairness.pick_balanced_index(self_pos, next_index, len);
  let target = shard_ids.get(idx).copied().unwrap_or(self_shard);
  if target == self_shard {
    if let Some(seat) = try_seat_now(state)? {
      if serve_local_seated(stream, state, seat, site)? {
        fairness.on_local_accept(len);
      }
      return Ok(());
    }
    let next_idx = idx.wrapping_add(1).checked_rem(len).unwrap_or(0);
    fairness.on_peer_dispatch();
    dispatch_balanced(stream, Tracker::lazy(), site, shard_ids, next_idx);
    return Ok(());
  }
  fairness.on_peer_dispatch();
  dispatch_balanced(stream, Tracker::lazy(), site, shard_ids, idx);
  Ok(())
}

/// Serves an accepted stream locally on the accepting shard using an already-claimed free [`Seat`]
/// without blocking the balanced accept loop. Returns `Ok(true)` when the connection task was
/// spawned, or `Ok(false)` when session creation or task spawn was refused (releasing `seat`).
fn serve_local_seated<S, M>(
  stream: TcpStream,
  state: Kept<EdgeState>,
  seat: Seat,
  site: M,
) -> Result<bool, EdgeRefused>
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Some(connection) = state
    .with(EdgeState::connection)
    .ok_or(EdgeRefused::StateGone)?
  else {
    let _ = state.with(|edge| edge.count(|c| c.failed = c.failed.saturating_add(1)));
    crate::fleet::count_refusal(NO_SESSION);
    return Ok(false);
  };
  let slot = seat.slot;
  match futures::spawn_child(drive(
    stream,
    connection,
    site,
    seat,
    Tracker::lazy(),
    RouteStage::Initial,
  )) {
    Ok(task) => {
      let _ = state.with(|edge| edge.set_task(slot, task));
      if futures::detach(task).is_err() {
        crate::fleet::count_refusal(NOT_DETACHED);
      }
      Ok(true)
    }
    Err(_) => {
      crate::fleet::count_refusal(SPAWN_REFUSED);
      Ok(false)
    }
  }
}

/// Hands an accepted socket to the target shard in `shard_ids` starting at `start_idx`, spilling
/// to the next shard if a target control ring is transiently full.
fn dispatch_balanced<S, M>(
  stream: TcpStream,
  tracker: Tracker,
  make: M,
  shard_ids: &[u16],
  start_idx: usize,
) where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let owned = stream.into_owned();
  let mut request = Control::Spawn(Box::new(SpawnRequest::new(
    Box::pin(async move {
      accept_balanced::<S, M>(owned, tracker, make);
    }),
    None,
  )));
  for offset in 0..shard_ids.len() {
    let idx = start_idx
      .wrapping_add(offset)
      .checked_rem(shard_ids.len())
      .unwrap_or(0);
    let Some(&target) = shard_ids.get(idx) else {
      break;
    };
    match slates_rt::registry::send_control_or_return(target, request) {
      Ok(()) => return,
      Err(refused) => match refused.message {
        Some(returned) => request = returned,
        None => break,
      },
    }
  }
  crate::fleet::count_refusal(SPAWN_REFUSED);
}

/// Adopts a balanced accepted socket on the target shard, increments its `accepted` count, and
/// spawns a bounded arrival-seated task to drive the connection.
fn accept_balanced<S, M>(owned: OwnedStream, tracker: Tracker, make: M)
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let (Some(state), Ok(stream)) = (here(), TcpStream::from_owned(owned)) else {
    return;
  };
  let Some(connection) = state.with(EdgeState::connection).flatten() else {
    let _ = state.with(|edge| edge.count(|c| c.failed = c.failed.saturating_add(1)));
    crate::fleet::count_refusal(NO_SESSION);
    return;
  };
  match futures::spawn(serve_balanced_arrival(
    state, stream, connection, tracker, make,
  )) {
    Ok(task) => {
      if futures::detach(task).is_err() {
        crate::fleet::count_refusal(NOT_DETACHED);
      }
    }
    Err(_) => {
      crate::fleet::count_refusal(SPAWN_REFUSED);
    }
  }
}

/// Seats a balanced accepted connection on its target shard (bounded by `seat_arrival`) and drives
/// it identically to a locally accepted connection.
async fn serve_balanced_arrival<S, M>(
  state: Kept<EdgeState>,
  stream: TcpStream,
  connection: slates_http_edge::connection::Connection,
  tracker: Tracker,
  make: M,
) where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Ok(seat) = seat_arrival(state).await else {
    return;
  };
  let slot = seat.slot;
  let _ = state.with(|edge| {
    if let Some(task) = futures::current_task() {
      edge.set_task(slot, task);
    }
  });
  drive(stream, connection, make, seat, tracker, RouteStage::Initial).await;
}

/// Logs why the edge did not start: no port to report. Logged, not counted: the shards' counters are not yet serving.
fn not_started(why: &str) -> Option<u16> {
  slates_machine::log_line!("slates-server: the version-control HTTP edge did not start: {why}");
  None
}

/// The edge's bounds on each shard of `config`: its seats derived for cross-shard repository convergence
/// (`DaemonConfig::vcs_connections_per_shard`), its request room from the shard's budget, and its waits floored by the
/// timer's tick ([`Bounds::of_shard`]); the SSH edge's too (A-684), whose connections are clients of the shard alike.
pub(crate) fn bounds_of(config: &DaemonConfig) -> Bounds {
  Bounds::of_shard(
    config.vcs_connections_per_shard().get(),
    config.region.total_bytes(),
    config.runtime.timer_tick_ns,
  )
}

/// Binds the edge's listener at `address`, its backlog the edge's seats on a shard of `config`: the daemon's own, and the
/// one a supervising anchor binds once and holds for every daemon it starts
/// (`crate::daemon::bind_vcs_http_listener`), so both queue alike.
pub(crate) fn bind(config: &DaemonConfig, address: SocketAddrV4) -> Result<TcpListener, RtError> {
  TcpListener::bind_shared(address, bounds_of(config).backlog())
}

#[cfg(test)]
mod local_first_tests {
  use core::sync::atomic::{AtomicBool, Ordering};
  use std::collections::BTreeMap;
  use std::io::{Read, Write};
  use std::net::TcpStream as ClientStream;
  use std::time::{Duration, Instant};

  use slates_http::head::Head;
  use slates_rt::futures;
  use slates_rt::tcp::{Ipv4Addr, SocketAddrV4, TcpListener};

  use super::{
    Bounds, EdgeState, LOCAL_FAST_ACCEPTS, LocalBurstFairness, Site, admits_cleartext, here,
    keep_here, local_fast_burst_window_ns, local_fast_fairness_cap, serve_balanced,
  };
  use crate::daemon::Daemon;
  use crate::vcs_http::{Answer, ClientGone, Decided, Exchange, Failed, StatusMode};

  /// Exchange that emits the executing shard id as one fixed-length body line so tests observe
  /// which shard actually served each accepted connection.
  struct ShardEchoExchange {
    payload: Vec<u8>,
    sent: bool,
  }

  impl Exchange for ShardEchoExchange {
    async fn body(&mut self, _run: &[u8]) -> Result<(), Failed> {
      Ok(())
    }

    async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
      Ok(())
    }

    fn fixed_reply_len(&self) -> Option<u64> {
      u64::try_from(self.payload.len()).ok()
    }

    async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
      if !self.sent {
        self.sent = true;
        out.extend_from_slice(&self.payload);
      }
      Ok(false)
    }
  }

  #[derive(Clone, Copy)]
  struct ShardEchoSite;

  impl Site for ShardEchoSite {
    type Exchange = ShardEchoExchange;

    async fn decide(&mut self, _head: &Head<'_>, _secure: bool) -> Decided<ShardEchoExchange> {
      let shard = futures::shard_id().map_or(u16::MAX, |id| id.0);
      Decided {
        answer: Answer::Serve {
          fields: Vec::new(),
          head_only: false,
          status: StatusMode::AtHead,
          exchange: ShardEchoExchange {
            payload: format!("{shard}\n").into_bytes(),
            sent: false,
          },
        },
        proven: true,
      }
    }
  }

  /// Sends one short `Connection: close` HTTP request to `port` and returns the echoed shard id.
  fn request_serving_shard(port: u16) -> u16 {
    let mut stream =
      ClientStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("connect");
    stream
      .set_read_timeout(Some(Duration::from_secs(5)))
      .expect("read timeout");
    stream
      .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
      .expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read reply");
    assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "reply: {raw:?}");
    let body = raw
      .split_once("\r\n\r\n")
      .map_or("", |(_, body)| body)
      .trim();
    body.parse::<u16>().expect("numeric shard id in reply")
  }

  /// Reads the number of currently seated connections on `partition`.
  fn serving_on(daemon: &Daemon, partition: usize) -> usize {
    crate::daemon::observe_at(daemon, partition, |_| {
      here()
        .and_then(|edge| edge.with(EdgeState::serving))
        .unwrap_or(0)
    })
  }

  /// Reads the cumulative accepted connection count on `partition`.
  fn accepted_on(daemon: &Daemon, partition: usize) -> u64 {
    crate::daemon::observe_at(daemon, partition, |_| {
      here()
        .and_then(|edge| edge.with(|state| state.counts().accepted))
        .unwrap_or(0)
    })
  }

  /// Reads status counter `name` from `partition`.
  fn counter_on(daemon: &Daemon, partition: usize, name: &'static str) -> u64 {
    crate::daemon::observe_at(daemon, partition, |state| {
      state.refusals.get(name).copied().unwrap_or(0)
    })
  }

  /// Reads the runtime's `others_waiting()` ask count on `partition`.
  fn waiting_asked_on(daemon: &Daemon, partition: usize) -> u64 {
    crate::daemon::observe_at(daemon, partition, |_| {
      slates_rt::registry::with_current(|ctx| ctx.counters().waiting_asked).unwrap_or(0)
    })
  }

  /// Waits up to 5 seconds for `serving_on(daemon, partition)` to equal `expected`.
  fn wait_for_serving(daemon: &Daemon, partition: usize, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
      if serving_on(daemon, partition) == expected {
        return;
      }
      std::thread::park_timeout(Duration::from_millis(1));
    }
    assert_eq!(
      serving_on(daemon, partition),
      expected,
      "partition {partition} serving count did not reach {expected}"
    );
  }

  /// Starts `serve_balanced` on partition 0 of a `shard_count`-shard audit daemon with `seats`
  /// per shard, returning `(daemon, shard_ids, port)`.
  fn start_balanced_test_edge(shard_count: u16, seats: usize) -> (Daemon, Vec<u16>, u16) {
    let daemon = crate::daemon::audit_daemon_of(shard_count);
    let bounds = Bounds::of_shard(seats, 65_536, 1_000_000);
    let mut ids = vec![crate::daemon::observe_at(&daemon, 0, |state| state.shard)];
    for partition in 1..usize::from(shard_count) {
      ids.push(crate::daemon::observe_at(
        &daemon,
        partition,
        move |state| {
          keep_here(EdgeState::new(bounds, None)).expect("keep peer edge state");
          state.shard
        },
      ));
    }
    let all_ids = ids.clone();
    let port = crate::daemon::observe_at(&daemon, 0, move |state| {
      let own = state.shard;
      let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog())
        .expect("bind loopback");
      let port = listener.local_addr().expect("listener addr").port();
      let edge_state = keep_here(EdgeState::new(bounds, None)).expect("keep edge state on shard 0");
      let handle = futures::spawn(async move {
        let _ = serve_balanced(listener, edge_state, || ShardEchoSite, own, all_ids).await;
      })
      .expect("spawn serve_balanced");
      let _ = futures::detach(handle);
      port
    });
    (daemon, ids, port)
  }

  /// Verifies the pure `derived!` fairness cap and closed-loop burst window formulas.
  fn verify_derived_fairness_cap_and_window() {
    let cap = local_fast_fairness_cap(8);
    assert_eq!(cap.get(), 1);
    assert!(!cap.formula.is_empty() && !cap.anchors.is_empty());
    assert_eq!(local_fast_fairness_cap(0).get(), 0);

    let window = local_fast_burst_window_ns();
    assert!(window.get() >= crate::config::PROVISION_FLOOR_NS);
    assert!(!window.formula.is_empty() && !window.anchors.is_empty());
  }

  /// Verifies `LocalBurstFairness` arms `shards - 1` peer turns on local accept and skips
  /// `self_pos` during back-to-back burst arrivals.
  fn verify_burst_fairness_debt_and_skip() {
    let window = 100_000u64;
    let mut fairness = LocalBurstFairness::default();
    fairness.note_accept(1_000, 0, window);
    assert!(fairness.admits_local_fast(0, 8));
    fairness.on_local_accept(4);
    assert_eq!(fairness.peer_owed, 3);

    let mut next_index = 0usize;
    fairness.note_accept(30_000, 0, window);
    assert!(!fairness.admits_local_fast(0, 8));
    assert_eq!(fairness.pick_balanced_index(0, &mut next_index, 4), 1);
  }

  /// Verifies `LocalBurstFairness` preserves debt when a local seat stays occupied and clears debt
  /// only after a quiet gap with zero occupied seats.
  fn verify_burst_fairness_quiet_reset() {
    let window = 100_000u64;
    let mut fairness = LocalBurstFairness::default();
    fairness.note_accept(1_000, 0, window);
    fairness.on_local_accept(4);
    fairness.on_peer_dispatch();

    fairness.note_accept(500_000, 1, window);
    assert!(!fairness.admits_local_fast(1, 8));
    assert_eq!(fairness.peer_owed, 2);

    fairness.note_accept(900_000, 0, window);
    assert!(fairness.admits_local_fast(0, 8));
  }

  /// Verifies loopback cleartext confinement remains enforced.
  fn verify_cleartext_loopback_rule() {
    assert!(admits_cleartext(SocketAddrV4::new(
      Ipv4Addr::LOCALHOST,
      8080
    )));
    assert!(!admits_cleartext(SocketAddrV4::new(
      Ipv4Addr::new(192, 0, 2, 1),
      8080
    )));
  }

  /// Waits briefly until `partition` reports `!futures::others_waiting()`, ensuring newly spawned
  /// listener tasks have completed their initial poll and parked on `wait_readable`.
  fn wait_until_shard_idle(daemon: &Daemon, partition: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
      let idle = crate::daemon::observe_at(daemon, partition, |_| !futures::others_waiting());
      if idle {
        return;
      }
      std::thread::park_timeout(Duration::from_millis(1));
    }
  }

  /// Waits until a newly connected idle socket seats on partition 0 (returns `true`) or partition 1
  /// (returns `false`).
  fn wait_seat_landed_on_zero(daemon: &Daemon, before_zero: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
      if serving_on(daemon, 0) > before_zero {
        return true;
      }
      if serving_on(daemon, 1) > 0 {
        return false;
      }
      std::thread::park_timeout(Duration::from_millis(1));
    }
    false
  }

  /// Opens idle TCP connections until `partition 0` holds exactly `target_seats` occupied seats
  /// (dropping any connection a concurrent daemon timer spilled to partition 1).
  fn hold_local_seats(
    daemon: &Daemon,
    addr: SocketAddrV4,
    target_seats: usize,
  ) -> Vec<ClientStream> {
    let mut held = Vec::with_capacity(target_seats);
    for _ in 0..16 {
      let before = serving_on(daemon, 0);
      if before >= target_seats {
        break;
      }
      let conn = ClientStream::connect(addr).expect("connect hold");
      if wait_seat_landed_on_zero(daemon, before) {
        held.push(conn);
      } else {
        drop(conn);
        wait_for_serving(daemon, 1, 0);
      }
    }
    assert_eq!(serving_on(daemon, 0), target_seats);
    wait_for_serving(daemon, 1, 0);
    held
  }

  /// Verifies sequential uncontended short connections stay on shard 0 with `LOCAL_FAST_ACCEPTS`
  /// tracking local-first accepts (well above pure 50/50 round-robin).
  fn verify_uncontended_sequential_local_fast(daemon: &Daemon, s0: u16, port: u16) {
    wait_until_shard_idle(daemon, 0);
    let mut local_hits = 0u64;
    for _ in 0..6 {
      if request_serving_shard(port) == s0 {
        local_hits += 1;
      }
      wait_for_serving(daemon, 0, 0);
      wait_for_serving(daemon, 1, 0);
    }
    let fast = counter_on(daemon, 0, LOCAL_FAST_ACCEPTS);
    let peer_accepts = accepted_on(daemon, 1);
    assert!(
      local_hits >= 5 && fast >= 5 && peer_accepts <= 1,
      "uncontended sequential requests served locally: local_hits={local_hits} fast={fast} peer={peer_accepts}"
    );
  }

  /// Verifies local-first serving resumes once held local seats on shard 0 are released.
  fn verify_local_fast_resumes_after_release(
    daemon: &Daemon,
    s0: u16,
    port: u16,
    fast_before: u64,
  ) {
    wait_for_serving(daemon, 0, 0);
    wait_until_shard_idle(daemon, 0);
    let mut resumed_local = false;
    for _ in 0..3 {
      if request_serving_shard(port) == s0 {
        resumed_local = true;
      }
      wait_for_serving(daemon, 0, 0);
      wait_for_serving(daemon, 1, 0);
    }
    assert!(resumed_local && counter_on(daemon, 0, LOCAL_FAST_ACCEPTS) > fast_before);
  }

  /// Proves `futures::others_waiting()` is NEVER called when `serving >= cap` (local-first already
  /// disallowed by the fairness cap), while requests spill cleanly to `s1`.
  fn verify_others_waiting_skipped_at_cap(daemon: &Daemon, s1: u16, port: u16) {
    let fast_before = counter_on(daemon, 0, LOCAL_FAST_ACCEPTS);
    let asked_before = waiting_asked_on(daemon, 0);
    assert_eq!(request_serving_shard(port), s1);
    wait_for_serving(daemon, 1, 0);
    assert_eq!(counter_on(daemon, 0, LOCAL_FAST_ACCEPTS), fast_before);
    assert_eq!(
      waiting_asked_on(daemon, 0),
      asked_before,
      "others_waiting() must not be called when serving >= cap"
    );
  }

  /// Proves `try_seat_now` exhaustion spills cleanly to `s1` across a full round-robin rotation
  /// without calling `others_waiting()` or advancing `LOCAL_FAST_ACCEPTS`.
  fn verify_seat_exhaustion_spills_without_asking_waiting(daemon: &Daemon, s1: u16, port: u16) {
    let fast_before = counter_on(daemon, 0, LOCAL_FAST_ACCEPTS);
    let asked_before = waiting_asked_on(daemon, 0);
    for _ in 0..2 {
      assert_eq!(request_serving_shard(port), s1);
      wait_for_serving(daemon, 1, 0);
    }
    assert_eq!(counter_on(daemon, 0, LOCAL_FAST_ACCEPTS), fast_before);
    assert_eq!(waiting_asked_on(daemon, 0), asked_before);
  }

  /// Spawns a cooperative yielding task on partition 0 until `keep_yielding` clears, waiting until
  /// the task has begun polling so `futures::others_waiting()` is deterministically `true`.
  fn start_yielding_peer_task(
    daemon: &Daemon,
    keep_yielding: &'static AtomicBool,
    started: &'static AtomicBool,
  ) {
    keep_yielding.store(true, Ordering::SeqCst);
    started.store(false, Ordering::SeqCst);
    crate::daemon::observe_at(daemon, 0, move |_| {
      let task = futures::spawn(async move {
        started.store(true, Ordering::SeqCst);
        while keep_yielding.load(Ordering::SeqCst) {
          futures::yield_now().await;
        }
      })
      .expect("spawn yielding peer task");
      let _ = futures::detach(task);
    });
    while !started.load(Ordering::SeqCst) {
      std::thread::park_timeout(Duration::from_millis(1));
    }
  }

  /// Proves the live `futures::others_waiting()` gate actively blocks local-first when another
  /// runnable task shares shard 0 (even with `serving == 0` and quiet inter-accept gaps).
  fn verify_others_waiting_pressure_spills_to_peer(daemon: &Daemon, s1: u16, port: u16) {
    static KEEP_YIELDING: AtomicBool = AtomicBool::new(false);
    static STARTED: AtomicBool = AtomicBool::new(false);
    start_yielding_peer_task(daemon, &KEEP_YIELDING, &STARTED);
    let fast_before = counter_on(daemon, 0, LOCAL_FAST_ACCEPTS);
    let asked_before = waiting_asked_on(daemon, 0);
    let mut peer_hits = 0u64;
    for _ in 0..6 {
      std::thread::park_timeout(Duration::from_millis(1));
      if request_serving_shard(port) == s1 {
        peer_hits += 1;
      }
    }
    KEEP_YIELDING.store(false, Ordering::SeqCst);
    wait_for_serving(daemon, 0, 0);
    wait_for_serving(daemon, 1, 0);
    assert_eq!(
      counter_on(daemon, 0, LOCAL_FAST_ACCEPTS),
      fast_before,
      "others_waiting() must block local-first while another task is runnable on shard 0"
    );
    assert!(waiting_asked_on(daemon, 0) > asked_before && peer_hits >= 1);
  }

  /// W13.2-G. Do: verify `derived!` fairness cap + burst-window state machine + cleartext rules,
  /// then drive live 2-shard `serve_balanced` through uncontended sequential requests, active
  /// `others_waiting()` pressure spill, fairness-cap saturation (`waiting_asked` unchanged), and
  /// full `try_seat_now` exhaustion. Expect: uncontended sequential requests serve locally on
  /// shard 0; runnable peer task on shard 0 blocks local-first via `others_waiting()`; hitting the
  /// fairness cap or exhausting seats spills to shard 1 with zero `others_waiting()` calls; and
  /// releasing seats restores local-first serving.
  #[test]
  fn daemon_edge_local_first_respects_seat_and_fairness_cap() {
    verify_derived_fairness_cap_and_window();
    verify_burst_fairness_debt_and_skip();
    verify_burst_fairness_quiet_reset();
    verify_cleartext_loopback_rule();
    let (daemon, ids, port) = start_balanced_test_edge(2, 2);
    let (s0, s1) = (ids[0], ids[1]);
    verify_uncontended_sequential_local_fast(&daemon, s0, port);
    verify_others_waiting_pressure_spills_to_peer(&daemon, s1, port);
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    wait_until_shard_idle(&daemon, 0);
    let mut held = hold_local_seats(&daemon, addr, 1);
    let fast_at_cap = counter_on(&daemon, 0, LOCAL_FAST_ACCEPTS);
    verify_others_waiting_skipped_at_cap(&daemon, s1, port);
    held.extend(hold_local_seats(&daemon, addr, 2));
    verify_seat_exhaustion_spills_without_asking_waiting(&daemon, s1, port);
    drop(held);
    verify_local_fast_resumes_after_release(&daemon, s0, port, fast_at_cap);
    daemon.stop();
  }

  /// Drives `clients` concurrent threads each executing `each` short `Connection: close` requests
  /// against `port` and returns the per-shard served histogram.
  fn run_concurrent_short_burst(port: u16, clients: usize, each: usize) -> BTreeMap<u16, usize> {
    let threads: Vec<_> = (0..clients)
      .map(|_| {
        std::thread::spawn(move || {
          (0..each)
            .map(|_| request_serving_shard(port))
            .collect::<Vec<_>>()
        })
      })
      .collect();
    let mut by_shard = BTreeMap::<u16, usize>::new();
    for thread in threads {
      for shard in thread.join().expect("client thread") {
        *by_shard.entry(shard).or_default() += 1;
      }
    }
    by_shard
  }

  /// W13.2-G. Do: drive `N = 16` concurrent client threads sending 40 short `Connection: close`
  /// requests each (640 total) against a 4-shard `serve_balanced` edge where every connection
  /// closes immediately after one reply. Expect: zero lost requests, every peer shard receives a
  /// substantial share (`>= total / 8`), the control shard does NOT pile up (`<= 45%` vs fair
  /// `25%`, never `53–83%`), and every shard releases all seats cleanly afterward.
  #[test]
  fn daemon_edge_concurrent_short_burst_spreads_across_peer_shards() {
    let (daemon, ids, port) = start_balanced_test_edge(4, 64);
    let total = 16usize * 40usize;
    let by_shard = run_concurrent_short_burst(port, 16, 40);
    for partition in 0..4 {
      wait_for_serving(&daemon, partition, 0);
    }
    let control_hits = by_shard.get(&ids[0]).copied().unwrap_or(0);
    let peer_min = ids[1..]
      .iter()
      .map(|shard| by_shard.get(shard).copied().unwrap_or(0))
      .min()
      .unwrap_or(0);
    daemon.stop();
    assert_eq!(by_shard.values().sum::<usize>(), total);
    assert!(
      control_hits * 100 <= total * 45,
      "control shard piled up under N=16 burst: control={control_hits}/{total} by_shard={by_shard:?}"
    );
    assert!(
      peer_min >= total / 8,
      "peer shards starved under N=16 burst: peer_min={peer_min}/{total} by_shard={by_shard:?}"
    );
  }
}

#[cfg(test)]
#[path = "tests/daemon_edge.rs"]
pub(crate) mod tests;
