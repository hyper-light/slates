//! Tests of `getbundle` (A-619 part 2). The golden: the three sessions stock `hg serve --stdio` 7.2 answered
//! (`fixtures/serve/make-serve-fixtures.sh`: a clone; a pull after a public change under a bookmark; an incoming after
//! a draft one), each `getbundle` asked again of a store rebuilt from what 7.2 had sent up to it, and the answers
//! compared by meaning: the same parts with the same parameters, every payload but the changegroup byte for byte, and
//! the changegroup as each revision's node, parents, link, flags and full text in order, every node the hash of its
//! parents and text. The model: on generated histories with files, what this module sends and what 7.2's packer,
//! stated literally, sends (each manifest's delta read against the parent it is stored against, or whole) agree on
//! every manifest and on every file revision the client lacks. Hostile requests, and a store that lost a text, are
//! refused by kind.

use super::super::discovery::head_revs;
use super::super::pull::{self, Outgoing};
use super::super::session::{self, Refused, Step};
use super::super::tests::{
  Changeset, History, ancestors, at, captured, hex, history, joined, node_for, room,
};
use super::super::{Refusal, Repository, Rev};
use super::{Asked, Linked as Walked, Logged, Store, changegroup, getbundle};
use crate::bundle2::{Bundle2, Param, Part};
use crate::capabilities;
use crate::changegroup::{Changegroup, Revision, Version};
use crate::manifest::{self, Flag};
use crate::obsmarkers::{self, Marker};
use crate::phases::Phase;
use crate::ssh::{self, Read};
use crate::wire::{Arguments, Spec};
use crate::{Admission, NULL_NODE, Node, PastAdmission, changeset, delta, node};
use proptest::prelude::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// A revision of a manifest or file log the test's store keeps.
#[derive(Clone, Debug)]
struct Kept {
  position: u64,
  parents: [Node; 2],
  link: Node,
  flags: u16,
  text: Vec<u8>,
}

impl Kept {
  fn logged(&self) -> Logged<'_> {
    Logged {
      position: self.position,
      parents: self.parents,
      link: self.link,
      flags: self.flags,
      text: Cow::Borrowed(&self.text),
    }
  }
}

/// A manifest or file log: each revision by node.
type Log = HashMap<Node, Kept>;

/// The test's [`Store`]: a served view with its changeset texts, its manifest and file logs, and its markers, each
/// marker alone in a payload of its own.
#[derive(Clone, Debug, Default)]
pub(crate) struct Served {
  history: History,
  changesets: HashMap<Node, Vec<u8>>,
  manifests: Log,
  files: HashMap<Vec<u8>, Log>,
  markers: Vec<Vec<u8>>,
  /// Whether its file revisions' texts are lost while their logs still list them, as an index whose content store lost
  /// them would answer.
  files_lost: bool,
  /// Whether its changeset store keeps each file revision after a log's first as its delta against the one before it in
  /// the log, as a push's changegroup usually brings it (A-767 C1), rather than whole.
  stored_deltas: bool,
  /// Whether its changeset store keeps no row of a file revision while its logs still list each.
  rows_lost: bool,
  /// Whether changelog and manifest texts are let go to the changeset store (goal 93 C1 (1)), so
  /// `changeset_text` / `manifest` return `Ok(None)` and `stored_now` serves `CHANGELOG_PATH` and
  /// `MANIFEST_PATH`.
  logs_away: bool,
  /// The rows a fetch's step may ask at once ([`Store::rows_a_step`]); none: as many as the room holds.
  rows_a_step: Option<u64>,
  /// The rows each rows' ask named, in order: what the walk asked of its store.
  rows_asked: std::cell::RefCell<Vec<usize>>,
  /// When set, stores each changeset after rev 0 as a delta against the changeset before it.
  changeset_stored_deltas: bool,
  /// When set, reports a nonexistent delta base hash for this changelog revision to test `NULL_NODE` fallback.
  absent_changeset_base: Option<Rev>,
  /// When set, reports a nonexistent delta base hash for this manifest position to test `NULL_NODE` fallback.
  absent_manifest_base: Option<u64>,
  /// Optional finite `StepCopy.bytes` override for testing `Answering::step_walk` coalescing.
  step_copy_bytes: Option<u64>,
}

impl Repository for Served {
  fn markers(&self) -> impl Iterator<Item = Marker<'_>> {
    self.markers.iter().flat_map(|payload| {
      obsmarkers::decode(payload)
        .ok()
        .into_iter()
        .flat_map(|markers| markers.iter())
    })
  }

  fn count(&self) -> Rev {
    self.history.count()
  }
  fn node(&self, rev: Rev) -> Option<Node> {
    self.history.node(rev)
  }
  fn rev(&self, node: &Node) -> Option<Rev> {
    self.history.rev(node)
  }
  fn parents(&self, rev: Rev) -> [Option<Rev>; 2] {
    self.history.parents(rev)
  }
  fn branch(&self, rev: Rev) -> &[u8] {
    self.history.branch(rev)
  }
  fn closes(&self, rev: Rev) -> bool {
    self.history.closes(rev)
  }
  fn phase(&self, rev: Rev) -> Phase {
    self.history.phase(rev)
  }
  fn publishing(&self) -> bool {
    self.history.publishing()
  }
  fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
    self.history.bookmarks()
  }
  fn draft_roots(&self) -> impl Iterator<Item = Node> {
    self.history.draft_roots()
  }

  fn tags_file(
    &self,
    _rev: crate::serve::Rev,
    _admission: &mut crate::Admission,
  ) -> Result<Option<Node>, crate::serve::Refusal> {
    Ok(None)
  }
}

impl Served {
  /// The revision before `kept` in its log, where the store keeps deltas ([`Served::stored_deltas`]).
  fn before<'l>(&self, log: &'l Log, kept: &Kept) -> Option<&'l Kept> {
    if !self.stored_deltas {
      return None;
    }
    let position = kept.position.checked_sub(1)?;
    log.values().find(|other| other.position == position)
  }
  /// The changeset before `rev` when `changeset_stored_deltas` is enabled.
  fn changeset_before(&self, rev: Rev) -> Option<&Vec<u8>> {
    if !self.changeset_stored_deltas {
      return None;
    }
    let prev = rev.checked_sub(1)?;
    let prev_node = self.history.node(prev)?;
    self.changesets.get(&prev_node)
  }

  /// Looks up a single stored row for `(path, node)` in the mock changeset store.
  fn stored_row(&self, path: &[u8], node: &Node) -> Option<crate::render::StoredRevision> {
    use crate::render::{StoredPlace, StoredRevision};
    if path == crate::push::intake::CHANGELOG_PATH {
      let text = self.changesets.get(node)?;
      let identity = *blake3::hash(text).as_bytes();
      let rev = self.history.rev(node);
      let (base, offset) = if rev.is_some() && rev == self.absent_changeset_base {
        (Some(*blake3::hash(b"absent-changeset-base").as_bytes()), 0)
      } else if let Some(prev) = rev.and_then(|rev| self.changeset_before(rev)) {
        (Some(*blake3::hash(prev).as_bytes()), 1)
      } else {
        (None, 0)
      };
      return Some(StoredRevision {
        text: identity,
        base,
        place: StoredPlace {
          payload: identity,
          offset,
          len: u64::try_from(
            text.len()
              + if offset == 1 {
                delta::HUNK_HEADER_LEN
              } else {
                0
              },
          )
          .unwrap(),
          chunk: false,
        },
      });
    }
    let log = if path == crate::push::intake::MANIFEST_PATH {
      &self.manifests
    } else {
      self.files.get(path)?
    };
    let kept = log.get(node).filter(|_| {
      path == crate::push::intake::MANIFEST_PATH || (!self.files_lost && !self.rows_lost)
    })?;
    let identity = *blake3::hash(&kept.text).as_bytes();
    let absent_manifest = path == crate::push::intake::MANIFEST_PATH
      && self.absent_manifest_base == Some(kept.position);
    let before = if absent_manifest {
      None
    } else {
      self.before(log, kept)
    };
    let base = if absent_manifest {
      Some(*blake3::hash(b"absent-manifest-base").as_bytes())
    } else {
      before.map(|before| *blake3::hash(&before.text).as_bytes())
    };
    Some(StoredRevision {
      text: identity,
      base,
      // A delta's place is told from a whole's by its offset: the test store's own convention.
      place: StoredPlace {
        payload: identity,
        offset: u64::from(before.is_some()),
        len: u64::try_from(kept.text.len() + before.map_or(0, |_| delta::HUNK_HEADER_LEN)).unwrap(),
        chunk: false,
      },
    })
  }

  /// Resolves one stored chunk for `place` in the mock changeset store.
  fn stored_chunk(&self, place: &crate::render::StoredPlace) -> Option<Vec<u8>> {
    let found_file = self
      .files
      .values()
      .flat_map(|log| log.values().map(move |kept| (log, kept)))
      .find(|(_, kept)| *blake3::hash(&kept.text).as_bytes() == place.payload);
    let found_manifest = self
      .manifests
      .values()
      .find(|kept| *blake3::hash(&kept.text).as_bytes() == place.payload)
      .map(|kept| (&self.manifests, kept));
    if let Some((log, kept)) = found_file.or(found_manifest) {
      let mut chunk = Vec::new();
      match self.before(log, kept).filter(|_| place.offset == 1) {
        Some(before) => delta::encode_lines(&before.text, &kept.text, &mut chunk).ok()?,
        // A stored whole is its raw text (the store's contract, A-767 C1).
        None => chunk.extend_from_slice(&kept.text),
      }
      return Some(chunk);
    }
    let (node, text) = self
      .changesets
      .iter()
      .find(|(_, text)| *blake3::hash(text).as_bytes() == place.payload)?;
    if place.offset == 1
      && let Some(prev) = self
        .history
        .rev(node)
        .and_then(|rev| self.changeset_before(rev))
    {
      let mut chunk = Vec::new();
      delta::encode_lines(prev, text, &mut chunk).ok()?;
      return Some(chunk);
    }
    Some(text.clone())
  }
}

impl Store for Served {
  fn rows_a_step(&self) -> u64 {
    self.rows_a_step.unwrap_or(u64::MAX)
  }
  fn text_bytes_a_step(&self) -> u64 {
    u64::MAX
  }

  fn step_copy(&self) -> crate::render::StepCopy {
    crate::render::StepCopy::unlearned(
      self.step_copy_bytes.unwrap_or(u64::MAX),
      super::super::tests::TEST_LINE,
    )
  }

  /// The test's changeset store answered at once (A-767 C1): each revision kept as its whole or delta,
  /// its identity the plain BLAKE3 of its text, its place named by that identity; none where lost.
  fn stored_now(&self, want: &crate::render::Want) -> Option<super::Given> {
    use crate::render::Want;
    match want {
      Want::Rows { logs } => {
        self
          .rows_asked
          .borrow_mut()
          .push(logs.iter().map(|(_, nodes)| nodes.len()).sum());
        let rows = logs
          .iter()
          .map(|(path, nodes)| {
            nodes
              .iter()
              .map(|node| self.stored_row(path, node))
              .collect()
          })
          .collect();
        Some(super::Given::Rows(rows))
      }
      Want::Chunks { places } => {
        let chunks: Option<Vec<Vec<u8>>> = places.iter().map(|p| self.stored_chunk(p)).collect();
        Some(super::Given::Chunks(chunks?))
      }
      Want::Texts { texts, most } => {
        let mut made = Vec::new();
        let mut total = 0_u64;
        for identity in texts {
          let bytes = self
            .files
            .values()
            .flat_map(|log| log.values().map(|kept| kept.text.as_slice()))
            .chain(self.manifests.values().map(|kept| kept.text.as_slice()))
            .chain(self.changesets.values().map(Vec::as_slice))
            .find(|text| blake3::hash(text).as_bytes() == identity)?;
          total = total.saturating_add(u64::try_from(bytes.len()).unwrap());
          if total > *most {
            return Some(super::Given::TextsPast);
          }
          made.push(bytes.to_vec());
        }
        Some(super::Given::Texts(made))
      }
    }
  }

  fn changeset_text(
    &self,
    rev: Rev,
    _room: &mut Admission,
  ) -> Result<Option<Cow<'_, [u8]>>, PastAdmission> {
    if self.logs_away {
      return Ok(None);
    }
    let text = self
      .history
      .node(rev)
      .and_then(|node| self.changesets.get(&node));
    Ok(text.map(|text| Cow::Borrowed(text.as_slice())))
  }
  fn manifest(
    &self,
    node: &Node,
    _room: &mut Admission,
  ) -> Result<Option<Logged<'_>>, PastAdmission> {
    if self.logs_away {
      return Ok(None);
    }
    Ok(self.manifests.get(node).map(Kept::logged))
  }
  fn manifest_entry(&self, node: &Node) -> Option<super::FileEntry> {
    let kept = self.manifests.get(node)?;
    Some(super::FileEntry {
      position: kept.position,
      parents: kept.parents,
      link: kept.link,
      flags: kept.flags,
    })
  }
  fn file_entry(&self, path: &[u8], node: &Node) -> Option<super::FileEntry> {
    let logged = self
      .files
      .get(path)
      .and_then(|log| log.get(node))
      .filter(|_| !self.files_lost)
      .map(Kept::logged)?;
    Some(super::FileEntry {
      position: logged.position,
      parents: logged.parents,
      link: logged.link,
      flags: logged.flags,
    })
  }

  fn holds_manifest(&self, node: &Node) -> bool {
    self.manifests.contains_key(node)
  }

  fn log_text_len(&self, log: super::WholeLog, node: &Node) -> Option<u64> {
    if !self.logs_away {
      return None;
    }
    let len = match log {
      super::WholeLog::Changelog => self.changesets.get(node)?.len(),
      super::WholeLog::Manifest => self.manifests.get(node)?.text.len(),
    };
    u64::try_from(len).ok()
  }

  fn serves_every_changeset(&self) -> bool {
    true
  }

  fn manifest_linked(&self, position: u64) -> Option<Walked> {
    let (node, kept) = self
      .manifests
      .iter()
      .find(|(_, kept)| kept.position == position)?;
    Some(Walked {
      node: *node,
      link: self.history.rev(&kept.link),
    })
  }

  fn file_linked_from(&self, (path, position): (&[u8], u64)) -> Option<(Vec<u8>, u64, Walked)> {
    self
      .files
      .iter()
      .flat_map(|(name, log)| {
        log
          .iter()
          .map(move |(node, kept)| ((name.as_slice(), kept.position), *node, kept.link))
      })
      .filter(|((name, at), _, _)| (*name, *at) >= (path, position))
      .min_by(|left, right| left.0.cmp(&right.0))
      .map(|((name, at), node, link)| {
        (
          name.to_vec(),
          at,
          Walked {
            node,
            link: self.history.rev(&link),
          },
        )
      })
  }
}

/// Which log a revision belongs to.
#[derive(Clone, Copy)]
enum Named<'a> {
  Changelog,
  Manifests,
  File(&'a [u8]),
}

impl Served {
  /// A manifest's entries by path; none for the null manifest or one the store lacks.
  fn entries(&self, manifest_node: &Node) -> BTreeMap<Vec<u8>, Node> {
    self
      .manifests
      .get(manifest_node)
      .map_or_else(BTreeMap::new, |kept| {
        manifest::decode(&kept.text)
          .unwrap()
          .map(|entry| (entry.path.to_vec(), entry.node))
          .collect()
      })
  }

  /// A revision's full text as the store keeps it.
  fn text(&self, named: Named<'_>, node: &Node) -> Vec<u8> {
    match named {
      Named::Changelog => self.changesets[node].clone(),
      Named::Manifests => self.manifests[node].text.clone(),
      Named::File(path) => self.files[path][node].text.clone(),
    }
  }

  /// Takes in one answer 7.2 sent: each changegroup revision kept with its full text, and each marker kept once.
  fn take(&mut self, stream: &[u8]) {
    let bundle = Bundle2::decode(stream, &mut room()).unwrap();
    for (index, part) in bundle.top_level() {
      let payload = bundle.payload_bytes(index, &mut room()).unwrap();
      if part.is(b"changegroup") {
        let version = Version::from_part_param(part.param(b"version")).unwrap();
        self.take_changegroup(&Changegroup::decode(&payload, version, &mut room()).unwrap());
      } else if part.is(b"obsmarkers") {
        self.take_markers(&payload);
      }
    }
  }

  /// Keeps a changegroup's revisions, each text its delta applied to its base's (a revision kept before, or the
  /// null base's empty text), each log's positions in the order the revisions came.
  fn take_changegroup(&mut self, changegroup: &Changegroup<'_>) {
    for revision in changegroup.group(&changegroup.changelog) {
      let text = rebuilt(
        revision,
        self.changesets.get(&revision.base).map(Vec::as_slice),
      );
      self.changesets.insert(revision.node, text);
    }
    for revision in changegroup.group(&changegroup.manifests) {
      let base = self.manifests.get(&revision.base);
      let text = rebuilt(revision, base.map(|kept| kept.text.as_slice()));
      keep(&mut self.manifests, revision, text);
    }
    for group in &changegroup.files {
      let log = self.files.entry(group.name.to_vec()).or_default();
      for revision in changegroup.group(&group.revisions) {
        let text = rebuilt(
          revision,
          log.get(&revision.base).map(|kept| kept.text.as_slice()),
        );
        keep(log, revision, text);
      }
    }
  }

  /// Keeps each marker of a payload alone in its payload's format, once.
  fn take_markers(&mut self, payload: &[u8]) {
    let markers = obsmarkers::decode(payload).unwrap();
    for marker in markers.iter() {
      let mut alone = Vec::new();
      obsmarkers::encode(markers.format(), &[marker], &mut alone).unwrap();
      if !self.markers.contains(&alone) {
        self.markers.push(alone);
      }
    }
  }
}

/// A revision's full text: its delta applied to its base's text, the null base's empty.
fn rebuilt(revision: &Revision<'_>, base: Option<&[u8]>) -> Vec<u8> {
  let base = if revision.base == NULL_NODE {
    &[][..]
  } else {
    base.unwrap()
  };
  delta::apply(base, revision.data, &mut room()).unwrap()
}

/// Keeps a revision in its log at the next position, once.
fn keep(log: &mut Log, revision: &Revision<'_>, text: Vec<u8>) {
  let position = u64::try_from(log.len()).unwrap();
  log.entry(revision.node).or_insert(Kept {
    position,
    parents: [revision.p1, revision.p2],
    link: revision.link,
    flags: revision.flags,
    text,
  });
}

/// One session the script captured: what the client wrote, what the server answered, and the served view and its
/// bookmarks as the script dumped them before it.
#[derive(Clone, Copy)]
struct Session {
  client: &'static [u8],
  server: &'static [u8],
  state: &'static str,
  bookmarks: &'static str,
}

/// The sessions, in the order the script ran them.
const SESSIONS: [Session; 3] = [
  Session {
    client: include_bytes!("../../fixtures/serve/session-clone.client"),
    server: include_bytes!("../../fixtures/serve/session-clone.server"),
    state: include_str!("../../fixtures/serve/state-clone.txt"),
    bookmarks: include_str!("../../fixtures/serve/bookmarks-clone.txt"),
  },
  Session {
    client: include_bytes!("../../fixtures/serve/session-pull.client"),
    server: include_bytes!("../../fixtures/serve/session-pull.server"),
    state: include_str!("../../fixtures/serve/state-pull.txt"),
    bookmarks: include_str!("../../fixtures/serve/bookmarks-pull.txt"),
  },
  Session {
    client: include_bytes!("../../fixtures/serve/session-incoming.client"),
    server: include_bytes!("../../fixtures/serve/session-incoming.server"),
    state: include_str!("../../fixtures/serve/state-incoming.txt"),
    bookmarks: include_str!("../../fixtures/serve/bookmarks-incoming.txt"),
  },
];

/// 7.2's argument spec for each command the sessions send (`wireprotov1server`).
fn spec(command: &[u8]) -> Spec<'static> {
  Spec(match command {
    b"between" => b"pairs",
    b"protocaps" => b"caps",
    b"batch" => b"cmds *",
    b"known" => b"nodes *",
    b"getbundle" => b"*",
    b"listkeys" => b"namespace",
    _ => b"",
  })
}

/// A request: its command's name and its arguments.
type Request<'a> = (&'a [u8], Arguments<'a>);

/// A session's requests, read with the SSH version 1 codec.
fn requests(mut client: &[u8]) -> Vec<Request<'_>> {
  let longest = b"getbundle".len();
  let mut requests = Vec::new();
  while !client.is_empty() {
    let Ok(Read::Done(command, used)) = ssh::command(client, longest) else {
      panic!("a whole command line");
    };
    client = &client[used..];
    let Ok(Read::Done(arguments, used)) = ssh::arguments(client, spec(command), &mut room()) else {
      panic!("whole arguments");
    };
    client = &client[used..];
    requests.push((command, arguments));
  }
  requests
}

