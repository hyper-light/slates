//! The commit's drive (A-617, §4.17.4 items 3.2 to 3.4, piece 7's commit): stock Subversion 1.15.0's own commits
//! (`crates/svn/fixtures/commit/`, recorded by its `make-fixtures.py`) replayed in their order through `begin`, the
//! drive, its hooks (A-661) and the commit step (A-655), every answer compared byte for byte with what `svnserve`
//! wrote; and each refusal of a hostile drive in `svnserve`'s number and words, with the early-error rule.
use std::collections::BTreeMap;

use super::*;
use crate::authz;
use crate::commit::revision::{Revision as RevisionToCommit, StepRefusal};
use crate::dump::Uuid;
use crate::lock::{HeadView, Lock, LockRequest, LockTarget};
use crate::migration::{Repository, Room};
use crate::ra_svn::{Bounds, Parsed, Parser};

/// One item of a stream and the bytes it took.
type Read<'s> = (Value<'s>, &'s [u8]);

/// A recorded connection: its name, its principal and its two streams.
type Connection = (&'static str, &'static str, &'static [u8], &'static [u8]);

/// The repository's root URL in the recordings.
/// Format: `make-fixtures.py`'s `svn+fixture://fixture/repo`.
const REPOSITORY: &str = "svn+fixture://fixture/repo";

/// The longest word a stock parser reads.
/// Format: `marshal.c` `MAX_WORD_LENGTH` (66) less one.
const WORD_BYTES: usize = 24;

/// The deepest list a recorded stream holds, either way.
/// Shape: a `get-dir` answer's dirent list inside its entries inside the answer, inside the response, with room.
const DEPTH: usize = 8;

/// The room a test drive and the test's index allow: past anything the recordings hold.
const ROOM: usize = 1 << 30;

/// The room the replay's repository holds its records within: past anything the recordings hold.
/// Shape: [`ROOM`] index entries and as many bytes.
const RECORDS_ROOM: Room = Room {
  entries: ROOM,
  bytes: 1 << 30,
};

/// The UUID the replay's repository is made with; no answer of a commit carries it.
const UUID: &[u8] = b"00000000-0000-4000-8000-000000000655";

/// The date the replay's repository is made at, its revision 0's.
const CREATED: &[u8] = b"2026-11-19T00:00:00.000000Z";

/// The commits, the lock and the race, in the order `make-fixtures.py` ran them (`sessions.txt`); the race is bob's
/// commit `svnserve` took while alice's `conflict` drive was held at `close-edit`.
const CONNECTIONS: [Connection; 17] = [
  (
    "mkdir",
    "alice",
    include_bytes!("../../../fixtures/commit/mkdir.1.client.bin"),
    include_bytes!("../../../fixtures/commit/mkdir.1.server.bin"),
  ),
  (
    "import",
    "alice",
    include_bytes!("../../../fixtures/commit/import.1.client.bin"),
    include_bytes!("../../../fixtures/commit/import.1.server.bin"),
  ),
  (
    "edit",
    "alice",
    include_bytes!("../../../fixtures/commit/edit.1.client.bin"),
    include_bytes!("../../../fixtures/commit/edit.1.server.bin"),
  ),
  (
    "edit-large",
    "alice",
    include_bytes!("../../../fixtures/commit/edit-large.1.client.bin"),
    include_bytes!("../../../fixtures/commit/edit-large.1.server.bin"),
  ),
  (
    "propset",
    "alice",
    include_bytes!("../../../fixtures/commit/propset.1.client.bin"),
    include_bytes!("../../../fixtures/commit/propset.1.server.bin"),
  ),
  (
    "propdel",
    "alice",
    include_bytes!("../../../fixtures/commit/propdel.1.client.bin"),
    include_bytes!("../../../fixtures/commit/propdel.1.server.bin"),
  ),
  (
    "root-prop-stale",
    "alice",
    include_bytes!("../../../fixtures/commit/root-prop-stale.1.client.bin"),
    include_bytes!("../../../fixtures/commit/root-prop-stale.1.server.bin"),
  ),
  (
    "root-prop",
    "alice",
    include_bytes!("../../../fixtures/commit/root-prop.1.client.bin"),
    include_bytes!("../../../fixtures/commit/root-prop.1.server.bin"),
  ),
  (
    "add-delete",
    "alice",
    include_bytes!("../../../fixtures/commit/add-delete.1.client.bin"),
    include_bytes!("../../../fixtures/commit/add-delete.1.server.bin"),
  ),
  (
    "replace",
    "alice",
    include_bytes!("../../../fixtures/commit/replace.1.client.bin"),
    include_bytes!("../../../fixtures/commit/replace.1.server.bin"),
  ),
  (
    "copy-url",
    "alice",
    include_bytes!("../../../fixtures/commit/copy-url.1.client.bin"),
    include_bytes!("../../../fixtures/commit/copy-url.1.server.bin"),
  ),
  (
    "copy-modify",
    "alice",
    include_bytes!("../../../fixtures/commit/copy-modify.1.client.bin"),
    include_bytes!("../../../fixtures/commit/copy-modify.1.server.bin"),
  ),
  (
    "out-of-date",
    "alice",
    include_bytes!("../../../fixtures/commit/out-of-date.1.client.bin"),
    include_bytes!("../../../fixtures/commit/out-of-date.1.server.bin"),
  ),
  (
    "lock-bob",
    "bob",
    include_bytes!("../../../fixtures/commit/lock-bob.1.client.bin"),
    include_bytes!("../../../fixtures/commit/lock-bob.1.server.bin"),
  ),
  (
    "locked-by-other",
    "alice",
    include_bytes!("../../../fixtures/commit/locked-by-other.1.client.bin"),
    include_bytes!("../../../fixtures/commit/locked-by-other.1.server.bin"),
  ),
  (
    "commit-with-lock",
    "bob",
    include_bytes!("../../../fixtures/commit/commit-with-lock.1.client.bin"),
    include_bytes!("../../../fixtures/commit/commit-with-lock.1.server.bin"),
  ),
  (
    "conflict",
    "alice",
    include_bytes!("../../../fixtures/commit/conflict.1.client.bin"),
    include_bytes!("../../../fixtures/commit/conflict.1.server.bin"),
  ),
];

/// Bob's commit that landed during alice's `conflict` drive.
const RACE: Connection = (
  "race-commit",
  "bob",
  include_bytes!("../../../fixtures/commit/race-commit.1.client.bin"),
  include_bytes!("../../../fixtures/commit/race-commit.1.server.bin"),
);

/// The file bob locks (`make-fixtures.py`'s `lock-bob` step, `svn lock -m bob's WORK/wc-bob/a.txt`).
const LOCKED: &str = "/trunk/project/a.txt";

/// The head as the lock guard reads it.
struct Head<'i>(&'i Index);

impl HeadView for Head<'_> {
  fn youngest(&self) -> Revision {
    self.0.youngest()
  }

  fn node(&self, path: &str) -> Option<(NodeKind, Revision)> {
    let node = self.0.node(path, self.0.youngest()).ok()??;
    Some((node.kind(), node.created_revision()))
  }
}

/// The repository the replay builds, whose records (the index, the texts and property lists, the revision
/// properties and the locks) the drive reads as its index, green and lock table, and the commit step commits into;
/// and the date `svnserve` gave each revision.
struct Replay {
  repository: Repository,
  transactions: u64,
  dates: BTreeMap<u64, String>,
  /// Where its drives' new texts go (`commit::drive::TextSink`).
  texts: crate::commit::drive::HeldTexts,
}

impl Replay {
  /// An empty repository: revision 0, its root alone.
  fn new() -> Self {
    let uuid = Uuid::parse(UUID).unwrap();
    Self {
      repository: Repository::new(uuid, CREATED, RECORDS_ROOM).unwrap(),
      transactions: 0,
      dates: BTreeMap::new(),
      texts: crate::commit::drive::HeldTexts::new(),
    }
  }

  /// The drive's step for `item` over the replay's records, every hook due passed at once.
  fn command(&self, drive: &mut Drive, item: &Value<'_>, out: &mut Vec<u8>) -> Step {
    let records = &self.repository;
    let step = drive
      .command(
        records.index(),
        &self.green(),
        records.locks(),
        &self.texts,
        item,
        out,
      )
      .unwrap();
    match step {
      Step::Hook(_) => self.resume(drive, Ok(()), out),
      other => other,
    }
  }

  /// The drive's step once its hook answered `answer`.
  fn resume(
    &self,
    drive: &mut Drive,
    answer: Result<(), Vec<(u32, String)>>,
    out: &mut Vec<u8>,
  ) -> Step {
    let records = &self.repository;
    drive
      .resume(
        records.index(),
        &self.green(),
        records.locks(),
        &self.texts,
        answer,
        out,
      )
      .unwrap()
  }
}

impl Replay {
  /// What its drives read as the green: the records, and the texts its commits stored, from the sink (the records keep
  /// a stored text as a reference, its bytes the content store's).
  fn green(&self) -> StoredGreen<'_> {
    StoredGreen {
      records: &self.repository,
      texts: &self.texts,
    }
  }
}

/// The records with the texts their commits stored ([`Replay::green`]).
struct StoredGreen<'a> {
  records: &'a Repository,
  texts: &'a crate::commit::drive::HeldTexts,
}

impl Green for StoredGreen<'_> {
  fn text(&self, identity: &ContentIdentity) -> Option<std::borrow::Cow<'_, [u8]>> {
    Green::text(self.records, identity).or_else(|| TextSink::sealed(self.texts, identity))
  }

  fn properties(&self, identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    Green::properties(self.records, identity)
  }

  fn name_text(&self, text: &[u8]) -> ContentIdentity {
    Green::name_text(self.records, text)
  }

  fn name_properties(&self, properties: &[(Vec<u8>, Vec<u8>)]) -> ContentIdentity {
    Green::name_properties(self.records, properties)
  }
}

/// Every item of a recorded stream.
fn items(stream: &[u8]) -> Vec<Read<'_>> {
  let bounds = Bounds {
    item_bytes: stream.len(),
    word_bytes: WORD_BYTES,
    depth: DEPTH,
    nodes: stream.len(),
  };
  let mut read = Vec::new();
  let mut rest = stream;
  while !rest.is_empty() {
    match Parser::new(bounds).parse(rest).unwrap() {
      Parsed::Item { value, consumed } => {
        read.push((value, &rest[..consumed]));
        rest = &rest[consumed..];
      }
      Parsed::NeedMore { needed } => panic!("a stream ends inside an item ({needed} bytes needed)"),
    }
  }
  read
}

/// Whether `item` is the command `name`.
fn is_command(item: &Value<'_>, name: &str) -> bool {
  matches!(item, Value::List(parts) if parts.first() == Some(&Value::Word(name)))
}

/// The session's path as the client last named it before item `before`: its greeting's URL or a `reparent`'s.
fn session_path(client: &[Read<'_>], before: usize) -> String {
  let mut url: &[u8] = b"";
  for (item, _) in &client[..before] {
    let Value::List(parts) = item else { continue };
    match parts.as_slice() {
      [Value::Number(_), Value::List(_), Value::String(named), ..] => url = named,
      [Value::Word("reparent"), Value::List(params)] => {
        if let Some(Value::String(named)) = params.first() {
          url = named;
        }
      }
      _ => {}
    }
  }
  let rest = std::str::from_utf8(url)
    .unwrap()
    .strip_prefix(REPOSITORY)
    .unwrap();
  if rest.is_empty() {
    "/".to_owned()
  } else {
    rest.to_owned()
  }
}

/// The date of the revision a recorded commit answered, its last item's.
fn recorded_date(server: &[Read<'_>]) -> String {
  let Some((Value::List(parts), _)) = server.last() else {
    panic!("no commit-info")
  };
  let Some(Value::List(date)) = parts.get(1) else {
    panic!("no date")
  };
  let Some(Value::String(date)) = date.first() else {
    panic!("no date")
  };
  String::from_utf8(date.to_vec()).unwrap()
}

/// Commits an accepted work through the commit step at the instant `svnserve` dated it, and writes `svnserve`'s
/// answer from what the revision records: its number, its date and its author. Its record (A-655 part 2b) reads back
/// as the revision whole.
fn commit_work(replay: &mut Replay, work: Work, date: &str, out: &mut Vec<u8>) {
  let now = crate::dav::request::svn_time(date).unwrap();
  let revision = RevisionToCommit::of_work(work, now).unwrap();
  let record = crate::commit::record::Record::Revision(revision.clone());
  assert_eq!(
    crate::commit::record::Record::decode(&record.encode()),
    Ok(record)
  );
  let dated = revision.date().unwrap().to_owned();
  let author = revision.author().map(str::to_owned);
  let number = replay.repository.commit(revision).unwrap();
  replay.dates.insert(number, date.to_owned());
  write_commit_info(number, &dated, author.as_deref(), None, out).unwrap();
}

/// Replays one recorded commit connection and returns what slates wrote from `commit` on, each hook passed as it
/// comes due; `race` lands while the drive's `close-edit` waits for pre-commit, before its verdict.
fn replay_commit(replay: &mut Replay, connection: Connection, race: Option<Connection>) -> Vec<u8> {
  let (name, user, client, server) = connection;
  let client = items(client);
  let at = client
    .iter()
    .position(|(item, _)| is_command(item, "commit"))
    .unwrap();
  let base_path = session_path(&client, at);
  let Value::List(parts) = &client[at].0 else {
    panic!("{name}: commit")
  };
  let Some(Value::List(params)) = parts.get(1) else {
    panic!("{name}: params")
  };
  let mut out = Vec::new();
  replay.transactions += 1;
  let start = Start {
    transaction: format!("{}-{}", replay.repository.youngest(), replay.transactions),
    now: AprTime(0),
    room: ROOM,
    meta_room: ROOM,
    authenticated_now: false,
  };
  let session = recorded_session(&base_path, Some(user), None);
  let begun = commit(params, &session, start, &mut out).unwrap();
  let Begun::Driving(mut drive) = begun else {
    panic!("{name}: {begun:?}")
  };
  for (item, _) in &client[at + 1..] {
    let records = &replay.repository;
    let mut step = drive
      .command(
        records.index(),
        &replay.green(),
        records.locks(),
        &replay.texts,
        item,
        &mut out,
      )
      .unwrap();
    if let Step::Hook(due) = step {
      if let (Due::PreCommit { .. }, Some(race)) = (due, race) {
        let answered = replay_commit(replay, race, None);
        check_tail(race.0, race.3, &answered);
      }
      step = replay.resume(&mut drive, Ok(()), &mut out);
    }
    if let Step::Accepted(work) = step {
      commit_work(replay, *work, &recorded_date(&items(server)), &mut out);
    }
  }
  out
}

/// Asserts that `answered` is what `svnserve` wrote last on the connection.
fn check_tail(name: &str, server: &[u8], answered: &[u8]) {
  let server = items(server);
  let count = items(answered).len();
  let tail: Vec<u8> = server[server.len() - count..]
    .iter()
    .flat_map(|(_, bytes)| bytes.iter().copied())
    .collect();
  assert_eq!(
    String::from_utf8_lossy(answered),
    String::from_utf8_lossy(&tail),
    "{name}"
  );
}

/// Takes bob's lock as `svnserve` did, with the token it drew (A-602's guard over the token's UUID).
fn take_lock(replay: &mut Replay, server: &[u8]) {
  let token = items(server)
    .iter()
    .find_map(|(item, _)| find_token(item))
    .expect("the lock's answer carries its token");
  let uuid: Vec<u8> = token
    .strip_prefix("opaquelocktoken:")
    .unwrap()
    .bytes()
    .filter(|byte| *byte != b'-')
    .collect();
  let drawn: Vec<u8> = uuid
    .chunks(2)
    .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
    .collect();
  let mut draw = || drawn.clone().try_into().unwrap();
  let request = LockRequest {
    user: Some("bob".to_owned()),
    comment: Some(b"bob's".to_vec()),
    targets: BTreeMap::from([(
      LOCKED.to_owned(),
      LockTarget {
        current: None,
        token: None,
      },
    )]),
    ..LockRequest::default()
  };
  let records = &replay.repository;
  let decision = records
    .locks()
    .lock(
      &request,
      &Head(records.index()),
      AprTime(0),
      ROOM,
      &mut draw,
    )
    .unwrap();
  replay
    .repository
    .apply_lock_entries(&decision.entries)
    .unwrap();
  let held = replay
    .repository
    .locks()
    .get_lock(LOCKED, AprTime(0))
    .unwrap();
  assert_eq!(
    held.token.as_str(),
    token,
    "the drawn token is the recorded one"
  );
}

/// The first lock token in `item`.
fn find_token(item: &Value<'_>) -> Option<String> {
  match item {
    Value::String(bytes) if bytes.starts_with(b"opaquelocktoken:") => {
      String::from_utf8(bytes.to_vec()).ok()
    }
    Value::List(parts) => parts.iter().find_map(find_token),
    _ => None,
  }
}

/// The replay of every recorded connection up to (not including) `stop`.
fn replayed_until(stop: &str) -> Replay {
  let mut replay = Replay::new();
  for connection in CONNECTIONS {
    if connection.0 == stop {
      break;
    }
    replay_connection(&mut replay, connection);
  }
  replay
}

/// One recorded connection replayed and checked.
fn replay_connection(replay: &mut Replay, connection: Connection) {
  let (name, _, _, server) = connection;
  if name == "lock-bob" {
    take_lock(replay, server);
    return;
  }
  let race = (name == "conflict").then_some(RACE);
  let answered = replay_commit(replay, connection, race);
  check_tail(name, server, &answered);
}

/// The names of the revision properties `svnserve` recorded for every commit the recordings hold.
/// Shape: `svn:author`, `svn:date` and `svn:log`, in name order; never the ephemeral `svn:txn-` ones the client sent.
const RECORDED_PROPERTIES: [&[u8]; 3] = [b"svn:author", b"svn:date", b"svn:log"];

/// Checks what `repository` records of `revision`: exactly [`RECORDED_PROPERTIES`], its date `date`.
fn check_recorded(repository: &Repository, revision: u64, date: &str) {
  let properties = repository.revision_properties(revision).unwrap();
  let names: Vec<&[u8]> = properties.keys().map(Vec::as_slice).collect();
  assert_eq!(names, RECORDED_PROPERTIES, "r{revision}");
  let dated = properties.get(b"svn:date".as_slice()).map(Vec::as_slice);
  assert_eq!(dated, Some(date.as_bytes()), "r{revision}");
}

/// A-617, A-655, A-661 (§4.17.4 items 3.2 to 3.5; `commit.c`, `editorp.c`, `serve.c` `commit`, `fs-wrap.c`
/// `svn_repos_fs_commit_txn` 48-121, `transaction.c` `write_final_revprop` 3598-3630). Do: replay every recorded
/// commit of stock svn 1.15.0 against stock svnserve 1.15.0 in its order, bob's lock taken with its recorded token,
/// each hook passed as it comes due and bob's race landing while alice's `close-edit` waits for pre-commit, each
/// accepted work committed through the commit step at the instant `svnserve` dated it. Expect: every answer from
/// `commit` on is the bytes `svnserve` wrote: thirteen commits answered with their revisions 1 to 13, their dates and
/// authors, the race's among them, the stale file and the stale root out of date (`E160028`), alice against bob's
/// lock refused (`E160039`) at the call that meets it, and alice's raced commit a conflict at bob's file (`E160024`),
/// met by the verdict after pre-commit; the youngest is 13; each revision records `svn:author`, `svn:log` and
/// `svnserve`'s `svn:date` alone, the client's `svn:txn-` properties dropped; and bob's commit released his lock.
#[test]
fn stock_commits_are_answered_as_svnserve_answered_them() {
  let replay = replayed_until("");
  assert_eq!(replay.repository.youngest(), 13);
  assert_eq!(replay.dates.len(), 13);
  for (revision, date) in &replay.dates {
    check_recorded(&replay.repository, *revision, date);
  }
  assert_eq!(replay.repository.locks().locks().count(), 0);
}

/// A hostile drive: the commands after the request, what the drive writes, and how its last item ends.
struct Hostile {
  /// What the case does.
  name: &'static str,
  /// The editor commands, as a stock parser reads them.
  commands: &'static [u8],
  /// The failure's number and words, or `None` for no failure.
  failure: Option<(u32, &'static str)>,
  /// How the last command's step ends.
  last: Last,
}

/// How a hostile drive's last step ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
  Taken,
  Accepted,
  Refused,
  Dropped,
  Ended,
  Hook,
  Close,
}

/// The step's kind.
fn kind_of(step: &Step) -> Last {
  match step {
    Step::Taken => Last::Taken,
    Step::Accepted(_) => Last::Accepted,
    Step::Refused => Last::Refused,
    Step::Dropped => Last::Dropped,
    Step::Ended => Last::Ended,
    Step::Hook(_) => Last::Hook,
    Step::Close => Last::Close,
  }
}

/// The hostile drives, each over the repository after `edit` (revision 3), the session at `/trunk/project`.
const HOSTILE: &[Hostile] = &[
  Hostile {
    name: "open-root past the youngest",
    commands: b"( open-root ( ( 9 ) 2:d0 ) ) ",
    failure: Some((160_006, "No such revision 9 (HEAD is 3)")),
    last: Last::Refused,
  },
  Hostile {
    name: "open-dir of an absent path",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-dir ( 4:nope 2:d0 2:d1 ( 3 ) ) ) ",
    failure: Some((160_016, "Path 'nope' not present")),
    last: Last::Refused,
  },
  Hostile {
    name: "delete-entry of an absent path",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( delete-entry ( 7:nowhere ( 3 ) 2:d0 ) ) ",
    failure: Some((160_028, "'/trunk/project/nowhere' is out of date")),
    last: Last::Refused,
  },
  Hostile {
    name: "add-file without a copy of a present path",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( add-file ( 5:a.txt 2:d0 2:c1 ( ) ) ) ",
    failure: Some((160_020, "File already exists: filesystem 'fixture', transaction '3-1', path '/trunk/project/a.txt'")),
    last: Last::Refused,
  },
  Hostile {
    name: "a copy from another repository",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( add-dir ( 1:b 2:d0 2:d1 ( 19:svn+other://x/trunk 1 ) ) ) ",
    failure: Some((160_000, "Source url 'svn+other://x/trunk' is from different repository")),
    last: Last::Refused,
  },
  Hostile {
    name: "close-edit before open-root",
    commands: b"( close-edit ( ) ) ",
    failure: Some((165_002, "No valid transaction supplied to close_edit")),
    last: Last::Refused,
  },
  Hostile {
    name: "an unknown command, then the rest dropped until abort-edit",
    commands: b"( rename-file ( ) ) ( open-root ( ( 3 ) 2:d0 ) ) ( abort-edit ( ) ) ",
    failure: Some((210_001, "Unknown editor command 'rename-file'")),
    last: Last::Ended,
  },
  Hostile {
    name: "a malformed item after a refusal is dropped too",
    commands: b"( close-edit ( ) ) ( 5 ) ",
    failure: Some((165_002, "No valid transaction supplied to close_edit")),
    last: Last::Dropped,
  },
  Hostile {
    name: "abort-edit while driving",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( abort-edit ( ) ) ",
    failure: None,
    last: Last::Ended,
  },
  Hostile {
    name: "a directory token never named",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-dir ( 3:sub 2:d9 2:d1 ( 3 ) ) ) ",
    failure: None,
    last: Last::Close,
  },
  Hostile {
    name: "a file token where a directory's is wanted",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) ( open-dir ( 3:sub 2:c1 2:d1 ( 3 ) ) ) ",
    failure: None,
    last: Last::Close,
  },
  Hostile {
    name: "a chunk with no text delta open",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) ( textdelta-chunk ( 2:c1 4:SVN\x00 ) ) ",
    failure: None,
    last: Last::Close,
  },
  Hostile {
    name: "a client's failure",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( failure ( ) ) ",
    failure: None,
    last: Last::Close,
  },
  Hostile {
    name: "a malformed command",
    commands: b"( open-root ( 2:d0 ) ) ",
    failure: None,
    last: Last::Close,
  },
  Hostile {
    name: "open-file of a stale file",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 2 ) ) ) ",
    failure: Some((160_028, "File '/trunk/project/a.txt' is out of date")),
    last: Last::Refused,
  },
  Hostile {
    name: "a base checksum that is not hexadecimal",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) ( apply-textdelta ( 2:c1 ( 32:zz000000000000000000000000000000 ) ) ) ",
    failure: Some((125_012, "Invalid character in hex checksum")),
    last: Last::Refused,
  },
  Hostile {
    name: "a delta that is not svndiff",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) ( apply-textdelta ( 2:c1 ( ) ) ) ( textdelta-chunk ( 2:c1 4:XYZ\x00 ) ) ",
    failure: Some((185_000, "Svndiff has invalid header")),
    last: Last::Refused,
  },
  Hostile {
    name: "a delta ended part way",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) ( apply-textdelta ( 2:c1 ( ) ) ) ( textdelta-chunk ( 2:c1 2:SV ) ) ( textdelta-end ( 2:c1 ) ) ",
    failure: Some((185_004, "Unexpected end of svndiff input")),
    last: Last::Refused,
  },
];

