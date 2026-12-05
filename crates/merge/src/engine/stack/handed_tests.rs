//! A stack's upper that hands a write on to a link (A-669), and one that removes a file another work linked while the
//! stack's works were in flight (A-670): the question A-669 left of A-659's stacks, answered by use.

use super::Landed;
use super::tests::{Work, text, versions};
use crate::engine::{Green, Outcome};
use crate::ops_doc::{NodeOrigin, NodeRef, Op, OpKind};
use crate::origin::Origin;
use crate::verdict::MergeConflictClass;

/// A green whose origin holds `f` and `g`, each holding its name, and, when `linked`, `h` a hard link to `g`.
fn green(linked: bool) -> Green {
  let mut origin = Origin::default();
  for path in ["f", "g"] {
    origin
      .files
      .push((path.to_owned(), format!("<{path}>\n").into_bytes()));
  }
  if linked {
    origin.hardlinks.push(("h".to_owned(), "g".to_owned()));
  }
  Green::with_origin(origin)
}

/// `work` with a hard link at `path` naming the node at `target` at the work's base (A-646's node table).
fn linked(mut work: Work, path: &str, target: &str) -> Work {
  let link = work.doc.paths.intern(path);
  let target = work.doc.paths.intern(target);
  let node = work.doc.nodes.intern(NodeRef {
    path: target,
    origin: NodeOrigin::Base,
  });
  work.doc.ops.push(Op {
    kind: OpKind::Link,
    flags: 0,
    path: link,
    at: 0,
    len: 0,
    src: node,
  });
  work
}

/// Holds `held`, else says what was found.
fn check(held: bool, found: impl FnOnce() -> String) -> Result<(), String> {
  if held { Ok(()) } else { Err(found()) }
}

/// Holds that `outcome` is a conflict with a window of `class` at `path`.
fn conflicts_at(
  outcome: Option<&Landed>,
  (path, class): (&str, MergeConflictClass),
) -> Result<(), String> {
  match outcome {
    Some(Landed::Conflict { windows })
      if windows
        .iter()
        .any(|window| window.path == path && window.class == class) =>
    {
      Ok(())
    }
    other => Err(format!("landed {other:?}, not {class:?} at {path}")),
  }
}

/// A-670, A-669's question of A-659's stacks: an upper handing a write on to a link. Do: land a stack on a green holding
/// `f`, `g` and `h` a link to `g`: a bottom appending to `f`, and an upper over it that appends to `g` and removes it,
/// as the deriver declares that (the write at `h`, `g` removed). Expect both landed, `h` holding `g`'s bytes and the
/// write, nothing at `g`, and `f` appended to: the restatement carries the hand-over to the verdict, which makes `h`
/// the node's home with the write.
#[test]
fn an_upper_s_write_handed_on_to_a_link_lands_with_its_node() -> Result<(), String> {
  let mut green = green(true);
  let bottom = Work::default().extend("f", 4, b"<+b>\n").increment(1, 0);
  let upper = Work::default()
    .extend("h", 4, b"<+w>\n")
    .unlink("g")
    .upper(2);
  let landed = green.land_stack(&bottom, &[upper]);
  check(versions(&landed) == [Some(1), Some(2)], || {
    format!("landed {landed:?}")
  })?;
  let (handed, gone) = (text(&green, "h"), text(&green, "g"));
  check(
    handed.as_deref() == Some(&b"<g>\n<+w>\n"[..]) && gone.is_none(),
    || format!("h holds {handed:?} and g {gone:?}"),
  )?;
  check(
    text(&green, "f").as_deref() == Some(&b"<f>\n<+b>\n"[..]),
    || "f lost its append".to_owned(),
  )
}

