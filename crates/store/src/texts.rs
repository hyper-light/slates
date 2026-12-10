//! A changeset's `Texts` section, and the one edit form a stored text is made with (A-645's derived per-path read form
//! on A-767; the interface agreed with w-hg and w-store, inbox `*-per-path-read-2026-11-20`).
//!
//! **What it holds.** One entry per path the changeset touched, in the work's order: what the landing already knows of
//! each version it kept, so no read rebuilds a text to name it (w-hg's ask: the intake rebuilds every text to check it,
//! so its identity is written down then, never derived again). Each entry: the path's bytes (a tool's own path, bytes as
//! Mercurial and git keep them; a tool's own logs ride as paths no tracked file can have, Mercurial's `\0changelog` and
//! `\0manifest`); the tool's id of the version (Mercurial's node, git's blob id, Subversion's node-revision; may be
//! empty); the full text's identity (BLAKE3 of its bytes) and length; the full text its edit is against, absent for a
//! whole; and the edit's or whole's place in the landed changeset: a payload section's identity, an offset into it and a
//! length, read with `Store::piece`.
//!
//! **The edit form**, one for every tool: Mercurial's hunk list (`mdiff`/`mpatch`), each hunk a big-endian start, end and
//! length, then that many bytes, replacing the base's bytes `start..end`, the hunks in order and not overlapping. It is
//! the simplest edit that needs no source windows, and git's copy-and-insert deltas and Subversion's svndiff windows
//! convert to it without a diff. [`apply_into`] makes a text of a base and an edit.
//!
//! **The encoding** (all integers little-endian, as the log's): the entry count (`u64`), then each entry: the path and
//! the tool id, each a `u64` length and its bytes; the text's identity (32) and length (`u64`); a mark byte (0 absent, 1
//! present) and the base's identity (32) when present; the place's payload identity (32), offset and length (`u64`
//! each). Decoding refuses, typed ([`TextsRefused`]), never a panic: every count and length checked against the bytes
//! that remain before anything is allocated, a mark of no kind, and bytes after the last entry.
//!
//! **A place's form** (goal 93, main's ruling (b) of 2026-11-25: content kept once, on arrival, in the form a stream
//! sends it). Marks 2 and 3 are 0 and 1 for a place holding a Mercurial revlog chunk ([`Form::Chunk`]) rather than the
//! bytes as they are; no store before wrote them, so every row and section written before reads as it was. The form is
//! named by the mark, never by the place's first byte, which for a raw text may be any byte a chunk's type is (`u`, `x`,
//! `(`, NUL). A chunk is read through the process's chunk decoder, which the store cannot build and its daemon installs
//! ([`install_chunk_decoder`], Mercurial's own reader), within its text's length ([`StoreError::Undecodable`] past it);
//! with none installed it is refused [`StoreError::NoChunkDecoder`], never read as raw.

use std::fmt;

use crate::staging::{Identity, Staging};
use crate::store::{Store, StoreError};

/// Format: the bytes of a count, a length or an offset.
const LONG: usize = 8;
/// Format: the bytes of an identity.
const IDENTITY: usize = 32;
/// Format: the mark of an absent base, the place holding its bytes as they are.
const ABSENT: u8 = 0;
/// Format: the mark of a present base, the place holding its bytes as they are.
const PRESENT: u8 = 1;
/// Format: the mark of an absent base, the place holding a revlog chunk ([`Form::Chunk`]; goal 93, main's ruling (b) of
/// 2026-11-25). A mark no store before it wrote, so a row or a section written before reads as it was.
const ABSENT_CHUNK: u8 = 2;
/// Format: the mark of a present base, the place holding a revlog chunk ([`ABSENT_CHUNK`]'s).
const PRESENT_CHUNK: u8 = 3;
/// Shape: the most a coalesced read of places reads, as a multiple of the bytes its places ask ([`Store::places_bytes`]):
/// the gaps between them (in a changegroup, each chunk's header before its delta) at most as many bytes as the places,
/// so one read stands for many and never reads more than double what was asked.
const COALESCED_SPAN_TIMES: u64 = 2;
/// Format: the fewest bytes an entry takes: the path's and the tool id's lengths, the identity and length, the mark,
/// and the place.
const ENTRY_FEWEST: usize = LONG + LONG + IDENTITY + LONG + 1 + IDENTITY + LONG + LONG;
/// Format: a hunk's head: start, end and length, each a big-endian `u32` (Mercurial's `mpatch`).
const HUNK_HEAD: usize = 12;

/// Where an edit or a whole lies in a landed changeset: a payload section by its identity, and a range of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
  /// The payload section's identity, as `Store::piece` reads it.
  pub payload: Identity,
  /// The first byte in that section.
  pub offset: u64,
  /// The bytes.
  pub len: u64,
}

/// Contiguous flat storage for a batch of places read in order ([`Store::places_bytes_flat`]):
/// one backing byte buffer plus `[start..end)` `u32` ranges, eliminating per-chunk `Vec<u8>`
/// allocations and cross-thread frees across the owner channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlatChunks {
  /// Contiguous chunk bytes in requested order.
  pub data: Vec<u8>,
  /// Per-chunk `[start..end)` offsets into `data`, each validated via `u32::try_from`.
  pub ranges: Vec<core::ops::Range<u32>>,
}

impl FlatChunks {
  /// Number of chunks stored in this flat batch.
  pub fn len(&self) -> usize {
    self.ranges.len()
  }

  /// Whether this flat batch contains zero chunks.
  pub fn is_empty(&self) -> bool {
    self.ranges.is_empty()
  }

  /// Returns the byte slice of chunk `index`, or `None` if out of bounds.
  pub fn get(&self, index: usize) -> Option<&[u8]> {
    let range = self.ranges.get(index)?;
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    self.data.get(start..end)
  }

  /// Converts this flat batch into individual `Vec<u8>` buffers.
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

/// Splits `places` into maximal contiguous sub-ranges whose total `sum(place.len)` fits within
/// `max_bytes.min(u64::from(u32::MAX))`, so callers can request flat `u32`-indexed batches cleanly
/// without overflowing `u32` offsets or exceeding caller admission room.
///
/// # Errors
/// [`StoreError::Sizing`] if any single place alone exceeds the effective byte ceiling.
pub fn split_flat_places(
  places: &[Place],
  max_bytes: u64,
) -> Result<Vec<core::ops::Range<usize>>, StoreError> {
  let cap = max_bytes.min(u64::from(u32::MAX));
  let mut batches = Vec::new();
  let mut start = 0usize;
  while start < places.len() {
    let mut end = start;
    let mut total = 0u64;
    while let Some(place) = places.get(end) {
      if place.len > cap {
        return Err(StoreError::Sizing("a place past flat buffer bound"));
      }
      let next_total = total.checked_add(place.len);
      let fits = next_total.is_some_and(|sum| sum <= cap);
      if end > start && !fits {
        break;
      }
      total = next_total.ok_or(StoreError::Sizing("places batch past flat buffer bound"))?;
      end = end.saturating_add(1);
    }
    batches.push(start..end);
    start = end;
  }
  Ok(batches)
}

/// How a place holds a text's whole or its edit (goal 93, main's ruling (b) of 2026-11-25: content kept once, on arrival,
/// in the form a stream sends it). Named by the mark its entry and its row carry ([`ABSENT_CHUNK`]), never guessed from
/// its bytes: a raw text may begin with any byte a chunk's type is (`u`, `x`, `(`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Form {
  /// The bytes as they are: every place before the ruling, and Subversion's and git's.
  #[default]
  Raw,
  /// A Mercurial revlog chunk, its type its first byte (`u` stored as it is, a NUL the bytes as they are, `x` zlib, `(`
  /// zstd), read through the process's chunk decoder ([`install_chunk_decoder`]).
  Chunk,
}

/// The mark of a base and a form.
fn mark_of(base: bool, form: Form) -> u8 {
  match (base, form) {
    (false, Form::Raw) => ABSENT,
    (true, Form::Raw) => PRESENT,
    (false, Form::Chunk) => ABSENT_CHUNK,
    (true, Form::Chunk) => PRESENT_CHUNK,
  }
}

/// The base's presence and the form a mark names; none for a mark of no kind.
fn of_mark(mark: u8) -> Option<(bool, Form)> {
  match mark {
    ABSENT => Some((false, Form::Raw)),
    PRESENT => Some((true, Form::Raw)),
    ABSENT_CHUNK => Some((false, Form::Chunk)),
    PRESENT_CHUNK => Some((true, Form::Chunk)),
    _ => None,
  }
}

/// A revlog chunk's decoder: `stored`, a chunk as a revlog keeps it, made into the bytes it holds, at most `most` of
/// them; none where it does not decode or makes more. The store cannot build one (its tool's codec lives in the tool's
/// crate), so its caller installs one ([`install_chunk_decoder`]), the pattern of `slates-ipc`'s seal.
pub type ChunkDecoder = fn(stored: &[u8], most: u64) -> Option<Vec<u8>>;

/// The process's chunk decoder, once installed.
static CHUNK_DECODER: std::sync::OnceLock<ChunkDecoder> = std::sync::OnceLock::new();

/// Installs the process's chunk decoder (once; a later install is refused, false). With none installed, a place held as a
/// chunk is refused [`StoreError::NoChunkDecoder`], never read as raw.
pub fn install_chunk_decoder(decoder: ChunkDecoder) -> bool {
  CHUNK_DECODER.set(decoder).is_ok()
}

/// One version a changeset kept of one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEntry {
  /// The path, as its tool keeps it.
  pub path: Vec<u8>,
  /// The tool's id of the version; may be empty.
  pub tool_id: Vec<u8>,
  /// The full text's identity.
  pub text: Identity,
  /// The full text's length.
  pub len: u64,
  /// The full text the edit is against; none for a whole.
  pub base: Option<Identity>,
  /// Where the edit or the whole lies.
  pub place: Place,
  /// How the place holds it.
  pub form: Form,
}

/// Why a `Texts` section, or an edit, was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextsRefused {
  /// The bytes end before what they declare.
  Truncated,
  /// A count or a length past what the bytes that remain could hold.
  Count,
  /// A mark of no kind.
  Mark(u8),
  /// Bytes after the last entry.
  Trailing,
  /// An edit's hunk out of order, past its base, or whose bytes run past the edit.
  Hunk,
  /// An edit that makes a text of another length than its entry names.
  Length,
}

impl fmt::Display for TextsRefused {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Truncated => f.write_str("a texts section ends before what it declares"),
      Self::Count => f.write_str("a texts section's count or length past its bytes"),
      Self::Mark(byte) => write!(f, "a texts section's mark {byte} of no kind"),
      Self::Trailing => f.write_str("bytes after a texts section's last entry"),
      Self::Hunk => f.write_str("an edit's hunk out of order or past its base"),
      Self::Length => f.write_str("an edit that makes a text of another length"),
    }
  }
}

impl std::error::Error for TextsRefused {}

/// The section's bytes of `entries`, in order: [`COUNT_BYTES`] of their count ([`put_count`]), then each entry
/// ([`put_entry`]), reserved once at the section's length.
pub fn encode(entries: &[TextEntry]) -> Vec<u8> {
  let len = entries.iter().fold(COUNT_BYTES, |sum, entry| {
    sum.saturating_add(entry_len(entry))
  });
  let mut out = Vec::with_capacity(len);
  put_count(&mut out, entries.len());
  for entry in entries {
    put_entry(&mut out, entry);
  }
  out
}

/// Format: the bytes of a section's count of entries, its first.
pub const COUNT_BYTES: usize = LONG;

/// Appends a section's count of entries ([`encode`]'s first bytes): what a writer that encodes a section an entry at a
/// time ([`put_entry`]) begins with.
pub fn put_count(out: &mut Vec<u8>, count: usize) {
  put_long(out, to_u64(count));
}

/// The bytes [`put_entry`] writes for `entry`, exactly.
pub fn entry_len(entry: &TextEntry) -> usize {
  entry_bytes(entry.path.len(), entry.tool_id.len(), entry.base.is_some())
}

/// The bytes [`put_entry`] writes for an entry of a path of `path` bytes and a tool id of `tool_id`, with a base where
/// `based`: [`entry_len`] for a writer that measures a section before it makes its entries.
pub fn entry_bytes(path: usize, tool_id: usize, based: bool) -> usize {
  ENTRY_FEWEST
    .saturating_add(path)
    .saturating_add(tool_id)
    .saturating_add(if based { IDENTITY } else { 0 })
}

/// Appends `entry`'s bytes, as [`encode`] writes each entry: a writer that encodes a section an entry at a time (A-920:
/// a Subversion landing's 9,000 entries, 998 KB, encoded whole in one step, 1.9 ms debug) writes the section's bytes
/// [`encode`] would.
pub fn put_entry(out: &mut Vec<u8>, entry: &TextEntry) {
  put_bytes(out, &entry.path);
  put_bytes(out, &entry.tool_id);
  out.extend_from_slice(&entry.text);
  put_long(out, entry.len);
  out.push(mark_of(entry.base.is_some(), entry.form));
  if let Some(base) = &entry.base {
    out.extend_from_slice(base);
  }
  out.extend_from_slice(&entry.place.payload);
  put_long(out, entry.place.offset);
  put_long(out, entry.place.len);
}

/// The entries `bytes` hold.
///
/// # Errors
/// Each [`TextsRefused`] of the encoding, by kind (the module docs).
pub fn decode(bytes: &[u8]) -> Result<Vec<TextEntry>, TextsRefused> {
  let mut reader = Reader { rest: bytes };
  let count = usize::try_from(reader.long()?).map_err(|_| TextsRefused::Count)?;
  if count
    .checked_mul(ENTRY_FEWEST)
    .is_none_or(|needed| needed > reader.rest.len())
  {
    return Err(TextsRefused::Count);
  }
  let mut entries = Vec::with_capacity(count);
  for _ in 0..count {
    let path = reader.bytes()?.to_vec();
    let tool_id = reader.bytes()?.to_vec();
    let text = reader.identity()?;
    let len = reader.long()?;
    let mark = reader.byte()?;
    let (present, form) = of_mark(mark).ok_or(TextsRefused::Mark(mark))?;
    let base = if present {
      Some(reader.identity()?)
    } else {
      None
    };
    let place = Place {
      payload: reader.identity()?,
      offset: reader.long()?,
      len: reader.long()?,
    };
    entries.push(TextEntry {
      path,
      tool_id,
      text,
      len,
      base,
      place,
      form,
    });
  }
  if !reader.rest.is_empty() {
    return Err(TextsRefused::Trailing);
  }
  Ok(entries)
}

/// The text `edit` (a hunk list) makes of `base`, written over `out`: emptied, then filled, grown only where its
/// capacity falls short. `len` is the length the text must have, checked before a byte is written.
///
/// # Errors
/// [`TextsRefused::Hunk`] for a hunk out of order, past the base, or whose bytes run past the edit;
/// [`TextsRefused::Length`] for an edit that makes another length than `len`. `out` then holds nothing of the text.
pub fn apply_into(
  base: &[u8],
  edit: &[u8],
  len: u64,
  out: &mut Vec<u8>,
) -> Result<(), TextsRefused> {
  // The length first, from the hunks alone, so nothing is written for an edit that does not hold together.
  let mut made = 0u64;
  let mut last = 0u64;
  let mut rest = edit;
  while !rest.is_empty() {
    let (start, end, data, after) = hunk(rest)?;
    if start < last || end < start || end > to_u64(base.len()) {
      return Err(TextsRefused::Hunk);
    }
    made = made
      .checked_add(start.checked_sub(last).ok_or(TextsRefused::Hunk)?)
      .and_then(|made| made.checked_add(to_u64(data.len())))
      .ok_or(TextsRefused::Hunk)?;
    last = end;
    rest = after;
  }
  made = made
    .checked_add(
      to_u64(base.len())
        .checked_sub(last)
        .ok_or(TextsRefused::Hunk)?,
    )
    .ok_or(TextsRefused::Hunk)?;
  if made != len {
    return Err(TextsRefused::Length);
  }
  out.clear();
  out.reserve_exact(usize::try_from(len).map_err(|_| TextsRefused::Length)?);
  let mut last = 0usize;
  let mut rest = edit;
  while !rest.is_empty() {
    let (start, end, data, after) = hunk(rest)?;
    let (start, end) = (index(start)?, index(end)?);
    out.extend_from_slice(base.get(last..start).ok_or(TextsRefused::Hunk)?);
    out.extend_from_slice(data);
    last = end;
    rest = after;
  }
  out.extend_from_slice(base.get(last..).ok_or(TextsRefused::Hunk)?);
  Ok(())
}

/// A hunk read from an edit: its start, end and bytes, and the edit's bytes after it.
type HunkParts<'e> = (u64, u64, &'e [u8], &'e [u8]);

/// The next hunk of `edit`: its start, end and bytes, and what follows it.
fn hunk(edit: &[u8]) -> Result<HunkParts<'_>, TextsRefused> {
  let (head, rest) = edit.split_at_checked(HUNK_HEAD).ok_or(TextsRefused::Hunk)?;
  // Derived: a hunk's head is three big-endian u32 words (start, end, length), each a u32's width in turn.
  const WORD: usize = size_of::<u32>();
  let field = |n: usize| -> Result<u64, TextsRefused> {
    let at = n.saturating_mul(WORD);
    let bytes: [u8; WORD] = head
      .get(at..at.saturating_add(WORD))
      .and_then(|bytes| bytes.try_into().ok())
      .ok_or(TextsRefused::Hunk)?;
    Ok(u64::from(u32::from_be_bytes(bytes)))
  };
  let (start, end, len) = (field(0)?, field(1)?, field(2)?);
  let (data, after) = rest
    .split_at_checked(index(len)?)
    .ok_or(TextsRefused::Hunk)?;
  Ok((start, end, data, after))
}

/// A hunk's position as an index.
fn index(value: u64) -> Result<usize, TextsRefused> {
  usize::try_from(value).map_err(|_| TextsRefused::Hunk)
}

/// A length as the encoding's `u64`.
fn to_u64(len: usize) -> u64 {
  u64::try_from(len).unwrap_or(u64::MAX)
}

/// Appends a `u64`.
fn put_long(out: &mut Vec<u8>, value: u64) {
  out.extend_from_slice(&value.to_le_bytes());
}

/// Appends a length and its bytes.
fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
  put_long(out, to_u64(bytes.len()));
  out.extend_from_slice(bytes);
}

/// The section's bytes, read from the front.
struct Reader<'b> {
  rest: &'b [u8],
}

impl<'b> Reader<'b> {
  fn take(&mut self, count: usize) -> Result<&'b [u8], TextsRefused> {
    let (taken, rest) = self
      .rest
      .split_at_checked(count)
      .ok_or(TextsRefused::Truncated)?;
    self.rest = rest;
    Ok(taken)
  }

  fn byte(&mut self) -> Result<u8, TextsRefused> {
    self
      .take(1)?
      .first()
      .copied()
      .ok_or(TextsRefused::Truncated)
  }

  fn long(&mut self) -> Result<u64, TextsRefused> {
    let bytes: [u8; LONG] = self
      .take(LONG)?
      .try_into()
      .map_err(|_| TextsRefused::Truncated)?;
    Ok(u64::from_le_bytes(bytes))
  }

  fn identity(&mut self) -> Result<Identity, TextsRefused> {
    self
      .take(IDENTITY)?
      .try_into()
      .map_err(|_| TextsRefused::Truncated)
  }

  fn bytes(&mut self) -> Result<&'b [u8], TextsRefused> {
    let len = usize::try_from(self.long()?).map_err(|_| TextsRefused::Count)?;
    if len > self.rest.len() {
      return Err(TextsRefused::Count);
    }
    self.take(len)
  }
}

/// Format: the text table's tag: a repository's text by its identity to how it is made.
const TEXTS: u8 = b'T';
/// Format: the path history table's tag: a repository's path (by BLAKE3 of its bytes) and a sequence to the text it kept.
const HISTORY: u8 = b'H';
/// Format: the bytes of a repository's id (A-515's 128 bits, big-endian in a key so a repository's rows are one range).
const REPOSITORY: usize = 16;
/// Format: a text row's key: the tag, the repository, the text's identity.
const TEXT_KEY_BYTES: usize = 1 + REPOSITORY + IDENTITY;
/// Format: a text row's value: the sequence, the length, the base's mark and identity, the place.
const TEXT_VALUE_BYTES: usize = LONG + LONG + 1 + IDENTITY + IDENTITY + LONG + LONG;
/// Format: the bytes of an entry's place in its changeset's `Texts` section, a big-endian `u32` in a key (a section holds
/// at most `u32::MAX` entries, refused past it).
const ORDINAL: usize = 4;
/// Format: a history row's key: the tag, the repository, the path's BLAKE3, the sequence and the entry's place in the
/// changeset's section (each big-endian, so in order: a push's several versions of one path are each a row).
const HISTORY_KEY_BYTES: usize = 1 + REPOSITORY + IDENTITY + LONG + ORDINAL;
/// Format: the keepers table's tag: each changeset that kept a repository's text, by the text, so a forgotten
/// changeset's `T` and `I` rows go to another keeper of the same text ([`forget_rows`]), whatever its path.
const KEEPERS: u8 = b'K';
/// Format: a keeper row's key: the tag, the repository, the text's identity, the sequence and the entry's place in its
/// changeset's section (each big-endian, so a text's keepers are one range, oldest first). Its value is empty.
const KEEPER_KEY_BYTES: usize = 1 + REPOSITORY + IDENTITY + LONG + ORDINAL;
/// Format: where a keeper row's key holds its sequence: past its tag, its repository and its text's identity.
const KEEPER_SEQUENCE_AT: usize = 1 + REPOSITORY + IDENTITY;
/// Format: the tool id table's tag: a repository's version of a path by its tool's id (Mercurial's node), to the version
/// as it landed: its text's identity and its own row (its base is a version of the same path, as a revlog's is).
const TOOLS: u8 = b'I';
/// Format: a tool id row's key before the id: the tag, the repository, the path's BLAKE3 (the id's bytes follow).
const TOOL_KEY_FIXED: usize = 1 + REPOSITORY + IDENTITY;
/// Format: a tool id row's value: the text's identity followed by its [`TextRow`].
const TOOL_VALUE_BYTES: usize = IDENTITY + TEXT_VALUE_BYTES;
/// Format: mantle branch leaf entry framing per row beyond its key suffix and value bytes:
/// 2-byte slot + 4-byte head + 2-byte suffix len + 1-byte op + 2-byte value len (`LEAST_ENTRY`).
const LEAF_ENTRY_FRAMING: usize = 2 + 4 + 2 + 1 + 2;

/// Derived: maximum `I` rows that fit in one engine leaf page of `page_size` bytes for tool ids
/// averaging `avg_id_bytes` bytes (prefix-compressed against [`TOOL_KEY_FIXED`]):
/// `page_size / (LEAF_ENTRY_FRAMING + TOOL_VALUE_BYTES + avg_id_bytes)`, floored at 1.
fn tool_rows_per_leaf(page_size: usize, avg_id_bytes: usize) -> usize {
  let entry_bytes = LEAF_ENTRY_FRAMING
    .saturating_add(TOOL_VALUE_BYTES)
    .saturating_add(avg_id_bytes);
  page_size.checked_div(entry_bytes).unwrap_or(1).max(1)
}

/// Derived: whether `stats` shows a sparse key distribution where finishing remaining asks via
/// Bloom-filtered point lookups (`ShardDb::get`) beats continuing prefix scans (`ShardDb::scan`):
/// - Always switch if the page coalesced at most one distinct ask (`matched_unique <= 1`).
/// - When `trunk_opened == 0`, every scanned row lives in the hash-indexed memtable (`HashMem`),
///   where point lookups probe one slot with no leaf-page amortization (`scanned > matched_unique`).
/// - When `trunk_opened > 0`, starting a scan page reads `trunk_opened` landing leaf pages (one
///   per open branch, without Bloom filtering) plus `scanned / rows_per_leaf` sequential pages,
///   whereas Bloom-filtered point lookups read at most one leaf page per matched ask; multiplying
///   by `rows_per_leaf` avoids integer truncation:
///   `trunk_opened * rows_per_leaf + scanned > matched_unique * rows_per_leaf`.
fn is_sparse_scan(
  stats: PageStats,
  page_size: usize,
  avg_id_bytes: usize,
  trunk_opened: u64,
) -> bool {
  if stats.matched_unique <= 1 {
    return true;
  }
  if trunk_opened == 0 {
    return stats.scanned > stats.matched_unique;
  }
  let rows_per_leaf = tool_rows_per_leaf(page_size, avg_id_bytes);
  let opened = usize::try_from(trunk_opened).unwrap_or(usize::MAX);
  let scan_cost = opened
    .saturating_mul(rows_per_leaf)
    .saturating_add(stats.scanned);
  let point_cost = stats.matched_unique.saturating_mul(rows_per_leaf);
  scan_cost > point_cost
}

/// How a landed text is made ([`Store::text_row`]): the changeset that kept it, its length, its edit's base (none for a
/// whole), and where the edit or the whole lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextRow {
  /// The changeset's sequence in its repository.
  pub sequence: u64,
  /// The full text's length.
  pub len: u64,
  /// The full text the edit is against; none for a whole.
  pub base: Option<Identity>,
  /// Where the edit or the whole lies.
  pub place: Place,
  /// How the place holds it.
  pub form: Form,
}

/// Packs up to the first [`LONG`] bytes of `id` into a big-endian `u64` (zero-padded on the right).
/// Monotonic with lexicographic byte order (`prefix(a) < prefix(b) => a < b`), resolving almost
/// every random hash comparison in a single register compare without chasing heap pointers.
fn tool_id_prefix(id: &[u8]) -> u64 {
  let mut bytes = [0u8; LONG];
  let take = id.len().min(LONG);
  if let (Some(dst), Some(src)) = (bytes.get_mut(..take), id.get(..take)) {
    dst.copy_from_slice(src);
  }
  u64::from_be_bytes(bytes)
}

/// The ids a [`Store::texts_by_tools`] ask names, with their `(prefix, place)` pairs in key order.
struct Asked<'a> {
  /// The ids, as asked.
  tool_ids: &'a [Vec<u8>],
  /// Their `(prefix, place)` pairs, in the ids' key order.
  order: &'a [(u64, usize)],
}

impl Asked<'_> {
  /// The `at`th id in key order.
  fn id(&self, at: usize) -> Option<&[u8]> {
    let (_, place) = *self.order.get(at)?;
    self.tool_ids.get(place).map(Vec::as_slice)
  }
}

/// One asked tool id's answer: the version a page held for it, or `None` while no page has.
type AskedVersion = Option<(Identity, TextRow)>;

/// Key-shape summary of a sorted [`Asked`] batch, computed once to size scratch buffers and derive
/// [`tool_rows_per_leaf`] from the batch's actual tool id lengths.
#[derive(Clone, Copy, Debug)]
struct BatchKeyShape {
  unique: usize,
  max_id_len: usize,
  avg_id_len: usize,
}

/// Computes distinct key count, maximum id length, and mean id length across sorted `asked`.
fn batch_key_shape(asked: &Asked<'_>) -> BatchKeyShape {
  let mut unique = 0usize;
  let mut max_id_len = 0usize;
  let mut total_id_bytes = 0usize;
  let mut prev: Option<&[u8]> = None;
  for at in 0..asked.order.len() {
    let Some(id) = asked.id(at) else {
      continue;
    };
    if prev != Some(id) {
      unique = unique.saturating_add(1);
      max_id_len = max_id_len.max(id.len());
      total_id_bytes = total_id_bytes.saturating_add(id.len());
      prev = Some(id);
    }
  }
  let avg_id_len = total_id_bytes.checked_div(unique).unwrap_or(0);
  BatchKeyShape {
    unique,
    max_id_len,
    avg_id_len,
  }
}

/// Per-page density counts returned by [`found_in_page`].
#[derive(Clone, Copy, Debug, Default)]
struct PageStats {
  scanned: usize,
  matched_unique: usize,
  skipped_unique: usize,
}

/// Sorts `(tool_id_prefix, place)` pairs in lexicographic key order without allocating a merge
/// buffer; equal prefixes fall back to full byte comparisons.
fn sort_tool_order(tool_ids: &[Vec<u8>]) -> Vec<(u64, usize)> {
  let mut order: Vec<(u64, usize)> = tool_ids
    .iter()
    .enumerate()
    .map(|(place, id)| (tool_id_prefix(id), place))
    .collect();
  order.sort_unstable_by(|a, b| {
    a.0
      .cmp(&b.0)
      .then_with(|| tool_ids.get(a.1).cmp(&tool_ids.get(b.1)))
  });
  order
}

/// Advances `*at` past every asked id satisfying `pred`, returning how many distinct ids were
/// skipped (identical consecutive ids are never split across calls).
fn skip_asked_while(asked: &Asked<'_>, at: &mut usize, pred: impl Fn(&[u8]) -> bool) -> usize {
  let mut skipped = 0usize;
  let mut prev: Option<&[u8]> = None;
  while let Some(id) = asked.id(*at) {
    if !pred(id) {
      break;
    }
    if prev != Some(id) {
      skipped = skipped.saturating_add(1);
      prev = Some(id);
    }
    *at = at.saturating_add(1);
  }
  skipped
}

