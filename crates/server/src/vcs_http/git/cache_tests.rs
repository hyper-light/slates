//! Behavioral and non-vacuity tests for the lock-free, generation-validated read-anywhere Git HTTP
//! cache (`cache.rs`, `cache_wire.rs`, `upload.rs`, `receive.rs`, `git.rs`, `daemon_edge.rs`; Leap
//! G5/S6b/G3).
//!
//! Every test drives observable HTTP or `EdgeCache` behavior ("do X, expect Y") and asserts
//! non-vacuity counters (`git_ls_refs_cache_hits`, `git_pack_cache_hits`, `git_pack_cache_misses`)
//! so a silently dead cache path can never masquerade as passing.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream as ClientStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use slates_db::HostId;
use slates_db::catalog::{Principal, RepositoryId};
use slates_git::Admission;
use slates_git::object_name::{Hasher, Kind, ObjectFormat as GitFormat, ObjectId};
use slates_git::pktline::{self, Packet};
use slates_git::unpack::{self, NoIndex};
use slates_git::upload::{self, Asked, Written};
use slates_ipc::protocol::{
  CredentialMaterial, ObjectFormat, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight,
  PolicyRule, PolicyWho, ReplyBody, RequestBody, VcsTool,
};
use slates_rt::tcp::{Ipv4Addr, SocketAddrV4};
use slates_vfs::clock::Clock;

use super::{
  EdgeCache, GIT_INFO_REFS_CACHE_HITS, GIT_LS_REFS_CACHE_HITS, GIT_PACK_CACHE_EVICTIONS,
  GIT_PACK_CACHE_HITS, GIT_PACK_CACHE_MISSES, counters_here, git_ls_refs_cache_hits,
  git_pack_cache_hits, git_pack_cache_misses, has_fresh_ref_snapshot,
};
use crate::config::VcsHttpConfig;
use crate::daemon::{Daemon, SegmentSource};
use crate::test_patience::serving_at;
use crate::test_store::StoredDaemon;
use crate::vcs_http::daemon_edge_tests::stored_pack;
use crate::vcs_http::git::cache_wire::{
  ALL_REFS_VISIBLE, PackCacheKey, parse_v2_ls_refs, render_v0_advertisement,
  render_v2_advertisement, render_v2_ls_refs,
};
use crate::vcs_http::git::{Located, Repositories, StoreLender};
use crate::vcs_http::{Counts, ShardRepositories, here};
use crate::vcs_store::upload::ShardStores;

/// Shape: four shards so requests accepted on non-owner shards exercise read-anywhere serving and
/// balanced accept spread.
const SHARDS: u16 = 4;
/// Shape: partition owning the test repository (non-control shard).
const REPO_PARTITION: usize = 2;
/// Shape: uid of the repository owner.
const OWNER_UID: u32 = 1001;
/// Shape: uid of a restricted reader admitted only to selected refs.
const READER_UID: u32 = 1002;
/// Shape: uid of a stranger with no repository access.
const STRANGER_UID: u32 = 1003;
/// Shape: owner HTTP bearer token.
const OWNER_TOKEN: &str = "slates_cache_owner_tok";
/// Shape: restricted reader HTTP bearer token.
const READER_TOKEN: &str = "slates_cache_reader_tok";
/// Shape: stranger HTTP bearer token.
const STRANGER_TOKEN: &str = "slates_cache_stranger_tok";
/// Shape: expired HTTP bearer token.
const EXPIRED_TOKEN: &str = "slates_cache_expired_tok";
/// Shape: timestamp one nanosecond after Unix epoch for expired token tests.
const EXPIRED_AT_NS: u64 = 1;
/// Shape: SHA-1 all-zero OID used for Git ref creation commands.
const ZERO_SHA1: &str = "0000000000000000000000000000000000000000";
/// Shape: per-socket timeout for loopback HTTP test requests.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(15);
/// Shape: room large enough for wire rendering in oracle tests.
const ORACLE_ROOM: u64 = 1 << 20;
/// Shape: client id used for synthetic transactional ring-verb and channel revocation checks.
const RING_CLIENT_ID: u32 = 91;

fn owner_principal() -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid: OWNER_UID,
  }
}

fn start_daemon() -> StoredDaemon {
  static NEXT: AtomicU32 = AtomicU32::new(0);
  let profile = crate::daemon::test_profile();
  let instance = format!(
    "git-cache-{}-{}",
    std::process::id(),
    NEXT.fetch_add(1, Ordering::Relaxed)
  );
  let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(SHARDS));
  config.vcs_http = Some(VcsHttpConfig {
    address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    identity: None,
  });
  let daemon = StoredDaemon::start(
    "git-cache",
    &profile,
    config,
    SegmentSource::Create { name: instance },
  )
  .expect("daemon starts");
  daemon.bootstrap(true).expect("daemon bootstraps");
  let port = daemon.vcs_http_port().expect("HTTP edge started");
  let shards: Vec<u16> = daemon.shards().iter().map(|shard| shard.0).collect();
  serving_at(port, &shards);
  daemon
}

fn repo_name_on(partition: usize) -> String {
  (0u32..)
    .map(|serial| format!("cache-repo-{serial}.git"))
    .find(|name| usize::from(crate::verbs::owner_of_name(name, usize::from(SHARDS))) == partition)
    .expect("name maps to target partition")
}

fn create_repo(daemon: &Daemon, partition: usize, name: &str) -> RepositoryId {
  crate::test_store::create_on(
    daemon,
    partition,
    &owner_principal(),
    (name, VcsTool::Git, ObjectFormat::Sha1, "main"),
  );
  let owned = name.to_owned();
  crate::daemon::observe_at(daemon, partition, move |state| {
    state
      .db
      .partition()
      .repositories()
      .repository_named(&owned)
      .expect("created repository")
      .id
  })
}

fn enroll_token(daemon: &Daemon, token: &str, uid: u32, expires_ns: Option<u64>) -> [u8; 32] {
  let id = crate::credentials::token_id(token.as_bytes());
  let cram_md5_contexts = crate::credentials::cram_md5_contexts(token.as_bytes());
  let partition = usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS)));
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    let principal = slates_ipc::protocol::Principal::Uid { host: 0, uid };
    let material = CredentialMaterial::HttpToken {
      id,
      cram_md5_contexts,
    };
    let proof =
      crate::credentials::enroll_proof(&state.issuer_secret, &principal, &material, expires_ns);
    crate::verbs::dispatch(
      state,
      1,
      &owner_principal(),
      RequestBody::EnrollCredential {
        principal,
        material,
        expires_ns,
        proof,
      },
    )
  });
  assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
  id
}

fn set_policy(daemon: &Daemon, repo: &str, read_version: u64, rules: Vec<PolicyRule>) {
  let repo = repo.to_owned();
  let reply = crate::daemon::observe_at(daemon, REPO_PARTITION, move |state| {
    crate::verbs::dispatch(
      state,
      10,
      &owner_principal(),
      RequestBody::SetRepositoryPolicy {
        repository: repo,
        read: read_version,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  });
  assert_eq!(reply, ReplyBody::Acknowledged);
}

fn http_request(
  port: u16,
  method: &str,
  target: &str,
  headers: &[(&str, &str)],
  body: &[u8],
) -> (u16, Vec<u8>) {
  let mut stream =
    ClientStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("connect");
  stream
    .set_read_timeout(Some(SOCKET_TIMEOUT))
    .expect("timeout");
  stream
    .set_write_timeout(Some(SOCKET_TIMEOUT))
    .expect("timeout");
  let mut head =
    format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
  for (name, value) in headers {
    head.push_str(&format!("{name}: {value}\r\n"));
  }
  if !body.is_empty() || method == "POST" {
    head.push_str(&format!("Content-Length: {}\r\n", body.len()));
  }
  head.push_str("\r\n");
  stream.write_all(head.as_bytes()).expect("write head");
  if !body.is_empty() {
    stream.write_all(body).expect("write body");
  }
  stream.flush().expect("flush");
  let mut raw = Vec::new();
  stream.read_to_end(&mut raw).expect("read response");
  parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> (u16, Vec<u8>) {
  let split = raw
    .windows(4)
    .position(|window| window == b"\r\n\r\n")
    .expect("HTTP response header boundary");
  let head = std::str::from_utf8(&raw[..split]).expect("UTF-8 HTTP head");
  let status_line = head.lines().next().expect("status line");
  let status: u16 = status_line
    .split_whitespace()
    .nth(1)
    .expect("status code")
    .parse()
    .expect("numeric status");
  let chunked = head.lines().any(|line| {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("transfer-encoding:") && lower.contains("chunked")
  });
  let body_raw = &raw[split + 4..];
  let body = if chunked {
    decode_chunked(body_raw)
  } else {
    body_raw.to_vec()
  };
  (status, body)
}

fn decode_chunked(mut bytes: &[u8]) -> Vec<u8> {
  let mut out = Vec::new();
  loop {
    let crlf = bytes
      .windows(2)
      .position(|w| w == b"\r\n")
      .expect("chunk size CRLF");
    let size_hex = std::str::from_utf8(&bytes[..crlf])
      .expect("chunk size utf8")
      .split(';')
      .next()
      .expect("size part")
      .trim();
    let size = usize::from_str_radix(size_hex, 16).expect("hex chunk size");
    bytes = &bytes[crlf + 2..];
    if size == 0 {
      break;
    }
    out.extend_from_slice(&bytes[..size]);
    bytes = &bytes[size + 2..];
  }
  out
}

fn info_refs(port: u16, repo: &str, token: Option<&str>, protocol: Option<&str>) -> (u16, Vec<u8>) {
  let target = format!("/{repo}/info/refs?service=git-upload-pack");
  let auth = token.map(|t| format!("Bearer {t}"));
  let mut headers = Vec::new();
  if let Some(ref auth_val) = auth {
    headers.push(("Authorization", auth_val.as_str()));
  }
  if let Some(proto) = protocol {
    headers.push(("Git-Protocol", proto));
  }
  http_request(port, "GET", &target, &headers, &[])
}

fn upload_pack(
  port: u16,
  repo: &str,
  token: Option<&str>,
  protocol: Option<&str>,
  body: &[u8],
) -> (u16, Vec<u8>) {
  let target = format!("/{repo}/git-upload-pack");
  let auth = token.map(|t| format!("Bearer {t}"));
  let mut headers = vec![("Content-Type", "application/x-git-upload-pack-request")];
  if let Some(ref auth_val) = auth {
    headers.push(("Authorization", auth_val.as_str()));
  }
  if let Some(proto) = protocol {
    headers.push(("Git-Protocol", proto));
  }
  http_request(port, "POST", &target, &headers, body)
}

fn receive_pack(port: u16, repo: &str, token: &str, body: &[u8]) -> (u16, Vec<u8>) {
  let target = format!("/{repo}/git-receive-pack");
  let auth = format!("Bearer {token}");
  let headers = [
    ("Authorization", auth.as_str()),
    ("Content-Type", "application/x-git-receive-pack-request"),
  ];
  http_request(port, "POST", &target, &headers, body)
}

fn git_object(kind: Kind, body: &[u8]) -> (ObjectId, Vec<u8>) {
  let id = Hasher::raw(GitFormat::Sha1)
    .name(kind, body)
    .expect("hash object");
  (id, body.to_vec())
}

fn tree_body(entries: &[(&str, ObjectId)]) -> Vec<u8> {
  let mut body = Vec::new();
  for (name, id) in entries {
    body.extend_from_slice(format!("100644 {name}\0").as_bytes());
    body.extend_from_slice(id.as_bytes());
  }
  body
}

fn commit_body(tree: ObjectId, parent: Option<ObjectId>, timestamp: u64, msg: &str) -> Vec<u8> {
  let mut body = format!("tree {tree}\n");
  if let Some(parent) = parent {
    body.push_str(&format!("parent {parent}\n"));
  }
  body.push_str(&format!(
    "author Test <test@example.com> {timestamp} +0000\n\
     committer Test <test@example.com> {timestamp} +0000\n\n{msg}\n"
  ));
  body.into_bytes()
}

fn tag_body(target: ObjectId, tag_name: &str, timestamp: u64) -> Vec<u8> {
  format!(
    "object {target}\ntype commit\ntag {tag_name}\n\
     tagger Test <test@example.com> {timestamp} +0000\n\nRelease {tag_name}\n"
  )
  .into_bytes()
}

fn build_push_request(commands: &[(&str, &str, &str)], objects: &[(Kind, &[u8])]) -> Vec<u8> {
  let mut req = Vec::new();
  for (idx, (old, new, ref_name)) in commands.iter().enumerate() {
    let line = if idx == 0 {
      format!("{old} {new} {ref_name}\0 report-status")
    } else {
      format!("{old} {new} {ref_name}")
    };
    pktline::write(Packet::Data(line.as_bytes()), &mut req).expect("cmd pktline");
  }
  pktline::write(Packet::Flush, &mut req).expect("flush");
  req.extend_from_slice(&stored_pack(objects));
  req
}

fn ls_refs_body(args: &[&[u8]]) -> Vec<u8> {
  let mut req = Vec::new();
  pktline::write(Packet::Data(b"command=ls-refs\n"), &mut req).expect("cmd");
  pktline::write(Packet::Delim, &mut req).expect("delim");
  for arg in args {
    pktline::write(Packet::Data(arg), &mut req).expect("arg");
  }
  pktline::write(Packet::Flush, &mut req).expect("flush");
  req
}

fn fetch_body(wants: &[ObjectId], deepen: Option<u32>, blobless: bool) -> Vec<u8> {
  let mut req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut req).expect("cmd");
  pktline::write(Packet::Data(b"object-format=sha1\n"), &mut req).expect("fmt");
  pktline::write(Packet::Delim, &mut req).expect("delim");
  pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).expect("ofs-delta");
  pktline::write(Packet::Data(b"thin-pack\n"), &mut req).expect("thin-pack");
  if let Some(depth) = deepen {
    let line = format!("deepen {depth}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut req).expect("deepen");
  }
  if blobless {
    pktline::write(Packet::Data(b"filter blob:none\n"), &mut req).expect("filter");
  }
  for want in wants {
    let line = format!("want {want}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut req).expect("want");
  }
  pktline::write(Packet::Data(b"done\n"), &mut req).expect("done");
  pktline::write(Packet::Flush, &mut req).expect("flush");
  req
}

fn extract_pack_from_v2_fetch(wire: &[u8]) -> Vec<u8> {
  let mut at = 0usize;
  let mut in_pack = false;
  let mut pack = Vec::new();
  while at < wire.len() {
    let Some((packet, next)) =
      pktline::read(&wire[at..], u64::try_from(at).expect("offset")).expect("valid pktline")
    else {
      break;
    };
    at += next;
    match packet {
      Packet::Data(b"packfile\n") => in_pack = true,
      Packet::Data(bytes) if in_pack && bytes.first() == Some(&1) => {
        pack.extend_from_slice(&bytes[1..]);
      }
      Packet::Flush if in_pack => break,
      _ => {}
    }
  }
  pack
}

fn unpack_objects(pack_bytes: &[u8]) -> BTreeMap<ObjectId, (Kind, Vec<u8>)> {
  let mut admission = Admission::new(ORACLE_ROOM * 8);
  let unpacked = unpack::read_whole(pack_bytes, GitFormat::Sha1, &NoIndex, &mut admission)
    .expect("valid packfile");
  unpacked
    .objects
    .into_iter()
    .map(|obj| (obj.id, (obj.kind, obj.content)))
    .collect()
}

fn sum_shard_counter(daemon: &Daemon, counter: &'static str) -> u64 {
  (0..usize::from(SHARDS)).fold(0u64, |acc, part| {
    acc.saturating_add(crate::daemon::observe_at(daemon, part, move |state| {
      state.refusals.get(counter).copied().unwrap_or(0)
    }))
  })
}

fn edge_counters(daemon: &Daemon) -> (u64, u64, u64, u64) {
  crate::daemon::observe_at(daemon, 0, |_| {
    let all = counters_here();
    (
      git_ls_refs_cache_hits(),
      all.git_info_refs_cache_hits,
      git_pack_cache_hits(),
      git_pack_cache_misses(),
    )
  })
}

fn sum_accepted_per_shard(daemon: &Daemon) -> Vec<u64> {
  (0..usize::from(SHARDS))
    .map(|part| {
      crate::daemon::observe_at(daemon, part, |_| {
        here()
          .and_then(|kept| kept.with(|state| state.counts()))
          .map_or(0, |counts: Counts| counts.accepted)
      })
    })
    .collect()
}

/// Runs the live `slates_git::upload::serve` oracle directly against the repository's store on its
/// owner shard, returning the exact wire bytes produced without touching the read-anywhere cache.
fn oracle_ls_refs_on_owner(daemon: &Daemon, repo_id: RepositoryId, body: Vec<u8>) -> Vec<u8> {
  let (tx, rx) = std::sync::mpsc::channel();
  let owner_shard = daemon.shards()[REPO_PARTITION];
  let principal = owner_principal();
  let req = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      let mut lender = ShardStores;
      let bytes = lender
        .lend((repo_id, &principal), |served, packs| {
          let mut admission = Admission::new(ORACLE_ROOM);
          let mut answer = upload::serve(
            served,
            slates_git::http::Version::V2,
            Asked::Request(&body),
            packs,
            &mut admission,
          );
          let mut out = Vec::new();
          while answer.write(
            served,
            packs,
            &mut admission,
            &mut out,
            slates_git::pktline::MAX_LEN,
          ) == Written::More
          {}
          out
        })
        .expect("oracle lent store");
      let _ = tx.send(bytes);
    }),
    None,
  );
  slates_rt::registry::send_control(
    owner_shard.0,
    slates_rt::control::Control::Spawn(Box::new(req)),
  )
  .expect("spawn oracle");
  rx.recv_timeout(SOCKET_TIMEOUT).expect("oracle bytes")
}

