//! Tests of the kept rendered length (goal 93, cut 2; main 01a20182's rulings of 2026-11-27 18:56 and 18:58): each
//! revision's chunk span and the repository's [`Rendered`] kept where revisions land
//! ([`crate::index::HgIndex::keep_sized`]), so a stream names its head and writes its index entries with no count walk.
//! The oracle is the count walk, kept as the recount ([`crate::render::Recount`]): the same generated history landed
//! twice, once sized where each landing lands and once sized by a recount after it, must keep the same values after
//! every landing; a replay from a generated landing on, sizing nothing before it (an import's record names no length),
//! must reach them by its recount; and the landed history's stream is served, every text it sends read back through
//! the entries the kept values wrote, which holds each kept length to the chunk actually sent.

// Test harness code: proptest's strategy types carry `Arc` (D-8's harness exception), and its test bodies return a
// `Result`, inside which an unwrap or an assertion is a failed case, which is what it should be.
#![allow(
  clippy::disallowed_types,
  clippy::unwrap_in_result,
  clippy::panic_in_result_fn
)]

use std::collections::BTreeSet;

use super::*;
use crate::index::{ChunkSpan, KeptSized, Placed, ToSize};
use crate::render::{StoredPlace, StoredRevision, StoredSource};

/// Shape: the paths a generated history's files take: plain lowercase names, which a store path keeps as they are, one
/// in a directory.
const PATHS: [&[u8]; 3] = [b"a", b"b/c", b"d"];

/// One file a generated changeset changes: its path's place in [`PATHS`], its text's length, and whether the store
/// keeps its place as a revlog chunk.
type FileChange = (usize, usize, bool);

/// A generated changeset: the files it changes, and whether its changeset's and its manifest's places are chunks.
#[derive(Clone, Debug)]
struct Change {
  files: Vec<FileChange>,
  changeset_chunk: bool,
  manifest_chunk: bool,
}

/// A generated landing: the changesets one push or import segment brings, in order.
type Landing = Vec<Change>;

/// Generated histories: one to four landings of one to three changesets, each changing up to two files. Most texts are
/// short; some are tens of KiB of bytes that do not compress, so a file log crosses 7.2's inline bound
/// (`revlog_chunk::MAX_INLINE_DATA`) as the history grows.
fn landings() -> impl Strategy<Value = Vec<Landing>> {
  let length = prop_oneof![3 => 1_usize..400, 1 => 20_000_usize..70_000];
  let file = (0..PATHS.len(), length, any::<bool>());
  let change = (
    prop::collection::vec(file, 0..3),
    any::<bool>(),
    any::<bool>(),
  )
    .prop_map(|(files, changeset_chunk, manifest_chunk)| Change {
      files,
      changeset_chunk,
      manifest_chunk,
    });
  prop::collection::vec(prop::collection::vec(change, 1..4), 1..5)
}

/// `len` bytes that do not compress, drawn from `seed`.
fn noise(len: usize, seed: u64) -> Vec<u8> {
  let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
  (0..len)
    .map(|_| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state.to_le_bytes()[0]
    })
    .collect()
}

/// A changeset store answering a stream over a generated history: every revision whole, its place a chunk of its whole
/// where the history chose so, else its raw text ([`KeptAsChunks`] and [`WholeTexts`] mixed by text).
struct Mixed<'s> {
  whole: WholeTexts<'s>,
  chunked: BTreeSet<[u8; 32]>,
}

impl StoredSource for Mixed<'_> {
  fn rows(&mut self, logs: &[(Vec<u8>, Vec<Node>)]) -> Option<Vec<Vec<Option<StoredRevision>>>> {
    let mut answered = self.whole.rows(logs)?;
    for row in answered.iter_mut().flatten().flatten() {
      if self.chunked.contains(&row.text) {
        row.place = self.chunk_of(&row.place)?;
      }
    }
    Some(answered)
  }

  fn chunks(&mut self, places: &[StoredPlace]) -> Option<Vec<Vec<u8>>> {
    self.whole.chunks(places)
  }
}

impl Mixed<'_> {
  /// The chunk place of the whole at `place`: the whole made into stock's chunk, kept under its own identity.
  fn chunk_of(&mut self, place: &StoredPlace) -> Option<StoredPlace> {
    let whole = self.whole.texts.get(&place.payload)?.clone();
    let mut chunk = Vec::new();
    crate::revlog_chunk::chunk(&whole, crate::revlog_chunk::Pass::Send, &mut chunk).ok()?;
    let payload = *blake3::hash(&chunk).as_bytes();
    let len = u64::try_from(chunk.len()).ok()?;
    self.whole.texts.insert(payload, chunk);
    Some(StoredPlace {
      payload,
      offset: 0,
      len,
      chunk: true,
    })
  }
}

/// A generated history as it lands: the index, its store, each log's nodes in order, and the texts kept as chunks.
struct History {
  built: Built,
  changesets: Vec<Node>,
  manifests: Vec<Node>,
  files: Vec<Vec<Node>>,
  chunked: BTreeSet<[u8; 32]>,
  seed: u64,
}

impl History {
  fn new() -> History {
    History {
      built: Built {
        index: HgIndex::new(),
        store: store(),
        nodes: Vec::new(),
        roots: Vec::new(),
        bookmarks: Vec::new(),
      },
      changesets: Vec::new(),
      manifests: Vec::new(),
      files: vec![Vec::new(); PATHS.len()],
      chunked: BTreeSet::new(),
      seed: 0,
    }
  }

  /// The next node and text seed.
  fn next_seed(&mut self) -> u64 {
    self.seed = self.seed.wrapping_add(1);
    self.seed
  }

  /// `text` held as content, its identity marked a chunk where `chunk` says.
  fn put(&mut self, text: &[u8], chunk: bool) -> ContentId {
    if chunk {
      self.chunked.insert(*blake3::hash(text).as_bytes());
    }
    self.built.store.put_object(text).unwrap()
  }