/// Runs one hostile drive over `replay` and checks it.
fn check_hostile(replay: &Replay, case: &Hostile) {
  let setup = Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "3-1".to_owned(),
    locks: CommitLocks {
      user: Some("alice".to_owned()),
      ..CommitLocks::default()
    },
    now: AprTime(0),
    room: ROOM,
    rules: None,
    revision_properties: Vec::new(),
  };
  let mut drive = Drive::new(setup);
  let mut out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(case.commands) {
    last = kind_of(&replay.command(&mut drive, &item, &mut out));
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  let expected = case
    .failure
    .map(|(code, words)| (u64::from(code), words.to_owned()));
  assert_eq!((failure, last), (expected, case.last), "{}", case.name);
}

/// The number and words of a failure item.
fn failure_of(item: &Value<'_>) -> Option<(u64, String)> {
  let Value::List(parts) = item else {
    return None;
  };
  let [Value::Word("failure"), Value::List(errors)] = parts.as_slice() else {
    return None;
  };
  let Some(Value::List(error)) = errors.first() else {
    return None;
  };
  let [Value::Number(code), Value::String(words), ..] = error.as_slice() else {
    return None;
  };
  Some((*code, String::from_utf8_lossy(words).into_owned()))
}

/// A-617 (`editorp.c` 477-516, 762-826, 1100-1208; `commit.c` 413-882). Do: drive the repository after `edit` with
/// each hostile drive. Expect: each refusal written once in `svnserve`'s number and words, the drive dropping what
/// follows a refusal (a malformed item too) until `abort-edit`, `abort-edit` answered while driving, and every token
/// fault, a client's failure and a malformed command ending the connection with nothing written.
#[test]
fn hostile_drives_are_refused_as_svnserve_refuses_them() {
  let replay = replayed_until("edit-large");
  for case in HOSTILE {
    check_hostile(&replay, case);
  }
}

/// A-617 (`commit.c` 679-694; `checksum.c` 688-694). Do: open `a.txt` after `edit`, send it a delta that leaves it
/// whole, then close it with an MD5 that is not its text's. Expect: `E200014` in `svn_checksum_mismatch_err`'s layout,
/// the expected digest the client's and the actual one the text's.
#[test]
fn a_resulting_text_whose_md5_is_not_the_clients_is_refused() {
  let replay = replayed_until("edit-large");
  let text = b"alpha\nBETA\ngamma\ndelta\n";
  let actual = displayed(&md5_of(text).unwrap());
  let commands = b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) \
( close-file ( 2:c1 ( 32:00000000000000000000000000000001 ) ) ) ";
  let mut drive = Drive::new(Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "3-1".to_owned(),
    locks: CommitLocks::default(),
    now: AprTime(0),
    room: ROOM,
    rules: None,
    revision_properties: Vec::new(),
  });
  let mut out = Vec::new();
  for (item, _) in items(commands) {
    replay.command(&mut drive, &item, &mut out);
  }
  let words = format!(
    "Checksum mismatch for resulting fulltext\n(/trunk/project/a.txt):\n   expected:  00000000000000000000000000000001\n     actual:  {actual}\n"
  );
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(failure, Some((200_014, words)));
}

/// A-617 (module documentation: the room). Do: open a delta on `a.txt` with a room of four bytes and send it eight.
/// Expect: `E210009`, the work past its room, before the delta is read; and the refusal described once for its owner's
/// log (`Drive::take_refused`, main's finding of 2026-11-24: a refusal the client sees in a word went unexplained).
#[test]
fn a_work_past_its_room_is_refused() {
  let replay = replayed_until("edit-large");
  let commands = b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) \
( apply-textdelta ( 2:c1 ( ) ) ) ( textdelta-chunk ( 2:c1 8:SVN\x00abcd ) ) ";
  let mut drive = Drive::new(Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "3-1".to_owned(),
    locks: CommitLocks::default(),
    now: AprTime(0),
    room: 4,
    rules: None,
    revision_properties: Vec::new(),
  });
  let mut out = Vec::new();
  for (item, _) in items(commands) {
    replay.command(&mut drive, &item, &mut out);
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(
    failure,
    Some((
      210_009,
      "The client request size exceeds the configured limit".to_owned()
    ))
  );
  assert_eq!(drive.take_refused().as_deref(), Some("Room { room: 4 }"));
  assert_eq!(drive.take_refused(), None, "described once");
}

/// A-617 (module documentation: locks at each call; `tree.c` `fs_apply_textdelta`). Do: after bob locks `a.txt`, let
/// alice open it and apply a text delta, then send a malformed item. Expect: `E160039` at `apply-textdelta`, before
/// `close-edit`, so the malformed item after it is dropped with the rest of the drive rather than ending the
/// connection.
#[test]
fn a_lock_in_the_way_refuses_the_call_that_meets_it() {
  let replay = replayed_until("locked-by-other");
  let commands = b"( open-root ( ( ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( ) ) ) \
( apply-textdelta ( 2:c1 ( ) ) ) ( 5 ) ";
  let mut drive = Drive::new(Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "11-1".to_owned(),
    locks: CommitLocks {
      user: Some("alice".to_owned()),
      ..CommitLocks::default()
    },
    now: AprTime(0),
    room: ROOM,
    rules: None,
    revision_properties: Vec::new(),
  });
  let mut out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(commands) {
    last = kind_of(&replay.command(&mut drive, &item, &mut out));
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  let words =
    "User 'alice' does not own lock on path '/trunk/project/a.txt' (currently locked by 'bob')";
  assert_eq!(
    (failure, last),
    (Some((160_039, words.to_owned())), Last::Dropped)
  );
}

/// The instant bob's lock on `a.txt` expires in the expiry test: a second past the epoch. The lock
/// binds at it and has lapsed a microsecond later (`lock.c` `lock_expired`: past it).
/// Format: `apr_time_t`, microseconds since the Unix epoch.
const LOCK_EXPIRES: AprTime = AprTime(1_000_000);

/// A microsecond past [`LOCK_EXPIRES`].
/// Format: `apr_time_t`, microseconds since the Unix epoch.
const PAST_LOCK_EXPIRY: AprTime = AprTime(1_000_001);

/// bob's lock on `a.txt` made to expire at [`LOCK_EXPIRES`]: the lock the replay holds taken away
/// and set again with its token and that expiry. Answers the token.
fn expiring_lock(replay: &mut Replay) -> String {
  let held = replay
    .repository
    .locks()
    .get_lock(LOCKED, AprTime(0))
    .unwrap()
    .clone();
  let token = held.token.as_str().to_owned();
  let expiring = Lock {
    expires: Some(LOCK_EXPIRES),
    ..held.clone()
  };
  replay
    .repository
    .apply_lock_entries(&[
      LockEntry::Removed {
        path: held.path,
        token: held.token,
      },
      LockEntry::Set(expiring),
    ])
    .unwrap();
  token
}

/// alice opening `a.txt` and applying a text delta to it while presenting `token` for it, with
/// locks judged at `now` (the drive's `Setup::now`, a commit's `CommitStart::now`): the refusal
/// met, if any, and how the last call went.
fn presenting_the_token_at(
  replay: &Replay,
  token: &str,
  now: AprTime,
) -> (Option<(u64, String)>, Last) {
  let commands = b"( open-root ( ( ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( ) ) ) \
( apply-textdelta ( 2:c1 ( ) ) ) ";
  let mut drive = Drive::new(Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "11-1".to_owned(),
    locks: CommitLocks {
      user: Some("alice".to_owned()),
      presented: BTreeMap::from([(LOCKED.to_owned(), token.to_owned())]),
      keep: false,
    },
    now,
    room: ROOM,
    rules: None,
    revision_properties: Vec::new(),
  });
  let mut out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(commands) {
    last = kind_of(&replay.command(&mut drive, &item, &mut out));
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  (failure, last)
}

/// A-656 continued (3), a commit's lock instant (FSFS's `svn_fs_fs__allow_locked_operation`, which
/// takes an expired lock for none, at the caller's `CommitStart::now`). Do: with bob's lock on
/// `a.txt` expiring at [`LOCK_EXPIRES`], let alice, presenting its token, open `a.txt` and apply a
/// text delta, with locks judged at the expiry and a microsecond past it. Expect: `E160039` at the
/// expiry, the lock still bob's, `apply-textdelta` refused, and no failure past it, the call taken.
#[test]
fn a_commit_naming_a_lock_meets_it_until_it_expires_and_not_after() {
  let mut replay = replayed_until("locked-by-other");
  let token = expiring_lock(&mut replay);
  let at_expiry = presenting_the_token_at(&replay, &token, LOCK_EXPIRES);
  let past_expiry = presenting_the_token_at(&replay, &token, PAST_LOCK_EXPIRY);
  let words =
    "User 'alice' does not own lock on path '/trunk/project/a.txt' (currently locked by 'bob')";
  assert_eq!(
    (at_expiry, past_expiry),
    (
      (Some((160_039, words.to_owned())), Last::Refused),
      (None, Last::Taken)
    )
  );
}

/// The rows of an accepted drive: each changed path with its action.
fn accepted_rows(step: &Step) -> Vec<(String, Action)> {
  let Step::Accepted(work) = step else {
    return Vec::new();
  };
  let rows = work.record.changes.iter();
  rows.map(|row| (row.path.clone(), row.action)).collect()
}

/// A-617 (module documentation: the transaction; `tree.c` `open_path` through a copy). Do: after `edit`, copy
/// `/trunk/project/sub` to `sub2`, open `sub2/b.txt` at revision 3 with the source's MD5 as its base, empty it, close
/// it with the empty text's MD5 and close the edit. Expect: no refusal: the file beneath the copy is the source's (its
/// created revision 2, its MD5), and the verdict accepts the copy and the file's change.
#[test]
fn a_path_beneath_a_copy_reads_the_copys_source() {
  let replay = replayed_until("edit-large");
  let source = replay
    .repository
    .index()
    .node("/trunk/project/sub/b.txt", 3)
    .unwrap()
    .unwrap();
  let base = displayed(&source.text().unwrap().md5);
  let empty = displayed(&md5_of(b"").unwrap());
  let commands = format!(
    "( open-root ( ( 3 ) 2:d0 ) ) \
     ( add-dir ( 4:sub2 2:d0 2:d1 ( 44:{REPOSITORY}/trunk/project/sub 3 ) ) ) \
     ( open-file ( 10:sub2/b.txt 2:d1 2:c2 ( 3 ) ) ) ( apply-textdelta ( 2:c2 ( 32:{base} ) ) ) \
     ( textdelta-chunk ( 2:c2 4:SVN\0 ) ) ( textdelta-end ( 2:c2 ) ) \
     ( close-file ( 2:c2 ( 32:{empty} ) ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) \
     ( close-edit ( ) ) "
  );
  let mut drive = Drive::new(Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "3-1".to_owned(),
    locks: CommitLocks::default(),
    now: AprTime(0),
    room: ROOM,
    rules: None,
    revision_properties: Vec::new(),
  });
  let mut out = Vec::new();
  let mut rows = Vec::new();
  for (item, _) in items(commands.as_bytes()) {
    rows = accepted_rows(&replay.command(&mut drive, &item, &mut out));
  }
  let expected = vec![
    ("/trunk/project/sub2".to_owned(), Action::Add),
    ("/trunk/project/sub2/b.txt".to_owned(), Action::Modify),
  ];
  assert_eq!(
    (String::from_utf8_lossy(&out).into_owned(), rows),
    (String::new(), expected)
  );
}

/// The authorization rules the authorization cases run under: everyone reads, alice writes, but only reads beneath
/// `sub` and cannot read `gone`.
const RULES: &[u8] =
  b"[/]\n* = r\nalice = rw\n[/trunk/project/sub]\nalice = r\n[/trunk/project/gone]\nalice =\n";

/// A drive's case: its commands, whether it runs under [`RULES`], the failure's errors it writes, and its last step.
struct Check {
  /// What the case does.
  name: &'static str,
  /// The editor commands.
  commands: &'static [u8],
  /// Whether alice runs under [`RULES`]; otherwise the repository names no authz file.
  authz: bool,
  /// The failure's errors, each number and words, outermost first; `None` for no failure.
  failure: Option<&'static [(u32, &'static str)]>,
  /// How the last step ends.
  last: Last,
}

/// The commit's remaining checks (A-655), each over the repository after `edit` (revision 3), at `/trunk/project`.
const CHECKS: &[Check] = &[
  Check {
    name: "a control character in an added path",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( add-file ( 3:a\x01b 2:d0 2:c1 ( ) ) ) ",
    authz: false,
    failure: Some(&[(
      160_005,
      "Invalid control character '0x01' in path 'a\\001b'",
    )]),
    last: Last::Refused,
  },
  Check {
    name: "a non-regular property",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) \
( change-file-prop ( 2:c1 14:svn:entry:uuid ( 1:x ) ) ) ",
    authz: false,
    failure: Some(&[(
      165_002,
      "Storage of non-regular property 'svn:entry:uuid' is disallowed through the repository interface, and could \
indicate a bug in your client",
    )]),
    last: Last::Refused,
  },
  Check {
    name: "a non-regular property deleted",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) \
( change-file-prop ( 2:c1 14:svn:entry:uuid ( ) ) ) ",
    authz: false,
    failure: None,
    last: Last::Taken,
  },
  Check {
    name: "an svn: property that is not UTF-8",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 3 ) ) ) \
( change-file-prop ( 2:c1 13:svn:eol-style ( 2:\xff\xfe ) ) ) ",
    authz: false,
    failure: Some(&[(
      125_005,
      "Cannot accept 'svn:eol-style' property because it is not encoded in UTF-8",
    )]),
    last: Last::Refused,
  },
  Check {
    name: "an svn: property with a carriage return",
    commands:
      b"( open-root ( ( 3 ) 2:d0 ) ) ( change-dir-prop ( 2:d0 10:svn:ignore ( 3:a\r\n ) ) ) ",
    authz: false,
    failure: Some(&[
      (125_005, "Invalid property value"),
      (
        125_017,
        "Cannot accept non-LF line endings in 'svn:ignore' property",
      ),
    ]),
    last: Last::Refused,
  },
  Check {
    name: "a regular property with a carriage return",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( change-dir-prop ( 2:d0 6:colour ( 3:a\r\n ) ) ) ",
    authz: false,
    failure: None,
    last: Last::Taken,
  },
  Check {
    name: "an svn:date that is not a date",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( change-dir-prop ( 2:d0 8:svn:date ( 3:bad ) ) ) ",
    authz: false,
    failure: Some(&[
      (125_005, "Wrong or unexpected property value"),
      (125_003, "Bogus date"),
    ]),
    last: Last::Refused,
  },
  Check {
    name: "an svn:date that is one",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) \
( change-dir-prop ( 2:d0 8:svn:date ( 27:2026-11-19T05:05:34.384728Z ) ) ) ",
    authz: false,
    failure: None,
    last: Last::Taken,
  },
  Check {
    name: "mergeinfo holding a NUL",
    commands:
      b"( open-root ( ( 3 ) 2:d0 ) ) ( change-dir-prop ( 2:d0 13:svn:mergeinfo ( 6:/a:1\x00x ) ) ) ",
    authz: false,
    failure: Some(&[(
      200_020,
      "Commit rejected because mergeinfo on '/trunk/project' contains unexpected string terminator",
    )]),
    last: Last::Refused,
  },
  Check {
    name: "mergeinfo that does not parse",
    commands:
      b"( open-root ( ( 3 ) 2:d0 ) ) ( change-dir-prop ( 2:d0 13:svn:mergeinfo ( 5:/a:xx ) ) ) ",
    authz: false,
    failure: Some(&[(
      200_020,
      "Commit rejected because mergeinfo on '/trunk/project' is syntactically invalid",
    )]),
    last: Last::Refused,
  },
  Check {
    name: "a deletion of a directory alice only reads",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( delete-entry ( 3:sub ( 3 ) 2:d0 ) ) ",
    authz: true,
    failure: Some(&[(220_004, "Access denied")]),
    last: Last::Refused,
  },
  Check {
    name: "a text change of a file alice only reads",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 9:sub/b.txt 2:d0 2:c1 ( 3 ) ) ) \
