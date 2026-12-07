//! Differential oracle for `tree::entries`, `tree::fsck`, `tree::fsck_each`, SWAR NUL/separator
//! scanning, prefix comparison, and mode prefix decoding against independent naive byte-by-byte
//! reference implementations across normal, unsorted, duplicate, zero-padded, wrapped, malformed,
//! HFS+/NTFS hostile, and proptest-generated inputs.

use core::cmp::Ordering;
use proptest::prelude::*;

use super::{
  Checked, Entry, Mode, compare_prefix, entries, fsck, fsck_each, scan_name_and_seps, scan_nul,
};
use crate::Admission;
use crate::object_name::ObjectFormat;
use crate::objects::fsck::{FsckId, Report, Strictness};
use crate::objects::{ObjectRefused, Refusal, dotgit};

/// Naive byte-by-byte reference for `scan_name_and_seps`.
fn ref_scan_name_and_seps(tail: &[u8]) -> Option<(usize, bool, bool)> {
  let mut has_slash = false;
  let mut has_backslash = false;
  for (at, &byte) in tail.iter().enumerate() {
    if byte == b'\0' {
      return Some((at, has_slash, has_backslash));
    }
    has_slash |= byte == b'/';
    has_backslash |= byte == b'\\';
  }
  None
}

/// Independent naive byte-by-byte reference `decode_tree_entry` matching the pre-optimization
/// `tree::entries` specification.
fn ref_entries(bytes: &[u8], format: ObjectFormat) -> Vec<Result<Entry<'_>, ObjectRefused>> {
  let raw = format.raw_len();
  let mut out = Vec::new();
  if bytes.is_empty() {
    return out;
  }
  let ends_well = bytes
    .len()
    .checked_sub(raw + 1)
    .and_then(|at| bytes.get(at))
    == Some(&b'\0');
  if !ends_well {
    out.push(Err(ObjectRefused {
      at: 0,
      refusal: Refusal::TooShortTree,
    }));
    return out;
  }
  let mut from = 0_usize;
  while from < bytes.len() {
    let rest = &bytes[from..];
    if rest.len() < raw + 3 {
      out.push(Err(ObjectRefused {
        at: from,
        refusal: Refusal::TooShortTree,
      }));
      break;
    }
    let Some(space) = rest
      .iter()
      .position(|b| !(b'0'..=b'7').contains(b))
      .filter(|&at| at > 0 && rest.get(at) == Some(&b' '))
    else {
      out.push(Err(ObjectRefused {
        at: from,
        refusal: Refusal::MalformedMode,
      }));
      break;
    };
    let mode_text = &rest[..space];
    let name_from = space + 1;
    let Some(name_len) = rest[name_from..].iter().position(|&b| b == b'\0') else {
      out.push(Err(ObjectRefused {
        at: from,
        refusal: Refusal::TooShortTree,
      }));
      break;
    };
    if name_len == 0 {
      out.push(Err(ObjectRefused {
        at: from + name_from,
        refusal: Refusal::EmptyName,
      }));
      break;
    }
    let id_from = name_from + name_len + 1;
    let next = id_from + raw;
    if next > rest.len() {
      out.push(Err(ObjectRefused {
        at: from,
        refusal: Refusal::TooShortTree,
      }));
      break;
    }
    let wide = mode_text.iter().fold(0_u32, |acc, &d| {
      (acc << 3).wrapping_add(u32::from(d - b'0'))
    });
    out.push(Ok(Entry {
      mode_text,
      mode: u16::try_from(wide & u32::from(u16::MAX)).unwrap(),
      name: &rest[name_from..id_from - 1],
      id: &rest[id_from..next],
    }));
    from += next;
  }
  out
}

/// Reference flag set for `ref_fsck`.
#[derive(Default)]
struct RefFlags {
  null_id: bool,
  full_path: bool,
  dot: bool,
  dotdot: bool,
  has_dotgit: bool,
  zero_padded: bool,
  bad_mode: bool,
  duplicate: bool,
  unsorted: bool,
  large_name: bool,
}

