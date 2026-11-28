//! A green's named blocks' holds on the shard's content store (A-760 (b) 4d; main's order of 2026-11-23).
//!
//! **What.** A file a green holds by its content-plane object's name alone holds no bytes: the object's are the content
//! store's, read through the plane by whatever reads the file. So the store must hold the object while a block names
//! it: each named block takes one hold of its object as it is made and gives it back as it is freed
//! (`slates_merge::engine::NameHold`). Every free decision of the store's texts goes through [`freeing`] (main's
//! ruling of 2026-11-23: the invariant sits at the free decision), which applies the greens' pending holds, the takes
//! before the gives, before it chooses what to free: so the landing's own hold of a text given back
//! (`svn_commit::release_texts`) never frees one the green named in the same turn, and a recovery's sweep of unheld
//! windows (`vcs_store::release_unheld_windows`) never frees one a replayed green names. An object one block lets go and
//! another names in the same drain is never freed between.
//!
//! **Engines let go.** The owner gives a tracked engine's holds back before it drops it (`Greens`, which keeps them
//! owed until the next free decision): a tracked engine dropped with a hold live is a bug, counted
//! ([`NAME_HOLD_DROPPED_LIVE`], from `slates_merge::engine::dropped_with_name_holds`).
//!
//! **Restarts.** The store's holders reset at a restart (`ContentStore::restore_nodes`: held by no one until a holder
//! puts or holds its object again), and an engine is tracked from its first drain after it is installed, when it takes
//! one hold for each named block it holds (`Green::track_name_holds`): a replayed green's holds are taken once, never on
//! top of the ones before the restart.

use slates_merge::engine::NameHold;
use slates_vcs::{ContentId, ContentStore};

/// Counted for each hold a green took of an object the content store does not hold, or with no content store: zero in
/// every correct use, since a named file's object is in the store before any version names it (A-761).
/// Format: a counter name in the daemon's status report.
pub(crate) const NAME_HOLD_UNHELD: &str = "merge.name_hold.unheld";

/// Counted for each tracked engine dropped with a hold still live (its owner did not give them back first): a leaked
/// hold's bug signal, zero in every correct use. Format: a counter name in the daemon's status report.
pub(crate) const NAME_HOLD_DROPPED_LIVE: &str = "merge.name_hold.dropped_live";

/// The process's count of tracked engines dropped live already counted by some shard ([`NAME_HOLD_DROPPED_LIVE`]).
static DROPPED_COUNTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A free decision of the content store's texts (module docs): the greens' pending holds applied, the takes first,
/// then `free` run over the store (none without one), within the shard's budget.
pub(crate) fn freeing<T>(
  state: &mut crate::state::ShardState,
  free: impl FnOnce(Option<&mut ContentStore>) -> T,
) -> T {
  let holds = state.greens.take_name_holds();
  if !holds.is_empty() {
    state.count(
      NAME_HOLD_APPLIED_FREEING,
      u64::try_from(holds.len()).unwrap_or(u64::MAX),
    );
  }
  let (unheld, answer) = super::within_budget(state, 0, |stores| {
    let unheld = apply(stores.content_mut(), holds);
    (unheld, free(stores.content_mut()))
  });
  if unheld > 0 {
    state.count(NAME_HOLD_UNHELD, unheld);
  }
  let dropped = slates_merge::engine::dropped_with_name_holds();
  let before = DROPPED_COUNTED.swap(dropped, std::sync::atomic::Ordering::Relaxed);
  if dropped > before {
    state.count(NAME_HOLD_DROPPED_LIVE, dropped.saturating_sub(before));
  }
  answer
}

/// Counter: the greens' pending holds a free decision applied whole ([`freeing`]): none where every step that frees
/// applies them a slice at a time first ([`apply_some`]; A-920: a staging's release of its brought texts applied a wide
/// revision's 9,000 holds in one step, 4.72 ms debug, with no text to release). Format: a counter name in the daemon's
/// status report.
pub(crate) const NAME_HOLD_APPLIED_FREEING: &str = "merge.name_hold.applied_freeing";