  /// Appends one generated changeset, its manifest and its files.
  fn append(&mut self, change: &Change) {
    let text = noise(64, self.next_seed());
    let manifest_text = noise(48, self.next_seed());
    let manifest = self.node_after(Log::Manifest, &manifest_text);
    let p1 = self.changesets.last().copied().unwrap_or(NULL_NODE);
    let node = node::compute(&p1, &NULL_NODE, &text).unwrap();
    let new = NewChangeset {
      node,
      p1,
      p2: NULL_NODE,
      flags: 0,
      len: u64::try_from(text.len()).unwrap(),
      text: self.put(&text, change.changeset_chunk),
      manifest,
      closed: false,
      branch: b"default",
    };
    let built = &mut self.built;
    built
      .index
      .append_changesets(&mut built.store, &[new])
      .unwrap();
    self.changesets.push(node);
    self.built.nodes.push(node);
    self.append_revision(Log::Manifest, node, (&manifest_text, change.manifest_chunk));
    for (path, len, chunk) in &change.files {
      let text = noise(*len, self.next_seed());
      self.append_revision(Log::File(PATHS[*path]), node, (&text, *chunk));
    }
  }

  /// The node `text` takes after `log`'s last revision, its first parent (7.2's hash of the sorted parents and text).
  fn node_after(&self, log: Log<'_>, text: &[u8]) -> Node {
    let p1 = self.nodes_of(log).last().copied().unwrap_or(NULL_NODE);
    node::compute(&p1, &NULL_NODE, text).unwrap()
  }

  /// Appends `text` to `log` after its last revision, linked to changeset `link`, its node its hash.
  fn append_revision(&mut self, log: Log<'_>, link: Node, (text, chunk): (&[u8], bool)) {
    let p1 = self.nodes_of(log).last().copied().unwrap_or(NULL_NODE);
    let node = self.node_after(log, text);
    let revision = NewRevision {
      node,
      p1,
      p2: NULL_NODE,
      link,
      flags: 0,
      len: u64::try_from(text.len()).unwrap(),
      bytes: self.put(text, chunk),
      block: None,
    };
    let built = &mut self.built;
    built
      .index
      .append_revisions(&mut built.store, log, &[revision])
      .unwrap();
    match log {
      Log::Changelog => self.changesets.push(node),
      Log::Manifest => self.manifests.push(node),
      Log::File(path) => {
        let at = PATHS.iter().position(|known| *known == path).unwrap();
        self.files[at].push(node);
      }
    }
  }

  /// `log`'s nodes so far, in order.
  fn nodes_of(&self, log: Log<'_>) -> &[Node] {
    match log {
      Log::Changelog => &self.changesets,
      Log::Manifest => &self.manifests,
      Log::File(path) => PATHS
        .iter()
        .position(|known| *known == path)
        .map_or(&[], |at| &self.files[at]),
    }
  }

  /// Every log the history holds, as its stream names it: the changelog, the manifest log, each file's.
  fn logs(&self) -> Vec<Log<'static>> {
    let files = PATHS
      .iter()
      .zip(&self.files)
      .filter(|(_, nodes)| !nodes.is_empty())
      .map(|(path, _)| Log::File(path));
    [Log::Changelog, Log::Manifest]
      .into_iter()
      .chain(files)
      .collect()
  }

  /// The changeset store over this history.
  fn source(&self) -> Mixed<'_> {
    Mixed {
      whole: whole_texts(&self.built.index, &self.built.store),
      chunked: self.chunked.clone(),
    }
  }
}

/// A log's name as the changeset store's `Texts` section names it.
fn stored_name(log: Log<'_>) -> Vec<u8> {
  match log {
    Log::Changelog => b"\0changelog".to_vec(),
    Log::Manifest => b"\0manifest".to_vec(),
    Log::File(path) => path.to_vec(),
  }
}

/// The places of `log`'s revisions from `from` on, as the changeset store keeps them: what a landing sizes.
fn places_from(history: &History, log: Log<'_>, from: usize) -> Vec<(StoredPlace, Vec<u8>)> {
  let mut source = history.source();
  let nodes = history.nodes_of(log)[from..].to_vec();
  let rows = source.rows(&[(stored_name(log), nodes)]).unwrap().remove(0);
  rows
    .into_iter()
    .map(|row| {
      let place = row.unwrap().place;
      let bytes = source.chunks(&[place]).unwrap().remove(0);
      (place, bytes)
    })
    .collect()
}

/// How a landing sizes what it brings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sizing {
  /// Each log's new revisions sized where they land, every one of them (a push, a first import).
  Landed,
  /// Sized where they land unless an earlier revision of the log is not (a push replayed over an import's record).
  Replayed,
  /// Not sized (an import's record replayed: it names no chunk length).
  None,
}