/// Writes `version` into every slot of `found` whose sorted ask equals `tool_id`, advancing `*at`.
fn fill_matching_slots(
  asked: &Asked<'_>,
  at: &mut usize,
  tool_id: &[u8],
  version: (Identity, TextRow),
  found: &mut [AskedVersion],
) {
  while asked.id(*at) == Some(tool_id) {
    if let Some(slot) = asked
      .order
      .get(*at)
      .and_then(|&(_, place)| found.get_mut(place))
    {
      *slot = Some(version);
    }
    *at = at.saturating_add(1);
  }
}

/// Writes each version a page's `rows` (keys under `start`, in key order) holds for an asked id into `found` at the
/// id's place, advancing `at` strictly past every asked id `<=` the final scanned row. Returns
/// [`PageStats`] counting inspected rows, distinct matched asks, and distinct absent asks passed.
fn found_in_page(
  rows: &mantle_engine::rows::Rows,
  start: &[u8],
  (asked, at): (&Asked<'_>, &mut usize),
  found: &mut [AskedVersion],
) -> Result<PageStats, StoreError> {
  let mut stats = PageStats::default();
  for (key, value) in rows.iter() {
    let Some(tool_id) = key.strip_prefix(start) else {
      continue;
    };
    let skipped = skip_asked_while(asked, at, |id| id < tool_id);
    stats.skipped_unique = stats.skipped_unique.saturating_add(skipped);
    if asked.id(*at) == Some(tool_id) {
      let version = decode_tool_value(value)?;
      stats.matched_unique = stats.matched_unique.saturating_add(1);
      fill_matching_slots(asked, at, tool_id, version, found);
    }
    stats.scanned = stats.scanned.saturating_add(1);
  }
  Ok(stats)
}

/// What a [`TextCache`] holds, as a memory status reports it (goal 93, main's ruling of 2026-11-25: after hg's 57k push
/// the cache's chunks held 32 MB live, and nothing reported why): the bytes its chunks reserve, its bound, and the
/// walks in flight that hold the bound up, with their texts' bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextCacheFigures {
  /// The bytes the chunks hold reserved.
  pub reserved: u64,
  /// The most bytes the chunks may hold now.
  pub bound: u64,
  /// The walks in flight: texts a read began and has not read to their end.
  pub walks: u64,
  /// Their texts' bytes.
  pub walk_bytes: u64,
  /// The bytes its index holds reserved: the texts map's and the order queue's capacity, an entry's bytes each.
  pub index: u64,
}

/// Whole texts made from their chains, by identity, the least lately read out first, bounded in bytes; and what the
/// reads did, the red tests' non-vacuity counters.
///
/// **The bound, from the work (goal 93; main 01a20182's rulings of 2026-11-23).** A read needs one text: the one it
/// lends, walked a piece a request ([`crate::store::PIECE_BYTES`]) until a piece reaches its end. So a cache made for
/// `reads` callers ([`TextCache::for_reads`], the owner's room for waiting requests) holds the texts whose walks are in
/// flight (at most `reads` of them), and besides them the larger of one chunk and the text the read lends: the finished
/// texts the newest chunk still holds, which is where the next version of a path a clone streams in order finds the one
/// before, its chain walk's stop. With no walk in flight it holds at most that chunk, so a cache whose reads have ended
/// holds no more than one. Until 2026-11-23 the bound grew to the longest chain a read had made (360 MB of chunks at the
/// end of a push of Mercurial's history), and then to the distinct texts the last `reads` reads lent, which on CI's
/// runner is hundreds: 646 MB of chunks resident after push-all and after idle (arena-13, CI 45193998198). A chain is made through the cache's own two buffers now, so it needs none
/// held, and a text past the bound is lent from the buffer it was made into. A cache made with a fixed bound
/// ([`TextCache::new`]) keeps it.
///
/// The texts lie in chunks of the mapped allocation's floor, laid end to end, the oldest chunk given back whole (goal 93;
/// A-861's rule for git's objects read lately, applied to the store's texts). Kept as a buffer each, the texts a push of
/// Mercurial's own history made passed through the system allocator one by one, freed oldest first as newer came: 83% of
/// the push's bytes under the floor that lived a second or more, 195 MB still held at its end
/// (`crates/server/tests/hg_push_lifetimes.rs`), the blocks glibc keeps. Each chunk takes the mapped path, so its going
/// gives its pages back to the OS; a text a chunk long or longer is a chunk of its own. A chain is made through two
/// buffers the cache keeps and reuses (`base`, `next`), so a chunk given back while the chain is made loses nothing the
/// next edit needs; held by `tests/text_cache_heap.rs`.
///
/// **The index is in the bound** (goal 93, main's 57k rerun at c207c9f81: the chunks at their 1 MiB bound while
/// 35,951,082 bytes stayed live under the keep and 10,827,585 in the texts map). A text laid costs its chunk an index
/// entry's bytes beside its own ([`INDEX_ENTRY_BYTES`]), so a chunk of tiny texts, or of texts read again from older
/// chunks, fills and goes with its entries; and the index is shrunk once it stands [`INDEX_SLACK`] times past what it
/// holds, so a bound that fell gives back what the higher one grew
/// (`a_cache_of_tiny_texts_holds_its_index_within_its_bound`: 12,304,632 bytes grown for 100,000 texts of 8 B against a
/// 1 MiB bound; now 131,872).
#[derive(Debug)]
pub struct TextCache {
  /// Where each text held lies: its chunk's number and its range there. A hash table, which once grown to the texts a
  /// bound holds allocates nothing as they come and go.
  texts: std::collections::HashMap<Identity, Lent>,
  /// The chunks, oldest first.
  chunks: std::collections::VecDeque<Chunk>,
  /// The texts held, oldest first, each with its chunk's number.
  order: std::collections::VecDeque<(Identity, u64)>,
  /// The number of the oldest chunk: every chunk ever laid takes the next number, so a text whose chunk has gone is a
  /// miss by its number, never another text's bytes.
  first: u64,
  /// The bytes of the texts held.
  bytes: u64,
  /// The bytes the chunks hold reserved, what the bound is held to.
  reserved: u64,
  /// The most bytes the chunks may hold: fixed, or (with `reads`) derived from the last reads.
  bound: u64,
  /// The walks in flight the bound may hold, the owner's room for waiting requests; zero for a fixed bound.
  reads: usize,
  /// The texts whose walks are in flight, by identity, with their lengths: a piece read and its end not reached.
  walks: std::collections::HashMap<Identity, u64>,
  /// Those walks, oldest begun first, so a walk past `reads` (a caller gone mid-walk) is the one let go.
  walk_order: std::collections::VecDeque<Identity>,
  /// The bytes of the texts walked.
  walk_bytes: u64,
  /// Set while a walked text is laid again from a chunk being given back, so that laying gives back without laying
  /// again.
  relaying: bool,
  /// The text the last chain made, which `base` holds until the next is made.
  last_made: Option<Identity>,
  /// The base the chain's next edit is applied to, while a chain is made.
  base: Vec<u8>,
  /// The text the edit makes, while a chain is made.
  next: Vec<u8>,
  /// Texts made from their chains.
  pub made: u64,
  /// Texts let go at the bound: what shows a cache that filled and gave texts back (the bound's non-vacuity count).
  pub let_go: u64,
  /// Edits applied.
  pub edits: u64,
  /// Places read from the log or the staging.
  pub places: u64,
  /// The places read that held a revlog chunk and were decoded ([`Form::Chunk`]).
  pub decoded: u64,
  /// The most bytes one decode made: a read's decompression, bounded by its text's length (goal 93, main's ruling (b),
  /// its condition (1): counted most a read).
  pub decoded_most: u64,
  /// The changeset sequence numbers whose places contributed verified chain steps to this cache
  /// (`Store::make_chain_step`); a cache shared across repositories deduplicates equal sequence
  /// numbers across repositories.
  pub changesets: std::collections::BTreeSet<u64>,
  /// The chunks laid on fresh memory (a fresh mapping of the allocator's floor each, its pages faulted in): goal 93,
  /// main's churn ruling of 2026-11-25 (hg's 57k push mapped 4.5 GB of them, 80.9% of its mapped churn).
  pub chunks_mapped: u64,
}

/// One chunk of [`TextCache`]'s: its texts' bytes, laid end to end within the room it was reserved with.
#[derive(Debug)]
struct Chunk {
  /// The texts' bytes.
  bytes: Vec<u8>,
  /// Whether it holds one text taken whole, which nothing else is laid after.
  whole: bool,
  /// What its texts cost against its room: their bytes, and an index entry's ([`INDEX_ENTRY_BYTES`]) for each text laid
  /// in it, so a chunk of tiny texts fills by its index too and goes, and its entries with it.
  charged: usize,
}

/// Derived: the bytes a text laid in a [`TextCache`] costs its index beside its own bytes: its entry in the texts map
/// (its identity and where it lies, and hashbrown's control byte) and in the order queue (its identity and its chunk's
/// number). Counted against the chunk it is laid in, so the bound holds the index as well as the texts (goal 93, main's
/// 57k rerun at c207c9f81: the cache's texts held its 1 MiB bound while about 46.8 MB of its index stayed live).
const INDEX_ENTRY_BYTES: usize =
  size_of::<(Identity, Lent)>() + size_of::<u8>() + size_of::<(Identity, u64)>();

/// Derived: how far past what it holds the cache's index may stand before it is shrunk: two doublings, the index's
/// capacity growing by doubling, so one doubling of headroom stays after a shrink and a cache that fills and empties by
/// less than half never reallocates its index.
const INDEX_SLACK: usize = 4;

/// Where a held text's bytes lie: its chunk's number, and its range there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lent {
  /// The chunk's number ([`TextCache::first`]).
  chunk: u64,
  /// Where its bytes begin in the chunk.
  at: usize,
  /// Their length.
  len: usize,
}

impl TextCache {
  /// A cache holding at most `bound` bytes of texts.
  pub fn new(bound: u64) -> Self {
    Self {
      texts: std::collections::HashMap::new(),
      chunks: std::collections::VecDeque::new(),
      order: std::collections::VecDeque::new(),
      first: 0,
      bytes: 0,
      reserved: 0,
      bound,
      reads: 0,
      walks: std::collections::HashMap::new(),
      walk_order: std::collections::VecDeque::new(),
      walk_bytes: 0,
      relaying: false,
      last_made: None,
      base: Vec::new(),
      next: Vec::new(),
      made: 0,
      let_go: 0,
      edits: 0,
      places: 0,
      decoded: 0,
      decoded_most: 0,
      changesets: std::collections::BTreeSet::new(),
      chunks_mapped: 0,
    }
  }

  /// The bytes of the texts held.
  pub fn held_bytes(&self) -> u64 {
    self.bytes
  }

  /// A cache for the reads of `reads` callers at once (the owner's room for waiting requests), its bound derived from
  /// them (the type's doc).
  ///
  /// Derived: bound = the bytes of the texts walked now (at most `reads` walks), rounded up to whole chunks (the mapped
  /// floor) + the larger of one chunk and the text the read lends: a walk holds its text until a piece reaches its end, and the newest chunk keeps
  /// the texts lately finished.
  pub fn for_reads(reads: usize) -> Self {
    let mut cache = Self::new(to_u64(slates_mem::large::floor()));
    cache.reads = reads;
    cache
  }

  /// The bytes the cache holds reserved for its texts.
  pub fn reserved_bytes(&self) -> u64 {
    self.reserved
  }

  /// The most bytes the cache may hold now.
  pub fn bound(&self) -> u64 {
    self.bound
  }

  /// What the cache holds now, as a memory status reports it ([`TextCacheFigures`]).
  pub fn figures(&self) -> TextCacheFigures {
    TextCacheFigures {
      reserved: self.reserved,
      bound: self.bound,
      walks: to_u64(self.walks.len()),
      walk_bytes: self.walk_bytes,
      index: to_u64(
        self
          .texts
          .capacity()
          .saturating_mul(size_of::<(Identity, Lent)>().saturating_add(size_of::<u8>()))
          .saturating_add(
            self
              .order
              .capacity()
              .saturating_mul(size_of::<(Identity, u64)>()),
          ),
      ),
    }
  }

  /// The text held under `identity`, if it is.
  pub fn get(&self, identity: &Identity) -> Option<&[u8]> {
    let lent = self.texts.get(identity)?;
    let index = usize::try_from(lent.chunk.checked_sub(self.first)?).ok()?;
    self
      .chunks
      .get(index)?
      .bytes
      .get(lent.at..lent.at.checked_add(lent.len)?)
  }

  /// The text `identity` as a read lends it: from the cache, or from the buffer the last chain was made into where the
  /// bound could not hold it.
  fn lent(&self, identity: &Identity) -> Option<&[u8]> {
    self
      .get(identity)
      .or_else(|| (self.last_made == Some(*identity)).then_some(self.base.as_slice()))
  }

  /// Records a read lending `identity` (`len` bytes) from `offset` as far as `reach` bytes, as the owner serves it a
  /// piece ([`crate::store::PIECE_BYTES`]) or a slice ([`Store::text_slice`]) at a time, or whole: its walk in flight
  /// until a read reaches the end, the bound derived again, the text moved to the newest chunk where it lies in an older
  /// one (so the least lately read go first), and the chunks past the bound given back.
  fn read(&mut self, identity: Identity, len: u64, (offset, reach): (u64, u64)) {
    if self.reads > 0 {
      let finished = offset.saturating_add(reach) >= len;
      if finished {
        if let Some(walked) = self.walks.remove(&identity) {
          self.walk_bytes = self.walk_bytes.saturating_sub(walked);
          self.walk_order.retain(|walking| *walking != identity);
        }
      } else if let std::collections::hash_map::Entry::Vacant(walk) = self.walks.entry(identity) {
        walk.insert(len);
        self.walk_order.push_back(identity);
        self.walk_bytes = self.walk_bytes.saturating_add(len);
        while self.walk_order.len() > self.reads {
          let Some(gone) = self.walk_order.pop_front() else {
            break;
          };
          if let Some(walked) = self.walks.remove(&gone) {
            self.walk_bytes = self.walk_bytes.saturating_sub(walked);
          }
        }
      }
      // The walked texts in whole chunks (a text shorter than a chunk holds a chunk while it is walked), and the larger
      // of a chunk and the text lent.
      let chunk = to_u64(slates_mem::large::floor()).max(1);
      let walked = self.walk_bytes.div_ceil(chunk).saturating_mul(chunk);
      self.bound = walked.saturating_add(len.max(chunk));
    }
    self.refresh(identity);
    self.make_room(0, false, Some(identity));
  }

  /// Moves `identity`'s text to the newest chunk where it lies in an older one and is shorter than a chunk.
  fn refresh(&mut self, identity: Identity) {
    let newest = self
      .first
      .saturating_add(to_u64(self.chunks.len()))
      .saturating_sub(1);
    let Some(lent) = self.texts.get(&identity).copied() else {
      return;
    };
    if lent.chunk == newest || lent.len >= self.chunk_len() {
      return;
    }
    let mut moved = std::mem::take(&mut self.next);
    moved.clear();
    if let Some(bytes) = self.get(&identity) {
      moved.extend_from_slice(bytes);
    }
    self.texts.remove(&identity);
    self.bytes = self.bytes.saturating_sub(to_u64(lent.len));
    self.keep(identity, &moved, None);
    self.next = moved;
  }

  /// A chunk's length: the mapped allocation's floor, so each is given back whole when it goes (`slates_mem::large`), or
  /// the bound where that is shorter.
  fn chunk_len(&self) -> usize {
    slates_mem::large::floor()
      .min(usize::try_from(self.bound).unwrap_or(usize::MAX))
      .max(1)
  }

  /// Keeps a copy of `text` under `identity`: laid in the newest chunk, or a chunk of its own when it is a chunk long or
  /// more, the oldest chunks given back until it fits. None kept where it alone passes the bound, or it is held already.
  fn keep(&mut self, identity: Identity, text: &[u8], protect: Option<Identity>) {
    if to_u64(text.len()) > self.bound || self.texts.contains_key(&identity) {
      return;
    }
    let cost = text.len().saturating_add(INDEX_ENTRY_BYTES);
    if text.len() >= self.chunk_len() {
      self.make_room(text.len(), false, protect);
      let mut whole = Vec::new();
      if whole.try_reserve_exact(text.len()).is_err() {
        return;
      }
      self.push_chunk(whole, true);
    } else {
      let room = self
        .chunks
        .back()
        .filter(|chunk| !chunk.whole)
        .map_or(0, |chunk| {
          chunk.bytes.capacity().saturating_sub(chunk.charged)
        });
      if room < cost {
        let len = self.chunk_len();
        // The chunk the room was made from, when it was an ordinary one of this length, laid again: no fresh mapping
        // faulted in and none unmapped (goal 93, main's churn ruling of 2026-11-25).
        let fresh = match self.make_room(len, true, protect) {
          Some(mut kept) => {
            kept.clear();
            kept
          }
          None => {
            let mut fresh = Vec::new();
            if fresh.try_reserve_exact(len).is_err() {
              return;
            }
            self.chunks_mapped = self.chunks_mapped.saturating_add(1);
            fresh
          }
        };
        self.push_chunk(fresh, false);
      }
    }
    let number = self
      .first
      .saturating_add(to_u64(self.chunks.len()))
      .saturating_sub(1);
    let Some(chunk) = self.chunks.back_mut() else {
      return;
    };
    let at = chunk.bytes.len();
    chunk.bytes.extend_from_slice(text);
    chunk.charged = chunk.charged.saturating_add(cost);
    self.order.push_back((identity, number));
    self.bytes = self.bytes.saturating_add(to_u64(text.len()));
    self.texts.insert(
      identity,
      Lent {
        chunk: number,
        at,
        len: text.len(),
      },
    );
  }

  /// Adds `bytes` as the newest chunk.
  fn push_chunk(&mut self, bytes: Vec<u8>, whole: bool) {
    self.reserved = self.reserved.saturating_add(to_u64(bytes.capacity()));
    self.chunks.push_back(Chunk {
      bytes,
      whole,
      charged: 0,
    });
  }

  /// Gives back the oldest chunks, whole, until `len` bytes more fit the bound, forgetting the texts laid in them; a text
  /// whose walk is in flight (or that matches `protect`, the text currently being lent by [`Self::read`]) is kept at the
  /// newest chunk so the caller's read and active walks never self-evict. Where `reusing` (the room is for a fresh chunk
  /// of `len` bytes, laid at once), the first ordinary chunk of that length given back is answered rather than unmapped,
  /// for the caller to lay again.
  fn make_room(&mut self, len: usize, reusing: bool, protect: Option<Identity>) -> Option<Vec<u8>> {
    let mut kept: Option<Vec<u8>> = None;
    // At most every chunk held now is visited: kept entries move to the back so a bound that cannot hold all walks ends
    // cleanly without looping.
    let mut passes = self.chunks.len();
    while self.reserved.saturating_add(to_u64(len)) > self.bound && passes > 0 {
      passes = passes.saturating_sub(1);
      let Some(oldest) = self.chunks.pop_front() else {
        return kept;
      };
      let number = self.first;
      self.first = self.first.saturating_add(1);
      self.reserved = self
        .reserved
        .saturating_sub(to_u64(oldest.bytes.capacity()));
      let kept_entries = self.take_chunk_kept_entries(number, protect);
      if let Some(evicted) = self.preserve_chunk_entries(oldest, kept_entries, protect)
        && reusing
        && kept.is_none()
        && is_reusable_ordinary_chunk(&evicted, len)
      {
        kept = Some(evicted.bytes);
      }
    }
    self.shrink_index();
    kept
  }

  /// Drains `order` entries belonging to popped chunk `number`, removing live entries from `texts`
  /// and returning those that must survive eviction (`protect` or active walks).
  fn take_chunk_kept_entries(
    &mut self,
    number: u64,
    protect: Option<Identity>,
  ) -> Vec<(Identity, Lent)> {
    let mut kept_entries = Vec::new();
    while let Some(&(identity, chunk)) = self.order.front()
      && chunk == number
    {
      self.order.pop_front();
      if let Some(lent) = self.texts.get(&identity).copied()
        && lent.chunk == number
      {
        self.bytes = self.bytes.saturating_sub(to_u64(lent.len));
        self.texts.remove(&identity);
        let keep_entry =
          protect == Some(identity) || (!self.relaying && self.walks.contains_key(&identity));
        if keep_entry {
          kept_entries.push((identity, lent));
        } else {
          self.let_go = self.let_go.saturating_add(1);
        }
      }
    }
    kept_entries
  }

  /// Rotates a kept dedicated (`whole`) chunk to the newest slot with zero copy, or relays kept
  /// entries from an ordinary chunk into the newest chunk, returning `Some(oldest)` when `oldest`'s
  /// buffer is freed for optional reuse.
  fn preserve_chunk_entries(
    &mut self,
    oldest: Chunk,
    kept_entries: Vec<(Identity, Lent)>,
    protect: Option<Identity>,
  ) -> Option<Chunk> {
    if kept_entries.is_empty() {
      return Some(oldest);
    }
    if oldest.whole {
      if let Some(&(identity, lent)) = kept_entries.first() {
        let charged = oldest.charged;
        self.push_chunk(oldest.bytes, true);
        let new_number = self
          .first
          .saturating_add(to_u64(self.chunks.len()))
          .saturating_sub(1);
        if let Some(back) = self.chunks.back_mut() {
          back.charged = charged;
        }
        self.order.push_back((identity, new_number));
        self.bytes = self.bytes.saturating_add(to_u64(lent.len));
        self.texts.insert(
          identity,
          Lent {
            chunk: new_number,
            at: lent.at,
            len: lent.len,
          },
        );
      }
      return None;
    }
    self.relay_ordinary_chunk_entries(&oldest.bytes, kept_entries, protect);
    Some(oldest)
  }

  /// Re-lays kept entries from an evicted ordinary chunk into the newest chunk (or rescues
  /// `protect` into `self.base` if already inside a relay pass).
  fn relay_ordinary_chunk_entries(
    &mut self,
    chunk_bytes: &[u8],
    kept_entries: Vec<(Identity, Lent)>,
    protect: Option<Identity>,
  ) {
    if self.relaying {
      for (identity, lent) in kept_entries {
        if protect == Some(identity)
          && let Some(bytes) = lent
            .at
            .checked_add(lent.len)
            .and_then(|end| chunk_bytes.get(lent.at..end))
        {
          self.base.clear();
          self.base.extend_from_slice(bytes);
          self.last_made = Some(identity);
        }
      }
      return;
    }
    self.relaying = true;
    for (identity, lent) in kept_entries {
      match lent
        .at
        .checked_add(lent.len)
        .and_then(|end| chunk_bytes.get(lent.at..end))
      {
        Some(bytes) => self.keep(identity, bytes, protect),
        None => self.let_go = self.let_go.saturating_add(1),
      }
    }
    self.relaying = false;
  }

  /// Shrinks the index, the texts map and the order queue, where either stands [`INDEX_SLACK`] times past what it
  /// holds, to one doubling past it: a cache whose bound fell (its walks ended) gives back the index its higher bound
  /// grew.
  fn shrink_index(&mut self) {
    let past = |capacity: usize, len: usize| capacity > len.max(1).saturating_mul(INDEX_SLACK);
    if past(self.texts.capacity(), self.texts.len()) {
      self.texts.shrink_to(self.texts.len().saturating_mul(2));
    }
    if past(self.order.capacity(), self.order.len()) {
      self.order.shrink_to(self.order.len().saturating_mul(2));
    }
  }

  /// Gives back a chain buffer that took the mapped path (a text a floor long or longer made it so), before the next
  /// chain is made, so a cache does not hold a large text's pages past the read that lent it; one under the floor is
  /// kept for the next chain.
  fn shrink_buffers(&mut self) {
    let floor = slates_mem::large::floor();
    for buffer in [&mut self.base, &mut self.next] {
      if buffer.capacity() >= floor {
        *buffer = Vec::new();
      }
    }
  }
}

/// Whether an evicted chunk is an ordinary (non-`whole`) buffer matching `len` bytes of capacity.
fn is_reusable_ordinary_chunk(chunk: &Chunk, len: usize) -> bool {
  !chunk.whole && chunk.bytes.capacity() == len
}

/// Result of updating or inspecting one `I` (tool-id) row during [`put_entries`].
enum ToolPutResult {
  /// Existing or newly written `I` row has a live `P` row.
  Live,
  /// An existing dead-`P` `I` row was overwritten by an incoming live-`P` entry.
  HealedDead,
  /// Resulting `I` row is dead-`P`; watch the incoming payload (and any retained dead existing payload).
  DeadWatch(Option<Identity>, Identity),
}

/// Writes `I[key]` when absent or upgrading a dead-`P` row with a live-`P` `entry`, using cached
/// `P` lengths so single-payload commits look up `P` once, and returns its [`ToolPutResult`].
fn put_tool_row(
  rows: &mut dyn crate::store::RowStore,
  key: &[u8],
  (sequence, entry): (u64, &TextEntry),
  state: &mut PutIndexState<'_>,
) -> Result<ToolPutResult, StoreError> {
  state.held.clear();
  if !rows.get(key, &mut state.held)? {
    write_tool_row_entry(rows, key, sequence, entry)?;
    return if cached_payload_live(
      rows,
      &entry.place,
      &mut state.payload_lens,
      &mut state.scratch,
    )? {
      Ok(ToolPutResult::Live)
    } else {
      Ok(ToolPutResult::DeadWatch(None, entry.place.payload))
    };
  }
  let (_, existing) = decode_tool_value(&state.held)?;
  if cached_payload_live(
    rows,
    &existing.place,
    &mut state.payload_lens,
    &mut state.scratch,
  )? {
    return Ok(ToolPutResult::Live);
  }
  let existing_payload = Some(existing.place.payload);
  if cached_payload_live(
    rows,
    &entry.place,
    &mut state.payload_lens,
    &mut state.scratch,
  )? {
    write_tool_row_entry(rows, key, sequence, entry)?;
    Ok(ToolPutResult::HealedDead)
  } else {
    Ok(ToolPutResult::DeadWatch(
      existing_payload,
      entry.place.payload,
    ))
  }
}

/// Encodes one `T` row value (`sequence || len || mark || base || place`) on the stack with zero
/// heap allocation.
fn encode_text_row(sequence: u64, entry: &TextEntry) -> [u8; TEXT_VALUE_BYTES] {
  let mut buf = [0u8; TEXT_VALUE_BYTES];
  stamp_bytes(&mut buf, 0, &sequence.to_le_bytes());
  stamp_bytes(&mut buf, LONG, &entry.len.to_le_bytes());
  let mark_at = LONG.saturating_mul(2);
  stamp_bytes(
    &mut buf,
    mark_at,
    &[mark_of(entry.base.is_some(), entry.form)],
  );
  let base_at = mark_at.saturating_add(1);
  stamp_bytes(&mut buf, base_at, &entry.base.unwrap_or([0; IDENTITY]));
  let payload_at = base_at.saturating_add(IDENTITY);
  stamp_bytes(&mut buf, payload_at, &entry.place.payload);
  let offset_at = payload_at.saturating_add(IDENTITY);
  stamp_bytes(&mut buf, offset_at, &entry.place.offset.to_le_bytes());
  let len_at = offset_at.saturating_add(LONG);
  stamp_bytes(&mut buf, len_at, &entry.place.len.to_le_bytes());
  buf
}

/// Encodes and writes one `I` row value (`text_id || TextRow`) at `key` on the stack with zero
/// heap allocation.
fn write_tool_row_entry(
  rows: &mut dyn crate::store::RowStore,
  key: &[u8],
  sequence: u64,
  entry: &TextEntry,
) -> Result<(), StoreError> {
  let mut buf = [0u8; TOOL_VALUE_BYTES];
  stamp_bytes(&mut buf, 0, &entry.text);
  let text_row = encode_text_row(sequence, entry);
  stamp_bytes(&mut buf, IDENTITY, &text_row);
  rows.put(key, &buf)?;
  Ok(())
}

/// Format: inline capacity of an `I`-row key buffer (`TOOL_KEY_FIXED + IDENTITY`), holding every
/// 20-byte SHA-1 Mercurial node and 32-byte BLAKE3/SHA-256 tool id on the stack without heap
/// allocation; longer tool ids spill into an overflow buffer.
const TOOL_KEY_INLINE: usize = TOOL_KEY_FIXED + IDENTITY;

/// Copies `src` into `buf` starting at `at` without panicking on out-of-bounds slices.
fn stamp_bytes(buf: &mut [u8], at: usize, src: &[u8]) {
  if let Some(dst) = buf.get_mut(at..at.saturating_add(src.len())) {
    dst.copy_from_slice(src);
  }
}