( apply-textdelta ( 2:c1 ( ) ) ) ",
    authz: true,
    failure: Some(&[(220_004, "Access denied")]),
    last: Last::Refused,
  },
  Check {
    name: "a copy from a path alice cannot read",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) \
( add-dir ( 1:x 2:d0 2:d1 ( 45:svn+fixture://fixture/repo/trunk/project/gone 3 ) ) ) ",
    authz: true,
    failure: Some(&[(220_001, "Access denied")]),
    last: Last::Refused,
  },
  Check {
    name: "an open of a file alice reads",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( open-file ( 9:sub/b.txt 2:d0 2:c1 ( 3 ) ) ) ",
    authz: true,
    failure: None,
    last: Last::Taken,
  },
  Check {
    name: "a property of a directory alice writes",
    commands: b"( open-root ( ( 3 ) 2:d0 ) ) ( change-dir-prop ( 2:d0 6:colour ( 4:blue ) ) ) ",
    authz: true,
    failure: None,
    last: Last::Taken,
  },
];

/// Every error of a failure item, outermost first.
fn errors_of(item: &Value<'_>) -> Option<Vec<(u64, String)>> {
  let Value::List(parts) = item else {
    return None;
  };
  let [Value::Word("failure"), Value::List(errors)] = parts.as_slice() else {
    return None;
  };
  let read = |error: &Value<'_>| {
    let Value::List(error) = error else {
      return None;
    };
    let [Value::Number(code), Value::String(words), ..] = error.as_slice() else {
      return None;
    };
    Some((*code, String::from_utf8_lossy(words).into_owned()))
  };
  errors.iter().map(read).collect()
}

/// Alice's rules under [`RULES`].
fn alice_rules() -> authz::PrincipalRules {
  let rules = authz::Authz::parse(RULES, None, authz::Bounds::of(RULES, None)).unwrap();
  rules.rules(b"repo", authz::Principal::named(Some(b"alice")))
}

/// Runs one case over `replay` and checks it.
fn check_case(replay: &Replay, case: &Check) {
  let setup = Setup {
    base_path: "/trunk/project".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "3-1".to_owned(),
    locks: CommitLocks {
      user: Some("alice".to_owned()),
      ..CommitLocks::default()
    },
    now: AprTime(0),
    room: ROOM,
    rules: case.authz.then(|| CommitRules::Unified(alice_rules())),
    revision_properties: Vec::new(),
  };
  let mut drive = Drive::new(setup);
  let mut out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(case.commands) {
    last = kind_of(&replay.command(&mut drive, &item, &mut out));
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  let expected = case.failure.map(|errors| {
    let owned = errors
      .iter()
      .map(|(code, words)| (u64::from(*code), (*words).to_owned()));
    owned.collect::<Vec<_>>()
  });
  assert_eq!((failure, last), (expected, case.last), "{}", case.name);
}

/// A-655 (`fs-wrap.c` `svn_repos__validate_prop` 202-263 and `verify_mergeinfo` 297-324; `repos.c`
/// `svn_repos__validate_new_path` 2097, `path.c` `svn_path_check_valid`; `commit.c` `check_authz` 243-262 and its
/// calls). Do: drive the repository after `edit` with each case. Expect: an added path with a control character, a
/// non-regular property, an `svn:` property not in UTF-8 or with a carriage return, an `svn:date` that is no date and
/// mergeinfo that holds a NUL or does not parse each refused with every error `svnserve` writes, in its numbers and
/// words; a write or a read the rules deny refused "Access denied"; and the deletions, values and accesses Subversion
/// allows taken.
#[test]
fn the_commits_remaining_checks_refuse_as_svnserve_refuses() {
  let replay = replayed_until("edit-large");
  for case in CHECKS {
    check_case(&replay, case);
  }
}

/// A session as the recordings' `svnserve.conf` makes one (`make-fixtures.py`: `anon-access = none`, `auth-access =
/// write`, the tunnel's user authenticating).
fn recorded_session<'s>(
  base_path: &'s str,
  user: Option<&'s str>,
  authz: Option<(&'s authz::Authz, &'s [u8])>,
) -> Session<'s> {
  Session {
    base_path,
    repository_url: REPOSITORY,
    filesystem: "fixture",
    user,
    anonymous: authz::Access::None,
    authenticated: authz::Access::Write,
    can_authenticate: true,
    authz,
  }
}

/// A `commit`'s parameters: a log message, the lock tokens given, keep-locks false, no revision properties.
fn commit_params(tokens: &[(&'static [u8], &'static [u8])]) -> Vec<Value<'static>> {
  let pairs = tokens
    .iter()
    .map(|(path, token)| Value::List(vec![Value::String(path), Value::String(token)]));
  vec![
    Value::String(b"log"),
    Value::List(pairs.collect()),
    Value::Word("false"),
  ]
}

/// A start of the transaction `3-1`.
fn start(authenticated_now: bool) -> Start {
  Start {
    transaction: "3-1".to_owned(),
    now: AprTime(0),
    room: ROOM,
    meta_room: ROOM,
    authenticated_now,
  }
}

/// What a commit began as, every error of the failure it wrote, if any, and what it wrote.
type Began = (&'static str, Option<Vec<(u64, String)>>, Vec<u8>);

/// Begins a commit on `session` with `params`.
fn begun(session: &Session<'_>, params: &[Value<'_>], now: bool) -> Began {
  let mut out = Vec::new();
  let kind = match commit(params, session, start(now), &mut out).unwrap() {
    Begun::Driving(_) => "driving",
    Begun::Authenticate => "authenticate",
    Begun::Answered => "answered",
    Begun::Close => "close",
  };
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  (kind, failure, out)
}

/// A-655 (`serve.c` `must_have_access` 807-850, `lookup_access` 760-791). Do: begin a commit on an anonymous session
/// whose `svnserve.conf` lets only the authenticated write, then again as alice once she authenticated. Expect: the
/// first asks the client to authenticate, writing nothing; the second drives, writing `( success ( ) )` alone, no
/// trivial authentication request after a real one.
#[test]
fn an_anonymous_session_authenticates_for_write_before_its_commit() {
  let params = commit_params(&[]);
  let anonymous = recorded_session("/trunk/project", None, None);
  assert_eq!(
    begun(&anonymous, &params, false),
    ("authenticate", None, Vec::new())
  );
  let alice = recorded_session("/trunk/project", Some("alice"), None);
  let driving = ("driving", None, b"( success ( ) ) ".to_vec());
  assert_eq!(begun(&alice, &params, true), driving);
}

/// The rules of `text`, read whole.
fn ruled(text: &'static [u8]) -> authz::Authz {
  authz::Authz::parse(text, None, authz::Bounds::of(text, None)).unwrap()
}

/// A-655 (`serve.c` 840-844 and `add_lock_tokens` 1388-1390). Do: begin commits as alice where she may not write: her
/// `auth-access` only reads; the rules let her read alone; a lock token on a file the rules let her read alone.
/// Expect: each refused "Authorization failed" (`E170001`), the last after the trivial authentication request.
#[test]
fn a_commit_alice_may_not_write_is_refused_authorization() {
  let refused = Some(vec![(170_001, "Authorization failed".to_owned())]);
  let mut reading = recorded_session("/trunk/project", Some("alice"), None);
  reading.authenticated = authz::Access::Read;
  let (kind, failure, _) = begun(&reading, &commit_params(&[]), false);
  assert_eq!((kind, failure), ("answered", refused.clone()));
  let read_only = ruled(b"[/]\nalice = r\n");
  let only = recorded_session("/trunk/project", Some("alice"), Some((&read_only, b"repo")));
  assert_eq!(begun(&only, &commit_params(&[]), false).1, refused.clone());
  let file = ruled(b"[/]\nalice = rw\n[/trunk/project/a.txt]\nalice = r\n");
  let locked = recorded_session("/trunk/project", Some("alice"), Some((&file, b"repo")));
  let token = commit_params(&[(b"a.txt", b"opaquelocktoken:x")]);
  let (kind, failure, out) = begun(&locked, &token, false);
  assert_eq!((kind, failure), ("answered", refused));
  assert!(out.starts_with(b"( success ( ( ) 0: ) ) "));
}

/// A property change of the session's directory over the repository after `edit` (revision 3), then `close-edit`.
const DIRECTORY_PROPERTY: &[u8] = b"( open-root ( ( 3 ) 2:d0 ) ) \
( change-dir-prop ( 2:d0 6:colour ( 4:blue ) ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";

/// Alice's drive at `base_path` as transaction `3-1`, beginning with `revision_properties`.
fn alice_setup(base_path: &str, revision_properties: Vec<(Vec<u8>, Vec<u8>)>) -> Setup {
  Setup {
    base_path: base_path.to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "3-1".to_owned(),
    locks: CommitLocks {
      user: Some("alice".to_owned()),
      ..CommitLocks::default()
    },
    now: AprTime(0),
    room: ROOM,
    rules: None,
    revision_properties,
  }
}

/// The hooks a drive of `commands` over `replay` waited for, each passed as it came due, and how its last step ended.
fn hooks_met(
  replay: &Replay,
  drive: &mut Drive,
  commands: &[u8],
  out: &mut Vec<u8>,
) -> (Vec<Due>, Last) {
  let mut dues = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(commands) {
    let records = &replay.repository;
    let mut step = drive
      .command(
        records.index(),
        &replay.green(),
        records.locks(),
        &replay.texts,
        &item,
        out,
      )
      .unwrap();
    if let Step::Hook(due) = step {
      dues.push(due);
      step = replay.resume(drive, Ok(()), out);
    }
    last = kind_of(&step);
  }
  (dues, last)
}

/// A-661 (`commit.c` `open_root` 437-441 and `close_edit` 816; `fs-wrap.c` `svn_repos_fs_begin_txn_for_commit2`
/// 151-178 and `svn_repos_fs_commit_txn` 69-71). Do: drive a property change of `/trunk/project` over the repository
/// after `edit`, passing each hook as it comes due. Expect: `open-root` waits for start-commit and `close-edit` for
/// pre-commit, each naming the transaction and writing nothing, and the drive goes on after each to its acceptance.
#[test]
fn start_commit_and_pre_commit_are_waited_for_where_svnserve_runs_them() {
  let replay = replayed_until("edit-large");
  let mut drive = Drive::new(alice_setup("/trunk/project", Vec::new()));
  let mut out = Vec::new();
  let met = hooks_met(&replay, &mut drive, DIRECTORY_PROPERTY, &mut out);
  let transaction = "3-1".to_owned();
  let dues = vec![
    Due::StartCommit {
      transaction: transaction.clone(),
    },
    Due::PreCommit { transaction },
  ];
  assert_eq!((met, out), ((dues, Last::Accepted), Vec::new()));
}

/// The errors a hook refused with, as the hook glue hands them over.
fn hook_errors(hook: &str) -> Vec<(u32, String)> {
  vec![
    (
      165_001,
      format!("Commit blocked by {hook} hook (exit code 1) with output:\nno"),
    ),
    (165_001, "and a second error beneath it".to_owned()),
  ]
}