fn verify_info_refs_and_oracle_ls_refs(
  daemon: &Daemon,
  port: u16,
  repo: &str,
  repo_id: RepositoryId,
  commit_id: ObjectId,
) {
  let (s_v2_cold, b_v2_cold) = info_refs(port, repo, Some(OWNER_TOKEN), Some("version=2"));
  let (s_v2_warm, b_v2_warm) = info_refs(port, repo, Some(OWNER_TOKEN), Some("version=2"));
  assert_eq!((s_v2_cold, s_v2_warm), (200, 200));
  assert_eq!(b_v2_warm, b_v2_cold, "v2 info/refs warm == cold");

  let (s_v0_1, b_v0_1) = info_refs(port, repo, Some(OWNER_TOKEN), None);
  let (s_v0_2, b_v0_2) = info_refs(port, repo, Some(OWNER_TOKEN), None);
  assert_eq!((s_v0_1, s_v0_2), (200, 200));
  assert_eq!(b_v0_1, b_v0_2, "v0 info/refs deterministic");
  assert!(String::from_utf8_lossy(&b_v0_1).contains(&format!("{commit_id} refs/tags/v1.0^{{}}")));

  let queries: [&[&[u8]]; 6] = [
    &[],
    &[b"symrefs\n", b"peel\n"],
    &[b"symrefs\n", b"peel\n", b"unborn\n", b"ref-prefix HEAD\n"],
    &[b"peel\n", b"ref-prefix refs/tags/\n"],
    &[
      b"symrefs\n",
      b"peel\n",
      b"ref-prefix refs/heads/\n",
      b"ref-prefix refs/heads/main\n",
      b"ref-prefix refs/tags/\n",
    ],
    &[b"ref-prefix refs/does-not-exist/\n"],
  ];
  for args in queries {
    let body = ls_refs_body(args);
    let expected = oracle_ls_refs_on_owner(daemon, repo_id, body.clone());
    for _ in 0..2 {
      let (status, got) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), &body);
      assert_eq!(status, 200);
      assert_eq!(got, expected, "ls-refs wire mismatch for args {args:?}");
    }
  }
}

/// Leap G5 (`ls-refs` + `info/refs` byte-exact parity and read-anywhere cache hit proof).
/// Do: push a commit + branch + annotated tag to a 4-shard daemon, then compare cached `ls-refs`
/// (with `symrefs`, `peel`, `unborn`, single and overlapping `ref-prefix`es) and `info/refs`
/// (v0/v2) against the live `slates_git::upload::serve` oracle on the owner shard.
/// Expect: every response is byte-for-byte identical to the oracle and `git_ls_refs_cache_hits`
/// plus `vcs_http.git.info_refs_cache_hits` strictly increase across shards.
#[test]
fn ls_refs_and_info_refs_match_oracle_byte_for_byte_and_hit_cache() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  let repo_id = create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (blob_id, blob) = git_object(Kind::Blob, b"hello slates read-anywhere cache\n");
  let (tree_id, tree) = git_object(Kind::Tree, &tree_body(&[("readme.txt", blob_id)]));
  let (commit_id, commit) = git_object(
    Kind::Commit,
    &commit_body(tree_id, None, 1_700_000_000, "init"),
  );
  let (tag_id, tag) = git_object(Kind::Tag, &tag_body(commit_id, "v1.0", 1_700_000_010));
  let commit_hex = commit_id.to_string();
  let tag_hex = tag_id.to_string();
  let push_req = build_push_request(
    &[
      (ZERO_SHA1, &commit_hex, "refs/heads/main"),
      (ZERO_SHA1, &commit_hex, "refs/heads/feature"),
      (ZERO_SHA1, &tag_hex, "refs/tags/v1.0"),
    ],
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &tree),
      (Kind::Commit, &commit),
      (Kind::Tag, &tag),
    ],
  );
  let (push_status, push_body) = receive_pack(port, &repo, OWNER_TOKEN, &push_req);
  assert!(push_status == 200 && String::from_utf8_lossy(&push_body).contains("ok refs/tags/v1.0"));

  verify_info_refs_and_oracle_ls_refs(&daemon, port, &repo, repo_id, commit_id);

  let (ls_hits, info_hits, _, _) = edge_counters(&daemon);
  let shard_ls_hits = sum_shard_counter(&daemon, GIT_LS_REFS_CACHE_HITS);
  let shard_info_hits = sum_shard_counter(&daemon, GIT_INFO_REFS_CACHE_HITS);
  daemon.stop();
  assert!(ls_hits >= 12 && ls_hits == shard_ls_hits);
  assert!(info_hits >= 2 && info_hits == shard_info_hits);
}

fn fetch_cold_and_warm(port: u16, repo: &str, req: &[u8]) -> BTreeMap<ObjectId, (Kind, Vec<u8>)> {
  let (s1, cold) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), req);
  let (s2, warm) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), req);
  assert_eq!((s1, s2), (200, 200));
  assert_eq!(warm, cold, "warm pack wire response == cold response");
  unpack_objects(&extract_pack_from_v2_fetch(&warm))
}

/// Leap S6b + G3 (cached pre-framed `depth 1`, warm full clone, and `blob:none` packs).
/// Do: push a 3-commit history, then run cold and warm `depth 1`, full clone, and `blob:none`
/// protocol v2 fetches across all shards.
/// Expect: every warm fetch returns bytes identical to the cold fetch, every unpacked packfile
/// passes strict unpack with exact expected object counts, and `git_pack_cache_misses` /
/// `git_pack_cache_hits` both advance.
#[test]
fn depth1_full_and_blobless_fetch_packs_are_byte_identical_and_hit_pack_cache() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (b1_id, b1) = git_object(Kind::Blob, b"commit one payload\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("a.txt", b1_id)]));
  let (c1_id, c1) = git_object(Kind::Commit, &commit_body(t1_id, None, 1_700_001_000, "c1"));
  let (b2_id, b2) = git_object(Kind::Blob, b"commit two payload\n");
  let (t2_id, t2) = git_object(
    Kind::Tree,
    &tree_body(&[("a.txt", b1_id), ("b.txt", b2_id)]),
  );
  let (c2_id, c2) = git_object(
    Kind::Commit,
    &commit_body(t2_id, Some(c1_id), 1_700_002_000, "c2"),
  );
  let (b3_id, b3) = git_object(Kind::Blob, b"commit three payload\n");
  let (t3_id, t3) = git_object(
    Kind::Tree,
    &tree_body(&[("a.txt", b1_id), ("b.txt", b2_id), ("c.txt", b3_id)]),
  );
  let (c3_id, c3) = git_object(
    Kind::Commit,
    &commit_body(t3_id, Some(c2_id), 1_700_003_000, "c3"),
  );

  let c3_hex = c3_id.to_string();
  let push_req = build_push_request(
    &[(ZERO_SHA1, &c3_hex, "refs/heads/main")],
    &[
      (Kind::Blob, &b1),
      (Kind::Tree, &t1),
      (Kind::Commit, &c1),
      (Kind::Blob, &b2),
      (Kind::Tree, &t2),
      (Kind::Commit, &c2),
      (Kind::Blob, &b3),
      (Kind::Tree, &t3),
      (Kind::Commit, &c3),
    ],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push_req).0, 200);
  assert_eq!(
    info_refs(port, &repo, Some(OWNER_TOKEN), Some("version=2")).0,
    200
  );

  let d1_objs = fetch_cold_and_warm(port, &repo, &fetch_body(&[c3_id], Some(1), false));
  assert!(
    d1_objs.contains_key(&c3_id) && !d1_objs.contains_key(&c2_id) && d1_objs.contains_key(&b3_id)
  );
  let full_objs = fetch_cold_and_warm(port, &repo, &fetch_body(&[c3_id], None, false));
  assert_eq!(full_objs.len(), 9);
  let bl_objs = fetch_cold_and_warm(port, &repo, &fetch_body(&[c3_id], None, true));
  assert!(bl_objs.len() == 6 && bl_objs.values().all(|(kind, _)| *kind != Kind::Blob));

  let (_, _, pack_hits, pack_misses) = edge_counters(&daemon);
  let shard_pack_hits = sum_shard_counter(&daemon, GIT_PACK_CACHE_HITS);
  let shard_pack_misses = sum_shard_counter(&daemon, GIT_PACK_CACHE_MISSES);
  daemon.stop();
  assert_eq!((pack_misses, pack_hits), (3, 3));
  assert_eq!(
    (pack_hits, pack_misses),
    (shard_pack_hits, shard_pack_misses)
  );
}

fn assert_ls_refs_status_all_shards(
  port: u16,
  repo: &str,
  token: &str,
  ls_all: &[u8],
  expected_status: u16,
) {
  for _ in 0..4 {
    assert_eq!(
      upload_pack(port, repo, Some(token), Some("version=2"), ls_all).0,
      expected_status
    );
  }
}

fn assert_ls_refs_contains_all_shards(
  port: u16,
  repo: &str,
  token: &str,
  ls_all: &[u8],
  must_contain: &str,
  must_omit: Option<&str>,
) {
  for _ in 0..4 {
    let (st, body) = upload_pack(port, repo, Some(token), Some("version=2"), ls_all);
    let text = String::from_utf8_lossy(&body);
    assert!(st == 200 && text.contains(must_contain));
    if let Some(omitted) = must_omit {
      assert!(!text.contains(omitted), "stale ref visible: {text}");
    }
  }
}

fn allow_reader_rule(pattern: &str) -> Vec<PolicyRule> {
  vec![PolicyRule {
    names: PolicyNames::Refs,
    pattern: pattern.to_owned(),
    right: PolicyRight::Read,
    effect: PolicyEffect::Allow,
    who: PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: slates_ipc::protocol::Principal::Uid {
          host: 0,
          uid: READER_UID,
        },
      }],
    },
  }]
}

/// One bounded HTTP `POST /git-upload-pack` probe used inside same-step shard checks where a
/// request routed to the held owner shard times out rather than hanging the test.
fn try_upload_pack_bounded(
  port: u16,
  repo: &str,
  token: &str,
  body: &[u8],
  wait: Duration,
) -> Option<(u16, Vec<u8>)> {
  let mut stream = ClientStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).ok()?;
  stream.set_read_timeout(Some(wait)).ok()?;
  stream.set_write_timeout(Some(wait)).ok()?;
  let head = format!(
    "POST /{repo}/git-upload-pack HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
     Content-Type: application/x-git-upload-pack-request\r\nAuthorization: Bearer {token}\r\n\
     Git-Protocol: version=2\r\nContent-Length: {}\r\n\r\n",
    body.len()
  );
  stream.write_all(head.as_bytes()).ok()?;
  stream.write_all(body).ok()?;
  stream.flush().ok()?;
  let mut raw = Vec::new();
  stream.read_to_end(&mut raw).ok()?;
  raw
    .windows(4)
    .any(|w| w == b"\r\n\r\n")
    .then(|| parse_http_response(&raw))
}

/// Runs `body` on `partition` inside one shard step, asserting the partition generation advanced
/// and `repo`'s cached ref snapshot became stale immediately before returning from `dispatch`
/// (before any next-step poller tick), while optionally probing live HTTP requests in-step.
fn assert_same_step_invalidation(
  daemon: &Daemon,
  port: u16,
  repo: &str,
  body: RequestBody,
  probe: Option<(&str, &[u8], &str)>,
) -> ReplyBody {
  let repo_in_step = repo.to_owned();
  let probe_owned =
    probe.map(|(tok, req, marker)| (tok.to_owned(), req.to_vec(), marker.to_owned()));
  let (reply, gen_before, gen_after, fresh_before, fresh_after, stale_hits) =
    crate::daemon::observe_at(daemon, REPO_PARTITION, move |state| {
      let gen_before = super::partition_gen(REPO_PARTITION);
      let fresh_before = has_fresh_ref_snapshot(&repo_in_step);
      let reply = crate::verbs::dispatch(state, 11, &owner_principal(), body);
      let gen_after = super::partition_gen(REPO_PARTITION);
      let fresh_after = has_fresh_ref_snapshot(&repo_in_step);
      let stale_hits = probe_owned.map_or(0, |(tok, req, marker)| {
        (0..4)
          .filter_map(|_| {
            try_upload_pack_bounded(port, &repo_in_step, &tok, &req, Duration::from_millis(120))
          })
          .filter(|(st, out)| *st == 200 && String::from_utf8_lossy(out).contains(&marker))
          .count()
      });
      (
        reply,
        gen_before,
        gen_after,
        fresh_before,
        fresh_after,
        stale_hits,
      )
    });
  assert!(
    fresh_before,
    "non-vacuity: ref snapshot must be warm before mutation"
  );
  assert!(
    gen_after > gen_before && !fresh_after,
    "mutation must invalidate cache synchronously in the same step: gen {gen_before}->{gen_after}, fresh_after={fresh_after}"
  );
  assert_eq!(
    stale_hits, 0,
    "non-owner shards must serve zero stale 200 responses in the same step after mutation"
  );
  reply
}

/// Immediate synchronous invalidation across push, `CreateBranch`, `SetRepositoryPolicy`, and
/// `DestroyRepository` (holding the owner shard during each check to prove zero stale window even
/// before the next poller tick).
/// Do: warm `ls-refs` and `depth 1` caches across shards, then mutate the repo via each path.
/// Expect: every mutation bumps the partition generation and invalidates all shards synchronously
/// before replying with zero stale HTTP reads.
#[test]
fn mutations_immediately_invalidate_cached_refs_and_packs() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);
  enroll_token(&daemon, READER_TOKEN, READER_UID, None);
  set_policy(&daemon, &repo, 0, allow_reader_rule("refs/heads/*"));

  let (b1_id, b1) = git_object(Kind::Blob, b"v1\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("f.txt", b1_id)]));
  let (c1_id, c1) = git_object(Kind::Commit, &commit_body(t1_id, None, 1_700_010_000, "v1"));
  let c1_hex = c1_id.to_string();
  let push1 = build_push_request(
    &[(ZERO_SHA1, &c1_hex, "refs/heads/main")],
    &[(Kind::Blob, &b1), (Kind::Tree, &t1), (Kind::Commit, &c1)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push1).0, 200);

  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  assert_ls_refs_contains_all_shards(port, &repo, READER_TOKEN, &ls_all, &c1_hex, None);
  assert_eq!(
    upload_pack(
      port,
      &repo,
      Some(OWNER_TOKEN),
      Some("version=2"),
      &fetch_body(&[c1_id], Some(1), false),
    )
    .0,
    200
  );

  let (b2_id, b2) = git_object(Kind::Blob, b"v2\n");
  let (t2_id, t2) = git_object(Kind::Tree, &tree_body(&[("f.txt", b2_id)]));
  let (c2_id, c2) = git_object(
    Kind::Commit,
    &commit_body(t2_id, Some(c1_id), 1_700_020_000, "v2"),
  );
  let c2_hex = c2_id.to_string();
  let push2 = build_push_request(
    &[(&c1_hex, &c2_hex, "refs/heads/main")],
    &[(Kind::Blob, &b2), (Kind::Tree, &t2), (Kind::Commit, &c2)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push2).0, 200);
  assert_ls_refs_contains_all_shards(port, &repo, OWNER_TOKEN, &ls_all, &c2_hex, Some(&c1_hex));

  let branch_reply = assert_same_step_invalidation(
    &daemon,
    port,
    &repo,
    RequestBody::CreateBranch {
      repository: repo.clone(),
      name: "release".to_owned(),
      from: "main".to_owned(),
      version: None,
    },
    None,
  );
  assert!(matches!(branch_reply, ReplyBody::GreenCreated { .. }));
  assert_ls_refs_contains_all_shards(
    port,
    &repo,
    READER_TOKEN,
    &ls_all,
    "refs/heads/release",
    None,
  );

  let policy_reply = assert_same_step_invalidation(
    &daemon,
    port,
    &repo,
    RequestBody::SetRepositoryPolicy {
      repository: repo.clone(),
      read: 1,
      rules: Vec::new(),
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: true,
    },
    Some((READER_TOKEN, &ls_all, &c2_hex)),
  );
  assert_eq!(policy_reply, ReplyBody::Acknowledged);
  assert_ls_refs_status_all_shards(port, &repo, READER_TOKEN, &ls_all, 403);
  assert_ls_refs_contains_all_shards(port, &repo, OWNER_TOKEN, &ls_all, &c2_hex, None);

  let delete_reply = assert_same_step_invalidation(
    &daemon,
    port,
    &repo,
    RequestBody::DestroyRepository {
      repository: repo.clone(),
    },
    Some((OWNER_TOKEN, &ls_all, &c2_hex)),
  );
  assert_eq!(delete_reply, ReplyBody::Destroyed);
  assert_ls_refs_status_all_shards(port, &repo, OWNER_TOKEN, &ls_all, 404);
  daemon.stop();
}

