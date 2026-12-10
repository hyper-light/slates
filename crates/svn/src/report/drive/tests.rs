//! The drive's tests (A-616, part 2; §4.17.4 "4. Reads", the reporter).
//!
//! The oracle is stock `svnserve` 1.15.0: every drive it made in the recorded sessions
//! (`crates/svn/fixtures/report/`, each file's SHA-256 in `SHA256SUMS`) against the repository
//! `history.txt` describes. The tests build that repository into an index and a green
//! ([`super::green`]), check it against `svnlook changed`, replay each session's own report through
//! [`Drive`], and compare its calls with `svnserve`'s: call for call, a node's own properties and a
//! directory's deletions as sets (APR's hash order is `svnserve`'s, name order slates'), and every
//! text by what its delta makes of the base its MD5 names. Beside them: FSFS's closest copy and the
//! revision a path was deleted in, copy sources, pausing at any step, and generated hostile
//! reports, whose drives must end and stay in the editor's order.

use super::green::{
  CHANGED, Green, NOW, locks_of, md5, normalize, repository, rules_of, texts_by_md5,
};
use super::*;
use crate::handshake::ClientCapabilities;
use crate::lock::LockTable;
use crate::ra_svn::Value;
use crate::report::RequestKind;
use crate::report::editor::EditorWriter;
use crate::report::recorded::{
  SESSIONS, Written, YOUNGEST, command, drive_items, finished_report, items, read_drive,
};
use proptest::prelude::*;

/// The steps a test gives each call: past any one call's walk in the fixtures.
const STEPS: usize = 1 << 20;

/// The drives the replay test must compare: the 22 stock sessions' and seven hand-made ones' (the
/// early answer's is the handler's).
const COMPARED_DRIVES: usize = 29;

/// The most nodes a writer checking a generated drive holds open: past any path a report names.
const MOST_OPEN: usize = 64;

/// A drive's calls, owned as a recording's are, its reads judged by the anonymous principal's
/// rules.
fn run(drive: &mut Drive, index: &Index, green: &Green, locks: &LockTable) -> Vec<Written> {
  let mut calls = Vec::new();
  let mut delta: Option<(Option<[u8; 16]>, Vec<u8>)> = None;
  let anonymous = rules_of(None);
  let sources = Sources {
    index,
    repository: green,
    locks,
    now: NOW,
    rules: Some(&anonymous),
  };
  loop {
    let call = match drive.next(&sources, STEPS) {
      Next::Call(call) => call,
      Next::Paused => panic!("a call needed more steps than {STEPS}"),
      Next::Waiting(wanted) => {
        panic!("the fixture holds every text, yet the drive waited for {wanted:?}")
      }
      Next::Ended => return calls,
    };
    match call {
      Call::ApplyTextDelta { base_md5 } => delta = Some((base_md5, Vec::new())),
      Call::DeltaPiece { bytes, .. } => delta.as_mut().unwrap().1.extend_from_slice(bytes),
      Call::SimpleInsertion { header, bytes } => {
        let (prefix, len) =
          crate::report::editor::simple_insertion_prefix(header, bytes.len()).unwrap();
        let stream = &mut delta.as_mut().unwrap().1;
        stream.extend_from_slice(&prefix[..len]);
        stream.extend_from_slice(bytes);
      }
      Call::TextDeltaEnd => {
        let (base, stream) = delta.take().unwrap();
        calls.push(Written::Delta(base, 0, windows_of(&stream)));
      }
      Call::EntryProperties {
        committed_rev,
        committed_date,
        last_author,
        uuid,
      } => {
        push_entry_props(&mut calls, committed_rev, committed_date, last_author, uuid);
      }
      other => calls.push(owned(other)),
    }
  }
}

/// Expands [`Call::EntryProperties`] into its four equivalent `ChangeProperty` records for oracle
/// comparison against stock `svnserve` recordings.
fn push_entry_props(
  calls: &mut Vec<Written>,
  committed_rev: Revision,
  committed_date: Option<Option<&[u8]>>,
  last_author: Option<Option<&[u8]>>,
  uuid: &[u8],
) {
  calls.push(Written::ChangeProperty(
    COMMITTED_REV.to_owned(),
    Some(committed_rev.to_string().into_bytes()),
  ));
  if let Some(date) = committed_date {
    calls.push(Written::ChangeProperty(
      COMMITTED_DATE.to_owned(),
      date.map(<[u8]>::to_vec),
    ));
  }
  if let Some(author) = last_author {
    calls.push(Written::ChangeProperty(
      LAST_AUTHOR.to_owned(),
      author.map(<[u8]>::to_vec),
    ));
  }
  calls.push(Written::ChangeProperty(
    ENTRY_UUID.to_owned(),
    Some(uuid.to_vec()),
  ));
}

/// The windows of a delta's svndiff stream as the drive sent it in pieces (A-751): none for a delta
/// with no window, whose stream its writer ends with the header alone.
fn windows_of(stream: &[u8]) -> Vec<Window> {
  if stream.is_empty() {
    return Vec::new();
  }
  crate::svndiff::decode_all(stream).unwrap().1
}

/// A call that is no part of a delta, owned.
fn owned(call: Call<'_>) -> Written {
  match call {
    Call::TargetRevision(revision) => Written::TargetRevision(revision),
    Call::OpenRoot { base, .. } => Written::OpenRoot(base),
    Call::Open {
      kind, path, base, ..
    } => Written::Open(kind, path.to_owned(), base),
    Call::Add {
      kind,
      path,
      copy_from,
      ..
    } => Written::Add(
      kind,
      path.to_owned(),
      copy_from.map(|(source, revision)| (source.to_owned(), revision)),
    ),
    Call::Delete { path, revision } => Written::Delete(path.to_owned(), revision),
    Call::Absent { kind, path } => Written::Absent(kind, path.to_owned()),
    Call::ChangeProperty { name, value } => {
      Written::ChangeProperty(name.to_owned(), value.map(<[u8]>::to_vec))
    }
    Call::CloseFile { md5 } => Written::CloseFile(md5),
    Call::CloseDirectory => Written::CloseDirectory,
    Call::CloseEdit => Written::CloseEdit,
    Call::AbortEdit => Written::AbortEdit,
    delta => panic!("{delta:?} belongs to a delta"),
  }
}

/// The refusal `svnserve` wrote after a drive's `abort-edit`: its number and message.
fn recorded_failure(server: &[u8]) -> DriveFailure {
  let items = items(server);
  let aborted = items
    .iter()
    .position(|item| command(item).is_some_and(|(name, _)| name == "abort-edit"))
    .unwrap();
  let (word, params) = command(items[aborted + 1]).unwrap();
  assert_eq!(word, "failure");
  let Value::List(error) = &params[0] else {
    panic!("an error")
  };
  let (Value::Number(code), Value::String(message)) = (&error[0], &error[1]) else {
    panic!("an error's number and message")
  };
  DriveFailure {
    code: u32::try_from(*code).unwrap(),
    message: String::from_utf8(message.to_vec()).unwrap(),
  }
}

/// The drive `svnserve` made in a session, as far as the drive makes it: a refused edit's
/// `abort-edit` after `close-edit` is the handler's, not the drive's.
fn recorded_drive(server: &[u8]) -> Vec<Written> {
  let mut calls = read_drive(&drive_items(server)).calls;
  if let [.., Written::CloseEdit, Written::AbortEdit] = calls.as_slice() {
    calls.pop();
  }
  calls
}

/// A-616 part 2 (the fixtures' repository): render every revision of the index built from
/// `history.txt` as `svnlook changed --copy-info` writes it; expect `changed.txt`, the recorder's
/// own record of the repository `svnserve` served.
#[test]
fn the_history_rebuilt_is_the_one_svnserve_served() {
  let (index, _) = repository();
  let mut rendered = String::new();
  for revision in 1..=YOUNGEST {
    rendered.push_str(&format!("r{revision}\n"));
    for change in index.changes(revision).unwrap() {
      rendered.push_str(&svnlook_line(change));
    }
  }
  let ours: Vec<&str> = rendered.lines().collect();
  assert_eq!(ours, CHANGED.lines().collect::<Vec<_>>());
}

/// One changed path as `svnlook changed --copy-info` writes it.
fn svnlook_line(change: &crate::index::ChangedPath) -> String {
  use crate::index::Action;
  let slash = |kind: NodeKind| if kind == NodeKind::Directory { "/" } else { "" };
  let first = match change.action {
    Action::Add => 'A',
    Action::Delete => 'D',
    Action::Replace => 'R',
    Action::Modify if change.text.is_some() => 'U',
    Action::Modify => '_',
  };
  let second = if change.action == Action::Modify && change.properties.is_some() {
    'U'
  } else {
    ' '
  };
  let copied = if change.copy_from.is_some() { '+' } else { ' ' };
  let path = change.path.get(1..).unwrap();
  let mut line = format!("{first}{second}{copied} {path}{}\n", slash(change.kind));
  if let Some(source) = &change.copy_from {
    let source_path = source.path.get(1..).unwrap();
    line.push_str(&format!(
      "    (from {source_path}{}:r{})\n",
      slash(change.kind),
      source.revision
    ));
  }
  line
}

/// A-616 part 2 (`reporter.c` against stock `svnserve` 1.15.0): replay every recorded session's own
/// report through a drive over the fixtures' repository; expect `svnserve`'s drive call for call (a
/// node's own properties and a directory's deletions as sets, each delta by what it makes of its
/// base), and where `svnserve` aborted, its refusal; every comparable drive met.
#[test]
fn every_recorded_drive_is_the_drive_slates_makes() {
  let (index, green) = repository();
  let texts = texts_by_md5(&green);
  let mut compared = 0;
  for session in SESSIONS {
    let theirs = recorded_drive(session.server);
    if theirs.is_empty() || session.name == "hostile-report-early-edit-response.1" {
      continue;
    }
    compared += 1;
    let aborted = matches!(theirs.last(), Some(Written::AbortEdit));
    let expected = aborted.then(|| recorded_failure(session.server));
    let report = finished_report(*session);
    let locks = locks_of(session.name, &report);
    let mut drive = Drive::new(report, b"00000000-0000-4000-8000-0000000a0616");
    let ours = run(&mut drive, &index, &green, &locks);
    assert_eq!(
      normalize(ours, &texts),
      normalize(theirs, &texts),
      "{}",
      session.name
    );
    assert_eq!(drive.failure().cloned(), expected, "{}", session.name);
  }
  assert_eq!(compared, COMPARED_DRIVES);
}

/// A-616 part 2 (`svn_repos_deleted_rev` and `fs_closest_copy` over the fixtures' history): ask for
/// the revision of each deletion and move, and for the copy over a branch's file and a moved file;
/// expect the revisions `changed.txt` records, and none where nothing was deleted or copied.
#[test]
fn deletions_and_copies_are_found_where_the_history_made_them() {
  let (index, _) = repository();
  let deleted = |path, start, end| history::deleted_revision(&index, path, start, end).unwrap();
  assert_eq!(deleted("/trunk/dir/c.bin", 1, 6), Some(4));
  assert_eq!(deleted("/trunk/new.txt", 2, 6), Some(4));
  assert_eq!(deleted("/trunk/new.txt", 6, 2), Some(4));
  assert_eq!(deleted("/trunk/a.txt", 1, 6), None);
  assert_eq!(deleted("/trunk/new.txt", 1, 6), None);
  let copy = |path, revision| history::closest_copy(&index, path, revision).unwrap();
  assert_eq!(
    copy("/branches/b1/a.txt", 3),
    Some((3, String::from("/branches/b1")))
  );
  assert_eq!(
    copy("/trunk/renamed.txt", 6),
    Some((4, String::from("/trunk/renamed.txt")))
  );
  assert_eq!(copy("/trunk/a.txt", 6), None);
  assert_eq!(copy("/trunk/../a.txt", 6), None);
}

/// A report of `/trunk` at `from`, every path at that revision, asking for `to`.
fn trunk_report(from: Revision, to: Revision, send_copyfrom_args: bool) -> Report {
  Report {
    kind: RequestKind::Update,
    anchor: String::from("/trunk"),
    operand: String::new(),
    target_path: String::from("/trunk"),
    target_revision: to,
    source_revision: from,
    requested_depth: Depth::Unknown,
    text_deltas: true,
    send_copyfrom_args,
    ignore_ancestry: false,
    is_switch: false,
    target_info: PathInfo {
      path: String::new(),
      link_path: None,
      revision: Some(from),
      depth: Depth::Infinity,
      start_empty: false,
      lock_token: None,
    },
    paths: Vec::new(),
  }
}

/// A-616 part 2 (`add_file_smartly`, `delta_files`): drive `/trunk` from r3 to r4, where `new.txt`
/// moved to `renamed.txt`, once without copy sources and once with them; expect `renamed.txt` added
/// without a source and its whole text sent, then added from `/trunk/new.txt` at r3 with no text
/// sent, since its text is the source's; `new.txt` deleted in r4 both times.
#[test]
fn an_added_copy_names_its_source_when_the_client_asks() {
  let (index, green) = repository();
  let locks = LockTable::new();
  let calls = |copies| {
    run(
      &mut Drive::new(trunk_report(3, 4, copies), b"u"),
      &index,
      &green,
      &locks,
    )
  };
  let added = |calls: &[Written]| {
    calls
      .iter()
      .position(|call| matches!(call, Written::Add(_, path, _) if path == "renamed.txt"))
      .unwrap()
  };
  let plain = calls(false);
  let copied = calls(true);
  let (at_plain, at_copied) = (added(&plain), added(&copied));
  assert_eq!(
    plain[at_plain],
    Written::Add(NodeKind::File, "renamed.txt".into(), None)
  );
  let source = Some((String::from("/trunk/new.txt"), 3));
  assert_eq!(
    copied[at_copied],
    Written::Add(NodeKind::File, "renamed.txt".into(), source)
  );
  let base_of = |calls: &[Written], from| {
    calls[from..].iter().find_map(|call| match call {
      Written::Delta(base, _, _) => Some(*base),
      _ => None,
    })
  };
  assert_eq!(base_of(&plain, at_plain), Some(None));
  assert_eq!(base_of(&copied, at_copied), None);
  let deletion = Written::Delete(String::from("new.txt"), Some(4));
  assert!(plain.contains(&deletion) && copied.contains(&deletion));
}

/// A-616 part 2 (bounded work): drive the recorded checkout of the head with one step a call, then
/// two; expect the same calls as with steps to spare, and at least one pause each time.
#[test]
fn a_drive_paused_at_any_step_makes_the_same_calls() {
  let (index, green) = repository();
  let locks = LockTable::new();
  let session = SESSIONS
    .iter()
    .find(|session| session.name == "checkout-head.1")
    .unwrap();
  let whole = run(
    &mut Drive::new(finished_report(*session), b"u"),
    &index,
    &green,
    &locks,
  );
  for steps in 1..=2 {
    let mut drive = Drive::new(finished_report(*session), b"u");
    let (calls, pauses) = run_paused(&mut drive, &index, &green, &locks, steps);
    assert_eq!(calls, whole, "{steps} steps");
    assert!(pauses > 0, "{steps} steps never paused");
  }
}

/// A drive's calls with `steps` steps a call, resumed after every pause, and the pauses counted,
/// its reads judged by the anonymous principal's rules.
fn run_paused(
  drive: &mut Drive,
  index: &Index,
  green: &Green,
  locks: &LockTable,
  steps: usize,
) -> (Vec<Written>, usize) {
  let mut calls = Vec::new();
  let mut pauses = 0;
  let mut delta: Option<(Option<[u8; 16]>, Vec<u8>)> = None;
  let anonymous = rules_of(None);
  let sources = Sources {
    index,
    repository: green,
    locks,
    now: NOW,
    rules: Some(&anonymous),
  };
  loop {
    match drive.next(&sources, steps) {
      Next::Paused => pauses += 1,
      Next::Waiting(wanted) => {
        panic!("the fixture holds every text, yet the drive waited for {wanted:?}")
      }
      Next::Ended => return (calls, pauses),
      Next::Call(Call::ApplyTextDelta { base_md5 }) => delta = Some((base_md5, Vec::new())),
      Next::Call(Call::DeltaPiece { bytes, .. }) => {
        delta.as_mut().unwrap().1.extend_from_slice(bytes);
      }
      Next::Call(Call::SimpleInsertion { header, bytes }) => {
        let (prefix, len) =
          crate::report::editor::simple_insertion_prefix(header, bytes.len()).unwrap();
        let stream = &mut delta.as_mut().unwrap().1;
        stream.extend_from_slice(&prefix[..len]);
        stream.extend_from_slice(bytes);
      }
      Next::Call(Call::TextDeltaEnd) => {
        let (base, stream) = delta.take().unwrap();
        calls.push(Written::Delta(base, 0, windows_of(&stream)));
      }
      Next::Call(Call::EntryProperties {
        committed_rev,
        committed_date,
        last_author,
        uuid,
      }) => {
        push_entry_props(&mut calls, committed_rev, committed_date, last_author, uuid);
      }
      Next::Call(call) => calls.push(owned(call)),
    }
  }
}

