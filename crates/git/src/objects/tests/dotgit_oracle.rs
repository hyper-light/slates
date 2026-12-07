//! Differential oracle for `dotgit` and `maybe_dotgit_family` against an independent reference
//! transliteration of git's `utf8.c` (`is_hfs_dot_generic`) and `path.c` (`is_ntfs_dotgit`,
//! `is_ntfs_dot_generic`), plus non-vacuity checks confirming normal `git*.c`/`grep.c` names skip
//! `dotgit` completely.

use proptest::prelude::*;

use super::{
  dotgit, dotgitattributes, dotgitignore, dotgitmodules, dotmailmap, maybe_dotgit_family,
  ntfs_dotgit, ntfs_dotgitmodules,
};

/// Reference `pick_one_utf8_char` (git `utf8.c`).
fn ref_pick_utf8(s: &[u8]) -> Option<(u32, usize)> {
  let at = |i: usize| u32::from(s.get(i).copied().unwrap_or(0));
  let (s0, s1, s2, s3) = (at(0), at(1), at(2), at(3));
  if s0 < 0x80 {
    Some((s0, 1))
  } else if (s0 & 0xe0) == 0xc0 {
    if (s1 & 0xc0) != 0x80 || (s0 & 0xfe) == 0xc0 {
      return None;
    }
    Some((((s0 & 0x1f) << 6) | (s1 & 0x3f), 2))
  } else if (s0 & 0xf0) == 0xe0 {
    if (s1 & 0xc0) != 0x80
      || (s2 & 0xc0) != 0x80
      || (s0 == 0xe0 && (s1 & 0xe0) == 0x80)
      || (s0 == 0xed && (s1 & 0xe0) == 0xa0)
      || (s0 == 0xef && s1 == 0xbf && (s2 & 0xfe) == 0xbe)
    {
      return None;
    }
    Some((((s0 & 0x0f) << 12) | ((s1 & 0x3f) << 6) | (s2 & 0x3f), 3))
  } else if (s0 & 0xf8) == 0xf0 {
    if (s1 & 0xc0) != 0x80
      || (s2 & 0xc0) != 0x80
      || (s3 & 0xc0) != 0x80
      || (s0 == 0xf0 && (s1 & 0xf0) == 0x80)
      || (s0 == 0xf4 && s1 > 0x8f)
      || s0 > 0xf4
    {
      return None;
    }
    Some((
      ((s0 & 0x07) << 18) | ((s1 & 0x3f) << 12) | ((s2 & 0x3f) << 6) | (s3 & 0x3f),
      4,
    ))
  } else {
    None
  }
}

/// Reference `next_hfs_char` (git `utf8.c`).
fn ref_next_hfs(s: &[u8]) -> (u32, Option<&[u8]>) {
  let mut rest = s;
  loop {
    let Some((cp, n)) = ref_pick_utf8(rest) else {
      return (0, None);
    };
    rest = rest.get(n..).unwrap_or_default();
    if matches!(cp, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff) {
      continue;
    }
    return (cp, Some(rest));
  }
}

/// Reference `is_hfs_dot_generic` (git `utf8.c`, Linux/macOS `/` separator).
fn ref_hfs_dot(name: &[u8], needle: &[u8]) -> bool {
  let mut buf = name.to_vec();
  buf.push(0);
  let (c, mut rest) = ref_next_hfs(&buf);
  if c != u32::from(b'.') {
    return false;
  }
  for &want in needle {
    let (c, next) = match rest {
      Some(r) => ref_next_hfs(r),
      None => return false,
    };
    rest = next;
    if c > 127 || u8::try_from(c).unwrap().to_ascii_lowercase() != want {
      return false;
    }
  }
  let last = match rest {
    Some(r) => ref_next_hfs(r).0,
    None => return true,
  };
  last == 0 || last == u32::from(b'/')
}

/// Reference `only_spaces_and_periods` (git `path.c`).
fn ref_only_spaces_and_periods(rest: &[u8], ends: &[u8]) -> bool {
  for &b in rest {
    if b == b' ' || b == b'.' {
      continue;
    }
    return ends.contains(&b);
  }
  true
}

/// Reference `is_ntfs_dotgit` (git `path.c`).
fn ref_ntfs_git(name: &[u8]) -> bool {
  let lower = |i: usize| name.get(i).copied().unwrap_or(0).to_ascii_lowercase();
  let start = if name.first() == Some(&b'.') {
    if lower(1) != b'g' || lower(2) != b'i' || lower(3) != b't' {
      return false;
    }
    4
  } else if lower(0) == b'g' {
    if lower(1) != b'i'
      || lower(2) != b't'
      || name.get(3) != Some(&b'~')
      || name.get(4) != Some(&b'1')
    {
      return false;
    }
    5
  } else {
    return false;
  };
  ref_only_spaces_and_periods(&name[start..], b"/\\:")
}

