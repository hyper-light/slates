//! Pure Git wire-format codecs and cache keys for the read-anywhere Git HTTP cache
//! (§4.17.2 "The wire" and "A fetch"; A-640; Leap G5/S6b/G3).
//!
//! Renders protocol v2 capability advertisements, protocol v0/v1 ref advertisements, and protocol
//! v2 `ls-refs` answers directly from a generation-validated [`RefSnapshot`] with byte-for-byte
//! parity against `slates_git::upload`, and canonicalizes cacheable fresh protocol v2 `fetch`
//! requests (warm full clones, shallow `deepen` fetches, and `filter blob:none` partial clones)
//! into deterministic [`PackCacheKey`] records that include the reader's exact policy visibility.

use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord};
use slates_git::Admission;
use slates_git::http::Version;
use slates_git::object_name::{ObjectFormat, ObjectId};
use slates_git::pktline::{self, Packet};
use slates_git::receive::HiddenRefs;
use slates_git::upload::AGENT;
use slates_git::v0::{
  AdvertisedRef, Advertisement as V0Advertisement, Capabilities as V0Capabilities,
  Capability as V0Capability, ClientLine as V0ClientLine, Version as V0Version,
};
use slates_git::v2::advertisement::{self as v2_adv, Advertisement as V2Advertisement};
use slates_git::v2::fetch::Argument as FetchArgument;
use slates_git::v2::ls_refs::{
  self as v2_ls_refs, Argument as LsRefsArgument, Attribute, Attributes, Ref as LsRef, Target,
};
use slates_git::v2::request::{self as v2_request, Arguments, Command, CommandRequest, Request};
use slates_git::v2::{Capability as V2Capability, Ending, Line};
use slates_wire::Wire;

use crate::git_push::PolicyHidden;

/// Format: `HEAD`'s wire ref name [gitprotocol-v2 "ls-refs"].
const HEAD: &[u8] = b"HEAD";

/// Format: the capability naming the repository's object format [gitprotocol-v2].
const OBJECT_FORMAT: &[u8] = b"object-format";

/// Format: protocol v2 capability table in `serve.c`'s order (matches `slates_git::upload::advertise`).
const V2_CAPABILITIES: [(&[u8], Option<&[u8]>); 7] = [
  (b"agent", Some(AGENT.as_bytes())),
  (b"ls-refs", Some(b"unborn")),
  (
    b"fetch",
    Some(b"shallow wait-for-done filter ref-in-want sideband-all packfile-uris"),
  ),
  (b"server-option", None),
  (OBJECT_FORMAT, None),
  (b"session-id", None),
  (b"object-info", Some(b"size type")),
];

/// Format: client capabilities accepted on protocol v2 command requests (matches `slates_git::upload::advertise`).
const V2_CLIENT_CAPABILITIES: [&[u8]; 4] =
  [b"agent", b"server-option", OBJECT_FORMAT, b"session-id"];

/// Format: protocol v0/v1 flag capabilities in `upload-pack.c` `send_ref`'s order.
const V0_FLAGS: [&[u8]; 15] = [
  b"multi_ack",
  b"thin-pack",
  b"side-band",
  b"side-band-64k",
  b"ofs-delta",
  b"shallow",
  b"deepen-since",
  b"deepen-not",
  b"deepen-relative",
  b"no-progress",
  b"include-tag",
  b"multi_ack_detailed",
  b"allow-tip-sha1-in-want",
  b"allow-reachable-sha1-in-want",
  b"no-done",
];

/// Format: `symref` capability name and `HEAD:` value prefix for protocol v0/v1.
const V0_SYMREF: &[u8] = b"symref";
/// Format: `HEAD:` prefix before the default branch name in `symref=HEAD:<branch>`.
const V0_HEAD_TO: &[u8] = b"HEAD:";
/// Format: `filter` capability name for protocol v0/v1.
const V0_FILTER: &[u8] = b"filter";
/// Format: `agent` capability name for protocol v0/v1.
const V0_AGENT: &[u8] = b"agent";

/// Format: valued capabilities a v0/v1 client may send back (`upload-pack.c`).
const V0_VALUED: [&[u8]; 3] = [V0_FILTER, OBJECT_FORMAT, V0_AGENT];

/// Format: `blob:none` partial-clone filter spec cached in [`PackCacheKey`].
const FILTER_BLOB_NONE: &[u8] = b"blob:none";

/// Format: serialization version tag for [`RefSnapshot`] bytes inside the shared cache object.
const SNAPSHOT_MAGIC: u8 = 1;

/// Format: serialization version tag for [`PackCacheKey`] canonical bytes (v2 carries an explicit
/// [`WireFraming`] discriminant separating protocol versions and sideband modes).
const PACK_KEY_MAGIC: u8 = 2;

/// Format: domain separator hashing visible ref lists when a principal sees a filtered subset.
const VISIBLE_REFS_DOMAIN: &[u8] = b"slates.git-cache.visible-refs.v1";

/// Format: domain separator hashing canonical [`PackCacheKey`] bytes into 128-bit lookup tags.
const PACK_KEY_DOMAIN: &[u8] = b"slates.git-cache.pack-key.v1";

/// Format: sentinel visibility digest meaning no repository ref is hidden from the principal.
pub(crate) const ALL_REFS_VISIBLE: [u8; 32] = [0u8; 32];

/// One resolved Git ref in a repository's cached snapshot: full ref name, head object id, and
/// recursively peeled target id when the head is an annotated tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedRef {
  /// Full ref name (e.g. `refs/heads/main`, `refs/tags/v1.0`), sorted in name order.
  pub(crate) name: Vec<u8>,
  /// Current object id referenced by `name`.
  pub(crate) oid: ObjectId,
  /// Final non-tag target id when `oid` is an annotated tag; `None` otherwise.
  pub(crate) peeled: Option<ObjectId>,
}

/// Complete generation-validated Git repository metadata and resolved ref snapshot published by
/// the owner shard and read lock-free by every shard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefSnapshot {
  /// Repository catalog record (id, name, tool, format, default branch, owner, policy).
  pub(crate) record: RepositoryRecord,
  /// Full ref name that `HEAD` targets (e.g. `refs/heads/main`).
  pub(crate) head: Vec<u8>,
  /// Git object hash format of the repository store.
  pub(crate) format: ObjectFormat,
  /// All valid refs in strict ascending name order (unfiltered; policy applied per reader).
  pub(crate) refs: Vec<CachedRef>,
}