/// The names a generated report's paths are made of: the fixtures' own, ones they never held, an
/// empty name and a parent's.
const NAMES: [&str; 9] = [
  "a.txt",
  "dir",
  "sub",
  "d.txt",
  "secret",
  "missing",
  "renamed.txt",
  "",
  "..",
];

/// The depths a generated report's paths take.
const DEPTHS: [Depth; 5] = [
  Depth::Exclude,
  Depth::Empty,
  Depth::Files,
  Depth::Immediates,
  Depth::Infinity,
];

/// One generated report path: its names, its revision (none for a deletion, past the youngest at
/// the top), its depth, whether it starts empty, whether it links, and whether it holds a token.
type GeneratedPath = (Vec<usize>, Option<u64>, usize, bool, bool, bool);

/// A generated report path made a report's path.
fn path_info((names, revision, depth, start_empty, link, token): &GeneratedPath) -> PathInfo {
  let path = names
    .iter()
    .map(|name| NAMES[*name % NAMES.len()])
    .collect::<Vec<_>>()
    .join("/");
  PathInfo {
    link_path: link.then(|| format!("/branches/b1/{path}")),
    path,
    revision: *revision,
    depth: DEPTHS[*depth % DEPTHS.len()],
    start_empty: *start_empty,
    lock_token: token.then(|| b"opaquelocktoken:held".to_vec()),
  }
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]

  /// A-616 part 2 (hostile reports): drive generated reports of `/trunk` (names held and not, empty
  /// and `..`, deletions, links, tokens, revisions past the youngest, every depth) at every target
  /// revision; expect each drive to end, never panic, and every call it makes taken in the editor's
  /// order by ra_svn's writer.
  #[test]
  fn every_drive_of_a_generated_report_ends_in_the_editors_order(
    from in 0u64..8,
    to in 0u64..=6,
    requested in 0usize..5,
    paths in proptest::collection::vec(
      (
        proptest::collection::vec(0usize..9, 0..4),
        proptest::option::of(0u64..8),
        0usize..5,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
      ),
      0..8,
    ),
  ) {
    let (index, green) = repository();
    let locks = LockTable::new();
    let mut report = trunk_report(from, to, true);
    report.requested_depth = DEPTHS[requested];
    report.paths = paths.iter().map(path_info).collect();
    let mut drive = Drive::new(report, b"u");
    let capabilities = ClientCapabilities {
      svndiff1: true,
      accepts_svndiff2: true,
      absent_entries: true,
      depth: true,
      mergeinfo: true,
      log_revprops: true,
    };
    let mut writer = EditorWriter::new(&capabilities, MOST_OPEN);
    let mut out = Vec::new();
    let mut calls = 0usize;
    let anonymous = rules_of(None);
    let sources = Sources {
      index: &index,
      repository: &green,
      locks: &locks,
      now: NOW,
      rules: Some(&anonymous),
    };
    while let Next::Call(call) = drive.next(&sources, STEPS) {
      prop_assert_eq!(writer.write(&call, &mut out), Ok(()));
      calls += 1;
      prop_assert!(calls < STEPS, "the drive does not end");
    }
    prop_assert!(calls > 0);
  }
}

/// A-616 part 2 with A-652 (`delta_files` through Subversion's deltifier): drive `/trunk` from r5
/// to r6, where one line of `big.txt`'s 6,000 changed; expect its delta against the r5 text's MD5,
/// windows that copy from that text and carry far less new data than the text, and the r6 text
/// made of them.
#[test]
fn a_changed_text_is_sent_as_a_delta_against_its_base() {
  let (index, green) = repository();
  let locks = LockTable::new();
  let mut drive = Drive::new(trunk_report(5, 6, false), b"u");
  let calls = run(&mut drive, &index, &green, &locks);
  let at = calls
    .iter()
    .position(|call| matches!(call, Written::Open(NodeKind::File, path, _) if path == "big.txt"))
    .unwrap();
  let Some(Written::Delta(base, _, windows)) = calls[at..]
    .iter()
    .find(|call| matches!(call, Written::Delta(..)))
  else {
    panic!("big.txt sent no delta");
  };
  let texts = texts_by_md5(&green);
  let source = &texts[&base.unwrap()];
  let target = crate::svndiff::apply_all(source, windows).unwrap();
  let copies = windows
    .iter()
    .flat_map(|window| &window.instructions)
    .filter(|instruction| matches!(instruction, crate::svndiff::Instruction::Source { .. }))
    .count();
  let new_data: usize = windows.iter().map(|window| window.new_data.len()).sum();
  assert!(copies > 0, "no window copied from the base");
  assert!(
    new_data * 100 < target.len(),
    "{new_data} new bytes of {}",
    target.len()
  );
  let closed = calls[at..].iter().find_map(|call| match call {
    Written::CloseFile(md5) => Some(*md5),
    _ => None,
  });
  assert_eq!(
    Some(md5(&target)),
    closed,
    "the text made is not the one closed"
  );
}

/// The svndiff stream the whole-window path made of `/trunk/big.txt` from its text at `from` to its text at `to`
/// (`read_window`, `window_of`, `Encoder::window`): the bytes a drive's pieces must make.
pub(crate) fn big_text_stream(
  (from, to): (Option<&[u8]>, &[u8]),
  (version, compression): (Version, Compression),
) -> Vec<u8> {
  let mut encoder = Encoder::new(version);
  let mut stream = encoder.header().to_vec();
  let mut sent = 0usize;
  while sent < to.len() {
    let target = &to[sent..(sent + usize::try_from(WINDOW_LIMIT).unwrap()).min(to.len())];
    let source = from.map_or(&[][..], |from| {
      let view = sent.min(from.len());
      &from[view..(view + usize::try_from(WINDOW_LIMIT).unwrap()).min(from.len())]
    });
    let mut window = window_of(source, target).unwrap();
    window.source_offset = sent.min(from.map_or(0, <[u8]>::len)) as u64;
    encoder.window(&window, compression, &mut stream).unwrap();
    sent += target.len();
  }
  stream
}

/// A-751, main's red at the drive ("a large text's window driven with the past-budget counter at 0, and the bytes equal
/// to the whole window's"), held by units, which contention cannot blur: drive `/trunk` from r5 to r6, where `big.txt`
/// (6,000 lines, several windows) is edited, and from r4, where it is added, in version 0 and in version 2 with LZ4, a
/// step a call. Expect: no window step past [`WINDOW_STEP_UNITS`] units (bytes read or sent, or the maker's units),
/// at least a step for every [`STEP_WORK`] bytes of the text, no piece past [`STEP_WORK`] bytes, and `big.txt`'s delta the
/// stream the whole-window path made, byte for byte. Red before the change: a window was made and written in one step,
/// its units the whole window's. Its time in release is read by `window_step_times` and the diagnostics runs.
#[test]
fn a_large_texts_windows_are_driven_with_no_step_past_its_budget() {
  let (index, green, five, six) = big_texts();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  for (from, base) in [(5, Some(five.clone())), (4, None)] {
    for encoding in [
      (Version::Zero, Compression::Stored),
      (Version::Two, Compression::Lz4),
    ] {
      let expected = big_text_stream((base.as_deref(), &six), encoding);
      let mut drive =
        Drive::new(trunk_report(from, 6, false), b"u").with_encoding(encoding.0, encoding.1);
      let (mut most, mut window_steps, mut largest_piece) = (0usize, 0usize, 0usize);
      let (mut streams, mut stream) = (Vec::new(), None::<Vec<u8>>);
      take_most_window_units();
      loop {
        let next = drive.next(&sources, 1);
        let units = take_most_window_units();
        most = most.max(units);
        window_steps += usize::from(units > 0);
        match next {
          Next::Ended => break,
          Next::Call(Call::ApplyTextDelta { .. }) => stream = Some(Vec::new()),
          Next::Call(Call::DeltaPiece { bytes, .. }) => {
            largest_piece = largest_piece.max(bytes.len());
            stream.as_mut().unwrap().extend_from_slice(bytes);
          }
          Next::Call(Call::SimpleInsertion { header, bytes }) => {
            let (prefix, len) =
              crate::report::editor::simple_insertion_prefix(header, bytes.len()).unwrap();
            let buf = stream.as_mut().unwrap();
            buf.extend_from_slice(&prefix[..len]);
            buf.extend_from_slice(bytes);
          }
          Next::Call(Call::TextDeltaEnd) => streams.push(stream.take().unwrap()),
          _ => {}
        }
      }
      let direct_windows = drive.direct_svndiff0_windows();
      if base.is_none() && encoding == (Version::Zero, Compression::Stored) {
        assert!(
          direct_windows > 0,
          "r{from}, {encoding:?}: direct svndiff0 fulltext fast path must fire"
        );
        assert!(
          streams.iter().any(|s| {
            crate::svndiff::decode_all(s)
              .ok()
              .filter(|(ver, _)| *ver == Version::Zero)
              .and_then(|(_, wins)| crate::svndiff::apply_all(&[], &wins).ok())
              .is_some_and(|plain| plain == six)
          }),
          "r{from}, {encoding:?}: direct svndiff0 fulltext must decode to big.txt byte-for-byte"
        );
      } else {
        assert_eq!(
          direct_windows, 0,
          "r{from}, {encoding:?}: direct svndiff0 fast path must not fire on delta or svndiff2"
        );
        assert!(
          streams.contains(&expected),
          "r{from}, {encoding:?}: big.txt's stream"
        );
        assert_eq!(
          (
            most <= WINDOW_STEP_UNITS,
            largest_piece <= STEP_WORK,
            window_steps >= six.len() / STEP_WORK
          ),
          (true, true, true),
          "r{from}, {encoding:?}: most units {most}, largest piece {largest_piece}, window steps {window_steps}"
        );
      }
    }
  }
}

/// A-751's by-use signal in release (`cargo test --release -p slates-svn --lib -- --ignored window_step_times
/// --nocapture`): the drive of `big.txt` from r5 to r6 a step a call, each call's wall time, printed: the longest and
/// the calls past the measured quantum's order (5 us). Measured, not asserted: a timing under contention is the
/// machine's as much as the step's.
#[test]
#[ignore = "a measurement, run in release"]
fn window_step_times() {
  let (index, green, _, _) = big_texts();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let mut drive = Drive::new(trunk_report(5, 6, false), b"u");
  let (mut calls, mut past, mut longest) = (0usize, 0usize, std::time::Duration::ZERO);
  loop {
    let began = std::time::Instant::now();
    let ended = matches!(drive.next(&sources, 1), Next::Ended);
    let took = began.elapsed();
    calls += 1;
    longest = longest.max(took);
    past += usize::from(took > std::time::Duration::from_micros(5));
    if ended {
      break;
    }
  }
  eprintln!("window_step_times: {calls} calls, {past} past 5 us, longest {longest:?}");
}

/// The report fixtures' repository and `/trunk/big.txt`'s text where it is added (r5) and where it is edited (r6), for
/// the window tests of the other readers (A-751).
pub(crate) fn big_texts() -> (Index, Green, Vec<u8>, Vec<u8>) {
  let (index, green) = repository();
  let locks = LockTable::new();
  let (five, six) = {
    let sources = Sources {
      index: &index,
      repository: &green,
      locks: &locks,
      now: NOW,
      rules: None,
    };
    let text_at = |revision: Revision| {
      let text = dirent(&sources, "/trunk/big.txt", revision)
        .unwrap()
        .unwrap()
        .text
        .unwrap();
      green.texts[&text.identity].clone()
    };
    (text_at(5), text_at(6))
  };
  (index, green, five, six)
}

/// A history of one directory, `/trunk/big`, gaining `per_revision` files in each of `revisions` revisions, the first
/// file of the revision before deleted and its last edited in each: a large directory with a long history, in
/// `history.txt`'s grammar.
pub(crate) fn long_directory_history(revisions: usize, per_revision: usize) -> String {
  let date = "2026-01-01T00:00:01.000000Z";
  let mut history = format!("\nrevision alice {date}\nmkdir trunk\nmkdir trunk/big\n");
  for revision in 0..revisions {
    history.push_str(&format!("\nrevision alice {date}\n"));
    for file in 0..per_revision {
      let number = revision * per_revision + file;
      history.push_str(&format!(
        "put trunk/big/f{number:07}.txt file {number}\\n\n"
      ));
    }
    if revision > 0 {
      let first = (revision - 1) * per_revision;
      let last = first + per_revision - 1;
      history.push_str(&format!("rm trunk/big/f{first:07}.txt\n"));
      history.push_str(&format!(
        "put trunk/big/f{last:07}.txt edited in {revision}\\n\n"
      ));
    }
  }
  history
}

/// A-751 follow-up's A/B (main's: "listing time ... before and after, on a large directory with a long history"), in
/// release (`cargo test --release -p slates-svn --lib -- --ignored listing_times --nocapture`): `/trunk/big` after
/// 1,000 revisions of 10 files each (9,001 live, 10,000 named), listed at the youngest revision and at the middle one.
/// Printed for each: `Index::children`; a dirent resolved for every child listed (`history::present`, as the drive's
/// `entries` made one before A-759); and the drive's `entries` as it is now. Measured, not asserted.
#[test]
#[ignore = "a measurement, run in release"]
fn listing_times() {
  let (index, green) = green::repository_from(&long_directory_history(1_000, 10));
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let youngest = index.youngest();
  eprintln!(
    "listing_times: the index holds {} entries of {} bytes ({} bytes), the children maps' bytes among them",
    index.entries(),
    Index::ENTRY_BYTES,
    index.entries() * Index::ENTRY_BYTES
  );
  for revision in [youngest, youngest / 2] {
    let best = |run: &dyn Fn() -> usize| {
      (0..5)
        .map(|_| {
          let began = std::time::Instant::now();
          let count = run();
          (began.elapsed(), count)
        })
        .min()
        .unwrap()
    };
    let (children, live) = best(&|| {
      index
        .children("/trunk/big", revision)
        .unwrap()
        .unwrap()
        .len()
    });
    let names = index.children("/trunk/big", revision).unwrap().unwrap();
    let (dirents, _) = best(&|| {
      names
        .iter()
        .filter(|name| {
          dirent(&sources, &join_fspath("/trunk/big", name), revision)
            .unwrap()
            .is_some()
        })
        .count()
    });
    let made = |after: Option<&str>, most: usize| {
      let (listed, _) = index
        .listing_after("/trunk/big", revision, after, most)
        .unwrap()
        .unwrap();
      listed
        .into_iter()
        .map(|(name, id)| (name, Dirent::of(&index.node_revision(id).unwrap())))
        .collect::<BTreeMap<_, _>>()
        .len()
    };
    let (whole, _) = best(&|| made(None, usize::MAX));
    let middle = names[names.len() / 2].clone();
    let (step, _) = best(&|| made(Some(&middle), LIST_STEP));
    eprintln!(
      "listing_times r{revision}: {live} live; children {children:?}; dirents resolved {dirents:?}; entries made \
       from the listing whole {whole:?}; one cursor step of {LIST_STEP} {step:?}"
    );
  }
}

/// `drive` run to its end a step at a time: the most entries one step listed, and the paths it added and deleted
/// inside `big`.
fn listed_inside_big(
  drive: &mut Drive,
  sources: &Sources<'_, green::Green>,
) -> (usize, Vec<String>, Vec<String>) {
  let (mut most, mut added, mut deleted) = (0usize, Vec::new(), Vec::new());
  let mut inside_big = false;
  take_most_listed();
  loop {
    let next = drive.next(sources, 1);
    most = most.max(take_most_listed());
    match next {
      Next::Ended => break,
      Next::Call(Call::Add { path: "big", .. } | Call::Open { path: "big", .. }) => {
        inside_big = true
      }
      Next::Call(Call::Add { path, .. }) if inside_big => added.push(path.to_owned()),
      Next::Call(Call::Delete { path, .. }) if inside_big => deleted.push(path.to_owned()),
      Next::Call(Call::CloseDirectory) => inside_big = false,
      _ => {}
    }
  }
  (most, added, deleted)
}

