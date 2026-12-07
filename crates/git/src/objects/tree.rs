//! A tree object (A-590): its entries, each `<mode> SP <name> NUL <id>`, read as git's `decode_tree_entry` reads them
//! (tree-walk.c, with `parse_mode` from object.h), written back byte for byte, ordered as git orders them, and checked
//! as git's `fsck_tree` (fsck.c) checks them.
//!
//! An entry's mode is kept as written as well as read. git reads the octal digits into 32 bits and keeps the low 16, so
//! `1100644` reads as `100644`; and a mode written with a leading zero (`040000`), which old git wrote and fsck now
//! warns of (`zeroPaddedFilemode`), is served as written. A new entry takes one of the five modes git writes
//! ([`Mode`]), in the text git writes for it.

use core::cmp::Ordering;

use super::fsck::{FsckId, Report, Strictness};
use super::{ObjectRefused, Refusal, dotgit};
use crate::object_name::{Kind, MAX_RAW_LEN, ObjectFormat, ObjectId, SHA1_RAW_LEN};
use crate::out::Out;
use crate::{Admission, PastAdmission};

/// Format: a mode's file-type bits (`S_IFMT`).
const S_IFMT: u16 = 0o170000;
/// Format: a regular file's file type (`S_IFREG`).
const S_IFREG: u16 = 0o100000;
/// Format: a directory's file type (`S_IFDIR`), and the mode git writes for a subtree.
const S_IFDIR: u16 = 0o040000;
/// Format: a symbolic link's file type (`S_IFLNK`), and the mode git writes for one.
const S_IFLNK: u16 = 0o120000;
/// Format: a submodule's commit (object.h's `S_IFGITLINK`), and the mode git writes for one.
const S_IFGITLINK: u16 = 0o160000;
/// Format: a regular file git writes as not executable, `S_IFREG | 0644`.
const MODE_FILE: u16 = 0o100644;
/// Format: a regular file git writes as executable, `S_IFREG | 0755`.
const MODE_EXECUTABLE: u16 = 0o100755;
/// Format: the nonstandard mode git wrote "early on when we honored the full set of mode bits" (fsck.c), `S_IFREG |
/// 0664`: standard unless the check is strict.
const MODE_GROUP_WRITABLE: u16 = 0o100664;
/// Format: the owner's execute bit, by which git's checkout reads a regular file as executable or not
/// (`ce_permissions`, read-cache-ll.h).
const OWNER_EXECUTE: u16 = 0o100;
/// Format: the longest name fsck accepts without `largePathname`, in bytes (fsck.c's `max_tree_entry_len`, the default
/// of `fsck.largePathname`).
const LARGE_PATHNAME: usize = 4096;
/// Format: the fewest bytes `decode_tree_entry` reads an entry from besides its object id ("size < hashsz + 3").
const ENTRY_LEAST: usize = 3;
/// Format: the highest octal digit (`parse_mode`: "c < '0' || c > '7'").
const LAST_OCTAL_DIGIT: u8 = b'7';
/// Format: the bits one octal digit carries (`parse_mode`: `mode << 3`).
const OCTAL_DIGIT_BITS: u32 = 3;
/// Format: the byte between a path's components (`find_tree_entry`: "name\[entrylen\] != '/'").
const PATH_SEPARATOR: &[u8] = b"/";
/// Format: bytes scanned per SWAR word in tree-entry name and prefix comparisons.
const WORD_BYTES: usize = core::mem::size_of::<u64>();
/// Format: Mycroft SWAR low-bit broadcast (`0x01` in every lane) for zero-byte detection.
const SWAR_LO: u64 = u64::from_le_bytes([0x01; WORD_BYTES]);
/// Format: Mycroft SWAR high-bit broadcast (`0x80` in every lane) for zero-byte detection.
const SWAR_HI: u64 = u64::from_le_bytes([0x80; WORD_BYTES]);
/// Format: broadcast `/` byte for fused SWAR separator scanning.
const SWAR_SLASH: u64 = u64::from_le_bytes([b'/'; WORD_BYTES]);
/// Format: broadcast `\` byte for fused SWAR separator scanning.
const SWAR_BACKSLASH: u64 = u64::from_le_bytes([b'\\'; WORD_BYTES]);
/// Format: mask selecting the low 7 bytes (`<6-digit mode> SP`) of a little-endian `u64`.
const PREFIX7_MASK: u64 = u64::from_le_bytes([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
/// Format: mask selecting the low 6 bytes (`<5-digit mode> SP`) of a little-endian `u64`.
const PREFIX6_MASK: u64 = u64::from_le_bytes([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0]);
/// Format: byte offset of the name after a standard 6-digit mode and its trailing space.
const STANDARD_SIX_NAME_FROM: usize = b"100644 ".len();
/// Format: byte offset of the name after a standard 5-digit directory mode and its trailing space.
const STANDARD_FIVE_NAME_FROM: usize = b"40000 ".len();
/// Format: little-endian packed prefix for `100644 `.
const PREFIX_FILE: u64 = pack_prefix7(b"100644 ");
/// Format: little-endian packed prefix for `100755 `.
const PREFIX_EXEC: u64 = pack_prefix7(b"100755 ");
/// Format: little-endian packed prefix for `120000 `.
const PREFIX_SYMLINK: u64 = pack_prefix7(b"120000 ");
/// Format: little-endian packed prefix for `160000 `.
const PREFIX_GITLINK: u64 = pack_prefix7(b"160000 ");
/// Format: little-endian packed prefix for `40000 `.
const PREFIX_DIR: u64 = pack_prefix6(b"40000 ");
/// Format: all-zero SHA-1 object id (`nullSha1`).
const SHA1_NULL_ID: [u8; SHA1_RAW_LEN] = [0; SHA1_RAW_LEN];
/// Format: all-zero SHA-256 object id (`nullSha1`).
const SHA256_NULL_ID: [u8; MAX_RAW_LEN] = [0; MAX_RAW_LEN];

/// Format: packs a 6-digit mode and trailing space into the low 56 bits of a little-endian `u64`.
const fn pack_prefix7(&[b0, b1, b2, b3, b4, b5, b6]: &[u8; STANDARD_SIX_NAME_FROM]) -> u64 {
  u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, 0])
}

