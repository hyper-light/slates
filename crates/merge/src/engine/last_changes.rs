//! Each key's last change in the maps the verdict reads it from (`path_versions` and the attribute map `xattr_changed`),
//! written by a commit only through its stage (A-752 part 3c U4; main 01a20182's ruling of 2026-11-28 02:22).
//!
//! **The rule.** A commit never reads these maps: every read is the verdict's, the stack's or a checkpoint's, outside
//! it. So a commit writes them aside ([`Aside`], insert and no read: a commit reading its own pending last changes
//! does not compile), and its publish moves them in ([`Aside::publish_into`]), the stage's turns unseen by every reader,
//! and a refusal drops them. Every commit writes them so, whole or a unit at a time, a replay's apply too: no other
//! write reaches a published map but a checkpoint's restore ([`Published::restore`]). A commit-path read of a
//! published map (its `get`) would read the value before the commit: it is not made, and a change that wants one
//! must first make that read the stage's.

use std::collections::BTreeMap;

/// A last-change map as its readers read it: each key's version, written only by a publish or a checkpoint's restore.
#[derive(Debug, Default)]
pub(super) struct Published<K: Ord> {
  map: BTreeMap<K, u64>,
}

impl<K: Ord> Published<K> {
  /// `key`'s last change, if it has one.
  pub(super) fn get<Q>(&self, key: &Q) -> Option<&u64>
  where
    K: std::borrow::Borrow<Q>,
    Q: Ord + ?Sized,
  {
    self.map.get(key)
  }

  /// Sets `key`'s last change from a checkpoint being restored: no commit's write.
  pub(super) fn restore(&mut self, key: K, version: u64) {
    self.map.insert(key, version);
  }

  /// Moves a published commit's last changes in, each over the key's earlier one.
  fn publish(&mut self, aside: BTreeMap<K, u64>) {
    for (key, version) in aside {
      self.map.insert(key, version);
    }
  }
}

/// A commit's last changes, written aside until its publish ([`Aside::publish_into`]): inserts and no read (module
/// docs). Bounded by the keys the commit changes.
#[derive(Debug, Default)]
pub(super) struct Aside {
  paths: BTreeMap<String, super::PathVersions>,
  xattrs: BTreeMap<(String, String), u64>,
}

impl Aside {
  /// `path`'s content changed at `version`.
  pub(super) fn content(&mut self, path: String, version: u64) {
    self
      .paths
      .entry(path)
      .or_default()
      .set_last_changed(version);
  }

  /// `path`'s file removed at `version`.
  pub(super) fn removed(&mut self, path: String, version: u64) {
    self
      .paths
      .entry(path)
      .or_default()
      .set_file_removed(version);
  }

  /// `path`'s mode changed at `version`.
  pub(super) fn mode(&mut self, path: String, version: u64) {
    self
      .paths
      .entry(path)
      .or_default()
      .set_mode_changed(version);
  }

  /// `path`'s symbolic link changed at `version`.
  pub(super) fn symlink(&mut self, path: String, version: u64) {
    self
      .paths
      .entry(path)
      .or_default()
      .set_symlink_changed(version);
  }

  /// `path`'s hard link changed at `version`.
  pub(super) fn hardlink(&mut self, path: String, version: u64) {
    self
      .paths
      .entry(path)
      .or_default()
      .set_hardlink_changed(version);
  }

  /// `key`'s attribute changed at `version`.
  pub(super) fn xattr(&mut self, key: (String, String), version: u64) {
    self.xattrs.insert(key, version);
  }

  /// `path`'s IPC node changed at `version`.
  pub(super) fn special(&mut self, path: String, version: u64) {
    self
      .paths
      .entry(path)
      .or_default()
      .set_special_changed(version);
  }

  /// Moves every last change written aside into `paths` and `xattrs`: a commit's publish.
  pub(super) fn publish_into(
    self,
    paths: &mut BTreeMap<String, super::PathVersions>,
    xattrs: &mut Published<(String, String)>,
  ) {
    for (path, pv) in self.paths {
      paths.entry(path).or_default().merge_from(pv);
    }
    xattrs.publish(self.xattrs);
  }
}

/// A commit's identity marks, written aside until its publish (A-752 part 3c U5; main 01a20182's rulings of
/// 2026-11-28 02:46 and 02:47): the keys it changed, those whose entry it took out of the sum at their first change,
/// and the entries it took. A reader's fold folds published keys alone, so it never reads the stage's changes into the
/// sum. Inserts and no read; bounded by the keys the commit changes.
#[derive(Default)]
pub(super) struct IdentityAside {
  dirty: std::collections::BTreeSet<super::IdentityKey>,
  out: std::collections::BTreeSet<super::IdentityKey>,
  taken: Vec<crate::identity::Entry>,
}

impl core::fmt::Debug for IdentityAside {
  fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    formatter
      .debug_struct("IdentityAside")
      .field("dirty", &self.dirty)
      .field("out", &self.out)
      .field("taken", &self.taken.len())
      .finish()
  }
}

impl IdentityAside {
  /// `key` changed by the commit: whether it is the commit's first change of it.
  pub(super) fn dirty(&mut self, key: super::IdentityKey) -> bool {
    self.dirty.insert(key)
  }

  /// `key`'s entry, `entry`, taken out of the sum at its first change (`Green::mark_dirty`).
  pub(super) fn taken(&mut self, key: super::IdentityKey, entry: crate::identity::Entry) {
    self.out.insert(key);
    self.taken.push(entry);
  }

  /// Moves the marks in at the commit's publish: each key dirty and out, each entry taken out of `identity`.
  pub(super) fn publish_into(
    self,
    (dirty, out, identity): (
      &mut std::collections::BTreeSet<super::IdentityKey>,
      &mut std::collections::BTreeSet<super::IdentityKey>,
      &mut crate::identity::SetHash,
    ),
  ) {
    for entry in &self.taken {
      identity.remove(entry);
    }
    out.extend(self.out);
    dirty.extend(self.dirty);
  }
}