/// Counted for each step of [`apply_some`] that applied some of the greens' pending holds: many a wide landing shows its
/// holds were applied a slice at a time, never all at its first free decision (A-920 7c). Format: a counter name in the
/// daemon's status report.
pub(crate) const NAME_HOLD_APPLY_STEPS: &str = "merge.name_hold.apply_steps";

/// The greens' pending holds applied a hold a unit until `deadline_ns`, at least one: every take before any give, as
/// [`freeing`] applies them, each from the front of its queue in the order owed (A-920 7c: a wide landing's 9,000 holds
/// applied at its first free decision, 7.8 ms of one step, debug). A step takes the owed holds out whole and puts back
/// what it did not reach, each a move of the two queues, so it moves no hold it does not apply (main's ruling of
/// 2026-11-27 21:46: each step took the whole list, applied a few and rebuilt the rest, 22.4 GB freed over 16,000 steps
/// of one wide copy import, debug). A free decision between steps applies the rest whole, so no text a green names is
/// freed before its take, and no give comes before a take it follows. Whether none is left.
pub(crate) fn apply_some(state: &mut crate::state::ShardState, deadline_ns: u64) -> bool {
  let mut owed = state.greens.take_owed_holds();
  if owed.is_empty() {
    return true;
  }
  state.count(NAME_HOLD_APPLY_STEPS, 1);
  let unheld = super::within_budget(state, 0, |stores| {
    apply_from_front(stores.content_mut(), &mut owed, deadline_ns)
  });
  if unheld > 0 {
    state.count(NAME_HOLD_UNHELD, unheld);
  }
  let done = owed.is_empty();
  let moved = state.greens.put_back_owed_holds(owed);
  if moved > 0 {
    state.count(NAME_HOLD_REQUEUED, u64::try_from(moved).unwrap_or(u64::MAX));
  }
  done
}

/// `owed` applied from its front, a hold a unit, until `deadline_ns`, at least one: its takes in order while any is
/// left, then its gives; the takes refused. With no store, every hold at once, its takes refused (as [`apply`]).
fn apply_from_front(
  store: Option<&mut ContentStore>,
  owed: &mut crate::greens::OwedHolds,
  deadline_ns: u64,
) -> u64 {
  let Some(store) = store else {
    let takes = u64::try_from(owed.takes.len()).unwrap_or(u64::MAX);
    *owed = crate::greens::OwedHolds::default();
    return takes;
  };
  let mut unheld = 0u64;
  loop {
    if let Some(name) = owed.takes.pop_front() {
      if store.hold(&ContentId(name.hash)).is_err() {
        unheld = unheld.saturating_add(1);
      }
    } else if let Some(name) = owed.gives.pop_front() {
      let _ = store.release(&ContentId(name.hash));
    } else {
      return unheld;
    }
    if slates_rt::futures::now_ns() >= deadline_ns {
      return unheld;
    }
  }
}

/// Counter: a pending hold a step of [`apply_some`] moved without applying it, owed while the step held the queues
/// out: zero in every correct use, as a step applies from the front of what is owed only the holds it reaches (red
/// before: each step took the whole list, applied a few and put the rest back, 7,998,000 holds moved for 4,000 owed in
/// the bound's test). Format: a counter name in the daemon's status report.
pub(crate) const NAME_HOLD_REQUEUED: &str = "merge.name_hold.requeued";

/// Applies `holds` to `store`, the takes first: the takes refused (no such object, or no store).
fn apply(store: Option<&mut ContentStore>, holds: Vec<NameHold>) -> u64 {
  if holds.is_empty() {
    return 0;
  }
  let takes = holds
    .iter()
    .filter(|hold| matches!(hold, NameHold::Take(_)))
    .count() as u64;
  let Some(store) = store else {
    return takes;
  };
  let mut unheld = 0u64;
  for hold in &holds {
    if let NameHold::Take(identity) = hold
      && store.hold(&ContentId(identity.hash)).is_err()
    {
      unheld = unheld.saturating_add(1);
    }
  }
  for hold in &holds {
    if let NameHold::Give(identity) = hold {
      let _ = store.release(&ContentId(identity.hash));
    }
  }
  unheld
}