/// Format: packs a 5-digit mode and trailing space into the low 48 bits of a little-endian `u64`.
const fn pack_prefix6(&[b0, b1, b2, b3, b4, b5]: &[u8; STANDARD_FIVE_NAME_FROM]) -> u64 {
  u64::from_le_bytes([b0, b1, b2, b3, b4, b5, 0, 0])
}

/// A mode git writes: one of the five `fsck_tree` takes as standard. Each is written as git writes it (`%o`: no
/// leading zero, so a subtree is `40000`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
  /// A regular file, `100644`.
  File,
  /// An executable regular file, `100755`.
  Executable,
  /// A symbolic link, whose blob holds its target, `120000`.
  Symlink,
  /// A subtree, `40000`.
  Directory,
  /// A submodule's commit, `160000`.
  Gitlink,
}

impl Mode {
  /// Format: every mode git writes, the five `fsck_tree` takes as standard.
  pub const ALL: [Mode; 5] = [
    Mode::File,
    Mode::Executable,
    Mode::Symlink,
    Mode::Directory,
    Mode::Gitlink,
  ];

  /// The mode's bits.
  pub const fn bits(self) -> u16 {
    match self {
      Mode::File => MODE_FILE,
      Mode::Executable => MODE_EXECUTABLE,
      Mode::Symlink => S_IFLNK,
      Mode::Directory => S_IFDIR,
      Mode::Gitlink => S_IFGITLINK,
    }
  }

  /// The text git writes for the mode in a tree.
  pub const fn text(self) -> &'static [u8] {
    match self {
      Mode::File => b"100644",
      Mode::Executable => b"100755",
      Mode::Symlink => b"120000",
      Mode::Directory => b"40000",
      Mode::Gitlink => b"160000",
    }
  }

  /// The mode git writes with these bits, if any.
  pub const fn from_bits(bits: u16) -> Option<Mode> {
    match bits {
      MODE_FILE => Some(Mode::File),
      MODE_EXECUTABLE => Some(Mode::Executable),
      S_IFLNK => Some(Mode::Symlink),
      S_IFDIR => Some(Mode::Directory),
      S_IFGITLINK => Some(Mode::Gitlink),
      _ => None,
    }
  }
}

/// One entry of a tree, as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
  /// The mode's octal digits as written (`100644`, or a zero-padded `040000`).
  pub mode_text: &'a [u8],
  /// The mode git reads from them (`parse_mode`: the low 16 bits).
  pub mode: u16,
  /// The name.
  pub name: &'a [u8],
  /// The object id: raw bytes, the repository's hash length of them.
  pub id: &'a [u8],
}

impl<'a> Entry<'a> {
  /// A new entry as git writes one: `mode` in git's text, `name`, and `id`'s raw bytes.
  pub fn new(mode: Mode, name: &'a [u8], id: &'a [u8]) -> Self {
    Self {
      mode_text: mode.text(),
      mode: mode.bits(),
      name,
      id,
    }
  }

  /// Whether the entry is a subtree (`S_ISDIR`): it orders as if its name ended with `/`.
  pub fn is_dir(&self) -> bool {
    self.mode & S_IFMT == S_IFDIR
  }

  /// Whether the entry is a symbolic link (`S_ISLNK`).
  pub fn is_symlink(&self) -> bool {
    self.mode & S_IFMT == S_IFLNK
  }

  /// The type of object the entry names, by its mode (object.h's `object_type`): a subtree a tree, a submodule's link
  /// a commit, and anything else a blob.
  pub fn kind(&self) -> Kind {
    match self.mode & S_IFMT {
      S_IFDIR => Kind::Tree,
      S_IFGITLINK => Kind::Commit,
      _ => Kind::Blob,
    }
  }

  /// The mode, when it is one git writes.
  pub fn standard_mode(&self) -> Option<Mode> {
    Mode::from_bits(self.mode)
  }

  /// The mode git's tree walk reads the entry with, which a checkout writes: `decode_tree_entry` applies `canon_mode`
  /// to every mode it reads \[C: tree-walk.c, read-cache-ll.h, git v2.50.1\]. A regular file is executable when its
  /// owner's execute bit is set and a plain file otherwise, so a legacy `100664` reads as `100644`; a symbolic link and
  /// a directory read as themselves; any other mode, one of no known type included, reads as a submodule's link.
  /// Stock git 2.50.1 reads `100600` and `100664` as `100644`, `100700` and `100775` as `100755`, and `644` as
  /// `160000` (`git ls-tree`, and `git ls-files -s` after `git read-tree`, 2026-11-19).
  pub fn canonical_mode(&self) -> Mode {
    match self.mode & S_IFMT {
      S_IFREG if self.mode & OWNER_EXECUTE != 0 => Mode::Executable,
      S_IFREG => Mode::File,
      S_IFLNK => Mode::Symlink,
      S_IFDIR => Mode::Directory,
      _ => Mode::Gitlink,
    }
  }

  /// The entry's object id in `format`; none when its bytes are not that format's length.
  pub fn object_id(&self, format: ObjectFormat) -> Option<ObjectId> {
    ObjectId::from_bytes(format, self.id)
  }

  /// Writes the entry as it was read.
  pub fn write(&self, out: &mut impl Out) {
    out.put(self.mode_text);
    out.put(b" ");
    out.put(self.name);
    out.put(b"\0");
    out.put(self.id);
  }
}

/// git's order of two entries (`base_name_compare`, tree.c): their names byte by byte, a subtree's read as if it ended
/// with `/`. A new tree is written in this order.
pub fn compare(a: &Entry<'_>, b: &Entry<'_>) -> Ordering {
  let shared = a.name.len().min(b.name.len());
  compare_prefix(a.name, b.name).then_with(|| after_shared(a, shared).cmp(&after_shared(b, shared)))
}

