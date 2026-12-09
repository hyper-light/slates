//! Synchronous request-#1 HTTP credential proof over the shard-local generation-validated
//! `L1_CREDS` table (§4.17.2, §4.13, R2, R4, Wave-13 Card 7).
//!
//! Fresh CLI TCP connections (`git ls-remote`, `git fetch`, `git clone`, `hg pull`) arrive with
//! `ToolSites::last_proven == None`. Without probing `L1_CREDS` synchronously inside
//! `ToolSites::try_prepare_fast`, request #1 (`GET /info/refs`, `GET ?cmd=capabilities`) always
//! misses the zero-allocation single-`writev` fast path and allocates an async `ToolExchange`.
//!
//! **Zero stale-auth window.** Parsing delegates to `slates_http_edge::credential::credential`
//! (identical boundary rules for repeated headers, strict RFC 4648 base64, and RFC 6750 tokens),
//! and `git::cache::lookup_cached_credential` verifies `Acquire` partition generations for both
//! the credential record and any enrolled consumer plus live wall-clock expiry. Any miss,
//! revocation, expiry, or malformed header returns `None` so `ToolSites::decide` runs the full
//! authoritative verification and emits the exact `400`/`401` refusal.

use slates_http::head::Head;
use slates_http_edge::credential::Credential;

use super::daemon_edge::wall_clock_ns;
use super::git::{Proven, cache};
use super::{LastProven, keepalive_auth_digest};

/// Synchronously proves `head`'s `Authorization` header against this shard's generation-validated
/// `L1_CREDS` table and returns a connection-local [`LastProven`] entry ready to install on
/// `ToolSites` for both request #1 and subsequent keep-alive requests.
pub(super) fn prove_from_l1(head: &Head<'_>, raw_auth: &[u8]) -> Option<LastProven> {
  if raw_auth.len() > slates_http::MAX_LINE {
    return None;
  }
  let credential = slates_http_edge::credential::credential(head).ok()??;
  let (token, bearer) = match &credential {
    Credential::Basic { password, .. } => (password.as_slice(), false),
    Credential::Bearer(token) => (token.as_slice(), true),
  };
  let token_id = crate::credentials::token_id(token);
  let cached = cache::lookup_cached_credential(&token_id, wall_clock_ns)?;
  let auth_digest = keepalive_auth_digest(raw_auth)?;
  let proven = Proven {
    principal: cached.principal,
    bearer_expires_ns: if bearer {
      cached.lease.expires_ns
    } else {
      None
    },
  };
  Some(LastProven {
    auth_digest,
    proven,
    lease: cached.lease,
  })
}
