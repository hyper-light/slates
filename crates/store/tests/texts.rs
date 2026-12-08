//! The derived per-path read form (A-645 on A-767; main's order of 2026-11-20 18:30, the interface agreed with w-hg and
//! w-store): an old file revision read from its own chain's changesets alone, before and after a recovery. The
//! directories are real ones in the build output (`CARGO_TARGET_TMPDIR`), never `/tmp` (R1).
#![cfg(unix)]
#![allow(
  clippy::unwrap_used,
  clippy::disallowed_methods,
  clippy::indexing_slicing,
  clippy::cast_possible_truncation
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hyper_block::buf::Alignment;
use hyper_block::file::{CachingRequest, DeviceFile};
use mantle_engine::shard_db::ShardDb;
use mantle_engine::store::Config as EngineConfig;
use mantle_engine::trunk::TrunkConfig;
use slates_land::store_root::{StoreGrant, StoreRoot};
use slates_store::log::{Header, SectionKind, Tool};
use slates_store::staging::Staging;
use slates_store::store::{Contents, Sizing, Store, StoreError};
use slates_store::texts::{self, Place, TextCache, TextEntry};

fn scratch(name: &str) -> PathBuf {
  let dir =
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("texts-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();
  dir.canonicalize().unwrap()
}

fn open(dir: &Path) -> Store {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).unwrap();
  Store::open(
    root,
    Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    },
  )
  .unwrap()
}

/// A hunk replacing `start..end` of the base with `data` (Mercurial's `mpatch` form).
fn hunk(start: u32, end: u32, data: &[u8]) -> Vec<u8> {
  [
    start.to_be_bytes().as_slice(),
    &end.to_be_bytes(),
    &(data.len() as u32).to_be_bytes(),
    data,
  ]
  .concat()
}

/// The repository's history, kept beside the store as the oracle: every version of each path, and each version's
/// chain of changesets (the sequences its read must read, and no other).
struct History {
  texts: BTreeMap<(String, u64), Vec<u8>>,
  chains: BTreeMap<[u8; 32], BTreeSet<u64>>,
}

/// Lands `changesets` changesets of repository 1, the `n`th editing path `n % 3` (a whole at its first version, then
/// ten bytes replaced a version), each with a record, a payload of its edit or whole, and its `Texts` section.
/// Each path's current text: its bytes, its identity, and the sequences of the changesets its chain spans.
type CurrentTexts<'p> = BTreeMap<&'p str, (Vec<u8>, [u8; 32], BTreeSet<u64>)>;

fn land_history(store: &mut Store, changesets: u64) -> History {
  let paths = ["a.txt", "b.txt", "c.txt"];
  let staging = Staging::new(1 << 20);
  let mut current: CurrentTexts<'_> = BTreeMap::new();
  let mut history = History {
    texts: BTreeMap::new(),
    chains: BTreeMap::new(),
  };
  for sequence in 1..=changesets {
    let path = paths[(sequence % 3) as usize];
    let (payload, text, base, chain) = match current.get(path) {
      None => {
        let text: Vec<u8> = (0..2_000u32)
          .map(|at| (at % 251) as u8 ^ path.as_bytes()[0])
          .collect();
        (text.clone(), text, None, BTreeSet::from([sequence]))
      }
      Some((before, identity, chain)) => {
        let at = ((sequence * 37) % 1_990) as u32;
        let data = [sequence as u8; 10];
        let mut text = before.clone();
        text[at as usize..at as usize + 10].copy_from_slice(&data);
        let mut chain = chain.clone();
        chain.insert(sequence);
        (hunk(at, at + 10, &data), text, Some(*identity), chain)
      }
    };
    let identity = *blake3::hash(&text).as_bytes();
    let entry = TextEntry {
      path: path.as_bytes().to_vec(),
      tool_id: Vec::new(),
      text: identity,
      len: text.len() as u64,
      base,
      place: Place {
        payload: *blake3::hash(&payload).as_bytes(),
        offset: 0,
        len: payload.len() as u64,
      },
      form: slates_store::texts::Form::Raw,
    };
    let section = texts::encode(&[entry]);
    store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence,
          judged_over: sequence - 1,
          grant: 1,
          work: sequence,
          time_ns: sequence,
          sections: 0,
        },
        &[
          (SectionKind::Record, Contents::Bytes(b"heads")),
          (SectionKind::Payload, Contents::Bytes(&payload)),
          (SectionKind::Texts, Contents::Bytes(&section)),
        ],
        &staging,
      )
      .unwrap();
    history
      .texts
      .insert((path.to_owned(), sequence), text.clone());
    history.chains.insert(identity, chain.clone());
    current.insert(path, (text, identity, chain));
  }
  history
}

/// Reads the version of `path` that changeset `sequence` kept, on a cold cache: its bytes, and the changesets read.
fn read(
  store: &mut Store,
  history: &History,
  path: &str,
  sequence: u64,
) -> (Vec<u8>, BTreeSet<u64>) {
  let text = &history.texts[&(path.to_owned(), sequence)];
  let identity = *blake3::hash(text).as_bytes();
  let staging = Staging::new(0);
  let mut cache = TextCache::new(1 << 20);
  let bytes = store
    .text_at(&staging, 1, &identity, 0, &mut cache)
    .unwrap()
    .unwrap()
    .to_vec();
  (bytes, cache.changesets)
}

/// A-645 on A-767, main's red test (2026-11-20 18:30): "an old file revision read without rebuilding any changeset it
/// isn't in". Do: land 39 changesets, each editing one of three paths; read `a.txt`'s first, an early and its latest
/// versions on a cold cache, and the path's history; reopen the store (its rows recovered from the log) and read again.
/// Expect: each version's bytes, the changesets read exactly the version's chain (none that touched another path, none
/// after it), the history in sequence order, and the same after the reopen.
#[test]
fn an_old_file_revision_is_read_from_its_own_chain_alone() {
  let dir = scratch("chain");
  let mut store = open(&dir);
  let history = land_history(&mut store, 39);
  let a_versions: Vec<u64> = (1..=39).filter(|sequence| sequence % 3 == 0).collect();
  let check = |store: &mut Store| {
    for sequence in [a_versions[0], a_versions[3], *a_versions.last().unwrap()] {
      let (bytes, read) = read(store, &history, "a.txt", sequence);
      let text = &history.texts[&("a.txt".to_owned(), sequence)];
      assert_eq!(&bytes, text, "a.txt at {sequence}");
      let chain = &history.chains[blake3::hash(text).as_bytes()];
      assert_eq!(
        &read, chain,
        "a.txt at {sequence}: only its chain's changesets read"
      );
    }
    let listed: Vec<u64> = store
      .path_texts(1, b"a.txt", 0, 100)
      .unwrap()
      .into_iter()
      .map(|(sequence, _)| sequence)
      .collect();
    assert_eq!(listed, a_versions);
  };
  check(&mut store);
  drop(store);
  let mut store = open(&dir);
  check(&mut store);
  let _ = std::fs::remove_dir_all(&dir);
}