/// The failure a drive wrote, every error of it, and how the drive ended: `commands` handed in, the hook at `refused`
/// answering with [`hook_errors`] and every other hook passing, then `abort-edit`.
fn refused_by_hook(replay: &Replay, refused: &str) -> (Option<Vec<(u64, String)>>, Vec<Last>) {
  let mut drive = Drive::new(alice_setup("/trunk/project", Vec::new()));
  let mut out = Vec::new();
  let mut steps = Vec::new();
  for (item, _) in items(DIRECTORY_PROPERTY)
    .into_iter()
    .chain(items(b"( abort-edit ( ) ) "))
  {
    let records = &replay.repository;
    let mut step = drive
      .command(
        records.index(),
        &replay.green(),
        records.locks(),
        &replay.texts,
        &item,
        &mut out,
      )
      .unwrap();
    if let Step::Hook(due) = step {
      let hook = match due {
        Due::StartCommit { .. } => "start-commit",
        Due::PreCommit { .. } => "pre-commit",
        // Every base is held here: no delta waits for one.
        Due::Text { .. } => "text",
      };
      let answer = if hook == refused {
        Err(hook_errors(hook))
      } else {
        Ok(())
      };
      step = replay.resume(&mut drive, answer, &mut out);
    }
    steps.push(kind_of(&step));
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  (failure, steps)
}

/// The errors `hook`'s refusal is written with.
fn written(hook: &str) -> Option<Vec<(u64, String)>> {
  let errors = hook_errors(hook).into_iter();
  Some(
    errors
      .map(|(code, words)| (u64::from(code), words))
      .collect(),
  )
}

/// A-661 (`fs-wrap.c` 172-178 and 69-71; `editorp.c` 1149-1208). Do: drive the property change of `/trunk/project`
/// with start-commit refusing, then again with start-commit passing and pre-commit refusing, `abort-edit` last each
/// time. Expect: the refusal written as the failure of the command that waited, every error the hook gave in its
/// order; each item after it dropped until `abort-edit` ends the drive; nothing accepted.
#[test]
fn a_hook_that_refuses_is_the_failure_of_the_command_that_waited() {
  let replay = replayed_until("edit-large");
  let (failure, steps) = refused_by_hook(&replay, "start-commit");
  let after_start = vec![
    Last::Refused,
    Last::Dropped,
    Last::Dropped,
    Last::Dropped,
    Last::Ended,
  ];
  assert_eq!((failure, steps), (written("start-commit"), after_start));
  let (failure, steps) = refused_by_hook(&replay, "pre-commit");
  let after_pre = vec![
    Last::Taken,
    Last::Taken,
    Last::Taken,
    Last::Refused,
    Last::Ended,
  ];
  assert_eq!((failure, steps), (written("pre-commit"), after_pre));
}

/// A drive of `open-root` alone with `revision_properties`: the failure it wrote, if any, and its step.
fn opened_with(
  replay: &Replay,
  revision_properties: &[(&[u8], &[u8])],
) -> (Option<Vec<(u64, String)>>, Last) {
  let owned = revision_properties
    .iter()
    .map(|(name, value)| (name.to_vec(), value.to_vec()))
    .collect();
  let mut drive = Drive::new(alice_setup("/trunk/project", owned));
  let mut out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(b"( open-root ( ( 3 ) 2:d0 ) ) ") {
    let records = &replay.repository;
    let step = drive
      .command(
        records.index(),
        &replay.green(),
        records.locks(),
        &replay.texts,
        &item,
        &mut out,
      )
      .unwrap();
    last = kind_of(&step);
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  (failure, last)
}

/// A-655 (`fs-wrap.c` `svn_repos_fs_change_txn_props` 344-357, which `svn_repos_fs_begin_txn_for_commit2` calls at
/// 160-164 before start-commit; `svn_repos__validate_prop` 202-263). Do: begin drives whose revision properties hold an
/// `svn:log` with a carriage return, an `svn:date` that is no date, and a regular property with a carriage return.
/// Expect: the first two refused at `open-root` with every error `svnserve` writes, no hook due; the third waits for
/// start-commit.
#[test]
fn a_revision_property_svnserve_refuses_is_refused_at_open_root() {
  let replay = replayed_until("edit-large");
  let carriage = opened_with(&replay, &[(b"svn:log".as_slice(), b"a\r\n".as_slice())]);
  let eol = vec![
    (125_005, "Invalid property value".to_owned()),
    (
      125_017,
      "Cannot accept non-LF line endings in 'svn:log' property".to_owned(),
    ),
  ];
  assert_eq!(carriage, (Some(eol), Last::Refused));
  let dated = opened_with(
    &replay,
    &[
      (b"svn:date".as_slice(), b"bad".as_slice()),
      (b"svn:log".as_slice(), b"ok".as_slice()),
    ],
  );
  let bogus = vec![
    (125_005, "Wrong or unexpected property value".to_owned()),
    (125_003, "Bogus date".to_owned()),
  ];
  assert_eq!(dated, (Some(bogus), Last::Refused));
  let regular = opened_with(&replay, &[(b"colour".as_slice(), b"a\r\n".as_slice())]);
  assert_eq!(regular, (None, Last::Hook));
}

/// A-661 (`Drive::command`, `Drive::resume`). Do: hand a drive its next item while start-commit is due; and resume a
/// drive no hook paused. Expect: each ends the drive, nothing written.
#[test]
fn an_item_while_a_hook_is_due_or_a_resume_with_none_ends_the_drive() {
  let replay = replayed_until("edit-large");
  let records = &replay.repository;
  let mut drive = Drive::new(alice_setup("/trunk/project", Vec::new()));
  let mut out = Vec::new();
  let mut steps = Vec::new();
  for (item, _) in items(DIRECTORY_PROPERTY).into_iter().take(2) {
    let step = drive.command(
      records.index(),
      &replay.green(),
      records.locks(),
      &replay.texts,
      &item,
      &mut out,
    );
    steps.push(kind_of(&step.unwrap()));
  }
  let mut idle = Drive::new(alice_setup("/trunk/project", Vec::new()));
  steps.push(kind_of(&replay.resume(&mut idle, Ok(()), &mut out)));
  assert_eq!(
    (steps, out),
    (vec![Last::Hook, Last::Close, Last::Close], Vec::new())
  );
}

/// The work a drive of `commands` at `base_path` over `replay` accepted, each hook passed.
fn accepted_work(replay: &Replay, base_path: &str, commands: &[u8]) -> Work {
  let mut drive = Drive::new(alice_setup(base_path, Vec::new()));
  let mut out = Vec::new();
  let mut accepted = None;
  for (item, _) in items(commands) {
    if let Step::Accepted(work) = replay.command(&mut drive, &item, &mut out) {
      accepted = Some(*work);
    }
  }
  accepted.unwrap()
}

/// A-655 (§4.17.4 item 3.5; `transaction.c` `commit_body` 3784-3786). Do: over the repository after `edit`, accept a
/// property change of `/trunk/project` and one of `/trunk/project/sub`, both judged at revision 3; commit the second
/// through the step, then the first as it was judged. Expect: the second is revision 4; the records refuse the first as
/// FSFS's `commit_body` refuses a transaction whose base moved, "Transaction out of date" (`E160028`), holding revision
/// 4 alone. The owner's step judges such a work again at the head by position before the records see it, as
/// `svn_fs_fs__commit_txn` merges again (part 2b).
#[test]
fn a_revision_judged_at_a_moved_head_is_refused_by_the_records() {
  let mut replay = replayed_until("edit-large");
  let first = accepted_work(&replay, "/trunk/project", DIRECTORY_PROPERTY);
  let second = accepted_work(&replay, "/trunk/project/sub", DIRECTORY_PROPERTY);
  let now = AprTime(1_795_073_195_123_456);
  let second = RevisionToCommit::of_work(second, now).unwrap();
  assert_eq!(replay.repository.commit(second), Ok(4));
  let first = RevisionToCommit::of_work(first, now).unwrap();
  let refusal = replay.repository.commit(first).unwrap_err();
  let answered = (refusal.subversion_code(), refusal.message());
  assert_eq!(answered, (160_028, "Transaction out of date".to_owned()));
  assert_eq!(
    refusal,
    StepRefusal::OutOfDate {
      head: 3,
      youngest: 4
    }
  );
  let changed: Vec<String> = replay
    .repository
    .index()
    .changes(4)
    .unwrap()
    .iter()
    .map(|row| row.path.clone())
    .collect();
  assert_eq!(
    (replay.repository.youngest(), changed),
    (4, vec!["/trunk/project/sub".to_owned()])
  );
}

/// The commit locks of a drive of alice's, as [`alice_setup`] gives them.
fn alices_locks() -> CommitLocks {
  alice_setup("/", Vec::new()).locks
}

/// A-655 part 2b (`tree.c` `svn_fs_fs__commit_txn` 2255-2310: FSFS merges a transaction whose base moved again with the
/// youngest and commits it). Do: over the repository after `edit`, accept a property change of `/trunk/project` and one
/// of `/trunk/project/sub`, both judged at revision 3; commit the second; check the first through the step's check of a
/// work (`check_work`) and apply it. Expect: the first merged again at revision 4, no conflict found (the head changed
/// a node beneath the directory whose properties it changes, keeping its identities), committed as revision 5 on
/// revision 4, its rows its own.
#[test]
fn t_a655_a_work_judged_at_a_moved_head_is_merged_again_and_lands() {
  let mut replay = replayed_until("edit-large");
  let first = accepted_work(&replay, "/trunk/project", DIRECTORY_PROPERTY);
  let second = accepted_work(&replay, "/trunk/project/sub", DIRECTORY_PROPERTY);
  let now = AprTime(1_795_073_195_123_456);
  let second = RevisionToCommit::of_work(second, now).unwrap();
  assert_eq!(replay.repository.commit(second), Ok(4));
  let first = RevisionToCommit::of_work(first, now).unwrap();
  let rows = first.record.changes.clone();
  let checked = replay
    .repository
    .check_work(first, &alices_locks(), now)
    .unwrap();
  assert_eq!(checked.revision(), 5);
  assert_eq!(replay.repository.apply(checked), Ok(5));
  let committed = replay.repository.index().changes(5).unwrap().to_vec();
  let mut sorted = rows;
  sorted.sort_by(|left, right| left.path.cmp(&right.path));
  assert_eq!(committed, sorted);
}

/// A-655 part 2b (`tree.c` `merge()` 1946, rule 3, met by the merge again). Do: over the repository after `edit`, accept
/// two property changes of `/trunk/project`, both judged at revision 3; commit the second; check the first through
/// `check_work`. Expect: refused as the drive's verdict refuses it, "Conflict at '/trunk/project'" (`E160024`), the
/// head having changed the directory's property list since; the repository at revision 4.
#[test]
fn t_a655_a_moved_work_that_conflicts_is_refused_in_the_verdicts_words() {
  let mut replay = replayed_until("edit-large");
  let first = accepted_work(&replay, "/trunk/project", DIRECTORY_PROPERTY);
  let second = accepted_work(&replay, "/trunk/project", DIRECTORY_PROPERTY);
  let now = AprTime(1_795_073_195_123_456);
  let second = RevisionToCommit::of_work(second, now).unwrap();
  assert_eq!(replay.repository.commit(second), Ok(4));
  let first = RevisionToCommit::of_work(first, now).unwrap();
  let refusal = replay
    .repository
    .check_work(first, &alices_locks(), now)
    .unwrap_err();
  let conflict = CommitRefusal::Conflict {
    path: "/trunk/project".to_owned(),
    kind: crate::commit::ConflictKind::PropertiesChanged,
  };
  let answered = (refusal.subversion_code(), refusal.message());
  assert_eq!(
    answered,
    (160_024, "Conflict at '/trunk/project'".to_owned())
  );
  assert_eq!(
    (refusal, replay.repository.youngest()),
    (
      StepRefusal::Verdict {
        refusal: conflict,
        user: Some("alice".to_owned()),
      },
      4
    )
  );
}

/// What a hook read of the transaction: its name, its base, its revision properties and the paths of its rows.
type HookRead = (String, Revision, Vec<(Vec<u8>, Vec<u8>)>, Vec<String>);

/// What pre-commit reads of a drive of `commands` with `begun` as its revision properties, every hook passed, and the
/// revision properties of the work accepted.
fn read_at_pre_commit(
  replay: &Replay,
  begun: Vec<(Vec<u8>, Vec<u8>)>,
  commands: &[u8],
) -> (Option<HookRead>, Option<PropertyPairs>) {
  let mut drive = Drive::new(alice_setup("/trunk/project", begun));
  let mut out = Vec::new();
  let (mut read, mut accepted) = (None, None);
  for (item, _) in items(commands) {
    let records = &replay.repository;
    let mut step = drive
      .command(
        records.index(),
        &replay.green(),
        records.locks(),
        &replay.texts,
        &item,
        &mut out,
      )
      .unwrap();
    if let Step::Hook(due) = step {
      if let Due::PreCommit { .. } = due {
        let pending = drive.pending();
        let rows: Vec<String> = pending.rows.keys().cloned().collect();
        let properties = pending.revision_properties.to_vec();
        read = Some((
          pending.transaction.to_owned(),
          pending.base,
          properties,
          rows,
        ));
      }
      step = replay.resume(&mut drive, Ok(()), &mut out);
    }
    if let Step::Accepted(work) = step {
      accepted = Some(work.revision_properties);
    }
  }
  (read, accepted)
}

/// A-661 (`fs-wrap.c` `svn_repos_fs_commit_txn` 69-89: pre-commit reads the transaction, its ephemeral properties
/// among its revision properties, and they are removed before the commit). Do: drive the property change of
/// `/trunk/project`, begun with `svn:log` and `svn:txn-user-agent`, reading the transaction while pre-commit is due.
/// Expect: pre-commit reads the transaction's name, its base 3, both properties and its one row; the accepted work
/// keeps `svn:log` alone.
#[test]
fn pre_commit_reads_the_transaction_whose_work_drops_its_ephemeral_properties() {
  let replay = replayed_until("edit-large");
  let log = (b"svn:log".to_vec(), b"x".to_vec());
  let agent = (b"svn:txn-user-agent".to_vec(), b"SVN/1.15.0".to_vec());
  let begun = vec![log.clone(), agent.clone()];
  let (read, accepted) = read_at_pre_commit(&replay, begun, DIRECTORY_PROPERTY);
  let rows = vec!["/trunk/project".to_owned()];
  let expected = ("3-1".to_owned(), 3, vec![log.clone(), agent], rows);
  assert_eq!((read, accepted), (Some(expected), Some(vec![log])));
}

/// A-730 (`hooks.c` `lock_token_content`; `serve.c` `add_lock_tokens` hands the filesystem each path as the client sent
/// it). Do: read pre-commit's lock tokens off a transaction whose session is based at `/trunk/with space`, presenting
/// tokens for two files beneath it, and off one based at the root. Expect: each path relative to its base, as the
/// client wrote it (`b.txt` for `/trunk/with space/b.txt`, A-623's recording), in path order; at the root, the path
/// without its leading slash.
#[test]
fn pre_commits_lock_tokens_name_each_path_as_the_client_sent_it() {
  let presented: BTreeMap<String, String> = [
    ("/trunk/with space/b.txt", "opaquelocktoken:b"),
    ("/trunk/with space/sub/c.txt", "opaquelocktoken:c"),
  ]
  .into_iter()
  .map(|(path, token)| (path.to_owned(), token.to_owned()))
  .collect();
  let (rows, texts, property_lists) = (
    BTreeMap::new(),
    std::collections::BTreeSet::new(),
    BTreeMap::new(),
  );
  let pending = |base_path| Pending {
    transaction: "0-0",
    base: 0,
    revision_properties: &[],
    rows: &rows,
    texts: &texts,
    property_lists: &property_lists,
    base_path,
    presented: &presented,
    keep_locks: false,
  };
  let pair = |path: &str, token: &str| (path.to_owned(), token.to_owned());
  assert_eq!(
    pending("/trunk/with space").lock_tokens(),
    vec![
      pair("b.txt", "opaquelocktoken:b"),
      pair("sub/c.txt", "opaquelocktoken:c")
    ]
  );
  assert_eq!(
    pending("/").lock_tokens(),
    vec![
      pair("trunk/with space/b.txt", "opaquelocktoken:b"),
      pair("trunk/with space/sub/c.txt", "opaquelocktoken:c")
    ]
  );
}

/// Shape: the request room of the large-text test's drive, far below its text: room for the window being read (a
/// window's svndiff arrives whole before it is applied, at most about [`crate::svndiff::WINDOW_LIMIT`] of new data and
/// its instructions) with a chunk of the next, a quarter of the text.
const SMALL_ROOM: usize = 256 << 10;

/// Shape: the large-text test's text, in deltifier windows (`SVN_DELTA_WINDOW_SIZE`): 1 MB, four times the room.
const LARGE_TEXT_WINDOWS: usize = 10;

/// Shape: the bytes of svndiff one `textdelta-chunk` carries in the large-text test, as a client splits a delta.
const CHUNK: usize = 16 << 10;

/// §4.17.1 "A push's intake", rules 1 and 2 (main's order of 2026-11-20: stock svn's 500 MB commit was refused E210009
/// by one request's room, its texts held whole). Do: over an empty repository, with a drive whose request room is
/// [`SMALL_ROOM`], add a file whose [`LARGE_TEXT_WINDOWS`]-window text of noisy bytes arrives as svndiff in [`CHUNK`]
/// pieces, then close the edit. Expect: the work accepted, its one text named by the bytes' BLAKE3 and sealed in the
/// sink whole, no text left staged; the drive never held more than the room. Before, the drive held the text and was
/// refused `Room` (E210009) as the text passed the room.
#[test]
fn a_text_larger_than_the_request_room_is_streamed_into_the_sink_and_accepted() {
  use crate::svndiff::{Compression, Encoder, Version, WINDOW_LIMIT, deltas};
  let replay = Replay::new();
  let window = usize::try_from(WINDOW_LIMIT).unwrap();
  let mut state = 7u64;
  let text: Vec<u8> = (0..LARGE_TEXT_WINDOWS * window)
    .map(|_| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state.to_le_bytes()[0]
    })
    .collect();
  let mut encoder = Encoder::new(Version::Zero);
  let mut svndiff = encoder.header().to_vec();
  let room = std::num::NonZeroUsize::new(window).unwrap();
  for made in deltas(&[], &text, room).unwrap() {
    encoder
      .window(&made, Compression::Stored, &mut svndiff)
      .unwrap();
  }
  let mut commands = b"( open-root ( ( 0 ) 2:d0 ) ) ( add-file ( 7:big.bin 2:d0 2:c1 ( ) ) ) \
( apply-textdelta ( 2:c1 ( ) ) ) "
    .to_vec();
  for piece in svndiff.chunks(CHUNK) {
    commands.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", piece.len()).as_bytes());
    commands.extend_from_slice(piece);
    commands.extend_from_slice(b" ) ) ");
  }
  commands.extend_from_slice(
    b"( textdelta-end ( 2:c1 ) ) ( close-file ( 2:c1 ( ) ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
  );
  let mut setup = alice_setup("/", Vec::new());
  setup.room = SMALL_ROOM;
  let mut drive = Drive::new(setup);
  let mut out = Vec::new();
  let mut accepted = None;
  for (item, _) in items(&commands) {
    match replay.command(&mut drive, &item, &mut out) {
      Step::Accepted(work) => accepted = Some(*work),
      Step::Refused => panic!("refused: {}", String::from_utf8_lossy(&out)),
      _ => {}
    }
  }
  let work = accepted.expect("the work accepted");
  let identity = *blake3::hash(&text).as_bytes();
  assert_eq!(
    work.texts.iter().copied().collect::<Vec<_>>(),
    vec![identity]
  );
  let sealed = TextSink::sealed(&replay.texts, &identity).map(|bytes| bytes.into_owned());
  assert!(
    sealed.as_deref() == Some(text.as_slice()),
    "the text sealed whole"
  );
  assert_eq!(replay.texts.staged_count(), 0);
}

/// Encodes a single-file add or edit commit command stream with a Stored svndiff0 delta from `source` to `target`.
fn single_file_edit_commands(open_prefix: &[u8], source: &[u8], target: &[u8]) -> Vec<u8> {
  use crate::svndiff::{Compression, Encoder, Version, deltas};
  let mut enc = Encoder::new(Version::Zero);
  let mut diff = enc.header().to_vec();
  let room = std::num::NonZeroUsize::new(1 << 16).unwrap();
  for win in deltas(source, target, room).unwrap() {
    enc.window(&win, Compression::Stored, &mut diff).unwrap();
  }
  let mut cmds = open_prefix.to_vec();
  cmds.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", diff.len()).as_bytes());
  cmds.extend_from_slice(&diff);
  cmds.extend_from_slice(
    b" ) ) ( textdelta-end ( 2:c1 ) ) ( close-file ( 2:c1 ( ) ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
  );
  cmds
}

/// Test `Green` that initially withholds one base text (`missing_id`) until `brought` is set.
struct AwayGreen<'a> {
  inner: &'a crate::migration::Repository,
  missing_id: ContentIdentity,
  base_bytes: Vec<u8>,
  brought: std::cell::Cell<bool>,
}

impl Green for AwayGreen<'_> {
  fn text(&self, identity: &ContentIdentity) -> Option<std::borrow::Cow<'_, [u8]>> {
    if *identity == self.missing_id {
      return self
        .brought
        .get()
        .then_some(std::borrow::Cow::Borrowed(self.base_bytes.as_slice()));
    }
    self.inner.text(identity)
  }

  fn properties(&self, identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    Green::properties(self.inner, identity)
  }

  fn name_text(&self, text: &[u8]) -> ContentIdentity {
    self.inner.name_text(text)
  }

  fn name_properties(&self, properties: &[(Vec<u8>, Vec<u8>)]) -> ContentIdentity {
    self.inner.name_properties(properties)
  }
}

/// Commits an initial `a.txt` revision with `base` bytes into `replay`'s repository.
fn commit_initial_file(replay: &mut Replay, base: &[u8]) {
  let cmds1 = single_file_edit_commands(
    b"( open-root ( ( 0 ) 2:d0 ) ) ( add-file ( 5:a.txt 2:d0 2:c1 ( ) ) ) ( apply-textdelta ( 2:c1 ( ) ) ) ",
    &[],
    base,
  );
  let mut drive1 = Drive::new(alice_setup("/", Vec::new()));
  let mut out = Vec::new();
  let mut work1 = None;
  for (item, _) in items(&cmds1) {
    if let Step::Accepted(work) = replay.command(&mut drive1, &item, &mut out) {
      work1 = Some(*work);
    }
  }
  let rev1 =
    crate::commit::revision::Revision::of_work(work1.expect("r1 accepted"), AprTime(1_000_000))
      .unwrap();
  replay.repository.commit(rev1).unwrap();
}

/// Records an accepted work unit from `step` or panics on an unexpected refusal.
fn record_step_outcome(step: Step, out: &[u8], accepted: &mut Option<Work>) {
  match step {
    Step::Accepted(work) => *accepted = Some(*work),
    Step::Refused => panic!("unexpected refusal: {}", String::from_utf8_lossy(out)),
    _ => {}
  }
}

/// C2 stage B part 2 / A-760 (b) 4d: editing a file whose landed base text was let go (`Green::text` returns `None`).
/// Do: apply an svndiff copy-from-source delta against an away base text, verify the drive pauses with
/// `Step::Hook(Due::Text { identity })` without duplicating pending bytes, bring the base text back into the green,
/// resume the paused chunk, and close the edit. Expect: accepted work producing the exact patched target text.
#[test]
fn editing_an_away_base_text_pauses_with_due_text_then_succeeds_on_resume() {
  let base = b"hello world from landed revision one\n".to_vec();
  let updated = b"hello world from landed revision two!\n".to_vec();
  let mut replay = Replay::new();
  commit_initial_file(&mut replay, &base);
  let base_id = *blake3::hash(&base).as_bytes();

  let cmds2 = single_file_edit_commands(
    b"( open-root ( ( 1 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 1 ) ) ) ( apply-textdelta ( 2:c1 ( ) ) ) ",
    &base,
    &updated,
  );
  let away = AwayGreen {
    inner: &replay.repository,
    missing_id: base_id,
    base_bytes: base,
    brought: std::cell::Cell::new(false),
  };
  let texts2 = HeldTexts::new();
  let mut drive2 = Drive::new(alice_setup("/", Vec::new()));
  let mut out = Vec::new();
  let mut needed_seen = 0_usize;
  let mut accepted = None;
  for (item, _) in items(&cmds2) {
    let step = drive2
      .command(
        replay.repository.index(),
        &away,
        replay.repository.locks(),
        &texts2,
        &item,
        &mut out,
      )
      .unwrap();
    if let Step::Hook(due) = step {
      if let Due::Text { identity } = due {
        assert_eq!(identity, base_id);
        needed_seen += 1;
        away.brought.set(true);
      }
      let resumed = drive2
        .resume(
          replay.repository.index(),
          &away,
          replay.repository.locks(),
          &texts2,
          Ok(()),
          &mut out,
        )
        .unwrap();
      record_step_outcome(resumed, &out, &mut accepted);
    } else {
      record_step_outcome(step, &out, &mut accepted);
    }
  }
  assert_eq!(needed_seen, 1, "must pause once for away base text");
  let work2 = accepted.expect("r2 accepted after bring-back");
  let updated_id = *blake3::hash(&updated).as_bytes();
  assert!(work2.texts.contains(&updated_id));
  assert_eq!(
    TextSink::sealed(&texts2, &updated_id).as_deref(),
    Some(updated.as_slice())
  );
}

/// Round-12 P4 (`presented_locks` delete-only principal): Do lock `/a.txt` as `alice`, configure
/// `CommitRules::Policy` with `Allow Read /`, `Deny Submit /`, `Deny Rewrite /`, `Allow Delete /`,
/// and present the lock token in `commit_with_rules`. Expect: lock-token presentation succeeds and
/// `delete-entry` on `/a.txt` accepts cleanly, while `open-file` + `apply-textdelta` (modify) on
/// `/a.txt` is still refused (`220004` `Access denied`).
#[test]
fn round12_p4_presented_locks_allows_delete_only_principal_to_delete_locked_file() {
  use crate::authz::ReadPathRule;
  let mut replay = Replay::new();
  commit_initial_file(&mut replay, b"locked-body\n");
  let lock_token = crate::lock::LockToken::drawn([0x42; crate::lock::UUID_BYTES]);
  let token = lock_token.as_str().to_owned();
  replay
    .repository
    .apply_lock_entries(&[crate::lock::LockEntry::Set(crate::lock::Lock {
      path: "/a.txt".to_owned(),
      token: lock_token,
      owner: "alice".to_owned(),
      comment: None,
      is_dav_comment: false,
      created: AprTime(1_000_000),
      expires: None,
    })])
    .unwrap();

  let allow_root = [ReadPathRule {
    segments: Vec::new(),
    allow: true,
  }];
  let delete_only_rules = || CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(false, &allow_root),
    submit: authz::PrincipalRules::deny_all(),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&allow_root),
  };
  let session = recorded_session("/", Some("alice"), None);
  let params = vec![
    Value::String(b"log"),
    Value::List(vec![Value::List(vec![
      Value::String(b"a.txt"),
      Value::String(token.as_bytes()),
    ])]),
    Value::Word("false"),
  ];

  // 1. Delete-only principal presents lock token and deletes the locked file cleanly.
  let mut begin_out = Vec::new();
  let Begun::Driving(mut del_drive) = commit_with_rules(
    &params,
    &session,
    start(true),
    Some(delete_only_rules()),
    &mut begin_out,
  )
  .unwrap() else {
    panic!(
      "delete-only principal must be allowed to present lock token: {}",
      String::from_utf8_lossy(&begin_out)
    );
  };
  let mut del_out = Vec::new();
  let mut accepted = None;
  let del_cmds =
    b"( open-root ( ( 1 ) 2:d0 ) ) ( delete-entry ( 5:a.txt ( 1 ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  for (item, _) in items(del_cmds) {
    let step = replay.command(&mut del_drive, &item, &mut del_out);
    record_step_outcome(step, &del_out, &mut accepted);
  }
  assert!(
    accepted.is_some(),
    "delete-entry of locked file must accept"
  );

  // 2. Same delete-only principal presenting the lock token is STILL refused modify (`apply-textdelta`).
  let mut mod_begin_out = Vec::new();
  let Begun::Driving(mut mod_drive) = commit_with_rules(
    &params,
    &session,
    start(true),
    Some(delete_only_rules()),
    &mut mod_begin_out,
  )
  .unwrap() else {
    panic!(
      "delete-only principal commit setup failed: {}",
      String::from_utf8_lossy(&mod_begin_out)
    );
  };
  let mut mod_out = Vec::new();
  let mod_cmds =
    b"( open-root ( ( 1 ) 2:d0 ) ) ( open-file ( 5:a.txt 2:d0 2:c1 ( 1 ) ) ) ( apply-textdelta ( 2:c1 ( ) ) ) ";
  let mut refused = false;
  for (item, _) in items(mod_cmds) {
    if matches!(
      replay.command(&mut mod_drive, &item, &mut mod_out),
      Step::Refused
    ) {
      refused = true;
      break;
    }
  }
  assert!(
    refused,
    "delete-only principal must still be refused modify: {}",
    String::from_utf8_lossy(&mod_out)
  );
  let errors = items(&mod_out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  assert_eq!(
    errors,
    Some(vec![(220_004, "Access denied".to_owned())]),
    "modify refusal must be SVN_ERR_AUTHZ_UNWRITABLE (220004)"
  );
}

/// Builds a `ReadPathRule` from slash-separated `path` and `allow` flag.
fn path_rule(path: &str, allow: bool) -> crate::authz::ReadPathRule {
  let segments = path
    .split('/')
    .filter(|seg| !seg.is_empty())
    .map(|seg| crate::authz::PolicySegment::Literal(seg.as_bytes().into()))
    .collect();
  crate::authz::ReadPathRule { segments, allow }
}