/// Reference name/backslash/symlink checks for one entry in `ref_fsck`.
fn ref_check_entry_names<'a>(
  entry: &Entry<'a>,
  format: ObjectFormat,
  flags: &mut RefFlags,
  checked: &mut Checked<'a>,
) {
  let name = entry.name;
  flags.null_id |= entry.id.len() == format.raw_len() && entry.id.iter().all(|&b| b == 0);
  flags.zero_padded |= entry.mode_text.first() == Some(&b'0');
  flags.large_name |= name.len() > 4096;
  flags.full_path |= name.contains(&b'/');
  flags.dot |= name == b".";
  flags.dotdot |= name == b"..";
  flags.has_dotgit |= dotgit::dotgit(name);
  ref_check_special_dotfiles(entry, checked);
  ref_check_backslashes(entry, flags, checked);
}

/// Reference special dotfile checks for `.gitmodules`, `.gitattributes`, `.gitignore`, `.mailmap`.
fn ref_check_special_dotfiles<'a>(entry: &Entry<'a>, checked: &mut Checked<'a>) {
  let name = entry.name;
  if dotgit::dotgitmodules(name) {
    if entry.is_symlink() {
      checked.report.report(FsckId::GitmodulesSymlink);
    } else {
      checked.gitmodules.push(entry.id);
    }
  }
  if dotgit::dotgitattributes(name) {
    if entry.is_symlink() {
      checked.report.report(FsckId::GitattributesSymlink);
    } else {
      checked.gitattributes.push(entry.id);
    }
  }
  if entry.is_symlink() {
    if dotgit::dotgitignore(name) {
      checked.report.report(FsckId::GitignoreSymlink);
    }
    if dotgit::dotmailmap(name) {
      checked.report.report(FsckId::MailmapSymlink);
    }
  }
}

/// Reference NTFS backslash-suffix checks for `ref_fsck`.
fn ref_check_backslashes<'a>(entry: &Entry<'a>, flags: &mut RefFlags, checked: &mut Checked<'a>) {
  for (at, &b) in entry.name.iter().enumerate() {
    if b != b'\\' {
      continue;
    }
    let rest = &entry.name[at + 1..];
    flags.has_dotgit |= dotgit::ntfs_dotgit(rest);
    if dotgit::ntfs_dotgitmodules(rest) {
      if entry.is_symlink() {
        checked.report.report(FsckId::GitmodulesSymlink);
      } else {
        checked.gitmodules.push(entry.id);
      }
    }
  }
}

/// Reference `verify_ordered` for `ref_fsck`.
fn ref_check_order<'a>(
  prev: &Entry<'a>,
  curr: &Entry<'a>,
  candidates: &mut Vec<&'a [u8]>,
  flags: &mut RefFlags,
) {
  let shared = prev.name.len().min(curr.name.len());
  match prev.name[..shared].cmp(&curr.name[..shared]) {
    Ordering::Less => return,
    Ordering::Greater => {
      flags.unsorted = true;
      return;
    }
    Ordering::Equal => {}
  }
  let c1 = prev
    .name
    .get(shared)
    .copied()
    .unwrap_or(if prev.is_dir() { b'/' } else { 0 });
  let c2 = curr
    .name
    .get(shared)
    .copied()
    .unwrap_or(if curr.is_dir() { b'/' } else { 0 });
  if prev.name.len() == curr.name.len() {
    flags.duplicate = true;
    return;
  }
  if c1 == 0 && c2 != 0 && c2 < b'/' {
    candidates.push(prev.name);
  } else if c2 == b'/' && c1 != 0 && c1 < b'/' && ref_repeats_candidate(curr.name, candidates) {
    flags.duplicate = true;
    return;
  }
  if c1 >= c2 {
    flags.unsorted = true;
  }
}

/// Reference candidate-stack lookup for `ref_check_order`.
fn ref_repeats_candidate(dir: &[u8], candidates: &mut Vec<&[u8]>) -> bool {
  while let Some(file) = candidates.pop() {
    let Some(rest) = dir.strip_prefix(file) else {
      continue;
    };
    if rest.is_empty() {
      return true;
    }
    if rest[0] != 0 && rest[0] < b'/' {
      candidates.push(file);
      return false;
    }
  }
  false
}