/// The server's answers, one for each request: a string, `<length>\n<value>`, but for `getbundle` the raw bundle2
/// stream, which ends itself.
fn answers<'s>(mut server: &'s [u8], requests: &[Request<'_>]) -> Vec<&'s [u8]> {
  let mut answers = Vec::new();
  for (command, _) in requests {
    let (answer, used) = if *command == b"getbundle" {
      let len = stream_len(server);
      (&server[..len], len)
    } else {
      let Ok(Read::Done(value, used)) = ssh::string(server, &room()) else {
        panic!("a whole answer");
      };
      (value, used)
    };
    answers.push(answer);
    server = &server[used..];
  }
  assert!(server.is_empty(), "every answer read");
  answers
}

/// The length of the bundle2 stream at the front of `bytes`: its magic and parameters, then each part's header and
/// payload chunks, up to the empty header that ends it (7.2's answers interrupt no part).
fn stream_len(bytes: &[u8]) -> usize {
  let word = |at: usize| {
    let field: [u8; 4] = bytes[at..at + 4].try_into().unwrap();
    usize::try_from(i32::from_be_bytes(field)).unwrap()
  };
  let mut at = 8 + word(4);
  loop {
    let header = word(at);
    at += 4;
    if header == 0 {
      return at;
    }
    at += header;
    loop {
      let chunk = word(at);
      at += 4 + chunk;
      if chunk == 0 {
        break;
      }
    }
  }
}

/// A `getbundle`'s arguments as [`Asked`].
fn asked<'a>(arguments: &Arguments<'a>) -> Asked<'a> {
  Asked {
    heads: arguments.entry(b"heads").unwrap_or_default(),
    common: arguments.entry(b"common").unwrap_or_default(),
    bundlecaps: arguments.entry(b"bundlecaps").unwrap_or_default(),
    cg: arguments.entry(b"cg"),
    phases: arguments.entry(b"phases"),
    bookmarks: arguments.entry(b"bookmarks"),
    obsmarkers: arguments.entry(b"obsmarkers"),
    listkeys: arguments.entry(b"listkeys"),
    stream: arguments.entry(b"stream"),
  }
}

/// One revision by meaning: its node, parents, link, flags and full text.
type Meant = (Node, [Node; 2], Node, u16, Vec<u8>);

/// A changegroup by meaning: the changelog's revisions, the manifests', and each file group's path and revisions.
#[derive(Debug, PartialEq, Eq)]
struct Meaning {
  changelog: Vec<Meant>,
  manifests: Vec<Meant>,
  files: Vec<(Vec<u8>, Vec<Meant>)>,
}

/// A changegroup's meaning, each revision's full text from `text`.
fn meaning(
  changegroup: &Changegroup<'_>,
  text: impl Fn(Named<'_>, &Revision<'_>) -> Vec<u8>,
) -> Meaning {
  let meant = |named: Named<'_>, revisions: &[Revision<'_>]| -> Vec<Meant> {
    revisions
      .iter()
      .map(|revision| {
        let parents = [revision.p1, revision.p2];
        (
          revision.node,
          parents,
          revision.link,
          revision.flags,
          text(named, revision),
        )
      })
      .collect()
  };
  Meaning {
    changelog: meant(Named::Changelog, changegroup.group(&changegroup.changelog)),
    manifests: meant(Named::Manifests, changegroup.group(&changegroup.manifests)),
    files: changegroup
      .files
      .iter()
      .map(|group| {
        let revisions = changegroup.group(&group.revisions);
        (
          group.name.to_vec(),
          meant(Named::File(group.name), revisions),
        )
      })
      .collect(),
  }
}

/// A full text this module sent: one hunk against the null base.
fn full_text(revision: &Revision<'_>) -> Vec<u8> {
  assert_eq!(
    revision.base, NULL_NODE,
    "every revision against the null base"
  );
  delta::apply(&[], revision.data, &mut room()).unwrap()
}

/// Whether every revision's node is the hash of its parents and full text.
fn hashes_hold(meaning: &Meaning) -> bool {
  let files = meaning.files.iter().flat_map(|(_, revisions)| revisions);
  meaning
    .changelog
    .iter()
    .chain(&meaning.manifests)
    .chain(files)
    .all(|(revision, [p1, p2], _, _, text)| {
      node::compute(p1, p2, text).is_ok_and(|hash| hash == *revision)
    })
}

/// A part's header: its id, its type as sent, and its mandatory and advisory parameters.
type Header = (
  u32,
  Vec<u8>,
  Vec<(Vec<u8>, Vec<u8>)>,
  Vec<(Vec<u8>, Vec<u8>)>,
);

/// Every top-level part's header.
fn headers(bundle: &Bundle2<'_>) -> Vec<Header> {
  let owned = |params: &[Param<'_>]| -> Vec<(Vec<u8>, Vec<u8>)> {
    params
      .iter()
      .map(|param| (param.key.to_vec(), param.value.to_vec()))
      .collect()
  };
  bundle
    .top_level()
    .map(|(_, part)| {
      (
        part.id,
        part.kind.to_vec(),
        owned(part.mandatory()),
        owned(part.advisory()),
      )
    })
    .collect()
}

/// Checks one `getbundle` against 7.2's answer: the stream's parameters, every part's header, each payload byte for
/// byte but the changegroup's, which is compared by meaning.
fn check_getbundle(served: &Served, arguments: &Arguments<'_>, theirs: &[u8]) {
  let mut ours = Vec::new();
  getbundle(served, &asked(arguments), &mut room(), &mut ours).unwrap();
  check_streams(served, &ours, theirs);
}

/// Checks a bundle2 stream against 7.2's: its parameters, every part's header, each payload byte for byte but the
/// changegroup's, which is compared by meaning.
pub(crate) fn check_streams(served: &Served, ours: &[u8], theirs: &[u8]) {
  let ours = Bundle2::decode(ours, &mut room()).unwrap();
  let theirs = Bundle2::decode(theirs, &mut room()).unwrap();
  assert_eq!(
    (&ours.params, headers(&ours)),
    (&theirs.params, headers(&theirs))
  );
  for ((index, part), (their_index, _)) in ours.top_level().zip(theirs.top_level()) {
    let our_payload = ours.payload_bytes(index, &mut room()).unwrap();
    let their_payload = theirs.payload_bytes(their_index, &mut room()).unwrap();
    if part.is(b"changegroup") {
      check_changegroup(served, part, &our_payload, &their_payload);
    } else {
      assert_eq!(
        our_payload,
        their_payload,
        "{}",
        String::from_utf8_lossy(part.kind)
      );
    }
  }
}

/// Checks a changegroup against 7.2's by meaning, every node of ours the hash of its parents and text.
fn check_changegroup(served: &Served, part: &Part<'_>, ours: &[u8], theirs: &[u8]) {
  let version = Version::from_part_param(part.param(b"version")).unwrap();
  let ours = Changegroup::decode(ours, version, &mut room()).unwrap();
  let theirs = Changegroup::decode(theirs, version, &mut room()).unwrap();
  let ours = meaning(&ours, |_, revision| full_text(revision));
  let theirs = meaning(&theirs, |named, revision| {
    served.text(named, &revision.node)
  });
  assert!(
    hashes_hold(&ours),
    "every node the hash of its parents and text"
  );
  assert_eq!(ours, theirs);
}

/// Checks a `listkeys` against 7.2's answer, byte for byte.
fn check_listkeys(served: &Served, arguments: &Arguments<'_>, theirs: &[u8]) {
  let namespace = arguments.get(spec(b"listkeys"), b"namespace").unwrap();
  let mut ours = Vec::new();
  pull::listkeys(served, namespace, &mut room(), &mut ours).unwrap();
  assert_eq!(
    String::from_utf8_lossy(&ours),
    String::from_utf8_lossy(theirs)
  );
}

/// AC-HG.1 (golden), A-619: do replay the clone, pull and incoming sessions of stock `hg serve --stdio` 7.2, each
/// `getbundle` asked again of a store holding what 7.2 had sent up to it, and the incoming's closing `listkeys` of the
/// phases. Expect each `getbundle` answered as 7.2 meant it: the clone's ten changesets, nine manifests (a closed
/// branch's head reuses its parent's) and their files, then the bookmarks, the bookmarks' keys, the amend's marker and
/// the phase heads; the pull's one public changeset with the same parts; the incoming's one draft changeset alone; and
/// the phases' keys byte for byte.
#[test]
fn every_session_getbundle_answers_as_mercurial_meant_it() {
  let mut served = Served::default();
  let mut checked = Vec::new();
  for session in SESSIONS {
    served.history = captured(session.state, session.bookmarks);
    let requests = requests(session.client);
    for ((command, arguments), answer) in requests.iter().zip(answers(session.server, &requests)) {
      if *command == b"getbundle" {
        served.take(answer);
        check_getbundle(&served, arguments, answer);
      } else if *command == b"listkeys" {
        check_listkeys(&served, arguments, answer);
      }
      checked.push(String::from_utf8_lossy(command).into_owned());
    }
  }
  let session = ["hello", "between", "protocaps", "batch", "getbundle"];
  assert_eq!(
    checked,
    [&session[..], &session, &session, &["listkeys"]].concat()
  );
}

/// The answers the SSH version 1 session gives a client's bytes, one per request, then the empty line that ends it.
pub(crate) fn serve_whole(served: &Served, client: &[u8]) -> Vec<Vec<u8>> {
  let input = [client, b"\n"].concat();
  let mut rest = input.as_slice();
  let mut answers = Vec::new();
  loop {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    match session::serve(served, rest, &mut room(), &mut stdout, &mut stderr) {
      Read::Done(Step::Answered { refused: None }, used) => {
        answers.push(stdout);
        rest = &rest[used..];
      }
      Read::Done(Step::Ended { refused: None }, used) if used == rest.len() => return answers,
      other => panic!("{other:?}: {}", String::from_utf8_lossy(&stderr)),
    }
  }
}

/// Checks `hello`'s answer: a string holding a capabilities line of what is served, each capability one 7.2
/// advertised with the same value, `bundle2`'s a subset of 7.2's.
fn check_hello(ours: &[u8], theirs: &[u8]) {
  let Ok(Read::Done(value, _)) = ssh::string(ours, &room()) else {
    panic!("a string answer");
  };
  let ours = capabilities::decode_hello(value).unwrap();
  let theirs = capabilities::decode_hello(theirs).unwrap();
  let names: Vec<&[u8]> = ours.iter().map(|(name, _)| name).collect();
  let served = [
    &b"batch"[..],
    b"branchmap",
    b"bundle2",
    b"getbundle",
    b"known",
    b"lookup",
    b"protocaps",
    b"pushkey",
    b"unbundle",
  ];
  assert_eq!(names, served);
  for (name, value) in ours.iter() {
    let held = theirs.get(name).unwrap();
    if name == capabilities::BUNDLE2 {
      check_bundle2_subset(value.unwrap(), held.unwrap());
    } else {
      assert_eq!(value, held);
    }
  }
}

/// Checks that every bundle2 capability of `ours`, and each of its values, is one of `theirs`.
pub(crate) fn check_bundle2_subset(ours: &[u8], theirs: &[u8]) {
  let (mut ours_quoted, mut theirs_quoted) = (Vec::new(), Vec::new());
  let (mut ours_unquoted, mut theirs_unquoted) = (Vec::new(), Vec::new());
  let ours = capabilities::decode_bundle2_value(ours, &mut room(), &mut ours_quoted).unwrap();
  let theirs = capabilities::decode_bundle2_value(theirs, &mut room(), &mut theirs_quoted).unwrap();
  let ours = capabilities::decode_bundle2(ours, &mut room(), &mut ours_unquoted).unwrap();
  let theirs = capabilities::decode_bundle2(theirs, &mut room(), &mut theirs_unquoted).unwrap();
  for (name, values) in ours.iter() {
    let held = theirs.get(name).unwrap();
    assert!(
      values.iter().all(|value| held.contains(value)),
      "{}",
      String::from_utf8_lossy(name)
    );
  }
}

/// Checks one answer of the session against 7.2's: `hello` by its capabilities, `getbundle` by meaning, every other
/// string byte for byte with its framing.
fn check_answer(served: &Served, command: &[u8], theirs: &[u8], ours: &[u8]) {
  match command {
    b"hello" => check_hello(ours, theirs),
    b"getbundle" => check_streams(served, ours, theirs),
    _ => {
      let mut framed = Vec::new();
      ssh::respond(theirs, &mut framed);
      assert_eq!(
        String::from_utf8_lossy(ours),
        String::from_utf8_lossy(&framed)
      );
    }
  }
}

/// AC-HG.1 (golden), A-619 part 3: do serve each captured session whole through the SSH version 1 session (the
/// client's bytes as 7.2's client wrote them, then the empty line that ends a session) from a store holding what 7.2
/// had sent up to it. Expect `between`, `protocaps`, `batch` and `listkeys` answered byte for byte as 7.2 answered,
/// `hello` a capabilities line of what is served (each capability one 7.2 advertised), every `getbundle` stream as 7.2
/// meant it, and the session ended by its empty line with all of its input taken.
#[test]
fn every_session_is_served_whole_as_mercurial_served_it() {
  let mut served = Served::default();
  let mut answered = 0;
  for session in SESSIONS {
    served.history = captured(session.state, session.bookmarks);
    let requests = requests(session.client);
    let theirs = answers(session.server, &requests);
    let at = requests
      .iter()
      .position(|(command, _)| *command == b"getbundle")
      .unwrap();
    served.take(theirs[at]);
    let ours = serve_whole(&served, session.client);
    assert_eq!(ours.len(), requests.len());
    for (((command, _), theirs), ours) in requests.iter().zip(&theirs).zip(&ours) {
      check_answer(&served, command, theirs, ours);
      answered += 1;
    }
  }
  assert_eq!(answered, 16);
}

/// What one session step answers `input` with: the step, stdout and stderr.
fn step(served: &Served, input: &[u8], room: u64) -> (Read<Step>, Vec<u8>, Vec<u8>) {
  let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
  let read = session::serve(
    served,
    input,
    &mut Admission::new(room),
    &mut stdout,
    &mut stderr,
  );
  (read, stdout, stderr)
}

/// A request of one command and its arguments as 7.2's client frames them, the dictionary's entries in order.
fn request(
  command: &[u8],
  named: &[(&[u8], &[u8])],
  dictionary: Option<&[(&[u8], &[u8])]>,
) -> Vec<u8> {
  let mut out = [command, b"\n"].concat();
  let line = |key: &[u8], len: usize| [key, b" ", len.to_string().as_bytes(), b"\n"].concat();
  if let Some(entries) = dictionary {
    out.extend_from_slice(&line(b"*", entries.len()));
    for (key, value) in entries {
      out.extend_from_slice(&[&line(key, value.len())[..], value].concat());
    }
  }
  for (key, value) in named {
    out.extend_from_slice(&[&line(key, value.len())[..], value].concat());
  }
  out
}

/// AC-HG.9 (hostile input), A-619 part 3: do send the session a name 7.2 lacks, a command 7.2 serves and this server
/// does not (with its argument), a batch calling `getbundle`, a batch call without its space, `known` of a node that
/// is not hex, and `getbundle` with no bundle2 capability. Expect an empty string for the unknown name; every other one
/// answered out of band (an empty line on stdout, the words and `\n-\n` on stderr) naming its refusal by kind, each
/// request taken whole, and the session going on.
#[test]
fn a_request_this_server_cannot_answer_is_refused_out_of_band() {
  let served = cloned();
  let unknown = step(&served, b"frobnicate\n", 1 << 20);
  assert_eq!(
    (unknown.0, unknown.1, unknown.2),
    (
      Read::Done(Step::Answered { refused: None }, 11),
      b"0\n".to_vec(),
      Vec::new()
    )
  );
  let batch_of = |cmds: &[u8]| request(b"batch", &[(b"cmds", cmds)], Some(&[]));
  for (input, refused) in [
    (
      request(
        b"pushkey",
        &[
          (b"namespace", b"bookmarks"),
          (b"key", b"m"),
          (b"old", b""),
          (b"new", b""),
        ],
        None,
      ),
      Refused::NotServed,
    ),
    (batch_of(b"heads ;getbundle "), Refused::NotServed),
    (
      batch_of(b"heads"),
      Refused::Batch(crate::batch::Refusal::Call { call: 0 }),
    ),
    (
      request(b"known", &[(b"nodes", b"xyz")], Some(&[])),
      Refused::Serve(Refusal::NodeList { at: 0 }),
    ),
    (
      request(b"getbundle", &[], Some(&[(b"common", b"")])),
      Refused::Serve(Refusal::NoBundle2),
    ),
  ] {
    let (read, stdout, stderr) = step(&served, &input, 1 << 20);
    assert_eq!(
      (read, stdout),
      (
        Read::Done(
          Step::Answered {
            refused: Some(refused)
          },
          input.len()
        ),
        b"\n".to_vec()
      )
    );
    assert!(stderr.ends_with(b"\n-\n") && stderr.len() > 3);
  }
}

/// A part as a reply carries it: its type, its `message` parameter, and how many parameters are mandatory.
type PartSeen<'s> = (&'s [u8], Option<&'s [u8]>, usize);

/// AC-HG.9, A-619 part 3: do ask `getbundle` of a bundle2 client that lists only changegroup version 01. Expect, as 7.2
/// answers an abort of a bundle2 request, a bundle2 stream of one `ERROR:ABORT` part whose mandatory `message` is 7.2's
/// "no common changegroup version", and nothing on stderr.
#[test]
fn a_bundle2_request_refused_is_answered_with_an_abort_part() {
  let served = cloned();
  let old = caps(b"HG20\nchangegroup=01");
  let input = request(b"getbundle", &[], Some(&[(b"bundlecaps", &old)]));
  let (read, stdout, stderr) = step(&served, &input, 1 << 20);
  let refused = Refused::Serve(Refusal::NoCommonExchange {
    what: "changegroup version",
  });
  assert_eq!(
    (read, stderr),
    (
      Read::Done(
        Step::Answered {
          refused: Some(refused)
        },
        input.len()
      ),
      Vec::new()
    )
  );
  let stream = Bundle2::decode(&stdout, &mut room()).unwrap();
  let parts: Vec<PartSeen<'_>> = stream
    .top_level()
    .map(|(_, part)| (part.kind, part.param(b"message"), part.mandatory_params))
    .collect();
  assert_eq!(
    parts,
    [(
      &b"ERROR:ABORT"[..],
      Some(&b"no common changegroup version"[..]),
      1
    )]
  );
}

/// AC-HG.9, A-619 part 3: do send the empty line that ends a session, part of a command line, part of an argument, an
/// argument longer than the admission leaves, and a line longer than any command's. Expect the session ended by the
/// empty line; more asked for each part, never an answer; and the last two answered out of band and the session ended,
/// the rest of the input taken.
#[test]
fn a_session_ends_on_an_empty_line_or_an_unreadable_request() {
  let served = cloned();
  assert_eq!(
    step(&served, b"\n", 1 << 20).0,
    Read::Done(Step::Ended { refused: None }, 1)
  );
  for part in [&b"heads"[..], b"between\npairs 81\n000"] {
    let (read, stdout, _) = step(&served, part, 1 << 20);
    assert!(matches!(read, Read::More { needed } if needed > part.len()) && stdout.is_empty());
  }
  let long = [&b"between\npairs 99999\n"[..], &[b'0'; 64]].concat();
  let line = vec![b'x'; 64];
  for input in [long, line] {
    let (read, stdout, stderr) = step(&served, &input, 1 << 10);
    let ended = matches!(read, Read::Done(Step::Ended { refused: Some(Refused::Request(_)) }, used) if used == input.len());
    assert!(
      ended && stdout == b"\n" && stderr.ends_with(b"\n-\n"),
      "{read:?}"
    );
  }
}

/// Shape: the paths a generated history's changesets edit, few enough that branches often edit one alike.
const PATHS: [&[u8]; 3] = [b"a", b"b/c", b"d"];

/// What a generated revision does: the paths it edits, each an index into [`PATHS`] and the content byte it writes,
/// and how its manifest's delta is stored (0 against its first parent, 1 against its second where it has one, 2
/// whole), which 7.2's read of it follows.
type Edit = (Vec<(u8, u8)>, u8);

/// Revisions by their node and link, in order.
type Linked = Vec<(Node, Node)>;