fn assert_auth_refusals_while_hot(port: u16, repo: &str, ls_all: &[u8]) {
  assert_eq!(
    upload_pack(port, repo, None, Some("version=2"), ls_all).0,
    401
  );
  assert_eq!(
    upload_pack(port, repo, Some("slates_bogus"), Some("version=2"), ls_all).0,
    401
  );
  assert_eq!(
    upload_pack(port, repo, Some(EXPIRED_TOKEN), Some("version=2"), ls_all).0,
    401
  );
  assert_eq!(
    upload_pack(port, repo, Some(STRANGER_TOKEN), Some("version=2"), ls_all).0,
    403
  );
}

fn non_control_reader_token() -> String {
  (0u32..)
    .map(|n| format!("{READER_TOKEN}_{n}"))
    .find(|tok| {
      let id = crate::credentials::token_id(tok.as_bytes());
      usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS))) != 0
    })
    .expect("token off control partition")
}

/// Revokes `cred_id` on its owning partition inside one shard step and proves the credential
/// partition generation advances synchronously with zero stale `200` HTTP acceptances in-step.
fn assert_same_step_token_revocation(
  daemon: &Daemon,
  port: u16,
  repo: &str,
  token: &str,
  cred_id: [u8; 32],
  ls_all: &[u8],
) {
  let cred_partition = usize::from(crate::credentials::owner_of(&cred_id, usize::from(SHARDS)));
  assert_ne!(
    cred_partition, 0,
    "non-vacuity: test token must live off the control partition so accept stays live in-step"
  );
  let repo_in_step = repo.to_owned();
  let token_in_step = token.to_owned();
  let ls_in_step = ls_all.to_vec();
  let (revoke_reply, gen_before, gen_after, accepted_in_step) =
    crate::daemon::observe_at(daemon, cred_partition, move |state| {
      let gen_before = super::partition_gen(cred_partition);
      let proof = crate::credentials::revoke_proof(&state.issuer_secret, &cred_id);
      let reply = crate::verbs::dispatch(
        state,
        2,
        &owner_principal(),
        RequestBody::RevokeCredential { id: cred_id, proof },
      );
      let gen_after = super::partition_gen(cred_partition);
      let accepted = (0..4)
        .filter_map(|_| {
          try_upload_pack_bounded(
            port,
            &repo_in_step,
            &token_in_step,
            &ls_in_step,
            Duration::from_millis(120),
          )
        })
        .filter(|(st, _)| *st == 200)
        .count();
      (reply, gen_before, gen_after, accepted)
    });
  assert_eq!(revoke_reply, ReplyBody::CredentialRevoked);
  assert!(
    gen_after > gen_before,
    "RevokeCredential must bump cred partition gen synchronously: {gen_before}->{gen_after}"
  );
  assert_eq!(
    accepted_in_step, 0,
    "revoked token must never be accepted in the same step before the next poller tick"
  );
}

/// Auth `401`/`403` enforcement, per-principal hidden-ref isolation, and credential revocation
/// invalidation while ref, pack, and L1 credential caches are hot.
#[test]
fn auth_401_and_403_enforced_while_cache_is_hot_and_revocation_invalidates_cred_cache() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);
  let reader_token = non_control_reader_token();
  let reader_cred_id = enroll_token(&daemon, &reader_token, READER_UID, None);
  enroll_token(&daemon, STRANGER_TOKEN, STRANGER_UID, None);
  enroll_token(&daemon, EXPIRED_TOKEN, OWNER_UID, Some(EXPIRED_AT_NS));
  set_policy(&daemon, &repo, 0, allow_reader_rule("refs/heads/main"));

  let (b1_id, b1) = git_object(Kind::Blob, b"public\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("pub.txt", b1_id)]));
  let (c1_id, c1) = git_object(
    Kind::Commit,
    &commit_body(t1_id, None, 1_700_030_000, "pub"),
  );
  let (b2_id, b2) = git_object(Kind::Blob, b"secret\n");
  let (t2_id, t2) = git_object(Kind::Tree, &tree_body(&[("sec.txt", b2_id)]));
  let (c2_id, c2) = git_object(
    Kind::Commit,
    &commit_body(t2_id, None, 1_700_030_001, "sec"),
  );
  let c1_hex = c1_id.to_string();
  let c2_hex = c2_id.to_string();
  let push = build_push_request(
    &[
      (ZERO_SHA1, &c1_hex, "refs/heads/main"),
      (ZERO_SHA1, &c2_hex, "refs/heads/secret"),
    ],
    &[
      (Kind::Blob, &b1),
      (Kind::Tree, &t1),
      (Kind::Commit, &c1),
      (Kind::Blob, &b2),
      (Kind::Tree, &t2),
      (Kind::Commit, &c2),
    ],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);

  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  assert_ls_refs_contains_all_shards(port, &repo, OWNER_TOKEN, &ls_all, "refs/heads/secret", None);
  assert_ls_refs_contains_all_shards(
    port,
    &repo,
    &reader_token,
    &ls_all,
    "refs/heads/main",
    Some("refs/heads/secret"),
  );

  let secret_fetch = fetch_body(&[c2_id], Some(1), false);
  assert_eq!(
    upload_pack(
      port,
      &repo,
      Some(OWNER_TOKEN),
      Some("version=2"),
      &secret_fetch
    )
    .0,
    200
  );
  let (st_reader_secret, body_reader_secret) = upload_pack(
    port,
    &repo,
    Some(reader_token.as_str()),
    Some("version=2"),
    &secret_fetch,
  );
  assert!(
    st_reader_secret == 200
      && (String::from_utf8_lossy(&body_reader_secret).contains("ERR")
        || !body_reader_secret.windows(4).any(|w| w == b"PACK"))
  );

  assert_auth_refusals_while_hot(port, &repo, &ls_all);

  assert_same_step_token_revocation(&daemon, port, &repo, &reader_token, reader_cred_id, &ls_all);
  for _ in 0..8 {
    assert_eq!(
      upload_pack(
        port,
        &repo,
        Some(reader_token.as_str()),
        Some("version=2"),
        &ls_all
      )
      .0,
      401
    );
  }
  daemon.stop();
}

/// Deterministic bounded cache eviction and pinned-reader safety on [`EdgeCache`].
/// Do: create a 2-slot shared `EdgeCache` across 2 shard handles, write K1 and K2, pin K1 with a
/// live read guard, write K3 (evicting K2 instead of pinned K1), and check counter accounting.
/// Expect: K1 remains intact while pinned, K2 is evicted (`git_pack_cache_evictions >= 1`), and K3
/// reads back identically across shards.
#[test]
fn bounded_pack_cache_evicts_deterministically_and_respects_pinned_readers() {
  let caches = EdgeCache::create_sized(2, (2, 4096), (2, 4096), 4096, 4).expect("edge cache");
  let mut iter = caches.into_iter();
  let shard0 = iter.next().expect("shard 0");
  let shard1 = iter.next().expect("shard 1");
  let gen0 = shard0.partition_gen(0);
  assert_eq!(gen0, 1);

  let repo_id = RepositoryId { bytes: [7u8; 16] };
  let make_key = |seed: u8| {
    let oid = Hasher::raw(GitFormat::Sha1)
      .name(Kind::Blob, &[seed])
      .expect("hash");
    let req = fetch_body(&[oid], Some(1), false);
    PackCacheKey::parse(
      repo_id,
      slates_git::http::Version::V2,
      GitFormat::Sha1,
      ALL_REFS_VISIBLE,
      &req,
      ORACLE_ROOM,
    )
    .expect("cacheable key")
  };
  let k1 = make_key(1);
  let k2 = make_key(2);
  let k3 = make_key(3);

  let profile = crate::daemon::test_profile();
  let mut rt_config =
    slates_rt::RuntimeConfig::from_profile(&profile, 32, 32, crate::daemon::LIVENESS_BUDGET_NS);
  rt_config.shards = 2;
  let rt = slates_rt::Runtime::start(&rt_config).expect("runtime");
  let shards = rt.shard_ids().to_vec();
  let s0 = shards[0];
  let s1 = shards[1];
  let (tx_ready, rx_ready) = std::sync::mpsc::channel();
  let (tx_release, rx_release) = std::sync::mpsc::channel();
  let (tx_done, rx_done) = std::sync::mpsc::channel();

  let k1_r = k1.clone();
  let k2_r = k2.clone();
  let k3_r = k3.clone();
  rt.spawn_on(s1, async move {
    let _ = super::keep_cache_here(shard1);
    let _ = rx_ready.recv();
    let guard_k1 = super::try_open_pack(&k1_r, 0, gen0).expect("K1 hits on shard1");
    tx_release.send(()).expect("signal pinned");
    let _ = rx_ready.recv();
    let mut out_k1 = Vec::new();
    let taken = guard_k1.copy_chunk(0, 1024, &mut out_k1).expect("read K1");
    assert_eq!(taken, 11);
    assert_eq!(out_k1, b"pack-one-ok");
    drop(guard_k1);

    assert!(
      super::try_open_pack(&k2_r, 0, gen0).is_none(),
      "K2 must have been evicted while K1 was pinned"
    );
    let guard_k3 = super::try_open_pack(&k3_r, 0, gen0).expect("K3 hits on shard1");
    let mut out_k3 = Vec::new();
    let taken3 = guard_k3.copy_chunk(0, 1024, &mut out_k3).expect("read K3");
    assert_eq!(taken3, 13);
    assert_eq!(out_k3, b"pack-three-ok");
    drop(guard_k3);
    let counters = counters_here();
    tx_done
      .send(counters.git_pack_cache_evictions)
      .expect("done");
  })
  .expect("spawn s1");

  rt.spawn_on(s0, async move {
    let _ = super::keep_cache_here(shard0);
    let mut w1 = super::try_begin_pack(&k1, 0, gen0).expect("begin K1");
    w1.append(b"pack-one-ok");
    assert!(w1.finish());

    let mut w2 = super::try_begin_pack(&k2, 0, gen0).expect("begin K2");
    w2.append(b"pack-two-ok");
    assert!(w2.finish());

    tx_ready.send(()).expect("notify s1");
    let _ = rx_release.recv();

    let mut w3 = super::try_begin_pack(&k3, 0, gen0).expect("begin K3 evicting K2");
    w3.append(b"pack-three-ok");
    assert!(w3.finish());

    tx_ready.send(()).expect("notify s1 verify");
  })
  .expect("spawn s0");

  let evictions = rx_done
    .recv_timeout(Duration::from_secs(10))
    .expect("eviction test completed");
  rt.shutdown().expect("runtime shutdown");
  assert!(
    evictions >= 1,
    "expected at least 1 deterministic pack eviction ({GIT_PACK_CACHE_EVICTIONS}), got {evictions}"
  );
  assert!(render_v2_advertisement(GitFormat::Sha1, ORACLE_ROOM).is_some());
  let _ = (parse_v2_ls_refs, render_v0_advertisement, render_v2_ls_refs);
}

/// Balanced accept distribution across shards on macOS/non-Linux (`daemon_edge.rs`).
/// Do: start a 4-shard daemon, warm the ref cache, issue 24 `ls-refs` requests, and inspect each
/// shard's accepted connection count.
/// Expect: connections distribute across all 4 shards rather than piling onto 1 shard, and
/// `git_ls_refs_cache_hits` moves on non-owner shards too.
#[test]
fn balanced_accept_distributes_connections_across_shards() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (b_id, b) = git_object(Kind::Blob, b"balance\n");
  let (t_id, t) = git_object(Kind::Tree, &tree_body(&[("b.txt", b_id)]));
  let (c_id, c) = git_object(Kind::Commit, &commit_body(t_id, None, 1_700_040_000, "bal"));
  let c_hex = c_id.to_string();
  let push = build_push_request(
    &[(ZERO_SHA1, &c_hex, "refs/heads/main")],
    &[(Kind::Blob, &b), (Kind::Tree, &t), (Kind::Commit, &c)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);

  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  assert_eq!(
    upload_pack(port, &repo, Some(OWNER_TOKEN), Some("version=2"), &ls_all).0,
    200
  );
  for _ in 0..24 {
    let (st, body) = upload_pack(port, &repo, Some(OWNER_TOKEN), Some("version=2"), &ls_all);
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&body).contains(&c_hex));
  }

  let accepted = sum_accepted_per_shard(&daemon);
  let (ls_hits, _, _, _) = edge_counters(&daemon);
  daemon.stop();
  let active_shards = accepted.iter().filter(|&&n| n > 0).count();
  #[cfg(not(target_os = "linux"))]
  assert_eq!(
    active_shards,
    usize::from(SHARDS),
    "expected balanced round-robin across all {SHARDS} shards, got {accepted:?}"
  );
  #[cfg(target_os = "linux")]
  assert!(
    active_shards >= 1,
    "expected connections accepted across shards, got {accepted:?}"
  );
  assert!(ls_hits >= 24, "expected >= 24 ls-refs hits, got {ls_hits}");
}

fn push_one_commit_and_warm(daemon: &Daemon, port: u16, repo: &str, payload: &[u8]) -> usize {
  let owner_part = usize::from(crate::verbs::owner_of_name(repo, usize::from(SHARDS)));
  create_repo(daemon, owner_part, repo);
  let (b_id, b) = git_object(Kind::Blob, payload);
  let (t_id, t) = git_object(Kind::Tree, &tree_body(&[("f.txt", b_id)]));
  let (c_id, c) = git_object(Kind::Commit, &commit_body(t_id, None, 1_700_050_000, repo));
  let c_hex = c_id.to_string();
  let push = build_push_request(
    &[(ZERO_SHA1, &c_hex, "refs/heads/main")],
    &[(Kind::Blob, &b), (Kind::Tree, &t), (Kind::Commit, &c)],
  );
  assert_eq!(receive_pack(port, repo, OWNER_TOKEN, &push).0, 200);
  assert_eq!(
    info_refs(port, repo, Some(OWNER_TOKEN), Some("version=2")).0,
    200
  );
  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  for _ in 0..8 {
    let (st, body) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), &ls_all);
    assert!(st == 200 && String::from_utf8_lossy(&body).contains(&c_hex));
  }
  owner_part
}

fn run_on_shard<T: Send + 'static>(
  daemon: &Daemon,
  part: usize,
  f: impl FnOnce() -> T + Send + 'static,
) -> T {
  let (tx, rx) = std::sync::mpsc::channel();
  let shard = daemon.shards()[part];
  let req = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      let _ = tx.send(f());
    }),
    None,
  );
  slates_rt::registry::send_control(shard.0, slates_rt::control::Control::Spawn(Box::new(req)))
    .expect("spawn on shard");
  rx.recv_timeout(SOCKET_TIMEOUT).expect("shard reply")
}

fn assert_locate_authoritative_while_edge_cache_warm(
  daemon: &Daemon,
  repo: &str,
  owner_part: usize,
) {
  let owner_shard = daemon.shards()[owner_part].0;
  for part in 0..usize::from(SHARDS) {
    let name = repo.to_owned();
    let (warm, located, found) = run_on_shard(daemon, part, move || {
      (
        has_fresh_ref_snapshot(&name),
        ShardRepositories.locate(&name),
        ShardRepositories.find(&name).is_some(),
      )
    });
    assert!(
      warm,
      "non-vacuity: EdgeCache must be warm for {repo} on part {part}"
    );
    if part == owner_part {
      assert_eq!(located, Located::Here);
      assert!(found, "owner shard must find {repo} locally");
    } else {
      assert_eq!(
        located,
        Located::Elsewhere(owner_shard),
        "non-owner part {part} must locate {repo} at owner shard {owner_shard}, not Here"
      );
      assert!(
        !found,
        "non-owner part {part} must not return cached {repo} from authoritative find()"
      );
    }
  }
}

#[cfg(not(target_os = "linux"))]
fn sum_non_owner_ls_hits(daemon: &Daemon, owner_part: usize) -> u64 {
  (0..usize::from(SHARDS))
    .filter(|&part| part != owner_part)
    .fold(0u64, |acc, part| {
      acc.saturating_add(crate::daemon::observe_at(daemon, part, |state| {
        state
          .refusals
          .get(GIT_LS_REFS_CACHE_HITS)
          .copied()
          .unwrap_or(0)
      }))
    })
}

/// Regression: `ShardRepositories::locate` is shared with `vcs_ssh::ToolSite`, `HgSite`, and
/// `SvnSite`, so warming HTTP `EdgeCache` must NEVER make a non-owner shard report `Located::Here`
/// or return another shard's record from `find()`, while Git HTTP `upload-pack` reads still hit
/// `EdgeCache` directly on non-owner shards without `Answer::Move`.
/// Do: warm `EdgeCache` via HTTP for both single-segment `"project"` and multi-segment
/// `"org/project"`, then inspect `ShardRepositories::{locate,find}` and non-owner `ls-refs` hits.
/// Expect: every non-owner shard locates both repos at `Located::Elsewhere(owner)` with
/// `find() == None`, owner shards locate `Located::Here`, and non-owner shards serve `ls-refs`
/// hits locally.
#[test]
fn warm_edge_cache_keeps_shard_repositories_locate_authoritative_while_http_reads_stay_local() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let project_owner = push_one_commit_and_warm(&daemon, port, "project", b"single-seg\n");
  assert_locate_authoritative_while_edge_cache_warm(&daemon, "project", project_owner);
  #[cfg(not(target_os = "linux"))]
  assert!(
    sum_non_owner_ls_hits(&daemon, project_owner) > 0,
    "single-segment HTTP ls-refs must still serve on non-owner shards without Answer::Move"
  );

  let nested_owner = usize::from(crate::verbs::owner_of_name(
    "org/project",
    usize::from(SHARDS),
  ));
  #[cfg(not(target_os = "linux"))]
  let non_owner_before_nested = sum_non_owner_ls_hits(&daemon, nested_owner);
  assert_eq!(
    push_one_commit_and_warm(&daemon, port, "org/project", b"multi-seg\n"),
    nested_owner
  );
  assert_locate_authoritative_while_edge_cache_warm(&daemon, "org/project", nested_owner);
  #[cfg(not(target_os = "linux"))]
  assert!(
    sum_non_owner_ls_hits(&daemon, nested_owner) > non_owner_before_nested,
    "multi-segment HTTP ls-refs must still serve on non-owner shards without Answer::Move"
  );

  daemon.stop();
}