/// A-670: an upper handing a write on meets a change another work made to the node's home. Do: on that green, land a
/// work appending to `g` as version 1, then a stack based at 0 whose upper hands a write on from `g` to `h`. Expect the
/// bottom landed and the upper refused delete against modify at `g`, `g` holding the other work's append and `h` still
/// a link: the upper's write was declared over bytes the head no longer holds, and is never placed over them.
#[test]
fn an_upper_s_write_handed_on_meets_a_change_to_its_node_and_conflicts() -> Result<(), String> {
  let mut green = green(true);
  let other = Work::default().extend("g", 4, b"<+o>\n").increment(9, 0);
  let landed_other = green.submit(&other);
  check(
    matches!(landed_other, Outcome::Accepted { version: 1 }),
    || format!("the other work was answered {landed_other:?}"),
  )?;
  let bottom = Work::default().extend("f", 4, b"<+b>\n").increment(1, 0);
  let upper = Work::default()
    .extend("h", 4, b"<+w>\n")
    .unlink("g")
    .upper(2);
  let landed = green.land_stack(&bottom, &[upper]);
  conflicts_at(landed.get(1), ("g", MergeConflictClass::DeleteModify))?;
  let (home, link) = (text(&green, "g"), text(&green, "h"));
  check(
    home.as_deref() == Some(&b"<g>\n<+o>\n"[..]) && link.is_none(),
    || format!("g holds {home:?} and h {link:?}"),
  )
}

/// A-670 in a stack: an upper removes a file another work linked after the stack's base, a link its base, its lower's
/// post-state, never held. Do: on a green holding `f` and `g`, land a work linking `k` to `f` as version 1, then a stack
/// based at 0 whose upper removes `f`. Expect the bottom landed and the upper refused delete against modify at `f`:
/// had it written to `f` first, the write went with the node in its own volume while `k` keeps the node at the head.
/// Before, the removal was accepted and `k` took the head's bytes.
#[test]
fn an_upper_removing_a_file_another_work_linked_under_the_stack_is_refused() -> Result<(), String> {
  let mut green = green(false);
  let link = linked(Work::default(), "k", "f").increment(9, 0);
  let linked_first = green.submit(&link);
  check(
    matches!(linked_first, Outcome::Accepted { version: 1 }),
    || format!("the link was answered {linked_first:?}"),
  )?;
  let bottom = Work::default().extend("g", 4, b"<+b>\n").increment(1, 0);
  let upper = Work::default().unlink("f").upper(2);
  let landed = green.land_stack(&bottom, &[upper]);
  conflicts_at(landed.get(1), ("f", MergeConflictClass::DeleteModify))?;
  check(text(&green, "f").as_deref() == Some(&b"<f>\n"[..]), || {
    "f was removed".to_owned()
  })
}

/// A-670 in a stack, kept: a link the stack's own bottom made is in the upper's base. Do: on a green holding `f` and
/// `g`, land a stack based at 0 whose bottom links `k` to `f` and whose upper removes `f`. Expect both landed, `k` the
/// node's home holding `f`'s bytes and nothing at `f`.
#[test]
fn an_upper_removing_a_file_its_lower_linked_lands() -> Result<(), String> {
  let mut green = green(false);
  let bottom = linked(Work::default(), "k", "f").increment(1, 0);
  let upper = Work::default().unlink("f").upper(2);
  let landed = green.land_stack(&bottom, &[upper]);
  check(versions(&landed) == [Some(1), Some(2)], || {
    format!("landed {landed:?}")
  })?;
  let (kept, gone) = (text(&green, "k"), text(&green, "f"));
  check(
    kept.as_deref() == Some(&b"<f>\n"[..]) && gone.is_none(),
    || format!("k holds {kept:?} and f {gone:?}"),
  )
}