/// The manifest and file revisions a changegroup carries, by group.
#[derive(Debug, PartialEq, Eq)]
struct Picked {
  manifests: Linked,
  files: Vec<(Vec<u8>, Linked)>,
}

/// A filled history's store, and each manifest's storage beside it.
type Filled = (Served, HashMap<Node, u8>);

/// Each manifest the missing changesets name with its first namer, and the paths they list.
type Namers = (Linked, BTreeSet<Vec<u8>>);

/// Each file revision a packing yields, by path, with its link.
type Yielded = BTreeMap<Vec<u8>, HashMap<Node, Node>>;

/// A generated history filled with files. A changeset's manifest is its first parent's; a merge's also holds what its
/// second parent holds, that parent's revision winning where both hold one (unlisted, as a merge that changed one side
/// only); each path it edits gets the revision whose text is the path and the content byte, over the one it held. A
/// changeset that edits nothing and merges nothing reuses its parent's manifest, as 7.2 reuses it, and a revision two
/// changesets make alike is kept once, linked to the first. Each manifest's storage is recorded beside the store.
fn filled(history: History, edits: &[Edit]) -> Filled {
  let mut served = Served {
    history,
    ..Served::default()
  };
  let mut stored = HashMap::new();
  let mut manifest_of = Vec::new();
  for rev in 0..served.history.count() {
    let (edited, storage) = edits.get(at(rev)).cloned().unwrap_or_default();
    let manifest = served.commit(rev, &manifest_of, &edited);
    stored.entry(manifest).or_insert(storage);
    manifest_of.push(manifest);
  }
  (served, stored)
}

impl Served {
  /// Commits generated revision `rev`: its file revisions, its manifest (made or reused) and its changeset's text.
  fn commit(&mut self, rev: Rev, manifest_of: &[Node], edited: &[(u8, u8)]) -> Node {
    let [p1, p2] = self.history.parents(rev);
    let base = |parent: Option<Rev>| parent.map_or(NULL_NODE, |parent| manifest_of[at(parent)]);
    let (m1, m2) = (base(p1), base(p2));
    let link = self.history.revs[at(rev)].node;
    let mut entries = self.entries(&m1);
    entries.extend(self.entries(&m2));
    let listed = self.edit(link, edited, &mut entries);
    let manifest = if listed.is_empty() && p2.is_none() && p1.is_some() {
      m1
    } else {
      let text = manifest_text(&entries);
      let manifest = node::compute(&m1, &m2, &text).unwrap();
      keep_made(&mut self.manifests, manifest, [m1, m2], link, text);
      manifest
    };
    let files: Vec<u8> = listed
      .iter()
      .flat_map(|path| [*path, b"\n"].concat())
      .collect();
    let text = [&hex(&manifest)[..], b"\ntest\n0 0\n", &files, b"\nchange"].concat();
    self.changesets.insert(link, text);
    manifest
  }

  /// Makes each edit's file revision over the one `entries` holds at its path, the first edit of a path alone; the
  /// paths edited, in order.
  fn edit(
    &mut self,
    link: Node,
    edited: &[(u8, u8)],
    entries: &mut BTreeMap<Vec<u8>, Node>,
  ) -> BTreeSet<&'static [u8]> {
    let mut listed = BTreeSet::new();
    for (path, content) in edited {
      let path = PATHS[usize::from(*path) % PATHS.len()];
      if listed.insert(path) {
        let parent = entries.get(path).copied().unwrap_or(NULL_NODE);
        let text = [path, &[b' ', *content][..]].concat();
        let file = node::compute(&parent, &NULL_NODE, &text).unwrap();
        let log = self.files.entry(path.to_vec()).or_default();
        keep_made(log, file, [parent, NULL_NODE], link, text);
        entries.insert(path.to_vec(), file);
      }
    }
    listed
  }

  /// A changeset's manifest node and the paths it lists.
  fn read(&self, link: &Node) -> (Node, Vec<Vec<u8>>) {
    let read = changeset::decode(&self.changesets[link]).unwrap();
    let files = read.file_names().map(<[u8]>::to_vec).collect();
    (read.manifest_node().unwrap(), files)
  }

  /// The entries 7.2 reads from a manifest's delta (`read_delta_parents(exact=False)`): those that differ from the
  /// parent it is stored against, or every one where it is stored whole or has no parent.
  fn delta_entries(
    &self,
    stored: &HashMap<Node, u8>,
    manifest_node: &Node,
  ) -> BTreeMap<Vec<u8>, Node> {
    let kept = &self.manifests[manifest_node];
    let against = match (stored[manifest_node], kept.parents) {
      (2, _) => NULL_NODE,
      (1, [_, p2]) if p2 != NULL_NODE => p2,
      (_, [p1, _]) => p1,
    };
    let base = self.entries(&against);
    let mut entries = self.entries(manifest_node);
    entries.retain(|path, node| base.get(path) != Some(node));
    entries
  }
}

/// A manifest's text for `entries`.
fn manifest_text(entries: &BTreeMap<Vec<u8>, Node>) -> Vec<u8> {
  let lines: Vec<manifest::Entry<'_>> = entries
    .iter()
    .map(|(path, node)| manifest::Entry {
      path,
      node: *node,
      flag: Flag::Regular,
    })
    .collect();
  let mut text = Vec::new();
  manifest::encode(&lines, &mut text).unwrap();
  text
}

/// Keeps a revision a generated changeset made in its log at the next position, once: the first maker its link.
fn keep_made(log: &mut Log, node: Node, parents: [Node; 2], link: Node, text: Vec<u8>) {
  let position = u64::try_from(log.len()).unwrap();
  log.entry(node).or_insert(Kept {
    position,
    parents,
    link,
    flags: 0,
    text,
  });
}

/// Each manifest the missing changesets name, linked to the first (`lookupcl`'s `setdefault`), and every path they
/// list (`changedfiles`).
fn first_namers(served: &Served, missing: &[Rev]) -> Namers {
  let mut namers = Linked::new();
  let mut changed = BTreeSet::new();
  for rev in missing {
    let link = served.history.revs[at(*rev)].node;
    let (manifest_node, files) = served.read(&link);
    if !namers.iter().any(|(known, _)| *known == manifest_node) {
      namers.push((manifest_node, link));
    }
    changed.extend(files);
  }
  (namers, changed)
}

/// Each file revision the sent manifests' deltas yield, by path, linked to the earliest missing changeset that yields
/// it (`lookupmflinknode`'s `fclnodes`).
fn yielded(
  served: &Served,
  stored: &HashMap<Node, u8>,
  namers: &[(Node, Node)],
  missing: &[Rev],
) -> Yielded {
  let order: HashMap<Node, usize> = missing
    .iter()
    .enumerate()
    .map(|(index, rev)| (served.history.revs[at(*rev)].node, index))
    .collect();
  let mut links = Yielded::new();
  for (manifest_node, link) in namers {
    for (path, file) in served.delta_entries(stored, manifest_node) {
      let earliest = links.entry(path).or_default().entry(file).or_insert(*link);
      if order[link] < order[&*earliest] {
        *earliest = *link;
      }
    }
  }
  links
}

/// What 7.2's packer sends of the manifest and file logs (`cgpacker.generate`'s slow path, stated literally): every
/// manifest the missing changesets name, in the log's order; then at each path a missing changeset lists, the file
/// revisions the manifests' deltas yield there whose file log's link is not common, in the log's order.
fn packed(
  served: &Served,
  stored: &HashMap<Node, u8>,
  missing: &[Rev],
  held: &BTreeSet<Rev>,
) -> Picked {
  let (mut namers, changed) = first_namers(served, missing);
  let links = yielded(served, stored, &namers, missing);
  namers.sort_by_key(|(manifest_node, _)| served.manifests[manifest_node].position);
  let not_common = |link: &Node| {
    served
      .history
      .rev(link)
      .is_none_or(|rev| !held.contains(&rev))
  };
  let files = changed
    .into_iter()
    .filter_map(|path| {
      let log = &served.files[&path];
      let mut sent: Linked = links
        .get(&path)?
        .iter()
        .filter(|(file, _)| not_common(&log[*file].link))
        .map(|(file, link)| (*file, *link))
        .collect();
      sent.sort_by_key(|(file, _)| log[file].position);
      (!sent.is_empty()).then_some((path, sent))
    })
    .collect();
  Picked {
    manifests: namers,
    files,
  }
}

/// What 7.2's packer sends of the manifest and file logs on its link-revision fast path (`fastpathlinkrev`, which it
/// takes for a fetch of every head; A-745 takes it where the fetch leaves no changeset neither sent nor held), stated
/// literally: every manifest whose log links it to a missing changeset, in the log's order; then each file log, by
/// path, every revision its log links to a missing changeset, in the log's order; each linked to its log's link.
fn fast_packed(served: &Served, missing: &[Rev]) -> Picked {
  let sent = |kept: &Kept| {
    served
      .history
      .rev(&kept.link)
      .is_some_and(|rev| missing.contains(&rev))
  };
  let in_order = |log: &Log| {
    let mut linked: Vec<(u64, Node, Node)> = log
      .iter()
      .filter(|(_, kept)| sent(kept))
      .map(|(node, kept)| (kept.position, *node, kept.link))
      .collect();
    linked.sort_unstable();
    linked
      .into_iter()
      .map(|(_, node, link)| (node, link))
      .collect::<Linked>()
  };
  let mut paths: Vec<&Vec<u8>> = served.files.keys().collect();
  paths.sort();
  Picked {
    manifests: in_order(&served.manifests),
    files: paths
      .into_iter()
      .map(|path| (path.clone(), in_order(&served.files[path])))
      .filter(|(_, sent)| !sent.is_empty())
      .collect(),
  }
}

/// What this module's changegroup carries of the manifest and file logs.
fn picked(changegroup: &Changegroup<'_>) -> Picked {
  let pairs = |revisions: &[Revision<'_>]| {
    revisions
      .iter()
      .map(|revision| (revision.node, revision.link))
      .collect()
  };
  Picked {
    manifests: pairs(changegroup.group(&changegroup.manifests)),
    files: changegroup
      .files
      .iter()
      .map(|group| {
        (
          group.name.to_vec(),
          pairs(changegroup.group(&group.revisions)),
        )
      })
      .collect(),
  }
}

/// `picked` without the file revisions the client holds: those a common changeset's manifest names.
fn lacking(mut picked: Picked, served: &Served, held: &BTreeSet<Rev>) -> Picked {
  let mut holds: BTreeSet<(Vec<u8>, Node)> = BTreeSet::new();
  for rev in held {
    let (manifest_node, _) = served.read(&served.history.revs[at(*rev)].node);
    holds.extend(served.entries(&manifest_node));
  }
  for (path, revisions) in &mut picked.files {
    revisions.retain(|(file, _)| !holds.contains(&(path.clone(), *file)));
  }
  picked.files.retain(|(_, revisions)| !revisions.is_empty());
  picked
}

/// Both packings of the changesets missing between picked heads and common revisions of a filled history: this
/// module's, then the literal packer's, each without what the client holds.
fn both_packings(
  history: History,
  edits: &[Edit],
  heads: &[u32],
  common: &[u32],
) -> (Picked, Picked) {
  let count = history.count();
  let pick = |picks: &[u32]| -> BTreeSet<Rev> { picks.iter().map(|pick| pick % count).collect() };
  let (mut heads, common) = (pick(heads), pick(common));
  if heads.is_empty() {
    heads.insert(count - 1);
  }
  let (served, stored) = filled(history, edits);
  let held = ancestors(&served.history, &common.iter().copied().collect::<Vec<_>>());
  let heads: Vec<Rev> = heads.into_iter().collect();
  let missing: Vec<Rev> = ancestors(&served.history, &heads)
    .difference(&held)
    .copied()
    .collect();
  let outgoing = Outgoing {
    heads,
    common: common.into_iter().collect(),
    missing: missing.iter().map(|rev| *rev..rev + 1).collect(),
  };
  let ours = changegroup(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let ours = picked(&Changegroup::decode(&ours, Version::V03, &mut room()).unwrap());
  // 7.2's link-revision fast path where the client holds nothing (a clone of every head, the rows all sent), its slow
  // path otherwise: slates takes the slow path for a pull 7.2 would walk by links, so a pull costs what it sends (goal
  // 93 perf); the slow path may resend a manifest the client holds, which its `addgroup` drops.
  let every = held.is_empty() && missing.len() == usize::try_from(count).unwrap();
  let oracle = if every {
    fast_packed(&served, &missing)
  } else {
    packed(&served, &stored, &missing, &held)
  };
  (
    lacking(ours, &served, &held),
    lacking(oracle, &served, &held),
  )
}

/// A history of public changesets on `default` whose parents are `parents`.
fn shaped(parents: &[[Option<Rev>; 2]]) -> History {
  let mut history = History::default();
  for (seed, parents) in (1..).zip(parents) {
    history.push(Changeset {
      node: node_for(seed),
      parents: *parents,
      branch: b"default".to_vec(),
      closes: false,
      phase: Phase::Public,
    });
  }
  history
}

/// Each group's path and how many revisions it carries.
fn counted(picked: &Picked) -> Vec<(&[u8], usize)> {
  picked
    .files
    .iter()
    .map(|(path, revisions)| (path.as_slice(), revisions.len()))
    .collect()
}

/// A-619 (the model's non-vacuity): do pack, for a client holding changesets 0 and 2, changesets 3 and 4 of a history
/// where 1 and 2 both make `b/c`'s first revision (one file revision, its log linked to 1, on a branch neither held
/// nor sent), 3 edits `a` with its manifest stored whole, and 4 edits `b/c` again. Expect 7.2's packer to send `b/c`'s
/// first revision once more (its log's link is not common, and 3's whole manifest yields it), this module to leave it
/// out, both to send `a`'s and `b/c`'s new revisions and both manifests, and the two equal once what the client holds
/// is set aside: the divergence the model's comparison is built to allow, reached.
#[test]
fn mercurials_packer_resends_a_held_revision_this_module_leaves_out() {
  let history = shaped(&[
    [None, None],
    [Some(0), None],
    [Some(0), None],
    [Some(2), None],
    [Some(3), None],
  ]);
  let edits: Vec<Edit> = vec![
    (vec![(0, 0)], 0),
    (vec![(1, 0)], 0),
    (vec![(1, 0)], 0),
    (vec![(0, 1)], 2),
    (vec![(1, 1)], 0),
  ];
  let (served, stored) = filled(history, &edits);
  let held = ancestors(&served.history, &[2]);
  let missing: Vec<Rev> = vec![3, 4];
  let oracle = packed(&served, &stored, &missing, &held);
  let outgoing = Outgoing {
    heads: vec![4],
    common: vec![2],
    missing: missing.iter().map(|rev| *rev..rev + 1).collect(),
  };
  let ours = changegroup(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let ours = picked(&Changegroup::decode(&ours, Version::V03, &mut room()).unwrap());
  assert_eq!(counted(&oracle), [(&b"a"[..], 1), (&b"b/c"[..], 2)]);
  assert_eq!(
    (counted(&ours), ours.manifests.len()),
    (vec![(&b"a"[..], 1), (&b"b/c"[..], 1)], 2)
  );
  assert_eq!(
    lacking(ours, &served, &held),
    lacking(oracle, &served, &held)
  );
}

/// The refusal `getbundle` gives `asked`, if any.
fn refusal(served: &Served, asked: &Asked<'_>) -> Option<Refusal> {
  getbundle(served, asked, &mut room(), &mut Vec::new()).err()
}

/// A part `getbundle` sent: its type, its parameters' values in order, and its payload.
type Sent = (Vec<u8>, Vec<Vec<u8>>, Vec<u8>);

/// The parts `getbundle` sends for `asked`.
fn parts(served: &Served, asked: &Asked<'_>) -> Vec<Sent> {
  let mut stream = Vec::new();
  getbundle(served, asked, &mut room(), &mut stream).unwrap();
  let bundle = Bundle2::decode(&stream, &mut room()).unwrap();
  bundle
    .top_level()
    .map(|(index, part)| {
      let values = part
        .params
        .iter()
        .map(|param| param.value.to_vec())
        .collect();
      (
        part.kind.to_vec(),
        values,
        bundle.payload_bytes(index, &mut room()).unwrap(),
      )
    })
    .collect()
}

/// Each captured session's client bytes with the store it asked: the served view the script dumped before it, holding
/// what 7.2 had sent up to and including that session's `getbundle`.
pub(crate) fn session_stores() -> Vec<(Served, &'static [u8])> {
  let mut served = Served::default();
  let mut stores = Vec::new();
  for session in SESSIONS {
    served.history = captured(session.state, session.bookmarks);
    let requests = requests(session.client);
    let theirs = answers(session.server, &requests);
    let at = requests
      .iter()
      .position(|(command, _)| *command == b"getbundle")
      .unwrap();
    served.take(theirs[at]);
    stores.push((served.clone(), session.client));
  }
  stores
}

/// The store the clone asked, rebuilt from 7.2's answer.
pub(crate) fn cloned() -> Served {
  let [session, ..] = SESSIONS;
  let mut served = Served {
    history: captured(session.state, session.bookmarks),
    ..Served::default()
  };
  let requests = requests(session.client);
  let answers = answers(session.server, &requests);
  let at = requests
    .iter()
    .position(|(command, _)| *command == b"getbundle")
    .unwrap();
  served.take(answers[at]);
  served
}

/// A `getbundle` capability list: `HG20`, then the bundle2 capability blob `blob`, quoted.
fn caps(blob: &[u8]) -> Vec<u8> {
  let mut caps = b"HG20,bundle2=".to_vec();
  capabilities::encode_bundle2_value(blob, &mut caps);
  caps
}

/// Format: the bundle2 capabilities a 7.2 client sends that this module reads.
const CLIENT_BLOB: &[u8] =
  b"HG20\nbookmarks\nchangegroup=01,02,03\nlistkeys\nobsmarkers=V0,V1\nphases=heads";

/// AC-HG.9 (hostile input), A-619: do ask for a bundle1 (no `HG2` capability; one only inside `bundle2=`; one naming
/// a head the view lacks), a changegroup in version 01 alone or with no version listed, and bookmarks, phase heads and
/// markers of a client that cannot read them. Expect each refused by kind: a bundle1 as not served, before what it
/// names is looked for (A-650: 7.2 judges bundle2 first, so its client is never sent a bundle2 abort), the rest naming
/// what the client and server do not share, as 7.2 aborts on each.
#[test]
fn a_bundle1_and_parts_the_client_cannot_read_are_refused_by_kind() {
  let served = cloned();
  let (versions_01, versions_none) = (caps(b"HG20\nchangegroup=01"), caps(b"HG20\nbookmarks"));
  let readers = caps(b"HG20\nchangegroup=03");
  let shared = |what| Some(Refusal::NoCommonExchange { what });
  let yes = Some(&b"1"[..]);
  for (asked, expected) in [
    (Asked::default(), Some(Refusal::NoBundle2)),
    (
      Asked {
        heads: b"1234567890abcdef1234567890abcdef12345678",
        ..Asked::default()
      },
      Some(Refusal::NoBundle2),
    ),
    (
      Asked {
        bundlecaps: &readers[5..],
        ..Asked::default()
      },
      Some(Refusal::NoBundle2),
    ),
    (
      Asked {
        bundlecaps: &versions_01,
        ..Asked::default()
      },
      shared("changegroup version"),
    ),
    (
      Asked {
        bundlecaps: &versions_none,
        ..Asked::default()
      },
      shared("changegroup version"),
    ),
    (
      Asked {
        bundlecaps: &readers,
        bookmarks: yes,
        ..Asked::default()
      },
      shared("bookmarks"),
    ),
    (
      Asked {
        bundlecaps: &readers,
        phases: yes,
        ..Asked::default()
      },
      shared("phases"),
    ),
    (
      Asked {
        bundlecaps: &readers,
        obsmarkers: yes,
        ..Asked::default()
      },
      shared("obsolescence marker format"),
    ),
  ] {
    assert_eq!(refusal(&served, &asked), expected);
  }
}

/// Goal 93 (changeset evolution; 7.2's `encodemarkers` writes each marker from its tuple, whatever format it was
/// read in). Do: hold the clone's markers each as 7.2 writes it in format 0, and answer a clone asking for markers of a
/// client that reads both formats; then the same of the store holding them in format 1. Expect the two `OBSMARKERS`
/// parts the same, in format 1, byte for byte. Red before: the format 0 store's clone was refused (a format 0 marker
/// cannot be written in format 1 as it is), so a repository holding one could not be cloned.
#[test]
fn markers_held_in_format_0_are_sent_in_format_1() {
  let served = cloned();
  assert!(!served.markers.is_empty(), "the clone holds markers");
  let mut old = served.clone();
  old.markers = served
    .markers
    .iter()
    .map(|payload| {
      let decoded = obsmarkers::decode(payload).unwrap();
      let marker = decoded.iter().next().unwrap();
      let mut as_v0 = Vec::new();
      crate::marker_tuple::Tuple::of(&marker)
        .unwrap()
        .encode(obsmarkers::Format::V0, &mut as_v0)
        .unwrap();
      assert_eq!(as_v0.first(), Some(&0), "held in format 0");
      as_v0
    })
    .collect();
  let tips = head_revs(&served, &mut room()).unwrap();
  let heads = joined(tips.iter().map(|rev| served.history.revs[at(*rev)].node));
  let bundlecaps = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &bundlecaps,
    heads: &heads,
    obsmarkers: Some(&b"1"[..]),
    ..Asked::default()
  };
  let markers_of = |served: &Served| {
    parts(served, &asked)
      .into_iter()
      .find(|(kind, _, _)| kind == b"OBSMARKERS")
      .map(|(_, _, payload)| payload)
  };
  let sent = markers_of(&served).unwrap();
  assert_eq!(sent.first(), Some(&1), "sent in format 1");
  assert_eq!(markers_of(&old), Some(sent));
}

/// AC-HG.9, A-619: do ask a client that names `HG20` and no bundle2 capability for the default parts, then with the
/// bookmarks' keys; and ask for nothing missing, with every head common, of a client that lists only version 01.
/// Expect an empty stream, then the one `LISTKEYS` part (7.2 sends no changegroup to such a client); and the version
/// still refused, as 7.2 chooses the version before it looks for what is missing.
#[test]
fn a_client_without_bundle2_capabilities_gets_no_changegroup() {
  let served = cloned();
  let bare = Asked {
    bundlecaps: b"HG20",
    ..Asked::default()
  };
  assert_eq!(parts(&served, &bare), Vec::<Sent>::new());
  let keys = parts(
    &served,
    &Asked {
      listkeys: Some(&b"bookmarks"[..]),
      ..bare
    },
  );
  let kinds: Vec<&[u8]> = keys.iter().map(|(kind, _, _)| kind.as_slice()).collect();
  assert_eq!(kinds, [&b"LISTKEYS"[..]]);
  let tips = head_revs(&served, &mut room()).unwrap();
  let heads = joined(tips.iter().map(|rev| served.history.revs[at(*rev)].node));
  let old = caps(b"HG20\nchangegroup=01");
  let nothing = Asked {
    bundlecaps: &old,
    heads: &heads,
    common: &heads,
    ..Asked::default()
  };
  assert_eq!(
    refusal(&served, &nothing),
    Some(Refusal::NoCommonExchange {
      what: "changegroup version"
    })
  );
}

/// AC-HG.9, A-619: do ask for `listkeys` absent, empty, and with an empty item before `phases`. Expect no part, then
/// one part for the empty namespace, then two: an empty namespace listing nothing and the phases, as 7.2 splits a
/// `csv` argument.
#[test]
fn listkeys_is_split_as_mercurial_splits_it() {
  let served = cloned();
  let blob = caps(CLIENT_BLOB);
  let namespaces = |listkeys: Option<&[u8]>| -> Vec<Vec<Vec<u8>>> {
    let asked = Asked {
      bundlecaps: &blob,
      cg: Some(&b"0"[..]),
      listkeys,
      ..Asked::default()
    };
    parts(&served, &asked)
      .into_iter()
      .map(|(_, values, _)| values)
      .collect()
  };
  assert_eq!(namespaces(None), Vec::<Vec<Vec<u8>>>::new());
  assert_eq!(namespaces(Some(&b""[..])), [vec![Vec::<u8>::new()]]);
  let split = namespaces(Some(&b",phases"[..]));
  assert_eq!(split, [vec![Vec::<u8>::new()], vec![b"phases".to_vec()]]);
}

/// AC-HG.9, A-619: do clone from a store that lost a changeset's text, then one that lost a manifest revision, then
/// one that lost a file revision (its changeset store keeping no row of it, A-767 C1). Expect each refused naming what it
/// lost.
#[test]
fn a_store_that_lost_a_text_is_refused_by_kind() {
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    ..Asked::default()
  };
  let lost = |lose: fn(&mut Served)| {
    let mut served = cloned();
    lose(&mut served);
    refusal(&served, &asked)
  };
  let store = |what| Some(Refusal::Store { what });
  assert_eq!(
    lost(|served| served.changesets.clear()),
    store("a changeset's text")
  );
  assert_eq!(
    lost(|served| served.manifests.clear()),
    store("a manifest revision")
  );
  assert_eq!(
    lost(|served| served.files_lost = true),
    store("a file revision the changeset store keeps no row of")
  );
}