/// Reusable pre-prefixed key buffers for one [`put_entries`] call: stamps the fixed tag,
/// big-endian repository id, and changeset sequence once up front, caches the last hashed path so
/// consecutive revlog entries of the same path skip BLAKE3 re-hashing, and formats standard
/// (`<= IDENTITY`) `I` keys inline on the stack with zero heap allocations.
struct PutKeyBuffers<'e> {
  keeper: [u8; KEEPER_KEY_BYTES],
  history: [u8; HISTORY_KEY_BYTES],
  text: [u8; TEXT_KEY_BYTES],
  tool_inline: [u8; TOOL_KEY_INLINE],
  tool_overflow: Vec<u8>,
  path_hash: Identity,
  tool_path_synced: bool,
  last_path: Option<&'e [u8]>,
}

impl<'e> PutKeyBuffers<'e> {
  /// Initializes fixed `K`, `H`, `T`, and inline `I` key prefixes for `(repository, sequence)`.
  fn new(repository: u128, sequence: u64) -> Self {
    let repo_bytes = repository.to_be_bytes();
    let seq_bytes = sequence.to_be_bytes();
    let mut keeper = [0u8; KEEPER_KEY_BYTES];
    stamp_bytes(&mut keeper, 0, &[KEEPERS]);
    stamp_bytes(&mut keeper, 1, &repo_bytes);
    stamp_bytes(&mut keeper, KEEPER_SEQUENCE_AT, &seq_bytes);
    let mut history = [0u8; HISTORY_KEY_BYTES];
    stamp_bytes(&mut history, 0, &[HISTORY]);
    stamp_bytes(&mut history, 1, &repo_bytes);
    stamp_bytes(&mut history, TOOL_KEY_FIXED, &seq_bytes);
    let mut text = [0u8; TEXT_KEY_BYTES];
    stamp_bytes(&mut text, 0, &[TEXTS]);
    stamp_bytes(&mut text, 1, &repo_bytes);
    let mut tool_inline = [0u8; TOOL_KEY_INLINE];
    stamp_bytes(&mut tool_inline, 0, &[TOOLS]);
    stamp_bytes(&mut tool_inline, 1, &repo_bytes);
    Self {
      keeper,
      history,
      text,
      tool_inline,
      tool_overflow: Vec::new(),
      path_hash: [0u8; IDENTITY],
      tool_path_synced: false,
      last_path: None,
    }
  }

  /// Updates the cached `path_hash` in `history` only when `path` changed, deferring `tool_inline`
  /// prefix updates until an entry actually carries a non-empty `tool_id`.
  fn set_path(&mut self, path: &'e [u8]) {
    if self.last_path == Some(path) {
      return;
    }
    let hash = *blake3::hash(path).as_bytes();
    self.path_hash = hash;
    stamp_bytes(&mut self.history, REPO_PREFIX_BYTES, &hash);
    self.tool_path_synced = false;
    self.last_path = Some(path);
  }

  /// Formats `K[repo, text, seq, ordinal]` in place.
  fn keeper_for(&mut self, text: &Identity, ordinal: u32) -> &[u8] {
    stamp_bytes(&mut self.keeper, REPO_PREFIX_BYTES, text);
    stamp_bytes(
      &mut self.keeper,
      KEEPER_SEQUENCE_AT.saturating_add(LONG),
      &ordinal.to_be_bytes(),
    );
    &self.keeper
  }

  /// Formats `H[repo, last_path_hash, seq, ordinal]` in place.
  fn history_for(&mut self, ordinal: u32) -> &[u8] {
    stamp_bytes(
      &mut self.history,
      TOOL_KEY_FIXED.saturating_add(LONG),
      &ordinal.to_be_bytes(),
    );
    &self.history
  }

  /// Formats `I[repo, last_path_hash, tool_id]` on the stack for standard (`<= IDENTITY`) ids or
  /// into `tool_overflow` for longer ids. Precondition: [`Self::set_path`] already called.
  fn tool_for(&mut self, tool_id: &[u8]) -> &[u8] {
    if !self.tool_path_synced {
      stamp_bytes(&mut self.tool_inline, REPO_PREFIX_BYTES, &self.path_hash);
      self.tool_path_synced = true;
    }
    let total = TOOL_KEY_FIXED.saturating_add(tool_id.len());
    if total <= TOOL_KEY_INLINE {
      stamp_bytes(&mut self.tool_inline, TOOL_KEY_FIXED, tool_id);
      return self.tool_inline.get(..total).unwrap_or(&self.tool_inline);
    }
    self.tool_overflow.clear();
    self.tool_overflow.reserve(total);
    if let Some(prefix) = self.tool_inline.get(..TOOL_KEY_FIXED) {
      self.tool_overflow.extend_from_slice(prefix);
    }
    self.tool_overflow.extend_from_slice(tool_id);
    &self.tool_overflow
  }

  /// Formats `T[repo, text]` in place.
  fn text_for(&mut self, text: &Identity) -> &[u8] {
    stamp_bytes(&mut self.text, REPO_PREFIX_BYTES, text);
    &self.text
  }
}

/// Per-operation cache of landed payload lengths (`P` rows), holding the most recently queried
/// identity inline so single-payload landings avoid hashing and map allocation entirely. Once a
/// second distinct identity is resolved, `rest` holds every resolved identity (including `last`)
/// so alternating multi-payload hits update `last` without evicting or re-inserting into `rest`.
#[derive(Default)]
struct PayloadLenCache {
  last: Option<(Identity, Option<u64>)>,
  rest: std::collections::HashMap<Identity, Option<u64>>,
}

impl PayloadLenCache {
  /// Returns `P[payload]`'s landed length (or `None` when absent), querying `rows` at most once
  /// per distinct payload identity.
  fn landed_len(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    payload: &Identity,
    scratch: &mut Vec<u8>,
  ) -> Result<Option<u64>, StoreError> {
    if let Some((cached_id, len)) = self.last
      && cached_id == *payload
    {
      return Ok(len);
    }
    if let Some(&len) = self.rest.get(payload) {
      self.last = Some((*payload, len));
      return Ok(len);
    }
    scratch.clear();
    let key = crate::store::content_key(payload);
    let resolved = if rows.get(&key, scratch)? {
      Some(checked_landed_len(rows, &key, scratch)?)
    } else {
      None
    };
    if let Some((prev_id, prev_len)) = self.last.replace((*payload, resolved)) {
      if self.rest.is_empty() {
        self.rest.insert(prev_id, prev_len);
      }
      self.rest.insert(*payload, resolved);
    }
    Ok(resolved)
  }
}

/// Reusable state carried across Phase B indexing in [`put_entries`].
struct PutIndexState<'a> {
  deleted_payloads: Option<&'a std::collections::HashSet<Identity>>,
  payload_lens: PayloadLenCache,
  deleted_payload_existing: std::collections::HashSet<Identity>,
  tool_watch_payloads: std::collections::HashSet<Identity>,
  healed_dead_tool: bool,
  value: Vec<u8>,
  held: Vec<u8>,
  scratch: Vec<u8>,
}

impl<'a> PutIndexState<'a> {
  fn new(deleted_payloads: Option<&'a std::collections::HashSet<Identity>>) -> Self {
    Self {
      deleted_payloads,
      payload_lens: PayloadLenCache::default(),
      deleted_payload_existing: std::collections::HashSet::new(),
      tool_watch_payloads: std::collections::HashSet::new(),
      healed_dead_tool: false,
      value: Vec::new(),
      held: Vec::new(),
      scratch: Vec::new(),
    }
  }
}

/// Side-effect summary of [`put_entries`] for post-put watch maintenance and shared-payload
/// survivor healing.
#[derive(Debug, Default)]
pub(crate) struct PutEntriesOutcome {
  /// Missing/unhealthy text bases and dead payloads watched by entries left unpromoted or
  /// dead-`P` `I` rows written/retained during this call.
  pub(crate) watch: RepoWatch,
  /// `true` iff `put_entries` overwrote an existing `T` row whose prior `place.payload` was in
  /// `deleted_payloads`.
  pub(crate) overwrote_deleted_payload_t: bool,
  /// `true` iff `put_entries` overwrote an existing dead-`P` `I` row with a live-`P` entry.
  pub(crate) healed_dead_tool: bool,
}

/// Classification of an entry deferred past Phase B's O(1) unique-absent fast path in
/// [`put_entries`].
#[derive(Clone, Copy)]
enum DeferredPut {
  /// `T[entry.text]` was absent before Phase B, and `entry.text` occurs multiple times in
  /// `entries`.
  DupAbsent(usize),
  /// `T[entry.text]` already existed before Phase B.
  Existing(usize),
}

/// Shared linear-time static health cache for existing `T` rows in one repository.
///
/// Every visited node is classified once into `healthy` or `unhealthy` so checking any subset
/// (or all) of a repository's `T` rows takes strictly O(visited nodes) lookups.
#[derive(Default)]
struct StaticHealthCache {
  healthy: std::collections::HashSet<Identity>,
  unhealthy: std::collections::HashSet<Identity>,
}

/// Reads `T[text]` (reusing `seeded` when already decoded) and returns `Ok(Some(row.base))` only
/// when the row exists and its `place` has a live `P` row.
fn next_live_row_base(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  text: &Identity,
  seeded: Option<TextRow>,
  scratch: &mut Vec<u8>,
) -> Result<Option<Option<Identity>>, StoreError> {
  let row = match seeded {
    Some(row) => row,
    None => match read_text_row(rows, repository, text, scratch)? {
      Some(row) => row,
      None => return Ok(None),
    },
  };
  if !payload_live_for_place(rows, &row.place, scratch)? {
    return Ok(None);
  }
  Ok(Some(row.base))
}

/// Unified text-id set and duplicate-multiplicity table for one [`put_entries`] batch, avoiding a
/// second hash table allocation, second pass over `entries`, and per-entry duplicate lookups when
/// no duplicate text id exists in the batch.
enum WrittenTexts {
  Single(Identity),
  Many {
    seen: std::collections::HashMap<Identity, bool>,
    has_duplicates: bool,
  },
}

impl WrittenTexts {
  fn from_entries(entries: &[TextEntry]) -> Self {
    if let [only] = entries {
      return Self::Single(only.text);
    }
    let mut seen = std::collections::HashMap::with_capacity(entries.len());
    let mut has_duplicates = false;
    for entry in entries {
      seen
        .entry(entry.text)
        .and_modify(|dup| {
          *dup = true;
          has_duplicates = true;
        })
        .or_insert(false);
    }
    Self::Many {
      seen,
      has_duplicates,
    }
  }

  fn is_duplicate(&self, text: &Identity) -> bool {
    match self {
      Self::Single(_) => false,
      Self::Many {
        has_duplicates: false,
        ..
      } => false,
      Self::Many { seen, .. } => seen.get(text).copied().unwrap_or(false),
    }
  }

  fn contains(&self, text: &Identity) -> bool {
    match self {
      Self::Single(only) => *only == *text,
      Self::Many { seen, .. } => seen.contains_key(text),
    }
  }
}

/// Which existing rows a [`put_entries`] base walk steps through rather than trusts (A-946 R18 B1).
/// The persisted `W` rows name every unhealthy `T` row of a repository, so any other row whose
/// payload is live heads a healthy chain; only this call's own texts, whose rows it may have just
/// written, and the repository's watched texts need walking. One bound serves every walk from an
/// incoming entry's base: Phase C2's promotion of re-landed and duplicate texts and the watch of
/// fresh rows (A-946 R18b). An existing text's own chain is walked whole by Phase C1, so its health
/// never rests on the `W` rows.
struct WalkBound<'a> {
  written: &'a WrittenTexts,
  watched: Option<&'a std::collections::HashSet<Identity>>,
}

impl WalkBound<'_> {
  fn trusts(&self, text: &Identity) -> bool {
    !self.written.contains(text) && !self.watched.is_some_and(|watched| watched.contains(text))
  }
}

/// One step of a [`WalkBound`] walk from `text` (of the whole chain when `bound` is `None`): `None`
/// when its row is absent or its payload dead, `Some(None)` when the chain ends healthy here (a
/// whole, or a row `bound` trusts), and `Some(Some(base))` when the walk goes on to `base`.
fn bounded_step(
  rows: &mut dyn crate::store::RowStore,
  (repository, text): (u128, &Identity),
  bound: Option<&WalkBound<'_>>,
  (payload_lens, scratch): (&mut PayloadLenCache, &mut Vec<u8>),
) -> Result<Option<Option<Identity>>, StoreError> {
  let Some(row) = read_text_row(rows, repository, text, scratch)? else {
    return Ok(None);
  };
  if !cached_payload_live(rows, &row.place, payload_lens, scratch)? {
    return Ok(None);
  }
  Ok(Some(
    row
      .base
      .filter(|_| bound.is_none_or(|bound| !bound.trusts(text))),
  ))
}

impl StaticHealthCache {
  /// Returns `true` when `T[start]` in `repository` is healthy (live `P` and acyclic chain to
  /// a live whole), memoizing every visited node so repeated queries take amortized O(1).
  fn is_healthy(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    repository: u128,
    start: Identity,
    first_row: Option<TextRow>,
    scratch: &mut Vec<u8>,
  ) -> Result<bool, StoreError> {
    let mut seeded = first_row;
    self.walk(start, |text| {
      next_live_row_base(rows, repository, text, seeded.take(), scratch)
    })
  }

  /// Returns `Some(true)` / `Some(false)` when `id` is already memoized, avoiding `walk` setup.
  fn known(&self, id: &Identity) -> Option<bool> {
    if self.healthy.contains(id) {
      Some(true)
    } else if self.unhealthy.contains(id) {
      Some(false)
    } else {
      None
    }
  }

  /// [`Self::is_healthy`] bounded by `bound`: a trusted row with a live payload ends the walk
  /// healthy, so a healthy chain costs O(1) rows however long it is.
  fn is_healthy_within(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    (repository, start): (u128, Identity),
    bound: &WalkBound<'_>,
    (payload_lens, scratch): (&mut PayloadLenCache, &mut Vec<u8>),
  ) -> Result<bool, StoreError> {
    if let Some(verdict) = self.known(&start) {
      return Ok(verdict);
    }
    self.walk(start, |text| {
      bounded_step(
        rows,
        (repository, text),
        Some(bound),
        (payload_lens, scratch),
      )
    })
  }

  /// Follows `step` from `start` until a whole, a memoized node, a dead end, or a cycle, recording
  /// every visited node's verdict.
  fn walk(
    &mut self,
    start: Identity,
    mut step: impl FnMut(&Identity) -> Result<Option<Option<Identity>>, StoreError>,
  ) -> Result<bool, StoreError> {
    let mut cur = start;
    let mut visited = Vec::new();
    let mut visited_set = std::collections::HashSet::new();
    loop {
      if self.healthy.contains(&cur) {
        self.healthy.extend(visited);
        return Ok(true);
      }
      if self.unhealthy.contains(&cur) || !visited_set.insert(cur) {
        self.unhealthy.extend(visited);
        return Ok(false);
      }
      visited.push(cur);
      match step(&cur)? {
        None => {
          self.unhealthy.extend(visited);
          return Ok(false);
        }
        Some(None) => {
          self.healthy.extend(visited);
          return Ok(true);
        }
        Some(Some(next)) => cur = next,
      }
    }
  }
}

/// Writes `K`, `H`, and (when absent or upgrading a dead-`P` row with a live-`P` entry) `I` rows
/// for one `(index, entry)` of `sequence`, tracking any dead-`P` `I` watches and any existing `T`
/// row referencing a shared deleted payload. Writes `T[entry.text]` directly in O(1) when absent
/// and unique in `entries`; otherwise returns the entry's [`DeferredPut`] classification.
fn put_entry_indexes<'e>(
  rows: &mut dyn crate::store::RowStore,
  sequence: u64,
  (index, ordinal, is_duplicate): (usize, u32, bool),
  entry: &'e TextEntry,
  (keys, state): (&mut PutKeyBuffers<'e>, &mut PutIndexState<'_>),
) -> Result<Option<DeferredPut>, StoreError> {
  keys.set_path(&entry.path);
  rows.put(keys.keeper_for(&entry.text, ordinal), &[])?;
  rows.put(keys.history_for(ordinal), &entry.text)?;
  if !entry.tool_id.is_empty() {
    let key = keys.tool_for(&entry.tool_id);
    match put_tool_row(rows, key, (sequence, entry), state)? {
      ToolPutResult::Live => {}
      ToolPutResult::HealedDead => state.healed_dead_tool = true,
      ToolPutResult::DeadWatch(existing_p, incoming_p) => {
        if let Some(payload) = existing_p {
          state.tool_watch_payloads.insert(payload);
        }
        state.tool_watch_payloads.insert(incoming_p);
      }
    }
  }
  let t_key = keys.text_for(&entry.text);
  state.held.clear();
  if rows.get(t_key, &mut state.held)? {
    let existing = decode_row(&state.held).ok_or(StoreError::BadRow)?;
    if state
      .deleted_payloads
      .is_some_and(|deleted| deleted.contains(&existing.place.payload))
    {
      state.deleted_payload_existing.insert(entry.text);
    }
    return Ok(Some(DeferredPut::Existing(index)));
  }
  if is_duplicate {
    return Ok(Some(DeferredPut::DupAbsent(index)));
  }
  let encoded = encode_text_row(sequence, entry);
  rows.put(t_key, &encoded)?;
  Ok(None)
}

/// Outcome of Phase C1 static health filtering over deferred `put_entries` entries.
struct PendingPutSet {
  known_healthy: std::collections::HashSet<Identity>,
  pending: Vec<usize>,
  pending_texts: std::collections::HashSet<Identity>,
  existing_pending: Vec<Identity>,
}

/// Appends one deferred candidate into `pending_set` when absent or statically unhealthy.
fn record_pending_candidate(
  entries: &[TextEntry],
  item: DeferredPut,
  healthy: &std::collections::HashSet<Identity>,
  existing_seen: &mut std::collections::HashSet<Identity>,
  out: &mut PendingPutSet,
) {
  let (index, is_existing) = match item {
    DeferredPut::DupAbsent(index) => (index, false),
    DeferredPut::Existing(index) => (index, true),
  };
  let Some(entry) = entries.get(index) else {
    return;
  };
  if is_existing && healthy.contains(&entry.text) {
    return;
  }
  out.pending.push(index);
  out.pending_texts.insert(entry.text);
  if is_existing && existing_seen.insert(entry.text) {
    out.existing_pending.push(entry.text);
  }
}

/// Phase C1: evaluates every `DeferredPut::Existing` entry once through a shared
/// [`StaticHealthCache`] in amortized O(1) per node, keeping statically healthy identities and
/// returning remaining unhealthy existing + duplicate-absent indices in original ordinal order.
fn filter_unhealthy_pending(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  entries: &[TextEntry],
  deferred: &[DeferredPut],
  scratch: &mut Vec<u8>,
) -> Result<PendingPutSet, StoreError> {
  let mut health = StaticHealthCache::default();
  for &item in deferred {
    if let DeferredPut::Existing(index) = item
      && let Some(entry) = entries.get(index)
    {
      let _ = health.is_healthy(rows, repository, entry.text, None, scratch)?;
    }
  }
  let healthy = health.healthy;
  let mut existing_seen = std::collections::HashSet::new();
  let mut out = PendingPutSet {
    known_healthy: std::collections::HashSet::new(),
    pending: Vec::new(),
    pending_texts: std::collections::HashSet::new(),
    existing_pending: Vec::new(),
  };
  for &item in deferred {
    record_pending_candidate(entries, item, &healthy, &mut existing_seen, &mut out);
  }
  out.known_healthy = healthy;
  Ok(out)
}

/// Memoized base-chain reachability outcome during Phase C2 of `put_entries` and
/// `run_promotion_fixed_point`.
enum ChainStatus {
  /// Reaches a live whole (`base == None`) or a `known_healthy` text.
  Healthy,
  /// Reaches an unresolved text in `pending_texts` that may heal later in this pass.
  BlockedOn(Identity),
  /// Hits an absent/dead-`P` non-pending text or a cycle strictly outside `pending_texts`.
  Unresolvable,
}

/// A waiter registered under a pending blocker identity during Phase C2 worklist promotion.
enum PutWaiter {
  /// Existing unhealthy `T[text_id]` row in `rows` that heals in place once its pending base heals.
  Existing(Identity),
  /// Incoming candidate `entries[index]` waiting for its pending base to heal.
  Candidate(usize),
}

/// O(N) memoized promotion cache and dependency worklist shared by `put_entries` (`PutWaiter`) and
/// `run_promotion_fixed_point` (`KeeperWaiter`).
struct PutChainCache<W> {
  known_healthy: std::collections::HashSet<Identity>,
  known_unresolvable: std::collections::HashSet<Identity>,
  blocked_on: std::collections::HashMap<Identity, Identity>,
  payload_lens: PayloadLenCache,
  dependents: std::collections::HashMap<Identity, Vec<W>>,
  newly_healthy: std::collections::VecDeque<Identity>,
}

/// Cached `payload_live_for_place` lookup (`P` rows are immutable during promotion and watch
/// passes): resolves each distinct `place.payload` at most once from `rows`.
fn cached_payload_live(
  rows: &mut dyn crate::store::RowStore,
  place: &Place,
  payload_lens: &mut PayloadLenCache,
  scratch: &mut Vec<u8>,
) -> Result<bool, StoreError> {
  let landed = payload_lens.landed_len(rows, &place.payload, scratch)?;
  Ok(landed.is_some_and(|landed_len| {
    place
      .offset
      .checked_add(place.len)
      .is_some_and(|end| end <= landed_len)
  }))
}

/// Missing or unhealthy `text` and `payload` identities watched for one repository that currently
/// holds at least one unhealthy `T` row or dead-`P` `I` row.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RepoWatch {
  texts: std::collections::HashSet<Identity>,
  text_payloads: std::collections::HashSet<Identity>,
  tool_payloads: std::collections::HashSet<Identity>,
}

impl RepoWatch {
  fn is_empty(&self) -> bool {
    self.texts.is_empty() && self.text_payloads.is_empty() && self.tool_payloads.is_empty()
  }

  fn has_text_watch(&self) -> bool {
    !self.texts.is_empty() || !self.text_payloads.is_empty()
  }

  fn has_tool_watch(&self) -> bool {
    !self.tool_payloads.is_empty()
  }

  fn axis_mut(&mut self, axis: WatchAxis) -> &mut std::collections::HashSet<Identity> {
    match axis {
      WatchAxis::Text => &mut self.texts,
      WatchAxis::TextPayload => &mut self.text_payloads,
      WatchAxis::ToolPayload => &mut self.tool_payloads,
    }
  }

  pub(crate) fn merge_tool_payloads(&mut self, payloads: std::collections::HashSet<Identity>) {
    self.tool_payloads.extend(payloads);
  }
}

/// Which unhealthy derived tables of a repository need scanning and watch refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RepoHealScope {
  pub(crate) texts: bool,
  pub(crate) tools: bool,
}

impl RepoHealScope {
  pub(crate) fn any(self) -> bool {
    self.texts || self.tools
  }
}

/// Explicit update to one repository's entry in [`UnhealthyWatches`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum WatchUpdate {
  /// The mutation left the repository's existing watch set unchanged.
  #[default]
  NoChange,
  /// A full repository `T` health scan computed the exact current `T` watch set (preserving any
  /// independent dead-`P` `I` watches, or removing the repo when both are empty).
  ReplaceTexts {
    texts: std::collections::HashSet<Identity>,
    payloads: std::collections::HashSet<Identity>,
  },
}

/// Format: watch axis tag in `W` (`UNHEALTHY_WATCHES`) rows for watched text identities (`T` chains).
pub(crate) const WATCH_AXIS_TEXT: u8 = 0;
/// Format: watch axis tag in `W` (`UNHEALTHY_WATCHES`) rows for dead `T`-row payload identities.
pub(crate) const WATCH_AXIS_TEXT_PAYLOAD: u8 = 1;
/// Format: watch axis tag in `W` (`UNHEALTHY_WATCHES`) rows for dead `I`-row payload identities.
pub(crate) const WATCH_AXIS_TOOL_PAYLOAD: u8 = 2;

/// Which of a repository's three watch sets one `W` row belongs to, parsed once from the row's tag
/// ([`WatchAxis::from_tag`]) so an in-memory update never meets an unknown tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchAxis {
  /// [`WATCH_AXIS_TEXT`]: a missing or unhealthy text identity of a `T` chain.
  Text,
  /// [`WATCH_AXIS_TEXT_PAYLOAD`]: a dead `T`-row payload identity.
  TextPayload,
  /// [`WATCH_AXIS_TOOL_PAYLOAD`]: a dead `I`-row payload identity.
  ToolPayload,
}

impl WatchAxis {
  /// The axis a `W` row's `tag` names, or `None` for a tag no axis has.
  pub(crate) fn from_tag(tag: u8) -> Option<Self> {
    match tag {
      WATCH_AXIS_TEXT => Some(Self::Text),
      WATCH_AXIS_TEXT_PAYLOAD => Some(Self::TextPayload),
      WATCH_AXIS_TOOL_PAYLOAD => Some(Self::ToolPayload),
      _ => None,
    }
  }

  /// The tag a `W` row stores for this axis.
  pub(crate) fn tag(self) -> u8 {
    match self {
      Self::Text => WATCH_AXIS_TEXT,
      Self::TextPayload => WATCH_AXIS_TEXT_PAYLOAD,
      Self::ToolPayload => WATCH_AXIS_TOOL_PAYLOAD,
    }
  }
}

/// Exact added and removed `(axis, identity)` watch entries for one repository: the one description
/// of a watch change, built without touching [`UnhealthyWatches`], written to the persisted `W` rows
/// first, and mirrored into memory ([`UnhealthyWatches::apply_delta`]) only once every row write
/// succeeded, so a refused write never leaves memory ahead of `rows`.
#[derive(Debug, Default)]
pub(crate) struct WatchDelta {
  pub(crate) put: Vec<(WatchAxis, Identity)>,
  pub(crate) delete: Vec<(WatchAxis, Identity)>,
}

/// Appends an `(axis, id)` put for each identity of `new` that `old` lacks.
fn put_unwatched(
  axis: WatchAxis,
  old: Option<&std::collections::HashSet<Identity>>,
  new: &std::collections::HashSet<Identity>,
  delta: &mut WatchDelta,
) {
  for &id in new {
    if !old.is_some_and(|old| old.contains(&id)) {
      delta.put.push((axis, id));
    }
  }
}

/// Appends the `(axis, id)` differences from `old` to `new` into `delta`.
fn diff_watch_axis(
  axis: WatchAxis,
  old: Option<&std::collections::HashSet<Identity>>,
  new: &std::collections::HashSet<Identity>,
  delta: &mut WatchDelta,
) {
  for &id in old.into_iter().flatten() {
    if !new.contains(&id) {
      delta.delete.push((axis, id));
    }
  }
  put_unwatched(axis, old, new, delta);
}

/// In-memory mirror of persisted sparse `W` (`UNHEALTHY_WATCHES`) rows, mapping repositories that
/// currently contain unhealthy `T` rows or dead-`P` `I` rows to the missing/unhealthy text and
/// payload identities whose arrival can heal them.
///
/// Healthy repositories occupy zero entries in memory and zero `W` rows on disk, keeping normal
/// `open`/`land`/`replace`/`forget` O(1). Repositories with permanently unrecoverable `T` or `I`
/// rows skip scanning on unrelated lands in O(1) because neither incoming `texts` nor incoming
/// keyed payloads intersect the watch set.
#[derive(Debug, Default)]
pub(crate) struct UnhealthyWatches {
  repos: std::collections::BTreeMap<u128, RepoWatch>,
  payload_repos: std::collections::HashMap<Identity, std::collections::BTreeSet<u128>>,
}

impl UnhealthyWatches {
  /// Inserts one validated persisted `W` row entry `(repository, axis, id)` during O(1)
  /// `Store::open` loading.
  pub(crate) fn insert_persisted(&mut self, repository: u128, axis: WatchAxis, id: Identity) {
    self.insert(repository, axis, id);
  }

  /// The texts `repository` watches, `None` while it is healthy: every unhealthy `T` row of the
  /// repository and the missing or unhealthy texts its chain names.
  pub(crate) fn watched_texts(
    &self,
    repository: u128,
  ) -> Option<&std::collections::HashSet<Identity>> {
    self.repos.get(&repository).map(|watch| &watch.texts)
  }

  /// Returns `true` when `repository` has a `T` watch entry matching any `entry.text` in `entries`.
  pub(crate) fn any_text_watched(&self, repository: u128, entries: &[TextEntry]) -> bool {
    let Some(watch) = self.repos.get(&repository) else {
      return false;
    };
    entries
      .iter()
      .any(|entry| watch.texts.contains(&entry.text))
  }

  /// Returns `true` when any repository currently watches `payload` for `T` or `I` healing.
  pub(crate) fn is_payload_watched(&self, payload: &Identity) -> bool {
    self.payload_repos.contains_key(payload)
  }

  /// Returns the active `(texts, tools)` watch axes for `repository`, or `None` when healthy.
  pub(crate) fn refresh_scope(&self, repository: u128) -> Option<RepoHealScope> {
    let watch = self.repos.get(&repository)?;
    Some(RepoHealScope {
      texts: watch.has_text_watch(),
      tools: watch.has_tool_watch(),
    })
  }