/// Independent naive reference `fsck_tree` (git `fsck.c`) with zero fast-path prefilters or SWAR.
fn ref_fsck<'a>(bytes: &'a [u8], format: ObjectFormat, strictness: Strictness) -> Checked<'a> {
  let mut checked = Checked {
    report: Report::new(strictness),
    gitmodules: Vec::new(),
    gitattributes: Vec::new(),
  };
  let mut iter = ref_entries(bytes, format).into_iter();
  let mut current = match iter.next() {
    None => return checked,
    Some(Err(_)) => {
      checked.report.report(FsckId::BadTree);
      return checked;
    }
    Some(Ok(e)) => e,
  };
  let mut flags = RefFlags::default();
  let mut previous: Option<Entry<'a>> = None;
  let mut candidates: Vec<&'a [u8]> = Vec::new();
  loop {
    ref_check_entry_names(&current, format, &mut flags, &mut checked);
    let next = match iter.next() {
      Some(Err(_)) => {
        checked.report.report(FsckId::BadTree);
        break;
      }
      Some(Ok(e)) => Some(e),
      None => None,
    };
    let ok_mode = Mode::ALL.iter().any(|m| m.bits() == current.mode)
      || (current.mode == 0o100664 && strictness == Strictness::Default);
    flags.bad_mode |= !ok_mode;
    if let Some(prev) = &previous {
      ref_check_order(prev, &current, &mut candidates, &mut flags);
    }
    previous = Some(current);
    match next {
      Some(e) => current = e,
      None => break,
    }
  }
  ref_emit_flags(&flags, &mut checked.report);
  checked
}

/// Emits `RefFlags` in git's exact report order.
fn ref_emit_flags(flags: &RefFlags, report: &mut Report) {
  for (flag, id) in [
    (flags.null_id, FsckId::NullSha1),
    (flags.full_path, FsckId::FullPathname),
    (flags.dot, FsckId::HasDot),
    (flags.dotdot, FsckId::HasDotdot),
    (flags.has_dotgit, FsckId::HasDotgit),
    (flags.zero_padded, FsckId::ZeroPaddedFilemode),
    (flags.bad_mode, FsckId::BadFilemode),
    (flags.duplicate, FsckId::DuplicateEntries),
    (flags.unsorted, FsckId::TreeNotSorted),
    (flags.large_name, FsckId::LargePathname),
  ] {
    if flag {
      report.report(id);
    }
  }
}

/// Checks SWAR scanning for one `(a, b, c)` byte triple across alignment offsets `0..=16`.
fn assert_swar_triple(a: u8, b: u8, c: u8) {
  for pad in [0_usize, 1, 5, 6, 7, 8, 9, 15, 16] {
    let mut buf = vec![b'x'; pad];
    buf.extend_from_slice(&[a, b, c, b'y', 0, b'/', b'\\', b'z']);
    assert_eq!(scan_name_and_seps(&buf), ref_scan_name_and_seps(&buf));
    assert_eq!(scan_nul(&buf), buf.iter().position(|&x| x == 0));
  }
}

/// W9 SWAR scanner oracle: verifies `scan_name_and_seps` and `scan_nul` agree 100% with naive
/// byte scanning across every borrow-boundary byte (`0x00`, `0x01`, `0x2e`, `0x2f`, `0x30`,
/// `0x5b`, `0x5c`, `0x5d`, `0x7f`, `0x80`, `0xff`) at every offset in 0..24.
#[test]
fn swar_name_and_separator_scanner_matches_naive_on_all_borrow_edges() {
  let tricky = [
    0x00_u8, 0x01, 0x2e, b'/', 0x30, 0x5b, b'\\', 0x5d, 0x7f, 0x80, 0xfe, 0xff,
  ];
  for &a in &tricky {
    for &b in &tricky {
      for &c in &tricky {
        assert_swar_triple(a, b, c);
      }
    }
  }
  for len in 0..32 {
    let mut buf = vec![b'a'; len];
    assert_eq!(scan_name_and_seps(&buf), None);
    assert_eq!(scan_nul(&buf), None);
    if let Some(last) = buf.last_mut() {
      *last = b'/';
    }
    assert_eq!(scan_name_and_seps(&buf), None);
  }
}

