//! A repository's index rendered as the files of a stock Mercurial 7.2 repository (stream clones part 1; §4.17.3
//! "Pull and clone"; `internals.revlogs` \[B\]; `revlog.py`, `store.py`, `phases.py`, `bookmarks.py` \[C\]): what
//! `stream_out` and a `stream2` part send (parts 2 and 3), and what stock `hg verify` reads back as a whole repository.
//!
//! **The shape.** `.hg/requires` names a store 7.2 makes by default without `share-safe`: `dotencode`, `fncache`,
//! `generaldelta`, `revlog-compression-zstd`, `revlogv1`, `sparserevlog` and `store`. Every log is a revlog version 1
//! with generaldelta, inline (its index file alone, each entry followed by its chunk) or split (an index file of 64-byte
//! entries and a data file) exactly where 7.2 keeps it so ([`crate::revlog_chunk::inline`]: any log but the changelog
//! whose chunks hold under 131,072 bytes is inline). A client lists in its fncache the files it was sent, so a split
//! log's data file is always sent, and an inline log's never exists (a split log missing its data file there fails `hg
//! verify`, hg-src's `mercurial/__init__.py`). Each revision is stored whole (its delta base itself, a full snapshot,
//! which `sparserevlog` allows), its chunk as 7.2's `revlog.compress` stores it with its default zstd engine
//! ([`crate::revlog_chunk::chunk`]: one zstd frame where shorter, the text itself where it begins with a NUL, else `u`
//! and the text; none for an empty text). Its entry holds the chunk's offset among the chunks, the revision's flags,
//! the chunk's and the text's lengths, the base, the link (a changeset's own number), the parents' numbers (-1 for
//! none) and the node, all big-endian, the first four bytes the header (version 1 with the generaldelta flag, and the
//! inline flag where inline; the changelog's with neither, as 7.2 writes a new one, each delta in it against the revision
//! before and its entry's base its chain's start). The file logs are named by the dotencode encoding ([`crate::store::encode_path`]) and
//! listed in `store/fncache`, each file it has, as 7.2's opener lists every data file it writes. `store/phaseroots` holds each phase root (`<phase> <node>`), `.hg/bookmarks` each bookmark (`<node>
//! <name>`), and `store/obsstore` the markers after their format's version byte, when there are any.
//!
//! **Bounded.** Every byte rendered is charged to the caller's admission first; a revision the index cannot give back
//! whole is refused by its log and number.
//!
//! **Compressed as stock's** (goal 93 perf, main's ruling of 2026-11-25): a stream clone sends the files as they are,
//! and at r400 of Mercurial's history slates' uncompressed, always split logs streamed 1.94x stock's bytes and 1.97x
//! its files (`crates/cli/bench/hg_stream_compare.sh`). Each chunk is compressed as the stream writes it, a count pass
//! and a send pass ([`Streaming`]), until the changeset store keeps each revision's chunk as 7.2 stores it from its
//! arrival (w-hg's piece (b)), which [`crate::revlog_chunk`] serves alike.

use core::hash::BuildHasher;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, VecDeque};

use slates_vcs::ContentStore;

use crate::import::record::{kept, write_text};
use crate::index::{EntryNumbers, HgIndex, Log, NONE, RenderedExact, SizedEntry};
use crate::node::CollisionAttack;
use crate::phases::PhaseHead;
use crate::read::to_u64;
use crate::revlog_chunk::{self, ChunkRefused, Pass};
use crate::store::{encode_dir, encode_path};
use crate::{Admission, NODE_LEN, Node, PastAdmission};

/// Format: the store's directory from the repository's root.
const STORE: &[u8] = b".hg/store/";
/// Format: a file log's store path's prefix.
const DATA: &[u8] = b"data/";
/// Format: the requirements a rendered store needs of a stream clone's client, as `streamreqs` lists them (7.2's
/// `streamed_requirements`: the store's formats among `.hg/requires`, sorted and joined by commas).
pub const STREAM_REQUIREMENTS: &[u8] =
  b"generaldelta,revlog-compression-zstd,revlogv1,sparserevlog";
/// Format: `.hg/requires`, sorted as 7.2 writes it.
const REQUIRES: &[u8] =
  b"dotencode\nfncache\ngeneraldelta\nrevlog-compression-zstd\nrevlogv1\nsparserevlog\nstore\n";
/// Format: the most bytes a count takes as decimal text (`u64::MAX`'s 20 digits).
const DECIMAL_BYTES: u64 = 20;
/// Format: the index header: revlog version 1 with generaldelta (`FLAG_GENERALDELTA`, bit 17), big-endian.
const HEADER: [u8; 4] = [0, 2, 0, 1];
/// Format: the index header of an inline log: [`HEADER`] with the inline flag (`FLAG_INLINE_DATA`, bit 16), its chunks
/// inside the index file. Module docs, "The shape".
const INLINE_HEADER: [u8; 4] = [0, 3, 0, 1];
/// Format: the changelog's index header: revlog version 1 with no flag, as 7.2 writes a new changelog (`changelog.py`
/// clears `FLAG_GENERALDELTA`, "changelogs don't benefit from generaldelta"; never inline, `may_inline=False`). Without
/// generaldelta a delta is against the revision before, and an entry's base names its delta chain's start.
const CHANGELOG_HEADER: [u8; 4] = [0, 0, 0, 1];
/// Format: a version 1 index entry's bytes: the node's field is 32 bytes, its last 12 zero.
const ENTRY_BYTES: usize = 64;
/// Format: the node field's padding after the node.
const NODE_PADDING: [u8; 12] = [0; 12];
/// Format: the bits of an index entry's first field the flags take, below the offset (`offset << 16 | flags`).
const FLAGS_BITS: u32 = 16;
/// Format: the obsstore's name in a refusal of a marker the index cannot give back.
const OBSSTORE: &[u8] = b"obsstore";
/// Format: a `stream2` file's source byte for the store (7.2's `_srcstore`).
const STORE_SOURCE: u8 = b's';
/// Format: a `stream2` file's source byte for `.hg/cache/` (7.2's `_srccache`).
const CACHE_SOURCE: u8 = b'c';
/// Format: the most bytes an unsigned varint of a `u64` takes (64 bits at seven a byte, rounded up).
const UVARINT_BYTES: u64 = 10;
/// Format: the bits of a varint's byte that carry the value.
const UVARINT_LOW: u64 = 0x7f;
/// Format: the bits a varint's byte carries.
const UVARINT_SHIFT: u32 = 7;
/// Format: the bit of a varint's byte that says another follows.
const UVARINT_MORE: u8 = 0x80;
/// Derived: pre-sizing heuristic for per-file stream path bytes anchored to Mercurial 7.2's
/// `store._maxstorepathlen` (120 bytes, the unhashed fncache/dotencode threshold; not a hard wire
/// upper bound since dotencoded or long paths may exceed it).
const STREAM_HINT_PATH_BYTES: u64 = 120;
/// Derived: worst-case `stream_out` (V1) head bytes (`0\n<files> <bytes>\n`): two decimal `u64`
/// counts plus four status/separator bytes (matching `Streaming::head`).
const STREAM_V1_HEAD_BYTES: u64 = DECIMAL_BYTES * 2 + 4;
/// Derived: per-file `stream_out` (V1) pre-sizing entry header heuristic (`<path>\0<decimal>\n`):
/// `STREAM_HINT_PATH_BYTES` + `DECIMAL_BYTES` + NUL + newline.
const STREAM_V1_ENTRY_ALLOWANCE: u64 = STREAM_HINT_PATH_BYTES + DECIMAL_BYTES + 2;
/// Derived: per-file `stream2` (V2) pre-sizing entry header heuristic
/// (`<source><uvarint><uvarint><path>`): 1 source byte + two `UVARINT_BYTES` varints +
/// `STREAM_HINT_PATH_BYTES`.
const STREAM_V2_ENTRY_ALLOWANCE: u64 = STREAM_HINT_PATH_BYTES + UVARINT_BYTES * 2 + 1;

/// One rendered file: its path from the repository's root, and its bytes.
pub type File = (Vec<u8>, Vec<u8>);

/// Why a rendering was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
  /// A revision the index could not give back whole: its log's path (empty for the changelog, `\0` for the manifest
  /// log) and its number.
  Unreadable {
    /// The log.
    log: Vec<u8>,
    /// The revision's number.
    rev: u32,
  },
  /// A file log's encoded name met a known SHA-1 collision attack.
  Path(CollisionAttack),
  /// A length past what a revlog's entry holds.
  TooLong,
  /// Past the caller's admission.
  Past(PastAdmission),
  /// A chunk could not be compressed ([`crate::revlog_chunk`]).
  Chunk(ChunkRefused),
  /// A revision's chunk length the index kept is not its chunk's, or is not kept (goal 93, cut 2): its log's path (as
  /// [`Refused::Unreadable`] names it) and its number. A stream refuses it rather than send bytes past what its head
  /// named; its head written, the stream is cut short there.
  StaleLength {
    /// The log.
    log: Vec<u8>,
    /// The revision's number.
    rev: u32,
  },
}

impl From<PastAdmission> for Refused {
  fn from(past: PastAdmission) -> Self {
    Refused::Past(past)
  }
}

impl From<ChunkRefused> for Refused {
  fn from(refused: ChunkRefused) -> Self {
    Refused::Chunk(refused)
  }
}

/// What the repository holds beside its logs: its bookmarks, each name and node, and its phase roots.
pub type Beside<'b> = (&'b [(&'b [u8], Node)], &'b [PhaseHead]);

/// Renders the repository `index` holds (module docs), every byte charged to `admission`.
pub fn render(
  index: &HgIndex,
  store: &ContentStore,
  (bookmarks, roots): Beside<'_>,
  admission: &mut Admission,
) -> Result<Vec<File>, Refused> {
  let mut files = vec![file(b".hg/requires", REQUIRES.to_vec(), admission)?];
  let mut fncache = Vec::new();
  for (store_path, bytes) in revlogs(index, store, admission)? {
    let named = if store_path.starts_with(DATA) {
      admission.charge(to_u64(store_path.len()).saturating_add(1))?;
      fncache.extend_from_slice(&encode_dir(&store_path));
      fncache.push(b'\n');
      encode_path(&store_path, true).map_err(Refused::Path)?
    } else {
      store_path
    };
    files.push(([STORE, named.as_slice()].concat(), bytes));
  }
  files.push((b".hg/store/fncache".to_vec(), fncache));
  let phases: Vec<(Vec<u8>, Node)> = roots
    .iter()
    .map(|root| (format!("{} ", root.phase.number()).into_bytes(), root.node))
    .collect();
  let phases = phases
    .iter()
    .map(|(prefix, node)| (prefix.as_slice(), node, &b""[..]));
  files.push(lines(b".hg/store/phaseroots", phases, admission)?);
  files.push(lines(
    b".hg/bookmarks",
    bookmarks.iter().map(|(name, node)| (&b""[..], node, *name)),
    admission,
  )?);
  if let Some(obsstore) = obsstore(index, store, admission)? {
    files.push((b".hg/store/obsstore".to_vec(), obsstore));
  }
  Ok(files)
}

/// Every log as a revlog, each file by its store path before encoding (`data/<path>.i`, `00manifest.d`), in the order
/// 7.2's `store.walk` lists them for a stream: the file logs by path, then the manifest log, then the changelog, each
/// index file before its data file, which only a split log has (stream clones part 2's `stream_out` sends them so).
pub fn revlogs(
  index: &HgIndex,
  store: &ContentStore,
  admission: &mut Admission,
) -> Result<Vec<File>, Refused> {
  let mut paths: Vec<&[u8]> = index.file_logs(store).collect();
  paths.sort_unstable();
  let mut logs: Vec<(Log<'_>, Vec<u8>)> = paths
    .into_iter()
    .map(|path| (Log::File(path), [DATA, path].concat()))
    .collect();
  logs.push((Log::Manifest, b"00manifest".to_vec()));
  logs.push((Log::Changelog, b"00changelog".to_vec()));
  let mut files = Vec::with_capacity(logs.len().saturating_mul(2));
  for (log, radix) in logs {
    let (index_file, data) = revlog(index, store, log, admission)?;
    files.push(([radix.as_slice(), b".i"].concat(), index_file));
    if let Some(data) = data {
      files.push(([radix.as_slice(), b".d"].concat(), data));
    }
  }
  Ok(files)
}

/// A file of `bytes` at `path`, charged.
fn file(path: &[u8], bytes: Vec<u8>, admission: &mut Admission) -> Result<File, Refused> {
  admission.charge(to_u64(bytes.len()))?;
  Ok((path.to_vec(), bytes))
}

/// A file of lines, each its prefix, a node in hexadecimal, then (when it has one) a space and its name.
fn lines<'l>(
  path: &[u8],
  each: impl Iterator<Item = (&'l [u8], &'l Node, &'l [u8])>,
  admission: &mut Admission,
) -> Result<File, Refused> {
  let mut out = Vec::new();
  for (prefix, node, name) in each {
    let line = [prefix.len(), NODE_LEN, NODE_LEN, name.len(), 2]
      .into_iter()
      .fold(0_usize, usize::saturating_add);
    admission.charge(to_u64(line))?;
    out.extend_from_slice(prefix);
    crate::pushkey::encode_hex(node, &mut out);
    if !name.is_empty() {
      out.push(b' ');
      out.extend_from_slice(name);
    }
    out.push(b'\n');
  }
  Ok((path.to_vec(), out))
}

/// Whether `log` may be inline (any but the changelog: 7.2's `changelog.py` opens it `may_inline=False`).
fn may_inline(log: Log<'_>) -> bool {
  log != Log::Changelog
}

/// Exact unsigned varint byte length matching [`put_uvarint`].
pub(crate) fn uvarint_len(mut value: u64) -> u64 {
  let mut len = 1_u64;
  value >>= UVARINT_SHIFT;
  while value > 0 {
    len = len.saturating_add(1);
    value >>= UVARINT_SHIFT;
  }
  len
}

/// Exact V2 `stream2` entry header byte length matching [`write_entry_head`]
/// (`1B source + uvarint(name.len()) + uvarint(size) + name.len()`), failing closed on overflow.
pub(crate) fn v2_entry_head_len(name: &[u8], size: u64) -> Option<u64> {
  let name_len = u64::try_from(name.len()).ok()?;
  1_u64
    .checked_add(uvarint_len(name_len))?
    .checked_add(uvarint_len(size))?
    .checked_add(name_len)
}

/// Exact V1 `stream_out` file header line length matching [`write_file_line`]
/// (`encode_dir(name).len() + 1B NUL + decimal(size).len() + 1B '\n'`), failing closed on overflow.
fn v1_file_head_len(name: &[u8], size: u64) -> Option<u64> {
  let encoded_len = u64::try_from(encode_dir(name).len()).ok()?;
  let size_len = u64::try_from(crate::decimal::Decimal::unsigned(size).as_bytes().len()).ok()?;
  // Format: 1-byte NUL separator + 1-byte `\n` line terminator.
  encoded_len.checked_add(size_len)?.checked_add(2)
}

/// Store path (before `encodedir`) of `log` with `suffix` (`b".i"` or `b".d"`).
fn log_store_path(log: Log<'_>, suffix: &[u8]) -> Vec<u8> {
  match log {
    Log::Changelog => [b"00changelog".as_slice(), suffix].concat(),
    Log::Manifest => [b"00manifest".as_slice(), suffix].concat(),
    Log::File(path) => [DATA, path, suffix].concat(),
  }
}

/// Exact stream totals for `log` holding `revisions` whose chunks hold `data` bytes: files, raw
/// file bytes, exact V1 `stream_out` header bytes, and exact V2 `stream2` entry header bytes,
/// failing closed (`None`) on `u64` overflow.
pub(crate) fn rendered_totals(
  log: Log<'_>,
  (revisions, data): (u32, u64),
) -> Option<RenderedExact> {
  let entries = u64::from(revisions).checked_mul(u64::try_from(ENTRY_BYTES).ok()?)?;
  let (i_bytes, d_bytes) = if revlog_chunk::inline(may_inline(log), data) {
    (entries.checked_add(data)?, 0)
  } else {
    (entries, data)
  };
  let mut totals = RenderedExact::default();
  for (suffix, size) in [(b".i".as_slice(), i_bytes), (b".d".as_slice(), d_bytes)] {
    if size == 0 {
      continue;
    }
    let name = log_store_path(log, suffix);
    totals.files = totals.files.checked_add(1)?;
    totals.bytes = totals.bytes.checked_add(size)?;
    totals.v1_head_bytes = totals
      .v1_head_bytes
      .checked_add(v1_file_head_len(&name, size)?)?;
    totals.v2_head_bytes = totals
      .v2_head_bytes
      .checked_add(v2_entry_head_len(&name, size)?)?;
  }
  Some(totals)
}

/// Exact V1 `stream_out` wire body byte length for `index` (`0\n<files> <bytes>\n` + all file
/// header lines + all raw file bytes when sized and streamable, or `None` on unsized/overflow so
/// HTTP falls back safely to chunked encoding).
pub(crate) fn exact_v1_wire_len(index: &HgIndex) -> Option<u64> {
  let exact = index.rendered_exact()?;
  let files_digits = u64::try_from(
    crate::decimal::Decimal::unsigned(exact.files)
      .as_bytes()
      .len(),
  )
  .ok()?;
  let bytes_digits = u64::try_from(
    crate::decimal::Decimal::unsigned(exact.bytes)
      .as_bytes()
      .len(),
  )
  .ok()?;
  // Format: `0\n` (2 bytes) + `<files>` + ` ` (1 byte) + `<bytes>` + `\n` (1 byte).
  4_u64
    .checked_add(files_digits)?
    .checked_add(bytes_digits)?
    .checked_add(exact.v1_head_bytes)?
    .checked_add(exact.bytes)
}

/// One log rendered as a revlog (module docs): its index file, and its data file where it is split.
fn revlog(
  index: &HgIndex,
  store: &ContentStore,
  log: Log<'_>,
  admission: &mut Admission,
) -> Result<(Vec<u8>, Option<Vec<u8>>), Refused> {
  let count = index.len(store, log);
  let (mut entries, mut data, mut ends) = (Vec::new(), Vec::new(), Vec::new());
  for rev in 0..count {
    let unreadable = || Refused::Unreadable {
      log: match log {
        Log::Changelog => Vec::new(),
        Log::Manifest => vec![0],
        Log::File(path) => path.to_vec(),
      },
      rev,
    };
    let (parents, link) = numbers(index, store, log, rev).ok_or_else(unreadable)?;
    let kept = kept(index, store, log, rev).ok_or_else(unreadable)?;
    let mut text = Vec::new();
    // A chunk is at most its text and one header byte ([`revlog_chunk::chunk`]).
    admission.charge(kept.len.saturating_add(to_u64(ENTRY_BYTES + 1)))?;
    if write_text(&mut text, store, &kept) != Some(kept.len) {
      return Err(unreadable());
    }
    let offset = to_u64(data.len());
    let chunk = revlog_chunk::chunk(&text, Pass::Send, &mut data)?;
    ends.push(data.len());
    let entry = Entry {
      offset,
      flags: kept.flags,
      chunk: usize::try_from(chunk).map_err(|_| Refused::TooLong)?,
      text: text.len(),
      base: rev,
      link,
      parents,
      node: kept.node,
    };
    entry.write(&mut entries)?;
  }
  let inline = revlog_chunk::inline(may_inline(log), to_u64(data.len()));
  put_header(&mut entries, 0, header_of(log, inline));
  if !inline {
    return Ok((entries, Some(data)));
  }
  // Inline: each entry, then its chunk.
  let mut joined = Vec::with_capacity(entries.len().saturating_add(data.len()));
  let mut begun = 0;
  for (entry, end) in entries.chunks(ENTRY_BYTES).zip(ends) {
    joined.extend_from_slice(entry);
    joined.extend_from_slice(data.get(begun..end).ok_or(Refused::TooLong)?);
    begun = end;
  }
  Ok((joined, None))
}

/// One log of the walk a stream makes (A-745): a file log by its path, the manifest log, then the changelog.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Walked {
  /// A file log.
  File(Vec<u8>),
  /// The manifest log.
  Manifest,
  /// The changelog.
  Changelog,
}

impl Walked {
  /// The walk's name of `log`.
  fn of(log: Log<'_>) -> Walked {
    match log {
      Log::File(path) => Walked::File(path.to_vec()),
      Log::Manifest => Walked::Manifest,
      Log::Changelog => Walked::Changelog,
    }
  }

  /// The index's name of the log.
  fn log(&self) -> Log<'_> {
    match self {
      Walked::File(path) => Log::File(path),
      Walked::Manifest => Log::Manifest,
      Walked::Changelog => Log::Changelog,
    }
  }

  /// Its name in the changeset store's `Texts` section: a file's path, `\0manifest`, `\0changelog` (w-hg's intake).
  fn stored_name(&self) -> Vec<u8> {
    match self {
      Walked::File(path) => path.clone(),
      Walked::Manifest => b"\0manifest".to_vec(),
      Walked::Changelog => b"\0changelog".to_vec(),
    }
  }

  /// Its store path with `suffix` before encoding (`data/<path><suffix>`, `00manifest<suffix>`, `00changelog<suffix>`).
  fn store_path(&self, suffix: &[u8]) -> Vec<u8> {
    match self {
      Walked::File(path) => {
        let mut out = Vec::with_capacity(
          DATA
            .len()
            .saturating_add(path.len())
            .saturating_add(suffix.len()),
        );
        out.extend_from_slice(DATA);
        out.extend_from_slice(path);
        out.extend_from_slice(suffix);
        out
      }
      Walked::Manifest => [b"00manifest".as_slice(), suffix].concat(),
      Walked::Changelog => [b"00changelog".as_slice(), suffix].concat(),
    }
  }
}

