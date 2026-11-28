//! A push's [`Held`] over the repository's index (A-657; §4.17.3 "Push" step 2 and "The repository's index"): each
//! log's full texts by node, read from the index's rows (A-588 part 2) and the content store their contents live in,
//! so a push is verified against exactly what the repository holds.
//!
//! **A text.** A changeset's and a manifest's text is its row's one content, read whole (an object longer than a window
//! through its lists, `ContentStore::object_bytes`) and held to the row's length. A file revision's row keeps its bytes
//! and its metadata block apart, so its text is put back together as 7.2 stores it \[C\]: `filelog.py`: the block
//! between its two markers, then the bytes, whose length is the row's less the block's and the markers'.
//!
//! **What is held.** A node is held where its log's node row names a revision whose own row holds that node and whose
//! contents the store holds whole; anything else is not held, so verification refuses a delta against it (7.2's
//! "unknown delta base") rather than read a text the store no longer holds.

use std::borrow::Cow;

use slates_vcs::ContentStore;

use super::verify::{FileNames, Held};
use crate::Node;
use crate::index::{HgIndex, Log};

/// What a repository holds: its index, and the store its rows' contents live in.
#[derive(Clone, Copy)]
pub struct IndexHeld<'a> {
  /// The index.
  index: &'a HgIndex,
  /// The store holding its rows' contents.
  store: &'a ContentStore,
  /// Changesets' and manifests' texts given by node, read in their objects' place: texts let go once landed, read
  /// back from the node's changeset store whole (goal 93, C1 (1)).
  given: &'a [(Node, Vec<u8>)],
}

impl<'a> IndexHeld<'a> {
  /// What `index` holds, its rows' contents in `store`.
  pub fn new(index: &'a HgIndex, store: &'a ContentStore) -> Self {
    IndexHeld {
      index,
      store,
      given: &[],
    }
  }

  /// [`IndexHeld::new`] reading the changesets' and manifests' texts `given` by node in their objects' place: a text let
  /// go once landed, read back from the node's changeset store whole, so no chain is brought back link by link.
  pub fn with_given(
    index: &'a HgIndex,
    store: &'a ContentStore,
    given: &'a [(Node, Vec<u8>)],
  ) -> Self {
    IndexHeld {
      index,
      store,
      given,
    }
  }

  /// The text of `node` in the manifest log or a file log: a manifest's text, or a file revision's block and bytes.
  fn revision_text(&self, log: Log<'_>, node: &Node) -> Option<Vec<u8>> {
    let rev = self.index.rev(self.store, log, node)?;
    let row = self.index.revision(self.store, log, rev)?;
    if row.node != *node {
      return None;
    }
    self
      .index
      .revision_text_over(self.store, log, rev, self.given)
  }
}

