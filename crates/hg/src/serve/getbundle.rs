//! A `getbundle`'s answer (A-619 part 2; §4.17.3 "Pull and clone" items 2 to 4): the bundle2 stream 7.2's
//! `exchange.getbundlechunks` writes for a client's arguments, assembled through this crate's codecs over a [`Store`],
//! the served view with the revisions it names.
//!
//! **The parts**, in 7.2's order (`getbundle2partsorder`), each only where asked: `STREAM2` (a stream clone, `stream=1`:
//! the repository's revlogs as their `[s]` store files, [`crate::render::Streaming`] framed as 7.2's `generatev2`
//! frames them, followed by a non-publishing repository's `phaseroots` and synthesized `.hg/cache/` `[c]` cache files
//! — `branch2-base`, optional `branch2-served`, `rbc-names-v2`, `rbc-revs-v2` via [`crate::stream_cache::StreamCaches`]
//! — with `filecount`, `bytecount` and `requirements` as mandatory parameters and engine-aware within-call coalescing
//! and slicing bounded by both `StepCopy` and [`crate::compression::max_plain_within_room`]; no changegroup beside it,
//! as 7.2's client asks `cg=0` with it), `CHANGEGROUP` (the highest version
//! the client's bundle2 capabilities list among `02` and `03`, its `version` mandatory and `nbchanges` advisory; none
//! when nothing is missing, or when the client named no bundle2 capability at all), `BOOKMARKS` (`listbinbookmarks`;
//! none when there are none), a `LISTKEYS` part for each namespace asked, `OBSMARKERS` (the markers relevant to the
//! heads' ancestors, in the newest format both sides read; none when there are none) and `PHASE-HEADS`. A part the
//! client asked for and cannot read (bookmarks, phases or markers absent from its capabilities, no common changegroup
//! version) is refused, as 7.2 aborts; the version is chosen before anything is found missing, as 7.2 chooses it. A
//! client lists its bundle2 capabilities in `bundle2=` bundle capabilities, every one read and a later one's
//! capability replacing an earlier one's (`b2caps.update`); one that names no bundle capability starting `HG2` asks
//! for a bundle1 (`bundle2requested`), and one that lists no changegroup version (3.1 and 3.2 sent the capability
//! empty) for version 01: neither is served here. `HGTAGSFNODES`, advisory, is never sent: 7.2 sends only what its tag
//! cache already holds, and a client computes what it lacks. An unknown head is refused before any part, where 7.2
//! fails inside the first part that reads it.
//!
//! **The changegroup** (7.2's `cgpacker` on a served view, the path that reads the manifests): the missing changesets
//! oldest first; every manifest they name, once, linked to the first missing changeset that names it, none left out
//! (`_prunemanifests` keeps every one outside an ellipsis clone), in the manifest log's order; then for each path a
//! missing changeset lists, by path, the file revisions the manifests of the missing changesets that list it name
//! there, each linked to the first of them, those whose own file-log link the client holds left out
//! (`generatefiles`), in the file log's order. 7.2 finds those file revisions by reading each manifest's delta against
//! a parent (`read_delta_parents(exact=False)`, the whole manifest where its revlog stored the delta against another
//! revision), which yields the same revisions linked the same way, and besides them, now and then, one the client
//! already holds through a changeset other than the one its file log links it to, which 7.2 sends again and this
//! module does not: the client keeps one copy either way. Across changesets, manifests and files uniformly, every
//! revision whose stored delta base was already sent earlier in this changegroup (or is held common on the client)
//! travels as its stored delta directly (versions 02 and 03 name each delta's base by node; 01 is never served), and
//! falls back to full text against the null base (`mdiff.trivialdiffheader`) only when its stored base is absent.
//!
//! **Made a slice at a time** (A-745; §4.17.1 "A fetch's answer"). [`Answering`] writes the answer in steps, each given
//! the served view and a room of its own: the stream's head, then the changegroup coalesced up to the derived
//! `StepCopy` byte budget ([`Walk`]), then the parts after it. A clone of every head (the client holding nothing, over
//! a view that serves every changeset: the large case) is walked by its links, 7.2's own fast path (`fastpathlinkrev`):
//! contiguous range scans over the changelog, manifest log and file logs ([`Store::changelog_batch_from`],
//! [`Store::manifest_batch_from`], [`Store::file_batch_from`]), so every revision is visited once in log order with
//! O(1) parent and link resolution and no per-revision point lookups. Any other fetch (a pull, whose client holds the
//! history before it; a pull of some heads; a view that hides changesets) takes the slow path below, bounded by what it
//! sends. 7.2 walks a pull of every head by its links too, visiting every row to send a few: a one-changeset pull of
//! Mercurial's history took 4.2 s here that way (goal 93 perf), so slates takes the slow path, which may resend a
//! manifest the client holds (an empty changeset's, reused), which its `addgroup` drops.
//!
//! **Changesets and manifests let go** (main's ruling of 2026-11-25, extended uniformly to changesets and all earlier
//! sent bases): any changeset or manifest the content store no longer holds is read as the changeset store keeps it, a
//! batch of rows and of stored deltas or wholes ahead of its steps, just as file revisions are: sent as its stored
//! delta whenever its base text was already sent earlier in this changegroup (or held common on the client), as its
//! stored whole against the null base when stored whole, and rebuilt whole through [`LogTexts`] only when its stored
//! base is absent. Counted per revision ([`ChangesetPaths`], [`ManifestPaths`]).
//!
//! **Texts lent** (A-680). The store lends each text in place where it holds it in one piece and copies it otherwise,
//! the copy charged to the request's admission before it is made ([`Store`]). Each missing changeset's text is lent
//! once and kept in its entry, whose list of paths the files are read from; each manifest is lent once, checked whole,
//! and each path a changeset lists is found in its text by halving ([`manifest::find`]), so no manifest is read again
//! for a path.
//!
//! **A pull's files from its manifests' deltas** (A-997). A pull sends a few changesets, and a manifest is the whole
//! tree's length (182 KB for Mercurial's own, rebuilt from its chain, beside a few hundred bytes of delta). So where a
//! manifest's log keeps it as a delta against a parent changeset's manifest, the nodes of the files its changeset lists
//! are read from the lines the delta wrote ([`Names::Delta`]), and no manifest is rebuilt. 7.2 reads a manifest's delta
//! the same way (`manifest.readdelta`) and trusts it to rewrite whole lines, which `mpatch` does not ask of it and a
//! client may not have done: what a hunk that begins inside a line writes can read as a file the manifest does not name.
//! Nothing in a delta shows that, so only the one its log's row keeps is read, which a push holds to whole lines as it
//! takes it (`crate::push::manifest_row`): from the row where it is at hand (a pull after a push, whose newest manifests
//! still are), or once let go from the changeset store, whose copy is the delta the client sent, and only where that is
//! the row's own byte for byte ([`DeltaKept`]). A path listed and not written was removed, or left as the parent has it:
//! the delta does not say which. Then, for a delta on any other manifest, and for one too long to spare anything, the
//! whole text is read as before, so the revisions sent are the same either way and no read needs more room than it did.
//!
//! **Relevant markers** (`obsstore.relevantmarkers`): those naming one of the nodes as a successor, prunes naming one
//! as predecessor or parent, and then, again and again, those of each found marker's predecessor; sorted as
//! `obsutil.sortedmarkers` sorts 7.2's marker tuples: by predecessor, successors, flags, metadata, date and parents,
//! a marker without parent data ordered as one with none. 7.2 lifts a format 0 marker's date and parents out of its
//! metadata before it sorts; a format 0 marker held here sorts by its metadata as held (7.2 writes format 1).

#[cfg(test)]
use super::RevSet;
use super::pull::{self, Held, Outgoing};
use super::{Refusal, Repository, Rev, node_of, parents_of};
use crate::bundle2::{Bundle2, Event, Param, Part};
use crate::capabilities::{self, Bundle2Capabilities};
use crate::changegroup::{self, Revision, Version};
use crate::marker_tuple::Tuple;
use crate::obsmarkers::{self, Format};
use crate::out::{Measure, Out};
use crate::read::to_u64;
use crate::{
  Admission, NODE_LEN, NULL_NODE, Node, PastAdmission, bookmarks, changeset, delta, manifest,
  phases, pushkey, quote,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The served view with what its changesets name: their texts, and the manifest and file logs' revisions (A-619 part
/// 2). A text is lent (A-680): in place where the store holds it in one piece, else copied, the copy's bytes charged to
/// the request's room before it is made, so nothing a store copies is held past the request's admission.
pub trait Store: Repository {
  /// Derived: the most rows one step of a fetch asks of the changeset store at once, one revision's at least: a content
  /// window's worth of their stored form for the indexed view ([`crate::render::rows_a_step`]), the store's own unit of a
  /// step, so no step decides or holds more however long the history (goal 93: a clone's file section asked the whole
  /// history's rows in one batch and decided them in one 2 s step, CI 45117277400).
  fn rows_a_step(&self) -> u64;

  /// Derived: the most bytes of texts one want of a fetch asks the changeset store to make and copy at once, one text at
  /// least: the step's copy budget (the daemon's `copy_slice_bytes`, the machine's measured memcpy rate over the copy
  /// share of its step quantum), so the store's owner copies no more for one request, a text past it in slices, and the
  /// walk holds no more texts a batch however long the history (goal 93, main's ruling of 2026-11-25: a batch sized by
  /// the fetch's room held gigabytes of hg's 57k clone's texts at once).
  fn text_bytes_a_step(&self) -> u64;

  /// What a stream's step over the store may move (`render::StepCopy`; main 01a20182's rulings of 2026-11-27 22:13 and
  /// 23:39): its bytes, the machine's cache line a read is charged in, the shard's learned cost of a gathered row, and
  /// the shard's clock its gathering is timed by.
  fn step_copy(&self) -> crate::render::StepCopy;

  /// A changeset's text; `None` past the view, or where the store does not hold it whole.
  fn changeset_text(
    &self,
    rev: Rev,
    room: &mut Admission,
  ) -> Result<Option<Cow<'_, [u8]>>, PastAdmission>;

  /// The manifest revision of `node`; `None` where the store does not hold it whole.
  fn manifest(
    &self,
    node: &Node,
    room: &mut Admission,
  ) -> Result<Option<Logged<'_>>, PastAdmission>;

  /// The file revision at `path` whose node is `node` as its log's row holds it, with no text read ([`FileEntry`];
  /// A-767 C1: a fetch sends each file revision as the changeset store keeps it, so the served view reads no file's
  /// whole text); none where the log lacks it.
  fn file_entry(&self, path: &[u8], node: &Node) -> Option<FileEntry>;

  /// What a whole answer, which cannot wait between its steps, reads of the changeset store where its walk asks it
  /// ([`crate::render::Want`]), at once; none where the store answers only between steps, as the daemon's does (its
  /// changeset store is its owner's thread's): its edges stream such answers and ask it between turns. None by default.
  fn stored_now(&self, _want: &crate::render::Want) -> Option<Given> {
    None
  }

  /// The manifest log's revision at `position` (A-745: a fetch walks the log in its order): its node, and the served
  /// revision of the changeset the log links it to; `None` past the log's end.
  fn manifest_linked(&self, position: u64) -> Option<Linked>;

  /// The first file revision at or after `from` (a path and a position in its log) in the file logs' order, by path
  /// and then position (A-745): its path, its position, its node and its link; `None` past the last file log.
  fn file_linked_from(&self, from: (&[u8], u64)) -> Option<(Vec<u8>, u64, Linked)>;

  /// The manifest log's revision at `position` as the store keeps it where that is a delta (A-729): its delta's base's
  /// position, its parents' nodes, its flags and the delta, in Mercurial's form; `None` for a revision kept whole, or
  /// by a store that keeps none. Emitted directly whenever its base was already sent earlier in this answer or is held
  /// common by the client, so the server rebuilds no text and the client diffs none. Lent as a text is, a copy charged
  /// to `room`.
  fn manifest_delta(
    &self,
    _position: u64,
    _room: &mut Admission,
  ) -> Result<Option<StoredDelta<'_>>, PastAdmission> {
    Ok(None)
  }

  /// How the manifest log keeps its revision at `position` where that is a delta ([`Store::manifest_delta`]), nothing of
  /// it lent ([`DeltaKept`]). None for a revision kept whole, and by default.
  fn manifest_delta_kept(&self, _position: u64) -> Option<DeltaKept> {
    None
  }

  /// Whether the manifest log holds `node` (A-745: a changeset sent is held to name a manifest the log holds).
  fn holds_manifest(&self, node: &Node) -> bool;

  /// The length of the text of `log`'s revision `node` where the log holds its row, its text at hand or not (goal 93,
  /// C1 (1): the changelog's and the manifests' texts let go once landed): what a fetch asks the changeset store for
  /// ([`LogTexts`]) where [`Store::changeset_text`] or [`Store::manifest`] finds no text. None where the log holds no
  /// such row, and by default.
  fn log_text_len(&self, _log: WholeLog, _node: &Node) -> Option<u64> {
    None
  }

  /// The manifest revision of `node` as its log's row holds it, with no text read ([`FileEntry`]: its position, its
  /// parents, its link and its flags): what a manifest whose text the changeset store gave back is sent with. None where
  /// the log lacks it, and by default.
  fn manifest_entry(&self, _node: &Node) -> Option<FileEntry> {
    None
  }

  /// Whether the view serves every changeset its changelog holds (A-745): then every link names a served changeset,
  /// and a fetch that leaves none neither sent nor held is walked by its links.
  fn serves_every_changeset(&self) -> bool;

  /// Whether a stream clone is served (stream clones part 2): a view over a repository's index that holds no secret
  /// changeset, as 7.2's `allowservergeneration` refuses a store with one. None by default.
  fn streams(&self) -> bool {
    false
  }

  /// The index and content store a stream clone's revlogs are rendered from as they are sent
  /// ([`crate::render::Streaming`], A-745); `None` where none is served ([`Store::streams`]).
  fn revlogs(&self) -> Option<(&crate::index::HgIndex, &slates_vcs::ContentStore)> {
    None
  }

  /// Resolves manifest `positions` directly from 29-byte (chunk) or 33-byte (raw) `HgIndex`
  /// `b'S'` rows into
  /// `(StoredPlace, base_rev)` pairs when every requested position carries a locator (LR-1),
  /// allowing [`Walk`] to skip `Want::Rows` on `hg_clone_u`. `None` by default.
  fn manifest_sized_locators(
    &self,
    _positions: &[u64],
  ) -> Option<Vec<(crate::render::StoredPlace, u32)>> {
    None
  }

  /// The manifest node and revision flags of served changeset `rev` when known directly from the
  /// index (`ChangesetRow`); `None` by default.
  fn changeset_meta(&self, _rev: Rev) -> Option<(Node, u16)> {
    None
  }

  /// Appends up to `limit` served changelog entries starting at served revision `from`, in
  /// ascending revision order, avoiding per-revision point lookups when backed by a contiguous
  /// index (`HgIndex::numbers_from`). Default walks `Repository::node` and `Repository::parents`.
  fn changelog_batch_from(
    &self,
    from: Rev,
    limit: usize,
    out: &mut Vec<ChangelogEntry>,
  ) -> Result<(), Refusal> {
    let total = self.count();
    let mut rev = from;
    while out.len() < limit && rev < total {
      let Some(node) = self.node(rev) else {
        break;
      };
      out.push(ChangelogEntry {
        rev,
        node,
        parents: self.parents(rev),
        flags: 0,
        manifest: None,
      });
      rev = rev.saturating_add(1);
    }
    Ok(())
  }

  /// Appends up to `limit` manifest log entries starting at `from`, in ascending position order,
  /// avoiding per-revision point lookups when backed by a contiguous index (`HgIndex::numbers_from`).
  /// Default walks [`Store::manifest_linked`].
  fn manifest_batch_from(
    &self,
    from: u64,
    limit: usize,
    out: &mut Vec<LogRowEntry>,
  ) -> Result<(), Refusal> {
    let mut position = from;
    while out.len() < limit {
      let Some(linked) = self.manifest_linked(position) else {
        break;
      };
      out.push(LogRowEntry {
        position,
        node: linked.node,
        meta: RowMeta::Deferred,
        link: linked.link,
      });
      position = position.saturating_add(1);
    }
    Ok(())
  }

  /// Appends up to `limit` file log entries starting at `from` (`(path, position)`), grouped by
  /// path in file-log order, avoiding per-revision index searches when backed by a contiguous
  /// index (`HgIndex::numbers_onward`). Returns the total rows scanned (which may be less than
  /// `limit` at EOF). Default walks [`Store::file_linked_from`].
  fn file_batch_from(
    &self,
    from: (&[u8], u64),
    limit: usize,
    out: &mut Vec<(Vec<u8>, Vec<LogRowEntry>)>,
  ) -> Result<usize, Refusal> {
    let mut at = (from.0.to_vec(), from.1);
    let mut scanned = 0_usize;
    while scanned < limit {
      let Some((found, position, linked)) = self.file_linked_from((&at.0, at.1)) else {
        break;
      };
      let entry = LogRowEntry {
        position,
        node: linked.node,
        meta: RowMeta::Deferred,
        link: linked.link,
      };
      push_file_row(out, &found, entry);
      scanned = scanned.saturating_add(1);
      at = (found, position.saturating_add(1));
    }
    Ok(scanned)
  }
}

/// Appends `entry` under `path` in `groups`, reusing the trailing group when the path matches.
pub(crate) fn push_file_row(
  groups: &mut Vec<(Vec<u8>, Vec<LogRowEntry>)>,
  path: &[u8],
  entry: LogRowEntry,
) {
  match groups.last_mut() {
    Some((last, entries)) if last.as_slice() == path => entries.push(entry),
    _ => groups.push((path.to_vec(), vec![entry])),
  }
}

/// One changelog row scanned sequentially from the served view ([`Store::changelog_batch_from`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangelogEntry {
  /// Served revision number.
  pub rev: Rev,
  /// Changeset node.
  pub node: Node,
  /// Parent served revision numbers (`None` for a null parent).
  pub parents: [Option<Rev>; 2],
  /// Revision flags (changegroup 03+; 0 in 02).
  pub flags: u16,
  /// Manifest node when carried directly by the index row, else resolved from text or delta.
  pub manifest: Option<Node>,
}

/// Parent references and revision flags attached to a scanned manifest or file log row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowMeta {
  /// Scanned directly from an ordered index: parent positions in the same log (`None` for null)
  /// and revision flags, requiring no per-revision `Index::get`.
  Indexed {
    /// Parent positions in the same log.
    parents: [Option<u64>; 2],
    /// Revision flags.
    flags: u16,
  },
  /// Deferred to `Store::manifest_entry` / `Store::file_entry` at emission time.
  Deferred,
}

/// One manifest or file revision row scanned sequentially from its log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogRowEntry {
  /// Position in its log.
  pub position: u64,
  /// Revision node.
  pub node: Node,
  /// Parent positions and flags when scanned from an ordered index, else deferred.
  pub meta: RowMeta,
  /// Served revision of the changeset this revision links to, or `None` if unserved.
  pub link: Option<Rev>,
}

/// A file revision as its log's row holds it ([`Store::file_entry`]): its position in its log, its parents' nodes, the
/// node of the changeset its log links it to, and its flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry {
  /// Its position in its log.
  pub position: u64,
  /// Its parents' nodes.
  pub parents: [Node; 2],
  /// The node of the changeset its log links it to.
  pub link: Node,
  /// Its flags.
  pub flags: u16,
}

/// What the changeset store gives back for a walk's want ([`crate::render::Want`]): a log's rows in turn, or the
/// chunks at the places asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Given {
  /// Each log's rows, in the order asked, none for a revision the store keeps no row of.
  Rows(Vec<Vec<Option<crate::render::StoredRevision>>>),
  /// The bytes at each place asked, in order.
  Chunks(Vec<Vec<u8>>),
  /// Each full text asked, in order.
  Texts(Vec<Vec<u8>>),
  /// The full texts asked hold more than the want's `most` bytes: none read past it.
  TextsPast,
}

/// The changelog or the manifest log, whose texts a fetch reads whole ([`Store::log_text_len`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WholeLog {
  /// The changelog.
  Changelog,
  /// The manifest log.
  Manifest,
}

impl WholeLog {
  /// The path the changeset store keeps this log's texts under ([`crate::push::intake::CHANGELOG_PATH`],
  /// [`crate::push::intake::MANIFEST_PATH`]).
  fn path(self) -> &'static [u8] {
    match self {
      WholeLog::Changelog => crate::push::intake::CHANGELOG_PATH,
      WholeLog::Manifest => crate::push::intake::MANIFEST_PATH,
    }
  }

  /// The refusal of a fetch whose store holds no row of this log's revision.
  fn missing(self) -> Refusal {
    match self {
      WholeLog::Changelog => no_changeset_text(),
      WholeLog::Manifest => no_manifest(),
    }
  }
}

/// The changelog's and the manifests' texts a fetch's steps found not at hand (goal 93, C1 (1): those logs' texts off
/// the content store once landed, main's ruling of 2026-11-23 20:53), read from the changeset store as a file revision
/// is: the unit asks the text's row under its log's path, then the text, and is taken again once given, the text it was
/// given read in place of the store's. What it holds is the texts given since the last unit taken whole, two at most (a
/// pull's changeset and its manifest), each charged to the step that reads it; a revision the store keeps no row of is
/// refused at the step after.
#[derive(Debug, Default)]
struct LogTexts {
  /// What the next step asks of the store.
  want: Option<crate::render::Want>,
  /// The revision asked and its text's length.
  asked: Option<(Node, u64)>,
  /// The texts given since the last unit taken whole, each with its node.
  given: Vec<(Node, Vec<u8>)>,
  /// A revision the store keeps no row or text of: refused at the next step.
  unkept: bool,
  /// The texts asked, for the walk's life: the non-vacuity counter.
  asked_count: u64,
  /// A batch asked ([`LogTexts::ask_batch`]): each revision asked with its text's length, the first the one its unit
  /// waits for; the texts it asks, once its rows are given, in its revisions' order.
  batch_asked: Vec<(Node, u64)>,
  /// The texts a batch was given, each taken by its node as its unit is written ([`LogTexts::take`]): at most the room
  /// the walk had when it asked them, and let go when the next batch is asked.
  batch: Vec<(Node, Vec<u8>)>,
}

impl LogTexts {
  /// The text given for `node`, if any.
  fn given(&self, node: &Node) -> Option<&[u8]> {
    self
      .given
      .iter()
      .find(|(given, _)| given == node)
      .map(|(_, text)| text.as_slice())
  }

  /// Asks the changeset store for the text of `log`'s revision `node`: its row under the log's path first. Refused
  /// where the store gave nothing for the last one asked, or the log holds no row of this one.
  fn ask(&mut self, store: &impl Store, log: WholeLog, node: Node) -> Result<(), Refusal> {
    if core::mem::take(&mut self.unkept) {
      return Err(Refusal::Store {
        what: "a changelog or manifest text the changeset store keeps no row of",
      });
    }
    let len = store
      .log_text_len(log, &node)
      .ok_or_else(|| log.missing())?;
    self.asked = Some((node, len));
    self.want = Some(crate::render::Want::Rows {
      logs: vec![(log.path().to_vec(), vec![node])],
    });
    self.asked_count = self.asked_count.saturating_add(1);
    Ok(())
  }

  /// Asks the changeset store for the text of `log`'s revision `node` by its identity `text`, its row read already.
  fn ask_text(
    &mut self,
    store: &impl Store,
    log: WholeLog,
    (node, text): (Node, [u8; 32]),
  ) -> Result<(), Refusal> {
    self.ask(store, log, node)?;
    let most = self.asked.map_or(0, |(_, len)| len);
    self.want = Some(crate::render::Want::Texts {
      texts: vec![text],
      most,
    });
    Ok(())
  }

  /// Asks the changeset store for the texts of `nodes` of `log` in one want of rows and one of texts (goal 93: a clone
  /// after P5 asked a row and a text a revision, two store asks a changeset and two a manifest, each a scan of the log's
  /// rows; main's interop bench: hg's 57k clone past 13.5 minutes). The first is the one its unit waits for; the rest
  /// are the units' after it, as many as `most` bytes hold beside it: the least of the walk's room and a step's bytes
  /// ([`Store::text_bytes_a_step`]), so a batch is what one step copies, never the room's gigabytes (goal 93, main's
  /// ruling of 2026-11-25). What the last batch was given and its units did not
  /// take is let go. Refused where the store gave nothing for the last one asked, or the log holds no row of the first.
  fn ask_batch(
    &mut self,
    store: &impl Store,
    log: WholeLog,
    (nodes, most): (&mut dyn Iterator<Item = Node>, u64),
  ) -> Result<(), Refusal> {
    if core::mem::take(&mut self.unkept) {
      return Err(Refusal::Store {
        what: "a changelog or manifest text the changeset store keeps no row of",
      });
    }
    self.batch.clear();
    self.batch_asked.clear();
    let mut held = 0u64;
    for node in nodes {
      let Some(len) = store.log_text_len(log, &node) else {
        if self.batch_asked.is_empty() {
          return Err(log.missing());
        }
        continue;
      };
      if !self.batch_asked.is_empty() && held.saturating_add(len) > most {
        break;
      }
      held = held.saturating_add(len);
      self.batch_asked.push((node, len));
    }
    let Some(first) = self.batch_asked.first().copied() else {
      return Err(log.missing());
    };
    self.asked = Some((first.0, held));
    self.want = Some(crate::render::Want::Rows {
      logs: vec![(
        log.path().to_vec(),
        self.batch_asked.iter().map(|(node, _)| *node).collect(),
      )],
    });
    self.asked_count = self
      .asked_count
      .saturating_add(to_u64(self.batch_asked.len()));
    Ok(())
  }

  /// Borrows the text of `node` held in `batch` or `given` without removing it (so `PastAdmission`
  /// validation can run atomically before taking ownership).
  fn peek(&self, node: &Node) -> Option<&[u8]> {
    if let Some((_, text)) = self.batch.iter().find(|(given, _)| given == node) {
      return Some(text.as_slice());
    }
    self.given(node)
  }

  /// The text of `node` a batch was given, taken; else one given for its unit.
  fn take(&mut self, node: &Node) -> Option<Vec<u8>> {
    if let Some(at) = self.batch.iter().position(|(given, _)| given == node) {
      return Some(self.batch.swap_remove(at).1);
    }
    let at = self.given.iter().position(|(given, _)| given == node)?;
    Some(self.given.swap_remove(at).1)
  }

  /// The changeset store's answer to a batch ([`LogTexts::ask_batch`]): its rows ask their texts, those of revisions
  /// the store keeps no row of left out (the first's absence marks it unkept); its texts are kept for their units.
  fn give_batch(&mut self, given: Given) {
    self.want = None;
    match given {
      Given::Rows(rows) => {
        let rows: Vec<Option<crate::render::StoredRevision>> =
          rows.into_iter().next().unwrap_or_default();
        let mut kept = Vec::new();
        let mut texts = Vec::new();
        for (row, asked) in rows.into_iter().zip(self.batch_asked.iter()) {
          if let Some(row) = row {
            texts.push(row.text);
            kept.push(*asked);
          }
        }
        if kept.first().map(|(node, _)| *node) != self.asked.map(|(node, _)| node) {
          self.unkept = true;
          self.batch_asked.clear();
          return;
        }
        let most = kept
          .iter()
          .fold(0u64, |most, (_, len)| most.saturating_add(*len));
        self.batch_asked = kept;
        self.want = Some(crate::render::Want::Texts { texts, most });
      }
      Given::Texts(texts) => {
        self.asked = None;
        if texts.len() != self.batch_asked.len() {
          self.unkept = true;
        } else {
          self
            .batch
            .extend(self.batch_asked.drain(..).map(|(node, _)| node).zip(texts));
        }
        self.batch_asked.clear();
      }
      Given::Chunks(_) | Given::TextsPast => {
        self.unkept = true;
        self.batch_asked.clear();
      }
    }
  }

  /// The changeset store's answer: a row asks its text, within the length its log's row names; a text is kept for the
  /// unit taken again; anything else marks the revision unkept.
  fn give(&mut self, given: Given) {
    if !self.batch_asked.is_empty() {
      return self.give_batch(given);
    }
    self.want = None;
    match given {
      Given::Rows(rows) => {
        let row = rows
          .into_iter()
          .next()
          .and_then(|log| log.into_iter().next())
          .flatten();
        match (row, self.asked) {
          (Some(row), Some((_, len))) => {
            self.want = Some(crate::render::Want::Texts {
              texts: vec![row.text],
              most: len,
            });
          }
          _ => self.unkept = true,
        }
      }
      Given::Texts(texts) => match (texts.into_iter().next(), self.asked.take()) {
        (Some(text), Some((node, _))) => self.given.push((node, text)),
        _ => self.unkept = true,
      },
      Given::Chunks(_) | Given::TextsPast => self.unkept = true,
    }
  }

  /// The unit is taken whole: the texts given for it go.
  fn done(&mut self) {
    self.given.clear();
  }
}

/// A manifest revision as the store keeps it, a delta ([`Store::manifest_delta`]): its base's position in the log, its
/// parents' nodes, its flags and the delta's bytes.
pub type StoredDelta<'s> = (u64, [Node; 2], u16, Cow<'s, [u8]>);

/// A manifest or file revision as a fetch walks its log (A-745): its node, and the served revision of the changeset its
/// log links it to, none where the view does not serve that changeset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Linked {
  /// The node.
  pub node: Node,
  /// The served revision of the changeset its log links it to (its linkrev).
  pub link: Option<Rev>,
}

/// A manifest or file revision as its log keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Logged<'a> {
  /// Its position in its log: what orders a group.
  pub position: u64,
  /// Its parents, the null node for each that is missing.
  pub parents: [Node; 2],
  /// The changeset its log links it to.
  pub link: Node,
  /// Its revision flags.
  pub flags: u16,
  /// Its text, lent.
  pub text: Cow<'a, [u8]>,
}

/// What a `getbundle` asks, its arguments as the wire carried them (`wireprotov1server.getbundle`): `heads` and
/// `common` node lists, `bundlecaps` and `listkeys` comma-separated, and the booleans and `listkeys` absent where not
/// sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asked<'a> {
  /// The heads asked for.
  pub heads: &'a [u8],
  /// The nodes the client holds.
  pub common: &'a [u8],
  /// The client's bundle capabilities.
  pub bundlecaps: &'a [u8],
  /// Whether to send the changegroup (sent unless `0`).
  pub cg: Option<&'a [u8]>,
  /// Whether to send the phase heads.
  pub phases: Option<&'a [u8]>,
  /// Whether to send the bookmarks.
  pub bookmarks: Option<&'a [u8]>,
  /// Whether to send the obsolescence markers.
  pub obsmarkers: Option<&'a [u8]>,
  /// The pushkey namespaces to list, every comma-separated item one, an empty one too (7.2's `csv`).
  pub listkeys: Option<&'a [u8]>,
  /// Whether to send the repository's files as a stream clone (a `stream2` part; not unless true).
  pub stream: Option<&'a [u8]>,
}

/// Format: the bundle capability that carries the bundle2 ones (`bundle2=<quoted blob>`).
const BUNDLE2_CAPABILITY: &[u8] = b"bundle2=";

/// Format: what a bundle capability starts with when the client asks for a bundle2 answer (`bundle2requested`).
const BUNDLE2_REQUESTED: &[u8] = b"HG2";

/// Format: the bundle2 capability naming the stream clone versions a side reads (7.2's `stream`).
pub(crate) const STREAM: &[u8] = b"stream";

/// Format: the stream clone version served (7.2's `v2`, a `stream2` part).
pub(crate) const STREAM_VERSION: &[u8] = b"v2";

/// Format: a stream clone's part type, as mandatory parts are written: upper-case.
const STREAM2: &[u8] = b"STREAM2";

/// Format: the store file of a non-publishing repository's phase roots, as a stream names it.
const PHASEROOTS: &[u8] = b"phaseroots";

/// Format: up to two 4-byte `u32` bundle2 payload chunk length headers written by
/// [`crate::bundle2::put_payload_chunk`] on one `stream2` flush (the payload chunk plus the
/// closing zero-length chunk when the `STREAM2` part finishes).
const BUNDLE2_CHUNK_OVERHEAD: u64 = 8;

/// Format: 4-byte big-endian `u32` bundle2 payload chunk length prefix
/// (`crate::bundle2::put_payload_chunk`).
const BUNDLE2_CHUNK_LEN_BYTES: u64 = 4;

/// Format: fixed uncompressed `stream2` bundle2 payload chunk cap derived from Mercurial's revlog
/// inline threshold (`131_072` bytes = 128 KiB): small enough that Mercurial 7.2's
/// `bundle2.decodepayloadchunks` (`read(chunksize)`) streams without large client buffering while
/// making total bundle2 chunk framing mathematically exact (`payload_len.div_ceil(C) * 4`).
const STREAM2_FIXED_CHUNK_BYTES: u64 = crate::revlog_chunk::MAX_INLINE_DATA;

/// Deterministic bundle2 payload chunk emitter for uncompressed `stream2` responses whose exact
/// total unframed payload byte length is known upfront (LR-3). Writes 4-byte chunk length prefixes
/// of `min(payload_left, STREAM2_FIXED_CHUNK_BYTES)` followed by exact payload slices across
/// arbitrary step boundaries so emitted bytes match [`Answering::exact_wire_len`] to the last byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FixedBundle2Chunker {
  /// Unframed `STREAM2` payload bytes remaining to emit.
  payload_left: u64,
  /// Payload bytes remaining inside the currently open bundle2 chunk (`0` before the next prefix).
  chunk_left: u32,
}

impl FixedBundle2Chunker {
  /// Initializes a fixed chunker expecting exactly `payload_len` unframed `STREAM2` bytes.
  fn new(payload_len: u64) -> Self {
    Self {
      payload_left: payload_len,
      chunk_left: 0,
    }
  }

  /// Appends `bytes` into `out` framed into exact `STREAM2_FIXED_CHUNK_BYTES` bundle2 chunks.
  fn write(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) -> Result<(), Refusal> {
    while !bytes.is_empty() {
      if self.chunk_left == 0 {
        if self.payload_left == 0 {
          return Err(unencodable("a chunk"));
        }
        let next = self.payload_left.min(STREAM2_FIXED_CHUNK_BYTES);
        let next_u32 = u32::try_from(next).map_err(|_| unencodable("a chunk"))?;
        out.extend_from_slice(&next_u32.to_be_bytes());
        self.chunk_left = next_u32;
      }
      let room = usize::try_from(self.chunk_left).unwrap_or(usize::MAX);
      let take = bytes.len().min(room);
      let Some((head, rest)) = bytes.split_at_checked(take) else {
        return Err(unencodable("a chunk"));
      };
      out.extend_from_slice(head);
      let take_u32 = u32::try_from(take).map_err(|_| unencodable("a chunk"))?;
      self.chunk_left = self.chunk_left.saturating_sub(take_u32);
      self.payload_left = self.payload_left.saturating_sub(u64::from(take_u32));
      bytes = rest;
    }
    Ok(())
  }

  /// Verifies every planned payload byte was emitted and appends the zero-length closing chunk.
  fn finish(&mut self, out: &mut Vec<u8>) -> Result<(), Refusal> {
    if self.payload_left != 0 || self.chunk_left != 0 {
      return Err(unencodable("a chunk"));
    }
    crate::bundle2::put_payload_chunk(out, &[]).map_err(|_| unencodable("a chunk"))?;
    Ok(())
  }
}

/// Format: 8-byte `HG20` bundle2 stream header written by [`crate::bundle2::put_stream_head`]
/// (4-byte magic + 4-byte zero stream params length; the 4-byte `END` marker is already in `tail`).
const BUNDLE2_STREAM_HEAD_BYTES: u64 = 8;

/// Format: fixed `STREAM2` part header framing and parameter keys (`4B len + 1B type_len +
/// 7B "STREAM2" + 4B part_id + 2B param_counts + 6B param len headers + "bytecount" (9) +
/// "filecount" (9) + "requirements" (12)`).
const STREAM2_PART_KEYS_BYTES: u64 = 54;

/// Format: maximum decimal ASCII bytes of a `u64` parameter value (`u64::MAX` = 20 digits).
const DECIMAL_U64_BYTES: u64 = 20;

/// Format: worst-case URL percent-encoding factor (`%XX` = 3 bytes per input byte).
const URL_QUOTE_FACTOR: u64 = 3;

/// Derived: `stream2` bundle2 payload chunk coalescing granularity from `StepCopy::bytes`
/// (falling back to Mercurial's `revlog_chunk::MAX_INLINE_DATA` inline threshold when unstepped or
/// unset) for estimating 4-byte bundle2 payload chunk headers in [`Answering::stream_byte_hint`].
fn stream2_chunk_granularity(step_copy_bytes: Option<u64>) -> u64 {
  match step_copy_bytes {
    Some(bytes) if bytes > 0 && bytes < u64::MAX => bytes,
    _ => crate::revlog_chunk::MAX_INLINE_DATA,
  }
}

/// Derived: bundle2 framing overhead around a `STREAM2` part of `payload_bytes` (`bytes +
/// entry_headers`), counting the 8-byte stream head, part header, closing zero-length chunk, and
/// per-chunk 4-byte length prefixes at [`stream2_chunk_granularity`] (HTTP 0.2 header belongs in
/// `serve::http::Streamed::stream_byte_hint`, and the 4-byte stream `END` marker is in `tail`).
fn stream2_bundle_framing_allowance(payload_bytes: u64, step_copy_bytes: Option<u64>) -> u64 {
  let reqs_quoted =
    to_u64(crate::render::STREAM_REQUIREMENTS.len()).saturating_mul(URL_QUOTE_FACTOR);
  let fixed = BUNDLE2_STREAM_HEAD_BYTES
    .saturating_add(STREAM2_PART_KEYS_BYTES)
    .saturating_add(DECIMAL_U64_BYTES.saturating_mul(2))
    .saturating_add(reqs_quoted)
    .saturating_add(BUNDLE2_CHUNK_LEN_BYTES);
  let granularity = stream2_chunk_granularity(step_copy_bytes);
  let chunks = payload_bytes
    .div_ceil(granularity)
    .max(1)
    .saturating_mul(BUNDLE2_CHUNK_LEN_BYTES);
  fixed.saturating_add(chunks)
}

/// Format: a draft root's line before its node (`phases.draft`'s number and a space).
const DRAFT_ROOT: &[u8] = b"1 ";

/// Format: the changegroup versions served, oldest first (§4.17.3 "Changegroup versions").
const SERVED_VERSIONS: [&[u8]; 2] = [b"02", b"03"];

/// Format: the marker formats served, newest first, with their capability names (`obsolete.commonversion`).
const MARKER_FORMATS: [(&[u8], Format); 2] = [(b"V1", Format::V1), (b"V0", Format::V0)];

/// Format: the comma that separates `bundlecaps` and `listkeys` items.
const COMMA: u8 = b',';

/// Format: a boolean argument's false (`gboptsmap`'s `boolean`: `0` is false, any other value true).
const FALSE: &[u8] = b"0";

/// Format: the line end that separates a changeset's files and a bundle2 capability blob's lines.
const NEWLINE: u8 = b'\n';

/// A part's parameter before it is framed: its key and its value.
type Parameter = (&'static [u8], Vec<u8>);

/// One part before it is framed: its type, its parameters (mandatory first) and its payload.
struct Built {
  /// The type, as mandatory parts are written: upper-case.
  kind: &'static [u8],
  /// The mandatory parameters.
  mandatory: Vec<Parameter>,
  /// The advisory parameters.
  advisory: Vec<Parameter>,
  /// The payload.
  payload: Vec<u8>,
}

/// Appends a `getbundle`'s answer for `asked`: the bundle2 stream of the parts asked for, nothing past the admission.
/// The client's bundle capabilities are judged before what is missing is looked for, in 7.2's order (`getbundle`'s
/// bundle2 check, then `getbundlechunks`' capabilities before its changegroup part), so a bundle1 request is refused as
/// one whatever it names, and its client is never sent a bundle2 abort (A-650).
pub fn getbundle(
  store: &impl Store,
  asked: &Asked<'_>,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let mut answering = Answering::begin(store, asked, admission)?;
  answering.share_table_budget();
  loop {
    match answering.step(store, admission, out) {
      Ok(true) => {
        if answering.wants().is_some() {
          return Err(unanswered());
        }
      }
      Ok(false) => return Ok(()),
      Err(Refusal::PastAdmission(past)) => {
        if !answering.reclaim_table_budget(store, admission)? {
          return Err(Refusal::PastAdmission(past));
        }
      }
      Err(refused) => return Err(refused),
    }
  }
}

/// A `stream2` bundle2 clone's streaming state inside [`Answering`]: the revlog streamer, optional
/// `phaseroots` payload for non-publishing repositories, synthesized `[c]` cache entries
/// (`branch2-*`, `rbc-*`), and a reusable per-call staging buffer (cleared at entry and exit of
/// [`streamed_payload`], never carrying uncharged bytes across calls or turns).
#[derive(Debug)]
struct Streamed {
  /// A stream clone's files ([`crate::render::Streaming`] framed as a `stream2` part's payload), while they are sent.
  streaming: crate::render::Streaming,
  /// A stream clone's `phaseroots`, sent after its revlogs where the repository is not publishing,
  /// streamed in bounded slices through the shared [`crate::stream_cache::SlicedFile`] cursor.
  phaseroots: Option<crate::stream_cache::SlicedFile>,
  /// Synthesized Mercurial 7.2 `.hg/cache/` (`[c]`) entries emitted after store files.
  caches: crate::stream_cache::StreamCaches,
  /// Whether `streaming` has emitted its final revlog byte.
  revlogs_done: bool,
  /// Wire compression engine used by the outer transport (defaulting to [`crate::compression::Engine::Uncompressed`])
  /// so coalescing and slicing leave exact admission room for [`crate::compression::bound`].
  engine: crate::compression::Engine,
  /// Deterministic fixed-size bundle2 chunker active when uncompressed exact wire length is known
  /// upfront (`LR-3`), cleared if a non-`Uncompressed` engine is selected.
  fixed_chunk: Option<FixedBundle2Chunker>,
  /// Reusable per-call staging buffer coalescing small steps inside one [`streamed_payload`] call.
  scratch: Vec<u8>,
}

/// A `getbundle`'s answer made a slice at a time (A-745; §4.17.1 "A fetch's answer"): what [`getbundle`] writes whole,
/// cut into steps its owner advances, each lent the served view anew and charged to the room it is given. A step writes
/// the stream's head and the changegroup or `stream2` part's header, or one unit of the changegroup (a revision, a
/// group's end) or one `StepCopy`-budgeted slice of a `stream2` payload as one payload chunk, or the parts after it and
/// the stream's end. What the answer holds across steps is the parts after the changegroup (made when it begins:
/// bookmarks, `listkeys`, markers, phase heads), the missing changesets as ranges ([`pull::Ranges`]) and its place in
/// the changegroup ([`Walk`]); never a revision's text past its step.
#[derive(Debug)]
pub struct Answering {
  /// The stream's head and the changegroup part's header, until the first step writes them; a stream clone's
  /// `stream2` part's header follows its head once its files are counted.
  head: Option<Vec<u8>>,
  /// A stream clone (`stream=1`, `stream2` part), while it is counted and sent.
  stream: Option<Box<Streamed>>,
  /// Exact total bundle2 wire length (excluding any outer HTTP `0.2` engine header) when known
  /// mathematically upfront for an uncompressed `stream2` response (LR-3).
  exact_wire_len: Option<u64>,
  /// The tally of a stream that ended, until its next take ([`Answering::take_stream_tally`]): the stream goes at its
  /// end, and its last steps' counts with it otherwise.
  ended_tally: crate::render::StageTally,
  /// The changegroup, while one is sent.
  walk: Option<Walk>,
  /// The parts after the changegroup and the stream's end, until the last step writes them.
  tail: Option<Vec<u8>>,
}

impl Answering {
  /// Whether this answer is streaming a `stream2` bundle2 clone (`stream=1`): HTTP sends `stream2`
  /// payloads uncompressed so pre-compressed zstd revlog chunks are never double-compressed.
  pub fn is_stream2(&self) -> bool {
    self.stream.is_some()
  }

  /// Sets the outer transport's wire compression engine so `stream2` within-call coalescing and
  /// bounded slicing size each plain slice against [`crate::compression::max_plain_within_room`].
  pub(crate) fn set_compression_engine(&mut self, engine: crate::compression::Engine) {
    if let Some(stream) = &mut self.stream {
      stream.engine = engine;
      if engine != crate::compression::Engine::Uncompressed {
        stream.fixed_chunk = None;
        self.exact_wire_len = None;
      }
    }
  }

  /// Mathematically exact bundle2 wire length (excluding any outer HTTP `0.2` engine header) when
  /// known upfront for an uncompressed `stream2` response over a sized index (LR-3).
  pub fn exact_wire_len(&self) -> Option<u64> {
    self.exact_wire_len
  }

  /// A stream clone's steps and reads by stage since the last take ([`crate::render::Streaming::take_tally`]); none for
  /// an answer that streams no files.
  pub fn take_stream_tally(&mut self) -> Option<crate::render::StageTally> {
    let ended = core::mem::take(&mut self.ended_tally);
    match self.stream.as_mut() {
      Some(stream) => Some(stream.streaming.take_tally().plus(ended)),
      None => (ended != crate::render::StageTally::default()).then_some(ended),
    }
  }

  /// What the answer's next step asks of the changeset store, if anything (a `stream2` part or
  /// a changegroup's file section, [`Walk`]).
  pub fn wants(&self) -> Option<&crate::render::Want> {
    if let Some(stream) = &self.stream {
      return stream.streaming.wants();
    }
    self.walk.as_ref()?.wants()
  }

  /// Whether [`Answering::wants`] reads a changeset's or a manifest's text whole ([`Walk::reads_logs`]).
  pub fn reads_logs(&self) -> bool {
    self.walk.as_ref().is_some_and(Walk::reads_logs)
  }

  /// The changeset store's answer to [`Answering::wants`].
  pub fn give(&mut self, given: Given) {
    if let Some(stream) = &mut self.stream {
      match given {
        Given::Rows(rows) => stream.streaming.give_rows(rows),
        Given::Chunks(chunks) => stream.streaming.give_chunks(chunks),
        // A stream reads no changeset's or manifest's text whole.
        Given::Texts(_) | Given::TextsPast => {}
      }
      return;
    }
    if let Some(walk) = &mut self.walk {
      walk.give(given);
    }
  }

  /// Delivers a flat contiguous [`crate::render::FlatChunks`] batch directly to the active stream
  /// or changegroup walk without per-chunk `Vec<u8>` allocations.
  pub fn give_chunks_flat(&mut self, chunks: crate::render::FlatChunks) {
    if let Some(stream) = &mut self.stream {
      stream.streaming.give_chunks_flat(chunks);
      return;
    }
    if let Some(walk) = &mut self.walk {
      walk.give_chunks_flat(chunks);
    }
  }

  /// Peeks the next contiguous batch of stored chunk places that will be requested after the
  /// currently buffered chunk batch is consumed, bounded to `room` bytes (and `u32::MAX`),
  /// without mutating answer state.
  pub fn peek_next_chunks(&self, room: u64) -> Option<Vec<crate::render::StoredPlace>> {
    if let Some(stream) = &self.stream {
      return stream.streaming.peek_next_chunks(room);
    }
    self.walk.as_ref()?.peek_next_chunks(room)
  }

  /// Configures cooperative gathering continuation and pipelined chunk-batch sizing on an active
  /// `stream2` or changegroup reply ([`crate::render::Streaming::set_stream_pacing`]).
  pub fn set_stream_pacing(
    &mut self,
    cooperative_yield: Option<(fn() -> bool, u64)>,
    chunk_batch_cap: Option<u64>,
  ) {
    if let Some(stream) = &mut self.stream {
      stream
        .streaming
        .set_stream_pacing(cooperative_yield, chunk_batch_cap);
    }
    if let Some(walk) = &mut self.walk {
      walk.chunk_batch_cap = chunk_batch_cap;
    }
  }

  /// Estimated total framed payload bytes once a `stream2` clone's count stage completes
  /// (`Counted::Served`), including derived per-file entry headers, bundle2 stream/part/chunk
  /// framing, and any pre-encoded trailing parts so `BulkRecorder::reserve_hint` avoids a 2x
  /// reallocation copy right before cold stream-clone completion.
  pub fn stream_byte_hint(&self) -> Option<u64> {
    if let Some(exact) = self.exact_wire_len {
      return Some(exact);
    }
    let stream = self.stream.as_ref()?;
    let crate::render::Counted::Served { files, bytes } = stream.streaming.counted() else {
      return None;
    };
    let (files, bytes) = match stream.phaseroots.as_ref() {
      Some(roots) => (
        files.saturating_add(1),
        bytes.saturating_add(roots.byte_len()),
      ),
      None => (files, bytes),
    };
    let files = files.saturating_add(stream.caches.file_count());
    let bytes = bytes.saturating_add(stream.caches.byte_count());
    let entry_headers = crate::render::stream2_entry_framing_allowance(files);
    let payload_bytes = bytes.saturating_add(entry_headers);
    let bundle_framing =
      stream2_bundle_framing_allowance(payload_bytes, stream.streaming.step_copy_bytes());
    let tail = self.tail.as_ref().map_or(0, |tail| to_u64(tail.len()));
    Some(
      payload_bytes
        .saturating_add(bundle_framing)
        .saturating_add(tail),
    )
  }

  /// Whether this `getbundle` answer streams a changegroup (`cg=1`) rather than a raw stream clone.
  pub fn is_changegroup(&self) -> bool {
    self.walk.is_some()
  }

  /// Extracts one ready stored-chunk batch from the active changegroup walk (`hg_clone_u`) for
  /// off-shard or parallel [`decode_chunks_batch`] decompression (`W12-A2b` `BulkPool` seam).
  pub fn take_decode_batch(
    &mut self,
    budget: DecodeBudget,
    step_copy: crate::render::StepCopy,
  ) -> Option<PendingDecodeBatch> {
    self.walk.as_mut()?.take_decode_batch(budget, step_copy)
  }

  /// Installs a [`DecodedChunkBatch`] produced by [`decode_chunks_batch`] back into the walk and
  /// folds its decompression telemetry into shard counters.
  pub fn give_decoded_batch(&mut self, batch: DecodedChunkBatch) {
    if let Some(walk) = &mut self.walk {
      walk.give_decoded_batch(batch);
    }
  }

  /// Begins the answer to `asked` over `store` (the module docs' parts, in 7.2's order), what it holds charged to
  /// `admission`; refused before anything is written, as 7.2 refuses before its first part.
  pub fn begin(
    store: &impl Store,
    asked: &Asked<'_>,
    admission: &mut Admission,
  ) -> Result<Answering, Refusal> {
    let mut unquoted = Vec::new();
    let caps = bundle2_capabilities(asked.bundlecaps, admission, &mut unquoted)?;
    let outgoing = pull::outgoing(store, asked.heads, asked.common, admission)?;
    let mut stream = match stream_asked(store, asked.stream, &caps)? {
      Some(streaming) => Some(Box::new(begin_streamed(store, streaming, admission)?)),
      None => None,
    };
    // A stream clone carries every changeset; 7.2's client asks it with `cg=0`, and none is sent beside it.
    let changegroup = match stream {
      Some(_) => None,
      None => changegroup_part(&outgoing, asked.cg, &caps)?,
    };
    let mut parts = Vec::new();
    if flag(asked.bookmarks, false) {
      parts.extend(bookmarks_part(store, &caps, admission)?);
    }
    listkeys_parts(store, asked.listkeys, admission, &mut parts)?;
    if flag(asked.obsmarkers, false) {
      parts.extend(markers_part(store, &outgoing.heads, &caps, admission)?);
    }
    if flag(asked.phases, false) {
      parts.push(phases_part(store, &outgoing.heads, &caps, admission)?);
    }
    let mut head = Vec::new();
    crate::bundle2::put_stream_head(&mut head);
    let first = match &changegroup {
      Some(built) => {
        let header = built_part(built, 0);
        crate::bundle2::put_part_header(&header, &mut head).map_err(|_| unencodable("a part"))?;
        1
      }
      // The `stream2` part's header, written once its files are counted (its parameters name them).
      None if stream.is_some() => 1,
      None => 0,
    };
    let tail = frame_after(&parts, first, admission)?;
    admission.charge(to_u64(head.len()))?;
    let exact_wire_len = match stream.as_deref_mut() {
      Some(streamed) => plan_stream2_exact_wire_len(store, streamed, head.len(), tail.len()),
      None => None,
    };
    let walk = match changegroup {
      Some(_) => Some(Walk::begin(
        store,
        &outgoing,
        version_of(&caps)?,
        admission,
      )?),
      None => None,
    };
    Ok(Answering {
      head: Some(head),
      stream,
      exact_wire_len,
      ended_tally: crate::render::StageTally::default(),
      walk,
      tail: Some(tail),
    })
  }

  /// Appends the answer's next slice to `out`, what it makes charged to `room`: whether more follow. Refused past the
  /// head, the answer cannot be finished, and its owner ends the stream unfinished.
  pub fn step(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    if let Some(stream) = &mut self.stream {
      let more = streamed_step(stream, &mut self.head, store, room, out)?;
      if !more && let Some(mut ended) = self.stream.take() {
        self.ended_tally = self.ended_tally.plus(ended.streaming.take_tally());
      }
      return Ok(true);
    }
    if let Some(head) = self.head.take() {
      out.extend_from_slice(&head);
      return Ok(true);
    }
    if self.walk.is_some() {
      self.step_walk(store, room, out)?;
      return Ok(true);
    }
    if let Some(tail) = self.tail.take() {
      out.extend_from_slice(&tail);
    }
    Ok(false)
  }

  /// Accounts `walk`'s retained tables directly against the caller's shared `Admission` on whole
  /// [`getbundle`] calls so tables and emitted bytes never hold 2× admission simultaneously.
  fn share_table_budget(&mut self) {
    if let Some(walk) = &mut self.walk {
      walk.share_table_budget();
    }
  }

  /// Reclaims optional walk tables back into the shared `admission` before refusing a whole
  /// [`getbundle`] call with `PastAdmission`.
  fn reclaim_table_budget(
    &mut self,
    store: &impl Store,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    match &mut self.walk {
      Some(walk) => walk.reclaim_table_budget(store, admission),
      None => Ok(false),
    }
  }

  /// Advances `self.walk` directly into `out` behind a 4-byte bundle2 payload chunk header,
  /// coalescing revisions up to the caller's derived `StepCopy` byte budget when finite (or
  /// emitting one unit per chunk when unstepped) with zero intermediate `cg_scratch` copy.
  fn step_walk(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<(), Refusal> {
    /// Format: byte length of a bundle2 payload chunk's signed 32-bit big-endian size header.
    const BUNDLE2_CHUNK_HEADER_LEN: usize = core::mem::size_of::<i32>();
    let Some(walk) = &mut self.walk else {
      return Ok(());
    };
    let step_copy = store.step_copy();
    let target = step_copy.bytes;
    let header_pos = out.len();
    out.extend_from_slice(&[0_u8; BUNDLE2_CHUNK_HEADER_LEN]);
    let payload_start = out.len();
    let mut more = true;
    loop {
      let before = out.len();
      match walk.step_unit(store, room, before > payload_start, out) {
        Ok(step_more) => {
          more = step_more;
          let written = out.len().saturating_sub(payload_start);
          if !more
            || walk.wants().is_some()
            || out.len() == before
            || target == u64::MAX
            || to_u64(written) >= target
          {
            break;
          }
        }
        Err(Refusal::PastAdmission(_)) if before > payload_start => {
          out.truncate(before);
          break;
        }
        Err(refused) => {
          out.truncate(header_pos);
          walk.decoder.trim(step_copy);
          return Err(refused);
        }
      }
    }
    walk.decoder.trim(step_copy);
    let written = out.len().saturating_sub(payload_start);
    if written == 0 {
      out.truncate(header_pos);
    } else {
      let Ok(len) = i32::try_from(written) else {
        out.truncate(header_pos);
        return Err(unencodable("a chunk"));
      };
      if let Some(slot) = out.get_mut(header_pos..payload_start) {
        slot.copy_from_slice(&len.to_be_bytes());
      }
    }
    if !more {
      crate::bundle2::put_payload_chunk(out, &[]).map_err(|_| unencodable("a chunk"))?;
      self.walk = None;
    }
    Ok(())
  }
}

/// Builds [`Streamed`] for a `stream2` clone: collects optional `phaseroots` and plans exact
/// Mercurial 7.2 `[c]` cache files (`branch2-*`, `rbc-*`) in O(branches), charging in-memory
/// buffers to `admission`.
fn begin_streamed(
  store: &impl Store,
  streaming: crate::render::Streaming,
  admission: &mut Admission,
) -> Result<Streamed, Refusal> {
  let (phaseroots, draft_roots) = stream_phaseroots(store, admission)?;
  let caches = match store.revlogs() {
    Some((index, content)) => {
      let has_markers = store.markers().next().is_some() || index.markers_len(content) > 0;
      crate::stream_cache::StreamCaches::plan(
        (index, content),
        (&draft_roots, has_markers),
        admission,
      )
      .map_err(cache_refused)?
    }
    None => crate::stream_cache::StreamCaches::empty(),
  };
  Ok(Streamed {
    streaming,
    phaseroots,
    caches,
    revlogs_done: false,
    engine: crate::compression::Engine::Uncompressed,
    fixed_chunk: None,
    scratch: Vec::new(),
  })
}

/// Computes the exact uncompressed bundle2 wire byte length of `stream` when `store`'s index holds
/// exact sized stream totals, installing [`FixedBundle2Chunker`] on `stream` so bundle2 chunk
/// framing matches the precomputed byte length to the last byte (LR-3).
fn plan_stream2_exact_wire_len(
  store: &impl Store,
  stream: &mut Streamed,
  head_len: usize,
  tail_len: usize,
) -> Option<u64> {
  let (index, _) = store.revlogs()?;
  let exact = index.rendered_exact()?;
  let (files, bytes, payload_len) = stream2_exact_payload(exact, stream)?;
  let built = stream_part(files, bytes);
  let mut part_head = Vec::new();
  crate::bundle2::put_part_header(&built_part(&built, 0), &mut part_head).ok()?;
  let total = stream2_framed_wire_len(payload_len, head_len, part_head.len(), tail_len)?;
  stream.fixed_chunk = Some(FixedBundle2Chunker::new(payload_len));
  Some(total)
}

/// Computes `(files, bytes, payload_len)` across revlogs, optional `phaseroots`, and `[c]` caches
/// using checked arithmetic so overflow fails closed to chunked encoding.
fn stream2_exact_payload(
  exact: crate::index::RenderedExact,
  stream: &Streamed,
) -> Option<(u64, u64, u64)> {
  let (files, bytes, phaseroots_framed) = match stream.phaseroots.as_ref() {
    Some(roots) => (
      exact.files.checked_add(1)?,
      exact.bytes.checked_add(roots.byte_len())?,
      roots.exact_framed_bytes()?,
    ),
    None => (exact.files, exact.bytes, 0),
  };
  let files = files.checked_add(stream.caches.file_count())?;
  let bytes = bytes.checked_add(stream.caches.byte_count())?;
  let payload_len = exact
    .v2_head_bytes
    .checked_add(exact.bytes)?
    .checked_add(phaseroots_framed)?
    .checked_add(stream.caches.exact_framed_bytes()?)?;
  Some((files, bytes, payload_len))
}

/// Computes total uncompressed bundle2 wire length for a `payload_len` framed at
/// [`STREAM2_FIXED_CHUNK_BYTES`], failing closed (`None`) on overflow.
fn stream2_framed_wire_len(
  payload_len: u64,
  head_len: usize,
  part_head_len: usize,
  tail_len: usize,
) -> Option<u64> {
  let chunk_headers = payload_len
    .div_ceil(STREAM2_FIXED_CHUNK_BYTES)
    .checked_mul(BUNDLE2_CHUNK_LEN_BYTES)?;
  let framed_payload = payload_len
    .checked_add(chunk_headers)?
    .checked_add(BUNDLE2_CHUNK_LEN_BYTES)?;
  to_u64(head_len)
    .checked_add(to_u64(part_head_len))?
    .checked_add(framed_payload)?
    .checked_add(to_u64(tail_len))
}

/// Converts a `[c]` stream-cache refusal into a `getbundle` [`Refusal`].
fn cache_refused(err: crate::stream_cache::CacheRefused) -> Refusal {
  match err {
    crate::stream_cache::CacheRefused::Past(past) => Refusal::PastAdmission(past),
    crate::stream_cache::CacheRefused::Unreadable => Refusal::Store {
      what: "a changeset's branch",
    },
    crate::stream_cache::CacheRefused::TooLong => Refusal::Store {
      what: "a cache entry",
    },
  }
}

/// A stream clone's step (7.2's `addpartbundlestream2`, version `v2`): while its files are counted, advances up to a
/// window's worth of rows a step without writing; then writes the stream's head and `stream2` part header; then emits
/// `StepCopy`-coalesced bundle2 payload chunks of revlogs, optional `phaseroots`, and `[c]` caches, ending with the
/// closing zero-length chunk. Whether it has more to write. A store that keeps no row of a revision the stream must
/// send is refused before anything is written (7.2 serves no stream of a store it cannot read; `stream_out` answers `1`).
fn streamed_step(
  stream: &mut Streamed,
  head: &mut Option<Vec<u8>>,
  store: &impl Store,
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<bool, Refusal> {
  let logs = store.revlogs().ok_or(Refusal::Store { what: "a revlog" })?;
  let step_copy = store.step_copy();
  stream.streaming.set_step_copy(step_copy);
  if let Some(written) = head.as_mut() {
    if streamed_head(stream, written, logs, room, out)? {
      *head = None;
    }
    return Ok(true);
  }
  streamed_payload(stream, logs, step_copy, room, out)
}

/// Advances counting up to [`crate::render::rows_a_step`] steps per turn, and once counted writes `HG20` and the
/// `stream2` part header (returning `Ok(true)` when the header has been written).
fn streamed_head(
  stream: &mut Streamed,
  written: &mut Vec<u8>,
  (index, content): (&crate::index::HgIndex, &slates_vcs::ContentStore),
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<bool, Refusal> {
  let mut budget = crate::render::rows_a_step(content);
  while matches!(stream.streaming.counted(), crate::render::Counted::Counting) {
    let mut nothing = Vec::new();
    stream
      .streaming
      .step(index, content, room, &mut nothing)
      .map_err(super::stream::revlog_refused)?;
    if stream.streaming.paused() {
      return Ok(false);
    }
    budget = budget.saturating_sub(1);
    if budget == 0 {
      return Ok(false);
    }
  }
  match stream.streaming.counted() {
    crate::render::Counted::Counting => Ok(false),
    crate::render::Counted::Unserved => Err(Refusal::Store { what: "a revlog" }),
    crate::render::Counted::Served { files, bytes } => {
      let (files, bytes) = match stream.phaseroots.as_ref() {
        Some(roots) => (
          files.saturating_add(1),
          bytes.saturating_add(roots.byte_len()),
        ),
        None => (files, bytes),
      };
      let files = files.saturating_add(stream.caches.file_count());
      let bytes = bytes.saturating_add(stream.caches.byte_count());
      let built = stream_part(files, bytes);
      let before = written.len();
      if crate::bundle2::put_part_header(&built_part(&built, 0), written).is_err() {
        written.truncate(before);
        return Err(unencodable("a part"));
      }
      if let Err(past) = room.charge(to_u64(written.len())) {
        written.truncate(before);
        return Err(Refusal::PastAdmission(past));
      }
      out.append(written);
      Ok(true)
    }
  }
}

/// Advances the `stream2` payload strictly within one call into `stream.scratch`, coalescing tiny
/// steps and bounding multi-item slices up to `min(step_copy.bytes, max_plain_within_room)` so
/// `http::Streamed::step`'s [`crate::compression::bound`] charge always fits in the remaining turn
/// `room` for every compression engine, then flushes and clears `stream.scratch` before returning
/// (never carrying uncharged bytes across calls or turns).
fn streamed_payload(
  stream: &mut Streamed,
  logs: (&crate::index::HgIndex, &slates_vcs::ContentStore),
  step_copy: crate::render::StepCopy,
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<bool, Refusal> {
  stream.scratch.clear();
  let safe_plain =
    crate::compression::max_plain_within_room(stream.engine, room.left(), BUNDLE2_CHUNK_OVERHEAD);
  let target = step_copy.bytes.min(safe_plain);
  let more = match fill_streamed_scratch(stream, logs, step_copy, target, room) {
    Ok(more) => more,
    Err(err) => {
      stream.scratch.clear();
      return Err(err);
    }
  };
  let flush = match &mut stream.fixed_chunk {
    Some(chunker) => {
      let wrote = chunker.write(&stream.scratch, out);
      if wrote.is_ok() && !more {
        chunker.finish(out)
      } else {
        wrote
      }
    }
    None => flush_streamed_scratch(&stream.scratch, more, out),
  };
  stream.scratch.clear();
  flush?;
  Ok(more)
}

/// Flushes non-empty `scratch` as one bundle2 payload chunk and appends the zero-length closing
/// chunk when `!more`.
fn flush_streamed_scratch(scratch: &[u8], more: bool, out: &mut Vec<u8>) -> Result<(), Refusal> {
  if !scratch.is_empty() {
    crate::bundle2::put_payload_chunk(out, scratch).map_err(|_| unencodable("a chunk"))?;
  }
  if !more {
    crate::bundle2::put_payload_chunk(out, &[]).map_err(|_| unencodable("a chunk"))?;
  }
  Ok(())
}

/// Fills `stream.scratch` with one or more paced `stream2` steps up to `target` bytes, using the
/// full `room` on the first write and a bounded sub-budget on subsequent coalesced steps so a
/// second+ step never overshoots `target` or starves `http::Streamed::step`.
fn fill_streamed_scratch(
  stream: &mut Streamed,
  logs: (&crate::index::HgIndex, &slates_vcs::ContentStore),
  step_copy: crate::render::StepCopy,
  target: u64,
  room: &mut Admission,
) -> Result<bool, Refusal> {
  let mut ran_data = false;
  loop {
    let before = stream.scratch.len();
    let before_revlogs_done = stream.revlogs_done;
    let was_data = !before_revlogs_done && stream.streaming.in_data();
    let Some((more, deferred)) =
      step_streamed_coalesced(stream, logs, step_copy, (before, target), room)?
    else {
      return Ok(true);
    };
    ran_data |= was_data;
    if should_stop_coalescing(
      stream,
      step_copy,
      (before, target),
      (more, deferred, ran_data, before_revlogs_done),
    ) {
      return Ok(more);
    }
  }
}

/// Whether `fill_streamed_scratch` should flush `stream.scratch` and return after a step.
fn should_stop_coalescing(
  stream: &Streamed,
  step_copy: crate::render::StepCopy,
  (before, target): (usize, u64),
  (more, deferred, ran_data, before_revlogs_done): (bool, bool, bool, bool),
) -> bool {
  let transitioned = !before_revlogs_done && stream.revlogs_done;
  !more
    || deferred
    || stream.streaming.paused()
    || step_copy.bytes == u64::MAX
    || (ran_data && !stream.revlogs_done)
    || (stream.scratch.len() == before && !transitioned)
    || to_u64(stream.scratch.len()) >= target
}

/// Runs one step into `stream.scratch`: directly on `room` (with multi-item batching capped at
/// `target`) when `before == 0`, or under an engine-aware bounded sub-admission on subsequent
/// coalesced steps (`before > 0`). Returns `Ok(None)` when a second+ step cannot fit in the
/// remaining coalescing budget so the caller flushes cleanly.
fn step_streamed_coalesced(
  stream: &mut Streamed,
  logs: (&crate::index::HgIndex, &slates_vcs::ContentStore),
  step_copy: crate::render::StepCopy,
  (before, target): (usize, u64),
  room: &mut Admission,
) -> Result<Option<(bool, bool)>, Refusal> {
  if before == 0 {
    return advance_streamed_once(stream, logs, (step_copy, target), room, room.left()).map(Some);
  }
  let used = to_u64(before);
  let slice_cap = target.saturating_sub(used);
  let safe_spend = crate::compression::max_plain_within_room(
    stream.engine,
    room.left(),
    used.saturating_add(BUNDLE2_CHUNK_OVERHEAD),
  );
  let sub_budget = slice_cap.min(safe_spend);
  if sub_budget == 0 {
    return Ok(None);
  }
  let mut sub_room = Admission::new(sub_budget);
  match advance_streamed_once(
    stream,
    logs,
    (step_copy, sub_budget),
    &mut sub_room,
    room.left(),
  ) {
    Ok(stepped) => {
      let spent = sub_budget.saturating_sub(sub_room.left());
      room.charge(spent)?;
      Ok(Some(stepped))
    }
    Err(Refusal::PastAdmission(_)) => {
      stream.scratch.truncate(before);
      Ok(None)
    }
    Err(refused) => Err(refused),
  }
}

/// Advances the `stream2` body by one paced step across revlogs, `phaseroots`, and `[c]` caches,
/// returning `(more, deferred)`. Truncates `stream.scratch` back to `before` on any `Err` so a
/// retried step can never leave partial bytes behind.
fn advance_streamed_once(
  stream: &mut Streamed,
  (index, content): (&crate::index::HgIndex, &slates_vcs::ContentStore),
  (step_copy, byte_cap): (crate::render::StepCopy, u64),
  room: &mut Admission,
  room_hint: u64,
) -> Result<(bool, bool), Refusal> {
  if !stream.revlogs_done {
    let before = stream.scratch.len();
    let revlogs_more = match stream.streaming.step_bounded(
      index,
      content,
      room,
      (room_hint, byte_cap),
      &mut stream.scratch,
    ) {
      Ok(more) => more,
      Err(refused) => {
        stream.scratch.truncate(before);
        return Err(super::stream::revlog_refused(refused));
      }
    };
    if revlogs_more {
      return Ok((true, false));
    }
    stream.revlogs_done = true;
    let has_tail = stream.phaseroots.is_some() || !stream.caches.is_done();
    return Ok((has_tail, false));
  }
  if stream.phaseroots.is_some() {
    return step_streamed_phaseroots(stream, (step_copy, byte_cap), room);
  }
  let before = stream.scratch.len();
  match stream
    .caches
    .step(
      (index, content),
      (step_copy, byte_cap),
      room,
      before > 0,
      &mut stream.scratch,
    )
    .map_err(cache_refused)
  {
    Ok(crate::stream_cache::StepOutcome::More) => Ok((true, false)),
    Ok(crate::stream_cache::StepOutcome::Deferred) => Ok((true, true)),
    Ok(crate::stream_cache::StepOutcome::Done) => Ok((false, false)),
    Err(refused) => {
      stream.scratch.truncate(before);
      Err(refused)
    }
  }
}

/// Emits one bounded slice of `phaseroots` through the shared [`crate::stream_cache::SlicedFile`]
/// cursor, clearing `stream.phaseroots` only when its final byte has been written so any
/// `Deferred` or `PastAdmission` retry preserves its cursor without duplicating headers or
/// dropping bytes.
fn step_streamed_phaseroots(
  stream: &mut Streamed,
  (step_copy, byte_cap): (crate::render::StepCopy, u64),
  room: &mut Admission,
) -> Result<(bool, bool), Refusal> {
  let Some(roots) = stream.phaseroots.as_mut() else {
    return Ok((!stream.caches.is_done(), false));
  };
  let before = stream.scratch.len();
  match roots
    .step(
      (step_copy, byte_cap),
      (room, before > 0),
      &mut stream.scratch,
    )
    .map_err(cache_refused)
  {
    Ok(crate::stream_cache::StepOutcome::More) => Ok((true, false)),
    Ok(crate::stream_cache::StepOutcome::Deferred) => Ok((true, true)),
    Ok(crate::stream_cache::StepOutcome::Done) => {
      stream.phaseroots = None;
      Ok((!stream.caches.is_done(), false))
    }
    Err(refused) => {
      stream.scratch.truncate(before);
      Err(refused)
    }
  }
}

/// A stream clone's `phaseroots` where the repository is not publishing (7.2's `_walkstreamfullstorefiles`, after the
/// revlogs; its client takes the stream's phases for its own and asks none): each draft root, sorted, as 7.2's
/// `_writeroots` writes it (`1 <hex node>`), paired with the deduplicated draft root nodes (reused to compute the
/// `base` filter boundary for `branch2-base`); `(None, [])` for a publishing repository or where no changeset is draft.
/// A secret changeset serves no stream ([`stream_asked`]). Its bytes charged to `admission`.
fn stream_phaseroots(
  store: &impl Store,
  admission: &mut Admission,
) -> Result<(Option<crate::stream_cache::SlicedFile>, Vec<Node>), Refusal> {
  if store.publishing() {
    return Ok((None, Vec::new()));
  }
  let mut roots: Vec<Node> = store.draft_roots().collect();
  if roots.is_empty() {
    return Ok((None, Vec::new()));
  }
  roots.sort_unstable();
  roots.dedup();
  // Format: the phase's digit, a space, the node's hex and a line end.
  let line = to_u64(NODE_LEN.saturating_mul(2).saturating_add(3));
  admission.charge(to_u64(roots.len()).saturating_mul(line))?;
  let mut bytes = Vec::new();
  for root in &roots {
    bytes.extend_from_slice(DRAFT_ROOT);
    crate::pushkey::encode_hex(root, &mut bytes);
    bytes.push(NEWLINE);
  }
  Ok((
    Some(crate::stream_cache::SlicedFile::new(
      crate::stream_cache::EntrySource::Store,
      PHASEROOTS,
      bytes,
    )),
    roots,
  ))
}

/// The `stream2` part of a stream sending `files` files of `bytes` bytes, its payload sent apart: its counts and the
/// requirements its client must hold (7.2's `_formatrequirementsspec`: sorted, joined by commas, quoted), all
/// mandatory.
fn stream_part(files: u64, bytes: u64) -> Built {
  let mut requirements = Vec::new();
  quote::quote(
    crate::render::STREAM_REQUIREMENTS,
    quote::PATH_SAFE,
    &mut requirements,
  );
  Built {
    kind: STREAM2,
    mandatory: vec![
      (&b"bytecount"[..], bytes.to_string().into_bytes()),
      (&b"filecount"[..], files.to_string().into_bytes()),
      (&b"requirements"[..], requirements),
    ],
    advisory: Vec::new(),
    payload: Vec::new(),
  }
}

/// A stream clone where `stream` asks one (7.2's `addpartbundlestream2`): refused where the store serves none (a secret
/// changeset; 7.2's "stream data requested but server does not allow this feature") or the client's bundle2
/// capabilities list no stream version served here (7.2's "no common supported version").
fn stream_asked(
  store: &impl Store,
  stream: Option<&[u8]>,
  caps: &Bundle2Capabilities<'_>,
) -> Result<Option<crate::render::Streaming>, Refusal> {
  if !flag(stream, false) {
    return Ok(None);
  }
  if !store.streams() || store.revlogs().is_none() {
    return Err(Refusal::Store { what: "a stream" });
  }
  if !offers(caps, STREAM, Some(STREAM_VERSION)) {
    return Err(Refusal::NoCommonExchange {
      what: "stream clone versions",
    });
  }
  Ok(Some(crate::render::Streaming::v2()))
}

/// Stored-chunk decode counts accumulated on this thread since the last [`take_decode_counts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeCounts {
  /// Stored revlog chunks decoded.
  pub chunks: u64,
  /// Plain bytes produced from stored chunks.
  pub plain_bytes: u64,
  /// Nanoseconds spent decoding stored chunks (when [`crate::render::StepCopy::clock`] or
  /// `revlog_chunk::install_clock` is set).
  pub ns: u64,
  /// Largest single decoded chunk in bytes.
  pub most_bytes: u64,
  /// Zstd frames decoded by reusing an existing `DCtx` (non-vacuity counter).
  pub dctx_reuses: u64,
  /// Compressed chunks decoded into a reused scratch buffer without discarding it (non-vacuity).
  pub scratch_reuses: u64,
}

std::thread_local! {
  /// This thread's [`DecodeCounts`].
  static DECODE_COUNTS: core::cell::Cell<DecodeCounts> = const {
    core::cell::Cell::new(DecodeCounts {
      chunks: 0,
      plain_bytes: 0,
      ns: 0,
      most_bytes: 0,
      dctx_reuses: 0,
      scratch_reuses: 0,
    })
  };
}

/// Samples `step_copy.clock` when set, falling back to `revlog_chunk::now_ns()` so chunk decode
/// timing stays consistent across stepped and unstepped callers.
fn decode_clock_ns(step_copy: crate::render::StepCopy) -> u64 {
  step_copy
    .clock
    .map_or_else(crate::revlog_chunk::now_ns, |clock| clock())
}

/// Records one decoded stored revlog chunk on both this thread's [`DECODE_COUNTS`] and
/// `crate::revlog_chunk::record_decoded` so shard telemetry (`vcs_store.hg_fetch_decompress_*`)
/// stays exact.
fn count_decoded(
  (plain_bytes, stored_bytes): (usize, usize),
  ns: u64,
  (reused_dctx, reused_scratch): (bool, bool),
) {
  crate::revlog_chunk::record_decoded(plain_bytes, stored_bytes, ns);
  let bytes = to_u64(plain_bytes);
  DECODE_COUNTS.with(|counts| {
    let mut now = counts.get();
    now.chunks = now.chunks.saturating_add(1);
    now.plain_bytes = now.plain_bytes.saturating_add(bytes);
    now.ns = now.ns.saturating_add(ns);
    now.most_bytes = now.most_bytes.max(bytes);
    if reused_dctx {
      now.dctx_reuses = now.dctx_reuses.saturating_add(1);
    }
    if reused_scratch {
      now.scratch_reuses = now.scratch_reuses.saturating_add(1);
    }
    counts.set(now);
  });
}

/// This thread's stored-chunk decode counts since the last call, reset to zero.
pub fn take_decode_counts() -> DecodeCounts {
  DECODE_COUNTS.with(|counts| counts.replace(DecodeCounts::default()))
}

/// Refusal for a corrupt or unsupported stored revlog chunk.
fn corrupt_chunk() -> Refusal {
  Refusal::Store {
    what: "a file revision's stored chunk",
  }
}

/// Retained scratch capacity cap derived from `step_copy.bytes` (falling back to Mercurial's
/// `revlog_chunk::MAX_INLINE_DATA` on unstepped calls so huge chunks never leave capacity spikes).
fn scratch_retain_cap(step_copy: crate::render::StepCopy) -> usize {
  let cap = if step_copy.bytes == u64::MAX {
    crate::revlog_chunk::MAX_INLINE_DATA
  } else {
    step_copy.bytes
  };
  usize::try_from(cap).unwrap_or(usize::MAX)
}

/// Maps a [`crate::compression::StreamRefusal`] from chunk decoding to [`Refusal`], preserving
/// `PastAdmission` vs `Store` distinction for callers.
fn map_chunk_stream_refusal(err: crate::compression::StreamRefusal, most: u64) -> Refusal {
  match err {
    crate::compression::StreamRefusal::PastAdmission { past, .. } => {
      Refusal::PastAdmission(PastAdmission {
        asked: past.asked.max(most.saturating_add(1)),
        left: most,
      })
    }
    _ => corrupt_chunk(),
  }
}

/// Checks that decoded `len` bytes stay within `most`, returning `PastAdmission` otherwise.
fn check_decoded_len(len: usize, most: u64) -> Result<(), Refusal> {
  let len_u64 = to_u64(len);
  if len_u64 > most {
    return Err(Refusal::PastAdmission(PastAdmission {
      asked: len_u64,
      left: most,
    }));
  }
  Ok(())
}

/// Reusable revlog-chunk decoder owned by [`Walk`] across all stored-chunk emissions (`Walk`,
/// `Named`, and `Pull`), reusing one `zstd_safe::DCtx` and one bounded scratch `Vec` (R2, R3).
#[derive(Default)]
struct ChunkDecoder {
  /// Reused zstd decompression context across chunks.
  zstd: crate::compression::ZstdDecoder,
  /// Owned reusable zlib inflater for off-shard `SliceDecoder` calls (never touches TLS).
  zlib: crate::compression::ZlibDecoder,
  /// Reused output buffer for compressed chunks, trimmed to `scratch_retain_cap` after huge chunks.
  scratch: Vec<u8>,
  /// Non-vacuity count of compressed chunks decoded into an already-allocated `scratch`.
  scratch_reuses: u64,
}

impl core::fmt::Debug for ChunkDecoder {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("ChunkDecoder")
      .field("dctx_reuses", &self.zstd.reuses())
      .field("scratch_cap", &self.scratch.capacity())
      .field("scratch_reuses", &self.scratch_reuses)
      .finish()
  }
}

impl ChunkDecoder {
  /// Clears `self.scratch` and sheds excess capacity above `retain_cap` so a single huge chunk
  /// never leaves a permanent capacity spike.
  fn prepare_scratch(&mut self, retain_cap: usize) {
    self.scratch.clear();
    if self.scratch.capacity() > retain_cap {
      self.scratch = Vec::new();
    }
  }

  /// Releases oversized scratch capacity above `scratch_retain_cap(step_copy)` and drops any
  /// oversized streaming `DCtx` between walk turns.
  fn trim(&mut self, step_copy: crate::render::StepCopy) {
    self.zstd.trim();
    self.scratch.clear();
    if self.scratch.capacity() > scratch_retain_cap(step_copy) {
      self.scratch = Vec::new();
    }
  }

  /// Decodes `stored` at `place` within `most` plain bytes: borrows raw/uncompressed chunks with
  /// zero allocation, and inflates zstd/zlib chunks into `self.scratch` reusing `self.zstd`.
  fn decode_plain<'a>(
    &'a mut self,
    place: &crate::render::StoredPlace,
    stored: &'a [u8],
    most: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<&'a [u8], Refusal> {
    if !place.chunk {
      return Ok(stored);
    }
    let start = decode_clock_ns(step_copy);
    match stored.first() {
      None => self.borrow_raw(&[], 0, most, start, step_copy),
      Some(&0) => self.borrow_raw(stored, stored.len(), most, start, step_copy),
      Some(&b'u') => self.borrow_raw(
        stored.get(1..).unwrap_or_default(),
        stored.len(),
        most,
        start,
        step_copy,
      ),
      Some(&crate::revlog::ZLIB) => self.decode_zlib(stored, most, start, step_copy),
      Some(&crate::revlog::ZSTD) => self.decode_zstd(stored, most, start, step_copy),
      Some(_) => Err(corrupt_chunk()),
    }
  }

  /// Validates and counts an empty or uncompressed stored revlog chunk (`""`, `0x00`, or `u`-prefixed) in place.
  fn borrow_raw<'a>(
    &self,
    plain: &'a [u8],
    stored_len: usize,
    most: u64,
    start: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<&'a [u8], Refusal> {
    check_decoded_len(plain.len(), most)?;
    let elapsed = decode_clock_ns(step_copy).saturating_sub(start);
    count_decoded((plain.len(), stored_len), elapsed, (false, false));
    Ok(plain)
  }

  /// Inflates a zlib revlog chunk into `self.scratch` within `most` plain bytes.
  fn decode_zlib(
    &mut self,
    stored: &[u8],
    most: u64,
    start: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<&[u8], Refusal> {
    self.prepare_scratch(scratch_retain_cap(step_copy));
    let held = crate::compression::decoder_held(crate::compression::Engine::Zlib, stored)
      .map_err(|_| corrupt_chunk())?;
    let mut admission = Admission::new(most.saturating_add(held));
    let reused_scratch =
      crate::compression::inflate_zlib_reused(stored, &mut admission, &mut self.scratch)
        .map_err(|err| map_chunk_stream_refusal(err, most))?;
    check_decoded_len(self.scratch.len(), most)?;
    if reused_scratch {
      self.scratch_reuses = self.scratch_reuses.saturating_add(1);
    }
    let elapsed = decode_clock_ns(step_copy).saturating_sub(start);
    count_decoded(
      (self.scratch.len(), stored.len()),
      elapsed,
      (false, reused_scratch),
    );
    Ok(self.scratch.as_slice())
  }

  /// Inflates a zstd revlog chunk into `self.scratch` reusing `self.zstd` within `most` bytes.
  fn decode_zstd(
    &mut self,
    stored: &[u8],
    most: u64,
    start: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<&[u8], Refusal> {
    self.prepare_scratch(scratch_retain_cap(step_copy));
    let reuses_before = self.zstd.reuses();
    let held = crate::compression::decoder_held(crate::compression::Engine::Zstd, stored)
      .map_err(|_| corrupt_chunk())?;
    let mut admission = Admission::new(most.saturating_add(held));
    let reused_scratch = self
      .zstd
      .inflate_into(stored, &mut admission, &mut self.scratch)
      .map_err(|err| map_chunk_stream_refusal(err, most))?;
    check_decoded_len(self.scratch.len(), most)?;
    if reused_scratch {
      self.scratch_reuses = self.scratch_reuses.saturating_add(1);
    }
    let elapsed = decode_clock_ns(step_copy).saturating_sub(start);
    let reused_dctx = self.zstd.reuses() > reuses_before;
    count_decoded(
      (self.scratch.len(), stored.len()),
      elapsed,
      (reused_dctx, reused_scratch),
    );
    Ok(self.scratch.as_slice())
  }

  /// Decodes one stored chunk without touching shard TLS telemetry, returning `(plain_slice,
  /// reused_dctx, reused_scratch)` for off-shard [`decode_chunks_slice`] workers.
  fn decode_plain_local<'a>(
    &'a mut self,
    is_chunk: bool,
    stored: &'a [u8],
    most: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<(&'a [u8], bool, bool), crate::revlog_chunk::DecodeRefused> {
    if !is_chunk {
      return check_decoded_len_local(stored.len(), most).map(|()| (stored, false, false));
    }
    match stored.first() {
      None => Ok((&[], false, false)),
      Some(&0) => check_decoded_len_local(stored.len(), most).map(|()| (stored, false, false)),
      Some(&b'u') => {
        let plain = stored.get(1..).unwrap_or_default();
        check_decoded_len_local(plain.len(), most).map(|()| (plain, false, false))
      }
      Some(&crate::revlog::ZLIB) => self.decode_zlib_local(stored, most, step_copy),
      Some(&crate::revlog::ZSTD) => self.decode_zstd_local(stored, most, step_copy),
      Some(_) => Err(crate::revlog_chunk::DecodeRefused::Corrupt),
    }
  }

  fn decode_zlib_local(
    &mut self,
    stored: &[u8],
    most: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<(&[u8], bool, bool), crate::revlog_chunk::DecodeRefused> {
    self.prepare_scratch(scratch_retain_cap(step_copy));
    let held = crate::compression::decoder_held(crate::compression::Engine::Zlib, stored)
      .map_err(|_| crate::revlog_chunk::DecodeRefused::Corrupt)?;
    let mut admission = Admission::new(most.saturating_add(held));
    let reused_scratch = self
      .zlib
      .inflate_into(stored, &mut admission, &mut self.scratch)
      .map_err(|err| map_decode_stream_refusal(err, most))?;
    check_decoded_len_local(self.scratch.len(), most)?;
    Ok((self.scratch.as_slice(), false, reused_scratch))
  }

  fn decode_zstd_local(
    &mut self,
    stored: &[u8],
    most: u64,
    step_copy: crate::render::StepCopy,
  ) -> Result<(&[u8], bool, bool), crate::revlog_chunk::DecodeRefused> {
    self.prepare_scratch(scratch_retain_cap(step_copy));
    let reuses_before = self.zstd.reuses();
    let held = crate::compression::decoder_held(crate::compression::Engine::Zstd, stored)
      .map_err(|_| crate::revlog_chunk::DecodeRefused::Corrupt)?;
    let mut admission = Admission::new(most.saturating_add(held));
    let reused_scratch = self
      .zstd
      .inflate_into(stored, &mut admission, &mut self.scratch)
      .map_err(|err| map_decode_stream_refusal(err, most))?;
    check_decoded_len_local(self.scratch.len(), most)?;
    Ok((
      self.scratch.as_slice(),
      self.zstd.reuses() > reuses_before,
      reused_scratch,
    ))
  }
}

/// Checks `len <= most` returning [`crate::revlog_chunk::DecodeRefused::PastAdmission`].
fn check_decoded_len_local(
  len: usize,
  most: u64,
) -> Result<(), crate::revlog_chunk::DecodeRefused> {
  let len_u64 = to_u64(len);
  if len_u64 > most {
    return Err(crate::revlog_chunk::DecodeRefused::PastAdmission(
      PastAdmission {
        asked: len_u64,
        left: most,
      },
    ));
  }
  Ok(())
}

/// Maps a compression [`crate::compression::StreamRefusal`] into [`crate::revlog_chunk::DecodeRefused`].
fn map_decode_stream_refusal(
  err: crate::compression::StreamRefusal,
  most: u64,
) -> crate::revlog_chunk::DecodeRefused {
  match err {
    crate::compression::StreamRefusal::PastAdmission { past, .. } => {
      crate::revlog_chunk::DecodeRefused::PastAdmission(PastAdmission {
        asked: past.asked.max(most.saturating_add(1)),
        left: most,
      })
    }
    _ => crate::revlog_chunk::DecodeRefused::Corrupt,
  }
}

/// Which [`Walk`] read-ahead queue owns an extracted [`PendingDecodeBatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeQueue {
  Changesets,
  Manifests,
  Files,
}

/// Opaque correlation tag binding a [`PendingDecodeBatch`] to its owning queue and batch id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeBatchTag {
  queue: DecodeQueue,
  batch_id: u64,
}

/// One stored revlog chunk item inside a [`PendingDecodeBatch`] (`W12-A2b` `BulkPool` seam).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeChunkSpec {
  /// Start byte offset inside [`PendingDecodeBatch::data`].
  pub start: u32,
  /// Exclusive end byte offset inside [`PendingDecodeBatch::data`].
  pub end: u32,
  /// Whether the stored bytes carry revlog chunk framing (`StoredPlace::chunk`).
  pub is_chunk: bool,
  /// Maximum plain bytes admitted for this chunk.
  pub most: u64,
}

/// Aggregated decompression telemetry produced by [`decode_chunks_slice`] / [`decode_chunks_batch`]
/// and folded into shard counters when installed via [`Answering::give_decoded_batch`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodedBatchStats {
  /// Number of chunks decoded.
  pub chunks: u64,
  /// Total plain bytes produced.
  pub plain_bytes: u64,
  /// Total stored bytes consumed.
  pub stored_bytes: u64,
  /// Largest single decoded chunk in plain bytes.
  pub most_bytes: u64,
  /// Elapsed nanoseconds across decoded chunks.
  pub ns: u64,
  /// Number of reused zstd `DCtx` decodes.
  pub dctx_reuses: u64,
  /// Number of reused scratch buffer decodes.
  pub scratch_reuses: u64,
}

impl DecodedBatchStats {
  /// Merges `other` into `self` (used when combining parallel `BulkPool` sub-slices).
  pub fn merge(&mut self, other: Self) {
    self.chunks = self.chunks.saturating_add(other.chunks);
    self.plain_bytes = self.plain_bytes.saturating_add(other.plain_bytes);
    self.stored_bytes = self.stored_bytes.saturating_add(other.stored_bytes);
    self.most_bytes = self.most_bytes.max(other.most_bytes);
    self.ns = self.ns.saturating_add(other.ns);
    self.dctx_reuses = self.dctx_reuses.saturating_add(other.dctx_reuses);
    self.scratch_reuses = self.scratch_reuses.saturating_add(other.scratch_reuses);
  }
}

/// Admission bounds for one off-shard [`PendingDecodeBatch`] (`W12-A2b` `BulkPool` seam),
/// separating per-chunk plain-byte admission (`DecodeChunkSpec::most`) from cumulative batch
/// output memory (`PendingDecodeBatch::max_total_bytes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeBudget {
  /// Maximum plain bytes admitted for any single chunk (`DecodeChunkSpec::most`).
  pub per_chunk_max_bytes: u64,
  /// Maximum cumulative decoded plain bytes across the whole batch (`max_total_bytes`).
  pub batch_total_max_bytes: u64,
}

/// Per-chunk outcome from [`decode_chunks_slice`] / [`decode_chunks_batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedOutcome {
  /// Successfully decoded into `data[range]`.
  Ready(core::ops::Range<u32>),
  /// Not decoded because the batch's cumulative output cap (`max_total_bytes`) or buffer
  /// reservation stopped decoding before this chunk; original stored bytes remain intact for
  /// inline decode or a subsequent [`Answering::take_decode_batch`].
  Deferred,
  /// Refused for this chunk alone (corrupt framing or single chunk exceeded its own `spec.most`
  /// per-chunk admission limit).
  Refused(crate::revlog_chunk::DecodeRefused),
}

/// Owned `Send + 'static` batch of stored revlog chunks extracted from [`Answering`] via
/// [`Answering::take_decode_batch`] for inline or parallel `BulkPool` decompression (`W12-A2b`).
#[derive(Clone, Debug)]
pub struct PendingDecodeBatch {
  tag: DecodeBatchTag,
  /// Flat contiguous stored chunk bytes (moved without copying).
  pub data: Vec<u8>,
  /// Per-chunk offset, framing flag, and admission limit inside `data`.
  pub specs: Vec<DecodeChunkSpec>,
  /// Cumulative decoded plain-byte ceiling across the entire batch (derived from caller's room).
  pub max_total_bytes: u64,
  /// Step copy budget bounding scratch retention inside worker decoders.
  pub step_copy: crate::render::StepCopy,
}

impl PendingDecodeBatch {
  /// Opaque correlation tag needed when constructing a merged [`DecodedChunkBatch`].
  pub fn tag(&self) -> DecodeBatchTag {
    self.tag
  }
}

/// Drop-time budget release hook `(owner, bytes, on_drop)` attached to a [`DecodedChunkBatch`].
type BatchReleaseHook = (u64, u64, fn(u64, u64));

/// Decoded chunk bytes and per-item outcomes produced by [`decode_chunks_batch`] or parallel
/// [`decode_chunks_slice`] calls and delivered via [`Answering::give_decoded_batch`].
///
/// Stores worker [`DecodedChunksSlice`] buffers directly without re-copying decoded plain bytes or
/// outcome vectors on the owning shard thread (eliminating both 2x transient plain RAM and
/// multi-MiB Shard-0 copies; R4, R9), and optionally carries a zero-allocation drop hook
/// `(owner, bytes, on_drop)` so caller budget reservations stay charged until the decoded buffers
/// drop and remain bound to their owning shard incarnation.
#[derive(Debug)]
pub struct DecodedChunkBatch {
  tag: DecodeBatchTag,
  /// Ordered worker slice outputs (1 entry for serial decode, up to `workers` for parallel).
  slices: Vec<DecodedChunksSlice>,
  /// Aggregated decompression telemetry to fold into shard counters on delivery.
  pub stats: DecodedBatchStats,
  /// Original flat stored bytes preserved whenever any chunk is `Deferred` (or `PastAdmission`)
  /// so deferred tail items stay decodable inline or in a later batch with zero copy; `None` when
  /// every live chunk completed.
  pub stored_data: Option<Vec<u8>>,
  /// Optional caller-owned drop hook releasing live-decoded budget reservations on drop.
  release: Option<BatchReleaseHook>,
}

impl Drop for DecodedChunkBatch {
  fn drop(&mut self) {
    if let Some((owner, bytes, on_drop)) = self.release.take() {
      on_drop(owner, bytes);
    }
  }
}

impl DecodedChunkBatch {
  /// Builds a [`DecodedChunkBatch`] tagged for `tag` from a single flat decoded slice.
  pub fn from_parts(
    tag: DecodeBatchTag,
    data: Vec<u8>,
    results: Vec<DecodedOutcome>,
    stats: DecodedBatchStats,
    stored_data: Option<Vec<u8>>,
  ) -> Self {
    Self {
      tag,
      slices: vec![DecodedChunksSlice {
        data,
        results,
        stats,
      }],
      stats,
      stored_data,
      release: None,
    }
  }

  /// Builds a [`DecodedChunkBatch`] tagged for `tag` directly from ordered parallel
  /// [`DecodedChunksSlice`] outputs with zero plain-byte or outcome-vector re-copy.
  pub fn from_slices(
    tag: DecodeBatchTag,
    slices: Vec<DecodedChunksSlice>,
    stored_data: Option<Vec<u8>>,
  ) -> Self {
    let mut stats = DecodedBatchStats::default();
    for slice in &slices {
      stats.merge(slice.stats);
    }
    Self {
      tag,
      slices,
      stats,
      stored_data,
      release: None,
    }
  }

  /// Attaches a drop-time budget release hook for `bytes` owned by `owner` held live by this
  /// decoded batch, invoking any previously attached hook first so replacing a hook can never
  /// leak budget.
  pub fn with_release(mut self, owner: u64, bytes: u64, on_drop: fn(u64, u64)) -> Self {
    if let Some((prev_owner, prev_bytes, prev_drop)) = self.release.take() {
      prev_drop(prev_owner, prev_bytes);
    }
    if bytes > 0 {
      self.release = Some((owner, bytes, on_drop));
    }
    self
  }

  /// Total number of per-spec outcomes across all slices.
  pub fn results_len(&self) -> usize {
    self
      .slices
      .iter()
      .fold(0_usize, |acc, s| acc.saturating_add(s.results.len()))
  }

  /// Total decoded plain bytes across all slices.
  pub fn plain_bytes_len(&self) -> usize {
    self
      .slices
      .iter()
      .fold(0_usize, |acc, s| acc.saturating_add(s.data.len()))
  }

  /// Resolves `(slice, local_index)` for flat item `index` across `self.slices`.
  fn locate(&self, index: usize) -> Option<(&DecodedChunksSlice, usize)> {
    let mut rem = index;
    for slice in &self.slices {
      if rem < slice.results.len() {
        return Some((slice, rem));
      }
      rem = rem.saturating_sub(slice.results.len());
    }
    None
  }

  /// Returns the [`DecodedOutcome`] for item `index`.
  pub fn outcome(&self, index: usize) -> Option<&DecodedOutcome> {
    let (slice, local) = self.locate(index)?;
    slice.results.get(local)
  }

  /// Borrows the decoded plain bytes for item `index` at `range` inside its owning slice.
  pub fn plain_slice(&self, index: usize, range: core::ops::Range<u32>) -> Option<&[u8]> {
    let (slice, _) = self.locate(index)?;
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    slice.data.get(start..end)
  }

  /// Iterates over every [`DecodedOutcome`] in exact input order across all slices.
  pub fn outcomes(&self) -> impl Iterator<Item = &DecodedOutcome> {
    self.slices.iter().flat_map(|slice| slice.results.iter())
  }
}

/// Decoded output of [`decode_chunks_slice`]: one contiguous plain buffer, per-spec outcome
/// (`Ready`, `Deferred`, or `Refused`), and aggregated decode telemetry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedChunksSlice {
  /// Contiguous decoded plain bytes referenced by every [`DecodedOutcome::Ready`] entry.
  pub data: Vec<u8>,
  /// Per-spec decoded byte range into `data`, batch-cap deferral, or typed decode refusal.
  pub results: Vec<DecodedOutcome>,
  /// Aggregated decode telemetry for this slice.
  pub stats: DecodedBatchStats,
}

/// Reusable per-worker revlog-chunk decoder (`Send + Default`) for parallel `BulkPool`
/// [`decode_chunks_slice_with`] execution (`W12-A2b`): retains one bare libzstd `DCtx`
/// (`KEPT_ZSTD_PER_THREAD = 1`) and one bounded scratch buffer trimmed after every slice.
#[derive(Debug, Default)]
pub struct SliceDecoder {
  inner: ChunkDecoder,
}

/// Decodes `specs` referencing `data` into one contiguous [`DecodedChunksSlice`] using a local
/// [`SliceDecoder`] (zero shard TLS mutation, `Send`-clean for `BulkPool` workers), enforcing a
/// cumulative plain-byte cap of `max_total_bytes.min(u32::MAX)` and fallible `try_reserve`
/// allocations. Chunks stopped by the cumulative cap return [`DecodedOutcome::Deferred`] instead
/// of per-chunk [`crate::revlog_chunk::DecodeRefused::PastAdmission`].
pub fn decode_chunks_slice(
  data: &[u8],
  specs: &[DecodeChunkSpec],
  max_total_bytes: u64,
  step_copy: crate::render::StepCopy,
) -> DecodedChunksSlice {
  let mut decoder = SliceDecoder::default();
  decode_chunks_slice_with(&mut decoder, data, specs, max_total_bytes, step_copy)
}

/// Decodes `specs` referencing `data` into one contiguous [`DecodedChunksSlice`] reusing `decoder`'s
/// bare libzstd `DCtx` and bounded scratch buffer across parallel `BulkPool` slices (`W12-A2b`).
pub fn decode_chunks_slice_with(
  decoder: &mut SliceDecoder,
  data: &[u8],
  specs: &[DecodeChunkSpec],
  max_total_bytes: u64,
  step_copy: crate::render::StepCopy,
) -> DecodedChunksSlice {
  let batch_cap = max_total_bytes.min(u64::from(u32::MAX));
  let mut out = Vec::new();
  let mut results = Vec::new();
  if results.try_reserve_exact(specs.len()).is_err() {
    return DecodedChunksSlice {
      data: Vec::new(),
      results: Vec::new(),
      stats: DecodedBatchStats::default(),
    };
  }
  let mut stats = DecodedBatchStats::default();
  let mut deferred_tail = false;
  for spec in specs {
    let outcome = if spec.start == 0 && spec.end == 0 && !spec.is_chunk {
      DecodedOutcome::Ready(0..0)
    } else if deferred_tail {
      DecodedOutcome::Deferred
    } else {
      decode_one_spec(
        &mut decoder.inner,
        data,
        *spec,
        (batch_cap, step_copy),
        (&mut out, &mut stats),
      )
    };
    if matches!(outcome, DecodedOutcome::Deferred) {
      deferred_tail = true;
    }
    results.push(outcome);
  }
  decoder.inner.trim(step_copy);
  DecodedChunksSlice {
    data: out,
    results,
    stats,
  }
}

/// Slices `spec.start..spec.end` from `data` with checked `usize` conversion.
fn slice_spec_stored(data: &[u8], spec: DecodeChunkSpec) -> Option<&[u8]> {
  let start_in = usize::try_from(spec.start).ok()?;
  let end_in = usize::try_from(spec.end).ok()?;
  data.get(start_in..end_in)
}

/// Decodes one [`DecodeChunkSpec`] appending plain bytes to `out` within `batch_cap` and
/// accumulating `stats`, returning [`DecodedOutcome::Deferred`] when stopped by the cumulative
/// batch cap rather than `spec.most`.
fn decode_one_spec(
  decoder: &mut ChunkDecoder,
  data: &[u8],
  spec: DecodeChunkSpec,
  (batch_cap, step_copy): (u64, crate::render::StepCopy),
  (out, stats): (&mut Vec<u8>, &mut DecodedBatchStats),
) -> DecodedOutcome {
  let Some(stored) = slice_spec_stored(data, spec) else {
    return DecodedOutcome::Refused(crate::revlog_chunk::DecodeRefused::Corrupt);
  };
  let batch_left = batch_cap.saturating_sub(to_u64(out.len()));
  let batch_limited = batch_left < spec.most;
  if batch_left == 0 && batch_limited && !stored.is_empty() {
    return DecodedOutcome::Deferred;
  }
  let effective_most = spec.most.min(batch_left);
  let t0 = decode_clock_ns(step_copy);
  let decoded = decoder.decode_plain_local(spec.is_chunk, stored, effective_most, step_copy);
  let (plain, reused_dctx, reused_scratch) = match decoded {
    Ok(ok) => ok,
    Err(crate::revlog_chunk::DecodeRefused::PastAdmission(_)) if batch_limited => {
      return DecodedOutcome::Deferred;
    }
    Err(err) => return DecodedOutcome::Refused(err),
  };
  let elapsed = decode_clock_ns(step_copy).saturating_sub(t0);
  let Some((out_start, out_end)) = checked_output_range(out.len(), plain.len()) else {
    return DecodedOutcome::Deferred;
  };
  if out.try_reserve(plain.len()).is_err() {
    return DecodedOutcome::Deferred;
  }
  out.extend_from_slice(plain);
  if spec.is_chunk {
    record_batch_spec_stats(
      stats,
      (to_u64(plain.len()), to_u64(stored.len()), elapsed),
      (reused_dctx, reused_scratch),
    );
  }
  DecodedOutcome::Ready(out_start..out_end)
}

/// Computes checked `Range<u32>` bounds for appending `plain_len` bytes onto `out_len`.
fn checked_output_range(out_len: usize, plain_len: usize) -> Option<(u32, u32)> {
  let out_start = u32::try_from(out_len).ok()?;
  let out_end = u32::try_from(out_len.checked_add(plain_len)?).ok()?;
  Some((out_start, out_end))
}

/// Accumulates one decoded chunk's counters into `stats`.
fn record_batch_spec_stats(
  stats: &mut DecodedBatchStats,
  (plain_bytes, stored_bytes, elapsed): (u64, u64, u64),
  (reused_dctx, reused_scratch): (bool, bool),
) {
  stats.chunks = stats.chunks.saturating_add(1);
  stats.plain_bytes = stats.plain_bytes.saturating_add(plain_bytes);
  stats.stored_bytes = stats.stored_bytes.saturating_add(stored_bytes);
  stats.most_bytes = stats.most_bytes.max(plain_bytes);
  stats.ns = stats.ns.saturating_add(elapsed);
  if reused_dctx {
    stats.dctx_reuses = stats.dctx_reuses.saturating_add(1);
  }
  if reused_scratch {
    stats.scratch_reuses = stats.scratch_reuses.saturating_add(1);
  }
}

/// Decodes an entire [`PendingDecodeBatch`] serially on the calling thread (inline default of the
/// `W12-A2b` `BulkPool` seam; R8 single unified path when `workers == 0`), preserving `batch.data`
/// only when at least one chunk deferred or hit a retryable `PastAdmission`.
pub fn decode_chunks_batch(batch: PendingDecodeBatch) -> DecodedChunkBatch {
  let slice = decode_chunks_slice(
    &batch.data,
    &batch.specs,
    batch.max_total_bytes,
    batch.step_copy,
  );
  let keep_stored = slice.results.iter().any(|outcome| {
    matches!(
      outcome,
      DecodedOutcome::Deferred
        | DecodedOutcome::Refused(crate::revlog_chunk::DecodeRefused::PastAdmission(_))
    )
  });
  DecodedChunkBatch::from_slices(batch.tag, vec![slice], keep_stored.then_some(batch.data))
}

/// Folds [`DecodedBatchStats`] from an off-shard or batch decode into shard TLS counters.
fn fold_decoded_batch_stats(stats: DecodedBatchStats) {
  if stats.chunks == 0 {
    return;
  }
  crate::revlog_chunk::record_decoded_batch(
    stats.chunks,
    stats.plain_bytes,
    stats.stored_bytes,
    stats.most_bytes,
    stats.ns,
  );
  DECODE_COUNTS.with(|counts| {
    let mut now = counts.get();
    now.chunks = now.chunks.saturating_add(stats.chunks);
    now.plain_bytes = now.plain_bytes.saturating_add(stats.plain_bytes);
    now.ns = now.ns.saturating_add(stats.ns);
    now.most_bytes = now.most_bytes.max(stats.most_bytes);
    now.dctx_reuses = now.dctx_reuses.saturating_add(stats.dctx_reuses);
    now.scratch_reuses = now.scratch_reuses.saturating_add(stats.scratch_reuses);
    counts.set(now);
  });
}

/// Borrowed front chunk of a [`Files`] read-ahead queue: either still stored/compressed, already
/// decoded by [`decode_chunks_batch`], or refused at a smaller per-chunk admission with its
/// original stored bytes preserved for larger-admission retries.
enum FrontChunk<'a> {
  Stored(&'a [u8]),
  Decoded(Result<&'a [u8], crate::revlog_chunk::DecodeRefused>),
  DecodedPast {
    stored: &'a [u8],
    past: PastAdmission,
  },
}

/// Resolves a [`FrontChunk`] into decoded plain bytes within `most` (zero decompression when
/// already decoded on the [`decode_chunks_batch`] seam; exact refusal parity in both cases).
fn resolve_front_plain<'a>(
  decoder: &'a mut ChunkDecoder,
  place: &crate::render::StoredPlace,
  chunk: FrontChunk<'a>,
  most: u64,
  step_copy: crate::render::StepCopy,
) -> Result<&'a [u8], Refusal> {
  match chunk {
    FrontChunk::Stored(stored) => decoder.decode_plain(place, stored, most, step_copy),
    FrontChunk::Decoded(Ok(plain)) => {
      check_decoded_len(plain.len(), most)?;
      Ok(plain)
    }
    FrontChunk::Decoded(Err(crate::revlog_chunk::DecodeRefused::PastAdmission(past))) => {
      Err(Refusal::PastAdmission(PastAdmission {
        asked: past.asked.max(most.saturating_add(1)),
        left: most,
      }))
    }
    FrontChunk::Decoded(Err(crate::revlog_chunk::DecodeRefused::Corrupt)) => Err(corrupt_chunk()),
    FrontChunk::DecodedPast { stored, past } => {
      if most <= past.left {
        return Err(Refusal::PastAdmission(PastAdmission {
          asked: past.asked.max(most.saturating_add(1)),
          left: most,
        }));
      }
      decoder.decode_plain(place, stored, most, step_copy)
    }
  }
}

/// How a fetch's walk sent a changeset: counted per thread and drained by [`take_changeset_paths`].
#[derive(Clone, Copy, Debug)]
enum ChangesetPath {
  /// At hand in the content store, sent whole against the null base.
  AtHandWhole,
  /// Let go once landed: sent as its stored delta against a base sent earlier in this changegroup.
  StoredDelta,
  /// Let go once landed: sent as its stored whole against the null base.
  StoredWhole,
  /// Let go once landed: sent whole from a text rebuilt by the store because its base was absent.
  StoredFallback,
}

/// How a fetch's walk sent each changeset, on this thread since the last [`take_changeset_paths`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangesetPaths {
  /// At hand in the content store, whole.
  pub at_hand_whole: u64,
  /// Let go, sent as its stored delta against an already-sent base.
  pub stored_delta: u64,
  /// Let go, sent as its stored whole against the null base.
  pub stored_whole: u64,
  /// Let go, sent whole from a text rebuilt by the store.
  pub stored_fallback: u64,
}

std::thread_local! {
  /// This thread's [`ChangesetPaths`].
  static CHANGESET_PATHS: core::cell::Cell<ChangesetPaths> = const {
    core::cell::Cell::new(ChangesetPaths {
      at_hand_whole: 0,
      stored_delta: 0,
      stored_whole: 0,
      stored_fallback: 0,
    })
  };
}

/// Counts one changeset's path.
fn count_changeset_path(path: ChangesetPath) {
  CHANGESET_PATHS.with(|paths| {
    let mut now = paths.get();
    let at = match path {
      ChangesetPath::AtHandWhole => &mut now.at_hand_whole,
      ChangesetPath::StoredDelta => &mut now.stored_delta,
      ChangesetPath::StoredWhole => &mut now.stored_whole,
      ChangesetPath::StoredFallback => &mut now.stored_fallback,
    };
    *at = at.saturating_add(1);
    paths.set(now);
  });
}

/// This thread's changeset paths since the last call, begun again at zero.
pub fn take_changeset_paths() -> ChangesetPaths {
  CHANGESET_PATHS.with(|paths| paths.replace(ChangesetPaths::default()))
}

/// How a fetch's walk sent a manifest (main's churn at fed0b8164: a 57k clone's manifests made whole; main's ruling of
/// 2026-11-25: send the delta the store keeps): a thread's counts drained by its server a turn at a time
/// ([`take_manifest_paths`]).
#[derive(Clone, Copy, Debug)]
enum ManifestPath {
  /// At hand: as the delta its row keeps on a manifest already sent or held common by the client.
  AtHandDelta,
  /// At hand: whole (the first sent with no held base, a whole row, or a delta on an absent base), lent or rebuilt.
  AtHandWhole,
  /// Let go: as the delta the changeset store keeps on the manifest sent before it.
  StoredDelta,
  /// Let go: as the delta the changeset store keeps on a parent sent earlier in this changegroup (a merge's p1, the
  /// client's own base).
  StoredParentDelta,
  /// Let go: as the whole the changeset store keeps.
  StoredWhole,
  /// Let go: whole, its text made by the store, its stored delta resting on another manifest.
  StoredFallback,
}

/// How a fetch's walk sent each manifest, on this thread since the last [`take_manifest_paths`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ManifestPaths {
  /// At hand, as its delta.
  pub at_hand_delta: u64,
  /// At hand, whole.
  pub at_hand_whole: u64,
  /// Let go, as the delta the store keeps.
  pub stored_delta: u64,
  /// Let go, as the delta the store keeps on a parent sent earlier.
  pub stored_parent_delta: u64,
  /// Let go, as the whole the store keeps.
  pub stored_whole: u64,
  /// Let go, whole from a text the store made.
  pub stored_fallback: u64,
}

std::thread_local! {
  /// This thread's [`ManifestPaths`].
  static MANIFEST_PATHS: core::cell::Cell<ManifestPaths> = const {
    core::cell::Cell::new(ManifestPaths {
      at_hand_delta: 0,
      at_hand_whole: 0,
      stored_delta: 0,
      stored_parent_delta: 0,
      stored_whole: 0,
      stored_fallback: 0,
    })
  };
}

/// Counts one manifest's path.
fn count_manifest_path(path: ManifestPath) {
  MANIFEST_PATHS.with(|paths| {
    let mut now = paths.get();
    let at = match path {
      ManifestPath::AtHandDelta => &mut now.at_hand_delta,
      ManifestPath::AtHandWhole => &mut now.at_hand_whole,
      ManifestPath::StoredDelta => &mut now.stored_delta,
      ManifestPath::StoredParentDelta => &mut now.stored_parent_delta,
      ManifestPath::StoredWhole => &mut now.stored_whole,
      ManifestPath::StoredFallback => &mut now.stored_fallback,
    };
    *at = at.saturating_add(1);
    paths.set(now);
  });
}

/// This thread's manifest paths since the last call, begun again at zero.
pub fn take_manifest_paths() -> ManifestPaths {
  MANIFEST_PATHS.with(|paths| paths.replace(ManifestPaths::default()))
}

/// A boolean argument as 7.2 reads one: `default` where absent, false for `0` or nothing, true otherwise.
fn flag(value: Option<&[u8]>, default: bool) -> bool {
  value.map_or(default, |value| !value.is_empty() && value != FALSE)
}

/// The client's bundle2 capabilities: every `bundle2=` bundle capability's blob, unquoted and joined line after line,
/// so a later one's capability replaces an earlier one's as 7.2's `update` replaces it. A client that names no bundle
/// capability starting `HG2` asks for a bundle1, which is refused.
fn bundle2_capabilities<'b>(
  bundlecaps: &[u8],
  admission: &mut Admission,
  unquoted: &'b mut Vec<u8>,
) -> Result<Bundle2Capabilities<'b>, Refusal> {
  let items = || bundlecaps.split(|byte| *byte == COMMA);
  if !items().any(|item| item.starts_with(BUNDLE2_REQUESTED)) {
    return Err(Refusal::NoBundle2);
  }
  let blobs = || items().filter_map(|item| item.strip_prefix(BUNDLE2_CAPABILITY));
  let mut length = Measure(0);
  for blob in blobs() {
    quote::unquote(blob, &mut length);
    length.put(&[NEWLINE]);
  }
  admission.charge(length.0)?;
  let mut joined = Vec::with_capacity(usize::try_from(length.0).unwrap_or(0));
  for blob in blobs() {
    quote::unquote(blob, &mut joined);
    joined.push(NEWLINE);
  }
  Ok(capabilities::decode_bundle2(&joined, admission, unquoted)?)
}

/// Whether the client's bundle2 capability `name` holds `value` (or exists, for `None`).
fn offers(caps: &Bundle2Capabilities<'_>, name: &[u8], value: Option<&[u8]>) -> bool {
  caps
    .get(name)
    .is_some_and(|values| value.is_none_or(|value| values.contains(&value)))
}

/// The `CHANGEGROUP` part where it is asked (sent unless `cg` is false) and the client named bundle2 capabilities:
/// the version first, then none where nothing is missing; else its header (the version and the count of changesets),
/// its payload made a step at a time ([`Walk`]).
fn changegroup_part(
  outgoing: &Outgoing,
  cg: Option<&[u8]>,
  caps: &Bundle2Capabilities<'_>,
) -> Result<Option<Built>, Refusal> {
  if !flag(cg, true) || caps.iter().next().is_none() {
    return Ok(None);
  }
  let (name, _) = changegroup_version(caps)?;
  if outgoing.missing.is_empty() {
    return Ok(None);
  }
  Ok(Some(Built {
    kind: b"CHANGEGROUP",
    mandatory: vec![(&b"version"[..], name.to_vec())],
    advisory: vec![(
      &b"nbchanges"[..],
      outgoing.missing.len().to_string().into_bytes(),
    )],
    payload: Vec::new(),
  }))
}

/// The changegroup version the client and this server share ([`changegroup_version`]'s).
fn version_of(caps: &Bundle2Capabilities<'_>) -> Result<Version, Refusal> {
  changegroup_version(caps).map(|(_, version)| version)
}

/// The highest served changegroup version the client lists.
fn changegroup_version(
  caps: &Bundle2Capabilities<'_>,
) -> Result<(&'static [u8], Version), Refusal> {
  let name = SERVED_VERSIONS
    .into_iter()
    .rev()
    .find(|version| offers(caps, b"changegroup", Some(*version)))
    .ok_or_else(no_common_version)?;
  let version = Version::from_name(name).map_err(|_| no_common_version())?;
  Ok((name, version))
}

/// The refusal of a client that lists no served changegroup version.
fn no_common_version() -> Refusal {
  Refusal::NoCommonExchange {
    what: "changegroup version",
  }
}

/// A `LISTKEYS` part for each namespace asked: the argument split at every comma, as 7.2 splits a `csv` argument, so
/// an empty item is a namespace too, one that lists nothing.
fn listkeys_parts(
  store: &impl Store,
  listkeys: Option<&[u8]>,
  admission: &mut Admission,
  parts: &mut Vec<Built>,
) -> Result<(), Refusal> {
  for namespace in listkeys
    .into_iter()
    .flat_map(|list| list.split(|byte| *byte == COMMA))
  {
    admission.charge_items::<Built>(1)?;
    admission.charge(to_u64(namespace.len()))?;
    let mut payload = Vec::new();
    pull::listkeys(store, namespace, admission, &mut payload)?;
    parts.push(Built {
      kind: b"LISTKEYS",
      mandatory: vec![(&b"namespace"[..], namespace.to_vec())],
      advisory: Vec::new(),
      payload,
    });
  }
  Ok(())
}

/// The `BOOKMARKS` part, none where the repository has no bookmark the served view holds.
fn bookmarks_part(
  store: &impl Store,
  caps: &Bundle2Capabilities<'_>,
  admission: &mut Admission,
) -> Result<Option<Built>, Refusal> {
  if !offers(caps, b"bookmarks", None) {
    return Err(Refusal::NoCommonExchange { what: "bookmarks" });
  }
  let entries = pull::bookmark_entries(store, admission)?;
  let len = bookmarks::encoded_len(&entries).map_err(|_| unencodable("a bookmark"))?;
  admission.charge(len)?;
  let mut payload = Vec::new();
  bookmarks::encode(&entries, &mut payload).map_err(|_| unencodable("a bookmark"))?;
  Ok((!payload.is_empty()).then_some(Built {
    kind: b"BOOKMARKS",
    mandatory: Vec::new(),
    advisory: Vec::new(),
    payload,
  }))
}

/// The `PHASE-HEADS` part for `heads`.
fn phases_part(
  store: &impl Store,
  heads: &[Rev],
  caps: &Bundle2Capabilities<'_>,
  admission: &mut Admission,
) -> Result<Built, Refusal> {
  if !offers(caps, b"phases", Some(b"heads")) {
    return Err(Refusal::NoCommonExchange { what: "phases" });
  }
  let entries = pull::phase_heads(store, heads, admission)?;
  admission.charge(phases::encoded_len(&entries))?;
  let mut payload = Vec::new();
  phases::encode(&entries, &mut payload);
  Ok(Built {
    kind: b"PHASE-HEADS",
    mandatory: Vec::new(),
    advisory: Vec::new(),
    payload,
  })
}

/// The `OBSMARKERS` part: the markers relevant to the heads' ancestors in the newest format both read, each written
/// from 7.2's tuple of it, whatever format it was received in (`encodemarkers`); none where there are none.
fn markers_part(
  store: &impl Store,
  heads: &[Rev],
  caps: &Bundle2Capabilities<'_>,
  admission: &mut Admission,
) -> Result<Option<Built>, Refusal> {
  let markers = relevant_markers(store, heads, admission)?;
  if markers.is_empty() {
    return Ok(None);
  }
  let format = MARKER_FORMATS
    .into_iter()
    .find(|(name, _)| offers(caps, b"obsmarkers", Some(*name)))
    .map(|(_, format)| format)
    .ok_or(Refusal::NoCommonExchange {
      what: "obsolescence marker format",
    })?;
  let mut len = 1_u64;
  for marker in &markers {
    len = len.saturating_add(
      marker
        .marker_len(format)
        .map_err(|_| unencodable("a marker"))?,
    );
  }
  admission.charge(len)?;
  let mut payload = Vec::with_capacity(usize::try_from(len).unwrap_or_default());
  payload.push(obsmarkers::header(format));
  for marker in &markers {
    marker
      .encode_marker(format, &mut payload)
      .map_err(|_| unencodable("a marker"))?;
  }
  Ok(Some(Built {
    kind: b"OBSMARKERS",
    mandatory: Vec::new(),
    advisory: Vec::new(),
    payload,
  }))
}

/// An encoder's refusal of what the store holds.
fn unencodable(what: &'static str) -> Refusal {
  Refusal::Unencodable { what }
}

/// A built part's header as part `id` of the stream.
fn built_part(built: &Built, id: u32) -> Part<'_> {
  let params = built
    .mandatory
    .iter()
    .chain(&built.advisory)
    .map(|(key, value)| Param {
      key,
      value: value.as_slice(),
    })
    .collect();
  Part {
    kind: built.kind,
    id,
    params,
    mandatory_params: built.mandatory.len(),
    depth: 0,
  }
}

/// The parts after the changegroup, numbered from `first`, and the stream's end, their length charged before they are
/// written.
fn frame_after(parts: &[Built], first: u32, admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
  // Format: a payload chunk's length is a signed 32-bit field, so a chunk holds at most `i32::MAX` bytes.
  let largest = usize::try_from(i32::MAX).unwrap_or(usize::MAX);
  let mut stream = Bundle2 {
    params: Vec::new(),
    parts: Vec::with_capacity(parts.len()),
    events: Vec::new(),
  };
  for (index, built) in parts.iter().enumerate() {
    let id = first.saturating_add(u32::try_from(index).unwrap_or(u32::MAX));
    stream.parts.push(built_part(built, id));
    stream.events.push(Event::Open(index));
    stream
      .events
      .extend(built.payload.chunks(largest).map(Event::Chunk));
    stream.events.push(Event::Close);
  }
  let len = stream.encoded_len().map_err(|_| unencodable("a part"))?;
  admission.charge(len)?;
  let mut out = Vec::new();
  stream
    .encode_parts(&mut out)
    .map_err(|_| unencodable("a part"))?;
  Ok(out)
}

/// Whether a fetch of `outgoing` is walked by its links ([`Walk::begin`]): a clone of every head, the client holding
/// nothing (no common revision) and the view serving every changeset, so every changeset is missing and every manifest
/// and file revision is sent: the walk visits what it sends. Any fetch whose client holds something is made from the
/// changesets it lacks ([`Named`]), so a pull of one changeset costs what it sends, never a walk of every
/// row of the history for its links (goal 93 perf: a one-changeset pull of Mercurial's history took 4.2 s by the
/// walk). Decided from the fetch's own counts, nothing walked.
fn by_links(store: &impl Store, outgoing: &Outgoing) -> bool {
  outgoing.common.is_empty()
    && store.serves_every_changeset()
    && outgoing.missing.len() == u64::from(store.count())
}

/// Runs `walk` to completion against one shared `admission`, charging retained tables directly to
/// `admission` and reclaiming optional caches before refusing `PastAdmission`.
fn drive_whole_walk(
  walk: &mut Walk,
  store: &impl Store,
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  walk.share_table_budget();
  let mut out = Vec::new();
  loop {
    match walk.step(store, admission, &mut out) {
      Ok(true) => {
        if walk.wants().is_some() {
          return Err(unanswered());
        }
      }
      Ok(false) => return Ok(out),
      Err(Refusal::PastAdmission(past)) => {
        if !walk.reclaim_table_budget(store, admission)? {
          return Err(Refusal::PastAdmission(past));
        }
      }
      Err(refused) => return Err(refused),
    }
  }
}

/// The changegroup of `outgoing` in `version`, its payload whole: [`Walk`]'s steps at once.
pub fn changegroup(
  store: &impl Store,
  outgoing: &Outgoing,
  version: Version,
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  let mut walk = Walk::begin(store, outgoing, version, admission)?;
  drive_whole_walk(&mut walk, store, admission)
}

/// The changegroup of `outgoing` in `version` made by the changesets that name each revision ([`Named`]),
/// whatever the fetch, its payload whole: the two walks' oracle.
#[cfg(test)]
pub(crate) fn named_changegroup_whole(
  store: &impl Store,
  outgoing: &Outgoing,
  version: Version,
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  let mut walk = Walk::begun(store, outgoing, version, admission, false)?;
  drive_whole_walk(&mut walk, store, admission)
}

/// The refusal of a whole answer whose walk asks the changeset store between steps, which only an edge answering a step
/// at a time can ask ([`Store::stored_now`]).
fn unanswered() -> Refusal {
  Refusal::Store {
    what: "a file revision read from the changeset store between steps",
  }
}

/// Where a changegroup's walk stands (A-745).
#[derive(Clone, Debug, PartialEq, Eq)]
enum At {
  /// The changelog's group, from this served revision.
  Changelog(Rev),
  /// The manifest log, from this position; the position and node of the manifest this answer sent
  /// last when streaming resident manifests at hand.
  Manifests(u64, Option<(u64, Node)>),
  /// The file logs; `open` is the path whose group header is currently open.
  Files {
    /// The path whose group is open.
    open: Option<Vec<u8>>,
  },
}

/// Sequentially populated log node table charged to a walk's [`Admission`] budget; once the budget
/// is reached it stops growing and callers fall back cleanly to [`Store`] point lookups.
#[derive(Debug, Default)]
struct BoundedNodes {
  /// Revision nodes indexed by log position.
  nodes: Vec<Node>,
  /// Bytes currently charged to the walk's table budget.
  charged: u64,
}

impl BoundedNodes {
  /// Returns the cached node at `idx`, if recorded.
  fn get(&self, idx: usize) -> Option<Node> {
    self.nodes.get(idx).copied()
  }

  /// Appends `node` when arriving in dense order and within `budget`.
  fn note(&mut self, position: u64, node: Node, budget: &mut Admission) {
    if usize::try_from(position).ok() == Some(self.nodes.len())
      && budget.charge_items::<Node>(1).is_ok()
    {
      self.nodes.push(node);
      self.charged = self
        .charged
        .saturating_add(to_u64(core::mem::size_of::<Node>()));
    }
  }

  /// Drops all cached nodes and returns their charged bytes to `budget`.
  fn clear(&mut self, budget: &mut Admission) {
    self.nodes = Vec::new();
    budget.give_back(core::mem::take(&mut self.charged));
  }
}

/// Bounded map of emitted revision text identities (`[u8; 32] -> V`), charged to a walk's
/// [`Admission`] budget with FIFO eviction (`insert_bounded`) and clean `Want::Texts` whole-text
/// fallback on evicted bases across changesets, manifests, and files uniformly.
#[derive(Debug)]
struct BoundedSent<V> {
  /// Emitted text identity -> revision value.
  map: HashMap<[u8; 32], V>,
  /// Insertion order for FIFO eviction when used as a bounded cache.
  order: std::collections::VecDeque<[u8; 32]>,
  /// Bytes currently charged to the walk's table budget.
  charged: u64,
}

impl<V> Default for BoundedSent<V> {
  fn default() -> Self {
    Self {
      map: HashMap::new(),
      order: std::collections::VecDeque::new(),
      charged: 0,
    }
  }
}

impl<V> BoundedSent<V> {
  /// Derived: byte cost of one entry with its FIFO eviction key.
  fn fifo_entry_bytes() -> u64 {
    to_u64(core::mem::size_of::<([u8; 32], V)>().saturating_add(core::mem::size_of::<[u8; 32]>()))
  }

  /// Looks up a previously emitted text identity.
  fn get(&self, key: &[u8; 32]) -> Option<&V> {
    self.map.get(key)
  }

  /// Inserts `(key, value)` charging `budget`, evicting the oldest entry if `budget` is full.
  fn insert_bounded(&mut self, key: [u8; 32], value: V, budget: &mut Admission) {
    if let Some(slot) = self.map.get_mut(&key) {
      *slot = value;
      return;
    }
    let bytes = Self::fifo_entry_bytes();
    if budget.charge(bytes).is_ok() {
      self.map.insert(key, value);
      self.order.push_back(key);
      self.charged = self.charged.saturating_add(bytes);
      return;
    }
    if let Some(oldest) = self.order.pop_front() {
      self.map.remove(&oldest);
      self.map.insert(key, value);
      self.order.push_back(key);
    }
  }

  /// Clears all entries, frees heap storage, and returns charged bytes to `budget`.
  fn clear(&mut self, budget: &mut Admission) {
    self.map = HashMap::new();
    self.order = std::collections::VecDeque::new();
    budget.give_back(core::mem::take(&mut self.charged));
  }
}

/// Pending whole-text fallback for the front `files.ahead` revision when its stored delta base was
/// evicted from `files.sent` (or absent from this answer).
#[derive(Debug, Default)]
enum FileWhole {
  /// No whole-text fallback in progress.
  #[default]
  Idle,
  /// Resolving the front file revision's true BLAKE3 [`crate::render::StoredRevision`] via
  /// `Want::Rows` while preserving its synthetic `sent_key` (`file_locator_key`) so `files.sent`
  /// and `file_last` stay in locator key space without cascading fallbacks.
  FetchingRow {
    /// Synthetic locator key to record in `files.sent` / `file_last` once emitted.
    sent_key: [u8; 32],
  },
  /// True BLAKE3 `text_id` resolved for `Want::Texts` without mutating `front.row` or pairing
  /// `real_row.place` with stale `front.chunk`.
  Resolved {
    /// True BLAKE3 text id to request via `Want::Texts`.
    text_id: [u8; 32],
    /// Key to record in `files.sent` / `file_last` once emitted.
    sent_key: [u8; 32],
  },
  /// Asked `Want::Texts` bounded by `most`, waiting for `Given::Texts` or `Given::TextsPast`.
  Asking {
    /// Byte bound sent in `Want::Texts`.
    most: u64,
    /// True BLAKE3 text id requested (retained for retry on `Given::TextsPast`).
    text_id: [u8; 32],
    /// Key to record in `files.sent` / `file_last` once emitted.
    sent_key: [u8; 32],
  },
  /// Store replied `Given::TextsPast` at `left`; refused while `room.left() <= left`, retried when
  /// a later turn supplies `room.left() > left`.
  Past {
    /// Byte bound the store reported exceeded.
    left: u64,
    /// True BLAKE3 text id to retry once `room.left() > left`.
    text_id: [u8; 32],
    /// Key to record in `files.sent` / `file_last` once emitted.
    sent_key: [u8; 32],
  },
  /// Rebuilt whole text returned by the store, ready to emit atomically under `sent_key`.
  Ready {
    /// Full reconstructed file revision bytes.
    text: Vec<u8>,
    /// Key to record in `files.sent` / `file_last` once emitted.
    sent_key: [u8; 32],
  },
}

/// A changegroup made a unit at a time from what the store holds (A-745; 7.2's `cgpacker` with its
/// link-revision fast path, `fastpathlinkrev`): the missing changesets oldest first; the manifest
/// log in its order, each revision whose link is a missing changeset, linked to it; then each file
/// log in its path's order, each revision whose link is a missing changeset. Across changesets,
/// manifests and files uniformly, stored deltas whose base was already sent in this changegroup
/// travel as deltas directly (versions 02 and 03 name each delta's base), falling back to full text
/// against the null base (`mdiff.trivialdiffheader`) only when the base is absent. Index metadata is
/// scanned in contiguous batches ([`Store::changelog_batch_from`], [`Store::manifest_batch_from`],
/// [`Store::file_batch_from`]) so parent and link nodes resolve in O(1) without per-revision point
/// lookups, and every retained lookup/delta table is charged against `table_budget` (derived from
/// the caller's request [`Admission`]).
#[derive(Debug)]
pub struct Walk {
  /// The changesets the client lacks.
  missing: pull::Ranges,
  /// The version written.
  version: Version,
  /// Where the walk stands; none once the changegroup's end is written.
  at: Option<At>,
  /// A fetch the links cannot walk, walked by the changesets that name each revision ([`Named`]),
  /// until its file section ([`Walk::pull`]).
  named: Option<Named>,
  /// Cross-turn memory budget governing all retained lookup and delta-base tables when stepped
  /// with independent per-turn rooms; `None` in whole [`getbundle`]/[`changegroup`] calls where
  /// tables charge the caller's single shared `Admission` directly.
  table_budget: Option<Admission>,
  /// Served changelog nodes indexed by served `Rev`, populated sequentially as the changelog is
  /// scanned for O(1) parent and link resolution in manifests and files.
  changelog_nodes: BoundedNodes,
  /// Buffered sequential scan of served changelog rows ahead of the walk.
  changelog_scan: std::collections::VecDeque<ChangelogEntry>,
  /// Next served revision to request from [`Store::changelog_batch_from`].
  changelog_next: Rev,
  /// Whether [`Store::changelog_batch_from`] reached the end of the served changelog.
  changelog_done: bool,
  /// Whether the changelog walk is currently serving resident texts directly from the content store.
  changesets_resident: bool,
  /// Let-go changesets read ahead of their steps from the changeset store; `sent` records
  /// `(changeset_node, manifest_node)` so stored-delta changesets verify manifests without extra reads.
  changesets: Files<(Node, Node)>,
  /// Whether `changesets.sent` and `changeset_last` are keyed by deterministic changelog-position
  /// locator keys (bypassing per-revision `Index::get` in `Want::Rows`).
  changelog_locator_mode: bool,
  /// Last changeset emitted in `At::Changelog`, by `(text_id, changeset_node, manifest_node)`:
  /// matches consecutive stored deltas in O(1) even when `table_budget` is zero.
  changeset_last: Option<([u8; 32], Node, Node)>,
  /// Changeset whose stored delta base was absent from this changegroup: `(rev, row_text_id)`
  /// rebuilt whole via [`LogTexts`].
  changeset_whole: Option<(Rev, [u8; 32])>,
  /// Changesets emitted as stored deltas (non-vacuity counter).
  changeset_deltas: u64,
  /// Non-null manifest nodes named by emitted changesets, verified present in the manifest log
  /// without per-changeset `Index::get` (falling back to inline `holds_manifest` if `table_budget` fills).
  needed_manifests: HashSet<Node>,
  /// Bytes currently charged to `table_budget` for `needed_manifests`.
  needed_manifests_charged: u64,
  /// Manifest nodes indexed by manifest log position for O(1) parent resolution.
  manifest_nodes: BoundedNodes,
  /// Buffered sequential scan of manifest log rows ahead of the walk.
  manifest_scan: std::collections::VecDeque<LogRowEntry>,
  /// Next manifest log position to request from [`Store::manifest_batch_from`].
  manifest_next: u64,
  /// Whether [`Store::manifest_batch_from`] reached the end of the manifest log.
  manifest_done: bool,
  /// Whether the manifest walk is currently serving resident texts/deltas from the content store.
  manifests_resident: bool,
  /// Let-go manifests read ahead of their steps from the changeset store.
  manifests: Files<Node>,
  /// Whether `manifests.sent` and `manifest_last` are keyed by deterministic manifest-position
  /// locator keys (LR-1: `Store::manifest_sized_locators` bypassing `Want::Rows`).
  manifest_locator_mode: bool,
  /// The manifest this answer sent last, by its text's identity and node: distinguishes
  /// `StoredDelta` (consecutive) from `StoredParentDelta` (earlier base in `manifests.sent`).
  manifest_last: Option<([u8; 32], Node)>,
  /// Manifest whose stored delta base was absent from this changegroup: rebuilt whole via
  /// [`LogTexts`].
  manifest_whole: Option<u64>,
  /// Manifests emitted as stored deltas (non-vacuity counter).
  manifest_deltas: u64,
  /// Buffered sequential scan of file log groups ahead of `ask_file_rows`.
  file_groups: std::collections::VecDeque<(Vec<u8>, std::collections::VecDeque<LogRowEntry>)>,
  /// Cursor `(path, next_position)` for the next [`Store::file_batch_from`] scan.
  file_next: (Vec<u8>, u64),
  /// Whether [`Store::file_batch_from`] reached the end of all file logs.
  file_done: bool,
  /// Path currently tracked by `file_log_nodes`.
  file_log_path: Vec<u8>,
  /// Revision nodes of `file_log_path` indexed by log position for O(1) parent resolution.
  file_log_nodes: BoundedNodes,
  /// The file revisions read from the changeset store ahead of their steps ([`Ahead`]).
  files: Files<Node>,
  /// Whether `files.sent` and `file_last` are keyed by deterministic `(log_number, position)`
  /// locator keys (bypassing per-revision `Index::get` in `Want::Rows`).
  file_locator_mode: bool,
  /// Last file revision emitted in the currently open file group, by `(text_id, node)`: matches
  /// consecutive stored deltas in O(1) even when `table_budget` is zero.
  file_last: Option<([u8; 32], Node)>,
  /// Pending whole-text fallback for the front `files.ahead` item when its stored base was
  /// evicted from `files.sent` (or absent from this answer).
  file_whole: FileWhole,
  /// Link-walked file revisions emitted whole via `FileWhole` (non-vacuity counter).
  files_whole_sent: u64,
  /// A pull's file section, once its changelog and manifests are written ([`Pull`]).
  pull: Option<Pull>,
  /// The changelog's and the manifests' texts rebuilt whole by the changeset store ([`LogTexts`]).
  logs: LogTexts,
  /// Reused revlog-chunk decoder (`DCtx` + bounded scratch buffer) shared across every stored chunk.
  decoder: ChunkDecoder,
  /// Pipelined compressed chunk batch cap set by the server's live turn pacer (`None` unpaced).
  chunk_batch_cap: Option<u64>,
  /// Persistent cache of `b'P'` payload ids across sequential `b'S'` locator scans in this walk.
  payload_cache: BTreeMap<u32, crate::index::PayloadId>,
  /// Last resolved file `(path, log_number)` cached across batches spanning the same file log.
  last_file_log_number: Option<(Vec<u8>, u32)>,
}

/// One revision queued to be read from the changeset store ahead of its emission step.
#[derive(Clone, Debug)]
struct AskedItem {
  /// Its position in its log (`Rev` for changelog, log position for manifest/file).
  position: u64,
  /// Its node.
  node: Node,
  /// Pre-resolved `(parents, link, flags)` when scanned from an indexed batch, or `None` when
  /// deferred to [`Store::manifest_entry`] / [`Store::file_entry`].
  meta: Option<([Node; 2], Node, u16)>,
}

/// The revisions whose rows are asked: each log's path and its queued items in the walk's order.
type AskedRows = Vec<(Vec<u8>, Vec<AskedItem>)>;

/// One queued file revision paired with its pre-resolved `b'S'` sized-locator row.
type AskedStoredRevision = (AskedItem, crate::render::StoredRevision);

/// One file log's path paired with its pre-resolved `b'S'` locator rows.
type LocatorFileGroup = (Vec<u8>, Vec<AskedStoredRevision>);

/// Pre-resolved `b'S'` locators for the front `file_groups` slice: `(log_number, consumed_rows, locators)`.
type PeekedFileLocators = (u32, usize, Vec<(crate::render::StoredPlace, u32)>);

/// Compact FIFO log path table owned by [`Files`] so [`Ahead`] stores a `u32` handle instead of
/// cloning `Vec<u8>` per revision (~270k heap allocations eliminated across a full clone).
#[derive(Debug, Default)]
struct PathTable {
  base: u32,
  entries: std::collections::VecDeque<Box<[u8]>>,
}

impl PathTable {
  fn intern_push(&mut self, path: Vec<u8>) -> Option<u32> {
    if let Some(last) = self.entries.back()
      && &**last == path.as_slice()
    {
      let offset = u32::try_from(self.entries.len().checked_sub(1)?).ok()?;
      return self.base.checked_add(offset);
    }
    self.entries.push_back(path.into_boxed_slice());
    let offset = u32::try_from(self.entries.len().checked_sub(1)?).ok()?;
    self.base.checked_add(offset)
  }

  fn get(&self, id: u32) -> Option<&[u8]> {
    let idx = usize::try_from(id.checked_sub(self.base)?).ok()?;
    self.entries.get(idx).map(|entry| &**entry)
  }

  fn clear(&mut self) {
    self.entries.clear();
    self.base = 0;
  }

  fn retire_before(&mut self, live_min: Option<u32>) {
    let Some(min_id) = live_min else {
      self.clear();
      return;
    };
    while self.base < min_id && !self.entries.is_empty() {
      let _ = self.entries.pop_front();
      self.base = self.base.saturating_add(1);
    }
  }
}

/// Chunk storage reference held on each [`Ahead`] revision without per-chunk `Vec<u8>` allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChunkRef {
  #[default]
  None,
  Stored {
    batch_id: u64,
    index: usize,
  },
  Decoded {
    batch_id: u64,
    index: usize,
  },
}

impl ChunkRef {
  fn is_none(self) -> bool {
    matches!(self, Self::None)
  }

  fn batch_id(self) -> Option<u64> {
    match self {
      Self::None => None,
      Self::Stored { batch_id, .. } | Self::Decoded { batch_id, .. } => Some(batch_id),
    }
  }
}

/// Backing payload of one chunk batch held by [`Files`].
#[derive(Debug)]
enum ChunkBatchPayload {
  Stored(crate::render::FlatChunks),
  StoredVecs(Vec<Vec<u8>>),
  Decoded(DecodedChunkBatch),
  /// Partially decoded batch: `Ready`/`Refused` items resolve from `decoded`, while `Deferred`
  /// (and larger-admission retried `PastAdmission`) items resolve from `stored`. When `exhausted`
  /// holds (last decode wave made zero `Ready` progress or completed fewer items than deferred),
  /// remaining deferred chunks fall straight to paced inline decode (eliminating O(N^2) parallel
  /// re-dispatch).
  Partial {
    decoded: DecodedChunkBatch,
    stored: crate::render::FlatChunks,
    exhausted: bool,
  },
  /// Batch moved out via [`Files::take_decode_batch`] awaiting a matching [`DecodedChunkBatch`] of
  /// exactly `ranges.len()` entries; keeps `ranges` so deferred tails reconstruct [`FlatChunks`]
  /// without cloning offsets.
  InFlight {
    ranges: Vec<core::ops::Range<u32>>,
  },
}

/// One live chunk batch referenced by one or more [`Ahead`] items in [`Files`].
#[derive(Debug)]
struct ChunkBatchBuf {
  id: u64,
  payload: ChunkBatchPayload,
  live: usize,
}

/// Read-ahead state for stored revisions of one log family (changelog, manifest, or files): asks
/// [`crate::render::Want::Rows`] in bounded batches, then [`crate::render::Want::Chunks`], and
/// tracks previously emitted text identities in a bounded table (`sent`) so any later revision
/// whose stored delta base is already on the client travels directly as a stored delta.
#[derive(Debug)]
struct Files<V = Node> {
  /// What the next step asks of the store.
  want: Option<crate::render::Want>,
  /// The revisions whose rows are asked, each log's path and its items in the walk's order.
  asked: AskedRows,
  /// Indexed path table shared by `ahead` entries (eliminating per-revision `Vec<u8>` clones).
  paths: PathTable,
  /// Flat chunk batches referenced by `ahead` entries (retired as soon as `live == 0`).
  chunk_batches: std::collections::VecDeque<ChunkBatchBuf>,
  /// Next batch id for `chunk_batches`.
  next_batch_id: u64,
  /// The revisions read ahead, in the walk's order.
  ahead: std::collections::VecDeque<Ahead>,
  /// How many `ahead` items with `row.is_some() && chunk.is_none()` currently have chunks in flight.
  chunks_asked: usize,
  /// How many `ahead` items with `row.is_some()` still have `chunk.is_none()` (unfetched).
  unfetched: usize,
  /// Whether a missing stored row is tolerated (true for changelog/manifest so unlanded resident
  /// revisions fall back cleanly to the content store; false for files where every row must exist).
  allow_missing_row: bool,
  /// A revision the store keeps no row of (or a short answer): refused at the next step.
  unkept: bool,
  /// The open group's emitted texts by identity -> value, bounded by the walk's table budget.
  sent: BoundedSent<V>,
  /// The revisions sent as the store keeps them.
  stored: u64,
  /// Byte bound for compressed revlog chunk batches (`place.chunk == true`) asked immediately
  /// after rows arrive.
  room: u64,
  /// Tighter byte bound applied only when an unfetched place stores raw uncompressed text
  /// (`place.chunk == false`), `0` when equal to `room` (LR-4: lifts the 94 KiB clamp on
  /// compressed revlog chunk batches while preserving raw whole-text step bounds).
  raw_room: u64,
}

impl<V> Default for Files<V> {
  fn default() -> Self {
    Files {
      want: None,
      asked: Vec::new(),
      paths: PathTable::default(),
      chunk_batches: std::collections::VecDeque::new(),
      next_batch_id: 0,
      ahead: std::collections::VecDeque::new(),
      chunks_asked: 0,
      unfetched: 0,
      allow_missing_row: false,
      unkept: false,
      sent: BoundedSent::default(),
      stored: 0,
      room: 0,
      raw_room: 0,
    }
  }
}

impl<V> Files<V> {
  /// Empty read-ahead queue configured for whether missing rows fall back to resident storage.
  fn new(allow_missing_row: bool) -> Files<V> {
    Files {
      allow_missing_row,
      ..Files::default()
    }
  }

  /// Clears every queued `ahead` revision alongside its path table and chunk batch buffers.
  fn clear_ahead(&mut self) {
    self.ahead.clear();
    self.paths.clear();
    self.chunk_batches.clear();
    self.chunks_asked = 0;
    self.unfetched = 0;
  }

  /// Pops the front `ahead` revision, releasing any exhausted chunk batch or retired path slot.
  fn pop_front_ahead(&mut self) {
    if let Some(popped) = self.ahead.pop_front() {
      if popped.row.is_some() && popped.chunk.is_none() {
        self.unfetched = self.unfetched.saturating_sub(1);
      }
      if let Some(batch_id) = popped.chunk.batch_id() {
        if let Some(batch) = self
          .chunk_batches
          .iter_mut()
          .find(|batch| batch.id == batch_id)
        {
          batch.live = batch.live.saturating_sub(1);
        }
        while self
          .chunk_batches
          .front()
          .is_some_and(|batch| batch.live == 0)
        {
          let _ = self.chunk_batches.pop_front();
        }
      }
    }
    let live_min = self.ahead.front().map(|ahead| ahead.path);
    self.paths.retire_before(live_min);
  }

  /// Borrows the log path of the front `ahead` entry without cloning.
  fn front_path(&self) -> Option<&[u8]> {
    let path_id = self.ahead.front()?.path;
    self.paths.get(path_id)
  }

  /// Borrows the stored or pre-decoded chunk payload of the front `ahead` entry without allocating.
  fn front_chunk(&self) -> Option<FrontChunk<'_>> {
    front_chunk_in(&self.ahead, &self.chunk_batches)
  }

  /// The changeset store's answer to [`Files::want`]: rows immediately ask chunks within `room`;
  /// chunks populate the matching front entries.
  fn give(&mut self, given: Given) {
    self.want = None;
    match given {
      Given::Rows(rows) => self.give_rows(rows),
      Given::Chunks(chunks) => self.give_chunks(chunks),
      Given::Texts(_) | Given::TextsPast => self.unkept = true,
    }
  }

  /// Records a [`Given::Rows`] batch and immediately issues [`Files::ask_chunks_capped`] when valid.
  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    let asked = core::mem::take(&mut self.asked);
    if rows.len() != asked.len() {
      self.unkept = true;
    }
    for ((path, items), log_rows) in asked.into_iter().zip(rows) {
      if log_rows.len() != items.len() {
        self.unkept = true;
      }
      let Some(path_id) = self.paths.intern_push(path) else {
        self.unkept = true;
        continue;
      };
      for (item, row) in items.into_iter().zip(log_rows) {
        if row.is_none() && !self.allow_missing_row {
          self.unkept = true;
          continue;
        }
        if row.is_some() {
          self.unfetched = self.unfetched.saturating_add(1);
        }
        self.ahead.push_back(Ahead {
          path: path_id,
          position: item.position,
          node: item.node,
          meta: item.meta,
          row,
          chunk: ChunkRef::None,
          locator_key: false,
        });
      }
    }
    if !self.unkept {
      self.ask_chunks_capped(self.room, self.raw_room);
    }
  }

  /// Appends sequential `b'S'` sized-locator rows directly into `ahead` (marking `locator_key =
  /// true`), issuing `Want::Chunks` immediately when `ask_now` holds or leaving `want = None` for
  /// async `ChunkPrefetch` overlap on proactive top-ups.
  fn append_locator_rows(&mut self, groups: Vec<LocatorFileGroup>, ask_now: bool) {
    for (path, entries) in groups {
      let Some(path_id) = self.paths.intern_push(path) else {
        self.unkept = true;
        continue;
      };
      for (item, row) in entries {
        self.unfetched = self.unfetched.saturating_add(1);
        self.ahead.push_back(Ahead {
          path: path_id,
          position: item.position,
          node: item.node,
          meta: item.meta,
          row: Some(row),
          chunk: ChunkRef::None,
          locator_key: true,
        });
      }
    }
    if ask_now && !self.unkept {
      self.ask_chunks_capped(self.room, self.raw_room);
    }
  }

  /// Attaches a [`Given::Chunks`] batch to the front `ahead` entries waiting for chunks.
  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    let asked = core::mem::take(&mut self.chunks_asked);
    let len = chunks.len();
    self.attach_chunk_batch(asked, len, ChunkBatchPayload::StoredVecs(chunks));
  }

  /// Attaches a [`Given::ChunksFlat`] batch to the front `ahead` entries waiting for chunks with
  /// zero per-chunk `Vec<u8>` allocations.
  fn give_chunks_flat(&mut self, chunks: crate::render::FlatChunks) {
    crate::render::record_flat_chunk_batch();
    let asked = core::mem::take(&mut self.chunks_asked);
    let len = chunks.len();
    self.attach_chunk_batch(asked, len, ChunkBatchPayload::Stored(chunks));
  }

  /// Attaches one chunk batch payload to the first `asked` waiting `ahead` entries.
  fn attach_chunk_batch(&mut self, asked: usize, len: usize, payload: ChunkBatchPayload) {
    if len != asked {
      self.unkept = true;
    }
    let batch_id = self.next_batch_id;
    self.next_batch_id = self.next_batch_id.saturating_add(1);
    let mut live = 0usize;
    for (index, ahead) in self
      .ahead
      .iter_mut()
      .filter(|ahead| ahead.row.is_some() && ahead.chunk.is_none())
      .take(asked.min(len))
      .enumerate()
    {
      ahead.chunk = ChunkRef::Stored { batch_id, index };
      live = live.saturating_add(1);
    }
    self.unfetched = self.unfetched.saturating_sub(live);
    if live > 0 {
      self.chunk_batches.push_back(ChunkBatchBuf {
        id: batch_id,
        payload,
        live,
      });
    }
  }

  /// Asks the store for the chunks of read-ahead revisions lacking theirs, applying `raw_room`
  /// (when non-zero) only to raw uncompressed text places (`place.chunk == false`) while allowing
  /// compressed revlog chunk batches (`place.chunk == true`) to fill up to `room.min(u32::MAX)`
  /// (LR-4).
  fn ask_chunks_capped(&mut self, room: u64, raw_room: u64) {
    let places = self.collect_unfetched_places(room, raw_room);
    if !places.is_empty() {
      self.chunks_asked = places.len();
      self.want = Some(crate::render::Want::Chunks { places });
    }
  }

  /// Peeks the next unfetched chunk batch while the current front chunk is already ready, bounded
  /// by `room.min(u32::MAX)` bytes, without mutating queue state.
  fn peek_next_chunks(&self, room: u64) -> Option<Vec<crate::render::StoredPlace>> {
    if self.want.is_some() || self.unkept {
      return None;
    }
    let front_ready = self
      .ahead
      .front()
      .is_some_and(|ahead| ahead.row.is_some() && !ahead.chunk.is_none());
    if !front_ready {
      return None;
    }
    let cap = if self.room > 0 {
      self.room.min(room)
    } else {
      room
    };
    let raw_cap = if self.raw_room > 0 {
      self.raw_room.min(cap)
    } else {
      0
    };
    let places = self.collect_unfetched_places(cap, raw_cap);
    (!places.is_empty()).then_some(places)
  }

  /// Collects unfetched `ahead` chunk places bounded by `room.min(u32::MAX)` bytes for compressed
  /// revlog chunks (`place.chunk == true`) and by `raw_room` (when non-zero) for raw text places.
  fn collect_unfetched_places(&self, room: u64, raw_room: u64) -> Vec<crate::render::StoredPlace> {
    let chunk_cap = room.min(u64::from(u32::MAX));
    let raw_cap = if raw_room > 0 {
      raw_room.min(chunk_cap)
    } else {
      chunk_cap
    };
    let mut batch_cap = chunk_cap;
    let mut places = Vec::new();
    let mut bytes = 0_u64;
    for ahead in &self.ahead {
      let (Some(row), true) = (ahead.row, ahead.chunk.is_none()) else {
        continue;
      };
      if !row.place.chunk {
        batch_cap = batch_cap.min(raw_cap);
      }
      if !places.is_empty() && bytes.saturating_add(row.place.len) > batch_cap {
        break;
      }
      bytes = bytes.saturating_add(row.place.len);
      places.push(row.place);
    }
    places
  }

  /// Finds the front chunk batch eligible for [`Files::take_decode_batch`]: either an undecoded
  /// `Stored` batch, or a `Partial` batch whose decoded prefix has been drained while deferred
  /// `Stored` entries remain live in `self.ahead`.
  fn next_decode_batch_pos(&self) -> Option<usize> {
    self
      .chunk_batches
      .iter()
      .position(|batch| match &batch.payload {
        ChunkBatchPayload::Stored(_) => true,
        ChunkBatchPayload::Partial { exhausted, .. } => {
          !*exhausted && has_live_stored_without_decoded(&self.ahead, batch.id)
        }
        _ => false,
      })
  }

  /// Extracts the front undecoded flat `ChunkBatchBuf` (or remaining deferred tail of a drained
  /// `Partial` batch) for off-shard or parallel [`decode_chunks_batch`] decompression (`W12-A2b`
  /// `BulkPool` seam), emitting zero-byte skipped specs for indices already consumed from
  /// `self.ahead` so index positions stay aligned with zero dead-byte decode/copy cost.
  fn take_decode_batch(
    &mut self,
    queue: DecodeQueue,
    budget: DecodeBudget,
    step_copy: crate::render::StepCopy,
  ) -> Option<PendingDecodeBatch> {
    let pos = self.next_decode_batch_pos()?;
    let batch_id = self.chunk_batches.get(pos)?.id;
    let live_mask = collect_live_mask(&self.ahead, batch_id);
    let batch = self.chunk_batches.get_mut(pos)?;
    let flat = take_flat_for_in_flight(&mut batch.payload)?;
    let specs = build_decode_specs(&flat.ranges, &live_mask, budget.per_chunk_max_bytes);
    batch.payload = ChunkBatchPayload::InFlight {
      ranges: flat.ranges,
    };
    Some(PendingDecodeBatch {
      tag: DecodeBatchTag { queue, batch_id },
      data: flat.data,
      specs,
      max_total_bytes: budget.batch_total_max_bytes.min(u64::from(u32::MAX)),
      step_copy,
    })
  }

  /// Installs a completed [`DecodedChunkBatch`] into its matching `InFlight` batch buffer,
  /// refusing (`self.unkept = true`) on missing target, non-`InFlight` state, mismatched length,
  /// or missing/out-of-bounds stored bytes for any [`DecodedOutcome::Deferred`] item.
  fn give_decoded_batch(&mut self, mut decoded: DecodedChunkBatch) {
    let batch_id = decoded.tag.batch_id;
    let Some(batch) = self
      .chunk_batches
      .iter_mut()
      .find(|batch| batch.id == batch_id)
    else {
      self.unkept = true;
      return;
    };
    let ChunkBatchPayload::InFlight { ranges } = &mut batch.payload else {
      self.unkept = true;
      return;
    };
    if decoded.results_len() != ranges.len() {
      self.unkept = true;
      return;
    }
    let stored_data = decoded.stored_data.take();
    let Some(opt_stored) = reconstruct_stored_flat(stored_data, ranges, &decoded) else {
      self.unkept = true;
      return;
    };
    let (ready_count, deferred_count) = count_ready_and_deferred(&decoded);
    let exhausted = ready_count == 0 || ready_count < deferred_count;
    fold_decoded_batch_stats(decoded.stats);
    update_ahead_after_decode(&mut self.ahead, batch_id, &decoded);
    batch.payload = match opt_stored {
      Some(stored) => ChunkBatchPayload::Partial {
        decoded,
        stored,
        exhausted,
      },
      None => ChunkBatchPayload::Decoded(decoded),
    };
  }
}

/// Whether `ahead` still holds live `ChunkRef::Stored` entries for `batch_id` and zero live
/// `ChunkRef::Decoded` entries (so a `Partial` batch's deferred tail can safely go `InFlight`).
fn has_live_stored_without_decoded(
  ahead: &std::collections::VecDeque<Ahead>,
  batch_id: u64,
) -> bool {
  let mut has_stored = false;
  for entry in ahead {
    match entry.chunk {
      ChunkRef::Stored { batch_id: id, .. } if id == batch_id => has_stored = true,
      ChunkRef::Decoded { batch_id: id, .. } if id == batch_id => return false,
      _ => {}
    }
  }
  has_stored
}

/// Moves the flat stored buffer out of `Stored` or `Partial` before installing `InFlight`.
fn take_flat_for_in_flight(payload: &mut ChunkBatchPayload) -> Option<crate::render::FlatChunks> {
  if !matches!(
    payload,
    ChunkBatchPayload::Stored(_) | ChunkBatchPayload::Partial { .. }
  ) {
    return None;
  }
  match core::mem::replace(payload, ChunkBatchPayload::InFlight { ranges: Vec::new() }) {
    ChunkBatchPayload::Stored(flat) | ChunkBatchPayload::Partial { stored: flat, .. } => Some(flat),
    _ => None,
  }
}

/// Counts non-empty `Ready` outcomes and `Deferred` outcomes in `decoded` to detect zero-progress
/// or high-expansion batches that should fall back to paced inline decode.
fn count_ready_and_deferred(decoded: &DecodedChunkBatch) -> (usize, usize) {
  let mut ready = 0_usize;
  let mut deferred = 0_usize;
  for outcome in decoded.outcomes() {
    match outcome {
      DecodedOutcome::Ready(range) if range.start < range.end => {
        ready = ready.saturating_add(1);
      }
      DecodedOutcome::Deferred => {
        deferred = deferred.saturating_add(1);
      }
      _ => {}
    }
  }
  (ready, deferred)
}

/// Validates and reconstructs [`crate::render::FlatChunks`] from returned `stored_data` and
/// `ranges`; returns `None` if any [`DecodedOutcome::Deferred`] item lacks valid stored bounds.
fn reconstruct_stored_flat(
  stored_data: Option<Vec<u8>>,
  ranges: &mut Vec<core::ops::Range<u32>>,
  decoded: &DecodedChunkBatch,
) -> Option<Option<crate::render::FlatChunks>> {
  let needs_stored = decoded
    .outcomes()
    .any(|outcome| matches!(outcome, DecodedOutcome::Deferred));
  let valid = stored_data
    .as_deref()
    .is_some_and(|bytes| stored_ranges_valid(bytes, ranges, decoded));
  if needs_stored && !valid {
    return None;
  }
  if valid && let Some(data) = stored_data {
    return Some(Some(crate::render::FlatChunks {
      data,
      ranges: core::mem::take(ranges),
    }));
  }
  Some(None)
}

/// Verifies every `Deferred` or `PastAdmission` index has an in-bounds range inside `data`.
fn stored_ranges_valid(
  data: &[u8],
  ranges: &[core::ops::Range<u32>],
  decoded: &DecodedChunkBatch,
) -> bool {
  ranges
    .iter()
    .zip(decoded.outcomes())
    .all(|(range, outcome)| {
      let uses_stored = matches!(
        outcome,
        DecodedOutcome::Deferred
          | DecodedOutcome::Refused(crate::revlog_chunk::DecodeRefused::PastAdmission(_))
      );
      !uses_stored
        || (range.start <= range.end
          && usize::try_from(range.end).is_ok_and(|end| end <= data.len()))
    })
}

/// Transitions completed `ChunkRef::Stored` entries in `ahead` to `ChunkRef::Decoded`, leaving
/// [`DecodedOutcome::Deferred`] entries as `ChunkRef::Stored` so they decode from `stored`.
fn update_ahead_after_decode(
  ahead: &mut std::collections::VecDeque<Ahead>,
  batch_id: u64,
  decoded: &DecodedChunkBatch,
) {
  for entry in ahead {
    if let ChunkRef::Stored {
      batch_id: id,
      index,
    } = entry.chunk
      && id == batch_id
      && !matches!(decoded.outcome(index), Some(DecodedOutcome::Deferred))
    {
      entry.chunk = ChunkRef::Decoded { batch_id, index };
    }
  }
}

/// Scans `ahead` for live entries referencing `batch_id`, returning `Some(is_chunk)` at live
/// indices and `None` at indices already consumed from `ahead`.
fn collect_live_mask(
  ahead: &std::collections::VecDeque<Ahead>,
  batch_id: u64,
) -> Vec<Option<bool>> {
  let mut live_mask = Vec::new();
  for entry in ahead {
    if let ChunkRef::Stored {
      batch_id: id,
      index,
    } = entry.chunk
      && id == batch_id
    {
      let is_chunk = entry.row.is_some_and(|row| row.place.chunk);
      if live_mask.len() <= index {
        live_mask.resize(index.saturating_add(1), None);
      }
      if let Some(slot) = live_mask.get_mut(index) {
        *slot = Some(is_chunk);
      }
    }
  }
  live_mask
}

/// Builds index-aligned [`DecodeChunkSpec`] items for `ranges`, substituting a zero-byte no-op
/// spec for indices already consumed before [`Files::take_decode_batch`].
fn build_decode_specs(
  ranges: &[core::ops::Range<u32>],
  live_mask: &[Option<bool>],
  per_chunk_max_bytes: u64,
) -> Vec<DecodeChunkSpec> {
  let mut specs = Vec::with_capacity(ranges.len());
  for (index, range) in ranges.iter().enumerate() {
    match live_mask.get(index).copied().flatten() {
      Some(is_chunk) => specs.push(DecodeChunkSpec {
        start: range.start,
        end: range.end,
        is_chunk,
        most: per_chunk_max_bytes,
      }),
      None => specs.push(DecodeChunkSpec {
        start: 0,
        end: 0,
        is_chunk: false,
        most: 0,
      }),
    }
  }
  specs
}

/// Resolves one decoded outcome at `index` inside `decoded` (and optional `stored` fallback).
fn front_decoded_in<'a>(
  decoded: &'a DecodedChunkBatch,
  stored: Option<&'a crate::render::FlatChunks>,
  index: usize,
) -> Option<FrontChunk<'a>> {
  match decoded.outcome(index)? {
    DecodedOutcome::Ready(range) => Some(FrontChunk::Decoded(Ok(
      decoded.plain_slice(index, range.clone())?,
    ))),
    DecodedOutcome::Deferred => Some(FrontChunk::Stored(stored?.get(index)?)),
    DecodedOutcome::Refused(crate::revlog_chunk::DecodeRefused::PastAdmission(past)) => {
      match stored.and_then(|flat| flat.get(index)) {
        Some(bytes) => Some(FrontChunk::DecodedPast {
          stored: bytes,
          past: *past,
        }),
        None => Some(FrontChunk::Decoded(Err(
          crate::revlog_chunk::DecodeRefused::PastAdmission(*past),
        ))),
      }
    }
    DecodedOutcome::Refused(err) => Some(FrontChunk::Decoded(Err(*err))),
  }
}

/// Borrows the stored or pre-decoded chunk payload of `ahead.front()` from `chunk_batches`,
/// allowing callers to mutably borrow disjoint `Files` fields (such as `Files::sent`) at the same
/// time with zero copies.
fn front_chunk_in<'a>(
  ahead: &std::collections::VecDeque<Ahead>,
  chunk_batches: &'a std::collections::VecDeque<ChunkBatchBuf>,
) -> Option<FrontChunk<'a>> {
  let chunk = ahead.front()?.chunk;
  match chunk {
    ChunkRef::None => None,
    ChunkRef::Stored { batch_id, index } => {
      let batch = chunk_batches.iter().find(|b| b.id == batch_id)?;
      match &batch.payload {
        ChunkBatchPayload::Stored(flat) | ChunkBatchPayload::Partial { stored: flat, .. } => {
          Some(FrontChunk::Stored(flat.get(index)?))
        }
        ChunkBatchPayload::StoredVecs(vecs) => {
          Some(FrontChunk::Stored(vecs.get(index)?.as_slice()))
        }
        _ => None,
      }
    }
    ChunkRef::Decoded { batch_id, index } => {
      let batch = chunk_batches.iter().find(|b| b.id == batch_id)?;
      match &batch.payload {
        ChunkBatchPayload::Decoded(decoded) => front_decoded_in(decoded, None, index),
        ChunkBatchPayload::Partial {
          decoded, stored, ..
        } => front_decoded_in(decoded, Some(stored), index),
        _ => None,
      }
    }
  }
}

/// A revision read ahead of its step: its location, pre-resolved header metadata (when indexed),
/// its stored row (or `None` when not landed in the changeset store), and its chunk handle.
#[derive(Debug)]
struct Ahead {
  /// Indexed handle into [`Files::paths`] (4 bytes, zero heap allocation).
  path: u32,
  /// Its position in its log.
  position: u64,
  /// Its node.
  node: Node,
  /// Pre-resolved `(parents, link, flags)` when scanned from an indexed batch.
  meta: Option<([Node; 2], Node, u16)>,
  /// How the store keeps it, or `None` if absent from the changeset store.
  row: Option<crate::render::StoredRevision>,
  /// Its stored or pre-decoded chunk reference in [`Files::chunk_batches`].
  chunk: ChunkRef,
  /// Whether `row.text` / `row.base` hold synthetic position-based locator keys (never sent to
  /// `Want::Texts`).
  locator_key: bool,
}

/// Derived row-scan batch cap bounded by both [`Store::rows_a_step`] and `room / size_of::<T>`.
fn batch_row_limit<T>(store: &impl Store, room: u64) -> usize {
  let item = to_u64(core::mem::size_of::<T>()).max(1);
  let by_room = room.checked_div(item).unwrap_or(room);
  usize::try_from(by_room.min(store.rows_a_step().max(1)))
    .unwrap_or(usize::MAX)
    .max(1)
}

/// Format: line 0 of every Mercurial changeset is the 40-byte lowercase hex manifest node followed
/// by a newline (`NODE_LEN * 2 + 1`).
const MANIFEST_LINE_LEN: usize = NODE_LEN * 2 + 1;

/// Format: lowercase hexadecimal digits for encoding a 20-byte manifest node onto the stack.
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Format: bit shift to extract the high 4-bit hexadecimal nibble of a byte.
const HEX_HIGH_SHIFT: u32 = 4;

/// Format: bit mask to extract the low 4-bit hexadecimal nibble of a byte.
const HEX_NIBBLE_MASK: u8 = 0x0f;

/// Encodes `node` as `<40 lowercase hex>\n` on the stack with zero heap allocation.
fn encode_manifest_line(node: &Node) -> [u8; MANIFEST_LINE_LEN] {
  let mut line = [NEWLINE; MANIFEST_LINE_LEN];
  for (idx, byte) in node.iter().enumerate() {
    let hi = usize::from(byte >> HEX_HIGH_SHIFT);
    let lo = usize::from(byte & HEX_NIBBLE_MASK);
    let at = idx.saturating_mul(2);
    if let (Some(slot), Some(&digit)) = (line.get_mut(at), HEX_LOWER.get(hi)) {
      *slot = digit;
    }
    if let (Some(slot), Some(&digit)) = (line.get_mut(at.saturating_add(1)), HEX_LOWER.get(lo)) {
      *slot = digit;
    }
  }
  line
}

/// Copies `count` bytes from `src[src_at..]` into `dst[*dst_len..]` up to `MANIFEST_LINE_LEN`;
/// returns `None` if `src_at` reaches past `MANIFEST_LINE_LEN` (shifted from beyond line 0).
fn copy_prefix_slice(
  src: &[u8; MANIFEST_LINE_LEN],
  (src_at, count): (usize, usize),
  dst: &mut [u8; MANIFEST_LINE_LEN],
  dst_len: &mut usize,
) -> Option<()> {
  let take = count.min(MANIFEST_LINE_LEN.saturating_sub(*dst_len));
  if take == 0 {
    return Some(());
  }
  let src_end = src_at.checked_add(take)?;
  let src_slice = src.get(src_at..src_end)?;
  let dst_end = dst_len.checked_add(take)?;
  dst.get_mut(*dst_len..dst_end)?.copy_from_slice(src_slice);
  *dst_len = dst_end;
  Some(())
}

/// Copies up to the remaining bytes of `MANIFEST_LINE_LEN` from `data` into `dst[*dst_len..]`.
fn copy_hunk_prefix(data: &[u8], dst: &mut [u8; MANIFEST_LINE_LEN], dst_len: &mut usize) {
  let take = data.len().min(MANIFEST_LINE_LEN.saturating_sub(*dst_len));
  if let (Some(src), Some(target)) = (
    data.get(..take),
    dst.get_mut(*dst_len..dst_len.saturating_add(take)),
  ) {
    target.copy_from_slice(src);
    *dst_len = dst_len.saturating_add(take);
  }
}

/// Reconstructs line 0 (the manifest node) of a changeset from its delta `delta_bytes` and its
/// base's `base_manifest`, without touching the full base text or index; validates every hunk's
/// header and monotone `start >= base_pos` ordering across the entire delta (not just line 0) and
/// returns `None` if any hunk is malformed, out of order, or shifts bytes from past line 0
/// (triggering index fallback).
fn manifest_from_delta(base_manifest: Node, delta_bytes: &[u8]) -> Option<Node> {
  let base_line = encode_manifest_line(&base_manifest);
  let mut out = [0u8; MANIFEST_LINE_LEN];
  let (mut out_len, mut base_pos) = (0_usize, 0_usize);
  for hunk in delta::hunks(delta_bytes) {
    let hunk = hunk.ok()?;
    let start = usize::try_from(hunk.start).ok()?;
    let end = usize::try_from(hunk.end).ok()?;
    if start < base_pos {
      return None;
    }
    if out_len < MANIFEST_LINE_LEN {
      copy_prefix_slice(
        &base_line,
        (base_pos, start.saturating_sub(base_pos)),
        &mut out,
        &mut out_len,
      )?;
      copy_hunk_prefix(hunk.data, &mut out, &mut out_len);
    }
    base_pos = end;
  }
  if out_len < MANIFEST_LINE_LEN {
    let need = MANIFEST_LINE_LEN.saturating_sub(out_len);
    copy_prefix_slice(&base_line, (base_pos, need), &mut out, &mut out_len)?;
  }
  if out.get(NODE_LEN * 2) != Some(&NEWLINE) {
    return None;
  }
  pushkey::hex_node(out.get(..NODE_LEN * 2)?).ok().flatten()
}

/// Derived: double-buffer compressed chunk locators ahead (`2x chunk_batch_cap`: current batch
/// plus 1-deep `ChunkPrefetch` successor) so `StoreOwner` reads overlap `BulkPool` decode and TCP
/// writes (R3).
const AHEAD_PREFETCH_DEPTH: u64 = 2;

/// Format: 32-byte BLAKE3-width key matching `StoredRevision::key` for in-walk delta-base maps.
const LOCATOR_KEY_BYTES: usize = 32;

/// Deterministic in-walk locator key prefixed by `tag` (`b'C'`, `b'M'`, or `b'F'`), `log_number`,
/// and revision `position` (never sent to `Want::Texts`).
fn scoped_locator_key(tag: u8, log_number: u32, position: u64) -> [u8; LOCATOR_KEY_BYTES] {
  /// Format: byte length of a `u64` position suffix inside the 32-byte key.
  const POS_BYTES: usize = core::mem::size_of::<u64>();
  /// Format: byte length of a `u32` log-number field inside the 32-byte key.
  const LOG_BYTES: usize = core::mem::size_of::<u32>();
  /// Format: byte offset of the 8-byte position suffix inside the 32-byte key.
  const POS_START: usize = LOCATOR_KEY_BYTES - POS_BYTES;
  /// Format: byte offset of the 4-byte log-number field before the position suffix.
  const LOG_START: usize = POS_START - LOG_BYTES;
  let mut key = [0_u8; LOCATOR_KEY_BYTES];
  if let Some(first) = key.first_mut() {
    *first = tag;
  }
  if let Some(slot) = key.get_mut(LOG_START..POS_START) {
    slot.copy_from_slice(&log_number.to_le_bytes());
  }
  if let Some(tail) = key.get_mut(POS_START..) {
    tail.copy_from_slice(&position.to_le_bytes());
  }
  key
}

/// Deterministic in-walk changelog delta-base key for `position` when `Walk::changesets` resolves
/// `HgIndex` `b'S'` locators directly (never sent to `Want::Texts`).
fn changelog_locator_key(position: u64) -> [u8; LOCATOR_KEY_BYTES] {
  scoped_locator_key(b'C', 0, position)
}

/// Deterministic in-walk manifest delta-base key for `position` when `Walk::manifests` resolves
/// 29-byte (chunk) or 33-byte (raw) `HgIndex` `b'S'` locators directly (never sent to `Want::Texts`, since missing bases
/// fall back through `LogTexts` by manifest node).
fn manifest_locator_key(position: u64) -> [u8; LOCATOR_KEY_BYTES] {
  scoped_locator_key(b'M', 0, position)
}

/// Deterministic in-walk file delta-base key for `(log_number, position)` when `Walk::files`
/// resolves `HgIndex` `b'S'` locators directly (never sent to `Want::Texts`).
fn file_locator_key(log_number: u32, position: u64) -> [u8; LOCATOR_KEY_BYTES] {
  scoped_locator_key(b'F', log_number, position)
}

/// Resolves `payload_idx` via `payload_cache` or one `HgIndex::payload_id` lookup.
fn resolve_payload_cached(
  index: &crate::index::HgIndex,
  content: &slates_vcs::ContentStore,
  payload_cache: &mut BTreeMap<u32, crate::index::PayloadId>,
  payload_idx: u32,
) -> Option<crate::index::PayloadId> {
  if let Some(&id) = payload_cache.get(&payload_idx) {
    return Some(id);
  }
  let id = index.payload_id(content, payload_idx)?;
  payload_cache.insert(payload_idx, id);
  Some(id)
}

/// Advances key-validated sequential `b'S'` iterator `scan` up to revision `want`, returning
/// `None` immediately on any gap (`row_rev > want`) or malformed row key.
fn advance_sized_locator_scan(
  scan: &mut impl Iterator<Item = Option<(u32, crate::index::SizedEntry)>>,
  want: u32,
) -> Option<crate::index::SizedEntry> {
  for item in scan.by_ref() {
    let (row_rev, entry) = item?;
    if row_rev == want {
      return Some(entry);
    }
    if row_rev > want {
      return None;
    }
  }
  None
}

/// Resolves strictly ascending `positions` for `log_number` in ONE sequential `b'S'` range scan
/// (`HgIndex::sized_entries_from_number`), avoiding per-revision `Index::get` point lookups.
fn resolve_log_locators(
  (index, content): (&crate::index::HgIndex, &slates_vcs::ContentStore),
  payload_cache: &mut BTreeMap<u32, crate::index::PayloadId>,
  log_number: u32,
  positions: &[u64],
) -> Option<Vec<(crate::render::StoredPlace, u32)>> {
  let Some(&first) = positions.first() else {
    return Some(Vec::new());
  };
  let start = u32::try_from(first).ok()?;
  let mut scan = index.sized_entries_from_number(content, log_number, start)?;
  let mut out = Vec::with_capacity(positions.len());
  let mut prev: Option<u32> = None;
  for &pos in positions {
    let want = u32::try_from(pos).ok()?;
    if prev.is_some_and(|last| want <= last) {
      return None;
    }
    prev = Some(want);
    let locator = advance_sized_locator_scan(&mut scan, want)?.locator?;
    let payload = resolve_payload_cached(index, content, payload_cache, locator.payload_idx)?;
    out.push((
      crate::render::StoredPlace {
        payload,
        offset: locator.place_offset,
        len: u64::from(locator.place_len),
        chunk: locator.chunk,
      },
      locator.base_rev,
    ));
  }
  Some(out)
}

/// Returns `Some((index, content))` when `store` exposes real sized `b'S'` index locators
/// (returning `None` for mock/in-memory `from_texts` test stores whose `manifest_sized_locators`
/// returns `None`).
fn sized_locator_index(
  store: &impl Store,
) -> Option<(&crate::index::HgIndex, &slates_vcs::ContentStore)> {
  store.manifest_sized_locators(&[])?;
  store.revlogs()
}

/// Resolves a log-local parent position through a sequentially populated bounded node table.
fn resolve_position_node(nodes: &BoundedNodes, position: Option<u64>) -> Option<Node> {
  match position {
    None => Some(NULL_NODE),
    Some(at) => usize::try_from(at).ok().and_then(|idx| nodes.get(idx)),
  }
}

/// Verifies `room` can cover `need` bytes before mutating `out` or popping read-ahead state, so a
/// `PastAdmission` refusal leaves the walk clean to resume on the next turn.
fn require_room(room: &Admission, need: u64) -> Result<(), Refusal> {
  if room.left() < need {
    return Err(Refusal::PastAdmission(PastAdmission {
      asked: need,
      left: room.left(),
    }));
  }
  Ok(())
}

/// Runs `f` transactionally with respect to `room`: any bytes deducted from `room` are returned
/// whenever `f` returns `Ok(None)` or `Err(_)`, so aborted or discarded resident-lending copies
/// never leak or double-charge across retries.
fn room_transaction<T>(
  room: &mut Admission,
  f: impl FnOnce(&mut Admission) -> Result<Option<T>, Refusal>,
) -> Result<Option<T>, Refusal> {
  let before = room.left();
  let outcome = f(room);
  if !matches!(outcome, Ok(Some(_))) {
    room.give_back(before.saturating_sub(room.left()));
  }
  outcome
}

impl Walk {
  /// A walk of the changegroup of `outgoing` in `version`, at its start: by the links for a clone
  /// of every head ([`by_links`]: the client holds nothing, so every row is sent), else by the
  /// changesets that name each revision, made whole within `admission`.
  pub fn begin(
    store: &impl Store,
    outgoing: &Outgoing,
    version: Version,
    admission: &mut Admission,
  ) -> Result<Walk, Refusal> {
    Walk::begun(
      store,
      outgoing,
      version,
      admission,
      by_links(store, outgoing),
    )
  }

  /// A walk of the changegroup of `outgoing` in `version` at its start, by the links if `linked`,
  /// else by the changesets that name each revision ([`Named`]), a unit a step, within `admission`.
  fn begun(
    store: &impl Store,
    outgoing: &Outgoing,
    version: Version,
    admission: &mut Admission,
    linked: bool,
  ) -> Result<Walk, Refusal> {
    let named = if linked {
      None
    } else {
      Some(Named::new(pull::held(store, &outgoing.common, admission)?))
    };
    let table_budget = Some(Admission::new(admission.left()));
    Ok(Walk {
      missing: outgoing.missing.clone(),
      version,
      at: linked.then_some(At::Changelog(0)),
      named,
      table_budget,
      changelog_nodes: BoundedNodes::default(),
      changelog_scan: std::collections::VecDeque::new(),
      changelog_next: 0,
      changelog_done: false,
      changesets_resident: true,
      changesets: Files::new(true),
      changelog_locator_mode: false,
      changeset_last: None,
      changeset_whole: None,
      changeset_deltas: 0,
      needed_manifests: HashSet::new(),
      needed_manifests_charged: 0,
      manifest_nodes: BoundedNodes::default(),
      manifest_scan: std::collections::VecDeque::new(),
      manifest_next: 0,
      manifest_done: false,
      manifests_resident: true,
      manifests: Files::new(true),
      manifest_locator_mode: false,
      manifest_last: None,
      manifest_whole: None,
      manifest_deltas: 0,
      file_groups: std::collections::VecDeque::new(),
      file_next: (Vec::new(), 0),
      file_done: false,
      file_log_path: Vec::new(),
      file_log_nodes: BoundedNodes::default(),
      files: Files::new(false),
      file_locator_mode: false,
      file_last: None,
      file_whole: FileWhole::Idle,
      files_whole_sent: 0,
      pull: None,
      logs: LogTexts::default(),
      decoder: ChunkDecoder::default(),
      chunk_batch_cap: None,
      payload_cache: BTreeMap::new(),
      last_file_log_number: None,
    })
  }

  /// Charges retained tables directly to the step's shared `Admission` (whole [`getbundle`] /
  /// [`changegroup`] calls, where `begin` and every `step` share one `Admission`).
  fn share_table_budget(&mut self) {
    self.table_budget = None;
  }

  /// Drops all optional lookup and delta-base tables, verifies any deferred `needed_manifests`
  /// inline, returns every charged byte to `admission`, and caps subsequent optional table growth
  /// at zero so a tight whole-answer `PastAdmission` retry can spend the reclaimed room on
  /// required output. Returns `Ok(true)` when bytes were reclaimed.
  fn reclaim_table_budget(
    &mut self,
    store: &impl Store,
    admission: &mut Admission,
  ) -> Result<bool, Refusal> {
    if self.table_budget.is_some() || self.table_bytes_held() == 0 {
      return Ok(false);
    }
    for manifest in core::mem::take(&mut self.needed_manifests) {
      if !store.holds_manifest(&manifest) {
        return Err(no_manifest());
      }
    }
    admission.give_back(core::mem::take(&mut self.needed_manifests_charged));
    self.changelog_nodes.clear(admission);
    self.manifest_nodes.clear(admission);
    self.file_log_nodes.clear(admission);
    self.changesets.sent.clear(admission);
    self.manifests.sent.clear(admission);
    self.files.sent.clear(admission);
    if let Some(named) = &mut self.named {
      named.sent_manifest_texts.clear(admission);
    }
    self.table_budget = Some(Admission::new(0));
    Ok(true)
  }

  /// Total bytes currently held by this walk's bounded lookup and delta-base tables.
  pub(crate) fn table_bytes_held(&self) -> u64 {
    self
      .changelog_nodes
      .charged
      .saturating_add(self.manifest_nodes.charged)
      .saturating_add(self.file_log_nodes.charged)
      .saturating_add(self.needed_manifests_charged)
      .saturating_add(self.changesets.sent.charged)
      .saturating_add(self.manifests.sent.charged)
      .saturating_add(self.files.sent.charged)
      .saturating_add(
        self
          .named
          .as_ref()
          .map_or(0, |named| named.sent_manifest_texts.charged),
      )
  }

  /// Appends the next unit of the changegroup to `out`, a text lent charged to `room`: whether
  /// more follow.
  pub fn step(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    self.step_unit(store, room, false, out)
  }

  /// Advances one changegroup unit; when `coalescing` is true (bytes already staged in the current
  /// turn's `cg_scratch`), avoids issuing room-bounded `Want::Texts` with a spent `room.left()` so
  /// the turn yields first and the next turn asks with its fresh `turn_room`.
  fn step_unit(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    coalescing: bool,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    if !self.wants_answered_now(store) {
      return Ok(true);
    }
    if self.named.is_some() {
      return self.step_named(store, room, out);
    }
    if self.pull.is_some() {
      return self.step_pull(store, (room, coalescing), out);
    }
    self.step_linked(store, (room, coalescing), out)
  }

  /// Advances the `Named` walk (pulls & partial clones) until one unit is emitted or a store want
  /// must be answered between steps; restores `self.named` on any error so `PastAdmission` retries
  /// stay atomic.
  fn step_named(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let Some(mut named) = self.named.take() else {
      return Ok(false);
    };
    loop {
      let written = match named.step(
        store,
        (&self.missing, self.version),
        (&mut self.logs, self.table_budget.as_mut()),
        (&mut self.manifest_deltas, &mut self.decoder),
        room,
        out,
      ) {
        Ok(written) => written,
        Err(refused) => {
          self.named = Some(named);
          return Err(refused);
        }
      };
      if self.logs.want.is_some() || named.want().is_some() {
        self.named = Some(named);
        if self.wants_answered_now(store) {
          let Some(again) = self.named.take() else {
            return Ok(false);
          };
          named = again;
          continue;
        }
        return Ok(true);
      }
      self.logs.done();
      if written {
        let budget = self.table_budget.as_mut().unwrap_or(room);
        self.pull = Some(named.pull(budget));
      } else {
        self.named = Some(named);
      }
      return Ok(true);
    }
  }

  /// Advances a pull's file section until one unit is emitted or a store want pauses it.
  fn step_pull(
    &mut self,
    store: &impl Store,
    (room, coalescing): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let Some(pull) = &mut self.pull else {
      return Ok(false);
    };
    if pull.ended {
      return Ok(false);
    }
    loop {
      while let Some(want) = pull.want.clone() {
        let Some(given) = store.stored_now(&want) else {
          return Ok(true);
        };
        pull.give(given);
      }
      let more = pull.step(
        store,
        self.version,
        &mut self.decoder,
        (room, coalescing),
        out,
      )?;
      if pull.want.is_none() {
        return Ok(more);
      }
    }
  }

  /// Advances the link-walked clone (`At::Changelog` -> `At::Manifests` -> `At::Files`) until one
  /// unit is emitted or a store want pauses it.
  fn step_linked(
    &mut self,
    store: &impl Store,
    (room, coalescing): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    loop {
      if !self.wants_answered_now(store) {
        return Ok(true);
      }
      let Some(at) = self.at.clone() else {
        return Ok(false);
      };
      self.at = match at {
        At::Changelog(from) => self.changeset(store, from, room, out)?,
        At::Manifests(position, sent) => self.manifest(store, (position, sent), room, out)?,
        At::Files { open } => self.file(store, open, (room, coalescing), out)?,
      };
      if self.wants().is_some() {
        if self.wants_answered_now(store) {
          continue;
        }
        return Ok(true);
      }
      self.logs.done();
      return Ok(self.at.is_some());
    }
  }

  /// What the next step asks of the changeset store, if anything ([`LogTexts`], [`Named`],
  /// [`Files`], [`Pull`]): given back by [`Walk::give`] before it.
  pub fn wants(&self) -> Option<&crate::render::Want> {
    if let Some(want) = &self.logs.want {
      return Some(want);
    }
    if let Some(named) = &self.named {
      return named.want();
    }
    if let Some(pull) = &self.pull {
      return pull.want.as_ref();
    }
    self
      .changesets
      .want
      .as_ref()
      .or(self.manifests.want.as_ref())
      .or(self.files.want.as_ref())
  }

  /// Whether [`Walk::wants`] is a changeset's or a manifest's text asked whole ([`LogTexts`], goal
  /// 93 C1 (1) P5): a text the walk reads to send a changeset or diff a manifest, never a file
  /// revision it sends whole.
  pub fn reads_logs(&self) -> bool {
    self.logs.want.is_some()
  }

  /// Answers any active store want immediately via [`Store::stored_now`]; returns `false` when the
  /// store answers asynchronously between turns.
  fn wants_answered_now(&mut self, store: &impl Store) -> bool {
    while let Some(want) = self.wants().cloned() {
      let Some(given) = store.stored_now(&want) else {
        return false;
      };
      self.give(given);
    }
    true
  }

  /// The changelog's and the manifests' texts this walk asked of the changeset store, their windows
  /// let go ([`LogTexts`]).
  pub fn log_texts_asked(&self) -> u64 {
    self.logs.asked_count
  }

  /// The changeset store's answer to [`Walk::wants`]: rows ask the chunks of as many of their
  /// revisions as the room the asking step was given holds, at once.
  pub fn give(&mut self, given: Given) {
    if self.logs.want.is_some() {
      self.logs.give(given);
    } else if let Some(named) = &mut self.named
      && named.want().is_some()
    {
      named.give(given);
    } else if let Some(pull) = &mut self.pull {
      pull.give(given);
    } else if self.changesets.want.is_some() {
      self.changesets.give(given);
    } else if self.manifests.want.is_some() {
      self.manifests.give(given);
    } else {
      self.give_files(given);
    }
  }

  /// Delivers a flat contiguous [`crate::render::FlatChunks`] batch to whichever queue issued the
  /// active [`crate::render::Want::Chunks`] request without per-chunk `Vec<u8>` allocations.
  pub fn give_chunks_flat(&mut self, chunks: crate::render::FlatChunks) {
    if self.logs.want.is_some() {
      self.logs.give(Given::Chunks(chunks.into_vecs()));
    } else if let Some(named) = &mut self.named
      && named.want().is_some()
    {
      crate::render::record_flat_chunk_batch();
      named.give_chunks_flat(chunks);
    } else if let Some(pull) = &mut self.pull {
      crate::render::record_flat_chunk_batch();
      pull.give_chunks_flat(chunks);
    } else if self.changesets.want.is_some() {
      self.changesets.want = None;
      self.changesets.give_chunks_flat(chunks);
    } else if self.manifests.want.is_some() {
      self.manifests.want = None;
      self.manifests.give_chunks_flat(chunks);
    } else if !matches!(
      self.file_whole,
      FileWhole::Asking { .. } | FileWhole::FetchingRow { .. }
    ) {
      self.files.want = None;
      self.files.give_chunks_flat(chunks);
    } else {
      self.give_files(Given::Chunks(chunks.into_vecs()));
    }
  }

  /// Applies the store's reply to `self.files.want`, routing `FileWhole` `Want::Texts` and
  /// `FetchingRow` replies cleanly without poisoning `Files` row/chunk state.
  fn give_files(&mut self, given: Given) {
    match self.file_whole {
      FileWhole::Asking {
        most,
        text_id,
        sent_key,
      } => self.give_file_whole_texts((most, text_id, sent_key), given),
      FileWhole::FetchingRow { sent_key } => self.give_file_fallback_row(sent_key, given),
      _ => self.files.give(given),
    }
  }

  /// Applies the store's `Want::Texts` reply for an active [`FileWhole::Asking`] fallback.
  fn give_file_whole_texts(
    &mut self,
    (most, text_id, sent_key): (u64, [u8; 32], [u8; 32]),
    given: Given,
  ) {
    self.files.want = None;
    match given {
      Given::Texts(texts) => {
        let mut iter = texts.into_iter();
        match (iter.next(), iter.next()) {
          (Some(text), None) => self.file_whole = FileWhole::Ready { text, sent_key },
          _ => {
            self.file_whole = FileWhole::Idle;
            self.files.unkept = true;
          }
        }
      }
      Given::TextsPast => {
        self.file_whole = FileWhole::Past {
          left: most,
          text_id,
          sent_key,
        };
      }
      Given::Rows(_) | Given::Chunks(_) => {
        self.file_whole = FileWhole::Idle;
        self.files.unkept = true;
      }
    }
  }

  /// Applies the store's single-row `Want::Rows` reply resolving a true BLAKE3 `text_id` for a
  /// file revision that fell back while in `file_locator_mode`, preserving `sent_key` and leaving
  /// `front.row` / `front.chunk` untouched.
  fn give_file_fallback_row(&mut self, sent_key: [u8; 32], given: Given) {
    self.files.want = None;
    if let Given::Rows(mut rows) = given
      && rows.len() == 1
      && let Some(mut log) = rows.pop()
      && log.len() == 1
      && let Some(Some(real_row)) = log.pop()
    {
      self.file_whole = FileWhole::Resolved {
        text_id: real_row.text,
        sent_key,
      };
    } else {
      self.file_whole = FileWhole::Idle;
      self.files.unkept = true;
    }
  }

  /// Peeks the next contiguous chunk batch queued in the active read-ahead queue without mutating
  /// walk state.
  fn peek_next_chunks(&self, room: u64) -> Option<Vec<crate::render::StoredPlace>> {
    if self.wants().is_some() || self.named.is_some() || self.pull.is_some() {
      return None;
    }
    match &self.at {
      Some(At::Changelog(_)) => self.changesets.peek_next_chunks(room),
      Some(At::Manifests(_, _)) => self.manifests.peek_next_chunks(room),
      Some(At::Files { .. }) => self.files.peek_next_chunks(room),
      None => None,
    }
  }

  /// Extracts one ready stored chunk batch from the active read-ahead queue (`W12-A2b` seam).
  fn take_decode_batch(
    &mut self,
    budget: DecodeBudget,
    step_copy: crate::render::StepCopy,
  ) -> Option<PendingDecodeBatch> {
    if self.named.is_some() || self.pull.is_some() {
      return None;
    }
    match &self.at {
      Some(At::Changelog(_)) => {
        self
          .changesets
          .take_decode_batch(DecodeQueue::Changesets, budget, step_copy)
      }
      Some(At::Manifests(_, _)) => {
        self
          .manifests
          .take_decode_batch(DecodeQueue::Manifests, budget, step_copy)
      }
      Some(At::Files { .. }) => self
        .files
        .take_decode_batch(DecodeQueue::Files, budget, step_copy),
      None => None,
    }
  }

  /// Installs a completed [`DecodedChunkBatch`] into its owning read-ahead queue.
  fn give_decoded_batch(&mut self, batch: DecodedChunkBatch) {
    match batch.tag.queue {
      DecodeQueue::Changesets => self.changesets.give_decoded_batch(batch),
      DecodeQueue::Manifests => self.manifests.give_decoded_batch(batch),
      DecodeQueue::Files => self.files.give_decoded_batch(batch),
    }
  }

  /// The file revisions sent whole against the null base because their stored base was absent or
  /// evicted from `files.sent` (non-vacuity counter).
  pub fn whole_sent(&self) -> u64 {
    self
      .files_whole_sent
      .saturating_add(self.pull.as_ref().map_or(0, |pull| pull.whole))
  }

  /// The file revisions this walk sent as the changeset store keeps them.
  pub fn stored_sent(&self) -> u64 {
    self
      .files
      .stored
      .saturating_add(self.pull.as_ref().map_or(0, |pull| pull.stored))
  }

  /// The changesets this walk emitted as stored deltas (non-vacuity counter).
  pub fn changeset_deltas_sent(&self) -> u64 {
    self.changeset_deltas
  }

  /// The manifests this walk emitted as stored deltas (non-vacuity counter).
  pub fn manifest_deltas_sent(&self) -> u64 {
    self.manifest_deltas
  }

  /// Resolves a served changeset revision number to its node in O(1) from `changelog_nodes`,
  /// falling back to [`node_of`] if not yet buffered.
  fn resolve_changeset_node(&self, store: &impl Store, rev: Option<Rev>) -> Result<Node, Refusal> {
    let Some(rev) = rev else {
      return Ok(NULL_NODE);
    };
    if let Some(node) = usize::try_from(rev)
      .ok()
      .and_then(|idx| self.changelog_nodes.get(idx))
    {
      return Ok(node);
    }
    node_of(store, rev)
  }

  /// Records a scanned changelog entry's node in `changelog_nodes` when arriving in dense order
  /// and within the active table budget.
  fn note_changelog_node(&mut self, rev: Rev, node: Node, room: &mut Admission) {
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self.changelog_nodes.note(u64::from(rev), node, budget);
  }

  /// Records a non-null manifest node for deferred verification in `finish_manifests` while
  /// the active table budget holds it, falling back to inline `store.holds_manifest` if full.
  fn record_needed_manifest(
    &mut self,
    store: &impl Store,
    manifest: Node,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    if manifest == NULL_NODE || self.needed_manifests.contains(&manifest) {
      return Ok(());
    }
    let budget = self.table_budget.as_mut().unwrap_or(room);
    if budget.charge_items::<Node>(1).is_ok() {
      self.needed_manifests.insert(manifest);
      self.needed_manifests_charged = self
        .needed_manifests_charged
        .saturating_add(to_u64(core::mem::size_of::<Node>()));
      return Ok(());
    }
    if !store.holds_manifest(&manifest) {
      return Err(no_manifest());
    }
    Ok(())
  }

  /// Returns the next scanned [`ChangelogEntry`] at `rev`, refilling `changelog_scan` from
  /// [`Store::changelog_batch_from`] in bounded contiguous batches.
  fn peek_changelog_entry(
    &mut self,
    store: &impl Store,
    rev: Rev,
    room: &mut Admission,
  ) -> Result<ChangelogEntry, Refusal> {
    while self.changelog_scan.front().is_some_and(|e| e.rev < rev) {
      let _ = self.changelog_scan.pop_front();
    }
    if self.changelog_scan.front().is_none_or(|e| e.rev != rev) {
      self.changelog_scan.clear();
      let limit = batch_row_limit::<ChangelogEntry>(store, room.left());
      let mut batch = Vec::new();
      store.changelog_batch_from(rev, limit, &mut batch)?;
      self.changelog_done = batch.len() < limit;
      if let Some(last) = batch.last() {
        self.changelog_next = last.rev.saturating_add(1);
      }
      for entry in batch {
        self.note_changelog_node(entry.rev, entry.node, room);
        self.changelog_scan.push_back(entry);
      }
    }
    self
      .changelog_scan
      .front()
      .copied()
      .filter(|entry| entry.rev == rev)
      .ok_or(Refusal::Store {
        what: "a changeset's node",
      })
  }

  /// Resolves the parents of a scanned changelog entry via `changelog_nodes`.
  fn changelog_parents(
    &self,
    store: &impl Store,
    entry: &ChangelogEntry,
  ) -> Result<[Node; 2], Refusal> {
    Ok([
      self.resolve_changeset_node(store, entry.parents[0])?,
      self.resolve_changeset_node(store, entry.parents[1])?,
    ])
  }

  /// The missing changeset at or after `from`, or the changelog group's end. Resident changesets
  /// are lent directly; let-go changesets use the unified stored-delta/chunk read-ahead path
  /// ([`Walk::stored_changeset`]), falling back to [`LogTexts`] only when a stored base is absent.
  fn changeset(
    &mut self,
    store: &impl Store,
    from: Rev,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    let Some(rev) = self.missing.next_from(from) else {
      changegroup::put_end(out);
      let budget = self.table_budget.as_mut().unwrap_or(room);
      self.changesets.sent.clear(budget);
      self.changesets = Files::new(true);
      self.changelog_locator_mode = false;
      self.changeset_last = None;
      self.changelog_scan.clear();
      return Ok(Some(At::Manifests(0, None)));
    };
    let entry = self.peek_changelog_entry(store, rev, room)?;
    let parents = self.changelog_parents(store, &entry)?;
    if let Some((whole_rev, text_id)) = self.changeset_whole
      && whole_rev == rev
    {
      return self.emit_changeset_fallback(store, entry, (parents, text_id), room, out);
    }
    if self.changesets_resident {
      if self.emit_resident_changeset(store, entry, parents, room, out)? {
        let _ = self.changelog_scan.pop_front();
        return Ok(Some(At::Changelog(rev.saturating_add(1))));
      }
      self.changesets_resident = false;
    }
    if !self.stored_changeset(store, entry, parents, room, out)? {
      return Ok(Some(At::Changelog(rev)));
    }
    let _ = self.changelog_scan.pop_front();
    Ok(Some(At::Changelog(rev.saturating_add(1))))
  }

  /// Attempts to emit `entry` directly from the content store; returns `Ok(false)` when its text
  /// was let go to the changeset store.
  fn emit_resident_changeset(
    &mut self,
    store: &impl Store,
    entry: ChangelogEntry,
    parents: [Node; 2],
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let Some((text_id, manifest)) = room_transaction(room, |room| {
      let Some(text) = store.changeset_text(entry.rev, room)? else {
        return Ok(None);
      };
      let (manifest, _) = read_changeset(&text)?;
      self.put(
        (entry.node, parents, entry.node, entry.flags),
        &text,
        room,
        out,
      )?;
      Ok(Some((*blake3::hash(&text).as_bytes(), manifest)))
    })?
    else {
      return Ok(false);
    };
    self.record_needed_manifest(store, manifest, room)?;
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self
      .changesets
      .sent
      .insert_bounded(text_id, (entry.node, manifest), budget);
    self.changeset_last = Some((text_id, entry.node, manifest));
    count_changeset_path(ChangesetPath::AtHandWhole);
    Ok(true)
  }

  /// Emits a let-go changeset through the unified stored-delta/chunk read-ahead path, falling back
  /// to resident storage if the changeset store holds no row for an unlanded tail revision, or to
  /// [`LogTexts`] when a stored delta's base is not in `changesets.sent`.
  fn stored_changeset(
    &mut self,
    store: &impl Store,
    entry: ChangelogEntry,
    parents: [Node; 2],
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    if core::mem::take(&mut self.changesets.unkept) {
      return Err(no_changeset_text());
    }
    let target_pos = u64::from(entry.rev);
    if self
      .changesets
      .ahead
      .front()
      .is_none_or(|ahead| ahead.position != target_pos)
    {
      self.changesets.clear_ahead();
      self.ask_changelog_rows(store, entry.rev, room)?;
      return Ok(false);
    }
    if self
      .changesets
      .ahead
      .front()
      .is_some_and(|ahead| ahead.row.is_none())
    {
      if self.emit_resident_changeset(store, entry, parents, room, out)? {
        self.changesets.pop_front_ahead();
        if self.changesets.ahead.is_empty() {
          self.changesets_resident = true;
        }
        return Ok(true);
      }
      return Err(no_changeset_text());
    }
    if self
      .changesets
      .ahead
      .front()
      .is_some_and(|ahead| ahead.chunk.is_none())
    {
      let chunk_room = self.chunk_batch_room(room.left());
      self
        .changesets
        .ask_chunks_capped(chunk_room, store.text_bytes_a_step());
      return Ok(false);
    }
    let emitted = self.emit_stored_changeset(store, entry, parents, room, out)?;
    if emitted {
      self.maybe_top_up_changelog_ahead(store, room)?;
    }
    Ok(emitted)
  }

  /// Emits the front ready `changesets.ahead` item as a stored delta (if its base was sent
  /// earlier), as a stored whole (against `NULL_NODE`), or switches to `changeset_whole` fallback.
  fn emit_stored_changeset(
    &mut self,
    store: &impl Store,
    entry: ChangelogEntry,
    parents: [Node; 2],
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let Some(ahead) = self.changesets.ahead.front() else {
      return Ok(false);
    };
    let Some(row) = ahead.row else {
      return Err(no_changeset_text());
    };
    let front_chunk = self
      .changesets
      .front_chunk()
      .ok_or_else(no_changeset_text)?;
    let step_copy = store.step_copy();
    let manifest = match row.base {
      None => {
        let plain = resolve_front_plain(
          &mut self.decoder,
          &row.place,
          front_chunk,
          room.left(),
          step_copy,
        )?;
        let (manifest, _) = read_changeset(plain)?;
        put_whole(
          (entry.node, parents, entry.node, entry.flags),
          self.version,
          plain,
          room,
          out,
        )?;
        count_changeset_path(ChangesetPath::StoredWhole);
        manifest
      }
      Some(base) => match self
        .changeset_last
        .filter(|(text, _, _)| *text == base)
        .map(|(_, base_node, base_manifest)| (base_node, base_manifest))
        .or_else(|| self.changesets.sent.get(&base).copied())
      {
        Some((base_node, base_manifest)) => {
          let manifest = put_stored_changeset_delta(
            &mut self.decoder,
            (store, self.version, step_copy),
            entry,
            (parents, row.place, front_chunk),
            (base_node, base_manifest),
            room,
            out,
          )?;
          self.changeset_deltas = self.changeset_deltas.saturating_add(1);
          count_changeset_path(ChangesetPath::StoredDelta);
          manifest
        }
        None => {
          self.changesets.pop_front_ahead();
          self.changeset_whole = Some((entry.rev, row.text));
          self.ask_single_log_text(store, WholeLog::Changelog, entry.node, room.left())?;
          return Ok(false);
        }
      },
    };
    self.record_needed_manifest(store, manifest, room)?;
    self.changesets.pop_front_ahead();
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self
      .changesets
      .sent
      .insert_bounded(row.text, (entry.node, manifest), budget);
    self.changeset_last = Some((row.text, entry.node, manifest));
    Ok(true)
  }

  /// Completes a changeset whose stored delta base was absent by emitting its rebuilt full text
  /// against `NULL_NODE` (atomic with respect to `PastAdmission` via [`LogTexts::peek`]).
  fn emit_changeset_fallback(
    &mut self,
    store: &impl Store,
    entry: ChangelogEntry,
    (parents, text_id): ([Node; 2], [u8; 32]),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    let Some(peeked) = self.logs.peek(&entry.node) else {
      self.ask_single_log_text(store, WholeLog::Changelog, entry.node, room.left())?;
      return Ok(Some(At::Changelog(entry.rev)));
    };
    let (manifest, _) = read_changeset(peeked)?;
    let need = to_u64(
      peeked
        .len()
        .saturating_mul(2)
        .saturating_add(delta::HUNK_HEADER_LEN),
    );
    require_room(room, need)?;
    let Some(text) = self.logs.take(&entry.node) else {
      return Err(no_changeset_text());
    };
    room.charge(to_u64(text.len()))?;
    self.put(
      (entry.node, parents, entry.node, entry.flags),
      &text,
      room,
      out,
    )?;
    self.record_needed_manifest(store, manifest, room)?;
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self
      .changesets
      .sent
      .insert_bounded(text_id, (entry.node, manifest), budget);
    self.changeset_last = Some((text_id, entry.node, manifest));
    self.changeset_whole = None;
    count_changeset_path(ChangesetPath::StoredFallback);
    let _ = self.changelog_scan.pop_front();
    Ok(Some(At::Changelog(entry.rev.saturating_add(1))))
  }

  /// Asks the store for a single rebuilt log text via [`LogTexts::ask_batch`] within step bytes.
  fn ask_single_log_text(
    &mut self,
    store: &impl Store,
    log: WholeLog,
    node: Node,
    room_left: u64,
  ) -> Result<(), Refusal> {
    let mut one = core::iter::once(node);
    let most = room_left.min(store.text_bytes_a_step());
    self.logs.ask_batch(store, log, (&mut one, most))
  }

  /// Effective compressed chunk batch cap for `Want::Chunks` asks (`chunk_batch_cap` when set by
  /// live server pacing, bounded by `room_left`).
  fn chunk_batch_room(&self, room_left: u64) -> u64 {
    self
      .chunk_batch_cap
      .map_or(room_left, |cap| room_left.min(cap).max(1))
  }

  /// Target queued compressed bytes for initial sequential `b'S'` locator fill (`2x chunk_batch_cap`
  /// when pipelined, else `room_left`).
  fn ahead_target_bytes(&self, room_left: u64, depth: u64) -> u64 {
    self.chunk_batch_cap.map_or(room_left, |cap| {
      room_left
        .min(cap)
        .max(1)
        .saturating_mul(depth)
        .min(u64::from(u32::MAX))
    })
  }

  /// Extends `self.changelog_scan` up to `limit` entries starting past the current tail (or `from`).
  fn refill_changelog_scan(
    &mut self,
    store: &impl Store,
    from: Rev,
    limit: usize,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.changelog_scan.len() >= limit || self.changelog_done {
      return Ok(());
    }
    let start = self
      .changelog_scan
      .back()
      .map_or(from, |last| last.rev.saturating_add(1));
    let want = limit.saturating_sub(self.changelog_scan.len());
    let mut batch = Vec::new();
    store.changelog_batch_from(start, want, &mut batch)?;
    self.changelog_done = batch.len() < want;
    if let Some(last) = batch.last() {
      self.changelog_next = last.rev.saturating_add(1);
    }
    for entry in batch {
      self.note_changelog_node(entry.rev, entry.node, room);
      self.changelog_scan.push_back(entry);
    }
    Ok(())
  }

  /// Resolves ascending missing changelog entries starting at `from` incrementally from sequential
  /// `HgIndex` `b'S'` locators, stopping as soon as `queued_bytes >= target_bytes` or `limit` rows
  /// are resolved; returns `false` to fall back to `Want::Rows`.
  fn try_fill_changelog_locators(
    &mut self,
    store: &impl Store,
    from: Rev,
    (limit, target_bytes, ask_now): (usize, u64, bool),
  ) -> bool {
    let eligible = self.changelog_locator_mode
      || (self.changesets.sent.map.is_empty() && self.changeset_last.is_none());
    let Some((index, content)) = eligible.then(|| sized_locator_index(store)).flatten() else {
      return false;
    };
    let Some(log_number) = index.log_number(content, crate::index::Log::Changelog) else {
      return false;
    };
    let Some(first_rev) = self
      .changelog_scan
      .iter()
      .find(|entry| entry.rev >= from && self.missing.contains(entry.rev))
      .map(|entry| entry.rev)
    else {
      return false;
    };
    let Some(mut scan) = index.sized_entries_from_number(content, log_number, first_rev) else {
      return false;
    };
    let mut paired = Vec::new();
    let mut queued_bytes = 0_u64;
    let mut prev_rev: Option<u32> = None;
    for entry in &self.changelog_scan {
      if entry.rev < from || !self.missing.contains(entry.rev) {
        continue;
      }
      if entry.flags != 0 || prev_rev.is_some_and(|last| entry.rev <= last) {
        return false;
      }
      prev_rev = Some(entry.rev);
      let Some(locator) = advance_sized_locator_scan(&mut scan, entry.rev).and_then(|e| e.locator)
      else {
        return false;
      };
      let place_len = u64::from(locator.place_len);
      if !paired.is_empty() && queued_bytes.saturating_add(place_len) > target_bytes {
        break;
      }
      let Some(payload) =
        resolve_payload_cached(index, content, &mut self.payload_cache, locator.payload_idx)
      else {
        return false;
      };
      queued_bytes = queued_bytes.saturating_add(place_len);
      let pos = u64::from(entry.rev);
      let row = crate::render::StoredRevision {
        text: changelog_locator_key(pos),
        base: (locator.base_rev != crate::index::NONE)
          .then(|| changelog_locator_key(u64::from(locator.base_rev))),
        place: crate::render::StoredPlace {
          payload,
          offset: locator.place_offset,
          len: place_len,
          chunk: locator.chunk,
        },
      };
      paired.push((
        AskedItem {
          position: pos,
          node: entry.node,
          meta: None,
        },
        row,
      ));
      if paired.len() >= limit || queued_bytes >= target_bytes {
        break;
      }
    }
    if paired.is_empty() {
      return false;
    }
    crate::render::record_sized_locator_hits(to_u64(paired.len()));
    self.changelog_locator_mode = true;
    self.changesets.append_locator_rows(
      vec![(crate::push::intake::CHANGELOG_PATH.to_vec(), paired)],
      ask_now,
    );
    true
  }

  /// Proactively appends one successor batch of changelog `b'S'` locators into `changesets.ahead`
  /// as soon as all currently queued entries have chunks attached, keeping `ChunkPrefetch` busy.
  fn maybe_top_up_changelog_ahead(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.chunk_batch_cap.is_none()
      || !self.changelog_locator_mode
      || self.changesets.unfetched > 0
      || self.changesets.want.is_some()
    {
      return Ok(());
    }
    let Some(last_pos) = self.changesets.ahead.back().map(|ahead| ahead.position) else {
      return Ok(());
    };
    let Ok(next_rev) = u32::try_from(last_pos.saturating_add(1)) else {
      return Ok(());
    };
    let left = room.left();
    let limit = batch_row_limit::<Ahead>(store, left);
    let need_scan = self.changesets.ahead.len().saturating_add(limit);
    self.refill_changelog_scan(store, next_rev, need_scan, room)?;
    let target = self.ahead_target_bytes(left, 1);
    let _ = self.try_fill_changelog_locators(store, next_rev, (limit, target, false));
    Ok(())
  }

  /// Asks the changeset store for the next batch of missing changelog rows starting at `from`,
  /// using one sequential `b'S'` locator scan when available and falling back to `Want::Rows`.
  fn ask_changelog_rows(
    &mut self,
    store: &impl Store,
    from: Rev,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    let left = room.left();
    let limit = batch_row_limit::<Ahead>(store, left);
    self.refill_changelog_scan(store, from, limit, room)?;
    self.changesets.room = self.chunk_batch_room(left);
    self.changesets.raw_room = left.min(store.text_bytes_a_step());
    let target = self.ahead_target_bytes(left, AHEAD_PREFETCH_DEPTH);
    if self.try_fill_changelog_locators(store, from, (limit, target, true)) {
      return Ok(());
    }
    self.changelog_locator_mode = false;
    let mut items = Vec::new();
    let mut nodes = Vec::new();
    for entry in self.changelog_scan.iter().take(limit) {
      if entry.rev < from || !self.missing.contains(entry.rev) {
        continue;
      }
      items.push(AskedItem {
        position: u64::from(entry.rev),
        node: entry.node,
        meta: None,
      });
      nodes.push(entry.node);
    }
    let path = crate::push::intake::CHANGELOG_PATH.to_vec();
    self.changesets.asked = vec![(path.clone(), items)];
    self.changesets.want = Some(crate::render::Want::Rows {
      logs: vec![(path, nodes)],
    });
    Ok(())
  }

  /// Records a scanned manifest row's node in `manifest_nodes` when arriving in dense order and
  /// within the active table budget.
  fn note_manifest_node(&mut self, position: u64, node: Node, room: &mut Admission) {
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self.manifest_nodes.note(position, node, budget);
  }

  /// Refills `manifest_scan` from [`Store::manifest_batch_from`] so the next `position` is at the
  /// front; returns `Ok(None)` past the manifest log's end.
  fn peek_manifest_entry(
    &mut self,
    store: &impl Store,
    position: u64,
    room: &mut Admission,
  ) -> Result<Option<LogRowEntry>, Refusal> {
    while self
      .manifest_scan
      .front()
      .is_some_and(|entry| entry.position < position)
    {
      let _ = self.manifest_scan.pop_front();
    }
    if self
      .manifest_scan
      .front()
      .is_none_or(|entry| entry.position != position)
    {
      if self.manifest_done && position >= self.manifest_next {
        return Ok(None);
      }
      self.manifest_scan.clear();
      let limit = batch_row_limit::<LogRowEntry>(store, room.left());
      let mut batch = Vec::new();
      store.manifest_batch_from(position, limit, &mut batch)?;
      self.manifest_done = batch.len() < limit;
      if let Some(last) = batch.last() {
        self.manifest_next = last.position.saturating_add(1);
      }
      for entry in batch {
        self.note_manifest_node(entry.position, entry.node, room);
        self.manifest_scan.push_back(entry);
      }
    }
    Ok(
      self
        .manifest_scan
        .front()
        .copied()
        .filter(|entry| entry.position == position),
    )
  }

  /// Resolves `(parents, link, flags)` for a scanned manifest entry using `manifest_nodes` and
  /// `changelog_nodes`, falling back to [`Store::manifest_entry`] when deferred.
  fn resolve_manifest_header(
    &self,
    store: &impl Store,
    entry: &LogRowEntry,
    link: Rev,
  ) -> Result<([Node; 2], Node, u16), Refusal> {
    let link_node = self.resolve_changeset_node(store, Some(link))?;
    if let RowMeta::Indexed { parents, flags } = entry.meta
      && let (Some(p1), Some(p2)) = (
        resolve_position_node(&self.manifest_nodes, parents[0]),
        resolve_position_node(&self.manifest_nodes, parents[1]),
      )
    {
      return Ok(([p1, p2], link_node, flags));
    }
    let meta = store.manifest_entry(&entry.node).ok_or_else(no_manifest)?;
    Ok((meta.parents, link_node, meta.flags))
  }

  /// The manifest at `position` where a missing changeset links it, or the manifest group's end.
  /// Resident manifests emit at hand; let-go manifests stream from `manifests` with O(1) lookup
  /// over previously sent manifests (`manifests.sent`), emitting stored deltas against consecutive
  /// OR any earlier sent base (zero unnecessary fallbacks).
  fn manifest(
    &mut self,
    store: &impl Store,
    (position, sent): (u64, Option<(u64, Node)>),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    let Some(entry) = self.peek_manifest_entry(store, position, room)? else {
      return self.finish_manifests(room, out);
    };
    let following = position.saturating_add(1);
    let Some(link) = entry.link.filter(|link| self.missing.contains(*link)) else {
      let _ = self.manifest_scan.pop_front();
      return Ok(Some(At::Manifests(following, sent)));
    };
    if self.manifest_whole == Some(position) {
      let header = self.resolve_manifest_header(store, &entry, link)?;
      return self.emit_manifest_fallback(store, entry, header, room, out);
    }
    if self.manifests_resident {
      if self.emit_resident_manifest(store, entry, link, sent, room, out)? {
        self.needed_manifests.remove(&entry.node);
        let _ = self.manifest_scan.pop_front();
        return Ok(Some(At::Manifests(following, Some((position, entry.node)))));
      }
      self.manifests_resident = false;
    }
    if !self.stored_manifest(store, entry, link, sent, room, out)? {
      return Ok(Some(At::Manifests(position, sent)));
    }
    self.needed_manifests.remove(&entry.node);
    let _ = self.manifest_scan.pop_front();
    Ok(Some(At::Manifests(following, Some((position, entry.node)))))
  }

  /// Verifies all referenced manifests were present, closes the manifest group, frees manifest
  /// tables back to the active table budget, and transitions to `At::Files`.
  fn finish_manifests(
    &mut self,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    if !self.needed_manifests.is_empty() {
      return Err(no_manifest());
    }
    changegroup::put_end(out);
    if self.version.has_tree_list() {
      changegroup::put_end(out);
    }
    self.needed_manifests = HashSet::new();
    let budget = self.table_budget.as_mut().unwrap_or(room);
    budget.give_back(core::mem::take(&mut self.needed_manifests_charged));
    self.manifests.sent.clear(budget);
    self.manifests = Files::new(true);
    self.manifest_locator_mode = false;
    self.manifest_nodes.clear(budget);
    self.manifest_scan.clear();
    self.manifest_last = None;
    Ok(Some(At::Files { open: None }))
  }

  /// Emits a consecutive resident manifest delta against `sent_node`, returning `Ok(false)` (and
  /// refunding any temporary multi-window copy charge) when absent or resting on another base.
  fn emit_resident_manifest_delta(
    &mut self,
    store: &impl Store,
    entry: LogRowEntry,
    link_node: Node,
    (sent_position, sent_node): (u64, Node),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let emitted = room_transaction(room, |room| {
      let Some((_, parents, flags, delta)) = store
        .manifest_delta(entry.position, room)?
        .filter(|(base, ..)| *base == sent_position)
      else {
        return Ok(None);
      };
      self.put_delta(
        (entry.node, parents, link_node, flags),
        (sent_node, &delta),
        room,
        out,
      )?;
      Ok(Some(()))
    })?
    .is_some();
    if emitted {
      count_manifest_path(ManifestPath::AtHandDelta);
      self.manifest_deltas = self.manifest_deltas.saturating_add(1);
      self.manifest_last = None;
    }
    Ok(emitted)
  }

  /// Attempts to emit manifest `entry` at hand from the content store (stored delta on `sent` or
  /// whole text); returns `Ok(false)` when its content was let go to the changeset store.
  fn emit_resident_manifest(
    &mut self,
    store: &impl Store,
    entry: LogRowEntry,
    link: Rev,
    sent: Option<(u64, Node)>,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let link_node = self.resolve_changeset_node(store, Some(link))?;
    if let Some(sent_pair) = sent
      && self.emit_resident_manifest_delta(store, entry, link_node, sent_pair, room, out)?
    {
      return Ok(true);
    }
    let Some(text_id) = room_transaction(room, |room| {
      let Some(logged) = store.manifest(&entry.node, room)? else {
        return Ok(None);
      };
      self.put(
        (entry.node, logged.parents, link_node, logged.flags),
        &logged.text,
        room,
        out,
      )?;
      Ok(Some(*blake3::hash(&logged.text).as_bytes()))
    })?
    else {
      return Ok(false);
    };
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self
      .manifests
      .sent
      .insert_bounded(text_id, entry.node, budget);
    self.manifest_last = Some((text_id, entry.node));
    count_manifest_path(ManifestPath::AtHandWhole);
    Ok(true)
  }

  /// Emits a let-go manifest from `manifests.ahead`, falling back to resident storage if unlanded
  /// (`row: None`), or to [`LogTexts`] only when its stored delta base was never sent earlier.
  fn stored_manifest(
    &mut self,
    store: &impl Store,
    entry: LogRowEntry,
    link: Rev,
    sent: Option<(u64, Node)>,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    if core::mem::take(&mut self.manifests.unkept) {
      return Err(no_manifest());
    }
    if self
      .manifests
      .ahead
      .front()
      .is_none_or(|ahead| ahead.position != entry.position)
    {
      self.manifests.clear_ahead();
      self.ask_manifest_rows(store, entry.position, room)?;
      return Ok(false);
    }
    if self
      .manifests
      .ahead
      .front()
      .is_some_and(|ahead| ahead.row.is_none())
    {
      if self.emit_resident_manifest(store, entry, link, sent, room, out)? {
        self.manifests.pop_front_ahead();
        if self.manifests.ahead.is_empty() {
          self.manifests_resident = true;
        }
        return Ok(true);
      }
      return Err(no_manifest());
    }
    if self
      .manifests
      .ahead
      .front()
      .is_some_and(|ahead| ahead.chunk.is_none())
    {
      let chunk_room = self.chunk_batch_room(room.left());
      self
        .manifests
        .ask_chunks_capped(chunk_room, store.text_bytes_a_step());
      return Ok(false);
    }
    let header = self.resolve_manifest_header(store, &entry, link)?;
    let emitted = self.emit_stored_manifest(store, entry, header, room, out)?;
    if emitted {
      self.maybe_top_up_manifest_ahead(store, room)?;
    }
    Ok(emitted)
  }

  /// Emits the ready front `manifests.ahead` item against `manifest_last` (`StoredDelta`), any
  /// earlier sent manifest in `manifests.sent` (`StoredParentDelta`), `NULL_NODE` (`StoredWhole`),
  /// or initiates `manifest_whole` fallback (`StoredFallback`) when its base was never sent.
  fn emit_stored_manifest(
    &mut self,
    store: &impl Store,
    entry: LogRowEntry,
    (parents, link, flags): ([Node; 2], Node, u16),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let Some(ahead) = self.manifests.ahead.front() else {
      return Ok(false);
    };
    let Some(row) = ahead.row else {
      return Err(no_manifest());
    };
    let front_chunk = self.manifests.front_chunk().ok_or_else(no_manifest)?;
    let matched = row.base.and_then(|base| {
      self
        .manifest_last
        .filter(|(text, _)| *text == base)
        .map(|(_, sent_node)| (sent_node, ManifestPath::StoredDelta))
        .or_else(|| {
          self
            .manifests
            .sent
            .get(&base)
            .copied()
            .map(|sent_node| (sent_node, ManifestPath::StoredParentDelta))
        })
    });
    if row.base.is_none() || matched.is_some() {
      let plain = resolve_front_plain(
        &mut self.decoder,
        &row.place,
        front_chunk,
        room.left(),
        store.step_copy(),
      )?;
      match matched {
        Some((base_node, path)) => {
          put_delta_version(
            (entry.node, parents, link, flags),
            self.version,
            (base_node, plain),
            room,
            out,
          )?;
          self.manifest_deltas = self.manifest_deltas.saturating_add(1);
          count_manifest_path(path);
        }
        None => {
          put_whole(
            (entry.node, parents, link, flags),
            self.version,
            plain,
            room,
            out,
          )?;
          count_manifest_path(ManifestPath::StoredWhole);
        }
      }
      self.manifests.pop_front_ahead();
      let budget = self.table_budget.as_mut().unwrap_or(room);
      self
        .manifests
        .sent
        .insert_bounded(row.text, entry.node, budget);
      self.manifest_last = Some((row.text, entry.node));
      return Ok(true);
    }
    self.manifests.pop_front_ahead();
    let left = room.left();
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self
      .manifests
      .sent
      .insert_bounded(row.text, entry.node, budget);
    self.manifest_last = Some((row.text, entry.node));
    self.manifest_whole = Some(entry.position);
    self.ask_single_log_text(store, WholeLog::Manifest, entry.node, left)?;
    Ok(false)
  }

  /// Completes a manifest whose stored delta base was absent by emitting its rebuilt full text
  /// against `NULL_NODE` (atomic with respect to `PastAdmission` via [`LogTexts::peek`]).
  fn emit_manifest_fallback(
    &mut self,
    store: &impl Store,
    entry: LogRowEntry,
    (parents, link, flags): ([Node; 2], Node, u16),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    let Some(peeked) = self.logs.peek(&entry.node) else {
      self.ask_single_log_text(store, WholeLog::Manifest, entry.node, room.left())?;
      return Ok(Some(At::Manifests(entry.position, None)));
    };
    let need = to_u64(
      peeked
        .len()
        .saturating_mul(2)
        .saturating_add(delta::HUNK_HEADER_LEN),
    );
    require_room(room, need)?;
    let Some(text) = self.logs.take(&entry.node) else {
      return Err(no_manifest());
    };
    room.charge(to_u64(text.len()))?;
    self.put((entry.node, parents, link, flags), &text, room, out)?;
    self.manifest_whole = None;
    self.needed_manifests.remove(&entry.node);
    count_manifest_path(ManifestPath::StoredFallback);
    let _ = self.manifest_scan.pop_front();
    Ok(Some(At::Manifests(
      entry.position.saturating_add(1),
      Some((entry.position, entry.node)),
    )))
  }

  /// Extends `self.manifest_scan` up to `limit` entries starting past the current tail (or `position`).
  fn refill_manifest_scan(
    &mut self,
    store: &impl Store,
    position: u64,
    limit: usize,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.manifest_scan.len() >= limit || self.manifest_done {
      return Ok(());
    }
    let start = self
      .manifest_scan
      .back()
      .map_or(position, |last| last.position.saturating_add(1));
    let want = limit.saturating_sub(self.manifest_scan.len());
    let mut batch = Vec::new();
    store.manifest_batch_from(start, want, &mut batch)?;
    self.manifest_done = batch.len() < want;
    if let Some(last) = batch.last() {
      self.manifest_next = last.position.saturating_add(1);
    }
    for entry in batch {
      self.note_manifest_node(entry.position, entry.node, room);
      self.manifest_scan.push_back(entry);
    }
    Ok(())
  }

  /// Resolves ascending missing manifest entries starting at `position` from sequential
  /// `HgIndex` `b'S'` locators up to `limit` rows and `target_bytes` compressed bytes.
  fn try_fill_manifest_locators_from(
    &mut self,
    store: &impl Store,
    position: u64,
    (limit, target_bytes, ask_now): (usize, u64, bool),
  ) -> bool {
    let eligible = self.manifest_locator_mode
      || (self.manifests.sent.map.is_empty() && self.manifest_last.is_none());
    if !eligible {
      return false;
    }
    let paired = match self.scan_manifest_locators_direct(store, position, limit, target_bytes) {
      Some(paired) => paired,
      None => self.scan_manifest_locators_via_store(store, position, limit, target_bytes),
    };
    if paired.is_empty() {
      return false;
    }
    crate::render::record_sized_locator_hits(to_u64(paired.len()));
    self.manifest_locator_mode = true;
    self.manifests.append_locator_rows(
      vec![(crate::push::intake::MANIFEST_PATH.to_vec(), paired)],
      ask_now,
    );
    true
  }

  /// Streams manifest `b'S'` locators incrementally directly from `HgIndex`, stopping immediately
  /// once `limit` rows or `target_bytes` compressed bytes are queued; returns `None` when the
  /// store does not expose `revlogs()`.
  fn scan_manifest_locators_direct(
    &mut self,
    store: &impl Store,
    position: u64,
    limit: usize,
    target_bytes: u64,
  ) -> Option<Vec<AskedStoredRevision>> {
    let (index, content) = sized_locator_index(store)?;
    let log_number = index.log_number(content, crate::index::Log::Manifest)?;
    let first_pos = self
      .manifest_scan
      .iter()
      .find(|e| e.position >= position && e.link.is_some_and(|l| self.missing.contains(l)))
      .and_then(|e| u32::try_from(e.position).ok())?;
    let mut scan = index.sized_entries_from_number(content, log_number, first_pos)?;
    let mut paired = Vec::new();
    let mut queued_bytes = 0_u64;
    let mut prev_pos: Option<u32> = None;
    for entry in &self.manifest_scan {
      if entry.position < position || !entry.link.is_some_and(|l| self.missing.contains(l)) {
        continue;
      }
      let RowMeta::Indexed { flags: 0, .. } = entry.meta else {
        return Some(Vec::new());
      };
      let Ok(want) = u32::try_from(entry.position) else {
        return Some(Vec::new());
      };
      if prev_pos.is_some_and(|last| want <= last) {
        return Some(Vec::new());
      }
      prev_pos = Some(want);
      let Some(locator) = advance_sized_locator_scan(&mut scan, want).and_then(|e| e.locator)
      else {
        return Some(Vec::new());
      };
      let place_len = u64::from(locator.place_len);
      if !paired.is_empty() && queued_bytes.saturating_add(place_len) > target_bytes {
        break;
      }
      let Some(payload) =
        resolve_payload_cached(index, content, &mut self.payload_cache, locator.payload_idx)
      else {
        return Some(Vec::new());
      };
      queued_bytes = queued_bytes.saturating_add(place_len);
      paired.push((
        AskedItem {
          position: entry.position,
          node: entry.node,
          meta: None,
        },
        crate::render::StoredRevision {
          text: manifest_locator_key(entry.position),
          base: (locator.base_rev != crate::index::NONE)
            .then(|| manifest_locator_key(u64::from(locator.base_rev))),
          place: crate::render::StoredPlace {
            payload,
            offset: locator.place_offset,
            len: place_len,
            chunk: locator.chunk,
          },
        },
      ));
      if paired.len() >= limit || queued_bytes >= target_bytes {
        break;
      }
    }
    Some(paired)
  }

  /// Fallback manifest locator resolver through [`Store::manifest_sized_locators`] for stores that
  /// provide locators without exposing raw `revlogs()`.
  fn scan_manifest_locators_via_store(
    &self,
    store: &impl Store,
    position: u64,
    limit: usize,
    target_bytes: u64,
  ) -> Vec<AskedStoredRevision> {
    let mut items = Vec::new();
    let mut positions = Vec::new();
    for entry in &self.manifest_scan {
      if entry.position < position || !entry.link.is_some_and(|l| self.missing.contains(l)) {
        continue;
      }
      let RowMeta::Indexed { flags: 0, .. } = entry.meta else {
        return Vec::new();
      };
      items.push(AskedItem {
        position: entry.position,
        node: entry.node,
        meta: None,
      });
      positions.push(entry.position);
      if items.len() >= limit {
        break;
      }
    }
    if items.is_empty() {
      return Vec::new();
    }
    let Some(locators) = store
      .manifest_sized_locators(&positions)
      .filter(|locs| locs.len() == items.len())
    else {
      return Vec::new();
    };
    let mut paired = Vec::with_capacity(items.len());
    let mut queued_bytes = 0_u64;
    for (item, (place, base_rev)) in items.into_iter().zip(locators) {
      if !paired.is_empty() && queued_bytes.saturating_add(place.len) > target_bytes {
        break;
      }
      queued_bytes = queued_bytes.saturating_add(place.len);
      paired.push((
        item.clone(),
        crate::render::StoredRevision {
          text: manifest_locator_key(item.position),
          base: (base_rev != crate::index::NONE).then(|| manifest_locator_key(u64::from(base_rev))),
          place,
        },
      ));
    }
    paired
  }

  /// Proactively appends one successor batch of manifest `b'S'` locators into `manifests.ahead`
  /// as soon as all currently queued entries have chunks attached.
  fn maybe_top_up_manifest_ahead(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.chunk_batch_cap.is_none()
      || !self.manifest_locator_mode
      || self.manifests.unfetched > 0
      || self.manifests.want.is_some()
    {
      return Ok(());
    }
    let Some(last_pos) = self.manifests.ahead.back().map(|ahead| ahead.position) else {
      return Ok(());
    };
    let next_pos = last_pos.saturating_add(1);
    let left = room.left();
    let limit = batch_row_limit::<Ahead>(store, left);
    let need_scan = self.manifests.ahead.len().saturating_add(limit);
    self.refill_manifest_scan(store, next_pos, need_scan, room)?;
    let target = self.ahead_target_bytes(left, 1);
    let _ = self.try_fill_manifest_locators_from(store, next_pos, (limit, target, false));
    Ok(())
  }

  /// Asks the changeset store for the next batch of manifest rows from `position` on, scanning
  /// sequentially via `b'S'` locators when available and falling back to `Want::Rows`.
  fn ask_manifest_rows(
    &mut self,
    store: &impl Store,
    position: u64,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    let left = room.left();
    let limit = batch_row_limit::<Ahead>(store, left);
    self.refill_manifest_scan(store, position, limit, room)?;
    self.manifests.room = self.chunk_batch_room(left);
    self.manifests.raw_room = left.min(store.text_bytes_a_step());
    let target = self.ahead_target_bytes(left, AHEAD_PREFETCH_DEPTH);
    if self.try_fill_manifest_locators_from(store, position, (limit, target, true)) {
      return Ok(());
    }
    self.manifest_locator_mode = false;
    let mut items = Vec::new();
    let mut nodes = Vec::new();
    for entry in self.manifest_scan.iter().take(limit) {
      if entry.position < position || !entry.link.is_some_and(|link| self.missing.contains(link)) {
        continue;
      }
      items.push(AskedItem {
        position: entry.position,
        node: entry.node,
        meta: None,
      });
      nodes.push(entry.node);
    }
    let path = crate::push::intake::MANIFEST_PATH.to_vec();
    self.manifests.asked = vec![(path.clone(), items)];
    self.manifests.want = Some(crate::render::Want::Rows {
      logs: vec![(path, nodes)],
    });
    Ok(())
  }

  /// Emits the next file revision from `files.ahead`, scanning file logs in contiguous batches via
  /// [`Store::file_batch_from`] with O(1) parent and link resolution.
  fn file(
    &mut self,
    store: &impl Store,
    open: Option<Vec<u8>>,
    (room, coalescing): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    if self.files.unkept {
      return Err(Refusal::Store {
        what: "a file revision the changeset store keeps no row of",
      });
    }
    if self.files.ahead.is_empty() {
      if !self.ask_file_rows(store, open.as_deref(), room)? {
        if open.is_some() {
          changegroup::put_end(out);
        }
        changegroup::put_end(out);
        let budget = self.table_budget.as_mut().unwrap_or(room);
        self.files.sent.clear(budget);
        self.file_locator_mode = false;
        self.last_file_log_number = None;
        self.file_last = None;
        self.file_whole = FileWhole::Idle;
        self.file_log_nodes.clear(budget);
        self.changelog_nodes.clear(budget);
        return Ok(None);
      }
      return Ok(Some(At::Files { open }));
    }
    if self
      .files
      .ahead
      .front()
      .is_some_and(|ahead| ahead.chunk.is_none())
    {
      let chunk_room = self.chunk_batch_room(room.left());
      self
        .files
        .ask_chunks_capped(chunk_room, store.text_bytes_a_step());
      return Ok(Some(At::Files { open }));
    }
    let next = self.emit_file_ahead(store, open, (room, coalescing), out)?;
    if self.files.want.is_none() {
      let next_open = match &next {
        Some(At::Files { open }) => open.as_deref(),
        _ => None,
      };
      self.maybe_top_up_file_ahead(store, next_open, room)?;
    }
    Ok(next)
  }

  /// Closes the previous file group (if any), writes the header of `path`, and resets per-file
  /// delta-base caches when transitioning to a new file log.
  fn open_file_group(
    &mut self,
    (had_open, opening_new, locator_key): (bool, bool, bool),
    path: &[u8],
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<(), Refusal> {
    open_file_group_parts(
      (had_open, opening_new, locator_key),
      path,
      (
        &mut self.files.sent,
        &mut self.file_last,
        &mut self.file_locator_mode,
        self.table_budget.as_mut(),
      ),
      room,
      out,
    )
  }

  /// Pops the emitted front `files.ahead` item, updates bounded delta caches (`file_last` +
  /// `files.sent`), and increments the matching non-vacuity counter.
  fn finish_file_revision(
    &mut self,
    text_id: [u8; 32],
    node: Node,
    room: &mut Admission,
    as_stored: bool,
  ) {
    self.files.pop_front_ahead();
    let budget = self.table_budget.as_mut().unwrap_or(room);
    self.files.sent.insert_bounded(text_id, node, budget);
    self.file_last = Some((text_id, node));
    if as_stored {
      self.files.stored = self.files.stored.saturating_add(1);
    } else {
      self.files_whole_sent = self.files_whole_sent.saturating_add(1);
    }
  }

  /// Emits the front `files.ahead` revision via `Want::Texts` when its stored delta base was
  /// evicted from `files.sent` (or absent from this answer), staying atomic across `PastAdmission`
  /// and avoiding spent-room `Want::Texts` asks while coalescing.
  fn emit_file_fallback(
    &mut self,
    open: Option<Vec<u8>>,
    opening_new: bool,
    (row, header): (crate::render::StoredRevision, ([Node; 2], Node, u16)),
    (room, coalescing): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    match &self.file_whole {
      FileWhole::Ready { text, .. } => {
        let need = to_u64(text.len().saturating_add(delta::HUNK_HEADER_LEN));
        require_room(room, need)?;
        let Some(ahead) = self.files.ahead.front() else {
          return Ok(Some(At::Files { open }));
        };
        let node = ahead.node;
        let locator_key = ahead.locator_key;
        let next_open = if opening_new {
          let found = self
            .files
            .front_path()
            .ok_or(Refusal::Store {
              what: "a file revision",
            })?
            .to_vec();
          self.open_file_group((open.is_some(), true, locator_key), &found, room, out)?;
          Some(found)
        } else {
          open
        };
        let FileWhole::Ready { text, sent_key } = core::mem::take(&mut self.file_whole) else {
          return Err(Refusal::Store {
            what: "a file revision",
          });
        };
        let (parents, link, flags) = header;
        self.put((node, parents, link, flags), &text, room, out)?;
        self.finish_file_revision(sent_key, node, room, false);
        Ok(Some(At::Files { open: next_open }))
      }
      FileWhole::Past { left, .. } if room.left() <= *left => {
        Err(Refusal::PastAdmission(PastAdmission {
          asked: left.saturating_add(1),
          left: room.left(),
        }))
      }
      FileWhole::Resolved { text_id, sent_key }
      | FileWhole::Past {
        text_id, sent_key, ..
      } => {
        if coalescing {
          return Ok(Some(At::Files { open }));
        }
        let text_id = *text_id;
        let sent_key = *sent_key;
        let most = room.left();
        self.file_whole = FileWhole::Asking {
          most,
          text_id,
          sent_key,
        };
        self.files.want = Some(crate::render::Want::Texts {
          texts: vec![text_id],
          most,
        });
        Ok(Some(At::Files { open }))
      }
      FileWhole::Idle => {
        if coalescing {
          return Ok(Some(At::Files { open }));
        }
        let most = room.left();
        self.file_whole = FileWhole::Asking {
          most,
          text_id: row.text,
          sent_key: row.text,
        };
        self.files.want = Some(crate::render::Want::Texts {
          texts: vec![row.text],
          most,
        });
        Ok(Some(At::Files { open }))
      }
      FileWhole::Asking { .. } | FileWhole::FetchingRow { .. } => Err(Refusal::Store {
        what: "a file revision",
      }),
    }
  }

  /// Emits the front ready `files.ahead` item atomically with respect to `PastAdmission`, falling
  /// back to `Want::Texts` when its stored delta base was evicted from `files.sent`.
  fn emit_file_ahead(
    &mut self,
    store: &impl Store,
    open: Option<Vec<u8>>,
    (room, coalescing): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<Option<At>, Refusal> {
    let Some(ahead) = self.files.ahead.front() else {
      return Ok(Some(At::Files { open }));
    };
    let Some(row) = ahead.row else {
      return Err(Refusal::Store {
        what: "a file revision the changeset store keeps no row of",
      });
    };
    let path_slice = self.files.front_path().ok_or(Refusal::Store {
      what: "a file revision",
    })?;
    let header = match ahead.meta {
      Some(meta) => meta,
      None => {
        let entry = store
          .file_entry(path_slice, &ahead.node)
          .ok_or(Refusal::Store {
            what: "a file revision",
          })?;
        (entry.parents, entry.link, entry.flags)
      }
    };
    if self.files.front_chunk().is_none() {
      return Err(Refusal::Store {
        what: "a file revision",
      });
    }
    let opening_new = open.as_deref() != Some(path_slice);
    let base_node = row.base.and_then(|base| {
      if opening_new {
        return None;
      }
      self
        .file_last
        .filter(|(text, _)| *text == base)
        .map(|(_, sent_node)| sent_node)
        .or_else(|| self.files.sent.get(&base).copied())
    });
    if row.base.is_some() && base_node.is_none() {
      if ahead.locator_key && matches!(self.file_whole, FileWhole::Idle) {
        let path_vec = path_slice.to_vec();
        let node = ahead.node;
        self.file_whole = FileWhole::FetchingRow { sent_key: row.text };
        self.files.want = Some(crate::render::Want::Rows {
          logs: vec![(path_vec, vec![node])],
        });
        return Ok(Some(At::Files { open }));
      }
      return self.emit_file_fallback(open, opening_new, (row, header), (room, coalescing), out);
    }
    let node = ahead.node;
    let locator_key = ahead.locator_key;
    let front_chunk =
      front_chunk_in(&self.files.ahead, &self.files.chunk_batches).ok_or(Refusal::Store {
        what: "a file revision",
      })?;
    let plain = resolve_front_plain(
      &mut self.decoder,
      &row.place,
      front_chunk,
      room.left(),
      store.step_copy(),
    )?;
    let hunk = if base_node.is_none() {
      delta::HUNK_HEADER_LEN
    } else {
      0
    };
    require_room(room, to_u64(plain.len().saturating_add(hunk)))?;
    let next_open = if opening_new {
      let found = self
        .files
        .ahead
        .front()
        .and_then(|entry| self.files.paths.get(entry.path))
        .ok_or(Refusal::Store {
          what: "a file revision",
        })?
        .to_vec();
      open_file_group_parts(
        (open.is_some(), true, locator_key),
        &found,
        (
          &mut self.files.sent,
          &mut self.file_last,
          &mut self.file_locator_mode,
          self.table_budget.as_mut(),
        ),
        room,
        out,
      )?;
      Some(found)
    } else {
      open
    };
    let (parents, link, flags) = header;
    match base_node {
      None => put_whole((node, parents, link, flags), self.version, plain, room, out)?,
      Some(base) => put_delta_version(
        (node, parents, link, flags),
        self.version,
        (base, plain),
        room,
        out,
      )?,
    }
    self.finish_file_revision(row.text, node, room, true);
    Ok(Some(At::Files { open: next_open }))
  }

  /// Pops the next scanned `(path, LogRowEntry)` from `file_groups`, refilling from
  /// [`Store::file_batch_from`] within `limit` rows when empty.
  fn pop_file_scan(
    &mut self,
    store: &impl Store,
    limit: usize,
  ) -> Result<Option<(Vec<u8>, LogRowEntry)>, Refusal> {
    loop {
      if let Some((path, entries)) = self.file_groups.front_mut() {
        if let Some(entry) = entries.pop_front() {
          let owned = path.clone();
          if entries.is_empty() {
            let _ = self.file_groups.pop_front();
          }
          return Ok(Some((owned, entry)));
        }
        let _ = self.file_groups.pop_front();
      }
      if self.file_done {
        return Ok(None);
      }
      let mut groups = Vec::new();
      let scanned = store.file_batch_from(
        (&self.file_next.0, self.file_next.1),
        limit.max(1),
        &mut groups,
      )?;
      self.file_done = scanned < limit.max(1);
      if let Some((last_path, last_entries)) = groups.last()
        && let Some(last_entry) = last_entries.last()
      {
        self.file_next = (last_path.clone(), last_entry.position.saturating_add(1));
      }
      for (path, entries) in groups {
        self
          .file_groups
          .push_back((path, entries.into_iter().collect()));
      }
      if scanned == 0 {
        return Ok(None);
      }
    }
  }

  /// Tracks per-file node table and resolves pre-indexed metadata for one file row when possible.
  fn resolve_file_meta(
    &mut self,
    store: &impl Store,
    path: &[u8],
    entry: &LogRowEntry,
    link: Rev,
    room: &mut Admission,
  ) -> Result<Option<([Node; 2], Node, u16)>, Refusal> {
    let budget = self.table_budget.as_mut().unwrap_or(room);
    if self.file_log_path.as_slice() != path {
      self.file_log_path.clear();
      self.file_log_path.extend_from_slice(path);
      self.file_log_nodes.clear(budget);
    }
    self.file_log_nodes.note(entry.position, entry.node, budget);
    let RowMeta::Indexed { parents, flags } = entry.meta else {
      return Ok(None);
    };
    let (Some(p1), Some(p2)) = (
      resolve_position_node(&self.file_log_nodes, parents[0]),
      resolve_position_node(&self.file_log_nodes, parents[1]),
    ) else {
      return Ok(None);
    };
    let link_node = self.resolve_changeset_node(store, Some(link))?;
    Ok(Some(([p1, p2], link_node, flags)))
  }

  /// Refills `self.file_groups` from [`Store::file_batch_from`] when empty; returns `Ok(false)` at EOF.
  fn ensure_file_groups(&mut self, store: &impl Store, limit: usize) -> Result<bool, Refusal> {
    while self
      .file_groups
      .front()
      .is_some_and(|(_, entries)| entries.is_empty())
    {
      let _ = self.file_groups.pop_front();
    }
    if !self.file_groups.is_empty() {
      return Ok(true);
    }
    if self.file_done {
      return Ok(false);
    }
    let mut groups = Vec::new();
    let scanned = store.file_batch_from(
      (&self.file_next.0, self.file_next.1),
      limit.max(1),
      &mut groups,
    )?;
    self.file_done = scanned < limit.max(1);
    if let Some((last_path, last_entries)) = groups.last()
      && let Some(last_entry) = last_entries.last()
    {
      self.file_next = (last_path.clone(), last_entry.position.saturating_add(1));
    }
    for (path, entries) in groups {
      self
        .file_groups
        .push_back((path, entries.into_iter().collect()));
    }
    Ok(scanned > 0)
  }

  /// Resolves `path`'s immutable `HgIndex` log number, reusing the single-entry cache across
  /// batches of the same file log.
  fn resolve_file_log_number(
    &mut self,
    index: &crate::index::HgIndex,
    content: &slates_vcs::ContentStore,
    path: &[u8],
  ) -> Option<u32> {
    if let Some((cached_path, number)) = &self.last_file_log_number
      && cached_path.as_slice() == path
    {
      return Some(*number);
    }
    let number = index.log_number(content, crate::index::Log::File(path))?;
    self.last_file_log_number = Some((path.to_vec(), number));
    Some(number)
  }

  /// Resolves one front `file_groups` entry via sequential `b'S'` locators without consuming it
  /// unless every selected revision has `flags == 0` and a valid locator. Returns `(log_number,
  /// count_to_take, locators)` or `None` to stop locator filling without mutating `file_groups`.
  fn peek_front_file_locators(
    &mut self,
    (index, content): (&crate::index::HgIndex, &slates_vcs::ContentStore),
    max_rows: usize,
  ) -> Option<PeekedFileLocators> {
    let (path, positions, take_count) = {
      let (path, entries) = self.file_groups.front()?;
      let mut positions = Vec::new();
      let mut take_count = 0_usize;
      for entry in entries {
        if take_count >= max_rows {
          break;
        }
        take_count = take_count.saturating_add(1);
        if entry.link.is_some_and(|link| self.missing.contains(link)) {
          let RowMeta::Indexed { flags: 0, .. } = entry.meta else {
            return None;
          };
          positions.push(entry.position);
        }
      }
      (path.clone(), positions, take_count)
    };
    if positions.is_empty() {
      return Some((0, take_count, Vec::new()));
    }
    let log_number = self.resolve_file_log_number(index, content, &path)?;
    let locators = resolve_log_locators(
      (index, content),
      &mut self.payload_cache,
      log_number,
      &positions,
    )?;
    Some((log_number, take_count, locators))
  }

  /// Consumes `take_count` rows from the front `file_groups` entry and pairs missing revisions with
  /// pre-resolved `locators`, updating `file_log_nodes` in exact log order.
  fn consume_front_file_group(
    &mut self,
    store: &impl Store,
    (log_number, take_count, locators): PeekedFileLocators,
    room: &mut Admission,
  ) -> Result<(LocatorFileGroup, u64), Refusal> {
    let mut loc_iter = locators.into_iter();
    let mut paired = Vec::new();
    let mut group_bytes = 0_u64;
    let Some((path, entries)) = self.file_groups.front_mut() else {
      return Ok(((Vec::new(), paired), 0));
    };
    let path_owned = path.clone();
    let mut drained = Vec::with_capacity(take_count);
    for _ in 0..take_count {
      if let Some(entry) = entries.pop_front() {
        drained.push(entry);
      }
    }
    if entries.is_empty() {
      let _ = self.file_groups.pop_front();
    }
    for entry in drained {
      if let Some(link) = entry.link.filter(|link| self.missing.contains(*link)) {
        let meta = self.resolve_file_meta(store, &path_owned, &entry, link, room)?;
        let Some((place, base_rev)) = loc_iter.next() else {
          return Err(Refusal::Store {
            what: "a file revision",
          });
        };
        group_bytes = group_bytes.saturating_add(place.len);
        let row = crate::render::StoredRevision {
          text: file_locator_key(log_number, entry.position),
          base: (base_rev != crate::index::NONE)
            .then(|| file_locator_key(log_number, u64::from(base_rev))),
          place,
        };
        paired.push((
          AskedItem {
            position: entry.position,
            node: entry.node,
            meta,
          },
          row,
        ));
      } else if self.file_log_path.as_slice() == path_owned.as_slice() {
        let budget = self.table_budget.as_mut().unwrap_or(room);
        self.file_log_nodes.note(entry.position, entry.node, budget);
      }
    }
    Ok(((path_owned, paired), group_bytes))
  }

  /// Returns whether the front `file_groups` entry is a continuation of `open_path` containing
  /// missing revisions that must stay in `Want::Rows` key space (`file_locator_mode == false`).
  fn front_group_locked_to_rows(&self, open_path: Option<&[u8]>) -> bool {
    if self.file_locator_mode {
      return false;
    }
    let Some((front_path, entries)) = self.file_groups.front() else {
      return false;
    };
    open_path == Some(front_path.as_slice())
      && entries
        .iter()
        .any(|entry| entry.link.is_some_and(|link| self.missing.contains(link)))
  }

  /// Fills `self.files.ahead` via sequential `HgIndex` `b'S'` locator scans up to `target_bytes`
  /// compressed bytes (and `limit` rows); returns `Ok(true)` if any locator rows were queued.
  ///
  /// Any new file group (`open_path != Some(front_path)`) is eligible for `b'S'` locator mode
  /// regardless of the prior file's `file_locator_mode`, because [`open_file_group_parts`] resets
  /// `files.sent` and `file_last` upon opening the new file; continuation rows of `open_path` stay
  /// in `Want::Rows` key space when `file_locator_mode == false`.
  fn try_fill_file_locators(
    &mut self,
    store: &impl Store,
    open_path: Option<&[u8]>,
    (limit, target_bytes, ask_now): (usize, u64, bool),
    room: &mut Admission,
  ) -> Result<bool, Refusal> {
    let Some((index, content)) = sized_locator_index(store) else {
      return Ok(false);
    };
    let mut paired_groups: Vec<LocatorFileGroup> = Vec::new();
    let mut queued_rows = 0_usize;
    let mut queued_bytes = 0_u64;
    let mut hits = 0_u64;
    let scan_step = batch_row_limit::<Ahead>(store, room.left());
    while queued_rows < limit && (queued_bytes < target_bytes || paired_groups.is_empty()) {
      let fetch_rows = limit.saturating_sub(queued_rows).min(scan_step).max(1);
      if !self.ensure_file_groups(store, fetch_rows)? || self.front_group_locked_to_rows(open_path)
      {
        break;
      }
      let remaining = limit.saturating_sub(queued_rows);
      let Some(peeked) = self.peek_front_file_locators((index, content), remaining) else {
        break;
      };
      let consumed = peeked.1;
      let ((path, paired), group_bytes) = self.consume_front_file_group(store, peeked, room)?;
      queued_rows = queued_rows.saturating_add(consumed);
      queued_bytes = queued_bytes.saturating_add(group_bytes);
      if !paired.is_empty() {
        hits = hits.saturating_add(to_u64(paired.len()));
        match paired_groups.last_mut() {
          Some((last_path, last_items)) if *last_path == path => last_items.extend(paired),
          _ => paired_groups.push((path, paired)),
        }
      }
    }
    if paired_groups.is_empty() {
      return Ok(false);
    }
    crate::render::record_sized_locator_hits(hits);
    self.file_locator_mode = true;
    self.files.append_locator_rows(paired_groups, ask_now);
    Ok(true)
  }

  /// Proactively appends one successor batch of file `b'S'` locators into `files.ahead` as soon as
  /// all currently queued entries have chunks attached, keeping `ChunkPrefetch` overlapped.
  fn maybe_top_up_file_ahead(
    &mut self,
    store: &impl Store,
    open_path: Option<&[u8]>,
    room: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.chunk_batch_cap.is_none()
      || !self.file_locator_mode
      || self.files.unfetched > 0
      || self.files.want.is_some()
      || (self.file_done && self.file_groups.is_empty())
    {
      return Ok(());
    }
    let left = room.left();
    let limit = batch_row_limit::<Ahead>(store, left);
    let target = self.ahead_target_bytes(left, 1);
    let _ = self.try_fill_file_locators(store, open_path, (limit, target, false), room)?;
    Ok(())
  }

  /// Returns `true` when `asked` already holds `Want::Rows` fallback rows for one file and the
  /// front scanned group is a different file path in a locator-capable store (stopping the
  /// fallback at the file boundary so the next file immediately recovers `b'S'` locators).
  fn rows_fallback_at_file_boundary(&self, asked: &AskedRows, has_locators: bool) -> bool {
    has_locators
      && asked.last().is_some_and(|(cur, _)| {
        self
          .file_groups
          .front()
          .is_some_and(|(next, _)| next != cur)
      })
  }

  /// Scans file rows in contiguous batches via sequential `b'S'` locators when available, falling
  /// back to [`crate::render::Want::Rows`]; returns `Ok(false)` at EOF when no revisions remain.
  fn ask_file_rows(
    &mut self,
    store: &impl Store,
    open_path: Option<&[u8]>,
    room: &mut Admission,
  ) -> Result<bool, Refusal> {
    let left = room.left();
    self.files.room = self.chunk_batch_room(left);
    self.files.raw_room = left.min(store.text_bytes_a_step());
    let limit = batch_row_limit::<Ahead>(store, left).max(1);
    let target = self.ahead_target_bytes(left, AHEAD_PREFETCH_DEPTH);
    if self.try_fill_file_locators(store, open_path, (limit, target, true), room)? {
      return Ok(true);
    }
    self.file_locator_mode = false;
    let has_locators = sized_locator_index(store).is_some();
    let mut asked: AskedRows = Vec::new();
    let mut taken = 0_usize;
    let mut scanned = 0_usize;
    while taken < limit && scanned < limit {
      if !self.ensure_file_groups(store, limit.saturating_sub(scanned))?
        || self.rows_fallback_at_file_boundary(&asked, has_locators)
      {
        break;
      }
      let Some((found, entry)) = self.pop_file_scan(store, limit.saturating_sub(scanned))? else {
        break;
      };
      scanned = scanned.saturating_add(1);
      if let Some(link) = entry.link.filter(|link| self.missing.contains(*link)) {
        let meta = self.resolve_file_meta(store, &found, &entry, link, room)?;
        let item = AskedItem {
          position: entry.position,
          node: entry.node,
          meta,
        };
        match asked.last_mut() {
          Some((last, items)) if *last == found => items.push(item),
          _ => asked.push((found, vec![item])),
        }
        taken = taken.saturating_add(1);
      } else if self.file_log_path.as_slice() == found.as_slice() {
        let budget = self.table_budget.as_mut().unwrap_or(room);
        self.file_log_nodes.note(entry.position, entry.node, budget);
      }
    }
    if asked.is_empty() {
      return Ok(!self.file_done || !self.file_groups.is_empty());
    }
    let logs = asked
      .iter()
      .map(|(path, items)| (path.clone(), items.iter().map(|item| item.node).collect()))
      .collect();
    self.files.asked = asked;
    self.files.want = Some(crate::render::Want::Rows { logs });
    Ok(true)
  }

  /// Appends one revision (its node, parents, link and flags) as the delta `data` against `base`,
  /// a revision sent before it in this answer, its bytes charged to `room` before they are written.
  fn put_delta(
    &self,
    revision: (Node, [Node; 2], Node, u16),
    delta_bytes: (Node, &[u8]),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<(), Refusal> {
    put_delta_version(revision, self.version, delta_bytes, room, out)
  }

  /// Appends one revision (its node, parents, link and flags) as its full text against the null
  /// base, its bytes charged to `room` before they are written.
  fn put(
    &self,
    revision: (Node, [Node; 2], Node, u16),
    text: &[u8],
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<(), Refusal> {
    put_whole(revision, self.version, text, room, out)
  }
}

/// A pull's file section (A-767 C1 step 1b; main's ruling of 2026-11-21 08:45, with its condition on pulls): each file
/// revision the client lacks, its logs in their paths' order and each in its own, read from the node's changeset store
/// a batch at a time, never a whole text from the content store. First the rows of a batch and of its revisions'
/// parents; then for each revision its stored edit where the edit's base is on the client (a parent whose changeset the
/// common set holds) or sent earlier in its group, else its whole text, made by the store from its chain, sent against
/// the null base and counted; then their bytes, asked as the store keeps them; then each sent.
#[derive(Debug)]
pub(crate) struct Pull {
  /// Each file log's path and the revisions it sends, in order.
  plan: Vec<(Vec<u8>, Vec<PlannedRevision>)>,
  /// The changesets the client holds: the common heads and their ancestors.
  held: Held,
  /// The group and the revision in it next.
  at: (usize, usize),
  /// Whether the group being sent has its name written.
  open: bool,
  /// The group's texts sent, by identity: the node each was sent as.
  sent: BTreeMap<[u8; 32], Node>,
  /// What the next step asks of the store.
  want: Option<crate::render::Want>,
  /// The revisions read ahead, from `at` on, in the plan's order.
  batch: std::collections::VecDeque<Batched>,
  /// The rows given, by path and node: the batch's revisions' and their parents'.
  rows: BTreeMap<(Vec<u8>, Node), crate::render::StoredRevision>,
  /// The rows asked, each log's path and nodes, in order.
  rows_asked: Vec<(Vec<u8>, Vec<Node>)>,
  /// The batch's revisions whose bytes are asked, in the order asked.
  data_asked: Vec<usize>,
  /// The revisions sent as the store keeps them.
  stored: u64,
  /// The revisions sent whole against the null base.
  whole: u64,
  /// Whether the file section's end is written.
  ended: bool,
  /// Whether the store gave fewer rows or bytes than were asked: refused at the next step.
  short: bool,
  /// The room a whole text was asked within, where the store found the text past it: refused at the next step.
  past: Option<u64>,
  /// The room the last whole text was asked within.
  texts_most: Option<u64>,
}

/// A pull's file revision read ahead: where it is in the plan, how it is sent once decided, and its bytes once given.
#[derive(Debug)]
struct Batched {
  /// Its group and its index in it.
  at: (usize, usize),
  /// How it is sent.
  send: Option<Sending>,
  /// Its stored edit or whole, or its whole text, once given.
  data: Option<Vec<u8>>,
}

/// How a pull sends a file revision.
#[derive(Clone, Debug)]
enum Sending {
  /// As the store keeps it, against `base` (the null node for a stored whole).
  Stored {
    /// The node its edit is against.
    base: Node,
    /// Where its edit or whole lies.
    place: crate::render::StoredPlace,
  },
  /// Its whole text, made by the store, against the null base.
  Whole {
    /// The text's identity.
    text: [u8; 32],
  },
}

impl Pull {
  /// A pull's file section over `plan`, the client holding `held`.
  fn new(plan: Vec<(Vec<u8>, Vec<PlannedRevision>)>, held: Held) -> Pull {
    Pull {
      plan,
      held,
      at: (0, 0),
      open: false,
      sent: BTreeMap::new(),
      want: None,
      batch: std::collections::VecDeque::new(),
      rows: BTreeMap::new(),
      rows_asked: Vec::new(),
      data_asked: Vec::new(),
      stored: 0,
      whole: 0,
      ended: false,
      short: false,
      past: None,
      texts_most: None,
    }
  }

  /// The store's answer to the pull's want.
  fn give(&mut self, given: Given) {
    self.want = None;
    match given {
      Given::Rows(rows) => {
        let asked = core::mem::take(&mut self.rows_asked);
        self.short |= rows.len() != asked.len();
        for ((path, nodes), rows) in asked.into_iter().zip(rows) {
          self.short |= rows.len() != nodes.len();
          for (node, row) in nodes.into_iter().zip(rows) {
            if let Some(row) = row {
              self.rows.insert((path.clone(), node), row);
            }
          }
        }
      }
      Given::TextsPast => {
        self.data_asked.clear();
        self.past = self.texts_most.take();
      }
      Given::Chunks(data) | Given::Texts(data) => {
        self.give_data(data);
      }
    }
  }

  /// Delivers a flat chunk batch to this pull walk.
  fn give_chunks_flat(&mut self, flat: crate::render::FlatChunks) {
    self.want = None;
    self.give_data(flat.into_vecs());
  }

  /// Attaches fetched chunk or text buffers to the waiting `batch` slots.
  fn give_data(&mut self, data: Vec<Vec<u8>>) {
    self.texts_most = None;
    let asked = core::mem::take(&mut self.data_asked);
    self.short |= data.len() != asked.len();
    for (at, data) in asked.into_iter().zip(data) {
      if let Some(batched) = self.batch.get_mut(at) {
        batched.data = Some(data);
      }
    }
  }

  /// Refuses a previously exceeded whole-text bound while `room` offers no more space; clears the
  /// bound when a later turn supplies strictly more room so `ask_data` can retry cleanly.
  fn check_past(&mut self, room: &Admission) -> Result<(), Refusal> {
    if let Some(left) = self.past {
      if room.left() <= left {
        return Err(Refusal::PastAdmission(crate::PastAdmission {
          asked: left.saturating_add(1),
          left: room.left(),
        }));
      }
      self.past = None;
    }
    Ok(())
  }

  /// Whether the front batched revision has no bytes yet.
  fn front_needs_data(&self) -> bool {
    self
      .batch
      .front()
      .is_some_and(|batched| batched.data.is_none())
  }

  /// Whether [`Pull::ask_data`] would issue `Want::Texts` (no stored chunk pending, at least one
  /// whole text pending).
  fn next_data_is_whole(&self) -> bool {
    let mut has_whole = false;
    for batched in &self.batch {
      if batched.data.is_some() {
        continue;
      }
      match batched.send {
        Some(Sending::Stored { .. }) => return false,
        Some(Sending::Whole { .. }) => has_whole = true,
        None => {}
      }
    }
    has_whole
  }

  /// Takes the pull's next unit (module docs of [`Pull`]): whether more follow.
  fn step(
    &mut self,
    store: &impl Store,
    version: Version,
    decoder: &mut ChunkDecoder,
    (room, coalescing): (&mut Admission, bool),
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    self.check_past(room)?;
    if self.short {
      return Err(Refusal::Store {
        what: "a file revision the changeset store gave short",
      });
    }
    let (group, index) = self.at;
    let Some((path, revisions)) = self.plan.get(group) else {
      if self.open {
        changegroup::put_end(out);
      }
      changegroup::put_end(out);
      self.ended = true;
      return Ok(false);
    };
    let path = path.clone();
    let Some(planned) = revisions.get(index).copied() else {
      if self.open {
        changegroup::put_end(out);
      }
      self.open = false;
      self.sent.clear();
      self.at = (group.saturating_add(1), 0);
      return Ok(true);
    };
    if self.batch.front().map(|batched| batched.at) != Some((group, index)) {
      self.batch.clear();
      self.rows.clear();
      self.ask_rows(room.left(), store.rows_a_step());
      return Ok(true);
    }
    if self.batch.iter().any(|batched| batched.send.is_none()) {
      self.decide(store)?;
    }
    if self.front_needs_data() {
      if !coalescing || !self.next_data_is_whole() {
        self.ask_data(room.left());
      }
      return Ok(true);
    }
    let Some(Batched {
      send: Some(send),
      data: Some(data),
      ..
    }) = self.batch.front()
    else {
      return Err(Refusal::Store {
        what: "a file revision",
      });
    };
    let row = self
      .rows
      .get(&(path.clone(), planned.node))
      .copied()
      .ok_or(Refusal::Store {
        what: "a file revision the changeset store keeps no row of",
      })?;
    let text = row.text;
    // A stored delta as its place holds it (a chunk decoded); a text made whole came back made.
    let plain = match send {
      Sending::Stored { .. } => {
        decoder.decode_plain(&row.place, data, room.left(), store.step_copy())?
      }
      Sending::Whole { .. } => data.as_slice(),
    };
    // A stored whole is its raw text (the store's contract, A-767 C1), and a text made whole is one: each sent as the
    // one hunk 7.2 sends a whole in.
    let (base, made_whole) = match send {
      Sending::Stored { base, .. } => (*base, false),
      Sending::Whole { .. } => (NULL_NODE, true),
    };
    let whole = base == NULL_NODE;
    let hunk = if whole { delta::HUNK_HEADER_LEN } else { 0 };
    let need = to_u64(plain.len().saturating_add(hunk));
    require_room(room, need)?;
    if !self.open {
      changegroup::put_name(&path, out).map_err(|_| unencodable("a path"))?;
      self.open = true;
    }
    room.charge(need)?;
    let revision = Revision {
      node: planned.node,
      p1: planned.entry.parents[0],
      p2: planned.entry.parents[1],
      base,
      link: planned.link,
      flags: if version == Version::V02 {
        0
      } else {
        planned.entry.flags
      },
      info: None,
      protocol_flags: 0,
      data: plain,
      sidedata: None,
    };
    let written = if whole {
      changegroup::put_revision_whole(&revision, version, out)
    } else {
      changegroup::put_revision(&revision, version, out)
    };
    written.map_err(|_| unencodable("a revision"))?;
    let _ = self.batch.pop_front();
    if made_whole {
      self.whole = self.whole.saturating_add(1);
    } else {
      self.stored = self.stored.saturating_add(1);
    }
    self.sent.insert(text, planned.node);
    self.at = (group, index.saturating_add(1));
    Ok(true)
  }

  /// Asks the rows of as many planned revisions from `at` on as `room` holds and as `rows` rows bound (theirs and their
  /// parents', [`Store::rows_a_step`]), one revision at least.
  fn ask_rows(&mut self, room: u64, rows: u64) {
    let most = usize::try_from(
      room
        .checked_div(to_u64(core::mem::size_of::<Batched>()).max(1))
        .unwrap_or(room),
    )
    .unwrap_or(usize::MAX)
    .max(1);
    let (mut group, mut index) = self.at;
    let mut asked: Vec<(Vec<u8>, Vec<Node>)> = Vec::new();
    let mut asked_rows = 0_u64;
    while self.batch.len() < most {
      let Some((path, revisions)) = self.plan.get(group) else {
        break;
      };
      let Some(planned) = revisions.get(index) else {
        group = group.saturating_add(1);
        index = 0;
        continue;
      };
      let nodes: Vec<Node> = core::iter::once(planned.node)
        .chain(
          planned
            .entry
            .parents
            .into_iter()
            .filter(|parent| *parent != NULL_NODE),
        )
        .collect();
      // Within the rows a step reads, one revision at least.
      let these = to_u64(nodes.len());
      if !self.batch.is_empty() && asked_rows.saturating_add(these) > rows {
        break;
      }
      asked_rows = asked_rows.saturating_add(these);
      match asked.last_mut() {
        Some((last, wanted)) if last == path => wanted.extend(nodes),
        _ => asked.push((path.clone(), nodes)),
      }
      self.batch.push_back(Batched {
        at: (group, index),
        send: None,
        data: None,
      });
      index = index.saturating_add(1);
    }
    self.rows_asked = asked.clone();
    self.want = Some(crate::render::Want::Rows { logs: asked });
  }

  /// Decides how each undecided revision of the batch is sent (module docs of [`Pull`]); refused where the store keeps
  /// no row of one.
  fn decide(&mut self, store: &impl Store) -> Result<(), Refusal> {
    let current = self.at.0;
    for at in 0..self.batch.len() {
      let Some((group, index)) = self
        .batch
        .get(at)
        .filter(|batched| batched.send.is_none())
        .map(|batched| batched.at)
      else {
        continue;
      };
      let (path, revisions) = self.plan.get(group).ok_or(Refusal::Store {
        what: "a file revision",
      })?;
      let planned = revisions.get(index).copied().ok_or(Refusal::Store {
        what: "a file revision",
      })?;
      let row = self
        .rows
        .get(&(path.clone(), planned.node))
        .cloned()
        .ok_or(Refusal::Store {
          what: "a file revision the changeset store keeps no row of",
        })?;
      let send = match row.base {
        None => Sending::Stored {
          base: NULL_NODE,
          place: row.place,
        },
        Some(base) => {
          let sent = (group == current)
            .then(|| self.sent.get(&base).copied())
            .flatten();
          let earlier = revisions
            .get(..index)
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|earlier| {
              self
                .rows
                .get(&(path.clone(), earlier.node))
                .is_some_and(|row| row.text == base)
            })
            .map(|earlier| earlier.node);
          let held_parent = planned.entry.parents.into_iter().find(|parent| {
            *parent != NULL_NODE
              && self
                .rows
                .get(&(path.clone(), *parent))
                .is_some_and(|row| row.text == base)
              && store
                .file_entry(path, parent)
                .and_then(|entry| store.rev(&entry.link))
                .is_some_and(|rev| self.held.contains(rev))
          });
          match sent.or(earlier).or(held_parent) {
            Some(base) => Sending::Stored {
              base,
              place: row.place,
            },
            None => Sending::Whole { text: row.text },
          }
        }
      };
      if let Some(batched) = self.batch.get_mut(at) {
        batched.send = Some(send);
      }
    }
    Ok(())
  }

  /// Asks the bytes of the batch's decided revisions lacking theirs: the stored edits and wholes first, as many as
  /// `room`'s bytes hold (one at least), then the whole texts.
  fn ask_data(&mut self, room: u64) {
    let mut places = Vec::new();
    let mut asked = Vec::new();
    let mut bytes = 0_u64;
    for (at, batched) in self.batch.iter().enumerate() {
      if batched.data.is_some() {
        continue;
      }
      if let Some(Sending::Stored { place, .. }) = &batched.send {
        if !places.is_empty() && bytes.saturating_add(place.len) > room {
          break;
        }
        bytes = bytes.saturating_add(place.len);
        places.push(*place);
        asked.push(at);
      }
    }
    if !places.is_empty() {
      self.data_asked = asked;
      self.want = Some(crate::render::Want::Chunks { places });
      return;
    }
    // A whole text's length is not in its row, so one is asked at a time: what is held is the text sent next.
    let front_whole = self.batch.iter().enumerate().find_map(|(at, batched)| {
      match (&batched.data, &batched.send) {
        (None, Some(Sending::Whole { text })) => Some((at, *text)),
        _ => None,
      }
    });
    let mut texts = Vec::new();
    if let Some((at, text)) = front_whole {
      texts.push(text);
      asked.push(at);
    }
    if !texts.is_empty() {
      self.data_asked = asked;
      self.texts_most = Some(room);
      self.want = Some(crate::render::Want::Texts { texts, most: room });
    }
  }
}

/// Pending changeset-store read for one let-go manifest in [`NamedStage::Manifests`].
#[derive(Debug, Default)]
struct NamedManifestPending {
  /// Manifest node currently being resolved.
  node: Option<Node>,
  /// Active store want (rows of `[node, p1, p2]` or the single stored chunk).
  want: Option<crate::render::Want>,
  /// Nodes asked in the in-flight `Want::Rows`.
  asked_nodes: Vec<Node>,
  /// Stored rows returned for `[node, p1, p2]`.
  rows: HashMap<Node, crate::render::StoredRevision>,
  /// Stored chunk returned for `node`.
  chunk: Option<Vec<u8>>,
  /// Short or invalid store reply.
  unkept: bool,
}

impl NamedManifestPending {
  /// Clears pending state once the current manifest finishes or falls back to [`LogTexts`].
  fn clear(&mut self) {
    self.node = None;
    self.want = None;
    self.asked_nodes.clear();
    self.rows.clear();
    self.chunk = None;
    self.unkept = false;
  }

  /// Applies the store's answer to `self.want`.
  fn give(&mut self, given: Given) {
    self.want = None;
    match given {
      Given::Rows(rows) => {
        let asked = core::mem::take(&mut self.asked_nodes);
        let log = rows.into_iter().next().unwrap_or_default();
        if log.len() != asked.len() {
          self.unkept = true;
          return;
        }
        for (node, row) in asked.into_iter().zip(log) {
          if let Some(row) = row {
            self.rows.insert(node, row);
          }
        }
      }
      Given::Chunks(chunks) => match chunks.into_iter().next() {
        Some(chunk) => self.chunk = Some(chunk),
        None => self.unkept = true,
      },
      Given::Texts(_) | Given::TextsPast => self.unkept = true,
    }
  }

  /// Delivers a flat chunk batch for `self.node`.
  fn give_chunks_flat(&mut self, flat: crate::render::FlatChunks) {
    self.want = None;
    match flat.get(0) {
      Some(chunk) => self.chunk = Some(chunk.to_vec()),
      None => self.unkept = true,
    }
  }
}

/// A fetch the links cannot walk (a pull, a clone of some heads; 7.2's `cgpacker` off its link-revision fast path),
/// walked by the changesets that name each revision a unit a step (main 01a20182's order of 2026-11-22 10:40: a clone
/// of half of Mercurial's 57,054-changeset history made this changegroup whole in one step, 4.1 s in a debug build,
/// its shard killed for spinning). Each step one missing changeset, oldest first: its entry written whole, linked to
/// itself, its manifest lent (once a changeset) and the file revisions its manifest names at the paths it lists
/// planned, each linked to the first missing changeset naming it, those whose own link the client holds left out; then
/// each manifest the missing changesets name, a step each in its log's order, sent as its stored delta whenever its
/// base was sent earlier or is held by the client (else rebuilt whole); then the file section ([`Pull`]). What it
/// keeps between steps is the plan, never a text. Bounded by what the fetch sends, never the repository.
#[derive(Debug)]
struct Named {
  /// The changesets the client holds: the common heads and their ancestors.
  held: Held,
  /// Where it stands.
  stage: NamedStage,
  /// Each manifest a missing changeset names: its position in its log, its node and its link, in their log's order
  /// once the changelog is written.
  manifests: Vec<(u64, Node, Node)>,
  /// The manifests planned.
  seen_manifests: BTreeSet<Node>,
  /// Manifests emitted in `NamedStage::Manifests` by text identity -> node (bounded by `table_budget`).
  sent_manifest_texts: BoundedSent<Node>,
  /// Last manifest emitted in `NamedStage::Manifests`, by `(text_id, node)`.
  manifest_last: Option<([u8; 32], Node)>,
  /// Manifest currently awaiting a rebuilt full text via [`LogTexts`] because its base was absent.
  manifest_fallback: Option<Node>,
  /// Pending changeset-store read for a let-go manifest in `NamedStage::Manifests`.
  manifest_pending: NamedManifestPending,
  /// The file revisions planned, by path, each with its position in its log.
  files: BTreeMap<Vec<u8>, Vec<(u64, PlannedRevision)>>,
  /// The file revisions looked up.
  seen_files: BTreeSet<(Vec<u8>, Node)>,
}

/// Staged file revisions discovered while validating a changeset in [`Named::changeset`], before
/// writing to `out` or mutating `Named` tracking state so `PastAdmission` stays atomic.
#[derive(Default)]
struct PlannedFiles {
  /// New `(path, file_node, entry)` triples to insert into `seen_files` and (if unheld) `files`.
  items: Vec<(Vec<u8>, Node, FileEntry)>,
  /// Total admission bytes required to record `items`.
  charge: u64,
}

impl PlannedFiles {
  /// Stages the revision `node` at `path`, whose log's row is `entry`, with the bytes its records hold: the path twice.
  fn stage(&mut self, path: &[u8], node: Node, entry: FileEntry) {
    let record = to_u64(core::mem::size_of::<(u64, PlannedRevision, Vec<u8>, Node)>());
    self.charge = self
      .charge
      .saturating_add(record)
      .saturating_add(to_u64(path.len()).saturating_mul(2));
    self.items.push((path.to_vec(), node, entry));
  }
}

/// The delta a manifest log's row keeps its revision as (A-997): always whole lines of its base's text replaced by whole
/// lines of its own (`crate::push::manifest_row`), whoever sent the revision, so what it writes is in its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeltaKept {
  /// Its base's position in the log.
  pub base: u64,
  /// Its length.
  pub len: u64,
  /// The identity of its bytes ([`slates_vcs::ContentId`]): what tells them where another store gives them.
  pub identity: [u8; 32],
}

/// What a missing changeset asks of its manifest: the manifest, the paths the changeset lists, and the changeset's
/// parents.
#[derive(Clone, Copy)]
struct Listing<'t> {
  /// The manifest's node.
  manifest: Node,
  /// The paths listed, a line each.
  touched: &'t [u8],
  /// The changeset's parents.
  parents: [Option<Rev>; 2],
}

impl Listing<'_> {
  /// The manifest's length; 0 where the store cannot say, so no delta is taken for shorter.
  fn manifest_len(&self, store: &impl Store) -> u64 {
    store
      .log_text_len(WholeLog::Manifest, &self.manifest)
      .unwrap_or_default()
  }

  /// Whether `node` is the manifest of one of the changeset's parents; false where the store cannot say.
  fn is_parent_manifest(&self, store: &impl Store, node: &Node) -> bool {
    self
      .parents
      .iter()
      .flatten()
      .filter_map(|parent| store.changeset_meta(*parent))
      .any(|(manifest, _)| manifest == *node)
  }

  /// The delta the log's row keeps the manifest as, at `position`, where it may answer for what the changeset lists: it
  /// rests on a parent changeset's manifest and spares room ([`Names::spare_room`]). Told from the row, nothing lent.
  fn answering_delta(&self, store: &impl Store, position: u64) -> Option<DeltaKept> {
    store
      .manifest_delta_kept(position)
      .filter(|kept| Names::spare_room(kept.len, self.manifest_len(store)))
      .filter(|kept| {
        store
          .manifest_linked(kept.base)
          .is_some_and(|base| self.is_parent_manifest(store, &base.node))
      })
  }
}

/// How a missing changeset's manifest is read for the paths its changeset lists.
enum Names<'m> {
  /// Its whole text.
  Whole(&'m [u8]),
  /// The lines its delta wrote over a parent changeset's manifest, by path.
  Delta(Vec<manifest::Entry<'m>>),
}

/// What a manifest says of a path its changeset lists.
enum Found {
  /// It names this file revision there.
  Named(Node),
  /// It names nothing there: the changeset removed it.
  Removed,
  /// Its delta does not say.
  Untold,
}

impl<'m> Names<'m> {
  /// Whether reading a delta `delta` bytes long spares room over the manifest it makes, `len` bytes long. Derived: an
  /// entry is no longer than the shortest line it can be of (a path's byte, a NUL, forty digits and a newline), so a delta
  /// and its entries hold at most twice its bytes: less than the manifest where the delta is less than half of it.
  fn spare_room(delta: u64, len: u64) -> bool {
    delta.saturating_mul(2) < len
  }

  /// The lines `delta` wrote, their entries charged to `room`; none unless each hunk follows the one before it and
  /// writes whole manifest lines, at least one, sorted by path over the whole delta as the manifest they are lines of is.
  /// What the delta cannot show of itself, that it replaces whole lines of its base, its caller has from [`DeltaKept`].
  fn of_delta(delta: &'m [u8], room: &mut Admission) -> Result<Option<Names<'m>>, PastAdmission> {
    let mut written: Vec<manifest::Entry<'m>> = Vec::new();
    let mut replaced_to = 0;
    for hunk in delta::hunks(delta) {
      let Some(hunk) = hunk
        .ok()
        .filter(|hunk| hunk.start >= replaced_to && !hunk.data.is_empty())
      else {
        return Ok(None);
      };
      replaced_to = hunk.end;
      let Ok(lines) = manifest::decode(hunk.data) else {
        return Ok(None);
      };
      for line in lines {
        if written.last().is_some_and(|last| last.path >= line.path) {
          return Ok(None);
        }
        room.charge_items::<manifest::Entry<'_>>(1)?;
        written.push(line);
      }
    }
    Ok(Some(Names::Delta(written)))
  }

  /// What the manifest says of `path`.
  fn find(&self, path: &[u8]) -> Found {
    match self {
      Names::Whole(text) => {
        manifest::find(text, path).map_or(Found::Removed, |entry| Found::Named(entry.node))
      }
      Names::Delta(written) => written
        .binary_search_by(|entry| entry.path.cmp(path))
        .ok()
        .and_then(|at| written.get(at))
        .map_or(Found::Untold, |entry| Found::Named(entry.node)),
    }
  }
}

/// A missing changeset's files as its manifest names them.
struct NamesRead {
  /// The manifest's position in its log.
  position: u64,
  /// The files' revisions not planned before.
  planned: PlannedFiles,
  /// The bytes read for them that the store did not lend in place.
  copied: usize,
  /// Whether they were read from its delta, no manifest rebuilt.
  by_delta: bool,
}

/// How far the read of a missing changeset's manifest has come ([`Named::manifest_names`]).
enum ManifestRead {
  /// Read.
  Read(NamesRead),
  /// Its row or its delta asked of the changeset store.
  Asked,
  /// Its whole text is to be asked of the changeset store, by its identity where its row gave it.
  AskWhole(Option<[u8; 32]>),
}

/// Where a [`Named`] walk stands.
#[derive(Clone, Copy, Debug)]
enum NamedStage {
  /// The changelog's group, from this served revision.
  Changelog(Rev),
  /// The manifests' group, from this one of [`Named::manifests`].
  Manifests(usize),
}

/// Target manifest emitted at index `at` in [`NamedStage::Manifests`].
#[derive(Clone, Copy, Debug)]
struct NamedManifestTarget {
  /// Index in [`Named::manifests`]; `..at` holds every manifest already emitted in this group.
  at: usize,
  /// Position in the manifest log.
  position: u64,
  /// Manifest revision node.
  node: Node,
  /// Changeset node this changegroup links the manifest to.
  link: Node,
  /// Changegroup version (`V02` or `V03`, both naming delta base explicitly by node).
  version: Version,
}

impl Named {
  /// Starts a `Named` walk for a client holding `held`.
  fn new(held: Held) -> Named {
    Named {
      held,
      stage: NamedStage::Changelog(0),
      manifests: Vec::new(),
      seen_manifests: BTreeSet::new(),
      sent_manifest_texts: BoundedSent::default(),
      manifest_last: None,
      manifest_fallback: None,
      manifest_pending: NamedManifestPending::default(),
      files: BTreeMap::new(),
      seen_files: BTreeSet::new(),
    }
  }

  /// Active changeset-store want for a let-go manifest in `NamedStage::Manifests`.
  fn want(&self) -> Option<&crate::render::Want> {
    self.manifest_pending.want.as_ref()
  }

  /// Delivers the store's answer to [`Named::want`].
  fn give(&mut self, given: Given) {
    self.manifest_pending.give(given);
  }

  /// Delivers a flat chunk batch to [`Named::want`].
  fn give_chunks_flat(&mut self, flat: crate::render::FlatChunks) {
    self.manifest_pending.give_chunks_flat(flat);
  }

  /// The walk's next unit (the type's docs), what it lends and keeps charged to `room`: whether the manifests' group is
  /// written, the file section next ([`Named::pull`]).
  fn step(
    &mut self,
    store: &impl Store,
    (missing, version): (&pull::Ranges, Version),
    (logs, table_budget): (&mut LogTexts, Option<&mut Admission>),
    (manifest_deltas, decoder): (&mut u64, &mut ChunkDecoder),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    match self.stage {
      NamedStage::Changelog(from) => {
        let Some(rev) = missing.next_from(from) else {
          changegroup::put_end(out);
          self
            .manifests
            .sort_unstable_by_key(|(position, _, _)| *position);
          self.stage = NamedStage::Manifests(0);
          return Ok(false);
        };
        if self.changeset(store, (rev, version), (logs, decoder), room, out)? {
          self.stage = NamedStage::Changelog(rev.saturating_add(1));
        }
        Ok(false)
      }
      NamedStage::Manifests(at) => {
        let Some((position, node, link)) = self.manifests.get(at).copied() else {
          changegroup::put_end(out);
          if version.has_tree_list() {
            changegroup::put_end(out);
          }
          return Ok(true);
        };
        let target = NamedManifestTarget {
          at,
          position,
          node,
          link,
          version,
        };
        if self.manifest(
          store,
          target,
          (logs, table_budget),
          (manifest_deltas, decoder),
          room,
          out,
        )? {
          self.stage = NamedStage::Manifests(at.saturating_add(1));
        }
        Ok(false)
      }
    }
  }

  /// Emits one planned manifest in `NamedStage::Manifests`, reusing its stored delta whenever its
  /// base was already sent in this changegroup or is held common on the client, and falling back to
  /// `NULL_NODE` fulltext only when its stored base is absent.
  fn manifest(
    &mut self,
    store: &impl Store,
    target: NamedManifestTarget,
    (logs, mut table_budget): (&mut LogTexts, Option<&mut Admission>),
    (manifest_deltas, decoder): (&mut u64, &mut ChunkDecoder),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    if self.manifest_fallback == Some(target.node) {
      return self.manifest_from_fallback(
        store,
        (target.node, target.link, target.version),
        logs,
        room,
        out,
      );
    }
    if self.manifest_pending.node != Some(target.node)
      && self.manifest_resident(
        store,
        target,
        (table_budget.as_deref_mut(), manifest_deltas),
        room,
        out,
      )?
    {
      return Ok(true);
    }
    self.manifest_stored(
      store,
      target,
      (logs, table_budget),
      (manifest_deltas, decoder),
      room,
      out,
    )
  }

  /// Returns the non-null manifest node at `position` if it was already emitted earlier in
  /// `self.manifests[..at]` (sorted ascending by position).
  fn sent_manifest_node(&self, at: usize, position: u64) -> Option<Node> {
    let sent = self.manifests.get(..at)?;
    let idx = sent
      .binary_search_by_key(&position, |(pos, _, _)| *pos)
      .ok()?;
    sent
      .get(idx)
      .map(|(_, node, _)| *node)
      .filter(|node| *node != NULL_NODE)
  }

  /// Whether `base_node` (linked to served `link_rev`) is held common by the client and matches
  /// `link_rev`'s own manifest when known.
  fn is_common_manifest_base(&self, store: &impl Store, link_rev: Rev, base_node: Node) -> bool {
    self.held.contains(link_rev)
      && store
        .changeset_meta(link_rev)
        .is_none_or(|(cs_manifest, _)| cs_manifest == base_node)
  }

  /// Resolves the delta base node for a resident manifest at `target` resting on `base_position`,
  /// returning `None` unless the client is guaranteed to hold `base_position` (emitted earlier
  /// in `self.manifests[..target.at]` or linked to a served changeset in `self.held`).
  fn resolve_resident_delta_base(
    &self,
    store: &impl Store,
    target: NamedManifestTarget,
    base_position: u64,
  ) -> Option<Node> {
    if base_position >= target.position {
      return None;
    }
    if let Some(sent_node) = self.sent_manifest_node(target.at, base_position) {
      return Some(sent_node);
    }
    let base_linked = store.manifest_linked(base_position)?;
    if base_linked.node == NULL_NODE {
      return None;
    }
    let link_rev = base_linked.link?;
    self
      .is_common_manifest_base(store, link_rev, base_linked.node)
      .then_some(base_linked.node)
  }

  /// Attempts to emit a resident manifest delta via [`Store::manifest_delta`] against an
  /// already-sent or client-held base; returns `Ok(false)` (refunding any multi-window copy
  /// charge) when absent, stored whole, or resting on an unguaranteed base.
  fn manifest_resident_delta(
    &mut self,
    store: &impl Store,
    target: NamedManifestTarget,
    manifest_deltas: &mut u64,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let emitted = room_transaction(room, |room| {
      let Some((base_position, parents, flags, delta)) =
        store.manifest_delta(target.position, room)?
      else {
        return Ok(None);
      };
      let Some(base_node) = self.resolve_resident_delta_base(store, target, base_position) else {
        return Ok(None);
      };
      put_delta_version(
        (target.node, parents, target.link, flags),
        target.version,
        (base_node, &delta),
        room,
        out,
      )?;
      Ok(Some(()))
    })?
    .is_some();
    if emitted {
      count_manifest_path(ManifestPath::AtHandDelta);
      *manifest_deltas = manifest_deltas.saturating_add(1);
      self.manifest_last = None;
    }
    Ok(emitted)
  }

  /// Attempts to emit a resident manifest at hand (stored delta against an already-sent or
  /// client-held base, or whole text); returns `Ok(false)` when let go to the changeset store.
  fn manifest_resident(
    &mut self,
    store: &impl Store,
    target: NamedManifestTarget,
    (table_budget, manifest_deltas): (Option<&mut Admission>, &mut u64),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    if self.manifest_resident_delta(store, target, manifest_deltas, room, out)? {
      return Ok(true);
    }
    let Some(text_id) = room_transaction(room, |room| {
      let Some(logged) = store.manifest(&target.node, room)? else {
        return Ok(None);
      };
      put_whole(
        (target.node, logged.parents, target.link, logged.flags),
        target.version,
        &logged.text,
        room,
        out,
      )?;
      Ok(Some(*blake3::hash(&logged.text).as_bytes()))
    })?
    else {
      return Ok(false);
    };
    let budget = table_budget.unwrap_or(room);
    self
      .sent_manifest_texts
      .insert_bounded(text_id, target.node, budget);
    self.manifest_last = Some((text_id, target.node));
    count_manifest_path(ManifestPath::AtHandWhole);
    Ok(true)
  }

  /// Resolves a let-go manifest via `Want::Rows` + `Want::Chunks` (emitting a stored delta whenever
  /// its base is sent earlier or held by the client), or falls back to [`LogTexts`].
  fn manifest_stored(
    &mut self,
    store: &impl Store,
    target: NamedManifestTarget,
    (logs, table_budget): (&mut LogTexts, Option<&mut Admission>),
    (manifest_deltas, decoder): (&mut u64, &mut ChunkDecoder),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let NamedManifestTarget {
      at,
      node,
      link,
      version,
      ..
    } = target;
    if self.manifest_pending.unkept {
      self.manifest_pending.clear();
      return Err(no_manifest());
    }
    let entry = store.manifest_entry(&node).ok_or_else(no_manifest)?;
    if self.manifest_pending.node != Some(node) {
      self.ask_named_manifest_rows(node, entry.parents);
      return Ok(false);
    }
    let Some(row) = self.manifest_pending.rows.get(&node).copied() else {
      self.manifest_pending.clear();
      return Err(no_manifest());
    };
    let decision = self.decide_named_manifest_base(store, at, row, entry.parents);
    let Some((base_node, path)) = decision else {
      self.manifest_pending.clear();
      let budget = table_budget.unwrap_or(room);
      self
        .sent_manifest_texts
        .insert_bounded(row.text, node, budget);
      self.manifest_last = Some((row.text, node));
      self.manifest_fallback = Some(node);
      logs.ask(store, WholeLog::Manifest, node)?;
      return Ok(false);
    };
    let Some(stored) = self.manifest_pending.chunk.as_deref() else {
      self.manifest_pending.want = Some(crate::render::Want::Chunks {
        places: vec![row.place],
      });
      return Ok(false);
    };
    let plain = decoder.decode_plain(&row.place, stored, room.left(), store.step_copy())?;
    if base_node == NULL_NODE {
      put_whole(
        (node, entry.parents, link, entry.flags),
        version,
        plain,
        room,
        out,
      )?;
    } else {
      put_delta_version(
        (node, entry.parents, link, entry.flags),
        version,
        (base_node, plain),
        room,
        out,
      )?;
      *manifest_deltas = manifest_deltas.saturating_add(1);
    }
    count_manifest_path(path);
    let budget = table_budget.unwrap_or(room);
    self
      .sent_manifest_texts
      .insert_bounded(row.text, node, budget);
    self.manifest_last = Some((row.text, node));
    self.manifest_pending.clear();
    Ok(true)
  }

  /// Issues one `Want::Rows` for `node` and its non-null parents in `MANIFEST_PATH`.
  fn ask_named_manifest_rows(&mut self, node: Node, parents: [Node; 2]) {
    self.manifest_pending.clear();
    let mut nodes = vec![node];
    for parent in parents {
      if parent != NULL_NODE && !nodes.contains(&parent) {
        nodes.push(parent);
      }
    }
    self.manifest_pending.node = Some(node);
    self.manifest_pending.asked_nodes = nodes.clone();
    self.manifest_pending.want = Some(crate::render::Want::Rows {
      logs: vec![(crate::push::intake::MANIFEST_PATH.to_vec(), nodes)],
    });
  }

  /// Picks `(base_node, path)` for a let-go manifest in `NamedStage::Manifests`, or `None` when
  /// its stored base is neither already sent nor held common by the client.
  fn decide_named_manifest_base(
    &self,
    store: &impl Store,
    at: usize,
    row: crate::render::StoredRevision,
    parents: [Node; 2],
  ) -> Option<(Node, ManifestPath)> {
    let Some(base) = row.base else {
      return Some((NULL_NODE, ManifestPath::StoredWhole));
    };
    if let Some((_, sent_node)) = self.manifest_last.filter(|(text, _)| *text == base) {
      return Some((sent_node, ManifestPath::StoredDelta));
    }
    if let Some(sent_node) = self.sent_manifest_texts.get(&base).copied() {
      return Some((sent_node, ManifestPath::StoredParentDelta));
    }
    parents
      .into_iter()
      .find(|parent| {
        *parent != NULL_NODE
          && self
            .manifest_pending
            .rows
            .get(parent)
            .is_some_and(|parent_row| parent_row.text == base)
          && store.manifest_entry(parent).is_some_and(|entry| {
            self.sent_manifest_node(at, entry.position) == Some(*parent)
              || store
                .rev(&entry.link)
                .is_some_and(|rev| self.is_common_manifest_base(store, rev, *parent))
          })
      })
      .map(|parent| (parent, ManifestPath::StoredParentDelta))
  }

  /// Completes a `NamedStage::Manifests` fallback using a rebuilt full text from [`LogTexts`].
  fn manifest_from_fallback(
    &mut self,
    store: &impl Store,
    (node, link, version): (Node, Node, Version),
    logs: &mut LogTexts,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    let Some(text) = logs.given(&node) else {
      logs.ask(store, WholeLog::Manifest, node)?;
      return Ok(false);
    };
    let entry = store.manifest_entry(&node).ok_or_else(no_manifest)?;
    let need = to_u64(
      text
        .len()
        .saturating_mul(2)
        .saturating_add(delta::HUNK_HEADER_LEN),
    );
    require_room(room, need)?;
    room.charge(to_u64(text.len()))?;
    put_whole(
      (node, entry.parents, link, entry.flags),
      version,
      text,
      room,
      out,
    )?;
    self.manifest_fallback = None;
    count_manifest_path(ManifestPath::StoredFallback);
    Ok(true)
  }

  /// Validates and stages every unseen file revision `touched` lists and the manifest names by `names`, without
  /// mutating `self.seen_files` or `self.files`, with the exact admission charge to record them. None where `names`
  /// cannot answer for a listed path ([`Names::Delta`]).
  fn plan_changeset_files(
    &self,
    store: &impl Store,
    touched: &[u8],
    names: &Names<'_>,
  ) -> Result<Option<PlannedFiles>, Refusal> {
    let mut planned = PlannedFiles::default();
    let mut batch_seen: BTreeSet<(&[u8], Node)> = BTreeSet::new();
    for path in touched
      .split(|byte| *byte == NEWLINE)
      .filter(|path| !path.is_empty())
    {
      let node = match names.find(path) {
        Found::Named(node) => node,
        Found::Removed => continue,
        Found::Untold => return Ok(None),
      };
      if batch_seen.contains(&(path, node)) || self.seen_files.contains(&(path.to_vec(), node)) {
        continue;
      }
      batch_seen.insert((path, node));
      match store.file_entry(path, &node) {
        Some(entry) => planned.stage(path, node, entry),
        None if matches!(names, Names::Delta(_)) => return Ok(None),
        None => {
          return Err(Refusal::Store {
            what: "a file revision",
          });
        }
      }
    }
    Ok(Some(planned))
  }

  /// Missing changeset `rev` written whole, linked to itself, and what its manifest names at the paths it lists planned:
  /// whether it was taken. Its text, its manifest, and all touched file entries are validated and their full admission
  /// charge verified before writing to `out` or mutating `self`, and resident lending charges are rolled back on pause
  /// or `PastAdmission`, so retries stay 100% atomic.
  fn changeset(
    &mut self,
    store: &impl Store,
    (rev, version): (Rev, Version),
    (logs, decoder): (&mut LogTexts, &mut ChunkDecoder),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refusal> {
    Ok(
      room_transaction(room, |room| {
        self.changeset_transactional(store, (rev, version), (logs, decoder), room, out)
      })?
      .is_some(),
    )
  }

  /// Transactional body of [`Named::changeset`], returning `Ok(None)` when pausing for the changeset store.
  fn changeset_transactional(
    &mut self,
    store: &impl Store,
    (rev, version): (Rev, Version),
    (logs, decoder): (&mut LogTexts, &mut ChunkDecoder),
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<Option<()>, Refusal> {
    let node = node_of(store, rev)?;
    let parent =
      |parent: Option<Rev>| parent.map_or(Ok(NULL_NODE), |parent| node_of(store, parent));
    let parent_revs = parents_of(store, rev)?;
    let parents = [parent(parent_revs[0])?, parent(parent_revs[1])?];
    let flags = store.changeset_meta(rev).map_or(0, |(_, flags)| flags);
    let lent = store.changeset_text(rev, room)?;
    let Some(text) = lent.as_deref().or_else(|| logs.given(&node)) else {
      logs.ask(store, WholeLog::Changelog, node)?;
      return Ok(None);
    };
    let (manifest, touched) = read_changeset(text)?;
    let listing = Listing {
      manifest,
      touched,
      parents: parent_revs,
    };
    let read = match self.manifest_names(store, listing, (logs, decoder), room)? {
      ManifestRead::Read(read) => read,
      ManifestRead::Asked => return Ok(None),
      ManifestRead::AskWhole(identity) => {
        match identity {
          Some(text) => logs.ask_text(store, WholeLog::Manifest, (manifest, text))?,
          None => logs.ask(store, WholeLog::Manifest, manifest)?,
        }
        return Ok(None);
      }
    };
    let new_manifest = !self.seen_manifests.contains(&manifest);
    let manifest_charge = if new_manifest {
      to_u64(core::mem::size_of::<(u64, Node, Node)>())
    } else {
      0
    };
    let copied = if lent.is_none() { text.len() } else { 0 };
    let put_charge = to_u64(delta::HUNK_HEADER_LEN.saturating_add(text.len()));
    let state_charge = to_u64(copied.saturating_add(read.copied))
      .saturating_add(manifest_charge)
      .saturating_add(read.planned.charge);
    require_room(room, state_charge.saturating_add(put_charge))?;
    room.charge(state_charge)?;
    put_whole((node, parents, node, flags), version, text, room, out)?;
    if new_manifest {
      self.seen_manifests.insert(manifest);
      self.manifests.push((read.position, manifest, node));
    }
    if read.by_delta {
      pull::count_pull(|counts| &mut counts.manifest_delta_hits);
    }
    self.commit_planned_files(store, node, read.planned.items);
    Ok(Some(()))
  }

  /// What `listing`'s manifest names at the paths it lists: read from the delta its log's row keeps, where that is at
  /// hand and the client holds something (a clone reads each manifest at hand whole, as its walk always has); else from
  /// its text, where that is at hand or was given; else from the delta the changeset store keeps, the whole text asked of
  /// that store where the delta does not answer.
  fn manifest_names(
    &mut self,
    store: &impl Store,
    listing: Listing<'_>,
    (logs, decoder): (&LogTexts, &mut ChunkDecoder),
    room: &mut Admission,
  ) -> Result<ManifestRead, Refusal> {
    let entry = store.manifest_entry(&listing.manifest);
    if let Some(entry) = entry.filter(|_| !self.held.is_empty())
      && let Some(read) = self.names_by_row_delta(store, listing, entry, room)?
    {
      return Ok(ManifestRead::Read(read));
    }
    if let Some(logged) = store.manifest(&listing.manifest, room)? {
      return self
        .names_by_text(store, listing, (logged.position, &logged.text, 0))
        .map(ManifestRead::Read);
    }
    if let Some(text) = logs.given(&listing.manifest) {
      let entry = entry.ok_or_else(no_manifest)?;
      return self
        .names_by_text(store, listing, (entry.position, text, text.len()))
        .map(ManifestRead::Read);
    }
    match entry {
      Some(entry) => self.names_by_stored_delta(store, listing, (entry, decoder), room),
      None => Ok(ManifestRead::AskWhole(None)),
    }
  }

  /// `listing`'s files named by its manifest's whole `text`, checked first, `copied` bytes of it not lent by the store.
  fn names_by_text(
    &self,
    store: &impl Store,
    listing: Listing<'_>,
    (position, text, copied): (u64, &[u8], usize),
  ) -> Result<NamesRead, Refusal> {
    manifest::decode(text).map_err(|_| no_manifest())?;
    let planned = self
      .plan_changeset_files(store, listing.touched, &Names::Whole(text))?
      .ok_or_else(no_manifest)?;
    Ok(NamesRead {
      position,
      planned,
      copied,
      by_delta: false,
    })
  }

  /// `listing`'s files named by the lines of `delta`, which makes its manifest, at `position` of its log, of a parent
  /// changeset's, `copied` bytes of it not lent by the store; none where it does not answer for them all.
  fn names_by_delta(
    &self,
    store: &impl Store,
    listing: Listing<'_>,
    (position, delta, copied): (u64, &[u8], usize),
    room: &mut Admission,
  ) -> Result<Option<NamesRead>, Refusal> {
    let Some(names) = Names::of_delta(delta, room)? else {
      return Ok(None);
    };
    let planned = self.plan_changeset_files(store, listing.touched, &names)?;
    Ok(planned.map(|planned| NamesRead {
      position,
      planned,
      copied,
      by_delta: true,
    }))
  }

  /// [`Named::names_by_delta`] over the delta the manifest log's row keeps, where it may answer
  /// ([`Listing::answering_delta`]) and is at hand, what it lent given back where it does not answer.
  fn names_by_row_delta(
    &self,
    store: &impl Store,
    listing: Listing<'_>,
    entry: FileEntry,
    room: &mut Admission,
  ) -> Result<Option<NamesRead>, Refusal> {
    if listing.answering_delta(store, entry.position).is_none() {
      return Ok(None);
    }
    room_transaction(room, |room| {
      let Some((_, _, _, delta)) = store.manifest_delta(entry.position, room)? else {
        return Ok(None);
      };
      self.names_by_delta(store, listing, (entry.position, &delta, 0), room)
    })
  }

  /// [`Named::names_by_delta`] over the delta the manifest log's row keeps, where it may answer
  /// ([`Listing::answering_delta`]) and was let go: its bytes the changeset store's, which keeps the delta the client
  /// sent, so they are read only where they are the row's own, byte for byte ([`DeltaKept::identity`]). That store's row
  /// and then the bytes are asked of it between steps, both kept ([`Named::manifest_pending`]) for the manifest's own
  /// turn to be sent.
  fn names_by_stored_delta(
    &mut self,
    store: &impl Store,
    listing: Listing<'_>,
    (entry, decoder): (FileEntry, &mut ChunkDecoder),
    room: &mut Admission,
  ) -> Result<ManifestRead, Refusal> {
    if self.manifest_pending.node != Some(listing.manifest) {
      self.ask_named_manifest_rows(listing.manifest, entry.parents);
      return Ok(ManifestRead::Asked);
    }
    let row = self.manifest_pending.rows.get(&listing.manifest).copied();
    let Some(row) = row.filter(|_| !self.manifest_pending.unkept) else {
      self.manifest_pending.clear();
      return Ok(ManifestRead::AskWhole(None));
    };
    let whole = Ok(ManifestRead::AskWhole(Some(row.text)));
    let Some(kept) = listing
      .answering_delta(store, entry.position)
      .filter(|_| row.base.is_some())
    else {
      return whole;
    };
    let Some(stored) = self.manifest_pending.chunk.as_deref() else {
      self.manifest_pending.want = Some(crate::render::Want::Chunks {
        places: vec![row.place],
      });
      return Ok(ManifestRead::Asked);
    };
    let delta = decoder.decode_plain(&row.place, stored, room.left(), store.step_copy())?;
    if slates_vcs::ContentId::of(delta).0 != kept.identity {
      return whole;
    }
    match self.names_by_delta(store, listing, (entry.position, delta, delta.len()), room)? {
      Some(read) => Ok(ManifestRead::Read(read)),
      None => whole,
    }
  }

  /// Inserts validated file entries from [`Named::plan_changeset_files`] into `seen_files` and
  /// `files` (excluding revisions already held common by the client).
  fn commit_planned_files(
    &mut self,
    store: &impl Store,
    link: Node,
    items: Vec<(Vec<u8>, Node, FileEntry)>,
  ) {
    for (path, file_node, entry) in items {
      self.seen_files.insert((path.clone(), file_node));
      if !store
        .rev(&entry.link)
        .is_some_and(|rev| self.held.contains(rev))
      {
        self.files.entry(path).or_default().push((
          entry.position,
          PlannedRevision {
            node: file_node,
            entry,
            link,
          },
        ));
      }
    }
  }

  /// The file section over what was planned, each group in its log's order, returning manifest
  /// delta-cache budget back to `table_budget`.
  fn pull(mut self, table_budget: &mut Admission) -> Pull {
    self.sent_manifest_texts.clear(table_budget);
    let files = self
      .files
      .into_iter()
      .map(|(path, mut revisions)| {
        revisions.sort_unstable_by_key(|(position, _)| *position);
        (
          path,
          revisions.into_iter().map(|(_, planned)| planned).collect(),
        )
      })
      .collect();
    Pull::new(files, self.held)
  }
}

/// Decodes and writes one stored-delta changeset using `decoder`, returning its verified manifest
/// node (from `entry.manifest`, the delta's line-0 prefix against `base_manifest`, or
/// `Store::changeset_meta`).
fn put_stored_changeset_delta(
  decoder: &mut ChunkDecoder,
  (store, version, step_copy): (&impl Store, Version, crate::render::StepCopy),
  entry: ChangelogEntry,
  (parents, place, chunk): ([Node; 2], crate::render::StoredPlace, FrontChunk<'_>),
  (base_node, base_manifest): (Node, Node),
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<Node, Refusal> {
  let plain = resolve_front_plain(decoder, &place, chunk, room.left(), step_copy)?;
  let manifest = entry
    .manifest
    .or_else(|| manifest_from_delta(base_manifest, plain))
    .or_else(|| {
      store
        .changeset_meta(entry.rev)
        .map(|(manifest, _)| manifest)
    })
    .ok_or(Refusal::Store {
      what: "a changeset's manifest node",
    })?;
  put_delta_version(
    (entry.node, parents, entry.node, entry.flags),
    version,
    (base_node, plain),
    room,
    out,
  )?;
  Ok(manifest)
}

/// Per-file delta-base caches reset when opening a new file group in [`open_file_group_parts`].
type FileGroupReset<'a> = (
  &'a mut BoundedSent<Node>,
  &'a mut Option<([u8; 32], Node)>,
  &'a mut bool,
  Option<&'a mut Admission>,
);

/// Closes any previous file group, writes `path`'s header, and resets per-file delta caches without
/// borrowing `Walk::files.ahead` or `Walk::decoder` so callers emit stored chunks with zero copy.
fn open_file_group_parts(
  (had_open, opening_new, locator_key): (bool, bool, bool),
  path: &[u8],
  (sent, file_last, file_locator_mode, table_budget): FileGroupReset<'_>,
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  if !opening_new {
    return Ok(());
  }
  if had_open {
    changegroup::put_end(out);
  }
  changegroup::put_name(path, out).map_err(|_| unencodable("a path"))?;
  let budget = table_budget.unwrap_or(room);
  sent.clear(budget);
  *file_last = None;
  *file_locator_mode = locator_key;
  Ok(())
}

/// A revision written as delta `data` against `base` in `version`, its delta charged to `room`.
fn put_delta_version(
  (node, parents, link, flags): (Node, [Node; 2], Node, u16),
  version: Version,
  (base, data): (Node, &[u8]),
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  room.charge(to_u64(data.len()))?;
  let revision = Revision {
    node,
    p1: parents[0],
    p2: parents[1],
    base,
    link,
    flags: if version == Version::V02 { 0 } else { flags },
    info: None,
    protocol_flags: 0,
    data,
    sidedata: None,
  };
  changegroup::put_revision(&revision, version, out).map_err(|_| unencodable("a revision"))
}

/// A revision written whole against the null base in `version`, its delta charged to `room`.
fn put_whole(
  (node, parents, link, flags): (Node, [Node; 2], Node, u16),
  version: Version,
  text: &[u8],
  room: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  room.charge(to_u64(delta::HUNK_HEADER_LEN.saturating_add(text.len())))?;
  let revision = Revision {
    node,
    p1: parents[0],
    p2: parents[1],
    base: NULL_NODE,
    link,
    flags: if version == Version::V02 { 0 } else { flags },
    info: None,
    protocol_flags: 0,
    data: text,
    sidedata: None,
  };
  changegroup::put_revision_whole(&revision, version, out).map_err(|_| unencodable("a revision"))
}

/// A changeset's manifest node and the paths it touches, read from its text.
fn read_changeset(text: &[u8]) -> Result<(Node, &[u8]), Refusal> {
  let changeset = changeset::decode(text).map_err(|_| no_changeset_text())?;
  let manifest = pushkey::hex_node(changeset.manifest)
    .ok()
    .flatten()
    .ok_or(Refusal::Store {
      what: "a changeset's manifest node",
    })?;
  Ok((manifest, changeset.files))
}

/// A file revision a pull sends: its node, its log's row, and the changeset this changegroup links it to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedRevision {
  /// The node.
  node: Node,
  /// Its log's row.
  entry: FileEntry,
  /// The changeset it is linked to in this changegroup.
  link: Node,
}

/// The revisions every one of `revs` descends from: themselves and all their ancestors, a bit each of the view, found by
/// reading every row below the newest: the oracle [`pull::held`] is held to.
#[cfg(test)]
pub(super) fn common_ancestors(
  store: &impl Store,
  revs: &[Rev],
  admission: &mut Admission,
) -> Result<RevSet, Refusal> {
  let mut held = RevSet::new(store.count(), admission)?;
  let Some(top) = revs.iter().copied().max() else {
    return Ok(held);
  };
  for rev in revs {
    held.insert(*rev);
  }
  for rev in (0..=top).rev() {
    if held.contains(rev) {
      for parent in parents_of(store, rev)?.into_iter().flatten() {
        held.insert(parent);
      }
    }
  }
  Ok(held)
}

/// The refusal of a store that lacks a changeset's text, or holds one no reader takes.
fn no_changeset_text() -> Refusal {
  Refusal::Store {
    what: "a changeset's text",
  }
}

/// The refusal of a store that lacks a manifest revision, or holds one no reader takes.
fn no_manifest() -> Refusal {
  Refusal::Store {
    what: "a manifest revision",
  }
}

/// The markers relevant to the ancestors of `heads` (`obsstore.relevantmarkers`), sorted, each as 7.2 holds it (a
/// format 0 marker's parents are in its metadata; [`Tuple`]).
fn relevant_markers<'s>(
  store: &'s impl Store,
  heads: &[Rev],
  admission: &mut Admission,
) -> Result<Vec<Tuple<'s>>, Refusal> {
  admission.charge_items::<Tuple<'_>>(store.markers().count())?;
  let all: Vec<Tuple<'s>> = store
    .markers()
    .map(|marker| Tuple::of(&marker))
    .collect::<Result<_, _>>()
    .map_err(|_| unencodable("a marker whose timezone is past 64 bits"))?;
  if all.is_empty() {
    return Ok(Vec::new());
  }
  let links = all.iter().fold(0_usize, |total, marker| {
    let parents = marker.parent_nodes().map_or(0, |parents| parents.len());
    total
      .saturating_add(marker.successor_nodes().len())
      .saturating_add(parents)
      .saturating_add(1)
  });
  admission.charge_items::<(&[u8], usize)>(links)?;
  let index = MarkerIndex::new(&all);
  let mut pending: BTreeSet<&[u8]> = BTreeSet::new();
  let mut nodes: Vec<Node> = Vec::new();
  let held = pull::missing(store, heads, &[], admission)?;
  admission
    .charge_items::<(Node, &[u8], &[u8])>(usize::try_from(held.len()).unwrap_or(usize::MAX))?;
  for rev in held.iter() {
    nodes.push(node_of(store, rev)?);
  }
  pending.extend(nodes.iter().map(|node| &node[..]));
  let mut seen_nodes = pending.clone();
  let mut found: BTreeSet<usize> = BTreeSet::new();
  while !pending.is_empty() {
    let direct: BTreeSet<usize> = pending
      .iter()
      .flat_map(|node| index.direct(node))
      .filter(|marker| !found.contains(marker))
      .collect();
    pending = direct
      .iter()
      .filter_map(|marker| all.get(*marker).map(|marker| marker.predecessor))
      .filter(|predecessor| !seen_nodes.contains(predecessor))
      .collect();
    seen_nodes.extend(pending.iter().copied());
    found.extend(direct);
  }
  let mut markers: Vec<Tuple<'s>> = Vec::with_capacity(found.len());
  let mut all: Vec<Option<Tuple<'s>>> = all.into_iter().map(Some).collect();
  for at in found {
    if let Some(marker) = all.get_mut(at).and_then(Option::take) {
      markers.push(marker);
    }
  }
  markers.sort_by(Tuple::order);
  Ok(markers)
}

/// The markers by the nodes that make them relevant: a successor; a prune's predecessor; a prune's parent.
struct MarkerIndex<'m> {
  /// Markers naming the node as a successor.
  by_successor: BTreeMap<&'m [u8], Vec<usize>>,
  /// Prunes of the node.
  prunes_of: BTreeMap<&'m [u8], Vec<usize>>,
  /// Prunes naming the node as a parent of their predecessor.
  prunes_under: BTreeMap<&'m [u8], Vec<usize>>,
}

impl<'m> MarkerIndex<'m> {
  /// Indexes `markers`.
  fn new(markers: &'m [Tuple<'_>]) -> Self {
    let mut index = Self {
      by_successor: BTreeMap::new(),
      prunes_of: BTreeMap::new(),
      prunes_under: BTreeMap::new(),
    };
    for (at, marker) in markers.iter().enumerate() {
      for successor in marker.successor_nodes() {
        index.by_successor.entry(successor).or_default().push(at);
      }
      if marker.successors.is_empty() {
        index
          .prunes_of
          .entry(marker.predecessor)
          .or_default()
          .push(at);
        for parent in marker.parent_nodes().into_iter().flatten() {
          index.prunes_under.entry(parent).or_default().push(at);
        }
      }
    }
    index
  }

  /// The markers `node` makes directly relevant (the iterator holds both the index and `node`, as edition 2024's
  /// return-position `impl Trait` captures every lifetime in scope).
  fn direct(&self, node: &[u8]) -> impl Iterator<Item = usize> {
    [&self.by_successor, &self.prunes_of, &self.prunes_under]
      .into_iter()
      .flat_map(move |map| map.get(node).into_iter().flatten().copied())
  }
}

#[cfg(test)]
#[path = "getbundle_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
mod stream_slice_tests {
  use super::{Answering, Asked, Given};
  use crate::index::{HgIndex, Log, NewChangeset, ToSize};
  use crate::render::{StepCopy, StoredPlace, StoredRevision, Want};
  use crate::revlog_chunk::{self, Pass};
  use crate::serve::indexed::{Indexed, State};
  use crate::{Admission, NULL_NODE, Node, node};
  use slates_vcs::{ContentId, ContentStore};
  use std::collections::BTreeMap;

  struct SizedFixture {
    store: ContentStore,
    index: HgIndex,
    rows: BTreeMap<Node, StoredRevision>,
    chunks: BTreeMap<[u8; 32], Vec<u8>>,
    lengths: Vec<u32>,
    tip: Node,
  }

  /// Generates `len` deterministic pseudo-random printable ASCII bytes (SplitMix64) so revlog
  /// compression cannot shrink the chunk below its nominal size.
  fn incompressible_body(seed: u64, len: usize) -> String {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
      state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
      let mut z = state;
      z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
      z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
      let byte = u8::try_from((z ^ (z >> 31)) % 94).unwrap() + 0x21;
      out.push(char::from(byte));
    }
    out
  }

  /// Builds a 32-revision sized changelog fixture for `stream2` slicing tests.
  fn sized_fixture() -> SizedFixture {
    sized_fixture_with_body(0)
  }

  /// Builds a 32-revision sized changelog fixture with `body_len` incompressible ASCII bytes
  /// appended to each revision description.
  fn sized_fixture_with_body(body_len: usize) -> SizedFixture {
    let mut store = ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap();
    let mut index = HgIndex::new();
    let mut rows = BTreeMap::new();
    let mut chunks = BTreeMap::new();
    let mut lengths = Vec::new();
    let mut parent = NULL_NODE;
    for revision in 0..32u32 {
      let body = incompressible_body(u64::from(revision), body_len);
      let text = format!(
        "{}\nreviewer\n{revision} 0\n\nreview revision {revision}{body}\n",
        "0".repeat(40)
      )
      .into_bytes();
      let id = store.put_object(&text).unwrap();
      let hash = node::compute(&parent, &NULL_NODE, &text).unwrap();
      index
        .append_changesets(
          &mut store,
          &[NewChangeset {
            node: hash,
            p1: parent,
            p2: NULL_NODE,
            flags: 0,
            len: super::to_u64(text.len()),
            text: id,
            manifest: NULL_NODE,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      let mut chunk = Vec::new();
      revlog_chunk::chunk(&text, Pass::Send, &mut chunk).unwrap();
      let len = super::to_u64(chunk.len());
      let payload = ContentId::of(&chunk).0;
      rows.insert(
        hash,
        StoredRevision {
          text: id.0,
          base: None,
          place: StoredPlace {
            payload,
            offset: 0,
            len,
            chunk: true,
          },
        },
      );
      chunks.insert(payload, chunk);
      lengths.push(u32::try_from(len).unwrap());
      parent = hash;
    }
    index
      .keep_sized(
        &mut store,
        Log::Changelog,
        ToSize {
          from: 0,
          lengths: &lengths,
          streamable: true,
        },
      )
      .unwrap();
    SizedFixture {
      store,
      index,
      rows,
      chunks,
      lengths,
      tip: parent,
    }
  }

  /// Feeds any store want on `answer` from `rows` / `chunks`.
  fn feed_want(
    answer: &mut Answering,
    rows: &BTreeMap<Node, StoredRevision>,
    chunks: &BTreeMap<[u8; 32], Vec<u8>>,
  ) {
    match answer.wants().cloned() {
      Some(Want::Rows { logs }) => answer.give(Given::Rows(
        logs
          .iter()
          .map(|(_, nodes)| nodes.iter().map(|n| rows.get(n).copied()).collect())
          .collect(),
      )),
      Some(Want::Chunks { places }) => answer.give(Given::Chunks(
        places.iter().map(|p| chunks[&p.payload].clone()).collect(),
      )),
      Some(Want::Texts { .. }) => panic!("unexpected whole-text read"),
      None => {}
    }
  }

  /// A-937 (`StepCopy` per-turn slicing for `stream2`). Do: stream 32 sized revisions through
  /// `Answering::step` with `StepCopy::unlearned(256, 64)`. Expect: every public turn moves at
  /// most `256` stored chunk bytes and runs at most `1` data render step, total bytes match every
  /// revision's chunk length, and multiple turns emit the stream.
  #[test]
  fn stream2_payload_respects_step_copy_budget_per_turn() {
    let fixture = sized_fixture();
    let budget = 256u64;
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let room = || Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      state,
      (StepCopy::unlearned(budget, 64), &mut room()),
    )
    .unwrap();
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
      cg: Some(b"0"),
      stream: Some(b"1"),
      ..Default::default()
    };
    let mut answer = Answering::begin(&view, &asked, &mut room()).unwrap();
    let mut wire = Vec::new();
    let mut per_turn = Vec::new();
    let mut render_steps = Vec::new();
    for _ in 0..2000 {
      feed_want(&mut answer, &fixture.rows, &fixture.chunks);
      let _ = revlog_chunk::take_counts();
      let more = answer.step(&view, &mut room(), &mut wire).unwrap();
      let moved = revlog_chunk::take_counts().kept.stored_bytes;
      let data_steps = answer.take_stream_tally().unwrap_or_default().data.steps;
      if moved > 0 {
        assert!(
          moved <= budget,
          "turn moved {moved} stored chunk bytes past StepCopy budget {budget}"
        );
        assert!(
          data_steps <= 1,
          "turn ran {data_steps} data render steps, expected <= 1"
        );
        per_turn.push(moved);
        render_steps.push(data_steps);
      }
      if !more {
        let total: u64 = fixture.lengths.iter().copied().map(u64::from).sum();
        assert_eq!(per_turn.iter().sum::<u64>(), total);
        assert!(per_turn.len() > 1, "expected multi-turn slicing");
        assert!(wire.starts_with(b"HG20"));
        return;
      }
    }
    panic!("stream did not complete");
  }

  struct DeferralTrace {
    finished: bool,
    revlog_bytes: u64,
    deferred_turns: usize,
    phaseroots_own_turns: usize,
  }

  fn contains_phaseroots(bytes: &[u8]) -> bool {
    bytes
      .windows(b"phaseroots".len())
      .any(|w| w == b"phaseroots")
  }

  fn record_turn_deferral(
    trace: &mut DeferralTrace,
    (moved, total_revlog): (u64, u64),
    (more, has_phaseroots): (bool, bool),
  ) {
    trace.revlog_bytes += moved;
    trace.finished |= !more;
    if trace.revlog_bytes != total_revlog {
      return;
    }
    if moved > 0 && more && !has_phaseroots {
      trace.deferred_turns += 1;
    } else if moved == 0 && has_phaseroots {
      trace.phaseroots_own_turns += 1;
    }
  }

  /// Drives `answer` with per-turn `Admission::new(turn_room)` and records whether the final
  /// revlog chunk turn deferred `phaseroots` onto its own dedicated turn.
  fn drive_deferred_phaseroots(
    answer: &mut Answering,
    view: &Indexed<'_>,
    fixture: &SizedFixture,
    turn_room: u64,
  ) -> (Vec<u8>, DeferralTrace) {
    let total_revlog: u64 = fixture.lengths.iter().copied().map(u64::from).sum();
    let mut wire = Vec::new();
    let mut trace = DeferralTrace {
      finished: false,
      revlog_bytes: 0,
      deferred_turns: 0,
      phaseroots_own_turns: 0,
    };
    for _ in 0..2000 {
      feed_want(answer, &fixture.rows, &fixture.chunks);
      let _ = revlog_chunk::take_counts();
      let wire_before = wire.len();
      let mut tight = Admission::new(turn_room);
      let more = answer.step(view, &mut tight, &mut wire).unwrap();
      let moved = revlog_chunk::take_counts().kept.stored_bytes;
      let has_phaseroots = contains_phaseroots(&wire[wire_before..]);
      record_turn_deferral(&mut trace, (moved, total_revlog), (more, has_phaseroots));
      if !more {
        break;
      }
    }
    (wire, trace)
  }

  /// Room deferral of `phaseroots` at the end of a `stream2` turn. Do: stream a non-publishing
  /// repository with incompressible revlog chunks (`L >= 200`) and a draft root using a per-turn
  /// `Admission` in `[max_chunk, last_chunk + 31)`, leaving strictly less than the 31-byte
  /// `phaseroots` header charge after the final revlog chunk. Expect: the final revlog chunk turn
  /// returns `more == true` without `phaseroots` (`deferred_turns == 1`), a subsequent turn emits
  /// `phaseroots` alone with zero revlog bytes (`phaseroots_own_turns == 1`), the stream completes
  /// cleanly (`more == false`), and the wire stream starts with `HG20`.
  #[test]
  fn stream2_defers_phaseroots_when_turn_room_is_exhausted() {
    let fixture = sized_fixture_with_body(320);
    let max_chunk = u64::from(fixture.lengths.iter().copied().max().unwrap());
    let last_chunk = u64::from(*fixture.lengths.last().unwrap());
    assert!(
      last_chunk >= 200,
      "incompressible chunk too small: {last_chunk}"
    );
    let turn_room = max_chunk + 10;
    assert!(
      turn_room < last_chunk + 31,
      "turn_room {turn_room} must leave < 31 B after final chunk {last_chunk}"
    );
    let roots = [crate::phases::PhaseHead {
      phase: crate::phases::Phase::Draft,
      node: fixture.tip,
    }];
    let state = State {
      roots: &roots,
      bookmarks: &[],
      publishing: false,
      markers: &[],
    };
    let mut init_room = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      state,
      (StepCopy::unlearned(max_chunk, 64), &mut init_room),
    )
    .unwrap();
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
      cg: Some(b"0"),
      stream: Some(b"1"),
      ..Default::default()
    };
    let mut answer = Answering::begin(&view, &asked, &mut init_room).unwrap();
    let (wire, trace) = drive_deferred_phaseroots(&mut answer, &view, &fixture, turn_room);
    assert!(trace.finished, "stream did not finish");
    assert_eq!(
      trace.deferred_turns, 1,
      "expected final revlog chunk turn to defer phaseroots"
    );
    assert_eq!(
      trace.phaseroots_own_turns, 1,
      "expected phaseroots alone on its own turn after revlogs"
    );
    assert!(wire.starts_with(b"HG20"));
    assert!(
      contains_phaseroots(&wire),
      "deferred phaseroots entry missing from stream2 payload"
    );
  }

  /// Encodes `plain` as a revlog chunk through `revlog_chunk::chunk`.
  fn zstd_chunk_of(plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    revlog_chunk::chunk(plain, revlog_chunk::Pass::Send, &mut out).expect("zstd chunk");
    out
  }

  /// Verifies [`super::ChunkDecoder`] refuses tight admission and invalid chunk headers by kind.
  fn assert_chunk_decoder_refusals(
    decoder: &mut super::ChunkDecoder,
    place: &crate::render::StoredPlace,
    zstd_chunk: &[u8],
    step: StepCopy,
  ) {
    assert!(matches!(
      decoder.decode_plain(place, zstd_chunk, 16, step),
      Err(super::Refusal::PastAdmission(_))
    ));
    assert!(matches!(
      decoder.decode_plain(place, b"?", 1 << 20, step),
      Err(super::Refusal::Store { .. })
    ));
  }

  /// Do: decode a mix of zstd, zlib, `u`-prefixed, leading-NUL raw, and oversized zstd revlog
  /// chunks through one [`super::ChunkDecoder`] under a bounded `StepCopy`, then call `trim`.
  /// Expect: bit-exact outputs, non-vacuity `dctx_reuses > 0` and `scratch_reuses > 0`, oversized
  /// scratch capacity shed back below `step_copy.bytes`, `revlog_chunk::take_counts` decode
  /// counters populated identically for shard telemetry, and tight-admission / corrupt chunks
  /// refused by kind.
  #[test]
  fn chunk_decoder_reuses_dctx_and_scratch_and_sheds_oversized_capacity() {
    let _ = super::take_decode_counts();
    let _ = revlog_chunk::take_counts();
    let mut decoder = super::ChunkDecoder::default();
    let place = crate::render::StoredPlace {
      payload: [0; 32],
      offset: 0,
      len: 0,
      chunk: true,
    };
    let step = StepCopy::unlearned(4096, 64);
    let plain_a = b"alpha chunk payload ".repeat(40);
    let plain_b = b"beta chunk payload ".repeat(50);
    let plain_huge = b"oversized chunk ".repeat(1024);
    let plain_zlib = b"zlib chunk payload ".repeat(32);
    let (zstd_a, zstd_b, huge_chunk) = (
      zstd_chunk_of(&plain_a),
      zstd_chunk_of(&plain_b),
      zstd_chunk_of(&plain_huge),
    );
    let mut zlib_chunk = Vec::new();
    crate::compression::compress(
      crate::compression::Engine::Zlib,
      6,
      &plain_zlib,
      &mut zlib_chunk,
    )
    .expect("zlib chunk");

    let cases: [(&[u8], &[u8]); 6] = [
      (&zstd_a, &plain_a),
      (&zstd_b, &plain_b),
      (&zlib_chunk, &plain_zlib),
      (b"\0raw bdiff header bytes", b"\0raw bdiff header bytes"),
      (b"uuncompressed text", b"uncompressed text"),
      (&huge_chunk, &plain_huge),
    ];
    for (stored, expected) in cases {
      let decoded = decoder.decode_plain(&place, stored, 1 << 20, step).unwrap();
      assert_eq!(decoded, expected);
    }
    assert!(decoder.scratch.capacity() > 4096);
    decoder.trim(step);
    assert!(decoder.scratch.capacity() <= 4096);
    assert_chunk_decoder_refusals(&mut decoder, &place, &zstd_b, step);
    assert_chunk_decoder_counts(plain_huge.len());
  }

  /// Verifies both `getbundle::take_decode_counts` and `revlog_chunk::take_counts` recorded reuse
  /// and exact byte telemetry.
  fn assert_chunk_decoder_counts(min_plain_bytes: usize) {
    let counts = super::take_decode_counts();
    let chunk_counts = revlog_chunk::take_counts();
    assert!(counts.dctx_reuses >= 2, "expected DCtx reuse: {counts:?}");
    assert!(
      counts.scratch_reuses >= 2,
      "expected scratch reuse: {counts:?}"
    );
    assert!(counts.plain_bytes >= u64::try_from(min_plain_bytes).unwrap_or(0));
    assert_eq!(chunk_counts.decode.chunks, counts.chunks);
    assert_eq!(chunk_counts.decode.plain_bytes, counts.plain_bytes);
    assert_eq!(chunk_counts.decode_most, counts.most_bytes);
  }

  /// Do: warm [`super::ChunkDecoder`]'s scratch to 4096 B, then decode a small zlib chunk under a
  /// tight `most = 512` (so `run_into_reused` discards the oversized scratch), then decode a second
  /// small zlib chunk under generous `most = 4096`. Expect: discarded scratch does NOT increment
  /// `DecodeCounts::scratch_reuses`, while genuinely preserved scratch increments it by 1.
  #[test]
  fn chunk_decoder_does_not_count_discarded_scratch_as_reuse() {
    let _ = super::take_decode_counts();
    let mut decoder = super::ChunkDecoder::default();
    let place = crate::render::StoredPlace {
      payload: [0; 32],
      offset: 0,
      len: 0,
      chunk: true,
    };
    let step = StepCopy::unlearned(8192, 64);
    let large = b"warm-scratch-".repeat(320); // 4160 bytes
    let small = b"small-zlib-chunk";
    let (mut large_zlib, mut small_zlib) = (Vec::new(), Vec::new());
    crate::compression::compress(crate::compression::Engine::Zlib, 6, &large, &mut large_zlib)
      .expect("large zlib");
    crate::compression::compress(crate::compression::Engine::Zlib, 6, small, &mut small_zlib)
      .expect("small zlib");

    assert_eq!(
      decoder
        .decode_plain(&place, &large_zlib, 8192, step)
        .unwrap(),
      large.as_slice()
    );
    assert!(decoder.scratch.capacity() >= 4096);
    let _ = super::take_decode_counts();
    let before_reuses = decoder.scratch_reuses;

    // Tight `most = 512 < scratch.capacity()` forces `run_into_reused` to discard `scratch`.
    assert_eq!(
      decoder
        .decode_plain(&place, &small_zlib, 512, step)
        .unwrap(),
      small.as_slice()
    );
    let after_discard = super::take_decode_counts();
    assert_eq!(
      after_discard.scratch_reuses, 0,
      "discarded scratch must not increment DECODE_SCRATCH_REUSES"
    );
    assert_eq!(decoder.scratch_reuses, before_reuses);

    // Generous `most = 4096 >= scratch.capacity()` genuinely reuses `scratch`.
    assert_eq!(
      decoder
        .decode_plain(&place, &small_zlib, 4096, step)
        .unwrap(),
      small.as_slice()
    );
    let after_reuse = super::take_decode_counts();
    assert_eq!(after_reuse.scratch_reuses, 1);
    assert_eq!(decoder.scratch_reuses, before_reuses.saturating_add(1));
  }

  /// R5 (P5 parity). Do: decode an empty stored revlog chunk (`b""`, `place.chunk == true`)
  /// through [`super::ChunkDecoder::decode_plain`] and through `revlog_chunk::decode_counted`.
  /// Expect: both return empty bytes and increment `COUNTS.decode.chunks` by 1 with identical
  /// `plain_bytes`, `stored_bytes`, and `decode_most` counters.
  #[test]
  fn chunk_decoder_counts_empty_stored_revlog_chunk_identically_to_decode_counted() {
    let _ = super::take_decode_counts();
    let _ = revlog_chunk::take_counts();
    let oracle_plain = revlog_chunk::decode_counted(&[], 1 << 20).unwrap();
    let oracle_counts = revlog_chunk::take_counts();

    let mut decoder = super::ChunkDecoder::default();
    let place = crate::render::StoredPlace {
      payload: [0; 32],
      offset: 0,
      len: 0,
      chunk: true,
    };
    let step = StepCopy::unlearned(4096, 64);
    let decoded = decoder.decode_plain(&place, &[], 1 << 20, step).unwrap();
    let decode_counts = super::take_decode_counts();
    let chunk_counts = revlog_chunk::take_counts();

    assert!(oracle_plain.is_empty());
    assert!(decoded.is_empty());
    assert_eq!(oracle_counts.decode.chunks, 1);
    assert_eq!(chunk_counts.decode.chunks, oracle_counts.decode.chunks);
    assert_eq!(decode_counts.chunks, oracle_counts.decode.chunks);
    assert_eq!(
      chunk_counts.decode.plain_bytes,
      oracle_counts.decode.plain_bytes
    );
    assert_eq!(
      chunk_counts.decode.stored_bytes,
      oracle_counts.decode.stored_bytes
    );
    assert_eq!(chunk_counts.decode_most, oracle_counts.decode_most);
  }

  /// W12-A2 `decode_chunks_batch` seam parity & refusal check (`W12-A2b` `BulkPool` handoff).
  /// Do: pack zstd, zlib, `u`-uncompressed, leading-NUL raw, empty, non-chunk, corrupt, and
  /// over-admission items into one flat buffer, run [`super::decode_chunks_slice`], and compare
  /// every valid item and refusal against inline [`super::ChunkDecoder::decode_plain`].
  /// Expect: byte-for-byte identical decoded outputs, identical `PastAdmission`/`Corrupt` refusals,
  /// and accurate `DecodedBatchStats` with zero shard TLS side effects during worker execution.
  #[test]
  fn decode_chunks_batch_parity_and_refusals() {
    let _ = super::take_decode_counts();
    let _ = revlog_chunk::take_counts();
    let step = StepCopy::unlearned(16_384, 64);

    let plain_zstd = b"mercurial-zstd-batch-payload-".repeat(20);
    let mut zstd_chunk = Vec::new();
    revlog_chunk::chunk(&plain_zstd, revlog_chunk::Pass::Send, &mut zstd_chunk).unwrap();

    let plain_zlib = b"mercurial-zlib-batch-payload-".repeat(12);
    let mut zlib_chunk = Vec::new();
    crate::compression::compress(
      crate::compression::Engine::Zlib,
      6,
      &plain_zlib,
      &mut zlib_chunk,
    )
    .unwrap();

    let marked_chunk = b"uplain-uncompressed".to_vec();
    let raw_nul = b"\x00\x00\x00\x01raw-delta".to_vec();
    let non_chunk = b"raw-unframed-text".to_vec();
    let corrupt = b"?not-a-valid-revlog-header".to_vec();

    let items: [(&[u8], bool, u64); 8] = [
      (&zstd_chunk, true, 1 << 20),
      (&zlib_chunk, true, 1 << 20),
      (&marked_chunk, true, 1 << 20),
      (&raw_nul, true, 1 << 20),
      (&[], true, 1 << 20),
      (&non_chunk, false, 1 << 20),
      (&corrupt, true, 1 << 20),
      (&zstd_chunk, true, 16),
    ];

    let mut data = Vec::new();
    let mut specs = Vec::new();
    for (bytes, is_chunk, most) in items {
      let start = u32::try_from(data.len()).unwrap();
      data.extend_from_slice(bytes);
      let end = u32::try_from(data.len()).unwrap();
      specs.push(super::DecodeChunkSpec {
        start,
        end,
        is_chunk,
        most,
      });
    }

    let slice = super::decode_chunks_slice(&data, &specs, 1 << 20, step);
    // Off-shard batch decode must not mutate shard TLS telemetry until `fold_decoded_batch_stats`.
    assert_eq!(super::take_decode_counts().chunks, 0);
    assert_eq!(slice.stats.chunks, 5);

    let mut inline = super::ChunkDecoder::default();
    for (idx, (bytes, is_chunk, most)) in items.iter().enumerate() {
      let place = crate::render::StoredPlace {
        payload: [0; 32],
        offset: 0,
        len: bytes.len() as u64,
        chunk: *is_chunk,
      };
      let expected = inline.decode_plain(&place, bytes, *most, step);
      match (&slice.results[idx], expected) {
        (super::DecodedOutcome::Ready(range), Ok(want)) => {
          let got = &slice.data[range.start as usize..range.end as usize];
          assert_eq!(got, want, "item {idx} plain bytes mismatch");
        }
        (
          super::DecodedOutcome::Refused(revlog_chunk::DecodeRefused::Corrupt),
          Err(super::Refusal::Store { .. }),
        ) => {}
        (
          super::DecodedOutcome::Refused(revlog_chunk::DecodeRefused::PastAdmission(_)),
          Err(super::Refusal::PastAdmission(_)),
        ) => {}
        (got, want) => panic!("item {idx} refusal mismatch: got {got:?}, want {want:?}"),
      }
    }
    assert_folded_batch_stats(slice.stats);
  }

  /// Verifies that folding `stats` updates both `getbundle::take_decode_counts` and
  /// `revlog_chunk::take_counts` with exact chunk counts, byte sums, and per-chunk maximum.
  fn assert_folded_batch_stats(stats: super::DecodedBatchStats) {
    let _ = super::take_decode_counts();
    let _ = revlog_chunk::take_counts();
    super::fold_decoded_batch_stats(stats);
    let folded = super::take_decode_counts();
    let chunk_counts = revlog_chunk::take_counts();
    assert_eq!(folded.chunks, stats.chunks);
    assert_eq!(folded.plain_bytes, stats.plain_bytes);
    assert_eq!(folded.most_bytes, stats.most_bytes);
    assert_eq!(chunk_counts.decode.chunks, stats.chunks);
    assert_eq!(chunk_counts.decode.plain_bytes, stats.plain_bytes);
    assert_eq!(chunk_counts.decode.stored_bytes, stats.stored_bytes);
    assert_eq!(chunk_counts.decode_most, stats.most_bytes);
  }

  /// Packs `chunks` into one contiguous [`crate::render::FlatChunks`] for `give_chunks_flat`.
  fn pack_flat(chunks: &[&[u8]]) -> crate::render::FlatChunks {
    let mut data = Vec::new();
    let mut ranges = Vec::with_capacity(chunks.len());
    for chunk in chunks {
      let start = u32::try_from(data.len()).unwrap();
      data.extend_from_slice(chunk);
      let end = u32::try_from(data.len()).unwrap();
      ranges.push(start..end);
    }
    crate::render::FlatChunks { data, ranges }
  }

  /// Builds a let-go fixture (non-resident changelog delta, manifest, and file) so `Walk` uses
  /// `Files::chunk_batches` and supports `take_decode_batch` / `give_decoded_batch`.
  struct StoredWalkFixture {
    store: ContentStore,
    index: HgIndex,
    rows: BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: BTreeMap<[u8; 32], Vec<u8>>,
    tip: Node,
  }

  fn stored_walk_fixture() -> StoredWalkFixture {
    let mut mut_store = ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap();
    let mut index = HgIndex::new();
    let mut rows = BTreeMap::new();
    let mut chunks = BTreeMap::new();

    let file_text = b"hello file body\n".to_vec();
    let file_node = node::compute(&NULL_NODE, &NULL_NODE, &file_text).unwrap();
    let file_id = mut_store.put_object(&file_text).unwrap();
    let mut file_chunk = Vec::new();
    revlog_chunk::chunk(&file_text, Pass::Send, &mut file_chunk).unwrap();
    let file_payload = ContentId::of(&file_chunk).0;
    rows.insert(
      (b"a.txt".to_vec(), file_node),
      StoredRevision {
        text: file_id.0,
        base: None,
        place: StoredPlace {
          payload: file_payload,
          offset: 0,
          len: super::to_u64(file_chunk.len()),
          chunk: true,
        },
      },
    );
    chunks.insert(file_payload, file_chunk);

    let mut manifest_text = b"a.txt\0".to_vec();
    crate::pushkey::encode_hex(&file_node, &mut manifest_text);
    manifest_text.push(b'\n');
    let manifest_node = node::compute(&NULL_NODE, &NULL_NODE, &manifest_text).unwrap();
    let manifest_id = mut_store.put_object(&manifest_text).unwrap();
    let mut manifest_chunk = Vec::new();
    revlog_chunk::chunk(&manifest_text, Pass::Send, &mut manifest_chunk).unwrap();
    let manifest_payload = ContentId::of(&manifest_chunk).0;
    rows.insert(
      (crate::push::intake::MANIFEST_PATH.to_vec(), manifest_node),
      StoredRevision {
        text: manifest_id.0,
        base: None,
        place: StoredPlace {
          payload: manifest_payload,
          offset: 0,
          len: super::to_u64(manifest_chunk.len()),
          chunk: true,
        },
      },
    );
    chunks.insert(manifest_payload, manifest_chunk);

    let mut cs0_text = Vec::new();
    crate::pushkey::encode_hex(&manifest_node, &mut cs0_text);
    cs0_text.extend_from_slice(b"\nauthor\n0 0\na.txt\n\nc0\n");
    let cs0_node = node::compute(&NULL_NODE, &NULL_NODE, &cs0_text).unwrap();
    let cs0_id = mut_store.put_object(&cs0_text).unwrap();
    let mut cs0_chunk = Vec::new();
    revlog_chunk::chunk(&cs0_text, Pass::Send, &mut cs0_chunk).unwrap();
    let cs0_payload = ContentId::of(&cs0_chunk).0;
    rows.insert(
      (crate::push::intake::CHANGELOG_PATH.to_vec(), cs0_node),
      StoredRevision {
        text: cs0_id.0,
        base: None,
        place: StoredPlace {
          payload: cs0_payload,
          offset: 0,
          len: super::to_u64(cs0_chunk.len()),
          chunk: true,
        },
      },
    );
    chunks.insert(cs0_payload, cs0_chunk);

    let mut cs1_text = Vec::new();
    crate::pushkey::encode_hex(&manifest_node, &mut cs1_text);
    cs1_text.extend_from_slice(b"\nauthor\n1 0\n\nc1\n");
    let cs1_node = node::compute(&cs0_node, &NULL_NODE, &cs1_text).unwrap();
    let cs1_id = mut_store.put_object(&cs1_text).unwrap();
    let mut cs1_delta = Vec::new();
    crate::delta::encode_lines(&cs0_text, &cs1_text, &mut cs1_delta).unwrap();
    let mut cs1_chunk = Vec::new();
    revlog_chunk::chunk(&cs1_delta, Pass::Send, &mut cs1_chunk).unwrap();
    let cs1_payload = ContentId::of(&cs1_chunk).0;
    rows.insert(
      (crate::push::intake::CHANGELOG_PATH.to_vec(), cs1_node),
      StoredRevision {
        text: cs1_id.0,
        base: Some(cs0_id.0),
        place: StoredPlace {
          payload: cs1_payload,
          offset: 0,
          len: super::to_u64(cs1_chunk.len()),
          chunk: true,
        },
      },
    );
    chunks.insert(cs1_payload, cs1_chunk);

    index
      .append_changesets(
        &mut mut_store,
        &[
          NewChangeset {
            node: cs0_node,
            p1: NULL_NODE,
            p2: NULL_NODE,
            flags: 0,
            len: super::to_u64(cs0_text.len()),
            text: cs0_id,
            manifest: manifest_node,
            closed: false,
            branch: b"default",
          },
          NewChangeset {
            node: cs1_node,
            p1: cs0_node,
            p2: NULL_NODE,
            flags: 0,
            len: super::to_u64(cs1_text.len()),
            text: cs1_id,
            manifest: manifest_node,
            closed: false,
            branch: b"default",
          },
        ],
      )
      .unwrap();
    index
      .append_revisions(
        &mut mut_store,
        Log::Manifest,
        &[crate::index::NewRevision {
          node: manifest_node,
          p1: NULL_NODE,
          p2: NULL_NODE,
          link: cs0_node,
          flags: 0,
          len: super::to_u64(manifest_text.len()),
          bytes: manifest_id,
          block: None,
        }],
      )
      .unwrap();
    index
      .append_revisions(
        &mut mut_store,
        Log::File(b"a.txt"),
        &[crate::index::NewRevision {
          node: file_node,
          p1: NULL_NODE,
          p2: NULL_NODE,
          link: cs0_node,
          flags: 0,
          len: super::to_u64(file_text.len()),
          bytes: file_id,
          block: None,
        }],
      )
      .unwrap();

    for id in [file_id, manifest_id, cs0_id, cs1_id] {
      let _ = mut_store.let_go_object_landed(&id, &|_| None);
    }

    StoredWalkFixture {
      store: mut_store,
      index,
      rows,
      chunks,
      tip: cs1_node,
    }
  }

  fn feed_flat_want(answer: &mut Answering, fx: &StoredWalkFixture) {
    match answer.wants().cloned() {
      Some(Want::Rows { logs }) => answer.give(Given::Rows(
        logs
          .iter()
          .map(|(path, nodes)| {
            nodes
              .iter()
              .map(|n| fx.rows.get(&(path.clone(), *n)).copied())
              .collect()
          })
          .collect(),
      )),
      Some(Want::Chunks { places }) => {
        let refs: Vec<&[u8]> = places
          .iter()
          .map(|p| fx.chunks[&p.payload].as_slice())
          .collect();
        answer.give_chunks_flat(pack_flat(&refs));
      }
      Some(Want::Texts { .. }) => panic!("unexpected whole-text read"),
      None => {}
    }
  }

  /// Advances `answer` over `view`/`fx` until `stop(&answer)` holds, appending emitted wire bytes.
  fn advance_walk_until(
    answer: &mut Answering,
    view: &Indexed<'_>,
    fx: &StoredWalkFixture,
    out: &mut Vec<u8>,
    stop: impl Fn(&Answering) -> bool,
  ) {
    for _ in 0..64 {
      feed_flat_want(answer, fx);
      if stop(answer) {
        return;
      }
      let more = answer
        .step(view, &mut Admission::new(8 * 1024 * 1024), out)
        .unwrap();
      if !more {
        return;
      }
    }
  }

  /// Verifies that stepping while a batch is `InFlight` or after installing a malformed empty
  /// [`super::DecodedChunkBatch`] refuses with `Err(Refusal::Store { .. })` and writes 0 bytes.
  fn assert_in_flight_and_malformed_refused(
    answer: &mut Answering,
    view: &Indexed<'_>,
    step: StepCopy,
  ) {
    let budget = super::DecodeBudget {
      per_chunk_max_bytes: 1 << 20,
      batch_total_max_bytes: 1 << 20,
    };
    let pending = answer
      .take_decode_batch(budget, step)
      .expect("batch ready for take_decode_batch");
    let mut corrupt_out = Vec::new();
    let in_flight = answer.step(view, &mut Admission::new(8 * 1024 * 1024), &mut corrupt_out);
    assert!(
      matches!(in_flight, Err(super::Refusal::Store { .. })),
      "stepping while InFlight must refuse with Refusal::Store, got {in_flight:?}"
    );
    assert!(corrupt_out.is_empty());

    answer.give_decoded_batch(super::DecodedChunkBatch::from_parts(
      pending.tag(),
      Vec::new(),
      Vec::new(),
      Default::default(),
      None,
    ));
    let malformed = answer.step(view, &mut Admission::new(8 * 1024 * 1024), &mut corrupt_out);
    assert!(
      matches!(malformed, Err(super::Refusal::Store { .. })),
      "stepping after malformed DecodedChunkBatch must refuse with Refusal::Store, got {malformed:?}"
    );
    assert!(corrupt_out.is_empty());
  }

  /// W12-A2 R1 Blocker #2: Do: advance a let-go changegroup walk until the manifest (and file)
  /// chunk batch is loaded via `give_chunks_flat`, call `take_decode_batch` without calling
  /// `give_decoded_batch` (leaving the batch `InFlight`), and call `answer.step`; also test
  /// delivering a malformed empty `DecodedChunkBatch::from_parts(tag, Vec::new(), Vec::new(), ..)`.
  /// Expect: both refuse with `Err(Refusal::Store { .. })` and write zero corrupted revision bytes.
  #[test]
  fn walk_refuses_in_flight_and_malformed_decoded_batch_without_empty_corruption() {
    let fx = stored_walk_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut room = Admission::new(8 * 1024 * 1024);
    let step = StepCopy::unlearned(16_384, 64);
    let view = Indexed::new(&fx.index, &fx.store, state, (step, &mut room)).unwrap();
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&fx.tip, &mut heads_hex);
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &heads_hex,
      ..Default::default()
    };

    let mut changeset_answer = Answering::begin(&view, &asked, &mut room).unwrap();
    let mut wire = Vec::new();
    advance_walk_until(&mut changeset_answer, &view, &fx, &mut wire, |a| {
      a.walk.as_ref().is_some_and(|w| {
        matches!(w.at, Some(super::At::Changelog(_))) && !w.changesets.chunk_batches.is_empty()
      })
    });
    assert_in_flight_and_malformed_refused(&mut changeset_answer, &view, step);

    let mut manifest_answer = Answering::begin(&view, &asked, &mut room).unwrap();
    wire.clear();
    advance_walk_until(&mut manifest_answer, &view, &fx, &mut wire, |a| {
      a.walk.as_ref().is_some_and(|w| {
        matches!(w.at, Some(super::At::Manifests(_, _))) && !w.manifests.chunk_batches.is_empty()
      })
    });
    assert_in_flight_and_malformed_refused(&mut manifest_answer, &view, step);

    let mut file_answer = Answering::begin(&view, &asked, &mut room).unwrap();
    wire.clear();
    advance_walk_until(&mut file_answer, &view, &fx, &mut wire, |a| {
      a.walk.as_ref().is_some_and(|w| {
        matches!(w.at, Some(super::At::Files { .. })) && !w.files.chunk_batches.is_empty()
      })
    });
    assert_in_flight_and_malformed_refused(&mut file_answer, &view, step);

    let mut fallback_fx = stored_walk_fixture();
    for ((path, _), row) in &mut fallback_fx.rows {
      if path == b"a.txt" {
        row.base = Some([0xef; 32]);
      }
    }
    let fallback_view = Indexed::new(
      &fallback_fx.index,
      &fallback_fx.store,
      state,
      (step, &mut room),
    )
    .unwrap();
    let mut file_fallback_answer = Answering::begin(&fallback_view, &asked, &mut room).unwrap();
    wire.clear();
    advance_walk_until(
      &mut file_fallback_answer,
      &fallback_view,
      &fallback_fx,
      &mut wire,
      |a| {
        a.walk.as_ref().is_some_and(|w| {
          matches!(w.at, Some(super::At::Files { .. })) && !w.files.chunk_batches.is_empty()
        })
      },
    );
    assert_in_flight_and_malformed_refused(&mut file_fallback_answer, &fallback_view, step);
  }

  /// Asserts that `got_wire` and `want_wire` decode to identical changegroup part payloads.
  fn assert_bundle2_payload_equal(got_wire: &[u8], want_wire: &[u8]) {
    let mut room = Admission::new(8 * 1024 * 1024);
    let want_bundle = crate::bundle2::Bundle2::decode(want_wire, &mut room).unwrap();
    let got_bundle = crate::bundle2::Bundle2::decode(got_wire, &mut room).unwrap();
    assert_eq!(got_bundle.parts.len(), want_bundle.parts.len());
    assert_eq!(
      got_bundle.payload_bytes(0, &mut room).unwrap(),
      want_bundle.payload_bytes(0, &mut room).unwrap()
    );
  }

  /// W12-A2 P3 #1 (partially-drained `ChunkBatchBuf` before `take_decode_batch`): Do: load a
  /// 2-changeset flat batch (`cs0`, `cs1`), emit `cs0` inline (consuming index 0 so index 0 is
  /// dead and index 1 remains live), then call `take_decode_batch` -> `decode_chunks_batch` ->
  /// `give_decoded_batch` and finish emitting the changegroup.
  /// Expect: spec 0 is `DecodeChunkSpec { start: 0, end: 0, is_chunk: false, most: 0 }`,
  /// `decode_chunks_batch` decodes only 1 chunk (zero dead-byte copy into `DecodedChunkBatch::data`),
  /// and the full changegroup equals the inline baseline byte-for-byte.
  #[test]
  fn take_decode_batch_skips_already_consumed_indices_with_zero_dead_copy() {
    let fx = stored_walk_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut room = Admission::new(8 * 1024 * 1024);
    let step = StepCopy::unlearned(16_384, 64);
    let view = Indexed::new(&fx.index, &fx.store, state, (step, &mut room)).unwrap();
    let tiny_view = Indexed::new(
      &fx.index,
      &fx.store,
      state,
      (StepCopy::unlearned(1, 1), &mut room),
    )
    .unwrap();
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&fx.tip, &mut heads_hex);
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &heads_hex,
      ..Default::default()
    };

    let mut baseline = Answering::begin(&view, &asked, &mut room).unwrap();
    let mut want_wire = Vec::new();
    advance_walk_until(&mut baseline, &view, &fx, &mut want_wire, |_| false);

    let mut answer = Answering::begin(&view, &asked, &mut room).unwrap();
    let mut got_wire = Vec::new();
    advance_walk_until(&mut answer, &view, &fx, &mut got_wire, |a| {
      a.walk
        .as_ref()
        .is_some_and(|w| !w.changesets.chunk_batches.is_empty())
    });
    assert!(answer.step(&tiny_view, &mut room, &mut got_wire).unwrap());
    let pending = answer
      .take_decode_batch(
        super::DecodeBudget {
          per_chunk_max_bytes: 1 << 20,
          batch_total_max_bytes: 1 << 20,
        },
        step,
      )
      .expect("partially-drained changeset batch ready for take_decode_batch");
    assert_eq!(pending.specs.len(), 2);
    assert_eq!(
      pending.specs[0],
      super::DecodeChunkSpec {
        start: 0,
        end: 0,
        is_chunk: false,
        most: 0,
      }
    );
    assert!(pending.specs[1].is_chunk && pending.specs[1].end > pending.specs[1].start);

    let decoded = super::decode_chunks_batch(pending);
    assert_eq!(decoded.stats.chunks, 1);
    assert_eq!(
      decoded.outcome(0),
      Some(&super::DecodedOutcome::Ready(0..0))
    );
    assert!(decoded.stored_data.is_none());
    answer.give_decoded_batch(decoded);
    advance_walk_until(&mut answer, &view, &fx, &mut got_wire, |_| false);
    assert_bundle2_payload_equal(&got_wire, &want_wire);
  }

  /// Packs `count` identical copies of `chunk` into `(data, specs)` with per-chunk cap `most`.
  fn pack_repeated_specs(
    chunk: &[u8],
    count: usize,
    most: u64,
  ) -> (Vec<u8>, Vec<super::DecodeChunkSpec>) {
    let mut data = Vec::new();
    let mut specs = Vec::with_capacity(count);
    for _ in 0..count {
      let start = u32::try_from(data.len()).unwrap();
      data.extend_from_slice(chunk);
      let end = u32::try_from(data.len()).unwrap();
      specs.push(super::DecodeChunkSpec {
        start,
        end,
        is_chunk: true,
        most,
      });
    }
    (data, specs)
  }

  /// W12-A2 R2 P2 Blocker #1 (`decode_chunks_slice` cumulative output cap vs per-chunk refusal):
  /// Do: pack 4 highly compressible zstd chunks (each 1024 plain bytes, `spec.most = 2048`) and
  /// call `decode_chunks_slice` with `max_total_bytes = 2500`; also test a single chunk exceeding
  /// its own `spec.most = 512` under `max_total_bytes = 2500`.
  /// Expect: cumulative batch-cap stop produces `DecodedOutcome::Deferred` for chunks 2 and 3
  /// (with `slice.data.len() == 2048 <= 2500`), while a true per-chunk cap breach produces
  /// `DecodedOutcome::Refused(DecodeRefused::PastAdmission(_))`.
  #[test]
  fn decode_chunks_slice_enforces_cumulative_output_cap() {
    let step = StepCopy::unlearned(16_384, 64);
    let plain = vec![b'z'; 1024];
    let mut zstd_chunk = Vec::new();
    revlog_chunk::chunk(&plain, revlog_chunk::Pass::Send, &mut zstd_chunk).unwrap();
    assert!(zstd_chunk.len() < 64);

    let (data, specs) = pack_repeated_specs(&zstd_chunk, 4, 2048);
    let slice = super::decode_chunks_slice(&data, &specs, 2500, step);
    assert_eq!((slice.data.len(), slice.stats.chunks), (2048, 2));
    let kinds: Vec<bool> = slice
      .results
      .iter()
      .map(|r| matches!(r, super::DecodedOutcome::Ready(_)))
      .collect();
    assert_eq!(kinds, vec![true, true, false, false]);
    assert_eq!(
      &slice.results[2..],
      &[
        super::DecodedOutcome::Deferred,
        super::DecodedOutcome::Deferred
      ]
    );

    let (single_data, single_specs) = pack_repeated_specs(&zstd_chunk, 1, 512);
    let refused_slice = super::decode_chunks_slice(&single_data, &single_specs, 2500, step);
    assert!(refused_slice.data.is_empty());
    assert!(matches!(
      refused_slice.results[0],
      super::DecodedOutcome::Refused(revlog_chunk::DecodeRefused::PastAdmission(_))
    ));
  }

  /// Builds a let-go fixture with 4 compressible ~1024-byte changesets so all 4 zstd-compressed
  /// chunks fit into one `ask_chunks(2500)` batch while their cumulative decoded plain bytes
  /// (~4096 B) exceed a single 2500-byte cumulative decode cap.
  fn compressible_four_changeset_fixture() -> StoredWalkFixture {
    let mut mut_store = ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap();
    let mut index = HgIndex::new();
    let mut rows = BTreeMap::new();
    let mut chunks = BTreeMap::new();

    let file_text = b"compressible batch test file\n".to_vec();
    let file_node = node::compute(&NULL_NODE, &NULL_NODE, &file_text).unwrap();
    let file_id = mut_store.put_object(&file_text).unwrap();
    let mut file_chunk = Vec::new();
    revlog_chunk::chunk(&file_text, Pass::Send, &mut file_chunk).unwrap();
    let file_payload = ContentId::of(&file_chunk).0;
    rows.insert(
      (b"a.txt".to_vec(), file_node),
      StoredRevision {
        text: file_id.0,
        base: None,
        place: StoredPlace {
          payload: file_payload,
          offset: 0,
          len: super::to_u64(file_chunk.len()),
          chunk: true,
        },
      },
    );
    chunks.insert(file_payload, file_chunk);

    let mut manifest_text = b"a.txt\0".to_vec();
    crate::pushkey::encode_hex(&file_node, &mut manifest_text);
    manifest_text.push(b'\n');
    let manifest_node = node::compute(&NULL_NODE, &NULL_NODE, &manifest_text).unwrap();
    let manifest_id = mut_store.put_object(&manifest_text).unwrap();
    let mut manifest_chunk = Vec::new();
    revlog_chunk::chunk(&manifest_text, Pass::Send, &mut manifest_chunk).unwrap();
    let manifest_payload = ContentId::of(&manifest_chunk).0;
    rows.insert(
      (crate::push::intake::MANIFEST_PATH.to_vec(), manifest_node),
      StoredRevision {
        text: manifest_id.0,
        base: None,
        place: StoredPlace {
          payload: manifest_payload,
          offset: 0,
          len: super::to_u64(manifest_chunk.len()),
          chunk: true,
        },
      },
    );
    chunks.insert(manifest_payload, manifest_chunk);

    let mut parent = NULL_NODE;
    let mut new_changesets = Vec::new();
    let mut to_let_go = vec![file_id, manifest_id];
    for (idx, fill) in (*b"abcd").into_iter().enumerate() {
      let mut cs_text = Vec::new();
      crate::pushkey::encode_hex(&manifest_node, &mut cs_text);
      cs_text.extend_from_slice(b"\nauthor\n");
      cs_text.extend_from_slice(idx.to_string().as_bytes());
      cs_text.extend_from_slice(b" 0\n");
      if idx == 0 {
        cs_text.extend_from_slice(b"a.txt\n");
      }
      cs_text.push(b'\n');
      let pad = 1024usize.saturating_sub(cs_text.len()).saturating_sub(1);
      cs_text.extend(core::iter::repeat_n(fill, pad));
      cs_text.push(b'\n');
      assert_eq!(cs_text.len(), 1024);

      let cs_node = node::compute(&parent, &NULL_NODE, &cs_text).unwrap();
      let cs_id = mut_store.put_object(&cs_text).unwrap();
      let mut cs_chunk = Vec::new();
      revlog_chunk::chunk(&cs_text, Pass::Send, &mut cs_chunk).unwrap();
      assert!(cs_chunk.len() < 128);
      let cs_payload = ContentId::of(&cs_chunk).0;
      rows.insert(
        (crate::push::intake::CHANGELOG_PATH.to_vec(), cs_node),
        StoredRevision {
          text: cs_id.0,
          base: None,
          place: StoredPlace {
            payload: cs_payload,
            offset: 0,
            len: super::to_u64(cs_chunk.len()),
            chunk: true,
          },
        },
      );
      chunks.insert(cs_payload, cs_chunk);
      new_changesets.push(NewChangeset {
        node: cs_node,
        p1: parent,
        p2: NULL_NODE,
        flags: 0,
        len: super::to_u64(cs_text.len()),
        text: cs_id,
        manifest: manifest_node,
        closed: false,
        branch: b"default",
      });
      to_let_go.push(cs_id);
      parent = cs_node;
    }
    let cs0_node = new_changesets[0].node;
    index
      .append_changesets(&mut mut_store, &new_changesets)
      .unwrap();
    index
      .append_revisions(
        &mut mut_store,
        Log::Manifest,
        &[crate::index::NewRevision {
          node: manifest_node,
          p1: NULL_NODE,
          p2: NULL_NODE,
          link: cs0_node,
          flags: 0,
          len: super::to_u64(manifest_text.len()),
          bytes: manifest_id,
          block: None,
        }],
      )
      .unwrap();
    index
      .append_revisions(
        &mut mut_store,
        Log::File(b"a.txt"),
        &[crate::index::NewRevision {
          node: file_node,
          p1: NULL_NODE,
          p2: NULL_NODE,
          link: cs0_node,
          flags: 0,
          len: super::to_u64(file_text.len()),
          bytes: file_id,
          block: None,
        }],
      )
      .unwrap();
    for id in to_let_go {
      let _ = mut_store.let_go_object_landed(&id, &|_| None);
    }
    StoredWalkFixture {
      store: mut_store,
      index,
      rows,
      chunks,
      tip: parent,
    }
  }

  /// Drives `answer` over `view`/`fx` with per-step `Admission::new(turn_room)` until `stop` holds.
  fn drive_walk_with_turn_room(
    answer: &mut Answering,
    view: &Indexed<'_>,
    fx: &StoredWalkFixture,
    turn_room: u64,
    out: &mut Vec<u8>,
    stop: impl Fn(&Answering) -> bool,
  ) {
    for _ in 0..128 {
      feed_flat_want(answer, fx);
      if stop(answer) {
        return;
      }
      let more = answer
        .step(view, &mut Admission::new(turn_room), out)
        .expect("walk step must succeed under turn room");
      if !more {
        return;
      }
    }
  }

  /// Verifies that a deferred tail inside a `Partial` batch can also be re-taken via a second
  /// `take_decode_batch` once its decoded prefix drains, matching `want_wire` byte-for-byte.
  fn assert_deferred_tail_retakes_via_second_decode_batch(
    fx: &StoredWalkFixture,
    view: &Indexed<'_>,
    asked: &Asked<'_>,
    step: StepCopy,
    want_wire: &[u8],
  ) {
    let mut begin_room = Admission::new(8 * 1024 * 1024);
    let mut answer = Answering::begin(view, asked, &mut begin_room).unwrap();
    let mut got_wire = Vec::new();
    drive_walk_with_turn_room(&mut answer, view, fx, 2500, &mut got_wire, |a| {
      a.walk
        .as_ref()
        .is_some_and(|w| !w.changesets.chunk_batches.is_empty())
    });
    let budget = super::DecodeBudget {
      per_chunk_max_bytes: 2500,
      batch_total_max_bytes: 2500,
    };
    let first = super::decode_chunks_batch(answer.take_decode_batch(budget, step).unwrap());
    assert_eq!(first.stats.chunks, 2);
    assert!(first.stored_data.is_some());
    answer.give_decoded_batch(first);

    // Emit the 2 decoded prefix changesets (1 step with 2500-byte room coalesces both 1024B items).
    assert!(
      answer
        .step(view, &mut Admission::new(2500), &mut got_wire)
        .unwrap()
    );
    let second_pending = answer
      .take_decode_batch(budget, step)
      .expect("deferred tail ready for second take_decode_batch once decoded prefix drained");
    let second = super::decode_chunks_batch(second_pending);
    assert_eq!(second.stats.chunks, 2);
    assert!(second.stored_data.is_none());
    answer.give_decoded_batch(second);

    drive_walk_with_turn_room(&mut answer, view, fx, 2500, &mut got_wire, |_| false);
    assert_bundle2_payload_equal(&got_wire, want_wire);
  }

  /// W12-A2 R2 P2 Blocker #1: Do: load 4 compressible 1024-byte changesets into one
  /// `ask_chunks(2500)` batch, call `take_decode_batch` with `DecodeBudget { per_chunk: 2500,
  /// batch_total: 2500 }` -> `decode_chunks_batch` -> `give_decoded_batch`, then drive
  /// `answer.step` with fresh `Admission::new(2500)` turns to completion (both inline tail decode
  /// and second `take_decode_batch` tail decode).
  /// Expect: worker plain output stays `<= 2500`, deferred tail chunks remain intact as stored
  /// bytes, and the completed bundle2 payload is byte-identical to the inline baseline.
  #[test]
  fn walk_completes_compressible_batch_past_cumulative_decode_cap() {
    let fx = compressible_four_changeset_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let step = StepCopy::unlearned(16_384, 64);
    let mut begin_room = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(&fx.index, &fx.store, state, (step, &mut begin_room)).unwrap();
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&fx.tip, &mut heads_hex);
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &heads_hex,
      ..Default::default()
    };

    let mut baseline = Answering::begin(&view, &asked, &mut begin_room).unwrap();
    let mut want_wire = Vec::new();
    drive_walk_with_turn_room(&mut baseline, &view, &fx, 2500, &mut want_wire, |_| false);

    let mut answer = Answering::begin(&view, &asked, &mut begin_room).unwrap();
    let mut got_wire = Vec::new();
    drive_walk_with_turn_room(&mut answer, &view, &fx, 2500, &mut got_wire, |a| {
      a.walk
        .as_ref()
        .is_some_and(|w| !w.changesets.chunk_batches.is_empty())
    });
    let budget = super::DecodeBudget {
      per_chunk_max_bytes: 2500,
      batch_total_max_bytes: 2500,
    };
    let pending = answer
      .take_decode_batch(budget, step)
      .expect("4-changeset batch ready for take_decode_batch");
    assert_eq!(pending.specs.len(), 4);
    let decoded = super::decode_chunks_batch(pending);
    assert!(decoded.plain_bytes_len() <= 2500);
    assert_eq!(decoded.stats.chunks, 2);
    assert_eq!(decoded.outcome(2), Some(&super::DecodedOutcome::Deferred));
    assert_eq!(decoded.outcome(3), Some(&super::DecodedOutcome::Deferred));
    assert!(decoded.stored_data.is_some());
    answer.give_decoded_batch(decoded);

    drive_walk_with_turn_room(&mut answer, &view, &fx, 2500, &mut got_wire, |_| false);
    assert_bundle2_payload_equal(&got_wire, &want_wire);

    assert_deferred_tail_retakes_via_second_decode_batch(&fx, &view, &asked, step, &want_wire);
  }

  /// Minimal HTTP compressor choosing the first advertised engine for `serve::http::Streamed` tests.
  struct FirstEngineCompressor;

  impl super::super::http::Compressor for FirstEngineCompressor {
    fn choose(
      &mut self,
      _media: super::super::http::Media,
      engines: &[crate::compression::Engine],
      _length: u64,
    ) -> super::super::http::Compression {
      super::super::http::Compression {
        engine: engines
          .first()
          .copied()
          .unwrap_or(crate::compression::Engine::Zlib),
        level: 0,
      }
    }
  }

  /// Feeds one `StoreWants` demand on a `serve::http::Streamed` answer from `(rows, chunks)`.
  fn feed_http_stream_want(
    streamed: &mut super::super::http::Streamed,
    rows: &BTreeMap<Node, StoredRevision>,
    chunks: &BTreeMap<[u8; 32], Vec<u8>>,
  ) {
    use crate::render::StoreWants;
    match streamed.wants().cloned() {
      Some(Want::Rows { logs }) => streamed.give_rows(
        logs
          .iter()
          .map(|(_, nodes)| nodes.iter().map(|n| rows.get(n).copied()).collect())
          .collect(),
      ),
      Some(Want::Chunks { places }) => {
        streamed.give_chunks(places.iter().map(|p| chunks[&p.payload].clone()).collect())
      }
      _ => {}
    }
  }

  /// Drives `streamed` to completion while sampling its initial and post-head byte hints.
  fn drain_http_stream_hints(
    streamed: &mut super::super::http::Streamed,
    view: &Indexed<'_>,
    fx: &SizedFixture,
  ) -> (Vec<u8>, Option<u64>, Option<u64>) {
    let mut http_body = Vec::new();
    let mut first_hint = None;
    let mut post_head_hint = None;
    for _ in 0..512 {
      feed_http_stream_want(streamed, &fx.rows, &fx.chunks);
      let mut room = Admission::new(8 * 1024 * 1024);
      let more = streamed.step(view, &mut room, &mut http_body).unwrap();
      if let Some(hint) = streamed.stream_byte_hint() {
        if first_hint.is_none() {
          first_hint = Some(hint);
        } else if post_head_hint.is_none() {
          post_head_hint = Some(hint);
        }
      }
      if !more {
        break;
      }
    }
    (http_body, first_hint, post_head_hint)
  }

  /// Renders a `stream2` clone through real `serve::http::Streamed` over HTTP 0.2 (`\x04none`) and
  /// verifies `Streamed::stream_byte_hint()` includes the exact 5-byte V2 engine header both
  /// before and after `head` is drained, covering the full HTTP response body.
  fn assert_http_streamed_byte_hint(view: &Indexed<'_>, fx: &SizedFixture, bundle2_hint: u64) {
    let mut room = Admission::new(8 * 1024 * 1024);
    let query = b"cmd=getbundle&bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&stream=1";
    let headers: [(&[u8], &[u8]); 2] = [
      (b"X-HgProto-1", b"0.1 0.2 comp=zstd,zlib,none,bzip2"),
      (b"Accept", b"application/mercurial-0.2"),
    ];
    let request = crate::http::Request {
      query,
      headers: &headers,
      body: &[],
    };
    let mut compressor = FirstEngineCompressor;
    let super::super::http::Begun::Streamed(mut streamed) =
      super::super::http::begin(view, &request, 1024, &mut compressor, &mut room)
    else {
      panic!("expected Begun::Streamed for HTTP stream2 getbundle");
    };
    assert_eq!(streamed.media_type(), crate::http::MEDIA_TYPE_V2);
    assert_eq!(streamed.engine(), crate::compression::Engine::Uncompressed);

    let (http_body, first_hint, post_head_hint) = drain_http_stream_hints(&mut streamed, view, fx);
    assert_eq!(&http_body[..5], b"\x04none");
    let http_hint = first_hint.expect("HTTP Streamed::stream_byte_hint available once counted");
    assert_eq!(
      post_head_hint.unwrap_or(http_hint),
      http_hint,
      "HTTP V2 header length must stay stable after first step drains head"
    );
    assert_eq!(
      http_hint,
      bundle2_hint.saturating_add(5),
      "HTTP Streamed::stream_byte_hint must add exact 5-byte `\\x04none` header on top of Answering hint"
    );
    let body_len = super::to_u64(http_body.len());
    assert!(
      http_hint >= body_len,
      "HTTP Streamed::stream_byte_hint ({http_hint}) must cover full rendered HTTP body ({body_len})"
    );
  }

  /// W12-A2 R2 P3 #2 (`stream_byte_hint` framing allowance across `Answering` and `http::Streamed`):
  /// Do: render a complete `stream2` clone from `sized_fixture()` through both `Answering` and
  /// real `serve::http::Streamed` (HTTP 0.2 `\x04none`).
  /// Expect: `Answering::stream_byte_hint()` covers the bundle2 wire body using derived
  /// `StepCopy::bytes` chunk granularity without HTTP-layer bytes or `END` double-counting, and
  /// `http::Streamed::stream_byte_hint()` adds the exact 5-byte `\x04none` header and covers the
  /// full rendered HTTP body.
  #[test]
  fn stream_byte_hint_includes_framing_allowance_covering_wire_payload() {
    let fx = sized_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let room = || Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(
      &fx.index,
      &fx.store,
      state,
      (StepCopy::unlearned(16_384, 64), &mut room()),
    )
    .unwrap();
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
      cg: Some(b"0"),
      stream: Some(b"1"),
      ..Default::default()
    };
    let mut answer = Answering::begin(&view, &asked, &mut room()).unwrap();
    let mut wire = Vec::new();
    let mut hint = None;
    for _ in 0..512 {
      feed_want(&mut answer, &fx.rows, &fx.chunks);
      let more = answer.step(&view, &mut room(), &mut wire).unwrap();
      if hint.is_none() {
        hint = answer.stream_byte_hint();
      }
      if !more {
        break;
      }
    }
    let hint = hint.expect("stream_byte_hint available once counted");
    let wire_len = super::to_u64(wire.len());
    assert!(
      hint >= wire_len,
      "Answering::stream_byte_hint ({hint}) must cover full bundle2 wire payload ({wire_len})"
    );
    assert_http_streamed_byte_hint(&view, &fx, hint);
  }

  /// R1 V2 Blocker #6 (`Walk::ask_file_rows` `raw_room` + `Walk::file` `ask_chunks_capped`):
  /// Do: build a let-go repository with 4 raw-stored (`place.chunk == false`) revisions of one
  /// file (500 bytes each) and drive `Answering` with a large admission room (`1 MiB`) but a small
  /// `text_bytes_a_step()` (`700` bytes).
  /// Expect: BOTH the `Want::Chunks` issued right after `Given::Rows` for files,
  /// `peek_next_chunks` while the front file chunk is ready, AND the subsequent `Want::Chunks`
  /// issued by `Walk::file` cap each raw file batch to `<= text_bytes_a_step()` (`1` revision =
  /// `500` bytes, never all `4` revisions = `2000` bytes).
  struct RawFileFixture {
    index: HgIndex,
    store: ContentStore,
    head: Node,
    rows: std::collections::BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: std::collections::BTreeMap<([u8; 32], u64, u64), Vec<u8>>,
    file_places: Vec<StoredPlace>,
  }

  fn build_raw_file_fixture() -> RawFileFixture {
    use crate::index::NewRevision;

    let mut store = ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap();
    let mut index = HgIndex::new();
    let mut rows = std::collections::BTreeMap::new();
    let mut chunks = std::collections::BTreeMap::new();
    let mut cs_prev = NULL_NODE;
    let mut mf_prev = NULL_NODE;
    let mut file_prev = NULL_NODE;
    let mut file_places = Vec::new();
    for rev in 0..4_u32 {
      let file_text = vec![b'a' + u8::try_from(rev).unwrap(); 500];
      let file_node = crate::node::compute(&file_prev, &NULL_NODE, &file_text).unwrap();
      let file_id = *blake3::hash(&file_text).as_bytes();
      let file_content = store.put(&file_text).unwrap();
      let file_place = StoredPlace {
        payload: file_id,
        offset: 0,
        len: u64::try_from(file_text.len()).unwrap(),
        chunk: false,
      };
      file_places.push(file_place);
      chunks.insert((file_id, 0, file_place.len), file_text.clone());
      rows.insert(
        (b"raw.txt".to_vec(), file_node),
        StoredRevision {
          text: file_id,
          base: None,
          place: file_place,
        },
      );

      let mut hex = Vec::new();
      crate::pushkey::encode_hex(&file_node, &mut hex);
      let mut mf_text = b"raw.txt\0".to_vec();
      mf_text.extend_from_slice(&hex);
      mf_text.push(b'\n');
      let mf_node = crate::node::compute(&mf_prev, &NULL_NODE, &mf_text).unwrap();
      let mf_content = store.put(&mf_text).unwrap();

      let mut mf_hex = Vec::new();
      crate::pushkey::encode_hex(&mf_node, &mut mf_hex);
      let mut cs_text = mf_hex;
      cs_text.extend_from_slice(format!("\nauthor\n{rev} 0\nraw.txt\n\nmsg {rev}").as_bytes());
      let cs_node = crate::node::compute(&cs_prev, &NULL_NODE, &cs_text).unwrap();
      let cs_content = store.put(&cs_text).unwrap();

      index
        .append_changesets(
          &mut store,
          &[NewChangeset {
            node: cs_node,
            p1: cs_prev,
            p2: NULL_NODE,
            flags: 0,
            len: u64::try_from(cs_text.len()).unwrap(),
            text: cs_content,
            manifest: mf_node,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      index
        .append_revisions(
          &mut store,
          Log::Manifest,
          &[NewRevision {
            node: mf_node,
            p1: mf_prev,
            p2: NULL_NODE,
            link: cs_node,
            flags: 0,
            len: u64::try_from(mf_text.len()).unwrap(),
            bytes: mf_content,
            block: None,
          }],
        )
        .unwrap();
      index
        .append_revisions(
          &mut store,
          Log::File(b"raw.txt"),
          &[NewRevision {
            node: file_node,
            p1: file_prev,
            p2: NULL_NODE,
            link: cs_node,
            flags: 0,
            len: u64::try_from(file_text.len()).unwrap(),
            bytes: file_content,
            block: None,
          }],
        )
        .unwrap();
      // Drop file text so `Walk` must fetch raw stored slices via `Want::Rows` + `Want::Chunks`.
      let _ = store.let_go_object_landed(&file_content, &|_| None);
      cs_prev = cs_node;
      mf_prev = mf_node;
      file_prev = file_node;
    }
    RawFileFixture {
      index,
      store,
      head: cs_prev,
      rows,
      chunks,
      file_places,
    }
  }

  fn feed_raw_file_want(
    answer: &mut Answering,
    fixture: &RawFileFixture,
    saw_batches: &mut u32,
    saw_peek: &mut u32,
  ) {
    let Some(want) = answer.wants().cloned() else {
      return;
    };
    match want {
      crate::render::Want::Rows { logs } => {
        let given: Vec<Vec<Option<StoredRevision>>> = logs
          .iter()
          .map(|(path, nodes)| {
            nodes
              .iter()
              .map(|node| fixture.rows.get(&(path.clone(), *node)).copied())
              .collect()
          })
          .collect();
        answer.give(Given::Rows(given));
      }
      crate::render::Want::Chunks { places } => {
        let raw_bytes: u64 = places.iter().filter(|p| !p.chunk).map(|p| p.len).sum();
        assert!(
          raw_bytes <= 700,
          "raw file Want::Chunks batch ({raw_bytes} B across {} places) exceeded text_bytes_a_step (700 B)",
          places.len()
        );
        if places.iter().any(|p| fixture.file_places.contains(p)) {
          *saw_batches += 1;
        }
        let fetched: Vec<Vec<u8>> = places
          .iter()
          .map(|p| {
            fixture
              .chunks
              .get(&(p.payload, p.offset, p.len))
              .unwrap()
              .clone()
          })
          .collect();
        answer.give(Given::Chunks(fetched));
        if let Some(peeked) = answer.peek_next_chunks(1 << 20) {
          let peek_raw: u64 = peeked.iter().filter(|p| !p.chunk).map(|p| p.len).sum();
          assert!(
            peek_raw <= 700,
            "raw file peek_next_chunks ({peek_raw} B across {} places) exceeded text_bytes_a_step (700 B)",
            peeked.len()
          );
          if peeked.iter().any(|p| fixture.file_places.contains(p)) {
            *saw_peek += 1;
          }
        }
      }
      crate::render::Want::Texts { .. } => panic!("unexpected Want::Texts"),
    }
  }

  #[test]
  fn r1_blocker6_raw_file_batches_and_peek_respect_text_bytes_a_step() {
    use super::Store as _;

    let fixture = build_raw_file_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut begin_room = Admission::new(1 << 20);
    let view = Indexed::new(
      &fixture.index,
      &fixture.store,
      state,
      (StepCopy::unlearned(700, 64), &mut begin_room),
    )
    .unwrap();
    assert_eq!(view.text_bytes_a_step(), 700);
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&fixture.head, &mut heads_hex);
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &heads_hex,
      ..Default::default()
    };
    let mut answer = Answering::begin(&view, &asked, &mut begin_room).unwrap();
    let mut wire = Vec::new();
    let mut saw_file_chunk_batches = 0_u32;
    let mut saw_file_peek = 0_u32;
    for _ in 0..128 {
      feed_raw_file_want(
        &mut answer,
        &fixture,
        &mut saw_file_chunk_batches,
        &mut saw_file_peek,
      );
      let mut turn_room = Admission::new(1 << 20);
      if !answer.step(&view, &mut turn_room, &mut wire).unwrap() {
        break;
      }
    }
    assert!(
      saw_file_chunk_batches >= 4,
      "expected >= 4 capped raw file chunk batches, got {saw_file_chunk_batches}"
    );
    assert!(
      saw_file_peek >= 3,
      "expected >= 3 capped raw file peek_next_chunks batches, got {saw_file_peek}"
    );
  }

  /// R1 Blocker #9 (`sized_entries_from_number` + `advance_sized_locator_scan` key revision
  /// validation).
  /// Do: construct `b'S'` tables (a) missing rev `0` (holding only rev `1`) and (b) with interior
  /// gap `[0, 2]` (missing rev `1`), then call `resolve_log_locators` for `[0]` and `[0, 1]`.
  /// Expect: both return `None` cleanly instead of misattributing a later revision's locator.
  #[test]
  fn r1_b9_sized_locator_scan_rejects_missing_rev_zero_and_interior_gap() {
    use crate::index::{BeginSizedLog, ChunkSpan, SizedLocator, ToSize};

    let build_gapped_index = |present_revs: &[u32]| -> (HgIndex, ContentStore, u32) {
      let mut store = ContentStore::new(4 * 1024 * 1024, 16 * 1024).unwrap();
      let mut index = HgIndex::new();
      let mut prev = NULL_NODE;
      for rev in 0..3_u32 {
        let text =
          format!("0000000000000000000000000000000000000000\nauthor\n{rev} 0\n\nmsg {rev}")
            .into_bytes();
        let node = crate::node::compute(&prev, &NULL_NODE, &text).unwrap();
        let cid = store.put(&text).unwrap();
        index
          .append_changesets(
            &mut store,
            &[NewChangeset {
              node,
              p1: prev,
              p2: NULL_NODE,
              flags: 0,
              len: u64::try_from(text.len()).unwrap(),
              text: cid,
              manifest: NULL_NODE,
              closed: false,
              branch: b"default",
            }],
          )
          .unwrap();
        prev = node;
      }
      let mut kept = index.kept_snapshot();
      let BeginSizedLog::Fresh(planned) = index
        .begin_sized_log(
          &store,
          &mut kept,
          Log::Changelog,
          ToSize {
            from: 0,
            lengths: &[64, 64, 64],
            streamable: true,
          },
        )
        .unwrap()
      else {
        panic!("expected Fresh");
      };
      let log_number = planned.number;
      let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
      let (p_key, p_body) = HgIndex::payload_row_bytes(0, [0x42_u8; 32]);
      encoded.push((p_key.to_vec(), p_body.to_vec()));
      encoded.push((
        planned.number_key.unwrap(),
        log_number.to_be_bytes().to_vec(),
      ));
      for &rev in present_revs {
        let (s_key, s_body, s_len) = HgIndex::sized_row_bytes_with_locator(
          log_number,
          rev,
          ChunkSpan {
            offset: u64::from(rev) * 64,
            len: 64,
          },
          SizedLocator {
            payload_idx: 0,
            place_offset: u64::from(rev) * 64,
            place_len: 64,
            base_rev: crate::index::NONE,
            chunk: true,
          },
        );
        encoded.push((s_key.to_vec(), s_body[..s_len].to_vec()));
      }
      encoded.sort_by(|a, b| a.0.cmp(&b.0));
      let rows: Vec<slates_vcs::NewRow<'_>> = encoded
        .iter()
        .map(|(k, v)| slates_vcs::NewRow {
          key: k,
          contents: &[],
          payload: v,
        })
        .collect();
      index
        .insert_sized_tail_batch(&mut store, &rows, kept, true)
        .unwrap();
      (index, store, log_number)
    };

    let (idx_no_zero, store_no_zero, log_no_zero) = build_gapped_index(&[1, 2]);
    let mut cache = BTreeMap::new();
    assert_eq!(
      super::resolve_log_locators(
        (&idx_no_zero, &store_no_zero),
        &mut cache,
        log_no_zero,
        &[0]
      ),
      None,
      "missing rev 0 must return None instead of misattributing rev 1 as rev 0"
    );

    let (idx_gap, store_gap, log_gap) = build_gapped_index(&[0, 2]);
    let mut cache_gap = BTreeMap::new();
    assert_eq!(
      super::resolve_log_locators((&idx_gap, &store_gap), &mut cache_gap, log_gap, &[0, 1]),
      None,
      "interior gap [0, 2] must return None for [0, 1] instead of misattributing rev 2 as rev 1"
    );
  }

  /// R1 Blocker #4 (part A: `ChunkBatchPayload::Partial` zero-progress exhaustion).
  /// Do: extract a 4-changeset decode batch, return a `DecodedChunkBatch` whose outcomes are all
  /// `Deferred` (zero `Ready` progress), and call `take_decode_batch` again.
  /// Expect: `take_decode_batch` returns `None` immediately (zero O(N^2) re-dispatch) while inline
  /// stepping still finishes byte-exact against the serial baseline.
  #[test]
  fn r1_b4_partial_zero_progress_batch_stops_reextraction() {
    let fx = compressible_four_changeset_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let step = StepCopy::unlearned(16_384, 64);
    let mut begin_room = Admission::new(8 * 1024 * 1024);
    let view = Indexed::new(&fx.index, &fx.store, state, (step, &mut begin_room)).unwrap();
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&fx.tip, &mut heads_hex);
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &heads_hex,
      ..Default::default()
    };

    let mut baseline = Answering::begin(&view, &asked, &mut begin_room).unwrap();
    let mut want_wire = Vec::new();
    drive_walk_with_turn_room(&mut baseline, &view, &fx, 8 << 20, &mut want_wire, |_| {
      false
    });

    let mut answer = Answering::begin(&view, &asked, &mut begin_room).unwrap();
    let mut got_wire = Vec::new();
    drive_walk_with_turn_room(&mut answer, &view, &fx, 8 << 20, &mut got_wire, |a| {
      a.walk
        .as_ref()
        .is_some_and(|w| !w.changesets.chunk_batches.is_empty())
    });
    let budget = super::DecodeBudget {
      per_chunk_max_bytes: 2500,
      batch_total_max_bytes: 2500,
    };
    let pending = answer
      .take_decode_batch(budget, step)
      .expect("initial batch ready");
    let zero_progress = super::DecodedChunkBatch::from_parts(
      pending.tag(),
      Vec::new(),
      vec![super::DecodedOutcome::Deferred; pending.specs.len()],
      super::DecodedBatchStats::default(),
      Some(pending.data),
    );
    answer.give_decoded_batch(zero_progress);
    assert!(
      answer.take_decode_batch(budget, step).is_none(),
      "zero-progress Partial batch must be marked exhausted and fall to inline decode"
    );
    drive_walk_with_turn_room(&mut answer, &view, &fx, 8 << 20, &mut got_wire, |_| false);
    assert_bundle2_payload_equal(&got_wire, &want_wire);
  }

  /// R1 Blocker #3(d) (unpaced changelog `b'S'` over-scan).
  /// Do: build a 40-changeset `b'S'`-locator-backed index on a small-window store (`rows_a_step()
  /// <= 10`) with `chunk_batch_cap = Some(256)` and a 16 MiB turn room; step until
  /// `ask_changelog_rows` runs.
  /// Expect: `changelog_scan.len() <= view.rows_a_step()` instead of scanning all 40+ rows up to
  /// `room / 4 / size_of::<Ahead>()`.
  #[test]
  fn r1_b3d_changelog_locator_scan_bounded_by_rows_a_step_and_target_bytes() {
    use super::Store as _;
    use crate::index::{BeginSizedLog, ChunkSpan, SizedLocator, ToSize};
    use crate::revlog_chunk::Pass;

    // Window = 1024 B -> `rows_a_step() = 1024 / size_of::<StoredRevision>() <= 12`.
    let mut store = ContentStore::new(8 * 1024 * 1024, 1024).unwrap();
    let mut index = HgIndex::new();
    let mut prev = NULL_NODE;
    let mut chunk_lens = Vec::new();
    let mut lens_only = Vec::new();
    let mut payload_bytes = Vec::new();
    let payload_id = [0x77_u8; 32];
    for rev in 0..40_u32 {
      let text = format!(
        "0000000000000000000000000000000000000000\nauthor\n{rev} 0\n\ncommit payload {rev} {}",
        "x".repeat(120)
      )
      .into_bytes();
      let node = crate::node::compute(&prev, &NULL_NODE, &text).unwrap();
      let cid = store.put_object(&text).unwrap();
      let mut stored_chunk = Vec::new();
      let len = revlog_chunk::chunk(&text, Pass::Send, &mut stored_chunk).unwrap();
      let offset = u64::try_from(payload_bytes.len()).unwrap();
      payload_bytes.extend_from_slice(&stored_chunk);
      let len_u32 = u32::try_from(len).unwrap();
      chunk_lens.push((offset, len_u32));
      lens_only.push(len_u32);
      index
        .append_changesets(
          &mut store,
          &[NewChangeset {
            node,
            p1: prev,
            p2: NULL_NODE,
            flags: 0,
            len: u64::try_from(text.len()).unwrap(),
            text: cid,
            manifest: NULL_NODE,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      let _ = store.let_go_object_landed(&cid, &|_| None);
      prev = node;
    }
    let mut kept = index.kept_snapshot();
    let BeginSizedLog::Fresh(planned) = index
      .begin_sized_log(
        &store,
        &mut kept,
        Log::Changelog,
        ToSize {
          from: 0,
          lengths: &lens_only,
          streamable: true,
        },
      )
      .unwrap()
    else {
      panic!("expected Fresh");
    };
    let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let (p_key, p_body) = HgIndex::payload_row_bytes(0, payload_id);
    encoded.push((p_key.to_vec(), p_body.to_vec()));
    encoded.push((
      planned.number_key.unwrap(),
      planned.number.to_be_bytes().to_vec(),
    ));
    let mut span_off = 0_u64;
    for (rev, &(offset, len)) in chunk_lens.iter().enumerate() {
      let (s_key, s_body, s_len) = HgIndex::sized_row_bytes_with_locator(
        planned.number,
        u32::try_from(rev).unwrap(),
        ChunkSpan {
          offset: span_off,
          len,
        },
        SizedLocator {
          payload_idx: 0,
          place_offset: offset,
          place_len: len,
          base_rev: crate::index::NONE,
          chunk: true,
        },
      );
      span_off = span_off.saturating_add(u64::from(len));
      encoded.push((s_key.to_vec(), s_body[..s_len].to_vec()));
    }
    encoded.sort_by(|a, b| a.0.cmp(&b.0));
    let rows: Vec<slates_vcs::NewRow<'_>> = encoded
      .iter()
      .map(|(k, v)| slates_vcs::NewRow {
        key: k,
        contents: &[],
        payload: v,
      })
      .collect();
    index
      .insert_sized_tail_batch(&mut store, &rows, kept, true)
      .unwrap();

    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut begin_room = Admission::new(16 << 20);
    let view = Indexed::new(
      &index,
      &store,
      state,
      (StepCopy::unlearned(64 * 1024, 64), &mut begin_room),
    )
    .unwrap();
    let rows_step = usize::try_from(view.rows_a_step()).unwrap();
    assert!(
      rows_step < 20,
      "test expects small rows_a_step, got {rows_step}"
    );
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&prev, &mut heads_hex);
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &heads_hex,
      ..Default::default()
    };
    let mut answer = Answering::begin(&view, &asked, &mut begin_room).unwrap();
    answer.set_stream_pacing(None, Some(256));
    let mut out = Vec::new();
    let mut turn_room = Admission::new(16 << 20);
    for _ in 0..32 {
      let more = answer.step(&view, &mut turn_room, &mut out).unwrap();
      if answer.wants().is_some() || !more {
        break;
      }
    }
    assert!(
      answer.wants().is_some(),
      "non-vacuity: let-go changelog must trigger ask_changelog_rows"
    );
    let scanned = answer.walk.as_ref().map_or(0, |w| w.changelog_scan.len());
    assert!(
      scanned <= rows_step,
      "ask_changelog_rows must bound changelog_scan by rows_a_step ({rows_step}), saw {scanned}"
    );
  }

  fn drive_b10_walk(
    view: &Indexed<'_>,
    outgoing: &crate::serve::pull::Outgoing,
    rows: &BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: &BTreeMap<(crate::index::PayloadId, u64), Vec<u8>>,
    texts: &BTreeMap<[u8; 32], Vec<u8>>,
    tighten_at_files: bool,
  ) -> (Vec<u8>, u64, u64, u64) {
    let mut begin_room = Admission::new(8 << 20);
    let mut walk = super::Walk::begin(
      view,
      outgoing,
      crate::changegroup::Version::V02,
      &mut begin_room,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut tightened = false;
    let mut texts_asked = 0_u64;
    for _ in 0..256 {
      if tighten_at_files && !tightened && matches!(walk.at, Some(super::At::Files { .. })) {
        walk.table_budget = Some(Admission::new(
          super::BoundedSent::<Node>::fifo_entry_bytes(),
        ));
        tightened = true;
      }
      if let Some(want) = walk.wants().cloned() {
        match want {
          crate::render::Want::Rows { logs } => {
            let found = logs
              .iter()
              .map(|(p, nodes)| {
                nodes
                  .iter()
                  .map(|n| rows.get(&(p.clone(), *n)).copied())
                  .collect()
              })
              .collect();
            walk.give(Given::Rows(found));
          }
          crate::render::Want::Chunks { places } => {
            let got = places
              .iter()
              .map(|p| chunks.get(&(p.payload, p.offset)).unwrap().clone())
              .collect();
            walk.give(Given::Chunks(got));
          }
          crate::render::Want::Texts {
            texts: asked_ids, ..
          } => {
            texts_asked = texts_asked.saturating_add(1);
            let got = asked_ids
              .iter()
              .map(|id| texts.get(id).expect("real BLAKE3 text id").clone())
              .collect();
            walk.give(Given::Texts(got));
          }
        }
      }
      let mut turn_room = Admission::new(1 << 20);
      if !walk.step(view, &mut turn_room, &mut out).unwrap() {
        break;
      }
    }
    assert!(
      !tighten_at_files || tightened,
      "non-vacuity: must enter At::Files"
    );
    (out, walk.whole_sent(), walk.stored_sent(), texts_asked)
  }

  fn verify_b10_file_revs(want_wire: &[u8], got_wire: &[u8], f_texts: &[Vec<u8>]) {
    let want_cg = crate::changegroup::Changegroup::decode(
      want_wire,
      crate::changegroup::Version::V02,
      &mut Admission::new(8 << 20),
    )
    .expect("baseline cg decodes");
    let got_cg = crate::changegroup::Changegroup::decode(
      got_wire,
      crate::changegroup::Version::V02,
      &mut Admission::new(8 << 20),
    )
    .expect("fallback cg decodes");
    assert_eq!(got_cg.files.len(), want_cg.files.len());
    let file_revs = got_cg.group(&got_cg.files[0].revisions);
    assert_eq!(file_revs.len(), 5);
    let mut rebuilt = BTreeMap::new();
    for (idx, rev) in file_revs.iter().enumerate() {
      let base = if rev.base == NULL_NODE {
        Vec::new()
      } else {
        rebuilt.get(&rev.base).cloned().expect("base already sent")
      };
      let applied = crate::delta::apply(&base, rev.data, &mut Admission::new(1 << 20)).unwrap();
      assert_eq!(applied, f_texts[idx], "file rev {idx} content mismatch");
      rebuilt.insert(rev.node, applied);
    }
  }

  /// R1 Blocker #10 (`Walk::emit_file_ahead` + `give_file_fallback_row` key-space poisoning).
  /// Do: build a 5-revision file delta chain on `f.txt` with `b'S'` locators (`file_locator_mode`):
  /// `rev0` snapshot, `rev1 -> rev0`, `rev2 -> rev0`, `rev3 -> rev2`, `rev4 -> rev3`; set a tiny
  /// `table_budget` so `files.sent` evicts `rev0` before `rev2`.
  /// Expect: `rev2` falls back once (`files_whole_sent == 1`, ZERO cascade on `rev3`/`rev4`), and
  /// the resulting bundle2 changegroup equals the un-evicted baseline byte for byte.
  #[test]
  fn r1_b10_file_locator_fallback_has_zero_cascade_and_byte_exact_output() {
    use crate::index::{BeginSizedLog, ChunkSpan, NewRevision, SizedLocator, ToSize};
    use crate::revlog_chunk::Pass;

    let mut store = ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap();
    let mut index = HgIndex::new();
    let mut rows: BTreeMap<(Vec<u8>, Node), StoredRevision> = BTreeMap::new();
    let mut chunks: BTreeMap<(crate::index::PayloadId, u64), Vec<u8>> = BTreeMap::new();
    let mut texts: BTreeMap<[u8; 32], Vec<u8>> = BTreeMap::new();
    let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut next_payload_idx = 0_u32;

    let mut add_chunk = |plain_or_delta: &[u8],
                         base_rev: u32,
                         base_key: Option<[u8; 32]>,
                         full_text: &[u8]|
     -> (StoredRevision, SizedLocator, u32) {
      let mut stored_chunk = Vec::new();
      let len = revlog_chunk::chunk(plain_or_delta, Pass::Send, &mut stored_chunk).unwrap();
      let payload = ContentId::of(&stored_chunk).0;
      let pidx = next_payload_idx;
      next_payload_idx = next_payload_idx.saturating_add(1);
      let (pk, pb) = HgIndex::payload_row_bytes(pidx, payload);
      encoded.push((pk.to_vec(), pb.to_vec()));
      chunks.insert((payload, 0), stored_chunk);
      let text_id = *blake3::hash(full_text).as_bytes();
      texts.insert(text_id, full_text.to_vec());
      let place = StoredPlace {
        payload,
        offset: 0,
        len,
        chunk: true,
      };
      let len_u32 = u32::try_from(len).unwrap();
      (
        StoredRevision {
          text: text_id,
          base: base_key,
          place,
        },
        SizedLocator {
          payload_idx: pidx,
          place_offset: 0,
          place_len: len_u32,
          base_rev,
          chunk: true,
        },
        len_u32,
      )
    };

    let f_texts: Vec<Vec<u8>> = (0..5_usize)
      .map(|i| format!("line 0\nline 1\nversion {i} payload body\n").into_bytes())
      .collect();
    // Delta bases: rev0=NONE, rev1->0, rev2->0 (evicted!), rev3->2, rev4->3.
    let f_bases: [Option<usize>; 5] = [None, Some(0), Some(0), Some(2), Some(3)];
    let mut f_keys: Vec<[u8; 32]> = Vec::new();
    let mut cs_prev = NULL_NODE;
    let mut mf_prev = NULL_NODE;
    let mut f_prev = NULL_NODE;
    let mut cs_locs = Vec::new();
    let mut mf_locs = Vec::new();
    let mut f_locs = Vec::new();
    let mut to_let_go = Vec::new();

    for rev in 0..5_usize {
      let ft = &f_texts[rev];
      let f_node = crate::node::compute(&f_prev, &NULL_NODE, ft).unwrap();
      let (raw_or_delta, base_rev, base_key) = match f_bases[rev] {
        None => (ft.clone(), crate::index::NONE, None),
        Some(b) => {
          let mut d = Vec::new();
          crate::delta::encode_lines(&f_texts[b], ft, &mut d).unwrap();
          (d, u32::try_from(b).unwrap(), Some(f_keys[b]))
        }
      };
      let (f_sr, f_loc, f_len) = add_chunk(&raw_or_delta, base_rev, base_key, ft);
      f_keys.push(f_sr.text);
      rows.insert((b"f.txt".to_vec(), f_node), f_sr);
      f_locs.push((f_loc, f_len));

      let mut f_hex = Vec::new();
      crate::pushkey::encode_hex(&f_node, &mut f_hex);
      let mut m_text = b"f.txt\0".to_vec();
      m_text.extend_from_slice(&f_hex);
      m_text.push(b'\n');
      let m_node = crate::node::compute(&mf_prev, &NULL_NODE, &m_text).unwrap();
      let (m_sr, m_loc, m_len) = add_chunk(&m_text, crate::index::NONE, None, &m_text);
      rows.insert((crate::push::intake::MANIFEST_PATH.to_vec(), m_node), m_sr);
      mf_locs.push((m_loc, m_len));

      let mut m_hex = Vec::new();
      crate::pushkey::encode_hex(&m_node, &mut m_hex);
      let mut c_text = m_hex;
      c_text.extend_from_slice(format!("\nauthor\n{rev} 0\nf.txt\n\nmsg {rev}").as_bytes());
      let c_node = crate::node::compute(&cs_prev, &NULL_NODE, &c_text).unwrap();
      let (c_sr, c_loc, c_len) = add_chunk(&c_text, crate::index::NONE, None, &c_text);
      rows.insert((crate::push::intake::CHANGELOG_PATH.to_vec(), c_node), c_sr);
      cs_locs.push((c_loc, c_len));

      let c_cid = store.put_object(&c_text).unwrap();
      let m_cid = store.put_object(&m_text).unwrap();
      let f_cid = store.put_object(ft).unwrap();
      index
        .append_changesets(
          &mut store,
          &[NewChangeset {
            node: c_node,
            p1: cs_prev,
            p2: NULL_NODE,
            flags: 0,
            len: u64::try_from(c_text.len()).unwrap(),
            text: c_cid,
            manifest: m_node,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      index
        .append_revisions(
          &mut store,
          Log::Manifest,
          &[NewRevision {
            node: m_node,
            p1: mf_prev,
            p2: NULL_NODE,
            link: c_node,
            flags: 0,
            len: u64::try_from(m_text.len()).unwrap(),
            bytes: m_cid,
            block: None,
          }],
        )
        .unwrap();
      index
        .append_revisions(
          &mut store,
          Log::File(b"f.txt"),
          &[NewRevision {
            node: f_node,
            p1: f_prev,
            p2: NULL_NODE,
            link: c_node,
            flags: 0,
            len: u64::try_from(ft.len()).unwrap(),
            bytes: f_cid,
            block: None,
          }],
        )
        .unwrap();
      to_let_go.push(c_cid);
      to_let_go.push(m_cid);
      to_let_go.push(f_cid);
      cs_prev = c_node;
      mf_prev = m_node;
      f_prev = f_node;
    }
    for cid in to_let_go {
      let _ = store.let_go_object_landed(&cid, &|_| None);
    }

    let mut kept = index.kept_snapshot();
    for (log, locs) in [
      (Log::Changelog, &cs_locs),
      (Log::Manifest, &mf_locs),
      (Log::File(b"f.txt"), &f_locs),
    ] {
      let lens: Vec<u32> = locs.iter().map(|&(_, l)| l).collect();
      let BeginSizedLog::Fresh(planned) = index
        .begin_sized_log(
          &store,
          &mut kept,
          log,
          ToSize {
            from: 0,
            lengths: &lens,
            streamable: true,
          },
        )
        .unwrap()
      else {
        panic!("expected Fresh");
      };
      encoded.push((
        planned.number_key.unwrap(),
        planned.number.to_be_bytes().to_vec(),
      ));
      let mut off = 0_u64;
      for (rev, &(loc, len)) in locs.iter().enumerate() {
        let (sk, sb, sl) = HgIndex::sized_row_bytes_with_locator(
          planned.number,
          u32::try_from(rev).unwrap(),
          ChunkSpan { offset: off, len },
          loc,
        );
        off = off.saturating_add(u64::from(len));
        encoded.push((sk.to_vec(), sb[..sl].to_vec()));
      }
    }
    encoded.sort_by(|a, b| a.0.cmp(&b.0));
    let new_rows: Vec<slates_vcs::NewRow<'_>> = encoded
      .iter()
      .map(|(k, v)| slates_vcs::NewRow {
        key: k,
        contents: &[],
        payload: v,
      })
      .collect();
    index
      .insert_sized_tail_batch(&mut store, &new_rows, kept, true)
      .unwrap();

    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut view_room = Admission::new(8 << 20);
    let view = Indexed::new(
      &index,
      &store,
      state,
      (StepCopy::unlearned(64 * 1024, 64), &mut view_room),
    )
    .unwrap();
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&cs_prev, &mut heads_hex);
    let mut out_room = Admission::new(8 << 20);
    let outgoing = crate::serve::pull::outgoing(&view, &heads_hex, &[], &mut out_room).unwrap();

    let (want_wire, wide_whole, wide_stored, wide_texts) =
      drive_b10_walk(&view, &outgoing, &rows, &chunks, &texts, false);
    assert_eq!((wide_whole, wide_stored, wide_texts), (0, 5, 0));

    let (got_wire, whole_sent, stored_sent, narrow_texts) =
      drive_b10_walk(&view, &outgoing, &rows, &chunks, &texts, true);
    assert_eq!(
      (whole_sent, stored_sent, narrow_texts),
      (1, 4, 1),
      "only rev2 (missing rev0) may fall back whole; rev3 and rev4 must stay in locator key space"
    );
    verify_b10_file_revs(&want_wire, &got_wire, &f_texts);
  }

  type B10MultiFixture = (
    HgIndex,
    ContentStore,
    Node,
    BTreeMap<(Vec<u8>, Node), StoredRevision>,
    BTreeMap<(crate::index::PayloadId, u64), Vec<u8>>,
    BTreeMap<[u8; 32], Vec<u8>>,
    Vec<u8>,
  );

  fn attach_sized_locators_to_index(
    index: &mut HgIndex,
    store: &mut ContentStore,
    encoded: &mut Vec<(Vec<u8>, Vec<u8>)>,
    logs: &[(Log<'_>, &[(crate::index::SizedLocator, u32)])],
  ) {
    use crate::index::{BeginSizedLog, ChunkSpan, ToSize};

    let mut kept = index.kept_snapshot();
    for &(log, locs) in logs {
      let lens: Vec<u32> = locs.iter().map(|&(_, l)| l).collect();
      let BeginSizedLog::Fresh(planned) = index
        .begin_sized_log(
          store,
          &mut kept,
          log,
          ToSize {
            from: 0,
            lengths: &lens,
            streamable: true,
          },
        )
        .unwrap()
      else {
        panic!("expected Fresh");
      };
      encoded.push((
        planned.number_key.unwrap(),
        planned.number.to_be_bytes().to_vec(),
      ));
      let mut off = 0_u64;
      for (rev, &(loc, len)) in locs.iter().enumerate() {
        let (sk, sb, sl) = HgIndex::sized_row_bytes_with_locator(
          planned.number,
          u32::try_from(rev).unwrap(),
          ChunkSpan { offset: off, len },
          loc,
        );
        off = off.saturating_add(u64::from(len));
        encoded.push((sk.to_vec(), sb[..sl].to_vec()));
      }
    }
    encoded.sort_by(|a, b| a.0.cmp(&b.0));
    let new_rows: Vec<slates_vcs::NewRow<'_>> = encoded
      .iter()
      .map(|(k, v)| slates_vcs::NewRow {
        key: k,
        contents: &[],
        payload: v,
      })
      .collect();
    index
      .insert_sized_tail_batch(store, &new_rows, kept, true)
      .unwrap();
  }

  fn build_r2_b10_multi_file_fixture() -> B10MultiFixture {
    use crate::index::{NewRevision, SizedLocator};
    use crate::revlog_chunk::Pass;

    let mut store = ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap();
    let mut index = HgIndex::new();
    let mut rows: BTreeMap<(Vec<u8>, Node), StoredRevision> = BTreeMap::new();
    let mut chunks: BTreeMap<(crate::index::PayloadId, u64), Vec<u8>> = BTreeMap::new();
    let mut texts: BTreeMap<[u8; 32], Vec<u8>> = BTreeMap::new();
    let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut next_payload_idx = 0_u32;

    let mut add_chunk = |plain_or_delta: &[u8],
                         base_rev: u32,
                         base_key: Option<[u8; 32]>,
                         full_text: &[u8]|
     -> (StoredRevision, SizedLocator, u32) {
      let mut stored_chunk = Vec::new();
      let len = revlog_chunk::chunk(plain_or_delta, Pass::Send, &mut stored_chunk).unwrap();
      let payload = ContentId::of(&stored_chunk).0;
      let pidx = next_payload_idx;
      next_payload_idx = next_payload_idx.saturating_add(1);
      let (pk, pb) = HgIndex::payload_row_bytes(pidx, payload);
      encoded.push((pk.to_vec(), pb.to_vec()));
      chunks.insert((payload, 0), stored_chunk);
      let text_id = *blake3::hash(full_text).as_bytes();
      texts.insert(text_id, full_text.to_vec());
      let place = StoredPlace {
        payload,
        offset: 0,
        len,
        chunk: true,
      };
      let len_u32 = u32::try_from(len).unwrap();
      (
        StoredRevision {
          text: text_id,
          base: base_key,
          place,
        },
        SizedLocator {
          payload_idx: pidx,
          place_offset: 0,
          place_len: len_u32,
          base_rev,
          chunk: true,
        },
        len_u32,
      )
    };

    let files: [(&[u8], u16, usize); 3] =
      [(b"a.txt", 0x2000, 2), (b"b.txt", 0, 3), (b"c.txt", 0, 3)];
    let mut cs_prev = NULL_NODE;
    let mut mf_prev = NULL_NODE;
    let mut cs_locs = Vec::new();
    let mut mf_locs = Vec::new();
    let mut file_locs: BTreeMap<&[u8], Vec<(SizedLocator, u32)>> = BTreeMap::new();
    let mut manifest_map: BTreeMap<&[u8], Node> = BTreeMap::new();
    let mut to_let_go = Vec::new();
    let mut commit_no = 0_u32;

    for &(path, first_flags, revs) in &files {
      let mut f_prev = NULL_NODE;
      let mut prev_text: Option<(Vec<u8>, [u8; 32])> = None;
      for rev in 0..revs {
        let flags = if rev == 0 { first_flags } else { 0 };
        let ft = format!(
          "file {}\nrev {rev}\npayload line {}\n",
          String::from_utf8_lossy(path),
          commit_no
        )
        .into_bytes();
        let f_node = crate::node::compute(&f_prev, &NULL_NODE, &ft).unwrap();
        let (raw_or_delta, base_rev, base_key) = match &prev_text {
          None => (ft.clone(), crate::index::NONE, None),
          Some((prev_bytes, prev_key)) => {
            let mut d = Vec::new();
            crate::delta::encode_lines(prev_bytes, &ft, &mut d).unwrap();
            (d, u32::try_from(rev - 1).unwrap(), Some(*prev_key))
          }
        };
        let (f_sr, f_loc, f_len) = add_chunk(&raw_or_delta, base_rev, base_key, &ft);
        prev_text = Some((ft.clone(), f_sr.text));
        rows.insert((path.to_vec(), f_node), f_sr);
        file_locs.entry(path).or_default().push((f_loc, f_len));
        manifest_map.insert(path, f_node);

        let mut m_text = Vec::new();
        for (mp, mn) in &manifest_map {
          m_text.extend_from_slice(mp);
          m_text.push(0);
          crate::pushkey::encode_hex(mn, &mut m_text);
          m_text.push(b'\n');
        }
        let m_node = crate::node::compute(&mf_prev, &NULL_NODE, &m_text).unwrap();
        let (m_sr, m_loc, m_len) = add_chunk(&m_text, crate::index::NONE, None, &m_text);
        rows.insert((crate::push::intake::MANIFEST_PATH.to_vec(), m_node), m_sr);
        mf_locs.push((m_loc, m_len));

        let mut c_text = Vec::new();
        crate::pushkey::encode_hex(&m_node, &mut c_text);
        c_text.extend_from_slice(
          format!(
            "\nauthor\n{commit_no} 0\n{}\n\ncommit {commit_no}",
            String::from_utf8_lossy(path)
          )
          .as_bytes(),
        );
        let c_node = crate::node::compute(&cs_prev, &NULL_NODE, &c_text).unwrap();
        let (c_sr, c_loc, c_len) = add_chunk(&c_text, crate::index::NONE, None, &c_text);
        rows.insert((crate::push::intake::CHANGELOG_PATH.to_vec(), c_node), c_sr);
        cs_locs.push((c_loc, c_len));

        let c_cid = store.put_object(&c_text).unwrap();
        let m_cid = store.put_object(&m_text).unwrap();
        let f_cid = store.put_object(&ft).unwrap();
        index
          .append_changesets(
            &mut store,
            &[NewChangeset {
              node: c_node,
              p1: cs_prev,
              p2: NULL_NODE,
              flags: 0,
              len: u64::try_from(c_text.len()).unwrap(),
              text: c_cid,
              manifest: m_node,
              closed: false,
              branch: b"default",
            }],
          )
          .unwrap();
        index
          .append_revisions(
            &mut store,
            Log::Manifest,
            &[NewRevision {
              node: m_node,
              p1: mf_prev,
              p2: NULL_NODE,
              link: c_node,
              flags: 0,
              len: u64::try_from(m_text.len()).unwrap(),
              bytes: m_cid,
              block: None,
            }],
          )
          .unwrap();
        index
          .append_revisions(
            &mut store,
            Log::File(path),
            &[NewRevision {
              node: f_node,
              p1: f_prev,
              p2: NULL_NODE,
              link: c_node,
              flags,
              len: u64::try_from(ft.len()).unwrap(),
              bytes: f_cid,
              block: None,
            }],
          )
          .unwrap();
        to_let_go.push(c_cid);
        to_let_go.push(m_cid);
        to_let_go.push(f_cid);
        cs_prev = c_node;
        mf_prev = m_node;
        f_prev = f_node;
        commit_no = commit_no.saturating_add(1);
      }
    }
    for cid in to_let_go {
      let _ = store.let_go_object_landed(&cid, &|_| None);
    }

    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&cs_prev, &mut heads_hex);
    let mut base_view_room = Admission::new(8 << 20);
    let base_view = Indexed::new(
      &index,
      &store,
      state,
      (StepCopy::unlearned(64 * 1024, 64), &mut base_view_room),
    )
    .unwrap();
    let mut base_out_room = Admission::new(8 << 20);
    let base_outgoing =
      crate::serve::pull::outgoing(&base_view, &heads_hex, &[], &mut base_out_room).unwrap();
    let (want_wire, _, _, _) =
      drive_b10_walk(&base_view, &base_outgoing, &rows, &chunks, &texts, false);

    attach_sized_locators_to_index(
      &mut index,
      &mut store,
      &mut encoded,
      &[
        (Log::Changelog, &cs_locs),
        (Log::Manifest, &mf_locs),
        (Log::File(b"a.txt"), file_locs.get(&b"a.txt"[..]).unwrap()),
        (Log::File(b"b.txt"), file_locs.get(&b"b.txt"[..]).unwrap()),
        (Log::File(b"c.txt"), file_locs.get(&b"c.txt"[..]).unwrap()),
      ],
    );
    (index, store, cs_prev, rows, chunks, texts, want_wire)
  }

  fn drive_r2_b10_walk_counting_file_hits(
    view: &Indexed<'_>,
    outgoing: &crate::serve::pull::Outgoing,
    rows: &BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: &BTreeMap<(crate::index::PayloadId, u64), Vec<u8>>,
    texts: &BTreeMap<[u8; 32], Vec<u8>>,
  ) -> (Vec<u8>, u64) {
    let mut begin_room = Admission::new(8 << 20);
    let mut walk = super::Walk::begin(
      view,
      outgoing,
      crate::changegroup::Version::V02,
      &mut begin_room,
    )
    .unwrap();
    let mut got_wire = Vec::new();
    let mut hits_at_files_entry: Option<u64> = None;
    for _ in 0..256 {
      if hits_at_files_entry.is_none() && matches!(walk.at, Some(super::At::Files { .. })) {
        hits_at_files_entry = Some(crate::render::sized_locator_hits());
      }
      if let Some(want) = walk.wants().cloned() {
        match want {
          crate::render::Want::Rows { logs } => {
            let found = logs
              .iter()
              .map(|(p, nodes)| {
                nodes
                  .iter()
                  .map(|n| rows.get(&(p.clone(), *n)).copied())
                  .collect()
              })
              .collect();
            walk.give(Given::Rows(found));
          }
          crate::render::Want::Chunks { places } => {
            let got = places
              .iter()
              .map(|p| chunks.get(&(p.payload, p.offset)).unwrap().clone())
              .collect();
            walk.give(Given::Chunks(got));
          }
          crate::render::Want::Texts {
            texts: asked_ids, ..
          } => {
            let got = asked_ids
              .iter()
              .map(|id| texts.get(id).unwrap().clone())
              .collect();
            walk.give(Given::Texts(got));
          }
        }
      }
      let mut turn_room = Admission::new(1 << 20);
      if !walk.step(view, &mut turn_room, &mut got_wire).unwrap() {
        break;
      }
    }
    let file_hits = crate::render::sized_locator_hits()
      .saturating_sub(hits_at_files_entry.expect("must reach At::Files"));
    (got_wire, file_hits)
  }

  /// R2 Blocker #2 (`B10`: `file_locator_mode` permanently stuck `false` after any file falls back
  /// to `Want::Rows`).
  /// Do: build a 3-file repository (`a.txt` with `flags != 0` forcing `Want::Rows`, followed by
  /// `b.txt` and `c.txt` with `flags == 0` and valid `b'S'` sized locators), drive `Walk` over all
  /// files, and compare `sized_locator_hits()` during `At::Files` and final changegroup bytes
  /// against a serial `Want::Rows`-only baseline.
  /// Expect: `b.txt` and `c.txt` recover `b'S'` locator mode (`file_locator_hits == 6`), with
  /// byte-exact changegroup parity against the `Want::Rows` baseline.
  #[test]
  fn r2_b10_file_locator_mode_recovers_on_subsequent_files_after_rows_fallback() {
    let (index, store, tip, rows, chunks, texts, want_wire) = build_r2_b10_multi_file_fixture();
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut heads_hex = Vec::new();
    crate::pushkey::encode_hex(&tip, &mut heads_hex);
    let mut view_room = Admission::new(8 << 20);
    let view = Indexed::new(
      &index,
      &store,
      state,
      (StepCopy::unlearned(64 * 1024, 64), &mut view_room),
    )
    .unwrap();
    let mut out_room = Admission::new(8 << 20);
    let outgoing = crate::serve::pull::outgoing(&view, &heads_hex, &[], &mut out_room).unwrap();
    let (got_wire, file_hits) =
      drive_r2_b10_walk_counting_file_hits(&view, &outgoing, &rows, &chunks, &texts);
    assert_eq!(
      file_hits, 6,
      "files b.txt (3 revs) and c.txt (3 revs) must recover b'S' locator mode after a.txt flags!=0 fallback (got {file_hits} hits)"
    );
    assert_eq!(
      got_wire, want_wire,
      "multi-file locator recovery must match Want::Rows changegroup byte for byte"
    );
  }

  /// R4 P4-2: `DecodedChunkBatch::with_release` must invoke any previously attached drop hook
  /// before replacing or clearing `self.release`, so overwriting a release hook never leaks
  /// charged budget.
  /// Do: attach `(11, 1024)` to a batch, overwrite with `(22, 2048)`, overwrite with `(33, 0)`,
  /// then drop; separately attach `(44, 512)`, overwrite with `(55, 768)`, then drop.
  /// Expect: every superseded hook fires immediately on overwrite and active hooks fire once on
  /// drop with exact `(owner, bytes)` pairs and zero leaks or double-fires.
  #[test]
  fn r4_p4_2_decoded_chunk_batch_with_release_invokes_prior_hook_before_replacing() {
    std::thread_local! {
      static HOOK_LOG: core::cell::RefCell<Vec<(u64, u64)>> =
        const { core::cell::RefCell::new(Vec::new()) };
    }
    fn record_drop(owner: u64, bytes: u64) {
      HOOK_LOG.with(|log| log.borrow_mut().push((owner, bytes)));
    }
    HOOK_LOG.with(|log| log.borrow_mut().clear());

    let tag = super::DecodeBatchTag {
      queue: super::DecodeQueue::Files,
      batch_id: 1,
    };
    let batch = super::DecodedChunkBatch::from_parts(
      tag,
      Vec::new(),
      Vec::new(),
      super::DecodedBatchStats::default(),
      None,
    )
    .with_release(11, 1024, record_drop)
    .with_release(22, 2048, record_drop);
    HOOK_LOG.with(|log| {
      assert_eq!(
        *log.borrow(),
        vec![(11, 1024)],
        "overwriting with bytes > 0 must immediately release prior hook"
      );
    });
    let batch = batch.with_release(33, 0, record_drop);
    HOOK_LOG.with(|log| {
      assert_eq!(
        *log.borrow(),
        vec![(11, 1024), (22, 2048)],
        "overwriting with bytes == 0 must release prior hook and leave release cleared"
      );
    });
    drop(batch);
    HOOK_LOG.with(|log| {
      assert_eq!(
        *log.borrow(),
        vec![(11, 1024), (22, 2048)],
        "dropping batch cleared via bytes == 0 must not double-release"
      );
      log.borrow_mut().clear();
    });

    let replaced = super::DecodedChunkBatch::from_parts(
      tag,
      Vec::new(),
      Vec::new(),
      super::DecodedBatchStats::default(),
      None,
    )
    .with_release(44, 512, record_drop)
    .with_release(55, 768, record_drop);
    drop(replaced);
    HOOK_LOG.with(|log| {
      assert_eq!(
        *log.borrow(),
        vec![(44, 512), (55, 768)],
        "prior hook must fire on overwrite and replacement hook must fire on drop"
      );
    });
  }
}

#[cfg(test)]
mod manifest_names_tests {
  use core::ops::Range;
  use std::collections::BTreeMap;

  use slates_vcs::{ContentId, ContentStore};

  use super::super::tests::{TEST_LINE, hex, joined, room};
  use super::{Given, Walk};
  use crate::changegroup::{self, Changegroup, Revision, Version};
  use crate::index::{HgIndex, Log, NewChangeset, NewRevision};
  use crate::push::intake::{
    CHANGELOG_PATH, Intake, MANIFEST_PATH, StageTag, Stepped, verify_batch_item,
  };
  use crate::push::made::CHANGEGROUP_VERSION;
  use crate::render::{StepCopy, StoredPlace, StoredRevision, Want};
  use crate::serve::indexed::{Indexed, State};
  use crate::serve::pull;
  use crate::{NULL_NODE, Node, delta, node};

  /// A changeset's tree: each path's file revision.
  type Tree = BTreeMap<&'static str, Node>;

  /// The file section of a changegroup: each path's revisions in order, each with the changeset it is linked to.
  type SentFiles = Vec<(Vec<u8>, Vec<(Node, Node)>)>;

  /// The text of `tree`'s manifest.
  fn manifest_text(tree: &Tree) -> Vec<u8> {
    let line = |(path, node): (&&str, &Node)| [path.as_bytes(), b"\0", &hex(node), b"\n"].concat();
    tree.iter().flat_map(line).collect()
  }

  /// A changeset the test made: its node, its manifest's and that one's text.
  #[derive(Clone)]
  struct Made {
    node: Node,
    manifest: Node,
    text: Vec<u8>,
  }

  /// A repository whose texts were let go once landed, and the changeset store that keeps them, which counts what it
  /// makes whole.
  struct Landed {
    store: ContentStore,
    index: HgIndex,
    rows: BTreeMap<(Vec<u8>, Node), StoredRevision>,
    kept: BTreeMap<[u8; 32], Vec<u8>>,
    manifests: Vec<[u8; 32]>,
  }

  /// What a pull sent and what it cost.
  struct Pulled {
    changesets: Vec<Node>,
    manifests: Vec<(Node, Vec<u8>)>,
    files: SentFiles,
    /// Every changeset and file revision sent, in order: its node, its delta's base, its link and its delta.
    beside_manifests: Vec<(Node, Node, Node, Vec<u8>)>,
    /// Missing changesets whose files were read from a delta.
    by_delta: u64,
    /// Manifests the changeset store made whole.
    made_whole: usize,
    /// Manifests at hand rebuilt whole from their chains.
    rebuilt: u64,
  }

  impl Landed {
    fn new() -> Landed {
      Landed {
        store: ContentStore::new(8 * 1024 * 1024, 16 * 1024).unwrap(),
        index: HgIndex::new(),
        rows: BTreeMap::new(),
        kept: BTreeMap::new(),
        manifests: Vec::new(),
      }
    }

    /// Keeps `text`, revision `node` of `log`, in the changeset store as `stored` against `base`'s text, or whole.
    fn keep(&mut self, log: &[u8], node: Node, text: &[u8], against: Option<(&[u8], Vec<u8>)>) {
      let identity = |bytes: &[u8]| ContentId::of(bytes).0;
      let (base, stored) = match against {
        Some((base, delta)) => (Some(identity(base)), delta),
        None => (None, text.to_vec()),
      };
      let place = StoredPlace {
        payload: identity(&stored),
        offset: 0,
        len: u64::try_from(stored.len()).unwrap(),
        chunk: false,
      };
      self.kept.insert(place.payload, stored);
      self.kept.insert(identity(text), text.to_vec());
      let row = StoredRevision {
        text: identity(text),
        base,
        place,
      };
      self.rows.insert((log.to_vec(), node), row);
    }

    /// Lands a file revision of `path`, `text` over `p1`, brought by changeset `link`.
    fn file(&mut self, (path, p1): (&str, Node), text: &str, link: Node) {
      let made = node::compute(&p1, &NULL_NODE, text.as_bytes()).unwrap();
      let revision = NewRevision {
        node: made,
        p1,
        p2: NULL_NODE,
        link,
        flags: 0,
        len: u64::try_from(text.len()).unwrap(),
        bytes: self.store.put_object(text.as_bytes()).unwrap(),
        block: None,
      };
      let put = revision.bytes;
      let log = Log::File(path.as_bytes());
      self
        .index
        .append_revisions(&mut self.store, log, &[revision])
        .unwrap();
      self.store.release(&put).unwrap();
      self.keep(path.as_bytes(), made, text.as_bytes(), None);
    }

    /// Lands a changeset on `parent` that sets each of `edits`' paths to a text (none: removes it), its manifest kept
    /// by the changeset store as `against` says, its `files` the paths edited. Its tree with it.
    fn commit(
      &mut self,
      (parent, tree): (Option<&Made>, &Tree),
      edits: &[(&'static str, Option<&str>)],
      against: impl FnOnce(&[u8]) -> Option<(Vec<u8>, Vec<u8>)>,
    ) -> (Made, Tree) {
      let mut now = tree.clone();
      for (path, text) in edits {
        let p1 = tree.get(path).copied().unwrap_or(NULL_NODE);
        match text {
          Some(text) => now.insert(
            path,
            node::compute(&p1, &NULL_NODE, text.as_bytes()).unwrap(),
          ),
          None => now.remove(path),
        };
      }
      let text = manifest_text(&now);
      let over = parent.map_or(NULL_NODE, |parent| parent.manifest);
      let manifest = node::compute(&over, &NULL_NODE, &text).unwrap();
      let listed: Vec<&str> = edits.iter().map(|(path, _)| *path).collect();
      let entry = format!(
        "{}\nada\n0 0\n{}\n\na change",
        String::from_utf8(hex(&manifest)).unwrap(),
        listed.join("\n")
      );
      let made = self.changeset(parent, (manifest, entry.as_bytes()));
      for (path, text) in edits {
        if let Some(text) = text {
          let p1 = tree.get(path).copied().unwrap_or(NULL_NODE);
          self.file((path, p1), text, made);
        }
      }
      self.manifest((manifest, over), &text, made);
      let against = against(&text);
      let against = against
        .as_ref()
        .map(|(base, delta)| (&base[..], delta.clone()));
      self.keep(MANIFEST_PATH, manifest, &text, against);
      self.manifests.push(ContentId::of(&text).0);
      let made = Made {
        node: made,
        manifest,
        text,
      };
      (made, now)
    }

    /// Lands a changelog entry.
    fn changeset(&mut self, parent: Option<&Made>, (manifest, entry): (Node, &[u8])) -> Node {
      let p1 = parent.map_or(NULL_NODE, |parent| parent.node);
      let made = node::compute(&p1, &NULL_NODE, entry).unwrap();
      let changeset = NewChangeset {
        node: made,
        p1,
        p2: NULL_NODE,
        flags: 0,
        len: u64::try_from(entry.len()).unwrap(),
        text: self.store.put_object(entry).unwrap(),
        manifest,
        closed: false,
        branch: b"default",
      };
      let put = changeset.text;
      self
        .index
        .append_changesets(&mut self.store, &[changeset])
        .unwrap();
      self.store.release(&put).unwrap();
      self.keep(CHANGELOG_PATH, made, entry, None);
      made
    }

    /// Lands a manifest log's row.
    fn manifest(&mut self, (made, p1): (Node, Node), text: &[u8], link: Node) {
      let revision = NewRevision {
        node: made,
        p1,
        p2: NULL_NODE,
        link,
        flags: 0,
        len: u64::try_from(text.len()).unwrap(),
        bytes: self.store.put_object(text).unwrap(),
        block: None,
      };
      let put = revision.bytes;
      self
        .index
        .append_revisions(&mut self.store, Log::Manifest, &[revision])
        .unwrap();
      self.store.release(&put).unwrap();
    }

    /// Lets the changelog's and the manifests' texts go, as a landing does.
    fn let_go(&mut self) {
      let changesets = (0..self.index.len(&self.store, Log::Changelog))
        .map(|rev| self.index.changeset(&self.store, rev).unwrap().text);
      let manifests = (0..self.index.len(&self.store, Log::Manifest)).map(|rev| {
        self
          .index
          .revision(&self.store, Log::Manifest, rev)
          .unwrap()
          .bytes
      });
      let objects: Vec<ContentId> = changesets.chain(manifests).collect();
      for object in &objects {
        self.store.let_go_object(object);
        assert!(!self.store.holds_whole(object), "a text still at hand");
      }
    }

    /// The changeset store's answer to `want`, each manifest it makes whole counted.
    fn answer(&self, want: &Want, made_whole: &mut usize) -> Given {
      let bytes = |identity: &[u8; 32]| self.kept[identity].clone();
      match want {
        Want::Rows { logs } => {
          let rows = |(path, nodes): &(Vec<u8>, Vec<Node>)| {
            let row = |node: &Node| self.rows.get(&(path.clone(), *node)).copied();
            nodes.iter().map(row).collect()
          };
          Given::Rows(logs.iter().map(rows).collect())
        }
        Want::Chunks { places } => {
          Given::Chunks(places.iter().map(|place| bytes(&place.payload)).collect())
        }
        Want::Texts { texts, .. } => {
          *made_whole += texts
            .iter()
            .filter(|text| self.manifests.contains(text))
            .count();
          Given::Texts(texts.iter().map(bytes).collect())
        }
      }
    }

    /// What a client of `common` is sent, pulling every head.
    fn pull(&self, common: &[&Made]) -> Pulled {
      self.pull_of(&[], common)
    }

    /// What a client of `common` is sent, pulling `heads`, every one where none is named.
    fn pull_of(&self, heads: &[&Made], common: &[&Made]) -> Pulled {
      let state = State {
        roots: &[],
        bookmarks: &[],
        publishing: true,
        markers: &[],
      };
      let copy = StepCopy::unlearned(u64::MAX, TEST_LINE);
      let view = Indexed::new(&self.index, &self.store, state, (copy, &mut room())).unwrap();
      let client = joined(common.iter().map(|made| made.node));
      let asked = joined(heads.iter().map(|made| made.node));
      let outgoing = pull::outgoing(&view, &asked, &client, &mut room()).unwrap();
      let _ = pull::take_pull_counts();
      let mut walk = Walk::begin(&view, &outgoing, Version::V03, &mut room()).unwrap();
      let (mut wire, mut made_whole, mut more) = (Vec::new(), 0, true);
      while more {
        while let Some(want) = walk.wants().cloned() {
          walk.give(self.answer(&want, &mut made_whole));
        }
        more = walk.step(&view, &mut room(), &mut wire).unwrap();
      }
      let by_delta = pull::take_pull_counts().manifest_delta_hits;
      let rebuilt = view.lends().rebuilt;
      read_back(&wire, common, (by_delta, made_whole, rebuilt))
    }
  }

  /// A pull's changegroup read as a client of `common` reads it: each manifest made from the base it names.
  fn read_back(
    wire: &[u8],
    common: &[&Made],
    (by_delta, made_whole, rebuilt): (u64, usize, u64),
  ) -> Pulled {
    let packed = Changegroup::decode(wire, Version::V03, &mut room()).unwrap();
    let mut texts: BTreeMap<Node, Vec<u8>> = common
      .iter()
      .map(|made| (made.manifest, made.text.clone()))
      .collect();
    texts.insert(NULL_NODE, Vec::new());
    let mut manifests = Vec::new();
    for revision in packed.group(&packed.manifests) {
      let text = delta::apply(&texts[&revision.base], revision.data, &mut room()).unwrap();
      texts.insert(revision.node, text.clone());
      manifests.push((revision.node, text));
    }
    let beside_manifests = core::iter::once(&packed.changelog)
      .chain(packed.files.iter().map(|file| &file.revisions))
      .flat_map(|range| packed.group(range))
      .map(|sent| (sent.node, sent.base, sent.link, sent.data.to_vec()));
    let files = packed.files.iter().map(|file| {
      let sent = packed.group(&file.revisions).iter();
      (
        file.name.to_vec(),
        sent
          .map(|revision| (revision.node, revision.link))
          .collect(),
      )
    });
    Pulled {
      changesets: packed
        .group(&packed.changelog)
        .iter()
        .map(|sent| sent.node)
        .collect(),
      files: files.collect(),
      beside_manifests: beside_manifests.collect(),
      manifests,
      by_delta,
      made_whole,
      rebuilt,
    }
  }

  /// `text` as a delta over `base`'s text by whole lines, as 7.2 makes a manifest's.
  fn by_lines(base: &Made, text: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut lines = Vec::new();
    delta::encode_lines(&base.text, text, &mut lines).unwrap();
    (base.text.clone(), lines)
  }

  /// [`by_lines`]' delta, its first hunk begun `past` bytes into its first line, which the base's line has too: what
  /// `mpatch` takes and no line differ makes.
  fn mid_line(base: &Made, text: &[u8], past: usize) -> (Vec<u8>, Vec<u8>) {
    let (_, lines) = by_lines(base, text);
    let mut cut = Vec::new();
    for (at, hunk) in delta::hunks(&lines).enumerate() {
      let mut hunk = hunk.unwrap();
      if at == 0 {
        hunk.start += u32::try_from(past).unwrap();
        hunk.data = &hunk.data[past..];
      }
      delta::encode_hunk(&hunk, &mut cut).unwrap();
    }
    assert_eq!(delta::apply(&base.text, &cut, &mut room()).unwrap(), text);
    (base.text.clone(), cut)
  }

  /// The files of the first changeset of every history here: enough that a delta of a file or two is short beside its
  /// manifest. `c` is also what is left of `dir/c` past its directory.
  const FIRST: [(&str, Option<&str>); 12] = [
    ("c", Some("another c\n")),
    ("dir/c", Some("c\n")),
    ("gone", Some("gone\n")),
    ("k0", Some("kept\n")),
    ("k1", Some("kept\n")),
    ("k2", Some("kept\n")),
    ("k3", Some("kept\n")),
    ("k4", Some("kept\n")),
    ("k5", Some("kept\n")),
    ("k6", Some("kept\n")),
    ("k7", Some("kept\n")),
    ("zed", Some("zed\n")),
  ];

  /// The tip's edits: two files, one new.
  const EDITS: [(&str, Option<&str>); 2] = [("dir/c", Some("c again\n")), ("new", Some("new\n"))];

  /// A first changeset, another on it on a branch of its own, and a tip on the first making `edits`, its manifest kept
  /// against the two as `against` says: what a client of both pulled, the tip, and its tree.
  fn pulled_tip(
    edits: &[(&'static str, Option<&str>)],
    against: impl FnOnce(&Made, &Made, &[u8]) -> Option<(Vec<u8>, Vec<u8>)>,
  ) -> (Pulled, Made, Tree) {
    let mut landed = Landed::new();
    let (first, tree) = landed.commit((None, &Tree::new()), &FIRST, |_| None);
    let side = [("zed", Some("zed on a branch\n"))];
    let (side, _) = landed.commit((Some(&first), &tree), &side, |text| {
      Some(by_lines(&first, text))
    });
    let (tip, tree) = landed.commit((Some(&first), &tree), edits, |text| {
      against(&first, &side, text)
    });
    landed.let_go();
    (landed.pull(&[&first, &side]), tip, tree)
  }

  /// `pulled` is the tip alone, its manifest, and the revision `tree` names at each path `edited`, linked to it.
  fn assert_tip_sent(pulled: &Pulled, (tip, tree): (&Made, &Tree), edited: &[&str]) {
    let files: SentFiles = edited
      .iter()
      .map(|path| (path.as_bytes().to_vec(), vec![(tree[path], tip.node)]))
      .collect();
    assert_eq!(pulled.changesets, [tip.node]);
    assert_eq!(pulled.manifests, [(tip.manifest, tip.text.clone())]);
    assert_eq!(pulled.files, files);
  }

  /// A-997. Do: pull a changeset that edits one file and adds another, its manifest let go, its log's row and the
  /// changeset store both keeping it as a delta by whole lines over its parent's; then, its row a delta over another
  /// branch's, which landed between, kept by the store over its parent's still, whole, as a delta over the other branch's
  /// manifest the client holds too, and as deltas that begin inside a line: one in a node's digits, and one past `dir/`,
  /// whose first line reads as the file `c`, which the history has. Expect: the same changeset, manifest and file
  /// revisions each time; the first read from its delta with no manifest made whole; every other from the whole manifest,
  /// since no row says the delta the store keeps is one of whole lines.
  #[test]
  fn hg_pull_manifest_delta_changed_files_handles_non_parent_base_and_unaligned_fallback() {
    let mut landed = Landed::new();
    let (first, tree) = landed.commit((None, &Tree::new()), &FIRST, |_| None);
    let (tip, now) = landed.commit((Some(&first), &tree), &EDITS, |text| {
      Some(by_lines(&first, text))
    });
    let side = [("zed", Some("zed on a branch\n"))];
    let (side, _) = landed.commit((Some(&first), &tree), &side, |_| None);
    landed.let_go();
    let pulled = landed.pull(&[&first, &side]);
    assert_tip_sent(&pulled, (&tip, &now), &["dir/c", "new"]);
    assert_eq!((pulled.by_delta, pulled.made_whole), (1, 0));

    type Against = fn(&Made, &Made, &[u8]) -> Option<(Vec<u8>, Vec<u8>)>;
    let others: [(&str, Against); 5] = [
      (
        "over its parent's, its row over another branch's",
        |first, _, text| Some(by_lines(first, text)),
      ),
      ("whole", |_, _, _| None),
      ("over another branch's", |_, side, text| {
        Some(by_lines(side, text))
      }),
      ("from inside a node", |first, _, text| {
        Some(mid_line(first, text, "dir/c\0".len()))
      }),
      ("from inside a path", |first, _, text| {
        Some(mid_line(first, text, "dir/".len()))
      }),
    ];
    for (kept, against) in others {
      let (pulled, tip, tree) = pulled_tip(&EDITS, against);
      assert_tip_sent(&pulled, (&tip, &tree), &["dir/c", "new"]);
      assert_eq!(pulled.by_delta, 0, "{kept}");
      assert!(pulled.made_whole > 0, "{kept}");
    }
  }

  /// Shape: what one batch of a push holds at most here: its bytes, its items and its workers.
  const BATCH: (u64, usize, usize) = (1 << 20, 64, 2);

  /// How a push's changegroup is taken: a step at a time, or in the batches a push's workers take.
  #[derive(Clone, Copy, Debug)]
  enum Taken {
    Stepped,
    Batched,
  }

  impl Landed {
    /// Answers an intake's `Stepped::Store` request from landed texts when let go, else the fork.
    fn answer_intake(&self, taking: &mut Intake) {
      if let Some(key) = taking.asked_text()
        && let Some(row) = self.rows.get(&key)
      {
        taking.answer_text(self.kept.get(&row.text).cloned());
        return;
      }
      taking.answer_from_fork(&self.store);
    }

    /// Takes `payload`, a changegroup a client pushes, as a push's intake does, and lands it: its index the repository's,
    /// and each text it kept the changeset store's, at its place in `payload`. How many batches took manifests.
    fn push(&mut self, payload: &[u8], taken: Taken) -> usize {
      let pushed = (CHANGEGROUP_VERSION, payload);
      let mut room = room();
      let mut taking = Intake::begin(pushed, &mut self.index, &mut self.store, &mut room).unwrap();
      let mut batches = 0;
      loop {
        if let Taken::Batched = taken
          && let Some(batch) = taking.prepare_batch(payload, &self.store, &room, BATCH)
        {
          batches += usize::from(matches!(taking.stage_tag(), StageTag::Manifests));
          let done = batch.into_iter().map(verify_batch_item).collect();
          taking
            .apply_batch(&mut self.store, &mut room, done)
            .unwrap();
          continue;
        }
        match taking.step(payload, &mut self.store, &mut room).unwrap() {
          Stepped::Done => break,
          Stepped::Store => self.answer_intake(&mut taking),
          Stepped::More | Stepped::Wanted(_) => {}
        }
      }
      let (index, intaken) = taking.finish().ok().unwrap();
      self.index = index;
      for kept in intaken.texts {
        let place =
          usize::try_from(kept.place.start).unwrap()..usize::try_from(kept.place.end).unwrap();
        let stored = payload[place].to_vec();
        let text = match kept.base {
          Some(base) => {
            delta::apply(&self.kept[&base], &stored, &mut super::super::tests::room()).unwrap()
          }
          None => stored.clone(),
        };
        assert_eq!(ContentId::of(&text).0, kept.identity);
        let payload = ContentId::of(&stored).0;
        self.kept.insert(payload, stored);
        self.kept.insert(kept.identity, text);
        if kept.path == MANIFEST_PATH {
          self.manifests.push(kept.identity);
        }
        let row = StoredRevision {
          text: kept.identity,
          base: kept.base,
          place: StoredPlace {
            payload,
            offset: 0,
            len: kept.place.end - kept.place.start,
            chunk: false,
          },
        };
        self.rows.insert((kept.path, kept.node), row);
      }
      batches
    }
  }

  /// A changeset a client made on another: it, its changelog entry, its manifest as a delta over its parent's, and the
  /// files it brings, each a path and its text.
  struct Crafted<'t> {
    made: Made,
    parent: &'t Made,
    entry: String,
    delta: Vec<u8>,
    files: &'t [(&'t str, &'t str)],
  }

  /// A changeset on `parent` whose tree is `tree`, which lists the paths `listed` whatever it changed, its manifest sent
  /// as `delta`.
  fn crafted<'t>(
    (parent, tree): (&'t Made, &Tree),
    listed: &[&str],
    files: &'t [(&'t str, &'t str)],
    delta: Vec<u8>,
  ) -> Crafted<'t> {
    let text = manifest_text(tree);
    assert_eq!(
      delta::apply(&parent.text, &delta, &mut room()).unwrap(),
      text
    );
    let manifest = node::compute(&parent.manifest, &NULL_NODE, &text).unwrap();
    let entry = format!(
      "{}\nada\n0 0\n{}\n\na change",
      String::from_utf8(hex(&manifest)).unwrap(),
      listed.join("\n")
    );
    let node = node::compute(&parent.node, &NULL_NODE, entry.as_bytes()).unwrap();
    Crafted {
      made: Made {
        node,
        manifest,
        text,
      },
      parent,
      entry,
      delta,
      files,
    }
  }

  /// One revision of a changegroup a client sends, whole where its base is none.
  fn sent(link: Node, (node, p1, base): (Node, Node, Node), data: &[u8]) -> Vec<u8> {
    let revision = Revision {
      node,
      p1,
      p2: NULL_NODE,
      base,
      link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data,
      sidedata: None,
    };
    let mut out = Vec::new();
    if base == NULL_NODE {
      changegroup::put_revision_whole(&revision, CHANGEGROUP_VERSION, &mut out).unwrap();
    } else {
      changegroup::put_revision(&revision, CHANGEGROUP_VERSION, &mut out).unwrap();
    }
    out
  }

  /// The changegroup a client pushes `line` in, its changesets in order and no path brought twice.
  fn changegroup_of(line: &[&Crafted<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for crafted in line {
      let revision = (crafted.made.node, crafted.parent.node, NULL_NODE);
      out.extend(sent(crafted.made.node, revision, crafted.entry.as_bytes()));
    }
    changegroup::put_end(&mut out);
    for crafted in line {
      let base = crafted.parent.manifest;
      let revision = (crafted.made.manifest, base, base);
      out.extend(sent(crafted.made.node, revision, &crafted.delta));
    }
    changegroup::put_end(&mut out);
    changegroup::put_end(&mut out);
    for crafted in line {
      for (path, text) in crafted.files {
        changegroup::put_name(path.as_bytes(), &mut out).unwrap();
        let revision = (first_of(text), NULL_NODE, NULL_NODE);
        out.extend(sent(crafted.made.node, revision, text.as_bytes()));
        changegroup::put_end(&mut out);
      }
    }
    changegroup::put_end(&mut out);
    out
  }

  /// A place in a manifest's text: so many bytes past where a path's line begins.
  type Spot = (&'static str, usize);

  /// The delta over `base` of `hunks`, each from one place in its text to another, and what is written there.
  fn cut(base: &Made, hunks: &[(Spot, Spot, Vec<u8>)]) -> Vec<u8> {
    let at = |(line, past): Spot| {
      let line = [line.as_bytes(), b"\0"].concat();
      let begins = (0..base.text.len())
        .find(|at| base.text[*at..].starts_with(&line) && (*at == 0 || base.text[*at - 1] == b'\n'))
        .unwrap();
      u32::try_from(begins + past).unwrap()
    };
    let mut out = Vec::new();
    for (start, end, data) in hunks {
      let hunk = delta::Hunk {
        start: at(*start),
        end: at(*end),
        data,
      };
      delta::encode_hunk(&hunk, &mut out).unwrap();
    }
    out
  }

  /// The node of a file's first revision, `text`.
  fn first_of(text: &str) -> Node {
    node::compute(&NULL_NODE, &NULL_NODE, text.as_bytes()).unwrap()
  }

  /// A manifest's line for `path` at `node`.
  fn line(path: &str, node: &Node) -> Vec<u8> {
    [path.as_bytes(), b"\0", &hex(node), b"\n"].concat()
  }

  /// The length of a manifest's line for a path `path` bytes long.
  fn line_len(path: &str) -> usize {
    line(path, &NULL_NODE).len()
  }

  /// The edits of the first changeset of a history a client aims its deltas at: `c` at a revision every later one holds,
  /// and enough beside it that a delta of a few lines is short.
  const AIMED: [(&str, Option<&str>); 12] = [
    ("a/c", Some("an old one\n")),
    ("c", Some("same\n")),
    ("d/c", Some("another old one\n")),
    ("k0", Some("kept\n")),
    ("k1", Some("kept\n")),
    ("k2", Some("kept\n")),
    ("k3", Some("kept\n")),
    ("k4", Some("kept\n")),
    ("k5", Some("kept\n")),
    ("k6", Some("kept\n")),
    ("k7", Some("kept\n")),
    ("k8", Some("kept\n")),
  ];

  /// A delta a client aims at a pull: what it is, the edits that make the parent it is over from [`AIMED`]'s, the tree it
  /// makes of that one's, what its changeset lists, the files it brings, its hunks, and the files a pull must send.
  struct Aimed {
    what: &'static str,
    parent: &'static [(&'static str, Option<&'static str>)],
    tree: fn(&mut Tree),
    listed: &'static [&'static str],
    files: &'static [(&'static str, &'static str)],
    hunks: fn(&Made) -> Vec<u8>,
    sent: &'static [(&'static str, &'static str)],
  }

  /// The deltas, each of hunks that begin or end inside a line of the manifest they are over, and each one's lines, read
  /// as lines of the manifest it makes, saying `c` is at a revision that manifest does not name there: `same`, which the
  /// client holds, or one the push brings:
  ///
  /// - the review's scenario A: what is written past `a/` reads as `c` at `same`, while `c` at `new` is made of `c/z` by
  ///   cutting `/z` out of it;
  /// - the same of hunks that each write whole lines: `c` at `new` is what is left of `bc` past its `b`, the hunk before
  ///   it ending inside that line, and what is written past `d/` reads as `c` at `same`;
  /// - the review's scenario B: `c` deleted, what is written past `a/` reading as `c` at a revision the push brings and
  ///   no manifest names.
  fn aimed() -> [Aimed; 3] {
    [
      Aimed {
        what: "a file left out, a path cut short for it",
        parent: &[("c", None), ("c/z", Some("new\n"))],
        tree: |tree| {
          tree.insert("a/c", first_of("same\n"));
          tree.insert("c", first_of("new\n"));
        },
        listed: &["c"],
        files: &[("a/c", "same\n"), ("c", "new\n")],
        hunks: |parent| {
          let written = line("c", &first_of("same\n"));
          let after = line("c/z", &first_of("new\n"));
          cut(
            parent,
            &[
              (("a/c", 2), ("a/c", line_len("a/c")), written),
              (("c/z", 1), ("c/z", 3), Vec::new()),
              (("d/c", 0), ("d/c", 0), after),
            ],
          )
        },
        sent: &[("c", "new\n")],
      },
      Aimed {
        what: "a file left out, every hunk writing whole lines",
        parent: &[("c", None), ("bc", Some("new\n"))],
        tree: |tree| {
          tree.remove("bc");
          tree.insert("b", first_of("kept\n"));
          tree.insert("c", first_of("new\n"));
          tree.insert("d/c", first_of("same\n"));
        },
        listed: &["b", "c"],
        files: &[("b", "kept\n"), ("c", "new\n"), ("d/c", "same\n")],
        hunks: |parent| {
          let before = line("b", &first_of("kept\n"));
          let written = line("c", &first_of("same\n"));
          cut(
            parent,
            &[
              (("bc", 0), ("bc", 1), before),
              (("d/c", 2), ("d/c", line_len("d/c")), written),
            ],
          )
        },
        sent: &[("b", "kept\n"), ("c", "new\n")],
      },
      Aimed {
        what: "a deleted file sent",
        parent: &[("c", Some("changed\n"))],
        tree: |tree| {
          tree.remove("c");
        },
        listed: &["c"],
        files: &[("c", "an old one\n")],
        hunks: |parent| {
          let written = line("c", &first_of("an old one\n"));
          cut(parent, &[(("a/c", 2), ("d/c", 0), written)])
        },
        sent: &[],
      },
    ]
  }

  /// A-997 (the review of 2026-12-10, P1). Do: push a changeset whose manifest arrives as a delta `mpatch` takes but whose
  /// hunks begin or end inside lines of its parent's manifest, so that what they write reads as lines the manifest does
  /// not hold ([`aimed`]), another changeset on it in the same push; taken a step at a time and in batches, its manifest
  /// in one; then pull it, its manifest at hand as after a push and let go as after a landing. Push it to a twin with its
  /// manifest's delta by whole lines, and pull that. Expect: the files the whole manifest names at the paths the
  /// changeset lists, none left out and none it deleted sent; the manifest's text; and every changeset and file revision
  /// the twin's pull sends, byte for byte.
  #[test]
  fn a_pushed_manifest_delta_of_parts_of_lines_never_tells_a_pull_what_to_send() {
    for aimed in aimed() {
      for (taken, at_hand) in [
        (Taken::Stepped, true),
        (Taken::Stepped, false),
        (Taken::Batched, true),
        (Taken::Batched, false),
      ] {
        let what = format!("{}, {taken:?}, at hand: {at_hand}", aimed.what);
        let pulled = |by_lines_of_it: bool| {
          let mut landed = Landed::new();
          let (first, tree) = landed.commit((None, &Tree::new()), &AIMED, |_| None);
          let (parent, mut tree) = landed.commit((Some(&first), &tree), aimed.parent, |_| None);
          (aimed.tree)(&mut tree);
          let hunks = if by_lines_of_it {
            by_lines(&parent, &manifest_text(&tree)).1
          } else {
            (aimed.hunks)(&parent)
          };
          let pushed = crafted((&parent, &tree), aimed.listed, aimed.files, hunks);
          tree.insert("later", first_of("later\n"));
          let hunks = by_lines(&pushed.made, &manifest_text(&tree)).1;
          let files = [("later", "later\n")];
          let later = crafted((&pushed.made, &tree), &["later"], &files, hunks);
          let batches = landed.push(&changegroup_of(&[&pushed, &later]), taken);
          assert_eq!(batches > 0, matches!(taken, Taken::Batched), "{what}");
          if !at_hand {
            landed.let_go();
          }
          (landed.pull_of(&[&pushed.made], &[&parent]), pushed.made)
        };
        let (sent, made) = pulled(false);
        let files: SentFiles = aimed
          .sent
          .iter()
          .map(|(path, text)| (path.as_bytes().to_vec(), vec![(first_of(text), made.node)]))
          .collect();
        assert_eq!(sent.files, files, "{what}");
        assert_eq!(
          sent.manifests,
          [(made.manifest, made.text.clone())],
          "{what}"
        );
        let twin = pulled(true).0;
        assert_eq!(sent.beside_manifests, twin.beside_manifests, "{what}");
      }
    }
  }

  /// A-997. Do: pull a changeset that edits one file and removes another, its manifest kept as a delta by whole lines
  /// over its parent's, which does not say which listed path it removed. Expect: the edited file's revision sent and
  /// nothing for the removed one, read from the whole manifest.
  #[test]
  fn a_listed_file_its_manifests_delta_does_not_write_is_looked_for_in_the_whole_manifest() {
    let edits = [("dir/c", Some("c again\n")), ("gone", None)];
    let (pulled, tip, tree) = pulled_tip(&edits, |first, _, text| Some(by_lines(first, text)));
    assert_tip_sent(&pulled, (&tip, &tree), &["dir/c"]);
    assert_eq!(pulled.by_delta, 0);
    assert!(pulled.made_whole > 0);
  }

  /// A-997. Do: pull a line of three changesets, each manifest a delta by whole lines over the one before: by its log's
  /// row, still at hand as after a push, and by the changeset store, let go. Expect: each changeset's file revision sent,
  /// linked to it, all three read from their deltas, each manifest sent as the delta it is kept as, and none rebuilt or
  /// made whole.
  #[test]
  fn a_pull_of_a_line_reads_each_changesets_files_from_its_own_delta() {
    for at_hand in [true, false] {
      let mut landed = Landed::new();
      let (first, mut tree) = landed.commit((None, &Tree::new()), &FIRST, |_| None);
      let mut line = vec![first.clone()];
      let mut sent = Vec::new();
      for text in ["one\n", "two\n", "three\n"] {
        let before = line.last().unwrap().clone();
        let edits = [("zed", Some(text))];
        let against = |text: &[u8]| Some(by_lines(&before, text));
        let (made, now) = landed.commit((Some(&before), &tree), &edits, against);
        sent.push((now["zed"], made.node));
        tree = now;
        line.push(made);
      }
      if !at_hand {
        landed.let_go();
      }
      let pulled = landed.pull(&[&first]);
      let made = &line[1..];
      let nodes: Vec<Node> = made.iter().map(|made| made.node).collect();
      let manifests: Vec<_> = made
        .iter()
        .map(|made| (made.manifest, made.text.clone()))
        .collect();
      assert_eq!(pulled.changesets, nodes);
      assert_eq!(pulled.files, [(b"zed".to_vec(), sent)]);
      assert_eq!(pulled.manifests, manifests);
      let cost = (pulled.by_delta, pulled.made_whole, pulled.rebuilt);
      assert_eq!(cost, (3, 0, 0), "at hand: {at_hand}");
    }
  }

  /// A-997. Do: pull a changeset whose manifest, still at hand, its log's row keeps as a delta over another branch's,
  /// which landed between it and its parent; and one that edits most of its tree, its delta over its parent's manifest
  /// longer than half of its own. Expect: each one's file revisions and manifest sent whole and right, its files read
  /// from no delta.
  #[test]
  fn a_manifest_at_hand_whose_delta_cannot_answer_is_read_whole() {
    let mut landed = Landed::new();
    let (first, tree) = landed.commit((None, &Tree::new()), &FIRST, |_| None);
    let side = [("zed", Some("zed on a branch\n"))];
    let (side, _) = landed.commit((Some(&first), &tree), &side, |_| None);
    let (tip, now) = landed.commit((Some(&first), &tree), &EDITS, |_| None);
    let pulled = landed.pull(&[&first, &side]);
    assert_tip_sent(&pulled, (&tip, &now), &["dir/c", "new"]);
    assert_eq!(pulled.by_delta, 0, "over another branch's");
    assert!(pulled.rebuilt > 0);

    let mut landed = Landed::new();
    let (first, tree) = landed.commit((None, &Tree::new()), &FIRST, |_| None);
    let edited = ["dir/c", "gone", "k0", "k1", "k2", "k3", "k4", "zed"];
    let edits = edited.map(|path| (path, Some("edited\n")));
    let (tip, now) = landed.commit((Some(&first), &tree), &edits, |_| None);
    let pulled = landed.pull(&[&first]);
    assert_tip_sent(&pulled, (&tip, &now), &edited);
    assert_eq!(pulled.by_delta, 0, "most of the tree");
  }

  /// Files whose lines in a manifest are 70 bytes: a hunk of a node's digits is 30 short of one of its line.
  const LONG: [&str; 8] = [
    "a/directory/most/of/a/line/0",
    "a/directory/most/of/a/line/1",
    "a/directory/most/of/a/line/2",
    "a/directory/most/of/a/line/3",
    "a/directory/most/of/a/line/4",
    "a/directory/most/of/a/line/5",
    "a/directory/most/of/a/line/6",
    "a/directory/most/of/a/line/7",
  ];

  /// A changeset of a line over a manifest of [`LONG`]: the files it moves, the bytes of the manifest its delta's one
  /// hunk rewrites, and the revision it brings to its one file; none where it moves its files back to their first.
  struct Move {
    files: Range<usize>,
    hunk: Range<usize>,
    brings: &'static [(&'static str, &'static str)],
  }

  /// The bytes of the lines of `files`.
  fn lines_of(files: &Range<usize>) -> Range<usize> {
    let line = line_len(LONG[0]);
    files.start * line..files.end * line
  }

  /// A repository of two changesets, every file of [`LONG`] at its first revision and then at its second, with the line
  /// of `moves` on it pushed as `taken` says: it, the second changeset, the line's, and the batches its manifests took.
  fn pushed_line(moves: &[Move], taken: Taken) -> (Landed, Made, Vec<Made>, usize) {
    let mut landed = Landed::new();
    let (first, firsts) = landed.commit(
      (None, &Tree::new()),
      &LONG.map(|path| (path, Some("one\n"))),
      |_| None,
    );
    let seconds = LONG.map(|path| (path, Some("two\n")));
    let (parent, mut tree) = landed.commit((Some(&first), &firsts), &seconds, |_| None);
    let mut made = vec![parent.clone()];
    let mut changes = Vec::new();
    for Move {
      files,
      hunk,
      brings,
    } in moves
    {
      let moved = &LONG[files.clone()];
      for path in moved {
        let brought = brings.iter().find(|(brought, _)| brought == path);
        tree.insert(
          path,
          brought.map_or(firsts[path], |(_, text)| first_of(text)),
        );
      }
      let mut hunks = Vec::new();
      let rewritten = delta::Hunk {
        start: u32::try_from(hunk.start).unwrap(),
        end: u32::try_from(hunk.end).unwrap(),
        data: &manifest_text(&tree)[hunk.clone()],
      };
      delta::encode_hunk(&rewritten, &mut hunks).unwrap();
      let on = made.last().unwrap().clone();
      made.push(crafted((&on, &tree), moved, brings, hunks.clone()).made);
      changes.push((tree.clone(), moved, *brings, hunks));
    }
    let line: Vec<Crafted<'_>> = made
      .iter()
      .zip(changes)
      .map(|(on, (tree, moved, brings, hunks))| crafted((on, &tree), moved, brings, hunks))
      .collect();
    let batches = landed.push(&changegroup_of(&line.iter().collect::<Vec<_>>()), taken);
    (landed, parent, made.split_off(1), batches)
  }

  /// W13.2-F2a (the confirmation of 2026-12-10, P2). Do: push a line of changesets, the first's manifest a hunk that
  /// begins or ends inside a line, so that its row keeps a longer delta than the one sent (82 bytes for 52), or a shorter
  /// one (82 for 361), and a later manifest whole by one chain and a delta by the other; in batches and a step at a time;
  /// then pull the line, its texts at hand and let go. Expect: every changeset, manifest and file revision of the line
  /// sent, the same bytes at the same cost whichever way it was pushed; and every manifest taken in two batches, the first
  /// ended where the chain was no longer the one planned.
  #[test]
  fn a_pull_of_a_line_pushed_in_batches_sends_what_the_same_line_pushed_a_step_at_a_time_sends() {
    let moved = |files: Range<usize>, brings| Move {
      hunk: lines_of(&files),
      files,
      brings,
    };
    let newline = line_len(LONG[0]) - 1;
    let longer = [
      Move {
        files: 0..1,
        hunk: newline - hex(&NULL_NODE).len()..newline,
        brings: &[(LONG[0], "changed\n")],
      },
      moved(0..7, &[]),
      moved(7..8, &[(LONG[7], "changed too\n")]),
    ];
    let shorter = [
      Move {
        files: 4..5,
        hunk: 1..lines_of(&(4..5)).end,
        brings: &[(LONG[4], "changed\n")],
      },
      moved(0..4, &[(LONG[3], "changed as well\n")]),
      moved(4..8, &[]),
      moved(0..1, &[(LONG[0], "changed too\n")]),
    ];
    for moves in [&longer[..], &shorter[..]] {
      for at_hand in [true, false] {
        let pulled = [(Taken::Stepped, 0), (Taken::Batched, 2)].map(|(taken, expected)| {
          let (mut landed, parent, line, batches) = pushed_line(moves, taken);
          assert_eq!(batches, expected, "{taken:?}");
          if !at_hand {
            landed.let_go();
          }
          let pulled = landed.pull(&[&parent]);
          let nodes: Vec<Node> = line.iter().map(|made| made.node).collect();
          let manifests: Vec<_> = line
            .iter()
            .map(|made| (made.manifest, made.text.clone()))
            .collect();
          let mut files: SentFiles = moves
            .iter()
            .zip(&nodes)
            .flat_map(|(change, link)| change.brings.iter().map(move |brought| (brought, *link)))
            .map(|((path, text), link)| (path.as_bytes().to_vec(), vec![(first_of(text), link)]))
            .collect();
          files.sort();
          assert_eq!(pulled.changesets, nodes, "{taken:?}");
          assert_eq!(pulled.manifests, manifests, "{taken:?}");
          assert_eq!(pulled.files, files, "{taken:?}");
          let cost = (pulled.by_delta, pulled.made_whole, pulled.rebuilt);
          (pulled.beside_manifests, cost)
        });
        assert_eq!(pulled[0], pulled[1], "at hand: {at_hand}");
      }
    }
  }

  /// A pushed wide-hunk whole-line manifest delta fixture over a multi-link base chain.
  struct WideManifestDeltaFixture {
    landed: Landed,
    parent: Made,
    made: Made,
    payload: Vec<u8>,
    wide_delta: Vec<u8>,
    canonical: Vec<u8>,
  }

  /// Builds a repository with a multi-link base chain and a push payload carrying a wide whole-line
  /// manifest delta distinct from `by_lines`'s canonical diff.
  fn build_wide_manifest_delta_fixture(let_go_base: bool) -> WideManifestDeltaFixture {
    let mut landed = Landed::new();
    let (first, tree) = landed.commit((None, &Tree::new()), &AIMED, |_| None);
    let (parent, mut tree) = landed.commit(
      (Some(&first), &tree),
      &[("k0", Some("parent k0\n"))],
      |text| Some(by_lines(&first, text)),
    );
    tree.insert("c", first_of("new c\n"));
    let target = manifest_text(&tree);
    let (_, canonical) = by_lines(&parent, &target);
    let written = [
      line("c", &first_of("new c\n")),
      line("d/c", &first_of("another old one\n")),
    ]
    .concat();
    let wide_delta = cut(&parent, &[(("c", 0), ("d/c", line_len("d/c")), written)]);
    assert_ne!(
      wide_delta, canonical,
      "non-vacuity: distinct from Rule 2 diff"
    );
    let pushed = crafted(
      (&parent, &tree),
      &["c"],
      &[("c", "new c\n")],
      wide_delta.clone(),
    );
    tree.insert("later", first_of("later\n"));
    let later_hunks = by_lines(&pushed.made, &manifest_text(&tree)).1;
    let later_files = [("later", "later\n")];
    let later = crafted((&pushed.made, &tree), &["later"], &later_files, later_hunks);
    let payload = changegroup_of(&[&pushed, &later]);
    let made = pushed.made;
    if let_go_base {
      landed.let_go();
    }
    WideManifestDeltaFixture {
      landed,
      parent,
      made,
      payload,
      wide_delta,
      canonical,
    }
  }

  /// Asserts that letting go of the landed texts and pulling `made` over `parent` serves the
  /// exact manifest and file revision by delta with zero rebuild.
  fn assert_wide_manifest_pull_by_delta(
    landed: &mut Landed,
    parent: &Made,
    made: &Made,
    taken: Taken,
  ) {
    landed.let_go();
    let pulled = landed.pull_of(&[made], &[parent]);
    assert_eq!(
      pulled.manifests,
      [(made.manifest, made.text.clone())],
      "{taken:?}"
    );
    assert_eq!(
      pulled.files,
      [(b"c".to_vec(), vec![(first_of("new c\n"), made.node)])],
      "{taken:?}"
    );
    assert_eq!(
      (pulled.by_delta, pulled.made_whole, pulled.rebuilt),
      (1, 0, 0),
      "{taken:?}"
    );
  }

  /// Asserts that pushing the wide whole-line delta under `taken` keeps the client's delta verbatim
  /// (Rule 1) and serves a subsequent let-go pull by delta with zero rebuild.
  fn assert_manifest_kept_as_sent_on_push(taken: Taken) {
    let mut fixture = build_wide_manifest_delta_fixture(false);
    let batches = fixture.landed.push(&fixture.payload, taken);
    assert_eq!(batches > 0, matches!(taken, Taken::Batched), "{taken:?}");
    let parent_rev = fixture
      .landed
      .index
      .rev(
        &fixture.landed.store,
        Log::Manifest,
        &fixture.parent.manifest,
      )
      .unwrap();
    let rev = fixture
      .landed
      .index
      .rev(&fixture.landed.store, Log::Manifest, &fixture.made.manifest)
      .unwrap();
    let row = fixture
      .landed
      .index
      .revision(&fixture.landed.store, Log::Manifest, rev)
      .unwrap();
    assert_eq!(row.base, parent_rev, "{taken:?}");
    assert_eq!(row.bytes, ContentId::of(&fixture.wide_delta), "{taken:?}");
    assert_eq!(
      row.stored,
      u64::try_from(fixture.wide_delta.len()).unwrap(),
      "{taken:?}"
    );
    assert_wide_manifest_pull_by_delta(&mut fixture.landed, &fixture.parent, &fixture.made, taken);
  }

  /// Asserts that pushing stepped with the base manifest let go (`Base::Asked`) falls back to
  /// Rule 2 (`canonical` diff) and still serves exact pulls.
  fn assert_manifest_falls_back_to_rule2_when_base_let_go() {
    let mut fixture = build_wide_manifest_delta_fixture(true);
    let batches = fixture.landed.push(&fixture.payload, Taken::Stepped);
    assert_eq!(batches, 0);
    let parent_rev = fixture
      .landed
      .index
      .rev(
        &fixture.landed.store,
        Log::Manifest,
        &fixture.parent.manifest,
      )
      .unwrap();
    let rev = fixture
      .landed
      .index
      .rev(&fixture.landed.store, Log::Manifest, &fixture.made.manifest)
      .unwrap();
    let row = fixture
      .landed
      .index
      .revision(&fixture.landed.store, Log::Manifest, rev)
      .unwrap();
    assert_eq!(row.base, parent_rev, "Base::Asked falls back to Rule 2");
    assert_ne!(row.bytes, ContentId::of(&fixture.wide_delta));
    assert_eq!(row.bytes, ContentId::of(&fixture.canonical));
    fixture.landed.let_go();
    let pulled = fixture.landed.pull_of(&[&fixture.made], &[&fixture.parent]);
    assert_eq!(
      pulled.manifests,
      [(fixture.made.manifest, fixture.made.text.clone())]
    );
    assert_eq!(
      pulled.files,
      [(
        b"c".to_vec(),
        vec![(first_of("new c\n"), fixture.made.node)]
      )]
    );
  }

  /// A-997 (non-vacuity for streaming Rule 1). Do: push a valid whole-line manifest delta whose
  /// hunk spans an unchanged neighbour line alongside the edited line (distinct from `manifest_diff`
  /// output) over a multi-link delta base chain, stepped and batched, and also stepped with its
  /// base let go (`Base::Asked`). Expect: when the base is at hand, both stepped and batched take
  /// Rule 1 (`as_sent`, zero diffing), storing the client's delta verbatim so a later let-go pull
  /// reads it by delta with zero rebuild; when the base was let go, stepped falls back to Rule 2
  /// (`Diffing`, canonical diff) and still serves exact pulls.
  #[test]
  fn a_streamed_whole_line_manifest_delta_is_kept_as_sent() {
    for taken in [Taken::Stepped, Taken::Batched] {
      assert_manifest_kept_as_sent_on_push(taken);
    }
    assert_manifest_falls_back_to_rule2_when_base_let_go();
  }
}
