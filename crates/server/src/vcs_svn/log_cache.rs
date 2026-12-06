//! Read-anywhere pre-rendered `svn log` wire cache and owner-shard live authorization/epoch
//! validation (Leap V2 + V3; §4.17.4 "4. Reads"; R2/R3).
//!
//! **Why.** Stock `svn log -q` sessions open a fresh TCP connection, authenticate over CRAM-MD5,
//! send `get-latest-rev`, and request `( log ( ( "" ) ( youngest ) ( 1 ) false false 0 false
//! revprops ( "svn:author" "svn:date" ) ) )`. Previously every `svn://` connection migrated to
//! the repository's single owner shard and re-serialized every revision's S-expression from
//! scratch (~1.5 ms CPU for 2,000 revisions), flatlining concurrent throughput at one core.
//!
//! **How.** Every shard holds a thread-local, byte-bounded [`ShardLogCache`] (zero locks, zero
//! `Arc`/`Mutex`/`RwLock`, R2) keyed by the repository's live [`RepoStamp`] (including its
//! `RepositoryId`, store generation, register object count, youngest revision, policy version, and
//! cache-line-padded `AtomicU64` mutation epoch) plus the canonicalized `log` parameters.
//! Accepting shards serve `get-latest-rev` and cacheable read-only `log` commands directly after a
//! tiny owner-shard live-stamp and authz validation (using a bounded per-owner [`OwnerAuthzCache`]
//! keyed by `(repo_id, policy_version, principal)` so `SetRepositoryPolicy`, commits, revprop
//! edits, imports, and deletions take effect immediately with zero stale reads or authz leaks).
//! On the owner shard, a bounded pre-rendered descending [`QuietLogIndex`] (pre-warmed at the end
//! of `svn_import` and lazily populated on demand) slices any descending `log -q` range in O(1)
//! memcpy so even the very first `log -q` after import or commit avoids per-revision serialization.
//!
//! **Bounds (R3).** Every cache capacity is derived from the shard's `metadata_class_bytes`,
//! `region.total_bytes()`, and `vcs_connections_per_shard()` with zero hardcoded tuning constants.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};

use slates_db::catalog::{Principal, RepositoryId};
use slates_svn::authz::Access;
use slates_svn::handshake::ClientCapabilities;
use slates_svn::index::Revision;
use slates_svn::ra_svn::{self, Bounds, Parsed, Parser, Value};
use slates_svn::reads::{self, Authentication, Outcome, Progress, Session};
use slates_svn::report::exchange::Budget;
use slates_svn::serve::{COMMAND_DEPTH, Limits};

use crate::state::ShardState;
use crate::vcs_store::svn_view::{lend_in, load_svn_epoch};

/// Counter: read-only `svn log` wire responses served directly from a shard-local cache hit.
/// Format: a counter name in the daemon's status report.
pub(crate) const LOG_CACHE_HITS: &str = "vcs_svn.log_cache_hits";

/// Counter: cacheable read-only `svn log` requests that missed the shard-local cache and rendered
/// on the owner shard. Format: a counter name in the daemon's status report.
pub(crate) const LOG_CACHE_MISSES: &str = "vcs_svn.log_cache_misses";

/// Trivial authentication request preceding every successful `ra_svn` read command answer.
/// Format: `serve.c` `trivial_auth_request`.
const TRIVIAL_AUTH_OK: &[u8] = b"( success ( ( ) 0: ) ) ";

/// Closing sentinel and empty success tuple of `ra_svn` `log`.
/// Format: `serve.c` `log_cmd` (`done ( success ( ) ) `).
const LOG_TAIL_OK: &[u8] = b"done ( success ( ) ) ";

/// Refusal frame for a command whose principal lacks read access (`SVN_ERR_RA_NOT_AUTHORIZED`).
/// Format: `serve.c` `must_have_access`, error 170001.
pub(crate) const AUTHZ_FAILED_WIRE: &[u8] =
  b"( failure ( ( 170001 20:Authorization failed 0: 0 ) ) ) ";

/// Prefix of a `get-latest-rev` success tuple.
/// Format: `serve.c` `get_latest_rev`.
const REV_PREFIX: &[u8] = b"( success ( ";

/// Suffix of a `get-latest-rev` success tuple (`ra_svn::write` already appends one space after
/// the revision number).
/// Format: `serve.c` `get_latest_rev`.
const REV_SUFFIX: &[u8] = b") ) ";

/// Start of an `ra_svn` `log` entry with an empty changed-paths list.
/// Format: `serve.c` `revision_receiver`.
const ENTRY_HEAD: &[u8] = b"( ( ) ";

/// Tail of an `ra_svn` `log` entry with no children, valid revnum, zero custom revprops, and not
/// a subtractive merge.
/// Format: `serve.c` `revision_receiver`.
const ENTRY_TAIL: &[u8] = b"false false 0 ( ) false ) ";

/// Empty optional-string list in an `ra_svn` `log` entry.
/// Format: `marshal.c` optional string absent.
const EMPTY_OPT: &[u8] = b"( ) ";

/// List open token in `ra_svn`.
/// Format: `marshal.c` `svn_ra_svn__start_list`.
const LIST_OPEN: &[u8] = b"( ";

/// List close token in `ra_svn`.
/// Format: `marshal.c` `svn_ra_svn__end_list`.
const LIST_CLOSE: &[u8] = b") ";

/// Longest `ra_svn` command word length.
/// Format: `marshal.c` `MAX_WORD_LENGTH`, matching `slates_svn::serve`.
const LONGEST_WORD: usize = 24;

/// Estimated bytes per parsed S-expression node.
/// Derived: `size_of::<Value<'static>>()`, matching `slates_svn::serve`.
const PARSED_ITEM_BYTES: usize = size_of::<Value<'static>>();

/// Largest log `limit` honored by `svnserve`; values above `INT_MAX` mean unlimited.
/// Format: `serve.c` `log_cmd` (`limit > INT_MAX`).
const LIMIT_CEILING: u64 = 2_147_483_647;

/// Parameter count of a pre-1.5 `log` request without `limit` or revprops.
/// Format: `"l(?r)(?r)bb?n?Bwl"` prefix length 5.
const COMPAT_ITEMS: usize = 5;

/// Parameter count of a `log` request carrying `limit` without revprops.
/// Format: `"l(?r)(?r)bb?n?Bwl"` prefix length 6.
const LIMIT_ITEMS: usize = 6;