/// Where a streamed `stream_out` or `stream2` stands (A-745).
/// Kept `Copy` (the active log lives in [`Streaming::current`]) so advancing one revision never
/// clones a file path `Vec<u8>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
  /// Not begun, a stream's: the head's counts read from what the index kept as revisions landed (goal 93, cut 2;
  /// [`HgIndex::rendered`]), none kept serving no stream.
  Kept,
  /// Not begun, a recount's ([`Recount`]): the first log the count walks is found.
  Start,
  /// Counting a log's chunk lengths for [`Recount`]: the log in [`Streaming::current`] and its next revision.
  Counting(u32),
  /// The head: `0`, then the files' count and bytes; or `1`, no stream served (or `stream2`'s transition to sending).
  Head,
  /// A log's index file: its next revision, and its data file's bytes before it.
  Index(u32, u64),
  /// A log's data file: its next revision.
  Data(u32),
  /// Ended.
  Done,
}

/// The steps a stream took in one kind of stage, and the content store's reads during them ([`StageTally`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
  /// The steps.
  pub steps: u64,
  /// The content store's reads during them (`ContentStore::reads`).
  pub reads: u64,
}

/// A stream's steps and reads by the kind of stage they were taken in (goal 93, hg's whole-history gap; main
/// 01a20182's ruling of 2026-11-27 16:23): the count walk, a row a step, which sizes the answer's head; the index rows a
/// step; the data chunks; and the rest (the start, the head). A stream of R revisions took about R count steps and R
/// index steps (2.3 steps and 4.9 to 6.4 reads a revision on a local history of 300 to 600 changesets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageTally {
  /// The count walk's (`Stage::Counting`).
  pub count: Tally,
  /// The index rows' (`Stage::Index`).
  pub index: Tally,
  /// The data chunks' (`Stage::Data`).
  pub data: Tally,
  /// The start's and the head's.
  pub other: Tally,
  /// The gathering steps' rows and their time on the step's clock ([`StepCopy::clock`]): what the shard's
  /// [`RowCost`] learns from. Zero time where no clock was given.
  pub gathered: (u64, u64),
}

impl StageTally {
  /// Both tallies' steps and reads summed, stage by stage: an ended stream's kept beside a live one's.
  #[must_use]
  pub fn plus(self, other: StageTally) -> StageTally {
    let sum = |a: Tally, b: Tally| Tally {
      steps: a.steps.saturating_add(b.steps),
      reads: a.reads.saturating_add(b.reads),
    };
    StageTally {
      count: sum(self.count, other.count),
      index: sum(self.index, other.index),
      data: sum(self.data, other.data),
      other: sum(self.other, other.other),
      gathered: (
        self.gathered.0.saturating_add(other.gathered.0),
        self.gathered.1.saturating_add(other.gathered.1),
      ),
    }
  }

  /// One step of kind `kind` that read the content store `reads` times.
  fn add(&mut self, kind: StageKind, reads: u64) {
    let tally = match kind {
      StageKind::Count => &mut self.count,
      StageKind::Index => &mut self.index,
      StageKind::Data => &mut self.data,
      StageKind::Other => &mut self.other,
    };
    tally.steps = tally.steps.saturating_add(1);
    tally.reads = tally.reads.saturating_add(reads);
  }
}

/// The kind of a [`Stage`], as [`StageTally`] counts it.
#[derive(Clone, Copy)]
enum StageKind {
  /// `Stage::Counting`.
  Count,
  /// `Stage::Index`.
  Index,
  /// `Stage::Data`.
  Data,
  /// The rest.
  Other,
}

impl StageKind {
  /// `stage`'s kind.
  fn of(stage: Stage) -> StageKind {
    match stage {
      Stage::Counting(_) => StageKind::Count,
      Stage::Index(_, _) => StageKind::Index,
      Stage::Data(_) => StageKind::Data,
      Stage::Kept | Stage::Start | Stage::Head | Stage::Done => StageKind::Other,
    }
  }
}

/// Which places a stream's batch of stored bytes asks for ([`Streaming`]'s `chunk_at`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Places {
  /// Every place: the send pass, which writes each.
  All,
  /// Raw places alone: the count pass, which sizes a chunk place by its length.
  Raw,
}

/// A place in the changeset store (its `texts::Place`): a payload section by its identity, an offset into it and a
/// length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredPlace {
  /// The payload section's identity.
  pub payload: [u8; 32],
  /// The first byte in it.
  pub offset: u64,
  /// The bytes.
  pub len: u64,
  /// Whether they are a revlog chunk as stock stores it (`slates_store::texts::Form::Chunk`; goal 93, main's ruling
  /// (b)): a stream copies it as it lies, a fetch decodes it; else its delta or whole as it is.
  pub chunk: bool,
}

/// A revision as the changeset store keeps it (its `I` row: the version of a log by its node, as it landed): its full
/// text's identity (the revlog's text, its metadata block with it), the full text its edit is against (none for a
/// whole), and where that edit or whole lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredRevision {
  /// The full text's identity.
  pub text: [u8; 32],
  /// The full text the edit is against, a revision of the same log; none for a whole.
  pub base: Option<[u8; 32]>,
  /// The edit's or the whole's place.
  pub place: StoredPlace,
}

/// What a stream asks of the changeset store before its next step ([`Streaming::wants`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
  /// Logs' revisions by node, each log in its order and the logs in the walk's: a log as the store's `Texts` section
  /// names it (a file's path, `\0manifest`, `\0changelog`) and its revisions' nodes. As many logs as the room the last
  /// step was given holds, one at least, so a stream asks by its bytes and never once a log (r20 on hg-src: about 12,000
  /// asks, the serving shard idle half the stream).
  Rows {
    /// Each log's name and its revisions' nodes, in order.
    logs: Vec<(Vec<u8>, Vec<Node>)>,
  },
  /// These places' bytes, in order.
  Chunks {
    /// The places.
    places: Vec<StoredPlace>,
  },
  /// These full texts, each by its identity, made by the store from its chain (A-767 C1 step 1b: a pull's file revision
  /// whose stored base the client may lack, sent whole against the null base; a lookup's `.hgtags` at the served heads).
  /// The texts together hold at most `most` bytes: the store reads them a piece at a time and stops past it, answering
  /// [`StoreWants::texts_past`], so a hostile or huge text is never read whole.
  Texts {
    /// Each text's identity.
    texts: Vec<[u8; 32]>,
    /// The most bytes the texts together may hold: the asking step's room.
    most: u64,
  },
}

/// What answers a stream's wants at once (a whole answer, [`crate::serve::stream::stream_out`]; a test).
pub trait StoredSource {
  /// Each log's revisions named by its nodes, in order, the logs in order: none for one the store does not keep; none
  /// whole where it cannot answer.
  fn rows(&mut self, logs: &[(Vec<u8>, Vec<Node>)]) -> Option<Vec<Vec<Option<StoredRevision>>>>;
  /// Each place's bytes, in order; none where it cannot answer.
  fn chunks(&mut self, places: &[StoredPlace]) -> Option<Vec<Vec<u8>>>;
}

/// Flat contiguous batch of stored chunks returned for a [`Want::Chunks`] request: one backing
/// byte buffer plus `[start..end)` `u32` ranges, eliminating per-chunk `Vec<u8>` allocations
/// across store reads and shard emission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlatChunks {
  /// Contiguous chunk bytes in requested order.
  pub data: Vec<u8>,
  /// Per-chunk `[start..end)` offsets into `data`.
  pub ranges: Vec<core::ops::Range<u32>>,
}

impl FlatChunks {
  /// Number of chunks in this batch.
  pub fn len(&self) -> usize {
    self.ranges.len()
  }

  /// Whether this batch holds zero chunks.
  pub fn is_empty(&self) -> bool {
    self.ranges.is_empty()
  }

  /// Borrows chunk `index` without allocating, or `None` if out of bounds.
  pub fn get(&self, index: usize) -> Option<&[u8]> {
    let range = self.ranges.get(index)?;
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    self.data.get(start..end)
  }

  /// Packs owned `chunks` into one flat contiguous buffer; returns `None` if total length exceeds
  /// `u32::MAX`.
  pub fn from_vecs(chunks: Vec<Vec<u8>>) -> Option<Self> {
    let total = chunks
      .iter()
      .try_fold(0usize, |acc, chunk| acc.checked_add(chunk.len()))?;
    let _ = u32::try_from(total).ok()?;
    let mut data = Vec::with_capacity(total);
    let mut ranges = Vec::with_capacity(chunks.len());
    for chunk in chunks {
      let start = u32::try_from(data.len()).ok()?;
      data.extend_from_slice(&chunk);
      let end = u32::try_from(data.len()).ok()?;
      ranges.push(start..end);
    }
    Some(Self { data, ranges })
  }

  /// Converts this flat batch into individual `Vec<u8>` buffers (used by callers that only
  /// implement [`StoreWants::give_chunks`]).
  pub fn into_vecs(self) -> Vec<Vec<u8>> {
    self
      .ranges
      .iter()
      .map(|range| {
        let start = usize::try_from(range.start).unwrap_or(self.data.len());
        let end = usize::try_from(range.end).unwrap_or(self.data.len());
        self.data.get(start..end).unwrap_or_default().to_vec()
      })
      .collect()
  }
}

std::thread_local! {
  /// Non-vacuity counter: flat contiguous chunk batches delivered via [`StoreWants::give_chunks_flat`]
  /// on this thread.
  static FLAT_CHUNK_BATCHES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// Non-vacuity counter: stream revisions resolved directly from 29-byte (chunk) or 33-byte (raw)
  /// `HgIndex` `b'S'` rows without emitting `Want::Rows` or building `FirstBase` hash tables (LR-1).
  static SIZED_LOCATOR_HITS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Non-vacuity counter: total flat chunk batches delivered on this thread.
pub fn flat_chunk_batches() -> u64 {
  FLAT_CHUNK_BATCHES.with(core::cell::Cell::get)
}

/// Non-vacuity counter: total revisions resolved directly via `HgIndex` sized locators (skipping
/// `Want::Rows`) on this thread.
pub fn sized_locator_hits() -> u64 {
  SIZED_LOCATOR_HITS.with(core::cell::Cell::get)
}

/// Records `count` revisions resolved directly via `HgIndex` sized locators on this thread.
pub(crate) fn record_sized_locator_hits(count: u64) {
  if count > 0 {
    SIZED_LOCATOR_HITS.with(|hits| hits.set(hits.get().saturating_add(count)));
  }
}

/// Non-vacuity counter: total sequential `rbc-revs-v2` changelog range scans executed on this
/// thread (`stream_cache::emit_rbc_batch`).
pub fn rbc_sequential_scans() -> u64 {
  crate::stream_cache::rbc_sequential_scans()
}

/// Records one flat contiguous chunk batch delivered on this thread.
pub(crate) fn record_flat_chunk_batch() {
  FLAT_CHUNK_BATCHES.with(|count| count.set(count.get().saturating_add(1)));
}

/// An answer that may ask the changeset store before its next step (a stream's, [`Streaming`]): what an edge answers
/// between steps, over its own channel to the store, so one helper serves every edge.
pub trait StoreWants {
  /// What the next step needs, if anything.
  fn wants(&self) -> Option<&Want>;
  /// The rows a [`Want::Rows`] asked for, a log's in turn.
  fn give_rows(&mut self, rows: Vec<Vec<Option<StoredRevision>>>);
  /// The chunks a [`Want::Chunks`] asked for.
  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>);
  /// The chunks a [`Want::Chunks`] asked for in a flat contiguous [`FlatChunks`] buffer, avoiding
  /// per-chunk `Vec<u8>` allocations. Default converts into `Vec<Vec<u8>>` for compatibility.
  fn give_chunks_flat(&mut self, chunks: FlatChunks) {
    self.give_chunks(chunks.into_vecs());
  }
  /// The texts a [`Want::Texts`] asked for, in order; an answer that never asks for texts (a stream's) takes none.
  fn give_texts(&mut self, _texts: Vec<Vec<u8>>) {}
  /// The texts a [`Want::Texts`] asked for hold more than its `most` bytes: the store stopped reading them there, and
  /// the asker refuses its answer as past its room. An answer that never asks for texts (a stream's) is told none.
  fn texts_past(&mut self) {}
  /// Whether the asker is reading `.hgtags` for a name's lookup (`crate::serve::lookup::TagsRead`): what the daemon
  /// counts its asks by.
  fn reads_tags(&self) -> bool {
    false
  }
  /// Whether the asker is a push's intake reading a file delta's base (`crate::push::intake::Stepped::Store`): what the
  /// daemon counts its asks by.
  fn reads_bases(&self) -> bool {
    false
  }
  /// Whether the asker's next want reads a changeset's or a manifest's text whole, its window let go once landed (goal
  /// 93, C1 (1) P5; a fetch's `crate::serve::getbundle` `LogTexts`): a text it reads to send or diff, never a revision it
  /// sends whole, so the daemon counts it apart. Read before the want is answered.
  fn reads_logs(&self) -> bool {
    false
  }
}

impl StoreWants for Streaming {
  fn wants(&self) -> Option<&Want> {
    Streaming::wants(self)
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<StoredRevision>>>) {
    Streaming::give_rows(self, rows);
  }

  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    Streaming::give_chunks(self, chunks);
  }

  fn give_chunks_flat(&mut self, chunks: FlatChunks) {
    Streaming::give_chunks_flat(self, chunks);
  }
}

/// A source that keeps no revision: a stream asked of it is not served (`1\n`). What a whole answer, which cannot wait
/// for the changeset store, is given (`crate::serve::session`): the edges stream a step at a time and ask the store.
#[derive(Clone, Copy, Debug, Default)]
pub struct NotKept;

impl StoredSource for NotKept {
  fn rows(&mut self, logs: &[(Vec<u8>, Vec<Node>)]) -> Option<Vec<Vec<Option<StoredRevision>>>> {
    Some(
      logs
        .iter()
        .map(|(_, nodes)| vec![None; nodes.len()])
        .collect(),
    )
  }

  fn chunks(&mut self, _places: &[StoredPlace]) -> Option<Vec<Vec<u8>>> {
    None
  }
}