/// A named text a green's verdict or replay reads that the content plane cannot give now (A-760 (b) 4d): let go to the
/// node's store (`Away`, which its async caller brings back and retries on), or held by no one here (`Missing`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unlendable {
  /// Its windows were let go ([`ContentStore::is_away`]).
  Away(slates_merge::named::Identity),
  /// The content store does not hold it, or there is no content store.
  Missing(slates_merge::named::Identity),
}

/// Counted for each verdict judged again after its green was lent the named texts it read unlent (A-760 (b) 4d): the
/// non-vacuity counter of a base read through the plane. Format: a counter name in the daemon's status report.
pub(crate) const NAME_LENT_VERDICTS: &str = "merge.name_lend.verdicts";

/// Counted for each verdict that read a named text unlent again once lent every one its first judge named: a bug
/// signal, zero in every correct use (`Green::unlent_reads` names them all). Format: a counter name in the daemon's
/// status report.
pub(crate) const NAME_LEND_MISSED: &str = "merge.name_lend.missed";

/// Where a verdict, a commit or a replay reads the named texts it is lent (A-887): its green, the paths its increment
/// names (a copy's source among them) and the versions it reads them at. A text whose windows were let go is noted
/// with the path and version it is the green's file at, found among these, by which a Mercurial green's text comes back
/// (`hg_named`); found on the miss alone, a cold path.
pub(crate) struct ReadIn<'a> {
  /// The green.
  pub(crate) green: slates_db::catalog::VolumeId,
  /// The paths read.
  pub(crate) paths: Vec<&'a str>,
  /// The versions they are read at: the head, and the base the work was made over.
  pub(crate) versions: [u64; 2],
}

impl<'a> ReadIn<'a> {
  /// A work's verdict on `green`, over `inc`: the paths its operations name, at the green's head and the work's base.
  pub(crate) fn verdict(
    green: slates_db::catalog::VolumeId,
    head: u64,
    inc: &'a slates_merge::engine::Increment,
  ) -> ReadIn<'a> {
    ReadIn {
      green,
      paths: inc.doc.paths.paths().iter().map(String::as_str).collect(),
      versions: [head, inc.base],
    }
  }

  /// A commit or a replay on `green` of `applied`, read at `versions`: the paths each change names, a copy's source too.
  pub(crate) fn applied(
    green: slates_db::catalog::VolumeId,
    versions: [u64; 2],
    applied: &'a [slates_merge::chain_entry::Applied],
  ) -> ReadIn<'a> {
    use slates_merge::chain_entry::Applied;
    let mut paths = Vec::with_capacity(applied.len());
    for change in applied {
      match change {
        Applied::Spliced(path, _) | Applied::Created(path, _) => paths.push(path.as_str()),
        Applied::Copied { dst, from, .. } => paths.extend([dst.as_str(), from.as_str()]),
        _ => {}
      }
    }
    ReadIn {
      green,
      paths,
      versions,
    }
  }

  /// The path and version at which the green holds `identity` as a file, among these.
  fn site_of(
    &self,
    state: &crate::state::ShardState,
    identity: slates_merge::named::Identity,
  ) -> Option<(slates_db::catalog::VolumeId, &'a str, u64)> {
    let engine = state.greens.get(&self.green)?;
    self.versions.iter().find_map(|version| {
      self.paths.iter().find_map(|path| {
        matches!(
          engine.content_ref_at(path, *version),
          Some(slates_merge::engine::ContentAt::Named(named)) if named == identity
        )
        .then_some((self.green, *path, *version))
      })
    })
  }
}