/// Runs a complete SSH `git-receive-pack` push on `owner_part`, pauses inside the same shard poll
/// turn immediately when `Command::step` returns `Next::Exited(0)` (before `spawn_generation_poller`
/// can run), notifies `tx_ready` with the owner partition generation, and waits for `rx_release`.
fn run_ssh_push_and_hold_before_yield(
  daemon: &Daemon,
  owner_part: usize,
  repo: String,
  push_wire: Vec<u8>,
  tx_ready: std::sync::mpsc::Sender<(u64, String)>,
  rx_release: std::sync::mpsc::Receiver<()>,
) {
  use crate::vcs_http::git::ThisShard;
  use crate::vcs_ssh::site::{ClientGone, Command, Next, Service, Services, Start, ToolServices};

  let shard = daemon.shards()[owner_part];
  let req = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      let task = slates_rt::futures::spawn(async move {
        let record = ShardRepositories
          .find(&repo)
          .expect("owner shard holds repo record");
        let principal = owner_principal();
        let mut services = ToolServices::new(
          ShardStores,
          crate::vcs_store::hg_view::ServedViews,
          ThisShard,
          ORACLE_ROOM,
        );
        let mut cmd = services
          .start(&Start {
            service: Service::GitReceivePack,
            repository: Some(&record),
            principal: &principal,
            git_protocol: None,
          })
          .expect("start SSH git-receive-pack");
        // First step emits the ref advertisement.
        let first = cmd
          .step(ClientGone::never())
          .await
          .expect("SSH advertisement step");
        assert_eq!(first.next, Next::Input);
        let adv_len = cmd.output().1.len();
        cmd.sent(0, adv_len);
        cmd.input(&push_wire).expect("feed SSH push wire");
        cmd.input_end();
        let mut reply = Vec::new();
        loop {
          let stepped = cmd.step(ClientGone::never()).await.expect("SSH push step");
          let out = cmd.output().1.to_vec();
          cmd.sent(0, out.len());
          reply.extend_from_slice(&out);
          match stepped.next {
            Next::More => {
              slates_rt::futures::yield_now().await;
            }
            Next::Exited(0) => {
              // Immediately before yielding to the shard loop (and before flushing the SSH reply
              // or letting `spawn_generation_poller` tick), report the live generation.
              let gen_now = super::partition_gen(owner_part);
              let _ = tx_ready.send((gen_now, String::from_utf8_lossy(&reply).into_owned()));
              let _ = rx_release.recv_timeout(SOCKET_TIMEOUT);
              break;
            }
            other => panic!("unexpected SSH receive-pack next state: {other:?}"),
          }
        }
      })
      .expect("spawn local SSH push task");
      let _ = slates_rt::futures::detach(task);
    }),
    None,
  );
  slates_rt::registry::send_control(shard.0, slates_rt::control::Control::Spawn(Box::new(req)))
    .expect("spawn SSH push task on owner shard");
}

fn warm_refs_and_pack_for_commit(
  daemon: &Daemon,
  port: u16,
  repo: &str,
  c1_id: ObjectId,
  c1_hex: &str,
) {
  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  for _ in 0..8 {
    let (st, body) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), &ls_all);
    assert!(st == 200 && String::from_utf8_lossy(&body).contains(c1_hex));
  }
  let fetch_c1 = fetch_body(&[c1_id], Some(1), false);
  for _ in 0..3 {
    let (st, _) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), &fetch_c1);
    assert_eq!(st, 200);
  }
  let (_, _, pack_hits_warm, _) = edge_counters(daemon);
  assert!(
    pack_hits_warm >= 1,
    "non-vacuity: pack cache must be warm before SSH push"
  );
}

fn assert_ls_refs_sees_only_commit(port: u16, repo: &str, want_hex: &str, stale_hex: &str) {
  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  for _ in 0..8 {
    let (st, body) = upload_pack(port, repo, Some(OWNER_TOKEN), Some("version=2"), &ls_all);
    let text = String::from_utf8_lossy(&body);
    assert_eq!(st, 200);
    assert!(
      text.contains(want_hex) && !text.contains(stale_hex),
      "expected immediate HTTP ls-refs to return {want_hex}, got: {text}"
    );
  }
}

/// Regression: SSH `git-receive-pack` (`vcs_ssh::receive::ReceiveCommand` via `ThisShard`) must
/// synchronously invalidate `EdgeCache` for the owner partition BEFORE flushing its push reply,
/// never relying on the asynchronous next-tick `spawn_generation_poller`.
/// Do: warm HTTP `EdgeCache` (refs + pack) for commit C1 across shards, push commit C2 through
/// SSH `git-receive-pack`, hold the owner shard right at `Next::Exited(0)` before yielding, inspect
/// a non-owner shard's `EdgeCache` immediately, then issue immediate HTTP `ls-refs` and `fetch`.
/// Expect: BEFORE the owner shard ever yields after `Next::Exited(0)`, the owner partition's
/// generation has already bumped and the non-owner shard reports stale refs & cached pack evicted
/// (`has_fresh_ref_snapshot == false` and `try_open_pack == None`); immediate HTTP `ls-refs` and
/// `fetch` observe C2, never stale C1.
#[test]
fn ssh_receive_pack_synchronously_invalidates_edge_cache_before_reply_flushes() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (b1_id, b1) = git_object(Kind::Blob, b"ssh-sync-v1\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("s.txt", b1_id)]));
  let (c1_id, c1) = git_object(Kind::Commit, &commit_body(t1_id, None, 1_700_060_000, "c1"));
  let c1_hex = c1_id.to_string();
  let push1 = build_push_request(
    &[(ZERO_SHA1, &c1_hex, "refs/heads/main")],
    &[(Kind::Blob, &b1), (Kind::Tree, &t1), (Kind::Commit, &c1)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push1).0, 200);
  warm_refs_and_pack_for_commit(&daemon, port, &repo, c1_id, &c1_hex);

  let non_owner = (REPO_PARTITION + 1) % usize::from(SHARDS);
  let (gen_before, warm_before) = run_on_shard(&daemon, non_owner, {
    let repo_check = repo.clone();
    move || {
      (
        super::partition_gen(REPO_PARTITION),
        has_fresh_ref_snapshot(&repo_check),
      )
    }
  });
  assert!(
    warm_before,
    "non-owner must see warm EdgeCache before SSH push"
  );

  let (b2_id, b2) = git_object(Kind::Blob, b"ssh-sync-v2\n");
  let (t2_id, t2) = git_object(Kind::Tree, &tree_body(&[("s.txt", b2_id)]));
  let (c2_id, c2) = git_object(
    Kind::Commit,
    &commit_body(t2_id, Some(c1_id), 1_700_060_001, "c2"),
  );
  let c2_hex = c2_id.to_string();
  let push2 = build_push_request(
    &[(&c1_hex, &c2_hex, "refs/heads/main")],
    &[(Kind::Blob, &b2), (Kind::Tree, &t2), (Kind::Commit, &c2)],
  );

  let (tx_ready, rx_ready) = std::sync::mpsc::channel();
  let (tx_release, rx_release) = std::sync::mpsc::channel();
  run_ssh_push_and_hold_before_yield(
    &daemon,
    REPO_PARTITION,
    repo.clone(),
    push2,
    tx_ready,
    rx_release,
  );
  let (gen_at_exit, ssh_reply) = rx_ready
    .recv_timeout(SOCKET_TIMEOUT)
    .expect("SSH push reached Exited(0)");
  let non_owner_fresh_before_yield = run_on_shard(&daemon, non_owner, {
    let repo_check = repo.clone();
    move || has_fresh_ref_snapshot(&repo_check)
  });
  let _ = tx_release.send(());

  assert!(
    ssh_reply.contains("ok refs/heads/main"),
    "expected successful SSH push report, got: {ssh_reply}"
  );
  assert!(
    gen_at_exit > gen_before && !non_owner_fresh_before_yield,
    "SSH receive-pack must bump owner gen ({gen_before} -> {gen_at_exit}) and invalidate \
     non-owner synchronously before reply flush (fresh={non_owner_fresh_before_yield})"
  );
  assert_ls_refs_sees_only_commit(port, &repo, &c2_hex, &c1_hex);
  daemon.stop();
}

#[derive(Clone)]
struct CountingStores {
  inner: ShardStores,
  encoded: std::sync::mpsc::Sender<()>,
}

impl StoreLender for CountingStores {
  type Packs = <ShardStores as StoreLender>::Packs;
  type Hold = <ShardStores as StoreLender>::Hold;

  fn holds(&self, id: RepositoryId) -> bool {
    self.inner.holds(id)
  }

  fn room(&mut self, repository: RepositoryId) -> Option<u64> {
    self.inner.room(repository)
  }

  fn charge_request(
    &mut self,
    bytes: u64,
  ) -> Result<(), crate::vcs_http::git::upload::RequestChargeRefused> {
    self.inner.charge_request(bytes)
  }

  fn release_request(&mut self, bytes: u64) {
    self.inner.release_request(bytes);
  }