/// Round-31 polish (`stack/judge.rs::upper_unseen_links`): Do land a stack whose upper work
/// replaces `f` with `g` (`Rename(g -> f)`) while also carrying a POSIX no-op self-rename
/// `Rename(f -> f)` (or same-file hardlink rename) after an intervening commit added an unseen hard
/// link `k -> f`. Expect: `upper_unseen_links` checks `!r.unlinks && !r.rmdirs &&
/// !renamed_sources` (matching `deciding.rs:491`) and refuses `RenameRename` on `f`.
#[test]
fn round31_upper_unseen_links_ignores_noop_rename_on_dst() -> Result<(), String> {
  let mut green = green(false);
  let link = linked(Work::default(), "k", "f").increment(9, 0);
  let linked_first = green.submit(&link);
  check(
    matches!(linked_first, Outcome::Accepted { version: 1 }),
    || format!("the link was answered {linked_first:?}"),
  )?;
  let bottom = Work::default().extend("g", 4, b"<+b>\n").increment(1, 0);
  let mut upper_work = Work::default();
  let pf = upper_work.doc.paths.intern("f");
  let pg = upper_work.doc.paths.intern("g");
  let pk = upper_work.doc.paths.intern("k");
  upper_work.doc.ops.push(Op {
    kind: OpKind::Rename,
    flags: 0,
    path: pf,
    at: 0,
    len: 0,
    src: pg,
  });
  // A no-op rename `f -> k` (same file as `f` at HEAD) puts `f` into `r.cleared()` without
  // putting `f` into `renamed_sources`.
  upper_work.doc.ops.push(Op {
    kind: OpKind::Rename,
    flags: 0,
    path: pk,
    at: 0,
    len: 0,
    src: pf,
  });
  let upper = upper_work.upper(2);
  let landed = green.land_stack(&bottom, &[upper]);
  conflicts_at(landed.get(1), ("f", MergeConflictClass::RenameRename))
}

/// Builds a `Work` containing `Rename(from -> to)` plus `SetMode("g", 0o711)` (`A-947` Round-32
/// `R31-M4`).
fn rename_and_mode_work(from: &str, to: &str) -> Work {
  let mut work = Work::default();
  let p_from = work.doc.paths.intern(from);
  let p_to = work.doc.paths.intern(to);
  let p_g = work.doc.paths.intern("g");
  work.doc.ops.push(Op {
    kind: OpKind::Rename,
    flags: 0,
    path: p_to,
    at: 0,
    len: 0,
    src: p_from,
  });
  work.doc.ops.push(Op {
    kind: OpKind::SetMode,
    flags: 0,
    path: p_g,
    at: 0,
    len: 0o711,
    src: u64::MAX,
  });
  work
}