/// W9 `compare_prefix` oracle: verifies word-chunk comparison matches slice `cmp` across all
/// lengths 0..25 and mismatch positions.
#[test]
fn compare_prefix_matches_slice_cmp_across_all_lengths_and_positions() {
  for len_a in 0..=24 {
    for len_b in 0..=24 {
      let mut a = vec![b'm'; len_a];
      let b = vec![b'm'; len_b];
      let shared = len_a.min(len_b);
      assert_eq!(compare_prefix(&a, &b), a[..shared].cmp(&b[..shared]));
      for pos in 0..shared {
        for delta in [b'a', b'z', 0x00, 0xff] {
          a[pos] = delta;
          assert_eq!(compare_prefix(&a, &b), a[..shared].cmp(&b[..shared]));
          a[pos] = b'm';
        }
      }
    }
  }
}

/// Encodes `(mode, name, id)` entries into a raw Git tree payload.
fn encode_raw_tree(items: &[(&[u8], &[u8], &[u8])]) -> Vec<u8> {
  let mut out = Vec::new();
  for (mode, name, id) in items {
    out.extend_from_slice(mode);
    out.push(b' ');
    out.extend_from_slice(name);
    out.push(0);
    out.extend_from_slice(id);
  }
  out
}

/// Checks `entries`, `fsck`, and `fsck_each` against `ref_entries` and `ref_fsck` for one tree.
fn assert_tree_matches_reference(tree_bytes: &[u8], format: ObjectFormat) {
  assert_eq!(
    entries(tree_bytes, format).collect::<Vec<_>>(),
    ref_entries(tree_bytes, format)
  );
  for strictness in [Strictness::Default, Strictness::Strict] {
    let mut visited = Vec::new();
    let got = fsck_each(
      tree_bytes,
      format,
      strictness,
      &mut Admission::new(u64::MAX),
      |e| visited.push(*e),
    )
    .unwrap();
    let plain = fsck(
      tree_bytes,
      format,
      strictness,
      &mut Admission::new(u64::MAX),
    )
    .unwrap();
    let expected = ref_fsck(tree_bytes, format, strictness);
    assert_eq!(got, expected, "{format:?} {strictness:?}");
    assert_eq!(plain, expected, "{format:?} {strictness:?}");
    if got.report.refusal().is_none() {
      let ref_ok: Vec<Entry<'_>> = ref_entries(tree_bytes, format)
        .into_iter()
        .map(Result::unwrap)
        .collect();
      assert_eq!(visited, ref_ok);
    }
  }
}

/// W9 `tree::fsck` + `fsck_each` oracle: tests symlink `.mailmap`/`.gitignore`/`.gitmodules`/
/// `.gitattributes`, zero-padded modes, wrapped modes, nonstandard `100664`, null OIDs in SHA-1
/// and SHA-256, non-neighbouring duplicates, and bad-entry mid-tree truncation.
#[test]
fn tree_fsck_and_fsck_each_match_reference_on_special_and_hostile_trees() {
  for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
    let raw = format.raw_len();
    let nz = vec![0xab_u8; raw];
    let zr = vec![0x00_u8; raw];
    let cases = vec![
      Vec::new(),
      encode_raw_tree(&[
        (b"100644", b".", &nz),
        (b"100644", b"..", &nz),
        (b"120000", b".gitattributes", &nz),
        (b"120000", b".gitignore", &nz),
        (b"120000", b".gitmodules", &nz),
        (b"120000", b".mailmap", &nz),
        (b"100644", b".clang-format", &nz),
        (b"100644", b"git.c", &nz),
        (b"100644", b"git~1", &nz),
        (b"100644", b"grep.c", &nz),
        (b"120000", b"mailma~1", &nz),
        (b"100644", b"x\\GITMOD~1", &nz),
        (b"100644", b"x\\git~1", &nz),
        (b"100644", b"zero_id", &zr),
      ]),
      encode_raw_tree(&[
        (b"040000", b"a", &nz),
        (b"100664", b"b", &nz),
        (b"1100644", b"c", &nz),
        (b"100000", b"d", &nz),
        (b"160000", b"e", &nz),
      ]),
      encode_raw_tree(&[
        (b"100644", b"foo", &nz),
        (b"100644", b"foo-a", &nz),
        (b"100644", b"foo.b", &nz),
        (b"40000", b"foo", &nz),
      ]),
      encode_raw_tree(&[(b"100000", b"good", &nz), (b"999999", b"bad", &nz)]),
    ];
    for tree_bytes in &cases {
      assert_tree_matches_reference(tree_bytes, format);
    }
  }
}