  /// Returns each repository watching any payload identity in `payloads`, along with which
  /// table(s) (`T`, `I`, or both) matched.
  pub(crate) fn payload_hits(
    &self,
    payloads: impl IntoIterator<Item = Identity>,
  ) -> std::collections::BTreeMap<u128, RepoHealScope> {
    if self.payload_repos.is_empty() {
      return std::collections::BTreeMap::new();
    }
    let mut hits = std::collections::BTreeMap::<u128, RepoHealScope>::new();
    for payload in payloads {
      let Some(repos) = self.payload_repos.get(&payload) else {
        continue;
      };
      for &repo in repos {
        let Some(watch) = self.repos.get(&repo) else {
          continue;
        };
        let scope = hits.entry(repo).or_default();
        if watch.text_payloads.contains(&payload) {
          scope.texts = true;
        }
        if watch.tool_payloads.contains(&payload) {
          scope.tools = true;
        }
      }
    }
    hits
  }

  /// The `W`-row delta replacing `repository`'s `T` watch sets with `texts` and `text_payloads`
  /// while keeping its independent `I` watch payloads; `self` is unchanged.
  pub(crate) fn replace_texts_delta(
    &self,
    repository: u128,
    texts: &std::collections::HashSet<Identity>,
    text_payloads: &std::collections::HashSet<Identity>,
  ) -> WatchDelta {
    let current = self.repos.get(&repository);
    let mut delta = WatchDelta::default();
    diff_watch_axis(
      WatchAxis::Text,
      current.map(|watch| &watch.texts),
      texts,
      &mut delta,
    );
    diff_watch_axis(
      WatchAxis::TextPayload,
      current.map(|watch| &watch.text_payloads),
      text_payloads,
      &mut delta,
    );
    delta
  }

  /// The `W`-row delta replacing `repository`'s `I` watch payloads with `tool_payloads` while
  /// keeping its independent `T` watches; `self` is unchanged.
  pub(crate) fn replace_tools_delta(
    &self,
    repository: u128,
    tool_payloads: &std::collections::HashSet<Identity>,
  ) -> WatchDelta {
    let mut delta = WatchDelta::default();
    diff_watch_axis(
      WatchAxis::ToolPayload,
      self
        .repos
        .get(&repository)
        .map(|watch| &watch.tool_payloads),
      tool_payloads,
      &mut delta,
    );
    delta
  }

  /// The `W`-row puts merging the axes of `watch` that `replaced` does not name into
  /// `repository`'s watch entry (none for an empty `watch`); `self` is unchanged.
  pub(crate) fn merge_delta(
    &self,
    repository: u128,
    watch: &RepoWatch,
    replaced: RepoHealScope,
  ) -> WatchDelta {
    let current = self.repos.get(&repository);
    let mut delta = WatchDelta::default();
    if !replaced.texts {
      put_unwatched(
        WatchAxis::Text,
        current.map(|known| &known.texts),
        &watch.texts,
        &mut delta,
      );
      put_unwatched(
        WatchAxis::TextPayload,
        current.map(|known| &known.text_payloads),
        &watch.text_payloads,
        &mut delta,
      );
    }
    if !replaced.tools {
      put_unwatched(
        WatchAxis::ToolPayload,
        current.map(|known| &known.tool_payloads),
        &watch.tool_payloads,
        &mut delta,
      );
    }
    delta
  }

  /// The `W`-row puts merging dead-`P` `I` watch payloads into `repository` (none when empty);
  /// `self` is unchanged.
  pub(crate) fn merge_tools_delta(
    &self,
    repository: u128,
    tool_payloads: &std::collections::HashSet<Identity>,
  ) -> WatchDelta {
    let mut delta = WatchDelta::default();
    put_unwatched(
      WatchAxis::ToolPayload,
      self
        .repos
        .get(&repository)
        .map(|known| &known.tool_payloads),
      tool_payloads,
      &mut delta,
    );
    delta
  }

  /// The `W`-row delta of an explicit [`WatchUpdate`] for `repository`; `self` is unchanged.
  pub(crate) fn update_delta(&self, repository: u128, update: &WatchUpdate) -> WatchDelta {
    match update {
      WatchUpdate::NoChange => WatchDelta::default(),
      WatchUpdate::ReplaceTexts { texts, payloads } => {
        self.replace_texts_delta(repository, texts, payloads)
      }
    }
  }

  /// Mirrors `delta`, whose `W` rows are already written, into memory: its deletes, then its puts.
  pub(crate) fn apply_delta(&mut self, repository: u128, delta: &WatchDelta) {
    for &(axis, id) in &delta.delete {
      self.remove(repository, axis, id);
    }
    for &(axis, id) in &delta.put {
      self.insert(repository, axis, id);
    }
  }

  fn insert(&mut self, repository: u128, axis: WatchAxis, id: Identity) {
    self
      .repos
      .entry(repository)
      .or_default()
      .axis_mut(axis)
      .insert(id);
    if axis != WatchAxis::Text {
      self.payload_repos.entry(id).or_default().insert(repository);
    }
  }

  fn remove(&mut self, repository: u128, axis: WatchAxis, id: Identity) {
    let Some(watch) = self.repos.get_mut(&repository) else {
      return;
    };
    watch.axis_mut(axis).remove(&id);
    let detach = match axis {
      WatchAxis::Text => false,
      WatchAxis::TextPayload => !watch.tool_payloads.contains(&id),
      WatchAxis::ToolPayload => !watch.text_payloads.contains(&id),
    };
    if watch.is_empty() {
      self.repos.remove(&repository);
    }
    if detach {
      self.detach_payload(repository, id);
    }
  }

  fn detach_payload(&mut self, repository: u128, payload: Identity) {
    let empty = self.payload_repos.get_mut(&payload).is_some_and(|repos| {
      repos.remove(&repository);
      repos.is_empty()
    });
    if empty {
      self.payload_repos.remove(&payload);
    }
  }
}

/// Linear-time collector of watched missing/unhealthy text bases and dead payloads for one
/// repository, memoizing visited `T` nodes and `P` lengths so shared tails are walked once.
struct WatchCollector {
  known_healthy: std::collections::HashSet<Identity>,
  walked_unhealthy: std::collections::HashSet<Identity>,
  payload_lens: PayloadLenCache,
  scratch: Vec<u8>,
  watch: RepoWatch,
}

impl WatchCollector {
  fn new(
    known_healthy: std::collections::HashSet<Identity>,
    payload_lens: PayloadLenCache,
  ) -> Self {
    Self {
      known_healthy,
      walked_unhealthy: std::collections::HashSet::new(),
      payload_lens,
      scratch: Vec::new(),
      watch: RepoWatch::default(),
    }
  }

  fn record_unhealthy_path(&mut self, path: &[Identity]) {
    self.watch.texts.extend(path.iter().copied());
    self.walked_unhealthy.extend(path.iter().copied());
  }

  /// Follows `start`'s `T` chain, adding visited nodes (and any dead payload encountered) to
  /// `self.watch` only when the chain terminates at an absent, dead-`P`, or cyclic node.
  fn watch_chain(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    repository: u128,
    start: Identity,
  ) -> Result<(), StoreError> {
    let mut cur = start;
    let mut path = Vec::new();
    let mut local_seen = std::collections::HashSet::new();
    loop {
      if self.known_healthy.contains(&cur) {
        self.known_healthy.extend(path);
        return Ok(());
      }
      if self.walked_unhealthy.contains(&cur) || !local_seen.insert(cur) {
        self.record_unhealthy_path(&path);
        return Ok(());
      }
      path.push(cur);
      let Some(row) = read_text_row(rows, repository, &cur, &mut self.scratch)? else {
        self.record_unhealthy_path(&path);
        return Ok(());
      };
      if !cached_payload_live(rows, &row.place, &mut self.payload_lens, &mut self.scratch)? {
        self.watch.text_payloads.insert(row.place.payload);
        self.record_unhealthy_path(&path);
        return Ok(());
      }
      match row.base {
        None => {
          self.known_healthy.extend(path);
          return Ok(());
        }
        Some(next) => cur = next,
      }
    }
  }

  /// Records watch dependencies for one `(place, base)` candidate: watches `place.payload` when
  /// dead, otherwise follows `base` along `T`.
  fn watch_place_and_base(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    repository: u128,
    place: &Place,
    base: Option<Identity>,
  ) -> Result<(), StoreError> {
    if !cached_payload_live(rows, place, &mut self.payload_lens, &mut self.scratch)? {
      self.watch.text_payloads.insert(place.payload);
      return Ok(());
    }
    if let Some(base) = base {
      self.watch_chain(rows, repository, base)?;
    }
    Ok(())
  }

  /// Records watch dependencies for the current `T[text_id]` row in `rows`.
  fn watch_text_row(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    repository: u128,
    text_id: Identity,
  ) -> Result<(), StoreError> {
    self.watch.texts.insert(text_id);
    if let Some(row) = read_text_row(rows, repository, &text_id, &mut self.scratch)? {
      self.watch_place_and_base(rows, repository, &row.place, row.base)?;
    }
    Ok(())
  }

  /// Records watch dependencies for every readable keeper in `keepers` matching `text_id`.
  fn watch_keepers(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    (repository, text_id): (u128, Identity),
    keepers: &[(u64, u32)],
    (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
  ) -> Result<(), StoreError> {
    for &(keeper, ordinal) in keepers {
      let Some((place, base)) = keeper_cache
        .entry_ref(rows, (repository, keeper, ordinal), entries_of)?
        .filter(|kept| kept.text == text_id)
        .map(|kept| (kept.place, kept.base))
      else {
        continue;
      };
      self.watch_place_and_base(rows, repository, &place, base)?;
    }
    Ok(())
  }
}

/// Collects watched `(texts, text_payloads)` for every unhealthy identity in `text_ids` and its
/// surviving keepers without mutating `rows`.
fn collect_watch_for_text_ids(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  text_ids: &[Identity],
  known_healthy: std::collections::HashSet<Identity>,
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
) -> Result<
  (
    std::collections::HashSet<Identity>,
    std::collections::HashSet<Identity>,
  ),
  StoreError,
> {
  if text_ids.is_empty() {
    return Ok((
      std::collections::HashSet::new(),
      std::collections::HashSet::new(),
    ));
  }
  let mut collector = WatchCollector::new(known_healthy, PayloadLenCache::default());
  for &text_id in text_ids {
    collector.watch_text_row(rows, repository, text_id)?;
    let keepers = keepers_of(rows, (repository, &text_id), None)?;
    collector.watch_keepers(
      rows,
      (repository, text_id),
      &keepers,
      (entries_of, keeper_cache),
    )?;
  }
  Ok((collector.watch.texts, collector.watch.text_payloads))
}

impl<W> PutChainCache<W> {
  fn new(known_healthy: std::collections::HashSet<Identity>) -> Self {
    Self::with_payload_lens(known_healthy, PayloadLenCache::default())
  }

  fn with_payload_lens(
    known_healthy: std::collections::HashSet<Identity>,
    payload_lens: PayloadLenCache,
  ) -> Self {
    Self {
      known_healthy,
      known_unresolvable: std::collections::HashSet::new(),
      blocked_on: std::collections::HashMap::new(),
      payload_lens,
      dependents: std::collections::HashMap::new(),
      newly_healthy: std::collections::VecDeque::new(),
    }
  }

  /// Cached `payload_live_for_place` lookup (`P` rows are immutable during promotion passes).
  fn payload_live_for_place(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    place: &Place,
    scratch: &mut Vec<u8>,
  ) -> Result<bool, StoreError> {
    cached_payload_live(rows, place, &mut self.payload_lens, scratch)
  }

  /// Reads `T[text]` and returns `Ok(Some(row.base))` only when `T[text]` exists and its `place`
  /// has a live `P` row (using cached `P` lengths).
  fn live_text_row_base(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    repository: u128,
    text: &Identity,
    scratch: &mut Vec<u8>,
  ) -> Result<Option<Option<Identity>>, StoreError> {
    let Some(row) = read_text_row(rows, repository, text, scratch)? else {
      return Ok(None);
    };
    if !self.payload_live_for_place(rows, &row.place, scratch)? {
      return Ok(None);
    }
    Ok(Some(row.base))
  }

  /// Marks `text_id` healthy (monotonically) and queues it to wake any dependent waiters.
  fn mark_healthy(&mut self, text_id: Identity) {
    if self.known_healthy.insert(text_id) {
      self.newly_healthy.push_back(text_id);
    }
  }

  /// Maps every node in `visited` to `blocker` in `blocked_on` and returns `BlockedOn(blocker)`.
  fn record_blocked(&mut self, visited: &[Identity], blocker: Identity) -> ChainStatus {
    for &node in visited {
      self.blocked_on.insert(node, blocker);
    }
    ChainStatus::BlockedOn(blocker)
  }

  /// Resolves `cur` from memoized state or `pending_texts` without reading `rows` when possible.
  fn check_cached(
    &mut self,
    cur: Identity,
    pending_texts: &std::collections::HashSet<Identity>,
    visited: &[Identity],
  ) -> Option<ChainStatus> {
    if self.known_healthy.contains(&cur) {
      self.known_healthy.extend(visited.iter().copied());
      return Some(ChainStatus::Healthy);
    }
    if self.known_unresolvable.contains(&cur) {
      self.known_unresolvable.extend(visited.iter().copied());
      return Some(ChainStatus::Unresolvable);
    }
    if let Some(&blocker) = self.blocked_on.get(&cur) {
      if self.known_healthy.contains(&blocker) {
        self.known_healthy.insert(cur);
        self.known_healthy.extend(visited.iter().copied());
        return Some(ChainStatus::Healthy);
      }
      return Some(self.record_blocked(visited, blocker));
    }
    if pending_texts.contains(&cur) {
      return Some(self.record_blocked(visited, cur));
    }
    None
  }
}

/// Evaluates `start_id`'s base chain in amortized O(1) using `cache`, stopping on any memoized
/// result, pending text in `pending_texts`, or row `bound` trusts ([`bounded_step`]).
fn check_base_chain_memoized<W>(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  start_id: Identity,
  (pending_texts, bound): (&std::collections::HashSet<Identity>, Option<&WalkBound<'_>>),
  cache: &mut PutChainCache<W>,
  scratch: &mut Vec<u8>,
) -> Result<ChainStatus, StoreError> {
  let mut cur = start_id;
  let mut visited = Vec::new();
  let mut visited_set = std::collections::HashSet::new();
  loop {
    if let Some(status) = cache.check_cached(cur, pending_texts, &visited) {
      return Ok(status);
    }
    if !visited_set.insert(cur) {
      cache.known_unresolvable.extend(visited);
      return Ok(ChainStatus::Unresolvable);
    }
    visited.push(cur);
    match bounded_step(
      rows,
      (repository, &cur),
      bound,
      (&mut cache.payload_lens, scratch),
    )? {
      None => {
        cache.known_unresolvable.extend(visited);
        return Ok(ChainStatus::Unresolvable);
      }
      Some(None) => {
        cache.known_healthy.extend(visited);
        return Ok(ChainStatus::Healthy);
      }
      Some(Some(next)) => cur = next,
    }
  }
}

/// Registers existing unhealthy `T` rows whose live-`P` chain depends on a text in `pending_texts`
/// so they heal in place (preserving original landing ownership) the moment their blocker heals.
/// Each existing row's own chain is walked whole, as Phase C1 walks it.
fn register_existing_put_waiters(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  existing_pending: &[Identity],
  pending_texts: &std::collections::HashSet<Identity>,
  cache: &mut PutChainCache<PutWaiter>,
  scratch: &mut Vec<u8>,
) -> Result<(), StoreError> {
  for &text_id in existing_pending {
    if cache.known_healthy.contains(&text_id) {
      continue;
    }
    let Some(Some(base)) = cache.live_text_row_base(rows, repository, &text_id, scratch)? else {
      continue;
    };
    match check_base_chain_memoized(
      rows,
      repository,
      base,
      (pending_texts, None),
      cache,
      scratch,
    )? {
      ChainStatus::Healthy => cache.mark_healthy(text_id),
      ChainStatus::BlockedOn(blocker) => {
        cache
          .dependents
          .entry(blocker)
          .or_default()
          .push(PutWaiter::Existing(text_id));
      }
      ChainStatus::Unresolvable => {}
    }
  }
  Ok(())
}

/// Shared Phase C2/C3 promotion context: the put's [`WalkBound`] and whether any existing `T` row
/// referencing a deleted shared payload was overwritten.
struct PutPromoteCtx<'a> {
  pending_texts: &'a std::collections::HashSet<Identity>,
  bound: &'a WalkBound<'a>,
  deleted_payload_existing: &'a std::collections::HashSet<Identity>,
  overwrote_deleted_payload_t: bool,
}

/// Attempts to promote one pending candidate `entries[index]` in Phase C2, registering it in
/// `cache.dependents` when blocked on another unresolved pending text.
fn try_promote_put_candidate(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  (index, entry): (usize, &TextEntry),
  ctx: &mut PutPromoteCtx<'_>,
  cache: &mut PutChainCache<PutWaiter>,
  (value, scratch): (&mut Vec<u8>, &mut Vec<u8>),
) -> Result<(), StoreError> {
  if cache.known_healthy.contains(&entry.text)
    || !cache.payload_live_for_place(rows, &entry.place, scratch)?
  {
    return Ok(());
  }
  let status = match entry.base {
    None => ChainStatus::Healthy,
    Some(base) => check_base_chain_memoized(
      rows,
      repository,
      base,
      (ctx.pending_texts, Some(ctx.bound)),
      cache,
      scratch,
    )?,
  };
  match status {
    ChainStatus::Healthy => {
      write_text_row(rows, (repository, sequence), entry, value)?;
      if ctx.deleted_payload_existing.contains(&entry.text) {
        ctx.overwrote_deleted_payload_t = true;
      }
      cache.mark_healthy(entry.text);
    }
    ChainStatus::BlockedOn(blocker) => {
      cache
        .dependents
        .entry(blocker)
        .or_default()
        .push(PutWaiter::Candidate(index));
    }
    ChainStatus::Unresolvable => {}
  }
  Ok(())
}

/// Handles one woken [`PutWaiter`] after its blocker entered `cache.known_healthy`.
fn wake_put_waiter(
  rows: &mut dyn crate::store::RowStore,
  target: (u128, u64),
  entries: &[TextEntry],
  waiter: PutWaiter,
  (ctx, cache): (&mut PutPromoteCtx<'_>, &mut PutChainCache<PutWaiter>),
  (value, scratch): (&mut Vec<u8>, &mut Vec<u8>),
) -> Result<(), StoreError> {
  match waiter {
    PutWaiter::Existing(text_id) => {
      if !cache.known_healthy.contains(&text_id) {
        cache.mark_healthy(text_id);
      }
      Ok(())
    }
    PutWaiter::Candidate(index) => match entries.get(index) {
      Some(entry) => {
        try_promote_put_candidate(rows, target, (index, entry), ctx, cache, (value, scratch))
      }
      None => Ok(()),
    },
  }
}

/// Drains `cache.newly_healthy`, waking every dependent waiter in deterministic registration order.
fn drain_newly_healthy(
  rows: &mut dyn crate::store::RowStore,
  target: (u128, u64),
  entries: &[TextEntry],
  ctx: &mut PutPromoteCtx<'_>,
  cache: &mut PutChainCache<PutWaiter>,
  (value, scratch): (&mut Vec<u8>, &mut Vec<u8>),
) -> Result<(), StoreError> {
  while let Some(healed) = cache.newly_healthy.pop_front() {
    let Some(waiters) = cache.dependents.remove(&healed) else {
      continue;
    };
    for waiter in waiters {
      wake_put_waiter(
        rows,
        target,
        entries,
        waiter,
        (ctx, cache),
        (value, scratch),
      )?;
    }
  }
  Ok(())
}

/// Writes fallback `T` rows for any `put_entries` candidates that did not achieve a rooted live-`P`
/// chain during fixed-point promotion: inserts absent `T` rows (preserving first-entry semantics
/// for brand-new texts) and upgrades existing dead-`P` rows when the incoming entry has a live `P`
/// row.
fn should_write_fallback_text(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  entry: &TextEntry,
  scratch: &mut Vec<u8>,
) -> Result<bool, StoreError> {
  let Some(existing) = read_text_row(rows, repository, &entry.text, scratch)? else {
    return Ok(true);
  };
  if payload_live_for_place(rows, &existing.place, scratch)? {
    return Ok(false);
  }
  payload_live_for_place(rows, &entry.place, scratch)
}

/// Applies fallback `T` writes for `put_entries` candidates left unpromoted after memoized
/// worklist convergence.
fn apply_put_candidate_fallbacks(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  entries: &[TextEntry],
  (pending, known_healthy): (&[usize], &std::collections::HashSet<Identity>),
  ctx: &mut PutPromoteCtx<'_>,
  (value, scratch): (&mut Vec<u8>, &mut Vec<u8>),
) -> Result<(), StoreError> {
  for &index in pending {
    if let Some(entry) = entries.get(index)
      && !known_healthy.contains(&entry.text)
      && should_write_fallback_text(rows, repository, entry, scratch)?
    {
      write_text_row(rows, (repository, sequence), entry, value)?;
      if ctx.deleted_payload_existing.contains(&entry.text) {
        ctx.overwrote_deleted_payload_t = true;
      }
    }
  }
  Ok(())
}

/// Snapshots pre-fallback existing `T` rows for unpromoted identities in `existing_pending` so
/// dead-`P` original rows stay watched even if Phase C3 overwrites them with a live-`P` delta.
fn snapshot_unpromoted_existing(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  existing_pending: &[Identity],
  known_healthy: &std::collections::HashSet<Identity>,
  scratch: &mut Vec<u8>,
) -> Result<Vec<(Identity, TextRow)>, StoreError> {
  let mut prior = Vec::new();
  for &text_id in existing_pending {
    if !known_healthy.contains(&text_id)
      && let Some(row) = read_text_row(rows, repository, &text_id, scratch)?
    {
      prior.push((text_id, row));
    }
  }
  Ok(prior)
}

/// Collects watched missing/unhealthy bases and dead payloads for any entries left unpromoted by
/// `promote_pending_puts` (zero work when all pending entries converged healthy).
fn collect_unpromoted_put_watch(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  entries: &[TextEntry],
  (pending, prior_existing): (&[usize], &[(Identity, TextRow)]),
  cache: PutChainCache<PutWaiter>,
) -> Result<RepoWatch, StoreError> {
  let mut collector = WatchCollector::new(cache.known_healthy, cache.payload_lens);
  for &(text_id, row) in prior_existing {
    collector.watch.texts.insert(text_id);
    collector.watch_place_and_base(rows, repository, &row.place, row.base)?;
  }
  for &index in pending {
    if let Some(entry) = entries.get(index)
      && !collector.known_healthy.contains(&entry.text)
    {
      collector.watch.texts.insert(entry.text);
      collector.watch_place_and_base(rows, repository, &entry.place, entry.base)?;
    }
  }
  Ok(collector.watch)
}

/// Watches each `T` row Phase B wrote fresh that a cold rebuild would find unhealthy (a dead
/// payload, or a base chain not reaching a live whole text), as [`collect_unpromoted_put_watch`]
/// watches deferred entries, so live, reopened, and rebuilt `W` rows agree. Runs after promotion,
/// which can heal a base a fresh row names. Tracks the most recent healthy entry inline so linear
/// revlog chains resolve in O(1) without inserting every leaf into a `HashSet`, falling back to
/// memoized [`StaticHealthCache::is_healthy_within`] only for non-adjacent bases (A-946 R18 B1).
fn collect_fresh_put_watch(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  entries: &[TextEntry],
  (fresh, bound): (&[usize], &WalkBound<'_>),
  (known_healthy, payload_lens, scratch): (
    std::collections::HashSet<Identity>,
    &mut PayloadLenCache,
    &mut Vec<u8>,
  ),
) -> Result<RepoWatch, StoreError> {
  let mut health = StaticHealthCache {
    healthy: known_healthy,
    unhealthy: std::collections::HashSet::new(),
  };
  let mut last_healthy: Option<Identity> = None;
  let mut unhealthy = Vec::new();
  for entry in fresh.iter().filter_map(|&index| entries.get(index)) {
    let healthy = cached_payload_live(rows, &entry.place, payload_lens, scratch)?
      && match entry.base {
        None => true,
        Some(base) if last_healthy == Some(base) => true,
        Some(base) => {
          health.is_healthy_within(rows, (repository, base), bound, (payload_lens, scratch))?
        }
      };
    if healthy {
      last_healthy = Some(entry.text);
    } else {
      health.unhealthy.insert(entry.text);
      unhealthy.push(entry);
    }
  }
  if unhealthy.is_empty() {
    return Ok(RepoWatch::default());
  }
  let mut collector = WatchCollector::new(health.healthy, core::mem::take(payload_lens));
  for entry in unhealthy {
    collector.watch.texts.insert(entry.text);
    collector.watch_place_and_base(rows, repository, &entry.place, entry.base)?;
  }
  Ok(collector.watch)
}

/// Runs Phase C2 (memoized O(N) worklist promotion, each incoming entry's base walk bounded by
/// `bound`) and Phase C3 (fallbacks) for `pending_set`, returning
/// `(watch, overwrote_deleted_payload_t, known_healthy)` for entries left unpromoted and restoring
/// `state.payload_lens` when all pending entries converged healthy.
fn promote_pending_puts(
  rows: &mut dyn crate::store::RowStore,
  (target, bound): ((u128, u64), &WalkBound<'_>),
  entries: &[TextEntry],
  pending_set: PendingPutSet,
  state: &mut PutIndexState<'_>,
) -> Result<(RepoWatch, bool, std::collections::HashSet<Identity>), StoreError> {
  let mut cache = PutChainCache::with_payload_lens(
    pending_set.known_healthy,
    core::mem::take(&mut state.payload_lens),
  );
  let mut ctx = PutPromoteCtx {
    pending_texts: &pending_set.pending_texts,
    bound,
    deleted_payload_existing: &state.deleted_payload_existing,
    overwrote_deleted_payload_t: false,
  };
  register_existing_put_waiters(
    rows,
    target.0,
    &pending_set.existing_pending,
    ctx.pending_texts,
    &mut cache,
    &mut state.scratch,
  )?;
  drain_newly_healthy(
    rows,
    target,
    entries,
    &mut ctx,
    &mut cache,
    (&mut state.value, &mut state.scratch),
  )?;
  for &index in &pending_set.pending {
    if let Some(entry) = entries.get(index) {
      try_promote_put_candidate(
        rows,
        target,
        (index, entry),
        &mut ctx,
        &mut cache,
        (&mut state.value, &mut state.scratch),
      )?;
      drain_newly_healthy(
        rows,
        target,
        entries,
        &mut ctx,
        &mut cache,
        (&mut state.value, &mut state.scratch),
      )?;
    }
  }
  let any_unpromoted = pending_set
    .pending_texts
    .iter()
    .any(|id| !cache.known_healthy.contains(id));
  if !any_unpromoted {
    state.payload_lens = cache.payload_lens;
    return Ok((
      RepoWatch::default(),
      ctx.overwrote_deleted_payload_t,
      cache.known_healthy,
    ));
  }
  let prior_existing = snapshot_unpromoted_existing(
    rows,
    target.0,
    &pending_set.existing_pending,
    &cache.known_healthy,
    &mut state.scratch,
  )?;
  apply_put_candidate_fallbacks(
    rows,
    target,
    entries,
    (&pending_set.pending, &cache.known_healthy),
    &mut ctx,
    (&mut state.value, &mut state.scratch),
  )?;
  let watch = collect_unpromoted_put_watch(
    rows,
    target.0,
    entries,
    (&pending_set.pending, &prior_existing),
    cache,
  )?;
  Ok((
    watch,
    ctx.overwrote_deleted_payload_t,
    std::collections::HashSet::new(),
  ))
}

/// Puts the `K`, `H`, `I`, and `T` rows for already-decoded `entries` of a landed changeset's
/// `Texts` section (A-645's derived per-path read form): at its landing and again at recovery
/// replay, after the caller has validated and decoded the section before mutating any row.
/// Unique absent `T` rows write directly in O(1); already-existing and duplicate-absent entries
/// run strictly O(N) memoized static health filtering and dependency-worklist promotion so healthy
/// existing `T` and `I` rows stay owned by their original landing while unhealthy (cyclic,
/// dangling, or dead-`P`) `T` rows and dead-`P` `I` rows heal cleanly. Every walk from an entry's
/// base is bounded by one [`WalkBound`] of `entries` and `watched` (the repository's watched texts),
/// and an existing text's own chain is walked whole. Returns [`PutEntriesOutcome`]
/// carrying watched bases/payloads for unpromoted `T` or dead-`P` `I` rows and whether any
/// existing `T` row referencing `deleted_payloads` was overwritten.
///
/// # Errors
/// [`StoreError::BadRow`] if `entries` overflows `u32` ordinals; the engine's refusals.
pub(crate) fn put_entries(
  rows: &mut dyn crate::store::RowStore,
  header: &crate::log::Header,
  entries: Vec<TextEntry>,
  (deleted_payloads, watched): (&[Identity], Option<&std::collections::HashSet<Identity>>),
) -> Result<PutEntriesOutcome, StoreError> {
  if entries
    .len()
    .checked_sub(1)
    .is_some_and(|last| u32::try_from(last).is_err())
  {
    return Err(StoreError::BadRow);
  }
  let deleted_set: Option<std::collections::HashSet<Identity>> =
    (!deleted_payloads.is_empty()).then(|| deleted_payloads.iter().copied().collect());
  let written = WrittenTexts::from_entries(&entries);
  let bound = WalkBound {
    written: &written,
    watched,
  };
  let mut keys = PutKeyBuffers::new(header.repository, header.sequence);
  let mut state = PutIndexState::new(deleted_set.as_ref());
  let mut deferred = Vec::new();
  let mut fresh = Vec::new();
  for (index, entry) in entries.iter().enumerate() {
    let ordinal = u32::try_from(index).map_err(|_| StoreError::BadRow)?;
    let is_duplicate = written.is_duplicate(&entry.text);
    match put_entry_indexes(
      rows,
      header.sequence,
      (index, ordinal, is_duplicate),
      entry,
      (&mut keys, &mut state),
    )? {
      Some(item) => deferred.push(item),
      None => fresh.push(index),
    }
  }
  let (mut watch, overwrote_deleted_payload_t, known_healthy) = if deferred.is_empty() {
    (
      RepoWatch::default(),
      false,
      std::collections::HashSet::new(),
    )
  } else {
    let pending_set = filter_unhealthy_pending(
      rows,
      header.repository,
      &entries,
      &deferred,
      &mut state.scratch,
    )?;
    if pending_set.pending.is_empty() {
      (RepoWatch::default(), false, pending_set.known_healthy)
    } else {
      promote_pending_puts(
        rows,
        ((header.repository, header.sequence), &bound),
        &entries,
        pending_set,
        &mut state,
      )?
    }
  };
  let fresh_watch = collect_fresh_put_watch(
    rows,
    header.repository,
    &entries,
    (&fresh, &bound),
    (known_healthy, &mut state.payload_lens, &mut state.scratch),
  )?;
  watch.texts.extend(fresh_watch.texts);
  watch.text_payloads.extend(fresh_watch.text_payloads);
  watch.tool_payloads.extend(state.tool_watch_payloads);
  Ok(PutEntriesOutcome {
    watch,
    overwrote_deleted_payload_t,
    healed_dead_tool: state.healed_dead_tool,
  })
}

/// Appends a text row's value of `entry`, landed at `sequence`: the sequence, the length, the base's mark and identity,
/// the place ([`TEXT_VALUE_BYTES`]).
fn put_row_value(value: &mut Vec<u8>, sequence: u64, entry: &TextEntry) {
  value.extend_from_slice(&sequence.to_le_bytes());
  value.extend_from_slice(&entry.len.to_le_bytes());
  value.push(mark_of(entry.base.is_some(), entry.form));
  value.extend_from_slice(&entry.base.unwrap_or([0; IDENTITY]));
  value.extend_from_slice(&entry.place.payload);
  value.extend_from_slice(&entry.place.offset.to_le_bytes());
  value.extend_from_slice(&entry.place.len.to_le_bytes());
}

/// A text row's key.
fn text_key(repository: u128, text: &Identity) -> [u8; TEXT_KEY_BYTES] {
  let mut key = [0u8; TEXT_KEY_BYTES];
  let (tag, rest) = key.split_at_mut(1);
  if let Some(tag) = tag.first_mut() {
    *tag = TEXTS;
  }
  let (repo, identity) = rest.split_at_mut(REPOSITORY);
  repo.copy_from_slice(&repository.to_be_bytes());
  identity.copy_from_slice(text);
  key
}

/// What reads back a changeset's text entries by `(repository, sequence)`, over the store's rows:
/// the store's own reader, lent to [`forget_rows`], [`forget_rows_by_sequence`],
/// [`heal_unhealthy_repo`], [`refresh_repo_watches`], and [`heal_deleted_payloads`].
pub(crate) type EntriesOf<'a> =
  dyn FnMut(&mut dyn crate::store::RowStore, u128, u64) -> Result<Vec<TextEntry>, StoreError> + 'a;

/// Controls whether retiring `T` rows immediately scans surviving `T` rows in the repository to
/// heal broken upstream-base dependents or defers that scan until replacement texts are indexed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurvivorHealing {
  /// Scan and heal broken surviving dependents immediately (`Store::forget`).
  Immediate,
  /// Skip repository-wide survivor scanning now; report `needs_survivor_heal` so the caller runs
  /// [`heal_unhealthy_repo`] once replacement texts are indexed.
  Deferred,
}

/// Outcome of forgetting a changeset's `K`, `H`, `T`, and `I` rows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ForgetOutcome {
  pub(crate) rows_changed: u64,
  pub(crate) needs_survivor_heal: bool,
  pub(crate) watch_update: WatchUpdate,
  pub(crate) dead_tool_payloads: std::collections::HashSet<Identity>,
  pub(crate) promoted_payloads: std::collections::HashSet<Identity>,
}

/// A keeper row's key.
fn keeper_key(
  repository: u128,
  text: &Identity,
  (sequence, ordinal): (u64, u32),
) -> [u8; KEEPER_KEY_BYTES] {
  let mut key = [0u8; KEEPER_KEY_BYTES];
  let (repository, sequence, ordinal) = (
    repository.to_be_bytes(),
    sequence.to_be_bytes(),
    ordinal.to_be_bytes(),
  );
  // Each field in turn, by checked splits: the key's length is the fields' sum (`KEEPER_KEY_BYTES`), so every split
  // holds; none can run past the key.
  let fields: [&[u8]; 5] = [&[KEEPERS], &repository, text, &sequence, &ordinal];
  let mut rest: &mut [u8] = &mut key;
  for field in fields {
    let Some((head, tail)) = rest.split_at_mut_checked(field.len()) else {
      break;
    };
    head.copy_from_slice(field);
    rest = tail;
  }
  key
}

/// The keepers of repository `repository`'s text `text` (excluding `exclude` when `Some`), oldest
/// first: each changeset's sequence and its entry's place in its section.
fn keepers_of(
  rows: &mut dyn crate::store::RowStore,
  (repository, text): (u128, &Identity),
  exclude: Option<u64>,
) -> Result<Vec<(u64, u32)>, StoreError> {
  let full = keeper_key(repository, text, (0, 0));
  let prefix = full
    .get(..1 + REPOSITORY + IDENTITY)
    .ok_or(StoreError::BadRow)?;
  let end = prefix_end(prefix);
  let (mut found, mut start, mut next) = (Vec::new(), prefix.to_vec(), Vec::new());
  loop {
    let mut page = mantle_engine::rows::Rows::default();
    let more = rows.scan(&start, end.as_deref(), KEEPERS_A_SCAN, &mut page, &mut next)?;
    for (key, value) in page.iter() {
      // Exact key length and empty value required on every `K` row touched during forget or heal.
      if key.len() != KEEPER_KEY_BYTES || !value.is_empty() {
        return Err(StoreError::BadRow);
      }
      let (sequence, ordinal) = key
        .get(KEEPER_SEQUENCE_AT..)
        .and_then(|rest| rest.split_first_chunk::<LONG>())
        .and_then(|(sequence, rest)| {
          let ordinal = rest.first_chunk::<ORDINAL>()?;
          Some((u64::from_be_bytes(*sequence), u32::from_be_bytes(*ordinal)))
        })
        .ok_or(StoreError::BadRow)?;
      if exclude != Some(sequence) {
        found.push((sequence, ordinal));
      }
    }
    if !more {
      return Ok(found);
    }
    core::mem::swap(&mut start, &mut next);
  }
}

/// Format: the repository-scoped table prefix: the table tag and big-endian repository id.
const REPO_PREFIX_BYTES: usize = 1 + REPOSITORY;
/// Format: bytes of a text row's key and value combined, used to bound per-page fallback scans.
const TEXT_ROW_ENTRY_BYTES: usize = TEXT_KEY_BYTES + TEXT_VALUE_BYTES;
/// Format: the keeper rows a scan's page reads: a page of the engine's scan, not a tuning of the forgetting.
const KEEPERS_A_SCAN: usize = 256;

/// Per-call cache of decoded keeper `Texts` sections keyed by `(repository, sequence)`, dropped
/// immediately when `forget_rows`, `forget_rows_by_sequence`, `heal_unhealthy_repo`,
/// `refresh_repo_watches`, or `heal_deleted_payloads` returns so each
/// distinct keeper changeset is read from the log and decoded at most once per operation.
#[derive(Default)]
struct KeeperTextsCache {
  sections: std::collections::HashMap<(u128, u64), Option<Vec<TextEntry>>>,
}

impl KeeperTextsCache {
  /// Loads and caches `(repository, keeper)` via `entries_of` on first access, logging and
  /// caching `None` once when the keeper fails verification (`LogError::Corrupt`).
  fn load_section(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    (repository, keeper): (u128, u64),
    entries_of: &mut EntriesOf<'_>,
  ) -> Result<(), StoreError> {
    let key = (repository, keeper);
    if self.sections.contains_key(&key) {
      return Ok(());
    }
    let loaded = match entries_of(rows, repository, keeper) {
      Ok(entries) => Some(entries),
      Err(StoreError::Log(crate::log::LogError::Corrupt(what))) => {
        slates_machine::log_line!(
          "slates-store: forget skipped corrupt keeper repo={repository} seq={keeper} ({what})"
        );
        None
      }
      Err(error) => return Err(error),
    };
    self.sections.insert(key, loaded);
    Ok(())
  }

  /// Borrows keeper `(repository, keeper, ordinal)` from the cache (loading on first access).
  fn entry_ref(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    (repository, keeper, ordinal): (u128, u64, u32),
    entries_of: &mut EntriesOf<'_>,
  ) -> Result<Option<&TextEntry>, StoreError> {
    self.load_section(rows, (repository, keeper), entries_of)?;
    Ok(self.cached_entry(repository, keeper, ordinal))
  }

  /// Borrows an already-loaded keeper `(repository, keeper, ordinal)` from the cache without I/O.
  fn cached_entry(&self, repository: u128, keeper: u64, ordinal: u32) -> Option<&TextEntry> {
    let at = usize::try_from(ordinal).ok()?;
    self
      .sections
      .get(&(repository, keeper))
      .and_then(Option::as_ref)
      .and_then(|entries| entries.get(at))
  }
}

/// Returns `true` when `place.payload` has a live `P` row in `rows` whose landed length covers
/// `place.offset..place.offset + place.len`.
fn payload_live_for_place(
  rows: &mut dyn crate::store::RowStore,
  place: &Place,
  scratch: &mut Vec<u8>,
) -> Result<bool, StoreError> {
  scratch.clear();
  let key = crate::store::content_key(&place.payload);
  if !rows.get(&key, scratch)? {
    return Ok(false);
  }
  let landed_len = checked_landed_len(rows, &key, scratch)?;
  Ok(
    place
      .offset
      .checked_add(place.len)
      .is_some_and(|end| end <= landed_len),
  )
}

/// The landed length of the `P` row `value` under `key`, refusing [`StoreError::BadRow`] when it
/// does not decode or, where `rows` knows the log its rows index, names bytes outside it (a row
/// already in the engine may not name the bytes of a record landing now; A-946 R19).
fn checked_landed_len(
  rows: &dyn crate::store::RowStore,
  key: &[u8],
  value: &[u8],
) -> Result<u64, StoreError> {
  let (offset, landed_len) = crate::store::decode_content(value).ok_or(StoreError::BadRow)?;
  let within = rows
    .payload_bounds_for(key)
    .is_none_or(|(preamble_len, end)| {
      offset >= preamble_len
        && offset
          .checked_add(landed_len)
          .is_some_and(|stop| stop <= end)
    });
  if within {
    Ok(landed_len)
  } else {
    Err(StoreError::BadRow)
  }
}

/// Reads and decodes `T[text]` in `repository`: `Ok(None)` when absent, [`StoreError::BadRow`]
/// when present but malformed, so damage is never mistaken for a missing text.
fn read_text_row(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  text: &Identity,
  scratch: &mut Vec<u8>,
) -> Result<Option<TextRow>, StoreError> {
  scratch.clear();
  if !rows.get(&text_key(repository, text), scratch)? {
    return Ok(None);
  }
  decode_row(scratch).map(Some).ok_or(StoreError::BadRow)
}

/// Writes `T[entry.text]` for `(repository, sequence)` using reusable `value` buffer.
fn write_text_row(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  entry: &TextEntry,
  value: &mut Vec<u8>,
) -> Result<(), StoreError> {
  value.clear();
  put_row_value(value, sequence, entry);
  rows.put(&text_key(repository, &entry.text), value)?;
  Ok(())
}

/// One retired `T` row (`text_id` plus optional original raw bytes to restore if this was an
/// unforgotten surviving row whose own payload is still live or whose keepers are unreadable).
struct RetiredText {
  text_id: Identity,
  restore_if_unreadable: Option<Vec<u8>>,
}

/// Retired `T` rows grouped by repository in deterministic order for payload-deletion healing.
type AffectedRepoTexts = std::collections::BTreeMap<u128, Vec<RetiredText>>;

/// One retired `T` row awaiting keeper promotion after all `T` rows owned by the forgotten
/// sequence (or broken by a deleted payload/upstream base) have been deleted from `rows`.
struct PendingText {
  text_id: Identity,
  keepers: Vec<(u64, u32)>,
  /// Original raw `T` row bytes for an unforgotten surviving `T` row so fallbacks preserve its
  /// live-`P` entry (or keep `BadRow` on unreadable dead-`P` rows instead of silently returning
  /// `Ok(None)`). `None` for texts owned by the forgotten sequence itself.
  restore_if_unreadable: Option<Vec<u8>>,
}

/// Shared mutable state across fixed-point promotion runs for one repository.
struct PromoteState<'a> {
  keeper_cache: &'a mut KeeperTextsCache,
  known_healthy: std::collections::HashSet<Identity>,
  promoted_payloads: std::collections::HashSet<Identity>,
  held: Vec<u8>,
  scratch: Vec<u8>,
}

/// A keeper candidate waiting for an unresolved pending base to become healthy during
/// `run_promotion_fixed_point`.
#[derive(Clone, Copy)]
struct KeeperWaiter {
  pending_idx: usize,
  keeper: u64,
  ordinal: u32,
}

/// Mutable worklist state for one O(N) memoized fixed-point promotion run.
struct PromoteWorklist<'a> {
  pending_texts: std::collections::HashSet<Identity>,
  cache: PutChainCache<KeeperWaiter>,
  promoted: Vec<bool>,
  promoted_payloads: &'a mut std::collections::HashSet<Identity>,
  held: &'a mut Vec<u8>,
  scratch: &'a mut Vec<u8>,
}