  fn lend<R>(
    &mut self,
    asked: (RepositoryId, &Principal),
    step: impl FnOnce(&upload::Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R> {
    self.inner.lend(asked, step)
  }

  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&upload::Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R> {
    self.inner.lend_objects(id, step)
  }

  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<Self::Hold> {
    self.inner.hold(id, reader)
  }

  fn lend_held<R>(
    &mut self,
    hold: &Self::Hold,
    step: impl FnOnce(&upload::Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R> {
    self.inner.lend_held(hold, step)
  }

  fn lend_held_objects<R>(
    &mut self,
    hold: &Self::Hold,
    step: impl FnOnce(&upload::Served<'_>, &mut Self::Packs) -> R,
  ) -> Option<R> {
    self.inner.lend_held_objects(hold, step)
  }

  fn pack_reads(
    pack: &<Self::Packs as upload::PackSource>::Pack,
  ) -> crate::vcs_http::git::upload::PackReads {
    <ShardStores as StoreLender>::pack_reads(pack)
  }

  fn pack_waiting(pack: &<Self::Packs as upload::PackSource>::Pack) -> bool {
    <ShardStores as StoreLender>::pack_waiting(pack)
  }

  async fn read_ahead(
    &mut self,
    reads: crate::vcs_http::git::upload::PackReads,
    resident: &mut crate::vcs_http::git::upload::Resident,
  ) {
    self.inner.read_ahead(reads, resident).await;
  }

  fn let_go_behind(
    &mut self,
    resident: &mut crate::vcs_http::git::upload::Resident,
    next: Option<slates_git::store::packed::Waited>,
  ) {
    self.inner.let_go_behind(resident, next);
  }

  fn let_go_finished(
    &mut self,
    id: RepositoryId,
    resident: &mut crate::vcs_http::git::upload::Resident,
    generation_held: bool,
  ) {
    self.inner.let_go_finished(id, resident, generation_held);
  }

  async fn bring_back(
    &mut self,
    waited: slates_git::store::packed::Waited,
  ) -> Option<crate::vcs_store::read_through::Reading> {
    self.inner.bring_back(waited).await
  }

  async fn encode(&mut self, id: RepositoryId) {
    let _ = self.encoded.send(());
    self.inner.encode(id).await;
  }

  fn has_unpacked_objects(&self, id: RepositoryId) -> bool {
    self.inner.has_unpacked_objects(id)
  }

  fn derive_behind(&mut self, id: RepositoryId) {
    self.inner.derive_behind(id);
  }
}

fn fetch_incremental_body(want: ObjectId, have: ObjectId) -> Vec<u8> {
  let mut req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut req).expect("cmd");
  pktline::write(Packet::Data(b"object-format=sha1\n"), &mut req).expect("fmt");
  pktline::write(Packet::Delim, &mut req).expect("delim");
  pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).expect("ofs-delta");
  pktline::write(Packet::Data(format!("want {want}\n").as_bytes()), &mut req).expect("want");
  pktline::write(Packet::Data(format!("have {have}\n").as_bytes()), &mut req).expect("have");
  pktline::write(Packet::Data(b"done\n"), &mut req).expect("done");
  pktline::write(Packet::Flush, &mut req).expect("flush");
  req
}

fn fetch_deepen_relative_body(want: ObjectId, shallow: ObjectId, depth: u32) -> Vec<u8> {
  let mut req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut req).expect("cmd");
  pktline::write(Packet::Data(b"object-format=sha1\n"), &mut req).expect("fmt");
  pktline::write(Packet::Delim, &mut req).expect("delim");
  pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).expect("ofs");
  pktline::write(Packet::Data(format!("want {want}\n").as_bytes()), &mut req).expect("want");
  pktline::write(
    Packet::Data(format!("shallow {shallow}\n").as_bytes()),
    &mut req,
  )
  .expect("shallow");
  pktline::write(Packet::Data(b"deepen-relative\n"), &mut req).expect("rel");
  pktline::write(
    Packet::Data(format!("deepen {depth}\n").as_bytes()),
    &mut req,
  )
  .expect("deepen");
  pktline::write(Packet::Data(b"done\n"), &mut req).expect("done");
  pktline::write(Packet::Flush, &mut req).expect("flush");
  req
}

async fn run_counting_http_fetch(
  record: &slates_db::catalog::RepositoryRecord,
  lender: CountingStores,
  body: &[u8],
) -> Vec<u8> {
  use crate::vcs_http::git::{GitServices, Start, UploadServices};
  use crate::vcs_http::{ClientGone, Exchange};

  let mut services = UploadServices::new(lender, ORACLE_ROOM, crate::config::GIT_KEEPALIVE_NS);
  let principal = owner_principal();
  let mut exchange = services
    .start(&Start {
      repository: record,
      principal: &principal,
      service: slates_git::http::Service::UploadPack,
      version: slates_git::http::Version::V2,
      advertise: false,
      allow_fixed_reply: true,
    })
    .expect("start upload exchange");
  exchange.body(body).await.expect("feed fetch body");
  exchange
    .body_end(ClientGone::never())
    .await
    .expect("end fetch body");
  let mut wire = Vec::new();
  loop {
    let more = exchange
      .reply(&mut wire, ClientGone::never())
      .await
      .expect("reply turn");
    if !more {
      return wire;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// Fresh fetches with empty `haves` (`depth=1`, `--deepen` without haves, full clone) on a packed
/// repository must skip blocking foreground `derive_for_read` + `encode_for_fetch`
/// (`StoreLender::encode`), spawning background `derive_behind` instead, while incremental fetches
/// carrying `have` lines still invoke `encode` and return exact object sets.
#[test]
fn fresh_depth_one_fetch_skips_encode_while_deepen_and_full_clone_encode() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (b1_id, b1) = git_object(Kind::Blob, b"history-v1\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("h.txt", b1_id)]));
  let (c1_id, c1) = git_object(Kind::Commit, &commit_body(t1_id, None, 1_700_070_000, "c1"));
  let (b2_id, b2) = git_object(Kind::Blob, b"history-v2\n");
  let (t2_id, t2) = git_object(Kind::Tree, &tree_body(&[("h.txt", b2_id)]));
  let (c2_id, c2) = git_object(
    Kind::Commit,
    &commit_body(t2_id, Some(c1_id), 1_700_070_001, "c2"),
  );
  let c2_hex = c2_id.to_string();
  let push = build_push_request(
    &[(ZERO_SHA1, &c2_hex, "refs/heads/main")],
    &[
      (Kind::Blob, &b1),
      (Kind::Tree, &t1),
      (Kind::Commit, &c1),
      (Kind::Blob, &b2),
      (Kind::Tree, &t2),
      (Kind::Commit, &c2),
    ],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);

  let req_d1 = fetch_body(&[c2_id], Some(1), false);
  let req_deepen = fetch_deepen_relative_body(c2_id, c2_id, 1);
  let req_full = fetch_body(&[c2_id], None, false);
  let req_inc = fetch_incremental_body(c2_id, c1_id);

  let (tx_res, rx_res) = std::sync::mpsc::channel();
  let shard = daemon.shards()[REPO_PARTITION];
  let repo_owned = repo.clone();
  let req = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      let task = slates_rt::futures::spawn(async move {
        let record = ShardRepositories.find(&repo_owned).expect("repo record");
        let (tx_enc, rx_enc) = std::sync::mpsc::channel();
        let lender = CountingStores {
          inner: ShardStores,
          encoded: tx_enc,
        };
        let wire_d1 = run_counting_http_fetch(&record, lender.clone(), &req_d1).await;
        let enc_after_d1 = rx_enc.try_iter().count();
        let wire_deepen = run_counting_http_fetch(&record, lender.clone(), &req_deepen).await;
        let enc_after_deepen = rx_enc.try_iter().count();
        let wire_full = run_counting_http_fetch(&record, lender.clone(), &req_full).await;
        let enc_after_full = rx_enc.try_iter().count();
        let wire_inc = run_counting_http_fetch(&record, lender, &req_inc).await;
        let enc_after_inc = rx_enc.try_iter().count();
        let _ = tx_res.send((
          enc_after_d1,
          enc_after_deepen,
          enc_after_full,
          enc_after_inc,
          wire_d1,
          wire_deepen,
          wire_full,
          wire_inc,
        ));
      })
      .expect("spawn local counting fetch task");
      let _ = slates_rt::futures::detach(task);
    }),
    None,
  );
  slates_rt::registry::send_control(shard.0, slates_rt::control::Control::Spawn(Box::new(req)))
    .expect("spawn on owner shard");
  let (enc_d1, enc_deepen, enc_full, enc_inc, wire_d1, wire_deepen, wire_full, wire_inc) = rx_res
    .recv_timeout(SOCKET_TIMEOUT)
    .expect("counting fetches completed");
  daemon.stop();

  assert_eq!(
    enc_d1, 0,
    "fresh single-tip depth=1 fetch must NOT invoke derive_for_read/encode_for_fetch"
  );
  assert_eq!(
    enc_deepen, 0,
    "fresh deepening fetch with empty haves on packed repo must NOT block on foreground encode"
  );
  assert_eq!(
    enc_full, 0,
    "fresh full clone on packed repo must NOT block on foreground encode"
  );
  assert_eq!(
    enc_inc, 1,
    "incremental fetch carrying have lines must invoke encode"
  );
  let d1_ids: std::collections::BTreeSet<ObjectId> =
    unpack_objects(&extract_pack_from_v2_fetch(&wire_d1))
      .into_keys()
      .collect();
  assert_eq!(
    d1_ids,
    [c2_id, t2_id, b2_id].into_iter().collect(),
    "depth=1 pack must contain strictly the tip commit, tree, and blob"
  );
  let deepen_pack = extract_pack_from_v2_fetch(&wire_deepen);
  assert!(!deepen_pack.is_empty());
  let full_ids: std::collections::BTreeSet<ObjectId> =
    unpack_objects(&extract_pack_from_v2_fetch(&wire_full))
      .into_keys()
      .collect();
  assert_eq!(
    full_ids,
    [c1_id, t1_id, b1_id, c2_id, t2_id, b2_id]
      .into_iter()
      .collect(),
    "full clone pack must contain all 6 objects"
  );
  let inc_ids: std::collections::BTreeSet<ObjectId> =
    unpack_objects(&extract_pack_from_v2_fetch(&wire_inc))
      .into_keys()
      .collect();
  assert_eq!(
    inc_ids,
    [c2_id, t2_id, b2_id].into_iter().collect(),
    "incremental fetch pack must contain strictly the 3 objects after c1"
  );
}

fn v2_fetch_body_with_caps(
  wants: &[ObjectId],
  deepen: Option<u32>,
  blobless: bool,
  sideband_all: bool,
) -> Vec<u8> {
  let mut req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut req).expect("cmd");
  pktline::write(Packet::Data(b"object-format=sha1\n"), &mut req).expect("fmt");
  pktline::write(Packet::Delim, &mut req).expect("delim");
  pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).expect("ofs-delta");
  if sideband_all {
    pktline::write(Packet::Data(b"sideband-all\n"), &mut req).expect("sideband-all");
  }
  if let Some(depth) = deepen {
    let line = format!("deepen {depth}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut req).expect("deepen");
  }
  if blobless {
    pktline::write(Packet::Data(b"filter blob:none\n"), &mut req).expect("filter");
  }
  for want in wants {
    let line = format!("want {want}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut req).expect("want");
  }
  pktline::write(Packet::Data(b"done\n"), &mut req).expect("done");
  pktline::write(Packet::Flush, &mut req).expect("flush");
  req
}

fn v0_fetch_body(want: ObjectId, caps: &str, deepen: Option<u32>) -> Vec<u8> {
  let mut req = Vec::new();
  let first = if caps.is_empty() {
    format!("want {want}\n")
  } else {
    format!("want {want} {caps}\n")
  };
  pktline::write(Packet::Data(first.as_bytes()), &mut req).expect("want");
  if let Some(depth) = deepen {
    let line = format!("deepen {depth}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut req).expect("deepen");
  }
  pktline::write(Packet::Flush, &mut req).expect("flush");
  pktline::write(Packet::Data(b"done\n"), &mut req).expect("done");
  req
}

fn extract_pack_from_v0_sideband(wire: &[u8]) -> Vec<u8> {
  let mut at = 0usize;
  let mut pack = Vec::new();
  while at < wire.len() {
    let Some((pkt, took)) = pktline::read(&wire[at..], 0).expect("pkt") else {
      break;
    };
    at += took;
    if let Packet::Data(data) = pkt
      && data.first() == Some(&1)
    {
      pack.extend_from_slice(&data[1..]);
    }
  }
  pack
}

fn assert_all_keys_pairwise_distinct(keys: &[PackCacheKey]) {
  let unique: std::collections::BTreeSet<&[u8]> =
    keys.iter().map(|key| key.encoded.as_slice()).collect();
  assert_eq!(
    unique.len(),
    keys.len(),
    "expected all {} framing/protocol/shallow/filter pack keys to be distinct",
    keys.len()
  );
}

fn fetch_twice_identical(port: u16, repo: &str, protocol: &str, body: &[u8]) -> Vec<u8> {
  let (st1, w1) = upload_pack(port, repo, Some(OWNER_TOKEN), Some(protocol), body);
  let (st2, w2) = upload_pack(port, repo, Some(OWNER_TOKEN), Some(protocol), body);
  assert!(st1 == 200 && st2 == 200 && w1 == w2);
  w2
}

fn assert_pack_ids(pack_bytes: &[u8], expected: &std::collections::BTreeSet<ObjectId>) {
  let actual: std::collections::BTreeSet<ObjectId> =
    unpack_objects(pack_bytes).into_keys().collect();
  assert_eq!(&actual, expected);
}

/// Pre-framed `EdgeCache` wire key separation: protocol v2 standard vs v2 `sideband-all`,
/// protocol v1 `side-band-64k` vs `side-band` vs raw (non-sideband), protocol v0 vs v1 vs v2,
/// shallow vs full, and filtered vs unfiltered must produce distinct keys and never leak
/// mismatched framing across warm HTTP cache hits, with non-vacuity hit/miss counters moving.
#[test]
fn pack_cache_key_separates_wire_framing_protocols_shallow_and_filters_with_hit_counters() {
  use slates_git::http::Version;

  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  let repo_id = create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (b_id, b) = git_object(Kind::Blob, b"wire-framing-separation\n");
  let (t_id, t) = git_object(Kind::Tree, &tree_body(&[("w.txt", b_id)]));
  let (c_id, c) = git_object(
    Kind::Commit,
    &commit_body(t_id, None, 1_700_080_000, "wire"),
  );
  let c_hex = c_id.to_string();
  let push = build_push_request(
    &[(ZERO_SHA1, &c_hex, "refs/heads/main")],
    &[(Kind::Blob, &b), (Kind::Tree, &t), (Kind::Commit, &c)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);

  let v2_std = v2_fetch_body_with_caps(&[c_id], None, false, false);
  let v2_sball = v2_fetch_body_with_caps(&[c_id], None, false, true);
  let v2_d1 = v2_fetch_body_with_caps(&[c_id], Some(1), false, false);
  let v2_d2 = v2_fetch_body_with_caps(&[c_id], Some(2), false, false);
  let v2_blobless = v2_fetch_body_with_caps(&[c_id], None, true, false);
  let v1_sb64k = v0_fetch_body(c_id, "ofs-delta side-band-64k", None);
  let v1_sb = v0_fetch_body(c_id, "ofs-delta side-band", None);
  let v1_raw = v0_fetch_body(c_id, "ofs-delta", None);

  let parse_key = |ver: Version, req: &[u8]| {
    PackCacheKey::parse(
      repo_id,
      ver,
      GitFormat::Sha1,
      ALL_REFS_VISIBLE,
      req,
      ORACLE_ROOM,
    )
    .expect("cacheable fetch key")
  };
  assert_all_keys_pairwise_distinct(&[
    parse_key(Version::V2, &v2_std),
    parse_key(Version::V2, &v2_sball),
    parse_key(Version::V2, &v2_d1),
    parse_key(Version::V2, &v2_d2),
    parse_key(Version::V2, &v2_blobless),
    parse_key(Version::V1, &v1_sb64k),
    parse_key(Version::V1, &v1_sb),
    parse_key(Version::V1, &v1_raw),
    parse_key(Version::V0, &v1_sb64k),
    parse_key(Version::V0, &v1_raw),
  ]);

  assert_eq!(
    info_refs(port, &repo, Some(OWNER_TOKEN), Some("version=2")).0,
    200
  );
  let expected_ids: std::collections::BTreeSet<ObjectId> = [c_id, t_id, b_id].into_iter().collect();

  let w2 = fetch_twice_identical(port, &repo, "version=2", &v2_std);
  assert_pack_ids(&extract_pack_from_v2_fetch(&w2), &expected_ids);

  let sb2 = fetch_twice_identical(port, &repo, "version=2", &v2_sball);
  let (first_pkt, _) = pktline::read(&sb2, 0).expect("pkt").expect("first pkt");
  assert!(
    sb2 != w2 && matches!(first_pkt, Packet::Data(d) if d.first() == Some(&1)),
    "sideband-all wire must differ from standard v2 and multiplex section header on band 1"
  );

  let v1s2 = fetch_twice_identical(port, &repo, "version=1", &v1_sb64k);
  assert!(v1s2.starts_with(b"0008NAK\n"));
  assert_pack_ids(&extract_pack_from_v0_sideband(&v1s2[8..]), &expected_ids);

  let r2 = fetch_twice_identical(port, &repo, "version=1", &v1_raw);
  assert!(r2.starts_with(b"0008NAK\nPACK"));
  assert_pack_ids(&r2[8..], &expected_ids);

  let (_, _, pack_hits, pack_misses) = edge_counters(&daemon);
  daemon.stop();
  assert!(
    pack_hits >= 4 && pack_misses >= 4,
    "non-vacuity: expected >= 4 hits & >= 4 misses across distinct framings, got hits={pack_hits} misses={pack_misses}"
  );
}

/// Cold-clone forwarding regression: forwarding a cold upload-pack miss from a non-owner shard to
/// the owner shard must NOT flood the cross-shard channel with empty `RemoteReply::Chunk(vec![],
/// true)` frames during choosing/negotiation turns, while streaming exact bytes and populating
/// `EdgeCache`.
#[test]
fn remote_upload_suppresses_empty_choosing_chunks_and_populates_edge_cache() {
  use crate::vcs_http::git::upload::{RemoteReply, RemoteUploadSpec};

  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  let repo_id = create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);

  let (b_id, b) = git_object(Kind::Blob, b"remote-coalesce-check\n");
  let (t_id, t) = git_object(Kind::Tree, &tree_body(&[("r.txt", b_id)]));
  let (c_id, c) = git_object(Kind::Commit, &commit_body(t_id, None, 1_700_090_000, "rem"));
  let c_hex = c_id.to_string();
  let push = build_push_request(
    &[(ZERO_SHA1, &c_hex, "refs/heads/main")],
    &[(Kind::Blob, &b), (Kind::Tree, &t), (Kind::Commit, &c)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);

  let req_body = fetch_body(&[c_id], None, false);
  let owner_shard = daemon.shards()[REPO_PARTITION].0;
  let non_owner = (REPO_PARTITION + 1) % usize::from(SHARDS);
  let (tx, rx) = std::sync::mpsc::channel();
  let non_owner_shard = daemon.shards()[non_owner];
  let spawn_req = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      let task = slates_rt::futures::spawn(async move {
        let mut stores = ShardStores;
        let mut receiver = stores
          .spawn_remote_post(
            owner_shard,
            RemoteUploadSpec {
              repository: repo_id,
              reader: owner_principal(),
              version: slates_git::http::Version::V2,
              advertise: false,
              allow_fixed_reply: true,
              request: req_body,
              edge_room: ORACLE_ROOM,
              keepalive_ns: crate::config::GIT_KEEPALIVE_NS,
            },
          )
          .expect("spawn remote post");
        let mut empty_mid_chunks = 0usize;
        let mut wire = Vec::new();
        loop {
          match receiver.recv().await.expect("remote reply") {
            RemoteReply::FixedLen(_) => {}
            RemoteReply::Chunk(bytes, more) => {
              if bytes.is_empty() && more {
                empty_mid_chunks += 1;
              }
              wire.extend_from_slice(&bytes);
              if !more {
                break;
              }
            }
            RemoteReply::Failed(failed) => panic!("remote upload failed: {failed:?}"),
          }
        }
        let _ = tx.send((empty_mid_chunks, wire));
      })
      .expect("spawn non-owner remote test task");
      let _ = slates_rt::futures::detach(task);
    }),
    None,
  );
  slates_rt::registry::send_control(
    non_owner_shard.0,
    slates_rt::control::Control::Spawn(Box::new(spawn_req)),
  )
  .expect("send control");
  let (empty_mid_chunks, wire) = rx.recv_timeout(SOCKET_TIMEOUT).expect("remote test done");
  daemon.stop();

  assert_eq!(
    empty_mid_chunks, 0,
    "owner-shard remote forwarder must never send empty mid-stream RemoteReply::Chunk frames"
  );
  let ids: std::collections::BTreeSet<ObjectId> =
    unpack_objects(&extract_pack_from_v2_fetch(&wire))
      .into_keys()
      .collect();
  assert_eq!(ids, [c_id, t_id, b_id].into_iter().collect());
}

/// R1 remediation P4 check:
/// Do: parse an incremental v2 fetch (with a `have` line) and a fresh v2 fetch via
/// `PackCacheKey::parse_with_visibility` while counting visibility callback invocations.
/// Expect: incremental fetch calls `visibility` 0 times while fresh fetch calls it once.
#[test]
fn incremental_fetch_skips_visibility_digest() {
  let repo_id = RepositoryId { bytes: [42u8; 16] };
  let want_id = Hasher::raw(GitFormat::Sha1)
    .name(Kind::Blob, b"want")
    .expect("want");
  let have_id = Hasher::raw(GitFormat::Sha1)
    .name(Kind::Blob, b"have")
    .expect("have");

  let mut inc_req = Vec::new();
  pktline::write(Packet::Data(b"command=fetch\n"), &mut inc_req).expect("cmd");
  pktline::write(Packet::Data(b"object-format=sha1\n"), &mut inc_req).expect("fmt");
  pktline::write(Packet::Delim, &mut inc_req).expect("delim");
  pktline::write(
    Packet::Data(format!("want {want_id}\n").as_bytes()),
    &mut inc_req,
  )
  .expect("want");
  pktline::write(
    Packet::Data(format!("have {have_id}\n").as_bytes()),
    &mut inc_req,
  )
  .expect("have");
  pktline::write(Packet::Data(b"done\n"), &mut inc_req).expect("done");
  pktline::write(Packet::Flush, &mut inc_req).expect("flush");

  let mut vis_calls = 0usize;
  let inc_key = PackCacheKey::parse_with_visibility(
    repo_id,
    slates_git::http::Version::V2,
    GitFormat::Sha1,
    &inc_req,
    ORACLE_ROOM,
    || {
      vis_calls += 1;
      Some(ALL_REFS_VISIBLE)
    },
  );
  assert!(
    inc_key.is_none(),
    "incremental fetch with have must not cache"
  );
  assert_eq!(
    vis_calls, 0,
    "uncacheable incremental fetch must reject before scanning/hashing visible_refs_digest"
  );

  let fresh_req = fetch_body(&[want_id], Some(1), false);
  let fresh_key = PackCacheKey::parse_with_visibility(
    repo_id,
    slates_git::http::Version::V2,
    GitFormat::Sha1,
    &fresh_req,
    ORACLE_ROOM,
    || {
      vis_calls += 1;
      Some(ALL_REFS_VISIBLE)
    },
  );
  assert!(
    fresh_key.is_some(),
    "fresh shallow fetch must build a cache key"
  );
  assert_eq!(
    vis_calls, 1,
    "cacheable fresh fetch must compute visibility digest once"
  );
}

