//! A shard image's paged families (A-870 piece 1; main 01a20182's rulings of 2026-11-22 ~22:10 and ~22:30, goal 93).
//!
//! **Why.** The repository content store's and homes' entries rode the shard image one piece each: a window, a window
//! let go, a list, a name, a region hold, a landed record. After a whole-history push that is hundreds of thousands of
//! pieces, each built and parsed in the one call a publication or a restore makes; CI's x86 shard spun 1,040 ms in one
//! poll publishing them (run 45110563116, after arena-3's restart).
//!
//! **What.** Each family's entries are grouped into pages over the space of their coordinates (a content identity's
//! first eight bytes read big-endian, or a window's handle): a page is the aligned range of coordinates whose first
//! `depth` bits are `start`'s, and its piece carries every entry of the family in that range, each as the piece it
//! would have been alone (its key and bytes), so a restore expands a page and reads each entry as before. A page whose
//! bytes pass twice the page size splits into its two halves; a page of no entry has no piece. The page size is the
//! shard's copy slice (`ServerConfig::copy_slice_bytes`: the measured memcpy rate times a slice of the step quantum),
//! never a constant, so a page is encoded and parsed within a slice of a step.
//!
//! **The directory.** Which pages a family's coordinates lie in ([`Directory`]): rebuilt from the page pieces a
//! recovered image carries, a coordinate in no page found the largest aligned page its neighbours leave it
//! ([`Directory::page_of`]). A delta re-encodes only the pages its changes lie in ([`Encoder::dirty_marks`]); a
//! checkpoint plans every page afresh ([`plan`]).

use std::collections::{BTreeMap, BTreeSet};

/// A family of a shard image's paged entries: each keeps its own pages. Its discriminant is its byte in a page piece's
/// key ([`Family::byte`]), part of the image's format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum Family {
  /// The repository windows kept as chunks, by handle.
  /// Format: its byte in a page piece's key.
  Windows = 1,
  /// The content store's lists, by identity.
  /// Format: its byte in a page piece's key.
  Lists = 2,
  /// The content store's names, by identity.
  /// Format: its byte in a page piece's key.
  Names = 3,
  /// The content store's windows let go, by identity.
  /// Format: its byte in a page piece's key.
  Aways = 4,
  /// The objects this shard holds for the region, by identity.
  /// Format: its byte in a page piece's key.
  RegionHolds = 5,
  /// Homes' landed records, by identity.
  /// Format: its byte in a page piece's key.
  Landed = 6,
}

impl Family {
  /// Every family, in the order an image carries them.
  pub(crate) const ALL: [Family; 6] = [
    Family::Windows,
    Family::Lists,
    Family::Names,
    Family::Aways,
    Family::RegionHolds,
    Family::Landed,
  ];

  /// Its place in [`Family::ALL`], which a count by family ([`Turned::encoded_by_family`]) is in.
  pub(crate) fn index(self) -> usize {
    usize::from(self.byte().saturating_sub(1))
  }

  /// Its byte in a page piece's key: its discriminant.
  pub(crate) fn byte(self) -> u8 {
    self as u8
  }

  /// The family a page piece's key names by its byte.
  pub(crate) fn of_byte(byte: u8) -> Option<Family> {
    Family::ALL.into_iter().find(|family| family.byte() == byte)
  }
}

/// Format: the deepest page, a page of one coordinate: a coordinate's bits (`u64::BITS`).
const DEEPEST: u8 = 64;

/// The coordinates' bits past the first `depth`, set: a page of `depth`'s span less one (none past the deepest).
fn span_below(depth: u8) -> u64 {
  u64::MAX.checked_shr(u32::from(depth)).unwrap_or(0)
}

/// A page of a family: the coordinates whose first `depth` bits are `start`'s (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Page {
  /// How many leading bits its coordinates share.
  pub(crate) depth: u8,
  /// Its first coordinate.
  pub(crate) start: u64,
}

impl Page {
  /// The page of every coordinate.
  #[cfg(test)]
  pub(crate) const WHOLE: Page = Page { depth: 0, start: 0 };

  /// Its last coordinate.
  pub(crate) fn last(self) -> u64 {
    self.start.saturating_add(span_below(self.depth))
  }

  /// Whether `coordinate` lies in it.
  pub(crate) fn contains(self, coordinate: u64) -> bool {
    (self.start..=self.last()).contains(&coordinate)
  }

  /// Its two halves, none for a page of one coordinate.
  fn halves(self) -> Option<(Page, Page)> {
    if self.depth >= DEEPEST {
      return None;
    }
    let depth = self.depth.saturating_add(1);
    let second = self.start | 1u64.checked_shl(u32::from(DEEPEST.saturating_sub(depth)))?;
    Some((
      Page {
        depth,
        start: self.start,
      },
      Page {
        depth,
        start: second,
      },
    ))
  }

  /// The aligned page of `depth` holding `coordinate`.
  fn at(depth: u8, coordinate: u64) -> Page {
    Page {
      depth,
      start: coordinate & !span_below(depth),
    }
  }
}

/// One entry of a family, as the piece it would be alone: its coordinate, its piece key and its bytes.
/// A page of one family: the key a publication's and a checkpoint's pieces are named by.
pub(crate) type FamilyPage = (Family, Page);

pub(crate) type Entry = (
  u64,
  [u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES],
  EntryBytes,
);

/// Format: the most bytes an entry keeps inline ([`EntryBytes::Inline`]): two content identities, a name's (an object's
/// and its root's), past a window let go's (an identity and its length) and a lone region hold's.
pub(crate) const INLINE_ENTRY_BYTES: usize = 2 * 32;

/// An entry's bytes (goal 93, main's ruling of 2026-11-25 on the image's publication churn: a page's entries were read
/// a heap buffer each, 7.7% of a 2,000-changeset push's allocations for the windows let go alone): inline where they fit
/// [`INLINE_ENTRY_BYTES`], so the numerous small entries allocate nothing; else the buffer they were read into (a
/// window's piece, a list's bytes, a hold's owners), moved, never copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EntryBytes {
  /// Bytes that fit inline: their length, and the bytes.
  Inline {
    /// How many of `bytes` are the entry's.
    len: u8,
    /// The bytes, the first `len` the entry's.
    bytes: [u8; INLINE_ENTRY_BYTES],
  },
  /// Bytes in a buffer of their own.
  Owned(Vec<u8>),
}

impl EntryBytes {
  /// The bytes of `parts` one after another: inline where they fit, else gathered into a buffer.
  pub(crate) fn of(parts: &[&[u8]]) -> EntryBytes {
    let len = parts
      .iter()
      .fold(0usize, |len, part| len.saturating_add(part.len()));
    if let Ok(short) = u8::try_from(len)
      && len <= INLINE_ENTRY_BYTES
    {
      let mut bytes = [0u8; INLINE_ENTRY_BYTES];
      let mut at = 0usize;
      for part in parts {
        if let Some(into) = bytes.get_mut(at..at.saturating_add(part.len())) {
          into.copy_from_slice(part);
        }
        at = at.saturating_add(part.len());
      }
      return EntryBytes::Inline { len: short, bytes };
    }
    EntryBytes::Owned(parts.concat())
  }

  /// The bytes of `buffer`, moved in: its allocation was made, so it is kept and counted (w-shared's review: copied
  /// inline and dropped, it was made and went uncounted).
  pub(crate) fn owned(buffer: Vec<u8>) -> EntryBytes {
    EntryBytes::Owned(buffer)
  }

  /// The heap bytes it holds of its own: none inline.
  fn heap_bytes(&self) -> usize {
    match self {
      EntryBytes::Inline { .. } => 0,
      EntryBytes::Owned(buffer) => buffer.capacity(),
    }
  }
}

impl core::ops::Deref for EntryBytes {
  type Target = [u8];

  fn deref(&self) -> &[u8] {
    match self {
      EntryBytes::Inline { len, bytes } => bytes.get(..usize::from(*len)).unwrap_or(&[]),
      EntryBytes::Owned(buffer) => buffer,
    }
  }
}

/// Format: the bytes a page piece spends on an entry beyond its bytes: its key and its length.
pub(crate) const ENTRY_HEAD: usize = slates_vfs::recover::HELD_PIECE_KEY_BYTES + size_of::<u32>();

/// The bytes `entries` take in a page piece.
fn bytes_of(entries: &[Entry]) -> usize {
  entries.iter().fold(0usize, |sum, (_, _, bytes)| {
    sum.saturating_add(ENTRY_HEAD).saturating_add(bytes.len())
  })
}

/// The pages `entries` (in coordinate order, all inside `page`) fill when each holds at most `limit` bytes, or is a
/// page of one coordinate: each with the range of `entries` it holds, every page of the cover named, those of no entry
/// with an empty range (the directory's, never a piece).
pub(crate) fn plan(
  entries: &[Entry],
  page: Page,
  limit: usize,
) -> Vec<(Page, core::ops::Range<usize>)> {
  let mut out = Vec::new();
  plan_into(entries, (page, 0), limit, &mut out);
  out
}

/// [`plan`] into `out`, `entries` beginning at index `at` of the whole.
fn plan_into(
  entries: &[Entry],
  (page, at): (Page, usize),
  limit: usize,
  out: &mut Vec<(Page, core::ops::Range<usize>)>,
) {
  let end = at.saturating_add(entries.len());
  let halves = page.halves().filter(|_| bytes_of(entries) > limit);
  let Some((first, second)) = halves else {
    out.push((page, at..end));
    return;
  };
  let split = entries.partition_point(|(coordinate, _, _)| *coordinate < second.start);
  let Some((low, high)) = entries.split_at_checked(split) else {
    out.push((page, at..end));
    return;
  };
  plan_into(low, (first, at), limit, out);
  plan_into(high, (second, at.saturating_add(split)), limit, out);
}

/// Adds `len` encoded bytes to `family`'s tally ([`Turned::encoded_by_family`]).
fn tally(by_family: &mut [u64; Family::ALL.len()], family: Family, len: usize) {
  if let Some(tally) = by_family.get_mut(family.index()) {
    *tally = tally.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
  }
}

/// Format: the version of a page piece's bytes.
const PAGE_VERSION: u8 = 1;

std::thread_local! {
  /// The bytes this shard's thread has encoded into page pieces ([`encode_page`]), ever: what a step's encoding is read
  /// by (A-870 piece 2: a publication's step encodes at most a slice).
  static ENCODED: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// The bytes this shard's thread has encoded into page pieces, ever ([`ENCODED`]).
#[cfg(test)]
pub(crate) fn encoded_bytes() -> u64 {
  ENCODED.with(core::cell::Cell::get)
}

/// Format: a page piece's head: its version byte and its entries' count.
const PAGE_HEAD: usize = 1 + size_of::<u32>();

/// Adds `len` bytes to this shard's thread's encoded bytes ([`ENCODED`]).
fn count_encoded(len: usize) {
  ENCODED.with(|encoded| {
    encoded.set(
      encoded
        .get()
        .saturating_add(u64::try_from(len).unwrap_or(u64::MAX)),
    );
  });
}

/// Each of `entries` as a page piece carries it, onto `out`: its key, length and bytes.
fn put_entries(out: &mut Vec<u8>, entries: &[Entry]) {
  for (_, key, bytes) in entries {
    out.extend_from_slice(key);
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(bytes);
  }
}

/// The page piece of `committed`'s entries then `appended`'s (goal 93, the Aways append rule): `committed` copied, its
/// count raised, and only `appended` encoded, so the bytes are [`encode_page`]'s of the two together. The bytes encoded
/// are `appended`'s alone. None where `committed` is no page piece's head.
fn append_page(committed: &[u8], appended: &[Entry]) -> Option<Vec<u8>> {
  let (&version, rest) = committed.split_first()?;
  if version != PAGE_VERSION {
    return None;
  }
  let count = u32::from_le_bytes(rest.get(..size_of::<u32>())?.try_into().ok()?);
  let count = count.checked_add(u32::try_from(appended.len()).ok()?)?;
  let mut out = Vec::with_capacity(committed.len().saturating_add(bytes_of(appended)));
  out.push(PAGE_VERSION);
  out.extend_from_slice(&count.to_le_bytes());
  out.extend_from_slice(committed.get(PAGE_HEAD..)?);
  put_entries(&mut out, appended);
  count_encoded(bytes_of(appended));
  Some(out)
}

/// Where each entry of a page piece's `bytes` ends, in order; none for bytes no page wrote.
fn entry_ends(bytes: &[u8]) -> Option<Vec<usize>> {
  let (&version, rest) = bytes.split_first()?;
  if version != PAGE_VERSION {
    return None;
  }
  let count = usize::try_from(u32::from_le_bytes(
    rest.get(..size_of::<u32>())?.try_into().ok()?,
  ))
  .ok()?;
  if count > bytes.len().checked_div(ENTRY_HEAD)? {
    return None;
  }
  let mut ends = Vec::with_capacity(count);
  let mut at = PAGE_HEAD;
  for _ in 0..count {
    let len_at = at.checked_add(slates_vfs::recover::HELD_PIECE_KEY_BYTES)?;
    let len = bytes.get(len_at..len_at.checked_add(size_of::<u32>())?)?;
    let len = usize::try_from(u32::from_le_bytes(len.try_into().ok()?)).ok()?;
    at = len_at.checked_add(size_of::<u32>())?.checked_add(len)?;
    ends.push(at);
  }
  (at == bytes.len()).then_some(ends)
}

/// A committed page piece and where its entries end ([`entry_ends`]): what a split of a page changed only past its last
/// coordinate copies its unchanged entries from.
struct CommittedPiece<'a> {
  /// The piece's bytes.
  bytes: &'a [u8],
  /// Where each of its entries ends.
  ends: Vec<usize>,
}

impl CommittedPiece<'_> {
  /// Where its entry `at` begins.
  fn start(&self, at: usize) -> usize {
    match at.checked_sub(1) {
      Some(before) => self.ends.get(before).copied().unwrap_or(self.bytes.len()),
      None => PAGE_HEAD,
    }
  }

  /// Whether `held`'s first entries are its entries, key for key, and the rest past them: what lets a page's split take
  /// them from it.
  fn leads(&self, held: &[Entry]) -> bool {
    let key = slates_vfs::recover::HELD_PIECE_KEY_BYTES;
    held.len() >= self.ends.len()
      && held
        .iter()
        .enumerate()
        .take(self.ends.len())
        .all(|(at, (_, held_key, _))| {
          let start = self.start(at);
          self.bytes.get(start..start.saturating_add(key)) == Some(held_key.as_slice())
        })
  }

  /// The page piece of `held[range]`, `held` led by its entries ([`CommittedPiece::leads`]): those of them in the range
  /// copied from its bytes, the rest encoded. The bytes, and the bytes encoded (the head and the rest).
  fn piece_of(&self, held: &[Entry], range: core::ops::Range<usize>) -> Option<(Vec<u8>, usize)> {
    let copied_to = range.end.min(self.ends.len()).max(range.start);
    let rest = held.get(copied_to..range.end)?;
    let copied = self
      .bytes
      .get(self.start(range.start)..self.start(copied_to))?;
    let count = u32::try_from(range.len()).ok()?;
    let mut out = Vec::with_capacity(
      PAGE_HEAD
        .saturating_add(copied.len())
        .saturating_add(bytes_of(rest)),
    );
    out.push(PAGE_VERSION);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(copied);
    put_entries(&mut out, rest);
    let encoded = PAGE_HEAD.saturating_add(bytes_of(rest));
    count_encoded(encoded);
    Some((out, encoded))
  }
}

impl CommittedPiece<'_> {
  /// Its entry `at`'s key and bytes.
  fn entry(&self, at: usize) -> Option<(&[u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], &[u8])> {
    let start = self.start(at);
    let key_end = start.checked_add(slates_vfs::recover::HELD_PIECE_KEY_BYTES)?;
    let key = self.bytes.get(start..key_end)?.try_into().ok()?;
    let bytes = self
      .bytes
      .get(key_end.checked_add(size_of::<u32>())?..*self.ends.get(at)?)?;
    Some((key, bytes))
  }

  /// Each of its entries' coordinates (`coordinate_of`), none unless every one names one inside `page`, in order.
  fn coordinates(
    &self,
    (family, page): (Family, Page),
    coordinate_of: EntryCoordinate<'_>,
  ) -> Option<Vec<u64>> {
    let mut coordinates: Vec<u64> = Vec::with_capacity(self.ends.len());
    for at in 0..self.ends.len() {
      let (key, bytes) = self.entry(at)?;
      let coordinate = coordinate_of(family, key, bytes)?;
      let in_order = coordinates
        .last()
        .is_none_or(|before| *before <= coordinate);
      if !page.contains(coordinate) || !in_order {
        return None;
      }
      coordinates.push(coordinate);
    }
    Some(coordinates)
  }
}

/// A page's changes since the committed cut against its committed piece ([`Encoder::changed_since`]).
#[derive(Debug)]
struct Changed {
  /// The committed piece's last coordinate.
  last: u64,
  /// The changes' coordinates at or before it, in order: the piece's entries there are replaced by the cut's.
  within: Vec<u64>,
  /// The committed piece's entries' bytes.
  committed_bytes: usize,
}

/// A committed piece being cut into a page's new piece ([`Encoder::cut_committed`]): the piece's entries kept are copied
/// a run at a time, the cut's encoded between them.
struct PieceCut<'a> {
  /// The piece cut.
  piece: &'a CommittedPiece<'a>,
  /// The new piece's bytes, its count written last.
  out: Vec<u8>,
  /// The piece's entries kept and not yet copied: from the first to the one past the last.
  run: Option<(usize, usize)>,
  /// The new piece's entries.
  count: u32,
  /// The new piece's last coordinate.
  last: Option<u64>,
  /// Whether a count overflowed.
  overflowed: bool,
}

impl<'a> PieceCut<'a> {
  /// A cut of `piece`, nothing in it yet.
  fn new(piece: &'a CommittedPiece<'a>) -> PieceCut<'a> {
    let mut out = Vec::with_capacity(piece.bytes.len());
    out.push(PAGE_VERSION);
    out.extend_from_slice(&0u32.to_le_bytes());
    PieceCut {
      piece,
      out,
      run: None,
      count: 0,
      last: None,
      overflowed: false,
    }
  }

  /// Copies the run of the piece's entries kept so far.
  fn flush(&mut self) {
    if let Some((from, to)) = self.run.take()
      && let Some(run) = self
        .piece
        .bytes
        .get(self.piece.start(from)..self.piece.start(to))
    {
      self.out.extend_from_slice(run);
    }
  }

  /// Counts one more entry, at `coordinate`.
  fn counted(&mut self, coordinate: u64) {
    match self.count.checked_add(1) {
      Some(count) => self.count = count,
      None => self.overflowed = true,
    }
    self.last = Some(coordinate);
  }

  /// Keeps the piece's entry `at`, at `coordinate`.
  fn keep(&mut self, at: usize, coordinate: u64) {
    let next = at.saturating_add(1);
    self.run = match self.run {
      Some((from, to)) if to == at => Some((from, next)),
      _ => {
        self.flush();
        Some((at, next))
      }
    };
    self.counted(coordinate);
  }

  /// Leaves the piece's next entry out.
  fn skip(&mut self) {
    self.flush();
  }

  /// Puts `entries`, encoded, after what is in.
  fn put(&mut self, entries: &[Entry]) {
    self.flush();
    put_entries(&mut self.out, entries);
    for (coordinate, _, _) in entries {
      self.counted(*coordinate);
    }
  }

  /// The new piece's bytes, its count of entries and its last coordinate; none where a count overflowed.
  fn finish(mut self) -> Option<(Vec<u8>, u32, Option<u64>)> {
    self.flush();
    if self.overflowed {
      return None;
    }
    self
      .out
      .get_mut(1..PAGE_HEAD)?
      .copy_from_slice(&self.count.to_le_bytes());
    Some((self.out, self.count, self.last))
  }
}

/// A page piece's bytes: its version, its entries' count, then each entry's key, length and bytes.
pub(crate) fn encode_page(entries: &[Entry]) -> Vec<u8> {
  let mut out = Vec::with_capacity(PAGE_HEAD.saturating_add(bytes_of(entries)));
  out.push(PAGE_VERSION);
  out.extend_from_slice(
    &u32::try_from(entries.len())
      .unwrap_or(u32::MAX)
      .to_le_bytes(),
  );
  put_entries(&mut out, entries);
  count_encoded(out.len());
  out
}

/// The entries a page piece's bytes carry, each its key and bytes; none for bytes no page wrote (a version, count or
/// length past what they hold).
pub(crate) fn decode_page(
  bytes: &[u8],
) -> Option<Vec<([u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], Vec<u8>)>> {
  let (&version, rest) = bytes.split_first()?;
  if version != PAGE_VERSION {
    return None;
  }
  let (count, mut rest) = rest.split_at_checked(size_of::<u32>())?;
  let count = usize::try_from(u32::from_le_bytes(count.try_into().ok()?)).ok()?;
  // Each entry is at least its head: a count past what the bytes could hold is refused before anything is reserved.
  if count > rest.len().checked_div(ENTRY_HEAD)? {
    return None;
  }
  let mut entries = Vec::with_capacity(count);
  for _ in 0..count {
    let (key, after) = rest.split_at_checked(slates_vfs::recover::HELD_PIECE_KEY_BYTES)?;
    let (len, after) = after.split_at_checked(size_of::<u32>())?;
    let len = usize::try_from(u32::from_le_bytes(len.try_into().ok()?)).ok()?;
    let (entry, after) = after.split_at_checked(len)?;
    entries.push((key.try_into().ok()?, entry.to_vec()));
    rest = after;
  }
  rest.is_empty().then_some(entries)
}

/// A family's pages ([`Page`]), each by its first coordinate: a cover of the coordinates, every page apart.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Directory {
  /// Each page's depth, by its first coordinate.
  pages: BTreeMap<u64, u8>,
}

impl Clone for Directory {
  /// A copy of every page: work a family's size, which the encoder's turns and drains never pay (A-870 F2), counted
  /// under a test (`DIRECTORY_PAGES_COPIED`).
  fn clone(&self) -> Directory {
    #[cfg(test)]
    DIRECTORY_PAGES_COPIED.with(|copied| {
      copied.set(copied.get().saturating_add(self.pages.len()));
    });
    Directory {
      pages: self.pages.clone(),
    }
  }
}

#[cfg(test)]
thread_local! {
  /// Test support (F2): the directory pages this thread's copies of a [`Directory`] copied.
  static DIRECTORY_PAGES_COPIED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
  /// Test support: [`Directory::page_of`] lookups run on this thread (non-vacuity work counter for [`Encoder::mark`]).
  static PAGE_OF_LOOKUPS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
  /// Test support: reads on [`committed_pages::CommittedPages`] (`get` / `iter`) run on this thread (structurally
  /// bypass-proof non-vacuity work counter for [`Encoder::cut_cost`] and [`Encoder::in_flight_left`]).
  static CUT_COST_PROBES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
  /// Test support: `committed` lookups run by [`Encoder::in_flight_left`] on this thread (non-vacuity work counter).
  static IN_FLIGHT_LEFT_PROBES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

impl Directory {
  /// The directory of `pages`, as a recovered image's page pieces name them.
  pub(crate) fn of(pages: impl IntoIterator<Item = Page>) -> Directory {
    Directory {
      pages: pages
        .into_iter()
        .map(|page| (page.start, page.depth))
        .collect(),
    }
  }

  /// Its pages, in coordinate order.
  #[cfg(test)]
  pub(crate) fn pages(&self) -> impl Iterator<Item = Page> + '_ {
    self.pages.iter().map(|(start, depth)| Page {
      depth: *depth,
      start: *start,
    })
  }

  /// The page `coordinate` lies in: its page in the directory, or, in a gap no page of it covers, the largest aligned
  /// page the gap holds (a directory of no page is one page of every coordinate).
  pub(crate) fn page_of(&self, coordinate: u64) -> Page {
    #[cfg(test)]
    PAGE_OF_LOOKUPS.with(|count| count.set(count.get().saturating_add(1)));
    let before = self
      .pages
      .range(..=coordinate)
      .next_back()
      .map(|(start, depth)| Page {
        depth: *depth,
        start: *start,
      });
    if let Some(page) = before.filter(|page| page.contains(coordinate)) {
      return page;
    }
    let after = self
      .pages
      .range(coordinate..)
      .next()
      .map(|(start, _)| *start);
    let gap_first = before.map_or(0, |page| page.last().saturating_add(1));
    let gap_last = after.map_or(u64::MAX, |start| start.saturating_sub(1));
    (0..=DEEPEST)
      .map(|depth| Page::at(depth, coordinate))
      .find(|page| page.start >= gap_first && page.last() <= gap_last)
      .unwrap_or(Page::at(DEEPEST, coordinate))
  }

  /// Replaces `old` with `new` (a page's replanned cover).
  pub(crate) fn replace(&mut self, old: Page, new: impl IntoIterator<Item = Page>) {
    self.pages.remove(&old.start);
    for page in new {
      self.pages.insert(page.start, page.depth);
    }
  }
}

/// Every family's [`Directory`], the shard image's paged families as published.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Directories {
  /// Each family's.
  pub(crate) families: BTreeMap<Family, Directory>,
}

/// What a page's changes since the committed cut are, for its cut ([`Encoder::dirty_marks`]): the coordinates they lie
/// at, or the page whole (a split's pages, which no committed piece holds).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Marked {
  /// Re-encoded whole.
  Whole,
  /// The coordinates its changes lie at. Bound: the changes the stores keep since the committed publication.
  At(BTreeSet<u64>),
}

/// The coordinate of a committed entry of `family`, its key and bytes, as the family's reader gives it
/// ([`Encoder::turn`]'s `coordinate_of`; `content_holder::entry_coordinate`): what a cut of a committed piece reads its
/// entries' places by (goal 93, A-930's other half). None where the entry does not name one.
pub(crate) type EntryCoordinate<'a> =
  &'a dyn Fn(Family, &[u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], &[u8]) -> Option<u64>;

/// Test support: records one point read or iterated entry on `committed_pages::CommittedPages`.
#[cfg(test)]
fn note_committed_probe() {
  CUT_COST_PROBES.with(|count| count.set(count.get().saturating_add(1)));
}

/// Encapsulated committed-page table whose read accessors are structurally counted under `#[cfg(test)]` so no caller
/// in `image_pages` can read or scan `Encoder::committed` without moving `CUT_COST_PROBES`.
mod committed_pages {
  use std::collections::BTreeMap;

  use super::{Family, Page};

  /// Committed page bytes keyed by `(Family, Page)` with a private map field so every read goes through the counted
  /// accessors.
  #[derive(Debug, Default)]
  pub(super) struct CommittedPages {
    /// Each committed page's encoded bytes, kept private to this module so no caller can bypass the read counter.
    pages: BTreeMap<(Family, Page), Vec<u8>>,
  }

  impl CommittedPages {
    /// Builds the committed table from recovered page pieces.
    pub(super) fn from_pages(pages: Vec<((Family, Page), Vec<u8>)>) -> Self {
      Self {
        pages: pages.into_iter().collect(),
      }
    }

    /// Reads `key`'s committed bytes, incrementing `CUT_COST_PROBES` under `#[cfg(test)]`.
    pub(super) fn get(&self, key: &(Family, Page)) -> Option<&[u8]> {
      #[cfg(test)]
      super::note_committed_probe();
      self.pages.get(key).map(Vec::as_slice)
    }

    /// Reads `key`'s committed byte length, zero when uncommitted (counted via [`Self::get`]).
    pub(super) fn len_of(&self, key: &(Family, Page)) -> u64 {
      self
        .get(key)
        .map_or(0, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX))
    }

    /// Inserts or replaces `key`'s committed bytes, returning the previous bytes if any.
    pub(super) fn insert(&mut self, key: (Family, Page), bytes: Vec<u8>) -> Option<Vec<u8>> {
      self.pages.insert(key, bytes)
    }

    /// Removes `key`'s committed bytes, returning the removed bytes if any.
    pub(super) fn remove(&mut self, key: &(Family, Page)) -> Option<Vec<u8>> {
      self.pages.remove(key)
    }

    /// Iterates every committed page for checkpoint emission ([`super::Encoder::whole`]), counting each yielded entry
    /// under `#[cfg(test)]`.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&(Family, Page), &[u8])> + '_ {
      self.pages.iter().map(|(key, bytes)| {
        #[cfg(test)]
        super::note_committed_probe();
        (key, bytes.as_slice())
      })
    }
  }
}