/// A text that comes back (A, then B, then A again, as a file reverted is): its `T` row is the first changeset's that
/// kept it and is never replaced, so no chain loops. Do: land A whole, B as an edit of A, A again as an edit of B; read
/// each on a cold cache. Expect: each version's bytes, A read from its first changeset alone, and the path's history
/// naming all three.
#[test]
fn a_text_that_comes_back_keeps_its_first_row_and_no_chain_loops() {
  let dir = scratch("revert");
  let mut store = open(&dir);
  let staging = Staging::new(0);
  let a: Vec<u8> = b"the first text".to_vec();
  let b: Vec<u8> = b"the other text".to_vec();
  let (id_a, id_b) = (*blake3::hash(&a).as_bytes(), *blake3::hash(&b).as_bytes());
  let edit_to_b = hunk(4, 9, b"other");
  let edit_to_a = hunk(4, 9, b"first");
  for (sequence, (payload, text, base)) in (1u64..).zip([
    (a.clone(), id_a, None),
    (edit_to_b, id_b, Some(id_a)),
    (edit_to_a, id_a, Some(id_b)),
  ]) {
    let entry = TextEntry {
      path: b"f".to_vec(),
      tool_id: Vec::new(),
      text,
      len: 14,
      base,
      place: Place {
        payload: *blake3::hash(&payload).as_bytes(),
        offset: 0,
        len: payload.len() as u64,
      },
      form: slates_store::texts::Form::Raw,
    };
    let section = texts::encode(&[entry]);
    store
      .land(
        Header {
          tool: Tool::Git,
          repository: 1,
          sequence,
          judged_over: sequence - 1,
          grant: 1,
          work: sequence,
          time_ns: sequence,
          sections: 0,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(&payload)),
          (SectionKind::Texts, Contents::Bytes(&section)),
        ],
        &staging,
      )
      .unwrap();
  }
  for (identity, text, chain) in [
    (id_a, &a, BTreeSet::from([1])),
    (id_b, &b, BTreeSet::from([1, 2])),
  ] {
    let mut cache = TextCache::new(0);
    let read = store
      .text_at(&staging, 1, &identity, 0, &mut cache)
      .unwrap()
      .map(<[u8]>::to_vec);
    assert_eq!(read.as_ref(), Some(text));
    assert_eq!(cache.changesets, chain);
  }
  let history: Vec<u64> = store
    .path_texts(1, b"f", 0, 10)
    .unwrap()
    .into_iter()
    .map(|(sequence, _)| sequence)
    .collect();
  assert_eq!(history, [1, 2, 3]);
  let _ = std::fs::remove_dir_all(&dir);
}

/// A push lands as one changeset holding several versions of one path (each changeset of the push its own version):
/// the path's history names every one, in the order the section lists them. Do: land one changeset whose `Texts`
/// section holds three versions of `f` (a whole, then two edits); list the path's history and read each version. Expect:
/// three entries, all at the changeset's sequence, in order, each read back.
#[test]
fn a_changeset_holding_several_versions_of_a_path_lists_them_all() {
  let dir = scratch("several");
  let mut store = open(&dir);
  let staging = Staging::new(0);
  let first = b"version one of f".to_vec();
  let second = b"version two of f".to_vec();
  let third = b"version 333 of f".to_vec();
  let (edit_two, edit_three) = (hunk(8, 11, b"two"), hunk(8, 11, b"333"));
  let payload = [first.as_slice(), &edit_two, &edit_three].concat();
  let payload_id = *blake3::hash(&payload).as_bytes();
  let ids: Vec<[u8; 32]> = [&first, &second, &third]
    .iter()
    .map(|text| *blake3::hash(text).as_bytes())
    .collect();
  let place = |offset: usize, len: usize| Place {
    payload: payload_id,
    offset: offset as u64,
    len: len as u64,
  };
  let entries = vec![
    TextEntry {
      path: b"f".to_vec(),
      tool_id: b"n1".to_vec(),
      text: ids[0],
      len: 16,
      base: None,
      place: place(0, first.len()),
      form: slates_store::texts::Form::Raw,
    },
    TextEntry {
      path: b"f".to_vec(),
      tool_id: b"n2".to_vec(),
      text: ids[1],
      len: 16,
      base: Some(ids[0]),
      place: place(first.len(), edit_two.len()),
      form: slates_store::texts::Form::Raw,
    },
    TextEntry {
      path: b"f".to_vec(),
      tool_id: b"n3".to_vec(),
      text: ids[2],
      len: 16,
      base: Some(ids[1]),
      place: place(first.len() + edit_two.len(), edit_three.len()),
      form: slates_store::texts::Form::Raw,
    },
  ];
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work: 1,
        time_ns: 1,
        sections: 0,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();
  let history = store.path_texts(1, b"f", 0, 10).unwrap();
  assert_eq!(history, vec![(1, ids[0]), (1, ids[1]), (1, ids[2])]);
  // Each version found by its tool's id (Mercurial's node), with its place: what a stream sends as its chunk.
  let by_tools = store
    .texts_by_tools(1, b"f", &[b"n2".to_vec(), b"n9".to_vec()])
    .unwrap();
  let (by_tool, row) = by_tools[0].unwrap();
  assert_eq!((by_tool, row.base), (ids[1], Some(ids[0])));
  assert_eq!(store.place_bytes(&staging, &row.place).unwrap(), edit_two);
  assert_eq!(by_tools[1], None);
  for (identity, text) in ids.iter().zip([&first, &second, &third]) {
    let mut cache = TextCache::new(0);
    let read = store
      .text_at(&staging, 1, identity, 0, &mut cache)
      .unwrap()
      .map(<[u8]>::to_vec);
    assert_eq!(read.as_ref(), Some(text));
  }
  let _ = std::fs::remove_dir_all(&dir);
}

