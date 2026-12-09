//! Synchronous request-#1 HTTP credential proof over the shard-local generation-validated
//! `L1_CREDS` table and shared `EdgeCache` credential pool (§4.17.2, §4.13, R2, R4, Wave-13 Card 7).
//!
//! Fresh CLI TCP connections (`git ls-remote`, `git fetch`, `git clone`, `hg pull`) arrive with
//! `ToolSites::last_proven == None`. Without probing `L1_CREDS` and shared `EdgeCache`
//! synchronously inside `ToolSites::try_prepare_fast`, request #1 (`GET /info/refs`,
//! `GET ?cmd=capabilities`) always misses the zero-allocation single-`writev` fast path and
//! allocates an async `ToolExchange`.
//!
//! **Zero stale-auth window & zero duplicate work.** Parsing delegates to
//! `slates_http_edge::credential::credential` (identical boundary rules for repeated headers,
//! strict RFC 4648 base64, and RFC 6750 tokens), computes the 32-byte SHA-256 `token_id` once,
//! and verifies `Acquire` partition generations for both the credential record and any enrolled
//! consumer plus live wall-clock expiry via `git::cache::lookup_cached_credential`. A cache miss
//! or header refusal hands its parsed result directly to `ToolSites::decide` so request #1 never
//! re-parses `Authorization`, re-computes SHA-256, or re-scans `EdgeCache`.

use slates_http::head::Head;
use slates_http_edge::credential::{Credential, CredentialRefused};

use super::daemon_edge::wall_clock_ns;
use super::git::{Proven, Refused, cache};
use super::{LastProven, keepalive_auth_digest};

/// Outcome of one synchronous request-#1 credential parse + `L1_CREDS`/`EdgeCache` probe.
pub(super) enum FastAuthProbe {
  /// Live credential proven from `L1_CREDS` or shared `EdgeCache`, ready to install as
  /// connection-local [`LastProven`] (keyed BLAKE3 `auth_digest` + generation lease).
  Proven(LastProven),
  /// Valid `Authorization` header parsed and SHA-256 hashed, but absent from `L1_CREDS` and
  /// `EdgeCache`; caller forwards `(token_id, bearer)` straight to authoritative lookup.
  Missed { token_id: [u8; 32], bearer: bool },
  /// Unknown scheme or repeated/malformed `Authorization` header; caller refuses directly.
  Refused(Refused),
}

/// Synchronously parses `head`'s `Authorization` header once, hashes the token with SHA-256 once,
/// and probes this shard's generation-validated `L1_CREDS` table and shared `EdgeCache` pool.
/// Returns `None` only when `raw_auth` exceeds `MAX_LINE` so the slow path handles it without
/// caching a keep-alive digest.
pub(super) fn probe_l1(head: &Head<'_>, raw_auth: &[u8]) -> Option<FastAuthProbe> {
  if raw_auth.len() > slates_http::MAX_LINE {
    return None;
  }
  let credential = match slates_http_edge::credential::credential(head) {
    Ok(Some(credential)) => credential,
    Ok(None) | Err(CredentialRefused::UnknownScheme) => {
      return Some(FastAuthProbe::Refused(Refused::NoCredentials));
    }
    Err(CredentialRefused::Repeated | CredentialRefused::Malformed) => {
      return Some(FastAuthProbe::Refused(Refused::MalformedCredentials));
    }
  };
  let (token, bearer) = match &credential {
    Credential::Basic { password, .. } => (password.as_slice(), false),
    Credential::Bearer(token) => (token.as_slice(), true),
  };
  let token_id = crate::credentials::token_id(token);
  let Some(cached) = cache::lookup_cached_credential(&token_id, wall_clock_ns) else {
    return Some(FastAuthProbe::Missed { token_id, bearer });
  };
  let auth_digest = keepalive_auth_digest(raw_auth)?;
  let proven = Proven {
    principal: cached.principal,
    bearer_expires_ns: if bearer {
      cached.lease.expires_ns
    } else {
      None
    },
  };
  Some(FastAuthProbe::Proven(LastProven {
    auth_digest,
    proven,
    lease: cached.lease,
  }))
}