/// What a shard's image encoder holds (A-870 piece 2; main 01a20182's ruling of 2026-11-23: the encoding moves off the
/// publication's step, the image a cut of one moment). The pages of the last committed cut, as their bytes, so a
/// checkpoint copies them; the cut in flight ([`Encoder::begin`]: the pages dirty at its moment, each frozen in its
/// store so it reads as at the cut whatever changes after, `slates_vcs::preimage`), its pages re-encoded a slice a turn
/// ([`Encoder::turn`]) and the directories they make; the pages a change since lies in, the next cut's. A publication
/// carries the re-encoded pages once every page of the cut is ([`Encoder::cut`]): then they and the committed ones are
/// the shard's entries at the cut's moment exactly (F2, copy-on-write by entry; main 01a20182's rulings of 2026-11-23).
/// Otherwise it carries the committed cut again, and the arena keeps every block that cut names.
#[derive(Debug, Default)]
pub(crate) struct Encoder {
  /// Each page's bytes in the last committed cut, encapsulated so every read is counted in tests.
  committed: committed_pages::CommittedPages,
  /// The last coordinate of each committed page's entries, where this encoder encoded it (a recovered image's pages
  /// have none until re-encoded once): past it, a change appends (goal 93, the Aways append rule).
  committed_last: BTreeMap<(Family, Page), u64>,
  /// The last coordinate of each page re-encoded since the last committed cut, as [`Encoder::committed_last`] is of the
  /// committed ones.
  pending_last: BTreeMap<(Family, Page), u64>,
  /// Of the pages dirty, where their changes since lie ([`Marked`]): a page changed only past its committed piece's last
  /// coordinate appends; one changed at its committed entries is a cut of the piece (A-930).
  dirty_marks: BTreeMap<(Family, Page), Marked>,
  /// The directories as the pages re-encoded since leave them.
  working: Directories,
  /// The pages re-encoded since the last committed cut: each one's bytes, none for a page now of no entry (its piece
  /// removed).
  pending: BTreeMap<(Family, Page), Option<Vec<u8>>>,
  /// The pages a change since lies in, not yet in a cut: the next cut's.
  dirty: BTreeSet<(Family, Page)>,
  /// Committed bytes of every page currently in [`Encoder::dirty`]: maintained incrementally on every insert/remove of
  /// `dirty` and every update of `committed` so [`Encoder::cut_cost`], [`Encoder::due`] and [`Encoder::hold`] stay
  /// O(1) instead of scanning `dirty` against `committed` on every drain and borrow.
  dirty_cost: u64,
  /// The cut in flight: begun, its publication not yet committed.
  cut: Option<Cut>,
  /// Owed since a publication found the pages dirty: the turn it began at and how many turns it may take
  /// ([`Encoder::skipped`]).
  owed: Option<(u64, u64)>,
  /// The turns the encoder has run.
  turns: u64,
  /// Next ownership token assigned to a spawned `content_holder::image_catch_up` task.
  catch_up_next: u64,
  /// Ownership token of the live `content_holder::image_catch_up` task, `None` when none is running.
  catching_up: Option<u64>,
  /// When the encoder last turned, on the host's monotonic clock ([`Encoder::note_turned`]): the catch-up's reading.
  turned_ns: u64,
  /// Whether the elective changes pause for the held frees ([`Encoder::pause_for_held`]) until the cut in flight
  /// commits.
  held_paused: bool,
  /// The held frees each doubling line last logged ([`HeldLine`], [`Encoder::held_log_due`]).
  held_logged: HeldLogged,
  /// Highest held-frees reading forwarded to `IMAGE_HELD_PEAK` on this shard, so non-peak drains skip a refusal-map
  /// lookup.
  held_drain_peak: u64,
  /// Highest held-frees reading forwarded to `IMAGE_HELD_AT_BORROW_PEAK` on this shard, so non-peak borrows skip a
  /// refusal-map lookup.
  held_borrow_peak: u64,
  /// The tasks whose elective changes wait while paused ([`Encoder::paused`]), each once (`Waker::will_wake`), woken by
  /// the publication that carries the cut ([`Encoder::committed`]). Bound: the let-go tasks live on the shard (a landed
  /// pack's queue, one; a committed hg run's or import's, one each).
  waiting: Vec<core::task::Waker>,
  /// The pages first dirtied while paused, not yet re-encoded: the never-paused changes' own (puts, bring-backs), whose
  /// encoding a turn counts apart ([`Turned::imposed`]). Bound: the dirty pages.
  dirtied_paused: BTreeSet<(Family, Page)>,
  /// The buffer a turn's reads fill, lent to each and kept between turns: grown to the most a capped read holds, about
  /// twice a page's bytes in entries ([`Encoder::read_cap`]); a page of one coordinate read whole may grow it past that
  /// for its turn, which shrinks it back before it is kept.
  scratch: Vec<Entry>,
  /// Whether a cut was asked for since the last began: a ticket's wait (`homes::PublishedHere`), or the shard settling
  /// idle ([`Encoder::ask`]). Such a cut begins whatever its cost (A-930's cadence, main's ruling (ii) of 2026-11-27).
  asked: bool,
  /// The bytes changed since the last cut began, as their pages' committed pieces measure them: a change's coordinate
  /// counted once, at its page's mean committed entry ([`Encoder::mark`]).
  changed: u64,
  /// The bytes the content arena holds freed for the committed cut, which may name them ([`Encoder::hold`]): what not
  /// cutting costs in memory, counted with the changes, so a cut deferred never holds more than it would cost.
  held: u64,
  /// The held frees past which the shard's sweep looks at once rather than an interval on
  /// ([`Encoder::held_past_look`]): the waiting cut's cost at the last drain, or twice what was held then, whichever
  /// is more.
  look_at: u64,
}

/// An image cut in flight (F2): the pages dirty at its moment not yet re-encoded, and its
/// generation in homes' tickets (`crate::vcs_store::homes::cut_begun`), published when it is carried.
#[derive(Debug)]
struct Cut {
  /// Its pages not yet re-encoded, each frozen in its store until it is.
  remaining: BTreeSet<(Family, Page)>,
  /// Cached `(page_bytes, in_flight_left)` over [`Cut::remaining`], updated incrementally as pages are popped in
  /// [`Encoder::turn`] or split back in [`Encoder::split_at_stop`], so steady-state borrows read [`Encoder::in_flight_left`]
  /// in O(1) instead of scanning `remaining` against `committed`.
  left_cache: core::cell::Cell<Option<(u64, u64)>>,
  /// Of its pages, where their changes since the committed cut lie ([`Encoder::dirty_marks`] at its begin).
  marked: BTreeMap<(Family, Page), Marked>,
  /// Its generation in homes' tickets.
  generation: u64,
  /// The encoder's turns as it began ([`Encoder::catch_up_reading`]).
  begun_at: u64,
  /// Test support (F2's oracle): its pages at its moment, which bound its pre-images.
  #[cfg(test)]
  frozen: Vec<(Family, Page)>,
}

/// A line that logs the held frees at each doubling (`content_holder`): at a drain, or at a borrow's end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldLine {
  /// `content_holder::image_drain`'s, with the cadence's state.
  Drain,
  /// `content_holder::note_held_at_borrow`'s, with the catch-up's state.
  Borrow,
}

/// The held frees each [`HeldLine`] last logged: the drain's and the borrow end's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HeldLogged {
  /// The drain line's.
  drain: u64,
  /// The borrow end's.
  borrow: u64,
}

/// What a turn of the encoder did: the bytes it encoded, and whether the cut in flight is wholly encoded after it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Turned {
  /// The bytes spent: encoded, read by a split ([`Encoder::split_at_stop`]), and copied from committed pieces
  /// ([`Turned::copied`]).
  pub(crate) bytes: u64,
  /// Of the bytes spent, those copied from committed pieces into the pages appended to, cut or split from them, encoding
  /// none of them (A-930): what a publication's page costs past what it encodes.
  pub(crate) copied: u64,
  /// Whether the cut in flight is wholly encoded, or none is and nothing is dirty (a publication carries it); or none
  /// is and none is due, the changes waiting for it (A-930's cadence: a publication carries the committed cut again and
  /// owes nothing).
  pub(crate) caught_up: bool,
  /// Whether the turn ran while paused.
  pub(crate) paused: bool,
  /// Of the bytes encoded, those of pages first dirtied while paused: the never-paused changes' cost to the encoder,
  /// which the progress rule assumes it outpaces (main 01a20182, 2026-11-23).
  pub(crate) imposed: u64,
  /// The pages split where a read stopped at its cap ([`Encoder::split_at_stop`]).
  pub(crate) split: u64,
  /// The bytes those reads read and did not keep, read again later.
  pub(crate) discarded: u64,
  /// The heap bytes its reads allocated: their buffer's growth and the entries' own buffers (goal 93, main's ruling of
  /// 2026-11-25: against `bytes`, what re-encoding a page costs beyond the page).
  pub(crate) allocated: u64,
  /// The bytes encoded, by family in [`Family::ALL`]'s order (goal 93, A-923: which family's pages a publication
  /// re-encodes).
  pub(crate) encoded_by_family: [u64; Family::ALL.len()],
}

/// A family's entries over a range of coordinates at the cut, read until their bytes pass a cap into the buffer it is
/// lent (cleared; the encoder's, kept across reads, so a read allocates nothing once it has grown), and where the read
/// stopped short of the range ([`Encoder::turn`]'s `entries`).
pub(crate) type FamilyReader<'a> =
  &'a dyn Fn(Family, (u64, u64), usize, &mut Vec<Entry>) -> Option<u64>;

/// The heap bytes a read into `held` allocated, its buffer's capacity `capacity` before and `grown_to` after: a buffer
/// grown is allocated whole at its new capacity; and each entry's own buffer ([`EntryBytes::Owned`]).
fn read_allocated(held: &[Entry], capacity: usize, grown_to: usize) -> usize {
  let grown = if grown_to == capacity { 0 } else { grown_to };
  grown.saturating_mul(size_of::<Entry>()).saturating_add(
    held.iter().fold(0usize, |sum, (_, _, bytes)| {
      sum.saturating_add(bytes.heap_bytes())
    }),
  )
}

/// Mean bytes of an entry of a committed page piece (its bytes over its count), zero when empty or malformed.
fn committed_entry_bytes(bytes: &[u8]) -> u64 {
  let count = bytes
    .get(1..PAGE_HEAD)
    .and_then(|count| count.try_into().ok())
    .map_or(0, u32::from_le_bytes);
  u64::try_from(bytes.len())
    .unwrap_or(u64::MAX)
    .checked_div(u64::from(count))
    .unwrap_or(0)
}

/// Records `coordinate` in `marked`, returning 1 when newly inserted into a coordinate-tracked page, else 0.
fn mark_coordinate(marked: &mut Marked, coordinate: u64) -> u64 {
  match marked {
    Marked::Whole => 0,
    Marked::At(marks) => u64::from(marks.insert(coordinate)),
  }
}

impl Encoder {
  /// The encoder of a recovered image's `pages` (each family's page and its piece's bytes): its committed cut.
  pub(crate) fn restored(pages: Vec<((Family, Page), Vec<u8>)>) -> Encoder {
    let mut by_family: BTreeMap<Family, Vec<Page>> = BTreeMap::new();
    for ((family, page), _) in &pages {
      by_family.entry(*family).or_default().push(*page);
    }
    let directories = Directories {
      families: by_family
        .into_iter()
        .map(|(family, pages)| (family, Directory::of(pages)))
        .collect(),
    };
    Encoder {
      committed: committed_pages::CommittedPages::from_pages(pages),
      working: directories,
      ..Encoder::default()
    }
  }

  /// Inserts `key` into [`Encoder::dirty`] and adds its committed bytes to [`Encoder::dirty_cost`].
  fn insert_dirty(&mut self, key: (Family, Page)) -> bool {
    if !self.dirty.insert(key) {
      return false;
    }
    self.dirty_cost = self.dirty_cost.saturating_add(self.committed.len_of(&key));
    true
  }

  /// Removes `key` from [`Encoder::dirty`] and subtracts its committed bytes from [`Encoder::dirty_cost`].
  fn remove_dirty(&mut self, key: &(Family, Page)) -> bool {
    if !self.dirty.remove(key) {
      return false;
    }
    self.dirty_cost = self.dirty_cost.saturating_sub(self.committed.len_of(key));
    true
  }

  /// Records a new drain-time held-frees peak, returning `true` only when `held` raised it.
  pub(crate) fn note_held_drain_peak(&mut self, held: u64) -> bool {
    if held <= self.held_drain_peak {
      return false;
    }
    self.held_drain_peak = held;
    true
  }

  /// Records a new borrow-end held-frees peak, returning `true` only when `held` raised it.
  pub(crate) fn note_held_borrow_peak(&mut self, held: u64) -> bool {
    if held <= self.held_borrow_peak {
      return false;
    }
    self.held_borrow_peak = held;
    true
  }