/// Answers `streaming`'s want from `source`, at once; whether it had one. A source that cannot answer is refused.
pub fn answer_want(
  streaming: &mut impl StoreWants,
  source: &mut (impl StoredSource + ?Sized),
) -> Result<bool, Refused> {
  let Some(want) = streaming.wants().cloned() else {
    return Ok(false);
  };
  match want {
    Want::Rows { logs } => {
      let rows = source.rows(&logs).ok_or(Refused::TooLong)?;
      streaming.give_rows(rows);
    }
    Want::Chunks { places } => {
      let chunks = source.chunks(&places).ok_or(Refused::TooLong)?;
      streaming.give_chunks(chunks);
    }
    // A stream sends each revision as the store keeps it, never a text made whole.
    Want::Texts { .. } => return Err(Refused::TooLong),
  }
  Ok(true)
}

/// Derived: open-addressed hash table capacity multiplier (load factor <= 0.5 per Knuth TAOCP
/// Vol. 3 §6.4, bounding average linear probes <= 1.5 and guaranteeing at least one empty slot).
const FIRST_BASE_LOAD_FACTOR: usize = 2;

/// Flat open-addressed delta-base lookup table keyed by a per-table random `RandomState`
/// (SipHash-1-3, Aumasson & Bernstein INDOCRYPT'12) so an attacker with push rights cannot craft
/// colliding BLAKE3 content-id low bits to trigger O(n²) probing, allocated only for logs that
/// contain at least one delta revision (`row.base.is_some()`).
#[derive(Debug)]
enum FirstBase {
  /// No revision in this log carries a delta base.
  None,
  /// Power-of-two flat probe table mapping full-text BLAKE3 id to its first revision (`NONE` = empty).
  Table {
    hasher: RandomState,
    entries: Vec<([u8; 32], u32)>,
  },
}

/// Maps a 32-byte BLAKE3 content id to its starting slot in a power-of-two table of size `mask + 1`
/// using the table's per-render keyed `RandomState`.
fn first_base_slot(hasher: &RandomState, key: &[u8; 32], mask: usize) -> usize {
  let digest = hasher.hash_one(key);
  usize::try_from(digest & u64::try_from(mask).unwrap_or(u64::MAX)).unwrap_or(0)
}

/// Inserts `(key, rev)` into open-addressed `table` only if `key` is not already present.
fn insert_first_base(hasher: &RandomState, table: &mut [([u8; 32], u32)], key: [u8; 32], rev: u32) {
  let Some(mask) = table.len().checked_sub(1) else {
    return;
  };
  let mut slot = first_base_slot(hasher, &key, mask);
  for _ in 0..table.len() {
    let Some(entry) = table.get_mut(slot) else {
      return;
    };
    if entry.1 == NONE {
      *entry = (key, rev);
      return;
    }
    if entry.0 == key {
      return;
    }
    slot = slot.wrapping_add(1) & mask;
  }
}

impl FirstBase {
  /// Looks up the first revision holding `base` text identity, returning `(rev, probes)`.
  fn lookup_with_probes(&self, base: &[u8; 32]) -> Option<(u32, usize)> {
    let Self::Table { hasher, entries } = self else {
      return None;
    };
    let mask = entries.len().checked_sub(1)?;
    let mut slot = first_base_slot(hasher, base, mask);
    for probes in 1..=entries.len() {
      let (key, rev) = entries.get(slot)?;
      if *rev == NONE {
        return None;
      }
      if key == base {
        return Some((*rev, probes));
      }
      slot = slot.wrapping_add(1) & mask;
    }
    None
  }

  /// Looks up the first revision holding `base` text identity.
  fn get(&self, base: &[u8; 32]) -> Option<u32> {
    self.lookup_with_probes(base).map(|(rev, _)| rev)
  }
}

/// Direct stored payload location and resolved delta base read from an `HgIndex` 29-byte (chunk)
/// or 33-byte (raw) `b'S'` row without querying `Store` `I` rows or building `FirstBase` (LR-1).
#[derive(Clone, Copy, Debug)]
struct DirectRev {
  /// Where the revision's stored slice lies in the changeset store.
  place: StoredPlace,
  /// Revision number in the same log whose text is this delta's base, or [`NONE`] for whole.
  base_rev: u32,
}

/// Per-revision storage metadata held for a [`StoredLog`]: either resolved directly from `HgIndex`
/// 29-byte (chunk) or 33-byte (raw) `b'S'` rows (zero `Want::Rows`, zero `FirstBase`) or fetched
/// via legacy `Want::Rows`.
#[derive(Debug)]
enum LogRevisions {
  /// Direct `HgIndex` `b'S'`-row locators.
  Direct(Vec<DirectRev>),
  /// Legacy `Store` `I`-row lookup via `Want::Rows` + keyed `FirstBase`.
  Fetched {
    revisions: Vec<StoredRevision>,
    first: FirstBase,
  },
}

impl LogRevisions {
  fn len(&self) -> usize {
    match self {
      Self::Direct(revs) => revs.len(),
      Self::Fetched { revisions, .. } => revisions.len(),
    }
  }

  fn place(&self, idx: usize) -> Option<StoredPlace> {
    match self {
      Self::Direct(revs) => revs.get(idx).map(|rev| rev.place),
      Self::Fetched { revisions, .. } => revisions.get(idx).map(|row| row.place),
    }
  }

  /// Resolves `(is_based, entry_base, place)` for `rev` of `log` with changelog `chain_base`.
  fn resolve_entry_base(
    &self,
    log: Log<'_>,
    rev: u32,
    chain_base: u32,
  ) -> Option<(bool, u32, StoredPlace)> {
    let idx = usize::try_from(rev).ok()?;
    let (base_rev, place) = match self {
      Self::Direct(revs) => {
        let row = revs.get(idx)?;
        let base_rev = (row.base_rev != NONE).then_some(row.base_rev);
        (base_rev, row.place)
      }
      Self::Fetched { revisions, first } => {
        let row = revisions.get(idx)?;
        let base_rev = match row.base {
          None => None,
          Some(base_id) => Some(first.get(&base_id)?),
        };
        (base_rev, row.place)
      }
    };
    let (based, entry_base) = match base_rev {
      None => (false, rev),
      Some(base) if base < rev => match log {
        // No generaldelta ([`CHANGELOG_HEADER`]): against the revision before, naming chain start.
        Log::Changelog if Some(base) == rev.checked_sub(1) => (true, chain_base),
        Log::Changelog => return None,
        _ => (true, base),
      },
      Some(_) => return None,
    };
    Some((based, entry_base, place))
  }

  /// Fast validation for inline log coalescing without building a throwaway [`Entry`].
  fn inline_rev_base_ok(&self, rev: u32) -> Option<u32> {
    let idx = usize::try_from(rev).ok()?;
    match self {
      Self::Direct(revs) => {
        let row = revs.get(idx)?;
        if !row.place.chunk {
          return None;
        }
        if row.base_rev == NONE {
          Some(rev)
        } else {
          (row.base_rev < rev).then_some(row.base_rev)
        }
      }
      Self::Fetched { revisions, first } => {
        let row = revisions.get(idx)?;
        if !row.place.chunk {
          return None;
        }
        match row.base {
          None => Some(rev),
          Some(base_id) => first.get(&base_id).filter(|base| *base < rev),
        }
      }
    }
  }
}

/// The store's rows of a log the walk holds: its number among the logs given (which tags its chunks), each revision's
/// stored form, its index entries, its kept chunk lengths, and the log after it.
#[derive(Debug)]
struct StoredLog {
  seq: u64,
  log: Walked,
  revisions: LogRevisions,
  /// Each revision's index entry as the gathering read it, one range walk of the log ([`HgIndex::numbers_from`]): what
  /// its index row is written from, with no search of the index a row.
  numbers: Vec<EntryNumbers>,
  /// Each revision's chunk length as the index kept it where the revision landed ([`HgIndex::spans_from`], read beside
  /// its numbers): what its entry names and its chunk is held to. Fewer than its revisions where the index kept fewer.
  spans: Vec<u32>,
  /// Their sum: the data file's size, or the chunks' share of an inline index file.
  data: u64,
  /// The log the walk writes after it, found as the gathering walked: none after the last.
  next: Option<Walked>,
}

/// Backing storage for one [`ChunkBatch`] in [`Streaming`]: either one flat contiguous buffer
/// ([`FlatChunks`], zero per-chunk allocations) or individual `Vec<u8>`s from legacy callers.
#[derive(Debug)]
enum ChunkStorage {
  Flat(FlatChunks),
  Vecs(Vec<Vec<u8>>),
}

impl Default for ChunkStorage {
  fn default() -> Self {
    Self::Flat(FlatChunks::default())
  }
}

/// Cursor over a batch of stored chunks delivered to [`Streaming`], borrowing slices directly
/// without per-chunk allocation or moves during emission.
#[derive(Debug, Default)]
struct ChunkBatch {
  tags: Vec<(u64, u32)>,
  storage: ChunkStorage,
  next: usize,
}

impl ChunkBatch {
  fn from_flat(mut tags: Vec<(u64, u32)>, flat: FlatChunks) -> Self {
    let kept = tags.len().min(flat.len());
    tags.truncate(kept);
    Self {
      tags,
      storage: ChunkStorage::Flat(flat),
      next: 0,
    }
  }

  fn from_vecs(mut tags: Vec<(u64, u32)>, mut vecs: Vec<Vec<u8>>) -> Self {
    let kept = tags.len().min(vecs.len());
    tags.truncate(kept);
    vecs.truncate(kept);
    Self {
      tags,
      storage: ChunkStorage::Vecs(vecs),
      next: 0,
    }
  }

  fn clear(&mut self) {
    self.tags.clear();
    self.storage = ChunkStorage::default();
    self.next = 0;
  }

  fn remaining(&self) -> usize {
    self.tags.len().saturating_sub(self.next)
  }

  fn is_empty(&self) -> bool {
    self.remaining() == 0
  }

  fn matches_front(&self, seq: u64, rev: u32) -> bool {
    self.tags.get(self.next) == Some(&(seq, rev))
  }

  fn peek_at(&self, offset: usize) -> Option<(u64, u32, &[u8])> {
    let idx = self.next.checked_add(offset)?;
    let &(seq, rev) = self.tags.get(idx)?;
    let bytes = match &self.storage {
      ChunkStorage::Flat(flat) => flat.get(idx)?,
      ChunkStorage::Vecs(vecs) => vecs.get(idx)?.as_slice(),
    };
    Some((seq, rev, bytes))
  }

  fn front_bytes(&self) -> Option<&[u8]> {
    self.peek_at(0).map(|(_, _, bytes)| bytes)
  }

  fn advance(&mut self) {
    if self.next < self.tags.len() {
      self.next = self.next.saturating_add(1);
    }
    if self.next >= self.tags.len() {
      self.clear();
    }
  }

  fn last_tag(&self) -> Option<(u64, u32)> {
    (!self.is_empty())
      .then(|| self.tags.last().copied())
      .flatten()
  }
}

/// `stream_out`'s answer made a step at a time (A-745; §4.17.1 "A fetch's answer"), each revision sent as the changeset
/// store keeps it (goal 93 perf; main's ruling of 2026-11-21 00:30): its stored edit against its stored base, read in
/// place, or its whole where the store keeps one, never a text made whole (a stream of Mercurial's history was 4.3 GiB of
/// whole texts where `hg serve` copies an 84 MB store), each chunk stored as 7.2 stores it ([`crate::revlog_chunk`]). The
/// answer names its files' count and bytes first, read from what the index kept as revisions landed (goal 93, cut 2;
/// [`HgIndex::rendered`]), with no count walk before the head; then each log in [`revlogs`]' order is written, its
/// index file's entries a run a step (each entry's base the revision of the log that first holds its base's text), each
/// followed by its chunk where the log is inline, then a split log's data file's chunks, a run a step, each compressed
/// where raw and held to the length the index kept (refused [`Refused::StaleLength`] if a chunk differs rather than
/// sending bytes past what the head named). A repository not yet sized, or a log whose revision the store does not keep,
/// serves no stream: the answer is `1\n`, 7.2's "operation forbidden by server", and the client clones. What the walk
/// holds: its place, two counts, a batch of logs' rows and a batch of chunks, each as much as the room the last step
/// was given holds (one log, one chunk at least); a chunk batch runs on into the logs held after the one being written,
/// so the store is asked by the stream's bytes, never once a log. The store's rows and chunks are asked for by
/// [`Streaming::wants`] and given back before the next step ([`Streaming::give_rows`], [`Streaming::give_chunks`]).
#[derive(Debug)]
pub struct Streaming {
  /// Where it stands.
  stage: Stage,
  /// The log currently walked in `Stage::Counting`, `Stage::Index`, or `Stage::Data`.
  current: Option<Walked>,
  /// The files counted, and their bytes.
  counted: (u64, u64),
  /// What it asks of the store before its next step.
  want: Option<Want>,
  /// The logs the asked rows are for, in order.
  wanted_logs: Vec<Walked>,
  /// The index entries of each of those logs, as the gathering read them, in order.
  wanted_numbers: Vec<Vec<EntryNumbers>>,
  /// The kept chunk lengths of each of those logs, and the log after each, in order.
  wanted_spans: Vec<(Vec<u32>, Option<Walked>)>,
  /// The rows of the logs held, the one being walked first.
  held: VecDeque<StoredLog>,
  /// The number the next log given takes.
  next_seq: u64,
  /// The log number and revision each asked chunk is for, in order.
  wanted_chunks: Vec<(u64, u32)>,
  /// A batch of chunks given, each with its log's number and its revision.
  chunks: ChunkBatch,
  /// Whether a revision the store does not keep was met: no stream is served.
  not_served: bool,
  /// The room the last step was given, which sizes the next batch of chunks.
  room_hint: u64,
  /// The rows' ask being gathered, a step's copy budget a step ([`Streaming::rows_held`]).
  gathering: Option<Gathering>,
  /// How each file it sends is framed: `stream_out`'s, or a `stream2` part's.
  framing: Framing,
  /// The logs the count sized and [`Recount::keep_counted`] has not kept yet, in the walk's order.
  sized: VecDeque<SizedLog>,
  /// The chunk lengths of the log the count is sizing, so far.
  sizing: Vec<u32>,
  /// The steps taken in each stage since the last [`Streaming::take_tally`], and the content store's reads during them.
  tally: StageTally,
  /// What one step may move ([`Streaming::set_step_copy`]); none for a stream its caller does not size, which gathers
  /// [`rows_a_step`] rows a step as before.
  step_copy: Option<StepCopy>,
  /// Each gathering step's rows, reads, the tables its walks met and how it ended, for the tests' rule
  /// (`a_streams_gathering_spends_each_step_and_reads_a_table_once`).
  #[cfg(test)]
  gather_trace: Vec<GatherTraced>,
  /// The base the last entry written names: for the changelog, its delta chain's start ([`CHANGELOG_HEADER`]).
  chain_base: u32,
  /// Memoized `b'P'` payload-table lookups (`payload_idx -> PayloadId`), bounded by distinct
  /// landed segments in this repository (~tens of entries).
  payload_cache: BTreeMap<u32, crate::index::PayloadId>,
  /// Optional cooperative shard yield predicate (`others_waiting`) and hard turn ceiling
  /// (`step_ceiling_ns`) so [`gather_walk`] keeps its open LSM range iterators alive across
  /// slices while uncontended instead of tearing down and re-opening every run per slice, while
  /// still yielding within one slice when another task waits (R9).
  cooperative_yield: Option<(fn() -> bool, u64)>,
  /// Optional byte cap for each [`Want::Chunks`] and [`Streaming::peek_next_chunks`] batch so
  /// 1-deep `ChunkPrefetch` pipelines store reads with shard emission and TCP writes instead of
  /// blocking on one monolithic whole-repository fetch.
  chunk_batch_cap: Option<u64>,
}

/// A log the count walk sized, for the index to keep ([`Recount::keep_counted`]): each revision's chunk length.
#[derive(Debug)]
struct SizedLog {
  /// The log.
  log: Walked,
  /// Each revision's chunk length, in order.
  chunks: Vec<u32>,
}

/// How a stream frames the files it sends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Framing {
  /// `stream_out`'s (7.2's `generatev1`): a head of `0` and the counts, then each file's line, its store path through
  /// `encodedir`, a NUL, its size and a line end, before its bytes.
  #[default]
  V1,
  /// A `stream2` part's payload (7.2's `generatev2` and `_emit2`): no head, since the part's parameters carry the counts;
  /// each file its source (`s`, the store), its name's length and its size as unsigned varints, and its store path
  /// before encoding (the client's store opener encodes it and lists it in its fncache), before its bytes.
  V2,
}

/// Where a stream's count stands ([`Streaming::counted`]): what a `stream2` part's parameters name before its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counted {
  /// Still counting.
  Counting,
  /// A revision the store does not keep was met: no stream is served.
  Unserved,
  /// Counted: the files it sends and their bytes.
  Served {
    /// The files.
    files: u64,
    /// Their bytes.
    bytes: u64,
  },
}

/// One completed log gathered directly from `HgIndex` 29-byte (chunk) or 33-byte (raw) `b'S'`
/// rows (zero `Want::Rows`).
#[derive(Debug)]
struct GatheredDirect {
  log: Walked,
  revisions: Vec<DirectRev>,
  numbers: Vec<EntryNumbers>,
  spans: Vec<u32>,
  next: Option<Walked>,
}

/// Explicit mode of the current [`Gathering`] batch: either every completed log resolved directly
/// from `HgIndex` 29-byte (chunk) or 33-byte (raw) `b'S'` rows or it collects `(path, nodes)` for
/// legacy `Want::Rows`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GatherMode {
  /// No log has completed yet.
  Undecided,
  /// Every completed log resolved directly from `HgIndex` `b'S'`-row locators.
  Direct,
  /// One or more logs require `Want::Rows`.
  Legacy,
}