/// Full parameter count of a modern `log` request.
/// Format: `"l(?r)(?r)bb?n?Bwl"` length 9.
const WHOLE_ITEMS: usize = 9;

/// Parameter index of `start` revision in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 1.
const IDX_START: usize = 1;
/// Parameter index of `end` revision in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 2.
const IDX_END: usize = 2;
/// Parameter index of `discover-changed-paths` in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 3.
const IDX_CHANGED_PATHS: usize = 3;
/// Parameter index of `strict-node` in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 4.
const IDX_STRICT: usize = 4;
/// Parameter index of `limit` in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 5.
const IDX_LIMIT: usize = 5;
/// Parameter index of `include-merged-revisions` in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 6.
const IDX_MERGED: usize = 6;
/// Parameter index of `revprops` mode word in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 7.
const IDX_REVPROPS_WORD: usize = 7;
/// Parameter index of `revprops` name list in `log`.
/// Format: `"l(?r)(?r)bb?n?Bwl"` index 8.
const IDX_REVPROPS_LIST: usize = 8;

/// Length of an `ra_svn` command tuple `( name ( params... ) )`.
/// Format: `marshal.c` command tuple has 2 items.
const COMMAND_TUPLE_LEN: usize = 2;

/// Bit flag for `svn:author` in [`LogRevpropsKey::StandardMask`].
/// Shape: 3-bit mask over the three standard `ra_svn` log revprops.
const REVPROP_AUTHOR: u8 = 1;
/// Bit flag for `svn:date` in [`LogRevpropsKey::StandardMask`].
/// Shape: 3-bit mask over the three standard `ra_svn` log revprops.
const REVPROP_DATE: u8 = 2;
/// Bit flag for `svn:log` in [`LogRevpropsKey::StandardMask`].
/// Shape: 3-bit mask over the three standard `ra_svn` log revprops.
const REVPROP_LOG: u8 = 4;
/// Mask for `svn log -q` (`svn:author` + `svn:date`, no `svn:log`).
/// Format: Subversion `svn/log-cmd.c` quiet mode revprop list.
const QUIET_MASK: u8 = REVPROP_AUTHOR | REVPROP_DATE;
/// Mask for default `svn log` (`svn:author` + `svn:date` + `svn:log`).
/// Format: `svn_compat_log_revprops_in`.
const STANDARD_MASK: u8 = REVPROP_AUTHOR | REVPROP_DATE | REVPROP_LOG;

/// Standard `svn:author` revision property name.
/// Format: `svn_props.h` `SVN_PROP_REVISION_AUTHOR`.
const AUTHOR_PROP: &[u8] = b"svn:author";
/// Standard `svn:date` revision property name.
/// Format: `svn_props.h` `SVN_PROP_REVISION_DATE`.
const DATE_PROP: &[u8] = b"svn:date";
/// Standard `svn:log` revision property name.
/// Format: `svn_props.h` `SVN_PROP_REVISION_LOG`.
const LOG_PROP: &[u8] = b"svn:log";

/// Canonical root path in Subversion.
/// Format: `svn_fspath__canonicalize` root `"/"`.
const ROOT_PATH: &str = "/";

/// Live validation stamp of a Subversion repository on its owner shard. Every mutation path
/// (commit, import, revprop edit, lock change, `SetRepositoryPolicy`, store rebuild, or delete)
/// changes at least one field, making stale cache hits impossible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RepoStamp {
  /// Repository catalog id (catches delete + recreate under the same name).
  pub(crate) repo_id: RepositoryId,
  /// Owner shard's `SvnStore::generation` (catches store rebuild / drop).
  pub(crate) store_generation: u64,
  /// Register object-record count (increments on every commit, import, revprop, or lock record).
  pub(crate) object_count: usize,
  /// Current youngest revision (`records.youngest()`).
  pub(crate) youngest: Revision,
  /// Catalog policy version (increments on every `SetRepositoryPolicy`).
  pub(crate) policy_version: u64,
  /// Lock-free `Acquire` mutation epoch (`load_svn_epoch(repo_id)`).
  pub(crate) epoch: u64,
}

/// Result of checking live repository existence, store recovery, and principal authorization on
/// the repository's owner shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveRepoCheck {
  /// Repository and store are live and `principal` holds at least `Access::Read`.
  Authorized {
    /// Live validation stamp of the repository.
    stamp: RepoStamp,
    /// Effective repository-level access (`Read` or `Write`).
    access: Access,
    /// `true` iff `principal` holds uniform read access across every path and copy source in the
    /// repository (`PrincipalRules::uniform() >= Some(Access::Read)`), so shared pre-rendered log
    /// wire frames leak zero restricted paths or revprops.
    unrestricted_read: bool,
  },
  /// Repository missing, id mismatched, or `principal` has `Access::None`.
  Denied,
  /// Repository exists but its Subversion store is unrecovered or mid-import (`E160004`).
  StoreMissing,
}

/// Canonical representation of cacheable `log` revprop requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LogRevpropsKey {
  /// Subset of `{svn:author, svn:date, svn:log}` encoded as a 3-bit mask (`0` = empty revprops).
  StandardMask(u8),
  /// Every revision property (`all-revprops`).
  All,
}

/// Parsed, cacheable read-only `log` command (`discover_changed_paths == false`,
/// `include_merged_revisions == false`, at most one canonical path, standard/empty/all revprops).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedLogQuery {
  /// Canonical repository path (`"/"` for root / empty paths).
  pub(crate) path: String,
  /// Raw start revision before settling against `youngest` (`None` or negative => `youngest`).
  pub(crate) start: Option<i64>,
  /// Raw end revision before settling against `youngest` (`None` or negative => `youngest`).
  pub(crate) end: Option<i64>,
  /// Strict node history flag (`strict-node`).
  pub(crate) strict_node: bool,
  /// Top-level revision limit (`0` = unlimited).
  pub(crate) limit: u64,
  /// Requested revision properties.
  pub(crate) revprops: LogRevpropsKey,
}

/// Fast-path classification of the next client `ra_svn` command item on an authenticated session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FastCommand {
  /// Incomplete item: wait for more socket bytes.
  NeedMore,
  /// `( get-latest-rev ( ) )` occupying the first `consumed` bytes of `input`.
  GetLatestRev {
    /// Bytes consumed from `input`.
    consumed: usize,
  },
  /// Cacheable read-only `log` command occupying the first `consumed` bytes of `input`.
  CacheableLog {
    /// Parsed query parameters.
    query: ParsedLogQuery,
    /// Bytes consumed from `input`.
    consumed: usize,
  },
  /// `reparent` command; caller marks session reparented and falls through to `Connection`.
  Reparent,
  /// Any other command (or non-cacheable `log`, malformed input, etc.): handle via `Connection`.
  Other,
}