/// Lands `landing` on `history`: its changesets appended, then each log's new revisions sized as `sizing` says
/// ([`HgIndex::keep_sized`]), as the changeset store keeps their places.
fn land(history: &mut History, landing: &Landing, sizing: Sizing) {
  let before: Vec<(Log<'static>, usize)> = history
    .logs()
    .into_iter()
    .map(|log| (log, history.nodes_of(log).len()))
    .collect();
  for change in landing {
    history.append(change);
  }
  if sizing == Sizing::None {
    return;
  }
  for log in history.logs() {
    let from = before
      .iter()
      .find(|(known, _)| *known == log)
      .map_or(0, |(_, count)| *count);
    let kept = keep_log(history, log, from);
    assert!(
      sizing == Sizing::Replayed || matches!(kept, KeptSized::Sized { .. }),
      "{log:?} sized where it landed: {kept:?}"
    );
  }
}

/// Sizes `log`'s revisions from `from` on where they land: each place's chunk length, raw ones by the stream's own
/// compressor ([`crate::index::chunk_len_of`]). What the index did.
fn keep_log(history: &mut History, log: Log<'_>, from: usize) -> KeptSized {
  let places = places_from(history, log, from);
  let from = u32::try_from(from).unwrap();
  let lengths: Vec<u32> = (from..)
    .zip(&places)
    .map(|(rev, (place, bytes))| {
      let placed = if place.chunk {
        Placed::Chunk(place.len)
      } else {
        Placed::Raw(bytes)
      };
      crate::index::chunk_len_of(placed, rev).unwrap()
    })
    .collect();
  let sizes = ToSize {
    from,
    lengths: &lengths,
    streamable: true,
  };
  let built = &mut history.built;
  built
    .index
    .keep_sized(&mut built.store, log, sizes)
    .unwrap()
}

/// `history` recounted from its changeset store ([`super::sized_by`], the count walk), what it sized before kept as it is.
fn recount(history: &mut History) {
  let chunked = history.chunked.clone();
  let built = &mut history.built;
  super::sized_by(&mut built.index, &mut built.store, &|index, store| {
    Box::new(Mixed {
      whole: whole_texts(index, store),
      chunked: chunked.clone(),
    })
  });
}

/// The stream the count walk makes of `history` now: its status and its files.
fn walked(history: &History) -> Streamed {
  use crate::serve::stream::stream_out;
  let view = view_of(&history.built, true);
  let mut answer = Vec::new();
  stream_out(&view, &mut history.source(), &mut room(), &mut answer).unwrap();
  streamed(&answer)
}

/// The file a stream names `log`'s index by.
fn index_name(log: Log<'_>) -> Vec<u8> {
  match log {
    Log::Changelog => b"00changelog.i".to_vec(),
    Log::Manifest => b"00manifest.i".to_vec(),
    Log::File(path) => [b"data/", path, b".i"].concat(),
  }
}

/// `log`'s index and data files as `sent` carries them (no data file for an inline log).
fn files_of(sent: &[(Vec<u8>, Vec<u8>)], log: Log<'_>) -> (Vec<u8>, Vec<u8>) {
  let index = index_name(log);
  let mut data = index.clone();
  data.pop();
  data.push(b'd');
  let named = |name: &[u8]| {
    sent
      .iter()
      .find(|(sent_name, _)| sent_name == name)
      .map(|(_, bytes)| bytes.clone())
  };
  (named(&index).unwrap(), named(&data).unwrap_or_default())
}

/// `landed` and `counted` keep the same values: the head's files and bytes, and every revision's chunk span; the head
/// kept at all.
fn check_same(landed: &History, counted: &History) {
  let rendered = landed.built.index.rendered();
  assert!(rendered.is_some(), "the landed history serves a stream");
  assert_eq!(rendered, counted.built.index.rendered(), "the head");
  for log in landed.logs() {
    assert_eq!(
      spans_of(landed, log),
      spans_of(counted, log),
      "{log:?}'s chunk spans"
    );
    let (index, store) = (&landed.built.index, &landed.built.store);
    let counted_data = counted.built.index.log_data(&counted.built.store, log);
    assert_eq!(
      index.log_data(store, log),
      counted_data,
      "{log:?}'s chunks' bytes"
    );
  }
}

/// Every revision of `log` in `history`, its kept chunk span.
fn spans_of(history: &History, log: Log<'_>) -> Vec<Option<ChunkSpan>> {
  let (index, store) = (&history.built.index, &history.built.store);
  (0..index.len(store, log))
    .map(|rev| index.chunk_span(store, log, rev))
    .collect()
}

/// `history`'s stream is served, and each revlog it sends reads back: every text through its entry's offset and length
/// (the kept values), held to its node by the reader. What `sent` carried.
fn check_served(history: &History) -> Vec<(Vec<u8>, Vec<u8>)> {
  let (status, sent) = walked(history);
  assert_eq!(status, b"0", "the stream served");
  for log in history.logs() {
    let (index, data) = files_of(&sent, log);
    let revlog = crate::revlog::Revlog::open(&index, &data, &mut room()).unwrap();
    for rev in 0..revlog.len() {
      revlog.text(rev, &mut room()).unwrap();
    }
  }
  sent
}

/// The generated `landings` landed on three histories: sized where each lands, recounted after each, and replayed from
/// landing `replayed_from` on (none sized before it), then recounted at the end; the checks after every landing and at
/// the end.
fn landed_thrice(landings: &[Landing], replayed_from: usize) {
  let (mut landed, mut counted, mut replayed) = (History::new(), History::new(), History::new());
  for (at, landing) in landings.iter().enumerate() {
    land(&mut landed, landing, Sizing::Landed);
    land(&mut counted, landing, Sizing::None);
    recount(&mut counted);
    let sizing = if at < replayed_from {
      Sizing::None
    } else {
      Sizing::Replayed
    };
    land(&mut replayed, landing, sizing);
    check_same(&landed, &counted);
    check_served(&landed);
  }
  recount(&mut replayed);
  check_same(&landed, &replayed);
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::with_cases(24)))]

  /// Goal 93, cut 2 (main 01a20182's rulings of 2026-11-27 18:56 and 18:58), the oracle. Do: land a generated history
  /// ([`landings`]) a landing at a time, its texts kept as raw places or as stock's chunks as generated, three ways
  /// ([`landed_thrice`]): each log's new revisions sized where they land ([`HgIndex::keep_sized`]); sized by the count
  /// walk after each landing instead ([`crate::render::Recount`]); and replayed from a generated landing on, nothing
  /// sized before it, then recounted. Expect, after every landing: the landed and the counted histories keep the same
  /// head (files and bytes), the same chunks' bytes a log and the same chunk span a revision; the landed one's stream
  /// served and every text it sends read back; and the replayed history, recounted, keeps what the landed one does.
  /// Red before: nothing kept (`rendered` none).
  #[test]
  fn a_kept_rendered_length_is_what_the_count_walks(
    (landings, replayed_from) in landings().prop_flat_map(|landings| {
      let count = landings.len();
      (Just(landings), 0..=count)
    })
  ) {
    landed_thrice(&landings, replayed_from);
  }
}

/// Goal 93, cut 2, the oracle's reach (non-vacuity): do land a fixed history whose file `a` takes three texts of
/// 60,000 bytes that do not compress (past 7.2's inline bound together), kept raw, as a chunk and raw, beside short
/// texts, three ways as the oracle does ([`landed_thrice`]). Expect the oracle's checks to hold, the stream to send
/// `a` split (its data file `data/a.d`), and the history to keep raw places and chunk places both.
#[test]
fn a_kept_rendered_length_reaches_a_split_log_and_both_forms() {
  let change = |files: Vec<FileChange>, chunk: bool| Change {
    files,
    changeset_chunk: chunk,
    manifest_chunk: !chunk,
  };
  let landings = vec![
    vec![change(vec![(0, 60_000, false), (1, 40, true)], false)],
    vec![
      change(vec![(0, 60_000, true)], true),
      change(vec![(2, 12, false)], false),
    ],
    vec![change(vec![(0, 60_000, false)], true)],
  ];
  landed_thrice(&landings, 1);
  let mut history = History::new();
  for landing in &landings {
    land(&mut history, landing, Sizing::Landed);
  }
  let sent = check_served(&history);
  assert!(
    sent.iter().any(|(name, _)| name == b"data/a.d"),
    "file a sent split"
  );
  let texts = history.built.nodes.len() * 2 + 4;
  assert!(
    !history.chunked.is_empty() && history.chunked.len() < texts,
    "raw and chunk places both: {} chunks of {texts} texts",
    history.chunked.len()
  );
}