/// Normalized protocol v2 `ls-refs` query parameters for shard-local pre-rendered response lookup.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LsRefsQuery {
  /// `peel` flag.
  pub(crate) peel: bool,
  /// `symrefs` flag.
  pub(crate) symrefs: bool,
  /// `unborn` flag.
  pub(crate) unborn: bool,
  /// Deduplicated covering prefixes in ascending byte order (`[b""]` when unrestricted).
  pub(crate) prefixes: Vec<Vec<u8>>,
}

/// Canonical cache key for a fresh Git protocol v2 `fetch` pack wire response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackCacheKey {
  /// Low 64 bits of the keyed BLAKE3 digest of `encoded`.
  pub(crate) hash_lo: u64,
  /// High 64 bits of the keyed BLAKE3 digest of `encoded`.
  pub(crate) hash_hi: u64,
  /// Exact canonical key bytes stored in the cache slot and verified byte-for-byte on hit.
  pub(crate) encoded: Vec<u8>,
}

/// Returns `Some(true)` when every ref in `snapshot` is readable by `principal`, `Some(false)`
/// when at least one ref is hidden (without hashing), or `None` when the policy cannot be read.
pub(crate) fn all_refs_visible(snapshot: &RefSnapshot, principal: &Principal) -> Option<bool> {
  let hidden = PolicyHidden::of(&snapshot.record, principal).ok()?;
  Some(
    !snapshot
      .refs
      .iter()
      .any(|entry| hidden.is_hidden(&entry.name)),
  )
}

/// Computes the policy visibility digest for `principal` on `snapshot`: [`ALL_REFS_VISIBLE`] when
/// every ref in `snapshot` is readable, or a domain-separated BLAKE3 digest of the sorted visible
/// ref names when any ref is hidden.
pub(crate) fn visible_refs_digest(
  snapshot: &RefSnapshot,
  principal: &Principal,
) -> Option<[u8; 32]> {
  let hidden = PolicyHidden::of(&snapshot.record, principal).ok()?;
  if !snapshot
    .refs
    .iter()
    .any(|entry| hidden.is_hidden(&entry.name))
  {
    return Some(ALL_REFS_VISIBLE);
  }
  let mut hasher = blake3::Hasher::new();
  hasher.update(VISIBLE_REFS_DOMAIN);
  for entry in &snapshot.refs {
    if !hidden.is_hidden(&entry.name) {
      let len = u32::try_from(entry.name.len()).ok()?;
      hasher.update(&len.to_le_bytes());
      hasher.update(&entry.name);
    }
  }
  Some(*hasher.finalize().as_bytes())
}

/// Charges `count` items of `T` against `admission` (exact mirror of `Admission::charge_items`).
fn charge_items<T>(admission: &mut Admission, count: usize) -> Option<()> {
  let bytes = u64::try_from(size_of::<T>())
    .ok()?
    .saturating_mul(u64::try_from(count).ok()?);
  admission.charge(bytes).ok()
}

/// Shape: inline stack prefix slots covering standard Git protocol v2 `ls-refs` queries
/// (`refs/heads/`, `refs/tags/`, `HEAD`, etc.) with zero heap allocations.
const INLINE_LS_REFS_PREFIXES: usize = 8;

/// Zero-allocation stack-resident counterpart of [`LsRefsQuery`] parsed directly from a buffered
/// protocol v2 `POST /git-upload-pack` request body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LsRefsQueryRef<'a> {
  pub(crate) peel: bool,
  pub(crate) symrefs: bool,
  pub(crate) unborn: bool,
  prefixes: [&'a [u8]; INLINE_LS_REFS_PREFIXES],
  prefix_len: usize,
}

impl<'a> LsRefsQueryRef<'a> {
  /// Normalized covering prefix slice in ascending byte order.
  pub(crate) fn prefixes(&self) -> &[&'a [u8]] {
    self.prefixes.get(..self.prefix_len).unwrap_or_default()
  }

  /// Whether this borrowed query equals an owned cached [`LsRefsQuery`] key.
  pub(crate) fn matches(&self, owned: &LsRefsQuery) -> bool {
    let prefixes = self.prefixes();
    self.peel == owned.peel
      && self.symrefs == owned.symrefs
      && self.unborn == owned.unborn
      && prefixes.len() == owned.prefixes.len()
      && prefixes
        .iter()
        .zip(owned.prefixes.iter())
        .all(|(lhs, rhs)| *lhs == rhs.as_slice())
  }

  /// Promotes this borrowed query into an owned [`LsRefsQuery`] on first-miss cache insertion.
  pub(crate) fn to_owned_query(self) -> LsRefsQuery {
    LsRefsQuery {
      peel: self.peel,
      symrefs: self.symrefs,
      unborn: self.unborn,
      prefixes: self
        .prefixes()
        .iter()
        .map(|prefix| (*prefix).to_vec())
        .collect(),
    }
  }
}

/// Returns the pre-rendered Git protocol v2 capability advertisement bytes for `format` when it
/// fits within `room` (`OnceLock`-cached per object format; zero heap allocations on warm hits).
pub(crate) fn v2_advertisement_bytes(format: ObjectFormat, room: u64) -> Option<&'static [u8]> {
  static SHA1: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
  static SHA256: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
  let cell = match format {
    ObjectFormat::Sha1 => &SHA1,
    ObjectFormat::Sha256 => &SHA256,
  };
  let bytes = cell
    .get_or_init(|| render_v2_advertisement(format, u64::MAX).unwrap_or_default())
    .as_slice();
  if bytes.is_empty() {
    return None;
  }
  let mut admission = Admission::new(room);
  charge_items::<Line<V2Capability<'static>>>(&mut admission, V2_CAPABILITIES.len())?;
  admission.charge(u64::try_from(bytes.len()).ok()?).ok()?;
  Some(bytes)
}