/// Compares the shared prefix `a[..min(a.len(), b.len())]` against `b[..min(a.len(), b.len())]`
/// in big-endian `u64` words without calling libc `memcmp`.
#[inline]
fn compare_prefix(a: &[u8], b: &[u8]) -> Ordering {
  if let (Some(aw), Some(bw)) = (a.first_chunk::<WORD_BYTES>(), b.first_chunk::<WORD_BYTES>()) {
    let av = u64::from_be_bytes(*aw);
    let bv = u64::from_be_bytes(*bw);
    if av != bv {
      return av.cmp(&bv);
    }
    return compare_prefix_tail(
      a.get(WORD_BYTES..).unwrap_or_default(),
      b.get(WORD_BYTES..).unwrap_or_default(),
    );
  }
  compare_prefix_short(a, b)
}

/// Continues [`compare_prefix`] past an equal leading 8-byte word.
#[inline]
fn compare_prefix_tail(a: &[u8], b: &[u8]) -> Ordering {
  let shared = a.len().min(b.len());
  let a_head = a.get(..shared).unwrap_or_default();
  let b_head = b.get(..shared).unwrap_or_default();
  let (a_words, a_rem) = a_head.as_chunks::<WORD_BYTES>();
  let (b_words, b_rem) = b_head.as_chunks::<WORD_BYTES>();
  for (aw, bw) in a_words.iter().zip(b_words) {
    let av = u64::from_be_bytes(*aw);
    let bv = u64::from_be_bytes(*bw);
    if av != bv {
      return av.cmp(&bv);
    }
  }
  compare_prefix_short(a_rem, b_rem)
}

/// Compares two slices of length `< 8` over their shared prefix.
#[inline]
fn compare_prefix_short(a: &[u8], b: &[u8]) -> Ordering {
  for (&ab, &bb) in a.iter().zip(b) {
    if ab != bb {
      return ab.cmp(&bb);
    }
  }
  Ordering::Equal
}

/// The byte of `entry`'s name after its first `shared`, or, past the name's end, `/` for a subtree and the NUL that
/// ends a C string for anything else.
fn after_shared(entry: &Entry<'_>, shared: usize) -> u8 {
  match entry.name.get(shared) {
    Some(byte) => *byte,
    None if entry.is_dir() => b'/',
    None => b'\0',
  }
}

/// Writes `entries` in the order given: a tree's content. A new tree's entries are sorted by [`compare`] first.
pub fn write_entries(entries: &[Entry<'_>], out: &mut impl Out) {
  for entry in entries {
    entry.write(out);
  }
}

/// A tree: its entries in the order written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree<'a> {
  /// The entries.
  entries: Vec<Entry<'a>>,
}

impl<'a> Tree<'a> {
  /// Parses `bytes`, a tree's content in a repository of `format`, as git's tree walk reads it: refused at the first
  /// entry git cannot read, as `fsck` reports `badTree` of it; otherwise every entry, counted and charged to
  /// `admission` before any is kept. A tree whose names or order fsck finds fault with is still read: judging it is
  /// [`fsck`]'s.
  pub fn parse(
    bytes: &'a [u8],
    format: ObjectFormat,
    admission: &mut Admission,
  ) -> Result<Self, ObjectRefused> {
    let item_bytes = crate::to_u64(core::mem::size_of::<Entry<'a>>()).max(1);
    let max_entries =
      usize::try_from(admission.left().checked_div(item_bytes).unwrap_or(0)).unwrap_or(usize::MAX);
    let mut kept = Vec::new();
    let mut count = 0_usize;
    for entry in entries(bytes, format) {
      let entry = entry?;
      count = count.saturating_add(1);
      if count <= max_entries {
        kept.push(entry);
      }
    }
    admission
      .charge_items::<Entry<'a>>(count)
      .map_err(|past| ObjectRefused {
        at: 0,
        refusal: Refusal::PastAdmission(past),
      })?;
    Ok(Self { entries: kept })
  }

  /// The entries in the order written.
  pub fn entries(&self) -> &[Entry<'a>] {
    &self.entries
  }

  /// The entry git's tree walk finds for `path`, and the path left below it (`tree-walk.c` `find_tree_entry`, git
  /// v2.50.1; A-640 part 4, a `sparse:oid` filter's `<rev>:<path>`): the entry named `path`, nothing left; or the
  /// directory named `path`'s first component, what follows its `/` left (nothing for a trailing `/`). The entries are
  /// searched in the order written, as git searches them: one longer than `path` or before its start is passed over,
  /// and one after its start ends the search, as does a file or a submodule where a directory is wanted, so in a tree
  /// whose entries are out of order this finds what git finds.
  pub fn find<'p>(&self, path: &'p [u8]) -> Option<(&Entry<'a>, &'p [u8])> {
    for entry in &self.entries {
      let Some(start) = path.get(..entry.name.len()) else {
        continue;
      };
      match start.cmp(entry.name) {
        Ordering::Greater => continue,
        Ordering::Less => return None,
        Ordering::Equal => {}
      }
      let after = path.get(entry.name.len()..).unwrap_or_default();
      if after.is_empty() {
        return Some((entry, after));
      }
      let Some(below) = after.strip_prefix(PATH_SEPARATOR) else {
        continue;
      };
      return entry.is_dir().then_some((entry, below));
    }
    None
  }

  /// Writes the tree as it was read.
  pub fn write(&self, out: &mut impl Out) {
    write_entries(&self.entries, out);
  }
}

/// Decoded mode prefix of a tree entry: raw mode digits, parsed low 16 bits, byte offset where the
/// entry name starts (past the space), and whether it matched one of git's five unpadded standard
/// modes.
struct ParsedMode<'a> {
  text: &'a [u8],
  bits: u16,
  name_from: usize,
  standard_unpadded: bool,
}

/// Decoded tree entry paired with properties already established during the single-pass scan.
struct ScannedEntry<'a> {
  entry: Entry<'a>,
  standard_unpadded: bool,
  has_slash: bool,
  has_backslash: bool,
}

/// Checks whether a non-empty tree ends with `b'\0'` followed by `raw` hash bytes.
#[inline]
fn tree_ends_well(bytes: &[u8], raw: usize) -> bool {
  bytes
    .len()
    .checked_sub(raw.saturating_add(1))
    .and_then(|nul| bytes.get(nul))
    == Some(&b'\0')
}