/// Goal 93 perf (r25 on 5d7e05b81, hg-src: a stream's store thread read each chunk with its own payload lookup and its
/// own `pread`, about 230,000 a stream; a later stream, the log out of the page cache, took 10.7 s against stock's
/// 0.47 s). A log's revisions lie in order in their push's payload, apart only by each chunk's header, so a batch of
/// their places is read in one read. Do: land a payload of three versions of `f` each after a short header, and a
/// fourth after a gap longer than the three together; ask for the four places in one batch. Expect each place's bytes
/// as read alone, and two log reads: the three near ones together, the far one alone.
#[test]
fn a_batch_of_places_in_order_in_one_payload_is_read_in_one_read() {
  let dir = scratch("coalesced");
  let mut store = open(&dir);
  let staging = Staging::new(0);
  let header = b"chunkhdr".to_vec();
  let versions: Vec<Vec<u8>> = (0..4)
    .map(|at| format!("version {at} of f, sixteen+").into_bytes())
    .collect();
  let gap = vec![b'.'; versions.iter().map(Vec::len).sum::<usize>() * 2];
  let mut payload = Vec::new();
  let mut places = Vec::new();
  for (at, version) in versions.iter().enumerate() {
    payload.extend_from_slice(if at == 3 { &gap } else { &header });
    places.push((payload.len(), version.len()));
    payload.extend_from_slice(version);
  }
  let payload_id = *blake3::hash(&payload).as_bytes();
  let places: Vec<Place> = places
    .iter()
    .map(|(offset, len)| Place {
      payload: payload_id,
      offset: *offset as u64,
      len: *len as u64,
    })
    .collect();
  let entries: Vec<TextEntry> = versions
    .iter()
    .zip(&places)
    .enumerate()
    .map(|(at, (version, place))| TextEntry {
      path: b"f".to_vec(),
      tool_id: format!("n{at}").into_bytes(),
      text: *blake3::hash(version).as_bytes(),
      len: version.len() as u64,
      base: None,
      place: *place,
      form: slates_store::texts::Form::Raw,
    })
    .collect();
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work: 1,
        time_ns: 1,
        sections: 0,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();
  let before = store.place_reads();
  let read = store.places_bytes(&staging, &places).unwrap();
  assert_eq!(read, versions);
  assert_eq!(store.place_reads() - before, 2, "log reads for the batch");
  let _ = std::fs::remove_dir_all(&dir);
}

/// Goal 93 perf (r27 on e0b677380, hg-src: a stream asked the store for every revision's row by node, about 230,000
/// lookups a stream, 1.35 s of its 3.7 s waiting on them). A log's tool id rows share a key prefix, so its versions are
/// read in one scan. Do: land one changeset holding three versions of `f` and one of `g`; ask for `f`'s three by their
/// tool ids, in an order of their own, with one no changeset named. Expect each version's identity in the order asked,
/// none for the stranger, `g`'s never among them, and one engine read for the four asked (`Store::tool_reads`).
#[test]
fn a_logs_versions_by_tool_id_are_read_in_one_scan() {
  let dir = scratch("by-tools");
  let mut store = open(&dir);
  let staging = Staging::new(0);
  let texts: Vec<(&[u8], &[u8], Vec<u8>)> = vec![
    (b"f", b"n1", b"one of f".to_vec()),
    (b"f", b"n2", b"two of f".to_vec()),
    (b"f", b"n3", b"three of f".to_vec()),
    (b"g", b"m1", b"one of g".to_vec()),
  ];
  let payload: Vec<u8> = texts.iter().flat_map(|(_, _, text)| text.clone()).collect();
  let payload_id = *blake3::hash(&payload).as_bytes();
  let mut offset = 0_u64;
  let entries: Vec<TextEntry> = texts
    .iter()
    .map(|(path, tool_id, text)| {
      let entry = TextEntry {
        path: path.to_vec(),
        tool_id: tool_id.to_vec(),
        text: *blake3::hash(text).as_bytes(),
        len: text.len() as u64,
        base: None,
        place: Place {
          payload: payload_id,
          offset,
          len: text.len() as u64,
        },
        form: slates_store::texts::Form::Raw,
      };
      offset += text.len() as u64;
      entry
    })
    .collect();
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work: 1,
        time_ns: 1,
        sections: 0,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();
  let before = store.tool_reads();
  let asked = [
    b"n3".to_vec(),
    b"n9".to_vec(),
    b"n1".to_vec(),
    b"n2".to_vec(),
  ];
  let found: Vec<Option<[u8; 32]>> = store
    .texts_by_tools(1, b"f", &asked)
    .unwrap()
    .into_iter()
    .map(|found| found.map(|(identity, _)| identity))
    .collect();
  let identity = |at: usize| Some(*blake3::hash(&texts[at].2).as_bytes());
  assert_eq!(found, vec![identity(2), None, identity(0), identity(1)]);
  assert_eq!(
    store.tool_reads() - before,
    1,
    "engine reads for the four asked"
  );
  let _ = std::fs::remove_dir_all(&dir);
}

/// Goal 93 (main's interop bench at ed71ac0be: `hg clone` of hg's 57k history after P5 ran 13.5 minutes, stock's
/// 42.4 s; the daemon's sample in the engine's scans). A fetch asks a let-go changelog or manifest text by its node
/// alone, and the log's tool id rows were scanned from the prefix's first in pages as large as the ask: one row a page
/// until the node, half the log a text, a clone quadratic in its history. Do: land one changeset holding 200 versions
/// of `f`; ask for the last in key order alone, then for every one. Expect the lone ask answered in one engine read
/// (`Store::tool_reads`), its scan begun at its own key, and the whole log's ask still in one. Red before: 200 reads for
/// the lone ask.
#[test]
fn a_lone_version_asked_by_tool_id_is_read_at_its_own_key() {
  let dir = scratch("by-tool-lone");
  let mut store = open(&dir);
  let ids: Vec<Vec<u8>> = (0..200)
    .map(|at| format!("n{at:03}").into_bytes())
    .collect();
  let texts: Vec<Vec<u8>> = (0..200)
    .map(|at| format!("version {at} of f").into_bytes())
    .collect();
  let entries: Vec<(&str, &[u8], &[u8])> = ids
    .iter()
    .zip(&texts)
    .map(|(id, text)| ("f", id.as_slice(), text.as_slice()))
    .collect();
  let payload: Vec<u8> = texts.concat();
  land_texts(&mut store, 1, &payload, &entries);
  let before = store.tool_reads();
  let lone = store.texts_by_tools(1, b"f", &[b"n199".to_vec()]).unwrap();
  assert_eq!(lone.len(), 1);
  assert!(lone[0].is_some(), "the lone version found");
  assert_eq!(
    store.tool_reads() - before,
    1,
    "engine reads for the lone ask"
  );
  let before = store.tool_reads();
  let every = store.texts_by_tools(1, b"f", &ids).unwrap();
  assert!(every.iter().all(Option::is_some), "every version found");
  assert_eq!(
    store.tool_reads() - before,
    1,
    "engine reads for the whole log's ask"
  );
  let _ = std::fs::remove_dir_all(&dir);
}