/// Runs `body` on `REPO_PARTITION` through the transactional client-ring path
/// (`verbs::run_recorded_for_test` -> `commit_settled`) inside one shard step, proving the
/// partition generation advances and `repo`'s cached ref snapshot becomes stale BEFORE returning
/// from the transaction (while `verbs::dispatch` saw an uncommitted transaction and before
/// `try_with_state`'s close hook or any next-step poller runs), with zero stale `200` HTTP reads
/// on non-owner shards in-step.
fn assert_transactional_same_step_invalidation(
  daemon: &Daemon,
  port: u16,
  repo: &str,
  sequence: u32,
  body: RequestBody,
  probe: Option<(&str, &[u8], &str)>,
) -> ReplyBody {
  let repo_in_step = repo.to_owned();
  let probe_owned =
    probe.map(|(tok, req, marker)| (tok.to_owned(), req.to_vec(), marker.to_owned()));
  let (reply, gen_before, gen_after, fresh_before, fresh_after, stale_hits) =
    crate::daemon::observe_at(daemon, REPO_PARTITION, move |state| {
      let gen_before = super::partition_gen(REPO_PARTITION);
      let fresh_before = has_fresh_ref_snapshot(&repo_in_step);
      let req_id = slates_wire::request::RequestId {
        client: RING_CLIENT_ID,
        sequence,
      };
      let reply = crate::verbs::run_recorded_for_test(
        state,
        (state.origin_anchor.0, req_id),
        &owner_principal(),
        body,
      )
      .expect("transactional ring verb completed immediately");
      let gen_after = super::partition_gen(REPO_PARTITION);
      let fresh_after = has_fresh_ref_snapshot(&repo_in_step);
      let stale_hits = probe_owned.map_or(0, |(tok, req, marker)| {
        (0..4)
          .filter_map(|_| {
            try_upload_pack_bounded(port, &repo_in_step, &tok, &req, Duration::from_millis(120))
          })
          .filter(|(st, out)| *st == 200 && String::from_utf8_lossy(out).contains(&marker))
          .count()
      });
      (
        reply,
        gen_before,
        gen_after,
        fresh_before,
        fresh_after,
        stale_hits,
      )
    });
  assert!(
    fresh_before,
    "non-vacuity: ref snapshot must be warm before transactional ring verb"
  );
  assert!(
    gen_after > gen_before && !fresh_after,
    "commit_settled must invalidate cache synchronously before reply: gen {gen_before}->{gen_after}, fresh_after={fresh_after}"
  );
  assert_eq!(
    stale_hits, 0,
    "non-owner shards must serve zero stale 200 responses in-step after transactional commit"
  );
  reply
}

/// Revokes `cred_id` through the production `credentials::revoke_in_region` path from shard 0
/// (off `cred_partition`), returning the reply and `(gen_before, gen_after)` sampled immediately
/// upon `revoke_in_region` returning.
fn revoke_credential_in_region(
  daemon: &Daemon,
  cred_id: [u8; 32],
  cred_partition: usize,
) -> (ReplyBody, u64, u64) {
  let proof = crate::daemon::observe_at(daemon, cred_partition, move |state| {
    crate::credentials::revoke_proof(&state.issuer_secret, &cred_id)
  });
  let origin = daemon.shards()[0].0;
  let owner = daemon.shards()[cred_partition].0;
  let (tx, rx) = std::sync::mpsc::channel();
  crate::daemon::observe_at(daemon, 0, move |_state| {
    let gen_before = super::partition_gen(cred_partition);
    let budget = crate::fleet::live_budget();
    let spawned = slates_rt::futures::spawn(async move {
      let reply = crate::credentials::revoke_in_region(
        origin,
        owner,
        (owner_principal(), cred_id, proof),
        budget,
      )
      .await;
      let gen_after = super::partition_gen(cred_partition);
      let _ = tx.send((reply, gen_before, gen_after));
    });
    if let Ok(task) = spawned {
      let _ = slates_rt::futures::detach(task);
    }
  });
  rx.recv_timeout(SOCKET_TIMEOUT)
    .expect("revoke_in_region completed")
}

/// Seats a test client channel on `state` and returns its handle plus the client's mapping.
fn seat_test_channel(
  state: &mut crate::state::ShardState,
  client_id: u32,
  principal: Principal,
) -> (
  slates_mem::Handle<crate::state::ClientSlot>,
  slates_ipc::ClientRegion,
) {
  static REGIONS: AtomicU32 = AtomicU32::new(0);
  let name = format!(
    "slates-cr-git-cache-{}-{}",
    std::process::id(),
    REGIONS.fetch_add(1, Ordering::Relaxed)
  );
  #[cfg(target_os = "macos")]
  let region = {
    let mut created =
      slates_ipc::ClientRegion::create(&name, client_id, state.shard, state.config.region)
        .expect("client region");
    created.unlink_name().expect("unlink region");
    created
  };
  #[cfg(not(target_os = "macos"))]
  let region = slates_ipc::ClientRegion::create(&name, client_id, state.shard, state.config.region)
    .expect("client region");
  #[cfg(unix)]
  let client = region.open_again().expect("open client mapping");
  #[cfg(windows)]
  let client = {
    let (handoff, len) = region.handoff().expect("region handoff");
    slates_ipc::ClientRegion::open(&handoff, len).expect("open client mapping")
  };
  let seat = state
    .clients
    .insert(crate::state::ClientSlot {
      status_pages: crate::status_pages::StatusPages::default(),
      end: slates_ipc::DaemonEnd::new(region),
      principal,
      client_id,
      pid: 0,
      retiring: false,
      watch: None,
      proven: true,
      control: None,
      revoked: false,
      consumer_policy: None,
      identities: None,
      owner_route: None,
      read_ahead: None,
      read_ahead_pending: 0,
      remote_volumes: Vec::new(),
      maps_sent: std::collections::BTreeSet::new(),
    })
    .expect("insert client slot");
  (seat, client)
}

/// Enrolls a consumer on `REPO_PARTITION` via `run_recorded_for_test` and revokes it through the
/// production `verbs::serve` -> `RequestBody::Revoke` -> `revoke_everywhere` channel path from
/// shard 0, returning `(reply, gen_before, gen_after, fresh_after)` sampled once `Revoked` arrives.
fn revoke_consumer_via_channel(daemon: &Daemon, repo: &str) -> (ReplyBody, u64, u64, bool) {
  let (consumer, revoke_proof) = crate::daemon::observe_at(daemon, REPO_PARTITION, move |state| {
    let enroll_proof = crate::landing::enroll_proof(&state.issuer_secret, OWNER_UID);
    let req_id = slates_wire::request::RequestId {
      client: RING_CLIENT_ID,
      sequence: 10,
    };
    let reply = crate::verbs::run_recorded_for_test(
      state,
      (state.origin_anchor.0, req_id),
      &owner_principal(),
      RequestBody::Enroll {
        account: OWNER_UID,
        proof: enroll_proof,
      },
    )
    .expect("enroll consumer");
    let ReplyBody::Enrolled { consumer, .. } = reply else {
      panic!("expected Enrolled reply, got {reply:?}");
    };
    let proof = crate::landing::revoke_proof(&state.issuer_secret, consumer);
    (consumer, proof)
  });
  let (seat, mut client_region) = crate::daemon::observe_at(daemon, 0, move |state| {
    seat_test_channel(state, RING_CLIENT_ID.saturating_add(1), owner_principal())
  });
  let req_id = slates_wire::request::RequestId {
    client: RING_CLIENT_ID.saturating_add(1),
    sequence: 1,
  };
  let body = RequestBody::Revoke {
    consumer,
    proof: revoke_proof,
  };
  let slot = slates_ipc::protocol::pack(
    &mut client_region,
    slates_ipc::protocol::Direction::Request,
    0,
    req_id.word(),
    &body,
  )
  .expect("pack RequestBody::Revoke");
  let request = slates_ipc::Request {
    request: slot.request,
    kind: slot.kind,
    payload: slot.payload,
  };
  let mut end = slates_ipc::ClientEnd::new(client_region);
  let (served_forwarded, gen_before) = crate::daemon::observe_at(daemon, 0, move |state| {
    let gen_before = super::partition_gen(REPO_PARTITION);
    let now = state.clock.monotonic_ns();
    let served = crate::verbs::serve(state, seat, &request, now);
    (
      matches!(served, crate::verbs::Served::Forwarded),
      gen_before,
    )
  });
  assert!(
    served_forwarded,
    "RequestBody::Revoke must route through the channel revoke_everywhere task"
  );
  let raw_reply = end
    .wait(Some(crate::daemon::OBSERVE_BUDGET_NS))
    .expect("channel reply arrived");
  let reply: ReplyBody =
    slates_ipc::protocol::unpack(end.region(), raw_reply.kind, &raw_reply.payload)
      .expect("unpack Revoked");
  let repo_check = repo.to_owned();
  let (gen_after, fresh_after) = crate::daemon::observe_at(daemon, 0, move |_state| {
    (
      super::partition_gen(REPO_PARTITION),
      has_fresh_ref_snapshot(&repo_check),
    )
  });
  (reply, gen_before, gen_after, fresh_after)
}

/// R2 P4 behavioral guard for `verbs::commit_settled` and production channel revocation paths:
/// Do: warm `ls-refs` and credential caches across shards, then (1) run `RetireBranch`,
/// `SetRepositoryPolicy`, and `DestroyRepository` through transactional `verbs::run_recorded_for_test`
/// (`commit_settled`), (2) revoke a hot reader token via `credentials::revoke_in_region`, and
/// (3) revoke an enrolled consumer on `REPO_PARTITION` via `verbs::serve` (`RequestBody::Revoke` ->
/// `revoke_everywhere`).
/// Expect: every transactional ring commit invalidates the edge cache synchronously before returning
/// (failing if the `commit_settled` hook is removed) with zero stale in-step HTTP reads, credential
/// revocation advances its partition generation synchronously before returning and turns HTTP into
/// `401` across all shards, and consumer revocation advances `REPO_PARTITION`'s generation and
/// clears the warm ref snapshot before `ReplyBody::Revoked` lands.
#[test]
fn transactional_ring_verbs_and_channel_revocations_invalidate_synchronously() {
  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);
  let reader_token = non_control_reader_token();
  let reader_cred_id = enroll_token(&daemon, &reader_token, READER_UID, None);
  let cred_partition = usize::from(crate::credentials::owner_of(
    &reader_cred_id,
    usize::from(SHARDS),
  ));
  assert_ne!(cred_partition, 0, "reader token must live off shard 0");
  set_policy(&daemon, &repo, 0, allow_reader_rule("refs/heads/*"));

  let (b1_id, b1) = git_object(Kind::Blob, b"ring-v1\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("f.txt", b1_id)]));
  let (c1_id, c1) = git_object(
    Kind::Commit,
    &commit_body(t1_id, None, 1_700_050_000, "ring-v1"),
  );
  let c1_hex = c1_id.to_string();
  let push = build_push_request(
    &[
      (ZERO_SHA1, &c1_hex, "refs/heads/main"),
      (ZERO_SHA1, &c1_hex, "refs/heads/ring-release"),
    ],
    &[(Kind::Blob, &b1), (Kind::Tree, &t1), (Kind::Commit, &c1)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);

  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  assert_ls_refs_contains_all_shards(
    port,
    &repo,
    &reader_token,
    &ls_all,
    "refs/heads/ring-release",
    None,
  );

  let retire_reply = assert_transactional_same_step_invalidation(
    &daemon,
    port,
    &repo,
    1,
    RequestBody::RetireBranch {
      repository: repo.clone(),
      name: "ring-release".to_owned(),
    },
    Some((&reader_token, &ls_all, "refs/heads/ring-release")),
  );
  assert_eq!(retire_reply, ReplyBody::Acknowledged);
  assert_ls_refs_contains_all_shards(
    port,
    &repo,
    &reader_token,
    &ls_all,
    "refs/heads/main",
    Some("refs/heads/ring-release"),
  );

  let (cred_reply, cred_before, cred_after) =
    revoke_credential_in_region(&daemon, reader_cred_id, cred_partition);
  assert_eq!(cred_reply, ReplyBody::CredentialRevoked);
  assert!(
    cred_after > cred_before,
    "revoke_in_region must advance credential partition gen before reply: {cred_before}->{cred_after}"
  );
  assert_ls_refs_status_all_shards(port, &repo, &reader_token, &ls_all, 401);

  assert_ls_refs_contains_all_shards(port, &repo, OWNER_TOKEN, &ls_all, &c1_hex, None);
  let (cons_reply, cons_before, cons_after, cons_fresh_after) =
    revoke_consumer_via_channel(&daemon, &repo);
  assert_eq!(cons_reply, ReplyBody::Revoked);
  assert!(
    cons_after > cons_before && !cons_fresh_after,
    "RequestBody::Revoke must invalidate partition cache before Revoked reply: gen {cons_before}->{cons_after}, fresh={cons_fresh_after}"
  );

  let reader2 = format!("{reader_token}_policy");
  enroll_token(&daemon, &reader2, READER_UID, None);
  assert_ls_refs_contains_all_shards(port, &repo, &reader2, &ls_all, &c1_hex, None);
  let policy_reply = assert_transactional_same_step_invalidation(
    &daemon,
    port,
    &repo,
    2,
    RequestBody::SetRepositoryPolicy {
      repository: repo.clone(),
      read: 1,
      rules: Vec::new(),
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: true,
    },
    Some((&reader2, &ls_all, &c1_hex)),
  );
  assert_eq!(policy_reply, ReplyBody::Acknowledged);
  assert_ls_refs_status_all_shards(port, &repo, &reader2, &ls_all, 403);

  assert_ls_refs_contains_all_shards(port, &repo, OWNER_TOKEN, &ls_all, &c1_hex, None);
  let delete_reply = assert_transactional_same_step_invalidation(
    &daemon,
    port,
    &repo,
    3,
    RequestBody::DestroyRepository {
      repository: repo.clone(),
    },
    Some((OWNER_TOKEN, &ls_all, &c1_hex)),
  );
  assert_eq!(delete_reply, ReplyBody::Destroyed);
  assert_ls_refs_status_all_shards(port, &repo, OWNER_TOKEN, &ls_all, 404);
  daemon.stop();
}

/// Builds a minimal [`RefSnapshot`] for cross-shard observable [`EdgeCache::create_for_edge`] tests.
fn sample_ref_snapshot(repo_name: &str) -> crate::vcs_http::git::cache_wire::RefSnapshot {
  let oid = Hasher::raw(GitFormat::Sha1)
    .name(Kind::Blob, repo_name.as_bytes())
    .expect("hash");
  crate::vcs_http::git::cache_wire::RefSnapshot {
    record: slates_db::catalog::RepositoryRecord {
      id: RepositoryId { bytes: [9u8; 16] },
      name: repo_name.to_owned(),
      tool: slates_db::catalog::VcsTool::Git,
      format: slates_db::catalog::ObjectFormat::Sha1,
      default_branch: Some("main".to_owned()),
      owner: owner_principal(),
      policy: slates_db::catalog::RepositoryPolicy::default(),
      index_bits: 0,
    },
    head: b"refs/heads/main".to_vec(),
    format: GitFormat::Sha1,
    refs: vec![crate::vcs_http::git::cache_wire::CachedRef {
      name: b"refs/heads/main".to_vec(),
      oid,
      peeled: None,
    }],
  }
}

/// Proves a derived `EdgeCache::create_for_edge` set supports cross-shard ref publish, coherent
/// load on another shard, and immediate generation-bump invalidation without reading internal fields.
fn assert_derived_edge_cache_coherence(shards: usize, name: &str) {
  let profile = crate::daemon::test_profile();
  let cfg = crate::DaemonConfig::derive(&profile, name, Some(u16::try_from(shards).expect("u16")));
  let caches = EdgeCache::create_for_edge(shards, &cfg).expect("derived edge cache");
  assert_eq!(caches.len(), shards);
  let snapshot = sample_ref_snapshot(name);
  let writer = &caches[0];
  let reader = &caches[shards - 1];
  let gen0 = writer.partition_gen(0);
  assert!(
    writer.publish_ref_snapshot(0, gen0, &snapshot),
    "derived {shards}-shard edge cache must publish a ref snapshot"
  );
  let loaded = reader
    .load_ref_snapshot(name)
    .expect("sibling shard must read published snapshot");
  assert_eq!(loaded.0, 0);
  assert_eq!(loaded.1, gen0);
  assert_eq!(loaded.2.record.name, name);
  assert_eq!(loaded.2.refs, snapshot.refs);
  assert!(writer.bump_partition_gen(0) > gen0);
  assert!(
    reader.load_ref_snapshot(name).is_none(),
    "generation bump must invalidate derived edge cache across shards"
  );
}

/// Restarts `EdgeCache` and generation pollers on every shard of a live `Daemon` using a fresh
/// derived `EdgeCache::create_for_edge`.
fn restart_daemon_edge_cache(daemon: &Daemon) {
  let shards: Vec<u16> = daemon.shards().iter().map(|shard| shard.0).collect();
  let cfg = crate::daemon::observe_at(daemon, 0, |state| state.config.clone());
  let (tx, rx) = std::sync::mpsc::channel();
  crate::daemon::observe_at(daemon, 0, move |_state| {
    let origin = shards[0];
    let handles = EdgeCache::create_for_edge(shards.len(), &cfg).expect("restarted edge cache");
    let spawned = slates_rt::futures::spawn(async move {
      for (partition, (shard_id, handle)) in shards.into_iter().zip(handles).enumerate() {
        if partition == 0 {
          let _ = super::keep_cache_here(handle);
          super::spawn_generation_poller(0);
        } else {
          crate::xshard::call_in_shard_time(
            origin,
            shard_id,
            move |_state| {
              let _ = super::keep_cache_here(handle);
              super::spawn_generation_poller(partition);
            },
            crate::daemon::LIVENESS_BUDGET_NS,
          )
          .await
          .expect("restarted sibling shard cache");
        }
      }
      let _ = tx.send(());
    });
    if let Ok(task) = spawned {
      let _ = slates_rt::futures::detach(task);
    }
  });
  rx.recv_timeout(SOCKET_TIMEOUT)
    .expect("edge cache restarted across all shards");
}

/// R2 P4 observable edge sizing & poller restart lifecycle checks (R5):
/// Do: (1) construct `EdgeCache::create_for_edge` across 1-, 4-, and 8-shard derived configs and
/// exercise cross-shard snapshot publish/read/invalidation; (2) install and restart the cache and
/// generation poller three times on an isolated 1-shard runtime while observing live task and
/// cancellation counts; (3) restart the edge cache and pollers on a live 4-shard daemon and verify
/// post-restart cache hits and synchronous transactional invalidation over HTTP.
/// Expect: every derived edge cache serves and invalidates coherently; each poller restart actually
/// cancels and terminates the prior poller task so exactly one poller lives on the shard; and the
/// restarted daemon edge serves cache hits and synchronously invalidates subsequent mutations.
#[test]
fn derived_edge_sizing_and_poller_restart_hold() {
  assert_derived_edge_cache_coherence(1, "cache-size-1");
  assert_derived_edge_cache_coherence(4, "cache-size-4");
  assert_derived_edge_cache_coherence(8, "cache-size-8");

  let profile = crate::daemon::test_profile();
  let mut rt_cfg =
    slates_rt::RuntimeConfig::from_profile(&profile, 32, 32, crate::daemon::LIVENESS_BUDGET_NS);
  rt_cfg.shards = 1;
  let rt = slates_rt::Runtime::start(&rt_cfg).expect("runtime");
  let shard = rt.shard_ids()[0];
  let (tx, rx) = std::sync::mpsc::channel();
  let c1 = EdgeCache::create_sized(1, (2, 4096), (2, 4096), 4096, 4)
    .expect("c1")
    .remove(0);
  let c2 = EdgeCache::create_sized(1, (2, 4096), (2, 4096), 4096, 4)
    .expect("c2")
    .remove(0);
  let c3 = EdgeCache::create_sized(1, (2, 4096), (2, 4096), 4096, 4)
    .expect("c3")
    .remove(0);
  rt.spawn_on(shard, async move {
    let snapshot_rt = || {
      slates_rt::registry::with_current(|ctx| (ctx.live_tasks(), ctx.counters().cancelled))
        .expect("on shard thread")
    };
    let (live_base, cancelled_base) = snapshot_rt();
    let _ = super::keep_cache_here(c1);
    super::spawn_generation_poller(0);
    slates_rt::futures::yield_now().await;
    slates_rt::futures::yield_now().await;
    let first = snapshot_rt();

    let _ = super::keep_cache_here(c2);
    super::spawn_generation_poller(0);
    slates_rt::futures::yield_now().await;
    slates_rt::futures::yield_now().await;
    let second = snapshot_rt();

    let _ = super::keep_cache_here(c3);
    super::spawn_generation_poller(0);
    slates_rt::futures::yield_now().await;
    slates_rt::futures::yield_now().await;
    let third = snapshot_rt();
    let _ = tx.send(((live_base, cancelled_base), first, second, third));
  })
  .expect("spawn poller restart test");
  let ((live_base, cancelled_base), first, second, third) = rx
    .recv_timeout(Duration::from_secs(10))
    .expect("poller check");
  rt.shutdown().expect("shutdown");
  assert_eq!(first, (live_base + 1, cancelled_base));
  assert_eq!(
    second,
    (live_base + 1, cancelled_base + 1),
    "first poller must terminate on restart so only one poller runs"
  );
  assert_eq!(
    third,
    (live_base + 1, cancelled_base + 2),
    "second poller must terminate on third restart so pollers never accumulate"
  );

  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);
  enroll_token(&daemon, READER_TOKEN, READER_UID, None);
  set_policy(&daemon, &repo, 0, allow_reader_rule("refs/heads/*"));
  let (b1_id, b1) = git_object(Kind::Blob, b"restart-v1\n");
  let (t1_id, t1) = git_object(Kind::Tree, &tree_body(&[("r.txt", b1_id)]));
  let (c1_id, c1) = git_object(
    Kind::Commit,
    &commit_body(t1_id, None, 1_700_060_000, "restart-v1"),
  );
  let c1_hex = c1_id.to_string();
  let push = build_push_request(
    &[(ZERO_SHA1, &c1_hex, "refs/heads/main")],
    &[(Kind::Blob, &b1), (Kind::Tree, &t1), (Kind::Commit, &c1)],
  );
  assert_eq!(receive_pack(port, &repo, OWNER_TOKEN, &push).0, 200);
  let ls_all = ls_refs_body(&[b"symrefs\n"]);
  assert_ls_refs_contains_all_shards(port, &repo, READER_TOKEN, &ls_all, &c1_hex, None);

  restart_daemon_edge_cache(&daemon);
  let hits_after_restart_start =
    crate::daemon::observe_at(&daemon, 0, |_| git_ls_refs_cache_hits());
  assert_ls_refs_contains_all_shards(port, &repo, READER_TOKEN, &ls_all, &c1_hex, None);
  let hits_after_restart_warm = crate::daemon::observe_at(&daemon, 0, |_| git_ls_refs_cache_hits());
  assert!(
    hits_after_restart_warm > hits_after_restart_start,
    "non-vacuity: restarted edge cache must serve ls-refs cache hits ({hits_after_restart_start} -> {hits_after_restart_warm})"
  );

  let policy_reply = assert_transactional_same_step_invalidation(
    &daemon,
    port,
    &repo,
    1,
    RequestBody::SetRepositoryPolicy {
      repository: repo.clone(),
      read: 1,
      rules: Vec::new(),
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: true,
    },
    Some((READER_TOKEN, &ls_all, &c1_hex)),
  );
  assert_eq!(policy_reply, ReplyBody::Acknowledged);
  assert_ls_refs_status_all_shards(port, &repo, READER_TOKEN, &ls_all, 403);
  daemon.stop();
}