  /// Notes the coordinates of `family`'s entries changed since: the pages they lie in are dirty.
  pub(crate) fn mark(&mut self, family: Family, coordinates: impl IntoIterator<Item = u64>) {
    let mut coordinates = coordinates.into_iter().peekable();
    let paused = self.paused();
    // Read in place: a copy of the directory would be a family's size of work a drain.
    let empty = Directory::default();
    let Encoder {
      committed,
      dirty_marks,
      working,
      dirty,
      dirty_cost,
      dirtied_paused,
      changed,
      ..
    } = self;
    let directory = working.families.get(&family).unwrap_or(&empty);
    while let Some(first) = coordinates.next() {
      let page = directory.page_of(first);
      let key = (family, page);
      let committed_bytes = committed.get(&key);
      let entry = committed_bytes.map_or(0, committed_entry_bytes);
      let marked = dirty_marks
        .entry(key)
        .or_insert_with(|| Marked::At(BTreeSet::new()));
      let mut fresh = mark_coordinate(marked, first);
      while let Some(next) = coordinates.next_if(|coordinate| page.contains(*coordinate)) {
        fresh = fresh.saturating_add(mark_coordinate(marked, next));
      }
      *changed = changed.saturating_add(fresh.saturating_mul(entry));
      if dirty.insert(key) {
        let len = committed_bytes.map_or(0, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        *dirty_cost = dirty_cost.saturating_add(len);
        if paused {
          dirtied_paused.insert(key);
        }
      }
    }
  }

  /// Whether a publication now carries a cut: the one in flight wholly encoded, or none in flight and nothing dirty.
  pub(crate) fn complete(&self) -> bool {
    match &self.cut {
      Some(cut) => cut.remaining.is_empty(),
      None => self.dirty.is_empty(),
    }
  }

  /// Whether a cut may begin: none in flight, a page dirty, and the cut due ([`Encoder::due`]).
  pub(crate) fn can_begin(&self) -> bool {
    self.cut.is_none() && !self.dirty.is_empty() && self.due()
  }

  /// Whether the next cut is due (A-930's cadence; main's ruling (ii) of 2026-11-27): asked for ([`Encoder::ask`]), or
  /// the bytes changed since the last cut have come to what the cut costs, its dirty pages' committed bytes
  /// ([`Encoder::cut_cost`]), the changes counted with the freed bytes the arena holds for the committed cut
  /// ([`Encoder::hold`]). A cut's cost is its dirty pages whole however they are moved, so begun at that pace the cuts'
  /// whole work is about the changes' own bytes, whatever a turn costs, and a cut deferred never holds more memory than
  /// it would cost; until then a publication carries the committed cut again and nothing is owed
  /// ([`Encoder::deferred`]).
  pub(crate) fn due(&self) -> bool {
    self.asked || self.changed.saturating_add(self.held) >= self.cut_cost()
  }

  /// Notes the bytes the content arena holds freed for the committed cut (A-64's deferred frees): the memory a deferred
  /// cut keeps, which its cadence counts with the changes ([`Encoder::due`]).
  pub(crate) fn hold(&mut self, bytes: u64) {
    self.held = bytes;
    self.look_at = self.cut_cost().max(bytes.saturating_mul(2)).max(1);
  }

  /// Whether the arena's held frees, `held` bytes now, call for the sweep's look at once (A-930's cadence; main's 57k
  /// of 2026-11-27 16:55 on 8974631df: a sweep an interval apart let 357,847,040 bytes pile up between its looks): no
  /// cut in flight, whose commit gives them back, and `held` past the look the last drain set (`look_at`). So a
  /// push that frees faster than an interval has its waiting cut looked at, begun where due ([`Encoder::due`]), as
  /// soon as its frees pass its cost, and frees no cut can give back (none of a paged change) ask a look only at each
  /// doubling.
  ///
  /// Its bound: each look sets the next at twice the frees held then or the cut's cost, whichever is more
  /// ([`Encoder::hold`]), so past the cost the held frees ask at most one look a doubling, at most log2(held / cost)
  /// and one looks however long they rise. Its cost at each borrow's close: one gauge, the arena's deferred bytes (a
  /// sum of the count each of its regions keeps, no walk of blocks or pages), against one threshold kept here.
  pub(crate) fn held_past_look(&self, held: u64) -> bool {
    self.cut.is_none() && held > 0 && held >= self.look_at
  }

  /// What the cut in flight has left to encode: each page left its committed piece's bytes, a page's `page_bytes` at
  /// least (a page no cut committed is still encoded, up to a page); none where no cut is in flight. What the
  /// catch-up's wake weighs the held frees against (`content_holder::image_catch_up_slice`).
  pub(crate) fn in_flight_left(&self, page_bytes: u64) -> u64 {
    let Some(cut) = self.cut.as_ref() else {
      return 0;
    };
    if cut.remaining.is_empty() {
      return 0;
    }
    if let Some((cached_pb, cached_left)) = cut.left_cache.get()
      && cached_pb == page_bytes
    {
      return cached_left;
    }
    let left = cut.remaining.iter().fold(0u64, |left, page| {
      #[cfg(test)]
      IN_FLIGHT_LEFT_PROBES.with(|count| count.set(count.get().saturating_add(1)));
      let committed = self.committed.len_of(page);
      left.saturating_add(committed.max(page_bytes))
    });
    cut.left_cache.set(Some((page_bytes, left)));
    left
  }

  /// The cadence's state for a log line: a cut in flight, the pages dirty, the next cut's cost, the bytes changed and
  /// held, and whether it is due.
  pub(crate) fn cadence_reading(&self) -> (bool, usize, u64, u64, u64, bool) {
    (
      self.cut.is_some(),
      self.dirty.len(),
      self.cut_cost(),
      self.changed,
      self.held,
      self.due(),
    )
  }

  /// What the next cut costs: the committed bytes of the pages dirty now (a page no cut has committed costs nothing).
  fn cut_cost(&self) -> u64 {
    self.dirty_cost
  }

  /// Reference recomputation of [`Encoder::cut_cost`] for oracle parity checks.
  #[cfg(test)]
  fn cut_cost_oracle(&self) -> u64 {
    self.dirty.iter().fold(0u64, |cost, page| {
      cost.saturating_add(self.committed.len_of(page))
    })
  }

  /// Reference recomputation of [`Encoder::in_flight_left`] for oracle parity checks.
  #[cfg(test)]
  fn in_flight_left_oracle(&self, page_bytes: u64) -> u64 {
    self.cut.as_ref().map_or(0, |cut| {
      cut.remaining.iter().fold(0u64, |left, page| {
        left.saturating_add(self.committed.len_of(page).max(page_bytes))
      })
    })
  }

  /// Whether pages are dirty and no cut is in flight or due: a publication now carries the committed cut again, and
  /// owes nothing (the changes wait for the cut that is due, asked, or the shard's idle).
  pub(crate) fn deferred(&self) -> bool {
    self.cut.is_none() && !self.dirty.is_empty() && !self.due()
  }

  /// Asks for the next cut whatever its cost: a ticket's wait for its window's publication, or the shard settling idle.
  pub(crate) fn ask(&mut self) {
    self.asked = true;
  }

  /// Begins a cut of the pages dirty now, of `generation` in homes' tickets, where one may ([`Encoder::can_begin`]): the
  /// pages, which the caller freezes in their stores before anything changes. None where none may begin.
  pub(crate) fn begin(&mut self, generation: u64) -> Option<Vec<(Family, Page)>> {
    if !self.can_begin() {
      return None;
    }
    let remaining = core::mem::take(&mut self.dirty);
    self.dirty_cost = 0;
    let pages: Vec<(Family, Page)> = remaining.iter().copied().collect();
    self.asked = false;
    self.changed = 0;
    self.cut = Some(Cut {
      remaining,
      left_cache: core::cell::Cell::new(None),
      marked: core::mem::take(&mut self.dirty_marks),
      generation,
      begun_at: self.turns,
      #[cfg(test)]
      frozen: pages.clone(),
    });
    Some(pages)
  }

  /// Whether a cut is in flight: begun, its publication not yet committed.
  pub(crate) fn cut_is_in_flight(&self) -> bool {
    self.cut.is_some()
  }

  /// Whether the line `line` logs `held` held frees: past `floor` and past twice what it last logged, its mark then
  /// moved to `held`. So a slow climb logs once a doubling. A mark moved by every reading, as the status counter's
  /// most is, never logs a climb of under twice a reading (main's 57k of 2026-11-28: held rose to 4,703,485,952 bytes
  /// about 2 MB a borrow, and the borrow end's line went silent past 1,126,400).
  pub(crate) fn held_log_due(&mut self, line: HeldLine, held: u64, floor: u64) -> bool {
    let mark = match line {
      HeldLine::Drain => &mut self.held_logged.drain,
      HeldLine::Borrow => &mut self.held_logged.borrow,
    };
    let due = held > floor && held > mark.saturating_mul(2);
    if due {
      *mark = held;
    }
    due
  }

  /// Notes a turn at `now_ns` on the host's monotonic clock (`content_holder::image_turn`).
  pub(crate) fn note_turned(&mut self, now_ns: u64) {
    self.turned_ns = now_ns;
  }

  /// When the encoder last turned ([`Encoder::note_turned`]), none before its first.
  pub(crate) fn turned_ns(&self) -> u64 {
    self.turned_ns
  }

  /// The catch-up's state, for the held frees' reading (`content_holder::note_held_at_borrow`): whether a task encodes
  /// on, whether a publication is owed, the turns since the cut in flight began (none without one), and the turns run.
  pub(crate) fn catch_up_reading(&self) -> (bool, bool, Option<u64>, u64) {
    (
      self.catching_up.is_some(),
      self.owed.is_some(),
      self
        .cut
        .as_ref()
        .map(|cut| self.turns.saturating_sub(cut.begun_at)),
      self.turns,
    )
  }

  /// Test support (F2's oracle): the cut in flight's generation and its pages at its moment.
  #[cfg(test)]
  pub(crate) fn cut_in_flight(&self) -> Option<(u64, Vec<(Family, Page)>)> {
    self
      .cut
      .as_ref()
      .map(|cut| (cut.generation, cut.frozen.clone()))
  }

  /// Re-encodes the cut's pages until `limit` bytes are spent (at least one page), each from what the shard held at the
  /// cut (`entries` of a family over a range of coordinates, read through its pre-images, until their bytes pass a cap,
  /// [`Encoder::read_cap`]), one past twice `page` bytes split into the pages it now fills; each page re-encoded noted
  /// in `encoded`, for its store to thaw. A page whose read stopped at the cap ([`Encoder::split_at_stop`]) is split.
  pub(crate) fn turn(
    &mut self,
    (limit, page_bytes): (usize, usize),
    (entries, coordinate_of): (FamilyReader<'_>, EntryCoordinate<'_>),
    encoded: &mut Vec<(Family, Page)>,
  ) -> Turned {
    let paused = self.paused();
    self.turns = self.turns.saturating_add(1);
    let mut spent = 0usize;
    let mut by_family = [0u64; Family::ALL.len()];
    let mut imposed = 0usize;
    let mut split_at_stop = (0u64, 0usize);
    let cap = Self::read_cap(page_bytes);
    // Taken here and put back below, unconditionally: the loop between leaves only by `break` and `continue`.
    let mut held = core::mem::take(&mut self.scratch);
    let mut capped_most = held.capacity();
    let mut allocated = 0usize;
    let mut copied = 0usize;
    let mut read = |held: &mut Vec<Entry>, family: Family, range: (u64, u64), cap: usize| {
      held.clear();
      let capacity = held.capacity();
      let stopped = entries(family, range, cap, held);
      allocated = allocated.saturating_add(read_allocated(held, capacity, held.capacity()));
      stopped
    };
    while spent < limit {
      let Some((family, page)) = self.pop_next_cut_page() else {
        break;
      };
      // Changed only where its committed piece says (A-930): appended to, or cut from, the piece; else re-encoded whole,
      // as any other.
      if let Some(changed) = self.changed_since((family, page))
        && let Some((len, appended)) = self.changed_turn(
          (family, page),
          changed,
          (cap, page_bytes),
          (&mut held, &mut read, coordinate_of),
          encoded,
        )
      {
        spent = spent.saturating_add(len);
        copied = copied.saturating_add(len.saturating_sub(appended));
        tally(&mut by_family, family, appended);
        if self.dirtied_paused.remove(&(family, page)) {
          imposed = imposed.saturating_add(appended);
        }
        continue;
      }
      let stopped = read(&mut held, family, (page.start, page.last()), cap);
      capped_most = capped_most.max(held.capacity());
      if let Some(stop) = stopped.filter(|_| page.halves().is_some()) {
        let (read, kept, encoded_len) =
          self.turn_split((family, page), (&held, stop), (cap, page_bytes), encoded);
        spent = spent.saturating_add(read);
        tally(&mut by_family, family, encoded_len);
        if self.dirtied_paused.remove(&(family, page)) {
          imposed = imposed.saturating_add(kept);
        }
        split_at_stop = (
          split_at_stop.0.saturating_add(1),
          split_at_stop.1.saturating_add(read.saturating_sub(kept)),
        );
        continue;
      }
      // A page of one coordinate is read whole: its entries share their first eight bytes, so it cannot split.
      if stopped.is_some() {
        read(&mut held, family, (page.start, page.last()), usize::MAX);
      }
      let len = self.reencode((family, page), &held, page_bytes, encoded);
      spent = spent.saturating_add(len);
      tally(&mut by_family, family, len);
      if self.dirtied_paused.remove(&(family, page)) {
        imposed = imposed.saturating_add(len);
      }
    }
    // A whole read of a page of one coordinate may have grown the buffer past a capped read's: shrunk back, so what
    // is kept is a capped read's at most.
    held.clear();
    held.shrink_to(capped_most);
    self.scratch = held;
    Turned {
      bytes: u64::try_from(spent).unwrap_or(u64::MAX),
      copied: u64::try_from(copied).unwrap_or(u64::MAX),
      caught_up: self.complete() || self.deferred(),
      paused,
      imposed: u64::try_from(imposed).unwrap_or(u64::MAX),
      split: split_at_stop.0,
      discarded: u64::try_from(split_at_stop.1).unwrap_or(u64::MAX),
      allocated: u64::try_from(allocated).unwrap_or(u64::MAX),
      encoded_by_family: by_family,
    }
  }

  /// Pops the next page from the cut in flight and decrements [`Cut::left_cache`] incrementally when populated.
  fn pop_next_cut_page(&mut self) -> Option<(Family, Page)> {
    let cut = self.cut.as_mut()?;
    let key = cut.remaining.pop_first()?;
    if let Some((cached_pb, cached_left)) = cut.left_cache.get() {
      let weight = self.committed.len_of(&key).max(cached_pb);
      cut
        .left_cache
        .set(Some((cached_pb, cached_left.saturating_sub(weight))));
    }
    Some(key)
  }

  /// Where `page` of `family` changed since the committed cut, measured against its committed piece (A-930): the
  /// piece's last coordinate, the changes' coordinates at or before it (the piece's entries a cut replaces), and the
  /// committed entries' bytes. None where the page is new, recovered, or dirtied whole.
  fn changed_since(&self, key: (Family, Page)) -> Option<Changed> {
    let Marked::At(marks) = self.cut.as_ref()?.marked.get(&key)? else {
      return None;
    };
    let last = *self.committed_last.get(&key)?;
    let committed = self.committed.get(&key)?;
    Some(Changed {
      last,
      within: marks.range(..=last).copied().collect(),
      committed_bytes: committed.len().saturating_sub(PAGE_HEAD),
    })
  }

  /// Re-encodes `page` of `family` from its committed piece where it [`Changed`] (A-930): the entries past the piece's
  /// last coordinate read at the cut, and the piece's entries at the changes' coordinates read afresh there. With none
  /// of those, the read entries appended ([`append_page`]), or past twice the page size the page split with the piece's
  /// entries copied ([`Encoder::split_appended`]); with some, a cut of the piece ([`Encoder::cut_committed`]). The bytes
  /// spent and encoded; none where a read stopped at its cap, or the piece cannot be cut, which the caller then
  /// re-encodes whole.
  fn changed_turn(
    &mut self,
    key: (Family, Page),
    changed: Changed,
    (cap, page_bytes): (usize, usize),
    (held, read, coordinate_of): (
      &mut Vec<Entry>,
      &mut impl FnMut(&mut Vec<Entry>, Family, (u64, u64), usize) -> Option<u64>,
      EntryCoordinate<'_>,
    ),
    encoded: &mut Vec<(Family, Page)>,
  ) -> Option<(usize, usize)> {
    let (family, page) = key;
    held.clear();
    // Past the piece's last coordinate, where the page reaches that far: its last coordinate read again would double it.
    if changed.last < page.last()
      && read(
        held,
        family,
        (changed.last.saturating_add(1), page.last()),
        cap,
      )
      .is_some()
    {
      return None;
    }
    if changed.within.is_empty() {
      if changed.committed_bytes.saturating_add(bytes_of(held)) <= page_bytes.saturating_mul(2) {
        return self.append(key, (changed.last, held), encoded);
      }
      // Past twice the page size it splits: read whole (its committed bytes and what was just read, so bounded),
      // planned, and each page's unchanged entries copied from the committed piece.
      read(held, family, (page.start, page.last()), usize::MAX);
      return self.split_appended(key, held, page_bytes, encoded);
    }
    let mut at_changes = Vec::new();
    let mut one = Vec::new();
    for coordinate in &changed.within {
      if read(&mut one, family, (*coordinate, *coordinate), cap).is_some() {
        return None;
      }
      at_changes.append(&mut one);
    }
    self.cut_committed(
      key,
      (&changed, &at_changes, held),
      (page_bytes, coordinate_of),
      encoded,
    )
  }

  /// Cuts `page` of `family`'s committed piece (A-930's other half: a window let go is a cut of its piece): its entries
  /// at the changes' coordinates (`changed.within`) taken out and the cut's entries there (`at_changes`) put in their
  /// place, the entries past its last coordinate (`appended`) after; the unchanged runs copied from the piece, only
  /// what was read encoded. So the bytes are a whole encoding's of the page at the cut. None where an entry of the piece
  /// names no coordinate in the page, in order, ending at its last ([`EntryCoordinate`]), or the page would pass twice
  /// the page size (it splits, re-encoded whole).
  fn cut_committed(
    &mut self,
    key: (Family, Page),
    (changed, at_changes, appended): (&Changed, &[Entry], &[Entry]),
    (page_bytes, coordinate_of): (usize, EntryCoordinate<'_>),
    encoded: &mut Vec<(Family, Page)>,
  ) -> Option<(usize, usize)> {
    let (family, page) = key;
    let bytes = self.committed.get(&key)?;
    let piece = CommittedPiece {
      bytes,
      ends: entry_ends(bytes)?,
    };
    let coordinates = piece.coordinates((family, page), coordinate_of)?;
    if coordinates.last() != Some(&changed.last) {
      return None;
    }
    let mut cut = PieceCut::new(&piece);
    let mut fresh = at_changes.iter().peekable();
    for (at, coordinate) in coordinates.iter().enumerate() {
      while let Some(entry) = fresh.next_if(|(fresh_at, _, _)| fresh_at < coordinate) {
        cut.put(core::slice::from_ref(entry));
      }
      if changed.within.binary_search(coordinate).is_ok() {
        cut.skip();
      } else {
        cut.keep(at, *coordinate);
      }
    }
    for entry in fresh {
      cut.put(core::slice::from_ref(entry));
    }
    cut.put(appended);
    let (bytes, count, last) = cut.finish()?;
    if bytes.len().saturating_sub(PAGE_HEAD) > page_bytes.saturating_mul(2) {
      return None;
    }
    let encoded_len = bytes_of(at_changes).saturating_add(bytes_of(appended));
    count_encoded(encoded_len);
    let spent = bytes.len();
    encoded.push(key);
    if count == 0 {
      self.pending.insert(key, None);
      self.pending_last.remove(&key);
    } else {
      self.pending.insert(key, Some(bytes));
      match last {
        Some(last) => self.pending_last.insert(key, last),
        None => self.pending_last.remove(&key),
      };
    }
    Some((spent, encoded_len))
  }

  /// Appends `held`, the entries of `page` of `family` past its committed piece's last coordinate `last`, to that piece
  /// ([`append_page`]): the page re-encoded, noted in `encoded`. The bytes it spent (the piece copied and the entries
  /// encoded) and the bytes it encoded; none where the committed piece is none.
  fn append(
    &mut self,
    key: (Family, Page),
    (last, held): (u64, &[Entry]),
    encoded: &mut Vec<(Family, Page)>,
  ) -> Option<(usize, usize)> {
    let bytes = append_page(self.committed.get(&key)?, held)?;
    let len = bytes.len();
    self.pending.insert(key, Some(bytes));
    self.pending_last.insert(
      key,
      held.last().map_or(last, |(coordinate, _, _)| *coordinate),
    );
    encoded.push(key);
    Some((len, bytes_of(held)))
  }

  /// Notes `held`'s entries encoded as the piece of `page` of `family` since the last committed cut: its last
  /// coordinate, or none for a page of no entry.
  fn note_last(&mut self, key: (Family, Page), held: Option<&[Entry]>) {
    match held.and_then(|held| held.last()) {
      Some((coordinate, _, _)) => {
        self.pending_last.insert(key, *coordinate);
      }
      None => {
        self.pending_last.remove(&key);
      }
    }
  }

  /// Splits `page` of `family`, changed only past its committed piece's last coordinate and now past twice `page_bytes`,
  /// from `held`, its entries read whole: planned as [`Encoder::reencode`] plans it, each planned page's entries of the
  /// committed piece copied from it and only the rest encoded ([`CommittedPiece::piece_of`]), so a push that fills the
  /// tail page splits it without encoding its committed entries again. The bytes it spent and those it encoded; none
  /// where `held` is not led by the committed piece's entries, which the caller then re-encodes whole.
  fn split_appended(
    &mut self,
    key: (Family, Page),
    held: &[Entry],
    page_bytes: usize,
    encoded: &mut Vec<(Family, Page)>,
  ) -> Option<(usize, usize)> {
    let (family, page) = key;
    let bytes = self.committed.get(&key)?;
    let committed = CommittedPiece {
      bytes,
      ends: entry_ends(bytes)?,
    };
    if !committed.leads(held) {
      return None;
    }
    let planned = plan(held, page, page_bytes);
    let mut pieces = Vec::with_capacity(planned.len());
    for (into, range) in &planned {
      let piece = match range.is_empty() {
        true => None,
        false => Some(committed.piece_of(held, range.clone())?),
      };
      pieces.push((
        *into,
        piece,
        held.get(range.clone()).filter(|held| !held.is_empty()),
      ));
    }
    encoded.push(key);
    self.pending.insert(key, None);
    self.pending_last.remove(&key);
    let (mut spent, mut encoded_len) = (0usize, 0usize);
    for (into, piece, entries) in pieces {
      let bytes = piece.map(|(bytes, encoded)| {
        spent = spent.saturating_add(bytes.len());
        encoded_len = encoded_len.saturating_add(encoded);
        bytes
      });
      self.pending.insert((family, into), bytes);
      self.note_last((family, into), entries);
    }
    let pages: Vec<Page> = planned.iter().map(|(into, _)| *into).collect();
    self
      .working
      .families
      .entry(family)
      .or_default()
      .replace(page, pages.iter().copied());
    // A change since the cut marked the page for the next cut; split, its pages are marked whole in its place.
    if pages != [page] && self.remove_dirty(&key) {
      self.dirty_marks.remove(&key);
      self.dirty_whole(family, &pages);
    }
    Some((spent, encoded_len))
  }

  /// A turn's split of `page` of `family`, whose read (`held`) stopped at `stop` past its cap ([`Encoder::split_at_stop`]):
  /// the bytes the read spent (a cap's at least, kept or passed over), those it kept, and the bytes it encoded.
  fn turn_split(
    &mut self,
    (family, page): (Family, Page),
    (held, stop): (&[Entry], u64),
    (cap, page_bytes): (usize, usize),
    encoded: &mut Vec<(Family, Page)>,
  ) -> (usize, usize, usize) {
    let read = bytes_of(held).max(cap);
    let (kept, encoded_len) = self.split_at_stop((family, page), (held, stop), page_bytes, encoded);
    (read, kept, encoded_len)
  }

  /// Re-encodes `page` of `family` from its entries `held`, read whole: one past twice `page_bytes` split into the pages
  /// it now fills, its own piece removed and theirs put, a change since the cut marked on its halves in its place; the
  /// page noted in `encoded`. The bytes encoded.
  fn reencode(
    &mut self,
    (family, page): (Family, Page),
    held: &[Entry],
    page_bytes: usize,
    encoded: &mut Vec<(Family, Page)>,
  ) -> usize {
    encoded.push((family, page));
    let planned = if bytes_of(held) > page_bytes.saturating_mul(2) {
      // Its own piece removed, its halves put.
      self.pending.insert((family, page), None);
      self.pending_last.remove(&(family, page));
      plan(held, page, page_bytes)
    } else {
      vec![(page, 0..held.len())]
    };
    let mut spent = 0usize;
    for (into, range) in &planned {
      let entries = held.get(range.clone()).filter(|held| !held.is_empty());
      let bytes = entries.map(encode_page);
      spent = spent.saturating_add(bytes.as_ref().map_or(0, Vec::len));
      self.pending.insert((family, *into), bytes);
      self.note_last((family, *into), entries);
    }
    let split: Vec<Page> = planned
      .iter()
      .map(|(page, _)| *page)
      .filter(|into| *into != page)
      .collect();
    self
      .working
      .families
      .entry(family)
      .or_default()
      .replace(page, planned.into_iter().map(|(page, _)| page));
    // A change since the cut marked the page for the next cut; split, its halves are marked whole in its place.
    if !split.is_empty() && self.remove_dirty(&(family, page)) {
      self.dirty_marks.remove(&(family, page));
      self.dirty_whole(family, &split);
    }
    spent
  }

  /// Marks `pages` of `family` dirty whole: each re-encoded whole in the next cut, never appended.
  fn dirty_whole(&mut self, family: Family, pages: &[Page]) {
    for page in pages {
      let _ = self.insert_dirty((family, *page));
      self.dirty_marks.insert((family, *page), Marked::Whole);
    }
  }

  /// The capacity, in entries, of the buffer the encoder keeps for its reads ([`Encoder::scratch`]).
  #[cfg(test)]
  fn scratch_capacity(&self) -> usize {
    self.scratch.capacity()
  }

  /// The most bytes a turn reads of one page: twice the page size, the most a page holds before it splits
  /// ([`Encoder::turn`]). Derived: a page a gap left (a family's first, its directory empty) covers every coordinate the
  /// gap holds, so it can hold the family's every entry; read whole, one turn's work would be the family's.
  fn read_cap(page_bytes: usize) -> usize {
    page_bytes.saturating_mul(2)
  }

  /// Splits `page` of `family`, whose read (`held`, its entries in coordinate order up to the cap) stopped short of its
  /// end at coordinate `stop` (A-870 F2; main 01a20182's ruling of 2026-11-23 15:47): the read is planned over the page
  /// as a whole page's would be ([`plan`]); each planned page that ends before `stop` holds all its entries, so it is
  /// encoded now and noted in `encoded`; the rest go back to the cut, frozen still, read afresh in a later turn. Where
  /// the plan is the page whole (the read kept little: what it visited the cut lacks), its halves are planned instead,
  /// so the page shrinks toward `stop` until a half ends before it. Pages
  /// stay aligned halves, never cut at the read's stop: a page piece's key names its depth and start (the image's format)
  /// and a recovered directory is rebuilt from those keys, so an unaligned page would need a new format; and piece 1's
  /// bound on a family's pages (at most twice its bytes over the page size) rests on halving by bytes. The bytes read
  /// and kept, and the bytes of the pages it encoded: what was visited and not kept is read again, at most the read's cap and an entry (a turn splits once at
  /// most, its read spending the turn's slice): the planned page holding `stop` where the plan split, the whole visit
  /// where it halved.
  fn split_at_stop(
    &mut self,
    (family, page): (Family, Page),
    (held, stop): (&[Entry], u64),
    page_bytes: usize,
    encoded: &mut Vec<(Family, Page)>,
  ) -> (usize, usize) {
    let mut planned = plan(held, page, page_bytes);
    if let (true, Some((first, second))) = (planned.len() < 2, page.halves()) {
      let split = held.partition_point(|(coordinate, _, _)| *coordinate < second.start);
      planned = vec![(first, 0..split), (second, split..held.len())];
    }
    // Its own piece removed, the pages it now is put as they are encoded.
    self.pending.insert((family, page), None);
    self.pending_last.remove(&(family, page));
    let mut kept = 0usize;
    let mut encoded_len = 0usize;
    let mut back = 0u64;
    for (into, range) in &planned {
      if into.last() < stop {
        let entries = held.get(range.clone()).filter(|held| !held.is_empty());
        kept = kept.saturating_add(entries.map_or(0, bytes_of));
        let bytes = entries.map(encode_page);
        encoded_len = encoded_len.saturating_add(bytes.as_ref().map_or(0, Vec::len));
        self.pending.insert((family, *into), bytes);
        self.note_last((family, *into), entries);
        encoded.push((family, *into));
      } else if self.push_cut_page((family, *into)) {
        back = back.saturating_add(1);
      }
    }
    let pages: Vec<Page> = planned.iter().map(|(into, _)| *into).collect();
    self
      .working
      .families
      .entry(family)
      .or_default()
      .replace(page, pages.iter().copied());
    // A change since the cut marked the page for the next cut, or first dirtied it in a pause: its pages take its place,
    // whole.
    if self.remove_dirty(&(family, page)) {
      self.dirty_marks.remove(&(family, page));
      self.dirty_whole(family, &pages);
    }
    // Each page put back is one more to encode, at most two turns' (the owed bound's rate, `Encoder::skipped`).
    if let Some((_, bound)) = self.owed.as_mut() {
      *bound = bound.saturating_add(back.saturating_mul(2));
    }
    (kept, encoded_len)
  }

  /// Inserts `key` into the cut in flight and increments [`Cut::left_cache`] when populated. Returns `true` while a cut
  /// is in flight (matching `split_at_stop`'s owed-bound accounting).
  fn push_cut_page(&mut self, key: (Family, Page)) -> bool {
    let Some(cut) = self.cut.as_mut() else {
      return false;
    };
    if cut.remaining.insert(key)
      && let Some((cached_pb, cached_left)) = cut.left_cache.get()
    {
      let weight = self.committed.len_of(&key).max(cached_pb);
      cut
        .left_cache
        .set(Some((cached_pb, cached_left.saturating_add(weight))));
    }
    true
  }

  /// Applies one pending page update into [`Encoder::committed`] and keeps [`Encoder::dirty_cost`] exact if the page is
  /// also marked dirty for the next cut.
  fn apply_committed_page(&mut self, page: (Family, Page), bytes: Option<Vec<u8>>) {
    let (old_len, new_len) = match bytes {
      Some(bytes) => {
        let new_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let old_len = self
          .committed
          .insert(page, bytes)
          .map_or(0, |old| u64::try_from(old.len()).unwrap_or(u64::MAX));
        (old_len, new_len)
      }
      None => {
        let old_len = self
          .committed
          .remove(&page)
          .map_or(0, |old| u64::try_from(old.len()).unwrap_or(u64::MAX));
        (old_len, 0)
      }
    };
    if self.dirty.contains(&page) {
      self.dirty_cost = self
        .dirty_cost
        .saturating_sub(old_len)
        .saturating_add(new_len);
    }
  }

  /// The pages a publication carries, where the cut is wholly encoded ([`Encoder::complete`]): each page re-encoded
  /// since the last committed cut, its bytes or none to remove its piece. None while a page of the cut is not: the
  /// publication carries no page then.
  pub(crate) fn cut(&self) -> Option<impl Iterator<Item = (FamilyPage, Option<&[u8]>)> + '_> {
    self.complete().then(|| {
      self
        .pending
        .iter()
        .map(|(page, bytes)| (*page, bytes.as_deref()))
    })
  }

  /// Every page a checkpoint carries with its bytes: the cut's, where it is wholly encoded (the committed cut with the
  /// re-encoded pages over it), else the committed cut alone; and whether it carries the cut.
  pub(crate) fn whole(&self) -> (Vec<(FamilyPage, &[u8])>, bool) {
    if !self.complete() {
      let pages = self
        .committed
        .iter()
        .map(|(page, bytes)| (*page, bytes))
        .collect();
      return (pages, false);
    }
    let mut pages: BTreeMap<(Family, Page), &[u8]> = self
      .committed
      .iter()
      .map(|(page, bytes)| (*page, bytes))
      .collect();
    for (page, bytes) in &self.pending {
      match bytes {
        Some(bytes) => {
          pages.insert(*page, bytes.as_slice());
        }
        None => {
          pages.remove(page);
        }
      }
    }
    (pages.into_iter().collect(), true)
  }

  /// A publication committed: where it carried the encoder's cut (`carried`), the re-encoded pages are the committed
  /// cut now and nothing is owed; else nothing changes. The carried cut's generation in homes' tickets, none where none
  /// was in flight (nothing dirty: the image is the shard's now).
  pub(crate) fn committed(&mut self, carried: bool) -> Option<u64> {
    if !carried {
      return None;
    }
    let generation = self.cut.take().map(|cut| cut.generation);
    let mut lasts = core::mem::take(&mut self.pending_last);
    for (page, bytes) in core::mem::take(&mut self.pending) {
      self.apply_committed_page(page, bytes);
      match lasts.remove(&page) {
        Some(last) => {
          self.committed_last.insert(page, last);
        }
        None => {
          self.committed_last.remove(&page);
        }
      }
    }
    self.owed = None;
    self.held_paused = false;
    self.dirtied_paused.clear();
    for waker in core::mem::take(&mut self.waiting) {
      waker.wake();
    }
    generation
  }

  /// A publication carried no cut, or one with a cut begun after it: owed from this turn, within a bound of turns
  /// derived from the cut's pages left (each is at most twice the page size and a turn encodes at least the page size,
  /// so twice the pages and one more; F2: a turn encodes at least one, so the cut ends within them). The turns it has
  /// been owed, none where it was not.
  pub(crate) fn skipped(&mut self) -> u64 {
    let left = self
      .cut
      .as_ref()
      .map_or(self.dirty.len(), |cut| cut.remaining.len());
    let dirty = u64::try_from(left).unwrap_or(u64::MAX);
    let turns = self.turns;
    let (since, _) = *self
      .owed
      .get_or_insert((turns, dirty.saturating_mul(2).saturating_add(1)));
    turns.saturating_sub(since)
  }

  /// Whether the elective changes pause (main's progress rule): a publication owed past its bound of turns, or the frees
  /// held for the cut in flight past what a borrow's slice could end it at ([`Encoder::pause_for_held`]). The turns'
  /// lag alone never paused a cut no turn ran (main's 57k of 2026-11-28, run 1).
  pub(crate) fn paused(&self) -> bool {
    self.held_paused
      || self
        .owed
        .is_some_and(|(since, bound)| self.turns.saturating_sub(since) > bound)
  }

  /// Pauses the elective changes until the cut in flight commits ([`Encoder::committed`] releases it and wakes the
  /// tasks waiting): a borrow's slice encoded it and its publication was refused (`content_holder::borrow_closed`).
  pub(crate) fn pause_for_held(&mut self) {
    self.held_paused = true;
  }

  /// Notes a task to wake once the pause ends ([`Encoder::waiting`]).
  pub(crate) fn wait(&mut self, waker: &core::task::Waker) {
    if !self.waiting.iter().any(|waiting| waiting.will_wake(waker)) {
      self.waiting.push(waker.clone());
    }
  }

  /// Whether a publication is owed.
  pub(crate) fn owed(&self) -> bool {
    self.owed.is_some()
  }

  /// Test support (A-870 piece 2's oracle): the turns run, the pages left to encode (the cut's and the next's), and the
  /// owed publication's start and bound.
  #[cfg(test)]
  pub(crate) fn progress(&self) -> (u64, usize, Option<(u64, u64)>) {
    let cut = self.cut.as_ref().map_or(0, |cut| cut.remaining.len());
    (self.turns, self.dirty.len().saturating_add(cut), self.owed)
  }

  /// Test support: active ownership token of the live `image_catch_up` task, if any.
  #[cfg(test)]
  pub(crate) fn catch_up_token(&self) -> Option<u64> {
    self.catching_up
  }

  /// Notes a task encoding on where none is, returning its unique ownership token (`None` if one is already running).
  pub(crate) fn start_catching_up(&mut self) -> Option<u64> {
    if self.catching_up.is_some() {
      return None;
    }
    let token = self.catch_up_next;
    self.catch_up_next = token.wrapping_add(1);
    self.catching_up = Some(token);
    Some(token)
  }

  /// Notes the catching-up task owning `token` ended; ignores stale tokens so an old task can never clear a successor.
  pub(crate) fn stop_catching_up(&mut self, token: u64) -> bool {
    if self.catching_up != Some(token) {
      return false;
    }
    self.catching_up = None;
    true
  }

  /// Whether a publication is owed (or an unowed cut was left in flight by a refused publication) and no task is
  /// encoding on to make it, which the shard's sweep begins again (`content_holder::image_retry_owed`).
  pub(crate) fn owed_unattended(&self) -> bool {
    (self.owed.is_some() || self.cut.is_some()) && self.catching_up.is_none()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The coordinate of an entry [`entry`] made: its key's bytes 1 to 8.
  fn entry_coordinate(
    _: Family,
    key: &[u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES],
    _: &[u8],
  ) -> Option<u64> {
    key.get(1..9)?.try_into().ok().map(u64::from_be_bytes)
  }

  /// An entry at `coordinate` of `len` bytes.
  fn entry(coordinate: u64, len: usize) -> Entry {
    let mut key = [0u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES];
    key[1..9].copy_from_slice(&coordinate.to_be_bytes());
    (coordinate, key, EntryBytes::owned(vec![7u8; len]))
  }

  /// The plan's own half of `pages_cover_their_coordinates_and_hold_at_most_the_page_size`, in round `round`: the
  /// `planned` pages apart and in order from coordinate 0, the one ending the space the last; each page's bytes of
  /// `entries` within `limit`, or the page the deepest or of one coordinate; every entry it holds inside it.
  fn assert_the_plan_covers_in_order(
    round: u64,
    entries: &[Entry],
    planned: &[(Page, core::ops::Range<usize>)],
    limit: usize,
  ) {
    let mut expect_start = 0u64;
    for (at, (page, range)) in planned.iter().enumerate() {
      assert_eq!(
        page.start, expect_start,
        "round {round}: pages apart and in order"
      );
      let held = &entries[range.clone()];
      assert!(
        bytes_of(held) <= limit
          || page.depth == DEEPEST
          || held.len() <= 1
          || held.iter().all(|(c, _, _)| *c == held[0].0),
        "round {round}: page {at} past the page size"
      );
      assert!(
        held
          .iter()
          .all(|(coordinate, _, _)| page.contains(*coordinate))
      );
      expect_start = page.last().wrapping_add(1);
      if page.last() == u64::MAX {
        assert_eq!(
          at,
          planned.len() - 1,
          "round {round}: the last page ends the space"
        );
      }
    }
  }

  /// A-870 piece 1. Do: plan pages over generated entries (counts, coordinates spread or crowded, entry sizes), at a
  /// page size; then find each entry's page in the directory of the plan. Expect: the pages a cover of every coordinate,
  /// apart, in order; each page's bytes within the page size or a page of one coordinate; every entry in exactly the
  /// page its coordinate lies in; a gap of no page found a page of its own apart from the plan's.
  #[test]
  fn pages_cover_their_coordinates_and_hold_at_most_the_page_size() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
      state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
      state
    };
    for round in 0..200u64 {
      let count = usize::try_from(next() % 400).unwrap();
      let crowded = round % 3 == 0;
      let mut entries: Vec<Entry> = (0..count)
        .map(|_| {
          let coordinate = if crowded { next() % 64 } else { next() };
          entry(coordinate, usize::try_from(next() % 90).unwrap())
        })
        .collect();
      entries.sort_by_key(|(coordinate, _, _)| *coordinate);
      let limit = 200 + usize::try_from(next() % 2000).unwrap();
      let planned = plan(&entries, Page::WHOLE, limit);
      assert_the_plan_covers_in_order(round, &entries, &planned, limit);
      let directory = Directory::of(planned.iter().map(|(page, _)| *page));
      for (page, range) in &planned {
        for (coordinate, _, _) in &entries[range.clone()] {
          assert_eq!(directory.page_of(*coordinate), *page);
        }
      }
      // A directory of only the plan's non-empty pages (as a recovered image names them) finds a gap's page apart.
      let published = Directory::of(
        planned
          .iter()
          .filter(|(_, range)| !range.is_empty())
          .map(|(page, _)| *page),
      );
      let probe = next();
      let found = published.page_of(probe);
      assert!(found.contains(probe));
      for page in published.pages() {
        assert!(page == found || page.last() < found.start || page.start > found.last());
      }
    }
  }