/// Strips at most one trailing LF and rejects internal NUL or LF bytes (`slates_git::v2::line`).
fn strip_v2_line(raw: &[u8]) -> Option<&[u8]> {
  let body = raw.strip_suffix(b"\n").unwrap_or(raw);
  (!body.contains(&b'\n') && !body.contains(&0)).then_some(body)
}

/// Parses one protocol v2 head line (before `0001` delim or `0000` flush) into `saw_cmd` and
/// `seen_format`; returns `false` on any non-`ls-refs` command, duplicate command, or unadvertised
/// capability.
fn parse_v2_ls_refs_head_line(
  line: &[u8],
  saw_cmd: &mut bool,
  seen_format: &mut Option<ObjectFormat>,
) -> bool {
  if let Some(cmd) = line.strip_prefix(b"command=") {
    if *saw_cmd || cmd != b"ls-refs" {
      return false;
    }
    *saw_cmd = true;
    return true;
  }
  let (key, value) = match line.iter().position(|&b| b == b'=') {
    Some(eq) => (
      line.get(..eq).unwrap_or_default(),
      Some(line.get(eq.saturating_add(1)..).unwrap_or_default()),
    ),
    None => (line, None),
  };
  if !V2_CLIENT_CAPABILITIES.contains(&key) {
    return false;
  }
  if key == OBJECT_FORMAT {
    let parsed = match value {
      Some(b"sha1") => ObjectFormat::Sha1,
      Some(b"sha256") => ObjectFormat::Sha256,
      _ => return false,
    };
    *seen_format = Some(parsed);
  }
  true
}

/// Parses one protocol v2 `ls-refs` argument line into `(peel, symrefs, unborn, prefixes)`.
fn parse_v2_ls_refs_arg_line<'a>(line: &'a [u8], query: &mut LsRefsQueryRef<'a>) -> bool {
  if let Some(prefix) = line.strip_prefix(b"ref-prefix ") {
    if let Some(slot) = query.prefixes.get_mut(query.prefix_len) {
      *slot = prefix;
      query.prefix_len = query.prefix_len.saturating_add(1);
      return true;
    }
    return false;
  }
  match line {
    b"peel" => query.peel = true,
    b"symrefs" => query.symrefs = true,
    b"unborn" => query.unborn = true,
    _ => return false,
  }
  true
}

/// Sorts and prefix-deduplicates `query.prefixes[..query.prefix_len]` in place on the stack.
fn normalize_borrowed_prefixes(query: &mut LsRefsQueryRef<'_>) {
  if query.prefix_len == 0 {
    query.prefixes[0] = b"";
    query.prefix_len = 1;
    return;
  }
  if let Some(used) = query.prefixes.get_mut(..query.prefix_len) {
    used.sort_unstable();
  }
  let mut kept = 1usize;
  for idx in 1..query.prefix_len {
    let prev = query
      .prefixes
      .get(kept.saturating_sub(1))
      .copied()
      .unwrap_or_default();
    let cur = query.prefixes.get(idx).copied().unwrap_or_default();
    if !cur.starts_with(prev) {
      if let Some(slot) = query.prefixes.get_mut(kept) {
        *slot = cur;
      }
      kept = kept.saturating_add(1);
    }
  }
  query.prefix_len = kept;
}

/// Zero-allocation strict parser for a protocol v2 `ls-refs` command request carrying at most
/// [`INLINE_LS_REFS_PREFIXES`] prefixes, enforcing the exact structural `Admission` charge of
/// `v2_request::decode` in the single pkt-line pass; returns `None` for any other command, excess
/// prefixes, trailing bytes, admission overrun, or syntax/format mismatch so callers fall back to
/// the full `Upload` path.
pub(crate) fn parse_v2_ls_refs_borrowed<'a>(
  request_bytes: &'a [u8],
  format: ObjectFormat,
  room: u64,
) -> Option<LsRefsQueryRef<'a>> {
  let mut admission = Admission::new(room);
  let head_charge = u64::try_from(core::mem::size_of::<Line<v2_request::Head<'_>>>()).ok()?;
  let arg_charge = u64::try_from(core::mem::size_of::<Line<LsRefsArgument<'_>>>()).ok()?;
  let mut at = 0usize;
  let mut saw_cmd = false;
  let mut in_args = false;
  let mut seen_format = None;
  let mut query = LsRefsQueryRef {
    peel: false,
    symrefs: false,
    unborn: false,
    prefixes: [b""; INLINE_LS_REFS_PREFIXES],
    prefix_len: 0,
  };
  loop {
    let rest = request_bytes.get(at..)?;
    let (packet, took) = pktline::read(rest, 0).ok()??;
    at = at.checked_add(took)?;
    match (in_args, packet) {
      (false, Packet::Data(raw)) => {
        admission.charge(head_charge).ok()?;
        if !parse_v2_ls_refs_head_line(strip_v2_line(raw)?, &mut saw_cmd, &mut seen_format) {
          return None;
        }
      }
      (false, Packet::Delim) => in_args = true,
      (true, Packet::Data(raw)) => {
        admission.charge(arg_charge).ok()?;
        if !parse_v2_ls_refs_arg_line(strip_v2_line(raw)?, &mut query) {
          return None;
        }
      }
      (_, Packet::Flush) => break,
      _ => return None,
    }
  }
  if at != request_bytes.len() || !saw_cmd || seen_format.unwrap_or(ObjectFormat::Sha1) != format {
    return None;
  }
  normalize_borrowed_prefixes(&mut query);
  Some(query)
}

/// Renders the Git protocol v2 capability advertisement for `format` within `room`, matching
/// `slates_git::upload::advertise::answer` byte-for-byte.
pub(crate) fn render_v2_advertisement(format: ObjectFormat, room: u64) -> Option<Vec<u8>> {
  let mut admission = Admission::new(room);
  charge_items::<Line<V2Capability<'static>>>(&mut admission, V2_CAPABILITIES.len())?;
  let capabilities = V2_CAPABILITIES.map(|(key, value)| {
    let value = if key == OBJECT_FORMAT {
      Some(format.name().as_bytes())
    } else {
      value
    };
    Line::lf(V2Capability { key, value })
  });
  let advertisement = V2Advertisement {
    version: Ending::Lf,
    capabilities: capabilities.to_vec(),
  };
  let mut out = Vec::new();
  v2_adv::encode(&advertisement, &mut out).ok()?;
  let len = u64::try_from(out.len()).ok()?;
  admission.charge(len).ok()?;
  Some(out)
}

/// Renders the Git protocol v0 or v1 ref advertisement for `principal` from `snapshot` within
/// `room`, matching `slates_git::upload::v0::advertisement` byte-for-byte.
pub(crate) fn render_v0_advertisement(
  snapshot: &RefSnapshot,
  principal: &Principal,
  version: Version,
  room: u64,
) -> Option<Vec<u8>> {
  let hidden = PolicyHidden::of(&snapshot.record, principal).ok()?;
  let mut admission = Admission::new(room);
  let visible_refs = build_v0_refs(snapshot, &hidden, &mut admission)?;
  let symref = [V0_HEAD_TO, snapshot.head.as_slice()].concat();
  let born = visible_refs.first().is_some_and(|first| first.name == HEAD);
  let capabilities = build_v0_capabilities(
    born.then_some(symref.as_slice()),
    snapshot.format.name().as_bytes(),
    &mut admission,
  )?;
  let advertisement = V0Advertisement {
    version: match version {
      Version::V1 => V0Version::V1,
      Version::V0 | Version::V2 => V0Version::V0,
    },
    capabilities: V0Capabilities::listed(&capabilities),
    refs: visible_refs,
    shallows: Vec::new(),
  };
  let mut out = Vec::new();
  advertisement.write(&mut out).ok()?;
  let len = u64::try_from(out.len()).ok()?;
  admission.charge(len).ok()?;
  Some(out)
}

/// Builds the sorted protocol v0/v1 [`AdvertisedRef`] list visible to `hidden`.
fn build_v0_refs<'a>(
  snapshot: &'a RefSnapshot,
  hidden: &PolicyHidden,
  admission: &mut Admission,
) -> Option<Vec<AdvertisedRef<'a>>> {
  let cap = snapshot.refs.len().saturating_add(1);
  charge_items::<AdvertisedRef<'a>>(admission, cap)?;
  let mut advertised = Vec::with_capacity(cap);
  if let Some(head_ref) = find_visible_ref(snapshot, hidden, &snapshot.head) {
    advertised.push(AdvertisedRef {
      id: head_ref.oid,
      name: HEAD,
      peeled: None,
    });
  }
  for entry in &snapshot.refs {
    if !hidden.is_hidden(&entry.name) {
      advertised.push(AdvertisedRef {
        id: entry.oid,
        name: &entry.name,
        peeled: entry.peeled,
      });
    }
  }
  Some(advertised)
}

