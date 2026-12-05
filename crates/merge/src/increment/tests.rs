//! The deriver names the node a hard link names (A-646, §4.16 "Data model"): the node at the target
//! at the work's base, or the one the work made there before the link (a file it created, an IPC
//! node, one it renamed there, a link it made there); a link to a node the work made and then
//! moved or removed is a composition owed, refused by type.

use super::{Base, DeriveError, VolumeOp, compose_volume};
use crate::ops_doc::{NodeOrigin, OpKind, OpsDoc};

/// The links of `doc`, each with its node record's path and origin.
fn links_of(doc: &OpsDoc) -> Vec<(String, String, NodeOrigin)> {
  doc
    .ops
    .iter()
    .filter(|op| op.kind == OpKind::Link)
    .filter_map(|op| {
      let node = doc.nodes.node(op.src)?;
      Some((
        doc.paths.path(op.path)?.to_owned(),
        doc.paths.path(node.path)?.to_owned(),
        node.origin,
      ))
    })
    .collect()
}

/// A link at `path` to `target`.
fn link(path: &str, target: &str) -> VolumeOp {
  VolumeOp::Link {
    path: path.to_owned(),
    target: target.to_owned(),
  }
}

/// A-646. Do: compose a link to a base file; a link to a file the work created first; and a link
/// to the path a base file was renamed to first. Expect the first to name the node at its target at
/// the base, and the other two the node the work made there.
#[test]
fn a_link_names_the_node_at_its_target_at_the_base_or_the_one_the_work_made() -> Result<(), String>
{
  let base = Base::of_files(vec![("a".to_owned(), 4)]);
  let cases = [
    (vec![link("b", "a")], ("b", "a", NodeOrigin::Base)),
    (
      vec![
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        link("d", "c"),
      ],
      ("d", "c", NodeOrigin::Made),
    ),
    (
      vec![
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "e".to_owned(),
        },
        link("f", "e"),
      ],
      ("f", "e", NodeOrigin::Made),
    ),
  ];
  for (journal, (path, target, origin)) in cases {
    let doc = compose_volume(&base, &journal).map_err(|error| format!("{error:?}"))?;
    let expected = vec![(path.to_owned(), target.to_owned(), origin)];
    if links_of(&doc) != expected {
      return Err(format!("{journal:?}: {:?}", links_of(&doc)));
    }
  }
  Ok(())
}

/// A-646. Do: compose a link to a file the work created, then a rename of that file; and the same
/// with the file removed instead. Expect each refused `Unsupported` on the file: the link's node
/// record names the path the node was made at, which the work then left.
#[test]
fn a_link_to_a_node_the_work_made_then_moved_is_owed() -> Result<(), String> {
  let base = Base::of_files(Vec::new());
  let made = || VolumeOp::Create {
    path: "c".to_owned(),
  };
  let journals = [
    vec![
      made(),
      link("d", "c"),
      VolumeOp::Rename {
        from: "c".to_owned(),
        to: "x".to_owned(),
      },
    ],
    vec![
      made(),
      link("d", "c"),
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
  ];
  for journal in journals {
    match compose_volume(&base, &journal) {
      Err(DeriveError::Unsupported(path)) if path == "c" => {}
      other => return Err(format!("{journal:?}: {other:?}")),
    }
  }
  Ok(())
}

/// A copy of `from` at `version` to `to`, replacing or not (A-626 part 4).
fn copy(from: &str, to: &str, version: u64, replace: bool) -> VolumeOp {
  VolumeOp::Copy {
    from: from.to_owned(),
    to: to.to_owned(),
    version,
    replace,
  }
}

/// Each op of `doc` as its kind, its path and its `src` read as a path (a copy's or a rename's source), with its `at`
/// and its flags.
fn ops_of(doc: &OpsDoc) -> Vec<(OpKind, String, Option<String>, u64, u8)> {
  doc
    .ops
    .iter()
    .map(|op| {
      let path = doc.paths.path(op.path).unwrap_or_default().to_owned();
      let source = matches!(op.kind, OpKind::Copy | OpKind::Rename)
        .then(|| doc.paths.path(op.src).unwrap_or_default().to_owned());
      (op.kind, path, source, op.at, op.flags)
    })
    .collect()
}

/// A-626 part 4. Do: compose a journal that copies `trunk` at version 1 to `b` and overwrites a byte of `b/a`, over a
/// base that holds the copied tree at `b` (as `Green::base_for` lays it in). Expect one `Copy` (its destination `b`,
/// its source `trunk`, the version 1 as its `at`, no flag) and the overwrite of `b/a` in the copied file's own
/// coordinates, nothing for the files the copy brings and the work left alone; and the replace flag set for a copy
/// that replaces.
#[test]
fn a_copy_composes_to_one_copy_and_the_edits_beneath_it() -> Result<(), String> {
  let base = Base::of_files(vec![
    ("trunk/a".to_owned(), 5),
    ("b/a".to_owned(), 5),
    ("b/c".to_owned(), 5),
  ]);
  let overwrite = VolumeOp::Overwrite {
    path: "b/a".to_owned(),
    at: 0,
    len: 1,
  };
  let journal = [copy("trunk", "b", 1, false), overwrite];
  let doc = compose_volume(&base, &journal).map_err(|error| format!("{error:?}"))?;
  let kinds: Vec<(OpKind, String)> = ops_of(&doc)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  let copies: Vec<_> = ops_of(&doc)
    .into_iter()
    .filter(|op| op.0 == OpKind::Copy)
    .collect();
  let expected = vec![(OpKind::Copy, "b".to_owned(), Some("trunk".to_owned()), 1, 0)];
  if copies != expected
    || !kinds.contains(&(OpKind::Overwrite, "b/a".to_owned()))
    || kinds.len() != 2
  {
    return Err(format!("{:?}", ops_of(&doc)));
  }
  let replacing =
    compose_volume(&base, &[copy("trunk", "b", 1, true)]).map_err(|error| format!("{error:?}"))?;
  match ops_of(&replacing).first() {
    Some((OpKind::Copy, _, _, _, flags)) if *flags == crate::ops_doc::REPLACE => Ok(()),
    other => Err(format!("{other:?}")),
  }
}

/// A-626 part 4. Do: compose a journal that makes a file in `b`'s tree and then copies a tree to `b`; and two journals
/// declaring the same two copies in opposite orders. Expect the first refused `Unsupported` naming the file (it would be
/// composed against what the copy brings), and the other two one byte sequence: copies are laid out by destination.
#[test]
fn a_copy_after_its_tree_was_touched_is_refused_and_copies_lay_out_by_destination()
-> Result<(), String> {
  let base = Base::of_files(Vec::new());
  let touched = [
    VolumeOp::Create {
      path: "b/x".to_owned(),
    },
    copy("trunk", "b", 1, false),
  ];
  if compose_volume(&base, &touched) != Err(DeriveError::Unsupported("b/x".to_owned())) {
    return Err(format!("{:?}", compose_volume(&base, &touched)));
  }
  let one = [copy("trunk", "y", 1, false), copy("trunk", "x", 2, false)];
  let other = [copy("trunk", "x", 2, false), copy("trunk", "y", 1, false)];
  let encoded = |journal: &[VolumeOp]| compose_volume(&base, journal).map(|doc| doc.encode());
  match (encoded(&one), encoded(&other)) {
    (Ok(first), Ok(second)) if first == second => Ok(()),
    found => Err(format!("{found:?}")),
  }
}

/// Round-25 `R24-P6`: Do compose `Create("a"); Link("l", "a"); Rename("a", "a")` (no-op
/// self-rename on a `Made` link target). Expect: composition succeeds and keeps `Link("l",
/// Made("a"))` rather than refusing `Unsupported("a")`.
#[test]
fn r24_p6_noop_self_rename_on_linked_made_target_composes() -> Result<(), String> {
  let base = Base::of_files(Vec::new());
  let journal = [
    VolumeOp::Create {
      path: "a".to_owned(),
    },
    link("l", "a"),
    VolumeOp::Rename {
      from: "a".to_owned(),
      to: "a".to_owned(),
    },
  ];
  let doc = compose_volume(&base, &journal).map_err(|err| format!("{err:?}"))?;
  let expected = vec![("l".to_owned(), "a".to_owned(), NodeOrigin::Made)];
  if links_of(&doc) != expected {
    return Err(format!("unexpected links: {:?}", links_of(&doc)));
  }
  Ok(())
}

/// Round-25 `R24-P2`/`R24-P4`/`R24-P5`: Do compose (1) `B3a`/`B3b` in-place file replacement +
/// `Link`, (2) round-trip `Rename(a->b) + Rename(b->a) + Link(l, a)`, (3) `B2a` surviving-link
/// file replacement + `Link`, (4) `B2c` unlinked base hardlink -> `Create` vs un-unlinked refusal,
/// and (5) `B4` moved-away base file -> `Link` vs un-vacated refusal. Expect: every `NodeOrigin`
/// matches emitted ops, surviving links preserve separate inodes via `Unlink + Create`, and
/// un-vacated kind clashes still refuse with their exact `DeriveError` variants.
#[test]
fn r24_p2_p4_p5_file_hardlink_transitions_and_non_dangling_origins() -> Result<(), String> {
  let single = Base::of_files(vec![("f".to_owned(), 3)]);
  for journal in [
    vec![
      VolumeOp::Unlink {
        path: "f".to_owned(),
      },
      VolumeOp::Create {
        path: "f".to_owned(),
      },
      VolumeOp::Insert {
        path: "f".to_owned(),
        at: 0,
        len: 3,
      },
      link("l", "f"),
    ],
    vec![
      VolumeOp::Create {
        path: "tmp".to_owned(),
      },
      VolumeOp::Insert {
        path: "tmp".to_owned(),
        at: 0,
        len: 3,
      },
      VolumeOp::Rename {
        from: "tmp".to_owned(),
        to: "f".to_owned(),
      },
      link("l", "f"),
    ],
  ] {
    let doc = compose_volume(&single, &journal).map_err(|err| format!("{err:?}"))?;
    let expected = vec![("l".to_owned(), "f".to_owned(), NodeOrigin::Base)];
    if links_of(&doc) != expected {
      return Err(format!("{journal:?}: {:?}", links_of(&doc)));
    }
  }

  let mut linked_base = Base::of_files(vec![("f".to_owned(), 3)]);
  linked_base
    .hardlinks
    .push(("hx".to_owned(), "f".to_owned()));
  let b2a_doc = compose_volume(
    &linked_base,
    &[
      VolumeOp::Unlink {
        path: "f".to_owned(),
      },
      VolumeOp::Create {
        path: "f".to_owned(),
      },
      link("l", "f"),
    ],
  )
  .map_err(|err| format!("{err:?}"))?;
  let kinds: Vec<(OpKind, String)> = ops_of(&b2a_doc)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !kinds.contains(&(OpKind::Unlink, "f".to_owned()))
    || !kinds.contains(&(OpKind::Create, "f".to_owned()))
    || links_of(&b2a_doc) != vec![("l".to_owned(), "f".to_owned(), NodeOrigin::Made)]
  {
    return Err(format!(
      "B2a doc mismatch: {kinds:?} {:?}",
      links_of(&b2a_doc)
    ));
  }

  let b2c_ok = compose_volume(
    &linked_base,
    &[
      VolumeOp::Unlink {
        path: "hx".to_owned(),
      },
      VolumeOp::Create {
        path: "hx".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("{err:?}"))?;
  let b2c_kinds: Vec<(OpKind, String)> = ops_of(&b2c_ok)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !b2c_kinds.contains(&(OpKind::Unlink, "hx".to_owned()))
    || !b2c_kinds.contains(&(OpKind::Create, "hx".to_owned()))
  {
    return Err(format!("B2c doc mismatch: {b2c_kinds:?}"));
  }
  let b2c_refused = compose_volume(
    &linked_base,
    &[VolumeOp::Create {
      path: "hx".to_owned(),
    }],
  );
  if b2c_refused != Err(DeriveError::PathIsFileAndDirectory("hx".to_owned())) {
    return Err(format!(
      "expected PathIsFileAndDirectory, got {b2c_refused:?}"
    ));
  }

  let two_files = Base::of_files(vec![("a".to_owned(), 3), ("b".to_owned(), 3)]);
  let b4_ok = compose_volume(
    &two_files,
    &[
      link("lb", "b"),
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "b".to_owned(),
      },
      link("a", "lb"),
    ],
  )
  .map_err(|err| format!("{err:?}"))?;
  if links_of(&b4_ok)
    != vec![
      ("a".to_owned(), "lb".to_owned(), NodeOrigin::Made),
      ("lb".to_owned(), "b".to_owned(), NodeOrigin::Base),
    ]
  {
    return Err(format!("B4 links mismatch: {:?}", links_of(&b4_ok)));
  }
  let b4_refused = compose_volume(&two_files, &[link("a", "b")]);
  if b4_refused != Err(DeriveError::PathKindConflict("a".to_owned())) {
    return Err(format!("expected PathKindConflict, got {b4_refused:?}"));
  }
  Ok(())
}

/// Round-26 `R25-P1`: Do compose (1) `LinkFromSurvivor` with post-rename edits
/// (`Rename(a->b) + Overwrite(b) + Link(a, hb) + Overwrite(a)`), (2) unlink-relink-to-self with
/// dependent link + edit (`Unlink(b) + Link(b, hb) + Link(c, b) + Overwrite(b)`), and (3) an
/// untouched base hardlink write without naming its home (`Insert(ha, 0, 1)`). Expect: (1) promotes
/// `a` into `Rename(b->a) + Overwrite(a)`, (2) downgrades `c`'s `NodeOrigin` to `Base`, and (3)
/// still refuses `PathIsFileAndDirectory("ha")` (`A-247` `base_for` equivalence).
#[test]
fn r25_p1_hardlink_writes_recompose_and_preserve_base_for() -> Result<(), String> {
  let mut linked_two = Base::of_files(vec![("a".to_owned(), 3), ("b".to_owned(), 3)]);
  linked_two.hardlinks.extend([
    ("ha".to_owned(), "a".to_owned()),
    ("hb".to_owned(), "b".to_owned()),
  ]);

  let doc1 = compose_volume(
    &linked_two,
    &[
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "b".to_owned(),
      },
      VolumeOp::Overwrite {
        path: "b".to_owned(),
        at: 0,
        len: 1,
      },
      link("a", "hb"),
      VolumeOp::Overwrite {
        path: "a".to_owned(),
        at: 0,
        len: 1,
      },
    ],
  )
  .map_err(|err| format!("case 1 failed: {err:?}"))?;
  let ops1 = ops_of(&doc1);
  if !ops1.contains(&(OpKind::Rename, "a".to_owned(), Some("b".to_owned()), 0, 0))
    || !ops1.contains(&(OpKind::Rename, "b".to_owned(), Some("a".to_owned()), 0, 0))
    || !links_of(&doc1).is_empty()
  {
    return Err(format!("case 1 ops={ops1:?} links={:?}", links_of(&doc1)));
  }

  let doc2 = compose_volume(
    &linked_two,
    &[
      VolumeOp::Unlink {
        path: "b".to_owned(),
      },
      link("b", "hb"),
      link("c", "b"),
      VolumeOp::Overwrite {
        path: "b".to_owned(),
        at: 0,
        len: 1,
      },
    ],
  )
  .map_err(|err| format!("case 2 failed: {err:?}"))?;
  if links_of(&doc2) != vec![("c".to_owned(), "b".to_owned(), NodeOrigin::Base)] {
    return Err(format!("case 2 links={:?}", links_of(&doc2)));
  }

  let untouched = compose_volume(
    &linked_two,
    &[VolumeOp::Insert {
      path: "ha".to_owned(),
      at: 0,
      len: 1,
    }],
  );
  if untouched != Err(DeriveError::PathIsFileAndDirectory("ha".to_owned())) {
    return Err(format!(
      "case 3 expected PathIsFileAndDirectory(ha), got {untouched:?}"
    ));
  }
  Ok(())
}

/// Round-26 `R25-P4` + `R25-S1`: Do compose (1) consumed-base `Create` with metadata
/// (`Rename(a->b) + Create(a) + Insert(a) + SetMode(a) + SetXattr(a)`), (2) pre-rename
/// `SetXattr(a) + Rename(a->b) + Create(a)` refused `Unsupported("a")`, (3) `Rename(a->b) +
/// Create(a) + Unlink(b)` without and with surviving link `ha -> a`, and (4) `R25-S1` double
/// `Unlink(a) + Create(a)` with surviving link. Expect: valid cases emit exact ops and pre-rename
/// xattr stays refused.
#[test]
fn r25_p4_s1_consumed_base_create_metadata_and_double_recreate() -> Result<(), String> {
  let two_plain = Base::of_files(vec![("a".to_owned(), 3), ("b".to_owned(), 3)]);
  let mut linked_two = two_plain.clone();
  linked_two.hardlinks.extend([
    ("ha".to_owned(), "a".to_owned()),
    ("hb".to_owned(), "b".to_owned()),
  ]);

  let doc3 = compose_volume(
    &two_plain,
    &[
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "b".to_owned(),
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
      VolumeOp::Insert {
        path: "a".to_owned(),
        at: 0,
        len: 3,
      },
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.k".to_owned(),
        value: b"v".to_vec(),
      },
    ],
  )
  .map_err(|err| format!("case 1 failed: {err:?}"))?;
  let kinds = |doc: &OpsDoc| -> Vec<(OpKind, String)> {
    ops_of(doc)
      .into_iter()
      .map(|(kind, path, ..)| (kind, path))
      .collect()
  };
  let k3 = kinds(&doc3);
  if !k3.contains(&(OpKind::Create, "a".to_owned()))
    || !k3.contains(&(OpKind::SetMode, "a".to_owned()))
    || !k3.contains(&(OpKind::SetXattr, "a".to_owned()))
  {
    return Err(format!("case 1 missing ops: {k3:?}"));
  }

  let pre_xattr = compose_volume(
    &two_plain,
    &[
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.k".to_owned(),
        value: b"v".to_vec(),
      },
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "b".to_owned(),
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
    ],
  );
  if pre_xattr != Err(DeriveError::Unsupported("a".to_owned())) {
    return Err(format!("case 2 expected Unsupported(a), got {pre_xattr:?}"));
  }

  let vac_journal = [
    VolumeOp::Rename {
      from: "a".to_owned(),
      to: "b".to_owned(),
    },
    VolumeOp::Create {
      path: "a".to_owned(),
    },
    VolumeOp::Unlink {
      path: "b".to_owned(),
    },
  ];
  let k_plain = kinds(&compose_volume(&two_plain, &vac_journal).map_err(|e| format!("{e:?}"))?);
  let k_linked = kinds(&compose_volume(&linked_two, &vac_journal).map_err(|e| format!("{e:?}"))?);
  if k_plain.contains(&(OpKind::Create, "a".to_owned()))
    || !k_plain.contains(&(OpKind::Truncate, "a".to_owned()))
    || !k_linked.contains(&(OpKind::Unlink, "a".to_owned()))
    || !k_linked.contains(&(OpKind::Create, "a".to_owned()))
  {
    return Err(format!("case 3 plain={k_plain:?} linked={k_linked:?}"));
  }

  let k_double = kinds(
    &compose_volume(
      &linked_two,
      &[
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        VolumeOp::Create {
          path: "a".to_owned(),
        },
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        VolumeOp::Create {
          path: "a".to_owned(),
        },
      ],
    )
    .map_err(|e| format!("{e:?}"))?,
  );
  if !k_double.contains(&(OpKind::Unlink, "a".to_owned()))
    || !k_double.contains(&(OpKind::Create, "a".to_owned()))
  {
    return Err(format!("case 4 double={k_double:?}"));
  }
  Ok(())
}