/// Lands repository 1's changeset `sequence` with a record, the one `payload`, and a `Texts` section naming `entries`,
/// each placed whole in the payload.
fn land_texts(store: &mut Store, sequence: u64, payload: &[u8], entries: &[(&str, &[u8], &[u8])]) {
  let staging = Staging::new(1 << 20);
  let entries: Vec<TextEntry> = entries
    .iter()
    .map(|(path, tool_id, text)| TextEntry {
      path: path.as_bytes().to_vec(),
      tool_id: tool_id.to_vec(),
      text: *blake3::hash(text).as_bytes(),
      len: text.len() as u64,
      base: None,
      place: Place {
        payload: *blake3::hash(payload).as_bytes(),
        offset: 0,
        len: payload.len() as u64,
      },
      form: slates_store::texts::Form::Raw,
    })
    .collect();
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence,
        judged_over: sequence - 1,
        grant: 1,
        work: 0,
        time_ns: sequence,
        sections: 0,
      },
      &[
        (SectionKind::Record, Contents::Bytes(b"segment")),
        (SectionKind::Payload, Contents::Bytes(payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();
}

/// Main 01a20182's ruling of 2026-11-22 12:00 (an abandoned push's run: its rows forgotten at its abandonment, counted
/// and bounded, never another's). Do: land changeset 1 keeping texts `x` at `p` (tool id `n1`) and `y` at `p` (`n2`),
/// then changeset 2 keeping `x` again, a copy at `q` (`m1`), as a named push that brought the same text after it;
/// forget changeset 1; reopen the store (its recovery). Expect the rows forgotten counted; changeset 1 gone from the
/// log's rows and its payload no longer read; `x`'s text row moved to changeset 2, as its own place; `y`'s text row
/// and `p`'s versions gone; `q`'s version intact; all of it so after the recovery; and forgetting it again forgets
/// nothing. Red before: no way to forget a changeset's rows.
#[test]
fn a_forgotten_changesets_rows_go_and_a_text_another_kept_moves_to_it() {
  let dir = scratch("forget");
  let (x, y) = (
    b"the text both kept\n".as_slice(),
    b"the text only the forgotten kept\n".as_slice(),
  );
  let (first, second) = (
    b"the forgotten changeset's payload".as_slice(),
    b"the named changeset's payload".as_slice(),
  );
  let id = |bytes: &[u8]| *blake3::hash(bytes).as_bytes();
  let look = |store: &mut Store| {
    let staging = Staging::new(0);
    (
      store
        .changesets(1, 0, 10)
        .unwrap()
        .iter()
        .map(|row| row.sequence)
        .collect::<Vec<_>>(),
      store
        .piece(&staging, &id(first), first.len() as u64, 0)
        .unwrap()
        .is_some(),
      store
        .text_row(1, &id(x))
        .unwrap()
        .map(|row| (row.sequence, row.place.payload)),
      store.text_row(1, &id(y)).unwrap(),
      store
        .texts_by_tools(1, b"p", &[b"n1".to_vec(), b"n2".to_vec()])
        .unwrap(),
      store
        .texts_by_tools(1, b"q", &[b"m1".to_vec()])
        .unwrap()
        .into_iter()
        .map(|found| found.map(|(text, row)| (text, row.sequence)))
        .collect::<Vec<_>>(),
    )
  };
  let forgotten = {
    let mut store = open(&dir);
    land_texts(&mut store, 1, first, &[("p", b"n1", x), ("p", b"n2", y)]);
    land_texts(&mut store, 2, second, &[("q", b"m1", x)]);
    assert_eq!(
      store.text_row(1, &id(x)).unwrap().map(|row| row.sequence),
      Some(1)
    );
    let forgotten = store.forget(1, 1).unwrap();
    assert_eq!(store.forget(1, 1).unwrap(), 0, "nothing left to forget");
    forgotten
  };
  let mut store = open(&dir);
  let seen = look(&mut store);
  assert!(forgotten >= 6, "{forgotten} rows forgotten or moved");
  assert_eq!(seen.0, vec![2], "changeset 1's row forgotten");
  assert!(!seen.1, "its payload no longer read");
  assert_eq!(
    seen.2,
    Some((2, id(second))),
    "x's text row moved to changeset 2"
  );
  assert_eq!(seen.3, None, "y's text row forgotten");
  assert_eq!(seen.4, vec![None, None], "p's versions forgotten");
  assert_eq!(seen.5, vec![Some((id(x), 2))], "q's version intact");
}

/// Regression (Wave 6F): asking for one or a few tool ids in a large log must use O(asked) point
/// lookups instead of scanning the entire path prefix a few rows per scan. Do: land 400 versions
/// of `f`, then ask for one late tool id and for three scattered tool ids (including one absent).
/// Expect: exact matching identities and `tool_reads()` bounded by the asked count, not the log's
/// length.
#[test]
fn sparse_tool_id_lookups_do_not_scan_the_whole_log() {
  let dir = scratch("sparse-by-tools");
  let mut store = open(&dir);
  let staging = Staging::new(0);
  let count = 400_u32;
  let mut payload = Vec::new();
  let mut entries = Vec::with_capacity(count as usize);
  let mut ids = Vec::with_capacity(count as usize);
  for i in 0..count {
    let text = format!("revision payload {i:04}\n").into_bytes();
    let offset = payload.len() as u64;
    payload.extend_from_slice(&text);
    let mut tool_id = [0_u8; 20];
    tool_id[..4].copy_from_slice(&i.to_be_bytes());
    let text_id = *blake3::hash(&text).as_bytes();
    ids.push((tool_id.to_vec(), text_id));
    entries.push(TextEntry {
      path: b"f".to_vec(),
      tool_id: tool_id.to_vec(),
      text: text_id,
      len: text.len() as u64,
      base: None,
      form: slates_store::texts::Form::Raw,
      place: Place {
        payload: [0; 32],
        offset,
        len: text.len() as u64,
      },
    });
  }
  let payload_id = *blake3::hash(&payload).as_bytes();
  for entry in &mut entries {
    entry.place.payload = payload_id;
  }
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work: 1,
        time_ns: 1,
        sections: 0,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();

  let before_one = store.tool_reads();
  let target = &ids[350];
  let got_one = store
    .texts_by_tools(1, b"f", core::slice::from_ref(&target.0))
    .unwrap();
  assert_eq!(got_one.len(), 1);
  assert_eq!(got_one[0].map(|(id, _)| id), Some(target.1));
  let reads_one = store.tool_reads() - before_one;
  assert_eq!(
    reads_one, 1,
    "single tool id lookup must take 1 engine read, took {reads_one}"
  );

  let before_three = store.tool_reads();
  let missing = vec![0xFF; 20];
  let asked = vec![
    ids[380].0.clone(),
    missing,
    ids[10].0.clone(),
    ids[200].0.clone(),
  ];
  let got_three = store.texts_by_tools(1, b"f", &asked).unwrap();
  let got_ids: Vec<Option<[u8; 32]>> = got_three
    .into_iter()
    .map(|row| row.map(|(id, _)| id))
    .collect();
  assert_eq!(
    got_ids,
    vec![Some(ids[380].1), None, Some(ids[10].1), Some(ids[200].1)]
  );
  let reads_three = store.tool_reads() - before_three;
  assert!(
    reads_three <= asked.len() as u64,
    "sparse 4-id lookup must take at most {} engine reads, took {reads_three}",
    asked.len()
  );
  let _ = std::fs::remove_dir_all(&dir);
}

/// One tool-indexed text version: `(text_identity, TextRow)`.
type ToolVersion = ([u8; 32], texts::TextRow);
/// Serial oracle mapping each landed `tool_id` to its expected [`ToolVersion`].
type ToolOracle = BTreeMap<Vec<u8>, ToolVersion>;
/// Landed revlog fixture: tool ids in landing order plus their [`ToolOracle`].
type HashedRevlog = (Vec<Vec<u8>>, ToolOracle);

/// Shape: total revisions landed under one revlog path for sparse-vs-dense oracle testing.
const SPARSE_ORACLE_TOTAL: u32 = 12_000;
/// Shape: batch size modeled on Mercurial's ~1,000-revision clone/stream batches.
const SPARSE_ORACLE_BATCH: usize = 1_000;
/// Shape: 20-byte SHA-1-width tool id used by Mercurial revlog nodes.
const TOOL_HASH_BYTES: usize = 20;

/// Snapshot of `Store::texts_by_tools` read counters for one call.
#[derive(Clone, Copy, Debug)]
struct ToolReadDelta {
  total: u64,
  point: u64,
  scan: u64,
  rows_scanned: u64,
}

/// Derives a deterministic, uniformly distributed 20-byte hash id from `(domain, rev)`.
fn hashed_tool_id(domain: u8, rev: u32) -> Vec<u8> {
  let mut input = [0_u8; 5];
  input[0] = domain;
  input[1..].copy_from_slice(&rev.to_le_bytes());
  blake3::hash(&input).as_bytes()[..TOOL_HASH_BYTES].to_vec()
}

/// Lands `total` revisions of `b"\0changelog"` with uniformly distributed 20-byte tool ids (plus a
/// sibling `b"\0manifest"` row), returning the revisions in landing order and the independent oracle
/// map of `tool_id -> expected (text_id, TextRow)`.
fn land_hashed_revlog(store: &mut Store, total: u32) -> HashedRevlog {
  let staging = Staging::new(0);
  let mut payload = Vec::new();
  let mut entries = Vec::with_capacity(total as usize + 1);
  let mut ordered_ids = Vec::with_capacity(total as usize);
  for rev in 0..total {
    let text = format!("chg {rev:06}\n").into_bytes();
    let offset = payload.len() as u64;
    payload.extend_from_slice(&text);
    let tool_id = hashed_tool_id(1, rev);
    let text_id = *blake3::hash(&text).as_bytes();
    ordered_ids.push(tool_id.clone());
    entries.push(TextEntry {
      path: b"\0changelog".to_vec(),
      tool_id,
      text: text_id,
      len: text.len() as u64,
      base: None,
      form: texts::Form::Raw,
      place: Place {
        payload: [0; 32],
        offset,
        len: text.len() as u64,
      },
    });
  }
  let sibling_text = b"manifest-sentinel\n";
  let sibling_offset = payload.len() as u64;
  payload.extend_from_slice(sibling_text);
  entries.push(TextEntry {
    path: b"\0manifest".to_vec(),
    tool_id: hashed_tool_id(2, 0),
    text: *blake3::hash(sibling_text).as_bytes(),
    len: sibling_text.len() as u64,
    base: None,
    form: texts::Form::Raw,
    place: Place {
      payload: [0; 32],
      offset: sibling_offset,
      len: sibling_text.len() as u64,
    },
  });
  let payload_id = *blake3::hash(&payload).as_bytes();
  let mut oracle = ToolOracle::new();
  for entry in &mut entries {
    entry.place.payload = payload_id;
    if entry.path == b"\0changelog" {
      let row = texts::TextRow {
        sequence: 1,
        len: entry.len,
        base: entry.base,
        place: entry.place,
        form: entry.form,
      };
      oracle.insert(entry.tool_id.clone(), (entry.text, row));
    }
  }
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work: 1,
        time_ns: 1,
        sections: 0,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();
  (ordered_ids, oracle)
}

/// Calls `Store::texts_by_tools` on `path`, asserts byte-identical equality against `oracle` and
/// counter conservation (`total == point + scan`), and returns the counter deltas.
fn check_path_tools_against_oracle(
  store: &mut Store,
  path: &[u8],
  asked: &[Vec<u8>],
  oracle: &ToolOracle,
) -> ToolReadDelta {
  let before = (
    store.tool_reads(),
    store.tool_point_reads(),
    store.tool_scan_reads(),
    store.tool_rows_scanned(),
  );
  let got = store.texts_by_tools(1, path, asked).unwrap();
  let delta = ToolReadDelta {
    total: store.tool_reads() - before.0,
    point: store.tool_point_reads() - before.1,
    scan: store.tool_scan_reads() - before.2,
    rows_scanned: store.tool_rows_scanned() - before.3,
  };
  let expected: Vec<Option<ToolVersion>> = asked.iter().map(|id| oracle.get(id).copied()).collect();
  assert_eq!(got, expected, "texts_by_tools must match serial oracle");
  assert_eq!(
    delta.total,
    delta.point + delta.scan,
    "tool_reads must equal point + scan reads"
  );
  delta
}

/// Calls `Store::texts_by_tools` on `b"\0changelog"`, checking against `oracle`.
fn check_tools_against_oracle(
  store: &mut Store,
  asked: &[Vec<u8>],
  oracle: &ToolOracle,
) -> ToolReadDelta {
  check_path_tools_against_oracle(store, b"\0changelog", asked, oracle)
}

/// Asserts sparse random 20-byte SHA-1 lookups switch to O(K) point gets instead of O(N) scans.
fn assert_sparse_random_regime(store: &mut Store, ordered_ids: &[Vec<u8>], oracle: &ToolOracle) {
  let sparse: Vec<Vec<u8>> = ordered_ids[..SPARSE_ORACLE_BATCH].to_vec();
  let delta = check_tools_against_oracle(store, &sparse, oracle);
  assert!(
    delta.point > 0,
    "sparse 1,000-of-12,000 random SHA-1 ask must fire point-get fast path: {delta:?}"
  );
  assert!(
    delta.rows_scanned <= SPARSE_ORACLE_BATCH as u64,
    "sparse ask must scan O(K) rows (<= {SPARSE_ORACLE_BATCH}), scanned {}",
    delta.rows_scanned
  );
  assert!(
    delta.total <= SPARSE_ORACLE_BATCH as u64,
    "sparse ask must do <= {SPARSE_ORACLE_BATCH} engine reads, did {}",
    delta.total
  );
}

/// Asserts dense contiguous key spans remain strictly on the single-scan path.
fn assert_dense_contiguous_regime(store: &mut Store, oracle: &ToolOracle) {
  let dense: Vec<Vec<u8>> = oracle
    .keys()
    .skip(SPARSE_ORACLE_BATCH)
    .take(SPARSE_ORACLE_BATCH)
    .cloned()
    .collect();
  let delta = check_tools_against_oracle(store, &dense, oracle);
  assert_eq!(
    delta.scan, 1,
    "dense contiguous batch must complete in one scan: {delta:?}"
  );
  assert_eq!(
    delta.point, 0,
    "dense contiguous batch must not fall back to point gets: {delta:?}"
  );
  assert_eq!(
    delta.rows_scanned, SPARSE_ORACLE_BATCH as u64,
    "dense contiguous batch must scan exactly K rows"
  );
}

/// Asserts a duplicated sparse batch deduplicates engine reads to at most `distinct`.
fn assert_duplicated_sparse_regime(
  store: &mut Store,
  ordered_ids: &[Vec<u8>],
  oracle: &ToolOracle,
) {
  // Shape: 200 distinct random keys repeated 5 times (1,000 slots total).
  let distinct = 200usize;
  let mut duplicated = Vec::with_capacity(distinct * 5);
  for rep in 0..5 {
    for idx in 0..distinct {
      duplicated.push(ordered_ids[(idx + rep * 7) % distinct].clone());
    }
  }
  let delta = check_tools_against_oracle(store, &duplicated, oracle);
  assert!(
    delta.point > 0,
    "duplicated sparse batch must fire point gets: {delta:?}"
  );
  assert!(
    delta.total <= distinct as u64,
    "duplicated sparse batch must deduplicate to <= {distinct} reads: {delta:?}"
  );
  assert!(
    delta.rows_scanned <= distinct as u64,
    "duplicated sparse batch must scan <= {distinct} rows: {delta:?}"
  );
}

/// Asserts mixed present/absent, all-absent sparse, and all-absent-before-first-key batches stay
/// within O(K) reads and rows (finishing on page 1 when `unique_left == 0` without point gets).
fn assert_mixed_and_absent_regimes(
  store: &mut Store,
  ordered_ids: &[Vec<u8>],
  oracle: &ToolOracle,
) {
  let distinct = 200usize;
  let mut mixed = Vec::with_capacity(distinct * 2);
  for idx in 0..distinct {
    mixed.push(ordered_ids[idx * 3].clone());
    mixed.push(hashed_tool_id(9, idx as u32));
  }
  let mixed_delta = check_tools_against_oracle(store, &mixed, oracle);
  assert!(
    mixed_delta.point > 0,
    "mixed batch must fire point gets: {mixed_delta:?}"
  );
  assert!(
    mixed_delta.total <= mixed.len() as u64,
    "mixed batch must do <= K reads: {mixed_delta:?}"
  );
  assert!(
    mixed_delta.rows_scanned <= mixed.len() as u64,
    "mixed batch must scan <= K rows: {mixed_delta:?}"
  );

  let absent: Vec<Vec<u8>> = (0..100_u32).map(|i| hashed_tool_id(7, i)).collect();
  let absent_delta = check_tools_against_oracle(store, &absent, oracle);
  assert!(
    absent_delta.point > 0,
    "all-absent batch must fire point gets: {absent_delta:?}"
  );
  assert!(
    absent_delta.total <= absent.len() as u64,
    "all-absent batch must do <= K reads: {absent_delta:?}"
  );
  assert!(
    absent_delta.rows_scanned <= absent.len() as u64,
    "all-absent batch must scan <= K rows: {absent_delta:?}"
  );

  let before_all = vec![vec![0x00, 0x00], vec![0x00, 0x01]];
  let early_done = check_tools_against_oracle(store, &before_all, oracle);
  assert_eq!(
    (early_done.scan, early_done.point),
    (1, 0),
    "asks exhausted on page 1 must break before point_fill_remaining: {early_done:?}"
  );
}

/// Asserts single-key, repeated single-unique-key, and empty asks execute 1, 1, and 0 point gets.
fn assert_single_and_empty_regimes(
  store: &mut Store,
  ordered_ids: &[Vec<u8>],
  oracle: &ToolOracle,
) {
  let single = check_tools_against_oracle(store, &ordered_ids[42..43], oracle);
  assert_eq!(
    (single.point, single.scan, single.rows_scanned),
    (1, 0, 0),
    "single-key ask must execute one point lookup"
  );
  let repeated_one = vec![ordered_ids[77].clone(); 6];
  let rep_one = check_tools_against_oracle(store, &repeated_one, oracle);
  assert_eq!(
    (rep_one.point, rep_one.scan, rep_one.rows_scanned),
    (1, 0, 0),
    "duplicate single-unique-key ask must execute one point lookup"
  );
  let empty = check_tools_against_oracle(store, &[], oracle);
  assert_eq!(empty.total, 0, "empty ask must do zero engine reads");
}

/// Asserts sparse random 20-byte SHA-1 lookups on a checkpointed on-disk trunk switch to O(K)
/// point gets instead of scanning the full prefix.
fn assert_on_disk_sparse_regime(store: &mut Store, ordered_ids: &[Vec<u8>], oracle: &ToolOracle) {
  // Shape: 250 random 20-byte hashes out of 12,000 on-disk rows (~48 rows/hit > 1 leaf page).
  let sparse_count = 250usize;
  let sparse: Vec<Vec<u8>> = ordered_ids[..sparse_count].to_vec();
  let delta = check_tools_against_oracle(store, &sparse, oracle);
  assert!(
    delta.point > 0,
    "on-disk sparse random SHA-1 ask must switch to point-get fast path: {delta:?}"
  );
  assert!(
    delta.rows_scanned <= sparse_count as u64,
    "on-disk sparse ask must scan O(K) rows (<= {sparse_count}), scanned {}",
    delta.rows_scanned
  );
  assert!(
    delta.total <= sparse_count as u64,
    "on-disk sparse ask must do <= {sparse_count} reads: {delta:?}"
  );
}

/// Asserts semi-dense on-disk asks (gap smaller than one leaf page of `I` rows) stay on the prefix
/// scan path until the final tail where branch-open + scan cost exceeds point lookup cost.
fn assert_on_disk_semi_dense_regime(store: &mut Store, oracle: &ToolOracle) {
  let step = 4usize;
  let semi_dense: Vec<Vec<u8>> = oracle
    .keys()
    .skip(SPARSE_ORACLE_BATCH)
    .step_by(step)
    .take(400)
    .cloned()
    .collect();
  let delta = check_tools_against_oracle(store, &semi_dense, oracle);
  assert!(
    delta.scan > 1,
    "on-disk semi-dense batch (gap {step} < rows_per_leaf) must stay on multi-page scan: {delta:?}"
  );
  assert!(
    delta.point <= (step * 2) as u64,
    "on-disk semi-dense batch must only switch to point gets on the final tail: {delta:?}"
  );
}

/// W10-A oracle & complexity gate: `Store::texts_by_tools` adapts cleanly between O(K) point
/// lookups on sparse random 20-byte SHA-1 batches and single-scan reads on dense contiguous spans,
/// matching an independent oracle across memtable and checkpointed on-disk trunk regimes as well
/// as duplicated, mixed, absent, single-key, and empty asks while proving both regimes fire via
/// non-vacuity counters.
#[test]
fn texts_by_tools_adapts_between_sparse_point_gets_and_dense_prefix_scans() {
  let dir = scratch("adaptive-by-tools");
  let mut store = open(&dir);
  let (ordered_ids, oracle) = land_hashed_revlog(&mut store, SPARSE_ORACLE_TOTAL);
  assert_sparse_random_regime(&mut store, &ordered_ids, &oracle);
  assert_dense_contiguous_regime(&mut store, &oracle);
  assert_duplicated_sparse_regime(&mut store, &ordered_ids, &oracle);
  assert_mixed_and_absent_regimes(&mut store, &ordered_ids, &oracle);
  assert_single_and_empty_regimes(&mut store, &ordered_ids, &oracle);
  store.checkpoint().unwrap();
  assert_on_disk_sparse_regime(&mut store, &ordered_ids, &oracle);
  assert_on_disk_semi_dense_regime(&mut store, &oracle);
  assert_dense_contiguous_regime(&mut store, &oracle);
  let _ = std::fs::remove_dir_all(&dir);
}

/// Deterministic xorshift PRNG for seeded variable-length key oracle tests.
fn next_seeded(state: &mut u64) -> u64 {
  *state ^= *state << 13;
  *state ^= *state >> 7;
  *state ^= *state << 17;
  *state
}

/// Lands one batch of arbitrary `tool_ids` under `path` at `seq` and updates `oracle`.
fn land_tool_batch(
  store: &mut Store,
  seq: u64,
  path: &[u8],
  tool_ids: &[Vec<u8>],
  oracle: &mut ToolOracle,
) {
  let staging = Staging::new(0);
  let mut payload = Vec::new();
  let mut entries = Vec::with_capacity(tool_ids.len());
  for (idx, tid) in tool_ids.iter().enumerate() {
    let text = format!("seq={seq}:idx={idx}:len={}\n", tid.len()).into_bytes();
    let offset = payload.len() as u64;
    payload.extend_from_slice(&text);
    entries.push(TextEntry {
      path: path.to_vec(),
      tool_id: tid.clone(),
      text: *blake3::hash(&text).as_bytes(),
      len: text.len() as u64,
      base: None,
      form: texts::Form::Raw,
      place: Place {
        payload: [0; 32],
        offset,
        len: text.len() as u64,
      },
    });
  }
  let payload_id = *blake3::hash(&payload).as_bytes();
  for entry in &mut entries {
    entry.place.payload = payload_id;
    if !entry.tool_id.is_empty() {
      oracle.entry(entry.tool_id.clone()).or_insert((
        entry.text,
        texts::TextRow {
          sequence: seq,
          len: entry.len,
          base: entry.base,
          place: entry.place,
          form: entry.form,
        },
      ));
    }
  }
  let section = texts::encode(&entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: seq,
        judged_over: seq - 1,
        grant: 1,
        work: seq,
        time_ns: seq,
        sections: 0,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&section)),
      ],
      &staging,
    )
    .unwrap();
}