/// Builds the protocol v0/v1 capability slice in `upload-pack.c`'s order.
fn build_v0_capabilities<'a>(
  symref: Option<&'a [u8]>,
  format: &'a [u8],
  admission: &mut Admission,
) -> Option<Vec<V0Capability<'a>>> {
  /// Format: `filter`, `object-format`, `agent`, and optional `symref`.
  const EXTRA_CAPS: usize = 4;
  let count = V0_FLAGS.len().saturating_add(EXTRA_CAPS);
  charge_items::<V0Capability<'a>>(admission, count)?;
  let mut list = Vec::with_capacity(count);
  for name in V0_FLAGS {
    list.push(V0Capability { name, value: None });
  }
  if let Some(symref) = symref {
    list.push(V0Capability {
      name: V0_SYMREF,
      value: Some(symref),
    });
  }
  list.push(V0Capability {
    name: V0_FILTER,
    value: None,
  });
  list.push(V0Capability {
    name: OBJECT_FORMAT,
    value: Some(format),
  });
  list.push(V0Capability {
    name: V0_AGENT,
    value: Some(AGENT.as_bytes()),
  });
  Some(list)
}

/// Parses a protocol v2 `ls-refs` request and validates its capabilities and object format against
/// `format`. Returns `None` for non-`ls-refs` commands, malformed requests, or capability/format
/// mismatches so the live `Upload` path emits exact protocol error frames.
#[cfg(test)]
pub(crate) fn parse_v2_ls_refs(
  request_bytes: &[u8],
  format: ObjectFormat,
  room: u64,
) -> Option<LsRefsQuery> {
  let mut admission = Admission::new(room);
  let Request::Command(command) = v2_request::decode(request_bytes, &mut admission).ok()? else {
    return None;
  };
  if !check_v2_command(&command, Command::LsRefs, format) {
    return None;
  }
  parse_v2_ls_refs_arguments(command.arguments)
}

/// Extracts a normalized [`LsRefsQuery`] from validated protocol v2 command arguments.
fn parse_v2_ls_refs_arguments(arguments: Arguments<'_>) -> Option<LsRefsQuery> {
  let Arguments::LsRefs(arguments) = arguments else {
    return None;
  };
  let mut prefixes: Vec<&[u8]> = v2_ls_refs::prefixes(&arguments).collect();
  if prefixes.is_empty() {
    prefixes.push(b"");
  }
  prefixes.sort_unstable();
  prefixes.dedup_by(|later, kept| later.starts_with(kept));
  Some(LsRefsQuery {
    peel: v2_ls_refs::holds(&arguments, LsRefsArgument::Peel),
    symrefs: v2_ls_refs::holds(&arguments, LsRefsArgument::Symrefs),
    unborn: v2_ls_refs::holds(&arguments, LsRefsArgument::Unborn),
    prefixes: prefixes.into_iter().map(ToOwned::to_owned).collect(),
  })
}