/// Mycroft SWAR zero-byte lane mask: non-zero iff at least one byte in `word` is zero, with the
/// lowest set bit at bit `8 * k + 7` for the first zero byte index `k`.
#[inline(always)]
const fn zero_byte_mask(word: u64) -> u64 {
  word.wrapping_sub(SWAR_LO) & !word & SWAR_HI
}

/// Finds the first `b'\0'` byte in `tail` using 8-byte SWAR words.
#[inline]
fn scan_nul(tail: &[u8]) -> Option<usize> {
  let (chunks, remainder) = tail.as_chunks::<WORD_BYTES>();
  let mut offset = 0_usize;
  for chunk in chunks {
    let nul = zero_byte_mask(u64::from_le_bytes(*chunk));
    if nul != 0 {
      let in_word = usize::try_from(nul.trailing_zeros() / u8::BITS).unwrap_or(0);
      return Some(offset.saturating_add(in_word));
    }
    offset = offset.saturating_add(WORD_BYTES);
  }
  remainder
    .iter()
    .position(|byte| *byte == b'\0')
    .map(|at| offset.saturating_add(at))
}

/// Finds the first `b'\0'` byte in `tail` and records whether any byte strictly before that NUL
/// was `/` or `\`, in one 8-byte SWAR pass.
#[inline]
fn scan_name_and_seps(tail: &[u8]) -> Option<(usize, bool, bool)> {
  let (chunks, remainder) = tail.as_chunks::<WORD_BYTES>();
  let mut offset = 0_usize;
  let mut slash_acc = 0_u64;
  let mut backslash_acc = 0_u64;
  for chunk in chunks {
    let word = u64::from_le_bytes(*chunk);
    let nul = zero_byte_mask(word);
    let slash = zero_byte_mask(word ^ SWAR_SLASH);
    let backslash = zero_byte_mask(word ^ SWAR_BACKSLASH);
    if nul != 0 {
      let before_nul = nul.isolate_lowest_one().wrapping_sub(1);
      let has_slash = (slash_acc | (slash & before_nul)) != 0;
      let has_backslash = (backslash_acc | (backslash & before_nul)) != 0;
      let in_word = usize::try_from(nul.trailing_zeros() / u8::BITS).unwrap_or(0);
      return Some((offset.saturating_add(in_word), has_slash, has_backslash));
    }
    slash_acc |= slash;
    backslash_acc |= backslash;
    offset = offset.saturating_add(WORD_BYTES);
  }
  scan_name_and_seps_tail(remainder, offset, slash_acc != 0, backslash_acc != 0)
}

/// Scalar remainder scan for [`scan_name_and_seps`] when no NUL appeared in full 8-byte chunks.
#[cold]
fn scan_name_and_seps_tail(
  remainder: &[u8],
  offset: usize,
  mut has_slash: bool,
  mut has_backslash: bool,
) -> Option<(usize, bool, bool)> {
  for (at, &byte) in remainder.iter().enumerate() {
    if byte == b'\0' {
      return Some((offset.saturating_add(at), has_slash, has_backslash));
    }
    has_slash |= byte == b'/';
    has_backslash |= byte == b'\\';
  }
  None
}

/// Fast-paths git's five unpadded standard modes (`100644 `, `40000 `, `100755 `, `120000 `,
/// `160000 `) in one `u64` load, falling back to general octal parsing for nonstandard,
/// zero-padded, wrapped, or malformed modes.
#[inline]
fn parse_entry_mode(rest: &[u8], from: usize) -> Result<ParsedMode<'_>, ObjectRefused> {
  if let Some(head) = rest.first_chunk::<WORD_BYTES>() {
    let word = u64::from_le_bytes(*head);
    let seven = word & PREFIX7_MASK;
    if seven == PREFIX_FILE {
      return Ok(ParsedMode {
        text: Mode::File.text(),
        bits: MODE_FILE,
        name_from: STANDARD_SIX_NAME_FROM,
        standard_unpadded: true,
      });
    }
    if (word & PREFIX6_MASK) == PREFIX_DIR {
      return Ok(ParsedMode {
        text: Mode::Directory.text(),
        bits: S_IFDIR,
        name_from: STANDARD_FIVE_NAME_FROM,
        standard_unpadded: true,
      });
    }
    if let Some(parsed) = parse_rare_standard_mode(seven) {
      return Ok(parsed);
    }
  }
  parse_mode_general(rest, from)
}

/// Matches the three less-frequent standard 6-digit modes (`100755 `, `120000 `, `160000 `).
#[inline]
fn parse_rare_standard_mode(seven: u64) -> Option<ParsedMode<'static>> {
  let (mode, bits) = match seven {
    PREFIX_EXEC => (Mode::Executable, MODE_EXECUTABLE),
    PREFIX_SYMLINK => (Mode::Symlink, S_IFLNK),
    PREFIX_GITLINK => (Mode::Gitlink, S_IFGITLINK),
    _ => return None,
  };
  Some(ParsedMode {
    text: mode.text(),
    bits,
    name_from: STANDARD_SIX_NAME_FROM,
    standard_unpadded: true,
  })
}

/// General octal mode parser matching git's `parse_mode` (32-bit wrapping shift, low 16 kept) and
/// `decode_tree_entry` (`MalformedMode` on empty digits, non-octal digit, or missing space).
#[cold]
fn parse_mode_general(rest: &[u8], from: usize) -> Result<ParsedMode<'_>, ObjectRefused> {
  let mut wide = 0_u32;
  let mut space = 0_usize;
  for (at, &byte) in rest.iter().enumerate() {
    if (b'0'..=LAST_OCTAL_DIGIT).contains(&byte) {
      wide = wide
        .wrapping_shl(OCTAL_DIGIT_BITS)
        .wrapping_add(u32::from(byte.wrapping_sub(b'0')));
      continue;
    }
    if at > 0 && byte == b' ' {
      space = at;
      break;
    }
    return Err(ObjectRefused {
      at: from,
      refusal: Refusal::MalformedMode,
    });
  }
  if space == 0 {
    return Err(ObjectRefused {
      at: from,
      refusal: Refusal::MalformedMode,
    });
  }
  let text = rest.get(..space).unwrap_or_default();
  let bits = u16::try_from(wide & u32::from(u16::MAX)).unwrap_or(u16::MAX);
  Ok(ParsedMode {
    text,
    bits,
    name_from: space.saturating_add(1),
    standard_unpadded: false,
  })
}