/// Drives `cmds` through `Drive` on `replay` with `rules`, returning either the accepted `Work` or
/// the Subversion error pairs emitted on refusal.
fn drive_with_rules(
  replay: &mut Replay,
  rules: Option<CommitRules>,
  cmds: &[u8],
) -> Result<Work, Vec<(u64, String)>> {
  let mut setup = alice_setup("/", Vec::new());
  setup.rules = rules;
  let mut drive = Drive::new(setup);
  let mut out = Vec::new();
  let mut accepted = None;
  for (item, _) in items(cmds) {
    match replay.command(&mut drive, &item, &mut out) {
      Step::Accepted(work) => accepted = Some(*work),
      Step::Refused => {
        let errs = items(&out)
          .into_iter()
          .find_map(|(item, _)| errors_of(&item))
          .unwrap_or_default();
        return Err(errs);
      }
      _ => {}
    }
  }
  Ok(accepted.expect("drive finished without Accepted or Refused"))
}

/// Seeds a multi-directory tree for Round-14 `R13-B2` tests: `/dir/sub/f.txt`,
/// `/dir-ctrl/sub/f.txt`, `/blocked/sub/f.txt`, `/src/sub/a.txt`, and `/empty-src`.
fn seed_r13_b2_tree(replay: &mut Replay) {
  let cmds = b"( open-root ( ( 0 ) 2:d0 ) ) \
    ( add-dir ( 3:dir 2:d0 2:d1 ( ) ) ) \
    ( add-dir ( 7:dir/sub 2:d1 2:d2 ( ) ) ) \
    ( add-file ( 13:dir/sub/f.txt 2:d2 2:f1 ( ) ) ) ( close-file ( 2:f1 ( ) ) ) \
    ( close-dir ( 2:d2 ) ) ( close-dir ( 2:d1 ) ) \
    ( add-dir ( 8:dir-ctrl 2:d0 2:d3 ( ) ) ) \
    ( add-dir ( 12:dir-ctrl/sub 2:d3 2:d4 ( ) ) ) \
    ( add-file ( 18:dir-ctrl/sub/f.txt 2:d4 2:f2 ( ) ) ) ( close-file ( 2:f2 ( ) ) ) \
    ( close-dir ( 2:d4 ) ) ( close-dir ( 2:d3 ) ) \
    ( add-dir ( 7:blocked 2:d0 2:d5 ( ) ) ) \
    ( add-dir ( 11:blocked/sub 2:d5 2:d6 ( ) ) ) \
    ( add-file ( 17:blocked/sub/f.txt 2:d6 2:f3 ( ) ) ) ( close-file ( 2:f3 ( ) ) ) \
    ( close-dir ( 2:d6 ) ) ( close-dir ( 2:d5 ) ) \
    ( add-dir ( 3:src 2:d0 2:d7 ( ) ) ) \
    ( add-dir ( 7:src/sub 2:d7 2:d8 ( ) ) ) \
    ( add-file ( 13:src/sub/a.txt 2:d8 2:f4 ( ) ) ) ( close-file ( 2:f4 ( ) ) ) \
    ( close-dir ( 2:d8 ) ) ( close-dir ( 2:d7 ) ) \
    ( add-dir ( 9:empty-src 2:d0 2:d9 ( ) ) ) ( close-dir ( 2:d9 ) ) \
    ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let work = drive_with_rules(replay, None, cmds).expect("seed r1 accepted");
  let rev = RevisionToCommit::of_work(work, AprTime(1_000_000)).unwrap();
  replay.repository.commit(rev).unwrap();
}

/// Round-14 `R13-B2` (recursive `CommitRules::Policy::may_delete` split-right union and empty
/// parent dir deletion): Do configure `Allow Read /`, `Allow Submit /`, `Deny Submit` + `Allow
/// Delete` on `/dir/sub` and `/dir-ctrl/sub`, and `Deny Submit` + `Deny Delete` on `/blocked/sub`.
/// Expect: (1) `delete-entry /dir` accepts cleanly, (2) deleting `/dir-ctrl/sub` then empty
/// `/dir-ctrl` accepts cleanly without permanent lockout, (3) `delete-entry /blocked` refuses
/// `220004` (`Access denied`), and (4) intra-txn copy of `/src` to `/blocked` followed by
/// `delete-entry` still enforces descendant delete rights.
#[test]
fn round14_r13_b2_policy_recursive_delete_union_and_empty_parent_dir() {
  let mut replay = Replay::new();
  seed_r13_b2_tree(&mut replay);

  let rules = CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(false, &[path_rule("/", true)]),
    submit: authz::PrincipalRules::from_read_rules(
      false,
      &[
        path_rule("/", true),
        path_rule("/dir/sub", false),
        path_rule("/dir-ctrl/sub", false),
        path_rule("/blocked/sub", false),
      ],
    ),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&[
      path_rule("/dir/sub", true),
      path_rule("/dir-ctrl/sub", true),
      path_rule("/blocked/sub", false),
    ]),
  };

  // 1. Split-right union delete of non-empty `/dir` succeeds.
  let del_dir =
    b"( open-root ( ( 1 ) 2:d0 ) ) ( delete-entry ( 3:dir ( 1 ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let work = drive_with_rules(&mut replay, Some(rules.clone()), del_dir)
    .expect("split-right union delete of /dir must accept");
  replay
    .repository
    .commit(RevisionToCommit::of_work(work, AprTime(2_000_000)).unwrap())
    .unwrap();

  // 2. Delete `/dir-ctrl/sub`, commit r3, then delete now-empty `/dir-ctrl` (no permanent lockout).
  let del_ctrl_sub =
    b"( open-root ( ( 2 ) 2:d0 ) ) ( open-dir ( 8:dir-ctrl 2:d0 2:d1 ( 2 ) ) ) ( delete-entry ( 12:dir-ctrl/sub ( 2 ) 2:d1 ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let work_sub = drive_with_rules(&mut replay, Some(rules.clone()), del_ctrl_sub)
    .expect("deleting /dir-ctrl/sub must accept");
  replay
    .repository
    .commit(RevisionToCommit::of_work(work_sub, AprTime(3_000_000)).unwrap())
    .unwrap();
  let del_ctrl_empty =
    b"( open-root ( ( 3 ) 2:d0 ) ) ( delete-entry ( 8:dir-ctrl ( 3 ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  drive_with_rules(&mut replay, Some(rules.clone()), del_ctrl_empty)
    .expect("deleting emptied /dir-ctrl must accept");

  // 3. Negative control: `/blocked` holds `/blocked/sub/f.txt` with Deny Delete -> 220004.
  let del_blocked =
    b"( open-root ( ( 3 ) 2:d0 ) ) ( delete-entry ( 7:blocked ( 3 ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  assert_eq!(
    drive_with_rules(&mut replay, Some(rules), del_blocked).unwrap_err(),
    vec![(220_004, "Access denied".to_owned())],
    "deleting /blocked with denied descendant must return 220004"
  );
}

/// Round-14 `R13-B2` (recursive `CommitRules::Policy::may_write` split-right union on directory
/// copy): Do configure `Allow Read /`, `Allow Submit /`, `Deny Submit /dst/sub` + `Allow Rewrite
/// /dst/sub`, and `Deny Submit /dst-denied/sub` (no `Rewrite`). Expect: (1) `add-dir /dst` copied
/// from `/src` accepts cleanly, (2) `add-dir /dst-denied` copied from `/src` refuses `220004`,
/// and (3) `add-dir /dst-denied` copied from empty `/empty-src` accepts cleanly.
#[test]
fn round14_r13_b2_policy_recursive_copy_write_union_and_denied_descendant() {
  let mut replay = Replay::new();
  seed_r13_b2_tree(&mut replay);

  let rules = CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(false, &[path_rule("/", true)]),
    submit: authz::PrincipalRules::from_read_rules(
      false,
      &[
        path_rule("/", true),
        path_rule("/dst/sub", false),
        path_rule("/dst-denied/sub", false),
      ],
    ),
    rewrite: authz::PrincipalRules::from_read_rules(false, &[path_rule("/dst/sub", true)]),
    delete: authz::PrincipalRules::from_delete_rules(&[]),
  };

  let src_url = format!("{REPOSITORY}/src");
  let empty_url = format!("{REPOSITORY}/empty-src");
  let copy_cmd = |dst: &str, url: &str| {
    format!(
      "( open-root ( ( 1 ) 2:d0 ) ) ( add-dir ( {}:{} 2:d0 2:d1 ( {}:{} 1 ) ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
      dst.len(),
      dst,
      url.len(),
      url
    )
    .into_bytes()
  };

  // 1. Copy `/src` -> `/dst` succeeds under split-right union (`Submit /` + `Rewrite /dst/sub`).
  drive_with_rules(&mut replay, Some(rules.clone()), &copy_cmd("dst", &src_url))
    .expect("copying /src -> /dst under Submit+Rewrite union must accept");

  // 2. Copy `/src` -> `/dst-denied` fails `220004` because `/src/sub/a.txt` maps to denied `/dst-denied/sub/a.txt`.
  assert_eq!(
    drive_with_rules(
      &mut replay,
      Some(rules.clone()),
      &copy_cmd("dst-denied", &src_url)
    )
    .unwrap_err(),
    vec![(220_004, "Access denied".to_owned())],
    "copying /src -> /dst-denied must refuse 220004"
  );

  // 3. Copy empty `/empty-src` -> `/dst-denied` succeeds because no denied child is created.
  drive_with_rules(
    &mut replay,
    Some(rules),
    &copy_cmd("dst-denied", &empty_url),
  )
  .expect("copying empty /empty-src -> /dst-denied must accept");
}

/// Seeds `/pub/restricted/item.txt`, `/pub/ok.txt`, `/open_dir/ok.txt`, and `/trunk/ok.txt` for
/// Round-15 `R14-B3` and `R14-B4` unit tests.
fn seed_r14_b3_b4_tree(replay: &mut Replay) {
  let cmds = b"( open-root ( ( 0 ) 2:d0 ) ) \
    ( add-dir ( 3:pub 2:d0 2:d1 ( ) ) ) \
    ( add-dir ( 14:pub/restricted 2:d1 2:d2 ( ) ) ) \
    ( add-file ( 23:pub/restricted/item.txt 2:d2 2:f1 ( ) ) ) ( close-file ( 2:f1 ( ) ) ) \
    ( close-dir ( 2:d2 ) ) \
    ( add-file ( 10:pub/ok.txt 2:d1 2:f2 ( ) ) ) ( close-file ( 2:f2 ( ) ) ) \
    ( close-dir ( 2:d1 ) ) \
    ( add-dir ( 8:open_dir 2:d0 2:d3 ( ) ) ) \
    ( add-file ( 15:open_dir/ok.txt 2:d3 2:f3 ( ) ) ) ( close-file ( 2:f3 ( ) ) ) \
    ( close-dir ( 2:d3 ) ) \
    ( add-dir ( 5:trunk 2:d0 2:d4 ( ) ) ) \
    ( add-file ( 12:trunk/ok.txt 2:d4 2:f4 ( ) ) ) ( close-file ( 2:f4 ( ) ) ) \
    ( close-dir ( 2:d4 ) ) \
    ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let work = drive_with_rules(replay, None, cmds).expect("seed r1");
  replay
    .repository
    .commit(RevisionToCommit::of_work(work, AprTime(1_000_000)).unwrap())
    .unwrap();
}

/// Round-15 `R14-B3` (`Drive::copy_source` kind-independent recursive read authz, typed kind
/// mismatch prose, and `IndexRefusal` prose audit): Do attempt (1) `add-file` copying `/pub`
/// (directory containing `Deny Read /pub/restricted`), (2) `add-file` copying readable directory
/// `/open_dir`, (3) `add-dir` copying readable file `/open_dir/ok.txt`, (4) `open-dir` on file
/// `/trunk/ok.txt` and `open-file` on directory `/open_dir`, and (5) format `IndexRefusal::KindMismatch`
/// through `commit_words` and `StepRefusal::message`. Expect: (1) refuses `220001 Access denied`
/// before revealing directory kind or descending, (2)-(4) refuse `160017`/`160016` prose (never
/// `160004` or `KindMismatch {`), and (5) produces Subversion prose with zero Rust `Debug` leak.
#[test]
fn round15_r14_b3_copy_source_kind_and_recursive_read_authz_and_index_prose() {
  let mut replay = Replay::new();
  seed_r14_b3_b4_tree(&mut replay);

  let rules = CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(
      false,
      &[path_rule("/", true), path_rule("/pub/restricted", false)],
    ),
    submit: authz::PrincipalRules::from_read_rules(false, &[path_rule("/trunk", true)]),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&[]),
  };

  let src_pub = format!("{REPOSITORY}/pub");
  let bypass_cmd = format!(
    "( open-root ( ( 1 ) 2:d0 ) ) ( open-dir ( 5:trunk 2:d0 2:d1 ( 1 ) ) ) \
     ( add-file ( 10:trunk/copy 2:d1 2:c1 ( {}:{} 1 ) ) ) ( close-file ( 2:c1 ( ) ) ) \
     ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
    src_pub.len(),
    src_pub
  );
  assert_eq!(
    drive_with_rules(&mut replay, Some(rules.clone()), bypass_cmd.as_bytes()).unwrap_err(),
    vec![(220_001, "Access denied".to_owned())],
    "add-file copy-from directory with denied descendant must refuse uniform 220001"
  );

  let src_open = format!("{REPOSITORY}/open_dir");
  let add_file_dir = format!(
    "( open-root ( ( 1 ) 2:d0 ) ) ( open-dir ( 5:trunk 2:d0 2:d1 ( 1 ) ) ) \
     ( add-file ( 10:trunk/kind 2:d1 2:c1 ( {}:{} 1 ) ) ) ( close-file ( 2:c1 ( ) ) ) \
     ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
    src_open.len(),
    src_open
  );
  assert_eq!(
    drive_with_rules(&mut replay, Some(rules.clone()), add_file_dir.as_bytes()).unwrap_err(),
    vec![(160_017, "'/open_dir' is not a file".to_owned())],
    "add-file copy-from readable directory must refuse 160017 prose, never 160004/Debug"
  );

  let src_file = format!("{REPOSITORY}/open_dir/ok.txt");
  let add_dir_file = format!(
    "( open-root ( ( 1 ) 2:d0 ) ) ( open-dir ( 5:trunk 2:d0 2:d1 ( 1 ) ) ) \
     ( add-dir ( 10:trunk/dirx 2:d1 2:d2 ( {}:{} 1 ) ) ) ( close-dir ( 2:d2 ) ) \
     ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
    src_file.len(),
    src_file
  );
  assert_eq!(
    drive_with_rules(&mut replay, Some(rules.clone()), add_dir_file.as_bytes()).unwrap_err(),
    vec![(160_016, "'/open_dir/ok.txt' is not a directory".to_owned())],
    "add-dir copy-from file must refuse 160016 prose"
  );

  let open_file_as_dir = b"( open-root ( ( 1 ) 2:d0 ) ) ( open-dir ( 5:trunk 2:d0 2:d1 ( 1 ) ) ) \
      ( open-dir ( 12:trunk/ok.txt 2:d1 2:d2 ( 1 ) ) ) ( close-dir ( 2:d2 ) ) \
      ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  assert_eq!(
    drive_with_rules(&mut replay, Some(rules.clone()), open_file_as_dir).unwrap_err(),
    vec![(160_016, "'/trunk/ok.txt' is not a directory".to_owned())]
  );

  let open_dir_as_file =
    b"( open-root ( ( 1 ) 2:d0 ) ) ( open-file ( 8:open_dir 2:d0 2:f1 ( 1 ) ) ) \
      ( close-file ( 2:f1 ( ) ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  assert_eq!(
    drive_with_rules(&mut replay, Some(rules), open_dir_as_file).unwrap_err(),
    vec![(160_017, "'/open_dir' is not a file".to_owned())]
  );

  let refusal = IndexRefusal::KindMismatch {
    path: "/trunk/kind".to_owned(),
  };
  let commit_msg = commit_words(&CommitRefusal::Index(refusal.clone()), None);
  let step_msg = crate::commit::revision::StepRefusal::Index(refusal).message();
  assert!(!commit_msg.contains("KindMismatch {"), "{commit_msg}");
  assert!(!step_msg.contains("KindMismatch {"), "{step_msg}");
}

/// Round-15 `R14-B4` (`Drive::present_lock` and `Drive::judge` live lock-path authorization): Do
/// (1) call `Drive::present_lock` on a denied path under `CommitRules::Policy`, and (2) present a
/// lock token while allowed, then revoke that path mid-edit via `Drive::set_rules` and send
/// `close-edit`. Expect: (1) returns `Err(DriveRefusal::Unwritable)` (`220004`) without recording
/// the token, and (2) `close-edit` refuses `220004 Access denied` inside `Drive::judge`.
#[test]
fn round15_r14_b4_present_lock_and_judge_enforce_live_lock_path_authz() {
  let mut replay = Replay::new();
  seed_r14_b3_b4_tree(&mut replay);

  let allow_all = CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(false, &[path_rule("/", true)]),
    submit: authz::PrincipalRules::from_read_rules(false, &[path_rule("/", true)]),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&[]),
  };
  let revoke_restricted = CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(
      false,
      &[path_rule("/", true), path_rule("/pub/restricted", false)],
    ),
    submit: authz::PrincipalRules::from_read_rules(false, &[path_rule("/trunk", true)]),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&[path_rule("/pub/restricted", false)]),
  };

  // (1) Direct present_lock on denied path refuses Unwritable and does not record the token.
  let mut denied_setup = alice_setup("/", Vec::new());
  denied_setup.rules = Some(revoke_restricted.clone());
  let mut denied_drive = Drive::new(denied_setup);
  assert_eq!(
    denied_drive.present_lock(
      "/pub/restricted/item.txt".to_owned(),
      "opaquelocktoken:test-1".to_owned(),
    ),
    Err(DriveRefusal::Unwritable)
  );
  assert!(denied_drive.pending().presented.is_empty());

  // (2) Lock presented while allowed, then revoked mid-edit -> close-edit refuses 220004.
  let mut mid_setup = alice_setup("/", Vec::new());
  mid_setup.rules = Some(allow_all);
  let mut mid_drive = Drive::new(mid_setup);
  mid_drive
    .present_lock(
      "/pub/restricted/item.txt".to_owned(),
      "opaquelocktoken:test-2".to_owned(),
    )
    .expect("allowed initially");
  let mut out = Vec::new();
  let open = b"( open-root ( ( 1 ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ";
  for (item, _) in items(open) {
    assert!(matches!(
      replay.command(&mut mid_drive, &item, &mut out),
      Step::Taken
    ));
  }
  mid_drive.set_rules(Some(revoke_restricted));
  let close = items(b"( close-edit ( ) ) ").remove(0).0;
  let step = replay.command(&mut mid_drive, &close, &mut out);
  assert!(
    matches!(step, Step::Refused),
    "expected Refused, got {step:?}"
  );
  let errs = items(&out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  assert_eq!(errs, Some(vec![(220_004, "Access denied".to_owned())]));
}