/// AC-HG.9, A-619: do clone with every admission from nothing up to the answer's own size. Expect each refused past
/// its admission until the answer fits, and none to panic.
#[test]
fn a_short_admission_is_refused_past_it() {
  let served = cloned();
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    phases: Some(&b"1"[..]),
    ..Asked::default()
  };
  let fits = (0..1 << 22)
    .step_by(256)
    .find(|room| getbundle(&served, &asked, &mut Admission::new(*room), &mut Vec::new()).is_ok())
    .unwrap();
  assert!(fits > 0, "nothing answers within no room");
  for room in (0..fits).step_by(256) {
    let refused = getbundle(&served, &asked, &mut Admission::new(room), &mut Vec::new());
    assert!(matches!(refused, Err(Refusal::PastAdmission(_))), "{room}");
  }
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

  /// AC-HG.2 (model), A-619, A-745: do fill generated histories with files (branches editing one path alike, merges
  /// taking a side's revision unlisted, empty changesets reusing their parent's manifest, each manifest's delta stored
  /// against a parent or whole) and pack the changesets missing between generated heads and common revisions. Expect
  /// every manifest as 7.2's packer, stated literally, sends it, and every file revision the client lacks too, with its
  /// link, in its log's order: its link-revision fast path for a clone of every head (the client holding nothing), its
  /// slow path otherwise (slates' choice for a pull, which 7.2 walks by links: goal 93 perf).
  #[test]
  fn the_changegroup_carries_what_mercurials_packer_carries(
    history in history(),
    edits in proptest::collection::vec(
      (proptest::collection::vec((0..3u8, 0..2u8), 0..3), 0..3u8),
      48,
    ),
    heads in proptest::collection::vec(any::<u32>(), 0..3),
    common in proptest::collection::vec(any::<u32>(), 0..3),
  ) {
    prop_assume!(history.count() > 0);
    let (ours, oracle) = both_packings(history, &edits, &heads, &common);
    prop_assert_eq!(ours, oracle);
  }

  /// AC-HG.9 (hostile input), A-619 part 3: do feed the session arbitrary bytes, step after step. Expect each step to
  /// ask for more than it holds, or to take between one byte and all of it, until the session ends or the input runs
  /// out: ended cleanly only by an empty line (one byte), ended by a refusal only with the rest taken; never a panic.
  #[test]
  fn arbitrary_session_input_never_panics(input in proptest::collection::vec(any::<u8>(), 0..300)) {
    let served = cloned();
    let mut rest = input.as_slice();
    while let (Read::Done(done, used), _, _) = step(&served, rest, 1 << 16) {
      prop_assert!(used > 0 && used <= rest.len());
      match done {
        Step::Ended { refused: None } => prop_assert!(used == 1 && rest.first() == Some(&b'\n')),
        Step::Ended { refused: Some(_) } => prop_assert_eq!(used, rest.len()),
        Step::Answered { .. } => {}
      }
      rest = rest.get(used..).unwrap_or_default();
      if matches!(done, Step::Ended { .. }) {
        break;
      }
    }
  }

  /// AC-HG.9 (hostile input), A-619: do ask the clone's store for arbitrary heads, common nodes, capabilities, booleans
  /// and namespaces. Expect a bundle2 stream or a typed refusal, never a panic, within a bounded admission.
  #[test]
  fn arbitrary_getbundle_arguments_never_panic(
    fields in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..64), 8),
    flags in any::<u8>(),
  ) {
    let field = |at: usize| fields.get(at).map_or(&[][..], Vec::as_slice);
    let maybe = |bit: u8, at: usize| (flags & bit != 0).then(|| field(at));
    let mut bundlecaps = caps(CLIENT_BLOB);
    bundlecaps.extend_from_slice(field(2));
    let asked = Asked {
      heads: field(0),
      common: field(1),
      bundlecaps: &bundlecaps,
      cg: maybe(1, 3),
      phases: maybe(2, 4),
      bookmarks: maybe(4, 5),
      obsmarkers: maybe(8, 6),
      listkeys: maybe(16, 7),
      stream: None,
    };
    let mut out = Vec::new();
    if getbundle(&cloned(), &asked, &mut Admission::new(1 << 20), &mut out).is_ok() {
      prop_assert!(Bundle2::decode(&out, &mut room()).is_ok());
    }
  }
}

/// The least room in `0..high` that `takes` takes: halving, `takes` assumed to hold from some room on.
fn least_room(high: u64, takes: impl Fn(u64) -> bool) -> u64 {
  let (mut low, mut high) = (0_u64, high);
  while high - low > 1 {
    let middle = low + (high - low) / 2;
    if takes(middle) {
      high = middle;
    } else {
      low = middle;
    }
  }
  high
}

/// A-745 (§4.17.1 "A fetch's answer", rules 1 and 2). Do: clone the captured session's repository whole within one
/// room, then a slice at a time (`Answering`), its beginning and each step given a room of its own, as a server lends
/// each turn its room; find the least room each way. Expect the slices to need less room than the whole answer, the
/// answer taken more than two steps, and the slices' bytes the whole answer's, byte for byte.
#[test]
fn an_answer_is_made_a_slice_at_a_time_each_slice_within_its_own_room() {
  let served = cloned();
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    phases: Some(&b"1"[..]),
    ..Asked::default()
  };
  let sliced = |room: u64| -> Option<(Vec<u8>, u64)> {
    let mut answering = super::Answering::begin(&served, &asked, &mut Admission::new(room)).ok()?;
    let (mut out, mut steps) = (Vec::new(), 1_u64);
    while answering
      .step(&served, &mut Admission::new(room), &mut out)
      .ok()?
    {
      steps += 1;
    }
    Some((out, steps))
  };
  let high = 1 << 22;
  let whole_room = least_room(high, |room| {
    getbundle(&served, &asked, &mut Admission::new(room), &mut Vec::new()).is_ok()
  });
  let slice_room = least_room(high, |room| sliced(room).is_some());
  assert!(
    slice_room < whole_room,
    "a slice took {slice_room}, the whole answer {whole_room}"
  );
  let mut whole = Vec::new();
  getbundle(&served, &asked, &mut room(), &mut whole).unwrap();
  let (out, steps) = sliced(slice_room).unwrap();
  assert!(steps > 2, "{steps} steps");
  assert_eq!(out, whole);
}

/// Goal 93 perf (main's order of 2026-11-21 00:22: a one-changeset pull that scales with the history). A fetch whose
/// client holds every served changeset but the newest is made from what it sends, not by walking every manifest and
/// file revision of the history for their links (7.2's link walk serves a clone of every head, whose rows are what it
/// sends). Do: pull the newest of twenty changesets, the client holding the nineteen before it; count the walk's steps.
/// Expect: the walk made from the missing changeset, a step a unit it sends, and its changegroup the oracle's.
#[test]
fn a_pull_of_one_changeset_is_made_from_what_it_sends_not_the_whole_history() {
  let parents: Vec<[Option<Rev>; 2]> = (0..20u32).map(|rev| [rev.checked_sub(1), None]).collect();
  let history = shaped(&parents);
  let edits: Vec<Edit> = (0..20u8).map(|at| (vec![(at % 2, at)], 0)).collect();
  let (served, stored) = filled(history, &edits);
  let held = ancestors(&served.history, &[18]);
  let missing: Vec<Rev> = vec![19];
  let oracle = packed(&served, &stored, &missing, &held);
  let outgoing = Outgoing {
    heads: vec![19],
    common: vec![18],
    missing: missing.iter().map(|rev| *rev..rev + 1).collect(),
  };
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  let mut steps = 1usize;
  while walk.step(&served, &mut room(), &mut out).unwrap() {
    steps = steps.saturating_add(1);
  }
  let decoded = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let sent: usize = decoded
    .files
    .iter()
    .map(|file| decoded.group(&file.revisions).len())
    .sum();
  let ours = picked(&decoded);
  // A step a changeset sent and one the changelog's end, a step a manifest sent, its group's end written with the
  // file section's first unit (main 01a20182's order of 2026-11-22 10:40: never the changelog and manifests whole in
  // one step); then a step a file revision sent, a step a group's end and one the file section's end.
  let manifests = decoded.group(&decoded.manifests).len();
  assert_eq!(
    steps,
    1 + missing.len() + 1 + manifests + sent + decoded.files.len() + 1,
    "a step a unit sent, not a walk of every row"
  );
  assert_eq!(
    lacking(ours, &served, &held),
    lacking(oracle, &served, &held)
  );
}

/// A-767 C1 step 1a (a clone's file revisions as the changeset store keeps them; main's ruling of 2026-11-21 08:45). Do:
/// clone 7.2's captured history from a store keeping each file revision after a log's first as its delta against the
/// one before it. Expect every file revision after its log's first sent as a delta against the node sent just before it
/// in its group, never whole, and every file text rebuilt from what was sent equal to the store's.
#[test]
fn a_clone_sends_each_file_revision_as_the_changeset_store_keeps_it() {
  let mut served = cloned();
  served.stored_deltas = true;
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    ..Asked::default()
  };
  let mut stream = Vec::new();
  getbundle(&served, &asked, &mut room(), &mut stream).unwrap();
  let bundle = Bundle2::decode(&stream, &mut room()).unwrap();
  let (index, part) = bundle
    .top_level()
    .find(|(_, part)| part.is(b"changegroup"))
    .unwrap();
  let version = Version::from_part_param(part.param(b"version")).unwrap();
  let payload = bundle.payload_bytes(index, &mut room()).unwrap();
  let group = Changegroup::decode(&payload, version, &mut room()).unwrap();
  let mut deltas = 0;
  for file in &group.files {
    let mut texts: HashMap<Node, Vec<u8>> = HashMap::new();
    let mut previous: Option<Node> = None;
    for revision in group.group(&file.revisions) {
      let base = match previous {
        Some(previous) => {
          assert_eq!(
            revision.base, previous,
            "a delta against the revision sent before it"
          );
          deltas += 1;
          texts[&previous].clone()
        }
        None => {
          assert_eq!(revision.base, NULL_NODE, "a log's first revision whole");
          Vec::new()
        }
      };
      let text = delta::apply(&base, revision.data, &mut room()).unwrap();
      assert_eq!(text, served.text(Named::File(file.name), &revision.node));
      texts.insert(revision.node, text);
      previous = Some(revision.node);
    }
  }
  assert!(deltas > 0, "the clone sent stored deltas");
}