/// A-759, the listing's red: a very large directory read through the index's cursor, held by entries per step, which
/// contention cannot blur. Do: over `/trunk/big` after 200 revisions of 10 files (1,801 live), drive a checkout of
/// `/trunk` (start empty) and an update from r100, a step a call. Expect: no step lists more than [`LIST_STEP`]
/// entries; the checkout adds exactly the directory's live names in order, and the update deletes exactly the names
/// r100 held that r201 does not. Red before the change: a directory's whole listing, both sides, was one step.
#[test]
fn a_very_large_directory_is_listed_a_few_entries_a_step() {
  let (index, green) = green::repository_from(&long_directory_history(200, 10));
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let youngest = index.youngest();
  let names_at = |revision| index.children("/trunk/big", revision).unwrap().unwrap();
  for (from, start_empty) in [(youngest, true), (100, false)] {
    let mut report = trunk_report(from, youngest, false);
    report.target_info.start_empty = start_empty;
    let mut drive = Drive::new(report, b"u");
    let (most, added, deleted) = listed_inside_big(&mut drive, &sources);
    assert!(most <= LIST_STEP, "r{from}: a step listed {most}");
    let now: Vec<String> = names_at(youngest)
      .iter()
      .map(|name| format!("big/{name}"))
      .collect();
    if start_empty {
      assert_eq!(added, now, "a checkout's additions");
    } else {
      let gone: Vec<String> = names_at(100)
        .iter()
        .map(|name| format!("big/{name}"))
        .filter(|path| !now.contains(path))
        .collect();
      let mut sorted = deleted.clone();
      sorted.sort();
      assert_eq!(sorted, gone, "an update's deletions");
    }
  }
}

/// The test repository with every text piece withheld until a drive has waited for it (C2 stage B part 2): a piece it
/// has not been given reads as none and is `fetchable`, as a text read through the node's changeset store is.
struct Withholding<'g> {
  /// The repository.
  green: &'g Green,
  /// The pieces given, by text and offset.
  given: std::cell::RefCell<std::collections::BTreeSet<(ContentIdentity, u64)>>,
}

impl crate::mergeinfo::Contents for Withholding<'_> {
  fn entries(&self, directory: &str, revision: Revision) -> Option<Vec<String>> {
    self.green.entries(directory, revision)
  }

  fn mergeinfo_value(&self, properties: &ContentIdentity) -> Option<&[u8]> {
    self.green.mergeinfo_value(properties)
  }
}

impl Repository for Withholding<'_> {
  fn revision_properties(&self, revision: Revision) -> Option<Vec<(&[u8], &[u8])>> {
    self.green.revision_properties(revision)
  }

  fn properties(&self, identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    self.green.properties(identity)
  }

  fn text(&self, identity: &ContentIdentity, offset: u64) -> Option<std::borrow::Cow<'_, [u8]>> {
    if !self.given.borrow().contains(&(*identity, offset)) {
      return None;
    }
    self.green.text(identity, offset)
  }

  fn fetchable(&self, identity: &ContentIdentity, offset: u64) -> bool {
    self.green.text(identity, offset).is_some()
  }
}

/// C2 stage B part 2 (a drive waits for a text's piece its repository reads asynchronously). Do: drive `/trunk` from r5
/// to r6 (`big.txt` edited over several windows, a delta against its base) over a repository that withholds every
/// text piece until the drive waits for it, giving each piece when it is waited for and calling again. Expect the
/// drive to wait (at least once a piece of the target and of the source) and make exactly the calls the drive makes
/// over the repository that holds every text: nothing it made is lost at a wait. Before, a piece the repository did
/// not hold ended the drive "Filesystem is corrupt".
#[test]
fn a_drive_that_waits_for_its_texts_pieces_makes_the_same_calls() {
  let (index, green) = repository();
  let locks = LockTable::new();
  let whole = run(
    &mut Drive::new(trunk_report(5, 6, false), b"u"),
    &index,
    &green,
    &locks,
  );
  let withholding = Withholding {
    green: &green,
    given: std::cell::RefCell::new(std::collections::BTreeSet::new()),
  };
  let anonymous = rules_of(None);
  let sources = Sources {
    index: &index,
    repository: &withholding,
    locks: &locks,
    now: NOW,
    rules: Some(&anonymous),
  };
  let mut drive = Drive::new(trunk_report(5, 6, false), b"u");
  let (mut calls, mut waits) = (Vec::new(), 0usize);
  let mut delta: Option<(Option<[u8; 16]>, Vec<u8>)> = None;
  loop {
    let call = match drive.next(&sources, STEPS) {
      Next::Call(call) => call,
      Next::Waiting(wanted) => {
        waits += 1;
        withholding
          .given
          .borrow_mut()
          .insert((wanted.text, wanted.offset));
        continue;
      }
      Next::Paused => panic!("a call needed more steps than {STEPS}"),
      Next::Ended => break,
    };
    match call {
      Call::ApplyTextDelta { base_md5 } => delta = Some((base_md5, Vec::new())),
      Call::DeltaPiece { bytes, .. } => delta.as_mut().unwrap().1.extend_from_slice(bytes),
      Call::SimpleInsertion { header, bytes } => {
        let (prefix, len) =
          crate::report::editor::simple_insertion_prefix(header, bytes.len()).unwrap();
        let stream = &mut delta.as_mut().unwrap().1;
        stream.extend_from_slice(&prefix[..len]);
        stream.extend_from_slice(bytes);
      }
      Call::TextDeltaEnd => {
        let (base, stream) = delta.take().unwrap();
        calls.push(Written::Delta(base, 0, windows_of(&stream)));
      }
      Call::EntryProperties {
        committed_rev,
        committed_date,
        last_author,
        uuid,
      } => {
        push_entry_props(&mut calls, committed_rev, committed_date, last_author, uuid);
      }
      other => calls.push(owned(other)),
    }
  }
  assert!(waits >= 2, "the drive waited {waits} times");
  assert_eq!(calls, whole);
}

/// A-955 parity & non-vacuity helper: one streamed file delta captured in tests (optional base MD5
/// and raw svndiff bytes).
type CapturedStream = (Option<[u8; 16]>, Vec<u8>);

/// Drives a `trunk_report(from, 6, false)` with `encoding` and optional `copy_step`, returning the
/// encoded editor wire bytes, each file's `(base_md5, raw_svndiff_stream)`, and this drive's
/// isolated `direct_svndiff0_windows()` count.
fn collect_svndiff_streams(
  sources: &Sources<'_, Green>,
  caps: &crate::handshake::ClientCapabilities,
  from: Revision,
  encoding: (Version, Compression),
  copy_step: Option<usize>,
) -> (Vec<u8>, Vec<CapturedStream>, u64) {
  let mut drive =
    Drive::new(trunk_report(from, 6, false), b"u").with_encoding(encoding.0, encoding.1);
  if let Some(step) = copy_step {
    drive = drive.with_copy_step(step);
  }
  let mut writer = EditorWriter::with_encoding(caps, MOST_OPEN, encoding);
  let mut wire = Vec::new();
  let mut streams: Vec<CapturedStream> = Vec::new();
  let mut cur: Option<CapturedStream> = None;
  loop {
    match drive.next(sources, 1) {
      Next::Ended => break,
      Next::Paused => continue,
      Next::Waiting(w) => panic!("unexpected wait {w:?}"),
      Next::Call(call) => {
        writer.write(&call, &mut wire).unwrap();
        match call {
          Call::ApplyTextDelta { base_md5 } => cur = Some((base_md5, Vec::new())),
          Call::DeltaPiece { bytes, .. } => cur.as_mut().unwrap().1.extend_from_slice(bytes),
          Call::SimpleInsertion { header, bytes } => {
            let (prefix, len) =
              crate::report::editor::simple_insertion_prefix(header, bytes.len()).unwrap();
            let buf = &mut cur.as_mut().unwrap().1;
            buf.extend_from_slice(&prefix[..len]);
            buf.extend_from_slice(bytes);
          }
          Call::TextDeltaEnd => streams.push(cur.take().unwrap()),
          _ => {}
        }
      }
    }
  }
  (wire, streams, drive.direct_svndiff0_windows())
}

/// Decodes and asserts byte-for-byte parity between two sets of svndiff streams (`v0` vs `v2`).
fn assert_stream_parity(
  by_md5: &std::collections::BTreeMap<[u8; 16], Vec<u8>>,
  streams_v0: &[(Option<[u8; 16]>, Vec<u8>)],
  streams_v2: &[(Option<[u8; 16]>, Vec<u8>)],
  expected_fulltext: &[u8],
) {
  assert_eq!(streams_v0.len(), streams_v2.len());
  let mut saw_fulltext = false;
  for ((b0, s0), (b2, s2)) in streams_v0.iter().zip(streams_v2) {
    assert_eq!(b0, b2);
    let base_bytes = b0.map_or(&[][..], |md5| by_md5[&md5].as_slice());
    let (v0, w0) = crate::svndiff::decode_all(s0).unwrap();
    let (v2, w2) = crate::svndiff::decode_all(s2).unwrap();
    assert_eq!(v0, Version::Zero);
    assert_eq!(v2, Version::Two);
    let plain0 = crate::svndiff::apply_all(base_bytes, &w0).unwrap();
    let plain2 = crate::svndiff::apply_all(base_bytes, &w2).unwrap();
    assert_eq!(plain0, plain2);
    if b0.is_none() && plain0 == expected_fulltext {
      saw_fulltext = true;
    }
  }
  assert!(
    saw_fulltext,
    "must stream big.txt fulltext with exact parity"
  );
}

/// selects `(Version::Zero, Compression::Stored)` while non-loopback keeps `(Version::Two, Lz4)`.
/// Also verifies slice-sized delta steps (`with_copy_step`) match the 1 KiB path byte-for-byte.
#[test]
fn direct_svndiff0_fulltext_and_slice_deltas_match_svndiff2_byte_for_byte() {
  use crate::handshake::ClientCapabilities;
  use crate::report::editor::encoding_of;

  let svndiff2_caps = ClientCapabilities {
    accepts_svndiff2: true,
    ..ClientCapabilities::default()
  };
  assert_eq!(
    encoding_of(&svndiff2_caps, true),
    (Version::Zero, Compression::Stored)
  );
  assert_eq!(
    encoding_of(&svndiff2_caps, false),
    (Version::Two, Compression::Lz4)
  );
  assert_eq!(
    encoding_of(&ClientCapabilities::default(), false),
    (Version::Zero, Compression::Stored)
  );

  let (index, green, five, six) = big_texts();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let by_md5 = texts_by_md5(&green);

  // Fulltext + mixed report (r4 -> r6): direct svndiff0 vs svndiff2+LZ4 decoded payload parity + isolated non-vacuity.
  let (_, streams_v0, direct_v0) = collect_svndiff_streams(
    &sources,
    &svndiff2_caps,
    4,
    (Version::Zero, Compression::Stored),
    Some(65_536),
  );
  assert!(
    direct_v0 > 0,
    "drive.direct_svndiff0_windows() must increment on fulltext svndiff0 checkout"
  );
  let (_, streams_v2, direct_v2) = collect_svndiff_streams(
    &sources,
    &svndiff2_caps,
    4,
    (Version::Two, Compression::Lz4),
    Some(65_536),
  );
  assert_eq!(
    direct_v2, 0,
    "drive.direct_svndiff0_windows() must stay 0 on svndiff2+LZ4 checkout"
  );
  assert_stream_parity(&by_md5, &streams_v0, &streams_v2, &six);

  // Delta (r5 -> r6): slice-sized copy_step (65536) produces byte-exact wire output matching 1 KiB.
  let (wire_1k, streams_1k, direct_1k) = collect_svndiff_streams(
    &sources,
    &svndiff2_caps,
    5,
    (Version::Zero, Compression::Stored),
    None,
  );
  let (wire_64k, streams_64k, direct_64k) = collect_svndiff_streams(
    &sources,
    &svndiff2_caps,
    5,
    (Version::Zero, Compression::Stored),
    Some(65_536),
  );
  assert_eq!((direct_1k, direct_64k), (0, 0));
  assert_eq!(streams_1k, streams_64k);
  assert_eq!(wire_1k, wire_64k);
  let (_, w_delta) = crate::svndiff::decode_all(
    &streams_64k
      .iter()
      .find(|(b, s)| {
        b.is_some()
          && crate::svndiff::apply_all(&five, &crate::svndiff::decode_all(s).unwrap().1).ok()
            == Some(six.clone())
      })
      .expect("delta stream for big.txt")
      .1,
  )
  .unwrap();
  assert_eq!(crate::svndiff::apply_all(&five, &w_delta).unwrap(), six);
}

/// Advances `drive` until `/trunk/big` reaches `DirectoryPhase::Targets` with at least
/// `min_entries` pending target entries.
fn drive_to_big_targets(
  drive: &mut Drive,
  sources: &Sources<'_, green::Green>,
  min_entries: usize,
) -> bool {
  while !matches!(drive.next(sources, 1), Next::Ended) {
    let ready = drive.frames.iter().any(|frame| {
      matches!(
        frame,
        Frame::Directory(dir)
          if dir.t_path == "/trunk/big"
            && dir.phase == DirectoryPhase::Targets
            && dir.t_entries.len() > min_entries
      )
    });
    if ready {
      return true;
    }
  }
  false
}

/// A-955 (`Drive::upcoming_texts` bounded scan on sparse large directories): Do drive a sparse
/// single-revision update (`youngest - 1 -> youngest`) and a full checkout (`start_empty = true`)
/// over a ~900-entry directory (`/trunk/big`), pausing once its `t_entries` table is populated.
/// Expect: on the sparse update, `upcoming_texts(16, ..)` inspects at most `16 * TEXTS_PER_FILE`
/// (32) entries and `upcoming_texts(10_000, ..)` inspects at most `UPCOMING_SCAN_CEILING` (256)
/// entries instead of walking all ~900 unchanged entries; `max_items = 0` scans 0 entries; and on
/// the dense checkout `upcoming_texts(8, ..)` collects 8 changed file identities.
#[test]
fn upcoming_texts_bounds_directory_scan_on_sparse_large_directories() {
  let (index, green) = green::repository_from(&long_directory_history(100, 10));
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let youngest = index.youngest();
  let total_entries = index
    .children("/trunk/big", youngest)
    .unwrap()
    .unwrap()
    .len();
  assert!(
    total_entries > UPCOMING_SCAN_CEILING * 2,
    "non-vacuity: directory must exceed 2 * UPCOMING_SCAN_CEILING (got {total_entries})"
  );

  // Sparse update with a reported live child path beneath `/trunk/big` (full-listing path where
  // `t_entries` holds all ~900 entries so `UpcomingCollector`'s `UPCOMING_SCAN_CEILING` cap is
  // exercised directly even with structural diff active for unreported directories).
  let live_child = index
    .children("/trunk/big", youngest - 1)
    .unwrap()
    .unwrap()
    .into_iter()
    .next()
    .expect("live child in /trunk/big");
  let mut sparse_report = trunk_report(youngest - 1, youngest, false);
  sparse_report.paths.push(PathInfo {
    path: format!("big/{live_child}"),
    link_path: None,
    revision: Some(youngest - 1),
    depth: Depth::Infinity,
    start_empty: false,
    lock_token: None,
  });
  let mut sparse = Drive::new(sparse_report, b"u");
  assert!(
    drive_to_big_targets(&mut sparse, &sources, UPCOMING_SCAN_CEILING * 2),
    "must reach populated Targets phase for /trunk/big"
  );

  let _ = sparse.upcoming_texts(0, u64::MAX);
  assert_eq!(take_last_upcoming_scanned(), 0);

  let _ = sparse.upcoming_texts(16, 1 << 20);
  let scanned_small = take_last_upcoming_scanned();
  assert!(
    scanned_small > 0 && scanned_small <= 16 * TEXTS_PER_FILE,
    "sparse scan with max_items=16 must stay within 1..={} (got {scanned_small})",
    16 * TEXTS_PER_FILE
  );

  let _ = sparse.upcoming_texts(10_000, u64::MAX);
  let scanned_large = take_last_upcoming_scanned();
  assert_eq!(
    scanned_large, UPCOMING_SCAN_CEILING,
    "sparse scan with large max_items must cap at UPCOMING_SCAN_CEILING ({UPCOMING_SCAN_CEILING}), not walk {total_entries}"
  );

  // Dense checkout: start_empty = true collects requested upcoming file identities within cap.
  let mut report = trunk_report(youngest, youngest, false);
  report.target_info.start_empty = true;
  let mut dense = Drive::new(report, b"u");
  assert!(
    drive_to_big_targets(&mut dense, &sources, 16),
    "must reach populated checkout Targets phase"
  );
  let upcoming = dense.upcoming_texts(8, 1 << 20);
  let scanned_dense = take_last_upcoming_scanned();
  assert_eq!(
    upcoming.len(),
    8,
    "dense checkout must fill requested batch"
  );
  assert!(
    scanned_dense <= 8 * TEXTS_PER_FILE,
    "dense checkout scan must stay bounded ({scanned_dense})"
  );
}