/// Round-27 `R26-M3` + `R26-M-S4`: Do compose (1) `[Unlink(b), Create(c), Link(b, hb)]` and
/// `[Overwrite(b), Unlink(b), Link(b, hb)]` via surviving base alias `hb -> b`, (2) negative
/// control `[Unlink(b), Link(b, b)]` without a surviving alias, (3) `R26-M-S4` `[Link(l1, a),
/// Unlink(a), Link(a, l1), Overwrite(a), Unlink(l1)]` and `[Link(l1, a), Unlink(a), Link(b, l1),
/// Overwrite(b), Unlink(l1)]`, and (4) negative control keeping `l1` referenced by `Link(c, l1)`.
/// Expect: surviving-alias unlink-relink revives `b` minimally (`A-202`), promotion removes stale
/// `linked_made` entries, and still-referenced `Made` targets refuse `Unsupported("l1")`.
#[test]
fn r27_m3_and_s4_unlink_relink_via_surviving_alias_and_linked_made_cleanup() -> Result<(), String> {
  let mut linked_b = Base::of_files(vec![("b".to_owned(), 3)]);
  linked_b.hardlinks.push(("hb".to_owned(), "b".to_owned()));

  let doc1 = compose_volume(
    &linked_b,
    &[
      VolumeOp::Unlink {
        path: "b".to_owned(),
      },
      VolumeOp::Create {
        path: "c".to_owned(),
      },
      link("b", "hb"),
    ],
  )
  .map_err(|err| format!("M3 unlink-relink failed: {err:?}"))?;
  let kinds1: Vec<(OpKind, String)> = ops_of(&doc1)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if kinds1 != vec![(OpKind::Create, "c".to_owned())] || !links_of(&doc1).is_empty() {
    return Err(format!(
      "M3 expected minimal [Create(c)], got ops={kinds1:?} links={:?}",
      links_of(&doc1)
    ));
  }

  let doc_pre_write = compose_volume(
    &linked_b,
    &[
      VolumeOp::Overwrite {
        path: "b".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Unlink {
        path: "b".to_owned(),
      },
      link("b", "hb"),
    ],
  )
  .map_err(|err| format!("M3 pre-unlink write failed: {err:?}"))?;
  let kinds_pw: Vec<(OpKind, String)> = ops_of(&doc_pre_write)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if kinds_pw != vec![(OpKind::Overwrite, "b".to_owned())] {
    return Err(format!(
      "M3 pre-write expected [Overwrite(b)], got {kinds_pw:?}"
    ));
  }

  // Negative control: bare `Unlink(b) + Link(b, b)` without a surviving alias must not revive `b`.
  let bare_self = compose_volume(
    &Base::of_files(vec![("b".to_owned(), 3)]),
    &[
      VolumeOp::Unlink {
        path: "b".to_owned(),
      },
      link("b", "b"),
    ],
  )
  .map_err(|err| format!("M3 bare self-link failed: {err:?}"))?;
  if links_of(&bare_self) != vec![("b".to_owned(), "b".to_owned(), NodeOrigin::Base)] {
    return Err(format!(
      "M3 bare self-link must stay Link(b, Base(b)), got {:?}",
      links_of(&bare_self)
    ));
  }

  let base_a = Base::of_files(vec![("a".to_owned(), 3)]);
  let s4_same = compose_volume(
    &base_a,
    &[
      link("l1", "a"),
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      link("a", "l1"),
      VolumeOp::Overwrite {
        path: "a".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Unlink {
        path: "l1".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("S4 same-path failed: {err:?}"))?;
  let kinds_s4a: Vec<(OpKind, String)> = ops_of(&s4_same)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if kinds_s4a != vec![(OpKind::Overwrite, "a".to_owned())] || !links_of(&s4_same).is_empty() {
    return Err(format!(
      "S4 same-path expected [Overwrite(a)], got {kinds_s4a:?} {:?}",
      links_of(&s4_same)
    ));
  }

  let s4_promoted = compose_volume(
    &base_a,
    &[
      link("l1", "a"),
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      link("b", "l1"),
      VolumeOp::Overwrite {
        path: "b".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Unlink {
        path: "l1".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("S4 promoted cleanup failed: {err:?}"))?;
  let ops_s4b = ops_of(&s4_promoted);
  if !ops_s4b.contains(&(OpKind::Rename, "b".to_owned(), Some("a".to_owned()), 0, 0))
    || !ops_s4b
      .iter()
      .any(|op| op.0 == OpKind::Overwrite && op.1 == "b")
    || !links_of(&s4_promoted).is_empty()
  {
    return Err(format!(
      "S4 promoted expected Rename(a->b)+Overwrite(b), got {ops_s4b:?} {:?}",
      links_of(&s4_promoted)
    ));
  }

  let s4_still_linked = compose_volume(
    &base_a,
    &[
      link("l1", "a"),
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      link("b", "l1"),
      link("c", "l1"),
      VolumeOp::Overwrite {
        path: "b".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Unlink {
        path: "l1".to_owned(),
      },
    ],
  );
  if s4_still_linked != Err(DeriveError::Unsupported("l1".to_owned())) {
    return Err(format!(
      "S4 negative control expected Unsupported(l1), got {s4_still_linked:?}"
    ));
  }
  Ok(())
}

/// Round-27 `R26-M4`: Do compose `SetMode`, `SetXattr`, and `RemoveXattr` on (1) a journal-made
/// `LinkFromSurvivor` hard link targeting a dead base entity (`Rename(a->b) + Link(a, hb) + meta`),
/// (2) a journal-made hard link targeting a live `Made` entity (`Create(m) + Link(y, m) + meta`),
/// and (3) negative controls on an untouched base hard link (`ha -> a`, preserving `A-247`
/// `base_for` equivalence). Expect: (1) promotes `a` into `Rename(b->a)` with metadata, (2) routes
/// metadata to `m`, and (3) still refuses `SetModeMissing`/`XattrMissing`.
#[test]
fn r27_m4_link_from_survivor_metadata_promotion_and_live_made_routing() -> Result<(), String> {
  let mut linked_two = Base::of_files(vec![("a".to_owned(), 3), ("b".to_owned(), 3)]);
  linked_two.hardlinks.extend([
    ("ha".to_owned(), "a".to_owned()),
    ("hb".to_owned(), "b".to_owned()),
  ]);
  linked_two
    .xattrs
    .push(("a".to_owned(), "user.old".to_owned(), b"old".to_vec()));

  for (label, meta_op, expected_kind) in [
    (
      "SetMode",
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      OpKind::SetMode,
    ),
    (
      "SetXattr",
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.k".to_owned(),
        value: b"v".to_vec(),
      },
      OpKind::SetXattr,
    ),
    (
      "RemoveXattr",
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.old".to_owned(),
      },
      OpKind::RemoveXattr,
    ),
  ] {
    let doc = compose_volume(
      &linked_two,
      &[
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "b".to_owned(),
        },
        link("a", "hb"),
        meta_op,
      ],
    )
    .map_err(|err| format!("M4 {label} failed: {err:?}"))?;
    let ops = ops_of(&doc);
    if !ops.contains(&(OpKind::Rename, "a".to_owned(), Some("b".to_owned()), 0, 0))
      || !ops.iter().any(|op| op.0 == expected_kind && op.1 == "a")
      || !links_of(&doc).is_empty()
    {
      return Err(format!(
        "M4 {label} unexpected ops={ops:?} links={:?}",
        links_of(&doc)
      ));
    }
  }

  let doc_made = compose_volume(
    &Base::default(),
    &[
      VolumeOp::Create {
        path: "m".to_owned(),
      },
      link("y", "m"),
      VolumeOp::SetMode {
        path: "y".to_owned(),
        mode: 0o755,
      },
    ],
  )
  .map_err(|err| format!("M4 live Made link SetMode failed: {err:?}"))?;
  let made_kinds: Vec<(OpKind, String)> = ops_of(&doc_made)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !made_kinds.contains(&(OpKind::SetMode, "m".to_owned()))
    || links_of(&doc_made) != vec![("y".to_owned(), "m".to_owned(), NodeOrigin::Made)]
  {
    return Err(format!(
      "M4 live Made mismatch ops={made_kinds:?} links={:?}",
      links_of(&doc_made)
    ));
  }

  let untouched_mode = compose_volume(
    &linked_two,
    &[VolumeOp::SetMode {
      path: "ha".to_owned(),
      mode: 0o755,
    }],
  );
  if untouched_mode != Err(DeriveError::SetModeMissing("ha".to_owned())) {
    return Err(format!(
      "M4 untouched mode expected SetModeMissing(ha), got {untouched_mode:?}"
    ));
  }
  let untouched_xattr = compose_volume(
    &linked_two,
    &[VolumeOp::SetXattr {
      path: "ha".to_owned(),
      name: "user.k".to_owned(),
      value: b"v".to_vec(),
    }],
  );
  if untouched_xattr != Err(DeriveError::XattrMissing("ha".to_owned())) {
    return Err(format!(
      "M4 untouched xattr expected XattrMissing(ha), got {untouched_xattr:?}"
    ));
  }
  Ok(())
}

/// Round-27 `R26-M5` + `R26-M-S1`: Do compose (1) xattr rename round-trip cycles on both newly
/// created and base files, (2) pre-rename xattr with recreate (still `Unsupported`), (3) `B2a`
/// surviving-hardlink pre-unlink/pre-rename-over `SetMode` and `SetXattr` refusals, and (4)
/// post-create metadata on a fresh `B2a` inode plus plain single-node in-place recreate controls.
/// Expect: cycles compose, cross-path/pre-`B2a`-split metadata refuses `Unsupported`, and valid
/// controls compose cleanly.
#[test]
fn r27_m5_and_s1_xattr_rename_cycle_and_b2a_pre_split_metadata_refusal() -> Result<(), String> {
  let cycle_created = compose_volume(
    &Base::default(),
    &[
      VolumeOp::Create {
        path: "x".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "x".to_owned(),
        name: "user.test".to_owned(),
        value: b"value".to_vec(),
      },
      VolumeOp::Rename {
        from: "x".to_owned(),
        to: "y".to_owned(),
      },
      VolumeOp::Rename {
        from: "y".to_owned(),
        to: "x".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("M5 created xattr cycle failed: {err:?}"))?;
  let kinds_xc: Vec<(OpKind, String)> = ops_of(&cycle_created)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !kinds_xc.contains(&(OpKind::Create, "x".to_owned()))
    || !kinds_xc.contains(&(OpKind::SetXattr, "x".to_owned()))
  {
    return Err(format!("M5 created cycle missing ops: {kinds_xc:?}"));
  }

  let plain_f = Base::of_files(vec![("f".to_owned(), 3)]);
  let cycle_three = compose_volume(
    &Base::default(),
    &[
      VolumeOp::Create {
        path: "x".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "x".to_owned(),
        name: "user.test".to_owned(),
        value: b"value".to_vec(),
      },
      VolumeOp::Rename {
        from: "x".to_owned(),
        to: "y".to_owned(),
      },
      VolumeOp::Rename {
        from: "y".to_owned(),
        to: "z".to_owned(),
      },
      VolumeOp::Rename {
        from: "z".to_owned(),
        to: "x".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("M5 3-step created xattr cycle failed: {err:?}"))?;
  if !ops_of(&cycle_three)
    .iter()
    .any(|op| op.0 == OpKind::SetXattr && op.1 == "x")
  {
    return Err(format!(
      "M5 3-step cycle missing SetXattr: {:?}",
      ops_of(&cycle_three)
    ));
  }
  let non_returning = compose_volume(
    &Base::default(),
    &[
      VolumeOp::Create {
        path: "x".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "x".to_owned(),
        name: "user.test".to_owned(),
        value: b"value".to_vec(),
      },
      VolumeOp::Rename {
        from: "x".to_owned(),
        to: "y".to_owned(),
      },
    ],
  );
  if non_returning != Err(DeriveError::Unsupported("x".to_owned())) {
    return Err(format!(
      "M5 non-returning rename expected Unsupported(x), got {non_returning:?}"
    ));
  }

  let mut linked_f = plain_f.clone();
  linked_f.hardlinks.push(("hx".to_owned(), "f".to_owned()));

  let refused_cases = [
    (
      "linked SetMode + Unlink + Create",
      vec![
        VolumeOp::SetMode {
          path: "f".to_owned(),
          mode: 0o600,
        },
        VolumeOp::Unlink {
          path: "f".to_owned(),
        },
        VolumeOp::Create {
          path: "f".to_owned(),
        },
      ],
    ),
    (
      "linked SetXattr + Unlink + Create",
      vec![
        VolumeOp::SetXattr {
          path: "f".to_owned(),
          name: "user.k".to_owned(),
          value: b"v".to_vec(),
        },
        VolumeOp::Unlink {
          path: "f".to_owned(),
        },
        VolumeOp::Create {
          path: "f".to_owned(),
        },
      ],
    ),
    (
      "linked SetMode + Create(t) + Rename(t->f)",
      vec![
        VolumeOp::SetMode {
          path: "f".to_owned(),
          mode: 0o600,
        },
        VolumeOp::Create {
          path: "t".to_owned(),
        },
        VolumeOp::Rename {
          from: "t".to_owned(),
          to: "f".to_owned(),
        },
      ],
    ),
    (
      "linked SetXattr + Create(t) + Rename(t->f)",
      vec![
        VolumeOp::SetXattr {
          path: "f".to_owned(),
          name: "user.k".to_owned(),
          value: b"v".to_vec(),
        },
        VolumeOp::Create {
          path: "t".to_owned(),
        },
        VolumeOp::Rename {
          from: "t".to_owned(),
          to: "f".to_owned(),
        },
      ],
    ),
  ];
  for (label, journal) in refused_cases {
    let res = compose_volume(&linked_f, &journal);
    if res != Err(DeriveError::Unsupported("f".to_owned())) {
      return Err(format!("S1 {label} expected Unsupported(f), got {res:?}"));
    }
  }

  // Post-create metadata on a fresh B2a inode composes cleanly.
  let post_b2a = compose_volume(
    &linked_f,
    &[
      VolumeOp::Unlink {
        path: "f".to_owned(),
      },
      VolumeOp::Create {
        path: "f".to_owned(),
      },
      VolumeOp::SetMode {
        path: "f".to_owned(),
        mode: 0o600,
      },
      VolumeOp::SetXattr {
        path: "f".to_owned(),
        name: "user.k".to_owned(),
        value: b"v".to_vec(),
      },
    ],
  )
  .map_err(|err| format!("S1 post-create B2a metadata failed: {err:?}"))?;
  let post_kinds: Vec<(OpKind, String)> = ops_of(&post_b2a)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !post_kinds.contains(&(OpKind::Unlink, "f".to_owned()))
    || !post_kinds.contains(&(OpKind::Create, "f".to_owned()))
    || !post_kinds.contains(&(OpKind::SetMode, "f".to_owned()))
    || !post_kinds.contains(&(OpKind::SetXattr, "f".to_owned()))
  {
    return Err(format!("S1 post-create B2a missing ops: {post_kinds:?}"));
  }

  // Plain single-node in-place recreate without a surviving hardlink composes cleanly and drops
  // dead pre-unlink mode/xattrs rather than leaking them onto the recreated file (`R28-M2`).
  let plain_ok = compose_volume(
    &plain_f,
    &[
      VolumeOp::SetMode {
        path: "f".to_owned(),
        mode: 0o600,
      },
      VolumeOp::SetXattr {
        path: "f".to_owned(),
        name: "user.k".to_owned(),
        value: b"v".to_vec(),
      },
      VolumeOp::Unlink {
        path: "f".to_owned(),
      },
      VolumeOp::Create {
        path: "f".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("S1 plain single-node control failed: {err:?}"))?;
  let plain_kinds: Vec<(OpKind, String)> = ops_of(&plain_ok)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !plain_kinds.contains(&(OpKind::Truncate, "f".to_owned()))
    || plain_kinds.contains(&(OpKind::SetMode, "f".to_owned()))
    || plain_kinds.contains(&(OpKind::SetXattr, "f".to_owned()))
  {
    return Err(format!(
      "S1 plain single-node must truncate without leaking dead metadata: {plain_kinds:?}"
    ));
  }
  Ok(())
}

/// Mirrors `crates/server/src/verbs.rs::declared_xattr`: returns the last `VolumeOp::SetXattr`
/// value declared at `(path, name)` in `journal`.
fn mirror_declared_xattr<'a>(journal: &'a [VolumeOp], path: &str, name: &str) -> Option<&'a [u8]> {
  journal.iter().rev().find_map(|op| match op {
    VolumeOp::SetXattr {
      path: p,
      name: n,
      value,
    } if p == path && n == name => Some(value.as_slice()),
    _ => None,
  })
}

/// Round-28 `R27-M1`: Do compose (1) `[Create(m), Link(y,m), SetXattr(y, user.note, "new")]`,
/// (2) `[Create(m), Link(y,m), SetXattr(m, "old"), SetXattr(y, "new")]`, (3) `[Create(m),
/// Link(y,m), RemoveXattr(y, user.note)]`, (4) poisoned rename cycle whose last `SetXattr` at the
/// final path carries a different value (`"v2"` vs `"v1"`), and (5) promoted `LinkFromSurvivor`
/// `[Rename(a->b), Link(a, hb), SetXattr(a, user.k, "v")]` verified against
/// `mirror_declared_xattr`. Expect: (1)–(3) refuse `XattrMissing("y")`, (4) refuses
/// `Unsupported("x")`, and (5) emits `SetXattr` at `"a"` whose `mirror_declared_xattr` packs exact
/// `"v"`.
#[test]
fn r28_m1_live_hardlink_xattr_refuses_and_promoted_xattr_packs_exact() -> Result<(), String> {
  let live_cases = [
    (
      "fresh live link SetXattr",
      vec![
        VolumeOp::Create {
          path: "m".to_owned(),
        },
        link("y", "m"),
        VolumeOp::SetXattr {
          path: "y".to_owned(),
          name: "user.note".to_owned(),
          value: b"new".to_vec(),
        },
      ],
    ),
    (
      "live link SetXattr after home SetXattr",
      vec![
        VolumeOp::Create {
          path: "m".to_owned(),
        },
        link("y", "m"),
        VolumeOp::SetXattr {
          path: "m".to_owned(),
          name: "user.note".to_owned(),
          value: b"old".to_vec(),
        },
        VolumeOp::SetXattr {
          path: "y".to_owned(),
          name: "user.note".to_owned(),
          value: b"new".to_vec(),
        },
      ],
    ),
    (
      "live link RemoveXattr",
      vec![
        VolumeOp::Create {
          path: "m".to_owned(),
        },
        link("y", "m"),
        VolumeOp::RemoveXattr {
          path: "y".to_owned(),
          name: "user.note".to_owned(),
        },
      ],
    ),
  ];
  for (label, journal) in live_cases {
    let res = compose_volume(&Base::default(), &journal);
    if res != Err(DeriveError::XattrMissing("y".to_owned())) {
      return Err(format!("{label}: expected XattrMissing(y), got {res:?}"));
    }
  }

  let poisoned_cycle = compose_volume(
    &Base::default(),
    &[
      VolumeOp::Create {
        path: "x".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "x".to_owned(),
        name: "user.k".to_owned(),
        value: b"v1".to_vec(),
      },
      VolumeOp::Rename {
        from: "x".to_owned(),
        to: "y".to_owned(),
      },
      VolumeOp::Create {
        path: "x".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "x".to_owned(),
        name: "user.k".to_owned(),
        value: b"v2".to_vec(),
      },
      VolumeOp::Unlink {
        path: "x".to_owned(),
      },
      VolumeOp::Rename {
        from: "y".to_owned(),
        to: "x".to_owned(),
      },
    ],
  );
  if poisoned_cycle != Err(DeriveError::Unsupported("x".to_owned())) {
    return Err(format!(
      "poisoned cycle expected Unsupported(x), got {poisoned_cycle:?}"
    ));
  }

  let mut linked = Base::of_files(vec![("a".to_owned(), 3), ("b".to_owned(), 3)]);
  linked.hardlinks.extend([
    ("ha".to_owned(), "a".to_owned()),
    ("hb".to_owned(), "b".to_owned()),
  ]);
  let promoted_journal = [
    VolumeOp::Rename {
      from: "a".to_owned(),
      to: "b".to_owned(),
    },
    link("a", "hb"),
    VolumeOp::SetXattr {
      path: "a".to_owned(),
      name: "user.k".to_owned(),
      value: b"val".to_vec(),
    },
  ];
  let doc = compose_volume(&linked, &promoted_journal)
    .map_err(|err| format!("promoted SetXattr failed: {err:?}"))?;
  let set_op = doc
    .ops
    .iter()
    .find(|op| op.kind == OpKind::SetXattr)
    .ok_or_else(|| "promoted SetXattr op missing".to_owned())?;
  let op_path = doc.paths.path(set_op.path).unwrap_or("");
  let op_name = doc.paths.path(set_op.at).unwrap_or("");
  let packed = mirror_declared_xattr(&promoted_journal, op_path, op_name);
  if op_path != "a" || op_name != "user.k" || packed != Some(&b"val"[..]) {
    return Err(format!(
      "promoted packed mismatch path={op_path} name={op_name} packed={packed:?}"
    ));
  }
  Ok(())
}

/// Round-28 `R27-M2` + `S3`: Do compose hardlink promotion (`Link(h, a) + Unlink(a) + op(h)`)
/// across (1) mode-only base `a` (`0o755`), (2) base `a` with xattr (`Overwrite`, `SetXattr`,
/// `RemoveXattr` `S3`), (3) `B1b` with `SetMode + SetXattr + Overwrite(h) + Create(a)`, and (4)
/// `B1b` mode-only (`SetMode(a, 0o755) + Unlink(a) + Overwrite(h) + Create(a)`). Expect: mode-only
/// promotions carry `0o755` onto `h` without transposing onto `a`, while cross-path xattr
/// promotions refuse `Unsupported("a")` instead of silently wiping or dropping xattrs.
#[test]
fn r28_m2_and_s3_promote_preserves_mode_and_refuses_cross_path_xattr_loss() -> Result<(), String> {
  let mut mode_base = Base::of_files(vec![("a".to_owned(), 3)]);
  mode_base.modes.push(("a".to_owned(), 0o755));
  let doc_mode = compose_volume(
    &mode_base,
    &[
      link("h", "a"),
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Overwrite {
        path: "h".to_owned(),
        at: 0,
        len: 1,
      },
    ],
  )
  .map_err(|err| format!("M2 mode-only promote failed: {err:?}"))?;
  let h_mode = doc_mode
    .ops
    .iter()
    .find(|op| op.kind == OpKind::SetMode && doc_mode.paths.path(op.path) == Some("h"))
    .map(|op| op.len);
  if h_mode != Some(0o755) {
    return Err(format!(
      "M2 mode-only expected h.mode=0o755, got {h_mode:?}"
    ));
  }

  let mut xattr_base = mode_base.clone();
  xattr_base
    .xattrs
    .push(("a".to_owned(), "user.k".to_owned(), b"secret".to_vec()));
  for (label, trigger) in [
    (
      "B1a-overwrite",
      VolumeOp::Overwrite {
        path: "h".to_owned(),
        at: 0,
        len: 1,
      },
    ),
    (
      "B1a-setxattr",
      VolumeOp::SetXattr {
        path: "h".to_owned(),
        name: "user.other".to_owned(),
        value: b"2".to_vec(),
      },
    ),
    (
      "S3 B1a-removexattr",
      VolumeOp::RemoveXattr {
        path: "h".to_owned(),
        name: "user.k".to_owned(),
      },
    ),
  ] {
    let res = compose_volume(
      &xattr_base,
      &[
        link("h", "a"),
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        trigger,
      ],
    );
    if res != Err(DeriveError::Unsupported("a".to_owned())) {
      return Err(format!("{label}: expected Unsupported(a), got {res:?}"));
    }
  }

  let mut b1b_base = Base::of_files(vec![("a".to_owned(), 3)]);
  b1b_base.modes.push(("a".to_owned(), 0o644));
  let b1b_xattr = compose_volume(
    &b1b_base,
    &[
      link("h", "a"),
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.secret".to_owned(),
        value: b"old".to_vec(),
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Overwrite {
        path: "h".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
    ],
  );
  if b1b_xattr != Err(DeriveError::Unsupported("a".to_owned())) {
    return Err(format!(
      "B1b-xattr expected Unsupported(a), got {b1b_xattr:?}"
    ));
  }

  let b1b_mode = compose_volume(
    &b1b_base,
    &[
      link("h", "a"),
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Overwrite {
        path: "h".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("B1b-mode failed: {err:?}"))?;
  let mode_ops: Vec<(&str, u64)> = b1b_mode
    .ops
    .iter()
    .filter(|op| op.kind == OpKind::SetMode)
    .map(|op| (b1b_mode.paths.path(op.path).unwrap_or(""), op.len))
    .collect();
  if mode_ops != vec![("h", 0o755)] {
    return Err(format!(
      "B1b-mode expected strictly SetMode(h, 0o755), got {mode_ops:?}"
    ));
  }
  let mut green = crate::engine::Green::with_origin(crate::origin::Origin {
    files: vec![("a".to_owned(), b"aaa".to_vec())],
    modes: vec![("a".to_owned(), 0o644)],
    ..crate::origin::Origin::default()
  });
  let inc = crate::engine::Increment {
    id: [41; 32],
    base: 0,
    doc: b1b_mode,
    post_state: vec![b'Z'],
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  };
  let out = green.submit(&inc);
  if !matches!(out, crate::engine::Outcome::Accepted { version: 1 }) {
    return Err(format!("B1b-mode submit expected Accepted, got {out:?}"));
  }
  if green.mode("a").is_some() || green.mode("h") != Some(0o755) {
    return Err(format!(
      "B1b-mode submit expected a.mode=None h.mode=Some(0o755), got a={:?} h={:?}",
      green.mode("a"),
      green.mode("h")
    ));
  }
  Ok(())
}

/// Round-28 `R27-M3` + `S1`: Do compose (1) `B2` revival after poisoned temp file (`[Unlink(a),
/// Create(a), SetMode(a, 0o777), SetXattr(a, user.poison, "1"), Unlink(a), Link(a, ha)]`), (2)
/// `S1` fresh temp inode isolation (`[Create(x), SetMode(x, 0o777), SetXattr(x, user.p, "1"),
/// Unlink(x), Create(x)]`), and (3) positive control `[SetMode(a, 0o755), Unlink(a), Link(a, ha)]`
/// preserving same-inode `SetMode`. Expect: dead temp metadata never leaks and same-inode `SetMode`
/// survives revival.
#[test]
fn r28_m3_and_s1_unlinked_temp_metadata_does_not_leak_and_same_inode_keeps_mode()
-> Result<(), String> {
  let mut linked_a = Base::of_files(vec![("a".to_owned(), 3)]);
  linked_a.modes.push(("a".to_owned(), 0o644));
  linked_a.hardlinks.push(("ha".to_owned(), "a".to_owned()));

  let doc_b2 = compose_volume(
    &linked_a,
    &[
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o777,
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.poison".to_owned(),
        value: b"1".to_vec(),
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      link("a", "ha"),
    ],
  )
  .map_err(|err| format!("B2 failed: {err:?}"))?;
  if !doc_b2.ops.is_empty() {
    return Err(format!(
      "B2 expected empty OpsDoc, got {:?}",
      ops_of(&doc_b2)
    ));
  }

  let doc_s1 = compose_volume(
    &Base::default(),
    &[
      VolumeOp::Create {
        path: "x".to_owned(),
      },
      VolumeOp::SetMode {
        path: "x".to_owned(),
        mode: 0o777,
      },
      VolumeOp::SetXattr {
        path: "x".to_owned(),
        name: "user.p".to_owned(),
        value: b"1".to_vec(),
      },
      VolumeOp::Unlink {
        path: "x".to_owned(),
      },
      VolumeOp::Create {
        path: "x".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("S1 failed: {err:?}"))?;
  let s1_kinds: Vec<(OpKind, String)> = ops_of(&doc_s1)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if s1_kinds != vec![(OpKind::Create, "x".to_owned())] {
    return Err(format!(
      "S1 expected strictly [Create(x)], got {s1_kinds:?}"
    ));
  }

  let doc_keep = compose_volume(
    &linked_a,
    &[
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      link("a", "ha"),
    ],
  )
  .map_err(|err| format!("M3 positive control failed: {err:?}"))?;
  let keep_mode = doc_keep
    .ops
    .iter()
    .find(|op| op.kind == OpKind::SetMode && doc_keep.paths.path(op.path) == Some("a"))
    .map(|op| op.len);
  if keep_mode != Some(0o755) {
    return Err(format!(
      "M3 positive control expected SetMode(a, 0o755), got {keep_mode:?}"
    ));
  }
  Ok(())
}

/// Round-28 `R27-M4`: Do compose double-replace journals `[Rename(a->b), Create(a), Rename(a->b)]`,
/// `[Rename(a->b), Create(c), Rename(c->b)]`, `[Rename(a->b), Create(a), Create(c), Rename(c->b)]`,
/// surviving-hardlink variant on `b`, and unlinked-link `must_unlink` clearing. Expect: zero bare
/// `Create("b")` over un-unlinked base `"b"`, and exact `Unlink`/`Truncate`/`Create` shapes.
#[test]
fn r28_m4_double_replace_onto_killed_base_never_emits_bare_create() -> Result<(), String> {
  let two = Base::of_files(vec![("a".to_owned(), 1), ("b".to_owned(), 1)]);
  for (label, journal, expected) in [
    (
      "Rab Ca Rab",
      vec![
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "b".to_owned(),
        },
        VolumeOp::Create {
          path: "a".to_owned(),
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "b".to_owned(),
        },
      ],
      vec![
        (OpKind::Unlink, "a".to_owned()),
        (OpKind::Truncate, "b".to_owned()),
      ],
    ),
    (
      "Rab Cc Rcb",
      vec![
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "b".to_owned(),
        },
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        VolumeOp::Rename {
          from: "c".to_owned(),
          to: "b".to_owned(),
        },
      ],
      vec![
        (OpKind::Unlink, "a".to_owned()),
        (OpKind::Truncate, "b".to_owned()),
      ],
    ),
    (
      "Rab Ca Cc Rcb",
      vec![
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "b".to_owned(),
        },
        VolumeOp::Create {
          path: "a".to_owned(),
        },
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        VolumeOp::Rename {
          from: "c".to_owned(),
          to: "b".to_owned(),
        },
      ],
      vec![
        (OpKind::Truncate, "a".to_owned()),
        (OpKind::Truncate, "b".to_owned()),
      ],
    ),
  ] {
    let doc = compose_volume(&two, &journal).map_err(|err| format!("{label} failed: {err:?}"))?;
    let kinds: Vec<(OpKind, String)> = ops_of(&doc)
      .into_iter()
      .map(|(kind, path, ..)| (kind, path))
      .collect();
    if kinds != expected {
      return Err(format!("{label}: expected {expected:?}, got {kinds:?}"));
    }
  }

  let mut linked_b = two;
  linked_b.hardlinks.push(("hb".to_owned(), "b".to_owned()));
  let doc_linked = compose_volume(
    &linked_b,
    &[
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "b".to_owned(),
      },
      VolumeOp::Create {
        path: "c".to_owned(),
      },
      VolumeOp::Rename {
        from: "c".to_owned(),
        to: "b".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("M4 linked b failed: {err:?}"))?;
  let linked_kinds: Vec<(OpKind, String)> = ops_of(&doc_linked)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !linked_kinds.contains(&(OpKind::Unlink, "a".to_owned()))
    || !linked_kinds.contains(&(OpKind::Unlink, "b".to_owned()))
    || !linked_kinds.contains(&(OpKind::Create, "b".to_owned()))
  {
    return Err(format!(
      "M4 linked b expected Unlink(a)+Unlink(b)+Create(b), got {linked_kinds:?}"
    ));
  }

  let doc_cleared_link = compose_volume(
    &linked_b,
    &[
      VolumeOp::Create {
        path: "c".to_owned(),
      },
      VolumeOp::Rename {
        from: "c".to_owned(),
        to: "b".to_owned(),
      },
      VolumeOp::Unlink {
        path: "hb".to_owned(),
      },
      VolumeOp::Create {
        path: "d".to_owned(),
      },
      VolumeOp::Rename {
        from: "d".to_owned(),
        to: "b".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("M4 cleared must_unlink failed: {err:?}"))?;
  let cleared_kinds: Vec<(OpKind, String)> = ops_of(&doc_cleared_link)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if cleared_kinds.contains(&(OpKind::Unlink, "b".to_owned()))
    || !cleared_kinds.contains(&(OpKind::Truncate, "b".to_owned()))
  {
    return Err(format!(
      "M4 cleared must_unlink expected Truncate(b) without Unlink(b), got {cleared_kinds:?}"
    ));
  }
  Ok(())
}

/// Round-29 `R28-M2` + `R28-M3`: Do compose (1) renamed-in non-linked unlinks before reviving a
/// linked base inode (`[Rename(b->a), SetMode(a, 0o711), Unlink(a), Link(a, c)]`, `[SetMode(b,
/// 0o711), Rename(b->a), Unlink(a), Link(a, c)]`, `[Rename(b->a), SetXattr(a, user.k, v),
/// Unlink(a), Link(a, c)]`), (2) plain non-linked base `[SetMode/SetXattr(f), Unlink(f),
/// Create(f)]` both with and without base metadata on `f`, and (3) `[SetMode(a, 0o755), Unlink(a),
/// Unlink(c)]` removing the last surviving link. Expect: dead metadata never leaks onto revived or
/// recreated inodes, base-metadata recreations emit `Unlink + Create` instead of `Truncate(0)`,
/// and unlinking the last surviving link drops dead stashed metadata cleanly.
#[test]
fn r29_m2_and_m3_dead_unlink_clears_metadata_and_base_meta_recreate_emits_unlink_create()
-> Result<(), String> {
  let mut base_linked = Base::of_files(vec![("a".to_owned(), 1), ("b".to_owned(), 1)]);
  base_linked.hardlinks.push(("c".to_owned(), "a".to_owned()));
  for (label, journal) in [
    (
      "Rba Ma Ua Lca",
      vec![
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
        VolumeOp::SetMode {
          path: "a".to_owned(),
          mode: 0o711,
        },
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        link("a", "c"),
      ],
    ),
    (
      "Mb Rba Ua Lca",
      vec![
        VolumeOp::SetMode {
          path: "b".to_owned(),
          mode: 0o711,
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        link("a", "c"),
      ],
    ),
    (
      "Rba Xa Ua Lca",
      vec![
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
        VolumeOp::SetXattr {
          path: "a".to_owned(),
          name: "user.k".to_owned(),
          value: b"dead".to_vec(),
        },
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        link("a", "c"),
      ],
    ),
  ] {
    let doc =
      compose_volume(&base_linked, &journal).map_err(|err| format!("{label} failed: {err:?}"))?;
    let kinds: Vec<(OpKind, String)> = ops_of(&doc)
      .into_iter()
      .map(|(kind, path, ..)| (kind, path))
      .collect();
    if kinds != vec![(OpKind::Unlink, "b".to_owned())] {
      return Err(format!("{label}: expected only Unlink(b), got {kinds:?}"));
    }
  }

  // Plain base file with base mode + xattr recreated must emit Unlink + Create and leak nothing.
  let mut meta_f = Base::of_files(vec![("f".to_owned(), 3)]);
  meta_f.modes.push(("f".to_owned(), 0o644));
  meta_f
    .xattrs
    .push(("f".to_owned(), "user.base".to_owned(), b"old".to_vec()));
  let doc_meta = compose_volume(
    &meta_f,
    &[
      VolumeOp::SetMode {
        path: "f".to_owned(),
        mode: 0o755,
      },
      VolumeOp::SetXattr {
        path: "f".to_owned(),
        name: "user.k".to_owned(),
        value: b"dead".to_vec(),
      },
      VolumeOp::Unlink {
        path: "f".to_owned(),
      },
      VolumeOp::Create {
        path: "f".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("meta_f recreate failed: {err:?}"))?;
  let meta_kinds: Vec<(OpKind, String)> = ops_of(&doc_meta)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if !meta_kinds.contains(&(OpKind::Unlink, "f".to_owned()))
    || !meta_kinds.contains(&(OpKind::Create, "f".to_owned()))
    || meta_kinds.contains(&(OpKind::SetMode, "f".to_owned()))
    || meta_kinds.contains(&(OpKind::SetXattr, "f".to_owned()))
  {
    return Err(format!(
      "meta_f recreate expected Unlink+Create without leaked metadata, got {meta_kinds:?}"
    ));
  }

  // Unlinking the last surviving link to a dead linked base drops stashed metadata cleanly.
  let doc_last = compose_volume(
    &base_linked,
    &[
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("last link unlink failed: {err:?}"))?;
  let last_kinds: Vec<(OpKind, String)> = ops_of(&doc_last)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if last_kinds
    != vec![
      (OpKind::Unlink, "a".to_owned()),
      (OpKind::Unlink, "c".to_owned()),
    ]
  {
    return Err(format!(
      "last link unlink expected Unlink(a)+Unlink(c), got {last_kinds:?}"
    ));
  }
  Ok(())
}

/// Round-29 `R28-M4`: Do compose and submit (1) moved-then-unlinked revivals (`[Rename(a->d),
/// Unlink(d), Link(a, c), Unlink(c)]`, `[Link(c, a), Rename(a->b), Unlink(b), Link(a, c)]`), (2)
/// mode preservation across moved revival (`SetMode(a|d, 0o755)`), (3) fail-closed cross-path
/// xattr refusal (`[Rename(a->d), SetXattr(d, ...), Unlink(d), Link(a, c)]` -> `Unsupported("d")`),
/// and (4) self-link-at-origin reconciliation (`[Rename(a->d), SetMode(d, 0o755), Link(a, c),
/// Rename(b->d)]` and `[Link(d, a), Rename(a->c), Link(a, d), Unlink(c)]`). Expect: zero
/// `TypeChanged` conflicts, exact mode/xattr preservation, and fail-closed xattr mismatch refusal.
#[test]
fn r29_m4_moved_base_revival_and_self_link_reconciliation_avoid_type_changed() -> Result<(), String>
{
  let mut linked_a = Base::of_files(vec![("a".to_owned(), 1), ("b".to_owned(), 1)]);
  linked_a.hardlinks.push(("c".to_owned(), "a".to_owned()));

  // (1) Moved-then-unlinked revival.
  let doc_rev = compose_volume(
    &linked_a,
    &[
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "d".to_owned(),
      },
      VolumeOp::Unlink {
        path: "d".to_owned(),
      },
      link("a", "c"),
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("Rad Ud Lca Uc failed: {err:?}"))?;
  let rev_kinds: Vec<(OpKind, String)> = ops_of(&doc_rev)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if rev_kinds != vec![(OpKind::Unlink, "c".to_owned())] {
    return Err(format!(
      "Rad Ud Lca Uc expected Unlink(c), got {rev_kinds:?}"
    ));
  }

  // (2) Mode set before or after Rename(a->d) survives revival onto a.
  for (label, journal) in [
    (
      "Ma Rad Ud Lca",
      vec![
        VolumeOp::SetMode {
          path: "a".to_owned(),
          mode: 0o755,
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "d".to_owned(),
        },
        VolumeOp::Unlink {
          path: "d".to_owned(),
        },
        link("a", "c"),
      ],
    ),
    (
      "Rad Md Ud Lca",
      vec![
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "d".to_owned(),
        },
        VolumeOp::SetMode {
          path: "d".to_owned(),
          mode: 0o755,
        },
        VolumeOp::Unlink {
          path: "d".to_owned(),
        },
        link("a", "c"),
      ],
    ),
  ] {
    let doc =
      compose_volume(&linked_a, &journal).map_err(|err| format!("{label} failed: {err:?}"))?;
    let modes: Vec<(&str, u64)> = doc
      .ops
      .iter()
      .filter(|op| op.kind == OpKind::SetMode)
      .map(|op| (doc.paths.path(op.path).unwrap_or(""), op.len))
      .collect();
    if modes != vec![("a", 0o755)] {
      return Err(format!(
        "{label}: expected SetMode(a, 0o755), got {modes:?}"
      ));
    }
  }

  // (3) Xattr set at d before Unlink(d) + Link(a, c) fails closed (`Unsupported("d")`).
  let xattr_moved = compose_volume(
    &linked_a,
    &[
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "d".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "d".to_owned(),
        name: "user.k".to_owned(),
        value: b"v".to_vec(),
      },
      VolumeOp::Unlink {
        path: "d".to_owned(),
      },
      link("a", "c"),
    ],
  );
  if xattr_moved != Err(DeriveError::Unsupported("d".to_owned())) {
    return Err(format!(
      "Rad Xd Ud Lca expected Unsupported(d), got {xattr_moved:?}"
    ));
  }

  // (4) Self-link-at-origin reconciliation on clobber & unlink.
  let doc_clob = compose_volume(
    &linked_a,
    &[
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "d".to_owned(),
      },
      VolumeOp::SetMode {
        path: "d".to_owned(),
        mode: 0o755,
      },
      link("a", "c"),
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "d".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("Rad Md Lca Rbd failed: {err:?}"))?;
  let mut green = crate::engine::Green::with_origin(crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    hardlinks: vec![("c".to_owned(), "a".to_owned())],
    ..crate::origin::Origin::default()
  });
  let inc = crate::engine::Increment {
    id: [42; 32],
    base: 0,
    doc: doc_clob,
    post_state: Vec::new(),
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  };
  let out = green.submit(&inc);
  if !matches!(out, crate::engine::Outcome::Accepted { version: 1 }) {
    return Err(format!("Rad Md Lca Rbd expected Accepted, got {out:?}"));
  }
  if green.mode("a") != Some(0o755)
    || green.mode("d").is_some()
    || green.content_bytes("d") != Some(b"B".as_slice())
  {
    return Err(format!(
      "Rad Md Lca Rbd state mismatch: a.mode={:?} d.mode={:?} d.bytes={:?}",
      green.mode("a"),
      green.mode("d"),
      green.content_bytes("d")
    ));
  }

  let plain_two = Base::of_files(vec![("a".to_owned(), 1), ("b".to_owned(), 1)]);
  let doc_self = compose_volume(
    &plain_two,
    &[
      link("d", "a"),
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "c".to_owned(),
      },
      link("a", "d"),
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("Lad Rac Lda Uc failed: {err:?}"))?;
  let self_kinds: Vec<(OpKind, String)> = ops_of(&doc_self)
    .into_iter()
    .map(|(kind, path, ..)| (kind, path))
    .collect();
  if self_kinds != vec![(OpKind::Link, "d".to_owned())] {
    return Err(format!(
      "Lad Rac Lda Uc expected only Link(d), got {self_kinds:?}"
    ));
  }
  Ok(())
}

/// Round-30 `R29-M2`: Do compose, submit, rebase, recompose, and resubmit recreated-then-renamed
/// metadata-free base files across all four clobber-and-replace paths (`apply_create_base` with
/// and without `Link(ha, a)`, `apply_create`, `apply_rename` re-root, and
/// `reconcile_vacated_origin` re-root). Expect: zero contradictory `Unlink("b")` beside
/// `Rename(src="b", dst="a")`, exact POSIX bytes and hardlink partitions on direct submit, and
/// clean `rebase -> recompose -> resubmit` parity.
#[test]
fn r30_m2_recreated_then_renamed_base_file_omits_contradictory_unlink() -> Result<(), String> {
  use super::compose_volume_planned;
  use crate::engine::{Green, Increment, Outcome, Rebased};

  let cases: [(&str, Vec<VolumeOp>, bool); 5] = [
    (
      "apply_create_base + Link(ha,a)",
      vec![
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "tmp".to_owned(),
        },
        VolumeOp::Unlink {
          path: "tmp".to_owned(),
        },
        VolumeOp::Create {
          path: "b".to_owned(),
        },
        link("ha", "a"),
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
      true,
    ),
    (
      "apply_create_base plain",
      vec![
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "tmp".to_owned(),
        },
        VolumeOp::Unlink {
          path: "tmp".to_owned(),
        },
        VolumeOp::Create {
          path: "b".to_owned(),
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
      false,
    ),
    (
      "apply_create in-place",
      vec![
        VolumeOp::Unlink {
          path: "b".to_owned(),
        },
        VolumeOp::Create {
          path: "b".to_owned(),
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
      false,
    ),
    (
      "apply_rename reroot",
      vec![
        VolumeOp::Create {
          path: "tmp".to_owned(),
        },
        VolumeOp::Rename {
          from: "tmp".to_owned(),
          to: "b".to_owned(),
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
      false,
    ),
    (
      "reconcile_vacated_origin reroot",
      vec![
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "tmp".to_owned(),
        },
        VolumeOp::Create {
          path: "b".to_owned(),
        },
        VolumeOp::Unlink {
          path: "tmp".to_owned(),
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
      false,
    ),
  ];

  let make_origin = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"aaa".to_vec()),
      ("b".to_owned(), b"bbb".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };

  for (idx, (label, journal, expect_ha)) in cases.into_iter().enumerate() {
    let green = Green::with_origin(make_origin());
    let (doc, _) = compose_volume_planned(&green.base_at(0), &journal)
      .map_err(|err| format!("{label}: compose failed: {err:?}"))?;
    let has_unlink_b = doc
      .ops
      .iter()
      .any(|op| op.kind == OpKind::Unlink && doc.paths.path(op.path) == Some("b"));
    let has_rename_b_to_a = doc.ops.iter().any(|op| {
      op.kind == OpKind::Rename
        && doc.paths.path(op.path) == Some("a")
        && doc.paths.path(op.src) == Some("b")
    });
    if has_unlink_b || !has_rename_b_to_a {
      return Err(format!(
        "{label}: expected Rename(b->a) without Unlink(b), got ops={:?}",
        ops_of(&doc)
      ));
    }

    let mut id = [0u8; 32];
    id[0] = u8::try_from(idx.saturating_add(100)).unwrap_or(u8::MAX);
    let inc = Increment {
      id,
      base: 0,
      doc,
      post_state: Vec::new(),
      evidence: Vec::new(),
      named: crate::named::Named::default(),
    };
    let mut g_sub = Green::with_origin(make_origin());
    let out = g_sub.submit(&inc);
    if !matches!(out, Outcome::Accepted { version: 1 }) {
      return Err(format!("{label}: submit failed: {out:?}"));
    }
    if g_sub.content_bytes("a") != Some(&b""[..])
      || g_sub.content_bytes("b").is_some()
      || (expect_ha && g_sub.content_bytes("ha") != Some(&b"aaa"[..]))
      || (!expect_ha && g_sub.content_bytes("ha").is_some())
    {
      return Err(format!(
        "{label}: unexpected post-submit state a={:?} b={:?} ha={:?}",
        g_sub.content_bytes("a"),
        g_sub.content_bytes("b"),
        g_sub.content_bytes("ha"),
      ));
    }

    let Rebased::Rebased {
      journal: restated, ..
    } = green.rebase(&inc)
    else {
      return Err(format!("{label}: rebase failed"));
    };
    let (recomposed, _) = compose_volume_planned(&green.base_at(0), &restated)
      .map_err(|err| format!("{label}: restated journal {restated:?} failed recompose: {err:?}"))?;
    let mut id_re = id;
    id_re[1] = 1;
    let inc_re = Increment {
      id: id_re,
      base: 0,
      doc: recomposed,
      post_state: Vec::new(),
      evidence: Vec::new(),
      named: crate::named::Named::default(),
    };
    let mut g_re = Green::with_origin(make_origin());
    let out_re = g_re.submit(&inc_re);
    if !matches!(out_re, Outcome::Accepted { version: 1 }) {
      return Err(format!("{label}: resubmit failed: {out_re:?}"));
    }
    if g_re.head_identity() != g_sub.head_identity() {
      return Err(format!("{label}: resubmit head identity mismatch"));
    }
  }
  Ok(())
}

/// Composes `journal`, submits it directly on `make_origin()`, and verifies that rebasing,
/// recomposing, and resubmitting produces an identical committed `Green` (`A-947` Round-31).
fn assert_compose_submit_and_rebase_parity(
  make_origin: &impl Fn() -> crate::origin::Origin,
  journal: &[VolumeOp],
  seed: u8,
  label: &str,
) -> Result<(OpsDoc, crate::engine::Green), String> {
  use super::compose_volume_planned;
  use crate::engine::{Green, Increment, Outcome, Rebased};

  let green = Green::with_origin(make_origin());
  let base = green.base_at(0);
  let (doc, plan) = compose_volume_planned(&base, journal)
    .map_err(|err| format!("{label}: compose failed: {err:?}"))?;
  let post = pack_xattr_post(&doc, &plan, journal)?;
  let inc = Increment {
    id: [seed; 32],
    base: 0,
    doc: doc.clone(),
    post_state: post,
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  };
  let mut g_sub = Green::with_origin(make_origin());
  let out = g_sub.submit(&inc);
  if !matches!(out, Outcome::Accepted { version: 1 }) {
    return Err(format!("{label}: direct submit failed: {out:?}"));
  }
  let Rebased::Rebased {
    journal: restated, ..
  } = green.rebase(&inc)
  else {
    return Err(format!("{label}: rebase failed"));
  };
  let (rdoc, rplan) = compose_volume_planned(&base, &restated)
    .map_err(|err| format!("{label}: recompose of {restated:?} failed: {err:?}"))?;
  let rpost = pack_xattr_post(&rdoc, &rplan, &restated)?;
  let mut rid = [seed; 32];
  rid[1] = seed.wrapping_add(1);
  let rinc = Increment {
    id: rid,
    base: 0,
    doc: rdoc,
    post_state: rpost,
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  };
  let mut g_re = Green::with_origin(make_origin());
  let out_re = g_re.submit(&rinc);
  if !matches!(out_re, Outcome::Accepted { version: 1 }) {
    return Err(format!("{label}: resubmit failed: {out_re:?}"));
  }
  if g_re.head_identity() != g_sub.head_identity() {
    return Err(format!("{label}: resubmit head identity mismatch"));
  }
  Ok((doc, g_sub))
}

/// Packs xattr and `Mknod` payloads from `journal` into `post_state` for `doc` (no file content writes).
fn pack_xattr_post(
  doc: &OpsDoc,
  _plan: &super::PostStatePlan,
  journal: &[VolumeOp],
) -> Result<Vec<u8>, String> {
  let size = doc
    .ops
    .iter()
    .filter(|op| op.src != u64::MAX && matches!(op.kind, OpKind::SetXattr | OpKind::Mknod))
    .map(|op| op.src.saturating_add(op.len))
    .max()
    .unwrap_or(0);
  let size_usize = usize::try_from(size).map_err(|_| "post_state overflow".to_owned())?;
  let mut post = vec![0u8; size_usize];
  for op in &doc.ops {
    if op.src == u64::MAX {
      continue;
    }
    let path = doc.paths.path(op.path).ok_or("missing path")?;
    let bytes: Vec<u8> = match op.kind {
      OpKind::SetXattr => {
        let name = doc.paths.path(op.at).ok_or("missing xattr name")?;
        journal
          .iter()
          .rev()
          .find_map(|v| match v {
            VolumeOp::SetXattr {
              path: p,
              name: n,
              value,
            } if p == path && n == name => Some(value.clone()),
            _ => None,
          })
          .ok_or_else(|| format!("missing declared xattr ({path}, {name})"))?
      }
      OpKind::Mknod => journal
        .iter()
        .rev()
        .find_map(|v| match v {
          VolumeOp::Mknod { path: p, node, .. } if p == path => Some(node.encode().to_vec()),
          _ => None,
        })
        .ok_or_else(|| format!("missing declared mknod ({path})"))?,
      _ => continue,
    };
    let start = usize::try_from(op.src).map_err(|_| "offset overflow".to_owned())?;
    let end = start.saturating_add(bytes.len());
    let slot = post
      .get_mut(start..end)
      .ok_or("payload slice out of range")?;
    slot.copy_from_slice(&bytes);
  }
  Ok(post)
}

/// Round-31 `R30-M1`: Do compose, submit, rebase, recompose, and resubmit non-fresh `Rename(a -> c)`
/// overwriting a recreated metadata-bearing or hardlinked base file `c` across all four
/// `must_unlink` producers (`apply_create`, `apply_rename`, `apply_create_base`,
/// `reconcile_vacated_origin`), plus `Unlink(a) + Create(a) + Rename(b -> a)` with distinct modes.
/// Expect: zero contradictory `Unlink(c)` beside `Rename(a -> c)` and exact `submit` vs
/// `rebase -> recompose -> resubmit` parity.
#[test]
fn r31_r30_m1_non_fresh_rename_clears_stale_must_unlink() -> Result<(), String> {
  let cases: [(&str, bool, Vec<VolumeOp>); 5] = [
    (
      "apply_create",
      false,
      vec![
        VolumeOp::Unlink {
          path: "c".to_owned(),
        },
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "c".to_owned(),
        },
      ],
    ),
    (
      "apply_rename reroot",
      false,
      vec![
        VolumeOp::Create {
          path: "tmp".to_owned(),
        },
        VolumeOp::Rename {
          from: "tmp".to_owned(),
          to: "c".to_owned(),
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "c".to_owned(),
        },
      ],
    ),
    (
      "apply_create_base",
      false,
      vec![
        VolumeOp::Rename {
          from: "c".to_owned(),
          to: "tmp".to_owned(),
        },
        VolumeOp::Unlink {
          path: "tmp".to_owned(),
        },
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "c".to_owned(),
        },
      ],
    ),
    (
      "reconcile_vacated_origin",
      false,
      vec![
        VolumeOp::Rename {
          from: "c".to_owned(),
          to: "tmp".to_owned(),
        },
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        VolumeOp::Unlink {
          path: "tmp".to_owned(),
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "c".to_owned(),
        },
      ],
    ),
    (
      "linked base c",
      true,
      vec![
        VolumeOp::Unlink {
          path: "c".to_owned(),
        },
        VolumeOp::Create {
          path: "c".to_owned(),
        },
        VolumeOp::Rename {
          from: "a".to_owned(),
          to: "c".to_owned(),
        },
      ],
    ),
  ];

  for (idx, (label, with_hl, journal)) in cases.into_iter().enumerate() {
    let make_origin = || crate::origin::Origin {
      files: vec![
        ("a".to_owned(), b"AAA".to_vec()),
        ("c".to_owned(), b"CCC".to_vec()),
      ],
      modes: vec![("c".to_owned(), 0o644)],
      xattrs: vec![("c".to_owned(), "user.k".to_owned(), b"v1".to_vec())],
      hardlinks: if with_hl {
        vec![("h".to_owned(), "c".to_owned())]
      } else {
        Vec::new()
      },
      ..crate::origin::Origin::default()
    };
    let seed = u8::try_from(idx.saturating_add(120)).unwrap_or(u8::MAX);
    let (doc, _) = assert_compose_submit_and_rebase_parity(&make_origin, &journal, seed, label)?;
    let has_unlink_c = doc
      .ops
      .iter()
      .any(|op| op.kind == OpKind::Unlink && doc.paths.path(op.path) == Some("c"));
    let has_rename_c = doc
      .ops
      .iter()
      .any(|op| op.kind == OpKind::Rename && doc.paths.path(op.path) == Some("c"));
    if has_unlink_c || !has_rename_c {
      return Err(format!(
        "{label}: expected Rename(a->c) without Unlink(c), got {:?}",
        ops_of(&doc)
      ));
    }
  }

  let make_modes = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    modes: vec![("a".to_owned(), 0o600), ("b".to_owned(), 0o755)],
    ..crate::origin::Origin::default()
  };
  let (_, g_modes) = assert_compose_submit_and_rebase_parity(
    &make_modes,
    &[
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
    ],
    130,
    "4 Ua Ca Rba",
  )?;
  if g_modes.content_bytes("a") != Some(&b"B"[..]) || g_modes.mode("a") != Some(0o755) {
    return Err(format!(
      "4 Ua Ca Rba mismatch: bytes={:?} mode={:?}",
      g_modes.content_bytes("a"),
      g_modes.mode("a")
    ));
  }
  Ok(())
}

/// Round-31 `R30-M4`: Do compose, submit, rebase, recompose, and resubmit `[RemoveXattr(a,
/// user.note), Rename(b -> a)]` (plus follow-on rename away, overriding `SetXattr`, unlinked
/// hardlink `c -> a`, and surviving hardlink refusal). Expect: base xattr removal is preserved on
/// `a` under `A-618`, never migrated to a renamed-away path, overridden by later `SetXattr`, and
/// refused when a hard link to `a` survives.
#[test]
fn r31_r30_m4_remove_xattr_before_non_fresh_rename_preserved_and_scoped() -> Result<(), String> {
  let make_base = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    modes: vec![("b".to_owned(), 0o644)],
    xattrs: vec![("a".to_owned(), "user.note".to_owned(), b"1".to_vec())],
    ..crate::origin::Origin::default()
  };
  let (_, g1) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
    ],
    140,
    "16 Da Rba",
  )?;
  if g1.xattr("a", "user.note").is_some() || g1.mode("a") != Some(0o644) {
    return Err(format!(
      "16 Da Rba mismatch: attr={:?} mode={:?}",
      g1.xattr("a", "user.note"),
      g1.mode("a")
    ));
  }

  let (_, g2) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "c".to_owned(),
      },
    ],
    141,
    "Da Rba Rac does not migrate RemoveXattr",
  )?;
  if g2.content_bytes("a").is_some() || g2.content_bytes("c") != Some(&b"B"[..]) {
    return Err("Da Rba Rac unexpected state".to_owned());
  }

  let (_, g3) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
        value: b"2".to_vec(),
      },
    ],
    142,
    "Da Rba Xa2 overrides",
  )?;
  if g3.xattr("a", "user.note") != Some(&b"2"[..]) {
    return Err(format!(
      "Da Rba Xa2 expected Some(2), got {:?}",
      g3.xattr("a", "user.note")
    ));
  }

  let make_linked = || {
    let mut origin = make_base();
    origin.hardlinks.push(("c".to_owned(), "a".to_owned()));
    origin
  };
  let (_, g4) = assert_compose_submit_and_rebase_parity(
    &make_linked,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
    143,
    "17 Da Rba Uc",
  )?;
  if g4.xattr("a", "user.note").is_some() || g4.content_bytes("c").is_some() {
    return Err(format!(
      "17 Da Rba Uc mismatch: a.attr={:?} c={:?}",
      g4.xattr("a", "user.note"),
      g4.content_bytes("c")
    ));
  }

  let linked_base = crate::engine::Green::with_origin(make_linked()).base_at(0);
  let refused = compose_volume(
    &linked_base,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
    ],
  );
  if refused != Err(DeriveError::Unsupported("a".to_owned())) {
    return Err(format!(
      "17 Da Rba surviving link expected Unsupported(a), got {refused:?}"
    ));
  }
  Ok(())
}

/// Round-31 `R30-M5`: Do compose, submit, rebase, recompose, and resubmit unobservable metadata on
/// a clobbered linked base — cancelled `SetXattr + RemoveXattr`, dead inode killed by later
/// `Unlink(c)` (both rename-over and unlink+create), and no-op `SetMode` matching base mode — plus
/// negative controls where observable differing metadata survives on `c`. Expect: unobservable
/// cases compose and match direct submit cleanly; observable diffs still refuse `Unsupported("a")`.
#[test]
fn r31_r30_m5_clobbered_linked_base_defers_refusal_to_seal() -> Result<(), String> {
  let make_plain_linked = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    hardlinks: vec![("c".to_owned(), "a".to_owned())],
    ..crate::origin::Origin::default()
  };
  let make_moded_linked = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    modes: vec![("a".to_owned(), 0o755), ("b".to_owned(), 0o600)],
    hardlinks: vec![("c".to_owned(), "a".to_owned())],
    ..crate::origin::Origin::default()
  };

  assert_compose_submit_and_rebase_parity(
    &make_plain_linked,
    &[
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
        value: b"1".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
    ],
    150,
    "1 Xa Da Rba",
  )?;
  assert_compose_submit_and_rebase_parity(
    &make_plain_linked,
    &[
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o600,
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
    151,
    "1 Ma Rba Uc",
  )?;
  assert_compose_submit_and_rebase_parity(
    &make_plain_linked,
    &[
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o600,
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
    ],
    152,
    "1 Ma Ua Ca Uc",
  )?;
  let (_, g_noop) = assert_compose_submit_and_rebase_parity(
    &make_moded_linked,
    &[
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
    ],
    153,
    "S1 K1 no-op SetMode matches base",
  )?;
  if g_noop.mode("a") != Some(0o600) || g_noop.mode("c") != Some(0o755) {
    return Err(format!(
      "S1 K1 mismatch: a={:?} c={:?}",
      g_noop.mode("a"),
      g_noop.mode("c")
    ));
  }
  assert_compose_submit_and_rebase_parity(
    &make_moded_linked,
    &[
      VolumeOp::SetMode {
        path: "a".to_owned(),
        mode: 0o755,
      },
      VolumeOp::Unlink {
        path: "a".to_owned(),
      },
      VolumeOp::Create {
        path: "a".to_owned(),
      },
    ],
    154,
    "no-op SetMode before Unlink+Create",
  )?;

  let plain_base = crate::engine::Green::with_origin(make_plain_linked()).base_at(0);
  let moded_base = crate::engine::Green::with_origin(make_moded_linked()).base_at(0);
  for (label, base, journal) in [
    (
      "observable mode diff from None",
      &plain_base,
      vec![
        VolumeOp::SetMode {
          path: "a".to_owned(),
          mode: 0o600,
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
    ),
    (
      "observable mode diff from 0o755",
      &moded_base,
      vec![
        VolumeOp::SetMode {
          path: "a".to_owned(),
          mode: 0o600,
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
    ),
    (
      "observable xattr diff from None",
      &plain_base,
      vec![
        VolumeOp::SetXattr {
          path: "a".to_owned(),
          name: "user.note".to_owned(),
          value: b"1".to_vec(),
        },
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "a".to_owned(),
        },
      ],
    ),
  ] {
    let res = compose_volume(base, &journal);
    if res != Err(DeriveError::Unsupported("a".to_owned())) {
      return Err(format!("{label}: expected Unsupported(a), got {res:?}"));
    }
  }
  Ok(())
}

/// Round-32 `R31-M2`: Do compose, submit, rebase, recompose, and resubmit (1) fresh `Create(c) +
/// SetXattr(c) + RemoveXattr(c) + Rename(c -> d) + Create(c)` (exact repro `0 Cc,Xc,Dc,Rcd,Cc`),
/// (2) base file `a` without `user.note` doing `SetXattr(a) + RemoveXattr(a) + Rename(a -> d)`,
/// (3) `Rename(b -> a) + SetXattr(a) + RemoveXattr(a)` when base `a` HAS `user.note` (must still
/// emit `RemoveXattr("a", "user.note")`!), and (4) `RemoveXattr("missing", "user.note")` (must
/// still refuse `XattrMissing`). Expect: (1)–(3) compose cleanly with exact submit/rebase parity;
/// (4) returns `DeriveError::XattrMissing("missing")`.
#[test]
fn r32_r31_m2_cancelled_xattr_on_fresh_and_absent_base_inode_composes_across_rename()
-> Result<(), String> {
  let make_plain = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let (doc_fresh, g_fresh) = assert_compose_submit_and_rebase_parity(
    &make_plain,
    &[
      VolumeOp::Create {
        path: "c".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "c".to_owned(),
        name: "user.note".to_owned(),
        value: b"X".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "c".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "c".to_owned(),
        to: "d".to_owned(),
      },
      VolumeOp::Create {
        path: "c".to_owned(),
      },
    ],
    160,
    "0 Cc,Xc,Dc,Rcd,Cc",
  )?;
  if doc_fresh.ops.len() != 2
    || g_fresh.content_bytes("c") != Some(&b""[..])
    || g_fresh.content_bytes("d") != Some(&b""[..])
    || g_fresh.xattr("c", "user.note").is_some()
    || g_fresh.xattr("d", "user.note").is_some()
  {
    return Err(format!("0 Cc,Xc,Dc,Rcd,Cc unexpected state: {doc_fresh:?}"));
  }

  let (_, g_base) = assert_compose_submit_and_rebase_parity(
    &make_plain,
    &[
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
        value: b"X".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "d".to_owned(),
      },
    ],
    161,
    "0 Xa,Da,Rad",
  )?;
  if g_base.content_bytes("d") != Some(&b"A"[..]) || g_base.xattr("d", "user.note").is_some() {
    return Err("0 Xa,Da,Rad unexpected state".to_owned());
  }

  let make_attr_a = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    xattrs: vec![("a".to_owned(), "user.note".to_owned(), b"P".to_vec())],
    ..crate::origin::Origin::default()
  };
  let (_, g_clear) = assert_compose_submit_and_rebase_parity(
    &make_attr_a,
    &[
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
        value: b"X".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
    ],
    162,
    "Rba,Xa,Da must clear base a xattr",
  )?;
  if g_clear.xattr("a", "user.note").is_some() {
    return Err(format!(
      "Rba,Xa,Da failed to clear base a xattr: {:?}",
      g_clear.xattr("a", "user.note")
    ));
  }

  let plain_base = crate::engine::Green::with_origin(make_plain()).base_at(0);
  let missing = compose_volume(
    &plain_base,
    &[VolumeOp::RemoveXattr {
      path: "missing".to_owned(),
      name: "user.note".to_owned(),
    }],
  );
  if missing != Err(DeriveError::XattrMissing("missing".to_owned())) {
    return Err(format!(
      "RemoveXattr on missing path expected XattrMissing, got {missing:?}"
    ));
  }
  Ok(())
}

/// Round-32 `R31-S1`: Do compose, submit, rebase, recompose, and resubmit `12 Da,Rba,Xa,Rda`
/// (`RemoveXattr(a) + Rename(b -> a) + SetXattr(a, X) + Rename(d -> a)`) plus the same-as-base
/// override control `Da,Rba,Xa(=P)`. Expect: intermediate `SetXattr(a)` on clobbered inode `b`
/// never erases `removed_before_clobber["a"]`, so `d` at `a` ends with `user.note == None`, while
/// final-inode override `Xa(=P)` preserves `Some(b"P")`.
#[test]
fn r32_r31_s1_removed_before_clobber_survives_intermediate_setxattr_before_second_rename()
-> Result<(), String> {
  let make_base = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
      ("d".to_owned(), b"C".to_vec()),
    ],
    xattrs: vec![("a".to_owned(), "user.note".to_owned(), b"P".to_vec())],
    ..crate::origin::Origin::default()
  };
  let (_, g1) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
        value: b"X".to_vec(),
      },
      VolumeOp::Rename {
        from: "d".to_owned(),
        to: "a".to_owned(),
      },
    ],
    163,
    "12 Da,Rba,Xa,Rda",
  )?;
  if g1.content_bytes("a") != Some(&b"C"[..]) || g1.xattr("a", "user.note").is_some() {
    return Err(format!(
      "12 Da,Rba,Xa,Rda mismatch: bytes={:?} xattr={:?}",
      g1.content_bytes("a"),
      g1.xattr("a", "user.note")
    ));
  }

  let (_, g2) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "a".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
        value: b"P".to_vec(),
      },
    ],
    164,
    "12 Da,Rba,Xa(=P) override control",
  )?;
  if g2.xattr("a", "user.note") != Some(&b"P"[..]) {
    return Err(format!(
      "Da,Rba,Xa(=P) expected Some(P), got {:?}",
      g2.xattr("a", "user.note")
    ));
  }
  Ok(())
}