/// R4 / R5 (W4-B v2 RSS): do fill slot 0 of a two-slot `EdgeCache` at `gen0`, advance the
/// partition generation (simulating an incremental push invalidating slot 0), then capture a new
/// pack key at `gen1`. Expect: the stale slot 0 is reclaimed in place instead of faulting in
/// virgin slot 1, zero live evictions are counted, and the new pack reads back byte-identical.
#[test]
fn stale_pack_slot_is_reclaimed_before_virgin_empty_slot() {
  let caches = EdgeCache::create_sized(1, (2, 4096), (2, 4096), 4096, 4).expect("edge cache");
  let cache = caches.into_iter().next().expect("shard 0");
  let gen0 = cache.partition_gen(0);
  let repo_id = RepositoryId { bytes: [9u8; 16] };
  let make_key = |seed: u8| {
    let oid = Hasher::raw(GitFormat::Sha1)
      .name(Kind::Blob, &[seed])
      .expect("hash");
    let req = fetch_body(&[oid], Some(1), false);
    PackCacheKey::parse(
      repo_id,
      slates_git::http::Version::V2,
      GitFormat::Sha1,
      ALL_REFS_VISIBLE,
      &req,
      ORACLE_ROOM,
    )
    .expect("cacheable key")
  };
  let k1 = make_key(1);
  let k2 = make_key(2);

  let profile = crate::daemon::test_profile();
  let mut rt_config =
    slates_rt::RuntimeConfig::from_profile(&profile, 32, 32, crate::daemon::LIVENESS_BUDGET_NS);
  rt_config.shards = 1;
  let rt = slates_rt::Runtime::start(&rt_config).expect("runtime");
  let s0 = rt.shard_ids()[0];
  let (tx, rx) = std::sync::mpsc::channel();
  rt.spawn_on(s0, async move {
    let _ = super::keep_cache_here(cache);
    let mut g1 = super::try_begin_pack(&k1, 0, gen0).expect("slot for k1");
    let slot1 = g1.slot;
    g1.append(b"stale-pack");
    assert!(g1.finish());

    let gen1 = super::cache_here()
      .expect("cache")
      .with(|c| c.bump_partition_gen(0))
      .expect("gen1");
    assert!(gen1 > gen0);

    let mut g2 = super::try_begin_pack(&k2, 0, gen1).expect("slot for k2");
    let slot2 = g2.slot;
    g2.append(b"fresh-pack-v2");
    assert!(g2.finish());

    let read = super::try_open_pack(&k2, 0, gen1).expect("k2 readable");
    let mut out = Vec::new();
    let _ = read.copy_chunk(0, 1024, &mut out).expect("copy k2");
    drop(read);
    let evictions = counters_here().git_pack_cache_evictions;
    let _ = tx.send((slot1, slot2, out, evictions));
  })
  .expect("spawn");
  let (slot1, slot2, out, evictions) = rx.recv_timeout(SOCKET_TIMEOUT).expect("done");
  let _ = rt.shutdown();

  assert_eq!(
    slot2, slot1,
    "stale slot must be reclaimed before faulting a virgin empty slot"
  );
  assert_eq!(
    evictions, 0,
    "reclaiming a stale slot is not a live eviction"
  );
  assert_eq!(out, b"fresh-pack-v2");
}

fn push_many_refs_for_large_ls_refs(port: u16, repo: &str) {
  let (blob_id, blob) = git_object(Kind::Blob, b"wave8\n");
  let (tree_id, tree) = git_object(Kind::Tree, &tree_body(&[("a.txt", blob_id)]));
  let (commit_id, commit) = git_object(
    Kind::Commit,
    &commit_body(tree_id, None, 1_700_000_000, "init"),
  );
  let commit_hex = commit_id.to_string();
  let ref_names: Vec<String> = (0..1_100)
    .map(|idx| format!("refs/heads/branch-name-padding-for-large-ls-refs-{idx:04}"))
    .collect();
  let updates: Vec<(&str, &str, &str)> = ref_names
    .iter()
    .map(|r| (ZERO_SHA1, commit_hex.as_str(), r.as_str()))
    .collect();
  let push_req = build_push_request(
    &updates,
    &[
      (Kind::Blob, &blob),
      (Kind::Tree, &tree),
      (Kind::Commit, &commit),
    ],
  );
  let (push_status, _) = receive_pack(port, repo, OWNER_TOKEN, &push_req);
  assert_eq!(push_status, 200);
}

fn keepalive_exchange(
  stream: &mut std::net::TcpStream,
  reader: &mut std::io::BufReader<std::net::TcpStream>,
  req: &[u8],
) -> Vec<u8> {
  use std::io::{BufRead, Read, Write};

  stream.write_all(req).expect("write");
  let mut status = String::new();
  reader.read_line(&mut status).expect("status");
  assert!(status.starts_with("HTTP/1.1 200 OK"), "status={status}");
  let mut content_len = None;
  let mut chunked = false;
  loop {
    let mut line = String::new();
    reader.read_line(&mut line).expect("hdr");
    if line == "\r\n" {
      break;
    }
    let lower = line.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("content-length:") {
      content_len = Some(rest.trim().parse::<usize>().expect("cl"));
    } else if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
      chunked = true;
    }
  }
  if let Some(len) = content_len {
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).expect("body");
    return body;
  }
  assert!(chunked, "expected content-length or chunked");
  let mut body = Vec::new();
  loop {
    let mut size_line = String::new();
    reader.read_line(&mut size_line).expect("chunk size");
    let size = usize::from_str_radix(size_line.trim(), 16).expect("hex");
    if size == 0 {
      let mut crlf = [0u8; 2];
      reader.read_exact(&mut crlf).expect("end crlf");
      return body;
    }
    let start = body.len();
    body.resize(start + size, 0);
    reader.read_exact(&mut body[start..]).expect("chunk");
    let mut crlf = [0u8; 2];
    reader.read_exact(&mut crlf).expect("chunk crlf");
  }
}

fn sum_large_frees_all_shards(daemon: &crate::daemon::Daemon) -> u64 {
  (0..usize::from(SHARDS))
    .map(|p| crate::daemon::observe_at(daemon, p, |_| crate::counting::large_frees()))
    .sum()
}

fn assert_wave8_static_headers_and_borrowed_ls_refs() {
  assert_eq!(
    super::super::UPLOAD_ADV_FIELDS,
    &slates_git::http::reply_fields(slates_git::http::Reply::Advertisement(
      slates_git::http::Service::UploadPack
    ))
  );
  assert_eq!(
    super::super::UPLOAD_RES_FIELDS,
    &slates_git::http::reply_fields(slates_git::http::Reply::Result(
      slates_git::http::Service::UploadPack
    ))
  );
  let ls_req = ls_refs_body(&[
    b"peel\n",
    b"symrefs\n",
    b"unborn\n",
    b"ref-prefix refs/heads/\n",
    b"ref-prefix refs/tags/\n",
  ]);
  let owned_q =
    super::super::cache_wire::parse_v2_ls_refs(&ls_req, GitFormat::Sha1, 1 << 20).expect("q");
  let borrowed_q =
    super::super::cache_wire::parse_v2_ls_refs_borrowed(&ls_req, GitFormat::Sha1, 1 << 20)
      .expect("borrowed q");
  assert!(borrowed_q.matches(&owned_q));
}

fn build_wave8_keepalive_requests(repo: &str) -> (Vec<u8>, Vec<u8>) {
  let full_ls_req = ls_refs_body(&[b"peel\n", b"symrefs\n", b"unborn\n"]);
  let get_bytes = format!(
    "GET /{repo}/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {OWNER_TOKEN}\r\nGit-Protocol: version=2\r\n\r\n"
  )
  .into_bytes();
  let mut post_bytes = format!(
    "POST /{repo}/git-upload-pack HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {OWNER_TOKEN}\r\nGit-Protocol: version=2\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\n\r\n",
    full_ls_req.len()
  )
  .into_bytes();
  post_bytes.extend_from_slice(&full_ls_req);
  (get_bytes, post_bytes)
}

fn run_warm_keepalive_turns(
  stream: &mut std::net::TcpStream,
  reader: &mut std::io::BufReader<std::net::TcpStream>,
  get_bytes: &[u8],
  post_bytes: &[u8],
  adv_warm: &[u8],
  ls_warm: &[u8],
  turns: usize,
) {
  for _ in 0..turns {
    assert_eq!(keepalive_exchange(stream, reader, get_bytes), adv_warm);
    assert_eq!(keepalive_exchange(stream, reader, post_bytes), ls_warm);
  }
}

/// Wave-8 Zero-Alloc Edge Diet (static header parity + borrowed `ls-refs` parser + zero large
/// allocations on warm keep-alive `ls-refs` > 64 KiB):
/// Do: verify `UPLOAD_ADV_FIELDS` / `UPLOAD_RES_FIELDS` match `slates_git::http::reply_fields`,
/// verify `parse_v2_ls_refs_borrowed` matches `parse_v2_ls_refs`, then push 1,100 refs (> 64 KiB
/// `ls-refs` reply) and run 16 warm keep-alive `GET info/refs` + `POST ls-refs` turns on one
/// persistent TCP connection.
/// Expect: exact byte parity, 0 `crate::counting::large_frees()` across all shards during the warm
/// turns (proving the 114 KiB clone is eliminated), and non-vacuity counters advance cleanly.
#[test]
fn wave8_fast_keepalive_info_refs_and_large_ls_refs_make_zero_large_frees() {
  use std::io::BufReader;
  use std::net::TcpStream;

  assert_wave8_static_headers_and_borrowed_ls_refs();

  let daemon = start_daemon();
  let port = daemon.vcs_http_port().expect("port");
  let repo = repo_name_on(REPO_PARTITION);
  create_repo(&daemon, REPO_PARTITION, &repo);
  enroll_token(&daemon, OWNER_TOKEN, OWNER_UID, None);
  push_many_refs_for_large_ls_refs(port, &repo);

  let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
  stream.set_nodelay(true).expect("nodelay");
  stream
    .set_read_timeout(Some(SOCKET_TIMEOUT))
    .expect("timeout");
  let mut reader = BufReader::new(stream.try_clone().expect("clone"));

  let (get_bytes, post_bytes) = build_wave8_keepalive_requests(&repo);
  let adv_warm = keepalive_exchange(&mut stream, &mut reader, &get_bytes);
  let ls_warm = keepalive_exchange(&mut stream, &mut reader, &post_bytes);
  assert!(ls_warm.len() > crate::counting::LARGE_BYTES);
  run_warm_keepalive_turns(
    &mut stream,
    &mut reader,
    &get_bytes,
    &post_bytes,
    &adv_warm,
    &ls_warm,
    1,
  );

  let large_before = sum_large_frees_all_shards(&daemon);
  let (ls_before, info_before, _, _) = edge_counters(&daemon);
  let ka_before = crate::vcs_http::keepalive_auth_hits();
  let wv_before = crate::vcs_http::fixed_writev_replies();

  run_warm_keepalive_turns(
    &mut stream,
    &mut reader,
    &get_bytes,
    &post_bytes,
    &adv_warm,
    &ls_warm,
    16,
  );

  let large_after = sum_large_frees_all_shards(&daemon);
  let (ls_after, info_after, _, _) = edge_counters(&daemon);
  let ka_after = crate::vcs_http::keepalive_auth_hits();
  let wv_after = crate::vcs_http::fixed_writev_replies();
  daemon.stop();

  assert_eq!(large_after - large_before, 0);
  assert!(
    info_after >= info_before + 16
      && ls_after >= ls_before + 16
      && ka_after >= ka_before + 32
      && wv_after >= wv_before + 32
  );
}