/// Renders a validated protocol v2 `ls-refs` [`LsRefsQuery`] against `snapshot` for `principal`
/// within `room`, matching `slates_git::upload::refs::ls_refs` byte-for-byte.
pub(crate) fn render_v2_ls_refs(
  snapshot: &RefSnapshot,
  principal: &Principal,
  query: &LsRefsQuery,
  room: u64,
) -> Option<Vec<u8>> {
  let hidden = PolicyHidden::of(&snapshot.record, principal).ok()?;
  let mut admission = Admission::new(room);
  let head_line = query
    .prefixes
    .iter()
    .any(|prefix| HEAD.starts_with(prefix))
    .then(|| build_ls_head(snapshot, &hidden, query))
    .flatten();
  let mut lines: Vec<Line<LsRef<'_>>> = Vec::new();
  if let Some(head) = head_line {
    lines.push(Line::lf(head));
  }
  collect_ls_refs(snapshot, &hidden, query, &mut lines);
  charge_items::<Line<LsRef<'_>>>(&mut admission, lines.len())?;
  let mut out = Vec::new();
  v2_ls_refs::encode_answer(&lines, snapshot.format, &mut out).ok()?;
  let len = u64::try_from(out.len()).ok()?;
  admission.charge(len).ok()?;
  Some(out)
}

/// Appends visible refs matching `query.prefixes` from `snapshot` into `lines`.
fn collect_ls_refs<'a>(
  snapshot: &'a RefSnapshot,
  hidden: &PolicyHidden,
  query: &LsRefsQuery,
  lines: &mut Vec<Line<LsRef<'a>>>,
) {
  for prefix in &query.prefixes {
    let start = snapshot
      .refs
      .partition_point(|entry| entry.name.as_slice() < prefix.as_slice());
    let slice = snapshot.refs.get(start..).unwrap_or_default();
    for entry in slice
      .iter()
      .take_while(|entry| entry.name.starts_with(prefix))
    {
      if !hidden.is_hidden(&entry.name) {
        lines.push(Line::lf(ls_ref_line(entry, query.peel)));
      }
    }
  }
}

/// Builds the `HEAD` line for protocol v2 `ls-refs` (`send_possibly_unborn_head`).
fn build_ls_head<'a>(
  snapshot: &'a RefSnapshot,
  hidden: &PolicyHidden,
  query: &LsRefsQuery,
) -> Option<LsRef<'a>> {
  let target = Attribute::SymrefTarget(&snapshot.head);
  match find_visible_ref(snapshot, hidden, &snapshot.head) {
    Some(entry) => {
      let mut attrs = Attributes::default();
      if query.symrefs {
        attrs = attrs.with(target)?;
      }
      if query.peel
        && let Some(peeled) = entry.peeled
      {
        attrs = attrs.with(Attribute::Peeled(peeled))?;
      }
      Some(LsRef {
        target: Target::Id(entry.oid),
        name: HEAD,
        attributes: attrs,
      })
    }
    None => (query.unborn && query.symrefs).then(|| LsRef {
      target: Target::Unborn,
      name: HEAD,
      attributes: Attributes::default().with(target).unwrap_or_default(),
    }),
  }
}

/// Builds one ref line for protocol v2 `ls-refs`.
fn ls_ref_line(entry: &CachedRef, peel: bool) -> LsRef<'_> {
  let attributes = peel
    .then_some(entry.peeled)
    .flatten()
    .and_then(|id| Attributes::default().with(Attribute::Peeled(id)))
    .unwrap_or_default();
  LsRef {
    target: Target::Id(entry.oid),
    name: &entry.name,
    attributes,
  }
}

/// Finds `name` in `snapshot.refs` by binary search when it is not hidden by `hidden`.
fn find_visible_ref<'a>(
  snapshot: &'a RefSnapshot,
  hidden: &PolicyHidden,
  name: &[u8],
) -> Option<&'a CachedRef> {
  if hidden.is_hidden(name) {
    return None;
  }
  let index = snapshot
    .refs
    .binary_search_by(|entry| entry.name.as_slice().cmp(name))
    .ok()?;
  snapshot.refs.get(index)
}

/// Verifies `command` matches `expected`, carries only advertised client capabilities, and matches
/// `format` (exact mirror of `slates_git::upload::advertise::check`).
fn check_v2_command(command: &CommandRequest<'_>, expected: Command, format: ObjectFormat) -> bool {
  command.command() == expected
    && command
      .capabilities()
      .all(|capability| V2_CLIENT_CAPABILITIES.contains(&capability.key))
    && command.object_format() == Some(format)
}

/// Negotiated Git wire protocol version and sideband framing mode encoded explicitly in
/// [`PackCacheKey`] so pre-framed cached wire bytes never mismatch client capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum WireFraming {
  /// Format: wire-key tag for protocol v2 `fetch` with standard `packfile` section (band-1 side-band-64k inside packfile).
  V2PackfileSideband64k = 1,
  /// Format: wire-key tag for protocol v2 `fetch` with `sideband-all` (all sections multiplexed on band 1).
  V2SidebandAll = 2,
  /// Format: wire-key tag for protocol v0 `fetch` with `side-band-64k` (65520-byte band-1 pkt-lines + flush).
  V0Sideband64k = 3,
  /// Format: wire-key tag for protocol v0 `fetch` with legacy `side-band` (1000-byte band-1 pkt-lines + flush).
  V0Sideband = 4,
  /// Format: wire-key tag for protocol v0 `fetch` without sideband (raw unframed pack bytes after NAK/shallow).
  V0Raw = 5,
  /// Format: wire-key tag for protocol v1 `fetch` with `side-band-64k`.
  V1Sideband64k = 6,
  /// Format: wire-key tag for protocol v1 `fetch` with legacy `side-band`.
  V1Sideband = 7,
  /// Format: wire-key tag for protocol v1 `fetch` without sideband (raw unframed pack bytes).
  V1Raw = 8,
}

/// Parsed cacheable Git `fetch` parameters across protocol v0, v1, and v2.
struct CacheableFetch<'a> {
  framing: WireFraming,
  wants: Vec<ObjectId>,
  want_refs: Vec<&'a [u8]>,
  deepen: Option<u32>,
  blob_none: bool,
  done: bool,
  wait_for_done: bool,
  include_tag: bool,
  thin_pack: bool,
  ofs_delta: bool,
  sideband_all: bool,
  no_progress: bool,
  has_packfile_uris: bool,
}

impl<'a> CacheableFetch<'a> {
  fn new(framing: WireFraming) -> Self {
    Self {
      framing,
      wants: Vec::new(),
      want_refs: Vec::new(),
      deepen: None,
      blob_none: false,
      done: false,
      wait_for_done: false,
      include_tag: false,
      thin_pack: false,
      ofs_delta: false,
      sideband_all: false,
      no_progress: false,
      has_packfile_uris: false,
    }
  }