/// Round-32 `R31-S2`: Do compose, submit, rebase, recompose, and resubmit
/// `[Overwrite(c), Unlink(c), Create(c), Link(b, c)]` (and sibling `reconcile_rename_dst_base` /
/// `apply_create_base` re-root paths) plus an `A-669` linked-clobber control
/// `[Overwrite(c), Rename(d -> c)]` with base link `h -> c`. Expect: zero-link superseded base
/// entities clear dead writes so `Link(b, c)` never trips `heirs_of_writes` `Unsupported("c")`,
/// while linked clobbers still hand writes to surviving base link `h`.
#[test]
fn r32_r31_s2_superseded_zero_link_base_clears_writes_before_recreate_and_link()
-> Result<(), String> {
  let make_base = || crate::origin::Origin {
    files: vec![("c".to_owned(), b"hello".to_vec())],
    ..crate::origin::Origin::default()
  };
  let (_, g1) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::Overwrite {
        path: "c".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Unlink {
        path: "c".to_owned(),
      },
      VolumeOp::Create {
        path: "c".to_owned(),
      },
      VolumeOp::Link {
        path: "b".to_owned(),
        target: "c".to_owned(),
      },
    ],
    165,
    "R31-S2 Overwrite+Unlink+Create+Link",
  )?;
  if g1.content_bytes("c") != Some(&b""[..]) || g1.hardlink("b") != Some("c") {
    return Err(format!(
      "R31-S2 recreate+link mismatch: c={:?} b={:?}",
      g1.content_bytes("c"),
      g1.hardlink("b")
    ));
  }

  let (_, g2) = assert_compose_submit_and_rebase_parity(
    &make_base,
    &[
      VolumeOp::Overwrite {
        path: "c".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Rename {
        from: "c".to_owned(),
        to: "d".to_owned(),
      },
      VolumeOp::Unlink {
        path: "d".to_owned(),
      },
      VolumeOp::Create {
        path: "c".to_owned(),
      },
      VolumeOp::Link {
        path: "b".to_owned(),
        target: "c".to_owned(),
      },
    ],
    166,
    "R31-S2 apply_create_base supersede",
  )?;
  if g2.content_bytes("c") != Some(&b""[..]) || g2.hardlink("b") != Some("c") {
    return Err("R31-S2 apply_create_base mismatch".to_owned());
  }

  // A-669 control: clobbering a linked base file by rename still preserves writes on heir h.
  let linked_origin = crate::origin::Origin {
    files: vec![
      ("c".to_owned(), b"hello".to_vec()),
      ("d".to_owned(), b"world".to_vec()),
    ],
    hardlinks: vec![("h".to_owned(), "c".to_owned())],
    ..crate::origin::Origin::default()
  };
  let base_linked = crate::engine::Green::with_origin(linked_origin).base_at(0);
  let doc = compose_volume(
    &base_linked,
    &[
      VolumeOp::Overwrite {
        path: "c".to_owned(),
        at: 0,
        len: 1,
      },
      VolumeOp::Rename {
        from: "d".to_owned(),
        to: "c".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("A-669 linked clobber compose failed: {err:?}"))?;
  let hands_to_h = doc
    .ops
    .iter()
    .any(|op| op.kind == OpKind::Overwrite && doc.paths.path(op.path) == Some("h") && op.len == 1);
  if !hands_to_h {
    return Err(format!(
      "A-669 linked clobber lost heir write on h: {doc:?}"
    ));
  }
  Ok(())
}

/// Round-33 `R32-S1`: Do compose, submit, and rebase (1) `Rmdir(d) + Mkdir(d) + SetXattr +
/// RemoveXattr` on a standing base dir `d` carrying `user.n`, (2) `Unlink(s) + Mknod(s, same_fifo)
/// + SetXattr + RemoveXattr` on a standing base FIFO `s` carrying `user.n`, and (3) brand-new
/// `Mkdir(e) + SetXattr + RemoveXattr` and differing-node `Unlink(s) + Mknod(s, socket) + SetXattr
/// + RemoveXattr`. Expect: (1) and (2) emit `OpKind::RemoveXattr` and clear `user.n` across
/// `submit` and `rebase -> recompose -> resubmit`; (3) cancels without emitting `RemoveXattr`.
#[test]
fn r33_r32_s1_same_kind_recreate_dir_and_special_emit_remove_xattr_while_fresh_cancels()
-> Result<(), String> {
  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 1,
    mtime: 1,
    ctime: 1,
    btime: 1,
  };
  let socket = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Socket,
    ..fifo
  };
  let make_origin = || crate::origin::Origin {
    dirs: vec!["d".to_owned()],
    specials: vec![("s".to_owned(), fifo)],
    xattrs: vec![
      ("d".to_owned(), "user.n".to_owned(), b"P".to_vec()),
      ("s".to_owned(), "user.n".to_owned(), b"P".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };

  let (_, g_dir) = assert_compose_submit_and_rebase_parity(
    &make_origin,
    &[
      VolumeOp::Rmdir {
        path: "d".to_owned(),
      },
      VolumeOp::Mkdir {
        path: "d".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "d".to_owned(),
        name: "user.n".to_owned(),
        value: b"W".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "d".to_owned(),
        name: "user.n".to_owned(),
      },
    ],
    170,
    "R32-S1 base dir recreate",
  )?;
  if g_dir.xattr("d", "user.n").is_some() {
    return Err("R32-S1 base dir recreate kept stale user.n".to_owned());
  }

  let (_, g_fifo) = assert_compose_submit_and_rebase_parity(
    &make_origin,
    &[
      VolumeOp::Unlink {
        path: "s".to_owned(),
      },
      VolumeOp::Mknod {
        path: "s".to_owned(),
        node: fifo,
        mode: 0o644,
      },
      VolumeOp::SetXattr {
        path: "s".to_owned(),
        name: "user.n".to_owned(),
        value: b"W".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "s".to_owned(),
        name: "user.n".to_owned(),
      },
    ],
    171,
    "R32-S1 identical base FIFO recreate",
  )?;
  if g_fifo.xattr("s", "user.n").is_some() {
    return Err("R32-S1 identical base FIFO recreate kept stale user.n".to_owned());
  }

  // Fresh dir and differing-kind Mknod still cancel SetXattr+RemoveXattr without RemoveXattr.
  let base = crate::engine::Green::with_origin(make_origin()).base_at(0);
  let fresh_doc = compose_volume(
    &base,
    &[
      VolumeOp::Mkdir {
        path: "e".to_owned(),
      },
      VolumeOp::SetXattr {
        path: "e".to_owned(),
        name: "user.n".to_owned(),
        value: b"W".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "e".to_owned(),
        name: "user.n".to_owned(),
      },
      VolumeOp::Unlink {
        path: "s".to_owned(),
      },
      VolumeOp::Mknod {
        path: "s".to_owned(),
        node: socket,
        mode: 0o644,
      },
      VolumeOp::SetXattr {
        path: "s".to_owned(),
        name: "user.n".to_owned(),
        value: b"W".to_vec(),
      },
      VolumeOp::RemoveXattr {
        path: "s".to_owned(),
        name: "user.n".to_owned(),
      },
    ],
  )
  .map_err(|err| format!("R32-S1 fresh/differing compose failed: {err:?}"))?;
  if fresh_doc
    .ops
    .iter()
    .any(|op| op.kind == OpKind::RemoveXattr)
  {
    return Err(format!(
      "fresh Mkdir / differing Mknod must not emit RemoveXattr: {fresh_doc:?}"
    ));
  }
  let socket_bytes = socket.encode();
  let mut fresh_post = Vec::new();
  if let Some(mknod_op) = fresh_doc.ops.iter().find(|op| op.kind == OpKind::Mknod) {
    let start = usize::try_from(mknod_op.src).map_err(|_| "mknod src overflow".to_owned())?;
    fresh_post.resize(start.saturating_add(socket_bytes.len()), 0);
    fresh_post[start..start + socket_bytes.len()].copy_from_slice(&socket_bytes);
  }
  let mut g_fresh = crate::engine::Green::with_origin(make_origin());
  let fresh_out = g_fresh.submit(&crate::engine::Increment {
    id: [172; 32],
    base: 0,
    doc: fresh_doc,
    post_state: fresh_post,
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  });
  let is_type_changed = matches!(
    &fresh_out,
    crate::engine::Outcome::Conflict { windows }
      if windows
        .iter()
        .any(|w| w.path == "s" && w.class == crate::verdict::MergeConflictClass::TypeChanged)
  );
  if !is_type_changed {
    return Err(format!(
      "R32-S1 differing-kind Mknod submit expected TypeChanged on s, got {fresh_out:?}"
    ));
  }
  Ok(())
}

/// Verifies `compose_volume_planned` returns identical results against `base_at` and `base_for`,
/// then runs full submit + rebase -> recompose -> resubmit parity (`A-947` Round-34 `R33-M3`).
fn assert_r33_m3_parity(
  make_origin: &impl Fn() -> crate::origin::Origin,
  journal: &[VolumeOp],
  seed: u8,
  label: &str,
) -> Result<(OpsDoc, crate::engine::Green), String> {
  let probe = crate::engine::Green::with_origin(make_origin());
  let whole = super::compose_volume_planned(&probe.base_at(0), journal);
  let limited = super::compose_volume_planned(&probe.base_for(0, journal), journal);
  if whole != limited {
    return Err(format!(
      "{label}: base_at vs base_for differed: {whole:?} vs {limited:?}"
    ));
  }
  assert_compose_submit_and_rebase_parity(make_origin, journal, seed, label)
}

/// Round-34 `R33-M3`: Do compose, submit, rebase, recompose, and resubmit intermediate-rename
/// `RemoveXattr` journals `[Rename(b->d), RemoveXattr(d, user.note), Rename(d->c|a), Create(d)]`
/// with (1) no base xattrs (`seed 0`), (2) `b` carrying `user.note` (`seed 16`) with absent target
/// xattr, plus negative controls where (3) destination `a` also carries `user.note` (`seed 20`,
/// must refuse `Unsupported("d")`), (4) base origin `a` has a surviving hard link `c -> a`
/// (`5 Da,Rab`, must refuse `Unsupported("a")`), and (5) missing/unlinked/renamed-away paths still
/// refuse `XattrMissing` / `Unsupported`.
#[test]
fn r34_r33_m3_intermediate_rename_remove_xattr_and_missing_controls() -> Result<(), String> {
  let rename_journal = |final_dst: &str| {
    vec![
      VolumeOp::Rename {
        from: "b".to_owned(),
        to: "d".to_owned(),
      },
      VolumeOp::RemoveXattr {
        path: "d".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "d".to_owned(),
        to: final_dst.to_owned(),
      },
      VolumeOp::Create {
        path: "d".to_owned(),
      },
    ]
  };
  let make_plain = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let make_b_attr = || crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    xattrs: vec![("b".to_owned(), "user.note".to_owned(), b"Q".to_vec())],
    ..crate::origin::Origin::default()
  };

  let (doc0, g0) = assert_r33_m3_parity(&make_plain, &rename_journal("c"), 180, "0 Rbd,Dd,Rdc,Cd")?;
  if doc0.ops.iter().any(|op| op.kind == OpKind::RemoveXattr)
    || g0.xattr("c", "user.note").is_some()
  {
    return Err(format!("0 Rbd,Dd,Rdc,Cd unexpected xattr state: {doc0:?}"));
  }
  let (_, g16c) =
    assert_r33_m3_parity(&make_b_attr, &rename_journal("c"), 181, "16 Rbd,Dd,Rdc,Cd")?;
  let (_, g16a) =
    assert_r33_m3_parity(&make_b_attr, &rename_journal("a"), 182, "16 Rbd,Dd,Rda,Cd")?;
  if g16c.xattr("c", "user.note").is_some() || g16a.xattr("a", "user.note").is_some() {
    return Err("16 Rbd,Dd leaked user.note".to_owned());
  }

  let both_attrs = crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    xattrs: vec![
      ("a".to_owned(), "user.note".to_owned(), b"P".to_vec()),
      ("b".to_owned(), "user.note".to_owned(), b"Q".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let b20 = crate::engine::Green::with_origin(both_attrs).base_at(0);
  if compose_volume(&b20, &rename_journal("a")) != Err(DeriveError::Unsupported("d".to_owned())) {
    return Err("20 Rbd,Dd,Rda,Cd must refuse Unsupported(d)".to_owned());
  }

  let linked_a = crate::origin::Origin {
    files: vec![
      ("a".to_owned(), b"A".to_vec()),
      ("b".to_owned(), b"B".to_vec()),
    ],
    hardlinks: vec![("c".to_owned(), "a".to_owned())],
    xattrs: vec![("a".to_owned(), "user.note".to_owned(), b"P".to_vec())],
    ..crate::origin::Origin::default()
  };
  let b5 = crate::engine::Green::with_origin(linked_a).base_at(0);
  let res5 = compose_volume(
    &b5,
    &[
      VolumeOp::RemoveXattr {
        path: "a".to_owned(),
        name: "user.note".to_owned(),
      },
      VolumeOp::Rename {
        from: "a".to_owned(),
        to: "b".to_owned(),
      },
    ],
  );
  if res5 != Err(DeriveError::Unsupported("a".to_owned())) {
    return Err(format!("5 Da,Rab must refuse Unsupported(a), got {res5:?}"));
  }

  let b0 = crate::engine::Green::with_origin(make_plain()).base_at(0);
  let missing_cases = [
    (
      "absent d",
      vec![VolumeOp::RemoveXattr {
        path: "d".to_owned(),
        name: "user.note".to_owned(),
      }],
      DeriveError::XattrMissing("d".to_owned()),
    ),
    (
      "unlinked a",
      vec![
        VolumeOp::Unlink {
          path: "a".to_owned(),
        },
        VolumeOp::RemoveXattr {
          path: "a".to_owned(),
          name: "user.note".to_owned(),
        },
      ],
      DeriveError::XattrMissing("a".to_owned()),
    ),
    (
      "renamed-away b",
      vec![
        VolumeOp::Rename {
          from: "b".to_owned(),
          to: "d".to_owned(),
        },
        VolumeOp::RemoveXattr {
          path: "b".to_owned(),
          name: "user.note".to_owned(),
        },
      ],
      DeriveError::Unsupported("b".to_owned()),
    ),
  ];
  for (label, journal, expected) in missing_cases {
    let got = compose_volume(&b0, &journal);
    if got != Err(expected.clone()) {
      return Err(format!("{label}: expected Err({expected:?}), got {got:?}"));
    }
  }
  Ok(())
}

/// Helper building a test FIFO `SpecialNode` with `mtime` for `R34-M4` tests.
fn r34_m4_fifo(mtime: i64) -> crate::special::SpecialNode {
  crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 501,
    gid: 20,
    atime: 1,
    mtime,
    ctime: 1,
    btime: 1,
  }
}

/// Round-35 `R34-M4`: Do compose, submit, rebase, recompose, and resubmit same-type recreated
/// base FIFO journals carrying base `user.note = [120]`: (1) `usxruq` (cross-kind `Socket` +
/// `SetXattr` + `RemoveXattr` + `Unlink` + `Mknod(Fifo(2))`), (2) direct `uq` (`Unlink +
/// Mknod(Fifo(2))`), (3) identical `up` (`Unlink + Mknod(Fifo(1))`), (4) pre-unlink set `yuq`,
/// (5) re-set base value `uqx` (must survive rebase -> resubmit), and (6) `uqu` (`Unlink + Mknod +
/// Unlink`, must compose cleanly without `XattrMissing`). Expect: exact `base_at == base_for`,
/// zero leaked base xattrs on recreated FIFOs, preserved re-set xattrs on `uqx`, and full
/// `submit == rebase -> recompose -> resubmit` parity.
#[test]
fn r35_r34_m4_recreated_same_type_special_xattrs_across_cross_kind_and_direct_recreate()
-> Result<(), String> {
  let fifo1 = r34_m4_fifo(1);
  let fifo2 = r34_m4_fifo(2);
  let socket = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Socket,
    ..fifo1
  };
  let make_origin = || crate::origin::Origin {
    specials: vec![("entry".to_owned(), fifo1)],
    xattrs: vec![("entry".to_owned(), "user.note".to_owned(), vec![120])],
    ..crate::origin::Origin::default()
  };
  let unlink = || VolumeOp::Unlink {
    path: "entry".to_owned(),
  };
  let mk = |node| VolumeOp::Mknod {
    path: "entry".to_owned(),
    node,
    mode: 0o600,
  };
  let set = |val: u8| VolumeOp::SetXattr {
    path: "entry".to_owned(),
    name: "user.note".to_owned(),
    value: vec![val],
  };
  let rm = || VolumeOp::RemoveXattr {
    path: "entry".to_owned(),
    name: "user.note".to_owned(),
  };

  struct R34M4Case<'a> {
    label: &'a str,
    journal: Vec<VolumeOp>,
    want_special: Option<crate::special::SpecialNode>,
    want_xattr: Option<&'a [u8]>,
    seed: u8,
  }
  let cases = [
    R34M4Case {
      label: "R34-M4 usxruq",
      journal: vec![unlink(), mk(socket), set(120), rm(), unlink(), mk(fifo2)],
      want_special: Some(fifo2),
      want_xattr: None,
      seed: 180,
    },
    R34M4Case {
      label: "R34-M4 uq",
      journal: vec![unlink(), mk(fifo2)],
      want_special: Some(fifo2),
      want_xattr: None,
      seed: 181,
    },
    R34M4Case {
      label: "R34-M4 up",
      journal: vec![unlink(), mk(fifo1)],
      want_special: Some(fifo1),
      want_xattr: None,
      seed: 182,
    },
    R34M4Case {
      label: "R34-M4 yuq",
      journal: vec![set(121), unlink(), mk(fifo2)],
      want_special: Some(fifo2),
      want_xattr: None,
      seed: 183,
    },
    R34M4Case {
      label: "R34-M4 uqx",
      journal: vec![unlink(), mk(fifo2), set(120)],
      want_special: Some(fifo2),
      want_xattr: Some(&[120]),
      seed: 184,
    },
    R34M4Case {
      label: "R34-M4 uqu",
      journal: vec![unlink(), mk(fifo2), unlink()],
      want_special: None,
      want_xattr: None,
      seed: 185,
    },
  ];
  for case in &cases {
    let (_, green) = assert_r33_m3_parity(&make_origin, &case.journal, case.seed, case.label)?;
    if green.special("entry") != case.want_special {
      return Err(format!(
        "{}: special={:?} expected {:?}",
        case.label,
        green.special("entry"),
        case.want_special
      ));
    }
    if green.xattr("entry", "user.note") != case.want_xattr {
      return Err(format!(
        "{}: xattr={:?} expected {:?}",
        case.label,
        green.xattr("entry", "user.note"),
        case.want_xattr
      ));
    }
  }
  Ok(())
}