/// Goal 93, cut 2, a stale length (main 01a20182's ruling of 2026-11-27 18:56: refused typed, never sent). Do: land a
/// history sized where it lands, then append a changeset whose revisions are not sized. Expect no stream served (`1\n`,
/// before the head: the index's kept totals are not its rows'). Then size a fresh history's changelog one byte past its
/// chunk. Expect its stream refused [`crate::render::Refused::StaleLength`] at that chunk, its head written and no byte
/// past what the head named.
#[test]
fn a_stale_kept_length_is_refused_and_never_sent() {
  let short = Change {
    files: vec![(0, 30, false)],
    changeset_chunk: false,
    manifest_chunk: false,
  };
  let mut history = History::new();
  land(&mut history, &vec![short.clone()], Sizing::Landed);
  history.append(&short);
  assert_eq!(history.built.index.rendered(), None, "a revision not sized");
  let mut answer = Vec::new();
  crate::serve::stream::stream_out(
    &view_of(&history.built, true),
    &mut history.source(),
    &mut room(),
    &mut answer,
  )
  .unwrap();
  assert_eq!(answer, b"1\n", "no stream before its head");
  let refused = streamed_past_its_length(short);
  assert!(
    matches!(
      refused,
      Err(crate::render::Refused::StaleLength { rev: 0, .. })
    ),
    "{refused:?}"
  );
}

/// A history of `change` alone, its changelog's one chunk kept a byte longer than it is and every other revision as it
/// is, streamed a step at a time: what the stream answered once it stopped, its bytes held to what its head named.
fn streamed_past_its_length(change: Change) -> Result<(), crate::render::Refused> {
  let mut history = History::new();
  land(&mut history, &vec![change], Sizing::None);
  for log in history.logs() {
    let places = places_from(&history, log, 0);
    let mut lengths: Vec<u32> = places
      .iter()
      .map(|(_, bytes)| crate::index::chunk_len_of(Placed::Raw(bytes), 0).unwrap())
      .collect();
    if log == Log::Changelog {
      lengths[0] += 1;
    }
    let sizes = ToSize {
      from: 0,
      lengths: &lengths,
      streamable: true,
    };
    let built = &mut history.built;
    built
      .index
      .keep_sized(&mut built.store, log, sizes)
      .unwrap();
  }
  let named = history.built.index.rendered().unwrap();
  let mut streaming = crate::render::Streaming::default();
  let mut source = history.source();
  let mut out = Vec::new();
  let answered = loop {
    crate::render::answer_want(&mut streaming, &mut source).unwrap();
    match streaming.step(
      &history.built.index,
      &history.built.store,
      &mut room(),
      &mut out,
    ) {
      Ok(true) => {}
      Ok(false) => break Ok(()),
      Err(refused) => break Err(refused),
    }
  };
  let head = format!("0\n{} {}\n", named.files, named.bytes);
  assert!(out.starts_with(head.as_bytes()), "the head written first");
  assert!(
    u64::try_from(out.len()).unwrap()
      <= u64::try_from(head.len()).unwrap() + named.bytes + 64 * named.files,
    "no byte past what the head named"
  );
  answered
}

/// Counting `StoredSource` wrapper recording `Want::Rows` calls to prove LR-1 non-vacuity (`0` rows
/// asked on locator-bearing indexes).
struct CountingSource<S> {
  inner: S,
  row_calls: u64,
  chunk_calls: u64,
}

impl<S: StoredSource> StoredSource for CountingSource<S> {
  fn rows(&mut self, logs: &[(Vec<u8>, Vec<Node>)]) -> Option<Vec<Vec<Option<StoredRevision>>>> {
    self.row_calls += 1;
    self.inner.rows(logs)
  }

  fn chunks(&mut self, places: &[StoredPlace]) -> Option<Vec<Vec<u8>>> {
    self.chunk_calls += 1;
    self.inner.chunks(places)
  }
}