/// Decodes the entry at `from` as `decode_tree_entry` does, assuming `bytes` was already checked
/// to end with `b'\0'` followed by `format.raw_len()` bytes when `tail_checked` is true.
fn entry_at_checked(
  bytes: &[u8],
  from: usize,
  format: ObjectFormat,
  tail_checked: bool,
) -> Result<(Entry<'_>, usize), ObjectRefused> {
  let refused = |at: usize, refusal: Refusal| ObjectRefused { at, refusal };
  let rest = bytes.get(from..).unwrap_or_default();
  let raw = format.raw_len();
  if !tail_checked && !tree_ends_well(rest, raw) {
    return Err(refused(from, Refusal::TooShortTree));
  }
  if rest.len() < raw.saturating_add(ENTRY_LEAST) {
    return Err(refused(from, Refusal::TooShortTree));
  }
  let parsed = parse_entry_mode(rest, from)?;
  // The NUL the check above found ends the name at the latest.
  let name_len = rest
    .get(parsed.name_from..)
    .and_then(scan_nul)
    .ok_or_else(|| refused(from, Refusal::TooShortTree))?;
  if name_len == 0 {
    return Err(refused(
      from.saturating_add(parsed.name_from),
      Refusal::EmptyName,
    ));
  }
  let id_from = parsed.name_from.saturating_add(name_len).saturating_add(1);
  let next = id_from.saturating_add(raw);
  let (Some(name), Some(id)) = (
    rest.get(parsed.name_from..id_from.saturating_sub(1)),
    rest.get(id_from..next),
  ) else {
    return Err(refused(from, Refusal::TooShortTree));
  };
  let entry = Entry {
    mode_text: parsed.text,
    mode: parsed.bits,
    name,
    id,
  };
  Ok((entry, from.saturating_add(next)))
}

/// Decodes one entry at `from` for [`fsck_each`], fusing mode fast-path and NUL/`/`/`\` scanning.
/// Caller must verify `tree_ends_well(bytes, raw)` once before calling.
#[inline]
fn decode_for_fsck(
  bytes: &[u8],
  from: usize,
  raw: usize,
) -> Result<(ScannedEntry<'_>, usize), ObjectRefused> {
  let refused = |at: usize, refusal: Refusal| ObjectRefused { at, refusal };
  let rest = bytes.get(from..).unwrap_or_default();
  if rest.len() < raw.saturating_add(ENTRY_LEAST) {
    return Err(refused(from, Refusal::TooShortTree));
  }
  let parsed = parse_entry_mode(rest, from)?;
  let (name_len, has_slash, has_backslash) = rest
    .get(parsed.name_from..)
    .and_then(scan_name_and_seps)
    .ok_or_else(|| refused(from, Refusal::TooShortTree))?;
  if name_len == 0 {
    return Err(refused(
      from.saturating_add(parsed.name_from),
      Refusal::EmptyName,
    ));
  }
  let id_from = parsed.name_from.saturating_add(name_len).saturating_add(1);
  let next = id_from.saturating_add(raw);
  let (Some(name), Some(id)) = (
    rest.get(parsed.name_from..id_from.saturating_sub(1)),
    rest.get(id_from..next),
  ) else {
    return Err(refused(from, Refusal::TooShortTree));
  };
  let entry = Entry {
    mode_text: parsed.text,
    mode: parsed.bits,
    name,
    id,
  };
  Ok((
    ScannedEntry {
      entry,
      standard_unpadded: parsed.standard_unpadded,
      has_slash,
      has_backslash,
    },
    from.saturating_add(next),
  ))
}

/// Decodes the entry at `from` as `decode_tree_entry` does: the entry and where the next begins, or the refusal.
fn entry_at(
  bytes: &[u8],
  from: usize,
  format: ObjectFormat,
) -> Result<(Entry<'_>, usize), ObjectRefused> {
  entry_at_checked(bytes, from, format, false)
}

/// The entry of the tree `bytes` that begins at `from` and where the next begins, read alone (A-752 part 2b: a tree
/// listed an entry a unit, as [`Tree::parse`] reads each); none past the last entry; or the refusal [`Tree::parse`]
/// gives the tree there.
pub fn entry_after(
  bytes: &[u8],
  from: usize,
  format: ObjectFormat,
) -> Result<Option<(Entry<'_>, usize)>, ObjectRefused> {
  if from >= bytes.len() {
    return Ok(None);
  }
  entry_at(bytes, from, format).map(Some)
}

/// Every entry of `bytes` in order, ending at the first refusal.
pub fn entries(
  bytes: &[u8],
  format: ObjectFormat,
) -> impl Iterator<Item = Result<Entry<'_>, ObjectRefused>> {
  let raw = format.raw_len();
  let ends_well = bytes.is_empty() || tree_ends_well(bytes, raw);
  let mut from = 0;
  let mut stopped = false;
  core::iter::from_fn(move || {
    if stopped || from >= bytes.len() {
      return None;
    }
    if !ends_well {
      stopped = true;
      return Some(Err(ObjectRefused {
        at: from,
        refusal: Refusal::TooShortTree,
      }));
    }
    match entry_at_checked(bytes, from, format, true) {
      Ok((entry, next)) => {
        from = next;
        Some(Ok(entry))
      }
      Err(refused) => {
        stopped = true;
        Some(Err(refused))
      }
    }
  })
}

/// What [`fsck`] found in a tree: its report, and the ids of the `.gitmodules` and `.gitattributes` blobs it names,
/// which git checks as those files once it holds them (`gitmodules_found`, `gitattributes_found`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked<'a> {
  /// The findings, in git's order.
  pub report: Report,
  /// The raw ids of the entries named `.gitmodules` (in any spelling HFS+ or NTFS resolves, a part after a backslash
  /// included) that are not symbolic links.
  pub gitmodules: Vec<&'a [u8]>,
  /// The raw ids of the entries named `.gitattributes` that are not symbolic links.
  pub gitattributes: Vec<&'a [u8]>,
}