/// Cache key for one pre-rendered `ra_svn` `log` wire response on a shard.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LogCacheKey {
  /// Live repository stamp (repo id, generation, object count, youngest, policy version, epoch).
  pub(crate) stamp: RepoStamp,
  /// Settled start revision (`0..=stamp.youngest`).
  pub(crate) start_rev: Revision,
  /// Settled end revision (`0..=stamp.youngest`).
  pub(crate) end_rev: Revision,
  /// Revision limit (`0` = unlimited).
  pub(crate) limit: u64,
  /// Strict node history flag (normalized to `false` for root-alone queries).
  pub(crate) strict_node: bool,
  /// Requested revision properties.
  pub(crate) revprops: LogRevpropsKey,
  /// Canonical repository path.
  pub(crate) path: String,
}

/// Result of rendering a cacheable `log` response on the owner shard after a shard-local miss.
#[derive(Debug)]
pub(crate) enum OwnerRender {
  /// Successfully rendered full wire bytes (`TRIVIAL_AUTH_OK + entries + LOG_TAIL_OK`) under
  /// `stamp`.
  Rendered {
    /// Complete wire response bytes.
    wire: Vec<u8>,
    /// Live stamp at render time.
    stamp: RepoStamp,
  },
  /// Principal lacks read access.
  Denied,
  /// Backing store is unrecovered or importing (`E160004`).
  StoreMissing,
  /// Cannot be served via the unrestricted wire cache (e.g. path-restricted authz, out-of-range
  /// revision, non-existent path, or response exceeds the shard's derived cache byte budget);
  /// caller should fall back to normal `Connection` execution on the owner shard.
  Fallback,
}

/// Derived: byte capacity for one shard's `svn log` wire cache and owner-shard quiet-log index
/// (R3): one connection's equal share of the shard's `metadata_class_bytes` floored at one client
/// region (`region.total_bytes()`) and capped at `metadata_class_bytes`.
pub(crate) fn log_cache_budget(state: &ShardState) -> usize {
  let connections = state.config.vcs_connections_per_shard().get().max(1);
  let denom = u64::try_from(connections).unwrap_or(u64::MAX).max(1);
  let class_cap = usize::try_from(state.config.store.metadata_class_bytes).unwrap_or(usize::MAX);
  let per_conn = usize::try_from(
    state
      .config
      .store
      .metadata_class_bytes
      .checked_div(denom)
      .unwrap_or(0),
  )
  .unwrap_or(usize::MAX);
  let region = state.config.region.total_bytes();
  per_conn.max(region).min(class_cap)
}

/// Derived: maximum entries kept in the owner shard's [`OwnerAuthzCache`] (one entry per admitted
/// VCS connection on the shard, R3).
fn authz_cache_cap(state: &ShardState) -> usize {
  state.config.vcs_connections_per_shard().get().max(1)
}

/// Bounded FIFO cache of compiled `(Access, unrestricted_read)` results on the owner shard, keyed
/// by `(repo_id, policy_version, principal_key)` so `SetRepositoryPolicy` invalidates immediately.
#[derive(Default)]
struct OwnerAuthzCache {
  /// Cached verdicts by `(repo_id, policy_version, principal_key)`.
  entries: BTreeMap<(RepositoryId, u64, Vec<u8>), (Access, bool)>,
  /// Insertion order for bounded FIFO eviction.
  order: VecDeque<(RepositoryId, u64, Vec<u8>)>,
}

impl OwnerAuthzCache {
  /// Looks up `(repo_id, policy_version, principal_key)`.
  fn get(&self, key: &(RepositoryId, u64, Vec<u8>)) -> Option<(Access, bool)> {
    self.entries.get(key).copied()
  }

  /// Inserts `value` under `key`, evicting oldest entries to stay within `cap`.
  fn insert(&mut self, key: (RepositoryId, u64, Vec<u8>), value: (Access, bool), cap: usize) {
    if cap == 0 {
      return;
    }
    if let Some(slot) = self.entries.get_mut(&key) {
      *slot = value;
      return;
    }
    while self.entries.len() >= cap {
      let Some(oldest) = self.order.pop_front() else {
        break;
      };
      self.entries.remove(&oldest);
    }
    self.order.push_back(key.clone());
    self.entries.insert(key, value);
  }
}

/// Pre-rendered descending `svn log -q` (`svn:author` + `svn:date`) wire buffer for one repository
/// on its owner shard, enabling O(1) slice extraction for any descending range and limit.
struct QuietLogEntry {
  /// Repository stamp under which `bytes` and `offsets` were rendered (policy-independent).
  repo_id: RepositoryId,
  /// `SvnStore::generation`.
  store_generation: u64,
  /// Register object count.
  object_count: usize,
  /// Youngest revision included in `bytes`.
  youngest: Revision,
  /// Mutation epoch at render time.
  epoch: u64,
  /// Concatenated `ra_svn` log entries from `youngest` down to `0`.
  bytes: Vec<u8>,
  /// Byte offset of revision `youngest - idx` for `idx in 0..=youngest`, plus terminal `bytes.len()`.
  offsets: Vec<usize>,
}

impl QuietLogEntry {
  /// Whether this entry still matches `stamp` and the live `Acquire` mutation epoch.
  fn matches(&self, stamp: &RepoStamp) -> bool {
    self.repo_id == stamp.repo_id
      && self.store_generation == stamp.store_generation
      && self.object_count == stamp.object_count
      && self.youngest == stamp.youngest
      && self.epoch == stamp.epoch
      && load_svn_epoch(stamp.repo_id) == stamp.epoch
  }

  /// Total heap bytes charged against the shard's cache budget.
  fn byte_size(&self) -> usize {
    self
      .bytes
      .len()
      .saturating_add(self.offsets.len().saturating_mul(size_of::<usize>()))
  }