/// Pulls `heads` from `served` for a client holding `common` and their ancestors: the walk's changegroup, decoded, its
/// file revisions sent whole and as stored.
fn pulled(served: &Served, heads: &[Rev], common: &[Rev]) -> (Vec<u8>, u64, u64) {
  let held = ancestors(&served.history, common);
  let missing: Vec<Rev> = ancestors(&served.history, heads)
    .difference(&held)
    .copied()
    .collect();
  let outgoing = Outgoing {
    heads: heads.to_vec(),
    common: common.to_vec(),
    missing: missing.iter().map(|rev| *rev..rev + 1).collect(),
  };
  let mut walk = super::Walk::begin(served, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  while walk.step(served, &mut room(), &mut out).unwrap() {}
  (out, walk.whole_sent(), walk.stored_sent())
}

/// Shape: [`a_clones_file_section_asks_its_rows_a_steps_worth_at_a_time`]'s changesets, each editing the one file, and
/// the rows its store lets a step ask: a log many times a step's rows.
const BATCHED_LINE: u32 = 40;
/// Shape: the rows a step may ask in that test.
const BATCHED_ROWS: u64 = 6;

/// Goal 93 (main's ruling on CI 45117277400: a clone's file section asked the whole history's rows in one batch, sized
/// by the repository's share, and decided them in one 2 s step). Do: on a line of [`BATCHED_LINE`] changesets each
/// editing one file, the store keeping each revision after the first as its delta, clone it whole with the store
/// letting a step ask [`BATCHED_ROWS`] rows ([`Store::rows_a_step`]), then again unbounded; then pull it, the client
/// holding the root, both ways. Expect every rows' ask within that many rows, more than one ask, and the changegroup the
/// unbounded walk sends, byte for byte, for each. Red before: one ask named every revision's rows ([40]).
#[test]
fn a_clones_file_section_asks_its_rows_a_steps_worth_at_a_time() {
  let parents: Vec<[Option<Rev>; 2]> = (0..BATCHED_LINE)
    .map(|rev| [rev.checked_sub(1), None])
    .collect();
  let edits: Vec<Edit> = (0..BATCHED_LINE)
    .map(|at| (vec![(0, u8::try_from(at).unwrap())], 0))
    .collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.stored_deltas = true;
  let last = BATCHED_LINE - 1;
  let (unbounded, ..) = pulled(&served, &[last], &[]);
  served.rows_asked.borrow_mut().clear();
  served.rows_a_step = Some(BATCHED_ROWS);
  let (bounded, ..) = pulled(&served, &[last], &[]);
  let asks = served.rows_asked.borrow().clone();
  assert!(
    asks.len() > 1,
    "the rows asked over more than one ask: {asks:?}"
  );
  assert!(
    asks
      .iter()
      .all(|rows| u64::try_from(*rows).unwrap() <= BATCHED_ROWS),
    "each ask within a step's rows: {asks:?}"
  );
  assert_eq!(bounded, unbounded, "the same changegroup");
  // A pull walked by its changesets (the client holding the root) asks its file section's rows the same way.
  served.rows_a_step = None;
  let (unbounded, ..) = pulled(&served, &[last], &[0]);
  served.rows_asked.borrow_mut().clear();
  served.rows_a_step = Some(BATCHED_ROWS);
  let (bounded, ..) = pulled(&served, &[last], &[0]);
  let asks = served.rows_asked.borrow().clone();
  assert!(
    asks.len() > 1,
    "the pull's rows asked over more than one ask: {asks:?}"
  );
  assert!(
    asks
      .iter()
      .all(|rows| u64::try_from(*rows).unwrap() <= BATCHED_ROWS),
    "each of the pull's asks within a step's rows: {asks:?}"
  );
  assert_eq!(bounded, unbounded, "the same pulled changegroup");
}

/// A-767 C1 step 1b (a pull's file revisions as the changeset store keeps them; main's ruling of 2026-11-21 08:45: a
/// stored delta is sendable when its base is on the client, decided from the common set). Do: on a line of twenty
/// changesets editing two files in turn, the store keeping each file revision after its log's first as its delta
/// against the one before it, pull the newest, the client holding the rest. Expect the one file revision sent as its
/// stored delta against its parent, which the client holds, none sent whole, and the text the client rebuilds from its
/// own parent text equal to the store's.
#[test]
fn a_pull_sends_a_stored_delta_against_a_parent_the_client_holds() {
  let parents: Vec<[Option<Rev>; 2]> = (0..20u32).map(|rev| [rev.checked_sub(1), None]).collect();
  let edits: Vec<Edit> = (0..20u8).map(|at| (vec![(at % 2, at)], 0)).collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.stored_deltas = true;
  let (out, whole, stored) = pulled(&served, &[19], &[18]);
  let group = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let mut checked = 0;
  for file in &group.files {
    for revision in group.group(&file.revisions) {
      assert_ne!(revision.base, NULL_NODE, "sent as its stored delta");
      assert_eq!(
        revision.base, revision.p1,
        "against the parent the client holds"
      );
      let base = served.text(Named::File(file.name), &revision.base);
      let text = delta::apply(&base, revision.data, &mut room()).unwrap();
      assert_eq!(text, served.text(Named::File(file.name), &revision.node));
      checked += 1;
    }
  }
  assert_eq!(checked, 1);
  assert_eq!((whole, stored), (0, 1));
}

/// A-767 C1 step 1b (main's ruling of 2026-11-21 08:45: count the revisions a pull sends whole against the null base).
/// Do: on a history whose root has two children, each editing one file, the store keeping the second child's file
/// revision as its delta against the first child's (the revision before it in its log, which is not its parent), pull
/// the second child, the client holding the root alone. Expect that revision sent whole against the null base, its
/// text the store's, and counted whole; the first child, not pulled, never sent.
#[test]
fn a_pull_sends_whole_and_counts_a_revision_whose_stored_base_the_client_lacks() {
  let parents = [[None, None], [Some(0), None], [Some(0), None]];
  let edits: Vec<Edit> = (0..3u8).map(|at| (vec![(0, at)], 0)).collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.stored_deltas = true;
  let (out, whole, stored) = pulled(&served, &[2], &[0]);
  let group = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let mut checked = 0;
  for file in &group.files {
    for revision in group.group(&file.revisions) {
      assert_eq!(revision.base, NULL_NODE, "sent whole");
      let text = delta::apply(&[], revision.data, &mut room()).unwrap();
      assert_eq!(text, served.text(Named::File(file.name), &revision.node));
      checked += 1;
    }
  }
  assert_eq!(checked, 1);
  assert_eq!((whole, stored), (1, 0));
}

/// A-767 C1 step 1b. Do: pull the newest of three changesets from a store that keeps no row of its file revisions.
/// Expect the pull refused by kind, the store's, at the step that sends the file section, never a whole text from the
/// content store.
#[test]
fn a_pull_whose_store_keeps_no_row_of_a_file_revision_is_refused_by_kind() {
  let parents: Vec<[Option<Rev>; 2]> = (0..3u32).map(|rev| [rev.checked_sub(1), None]).collect();
  let edits: Vec<Edit> = (0..3u8).map(|at| (vec![(0, at)], 0)).collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.rows_lost = true;
  let outgoing = Outgoing {
    heads: vec![2],
    common: vec![1],
    missing: std::iter::once(2..3).collect(),
  };
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  let refused = loop {
    match walk.step(&served, &mut room(), &mut out) {
      Ok(true) => {}
      Ok(false) => panic!("the pull ended with no row of its file revision"),
      Err(refusal) => break refusal,
    }
  };
  assert_eq!(
    refused,
    Refusal::Store {
      what: "a file revision the changeset store keeps no row of"
    }
  );
}

/// Regression: a `Named` partial clone over let-go changelogs and delta-stored manifests where an
/// intermediate changeset touches no files (`need_text = false`) must never leave a stale manifest
/// at the head of `manifest_chunks` and loop forever appending chunks.
#[test]
fn a_named_walk_with_an_empty_touched_commit_between_chained_manifests_finishes_cleanly() {
  let parents = [
    [None, None],
    [Some(0), None],
    [Some(1), None],
    [Some(2), None],
    [Some(3), None],
    [Some(4), None],
  ];
  // Rev 0..=5 each produce a distinct chained manifest M0 -> M1 -> M2 -> M3 -> M4 -> M5.
  // Clear the `files` lines on rev 2 (just like a clean Mercurial merge whose manifest differs
  // from p1 while listing no touched files in the changelog entry) so rev 2 has `need_text = false`
  // while M2 is sitting at the front of `manifest_chunks`. Rev 3 then loads M3 via `PlanManifestText`
  // and rev 4 chains onto M3 (`chainable == true`) while M2 is still stuck at `front`.
  let edits: Vec<Edit> = vec![
    (vec![(0, 1)], 0),
    (vec![(0, 2)], 0),
    (vec![(0, 3)], 0),
    (vec![(0, 4)], 0),
    (vec![(0, 5)], 0),
    (vec![(0, 6)], 0),
  ];
  let (mut served, _) = filled(shaped(&parents), &edits);
  let rev2_node = served.history.node(2).unwrap();
  if let Some(cs) = served.changesets.get_mut(&rev2_node) {
    // Format: `<manifest>\n<user>\n<date>\n<files...>\n\n<desc>` -> drop `<files...>`.
    let text = String::from_utf8(cs.clone()).unwrap();
    let mut lines = text.split('\n');
    let mf = lines.next().unwrap();
    let user = lines.next().unwrap();
    let date = lines.next().unwrap();
    let body = text.split_once("\n\n").map_or("", |(_, b)| b);
    *cs = format!("{mf}\n{user}\n{date}\n\n{body}").into_bytes();
  }
  let outgoing = Outgoing {
    heads: vec![4],
    common: Vec::new(),
    missing: std::iter::once(0..5).collect(),
  };
  let expected = super::named_changegroup_whole(&served, &outgoing, Version::V03, &mut room())
    .expect("resident named changegroup");
  served.stored_deltas = true;
  served.logs_away = true;
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  let mut steps = 0usize;
  while walk.step(&served, &mut room(), &mut out).unwrap() {
    steps += 1;
    assert!(
      steps < 1_000,
      "named walk over let-go manifests stuck in an infinite chunk-fetch loop"
    );
  }
  let got = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let want = Changegroup::decode(&expected, Version::V03, &mut room()).unwrap();
  assert_eq!(got.changelog.len(), want.changelog.len());
  assert_eq!(got.manifests.len(), want.manifests.len());
  assert_eq!(got.files.len(), want.files.len());
}

/// Applies every revision in `revisions` against the base it names (or a caller-supplied pre-held
/// base map), verifying exact SHA-1 node identity when `verify_sha1` is true, and returning decoded
/// texts by node.
fn apply_group_oracle(
  group: &Changegroup<'_>,
  revisions: &core::ops::Range<usize>,
  pre_held: &HashMap<Node, Vec<u8>>,
  verify_sha1: bool,
) -> HashMap<Node, Vec<u8>> {
  let mut texts = pre_held.clone();
  for revision in group.group(revisions) {
    let base = if revision.base == NULL_NODE {
      Vec::new()
    } else {
      texts
        .get(&revision.base)
        .cloned()
        .expect("changegroup delta base must be held or sent earlier")
    };
    let text = delta::apply(&base, revision.data, &mut room()).unwrap();
    if verify_sha1 {
      assert_eq!(
        crate::node::compute(&revision.p1, &revision.p2, &text),
        Ok(revision.node)
      );
    }
    texts.insert(revision.node, text);
  }
  texts
}

/// Checks every decoded changeset and manifest text against `served`.
fn assert_served_texts(served: &Served, decoded: &Changegroup<'_>, verify_cs_sha1: bool) {
  let empty = HashMap::new();
  let cs_texts = apply_group_oracle(decoded, &decoded.changelog, &empty, verify_cs_sha1);
  let mf_texts = apply_group_oracle(decoded, &decoded.manifests, &empty, true);
  assert_eq!(cs_texts.len(), served.changesets.len());
  assert_eq!(mf_texts.len(), served.manifests.len());
  for (node, want) in &served.changesets {
    assert_eq!(cs_texts.get(node), Some(want));
  }
  for (node, kept) in &served.manifests {
    assert_eq!(mf_texts.get(node), Some(&kept.text));
  }
}

/// Verifies stored-delta changesets & manifests on 7.2's real SHA-1 captured history (`cloned()`).
fn assert_real_history_stored_deltas() {
  let mut real = cloned();
  real.logs_away = true;
  real.stored_deltas = true;
  real.changeset_stored_deltas = true;
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    ..Asked::default()
  };
  let _ = super::take_changeset_paths();
  let _ = super::take_manifest_paths();
  let mut stream = Vec::new();
  getbundle(&real, &asked, &mut room(), &mut stream).unwrap();
  let real_cs = super::take_changeset_paths();
  let real_mf = super::take_manifest_paths();
  assert!(real_cs.stored_delta > 0 && real_cs.stored_fallback == 0);
  assert!(real_mf.stored_delta > 0 && real_mf.stored_fallback == 0);
  let bundle = Bundle2::decode(&stream, &mut room()).unwrap();
  let (index, part) = bundle
    .top_level()
    .find(|(_, part)| part.is(b"changegroup"))
    .unwrap();
  let version = Version::from_part_param(part.param(b"version")).unwrap();
  let payload = bundle.payload_bytes(index, &mut room()).unwrap();
  let real_cg = Changegroup::decode(&payload, version, &mut room()).unwrap();
  assert_served_texts(&real, &real_cg, true);
}

/// Builds a linear `line`-commit let-go store with stored deltas across all three logs.
fn linear_let_go_store(line: u32) -> (Served, Outgoing) {
  let parents: Vec<[Option<Rev>; 2]> = (0..line).map(|rev| [rev.checked_sub(1), None]).collect();
  let edits: Vec<Edit> = (0..line)
    .map(|at| (vec![(0, u8::try_from(at).unwrap())], 0))
    .collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.logs_away = true;
  served.stored_deltas = true;
  served.changeset_stored_deltas = true;
  let outgoing = Outgoing {
    heads: vec![line - 1],
    common: Vec::new(),
    missing: core::iter::once(0..line).collect(),
  };
  (served, outgoing)
}

/// Unified stored-delta emission across changesets, manifests, and files (W6-HG-CG). Do: clone a
/// 12-commit let-go history whose changesets, manifests, and files are all stored as deltas against
/// their predecessors, plus 7.2's real SHA-1 captured history (`cloned()`) with let-go stored-delta
/// changesets & manifests. Expect: every changeset and manifest after revision 0 emitted directly
/// as a stored delta (`changeset_deltas_sent > 0`, `manifest_deltas_sent > 0`, `stored_fallback == 0`,
/// `log_texts_asked == 0`), and every decoded changeset, manifest, and file byte-exact with its
/// oracle text and (on `cloned()`) exact SHA-1 node hash.
#[test]
fn a_clone_emits_stored_deltas_for_let_go_changesets_and_manifests_with_exact_parity() {
  let line = 12u32;
  let (served, outgoing) = linear_let_go_store(line);
  let _ = super::take_changeset_paths();
  let _ = super::take_manifest_paths();
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  while walk.step(&served, &mut room(), &mut out).unwrap() {}
  let cs_paths = super::take_changeset_paths();
  let mf_paths = super::take_manifest_paths();
  let expected_deltas = u64::from(line - 1);
  assert_eq!(
    (
      walk.changeset_deltas_sent(),
      walk.manifest_deltas_sent(),
      walk.log_texts_asked()
    ),
    (expected_deltas, expected_deltas, 0)
  );
  assert_eq!(
    (
      cs_paths.stored_whole,
      cs_paths.stored_delta,
      cs_paths.stored_fallback
    ),
    (1, expected_deltas, 0)
  );
  assert_eq!(
    (
      mf_paths.stored_whole,
      mf_paths.stored_delta,
      mf_paths.stored_fallback
    ),
    (1, expected_deltas, 0)
  );
  let decoded = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  assert_served_texts(&served, &decoded, false);
  assert_real_history_stored_deltas();
}

/// Returns the delta base node emitted for `node` inside `revisions`.
fn emitted_base(
  decoded: &Changegroup<'_>,
  revisions: &core::ops::Range<usize>,
  node: Node,
) -> Node {
  decoded
    .group(revisions)
    .iter()
    .find(|rev| rev.node == node)
    .unwrap()
    .base
}

/// Exact `NULL_NODE` fallback when a stored delta base is absent (W6-HG-CG). Do: clone a let-go
/// history where one changeset (rev 3) and one manifest (pos 4) report a stored delta base absent
/// from the changegroup, while all other revisions chain normally. Expect: rev 3 and pos 4 fall
/// back cleanly to `base == NULL_NODE` (`stored_fallback == 1` each, `log_texts_asked >= 2`), all
/// other revisions still emit stored deltas, and every decoded text matches its oracle byte-for-byte.
#[test]
fn a_clone_falls_back_to_null_base_when_stored_changeset_or_manifest_base_is_absent() {
  let (mut served, outgoing) = linear_let_go_store(8);
  served.absent_changeset_base = Some(3);
  served.absent_manifest_base = Some(4);
  let _ = super::take_changeset_paths();
  let _ = super::take_manifest_paths();
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  while walk.step(&served, &mut room(), &mut out).unwrap() {}
  let cs_paths = super::take_changeset_paths();
  let mf_paths = super::take_manifest_paths();
  assert_eq!((cs_paths.stored_fallback, mf_paths.stored_fallback), (1, 1));
  assert!(cs_paths.stored_delta >= 5 && mf_paths.stored_delta >= 5 && walk.log_texts_asked() >= 2);
  let decoded = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let cs3 = served.history.node(3).unwrap();
  let mf4 = served
    .manifests
    .iter()
    .find(|(_, kept)| kept.position == 4)
    .map(|(node, _)| *node)
    .unwrap();
  assert_eq!(emitted_base(&decoded, &decoded.changelog, cs3), NULL_NODE);
  assert_eq!(emitted_base(&decoded, &decoded.manifests, mf4), NULL_NODE);
  assert_served_texts(&served, &decoded, false);
}

/// Checks manifest texts decoded from `out` against `served` given manifests up to `held_max_pos`.
fn assert_pulled_manifests(served: &Served, out: &[u8], held_max_pos: u64) -> Vec<(Node, Node)> {
  let decoded = Changegroup::decode(out, Version::V03, &mut room()).unwrap();
  let held: HashMap<Node, Vec<u8>> = served
    .manifests
    .iter()
    .filter(|(_, kept)| kept.position <= held_max_pos)
    .map(|(node, kept)| (*node, kept.text.clone()))
    .collect();
  let texts = apply_group_oracle(&decoded, &decoded.manifests, &held, true);
  let mf_group = decoded.group(&decoded.manifests);
  for rev in mf_group {
    assert_eq!(
      texts.get(&rev.node),
      Some(&served.manifests[&rev.node].text)
    );
  }
  mf_group.iter().map(|rev| (rev.node, rev.base)).collect()
}

/// Pull (`Named`) stored-delta emission for let-go manifests (W6-HG-CG). Do: on a 5-commit history
/// (root 0, sibling branch 1, and chain 2 -> 3 -> 4 off root 0), pull `heads=[4]` with `common=[0]`
/// over let-go stored-delta manifests (`stored_deltas = true`, `logs_away = true`). Manifest 2's
/// stored delta rests on unpulled sibling 1 (absent -> `NULL_NODE` fallback), while manifests 3 and
/// 4 rest on earlier sent manifests 2 and 3 (`stored_delta >= 2`); and a linear pull of `[4]` with
/// `common=[3]` emits manifest 4 as a stored delta against client-held parent 3 (`stored_parent_delta`).
#[test]
fn a_pull_emits_stored_deltas_for_let_go_manifests_with_null_fallback_when_absent() {
  let parents = [
    [None, None],
    [Some(0), None],
    [Some(0), None],
    [Some(2), None],
    [Some(3), None],
  ];
  let edits: Vec<Edit> = (0..5u8).map(|at| (vec![(0, at)], 0)).collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.logs_away = true;
  served.stored_deltas = true;

  let _ = super::take_manifest_paths();
  let (out, ..) = pulled(&served, &[4], &[0]);
  let paths = super::take_manifest_paths();
  assert_eq!((paths.stored_fallback, paths.stored_delta), (1, 2));
  let bases = assert_pulled_manifests(&served, &out, 0);
  assert_eq!(bases.len(), 3);
  assert_eq!(
    (bases[0].1, bases[1].1, bases[2].1),
    (NULL_NODE, bases[0].0, bases[1].0)
  );

  let _ = super::take_manifest_paths();
  let (out_tip, ..) = pulled(&served, &[4], &[3]);
  let tip_paths = super::take_manifest_paths();
  assert_eq!(
    (tip_paths.stored_parent_delta, tip_paths.stored_fallback),
    (1, 0)
  );
  let tip_bases = assert_pulled_manifests(&served, &out_tip, 3);
  assert_ne!(tip_bases[0].1, NULL_NODE);
}

/// W6-HG-CG R1 P1 (`Named::changeset` atomicity): do run `Walk::step` on a `Named` pull whose
/// commit touches 3 distinct files, first with a tight room that covers `put_whole`, `manifests`,
/// and 1 file but stops partway through `touched` files, then retry with generous room. Expect: the
/// tight turn returns `PastAdmission` leaving `out` and `seen_*` untouched, and the retried
/// changegroup carries all 3 files intact (zero dropped files or manifests).
#[test]
fn a_named_changeset_past_admission_mid_touched_files_leaves_state_atomic() {
  let parents = [[None, None], [Some(0), None]];
  let edits = [(vec![(0, 1)], 0), (vec![(0, 2), (1, 2), (2, 2)], 0)];
  let (served, _) = filled(shaped(&parents), &edits);
  let outgoing = Outgoing {
    heads: vec![1],
    common: vec![0],
    missing: core::iter::once(1..2).collect(),
  };
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut room()).unwrap();
  // Room large enough for `put_whole` + 1 manifest + 1 file (~250 B), too small for all 3 files.
  let mut scratch = Vec::new();
  let mut tight = Admission::new(350);
  let err = walk.step(&served, &mut tight, &mut scratch).unwrap_err();
  assert!(matches!(err, Refusal::PastAdmission(_)), "got {err:?}");
  assert!(
    scratch.is_empty(),
    "PastAdmission must not write partial bytes"
  );
  while walk.step(&served, &mut room(), &mut scratch).unwrap() {}
  let decoded = Changegroup::decode(&scratch, Version::V03, &mut room()).unwrap();
  assert_eq!(decoded.changelog.len(), 1);
  assert_eq!(decoded.manifests.len(), 1);
  assert_eq!(decoded.files.len(), 3);
}

/// Verifies a 0-budget walk still refuses a missing manifest via inline `holds_manifest` fallback.
fn assert_zero_budget_missing_manifest_refused(mut missing_mf: Served, outgoing: &Outgoing) {
  let mf_pos5 = missing_mf
    .manifests
    .iter()
    .find(|(_, kept)| kept.position == 5)
    .map(|(node, _)| *node)
    .unwrap();
  missing_mf.manifests.remove(&mf_pos5);
  let mut zero_begin = Admission::new(0);
  let mut zero_walk =
    super::Walk::begin(&missing_mf, outgoing, Version::V03, &mut zero_begin).unwrap();
  let mut sink = Vec::new();
  let mut refused = None;
  loop {
    match zero_walk.step(&missing_mf, &mut room(), &mut sink) {
      Ok(true) => {}
      Ok(false) => break,
      Err(err) => {
        refused = Some(err);
        break;
      }
    }
  }
  assert_eq!(
    refused,
    Some(Refusal::Store {
      what: "a manifest revision",
    })
  );
}

/// Verifies a `Named` pull under tight `begin` admission bounds `sent_manifest_texts` and completes.
fn assert_named_pull_bounds_table_bytes(served: &Served) {
  let pull_outgoing = Outgoing {
    heads: vec![19],
    common: vec![0],
    missing: core::iter::once(1..20).collect(),
  };
  let mut named_begin = Admission::new(256);
  let mut named_walk =
    super::Walk::begin(served, &pull_outgoing, Version::V03, &mut named_begin).unwrap();
  let named_cap = named_begin.left();
  let mut pull_out = Vec::new();
  while named_walk.step(served, &mut room(), &mut pull_out).unwrap() {
    assert!(named_walk.table_bytes_held() <= named_cap);
  }
  assert_eq!(named_walk.table_bytes_held(), 0);
  let pull_cg = Changegroup::decode(&pull_out, Version::V03, &mut room()).unwrap();
  assert_eq!((pull_cg.changelog.len(), pull_cg.manifests.len()), (19, 19));
}

/// W6-HG-CG R1 P3 (bounded O(revs) tables): do clone a 20-commit let-go stored-delta history with
/// a tight `begin` admission (smaller than unbounded tables) and verify `table_bytes_held()` never
/// exceeds the `begin` cap and drops to zero at completion while decoded texts match the oracle
/// byte-for-byte; also verify `Named` pull bounds `sent_manifest_texts` and 0-budget missing
/// manifest falls back to inline `holds_manifest`.
#[test]
fn a_walk_and_named_bound_retained_tables_to_begin_admission() {
  let (served, outgoing) = linear_let_go_store(20);
  // 20-rev unbounded tables need >5,300 B; 1,200 B fits the 20-rev open-file map (1,040 B) while
  // forcing eviction/capping on `changelog_nodes`, `manifest_nodes`, `changesets.sent`, `manifests.sent`.
  let mut begin_room = Admission::new(1_200);
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut begin_room).unwrap();
  let cap = begin_room.left();
  let mut out = Vec::new();
  let mut peak = 0_u64;
  while walk.step(&served, &mut room(), &mut out).unwrap() {
    let held = walk.table_bytes_held();
    assert!(
      held <= cap,
      "table_bytes_held {held} exceeded begin cap {cap}"
    );
    peak = peak.max(held);
  }
  assert!(peak > 0, "expected bounded tables to charge non-zero bytes");
  assert_eq!(
    walk.table_bytes_held(),
    0,
    "tables must be freed at walk end"
  );
  let decoded = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  assert_eq!((decoded.changelog.len(), decoded.manifests.len()), (20, 20));
  assert_served_texts(&served, &decoded, false);

  assert_named_pull_bounds_table_bytes(&served);
  assert_zero_budget_missing_manifest_refused(served, &outgoing);
}