/// Reference `is_ntfs_dot_generic` (git `path.c`).
fn ref_ntfs_generic(name: &[u8], dotgit_name: &[u8], fallback: &[u8; 6]) -> bool {
  if name.first() == Some(&b'.')
    && name.len() > dotgit_name.len()
    && name[1..1 + dotgit_name.len()].eq_ignore_ascii_case(dotgit_name)
  {
    return ref_only_spaces_and_periods(&name[1 + dotgit_name.len()..], b":");
  }
  if name.len() >= 8
    && name[..6].eq_ignore_ascii_case(&dotgit_name[..6])
    && name[6] == b'~'
    && (b'1'..=b'4').contains(&name[7])
  {
    return ref_only_spaces_and_periods(&name[8..], b":");
  }
  let mut saw_tilde = false;
  let mut i = 0_usize;
  while i < 8 {
    let b = name.get(i).copied().unwrap_or(0);
    if b == 0 {
      return false;
    }
    if saw_tilde {
      if !b.is_ascii_digit() {
        return false;
      }
    } else if b == b'~' {
      i += 1;
      saw_tilde = true;
      let d = name.get(i).copied().unwrap_or(0);
      if !d.is_ascii_digit() || d == b'0' {
        return false;
      }
    } else if i >= 6 || !b.is_ascii() || b.to_ascii_lowercase() != fallback[i] {
      return false;
    }
    i += 1;
  }
  ref_only_spaces_and_periods(&name[i..], b":")
}

fn assert_all_match(name: &[u8]) {
  let e_git = ref_hfs_dot(name, b"git") || ref_ntfs_git(name);
  let e_ngit = ref_ntfs_git(name);
  let e_mod = ref_hfs_dot(name, b"gitmodules") || ref_ntfs_generic(name, b"gitmodules", b"gi7eba");
  let e_nmod = ref_ntfs_generic(name, b"gitmodules", b"gi7eba");
  let e_att =
    ref_hfs_dot(name, b"gitattributes") || ref_ntfs_generic(name, b"gitattributes", b"gi7d29");
  let e_ign = ref_hfs_dot(name, b"gitignore") || ref_ntfs_generic(name, b"gitignore", b"gi250a");
  let e_mail = ref_hfs_dot(name, b"mailmap") || ref_ntfs_generic(name, b"mailmap", b"maba30");

  assert_eq!(dotgit(name), e_git, "dotgit({name:x?})");
  assert_eq!(ntfs_dotgit(name), e_ngit, "ntfs_dotgit({name:x?})");
  assert_eq!(dotgitmodules(name), e_mod, "dotgitmodules({name:x?})");
  assert_eq!(
    ntfs_dotgitmodules(name),
    e_nmod,
    "ntfs_dotgitmodules({name:x?})"
  );
  assert_eq!(dotgitattributes(name), e_att, "dotgitattributes({name:x?})");
  assert_eq!(dotgitignore(name), e_ign, "dotgitignore({name:x?})");
  assert_eq!(dotmailmap(name), e_mail, "dotmailmap({name:x?})");

  // Soundness invariant for `maybe_dotgit_family`: NEVER false negative for any dotgit family name!
  if e_git || e_mod || e_att || e_ign {
    assert!(
      maybe_dotgit_family(name),
      "maybe_dotgit_family missed special name {name:x?}"
    );
  }
}

/// Verifies fallback 8.3 short-name combinations across all four prefixes, cuts, cases, and tails.
fn check_fallback_short_name_matrix() {
  let prefixes: [&[u8; 6]; 4] = [b"gi7eba", b"gi7d29", b"gi250a", b"maba30"];
  let tails: [&[u8]; 7] = [b"", b".", b" ", b". .", b":stream", b"..", b"x"];
  let mut checked = 0_usize;
  for prefix in prefixes {
    for cut in 0..=6 {
      checked += check_prefix_cut(prefix, cut, &tails);
    }
  }
  assert!(checked > 1000);
}

/// Checks one `(prefix, cut)` across case variants, leading digits, and trailing suffixes.
fn check_prefix_cut(prefix: &[u8; 6], cut: usize, tails: &[&[u8]]) -> usize {
  let digits = b"1234567";
  let digits_needed = 7 - cut;
  let mut checked = 0_usize;
  for upper in [false, true] {
    let mut head = prefix[..cut].to_vec();
    if upper {
      head.make_ascii_uppercase();
    }
    for first_digit in *b"0149" {
      let mut base = head.clone();
      base.push(b'~');
      base.push(first_digit);
      if digits_needed > 1 {
        base.extend_from_slice(&digits[1..digits_needed]);
      }
      for tail in tails {
        let mut full = base.clone();
        full.extend_from_slice(tail);
        assert_all_match(&full);
        checked += 1;
      }
    }
  }
  checked
}