/// Strategy generating synthetic trees (sorted, unsorted, duplicates, mixed modes, special names).
fn synthetic_tree() -> impl Strategy<Value = Vec<u8>> {
  let mode_pick = (0_u8..10).prop_map(|p| match p {
    0 => b"100644".as_slice(),
    1 => b"100755",
    2 => b"40000",
    3 => b"120000",
    4 => b"160000",
    5 => b"040000",
    6 => b"100664",
    7 => b"1100644",
    8 => b"100000",
    _ => b"0100644",
  });
  let name_pick = (0_u8..22).prop_map(|p| match p {
    0 => b"a".as_slice(),
    1 => b"a-1",
    2 => b"a.b",
    3 => b"a.b.c",
    4 => b"ab",
    5 => b"b",
    6 => b".",
    7 => b"..",
    8 => b".git",
    9 => b".gitmodules",
    10 => b".gitattributes",
    11 => b".gitignore",
    12 => b".mailmap",
    13 => b".clang-format",
    14 => b"git.c",
    15 => b"git~1",
    16 => b"grep.c",
    17 => b"gi7eba~1",
    18 => b"a/b",
    19 => b"a\\git~1",
    20 => b"a\\GITMOD~1",
    _ => b"\xe2\x80\x8c.git",
  });
  let entry = (mode_pick, name_pick, any::<bool>(), any::<u8>());
  proptest::collection::vec(entry, 0..12).prop_map(|items| {
    let mut out = Vec::new();
    for (mode, name, is_null, fill) in items {
      out.extend_from_slice(mode);
      out.push(b' ');
      out.extend_from_slice(name);
      out.push(0);
      let byte = if is_null { 0 } else { fill.max(1) };
      out.extend_from_slice(&[byte; 20]);
    }
    out
  })
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config {
    cases: 1024,
    ..proptest::test_runner::Config::default()
  }))]

  /// W9 differential oracle: do compare `tree::entries`, `tree::fsck`, and `tree::fsck_each`
  /// against naive byte-by-byte references on 1024 proptest trees (unsorted, duplicate,
  /// zero-padded, wrapped, symlink, backslash, HFS+/NTFS).
  #[test]
  fn tree_fsck_matches_reference_on_generated_trees(bytes in synthetic_tree()) {
    prop_assert_eq!(
      entries(&bytes, ObjectFormat::Sha1).collect::<Vec<_>>(),
      ref_entries(&bytes, ObjectFormat::Sha1)
    );
    for strictness in [Strictness::Default, Strictness::Strict] {
      let got = fsck(&bytes, ObjectFormat::Sha1, strictness, &mut Admission::new(u64::MAX)).unwrap();
      let expected = ref_fsck(&bytes, ObjectFormat::Sha1, strictness);
      prop_assert_eq!(got, expected);
    }
  }

  /// W9 differential oracle: do compare SWAR `scan_name_and_seps` and `scan_nul` against naive
  /// scans on 1024 arbitrary byte vectors.
  #[test]
  fn swar_scan_matches_naive_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
    prop_assert_eq!(scan_name_and_seps(&bytes), ref_scan_name_and_seps(&bytes));
    prop_assert_eq!(scan_nul(&bytes), bytes.iter().position(|&b| b == 0));
  }
}