/// Builds `count` deterministic variable-length (1..=25 B) keys from `rng`.
fn random_varlen_keys(rng: &mut u64, count: usize) -> Vec<Vec<u8>> {
  (0..count)
    .map(|_| {
      let len = (next_seeded(rng) % 25) as usize + 1;
      (0..len).map(|_| (next_seeded(rng) & 0xFF) as u8).collect()
    })
    .collect()
}

/// Returns adversarial variable-length tool ids covering NUL padding, 7/8/9-byte prefix edges,
/// shared 8-byte prefixes, non-ASCII, and `0xFF` sequences.
fn adversarial_edge_tool_ids() -> Vec<Vec<u8>> {
  vec![
    b"\x00".to_vec(),
    b"\x00\x00".to_vec(),
    b"\x00\x01".to_vec(),
    b"a".to_vec(),
    b"a\x00".to_vec(),
    b"a\x00\x00".to_vec(),
    b"a\x00\x01".to_vec(),
    b"a\x00\x00\x00\x00\x00\x00\x00".to_vec(),
    b"a\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
    b"a\x00\x00\x00\x00\x00\x00\x00\x01".to_vec(),
    b"ab".to_vec(),
    b"abcdefg".to_vec(),
    b"abcdefgh".to_vec(),
    b"abcdefgh\x00".to_vec(),
    b"abcdefgh\x01".to_vec(),
    b"abcdefgh1234567890".to_vec(),
    vec![0x80],
    vec![0x80, 0x00],
    vec![0x80, 0xFF],
    vec![0xFE; 8],
    vec![0xFF],
    vec![0xFF; 7],
    vec![0xFF; 8],
    vec![0xFF; 9],
    vec![0xFF; 24],
  ]
}