/// Round-32 `R31-M4`: Do run raw self-rename `Rename(f -> f)` and unchanged base-hardlink no-op
/// rename `Rename(h -> g)` (plus negative control `Rename(k -> f)` on the unseen link `k`) in both
/// direct `Green::submit` and `Green::land_stack` after an intervening commit adds an unseen hard
/// link `k`. Expect: self-rename and base-hardlink no-op renames accept with `g.mode == Some(0o711)`
/// and `k` intact; renaming the unseen link `k -> f` still refuses `RenameRename`.
#[test]
fn round32_r31_m4_self_and_base_noop_rename_ignore_unseen_hardlink() -> Result<(), String> {
  // (1) Self-rename Rename(f -> f) in direct submit and land_stack.
  let mut g_sub = green(false);
  check(
    matches!(
      g_sub.submit(&linked(Work::default(), "k", "f").increment(10, 0)),
      Outcome::Accepted { version: 1 }
    ),
    || "submit link k -> f failed".to_owned(),
  )?;
  let sub_out = g_sub.submit(&rename_and_mode_work("f", "f").increment(11, 0));
  check(
    matches!(sub_out, Outcome::Accepted { version: 2 })
      && g_sub.mode("g") == Some(0o711)
      && g_sub.hardlink("k") == Some("f"),
    || format!("direct self-rename failed: {sub_out:?}"),
  )?;

  let mut g_stack = green(false);
  check(
    matches!(
      g_stack.submit(&linked(Work::default(), "k", "f").increment(12, 0)),
      Outcome::Accepted { version: 1 }
    ),
    || "stack link k -> f failed".to_owned(),
  )?;
  let bottom = Work::default().create("lower", b"").increment(13, 0);
  let landed = g_stack.land_stack(&bottom, &[rename_and_mode_work("f", "f").upper(14)]);
  check(
    matches!(landed.get(1), Some(Landed::Accepted { version: 3, .. }))
      && g_stack.mode("g") == Some(0o711)
      && g_stack.hardlink("k") == Some("f"),
    || format!("stack self-rename failed: {landed:?}"),
  )?;

  // (2) Unchanged base hardlink Rename(h -> g) with unseen link k -> g accepts in submit & stack.
  let mut g_base_hl = green(true);
  check(
    matches!(
      g_base_hl.submit(&linked(Work::default(), "k", "g").increment(15, 0)),
      Outcome::Accepted { version: 1 }
    ),
    || "link k -> g failed".to_owned(),
  )?;
  let landed_hl = g_base_hl.land_stack(
    &Work::default().create("lower", b"").increment(16, 0),
    &[rename_and_mode_work("h", "g").upper(17)],
  );
  check(
    matches!(landed_hl.get(1), Some(Landed::Accepted { version: 3, .. }))
      && g_base_hl.mode("g") == Some(0o711),
    || format!("stack base-hardlink noop rename failed: {landed_hl:?}"),
  )?;

  // (3) Negative control: renaming an unseen link k -> f still refuses RenameRename.
  let mut g_unseen = green(false);
  check(
    matches!(
      g_unseen.submit(&linked(Work::default(), "k", "f").increment(18, 0)),
      Outcome::Accepted { version: 1 }
    ),
    || "unseen link k -> f failed".to_owned(),
  )?;
  let bad = g_unseen.land_stack(
    &Work::default().create("lower", b"").increment(19, 0),
    &[rename_and_mode_work("k", "f").upper(20)],
  );
  conflicts_at(bad.get(1), ("f", MergeConflictClass::RenameRename))
}

/// Round-33 `R32-S2`: Do land a stack where an outsider concurrently links `k -> f` (v1), the
/// stack's lower work links `h -> f` (v2), and the upper work performs a POSIX no-op rename
/// `Rename(h -> f)` plus `SetMode("g", 0o711)`; also verify a negative control where the upper
/// attempts `Rename(k -> f)` on the outsider's unseen link. Expect: `Rename(h -> f)` accepts at
/// v3 with `g.mode == Some(0o711)` and both links intact, while `Rename(k -> f)` still refuses
/// `RenameRename("f")`.
#[test]
fn round33_r32_s2_stack_lower_link_noop_rename_accepts_under_outsider_link() -> Result<(), String> {
  let mut g_ok = green(false);
  check(
    matches!(
      g_ok.submit(&linked(Work::default(), "k", "f").increment(30, 0)),
      Outcome::Accepted { version: 1 }
    ),
    || "outsider link k -> f failed".to_owned(),
  )?;
  let bottom = linked(Work::default(), "h", "f").increment(31, 0);
  let landed = g_ok.land_stack(&bottom, &[rename_and_mode_work("h", "f").upper(32)]);
  check(
    matches!(landed.get(1), Some(Landed::Accepted { version: 3, .. }))
      && g_ok.mode("g") == Some(0o711)
      && g_ok.hardlink("h") == Some("f")
      && g_ok.hardlink("k") == Some("f"),
    || format!("stacked lower-link no-op rename failed: {landed:?}"),
  )?;

  // Negative control: outsider link k -> f renamed by upper still conflicts RenameRename.
  let mut g_bad = green(false);
  check(
    matches!(
      g_bad.submit(&linked(Work::default(), "k", "f").increment(33, 0)),
      Outcome::Accepted { version: 1 }
    ),
    || "outsider link k -> f (negative) failed".to_owned(),
  )?;
  let bottom_bad = linked(Work::default(), "h", "f").increment(34, 0);
  let refused = g_bad.land_stack(&bottom_bad, &[rename_and_mode_work("k", "f").upper(35)]);
  conflicts_at(refused.get(1), ("f", MergeConflictClass::RenameRename))
}