/// What `verify_ordered` (fsck.c) says of two neighbouring entries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
  /// In order.
  Ordered,
  /// Out of order (`TREE_UNORDERED`).
  Unordered,
  /// The same name twice, a file's and a subtree's included (`TREE_HAS_DUPS`).
  Duplicate,
}

/// `is_less_than_slash`: a byte that sorts after the NUL and before `/`.
fn below_slash(byte: u8) -> bool {
  byte != b'\0' && byte < b'/'
}

/// Keeps `item` on `kept`, its room charged to `admission` first.
fn keep<T>(kept: &mut Vec<T>, item: T, admission: &mut Admission) -> Result<(), PastAdmission> {
  admission.charge_items::<T>(1)?;
  kept.push(item);
  Ok(())
}

/// Minimal predecessor state retained across entries in [`fsck_each`] for [`verify_ordered`]:
/// only the previous entry's name and whether it was a directory (24 bytes vs 64 bytes for
/// `Option<Entry>`).
#[derive(Clone, Copy)]
struct PrevEntry<'a> {
  name: &'a [u8],
  is_dir: bool,
}

/// Byte after `shared` of a `(name, is_dir)` entry for [`verify_ordered_prefix`].
fn after_shared_parts(name: &[u8], is_dir: bool, shared: usize) -> u8 {
  match name.get(shared) {
    Some(byte) => *byte,
    None if is_dir => b'/',
    None => b'\0',
  }
}

/// `verify_ordered` (fsck.c): orders entry `b` after `a`. `candidates` keeps the files whose name a later subtree could
/// repeat with only other entries between them (`foo`, then `foo.bar`, then `foo/`), each charged to `admission`.
#[inline]
fn verify_ordered<'a>(
  a: PrevEntry<'a>,
  b: &Entry<'a>,
  candidates: &mut Vec<&'a [u8]>,
  admission: &mut Admission,
) -> Result<Order, PastAdmission> {
  match compare_prefix(a.name, b.name) {
    Ordering::Less => Ok(Order::Ordered),
    Ordering::Greater => Ok(Order::Unordered),
    Ordering::Equal => verify_ordered_prefix(a, b, candidates, admission),
  }
}

/// Handles `verify_ordered` when one entry's name is an exact prefix of the other (equal names,
/// file-before-dash candidate push, or subtree-after-dash candidate duplicate check).
#[cold]
fn verify_ordered_prefix<'a>(
  a: PrevEntry<'a>,
  b: &Entry<'a>,
  candidates: &mut Vec<&'a [u8]>,
  admission: &mut Admission,
) -> Result<Order, PastAdmission> {
  if a.name.len() == b.name.len() {
    return Ok(Order::Duplicate);
  }
  let shared = a.name.len().min(b.name.len());
  let c1 = after_shared_parts(a.name, a.is_dir, shared);
  let c2 = after_shared_parts(b.name, b.is_dir(), shared);
  if c1 == b'\0' && below_slash(c2) {
    keep(candidates, a.name, admission)?;
  } else if c2 == b'/' && below_slash(c1) && repeats_a_candidate(b.name, candidates) {
    return Ok(Order::Duplicate);
  }
  Ok(if c1 < c2 {
    Order::Ordered
  } else {
    Order::Unordered
  })
}

/// `verify_ordered`'s look back from a subtree named `dir`: pops the candidates `dir` cannot repeat, and says whether
/// it repeats one. A candidate `dir` begins with, followed by a byte below `/`, could still be repeated by a later
/// subtree, so it stays.
fn repeats_a_candidate(dir: &[u8], candidates: &mut Vec<&[u8]>) -> bool {
  while let Some(file) = candidates.pop() {
    let Some(rest) = dir.strip_prefix(file) else {
      continue;
    };
    match rest.first() {
      None => return true,
      Some(next) if below_slash(*next) => {
        candidates.push(file);
        return false;
      }
      Some(_) => {}
    }
  }
  false
}

/// Format: flag bit for `FsckId::NullSha1`.
const FLAG_NULL_ID: u16 = 1 << 0;
/// Format: flag bit for `FsckId::FullPathname`.
const FLAG_FULL_PATH: u16 = 1 << 1;
/// Format: flag bit for `FsckId::HasDot`.
const FLAG_DOT: u16 = 1 << 2;
/// Format: flag bit for `FsckId::HasDotdot`.
const FLAG_DOTDOT: u16 = 1 << 3;
/// Format: flag bit for `FsckId::HasDotgit`.
const FLAG_DOTGIT: u16 = 1 << 4;
/// Format: flag bit for `FsckId::ZeroPaddedFilemode`.
const FLAG_ZERO_PADDED: u16 = 1 << 5;
/// Format: flag bit for `FsckId::BadFilemode`.
const FLAG_BAD_MODE: u16 = 1 << 6;
/// Format: flag bit for `FsckId::DuplicateEntries`.
const FLAG_DUPLICATE: u16 = 1 << 7;
/// Format: flag bit for `FsckId::TreeNotSorted`.
const FLAG_UNSORTED: u16 = 1 << 8;
/// Format: flag bit for `FsckId::LargePathname`.
const FLAG_LARGE_NAME: u16 = 1 << 9;

/// The flags `fsck_tree` raises over a whole tree, packed in one bitmask so clean trees skip
/// reporting in a single zero check.
#[derive(Clone, Copy, Default)]
struct Flags(u16);

impl Flags {
  /// Marks `bit` raised.
  #[inline(always)]
  fn set(&mut self, bit: u16) {
    self.0 |= bit;
  }

  /// Whether `bit` is raised.
  #[inline(always)]
  fn has(self, bit: u16) -> bool {
    self.0 & bit != 0
  }

  /// Whether any flag was raised.
  #[inline(always)]
  fn any(self) -> bool {
    self.0 != 0
  }
}