/// Round-35 `M8`: Do compose `[Rename(a -> d), RemoveXattr(d, user.note), Rename(d -> b)]` over a
/// base holding file `a` (`user.note = "VA"`) with a surviving hard link `c -> a` (where `d`
/// itself has no base xattr, so only `base.xattr(orig, name)` distinguishes the linked base
/// inode's xattr). Expect: typed refusal `DeriveError::Unsupported("d")` (never dropping the
/// removal and leaving `c` with stale `user.note = "VA"`).
#[test]
fn r35_m8_intermediate_rename_remove_xattr_refuses_linked_base_origin() -> Result<(), String> {
  let origin = crate::origin::Origin {
    files: vec![("a".to_owned(), b"A".to_vec())],
    hardlinks: vec![("c".to_owned(), "a".to_owned())],
    xattrs: vec![("a".to_owned(), "user.note".to_owned(), b"VA".to_vec())],
    ..crate::origin::Origin::default()
  };
  let green = crate::engine::Green::with_origin(origin);
  let journal = [
    VolumeOp::Rename {
      from: "a".to_owned(),
      to: "d".to_owned(),
    },
    VolumeOp::RemoveXattr {
      path: "d".to_owned(),
      name: "user.note".to_owned(),
    },
    VolumeOp::Rename {
      from: "d".to_owned(),
      to: "b".to_owned(),
    },
  ];
  for (label, base) in [
    ("base_at", green.base_at(0)),
    ("base_for", green.base_for(0, &journal)),
  ] {
    let got = compose_volume(&base, &journal);
    if got != Err(DeriveError::Unsupported("d".to_owned())) {
      return Err(format!(
        "M8 {label}: expected Err(Unsupported(\"d\")), got {got:?}"
      ));
    }
  }
  Ok(())
}