/// W6-HG-CG R1 P2/P3 (`manifest_from_delta`): do apply empty, line-0 replacement, partial line-0
/// byte-level, and shift-past-line-0 deltas. Expect exact manifest node recovery on the first three
/// and `None` (triggering index fallback) on the shift-past-line-0 delta.
#[test]
fn manifest_from_delta_recovers_line_zero_and_defers_shifted_deltas() {
  let base_mf: Node = [0x12; 20];
  let next_mf: Node = [0xab; 20];
  let base_hex: String = base_mf.iter().map(|b| format!("{b:02x}")).collect();
  let next_hex: String = next_mf.iter().map(|b| format!("{b:02x}")).collect();
  let base_text = format!("{base_hex}\nauthor\n0 0\n\nmsg\n").into_bytes();
  let next_text = format!("{next_hex}\nauthor\n0 0\n\nmsg\n").into_bytes();

  // Empty delta: unchanged manifest.
  assert_eq!(super::manifest_from_delta(base_mf, &[]), Some(base_mf));

  // Standard line-based delta replacing line 0.
  let mut line_delta = Vec::new();
  delta::encode_lines(&base_text, &next_text, &mut line_delta).unwrap();
  assert_eq!(
    super::manifest_from_delta(base_mf, &line_delta),
    Some(next_mf)
  );

  // Byte-level delta touching only bytes 4..8 inside line 0.
  let mut partial_mf = base_mf;
  partial_mf[2] = 0xff;
  partial_mf[3] = 0x00;
  let mut partial_delta = Vec::new();
  partial_delta.extend_from_slice(&4_i32.to_be_bytes());
  partial_delta.extend_from_slice(&8_i32.to_be_bytes());
  partial_delta.extend_from_slice(&4_i32.to_be_bytes());
  partial_delta.extend_from_slice(b"ff00");
  assert_eq!(
    super::manifest_from_delta(base_mf, &partial_delta),
    Some(partial_mf)
  );

  // Delta deleting bytes 0..50 shifts bytes from past line 0: must return None for index fallback.
  let mut shift_delta = Vec::new();
  shift_delta.extend_from_slice(&0_i32.to_be_bytes());
  shift_delta.extend_from_slice(&50_i32.to_be_bytes());
  shift_delta.extend_from_slice(&0_i32.to_be_bytes());
  assert_eq!(super::manifest_from_delta(base_mf, &shift_delta), None);
}

/// W6-HG-CG R2 P5 (`manifest_from_delta` boundary validation): do append valid, truncated,
/// negative-length, and out-of-order trailing hunks after a valid line-0 replacement. Expect
/// `Some(next_mf)` for valid monotone hunks and `None` for any malformed or out-of-order trailing
/// hunk.
#[test]
fn manifest_from_delta_rejects_malformed_and_out_of_order_trailing_hunks() {
  let base_mf: Node = [0x12; 20];
  let next_mf: Node = [0xab; 20];
  let next_hex: String = next_mf.iter().map(|b| format!("{b:02x}")).collect();
  let mut line_zero = Vec::new();
  line_zero.extend_from_slice(&0_i32.to_be_bytes());
  line_zero.extend_from_slice(&41_i32.to_be_bytes());
  line_zero.extend_from_slice(&41_i32.to_be_bytes());
  line_zero.extend_from_slice(next_hex.as_bytes());
  line_zero.push(b'\n');

  // Valid line-0 hunk + valid monotone trailing hunk at 41..50 -> Some(next_mf).
  let mut valid_two = line_zero.clone();
  valid_two.extend_from_slice(&41_i32.to_be_bytes());
  valid_two.extend_from_slice(&50_i32.to_be_bytes());
  valid_two.extend_from_slice(&3_i32.to_be_bytes());
  valid_two.extend_from_slice(b"abc");
  assert_eq!(
    super::manifest_from_delta(base_mf, &valid_two),
    Some(next_mf)
  );

  // Valid line-0 hunk + truncated trailing header -> None.
  let mut truncated = line_zero.clone();
  truncated.extend_from_slice(&[0x00, 0x01, 0x02]);
  assert_eq!(super::manifest_from_delta(base_mf, &truncated), None);

  // Valid line-0 hunk + negative-length trailing hunk -> None.
  let mut negative_len = line_zero.clone();
  negative_len.extend_from_slice(&41_i32.to_be_bytes());
  negative_len.extend_from_slice(&50_i32.to_be_bytes());
  negative_len.extend_from_slice(&(-1_i32).to_be_bytes());
  assert_eq!(super::manifest_from_delta(base_mf, &negative_len), None);

  // Valid line-0 hunk + out-of-order trailing hunk (`start = 40 < prev_end = 41`) -> None.
  let mut out_of_order = line_zero;
  out_of_order.extend_from_slice(&40_i32.to_be_bytes());
  out_of_order.extend_from_slice(&45_i32.to_be_bytes());
  out_of_order.extend_from_slice(&2_i32.to_be_bytes());
  out_of_order.extend_from_slice(b"xy");
  assert_eq!(super::manifest_from_delta(base_mf, &out_of_order), None);
}

/// W6-HG-CG R2 P3 (whole `getbundle()` / `changegroup()` `table_budget` accounting): do run a
/// shared-admission walk and whole `getbundle()` on a 20-commit let-go stored-delta history.
/// Expect: every byte held in retained tables is charged directly against the shared `Admission`
/// (never 2× admission across tables + output), reclaimed cleanly on tight room, and byte-exact.
#[test]
fn whole_getbundle_and_changegroup_account_table_budget_within_shared_admission() {
  let (served, outgoing) = linear_let_go_store(20);
  // 1. Verify direct shared-admission charging: at every step, spent admission >= table_bytes_held.
  let initial = 1_u64 << 20;
  let mut shared = Admission::new(initial);
  let mut walk = super::Walk::begin(&served, &outgoing, Version::V03, &mut shared).unwrap();
  walk.share_table_budget();
  let mut out = Vec::new();
  let mut peak_tables = 0_u64;
  while walk.step(&served, &mut shared, &mut out).unwrap() {
    let held = walk.table_bytes_held();
    let spent = initial - shared.left();
    assert!(
      spent >= held,
      "shared admission spent ({spent}) must include live table_bytes_held ({held})"
    );
    peak_tables = peak_tables.max(held);
  }
  assert!(
    peak_tables > 0,
    "expected retained tables to charge shared admission"
  );
  assert_eq!(walk.table_bytes_held(), 0);

  // 2. Verify whole `getbundle()` with shared accounting + reclaim under tight admission.
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    ..Asked::default()
  };
  let mut full_out = Vec::new();
  getbundle(&served, &asked, &mut room(), &mut full_out).unwrap();
  let min_room = least_room(1 << 20, |budget| {
    getbundle(
      &served,
      &asked,
      &mut Admission::new(budget),
      &mut Vec::new(),
    )
    .is_ok()
  });
  let mut tight_out = Vec::new();
  getbundle(
    &served,
    &asked,
    &mut Admission::new(min_room),
    &mut tight_out,
  )
  .unwrap();
  assert_eq!(tight_out, full_out);
  let below = getbundle(
    &served,
    &asked,
    &mut Admission::new(min_room - 1),
    &mut Vec::new(),
  );
  assert!(matches!(below, Err(Refusal::PastAdmission(_))));
}

/// W6-HG-CG R1 P4: `Answering::step_walk` yields when `walk.step` skips a row without writing bytes
/// instead of spinning through unbounded consecutive skipped rows.
#[test]
fn step_walk_yields_on_skipped_manifest_rows_without_spinning() {
  let parents = [[None, None], [Some(0), None], [Some(1), None]];
  let edits: Vec<Edit> = (0..3u8).map(|at| (vec![(0, at)], 0)).collect();
  let (mut served, _) = filled(shaped(&parents), &edits);
  served.step_copy_bytes = Some(64 * 1024);
  // Add 5 unlinked manifest entries (whose link is not in `missing`) ahead of manifest end.
  for pos in 3..8_u64 {
    let mut mf_node = [0u8; 20];
    mf_node[0] = u8::try_from(pos).unwrap();
    served.manifests.insert(
      mf_node,
      Kept {
        position: pos,
        parents: [NULL_NODE, NULL_NODE],
        link: [0xee; 20],
        flags: 0,
        text: format!("extra{pos}\0{}\n", "0".repeat(40)).into_bytes(),
      },
    );
  }
  let blob = caps(CLIENT_BLOB);
  let asked = Asked {
    bundlecaps: &blob,
    ..Asked::default()
  };
  let mut answering = super::Answering::begin(&served, &asked, &mut room()).unwrap();
  let mut out = Vec::new();
  let mut empty_turns = 0_usize;
  let mut total_turns = 0_usize;
  loop {
    let before = out.len();
    let more = answering.step(&served, &mut room(), &mut out).unwrap();
    total_turns += 1;
    if out.len() == before {
      empty_turns += 1;
    }
    assert!(total_turns < 100, "unexpected spin");
    if !more {
      break;
    }
  }
  // Each of the 5 skipped manifest rows must yield (after the 1st skips into the chunk containing
  // real manifests, the remaining 4+ yield with 0 bytes written rather than spinning).
  assert!(
    empty_turns >= 4,
    "expected step_walk to yield on skipped manifest rows (empty_turns={empty_turns}, total={total_turns})"
  );
}

/// Real `Indexed` view paired with an in-memory file-row table so `getbundle` / `changegroup` tests
/// exercise production multi-window `ContentStore` lending and resident delta chains directly.
struct SyncIndexed<'a> {
  inner: &'a crate::serve::indexed::Indexed<'a>,
  rows: &'a BTreeMap<(Vec<u8>, Node), crate::render::StoredRevision>,
  chunks: &'a BTreeMap<[u8; 32], Vec<u8>>,
  texts: &'a BTreeMap<[u8; 32], Vec<u8>>,
  hide_manifest: Option<Node>,
}

impl Repository for SyncIndexed<'_> {
  fn markers(&self) -> impl Iterator<Item = Marker<'_>> {
    self.inner.markers()
  }
  fn count(&self) -> Rev {
    self.inner.count()
  }
  fn node(&self, rev: Rev) -> Option<Node> {
    self.inner.node(rev)
  }
  fn rev(&self, node: &Node) -> Option<Rev> {
    self.inner.rev(node)
  }
  fn parents(&self, rev: Rev) -> [Option<Rev>; 2] {
    self.inner.parents(rev)
  }
  fn branch(&self, rev: Rev) -> &[u8] {
    self.inner.branch(rev)
  }
  fn closes(&self, rev: Rev) -> bool {
    self.inner.closes(rev)
  }
  fn phase(&self, rev: Rev) -> Phase {
    self.inner.phase(rev)
  }
  fn publishing(&self) -> bool {
    self.inner.publishing()
  }
  fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
    self.inner.bookmarks()
  }
  fn draft_roots(&self) -> impl Iterator<Item = Node> {
    self.inner.draft_roots()
  }
  fn manifest_not_at_hand(&self, rev: Rev) -> Option<(Node, u64)> {
    self.inner.manifest_not_at_hand(rev)
  }
  fn tags_file(&self, rev: Rev, admission: &mut Admission) -> Result<Option<Node>, Refusal> {
    self.inner.tags_file(rev, admission)
  }
}

impl Store for SyncIndexed<'_> {
  fn rows_a_step(&self) -> u64 {
    self.inner.rows_a_step()
  }
  fn text_bytes_a_step(&self) -> u64 {
    self.inner.text_bytes_a_step()
  }
  fn step_copy(&self) -> crate::render::StepCopy {
    self.inner.step_copy()
  }
  fn changeset_text(
    &self,
    rev: Rev,
    room: &mut Admission,
  ) -> Result<Option<Cow<'_, [u8]>>, PastAdmission> {
    self.inner.changeset_text(rev, room)
  }
  fn manifest(
    &self,
    node: &Node,
    room: &mut Admission,
  ) -> Result<Option<Logged<'_>>, PastAdmission> {
    if self.hide_manifest == Some(*node) {
      return Ok(None);
    }
    self.inner.manifest(node, room)
  }
  fn file_entry(&self, path: &[u8], node: &Node) -> Option<super::FileEntry> {
    self.inner.file_entry(path, node)
  }
  fn manifest_linked(&self, position: u64) -> Option<Walked> {
    self.inner.manifest_linked(position)
  }
  fn file_linked_from(&self, from: (&[u8], u64)) -> Option<(Vec<u8>, u64, Walked)> {
    self.inner.file_linked_from(from)
  }
  fn manifest_delta(
    &self,
    position: u64,
    room: &mut Admission,
  ) -> Result<Option<super::StoredDelta<'_>>, PastAdmission> {
    self.inner.manifest_delta(position, room)
  }
  fn holds_manifest(&self, node: &Node) -> bool {
    self.inner.holds_manifest(node)
  }
  fn log_text_len(&self, log: super::WholeLog, node: &Node) -> Option<u64> {
    self.inner.log_text_len(log, node)
  }
  fn manifest_entry(&self, node: &Node) -> Option<super::FileEntry> {
    self.inner.manifest_entry(node)
  }
  fn serves_every_changeset(&self) -> bool {
    self.inner.serves_every_changeset()
  }
  fn changeset_meta(&self, rev: Rev) -> Option<(Node, u16)> {
    self.inner.changeset_meta(rev)
  }
  fn changelog_batch_from(
    &self,
    from: Rev,
    limit: usize,
    out: &mut Vec<super::ChangelogEntry>,
  ) -> Result<(), Refusal> {
    self.inner.changelog_batch_from(from, limit, out)
  }
  fn manifest_batch_from(
    &self,
    from: u64,
    limit: usize,
    out: &mut Vec<super::LogRowEntry>,
  ) -> Result<(), Refusal> {
    self.inner.manifest_batch_from(from, limit, out)
  }
  fn file_batch_from(
    &self,
    from: (&[u8], u64),
    limit: usize,
    out: &mut Vec<(Vec<u8>, Vec<super::LogRowEntry>)>,
  ) -> Result<usize, Refusal> {
    self.inner.file_batch_from(from, limit, out)
  }
  fn stored_now(&self, want: &crate::render::Want) -> Option<super::Given> {
    match want {
      crate::render::Want::Rows { logs } => Some(super::Given::Rows(
        logs
          .iter()
          .map(|(path, nodes)| {
            nodes
              .iter()
              .map(|node| self.rows.get(&(path.clone(), *node)).copied())
              .collect()
          })
          .collect(),
      )),
      crate::render::Want::Chunks { places } => Some(super::Given::Chunks(
        places
          .iter()
          .map(|place| self.chunks.get(&place.payload).cloned().unwrap_or_default())
          .collect(),
      )),
      crate::render::Want::Texts { texts: asked, most } => {
        let mut total = 0_u64;
        let mut out = Vec::new();
        for id in asked {
          let bytes = self.texts.get(id)?.clone();
          total = total.saturating_add(u64::try_from(bytes.len()).unwrap());
          if total > *most {
            return Some(super::Given::TextsPast);
          }
          out.push(bytes);
        }
        Some(super::Given::Texts(out))
      }
    }
  }
}

/// Owned resident store + index + file rows backing [`SyncIndexed`].
struct ResidentRepo {
  store: slates_vcs::ContentStore,
  index: crate::index::HgIndex,
  rows: BTreeMap<(Vec<u8>, Node), crate::render::StoredRevision>,
  chunks: BTreeMap<[u8; 32], Vec<u8>>,
  texts: BTreeMap<[u8; 32], Vec<u8>>,
  cs_nodes: Vec<Node>,
  mf_texts: Vec<Vec<u8>>,
}

/// Builds a resident repository with 4 KiB content windows, delta-stored manifests, a multi-window
/// changeset (rev `commits - 2`), and a large multi-window manifest (rev `commits - 1`).
fn resident_multi_window_repo(commits: usize) -> ResidentRepo {
  let mut store = slates_vcs::ContentStore::new(32 * 1024 * 1024, 4_096).unwrap();
  let mut index = crate::index::HgIndex::new();
  let mut rows = BTreeMap::new();
  let mut chunks = BTreeMap::new();
  let mut texts = BTreeMap::new();
  let mut cs_nodes = Vec::with_capacity(commits);
  let mut mf_texts = Vec::with_capacity(commits);
  let (mut p_cs, mut p_mf) = (NULL_NODE, NULL_NODE);
  let f0 = b"x".to_vec();
  let f0_n = node::compute(&NULL_NODE, &NULL_NODE, &f0).unwrap();
  let f0_id = store.put_object(&f0).unwrap();
  let f0_hex = String::from_utf8(hex(&f0_n)).unwrap();
  for rev in 0..commits {
    let mf_text = if rev + 1 == commits {
      let mut buf = Vec::new();
      for idx in 0..400_usize {
        buf.extend_from_slice(format!("dir/file_{idx:04}.txt\0{f0_hex}\n").as_bytes());
      }
      buf
    } else {
      format!("f_{rev:04}.txt\0{f0_hex}\n").into_bytes()
    };
    let mf_n = node::compute(&p_mf, &NULL_NODE, &mf_text).unwrap();
    let mf_id = store.put_object(&mf_text).unwrap();
    let mf_hex = String::from_utf8(hex(&mf_n)).unwrap();
    let cs_body = if rev + 2 == commits {
      format!("c{rev}\n{}", "m".repeat(5_000))
    } else {
      format!("c{rev}\n")
    };
    let cs_text = format!("{mf_hex}\nrev\n{rev} 0\n\n{cs_body}").into_bytes();
    let cs_n = node::compute(&p_cs, &NULL_NODE, &cs_text).unwrap();
    let cs_id = store.put_object(&cs_text).unwrap();
    index
      .append_changesets(
        &mut store,
        &[crate::index::NewChangeset {
          node: cs_n,
          p1: p_cs,
          p2: NULL_NODE,
          flags: 0,
          len: u64::try_from(cs_text.len()).unwrap(),
          text: cs_id,
          manifest: mf_n,
          closed: false,
          branch: b"default",
        }],
      )
      .unwrap();
    index
      .append_revisions(
        &mut store,
        crate::index::Log::Manifest,
        &[crate::index::NewRevision {
          node: mf_n,
          p1: p_mf,
          p2: NULL_NODE,
          link: cs_n,
          flags: 0,
          len: u64::try_from(mf_text.len()).unwrap(),
          bytes: mf_id,
          block: None,
        }],
      )
      .unwrap();
    if rev == 0 {
      index
        .append_revisions(
          &mut store,
          crate::index::Log::File(b"f.txt"),
          &[crate::index::NewRevision {
            node: f0_n,
            p1: NULL_NODE,
            p2: NULL_NODE,
            link: cs_n,
            flags: 0,
            len: u64::try_from(f0.len()).unwrap(),
            bytes: f0_id,
            block: None,
          }],
        )
        .unwrap();
      let tid = slates_vcs::ContentId::of(&f0).0;
      texts.insert(tid, f0.clone());
      chunks.insert(tid, f0.clone());
      rows.insert(
        (b"f.txt".to_vec(), f0_n),
        crate::render::StoredRevision {
          text: tid,
          base: None,
          place: crate::render::StoredPlace {
            payload: tid,
            offset: 0,
            len: u64::try_from(f0.len()).unwrap(),
            chunk: false,
          },
        },
      );
    }
    cs_nodes.push(cs_n);
    mf_texts.push(mf_text);
    p_cs = cs_n;
    p_mf = mf_n;
  }
  ResidentRepo {
    store,
    index,
    rows,
    chunks,
    texts,
    cs_nodes,
    mf_texts,
  }
}

/// Returns the peak retained table bytes observed across a shared-admission walk over `sync`.
fn peak_shared_table_bytes(sync: &SyncIndexed<'_>, outgoing: &Outgoing) -> u64 {
  let mut shared = Admission::new(16 * 1024 * 1024);
  let mut walk = super::Walk::begin(sync, outgoing, Version::V03, &mut shared).unwrap();
  walk.share_table_budget();
  let mut out = Vec::new();
  let mut peak = 0_u64;
  while walk.step(sync, &mut shared, &mut out).unwrap() {
    peak = peak.max(walk.table_bytes_held());
  }
  peak
}

/// Decodes a bundle2 stream into `(part_kind, concatenated_payload)` tuples so coalesced chunk
/// boundaries (`StepCopy`) can vary while verifying byte-identical part payloads.
fn bundle2_part_payloads(wire: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
  let stream = Bundle2::decode(wire, &mut room()).unwrap();
  let mut parts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
  for event in &stream.events {
    match event {
      crate::bundle2::Event::Open(idx) => {
        parts.push((stream.parts[*idx].kind.to_vec(), Vec::new()));
      }
      crate::bundle2::Event::Chunk(bytes) => {
        parts.last_mut().unwrap().1.extend_from_slice(bytes);
      }
      crate::bundle2::Event::Close => {}
      crate::bundle2::Event::Interrupt | crate::bundle2::Event::EmptyInterrupt => {
        panic!("unexpected bundle2 interrupt event");
      }
    }
  }
  parts
}