impl Held for IndexHeld<'_> {
  fn changeset_text(&self, node: &Node) -> Option<Cow<'_, [u8]>> {
    let rev = self.index.rev(self.store, Log::Changelog, node)?;
    let row = self.index.changeset(self.store, rev)?;
    if row.node != *node {
      return None;
    }
    if let Some((_, text)) = self.given.iter().find(|(given, _)| given == node) {
      return Some(Cow::Borrowed(text.as_slice()));
    }
    self.store.object_bytes(&row.text, row.len).map(Cow::Owned)
  }

  fn manifest_text(&self, node: &Node) -> Option<Cow<'_, [u8]>> {
    self.revision_text(Log::Manifest, node).map(Cow::Owned)
  }

  /// The changelog's row, no text read (goal 93, C1 (1)).
  fn holds_changeset(&self, node: &Node) -> bool {
    self
      .index
      .rev(self.store, Log::Changelog, node)
      .and_then(|rev| self.index.changeset(self.store, rev))
      .is_some_and(|row| row.node == *node)
  }

  /// The manifest log's row, no text read (goal 93, C1 (1)).
  fn holds_manifest(&self, node: &Node) -> bool {
    self
      .index
      .rev(self.store, Log::Manifest, node)
      .and_then(|rev| self.index.revision(self.store, Log::Manifest, rev))
      .is_some_and(|row| row.node == *node)
  }

  fn file_text(&self, path: &[u8], node: &Node) -> Option<Cow<'_, [u8]>> {
    self.revision_text(Log::File(path), node).map(Cow::Owned)
  }

  /// The content store keeps each file revision's bytes as an object of their own, its metadata block apart (the
  /// intake's `bytes_from`; A-767 C1).
  fn stores_bytes(&self) -> bool {
    true
  }

  /// The row's own names (A-767 C1): its block's and its bytes' identities as the intake kept them, no text read.
  fn file_names(&self, path: &[u8], node: &Node) -> Option<FileNames> {
    let log = Log::File(path);
    let rev = self.index.rev(self.store, log, node)?;
    let row = self.index.revision(self.store, log, rev)?;
    (row.node == *node).then_some(FileNames {
      block: row.block,
      bytes: row.bytes,
    })
  }

  /// The row's own length (A-767 C1): its text's, less its metadata block's whole, which the store keeps whether or
  /// not the text's bytes are at hand; no text read. The block the row names is what lies between the text's two
  /// markers (`filerev::split`), so a text with a block, empty or not, spends its length and both markers' on it (an
  /// empty block's four bytes were once counted as bytes: `LengthDiffers { said: 10101, given: 10097 }`, w-interop).
  fn file_bytes_len(&self, path: &[u8], node: &Node) -> Option<u64> {
    let log = Log::File(path);
    let rev = self.index.rev(self.store, log, node)?;
    let row = self.index.revision(self.store, log, rev)?;
    if row.node != *node {
      return None;
    }
    let block = match row.block {
      Some(block) => self.store.len_of(&block)?.checked_add(crate::read::to_u64(
        crate::filerev::MARKER.len().saturating_mul(2),
      ))?,
      None => 0,
    };
    row.len.checked_sub(block)
  }
}

/// A [`Held`] wrapper overlaying a few pre-fetched changeset and manifest texts (e.g. the 1–2
/// endpoints of `tree::begin_work` or the parent of `hg_made`) on top of an underlying `Held`, so
/// callers never need to bring back let-go changelog/manifest delta chains into `ContentStore`
/// (goal 93 C1 (1)).
pub struct OverlayHeld<'a, H: ?Sized> {
  /// The underlying store (e.g. `IndexHeld`).
  inner: &'a H,
  /// Pre-fetched changeset texts, keyed by changeset node.
  changesets: std::collections::BTreeMap<Node, Vec<u8>>,
  /// Pre-fetched manifest texts, keyed by manifest node.
  manifests: std::collections::BTreeMap<Node, Vec<u8>>,
}

impl<'a, H: ?Sized> OverlayHeld<'a, H> {
  /// Wraps `inner` with pre-fetched `changesets` and `manifests`.
  pub fn new(
    inner: &'a H,
    changesets: std::collections::BTreeMap<Node, Vec<u8>>,
    manifests: std::collections::BTreeMap<Node, Vec<u8>>,
  ) -> Self {
    OverlayHeld {
      inner,
      changesets,
      manifests,
    }
  }
}

impl<H: Held + ?Sized> Held for OverlayHeld<'_, H> {
  fn changeset_text(&self, node: &Node) -> Option<Cow<'_, [u8]>> {
    if let Some(text) = self.changesets.get(node) {
      return Some(Cow::Borrowed(text.as_slice()));
    }
    self.inner.changeset_text(node)
  }

  fn manifest_text(&self, node: &Node) -> Option<Cow<'_, [u8]>> {
    if let Some(text) = self.manifests.get(node) {
      return Some(Cow::Borrowed(text.as_slice()));
    }
    self.inner.manifest_text(node)
  }

  fn file_text(&self, path: &[u8], node: &Node) -> Option<Cow<'_, [u8]>> {
    self.inner.file_text(path, node)
  }

  fn file_names(&self, path: &[u8], node: &Node) -> Option<FileNames> {
    self.inner.file_names(path, node)
  }

  fn file_bytes_len(&self, path: &[u8], node: &Node) -> Option<u64> {
    self.inner.file_bytes_len(path, node)
  }

  fn stores_bytes(&self) -> bool {
    self.inner.stores_bytes()
  }
}