/// Helper building a test gitlink `SpecialNode` carrying commit byte `tag` for `R35-M1` tests.
fn r35_m1_gitlink(tag: u8) -> Result<crate::special::SpecialNode, String> {
  let commit = crate::push::ObjectKey::new(&[tag; 20])
    .ok_or_else(|| "20-byte gitlink key must construct".to_owned())?;
  Ok(crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Gitlink { commit },
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  })
}

/// Extracts the post-state payload for one `Mknod` or `SetXattr` op from `journal`.
fn special_op_payload(
  doc: &OpsDoc,
  op: &crate::ops_doc::Op,
  journal: &[VolumeOp],
) -> Option<Vec<u8>> {
  let path = doc.paths.path(op.path)?;
  match op.kind {
    OpKind::Mknod => journal.iter().rev().find_map(|entry| match entry {
      VolumeOp::Mknod { path: p, node, .. } if p == path => Some(node.encode()),
      _ => None,
    }),
    OpKind::SetXattr => {
      let name = doc.paths.path(op.at)?;
      journal.iter().rev().find_map(|entry| match entry {
        VolumeOp::SetXattr {
          path: p,
          name: n,
          value,
        } if p == path && n == name => Some(value.clone()),
        _ => None,
      })
    }
    _ => None,
  }
}