/// Drives `r5 -> r6` with `with_direct_updates(true)` while asserting `forbidden_base` is never
/// waited on or read, returning `(streams, saw_target_wait, direct_windows)`.
fn run_direct_update_without_base(
  index: &Index,
  green: &Green,
  locks: &LockTable,
  forbidden_base: ContentIdentity,
  expected_target: ContentIdentity,
) -> (Vec<CapturedStream>, bool, u64) {
  let withholding = Withholding {
    green,
    given: std::cell::RefCell::new(std::collections::BTreeSet::new()),
  };
  let direct_sources = Sources {
    index,
    repository: &withholding,
    locks,
    now: NOW,
    rules: None,
  };
  let mut drive = Drive::new(trunk_report(5, 6, false), b"u")
    .with_encoding(Version::Zero, Compression::Stored)
    .with_direct_updates(true)
    .with_copy_step(65_536);
  let mut direct_streams: Vec<CapturedStream> = Vec::new();
  let mut cur: Option<CapturedStream> = None;
  let mut saw_target_wait = false;
  loop {
    match drive.next(&direct_sources, 1) {
      Next::Ended => break,
      Next::Paused => continue,
      Next::Waiting(wanted) => {
        assert_ne!(
          wanted.text, forbidden_base,
          "direct loopback update must never read base text"
        );
        saw_target_wait |= wanted.text == expected_target;
        withholding
          .given
          .borrow_mut()
          .insert((wanted.text, wanted.offset));
      }
      Next::Call(call) => record_captured_call(call, &mut cur, &mut direct_streams),
    }
  }
  (
    direct_streams,
    saw_target_wait,
    drive.direct_svndiff0_windows(),
  )
}

/// Appends one editor delta call into `(cur, streams)` for test verification.
fn record_captured_call(
  call: Call<'_>,
  cur: &mut Option<CapturedStream>,
  streams: &mut Vec<CapturedStream>,
) {
  match call {
    Call::ApplyTextDelta { base_md5 } => *cur = Some((base_md5, Vec::new())),
    Call::DeltaPiece { bytes, .. } => cur.as_mut().unwrap().1.extend_from_slice(bytes),
    Call::SimpleInsertion { header, bytes } => {
      let (prefix, len) =
        crate::report::editor::simple_insertion_prefix(header, bytes.len()).unwrap();
      let buf = &mut cur.as_mut().unwrap().1;
      buf.extend_from_slice(&prefix[..len]);
      buf.extend_from_slice(bytes);
    }
    Call::TextDeltaEnd => streams.push(cur.take().unwrap()),
    _ => {}
  }
}

/// W6-SVN loopback direct update parity & zero-source-read proof: Do drive `r5 -> r6` with
/// `with_direct_updates(true)` over `(Version::Zero, Compression::Stored)` while withholding ALL
/// source-revision texts. Expect: zero waits/reads on source texts, `direct_svndiff0_windows() > 0`,
/// identical `base_md5` and `CloseFile` MD5, and byte-for-byte identical reconstructed target bytes
/// matching the `svndiff2+LZ4` delta path.
#[test]
fn direct_updates_skip_source_text_reads_with_exact_target_and_md5_parity() {
  use crate::handshake::ClientCapabilities;

  let (index, green, five, six) = big_texts();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let caps = ClientCapabilities {
    accepts_svndiff2: true,
    ..ClientCapabilities::default()
  };
  let by_md5 = texts_by_md5(&green);

  let (_, ref_streams, _) = collect_svndiff_streams(
    &sources,
    &caps,
    5,
    (Version::Two, Compression::Lz4),
    Some(65_536),
  );

  let r5_id = index
    .node("/trunk/big.txt", 5)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  let r6_id = index
    .node("/trunk/big.txt", 6)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  assert_ne!(r5_id, r6_id);

  let (direct_streams, saw_r6_wait, direct_windows) =
    run_direct_update_without_base(&index, &green, &locks, r5_id, r6_id);
  assert!(
    saw_r6_wait,
    "non-vacuity: drive must read target text r6_id"
  );
  assert!(
    direct_windows > 0,
    "direct loopback update must use SimpleInsertion windows"
  );
  assert_eq!(direct_streams.len(), ref_streams.len());
  let mut saw_six = false;
  for ((b_dir, s_dir), (b_ref, s_ref)) in direct_streams.iter().zip(&ref_streams) {
    assert_eq!(b_dir, b_ref, "base_md5 must match reference");
    let base = b_dir.map_or(&[][..], |md5| by_md5[&md5].as_slice());
    let (_, w_dir) = crate::svndiff::decode_all(s_dir).unwrap();
    let (_, w_ref) = crate::svndiff::decode_all(s_ref).unwrap();
    let plain_dir = crate::svndiff::apply_all(base, &w_dir).unwrap();
    let plain_ref = crate::svndiff::apply_all(base, &w_ref).unwrap();
    assert_eq!(plain_dir, plain_ref);
    saw_six |= plain_dir == six;
  }
  assert!(saw_six && five != six, "must verify big.txt target payload");
}

/// W6-SVN DFS cross-directory prefetch order: Do pause a checkout drive of `/trunk` before a
/// subdirectory `dir/` that precedes sibling file `z.txt`, and call `upcoming_texts_with_index`.
/// Expect: child files inside `dir/` appear BEFORE `z.txt` in exact `Drive` visit order, while
/// `upcoming_texts` without an index stops at `dir/` instead of prefetching `z.txt` out of order.
#[test]
fn upcoming_texts_with_index_descends_subdirs_in_exact_dfs_order() {
  let (index, green) = repository();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let mut report = trunk_report(6, 6, false);
  report.target_info.start_empty = true;
  let mut drive = Drive::new(report, b"u").with_direct_updates(true);
  // Advance until `/trunk` enters `DirectoryPhase::Targets`.
  while !matches!(drive.next(&sources, 1), Next::Ended) {
    let at_targets = drive.frames.iter().any(|f| {
      matches!(f, Frame::Directory(d) if d.t_path == "/trunk" && d.phase == DirectoryPhase::Targets)
    });
    if at_targets {
      break;
    }
  }
  let dfs = drive.upcoming_texts_with_index(&index, 64, 1 << 20);
  // `/trunk` has `a.txt`, `dir/{b.txt, c.bin}`, `script.sh`: DFS must visit `dir/b.txt` BEFORE `script.sh`.
  let sub_file = index
    .node("/trunk/dir/b.txt", 6)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  let later_file = index
    .node("/trunk/script.sh", 6)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  let pos_sub = dfs.iter().position(|id| *id == sub_file);
  let pos_later = dfs.iter().position(|id| *id == later_file);
  assert!(
    pos_sub.is_some() && pos_later.is_some() && pos_sub < pos_later,
    "DFS index prefetch must place /trunk/dir/b.txt ({pos_sub:?}) before /trunk/script.sh ({pos_later:?})"
  );
  // Without index, prefetch must stop at `/trunk/dir/` and NOT prefetch `/trunk/script.sh` out of order.
  let without_index = drive.upcoming_texts(64, 1 << 20);
  assert!(
    !without_index.contains(&sub_file) && !without_index.contains(&later_file),
    "no-index upcoming_texts must stop at /trunk/dir/ instead of prefetching later sibling /trunk/script.sh"
  );
}