/// A file revision the repository holds whose text a reader waits for, asked of the node's changeset store (A-767 C1: a
/// text an import or a push let go): its row, then its whole text within `most` bytes. A push's work asks it between its
/// turns (`crate::push::tree::WorkBuild::ask_waited`), and a home brings a let-go revision back by it (goal 93 item
/// 2b(b)); its owner answers it ([`crate::render::StoreWants`]), then takes the text ([`TextAsk::taken`]).
pub struct TextAsk {
  /// The file's path.
  path: Vec<u8>,
  /// The revision's node.
  node: Node,
  /// What is asked next.
  want: Option<crate::render::Want>,
  /// The most bytes its text may hold.
  most: u64,
  /// Its text, once given.
  text: Option<Vec<u8>>,
}

impl TextAsk {
  /// The ask of the text of the revision `node` of `path`'s file log, within `most` bytes: its row first.
  pub fn new(path: Vec<u8>, node: Node, most: u64) -> Self {
    TextAsk {
      want: Some(crate::render::Want::Rows {
        logs: vec![(path.clone(), vec![node])],
      }),
      path,
      node,
      most,
      text: None,
    }
  }

  /// The path and node asked.
  pub fn asked(&self) -> (&[u8], Node) {
    (&self.path, self.node)
  }

  /// The tests' stand-in for the node's changeset store answering the ask with `text` at once, none where it keeps
  /// none.
  #[cfg(test)]
  pub(crate) fn answered(&mut self, text: Option<Vec<u8>>) {
    self.want = None;
    self.text = text;
  }

  /// The text the store gave, with its path and node; none where the store kept no such revision or gave no text.
  pub fn taken(self) -> Option<(Vec<u8>, Node, Vec<u8>)> {
    let text = self.text?;
    Some((self.path, self.node, text))
  }
}

impl crate::render::StoreWants for TextAsk {
  fn wants(&self) -> Option<&crate::render::Want> {
    self.want.as_ref()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    self.want = rows
      .into_iter()
      .next()
      .and_then(|log| log.into_iter().next())
      .flatten()
      .map(|row| crate::render::Want::Texts {
        texts: vec![row.text],
        most: self.most,
      });
  }

  fn give_chunks(&mut self, _chunks: Vec<Vec<u8>>) {
    self.want = None;
  }

  fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
    self.want = None;
    self.text = texts.into_iter().next();
  }
}

/// The texts of file revisions of several logs asked of the node's changeset store at once (goal 93; main 01a20182's
/// ruling of 2026-11-28 03:47: a line's owed build read 2,384 let-go texts back an ask each, a row's want and a text's,
/// 4,780 asks at about 1.25 ms of waiting each): every revision's row in one want, then their texts in one, within `most`
/// bytes together. Taken, each revision the store kept a row of, with its path and its text, in the order asked.
pub struct FilesAsk {
  /// The revisions asked, each its file's path and its node.
  asked: Vec<(Vec<u8>, Node)>,
  /// What is asked next.
  want: Option<crate::render::Want>,
  /// The most bytes the texts may hold together.
  most: u64,
  /// Where in [`FilesAsk::asked`] each revision whose row the store gave stands, in order: what the texts are given for.
  found: Vec<usize>,
  /// The texts, once given.
  texts: Option<Vec<Vec<u8>>>,
}

impl FilesAsk {
  /// The ask of the texts of `asked`, each a file's path and a revision's node, within `most` bytes together: their rows
  /// first, each under its file's path.
  pub fn new(asked: Vec<(Vec<u8>, Node)>, most: u64) -> Self {
    let logs = asked
      .iter()
      .map(|(path, node)| (path.clone(), vec![*node]))
      .collect();
    FilesAsk {
      want: Some(crate::render::Want::Rows { logs }),
      asked,
      most,
      found: Vec::new(),
      texts: None,
    }
  }