  /// Slices `[start_rev..=end_rev]` descending (at most `limit`, or unlimited when `limit == 0`)
  /// into a complete `ra_svn` wire response (`TRIVIAL_AUTH_OK + entries + LOG_TAIL_OK`).
  fn slice_descending(
    &self,
    start_rev: Revision,
    end_rev: Revision,
    limit: u64,
    max_bytes: usize,
  ) -> Option<Vec<u8>> {
    if start_rev > self.youngest || end_rev > start_rev {
      return None;
    }
    let count = start_rev.saturating_sub(end_rev).saturating_add(1);
    let take = if limit == 0 { count } else { count.min(limit) };
    let first_idx = usize::try_from(self.youngest.saturating_sub(start_rev)).ok()?;
    let end_idx = first_idx.checked_add(usize::try_from(take).ok()?)?;
    let start_off = *self.offsets.get(first_idx)?;
    let end_off = *self.offsets.get(end_idx)?;
    let body = self.bytes.get(start_off..end_off)?;
    let total = TRIVIAL_AUTH_OK
      .len()
      .saturating_add(body.len())
      .saturating_add(LOG_TAIL_OK.len());
    if total > max_bytes {
      return None;
    }
    let mut wire = Vec::with_capacity(total);
    wire.extend_from_slice(TRIVIAL_AUTH_OK);
    wire.extend_from_slice(body);
    wire.extend_from_slice(LOG_TAIL_OK);
    Some(wire)
  }
}

/// Bounded per-owner-shard map of pre-rendered [`QuietLogEntry`] buffers.
#[derive(Default)]
struct QuietLogIndex {
  /// Entries by `RepositoryId`.
  entries: BTreeMap<RepositoryId, QuietLogEntry>,
  /// Insertion order for FIFO eviction.
  order: VecDeque<RepositoryId>,
  /// Current total bytes held across `entries`.
  total_bytes: usize,
}

impl QuietLogIndex {
  /// Inserts `entry` for `id`, evicting old entries to stay within `budget`.
  fn insert(&mut self, entry: QuietLogEntry, budget: usize) {
    let id = entry.repo_id;
    let size = entry.byte_size();
    self.remove(id);
    if size > budget {
      return;
    }
    while self.total_bytes.saturating_add(size) > budget {
      let Some(oldest) = self.order.pop_front() else {
        break;
      };
      if let Some(evicted) = self.entries.remove(&oldest) {
        self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_size());
      }
    }
    self.total_bytes = self.total_bytes.saturating_add(size);
    self.order.push_back(id);
    self.entries.insert(id, entry);
  }

  /// Removes any cached quiet-log entry for `id`.
  fn remove(&mut self, id: RepositoryId) {
    if let Some(removed) = self.entries.remove(&id) {
      self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size());
    }
  }
}

/// Bounded shard-local cache of complete pre-rendered `ra_svn` `log` wire responses (R2: thread-
/// local, zero locks; R3: bounded by [`log_cache_budget`]).
#[derive(Default)]
struct ShardLogCache {
  /// Cached wire responses by [`LogCacheKey`].
  entries: BTreeMap<LogCacheKey, Vec<u8>>,
  /// Insertion order for bounded FIFO eviction.
  order: VecDeque<LogCacheKey>,
  /// Total cached wire bytes held on this shard.
  total_bytes: usize,
}

impl ShardLogCache {
  /// Copies cached wire bytes for `key` directly into `out` if present and the lock-free `Acquire`
  /// epoch still matches `key.stamp.epoch`.
  fn copy_into(&self, key: &LogCacheKey, out: &mut Vec<u8>) -> bool {
    if load_svn_epoch(key.stamp.repo_id) != key.stamp.epoch {
      return false;
    }
    let Some(bytes) = self.entries.get(key) else {
      return false;
    };
    out.extend_from_slice(bytes);
    true
  }

  /// Inserts `wire` under `key`, evicting oldest entries so `total_bytes <= budget`.
  fn insert(&mut self, key: LogCacheKey, wire: Vec<u8>, budget: usize) {
    let size = wire.len();
    if size > budget {
      return;
    }
    if let Some(old) = self.entries.remove(&key) {
      self.total_bytes = self.total_bytes.saturating_sub(old.len());
    }
    while self.total_bytes.saturating_add(size) > budget {
      let Some(oldest) = self.order.pop_front() else {
        break;
      };
      if let Some(evicted) = self.entries.remove(&oldest) {
        self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
      }
    }
    self.total_bytes = self.total_bytes.saturating_add(size);
    self.order.push_back(key.clone());
    self.entries.insert(key, wire);
  }
}

thread_local! {
  /// Owner-shard cache of compiled `(Access, unrestricted_read)` verdicts.
  static OWNER_AUTHZ_CACHE: RefCell<OwnerAuthzCache> = RefCell::new(OwnerAuthzCache::default());
  /// Owner-shard pre-rendered descending `log -q` buffers.
  static QUIET_LOG_INDEX: RefCell<QuietLogIndex> = RefCell::new(QuietLogIndex::default());
  /// Per-shard read-anywhere pre-rendered `log` wire response cache.
  static SHARD_LOG_CACHE: RefCell<ShardLogCache> = RefCell::new(ShardLogCache::default());
  /// Thread-local non-vacuity hit counter (mirrors [`LOG_CACHE_HITS`] for shard-free unit tests).
  static LOCAL_LOG_HITS: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity miss counter (mirrors [`LOG_CACHE_MISSES`] for shard-free unit tests).
  static LOCAL_LOG_MISSES: Cell<u64> = const { Cell::new(0) };
}

/// Non-vacuity counter: `svn log` cache hits recorded on the current thread.
#[cfg(test)]
pub(crate) fn svn_log_cache_hits() -> u64 {
  LOCAL_LOG_HITS.with(Cell::get)
}

/// Non-vacuity counter: `svn log` cache misses recorded on the current thread.
#[cfg(test)]
pub(crate) fn svn_log_cache_misses() -> u64 {
  LOCAL_LOG_MISSES.with(Cell::get)
}

/// Records one cache hit on both the thread-local and shard status counters.
pub(crate) fn record_hit() {
  LOCAL_LOG_HITS.with(|count| count.set(count.get().saturating_add(1)));
  let _ = crate::state::with_state(|state| state.count(LOG_CACHE_HITS, 1));
}

/// Records one cache miss on both the thread-local and shard status counters.
pub(crate) fn record_miss() {
  LOCAL_LOG_MISSES.with(|count| count.set(count.get().saturating_add(1)));
  let _ = crate::state::with_state(|state| state.count(LOG_CACHE_MISSES, 1));
}

/// Removes any owner-shard pre-rendered quiet-log index for `id` (called on store free / abandon).
pub(crate) fn evict_quiet_local(id: RepositoryId) {
  QUIET_LOG_INDEX.with(|index| index.borrow_mut().remove(id));
}