/// Verifies reversed/duplicated edge keys, empty tool ids, dense contiguous slices, sparse
/// boundary-duplicate asks, and seeded random batches against `oracle`.
fn assert_varlen_oracle_regime(
  store: &mut Store,
  path: &[u8],
  edge_probes: &[Vec<u8>],
  oracle: &ToolOracle,
  rng: &mut u64,
) {
  let mut rev_dup: Vec<Vec<u8>> = edge_probes.iter().rev().cloned().collect();
  rev_dup.extend(edge_probes.iter().cloned());
  check_path_tools_against_oracle(store, path, &rev_dup, oracle);
  check_path_tools_against_oracle(store, path, &[vec![], vec![]], oracle);
  check_path_tools_against_oracle(
    store,
    path,
    &[vec![], b"a".to_vec(), vec![], b"a\x00".to_vec()],
    oracle,
  );

  let sorted: Vec<Vec<u8>> = oracle.keys().cloned().collect();
  let dense_slice = &sorted[10..110];
  let dense_delta = check_path_tools_against_oracle(store, path, dense_slice, oracle);
  assert_eq!(
    (dense_delta.scan, dense_delta.point),
    (1, 0),
    "dense variable-length contiguous slice must complete in one scan: {dense_delta:?}"
  );

  let boundary_sparse = vec![
    sorted[0].clone(),
    sorted[2].clone(),
    sorted[2].clone(),
    sorted[sorted.len() - 1].clone(),
    sorted[sorted.len() - 1].clone(),
    sorted[0].clone(),
  ];
  let sparse_delta = check_path_tools_against_oracle(store, path, &boundary_sparse, oracle);
  assert!(
    sparse_delta.point > 0,
    "sparse variable-length ask spanning keyspace must fire point gets: {sparse_delta:?}"
  );

  for _ in 0..24 {
    let ask_len = (next_seeded(rng) % 48) as usize;
    let mut asked = Vec::with_capacity(ask_len);
    for _ in 0..ask_len {
      if next_seeded(rng).is_multiple_of(4) {
        let len = (next_seeded(rng) % 12) as usize;
        asked.push((0..len).map(|_| (next_seeded(rng) & 0xFF) as u8).collect());
      } else {
        asked.push(sorted[(next_seeded(rng) as usize) % sorted.len()].clone());
      }
    }
    check_path_tools_against_oracle(store, path, &asked, oracle);
  }
}