  /// The revisions asked, each its path and node.
  pub fn asked(&self) -> &[(Vec<u8>, Node)] {
    &self.asked
  }

  /// The texts the store gave, each with its path and node, in the order asked; none where it gave no text of any.
  pub fn taken(self) -> Vec<(Vec<u8>, Node, Vec<u8>)> {
    let Some(texts) = self.texts else {
      return Vec::new();
    };
    self
      .found
      .into_iter()
      .zip(texts)
      .filter_map(|(at, text)| {
        let (path, node) = self.asked.get(at)?.clone();
        Some((path, node, text))
      })
      .collect()
  }
}

impl crate::render::StoreWants for FilesAsk {
  fn wants(&self) -> Option<&crate::render::Want> {
    self.want.as_ref()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    let mut texts = Vec::new();
    for (at, log) in rows.into_iter().enumerate() {
      if let Some(row) = log.into_iter().next().flatten() {
        self.found.push(at);
        texts.push(row.text);
      }
    }
    self.want = (!texts.is_empty()).then_some(crate::render::Want::Texts {
      texts,
      most: self.most,
    });
  }

  fn give_chunks(&mut self, _chunks: Vec<Vec<u8>>) {
    self.want = None;
  }

  fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
    self.want = None;
    self.texts = Some(texts);
  }

  fn texts_past(&mut self) {
    self.want = None;
    self.texts = None;
  }
}

/// The texts of revisions of one log asked of the node's changeset store at once, by node (goal 93, C1 (1); main's ruling
/// of 2026-11-24 03:17: a replay reads the changesets' texts let go once landed, as many as a unit's room holds in one
/// want): their rows under the log's path, then their texts within `most` bytes. Taken, each node with its text, in
/// the order asked; none where the store kept a row of none of them or gave fewer texts.
pub struct TextsAsk {
  /// The log's path in the store.
  path: Vec<u8>,
  /// The revisions asked, by node.
  nodes: Vec<Node>,
  /// What is asked next.
  want: Option<crate::render::Want>,
  /// The most bytes the texts may hold together.
  most: u64,
  /// The texts, once given.
  texts: Option<Vec<Vec<u8>>>,
}

impl TextsAsk {
  /// The ask of the texts of `nodes` kept under `path`, within `most` bytes: their rows first.
  pub fn new(path: Vec<u8>, nodes: Vec<Node>, most: u64) -> Self {
    TextsAsk {
      want: Some(crate::render::Want::Rows {
        logs: vec![(path.clone(), nodes.clone())],
      }),
      path,
      nodes,
      most,
      texts: None,
    }
  }

  /// The log's path asked under.
  pub fn path(&self) -> &[u8] {
    &self.path
  }

  /// The nodes asked.
  pub fn nodes(&self) -> &[Node] {
    &self.nodes
  }

  /// The tests' stand-in for the node's changeset store answering the ask at once with `texts`, in the order asked.
  #[cfg(test)]
  pub(crate) fn answered(&mut self, texts: Option<Vec<Vec<u8>>>) {
    self.want = None;
    self.texts = texts;
  }

  /// Each node asked with its text, in the order asked; none where the store gave fewer.
  pub fn taken(self) -> Option<Vec<(Node, Vec<u8>)>> {
    let texts = self.texts?;
    (texts.len() == self.nodes.len()).then(|| self.nodes.into_iter().zip(texts).collect())
  }
}

impl crate::render::StoreWants for TextsAsk {
  fn wants(&self) -> Option<&crate::render::Want> {
    self.want.as_ref()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    let identities: Option<Vec<[u8; 32]>> = rows
      .into_iter()
      .next()
      .filter(|log| log.len() == self.nodes.len())
      .and_then(|log| log.into_iter().map(|row| row.map(|row| row.text)).collect());
    self.want = identities.map(|texts| crate::render::Want::Texts {
      texts,
      most: self.most,
    });
  }

  fn give_chunks(&mut self, _chunks: Vec<Vec<u8>>) {
    self.want = None;
  }

  fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
    self.want = None;
    self.texts = Some(texts);
  }

  fn texts_past(&mut self) {
    self.want = None;
  }
}

/// The length of the text of the revision `node` of `path`'s file log that `index` holds, and whether `store` holds its
/// metadata block and its bytes whole ([`ContentStore::holds_whole`]): what a home reads before it brings a let-go
/// revision back (goal 93 item 2b(b)). None where the index holds no such revision.
pub fn file_text_held(
  (index, store): (&HgIndex, &ContentStore),
  (path, node): (&[u8], &Node),
) -> Option<(u64, bool)> {
  let log = Log::File(path);
  let row = index
    .rev(store, log, node)
    .and_then(|rev| index.revision(store, log, rev))
    .filter(|row| row.node == *node)?;
  let whole =
    store.holds_whole(&row.bytes) && row.block.is_none_or(|block| store.holds_whole(&block));
  Some((row.len, whole))
}

/// What a reader of the changelog's or the manifest log's revision `node` needs to bring it back once its windows were
/// let go (goal 93, C1 (1): these logs' texts off the content store, read through the node's changeset store): its
/// text's length, whether `store` holds the object its row names whole, and for a manifest kept as a delta the node of
/// the revision the delta is against, whose text the delta is made from ([`bring_back_log`]). None where the index holds
/// no such revision, or `log` is a file log ([`file_text_held`]).
pub fn log_text_held(
  (index, store): (&HgIndex, &ContentStore),
  log: Log<'_>,
  node: &Node,
) -> Option<LogTextHeld> {
  let rev = index.rev(store, log, node)?;
  match log {
    Log::Changelog => {
      let row = index
        .changeset(store, rev)
        .filter(|row| row.node == *node)?;
      Some(LogTextHeld {
        len: row.len,
        whole: store.holds_whole(&row.text),
        against: None,
      })
    }
    Log::Manifest => {
      let row = index
        .revision(store, log, rev)
        .filter(|row| row.node == *node)?;
      let against = if row.base == crate::index::NONE {
        None
      } else {
        Some(index.revision(store, log, row.base)?.node)
      };
      Some(LogTextHeld {
        len: row.len,
        whole: store.holds_whole(&row.bytes),
        against,
      })
    }
    Log::File(_) => None,
  }
}

/// The revision whose text a read of the changelog's or the manifest log's revision `rev` needs from the node's
/// changeset store (goal 93, C1 (1): those logs' texts let go once landed): the first of its chain, from `rev` down, whose
/// object `store` does not hold whole, by node with its text's length; none where every object it reads is held. With
/// that one's text given, [`HgIndex::revision_text_over`] rebuilds `rev`'s from it.
pub fn text_wanted(
  (index, store): (&HgIndex, &ContentStore),
  log: Log<'_>,
  rev: u32,
) -> Option<(Node, u64)> {
  if log == Log::Changelog {
    let row = index.changeset(store, rev)?;
    return (!store.holds_whole(&row.text)).then_some((row.node, row.len));
  }
  let mut at = rev;
  let mut row = index.revision(store, log, at)?;
  loop {
    if !store.holds_whole(&row.bytes) {
      return Some((row.node, row.len));
    }
    // Each base is before its revision, so the walk takes at most `rev` steps.
    if row.base == crate::index::NONE || row.base >= at {
      return None;
    }
    at = row.base;
    row = index.revision(store, log, at)?;
  }
}

/// The length of the text of the changelog's or the manifest log's revision `node` that `index` holds, and whether its
/// text is at hand: the object its row names held whole, and for a manifest kept as a delta every object of its chain
/// (A-729), so [`HgIndex::revision_text`] would read it (goal 93, C1 (1): what the push's intake checks before a step
/// that reads it). None where the index holds no such revision, or `log` is a file log.
pub fn log_text_at_hand(
  (index, store): (&HgIndex, &ContentStore),
  log: Log<'_>,
  node: &Node,
) -> Option<(u64, bool)> {
  let held = log_text_held((index, store), log, node)?;
  if log == Log::Changelog || !held.whole {
    return Some((held.len, held.whole));
  }
  let mut at = index.rev(store, log, node)?;
  let mut row = index.revision(store, log, at)?;
  // Each base is before its revision, so the walk takes at most `at` steps.
  while row.base != crate::index::NONE && row.base < at {
    at = row.base;
    row = index.revision(store, log, at)?;
    if !store.holds_whole(&row.bytes) {
      return Some((held.len, false));
    }
  }
  Some((held.len, true))
}