/// Fallback keeper classified by whether its `place` has a live `P` row.
enum FallbackKeeper {
  LivePayload(u64, TextEntry),
  DeadPayload(u64, TextEntry),
}

/// Loads surviving keepers for every item in `retired`, returning `(pending, had_permanent_loss)`
/// where `had_permanent_loss` is true if any retired text had zero surviving keepers.
fn load_pending_texts(
  rows: &mut dyn crate::store::RowStore,
  (repository, exclude): (u128, Option<u64>),
  retired: Vec<RetiredText>,
) -> Result<(Vec<PendingText>, bool), StoreError> {
  let mut pending = Vec::new();
  let mut had_permanent_loss = false;
  for item in retired {
    let keepers = keepers_of(rows, (repository, &item.text_id), exclude)?;
    if keepers.is_empty() {
      had_permanent_loss = true;
    } else {
      pending.push(PendingText {
        text_id: item.text_id,
        keepers,
        restore_if_unreadable: item.restore_if_unreadable,
      });
    }
  }
  Ok((pending, had_permanent_loss))
}

/// Selects a fallback keeper when no rooted acyclic live-`P` keeper exists for `text_id`: prefers
/// the first readable matching keeper with a live `P` row, falling back to the first readable
/// matching keeper if none has a live `P` row.
fn find_fallback_keeper(
  rows: &mut dyn crate::store::RowStore,
  (repository, text_id): (u128, &Identity),
  keepers: &[(u64, u32)],
  entries_of: &mut EntriesOf<'_>,
  state: &mut PromoteState<'_>,
) -> Result<Option<FallbackKeeper>, StoreError> {
  let mut first_dead: Option<(u64, TextEntry)> = None;
  for &(keeper, ordinal) in keepers {
    let Some(kept) = state
      .keeper_cache
      .entry_ref(rows, (repository, keeper, ordinal), entries_of)?
      .filter(|kept| kept.text == *text_id)
    else {
      continue;
    };
    if payload_live_for_place(rows, &kept.place, &mut state.scratch)? {
      return Ok(Some(FallbackKeeper::LivePayload(keeper, kept.clone())));
    }
    if first_dead.is_none() {
      first_dead = Some((keeper, kept.clone()));
    }
  }
  Ok(first_dead.map(|(keeper, kept)| FallbackKeeper::DeadPayload(keeper, kept)))
}

/// Applies `status` for `kept` at `waiter`: writes `T` and marks `text_id` healthy on
/// `ChainStatus::Healthy`, or queues `waiter` under `blocker` on `ChainStatus::BlockedOn(blocker)`
/// (ignoring self-blocks). Returns `Ok(true)` when `waiter.pending_idx` was promoted.
fn apply_keeper_chain_status(
  rows: &mut dyn crate::store::RowStore,
  (repository, text_id): (u128, Identity),
  waiter: KeeperWaiter,
  kept: &TextEntry,
  status: ChainStatus,
  work: &mut PromoteWorklist<'_>,
) -> Result<bool, StoreError> {
  match status {
    ChainStatus::Healthy => {
      write_text_row(rows, (repository, waiter.keeper), kept, work.held)?;
      work.promoted_payloads.insert(kept.place.payload);
      if let Some(flag) = work.promoted.get_mut(waiter.pending_idx) {
        *flag = true;
      }
      work.cache.mark_healthy(text_id);
      Ok(true)
    }
    ChainStatus::BlockedOn(blocker) if blocker != text_id => {
      work
        .cache
        .dependents
        .entry(blocker)
        .or_default()
        .push(waiter);
      Ok(false)
    }
    ChainStatus::BlockedOn(_) | ChainStatus::Unresolvable => Ok(false),
  }
}

/// Evaluates one `(keeper, ordinal)` candidate for `pending[pending_idx]`: writes `T` and queues
/// `text_id` on `work.cache.newly_healthy` when rooted and live-`P`, or registers a
/// [`KeeperWaiter`] under its pending blocker when blocked on another pending text.
fn evaluate_keeper_for_pending(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  (pending_idx, text_id): (usize, Identity),
  (keeper, ordinal): (u64, u32),
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
  work: &mut PromoteWorklist<'_>,
) -> Result<bool, StoreError> {
  let Some(kept) = keeper_cache
    .entry_ref(rows, (repository, keeper, ordinal), entries_of)?
    .filter(|kept| kept.text == text_id)
  else {
    return Ok(false);
  };
  if !work
    .cache
    .payload_live_for_place(rows, &kept.place, work.scratch)?
  {
    return Ok(false);
  }
  let status = match kept.base {
    None => ChainStatus::Healthy,
    Some(base) => check_base_chain_memoized(
      rows,
      repository,
      base,
      (&work.pending_texts, None),
      &mut work.cache,
      work.scratch,
    )?,
  };
  apply_keeper_chain_status(
    rows,
    (repository, text_id),
    KeeperWaiter {
      pending_idx,
      keeper,
      ordinal,
    },
    kept,
    status,
    work,
  )
}

/// Wakes one [`KeeperWaiter`] after its pending blocker entered `work.cache.known_healthy`.
fn wake_keeper_waiter(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  pending: &[PendingText],
  waiter: KeeperWaiter,
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
  work: &mut PromoteWorklist<'_>,
) -> Result<(), StoreError> {
  if work
    .promoted
    .get(waiter.pending_idx)
    .copied()
    .unwrap_or(true)
  {
    return Ok(());
  }
  let Some(item) = pending.get(waiter.pending_idx) else {
    return Ok(());
  };
  let Some(kept) = keeper_cache
    .entry_ref(
      rows,
      (repository, waiter.keeper, waiter.ordinal),
      entries_of,
    )?
    .filter(|kept| kept.text == item.text_id)
  else {
    return Ok(());
  };
  let status = match kept.base {
    None => ChainStatus::Healthy,
    Some(base) => check_base_chain_memoized(
      rows,
      repository,
      base,
      (&work.pending_texts, None),
      &mut work.cache,
      work.scratch,
    )?,
  };
  let _ = apply_keeper_chain_status(rows, (repository, item.text_id), waiter, kept, status, work)?;
  Ok(())
}

/// Drains `work.cache.newly_healthy` in deterministic FIFO order until fixed-point convergence.
fn drain_keeper_worklist(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  pending: &[PendingText],
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
  work: &mut PromoteWorklist<'_>,
) -> Result<(), StoreError> {
  while let Some(healed) = work.cache.newly_healthy.pop_front() {
    let Some(waiters) = work.cache.dependents.remove(&healed) else {
      continue;
    };
    for waiter in waiters {
      wake_keeper_waiter(
        rows,
        repository,
        pending,
        waiter,
        (entries_of, keeper_cache),
        work,
      )?;
    }
  }
  Ok(())
}

/// Converges `pending` in strictly O(N) time using a memoized [`PutChainCache`] and dependency
/// worklist, returning any items left unpromoted in their original order.
fn run_promotion_fixed_point(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  pending: Vec<PendingText>,
  entries_of: &mut EntriesOf<'_>,
  state: &mut PromoteState<'_>,
) -> Result<Vec<PendingText>, StoreError> {
  if pending.is_empty() {
    return Ok(pending);
  }
  let pending_texts: std::collections::HashSet<Identity> =
    pending.iter().map(|item| item.text_id).collect();
  let mut work = PromoteWorklist {
    pending_texts,
    cache: PutChainCache::new(core::mem::take(&mut state.known_healthy)),
    promoted: vec![false; pending.len()],
    promoted_payloads: &mut state.promoted_payloads,
    held: &mut state.held,
    scratch: &mut state.scratch,
  };
  for (pending_idx, item) in pending.iter().enumerate() {
    for &keeper_ref in &item.keepers {
      if evaluate_keeper_for_pending(
        rows,
        repository,
        (pending_idx, item.text_id),
        keeper_ref,
        (entries_of, state.keeper_cache),
        &mut work,
      )? {
        break;
      }
    }
  }
  drain_keeper_worklist(
    rows,
    repository,
    &pending,
    (entries_of, state.keeper_cache),
    &mut work,
  )?;
  state.known_healthy = work.cache.known_healthy;
  let unpromoted = pending
    .into_iter()
    .zip(work.promoted)
    .filter_map(|(item, done)| (!done).then_some(item))
    .collect();
  Ok(unpromoted)
}

/// Scans every surviving `T` row in `repository` in linear O(T_repo) time using a shared
/// [`StaticHealthCache`], returning `(unhealthy_rows, healthy_ids)`.
fn collect_unhealthy_survivors(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  per_page: usize,
) -> Result<(Vec<RetiredText>, std::collections::HashSet<Identity>), StoreError> {
  let prefix = repo_prefix(TEXTS, repository);
  let mut health = StaticHealthCache::default();
  let mut scratch = Vec::new();
  let mut unhealthy = Vec::new();
  scan_prefix(rows, &prefix, per_page, |rows, key, entry| {
    if key.len() != TEXT_KEY_BYTES {
      return Err(StoreError::BadRow);
    }
    let text_id: Identity = key
      .get(REPO_PREFIX_BYTES..TEXT_KEY_BYTES)
      .and_then(|bytes| bytes.try_into().ok())
      .ok_or(StoreError::BadRow)?;
    let row = decode_row(entry).ok_or(StoreError::BadRow)?;
    if !health.is_healthy(rows, repository, text_id, Some(row), &mut scratch)? {
      unhealthy.push(RetiredText {
        text_id,
        restore_if_unreadable: Some(entry.to_vec()),
      });
    }
    Ok(())
  })?;
  Ok((unhealthy, health.healthy))
}

/// Retires surviving unhealthy `T` rows in `repository` that have surviving keepers into `pending`
/// so upstream-base dependents (dangling or cyclic after an upstream retirement) can promote a
/// healthy whole/acyclic keeper.
fn retire_unhealthy_survivors(
  rows: &mut dyn crate::store::RowStore,
  (repository, exclude): (u128, Option<u64>),
  per_page: usize,
  pending: &mut Vec<PendingText>,
) -> Result<bool, StoreError> {
  let (unhealthy, _) = collect_unhealthy_survivors(rows, repository, per_page)?;
  if unhealthy.is_empty() {
    return Ok(false);
  }
  let mut added = false;
  for item in unhealthy {
    let keepers = keepers_of(rows, (repository, &item.text_id), exclude)?;
    if keepers.is_empty() {
      continue;
    }
    rows.delete(&text_key(repository, &item.text_id))?;
    pending.push(PendingText {
      text_id: item.text_id,
      keepers,
      restore_if_unreadable: item.restore_if_unreadable,
    });
    added = true;
  }
  Ok(added)
}

/// Returns `true` when `raw`'s `T` row `place` still has a live `P` row; a `raw` that does not
/// decode is refused [`StoreError::BadRow`].
fn raw_row_has_live_payload(
  rows: &mut dyn crate::store::RowStore,
  raw: &[u8],
  scratch: &mut Vec<u8>,
) -> Result<bool, StoreError> {
  let orig = decode_row(raw).ok_or(StoreError::BadRow)?;
  payload_live_for_place(rows, &orig.place, scratch)
}

/// Writes the fallback `T` row for one unpromoted [`PendingText`]: preserves original live-`P`
/// unforgotten survivor rows intact (never clobbering them to older broken keepers), upgrades
/// dead-`P` unforgotten survivors only when a live-`P` fallback keeper exists (else restores raw),
/// and selects the best readable fallback keeper for retired rows of the forgotten sequence.
fn apply_retired_fallback_item(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  item: &PendingText,
  entries_of: &mut EntriesOf<'_>,
  state: &mut PromoteState<'_>,
) -> Result<(), StoreError> {
  if let Some(raw) = item.restore_if_unreadable.as_deref() {
    if raw_row_has_live_payload(rows, raw, &mut state.scratch)? {
      rows.put(&text_key(repository, &item.text_id), raw)?;
      return Ok(());
    }
    if let Some(FallbackKeeper::LivePayload(keeper, kept)) = find_fallback_keeper(
      rows,
      (repository, &item.text_id),
      &item.keepers,
      entries_of,
      state,
    )? {
      write_text_row(rows, (repository, keeper), &kept, &mut state.held)?;
      state.promoted_payloads.insert(kept.place.payload);
    } else {
      rows.put(&text_key(repository, &item.text_id), raw)?;
    }
    return Ok(());
  }
  if let Some(
    FallbackKeeper::LivePayload(keeper, kept) | FallbackKeeper::DeadPayload(keeper, kept),
  ) = find_fallback_keeper(
    rows,
    (repository, &item.text_id),
    &item.keepers,
    entries_of,
    state,
  )? {
    write_text_row(rows, (repository, keeper), &kept, &mut state.held)?;
    state.promoted_payloads.insert(kept.place.payload);
  }
  Ok(())
}

/// Writes fallback keepers (or restores original unforgotten `T` rows) for items left unpromoted
/// after fixed-point convergence.
fn apply_retired_fallbacks(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  pending: &[PendingText],
  entries_of: &mut EntriesOf<'_>,
  state: &mut PromoteState<'_>,
) -> Result<(), StoreError> {
  for item in pending {
    apply_retired_fallback_item(rows, repository, item, entries_of, state)?;
  }
  Ok(())
}

/// Collects the refreshed `(texts, text_payloads)` for every still-unhealthy item in `pending`
/// after `apply_retired_fallbacks` has written their final `T` rows, reusing `state.keeper_cache`
/// so keeper sections incur zero extra log reads.
fn collect_watch_for_pending(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  pending: &[PendingText],
  entries_of: &mut EntriesOf<'_>,
  state: &mut PromoteState<'_>,
) -> Result<
  (
    std::collections::HashSet<Identity>,
    std::collections::HashSet<Identity>,
  ),
  StoreError,
> {
  if pending.is_empty() {
    return Ok((
      std::collections::HashSet::new(),
      std::collections::HashSet::new(),
    ));
  }
  let mut collector = WatchCollector::new(
    core::mem::take(&mut state.known_healthy),
    PayloadLenCache::default(),
  );
  for item in pending {
    collector.watch_text_row(rows, repository, item.text_id)?;
    collector.watch_keepers(
      rows,
      (repository, item.text_id),
      &item.keepers,
      (entries_of, state.keeper_cache),
    )?;
  }
  state.known_healthy = collector.known_healthy;
  Ok((collector.watch.texts, collector.watch.text_payloads))
}