/// Lends the engine of `read_in`'s green each of `wanted`, read whole from the shard's content plane (A-760 (b) 4d):
/// refused, nothing lent, naming the first the plane cannot give now.
pub(crate) fn lend_from_plane(
  state: &mut crate::state::ShardState,
  read_in: &ReadIn<'_>,
  wanted: &std::collections::BTreeSet<slates_merge::named::Identity>,
) -> Result<(), Unlendable> {
  let green = read_in.green;
  let read = read_from_plane(state, wanted, Some(read_in))?;
  let Some(mut engine) = state.greens.get_mut(&green) else {
    return match wanted.first() {
      Some(identity) => Err(Unlendable::Missing(*identity)),
      None => Ok(()),
    };
  };
  for (identity, bytes) in read {
    engine.lend(identity, bytes);
  }
  Ok(())
}

/// Each of `wanted` read whole from the shard's content plane (A-760 (b) 4d), to lend an engine: refused naming the
/// first the plane cannot give now, a let-go one noted where `read_in` reads it ([`ReadIn`]).
pub(crate) fn read_from_plane(
  state: &crate::state::ShardState,
  wanted: &std::collections::BTreeSet<slates_merge::named::Identity>,
  read_in: Option<&ReadIn<'_>>,
) -> Result<Vec<(slates_merge::named::Identity, Vec<u8>)>, Unlendable> {
  use slates_merge::named::Objects;
  let mut read = Vec::with_capacity(wanted.len());
  {
    let Some(store) = state.vcs_stores.content() else {
      return match wanted.first() {
        Some(identity) => Err(Unlendable::Missing(*identity)),
        None => Ok(read),
      };
    };
    let objects = super::named_objects::PlaneObjects {
      store,
      kept_in: &state.store.content,
    };
    for identity in wanted {
      let refused = || {
        if store.is_away(&ContentId(identity.hash)) {
          Unlendable::Away(*identity)
        } else {
          Unlendable::Missing(*identity)
        }
      };
      let len = usize::try_from(identity.len).map_err(|_| refused())?;
      let mut bytes = Vec::new();
      bytes.try_reserve_exact(len).map_err(|_| refused())?;
      bytes.resize(len, 0);
      if len > 0 && objects.read(identity, 0, &mut bytes).is_err() {
        // Its windows let go: noted for the call's async frame, which parks it (`named_objects::away_scope`).
        let seen = read_in.and_then(|read_in| read_in.site_of(state, *identity));
        super::named_objects::note_if_away(&objects, *identity, (0, identity.len), seen);
        return Err(refused());
      }
      read.push((*identity, bytes));
    }
  }
  Ok(read)
}

/// Lets go every named text green `green`'s engine was lent (A-760 (b) 4d), so no named block holds bytes between
/// steps.
pub(crate) fn let_go_lent(
  state: &mut crate::state::ShardState,
  green: slates_db::catalog::VolumeId,
) {
  if let Some(mut engine) = state.greens.get_mut(&green) {
    engine.let_named_bytes_go();
  }
}

/// Commits green `green`'s held verdict `judged` (`Green::commit_judged`), the named texts its commit reads lent it from
/// the content plane first and let go after (A-760 (b) 4d): `None` for a green not here, or a commit refused (its head
/// moved, or a text the plane cannot give now).
pub(crate) fn commit_judged_lent(
  state: &mut crate::state::ShardState,
  green: slates_db::catalog::VolumeId,
  judged: slates_merge::engine::Judged,
) -> Option<(u64, Vec<slates_merge::chain_entry::Applied>)> {
  let unlent = state.greens.get(&green)?.commit_unlent(&judged);
  let at = judged.at();
  if !unlent.is_empty()
    && lend_from_plane(
      state,
      &ReadIn::applied(green, [at, at], judged.applied()),
      &unlent,
    )
    .is_err()
  {
    return None;
  }
  let mut engine = state.greens.get_mut(&green)?;
  let committed = engine.commit_judged(judged).ok();
  engine.let_named_bytes_go();
  committed
}