/// A [`Want::Rows`] (or direct `HgIndex` locator batch) being gathered: completed logs, the log
/// being walked, its index entries, its kept chunk lengths, and its byte charge.
#[derive(Debug)]
struct Gathering {
  /// Whether this batch resolves directly from `HgIndex` or emits legacy `Want::Rows`.
  mode: GatherMode,
  /// Whether direct `HgIndex` resolution is permitted for this gathering (false during `Recount`).
  allow_direct: bool,
  /// Completed direct logs ready to push straight into `Streaming::held`.
  direct_logs: Vec<GatheredDirect>,
  /// Each legacy log gathered: its name and its revisions' nodes, in order.
  logs: Vec<(Vec<u8>, Vec<Node>)>,
  /// Those legacy logs as the walk names them.
  wanted: Vec<Walked>,
  /// Each of those legacy logs' index entries, in order.
  numbers: Vec<Vec<EntryNumbers>>,
  /// Each of those legacy logs' kept chunk lengths and the log after it, in order.
  spans: Vec<(Vec<u32>, Option<Walked>)>,
  /// What their rows will take.
  bytes: u64,
  /// The log being gathered, its next revision, and its legacy nodes so far (populated only when
  /// `!at_direct_ok`).
  at: (Walked, u32, Vec<Node>),
  /// Direct revision locators for the log being gathered while `at_direct_ok` holds.
  at_direct: Vec<DirectRev>,
  /// Whether every revision seen so far in `at` resolved via a 29-byte (chunk) or 33-byte (raw)
  /// `S` row locator.
  at_direct_ok: bool,
  /// The index entries of the log being gathered, so far.
  at_numbers: Vec<EntryNumbers>,
  /// The kept chunk lengths of the log being gathered, so far.
  at_spans: Vec<u32>,
  /// Cached immutable log number (`NUMBER_ROW`) of `at.0` once resolved, avoiding repeated
  /// `Index::get` lookups when a long log's gathering resumes across steps.
  at_log_number: Option<u32>,
  /// What the log being gathered's rows take so far, of [`Gathering::bytes`]: given back where it is left for the next
  /// ask (the room full).
  at_bytes: u64,
}

impl Gathering {
  /// A gathering from `log`'s first revision.
  fn at(log: Walked, allow_direct: bool) -> Gathering {
    Gathering {
      mode: GatherMode::Undecided,
      allow_direct,
      direct_logs: Vec::new(),
      logs: Vec::new(),
      wanted: Vec::new(),
      numbers: Vec::new(),
      spans: Vec::new(),
      bytes: 0,
      at: (log, 0, Vec::new()),
      at_direct: Vec::new(),
      at_direct_ok: allow_direct,
      at_numbers: Vec::new(),
      at_spans: Vec::new(),
      at_log_number: None,
      at_bytes: 0,
    }
  }

  /// Whether at least one full log has already completed in this batch.
  fn has_completed(&self) -> bool {
    !self.logs.is_empty() || !self.direct_logs.is_empty()
  }

  /// Demotes the currently open log from direct to legacy `Want::Rows` mode, backfilling its
  /// already-walked nodes from `at_numbers`.
  fn demote_at_to_legacy(&mut self) {
    if !self.at_direct_ok {
      return;
    }
    self.at_direct_ok = false;
    self.at_direct.clear();
    self.at.2.reserve(self.at_numbers.len());
    for numbers in &self.at_numbers {
      self.at.2.push(numbers.node);
    }
  }

  /// The log being gathered, gathered whole: `next` the log after it, which is gathered next where there is one.
  fn log_ended(&mut self, next: Option<Walked>) {
    let (log, _, nodes) = core::mem::replace(&mut self.at, (Walked::Changelog, 0, Vec::new()));
    let numbers = core::mem::take(&mut self.at_numbers);
    let spans = core::mem::take(&mut self.at_spans);
    let direct = core::mem::take(&mut self.at_direct);
    if self.at_direct_ok && direct.len() == numbers.len() {
      self.mode = GatherMode::Direct;
      self.direct_logs.push(GatheredDirect {
        log,
        revisions: direct,
        numbers,
        spans,
        next: next.clone(),
      });
    } else {
      self.mode = GatherMode::Legacy;
      let legacy_nodes = if nodes.len() == numbers.len() {
        nodes
      } else {
        numbers.iter().map(|entry| entry.node).collect()
      };
      self.logs.push((log.stored_name(), legacy_nodes));
      self.wanted.push(log);
      self.numbers.push(numbers);
      self.spans.push((spans, next.clone()));
    }
    self.at_direct_ok = self.allow_direct && self.mode != GatherMode::Legacy;
    self.at_log_number = None;
    self.at_bytes = 0;
    if let Some(next) = next {
      self.at = (next, 0, Vec::new());
    }
  }

  /// Whether one more row of `row_bytes` would take the gathering past `room` with a log gathered before the one being
  /// gathered (the first is gathered whole whatever its size, as one log's rows at least make an ask).
  fn past_room(&self, (room, row_bytes): (u64, u64)) -> bool {
    self.has_completed() && self.bytes.saturating_add(row_bytes) > room
  }

  /// The log being gathered left for the next ask, its rows given back.
  fn left_for_next(&mut self) {
    self.bytes = self.bytes.saturating_sub(self.at_bytes);
    self.at_bytes = 0;
    self.at.1 = 0;
    self.at.2.clear();
    self.at_direct.clear();
    self.at_direct_ok = self.allow_direct && self.mode != GatherMode::Legacy;
    self.at_numbers.clear();
    self.at_spans.clear();
  }

  /// One row of the log being gathered taken: its numbers, its kept chunk length, and optional
  /// direct locator, `row_bytes` its cost.
  fn take(
    &mut self,
    (numbers, span, direct): (EntryNumbers, Option<u32>, Option<DirectRev>),
    row_bytes: u64,
  ) {
    if self.at_direct_ok {
      if let Some(direct) = direct {
        self.at_direct.push(direct);
      } else {
        self.demote_at_to_legacy();
        self.at.2.push(numbers.node);
      }
    } else {
      self.at.2.push(numbers.node);
    }
    self.at_numbers.push(numbers);
    self.at_spans.extend(span);
    self.at.1 = self.at.1.saturating_add(1);
    self.bytes = self.bytes.saturating_add(row_bytes);
    self.at_bytes = self.at_bytes.saturating_add(row_bytes);
  }
}

/// How a gathering's step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GatherEnd {
  /// Its budget spent: the gathering goes on at the next step.
  Budget,
  /// The room full: the logs gathered are asked for, the one being gathered left for the next ask.
  Room,
  /// Every log gathered: they are asked for.
  Logs,
}

/// One gathering step as the tests' rule reads it: its rows and reads, the most reads its walks could make (one a
/// table they met, `Index::tables_meeting`), how it ended, and what it was held to.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct GatherTraced {
  /// The rows walked.
  pub(crate) rows: u64,
  /// The content store's reads.
  pub(crate) reads: u64,
  /// The tables its walks met.
  pub(crate) tables: u64,
  /// How it ended.
  pub(crate) ended: GatherEnd,
}

/// Planned batch of stored chunk places and their corresponding `(log_seq, rev)` tags.
struct ChunkPlacesBatch {
  places: Vec<StoredPlace>,
  tags: Vec<(u64, u32)>,
}

/// What a gathering's step has walked and what it is held to ([`Streaming::rows_held`]).
struct GatherStep {
  /// What it may move; none for a stream its caller does not size ([`rows_a_step`] rows).
  copy: Option<StepCopy>,
  /// The rows it may walk with no copy budget.
  rows_most: u64,
  /// The content store's reads when it began.
  reads_at: u64,
  /// The content store's reads at the start of the active slice checkpoint.
  slice_reads_at: u64,
  /// The rows walked across the entire step.
  rows: u64,
  /// The rows walked since the last slice checkpoint.
  slice_rows: u64,
  /// Nanoseconds spent advancing rows (excluding initial table opens already charged by `reads`).
  row_ns: u64,
  /// What a row costs ([`row_charge`]).
  row_bytes: u64,
  /// Timestamp when this step began (when `copy.clock` is set), bounding uncontended walks to
  /// `cooperative_yield`'s ceiling.
  began_ns: Option<u64>,
  /// Optional `(others_waiting, ceiling_ns)` cooperative continuation gate.
  cooperative_yield: Option<(fn() -> bool, u64)>,
  /// The tables its walks met, for the tests' rule.
  #[cfg(test)]
  tables: u64,
}

impl GatherStep {
  /// A step beginning now over `store`.
  fn begin(
    store: &ContentStore,
    copy: Option<StepCopy>,
    cooperative_yield: Option<(fn() -> bool, u64)>,
  ) -> GatherStep {
    let reads = store.reads();
    let began_ns = copy.and_then(|copy| copy.clock).map(|now| now());
    GatherStep {
      copy,
      rows_most: rows_a_step(store),
      reads_at: reads,
      slice_reads_at: reads,
      rows: 0,
      slice_rows: 0,
      row_ns: 0,
      row_bytes: row_charge(),
      began_ns,
      cooperative_yield,
      #[cfg(test)]
      tables: 0,
    }
  }

  /// Whether the active slice has reached its byte/row budget.
  fn slice_spent(&self, store: &ContentStore) -> bool {
    self.slice_rows > 0
      && match self.copy {
        Some(copy) => {
          let reads = store.reads().saturating_sub(self.slice_reads_at);
          gather_spent(store, copy, (self.slice_rows.saturating_add(1), reads)) > copy.bytes
        }
        None => self.slice_rows >= self.rows_most,
      }
  }

  /// Whether this step must stop now: yields at the first slice budget when no cooperative gate or
  /// clock is configured (fail-closed), when another task waits on the shard (`others_waiting()`),
  /// or when the hard turn ceiling (`ceiling_ns`) elapses; otherwise keeps the open range
  /// iterators alive and starts a fresh slice checkpoint so uncontended walks never thrash
  /// `ContentStore` opens.
  fn spent(&mut self, store: &ContentStore) -> bool {
    if !self.slice_spent(store) {
      return false;
    }
    let Some((others_waiting, ceiling_ns)) = self.cooperative_yield else {
      return true;
    };
    if ceiling_ns == 0 || others_waiting() {
      return true;
    }
    let (Some(began), Some(now)) = (self.began_ns, self.copy.and_then(|copy| copy.clock)) else {
      return true;
    };
    if now().saturating_sub(began) >= ceiling_ns {
      return true;
    }
    self.slice_rows = 0;
    self.slice_reads_at = store.reads();
    false
  }
}

impl Default for Streaming {
  fn default() -> Self {
    Streaming {
      stage: Stage::Kept,
      current: None,
      counted: (0, 0),
      want: None,
      wanted_logs: Vec::new(),
      wanted_numbers: Vec::new(),
      wanted_spans: Vec::new(),
      held: VecDeque::new(),
      next_seq: 0,
      wanted_chunks: Vec::new(),
      chunks: ChunkBatch::default(),
      not_served: false,
      room_hint: 0,
      gathering: None,
      framing: Framing::V1,
      sized: VecDeque::new(),
      sizing: Vec::new(),
      chain_base: 0,
      payload_cache: BTreeMap::new(),
      cooperative_yield: None,
      chunk_batch_cap: None,
      tally: StageTally::default(),
      step_copy: None,
      #[cfg(test)]
      gather_trace: Vec::new(),
    }
  }
}

impl Streaming {
  /// A stream framed as a `stream2` part's payload ([`Framing::V2`]): its steps count first and write nothing until
  /// [`Streaming::counted`] answers, then send each file.
  pub fn v2() -> Self {
    Streaming {
      framing: Framing::V2,
      ..Streaming::default()
    }
  }

  /// Where its count stands: counting until every log is counted; then the files and bytes it sends, or unserved.
  pub fn counted(&self) -> Counted {
    match self.stage {
      Stage::Kept | Stage::Start | Stage::Counting(_) => Counted::Counting,
      _ if self.not_served => Counted::Unserved,
      _ => Counted::Served {
        files: self.counted.0,
        bytes: self.counted.1,
      },
    }
  }

  /// Estimated total framed bytes once counting completes (`Counted::Served`), adding the derived
  /// per-file entry header allowance for `self.framing` so `BulkRecorder::reserve_hint` avoids a
  /// 2x reallocation copy right before cold stream-clone completion.
  pub fn stream_byte_hint(&self) -> Option<u64> {
    let Counted::Served { files, bytes } = self.counted() else {
      return None;
    };
    Some(bytes.saturating_add(stream_framing_allowance(self.framing, files)))
  }

  /// What the next step needs of the changeset store, if anything: given back by [`Streaming::give_rows`] or
  /// [`Streaming::give_chunks`] before the next step.
  pub fn wants(&self) -> Option<&Want> {
    self.want.as_ref()
  }

  /// Whether the stream paused before writing: waiting on a store want or yielding at its gathering slice budget.
  pub(crate) fn paused(&self) -> bool {
    self.want.is_some() || self.gathering.is_some()
  }

  /// The rows a [`Want::Rows`] asked for, a log's in turn, each in order: a revision the store does not keep ends the
  /// stream unserved, and so does a log the answer leaves out.
  pub fn give_rows(&mut self, rows: Vec<Vec<Option<StoredRevision>>>) {
    self.want = None;
    let wanted = core::mem::take(&mut self.wanted_logs);
    let mut numbers = core::mem::take(&mut self.wanted_numbers).into_iter();
    let mut spans = core::mem::take(&mut self.wanted_spans).into_iter();
    if rows.len() != wanted.len() {
      self.not_served = true;
    }
    for (log, rows) in wanted.into_iter().zip(rows) {
      let numbers = numbers.next().unwrap_or_default();
      let (spans, next) = spans.next().unwrap_or_default();
      let data = spans
        .iter()
        .map(|length| u64::from(*length))
        .fold(0_u64, u64::saturating_add);
      let mut revisions = Vec::with_capacity(rows.len());
      let mut any_based = false;
      for row in rows {
        match row {
          Some(row) => {
            any_based |= row.base.is_some();
            revisions.push(row);
          }
          None => self.not_served = true,
        }
      }
      let first = build_first_base(&revisions, any_based);
      self.held.push_back(StoredLog {
        seq: self.next_seq,
        log,
        revisions: LogRevisions::Fetched { revisions, first },
        numbers,
        spans,
        data,
        next,
      });
      self.next_seq = self.next_seq.saturating_add(1);
    }
  }

  /// Installs directly resolved `HgIndex` locator logs into `self.held` with zero `Want::Rows`
  /// round-trip and counts them in [`sized_locator_hits`].
  fn install_direct_logs(&mut self, direct_logs: Vec<GatheredDirect>) {
    let mut hits = 0_u64;
    for item in direct_logs {
      hits = hits.saturating_add(to_u64(item.revisions.len()));
      let data = item
        .spans
        .iter()
        .map(|length| u64::from(*length))
        .fold(0_u64, u64::saturating_add);
      self.held.push_back(StoredLog {
        seq: self.next_seq,
        log: item.log,
        revisions: LogRevisions::Direct(item.revisions),
        numbers: item.numbers,
        spans: item.spans,
        data,
        next: item.next,
      });
      self.next_seq = self.next_seq.saturating_add(1);
    }
    record_sized_locator_hits(hits);
  }