  /// Folds one protocol v2 `fetch` argument; returns `false` when the request is not eligible for
  /// fresh pack caching (e.g. non-empty `have`, `shallow`, `deepen-since`, `deepen-not`,
  /// `deepen-relative`, or unsupported filter).
  fn apply(&mut self, argument: FetchArgument<'a>) -> bool {
    match argument {
      FetchArgument::Want(id) => self.wants.push(id),
      FetchArgument::WantRef(name) => {
        if self.want_refs.contains(&name) {
          return false;
        }
        self.want_refs.push(name);
      }
      FetchArgument::Done => self.done = true,
      FetchArgument::WaitForDone => self.wait_for_done = true,
      FetchArgument::IncludeTag => self.include_tag = true,
      FetchArgument::ThinPack => self.thin_pack = true,
      FetchArgument::OfsDelta => self.ofs_delta = true,
      FetchArgument::SidebandAll => {
        self.sideband_all = true;
        self.framing = WireFraming::V2SidebandAll;
      }
      FetchArgument::NoProgress => self.no_progress = true,
      FetchArgument::Deepen(depth) => self.deepen = Some(depth),
      FetchArgument::Filter(FILTER_BLOB_NONE) => self.blob_none = true,
      FetchArgument::PackfileUris(_) => self.has_packfile_uris = true,
      FetchArgument::Have(_)
      | FetchArgument::Shallow(_)
      | FetchArgument::DeepenSince(_)
      | FetchArgument::DeepenNot(_)
      | FetchArgument::DeepenRelative
      | FetchArgument::Filter(_) => return false,
    }
    true
  }

  /// Bit-packed boolean flags for canonical encoding.
  fn flags_byte(&self) -> u8 {
    let bits = [
      self.blob_none,
      self.done,
      self.wait_for_done,
      self.include_tag,
      self.thin_pack,
      self.ofs_delta,
      self.sideband_all,
      self.no_progress,
    ];
    bits.iter().enumerate().fold(
      0u8,
      |acc, (idx, &set)| if set { acc | (1u8 << idx) } else { acc },
    )
  }
}

/// State folded while scanning a fresh stateless protocol v0/v1 upload-pack request.
#[derive(Default)]
struct V0FetchScan {
  wants: Vec<ObjectId>,
  deepen: Option<u32>,
  blob_none: bool,
  sideband_64k: bool,
  sideband: bool,
  thin_pack: bool,
  ofs_delta: bool,
  include_tag: bool,
  no_progress: bool,
}

impl V0FetchScan {
  /// Validates and folds one capability list from a protocol v0/v1 `want` line.
  fn apply_caps(&mut self, caps: V0Capabilities<'_>, format: ObjectFormat) -> bool {
    for cap in caps.iter() {
      let allowed = match cap.value {
        None => V0_FLAGS.contains(&cap.name),
        Some(value) => {
          V0_VALUED.contains(&cap.name)
            && (cap.name != OBJECT_FORMAT || value == format.name().as_bytes())
        }
      };
      if !allowed || cap.name == b"deepen-relative" {
        return false;
      }
      match cap.name {
        b"side-band-64k" => self.sideband_64k = true,
        b"side-band" => self.sideband = true,
        b"thin-pack" => self.thin_pack = true,
        b"ofs-delta" => self.ofs_delta = true,
        b"include-tag" => self.include_tag = true,
        b"no-progress" => self.no_progress = true,
        _ => {}
      }
    }
    true
  }

  fn framing(&self, version: Version) -> WireFraming {
    match (version, self.sideband_64k, self.sideband) {
      (Version::V1, true, _) => WireFraming::V1Sideband64k,
      (Version::V1, false, true) => WireFraming::V1Sideband,
      (Version::V1, false, false) => WireFraming::V1Raw,
      (_, true, _) => WireFraming::V0Sideband64k,
      (_, false, true) => WireFraming::V0Sideband,
      (_, false, false) => WireFraming::V0Raw,
    }
  }

  fn into_cacheable(self, version: Version) -> CacheableFetch<'static> {
    let framing = self.framing(version);
    CacheableFetch {
      framing,
      wants: self.wants,
      want_refs: Vec::new(),
      deepen: self.deepen,
      blob_none: self.blob_none,
      done: true,
      wait_for_done: false,
      include_tag: self.include_tag,
      thin_pack: self.thin_pack,
      ofs_delta: self.ofs_delta,
      sideband_all: false,
      no_progress: self.no_progress,
      has_packfile_uris: false,
    }
  }
}

/// Parses a cacheable fresh stateless protocol v0/v1 `fetch` (`haves` empty, `shallow` empty,
/// ended by `done` with no trailing bytes, valid capabilities, supported filter).
fn parse_v0_fetch(
  version: Version,
  format: ObjectFormat,
  request_bytes: &[u8],
) -> Option<CacheableFetch<'static>> {
  let mut at = 0usize;
  let mut in_haves = false;
  let mut scan = V0FetchScan::default();
  loop {
    let rest = request_bytes.get(at..)?;
    let (packet, took) = pktline::read(rest, 0).ok()??;
    at = at.checked_add(took)?;
    match (in_haves, packet) {
      (false, Packet::Flush) => in_haves = true,
      (false, Packet::Data(data)) => {
        if !apply_v0_want_line(&mut scan, V0ClientLine::read(data, format).ok()?, format) {
          return None;
        }
      }
      (true, Packet::Data(data)) => {
        let line = V0ClientLine::read(data, format).ok()?;
        if line != V0ClientLine::Done || at != request_bytes.len() || scan.wants.is_empty() {
          return None;
        }
        return Some(scan.into_cacheable(version));
      }
      _ => return None,
    }
  }
}