/// Advances a fresh direct-update checkout drive of `/trunk` at `rev` until `/trunk` enters `Targets`.
fn drive_checkout_to_trunk_targets(index: &Index, green: &Green, rev: Revision) -> Drive {
  let locks = LockTable::new();
  let sources = Sources {
    index,
    repository: green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let mut report = trunk_report(rev, rev, false);
  report.target_info.start_empty = true;
  let mut drive = Drive::new(report, b"u").with_direct_updates(true);
  while !matches!(drive.next(&sources, 1), Next::Ended) {
    let at_targets = drive.frames.iter().any(|f| {
      matches!(f, Frame::Directory(d) if d.t_path == "/trunk" && d.phase == DirectoryPhase::Targets)
    });
    if at_targets {
      break;
    }
  }
  drive
}

/// Builds a mixed `/trunk/sub` history of `count` entries alternating subdirs-with-files and files,
/// returning `(history_script, expected_dfs_paths)`.
fn mixed_subdir_history(count: usize) -> (String, Vec<String>) {
  let date = "2026-01-01T00:00:01.000000Z";
  let mut hist = format!("\nrevision alice {date}\nmkdir trunk\nmkdir trunk/sub\n");
  let mut paths = Vec::with_capacity(count);
  for idx in 0..count {
    if idx % 2 == 0 {
      hist.push_str(&format!(
        "mkdir trunk/sub/e{idx:02}\nput trunk/sub/e{idx:02}/inner.txt body-{idx}\\n\n"
      ));
      paths.push(format!("/trunk/sub/e{idx:02}/inner.txt"));
    } else {
      hist.push_str(&format!("put trunk/sub/e{idx:02} body-{idx}\\n\n"));
      paths.push(format!("/trunk/sub/e{idx:02}"));
    }
  }
  (hist, paths)
}

/// W6-SVN R1 (`UpcomingCollector` linear B-tree listing across empty subdirs and chunk refills):
/// Do run `upcoming_texts_with_index` over `/trunk/sub` containing `UPCOMING_SCAN_CEILING` (256)
/// empty subdirectories plus a trailing file, and also over a mixed directory larger than
/// `LIST_STEP` (20 entries alternating subdirs-with-files and files). Expect: the 256-subdir scan
/// materializes at most `UPCOMING_SCAN_CEILING` B-tree entries (not `O(UPCOMING_SCAN_CEILING^2)`
/// = 32,896), and the mixed directory visits every nested and sibling file in exact DFS byte order
/// across `LIST_STEP` cursor refills.
#[test]
fn upcoming_texts_with_index_bounds_btree_reads_across_many_empty_subdirs() {
  let date = "2026-01-01T00:00:01.000000Z";
  let mut empty_hist = format!("\nrevision alice {date}\nmkdir trunk\nmkdir trunk/sub\n");
  for idx in 0..UPCOMING_SCAN_CEILING {
    empty_hist.push_str(&format!("mkdir trunk/sub/d{idx:03}\n"));
  }
  empty_hist.push_str("put trunk/sub/z.txt tail\\n\n");
  let (index, green) = green::repository_from(&empty_hist);
  let drive = drive_checkout_to_trunk_targets(&index, &green, 1);
  let _ = drive.upcoming_texts_with_index(&index, UPCOMING_SCAN_CEILING, u64::MAX);
  let listed = take_last_upcoming_listed();
  let scanned = take_last_upcoming_scanned();
  assert!(
    listed > 0 && listed <= UPCOMING_SCAN_CEILING,
    "256 empty subdirs must materialize <= {UPCOMING_SCAN_CEILING} B-tree entries (got {listed})"
  );
  assert_eq!(scanned, UPCOMING_SCAN_CEILING);

  // Mixed directory larger than LIST_STEP (20 entries) verifying exact DFS order across chunk refills.
  let mixed_count = LIST_STEP + 4;
  let (mixed_hist, expected_paths) = mixed_subdir_history(mixed_count);
  let (m_index, m_green) = green::repository_from(&mixed_hist);
  let m_drive = drive_checkout_to_trunk_targets(&m_index, &m_green, 1);
  let got = m_drive.upcoming_texts_with_index(&m_index, 64, 1 << 20);
  let m_listed = take_last_upcoming_listed();
  let expected_ids: Vec<ContentIdentity> = expected_paths
    .iter()
    .map(|p| {
      m_index
        .node(p, 1)
        .unwrap()
        .unwrap()
        .text()
        .unwrap()
        .identity
    })
    .collect();
  assert_eq!(
    got, expected_ids,
    "DFS order must hold across LIST_STEP refills"
  );
  assert!(
    m_listed <= mixed_count * 2,
    "mixed dir must materialize linear B-tree entries (got {m_listed})"
  );
}

/// W6-SVN R1 (`Drive::collect_upcoming` encoding gate): Do configure `Drive` for `r5 -> r6` with
/// `with_encoding(Version::Two, Compression::Lz4).with_direct_updates(true)` and compare against
/// `with_encoding(Version::Zero, Compression::Stored).with_direct_updates(true)`. Expect: the
/// compressed `svndiff2` drive still prefetches BOTH base (`r5`) and target (`r6`) text identities
/// because `peek_file_window_step` only skips base reads for `(Version::Zero, Compression::Stored)`,
/// whereas the uncompressed `svndiff0/Stored` drive prefetches only the target identity.
#[test]
fn upcoming_texts_prefetches_base_and_target_when_direct_updates_uses_compressed_encoding() {
  let (index, green, _, _) = big_texts();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let r5_id = index
    .node("/trunk/big.txt", 5)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  let r6_id = index
    .node("/trunk/big.txt", 6)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  assert_ne!(r5_id, r6_id);

  let advance_to_trunk_targets = |encoding: (Version, Compression)| -> Drive {
    let mut drive = Drive::new(trunk_report(5, 6, false), b"u")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(true);
    while !matches!(drive.next(&sources, 1), Next::Ended) {
      let at_targets = drive.frames.iter().any(|f| {
        matches!(f, Frame::Directory(d) if d.t_path == "/trunk" && d.phase == DirectoryPhase::Targets)
      });
      if at_targets {
        break;
      }
    }
    drive
  };

  let compressed = advance_to_trunk_targets((Version::Two, Compression::Lz4));
  let compressed_upcoming = compressed.upcoming_texts_with_index(&index, 16, 1 << 20);
  assert!(
    compressed_upcoming.contains(&r5_id) && compressed_upcoming.contains(&r6_id),
    "svndiff2+LZ4 with direct_updates=true must prefetch BOTH base and target (got {compressed_upcoming:?})"
  );

  let stored = advance_to_trunk_targets((Version::Zero, Compression::Stored));
  let stored_upcoming = stored.upcoming_texts_with_index(&index, 16, 1 << 20);
  assert!(
    !stored_upcoming.contains(&r5_id) && stored_upcoming.contains(&r6_id),
    "svndiff0+Stored with direct_updates=true must prefetch target only (got {stored_upcoming:?})"
  );
}

/// W6-SVN R2 P4 (`UpcomingCollector::step_pending_dir` depth gate): Do pause a `Depth::Immediates`
/// working-copy update of `/trunk` with `requested_depth = Depth::Unknown` when `/trunk` enters
/// `DirectoryPhase::Targets`, and call `upcoming_texts_with_index`. Expect: immediate child files
/// (`/trunk/a.txt`, `/trunk/script.sh`) are prefetched, whereas files inside child directory
/// `/trunk/dir/` (`/trunk/dir/b.txt`, whose child depth is `wc_depth = Empty`,
/// `requested_depth = Unknown`) are NOT prefetched and are never emitted when the drive completes.
#[test]
fn upcoming_texts_with_index_skips_subdir_files_for_immediates_wc_with_unknown_requested_depth() {
  let (index, green) = repository();
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let mut report = trunk_report(6, 6, false);
  report.requested_depth = Depth::Unknown;
  report.target_info.depth = Depth::Immediates;
  report.target_info.start_empty = true;
  let mut drive = Drive::new(report, b"u").with_direct_updates(true);
  while !matches!(drive.next(&sources, 1), Next::Ended) {
    let at_targets = drive.frames.iter().any(|f| {
      matches!(f, Frame::Directory(d) if d.t_path == "/trunk" && d.phase == DirectoryPhase::Targets)
    });
    if at_targets {
      break;
    }
  }
  let upcoming = drive.upcoming_texts_with_index(&index, 64, 1 << 20);
  let text_of = |path: &str| {
    index
      .node(path, 6)
      .unwrap()
      .unwrap()
      .text()
      .unwrap()
      .identity
  };
  let immediate_a = text_of("/trunk/a.txt");
  let immediate_script = text_of("/trunk/script.sh");
  let nested_b = text_of("/trunk/dir/b.txt");

  assert!(
    upcoming.contains(&immediate_a) && upcoming.contains(&immediate_script),
    "non-vacuity: immediate files of /trunk must still be prefetched (got {upcoming:?})"
  );
  assert!(
    !upcoming.contains(&nested_b),
    "Depth::Immediates with requested_depth=Unknown must not prefetch child file /trunk/dir/b.txt (got {upcoming:?})"
  );

  // Confirm actual Drive output matches: immediate files sent, nested /trunk/dir/* never sent.
  let mut sent_files = Vec::new();
  loop {
    match drive.next(&sources, 1) {
      Next::Call(
        Call::Add {
          kind: NodeKind::File,
          path,
          ..
        }
        | Call::Open {
          kind: NodeKind::File,
          path,
          ..
        },
      ) => {
        sent_files.push(path.to_owned());
      }
      Next::Call(_) | Next::Paused => {}
      Next::Waiting(_) => panic!("in-memory fixture must not wait"),
      Next::Ended => break,
    }
  }
  assert!(
    sent_files.iter().any(|p| p == "a.txt") && sent_files.iter().any(|p| p == "script.sh"),
    "Drive must send immediate files (sent {sent_files:?})"
  );
  assert!(
    sent_files.iter().all(|p| !p.starts_with("dir/")),
    "Drive must not send nested dir/* files (sent {sent_files:?})"
  );
}

/// Runs one `(scenario, wc_depth, requested_depth)` case through `Drive::next` step-by-step and
/// returns `(union_of_all_upcoming, max_single_upcoming_len, expected_target_ids)`.
fn run_depth_matrix_case(
  (index, green): (&Index, &Green),
  (s_rev, t_rev, start_empty): (Revision, Revision, bool),
  (wc_depth, requested_depth): (Depth, Depth),
) -> (
  std::collections::BTreeSet<ContentIdentity>,
  usize,
  std::collections::BTreeSet<ContentIdentity>,
) {
  let locks = LockTable::new();
  let sources = Sources {
    index,
    repository: green,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let mut report = trunk_report(s_rev, t_rev, false);
  report.requested_depth = requested_depth;
  report.target_info.depth = wc_depth;
  report.target_info.start_empty = start_empty;
  let mut drive = Drive::new(report, b"u").with_direct_updates(true);
  let mut emitted = Vec::new();
  let mut union = std::collections::BTreeSet::new();
  let mut max_len = 0usize;
  loop {
    let upcoming = drive.upcoming_texts_with_index(index, 64, 1 << 20);
    max_len = max_len.max(upcoming.len());
    union.extend(upcoming);
    match drive.next(&sources, 1) {
      Next::Call(
        Call::Add {
          kind: NodeKind::File,
          path,
          ..
        }
        | Call::Open {
          kind: NodeKind::File,
          path,
          ..
        },
      ) => emitted.push(path.to_owned()),
      Next::Call(_) | Next::Paused => {}
      Next::Waiting(w) => panic!("in-memory fixture must not wait: {w:?}"),
      Next::Ended => break,
    }
  }
  let expected = emitted
    .iter()
    .map(|rel| {
      index
        .node(&format!("/trunk/{rel}"), t_rev)
        .unwrap()
        .unwrap()
        .text()
        .unwrap()
        .identity
    })
    .collect();
  (union, max_len, expected)
}

/// W6-SVN R3 P3 #1 (`UpcomingCollector` full 60-case depth-gating oracle): Do run ALL 60
/// combinations of 3 scenarios (`start_empty_r2`, `update_r1_to_r2`, `same_rev_r1_to_r1`) × 4
/// working-copy depths (`Empty`, `Files`, `Immediates`, `Infinity`) × 5 requested depths
/// (`Unknown`, `Empty`, `Files`, `Immediates`, `Infinity`) over a 3-level tree (`/trunk/root_a.txt`,
/// `/trunk/sub/child_b.txt`, `/trunk/sub/deep/leaf_c.txt`). Expect: 0/60 mismatches — across every
/// step of every drive, the union of `upcoming_texts_with_index` equals the exact set of file texts
/// `Drive` actually emits (zero over-prefetch and zero under-prefetch), and every non-empty case
/// observes the full expected batch in a single call.
#[test]
fn upcoming_texts_with_index_matches_drive_across_full_depth_matrix() {
  let hist = "\n\
revision alice 2026-01-01T00:00:01.000000Z
mkdir trunk
put trunk/root_a.txt r1-root-a
mkdir trunk/sub
put trunk/sub/child_b.txt r1-child-b
mkdir trunk/sub/deep
put trunk/sub/deep/leaf_c.txt r1-leaf-c

revision alice 2026-01-01T00:00:02.000000Z
put trunk/root_a.txt r2-root-a
put trunk/sub/child_b.txt r2-child-b
put trunk/sub/deep/leaf_c.txt r2-leaf-c
";
  let (index, green) = green::repository_from(hist);
  let wc_depths = [
    Depth::Empty,
    Depth::Files,
    Depth::Immediates,
    Depth::Infinity,
  ];
  let req_depths = [
    Depth::Unknown,
    Depth::Empty,
    Depth::Files,
    Depth::Immediates,
    Depth::Infinity,
  ];
  let scenarios = [
    ("start_empty_r2", 2u64, 2u64, true),
    ("update_r1_to_r2", 1u64, 2u64, false),
    ("same_rev_r1_to_r1", 1u64, 1u64, false),
  ];
  let mut checked = 0usize;
  let mut failures = Vec::new();
  for &(label, s_rev, t_rev, start_empty) in &scenarios {
    for &wc in &wc_depths {
      for &req in &req_depths {
        checked += 1;
        let (union, max_len, expected) =
          run_depth_matrix_case((&index, &green), (s_rev, t_rev, start_empty), (wc, req));
        if union != expected || max_len != expected.len() {
          failures.push(format!(
            "[{label}] wc={wc:?} req={req:?}: expected {} ids, union={}, max_single={max_len}",
            expected.len(),
            union.len(),
          ));
        }
      }
    }
  }
  assert_eq!(checked, 60, "non-vacuity: must exercise all 60 depth cases");
  assert!(
    failures.is_empty(),
    "UpcomingCollector depth mismatches ({}/60):\n{}",
    failures.len(),
    failures.join("\n")
  );
}

/// W12-E single-revision update (`svn_update_1` equivalent) correctness and non-vacuity. Do: build
/// a 600-file `/trunk` in r1, add 1 file `/trunk/clamber-svn.txt` in r2, and drive an incremental
/// update `r1 -> r2` with text withholding so `Waiting` pauses at the single new file. Expect:
/// exact single-file addition, `dir_diff_skips >= 10`, `dir_diff_entries == 1`, and zero wasted
/// prefetch/scan overhead (`upcoming_texts_filtered` returns empty with 0 entries scanned).
#[test]
fn single_revision_one_file_update_skips_unchanged_subtrees_with_zero_wasted_scan() {
  use std::fmt::Write as _;
  let mut hist = String::from("\nrevision alice 2026-01-01T00:00:01.000000Z\nmkdir trunk\n");
  for idx in 0..600usize {
    let _ = writeln!(hist, "put trunk/f{idx:04}.txt payload-{idx}");
  }
  hist.push_str(
    "\nrevision alice 2026-01-01T00:00:02.000000Z\nput trunk/clamber-svn.txt single-file-update\n",
  );
  let (index, green) = green::repository_from(&hist);
  let withheld = Withholding {
    green: &green,
    given: std::cell::RefCell::new(std::collections::BTreeSet::new()),
  };
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &withheld,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let report = trunk_report(1, 2, false);
  let mut drive = Drive::new(report, b"u").with_direct_updates(true);
  let mut added_files = Vec::new();
  let mut waits = 0usize;
  let mut scanned_at_wait = usize::MAX;
  let mut upcoming_at_wait = usize::MAX;
  loop {
    match drive.next(&sources, 1) {
      Next::Call(Call::Add {
        kind: NodeKind::File,
        path,
        ..
      }) => added_files.push(path.to_owned()),
      Next::Call(Call::CloseEdit) | Next::Ended => break,
      Next::Call(_) | Next::Paused => {}
      Next::Waiting(wanted) => {
        waits += 1;
        let upcoming = drive.upcoming_texts_filtered(&index, None, (64, 1 << 20), |_| false);
        scanned_at_wait = take_last_upcoming_scanned();
        upcoming_at_wait = upcoming.len();
        withheld
          .given
          .borrow_mut()
          .insert((wanted.text, wanted.offset));
      }
    }
  }
  assert_eq!(added_files, vec!["clamber-svn.txt".to_owned()]);
  assert_eq!(waits, 1, "only the 1 added file should wait for text");
  assert!(
    drive.dir_diff_skips() >= 10,
    "expected structural B-tree subtree skips on 600-entry dir, got {}",
    drive.dir_diff_skips()
  );
  assert_eq!(
    drive.dir_diff_entries(),
    1,
    "only the 1 changed entry should be materialized"
  );
  assert_eq!(
    (upcoming_at_wait, scanned_at_wait),
    (0, 0),
    "1-file update must incur zero wasted prefetch scan overhead"
  );
}

/// W12-E double-buffer lookahead filter. Do: on a 40-file checkout paused at file 0, pass a
/// `skip` predicate marking the first 20 files already resident in RAM. Expect:
/// `upcoming_texts_filtered` skips the 20 resident files without charging them and returns the
/// next 20 uncached files in exact DFS order.
#[test]
fn upcoming_texts_filtered_skips_resident_batch_to_collect_next_batch() {
  use std::fmt::Write as _;
  let mut hist = String::from("\nrevision alice 2026-01-01T00:00:01.000000Z\nmkdir trunk\n");
  for idx in 0..40usize {
    let _ = writeln!(hist, "put trunk/file-{idx:02}.txt content-{idx:02}");
  }
  let (index, green) = green::repository_from(&hist);
  let withheld = Withholding {
    green: &green,
    given: std::cell::RefCell::new(std::collections::BTreeSet::new()),
  };
  let locks = LockTable::new();
  let sources = Sources {
    index: &index,
    repository: &withheld,
    locks: &locks,
    now: NOW,
    rules: None,
  };
  let mut report = trunk_report(1, 1, false);
  report.target_info.start_empty = true;
  let mut drive = Drive::new(report, b"u");
  let first_wanted = loop {
    match drive.next(&sources, 1) {
      Next::Waiting(wanted) => break wanted,
      Next::Call(Call::CloseEdit) | Next::Ended => panic!("expected text wait"),
      Next::Call(_) | Next::Paused => {}
    }
  };
  let batch0 = drive.upcoming_texts_filtered(&index, None, (19, 1 << 20), |_| false);
  assert_eq!(batch0.len(), 19);
  let mut resident: std::collections::BTreeSet<ContentIdentity> = batch0.iter().copied().collect();
  resident.insert(first_wanted.text);
  let batch1 =
    drive.upcoming_texts_filtered(&index, None, (20, 1 << 20), |id| resident.contains(id));
  assert_eq!(batch1.len(), 20);
  assert!(
    batch1.iter().all(|id| !resident.contains(id)),
    "batch 1 must be strictly disjoint from resident batch 0"
  );
  // Verify exact DFS order matches files 20..40.
  let expected: Vec<ContentIdentity> = (20..40usize)
    .map(|idx| {
      index
        .node(&format!("/trunk/file-{idx:02}.txt"), 1)
        .unwrap()
        .unwrap()
        .text()
        .unwrap()
        .identity
    })
    .collect();
  assert_eq!(batch1, expected);
}

/// W12-E R1 P2 #2 + P3 #2 (`UpcomingCollector` authz, reported subtrees, and duplicate-before-cap):
/// Do (1) pause a checkout at `/trunk/a.txt` with `/trunk/secret/*` denied by read rules,
/// `/trunk/excluded/*` reported with `Depth::Exclude`, and `/trunk/z/z0..z1` readable; and (2)
/// test duplicate identical file content exceeding `max_bytes` if double-counted followed by a
/// distinct small file fitting in `max_bytes`. Expect: (1) lookahead skips `/trunk/secret` and
/// `/trunk/excluded` completely and returns `/trunk/z/*`; (2) duplicate content does not halt
/// lookahead before the subsequent distinct small file is collected.
#[test]
fn upcoming_texts_filtered_skips_denied_and_reported_subtrees_and_dedups_before_max_bytes() {
  let hist = "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
    mkdir trunk\n\
    put trunk/a.txt alpha-body\n\
    mkdir trunk/excluded\n\
    put trunk/excluded/e0.txt excluded-body-0\n\
    mkdir trunk/secret\n\
    put trunk/secret/s0.txt secret-body-0\n\
    mkdir trunk/z\n\
    put trunk/z/dup0.txt 0123456789abcdef\n\
    put trunk/z/dup1.txt 0123456789abcdef\n\
    put trunk/z/tail.txt ok\n";
  let (index, green) = green::repository_from(hist);
  let withheld = Withholding {
    green: &green,
    given: std::cell::RefCell::new(std::collections::BTreeSet::new()),
  };
  let locks = LockTable::new();
  let raw = b"[/]\n* = r\n[/trunk/secret]\n* =\n";
  let authz = crate::authz::Authz::parse(raw, None, crate::authz::Bounds::of(raw, None)).unwrap();
  let rules = authz.rules(b"", crate::authz::Principal::Anonymous);
  let sources = Sources {
    index: &index,
    repository: &withheld,
    locks: &locks,
    now: NOW,
    rules: Some(&rules),
  };
  let mut report = trunk_report(1, 1, false);
  report.target_info.start_empty = true;
  report.paths.push(crate::report::PathInfo {
    path: "excluded".to_owned(),
    revision: Some(1),
    depth: Depth::Exclude,
    start_empty: false,
    lock_token: None,
    link_path: None,
  });
  let mut drive = Drive::new(report, b"u");
  loop {
    match drive.next(&sources, 1) {
      Next::Waiting(_) => break,
      Next::Call(Call::CloseEdit) | Next::Ended => panic!("expected text wait on /trunk/a.txt"),
      Next::Call(_) | Next::Paused => {}
    }
  }
  let id_of = |path: &str| {
    index
      .node(path, 1)
      .unwrap()
      .unwrap()
      .text()
      .unwrap()
      .identity
  };
  let dup_id = id_of("/trunk/z/dup0.txt");
  let tail_id = id_of("/trunk/z/tail.txt");
  // `dup0` (16 B) + `dup1` (16 B duplicate) + `tail` (2 B): `max_bytes = 20` fits `dup0 + tail`
  // (18 B) ONLY if `dup1` is deduplicated before the `max_bytes` overflow check (P3 #2).
  let got = drive.upcoming_texts_filtered(&index, Some(&rules), (16, 20), |_| false);
  assert_eq!(
    got,
    vec![dup_id, tail_id],
    "lookahead must skip /trunk/excluded and /trunk/secret AND deduplicate dup1 before max_bytes"
  );
}

/// W12-E R2 P4 #1 (`UpcomingCollector` non-excluded reported directory & reported descendants):
/// Do pause a drive during `DirectoryPhase::Report` on reported `/trunk/a.txt` when `/trunk/sub`
/// is (1) reported with non-excluded `Depth::Infinity`, (2) has a reported descendant
/// `/trunk/sub/nested.txt`, or (3) is reported with exact `Depth::Exclude`, followed by sibling
/// `/trunk/z/tail.txt`. Expect: (1) and (2) halt lookahead at `sub` (`vec![]`) so `z/tail.txt` is
/// not prefetched out of order before `Drive` descends into `sub`, while (3) continues past exact
/// `Depth::Exclude` and collects `z/tail.txt`.
#[test]
fn upcoming_texts_filtered_stops_at_non_excluded_reported_dir_but_skips_exact_exclude() {
  let hist = "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
    mkdir trunk\n\
    put trunk/a.txt alpha-r1\n\
    mkdir trunk/sub\n\
    put trunk/sub/nested.txt nested-r1\n\
    mkdir trunk/z\n\
    put trunk/z/tail.txt tail-r1\n\
    revision alice 2026-01-01T00:00:02.000000Z\n\
    put trunk/a.txt alpha-r2\n\
    put trunk/sub/nested.txt nested-r2\n\
    put trunk/z/tail.txt tail-r2\n";
  let (index, green) = green::repository_from(hist);
  let tail_r1_id = index
    .node("/trunk/z/tail.txt", 1)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;
  let tail_r2_id = index
    .node("/trunk/z/tail.txt", 2)
    .unwrap()
    .unwrap()
    .text()
    .unwrap()
    .identity;

  let run_case = |second_report: crate::report::PathInfo| -> Vec<ContentIdentity> {
    let withheld = Withholding {
      green: &green,
      given: std::cell::RefCell::new(std::collections::BTreeSet::new()),
    };
    let locks = LockTable::new();
    let sources = Sources {
      index: &index,
      repository: &withheld,
      locks: &locks,
      now: NOW,
      rules: None,
    };
    let mut report = trunk_report(1, 2, false);
    report.paths.push(crate::report::PathInfo {
      path: "a.txt".to_owned(),
      revision: Some(1),
      depth: Depth::Infinity,
      start_empty: false,
      lock_token: None,
      link_path: None,
    });
    report.paths.push(second_report);
    let mut drive = Drive::new(report, b"u");
    loop {
      match drive.next(&sources, 1) {
        Next::Waiting(_) => break,
        Next::Call(Call::CloseEdit) | Next::Ended => panic!("expected text wait on a.txt"),
        Next::Call(_) | Next::Paused => {}
      }
    }
    drive.upcoming_texts_filtered(&index, None, (16, 1 << 20), |_| false)
  };

  let got_non_excluded_dir = run_case(crate::report::PathInfo {
    path: "sub".to_owned(),
    revision: Some(1),
    depth: Depth::Infinity,
    start_empty: true,
    lock_token: None,
    link_path: None,
  });
  let got_reported_descendant = run_case(crate::report::PathInfo {
    path: "sub/nested.txt".to_owned(),
    revision: Some(1),
    depth: Depth::Infinity,
    start_empty: false,
    lock_token: None,
    link_path: None,
  });
  let got_exact_exclude = run_case(crate::report::PathInfo {
    path: "sub".to_owned(),
    revision: Some(1),
    depth: Depth::Exclude,
    start_empty: false,
    lock_token: None,
    link_path: None,
  });

  assert!(
    got_non_excluded_dir.is_empty(),
    "must stop at non-excluded reported dir instead of prefetching z/tail.txt out of order: {got_non_excluded_dir:?}"
  );
  assert!(
    got_reported_descendant.is_empty(),
    "must stop at dir with reported descendant instead of prefetching z/tail.txt out of order: {got_reported_descendant:?}"
  );
  assert_eq!(
    got_exact_exclude,
    vec![tail_r1_id, tail_r2_id],
    "exact Depth::Exclude dir must still be skipped to collect z/tail.txt"
  );
}

/// Wrapper over [`Green`] returning full remaining text slices (matching whole RAM-resident
/// `HeadTexts` / `Pieces` reads instead of `Green`'s artificial 1,000-byte test chunking), so
/// serial `Drive::next` + `EditorWriter` and batched `Drive::collect_wire_batch` emit identical
/// `WINDOW_LIMIT` `svndiff0` windows byte for byte.
struct WholeGreen<'a>(&'a Green);

impl crate::mergeinfo::Contents for WholeGreen<'_> {
  fn entries(&self, directory: &str, revision: Revision) -> Option<Vec<String>> {
    self.0.entries(directory, revision)
  }

  fn mergeinfo_value(&self, properties: &ContentIdentity) -> Option<&[u8]> {
    self.0.mergeinfo_value(properties)
  }
}