/// Asserts strict monotonicity of `run` across `[exact_min, exact_min + span]`: `exact_min - 1`
/// fails with `PastAdmission`, and every sampled budget in `[exact_min, exact_min + span]`
/// succeeds with output semantically identical under `compare`.
fn assert_monotone_admission<E: PartialEq + core::fmt::Debug>(
  label: &str,
  expected: &E,
  exact_spent: u64,
  span: u64,
  run: impl Fn(u64) -> Result<Vec<u8>, Refusal>,
  project: impl Fn(&[u8]) -> E,
) {
  let exact_min = least_room(exact_spent, |budget| run(budget).is_ok());
  assert!(
    matches!(
      run(exact_min.saturating_sub(1)),
      Err(Refusal::PastAdmission(_))
    ),
    "[{label}] expected PastAdmission at exact_min - 1 ({})",
    exact_min.saturating_sub(1)
  );
  let stride = (span / 64).max(1);
  let mut offset = 0_u64;
  while offset <= span {
    let budget = exact_min.saturating_add(offset);
    let got = run(budget).unwrap_or_else(|err| {
      panic!(
        "[{label}] non-monotone Admission: succeeded at {exact_min} B, failed at {budget} B (+{offset} B) with {err:?}"
      )
    });
    assert_eq!(
      &project(&got),
      expected,
      "[{label}] output drift at budget={budget}"
    );
    offset = offset.saturating_add(stride);
  }
  let top = exact_min.saturating_add(span);
  let got_top = run(top).unwrap_or_else(|err| {
    panic!("[{label}] non-monotone Admission at top budget {top} B: {err:?}")
  });
  assert_eq!(
    &project(&got_top),
    expected,
    "[{label}] output drift at top={top}"
  );
}

/// W6-HG-CG R3 P2: do run whole `getbundle()` and `changegroup()` on both a clone (`Walk` link
/// path) and a pull (`Named` path) over a real 4 KiB-window `ContentStore` with delta-stored
/// manifests, a multi-window resident changeset, and a large multi-window resident manifest, for
/// both unstepped (`StepCopy = u64::MAX`) and coalesced (`StepCopy = 94_797`). Expect: strict
/// `Admission` monotonicity across `[exact_min, exact_min + table_bytes + manifest_len]` with zero
/// leaked or double-charged resident-lending bytes on `PastAdmission` retry.
#[test]
fn resident_lending_admission_is_monotone_across_reclaim_and_coalescing() {
  let repo = resident_multi_window_repo(300);
  let mf_len = u64::try_from(repo.mf_texts.last().unwrap().len()).unwrap();
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let blob = caps(CLIENT_BLOB);
  let common_hex = hex(&repo.cs_nodes[0]);
  let clone_asked = Asked {
    bundlecaps: &blob,
    ..Asked::default()
  };
  let pull_asked = Asked {
    bundlecaps: &blob,
    common: &common_hex,
    ..Asked::default()
  };

  for (step_label, step_bytes) in [("unstepped", u64::MAX), ("coalesced_94797", 94_797_u64)] {
    let view = crate::serve::indexed::Indexed::new(
      &repo.index,
      &repo.store,
      state,
      (
        crate::render::StepCopy::unlearned(step_bytes, 128),
        &mut room(),
      ),
    )
    .unwrap();
    let sync = SyncIndexed {
      inner: &view,
      rows: &repo.rows,
      chunks: &repo.chunks,
      texts: &repo.texts,
      hide_manifest: None,
    };

    for (mode_label, asked, common) in [
      ("clone", clone_asked, &[][..]),
      ("pull", pull_asked, common_hex.as_slice()),
    ] {
      let outgoing = pull::outgoing(&sync, &[], common, &mut room()).unwrap();
      let table_bytes = peak_shared_table_bytes(&sync, &outgoing);
      assert!(
        table_bytes > mf_len,
        "[{mode_label}] table_bytes ({table_bytes}) must exceed mf_len ({mf_len}) to cover reclaim hole"
      );
      let span = table_bytes.saturating_add(mf_len);

      let mut expected_gb = Vec::new();
      let mut big_gb = Admission::new(16 * 1024 * 1024);
      getbundle(&sync, &asked, &mut big_gb, &mut expected_gb).unwrap();
      let exact_gb = (16 * 1024 * 1024) - big_gb.left();
      let expected_parts = bundle2_part_payloads(&expected_gb);
      assert_monotone_admission(
        &format!("getbundle:{mode_label}:{step_label}"),
        &expected_parts,
        exact_gb,
        span,
        |budget| {
          let mut out = Vec::new();
          getbundle(&sync, &asked, &mut Admission::new(budget), &mut out)?;
          Ok(out)
        },
        bundle2_part_payloads,
      );

      if step_bytes == u64::MAX {
        let mut big_cg = Admission::new(16 * 1024 * 1024);
        let expected_cg = changegroup(&sync, &outgoing, Version::V03, &mut big_cg).unwrap();
        let exact_cg = (16 * 1024 * 1024) - big_cg.left();
        assert_monotone_admission(
          &format!("changegroup:{mode_label}"),
          &expected_cg,
          exact_cg,
          span,
          |budget| changegroup(&sync, &outgoing, Version::V03, &mut Admission::new(budget)),
          <[u8]>::to_vec,
        );
      }
    }
  }
}

/// Appends a single changeset + manifest revision pair to `(store, index)` using `stored` delta
/// fields so tests can place an explicit non-consecutive resident manifest delta on `base`.
fn append_resident_commit(
  store: &mut slates_vcs::ContentStore,
  index: &mut crate::index::HgIndex,
  rev: usize,
  (p_cs, p_mf): (Node, Node),
  (mf_text, mf_bytes, stored): (&[u8], &[u8], crate::index::Stored),
) -> (Node, Node) {
  let mf_n = node::compute(&p_mf, &NULL_NODE, mf_text).unwrap();
  let mf_id = store.put_object(mf_bytes).unwrap();
  let cs_text = format!(
    "{}\nrev\n{rev} 0\n\nc{rev}\n",
    String::from_utf8(hex(&mf_n)).unwrap()
  )
  .into_bytes();
  let cs_n = node::compute(&p_cs, &NULL_NODE, &cs_text).unwrap();
  let cs_id = store.put_object(&cs_text).unwrap();
  index
    .append_changesets(
      store,
      &[crate::index::NewChangeset {
        node: cs_n,
        p1: p_cs,
        p2: NULL_NODE,
        flags: 0,
        len: u64::try_from(cs_text.len()).unwrap(),
        text: cs_id,
        manifest: mf_n,
        closed: false,
        branch: b"default",
      }],
    )
    .unwrap();
  index
    .append_stored(
      store,
      crate::index::Log::Manifest,
      &[(
        crate::index::NewRevision {
          node: mf_n,
          p1: p_mf,
          p2: NULL_NODE,
          link: cs_n,
          flags: 0,
          len: u64::try_from(mf_text.len()).unwrap(),
          bytes: mf_id,
          block: None,
        },
        stored,
      )],
    )
    .unwrap();
  (cs_n, mf_n)
}

/// Builds the 3-commit 4 KiB-window store whose manifest 2 rests on non-consecutive base 0 with a
/// multi-window stored delta (`> 4096 B`).
fn non_consecutive_delta_fixture() -> (
  slates_vcs::ContentStore,
  crate::index::HgIndex,
  Node,
  Vec<u8>,
  u64,
) {
  let mut store = slates_vcs::ContentStore::new(16 * 1024 * 1024, 4_096).unwrap();
  let mut index = crate::index::HgIndex::new();
  let f0_hex = String::from_utf8(hex(&[0x11; 20])).unwrap();
  let mf0 = format!("a.txt\0{f0_hex}\n").into_bytes();
  let mf1 = format!("b.txt\0{f0_hex}\n").into_bytes();
  let mut mf2 = Vec::new();
  for idx in 0..120_usize {
    mf2.extend_from_slice(format!("c/file_{idx:04}.txt\0{f0_hex}\n").as_bytes());
  }
  let mut delta_0_to_2 = Vec::new();
  delta::encode_lines(&mf0, &mf2, &mut delta_0_to_2).unwrap();
  let delta_len = u64::try_from(delta_0_to_2.len()).unwrap();
  assert!(
    delta_len > 4_096,
    "non-consecutive delta ({delta_len} B) must span >1 4 KiB window"
  );
  let (cs0, n_mf0) = append_resident_commit(
    &mut store,
    &mut index,
    0,
    (NULL_NODE, NULL_NODE),
    (&mf0, &mf0, (u32::MAX, 0, 0)),
  );
  let (cs1, n_mf1) = append_resident_commit(
    &mut store,
    &mut index,
    1,
    (cs0, n_mf0),
    (&mf1, &mf1, (u32::MAX, 0, 0)),
  );
  let (_cs2, n_mf2) = append_resident_commit(
    &mut store,
    &mut index,
    2,
    (cs1, n_mf1),
    (&mf2, &delta_0_to_2, (0, delta_len, delta_len)),
  );
  (store, index, n_mf2, mf2, delta_len)
}