fn assert_drive_revprop_validation(drive: &mut Drive) {
  type PropPairs<'a> = &'a [(&'a [u8], &'a [u8])];
  let invalid: &[(PropPairs<'_>, DriveRefusal)] = &[
    (
      &[
        (b"svn:log", b"should-not-apply"),
        (b"svn:entry:committed-rev", b"9"),
      ],
      DriveRefusal::NotRegular {
        name: "svn:entry:committed-rev".to_owned(),
      },
    ),
    (
      &[(b"svn:wc:ra_dav:version-url", b"/x")],
      DriveRefusal::NotRegular {
        name: "svn:wc:ra_dav:version-url".to_owned(),
      },
    ),
    (
      &[(b"svn:log", b"a\r\nb")],
      DriveRefusal::NonLf {
        name: "svn:log".to_owned(),
      },
    ),
    (
      &[(b"svn:log", &[0xFF, 0xFE])],
      DriveRefusal::NotUtf8 {
        name: "svn:log".to_owned(),
      },
    ),
    (&[(b"svn:date", b"not-a-date")], DriveRefusal::BadDate),
  ];
  for (pairs, expected) in invalid {
    let owned: Vec<(Vec<u8>, Option<Vec<u8>>)> = pairs
      .iter()
      .map(|(k, v)| (k.to_vec(), Some(v.to_vec())))
      .collect();
    assert_eq!(
      drive.change_revision_properties(&owned),
      Err(expected.clone())
    );
  }
  assert!(
    drive
      .pending()
      .revision_properties
      .contains(&(b"svn:log".to_vec(), b"good".to_vec()))
  );
}

fn assert_drive_phase_guards(drive: &mut Drive, replay: &Replay) {
  let records = &replay.repository;
  let green = replay.green();
  let paused_start = drive.edit(
    records.index(),
    &green,
    records.locks(),
    &replay.texts,
    &EditCommand::OpenRoot {
      revision: Some(1),
      root: b"d0",
    },
  );
  assert!(matches!(
    paused_start,
    Edited::Hook(Due::StartCommit { .. })
  ));
  assert_eq!(
    drive.change_revision_properties(&[(b"svn:log".to_vec(), Some(b"raced".to_vec()))]),
    Err(DriveRefusal::NotMutable)
  );
  assert_eq!(
    drive.resume_edit(
      records.index(),
      &green,
      records.locks(),
      &replay.texts,
      Ok(())
    ),
    Edited::Taken
  );
  assert_eq!(
    drive.edit(
      records.index(),
      &green,
      records.locks(),
      &replay.texts,
      &EditCommand::CloseDir { directory: b"d0" },
    ),
    Edited::Taken
  );
  let paused_pre = drive.edit(
    records.index(),
    &green,
    records.locks(),
    &replay.texts,
    &EditCommand::CloseEdit,
  );
  assert!(matches!(paused_pre, Edited::Hook(Due::PreCommit { .. })));
  assert_paused_drive_refuses_mutations(drive, replay);
}

fn assert_paused_drive_refuses_mutations(drive: &mut Drive, replay: &Replay) {
  let records = &replay.repository;
  let green = replay.green();
  assert!(!drive.is_driving());
  assert_eq!(
    drive.change_revision_properties(&[(b"svn:log".to_vec(), Some(b"raced".to_vec()))]),
    Err(DriveRefusal::NotMutable)
  );
  assert_eq!(
    drive.present_lock("/trunk/ok.txt".to_owned(), "opaquelocktoken:x".to_owned()),
    Err(DriveRefusal::NotMutable)
  );
  assert_eq!(drive.keep_locks(true), Err(DriveRefusal::NotMutable));
  let resumed = drive.resume_edit(
    records.index(),
    &green,
    records.locks(),
    &replay.texts,
    Ok(()),
  );
  let Edited::Accepted(work) = resumed else {
    panic!("expected Accepted work after pre-commit, got {resumed:?}");
  };
  assert!(
    work
      .revision_properties
      .contains(&(b"svn:log".to_vec(), b"good".to_vec()))
  );
  assert!(drive.is_closed());
  assert_eq!(
    drive.change_revision_properties(&[(b"svn:log".to_vec(), Some(b"after".to_vec()))]),
    Err(DriveRefusal::NotMutable)
  );
}

/// Round-16 `R15-B2` (`Drive::change_revision_properties`, `present_lock`, and `keep_locks` guard
/// `Phase::Driving` and `change_revision_properties` validates via `validate_prop` atomically):
/// Do validate bad `svn:entry:*`, `svn:wc:*`, non-UTF-8 `svn:log`, `\r` in `svn:log`, and invalid
/// `svn:date` on an active drive; then pause the drive at `Due::PreCommit` and verify
/// `change_revision_properties`, `present_lock`, and `keep_locks` all return
/// `Err(DriveRefusal::NotMutable)` without mutating state.
#[test]
fn round16_r15_b2_drive_change_revision_properties_validates_and_guards_phase() {
  let mut replay = Replay::new();
  seed_r14_b3_b4_tree(&mut replay);
  let mut drive = Drive::new(alice_setup("/", Vec::new()));
  assert!(drive.is_driving());
  drive
    .change_revision_properties(&[(b"svn:log".to_vec(), Some(b"good".to_vec()))])
    .expect("valid svn:log must pass");
  assert_drive_revprop_validation(&mut drive);
  assert_drive_phase_guards(&mut drive, &replay);
}

fn run_delete_only_drive(
  replay: &Replay,
  rules: CommitRules,
  keep_locks: bool,
  cmds: &[u8],
) -> (Step, Vec<u8>) {
  let mut setup = alice_setup("/", Vec::new());
  setup.rules = Some(rules);
  let mut drive = Drive::new(setup);
  drive
    .present_lock(
      "/pub/restricted/item.txt".to_owned(),
      "opaquelocktoken:del-only".to_owned(),
    )
    .expect("present_lock at edit-start accepts Delete right");
  drive.keep_locks(keep_locks).expect("keep_locks");
  let mut out = Vec::new();
  for (item, _) in items(cmds) {
    assert!(matches!(
      replay.command(&mut drive, &item, &mut out),
      Step::Taken
    ));
  }
  let close = items(b"( close-edit ( ) ) ").remove(0).0;
  let step = replay.command(&mut drive, &close, &mut out);
  (step, out)
}

fn assert_path_deleted_or_replaced_boundaries() {
  let row = |path: &str, action: Action| ChangedPath {
    path: path.to_owned(),
    action,
    kind: NodeKind::Directory,
    copy_from: None,
    text: None,
    properties: None,
    mergeinfo_modified: false,
  };
  let secret_del = [row("/secret", Action::Delete)];
  assert!(path_deleted_or_replaced("/secret", &secret_del));
  assert!(path_deleted_or_replaced("/secret/file.txt", &secret_del));
  assert!(!path_deleted_or_replaced("/secret2/file.txt", &secret_del));
  assert!(!path_deleted_or_replaced("secret/file.txt", &secret_del));
  let secret_rep = [row("/secret", Action::Replace)];
  assert!(path_deleted_or_replaced("/secret/a/b", &secret_rep));
  let root_del = [row("/", Action::Replace)];
  assert!(path_deleted_or_replaced("/any/path", &root_del));
  assert!(!path_deleted_or_replaced("relative", &root_del));
  let non_del = [
    row("/secret", Action::Modify),
    row("/secret/f", Action::Add),
  ];
  assert!(!path_deleted_or_replaced("/secret/f", &non_del));
  let empty_ancestor = [row("", Action::Delete)];
  assert!(!path_deleted_or_replaced("/secret/f", &empty_ancestor));
}

/// Round-17 `R16-B2` (`Drive::judge` refuses stripping a lock on an untouched `Delete`-only path
/// while allowing `keep_locks = true` and actual deletions of the locked file or its ancestor):
/// Do configure `CommitRules::Policy` with `Read /`, `Submit /trunk`, and `Delete`-only
/// (`/pub/restricted`, `Submit` denied), then test (1) untouched `/trunk` commit with
/// `keep_locks = false` presenting `/pub/restricted/item.txt`, (2) same commit with
/// `keep_locks = true`, (3) commit deleting `/pub/restricted/item.txt` with `keep_locks = false`,
/// and (4) commit deleting ancestor `/pub/restricted` with `keep_locks = false`. Expect: (1)
/// refuses `220004 Access denied` at `close-edit`, while (2), (3), and (4) succeed cleanly.
#[test]
fn round17_r16_b2_drive_judge_rejects_untouched_delete_only_lock_release() {
  let mut replay = Replay::new();
  seed_r14_b3_b4_tree(&mut replay);

  let delete_only_restricted = CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(false, &[path_rule("/", true)]),
    submit: authz::PrincipalRules::from_read_rules(false, &[path_rule("/trunk", true)]),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&[path_rule("/pub/restricted", true)]),
  };

  let noop_cmds = b"( open-root ( ( 1 ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ";
  let (step, out) =
    run_delete_only_drive(&replay, delete_only_restricted.clone(), false, noop_cmds);
  assert!(
    matches!(step, Step::Refused),
    "untouched Delete-only lock release must refuse, got {step:?}"
  );
  let errs = items(&out)
    .into_iter()
    .find_map(|(item, _)| errors_of(&item));
  assert_eq!(errs, Some(vec![(220_004, "Access denied".to_owned())]));

  let (step_keep, _) =
    run_delete_only_drive(&replay, delete_only_restricted.clone(), true, noop_cmds);
  let Step::Accepted(work_keep) = step_keep else {
    panic!("keep_locks = true must succeed");
  };
  assert!(work_keep.lock_entries.is_empty());

  let del_file_cmds = b"( open-root ( ( 1 ) 2:d0 ) ) \
    ( open-dir ( 3:pub 2:d0 2:d1 ( 1 ) ) ) \
    ( open-dir ( 14:pub/restricted 2:d1 2:d2 ( 1 ) ) ) \
    ( delete-entry ( 23:pub/restricted/item.txt ( 1 ) 2:d2 ) ) \
    ( close-dir ( 2:d2 ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ";
  let (step_del, _) = run_delete_only_drive(
    &replay,
    delete_only_restricted.clone(),
    false,
    del_file_cmds,
  );
  assert!(matches!(step_del, Step::Accepted(_)));

  let del_dir_cmds = b"( open-root ( ( 1 ) 2:d0 ) ) \
    ( open-dir ( 3:pub 2:d0 2:d1 ( 1 ) ) ) \
    ( delete-entry ( 14:pub/restricted ( 1 ) 2:d1 ) ) \
    ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ";
  let (step_dir, _) = run_delete_only_drive(&replay, delete_only_restricted, false, del_dir_cmds);
  assert!(matches!(step_dir, Step::Accepted(_)));

  assert_path_deleted_or_replaced_boundaries();
}

/// Seeds r1 for `R17-W1` `open-dir` tests: `/trunk/ok.txt`, `/secret/deep/inner.txt`,
/// `/secret/file.txt`, and `/secret/pub/ok.txt`.
fn seed_r18_open_dir_tree(replay: &mut Replay) {
  let cmds = b"( open-root ( ( 0 ) 2:d0 ) ) \
    ( add-dir ( 5:trunk 2:d0 2:d1 ( ) ) ) \
    ( add-file ( 12:trunk/ok.txt 2:d1 2:f1 ( ) ) ) ( close-file ( 2:f1 ( ) ) ) \
    ( close-dir ( 2:d1 ) ) \
    ( add-dir ( 6:secret 2:d0 2:d2 ( ) ) ) \
    ( add-dir ( 11:secret/deep 2:d2 2:d3 ( ) ) ) \
    ( add-file ( 21:secret/deep/inner.txt 2:d3 2:f2 ( ) ) ) ( close-file ( 2:f2 ( ) ) ) \
    ( close-dir ( 2:d3 ) ) \
    ( add-dir ( 10:secret/pub 2:d2 2:d4 ( ) ) ) \
    ( add-file ( 17:secret/pub/ok.txt 2:d4 2:f3 ( ) ) ) ( close-file ( 2:f3 ( ) ) ) \
    ( close-dir ( 2:d4 ) ) \
    ( add-file ( 15:secret/file.txt 2:d2 2:f4 ( ) ) ) ( close-file ( 2:f4 ( ) ) ) \
    ( close-dir ( 2:d2 ) ) \
    ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let work = drive_with_rules(replay, None, cmds).expect("seed r1");
  replay
    .repository
    .commit(RevisionToCommit::of_work(work, AprTime(1_000_000)).unwrap())
    .unwrap();
}

/// Outcome of probing `open-root` + `open-dir(path)` under a commit rule set.
#[derive(Debug, PartialEq, Eq)]
enum OpenDirProbe {
  Taken,
  Refused(Vec<(u64, String)>),
}

/// Drives `open-root` + `open-dir(path)` under `rules` and returns `OpenDirProbe::Taken` when
/// `open-dir` succeeds or `OpenDirProbe::Refused(errors)` with the refusal error chain.
fn probe_open_dir_step(replay: &Replay, rules: CommitRules, path: &str) -> OpenDirProbe {
  let mut s = alice_setup("/", Vec::new());
  s.rules = Some(rules);
  let mut drive = Drive::new(s);
  let mut out = Vec::new();
  let open_root = items(b"( open-root ( ( 1 ) 2:d0 ) ) ").remove(0).0;
  let step_root = replay.command(&mut drive, &open_root, &mut out);
  if matches!(step_root, Step::Hook(_)) {
    assert!(matches!(
      replay.resume(&mut drive, Ok(()), &mut out),
      Step::Taken
    ));
  } else {
    assert!(matches!(step_root, Step::Taken), "open-root: {step_root:?}");
  }
  let cmd = format!("( open-dir ( {}:{path} 2:d0 2:d1 ( 1 ) ) ) ", path.len());
  let open_dir = items(cmd.as_bytes()).remove(0).0;
  match replay.command(&mut drive, &open_dir, &mut out) {
    Step::Taken => OpenDirProbe::Taken,
    Step::Refused => OpenDirProbe::Refused(
      items(&out)
        .into_iter()
        .find_map(|(item, _)| errors_of(&item))
        .unwrap_or_default(),
    ),
    other => panic!("unexpected step for open-dir({path}): {other:?}"),
  }
}

/// Helper: asserts `open-dir` returns uniform `220001 Access denied` for every path in `paths`.
fn assert_open_dir_denied_uniformly(replay: &Replay, rules: &CommitRules, paths: &[&str]) {
  for &path in paths {
    let outcome = probe_open_dir_step(replay, rules.clone(), path);
    assert_eq!(
      outcome,
      OpenDirProbe::Refused(vec![(220_001, "Access denied".to_owned())]),
      "open-dir({path}) must refuse uniformly 220001 Access denied without leaking kind/existence"
    );
  }
}

/// Round-18 `R17-W1` (`Drive::open_dir` checks `may_read_any_beneath` before probing the index):
/// Do probe `open-dir` on `secret/deep` (dir), `secret/file.txt` (file), and
/// `secret/does_not_exist` (absent) under (1) prefix deny `allow /` + `deny /secret`, (2) eclipsed
/// `**` rules `allow /**` + `deny /secret/**`, (3) nested allow `allow /**` + `deny /secret/**` +
/// `allow /secret/pub/**`, and (4) stock SVN `authz` `[/] bob=rw`, `[/secret] bob=`,
/// `[/secret/pub] bob=r`. Expect: unreadable subtrees with no readable descendants uniformly refuse
/// `220001 Access denied` across dir/file/absent; parent traversal `/secret` succeeds when
/// `/secret/pub` is readable; and readable files (`trunk/ok.txt`) still refuse `160016`.
#[test]
fn round18_r17_w1_open_dir_checks_read_any_beneath_before_probing_index() {
  use crate::authz::{PolicySegment, Principal, ReadPathRule};
  let mut replay = Replay::new();
  seed_r18_open_dir_tree(&mut replay);
  let lit = |s: &str| PolicySegment::Literal(s.as_bytes().into());
  let make_policy = |read_rules: &[ReadPathRule]| CommitRules::Policy {
    read: authz::PrincipalRules::from_read_rules(false, read_rules),
    submit: authz::PrincipalRules::from_read_rules(false, &[path_rule("/trunk", true)]),
    rewrite: authz::PrincipalRules::deny_all(),
    delete: authz::PrincipalRules::from_delete_rules(&[]),
  };

  // (1) Prefix deny: allow / + deny /secret
  let prefix_deny = make_policy(&[path_rule("/", true), path_rule("/secret", false)]);
  assert_open_dir_denied_uniformly(
    &replay,
    &prefix_deny,
    &[
      "secret",
      "secret/deep",
      "secret/file.txt",
      "secret/does_not_exist",
    ],
  );

  // (2) Eclipsed `**`: allow /** (seq 1) + deny /secret/** (seq 2)
  let eclipsed_many = make_policy(&[
    ReadPathRule {
      segments: vec![PolicySegment::AnyMany],
      allow: true,
    },
    ReadPathRule {
      segments: vec![lit("secret"), PolicySegment::AnyMany],
      allow: false,
    },
  ]);
  assert_open_dir_denied_uniformly(
    &replay,
    &eclipsed_many,
    &[
      "secret",
      "secret/deep",
      "secret/file.txt",
      "secret/does_not_exist",
    ],
  );

  // (3) Nested allow under eclipsed `**`: allow /** + deny /secret/** + allow /secret/pub/**
  let nested_allow = make_policy(&[
    ReadPathRule {
      segments: vec![PolicySegment::AnyMany],
      allow: true,
    },
    ReadPathRule {
      segments: vec![lit("secret"), PolicySegment::AnyMany],
      allow: false,
    },
    ReadPathRule {
      segments: vec![lit("secret"), lit("pub"), PolicySegment::AnyMany],
      allow: true,
    },
  ]);
  assert_eq!(
    probe_open_dir_step(&replay, nested_allow.clone(), "secret"),
    OpenDirProbe::Taken
  );
  assert_eq!(
    probe_open_dir_step(&replay, nested_allow.clone(), "secret/pub"),
    OpenDirProbe::Taken
  );
  assert_open_dir_denied_uniformly(
    &replay,
    &nested_allow,
    &["secret/deep", "secret/file.txt", "secret/does_not_exist"],
  );

  // (4) Stock SVN authz: [/] bob=rw, [/secret] bob=, [/secret/pub] bob=r
  let authz_text = b"[/]\nbob = rw\n[/secret]\nbob =\n[/secret/pub]\nbob = r\n";
  let parsed = ruled(authz_text);
  let unified = CommitRules::Unified(parsed.rules(b"repo", Principal::User(b"bob")));
  assert_eq!(
    probe_open_dir_step(&replay, unified.clone(), "secret"),
    OpenDirProbe::Taken
  );
  assert_open_dir_denied_uniformly(
    &replay,
    &unified,
    &["secret/deep", "secret/file.txt", "secret/does_not_exist"],
  );
  let readable_file = probe_open_dir_step(&replay, unified, "trunk/ok.txt");
  assert!(
    matches!(
      readable_file,
      OpenDirProbe::Refused(ref errs) if errs.first().map(|(c, _)| *c) == Some(160_016)
    ),
    "readable file open-dir must still refuse 160016 NotDirectory, got {readable_file:?}"
  );
}

/// Round-19 `R18-W1` (`Drive::{close_file, close_edit, apply_textdelta}` refuse unclosed text
/// deltas with `SVN_ERR_FS_REP_BEING_WRITTEN` `160044`): Do send (1) `apply-textdelta` + chunk +
/// `close-file`, (2) `apply-textdelta` + chunk + `close-dir` + `close-edit`, and (3) duplicate
/// `apply-textdelta` on one file baton. Expect: every case refuses with `160044`.
#[test]
fn round19_r18_w1_unclosed_textdelta_refused_in_close_file_close_edit_and_double_apply() {
  let replay = Replay::new();
  let cases: [(&str, &[u8]); 3] = [
    (
      "close-file with open delta",
      b"( open-root ( ( 0 ) 2:d0 ) ) ( add-file ( 5:a.txt 2:d0 2:f1 ( ) ) ) \
        ( apply-textdelta ( 2:f1 ( ) ) ) ( textdelta-chunk ( 2:f1 4:SVN\0 ) ) \
        ( close-file ( 2:f1 ( ) ) ) ",
    ),
    (
      "close-edit with open delta",
      b"( open-root ( ( 0 ) 2:d0 ) ) ( add-file ( 5:a.txt 2:d0 2:f1 ( ) ) ) \
        ( apply-textdelta ( 2:f1 ( ) ) ) ( textdelta-chunk ( 2:f1 4:SVN\0 ) ) \
        ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
    ),
    (
      "duplicate apply-textdelta",
      b"( open-root ( ( 0 ) 2:d0 ) ) ( add-file ( 5:a.txt 2:d0 2:f1 ( ) ) ) \
        ( apply-textdelta ( 2:f1 ( ) ) ) ( apply-textdelta ( 2:f1 ( ) ) ) ",
    ),
  ];
  for (label, cmds) in cases {
    let mut drive = Drive::new(alice_setup("/", Vec::new()));
    let mut out = Vec::new();
    let mut refused = false;
    for (item, _) in items(cmds) {
      match replay.command(&mut drive, &item, &mut out) {
        Step::Taken => {}
        Step::Refused => {
          refused = true;
          break;
        }
        other => panic!("{label}: unexpected step {other:?}"),
      }
    }
    assert!(refused, "{label}: must refuse with 160044");
    assert!(
      String::from_utf8_lossy(&out).contains("160044"),
      "{label}: expected 160044 in {:?}",
      String::from_utf8_lossy(&out)
    );
  }
}