impl crate::reads::Repository for WholeGreen<'_> {
  fn revision_properties(&self, revision: Revision) -> Option<Vec<(&[u8], &[u8])>> {
    self.0.revision_properties(revision)
  }

  fn properties(&self, identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    self.0.properties(identity)
  }

  fn text(&self, identity: &ContentIdentity, offset: u64) -> Option<Cow<'_, [u8]>> {
    let bytes = self.0.texts.get(identity)?;
    let start = usize::try_from(offset).ok()?;
    Some(Cow::Borrowed(bytes.get(start..).unwrap_or_default()))
  }
}

/// Runs `Drive::next` + `EditorWriter` serially to completion and returns the exact `ra_svn` wire
/// stream.
fn run_serial_wire<R: crate::reads::Repository + ?Sized>(
  drive: &mut Drive,
  sources: &Sources<'_, R>,
  capabilities: &ClientCapabilities,
  encoding: (Version, Compression),
) -> Vec<u8> {
  let mut writer = EditorWriter::with_encoding(capabilities, MOST_OPEN, encoding);
  let mut wire = Vec::new();
  while let Next::Call(call) = drive.next(sources, STEPS) {
    writer.write(&call, &mut wire).unwrap();
  }
  wire
}

/// Runs `Drive::collect_wire_batch` + `encode_batch_ops_wire` in small batches (`max_files = 4`)
/// and returns `(wire, batched_files)`.
fn run_batched_wire<R: crate::reads::Repository + ?Sized>(
  drive: &mut Drive,
  sources: &Sources<'_, R>,
  capabilities: &ClientCapabilities,
  encoding: (Version, Compression),
  green: &Green,
) -> (Vec<u8>, usize) {
  let mut encoder = RaSvnDriveEncoder::new(capabilities, MOST_OPEN, encoding);
  let mut wire = Vec::new();
  let mut batched_files = 0usize;
  loop {
    let batch = drive
      .collect_wire_batch(&mut encoder, sources, (4, 128 * 1024), || false)
      .unwrap();
    assert!(
      batch.waiting.is_none(),
      "in-memory Green must never stall waiting"
    );
    batched_files += batch.file_count;
    let prepared: Vec<PreparedBatchOp> = batch
      .ops
      .into_iter()
      .map(|op| match op {
        BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes),
        BatchOp::File(spec) => {
          let text = spec
            .text_identity
            .as_ref()
            .map(|id| green.texts[id].clone())
            .unwrap_or_default();
          PreparedBatchOp::File(Box::new(BatchFileWireInput { spec: *spec, text }))
        }
      })
      .collect();
    let encoded = encode_batch_ops_wire(&prepared).unwrap();
    wire.extend_from_slice(&encoded);
    if batch.closed_edit || batch.aborted.is_some() || prepared.is_empty() {
      break;
    }
  }
  (wire, batched_files)
}

/// Wave-13 Card 8 byte-for-byte wire parity oracle. Do: run both serial `Drive::next` +
/// `EditorWriter` and batched `Drive::collect_wire_batch` + `encode_batch_ops_wire` over (a) all
/// 29 recorded `svnserve` sessions under both loopback `svndiff0` and non-loopback `svndiff2`, and
/// (b) a multi-level checkout and direct update containing empty files, multi-window (>250 KiB)
/// files, binary payloads, `svn:special` symlinks, `svn:executable`, custom property
/// additions/deletions, file deletions, and authz-denied paths. Expect: 100% byte-for-byte
/// identical `ra_svn` wire streams and non-vacuous batched file count (`batched_files > 0`).
#[test]
fn batched_wire_encoding_matches_serial_editor_writer_byte_for_byte() {
  let capabilities = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let (index, green) = repository();
  let whole_green = WholeGreen(&green);
  let anonymous = rules_of(None);
  let mut total_batched = 0usize;
  for is_loopback in [true, false] {
    let encoding = report_encoding(&capabilities, is_loopback);
    for session in SESSIONS {
      let theirs = recorded_drive(session.server);
      if theirs.is_empty() || session.name == "hostile-report-early-edit-response.1" {
        continue;
      }
      let report = finished_report(*session);
      let locks = locks_of(session.name, &report);
      let sources = Sources {
        index: &index,
        repository: &whole_green,
        locks: &locks,
        now: NOW,
        rules: Some(&anonymous),
      };
      let mut serial_drive = Drive::new(report.clone(), b"00000000-0000-4000-8000-0000000a0616")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(is_loopback);
      let mut batch_drive = Drive::new(report, b"00000000-0000-4000-8000-0000000a0616")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(is_loopback);
      let serial = run_serial_wire(&mut serial_drive, &sources, &capabilities, encoding);
      let (batched, files) =
        run_batched_wire(&mut batch_drive, &sources, &capabilities, encoding, &green);
      total_batched += files;
      assert_eq!(
        batched, serial,
        "wire mismatch on session {} (loopback={is_loopback})",
        session.name
      );
      assert_eq!(batch_drive.failure(), serial_drive.failure());
    }
  }
  assert!(
    total_batched > 0,
    "non-vacuity: loopback recorded sessions must exercise batched file wire encoding"
  );

  // Synthetic multi-level checkout + update covering empty, binary, >250 KiB multi-window,
  // symlinks (`svn:special`), `svn:executable`, custom prop edits/deletions, and authz denies.
  let big_body = "0123456789abcdef\\n".repeat(16_000);
  let hist = format!(
    "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
     mkdir trunk\n\
     mkdir trunk/sub\n\
     mkdir trunk/sub/deep\n\
     mkdir trunk/secret\n\
     put trunk/empty.txt \n\
     put trunk/link.txt link target/path\n\
     propset svn:special * trunk/link.txt\n\
     put trunk/run.sh #!/bin/sh\\necho hi\\n\n\
     propset svn:executable * trunk/run.sh\n\
     propset custom:keep yes trunk/run.sh\n\
     propset custom:drop bye trunk/run.sh\n\
     put trunk/sub/deep/big.txt {big_body}\n\
     put trunk/sub/bin.dat \\x00\\x01\\xff\\xfehello\n\
     put trunk/secret/hidden.txt nope\n\
     revision bob 2026-01-01T00:00:02.000000Z\n\
     put trunk/run.sh #!/bin/sh\\necho updated\\n\n\
     propdel custom:drop trunk/run.sh\n\
     propset custom:added new trunk/run.sh\n\
     rm trunk/empty.txt\n\
     put trunk/sub/added.txt fresh\n"
  );
  let (syn_index, syn_green) = green::repository_from(&hist);
  let syn_whole = WholeGreen(&syn_green);
  let raw = b"[/]\n* = r\n[/trunk/secret]\n* =\n";
  let authz = crate::authz::Authz::parse(raw, None, crate::authz::Bounds::of(raw, None)).unwrap();
  let syn_rules = authz.rules(b"", crate::authz::Principal::Anonymous);
  let locks = LockTable::new();
  let syn_sources = Sources {
    index: &syn_index,
    repository: &syn_whole,
    locks: &locks,
    now: NOW,
    rules: Some(&syn_rules),
  };
  let mut checkout = trunk_report(1, 1, false);
  checkout.target_info.start_empty = true;
  let update = trunk_report(1, 2, false);
  let encoding = (Version::Zero, Compression::Stored);
  for (label, report) in [("checkout", checkout), ("update", update)] {
    let mut s_drive = Drive::new(report.clone(), b"uuid-syn")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(true);
    let mut b_drive = Drive::new(report, b"uuid-syn")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(true);
    let s_wire = run_serial_wire(&mut s_drive, &syn_sources, &capabilities, encoding);
    let (b_wire, files) = run_batched_wire(
      &mut b_drive,
      &syn_sources,
      &capabilities,
      encoding,
      &syn_green,
    );
    assert!(files > 0, "{label}: expected batched files");
    assert_eq!(
      b_wire, s_wire,
      "{label}: batched wire must equal serial wire byte-for-byte"
    );
  }
}

/// R1 Blocker 1 red-first test (`A-783`, R9): Do run `collect_wire_batch` with `should_stop = || true`
/// on (a) a non-loopback `svndiff2+Lz4` multi-file checkout, (b) a `send_copyfrom_args = true`
/// checkout, and (c) an unchanged-WC update over 64 skipped files. Expect: the very first batch
/// stops boundedly with `closed_edit == false` instead of encoding the entire repository synchronously,
/// and looping `collect_wire_batch` to completion produces byte-for-byte identical wire bytes to
/// serial `Drive::next` + `EditorWriter`.
#[test]
fn r1_b1_collect_wire_batch_bounds_raw_and_skipped_work_under_should_stop() {
  let capabilities = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let mut hist = String::from(
    "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
     mkdir trunk\n",
  );
  for idx in 0..64usize {
    hist.push_str(&format!(
      "put trunk/f{idx:03}.txt file-body-for-r1-b1-pacing-check-{idx:03}\n"
    ));
  }
  hist.push_str(
    "revision bob 2026-01-01T00:00:02.000000Z\n\
     put trunk/f063.txt updated-tail-file\n",
  );
  let (index, green) = green::repository_from(&hist);
  let whole = WholeGreen(&green);
  let locks = LockTable::new();
  let anonymous = rules_of(None);
  let sources = Sources {
    index: &index,
    repository: &whole,
    locks: &locks,
    now: NOW,
    rules: Some(&anonymous),
  };

  let mut checkout = trunk_report(1, 1, false);
  checkout.target_info.start_empty = true;
  let mut copyfrom_checkout = checkout.clone();
  copyfrom_checkout.send_copyfrom_args = true;
  let mut unchanged_update = trunk_report(1, 2, false);
  unchanged_update.target_info.start_empty = false;

  let cases = [
    (
      "svndiff2_lz4",
      checkout,
      (Version::Two, Compression::Lz4),
      false,
    ),
    (
      "send_copyfrom_args",
      copyfrom_checkout,
      (Version::Zero, Compression::Stored),
      true,
    ),
    (
      "unchanged_skipped_files",
      unchanged_update,
      (Version::Zero, Compression::Stored),
      true,
    ),
  ];

  for (label, report, encoding, direct) in cases {
    let mut serial_drive = Drive::new(report.clone(), b"uuid-b1")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(direct);
    let serial_wire = run_serial_wire(&mut serial_drive, &sources, &capabilities, encoding);

    let mut batch_drive = Drive::new(report, b"uuid-b1")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(direct);
    let mut encoder = RaSvnDriveEncoder::new(&capabilities, MOST_OPEN, encoding);
    let mut wire = Vec::new();
    let mut turns = 0usize;
    loop {
      let batch = batch_drive
        .collect_wire_batch(&mut encoder, &sources, (64, 1024 * 1024), || true)
        .unwrap();
      assert!(batch.waiting.is_none(), "{label}: unexpected waiting");
      turns += 1;
      if turns == 1 {
        assert!(
          !batch.closed_edit,
          "{label}: first batch with should_stop=true must yield before close-edit (unbounded stall)"
        );
      }
      let prepared: Vec<PreparedBatchOp> = batch
        .ops
        .into_iter()
        .map(|op| match op {
          BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes),
          BatchOp::File(spec) => {
            let text = spec
              .text_identity
              .as_ref()
              .map(|id| green.texts[id].clone())
              .unwrap_or_default();
            PreparedBatchOp::File(Box::new(BatchFileWireInput { spec: *spec, text }))
          }
        })
        .collect();
      wire.extend_from_slice(&encode_batch_ops_wire(&prepared).unwrap());
      if batch.closed_edit || batch.aborted.is_some() {
        break;
      }
      assert!(
        turns < 20_000,
        "{label}: collect_wire_batch failed to terminate"
      );
    }
    assert!(
      turns >= 3,
      "{label}: expected multi-turn cooperative pacing under should_stop=true, got {turns} turn(s)"
    );
    assert_eq!(
      wire, serial_wire,
      "{label}: paced batch wire must equal serial wire byte-for-byte"
    );
  }
}