/// W10-A R1 P4 (variable-length / prefix / empty / non-ASCII / `0xFF` oracle): Do: land
/// adversarial variable-length keys (NUL-padded prefixes, 7/8/9-byte shared-prefix edges,
/// non-ASCII, `0xFF`, plus seeded variable-length fillers) across memtable, single-checkpoint
/// trunk, and multi-branch checkpointed trunk + memtable delta; query dense, sparse, empty,
/// duplicated, and randomized batches.
///
/// Expect: every answer equals the independent `ToolOracle` byte-for-byte, with dense slices
/// completing in one scan and sparse spans firing point gets.
#[test]
fn texts_by_tools_matches_oracle_on_variable_length_prefix_and_edge_ids() {
  let dir = scratch("varlen-edge-tools");
  let mut store = open(&dir);
  let mut oracle = ToolOracle::new();
  let path = b"varlen-revlog";
  let mut rng = 0xDEAD_BEEF_CAFE_1234_u64;

  let mut edge_probes = adversarial_edge_tool_ids();
  let mut batch1 = edge_probes.clone();
  batch1.extend(random_varlen_keys(&mut rng, 200));
  land_tool_batch(&mut store, 1, path, &batch1, &mut oracle);
  let batch2 = random_varlen_keys(&mut rng, 200);
  land_tool_batch(&mut store, 2, path, &batch2, &mut oracle);
  edge_probes.extend([vec![], b"a\x00\x02".to_vec(), vec![0xFF; 25]]);

  assert_varlen_oracle_regime(&mut store, path, &edge_probes, &oracle, &mut rng);
  store.checkpoint().unwrap();
  assert_varlen_oracle_regime(&mut store, path, &edge_probes, &oracle, &mut rng);

  let batch3 = random_varlen_keys(&mut rng, 200);
  land_tool_batch(&mut store, 3, path, &batch3, &mut oracle);
  store.checkpoint().unwrap();
  let batch4 = vec![b"a\x00\x00\x01".to_vec(), b"zzz-mem".to_vec()];
  land_tool_batch(&mut store, 4, path, &batch4, &mut oracle);
  assert_varlen_oracle_regime(&mut store, path, &edge_probes, &oracle, &mut rng);
  let _ = std::fs::remove_dir_all(&dir);
}