/// Checks `bytes`, a tree of `format`, as git's `fsck_tree` does under `strictness`. What the check keeps beside the
/// bytes (the names a later subtree could repeat, the ids of the special blobs) is charged to `admission` as it grows.
pub fn fsck<'a>(
  bytes: &'a [u8],
  format: ObjectFormat,
  strictness: Strictness,
  admission: &mut Admission,
) -> Result<Checked<'a>, PastAdmission> {
  fsck_each(bytes, format, strictness, admission, |_| {})
}

/// Checks `bytes` as [`fsck`] does while invoking `on_entry` once for each decoded entry in walk
/// order, fusing tree verification with worker-side target deduplication into a single pass.
pub(crate) fn fsck_each<'a>(
  bytes: &'a [u8],
  format: ObjectFormat,
  strictness: Strictness,
  admission: &mut Admission,
  mut on_entry: impl FnMut(&Entry<'a>),
) -> Result<Checked<'a>, PastAdmission> {
  let mut checked = Checked {
    report: Report::new(strictness),
    gitmodules: Vec::new(),
    gitattributes: Vec::new(),
  };
  if bytes.is_empty() {
    return Ok(checked);
  }
  let raw = format.raw_len();
  // git decodes the first entry before its walk (`init_tree_desc_gently`): a tree whose first entry it cannot read is
  // `badTree` and nothing more.
  let Ok((mut current, mut offset)) = decode_first_for_fsck(bytes, raw) else {
    checked.report.report(FsckId::BadTree);
    return Ok(checked);
  };
  let mut flags = Flags::default();
  let mut previous: Option<PrevEntry<'a>> = None;
  let mut candidates = Vec::new();
  loop {
    check_scanned_entry(
      &current,
      format,
      &mut flags,
      (&mut checked, &mut *admission),
    )?;
    on_entry(&current.entry);
    // git decodes the next entry before it judges this one's mode and order (`update_tree_entry_gently`): one it
    // cannot read is `badTree`, reported now, and the walk ends with this entry's mode and order unjudged.
    let next = match decode_next_for_fsck(bytes, offset, raw) {
      Ok(Some((entry, next_offset))) => {
        offset = next_offset;
        Some(entry)
      }
      Ok(None) => None,
      Err(_) => {
        checked.report.report(FsckId::BadTree);
        break;
      }
    };
    judge_mode_and_order(
      &current,
      previous,
      strictness,
      (&mut flags, &mut candidates, admission),
    )?;
    previous = Some(PrevEntry {
      name: current.entry.name,
      is_dir: current.entry.is_dir(),
    });
    match next {
      Some(entry) => current = entry,
      None => break,
    }
  }
  if flags.any() {
    report_flags(flags, &mut checked.report);
  }
  Ok(checked)
}

/// Validates the tree trailer and decodes entry 0 for [`fsck_each`].
#[inline]
fn decode_first_for_fsck(
  bytes: &[u8],
  raw: usize,
) -> Result<(ScannedEntry<'_>, usize), ObjectRefused> {
  if !tree_ends_well(bytes, raw) {
    return Err(ObjectRefused {
      at: 0,
      refusal: Refusal::TooShortTree,
    });
  }
  decode_for_fsck(bytes, 0, raw)
}

/// Decodes the next entry at `offset` for [`fsck_each`], or `Ok(None)` at EOF.
#[inline]
fn decode_next_for_fsck(
  bytes: &[u8],
  offset: usize,
  raw: usize,
) -> Result<Option<(ScannedEntry<'_>, usize)>, ObjectRefused> {
  if offset >= bytes.len() {
    return Ok(None);
  }
  decode_for_fsck(bytes, offset, raw).map(Some)
}

/// Judges `current`'s mode and ordering against `previous` after the next entry decoded cleanly.
#[inline]
fn judge_mode_and_order<'a>(
  current: &ScannedEntry<'a>,
  previous: Option<PrevEntry<'a>>,
  strictness: Strictness,
  (flags, candidates, admission): (&mut Flags, &mut Vec<&'a [u8]>, &mut Admission),
) -> Result<(), PastAdmission> {
  if !current.standard_unpadded && !standard_mode(current.entry.mode, strictness) {
    flags.set(FLAG_BAD_MODE);
  }
  if let Some(previous) = previous {
    match verify_ordered(previous, &current.entry, candidates, admission)? {
      Order::Unordered => flags.set(FLAG_UNSORTED),
      Order::Duplicate => flags.set(FLAG_DUPLICATE),
      Order::Ordered => {}
    }
  }
  Ok(())
}

/// Whether `fsck_tree` takes `mode` as standard under `strictness`: a mode git writes, or the old group-writable file
/// unless the check is strict.
fn standard_mode(mode: u16, strictness: Strictness) -> bool {
  Mode::from_bits(mode).is_some()
    || (mode == MODE_GROUP_WRITABLE && strictness == Strictness::Default)
}

/// Fast-path all-zero object id check: rejects 1 - 2^-64 of non-null digests in one `u64` load
/// before verifying the full fixed-size digest in [`is_null_id_full`].
#[inline]
fn is_null_id(id: &[u8], format: ObjectFormat) -> bool {
  let Some(head) = id.first_chunk::<WORD_BYTES>() else {
    return false;
  };
  if u64::from_ne_bytes(*head) != 0 {
    return false;
  }
  is_null_id_full(id, format)
}

/// Full fixed-array comparison against the all-zero object id once the first 8 bytes are zero.
#[cold]
fn is_null_id_full(id: &[u8], format: ObjectFormat) -> bool {
  match format {
    ObjectFormat::Sha1 => <&[u8; SHA1_RAW_LEN]>::try_from(id).is_ok_and(|raw| *raw == SHA1_NULL_ID),
    ObjectFormat::Sha256 => {
      <&[u8; MAX_RAW_LEN]>::try_from(id).is_ok_and(|raw| *raw == SHA256_NULL_ID)
    }
  }
}