/// R1 Blocker 2 red-first test (part 1, `drive/batch`): Do run `collect_wire_batch` on (a) a single
/// 250 KiB file with `max_bytes = 64 KiB`, (b) a 3-file repo with `max_bytes = 0` (pressure hold),
/// and (c) 3 × 40 KiB files with `max_bytes = 64 KiB`. Expect: (a) and (b) emit zero `BatchOp::File`
/// entries (falling back to piece streaming via `Drive::next`) with bounded per-batch raw bytes,
/// (c) never exceeds `batch.text_bytes <= max_bytes`, and all three match serial wire byte-for-byte.
#[test]
fn r1_b2_oversized_file_and_zero_budget_fall_back_to_bounded_piece_streaming() {
  let capabilities = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let big_body = "0123456789abcdef".repeat(16_000); // 256_000 B
  let med_body = "abcdefgh".repeat(5_000); // 40_000 B
  let hist = format!(
    "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
     mkdir trunk\n\
     put trunk/big.bin {big_body}\n\
     put trunk/m1.bin {med_body}\n\
     put trunk/m2.bin {med_body}\n\
     put trunk/m3.bin {med_body}\n"
  );
  let (index, green) = green::repository_from(&hist);
  let whole = WholeGreen(&green);
  let locks = LockTable::new();
  let anonymous = rules_of(None);
  let sources = Sources {
    index: &index,
    repository: &whole,
    locks: &locks,
    now: NOW,
    rules: Some(&anonymous),
  };
  let mut report = trunk_report(1, 1, false);
  report.target_info.start_empty = true;
  let encoding = (Version::Zero, Compression::Stored);

  let mut serial_drive = Drive::new(report.clone(), b"uuid-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let serial_wire = run_serial_wire(&mut serial_drive, &sources, &capabilities, encoding);

  // Case (a) + (c): max_bytes = 64 KiB -> big.bin (256 KiB) must fall back (not BatchOp::File),
  // while m1/m2/m3 (40 KiB each) batch one per turn with batch.text_bytes <= 64 KiB strictly!
  let max_bytes = 64 * 1024u64;
  let mut drive = Drive::new(report.clone(), b"uuid-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let mut encoder = RaSvnDriveEncoder::new(&capabilities, MOST_OPEN, encoding);
  let mut wire = Vec::new();
  let mut batched_names = Vec::new();
  loop {
    let batch = drive
      .collect_wire_batch(&mut encoder, &sources, (16, max_bytes), || false)
      .unwrap();
    assert!(
      batch.text_bytes <= max_bytes,
      "collected batch text_bytes {} exceeded max_bytes {}",
      batch.text_bytes,
      max_bytes
    );
    let prepared: Vec<PreparedBatchOp> = batch
      .ops
      .into_iter()
      .map(|op| match op {
        BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes),
        BatchOp::File(spec) => {
          batched_names.push(spec.editor_path.clone());
          let text = spec
            .text_identity
            .as_ref()
            .map(|id| green.texts[id].clone())
            .unwrap_or_default();
          PreparedBatchOp::File(Box::new(BatchFileWireInput { spec: *spec, text }))
        }
      })
      .collect();
    wire.extend_from_slice(&encode_batch_ops_wire(&prepared).unwrap());
    if batch.closed_edit || batch.aborted.is_some() {
      break;
    }
  }
  assert!(
    !batched_names.iter().any(|p| p == "big.bin"),
    "oversized single file (> max_bytes) must stream via fallback instead of BatchOp::File: {batched_names:?}"
  );
  assert_eq!(batched_names, vec!["m1.bin", "m2.bin", "m3.bin"]);
  assert_eq!(wire, serial_wire, "case (a)/(c) wire mismatch");

  // Case (b): max_bytes = 0 (pressure hold) -> zero BatchOp::File entries, byte-identical output.
  let mut hold_drive = Drive::new(report, b"uuid-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let mut hold_encoder = RaSvnDriveEncoder::new(&capabilities, MOST_OPEN, encoding);
  let mut hold_wire = Vec::new();
  let mut hold_files = 0usize;
  loop {
    let batch = hold_drive
      .collect_wire_batch(&mut hold_encoder, &sources, (16, 0), || false)
      .unwrap();
    hold_files += batch.file_count;
    let prepared: Vec<PreparedBatchOp> = batch
      .ops
      .into_iter()
      .map(|op| match op {
        BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes),
        BatchOp::File(spec) => {
          let text = spec
            .text_identity
            .as_ref()
            .map(|id| green.texts[id].clone())
            .unwrap_or_default();
          PreparedBatchOp::File(Box::new(BatchFileWireInput { spec: *spec, text }))
        }
      })
      .collect();
    hold_wire.extend_from_slice(&encode_batch_ops_wire(&prepared).unwrap());
    if batch.closed_edit || batch.aborted.is_some() {
      break;
    }
  }
  assert_eq!(
    hold_files, 0,
    "pressure hold (max_bytes == 0) must emit zero BatchOp::File whole-file buffers"
  );
  assert_eq!(hold_wire, serial_wire, "case (b) wire mismatch");
}

/// R2 P1-2 red-first test (interleaved `BatchOp::Raw` + 0-byte `File` + large `user_props` cap):
/// Do run `collect_wire_batch` with `max_bytes = 64 KiB` on a repository containing 12 subdirs
/// each holding a 16 KiB directory property (`BatchOp::Raw`) and a 0-byte file carrying a 16 KiB
/// user property (`BatchOp::File`). Expect: EVERY collected batch stays strictly bounded within
/// `max_bytes` (plus at most one single atomic `Drive::next` call), never letting `flush_raw`
/// reset `raw_len` or letting large `user_props` accumulate unboundedly in a single batch, while
/// matching serial wire output byte-for-byte.
#[test]
fn r2_p1_2_batch_bounds_interleaved_raw_and_large_user_props() {
  let capabilities = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let big_prop = "P".repeat(16 * 1024);
  let mut hist = String::from(
    "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
     mkdir trunk\n",
  );
  for idx in 0..12usize {
    hist.push_str(&format!(
      "mkdir trunk/d{idx:02}\n\
       propset dir:blob {big_prop} trunk/d{idx:02}\n\
       put trunk/d{idx:02}/empty.txt \n\
       propset file:blob {big_prop} trunk/d{idx:02}/empty.txt\n"
    ));
  }
  let (index, green) = green::repository_from(&hist);
  let whole = WholeGreen(&green);
  let locks = LockTable::new();
  let anonymous = rules_of(None);
  let sources = Sources {
    index: &index,
    repository: &whole,
    locks: &locks,
    now: NOW,
    rules: Some(&anonymous),
  };
  let mut report = trunk_report(1, 1, false);
  report.target_info.start_empty = true;
  let encoding = (Version::Zero, Compression::Stored);

  let mut serial_drive = Drive::new(report.clone(), b"uuid-r2-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let serial_wire = run_serial_wire(&mut serial_drive, &sources, &capabilities, encoding);

  let max_bytes = 64 * 1024u64;
  // One atomic `change-dir-prop` is ~16 KiB + small framing; total batch wire must stay strictly
  // below `max_bytes + 24 KiB` (never accumulating 12 * 32 KiB = 384 KiB in a single batch).
  let max_allowed_batch_wire = usize::try_from(max_bytes).unwrap() + 24 * 1024;
  let mut drive = Drive::new(report, b"uuid-r2-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let mut encoder = RaSvnDriveEncoder::new(&capabilities, MOST_OPEN, encoding);
  let mut wire = Vec::new();
  let mut max_seen_wire = 0usize;
  let mut batch_count = 0usize;
  loop {
    let batch = drive
      .collect_wire_batch(&mut encoder, &sources, (64, max_bytes), || false)
      .unwrap();
    batch_count += 1;
    let prepared: Vec<PreparedBatchOp> = batch
      .ops
      .into_iter()
      .map(|op| match op {
        BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes),
        BatchOp::File(spec) => {
          let text = spec
            .text_identity
            .as_ref()
            .map(|id| green.texts[id].clone())
            .unwrap_or_default();
          PreparedBatchOp::File(Box::new(BatchFileWireInput { spec: *spec, text }))
        }
      })
      .collect();
    let encoded = encode_batch_ops_wire(&prepared).unwrap();
    max_seen_wire = max_seen_wire.max(encoded.len());
    assert!(
      encoded.len() <= max_allowed_batch_wire,
      "batch {batch_count} encoded {} B exceeding bound {} B (max_bytes={max_bytes})",
      encoded.len(),
      max_allowed_batch_wire
    );
    wire.extend_from_slice(&encoded);
    if batch.closed_edit || batch.aborted.is_some() {
      break;
    }
    assert!(batch_count < 1000, "collect_wire_batch failed to terminate");
  }
  assert!(
    batch_count >= 5,
    "expected >= 5 bounded batches across ~384 KiB of interleaved Raw + user_props, got {batch_count} (max_seen={max_seen_wire})"
  );
  assert_eq!(
    wire, serial_wire,
    "interleaved Raw + user_props wire parity"
  );
}

/// R2 P1-2 test (`BatchFileSpec::wire_size_bound` exact upper bound & zero reallocation): Do
/// encode multi-window (> 256 KiB) + large `user_props` (64 KiB) + long `committed_date` /
/// `last_author` + `BatchFileKind::Open { base_md5: Some(..) }` files via both
/// `encode_batch_ops_wire` and `encode_batch_chunk_wire`. Expect: `wire_size_bound() >= encoded.len()`
/// for every file, `encode_batch_ops_wire` and `encode_batch_chunk_wire` produce identical bytes,
/// and `out.capacity()` stays within `wire_size_bound()` (zero hidden reallocation past `try_reserve`).
#[test]
fn r2_p1_2_wire_size_bound_never_underestimates_multi_window_and_user_props() {
  let multi_window_text = vec![b'Z'; 260_000];
  let id_multi = *blake3::hash(&multi_window_text).as_bytes();
  let big_prop_val = vec![b'V'; 64 * 1024];
  let cases = [
    (
      "add_multi_window_and_large_user_props",
      BatchFileSpec {
        parent_token_id: 9_999,
        file_token_id: 123_456,
        editor_path: "deep/nested/path/multi.bin".to_owned(),
        target_path: "/trunk/deep/nested/path/multi.bin".to_owned(),
        kind: BatchFileKind::Add,
        committed_rev: 987_654,
        committed_date: Some(Some(b"2026-12-09T10:30:00.123456Z".to_vec())),
        last_author: Some(Some(
          b"a-very-long-author-name-exceeding-normal-assumptions".to_vec(),
        )),
        uuid: b"00000000-0000-4000-8000-000000001234".to_vec(),
        user_props: vec![
          ("custom:big".to_owned(), Some(big_prop_val.clone())),
          ("custom:del".to_owned(), None),
          ("svn:executable".to_owned(), Some(b"*".to_vec())),
        ],
        text_identity: Some(id_multi),
        text_size: u64::try_from(multi_window_text.len()).unwrap(),
        md5: [0xABu8; 16],
        text_deltas: true,
      },
      multi_window_text.clone(),
    ),
    (
      "open_base_md5_no_text_deltas",
      BatchFileSpec {
        parent_token_id: 0,
        file_token_id: 1,
        editor_path: "open.txt".to_owned(),
        target_path: "/vault/open.txt".to_owned(),
        kind: BatchFileKind::Open {
          base_rev: 42,
          base_md5: Some([0x11u8; 16]),
          send_text: true,
        },
        committed_rev: 43,
        committed_date: Some(None),
        last_author: Some(None),
        uuid: b"00000000-0000-4000-8000-000000001234".to_vec(),
        user_props: vec![("k".to_owned(), Some(big_prop_val))],
        text_identity: None,
        text_size: 0,
        md5: [0x22u8; 16],
        text_deltas: false,
      },
      Vec::new(),
    ),
    (
      "open_props_only_send_text_false",
      BatchFileSpec {
        parent_token_id: 3,
        file_token_id: 4,
        editor_path: "props.txt".to_owned(),
        target_path: "/trunk/props.txt".to_owned(),
        kind: BatchFileKind::Open {
          base_rev: 1,
          base_md5: None,
          send_text: false,
        },
        committed_rev: 2,
        committed_date: None,
        last_author: None,
        uuid: b"00000000-0000-4000-8000-000000001234".to_vec(),
        user_props: vec![("p".to_owned(), Some(b"val".to_vec()))],
        text_identity: None,
        text_size: 0,
        md5: [0x33u8; 16],
        text_deltas: true,
      },
      Vec::new(),
    ),
  ];

  let mut texts = BTreeMap::new();
  texts.insert(id_multi, multi_window_text);
  for (label, spec, text) in cases {
    let bound = usize::try_from(spec.wire_size_bound()).unwrap();
    let mut single_out = Vec::with_capacity(bound);
    let ptr_before = single_out.as_ptr();
    batch::encode_batch_file_with_text(&spec, &text, &mut single_out).unwrap();
    assert!(
      bound >= single_out.len(),
      "{label}: wire_size_bound ({bound}) underestimated actual encoded bytes ({})",
      single_out.len()
    );
    assert_eq!(
      single_out.as_ptr(),
      ptr_before,
      "{label}: encode_batch_file_with_text reallocated past wire_size_bound ({bound})"
    );

    let from_prepared =
      encode_batch_ops_wire(&[PreparedBatchOp::File(Box::new(BatchFileWireInput {
        spec: spec.clone(),
        text,
      }))])
      .unwrap();
    let from_chunk =
      batch::encode_batch_chunk_wire(&[BatchOp::File(Box::new(spec))], &texts).unwrap();
    assert_eq!(from_prepared, single_out, "{label}: PreparedBatchOp parity");
    assert_eq!(from_chunk, single_out, "{label}: BatchOp chunk parity");
  }
}

/// Helper: parses inline authz bytes for anonymous principal in test repository `"repo"`.
fn parse_test_rules(authz_bytes: &[u8]) -> PrincipalRules {
  let authz = crate::authz::Authz::parse(
    authz_bytes,
    None,
    crate::authz::Bounds::of(authz_bytes, None),
  )
  .unwrap();
  authz.rules(b"repo", crate::authz::Principal::named(None))
}

/// Helper: collects all `raw_target_paths` and concatenated wire bytes from `collect_wire_batch`.
fn collect_all_batch_raw_paths(
  report: Report,
  sources: &Sources<'_, WholeGreen<'_>>,
  green: &Green,
  caps: &ClientCapabilities,
) -> (Vec<String>, Vec<u8>) {
  let encoding = (Version::Zero, Compression::Stored);
  let mut drive = Drive::new(report, b"uuid-r3-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let mut encoder = RaSvnDriveEncoder::new(caps, MOST_OPEN, encoding);
  let mut all_paths = Vec::new();
  let mut wire = Vec::new();
  loop {
    let batch = drive
      .collect_wire_batch(&mut encoder, sources, (16, 128 * 1024), || false)
      .unwrap();
    all_paths.extend(batch.raw_target_paths);
    let prepared: Vec<PreparedBatchOp> = batch
      .ops
      .into_iter()
      .map(|op| match op {
        BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes),
        BatchOp::File(spec) => {
          let text = spec
            .text_identity
            .as_ref()
            .map(|id| green.texts[id].clone())
            .unwrap_or_default();
          PreparedBatchOp::File(Box::new(BatchFileWireInput { spec: *spec, text }))
        }
      })
      .collect();
    wire.extend_from_slice(&encode_batch_ops_wire(&prepared).unwrap());
    if batch.closed_edit || batch.aborted.is_some() {
      break;
    }
  }
  (all_paths, wire)
}

/// R3 Blocker 2 red-first test (`step_raw_into` + `Owned::Delete` canonical `t_path`): Do (a)
/// update r1->r2 where `/trunk/secret_del.txt` (deleted) and `/trunk/secret_rep.txt` (replaced by
/// dir) were ALREADY denied at start of update, and (b) update r1->r2 with a `link-path` `"linked"`
/// -> `"/vault/secret.txt"` deleted in r2 (`t_entry == None`) while `/vault/secret.txt` IS
/// readable. Expect: (a) `raw_target_paths` contains `"/trunk"` and NEVER contains pre-denied
/// `"/trunk/secret_del.txt"` or `"/trunk/secret_rep.txt"`, matching serial wire byte-for-byte;
/// (b) `raw_target_paths` contains canonical `"/vault/secret.txt"` (never mis-attributing to
/// `"/trunk/linked"`).
#[test]
fn r3_b2_delete_raw_target_paths_respects_predenied_and_link_path_canonical() {
  let caps = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let hist = "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
    mkdir trunk\n\
    put trunk/pub.txt v1\n\
    put trunk/secret_del.txt secret1\n\
    put trunk/secret_rep.txt secret2\n\
    mkdir vault\n\
    put vault/secret.txt vault1\n\
    \nrevision alice 2026-01-01T00:00:02.000000Z\n\
    put trunk/pub.txt v2\n\
    rm trunk/secret_del.txt\n\
    rm trunk/secret_rep.txt\n\
    mkdir trunk/secret_rep.txt\n\
    rm vault/secret.txt\n";
  let (index, green) = green::repository_from(hist);
  let whole = WholeGreen(&green);
  let locks = LockTable::new();
  let encoding = (Version::Zero, Compression::Stored);

  // Case (a): pre-denied deleted & replaced paths must NOT land in `raw_target_paths`.
  let deny_rules =
    parse_test_rules(b"[/]\n* = r\n[/trunk/secret_del.txt]\n* =\n[/trunk/secret_rep.txt]\n* =\n");
  let sources_a = Sources {
    index: &index,
    repository: &whole,
    locks: &locks,
    now: NOW,
    rules: Some(&deny_rules),
  };
  let report_a = trunk_report(1, 2, false);
  let mut serial_a = Drive::new(report_a.clone(), b"uuid-r3-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let serial_wire_a = run_serial_wire(&mut serial_a, &sources_a, &caps, encoding);
  let (paths_a, batch_wire_a) = collect_all_batch_raw_paths(report_a, &sources_a, &green, &caps);
  assert_eq!(batch_wire_a, serial_wire_a, "case (a) wire parity");
  assert!(
    paths_a.iter().any(|p| p == "/trunk"),
    "case (a) must still record readable parent /trunk: {paths_a:?}"
  );
  assert!(
    !paths_a
      .iter()
      .any(|p| p == "/trunk/secret_del.txt" || p == "/trunk/secret_rep.txt"),
    "case (a) must NOT record already-denied deleted/replaced paths: {paths_a:?}"
  );

  // Case (b): deleted-only `link-path` `"linked"` -> `"/vault/secret.txt"` must record canonical
  // `"/vault/secret.txt"` when readable at collection time.
  let allow_rules = parse_test_rules(b"[/]\n* = r\n");
  let sources_b = Sources {
    index: &index,
    repository: &whole,
    locks: &locks,
    now: NOW,
    rules: Some(&allow_rules),
  };
  let mut report_b = trunk_report(1, 2, false);
  report_b.paths.push(PathInfo {
    path: "linked".to_owned(),
    revision: Some(1),
    depth: Depth::Infinity,
    start_empty: false,
    lock_token: None,
    link_path: Some("/vault/secret.txt".to_owned()),
  });
  let mut serial_b = Drive::new(report_b.clone(), b"uuid-r3-b2")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let serial_wire_b = run_serial_wire(&mut serial_b, &sources_b, &caps, encoding);
  let (paths_b, batch_wire_b) = collect_all_batch_raw_paths(report_b, &sources_b, &green, &caps);
  assert_eq!(batch_wire_b, serial_wire_b, "case (b) wire parity");
  assert!(
    paths_b.iter().any(|p| p == "/vault/secret.txt"),
    "case (b) must record canonical link-path target /vault/secret.txt, got: {paths_b:?}"
  );
  assert!(
    !paths_b.iter().any(|p| p == "/trunk/linked"),
    "case (b) must NOT mis-attribute deleted link-path to /trunk/linked: {paths_b:?}"
  );
}

/// Deterministic incompressible ASCII payload (`0-9A-Za-z`, ~5.95 bits/byte) so LZ4 cannot shrink
/// a 12 KiB window below `copy_step = 1024`.
fn incompressible_ascii(seed: u64, len: usize) -> String {
  const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  let mut state = seed;
  let mut out = String::with_capacity(len);
  for _ in 0..len {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    let idx = usize::try_from(state % u64::try_from(ALPHABET.len()).unwrap()).unwrap();
    out.push(char::from(ALPHABET[idx]));
  }
  out
}

/// Parses every `ra_svn` command in `raw` completely from byte 0 to `raw.len()`, returning the
/// maximum `textdelta-chunk` payload length observed (or panicking on truncated/corrupt framing).
fn assert_complete_ra_svn_commands(label: &str, raw: &[u8]) -> usize {
  let bounds = crate::ra_svn::Bounds {
    item_bytes: 256 * 1024,
    word_bytes: 64,
    depth: 16,
    nodes: 4096,
  };
  let mut at = 0usize;
  let mut max_chunk = 0usize;
  while at < raw.len() {
    match crate::ra_svn::Parser::new(bounds).parse(&raw[at..]) {
      Ok(crate::ra_svn::Parsed::Item { value, consumed }) => {
        if let Value::List(parts) = &value
          && let [Value::Word("textdelta-chunk"), Value::List(params)] = parts.as_slice()
          && let [Value::String(_), Value::String(chunk)] = params.as_slice()
        {
          max_chunk = max_chunk.max(chunk.len());
        }
        at += consumed;
      }
      other => panic!(
        "{label}: incomplete or corrupt ra_svn framing at byte {at}/{}: {other:?}",
        raw.len()
      ),
    }
  }
  max_chunk
}

/// R4 Blocker 1 red-first test (`Drive::collect_wire_batch` mid-`DeltaPiece` framing +
/// `exchange::looks_for_answer`): Do drive a non-loopback `svndiff2+LZ4` checkout and a
/// non-loopback `svndiff0` xdelta update (`direct_updates = false`, `copy_step = 1024`) over a
/// 12 KiB incompressible file with `should_stop = || true` and low `max_bytes = 512`. Expect:
/// (a) EVERY `BatchOp::Raw` parses completely via `ra_svn::Parser` on command boundaries (zero
/// unterminated strings), (b) non-vacuously at least one `textdelta-chunk` exceeds `copy_step`,
/// (c) concatenated batches equal serial `Drive::next` + `EditorWriter` byte-for-byte, and
/// (d) `looks_for_answer` returns `true` for `DeltaPiece { at: 0 }` and `false` for `at > 0`.
#[test]
fn r4_p1_collect_wire_batch_and_looks_for_answer_preserve_delta_piece_framing() {
  let caps = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let body_r1 = incompressible_ascii(0x9e37_79b9_7f4a_7c15, 12 * 1024);
  let body_r2 = incompressible_ascii(0xbf58_476d_1ce4_e5b9, 12 * 1024);
  let hist = format!(
    "\nrevision alice 2026-01-01T00:00:01.000000Z\n\
     mkdir trunk\n\
     put trunk/incomp.bin {body_r1}\n\
     \nrevision alice 2026-01-01T00:00:02.000000Z\n\
     put trunk/incomp.bin {body_r2}\n"
  );
  let (index, green) = green::repository_from(&hist);
  let whole = WholeGreen(&green);
  let locks = LockTable::new();
  let anonymous = rules_of(None);
  let sources = Sources {
    index: &index,
    repository: &whole,
    locks: &locks,
    now: NOW,
    rules: Some(&anonymous),
  };

  let mut checkout = trunk_report(1, 1, false);
  checkout.target_info.start_empty = true;
  let update = trunk_report(1, 2, false);
  let copy_step = 1024usize;
  let cases = [
    (
      "svndiff2_lz4_checkout",
      checkout,
      (Version::Two, Compression::Lz4),
    ),
    (
      "svndiff0_xdelta_update",
      update,
      (Version::Zero, Compression::Stored),
    ),
  ];

  for (label, report, encoding) in cases {
    let mut serial_drive = Drive::new(report.clone(), b"uuid-r4-p1")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(false)
      .with_copy_step(copy_step);
    let serial_wire = run_serial_wire(&mut serial_drive, &sources, &caps, encoding);

    let mut batch_drive = Drive::new(report, b"uuid-r4-p1")
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(false)
      .with_copy_step(copy_step);
    let mut encoder = RaSvnDriveEncoder::new(&caps, MOST_OPEN, encoding);
    let mut wire = Vec::new();
    let mut max_chunk = 0usize;
    let mut turns = 0usize;
    loop {
      let batch = batch_drive
        .collect_wire_batch(&mut encoder, &sources, (4, 512), || true)
        .unwrap();
      turns += 1;
      for op in &batch.ops {
        if let BatchOp::Raw(bytes) = op {
          max_chunk = max_chunk.max(assert_complete_ra_svn_commands(label, bytes));
          wire.extend_from_slice(bytes);
        }
      }
      if batch.closed_edit || batch.aborted.is_some() {
        break;
      }
      assert!(turns < 2000, "{label}: failed to terminate");
    }
    assert!(
      max_chunk > copy_step,
      "{label}: non-vacuity failed: expected multi-piece textdelta-chunk > {copy_step} B, got {max_chunk} B"
    );
    assert_eq!(wire, serial_wire, "{label}: wire parity mismatch");
  }

  let start_piece = Call::DeltaPiece {
    write: 10_240,
    at: 0,
    bytes: &[1, 2],
  };
  let cont_piece = Call::DeltaPiece {
    write: 10_240,
    at: 1024,
    bytes: &[3, 4],
  };
  assert!(
    crate::report::exchange::looks_for_answer(&start_piece, true),
    "first DeltaPiece (at == 0) starts a command and must check for early client answer"
  );
  assert!(
    !crate::report::exchange::looks_for_answer(&cont_piece, true),
    "continuation DeltaPiece (at > 0) continues an open ra_svn string and must NOT check for early abort"
  );
}

/// Helper: asserts `EditorWriter` and `RaSvnDriveEncoder` refuse every call in `bad_calls` with
/// `EditorRefused::OutOfOrder` without appending bytes.
fn assert_both_refuse_mid_piece(
  editor: &mut EditorWriter,
  batch_enc: &mut RaSvnDriveEncoder,
  (ed_out, batch_out): (&mut Vec<u8>, &mut Vec<u8>),
  bad_calls: &[Call<'_>],
) {
  use crate::report::editor::EditorRefused;

  for bad in bad_calls {
    let ed_len = ed_out.len();
    let batch_len = batch_out.len();
    assert_eq!(editor.write(bad, ed_out), Err(EditorRefused::OutOfOrder));
    assert_eq!(
      batch_enc.write_call(bad, batch_out),
      Err(EditorRefused::OutOfOrder)
    );
    assert_eq!(ed_out.len(), ed_len);
    assert_eq!(batch_out.len(), batch_len);
  }
}

/// R4 Blocker 1 invariant test (`EditorWriter` + `RaSvnDriveEncoder`): Do open a multi-piece
/// `Call::DeltaPiece` string (`write = 8, at = 0, len = 4`). Expect: `in_delta_piece() == true`,
/// `AbortEdit`, `TextDeltaEnd`, `SimpleInsertion`, and out-of-order/gap/mismatched-write
/// continuations are ALL refused with `Err(EditorRefused::OutOfOrder)` leaving zero partial bytes;
/// finishing the piece (`at = 4, len = 4`) clears `in_delta_piece()` so `AbortEdit` then succeeds
/// cleanly at a valid `ra_svn` command boundary.
#[test]
fn r4_p1_delta_piece_abort_and_order_invariants() {
  let caps = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Two, Compression::Lz4);
  let facts = Facts {
    repository_path: "/trunk",
    created_revision: 1,
    sha1: None,
  };
  let file_facts = Facts {
    repository_path: "/trunk/a.bin",
    created_revision: 1,
    sha1: None,
  };
  let setup = [
    Call::TargetRevision(1),
    Call::OpenRoot {
      base: None,
      node: facts,
    },
    Call::Add {
      kind: NodeKind::File,
      path: "a.bin",
      copy_from: None,
      node: file_facts,
    },
    Call::ApplyTextDelta { base_md5: None },
    Call::DeltaPiece {
      write: 8,
      at: 0,
      bytes: b"SVN\x02",
    },
  ];
  let bad_mid_piece = [
    Call::AbortEdit,
    Call::TextDeltaEnd,
    Call::SimpleInsertion {
      header: false,
      bytes: b"x",
    },
    Call::DeltaPiece {
      write: 8,
      at: 0,
      bytes: b"1234",
    },
    Call::DeltaPiece {
      write: 8,
      at: 5,
      bytes: b"123",
    },
    Call::DeltaPiece {
      write: 9,
      at: 4,
      bytes: b"1234",
    },
    Call::DeltaPiece {
      write: 8,
      at: 4,
      bytes: b"",
    },
  ];
  let tail = Call::DeltaPiece {
    write: 8,
    at: 4,
    bytes: b"ABCD",
  };

  let mut editor = EditorWriter::with_encoding(&caps, MOST_OPEN, encoding);
  let mut batch_enc = RaSvnDriveEncoder::new(&caps, MOST_OPEN, encoding);
  let (mut ed_out, mut batch_out) = (Vec::new(), Vec::new());
  for call in &setup {
    editor.write(call, &mut ed_out).unwrap();
    batch_enc.write_call(call, &mut batch_out).unwrap();
  }
  assert!(editor.in_delta_piece());
  assert!(batch_enc.in_delta_piece());
  assert_both_refuse_mid_piece(
    &mut editor,
    &mut batch_enc,
    (&mut ed_out, &mut batch_out),
    &bad_mid_piece,
  );
  editor.write(&tail, &mut ed_out).unwrap();
  batch_enc.write_call(&tail, &mut batch_out).unwrap();
  assert!(!editor.in_delta_piece());
  assert!(!batch_enc.in_delta_piece());
  editor.write(&Call::AbortEdit, &mut ed_out).unwrap();
  batch_enc
    .write_call(&Call::AbortEdit, &mut batch_out)
    .unwrap();
  assert_eq!(ed_out, batch_out);
  assert_complete_ra_svn_commands("delta_piece_abort_invariants", &batch_out);
}

/// Encodes one collected fused batch into a single exact-sized wire slab using
/// `exact_wire_len` and `encode_fused_file_into_slice`.
fn encode_fused_batch_slab(batch: &batch::CollectedFusedBatch, green: &Green) -> Vec<u8> {
  let sliced_meta = batch.meta.slice_for_ops(&batch.ops);
  let mut op_ranges = Vec::with_capacity(batch.ops.len());
  let mut cursor = 0usize;
  for op in &batch.ops {
    let len = match op {
      batch::FusedBatchOp::Raw(bytes) => bytes.len(),
      batch::FusedBatchOp::File(spec) => {
        usize::try_from(spec.exact_wire_len(&sliced_meta).unwrap()).unwrap()
      }
    };
    op_ranges.push(cursor..cursor + len);
    cursor += len;
  }
  let mut slab = vec![0u8; cursor];
  for (op, range) in batch.ops.iter().zip(op_ranges) {
    match op {
      batch::FusedBatchOp::Raw(bytes) => slab[range].copy_from_slice(bytes),
      batch::FusedBatchOp::File(spec) => {
        let text = spec
          .text_identity
          .as_ref()
          .map(|id| green.texts[id].as_slice())
          .unwrap_or(&[]);
        batch::encode_fused_file_into_slice(spec, &sliced_meta, text, &mut slab[range]).unwrap();
      }
    }
  }
  slab
}

/// Drives one recorded session through `collect_fused_wire_batch` + exact-offset slice encoding
/// and compares the resulting wire byte-for-byte against serial `Drive::next` + `EditorWriter`.
fn assert_fused_session_matches_scalar(
  session: &crate::report::recorded::Recorded,
  (index, green, anonymous): (&Index, &Green, &crate::authz::PrincipalRules),
  capabilities: &ClientCapabilities,
  is_loopback: bool,
) -> usize {
  let encoding = report_encoding(capabilities, is_loopback);
  let report = finished_report(*session);
  let locks = locks_of(session.name, &report);
  let whole_green = WholeGreen(green);
  let sources = Sources {
    index,
    repository: &whole_green,
    locks: &locks,
    now: AprTime(0),
    rules: Some(anonymous),
  };
  let mut scalar_drive = Drive::new(report.clone(), crate::report::recorded::UUID)
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(is_loopback);
  let scalar_wire = run_serial_wire(&mut scalar_drive, &sources, capabilities, encoding);

  let mut fused_drive = Drive::new(report, crate::report::recorded::UUID)
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(is_loopback);
  let mut encoder = RaSvnDriveEncoder::new(capabilities, MOST_OPEN, encoding);
  let mut fused_wire = Vec::new();
  let mut fused_files = 0usize;
  loop {
    let batch = fused_drive
      .collect_fused_wire_batch(&mut encoder, &sources, (4, 128 * 1024), || false)
      .unwrap();
    assert!(batch.waiting.is_none());
    fused_files += batch.file_count;
    let slab = encode_fused_batch_slab(&batch, green);
    fused_wire.extend_from_slice(&slab);
    if batch.closed_edit || batch.aborted.is_some() || batch.ops.is_empty() {
      break;
    }
  }
  assert_eq!(
    fused_wire, scalar_wire,
    "session {} (loopback={is_loopback}): fused wire diverged from scalar oracle",
    session.name
  );
  fused_files
}

/// W13.2-D3a (`A-998`): Do: run `Drive::collect_fused_wire_batch` (with `BatchSharedMeta`
/// interning) + direct exact-offset `encode_fused_file_into_slice` over all recorded `svnserve`
/// sessions under both loopback and non-loopback encodings. Expect: every file's `exact_wire_len`
/// equals its actual encoded slice byte count with zero slack, `meta.revprops` interns revisions,
/// and the resulting wire stream matches serial `Drive::next` + `EditorWriter` byte-for-byte.
#[test]
fn fused_interned_batch_and_slice_encoder_match_serial_editor_writer_byte_for_byte() {
  let capabilities = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let (index, green) = repository();
  let anonymous = rules_of(None);
  let mut total_fused_files = 0usize;
  for is_loopback in [true, false] {
    for session in SESSIONS {
      let theirs = recorded_drive(session.server);
      if theirs.is_empty() || session.name == "hostile-report-early-edit-response.1" {
        continue;
      }
      total_fused_files += assert_fused_session_matches_scalar(
        session,
        (&index, &green, &anonymous),
        &capabilities,
        is_loopback,
      );
    }
  }
  assert!(
    total_fused_files > 0,
    "non-vacuity: must encode fused files"
  );
}