/// Round-19 `R18-W2` (`Drive::open_dir` uniformly denies subtrees eclipsed by single-segment globs
/// or cross-branch `**` rules): Do probe `secret`, `secret/file.txt`, and `secret/does_not_exist`
/// under (1) `allow /secret/foo` + `deny :glob:/secret/f*` and (2) `allow /secret/deep/item` +
/// `deny :glob:/*/deep/**`. Expect: uniform `220001 Access denied` with zero existence oracle.
#[test]
fn round19_r18_w2_open_dir_uniformly_denies_eclipsed_globs_and_cross_branch_double_star() {
  use crate::authz::{GlobToken, PolicySegment, PrincipalRules, ReadPathRule};
  let mut replay = Replay::new();
  seed_r18_open_dir_tree(&mut replay);
  let lit = |s: &str| PolicySegment::Literal(s.as_bytes().into());
  let f_star = PolicySegment::Glob(Box::new([GlobToken::Byte(b'f'), GlobToken::Run]));
  let make_policy = |read_rules: &[ReadPathRule]| CommitRules::Policy {
    read: PrincipalRules::from_read_rules(false, read_rules),
    submit: PrincipalRules::from_read_rules(
      false,
      &[ReadPathRule {
        segments: vec![lit("trunk")],
        allow: true,
      }],
    ),
    rewrite: PrincipalRules::deny_all(),
    delete: PrincipalRules::from_delete_rules(&[]),
  };

  let eclipsed_glob = make_policy(&[
    ReadPathRule {
      segments: vec![lit("secret"), lit("foo")],
      allow: true,
    },
    ReadPathRule {
      segments: vec![lit("secret"), f_star],
      allow: false,
    },
  ]);
  assert_open_dir_denied_uniformly(
    &replay,
    &eclipsed_glob,
    &["secret", "secret/file.txt", "secret/does_not_exist"],
  );

  let cross_branch = make_policy(&[
    ReadPathRule {
      segments: vec![lit("secret"), lit("deep"), lit("item")],
      allow: true,
    },
    ReadPathRule {
      segments: vec![PolicySegment::AnyOne, lit("deep"), PolicySegment::AnyMany],
      allow: false,
    },
  ]);
  assert_open_dir_denied_uniformly(
    &replay,
    &cross_branch,
    &["secret", "secret/file.txt", "secret/does_not_exist"],
  );
}

/// Round-19 `R18-N1` (`Drive::{add, delete_entry}` check `check_parent_write` against the actual
/// parent of `full`, not the client-supplied directory baton): Do grant stock `Unified` `rw` on
/// `/` and `/ro/child`, `r`-only on `/ro`, and open root `d0` to `add-file("ro/child", parent=d0)`
/// and `delete-entry("ro/child", parent=d0)`. Expect: both refuse `220004 Access denied` because
/// actual parent `/ro` is read-only.
#[test]
fn round19_r18_n1_parent_write_checks_actual_parent_of_full_path() {
  let mut replay = Replay::new();
  let seed_cmds = b"( open-root ( ( 0 ) 2:d0 ) ) ( add-dir ( 2:ro 2:d0 2:d1 ( ) ) ) \
    ( add-file ( 11:ro/existing 2:d1 2:f1 ( ) ) ) ( close-file ( 2:f1 ( ) ) ) \
    ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let mut seed_drive = Drive::new(alice_setup("/", Vec::new()));
  let mut seed_out = Vec::new();
  let mut accepted = None;
  for (item, _) in items(seed_cmds) {
    if let Step::Accepted(work) = replay.command(&mut seed_drive, &item, &mut seed_out) {
      accepted = Some(work);
    }
  }
  replay
    .repository
    .commit(
      RevisionToCommit::of_work(*accepted.expect("seed /ro/existing"), AprTime(1_000_000)).unwrap(),
    )
    .unwrap();

  let authz_text =
    b"[/]\nbob = rw\n[/ro]\nbob = r\n[/ro/child]\nbob = rw\n[/ro/existing]\nbob = rw\n";
  let unified = CommitRules::Unified(ruled(authz_text).rules(b"repo", Principal::User(b"bob")));
  let probes: [(&str, &[u8]); 2] = [
    (
      "add-file bypassing parent /ro via root baton",
      b"( open-root ( ( 1 ) 2:d0 ) ) ( add-file ( 8:ro/child 2:d0 2:f1 ( ) ) ) ",
    ),
    (
      "delete-entry bypassing parent /ro via root baton",
      b"( open-root ( ( 1 ) 2:d0 ) ) ( delete-entry ( 11:ro/existing ( 1 ) 2:d0 ) ) ",
    ),
  ];
  for (label, cmds) in probes {
    let mut s = alice_setup("/", Vec::new());
    s.rules = Some(unified.clone());
    let mut drive = Drive::new(s);
    let mut out = Vec::new();
    let mut refused = false;
    for (item, _) in items(cmds) {
      if matches!(replay.command(&mut drive, &item, &mut out), Step::Refused) {
        refused = true;
        break;
      }
    }
    assert!(refused, "{label}: must refuse 220004");
    assert!(
      String::from_utf8_lossy(&out).contains("220004"),
      "{label}: expected 220004 in {:?}",
      String::from_utf8_lossy(&out)
    );
  }
}

/// Round-21 `R20-W2` (`Drive::judge` re-verifies all pending `self.rows` against live
/// `CommitRules` BEFORE running FSFS conflict or lock checks): Do stage a modification to
/// `/secret/s.txt` at r1, pause at `Due::PreCommit`, then concurrently (1) lock `/secret/s.txt`
/// as owner AND (2) commit an out-of-date edit to `/secret/s.txt`, while revoking `bob`'s write
/// access to `/secret` (keeping `/public` writable). Resume `pre-commit` with `Ok(())`. Expect:
/// `Drive::judge` refuses with `220004` (`Unwritable`) BEFORE running lock/conflict checks, never
/// disclosing `160039`/`160035`/`160024`.
fn seed_secret_and_public_repo(replay: &mut Replay) {
  let seed = b"( open-root ( ( 0 ) 2:d0 ) ) \
    ( add-dir ( 6:public 2:d0 2:d1 ( ) ) ) ( close-dir ( 2:d1 ) ) \
    ( add-dir ( 6:secret 2:d0 2:d2 ( ) ) ) \
    ( add-file ( 12:secret/s.txt 2:d2 2:f1 ( ) ) ) ( close-file ( 2:f1 ( ) ) ) \
    ( close-dir ( 2:d2 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";
  let mut seed_drive = Drive::new(alice_setup("/", Vec::new()));
  let mut out = Vec::new();
  let mut work = None;
  for (item, _) in items(seed) {
    if let Step::Accepted(w) = replay.command(&mut seed_drive, &item, &mut out) {
      work = Some(w);
    }
  }
  replay
    .repository
    .commit(RevisionToCommit::of_work(*work.expect("seed r1"), AprTime(1_000_000)).unwrap())
    .unwrap();
}

fn drive_until_pre_commit(replay: &mut Replay, drive: &mut Drive, cmds: &[u8], out: &mut Vec<u8>) {
  for (item, _) in items(cmds) {
    let records = &replay.repository;
    let step = drive
      .command(
        records.index(),
        &replay.green(),
        records.locks(),
        &replay.texts,
        &item,
        out,
      )
      .unwrap();
    match step {
      Step::Taken => {}
      Step::Hook(Due::StartCommit { .. }) => {
        assert!(matches!(replay.resume(drive, Ok(()), out), Step::Taken));
      }
      Step::Hook(Due::PreCommit { .. }) => return,
      other => panic!("unexpected step before pre-commit: {other:?}"),
    }
  }
  panic!("drive must pause at Due::PreCommit");
}

#[test]
fn round21_r20_w2_drive_judge_rechecks_rows_before_lock_and_ood_verdict() {
  use crate::lock::{LockRequest, LockTarget};
  let mut replay = Replay::new();
  seed_secret_and_public_repo(&mut replay);

  let allow_both =
    CommitRules::Unified(ruled(b"[/]\nbob = rw\n").rules(b"repo", Principal::User(b"bob")));
  let revoke_secret = CommitRules::Unified(
    ruled(b"[/]\nbob = r\n[/public]\nbob = rw\n[/secret]\nbob =\n")
      .rules(b"repo", Principal::User(b"bob")),
  );
  let edit_cmds = b"( open-root ( ( 1 ) 2:d0 ) ) \
    ( open-dir ( 6:secret 2:d0 2:d1 ( 1 ) ) ) \
    ( open-file ( 12:secret/s.txt 2:d1 2:f1 ( 1 ) ) ) \
    ( change-file-prop ( 2:f1 3:foo ( 3:bar ) ) ) \
    ( close-file ( 2:f1 ( ) ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ";

  let mut s1 = alice_setup("/", Vec::new());
  s1.rules = Some(allow_both);
  let mut drive1 = Drive::new(s1);
  let mut out1 = Vec::new();
  drive_until_pre_commit(&mut replay, &mut drive1, edit_cmds, &mut out1);

  // Lock `/secret/s.txt` as `alice` so `world.locks.verdict` would fail `160039`/`160035` if reached.
  let req = LockRequest {
    user: Some("alice".to_owned()),
    comment: None,
    steal: false,
    targets: std::collections::BTreeMap::from([(
      "/secret/s.txt".to_owned(),
      LockTarget {
        current: None,
        token: None,
      },
    )]),
    ..LockRequest::default()
  };
  let mut nonce = 1u8;
  let locked = replay
    .repository
    .locks()
    .lock(
      &req,
      &Head(replay.repository.index()),
      AprTime(2_000_000),
      ROOM,
      &mut || {
        let mut bytes = [0u8; 16];
        bytes[0] = nonce;
        nonce = nonce.wrapping_add(1);
        bytes
      },
    )
    .expect("lock /secret/s.txt");
  assert!(!locked.entries.is_empty());
  replay
    .repository
    .apply_lock_entries(&locked.entries)
    .expect("apply lock entries");

  drive1.set_rules(Some(revoke_secret.clone()));
  let step1 = replay.resume(&mut drive1, Ok(()), &mut out1);
  assert!(
    matches!(step1, Step::Refused),
    "expected refused, got {step1:?}"
  );
  let wire1 = String::from_utf8_lossy(&out1);
  assert!(
    wire1.contains("220004"),
    "expected 220004 authz error, got {wire1:?}"
  );
  assert!(
    !wire1.contains("160039") && !wire1.contains("160035") && !wire1.contains("160024"),
    "must not leak lock/ood oracle before authz: {wire1:?}"
  );
}

fn assert_r22_s3_drive_revprops_room(drive: &mut Drive) {
  let v18 = vec![b'a'; 18];
  assert_eq!(
    drive.change_revision_properties(&[(b"k1".to_vec(), Some(v18))]),
    Ok(())
  );
  let v12 = vec![b'b'; 12];
  assert_eq!(
    drive.change_revision_properties(&[
      (b"ok".to_vec(), Some(b"12".to_vec())),
      (b"k2".to_vec(), Some(v12.clone())),
    ]),
    Err(DriveRefusal::Room { room: 32 })
  );
  assert!(
    !drive
      .pending()
      .revision_properties
      .iter()
      .any(|(name, _)| name == b"ok" || name == b"k2"),
    "refused revprop batch must not mutate revision_properties"
  );
  assert_eq!(
    drive.change_revision_properties(&[(b"k1".to_vec(), Some(b"ok".to_vec()))]),
    Ok(())
  );
  assert_eq!(
    drive.change_revision_properties(&[(b"k2".to_vec(), Some(v12))]),
    Ok(())
  );
  assert_eq!(
    drive.change_revision_properties(&[(b"k1".to_vec(), None), (b"k2".to_vec(), None)]),
    Ok(())
  );
}

fn assert_r22_s3_drive_locks_room(drive: &mut Drive) {
  assert_eq!(
    drive.present_locks(&[("/a".to_owned(), "t".repeat(18))]),
    Ok(())
  );
  assert_eq!(
    drive.present_locks(&[
      ("/b".to_owned(), "1234".to_owned()),
      ("/c".to_owned(), "0123456789".to_owned()),
    ]),
    Err(DriveRefusal::Room { room: 32 })
  );
  assert!(
    !drive.pending().presented.contains_key("/b") && !drive.pending().presented.contains_key("/c"),
    "refused present_locks batch must insert zero tokens"
  );
  assert_eq!(
    drive.present_locks(&[("/a".to_owned(), "xy".to_owned())]),
    Ok(())
  );
  assert_eq!(
    drive.present_locks(&[
      ("/b".to_owned(), "1234".to_owned()),
      ("/c".to_owned(), "0123456789".to_owned()),
    ]),
    Ok(())
  );
}

/// Round-23 `R22-S3` (`Drive::change_revision_properties` and `Drive::present_locks` charge net
/// byte growth against `setup.room` atomically without mutating on refusal, and release bytes on
/// shrink/removal): Do configure a tight `room`, fill it with revision properties, verify exceeding
/// `room` refuses `DriveRefusal::Room` leaving state unchanged, shrink/remove a property to free
/// room and succeed, then fill remaining room with `present_locks`, verify exceeding `room` refuses
/// `DriveRefusal::Room` atomically with zero tokens inserted, and verify overwriting an existing
/// lock token with a shorter token releases room.
#[test]
fn round23_r22_s3_drive_revprops_and_presented_locks_bounded_by_room() {
  let mut setup = alice_setup("/", vec![(b"svn:author".to_vec(), b"alice".to_vec())]);
  setup.room = 32;
  let mut drive = Drive::new(setup);
  assert_r22_s3_drive_revprops_room(&mut drive);
  assert_r22_s3_drive_locks_room(&mut drive);
  assert_r22_s3_drive_revprops_and_locks_room_tail(&mut drive);
}

fn assert_r22_s3_drive_revprops_and_locks_room_tail(drive: &mut Drive) {
  assert_eq!(drive.pending().presented.len(), 3);
}

/// Round-24 `R23-S2` (`Drive::new` charges initial non-`svn:author` `setup.revision_properties`
/// and `setup.locks.presented` against `setup.room`, while excluding `svn:author`): Do construct
/// a `Drive` with `room = 256 * 1024`, a 200 KiB initial `svn:log`, `svn:author`, and a 16 KiB
/// initial presented lock token. Expect: subsequent `present_locks` / `change_revision_properties`
/// exceeding the remaining ~40 KiB fail with `DriveRefusal::Room`, shrinking/removing the initial
/// `svn:log` releases its 200 KiB back to `room`, and a drive with only `svn:author` starts with
/// full room available.
#[test]
fn round24_r23_s2_initial_revprops_and_presented_locks_charged_in_drive_new() {
  let initial_log = vec![b'z'; 200 * 1024];
  let mut setup = alice_setup(
    "/",
    vec![
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:log".to_vec(), initial_log),
    ],
  );
  setup.room = 256 * 1024;
  setup
    .locks
    .presented
    .insert("/seed.txt".to_owned(), "t".repeat(16 * 1024));
  let mut drive = Drive::new(setup);

  assert_eq!(
    drive.present_locks(&[("/over.txt".to_owned(), "k".repeat(50 * 1024))]),
    Err(DriveRefusal::Room { room: 256 * 1024 })
  );
  assert_eq!(
    drive.change_revision_properties(&[(b"custom".to_vec(), Some(vec![b'c'; 50 * 1024]))]),
    Err(DriveRefusal::Room { room: 256 * 1024 })
  );
  assert_eq!(
    drive.change_revision_properties(&[(b"svn:log".to_vec(), None)]),
    Ok(())
  );
  assert_eq!(
    drive.present_locks(&[("/now_fits.txt".to_owned(), "k".repeat(200 * 1024))]),
    Ok(())
  );

  let mut author_only = alice_setup(
    "/",
    vec![(b"svn:author".to_vec(), b"very-long-author".to_vec())],
  );
  author_only.room = 16;
  let mut author_drive = Drive::new(author_only);
  assert_eq!(
    author_drive.change_revision_properties(&[(b"k".to_vec(), Some(vec![b'a'; 15]))]),
    Ok(())
  );
}

/// Round-25 `R24-W1` (`Drive::change_dir_prop` checks the directory's pre-mutation base created
/// revision even after a child addition makes the directory mutable in the transaction): Do open
/// `/trunk/project` with stale base `1` (while created at `3`), add a child directory beneath it,
/// and then send `change-dir-prop`. Expect: `160028` (`SVN_ERR_FS_TXN_OUT_OF_DATE`), and with
/// future base `99999` expect `160006` (`SVN_ERR_FS_NO_SUCH_REVISION`).
#[test]
fn round25_r24_w1_change_dir_prop_after_child_add_rejects_stale_and_future_base() {
  let replay = replayed_until("edit-large");
  assert_eq!(replay.repository.youngest(), 3);
  let cases = [
    (
      "stale base after child add",
      b"( open-root ( ( 3 ) 2:d0 ) ) \
        ( open-dir ( 5:trunk 2:d0 2:d1 ( 1 ) ) ) \
        ( add-dir ( 11:trunk/child 2:d1 2:d2 ( ) ) ) \
        ( change-dir-prop ( 2:d1 3:key ( 3:val ) ) ) "
        .as_slice(),
      160_028_u32,
    ),
    (
      "future base after child add",
      b"( open-root ( ( 3 ) 2:d0 ) ) \
        ( open-dir ( 5:trunk 2:d0 2:d1 ( 99999 ) ) ) \
        ( add-dir ( 11:trunk/child 2:d1 2:d2 ( ) ) ) \
        ( change-dir-prop ( 2:d1 3:key ( 3:val ) ) ) "
        .as_slice(),
      160_006_u32,
    ),
  ];
  for (label, cmds, expected_code) in cases {
    let mut drive = Drive::new(alice_setup("/", Vec::new()));
    let mut out = Vec::new();
    let mut last = Last::Taken;
    for (item, _) in items(cmds) {
      last = kind_of(&replay.command(&mut drive, &item, &mut out));
    }
    assert_eq!(last, Last::Refused, "{label}");
    let failure = items(&out)
      .into_iter()
      .find_map(|(item, _)| failure_of(&item))
      .expect("failure");
    assert_eq!(failure.0, u64::from(expected_code), "{label}: {failure:?}");
  }
}

/// Round-25 `R24-W3` (2-bucket `text_held` vs `meta_held` separation + identical node property
/// deduplication): Do construct a `Drive` with `room = 256 KiB`, a `200 KiB` initial `svn:log`,
/// and a `16 KiB` initial lock token; then stream a `96 KiB` `textdelta-chunk` on `n.bin` AND set
/// an identical `180 KiB` property on two files. Expect: `text_held` is never starved by initial
/// revprops/locks, identical property lists charge `text_held` once, and the commit reaches
/// `Step::Accepted`.
#[test]
fn round25_r24_w3_revprops_and_locks_do_not_starve_textdelta_or_node_props() {
  let replay = replayed_until("edit-large");
  let mut setup = alice_setup(
    "/trunk/project",
    vec![
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:log".to_vec(), vec![b'l'; 200 * 1024]),
    ],
  );
  setup.room = 256 * 1024;
  setup
    .locks
    .presented
    .insert("/trunk/project/unrelated".to_owned(), "t".repeat(16 * 1024));
  let mut drive = Drive::new(setup);
  let payload = vec![b'x'; 96 * 1024];
  let mut enc = crate::svndiff::Encoder::new(crate::svndiff::Version::Zero);
  let mut delta = enc.header().to_vec();
  enc
    .window(
      &crate::svndiff::Window {
        source_offset: 0,
        source_len: 0,
        target_len: 96 * 1024,
        instructions: vec![crate::svndiff::Instruction::New { length: 96 * 1024 }],
        new_data: payload,
      },
      crate::svndiff::Compression::Stored,
      &mut delta,
    )
    .expect("encode svndiff");
  let prop_val = vec![b'p'; 180 * 1024];
  let mut cmds = Vec::new();
  cmds.extend_from_slice(
    b"( open-root ( ( 3 ) 2:d0 ) ) \
      ( add-file ( 5:n.bin 2:d0 2:c1 ( ) ) ) \
      ( apply-textdelta ( 2:c1 ( ) ) ) ",
  );
  cmds.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", delta.len()).as_bytes());
  cmds.extend_from_slice(&delta);
  cmds.extend_from_slice(b" ) ) ( textdelta-end ( 2:c1 ) ) ");
  cmds.extend_from_slice(
    format!("( change-file-prop ( 2:c1 4:meta ( {}:", prop_val.len()).as_bytes(),
  );
  cmds.extend_from_slice(&prop_val);
  cmds.extend_from_slice(
    b" ) ) ) ( close-file ( 2:c1 ( ) ) ) ( add-file ( 6:n2.bin 2:d0 2:c2 ( ) ) ) ",
  );
  cmds.extend_from_slice(
    format!("( change-file-prop ( 2:c2 4:meta ( {}:", prop_val.len()).as_bytes(),
  );
  cmds.extend_from_slice(&prop_val);
  cmds.extend_from_slice(
    b" ) ) ) ( close-file ( 2:c2 ( ) ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
  );

  let mut out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(&cmds) {
    last = kind_of(&replay.command(&mut drive, &item, &mut out));
  }
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(
    last,
    Last::Accepted,
    "revprops/locks must not starve textdelta or deduplicated node props: {failure:?}"
  );
}