  /// A-870 piece 1. Do: encode a page of generated entries and decode it; decode cut and corrupted bytes. Expect: the
  /// entries back in order; every cut, a count past the bytes, and another version refused, none panicking.
  #[test]
  fn a_page_piece_reads_back_its_entries_and_refuses_what_no_page_wrote() {
    let entries: Vec<Entry> = (0..50)
      .map(|at| entry(at, usize::try_from(at % 7).unwrap()))
      .collect();
    let bytes = encode_page(&entries);
    let back = decode_page(&bytes).unwrap();
    assert_eq!(
      back,
      entries
        .iter()
        .map(|(_, key, bytes)| (*key, bytes.to_vec()))
        .collect::<Vec<_>>()
    );
    for cut in 0..bytes.len() {
      assert!(decode_page(&bytes[..cut]).is_none(), "cut at {cut}");
    }
    let mut counted = bytes.clone();
    counted[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(decode_page(&counted).is_none());
    let mut versioned = bytes;
    versioned[0] = PAGE_VERSION.wrapping_add(1);
    assert!(decode_page(&versioned).is_none());
  }

  /// Puts `count` distinct one-window objects in the shard's content store, landed and kept: the windows a push leaves
  /// before its let-goes.
  fn put_landed(
    state: &mut crate::state::ShardState,
    (from, count): (usize, usize),
  ) -> Vec<slates_vcs::ContentId> {
    let window = state.store.content.chunk_bytes();
    state.vcs_stores.content_made(window).unwrap();
    let texts: Vec<Vec<u8>> = (from..from + count)
      .map(|at| format!("a text kept until its push lets it go, number {at}\n").into_bytes())
      .collect();
    let need: u64 = texts.iter().map(|text| text.len() as u64).sum();
    crate::vcs_store::within_budget(state, need, |stores| {
      let content = stores.content_mut().unwrap();
      texts
        .iter()
        .map(|text| {
          let id = content.put_object(text).unwrap();
          assert!(content.mark_landed(&id));
          id
        })
        .collect()
    })
  }

  /// Goal 93, A-930's other half (main's ruling of 2026-11-25 on the 57k churn: the windows family was 21,192,055 of a
  /// push's 74,340,245 image bytes): a window let go is a cut of its committed piece. Do: on a shard whose pages are
  /// small ([`crate::content_holder::TEST_PAGE_BYTES`]), keep [`KEPT`] landed windows and publish a checkpoint; let
  /// [`LET_GO`] of them go one at a time, each followed by a publication; read the windows family's encoded bytes
  /// ([`crate::content_holder::IMAGE_FAMILY_ENCODED_BYTES`]) and its bytes in the image. Expect the windows family's
  /// bytes encoded at most a page over all the publications (its pages cut, its kept entries copied), its bytes in the
  /// image fallen (the let-goes took entries out), and the oracle: the image the shard's entries, each piece a whole
  /// encoding's bytes. Red before: each let-go's publication re-encoded the page it lay in.
  #[test]
  fn a_windows_let_go_cuts_its_committed_piece_not_re_encodes_its_page() {
    const PAGE: usize = 4096;
    /// Shape: the windows kept, enough for several pages.
    const KEPT: usize = 300;
    /// Shape: the windows let go one publication each, spread over the kept ones.
    const LET_GO: usize = 60;
    let (encoded, (before, after)) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let counted = |state: &crate::state::ShardState| {
        let name = crate::content_holder::IMAGE_FAMILY_ENCODED_BYTES[Family::Windows.index()];
        state.refusals.get(name).copied().unwrap_or(0)
      };
      let ids = put_landed(state, (0, KEPT));
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      let (image, carried) = crate::content_holder::held_image_paged(state);
      crate::content_holder::held_committed(state, crate::content_holder::whole_of(&image), true);
      crate::content_holder::image_committed(state, carried);
      let encoded_before = counted(state);
      let work = image_work(state);
      let before = family_bytes(&crate::content_holder::held_image(state), Family::Windows);
      for id in ids.iter().step_by(KEPT / LET_GO) {
        crate::vcs_store::within_budget(state, 0, |stores| {
          stores
            .content_mut()
            .unwrap()
            .let_go_landed(id, None)
            .unwrap();
        });
        publish_up(state);
      }
      let image = crate::content_holder::held_image(state);
      assert_eq!(
        crate::content_holder::paged_entries_of(&image),
        crate::content_holder::paged_entries_now(state),
        "the image holds the shard's entries"
      );
      for piece in image
        .iter()
        .filter(|piece| crate::content_holder::page_family(&piece.key).is_some())
      {
        let entries: Vec<Entry> = decode_page(&piece.bytes)
          .unwrap()
          .into_iter()
          .map(|(key, bytes)| (0, key, EntryBytes::owned(bytes)))
          .collect();
        assert_eq!(
          encode_page(&entries),
          piece.bytes,
          "a page piece as a whole encoding makes it"
        );
      }
      let after = family_bytes(&image, Family::Windows);
      print_image_work("windows", state, work);
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (
        counted(state).saturating_sub(encoded_before),
        (before, after),
      )
    });
    println!(
      "windows: {encoded} bytes encoded over {LET_GO} let-goes and publications, the family {before} bytes then {after}, \
       a page of {PAGE}"
    );
    assert!(
      before > 0 && after < before,
      "windows kept, then let go: {before} then {after}"
    );
    assert!(
      encoded <= u64::try_from(PAGE).unwrap(),
      "{LET_GO} let-goes encoded {encoded} windows bytes, past a page"
    );
  }

  /// [`a_cut_nobody_waits_on_begins_once_its_changes_come_to_its_cost`]'s flow on a shard: objects let go and a cut of
  /// them begun, then [`CADENCE_APPENDS`] landed records noted (paged changes that free nothing), each followed by a
  /// catch-up turn and no publication, the next cut asked at each commit where `ask_each` (as every commit began one
  /// before A-930's cadence), then the shard settled idle (`content_holder::image_retry_owed`). The cuts begun and the
  /// bytes they copied and encoded after the checkpoint, and whether the committed image is then the shard's entries.
  fn cadenced(ask_each: bool) -> (u64, u64, bool) {
    crate::daemon::audit_on_shard(move |state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(CADENCE_PAGE));
      let counted = |state: &crate::state::ShardState| {
        let of = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          of(crate::content_holder::IMAGE_CUTS),
          of(crate::content_holder::IMAGE_COPIED_BYTES)
            + of(crate::content_holder::IMAGE_ENCODED_BYTES),
        )
      };
      let caught_up_owed = |state: &mut crate::state::ShardState| {
        while state.image_encoder.owed() {
          let _ = crate::content_holder::image_catch_up_step(state);
        }
      };
      let _ = let_go_and_note(state, (0, ENTRIES / 10));
      let before = counted(state);
      // One publication begins a cut of them all, then the let-goes arrive while the catch-up encodes, a turn after
      // each, as a push lets go while its cuts are encoded: each cut's commit begins the next (the catch-up's chain),
      // asked at every commit where `ask_each`, as every commit began one before A-930's cadence.
      crate::verbs::publish_shard(state).unwrap();
      for at in 0..CADENCE_APPENDS {
        // A paged change that frees nothing (a landed record noted): this flow weighs change bytes against a cut's
        // cost; frees held for a cut are the held tests'
        // (`a_deferred_cut_holds_no_more_freed_bytes_than_it_would_cost`).
        let record = slates_vcs::ContentId::of(
          format!("a landed record noted in the chain, number {at}").as_bytes(),
        );
        crate::vcs_store::homes::note_landed(
          record,
          crate::vcs_store::homes::Landed::Pack(crate::vcs_store::homes::LandedAt {
            pack: record,
            len: 1 << 20,
            offset: at,
          }),
        );
        if ask_each {
          state.image_encoder.ask();
        }
        if state.image_encoder.owed() {
          let _ = crate::content_holder::image_catch_up_step(state);
        }
      }
      settled_idle(state);
      caught_up_owed(state);
      let committed = crate::verbs::committed_held(state)
        .map(|held| crate::content_holder::paged_entries_of(&held));
      let caught_up = committed == Some(crate::content_holder::paged_entries_now(state));
      let after = counted(state);
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (after.0 - before.0, after.1 - before.1, caught_up)
    })
  }

  /// The shard's sweep pass while it is busy, the arena having allocated since the last pass's give-back
  /// (`content_holder::image_retry_owed`, which then begins a cut only where it is due).
  fn busy_pass(state: &mut crate::state::ShardState) {
    state.purge_seen_allocations = state.store.content.arena().allocations().wrapping_sub(1);
    let _ = crate::content_holder::image_retry_owed(state);
  }

  /// The shard's sweep pass once it has settled idle, nothing allocated since the last pass's give-back
  /// (`content_holder::image_retry_owed`, which then asks for the cut waiting).
  fn settled_idle(state: &mut crate::state::ShardState) {
    state.purge_seen_allocations = state.store.content.arena().allocations();
    let _ = crate::content_holder::image_retry_owed(state);
  }

  /// Shape: the page [`cadenced`] pins.
  const CADENCE_PAGE: usize = 4096;
  /// Shape: the let-goes [`cadenced`] makes, a catch-up turn after each.
  const CADENCE_APPENDS: u64 = 300;

  /// Goal 93, A-930's cadence (main's rulings (ii) and (a) of 2026-11-27; the 57k at 894a1e111: 3,291 cuts copied
  /// 697,376,174 bytes, the catch-up's chain beginning a cut at each commit). Do: run [`cadenced`]'s let-goes, each
  /// followed by a catch-up turn and no publication, once with the next cut asked at every commit (as every commit
  /// began one before) and once as the cadence gates the chain, then the shard settled idle. Expect, with the cadence,
  /// at most a tenth of the cuts and at most half the bytes copied and encoded, and once idle the committed image the
  /// shard's entries both ways. Red before: the two the same, a cut at each commit.
  #[test]
  fn a_cut_nobody_waits_on_begins_once_its_changes_come_to_its_cost() {
    let each = cadenced(true);
    let paced = cadenced(false);
    println!(
      "a cut asked at each commit: {} cuts, {} bytes copied and encoded; the cadence: {} cuts, {} bytes ({} \
       let-goes, a turn after each, a page of {CADENCE_PAGE})",
      each.0, each.1, paced.0, paced.1, CADENCE_APPENDS
    );
    assert!(
      each.2 && paced.2,
      "once idle, the committed image is the shard's entries"
    );
    assert!(
      paced.0 * 10 <= each.0,
      "{} cuts with the cadence against {} a cut each publication",
      paced.0,
      each.0
    );
    assert!(
      paced.1 * 2 <= each.1,
      "{} bytes copied and encoded with the cadence against {}",
      paced.1,
      each.1
    );
  }

  /// What [`held_flow`] read: each publication's arena deferred bytes, next cut's cost and whether a cut was deferred;
  /// the cuts begun before idle, the publications deferred, the held-bytes peak and the granule; and whether, once
  /// idle, the committed image is the shard's entries.
  type HeldFlow = (Vec<(u64, u64, bool)>, (u64, u64, u64, u64), bool);

  /// [`a_deferred_cut_holds_no_more_freed_bytes_than_it_would_cost`]'s flow on a shard, its page pinned at
  /// [`HELD_PAGE_GRANULES`] of the arena's granule: [`HELD_OBJECTS`] objects of a granule each (a chunk each, never a
  /// slab's slot), then [`HELD_FILL`] small ones after them, so the large ones' entries share a page, all published and
  /// caught up, so the committed image names their blocks; then each large object let go with nothing published, as a
  /// let-go-heavy push with no ticket waiting lets go, and the shard's sweep pass run as a busy shard's
  /// ([`busy_pass`]), with the catch-up it owes. After each pass and its catch-up: the arena's deferred bytes, the next
  /// cut's cost, and whether a cut is waiting. Then the cuts begun before idle, the passes that left a cut waiting, the
  /// held-bytes peak gauge, the granule, and whether once idle the committed image is the shard's entries.
  fn held_flow() -> HeldFlow {
    crate::daemon::audit_on_shard(move |state| {
      let granule = state.store.content.arena().granule();
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(granule * HELD_PAGE_GRANULES));
      let of = |state: &crate::state::ShardState, name: &str| {
        state.refusals.get(name).copied().unwrap_or(0)
      };
      let caught_up_owed = |state: &mut crate::state::ShardState| {
        while state.image_encoder.owed() {
          let _ = crate::content_holder::image_catch_up_step(state);
        }
      };
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let texts: Vec<Vec<u8>> = (0..HELD_OBJECTS)
        .map(|at| {
          let mut text =
            format!("a chunk's text let go after its image named it, number {at}\n").into_bytes();
          text.resize(granule, b'h');
          text
        })
        .chain(
          (0..HELD_FILL)
            .map(|at| format!("a small text kept beside them, number {at}\n").into_bytes()),
        )
        .collect();
      let need: u64 = texts.iter().map(|text| text.len() as u64).sum();
      let ids: Vec<slates_vcs::ContentId> =
        crate::vcs_store::within_budget(state, need, |stores| {
          let content = stores.content_mut().unwrap();
          texts
            .iter()
            .take(HELD_OBJECTS)
            .map(|text| {
              let id = content.put_object(text).unwrap();
              assert!(content.mark_landed(&id));
              id
            })
            .collect::<Vec<_>>()
            .into_iter()
            .chain(
              texts
                .iter()
                .skip(HELD_OBJECTS)
                .map(|text| content.put_object(text).unwrap()),
            )
            .collect()
        });
      crate::verbs::publish_shard(state).unwrap();
      caught_up_owed(state);
      let cuts_before = of(state, crate::content_holder::IMAGE_CUTS);
      let mut steps = Vec::new();
      for (at, id) in ids.iter().take(HELD_OBJECTS).enumerate() {
        crate::vcs_store::within_budget(state, 0, |stores| {
          stores
            .content_mut()
            .unwrap()
            .let_go_landed(id, None)
            .unwrap();
        });
        crate::vcs_store::homes::note_landed(
          *id,
          crate::vcs_store::homes::Landed::Pack(crate::vcs_store::homes::LandedAt {
            pack: *id,
            len: 1 << 20,
            offset: u64::try_from(at).unwrap(),
          }),
        );
        busy_pass(state);
        caught_up_owed(state);
        steps.push((
          u64::try_from(state.store.content.arena().deferred_bytes()).unwrap(),
          state.image_encoder.cut_cost(),
          state.image_encoder.deferred(),
        ));
      }
      let counted = (
        of(state, crate::content_holder::IMAGE_CUTS) - cuts_before,
        u64::try_from(steps.iter().filter(|(_, _, waiting)| *waiting).count()).unwrap(),
        of(state, crate::content_holder::IMAGE_HELD_PEAK),
        u64::try_from(granule).unwrap(),
      );
      settled_idle(state);
      caught_up_owed(state);
      let committed = crate::verbs::committed_held(state)
        .map(|held| crate::content_holder::paged_entries_of(&held));
      let caught_up = committed == Some(crate::content_holder::paged_entries_now(state));
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (steps, counted, caught_up)
    })
  }

  /// Shape: the page [`held_flow`] pins, in the arena's granules: a page's entries cost several of the granule
  /// objects' frees, so a cut is deferred over a few let-goes before their held bytes come to its cost.
  const HELD_PAGE_GRANULES: usize = 8;
  /// Shape: the granule objects [`held_flow`] lets go one a publication.
  const HELD_OBJECTS: usize = 40;
  /// Shape: the small objects [`held_flow`] keeps after the granule objects, filling their page.
  const HELD_FILL: usize = 2_000;

  /// Goal 93, A-930's cadence's held term (main's ruling of 2026-11-27 07:19, §2 item 8: a deferred cut's held memory
  /// bounded by a derived number; main's plan (a) of 2026-11-27: the sweep looks at what no publication drained). Do:
  /// run [`held_flow`], granule objects the committed image names let go one a sweep pass, nothing published and the
  /// shard busy. Expect some passes leaving a cut waiting and cuts begun before idle; after every pass that leaves a
  /// cut waiting, the arena's deferred bytes under that cut's cost; the held peak gauge the most the arena held at a
  /// pass, within a cut's cost and one let-go's frees; and once idle the committed image the shard's entries. Red
  /// with the held term taken out of `Encoder::due`, and red with the pass looking before it drains (81950e77c's,
  /// whose 57k push held a peak of 161,943,552 bytes): no cut before idle, every let-go's frees held.
  #[test]
  fn a_deferred_cut_holds_no_more_freed_bytes_than_it_would_cost() {
    let (steps, (cuts, deferred, peak, granule), caught_up) = held_flow();
    for (at, (held, cost, waiting)) in steps.iter().enumerate() {
      println!(
        "let-go {at}: {held} bytes held freed, the next cut costs {cost}, deferred {waiting}"
      );
    }
    println!(
      "{cuts} cuts before idle, {deferred} passes left a cut waiting, the held peak gauge {peak} bytes"
    );
    assert!(
      caught_up,
      "once idle, the committed image is the shard's entries"
    );
    assert!(deferred > 0, "some pass left its cut waiting");
    assert!(cuts > 0, "a cut began before idle, nothing asking");
    for (at, (held, cost, waiting)) in steps.iter().enumerate() {
      assert!(
        !waiting || held < cost,
        "let-go {at}: {held} bytes held freed while the cut costing {cost} is deferred"
      );
    }
    let most_held = steps.iter().map(|(held, _, _)| *held).max().unwrap_or(0);
    let most_cost = steps.iter().map(|(_, cost, _)| *cost).max().unwrap_or(0);
    assert!(
      peak >= most_held,
      "the gauge {peak} under the {most_held} bytes held at a publication"
    );
    assert!(
      peak <= most_cost + granule,
      "the held peak {peak} past a cut's cost {most_cost} and one let-go's frees"
    );
  }

  /// A shard whose committed image names [`LET_GO_KEPT`] objects (put, landed, published and caught up), then
  /// [`LET_GO_AFTER`] of them let go with nothing published, so their changes lie in pages the image committed, far
  /// under a cut's cost; then `then` run on the shard. Whether the committed image is then the shard's entries, and the
  /// cuts `then` began.
  fn let_go_after_its_image(then: fn(&mut crate::state::ShardState)) -> (bool, u64) {
    crate::daemon::audit_on_shard(move |state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(CADENCE_PAGE));
      let cuts = |state: &crate::state::ShardState| {
        let of = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        of(crate::content_holder::IMAGE_CUTS)
      };
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let ids: Vec<slates_vcs::ContentId> =
        crate::vcs_store::within_budget(state, 1 << 20, |stores| {
          let content = stores.content_mut().unwrap();
          (0..LET_GO_KEPT)
            .map(|at| {
              let text = format!("a text the image named, then let go, number {at}\n");
              let id = content.put_object(text.as_bytes()).unwrap();
              assert!(content.mark_landed(&id));
              id
            })
            .collect()
        });
      crate::verbs::publish_shard(state).unwrap();
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      let before = cuts(state);
      crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        for id in ids.iter().take(LET_GO_AFTER) {
          content.let_go_landed(id, None).unwrap();
        }
      });
      then(state);
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      let committed = crate::verbs::committed_held(state)
        .map(|held| crate::content_holder::paged_entries_of(&held));
      let whole = committed == Some(crate::content_holder::paged_entries_now(state));
      let begun = cuts(state) - before;
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (whole, begun)
    })
  }

  /// Shape: the objects [`let_go_after_its_image`]'s image names: pages of them at [`CADENCE_PAGE`].
  const LET_GO_KEPT: usize = 600;
  /// Shape: the objects [`let_go_after_its_image`] lets go after the image: a few entries against pages of hundreds.
  const LET_GO_AFTER: usize = 3;

  /// A-930's cadence and persistence before reply (main's revert of 2026-11-27 08:44: w-svn's restart tests read a
  /// named text as none after a reboot at 7acfd685c; plan (a)). A publication is the barrier every path waits behind
  /// (a FUSE close, an NFS reply, a landing, a relief, a test's `publish_every_shard`), so whatever it was made after
  /// is in the image once its catch-up ends. Do: run [`let_go_after_its_image`] with one `verbs::publish_shard` and
  /// nothing else asking. Expect the committed image the shard's entries, by one cut. Red at 7acfd685c: the publication
  /// deferred its cut, its changes far under its cost, owed nothing, and the image lacked the let-goes.
  #[test]
  fn a_publication_carries_every_change_made_before_it_once_its_cut_is_caught_up() {
    let (whole, cuts) = let_go_after_its_image(|state| {
      crate::verbs::publish_shard(state).unwrap();
    });
    assert!(
      whole,
      "the committed image holds every let-go before the publication"
    );
    assert_eq!(cuts, 1, "the publication began one cut");
  }

  /// A-930's cadence (main's plan (a) of 2026-11-27, its 57k at 81950e77c: one idle cut a run and a held peak of
  /// 161,943,552 bytes). Do: run [`let_go_after_its_image`] with only the shard's sweep pass once it settled idle,
  /// nothing published, so no publication drained the changes. Expect the pass to take the changes and begin their cut,
  /// counted an idle cut, and the committed image then the shard's entries. Red at 81950e77c: the pass looked before
  /// it drained, saw nothing waiting, and began no cut.
  #[test]
  fn a_settled_sweep_pass_cuts_the_changes_no_publication_drained() {
    let (whole, cuts) = let_go_after_its_image(settled_idle);
    assert_eq!(cuts, 1, "the pass began the waiting cut");
    assert!(
      whole,
      "the committed image holds the let-goes once its cut is caught up"
    );
  }

  /// [`frees_held_past_the_waiting_cuts_cost_bring_the_sweep_forward`]'s scene on a shard, its page pinned at
  /// [`HELD_PAGE_GRANULES`] granules: [`HELD_OBJECTS`] granule objects and [`HELD_FILL`] small ones published and
  /// caught up, then every granule object let go with nothing published, then a borrow closed as every step closes
  /// one (`idle_sweep::after_borrow`). The frees held, the waiting cut's cost, when the sweep's pass is armed, and now.
  fn held_past_the_look() -> (u64, u64, Option<u64>, u64) {
    use slates_vfs::clock::Clock;
    crate::daemon::audit_on_shard(move |state| {
      let granule = state.store.content.arena().granule();
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(granule * HELD_PAGE_GRANULES));
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let big = |at: usize| {
        let mut text = format!("a chunk's text the image named, number {at}\n").into_bytes();
        text.resize(granule, b'h');
        text
      };
      let ids: Vec<slates_vcs::ContentId> =
        crate::vcs_store::within_budget(state, 1 << 24, |stores| {
          let content = stores.content_mut().unwrap();
          let ids: Vec<slates_vcs::ContentId> = (0..HELD_OBJECTS)
            .map(|at| {
              let id = content.put_object(&big(at)).unwrap();
              assert!(content.mark_landed(&id));
              id
            })
            .collect();
          for at in 0..HELD_FILL {
            let _ =
              content.put_object(format!("a small text beside them, number {at}\n").as_bytes());
          }
          ids
        });
      crate::verbs::publish_shard(state).unwrap();
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        for id in &ids {
          content.let_go_landed(id, None).unwrap();
        }
      });
      // The borrow closes over the frees as they piled up since the last drain, the catch-up's publication; the drain
      // after it only reads the waiting cut's cost for the expectation.
      crate::idle_sweep::after_borrow(state);
      let armed = state.idle_sweep_at;
      let held = u64::try_from(state.store.content.arena().deferred_bytes()).unwrap();
      crate::content_holder::image_drain(state);
      let cost = state.image_encoder.cut_cost();
      let now = state.clock.monotonic_ns();
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (held, cost, armed, now)
    })
  }

  /// A-930's cadence (main's 57k of 2026-11-27 16:55 on 8974631df: a held peak of 357,847,040 bytes, the sweep looking
  /// an interval apart, so a push freeing faster than that held whatever it freed between looks). Do: run
  /// [`held_past_the_look`]. Expect the frees held past the waiting cut's cost, and the sweep's pass armed for now.
  /// Red before: armed an interval on (or left armed for later), as for any free deferred.
  #[test]
  fn frees_held_past_the_waiting_cuts_cost_bring_the_sweep_forward() {
    let (held, cost, armed, now) = held_past_the_look();
    println!(
      "{held} bytes held freed against a waiting cut costing {cost}; the pass armed at {armed:?}, now {now}"
    );
    assert!(
      held >= cost && held > 0,
      "the frees held past the waiting cut's cost"
    );
    assert!(
      armed.is_some_and(|at| at <= now),
      "the sweep's pass armed for now: {armed:?} against {now}"
    );
  }

  /// Shape: how far [`frees_no_cut_gives_back_ask_one_look_a_doubling`] raises the held frees, a byte at a time.
  const RISING_HELD: u64 = 1 << 16;

  /// A-930's cadence, the twin of [`frees_held_past_the_waiting_cuts_cost_bring_the_sweep_forward`] (main's ruling of
  /// 2026-11-27 16:59: the looks stay one a doubling). Do: on an encoder with nothing dirty, so no cut can give back
  /// what is held, raise the held frees a byte at a time from one to [`RISING_HELD`], as a borrow's close reads them,
  /// and look (a drain's `Encoder::hold`) wherever `Encoder::held_past_look` asks. Expect one look a doubling: log2 of
  /// the rise and one, never a look a borrow.
  #[test]
  fn frees_no_cut_gives_back_ask_one_look_a_doubling() {
    let mut encoder = Encoder::default();
    let mut looks = 0u32;
    for held in 1..=RISING_HELD {
      if encoder.held_past_look(held) {
        looks += 1;
        encoder.hold(held);
      }
    }
    println!("{looks} looks as the held frees rose a byte at a time to {RISING_HELD}");
    assert_eq!(
      looks,
      RISING_HELD.ilog2() + 1,
      "one look a doubling of the held frees"
    );
  }

  /// Shape: the held frees' slow climb, a hundredth a step, from a megabyte to past [`CLIMB_DOUBLINGS`] doublings of it.
  const CLIMB_DOUBLINGS: u32 = 12;

  /// The doubling lines (main's 57k of 2026-11-28: held rose to 4,703,485,952 bytes about 2 MB a borrow, the borrow
  /// end's line silent past 1,126,400, since it compared against a most moved by every reading). Do: raise the held
  /// frees a hundredth a step from a megabyte past [`CLIMB_DOUBLINGS`] doublings of it, asking each line whether it
  /// logs. Expect: each line logs once a doubling, every doubling counted, never once a step. Failing first (a mark
  /// moved by every reading): one line each.
  #[test]
  fn a_slow_climb_of_the_held_frees_logs_once_a_doubling() {
    let mut encoder = Encoder::default();
    let start = 1u64 << 20;
    let end = start << CLIMB_DOUBLINGS;
    let mut held = start;
    let mut logged = (0u32, 0u32);
    while held < end {
      held += held.div_ceil(100);
      logged.0 += u32::from(encoder.held_log_due(HeldLine::Drain, held, 0));
      logged.1 += u32::from(encoder.held_log_due(HeldLine::Borrow, held, 0));
    }
    println!("a climb of {CLIMB_DOUBLINGS} doublings logged {logged:?}");
    let doublings = CLIMB_DOUBLINGS..=CLIMB_DOUBLINGS + 1;
    assert!(
      doublings.contains(&logged.0),
      "the drain's line {} times",
      logged.0
    );
    assert!(
      doublings.contains(&logged.1),
      "the borrow end's line {} times",
      logged.1
    );
  }

  /// Item 2's reading of main's 57k of 2026-11-28 (run 1: a cut in flight nothing turned while 3.68 GB were held). Do:
  /// read a fresh encoder's catch-up state; mark a page, ask for a cut and begin it, note a catch-up task and an owed
  /// publication, and read it again. Expect: nothing running, nothing owed, no cut in flight at first; then a catch-up
  /// running, a publication owed, and the cut begun no turns ago.
  #[test]
  fn the_catch_up_reading_names_the_cut_in_flight_and_its_task() {
    let mut encoder = Encoder::default();
    assert_eq!(encoder.catch_up_reading(), (false, false, None, 0));
    encoder.mark(Family::Windows, [7u64]);
    encoder.ask();
    assert!(encoder.begin(1).is_some(), "a cut begun");
    assert!(encoder.start_catching_up().is_some(), "a catch-up noted");
    let _lag = encoder.skipped();
    assert_eq!(encoder.catch_up_reading(), (true, true, Some(0), 0));
  }

  /// A-870 piece 2 / AC-9.2 (§3 cancellation safety by construction): `Encoder::start_catching_up` issues a unique
  /// ownership token per task, and `Encoder::stop_catching_up` clears `catching_up` only for the active owner's token.
  /// Do: acquire a first token, verify a duplicate start is refused, release with the first token, acquire a second
  /// token, then attempt to stop with the stale first token. Expect: the stale stop returns `false` and leaves the
  /// successor task's ownership intact; stopping with the second token returns `true` and clears ownership.
  #[test]
  fn a_stale_catch_up_token_cannot_clear_a_successor_tasks_ownership() {
    let mut encoder = Encoder::default();
    let first = encoder.start_catching_up().expect("first catch-up token");
    assert!(
      encoder.start_catching_up().is_none(),
      "duplicate catch-up start refused while first owns it"
    );
    assert!(encoder.stop_catching_up(first), "owner token releases flag");
    let second = encoder
      .start_catching_up()
      .expect("successor catch-up token");
    assert_ne!(first, second, "distinct generation tokens");
    assert!(
      !encoder.stop_catching_up(first),
      "stale token must never clear a newer catch-up task's ownership"
    );
    assert!(
      encoder.catch_up_reading().0,
      "successor catch-up remains active after stale stop"
    );
    assert!(encoder.stop_catching_up(second), "successor token releases");
    assert!(!encoder.catch_up_reading().0);
  }

  /// The held frees at a borrow's end counted (`content_holder::note_held_at_borrow`, item 2's reading). Do: on a
  /// shard, put objects and publish them, so a committed image names their windows; read the shard's arena as a borrow
  /// begins; let the objects go, so their frees are held; then close the borrow's reading
  /// (`content_holder::note_borrow_held`). Expect: frees held, and the most held at a borrow's end counted at them.
  #[test]
  fn a_borrows_end_counts_the_frees_held_then() {
    let (held, counted) = crate::daemon::audit_on_shard(|state| {
      let ids = put_objects(state, (0, 64));
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      crate::verbs::publish_shard(state).unwrap();
      let before = crate::content_holder::BorrowArena::read(state);
      let_go(state, &ids);
      crate::content_holder::note_borrow_held(state, before, std::panic::Location::caller());
      let counted = state
        .refusals
        .get(crate::content_holder::IMAGE_HELD_AT_BORROW_PEAK)
        .copied()
        .unwrap_or(0);
      (crate::content_holder::held_now(state), counted)
    });
    assert!(held > 0, "the let-go's frees held");
    assert_eq!(counted, held, "the most held at a borrow's end counted");
  }

  /// [`a_landed_segments_give_back_frees_at_most_a_copy_slice_a_borrow`]'s scene on a shard: one object of
  /// [`GIVEN_BACK_SLICES`] copy slices put and published, so the committed image names its windows, then given back as
  /// a landed push segment's section (`hg_run::give_back_sections`) and its let-go turned to its end
  /// (`vcs_store::let_go_turn`). The frees the give-back's own borrow held, the most one turn held, the bytes let go in
  /// all, the copy slice and a window's bytes, and whether the object is still held.
  fn given_back_sliced() -> (u64, u64, u64, (u64, u64), bool) {
    crate::daemon::audit_on_shard(move |state| {
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let slice = state.config.copy_slice_bytes();
      let len = usize::try_from(slice.saturating_mul(GIVEN_BACK_SLICES))
        .unwrap()
        .max(window * 4);
      let bytes: Vec<u8> = (0..len).map(|at| u8::try_from(at % 251).unwrap()).collect();
      let id = crate::vcs_store::within_budget(state, u64::try_from(len).unwrap(), |stores| {
        stores.content_mut().unwrap().put_object(&bytes).unwrap()
      });
      crate::verbs::publish_shard(state).unwrap();
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      let held = |state: &crate::state::ShardState| {
        u64::try_from(state.store.content.arena().deferred_bytes()).unwrap()
      };
      let before = held(state);
      crate::repository::hg_run::give_back_sections(state, [id], true);
      let in_its_borrow = held(state).saturating_sub(before);
      let (mut most, mut turned) = (0u64, before.saturating_add(in_its_borrow));
      while crate::vcs_store::let_go_turn(state) {
        let now = held(state);
        most = most.max(now.saturating_sub(turned));
        turned = now;
      }
      let now = held(state);
      most = most.max(now.saturating_sub(turned));
      let let_go = now.saturating_sub(before);
      let still = state
        .vcs_stores
        .content()
        .is_some_and(|content| content.contains(&id));
      (
        in_its_borrow,
        most,
        let_go,
        (slice, u64::try_from(window).unwrap()),
        still,
      )
    })
  }

  /// Shape: the copy slices [`given_back_sliced`]'s object holds, so its let-go takes several turns.
  const GIVEN_BACK_SLICES: u64 = 8;

  /// Goal 93, A-930's held bound (main's 57k of 2026-11-27 19:00 on 4a281d25b: in every run the held peak was one
  /// borrow's, `hg_push`'s give-back of its landed segment's held set, 264.5 MB in one borrow). Do: run
  /// [`given_back_sliced`]. Expect the give-back's own borrow to hold no frees, each turn of its let-go at most a copy
  /// slice and one window, the object let go whole in all and its names released. Red before: the give-back let the
  /// sections go whole in its own borrow.
  #[test]
  fn a_landed_segments_give_back_frees_at_most_a_copy_slice_a_borrow() {
    let (in_its_borrow, most, let_go, (slice, window), still) = given_back_sliced();
    println!(
      "the give-back's borrow held {in_its_borrow} bytes; a turn at most {most} (a copy slice {slice}, a window \
       {window}); {let_go} let go in all"
    );
    assert!(
      in_its_borrow <= slice,
      "the give-back's own borrow held {in_its_borrow} bytes, past a copy slice of {slice}"
    );
    assert!(
      most <= slice + window,
      "a turn held {most} bytes, past a copy slice of {slice} and a window of {window}"
    );
    assert!(
      let_go >= slice,
      "the object was let go: {let_go} bytes held in all"
    );
    assert!(!still, "the section's names released once its let-go ended");
  }

  /// [`a_landed_segments_texts_let_go_a_copy_slice_a_borrow`]'s scene on a shard: [`SEGMENT_REVISIONS`] file texts of a
  /// window each put and published, so the committed image names them, then one slice of their let-go as a landed
  /// segment's (`hg_run::let_go_landed_slice`). The bytes that slice freed and the revisions it took, the frees it
  /// held, the copy slice and a window.
  fn segment_slice() -> (u64, usize, u64, (u64, u64)) {
    crate::daemon::audit_on_shard(move |state| {
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let need = u64::try_from(window * SEGMENT_REVISIONS).unwrap();
      let files: Vec<slates_hg::filerev::FileContents> =
        crate::vcs_store::within_budget(state, need, |stores| {
          let content = stores.content_mut().unwrap();
          (0..SEGMENT_REVISIONS)
            .map(|at| {
              let mut text = format!("a file revision's text, number {at}\n").into_bytes();
              text.resize(window, b't');
              slates_hg::filerev::FileContents {
                path: format!("file-{at}").into_bytes(),
                node: [0; 20],
                bytes: content.put_object(&text).unwrap(),
                block: None,
              }
            })
            .collect()
        });
      crate::verbs::publish_shard(state).unwrap();
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      let held = |state: &crate::state::ShardState| {
        u64::try_from(state.store.content.arena().deferred_bytes()).unwrap()
      };
      let before = held(state);
      let (freed, taken) = crate::repository::hg_run::let_go_landed_slice(state, &files);
      let slice = state.config.copy_slice_bytes();
      (
        freed,
        taken,
        held(state).saturating_sub(before),
        (slice, u64::try_from(window).unwrap()),
      )
    })
  }

  /// Shape: the file revisions [`segment_slice`]'s segment lands, so a slice takes some of them, not all.
  const SEGMENT_REVISIONS: usize = 16;

  /// Goal 93, A-930's held bound (main's 57k of 2026-11-27 19:57 on a6477ec16: 357.6 MB into the frees held for the
  /// committed image in the landing's one borrow, `hg_push`'s `landed_segment` letting a segment's texts go whole).
  /// Do: run [`segment_slice`]. Expect one slice to free and hold at most a copy slice and one revision's window, and
  /// to take fewer than the segment's revisions. Red before: the landing let every revision go in its one borrow.
  #[test]
  fn a_landed_segments_texts_let_go_a_copy_slice_a_borrow() {
    let (freed, taken, held, (slice, window)) = segment_slice();
    println!(
      "one slice let go {freed} bytes of {taken} of {SEGMENT_REVISIONS} revisions, holding {held} (a copy slice \
       {slice}, a window {window})"
    );
    assert!(
      freed <= slice + window,
      "one slice freed {freed} bytes, past a copy slice and a window"
    );
    assert!(
      held <= slice + window,
      "one slice held {held} bytes, past a copy slice and a window"
    );
    assert!(
      taken < SEGMENT_REVISIONS && taken > 0,
      "one slice took {taken} of {SEGMENT_REVISIONS} revisions"
    );
  }

  /// [`windows_freed_while_a_cut_is_in_flight_are_counted_held`]'s scene on a shard, its page pinned at
  /// [`LOADED_PAGE`]: [`HELD_OBJECTS`] objects of a granule each (a chunk each) put and published, then a cut begun
  /// over [`ENTRIES`] let-goes' pages and left in flight (a turn of it encoded, its catch-up owed), then every granule
  /// object released while it is: their chunks held for the cut. The bytes released, the held gauge (`held_now`),
  /// the arena's deferred bytes alone, and whether the cut was still in flight.
  fn freed_during_a_cut() -> (u64, u64, u64, bool) {
    crate::daemon::audit_on_shard(move |state| {
      let granule = state.store.content.arena().granule();
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let ids: Vec<slates_vcs::ContentId> =
        crate::vcs_store::within_budget(state, 1 << 24, |stores| {
          let content = stores.content_mut().unwrap();
          (0..HELD_OBJECTS)
            .map(|at| {
              let mut text =
                format!("a chunk's text freed while a cut is in flight, number {at}\n")
                  .into_bytes();
              text.resize(granule, b'c');
              content.put_object(&text).unwrap()
            })
            .collect()
        });
      crate::verbs::publish_shard(state).unwrap();
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(LOADED_PAGE));
      let _ = let_go_and_note(state, (0, ENTRIES));
      crate::verbs::publish_shard(state).unwrap();
      let in_flight = state.image_encoder.cut_is_in_flight();
      let deferred_before = state.store.content.arena().deferred_bytes();
      crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        for id in &ids {
          let _ = content.release(id);
        }
      });
      let released = u64::try_from(granule * HELD_OBJECTS).unwrap();
      let held = crate::content_holder::held_now(state);
      let deferred = u64::try_from(
        state
          .store
          .content
          .arena()
          .deferred_bytes()
          .saturating_sub(deferred_before),
      )
      .unwrap();
      while state.image_encoder.owed() {
        let _ = crate::content_holder::image_catch_up_step(state);
      }
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (released, held, deferred, in_flight)
    })
  }

  /// Goal 93, A-930's held count (main's 57k of 2026-11-27 20:41: a long cut's held window chunks, 4.7 GB, unseen by
  /// the held gauge until the next lend freed them into the arena). Do: run [`freed_during_a_cut`]. Expect the cut
  /// still in flight as the objects go, and the held gauge counting every released chunk, which the arena's deferred
  /// frees alone do not. Red before: the gauge was the arena's deferred bytes, none of them.
  #[test]
  fn windows_freed_while_a_cut_is_in_flight_are_counted_held() {
    let (released, held, deferred, in_flight) = freed_during_a_cut();
    println!(
      "{released} bytes released while a cut was in flight: held {held}, the arena's deferred alone {deferred}"
    );
    assert!(in_flight, "the cut was in flight as the objects went");
    assert!(
      held >= released,
      "the held gauge counts the {released} bytes held for the cut: {held}"
    );
  }

  /// What [`a_stretched_cut`] read: the most held after a wake, the bytes the cut spent (copied and encoded), one
  /// batch's bytes, the wakes; the most CPU one step of the scene ran, and the watchdog's spin window.
  struct Stretched {
    /// The most held after a wake.
    most: u64,
    /// The bytes the cut spent.
    cut: u64,
    /// One batch's bytes.
    batch: u64,
    /// The wakes.
    wakes: u64,
    /// The most CPU one step of the scene ran, ns.
    step_cpu: u64,
    /// The watchdog's spin window, ns (`Daemon::spin_window_ns`).
    window: u64,
  }

  /// The calling thread's CPU spent, ns, none where the platform reads none.
  fn thread_cpu_ns() -> u64 {
    slates_rt::registry::calling_thread_cpu().map_or(0, |cpu| cpu.spent_ns)
  }

  /// The copy slice the stretched cut's scene is sized by: the configured step budget's
  /// (`DaemonConfig::copy_slice_bytes_within`), not the live quantum a loaded shard's overruns raise, times
  /// [`LOADED_SLICE_SCALE`]: a loaded run's size, the same however this run is loaded.
  fn stretched_slice(state: &crate::state::ShardState) -> usize {
    let slice = state
      .config
      .copy_slice_bytes_within(state.config.runtime.step_budget_ns);
    usize::try_from(slice.saturating_mul(LOADED_SLICE_SCALE)).unwrap()
  }

  /// One step of the stretched cut's scene on `daemon`'s shard, its own borrow, the most CPU a step ran kept in `most`.
  fn stretched_step<T: Send + 'static>(
    daemon: &crate::daemon::Daemon,
    most: &mut u64,
    step: impl FnOnce(&mut crate::state::ShardState) -> T + Clone + Send + 'static,
  ) -> T {
    let (out, cpu) = crate::daemon::observe_first(daemon, move |state| {
      let at = thread_cpu_ns();
      let out = step(state);
      (out, thread_cpu_ns().saturating_sub(at))
    });
    *most = (*most).max(cpu);
    out
  }

  /// The stretched cut's objects: [`STRETCHED_BATCHES`] batches of granule objects of four copy slices each, put a
  /// copy slice a step, then published and the cut that carries them caught up a slice a step. The objects, and a
  /// batch's count.
  fn stretched_objects(
    daemon: &crate::daemon::Daemon,
    most: &mut u64,
  ) -> (Vec<slates_vcs::ContentId>, usize) {
    let (granule, a_slice) = stretched_step(daemon, most, |state| {
      let window = state.store.content.chunk_bytes();
      state.vcs_stores.content_made(window).unwrap();
      let granule = state.store.content.arena().granule();
      (granule, stretched_slice(state).div_ceil(granule).max(1))
    });
    let mut ids = Vec::with_capacity(4 * a_slice * STRETCHED_BATCHES);
    for at in 0..4 * STRETCHED_BATCHES {
      ids.extend(stretched_step(daemon, most, move |state| {
        let need = u64::try_from(a_slice * granule).unwrap();
        crate::vcs_store::within_budget(state, need, |stores| {
          let content = stores.content_mut().unwrap();
          (at * a_slice..(at + 1) * a_slice)
            .map(|number| {
              let mut text =
                format!("a chunk's text freed while its cut stretches, number {number}\n")
                  .into_bytes();
              text.resize(granule, b's');
              content.put_object(&text).unwrap()
            })
            .collect::<Vec<_>>()
        })
      }));
    }
    stretched_step(daemon, most, |state| {
      crate::verbs::publish_shard(state).unwrap()
    });
    while stretched_step(daemon, most, |state| {
      if !state.image_encoder.owed() {
        return false;
      }
      let _ = crate::content_holder::image_catch_up_slice(state);
      state.image_encoder.owed()
    }) {}
    (ids, 4 * a_slice)
  }

  /// [`a_cut_in_flight_keeps_its_held_frees_within_twice_what_it_spends`]'s scene on a shard, its page pinned at
  /// [`LOADED_PAGE`]: granule objects put and published, a cut begun over [`ENTRIES`] let-goes' pages, then a wake of
  /// its catch-up after each batch of four copy slices' worth of the objects released, until that cut commits. Each
  /// part of it its own borrow of the shard's state, as a shard's tasks take theirs, so no one step runs the whole scene
  /// (main 2026-11-28 05:04: the scene in one step ran past the watchdog's window at load 33).
  fn a_stretched_cut() -> Stretched {
    let daemon = crate::daemon::audit_daemon();
    let window = daemon.spin_window_ns().unwrap_or(u64::MAX);
    let mut step_cpu = 0u64;
    let (ids, batch) = stretched_objects(&daemon, &mut step_cpu);
    let (spent_before, begun, granule, catch_up_token) =
      stretched_step(&daemon, &mut step_cpu, |state| {
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(LOADED_PAGE));
        let _ = let_go_and_note(state, (0, ENTRIES));
        let before = stretched_spent(state);
        // The test's wakes alone drive this cut (and the borrows' own ends, `content_holder::borrow_closed`): a catch-up
        // noted running, so its publication spawns no task to race them between the scene's borrows.
        let token = state.image_encoder.start_catching_up();
        crate::verbs::publish_shard(state).unwrap();
        let begun = state
          .image_encoder
          .cut_in_flight()
          .map(|(generation, _)| generation);
        (before, begun, state.store.content.arena().granule(), token)
      });
    let (mut most, mut wakes) = (0u64, 0u64);
    for released in ids.chunks(batch) {
      let released = released.to_vec();
      let held = stretched_step(&daemon, &mut step_cpu, move |state| {
        // This cut's wakes alone: its commit begins the next, which is another's.
        if state
          .image_encoder
          .cut_in_flight()
          .map(|(generation, _)| generation)
          != begun
        {
          return None;
        }
        crate::vcs_store::within_budget(state, 0, |stores| {
          let content = stores.content_mut().unwrap();
          for id in &released {
            let _ = content.release(id);
          }
        });
        let held = crate::content_holder::held_now(state);
        let _ = crate::content_holder::image_catch_up_slice(state);
        Some(held)
      });
      let Some(held) = held else {
        break;
      };
      most = most.max(held);
      wakes += 1;
    }
    let cut = stretched_step(&daemon, &mut step_cpu, move |state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      if let Some(token) = catch_up_token {
        let _ = state.image_encoder.stop_catching_up(token);
      }
      stretched_spent(state).saturating_sub(spent_before)
    });
    daemon.stop();
    let batch = u64::try_from(batch * granule).unwrap();
    Stretched {
      most,
      cut,
      batch,
      wakes,
      step_cpu,
      window,
    }
  }

  /// The bytes the shard's image turns spent so far: copied and encoded.
  fn stretched_spent(state: &crate::state::ShardState) -> u64 {
    let of = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    of(crate::content_holder::IMAGE_COPIED_BYTES) + of(crate::content_holder::IMAGE_ENCODED_BYTES)
  }

  /// Shape: the starved scene's borrows, each letting go one batch of granule objects and putting the next: far past
  /// what the bound lets a cut hold, so the red holds every batch.
  const STARVED_BORROWS: usize = 64;
  /// Shape: the granule objects a starved borrow lets go.
  const STARVED_BATCH: usize = 8;
  /// Shape: the starved scene's page: small, so the cut in flight has many pages left.
  const STARVED_PAGE: usize = 512;

  /// Puts `count` objects of one granule each, numbered from `from`: a chunk each, so each let-go frees one.
  fn granule_objects(
    state: &mut crate::state::ShardState,
    (from, count): (usize, usize),
  ) -> Vec<slates_vcs::ContentId> {
    let window = state.store.content.chunk_bytes();
    state.vcs_stores.content_made(window).unwrap();
    let granule = state.store.content.arena().granule();
    let need = u64::try_from(count * granule).unwrap();
    crate::vcs_store::within_budget(state, need, |stores| {
      let content = stores.content_mut().unwrap();
      (from..from + count)
        .map(|at| {
          let mut text =
            format!("a chunk's text freed while its cut is starved, number {at}\n").into_bytes();
          text.resize(granule, b's');
          content.put_object(&text).unwrap()
        })
        .collect()
    })
  }

  /// Item 2's bound (CLAUDE.md section 2 item 8; main's 57k of 2026-11-28, run 1 at load 82-91: one cut in flight and
  /// nothing turning it, 3.68 GB held outside the arena while the push let go 4,553,787,722 B). A cut's held frees were
  /// bounded in turns (a turn's frees times the turns it lasts), and the pause's lag counted in turns too, which bound
  /// nothing in time when no turn runs. Do: on a shard whose pages are small, put and carry [`ENTRIES`] objects, let
  /// every other go and publish, so a cut of many pages is in flight; read what it has left to encode; then run
  /// [`STARVED_BORROWS`] borrows, each putting a batch of granule objects and letting the last batch go, each closed as
  /// a borrow of the shard's state closes (`content_holder::borrow_closed`), and never run the catch-up task: inside
  /// one closure the shard's other tasks never run, the most a loaded shard can starve them. Expect: the frees held at
  /// every borrow's end at most twice the cut's cost, twice a batch's bytes and a copy slice, whatever the borrows'
  /// count, and the cut that was in flight committed. Failing first: held grows by a batch a borrow, the cut never
  /// ending.
  #[test]
  fn a_cut_starved_of_its_catch_up_holds_its_frees_within_its_cost() {
    let (most, bound, ended) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(STARVED_PAGE));
      let outcome = starved_scene(state);
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      outcome
    });
    println!(
      "held at most {most} bytes at a borrow's end against {bound}; the cut in flight ended {ended}"
    );
    assert!(
      ended,
      "the cut in flight never committed while its catch-up was starved ({most} bytes held, the bound {bound})"
    );
    assert!(
      most <= bound,
      "{most} bytes held at a borrow's end while the catch-up was starved, past {bound}"
    );
  }

  /// A shard whose admittable budget room is filled with granule objects (without crossing into
  /// operation headroom), published so the committed image names their blocks, then let go so their
  /// frees are held, its charge trued up at a borrow's end. The objects' count.
  fn arena_full_of_held_frees(state: &mut crate::state::ShardState) -> usize {
    let mut put = granule_objects(state, (0, 1));
    let granule = state.store.content.arena().granule();
    let room = usize::try_from(state.store.budget.admittable()).unwrap_or(0) / granule;
    // Fill all mapped admittable budget room without crossing into operation headroom so
    // `settle_in` charges whole with zero pool growth and zero `CHARGE_SHORT`.
    put.extend(crate::vcs_store::within_budget(state, 0, |stores| {
      let content = stores.content_mut().unwrap();
      (1..=room)
        .map(|at| {
          let mut text = format!("a chunk's text filling the arena, number {at}\n").into_bytes();
          text.resize(granule, b'f');
          content.put_object(&text).unwrap()
        })
        .collect::<Vec<_>>()
    }));
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    crate::verbs::publish_shard(state).unwrap();
    let_go(state, &put);
    crate::content_holder::borrow_closed(state);
    put.len()
  }

  /// One granule object put within its room (`vcs_store::within_budget`): the content store's answer.
  fn put_one_granule(
    state: &mut crate::state::ShardState,
    number: usize,
  ) -> Result<slates_vcs::ContentId, slates_vcs::ContentRefused> {
    let granule = state.store.content.arena().granule();
    let need = u64::try_from(granule).unwrap_or(u64::MAX);
    crate::vcs_store::within_budget(state, need, |stores| {
      let mut text =
        format!("a chunk's text put past the held frees, number {number}\n").into_bytes();
      text.resize(granule, b'p');
      stores
        .content_mut()
        .ok_or(slates_vcs::ContentRefused::NotHeld)?
        .put_object(&text)
    })
  }

  /// §4.2 atomic admission (`physical_used` includes all resident copies: the frees held for an image are resident, the
  /// arena's blocks still allocated). Do: on a shard, fill the arena's free bytes with granule objects, publish them and
  /// let them go, so their frees are held; set the pressure debt to all its pool could give, so any growth must take it
  /// on; put one granule object. Expect: the frees held, and the put refused by the content store's budget
  /// (`ContentRefused::OverBudget`), the arena not grown. Failing first: the held frees were credited back, so
  /// admission saw room the arena lacked, and the seal grew the arena from its pool past the debt.
  #[test]
  fn held_frees_count_against_admission_and_a_put_past_them_is_refused_not_grown() {
    let (held, answer, grown, (charge_short, held_short)) = crate::daemon::audit_on_shard(
      |state| {
        let _objects = arena_full_of_held_frees(state);
        let held = crate::content_holder::held_now(state);
        let claimable = u64::try_from(state.store.content.arena().claimable()).unwrap();
        let _ = state.store.budget.mark_room();
        state.store.budget.set_pressure(0, claimable);
        let before = state.store.content.arena().capacity();
        println!(
          "before the put: capacity {before}, free {}, deferred {}, claimable {claimable}, admittable {}",
          state.store.content.arena().free_bytes(),
          state.store.content.arena().deferred_bytes(),
          state.store.admittable()
        );
        let answer = put_one_granule(state, 0);
        let grown = state.store.content.arena().capacity() - before;
        let charge_short = state
          .refusals
          .get(crate::vcs_store::CHARGE_SHORT)
          .copied()
          .unwrap_or(0);
        let held_short = state
          .refusals
          .get(crate::content_holder::IMAGE_HELD_CHARGE_SHORT)
          .copied()
          .unwrap_or(0);
        (held, answer, grown, (charge_short, held_short))
      },
    );
    println!("held {held}; the put answered {answer:?}; the arena grew {grown}");
    assert!(held > 0, "the let-go's frees held");
    assert!(
      matches!(answer, Err(slates_vcs::ContentRefused::OverBudget { .. })),
      "the put past the held frees refused by the budget: {answer:?}"
    );
    assert_eq!(grown, 0, "the arena grew past the pressure debt");
    assert_eq!(charge_short, 0, "settle_in charged every byte whole");
    assert_eq!(held_short, 0, "charge_held reserved all held frees");
  }

  /// Shape: what the split arena is grown by before it is filled: its half, let go, far past the operation headroom.
  const SPLIT_ARENA_BYTES: u64 = 64 << 20;

  /// A shard whose arena's free bytes are filled with granule objects and every other one let go before any
  /// publication names them, so its free bytes lie in single granules, no block of two among them.
  fn arena_in_single_granules(state: &mut crate::state::ShardState) {
    let mut put = granule_objects(state, (0, 1));
    // Grown by admission first, so the half let go is room past the operation headroom.
    crate::vcs_store::within_budget(state, SPLIT_ARENA_BYTES, |_| ());
    let granule = state.store.content.arena().granule();
    let room = state.store.content.arena().free_bytes() / granule;
    // Fill every free granule and release every other one inside the same lend so `settle_in` sees
    // only the kept half (within mapped budget room, zero growth, zero `CHARGE_SHORT`) while the
    // arena's free bytes remain isolated single granules.
    crate::vcs_store::within_budget(state, 0, |stores| {
      let content = stores.content_mut().unwrap();
      put.extend((1..=room).map(|at| {
        let mut text = format!("a chunk's text splitting the arena, number {at}\n").into_bytes();
        text.resize(granule, b'g');
        content.put_object(&text).unwrap()
      }));
      for id in put.iter().step_by(2) {
        assert!(content.mark_landed(id));
        content.let_go_landed(id, None).unwrap();
      }
    });
    crate::content_holder::borrow_closed(state);
  }

  /// [`a_put_the_arena_has_no_block_for_grows_it_only_as_admission_would`]'s arm: on a shard whose free bytes lie in
  /// single granules, the pressure debt set to all its pool could give where `owed`, a put of two granules. The put's
  /// answer, the arena's growth, its free bytes before the put, and the `CHARGE_SHORT` count.
  fn put_two_granules(owed: bool) -> (bool, usize, usize, u64) {
    crate::daemon::audit_on_shard(move |state| {
      arena_in_single_granules(state);
      let granule = state.store.content.arena().granule();
      let free = state.store.content.arena().free_bytes();
      let _ = state.store.budget.mark_room();
      let debt = u64::try_from(state.store.content.arena().claimable()).unwrap();
      state
        .store
        .budget
        .set_pressure(0, if owed { debt } else { 0 });
      let before = state.store.content.arena().capacity();
      let need = u64::try_from(2 * granule).unwrap();
      let answer = crate::vcs_store::within_budget(state, need, |stores| {
        let mut text = b"a chunk's text two granules long\n".to_vec();
        text.resize(2 * granule, b't');
        stores.content_mut().unwrap().put_object(&text)
      });
      println!(
        "owed {owed}: free {free} before, capacity {before}, headroom {}; the put {answer:?}",
        state.store.budget.headroom()
      );
      let charge_short = state
        .refusals
        .get(crate::vcs_store::CHARGE_SHORT)
        .copied()
        .unwrap_or(0);
      (
        answer.is_ok(),
        state.store.content.arena().capacity() - before,
        free,
        charge_short,
      )
    })
  }

  /// §4.2 atomic admission, the seal's growth (`ChunkWindows::seal`: a put the arena has no block for grew it from its
  /// pool, no deficit checked, no pressure hold or debt taken on: a second path around admission). Do: on a shard whose
  /// free bytes lie in single granules (budget room, no block of two), put an object of two granules, once with the
  /// pressure debt set to all the pool could give and once with none. Expect: with the debt, the put refused and the
  /// arena not grown, since any growth must take the debt on and the pool cannot; with none, the put kept, the arena
  /// grown from its pool as admission's rule allows. Failing first: grown past the debt as well, the put kept.
  #[test]
  fn a_put_the_arena_has_no_block_for_grows_it_only_as_admission_would() {
    let (kept, grown, free, charge_short) = put_two_granules(true);
    assert!(free > 0, "the arena's free bytes lie in single granules");
    assert!(
      !kept && grown == 0,
      "past the debt: kept {kept}, grown {grown}"
    );
    assert_eq!(charge_short, 0, "past the debt: settle_in had CHARGE_SHORT");
    let (kept, grown, _, charge_short) = put_two_granules(false);
    assert!(
      kept && grown > 0,
      "with no debt: kept {kept}, grown {grown}"
    );
    assert_eq!(charge_short, 0, "with no debt: settle_in had CHARGE_SHORT");
  }

  /// Shape: the granule objects the lent step lets go: past twice what the starved cut has left, so one slice ends it.
  const LENT_STEP_OBJECTS: usize = 256;

  /// Item 2's bound across a lend (main 02:14: the slice skipped while the shard's chunk store is lent, since a
  /// publication reads the shard's own store, a placeholder then). Do: on a shard whose pages are small, a cut of many
  /// pages in flight; inside one `vcs_store::lent_state` step, let [`LENT_STEP_OBJECTS`] granule objects go and close a
  /// borrow there (`content_holder::borrow_closed`); then close the outer borrow. Expect: nothing paid inside the lend,
  /// the cut still in flight there; the outer borrow's end paying for it, the cut ended, and the frees held after it
  /// within twice the cut's cost, the step's frees and a copy slice.
  #[test]
  fn a_lent_steps_frees_are_paid_at_its_outer_borrows_end() {
    let (inside, outside, (held, bound)) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(STARVED_PAGE));
      let outcome = lent_step_scene(state);
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      outcome
    });
    assert_eq!(
      inside,
      (0, false),
      "nothing paid inside the lend, the cut still in flight"
    );
    assert!(
      outside.0 > 0 && outside.1,
      "the outer borrow's end paid, the cut ended: {outside:?}"
    );
    assert!(
      held <= bound,
      "{held} bytes held after the outer borrow's end, past {bound}"
    );
  }

  /// What [`lent_step_scene`] read: the slices paid and whether the cut ended, inside the lend and after the outer
  /// borrow's end, then the frees held and their bound.
  type LentStepOutcome = ((u64, bool), (u64, bool), (u64, u64));

  /// [`a_lent_steps_frees_are_paid_at_its_outer_borrows_end`]'s scene: the slices paid and whether the cut ended, inside
  /// the lend and after the outer borrow's end; the frees held then, and their bound.
  fn lent_step_scene(state: &mut crate::state::ShardState) -> LentStepOutcome {
    let begun = starved_cut(state);
    let cost = state
      .image_encoder
      .in_flight_left(u64::try_from(STARVED_PAGE).unwrap());
    let objects = granule_objects(state, (ENTRIES, LENT_STEP_OBJECTS));
    let granule = state.store.content.arena().granule();
    let freed = u64::try_from(granule * LENT_STEP_OBJECTS).unwrap();
    let bound = 2 * cost + freed + state.config.copy_slice_bytes();
    let read = |state: &crate::state::ShardState| {
      let paid = state
        .refusals
        .get(crate::content_holder::IMAGE_CUT_PAID_SLICES)
        .copied()
        .unwrap_or(0);
      let now = state
        .image_encoder
        .cut_in_flight()
        .map(|(generation, _)| generation);
      (paid, begun.is_some() && now != begun)
    };
    let inside = crate::vcs_store::lent_state(state, |state| {
      let_go(state, &objects);
      crate::content_holder::borrow_closed(state);
      read(state)
    });
    crate::content_holder::borrow_closed(state);
    (
      inside,
      read(state),
      (crate::content_holder::held_now(state), bound),
    )
  }

  /// Item 2's typed answer (main's ruling of 2026-11-28 01:13: where the slice a borrow pays cannot end the cut, the
  /// let-go waits rather than freeing past the bound). Do: on a shard whose pages are small, a cut of many pages in
  /// flight; its catch-up publications refused (`content_holder::CATCH_UP_REFUSALS`); [`LENT_STEP_OBJECTS`] granule
  /// objects let go, past twice what the cut has left, and the borrow closed (`content_holder::borrow_closed`), whose
  /// slice encodes the cut and is refused its publication; then the refusals cleared and a borrow closed again. Expect:
  /// the elective let-gos paused once the publication is refused, the cut still in flight; the pause released once a
  /// borrow's slice publishes it. Failing first: never paused, the pause's lag counted in turns alone.
  #[test]
  fn a_paid_slice_refused_its_publication_pauses_the_let_gos_until_the_cut_commits() {
    let (refused, released) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(STARVED_PAGE));
      let begun = starved_cut(state);
      let objects = granule_objects(state, (ENTRIES, LENT_STEP_OBJECTS));
      crate::content_holder::CATCH_UP_REFUSALS.with(|refusals| refusals.set(u32::MAX));
      let_go(state, &objects);
      crate::content_holder::borrow_closed(state);
      let in_flight = |state: &crate::state::ShardState| {
        state
          .image_encoder
          .cut_in_flight()
          .map(|(generation, _)| generation)
          == begun
      };
      let refused = (crate::content_holder::image_paused(state), in_flight(state));
      crate::content_holder::CATCH_UP_REFUSALS.with(|refusals| refusals.set(0));
      crate::content_holder::borrow_closed(state);
      let released = (crate::content_holder::image_paused(state), in_flight(state));
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (refused, released)
    });
    assert_eq!(
      refused,
      (true, true),
      "paused, the cut still in flight, while its publication is refused"
    );
    assert_eq!(released, (false, false), "released once the cut committed");
  }

  /// [`a_cut_starved_of_its_catch_up_holds_its_frees_within_its_cost`]'s cut in flight: objects put and carried, every
  /// other one let go and published. Its generation.
  fn starved_cut(state: &mut crate::state::ShardState) -> Option<u64> {
    let ids = put_objects(state, (0, ENTRIES));
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    state.image_encoder.ask();
    crate::verbs::publish_shard(state).unwrap();
    let every_other: Vec<slates_vcs::ContentId> = ids.iter().step_by(2).copied().collect();
    let_go(state, &every_other);
    state.image_encoder.ask();
    crate::verbs::publish_shard(state).unwrap();
    state
      .image_encoder
      .cut_in_flight()
      .map(|(generation, _)| generation)
  }

  /// The starved scene: the most held at a borrow's end, the bound, and whether the cut in flight at its start ended.
  fn starved_scene(state: &mut crate::state::ShardState) -> (u64, u64, bool) {
    let begun = starved_cut(state);
    let cost = state
      .image_encoder
      .in_flight_left(u64::try_from(STARVED_PAGE).unwrap());
    let granule = state.store.content.arena().granule();
    let batch_bytes = u64::try_from(granule * STARVED_BATCH).unwrap();
    let bound = 2 * cost + 2 * batch_bytes + state.config.copy_slice_bytes();
    let mut kept = granule_objects(state, (ENTRIES, STARVED_BATCH));
    crate::content_holder::borrow_closed(state);
    let mut most = 0u64;
    for at in 1..=STARVED_BORROWS {
      let next = granule_objects(state, (ENTRIES + at * STARVED_BATCH, STARVED_BATCH));
      let_go(state, &kept);
      crate::content_holder::borrow_closed(state);
      kept = next;
      most = most.max(crate::content_holder::held_now(state));
    }
    let now = state
      .image_encoder
      .cut_in_flight()
      .map(|(generation, _)| generation);
    (most, bound, begun.is_some() && now != begun)
  }

  /// Derived: the times one step of a test's scene must fit in the watchdog's spin window. At load 33 the stretched
  /// cut's single step ran 3,507 ms of CPU against a 3,499 ms window, the daemon's watchdog ending the process, where
  /// alone it runs 1.4 s: contention stretched its CPU 2.5 times (main 2026-11-28 05:04). Four covers that stretch.
  const STEP_CPU_MARGIN: u64 = 4;
  /// Shape: the stretched cut's scene is sized at this many copy slices of the configured step budget a slice
  /// ([`stretched_slice`]): the live slice follows the shard's live step quantum (`DaemonConfig::copy_slice_bytes`,
  /// `slates_rt::futures::step_budget_ns`), which a loaded shard's overruns raise, so a loaded run's scene is this much
  /// larger. At this size the scene run as one step ran past the watchdog's window: 3,504 ms of CPU against 3,493, the
  /// daemon's process ended (2026-11-28, at load 76 to 120).
  const LOADED_SLICE_SCALE: u64 = 16;

  /// Shape: the batches [`a_stretched_cut`] can release, past the wakes its cut lasts at a copy slice each.
  const STRETCHED_BATCHES: usize = 16;

  /// Goal 93, A-930's cadence on the true held (main's 57k of 2026-11-27 20:41: a long cut held its window frees until
  /// it committed). Do: run [`a_stretched_cut`], four copy slices' worth of chunks freed before each wake of the cut's
  /// catch-up. Expect the most held at most twice what the cut really spent (copied and encoded) and a batch. Red on
  /// the tree with a wake held to a copy slice, as before (reverted, never kept): 2,887,680 bytes held over 15 wakes,
  /// the cut spending 797,914, a batch 192,512; now 389,120 over 5 wakes, the cut spending 750,734, a batch 77,824.
  #[test]
  fn a_cut_in_flight_keeps_its_held_frees_within_twice_what_it_spends() {
    let Stretched {
      most,
      cut,
      batch,
      wakes,
      step_cpu,
      window,
    } = a_stretched_cut();
    println!(
      "{most} bytes held at most over {wakes} wakes, the cut spending {cut}; a batch {batch} bytes; the most CPU one \
       step ran {step_cpu} ns against the watchdog's spin window {window} ns"
    );
    assert!(
      step_cpu.saturating_mul(STEP_CPU_MARGIN) <= window,
      "one step of the scene ran {step_cpu} ns of CPU, past a {STEP_CPU_MARGIN}th of the watchdog's window ({window} ns)"
    );
    assert!(cut > 0 && wakes > 0, "a cut was in flight, woken and spent");
    assert!(
      most <= 2 * cut + batch,
      "{most} bytes held while the cut was in flight, past twice what it spent ({cut}) and a batch ({batch})"
    );
  }

  /// Goal 93, the Aways append rule's encoding. Do: append generated entries to a page piece of generated entries, and
  /// to bytes no page wrote. Expect the appended piece byte for byte the whole encoding of both, only the appended
  /// entries' bytes counted encoded ([`encoded_bytes`]), and the foreign bytes refused.
  #[test]
  fn an_appended_page_piece_is_the_whole_encoding_of_its_entries() {
    let entries: Vec<Entry> = (0..40)
      .map(|at| entry(at, usize::try_from(at % 9).unwrap()))
      .collect();
    for split in [0, 1, 17, 40] {
      let (committed, appended) = entries.split_at(split);
      let piece = encode_page(committed);
      let before = encoded_bytes();
      let bytes = append_page(&piece, appended).unwrap();
      assert_eq!(
        encoded_bytes() - before,
        u64::try_from(bytes_of(appended)).unwrap(),
        "only the appended entries encoded"
      );
      assert_eq!(bytes, encode_page(&entries), "split at {split}");
    }
    let mut foreign = encode_page(&entries);
    foreign[0] = PAGE_VERSION.wrapping_add(1);
    assert!(append_page(&foreign, &entries).is_none());
    assert!(append_page(&[], &entries).is_none());
  }

  /// Shape: how many objects the paged-image tests let go and note: enough that one piece an entry is thousands.
  const ENTRIES: usize = 3_000;

  /// Puts `count` distinct one-window objects in the shard's content store and lets each go landed, then notes a landed
  /// record for each: the shard's windows let go and their records, as a whole-history push leaves them.
  fn let_go_and_note(
    state: &mut crate::state::ShardState,
    (from, count): (usize, usize),
  ) -> Vec<slates_vcs::ContentId> {
    let window = state.store.content.chunk_bytes();
    state.vcs_stores.content_made(window).unwrap();
    let texts: Vec<Vec<u8>> = (from..from + count)
      .map(|at| format!("a text let go once its segment landed, number {at}\n").into_bytes())
      .collect();
    let need: u64 = texts.iter().map(|text| text.len() as u64).sum();
    let ids: Vec<slates_vcs::ContentId> = crate::vcs_store::within_budget(state, need, |stores| {
      let content = stores.content_mut().unwrap();
      texts
        .iter()
        .map(|text| {
          let id = content.put_object(text).unwrap();
          assert!(content.mark_landed(&id));
          content.let_go_landed(&id, None).unwrap();
          id
        })
        .collect()
    });
    for (at, id) in ids.iter().enumerate() {
      crate::vcs_store::homes::note_landed(
        *id,
        crate::vcs_store::homes::Landed::Pack(crate::vcs_store::homes::LandedAt {
          pack: *id,
          len: 1 << 20,
          offset: u64::try_from(at).unwrap(),
        }),
      );
    }
    ids
  }

  /// Shape: the page a loaded machine's copy slice can come to, pinned (w-perf's probe of 2026-11-23: the derived page
  /// was 15,959 bytes, a step quantum of 28,452 ns; at 2,048 bytes the checkpoint carried 386 pieces, past the
  /// `ENTRIES / 10` an earlier bound held it to, which failed so once under a load average of 70 to 80).
  const LOADED_PAGE: usize = 2_048;

  /// Derived: a page splits only past the page size, so the two halves of every split hold more than a page between
  /// them, and over identities' coordinates (BLAKE3, uniform) a family's pages hold half a page or more on the mean. So a
  /// family's pages are at most twice its bytes over the page size, and one for a family of less than a page. Measured
  /// on the Studio, 2026-11-23: 1.43 to 1.47 times, at pages of 15,959, 4,096 and 2,048 bytes.
  const PAGES_A_PAGE_OF_BYTES: usize = 2;

  /// A-870 piece 1 (main 01a20182's rulings of 2026-11-22 ~22:10 and ~22:30; arena-4: 138,989 windows let go and as
  /// many landed records, one image piece each). Do: on a shard, let [`ENTRIES`] one-window objects go landed and note a
  /// landed record for each; take the shard's checkpoint image; read it back as a restore does; once at the shard's own
  /// page size and once at [`LOADED_PAGE`]. Expect, at each: the pieces not pages far fewer than the entries (a tenth at
  /// most); the page pieces within [`PAGES_A_PAGE_OF_BYTES`] times their bytes over the page size the encoder planned
  /// by, plus one a family; and every window let go and every record read back. The page size is the machine's copy
  /// slice, which load shrinks, so the bound is the encoder's own measure, never a count fixed against the wall clock.
  /// Failing first: one piece an entry, twice [`ENTRIES`] pieces.
  #[test]
  fn a_checkpoint_carries_many_entries_in_few_pieces_and_restores_them_whole() {
    for pinned in [0, LOADED_PAGE] {
      let (pieces, (paged, paged_bytes), page, aways, landed) =
        crate::daemon::audit_on_shard(move |state| {
          crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(pinned));
          let _ = let_go_and_note(state, (0, ENTRIES));
          // Since piece 2 a checkpoint carries the encoder's cut once its turns have caught up, else the committed one.
          crate::content_holder::image_drain(state);
          // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
          state.image_encoder.ask();
          while !crate::content_holder::image_turn(state).caught_up {}
          let image = crate::content_holder::held_image(state);
          let page = crate::content_holder::image_page_bytes(state);
          crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
          let held = crate::content_holder::split_held(&image).unwrap();
          (
            image.len(),
            crate::content_holder::page_pieces_of(&image),
            page,
            held.aways.len(),
            held.landed.len(),
          )
        });
      println!(
        "checkpoint at a page of {page} bytes: {pieces} pieces, {paged} of them pages of {paged_bytes} bytes"
      );
      assert!(
        pieces - paged <= ENTRIES / 10,
        "{} pieces not pages carry {} entries",
        pieces - paged,
        2 * ENTRIES
      );
      let bound = PAGES_A_PAGE_OF_BYTES * paged_bytes.div_ceil(page) + Family::ALL.len();
      assert!(
        paged <= bound,
        "{paged} pages of {paged_bytes} bytes at a page of {page}, past {bound}"
      );
      assert_eq!((aways, landed), (ENTRIES, ENTRIES), "every entry read back");
    }
  }

  /// A-870 piece 1. Do: on a shard whose pages are small ([`crate::content_holder::TEST_PAGE_BYTES`]), let many objects
  /// go and note them, publish a checkpoint (pages planned afresh), then a delta for one window brought back and one more
  /// let go, then a delta for many more let go; fold each delta over the checkpoint as recovery does. Expect: the one-
  /// change delta carrying at most two pages of each family it touches, never one an entry; the mass delta splitting
  /// pages, each page within twice the page size; and the folded image, read entry by entry, the shard's own after
  /// every step, so a page split or re-encoded never loses or doubles an entry.
  #[test]
  fn a_delta_re_encodes_only_its_changes_pages_and_folds_to_the_shards_image() {
    const PAGE: usize = 4096;
    let outcome = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let mut outcome: Vec<String> = Vec::new();
      // Since piece 2 the encoder re-encodes the dirty pages a turn at a time: each publication here follows its
      // turns to the end, so it carries the cut of that moment.
      let encode_up = |state: &mut crate::state::ShardState| {
        crate::content_holder::image_drain(state);
        // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
        state.image_encoder.ask();
        while !crate::content_holder::image_turn(state).caught_up {}
      };
      let ids = let_go_and_note(state, (0, ENTRIES));
      encode_up(state);
      let (image, carried) = crate::content_holder::held_image_paged(state);
      assert!(carried, "the checkpoint carries the encoder's cut");
      let mut journal: BTreeMap<_, _> = image
        .iter()
        .map(|piece| (piece.key, piece.bytes.clone()))
        .collect();
      crate::content_holder::held_committed(state, crate::content_holder::whole_of(&image), true);
      crate::content_holder::image_committed(state, carried);
      let agrees =
        |journal: &BTreeMap<[u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], Vec<u8>>,
         state: &crate::state::ShardState| {
          let folded: Vec<slates_vfs::recover::HeldPiece> = journal
            .iter()
            .map(|(key, bytes)| slates_vfs::recover::HeldPiece {
              key: *key,
              bytes: bytes.clone(),
            })
            .collect();
          crate::content_holder::expanded(&folded)
            == crate::content_holder::expanded(&crate::content_holder::held_image(state))
        };
      // One window brought back, one more let go.
      let bytes = format!("a text let go once its segment landed, number {}\n", 7).into_bytes();
      crate::vcs_store::within_budget(state, 64, |stores| {
        stores
          .content_mut()
          .unwrap()
          .bring_back(&ids[7], &bytes)
          .unwrap();
      });
      let _ = let_go_and_note(state, (ENTRIES, 1));
      let mut deltas = Vec::new();
      for step in ["one change", "many changes"] {
        if step == "many changes" {
          let _ = let_go_and_note(state, (ENTRIES + 1, ENTRIES));
        }
        encode_up(state);
        let changes = crate::content_holder::held_changes_carried(state);
        assert!(
          changes.image_carried,
          "{step}: the delta carries the encoder's cut"
        );
        let paged: Vec<&slates_vfs::recover::HeldPiece> = changes
          .put
          .iter()
          .filter(|piece| crate::content_holder::page_family(&piece.key).is_some())
          .collect();
        for piece in &paged {
          let entries = decode_page(&piece.bytes).unwrap();
          let bytes: usize = entries
            .iter()
            .map(|(_, bytes)| ENTRY_HEAD + bytes.len())
            .sum();
          if bytes > 2 * PAGE && entries.len() > 1 {
            outcome.push(format!(
              "{step}: a page of {bytes} bytes past twice the page size"
            ));
          }
        }
        deltas.push(paged.len());
        for piece in &changes.put {
          journal.insert(piece.key, piece.bytes.clone());
        }
        for key in &changes.removed {
          journal.remove(key);
        }
        crate::content_holder::held_committed(state, changes.whole, false);
        crate::content_holder::image_committed(state, changes.image_carried);
        if !agrees(&journal, state) {
          outcome.push(format!("{step}: the folded image is not the shard's"));
        }
      }
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (outcome, deltas)
    });
    let (outcome, deltas) = outcome;
    assert!(outcome.is_empty(), "{outcome:#?}");
    // The one-change delta: the aways' page for the window back, its page for the one let go, and the landed
    // records' page: a handful, never thousands.
    assert!(
      deltas[0] <= 6,
      "the one-change delta carried {} pages",
      deltas[0]
    );
    assert!(
      deltas[1] > deltas[0],
      "the mass delta split pages: {deltas:?}"
    );
  }

  /// The page pieces of `family` in `image`.
  fn family_pages(image: &[slates_vfs::recover::HeldPiece], family: Family) -> usize {
    image
      .iter()
      .filter(|piece| crate::content_holder::page_family(&piece.key) == Some(family))
      .count()
  }

  /// The bytes of `family`'s page pieces in `image`: what its entries take in the image.
  fn family_bytes(image: &[slates_vfs::recover::HeldPiece], family: Family) -> u64 {
    image
      .iter()
      .filter(|piece| crate::content_holder::page_family(&piece.key) == Some(family))
      .map(|piece| u64::try_from(piece.bytes.len()).unwrap())
      .sum()
  }

  /// Publishes the shard's image as a delta after encoding its cut to the end, and commits it, as the shard's
  /// publication does once its catch-up ends.
  fn publish_up(state: &mut crate::state::ShardState) {
    publish_up_counted(state);
  }

  /// The encoder's work as the shard counts it: bytes encoded (with splits' reads), copied from committed pieces, its
  /// cuts and its turns.
  fn image_work(state: &crate::state::ShardState) -> [u64; 4] {
    [
      crate::content_holder::IMAGE_ENCODED_BYTES,
      crate::content_holder::IMAGE_COPIED_BYTES,
      crate::content_holder::IMAGE_CUTS,
      crate::content_holder::IMAGE_TURNS,
    ]
    .map(|name| state.refusals.get(name).copied().unwrap_or(0))
  }

  /// Prints the encoder's work since `before` ([`image_work`]), as `test` ran it.
  fn print_image_work(test: &str, state: &crate::state::ShardState, before: [u64; 4]) {
    let now = image_work(state);
    let [encoded, copied, cuts, turns] = [0, 1, 2, 3].map(|at| now[at].saturating_sub(before[at]));
    println!(
      "{test}: the encoder encoded {encoded} bytes in all and copied {copied} from committed pieces, over {cuts} cuts \
       and {turns} turns"
    );
  }

  /// [`publish_up`]'s body.
  fn publish_up_counted(state: &mut crate::state::ShardState) {
    crate::content_holder::image_drain(state);
    // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    let changes = crate::content_holder::held_changes_carried(state);
    assert!(changes.image_carried, "the delta carries the encoder's cut");
    crate::content_holder::held_committed(state, changes.whole, false);
    crate::content_holder::image_committed(state, changes.image_carried);
  }

  /// Goal 93, the Aways append rule (main's ruling of 2026-11-25 on the 57k churn: 43,141,224 of a push's 74,340,245
  /// image bytes were the Aways family, a few thousand short entries). Do: on a shard whose pages are small
  /// ([`crate::content_holder::TEST_PAGE_BYTES`]), let objects go and publish a checkpoint; then let one more go and
  /// publish, [`APPENDS`] times, as a push's let-goes and its publications interleave; read the Aways family's encoded
  /// bytes ([`crate::content_holder::IMAGE_FAMILY_ENCODED_BYTES`], the counter the churn run reads) and the family's
  /// bytes in the image before and after. Expect the bytes encoded for the Aways family at most what the appended
  /// entries take in the image plus one page: a let-go's number is past every number before it, so a publication encodes
  /// the entries past the committed piece's last and nothing of the piece again. Red before: every publication
  /// re-encoded the tail page whole.
  #[test]
  fn a_push_of_let_goes_encodes_its_aways_appended_not_the_tail_again_each_publication() {
    const PAGE: usize = 4096;
    /// Shape: the let-goes published one at a time, enough that the tail page fills and splits.
    const APPENDS: usize = 600;
    let (encoded, appended, pages) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let counted = |state: &crate::state::ShardState| {
        let name = crate::content_holder::IMAGE_FAMILY_ENCODED_BYTES[Family::Aways.index()];
        state.refusals.get(name).copied().unwrap_or(0)
      };
      let _ = let_go_and_note(state, (0, ENTRIES / 10));
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      let (image, carried) = crate::content_holder::held_image_paged(state);
      crate::content_holder::held_committed(state, crate::content_holder::whole_of(&image), true);
      crate::content_holder::image_committed(state, carried);
      let held = crate::content_holder::held_image(state);
      let work = image_work(state);
      let before = (
        counted(state),
        family_bytes(&held, Family::Aways),
        family_pages(&held, Family::Aways),
      );
      for at in 0..APPENDS {
        let _ = let_go_and_note(state, (ENTRIES / 10 + at, 1));
        publish_up(state);
      }
      let image = crate::content_holder::held_image(state);
      let after = family_bytes(&image, Family::Aways);
      // The oracle: the image holds the shard's entries now, each page piece the bytes a whole encoding of its entries
      // makes, so an appended piece is one no re-encoding would tell apart.
      assert_eq!(
        crate::content_holder::paged_entries_of(&image),
        crate::content_holder::paged_entries_now(state),
        "the image holds the shard's entries"
      );
      for piece in image
        .iter()
        .filter(|piece| crate::content_holder::page_family(&piece.key).is_some())
      {
        let entries: Vec<Entry> = decode_page(&piece.bytes)
          .unwrap()
          .into_iter()
          .map(|(key, bytes)| (0, key, EntryBytes::owned(bytes)))
          .collect();
        assert_eq!(
          encode_page(&entries),
          piece.bytes,
          "a page piece as a whole encoding makes it"
        );
      }
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      let pages = (before.2, family_pages(&image, Family::Aways));
      print_image_work("aways", state, work);
      (
        counted(state).saturating_sub(before.0),
        after.saturating_sub(before.1),
        pages,
      )
    });
    let publications = APPENDS;
    println!(
      "aways: {encoded} bytes encoded over {publications} publications, {appended} bytes appended, a page of {PAGE}, \
       its pages {} then {}",
      pages.0, pages.1
    );
    assert!(
      encoded <= appended + u64::try_from(PAGE).unwrap(),
      "{publications} publications encoded {encoded} aways bytes for {appended} appended, past a page more"
    );
  }

  /// A-870 piece 2 (main 01a20182's ruling of 2026-11-23: the encoding moves off the publication's step, the image a cut
  /// of one moment; F2's of 15:47: a page a gap left read a cap at a time). Do: on a shard whose pages are small
  /// ([`crate::content_holder::TEST_PAGE_BYTES`]), let many objects go and note them, publish (`verbs::publish_shard`:
  /// every family's first page, its directory empty, is a page of every coordinate), then let as many more go, publish
  /// once and run the catch-up's steps as its task does (`content_holder::image_catch_up_step`: a turn, and once the cut
  /// is encoded its publication), reading the bytes each step encodes ([`encoded_bytes`]) and the bytes its splits read
  /// and did not keep, and after each publication the shard's committed image back as a restart would. Expect: no
  /// step encodes past three page sizes (a turn's slice and the one page that crosses it); none discards
  /// past the read's cap and an entry (twice a page: what a split visited and did not keep); pages split (the capped read
  /// ran); and within a bounded number of publications the committed image equals the shard's entries now, entry by
  /// entry. Failing first: the publication after the mass let-go encoded every dirty page in its one step; then (F2) a
  /// family's first page, its every entry, in one turn (327,620 bytes at a 4,096-byte page), unseen before because the
  /// check compared the journal with the encoder's committed cut, which it always equals while a cut is in flight.
  #[test]
  fn a_publication_encodes_at_most_a_slice_in_its_step_and_its_cuts_catch_up() {
    const PAGE: usize = 4096;
    /// Shape: the most bytes an entry here takes in a page (a landed record's piece: its key, length and bytes).
    const ENTRY: usize = 256;
    let (longest, discarded, split, caught_up) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let counted = |state: &crate::state::ShardState, name: &str| {
        state.refusals.get(name).copied().unwrap_or(0)
      };
      let _ = let_go_and_note(state, (0, ENTRIES));
      state.image_encoder.ask();
      let _ = crate::verbs::publish_shard(state);
      let _ = let_go_and_note(state, (ENTRIES, ENTRIES));
      state.image_encoder.ask();
      let _ = crate::verbs::publish_shard(state);
      let mut longest = 0u64;
      let mut discarded = 0u64;
      let mut caught_up = None;
      for at in 0..(4 * ENTRIES) {
        let before = encoded_bytes();
        let dropped = counted(state, crate::content_holder::IMAGE_SPLIT_DISCARDED_BYTES);
        let (ended, _) = crate::content_holder::image_catch_up_step(state);
        longest = longest.max(encoded_bytes().saturating_sub(before));
        discarded = discarded.max(
          counted(state, crate::content_holder::IMAGE_SPLIT_DISCARDED_BYTES)
            .saturating_sub(dropped),
        );
        if !ended {
          continue;
        }
        let committed = crate::verbs::committed_held(state)
          .map(|held| crate::content_holder::paged_entries_of(&held));
        if committed == Some(crate::content_holder::paged_entries_now(state)) {
          caught_up = Some(at);
          break;
        }
      }
      let split = counted(state, crate::content_holder::IMAGE_PAGES_SPLIT);
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (longest, discarded, split, caught_up)
    });
    assert!(
      longest <= u64::try_from(3 * PAGE).unwrap(),
      "a step encoded {longest} bytes at a {PAGE}-byte page"
    );
    assert!(
      discarded <= u64::try_from(2 * PAGE + ENTRY).unwrap(),
      "a step's splits read and dropped {discarded} bytes, past the read's cap and an entry"
    );
    assert!(split > 0, "no page split: the capped read never ran");
    assert!(
      caught_up.is_some(),
      "the committed image caught up with the shard's entries"
    );
  }

  /// A-870 piece 2, the pause's wake (w-git's catch: a let-go task that ends while packs are queued strands them, so a
  /// paused task waits instead). Do: owe a publication and run turns past its bound; register one task's waker twice;
  /// commit a publication that carried the committed cut again, then one that carried the encoder's. Expect: paused past
  /// the bound, the waker kept once, nothing woken by the older cut's publication, and the task woken once, the pause
  /// ended and no waker kept, by the one that carried the encoder's cut.
  #[test]
  fn a_paused_encoder_wakes_its_waiting_tasks_at_the_publication_that_carries_its_cut() {
    struct Count(std::sync::atomic::AtomicUsize);
    // D-8 test harness: `std::task::Wake` takes `Arc<Self>` by signature; its two owners are this test, which reads
    // the count, and the `Waker` the encoder keeps while it waits.
    #[allow(clippy::disallowed_types)]
    impl std::task::Wake for Count {
      fn wake(self: std::sync::Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      }
    }
    // D-8 test harness, as above: the `Waker` is made from an `Arc` of the count.
    #[allow(clippy::disallowed_types)]
    let count = std::sync::Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
    let waker = std::task::Waker::from(count.clone());
    let woken = || count.0.load(std::sync::atomic::Ordering::Relaxed);
    let mut encoder = Encoder::default();
    let _ = encoder.skipped();
    let (_, _, owed) = encoder.progress();
    let (_, bound) = owed.expect("owed");
    assert!(!encoder.paused(), "paused within its bound");
    encoder.turns += bound + 1;
    assert!(encoder.paused(), "not paused past its bound");
    encoder.wait(&waker);
    encoder.wait(&waker);
    assert_eq!(encoder.waiting.len(), 1, "a task's waker kept once");
    encoder.committed(false);
    assert_eq!(woken(), 0, "woken by a publication of the older cut");
    assert!(encoder.paused());
    encoder.committed(true);
    assert_eq!(woken(), 1, "the task woken once");
    assert!(!encoder.paused() && encoder.waiting.is_empty());
  }

  /// Puts `count` distinct one-window objects in the shard's content store, numbered from `from`: their identities, in
  /// the order put (each window's handle the next).
  fn put_objects(
    state: &mut crate::state::ShardState,
    (from, count): (usize, usize),
  ) -> Vec<slates_vcs::ContentId> {
    let window = state.store.content.chunk_bytes();
    state.vcs_stores.content_made(window).unwrap();
    let texts: Vec<Vec<u8>> = (from..from + count)
      .map(|at| format!("a text kept in the shard's store, number {at}\n").into_bytes())
      .collect();
    let need: u64 = texts.iter().map(|text| text.len() as u64).sum();
    crate::vcs_store::within_budget(state, need, |stores| {
      let content = stores.content_mut().unwrap();
      texts
        .iter()
        .map(|text| content.put_object(text).unwrap())
        .collect()
    })
  }

  /// Lets the objects `ids` go landed, their windows given back.
  fn let_go(state: &mut crate::state::ShardState, ids: &[slates_vcs::ContentId]) {
    crate::vcs_store::within_budget(state, 0, |stores| {
      let content = stores.content_mut().unwrap();
      for id in ids {
        assert!(content.mark_landed(id));
        content.let_go_landed(id, None).unwrap();
      }
    });
  }

  /// A-870 piece 2, F2 (main 01a20182's ruling of 2026-11-23: the red on the property that matters). Do: on a shard whose
  /// pages are small, put [`ENTRIES`] objects and carry them; let go every hundredth and the third-last, so a cut's
  /// windows pages run from the first to the last, dozens of them; begin the cut with one turn, which encodes its first
  /// page in the encoder's order (by depth, then start: the widest, the last objects') and few more; note the shard's
  /// entries then; let go an object of the page the hundredth-but-one lies in (the 2,900th's), which the cut has not yet
  /// encoded; turn until the cut is
  /// encoded and publish. Expect: the committed image equal, entry for entry, to the shard's entries at the cut; the
  /// window let go after it placed in the windows page and not in the aways page, as at the cut (the two pages agree);
  /// an old value kept (the pre-image path ran). Its slab stays held by the windows still in it, so no chunk is freed
  /// here: the oracle holds the frees a cut holds.
  /// Failing first (each store's hook turned off): its page encoded after the let-go names the window nowhere,
  /// placed nor let go, an image of two moments.
  #[test]
  fn a_window_let_go_while_its_cut_is_encoded_leaves_the_carried_image_one_moment() {
    const PAGE: usize = 4096;
    let outcome = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let ids = put_objects(state, (0, ENTRIES));
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let counted = |state: &crate::state::ShardState, name: &str| {
        state.refusals.get(name).copied().unwrap_or(0)
      };
      /// Shape: an object in the page of the last hundredth let go, among the narrow pages the cut encodes after its
      /// first.
      const GONE: usize = 2_905;
      let gone = ids[GONE];
      let mut spread: Vec<slates_vcs::ContentId> = ids.iter().step_by(100).copied().collect();
      spread.push(ids[ENTRIES - 3]);
      let_go(state, &spread);
      let turned = crate::content_holder::image_turn(state);
      let in_flight = state.image_encoder.cut_in_flight().is_some();
      let windows_pages = state.image_encoder.cut_in_flight().map_or(0, |(_, pages)| {
        pages
          .iter()
          .filter(|(family, _)| *family == Family::Windows)
          .count()
      });
      let left = state.image_encoder.progress().1;
      let at_cut = crate::content_holder::paged_entries_now(state);
      let old = counted(state, crate::content_holder::IMAGE_CUT_PREIMAGES_OLD);
      let_go(state, &[gone]);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let restored =
        crate::content_holder::paged_entries_of(&crate::verbs::committed_held(state).unwrap());
      let placed = crate::content_holder::window_blocks(&restored)
        .iter()
        .any(|(identity, ..)| *identity == gone);
      let away = crate::content_holder::aways_among(&restored).contains(&gone);
      let kept_old = counted(state, crate::content_holder::IMAGE_CUT_PREIMAGES_OLD) - old;
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (
        (turned.caught_up, in_flight),
        restored == at_cut,
        (placed, away),
        (kept_old, windows_pages, left),
      )
    });
    let ((caught_up, in_flight), one_moment, (placed, away), (kept_old, windows_pages, left)) =
      outcome;
    assert!(
      !caught_up && in_flight,
      "the cut's first turn left a page to encode"
    );
    assert!(one_moment, "the committed image is the shard's at the cut");
    assert!(
      placed && !away,
      "the window let go after the cut is placed and not let go, as at the cut (placed {placed}, away {away})"
    );
    assert!(
      kept_old > 0,
      "an old value kept (the cut's windows pages {windows_pages}, pages left after its first turn {left})"
    );
  }

  /// Shape: the pages of the directory the copy test's encoder holds: a family's pages after a large push (about 20,000
  /// at a 4,096-byte page for 65,536 objects' windows).
  const DIRECTORY_PAGES: u64 = 10_000;

  /// A-870 F2, a turn's and a drain's work against a family's size (CI's macOS debug runs, 2026-11-23: a third of the
  /// catch-up's time measured in its begin and drain). Do: hold a directory of [`DIRECTORY_PAGES`] pages in an encoder,
  /// mark one coordinate dirty, begin a cut and run a turn. Expect: no page of the directory copied. Failing first: the
  /// mark and the turn each copied the family's directory whole (`Directories::of`), a family's size of work a turn.
  #[test]
  fn a_turn_and_a_drain_copy_no_directory_however_many_pages_it_holds() {
    const DEPTH: u8 = 14;
    let pages: Vec<((Family, Page), Vec<u8>)> = (0..DIRECTORY_PAGES)
      .map(|at| {
        let page = Page {
          depth: DEPTH,
          start: at << (64 - u32::from(DEPTH)),
        };
        ((Family::Windows, page), Vec::new())
      })
      .collect();
    let mut encoder = Encoder::restored(pages);
    let coordinate = 5u64 << (64 - u32::from(DEPTH));
    DIRECTORY_PAGES_COPIED.with(|copied| copied.set(0));
    encoder.mark(Family::Windows, [coordinate]);
    assert!(encoder.begin(1).is_some(), "a cut of the dirty page begun");
    let mut encoded = Vec::new();
    let turned = encoder.turn(
      (4096, 4096),
      (
        &|_, _, _, out| {
          out.push(entry(coordinate, 10));
          None
        },
        &entry_coordinate,
      ),
      &mut encoded,
    );
    assert!(turned.caught_up, "the cut's one page encoded");
    let copied = DIRECTORY_PAGES_COPIED.with(core::cell::Cell::get);
    assert_eq!(
      copied, 0,
      "the mark and the turn copied {copied} directory pages"
    );
  }

  /// Goal 93 (main's ruling of 2026-11-25 on the image's publication churn: at 2,000 changesets about 65% of a push's
  /// allocations were its publications, a re-encoded page read a buffer of entries and a heap buffer an entry). Do: on a
  /// shard whose pages are small, put [`ENTRIES`] objects, carry them, and publish; let every tenth go landed (its
  /// windows' pages and its aways' dirtied); encode the cut whole. Expect the heap bytes its reads allocated
  /// (`vcs_store.image.read_allocated_bytes`) at most the bytes it encoded (`vcs_store.image.encoded_bytes`): the windows'
  /// pieces each a buffer of their own, read out of the arena, and nothing beside them, the entries inline and their
  /// buffer the encoder's, grown once. Red before: a buffer an entry and a buffer a read, past the bytes encoded.
  #[test]
  fn a_re_encoded_page_allocates_no_more_than_it_encodes() {
    const PAGE: usize = 4096;
    let (allocated, encoded) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let ids = put_objects(state, (0, ENTRIES));
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let counted = |state: &crate::state::ShardState, name: &str| {
        state.refusals.get(name).copied().unwrap_or(0)
      };
      let spread: Vec<slates_vcs::ContentId> = ids.iter().step_by(10).copied().collect();
      let_go(state, &spread);
      let allocated = counted(state, crate::content_holder::IMAGE_READ_ALLOCATED_BYTES);
      let encoded = counted(state, crate::content_holder::IMAGE_ENCODED_BYTES);
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      let allocated = counted(state, crate::content_holder::IMAGE_READ_ALLOCATED_BYTES) - allocated;
      let encoded = counted(state, crate::content_holder::IMAGE_ENCODED_BYTES) - encoded;
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (allocated, encoded)
    });
    println!(
      "image_pages: a cut of let-goes encoded {encoded} B, its reads allocated {allocated} B"
    );
    assert!(encoded > 0, "pages re-encoded");
    assert!(
      allocated <= encoded,
      "the reads allocated {allocated} B for {encoded} B encoded"
    );
  }

  /// Shape: the objects a push lets go in the let-go-order test, against the [`ENTRIES`] halved the store holds let go:
  /// far fewer than the aways' pages.
  const PUSH_LET_GOES: usize = 20;

  /// The bytes the image's turns have encoded of `family`'s pages ([`crate::content_holder::IMAGE_FAMILY_ENCODED_BYTES`]).
  fn encoded_of(state: &crate::state::ShardState, family: Family) -> u64 {
    crate::content_holder::IMAGE_FAMILY_ENCODED_BYTES
      .get(family.index())
      .and_then(|name| state.refusals.get(*name).copied())
      .unwrap_or(0)
  }

  /// Goal 93, A-923 (main's churn ruling (b) of 2026-11-25: at 57k the Aways family's cut reads and page encodes were
  /// about 4.3 GB of a push's 26.55 GB of system allocations). Do: on a shard whose pages are small, put [`ENTRIES`]
  /// objects, carry them and publish; let every second go landed (half the objects away, over many pages of the Aways
  /// family) and publish; then, as a push would, let [`PUSH_LET_GOES`] more go, spread through the objects, and encode
  /// the cut. Expect the Aways family's bytes re-encoded for the push within two pages and the push's own entries: its
  /// let-gos lie together at the family's tail, whatever the aways held before. Red before: each let-go's identity in
  /// another page, every one of them re-encoded whole.
  #[test]
  fn a_pushs_let_goes_re_encode_the_aways_pages_they_fill_not_every_page_of_the_aways_held() {
    const PAGE: usize = 4096;
    let (held, pushed) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let ids = put_objects(state, (0, ENTRIES));
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let halved: Vec<slates_vcs::ContentId> = ids.iter().step_by(2).copied().collect();
      let_go(state, &halved);
      let before = encoded_of(state, Family::Aways);
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let held = encoded_of(state, Family::Aways) - before;
      let spread = ENTRIES / PUSH_LET_GOES;
      let pushed: Vec<slates_vcs::ContentId> =
        ids.iter().skip(1).step_by(spread).copied().collect();
      let_go(state, &pushed);
      let before = encoded_of(state, Family::Aways);
      crate::content_holder::image_drain(state);
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      let pushed = encoded_of(state, Family::Aways) - before;
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (held, pushed)
    });
    // An away's entry: its head and its bytes (an identity, a length and its let-go number).
    let entry = (ENTRY_HEAD + slates_vcs::content::IDENTITY_BYTES + 2 * size_of::<u64>()) as u64;
    let bound = 2 * PAGE as u64 + PUSH_LET_GOES as u64 * entry;
    println!(
      "image_pages: the aways held encoded {held} B; a push of {PUSH_LET_GOES} let-goes re-encoded {pushed} B of them (bound {bound} B)"
    );
    assert!(
      held > bound,
      "the aways held span more than the bound: {held} B"
    );
    assert!(
      pushed <= bound,
      "a push of {PUSH_LET_GOES} let-goes re-encoded {pushed} B of the aways, past two pages and its own entries, {bound} B"
    );
  }

  /// Shape: the entries a page of one coordinate holds in the scratch-bound test: far past what a capped read takes.
  const ONE_COORDINATE_ENTRIES: usize = 4_096;

  /// Goal 93 (w-shared's review of the encoder's lent buffer, main's ruling of 2026-11-25: its bound must hold). Do: on
  /// an encoder whose one page is a page of one coordinate, its family's [`ONE_COORDINATE_ENTRIES`] entries all there,
  /// dirty that coordinate and turn once at a small page: the capped read stops at its cap, so the page is read whole,
  /// past the cap. Expect the page encoded whole, and the buffer the encoder keeps after the turn no larger than a capped
  /// read's (a cap's bytes in entries and the one crossing it, the vector's own doubling aside). Red before: it kept
  /// the whole read's room, every entry of the coordinate's.
  #[test]
  fn a_whole_read_of_a_page_of_one_coordinate_leaves_the_encoders_buffer_a_capped_reads() {
    const PAGE: usize = 1024;
    const ENTRY: usize = 40;
    let coordinate = 77u64;
    let page = Page {
      depth: DEEPEST,
      start: coordinate,
    };
    let mut encoder = Encoder::restored(vec![((Family::Aways, page), Vec::new())]);
    encoder.mark(Family::Aways, [coordinate]);
    assert!(encoder.begin(1).is_some(), "a cut of the page begun");
    let mut encoded = Vec::new();
    let turned = encoder.turn(
      (usize::MAX, PAGE),
      (
        &|_, _, cap, out| {
          let mut read = 0usize;
          for _ in 0..ONE_COORDINATE_ENTRIES {
            if read > cap {
              return Some(coordinate);
            }
            out.push(entry(coordinate, ENTRY));
            read += ENTRY_HEAD + ENTRY;
          }
          None
        },
        &entry_coordinate,
      ),
      &mut encoded,
    );
    let capped = Encoder::read_cap(PAGE) / (ENTRY_HEAD + ENTRY) + 1;
    let kept = encoder.scratch_capacity();
    println!(
      "image_pages: a page of one coordinate, {ONE_COORDINATE_ENTRIES} entries, read whole: the buffer kept {kept} entries' room (a capped read {capped})"
    );
    assert!(turned.caught_up, "the page encoded whole");
    assert!(
      kept <= 2 * capped,
      "the buffer kept {kept} entries' room, past a capped read's {capped}"
    );
  }

  /// Shape: the objects a fresh shard keeps before its first cut in the chase test: a windows gap page of many entries.
  const CHASE_BACKLOG: usize = 2_000;
  /// Shape: the objects put between two of the chase test's turns, each a window at the end of the handle space: more
  /// than one capped read of its small page visits.
  const CHASE_PUTS_A_TURN: usize = 64;

  /// A-870 F2 against a dirtier at the frozen range's end (main 01a20182, 2026-11-23 22:09: CI's macOS debug runs red
  /// 4 of 10, about 1,021 pages split each, the cut never carried). Do: on a fresh shard whose pages are small, keep
  /// [`CHASE_BACKLOG`] objects (the windows family's first page a gap page, every coordinate on), begin a cut; then, a
  /// turn at a time, put [`CHASE_PUTS_A_TURN`] fresh objects (windows whose handles land at the end of that frozen page)
  /// and run a turn. Expect: the cut wholly encoded within its bound (twice its bytes over the page size, plus a page a
  /// depth for its splits), whatever is put meanwhile. A guard, not a red: written for the suspicion that the capped
  /// read, visiting every handle put after the cut, would chase the frozen page's tail forever; it passed before any
  /// change (21.9 s, debug), since handles are dense integers and a page of width w holds at most w of them, so a read
  /// finishes each page in bounded visits. CI's macOS debug reds were the catch-up's throughput instead
  /// ([`a_turn_and_a_drain_copy_no_directory_however_many_pages_it_holds`]).
  #[test]
  fn a_cut_is_encoded_while_every_turn_puts_windows_at_its_frozen_pages_end() {
    const PAGE: usize = 512;
    let (done, turns, bound) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let _ = put_objects(state, (0, CHASE_BACKLOG));
      let bytes: usize = crate::content_holder::paged_entries_placed(state)
        .iter()
        .map(|(_, _, key, value)| key.len() + value.len())
        .sum();
      let bound = 2 * bytes / PAGE + 64 * 6;
      let mut turns = 0;
      let mut done = crate::content_holder::image_turn(state).caught_up;
      let mut fresh = CHASE_BACKLOG;
      while !done && turns < bound {
        let _ = put_objects(state, (fresh, CHASE_PUTS_A_TURN));
        fresh += CHASE_PUTS_A_TURN;
        done = crate::content_holder::image_turn(state).caught_up;
        turns += 1;
      }
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (done, turns, bound)
    });
    assert!(
      done,
      "the cut wholly encoded within {bound} turns while windows were put at its end: not done after {turns}"
    );
  }

  /// A-870 F2, the catch-up's pacing (main 01a20182's ruling (a) of 2026-11-23 19:16). Do: on a shard whose pages are
  /// small (a page far below its copy slice, `DaemonConfig::copy_slice_bytes`), put [`ENTRIES`] objects and carry them,
  /// let every other one go and publish, so a cut of many pages is owed; run one wake of the catch-up
  /// (`content_holder::image_catch_up_slice`). Expect: the wake ran turns until the cut ended or a copy slice's bytes
  /// were spent, more than one turn. Failing first (a turn a wake): one turn, a page's bytes, the cut still owed.
  #[test]
  fn a_catch_up_wake_spends_a_copy_slice_not_one_turn() {
    /// Shape: a page far below the copy slice, which follows the shard's live step quantum (5,718 bytes measured on a
    /// loaded Mac, 41,509 on the next run), so a turn's three pages stay under it.
    const PAGE: usize = 512;
    let (slice, turns, spent, ended) = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let counted = |state: &crate::state::ShardState, name: &str| {
        state.refusals.get(name).copied().unwrap_or(0)
      };
      // A turn spends what it encodes and what it copies from committed pieces (A-930), counted apart.
      let spent_by = |state: &crate::state::ShardState| {
        counted(state, crate::content_holder::IMAGE_ENCODED_BYTES)
          + counted(state, crate::content_holder::IMAGE_COPIED_BYTES)
      };
      let ids = put_objects(state, (0, ENTRIES));
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let every_other: Vec<slates_vcs::ContentId> = ids.iter().step_by(2).copied().collect();
      let_go(state, &every_other);
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let slice = state.config.copy_slice_bytes();
      let turns = counted(state, crate::content_holder::IMAGE_TURNS);
      let spent = spent_by(state);
      let ended = crate::content_holder::image_catch_up_slice(state);
      let outcome = (
        slice,
        counted(state, crate::content_holder::IMAGE_TURNS) - turns,
        spent_by(state) - spent,
        ended,
      );
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      outcome
    });
    assert!(
      slice > u64::try_from(3 * PAGE).unwrap(),
      "the copy slice ({slice} bytes) is past a turn's three pages, or the test asks nothing"
    );
    assert!(
      ended || spent >= slice,
      "the wake ended the cut or spent its slice: {spent} of {slice} bytes in {turns} turns"
    );
    assert!(turns > 1, "the wake ran {turns} turns");
  }

  /// A-870 piece 2, the pause under refused publications (main 01a20182's ruling of 2026-11-23: with F2 a cut ends within
  /// its pages, so only a refused publication keeps one owed past its bound). Do: on a shard whose pages are small, put
  /// [`ENTRIES`] objects and carry them, then let every other one go and publish, so a cut of many pages is owed; refuse the catch-up's publications past the owed bound's turns, the bound read once the cut's pages are encoded (its splits raise it)
  /// ([`crate::content_holder::CATCH_UP_REFUSALS`]), running the catch-up's steps as its task does, the shard's sweep
  /// beginning it again after each; ask the elective let-go's question while paused; then let the refusals clear.
  /// Expect: paused, the pause and its turns counted, while refused; the pause released, nothing owed, once a
  /// publication goes through.
  #[test]
  fn a_cut_owed_past_its_bound_while_its_publications_are_refused_pauses_let_gos_until_one_commits()
  {
    const PAGE: usize = 4096;
    let outcome = crate::daemon::audit_on_shard(|state| {
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
      let ids = put_objects(state, (0, ENTRIES));
      // A cut asked for, as every publication asks (A-930's cadence begins none before it is due).
      state.image_encoder.ask();
      while !crate::content_holder::image_turn(state).caught_up {}
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let every_other: Vec<slates_vcs::ContentId> = ids.iter().step_by(2).copied().collect();
      let_go(state, &every_other);
      state.image_encoder.ask();
      crate::verbs::publish_shard(state).unwrap();
      let (_, _, owed) = state.image_encoder.progress();
      assert!(owed.is_some(), "a cut owed");
      // The cut's own encoding refused its publication first; its splits put pages back, each raising the bound by
      // two turns (`Encoder::split_at_stop`), so the refusals that keep it owed past its bound are counted from the
      // bound and the turns once its pages are encoded.
      crate::content_holder::CATCH_UP_REFUSALS.with(|left| left.set(1));
      while !crate::content_holder::image_catch_up_step(state).0 {}
      let (turns, _, owed) = state.image_encoder.progress();
      let (since, bound) = owed.expect("a cut owed still");
      let refusals = u32::try_from(bound.saturating_sub(turns - since)).unwrap() + 2;
      crate::content_holder::CATCH_UP_REFUSALS.with(|left| left.set(refusals));
      let refusals = refusals + 1;
      let mut paused_seen = false;
      for _ in 0..refusals {
        while !crate::content_holder::image_catch_up_step(state).0 {}
        paused_seen |= crate::content_holder::image_paused(state);
      }
      let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      let counts = (
        counted(crate::content_holder::IMAGE_CATCH_UP_PUBLISH_REFUSED),
        counted(crate::content_holder::IMAGE_PAUSES),
        counted(crate::content_holder::IMAGE_PAUSED_TURNS),
      );
      let released = !state.image_encoder.paused() && !state.image_encoder.owed();
      crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
      (refusals, paused_seen, counts, released)
    });
    let (refusals, paused_seen, (refused, pauses, paused_turns), released) = outcome;
    assert_eq!(refused, u64::from(refusals), "each refusal counted");
    assert!(
      paused_seen && pauses > 0 && paused_turns > 0,
      "paused past the bound, counted ({pauses} pauses, {paused_turns} turns)"
    );
    assert!(
      released,
      "the pause released once a publication went through"
    );
  }

  /// Shape: the oracle's generated histories (the first continuous) and the steps of each: enough that publications
  /// skip, owe, pause and catch up many times in each.
  const HISTORIES: u64 = 6;
  /// Shape: the steps of one generated history.
  const STEPS: usize = 120;

  /// A step's draw from a history's generator (splitmix64), below `bound`.
  fn draw(state: &mut u64, bound: u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut mixed = *state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (mixed ^ (mixed >> 31)) % bound.max(1)
  }

  /// What an oracle history keeps beside the shard: the objects it holds and lets go, the cut a restart must read, and
  /// what it found.
  #[derive(Default)]
  struct Oracle {
    /// The generator's state.
    draws: u64,
    /// The next object's number.
    fresh: usize,
    /// The objects held, with their bytes.
    kept: Vec<(slates_vcs::ContentId, Vec<u8>)>,
    /// The objects let go, with their bytes.
    away: Vec<(slates_vcs::ContentId, Vec<u8>)>,
    /// The shard's paged entries at the last publication that carried the encoder's cut.
    cut: Vec<([u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], Vec<u8>)>,
    /// Once paused: the pages dirty as the pause was seen, and the pages the history's other changes dirtied since.
    paused: Option<(u64, u64)>,
    /// The most windows a restored image named (the reuse check is never vacuous).
    named: usize,
    /// The cut in flight as the oracle saw it begin (F2): its generation, the shard's entries at its moment, the entries
    /// in its pages then (E), its page count, and the pre-image counters then.
    begun: Option<Begun>,
    /// The keys the changes since the last turn inserted into any paged family, and the windows they freed.
    since_turn: (u64, u64),
    /// The most keys, and windows freed, the changes between two turns made: I's and the held frees' factor a turn.
    most_a_turn: (u64, u64),
    /// The most chunks the windows held for one cut.
    held_most: usize,
    /// The most blocks the cut in flight named at a check of the blocks kept (that check is never vacuous).
    in_flight_named: usize,
    /// What the checks found.
    found: Vec<String>,
  }

  /// A cut as the oracle saw it begin (F2).
  struct Begun {
    /// Its generation in homes' tickets.
    generation: u64,
    /// The shard's paged entries at its moment, as (key, bytes) in key order.
    entries: Vec<([u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], Vec<u8>)>,
    /// The entries in its pages at its moment: E.
    in_pages: u64,
    /// Its pages at its moment.
    pages: u64,
    /// The encoder's turns as the oracle saw it begin (the turn that began it among them).
    turned: u64,
    /// The old values' and absent markers' counters at its moment.
    counted: (u64, u64),
  }

  impl Oracle {
    /// A text of the history's, numbered afresh.
    fn text(&mut self) -> Vec<u8> {
      self.fresh += 1;
      format!("an oracle's text, number {}\n", self.fresh).into_bytes()
    }

    /// A counter of the shard's.
    fn counted(state: &crate::state::ShardState, name: &str) -> u64 {
      state.refusals.get(name).copied().unwrap_or(0)
    }

    /// Before a turn (the catch-up's, or a publication's): the changes since the last one closed as an interval.
    fn turning(&mut self) {
      self.most_a_turn = (
        self.most_a_turn.0.max(self.since_turn.0),
        self.most_a_turn.1.max(self.since_turn.1),
      );
      self.since_turn = (0, 0);
    }

    /// After a turn or a publication: a cut begun since noted with the shard's entries at its moment (nothing changes
    /// the stores between a cut's begin and the turn or publication returning).
    fn note_cut(&mut self, state: &crate::state::ShardState) {
      let Some((generation, pages)) = state.image_encoder.cut_in_flight() else {
        return;
      };
      if self
        .begun
        .as_ref()
        .is_some_and(|begun| begun.generation == generation)
      {
        return;
      }
      let placed = crate::content_holder::paged_entries_placed(state);
      let in_pages = placed
        .iter()
        .filter(|(family, coordinate, ..)| {
          pages
            .iter()
            .any(|(at, page)| at == family && page.contains(*coordinate))
        })
        .count() as u64;
      let mut entries: Vec<_> = placed
        .into_iter()
        .map(|(_, _, key, bytes)| (key, bytes))
        .collect();
      entries.sort();
      self.begun = Some(Begun {
        generation,
        entries,
        in_pages,
        pages: pages.len() as u64,
        turned: state.image_encoder.progress().0,
        counted: (
          Self::counted(state, crate::content_holder::IMAGE_CUT_PREIMAGES_OLD),
          Self::counted(state, crate::content_holder::IMAGE_CUT_PREIMAGES_ABSENT),
        ),
      });
    }

    /// The turns the cut in flight has lasted, the next among them: at most its pages and the pages its splits put back
    /// (each turn encodes or splits one at least), which the owed lag check bounds.
    fn turns_lasted(&self, state: &crate::state::ShardState) -> u64 {
      self.begun.as_ref().map_or(0, |begun| {
        state
          .image_encoder
          .progress()
          .0
          .saturating_sub(begun.turned)
          + 2
      })
    }

    /// The held frees' bound (main 01a20182, 2026-11-23): the chunks the windows hold for the cut in flight at most the
    /// windows a turn's changes free, times the turns it lasts.
    fn check_held(&mut self, state: &crate::state::ShardState, step: usize) {
      let held = crate::vcs_store::chunk_windows(&state.vcs_stores).map_or(
        0,
        crate::vcs_store::arena_windows::ChunkWindows::held_for_cut,
      );
      self.held_most = self.held_most.max(held);
      let turns = self.turns_lasted(state);
      let bound = self.most_a_turn.1.max(self.since_turn.1) * turns;
      if held as u64 > bound {
        self.found.push(format!(
          "step {step}: {held} chunks held for the cut, past {bound} (a turn's frees times its {turns} turns)"
        ));
      }
    }

    /// The blocks an image may name kept allocated (A-64, F2; (ii)'s naming proof): every slot the committed cut's
    /// windows name, and every slot the cut in flight's windows named at its moment, lies in the arena's held runs
    /// (a block deferred is held), whatever the windows freed since. Checked after every change, turn and
    /// publication, so a block released early is caught as it is released, before any window reuses it.
    fn check_named_kept(&mut self, state: &crate::state::ShardState, step: usize) {
      let runs = state.store.content.arena().held_runs();
      let in_flight = self
        .begun
        .as_ref()
        .map_or(&[][..], |begun| begun.entries.as_slice());
      let committed = crate::content_holder::window_blocks(&self.cut);
      let named_in_flight = crate::content_holder::window_blocks(in_flight);
      self.in_flight_named = self.in_flight_named.max(named_in_flight.len());
      for (image, named) in [
        ("the committed cut", committed),
        ("the cut in flight", named_in_flight),
      ] {
        for (_, region, offset, len) in named {
          if !within_runs(&runs, (region, offset, len)) {
            self.found.push(format!(
              "step {step}: the block at {region}:{offset} {image} names was released"
            ));
          }
        }
      }
    }

    /// A cut carried (F2): its pre-images within E + I, old values at most the entries in its pages at its moment and
    /// absent markers at most a turn's inserts times its pages.
    fn check_carried(&mut self, state: &crate::state::ShardState, begun: &Begun, step: usize) {
      let old =
        Self::counted(state, crate::content_holder::IMAGE_CUT_PREIMAGES_OLD) - begun.counted.0;
      let absent =
        Self::counted(state, crate::content_holder::IMAGE_CUT_PREIMAGES_ABSENT) - begun.counted.1;
      if old > begun.in_pages {
        self.found.push(format!(
          "step {step}: {old} old values kept, past the {} entries in the cut's pages (E)",
          begun.in_pages
        ));
      }
      let turns = state
        .image_encoder
        .progress()
        .0
        .saturating_sub(begun.turned)
        + 1;
      let inserts = self.most_a_turn.0.max(self.since_turn.0) * turns;
      if absent > inserts {
        self.found.push(format!(
          "step {step}: {absent} absent markers kept, past {inserts} (I: a turn's inserts times {turns} turns, of {} pages)",
          begun.pages
        ));
      }
    }

    /// Verifies that the encoder's incremental `dirty_cost` and `Cut::left_cache` match full recomputation at `step`.
    fn check_cost_caches(&mut self, state: &crate::state::ShardState, step: usize) {
      let cached_cost = state.image_encoder.cut_cost();
      let oracle_cost = state.image_encoder.cut_cost_oracle();
      if cached_cost != oracle_cost {
        self.found.push(format!(
          "step {step}: incremental dirty_cost {cached_cost} drifted from oracle {oracle_cost}"
        ));
      }
      let page_size =
        u64::try_from(crate::content_holder::image_page_bytes(state)).unwrap_or(u64::MAX);
      let cached_left = state.image_encoder.in_flight_left(page_size);
      let oracle_left = state.image_encoder.in_flight_left_oracle(page_size);
      if cached_left != oracle_left {
        self.found.push(format!(
          "step {step}: cached in_flight_left {cached_left} drifted from oracle {oracle_left}"
        ));
      }
    }

    /// The checks at `step` (module test docs): the image a restart reads is the last carried cut, entry for entry; no
    /// window it names has its block held by another window now; the owed publication's lag within its bound.
    fn check(&mut self, state: &mut crate::state::ShardState, step: usize) {
      let Some(committed) = crate::verbs::committed_held(state) else {
        self
          .found
          .push(format!("step {step}: the committed journal did not read"));
        return;
      };
      let restored = crate::content_holder::paged_entries_of(&committed);
      if restored != self.cut {
        self.found.push(format!(
          "step {step}: a restart reads {} entries, not the last carried cut's {}",
          restored.len(),
          self.cut.len()
        ));
      }
      let named = crate::content_holder::window_blocks(&restored);
      self.named = self.named.max(named.len());
      let now: BTreeMap<(u16, u64), (u64, slates_vcs::ContentId)> =
        crate::content_holder::window_blocks(&crate::content_holder::paged_entries_now(state))
          .into_iter()
          .map(|(identity, region, offset, len)| ((region, offset), (len, identity)))
          .collect();
      for (identity, region, offset, len) in named {
        for (&(at_region, at), &(at_len, holder)) in now.range(..(region, offset + len)).rev() {
          if at_region != region || at + at_len <= offset {
            break;
          }
          if holder != identity {
            self.found.push(format!(
              "step {step}: the block at {region}:{offset} a committed image names is held by another window"
            ));
          }
        }
      }
      let (turns, dirty, owed) = state.image_encoder.progress();
      self.check_cost_caches(state, step);
      match owed {
        None => self.paused = None,
        Some((since, bound)) => {
          let lag = turns - since;
          if lag > bound {
            let (dirty_then, since_dirtied) = *self.paused.get_or_insert((dirty as u64, 0));
            let allowed = bound + dirty_then + since_dirtied + 2;
            if lag > allowed {
              self.found.push(format!(
                "step {step}: owed {lag} turns past its bound's allowance {allowed}"
              ));
            }
          }
        }
      }
    }

    /// A publication (`verbs::publish_shard`), noting the cut where it carried the encoder's (F2: the shard's entries at
    /// the cut's moment, or now where it began and was carried in this one publication), then the checks.
    fn publish(&mut self, state: &mut crate::state::ShardState, step: usize) {
      self.publish_as(state, step, false);
    }

    /// [`Oracle::publish`], or where `catch_up` the catch-up task's own publication, which asks for no cut
    /// (`verbs::publish_shard_unasked`), so its commit begins the next only once it is due (A-930's cadence, plan (a)).
    fn publish_as(&mut self, state: &mut crate::state::ShardState, step: usize, catch_up: bool) {
      // A publication that carried the committed cut again: one a change not yet encoded skipped. Every publication
      // asks for its cut (A-930's cadence, plan (a)); the byte rule gates only the chain a commit begins.
      let carried_again = |state: &crate::state::ShardState| {
        Self::counted(state, crate::content_holder::IMAGE_SKIPPED)
      };
      let skipped = carried_again(state);
      let in_flight = state
        .image_encoder
        .cut_in_flight()
        .map(|(generation, _)| generation);
      self.turning();
      let now_before = crate::content_holder::paged_entries_now(state);
      let published = if catch_up {
        crate::verbs::publish_shard_unasked(state).map(drop)
      } else {
        crate::verbs::publish_shard(state).map(drop)
      };
      if published.is_err() {
        self
          .found
          .push(format!("step {step}: the publication refused"));
        return;
      }
      if carried_again(state) == skipped {
        let begun = self.begun.take();
        match begun {
          Some(begun) if Some(begun.generation) == in_flight => {
            self.check_carried(state, &begun, step);
            self.cut = begun.entries;
          }
          // Begun and carried in this one publication, or none in flight: the shard's entries as it began.
          _ => self.cut = now_before,
        }
      }
      self.note_cut(state);
      self.check_held(state, step);
      self.check_named_kept(state, step);
      self.check(state, step);
    }

    /// `count` turns of the encoder as the catch-up task runs them, publishing once caught up where one is owed.
    fn turns(&mut self, state: &mut crate::state::ShardState, (step, count): (usize, u64)) {
      for _ in 0..count {
        self.turning();
        let turned = crate::content_holder::image_turn(state);
        self.note_cut(state);
        self.check_named_kept(state, step);
        if turned.caught_up && state.image_encoder.owed() {
          self.publish_as(state, step, true);
        }
      }
    }

    /// A change no pause holds (a put, a read's bring-back), whose pages count into the pause's allowance.
    fn unpaused(
      &mut self,
      state: &mut crate::state::ShardState,
      change: impl FnOnce(&mut Oracle, &mut crate::state::ShardState),
    ) {
      crate::content_holder::image_drain(state);
      let before = state.image_encoder.progress().1;
      change(self, state);
      crate::content_holder::image_drain(state);
      let after = state.image_encoder.progress().1;
      if let Some((_, since)) = self.paused.as_mut() {
        *since += (after.saturating_sub(before)) as u64;
      }
    }

    /// One change drawn from `kind`: puts, let-gos (elective: none while paused, as the shard's let-go sites hold them),
    /// a bring-back.
    fn change(&mut self, state: &mut crate::state::ShardState, kind: u64) {
      let count = 1 + usize::try_from(draw(&mut self.draws, 16)).unwrap();
      let elective = matches!(kind, 1 | 2);
      if elective && crate::content_holder::image_paused(state) {
        return;
      }
      let counters = |state: &crate::state::ShardState| {
        state
          .vcs_stores
          .content()
          .map(slates_vcs::ContentStore::counters)
          .unwrap_or_default()
      };
      let before = counters(state);
      self.make(state, (kind, count));
      let after = counters(state);
      // Each put inserts a window or list and at most a name; a let-go a window let go; a bring-back a window; a
      // let-go-and-note a landed record a window. A window freed or let go frees at most its chunk.
      let landed = if kind == 1 { count as u64 } else { 0 };
      self.since_turn.0 += 2 * (after.stored - before.stored)
        + (after.let_go - before.let_go)
        + (after.brought_back - before.brought_back)
        + landed;
      self.since_turn.1 += (after.freed - before.freed) + (after.let_go - before.let_go);
      self.check_held(state, 0);
      self.check_named_kept(state, 0);
    }

    /// The change itself ([`Oracle::change`]).
    fn make(&mut self, state: &mut crate::state::ShardState, (kind, count): (u64, usize)) {
      match kind {
        0 => self.unpaused(state, |oracle, state| {
          let texts: Vec<Vec<u8>> = (0..count).map(|_| oracle.text()).collect();
          let need: u64 = texts.iter().map(|text| text.len() as u64).sum();
          let ids: Vec<slates_vcs::ContentId> =
            crate::vcs_store::within_budget(state, need, |stores| {
              let content = stores.content_mut().unwrap();
              texts
                .iter()
                .map(|text| content.put_object(text).unwrap())
                .collect()
            });
          oracle.kept.extend(ids.into_iter().zip(texts));
        }),
        1 => {
          let at = self.fresh + 1;
          self.fresh += count;
          let ids = let_go_and_note(state, (1_000_000 + at, count));
          self
            .away
            .extend(ids.into_iter().zip((at..at + count).map(|number| {
              format!(
                "a text let go once its segment landed, number {}\n",
                1_000_000 + number
              )
              .into_bytes()
            })));
        }
        2 => {
          let taken: Vec<(slates_vcs::ContentId, Vec<u8>)> =
            self.kept.drain(..count.min(self.kept.len())).collect();
          crate::vcs_store::within_budget(state, 0, |stores| {
            let content = stores.content_mut().unwrap();
            for (id, _) in &taken {
              let _ = content.mark_landed(id);
              content.let_go_landed(id, None).unwrap();
            }
          });
          self.away.extend(taken);
        }
        _ => self.unpaused(state, |oracle, state| {
          let Some((id, bytes)) = oracle.away.pop() else {
            return;
          };
          crate::vcs_store::within_budget(state, bytes.len() as u64, |stores| {
            stores
              .content_mut()
              .unwrap()
              .bring_back(&id, &bytes)
              .unwrap();
          });
          oracle.kept.push((id, bytes));
        }),
      }
    }
  }

  /// Whether the bytes `(region, offset, len)` lie inside one of `runs`, the arena's held runs
  /// (`slates_mem::arena::ChunkArena::held_runs`: by region, then offset, adjacent blocks joined).
  fn within_runs(runs: &[(u16, usize, usize)], (region, offset, len): (u16, u64, u64)) -> bool {
    let (Ok(offset), Ok(len)) = (usize::try_from(offset), usize::try_from(len)) else {
      return false;
    };
    let after = runs.partition_point(|&(id, start, _)| (id, start) <= (region, offset));
    after
      .checked_sub(1)
      .and_then(|at| runs.get(at))
      .is_some_and(|&(id, start, run)| {
        id == region && offset.saturating_add(len) <= start.saturating_add(run)
      })
  }

  /// What one oracle history found, and its non-vacuity counts.
  struct Found {
    /// What its checks found.
    found: Vec<String>,
    /// The most windows a restored image named.
    named: usize,
    /// The old values and absent markers the cuts kept.
    preimages: (u64, u64),
    /// The most chunks the windows held for one cut.
    held_most: usize,
    /// The most blocks a cut in flight named at a check of the blocks kept.
    in_flight_named: usize,
    /// The publications that carried the committed cut again because the next was not due (A-930's cadence).
    deferred: u64,
  }

  /// One oracle history on a shard (the oracle's test docs): `seed` 0 the continuous one.
  fn history(state: &mut crate::state::ShardState, seed: u64) -> Found {
    let window = state.store.content.chunk_bytes();
    state.vcs_stores.content_made(window).unwrap();
    let mut oracle = Oracle {
      draws: seed,
      ..Oracle::default()
    };
    oracle.publish(state, 0);
    for step in 1..=STEPS {
      if seed == 0 {
        // Continuous: a change, a turn and a publication every step, never a quiet one.
        let kind = draw(&mut oracle.draws, 4);
        oracle.change(state, kind);
        oracle.turns(state, (step, 1));
        oracle.publish(state, step);
        continue;
      }
      match draw(&mut oracle.draws, 10) {
        kind @ 0..=5 => oracle.change(state, kind % 4),
        6 => {
          let count = draw(&mut oracle.draws, 5);
          oracle.turns(state, (step, count));
        }
        7 => oracle.check(state, step),
        _ => oracle.publish(state, step),
      }
    }
    // Changes stopped: the encoder catches up within the pages left dirty, and its publication carries the shard's now.
    // The last steps' changes taken first, so the pages left are all of them: a turn encodes one at least.
    // F2: the cut in flight first, then the next of the pages left, each at most doubled by a split.
    crate::content_holder::image_drain(state);
    // Quiet: the shard settles idle, which asks for a cut whatever its cost (A-930's cadence: changes not yet due wait
    // for it; `content_holder::image_retry_owed`'s ask).
    state.image_encoder.ask();
    let left = state.image_encoder.progress().1 as u64;
    oracle.turns(state, (STEPS + 1, 2 * left + 2));
    oracle.publish(state, STEPS + 1);
    let now = crate::content_holder::paged_entries_now(state);
    if oracle.cut != now {
      // Which entries differ, by kind (a key's first byte), and where the encoder stood.
      type Entries = [([u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES], Vec<u8>)];
      let only = |of: &Entries, against: &Entries| {
        let against: std::collections::BTreeSet<_> = against.iter().collect();
        let mut kinds: BTreeMap<u8, usize> = BTreeMap::new();
        for entry in of.iter().filter(|entry| !against.contains(entry)) {
          *kinds.entry(entry.0[0]).or_default() += 1;
        }
        kinds
      };
      oracle.found.push(format!(
        "once quiet, the committed cut is not the shard's own: only in the cut {:?}, only in the shard {:?}, the encoder at {:?}",
        only(&oracle.cut, &now),
        only(&now, &oracle.cut),
        state.image_encoder.progress()
      ));
    }
    let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    for bug in [
      crate::vcs_store::homes::HOME_TICKET_STRANDED,
      crate::content_holder::IMAGE_CUT_LEFT,
    ] {
      if counted(bug) > 0 {
        oracle
          .found
          .push(format!("{bug} moved: {}, a bug signal", counted(bug)));
      }
    }
    let pauses = counted(crate::content_holder::IMAGE_PAUSES);
    // The progress rule's assumption measured: turns while paused counted, the never-paused changes' bytes within the
    // bytes the encoder encoded then.
    let (turns, encoded, imposed) = (
      counted(crate::content_holder::IMAGE_PAUSED_TURNS),
      counted(crate::content_holder::IMAGE_PAUSED_ENCODED_BYTES),
      counted(crate::content_holder::IMAGE_PAUSED_IMPOSED_BYTES),
    );
    if pauses > 0 && turns == 0 {
      oracle
        .found
        .push("paused, yet no turn counted while paused".to_owned());
    }
    if imposed > encoded {
      oracle.found.push(format!(
        "the never-paused changes' {imposed} bytes past the {encoded} encoded while paused"
      ));
    }
    Found {
      found: oracle.found,
      named: oracle.named,
      preimages: (
        counted(crate::content_holder::IMAGE_CUT_PREIMAGES_OLD),
        counted(crate::content_holder::IMAGE_CUT_PREIMAGES_ABSENT),
      ),
      held_most: oracle.held_most,
      in_flight_named: oracle.in_flight_named,
      deferred: counted(crate::content_holder::IMAGE_CHAIN_STOPPED),
    }
  }

  /// A-870 piece 2's oracle (main 01a20182's rulings of 2026-11-23, F2 among them). Do: on shards whose pages are small
  /// ([`crate::content_holder::TEST_PAGE_BYTES`]), run [`HISTORIES`] generated histories of puts, let-gos, bring-backs,
  /// encoder turns (as the catch-up task runs them), publications and crashes (a restart's read of the committed
  /// journal), the first continuous (a change, a turn and a publication every step); the history makes no let-go while
  /// the encoder pauses them, as the shard's let-go sites hold theirs. Expect, at every publication and crash: the image a
  /// restart reads equal, entry for entry, to the shard's entries at the moment the last carried cut began (one moment,
  /// never a mix of two, whatever changed while it was encoded); no window that image names with its chunk's block held
  /// now by another window (the arena reused none); after every change, turn and publication, every slot the committed
  /// cut's windows name and every slot the cut in flight's named at its moment still allocated in the arena (none
  /// released early, (ii)'s naming proof); the owed publication's lag within its bound; each carried cut's old
  /// values at most the entries in its pages at its moment (E) and its absent markers at most a turn's inserts times its
  /// pages (I); the chunks held for a cut at most a turn's frees times its pages; no ticket stranded and no pre-image left
  /// at a cut's end; and, the changes stopped, the cut caught up with the shard. Non-vacuous: the cuts kept old values
  /// and absent markers, the windows held a chunk for a cut, the images named windows, a cut in flight named blocks at a
  /// check of the blocks kept, and some cut's commit began no next one (A-930's cadence, plan (a): every publication asks
  /// for its cut, the chain a commit begins waits for its changes' bytes, and the shard asks once quiet, as its idle
  /// does).
  #[test]
  fn generated_histories_restore_one_committed_cut_reuse_no_named_block_and_keep_their_lag_bound() {
    const PAGE: usize = 4096;
    let (mut old, mut absent, mut held, mut named, mut deferred) = (0, 0, 0, 0, 0);
    let mut in_flight_named = 0;
    for seed in 0..HISTORIES {
      let found = crate::daemon::audit_on_shard(move |state| {
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(PAGE));
        let outcome = history(state, seed);
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
        outcome
      });
      assert!(found.found.is_empty(), "history {seed}: {:#?}", found.found);
      old += found.preimages.0;
      absent += found.preimages.1;
      held = held.max(found.held_most);
      named = named.max(found.named);
      in_flight_named = in_flight_named.max(found.in_flight_named);
      deferred += found.deferred;
    }
    assert!(
      old > 0 && absent > 0,
      "the cuts kept {old} old values and {absent} absent markers"
    );
    assert!(held > 0, "no chunk was held for a cut");
    assert!(named > 0, "no restored image named a window");
    assert!(
      in_flight_named > 0,
      "no cut in flight named a block at a check of the blocks kept"
    );
    assert!(
      deferred > 0,
      "no cut's commit stopped the chain: A-930's cadence never ran"
    );
  }

  /// Shape: committed pages held in the work-count test (same order as a whole-history push).
  const LARGE_HELD_PAGES: u64 = 4_096;
  /// Shape: pages already dirty when a small delta is drained repeatedly.
  const LARGE_DIRTY_PAGES: u64 = 1_024;
  /// Shape: repeated drain/cadence/borrow probes run against the large held image.
  const WORK_PROBES: usize = 40;
  /// Shape: sequential coordinates marked in one page run (e.g. a batch of `Windows` or `Aways`).
  const SEQUENTIAL_DELTA: u64 = 256;

  /// Builds a restored [`Encoder`] with [`LARGE_HELD_PAGES`] committed pages of `page_size` bytes each at `depth`,
  /// with the first [`LARGE_DIRTY_PAGES`] marked dirty.
  fn large_dirty_encoder(depth: u8, page_size: usize) -> Encoder {
    let shift = 64 - u32::from(depth);
    let pages: Vec<((Family, Page), Vec<u8>)> = (0..LARGE_HELD_PAGES)
      .map(|at| {
        let page = Page {
          depth,
          start: at << shift,
        };
        let mut bytes = vec![0u8; page_size];
        bytes[0] = PAGE_VERSION;
        bytes[1..5].copy_from_slice(&4u32.to_le_bytes());
        ((Family::Windows, page), bytes)
      })
      .collect();
    let mut encoder = Encoder::restored(pages);
    encoder.mark(
      Family::Windows,
      (0..LARGE_DIRTY_PAGES).map(|at| at << shift),
    );
    encoder
  }

  /// Runs [`WORK_PROBES`] cadence/drain probes on `encoder`, verifying `cut_cost` equals `expected_cost` with zero
  /// committed-table scans and verifying non-vacuity via `cut_cost_oracle` (which must probe once per dirty page).
  /// Returns the recorded `CUT_COST_PROBES` from the `WORK_PROBES` steady-state calls.
  fn probe_cut_cost_work(encoder: &mut Encoder, expected_cost: u64) -> usize {
    CUT_COST_PROBES.with(|count| count.set(0));
    for step in 0..WORK_PROBES {
      encoder.hold(u64::try_from(step).unwrap());
      assert_eq!(encoder.cut_cost(), expected_cost, "exact dirty cost");
      let _ = (encoder.due(), encoder.deferred());
    }
    let steady_probes = CUT_COST_PROBES.with(core::cell::Cell::get);
    CUT_COST_PROBES.with(|count| count.set(0));
    assert_eq!(
      encoder.cut_cost_oracle(),
      expected_cost,
      "oracle cut_cost matches independent reference"
    );
    let oracle_probes = CUT_COST_PROBES.with(core::cell::Cell::get);
    assert_eq!(
      oracle_probes,
      usize::try_from(LARGE_DIRTY_PAGES).unwrap(),
      "non-vacuity: committed read scan in cut_cost_oracle must move CUT_COST_PROBES once per dirty page"
    );
    steady_probes
  }

  /// A-870 piece 2 / A-930 / AC-0.10 / AC-9.2 (non-vacuity work-count gate): draining a small or empty delta over a
  /// large held image with many dirty pages must do O(delta) work, not O(|dirty| log |committed|) or
  /// O(|remaining| log |committed|) scans. Do: restore an encoder holding [`LARGE_HELD_PAGES`] committed pages, dirty
  /// [`LARGE_DIRTY_PAGES`] of them, call `hold`/`due`/`deferred` [`WORK_PROBES`] times, verify non-vacuity via
  /// `cut_cost_oracle`, mark 1 coordinate and a sequential batch of [`SEQUENTIAL_DELTA`] coordinates in one page, then
  /// begin a cut and call `in_flight_left` [`WORK_PROBES`] times. Expect: `cut_cost` and `in_flight_left` match
  /// independent reference sums byte-for-byte; `CUT_COST_PROBES == 0` across all [`WORK_PROBES`] probes while
  /// `cut_cost_oracle()` moves `CUT_COST_PROBES` by [`LARGE_DIRTY_PAGES`] (non-vacuity);
  /// `IN_FLIGHT_LEFT_PROBES <= LARGE_DIRTY_PAGES + 2` (at most one initial scan across all [`WORK_PROBES`] calls),
  /// `PAGE_OF_LOOKUPS <= 2` for the sequential batch, and `DIRECTORY_PAGES_COPIED == 0`.
  #[test]
  fn draining_a_small_delta_over_a_large_held_image_does_delta_work_not_held_scans() {
    /// Shape: directory depth for the work-count test's restored pages (`2^12 = 4,096` pages).
    const DEPTH: u8 = 12;
    /// Shape: committed byte length per restored page in the work-count test.
    const PAGE_SIZE: usize = 128;
    /// Shape: page byte cap passed to `in_flight_left` in the work-count test.
    const PAGE_LIMIT: u64 = 4096;
    let shift = 64 - u32::from(DEPTH);
    let mut encoder = large_dirty_encoder(DEPTH, PAGE_SIZE);

    DIRECTORY_PAGES_COPIED.with(|count| count.set(0));
    let expected_cost = LARGE_DIRTY_PAGES * u64::try_from(PAGE_SIZE).unwrap();
    let cost_probes = probe_cut_cost_work(&mut encoder, expected_cost);

    encoder.mark(Family::Windows, [LARGE_DIRTY_PAGES << shift]);
    assert_eq!(
      encoder.cut_cost(),
      (LARGE_DIRTY_PAGES + 1) * u64::try_from(PAGE_SIZE).unwrap(),
      "dirty cost updated incrementally on mark"
    );
    PAGE_OF_LOOKUPS.with(|count| count.set(0));
    let run_start = (LARGE_DIRTY_PAGES + 1) << shift;
    encoder.mark(Family::Windows, run_start..run_start + SEQUENTIAL_DELTA);
    let seq_lookups = PAGE_OF_LOOKUPS.with(core::cell::Cell::get);

    encoder.ask();
    let begun = encoder.begin(1).expect("cut begun");
    assert_eq!(begun.len(), usize::try_from(LARGE_DIRTY_PAGES + 2).unwrap());
    assert_eq!(encoder.cut_cost(), 0, "dirty cost resets to 0 on begin");
    IN_FLIGHT_LEFT_PROBES.with(|count| count.set(0));
    CUT_COST_PROBES.with(|count| count.set(0));
    let expected_left = (LARGE_DIRTY_PAGES + 2) * PAGE_LIMIT;
    for _ in 0..WORK_PROBES {
      assert_eq!(encoder.in_flight_left(PAGE_LIMIT), expected_left);
    }
    let left_probes = IN_FLIGHT_LEFT_PROBES.with(core::cell::Cell::get);
    let left_committed_probes = CUT_COST_PROBES.with(core::cell::Cell::get);
    let copied = DIRECTORY_PAGES_COPIED.with(core::cell::Cell::get);

    assert_eq!(
      cost_probes, 0,
      "cut_cost scanned committed {cost_probes} times across {WORK_PROBES} drains (must be O(1))"
    );
    assert!(
      left_probes <= usize::try_from(LARGE_DIRTY_PAGES + 2).unwrap()
        && left_committed_probes <= usize::try_from(LARGE_DIRTY_PAGES + 2).unwrap(),
      "in_flight_left scanned {left_probes}/{left_committed_probes} times across {WORK_PROBES} calls (must cache O(1) after initial fill)"
    );
    assert!(
      seq_lookups <= 2,
      "sequential mark of {SEQUENTIAL_DELTA} coordinates in one page called page_of {seq_lookups} times"
    );
    assert_eq!(copied, 0, "directory copied {copied} pages");
  }

  /// Prepares an unowed wholly-encoded cut in flight on `state` with held granule frees (`held_now > 0`), simulating a
  /// publication that began a cut in `image_turn` and returned `Err` before `image_committed`.
  fn setup_unowed_in_flight_cut(state: &mut crate::state::ShardState) {
    let ids = put_objects(state, (0, ENTRIES / 4));
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    crate::verbs::publish_shard(state).unwrap();

    let granule_ids = granule_objects(state, (ENTRIES / 4, STARVED_BATCH * 4));
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    crate::verbs::publish_shard(state).unwrap();

    let every_other: Vec<slates_vcs::ContentId> = ids.iter().step_by(2).copied().collect();
    let_go(state, &every_other);
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    assert!(state.image_encoder.cut_is_in_flight());
    assert!(!state.image_encoder.owed());

    let_go(state, &granule_ids);
    assert!(crate::content_holder::held_now(state) > 0);
  }

  /// Drains all owed cuts on `state` via `image_catch_up_step`.
  fn drain_owed_steps(state: &mut crate::state::ShardState) {
    while state.image_encoder.owed() {
      let _ = crate::content_holder::image_catch_up_step(state);
    }
  }

  /// Recovers an unowed cut via `image_retry_owed`, flushes owed frees through a lend + publish, and returns
  /// `(committed_equals_shard, held_after)`.
  fn recover_unowed_cut_and_flush(state: &mut crate::state::ShardState) -> (bool, u64) {
    assert!(
      crate::content_holder::image_retry_owed(state),
      "retry_owed adopts the unowed cut in flight"
    );
    drain_owed_steps(state);
    state.purge_seen_allocations = state.store.content.arena().allocations();
    let _ = crate::content_holder::image_retry_owed(state);
    drain_owed_steps(state);
    let committed = crate::verbs::committed_held(state)
      .map(|held| crate::content_holder::paged_entries_of(&held));
    let equal = committed == Some(crate::content_holder::paged_entries_now(state));
    assert_eq!(
      crate::content_holder::held_parts(state).1,
      0,
      "no chunks remain held for the cut once recovered"
    );
    crate::vcs_store::within_budget(state, 0, |_| ());
    crate::verbs::publish_shard(state).unwrap();
    drain_owed_steps(state);
    (equal, crate::content_holder::held_now(state))
  }

  /// A-870 piece 2 / F2 / A-930 / AC-0.10 / AC-9.2: an unowed cut in flight (whether from a refused publication or a
  /// stale catch-up wake) must NEVER spin `borrow_closed` on every subsequent read-only borrow, and MUST be adopted
  /// and committed by `image_retry_owed` with full recovery and held-frees parity. Do: put and publish objects, let
  /// half go, begin a cut via `image_turn` without marking `owed` (matching a publish that failed after `image_turn`),
  /// free granule objects so `held_now > in_flight_left`, run 50 read-only `borrow_closed` calls, then run
  /// `image_retry_owed` and drain to completion. Expect: 0 `IMAGE_CUT_PAID_SLICES` and 0 `IMAGE_TURNS` during the 50
  /// read-only borrows, `owed_unattended() == true` so the sweep schedules recovery, and after `image_retry_owed` +
  /// catch-up the cut commits with exact recovery parity and `held_now == 0`.
  #[test]
  fn an_unowed_cut_in_flight_does_not_spin_borrow_closed_and_recovers_on_retry() {
    /// Shape: read-only shard borrows closed after an unowed cut is left in flight.
    const READ_BORROWS: usize = 50;
    let (paid_during_reads, turns_during_reads, unattended, recovered_equal, held_after) =
      crate::daemon::audit_on_shard(|state| {
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(STARVED_PAGE));
        setup_unowed_in_flight_cut(state);
        let counted = |state: &crate::state::ShardState, name: &str| {
          state.refusals.get(name).copied().unwrap_or(0)
        };
        let paid_before = counted(state, crate::content_holder::IMAGE_CUT_PAID_SLICES);
        let turns_before = counted(state, crate::content_holder::IMAGE_TURNS);
        for _ in 0..READ_BORROWS {
          crate::content_holder::borrow_closed(state);
        }
        let paid_during =
          counted(state, crate::content_holder::IMAGE_CUT_PAID_SLICES) - paid_before;
        let turns_during = counted(state, crate::content_holder::IMAGE_TURNS) - turns_before;
        let unattended = state.image_encoder.owed_unattended();
        let (equal, held_after) = recover_unowed_cut_and_flush(state);
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
        (paid_during, turns_during, unattended, equal, held_after)
      });
    assert_eq!(
      paid_during_reads, 0,
      "borrow_closed spun {paid_during_reads} paid slices across {READ_BORROWS} read borrows"
    );
    assert_eq!(
      turns_during_reads, 0,
      "borrow_closed ran {turns_during_reads} wasted turns across {READ_BORROWS} read borrows"
    );
    assert!(
      unattended,
      "unowed in-flight cut must report owed_unattended so idle_sweep recovers it"
    );
    assert!(
      recovered_equal,
      "recovered committed image must equal shard entries after retry"
    );
    assert_eq!(
      held_after, 0,
      "all held frees released once recovered cut commits"
    );
  }

  /// A-870 piece 2 / F2 / A-930 / AC-0.10 / AC-9.2: when a spawned `image_catch_up` task is yielded while
  /// `borrow_closed` completes and commits the owed cut, `catching_up` must stay owned by that live task (preventing
  /// duplicate spawns), and when the task next wakes with `owed == false` and dirty pages `due == true`,
  /// `image_catch_up_task_slice` must release `catching_up` for its token and exit without starting an orphaned
  /// unowed cut.
  #[test]
  fn a_stale_catch_up_wake_after_a_cut_commits_does_not_orphan_a_cut_or_spin_borrow_closed() {
    /// Shape: read-only shard borrows closed after the stale catch-up wake exits.
    const READ_BORROWS: usize = 50;
    let (still_catching_after_borrow, keep_going, catching_after_wake, in_flight_after_wake, paid) =
      crate::daemon::audit_on_shard(|state| {
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(STARVED_PAGE));
        let _begun = starved_cut(state);
        assert!(state.image_encoder.owed(), "cut 1 owed");
        let token = state
          .image_encoder
          .catch_up_token()
          .expect("starved_cut spawned catch-up task");

        // `borrow_closed` pays for and commits Cut #1 while the spawned catch-up task is yielded.
        let objects = granule_objects(state, (ENTRIES, LENT_STEP_OBJECTS));
        let_go(state, &objects);
        crate::content_holder::borrow_closed(state);
        while state.image_encoder.owed() {
          let _ = crate::content_holder::image_catch_up_step(state);
        }
        let still_catching = state.image_encoder.catch_up_reading().0;
        assert!(!state.image_encoder.cut_is_in_flight(), "cut 1 committed");

        // Subsequent mutations dirty pages and hold frees so `due() == true` while `owed() == false`.
        let more = granule_objects(state, (ENTRIES + LENT_STEP_OBJECTS, STARVED_BATCH * 4));
        crate::verbs::publish_shard(state).unwrap();
        while state.image_encoder.owed() {
          let _ = crate::content_holder::image_catch_up_step(state);
        }
        let_go(state, &more);
        crate::content_holder::image_drain(state);
        assert!(state.image_encoder.due(), "dirty pages are due");
        assert!(!state.image_encoder.owed(), "no publication is owed");

        // The stale `image_catch_up` task wakes from `yield_now().await`.
        let keep_going = crate::content_holder::image_catch_up_task_slice(state, token);
        let catching_after = state.image_encoder.catch_up_reading().0;
        let in_flight_after = state.image_encoder.cut_is_in_flight();

        let paid_before = state
          .refusals
          .get(crate::content_holder::IMAGE_CUT_PAID_SLICES)
          .copied()
          .unwrap_or(0);
        for _ in 0..READ_BORROWS {
          crate::content_holder::borrow_closed(state);
        }
        let paid_after = state
          .refusals
          .get(crate::content_holder::IMAGE_CUT_PAID_SLICES)
          .copied()
          .unwrap_or(0);
        crate::content_holder::TEST_PAGE_BYTES.with(|bytes| bytes.set(0));
        (
          still_catching,
          keep_going,
          catching_after,
          in_flight_after,
          paid_after - paid_before,
        )
      });
    assert!(
      still_catching_after_borrow,
      "borrow_closed must not clear catching_up owned by a live image_catch_up task"
    );
    assert!(!keep_going, "stale catch-up wake must exit immediately");
    assert!(
      !catching_after_wake,
      "exiting catch-up task must release catching_up"
    );
    assert!(
      !in_flight_after_wake,
      "stale catch-up wake must not begin an orphaned unowed cut"
    );
    assert_eq!(
      paid, 0,
      "read borrows after stale wake must run 0 paid slices"
    );
  }
}