/// A changelog's or a manifest log's revision as [`log_text_held`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogTextHeld {
  /// Its text's length.
  pub len: u64,
  /// Whether the store holds the object its row names whole.
  pub whole: bool,
  /// For a manifest kept as a delta, the node of the revision it is a delta against.
  pub against: Option<Node>,
}

/// Brings back into `store` the changelog's or the manifest log's revision `node` that `index` holds, from `text`, its
/// whole text as its reader read it from the node's changeset store (goal 93, C1 (1)): a changeset's text, or a
/// manifest's whole text, by the identity its row names; a manifest kept as a delta made again from `against`, the text
/// of the revision it is against ([`LogTextHeld::against`]), as the index made it (`kept_as`: line deltas,
/// deterministic), and put back only where it is the very delta the row names.
///
/// # Errors
/// `NotHeld` where the index holds no such revision, `log` is a file log, a delta's `against` text is missing, or the
/// text (or the delta made from it) is not the row's own; the store's refusal (its budget) as a put's.
pub fn bring_back_log(
  (index, store): (&HgIndex, &mut ContentStore),
  log: Log<'_>,
  node: &Node,
  (text, against): (&[u8], Option<&[u8]>),
) -> Result<(), slates_vcs::ContentRefused> {
  let rev = index
    .rev(store, log, node)
    .ok_or(slates_vcs::ContentRefused::NotHeld)?;
  match log {
    Log::Changelog => {
      let row = index
        .changeset(store, rev)
        .filter(|row| row.node == *node)
        .ok_or(slates_vcs::ContentRefused::NotHeld)?;
      let identity = row.text;
      store.bring_back_object(&identity, text).map(drop)
    }
    Log::Manifest => {
      let row = index
        .revision(store, log, rev)
        .filter(|row| row.node == *node)
        .ok_or(slates_vcs::ContentRefused::NotHeld)?;
      if row.base == crate::index::NONE {
        return store.bring_back_object(&row.bytes, text).map(drop);
      }
      let against = against.ok_or(slates_vcs::ContentRefused::NotHeld)?;
      let mut delta = Vec::new();
      crate::delta::encode_lines(against, text, &mut delta)
        .map_err(|_| slates_vcs::ContentRefused::NotHeld)?;
      store.bring_back_object(&row.bytes, &delta).map(drop)
    }
    Log::File(_) => Err(slates_vcs::ContentRefused::NotHeld),
  }
}

/// Brings back into `store` the text of the revision `node` of `path`'s file log that `index` holds, from `text`, the
/// whole text its reader read from the node's changeset store (A-767 C1: a push's work reading a text an import let go):
/// its metadata block and its bytes, each by the identity its row names, each window let go brought back.
///
/// # Errors
/// `NotHeld` where the index holds no such revision or the text is not its own; the store's refusal (its budget) as a
/// put's.
pub fn bring_back_file(
  (index, store): (&HgIndex, &mut ContentStore),
  (path, node): (&[u8], &Node),
  text: &[u8],
) -> Result<(), slates_vcs::ContentRefused> {
  let log = Log::File(path);
  let row = index
    .rev(store, log, node)
    .and_then(|rev| index.revision(store, log, rev))
    .filter(|row| row.node == *node)
    .ok_or(slates_vcs::ContentRefused::NotHeld)?;
  let split = crate::filerev::split(text).map_err(|_| slates_vcs::ContentRefused::NotHeld)?;
  store.bring_back_object(&row.bytes, split.bytes)?;
  if let (Some(block), Some(metadata)) = (row.block, split.metadata) {
    store.bring_back_object(&block, metadata)?;
  }
  Ok(())
}