/// Copies a cached pre-rendered `log` wire response into `out` on the current shard if present and
/// still valid against `load_svn_epoch`.
pub(crate) fn lookup_local(key: &LogCacheKey, out: &mut Vec<u8>) -> bool {
  SHARD_LOG_CACHE.with(|cache| cache.borrow().copy_into(key, out))
}

/// Inserts a rendered `log` wire response into the current shard's bounded cache.
pub(crate) fn insert_local(key: LogCacheKey, wire: Vec<u8>) {
  let budget = crate::state::with_state(|state| log_cache_budget(state)).unwrap_or(0);
  if budget == 0 {
    return;
  }
  SHARD_LOG_CACHE.with(|cache| cache.borrow_mut().insert(key, wire, budget));
}

/// Evaluates live repository existence, store availability, [`RepoStamp`], and `principal`'s
/// effective access on the repository's owner shard `state`.
pub(crate) fn check_live_repo_in(
  state: &mut ShardState,
  id: RepositoryId,
  name: &str,
  principal: &Principal,
) -> LiveRepoCheck {
  let cap = authz_cache_cap(state);
  let (access, unrestricted_read, object_count, policy_version) = {
    let repos = state.db.partition().repositories();
    let Some(record) = repos
      .repository_named(name)
      .filter(|record| record.id == id)
    else {
      return LiveRepoCheck::Denied;
    };
    let (access, unrestricted_read) = cached_authz_for(cap, record, principal);
    if access < Access::Read {
      return LiveRepoCheck::Denied;
    }
    (
      access,
      unrestricted_read,
      repos.object_count(id),
      record.policy.version,
    )
  };
  if state.vcs_stores.importing(id) {
    return LiveRepoCheck::StoreMissing;
  }
  let Some(svn) = state.vcs_stores.subversion(id) else {
    return LiveRepoCheck::StoreMissing;
  };
  let Some(records) = svn.records.as_ref() else {
    return LiveRepoCheck::StoreMissing;
  };
  let stamp = RepoStamp {
    repo_id: id,
    store_generation: svn.generation,
    object_count,
    youngest: records.youngest(),
    policy_version,
    epoch: load_svn_epoch(id),
  };
  LiveRepoCheck::Authorized {
    stamp,
    access,
    unrestricted_read,
  }
}

/// Resolves `(Access, unrestricted_read)` for `principal` on `record`, consulting the bounded
/// owner-shard [`OWNER_AUTHZ_CACHE`] keyed by `(record.id, record.policy.version, principal.key())`.
fn cached_authz_for(
  cap: usize,
  record: &slates_db::catalog::RepositoryRecord,
  principal: &Principal,
) -> (Access, bool) {
  let key = (record.id, record.policy.version, principal.key());
  if let Some(hit) = OWNER_AUTHZ_CACHE.with(|cache| cache.borrow().get(&key)) {
    return hit;
  }
  let access = super::access_for_record(record, principal);
  let unrestricted = access >= Access::Read
    && crate::vcs_policy::svn_read_rules(record, principal)
      .uniform()
      .is_some_and(|level| level >= Access::Read);
  OWNER_AUTHZ_CACHE.with(|cache| cache.borrow_mut().insert(key, (access, unrestricted), cap));
  (access, unrestricted)
}

/// Pre-warms the owner shard's descending [`QuietLogIndex`] for Subversion repository `id` once an
/// import finishes so even the first `svn log -q` serves from pre-rendered wire bytes.
pub(crate) fn prewarm_quiet_log(state: &mut ShardState, id: RepositoryId) {
  let budget = log_cache_budget(state);
  let object_count = state.db.partition().repositories().object_count(id);
  let Some(svn) = state.vcs_stores.subversion(id) else {
    return;
  };
  let Some(records) = svn.records.as_ref() else {
    return;
  };
  let stamp = RepoStamp {
    repo_id: id,
    store_generation: svn.generation,
    object_count,
    youngest: records.youngest(),
    policy_version: 0,
    epoch: load_svn_epoch(id),
  };
  if let Some(entry) = build_quiet_log_entry(records, stamp, budget) {
    QUIET_LOG_INDEX.with(|index| index.borrow_mut().insert(entry, budget));
  }
}

/// Builds a descending [`QuietLogEntry`] covering revisions `youngest..=0` within `budget` bytes;
/// returns `None` if any revision lacks properties or the buffer would exceed `budget`.
fn build_quiet_log_entry(
  records: &slates_svn::migration::Repository,
  stamp: RepoStamp,
  budget: usize,
) -> Option<QuietLogEntry> {
  let rev_count = usize::try_from(stamp.youngest).ok()?.checked_add(1)?;
  let offset_bytes = rev_count.checked_add(1)?.checked_mul(size_of::<usize>())?;
  if offset_bytes >= budget {
    return None;
  }
  let byte_cap = budget.saturating_sub(offset_bytes);
  let mut bytes = Vec::new();
  let mut offsets = Vec::with_capacity(rev_count.saturating_add(1));
  for rev in (0..=stamp.youngest).rev() {
    offsets.push(bytes.len());
    let props = records.revision_properties(rev)?;
    let author = props.get(AUTHOR_PROP).map(Vec::as_slice);
    let date = props.get(DATE_PROP).map(Vec::as_slice);
    write_quiet_entry(rev, author, date, &mut bytes).ok()?;
    if bytes.len() > byte_cap {
      return None;
    }
  }
  offsets.push(bytes.len());
  Some(QuietLogEntry {
    repo_id: stamp.repo_id,
    store_generation: stamp.store_generation,
    object_count: stamp.object_count,
    youngest: stamp.youngest,
    epoch: stamp.epoch,
    bytes,
    offsets,
  })
}

/// Appends one quiet-log (`svn:author`, `svn:date`) `ra_svn` entry matching `log.rs::items_entry`
/// byte-for-byte.
fn write_quiet_entry(
  revision: Revision,
  author: Option<&[u8]>,
  date: Option<&[u8]>,
  out: &mut Vec<u8>,
) -> Result<(), ra_svn::ItemError> {
  out.extend_from_slice(ENTRY_HEAD);
  ra_svn::write(&Value::Number(revision), out)?;
  write_opt_string(author, out)?;
  write_opt_string(date, out)?;
  out.extend_from_slice(EMPTY_OPT);
  out.extend_from_slice(ENTRY_TAIL);
  Ok(())
}