/// Helper composing and submitting a special-node journal without file content, returning `(doc,
/// green, outcome)` so `R35-M1` controls assert exact POSIX state on `h` and `s`.
fn compose_and_submit_special(
  origin: &crate::origin::Origin,
  journal: &[VolumeOp],
  seed: u8,
) -> Result<(OpsDoc, crate::engine::Green, crate::engine::Outcome), String> {
  let g0 = crate::engine::Green::with_origin(origin.clone());
  let (doc, _) = super::compose_volume_planned(&g0.base_at(0), journal)
    .map_err(|err| format!("base_at compose failed: {err:?}"))?;
  let (doc_for, _) = super::compose_volume_planned(&g0.base_for(0, journal), journal)
    .map_err(|err| format!("base_for compose failed: {err:?}"))?;
  if doc != doc_for {
    return Err(format!("base_at != base_for: {doc:?} vs {doc_for:?}"));
  }
  let size = doc
    .ops
    .iter()
    .filter(|op| op.src != u64::MAX && matches!(op.kind, OpKind::SetXattr | OpKind::Mknod))
    .map(|op| op.src.saturating_add(op.len))
    .max()
    .unwrap_or(0);
  let mut post = vec![0u8; usize::try_from(size).unwrap_or(0)];
  for op in &doc.ops {
    if op.src == u64::MAX {
      continue;
    }
    if let Some(bytes) = special_op_payload(&doc, op, journal) {
      let start = usize::try_from(op.src).unwrap_or(0);
      let end = start.saturating_add(bytes.len());
      if let Some(slot) = post.get_mut(start..end) {
        slot.copy_from_slice(&bytes);
      }
    }
  }
  let inc = crate::engine::Increment {
    id: [seed; 32],
    base: 0,
    doc: doc.clone(),
    post_state: post,
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  };
  let mut green = crate::engine::Green::with_origin(origin.clone());
  let out = green.submit(&inc);
  Ok((doc, green, out))
}