/// W6-HG-CG R3 P4: do emit a resident manifest whose stored delta spans multiple 4 KiB windows and
/// rests on a non-consecutive base (`base = 0 != sent_position = 1`), giving the manifest step the
/// exact fulltext rebuild + emit budget (`mf2.len() * 2 + HUNK_HEADER_LEN`) with zero headroom for
/// the discarded delta copy. Expect: the discarded temporary delta copy charge is refunded before
/// `store.manifest`, the step succeeds with `room.left() == 0`, and `manifest_delta` non-vacuously
/// charged `delta_len > 4096` bytes when probed directly.
#[test]
fn discarded_non_consecutive_manifest_delta_refunds_copy_charge() {
  let (store, index, n_mf2, mf2, delta_len) = non_consecutive_delta_fixture();
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = crate::serve::indexed::Indexed::new(
    &index,
    &store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();
  let (rows, chunks, texts) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
  let sync = SyncIndexed {
    inner: &view,
    rows: &rows,
    chunks: &chunks,
    texts: &texts,
    hide_manifest: None,
  };

  let mut probe = Admission::new(delta_len.saturating_add(128));
  let lent = sync.manifest_delta(2, &mut probe).unwrap().unwrap();
  assert_eq!(lent.0, 0, "manifest 2 delta must rest on base 0");
  assert_eq!(delta_len.saturating_add(128) - probe.left(), delta_len);

  let outgoing = pull::outgoing(&sync, &[], &[], &mut room()).unwrap();
  let mut walk = super::Walk::begin(&sync, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  for _ in 0..6 {
    let _ = walk.step(&sync, &mut room(), &mut out).unwrap();
  }
  let mf2_len = u64::try_from(mf2.len()).unwrap();
  let exact_mf2_step = mf2_len
    .saturating_mul(2)
    .saturating_add(u64::try_from(delta::HUNK_HEADER_LEN).unwrap());
  let mut tight = Admission::new(exact_mf2_step);
  assert!(walk.step(&sync, &mut tight, &mut out).unwrap());
  assert_eq!(tight.left(), 0);
  while walk.step(&sync, &mut room(), &mut out).unwrap() {}
  let decoded = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let manifests = &decoded.revisions[decoded.manifests];
  assert_eq!((manifests.len(), manifests[2].node), (3, n_mf2));
  let rebuilt = delta::apply(&[], manifests[2].data, &mut room()).unwrap();
  assert_eq!(rebuilt, mf2);
}

/// Fixture holding a 2-commit 4 KiB-window store whose rev 1 has both a multi-window resident
/// changeset (`> 4 KiB`) and a multi-window consecutive resident manifest delta (`> 4 KiB`).
struct MultiWindowPair {
  store: slates_vcs::ContentStore,
  index: crate::index::HgIndex,
  cs0: Node,
  n_mf1: Node,
  mf1: Vec<u8>,
  cs1_len: u64,
  delta_len: u64,
}

/// Builds [`MultiWindowPair`] for testing transactional `PastAdmission` rollback across all four
/// resident-lending paths.
fn multi_window_pair_fixture() -> MultiWindowPair {
  let mut store = slates_vcs::ContentStore::new(16 * 1024 * 1024, 4_096).unwrap();
  let mut index = crate::index::HgIndex::new();
  let f0_hex = String::from_utf8(hex(&[0x22; 20])).unwrap();
  let mf0 = format!("a.txt\0{f0_hex}\n").into_bytes();
  let mut mf1 = Vec::new();
  for idx in 0..120_usize {
    mf1.extend_from_slice(format!("d/file_{idx:04}.txt\0{f0_hex}\n").as_bytes());
  }
  let mut delta_0_to_1 = Vec::new();
  delta::encode_lines(&mf0, &mf1, &mut delta_0_to_1).unwrap();
  let delta_len = u64::try_from(delta_0_to_1.len()).unwrap();
  assert!(delta_len > 4_096);

  let (cs0, n_mf0) = append_resident_commit(
    &mut store,
    &mut index,
    0,
    (NULL_NODE, NULL_NODE),
    (&mf0, &mf0, (u32::MAX, 0, 0)),
  );
  let n_mf1 = node::compute(&n_mf0, &NULL_NODE, &mf1).unwrap();
  let mf1_id = store.put_object(&delta_0_to_1).unwrap();
  let cs1_text = format!(
    "{}\nrev\n1 0\n\n{}\n",
    String::from_utf8(hex(&n_mf1)).unwrap(),
    "z".repeat(5_000)
  )
  .into_bytes();
  let cs1_len = u64::try_from(cs1_text.len()).unwrap();
  assert!(cs1_len > 4_096);
  let cs1 = node::compute(&cs0, &NULL_NODE, &cs1_text).unwrap();
  let cs1_id = store.put_object(&cs1_text).unwrap();
  index
    .append_changesets(
      &mut store,
      &[crate::index::NewChangeset {
        node: cs1,
        p1: cs0,
        p2: NULL_NODE,
        flags: 0,
        len: cs1_len,
        text: cs1_id,
        manifest: n_mf1,
        closed: false,
        branch: b"default",
      }],
    )
    .unwrap();
  index
    .append_stored(
      &mut store,
      crate::index::Log::Manifest,
      &[(
        crate::index::NewRevision {
          node: n_mf1,
          p1: n_mf0,
          p2: NULL_NODE,
          link: cs1,
          flags: 0,
          len: u64::try_from(mf1.len()).unwrap(),
          bytes: mf1_id,
          block: None,
        },
        (0, delta_len, delta_len),
      )],
    )
    .unwrap();
  MultiWindowPair {
    store,
    index,
    cs0,
    n_mf1,
    mf1,
    cs1_len,
    delta_len,
  }
}

/// Steps `walk` with `budget` and asserts it returns `Err(Refusal::PastAdmission(_))` with zero
/// bytes deducted from `room`.
fn assert_past_admission_preserves_room(
  walk: &mut super::Walk,
  store: &impl Store,
  budget: u64,
  out: &mut Vec<u8>,
  label: &str,
) {
  let mut tight = Admission::new(budget);
  let res = walk.step(store, &mut tight, out);
  assert!(
    matches!(res, Err(Refusal::PastAdmission(_))),
    "[{label}] expected PastAdmission, got {res:?}"
  );
  assert_eq!(
    tight.left(),
    budget,
    "[{label}] leaked resident-lending copy charge on PastAdmission"
  );
}

/// W6-HG-CG R3 P2 (all 4 resident-lending paths): do force `PastAdmission` after a multi-window
/// resident copy in `Walk::emit_resident_changeset`, `Walk::emit_resident_manifest` (consecutive
/// `manifest_delta`), `Named::changeset`, and `Named::manifest_resident`, plus a `Named::changeset`
/// `logs.ask(Manifest)` pause when the changeset is multi-window resident and its manifest is let
/// go. Expect: every aborted attempt returns `room.left()` unchanged (zero bytes leaked) and the
/// `logs.ask` pause charges the multi-window changeset copy once, not twice.
#[test]
fn resident_lending_past_admission_and_pause_are_transactional() {
  let pair = multi_window_pair_fixture();
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = crate::serve::indexed::Indexed::new(
    &pair.index,
    &pair.store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();
  let (rows, chunks, texts) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
  let sync = SyncIndexed {
    inner: &view,
    rows: &rows,
    chunks: &chunks,
    texts: &texts,
    hide_manifest: None,
  };

  let clone_out = pull::outgoing(&sync, &[], &[], &mut room()).unwrap();
  let mut walk = super::Walk::begin(&sync, &clone_out, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  assert!(walk.step(&sync, &mut room(), &mut out).unwrap());
  assert_past_admission_preserves_room(
    &mut walk,
    &sync,
    pair.cs1_len.saturating_add(100),
    &mut out,
    "Walk::emit_resident_changeset",
  );
  for _ in 0..3 {
    let _ = walk.step(&sync, &mut room(), &mut out).unwrap();
  }
  assert_past_admission_preserves_room(
    &mut walk,
    &sync,
    pair.delta_len.saturating_add(10),
    &mut out,
    "Walk::emit_resident_manifest(manifest_delta)",
  );

  let common_hex = hex(&pair.cs0);
  let pull_out = pull::outgoing(&sync, &[], &common_hex, &mut room()).unwrap();
  let mut pull_walk = super::Walk::begin(&sync, &pull_out, Version::V03, &mut room()).unwrap();
  let mut pull_wire = Vec::new();
  let mf1_len = u64::try_from(pair.mf1.len()).unwrap();
  assert_past_admission_preserves_room(
    &mut pull_walk,
    &sync,
    pair.cs1_len.saturating_add(mf1_len).saturating_add(10),
    &mut pull_wire,
    "Named::changeset",
  );
  for _ in 0..2 {
    let _ = pull_walk.step(&sync, &mut room(), &mut pull_wire).unwrap();
  }
  assert_past_admission_preserves_room(
    &mut pull_walk,
    &sync,
    mf1_len.saturating_add(10),
    &mut pull_wire,
    "Named::manifest_resident",
  );

  assert_named_changeset_pause_charges_once(
    &view,
    &pull_out,
    (pair.n_mf1, &pair.mf1),
    pair.cs1_len,
  );
}

/// Verifies `Named::changeset` refunds a multi-window resident changeset copy when pausing for a
/// let-go manifest (`logs.ask(Manifest)`) so the retry charges the copy once, not twice.
fn assert_named_changeset_pause_charges_once(
  view: &crate::serve::indexed::Indexed<'_>,
  pull_out: &Outgoing,
  (n_mf1, mf1): (Node, &[u8]),
  cs1_len: u64,
) {
  let mf1_id = slates_vcs::ContentId::of(mf1).0;
  let mf1_len = u64::try_from(mf1.len()).unwrap();
  let mut rows = BTreeMap::new();
  rows.insert(
    (crate::push::intake::MANIFEST_PATH.to_vec(), n_mf1),
    crate::render::StoredRevision {
      text: mf1_id,
      base: None,
      place: crate::render::StoredPlace {
        payload: mf1_id,
        offset: 0,
        len: mf1_len,
        chunk: false,
      },
    },
  );
  let chunks = BTreeMap::new();
  let mut texts = BTreeMap::new();
  texts.insert(mf1_id, mf1.to_vec());
  let sync = SyncIndexed {
    inner: view,
    rows: &rows,
    chunks: &chunks,
    texts: &texts,
    hide_manifest: Some(n_mf1),
  };
  let mut walk = super::Walk::begin(&sync, pull_out, Version::V03, &mut room()).unwrap();
  let manifest_charge = u64::try_from(core::mem::size_of::<(u64, Node, Node)>()).unwrap();
  let put_charge = cs1_len.saturating_add(u64::try_from(delta::HUNK_HEADER_LEN).unwrap());
  let exact_single_copy = cs1_len
    .saturating_add(mf1_len)
    .saturating_add(manifest_charge)
    .saturating_add(put_charge);
  let mut exact = Admission::new(exact_single_copy);
  assert!(walk.step(&sync, &mut exact, &mut Vec::new()).unwrap());
  assert_eq!(
    exact.left(),
    0,
    "Named::changeset must charge multi-window changeset copy once across logs.ask pause"
  );
}

/// Encodes `base -> target` via `delta::encode_lines` and returns `(delta, len)`.
fn manifest_line_delta(base: &[u8], target: &[u8]) -> (Vec<u8>, u64) {
  let mut encoded = Vec::new();
  delta::encode_lines(base, target, &mut encoded).unwrap();
  let len = u64::try_from(encoded.len()).unwrap();
  (encoded, len)
}

/// Builds a `count`-entry sorted flat manifest with `tag` as the hash byte for `edit_idx` (and
/// `0x11` for all untouched entries) so incremental edits yield tiny O(delta) diffs.
fn large_manifest_text(count: usize, edit_idx: usize, edit_byte: u8) -> Vec<u8> {
  let base_hex = String::from_utf8(hex(&[0x11; 20])).unwrap();
  let edit_hex = String::from_utf8(hex(&[edit_byte; 20])).unwrap();
  let mut out = Vec::new();
  for idx in 0..count {
    let h = if idx == edit_idx {
      &edit_hex
    } else {
      &base_hex
    };
    out.extend_from_slice(format!("pkg/file_{idx:04}.txt\0{h}\n").as_bytes());
  }
  out
}

/// Drives a resident `Indexed` changegroup pull (`heads`, `common`, `version`) to completion and
/// returns `(wire, walk.manifest_deltas_sent(), ManifestPaths)`.
fn drive_indexed_pull(
  view: &crate::serve::indexed::Indexed<'_>,
  heads: &[Node],
  common: &[Node],
  version: Version,
) -> (Vec<u8>, u64, super::ManifestPaths) {
  let (rows, chunks, texts) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
  let sync = SyncIndexed {
    inner: view,
    rows: &rows,
    chunks: &chunks,
    texts: &texts,
    hide_manifest: None,
  };
  let heads_hex: Vec<u8> = heads.iter().map(hex).collect::<Vec<_>>().join(&b' ');
  let common_hex: Vec<u8> = common.iter().map(hex).collect::<Vec<_>>().join(&b' ');
  let outgoing = pull::outgoing(&sync, &heads_hex, &common_hex, &mut room()).unwrap();
  let _ = super::take_manifest_paths();
  let mut walk = super::Walk::begin(&sync, &outgoing, version, &mut room()).unwrap();
  let mut out = Vec::new();
  while walk.step(&sync, &mut room(), &mut out).unwrap() {}
  (
    out,
    walk.manifest_deltas_sent(),
    super::take_manifest_paths(),
  )
}

/// W12-A1a incremental pull wire-bloat regression (red-first): do pull 1 resident incremental
/// commit touching 1 file in a 200-file manifest (`> 11 KiB` fulltext, `~100 B` stored delta on
/// `base = 0`), with `common = [cs0]` so the base manifest is held common on the client (`sent`
/// is empty on the first manifest). Expect: both `V02` and `V03` emit `AtHandDelta == 1`,
/// `AtHandWhole == 0`, `manifest_deltas_sent() == 1`, `rev.base == n_mf0`, wire delta size
/// `== delta_len` (`< mf1.len() / 10`), and applying `rev.data` to `mf0` reproduces `mf1` and its
/// exact SHA-1 node.
#[test]
fn resident_tip_incremental_pull_emits_stored_delta_against_common_base() {
  let mut store = slates_vcs::ContentStore::new(16 * 1024 * 1024, 64 * 1024).unwrap();
  let mut index = crate::index::HgIndex::new();
  let mf0 = large_manifest_text(200, 0, 0x11);
  let mf1 = large_manifest_text(200, 100, 0x22);
  let (delta_0_to_1, delta_len) = manifest_line_delta(&mf0, &mf1);
  assert!(
    delta_len.saturating_mul(10) < u64::try_from(mf1.len()).unwrap(),
    "fixture delta ({delta_len} B) must be << full manifest ({} B)",
    mf1.len()
  );
  let (cs0, n_mf0) = append_resident_commit(
    &mut store,
    &mut index,
    0,
    (NULL_NODE, NULL_NODE),
    (&mf0, &mf0, (u32::MAX, 0, 0)),
  );
  let (cs1, n_mf1) = append_resident_commit(
    &mut store,
    &mut index,
    1,
    (cs0, n_mf0),
    (&mf1, &delta_0_to_1, (0, delta_len, delta_len)),
  );
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = crate::serve::indexed::Indexed::new(
    &index,
    &store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();

  for version in [Version::V02, Version::V03] {
    let (wire, deltas_sent, paths) = drive_indexed_pull(&view, &[cs1], &[cs0], version);
    assert_eq!(
      (paths.at_hand_delta, paths.at_hand_whole, deltas_sent),
      (1, 0, 1),
      "[{version:?}] resident incremental pull must emit stored delta, got {paths:?}"
    );
    let decoded = Changegroup::decode(&wire, version, &mut room()).unwrap();
    let manifests = decoded.group(&decoded.manifests);
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].node, n_mf1);
    assert_eq!(manifests[0].base, n_mf0);
    assert_eq!(manifests[0].data.len(), delta_0_to_1.len());
    let rebuilt = delta::apply(&mf0, manifests[0].data, &mut room()).unwrap();
    assert_eq!(rebuilt, mf1);
    assert_eq!(node::compute(&n_mf0, &NULL_NODE, &rebuilt).unwrap(), n_mf1);
  }
}

/// Builds a 5-commit branching resident history: `cs0` (pos 0, whole), unpulled sibling `cs1`
/// (pos 1, whole), `cs2` off `cs0` (pos 2, delta on sibling `base = 1`), `cs3` off `cs2` (pos 3,
/// delta on consecutive `base = 2`), and `cs4` off `cs3` (pos 4, delta on non-consecutive `base = 2`).
struct BranchingResidentFixture {
  store: slates_vcs::ContentStore,
  index: crate::index::HgIndex,
  cs: [Node; 5],
  mf_nodes: [Node; 5],
  mf_texts: [Vec<u8>; 5],
}

fn branching_resident_fixture() -> BranchingResidentFixture {
  let mut store = slates_vcs::ContentStore::new(16 * 1024 * 1024, 64 * 1024).unwrap();
  let mut index = crate::index::HgIndex::new();
  let mf0 = large_manifest_text(40, 0, 0x11);
  let mf1 = large_manifest_text(40, 1, 0x22);
  let mf2 = large_manifest_text(40, 2, 0x33);
  let mf3 = large_manifest_text(40, 3, 0x44);
  let mf4 = large_manifest_text(40, 4, 0x55);
  let (d12, d12_len) = manifest_line_delta(&mf1, &mf2);
  let (d23, d23_len) = manifest_line_delta(&mf2, &mf3);
  let (d24, d24_len) = manifest_line_delta(&mf2, &mf4);
  let (cs0, n0) = append_resident_commit(
    &mut store,
    &mut index,
    0,
    (NULL_NODE, NULL_NODE),
    (&mf0, &mf0, (u32::MAX, 0, 0)),
  );
  let (cs1, n1) = append_resident_commit(
    &mut store,
    &mut index,
    1,
    (cs0, n0),
    (&mf1, &mf1, (u32::MAX, 0, 0)),
  );
  let (cs2, n2) = append_resident_commit(
    &mut store,
    &mut index,
    2,
    (cs0, n0),
    (&mf2, &d12, (1, d12_len, d12_len)),
  );
  let (cs3, n3) = append_resident_commit(
    &mut store,
    &mut index,
    3,
    (cs2, n2),
    (&mf3, &d23, (2, d23_len, d12_len.saturating_add(d23_len))),
  );
  let (cs4, n4) = append_resident_commit(
    &mut store,
    &mut index,
    4,
    (cs3, n3),
    (&mf4, &d24, (2, d24_len, d12_len.saturating_add(d24_len))),
  );
  BranchingResidentFixture {
    store,
    index,
    cs: [cs0, cs1, cs2, cs3, cs4],
    mf_nodes: [n0, n1, n2, n3, n4],
    mf_texts: [mf0, mf1, mf2, mf3, mf4],
  }
}

/// W12-A1a resident delta soundness (absent base + non-consecutive earlier-sent base): do pull
/// `heads = [cs4]` with `common = [cs0]` (sibling `cs1` neither common nor pulled) AND partial
/// clone `heads = [cs2]` with `common = []`. Expect: `mf2` (resting on absent sibling `1`) falls
/// back cleanly to `NULL_NODE` full text in both cases (never emitting an invalid delta), while
/// `mf3` (consecutive base `2`) and `mf4` (non-consecutive earlier-sent base `2`) emit
/// `AtHandDelta` against `n_mf2`, and oracle replay starting from only held manifests reconstructs
/// every manifest byte-for-byte.
#[test]
fn resident_pull_handles_absent_base_fallback_and_non_consecutive_sent_base() {
  let fx = branching_resident_fixture();
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = crate::serve::indexed::Indexed::new(
    &fx.index,
    &fx.store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();

  let (wire, deltas_sent, paths) =
    drive_indexed_pull(&view, &[fx.cs[4]], &[fx.cs[0]], Version::V03);
  assert_eq!(
    (paths.at_hand_whole, paths.at_hand_delta, deltas_sent),
    (1, 2, 2),
    "mf2 absent base -> whole, mf3 consecutive + mf4 non-consecutive -> AtHandDelta: {paths:?}"
  );
  let decoded = Changegroup::decode(&wire, Version::V03, &mut room()).unwrap();
  let mf_group = decoded.group(&decoded.manifests);
  assert_eq!(
    (mf_group[0].base, mf_group[1].base, mf_group[2].base),
    (NULL_NODE, fx.mf_nodes[2], fx.mf_nodes[2])
  );
  let held = HashMap::from([(fx.mf_nodes[0], fx.mf_texts[0].clone())]);
  let texts = apply_group_oracle(&decoded, &decoded.manifests, &held, true);
  for idx in [2_usize, 3, 4] {
    assert_eq!(texts.get(&fx.mf_nodes[idx]), Some(&fx.mf_texts[idx]));
  }

  let (clone_wire, clone_deltas, clone_paths) =
    drive_indexed_pull(&view, &[fx.cs[2]], &[], Version::V03);
  assert_eq!(
    (
      clone_paths.at_hand_whole,
      clone_paths.at_hand_delta,
      clone_deltas
    ),
    (2, 0, 0),
    "partial clone from null must not delta against unpulled sibling 1: {clone_paths:?}"
  );
  let clone_decoded = Changegroup::decode(&clone_wire, Version::V03, &mut room()).unwrap();
  let clone_mfs = clone_decoded.group(&clone_decoded.manifests);
  assert_eq!(
    (clone_mfs[0].base, clone_mfs[1].base),
    (NULL_NODE, NULL_NODE)
  );
  let clone_texts = apply_group_oracle(
    &clone_decoded,
    &clone_decoded.manifests,
    &HashMap::new(),
    true,
  );
  assert_eq!(clone_texts.get(&fx.mf_nodes[0]), Some(&fx.mf_texts[0]));
  assert_eq!(clone_texts.get(&fx.mf_nodes[2]), Some(&fx.mf_texts[2]));
}

/// W12-A1a hidden/filtered and mismatched-linkrev base soundness: do pull a resident manifest
/// whose stored delta rests on (A) a secret/unserved manifest whose `manifest_linked.link` is
/// `None`, and (B) an unreferenced manifest whose `linkrev` points to common `cs0` even though
/// `cs0.manifest != bogus_manifest`. Expect: both cases refuse the unsafe delta base (`AtHandDelta
/// == 0`, `AtHandWhole == 1`, `base == NULL_NODE`) and reconstruct exact manifest texts from `&[]`.
#[test]
fn resident_pull_refuses_hidden_or_forged_linkrev_delta_base() {
  // Subcase A: secret/unserved base (`manifest_linked(1).link == None`).
  let fx = branching_resident_fixture();
  let secret_roots = [crate::phases::PhaseHead {
    phase: crate::phases::Phase::Secret,
    node: fx.cs[1],
  }];
  let secret_state = crate::serve::indexed::State {
    roots: &secret_roots,
    bookmarks: &[],
    publishing: false,
    markers: &[],
  };
  let secret_view = crate::serve::indexed::Indexed::new(
    &fx.index,
    &fx.store,
    secret_state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();
  assert!(
    secret_view.manifest_linked(1).unwrap().link.is_none(),
    "non-vacuity: secret commit 1's manifest link must be None"
  );
  let (wire_a, deltas_a, paths_a) =
    drive_indexed_pull(&secret_view, &[fx.cs[2]], &[fx.cs[0]], Version::V03);
  assert_eq!(
    (paths_a.at_hand_whole, paths_a.at_hand_delta, deltas_a),
    (1, 0, 0),
    "hidden/unserved base link must not be assumed common: {paths_a:?}"
  );
  let decoded_a = Changegroup::decode(&wire_a, Version::V03, &mut room()).unwrap();
  let mfs_a = decoded_a.group(&decoded_a.manifests);
  assert_eq!(mfs_a[0].base, NULL_NODE);
  assert_eq!(
    delta::apply(&[], mfs_a[0].data, &mut room()).unwrap(),
    fx.mf_texts[2]
  );

  // Subcase B: orphan manifest with forged `link = cs0` where `cs0.manifest != n_bogus`.
  let mut store = slates_vcs::ContentStore::new(16 * 1024 * 1024, 64 * 1024).unwrap();
  let mut index = crate::index::HgIndex::new();
  let mf0 = large_manifest_text(40, 0, 0x11);
  let mf_bogus = large_manifest_text(40, 1, 0x77);
  let mf1 = large_manifest_text(40, 2, 0x88);
  let (cs0, n_mf0) = append_resident_commit(
    &mut store,
    &mut index,
    0,
    (NULL_NODE, NULL_NODE),
    (&mf0, &mf0, (u32::MAX, 0, 0)),
  );
  let n_bogus = node::compute(&n_mf0, &NULL_NODE, &mf_bogus).unwrap();
  let bogus_id = store.put_object(&mf_bogus).unwrap();
  index
    .append_stored(
      &mut store,
      crate::index::Log::Manifest,
      &[(
        crate::index::NewRevision {
          node: n_bogus,
          p1: n_mf0,
          p2: NULL_NODE,
          link: cs0,
          flags: 0,
          len: u64::try_from(mf_bogus.len()).unwrap(),
          bytes: bogus_id,
          block: None,
        },
        (u32::MAX, 0, 0),
      )],
    )
    .unwrap();
  let (d_bogus_1, d_len) = manifest_line_delta(&mf_bogus, &mf1);
  let (cs1, _n_mf1) = append_resident_commit(
    &mut store,
    &mut index,
    1,
    (cs0, n_mf0),
    (&mf1, &d_bogus_1, (1, d_len, d_len)),
  );
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view_b = crate::serve::indexed::Indexed::new(
    &index,
    &store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();
  let (wire_b, deltas_b, paths_b) = drive_indexed_pull(&view_b, &[cs1], &[cs0], Version::V03);
  assert_eq!(
    (paths_b.at_hand_whole, paths_b.at_hand_delta, deltas_b),
    (1, 0, 0),
    "forged linkrev mismatch must fall back to whole: {paths_b:?}"
  );
  let decoded_b = Changegroup::decode(&wire_b, Version::V03, &mut room()).unwrap();
  let mfs_b = decoded_b.group(&decoded_b.manifests);
  assert_eq!(mfs_b[0].base, NULL_NODE);
  assert_eq!(delta::apply(&[], mfs_b[0].data, &mut room()).unwrap(), mf1);
}

/// Verifies `Named::manifest_resident_delta` discards a multi-window stored delta (`> 4 KiB`)
/// resting on an absent sibling base and refunds its copy charge before `store.manifest`.
fn assert_named_absent_sibling_delta_refunds_copy_charge() {
  let mut store = slates_vcs::ContentStore::new(16 * 1024 * 1024, 4_096).unwrap();
  let mut index = crate::index::HgIndex::new();
  let mf0 = large_manifest_text(2, 0, 0x11);
  let mf1 = large_manifest_text(2, 1, 0x22);
  let mf2 = large_manifest_text(120, 50, 0x33);
  let (d12, d12_len) = manifest_line_delta(&mf1, &mf2);
  assert!(d12_len > 4_096, "delta must span >1 4 KiB window");
  let (cs0, n_mf0) = append_resident_commit(
    &mut store,
    &mut index,
    0,
    (NULL_NODE, NULL_NODE),
    (&mf0, &mf0, (u32::MAX, 0, 0)),
  );
  let (_cs1, _n_mf1) = append_resident_commit(
    &mut store,
    &mut index,
    1,
    (cs0, n_mf0),
    (&mf1, &mf1, (u32::MAX, 0, 0)),
  );
  let (cs2, n_mf2) = append_resident_commit(
    &mut store,
    &mut index,
    2,
    (cs0, n_mf0),
    (&mf2, &d12, (1, d12_len, d12_len)),
  );
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = crate::serve::indexed::Indexed::new(
    &index,
    &store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();
  let (rows, chunks, texts) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
  let sync = SyncIndexed {
    inner: &view,
    rows: &rows,
    chunks: &chunks,
    texts: &texts,
    hide_manifest: None,
  };
  let outgoing = pull::outgoing(&sync, &hex(&cs2), &hex(&cs0), &mut room()).unwrap();
  let mut walk = super::Walk::begin(&sync, &outgoing, Version::V03, &mut room()).unwrap();
  let mut out = Vec::new();
  for _ in 0..2 {
    let _ = walk.step(&sync, &mut room(), &mut out).unwrap();
  }
  let mf2_len = u64::try_from(mf2.len()).unwrap();
  let exact_whole = mf2_len
    .saturating_mul(2)
    .saturating_add(u64::try_from(delta::HUNK_HEADER_LEN).unwrap());
  let mut tight = Admission::new(exact_whole);
  assert!(walk.step(&sync, &mut tight, &mut out).unwrap());
  assert_eq!(tight.left(), 0);
  while walk.step(&sync, &mut room(), &mut out).unwrap() {}
  let decoded = Changegroup::decode(&out, Version::V03, &mut room()).unwrap();
  let mfs = decoded.group(&decoded.manifests);
  assert_eq!((mfs.len(), mfs[0].node, mfs[0].base), (1, n_mf2, NULL_NODE));
  assert_eq!(delta::apply(&[], mfs[0].data, &mut room()).unwrap(), mf2);
}

/// Verifies `Named::manifest_resident_delta` refunds its multi-window delta copy charge on
/// `PastAdmission` during `put_delta_version` and emits `AtHandDelta` on the subsequent turn.
fn assert_named_common_delta_past_admission_refunds_and_resumes() {
  let pair = multi_window_pair_fixture();
  let state = crate::serve::indexed::State {
    roots: &[],
    bookmarks: &[],
    publishing: true,
    markers: &[],
  };
  let view = crate::serve::indexed::Indexed::new(
    &pair.index,
    &pair.store,
    state,
    (
      crate::render::StepCopy::unlearned(u64::MAX, 128),
      &mut room(),
    ),
  )
  .unwrap();
  let (rows, chunks, texts) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
  let sync = SyncIndexed {
    inner: &view,
    rows: &rows,
    chunks: &chunks,
    texts: &texts,
    hide_manifest: None,
  };
  let pull_b = pull::outgoing(&sync, &[], &hex(&pair.cs0), &mut room()).unwrap();
  let mut walk_b = super::Walk::begin(&sync, &pull_b, Version::V03, &mut room()).unwrap();
  let mut out_b = Vec::new();
  for _ in 0..2 {
    let _ = walk_b.step(&sync, &mut room(), &mut out_b).unwrap();
  }
  assert_past_admission_preserves_room(
    &mut walk_b,
    &sync,
    pair.delta_len.saturating_add(10),
    &mut out_b,
    "Named::manifest_resident_delta",
  );
  let _ = super::take_manifest_paths();
  while walk_b.step(&sync, &mut room(), &mut out_b).unwrap() {}
  let paths_b = super::take_manifest_paths();
  assert_eq!(
    (
      paths_b.at_hand_delta,
      paths_b.at_hand_whole,
      walk_b.manifest_deltas_sent(),
    ),
    (1, 0, 1)
  );
}

/// W12-A1a transactional admission rollback in `Named::manifest_resident_delta`: do (A) pull a
/// manifest with a multi-window stored delta (`> 4 KiB`) resting on an absent sibling base under
/// exact fulltext rebuild+emit budget, and (B) pull a multi-window stored delta resting on a
/// common base under `budget = delta_len + 10` (enough to copy the delta, too small for
/// `put_delta_version`). Expect: (A) discarded delta copy charge is refunded before `store.manifest`
/// so `tight.left() == 0`; (B) `PastAdmission` leaks 0 bytes (`tight.left() == budget`) and a
/// subsequent generous turn emits `AtHandDelta` cleanly.
#[test]
fn named_resident_manifest_delta_refunds_on_discard_and_past_admission() {
  assert_named_absent_sibling_delta_refunds_copy_charge();
  assert_named_common_delta_past_admission_refunds_and_resumes();
}