/// Writes an optional byte string as `( <len>:<bytes> ) ` or `( ) `.
fn write_opt_string(value: Option<&[u8]>, out: &mut Vec<u8>) -> Result<(), ra_svn::ItemError> {
  match value {
    Some(bytes) => {
      out.extend_from_slice(LIST_OPEN);
      ra_svn::write(&Value::String(bytes), out)?;
      out.extend_from_slice(LIST_CLOSE);
    }
    None => out.extend_from_slice(EMPTY_OPT),
  }
  Ok(())
}

/// Appends a complete `get-latest-rev` `ra_svn` wire response for `youngest` to `out`.
pub(crate) fn write_latest_rev(youngest: Revision, out: &mut Vec<u8>) {
  out.extend_from_slice(TRIVIAL_AUTH_OK);
  out.extend_from_slice(REV_PREFIX);
  let _ = ra_svn::write(&Value::Number(youngest), out);
  out.extend_from_slice(REV_SUFFIX);
}

/// Settles a cacheable `ParsedLogQuery` against `stamp` into a concrete [`LogCacheKey`]; returns
/// `None` if either revision exceeds `stamp.youngest` (so the caller falls back to `Connection`
/// for the exact `No such revision` error).
pub(crate) fn settle_log_key(query: &ParsedLogQuery, stamp: RepoStamp) -> Option<LogCacheKey> {
  let start_rev = settle_rev(query.start, stamp.youngest)?;
  let end_rev = settle_rev(query.end, stamp.youngest)?;
  let strict_node = if query.path == ROOT_PATH {
    false
  } else {
    query.strict_node
  };
  Some(LogCacheKey {
    stamp,
    start_rev,
    end_rev,
    limit: query.limit,
    strict_node,
    revprops: query.revprops,
    path: query.path.clone(),
  })
}

/// Settles one optional signed revision number against `youngest`.
fn settle_rev(raw: Option<i64>, youngest: Revision) -> Option<Revision> {
  match raw.filter(|&rev| rev >= 0) {
    None => Some(youngest),
    Some(rev) => {
      let rev = u64::try_from(rev).ok()?;
      (rev <= youngest).then_some(rev)
    }
  }
}

/// Classifies the next `ra_svn` command item at the front of `input` for read-anywhere handling.
pub(crate) fn parse_fast_command(input: &[u8], session_base: &str, limits: Limits) -> FastCommand {
  if input.is_empty() {
    return FastCommand::NeedMore;
  }
  let bounds = Bounds {
    item_bytes: limits.item_bytes,
    word_bytes: LONGEST_WORD,
    depth: COMMAND_DEPTH,
    nodes: limits
      .item_bytes
      .checked_div(PARSED_ITEM_BYTES)
      .unwrap_or(0),
  };
  let (value, consumed) = match Parser::new(bounds).parse(input) {
    Ok(Parsed::NeedMore { .. }) => return FastCommand::NeedMore,
    Ok(Parsed::Item { value, consumed }) => (value, consumed),
    Err(_) => return FastCommand::Other,
  };
  let Value::List(parts) = &value else {
    return FastCommand::Other;
  };
  let (Some(Value::Word(name)), Some(Value::List(params))) = (parts.first(), parts.get(1)) else {
    return FastCommand::Other;
  };
  match *name {
    "get-latest-rev" if parts.len() == COMMAND_TUPLE_LEN && params.is_empty() => {
      FastCommand::GetLatestRev { consumed }
    }
    "reparent" => FastCommand::Reparent,
    "log" if parts.len() == COMMAND_TUPLE_LEN => match parse_cacheable_log(params, session_base) {
      Some(query) => FastCommand::CacheableLog { query, consumed },
      None => FastCommand::Other,
    },
    _ => FastCommand::Other,
  }
}