/// Folds one pre-flush protocol v0/v1 client line into `scan`.
fn apply_v0_want_line(
  scan: &mut V0FetchScan,
  line: V0ClientLine<'_>,
  format: ObjectFormat,
) -> bool {
  match line {
    V0ClientLine::Want { id, capabilities } => {
      scan.wants.push(id);
      capabilities.is_none_or(|caps| scan.apply_caps(caps, format))
    }
    V0ClientLine::Deepen(depth) => {
      scan.deepen = Some(depth);
      true
    }
    V0ClientLine::Filter(FILTER_BLOB_NONE) => {
      scan.blob_none = true;
      true
    }
    V0ClientLine::Shallow(_)
    | V0ClientLine::DeepenSince(_)
    | V0ClientLine::DeepenNot(_)
    | V0ClientLine::Filter(_)
    | V0ClientLine::Have(_)
    | V0ClientLine::Done
    | V0ClientLine::Error(_) => false,
  }
}

/// Single-pass classification of a protocol v2 `POST /git-upload-pack` request body.
pub(crate) enum ParsedPost {
  /// Validated `ls-refs` command query.
  LsRefs(LsRefsQuery),
  /// Cacheable fresh `fetch` command with its canonical pack key.
  PackKey(PackCacheKey),
  /// Uncacheable or malformed command (incremental fetch with `have`, unsupported filter, etc.).
  Plain,
}

/// Parses a protocol v2 `fetch` command's validated arguments into a [`CacheableFetch`].
fn parse_v2_fetch_arguments(arguments: Arguments<'_>) -> Option<CacheableFetch<'_>> {
  let Arguments::Fetch(arguments) = arguments else {
    return None;
  };
  let mut parsed = CacheableFetch::new(WireFraming::V2PackfileSideband64k);
  for line in &arguments {
    if !parsed.apply(line.value) {
      return None;
    }
  }
  if parsed.wants.is_empty() && parsed.want_refs.is_empty() {
    return None;
  }
  Some(parsed)
}

/// Parses a cacheable fresh protocol v2 `fetch` request.
fn parse_v2_fetch<'a>(
  format: ObjectFormat,
  request_bytes: &'a [u8],
  room: u64,
) -> Option<CacheableFetch<'a>> {
  let mut admission = Admission::new(room);
  let Request::Command(command) = v2_request::decode(request_bytes, &mut admission).ok()? else {
    return None;
  };
  if !check_v2_command(&command, Command::Fetch, format) {
    return None;
  }
  parse_v2_fetch_arguments(command.arguments)
}

/// Classifies a `POST /git-upload-pack` request in a single wire decode and invokes `visibility`
/// only after confirming a cacheable fresh fetch so uncacheable incremental fetches reject in O(1)
/// without scanning refs or hashing visibility digests.
pub(crate) fn parse_cacheable_post(
  repository: RepositoryId,
  version: Version,
  format: ObjectFormat,
  request_bytes: &[u8],
  room: u64,
  visibility: impl FnOnce() -> Option<[u8; 32]>,
) -> ParsedPost {
  if version != Version::V2 {
    return PackCacheKey::parse_with_visibility(
      repository,
      version,
      format,
      request_bytes,
      room,
      visibility,
    )
    .map_or(ParsedPost::Plain, ParsedPost::PackKey);
  }
  let mut admission = Admission::new(room);
  let Ok(Request::Command(command)) = v2_request::decode(request_bytes, &mut admission) else {
    return ParsedPost::Plain;
  };
  if !command
    .capabilities()
    .all(|capability| V2_CLIENT_CAPABILITIES.contains(&capability.key))
    || command.object_format() != Some(format)
  {
    return ParsedPost::Plain;
  }
  match command.command() {
    Command::LsRefs => {
      parse_v2_ls_refs_arguments(command.arguments).map_or(ParsedPost::Plain, ParsedPost::LsRefs)
    }
    Command::Fetch => {
      let Some(parsed) = parse_v2_fetch_arguments(command.arguments) else {
        return ParsedPost::Plain;
      };
      let Some(vis) = visibility() else {
        return ParsedPost::Plain;
      };
      encode_pack_key(repository, format, vis, &parsed)
        .map_or(ParsedPost::Plain, ParsedPost::PackKey)
    }
    Command::ObjectInfo | Command::BundleUri => ParsedPost::Plain,
  }
}

impl PackCacheKey {
  /// Parses a Git HTTP upload-pack request first and invokes `visibility` only when the request is
  /// a cacheable fresh protocol v0, v1, or v2 `fetch` (`have` empty, `shallow` empty, no time/ref
  /// shallow cuts, no unsupported filter, valid capabilities/format, non-empty wants).
  pub(crate) fn parse_with_visibility(
    repository: RepositoryId,
    version: Version,
    format: ObjectFormat,
    request_bytes: &[u8],
    room: u64,
    visibility: impl FnOnce() -> Option<[u8; 32]>,
  ) -> Option<Self> {
    let parsed = match version {
      Version::V2 => parse_v2_fetch(format, request_bytes, room)?,
      Version::V0 | Version::V1 => parse_v0_fetch(version, format, request_bytes)?,
    };
    let visible_refs_digest = visibility()?;
    encode_pack_key(repository, format, visible_refs_digest, &parsed)
  }

  /// Parses a Git HTTP upload-pack request and builds a canonical [`PackCacheKey`] with a known
  /// visibility digest.
  #[cfg(test)]
  pub(crate) fn parse(
    repository: RepositoryId,
    version: Version,
    format: ObjectFormat,
    visible_refs_digest: [u8; 32],
    request_bytes: &[u8],
    room: u64,
  ) -> Option<Self> {
    Self::parse_with_visibility(repository, version, format, request_bytes, room, || {
      Some(visible_refs_digest)
    })
  }
}

/// Encodes `parsed` into canonical key bytes and computes its 128-bit BLAKE3 lookup hash.
fn encode_pack_key(
  repository: RepositoryId,
  format: ObjectFormat,
  visible_refs_digest: [u8; 32],
  parsed: &CacheableFetch<'_>,
) -> Option<PackCacheKey> {
  let mut encoded = vec![
    PACK_KEY_MAGIC,
    parsed.framing as u8,
    format_tag(format),
    parsed.flags_byte(),
    u8::from(parsed.has_packfile_uris),
  ];
  encoded.extend_from_slice(&repository.bytes);
  encoded.extend_from_slice(&visible_refs_digest);
  encoded.extend_from_slice(&parsed.deepen.unwrap_or(0).to_le_bytes());
  encoded.push(u8::from(parsed.deepen.is_some()));
  push_u32(&mut encoded, parsed.wants.len())?;
  for want in &parsed.wants {
    encoded.extend_from_slice(want.as_bytes());
  }
  push_u32(&mut encoded, parsed.want_refs.len())?;
  for name in &parsed.want_refs {
    push_bytes(&mut encoded, name)?;
  }
  let (hash_lo, hash_hi) = hash_128(PACK_KEY_DOMAIN, &encoded);
  Some(PackCacheKey {
    hash_lo,
    hash_hi,
    encoded,
  })
}