/// Round-25 `R24-W3` (zero-amplification `presented_locks` + incremental `meta_room` enforcement in
/// `commit_with_rules`): Do invoke `commit_with_rules` with a 20 KiB `base_path` and 100 lock
/// tokens under (1) `room = 32 KiB` (fits without `base_path x 100` amplification), (2) `room = 21 KiB`
/// (exceeds un-amplified `base_path + tokens` -> refused immediately with `210009` and NO
/// `( success ( ) )`), and (3) zero locks with `svn:log` exceeding `room` (refused immediately with
/// `210009` and NO `( success ( ) )`).
#[test]
fn round25_r24_w3_commit_locks_avoids_base_path_amplification_and_bounds_initial_meta() {
  let long_base = format!("/{}", "a".repeat(20 * 1024));
  let pairs: Vec<(String, String)> = (0..100_usize)
    .map(|index| {
      (
        format!("f{index:03}"),
        format!("opaquelocktoken:{index:03}"),
      )
    })
    .collect();
  let lock_items: Vec<Value<'_>> = pairs
    .iter()
    .map(|(path, token)| {
      Value::List(vec![
        Value::String(path.as_bytes()),
        Value::String(token.as_bytes()),
      ])
    })
    .collect();
  let params = vec![
    Value::String(b"msg"),
    Value::List(lock_items),
    Value::Word("false"),
    Value::List(Vec::new()),
  ];
  let session = Session {
    base_path: &long_base,
    repository_url: "svn://fixture/repo",
    filesystem: "repo",
    user: Some("alice"),
    anonymous: Access::None,
    authenticated: Access::Write,
    can_authenticate: true,
    authz: None,
  };

  // (1) 20 KiB base_path + 100 tokens (~2.3 KiB) fits cleanly inside 32 KiB (no 2 MiB amplification).
  let mut ok_out = Vec::new();
  let ok_start = Start {
    transaction: "1-1".to_owned(),
    now: AprTime(1),
    room: 32 * 1024,
    meta_room: 32 * 1024,
    authenticated_now: true,
  };
  let begun = commit_with_rules(&params, &session, ok_start, None, &mut ok_out).expect("commit");
  assert!(
    matches!(begun, Begun::Driving(_)),
    "20 KiB base_path + 100 tokens must fit in 32 KiB without base_path amplification: {:?}",
    String::from_utf8_lossy(&ok_out)
  );

  // (2) Un-amplified base_path + tokens (~22.8 KiB) exceeding 21 KiB room must refuse 210009.
  let mut lock_over_out = Vec::new();
  let tight_start = Start {
    transaction: "1-2".to_owned(),
    now: AprTime(1),
    room: 21 * 1024,
    meta_room: 21 * 1024,
    authenticated_now: true,
  };
  let refused =
    commit_with_rules(&params, &session, tight_start, None, &mut lock_over_out).expect("commit");
  assert!(
    matches!(refused, Begun::Answered),
    "must refuse over meta_room"
  );
  let lock_fail = items(&lock_over_out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(lock_fail.map(|f| f.0), Some(210_009));

  // (3) Oversized svn:log alone exceeding room must refuse 210009 with no `( success ( ) )`.
  let big_log = vec![b'z'; 4096];
  let log_params = vec![
    Value::String(&big_log),
    Value::List(Vec::new()),
    Value::Word("false"),
  ];
  let mut log_over_out = Vec::new();
  let small_start = Start {
    transaction: "1-3".to_owned(),
    now: AprTime(1),
    room: 1024,
    meta_room: 1024,
    authenticated_now: true,
  };
  let root_session = Session {
    base_path: "/",
    ..session
  };
  let refused_log = commit_with_rules(
    &log_params,
    &root_session,
    small_start,
    None,
    &mut log_over_out,
  )
  .expect("commit");
  assert!(matches!(refused_log, Begun::Answered));
  let log_fail = items(&log_over_out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(log_fail.map(|f| f.0), Some(210_009));
  assert!(
    !String::from_utf8_lossy(&log_over_out).contains("success"),
    "refused commit must not write ( success ( ) ): {}",
    String::from_utf8_lossy(&log_over_out)
  );
}

/// Round-25 `R24-W3` (fallible `Drive::try_new` / `Drive::try_new_with_meta_room` enforces
/// `initial_meta_held <= meta_room` immediately at construction): Do construct a `Setup` whose
/// initial `svn:log` exceeds `room`, verify `Drive::try_new` returns `Err(DriveRefusal::Room)`,
/// and verify `Drive::try_new_with_meta_room` accepts when `meta_room >= initial_meta_held` while
/// still keeping `text_held` capped at `setup.room`.
#[test]
fn round25_r24_w3_drive_try_new_refuses_initial_meta_past_meta_room() {
  let mut setup = alice_setup(
    "/",
    vec![
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:log".to_vec(), vec![b'x'; 200]),
    ],
  );
  setup.room = 100;
  assert_eq!(
    Drive::try_new(setup.clone()).err(),
    Some(DriveRefusal::Room { room: 100 })
  );
  assert_eq!(
    Drive::try_new_with_meta_room(setup.clone(), 206).err(),
    Some(DriveRefusal::Room { room: 206 })
  );
  let mut ok_drive = Drive::try_new_with_meta_room(setup, 256)
    .expect("207 B initial revprop fits in 256 B meta_room");
  assert_eq!(
    ok_drive.change_revision_properties(&[(b"extra".to_vec(), Some(vec![b'y'; 60]))]),
    Err(DriveRefusal::Room { room: 256 })
  );
}

/// Encodes one stored svndiff0 payload of `size` bytes for wire commit room tests.
fn svndiff_payload(size: usize) -> Vec<u8> {
  let len_u64 = u64::try_from(size).expect("svndiff size fits in u64");
  let mut enc = crate::svndiff::Encoder::new(crate::svndiff::Version::Zero);
  let mut delta = enc.header().to_vec();
  enc
    .window(
      &crate::svndiff::Window {
        source_offset: 0,
        source_len: 0,
        target_len: len_u64,
        instructions: vec![crate::svndiff::Instruction::New { length: len_u64 }],
        new_data: vec![b'x'; size],
      },
      crate::svndiff::Compression::Stored,
      &mut delta,
    )
    .expect("encode svndiff");
  delta
}

/// Asserts `commit_with_rules` refuses `params` on `session` with `210_009` BEFORE writing
/// `( success ( ) )`.
fn assert_commit_refuses_210009(params: &[Value<'_>], session: &Session<'_>, start: Start) {
  let mut out = Vec::new();
  let begun = commit_with_rules(params, session, start, None, &mut out).expect("commit");
  assert!(
    matches!(begun, Begun::Answered),
    "expected Begun::Answered on 210009 refusal, got {begun:?}: {}",
    String::from_utf8_lossy(&out)
  );
  let fail = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(fail.map(|f| f.0), Some(210_009));
  assert!(
    !String::from_utf8_lossy(&out).contains("success"),
    "refused commit must not write ( success ( ) ): {}",
    String::from_utf8_lossy(&out)
  );
}

/// Round-25 `R24-W3` (`svn://` & `svn+ssh://` `meta_room` parity): Do invoke `commit_with_rules`
/// with `room = 139 KiB` and `meta_room = 1 MiB` carrying `3 × 90 KiB` revprops (~277 KiB) plus a
/// `64 KiB` text delta. Expect: accepted to `Last::Accepted`, while a `150 KiB` text delta still
/// refuses with `210_009` against `setup.room` (`139 KiB`) and `meta_room = 200 KiB` refuses the
/// `3 × 90 KiB` revprops with `210_009` BEFORE `( success ( ) )`.
#[test]
fn round25_r24_w3_wire_commit_meta_room_admits_large_revprops_and_64k_text_while_bounding_meta() {
  let replay = replayed_until("edit-large");
  let val = vec![b'V'; 90 * 1024];
  let revprop_items = vec![
    Value::List(vec![Value::String(b"svn:log"), Value::String(b"small log")]),
    Value::List(vec![Value::String(b"review:p0"), Value::String(&val)]),
    Value::List(vec![Value::String(b"review:p1"), Value::String(&val)]),
    Value::List(vec![Value::String(b"review:p2"), Value::String(&val)]),
  ];
  let params = vec![
    Value::String(b"small log"),
    Value::List(Vec::new()),
    Value::Word("false"),
    Value::List(revprop_items),
  ];
  let session = Session {
    base_path: "/trunk/project",
    repository_url: "svn://fixture/repo",
    filesystem: "repo",
    user: Some("alice"),
    anonymous: Access::None,
    authenticated: Access::Write,
    can_authenticate: true,
    authz: None,
  };

  // (1) 3 x 90 KiB revprops + 64 KiB textdelta succeeds with room = 139 KiB, meta_room = 1 MiB.
  let mut ok_out = Vec::new();
  let ok_start = Start {
    transaction: "3-1".to_owned(),
    now: AprTime(1),
    room: 139 * 1024,
    meta_room: 1024 * 1024,
    authenticated_now: true,
  };
  let Begun::Driving(mut drive) =
    commit_with_rules(&params, &session, ok_start, None, &mut ok_out).expect("commit")
  else {
    panic!(
      "3x90 KiB revprops must fit in 1 MiB meta_room: {}",
      String::from_utf8_lossy(&ok_out)
    );
  };
  let delta_64k = svndiff_payload(64 * 1024);
  let mut cmds = Vec::new();
  cmds.extend_from_slice(
    b"( open-root ( ( 3 ) 2:d0 ) ) \
      ( add-file ( 5:n.bin 2:d0 2:c1 ( ) ) ) \
      ( apply-textdelta ( 2:c1 ( ) ) ) ",
  );
  cmds.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", delta_64k.len()).as_bytes());
  cmds.extend_from_slice(&delta_64k);
  cmds.extend_from_slice(
    b" ) ) ( textdelta-end ( 2:c1 ) ) ( close-file ( 2:c1 ( ) ) ) \
      ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
  );
  let mut drive_out = Vec::new();
  let mut last = Last::Taken;
  for (item, _) in items(&cmds) {
    last = kind_of(&replay.command(&mut drive, &item, &mut drive_out));
  }
  assert_eq!(
    last,
    Last::Accepted,
    "64 KiB textdelta must land under 139 KiB text room alongside 277 KiB revprops: {}",
    String::from_utf8_lossy(&drive_out)
  );

  // (2) Text room stays 139 KiB: two concurrent 80 KiB partial textdelta chunks (~160 KiB) still
  //     refuse with 210_009 against setup.room (139 KiB) even with 1 MiB meta_room.
  let mut over_text_begin = Vec::new();
  let over_text_start = Start {
    transaction: "3-2".to_owned(),
    now: AprTime(1),
    room: 139 * 1024,
    meta_room: 1024 * 1024,
    authenticated_now: true,
  };
  let Begun::Driving(mut text_drive) = commit_with_rules(
    &params,
    &session,
    over_text_start,
    None,
    &mut over_text_begin,
  )
  .expect("commit") else {
    panic!("commit begin must succeed before oversized textdelta");
  };
  let delta_80k = svndiff_payload(80 * 1024);
  let partial_80k = &delta_80k[..delta_80k.len() - 1];
  let mut big_cmds = Vec::new();
  big_cmds.extend_from_slice(
    b"( open-root ( ( 3 ) 2:d0 ) ) \
      ( add-file ( 6:b1.bin 2:d0 2:c1 ( ) ) ) \
      ( apply-textdelta ( 2:c1 ( ) ) ) ",
  );
  big_cmds.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", partial_80k.len()).as_bytes());
  big_cmds.extend_from_slice(partial_80k);
  big_cmds.extend_from_slice(
    b" ) ) ( add-file ( 6:b2.bin 2:d0 2:c2 ( ) ) ) \
      ( apply-textdelta ( 2:c2 ( ) ) ) ",
  );
  big_cmds.extend_from_slice(format!("( textdelta-chunk ( 2:c2 {}:", partial_80k.len()).as_bytes());
  big_cmds.extend_from_slice(partial_80k);
  big_cmds.extend_from_slice(b" ) ) ");
  let mut big_out = Vec::new();
  for (item, _) in items(&big_cmds) {
    let _ = replay.command(&mut text_drive, &item, &mut big_out);
  }
  let text_fail = items(&big_out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert_eq!(
    text_fail.map(|f| f.0),
    Some(210_009),
    "160 KiB pending textdelta must still refuse against 139 KiB setup.room"
  );

  // (3) 3 x 90 KiB revprops (~277 KiB) past meta_room = 200 KiB refuses 210_009 before success.
  let tight_start = Start {
    transaction: "3-3".to_owned(),
    now: AprTime(1),
    room: 139 * 1024,
    meta_room: 200 * 1024,
    authenticated_now: true,
  };
  assert_commit_refuses_210009(&params, &session, tight_start);
}

/// Round-25 `R24-W3` (`svn://` & `svn+ssh://` `meta_room` parity with 2,500 locked files): Do
/// invoke `commit_with_rules` with `room = 139 KiB` and `meta_room = 1 MiB` carrying `2,500`
/// locked files under a 60-char dir (`~303 KiB` under `base_path = "/"` and `~151 KiB` compact
/// under `base_path = "/<60 d's>"`). Expect: both are accepted under `meta_room = 1 MiB`, while
/// exceeding `meta_room` (either locks alone or revprops + compact locks) refuses with `210_009`
/// BEFORE `( success ( ) )`.
#[test]
fn round25_r24_w3_wire_commit_meta_room_admits_2500_locked_files_and_refuses_past_meta_room() {
  let dir60 = "d".repeat(60);
  let root_pairs: Vec<(String, String)> = (0..2500_usize)
    .map(|index| {
      (
        format!("{dir60}/f{index:05}.txt"),
        format!("opaquelocktoken:00000000-0000-0000-0000-0000000{index:05}"),
      )
    })
    .collect();
  let root_lock_items: Vec<Value<'_>> = root_pairs
    .iter()
    .map(|(path, token)| {
      Value::List(vec![
        Value::String(path.as_bytes()),
        Value::String(token.as_bytes()),
      ])
    })
    .collect();
  let root_params = vec![
    Value::String(b"change locked"),
    Value::List(root_lock_items),
    Value::Word("false"),
    Value::List(Vec::new()),
  ];
  let root_session = Session {
    base_path: "/",
    repository_url: "svn://fixture/repo",
    filesystem: "repo",
    user: Some("alice"),
    anonymous: Access::None,
    authenticated: Access::Write,
    can_authenticate: true,
    authz: None,
  };

  // (1) 2,500 locked files under 60-char dir (~303 KiB) fits in meta_room = 1 MiB (room = 139 KiB).
  let mut root_ok_out = Vec::new();
  let root_ok = commit_with_rules(
    &root_params,
    &root_session,
    Start {
      transaction: "4-1".to_owned(),
      now: AprTime(1),
      room: 139 * 1024,
      meta_room: 1024 * 1024,
      authenticated_now: true,
    },
    None,
    &mut root_ok_out,
  )
  .expect("commit");
  assert!(
    matches!(root_ok, Begun::Driving(_)),
    "2,500 locked files (~303 KiB) must fit in 1 MiB meta_room: {}",
    String::from_utf8_lossy(&root_ok_out)
  );

  // (2) Same 2,500 locked files (~303 KiB) past meta_room = 250 KiB refuses 210_009 before success.
  assert_commit_refuses_210009(
    &root_params,
    &root_session,
    Start {
      transaction: "4-2".to_owned(),
      now: AprTime(1),
      room: 139 * 1024,
      meta_room: 250 * 1024,
      authenticated_now: true,
    },
  );

  // (3) Non-root 60-char base_path: compact 2,500 locked files (~151 KiB) fits in 1 MiB meta_room,
  //     and combined revprops (50 KiB) + compact locks (~201 KiB) refuses past 200 KiB meta_room.
  let sub_base = format!("/{dir60}");
  let sub_pairs: Vec<(String, String)> = (0..2500_usize)
    .map(|index| {
      (
        format!("f{index:05}.txt"),
        format!("opaquelocktoken:00000000-0000-0000-0000-0000000{index:05}"),
      )
    })
    .collect();
  let sub_lock_items: Vec<Value<'_>> = sub_pairs
    .iter()
    .map(|(path, token)| {
      Value::List(vec![
        Value::String(path.as_bytes()),
        Value::String(token.as_bytes()),
      ])
    })
    .collect();
  let sub_session = Session {
    base_path: &sub_base,
    ..root_session
  };
  let sub_ok_params = vec![
    Value::String(b"change locked"),
    Value::List(sub_lock_items.clone()),
    Value::Word("false"),
    Value::List(Vec::new()),
  ];
  let mut sub_ok_out = Vec::new();
  let sub_ok = commit_with_rules(
    &sub_ok_params,
    &sub_session,
    Start {
      transaction: "4-3".to_owned(),
      now: AprTime(1),
      room: 139 * 1024,
      meta_room: 1024 * 1024,
      authenticated_now: true,
    },
    None,
    &mut sub_ok_out,
  )
  .expect("commit");
  assert!(
    matches!(sub_ok, Begun::Driving(_)),
    "compact 2,500 locked files (~151 KiB) must fit in 1 MiB meta_room: {}",
    String::from_utf8_lossy(&sub_ok_out)
  );

  let big_log = vec![b'L'; 50 * 1024];
  let sub_over_params = vec![
    Value::String(&big_log),
    Value::List(sub_lock_items),
    Value::Word("false"),
    Value::List(vec![Value::List(vec![
      Value::String(b"svn:log"),
      Value::String(&big_log),
    ])]),
  ];
  assert_commit_refuses_210009(
    &sub_over_params,
    &sub_session,
    Start {
      transaction: "4-4".to_owned(),
      now: AprTime(1),
      room: 139 * 1024,
      meta_room: 200 * 1024,
      authenticated_now: true,
    },
  );
}

/// Round-26 `R25-W-N3` (`Pending::lock_tokens` requires a `'/'` segment boundary or exact match
/// when stripping `base_path`, matching `compact_lock_key`): Do call `lock_tokens()` with
/// `base_path = "/dir"` over keys `"/dir"`, `"/dir/file"`, and `"/dir2/file"`. Expect: `"/dir2/file"`
/// yields `"dir2/file"`, never `"2/file"`.
#[test]
fn round26_r25_w_n3_lock_tokens_requires_segment_boundary() {
  let presented: BTreeMap<String, String> = [
    ("/dir", "opaquelocktoken:exact"),
    ("/dir/file", "opaquelocktoken:inside"),
    ("/dir2/file", "opaquelocktoken:sibling"),
  ]
  .into_iter()
  .map(|(path, token)| (path.to_owned(), token.to_owned()))
  .collect();
  let (rows, texts, property_lists) = (
    BTreeMap::new(),
    std::collections::BTreeSet::new(),
    BTreeMap::new(),
  );
  let pending = Pending {
    transaction: "0-0",
    base: 0,
    revision_properties: &[],
    rows: &rows,
    texts: &texts,
    property_lists: &property_lists,
    base_path: "/dir",
    presented: &presented,
    keep_locks: false,
  };
  let pair = |path: &str, token: &str| (path.to_owned(), token.to_owned());
  assert_eq!(
    pending.lock_tokens(),
    vec![
      pair("", "opaquelocktoken:exact"),
      pair("file", "opaquelocktoken:inside"),
      pair("dir2/file", "opaquelocktoken:sibling"),
    ]
  );
}

/// Round-26 `R25-W-N4` (`Drive::set_meta_room` preserves `Drive::new`'s documented invariant that
/// `meta_held > meta_room` refuses on the first command rather than silently lifting `meta_room` to
/// `meta_held`): Do construct `Drive::new` with initial `svn:log` exceeding `setup.room`, call
/// `set_meta_room` with a budget still below `meta_held`, send `open-root`, and assert `210009`.
#[test]
fn round26_r25_w_n4_set_meta_room_preserves_initial_overflow_refusal() {
  let replay = replayed_until("mkdir");
  let setup = Setup {
    base_path: "/".to_owned(),
    repository_url: REPOSITORY.to_owned(),
    filesystem: "fixture".to_owned(),
    transaction: "0-1".to_owned(),
    locks: CommitLocks {
      user: Some("alice".to_owned()),
      ..CommitLocks::default()
    },
    now: AprTime(0),
    room: 64,
    rules: None,
    revision_properties: vec![
      (b"svn:author".to_vec(), b"alice".to_vec()),
      (b"svn:log".to_vec(), vec![b'z'; 256]),
    ],
  };
  let mut drive = Drive::new(setup);
  drive.set_meta_room(128);
  let open_root = Value::List(vec![
    Value::Word("open-root"),
    Value::List(vec![Value::List(vec![]), Value::String(b"r0")]),
  ]);
  let mut out = Vec::new();
  let step = replay.command(&mut drive, &open_root, &mut out);
  assert_eq!(kind_of(&step), Last::Refused);
  let failure = items(&out)
    .into_iter()
    .find_map(|(item, _)| failure_of(&item));
  assert!(
    matches!(failure, Some((210_009, _))),
    "set_meta_room must not mask initial meta_held > meta_room overflow: {failure:?}"
  );
}