/// Parses a read-only cacheable `log` parameter list (`changed_paths == false`, `merged == false`,
/// 0 or 1 path, standard/empty/all revprops); returns `None` for any other shape.
fn parse_cacheable_log(params: &[Value<'_>], session_base: &str) -> Option<ParsedLogQuery> {
  let path = parse_single_path(params.first()?, session_base)?;
  let start = parse_opt_revnum(params.get(IDX_START)?)?;
  let end = parse_opt_revnum(params.get(IDX_END)?)?;
  let changed_paths = parse_bool(params.get(IDX_CHANGED_PATHS)?)?;
  let strict_node = parse_bool(params.get(IDX_STRICT)?)?;
  if changed_paths {
    return None;
  }
  let (limit, merged, revprops) = parse_log_tail(params)?;
  if merged {
    return None;
  }
  Some(ParsedLogQuery {
    path,
    start,
    end,
    strict_node,
    limit: if limit > LIMIT_CEILING { 0 } else { limit },
    revprops,
  })
}

/// Parses the `paths` list when it has 0 or 1 string path, canonicalized against `session_base`.
fn parse_single_path(param: &Value<'_>, session_base: &str) -> Option<String> {
  let Value::List(paths) = param else {
    return None;
  };
  match paths.as_slice() {
    [] => Some(ROOT_PATH.to_owned()),
    [Value::String(bytes)] => {
      let cstr = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
      let rel = std::str::from_utf8(cstr).ok()?;
      Some(reads::full_path_of(session_base, rel))
    }
    _ => None,
  }
}

/// Parses `(?r)`: `( )` -> `Some(None)`, `( N )` -> `Some(Some(signed))`.
fn parse_opt_revnum(param: &Value<'_>) -> Option<Option<i64>> {
  let Value::List(items) = param else {
    return None;
  };
  match items.first() {
    None => Some(None),
    Some(Value::Number(num)) => Some(Some(i64::from_ne_bytes(num.to_ne_bytes()))),
    Some(_) => None,
  }
}

/// Parses an `ra_svn` boolean word (`true` / `false`).
fn parse_bool(param: &Value<'_>) -> Option<bool> {
  match param {
    Value::Word("true") => Some(true),
    Value::Word("false") => Some(false),
    _ => None,
  }
}

/// Parses the optional tail of `log` (`limit`, `merged`, `revprops` mode and list).
fn parse_log_tail(params: &[Value<'_>]) -> Option<(u64, bool, LogRevpropsKey)> {
  match params.len() {
    COMPAT_ITEMS => Some((0, false, LogRevpropsKey::StandardMask(STANDARD_MASK))),
    LIMIT_ITEMS => {
      let Value::Number(limit) = params.get(IDX_LIMIT)? else {
        return None;
      };
      Some((*limit, false, LogRevpropsKey::StandardMask(STANDARD_MASK)))
    }
    count if count >= WHOLE_ITEMS => {
      let Value::Number(limit) = params.get(IDX_LIMIT)? else {
        return None;
      };
      let merged = parse_bool(params.get(IDX_MERGED)?)?;
      let revprops = parse_revprops(
        params.get(IDX_REVPROPS_WORD)?,
        params.get(IDX_REVPROPS_LIST)?,
      )?;
      Some((*limit, merged, revprops))
    }
    _ => None,
  }
}

/// Parses the `revprops` mode word and name list when cacheable (`all-revprops` or subset of
/// `{svn:author, svn:date, svn:log}`).
fn parse_revprops(word: &Value<'_>, names: &Value<'_>) -> Option<LogRevpropsKey> {
  let (Value::Word(mode), Value::List(list)) = (word, names) else {
    return None;
  };
  match *mode {
    "all-revprops" if list.is_empty() => Some(LogRevpropsKey::All),
    "revprops" => {
      let mut mask = 0u8;
      for item in list {
        let Value::String(raw) = item else {
          return None;
        };
        let name = raw.split(|byte| *byte == 0).next().unwrap_or_default();
        let bit = match name {
          AUTHOR_PROP => REVPROP_AUTHOR,
          DATE_PROP => REVPROP_DATE,
          LOG_PROP => REVPROP_LOG,
          _ => return None,
        };
        if mask & bit != 0 {
          return None;
        }
        mask |= bit;
      }
      Some(LogRevpropsKey::StandardMask(mask))
    }
    _ => None,
  }
}

/// Context needed on the owner shard to render a cache-miss `log` command into exact `ra_svn` wire
/// bytes.
#[derive(Clone, Debug)]
pub(crate) struct OwnerRenderRequest {
  /// Repository id.
  pub(crate) id: RepositoryId,
  /// Repository name.
  pub(crate) name: String,
  /// Authenticated principal.
  pub(crate) principal: Principal,
  /// Session base path (`"/"` or `"/subpath"`).
  pub(crate) session_base: String,
  /// Negotiated client capabilities.
  pub(crate) capabilities: ClientCapabilities,
  /// Exact client command bytes `( log ( ... ) ) `.
  pub(crate) raw_command: Vec<u8>,
  /// Parsed query parameters.
  pub(crate) query: ParsedLogQuery,
  /// Connection limits for command parsing.
  pub(crate) limits: Limits,
}

/// Renders `request` on the repository's owner shard `state`:
/// 1. Validates live repository record, store recovery, and principal authorization.
/// 2. Requires `unrestricted_read == true` (path-restricted principals return `Fallback`).
/// 3. For descending root quiet-logs (`path == "/"`, `revprops == StandardMask(QUIET_MASK)`),
///    serves directly in O(1) from the owner's pre-rendered [`QUIET_LOG_INDEX`] (building it once
///    if absent).
/// 4. For all other cacheable queries, drives the real [`slates_svn::reads::answer`] +
///    [`slates_svn::reads::Stream::resume`] within `log_cache_budget(state)` bytes so wire output
///    is guaranteed byte-identical to uncached `slates_svn`.
pub(crate) fn render_log_on_owner(
  state: &mut ShardState,
  request: &OwnerRenderRequest,
) -> OwnerRender {
  let (stamp, unrestricted_read) =
    match check_live_repo_in(state, request.id, &request.name, &request.principal) {
      LiveRepoCheck::Authorized {
        stamp,
        unrestricted_read,
        ..
      } => (stamp, unrestricted_read),
      LiveRepoCheck::Denied => return OwnerRender::Denied,
      LiveRepoCheck::StoreMissing => return OwnerRender::StoreMissing,
    };
  if !unrestricted_read {
    return OwnerRender::Fallback;
  }
  let Some(key) = settle_log_key(&request.query, stamp) else {
    return OwnerRender::Fallback;
  };
  let budget = log_cache_budget(state);
  if key.path == ROOT_PATH
    && key.revprops == LogRevpropsKey::StandardMask(QUIET_MASK)
    && key.start_rev >= key.end_rev
    && let Some(wire) = try_quiet_index_slice(state, &key, budget)
  {
    return OwnerRender::Rendered { wire, stamp };
  }
  render_via_reads(state, request, stamp, budget)
}

/// Slices a descending root `log -q` from `QUIET_LOG_INDEX`, lazily building it on the owner shard
/// if not yet populated for `key.stamp`.
fn try_quiet_index_slice(state: &ShardState, key: &LogCacheKey, budget: usize) -> Option<Vec<u8>> {
  let hit = QUIET_LOG_INDEX.with(|index| {
    index
      .borrow()
      .entries
      .get(&key.stamp.repo_id)
      .filter(|entry| entry.matches(&key.stamp))
      .and_then(|entry| entry.slice_descending(key.start_rev, key.end_rev, key.limit, budget))
  });
  if hit.is_some() {
    return hit;
  }
  let records = state.vcs_stores.subversion_records(key.stamp.repo_id)?;
  let entry = build_quiet_log_entry(records, key.stamp, budget)?;
  let sliced = entry.slice_descending(key.start_rev, key.end_rev, key.limit, budget);
  QUIET_LOG_INDEX.with(|index| index.borrow_mut().insert(entry, budget));
  sliced
}

/// Renders any cacheable unrestricted `log` query via the canonical `slates_svn::reads::answer` +
/// `Stream::resume` engine, capping output at `budget` bytes.
fn render_via_reads(
  state: &mut ShardState,
  request: &OwnerRenderRequest,
  stamp: RepoStamp,
  budget: usize,
) -> OwnerRender {
  let bounds = Bounds {
    item_bytes: request.limits.item_bytes,
    word_bytes: LONGEST_WORD,
    depth: COMMAND_DEPTH,
    nodes: request
      .limits
      .item_bytes
      .checked_div(PARSED_ITEM_BYTES)
      .unwrap_or(0),
  };
  let Ok(Parsed::Item { value, .. }) = Parser::new(bounds).parse(&request.raw_command) else {
    return OwnerRender::Fallback;
  };
  let rendered = lend_in(state, request.id, |lent| {
    let session = Session {
      base: &request.session_base,
      uuid: lent.uuid,
      capabilities: request.capabilities,
      authz: None,
      authentication: Authentication::Settled,
    };
    let mut out = Vec::new();
    let outcome = reads::answer(lent.index, lent.repository, &session, &value, &mut out).ok()?;
    match outcome {
      Outcome::Answered => (out.len() <= budget).then_some(out),
      Outcome::Streaming(mut stream) => {
        let step_budget = Budget {
          room: budget,
          steps: usize::MAX,
          quantum: None,
        };
        loop {
          match stream
            .resume(lent.index, lent.repository, &session, &mut out, step_budget)
            .ok()?
          {
            Progress::Done => break (out.len() <= budget).then_some(out),
            Progress::More if out.len() <= budget => {}
            Progress::More | Progress::Close | Progress::Waiting(_) => break None,
          }
        }
      }
      Outcome::Close | Outcome::Elsewhere | Outcome::Authenticate => None,
    }
  });
  match rendered {
    None => OwnerRender::StoreMissing,
    Some(Some(wire)) => OwnerRender::Rendered { wire, stamp },
    Some(None) => OwnerRender::Fallback,
  }
}

/// Computes the initial session base path from a resolved [`slates_svn::find::Found`] URL and its
/// repository `depth`, matching `slates_svn::serve::repository_path`.
pub(crate) fn initial_session_base(
  found: &slates_svn::find::Found,
  depth: usize,
) -> Option<String> {
  let tail = found.segments.get(depth..)?;
  if tail.is_empty() {
    return Some(ROOT_PATH.to_owned());
  }
  let mut base = String::new();
  for segment in tail {
    base.push('/');
    base.push_str(std::str::from_utf8(segment).ok()?);
  }
  Some(base)
}

#[cfg(test)]
mod unit_tests {
  use std::collections::BTreeMap;

  use slates_svn::dump::Uuid;
  use slates_svn::index::{Action, ChangedPath, NodeKind, RevisionRecord};
  use slates_svn::migration::{Repository as SvnRecords, Room};

  use super::*;

  /// Independent oracle check (R5): Do render quiet-log entries with `build_quiet_log_entry` and
  /// slice descending ranges (full, `youngest..=1`, `limit=2`, single revision) over a repository
  /// containing normal revprops, missing author, missing date, and custom revprops (`x-ticket`).
  /// Expect: every sliced wire buffer equals `slates_svn::reads::answer` + `Stream::resume`
  /// byte for byte.
  #[test]
  fn quiet_log_index_matches_slates_svn_reads_byte_for_byte() {
    let uuid = Uuid::parse(b"00000000-0000-4000-8000-00000000c0de").unwrap();
    let room = Room {
      entries: 1 << 12,
      bytes: 1 << 16,
    };
    let mut records = SvnRecords::new(uuid, b"2026-01-01T00:00:00.000000Z", room).unwrap();
    let commit_props = [
      BTreeMap::from([
        (b"svn:author".to_vec(), b"alice".to_vec()),
        (
          b"svn:date".to_vec(),
          b"2026-01-02T00:00:00.000000Z".to_vec(),
        ),
        (b"svn:log".to_vec(), b"r1 commit message".to_vec()),
      ]),
      BTreeMap::from([
        (
          b"svn:date".to_vec(),
          b"2026-01-03T00:00:00.000000Z".to_vec(),
        ),
        (b"svn:log".to_vec(), b"no author".to_vec()),
        (b"x-ticket".to_vec(), b"T-42".to_vec()),
      ]),
      BTreeMap::from([
        (b"svn:author".to_vec(), b"bob".to_vec()),
        (b"svn:log".to_vec(), b"no date".to_vec()),
      ]),
      BTreeMap::from([
        (b"svn:author".to_vec(), b"carol".to_vec()),
        (
          b"svn:date".to_vec(),
          b"2026-01-05T00:00:00.000000Z".to_vec(),
        ),
      ]),
    ];
    for (idx, props) in commit_props.into_iter().enumerate() {
      let head = u64::try_from(idx).unwrap();
      let rev = slates_svn::commit::revision::Revision {
        head,
        record: RevisionRecord {
          transaction: format!("{head}-1"),
          changes: vec![ChangedPath {
            path: format!("/dir{idx}"),
            action: Action::Add,
            kind: NodeKind::Directory,
            copy_from: None,
            text: None,
            properties: None,
            mergeinfo_modified: false,
          }],
        },
        properties: props,
        contents: BTreeMap::new(),
        stored: BTreeMap::new(),
        lock_entries: Vec::new(),
      };
      assert_eq!(records.commit(rev), Ok(head + 1));
    }

    let stamp = RepoStamp {
      repo_id: RepositoryId { bytes: [7; 16] },
      store_generation: 1,
      object_count: 5,
      youngest: 4,
      policy_version: 0,
      epoch: load_svn_epoch(RepositoryId { bytes: [7; 16] }),
    };
    let index = build_quiet_log_entry(&records, stamp, 1 << 20).expect("index built");
    let repo_uuid = records.uuid();
    let uuid_str = std::str::from_utf8(repo_uuid.as_bytes()).unwrap();

    for (start, end, limit) in [(4, 0, 0), (4, 1, 0), (4, 0, 2), (3, 1, 1), (2, 2, 0)] {
      let fast = index
        .slice_descending(start, end, limit, 1 << 20)
        .expect("sliced");
      let cmd = format!(
        "( log ( ( 0: ) ( {start} ) ( {end} ) false false {limit} false revprops ( 10:svn:author 8:svn:date ) ) ) "
      );
      let bounds = Bounds {
        item_bytes: 1 << 16,
        word_bytes: LONGEST_WORD,
        depth: COMMAND_DEPTH,
        nodes: 1 << 12,
      };
      let Parsed::Item { value, .. } = Parser::new(bounds).parse(cmd.as_bytes()).unwrap() else {
        panic!("parse command");
      };
      let session = Session {
        base: "/",
        uuid: uuid_str,
        capabilities: ClientCapabilities::default(),
        authz: None,
        authentication: Authentication::Settled,
      };
      let mut oracle = Vec::new();
      match reads::answer(records.index(), &records, &session, &value, &mut oracle).unwrap() {
        Outcome::Answered => {}
        Outcome::Streaming(mut stream) => {
          let budget = Budget {
            room: 1 << 20,
            steps: usize::MAX,
            quantum: None,
          };
          while matches!(
            stream
              .resume(records.index(), &records, &session, &mut oracle, budget)
              .unwrap(),
            Progress::More
          ) {}
        }
        other => panic!("unexpected outcome: {other:?}"),
      }
      assert_eq!(
        fast, oracle,
        "quiet-log slice ({start}..={end}, limit={limit}) must match slates_svn::reads byte for byte"
      );
    }

    let before_hits = svn_log_cache_hits();
    let before_misses = svn_log_cache_misses();
    record_miss();
    record_hit();
    assert_eq!(svn_log_cache_misses(), before_misses + 1);
    assert_eq!(svn_log_cache_hits(), before_hits + 1);
  }
}