  /// The chunks a [`Want::Chunks`] asked for, in order.
  pub fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    if let Some(Want::Chunks { .. }) = self.want.take() {
      let tags = core::mem::take(&mut self.wanted_chunks);
      self.chunks = ChunkBatch::from_vecs(tags, chunks);
    }
  }

  /// The chunks a [`Want::Chunks`] asked for in a flat contiguous [`FlatChunks`] buffer, avoiding
  /// per-chunk `Vec<u8>` allocations.
  pub fn give_chunks_flat(&mut self, chunks: FlatChunks) {
    if let Some(Want::Chunks { .. }) = self.want.take() {
      record_flat_chunk_batch();
      let tags = core::mem::take(&mut self.wanted_chunks);
      self.chunks = ChunkBatch::from_flat(tags, chunks);
    }
  }

  /// Peeks the next contiguous batch of chunk places that will be needed after the currently
  /// buffered chunk batch is consumed (or across upcoming inline and split logs in `self.held`),
  /// bounded to `room.min(u32::MAX)` bytes, without mutating stream state (LR-4).
  pub fn peek_next_chunks(&self, room: u64) -> Option<Vec<StoredPlace>> {
    if self.want.is_some() || self.stage == Stage::Done || self.held.is_empty() {
      return None;
    }
    let (start_seq, start_rev, places_asked) = self.peek_next_start()?;
    let hint = if self.room_hint > 0 {
      self.room_hint.min(room)
    } else {
      room
    };
    let cap = self.effective_chunk_cap(hint);
    let batch = self
      .collect_chunk_places((start_seq, start_rev), places_asked, cap)
      .ok()?;
    (!batch.places.is_empty()).then_some(batch.places)
  }

  /// Resolves the `(seq, rev, places)` cursor where the next prefetched chunk batch starts.
  fn peek_next_start(&self) -> Option<(u64, u32, Places)> {
    if let Some((last_seq, last_rev)) = self.chunks.last_tag() {
      let asked = if matches!(self.stage, Stage::Counting(_)) {
        Places::Raw
      } else {
        Places::All
      };
      return Some((last_seq, last_rev.checked_add(1)?, asked));
    }
    let current = self.current.as_ref()?;
    let held = self.held.iter().find(|held| held.log == *current)?;
    match self.stage {
      Stage::Index(rev, _) => {
        let start_rev = if revlog_chunk::inline(may_inline(held.log.log()), held.data) {
          rev
        } else {
          0
        };
        Some((held.seq, start_rev, Places::All))
      }
      Stage::Data(rev) => Some((held.seq, rev, Places::All)),
      _ => None,
    }
  }

  /// Configures cooperative gathering continuation and pipelined chunk-batch sizing for live
  /// async shard turns: keeps open range iterators alive while uncontended (`!others_waiting()`)
  /// up to `ceiling_ns` (yielding at the first slice whenever another task waits, preserving R9),
  /// and bounds each [`Want::Chunks`] / [`Streaming::peek_next_chunks`] batch to `chunk_batch_cap`
  /// so store verification overlaps with shard emission and TCP writes.
  pub fn set_stream_pacing(
    &mut self,
    cooperative_yield: Option<(fn() -> bool, u64)>,
    chunk_batch_cap: Option<u64>,
  ) {
    self.cooperative_yield = cooperative_yield;
    self.chunk_batch_cap = chunk_batch_cap.filter(|cap| *cap > 0);
  }

  /// Effective byte cap for a chunk batch within `room`, bounded by `self.chunk_batch_cap` when
  /// configured and `u32::MAX`.
  fn effective_chunk_cap(&self, room: u64) -> u64 {
    let base = match self.chunk_batch_cap {
      Some(cap) => room.min(cap),
      None => room,
    };
    base.min(u64::from(u32::MAX))
  }

  /// Whether the stream is currently emitting split-log data chunks (`Stage::Data`).
  pub(crate) fn in_data(&self) -> bool {
    matches!(self.stage, Stage::Data(_))
  }

  /// Appends the answer's next part to `out`, what a step holds charged to `admission`: whether more follow. A step
  /// that needs the store's rows or chunks writes nothing and says what it wants ([`Streaming::wants`]). A refused step
  /// leaves the walk where it was.
  pub fn step(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refused> {
    self.step_bounded(index, store, admission, (admission.left(), u64::MAX), out)
  }

  /// Like [`Streaming::step`], sizing any store-want batches (`Want::Rows` / `Want::Chunks`) to
  /// `room_hint` while capping multi-item emission on this slice to `byte_cap` (in addition to
  /// `StepCopy::bytes`, still allowing a single indivisible item on an empty slice to guarantee
  /// forward progress).
  pub(crate) fn step_bounded(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    admission: &mut Admission,
    (room_hint, byte_cap): (u64, u64),
    out: &mut Vec<u8>,
  ) -> Result<bool, Refused> {
    if self.want.is_some() {
      return Ok(true);
    }
    if self.stage == Stage::Done {
      return Ok(false);
    }
    self.room_hint = room_hint;
    let stage = self.stage;
    let kind = StageKind::of(stage);
    let reads = store.reads();
    let advanced = self.advance(stage, index, store, byte_cap, admission, out);
    self.tally.add(kind, store.reads().saturating_sub(reads));
    self.stage = advanced?;
    Ok(self.stage != Stage::Done)
  }

  /// The stage after `stage`, its step's bytes appended to `out` ([`Streaming::step`]).
  fn advance(
    &mut self,
    stage: Stage,
    index: &HgIndex,
    store: &ContentStore,
    byte_cap: u64,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Stage, Refused> {
    Ok(match stage {
      Stage::Kept => self.head_from_kept(index),
      Stage::Start => {
        self.current = first_log(index, store);
        if self.current.is_some() {
          Stage::Counting(0)
        } else {
          Stage::Head
        }
      }
      Stage::Counting(rev) => self.count(index, store, rev)?,
      Stage::Head => self.head(index, store, admission, out)?,
      Stage::Index(rev, offset) => {
        self.index_entry(index, store, (rev, offset), byte_cap, admission, out)?
      }
      Stage::Data(rev) => self.data_chunk(rev, byte_cap, admission, out)?,
      Stage::Done => Stage::Done,
    })
  }

  /// The head's counts from what the index kept as revisions landed (goal 93, cut 2; [`HgIndex::rendered`]), so no walk
  /// comes before the head; none kept (a revision not sized, or one no stream can send as it is kept) serves none.
  fn head_from_kept(&mut self, index: &HgIndex) -> Stage {
    match index.rendered() {
      Some(rendered) => self.counted = (rendered.files, rendered.bytes),
      None => self.not_served = true,
    }
    Stage::Head
  }

  /// Sizes each step by what it may move, `copy` (a caller's copy budget: the daemon's `copy_slice_bytes`, the machine's
  /// measured memcpy rate over the copy share of its step quantum, as `getbundle::Store::text_bytes_a_step` names it,
  /// and the machine's cache line): a step's walk of the index stops once its reads and its rows reach it, or the room
  /// does, whichever first ([`gather_spent`]); a split log's data a run of chunks within it.
  pub fn set_step_copy(&mut self, copy: StepCopy) {
    self.step_copy = Some(copy);
  }

  /// Active step copy budget in bytes, if configured via [`Streaming::set_step_copy`].
  pub(crate) fn step_copy_bytes(&self) -> Option<u64> {
    self.step_copy.map(|copy| copy.bytes)
  }

  /// Each gathering step since the last take ([`GatherTraced`]), for the tests' rule.
  #[cfg(test)]
  pub(crate) fn take_gather_trace(&mut self) -> Vec<GatherTraced> {
    core::mem::take(&mut self.gather_trace)
  }

  /// The steps taken in each stage since the last take, and the content store's reads during them, given back and
  /// zeroed: what a server counts a turn at a time (the stream's counters by stage).
  pub fn take_tally(&mut self) -> StageTally {
    core::mem::take(&mut self.tally)
  }

  /// Whether the rows of `log` are held; gathers directly from `HgIndex` 29-byte (chunk) or
  /// 33-byte (raw) `b'S'` rows when
  /// available (returning `Ok(true)` immediately with zero `Want::Rows`) or emits `Want::Rows` for
  /// unsized / legacy 12-byte logs.
  fn rows_held(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    log: &Walked,
  ) -> Result<bool, Refused> {
    if self.gathering.is_none() {
      while let Some(front) = self.held.front() {
        if front.log == *log {
          return Ok(true);
        }
        self.held.pop_front();
      }
      let allow_direct = !matches!(self.stage, Stage::Counting(_));
      self.gathering = Some(Gathering::at(log.clone(), allow_direct));
    }
    let mut step = GatherStep::begin(store, self.step_copy, self.cooperative_yield);
    let room = self.room_hint;
    let ended = match self.gathering.as_mut() {
      Some(gathering) => gather(
        gathering,
        (index, store, &mut self.payload_cache),
        (&mut step, room),
      )?,
      None => GatherEnd::Logs,
    };
    let reads = store.reads().saturating_sub(step.reads_at);
    observe_gather_step(&mut self.tally.gathered, &step, reads);
    #[cfg(test)]
    self.gather_trace.push(GatherTraced {
      rows: step.rows,
      reads,
      tables: step.tables,
      ended,
    });
    if ended != GatherEnd::Budget
      && let Some(gathering) = self.gathering.take()
    {
      if gathering.mode == GatherMode::Direct {
        self.install_direct_logs(gathering.direct_logs);
        return Ok(self.held.front().is_some_and(|front| front.log == *log));
      }
      self.want = Some(Want::Rows {
        logs: gathering.logs,
      });
      self.wanted_logs = gathering.wanted;
      self.wanted_numbers = gathering.numbers;
      self.wanted_spans = gathering.spans;
    }
    Ok(false)
  }

  /// One step of the count ([`Recount`]), once the log's rows are held: its next revision's chunk sized compressed (its
  /// stored bytes asked for a batch at a time); past its last, the log's lengths held for the index to keep, then the
  /// next log, or the end (the head stage, which a recount never takes).
  fn count(&mut self, index: &HgIndex, store: &ContentStore, rev: u32) -> Result<Stage, Refused> {
    let log = self.current.take().ok_or(Refused::TooLong)?;
    match self.count_log(index, store, &log, rev) {
      Ok(CountOutcome::Stay(next_rev)) => {
        self.current = Some(log);
        Ok(Stage::Counting(next_rev))
      }
      Ok(CountOutcome::Finish(chunks)) => {
        // The next log as the gathering's walk found it, with no search.
        let next = self.held.front().and_then(|held| held.next.clone());
        self.sized.push_back(SizedLog { log, chunks });
        self.current = next;
        Ok(if self.current.is_some() {
          Stage::Counting(0)
        } else {
          Stage::Head
        })
      }
      Ok(CountOutcome::Head) => Ok(Stage::Head),
      Err(err) => {
        self.current = Some(log);
        Err(err)
      }
    }
  }

  /// Counts one step of `log` at `rev`, leaving `self.current` management to [`Streaming::count`].
  fn count_log(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    log: &Walked,
    rev: u32,
  ) -> Result<CountOutcome, Refused> {
    if !self.rows_held(index, store, log)? {
      return Ok(CountOutcome::Stay(rev));
    }
    if self.not_served {
      return Ok(CountOutcome::Head);
    }
    let (seq, count) = self.front_log()?;
    if rev < count {
      return self.size_revision(seq, rev);
    }
    if *log == Walked::Changelog && !self.held.front().is_some_and(changelog_servable) {
      self.not_served = true;
      return Ok(CountOutcome::Head);
    }
    Ok(CountOutcome::Finish(core::mem::take(&mut self.sizing)))
  }

  /// Sizes revision `rev` of held log `seq`: chunk places by length directly, raw places by compressing their bytes.
  fn size_revision(&mut self, seq: u64, rev: u32) -> Result<CountOutcome, Refused> {
    // A chunk place is sized by its length, never read: only a raw place is read, to be sized as 7.2 compresses it.
    let length = match self.chunk_place_len(seq, rev) {
      Some(len) => len,
      None => {
        if !self.ensure_chunk(seq, rev, Places::Raw)? {
          return Ok(CountOutcome::Stay(rev));
        }
        let plain = self.chunks.front_bytes().ok_or(Refused::TooLong)?;
        let len = revlog_chunk::chunk_len(plain, Pass::Count)?;
        self.chunks.advance();
        len
      }
    };
    if rev == 0 {
      self.sizing.clear();
    }
    self
      .sizing
      .push(u32::try_from(length).map_err(|_| Refused::TooLong)?);
    Ok(CountOutcome::Stay(rev.saturating_add(1)))
  }

  /// Whether revision `rev` of the log numbered `seq` has its place held as a revlog chunk (goal 93, main's ruling (b)):
  /// sent as it lies, sized by its length, never compressed again.
  fn chunk_place(&self, seq: u64, rev: u32) -> bool {
    self.chunk_place_len(seq, rev).is_some()
  }

  /// The length of revision `rev`'s place in the log numbered `seq` where it is held as a revlog chunk: its chunk's
  /// length, which the count pass takes without reading it. None for a raw place.
  fn chunk_place_len(&self, seq: u64, rev: u32) -> Option<u64> {
    let stored = self
      .held
      .front()
      .filter(|held| held.seq == seq)
      .or_else(|| self.held.iter().find(|held| held.seq == seq))?;
    stored
      .revisions
      .place(usize::try_from(rev).ok()?)
      .filter(|place| place.chunk)
      .map(|place| place.len)
  }

  /// Revision `rev`'s chunk of the log numbered `seq` written to `out` from `plain`, its place's bytes: as they lie where
  /// they are a chunk already ([`Streaming::chunk_place`]); else made into one by 7.2's rule (a place kept before the
  /// ruling, or one a store keeps raw). Its length.
  fn stored_into(
    &self,
    (seq, rev): (u64, u32),
    plain: &[u8],
    out: &mut Vec<u8>,
  ) -> Result<u64, Refused> {
    if self.chunk_place(seq, rev) {
      out.extend_from_slice(plain);
      revlog_chunk::count_kept(to_u64(plain.len()));
      return Ok(to_u64(plain.len()));
    }
    Ok(revlog_chunk::chunk(plain, Pass::Send, out)?)
  }

  /// The number and revision count of the log whose rows are held first.
  fn front_log(&self) -> Result<(u64, u32), Refused> {
    let stored = self.held.front().ok_or(Refused::TooLong)?;
    let count = u32::try_from(stored.revisions.len()).map_err(|_| Refused::TooLong)?;
    Ok((stored.seq, count))
  }

  /// Slot in `self.held` of the first log at or after `seq`, O(1) when `seq` is the front log.
  fn held_start(&self, seq: u64) -> usize {
    if self.held.front().is_some_and(|held| held.seq == seq) {
      return 0;
    }
    self
      .held
      .iter()
      .position(|held| held.seq >= seq)
      .unwrap_or(self.held.len())
  }

  /// Collects a batch of stored places starting at `(seq, rev)` across held logs, bounded by
  /// `room_cap.min(u32::MAX)` bytes (always admitting at least one place).
  fn collect_chunk_places(
    &self,
    (seq, rev): (u64, u32),
    places_asked: Places,
    room_cap: u64,
  ) -> Result<ChunkPlacesBatch, Refused> {
    let cap = room_cap.min(u64::from(u32::MAX));
    let start = self.held_start(seq);
    let (mut places, mut tags, mut bytes) = (Vec::new(), Vec::new(), 0_u64);
    'logs: for held in self.held.iter().skip(start) {
      let from = if held.seq == seq { rev } else { 0 };
      let from_idx = usize::try_from(from).map_err(|_| Refused::TooLong)?;
      for idx in from_idx..held.revisions.len() {
        let Some(place) = held.revisions.place(idx) else {
          break;
        };
        if places_asked != Places::All && place.chunk {
          continue;
        }
        let at = u32::try_from(idx).map_err(|_| Refused::TooLong)?;
        if !places.is_empty() && bytes.saturating_add(place.len) > cap {
          break 'logs;
        }
        bytes = bytes.saturating_add(place.len);
        places.push(place);
        tags.push((held.seq, at));
      }
    }
    Ok(ChunkPlacesBatch { places, tags })
  }

  /// Ensures revision `rev`'s stored bytes in log `seq` sit at the front of `self.chunks`; when
  /// missing, clears stale chunks, issues a [`Want::Chunks`] batch bounded by
  /// `room_hint.min(u32::MAX)`, and returns `Ok(false)`.
  fn ensure_chunk(&mut self, seq: u64, rev: u32, places_asked: Places) -> Result<bool, Refused> {
    if self.chunks.matches_front(seq, rev) {
      return Ok(true);
    }
    self.chunks.clear();
    let cap = self.effective_chunk_cap(self.room_hint);
    let batch = self.collect_chunk_places((seq, rev), places_asked, cap)?;
    self.want = Some(Want::Chunks {
      places: batch.places,
    });
    self.wanted_chunks = batch.tags;
    Ok(false)
  }

  /// Writes the front chunk of `self.chunks` for `(seq, rev)` directly into `out` without
  /// allocating and advances `self.chunks`.
  fn write_front_chunk(
    &mut self,
    (seq, rev): (u64, u32),
    out: &mut Vec<u8>,
  ) -> Result<u64, Refused> {
    let plain = self.chunks.front_bytes().ok_or(Refused::TooLong)?;
    let wrote = self.stored_into((seq, rev), plain, out)?;
    self.chunks.advance();
    Ok(wrote)
  }

  /// The answer's head: in V1, `0` and the counts, or `1` where a revision the store does not keep
  /// was met; in V2, the bundle2 caller writes the `stream2` part header once [`Streaming::counted`]
  /// answers, so this advances directly to the first log.
  fn head(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Stage, Refused> {
    self.chunks.clear();
    if self.framing == Framing::V2 {
      // A `stream2` part's counts are its parameters, written by its caller once [`Streaming::counted`] answers.
      if self.not_served {
        return Ok(Stage::Done);
      }
      self.current = first_log(index, store);
      return Ok(if self.current.is_some() {
        Stage::Index(0, 0)
      } else {
        Stage::Done
      });
    }
    if self.not_served {
      // Format: 7.2's "operation forbidden by server", two bytes.
      admission.charge(2)?;
      out.extend_from_slice(b"1\n");
      return Ok(Stage::Done);
    }
    // Format: `0\n`, then the two counts, a space between and a newline after: two decimals and four bytes.
    admission.charge(DECIMAL_BYTES.saturating_mul(2).saturating_add(4))?;
    out.extend_from_slice(b"0\n");
    out.extend_from_slice(crate::decimal::Decimal::unsigned(self.counted.0).as_bytes());
    out.push(b' ');
    out.extend_from_slice(crate::decimal::Decimal::unsigned(self.counted.1).as_bytes());
    out.push(b'\n');
    self.current = first_log(index, store);
    Ok(if self.current.is_some() {
      Stage::Index(0, 0)
    } else {
      Stage::Done
    })
  }

  /// The index file's next entries, a run a step (its line first, at its first), each followed by its chunk where the
  /// log is inline; or the index file's end ([`Streaming::index_end`]). A run is the log's rows in order, written from the
  /// entries its gathering read in one range walk ([`StoredLog::numbers`]), at most a content window's worth of them
  /// ([`rows_a_step`]), and ends early
  /// at the log's last row, at an inline chunk the store must be asked for, or at a row the step's room does not hold
  /// after the first (whose refusal is the step's, as before). Before (goal 93, hg's whole-history gap; main 01a20182's
  /// ruling of 2026-11-27 16:23), a row a step and two searches of the index a row: 1,249 steps and 5,369 reads for
  /// 1,200 revisions.
  fn index_entry(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    (rev, offset): (u32, u64),
    byte_cap: u64,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Stage, Refused> {
    let room_before = admission.left();
    let byte_budget = self
      .step_copy
      .map_or(u64::MAX, |copy| copy.bytes)
      .min(byte_cap);
    let mut rows_left = rows_a_step(store);
    let (mut rev, mut offset) = (rev, offset);
    loop {
      let log = self.current.take().ok_or(Refused::TooLong)?;
      let spent = room_before.saturating_sub(admission.left());
      let budget_left = byte_budget.saturating_sub(spent);
      match self.index_entry_log(
        (index, store),
        &log,
        (rev, offset),
        (rows_left, budget_left),
        admission,
        out,
      ) {
        Ok(IndexOutcome::Stay(stage)) => {
          self.current = Some(log);
          return Ok(stage);
        }
        Ok(IndexOutcome::NextLog { next, emitted }) => {
          rows_left = rows_left.saturating_sub(emitted.max(1));
          self.current = next;
          let Some(next_log) = self.current.as_ref() else {
            return Ok(Stage::Done);
          };
          let spent = room_before.saturating_sub(admission.left());
          if !self.can_coalesce_inline_log(next_log, (spent, byte_budget, rows_left), admission) {
            return Ok(Stage::Index(0, 0));
          }
          rev = 0;
          offset = 0;
        }
        Err(err) => {
          self.current = Some(log);
          return Err(err);
        }
      }
    }
  }

  /// Whether `next_log` is an already-held inline log whose entire index+chunk payload is buffered,
  /// pre-validated, and fits within the remaining `StepCopy` / safe byte budget, row budget, and
  /// admission room without triggering store wants or mid-step refusals.
  fn can_coalesce_inline_log(
    &self,
    next_log: &Walked,
    (spent, byte_budget, rows_left): (u64, u64, u64),
    admission: &Admission,
  ) -> bool {
    if rows_left == 0 || spent >= byte_budget {
      return false;
    }
    let Some(held) = self.held.front().filter(|held| held.log == *next_log) else {
      return false;
    };
    let count = to_u64(held.revisions.len());
    if count == 0 || count > rows_left {
      return false;
    }
    let Ok((true, data, _)) = self.sized_at(next_log, 0) else {
      return false;
    };
    let name = next_log.store_path(b".i");
    let head_bound = file_head_bound(self.framing, &name);
    let payload = count
      .saturating_mul(to_u64(ENTRY_BYTES))
      .saturating_add(data)
      .saturating_add(head_bound);
    if spent.saturating_add(payload) > byte_budget || admission.left() < payload {
      return false;
    }
    self.inline_log_ready(next_log, held)
  }

  /// Verifies that every revision `0..count` of held inline `log` has its stored chunk already
  /// buffered at the front of `self.chunks`, matches its kept span length, and encodes cleanly via
  /// [`Streaming::entry_of`] and [`Entry::fits`].
  fn inline_log_ready(&self, log: &Walked, held: &StoredLog) -> bool {
    let count = held.revisions.len();
    if held.numbers.len() != count || held.spans.len() != count || self.chunks.remaining() < count {
      return false;
    }
    let mut offset = 0_u64;
    for idx in 0..count {
      let Some(len) = self.inline_rev_ready(log, held, (idx, offset)) else {
        return false;
      };
      offset = offset.saturating_add(len);
    }
    offset == held.data
  }

  /// Validates one revision `idx` at `offset` of held inline `log` without building a throwaway
  /// [`Entry`] (checking rev/chunk alignment, base validity, and revlog v1 integer field widths);
  /// returns its span length on success.
  fn inline_rev_ready(
    &self,
    _log: &Walked,
    held: &StoredLog,
    (idx, offset): (usize, u64),
  ) -> Option<u64> {
    let rev = u32::try_from(idx).ok()?;
    let numbers = held.numbers.get(idx).copied()?;
    let span = u64::from(*held.spans.get(idx)?);
    let (at_seq, at_rev, bytes) = self.chunks.peek_at(idx)?;
    if numbers.rev != rev || (at_seq, at_rev) != (held.seq, rev) || to_u64(bytes.len()) != span {
      return None;
    }
    let base = held.revisions.inline_rev_base_ok(rev)?;
    entry_fields_fit(offset, span, numbers, base).then_some(span)
  }

  /// Emits a run of entries for `log`'s index file, leaving `self.current` restoration to [`Streaming::index_entry`].
  fn index_entry_log(
    &mut self,
    (index, store): (&HgIndex, &ContentStore),
    log: &Walked,
    (rev, offset): (u32, u64),
    (row_limit, byte_budget): (u64, u64),
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<IndexOutcome, Refused> {
    if !self.rows_held(index, store, log)? {
      return Ok(IndexOutcome::Stay(Stage::Index(rev, offset)));
    }
    let (_, count) = self.front_log()?;
    if rev >= count {
      let (inline, data, _) = self.sized_at(log, rev)?;
      return self.index_end((log, inline, data), 0, admission, out);
    }
    let room_before = admission.left();
    let before_rev = rev;
    let (mut rev, mut offset) = (rev, offset);
    for written in 0..row_limit.max(1) {
      if rev >= count {
        break;
      }
      let numbers = self
        .held
        .front()
        .and_then(|held| held.numbers.get(usize::try_from(rev).ok()?).copied())
        .ok_or_else(|| Refused::Unreadable {
          log: unreadable_name(log),
          rev,
        })?;
      let spent = room_before.saturating_sub(admission.left());
      let budget_left = byte_budget.saturating_sub(spent);
      match self.index_row(
        (log, rev, offset),
        numbers,
        (written == 0, budget_left),
        admission,
        out,
      )? {
        Some(length) => {
          rev = rev.saturating_add(1);
          offset = offset.saturating_add(length);
        }
        None => break,
      }
    }
    if rev >= count {
      let (inline, data, _) = self.sized_at(log, rev)?;
      if inline {
        let emitted = u64::from(rev.saturating_sub(before_rev));
        return self.index_end((log, inline, data), emitted, admission, out);
      }
    }
    Ok(IndexOutcome::Stay(Stage::Index(rev, offset)))
  }

  /// Computes the optional file header (at `rev == 0`), row charge, and atomic total charge for
  /// [`Streaming::index_row`].
  fn index_row_charge(
    &self,
    log: &Walked,
    (rev, count): (u32, u32),
    (inline, data, length): (bool, u64, u64),
  ) -> (Option<(Vec<u8>, u64)>, u64, u64) {
    let charge = to_u64(ENTRY_BYTES).saturating_add(if inline { length } else { 0 });
    if rev != 0 {
      return (None, charge, charge);
    }
    let name = log.store_path(b".i");
    let entries = u64::from(count).saturating_mul(to_u64(ENTRY_BYTES));
    let total_bytes = entries.saturating_add(if inline { data } else { 0 });
    let total_charge = file_head_bound(self.framing, &name).saturating_add(charge);
    (Some((name, total_bytes)), charge, total_charge)
  }

  /// Revision `rev`'s entry of `log` from its `numbers`, written to `out` with its chunk where the log is inline: its
  /// chunk's length; or none, nothing written, where its inline chunk must be asked of the store or, not the run's
  /// `first`, the room or remaining `budget_left` does not hold it. Charges header and row bytes atomically before
  /// writing so a `PastAdmission` refusal never leaves partial header bytes in `out`.
  fn index_row(
    &mut self,
    (log, rev, offset): (&Walked, u32, u64),
    numbers: EntryNumbers,
    (first, budget_left): (bool, u64),
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<u64>, Refused> {
    let unreadable = || Refused::Unreadable {
      log: unreadable_name(log),
      rev,
    };
    if numbers.rev != rev {
      return Err(unreadable());
    }
    let (seq, count) = self.front_log()?;
    let (inline, data, length) = self.sized_at(log, rev)?;
    let length = u64::from(length.ok_or_else(unreadable)?);
    let (head, charge, total_charge) =
      self.index_row_charge(log, (rev, count), (inline, data, length));
    if !first && head.is_none() && (admission.left() < charge || charge > budget_left) {
      return Ok(None);
    }
    if admission.left() < total_charge {
      admission.charge(total_charge)?;
    }
    // An inline log's chunk is had before anything is written, so a step that must ask the store writes nothing.
    if inline && !self.ensure_chunk(seq, rev, Places::All)? {
      return Ok(None);
    }
    let entry = self.entry_of((log, rev, offset), length, numbers)?;
    admission.charge(total_charge)?;
    if let Some((name, bytes)) = &head {
      write_file_head(self.framing, (name, *bytes), out);
    }
    let at = out.len();
    entry.write(out)?;
    if rev == 0 {
      put_header(out, at, header_of(log.log(), inline));
    }
    self.chain_base = entry.base;
    if inline && self.write_front_chunk((seq, rev), out)? != length {
      return Err(Refused::StaleLength {
        log: unreadable_name(log),
        rev,
      });
    }
    Ok(Some(length))
  }

  /// The send's next log after the one held first, as its gathering found it; none after the last.
  fn next_sized(&self) -> Option<Walked> {
    self.held.front().and_then(|held| held.next.clone())
  }

  /// What the index kept of `log`, held first (goal 93, cut 2): whether it is inline, its chunks' bytes, and revision
  /// `rev`'s chunk length (none past its last); refused [`Refused::StaleLength`] where it kept fewer lengths than the
  /// log has revisions, and unreadable where another log is held first.
  fn sized_at(&self, log: &Walked, rev: u32) -> Result<(bool, u64, Option<u32>), Refused> {
    let held = self
      .held
      .front()
      .filter(|held| held.log == *log)
      .ok_or_else(|| Refused::Unreadable {
        log: unreadable_name(log),
        rev,
      })?;
    if held.spans.len() != held.revisions.len() {
      return Err(Refused::StaleLength {
        log: unreadable_name(log),
        rev: u32::try_from(held.spans.len()).unwrap_or(NONE),
      });
    }
    let at = usize::try_from(rev).map_err(|_| Refused::TooLong)?;
    let inline = revlog_chunk::inline(may_inline(log.log()), held.data);
    Ok((inline, held.data, held.spans.get(at).copied()))
  }

  /// The index file's end: an inline log (or one with no chunk to send) ends there, pops its held
  /// entry, and advances to the next log; a split log's data file is next, its line first.
  fn index_end(
    &mut self,
    (log, inline, data): (&Walked, bool, u64),
    emitted: u64,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<IndexOutcome, Refused> {
    if inline || data == 0 {
      let next = self.next_sized();
      let _ = self.held.pop_front();
      return Ok(IndexOutcome::NextLog { next, emitted });
    }
    let name = log.store_path(b".d");
    file_head(self.framing, (&name, data), admission, out)?;
    Ok(IndexOutcome::Stay(Stage::Data(0)))
  }

  /// Revision `rev`'s entry in `log`, its chunk `length` bytes at `offset` among the chunks: its row's base as the
  /// revision of the log that first holds its base's text, its parents, link, node and flags from its `numbers` (the
  /// run's read of the index, [`HgIndex::numbers_from`]). A revision against the null base is refused unreadable
  /// unless its place holds its text whole (or a stored chunk).
  fn entry_of(
    &self,
    (log, rev, offset): (&Walked, u32, u64),
    length: u64,
    numbers: EntryNumbers,
  ) -> Result<Entry, Refused> {
    let unreadable = || Refused::Unreadable {
      log: unreadable_name(log),
      rev,
    };
    let stored = self.held.front().ok_or_else(unreadable)?;
    let (based, base, place) = stored
      .revisions
      .resolve_entry_base(log.log(), rev, self.chain_base)
      .ok_or_else(unreadable)?;
    let EntryNumbers {
      parents,
      link,
      node,
      flags,
      len: text,
      ..
    } = numbers;
    // A revision against the null base is sent as its text alone, which a raw place holds whole (A-767 C1); a chunk's
    // place holds its stored chunk, whatever its length (ruling (b)).
    if !based && !place.chunk && place.len != text {
      return Err(unreadable());
    }
    Ok(Entry {
      offset,
      flags,
      chunk: usize::try_from(length).map_err(|_| Refused::TooLong)?,
      text: usize::try_from(text).map_err(|_| Refused::TooLong)?,
      base,
      link,
      parents,
      node,
    })
  }

  /// A split log's data file's next chunks, a run a step (goal 93; main 01a20182's reading of 2026-11-27 19:39 and its
  /// order of 20:30): each its stored bytes (asked for a batch at a time) as a stream sends them, held to the length the
  /// index kept; the run ends at the log's last chunk (the next log's index file next), at a chunk the store must be
  /// asked for, or before a chunk that would take its bytes past the step's copy budget ([`Streaming::set_step_copy`],
  /// the one a push's chunking and the gathering are held to) or the room, its first chunk written whatever. Before: a
  /// chunk a step (hg-src at 343703bd7: 139,403 steps for 73.8 MB, 529 bytes and about 30 µs a step).
  fn data_chunk(
    &mut self,
    rev: u32,
    byte_cap: u64,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Stage, Refused> {
    let log = self.current.take().ok_or(Refused::TooLong)?;
    match self.data_chunk_log(&log, rev, byte_cap, admission, out) {
      Ok(IndexOutcome::Stay(stage)) => {
        self.current = Some(log);
        Ok(stage)
      }
      Ok(IndexOutcome::NextLog { next, .. }) => {
        self.current = next;
        Ok(if self.current.is_some() {
          Stage::Index(0, 0)
        } else {
          Stage::Done
        })
      }
      Err(err) => {
        self.current = Some(log);
        Err(err)
      }
    }
  }

  /// Writes a run of split-log chunks for `log` from `rev`, leaving `self.current` management to [`Streaming::data_chunk`].
  fn data_chunk_log(
    &mut self,
    log: &Walked,
    rev: u32,
    byte_cap: u64,
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<IndexOutcome, Refused> {
    let (seq, count) = self.front_log()?;
    let budget = self
      .step_copy
      .map_or(u64::MAX, |copy| copy.bytes)
      .min(byte_cap);
    let (mut rev, mut written, mut emitted) = (rev, 0_u64, false);
    while rev < count {
      match self.data_one((log, seq, rev), (written, budget, emitted), admission, out)? {
        Some(length) => {
          written = written.saturating_add(length);
          emitted = true;
          rev = rev.saturating_add(1);
        }
        None => return Ok(IndexOutcome::Stay(Stage::Data(rev))),
      }
    }
    let next = self.next_sized();
    let _ = self.held.pop_front();
    Ok(IndexOutcome::NextLog { next, emitted: 0 })
  }

  /// Revision `rev`'s chunk of `log` (numbered `seq`) written to `out`, its stored bytes as a stream sends them: its
  /// length. None, nothing written, where its run has emitted at least one revision already (`emitted`, including a
  /// zero-byte empty chunk) and this chunk would take `written` past `budget` or past the room, or where the store
  /// must be asked for it ([`Streaming::wants`]). Refused stale where the chunk is not the length the index kept.
  fn data_one(
    &mut self,
    (log, seq, rev): (&Walked, u64, u32),
    (written, budget, emitted): (u64, u64, bool),
    admission: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<u64>, Refused> {
    let length = self
      .sized_at(log, rev)?
      .2
      .map(u64::from)
      .ok_or_else(|| Refused::Unreadable {
        log: unreadable_name(log),
        rev,
      })?;
    if emitted && (written.saturating_add(length) > budget || admission.left() < length) {
      return Ok(None);
    }
    if admission.left() < length {
      admission.charge(length)?;
    }
    if !self.ensure_chunk(seq, rev, Places::All)? {
      return Ok(None);
    }
    admission.charge(length)?;
    if self.write_front_chunk((seq, rev), out)? != length {
      return Err(Refused::StaleLength {
        log: unreadable_name(log),
        rev,
      });
    }
    Ok(Some(length))
  }
}

/// The kept rendered length counted again from the changeset store (goal 93, cut 2; main 01a20182's ruling (C) of
/// 2026-11-27 18:56): what a replay that sized nothing leaves to do (an import's record names no chunk length), a log
/// at a time. It is the count walk a stream once made before its head, made once here instead: each log's rows asked of
/// the store a batch at a time, a raw place read and sized as the stream compresses it, a chunk place by its length.
/// Each log counted is kept in the index ([`Recount::keep_counted`], [`HgIndex::keep_sized`]) before the next step, so
/// what it holds is one log's lengths at most. A revision the store does not keep, or a changelog no stream can send as
/// it is kept, ends it with what it kept so far, and the index serves no stream ([`HgIndex::rendered`]).
#[derive(Debug)]
pub struct Recount {
  /// The count walk.
  walk: Streaming,
}

impl Default for Recount {
  fn default() -> Self {
    Recount {
      walk: Streaming {
        stage: Stage::Start,
        ..Streaming::default()
      },
    }
  }
}

impl Recount {
  /// A recount from the first log.
  pub fn new() -> Recount {
    Recount::default()
  }

  /// Sizes each step by what it may move ([`Streaming::set_step_copy`]).
  pub fn set_step_copy(&mut self, copy: StepCopy) {
    self.walk.set_step_copy(copy);
  }

  /// One step of the count over `index`, what it holds charged to `admission`: whether more follow. A step that needs
  /// the store's rows or chunks says so ([`Recount::wants`]).
  ///
  /// # Errors
  /// As [`Streaming::step`].
  pub fn step(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    admission: &mut Admission,
  ) -> Result<bool, Refused> {
    if self.walk.want.is_some() {
      return Ok(true);
    }
    if matches!(self.walk.stage, Stage::Head | Stage::Done) {
      return Ok(false);
    }
    // The count writes nothing; a step's bytes go nowhere.
    let mut nothing = Vec::new();
    self.walk.step(index, store, admission, &mut nothing)?;
    Ok(!matches!(self.walk.stage, Stage::Head | Stage::Done) || self.walk.want.is_some())
  }

  /// Keeps each log counted since the last call in `index` ([`HgIndex::keep_sized`], from its first revision, a
  /// revision sized already kept as it is): the revisions newly sized.
  ///
  /// # Errors
  /// The index's refusal ([`crate::index::Refused`]).
  pub fn keep_counted(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
  ) -> Result<u64, crate::index::Refused> {
    let mut sized = 0_u64;
    while let Some(counted) = self.walk.sized.pop_front() {
      let sizes = crate::index::ToSize {
        from: 0,
        lengths: &counted.chunks,
        streamable: true,
      };
      if let crate::index::KeptSized::Sized { new } =
        index.keep_sized(store, counted.log.log(), sizes)?
      {
        sized = sized.saturating_add(new);
      }
    }
    Ok(sized)
  }

  /// What keeping the logs counted since the last [`Recount::keep_counted`] charges the store at most
  /// ([`HgIndex::sized_charge`]): the room its caller lends that call.
  pub fn counted_charge(&self) -> u64 {
    let (revisions, logs, path_bytes) = self.walk.sized.iter().fold(
      (0_u64, 0_u64, 0_u64),
      |(revisions, logs, path_bytes), counted| {
        (
          revisions.saturating_add(to_u64(counted.chunks.len())),
          logs.saturating_add(1),
          path_bytes.saturating_add(to_u64(counted.log.stored_name().len())),
        )
      },
    );
    HgIndex::sized_charge(revisions, (logs, path_bytes))
  }

  /// Whether it ended short of every log: a revision the store does not keep, or a changelog no stream can send.
  pub fn ended_short(&self) -> bool {
    self.walk.not_served
  }

  /// The steps taken since the last take, and the content store's reads during them ([`Streaming::take_tally`]).
  pub fn take_tally(&mut self) -> StageTally {
    self.walk.take_tally()
  }
}

impl StoreWants for Recount {
  fn wants(&self) -> Option<&Want> {
    self.walk.wants()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<StoredRevision>>>) {
    self.walk.give_rows(rows);
  }

  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    self.walk.give_chunks(chunks);
  }

  fn give_chunks_flat(&mut self, chunks: FlatChunks) {
    self.walk.give_chunks_flat(chunks);
  }
}

/// Outcome of one [`Streaming::count_log`] step.
enum CountOutcome {
  /// Stay on the current log at this next revision.
  Stay(u32),
  /// Finished sizing every revision of the current log: each revision's chunk length, in order.
  Finish(Vec<u32>),
  /// Transition straight to `Stage::Head` (`not_served`).
  Head,
}

/// Outcome of one [`Streaming::index_entry_log`] or [`Streaming::data_chunk_log`] step.
enum IndexOutcome {
  /// Stay on the current log at `Stage`.
  Stay(Stage),
  /// Finished this log after emitting `emitted` rows; advance to `next` (or `Stage::Done` if none).
  NextLog {
    /// The next log in stream order.
    next: Option<Walked>,
    /// Rows emitted for the finished log during this step.
    emitted: u64,
  },
}

/// The header 7.2 writes for `log`: the changelog's without generaldelta, an inline log's, or a split one's.
fn header_of(log: Log<'_>, inline: bool) -> &'static [u8; 4] {
  if log == Log::Changelog {
    &CHANGELOG_HEADER
  } else if inline {
    &INLINE_HEADER
  } else {
    &HEADER
  }
}

/// Writes `header` over the first four bytes of a log's first entry, written at `at`.
fn put_header(out: &mut [u8], at: usize, header: &[u8; 4]) {
  if let Some(over) = out.get_mut(at..at.saturating_add(header.len())) {
    over.copy_from_slice(header);
  }
}

/// Whether the changelog's stored rows can be sent without generaldelta ([`CHANGELOG_HEADER`]): each delta against
/// the revision before it. Stock 7.2 sends its changelog whole, so a push's rows are; a store holding one delta
/// against another revision serves no stream, and the client clones.
fn changelog_servable(stored: &StoredLog) -> bool {
  match &stored.revisions {
    LogRevisions::Direct(revs) => (0_u32..)
      .zip(revs)
      .all(|(rev, row)| row.base_rev == NONE || Some(row.base_rev) == rev.checked_sub(1)),
    LogRevisions::Fetched { revisions, first } => (0_u32..).zip(revisions).all(|(rev, row)| {
      row
        .base
        .is_none_or(|base| first.get(&base) == rev.checked_sub(1))
    }),
  }
}

/// Builds the flat keyed open-addressed delta base lookup table only when at least one revision in
/// the log carries a base.
fn build_first_base(revisions: &[StoredRevision], any_based: bool) -> FirstBase {
  if !any_based || revisions.is_empty() {
    return FirstBase::None;
  }
  let cap = revisions
    .len()
    .saturating_mul(FIRST_BASE_LOAD_FACTOR)
    .checked_next_power_of_two()
    .unwrap_or(FIRST_BASE_LOAD_FACTOR)
    .max(FIRST_BASE_LOAD_FACTOR);
  let hasher = RandomState::new();
  let mut entries = vec![([0u8; 32], NONE); cap];
  for (rev, row) in (0_u32..).zip(revisions) {
    insert_first_base(&hasher, &mut entries, row.text, rev);
  }
  FirstBase::Table { hasher, entries }
}

/// The first log the walk writes: the first file log, else the manifest log, else the changelog; none for an empty
/// repository.
fn first_log(index: &HgIndex, store: &ContentStore) -> Option<Walked> {
  match index.file_revision_from(store, (&[], 0)) {
    Some((path, _, _)) => Some(Walked::File(path)),
    None => next_non_file_log(Walked::Manifest, index, store),
  }
}

/// Looks up `payload_idx` in `payload_cache`, querying `HgIndex::payload_id` once per distinct
/// landed segment payload.
fn resolve_payload_id(
  index: &HgIndex,
  store: &ContentStore,
  cache: &mut BTreeMap<u32, crate::index::PayloadId>,
  payload_idx: u32,
) -> Option<crate::index::PayloadId> {
  if let Some(&id) = cache.get(&payload_idx) {
    return Some(id);
  }
  let id = index.payload_id(store, payload_idx)?;
  cache.insert(payload_idx, id);
  Some(id)
}

/// Resolves one decoded [`SizedEntry`] into a [`DirectRev`] when its locator and `b'P'` payload
/// identity are present.
fn direct_rev_of(
  index: &HgIndex,
  store: &ContentStore,
  cache: &mut BTreeMap<u32, crate::index::PayloadId>,
  entry: Option<SizedEntry>,
) -> Option<DirectRev> {
  let entry = entry?;
  let locator = entry.locator?;
  let payload = resolve_payload_id(index, store, cache, locator.payload_idx)?;
  Some(DirectRev {
    place: StoredPlace {
      payload,
      offset: locator.place_offset,
      len: u64::from(locator.place_len),
      chunk: locator.chunk,
    },
    base_rev: locator.base_rev,
  })
}

/// Applies one walked row to `gathering`; returns `Some(GatherEnd::Room)` if the batch must flush
/// here (either past `room` or transitioning from direct logs into a legacy locator-less log).
fn take_gathered_row(
  gathering: &mut Gathering,
  (index, store, cache): (
    &HgIndex,
    &ContentStore,
    &mut BTreeMap<u32, crate::index::PayloadId>,
  ),
  (numbers, entry): (EntryNumbers, Option<SizedEntry>),
  (room, row_bytes): (u64, u64),
) -> Option<GatherEnd> {
  if gathering.past_room((room, row_bytes)) {
    gathering.left_for_next();
    return Some(GatherEnd::Room);
  }
  let span = entry.map(|entry| entry.span.len);
  let direct = gathering
    .at_direct_ok
    .then(|| direct_rev_of(index, store, cache, entry))
    .flatten();
  if gathering.at_direct_ok && direct.is_none() && gathering.mode == GatherMode::Direct {
    gathering.left_for_next();
    return Some(GatherEnd::Room);
  }
  gathering.take((numbers, span, direct), row_bytes);
  None
}

/// The rows of `gathering`'s logs walked from where it stands, the log rows walked on past each log's last into the
/// next one's ([`HgIndex::numbers_onward`]: no search for the next log, main 01a20182's ruling of 2026-11-27 22:13),
/// until `step` is spent, the room `room` is full, or every log is gathered; the changelog, walked alone, after the rest.
fn gather(
  gathering: &mut Gathering,
  (index, store, cache): (
    &HgIndex,
    &ContentStore,
    &mut BTreeMap<u32, crate::index::PayloadId>,
  ),
  (step, room): (&mut GatherStep, u64),
) -> Result<GatherEnd, Refused> {
  loop {
    let (log, rev) = (gathering.at.0.clone(), gathering.at.1);
    #[cfg(test)]
    {
      step.tables = step
        .tables
        .saturating_add(index.numbers_onward_tables(log.log(), rev));
    }
    let mut walk = index.numbers_onward(store, log.log(), rev);
    if let Some(ended) = gather_walk(gathering, (index, store, cache), (&mut walk, step, room))? {
      return Ok(ended);
    }
    // The walk's logs gathered and the changelog next: a walk of its own.
  }
}

/// One walk of [`gather`]'s: what ended the step, or none where the walk's logs are gathered and the changelog is next.
fn gather_walk<'s>(
  gathering: &mut Gathering,
  (index, store, cache): (
    &'s HgIndex,
    &'s ContentStore,
    &mut BTreeMap<u32, crate::index::PayloadId>,
  ),
  (walk, step, room): (
    &mut impl Iterator<Item = Option<(Log<'s>, EntryNumbers)>>,
    &mut GatherStep,
    u64,
  ),
) -> Result<Option<GatherEnd>, Refused> {
  let mut entries = sized_entries_walk(
    index,
    store,
    (&gathering.at.0, gathering.at.1),
    (&mut gathering.at_log_number, step),
  );
  let clock = step.copy.and_then(|copy| copy.clock);
  let mut loop_start = clock.map(|now| now());
  let record_row_ns = |step: &mut GatherStep, began: Option<u64>| {
    if let (Some(now), Some(start)) = (clock, began) {
      step.row_ns = step.row_ns.saturating_add(now().saturating_sub(start));
    }
  };
  loop {
    if step.spent(store) {
      record_row_ns(step, loop_start);
      return Ok(Some(GatherEnd::Budget));
    }
    let Some(row) = walk.next() else {
      record_row_ns(step, loop_start);
      // Past the walk's last log: the changelog after the file logs and the manifest log, nothing after it.
      let next = (gathering.at.0 != Walked::Changelog).then_some(Walked::Changelog);
      let last = next.is_none();
      gathering.log_ended(next);
      return Ok(last.then_some(GatherEnd::Logs));
    };
    let (row_log, numbers) = row.ok_or_else(|| unreadable_at(gathering))?;
    if row_log != gathering.at.0.log() {
      if numbers.rev != 0 {
        return Err(unreadable_at(gathering));
      }
      record_row_ns(step, loop_start);
      let next = Walked::of(row_log);
      gathering.log_ended(Some(next.clone()));
      entries = sized_entries_walk(
        index,
        store,
        (&next, 0),
        (&mut gathering.at_log_number, step),
      );
      loop_start = clock.map(|now| now());
    } else if numbers.rev != gathering.at.1 {
      return Err(unreadable_at(gathering));
    }
    let entry = take_sized_entry_for_rev(entries.as_mut(), numbers.rev);
    if let Some(ended) = take_gathered_row(
      gathering,
      (index, store, cache),
      (numbers, entry),
      (room, step.row_bytes),
    ) {
      record_row_ns(step, loop_start);
      return Ok(Some(ended));
    }
    step.rows = step.rows.saturating_add(1);
    step.slice_rows = step.slice_rows.saturating_add(1);
  }
}

/// Accumulates marginal row-scan time from `step` into `target`, skipping open-dominated single-row
/// steps (`step.rows <= 1 && reads > 0`) so both the boot probe ([`gathered_stepped`]) and live
/// shard streaming ([`Streaming::rows_held`]) measure the same marginal quantity.
fn observe_gather_step(target: &mut (u64, u64), step: &GatherStep, reads: u64) {
  if step.rows > 1 || reads == 0 {
    target.0 = target.0.saturating_add(step.rows);
    target.1 = target.1.saturating_add(step.row_ns);
  }
}

/// Every log of `index` gathered a step at a time within `copy` (no room's bound), the steps a stream's gathering
/// takes, each timed by `copy`'s clock: the marginal rows walked and their scan time under the same
/// filter as [`Streaming::rows_held`]. What the boot probe of a row's cost learns from
/// ([`crate::gather_probe`]); none where a row does not decode or no clock is given.
pub(crate) fn gathered_stepped(
  index: &HgIndex,
  store: &ContentStore,
  copy: StepCopy,
) -> Option<(u64, u64)> {
  let clock = copy.clock?;
  let mut gathering = Gathering::at(first_log(index, store)?, true);
  let mut payload_cache = BTreeMap::new();
  let mut observed = (0_u64, 0_u64);
  let mut all_wall = (0_u64, 0_u64);
  loop {
    let mut step = GatherStep::begin(store, Some(copy), None);
    let began = clock();
    let ended = gather(
      &mut gathering,
      (index, store, &mut payload_cache),
      (&mut step, u64::MAX),
    )
    .ok()?;
    let wall = clock().saturating_sub(began);
    let reads = store.reads().saturating_sub(step.reads_at);
    observe_gather_step(&mut observed, &step, reads);
    all_wall.0 = all_wall.0.saturating_add(step.rows);
    all_wall.1 = all_wall.1.saturating_add(wall);
    if ended != GatherEnd::Budget {
      return Some(if observed.0 > 0 { observed } else { all_wall });
    }
  }
}

/// Advances a peekable `b'S'` scan to `want`, returning `Some(entry)` only on exact revision
/// match and leaving any future revision (`row_rev > want`) peeked for later iterations.
fn take_sized_entry_for_rev(
  entries: Option<&mut core::iter::Peekable<impl Iterator<Item = Option<(u32, SizedEntry)>>>>,
  want: u32,
) -> Option<SizedEntry> {
  let iter = entries?;
  loop {
    match iter.peek() {
      Some(Some((row_rev, _))) if *row_rev < want => {
        let _ = iter.next();
      }
      Some(Some((row_rev, _))) if *row_rev == want => {
        return iter.next().flatten().map(|(_, entry)| entry);
      }
      Some(Some(_)) => return None,
      Some(None) => {
        let _ = iter.next();
        return None;
      }
      None => return None,
    }
  }
}

/// `log`'s kept sized entries (`(rev, SizedEntry)`) from `rev` on, one range walk of its `b'S'`
/// rows, reusing the cached immutable log number across steps of the same log.
fn sized_entries_walk<'s>(
  index: &'s HgIndex,
  store: &'s ContentStore,
  (log, rev): (&Walked, u32),
  (cached_number, step): (&mut Option<u32>, &mut GatherStep),
) -> Option<core::iter::Peekable<impl Iterator<Item = Option<(u32, SizedEntry)>> + use<'s>>> {
  let number = match *cached_number {
    Some(number) => number,
    None => {
      #[cfg(test)]
      {
        step.tables = step
          .tables
          .saturating_add(index.log_number_tables(log.log()));
      }
      let found = index.log_number(store, log.log())?;
      *cached_number = Some(found);
      found
    }
  };
  #[cfg(test)]
  {
    step.tables = step
      .tables
      .saturating_add(index.spans_tables_of_number(number, rev));
  }
  #[cfg(not(test))]
  let _ = step;
  index
    .sized_entries_from_number(store, number, rev)
    .map(Iterator::peekable)
}

/// The refusal of a row of the log `gathering` is gathering that does not decode, or is not its next.
fn unreadable_at(gathering: &Gathering) -> Refused {
  Refused::Unreadable {
    log: unreadable_name(&gathering.at.0),
    rev: gathering.at.1,
  }
}

/// What one step may move (goal 93; main 01a20182's rulings of 2026-11-27 17:57, 22:13 and 23:39): its copy budget's
/// bytes (the daemon's `copy_slice_bytes`), the machine's cache line a read of the content store is charged in
/// ([`read_charge`]), what a gathered row is charged ([`RowCost`], the shard's learned cost), and the clock a stream
/// times its gathering steps by for that cost (the shard's; none off a shard, where nothing is learned).
#[derive(Clone, Copy, Debug)]
pub struct StepCopy {
  /// The bytes.
  pub bytes: u64,
  /// The machine's cache line, in bytes (`slates_machine`'s facts).
  pub line: u64,
  /// What a gathered row is charged, in bytes at the copy rate the budget is written in ([`RowCost::row_bytes`]).
  pub row: u64,
  /// The clock gathering steps are timed by, in nanoseconds ([`StageTally::gathered`]); none to time nothing.
  pub clock: Option<fn() -> u64>,
}

impl StepCopy {
  /// A step of `bytes` at a `line`-byte cache line whose rows are charged their held form alone ([`row_charge`]), timed
  /// by no clock: what a caller with no shard's learned cost steps with (a test's store, which no budget holds).
  pub fn unlearned(bytes: u64, line: u64) -> StepCopy {
    StepCopy {
      bytes,
      line,
      row: 0,
      clock: None,
    }
  }
}

/// Format: the nanoseconds a second, which a copy rate in bytes a second is over.
const NANOS_A_SECOND: u64 = 1_000_000_000;

/// A shard's learned cost of a gathered row (goal 93; main 01a20182's ruling of 2026-11-27 23:39, under §4.17.1's
/// rule for a learned tunable). Measured in release on the MacBook at 1eed2782a: 84.5 ns a row, while a row was charged
/// its held form's 180 bytes, about 3 ns at 57.1 GB/s, so gathering steps ran about ten times past their 1,660 ns
/// slice.
/// - **Estimator:** the gathering steps' time over their rows, every step the shard's streams and recounts took
///   (a cumulative mean), as bytes at the copy rate the step's budget is written in.
/// - **Inputs:** each gathering step's rows and its time on the shard's clock ([`StageTally::gathered`]).
/// - **Updates:** each turn a stream's tally is taken, and each recount's slice.
/// - **Bounds:** at least a row's held form ([`row_charge`]); at most a whole step's bytes, since a row past its step's
///   budget is gathered alone whatever.
/// - **First value:** measured, the boot probe's cost a row ([`crate::gather_probe`], timed at the daemon's start beside
///   its memcpy rate), until a step of the shard's own is measured. A first value derived from the cache lines a row
///   moves was about ten times low (main 01a20182's ruling of 2026-11-28 00:46).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowCost {
  /// The rows measured.
  rows: u64,
  /// Their time.
  ns: u64,
}

impl RowCost {
  /// The time a row it measured, nanoseconds; none before any.
  pub fn ns_a_row(&self) -> Option<u64> {
    self.ns.checked_div(self.rows)
  }

  /// One measured stretch of gathering: `rows` rows in `ns` nanoseconds.
  pub fn observe(&mut self, (rows, ns): (u64, u64)) {
    self.rows = self.rows.saturating_add(rows);
    self.ns = self.ns.saturating_add(ns);
  }

  /// What a row is charged in a step of `step_bytes` at the copy rate `bytes_per_second`: its measured time a row at
  /// that rate, the shard's own, or `first_ns` (the boot probe's) before any of its own is measured, held to its bounds.
  pub fn row_bytes(&self, first_ns: u64, (bytes_per_second, step_bytes): (u64, u64)) -> u64 {
    let ns = if self.rows == 0 {
      u128::from(first_ns)
    } else {
      u128::from(self.ns)
        .checked_div(u128::from(self.rows))
        .unwrap_or(0)
    };
    let bytes = ns
      .saturating_mul(u128::from(bytes_per_second))
      .checked_div(u128::from(NANOS_A_SECOND))
      .unwrap_or(0);
    u64::try_from(bytes)
      .unwrap_or(u64::MAX)
      .clamp(row_charge(), step_bytes.max(row_charge()))
  }
}

/// Format: the branching of std's B-tree (`alloc::collections::btree::node`'s `B`), whose nodes hold `2B - 1` keys: the
/// content store's maps' (`ContentStore::get` looks a table up in two).
const BTREE_B: u64 = 6;

/// Format: the keys a node of std's B-tree holds at most (`2B - 1`, [`BTREE_B`]).
const BTREE_CAPACITY: u64 = 2 * BTREE_B - 1;

/// Derived (main 01a20182's ruling of 2026-11-27 22:13, tightened to exact row count): what one read of the content
/// store moves, in `line`-byte cache lines, as bytes. A read lends a table in place (`ContentStore::get`, then
/// `TableView::open_known`), so its cost is what it touches: the table's frame (`TABLE_FRAME_BYTES` over a line,
/// rounded up); one line per binary-search probe over at most `window / size_of::<ChunkSpan>()` rows (using the
/// smallest index row type, `ChunkSpan`, so sized-row tables are bounded conservatively alongside wider `EntryNumbers`
/// tables); and two lines per B-tree level across `store.len()` objects.
pub(crate) fn read_charge(store: &ContentStore, line: u64) -> u64 {
  let line = line.max(1);
  let frame = to_u64(slates_vcs::table::TABLE_FRAME_BYTES).div_ceil(line);
  let max_rows =
    to_u64(store.window()).div_ceil(to_u64(core::mem::size_of::<crate::index::ChunkSpan>()).max(1));
  let probes = ceil_log2(max_rows);
  let lookup = btree_height(to_u64(store.len())).saturating_mul(2);
  frame
    .saturating_add(probes)
    .saturating_add(lookup)
    .saturating_mul(line)
}

/// ⌈log2 `count`⌉, one at least: the probes a binary search over `count` items makes.
fn ceil_log2(count: u64) -> u64 {
  count
    .max(2)
    .checked_next_power_of_two()
    .map_or(u64::from(u64::BITS), |power| {
      u64::from(power.trailing_zeros())
    })
}

/// The levels of a std B-tree holding `count` keys at most ([`BTREE_B`]-way at least below its root), one at least.
fn btree_height(count: u64) -> u64 {
  let (mut levels, mut reach) = (1_u64, BTREE_CAPACITY);
  while reach < count && levels < u64::from(u64::BITS) {
    reach = reach.saturating_mul(BTREE_B);
    levels = levels.saturating_add(1);
  }
  levels
}

/// Derived: what a row a step's gathering holds costs: its stored form, its index entry and its kept chunk length, the
/// bytes written to hold it.
pub(crate) fn row_charge() -> u64 {
  to_u64(
    core::mem::size_of::<StoredRevision>()
      .saturating_add(core::mem::size_of::<EntryNumbers>())
      .saturating_add(core::mem::size_of::<u32>()),
  )
}

/// Derived: what a step's gathering has moved, `rows` walked and `reads` of the content store made: a row its
/// [`row_charge`], a read its [`read_charge`] in `copy`'s cache lines, the budget [`Streaming::set_step_copy`] holds it
/// to. A walk's start costs a table of each run its range meets, so stopping by what is moved, not by rows, makes the
/// restarts of a long log's walk as few as the budget allows whatever the index's layout (goal 93, hg's whole-history
/// gap; main 01a20182's rulings of 2026-11-27 17:57 and 22:13).
fn gather_spent(store: &ContentStore, copy: StepCopy, (rows, reads): (u64, u64)) -> u64 {
  rows
    .saturating_mul(copy.row.max(row_charge()))
    .saturating_add(reads.saturating_mul(read_charge(store, copy.line)))
}

/// Derived: the rows a stream's step reads to gather an ask ([`Streaming::rows_held`]): a content window's worth of
/// their stored form, the store's own unit of a step (as a long revision is taken a window a step), one at least.
pub(crate) fn rows_a_step(store: &ContentStore) -> u64 {
  to_u64(store.window())
    .checked_div(to_u64(core::mem::size_of::<StoredRevision>()).max(1))
    .unwrap_or(0)
    .max(1)
}

/// First non-empty log at or after `start` among `Manifest` and `Changelog`.
fn next_non_file_log(start: Walked, index: &HgIndex, store: &ContentStore) -> Option<Walked> {
  match start {
    Walked::Manifest if index.len(store, Log::Manifest) > 0 => Some(Walked::Manifest),
    Walked::Manifest | Walked::Changelog if index.len(store, Log::Changelog) > 0 => {
      Some(Walked::Changelog)
    }
    _ => None,
  }
}

/// The log's name in a refusal: a file log's path, the manifest log's one byte, the changelog's none.
fn unreadable_name(log: &Walked) -> Vec<u8> {
  match log {
    Walked::File(path) => path.clone(),
    Walked::Manifest => vec![0],
    Walked::Changelog => Vec::new(),
  }
}

/// Derived: framing byte allowance for `files` stream entries under `framing` (V1 `stream_out`
/// head + per-file `<path>\0<size>\n`, or V2 `stream2` per-file `<src><uvarint><uvarint><path>`).
fn stream_framing_allowance(framing: Framing, files: u64) -> u64 {
  match framing {
    Framing::V1 => {
      STREAM_V1_HEAD_BYTES.saturating_add(files.saturating_mul(STREAM_V1_ENTRY_ALLOWANCE))
    }
    Framing::V2 => files.saturating_mul(STREAM_V2_ENTRY_ALLOWANCE),
  }
}

/// Derived: per-file entry header allowance for `files` entries inside a `STREAM2` bundle2 part.
pub(crate) fn stream2_entry_framing_allowance(files: u64) -> u64 {
  stream_framing_allowance(Framing::V2, files)
}

/// Upper bound on bytes [`file_head`] charges for `name` under `framing`.
fn file_head_bound(framing: Framing, name: &[u8]) -> u64 {
  match framing {
    // Format: encoded path, NUL, decimal length (`DECIMAL_BYTES`), and newline.
    Framing::V1 => to_u64(encode_dir(name).len())
      .saturating_add(DECIMAL_BYTES)
      .saturating_add(2),
    // Format: the source's byte, two varints of at most `UVARINT_BYTES` each, and the name.
    Framing::V2 => to_u64(name.len())
      .saturating_add(UVARINT_BYTES.saturating_mul(2))
      .saturating_add(1),
  }
}

/// Appends a file's head in `framing` after its bytes have already been charged to `Admission`.
fn write_file_head(framing: Framing, (name, size): (&[u8], u64), out: &mut Vec<u8>) {
  match framing {
    Framing::V1 => write_file_line(&encode_dir(name), size, out),
    Framing::V2 => write_file_entry(name, size, out),
  }
}

/// A file's head in `framing` (`file_line` in V1, `file_entry` in V2).
fn file_head(
  framing: Framing,
  (name, size): (&[u8], u64),
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refused> {
  match framing {
    Framing::V1 => file_line(name, size, admission, out),
    Framing::V2 => file_entry(name, size, admission, out),
  }
}

/// Upper bound on bytes [`entry_head`] charges for a `stream2` file entry named `name`.
pub(crate) fn entry_head_bound(name: &[u8]) -> u64 {
  // Format: the source's byte, two varints of at most `UVARINT_BYTES` each, and the name.
  to_u64(name.len())
    .saturating_add(UVARINT_BYTES.saturating_mul(2))
    .saturating_add(1)
}

/// Appends a `stream2` entry header (7.2's `_emit2`) after its [`entry_head_bound`] bytes have
/// already been charged to `Admission`.
fn write_entry_head(source: u8, name: &[u8], size: u64, out: &mut Vec<u8>) {
  out.push(source);
  put_uvarint(to_u64(name.len()), out);
  put_uvarint(size, out);
  out.extend_from_slice(name);
}

/// Appends a store (`s`) `stream2` entry header after the caller has charged
/// [`entry_head_bound`] (typically bundled with the entry's payload charge).
fn write_file_entry(name: &[u8], size: u64, out: &mut Vec<u8>) {
  write_entry_head(STORE_SOURCE, name, size, out);
}

/// A file's head in a `stream2` part's payload (7.2's `_emit2`): its `source` byte (`s` for store,
/// `c` for cache), its name's length and its size as unsigned varints, then its path.
fn entry_head(
  source: u8,
  name: &[u8],
  size: u64,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refused> {
  admission.charge(entry_head_bound(name))?;
  write_entry_head(source, name, size, out);
  Ok(())
}

/// A store file's head in a `stream2` part's payload (7.2's `_emit2`): source `s` (`_srcstore`),
/// its name's length and its size as unsigned varints, then its store path before encoding.
pub(crate) fn file_entry(
  name: &[u8],
  size: u64,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refused> {
  entry_head(STORE_SOURCE, name, size, admission, out)
}

/// A cache file's head in a `stream2` part's payload (7.2's `_emit2`): source `c` (`_srccache`),
/// its name's length and its size as unsigned varints, then its cache path under `.hg/cache/`.
pub(crate) fn cache_entry(
  name: &[u8],
  size: u64,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refused> {
  entry_head(CACHE_SOURCE, name, size, admission, out)
}

/// Appends `value` as an unsigned varint (7.2's `util.uvarintencode`): seven bits a byte, least significant first, the
/// high bit set on every byte but the last.
pub(crate) fn put_uvarint(mut value: u64, out: &mut Vec<u8>) {
  loop {
    let low = u8::try_from(value & UVARINT_LOW).unwrap_or(0);
    value >>= UVARINT_SHIFT;
    if value == 0 {
      out.push(low);
      return;
    }
    out.push(low | UVARINT_MORE);
  }
}

/// Appends a V1 `stream_out` file line for already-encoded `line` and `size`.
fn write_file_line(line: &[u8], size: u64, out: &mut Vec<u8>) {
  out.extend_from_slice(line);
  out.push(0);
  out.extend_from_slice(crate::decimal::Decimal::unsigned(size).as_bytes());
  out.push(b'\n');
}

/// A file's line in the answer: its store path through `encodedir`, a NUL, its size and a line end.
fn file_line(
  name: &[u8],
  size: u64,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refused> {
  let line = encode_dir(name);
  admission.charge(
    to_u64(line.len())
      .saturating_add(DECIMAL_BYTES)
      .saturating_add(2),
  )?;
  write_file_line(&line, size, out);
  Ok(())
}

/// A revision's parents' numbers in its log and its link (a changeset's own number), `None` where the index lacks it.
fn numbers(
  index: &HgIndex,
  store: &ContentStore,
  log: Log<'_>,
  rev: u32,
) -> Option<([u32; 2], u32)> {
  if log == Log::Changelog {
    let row = index.changeset(store, rev)?;
    return Some(([row.p1, row.p2], rev));
  }
  let row = index.revision(store, log, rev)?;
  Some(([row.p1, row.p2], row.link))
}

/// One version 1 index entry, before its big-endian bytes.
struct Entry {
  /// The chunk's offset in the data file.
  offset: u64,
  /// The revision's flags.
  flags: u16,
  /// The chunk's length.
  chunk: usize,
  /// The text's length.
  text: usize,
  /// The revision its chunk is a delta against, the revision itself for a whole.
  base: u32,
  /// The link's number.
  link: u32,
  /// The parents' numbers, [`NONE`] for none.
  parents: [u32; 2],
  /// The node.
  node: Node,
}

/// Checks whether revlog v1 entry field widths fit without constructing a throwaway [`Entry`].
fn entry_fields_fit(offset: u64, chunk_len: u64, numbers: EntryNumbers, base: u32) -> bool {
  let offset_ok = offset
    .checked_shl(FLAGS_BITS)
    .is_some_and(|shifted| shifted >> FLAGS_BITS == offset);
  let lens_ok = i32::try_from(chunk_len).is_ok() && i32::try_from(numbers.len).is_ok();
  let nums_ok = [base, numbers.link, numbers.parents[0], numbers.parents[1]]
    .into_iter()
    .all(|number| number == NONE || i32::try_from(number).is_ok());
  offset_ok && lens_ok && nums_ok
}

impl Entry {
  /// Appends the entry's 64 bytes.
  fn write(&self, out: &mut Vec<u8>) -> Result<(), Refused> {
    let offset_flags = self
      .offset
      .checked_shl(FLAGS_BITS)
      .filter(|shifted| shifted >> FLAGS_BITS == self.offset);
    let offset_flags = offset_flags.ok_or(Refused::TooLong)? | u64::from(self.flags);
    out.extend_from_slice(&offset_flags.to_be_bytes());
    for length in [self.chunk, self.text] {
      let length = i32::try_from(length).map_err(|_| Refused::TooLong)?;
      out.extend_from_slice(&length.to_be_bytes());
    }
    for number in [self.base, self.link, self.parents[0], self.parents[1]] {
      let number = if number == NONE {
        -1
      } else {
        i32::try_from(number).map_err(|_| Refused::TooLong)?
      };
      out.extend_from_slice(&number.to_be_bytes());
    }
    out.extend_from_slice(&self.node);
    out.extend_from_slice(&NODE_PADDING);
    Ok(())
  }
}

/// The obsstore's bytes: the format's version byte, then each marker's body. The index keeps each marker alone in its
/// obsstore's format, its own version byte first (`import::keep_markers`), so the first marker's byte is the store's;
/// `None` when the repository holds no marker.
fn obsstore(
  index: &HgIndex,
  store: &ContentStore,
  admission: &mut Admission,
) -> Result<Option<Vec<u8>>, Refused> {
  let mut out = Vec::new();
  for number in 0..index.markers_len(store) {
    let unreadable = || Refused::Unreadable {
      log: OBSSTORE.to_vec(),
      rev: u32::try_from(number).unwrap_or(u32::MAX),
    };
    let marker = index.marker(store, number).ok_or_else(unreadable)?;
    let mut alone = Vec::new();
    for window in store.windows(&marker) {
      // A window let go or not held: refused unreadable, never read as a short marker.
      let window = window.map_err(|_| unreadable())?;
      admission.charge(to_u64(window.len()))?;
      alone.extend_from_slice(&window);
    }
    let (version, body) = alone.split_first().ok_or_else(unreadable)?;
    if out.is_empty() {
      out.push(*version);
    }
    out.extend_from_slice(body);
  }
  Ok((!out.is_empty()).then_some(out))
}

#[cfg(test)]
mod first_base_tests {
  use std::collections::BTreeMap;

  use super::{FirstBase, StoredPlace, StoredRevision, build_first_base};

  fn stored_row(text: [u8; 32], base: Option<[u8; 32]>) -> StoredRevision {
    StoredRevision {
      text,
      base,
      place: StoredPlace {
        payload: [0u8; 32],
        offset: 0,
        len: 0,
        chunk: false,
      },
    }
  }

  /// A-953: do build `FirstBase` over 1,024 distinct 32-byte text identities whose low 8 bytes are
  /// all zero (adversarial prefix collision that forced `1024 * 1025 / 2 = 524,800` linear probes
  /// when indexed directly by unkeyed low bits), plus duplicate entries and missing probes. Expect
  /// exact agreement with a `BTreeMap` oracle (preserving the first revision for duplicates) and
  /// O(1) average probe depth (`total_probes < count * 4`, bounding linear-probe DoS).
  #[test]
  fn keyed_first_base_resists_colliding_low_bits_and_matches_oracle() {
    const COUNT: usize = 1_024;
    let mut oracle = BTreeMap::new();
    let mut rows = Vec::with_capacity(COUNT + 2);
    for idx in 0..COUNT {
      let mut key = [0u8; 32];
      let tag = u64::try_from(idx).unwrap_or(0).to_le_bytes();
      key[8..16].copy_from_slice(&tag);
      key[24..32].copy_from_slice(&tag);
      let rev = u32::try_from(idx).unwrap_or(0);
      oracle.entry(key).or_insert(rev);
      rows.push(stored_row(key, (idx > 0).then_some([0u8; 32])));
    }
    // Duplicate of revision 7 at a later revision: table must keep first revision (7).
    let dup_key = rows[7].text;
    rows.push(stored_row(dup_key, Some(dup_key)));

    let table = build_first_base(&rows, true);
    let mut total_probes = 0usize;
    for (key, expected_rev) in &oracle {
      let (found, probes) = table
        .lookup_with_probes(key)
        .expect("inserted colliding-prefix key must be found");
      assert_eq!(found, *expected_rev);
      total_probes = total_probes.saturating_add(probes);
    }
    assert_eq!(table.get(&dup_key), Some(7));
    let absent = [0xffu8; 32];
    assert_eq!(table.get(&absent), None);
    assert!(
      total_probes < COUNT.saturating_mul(4),
      "keyed FirstBase probed {total_probes} slots across {COUNT} colliding-prefix keys (expected O(1)/lookup)"
    );
    assert!(matches!(build_first_base(&rows, false), FirstBase::None));
  }

  /// W6-HG-CG R1 P3: `gathered_stepped` applies the exact same marginal `step.row_ns` and
  /// `step.rows > 1 || reads == 0` filter as `Streaming::rows_held`, so boot-probed `RowCost`
  /// aligns with live shard observations and excludes table-open spikes.
  #[test]
  fn gathered_stepped_uses_marginal_row_ns_filter_matching_rows_held() {
    use core::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    fn tick() -> u64 {
      CLOCK.fetch_add(100, Ordering::Relaxed)
    }
    CLOCK.store(0, Ordering::Relaxed);
    let probe = crate::gather_probe::GatherProbe::new(1 << 12).expect("gather probe");
    let copy = super::StepCopy {
      bytes: 65_536,
      line: 128,
      row: super::row_charge(),
      clock: Some(tick),
    };
    let cost = probe.learn(copy, 50_000_000_000).expect("probe learns");
    let ns = cost.ns_a_row().expect("learned ns_a_row");
    assert!(ns > 0, "expected positive marginal ns_a_row");
    // Under a 100 ns tick per clock call and ~384 rows across 6 logs, marginal scan spans
    // ~1 clock delta per log boundary (~600 ns / 384 rows << 100 ns/row), never inflated by
    // outer wall-clock ticks.
    assert!(
      ns < 100,
      "expected marginal per-row cost < 100 ns/row on synthetic 100 ns tick clock, got {ns}"
    );
  }
}