/// Serializes `snapshot` into a bounded binary payload suitable for storing in the shared cache.
pub(crate) fn encode_snapshot(snapshot: &RefSnapshot) -> Option<Vec<u8>> {
  let mut out = Vec::new();
  out.push(SNAPSHOT_MAGIC);
  out.push(format_tag(snapshot.format));
  let mut record_bytes = Vec::new();
  snapshot.record.encode(&mut record_bytes);
  push_bytes(&mut out, &record_bytes)?;
  push_bytes(&mut out, &snapshot.head)?;
  push_u32(&mut out, snapshot.refs.len())?;
  for entry in &snapshot.refs {
    push_bytes(&mut out, &entry.name)?;
    out.extend_from_slice(entry.oid.as_bytes());
    match entry.peeled {
      Some(peeled) => {
        out.push(1);
        out.extend_from_slice(peeled.as_bytes());
      }
      None => out.push(0),
    }
  }
  Some(out)
}

/// Deserializes a [`RefSnapshot`] from bytes written by [`encode_snapshot`], rejecting truncated
/// or malformed payloads cleanly with `None`.
pub(crate) fn decode_snapshot(mut bytes: &[u8]) -> Option<RefSnapshot> {
  if take_u8(&mut bytes)? != SNAPSHOT_MAGIC {
    return None;
  }
  let format = format_from_tag(take_u8(&mut bytes)?)?;
  let raw_len = format.raw_len();
  let mut record_slice = take_bytes(&mut bytes)?;
  let record = RepositoryRecord::decode(&mut record_slice).ok()?;
  if !record_slice.is_empty() {
    return None;
  }
  let head = take_bytes(&mut bytes)?.to_vec();
  let count = usize::try_from(take_u32(&mut bytes)?).ok()?;
  let min_entry = size_of::<u32>().saturating_add(raw_len).saturating_add(1);
  if count.saturating_mul(min_entry) > bytes.len() {
    return None;
  }
  let mut refs = Vec::with_capacity(count);
  for _ in 0..count {
    refs.push(decode_cached_ref(&mut bytes, format, raw_len)?);
  }
  if !bytes.is_empty() {
    return None;
  }
  Some(RefSnapshot {
    record,
    head,
    format,
    refs,
  })
}

/// Decodes one [`CachedRef`] entry from `bytes`.
fn decode_cached_ref(bytes: &mut &[u8], format: ObjectFormat, raw_len: usize) -> Option<CachedRef> {
  let name = take_bytes(bytes)?.to_vec();
  let oid = ObjectId::from_bytes(format, take_exact(bytes, raw_len)?)?;
  let peeled = match take_u8(bytes)? {
    0 => None,
    1 => Some(ObjectId::from_bytes(format, take_exact(bytes, raw_len)?)?),
    _ => return None,
  };
  Some(CachedRef { name, oid, peeled })
}

/// Computes a 128-bit domain-separated BLAKE3 digest `(lo, hi)`.
pub(crate) fn hash_128(domain: &[u8], bytes: &[u8]) -> (u64, u64) {
  /// Format: byte width of one 64-bit half of a 128-bit digest.
  const HALF_BYTES: usize = size_of::<u64>();
  /// Format: byte width of a 128-bit digest (`2 * HALF_BYTES`).
  const WIDE_BYTES: usize = HALF_BYTES * 2;
  let mut hasher = blake3::Hasher::new();
  hasher.update(domain);
  hasher.update(bytes);
  let digest = hasher.finalize();
  let raw = digest.as_bytes();
  let lo = u64::from_le_bytes(
    raw
      .get(..HALF_BYTES)
      .and_then(|s| s.try_into().ok())
      .unwrap_or_default(),
  );
  let hi = u64::from_le_bytes(
    raw
      .get(HALF_BYTES..WIDE_BYTES)
      .and_then(|s| s.try_into().ok())
      .unwrap_or_default(),
  );
  (lo, hi)
}

/// Compact tag for [`ObjectFormat`].
fn format_tag(format: ObjectFormat) -> u8 {
  match format {
    ObjectFormat::Sha1 => 1,
    ObjectFormat::Sha256 => 2,
  }
}

/// Inverse of [`format_tag`].
fn format_from_tag(tag: u8) -> Option<ObjectFormat> {
  match tag {
    1 => Some(ObjectFormat::Sha1),
    2 => Some(ObjectFormat::Sha256),
    _ => None,
  }
}

/// Appends `value` as little-endian `u32`.
fn push_u32(out: &mut Vec<u8>, value: usize) -> Option<()> {
  let len = u32::try_from(value).ok()?;
  out.extend_from_slice(&len.to_le_bytes());
  Some(())
}

/// Appends length-prefixed `bytes`.
fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
  push_u32(out, bytes.len())?;
  out.extend_from_slice(bytes);
  Some(())
}

/// Reads one byte from the front of `input`.
fn take_u8(input: &mut &[u8]) -> Option<u8> {
  let (&first, rest) = input.split_first()?;
  *input = rest;
  Some(first)
}

/// Reads `len` bytes from the front of `input`.
fn take_exact<'a>(input: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
  let (head, rest) = input.split_at_checked(len)?;
  *input = rest;
  Some(head)
}

/// Reads a little-endian `u32` from the front of `input`.
fn take_u32(input: &mut &[u8]) -> Option<u32> {
  let raw = take_exact(input, size_of::<u32>())?;
  Some(u32::from_le_bytes(raw.try_into().ok()?))
}

/// Reads a length-prefixed byte slice from the front of `input`.
fn take_bytes<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
  let len = usize::try_from(take_u32(input)?).ok()?;
  take_exact(input, len)
}