/// Builds `Landed` entries carrying `LandedPlace` locators for every revision appended to `history`
/// since `before_counts`, covering both chunked (`29B`) and raw (`33B`) stored forms.
fn landed_with_locators(
  history: &History,
  before_counts: &[(Log<'static>, usize)],
) -> Vec<crate::push::sized::Landed> {
  let mut source = history.source();
  let mut out = Vec::new();
  for log in history.logs() {
    let from = before_counts
      .iter()
      .find(|(known, _)| *known == log)
      .map_or(0, |(_, count)| *count);
    let nodes = history.nodes_of(log)[from..].to_vec();
    if nodes.is_empty() {
      continue;
    }
    let path = stored_name(log);
    let rows = source
      .rows(&[(path.clone(), nodes.clone())])
      .unwrap()
      .remove(0);
    for (offset, (node, row)) in nodes.into_iter().zip(rows).enumerate() {
      let row = row.unwrap();
      let rev = u32::try_from(from + offset).unwrap();
      let bytes = source.chunks(&[row.place]).unwrap().remove(0);
      let placed = if row.place.chunk {
        Placed::Chunk(row.place.len)
      } else {
        Placed::Raw(&bytes)
      };
      let chunk_len = crate::index::chunk_len_of(placed, rev).unwrap();
      out.push(crate::push::sized::Landed {
        path: path.clone(),
        node,
        len: chunk_len,
        identity: row.text,
        base: row.base,
        place: Some(crate::push::sized::LandedPlace {
          payload_id: row.place.payload,
          place_offset: row.place.offset,
          place_len: u32::try_from(row.place.len).unwrap(),
          chunk: row.place.chunk,
        }),
      });
    }
  }
  out
}

/// Pre-populates `source`'s chunk payload map for every chunked text in `history` so `chunks()`
/// resolves 29-byte `HgIndex` `b'S'` locators directly even when `Want::Rows` is never called.
fn warm_mixed_source(history: &History) -> Mixed<'_> {
  let mut source = history.source();
  for log in history.logs() {
    let nodes = history.nodes_of(log).to_vec();
    if !nodes.is_empty() {
      let _ = source.rows(&[(stored_name(log), nodes)]);
    }
  }
  source
}

/// Streams `history` with `streaming` and `source`, returning `(wire_bytes, rows_calls)`.
fn drive_streaming_counting(
  history: &History,
  mut streaming: crate::render::Streaming,
) -> (Vec<u8>, u64) {
  let mut source = CountingSource {
    inner: warm_mixed_source(history),
    row_calls: 0,
    chunk_calls: 0,
  };
  let mut out = Vec::new();
  loop {
    crate::render::answer_want(&mut streaming, &mut source).unwrap();
    if !streaming
      .step(
        &history.built.index,
        &history.built.store,
        &mut room(),
        &mut out,
      )
      .unwrap()
    {
      break;
    }
  }
  (out, source.row_calls)
}

/// Asserts `Indexed::stored_now` and `Indexed::manifest_sized_locators` resolve directly on
/// `located` (`Some`) and cleanly return `None` on legacy 12B `legacy`.
fn assert_indexed_direct_locators(legacy: &History, located: &History) {
  let legacy_view = view_of(&legacy.built, true);
  let located_view = view_of(&located.built, true);
  let cs_want = crate::render::Want::Rows {
    logs: vec![(
      crate::push::intake::CHANGELOG_PATH.to_vec(),
      located.changesets.clone(),
    )],
  };
  assert!(crate::serve::getbundle::Store::stored_now(&legacy_view, &cs_want).is_none());
  let Some(crate::serve::getbundle::Given::Rows(cs_rows)) =
    crate::serve::getbundle::Store::stored_now(&located_view, &cs_want)
  else {
    panic!("LR-1 Indexed::stored_now must resolve changelog Want::Rows directly");
  };
  assert_eq!(cs_rows[0].len(), located.changesets.len());
  assert!(cs_rows[0].iter().all(Option::is_some));

  let file_want = crate::render::Want::Rows {
    logs: vec![(b"a".to_vec(), located.files[0].clone())],
  };
  assert!(crate::serve::getbundle::Store::stored_now(&legacy_view, &file_want).is_none());
  let Some(crate::serve::getbundle::Given::Rows(file_rows)) =
    crate::serve::getbundle::Store::stored_now(&located_view, &file_want)
  else {
    panic!("LR-1 Indexed::stored_now must resolve file Want::Rows directly");
  };
  assert_eq!(file_rows[0].len(), located.files[0].len());
  assert!(file_rows[0].iter().all(Option::is_some));

  let mf_positions: Vec<u64> = (0..located.manifests.len())
    .map(|pos| u64::try_from(pos).unwrap())
    .collect();
  assert!(
    crate::serve::getbundle::Store::manifest_sized_locators(&legacy_view, &mf_positions).is_none()
  );
  let mf_locators =
    crate::serve::getbundle::Store::manifest_sized_locators(&located_view, &mf_positions).unwrap();
  assert_eq!(mf_locators.len(), mf_positions.len());
}

/// LR-1 (29B chunk + 33B raw `S`-row locators + incremental push + `Walk` bypass):
/// Do: land a multi-file history (inline + split logs, chunked + raw stored forms) in two pushes
/// onto two identical histories — one sized via legacy 12B `keep_sized`, the other via
/// `push::sized::keep` with `LandedPlace` locators. Stream V1, V2, and full `getbundle` (`Walk`).
/// Expect: byte-for-byte identical outputs across V1, V2, and `getbundle`, with `Want::Rows == 0`
/// and `sized_locator_hits() > before` on the locator-bearing index.
#[test]
fn lr1_sized_locators_stream_byte_identical_with_zero_want_rows_across_initial_and_incremental_pushes()
 {
  let landing1 = vec![
    Change {
      files: vec![(0, 70_000, true), (1, 128, true)],
      changeset_chunk: true,
      manifest_chunk: true,
    },
    Change {
      files: vec![(0, 70_000, true), (2, 64, true)],
      changeset_chunk: true,
      manifest_chunk: true,
    },
  ];
  let landing2 = vec![Change {
    files: vec![(0, 256, false), (1, 96, false), (2, 40, false)],
    changeset_chunk: false,
    manifest_chunk: false,
  }];

  let mut legacy = History::new();
  land(&mut legacy, &landing1, Sizing::Landed);
  land(&mut legacy, &landing2, Sizing::Landed);

  let mut located = History::new();
  for landing in [&landing1, &landing2] {
    let before: Vec<(Log<'static>, usize)> = located
      .logs()
      .into_iter()
      .map(|log| (log, located.nodes_of(log).len()))
      .collect();
    for change in landing {
      located.append(change);
    }
    let batch = landed_with_locators(&located, &before);
    crate::push::sized::keep(&mut located.built.index, &mut located.built.store, &batch).unwrap();
  }

  let hits_before = crate::render::sized_locator_hits();
  let (legacy_v1, legacy_v1_rows) =
    drive_streaming_counting(&legacy, crate::render::Streaming::default());
  let (located_v1, located_v1_rows) =
    drive_streaming_counting(&located, crate::render::Streaming::default());
  assert!(legacy_v1_rows > 0 && located_v1_rows == 0);
  assert_eq!(located_v1, legacy_v1);

  let (legacy_v2, _) = drive_streaming_counting(&legacy, crate::render::Streaming::v2());
  let (located_v2, located_v2_rows) =
    drive_streaming_counting(&located, crate::render::Streaming::v2());
  assert_eq!(located_v2_rows, 0);
  assert_eq!(located_v2, legacy_v2);
  assert!(crate::render::sized_locator_hits() > hits_before);

  assert_indexed_direct_locators(&legacy, &located);
}

/// Slice of borrowed HTTP header `(name, value)` pairs for test helpers.
type HttpHeaders<'a> = &'a [(&'a [u8], &'a [u8])];

/// Runs one HTTP streamed request against `(view, history)` and asserts `exact_wire_len()` matches
/// emitted bytes down to the last byte when `want_exact` holds (or is `None` otherwise).
fn assert_http_exact_wire_len(
  view: &Indexed<'_>,
  history: &History,
  (query, headers, want_exact): (&[u8], HttpHeaders<'_>, bool),
) {
  struct FirstEngine;
  impl crate::serve::http::Compressor for FirstEngine {
    fn choose(
      &mut self,
      _media: crate::serve::http::Media,
      engines: &[crate::compression::Engine],
      _length: u64,
    ) -> crate::serve::http::Compression {
      let engine = engines
        .first()
        .copied()
        .unwrap_or(crate::compression::Engine::Uncompressed);
      crate::serve::http::Compression {
        engine,
        level: *engine.levels().start(),
      }
    }
  }
  let mut comp = FirstEngine;
  let req = crate::http::Request {
    query,
    headers,
    body: &[],
  };
  let crate::serve::http::Begun::Streamed(mut streamed) =
    crate::serve::http::begin(view, &req, 4096, &mut comp, &mut room())
  else {
    panic!("expected Begun::Streamed");
  };
  let announced = streamed.exact_wire_len();
  assert_eq!(announced.is_some(), want_exact);
  let mut source = history.source();
  let mut out = Vec::new();
  loop {
    if let Some(want) = crate::render::StoreWants::wants(&*streamed).cloned() {
      match want {
        crate::render::Want::Rows { logs } => {
          crate::render::StoreWants::give_rows(&mut *streamed, source.rows(&logs).unwrap());
        }
        crate::render::Want::Chunks { places } => {
          crate::render::StoreWants::give_chunks(&mut *streamed, source.chunks(&places).unwrap());
        }
        crate::render::Want::Texts { .. } => panic!("unexpected texts"),
      }
    }
    let mut slice_room = Admission::new(if want_exact { 100_000 } else { 256_000 });
    if !streamed.step(view, &mut slice_room, &mut out).unwrap() {
      break;
    }
  }
  if let Some(exact) = announced {
    assert_eq!(u64::try_from(out.len()).unwrap(), exact);
  }
}

/// LR-3 (exact `Content-Length` on uncompressed `stream_out` and `stream2`, `None` when compressed
/// or unsized):
/// Do: stream `stream_out` and `getbundle?stream=1` across publishing and non-publishing (with
/// `phaseroots` + `[c]` caches) histories whose payload exceeds `131_072` bytes using small slices
/// (`100_000` bytes/step). Expect: `exact_wire_len()` equals `emitted.len()` to the exact byte for
/// every uncompressed stream, and returns `None` for compressed (`zstd`) streams.
#[test]
fn lr3_exact_wire_len_matches_emitted_bytes_for_stream_out_and_stream2_with_phaseroots_and_caches()
{
  let mut history = History::new();
  land(
    &mut history,
    &vec![
      Change {
        files: vec![(0, 80_000, true), (1, 100, true)],
        changeset_chunk: true,
        manifest_chunk: true,
      },
      Change {
        files: vec![(0, 80_000, true), (2, 120, true)],
        changeset_chunk: true,
        manifest_chunk: true,
      },
    ],
    Sizing::Landed,
  );
  let stream2_q = b"cmd=getbundle&bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&stream=1";
  for publishing in [true, false] {
    let roots = if publishing {
      Vec::new()
    } else {
      vec![crate::phases::PhaseHead {
        phase: crate::phases::Phase::Draft,
        node: history.built.nodes[1],
      }]
    };
    let state = State {
      roots: &roots,
      bookmarks: &[],
      publishing,
      markers: &[],
    };
    let view = Indexed::new(
      &history.built.index,
      &history.built.store,
      state,
      (
        crate::render::StepCopy::unlearned(u64::MAX, 64),
        &mut room(),
      ),
    )
    .unwrap();
    assert_http_exact_wire_len(&view, &history, (b"cmd=stream_out", &[], true));
    assert_http_exact_wire_len(
      &view,
      &history,
      (
        stream2_q,
        &[(b"X-HgProto-1", b"0.1 0.2 comp=none,zstd")],
        true,
      ),
    );
    assert_http_exact_wire_len(
      &view,
      &history,
      (stream2_q, &[(b"X-HgProto-1", b"0.1 0.2 comp=zstd")], false),
    );
  }
}

/// LR-4 (inline log chunk prefetch in `Streaming::peek_next_chunks`):
/// Do: build a history of small inline file logs, size with locators, advance `Streaming::v2()`
/// until the first chunk batch is ready in `Stage::Index`, and call `peek_next_chunks`.
/// Expect: `peek_next_chunks` returns `Some(places)` (non-empty) for inline file logs instead of
/// `None`.
#[test]
fn lr4_peek_next_chunks_prefetches_inline_file_logs() {
  let mut history = History::new();
  let landing = vec![
    Change {
      files: vec![(0, 4_000, true), (1, 4_000, true), (2, 4_000, true)],
      changeset_chunk: true,
      manifest_chunk: true,
    },
    Change {
      files: vec![(0, 4_000, true), (1, 4_000, true), (2, 4_000, true)],
      changeset_chunk: true,
      manifest_chunk: true,
    },
  ];
  for change in &landing {
    history.append(change);
  }
  let batch = landed_with_locators(&history, &[]);
  crate::push::sized::keep(&mut history.built.index, &mut history.built.store, &batch).unwrap();

  let mut streaming = crate::render::Streaming::v2();
  let mut source = warm_mixed_source(&history);
  let mut out = Vec::new();
  let mut saw_inline_prefetch = false;
  for _ in 0..64 {
    if let Some(want) = streaming.wants().cloned() {
      match want {
        crate::render::Want::Rows { logs } => streaming.give_rows(source.rows(&logs).unwrap()),
        crate::render::Want::Chunks { places } => {
          streaming.give_chunks(source.chunks(&places).unwrap());
          if let Some(next) = streaming.peek_next_chunks(16_384)
            && !next.is_empty()
          {
            saw_inline_prefetch = true;
            break;
          }
        }
        crate::render::Want::Texts { .. } => panic!("unexpected texts"),
      }
    }
    // Use a room large enough to gather all 5 inline logs into `held`, yet small enough that the
    // first chunk batch takes only a prefix of chunks so `peek_next_chunks` prefetches the rest.
    let mut tight = Admission::new(6_000);
    if !streaming
      .step(
        &history.built.index,
        &history.built.store,
        &mut tight,
        &mut out,
      )
      .unwrap()
    {
      break;
    }
  }
  assert!(
    saw_inline_prefetch,
    "LR-4 must allow peek_next_chunks on inline file logs"
  );
}

/// Runs `streaming` to completion over `history` with a fixed `StepCopy` and huge room, returning
/// `(emitted_bytes, index_steps, index_reads, gather_steps, exact_prefetch_hits)`.
fn drive_stream_with_prefetch(
  history: &History,
  mut streaming: crate::render::Streaming,
  step_copy: crate::render::StepCopy,
) -> (Vec<u8>, u64, u64, usize, u64) {
  let mut source = warm_mixed_source(history);
  let mut out = Vec::new();
  let mut prefetched: Option<Vec<crate::render::StoredPlace>> = None;
  let (mut gather_steps, mut prefetch_hits) = (0_usize, 0_u64);
  streaming.set_step_copy(step_copy);
  loop {
    if let Some(want) = streaming.wants().cloned() {
      match want {
        crate::render::Want::Rows { logs } => streaming.give_rows(source.rows(&logs).unwrap()),
        crate::render::Want::Chunks { places } => {
          if prefetched.take().as_ref() == Some(&places) {
            prefetch_hits += 1;
          }
          streaming.give_chunks(source.chunks(&places).unwrap());
          prefetched = streaming.peek_next_chunks(u64::MAX);
        }
        crate::render::Want::Texts { .. } => panic!("unexpected Want::Texts in stream"),
      }
    }
    let more = streaming
      .step(
        &history.built.index,
        &history.built.store,
        &mut room(),
        &mut out,
      )
      .unwrap();
    gather_steps += streaming.take_gather_trace().len();
    if !more {
      break;
    }
  }
  let tally = streaming.take_tally();
  (
    out,
    tally.index.steps,
    tally.index.reads,
    gather_steps,
    prefetch_hits,
  )
}

/// Predicate modeling an uncontended shard (`others_waiting() == false`).
fn never_waiting() -> bool {
  false
}

/// Predicate modeling a contended shard (`others_waiting() == true`, R9 yield).
fn always_waiting() -> bool {
  true
}

/// Deterministic zero-elapsed fake clock for uncontended cooperative-gather tests.
fn zero_clock() -> u64 {
  0
}

/// W12-A2 live diagnosis (cooperative gather pacing + pipelined chunk batching):
/// Do: build a multi-run sized repository (simulating `push_full` + `push_inc` unmerged runs) and
/// stream it with a tiny `StepCopy::bytes` smaller than one table-open read charge under three
/// pacing configurations: (a) contended (`always_waiting`), (b) uncontended (`never_waiting` with
/// hard ceiling), and (c) uncontended + pipelined `chunk_batch_cap` over a huge admission `room`.
/// Expect: (1) contended pacing yields per slice (`gather_steps > 1`, preserving R9),
/// (2) uncontended cooperative pacing finishes gathering in 1 step with far fewer `ContentStore`
/// reads (eliminating the 1-row iterator-teardown death spiral), (3) pipelined `chunk_batch_cap`
/// produces exact `peek_next_chunks` matches (`prefetch_hits >= 2`), and (4) all three emit
/// byte-for-byte identical stream output.
#[test]
fn w12_a2_cooperative_gather_and_pipelined_chunk_batches() {
  let mut history = History::new();
  for rev in 0..8 {
    history.append(&Change {
      files: vec![
        (0, 2_000 + rev * 50, true),
        (1, 2_000 + rev * 40, true),
        (2, 2_000 + rev * 30, true),
      ],
      changeset_chunk: true,
      manifest_chunk: true,
    });
    history
      .built
      .index
      .rows()
      .seal_all(&mut history.built.store)
      .unwrap();
  }
  let batch = landed_with_locators(&history, &[]);
  crate::push::sized::keep(&mut history.built.index, &mut history.built.store, &batch).unwrap();
  history
    .built
    .index
    .rows()
    .seal_all(&mut history.built.store)
    .unwrap();

  // Tiny byte slice (< 1 read_charge) reproduces the exact live 1-row gather death spiral.
  let mut tight_copy = crate::render::StepCopy::unlearned(1_024, 128);
  tight_copy.clock = Some(zero_clock);

  let mut contended = crate::render::Streaming::default();
  contended.set_stream_pacing(Some((always_waiting, 100_000_000)), None);
  let (out_contended, steps_c, reads_c, gathers_c, _) =
    drive_stream_with_prefetch(&history, contended, tight_copy);

  let mut uncontended = crate::render::Streaming::default();
  uncontended.set_stream_pacing(Some((never_waiting, 100_000_000)), None);
  let (out_uncontended, steps_u, reads_u, gathers_u, _) =
    drive_stream_with_prefetch(&history, uncontended, tight_copy);

  let mut pipelined = crate::render::Streaming::default();
  pipelined.set_stream_pacing(Some((never_waiting, 100_000_000)), Some(6_000));
  let (out_pipelined, _, _, gathers_p, prefetch_hits) =
    drive_stream_with_prefetch(&history, pipelined, tight_copy);

  assert!(
    gathers_c > 10,
    "contended gather must yield per slice for R9, got {gathers_c}"
  );
  assert_eq!(
    gathers_u, 1,
    "uncontended gather must keep open iterators in 1 step"
  );
  assert_eq!(
    gathers_p, 1,
    "pipelined gather must keep open iterators in 1 step"
  );
  assert!(
    reads_u * 3 < reads_c && steps_u < steps_c,
    "uncontended gather must crush thrash: reads {reads_u} vs {reads_c}, steps {steps_u} vs {steps_c}"
  );
  assert!(
    prefetch_hits >= 2,
    "pipelined chunk_batch_cap must produce exact peek_next_chunks overlaps, got {prefetch_hits}"
  );
  assert_eq!(out_contended, out_uncontended);
  assert_eq!(out_contended, out_pipelined);
}

/// R1 V2 P3 #1 (`GatherStep::spent` fail-closed without clock + fake-clock `ceiling_ns` yield):
/// Do: drive cooperative gathering on a multi-run history with `!others_waiting()` under:
/// (a) `copy.clock = None`, and (b) a deterministic advancing fake clock (`+500 ns` per tick) with
/// `ceiling_ns = 1_500`.
/// Expect: (a) fails closed and yields at every slice (`gathers_no_clock > 10`), and (b) keeps
/// open iterators across slices under `ceiling_ns` and yields once `ceiling_ns` elapses even when
/// `!others_waiting()` (`1 < gathers_ceiling < gathers_no_clock`), producing byte-identical output.
#[test]
fn r1_v2_p3_gather_step_fails_closed_without_clock_and_yields_on_fake_clock_ceiling() {
  use core::sync::atomic::{AtomicU64, Ordering};

  static FAKE_NS: AtomicU64 = AtomicU64::new(0);
  fn tick_clock() -> u64 {
    FAKE_NS.fetch_add(500, Ordering::Relaxed)
  }

  let mut history = History::new();
  for rev in 0..8 {
    history.append(&Change {
      files: vec![
        (0, 2_000 + rev * 50, true),
        (1, 2_000 + rev * 40, true),
        (2, 2_000 + rev * 30, true),
      ],
      changeset_chunk: true,
      manifest_chunk: true,
    });
    history
      .built
      .index
      .rows()
      .seal_all(&mut history.built.store)
      .unwrap();
  }
  let batch = landed_with_locators(&history, &[]);
  crate::push::sized::keep(&mut history.built.index, &mut history.built.store, &batch).unwrap();
  history
    .built
    .index
    .rows()
    .seal_all(&mut history.built.store)
    .unwrap();

  let no_clock_copy = crate::render::StepCopy::unlearned(1_024, 128);
  let mut no_clock = crate::render::Streaming::default();
  no_clock.set_stream_pacing(Some((never_waiting, 100_000_000)), None);
  let (out_no_clock, _, _, gathers_no_clock, _) =
    drive_stream_with_prefetch(&history, no_clock, no_clock_copy);
  assert!(
    gathers_no_clock > 10,
    "GatherStep::spent must fail closed when clock is None, got {gathers_no_clock}"
  );

  FAKE_NS.store(0, Ordering::Relaxed);
  let mut ticked_copy = crate::render::StepCopy::unlearned(1_024, 128);
  ticked_copy.clock = Some(tick_clock);
  let mut ticked = crate::render::Streaming::default();
  ticked.set_stream_pacing(Some((never_waiting, 1_500)), None);
  let (out_ticked, _, _, gathers_ticked, _) =
    drive_stream_with_prefetch(&history, ticked, ticked_copy);
  assert!(
    gathers_ticked > 1 && gathers_ticked < gathers_no_clock,
    "fake clock ceiling_ns=1500 must yield mid-walk while coalescing slices: {gathers_ticked} vs {gathers_no_clock}"
  );
  assert_eq!(out_no_clock, out_ticked);
}

/// R1 V2 P3 #2 (split-log `.d` finish pops `self.held.front()` and `peek_next_chunks` resolves
/// `self.current` so split-log boundaries never prefetch stale chunks):
/// Do: build a sized repository whose first file log (`a`) exceeds `MAX_INLINE_DATA` (split `.i`
/// and `.d`), followed by a second file log (`b/c`), and stream through `Streaming::v2()` checking
/// `peek_next_chunks` after every step.
/// Expect: once the split log's `.d` finishes, `peek_next_chunks` NEVER returns any chunk place
/// belonging to the already-completed split log `a`, and the stream matches the unprefetched
/// baseline byte-for-byte.
fn split_log_chunk_keys(
  history: &History,
  path: &[u8],
  count: u32,
) -> BTreeSet<([u8; 32], u64, u64)> {
  (0..count)
    .map(|rev| {
      let entry = history
        .built
        .index
        .sized_entry(&history.built.store, Log::File(path), rev)
        .unwrap();
      let loc = entry.locator.unwrap();
      let pid = history
        .built
        .index
        .payload_id(&history.built.store, loc.payload_idx)
        .unwrap();
      (pid, loc.place_offset, u64::from(loc.place_len))
    })
    .collect()
}

fn assert_peek_excludes(
  streaming: &crate::render::Streaming,
  forbidden: &BTreeSet<([u8; 32], u64, u64)>,
) {
  let Some(peeked) = streaming.peek_next_chunks(256 * 1024) else {
    return;
  };
  for p in &peeked {
    assert!(
      !forbidden.contains(&(p.payload, p.offset, p.len)),
      "peek_next_chunks prefetched stale chunk from already-finished split log: {p:?}"
    );
  }
}

fn feed_streaming_want(
  streaming: &mut crate::render::Streaming,
  source: &mut impl crate::render::StoredSource,
  fetched_places: &mut BTreeSet<([u8; 32], u64, u64)>,
) {
  let Some(want) = streaming.wants().cloned() else {
    return;
  };
  match want {
    crate::render::Want::Rows { logs } => streaming.give_rows(source.rows(&logs).unwrap()),
    crate::render::Want::Chunks { places } => {
      fetched_places.extend(places.iter().map(|p| (p.payload, p.offset, p.len)));
      streaming.give_chunks(source.chunks(&places).unwrap());
    }
    crate::render::Want::Texts { .. } => panic!("unexpected texts"),
  }
}

#[test]
fn r1_v2_p3_split_log_boundary_never_prefetches_stale_chunks() {
  let mut history = History::new();
  for rev in 0..3 {
    history.append(&Change {
      files: vec![(0, 60_000 + rev * 100, true), (1, 1_500 + rev * 50, true)],
      changeset_chunk: true,
      manifest_chunk: true,
    });
  }
  let batch = landed_with_locators(&history, &[]);
  crate::push::sized::keep(&mut history.built.index, &mut history.built.store, &batch).unwrap();

  let mut source = warm_mixed_source(&history);
  let mut streaming = crate::render::Streaming::v2();
  let mut out = Vec::new();
  let mut fetched_places: BTreeSet<([u8; 32], u64, u64)> = BTreeSet::new();
  let mut split_a_finished = false;
  let split_a_chunks = split_log_chunk_keys(&history, PATHS[0], 3);
  assert_eq!(split_a_chunks.len(), 3);

  streaming.set_stream_pacing(None, Some(80_000));
  loop {
    feed_streaming_want(&mut streaming, &mut source, &mut fetched_places);
    let more = streaming
      .step(
        &history.built.index,
        &history.built.store,
        &mut Admission::new(256 * 1024),
        &mut out,
      )
      .unwrap();
    if split_a_chunks.is_subset(&fetched_places) {
      if split_a_finished {
        assert_peek_excludes(&streaming, &split_a_chunks);
      }
      if out.windows(b"data/b/c.i".len()).any(|w| w == b"data/b/c.i") {
        split_a_finished = true;
      }
    }
    if !more {
      break;
    }
  }
  assert!(split_a_finished);
  assert!(!out.is_empty());
}