/// Atomically promotes surviving keepers for every [`RetiredText`] in `retired` after their `T`
/// rows have been deleted from `rows`: converges rooted acyclic live-`P` keepers in O(N); when any
/// retired text suffered permanent loss or stayed unpromoted, either immediately runs one linear
/// O(T_repo) survivor heal (`SurvivorHealing::Immediate`) and returns `WatchUpdate::ReplaceTexts`
/// with the exact refreshed `T` watch set, or returns `needs_survivor_heal == true`
/// (`SurvivorHealing::Deferred`) so a replacement caller runs [`heal_unhealthy_repo`] after
/// indexing replacement texts.
fn promote_retired_texts(
  rows: &mut dyn crate::store::RowStore,
  (repository, exclude): (u128, Option<u64>),
  retired: Vec<RetiredText>,
  (per_page, healing): (usize, SurvivorHealing),
  entries_of: &mut EntriesOf<'_>,
  keeper_cache: &mut KeeperTextsCache,
) -> Result<(bool, WatchUpdate, std::collections::HashSet<Identity>), StoreError> {
  let (pending, had_permanent_loss) = load_pending_texts(rows, (repository, exclude), retired)?;
  let mut state = PromoteState {
    keeper_cache,
    known_healthy: std::collections::HashSet::new(),
    promoted_payloads: std::collections::HashSet::new(),
    held: Vec::with_capacity(TEXT_VALUE_BYTES),
    scratch: Vec::new(),
  };
  let mut pending = run_promotion_fixed_point(rows, repository, pending, entries_of, &mut state)?;
  let disrupted = had_permanent_loss || !pending.is_empty();
  let scanned_repo = match healing {
    SurvivorHealing::Immediate => {
      if disrupted
        && retire_unhealthy_survivors(rows, (repository, exclude), per_page, &mut pending)?
      {
        pending = run_promotion_fixed_point(rows, repository, pending, entries_of, &mut state)?;
      }
      disrupted
    }
    SurvivorHealing::Deferred => false,
  };
  apply_retired_fallbacks(rows, repository, &pending, entries_of, &mut state)?;
  let watch_update = if scanned_repo {
    let (texts, payloads) =
      collect_watch_for_pending(rows, repository, &pending, entries_of, &mut state)?;
    WatchUpdate::ReplaceTexts { texts, payloads }
  } else {
    WatchUpdate::NoChange
  };
  let needs_survivor_heal = matches!(healing, SurvivorHealing::Deferred) && disrupted;
  Ok((needs_survivor_heal, watch_update, state.promoted_payloads))
}

/// Result of healing or refreshing one repository's unhealthy `T` and/or dead-`P` `I` rows.
#[derive(Debug, Default)]
pub(crate) struct RepoHealOutcome {
  pub(crate) texts: Option<(
    std::collections::HashSet<Identity>,
    std::collections::HashSet<Identity>,
  )>,
  pub(crate) tool_payloads: Option<std::collections::HashSet<Identity>>,
  pub(crate) promoted_payloads: std::collections::HashSet<Identity>,
}

/// Result of healing surviving `T` rows of one repository.
#[derive(Default)]
struct RepoTextHealPass {
  watch: (
    std::collections::HashSet<Identity>,
    std::collections::HashSet<Identity>,
  ),
  promoted_payloads: std::collections::HashSet<Identity>,
}

/// Scans surviving `T` rows of `repository`, heals unhealthy chains in O(N), and returns
/// [`RepoTextHealPass`].
fn heal_repo_texts_pass(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  per_page: usize,
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
) -> Result<RepoTextHealPass, StoreError> {
  let mut pending = Vec::new();
  if !retire_unhealthy_survivors(rows, (repository, None), per_page, &mut pending)? {
    return Ok(RepoTextHealPass::default());
  }
  let mut state = PromoteState {
    keeper_cache,
    known_healthy: std::collections::HashSet::new(),
    promoted_payloads: std::collections::HashSet::new(),
    held: Vec::with_capacity(TEXT_VALUE_BYTES),
    scratch: Vec::new(),
  };
  let pending = run_promotion_fixed_point(rows, repository, pending, entries_of, &mut state)?;
  apply_retired_fallbacks(rows, repository, &pending, entries_of, &mut state)?;
  let watch = collect_watch_for_pending(rows, repository, &pending, entries_of, &mut state)?;
  Ok(RepoTextHealPass {
    watch,
    promoted_payloads: state.promoted_payloads,
  })
}

/// Scans surviving `T` and/or `I` rows of `repository` (selected by `scope`) after replacement
/// indexing (`put_entries`), watched base/payload arrival, or post-`stage_checkpoint_index`
/// rebuild, promoting rooted acyclic live-`P` keepers in O(N) for unhealthy `T` rows and live-`P`
/// keepers in O(N) for dead-`P` `I` rows while preserving unhealed unforgotten rows intact.
pub(crate) fn heal_unhealthy_repo(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  page_size: usize,
  scope: RepoHealScope,
  entries_of: &mut EntriesOf<'_>,
) -> Result<RepoHealOutcome, StoreError> {
  let per_page = page_size
    .checked_div(TEXT_ROW_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut keeper_cache = KeeperTextsCache::default();
  let mut outcome = RepoHealOutcome::default();
  if scope.texts {
    let pass = heal_repo_texts_pass(rows, repository, per_page, (entries_of, &mut keeper_cache))?;
    outcome.texts = Some(pass.watch);
    outcome.promoted_payloads.extend(pass.promoted_payloads);
  }
  if scope.tools {
    let dead_tools = collect_dead_tools_in_repo(rows, repository, per_page)?;
    let mut promoted = promote_retired_tool_rows(
      rows,
      dead_tools,
      None,
      UnmatchedToolPolicy::KeepIfKeepersExist,
      (entries_of, &mut keeper_cache),
    )?;
    outcome.tool_payloads = Some(
      promoted
        .dead_payloads
        .remove(&repository)
        .unwrap_or_default(),
    );
    outcome.promoted_payloads.extend(promoted.promoted_payloads);
  }
  Ok(outcome)
}

/// Read-only watch refresh for `repository` (selected by `scope`): recomputes exact watched bases
/// and payloads from surviving `T`/`I` rows and surviving keepers without mutating `rows`, pruning
/// stale watches left behind after forgetting or replacing a non-canonical alternate keeper.
pub(crate) fn refresh_repo_watches(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  page_size: usize,
  scope: RepoHealScope,
  entries_of: &mut EntriesOf<'_>,
) -> Result<RepoHealOutcome, StoreError> {
  let per_page = page_size
    .checked_div(TEXT_ROW_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut keeper_cache = KeeperTextsCache::default();
  let mut outcome = RepoHealOutcome::default();
  if scope.texts {
    let (unhealthy, healthy) = collect_unhealthy_survivors(rows, repository, per_page)?;
    let text_ids: Vec<Identity> = unhealthy.into_iter().map(|item| item.text_id).collect();
    let watch = collect_watch_for_text_ids(
      rows,
      repository,
      &text_ids,
      healthy,
      (entries_of, &mut keeper_cache),
    )?;
    outcome.texts = Some(watch);
  }
  if scope.tools {
    let tool_payloads =
      watch_dead_tools_in_repo(rows, repository, per_page, (entries_of, &mut keeper_cache))?;
    outcome.tool_payloads = Some(tool_payloads);
  }
  Ok(outcome)
}

/// One retired or payload-affected `I` row awaiting live-`P` keeper promotion.
struct RetiredTool {
  repo: u128,
  key: Vec<u8>,
  text_id: Identity,
  path_hash: Identity,
  tool_id: Vec<u8>,
  /// Original dead `place.payload` when preserving an unforgotten surviving `I` row.
  fallback_payload: Option<Identity>,
}

/// Policy when a retired or payload-affected `I` row has no live-`P` matching surviving keeper.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UnmatchedToolPolicy {
  /// Owned by a forgotten sequence: write first dead-`P` keeper if any, else delete.
  Delete,
  /// Owned by an unforgotten surviving changeset: delete only when `(repo, text_id)` has zero `K`
  /// rows left; otherwise preserve the existing row unchanged so reads refuse `BadRow`.
  KeepIfKeepersExist,
}

/// Best surviving keeper match found so far for one `(path_hash, tool_id)` in a shared-text group.
enum ToolMatch {
  Unmatched,
  DeadPayload {
    first: (u64, u32),
    dead_payloads: Vec<Identity>,
  },
  LivePayload(u64, u32),
}

/// Per-repo dead-`P` `I` watch payloads and promoted payloads produced by
/// [`promote_retired_tool_rows`].
#[derive(Debug, Default)]
struct ToolPromotionOutcome {
  dead_payloads: std::collections::BTreeMap<u128, std::collections::HashSet<Identity>>,
  promoted_payloads: std::collections::HashSet<Identity>,
}

/// Two-level borrowed lookup table `(path_hash -> (tool_id -> ToolMatch))` for one `(repo,
/// text_id)` group: O(1) on both `path_hash` and `tool_id` with zero key allocations and no
/// lifetime coupling to `KeeperTextsCache`.
type GroupToolMatches<'g> =
  std::collections::HashMap<Identity, std::collections::HashMap<&'g [u8], ToolMatch>>;

/// Scans `keepers` (ascending `(sequence, ordinal)` order) once for a `(repo, text_id)` group,
/// matching every `(path_hash, tool_id)` in `group` in O(1) per keeper entry (first live-`P`
/// keeper wins, else first dead-`P` keeper plus every dead keeper payload) and stopping early as
/// soon as every target in `group` has a live-`P` match.
fn match_group_keepers<'g>(
  rows: &mut dyn crate::store::RowStore,
  (repo, text_id): (u128, Identity),
  group: &'g [RetiredTool],
  keepers: &[(u64, u32)],
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
  (payload_lens, scratch): (&mut PayloadLenCache, &mut Vec<u8>),
) -> Result<GroupToolMatches<'g>, StoreError> {
  let mut matches: GroupToolMatches<'g> = std::collections::HashMap::new();
  let mut remaining_live = 0usize;
  for tool in group {
    let by_id = matches.entry(tool.path_hash).or_default();
    if by_id
      .insert(tool.tool_id.as_slice(), ToolMatch::Unmatched)
      .is_none()
    {
      remaining_live = remaining_live.saturating_add(1);
    }
  }
  for &(keeper, ordinal) in keepers {
    if remaining_live == 0 {
      break;
    }
    let Some((path_hash, tool_id, place)) = keeper_cache
      .entry_ref(rows, (repo, keeper, ordinal), entries_of)?
      .filter(|kept| kept.text == text_id && !kept.tool_id.is_empty())
      .map(|kept| {
        (
          *blake3::hash(&kept.path).as_bytes(),
          kept.tool_id.as_slice(),
          kept.place,
        )
      })
    else {
      continue;
    };
    let Some(slot) = matches
      .get_mut(&path_hash)
      .and_then(|by_id| by_id.get_mut(tool_id))
    else {
      continue;
    };
    if matches!(*slot, ToolMatch::LivePayload(..)) {
      continue;
    }
    if cached_payload_live(rows, &place, payload_lens, scratch)? {
      *slot = ToolMatch::LivePayload(keeper, ordinal);
      remaining_live = remaining_live.saturating_sub(1);
    } else {
      match slot {
        ToolMatch::Unmatched => {
          *slot = ToolMatch::DeadPayload {
            first: (keeper, ordinal),
            dead_payloads: vec![place.payload],
          };
        }
        ToolMatch::DeadPayload { dead_payloads, .. } => dead_payloads.push(place.payload),
        ToolMatch::LivePayload(..) => {}
      }
    }
  }
  Ok(matches)
}

/// Applies one resolved [`ToolMatch`] for `tool`, writing live/retired `I` rows and recording any
/// still-dead keeper payloads or promoted payload into `outcome`.
fn apply_one_tool_match(
  rows: &mut dyn crate::store::RowStore,
  repo: u128,
  tool: &RetiredTool,
  matched: Option<&ToolMatch>,
  unmatched: UnmatchedToolPolicy,
  (keeper_cache, outcome): (&KeeperTextsCache, &mut ToolPromotionOutcome),
) -> Result<(), StoreError> {
  match matched {
    Some(ToolMatch::LivePayload(keeper, ordinal)) => {
      if let Some(kept) = keeper_cache.cached_entry(repo, *keeper, *ordinal) {
        write_tool_row_entry(rows, &tool.key, *keeper, kept)?;
        outcome.promoted_payloads.insert(kept.place.payload);
      }
    }
    Some(ToolMatch::DeadPayload {
      first: (keeper, ordinal),
      dead_payloads,
    }) => {
      if unmatched == UnmatchedToolPolicy::Delete
        && let Some(kept) = keeper_cache.cached_entry(repo, *keeper, *ordinal)
      {
        write_tool_row_entry(rows, &tool.key, *keeper, kept)?;
        outcome.promoted_payloads.insert(kept.place.payload);
      }
      let watched = outcome.dead_payloads.entry(repo).or_default();
      watched.extend(dead_payloads.iter().copied());
      if let Some(fallback) = tool.fallback_payload {
        watched.insert(fallback);
      }
    }
    Some(ToolMatch::Unmatched) | None => {
      if unmatched == UnmatchedToolPolicy::Delete {
        rows.delete(&tool.key)?;
      } else if let Some(fallback) = tool.fallback_payload {
        outcome
          .dead_payloads
          .entry(repo)
          .or_default()
          .insert(fallback);
      }
    }
  }
  Ok(())
}

/// Writes winning keeper `I` rows (or applies `unmatched` policy) for one `(repo, text_id)` group.
fn apply_group_tool_matches(
  rows: &mut dyn crate::store::RowStore,
  repo: u128,
  group: &[RetiredTool],
  matches: &GroupToolMatches<'_>,
  unmatched: UnmatchedToolPolicy,
  (keeper_cache, outcome): (&KeeperTextsCache, &mut ToolPromotionOutcome),
) -> Result<(), StoreError> {
  for tool in group {
    let matched = matches
      .get(&tool.path_hash)
      .and_then(|by_id| by_id.get(tool.tool_id.as_slice()));
    apply_one_tool_match(
      rows,
      repo,
      tool,
      matched,
      unmatched,
      (keeper_cache, outcome),
    )?;
  }
  Ok(())
}

/// Promotes or deletes `tools` in O(N) by grouping on `(repo, text_id)`, scanning `keepers_of`
/// once per distinct `(repo, text_id)`, indexing surviving keepers in ascending sequence order
/// with cached `P` checks, and resolving every retired/affected `I` row in the group in O(1).
fn promote_retired_tool_rows(
  rows: &mut dyn crate::store::RowStore,
  tools: Vec<RetiredTool>,
  exclude: Option<u64>,
  unmatched: UnmatchedToolPolicy,
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
) -> Result<ToolPromotionOutcome, StoreError> {
  let mut outcome = ToolPromotionOutcome::default();
  if tools.is_empty() {
    return Ok(outcome);
  }
  let mut grouped: std::collections::BTreeMap<(u128, Identity), Vec<RetiredTool>> =
    std::collections::BTreeMap::new();
  for tool in tools {
    grouped
      .entry((tool.repo, tool.text_id))
      .or_default()
      .push(tool);
  }
  let mut payload_lens = PayloadLenCache::default();
  let mut scratch = Vec::new();
  for ((repo, text_id), group) in grouped {
    let keepers = keepers_of(rows, (repo, &text_id), exclude)?;
    if keepers.is_empty() {
      for tool in &group {
        rows.delete(&tool.key)?;
      }
      continue;
    }
    let matches = match_group_keepers(
      rows,
      (repo, text_id),
      &group,
      &keepers,
      (entries_of, keeper_cache),
      (&mut payload_lens, &mut scratch),
    )?;
    apply_group_tool_matches(
      rows,
      repo,
      &group,
      &matches,
      unmatched,
      (keeper_cache, &mut outcome),
    )?;
  }
  Ok(outcome)
}

/// Parses `(path_hash, tool_id)` from a validated `I` row key.
fn parse_tool_key_fields(key: &[u8]) -> Result<(Identity, Vec<u8>), StoreError> {
  let path_hash: Identity = key
    .get(REPO_PREFIX_BYTES..TOOL_KEY_FIXED)
    .and_then(|bytes| bytes.try_into().ok())
    .ok_or(StoreError::BadRow)?;
  let tool_id = key
    .get(TOOL_KEY_FIXED..)
    .ok_or(StoreError::BadRow)?
    .to_vec();
  Ok((path_hash, tool_id))
}

/// Scans `I` rows of `repository` in bounded pages with cached `P` lookups and returns every row
/// whose `place` currently has a dead `P` row.
fn collect_dead_tools_in_repo(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  per_page: usize,
) -> Result<Vec<RetiredTool>, StoreError> {
  let prefix = repo_prefix(TOOLS, repository);
  let mut payload_lens = PayloadLenCache::default();
  let mut scratch = Vec::new();
  let mut dead = Vec::new();
  scan_prefix(rows, &prefix, per_page, |rows, key, entry| {
    let (text_id, row) = decode_tool_value(entry)?;
    if cached_payload_live(rows, &row.place, &mut payload_lens, &mut scratch)? {
      return Ok(());
    }
    let (path_hash, tool_id) = parse_tool_key_fields(key)?;
    dead.push(RetiredTool {
      repo: repository,
      key: key.to_vec(),
      text_id,
      path_hash,
      tool_id,
      fallback_payload: Some(row.place.payload),
    });
    Ok(())
  })?;
  Ok(dead)
}

/// Collects watched `place.payload` identities for one `(repository, text_id)` group of dead-`P`
/// `I` rows without mutating `rows`.
fn watch_dead_tool_group(
  rows: &mut dyn crate::store::RowStore,
  (repository, text_id): (u128, Identity),
  group: &[RetiredTool],
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
  watched: &mut std::collections::HashSet<Identity>,
) -> Result<(), StoreError> {
  let mut targets: std::collections::HashMap<Identity, std::collections::HashSet<&[u8]>> =
    std::collections::HashMap::new();
  for tool in group {
    if let Some(fallback) = tool.fallback_payload {
      watched.insert(fallback);
    }
    targets
      .entry(tool.path_hash)
      .or_default()
      .insert(tool.tool_id.as_slice());
  }
  let keepers = keepers_of(rows, (repository, &text_id), None)?;
  for (keeper, ordinal) in keepers {
    let Some(kept) = keeper_cache
      .entry_ref(rows, (repository, keeper, ordinal), entries_of)?
      .filter(|kept| kept.text == text_id && !kept.tool_id.is_empty())
    else {
      continue;
    };
    let path_hash = *blake3::hash(&kept.path).as_bytes();
    if targets
      .get(&path_hash)
      .is_some_and(|ids| ids.contains(kept.tool_id.as_slice()))
    {
      watched.insert(kept.place.payload);
    }
  }
  Ok(())
}

/// Read-only O(N) watch collection for dead-`P` `I` rows in `repository`: groups dead `I` rows by
/// `text_id`, scans `keepers_of` once per group, and returns all surviving keeper payloads that
/// could heal them.
fn watch_dead_tools_in_repo(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  per_page: usize,
  (entries_of, keeper_cache): (&mut EntriesOf<'_>, &mut KeeperTextsCache),
) -> Result<std::collections::HashSet<Identity>, StoreError> {
  let dead = collect_dead_tools_in_repo(rows, repository, per_page)?;
  if dead.is_empty() {
    return Ok(std::collections::HashSet::new());
  }
  let mut grouped: std::collections::BTreeMap<Identity, Vec<RetiredTool>> =
    std::collections::BTreeMap::new();
  for tool in dead {
    grouped.entry(tool.text_id).or_default().push(tool);
  }
  let mut watched = std::collections::HashSet::new();
  for (text_id, group) in grouped {
    watch_dead_tool_group(
      rows,
      (repository, text_id),
      &group,
      (entries_of, keeper_cache),
      &mut watched,
    )?;
  }
  Ok(watched)
}

/// Deletes an `I` row owned by `(repository, sequence)` and records it for live-`P` promotion,
/// failing closed with [`StoreError::BadRow`] if the existing `I` row is malformed.
fn retire_tool_row(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  (path_hash, tool_id): (Identity, &[u8]),
  retired_tools: &mut Vec<RetiredTool>,
  held: &mut Vec<u8>,
) -> Result<u64, StoreError> {
  if tool_id.is_empty() {
    return Ok(0);
  }
  let i_key = tool_key(repository, &path_hash, tool_id);
  if !rows.get(&i_key, held)? {
    return Ok(0);
  }
  let (held_text_id, row) = decode_tool_value(held)?;
  if row.sequence != sequence {
    return Ok(0);
  }
  rows.delete(&i_key)?;
  retired_tools.push(RetiredTool {
    repo: repository,
    key: i_key,
    text_id: held_text_id,
    path_hash,
    tool_id: tool_id.to_vec(),
    fallback_payload: None,
  });
  Ok(1)
}

/// Deletes `K` and `H` rows for one `(repository, sequence, ordinal)` entry and immediately
/// deletes any `T` or `I` row owned by `sequence`, collecting them for sequence-atomic promotion
/// (preserving the decoded `text_id` from the retired `I` row and failing closed with
/// [`StoreError::BadRow`] on a malformed `T` or `I` row, a `K` row holding bytes, or an `H` row not
/// one identity wide).
fn retire_entry_rows(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence, ordinal): (u128, u64, u32),
  entry: &TextEntry,
  (retired_texts, retired_tools): (&mut Vec<RetiredText>, &mut Vec<RetiredTool>),
  held: &mut Vec<u8>,
) -> Result<u64, StoreError> {
  let path_hash = *blake3::hash(&entry.path).as_bytes();
  let keeper = keeper_key(repository, &entry.text, (sequence, ordinal));
  held.clear();
  if rows.get(&keeper, held)? && !held.is_empty() {
    return Err(StoreError::BadRow);
  }
  rows.delete(&keeper)?;
  let history = history_key(repository, &path_hash, (sequence, ordinal));
  held.clear();
  if rows.get(&history, held)? && held.len() != IDENTITY {
    return Err(StoreError::BadRow);
  }
  rows.delete(&history)?;
  let mut forgotten = 1_u64.saturating_add(1);
  let t_key = text_key(repository, &entry.text);
  if rows.get(&t_key, held)? {
    let row = decode_row(held).ok_or(StoreError::BadRow)?;
    if row.sequence == sequence {
      rows.delete(&t_key)?;
      retired_texts.push(RetiredText {
        text_id: entry.text,
        restore_if_unreadable: None,
      });
      forgotten = forgotten.saturating_add(1);
    }
  }
  let tool_changed = retire_tool_row(
    rows,
    (repository, sequence),
    (path_hash, &entry.tool_id),
    retired_tools,
    held,
  )?;
  Ok(forgotten.saturating_add(tool_changed))
}

/// Forgets the rows the `Texts` section `entries` of repository `repository`'s changeset `sequence` put ([`put_entries`]):
/// deletes all `K`, `H`, `T`, and `I` rows owned by `(repository, sequence)` first so sibling rows
/// of the same forgotten changeset never masquerade as live bases, then promotes surviving keepers
/// atomically (`promote_retired_texts` for `T`, `promote_retired_tool_rows` for `I`, sharing one
/// per-call keeper cache). Returns [`ForgetOutcome`] reporting rows changed, whether deferred
/// survivor healing (`SurvivorHealing::Deferred`) is needed after replacement indexing, any
/// [`WatchUpdate`] for `T`, any dead-`P` `I` watch payloads, and any promoted payload ids.
///
/// # Errors
/// [`StoreError::BadRow`] for a row that does not decode; `entries_of`'s and the engine's refusals.
pub(crate) fn forget_rows(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  entries: &[TextEntry],
  healing: SurvivorHealing,
  entries_of: &mut EntriesOf<'_>,
) -> Result<ForgetOutcome, StoreError> {
  let mut forgotten = 0_u64;
  let mut retired_texts = Vec::new();
  let mut retired_tools = Vec::new();
  let mut held = Vec::with_capacity(TEXT_VALUE_BYTES);
  for (ordinal, entry) in entries.iter().enumerate() {
    let ordinal = u32::try_from(ordinal).map_err(|_| StoreError::BadRow)?;
    let changed = retire_entry_rows(
      rows,
      (repository, sequence, ordinal),
      entry,
      (&mut retired_texts, &mut retired_tools),
      &mut held,
    )?;
    forgotten = forgotten.saturating_add(changed);
  }
  check_surviving_keepers(rows, (repository, sequence), entries, &retired_texts)?;
  let mut keeper_cache = KeeperTextsCache::default();
  let (needs_survivor_heal, watch_update, mut promoted_payloads) = promote_retired_texts(
    rows,
    (repository, Some(sequence)),
    retired_texts,
    (KEEPERS_A_SCAN, healing),
    entries_of,
    &mut keeper_cache,
  )?;
  let mut tool_outcome = promote_retired_tool_rows(
    rows,
    retired_tools,
    Some(sequence),
    UnmatchedToolPolicy::Delete,
    (entries_of, &mut keeper_cache),
  )?;
  promoted_payloads.extend(tool_outcome.promoted_payloads);
  Ok(ForgetOutcome {
    rows_changed: forgotten,
    needs_survivor_heal,
    watch_update,
    dead_tool_payloads: tool_outcome
      .dead_payloads
      .remove(&repository)
      .unwrap_or_default(),
    promoted_payloads,
  })
}

/// Refuses [`StoreError::BadRow`] when a `K` row that survives retiring `(repository, sequence)`'s
/// `entries` is damaged ([`keepers_of`] checks each row's shape), for every retired text, whether or
/// not its `T` row was the retired sequence's: a later forget or heal promotes from those keepers,
/// so a damaged one refuses this run with no row changed (design A-946 item 7 (c); R18 B3). The
/// texts in `promoted` are left to [`load_pending_texts`], which reads every one's keepers through
/// the same [`keepers_of`] with the same sequence passed over, so each range is scanned once
/// (A-946 R20).
fn check_surviving_keepers(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  entries: &[TextEntry],
  promoted: &[RetiredText],
) -> Result<(), StoreError> {
  let promoted: std::collections::HashSet<&Identity> =
    promoted.iter().map(|item| &item.text_id).collect();
  let texts: std::collections::HashSet<Identity> = entries
    .iter()
    .map(|entry| entry.text)
    .filter(|text| !promoted.contains(text))
    .collect();
  for text in &texts {
    keepers_of(rows, (repository, text), Some(sequence))?;
  }
  Ok(())
}

/// Builds the repository-scoped scan prefix `[tag, repository_be]`.
fn repo_prefix(tag: u8, repository: u128) -> [u8; REPO_PREFIX_BYTES] {
  let mut prefix = [0u8; REPO_PREFIX_BYTES];
  if let Some(first) = prefix.first_mut() {
    *first = tag;
  }
  if let Some(rest) = prefix.get_mut(1..) {
    rest.copy_from_slice(&repository.to_be_bytes());
  }
  prefix
}

/// Streams every row whose key starts with `prefix` in bounded pages of `per_page` entries.
fn scan_prefix(
  rows: &mut dyn crate::store::RowStore,
  prefix: &[u8],
  per_page: usize,
  mut each: impl FnMut(&mut dyn crate::store::RowStore, &[u8], &[u8]) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
  let end = prefix_end(prefix);
  let mut start = prefix.to_vec();
  let mut next = Vec::new();
  let mut page = mantle_engine::rows::Rows::default();
  loop {
    page.clear();
    let more = rows.scan(&start, end.as_deref(), per_page, &mut page, &mut next)?;
    for (key, entry) in page.iter() {
      each(rows, key, entry)?;
    }
    if !more {
      return Ok(());
    }
    core::mem::swap(&mut start, &mut next);
  }
}

/// Deletes every `K` or `H` row belonging to `(repository, sequence)` within `table` using bounded
/// per-page scans.
fn forget_sequence_keyed_table(
  rows: &mut dyn crate::store::RowStore,
  table: u8,
  (repository, sequence): (u128, u64),
  per_page: usize,
) -> Result<u64, StoreError> {
  let prefix = repo_prefix(table, repository);
  // `K` rows are written empty and `H` rows hold one text identity; any other value is damage.
  let value_len = if table == HISTORY { IDENTITY } else { 0 };
  let mut forgotten = 0_u64;
  scan_prefix(rows, &prefix, per_page, |rows, key, value| {
    if key.len() != KEEPER_KEY_BYTES || value.len() != value_len {
      return Err(StoreError::BadRow);
    }
    let row_seq = key
      .get(KEEPER_SEQUENCE_AT..)
      .and_then(|rest| rest.first_chunk::<LONG>())
      .map(|bytes| u64::from_be_bytes(*bytes))
      .ok_or(StoreError::BadRow)?;
    if row_seq == sequence {
      rows.delete(key)?;
      forgotten = forgotten.saturating_add(1);
    }
    Ok(())
  })?;
  Ok(forgotten)
}