/// Overwrites the `I` rows for `tool_ids` in `dir/rows` with malformed short values while
/// preserving the checkpointed `applied` offset so `Store::open` succeeds and `texts_by_tools`
/// encounters the damaged rows directly.
fn corrupt_tool_rows_on_disk(dir: &Path, path: &[u8], tool_ids: &[&[u8]]) {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).unwrap();
  let raw = root.open_file("rows").unwrap();
  let file = DeviceFile::adopt(
    raw,
    &root.path_of("rows"),
    CachingRequest::Buffered,
    Alignment::BYTE,
  )
  .unwrap();
  let page_size = file.layout_block().get();
  let extent_pages = ((128 << 10) / page_size) as u32;
  let max_extents = (1u64 << 30) / (u64::try_from(page_size).unwrap() * u64::from(extent_pages));
  let (mut db, applied) = ShardDb::open(
    file,
    EngineConfig {
      page_size,
      extent_pages,
      max_extents,
    },
    8 << 20,
    TrunkConfig {
      fanout: 8,
      leaf_entries: (8 << 20) / 85,
    },
  )
  .unwrap();
  let hash = *blake3::hash(path).as_bytes();
  for tool_id in tool_ids {
    let mut key = Vec::with_capacity(49 + tool_id.len());
    key.push(b'I');
    key.extend_from_slice(&1u128.to_be_bytes());
    key.extend_from_slice(&hash);
    key.extend_from_slice(tool_id);
    db.put(&key, b"corrupt-short-value").unwrap();
  }
  db.checkpoint(applied).unwrap();
}

/// W10-A R1 P4 (`StoreError::BadRow` propagation across scan-to-point-get transition): Do: land
/// 500 sorted `I` rows, checkpoint, corrupt `I` values at key 0 (page-1 head), key 2 (page-1
/// boundary), and key 450 (sparse tail reached after switching to `point_fill_remaining`), then
/// reopen `Store` and query clean neighbors plus each corrupt position.
///
/// Expect: clean sparse neighbors succeed and prove the scan-to-point-get transition fires
/// (`scan == 1`, `point > 0`); every ask hitting a corrupt row (scan head, page-1 boundary with
/// duplicates, sparse point-get tail, or single-key fast path) propagates `Err(StoreError::BadRow)`.
#[test]
fn texts_by_tools_propagates_bad_row_across_scan_and_point_get_transition() {
  let dir = scratch("corrupt-tool-transition");
  let path = b"corrupt-transition";
  let keys: Vec<Vec<u8>> = (0..500u32)
    .map(|idx| format!("k{idx:04}").into_bytes())
    .collect();
  let mut oracle = ToolOracle::new();
  {
    let mut store = open(&dir);
    land_tool_batch(&mut store, 1, path, &keys, &mut oracle);
    store.checkpoint().unwrap();
  }

  corrupt_tool_rows_on_disk(&dir, path, &[&keys[450]]);
  let mut store = open(&dir);
  let clean_sparse = vec![
    keys[0].clone(),
    keys[200].clone(),
    keys[449].clone(),
    keys[451].clone(),
  ];
  let clean_delta = check_path_tools_against_oracle(&mut store, path, &clean_sparse, &oracle);
  assert!(
    clean_delta.scan == 1 && clean_delta.point > 0,
    "clean sparse ask must exercise scan->point transition: {clean_delta:?}"
  );
  let tail_err = store.texts_by_tools(
    1,
    path,
    &[keys[0].clone(), keys[200].clone(), keys[450].clone()],
  );
  assert!(
    matches!(tail_err, Err(StoreError::BadRow)),
    "corrupt sparse tail row must return BadRow, got {tail_err:?}"
  );
  let single_err = store.texts_by_tools(1, path, &keys[450..451]);
  assert!(
    matches!(single_err, Err(StoreError::BadRow)),
    "corrupt single-key lookup must return BadRow, got {single_err:?}"
  );
  drop(store);

  corrupt_tool_rows_on_disk(&dir, path, &[&keys[2]]);
  let mut store = open(&dir);
  let boundary_ask = vec![
    keys[0].clone(),
    keys[2].clone(),
    keys[2].clone(),
    keys[400].clone(),
  ];
  let boundary_err = store.texts_by_tools(1, path, &boundary_ask);
  assert!(
    matches!(boundary_err, Err(StoreError::BadRow)),
    "corrupt page-1 boundary row must return BadRow, got {boundary_err:?}"
  );
  drop(store);

  corrupt_tool_rows_on_disk(&dir, path, &[&keys[0]]);
  let mut store = open(&dir);
  let head_err = store.texts_by_tools(1, path, &[keys[0].clone(), keys[100].clone()]);
  assert!(
    matches!(head_err, Err(StoreError::BadRow)),
    "corrupt page-1 head row must return BadRow, got {head_err:?}"
  );
  let _ = std::fs::remove_dir_all(&dir);
}