/// The checks `fsck_tree` makes of an entry's name as it reaches it, before it decodes the next.
#[inline]
fn check_scanned_entry<'a>(
  scanned: &ScannedEntry<'a>,
  format: ObjectFormat,
  flags: &mut Flags,
  (checked, admission): (&mut Checked<'a>, &mut Admission),
) -> Result<(), PastAdmission> {
  let entry = &scanned.entry;
  let name = entry.name;
  if is_null_id(entry.id, format) {
    flags.set(FLAG_NULL_ID);
  }
  if !scanned.standard_unpadded && entry.mode_text.first() == Some(&b'0') {
    flags.set(FLAG_ZERO_PADDED);
  }
  if name.len() > LARGE_PATHNAME {
    flags.set(FLAG_LARGE_NAME);
  }
  if scanned.has_slash {
    flags.set(FLAG_FULL_PATH);
  }
  check_special_names(entry, flags, (checked, admission))?;
  if scanned.has_backslash {
    check_backslash_names(entry, flags, (checked, admission))?;
  }
  Ok(())
}

/// NTFS reads a backslash as a separator: the rest of the name after each one is checked as a name
/// of its own (the rest, later backslashes included, as git's `strchr` walk hands it on; not the
/// part up to the next backslash).
#[cold]
fn check_backslash_names<'a>(
  entry: &Entry<'a>,
  flags: &mut Flags,
  (checked, admission): (&mut Checked<'a>, &mut Admission),
) -> Result<(), PastAdmission> {
  let name = entry.name;
  let mut rests = name
    .iter()
    .enumerate()
    .filter(|(_, byte)| **byte == b'\\')
    .map(|(at, _)| name.get(at.saturating_add(1)..).unwrap_or_default());
  rests.try_for_each(|rest| {
    if dotgit::ntfs_dotgit(rest) {
      flags.set(FLAG_DOTGIT);
    }
    if dotgit::ntfs_dotgitmodules(rest) {
      gitmodules(entry, checked, admission)
    } else {
      Ok(())
    }
  })
}

/// Checks `.`, `..`, `.git*`, and symlink-only special names with a single first-byte dispatch.
#[inline]
fn check_special_names<'a>(
  entry: &Entry<'a>,
  flags: &mut Flags,
  (checked, admission): (&mut Checked<'a>, &mut Admission),
) -> Result<(), PastAdmission> {
  let name = entry.name;
  let maybe_dotgit = match name.first().copied().unwrap_or(0) {
    b'.' => check_dot_prefix(name, flags),
    b'g' | b'G' => dotgit::maybe_dotgit_after_g(name),
    b'~' => name.len() >= dotgit::SHORT_NAME_BASE,
    byte => !byte.is_ascii(),
  };
  if maybe_dotgit {
    check_dotgit_names(entry, flags, (checked, admission))?;
  }
  if entry.is_symlink() {
    check_symlink_names(name, maybe_dotgit, checked);
  }
  Ok(())
}

/// Checks `.` and `..` on dot-prefixed names and returns whether full `.git*` checks are needed.
#[cold]
fn check_dot_prefix(name: &[u8], flags: &mut Flags) -> bool {
  if name == b"." {
    flags.set(FLAG_DOT);
    return false;
  }
  if name == b".." {
    flags.set(FLAG_DOTDOT);
    return false;
  }
  dotgit::maybe_dotgit_after_dot(name)
}

/// Checks symlink-only special dotfiles (`.gitignore`, `.mailmap`).
#[cold]
fn check_symlink_names(name: &[u8], maybe_dotgit: bool, checked: &mut Checked<'_>) {
  if maybe_dotgit && dotgit::dotgitignore(name) {
    checked.report.report(FsckId::GitignoreSymlink);
  }
  if dotgit::dotmailmap(name) {
    checked.report.report(FsckId::MailmapSymlink);
  }
}

/// Checks `.git`, `.gitmodules`, and `.gitattributes` on candidate special names.
#[cold]
fn check_dotgit_names<'a>(
  entry: &Entry<'a>,
  flags: &mut Flags,
  (checked, admission): (&mut Checked<'a>, &mut Admission),
) -> Result<(), PastAdmission> {
  let name = entry.name;
  if dotgit::dotgit(name) {
    flags.set(FLAG_DOTGIT);
  }
  if dotgit::dotgitmodules(name) {
    gitmodules(entry, checked, admission)?;
  }
  if dotgit::dotgitattributes(name) {
    if entry.is_symlink() {
      checked.report.report(FsckId::GitattributesSymlink);
    } else {
      keep(&mut checked.gitattributes, entry.id, admission)?;
    }
  }
  Ok(())
}

/// A `.gitmodules` entry: a symbolic link is `gitmodulesSymlink`, anything else is kept to be checked as the file.
fn gitmodules<'a>(
  entry: &Entry<'a>,
  checked: &mut Checked<'a>,
  admission: &mut Admission,
) -> Result<(), PastAdmission> {
  if entry.is_symlink() {
    checked.report.report(FsckId::GitmodulesSymlink);
    Ok(())
  } else {
    keep(&mut checked.gitmodules, entry.id, admission)
  }
}

/// The whole tree's flags as `fsck_tree` reports them after its walk, in its order. `emptyName` is never raised: an
/// entry with no name is one git cannot read (`badTree`).
#[cold]
fn report_flags(flags: Flags, report: &mut Report) {
  let raised = [
    (FLAG_NULL_ID, FsckId::NullSha1),
    (FLAG_FULL_PATH, FsckId::FullPathname),
    (FLAG_DOT, FsckId::HasDot),
    (FLAG_DOTDOT, FsckId::HasDotdot),
    (FLAG_DOTGIT, FsckId::HasDotgit),
    (FLAG_ZERO_PADDED, FsckId::ZeroPaddedFilemode),
    (FLAG_BAD_MODE, FsckId::BadFilemode),
    (FLAG_DUPLICATE, FsckId::DuplicateEntries),
    (FLAG_UNSORTED, FsckId::TreeNotSorted),
    (FLAG_LARGE_NAME, FsckId::LargePathname),
  ];
  for (bit, id) in raised {
    if flags.has(bit) {
      report.report(id);
    }
  }
}

#[cfg(test)]
#[path = "tests/tree_oracle.rs"]
mod oracle_tests;