/// Applies `applied` to green `green` for `inc` as its chain entry records it (`Green::apply_recorded`'s run), each named
/// text its apply reads that the green holds by name alone lent it from the content plane as the run meets it
/// ([`lend_named`]) and let go after (A-760 (b) 4d): the version it committed, or `None` for a green not here or a text
/// the plane cannot give now.
pub(crate) fn apply_recorded_lent(
  state: &mut crate::state::ShardState,
  green: slates_db::catalog::VolumeId,
  (inc, applied): (
    &mut slates_merge::engine::Increment,
    &[slates_merge::chain_entry::Applied],
  ),
) -> Option<u64> {
  let begun = state.greens.get_mut(&green)?.begin_applying(inc, applied);
  let slates_merge::engine::Begun::Applying(mut run) = begun else {
    let slates_merge::engine::Begun::Answered(version) = begun else {
      return None;
    };
    return Some(version);
  };
  let version = loop {
    let stepped = state
      .greens
      .get_mut(&green)?
      .apply_step(&mut run, inc, applied, &mut || false);
    match stepped {
      slates_merge::engine::ApplyStep::More => {}
      slates_merge::engine::ApplyStep::Done(version)
      | slates_merge::engine::ApplyStep::Answered(version) => break version,
      slates_merge::engine::ApplyStep::Lend(unlent) => {
        if lend_named(state, green, (inc, applied), &unlent).is_none() {
          // Its stage given up, nothing of it left on the green (A-752 part 3c Unit A).
          if let Some(mut engine) = state.greens.get_mut(&green) {
            engine.abandon_staging(*run);
          }
          return None;
        }
      }
    }
  };
  state.greens.get_mut(&green)?.let_named_bytes_go();
  Some(version)
}

/// Lends green `green` each of `unlent`, texts its apply of `applied` for `inc` reads that it holds by name alone
/// (`slates_merge::engine::ApplyStep::Lend`), from the content plane: kept until `Green::let_named_bytes_go`. `None`
/// for a green not here or a text the plane cannot give now.
pub(crate) fn lend_named(
  state: &mut crate::state::ShardState,
  green: slates_db::catalog::VolumeId,
  (inc, applied): (
    &slates_merge::engine::Increment,
    &[slates_merge::chain_entry::Applied],
  ),
  unlent: &std::collections::BTreeSet<slates_merge::named::Identity>,
) -> Option<()> {
  let head = state.greens.get(&green)?.head();
  lend_from_plane(
    state,
    &ReadIn::applied(green, [head, inc.base], applied),
    unlent,
  )
  .ok()
}

/// Counted: the bytes of committed texts' windows a landing let go once its changeset was durable on the node's store
/// (A-760 (b) 4d, main's ruling (B) of 2026-11-23: a landed text is repository, kept on disk; RAM holds nothing of it).
/// Format: a counter name in the daemon's status report.
pub(crate) const LANDED_TEXT_LET_GO_BYTES: &str = "merge.name_hold.landed_let_go_bytes";

/// Counted: a landed text's window a let-go kept because a reader that brought it back reads it still
/// (`vcs_store::landed_pin`'s `"reader"`). Format: a counter name in the daemon's status report.
pub(crate) const LANDED_TEXT_PINNED_READER: &str = "merge.name_hold.landed_pinned_reader";

/// Counted: a landed text's window a let-go kept because a home holds it for its region here (`vcs_store::landed_pin`'s
/// `"homes"`). Format: a counter name in the daemon's status report.
pub(crate) const LANDED_TEXT_PINNED_HOMES: &str = "merge.name_hold.landed_pinned_homes";

/// Unpins each of `texts`, an import's texts pinned as it sealed them (`svn_import::texts`, `ContentStore::pin_unlanded`;
/// main's ruling (B) of 2026-11-24), once each: their batch landed, or their write ended. Called before the holds they
/// came with are given back, as the store asks (a freed window takes its count with it).
pub(crate) fn unpin_texts(state: &mut crate::state::ShardState, texts: &[[u8; 32]]) {
  if texts.is_empty() {
    return;
  }
  super::within_budget(state, 0, |stores| {
    if let Some(content) = stores.content_mut() {
      for text in texts {
        content.unpin_unlanded(&ContentId(*text));
      }
    }
  });
}