/// Deletes every `T` row in `repository` owned by `sequence` before promoting surviving keepers
/// atomically via [`promote_retired_texts`].
fn forget_text_table_by_sequence(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  (per_page, healing): (usize, SurvivorHealing),
  entries_of: &mut EntriesOf<'_>,
  keeper_cache: &mut KeeperTextsCache,
) -> Result<ForgetOutcome, StoreError> {
  let prefix = repo_prefix(TEXTS, repository);
  let mut retired = Vec::new();
  let mut forgotten = 0_u64;
  scan_prefix(rows, &prefix, per_page, |rows, key, entry| {
    let row = decode_row(entry).ok_or(StoreError::BadRow)?;
    if row.sequence != sequence {
      return Ok(());
    }
    if key.len() != TEXT_KEY_BYTES {
      return Err(StoreError::BadRow);
    }
    let text_id: Identity = key
      .get(REPO_PREFIX_BYTES..TEXT_KEY_BYTES)
      .and_then(|bytes| bytes.try_into().ok())
      .ok_or(StoreError::BadRow)?;
    rows.delete(key)?;
    retired.push(RetiredText {
      text_id,
      restore_if_unreadable: None,
    });
    forgotten = forgotten.saturating_add(1);
    Ok(())
  })?;
  let (needs_survivor_heal, watch_update, promoted_payloads) = promote_retired_texts(
    rows,
    (repository, Some(sequence)),
    retired,
    (per_page, healing),
    entries_of,
    keeper_cache,
  )?;
  Ok(ForgetOutcome {
    rows_changed: forgotten,
    needs_survivor_heal,
    watch_update,
    dead_tool_payloads: std::collections::HashSet::new(),
    promoted_payloads,
  })
}

/// Collects every `I` row in `repository` owned by `sequence` and promotes or deletes them in O(N)
/// via [`promote_retired_tool_rows`].
fn forget_tool_table_by_sequence(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  per_page: usize,
  entries_of: &mut EntriesOf<'_>,
  keeper_cache: &mut KeeperTextsCache,
) -> Result<(u64, ToolPromotionOutcome), StoreError> {
  let prefix = repo_prefix(TOOLS, repository);
  let mut retired_tools = Vec::new();
  let mut forgotten = 0_u64;
  scan_prefix(rows, &prefix, per_page, |_rows, key, entry| {
    let (text_id, row) = decode_tool_value(entry)?;
    if row.sequence != sequence {
      return Ok(());
    }
    let (path_hash, tool_id) = parse_tool_key_fields(key)?;
    retired_tools.push(RetiredTool {
      repo: repository,
      key: key.to_vec(),
      text_id,
      path_hash,
      tool_id,
      fallback_payload: None,
    });
    forgotten = forgotten.saturating_add(1);
    Ok(())
  })?;
  let tool_outcome = promote_retired_tool_rows(
    rows,
    retired_tools,
    Some(sequence),
    UnmatchedToolPolicy::Delete,
    (entries_of, keeper_cache),
  )?;
  Ok((forgotten, tool_outcome))
}

/// Fallback cleanup when a forgotten changeset's record or `Texts` section fails verification on
/// disk: scans repository-scoped `K`, `H`, `T`, and `I` tables in bounded pages to delete every
/// `K`/`H` row of `(repository, sequence)`, delete all `T` rows owned by `sequence` before
/// sequence-atomic fixed-point promotion (`promote_retired_texts`), and promote or delete every
/// `I` row owned by `sequence` in O(N) via [`promote_retired_tool_rows`].
pub(crate) fn forget_rows_by_sequence(
  rows: &mut dyn crate::store::RowStore,
  (repository, sequence): (u128, u64),
  (page_size, healing): (usize, SurvivorHealing),
  entries_of: &mut EntriesOf<'_>,
) -> Result<ForgetOutcome, StoreError> {
  let per_page = page_size
    .checked_div(TEXT_ROW_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut keeper_cache = KeeperTextsCache::default();
  let mut forgotten = forget_sequence_keyed_table(rows, KEEPERS, (repository, sequence), per_page)?;
  forgotten = forgotten.saturating_add(forget_sequence_keyed_table(
    rows,
    HISTORY,
    (repository, sequence),
    per_page,
  )?);
  let mut text_outcome = forget_text_table_by_sequence(
    rows,
    (repository, sequence),
    (per_page, healing),
    entries_of,
    &mut keeper_cache,
  )?;
  forgotten = forgotten.saturating_add(text_outcome.rows_changed);
  let (tool_rows, mut tool_outcome) = forget_tool_table_by_sequence(
    rows,
    (repository, sequence),
    per_page,
    entries_of,
    &mut keeper_cache,
  )?;
  forgotten = forgotten.saturating_add(tool_rows);
  text_outcome
    .promoted_payloads
    .extend(tool_outcome.promoted_payloads);
  Ok(ForgetOutcome {
    rows_changed: forgotten,
    needs_survivor_heal: text_outcome.needs_survivor_heal,
    watch_update: text_outcome.watch_update,
    dead_tool_payloads: tool_outcome
      .dead_payloads
      .remove(&repository)
      .unwrap_or_default(),
    promoted_payloads: text_outcome.promoted_payloads,
  })
}

/// Decodes the big-endian repository id at bytes `1..REPO_PREFIX_BYTES` of a `T` or `I` key.
fn key_repository(key: &[u8]) -> Result<u128, StoreError> {
  key
    .get(1..REPO_PREFIX_BYTES)
    .and_then(|bytes| bytes.try_into().ok())
    .map(u128::from_be_bytes)
    .ok_or(StoreError::BadRow)
}

/// Scans `T` across all repositories for rows whose `place.payload` lies in `deleted`, grouped by
/// repository in deterministic `BTreeMap` order.
fn collect_affected_texts_by_payload(
  rows: &mut dyn crate::store::RowStore,
  deleted: &std::collections::HashSet<Identity>,
  per_page: usize,
) -> Result<AffectedRepoTexts, StoreError> {
  let mut affected = AffectedRepoTexts::new();
  scan_prefix(rows, &[TEXTS], per_page, |_rows, key, entry| {
    let row = decode_row(entry).ok_or(StoreError::BadRow)?;
    if !deleted.contains(&row.place.payload) {
      return Ok(());
    }
    if key.len() != TEXT_KEY_BYTES {
      return Err(StoreError::BadRow);
    }
    let repo = key_repository(key)?;
    let text_id: Identity = key
      .get(REPO_PREFIX_BYTES..TEXT_KEY_BYTES)
      .and_then(|bytes| bytes.try_into().ok())
      .ok_or(StoreError::BadRow)?;
    affected.entry(repo).or_default().push(RetiredText {
      text_id,
      restore_if_unreadable: Some(entry.to_vec()),
    });
    Ok(())
  })?;
  Ok(affected)
}

/// Scans `I` across all repositories for rows whose `place.payload` lies in `deleted`.
fn collect_affected_tools_by_payload(
  rows: &mut dyn crate::store::RowStore,
  deleted: &std::collections::HashSet<Identity>,
  per_page: usize,
) -> Result<Vec<RetiredTool>, StoreError> {
  let mut affected = Vec::new();
  scan_prefix(rows, &[TOOLS], per_page, |_rows, key, entry| {
    let (text_id, row) = decode_tool_value(entry)?;
    if !deleted.contains(&row.place.payload) {
      return Ok(());
    }
    let repo = key_repository(key)?;
    let (path_hash, tool_id) = parse_tool_key_fields(key)?;
    affected.push(RetiredTool {
      repo,
      key: key.to_vec(),
      text_id,
      path_hash,
      tool_id,
      fallback_payload: Some(row.place.payload),
    });
    Ok(())
  })?;
  Ok(affected)
}

/// Watch updates and promoted payloads produced by [`heal_deleted_payload_texts`].
struct DeletedPayloadTextHeal {
  updates: Vec<(u128, WatchUpdate)>,
  promoted_payloads: std::collections::HashSet<Identity>,
}

/// Promotes surviving rooted live-`P` keepers (falling back to the original unforgotten keeper so
/// unrecoverable reads still refuse `BadRow`) for every `(repo, affected)` `T` row group,
/// returning [`DeletedPayloadTextHeal`].
fn heal_deleted_payload_texts(
  rows: &mut dyn crate::store::RowStore,
  affected: AffectedRepoTexts,
  per_page: usize,
  entries_of: &mut EntriesOf<'_>,
  keeper_cache: &mut KeeperTextsCache,
) -> Result<DeletedPayloadTextHeal, StoreError> {
  let mut updates = Vec::new();
  let mut promoted_payloads = std::collections::HashSet::new();
  for (repo, items) in affected {
    for item in &items {
      rows.delete(&text_key(repo, &item.text_id))?;
    }
    let (_, update, promoted) = promote_retired_texts(
      rows,
      (repo, None),
      items,
      (per_page, SurvivorHealing::Immediate),
      entries_of,
      keeper_cache,
    )?;
    promoted_payloads.extend(promoted);
    if update != WatchUpdate::NoChange {
      updates.push((repo, update));
    }
  }
  Ok(DeletedPayloadTextHeal {
    updates,
    promoted_payloads,
  })
}

/// Per-repository watch updates and promoted payloads produced by [`heal_deleted_payloads`].
#[derive(Debug, Default)]
pub(crate) struct DeletedPayloadHeal {
  pub(crate) text_updates: Vec<(u128, WatchUpdate)>,
  pub(crate) dead_tool_payloads:
    std::collections::BTreeMap<u128, std::collections::HashSet<Identity>>,
  pub(crate) promoted_payloads: std::collections::HashSet<Identity>,
}

/// Heals surviving `T` and `I` rows across ALL repositories whose `place.payload` is in
/// `deleted_payloads` after a forgotten or replaced changeset deleted a shared primary `P` row
/// with no surviving healthy alternate: promotes rooted live-`P` keepers (and heals any dependent
/// `T` chains), promotes affected `I` rows in O(N) via [`promote_retired_tool_rows`], preserves
/// unrecoverable unforgotten rows so reads honestly refuse `BadRow`, and returns
/// [`DeletedPayloadHeal`] carrying per-repo `T` updates, dead-`P` `I` watch payloads, and
/// promoted payloads.
pub(crate) fn heal_deleted_payloads(
  rows: &mut dyn crate::store::RowStore,
  deleted_payloads: &[Identity],
  page_size: usize,
  entries_of: &mut EntriesOf<'_>,
) -> Result<DeletedPayloadHeal, StoreError> {
  if deleted_payloads.is_empty() {
    return Ok(DeletedPayloadHeal::default());
  }
  let deleted: std::collections::HashSet<Identity> = deleted_payloads.iter().copied().collect();
  let per_page = page_size
    .checked_div(TEXT_ROW_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut keeper_cache = KeeperTextsCache::default();
  let affected_t = collect_affected_texts_by_payload(rows, &deleted, per_page)?;
  let text_heal =
    heal_deleted_payload_texts(rows, affected_t, per_page, entries_of, &mut keeper_cache)?;
  let text_updates = text_heal.updates;
  let mut promoted_payloads = text_heal.promoted_payloads;
  let affected_i = collect_affected_tools_by_payload(rows, &deleted, per_page)?;
  let tool_outcome = promote_retired_tool_rows(
    rows,
    affected_i,
    None,
    UnmatchedToolPolicy::KeepIfKeepersExist,
    (entries_of, &mut keeper_cache),
  )?;
  promoted_payloads.extend(tool_outcome.promoted_payloads);
  Ok(DeletedPayloadHeal {
    text_updates,
    dead_tool_payloads: tool_outcome.dead_payloads,
    promoted_payloads,
  })
}

/// A history row's key.
fn history_key(
  repository: u128,
  path: &Identity,
  (sequence, ordinal): (u64, u32),
) -> [u8; HISTORY_KEY_BYTES] {
  let mut key = [0u8; HISTORY_KEY_BYTES];
  let (tag, rest) = key.split_at_mut(1);
  if let Some(tag) = tag.first_mut() {
    *tag = HISTORY;
  }
  let (repo, rest) = rest.split_at_mut(REPOSITORY);
  repo.copy_from_slice(&repository.to_be_bytes());
  let (hash, rest) = rest.split_at_mut(IDENTITY);
  hash.copy_from_slice(path);
  let (seq, place) = rest.split_at_mut(LONG);
  seq.copy_from_slice(&sequence.to_be_bytes());
  place.copy_from_slice(&ordinal.to_be_bytes());
  key
}

/// Fixed 49-byte prefix of an `I` row key: tag, big-endian repository id, and path BLAKE3.
fn tool_prefix(repository: u128, path: &Identity) -> [u8; TOOL_KEY_FIXED] {
  let mut prefix = [0u8; TOOL_KEY_FIXED];
  stamp_bytes(&mut prefix, 0, &[TOOLS]);
  stamp_bytes(&mut prefix, 1, &repository.to_be_bytes());
  stamp_bytes(&mut prefix, REPO_PREFIX_BYTES, path);
  prefix
}

/// Reusable `I`-table key buffer bound to one fixed `(repository, path_hash)` prefix so repeated
/// formatting overwrites only the trailing `tool_id` without rewriting or re-checking the prefix.
struct ToolKeyBuf {
  buf: Vec<u8>,
}

impl ToolKeyBuf {
  /// Allocates a buffer pre-stamped with `prefix` and capacity for `max_id_len` suffix bytes.
  fn new(prefix: &[u8; TOOL_KEY_FIXED], max_id_len: usize) -> Self {
    let mut buf = Vec::with_capacity(TOOL_KEY_FIXED.saturating_add(max_id_len));
    buf.extend_from_slice(prefix);
    Self { buf }
  }

  /// Formats `prefix || tool_id` in place and borrows the full key.
  fn format(&mut self, tool_id: &[u8]) -> &[u8] {
    self.buf.truncate(TOOL_KEY_FIXED);
    self.buf.extend_from_slice(tool_id);
    &self.buf
  }

  /// Appends `tool_id` once and returns the owned key bytes.
  fn into_key(mut self, tool_id: &[u8]) -> Vec<u8> {
    self.buf.extend_from_slice(tool_id);
    self.buf
  }
}

/// A tool id row's key: the tag, the repository, the path's BLAKE3, the id's bytes.
fn tool_key(repository: u128, path: &Identity, tool_id: &[u8]) -> Vec<u8> {
  ToolKeyBuf::new(&tool_prefix(repository, path), tool_id.len()).into_key(tool_id)
}

/// The first key past every key that begins with `prefix`: its last byte below 0xFF raised by one, the bytes after it
/// dropped; none where every byte is 0xFF (no key follows them all).
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
  let mut end = prefix.to_vec();
  while let Some(last) = end.pop() {
    if let Some(raised) = last.checked_add(1) {
      end.push(raised);
      return Some(end);
    }
  }
  None
}

/// A tool id row's value, read: the text's identity, then its own row.
fn decode_tool_value(value: &[u8]) -> Result<(Identity, TextRow), StoreError> {
  let (identity, row) = value.split_at_checked(IDENTITY).ok_or(StoreError::BadRow)?;
  let identity: Identity = identity.try_into().map_err(|_| StoreError::BadRow)?;
  let row = decode_row(row).ok_or(StoreError::BadRow)?;
  Ok((identity, row))
}

/// A text row's value, read.
fn decode_row(value: &[u8]) -> Option<TextRow> {
  let mut reader = Reader { rest: value };
  let sequence = reader.long().ok()?;
  let len = reader.long().ok()?;
  let mark = reader.byte().ok()?;
  let base = reader.identity().ok()?;
  let place = Place {
    payload: reader.identity().ok()?,
    offset: reader.long().ok()?,
    len: reader.long().ok()?,
  };
  let (present, form) = of_mark(mark)?;
  let base = present.then_some(base);
  reader.rest.is_empty().then_some(TextRow {
    sequence,
    len,
    base,
    place,
    form,
  })
}

/// One-entry cache of the last looked-up `C[repo, seq]` byte range `[offset, end)` for O(1)-RAM
/// cold rebuild streaming.
type LastChangesetRange = Option<((u128, u64), Option<(u64, u64)>)>;

/// Returns `(offset, end)` of `C[repo, seq]` using a 1-entry stack cache so adjacent `I`/`T` rows
/// from the same changeset reuse the lookup in O(1) RAM.
fn cached_changeset_range(
  rows: &mut dyn crate::store::RowStore,
  (repo, seq): (u128, u64),
  last_cs: &mut LastChangesetRange,
  scratch: &mut Vec<u8>,
) -> Result<Option<(u64, u64)>, StoreError> {
  if let Some((key, range)) = *last_cs
    && key == (repo, seq)
  {
    return Ok(range);
  }
  let range = crate::store::changeset_range_at(rows, repo, seq, scratch)?;
  *last_cs = Some(((repo, seq), range));
  Ok(range)
}

/// Checks `place` against primary `P[place.payload]` and `C[repo, seq]` in O(1) RAM: returns
/// `(place_live, is_shared)`, where `is_shared` holds iff `P` is absent or its offset lies outside
/// `C[repo, seq]`'s `[offset, end)` range.
fn inspect_rebuilt_payload_ref(
  rows: &mut dyn crate::store::RowStore,
  place: &Place,
  owner: (u128, u64),
  last_cs: &mut LastChangesetRange,
  scratch: &mut Vec<u8>,
) -> Result<(bool, bool), StoreError> {
  scratch.clear();
  if !rows.get(&crate::store::content_key(&place.payload), scratch)? {
    return Ok((false, true));
  }
  let (p_offset, landed_len) = crate::store::decode_content(scratch).ok_or(StoreError::BadRow)?;
  let place_live = place
    .offset
    .checked_add(place.len)
    .is_some_and(|end| end <= landed_len);
  let cs_range = cached_changeset_range(rows, owner, last_cs, scratch)?;
  let self_owned = cs_range.is_some_and(|(start, end)| start <= p_offset && p_offset < end);
  Ok((place_live, !self_owned))
}

/// Result of advancing one link along `T[repository, id]` during O(1)-RAM health checking.
enum LiveTextStep {
  Whole,
  Next(Identity),
  Broken,
}

/// Reads `T[repository, id]` and checks its `place` has a live `P` row in O(1) RAM.
fn step_live_text_o1(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  id: &Identity,
  scratch: &mut Vec<u8>,
) -> Result<LiveTextStep, StoreError> {
  let Some(row) = read_text_row(rows, repository, id, scratch)? else {
    return Ok(LiveTextStep::Broken);
  };
  if !payload_live_for_place(rows, &row.place, scratch)? {
    return Ok(LiveTextStep::Broken);
  }
  Ok(match row.base {
    None => LiveTextStep::Whole,
    Some(base) => LiveTextStep::Next(base),
  })
}

/// The bytes one [`HealthyChains`] slot may cost, so the rebuild's memo never overshoots its loan
/// mid-resize (A-946 R18 nit 4). Just after a doubling a hashbrown table holds 16/7 buckets per
/// entry (twice its 7/8 maximum load), and while it resizes the old table (8/7) and the new one
/// (16/7) are both allocated: 24/7 (3.43) buckets per entry.
/// Derived: (identity + hashbrown control byte) x 24/7 buckets per entry, rounded up to 4.
const HEALTHY_CHAIN_SLOT_BYTES: usize = (size_of::<Identity>() + size_of::<u8>()) * 4;

/// The identities of one repository's `T` rows a cold rebuild has proved reach a live whole text,
/// so each chain link is walked about once instead of once per text above it (`probe_e2`: a
/// 64 -> 512 linear delta chain rebuilt 52.6x slower before, quadratic). The `T` scan is ordered
/// by repository, so the set is cleared when the scan enters the next one. It holds at most the
/// engine's memory loan in [`HEALTHY_CHAIN_SLOT_BYTES`] slots, a loan the rebuild may spend once
/// since it runs before the store serves; once full it stops growing and a walk relies on Floyd's
/// cycle check alone, which needs no memory.
struct HealthyChains {
  repository: Option<u128>,
  healthy: std::collections::HashSet<Identity>,
  slots: usize,
}

impl HealthyChains {
  fn new(memory: usize) -> Self {
    Self {
      repository: None,
      healthy: std::collections::HashSet::new(),
      slots: memory.checked_div(HEALTHY_CHAIN_SLOT_BYTES).unwrap_or(0),
    }
  }

  /// Starts `repository`'s rows, forgetting another repository's proofs.
  fn enter(&mut self, repository: u128) {
    if self.repository != Some(repository) {
      self.healthy.clear();
      self.repository = Some(repository);
    }
  }

  /// Records every link from `start` up to the first one already proved, `start`'s chain having
  /// just been proved healthy, while slots remain.
  fn remember(
    &mut self,
    rows: &mut dyn crate::store::RowStore,
    repository: u128,
    start: Identity,
    scratch: &mut Vec<u8>,
  ) -> Result<(), StoreError> {
    let mut link = start;
    while self.healthy.len() < self.slots && self.healthy.insert(link) {
      match step_live_text_o1(rows, repository, &link, scratch)? {
        LiveTextStep::Next(base) => link = base,
        LiveTextStep::Whole | LiveTextStep::Broken => return Ok(()),
      }
    }
    Ok(())
  }
}

/// One link of a Floyd walk: a proved link ends the walk as healthy, as a whole text does.
fn step_known_text(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  (id, proved): (&Identity, &std::collections::HashSet<Identity>),
  scratch: &mut Vec<u8>,
) -> Result<LiveTextStep, StoreError> {
  if proved.contains(id) {
    return Ok(LiveTextStep::Whole);
  }
  step_live_text_o1(rows, repository, id, scratch)
}

/// Floyd tortoise-and-hare chain check: returns `Ok(true)` iff `T[repository, start]` reaches a
/// live-`P` whole text, or a link `chains` already proved, without a missing base, a dead `P` row,
/// or a cycle; a healthy chain's links are then remembered in `chains`.
fn base_chain_healthy_o1(
  rows: &mut dyn crate::store::RowStore,
  repository: u128,
  start: Identity,
  (chains, scratch): (&mut HealthyChains, &mut Vec<u8>),
) -> Result<bool, StoreError> {
  let mut slow = start;
  let mut fast = start;
  let healthy = loop {
    let mid = match step_known_text(rows, repository, (&fast, &chains.healthy), scratch)? {
      LiveTextStep::Whole => break true,
      LiveTextStep::Broken => break false,
      LiveTextStep::Next(mid) => mid,
    };
    fast = match step_known_text(rows, repository, (&mid, &chains.healthy), scratch)? {
      LiveTextStep::Whole => break true,
      LiveTextStep::Broken => break false,
      LiveTextStep::Next(next_fast) => next_fast,
    };
    slow = match step_known_text(rows, repository, (&slow, &chains.healthy), scratch)? {
      LiveTextStep::Whole => break true,
      LiveTextStep::Broken => break false,
      LiveTextStep::Next(next_slow) => next_slow,
    };
    if slow == fast {
      break false;
    }
  };
  if healthy {
    chains.remember(rows, repository, start, scratch)?;
  }
  Ok(healthy)
}

/// Streams `I` (`TOOLS`) rows in bounded pages using O(1) working RAM, reporting shared payloads
/// to `on_shared` and flagging repos with dead-`P` `I` rows into `scopes`.
fn scan_rebuilt_tools_o1(
  rows: &mut dyn crate::store::RowStore,
  per_page: usize,
  (scopes, last_cs, scratch): (
    &mut std::collections::BTreeMap<u128, RepoHealScope>,
    &mut LastChangesetRange,
    &mut Vec<u8>,
  ),
  on_shared: &mut impl FnMut(&mut dyn crate::store::RowStore, Identity) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
  let mut start = vec![TOOLS];
  let end = [TOOLS.saturating_add(1)];
  let mut next = Vec::new();
  let mut page = mantle_engine::rows::Rows::new();
  loop {
    page.clear();
    let more = rows.scan(&start, Some(&end), per_page, &mut page, &mut next)?;
    for (key, value) in page.iter() {
      if key.len() <= TOOL_KEY_FIXED {
        return Err(StoreError::BadRow);
      }
      let (_, row) = decode_tool_value(value)?;
      let repo = key_repository(key)?;
      let (place_live, is_shared) =
        inspect_rebuilt_payload_ref(rows, &row.place, (repo, row.sequence), last_cs, scratch)?;
      if is_shared {
        on_shared(rows, row.place.payload)?;
      }
      if !place_live {
        scopes.entry(repo).or_default().tools = true;
      }
    }
    if !more {
      return Ok(());
    }
    core::mem::swap(&mut start, &mut next);
  }
}

/// Streams `T` (`TEXTS`) rows in bounded pages using O(1) working RAM, reporting shared payloads
/// to `on_shared` and flagging repos with dead-`P`, dangling-base, or cyclic `T` rows into `scopes`.
fn scan_rebuilt_texts_o1(
  rows: &mut dyn crate::store::RowStore,
  (per_page, memory): (usize, usize),
  (scopes, last_cs, scratch): (
    &mut std::collections::BTreeMap<u128, RepoHealScope>,
    &mut LastChangesetRange,
    &mut Vec<u8>,
  ),
  on_shared: &mut impl FnMut(&mut dyn crate::store::RowStore, Identity) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
  let mut start = vec![TEXTS];
  let end = [TEXTS.saturating_add(1)];
  let mut next = Vec::new();
  let mut page = mantle_engine::rows::Rows::new();
  let mut chains = HealthyChains::new(memory);
  loop {
    page.clear();
    let more = rows.scan(&start, Some(&end), per_page, &mut page, &mut next)?;
    for (key, value) in page.iter() {
      if key.len() != TEXT_KEY_BYTES {
        return Err(StoreError::BadRow);
      }
      let row = decode_row(value).ok_or(StoreError::BadRow)?;
      let repo = key_repository(key)?;
      chains.enter(repo);
      let (place_live, is_shared) =
        inspect_rebuilt_payload_ref(rows, &row.place, (repo, row.sequence), last_cs, scratch)?;
      if is_shared {
        on_shared(rows, row.place.payload)?;
      }
      if !place_live {
        scopes.entry(repo).or_default().texts = true;
      } else if let Some(base) = row.base
        && !scopes.get(&repo).is_some_and(|scope| scope.texts)
        && !base_chain_healthy_o1(rows, repo, base, (&mut chains, scratch))?
      {
        scopes.entry(repo).or_default().texts = true;
      }
    }
    if !more {
      return Ok(());
    }
    core::mem::swap(&mut start, &mut next);
  }
}

/// Cold `stage_checkpoint_index` rebuild pass over `I` and `T` in strictly O(1) working RAM:
/// validates every `I`/`T` row, populates shared payloads via `on_shared` using point lookups to
/// `P` and `C` (never an unbounded map), and flags unhealthy repositories into `scopes`.
pub(crate) fn scan_rebuilt_index_health(
  rows: &mut dyn crate::store::RowStore,
  (page_size, memory): (usize, usize),
  scopes: &mut std::collections::BTreeMap<u128, RepoHealScope>,
  on_shared: &mut impl FnMut(&mut dyn crate::store::RowStore, Identity) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
  let per_page = page_size
    .checked_div(TEXT_ROW_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut last_cs: LastChangesetRange = None;
  let mut scratch = Vec::new();
  scan_rebuilt_tools_o1(
    rows,
    per_page,
    (scopes, &mut last_cs, &mut scratch),
    on_shared,
  )?;
  scan_rebuilt_texts_o1(
    rows,
    (per_page, memory),
    (scopes, &mut last_cs, &mut scratch),
    on_shared,
  )
}

/// Validates one row belonging to the derived text tables (`T`, `H`, `K`, `I`).
///
/// Returns `Ok(true)` when `key` belongs to one of those tables and both key and value satisfy its
/// exact wire layout, `Ok(false)` when `key` belongs to another table, and `Err(StoreError::BadRow)`
/// when a `T`/`H`/`K`/`I` row is malformed.
pub(crate) fn validate_row(key: &[u8], value: &[u8]) -> Result<bool, StoreError> {
  let Some(&tag) = key.first() else {
    return Ok(false);
  };
  let valid = match tag {
    TEXTS => key.len() == TEXT_KEY_BYTES && decode_row(value).is_some(),
    HISTORY => key.len() == HISTORY_KEY_BYTES && value.len() == IDENTITY,
    KEEPERS => key.len() == KEEPER_KEY_BYTES && value.is_empty(),
    TOOLS => key.len() > TOOL_KEY_FIXED && decode_tool_value(value).is_ok(),
    _ => return Ok(false),
  };
  if valid {
    Ok(true)
  } else {
    Err(StoreError::BadRow)
  }
}

/// The bytes `stored`, read at `row`'s place, as its text's whole or edit: as they are for a raw place; a revlog chunk
/// decoded through the process's chunk decoder, at most what `row` can make of a base `base_len` bytes long (a whole its
/// length; an edit its text's length and a hunk's head for each of the base's bytes and one more, the most hunks an edit
/// of it holds), counted.
///
/// # Errors
/// [`StoreError::NoChunkDecoder`] where none is installed; [`StoreError::Undecodable`] where the chunk does not decode
/// within that bound.
fn plain_of(
  stored: Vec<u8>,
  row: &TextRow,
  base_len: u64,
  cache: &mut TextCache,
) -> Result<Vec<u8>, StoreError> {
  if row.form == Form::Raw {
    return Ok(stored);
  }
  let decoder = CHUNK_DECODER.get().ok_or(StoreError::NoChunkDecoder)?;
  let most = match row.base {
    None => row.len,
    Some(_) => row
      .len
      .saturating_add(to_u64(HUNK_HEAD).saturating_mul(base_len.saturating_add(1))),
  };
  let plain = decoder(&stored, most).ok_or(StoreError::Undecodable)?;
  cache.decoded = cache.decoded.saturating_add(1);
  cache.decoded_most = cache.decoded_most.max(to_u64(plain.len()));
  Ok(plain)
}

impl Store {
  /// How the text `text` of repository `repository` is made, from its `T` row; none where no landed changeset kept it.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a row that does not decode; the engine's refusals.
  pub fn text_row(
    &mut self,
    repository: u128,
    text: &Identity,
  ) -> Result<Option<TextRow>, StoreError> {
    let mut value = Vec::with_capacity(TEXT_VALUE_BYTES);
    if !self
      .rows_mut()
      .get(&text_key(repository, text), &mut value)?
    {
      return Ok(None);
    }
    decode_row(&value).map(Some).ok_or(StoreError::BadRow)
  }

  /// The text `text` of repository `repository` from `offset` to its end, made from its chain into `cache` where the
  /// cache lacks it: its `T` rows walked down to a whole, then each edit read from its own changeset's payload and
  /// applied, so no changeset outside the chain is read. Empty at the text's end; none past it, or for a text no landed
  /// changeset kept.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a row, a place or an edit that does not hold together (a chain that loops, a place
  /// past its payload, an edit making another length); the engine's and the log's refusals.
  pub fn text_at<'c>(
    &mut self,
    staging: &Staging,
    repository: u128,
    text: &Identity,
    offset: u64,
    cache: &'c mut TextCache,
  ) -> Result<Option<&'c [u8]>, StoreError> {
    if cache.get(text).is_none() && !self.make(staging, repository, text, cache)? {
      return Ok(None);
    }
    let len = cache
      .lent(text)
      .map(<[u8]>::len)
      .ok_or(StoreError::BadRow)?;
    cache.read(
      *text,
      to_u64(len),
      (offset, to_u64(crate::store::PIECE_BYTES)),
    );
    // Held, or in the buffer the chain was made into where the bound could not hold it.
    let Some(whole) = cache.lent(text) else {
      return Err(StoreError::BadRow);
    };
    let start = usize::try_from(offset).map_err(|_| StoreError::BadRow)?;
    Ok(whole.get(start..))
  }

  /// The text `text` of repository `repository` whole, as [`Store::text_at`] makes and lends it, for a caller that takes
  /// it whole in one read (the owner's batch of a fetch's texts, `owner::StoreHandle::texts`). None for a text no landed
  /// changeset kept.
  ///
  /// The read is its walk's end, so the cache keeps no walk of it in flight (goal 93, main's round at 15b4f1061: read
  /// at its start through [`Store::text_at`] and taken whole, a text longer than a piece stayed a walk no later piece
  /// ended, and the cache's bound grew by each, to 4,792 chunks still live after hg's 57k clone).
  ///
  /// # Errors
  /// As [`Store::text_at`].
  pub fn text_whole<'c>(
    &mut self,
    staging: &Staging,
    repository: u128,
    text: &Identity,
    cache: &'c mut TextCache,
  ) -> Result<Option<&'c [u8]>, StoreError> {
    if cache.get(text).is_none() && !self.make(staging, repository, text, cache)? {
      return Ok(None);
    }
    let len = to_u64(
      cache
        .lent(text)
        .map(<[u8]>::len)
        .ok_or(StoreError::BadRow)?,
    );
    // Read whole, its reach its length: the walk, if any piece began one, ends here, and none begins.
    cache.read(*text, len, (0, len));
    cache.lent(text).map(Some).ok_or(StoreError::BadRow)
  }

  /// At most `most` bytes of the text `text` of repository `repository` from `offset`, as [`Store::text_at`] makes and
  /// lends it, for a caller that copies a text in slices of a step's bytes (goal 93, main's ruling of 2026-11-25: a
  /// fetch's texts copied by the owner at most a step's copy budget a request, a text past it in slices across
  /// requests). The read reaches `most` bytes, so its walk ends at the slice that reaches the text's end, whatever the
  /// slice's length against a piece. Empty at the text's end; none past it, or for a text no landed changeset kept.
  ///
  /// # Errors
  /// As [`Store::text_at`].
  pub fn text_slice<'c>(
    &mut self,
    staging: &Staging,
    repository: u128,
    (text, offset, most): (&Identity, u64, u64),
    cache: &'c mut TextCache,
  ) -> Result<Option<&'c [u8]>, StoreError> {
    if cache.get(text).is_none() && !self.make(staging, repository, text, cache)? {
      return Ok(None);
    }
    let len = to_u64(
      cache
        .lent(text)
        .map(<[u8]>::len)
        .ok_or(StoreError::BadRow)?,
    );
    cache.read(*text, len, (offset, most));
    let Some(whole) = cache.lent(text) else {
      return Err(StoreError::BadRow);
    };
    let start = usize::try_from(offset).map_err(|_| StoreError::BadRow)?;
    let end = start
      .saturating_add(usize::try_from(most).unwrap_or(usize::MAX))
      .min(whole.len());
    Ok(whole.get(start..end.max(start)))
  }

  /// A path's history in repository `repository`: each changeset that kept a version of `path` from sequence `from` on,
  /// at most `limit`, in order, with the text it kept.
  ///
  /// # Errors
  /// The engine's refusals; [`StoreError::BadRow`] for a row that does not decode.
  pub fn path_texts(
    &mut self,
    repository: u128,
    path: &[u8],
    from: u64,
    limit: usize,
  ) -> Result<Vec<(u64, Identity)>, StoreError> {
    let hash = *blake3::hash(path).as_bytes();
    let start = history_key(repository, &hash, (from, 0));
    let end = history_key(repository, &hash, (u64::MAX, u32::MAX));
    let (found, _) = self.scan_rows((&start, Some(&end), limit), |out, _| {
      let mut found = Vec::with_capacity(limit.min(out.len()));
      for (key, value) in out.iter() {
        if key.len() != HISTORY_KEY_BYTES {
          return Err(StoreError::BadRow);
        }
        let sequence = key
          .get(
            HISTORY_KEY_BYTES.saturating_sub(LONG + ORDINAL)
              ..HISTORY_KEY_BYTES.saturating_sub(ORDINAL),
          )
          .and_then(|bytes| bytes.try_into().ok())
          .map(u64::from_be_bytes)
          .ok_or(StoreError::BadRow)?;
        let identity: Identity = value.try_into().map_err(|_| StoreError::BadRow)?;
        found.push((sequence, identity));
      }
      Ok::<_, StoreError>(found)
    })?;
    found
  }

  /// Point-reads one already-formatted `I` row `key`, reusing `value` and counting one point read.
  fn tool_get_key(
    &mut self,
    key: &[u8],
    value: &mut Vec<u8>,
  ) -> Result<Option<(Identity, TextRow)>, StoreError> {
    value.clear();
    self.tool_point_read();
    if !self.rows_mut().get(key, value)? {
      return Ok(None);
    }
    decode_tool_value(value).map(Some)
  }

  /// Finishes every remaining asked id in `asked` from `start_at` onward using O(unique) point
  /// lookups with reused `key` and `value` buffers, writing each found version into all duplicate
  /// slots in `found`.
  fn point_fill_remaining(
    &mut self,
    asked: &Asked<'_>,
    start_at: usize,
    (key, value): (&mut ToolKeyBuf, &mut Vec<u8>),
    found: &mut [AskedVersion],
  ) -> Result<(), StoreError> {
    if value.capacity() < TOOL_VALUE_BYTES {
      value.reserve(TOOL_VALUE_BYTES.saturating_sub(value.len()));
    }
    let mut at = start_at;
    while let Some(id) = asked.id(at) {
      if let Some(version) = self.tool_get_key(key.format(id), value)? {
        fill_matching_slots(asked, &mut at, id, version, found);
      } else {
        skip_asked_while(asked, &mut at, |next| next == id);
      }
    }
    Ok(())
  }

  /// Scans one bounded `I`-table page starting at `key` up to `end`, recording scan and row-count
  /// counters and returning `(stats, more, trunk_branches_opened)`.
  fn scan_tool_page(
    &mut self,
    (key, prefix, end): (&[u8], &[u8; TOOL_KEY_FIXED], Option<&[u8]>),
    limit: usize,
    (asked, at): (&Asked<'_>, &mut usize),
    found: &mut [AskedVersion],
  ) -> Result<(PageStats, bool, u64), StoreError> {
    let opened_before = self.rows_scan_opened();
    self.tool_scan_read();
    let (read, more) = self.scan_rows((key, end, limit), |rows, _| {
      found_in_page(rows, prefix, (asked, at), found)
    })?;
    let stats = read?;
    self.add_tool_rows_scanned(stats.scanned);
    let opened = self.rows_scan_opened().saturating_sub(opened_before);
    Ok((stats, more, opened))
  }

  /// Reads multiple `tool_ids` under `hash` on one unified adaptive path: sorts ask positions in
  /// key order without merge-buffer allocation, probes with a bounded prefix scan using the store's
  /// kept scan buffers, keeps scanning when hit density beats [`is_sparse_scan`], and switches
  /// immediately to O(unique) point lookups with reused key/value buffers when keys are sparse
  /// (such as random SHA-1 revlog node batches).
  fn scan_tools_by_order(
    &mut self,
    repository: u128,
    hash: &Identity,
    tool_ids: &[Vec<u8>],
  ) -> Result<Vec<AskedVersion>, StoreError> {
    let prefix = tool_prefix(repository, hash);
    let end = prefix_end(&prefix);
    let order = sort_tool_order(tool_ids);
    let mut found: Vec<AskedVersion> = vec![None; tool_ids.len()];
    let asked = Asked {
      tool_ids,
      order: &order,
    };
    let shape = batch_key_shape(&asked);
    let mut key = ToolKeyBuf::new(&prefix, shape.max_id_len);
    let mut value = Vec::new();
    let mut at = 0usize;
    let mut unique_left = shape.unique;
    while let Some(first) = asked.id(at) {
      if unique_left <= 1 {
        self.point_fill_remaining(&asked, at, (&mut key, &mut value), &mut found)?;
        break;
      }
      let (stats, more, opened) = self.scan_tool_page(
        (key.format(first), &prefix, end.as_deref()),
        unique_left,
        (&asked, &mut at),
        &mut found,
      )?;
      unique_left = unique_left
        .saturating_sub(stats.matched_unique)
        .saturating_sub(stats.skipped_unique);
      if !more || stats.scanned == 0 || unique_left == 0 {
        break;
      }
      if is_sparse_scan(stats, self.page_size(), shape.avg_id_len, opened) {
        self.point_fill_remaining(&asked, at, (&mut key, &mut value), &mut found)?;
        break;
      }
    }
    Ok(found)
  }

  /// The versions of `path` in repository `repository` its tool names in `tool_ids` (Mercurial's nodes), in order, as
  /// they landed: each one's text identity and its own row (its base a version of the same path, its place its own
  /// edit's); none for one no landed changeset named.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a row that does not decode; the engine's refusals.
  pub fn texts_by_tools(
    &mut self,
    repository: u128,
    path: &[u8],
    tool_ids: &[Vec<u8>],
  ) -> Result<Vec<Option<(Identity, TextRow)>>, StoreError> {
    if tool_ids.is_empty() {
      return Ok(Vec::new());
    }
    let hash = *blake3::hash(path).as_bytes();
    if let [only] = tool_ids {
      let key = tool_key(repository, &hash, only);
      let mut value = Vec::with_capacity(TOOL_VALUE_BYTES);
      return Ok(vec![self.tool_get_key(&key, &mut value)?]);
    }
    self.scan_tools_by_order(repository, &hash, tool_ids)
  }

  /// The bytes at `place` in the log (an edit or a whole as its `T` row names it), read whole: what a stream sends as a
  /// revision's chunk, in place, no text made.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a place past its payload, or a payload no landed changeset holds; the log's refusals.
  pub fn place_bytes(&mut self, staging: &Staging, place: &Place) -> Result<Vec<u8>, StoreError> {
    self
      .places_bytes(staging, core::slice::from_ref(place))?
      .pop()
      .ok_or(StoreError::BadRow)
  }

  /// The bytes at each of `places`, in order (a stream's chunks, read in place): each run of places in one landed
  /// payload, in order, read in one read of the log while that read stays within [`COALESCED_SPAN_TIMES`] the bytes the
  /// run asks, each payload's place in the log found once. A log's revisions lie in order in their push's payload,
  /// apart only by each chunk's header, so a stream's batch is a read or a few, never a read a chunk (r25 on hg-src:
  /// about 230,000 reads a stream, a later stream 10.7 s). A place whose payload is still in flight is read from the
  /// staging.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a place past its payload, or a payload no landed changeset holds; the log's refusals.
  pub fn places_bytes(
    &mut self,
    staging: &Staging,
    places: &[Place],
  ) -> Result<Vec<Vec<u8>>, StoreError> {
    let mut out = Vec::with_capacity(places.len());
    self.visit_places_bytes(staging, places, |bytes| {
      out.push(bytes.to_vec());
      Ok(())
    })?;
    Ok(out)
  }

  /// Like [`Store::places_bytes`], packing every place into one contiguous [`FlatChunks`] buffer
  /// (`data` + `u32` ranges) to eliminate per-chunk `Vec<u8>` allocations and cross-thread frees.
  /// Validates total `sum(place.len)` against `max_bytes.min(u64::from(u32::MAX))` and reserves
  /// exact backing capacity before reading a single byte.
  ///
  /// # Errors
  /// [`StoreError::Sizing`] when `sum(place.len)` exceeds `max_bytes`, `u32::MAX`, or available
  /// memory; [`StoreError::BadRow`] or [`crate::log::LogError::Corrupt`] as in
  /// [`Store::places_bytes`].
  pub fn places_bytes_flat(
    &mut self,
    staging: &Staging,
    places: &[Place],
    max_bytes: u64,
  ) -> Result<FlatChunks, StoreError> {
    let cap = max_bytes.min(u64::from(u32::MAX));
    let mut total = 0u64;
    for place in places {
      total = total
        .checked_add(place.len)
        .filter(|sum| *sum <= cap)
        .ok_or(StoreError::Sizing("places batch past flat buffer bound"))?;
    }
    let total_usize =
      usize::try_from(total).map_err(|_| StoreError::Sizing("places batch past memory"))?;
    let mut data = Vec::new();
    data
      .try_reserve_exact(total_usize)
      .map_err(|_| StoreError::Sizing("places batch past memory"))?;
    let mut ranges = Vec::new();
    ranges
      .try_reserve_exact(places.len())
      .map_err(|_| StoreError::Sizing("places batch past memory"))?;
    self.visit_places_bytes(staging, places, |bytes| {
      let start =
        u32::try_from(data.len()).map_err(|_| StoreError::Sizing("places batch past u32 range"))?;
      let end_usize = data
        .len()
        .checked_add(bytes.len())
        .ok_or(StoreError::Sizing("places batch past memory"))?;
      let end =
        u32::try_from(end_usize).map_err(|_| StoreError::Sizing("places batch past u32 range"))?;
      data.extend_from_slice(bytes);
      ranges.push(start..end);
      Ok(())
    })?;
    self.flat_chunk_batch_read();
    Ok(FlatChunks { data, ranges })
  }

  /// Shared coalesced verified-span visitor for [`Store::places_bytes`] and
  /// [`Store::places_bytes_flat`]: borrows staging payloads directly without allocating and
  /// verifies every on-disk span in coalesced runs within [`COALESCED_SPAN_TIMES`].
  fn visit_places_bytes(
    &mut self,
    staging: &Staging,
    places: &[Place],
    mut on_place: impl FnMut(&[u8]) -> Result<(), StoreError>,
  ) -> Result<(), StoreError> {
    let mut at = 0;
    while let Some(first) = places.get(at) {
      if let Some(staged) = staging.get(&first.payload) {
        let slice = slice_place_bytes(staged, 0, first)?;
        on_place(slice)?;
        at = at.saturating_add(1);
        continue;
      }
      let (base, payload_len) = self
        .content_place(&first.payload)?
        .ok_or(StoreError::BadRow)?;
      let (end, span_start, span_end) = coalesced_place_run(places, at, first)?;
      if span_end > payload_len {
        return Err(StoreError::BadRow);
      }
      let slice_places = places.get(at..end).unwrap_or_default();
      self.with_verified_span(
        &first.payload,
        (base, payload_len),
        (span_start, span_end.saturating_sub(span_start)),
        |span| {
          for place in slice_places {
            on_place(slice_place_bytes(span, span_start, place)?)?;
          }
          Ok(())
        },
      )?;
      self.place_read();
      at = end;
    }
    Ok(())
  }
}