/// W9 dotgit prefilter non-vacuity & exhaustive edge-case oracle: do verify `maybe_dotgit_family`
/// skips ordinary `g`/`G`/dot filenames while catching every HFS+/NTFS `.git*` spelling, fallback
/// 8.3 short name, trailing dot/space/stream, and HFS+ ignorable UTF-8 prefix/infix.
#[test]
fn dotgit_prefilter_and_matchers_equal_reference_across_hostile_and_normal_names() {
  for normal in [
    b"git.c".as_slice(),
    b"git-compat-util.h",
    b"git-gui",
    b"gitweb",
    b"grep.c",
    b"graph.c",
    b"gpg-interface.c",
    b"gettext.c",
    b"GNUMakefile",
    b".clang-format",
    b".editorconfig",
    b".mailmap",
    b".",
    b"..",
    b"~short",
    b"git~",
  ] {
    assert!(
      !maybe_dotgit_family(normal),
      "expected fast-path skip for {:?}",
      String::from_utf8_lossy(normal)
    );
    assert_all_match(normal);
  }
  check_fallback_short_name_matrix();
  let hfs_zwnj = b"\xe2\x80\x8c";
  let hfs_bom = b"\xef\xbb\xbf";
  for name in [
    b".git".as_slice(),
    b".GIT",
    b".git...",
    b".git :ads",
    b".git/",
    b".git\\",
    b"git~1",
    b"GIT~1 . :stream",
    b"git~1/",
    b"git~1\\",
    b"git~2",
    b"gitmod~1",
    b"GITMOD~4...",
    b"gitmod~5",
    b"gitatt~1:x",
    b"gitign~3 . ",
    b"mailma~2",
    b".gitmodules",
    b".gitattributes",
    b".gitignore",
    b".mailmap",
    b".MAILMAP :ads",
    b"~1234567",
    b"~1234567.",
    b"~0234567",
    &[hfs_zwnj.as_slice(), b".git"].concat(),
    &[hfs_bom.as_slice(), b".gitmodules"].concat(),
    &[b".", hfs_zwnj.as_slice(), b"gitattributes"].concat(),
    &[b".", hfs_zwnj.as_slice(), b"gitignore"].concat(),
    &[b".", hfs_zwnj.as_slice(), b"mailmap"].concat(),
    &[b".git".as_slice(), b"\x80"].concat(),
    &[b".git".as_slice(), b"\xef\xbf\xbe"].concat(),
  ] {
    assert_all_match(name);
  }
}

/// Strategy generating adversarial dotgit/HFS+/NTFS/ASCII filename byte sequences without `Arc`.
fn hostile_name() -> impl Strategy<Value = Vec<u8>> {
  let token = (0_u8..28).prop_map(|pick| match pick {
    0 => b".".as_slice(),
    1 => b"g",
    2 => b"G",
    3 => b"i",
    4 => b"I",
    5 => b"t",
    6 => b"T",
    7 => b"m",
    8 => b"M",
    9 => b"~",
    10 => b"1",
    11 => b"4",
    12 => b"0",
    13 => b"7",
    14 => b" ",
    15 => b":",
    16 => b"/",
    17 => b"\\",
    18 => b"git",
    19 => b"mod",
    20 => b"att",
    21 => b"ign",
    22 => b"mailmap",
    23 => b"eba",
    24 => b"d29",
    25 => b"\xe2\x80\x8c",
    26 => b"\xef\xbb\xbf",
    _ => b"\xff",
  });
  proptest::collection::vec(token, 0..10).prop_map(|parts| parts.concat())
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config {
    cases: 2048,
    ..proptest::test_runner::Config::default()
  }))]

  /// W9 differential oracle: do check `dotgit` matchers and `maybe_dotgit_family` on 2048
  /// structured adversarial names. Expect: 100% agreement with reference git `utf8.c`/`path.c`.
  #[test]
  fn dotgit_matches_reference_on_generated_adversarial_names(name in hostile_name()) {
    assert_all_match(&name);
  }

  /// W9 differential oracle: do check arbitrary raw byte slices (0..32 bytes). Expect: 100%
  /// agreement with reference git `utf8.c`/`path.c` and zero false negatives from prefilter.
  #[test]
  fn dotgit_matches_reference_on_arbitrary_bytes(name in proptest::collection::vec(any::<u8>(), 0..32)) {
    assert_all_match(&name);
  }
}