/// Lets go the windows of each of `texts`, a landing's committed texts, once its changeset is durable on the node's
/// store (main's ruling (B)): each text's entry and its holds stay (the green's, by name), its windows go `Away`, and the
/// first read brings them back from the node's store. Pinned as any landed window is (`vcs_store::landed_pin`). The
/// bytes let go, counted. A synchronous test history, which can bring nothing back, keeps them
/// (`vcs_store::KEEP_LANDED`).
pub(crate) fn let_go_landed_texts(state: &mut crate::state::ShardState, texts: &[[u8; 32]]) -> u64 {
  #[cfg(test)]
  if super::KEEP_LANDED.with(core::cell::Cell::get) {
    return 0;
  }
  if texts.is_empty() {
    return 0;
  }
  // Each window kept counted by the holder that pinned it, so a text left resident says why.
  let (reader, homes) = (core::cell::Cell::new(0u64), core::cell::Cell::new(0u64));
  let pinned = |window: &ContentId| {
    let by = super::landed_pin(window);
    match by {
      Some("reader") => reader.set(reader.get().saturating_add(1)),
      Some(_) => homes.set(homes.get().saturating_add(1)),
      None => {}
    }
    by
  };
  let freed = super::within_budget(state, 0, |stores| {
    let Some(content) = stores.content_mut() else {
      return 0;
    };
    let mut freed = 0u64;
    for text in texts.iter().map(|text| ContentId(*text)) {
      if content.contains(&text) {
        let (bytes, _) = content.let_go_object_landed(&text, &pinned);
        freed = freed.saturating_add(bytes);
      }
    }
    freed
  });
  if freed > 0 {
    state.count(LANDED_TEXT_LET_GO_BYTES, freed);
    super::release_excess_extents(state);
  }
  state.count(LANDED_TEXT_PINNED_READER, reader.get());
  state.count(LANDED_TEXT_PINNED_HOMES, homes.get());
  freed
}

/// Gives back the holds a bring-back took of `texts` (`svn_texts::bring_whole`'s, landed texts brought whole for a step)
/// and lets their windows go again (main's ruling (B): a landed text's bytes are the node's store's, so RAM keeps none of
/// them once the step that wanted them whole has run; a green's hold keeps their entries).
pub(crate) fn give_back_brought(state: &mut crate::state::ShardState, texts: &[[u8; 32]]) {
  if texts.is_empty() {
    return;
  }
  crate::repository::svn_commit::release_texts(state, None, texts);
  let_go_landed_texts(state, texts);
}

/// Whether `store` keeps any byte of the object `identity` (`len` bytes) resident: a window of it not let go (main's
/// ruling (B): a landed text keeps its entry, the green's hold, and no window once its changeset is durable).
pub(crate) fn resident(store: &ContentStore, identity: [u8; 32], len: u64) -> bool {
  let root = ContentId(identity);
  let mut at = 0u64;
  while at < len.max(1) {
    let Some((window, start, width)) = store.window_holding(&root, len, at) else {
      return false;
    };
    // Held and not let go: `window_holding` names an object of one window by its root whether or not the store holds
    // it, so an object the store holds nothing of read as resident (the crash test's `kept` and the copy-back red read
    // it so).
    if store.contains(&window) && !store.is_away(&window) {
      return true;
    }
    at = start.saturating_add(width.max(1));
  }
  false
}

#[cfg(test)]
mod tests {
  use slates_merge::engine::NameHold;
  use slates_merge::named::Identity;
  use slates_vcs::{ContentId, ContentStore};

  /// The window the test's stores are made with: small, so a text is one window.
  const WINDOW: usize = 256;

  /// A store holding `texts` put once each, and their names.
  fn holding(texts: &[&[u8]]) -> (ContentStore, Vec<Identity>) {
    let mut store = ContentStore::new(1 << 20, WINDOW).expect("a store");
    let names = texts
      .iter()
      .map(|text| {
        let id = store.put(text).expect("room for the text");
        Identity {
          hash: id.0,
          len: u64::try_from(text.len()).expect("a length"),
        }
      })
      .collect();
    (store, names)
  }