/// Round-36 `R35-M1`: Do compose hardlink-split base special journals (`Fifo` and `Gitlink`,
/// `base_at` and `base_for`, both pre-`Link` and post-`Link`, `SetXattr`/`RemoveXattr`/`SetMode`,
/// and trailing `Unlink(s)` as in `lxuau`). Expect: every observable pre-unlink mutation on a
/// split base special with a surviving hard link refuses typed `DeriveError::Unsupported("s")`
/// (never silently dropping the mutation on surviving hard link `h`).
#[test]
fn r36_r35_m1_split_base_special_pre_unlink_meta_refuses_unsupported() -> Result<(), String> {
  let fifo1 = r34_m4_fifo(10);
  let fifo2 = r34_m4_fifo(20);
  let git1 = r35_m1_gitlink(1)?;
  let git2 = r35_m1_gitlink(2)?;
  let link = |p: &str, t: &str| VolumeOp::Link {
    path: p.to_owned(),
    target: t.to_owned(),
  };
  let unlink = |p: &str| VolumeOp::Unlink { path: p.to_owned() };
  let mk = |node, mode| VolumeOp::Mknod {
    path: "s".to_owned(),
    node,
    mode,
  };
  let set = |name: &str, val: &[u8]| VolumeOp::SetXattr {
    path: "s".to_owned(),
    name: name.to_owned(),
    value: val.to_vec(),
  };
  let rm = |name: &str| VolumeOp::RemoveXattr {
    path: "s".to_owned(),
    name: name.to_owned(),
  };
  let chmod = |mode| VolumeOp::SetMode {
    path: "s".to_owned(),
    mode,
  };
  let cases = [
    (
      "fifo post-link SetXattr",
      fifo1,
      vec![
        link("h", "s"),
        set("user.k", b"NEW"),
        unlink("s"),
        mk(fifo2, 0o600),
      ],
    ),
    (
      "fifo pre-link SetXattr",
      fifo1,
      vec![
        set("user.new", b"VAL"),
        link("h", "s"),
        unlink("s"),
        mk(fifo2, 0o600),
      ],
    ),
    (
      "fifo post-link RemoveXattr",
      fifo1,
      vec![link("h", "s"), rm("user.k"), unlink("s"), mk(fifo2, 0o600)],
    ),
    (
      "fifo pre-link RemoveXattr",
      fifo1,
      vec![rm("user.k"), link("h", "s"), unlink("s"), mk(fifo2, 0o600)],
    ),
    (
      "fifo post-link SetMode",
      fifo1,
      vec![
        link("h", "s"),
        chmod(0o755),
        unlink("s"),
        mk(fifo2, 0o600),
        link("t", "s"),
      ],
    ),
    (
      "fifo trailing Unlink(s) lxuau",
      fifo1,
      vec![
        link("h", "s"),
        set("user.k", b"NEW"),
        unlink("s"),
        mk(fifo2, 0o600),
        unlink("s"),
      ],
    ),
    (
      "gitlink post-link SetXattr",
      git1,
      vec![
        link("h", "s"),
        set("user.k", b"NEW"),
        unlink("s"),
        mk(git2, 0o600),
      ],
    ),
  ];
  for (label, init, journal) in cases {
    let origin = crate::origin::Origin {
      specials: vec![("s".to_owned(), init)],
      modes: vec![("s".to_owned(), 0o600)],
      xattrs: vec![("s".to_owned(), "user.k".to_owned(), b"OLD".to_vec())],
      ..crate::origin::Origin::default()
    };
    let green = crate::engine::Green::with_origin(origin);
    for (bl, base) in [
      ("base_at", green.base_at(0)),
      ("base_for", green.base_for(0, &journal)),
    ] {
      let got = compose_volume(&base, &journal);
      if got != Err(DeriveError::Unsupported("s".to_owned())) {
        return Err(format!(
          "{label} ({bl}): expected Err(Unsupported(\"s\")), got {got:?}"
        ));
      }
    }
  }
  Ok(())
}