/// Computes the maximal coalesced run of ordered places in the same payload starting at `at`
/// within [`COALESCED_SPAN_TIMES`] read amplification: returns `(end_index, span_start, span_end)`.
fn coalesced_place_run(
  places: &[Place],
  at: usize,
  first: &Place,
) -> Result<(usize, u64, u64), StoreError> {
  let span_start = first.offset;
  let mut span_end = first
    .offset
    .checked_add(first.len)
    .ok_or(StoreError::BadRow)?;
  let mut asked = first.len;
  let mut end = at.saturating_add(1);
  while let Some(next) = places.get(end) {
    let Some(next_end) = next.offset.checked_add(next.len) else {
      break;
    };
    let grown = asked.saturating_add(next.len);
    let within = next_end.saturating_sub(span_start) <= grown.saturating_mul(COALESCED_SPAN_TIMES);
    if next.payload != first.payload || next.offset < span_end || !within {
      break;
    }
    span_end = next_end;
    asked = grown;
    end = end.saturating_add(1);
  }
  Ok((end, span_start, span_end))
}

/// Extracts `place`'s slice from `span` (whose byte 0 corresponds to `span_start`).
fn slice_place_bytes<'a>(
  span: &'a [u8],
  span_start: u64,
  place: &Place,
) -> Result<&'a [u8], StoreError> {
  let rel = place
    .offset
    .checked_sub(span_start)
    .ok_or(StoreError::BadRow)?;
  let from = usize::try_from(rel).map_err(|_| StoreError::BadRow)?;
  let len = usize::try_from(place.len).map_err(|_| StoreError::BadRow)?;
  let end = from.checked_add(len).ok_or(StoreError::BadRow)?;
  span.get(from..end).ok_or(StoreError::BadRow)
}

impl Store {
  /// Makes `text` and every text of its chain the cache lacks, keeping each: whether a landed changeset kept it.
  fn make(
    &mut self,
    staging: &Staging,
    repository: u128,
    text: &Identity,
    cache: &mut TextCache,
  ) -> Result<bool, StoreError> {
    // The chain, newest first, down to a whole or a text the cache holds; a chain longer than the texts its repository
    // could hold loops, refused.
    let mut chain: Vec<(Identity, TextRow)> = Vec::new();
    let mut at = *text;
    let mut seen = std::collections::BTreeSet::new();
    loop {
      if cache.get(&at).is_some() {
        break;
      }
      if !seen.insert(at) {
        return Err(StoreError::BadRow);
      }
      let Some(row) = self.text_row(repository, &at)? else {
        if chain.is_empty() {
          return Ok(false);
        }
        return Err(StoreError::BadRow);
      };
      chain.push((at, row));
      match row.base {
        Some(base) => at = base,
        None => break,
      }
    }
    // The chain's texts are kept as they are made, within the bound, so the next read of the path finds them. The chain is
    // made through the cache's two buffers, taken out while it is made and put back after, so a chunk the cache gives
    // back meanwhile loses nothing the next edit needs; the last text made stays in `base` for the read to lend.
    cache.shrink_buffers();
    cache.last_made = None;
    let mut base = std::mem::take(&mut cache.base);
    let mut next = std::mem::take(&mut cache.next);
    let made = self.make_chain(staging, chain, cache, &mut base, &mut next);
    cache.base = base;
    cache.next = next;
    made?;
    cache.last_made = Some(*text);
    Ok(true)
  }

  /// Makes the texts of `chain` (newest first, its oldest a whole or an edit of a text the cache holds), oldest first,
  /// each applied to the one before in `base` and made into `next`, verifying each rebuilt text's BLAKE3 against its
  /// expected `identity` before keeping it in `cache`.
  fn make_chain(
    &mut self,
    staging: &Staging,
    mut chain: Vec<(Identity, TextRow)>,
    cache: &mut TextCache,
    base: &mut Vec<u8>,
    next: &mut Vec<u8>,
  ) -> Result<(), StoreError> {
    base.clear();
    if let Some(held) = chain
      .last()
      .and_then(|(_, row)| row.base)
      .map(|at| cache.get(&at).ok_or(StoreError::BadRow))
    {
      base.extend_from_slice(held?);
    }
    while let Some((identity, row)) = chain.pop() {
      self.make_chain_step(staging, &identity, &row, cache, (base, next))?;
      std::mem::swap(base, next);
    }
    Ok(())
  }

  /// Reads, decodes, applies, and cryptographically verifies one chain step (`row`) into `next`.
  /// When decoding or delta application fails on an on-disk span, verifies the enclosing
  /// [`crate::store::PIECE_BYTES`] blocks so disk bit-flips surface as `LogError::Corrupt`.
  fn make_chain_step(
    &mut self,
    staging: &Staging,
    identity: &Identity,
    row: &TextRow,
    cache: &mut TextCache,
    (base, next): (&mut Vec<u8>, &mut Vec<u8>),
  ) -> Result<(), StoreError> {
    let bytes = self.read_place(staging, &row.place, cache)?;
    let plain = match plain_of(bytes, row, to_u64(base.len()), cache) {
      Ok(plain) => plain,
      Err(err) => {
        if matches!(err, StoreError::Undecodable) {
          self.verify_place_if_on_disk(staging, &row.place)?;
        }
        return Err(err);
      }
    };
    if let Err(err) = apply_and_verify_chain_step(identity, row, &plain, base, next, cache) {
      if matches!(err, StoreError::BadRow) {
        self.verify_place_if_on_disk(staging, &row.place)?;
      }
      return Err(err);
    }
    cache.changesets.insert(row.sequence);
    Ok(())
  }

  /// Verifies the on-disk [`crate::store::PIECE_BYTES`] blocks covering `place` so a disk
  /// bit-flip that broke chunk decoding or delta application is classified as `LogError::Corrupt`.
  fn verify_place_if_on_disk(
    &mut self,
    staging: &Staging,
    place: &Place,
  ) -> Result<(), StoreError> {
    if staging.get(&place.payload).is_some() {
      return Ok(());
    }
    let (at, payload_len) = self
      .content_place(&place.payload)?
      .ok_or(StoreError::BadRow)?;
    let _ =
      self.read_verified_span(&place.payload, (at, payload_len), (place.offset, place.len))?;
    Ok(())
  }

  /// The bytes at `place`: from the staging while its payload is in flight, else the exact span
  /// from the log. Callers in [`Self::make_chain`] verify every rebuilt text against its 256-bit
  /// BLAKE3 identity (and verify enclosing [`crate::store::PIECE_BYTES`] blocks on decode or delta
  /// error), avoiding O(PIECE_BYTES) read amplification on tiny texts while preserving end-to-end
  /// integrity; raw unhashed span reads ([`Self::places_bytes`]) verify blocks directly.
  fn read_place(
    &mut self,
    staging: &Staging,
    place: &Place,
    cache: &mut TextCache,
  ) -> Result<Vec<u8>, StoreError> {
    cache.places = cache.places.saturating_add(1);
    let len = usize::try_from(place.len).map_err(|_| StoreError::BadRow)?;
    if let Some(bytes) = staging.get(&place.payload) {
      let start = usize::try_from(place.offset).map_err(|_| StoreError::BadRow)?;
      return bytes
        .get(start..start.checked_add(len).ok_or(StoreError::BadRow)?)
        .map(<[u8]>::to_vec)
        .ok_or(StoreError::BadRow);
    }
    let (at, payload_len) = self
      .content_place(&place.payload)?
      .ok_or(StoreError::BadRow)?;
    let preamble_len =
      u64::try_from(crate::log::SEAL_PREAMBLE_BYTES).map_err(|_| StoreError::BadRow)?;
    if at < preamble_len {
      return Err(StoreError::Log(crate::log::LogError::Corrupt(
        "a read inside the store seal preamble",
      )));
    }
    let payload_end = at.checked_add(payload_len).ok_or(StoreError::BadRow)?;
    if payload_end > self.log().end() {
      return Err(StoreError::Log(crate::log::LogError::Corrupt(
        "a read past the committed records",
      )));
    }
    let end = place
      .offset
      .checked_add(place.len)
      .ok_or(StoreError::BadRow)?;
    if end > payload_len {
      return Err(StoreError::BadRow);
    }
    let read_at = at.checked_add(place.offset).ok_or(StoreError::BadRow)?;
    let mut bytes = Vec::new();
    bytes
      .try_reserve_exact(len)
      .map_err(|_| StoreError::Sizing("a text place past memory"))?;
    bytes.resize(len, 0);
    self.log().read_at(&mut bytes, read_at)?;
    Ok(bytes)
  }
}

/// Materializes one chain step into `next` (whole copy or delta edit over `base`), verifies its
/// whole-text BLAKE3 against `identity`, and inserts into `cache` only on a match so corrupted
/// bytes never poison [`TextCache`].
fn apply_and_verify_chain_step(
  identity: &Identity,
  row: &TextRow,
  bytes: &[u8],
  base: &[u8],
  next: &mut Vec<u8>,
  cache: &mut TextCache,
) -> Result<(), StoreError> {
  match row.base {
    None => {
      if to_u64(bytes.len()) != row.len {
        return Err(StoreError::BadRow);
      }
      next.clear();
      next.extend_from_slice(bytes);
    }
    Some(_) => {
      apply_into(base, bytes, row.len, next).map_err(|_| StoreError::BadRow)?;
      cache.edits = cache.edits.saturating_add(1);
    }
  }
  if *blake3::hash(next).as_bytes() != *identity {
    return Err(StoreError::Log(crate::log::LogError::Corrupt(
      "a text's bytes",
    )));
  }
  cache.made = cache.made.saturating_add(1);
  cache.keep(*identity, next, None);
  Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod flat_tests {
  use super::{FlatChunks, Place, split_flat_places};
  use crate::store::StoreError;

  fn assert_flat_chunks_roundtrip() {
    let flat = FlatChunks {
      data: b"alphaBetaGamma".to_vec(),
      ranges: vec![0..5, 5..9, 9..14],
    };
    assert_eq!(flat.len(), 3);
    assert!(!flat.is_empty());
    assert_eq!(flat.get(0), Some(b"alpha".as_slice()));
    assert_eq!(flat.get(1), Some(b"Beta".as_slice()));
    assert_eq!(flat.get(2), Some(b"Gamma".as_slice()));
    assert_eq!(flat.get(3), None);
    assert_eq!(
      flat.into_vecs(),
      vec![b"alpha".to_vec(), b"Beta".to_vec(), b"Gamma".to_vec()]
    );
  }

  /// W12-A2 `u32` offset split boundary & [`FlatChunks`] round-trip. Do: split synthetic
  /// [`Place`] slices whose lengths sum across `u32::MAX` and across a tighter caller room cap,
  /// feed a single place larger than `u32::MAX`, and verify [`FlatChunks::get`]/`into_vecs`
  /// boundary checks. Expect: maximal sub-ranges never exceeding `cap.min(u32::MAX)`, exact
  /// `StoreError::Sizing` refusal for oversized single places, and exact slice round-trip.
  #[test]
  fn places_flat_u32_split_boundary_and_roundtrip() {
    let max_u32 = u64::from(u32::MAX);
    let places = vec![
      Place {
        payload: [1; 32],
        offset: 0,
        len: max_u32 - 10,
      },
      Place {
        payload: [1; 32],
        offset: 0,
        len: 10,
      },
      Place {
        payload: [2; 32],
        offset: 0,
        len: 1,
      },
      Place {
        payload: [2; 32],
        offset: 1,
        len: max_u32 - 1,
      },
      Place {
        payload: [3; 32],
        offset: 0,
        len: 5,
      },
    ];
    let batches = split_flat_places(&places, u64::MAX).unwrap();
    assert_eq!(batches, vec![0..2, 2..4, 4..5]);

    let tight = vec![
      Place {
        payload: [1; 32],
        offset: 0,
        len: 60,
      },
      Place {
        payload: [1; 32],
        offset: 60,
        len: 40,
      },
      Place {
        payload: [1; 32],
        offset: 100,
        len: 1,
      },
    ];
    assert_eq!(split_flat_places(&tight, 100).unwrap(), vec![0..2, 2..3]);

    let too_big = [Place {
      payload: [9; 32],
      offset: 0,
      len: max_u32 + 1,
    }];
    assert!(matches!(
      split_flat_places(&too_big, u64::MAX),
      Err(StoreError::Sizing(_))
    ));
    assert!(matches!(
      split_flat_places(&tight, 50),
      Err(StoreError::Sizing(_))
    ));
    assert_flat_chunks_roundtrip();
  }
}