  /// Each of `names`' holders in `store`.
  fn holders(store: &ContentStore, names: &[Identity]) -> Vec<u64> {
    names
      .iter()
      .map(|name| store.holders(&ContentId(name.hash)))
      .collect()
  }

  /// Shape: the holds of each kind the bounded-step test owes, enough that a step moving what it does not apply shows.
  const OWED: usize = 2000;

  /// A-920 7c's bound (main's ruling of 2026-11-27 21:46; CLAUDE.md §3). Do: on a shard, owe [`OWED`] takes of texts
  /// the content plane does not hold and as many gives, interleaved, then apply them with every step spent at its
  /// first hold (`apply_some` with its deadline passed) until none is left. Expect every hold applied, a step a hold,
  /// and none moved without being applied (`merge.name_hold.requeued` 0). Red before: each step took the whole list,
  /// applied one and put the rest back, so the count was the sum of what each step left, quadratic in the holds.
  #[test]
  fn each_step_of_the_owed_holds_moves_only_the_holds_it_applies() {
    let (requeued, steps) = crate::test_store::run_on_stored_shard(|| async {
      // A repository, so the shard holds a content store the holds apply to.
      crate::vcs_store::paths::tests::git_made("owed-holds").await;
      crate::vcs_store::tests::on_state(|state| {
        assert!(state.vcs_stores.content().is_some(), "a content store");
        let owed: Vec<NameHold> = (0..OWED)
          .flat_map(|at| {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&(at as u64).to_le_bytes());
            let name = Identity { hash, len: 1 };
            [NameHold::Take(name), NameHold::Give(name)]
          })
          .collect();
        state.greens.owe_name_holds(owed);
        let mut steps = 0usize;
        while !super::apply_some(state, 0) {
          steps += 1;
          assert!(steps <= 4 * OWED, "the owed holds never ended");
        }
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (count(super::NAME_HOLD_REQUEUED), steps + 1)
      })
    });
    assert_eq!(steps, 2 * OWED, "a step a hold");
    assert_eq!(requeued, 0, "holds moved without being applied");
  }

  /// A-920 7c. Do: in a store holding two texts once each, apply a drain that gives the first back and takes it again
  /// (a block freed and another naming the same object), then takes the second and gives it back, a hold a unit
  /// (`apply_from_front` with its deadline passed, from the front of the owed takes and gives), and the same drain whole
  /// (`apply`). Expect: each text's holders the same after either, both still held, and the drain taken in a step a hold.
  #[test]
  fn a_drain_applied_a_hold_a_step_leaves_the_holders_applied_whole_leaves() {
    let texts: [&[u8]; 2] = [b"the first named text", b"the second named text"];
    let drain = |names: &[Identity]| {
      vec![
        NameHold::Give(names[0]),
        NameHold::Take(names[0]),
        NameHold::Take(names[1]),
        NameHold::Give(names[1]),
      ]
    };
    let (mut whole, names) = holding(&texts);
    let unheld_whole = super::apply(Some(&mut whole), drain(&names));
    let (mut stepped, _) = holding(&texts);
    let mut owed = crate::greens::OwedHolds::default();
    for hold in drain(&names) {
      match hold {
        NameHold::Take(name) => owed.takes.push_back(name),
        NameHold::Give(name) => owed.gives.push_back(name),
      }
    }
    let (mut unheld_stepped, mut steps) = (0, 0);
    while !owed.is_empty() {
      unheld_stepped += super::apply_from_front(Some(&mut stepped), &mut owed, 0);
      steps += 1;
    }
    assert_eq!(holders(&stepped, &names), holders(&whole, &names));
    assert_eq!(holders(&whole, &names), [1, 1], "both texts still held");
    assert_eq!((unheld_stepped, unheld_whole), (0, 0), "no take refused");
    assert_eq!(steps, 4, "a hold a step");
  }
}