/// Round-36 `R35-M1` negative controls & `ruq` non-duplication: Do compose and submit (1) later
/// `Unlink(h)` freeing the dead linked base special inode, (2) base-matching no-op `SetXattr` +
/// `SetMode` before split, (3) untouched split control `J1`, and (4) unlinked-then-recreated FIFO
/// after pre-unlink `RemoveXattr` (`ruq`). Expect: exact POSIX final state on both `h` and `s`,
/// zero false refusals, and exactly one `OpKind::RemoveXattr` emitted for `ruq`.
#[test]
fn r36_r35_m1_split_base_special_controls_and_ruq_canonical() -> Result<(), String> {
  let fifo1 = r34_m4_fifo(10);
  let fifo2 = r34_m4_fifo(20);
  let origin = crate::origin::Origin {
    specials: vec![("s".to_owned(), fifo1)],
    modes: vec![("s".to_owned(), 0o600)],
    xattrs: vec![("s".to_owned(), "user.k".to_owned(), b"OLD".to_vec())],
    ..crate::origin::Origin::default()
  };
  let link = VolumeOp::Link {
    path: "h".to_owned(),
    target: "s".to_owned(),
  };
  let unlink_s = VolumeOp::Unlink {
    path: "s".to_owned(),
  };
  let unlink_h = VolumeOp::Unlink {
    path: "h".to_owned(),
  };
  let mk = VolumeOp::Mknod {
    path: "s".to_owned(),
    node: fifo2,
    mode: 0o600,
  };
  let j_unlinked_h = vec![
    link.clone(),
    VolumeOp::SetXattr {
      path: "s".to_owned(),
      name: "user.k".to_owned(),
      value: b"NEW".to_vec(),
    },
    unlink_s.clone(),
    mk.clone(),
    unlink_h,
  ];
  let (_, g1, out1) = compose_and_submit_special(&origin, &j_unlinked_h, 201)?;
  if !matches!(out1, crate::engine::Outcome::Accepted { .. })
    || g1.special("h").is_some()
    || g1.hardlink("h").is_some()
    || g1.special("s") != Some(fifo2)
    || g1.xattr("s", "user.k").is_some()
  {
    return Err(format!("unlinked-h control mismatch: out={out1:?}"));
  }
  let j_noop = vec![
    link,
    VolumeOp::SetXattr {
      path: "s".to_owned(),
      name: "user.k".to_owned(),
      value: b"OLD".to_vec(),
    },
    VolumeOp::SetMode {
      path: "s".to_owned(),
      mode: 0o600,
    },
    unlink_s.clone(),
    mk.clone(),
  ];
  let (_, g2, out2) = compose_and_submit_special(&origin, &j_noop, 202)?;
  if !matches!(out2, crate::engine::Outcome::Accepted { .. })
    || g2.special("h") != Some(fifo1)
    || g2.xattr("h", "user.k") != Some(b"OLD".as_slice())
    || g2.mode("h") != Some(0o600)
    || g2.special("s") != Some(fifo2)
    || g2.xattr("s", "user.k").is_some()
  {
    return Err(format!("noop control mismatch: out={out2:?}"));
  }
  let j_ruq = vec![
    VolumeOp::RemoveXattr {
      path: "s".to_owned(),
      name: "user.k".to_owned(),
    },
    unlink_s,
    mk,
  ];
  let (doc3, g3, out3) = compose_and_submit_special(&origin, &j_ruq, 203)?;
  let rm_count = doc3
    .ops
    .iter()
    .filter(|op| op.kind == OpKind::RemoveXattr)
    .count();
  if !matches!(out3, crate::engine::Outcome::Accepted { .. })
    || rm_count != 1
    || g3.special("s") != Some(fifo2)
    || g3.xattr("s", "user.k").is_some()
  {
    return Err(format!(
      "ruq mismatch: out={out3:?} rm_count={rm_count} ops={:?}",
      doc3.ops
    ));
  }
  Ok(())
}

/// Drives [`super::compose_paced`] 1 unit per turn, asserting every turn consumes `<= 1` unit and
/// returning `(turns, result)`.
fn drive_compose_paced_one_unit(
  base: &Base,
  journal: &[VolumeOp],
) -> (usize, Result<(OpsDoc, super::PostStatePlan), DeriveError>) {
  use std::sync::atomic::{AtomicU64, Ordering};
  use std::task::Poll;
  static CLOCK: AtomicU64 = AtomicU64::new(1);
  let pace = crate::pace::Pace::new(|| CLOCK.fetch_add(1, Ordering::Relaxed));
  let mut fut = Box::pin(super::compose_paced(base, journal, &super::Ticks));
  let mut turns = 0usize;
  loop {
    pace.turn(1);
    let before = pace.units();
    let poll = pace.drive(fut.as_mut());
    let spent = pace.units().saturating_sub(before);
    assert!(
      spent <= 1,
      "turn exceeded 1-unit pace budget: spent={spent}"
    );
    turns = turns.saturating_add(1);
    if let Poll::Ready(result) = poll {
      return (turns, result);
    }
  }
}

/// Asserts that `compose_paced` produces the exact same `(OpsDoc, PostStatePlan)` as
/// `compose_volume_planned` while respecting 1-unit turns, returning its turn count.
fn assert_compose_paced_exact(
  base: &Base,
  journal: &[VolumeOp],
  label: &str,
) -> Result<usize, String> {
  let (turns, paced) = drive_compose_paced_one_unit(base, journal);
  let got = paced.map_err(|e| format!("{label}: paced failed: {e:?}"))?;
  let want = super::compose_volume_planned(base, journal)
    .map_err(|e| format!("{label}: planned failed: {e:?}"))?;
  if got != want {
    return Err(format!("{label}: paced != planned"));
  }
  Ok(turns)
}

/// Round-37 `R36-P3`: Do drive `compose_paced` 1 unit per turn over:
/// (1) 64 base files + 64 base hardlinks with 0 recreated specials vs 1 recreated special,
/// (2) 32 hardlink-split recreated base specials, and
/// (3) a `Base` with duplicate hardlink key `("dup", "first"), ("dup", "second")` carrying
/// cross-path `RemoveXattr` on `"first"` vs `"second"`.
/// Expect:
/// (1) `linked_recreated_specials` short-circuits in O(1) when `recreated.is_empty()` and paces
///     one tick per `link_nodes` entry when non-empty (`turns_with_recreated - turns_without >= 64`);
/// (2) paced output equals `compose_volume_planned` byte-for-byte with `<= 1` unit per turn; and
/// (3) `BaseIndex::link_targets` matches `BaseIndex::hardlinks` first-entry-wins semantics (refusing
///     cross-path `RemoveXattr` on `"first"` as `Unsupported` while allowing `"second"`).
#[test]
fn r37_r36_p3_compose_paced_bounded_turns_and_link_targets_parity() -> Result<(), String> {
  // Shape: 64 base hardlinks provides a clean >= 64 tick delta proving non-empty pacing vs O(1) skip.
  const LINKS: usize = 64;
  // Shape: 32 split specials verifies paced `linked_recreated_specials` and `copy_paths_paced`.
  const SPLITS: usize = 32;
  use crate::special::{SpecialKind, SpecialNode};
  let fifo1 = SpecialNode {
    kind: SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    ctime: 0,
    btime: 0,
    atime: 0,
    mtime: 1,
  };
  let fifo2 = SpecialNode { mtime: 2, ..fifo1 };

  let mut base_many = Base::default();
  for idx in 0..LINKS {
    let f = format!("f_{idx:03}");
    base_many.files.push((f.clone(), 1));
    base_many.hardlinks.push((format!("h_{idx:03}"), f));
  }
  base_many.specials.push(("s".to_owned(), fifo1));
  let turns_empty = assert_compose_paced_exact(&base_many, &[], "empty")?;
  let j_recreate = vec![
    VolumeOp::Unlink {
      path: "s".to_owned(),
    },
    VolumeOp::Mknod {
      path: "s".to_owned(),
      node: fifo2,
      mode: 0o600,
    },
  ];
  let turns_recreate = assert_compose_paced_exact(&base_many, &j_recreate, "recreate")?;
  if turns_recreate.saturating_sub(turns_empty) < LINKS {
    return Err(format!(
      "expected linked_recreated_specials to pace >= {LINKS} link_nodes ticks: empty={turns_empty} recreate={turns_recreate}"
    ));
  }

  let mut base_splits = Base::default();
  let mut j_splits = Vec::new();
  for idx in 0..SPLITS {
    let s = format!("s_{idx:03}");
    base_splits.specials.push((s.clone(), fifo1));
    j_splits.push(VolumeOp::Link {
      path: format!("hl_{idx:03}"),
      target: s.clone(),
    });
    j_splits.push(VolumeOp::Unlink { path: s.clone() });
    j_splits.push(VolumeOp::Mknod {
      path: s,
      node: fifo2,
      mode: 0o600,
    });
  }
  assert_compose_paced_exact(&base_splits, &j_splits, "splits")?;

  // Duplicate link key in `Base::hardlinks`: first entry wins (`dup -> first`), never `second`.
  let dup_base = Base {
    files: vec![("first".into(), 1), ("second".into(), 1)],
    hardlinks: vec![
      ("dup".into(), "first".into()),
      ("dup".into(), "second".into()),
    ],
    xattrs: vec![
      ("first".into(), "user.k".into(), b"v".to_vec()),
      ("second".into(), "user.k".into(), b"v".to_vec()),
    ],
    ..Base::default()
  };
  let j_first = vec![
    VolumeOp::RemoveXattr {
      path: "first".into(),
      name: "user.k".into(),
    },
    VolumeOp::Rename {
      from: "first".into(),
      to: "moved_first".into(),
    },
  ];
  let first_res = drive_compose_paced_one_unit(&dup_base, &j_first).1;
  if first_res != Err(DeriveError::Unsupported("first".into())) {
    return Err(format!("expected Unsupported(first), got {first_res:?}"));
  }
  let j_second = vec![
    VolumeOp::RemoveXattr {
      path: "second".into(),
      name: "user.k".into(),
    },
    VolumeOp::Rename {
      from: "second".into(),
      to: "moved_second".into(),
    },
  ];
  assert_compose_paced_exact(&dup_base, &j_second, "shadowed duplicate link target")?;
  Ok(())
}