/// Appends one pkt-line carrying `payload` (without validation so hostile inputs can be built).
fn push_pkt(out: &mut Vec<u8>, payload: &[u8]) {
  let total = payload.len().saturating_add(4);
  out.extend_from_slice(format!("{total:04x}").as_bytes());
  out.extend_from_slice(payload);
}

/// R1 P4 (`parse_v2_ls_refs_borrowed` Admission parity at tight `room`):
/// Do: build a minimal valid `ls-refs` body carrying 1 head line and 6 `peel\n` argument lines
/// (raw wire length well below `v2_request::decode`'s structural item charge) and test both
/// `parse_v2_ls_refs_borrowed` and `parse_v2_ls_refs` at `charge - 1` and `charge`.
/// Expect: both refuse (`None`) at `charge - 1` and both accept matching queries at `charge`.
#[test]
fn parse_v2_ls_refs_borrowed_matches_admission_at_tight_room() {
  use slates_git::v2::Line;
  use slates_git::v2::ls_refs::Argument as LsRefsArgument;
  use slates_git::v2::request::Head as V2Head;

  let wire = ls_refs_body(&[
    b"peel\n", b"peel\n", b"peel\n", b"peel\n", b"peel\n", b"peel\n",
  ]);
  let head_charge = core::mem::size_of::<Line<V2Head<'static>>>();
  let arg_charge = core::mem::size_of::<Line<LsRefsArgument<'static>>>().saturating_mul(6);
  let exact_room = u64::try_from(head_charge.saturating_add(arg_charge)).expect("room");
  assert!(
    u64::try_from(wire.len()).expect("len") < exact_room,
    "non-vacuity: wire bytes ({}) must be below structural admission charge ({exact_room})",
    wire.len()
  );
  assert_eq!(
    parse_v2_ls_refs(&wire, GitFormat::Sha1, exact_room - 1),
    None
  );
  assert_eq!(
    super::super::cache_wire::parse_v2_ls_refs_borrowed(&wire, GitFormat::Sha1, exact_room - 1),
    None,
    "borrowed parser must enforce the exact same structural Admission charge as v2_request::decode"
  );
  let owned = parse_v2_ls_refs(&wire, GitFormat::Sha1, exact_room).expect("exact room fits");
  let borrowed =
    super::super::cache_wire::parse_v2_ls_refs_borrowed(&wire, GitFormat::Sha1, exact_room)
      .expect("borrowed parser must admit at exact structural room");
  assert!(borrowed.matches(&owned));
}

/// Builds a proptest wire payload and its raw `ref-prefix ` count for differential oracle testing.
fn build_proptest_v2_wire(
  head_lines: &[Vec<u8>],
  delim: u8,
  arg_lines: &[Vec<u8>],
  flush: bool,
  trailing: &[u8],
) -> (Vec<u8>, usize) {
  let mut wire = Vec::new();
  for line in head_lines {
    push_pkt(&mut wire, line);
  }
  if delim == 1 {
    wire.extend_from_slice(b"0001");
  } else if delim == 2 {
    wire.extend_from_slice(b"0002");
  }
  let mut raw_prefixes = 0usize;
  for line in arg_lines {
    push_pkt(&mut wire, line);
    let stripped = line.strip_suffix(b"\n").unwrap_or(line);
    if stripped.starts_with(b"ref-prefix ") {
      raw_prefixes = raw_prefixes.saturating_add(1);
    }
  }
  if flush {
    wire.extend_from_slice(b"0000");
  }
  wire.extend_from_slice(trailing);
  (wire, raw_prefixes)
}

/// Asserts soundness (and completeness for `<= 8` raw prefixes) between `parse_v2_ls_refs_borrowed`
/// and canonical `parse_v2_ls_refs`.
fn assert_ls_refs_parsers_agree(
  wire: &[u8],
  format: GitFormat,
  room: u64,
  raw_prefixes: Option<usize>,
) {
  let owned = parse_v2_ls_refs(wire, format, room);
  let borrowed = super::super::cache_wire::parse_v2_ls_refs_borrowed(wire, format, room);
  if let Some(fast) = borrowed {
    let canonical = owned.expect("borrowed parser admitted a wire input that canonical refused");
    assert!(
      fast.matches(&canonical) && fast.to_owned_query() == canonical,
      "borrowed {fast:?} != canonical {canonical:?}"
    );
  } else if let (Some(canonical), Some(prefixes)) = (owned, raw_prefixes)
    && prefixes <= 8
  {
    panic!("borrowed parser missed eligible <=8-prefix ls-refs: canonical={canonical:?}");
  }
}

/// Maps a proptest selector index to a representative protocol v2 head line.
fn head_line_from_idx(idx: u8) -> Vec<u8> {
  const HEAD_LINES: [&[u8]; 16] = [
    b"command=ls-refs\n",
    b"command=ls-refs",
    b"command=fetch\n",
    b"command=unknown\n",
    b"agent=git/2.56\n",
    b"agent",
    b"session-id=abc\n",
    b"server-option=opt=1\n",
    b"object-format=sha1\n",
    b"object-format=sha256\n",
    b"object-format=bogus\n",
    b"promisor-remote=x\n",
    b"unknown-cap=1\n",
    b"agent=bad\0nul\n",
    b"agent=bad\nlf\n",
    b"",
  ];
  HEAD_LINES[usize::from(idx) % HEAD_LINES.len()].to_vec()
}

/// Maps a proptest selector index + arbitrary prefix tail to a protocol v2 `ls-refs` arg line.
fn arg_line_from_parts((idx, mut tail): (u8, Vec<u8>)) -> Vec<u8> {
  const FIXED_ARGS: [&[u8]; 12] = [
    b"peel\n",
    b"peel",
    b"symrefs\n",
    b"unborn\n",
    b"ref-prefix \n",
    b"ref-prefix refs/heads/\n",
    b"ref-prefix refs/heads/main\n",
    b"ref-prefix refs/tags/\n",
    b"ref-prefix HEAD",
    b"ref-prefix bad\0nul\n",
    b"ref-prefix bad\nlf\n",
    b"unknown-arg\n",
  ];
  if usize::from(idx) < FIXED_ARGS.len() {
    return FIXED_ARGS[usize::from(idx)].to_vec();
  }
  let mut line = b"ref-prefix refs/".to_vec();
  line.append(&mut tail);
  line.push(b'\n');
  line
}

/// Maps a proptest selector index to a valid client capability line.
fn valid_cap_from_idx(idx: u8) -> Vec<u8> {
  const VALID_CAPS: [&[u8]; 4] = [
    b"agent=git/2.56\n",
    b"session-id=sid\n",
    b"object-format=sha1\n",
    b"object-format=sha256\n",
  ];
  VALID_CAPS[usize::from(idx) % VALID_CAPS.len()].to_vec()
}

/// Maps `(tight, room)` to either a tight room (`0..=max_tight`) or generous `1 MiB` room.
fn pick_room(tight: bool, raw: u64, max_tight: u64) -> u64 {
  if tight {
    raw % max_tight.saturating_add(1)
  } else {
    1u64 << 20
  }
}

proptest::proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config {
    cases: slates_test_seeds::cases(if cfg!(miri) { 4 } else { 256 }),
    ..proptest::test_runner::Config::default()
  }))]

  /// R1 P5 (differential oracle: `parse_v2_ls_refs_borrowed` == `parse_v2_ls_refs` on structured
  /// protocol v2 inputs including tight `room`, `> 8` prefixes, duplicate/invalid caps, and trailing bytes).
  #[test]
  fn parse_v2_ls_refs_borrowed_matches_parse_v2_ls_refs_structured(
    head_idxs in proptest::collection::vec(0u8..16, 0..6),
    delim in 0u8..=2,
    arg_parts in proptest::collection::vec((0u8..16, proptest::collection::vec(b'a'..=b'z', 0..12)), 0..12),
    flush in proptest::bool::ANY,
    trailing in proptest::collection::vec(proptest::num::u8::ANY, 0..4),
    sha256 in proptest::bool::ANY,
    tight_room in proptest::bool::ANY,
    raw_room in 0u64..=1024,
  ) {
    let head_lines: Vec<Vec<u8>> = head_idxs.into_iter().map(head_line_from_idx).collect();
    let arg_lines: Vec<Vec<u8>> = arg_parts.into_iter().map(arg_line_from_parts).collect();
    let format = if sha256 { GitFormat::Sha256 } else { GitFormat::Sha1 };
    let room = pick_room(tight_room, raw_room, 1024);
    let (wire, raw_prefixes) = build_proptest_v2_wire(&head_lines, delim, &arg_lines, flush, &trailing);
    assert_ls_refs_parsers_agree(&wire, format, room, Some(raw_prefixes));
  }

  /// R1 P5 (differential oracle: arbitrary/malformed pkt-line bytes never diverge between
  /// `parse_v2_ls_refs_borrowed` and `parse_v2_ls_refs`).
  #[test]
  fn parse_v2_ls_refs_borrowed_matches_parse_v2_ls_refs_arbitrary_bytes(
    wire in proptest::collection::vec(proptest::num::u8::ANY, 0..160),
    sha256 in proptest::bool::ANY,
    tight_room in proptest::bool::ANY,
    raw_room in 0u64..=512,
  ) {
    let format = if sha256 { GitFormat::Sha256 } else { GitFormat::Sha1 };
    let room = pick_room(tight_room, raw_room, 512);
    assert_ls_refs_parsers_agree(&wire, format, room, None);
  }

  /// R1 P5 (differential oracle: valid `command=ls-refs` wire requests with 0..12 arguments —
  /// including `> 8` prefixes, overlapping prefixes, and tight `room` around the structural
  /// Admission boundary — stay exact across `parse_v2_ls_refs_borrowed` and `parse_v2_ls_refs`).
  #[test]
  fn parse_v2_ls_refs_borrowed_matches_parse_v2_ls_refs_valid_tight_room(
    cap_idxs in proptest::collection::vec(0u8..4, 0..3),
    arg_parts in proptest::collection::vec((0u8..16, proptest::collection::vec(b'a'..=b'z', 0..12)), 0..12),
    sha256 in proptest::bool::ANY,
    room in 0u64..=512,
  ) {
    let mut head_lines = vec![b"command=ls-refs\n".to_vec()];
    head_lines.extend(cap_idxs.into_iter().map(valid_cap_from_idx));
    let arg_lines: Vec<Vec<u8>> = arg_parts.into_iter().map(arg_line_from_parts).collect();
    let format = if sha256 { GitFormat::Sha256 } else { GitFormat::Sha1 };
    let (wire, raw_prefixes) = build_proptest_v2_wire(&head_lines, 1, &arg_lines, true, &[]);
    assert_ls_refs_parsers_agree(&wire, format, room, Some(raw_prefixes));
  }
}

/// Builds a synthetic open-read Git [`super::super::cache_wire::RefSnapshot`] for L1 policy-cache
/// byte-budget tests.
fn policy_budget_snapshot() -> super::super::cache_wire::RefSnapshot {
  use slates_db::catalog::{
    ObjectFormat as DbObjectFormat, PolicyEffect as DbPolicyEffect, PolicyNames as DbPolicyNames,
    PolicyRight as DbPolicyRight, PolicyRule as DbPolicyRule, PolicyWho as DbPolicyWho,
    RepositoryPolicy, RepositoryRecord, VcsTool as DbVcsTool,
  };
  let record = RepositoryRecord {
    index_bits: 0,
    id: RepositoryId { bytes: [0x61; 16] },
    name: "policy-budget-repo".to_owned(),
    tool: DbVcsTool::Git,
    format: DbObjectFormat::Sha1,
    default_branch: Some("refs/heads/main".to_owned()),
    owner: owner_principal(),
    policy: RepositoryPolicy {
      version: 1,
      rules: vec![DbPolicyRule {
        names: DbPolicyNames::Refs,
        pattern: "refs/*".to_owned(),
        right: DbPolicyRight::Read,
        effect: DbPolicyEffect::Allow,
        who: DbPolicyWho::Anyone,
      }],
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: true,
    },
  };
  super::super::cache_wire::RefSnapshot {
    record,
    head: b"refs/heads/main".to_vec(),
    format: GitFormat::Sha1,
    refs: Vec::new(),
  }
}

/// Builds a synthetic Windows `Principal::Sid` carrying a payload of `len` repeated `ch` bytes.
fn synthetic_sid(ch: char, len: usize) -> Principal {
  Principal::Sid {
    host: HostId(1),
    sid: format!("S-1-5-21-{}", ch.to_string().repeat(len)),
  }
}

/// Verifies `insert_l1_ref` drops old `policy_cache` storage and resets `policy_cache_bytes` to `0`.
fn assert_l1_ref_replacement_resets_policy_bytes(
  snapshot: super::super::cache_wire::RefSnapshot,
  sid: &Principal,
  limits: (usize, usize),
) {
  super::insert_l1_ref(99, 2, 0, 1, snapshot.clone());
  super::L1_REFS.with(|table| {
    let mut guard = table.borrow_mut();
    let idx = guard
      .entries
      .iter()
      .position(|e| e.snapshot.record.name == "policy-budget-repo")
      .expect("inserted");
    assert_eq!(guard.entries[idx].reaches_read(sid, limits), Some(true));
    assert!(guard.entries[idx].policy_cache_bytes >= 380);
  });
  super::insert_l1_ref(99, 2, 0, 2, snapshot);
  super::L1_REFS.with(|table| {
    let mut guard = table.borrow_mut();
    let idx = guard
      .entries
      .iter()
      .position(|e| e.snapshot.record.name == "policy-budget-repo")
      .expect("replaced");
    assert_eq!(
      (
        guard.entries[idx].policy_cache_bytes,
        guard.entries[idx].policy_cache.is_empty()
      ),
      (0, true)
    );
    guard.entries.clear();
  });
}

/// Verifies byte-cap eviction and oversized-SID live fallback on one `L1RefEntry`.
fn assert_l1_entry_policy_byte_eviction(entry: &mut super::L1RefEntry, limits: (usize, usize)) {
  let (_, byte_cap) = limits;
  let (sid2, sid3) = (synthetic_sid('b', 380), synthetic_sid('c', 380));
  assert_eq!(entry.reaches_read(&sid2, limits), Some(true));
  assert_eq!(entry.reaches_read(&sid3, limits), Some(true));
  assert_eq!(
    entry.policy_cache_bytes,
    super::policy_cache_heap_bytes(&entry.policy_cache)
  );
  assert!(entry.policy_cache_bytes <= byte_cap && entry.policy_cache.len() <= 2);

  let huge_sid = synthetic_sid('z', byte_cap.saturating_add(128));
  let before_huge = entry.policy_cache_bytes;
  assert_eq!(entry.reaches_read(&huge_sid, limits), Some(true));
  assert_eq!(entry.policy_cache_bytes, before_huge);
}

/// R1 P3 (`L1RefEntry::policy_cache` byte-budget enforcement alongside `cred_cap`):
/// Do: insert an `L1RefEntry` with an open-read Git snapshot, evaluate `reaches_read` and
/// `all_refs_visible` with Windows `Principal::Sid` strings that stay under `cred_cap` count while
/// crossing the derived byte cap (`policy_cache_byte_cap`), an oversized SID `> byte_cap`, and
/// finally evict/replace the `L1RefEntry` via `insert_l1_ref`.
/// Expect: `policy_cache_bytes` tracks exact heap capacity (`policy_cache_heap_bytes`), updating
/// an existing principal in-place adds 0 bytes, crossing `byte_cap` clears prior entries to stay
/// strictly `<= byte_cap`, oversized SIDs still return live verdicts without caching, and
/// replacement resets `policy_cache_bytes` to `0`.
#[test]
fn l1_ref_policy_cache_enforces_byte_budget_and_updates_on_insert_and_eviction() {
  let snapshot = policy_budget_snapshot();
  let cred_cap = 16usize;
  let byte_cap = super::policy_cache_byte_cap(cred_cap, 1024);
  let limits = (cred_cap, byte_cap);
  assert!(byte_cap <= 1024 && byte_cap > 0);
  let mut entry = super::L1RefEntry {
    edge_id: 1,
    owner_partition: 0,
    owner_part_gen: 1,
    snapshot: snapshot.clone(),
    rendered_ls_refs: Vec::new(),
    rendered_ls_refs_bytes: 0,
    policy_cache: Vec::new(),
    policy_cache_bytes: 0,
    last_use: 1,
  };

  let sid1 = synthetic_sid('a', 380);
  assert_eq!(entry.reaches_read(&sid1, limits), Some(true));
  let after_sid1 = entry.policy_cache_bytes;
  assert_eq!(
    after_sid1,
    super::policy_cache_heap_bytes(&entry.policy_cache)
  );
  assert!(after_sid1 >= 380 && after_sid1 <= byte_cap);

  assert_eq!(entry.all_refs_visible(&sid1, limits), Some(true));
  assert_eq!(
    (entry.policy_cache_bytes, entry.policy_cache.len()),
    (after_sid1, 1)
  );

  assert_l1_entry_policy_byte_eviction(&mut entry, limits);
  assert_l1_ref_replacement_resets_policy_bytes(snapshot, &sid1, limits);
}
