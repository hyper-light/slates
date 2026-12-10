//! Tests of the daemon's svn:// listener (A-689, A-695; §4.17.4 piece 7): a daemon in-process starts it from its
//! configuration, and a client over loopback writes the bytes stock `svn` 1.15.0 wrote to stock `svnserve` 1.15.0 for a
//! URL no repository holds and for a repository that allows no one (`crates/svn/fixtures/handshake/no-repository.*.bin`
//! and `no-access.*.bin`).

use std::io::{Read, Write};
use std::net::TcpStream as ClientStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use slates_db::HostId;
use slates_db::catalog::Principal;
use slates_ipc::protocol::{CredentialMaterial, ObjectFormat, ReplyBody, RequestBody, VcsTool};
use slates_rt::tcp::{Ipv4Addr, SocketAddrV4};

use crate::daemon::{Daemon, SegmentSource};

/// Shape: the daemon's shards: two, so the listener's control shard is one of several, as a daemon runs.
const SHARDS: u16 = 2;
/// Shape: how long the client waits for each read: the daemon's liveness budget.
const PATIENCE_NS: u64 = crate::daemon::LIVENESS_BUDGET_NS;
/// Shape: how long a client waits for an answer that runs hooks: a hang's bound, not a hook's. The daemon holds a hook
/// only to the bound its runs taught it, so a first run lasts as long as the machine makes it: on a loaded Mac (load
/// ~60, w-perf 2026-11-20) a hook's process took past the ten windows these tests once waited, 1 run in 3, and the read
/// that timed out returned the answer part-way, read as a wrong answer (R3, the hook test flake). Sixty windows hold
/// three times the longest seen (22 s a test against 2.3 s).
#[cfg(unix)]
const HOOK_PATIENCE_NS: u64 = 60 * PATIENCE_NS;
/// Format: what stock `svnserve` 1.15.0 wrote to stock `svn` 1.15.0 asking for [`RECORDED_URL`] under a root holding no
/// repository: its greeting, then its refusal (recorded on the Mac Studio, 2026-11-19).
const SERVER_BYTES: &[u8] =
  include_bytes!("../../../svn/fixtures/handshake/no-repository.server.bin");
/// Format: what that client wrote: its answer to the greeting, naming [`RECORDED_URL`].
const CLIENT_BYTES: &[u8] =
  include_bytes!("../../../svn/fixtures/handshake/no-repository.client.bin");
/// Format: the URL the recorded client named, at `svnserve`'s default port; a client of the listener names its port.
const RECORDED_URL: &str = "svn://127.0.0.1/missing";
/// Format: where the recorded server's refusal starts, after its greeting.
const REFUSAL_START: &[u8] = b"( failure ";
/// Format: the capability `svnserve`'s greeting announces and slates' does not, its word and the space after it: a
/// sender uses zlib only with a peer that announced `svndiff1` (`marshal.c`), so slates never receives zlib (§4.17.4
/// "5. The wire"; `slates_svn::handshake`).
const SVNDIFF1: &str = "svndiff1 ";
/// Format: what stock `svnserve` 1.15.0 wrote to stock `svn` 1.15.0 asking for [`NONE_URL`], a repository whose
/// configuration allows no one: its greeting, then "No access allowed to this repository" (recorded on the Mac Studio,
/// 2026-11-19).
const NO_ACCESS_SERVER: &[u8] =
  include_bytes!("../../../svn/fixtures/handshake/no-access.server.bin");
/// Format: what that client wrote: its answer to the greeting, naming [`NONE_URL`].
const NO_ACCESS_CLIENT: &[u8] =
  include_bytes!("../../../svn/fixtures/handshake/no-access.client.bin");
/// Format: the URL the recorded client named for the repository that allows no one.
const NONE_URL: &str = "svn://127.0.0.1/none";
/// Shape: the partition of the listener's shard, the control shard.
const LISTENER: usize = 0;
/// Shape: the partition of the other shard, which a connection moves to.
const OTHER: usize = 1;
/// Shape: the uid of the repositories' owner.
const OWNER: u32 = 1234;

/// A daemon of [`SHARDS`] shards whose configuration asks for the svn:// listener at `address`.
fn daemon(address: SocketAddrV4) -> crate::test_store::StoredDaemon {
  static NEXT: AtomicU32 = AtomicU32::new(0);
  let profile = crate::daemon::test_profile();
  let instance = format!(
    "vcs-svn-{}-{}",
    std::process::id(),
    NEXT.fetch_add(1, Ordering::Relaxed)
  );
  let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(SHARDS));
  config.vcs_svn = Some(address);
  // A Subversion repository's history lands on the node's changeset store (C2): the daemon holds one.
  let daemon = crate::test_store::StoredDaemon::start(
    "vcs-svn",
    &profile,
    config,
    SegmentSource::Create { name: instance },
  )
  .expect("the daemon starts");
  daemon
    .bootstrap(true)
    .expect("the daemon creates its initial group");
  daemon
}

/// The URL a client of the listener at loopback `port` names for the repository `missing`, as [`RECORDED_URL`] did.
fn url_at(port: u16) -> String {
  format!("svn://127.0.0.1:{port}/missing")
}

/// ra_svn's string item holding `text`: its length, a colon, its bytes (`marshal.c`).
fn string_item(text: &str) -> String {
  format!("{}:{text}", text.len())
}

/// `svnserve`'s words refusing `url`, under a root that holds no repository (`serve.c` `find_repos`).
fn no_repository(url: &str) -> String {
  format!("No repository found in '{url}'")
}

/// `recorded` with its one item `item` written as `replacement`: the recording must hold `item` exactly once, so the
/// replacement keeps every other byte as stock Subversion wrote it.
fn replaced(recorded: &[u8], item: &str, replacement: &str) -> Vec<u8> {
  let item = item.as_bytes();
  let places: Vec<usize> = recorded
    .windows(item.len())
    .enumerate()
    .filter(|(_, window)| *window == item)
    .map(|(place, _)| place)
    .collect();
  assert_eq!(places.len(), 1, "the recording holds the item once");
  let place = places[0];
  let mut bytes = recorded[..place].to_vec();
  bytes.extend_from_slice(replacement.as_bytes());
  bytes.extend_from_slice(&recorded[place + item.len()..]);
  bytes
}

/// The recorded client's answer, naming the listener at `port`.
fn answer_naming(port: u16) -> Vec<u8> {
  replaced(
    CLIENT_BYTES,
    &string_item(RECORDED_URL),
    &string_item(&url_at(port)),
  )
}

/// The recorded greeting, its `svndiff1` taken out ([`SVNDIFF1`]), and the recorded refusal naming the listener at
/// `port`.
fn svnserves_answers(port: u16) -> (Vec<u8>, Vec<u8>) {
  let refusal = SERVER_BYTES
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  (
    replaced(&SERVER_BYTES[..refusal], SVNDIFF1, ""),
    replaced(
      &SERVER_BYTES[refusal..],
      &string_item(&no_repository(RECORDED_URL)),
      &string_item(&no_repository(&url_at(port))),
    ),
  )
}

/// What `stream` reads before the listener has sent `wanted` bytes, ends the connection, or is silent past the
/// stream's patience: as many bytes as came.
fn read_up_to(stream: &mut ClientStream, wanted: usize) -> Vec<u8> {
  let mut read = Vec::new();
  let mut chunk = [0u8; 4096];
  while read.len() < wanted {
    match stream.read(&mut chunk) {
      Ok(0) | Err(_) => break,
      Ok(taken) => read.extend_from_slice(&chunk[..taken]),
    }
  }
  read
}

/// Connects to the listener at loopback `port`, reads as many bytes as a greeting of `greeting_bytes` holds, writes
/// `answer`, and reads until the listener ends the connection: what came before the answer, and after, as text.
fn exchange(port: u16, greeting_bytes: usize, answer: &[u8]) -> (String, String) {
  let mut stream = ClientStream::connect(("127.0.0.1", port)).expect("the listener takes it");
  stream
    .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
    .expect("a read timeout");
  let greeted = read_up_to(&mut stream, greeting_bytes);
  stream.write_all(answer).expect("the answer is sent");
  let mut rest = Vec::new();
  stream
    .read_to_end(&mut rest)
    .expect("the listener ends the connection");
  (text(&greeted), text(&rest))
}

/// `bytes` as text, for a comparison that prints both sides.
fn text(bytes: &[u8]) -> String {
  String::from_utf8_lossy(bytes).into_owned()
}

/// A-689 (§4.17.4 piece 7). Do: start a daemon asked for the svn:// listener on loopback at a port the system picks;
/// connect to the port it reports, read its first bytes, answer them as stock `svn` 1.15.0 answered `svnserve`, naming
/// the repository `missing` at the listener's port, and read until the connection ends. Expect: the greeting is
/// `svnserve`'s byte for byte but for `svndiff1` (§4.17.4 "5. The wire"), and the answer is refused as `svnserve`
/// refused it, "No repository found in" the URL the client named (210005), after which the listener closes the
/// connection, as `svnserve` does; since A-695 the name was looked up on the shard its partition is, and none held it.
#[test]
fn a_connection_is_greeted_as_svnserve_greets_and_its_url_refused_in_svnserves_words() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  let (greeting, refusal) = svnserves_answers(port);
  assert_eq!(
    exchange(port, greeting.len(), &answer_naming(port)),
    (text(&greeting), text(&refusal)),
    "the listener greets as svnserve does, svndiff1 aside, and refuses the URL as svnserve refuses it"
  );
}

/// The owner of the tests' repositories, the principal of the human's channel that creates them.
fn owner() -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid: OWNER,
  }
}

/// A Subversion repository's name beginning `prefix` that routes to partition `partition`.
fn name_on(prefix: &str, partition: usize) -> String {
  (0u32..)
    .map(|serial| format!("{prefix}{serial}"))
    .find(|name| usize::from(crate::verbs::owner_of_name(name, usize::from(SHARDS))) == partition)
    .expect("a name routes there")
}

/// Creates the Subversion repository `name` on partition `partition`, owned by [`owner`], with the defaults `slates
/// repository create NAME --tool svn` sends (A-685).
fn create_svn(daemon: &Daemon, partition: usize, name: &str) {
  // Landed on the daemon's store, then recorded, then answered by the request's route (A-767 item 7).
  let asked = (name, VcsTool::Subversion, ObjectFormat::Sha1, "trunk");
  crate::test_store::create_on(daemon, partition, &owner(), asked);
}

/// The token the tests' owner enrolls, the password a stock client answers CRAM-MD5's challenge with.
const TOKEN: &[u8] = b"slates-svn-listener-token";

/// Enrolls [`TOKEN`] for [`owner`] on the partition its id routes to, as the CLI's issuer sends it (its id and its
/// CRAM-MD5 contexts, never the token).
fn enrolled(daemon: &Daemon) {
  let material = CredentialMaterial::HttpToken {
    id: crate::credentials::token_id(TOKEN),
    cram_md5_contexts: crate::credentials::cram_md5_contexts(TOKEN),
  };
  let id = crate::credentials::id_of(&material);
  let partition = usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS)));
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    let principal = slates_ipc::protocol::Principal::Uid {
      host: 0,
      uid: OWNER,
    };
    let proof = crate::credentials::enroll_proof(&state.issuer_secret, &principal, &material, None);
    let body = RequestBody::EnrollCredential {
      principal,
      material,
      expires_ns: None,
      proof,
    };
    crate::verbs::dispatch(state, 0, &owner(), body)
  });
  assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
}

/// What `stream` reads until the listener has sent `items` whole items, or ends, or is silent past its patience.
fn read_items(stream: &mut ClientStream, items: usize) -> String {
  let mut read = Vec::new();
  let (mut depth, mut whole) = (0usize, 0usize);
  let mut byte = [0u8; 1];
  while whole < items {
    match stream.read(&mut byte) {
      Ok(1) => {}
      _ => break,
    }
    read.push(byte[0]);
    match byte[0] {
      b'(' => depth += 1,
      b')' => {
        depth = depth.saturating_sub(1);
        whole += usize::from(depth == 0);
      }
      _ => {}
    }
  }
  // The space after the last item's parenthesis.
  if stream.read(&mut byte).is_ok_and(|taken| taken == 1) {
    read.push(byte[0]);
  }
  text(&read)
}

/// The string inside the one `( step ( N:string ) )` item `item`.
fn challenge_of(item: &str) -> &str {
  let length_end = item.find(':').expect("the challenge's length");
  let start = item
    .get(..length_end)
    .and_then(|head| head.rfind(' '))
    .expect("a space")
    + 1;
  let length: usize = item.get(start..length_end).unwrap().parse().unwrap();
  item.get(length_end + 1..length_end + 1 + length).unwrap()
}

/// A client signed in: its stream, what the listener wrote after its greeting (the authentication request, the
/// challenge, the success and `repos-info`), the challenge's item and the repository's UUID.
struct SignedIn {
  /// The stream.
  stream: ClientStream,
  /// What the listener wrote after its greeting.
  written: String,
  /// The challenge's item.
  step: String,
  /// The repository's UUID, as its realm named it.
  uuid: String,
}

/// A stock client's CRAM-MD5 sign-in with the listener at `port` for `url` (the greeting checked against `greeting`):
/// it answers as stock `svn` 1.15.0 answered `svnserve`, chooses CRAM-MD5, and answers the challenge as the token's id
/// with [`TOKEN`] as its password.
fn sign_in(port: u16, greeting: &[u8], url: &str) -> SignedIn {
  let mut stream = ClientStream::connect(("127.0.0.1", port)).expect("the listener takes it");
  stream
    .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
    .expect("a read timeout");
  let greeted = read_up_to(&mut stream, greeting.len());
  assert_eq!(text(&greeted), text(greeting), "the greeting");
  let answer = replaced(NO_ACCESS_CLIENT, &string_item(NONE_URL), &string_item(url));
  stream.write_all(&answer).expect("the answer is sent");
  let asked = read_items(&mut stream, 1);
  stream
    .write_all(b"( CRAM-MD5 ( ) ) ")
    .expect("the mechanism");
  let step = read_items(&mut stream, 1);
  let challenge = challenge_of(&step).to_owned();
  let user: String = crate::credentials::token_id(TOKEN)
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  let digest: String = slates_svn::handshake::CramKey::from_secret(TOKEN)
    .digest(challenge.as_bytes())
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  let response = format!("{user} {digest}");
  stream
    .write_all(format!("{}:{response} ", response.len()).as_bytes())
    .expect("the response");
  let established = read_items(&mut stream, 2);
  let uuid = asked
    .split_once("36:")
    .and_then(|(_, rest)| rest.get(..36))
    .unwrap_or_default()
    .to_owned();
  SignedIn {
    stream,
    written: format!("{asked}{step}{established}"),
    step,
    uuid,
  }
}

/// Writes `command` to `stream` and reads the `items` whole items the listener answers it with.
fn asked(stream: &mut ClientStream, command: &[u8], items: usize) -> String {
  stream.write_all(command).expect("the command");
  read_items(stream, items)
}

/// What stock `svnserve` 1.15.0 wrote in its recorded `cram-md5` session after its greeting, for a repository of
/// `uuid` at root URL `root` and the listener's challenge item `step`.
fn signed_in_as_svnserve(uuid: &str, step: &str, root: &str) -> String {
  format!(
    "( success ( ( CRAM-MD5 ) 36:{uuid} ) ) {step}( success ( ) ) ( success ( 36:{uuid} {} ( mergeinfo ) ) ) ",
    string_item(root)
  )
}

/// A stock client's CRAM-MD5 session with the listener at `port` for `url`, whose root URL is `root`, asking
/// `get-latest-rev` once signed in: what the listener wrote after its greeting, and what stock `svnserve` 1.15.0 wrote
/// in its own recorded `cram-md5` session (the realm and the UUID the repository's, the challenge the listener's).
fn cram_session(port: u16, greeting: &[u8], url: &str, root: &str) -> (String, String) {
  let mut signed = sign_in(port, greeting, url);
  let latest = asked(&mut signed.stream, b"( get-latest-rev ( ) ) ", 2);
  let expected = format!(
    "{}( success ( ( ) 0: ) ) ( success ( 0 ) ) ",
    signed_in_as_svnserve(&signed.uuid, &signed.step, root)
  );
  (format!("{}{latest}", signed.written), expected)
}

/// A-692's svn:// half (§4.17.4 item 10; A-695's lookup). Do: on a daemon of two shards, enroll a token for the
/// repositories' owner; create a Subversion repository whose name routes to the listener's own partition, one whose
/// name routes to the other shard's, and one there whose name holds a `/`; for each, connect as stock `svn` 1.15.0
/// does (the last naming a path beneath it), choose CRAM-MD5, answer the challenge with the token's id as the user and
/// the token as the password, then ask `get-latest-rev`. Expect: each is greeted as `svnserve` greets, `svndiff1`
/// aside, asked for CRAM-MD5 with the repository's UUID as its realm, challenged, authenticated, told the repository's
/// UUID and root URL, and answered revision 0, as stock `svnserve` answered its recorded `cram-md5` session: each found
/// on the shard that owns its name, the other's after the connection moved there, its sources lent there. Before this,
/// each was refused "No access allowed to this repository" (170001), as w-interop's stock `svn checkout` found.
#[test]
fn a_stock_client_signs_in_with_an_enrolled_token_on_either_shard_and_reads() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let cases = [
    ("svn-", LISTENER, ""),
    ("svn-", OTHER, ""),
    ("team/svn-", OTHER, "/trunk/a"),
  ];
  for (prefix, partition, beneath) in cases {
    let name = name_on(prefix, partition);
    create_svn(&daemon, partition, &name);
    let root = format!("svn://127.0.0.1:{port}/{name}");
    let (session, expected) = cram_session(port, &greeting, &format!("{root}{beneath}"), &root);
    assert_eq!(session, expected, "{root}");
  }
}

/// A-689 (§4.17.4 piece 7). Do: start a daemon that is no fleet node asked for the svn:// listener on every interface,
/// which the flag's reading refuses before any start (`slates_api::role::vcs_address`), as a configuration made some
/// other way could still ask. Expect: the daemon serves without the listener and reports no port: ra_svn is cleartext,
/// served on a loopback address alone where no fleet node's operator publishes it.
#[test]
fn a_daemon_that_is_no_fleet_node_starts_no_listener_off_loopback() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
  assert_eq!(daemon.vcs_svn_port(), None);
}

/// Format: stock `svn` 1.15.0's `mkdir` commit as it wrote it to `svnserve` (A-655's recording), from its `commit` to
/// its `close-edit`.
const MKDIR_COMMIT: &[u8] = include_bytes!("../../../svn/fixtures/commit/mkdir.1.client.bin");

/// Format: where the recorded client's commit starts, after its handshake.
const COMMIT_START: &[u8] = b"( commit ";

/// A-698's svn:// half (§4.17.4 piece 7; after A-692 continued (1)). Do: on a daemon of two shards, enroll a token for
/// the repositories' owner and create a Subversion repository on the other shard's partition; sign in over the
/// listener with the token, send stock `svn` 1.15.0's recorded `mkdir` commit of `/trunk`, then ask `get-latest-rev`.
/// Expect: the commit is answered as `svnserve` answered it (the trivial authentication, the commit's success,
/// `close-edit`'s, the trivial authentication again, then `commit-info` naming revision 1), and the youngest revision
/// is then 1: the work landed through the owner's commit step on the shard the connection moved to. Before this, the
/// listener ended the connection at the commit.
#[test]
fn a_stock_commit_over_svn_lands_through_the_owners_step() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let root = format!("svn://127.0.0.1:{port}/{name}");
  let mut signed = sign_in(port, &greeting, &root);
  let commit_at = MKDIR_COMMIT
    .windows(COMMIT_START.len())
    .position(|window| window == COMMIT_START)
    .expect("the recorded commit");
  let committed = asked(&mut signed.stream, &MKDIR_COMMIT[commit_at..], 5);
  let latest = asked(&mut signed.stream, b"( get-latest-rev ( ) ) ", 2);
  let made =
    "( success ( ( ) 0: ) ) ( success ( ) ) ( success ( ) ) ( success ( ( ) 0: ) ) ( 1 ( 27:";
  assert!(committed.starts_with(made), "{committed}");
  assert!(committed.ends_with(" ) ( ) ) "), "{committed}");
  assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 1 ) ) ");
}

/// A-693 part 2 over the listener (`serve.c` `lock_many`). Do: on a daemon of two shards, sign in to a Subversion
/// repository on the other shard's partition, commit stock `svn`'s recorded `mkdir` of `/trunk`, then ask `lock-many`
/// for `trunk`, a directory, and `get-lock` of it. Expect: the verb answered as `svnserve` answers one path refused: the
/// trivial authentication request, the path's failure in FSFS's words ("is not a file"), `done`, then success; and no
/// lock held. Before A-693 part 2 the listener answered `lock-many` "Unknown editor command" (210001), which stock `svn
/// lock` reports as E170003.
#[test]
fn a_lock_over_svn_is_judged_and_answered_as_svnserve_answers_it() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let root = format!("svn://127.0.0.1:{port}/{name}");
  let mut signed = sign_in(port, &greeting, &root);
  let commit_at = MKDIR_COMMIT
    .windows(COMMIT_START.len())
    .position(|window| window == COMMIT_START)
    .expect("the recorded commit");
  let committed = asked(&mut signed.stream, &MKDIR_COMMIT[commit_at..], 5);
  assert!(committed.ends_with(" ) ( ) ) "), "{committed}");
  let locked = asked(
    &mut signed.stream,
    b"( lock-many ( ( 4:held ) false ( ( 5:trunk ( ) ) ) ) ) ",
    2,
  );
  let done = read_items_or_word(&mut signed.stream);
  let held = asked(&mut signed.stream, b"( get-lock ( 5:trunk ) ) ", 2);
  assert!(
    locked.starts_with("( success ( ( ) 0: ) ) ( failure ( ( ") && locked.contains("is not a file"),
    "{locked}"
  );
  assert_eq!(done, "done ( success ( ) ) ");
  assert_eq!(held, "( success ( ( ) 0: ) ) ( success ( ( ) ) ) ");
}

/// What `stream` reads through `lock-many`'s end: the bare word `done`, then one item.
fn read_items_or_word(stream: &mut ClientStream) -> String {
  let mut word = Vec::new();
  let mut byte = [0u8; 1];
  while word.len() < "done ".len() {
    match stream.read(&mut byte) {
      Ok(1) => word.push(byte[0]),
      _ => break,
    }
  }
  format!("{}{}", text(&word), read_items(stream, 1))
}

/// Removes the file at `path` from a test's own scratch directory.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // test code: its own scratch directory
fn remove_from_scratch(path: &std::path::Path) {
  std::fs::remove_file(path).expect("the scratch file removed");
}

/// A hook program written as a shell script into `dir`, named for its point, made executable: its path. A hook's
/// environment is its repository's hooks-env alone (A-623), so the script names every program by its absolute path.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // test code: its own scratch directory
pub(crate) fn hook_script(dir: &std::path::Path, point: &str, body: &str) -> String {
  use std::os::unix::fs::PermissionsExt;
  let path = dir.join(point);
  std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("the hook written");
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("made executable");
  // Run once here, as a hook already in place has run before: macOS assesses an executable at its first run, 0.16 to
  // 0.29 s for a new script on the Mac Studio, and longer under parallel tests, which is no part of the hook's run.
  let _ = std::process::Command::new(&path)
    .env_clear()
    .current_dir(dir)
    .output();
  path.to_string_lossy().into_owned()
}

/// Configures Subversion repository `name`'s policy, from its first version, to run `hooks` (each a point and its
/// program), with no hooks-env.
#[cfg(unix)]
fn set_svn_hooks(
  daemon: &Daemon,
  partition: usize,
  name: &str,
  hooks: Vec<(slates_ipc::protocol::HookPointName, String)>,
) {
  let name = name.to_owned();
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::SetRepositoryPolicy {
        repository: name.clone(),
        read: 0,
        rules: Vec::new(),
        hooks: hooks
          .iter()
          .map(|(point, program)| slates_ipc::protocol::HookConfig {
            point: *point,
            name: point_name(*point).to_owned(),
            program: program.clone(),
          })
          .collect(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  });
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// The name Subversion gives a hook at `point` (its file's name under `hooks/`), which a hook of the point is named for.
#[cfg(unix)]
fn point_name(point: slates_ipc::protocol::HookPointName) -> &'static str {
  use slates_ipc::protocol::HookPointName as Point;
  match point {
    Point::SvnStartCommit => "start-commit",
    Point::SvnPreCommit => "pre-commit",
    Point::SvnPostCommit => "post-commit",
    Point::SvnPreRevpropChange => "pre-revprop-change",
    Point::SvnPostRevpropChange => "post-revprop-change",
    Point::SvnPreLock => "pre-lock",
    Point::SvnPostLock => "post-lock",
    Point::SvnPreUnlock => "pre-unlock",
    Point::SvnPostUnlock => "post-unlock",
    _ => "other",
  }
}

/// What a hook script recorded in `dir` under `file`: its lines.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // test code: its own scratch directory
fn recorded_lines(dir: &std::path::Path, file: &str) -> Vec<String> {
  std::fs::read_to_string(dir.join(file))
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

/// The root mount the hook tests publish (A-645 P3): a hook's REPOS is the repository's name beneath it.
#[cfg(unix)]
pub(crate) const TEST_ROOT: &str = "/slates-root";

/// Signs in to a fresh Subversion repository on the other shard's partition whose policy runs `hooks`, the daemon
/// having published `root` as its root mount where one is given, and sends stock
/// `svn` 1.15.0's recorded `mkdir` commit of `/trunk`: the repository's name, the commit's answer (`items` items: five
/// for a commit made, three for one refused at `open-root`) and the youngest revision then, asked on a second
/// connection, since a refused commit's client sends `abort-edit`, which the recording does not hold.
#[cfg(unix)]
fn commit_under_hooks(
  items: usize,
  root: Option<&std::path::Path>,
  hooks: impl FnOnce(&str) -> Vec<(slates_ipc::protocol::HookPointName, String)>,
) -> (String, String, String) {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  if let Some(root) = root {
    daemon
      .record_root_mount(root)
      .expect("the root mount recorded");
  }
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-hooked-", OTHER);
  create_svn(&daemon, OTHER, &name);
  set_svn_hooks(&daemon, OTHER, &name, hooks(&name));
  let root = format!("svn://127.0.0.1:{port}/{name}");
  let mut signed = sign_in(port, &greeting, &root);
  // A hook's process is started and reaped within the answer: the client waits a hang's bound for it.
  signed
    .stream
    .set_read_timeout(Some(Duration::from_nanos(HOOK_PATIENCE_NS)))
    .expect("the client's wait");
  let commit_at = MKDIR_COMMIT
    .windows(COMMIT_START.len())
    .position(|window| window == COMMIT_START)
    .expect("the recorded commit");
  let committed = asked(&mut signed.stream, &MKDIR_COMMIT[commit_at..], items);
  let mut other = sign_in(port, &greeting, &root);
  let latest = asked(&mut other.stream, b"( get-latest-rev ( ) ) ", 2);
  (name, committed, latest)
}

/// A-730 (`svn_repos__hooks_start_commit`, `check_hook_result`). Do: configure a start-commit hook that writes to standard
/// error and exits 1, and send the recorded commit. Expect: the commit refused at `open-root` in `svnserve`'s words,
/// "Commit blocked by start-commit hook (exit code 1) with output:" and the hook's standard error (E165001), and the
/// youngest revision still 0. Before A-730 the listener refused any commit to a repository with a hook configured, in
/// its own words ("does not run this repository's hooks yet"), whatever the hook would have said.
#[cfg(unix)]
#[test]
fn a_start_commit_hook_that_refuses_refuses_the_commit_in_svnserves_words() {
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let refusing = hook_script(&dir.path, "start-commit", "echo 'not today' >&2\nexit 1");
  let (_, committed, latest) = commit_under_hooks(3, Some(std::path::Path::new(TEST_ROOT)), |_| {
    vec![(
      slates_ipc::protocol::HookPointName::SvnStartCommit,
      refusing,
    )]
  });
  let words = "Commit blocked by start-commit hook (exit code 1) with output:\nnot today\n";
  assert!(
    committed.contains("165001") && committed.contains(&format!("{}:{words}", words.len())),
    "{committed}"
  );
  assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 0 ) ) ");
}

/// A-645 P3 (main's ruling 1) and (a). Do: configure a start-commit hook that records that it ran and accepts, give the
/// daemon no store directory (no standing grant to show a hook its repository under), and send the recorded commit.
/// Expect: the commit refused at `open-root`, typed, in words naming why; the hook never run; the youngest revision
/// still 0. Before A-645 P3 the hook ran with REPOS `/<name>`, a path that holds nothing.
#[cfg(unix)]
#[test]
fn a_hook_with_no_standing_grant_to_show_its_repository_is_refused_typed() {
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let at = dir.path.display().to_string();
  let accepting = hook_script(&dir.path, "start-commit", &format!("echo ran > {at}/ran"));
  // The warm-up run of `hook_script` wrote the mark; only a run of the commit's may write it again.
  remove_from_scratch(&dir.path.join("ran"));
  let (_, committed, latest) = commit_under_hooks(3, None, |_| {
    vec![(
      slates_ipc::protocol::HookPointName::SvnStartCommit,
      accepting,
    )]
  });
  assert!(
    committed.contains(&super::UNSUPPORTED_FEATURE.to_string())
      && committed.contains(crate::vcs_store::svn_presenter::UNGRANTED_WORDS),
    "{committed}"
  );
  assert!(!dir.path.join("ran").exists(), "the hook ran");
  assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 0 ) ) ");
}

/// A-730 (`hooks.c` and `commit.c`, as A-623 recorded stock `svnserve` 1.15.0's runs). Do: configure a start-commit hook
/// and a pre-commit hook that each record their arguments (and pre-commit its standard input) and accept, and a
/// post-commit hook that writes to standard error and exits 1; send the recorded commit. Expect: start-commit given the
/// repository, the user, `mergeinfo` (the client announced it) and the transaction; pre-commit the repository and the
/// same transaction, its standard input empty (no lock tokens); the commit made as revision 1, its `commit-info` carrying
/// post-commit's failure in `svnserve`'s words as `post-commit-err`.
#[cfg(unix)]
#[test]
fn a_commit_over_svn_runs_its_repositorys_commit_hooks_as_svnserve_runs_them() {
  use slates_ipc::protocol::HookPointName;
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let at = dir.path.display().to_string();
  let start = hook_script(
    &dir.path,
    "start-commit",
    &format!("for arg in \"$@\"; do echo \"$arg\"; done > {at}/start.args"),
  );
  let pre = hook_script(
    &dir.path,
    "pre-commit",
    &format!(
      "for arg in \"$@\"; do echo \"$arg\"; done > {at}/pre.args\n/bin/cat > {at}/pre.stdin"
    ),
  );
  let post = hook_script(&dir.path, "post-commit", "echo 'post said no' >&2\nexit 1");
  let (name, committed, latest) =
    commit_under_hooks(5, Some(std::path::Path::new(TEST_ROOT)), |_| {
      vec![
        (HookPointName::SvnStartCommit, start),
        (HookPointName::SvnPreCommit, pre),
        (HookPointName::SvnPostCommit, post),
      ]
    });
  let started = recorded_lines(&dir.path, "start.args");
  let precommitted = recorded_lines(&dir.path, "pre.args");
  let repos = format!("{TEST_ROOT}/{name}");
  assert_eq!(
    (
      started.first(),
      started.get(2).map(String::as_str),
      started.len(),
      precommitted.first(),
      precommitted.get(1),
      precommitted.len(),
      recorded_lines(&dir.path, "pre.stdin").len(),
    ),
    (
      Some(&repos),
      Some("mergeinfo"),
      4,
      Some(&repos),
      started.get(3),
      2,
      0
    ),
    "start-commit {started:?}, pre-commit {precommitted:?}"
  );
  assert!(committed.contains("post said no"), "{committed}");
  assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 1 ) ) ");
}

/// Stock `svn` 1.15.0's recorded commit of additions and deletions, whose `new.txt` the lock tests' file commit takes its
/// text delta and checksum from.
#[cfg(unix)]
const ADD_DELETE_COMMIT: &[u8] =
  include_bytes!("../../../svn/fixtures/commit/add-delete.1.client.bin");

/// A commit adding `new.txt` at the session's root ("a new file"), its text delta and checksum as stock `svn` sent them
/// for that file in [`ADD_DELETE_COMMIT`].
#[cfg(unix)]
fn new_file_commit() -> Vec<u8> {
  let start = b"( apply-textdelta ( 2:c1 ( ) ) ) ";
  let end = b"( close-file ( 2:c1 ( 32:aff8766b86bae76c1fc4a203ab1b1ec6 ) ) ) ";
  let from = ADD_DELETE_COMMIT
    .windows(start.len())
    .position(|window| window == start)
    .expect("the recorded file's delta");
  let to = ADD_DELETE_COMMIT
    .windows(end.len())
    .position(|window| window == end)
    .expect("the recorded file's close")
    + end.len();
  let mut commit =
    b"( commit ( 4:file ( ) false ( ( 7:svn:log 4:file ) ) ) ) ( open-root ( ( ) 2:d0 ) ) \
( add-file ( 7:new.txt 2:d0 2:c1 ( ) ) ) ( close-dir ( 2:d0 ) ) "
      .to_vec();
  commit.extend_from_slice(&ADD_DELETE_COMMIT[from..to]);
  commit.extend_from_slice(b"( close-edit ( ) ) ");
  commit
}

/// A commit appending "more\n" to `new.txt` at revision 1, as stock `svn` edits a file: `open-file` at its base revision,
/// then a text delta against its base (svndiff0: the base's 11 bytes copied, then 5 new), no checksum.
#[cfg(unix)]
fn file_edit_commit() -> Vec<u8> {
  // One window: source offset 0, source length 11, target length 16, 3 bytes of instructions, 5 of new data; the
  // instructions copy 11 bytes from the source at 0, then take 5 new.
  let window: &[u8] = b"SVN\x00\x00\x0b\x10\x03\x05\x0b\x00\x85more\n";
  let mut commit =
    b"( commit ( 4:edit ( ) false ( ( 7:svn:log 4:edit ) ) ) ) ( open-root ( ( 1 ) 2:d0 ) ) \
( open-file ( 7:new.txt 2:d0 2:c1 ( 1 ) ) ) ( apply-textdelta ( 2:c1 ( ) ) ) "
      .to_vec();
  commit.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", window.len()).as_bytes());
  commit.extend_from_slice(window);
  commit.extend_from_slice(
    b" ) ) ( textdelta-end ( 2:c1 ) ) ( close-file ( 2:c1 ( ) ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
  );
  commit
}

/// The Linux svn matrix's red (main's run 3, 45445378898: commit-edit, propset, switch and merge refused E160004
/// "Corrupt"). Do: commit [`new_file_commit`] over svn://, whose text the content store lets go once its changeset is
/// durable (A-760 (b) 4d, main's ruling (B)), then [`file_edit_commit`], a delta against that text, and ask
/// `get-latest-rev`. Expect: the edit committed as revision 2, its base brought back once (counted). Before, the drive
/// read the delta's base from the green, whose let-go text answered no bytes, and refused the commit `Corrupt`.
#[cfg(unix)]
#[test]
fn an_edit_whose_base_text_was_let_go_is_committed_over_svn() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-edit-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let mut signed = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  signed
    .stream
    .set_read_timeout(Some(Duration::from_nanos(HOOK_PATIENCE_NS)))
    .expect("the client's wait");
  let added = asked(&mut signed.stream, &new_file_commit(), 5);
  assert!(added.ends_with(" ) ( ) ) "), "{added}");
  let edited = asked(&mut signed.stream, &file_edit_commit(), 5);
  assert!(!edited.contains("failure"), "{edited}");
  let latest = asked(&mut signed.stream, b"( get-latest-rev ( ) ) ", 2);
  assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 2 ) ) ");
  // Non-vacuity: the edit's base was let go and brought back, not found resident.
  let brought: u64 = [LISTENER, OTHER]
    .into_iter()
    .map(|partition| {
      crate::daemon::observe_at(&daemon, partition, |state| {
        state
          .refusals
          .get(crate::vcs_store::svn_view::BASES_BROUGHT)
          .copied()
          .unwrap_or(0)
      })
    })
    .sum();
  assert_eq!(brought, 1, "the edit's base brought back");
}

/// Signs in to a fresh Subversion repository on the other shard's partition whose policy runs `hooks`, commits
/// [`new_file_commit`], then asks `verb` (a lock verb's item): what it answered through its `done` and one item more.
#[cfg(unix)]
fn lock_under_hooks(
  hooks: Vec<(slates_ipc::protocol::HookPointName, String)>,
  verbs: &[&[u8]],
) -> Vec<String> {
  let verbs: Vec<(&[u8], bool)> = verbs.iter().map(|verb| (*verb, true)).collect();
  under_policy(Some(hooks), &verbs)
}

/// Signs in to a fresh repository whose policy is set to run `hooks`, or never set for none (as `slates repository
/// create` leaves it), commits a file, and sends each of `verbs`: its first two items, and for a lock verb the rest of
/// its answer.
#[cfg(unix)]
fn under_policy(
  hooks: Option<Vec<(slates_ipc::protocol::HookPointName, String)>>,
  verbs: &[(&[u8], bool)],
) -> Vec<String> {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  daemon
    .record_root_mount(std::path::Path::new(TEST_ROOT))
    .expect("the root mount recorded");
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-locked-", OTHER);
  create_svn(&daemon, OTHER, &name);
  if let Some(hooks) = hooks {
    set_svn_hooks(&daemon, OTHER, &name, hooks);
  }
  let root = format!("svn://127.0.0.1:{port}/{name}");
  let mut signed = sign_in(port, &greeting, &root);
  signed
    .stream
    .set_read_timeout(Some(Duration::from_nanos(HOOK_PATIENCE_NS)))
    .expect("the client's wait");
  let committed = asked(&mut signed.stream, &new_file_commit(), 5);
  assert!(committed.ends_with(" ) ( ) ) "), "{committed}");
  verbs
    .iter()
    .map(|(verb, lock)| {
      let answered = asked(&mut signed.stream, verb, 2);
      if *lock {
        format!("{answered}{}", read_items_or_word(&mut signed.stream))
      } else {
        answered
      }
    })
    .collect()
}

/// A-730 (`hooks.c` `svn_repos__hooks_pre_lock`, `check_hook_result`; `fs-wrap.c` `svn_repos_fs_lock_many`). Do: commit
/// a file, configure a pre-lock hook that writes to standard error and exits 1, ask `lock-many` for the file, then
/// `get-lock` of it. Expect: the path refused in `svnserve`'s words, "Lock blocked by pre-lock hook (exit code 1) with
/// output:" and the hook's standard error (E165001), then `done` and success; and no lock held.
#[cfg(unix)]
#[test]
fn a_pre_lock_hook_that_refuses_refuses_its_path_in_svnserves_words() {
  use slates_ipc::protocol::HookPointName;
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let refusing = hook_script(&dir.path, "pre-lock", "echo 'no locks here' >&2\nexit 1");
  let answers = lock_under_hooks(
    vec![(HookPointName::SvnPreLock, refusing)],
    &[b"( lock-many ( ( 4:held ) false ( ( 7:new.txt ( ) ) ) ) ) "],
  );
  let words = "Lock blocked by pre-lock hook (exit code 1) with output:\nno locks here\n";
  let locked = answers.first().expect("the lock's answer");
  assert!(
    locked.contains("165001") && locked.contains(&format!("{}:{words}", words.len())),
    "{locked}"
  );
  assert!(locked.ends_with("done ( success ( ) ) "), "{locked}");
}

/// A-730 (`hooks.c`, as A-623 recorded stock `svnserve` 1.15.0's runs). Do: commit a file; configure a pre-lock hook that
/// records its arguments and writes a token to standard output, and a post-lock hook that records its arguments and
/// standard input, writes to standard error and exits 1; ask `lock-many` for the file. Expect: pre-lock given the
/// repository, the path, the user, the comment and `0` (not stolen); the file locked with the hook's token; then, after
/// `done`, post-lock's failure (E165008 "Locking succeeded, but post-lock hook failed" over E165001), post-lock given the
/// repository and the user, the locked path on its standard input.
#[cfg(unix)]
#[test]
fn a_lock_runs_pre_lock_for_its_token_and_post_lock_after_it_as_svnserve_does() {
  use slates_ipc::protocol::HookPointName;
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let at = dir.path.display().to_string();
  let pre = hook_script(
    &dir.path,
    "pre-lock",
    &format!(
      "for arg in \"$@\"; do echo \"$arg\"; done > {at}/pre.args\nprintf 'opaquelocktoken:from-the-hook'"
    ),
  );
  let post = hook_script(
    &dir.path,
    "post-lock",
    &format!(
      "for arg in \"$@\"; do echo \"$arg\"; done > {at}/post.args\n/bin/cat > {at}/post.stdin\n\
       echo 'post said no' >&2\nexit 1"
    ),
  );
  let answers = lock_under_hooks(
    vec![
      (HookPointName::SvnPreLock, pre),
      (HookPointName::SvnPostLock, post),
    ],
    &[b"( lock-many ( ( 4:held ) false ( ( 7:new.txt ( ) ) ) ) ) "],
  );
  let locked = answers.first().expect("the lock's answer");
  let pre_args = recorded_lines(&dir.path, "pre.args");
  let post_args = recorded_lines(&dir.path, "post.args");
  assert_eq!(
    (
      pre_args.get(1).map(String::as_str),
      pre_args.get(3).map(String::as_str),
      pre_args.get(4).map(String::as_str),
      pre_args.len(),
      post_args.len(),
      post_args.first() == pre_args.first(),
      post_args.get(1) == pre_args.get(2),
      recorded_lines(&dir.path, "post.stdin"),
    ),
    (
      Some("/new.txt"),
      Some("held"),
      Some("0"),
      5,
      2,
      true,
      true,
      vec!["/new.txt".to_owned()]
    ),
    "pre-lock {pre_args:?}, post-lock {post_args:?}"
  );
  assert!(locked.contains("opaquelocktoken:from-the-hook"), "{locked}");
  assert!(
    locked.contains("done ( failure ( ( 165008 ") && locked.contains("post said no"),
    "{locked}"
  );
}

/// §4.17.4 (a Subversion repository is one green; a branch is a directory in it, made by a copy): the lineage's branch
/// verbs are refused by kind on a Subversion repository, so none makes a green no svn client reaches or unbinds the one
/// it serves. Do: create a Subversion repository, then ask `CreateBranch` of a branch from its root, `BindBranch` of a
/// name, and `RetireBranch` of its root; then sign in over svn:// as a stock client does and ask `get-latest-rev`.
/// Expect: each verb refused `Unsupported` naming Subversion's directories; the repository still served, revision 0
/// its youngest. Before, `CreateBranch` made a second green, which no Subversion path serves.
#[test]
fn a_subversion_repositorys_branch_verbs_are_refused_by_kind() {
  use slates_ipc::protocol::Refusal;
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-branched-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let (root, green) = crate::daemon::observe_at(&daemon, OTHER, {
    let name = name.clone();
    move |state| {
      let repositories = state.db.partition().repositories();
      let record = repositories.repository_named(&name)?;
      let (root, green) = repositories.branches(record.id, "").next()?;
      Some((root.to_owned(), green))
    }
  })
  .expect("the repository's root is bound");
  let verbs = [
    RequestBody::CreateBranch {
      repository: name.clone(),
      name: "feature".to_owned(),
      from: root.clone(),
      version: None,
    },
    RequestBody::BindBranch {
      repository: name.clone(),
      name: "feature".to_owned(),
      green: crate::verbs::to_wire_volume(green),
    },
    RequestBody::RetireBranch {
      repository: name.clone(),
      name: root,
    },
  ];
  for verb in verbs {
    let asked = format!("{verb:?}");
    let reply = crate::daemon::observe_at(&daemon, OTHER, move |state| {
      crate::verbs::dispatch(state, 1, &owner(), verb.clone())
    });
    assert!(
      matches!(
        &reply,
        ReplyBody::Refused {
          refusal: Refusal::Unsupported { feature },
        } if feature.contains("Subversion")
      ),
      "{asked}: {reply:?}"
    );
  }
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let mut signed = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  let latest = asked(&mut signed.stream, b"( get-latest-rev ( ) ) ", 2);
  assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 0 ) ) ");
}

/// The svn:// listener's turns yield (w-interop's git/git `svnrdump dump`, 2026-11-20: one `replay-range` held shard 0
/// 3596 ms without a step). Do: sign in, then send 64 `get-latest-rev` commands in one write, so every turn after the
/// first finds its command already read, and read their 128 answers as fast as they come. Expect: every answer, and no
/// turn begun in the same shard poll as the turn before it (`TURNS_UNYIELDED` 0 on every shard). Red before the yield
/// (a469a6b85's parent): 63 or so, one for each pipelined command after the first.
#[test]
fn pipelined_commands_are_answered_one_turn_a_shard_poll() {
  const COMMANDS: usize = 64;
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-pipelined-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let mut signed = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  let answers = asked(
    &mut signed.stream,
    &b"( get-latest-rev ( ) ) ".repeat(COMMANDS),
    2 * COMMANDS,
  );
  assert_eq!(
    answers,
    "( success ( ( ) 0: ) ) ( success ( 0 ) ) ".repeat(COMMANDS)
  );
  let unyielded: Vec<u64> = [LISTENER, OTHER]
    .into_iter()
    .map(|partition| {
      crate::daemon::observe_at(&daemon, partition, |state| {
        state
          .refusals
          .get(super::TURNS_UNYIELDED)
          .copied()
          .unwrap_or(0)
      })
    })
    .collect();
  assert_eq!(unyielded, vec![0, 0]);
}

/// Goal 93's attribution of a slower svnsync: a conversation's time is counted by phase. Do: sign in, then send 64
/// `get-latest-rev` commands in one write and read their 128 answers. Expect: at least one answer a command
/// (`vcs_svn.answers`), nanoseconds spent answering (`vcs_svn.answer_ns`) and waiting for the client's bytes
/// (`vcs_svn.read_wait_ns`), the shards' counts together, wherever the conversation ran.
#[test]
fn a_conversations_answers_and_its_waits_for_the_client_are_counted() {
  const COMMANDS: usize = 64;
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-phases-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let mut signed = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  let answers = asked(
    &mut signed.stream,
    &b"( get-latest-rev ( ) ) ".repeat(COMMANDS),
    2 * COMMANDS,
  );
  assert_eq!(
    answers,
    "( success ( ( ) 0: ) ) ( success ( 0 ) ) ".repeat(COMMANDS)
  );
  let counted = |kind: &'static str| -> u64 {
    [LISTENER, OTHER]
      .into_iter()
      .map(|partition| {
        crate::daemon::observe_at(&daemon, partition, |state| {
          state.refusals.get(kind).copied().unwrap_or(0)
        })
      })
      .sum()
  };
  let answered = counted(super::ANSWERS);
  assert!(
    answered >= u64::try_from(COMMANDS).unwrap(),
    "{answered} answers counted for {COMMANDS} commands"
  );
  assert!(counted(super::ANSWER_NS) > 0, "no time counted answering");
  assert!(
    counted(super::READ_WAIT_NS) > 0,
    "no time counted waiting for the client"
  );
}

/// A-702 part 2 (`fs-wrap.c` `svn_repos_fs_change_rev_prop4`; `hooks.c` `svn_repos__hooks_pre_revprop_change`,
/// `_post_revprop_change`). Do: commit a file with log `file`; configure a pre-revprop-change hook that records its
/// arguments and standard input and allows, and a post-revprop-change hook that records its standard input; change
/// revision 1's `svn:log` to `new`, then ask `rev-proplist` of revision 1. Expect: the change's success; pre-revprop-change
/// given the repository, `1`, the user, `svn:log` and `M`, the new value on its standard input; post-revprop-change the
/// old value `file` on its; and the revision's `svn:log` now `new`. Before A-702 part 2 every change was refused 165006.
#[cfg(unix)]
#[test]
fn a_revision_property_change_runs_its_hooks_and_lands_as_svnserve_does() {
  use slates_ipc::protocol::HookPointName;
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let at = dir.path.display().to_string();
  let pre = hook_script(
    &dir.path,
    "pre-revprop-change",
    &format!(
      "for arg in \"$@\"; do echo \"$arg\"; done > {at}/pre.args\n/bin/cat > {at}/pre.stdin"
    ),
  );
  let post = hook_script(
    &dir.path,
    "post-revprop-change",
    &format!("/bin/cat > {at}/post.stdin"),
  );
  let answers = under_policy(
    Some(vec![
      (HookPointName::SvnPreRevpropChange, pre),
      (HookPointName::SvnPostRevpropChange, post),
    ]),
    &[
      (b"( change-rev-prop ( 1 7:svn:log 3:new ) ) ", false),
      (b"( rev-proplist ( 1 ) ) ", false),
    ],
  );
  let pre_args = recorded_lines(&dir.path, "pre.args");
  assert_eq!(
    (
      answers.first().map(String::as_str) == Some("( success ( ( ) 0: ) ) ( success ( ) ) "),
      pre_args.get(1).map(String::as_str),
      pre_args.get(3).map(String::as_str),
      pre_args.get(4).map(String::as_str),
      recorded_lines(&dir.path, "pre.stdin"),
      recorded_lines(&dir.path, "post.stdin"),
    ),
    (
      true,
      Some("1"),
      Some("svn:log"),
      Some("M"),
      vec!["new".to_owned()],
      vec!["file".to_owned()],
    ),
    "pre-revprop-change {pre_args:?}"
  );
  let listed = answers.get(1).expect("the list's answer");
  assert!(listed.contains("7:svn:log 3:new"), "{listed}");
}

/// A-702 part 2 (`hooks.c` `svn_repos__hooks_pre_revprop_change`). Do: commit a file with no hook configured, change
/// revision 1's `svn:log` with `change-rev-prop`, then with `change-rev-prop2` as stock svn 1.15.0 sends it, then list
/// the revision's properties; with the repository's policy set with no hook, and never set. Expect: each change answered
/// one trivial authentication request, then 165006 "Repository has not been enabled to accept revision propchanges", as
/// `svnserve` answers a repository with no pre-revprop-change hook; and `svn:log` still `file`. Red before the listener
/// cleared a turn's written output: the request written twice, which stock svn read as the change's success.
#[cfg(unix)]
#[test]
fn a_revision_property_change_without_a_hook_is_refused_as_svnserve_refuses_it() {
  // Stock svn 1.15.0 sends `change-rev-prop2` with `dont-care` to a server announcing `atomic-revprops` (w-interop's run,
  // 2026-11-20: `svn propset --revprop` was answered "property set"), older clients `change-rev-prop`.
  let verbs: [(&[u8], bool); 3] = [
    (b"( change-rev-prop ( 1 7:svn:log 3:new ) ) ", false),
    (
      b"( change-rev-prop2 ( 1 7:svn:log ( 7:changed ) ( true ) ) ) ",
      false,
    ),
    (b"( rev-proplist ( 1 ) ) ", false),
  ];
  for hooks in [Some(Vec::new()), None] {
    let answered = under_policy(hooks.clone(), &verbs).concat();
    // One trivial authentication request a change: stock svn reads a second as the change's answer, a success
    // (w-interop's run: "property 'svn:log' set on repository revision 1", exit 0).
    let doubled = "( success ( ( ) 0: ) ) ( success ( ( ) 0: ) ) ";
    assert_eq!(
      (
        answered.matches("( failure ( ( 165006 ").count(),
        answered.contains(doubled),
        answered.contains("7:svn:log 4:file"),
      ),
      (2, false, true),
      "policy set: {}; {answered}",
      hooks.is_some()
    );
  }
}

/// A-730 (`hooks.c` `svn_repos__hooks_pre_unlock`, `_post_unlock`). Do: commit a file; configure a pre-lock hook that
/// gives the lock's token, and pre-unlock and post-unlock hooks that record their arguments and standard input and
/// accept; lock the file, then unlock it with the token. Expect: the unlock answered as `svnserve` answers one path
/// unlocked (the path, `done`, success); pre-unlock given the repository, the path, the user, the token and `0` (not
/// broken); post-unlock the repository and the user, the unlocked path on its standard input.
#[cfg(unix)]
#[test]
fn an_unlock_runs_pre_unlock_and_post_unlock_as_svnserve_does() {
  use slates_ipc::protocol::HookPointName;
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let at = dir.path.display().to_string();
  let token = hook_script(&dir.path, "pre-lock", "printf 'opaquelocktoken:to-unlock'");
  let pre = hook_script(
    &dir.path,
    "pre-unlock",
    &format!("for arg in \"$@\"; do echo \"$arg\"; done > {at}/pre.args"),
  );
  let post = hook_script(
    &dir.path,
    "post-unlock",
    &format!(
      "for arg in \"$@\"; do echo \"$arg\"; done > {at}/post.args\n/bin/cat > {at}/post.stdin"
    ),
  );
  let answers = lock_under_hooks(
    vec![
      (HookPointName::SvnPreLock, token),
      (HookPointName::SvnPreUnlock, pre),
      (HookPointName::SvnPostUnlock, post),
    ],
    &[
      b"( lock-many ( ( 4:held ) false ( ( 7:new.txt ( ) ) ) ) ) ",
      b"( unlock-many ( false ( ( 7:new.txt ( 25:opaquelocktoken:to-unlock ) ) ) ) ) ",
    ],
  );
  let unlocked = answers.get(1).expect("the unlock's answer");
  // The whole answer first: post-unlock runs before `done`, so a part-way answer (a read that timed out) is the cause
  // of whatever the hooks' files lack, and is told as such.
  assert!(
    unlocked.contains("( success ( 7:new.txt ) )") && unlocked.ends_with("done ( success ( ) ) "),
    "the unlock's answer, whole: {unlocked}"
  );
  let pre_args = recorded_lines(&dir.path, "pre.args");
  assert_eq!(
    (
      pre_args.get(1).map(String::as_str),
      pre_args.get(3).map(String::as_str),
      pre_args.get(4).map(String::as_str),
      pre_args.len(),
      recorded_lines(&dir.path, "post.args").len(),
      recorded_lines(&dir.path, "post.stdin"),
    ),
    (
      Some("/new.txt"),
      Some("opaquelocktoken:to-unlock"),
      Some("0"),
      5,
      2,
      vec!["/new.txt".to_owned()]
    ),
    "pre-unlock {pre_args:?}"
  );
  assert!(
    unlocked.contains("( success ( 7:new.txt ) )") && unlocked.ends_with("done ( success ( ) ) "),
    "{unlocked}"
  );
}

/// Shape: the bytes of the text the stored-text replay commits: several of the node's store's pieces
/// (`slates_store::store::PIECE_BYTES`, 64 KiB) and of svndiff's windows (100 KiB) long, so a reader that fetches a piece
/// again for each of its turns shows against one that reads each piece whole.
const STORED_TEXT_BYTES: usize = 300 << 10;
/// Shape: how long the stored-text replay waits for its two revisions' import: far past a debug build's import of them
/// on a loaded Mac, as the import tests' own wait is.
const IMPORT_PATIENCE: Duration = Duration::from_secs(60);
/// Shape: the bytes the tests' client reads at a time: a socket buffer's worth.
const ANSWER_READ_BYTES: usize = 1 << 16;

/// A format-2 dump of two revisions after revision 0: the first adds `/a.bin` holding `first`, the second changes it to
/// `second`, so the first's text is no longer the head's once both stand.
fn two_versions(first: &[u8], second: &[u8]) -> Vec<u8> {
  let props = |entries: &[(&str, &str)]| {
    let mut section = String::new();
    for (name, value) in entries {
      section.push_str(&format!(
        "K {}\n{name}\nV {}\n{value}\n",
        name.len(),
        value.len()
      ));
    }
    section.push_str("PROPS-END\n");
    section
  };
  let mut dump =
    b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000876\n\n".to_vec();
  let zero = props(&[("svn:date", "2026-11-23T00:00:00.000000Z")]);
  dump.extend_from_slice(
    format!(
      "Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
      zero.len()
    )
    .as_bytes(),
  );
  for (number, text) in [(1, first), (2, second)] {
    let date = format!("2026-11-23T00:00:0{number}.000000Z");
    let log = format!("r{number}");
    let section = props(&[
      ("svn:author", "alice"),
      ("svn:date", &date),
      ("svn:log", &log),
    ]);
    dump.extend_from_slice(
      format!(
        "Revision-number: {number}\nProp-content-length: {0}\nContent-length: {0}\n\n{section}\n",
        section.len()
      )
      .as_bytes(),
    );
    let node = if number == 1 {
      let empty = "PROPS-END\n";
      format!(
        "Node-path: a.bin\nNode-kind: file\nNode-action: add\nProp-content-length: {}\nText-content-length: {}\n\
         Content-length: {}\n\n{empty}",
        empty.len(),
        text.len(),
        empty.len() + text.len()
      )
    } else {
      format!(
        "Node-path: a.bin\nNode-kind: file\nNode-action: change\nText-content-length: {0}\nContent-length: {0}\n\n",
        text.len()
      )
    };
    dump.extend_from_slice(node.as_bytes());
    dump.extend_from_slice(text);
    dump.extend_from_slice(b"\n\n");
  }
  dump
}

/// Reads `stream` until `needle` has come `times` times and what was read ends with `end`: every byte read, and whether
/// both came before the stream ended or a read waited past its patience.
fn read_answer(
  stream: &mut ClientStream,
  (needle, times): (&[u8], usize),
  end: &[u8],
) -> (Vec<u8>, bool) {
  let mut read = Vec::new();
  let mut chunk = vec![0u8; ANSWER_READ_BYTES];
  loop {
    let taken = match stream.read(&mut chunk) {
      Ok(0) | Err(_) => return (read, false),
      Ok(taken) => taken,
    };
    read.extend_from_slice(&chunk[..taken]);
    let seen = read
      .windows(needle.len())
      .filter(|window| *window == needle)
      .count();
    if seen >= times && read.ends_with(end) {
      return (read, true);
    }
  }
}

/// Goal 93's svnsync over svn:// (255.2 ms a revision on main 1d06ab306 against 135 ms on 2026-11-21): a replay reads a
/// stored text through the node's store a piece at a time, each piece fetched once. Do: import a dump whose revision 1
/// adds `/a.bin`, [`STORED_TEXT_BYTES`] of noise, and whose revision 2 changes it, so revision 1's text is no longer the
/// head's and no RAM keeps it once its revision stands (`svn_commit::landing`, "A commit's texts"); then, over svn://
/// signed in as a stock client signs in, ask `replay-range ( 1 1 0 true )` as `svnsync synchronize` asks a revision.
/// Expect: the replay whole, carrying the text's first KiB (noise, which svndiff0 sends as it is); the text read through
/// the node's store (`vcs_store.svn_texts.piece_fetched` at least once) at most once a piece
/// (`STORED_TEXT_BYTES.div_ceil(PIECE_BYTES)`, 5); and every fetched piece let go after.
#[test]
fn a_replay_fetches_each_piece_of_a_stored_text_once() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-pieces-", LISTENER);
  let first = crate::test_store::noise(STORED_TEXT_BYTES);
  let dump = two_versions(&first, &crate::test_store::noise(STORED_TEXT_BYTES + 1));
  let made = name.clone();
  let loaded = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      // A Linux runner's texts bound (its 4 KiB page): revision 1's batch lands before revision 2 stages, and revision 2's
      // text holds revision 1's first windows, as TSan diag 45557094379 met it (`Unstored` at revision 2, one landed).
      crate::repository::svn_commit::staging::TEXTS_BOUND.with(|bound| bound.set(Some(512 << 10)));
      let (id, _) = subversion(&made).await;
      imported(id, dump).await.0.map(|loaded| loaded.youngest)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(loaded, Ok(2));
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let mut signed = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  signed
    .stream
    .write_all(b"( replay-range ( 1 1 0 true ) ) ")
    .expect("the replay's ask");
  let (answer, whole) = read_answer(
    &mut signed.stream,
    (b"( finish-replay ( ) ) ", 1),
    b"( success ( ) ) ",
  );
  let (fetched, held) = [LISTENER, OTHER]
    .into_iter()
    .map(|partition| {
      crate::daemon::observe_at(&daemon, partition, |state| {
        (
          state
            .refusals
            .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
            .copied()
            .unwrap_or(0),
          state.vcs_stores.svn_pieces_held(),
        )
      })
    })
    .fold((0, 0), |(fetched, held), (more, kept)| {
      (fetched + more, held + kept)
    });
  let pieces = u64::try_from(STORED_TEXT_BYTES.div_ceil(slates_store::store::PIECE_BYTES)).unwrap();
  assert!(
    whole,
    "{}",
    text(
      answer
        .get(answer.len().saturating_sub(600)..)
        .unwrap_or_default()
    )
  );
  assert!(
    answer.windows(1024).any(|window| window == &first[..1024]),
    "the text's bytes are not in the replay"
  );
  assert!(fetched >= 1, "no piece read through the store");
  assert!(
    fetched <= pieces,
    "{fetched} pieces fetched through the store for a text of {pieces}"
  );
  assert_eq!(held, 0, "a fetched piece was kept");
}

/// Builds a two-revision SVN v2 dump: r1 creates `/trunk` with `count` distinct files of
/// `file_bytes` deterministic noise bytes each; r2 adds one single file `/trunk/clamber-svn.txt`.
fn many_files_dump(count: usize, file_bytes: usize, added_payload: &[u8]) -> Vec<u8> {
  let props = |entries: &[(&str, &str)]| {
    let mut section = String::new();
    for (name, value) in entries {
      section.push_str(&format!(
        "K {}\n{name}\nV {}\n{value}\n",
        name.len(),
        value.len()
      ));
    }
    section.push_str("PROPS-END\n");
    section
  };
  let mut dump =
    b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-000000000877\n\n".to_vec();
  let zero = props(&[("svn:date", "2026-12-08T00:00:00.000000Z")]);
  dump.extend_from_slice(
    format!(
      "Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{zero}\n",
      zero.len()
    )
    .as_bytes(),
  );
  let r1 = props(&[
    ("svn:author", "alice"),
    ("svn:date", "2026-12-08T00:00:01.000000Z"),
    ("svn:log", "r1"),
  ]);
  dump.extend_from_slice(
    format!(
      "Revision-number: 1\nProp-content-length: {0}\nContent-length: {0}\n\n{r1}\n",
      r1.len()
    )
    .as_bytes(),
  );
  let empty = "PROPS-END\n";
  dump.extend_from_slice(
    format!(
      "Node-path: trunk\nNode-kind: dir\nNode-action: add\nProp-content-length: {0}\nContent-length: {0}\n\n{empty}\n\n",
      empty.len()
    )
    .as_bytes(),
  );
  for idx in 0..count {
    let mut body = vec![0u8; file_bytes];
    let tag = format!("W12E-FILE-{idx:04}:");
    let prefix_len = tag.len().min(body.len());
    body[..prefix_len].copy_from_slice(&tag.as_bytes()[..prefix_len]);
    for (pos, byte) in body.iter_mut().enumerate().skip(prefix_len) {
      *byte = u8::try_from((idx.wrapping_mul(31).wrapping_add(pos)) % 251).unwrap_or(0);
    }
    let header = format!(
      "Node-path: trunk/f{idx:04}.txt\nNode-kind: file\nNode-action: add\nProp-content-length: {}\nText-content-length: {}\nContent-length: {}\n\n{empty}",
      empty.len(),
      body.len(),
      empty.len() + body.len()
    );
    dump.extend_from_slice(header.as_bytes());
    dump.extend_from_slice(&body);
    dump.extend_from_slice(b"\n\n");
  }
  let r2 = props(&[
    ("svn:author", "alice"),
    ("svn:date", "2026-12-08T00:00:02.000000Z"),
    ("svn:log", "r2"),
  ]);
  dump.extend_from_slice(
    format!(
      "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n{r2}\n",
      r2.len()
    )
    .as_bytes(),
  );
  let added = format!(
    "Node-path: trunk/clamber-svn.txt\nNode-kind: file\nNode-action: add\nProp-content-length: {}\nText-content-length: {}\nContent-length: {}\n\n{empty}",
    empty.len(),
    added_payload.len(),
    empty.len() + added_payload.len()
  );
  dump.extend_from_slice(added.as_bytes());
  dump.extend_from_slice(added_payload);
  dump.extend_from_slice(b"\n\n");
  dump
}

/// Reads `(pinned_count, cached_bytes, inflight_bytes, retained_bytes)` across both test shards.
fn svn_piece_memory_totals(daemon: &crate::daemon::Daemon) -> (usize, u64, u64, u64) {
  [LISTENER, OTHER]
    .into_iter()
    .map(|partition| {
      crate::daemon::observe_at(daemon, partition, |state| {
        (
          state.vcs_stores.svn_pieces.len(),
          state.vcs_stores.svn_pieces.cached_bytes(),
          state.vcs_stores.svn_pieces.inflight_bytes(),
          state.store.budget.retained(),
        )
      })
    })
    .fold((0, 0, 0, 0), |(p, c, i, r), (dp, dc, di, dr)| {
      (p + dp, c + dc, i + di, r + dr)
    })
}

/// Reads a single counter summed across both test shards.
fn svn_counter_total(daemon: &crate::daemon::Daemon, name: &'static str) -> u64 {
  [LISTENER, OTHER]
    .into_iter()
    .map(|partition| {
      crate::daemon::observe_at(daemon, partition, |state| {
        state.refusals.get(name).copied().unwrap_or(0)
      })
    })
    .sum()
}

/// W12-E double-buffered checkout prefetch non-vacuity and payload parity. Do: derive the fixture
/// size as `3 × prefetch_half_limits_in` (spanning `>= 3` half-ceiling batches on both 4 KiB- and
/// 16 KiB-page hosts) on a `StoredDaemon`, drive a full `svn://` checkout (`start_empty = true`),
/// and verify the streamed edit. Expect: first, middle, and final file payloads arrive intact,
/// `vcs_store.svn_texts.prefetch_overlap_hits > 0`, and zero cache/inflight/budget bytes remain
/// after completion.
#[test]
fn double_buffered_checkout_overlaps_prefetch_and_preserves_exact_payloads() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let (batch_items, _) = crate::daemon::observe_at(
    &daemon,
    LISTENER,
    crate::vcs_store::svn_texts::prefetch_half_limits_in,
  );
  assert!(
    batch_items > 0 && batch_items <= slates_svn::report::drive::UPCOMING_SCAN_CEILING,
    "derived batch item cap must stay in 1..=UPCOMING_SCAN_CEILING (got {batch_items})"
  );
  let file_count = batch_items.saturating_mul(3);
  let name = name_on("svn-dblbuf-", LISTENER);
  let dump = many_files_dump(file_count, 1024, b"single-file-r2\n");
  let made = name.clone();
  let loaded = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      let (id, _) = subversion(&made).await;
      imported(id, dump).await.0.map(|loaded| loaded.youngest)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(loaded, Ok(2));

  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let mut signed = sign_in(
    port,
    &greeting,
    &format!("svn://127.0.0.1:{port}/{name}/trunk"),
  );
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write checkout report");
  let (answer, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "checkout must reach close-edit");
  signed
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack close-edit");
  let (_done, finished) = read_answer(
    &mut signed.stream,
    (b"( success ( ) ) ", 1),
    b"( success ( ) ) ",
  );
  assert!(finished, "checkout must finish cleanly");
  drop(signed);

  let first_tag = "W12E-FILE-0000:".to_owned();
  let mid_tag = format!("W12E-FILE-{:04}:", file_count / 2);
  let last_tag = format!("W12E-FILE-{:04}:", file_count - 1);
  for tag in [
    first_tag.as_bytes(),
    mid_tag.as_bytes(),
    last_tag.as_bytes(),
  ] {
    assert!(
      answer.windows(tag.len()).any(|window| window == tag),
      "missing expected file payload {:?}",
      String::from_utf8_lossy(tag)
    );
  }
  let fused_waves = svn_counter_total(&daemon, crate::vcs_store::svn_texts::SVN_FUSED_WAVES);
  let parallel_files = svn_counter_total(&daemon, super::SVN_PARALLEL_WIRE_FILES);
  assert!(
    fused_waves > 0 && parallel_files >= u64::try_from(file_count).unwrap_or(u64::MAX),
    "non-vacuity: expected fused single-pass waves > 0 and parallel_wire_files >= {file_count} across {file_count}-file checkout, got waves={fused_waves}, parallel_files={parallel_files}"
  );
  let (pinned, cached, inflight, _) = svn_piece_memory_totals(&daemon);
  assert_eq!(
    (pinned, cached, inflight),
    (0, 0, 0),
    "completed checkout must release all pinned, cached, and inflight prefetch bytes"
  );
}

/// W12-E cancellation safety: dropping an active prefetch future directly AND abruptly closing a
/// live `svn://` checkout mid-prefetch must leak zero pinned pieces, zero cached bytes, zero
/// `inflight_bytes`, and zero `ShardBudget` retention room.
#[test]
fn mid_prefetch_cancellation_drop_leaks_zero_cache_or_admission_room() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-cancel-", LISTENER);
  let dump = many_files_dump(320, 4096, b"single-file-r2\n");
  let made = name.clone();
  let (repo_id, loaded) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      let (id, _) = subversion(&made).await;
      let res = imported(id, dump).await.0.map(|loaded| loaded.youngest);
      (id, res)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(loaded, Ok(2));
  let baseline_retained = svn_piece_memory_totals(&daemon).3;

  // Leg A: launch a real `SvnPrefetch` on the owner shard, verify it charges `inflight_bytes`,
  // then drop it without finishing and prove 100% of reserved room is immediately returned.
  let (reserved_during, after_drop) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let upcoming: Vec<slates_svn::index::ContentIdentity> = crate::state::with_state(|state| {
        let records = state.vcs_stores.subversion_records(repo_id).unwrap();
        (0..64usize)
          .map(|idx| {
            records
              .index()
              .node(&format!("/trunk/f{idx:04}.txt"), 1)
              .unwrap()
              .unwrap()
              .text()
              .unwrap()
              .identity
          })
          .collect()
      })
      .unwrap();
      let slot = crate::vcs_store::svn_texts::SvnPrefetch::launch(repo_id, upcoming)
        .await
        .expect("prefetch must launch for 64 non-resident texts");
      let during = crate::state::with_state(|state| {
        (
          state.vcs_stores.svn_pieces.inflight_bytes(),
          state.store.budget.retained(),
        )
      })
      .unwrap();
      drop(slot);
      let after = crate::state::with_state(|state| {
        (
          state.vcs_stores.svn_pieces.len(),
          state.vcs_stores.svn_pieces.cached_bytes(),
          state.vcs_stores.svn_pieces.inflight_bytes(),
          state.store.budget.retained(),
        )
      })
      .unwrap();
      (during, after)
    },
    IMPORT_PATIENCE,
  );
  assert!(
    reserved_during.0 > 0 && reserved_during.1 >= baseline_retained + reserved_during.0,
    "non-vacuity: launched prefetch must charge inflight_bytes and ShardBudget (got {reserved_during:?})"
  );
  assert_eq!(
    after_drop,
    (0, 0, 0, baseline_retained),
    "dropping SvnPrefetch mid-flight must leak zero cache or ShardBudget retention"
  );

  // Leg B: live TCP checkout client disconnects abruptly mid-stream; server task teardown must
  // release all pinned, cached, inflight, and ShardBudget retention back to baseline.
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let mut signed = sign_in(
    port,
    &greeting,
    &format!("svn://127.0.0.1:{port}/{name}/trunk"),
  );
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write checkout report");
  let mut head = [0u8; 512];
  let read = signed
    .stream
    .read(&mut head)
    .expect("read initial response");
  assert!(
    read > 0,
    "must receive initial edit bytes before disconnect"
  );
  drop(signed);

  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
  loop {
    let totals = svn_piece_memory_totals(&daemon);
    if totals == (0, 0, 0, baseline_retained) {
      break;
    }
    assert!(
      std::time::Instant::now() < deadline,
      "timed out waiting for cancelled checkout cleanup; remaining totals={totals:?}, baseline_retained={baseline_retained}"
    );
    std::thread::yield_now();
  }
}

/// W12-E single-revision 1-file update (`svn_update_1` equivalent) over `svn://`. Do: import a
/// 320-file r1 + 1-added-file r2 repository and drive an incremental `r1 -> r2` update over
/// `svn://`. Expect: exact added file payload delivered, zero batch/overlap prefetch overhead
/// (`base_prefetched == 0`, `prefetch_overlap_hits == 0`), and zero leaked piece memory.
#[test]
fn single_revision_update_over_svn_protocol_delivers_exact_delta_without_prefetch_overhead() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-upd1-", LISTENER);
  let payload = b"clamber-svn-single-update-payload\n";
  let dump = many_files_dump(320, 512, payload);
  let made = name.clone();
  let loaded = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      let (id, _) = subversion(&made).await;
      imported(id, dump).await.0.map(|loaded| loaded.youngest)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(loaded, Ok(2));

  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let mut signed = sign_in(
    port,
    &greeting,
    &format!("svn://127.0.0.1:{port}/{name}/trunk"),
  );
  signed
    .stream
    .write_all(
      b"( update ( ( 2 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 false ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write update report");
  let (answer, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "update must reach close-edit");
  signed
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack close-edit");
  let (_done, finished) = read_answer(
    &mut signed.stream,
    (b"( success ( ) ) ", 1),
    b"( success ( ) ) ",
  );
  assert!(finished, "update must finish cleanly");
  drop(signed);

  assert!(
    answer
      .windows(payload.len())
      .any(|window| window == payload),
    "1-file update must deliver exact added file bytes"
  );
  assert_eq!(
    svn_counter_total(&daemon, crate::vcs_store::svn_texts::BASE_PREFETCHED),
    0,
    "1-file update must not launch unnecessary sibling batch prefetch"
  );
  assert_eq!(
    svn_counter_total(&daemon, crate::vcs_store::svn_texts::PREFETCH_OVERLAP_HITS),
    0,
    "1-file update must not launch speculative overlap prefetch"
  );
  let (pinned, cached, inflight, _) = svn_piece_memory_totals(&daemon);
  assert_eq!((pinned, cached, inflight), (0, 0, 0));
}

/// Builds a format-2 Subversion dump containing a single revision 1 with `/trunk/a.txt`,
/// `/trunk/secret/s000..s{secret_count-1}` (to be denied by policy), and
/// `/trunk/z/z000..z{public_count-1}`, plus revision 2 adding `/trunk/r2.txt` so all r1 texts are
/// non-HEAD historical texts stored in the changeset store.
fn authz_subtree_dump(secret_count: usize, public_count: usize, file_bytes: usize) -> Vec<u8> {
  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let props = |pairs: &[(&str, &str)]| {
    let mut out = String::new();
    for (name, value) in pairs {
      out.push_str(&prop(name, value));
    }
    out.push_str("PROPS-END\n");
    out
  };
  let empty = props(&[]);
  let r0 = props(&[("svn:date", "2026-12-08T00:00:00.000000Z")]);
  let r1 = props(&[
    ("svn:author", "alice"),
    ("svn:date", "2026-12-08T00:00:01.000000Z"),
    ("svn:log", "r1"),
  ]);
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-00000000c12f\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n",
    r0.len(),
    r1.len()
  )
  .into_bytes();
  for dir in ["trunk", "trunk/secret", "trunk/z"] {
    dump.extend_from_slice(
      format!(
        "Node-path: {dir}\nNode-kind: dir\nNode-action: add\nProp-content-length: {0}\nContent-length: {0}\n\n{empty}\n",
        empty.len()
      )
      .as_bytes(),
    );
  }
  let add_file = |dump: &mut Vec<u8>, path: &str, tag: &str, seed: usize| {
    let mut body = vec![0u8; file_bytes];
    let prefix = tag.len().min(body.len());
    body[..prefix].copy_from_slice(&tag.as_bytes()[..prefix]);
    for (pos, byte) in body.iter_mut().enumerate().skip(prefix) {
      *byte = u8::try_from((seed.wrapping_mul(29).wrapping_add(pos)) % 251).unwrap_or(0);
    }
    let header = format!(
      "Node-path: {path}\nNode-kind: file\nNode-action: add\nProp-content-length: {}\nText-content-length: {}\nContent-length: {}\n\n{empty}",
      empty.len(),
      body.len(),
      empty.len() + body.len()
    );
    dump.extend_from_slice(header.as_bytes());
    dump.extend_from_slice(&body);
    dump.extend_from_slice(b"\n\n");
  };
  add_file(&mut dump, "trunk/a.txt", "PUBLIC-A:", 1);
  for idx in 0..secret_count {
    add_file(
      &mut dump,
      &format!("trunk/secret/s{idx:03}.txt"),
      &format!("SECRET-{idx:03}:"),
      1000 + idx,
    );
  }
  for idx in 0..public_count {
    add_file(
      &mut dump,
      &format!("trunk/z/z{idx:03}.txt"),
      &format!("PUBLIC-Z-{idx:03}:"),
      2000 + idx,
    );
  }
  let r2 = props(&[
    ("svn:author", "alice"),
    ("svn:date", "2026-12-08T00:00:02.000000Z"),
    ("svn:log", "r2"),
  ]);
  dump.extend_from_slice(
    format!(
      "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n{r2}\n",
      r2.len()
    )
    .as_bytes(),
  );
  add_file(&mut dump, "trunk/r2.txt", "R2-HEAD:", 9999);
  dump
}

/// Resolves the [`slates_db::catalog::RepositoryId`] for `name` on `partition`.
fn svn_repo_id(
  daemon: &crate::daemon::Daemon,
  partition: usize,
  name: &str,
) -> slates_db::catalog::RepositoryId {
  let name = name.to_owned();
  crate::daemon::observe_at(daemon, partition, move |state| {
    state
      .db
      .partition()
      .repositories()
      .repository_named(&name)
      .expect("repository must exist")
      .id
  })
}

/// Triggers an in-place store rebuild on `partition` for `repo_id` (moving any held generation G1
/// into `svn_held` while rebuilding live generation G2) and waits until the rebuilt store is lent.
fn rebuild_svn_store_and_wait(
  daemon: &crate::daemon::Daemon,
  partition: usize,
  repo_id: slates_db::catalog::RepositoryId,
) {
  crate::daemon::observe_at(daemon, partition, move |state| {
    crate::vcs_store::rebuild(state, repo_id);
  });
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
  loop {
    let ready = crate::daemon::observe_at(daemon, partition, move |state| {
      state.vcs_stores.subversion_records(repo_id).is_some() && !state.vcs_stores.importing(repo_id)
    });
    if ready {
      break;
    }
    assert!(
      std::time::Instant::now() < deadline,
      "timed out waiting for rebuilt Subversion store"
    );
    std::thread::yield_now();
  }
}

/// W12-E R1 P1 Blocker #1 (Test 1): Do open a report on generation G1 (at r1), hold it open at
/// `close-edit` while rebuilding the store to G2 and committing r2, then pipeline
/// `( success ( ) ) ( get-latest-rev ( ) ) ` in one TCP write. Expect: the server breaks at the
/// report phase exit, drops G1's `SvnHold`, and answers `get-latest-rev` with live `r2` (not
/// stale `r1`).
#[cfg(unix)]
#[test]
fn pipelined_get_latest_rev_after_report_close_reads_fresh_generation() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-pipe-rev-", LISTENER);
  create_svn(&daemon, LISTENER, &name);
  let repo_id = svn_repo_id(&daemon, LISTENER, &name);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");

  // Commit r1 (`new.txt`).
  let mut writer = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  let added = asked(&mut writer.stream, &new_file_commit(), 5);
  assert!(added.ends_with(" ) ( ) ) "), "{added}");

  // Client 1 drives Report #1 to `close-edit` so `conversation.held` holds G1 (youngest == 1).
  let mut reader = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  reader
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write report 1");
  let (_edit, whole) = read_answer(&mut reader.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "report 1 must reach close-edit");

  // Rebuild store so G1 moves into `svn_held`, then commit r2 on live G2.
  rebuild_svn_store_and_wait(&daemon, LISTENER, repo_id);
  let edited = asked(&mut writer.stream, &file_edit_commit(), 5);
  assert!(!edited.contains("failure"), "{edited}");
  drop(writer);

  // Pipeline `( success ( ) ) ( get-latest-rev ( ) ) ` in ONE TCP write.
  reader
    .stream
    .write_all(b"( success ( ) ) ( get-latest-rev ( ) ) ")
    .expect("write pipelined close + get-latest-rev");
  let (reply, ok) = read_answer(&mut reader.stream, (b"( success (", 3), b") ) ");
  assert!(ok, "pipelined reply must complete");
  let text = String::from_utf8_lossy(&reply);
  assert!(
    text.ends_with("( success ( 2 ) ) "),
    "pipelined get-latest-rev after report close must read live G2 (r2), got: {text}"
  );
}

/// W12-E R1 P1 Blocker #1 (Test 2): Do drive Report #1 (with prefetch active on r1) to
/// `close-edit`, rebuild the store so G1 (at r1) moves into `svn_held`, commit r2 on live G2, then
/// pipeline `( success ( ) )` + Report #2 targeting `r2` in ONE TCP write. Expect: Report #2 runs
/// on fresh G2 (reaching `close-edit` with zero `E160006` error) and Report #1's prefetch/fetched
/// state is completely cleared.
#[cfg(unix)]
#[test]
fn pipelined_second_report_after_report_close_uses_fresh_generation_and_clears_prefetch() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-pipe-upd-", LISTENER);
  create_svn(&daemon, LISTENER, &name);
  let repo_id = svn_repo_id(&daemon, LISTENER, &name);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");

  // Commit r1 (`new.txt`).
  let mut writer = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  let added = asked(&mut writer.stream, &new_file_commit(), 5);
  assert!(added.ends_with(" ) ( ) ) "), "{added}");

  // Report #1 reaches `close-edit` while holding G1 (youngest == 1) and fetched piece state.
  let mut reader = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  reader
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write report 1");
  let (_edit1, whole1) = read_answer(&mut reader.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole1, "report 1 must reach close-edit");

  // Move G1 to `svn_held` via rebuild and commit r2 onto live G2.
  rebuild_svn_store_and_wait(&daemon, LISTENER, repo_id);
  let edited = asked(&mut writer.stream, &file_edit_commit(), 5);
  assert!(!edited.contains("failure"), "{edited}");
  drop(writer);

  // Pipeline Report #1 close + Report #2 (targeting r2) in ONE TCP write.
  reader
    .stream
    .write_all(
      b"( success ( ) ) \
        ( update ( ( 2 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 false ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write pipelined report 1 ack + report 2");
  let (reply, ok) = read_answer(&mut reader.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  let text = String::from_utf8_lossy(&reply);
  assert!(
    ok && !text.contains("160006") && !text.contains("failure"),
    "pipelined Report #2 must run on live G2 (r2), not stale G1 (E160006): {text}"
  );
  reader
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack report 2");
  let (_done, finished) = read_answer(
    &mut reader.stream,
    (b"( success ( ) ) ", 1),
    b"( success ( ) ) ",
  );
  assert!(finished, "report 2 must finish cleanly");
  drop(reader);

  let (pinned, cached, inflight, _) = svn_piece_memory_totals(&daemon);
  assert_eq!(
    (pinned, cached, inflight),
    (0, 0, 0),
    "both reports' piece and prefetch state must be released"
  );
}

/// W12-E R1 P1 Blocker #1 (Test 3): Do commit `new.txt` (whose text is let go), start an edit that
/// brings the let-go delta base into `conversation.brought`, then pipeline
/// `( abort-edit ( ) ) ( update ( ( 1 ) 0: true unknown false false ) ) ` in ONE TCP write.
/// Expect: `receive_paced` breaks at the `Waiting::Edit -> Waiting::Command` exit so `step`
/// releases `conversation.brought` before `update` runs (`holds_whole == false` while `update`
/// parks in `Waiting::Report`).
#[cfg(unix)]
#[test]
fn pipelined_update_after_commit_abort_releases_brought_bases() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let name = name_on("svn-abort-pipe-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let repo_id = svn_repo_id(&daemon, OTHER, &name);

  let mut signed = sign_in(port, &greeting, &format!("svn://127.0.0.1:{port}/{name}"));
  signed
    .stream
    .set_read_timeout(Some(Duration::from_nanos(HOOK_PATIENCE_NS)))
    .expect("the client's wait");
  let added = asked(&mut signed.stream, &new_file_commit(), 5);
  assert!(added.ends_with(" ) ( ) ) "), "{added}");

  let base_id = crate::daemon::observe_at(&daemon, OTHER, move |state| {
    state
      .vcs_stores
      .subversion_records(repo_id)
      .unwrap()
      .index()
      .node("/new.txt", 1)
      .unwrap()
      .unwrap()
      .text()
      .unwrap()
      .identity
  });
  let held_before = crate::daemon::observe_at(&daemon, OTHER, move |state| {
    state
      .vcs_stores
      .content()
      .is_some_and(|c| c.holds_whole(&slates_vcs::ContentId(base_id)))
  });
  assert!(!held_before, "non-vacuity: r1 base text must be let go");

  // Begin an edit whose delta chunk triggers `Due::Text` -> `conversation.brought.bring`.
  let window: &[u8] = b"SVN\x00\x00\x0b\x10\x03\x05\x0b\x00\x85more\n";
  let mut partial = b"( commit ( 4:edit ( ) false ( ( 7:svn:log 4:edit ) ) ) ) \
    ( open-root ( ( 1 ) 2:d0 ) ) \
    ( open-file ( 7:new.txt 2:d0 2:c1 ( 1 ) ) ) \
    ( apply-textdelta ( 2:c1 ( ) ) ) "
    .to_vec();
  partial.extend_from_slice(format!("( textdelta-chunk ( 2:c1 {}:", window.len()).as_bytes());
  partial.extend_from_slice(window);
  partial.extend_from_slice(b" ) ) ");
  let started = asked(&mut signed.stream, &partial, 2);
  assert!(!started.contains("failure"), "{started}");

  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
  loop {
    let brought = crate::daemon::observe_at(&daemon, OTHER, move |state| {
      state
        .vcs_stores
        .content()
        .is_some_and(|c| c.holds_whole(&slates_vcs::ContentId(base_id)))
    });
    if brought {
      break;
    }
    assert!(
      std::time::Instant::now() < deadline,
      "timed out waiting for commit edit to bring let-go base text"
    );
    std::thread::yield_now();
  }

  // Pipeline `( abort-edit ( ) )` + `( update ... )` in ONE TCP write; connection enters
  // `Waiting::Report` and stays open while we inspect `content.holds_whole(&base_id)`.
  let after_abort = asked(
    &mut signed.stream,
    b"( abort-edit ( ) ) ( update ( ( 1 ) 0: true unknown false false ) ) ",
    2,
  );
  assert!(
    !after_abort.contains("failure"),
    "pipelined abort-edit + update must succeed: {after_abort}"
  );

  let still_held = crate::daemon::observe_at(&daemon, OTHER, move |state| {
    state
      .vcs_stores
      .content()
      .is_some_and(|c| c.holds_whole(&slates_vcs::ContentId(base_id)))
  });
  assert!(
    !still_held,
    "conversation.brought must be released on abort-edit BEFORE pipelined update runs"
  );
}

/// Applies a read policy allowing `/` and denying `denied_path` for `repository` on `partition`.
fn set_read_deny_policy(
  daemon: &crate::daemon::Daemon,
  partition: usize,
  repository: &str,
  denied_path: &str,
) {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};

  let repo_name = repository.to_owned();
  let denied = denied_path.to_owned();
  let policy_reply = crate::daemon::observe_at(daemon, partition, move |state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::SetRepositoryPolicy {
        repository: repo_name,
        read: 0,
        rules: vec![
          PolicyRule {
            names: PolicyNames::Paths,
            pattern: "/".to_owned(),
            right: PolicyRight::Read,
            effect: PolicyEffect::Allow,
            who: PolicyWho::Anyone,
          },
          PolicyRule {
            names: PolicyNames::Paths,
            pattern: denied,
            right: PolicyRight::Read,
            effect: PolicyEffect::Deny,
            who: PolicyWho::Anyone,
          },
        ],
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  });
  assert_eq!(policy_reply, ReplyBody::Acknowledged);
}

/// W12-E R1 P2 Blocker #2: Do import a repository with `/trunk/a.txt`, `/trunk/secret/s000..s255`
/// (denied by `SvnPolicy`), and `/trunk/z/z000..z399` at non-HEAD `r1`, then check out `r1` over
/// `svn://`. Expect: `/trunk/a.txt` and `/trunk/z/*` payloads arrive intact, zero `/trunk/secret/*`
/// bytes leak, double-buffered prefetch stays active across `/trunk/z/*`
/// (`prefetch_overlap_hits > 0`, `piece_fetched << 400`), and zero pinned/cached/inflight bytes
/// remain afterward.
#[test]
fn denied_subtree_does_not_wedge_double_buffered_prefetch() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-authz-prefetch-", LISTENER);
  let dump = authz_subtree_dump(256, 400, 1024);
  let made = name.clone();
  let loaded = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      let (id, _) = subversion(&made).await;
      imported(id, dump).await.0.map(|loaded| loaded.youngest)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(loaded, Ok(2));
  set_read_deny_policy(&daemon, LISTENER, &name, "/trunk/secret");

  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let mut signed = sign_in(
    port,
    &greeting,
    &format!("svn://127.0.0.1:{port}/{name}/trunk"),
  );
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write checkout report");
  let (answer, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "checkout must reach close-edit");
  signed
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack close-edit");
  let (_done, finished) = read_answer(
    &mut signed.stream,
    (b"( success ( ) ) ", 1),
    b"( success ( ) ) ",
  );
  assert!(finished, "checkout must finish cleanly");
  drop(signed);

  for tag in [
    b"PUBLIC-A:".as_slice(),
    b"PUBLIC-Z-000:",
    b"PUBLIC-Z-200:",
    b"PUBLIC-Z-399:",
  ] {
    assert!(
      answer.windows(tag.len()).any(|window| window == tag),
      "missing expected public payload {:?}",
      String::from_utf8_lossy(tag)
    );
  }
  assert!(
    !answer
      .windows(b"SECRET-".len())
      .any(|window| window == b"SECRET-"),
    "denied /trunk/secret bytes must never leak"
  );
  let fused_waves = svn_counter_total(&daemon, crate::vcs_store::svn_texts::SVN_FUSED_WAVES);
  let parallel_files = svn_counter_total(&daemon, super::SVN_PARALLEL_WIRE_FILES);
  let pieces_fetched = svn_counter_total(&daemon, crate::vcs_store::svn_texts::PIECE_FETCHED);
  assert!(
    fused_waves > 0 && parallel_files >= 400 && pieces_fetched < 50,
    "denied /trunk/secret must not wedge fused single-pass checkout for /trunk/z/* (fused_waves={fused_waves}, parallel_files={parallel_files}, pieces_fetched={pieces_fetched})"
  );
  let (pinned, cached, inflight, _) = svn_piece_memory_totals(&daemon);
  assert_eq!(
    (pinned, cached, inflight),
    (0, 0, 0),
    "completed checkout must release all pinned, cached, and inflight bytes"
  );
}

/// W12-E R1 P3 #4 (`join_locate_remotes` early short-circuit): Do join one permanently pending
/// slow remote shard future with one ready remote shard future answering `depth == max_depth`.
/// Expect: `join_locate_remotes` resolves immediately to `Location::Found` without waiting for
/// the pending slow shard, and drops the pending future cleanly.
#[test]
fn join_locate_remotes_short_circuits_on_max_depth_hit() {
  use std::sync::atomic::AtomicBool;

  static SLOW_DROPPED: AtomicBool = AtomicBool::new(false);
  SLOW_DROPPED.store(false, Ordering::SeqCst);

  struct SlowGuard;
  impl Drop for SlowGuard {
    fn drop(&mut self) {
      SLOW_DROPPED.store(true, Ordering::SeqCst);
    }
  }

  let waker = std::task::Waker::noop();
  let mut cx = std::task::Context::from_waker(waker);

  let pending: Vec<Option<super::cache::LocateGenFuture>> = vec![
    Some(Box::pin(async {
      let _guard = SlowGuard;
      std::future::pending::<(u16, usize, Option<(Option<(usize, String)>, u64)>)>().await
    })),
    Some(Box::pin(async {
      (
        2u16,
        2usize,
        Some((Some((3usize, "org/team/repo".to_owned())), 1u64)),
      )
    })),
  ];
  let result = {
    let mut join = std::pin::pin!(super::cache::join_locate_remotes_gen(None, 3, pending));
    join.as_mut().poll(&mut cx)
  };
  match result {
    std::task::Poll::Ready((super::Location::Found(located), gens)) => {
      assert_eq!(gens.winning_only, Some((2, 1)));
      assert_eq!(
        located,
        super::Located {
          shard: 2,
          name: "org/team/repo".to_owned(),
          depth: 3,
        }
      );
    }
    other => panic!(
      "expected immediate Ready(Location::Found) on max_depth hit, got {:?}",
      other.is_ready()
    ),
  }
  assert!(
    SLOW_DROPPED.load(Ordering::SeqCst),
    "pending slow shard lookup future must be dropped once max_depth short-circuits"
  );
}

/// Revokes `token` on its owning credential partition via `RequestBody::RevokeCredential`.
fn revoke_token(daemon: &Daemon, token: &[u8]) {
  let id = crate::credentials::token_id(token);
  let partition = usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS)));
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    let proof = crate::credentials::revoke_proof(&state.issuer_secret, &id);
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::RevokeCredential { id, proof },
    )
  });
  assert_eq!(reply, ReplyBody::CredentialRevoked);
}

/// Attempts one CRAM-MD5 authentication over `svn://` with `token` and returns the raw server
/// response after sending the CRAM-MD5 digest.
fn attempt_cram_auth(port: u16, greeting: &[u8], url: &str, token: &[u8]) -> String {
  let mut stream = ClientStream::connect(("127.0.0.1", port)).expect("the listener takes it");
  stream
    .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
    .expect("a read timeout");
  let greeted = read_up_to(&mut stream, greeting.len());
  assert_eq!(text(&greeted), text(greeting));
  let answer = replaced(NO_ACCESS_CLIENT, &string_item(NONE_URL), &string_item(url));
  stream.write_all(&answer).expect("write client answer");
  let _asked = read_items(&mut stream, 1);
  stream
    .write_all(b"( CRAM-MD5 ( ) ) ")
    .expect("choose CRAM-MD5");
  let step = read_items(&mut stream, 1);
  let challenge = challenge_of(&step).to_owned();
  let user: String = crate::credentials::token_id(token)
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  let digest: String = slates_svn::handshake::CramKey::from_secret(token)
    .digest(challenge.as_bytes())
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  let response = format!("{user} {digest}");
  stream
    .write_all(format!("{}:{response} ", response.len()).as_bytes())
    .expect("send cram response");
  read_items(&mut stream, 1)
}

/// Wave-13 Card 8 security test (zero stale-auth window). Do: warm `L1_SVN_CRAM` and
/// `L1_SVN_LOCATE` across repeated fresh `svn://` connections until both L1 hit counters move,
/// then immediately revoke the token via `RevokeCredential` and connect again on a fresh `svn://`
/// socket with zero sleep. Expect: `SVN_L1_CRAM_HITS > 0`, `SVN_L1_LOCATE_HITS > 0`, and the very
/// next fresh connection after revocation is rejected immediately (`0` grace window).
#[test]
fn cram_md5_revocation_invalidates_l1_cache_with_zero_grace_window() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-cram-revoke-", OTHER);
  create_svn(&daemon, OTHER, &name);
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let url = format!("svn://127.0.0.1:{port}/{name}");

  // Warm across all shards so every shard's L1 locate and owner shard's L1 CRAM cache are hot.
  for _ in 0..8 {
    let mut signed = sign_in(port, &greeting, &url);
    let latest = asked(&mut signed.stream, b"( get-latest-rev ( ) ) ", 2);
    assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 0 ) ) ");
  }
  let cram_hits = svn_counter_total(&daemon, super::SVN_L1_CRAM_HITS);
  let locate_hits = svn_counter_total(&daemon, super::SVN_L1_LOCATE_HITS);
  assert!(
    cram_hits > 0,
    "non-vacuity: expected SVN_L1_CRAM_HITS > 0 after warm connections, got {cram_hits}"
  );
  assert!(
    locate_hits > 0,
    "non-vacuity: expected SVN_L1_LOCATE_HITS > 0 after warm connections, got {locate_hits}"
  );

  // Revoke token and immediately attempt a fresh `svn://` handshake (ZERO sleep / grace window).
  revoke_token(&daemon, TOKEN);
  let verdict = attempt_cram_auth(port, &greeting, &url, TOKEN);
  assert!(
    verdict.contains("failure") && !verdict.contains("( success"),
    "revoked CRAM-MD5 token must be rejected immediately with 0 grace window, got: {verdict}"
  );
}

/// Builds a rich SVN dumpfile containing multi-level subdirectories, an empty file, a binary file,
/// a >120 KiB multi-window file, a symlink (`svn:special = *`), an executable (`svn:executable = *`)
/// with custom properties, and `extra_files` sibling files so `BulkPool` parallel wire batching
/// engages across workers.
fn rich_parity_dump(extra_files: usize) -> Vec<u8> {
  fn append_node(
    out: &mut Vec<u8>,
    path: &str,
    kind: &str,
    props: &[(&str, &str)],
    text: Option<&[u8]>,
  ) {
    let mut prop_block = Vec::new();
    if !props.is_empty() {
      for &(k, v) in props {
        let _ = write!(&mut prop_block, "K {}\n{k}\nV {}\n{v}\n", k.len(), v.len());
      }
      prop_block.extend_from_slice(b"PROPS-END\n");
    }
    let _ = writeln!(out, "Node-path: {path}");
    let _ = writeln!(out, "Node-kind: {kind}");
    let _ = writeln!(out, "Node-action: add");
    if !prop_block.is_empty() {
      let _ = writeln!(out, "Prop-content-length: {}", prop_block.len());
    }
    if let Some(body) = text {
      let _ = writeln!(out, "Text-content-length: {}", body.len());
    }
    let total = prop_block.len() + text.map_or(0, <[u8]>::len);
    if total > 0 || text.is_some() {
      let _ = writeln!(out, "Content-length: {total}");
    }
    out.push(b'\n');
    out.extend_from_slice(&prop_block);
    if let Some(body) = text {
      out.extend_from_slice(body);
    }
    out.extend_from_slice(b"\n\n");
  }

  let r0_props = b"K 8\nsvn:date\nV 27\n2026-12-09T00:00:00.000000Z\nPROPS-END\n";
  let r1_props =
    b"K 10\nsvn:author\nV 5\nalice\nK 8\nsvn:date\nV 27\n2026-12-09T00:00:01.000000Z\nPROPS-END\n";
  let mut dump = Vec::new();
  let _ = write!(
    &mut dump,
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000001308\n\n\
     Revision-number: 0\n\
     Prop-content-length: {}\n\
     Content-length: {}\n\n",
    r0_props.len(),
    r0_props.len()
  );
  dump.extend_from_slice(r0_props);
  let _ = write!(
    &mut dump,
    "\nRevision-number: 1\n\
     Prop-content-length: {}\n\
     Content-length: {}\n\n",
    r1_props.len(),
    r1_props.len()
  );
  dump.extend_from_slice(r1_props);
  dump.push(b'\n');
  append_node(&mut dump, "trunk", "dir", &[], None);
  append_node(&mut dump, "trunk/sub", "dir", &[], None);
  append_node(&mut dump, "trunk/sub/deep", "dir", &[], None);
  append_node(&mut dump, "trunk/empty.txt", "file", &[], Some(b""));
  append_node(
    &mut dump,
    "trunk/link.txt",
    "file",
    &[("svn:special", "*")],
    Some(b"link target/file.txt"),
  );
  append_node(
    &mut dump,
    "trunk/run.sh",
    "file",
    &[("svn:executable", "*"), ("custom:role", "runner")],
    Some(b"#!/bin/sh\necho ok\n"),
  );
  let binary: Vec<u8> = (0u8..=255u8).cycle().take(2048).collect();
  append_node(&mut dump, "trunk/sub/bin.dat", "file", &[], Some(&binary));
  let big: Vec<u8> = b"0123456789abcdef\n"
    .iter()
    .copied()
    .cycle()
    .take(131_072)
    .collect();
  append_node(&mut dump, "trunk/sub/deep/big.txt", "file", &[], Some(&big));
  for idx in 0..extra_files {
    let body = format!("W13-PARALLEL-FILE-{idx:03}: payload line\n");
    append_node(
      &mut dump,
      &format!("trunk/sub/f{idx:03}.txt"),
      "file",
      &[("custom:idx", &idx.to_string())],
      Some(body.as_bytes()),
    );
  }
  dump
}

/// Runs a serial `Drive::next` + `EditorWriter` checkout oracle for `/trunk` at r1 on `LISTENER`
/// and returns the exact reference `ra_svn` editor wire bytes.
fn serial_checkout_wire_oracle(
  daemon: &crate::test_store::StoredDaemon,
  repo_id: slates_db::catalog::RepositoryId,
) -> Vec<u8> {
  crate::test_store::run_at(
    daemon,
    LISTENER,
    move || async move {
      let report = slates_svn::report::Report {
        kind: slates_svn::report::RequestKind::Update,
        anchor: String::from("/trunk"),
        operand: String::new(),
        target_path: String::from("/trunk"),
        target_revision: 1,
        source_revision: 1,
        requested_depth: slates_svn::report::Depth::Unknown,
        text_deltas: true,
        send_copyfrom_args: false,
        ignore_ancestry: false,
        is_switch: false,
        target_info: slates_svn::report::PathInfo {
          path: String::new(),
          link_path: None,
          revision: Some(1),
          depth: slates_svn::report::Depth::Infinity,
          start_empty: true,
          lock_token: None,
        },
        paths: Vec::new(),
      };
      let caps = slates_svn::handshake::ClientCapabilities {
        svndiff1: false,
        accepts_svndiff2: true,
        absent_entries: true,
        depth: true,
        mergeinfo: true,
        log_revprops: true,
      };
      let encoding = slates_svn::report::drive::batch::report_encoding(&caps, true);
      let repo_uuid: Vec<u8> = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_in(state, repo_id, |lent| lent.uuid.as_bytes().to_vec())
      })
      .flatten()
      .expect("repository uuid");
      let mut drive = slates_svn::report::drive::Drive::new(report, &repo_uuid)
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut writer =
        slates_svn::report::editor::EditorWriter::with_encoding(&caps, 1024, encoding);
      let mut out = Vec::new();
      let mut held_piece: Option<crate::vcs_store::svn_view::FetchedPiece> = None;
      while let Some(w) = step_serial_oracle_drive(repo_id, &mut drive, &mut writer, &mut out) {
        drop(held_piece.take());
        held_piece = crate::vcs_store::svn_view::FetchedPiece::fetch(repo_id, w).await;
        assert!(held_piece.is_some(), "oracle fetch must succeed");
      }
      drop(held_piece);
      let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
      out
    },
    IMPORT_PATIENCE,
  )
}

/// Advances the serial oracle `drive` until completion (`None`) or a non-resident text wait.
fn step_serial_oracle_drive(
  repo_id: slates_db::catalog::RepositoryId,
  drive: &mut slates_svn::report::drive::Drive,
  writer: &mut slates_svn::report::editor::EditorWriter,
  out: &mut Vec<u8>,
) -> Option<slates_svn::reads::Wanted> {
  crate::state::with_state(|state| {
    crate::vcs_store::svn_view::lend_in(state, repo_id, |lent| {
      let sources = slates_svn::report::drive::Sources {
        index: lent.index,
        repository: lent.repository,
        locks: lent.locks,
        now: lent.now,
        rules: None,
      };
      loop {
        match drive.next(&sources, 1 << 16) {
          slates_svn::report::drive::Next::Call(call) => {
            writer.write(&call, out).expect("serial write");
          }
          slates_svn::report::drive::Next::Paused => continue,
          slates_svn::report::drive::Next::Waiting(wanted) => return Some(wanted),
          slates_svn::report::drive::Next::Ended => return None,
        }
      }
    })
    .flatten()
  })
  .flatten()
}

/// Wave-13 Card 8 live `BulkPool` parallel wire parity and non-vacuity test. Do: import a
/// multi-level repository containing empty, binary, >120 KiB multi-window, `svn:special` symlink,
/// `svn:executable`, and custom-property files, sign in across two connections, check out over
/// live `svn://`, and compare the streamed `ra_svn` editor wire bytes directly against a serial
/// `Drive::next` + `EditorWriter` oracle run over the exact same owner-shard records. Expect:
/// 100% byte-for-byte wire parity, `SVN_PARALLEL_WIRE_FILES > 0`, `SVN_L1_CRAM_HITS > 0`,
/// `SVN_IDLE_YIELDS_SKIPPED > 0`, and `(pinned, cached, inflight) == (0, 0, 0)` afterward.
#[test]
fn parallel_bulk_pool_checkout_matches_serial_wire_and_moves_all_non_vacuity_counters() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-par-wire-", LISTENER);
  let dump = rich_parity_dump(48);
  let made = name.clone();
  let (repo_id, loaded) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      let (id, _) = subversion(&made).await;
      let res = imported(id, dump).await.0.map(|loaded| loaded.youngest);
      (id, res)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(loaded, Ok(1));

  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  let greeting = replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "");
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let live_wire = warm_and_run_parallel_checkout(port, &greeting, &url);

  // Strip both trivial auth requests `( success ( ( ) 0: ) ) ` (update + finish-report).
  let trivial_auth = b"( success ( ( ) 0: ) ) ( success ( ( ) 0: ) ) ";
  assert!(
    live_wire.starts_with(trivial_auth),
    "live update stream must begin with update + finish-report trivial auth responses"
  );
  let live_editor_wire = &live_wire[trivial_auth.len()..];

  // Build exact serial reference wire stream using `Drive::next` + `EditorWriter` on the same repo.
  let serial_wire = serial_checkout_wire_oracle(&daemon, repo_id);
  assert_eq!(
    live_editor_wire,
    serial_wire.as_slice(),
    "parallel BulkPool ra_svn checkout wire stream must match serial Drive + EditorWriter byte-for-byte"
  );
  assert_parallel_checkout_counters(&daemon);
}

/// Warms shard-local L1 CRAM/locate caches and idle-yield skipping, then drives a live `svn://`
/// checkout and returns its raw wire bytes.
fn warm_and_run_parallel_checkout(port: u16, greeting: &[u8], url: &str) -> Vec<u8> {
  for _ in 0..4 {
    let mut warm = sign_in(port, greeting, url);
    warm
      .stream
      .write_all(
        b"( log ( ( 0: ) ( 1 ) ( 1 ) true false 0 false all-revprops ( ) ) ) \
          ( get-latest-rev ( ) ) ",
      )
      .expect("write pipelined log + get-latest-rev");
    let (_reply, got_latest) = read_answer(
      &mut warm.stream,
      (b"( success ( 1 ) ) ", 1),
      b"( success ( 1 ) ) ",
    );
    assert!(got_latest, "pipelined log + get-latest-rev must complete");
  }

  let mut signed = sign_in(port, greeting, url);
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write checkout report");
  let (live_wire, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "checkout must reach close-edit");
  signed
    .stream
    .write_all(b"( success ( ) ) ( get-latest-rev ( ) ) ")
    .expect("ack close-edit and pipeline get-latest-rev");
  let after_ack = read_items(&mut signed.stream, 3);
  assert_eq!(
    after_ack, "( success ( ) ) ( success ( ( ) 0: ) ) ( success ( 1 ) ) ",
    "checkout must finish cleanly and immediately answer pipelined get-latest-rev without idle yield"
  );
  live_wire
}

/// Asserts all Wave-13 Card 8 non-vacuity counters moved and zero piece/prefetch memory remains.
fn assert_parallel_checkout_counters(daemon: &crate::test_store::StoredDaemon) {
  let parallel_files = svn_counter_total(daemon, super::SVN_PARALLEL_WIRE_FILES);
  let cram_hits = svn_counter_total(daemon, super::SVN_L1_CRAM_HITS);
  let idle_skips = svn_counter_total(daemon, super::SVN_IDLE_YIELDS_SKIPPED);
  assert!(
    parallel_files > 0,
    "non-vacuity: expected SVN_PARALLEL_WIRE_FILES > 0, got {parallel_files}"
  );
  assert!(
    cram_hits > 0,
    "non-vacuity: expected SVN_L1_CRAM_HITS > 0, got {cram_hits}"
  );
  assert!(
    idle_skips > 0,
    "non-vacuity: expected SVN_IDLE_YIELDS_SKIPPED > 0, got {idle_skips}"
  );
  let (pinned, cached, inflight, _) = svn_piece_memory_totals(daemon);
  assert_eq!(
    (pinned, cached, inflight),
    (0, 0, 0),
    "completed checkout must release all pinned, cached, and inflight bytes"
  );
}

/// Returns the daemon's `svn://` greeting bytes (without `svndiff1`, matching slates' handshake).
fn slates_greeting() -> Vec<u8> {
  let refusal_at = NO_ACCESS_SERVER
    .windows(REFUSAL_START.len())
    .position(|window| window == REFUSAL_START)
    .expect("the recorded server refused");
  replaced(&NO_ACCESS_SERVER[..refusal_at], SVNDIFF1, "")
}

/// Imports `dump` into a newly created Subversion repository `name` on `partition`, returning its
/// `RepositoryId` and youngest revision.
fn import_dump_on(
  daemon: &crate::test_store::StoredDaemon,
  partition: usize,
  name: &str,
  dump: Vec<u8>,
) -> (slates_db::catalog::RepositoryId, u64) {
  let made = name.to_owned();
  let (repo_id, loaded) = crate::test_store::run_at(
    daemon,
    partition,
    move || async move {
      use crate::vcs_store::svn_import::tests::{imported, subversion};
      let (id, _) = subversion(&made).await;
      let res = imported(id, dump).await.0.map(|loaded| loaded.youngest);
      (id, res)
    },
    IMPORT_PATIENCE,
  );
  (repo_id, loaded.expect("dump imports cleanly"))
}

/// R1 Blocker 2 red-first test (part 2, server pressure hold): Do set a shard admission pressure
/// hold (`admittable == 0`) on `LISTENER` before running a live `svn://` checkout of a multi-file
/// repository. Expect: `SVN_PARALLEL_WIRE_FILES == 0` (pressure hold falls back to bounded piece
/// streaming instead of overriding `max_bytes == 0` with uncharged multi-MiB whole-file buffers),
/// and the checkout still delivers the exact serial oracle wire stream with zero leaked cache bytes.
#[test]
fn r1_b2_pressure_hold_avoids_parallel_whole_file_batching_and_streams_cleanly() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b2-hold-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, rich_parity_dump(16));
  assert_eq!(youngest, 1);

  let prev_hold = crate::daemon::observe_at(&daemon, LISTENER, |state| {
    let hold = state.store.budget.hold();
    let room = state.store.budget.admittable();
    state.store.budget.set_hold(hold.saturating_add(room));
    assert_eq!(state.store.budget.admittable(), 0);
    hold
  });

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let mut signed = sign_in(port, &greeting, &url);
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write checkout report");
  let (live_wire, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "pressure-held checkout must reach close-edit");
  signed
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack close-edit");
  let ack = read_items(&mut signed.stream, 1);
  assert_eq!(ack, "( success ( ) ) ");

  let parallel_files = svn_counter_total(&daemon, super::SVN_PARALLEL_WIRE_FILES);
  crate::daemon::observe_at(&daemon, LISTENER, move |state| {
    state.store.budget.set_hold(prev_hold);
  });

  assert_eq!(
    parallel_files, 0,
    "under pressure hold (admittable == 0), batch_limits_in must not bypass max_bytes == 0 with whole-file batching"
  );
  let trivial_auth = b"( success ( ( ) 0: ) ) ( success ( ( ) 0: ) ) ";
  assert!(live_wire.starts_with(trivial_auth));
  let serial_wire = serial_checkout_wire_oracle(&daemon, repo_id);
  assert_eq!(
    &live_wire[trivial_auth.len()..],
    serial_wire.as_slice(),
    "pressure-held checkout wire must equal serial oracle byte-for-byte"
  );
  let (pinned, cached, inflight, _) = svn_piece_memory_totals(&daemon);
  assert_eq!((pinned, cached, inflight), (0, 0, 0));
}

/// Builds a 1-revision dump containing `/trunk/public.txt` and `/trunk/secret/vault.txt`.
fn secret_policy_dump() -> Vec<u8> {
  let r0_props = b"K 8\nsvn:date\nV 27\n2026-12-09T00:00:00.000000Z\nPROPS-END\n";
  let r1_props =
    b"K 10\nsvn:author\nV 5\nalice\nK 8\nsvn:date\nV 27\n2026-12-09T00:00:01.000000Z\nPROPS-END\n";
  let pub_body = b"PUBLIC-PAYLOAD-R1-B3\n";
  let sec_body = b"TOP-SECRET-BYTES-R1-B3\n";
  let mut dump = Vec::new();
  let _ = write!(
    &mut dump,
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000001303\n\n\
     Revision-number: 0\n\
     Prop-content-length: {}\n\
     Content-length: {}\n\n",
    r0_props.len(),
    r0_props.len()
  );
  dump.extend_from_slice(r0_props);
  let _ = write!(
    &mut dump,
    "\nRevision-number: 1\n\
     Prop-content-length: {}\n\
     Content-length: {}\n\n",
    r1_props.len(),
    r1_props.len()
  );
  dump.extend_from_slice(r1_props);
  let _ = write!(
    &mut dump,
    "\nNode-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/secret\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/public.txt\nNode-kind: file\nNode-action: add\n\
     Text-content-length: {}\nContent-length: {}\n\n",
    pub_body.len(),
    pub_body.len()
  );
  dump.extend_from_slice(pub_body);
  let _ = write!(
    &mut dump,
    "\n\nNode-path: trunk/secret/vault.txt\nNode-kind: file\nNode-action: add\n\
     Text-content-length: {}\nContent-length: {}\n\n",
    sec_body.len(),
    sec_body.len()
  );
  dump.extend_from_slice(sec_body);
  dump.extend_from_slice(b"\n\n");
  dump
}

/// Applies a policy denying Read on `/` for `repository` on `partition`.
fn set_full_deny_policy(daemon: &crate::daemon::Daemon, partition: usize, repository: &str) {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};

  let repo_name = repository.to_owned();
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::SetRepositoryPolicy {
        repository: repo_name,
        read: 0,
        rules: vec![PolicyRule {
          names: PolicyNames::Paths,
          pattern: "/".to_owned(),
          right: PolicyRight::Read,
          effect: PolicyEffect::Deny,
          who: PolicyWho::Anyone,
        }],
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  });
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// Helper for `r1_b3`: sends `update` + `set-path`, awaits trivial auth, invokes `mutate_policy`,
/// then sends `finish-report`.
fn send_report_across_policy_change(
  port: u16,
  greeting: &[u8],
  url: &str,
  mutate_policy: impl FnOnce(),
) -> SignedIn {
  let mut signed = sign_in(port, greeting, url);
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) ",
    )
    .expect("send update + set-path");
  let update_auth = read_items(&mut signed.stream, 1);
  assert_eq!(update_auth, "( success ( ( ) 0: ) ) ");
  mutate_policy();
  signed
    .stream
    .write_all(b"( finish-report ( ) ) ")
    .expect("send finish-report");
  signed
}

/// R1 Blocker 3 red-first test (`A-947` live policy re-validation): Do open an authenticated
/// `svn://` session, send `update` + `set-path`, then mutate policy via `SetRepositoryPolicy`
/// BEFORE sending `finish-report`: (a) deny `/trunk/secret`, and (b) revoke `/` entirely. Expect:
/// (a) never streams `TOP-SECRET-BYTES-R1-B3` (emits `absent-dir` for `secret`), and (b) aborts
/// cleanly with `abort-edit` + `170001` (`SVN_ERR_RA_NOT_AUTHORIZED`) and streams zero file bytes.
#[test]
fn r1_b3_mid_report_policy_revocation_enforced_before_streaming() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b3-authz-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, secret_policy_dump());
  assert_eq!(youngest, 1);

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");

  // Case (a): deny `/trunk/secret` between `set-path` and `finish-report`.
  let mut signed_a = send_report_across_policy_change(port, &greeting, &url, || {
    set_read_deny_policy(&daemon, LISTENER, &name, "/trunk/secret");
  });
  let (wire_a, whole_a) = read_answer(&mut signed_a.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole_a, "case (a) must reach close-edit");
  let wire_a_str = String::from_utf8_lossy(&wire_a);
  assert!(
    !wire_a_str.contains("TOP-SECRET-BYTES-R1-B3"),
    "mid-report policy deny on /trunk/secret must not leak secret file bytes: {wire_a_str}"
  );
  assert!(
    wire_a_str.contains("absent-dir") && wire_a_str.contains("PUBLIC-PAYLOAD-R1-B3"),
    "case (a) must emit absent-dir for secret and still send public.txt: {wire_a_str}"
  );

  // Case (b): revoke `/` completely between `set-path` and `finish-report`.
  let name_b = name_on("svn-r1-b3-full-", LISTENER);
  let (_, youngest_b) = import_dump_on(&daemon, LISTENER, &name_b, secret_policy_dump());
  assert_eq!(youngest_b, 1);
  let url_b = format!("svn://127.0.0.1:{port}/{name_b}/trunk");
  let mut signed_b = send_report_across_policy_change(port, &greeting, &url_b, || {
    set_full_deny_policy(&daemon, LISTENER, &name_b);
  });
  let (wire_b, saw_abort) = read_answer(&mut signed_b.stream, (b"( abort-edit ( ) ) ", 1), b") ) ");
  let wire_b_str = String::from_utf8_lossy(&wire_b);
  assert!(
    saw_abort,
    "revoking / mid-report must emit abort-edit instead of streaming: {wire_b_str}"
  );
  assert!(
    !wire_b_str.contains("PUBLIC-PAYLOAD-R1-B3") && !wire_b_str.contains("TOP-SECRET-BYTES-R1-B3"),
    "revoking / mid-report must never stream file contents: {wire_b_str}"
  );
  signed_b
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack abort-edit");
  let failure = read_items(&mut signed_b.stream, 1);
  assert!(
    failure.contains("( failure ( ( 170001 "),
    "revoking / mid-report must fail with E170001 SVN_ERR_RA_NOT_AUTHORIZED, got: {failure}"
  );
}

/// Builds a 1-revision dump with `/branchA/only_a.txt` and `/branchB/only_b.txt`.
fn two_branch_dump() -> Vec<u8> {
  let r0_props = b"K 8\nsvn:date\nV 27\n2026-12-09T00:00:00.000000Z\nPROPS-END\n";
  let r1_props =
    b"K 10\nsvn:author\nV 5\nalice\nK 8\nsvn:date\nV 27\n2026-12-09T00:00:01.000000Z\nPROPS-END\n";
  let body_a = b"FROM-BRANCH-A-R1-B4\n";
  let body_b = b"FROM-BRANCH-B-R1-B4\n";
  let mut dump = Vec::new();
  let _ = write!(
    &mut dump,
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000001304\n\n\
     Revision-number: 0\n\
     Prop-content-length: {}\n\
     Content-length: {}\n\n",
    r0_props.len(),
    r0_props.len()
  );
  dump.extend_from_slice(r0_props);
  let _ = write!(
    &mut dump,
    "\nRevision-number: 1\n\
     Prop-content-length: {}\n\
     Content-length: {}\n\n",
    r1_props.len(),
    r1_props.len()
  );
  dump.extend_from_slice(r1_props);
  let _ = write!(
    &mut dump,
    "\nNode-path: branchA\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: branchB\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: branchA/only_a.txt\nNode-kind: file\nNode-action: add\n\
     Text-content-length: {}\nContent-length: {}\n\n",
    body_a.len(),
    body_a.len()
  );
  dump.extend_from_slice(body_a);
  let _ = write!(
    &mut dump,
    "\n\nNode-path: branchB/only_b.txt\nNode-kind: file\nNode-action: add\n\
     Text-content-length: {}\nContent-length: {}\n\n",
    body_b.len(),
    body_b.len()
  );
  dump.extend_from_slice(body_b);
  dump.extend_from_slice(b"\n\n");
  dump
}

/// Runs a checkout update on `stream`, acks `close-edit`, and returns the captured wire string.
fn checkout_and_ack(stream: &mut ClientStream) -> String {
  stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write update report");
  let (wire, whole) = read_answer(stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "update must reach close-edit");
  stream
    .write_all(b"( success ( ) ) ")
    .expect("ack close-edit");
  let ack = read_items(stream, 1);
  assert_eq!(ack, "( success ( ) ) ");
  String::from_utf8_lossy(&wire).into_owned()
}

/// R1 Blocker 4 red-first test (canonical `Connection::base_path` across pipelined `reparent`):
/// Do open an authenticated `svn://` session on `/branchA`, pipeline
/// (a) `get-latest-rev` + `reparent(/branchB)` in one TCP write,
/// (b) `reparent(/branchB)` + `get-latest-rev` in one TCP write, and
/// (c) `reparent(/branchB)` + `reparent(/branchA)` in one TCP write,
/// followed by `update` after each. Expect: every `update` serves the exact canonical reparented
/// branch (`FROM-BRANCH-B-R1-B4` or `FROM-BRANCH-A-R1-B4`), never a stale shadow path.
#[test]
fn r1_b4_pipelined_reparent_updates_canonical_base_path() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b4-reparent-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, two_branch_dump());
  assert_eq!(youngest, 1);

  let greeting = slates_greeting();
  let url_a = format!("svn://127.0.0.1:{port}/{name}/branchA");
  let url_b = format!("svn://127.0.0.1:{port}/{name}/branchB");
  let reparent_a = format!("( reparent ( {} ) ) ", string_item(&url_a));
  let reparent_b = format!("( reparent ( {} ) ) ", string_item(&url_b));

  // Case (a): `( get-latest-rev ( ) ) ( reparent ( <branchB> ) ) ` in one TCP write.
  let mut s_a = sign_in(port, &greeting, &url_a);
  let cmd_a = format!("( get-latest-rev ( ) ) {reparent_b}");
  let replies_a = asked(&mut s_a.stream, cmd_a.as_bytes(), 4);
  assert!(
    replies_a.ends_with("( success ( ) ) "),
    "case (a) replies: {replies_a}"
  );
  let wire_a = checkout_and_ack(&mut s_a.stream);
  assert!(
    wire_a.contains("FROM-BRANCH-B-R1-B4") && !wire_a.contains("FROM-BRANCH-A-R1-B4"),
    "pipelined get-latest-rev + reparent(branchB) must serve branchB: {wire_a}"
  );

  // Case (b): `( reparent ( <branchB> ) ) ( get-latest-rev ( ) ) ` in one TCP write.
  let mut s_b = sign_in(port, &greeting, &url_a);
  let cmd_b = format!("{reparent_b}( get-latest-rev ( ) ) ");
  let replies_b = asked(&mut s_b.stream, cmd_b.as_bytes(), 4);
  assert!(
    replies_b.contains("( success ( 1 ) ) "),
    "case (b) replies: {replies_b}"
  );
  let wire_b = checkout_and_ack(&mut s_b.stream);
  assert!(
    wire_b.contains("FROM-BRANCH-B-R1-B4") && !wire_b.contains("FROM-BRANCH-A-R1-B4"),
    "pipelined reparent(branchB) + get-latest-rev must serve branchB: {wire_b}"
  );

  // Case (c): `( reparent ( <branchB> ) ) ( reparent ( <branchA> ) ) ` in one TCP write.
  let cmd_c = format!("{reparent_b}{reparent_a}");
  let replies_c = asked(&mut s_b.stream, cmd_c.as_bytes(), 4);
  assert!(
    replies_c.ends_with("( success ( ) ) "),
    "case (c) replies: {replies_c}"
  );
  let wire_c = checkout_and_ack(&mut s_b.stream);
  assert!(
    wire_c.contains("FROM-BRANCH-A-R1-B4") && !wire_c.contains("FROM-BRANCH-B-R1-B4"),
    "pipelined reparent(branchB) + reparent(branchA) must serve branchA: {wire_c}"
  );
}

/// R1 Blocker 5 red-first test (typed `E160004` on store loss during parallel `update`): Do import
/// a 2-revision repository where r1's file text is non-HEAD (stored on `vcs_disk`), detach
/// `state.vcs_disk = None` on the owner shard so fetching r1 fails, and check out r1 over `svn://`.
/// Expect: server sends typed `( failure ( ( 160004 ` (`SVN_ERR_FS_CORRUPT`) before closing TCP,
/// NEVER a silent TCP drop.
#[test]
fn r1_b5_store_loss_during_parallel_update_emits_typed_e160004() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b5-corrupt-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, authz_subtree_dump(1, 4, 256));
  assert_eq!(youngest, 2);

  // Detach the changeset store handle on LISTENER so r1 non-HEAD text fetch fails deterministically.
  let saved_disk = crate::daemon::observe_at(&daemon, LISTENER, |state| state.vcs_disk.take());

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let mut signed = sign_in(port, &greeting, &url);
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write r1 checkout");
  let (abort_wire, saw_abort) =
    read_answer(&mut signed.stream, (b"( abort-edit ( ) ) ", 1), b") ) ");
  assert!(
    saw_abort,
    "missing/unfetchable store during parallel update must send abort-edit first: {:?}",
    String::from_utf8_lossy(&abort_wire)
  );
  signed
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack abort-edit");
  let mut response = Vec::new();
  signed
    .stream
    .read_to_end(&mut response)
    .expect("clean EOF after E160004");
  crate::daemon::observe_at(&daemon, LISTENER, move |state| {
    state.vcs_disk = saved_disk;
  });
  let text_resp = String::from_utf8_lossy(&response);
  assert!(
    text_resp.contains("( failure ( ( 160004 "),
    "missing/unfetchable store during parallel update must emit typed E160004 instead of silent drop: {text_resp:?}"
  );

  // Also verify SvnHold generation isolation: freeing the live store while `SvnHold` is active
  // still allows `load_batch_texts` to read resident texts from the held generation cleanly.
  let hold_name = name_on("svn-r1-b5-hold-", LISTENER);
  let (hold_repo_id, _) = import_dump_on(&daemon, LISTENER, &hold_name, secret_policy_dump());
  let held_bytes = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let (hold, id, size) = crate::state::with_state(|state| {
        let hold = crate::vcs_store::svn_view::hold_in(state, hold_repo_id).expect("hold");
        let (id, size) = crate::vcs_store::svn_view::lend_held_in(state, &hold, |lent| {
          let node = lent
            .index
            .node("/trunk/public.txt", 1)
            .expect("node")
            .expect("exists");
          let text = node.text().expect("file text");
          (text.identity, text.size)
        })
        .expect("lent held");
        // Free the repository's live store while `hold` keeps the old generation alive.
        crate::vcs_store::free(state, hold_repo_id);
        assert!(
          state.vcs_stores.subversion_records(hold_repo_id).is_none(),
          "live store must be freed while hold stays active"
        );
        (hold, id, size)
      })
      .expect("on shard");
      let mut prefetch = None;
      let loaded = crate::vcs_store::svn_texts::load_batch_texts(
        hold_repo_id,
        Some(&hold),
        &[(id, size)],
        &mut prefetch,
      )
      .await;
      let bytes = loaded
        .ok()
        .and_then(|(mut map, _lease)| map.remove(&id))
        .unwrap_or_default();
      drop(hold);
      bytes
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(
    held_bytes, b"PUBLIC-PAYLOAD-R1-B3\n",
    "load_batch_texts must read through SvnHold generation even after live store is freed"
  );
}

/// R1 Blocker 6 red-first test (`L1_SVN_LOCATE` DoS resistance): Do warm a legitimate repository
/// in `L1_SVN_LOCATE` on `LISTENER`, spray 32 unique large nonexistent URLs through
/// `cache::locate_cached`, and re-query the legitimate repository. Expect: the legitimate entry is
/// NOT evicted (`SVN_L1_LOCATE_HITS` increments on the very next lookup), proving `Location::Nowhere`
/// is never cached in `L1_SVN_LOCATE`.
#[test]
fn r1_b6_locate_cache_rejects_nowhere_and_preserves_warm_legitimate_entry() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b6-legit-", OTHER);
  create_svn(&daemon, OTHER, &name);

  let legit_url = format!("svn://127.0.0.1:{port}/{name}");
  let legit_found =
    slates_svn::find::find_repository(legit_url.as_bytes()).expect("valid legit url");

  let (hits_before_spray, hits_after_spray, hits_after_recheck) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let first = super::cache::locate_cached(&legit_found).await;
      assert!(matches!(first, super::Location::Found(_)));
      let warm = super::cache::locate_cached(&legit_found).await;
      assert!(matches!(warm, super::Location::Found(_)));
      let before = crate::state::with_state(|s| {
        s.refusals
          .get(super::SVN_L1_LOCATE_HITS)
          .copied()
          .unwrap_or(0)
      })
      .unwrap_or(0);
      assert!(before >= 1, "legit entry must be warm in L1_SVN_LOCATE");

      let padding = "x".repeat(2048);
      for idx in 0..32usize {
        let fake_url = format!("svn://127.0.0.1:{port}/nonexistent-{idx:04}/{padding}");
        let fake_found = slates_svn::find::find_repository(fake_url.as_bytes()).expect("fake url");
        // Query each nonexistent URL twice: caching Location::Nowhere would hit L1 on the 2nd call.
        let loc1 = super::cache::locate_cached(&fake_found).await;
        let loc2 = super::cache::locate_cached(&fake_found).await;
        assert!(matches!(loc1, super::Location::Nowhere));
        assert!(matches!(loc2, super::Location::Nowhere));
      }
      let after_spray = crate::state::with_state(|s| {
        s.refusals
          .get(super::SVN_L1_LOCATE_HITS)
          .copied()
          .unwrap_or(0)
      })
      .unwrap_or(0);

      let recheck = super::cache::locate_cached(&legit_found).await;
      assert!(matches!(recheck, super::Location::Found(_)));
      let after_recheck = crate::state::with_state(|s| {
        s.refusals
          .get(super::SVN_L1_LOCATE_HITS)
          .copied()
          .unwrap_or(0)
      })
      .unwrap_or(0);
      (before, after_spray, after_recheck)
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(
    hits_after_spray, hits_before_spray,
    "nonexistent URL spray must never produce L1_SVN_LOCATE hits"
  );
  assert_eq!(
    hits_after_recheck,
    hits_before_spray + 1,
    "nonexistent URL spray must not evict warm legitimate entry from L1_SVN_LOCATE"
  );

  // Spray 128 unique 16 KiB subpaths under the existing repository and assert L1_SVN_LOCATE heap
  // bytes remain strictly within the shard's derived byte cap (zero 250 KiB Vec<u8> key bloat).
  let subpath_url_prefix = format!("svn://127.0.0.1:{port}/{name}");
  let (entries_after, bytes_after, byte_cap) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let big_tail = "a".repeat(16 * 1024);
      for idx in 0..128usize {
        let url = format!("{subpath_url_prefix}/sub-{idx:04}/{big_tail}");
        let found = slates_svn::find::find_repository(url.as_bytes()).expect("subpath url");
        let loc = super::cache::locate_cached(&found).await;
        assert!(matches!(loc, super::Location::Found(_)));
      }
      let (entries, bytes) = super::cache::locate_cache_stats();
      let cap = crate::state::with_state(|s| s.config.region.total_bytes()).unwrap_or(0);
      (entries, bytes, cap)
    },
    IMPORT_PATIENCE,
  );
  assert!(
    bytes_after <= byte_cap && bytes_after < 128 * 1024,
    "fixed 32-byte digest keys must prevent subpath key amplification: entries={entries_after}, bytes={bytes_after}, cap={byte_cap}"
  );
}

/// R1 Blocker 7 red-first test (paced linear `drive_client_reporter`): Do send a single pipelined
/// `update` report containing 1,500 `delete-path` items in one TCP buffer to a live `svn://`
/// listener. Expect: the report succeeds and `drive_client_reporter` yields cooperatively under
/// A-783 pacing (`YIELD_WAIT_NS > 0`) instead of holding the shard continuously in an unyielded
/// `Vec::drain` loop.
#[test]
fn r1_b7_large_pipelined_report_runs_linear_and_yields_cooperatively() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b7-report-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, secret_policy_dump());
  assert_eq!(youngest, 1);

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let mut signed = sign_in(port, &greeting, &url);

  let yield_before = svn_counter_total(&daemon, super::YIELD_WAIT_NS);
  let mut report = String::from(
    "( update ( ( 1 ) 0: true unknown false false ) ) \
     ( set-path ( 0: 1 false ( ) infinity ) ) ",
  );
  for idx in 0..1_500usize {
    let path = format!("p{idx:04}.txt");
    report.push_str(&format!("( delete-path ( {} ) ) ", string_item(&path)));
  }
  report.push_str("( finish-report ( ) ) ");

  // Spawn a detached cooperative task on LISTENER so `others_waiting()` is true while the large
  // pipelined report drains, exercising A-783 quantum yielding deterministically (zero `Arc`).
  static STOP_SPINNER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
  STOP_SPINNER.store(false, Ordering::SeqCst);
  crate::daemon::observe_at(&daemon, LISTENER, |_| {
    if let Ok(task) = slates_rt::futures::spawn(async {
      while !STOP_SPINNER.load(Ordering::Relaxed) {
        slates_rt::futures::yield_now().await;
      }
    }) {
      let _ = slates_rt::futures::detach(task);
    }
  });

  signed
    .stream
    .write_all(report.as_bytes())
    .expect("write large pipelined report");
  let (_wire, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  STOP_SPINNER.store(true, Ordering::SeqCst);
  assert!(whole, "large pipelined report must complete to close-edit");
  signed
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("ack close-edit");
  let ack = read_items(&mut signed.stream, 1);
  assert_eq!(ack, "( success ( ) ) ");

  let yield_after = svn_counter_total(&daemon, super::YIELD_WAIT_NS);
  assert!(
    yield_after > yield_before,
    "1,500-item pipelined report with waiting sibling task must yield cooperatively under A-783 pacing (yield_wait_ns before={yield_before}, after={yield_after})"
  );
}

/// R1 Blocker 8 red-first test (deferred loopback buffer reservation & probed cap respect): Do
/// (a) connect an unauthenticated loopback TCP socket to `svn://` and read the greeting without
/// authenticating, asserting `LOOPBACK_BUF_BYTES` is NOT populated pre-auth; and (b) test
/// `answer_pacing` when `LOOPBACK_BUF_BYTES` holds a smaller probed OS cap than `large_class_bytes`,
/// expecting `answer_pacing` to respect the probed cap and return `copy_slice` when unprobed (`0`).
#[test]
fn r1_b8_pre_auth_socket_skips_loopback_reserve_and_respects_probed_cap() {
  // Pure cfg-free decision logic: respect probed cap and stay at copy_slice when unprobed (`0`).
  assert_eq!(super::loopback_flush_bytes(262_144, 65_536), 262_144);
  assert_eq!(super::loopback_flush_bytes(0, 65_536), 65_536);
  assert_eq!(super::loopback_flush_bytes(32_768, 65_536), 65_536);

  #[cfg(not(target_os = "linux"))]
  {
    let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    let port = daemon.vcs_svn_port().expect("the listener started");
    enrolled(&daemon);
    let name = name_on("svn-r1-b8-auth-", LISTENER);
    create_svn(&daemon, LISTENER, &name);
    let greeting = slates_greeting();

    // Clear shard thread-local probe cache before connecting so this test is isolated.
    for shard in 0..usize::from(SHARDS) {
      crate::daemon::observe_at(&daemon, shard, |_| {
        super::LOOPBACK_BUF_BYTES.with(|c| c.set(0));
      });
    }

    // Open an unauthenticated idle socket and read only the server greeting.
    let mut pre_auth = ClientStream::connect(("127.0.0.1", port)).expect("connect pre-auth");
    pre_auth
      .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
      .expect("timeout");
    let greeted = read_up_to(&mut pre_auth, greeting.len());
    assert_eq!(text(&greeted), text(&greeting));

    let max_pre_auth_probed = (0..usize::from(SHARDS))
      .map(|shard| {
        crate::daemon::observe_at(&daemon, shard, |_| {
          super::LOOPBACK_BUF_BYTES.with(|c| c.get())
        })
      })
      .max()
      .unwrap_or(0);
    let pre_auth_reserved = svn_counter_total(&daemon, super::SVN_LOOPBACK_BUFFERS_RESERVED);
    drop(pre_auth);
    assert_eq!(
      max_pre_auth_probed, 0,
      "pre-auth idle loopback socket must not call reserve_loopback_buffers before authentication"
    );
    assert_eq!(pre_auth_reserved, 0);

    // Authenticating over loopback must reserve buffers post-auth (non-vacuity).
    let url = format!("svn://127.0.0.1:{port}/{name}");
    let mut authed = sign_in(port, &greeting, &url);
    let _ = asked(&mut authed.stream, b"( get-latest-rev ( ) ) ", 2);
    let post_auth_reserved = svn_counter_total(&daemon, super::SVN_LOOPBACK_BUFFERS_RESERVED);
    assert!(
      post_auth_reserved >= 1,
      "authenticated loopback connection must reserve buffers post-auth"
    );

    // Verify answer_pacing delegates to `loopback_flush_bytes` using the probed cap.
    let (flush_bytes, expected_flush) = crate::test_store::run_at(
      &daemon,
      LISTENER,
      || async move {
        let copy_slice = crate::state::with_state(|state| {
          usize::try_from(state.config.copy_slice_bytes())
            .unwrap_or(1)
            .max(1)
        })
        .expect("on shard");
        let probed = copy_slice.saturating_add(4096);
        let prev = super::LOOPBACK_BUF_BYTES.with(|c| c.replace(probed));
        let (flush, _, _) = super::answer_pacing(copy_slice, true);
        super::LOOPBACK_BUF_BYTES.with(|c| c.set(prev));
        (flush, super::loopback_flush_bytes(probed, copy_slice))
      },
      IMPORT_PATIENCE,
    );
    assert_eq!(
      flush_bytes, expected_flush,
      "answer_pacing must match loopback_flush_bytes(probed, copy_slice)"
    );
  }
}

/// R1 Blocker 9 red-first test (canonical `exchange.rs` client-answer decoding): Do send
/// `( failure ( ( 4294967295 8:msg\0tail 3:f.c 1 5:extra ) ) ) ` as the client's response to
/// `close-edit` on a live parallel `update`. Expect: server echoes `abort-edit` + canonical
/// `exchange.rs` failure with 32-bit sign-extended `apr_status_t` (`18446744073709551615`),
/// NUL-truncated `"msg"`, and trailing `5:extra` accepted (NOT `"Malformed network data"`).
#[test]
fn r1_b9_client_answer_decoding_matches_canonical_exchange() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r1-b9-answer-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, secret_policy_dump());
  assert_eq!(youngest, 1);

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let mut signed = sign_in(port, &greeting, &url);
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write update");
  let (_wire, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  assert!(whole, "update must reach close-edit");

  // Client responds with 32-bit -1 (4294967295), embedded NUL in msg, and forward-compat extra item.
  signed
    .stream
    .write_all(b"( failure ( ( 4294967295 8:msg\0tail 3:f.c 1 5:extra ) ) ) ")
    .expect("write client failure answer");
  let reply = read_items(&mut signed.stream, 2);
  assert!(
    reply.contains("( abort-edit ( ) ) ")
      && reply.contains("( failure ( ( 18446744073709551615 3:msg 3:f.c 1 ) ) ) "),
    "parallel update must decode client failure identically to exchange.rs (sign-extended -1, NUL-truncated, trailing extra accepted), got: {reply}"
  );

  // Verify canonical bounds match `serve::COMMAND_DEPTH` (5), `report::LONGEST_WORD` (24),
  // and `report::PARSED_ITEM_BYTES` (`size_of::<Value<'static>>()`).
  let item_bytes = 64 * 1024usize;
  let cmd = slates_svn::serve::command_bounds(item_bytes);
  let ans = slates_svn::report::exchange::answer_bounds(item_bytes);
  assert_eq!(cmd.depth, slates_svn::serve::COMMAND_DEPTH);
  assert_eq!(cmd.word_bytes, slates_svn::report::LONGEST_WORD);
  assert_eq!(
    cmd.nodes,
    item_bytes / slates_svn::report::PARSED_ITEM_BYTES
  );
  assert_eq!(ans.depth, slates_svn::report::exchange::ANSWER_DEPTH);
  assert_eq!(ans.word_bytes, slates_svn::report::LONGEST_WORD);
  assert_eq!(
    ans.nodes,
    item_bytes / slates_svn::report::PARSED_ITEM_BYTES
  );
}

/// R1 Polish behavioral test: Do warm `L1_SVN_CRAM` with (a) a consumer-bound token, then revoke
/// that consumer via `Op::ConsumerRevoked`, and (b) a token with a finite `expires_ns` boundary,
/// then verify `expires_ns` boundary eviction (`now >= expires_ns`). Expect: both revocations and
/// expiry boundaries immediately reject on the very next CRAM-MD5 resolution with zero grace window.
#[test]
fn r1_polish_cram_revoke_consumer_and_expiry_boundary_evict_l1() {
  use slates_db::Op;
  use slates_db::catalog::ConsumerRecord;
  use slates_vfs::clock::Clock;

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let consumer_id: u64 = 777;
  let consumer_part = usize::from(crate::verbs::owner_of_consumer(consumer_id));
  let consumer_token: &[u8] = b"slates-r1-polish-consumer-token";
  let consumer_tok_id = crate::credentials::token_id(consumer_token);
  let consumer_tok_part = usize::from(crate::credentials::owner_of(
    &consumer_tok_id,
    usize::from(SHARDS),
  ));

  // Enroll active consumer on its owner partition.
  crate::daemon::observe_at(&daemon, consumer_part, move |state| {
    let now = state.clock.monotonic_ns();
    state
      .db
      .mutate(
        &mut state.segment,
        &Op::ConsumerEnrolled {
          record: ConsumerRecord {
            consumer: consumer_id,
            account: OWNER,
            secret: [0x5Au8; 32],
            revoked: false,
            write: None,
            write_version: 0,
          },
        },
        now,
      )
      .expect("enroll consumer");
  });
  // Enroll token bound to `Principal::Consumer`.
  let consumer_principal = slates_ipc::protocol::Principal::Consumer {
    host: 0,
    consumer: consumer_id,
    account: OWNER,
  };
  let consumer_material = CredentialMaterial::HttpToken {
    id: consumer_tok_id,
    cram_md5_contexts: crate::credentials::cram_md5_contexts(consumer_token),
  };
  let enrolled_reply = crate::daemon::observe_at(&daemon, consumer_tok_part, move |state| {
    let proof = crate::credentials::enroll_proof(
      &state.issuer_secret,
      &consumer_principal,
      &consumer_material,
      None,
    );
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::EnrollCredential {
        principal: consumer_principal,
        material: consumer_material,
        expires_ns: None,
        proof,
      },
    )
  });
  assert_eq!(
    enrolled_reply,
    ReplyBody::CredentialEnrolled {
      id: consumer_tok_id
    }
  );

  let user_hex: Vec<u8> = consumer_tok_id
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect::<String>()
    .into_bytes();

  // Warm `L1_SVN_CRAM` on LISTENER (2nd call must hit L1).
  let hits_before = svn_counter_total(&daemon, super::SVN_L1_CRAM_HITS);
  let user_warm = user_hex.clone();
  crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      assert!(super::cache::resolve_cram_md5_key(&user_warm).await.is_ok());
      assert!(super::cache::resolve_cram_md5_key(&user_warm).await.is_ok());
    },
    IMPORT_PATIENCE,
  );
  assert!(
    svn_counter_total(&daemon, super::SVN_L1_CRAM_HITS) > hits_before,
    "non-vacuity: consumer token must hit L1_SVN_CRAM before revocation"
  );

  // Revoke consumer on its owner partition -> immediate 0-ns invalidation on LISTENER!
  crate::daemon::observe_at(&daemon, consumer_part, move |state| {
    let now = state.clock.monotonic_ns();
    state
      .db
      .mutate(
        &mut state.segment,
        &Op::ConsumerRevoked {
          consumer: consumer_id,
        },
        now,
      )
      .expect("revoke consumer");
  });
  let after_revoke = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move { super::cache::resolve_cram_md5_key(&user_hex).await.err() },
    IMPORT_PATIENCE,
  );
  assert_eq!(
    after_revoke,
    Some(crate::credentials::Unkeyed::Revoked),
    "RevokeConsumer must invalidate L1_SVN_CRAM immediately with zero grace window"
  );

  // Expiry boundary check: enroll a token expiring at `now_ns + 40ms`, warm L1, then wait past
  // `expires_ns` and assert immediate eviction with `Unkeyed::Expired`.
  let exp_token: &[u8] = b"slates-r1-polish-expiring-token";
  let exp_id = crate::credentials::token_id(exp_token);
  let exp_part = usize::from(crate::credentials::owner_of(&exp_id, usize::from(SHARDS)));
  let now_ns = crate::daemon::observe_at(&daemon, LISTENER, |state| {
    u64::try_from(state.clock.wall_ns()).unwrap_or(0)
  });
  let expires_ns = now_ns.saturating_add(40_000_000);
  let exp_material = CredentialMaterial::HttpToken {
    id: exp_id,
    cram_md5_contexts: crate::credentials::cram_md5_contexts(exp_token),
  };
  let exp_reply = crate::daemon::observe_at(&daemon, exp_part, move |state| {
    let p = slates_ipc::protocol::Principal::Uid {
      host: 0,
      uid: OWNER,
    };
    let proof =
      crate::credentials::enroll_proof(&state.issuer_secret, &p, &exp_material, Some(expires_ns));
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::EnrollCredential {
        principal: p,
        material: exp_material,
        expires_ns: Some(expires_ns),
        proof,
      },
    )
  });
  assert_eq!(exp_reply, ReplyBody::CredentialEnrolled { id: exp_id });
  let exp_user: Vec<u8> = exp_id
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect::<String>()
    .into_bytes();
  let exp_user_warm = exp_user.clone();
  crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      assert!(
        super::cache::resolve_cram_md5_key(&exp_user_warm)
          .await
          .is_ok()
      );
      assert!(
        super::cache::resolve_cram_md5_key(&exp_user_warm)
          .await
          .is_ok()
      );
    },
    IMPORT_PATIENCE,
  );
  // Wait cooperatively on the shard until wall clock passes `expires_ns`, then assert L1 evicts.
  let after_expiry = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      loop {
        let cur =
          crate::state::with_state(|state| u64::try_from(state.clock.wall_ns()).unwrap_or(0))
            .unwrap_or(0);
        if cur >= expires_ns {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      super::cache::resolve_cram_md5_key(&exp_user).await.err()
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(
    after_expiry,
    Some(crate::credentials::Unkeyed::Expired),
    "reaching expires_ns boundary must evict cached L1_SVN_CRAM entry immediately"
  );
}

/// Asserts `location` is `Location::Found` matching `(expected_name, expected_depth)`.
fn assert_located_as(location: super::Location, expected_name: &str, expected_depth: usize) {
  match location {
    super::Location::Found(loc) => {
      assert_eq!(loc.name, expected_name);
      assert_eq!(loc.depth, expected_depth);
    }
    other => {
      panic!("expected Location::Found({expected_name:?}, depth={expected_depth}), got {other:?}")
    }
  }
}

/// Dispatches `DestroyRepository` on `partition` and asserts `ReplyBody::Destroyed`.
fn destroy_svn(daemon: &crate::daemon::Daemon, partition: usize, repository: &str) {
  let name = repository.to_owned();
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::DestroyRepository { repository: name },
    )
  });
  assert_eq!(reply, ReplyBody::Destroyed);
}

/// R1 Polish behavioral test: Do warm `L1_SVN_LOCATE` for (a) `parent/child` (initially matching
/// `parent` at depth 1) and then create nested repo `parent/child`, and (b) `ephemeral` and then
/// destroy it via `DestroyRepository`. Expect: both mutations immediately invalidate `L1_SVN_LOCATE`
/// with zero grace window (`parent/child` resolves to depth 2; `ephemeral` resolves to `Nowhere`).
#[test]
fn r1_polish_locate_destroy_and_nested_repo_create_invalidate_l1() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  let parent = name_on("svn-r1-parent-", OTHER);
  create_svn(&daemon, OTHER, &parent);
  let nested = format!("{parent}/child");
  let nested_part = usize::from(crate::verbs::owner_of_name(&nested, usize::from(SHARDS)));

  let nested_url = format!("svn://127.0.0.1:{port}/{nested}");
  let nested_found = slates_svn::find::find_repository(nested_url.as_bytes()).expect("nested url");

  let nf1 = nested_found.clone();
  let before_nested = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let _ = super::cache::locate_cached(&nf1).await;
      super::cache::locate_cached(&nf1).await
    },
    IMPORT_PATIENCE,
  );
  assert_located_as(before_nested, &parent, 1);

  create_svn(&daemon, nested_part, &nested);
  let nf2 = nested_found.clone();
  let after_nested = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move { super::cache::locate_cached(&nf2).await },
    IMPORT_PATIENCE,
  );
  assert_located_as(after_nested, &nested, 2);

  destroy_svn(&daemon, nested_part, &nested);
  destroy_svn(&daemon, OTHER, &parent);
  let after_destroy = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move { super::cache::locate_cached(&nested_found).await },
    IMPORT_PATIENCE,
  );
  assert!(
    matches!(after_destroy, super::Location::Nowhere),
    "DestroyRepository must immediately invalidate L1_SVN_LOCATE with zero grace window, got {after_destroy:?}"
  );
}

/// R2 P1-2 red-first test (transient `ShardBudget` depletion must NOT emit false `E160004`):
/// Do import a 2-revision repository with non-HEAD r1 texts on `vcs_disk`, deplete `ShardBudget`
/// on `LISTENER` to `admittable() == 0` right before calling `load_batch_texts`, and also run a
/// live `svn://` checkout of r1 while `ShardBudget` is held at `admittable() == 0`. Expect:
/// transient budget pressure degrades cleanly to bounded piecewise streaming and delivers a full
/// valid checkout (`close-edit` + `( success ( ) ) `), NEVER false `E160004` (`SVN_ERR_FS_CORRUPT`).
#[test]
fn r2_p1_2_transient_budget_exhaustion_streams_cleanly_without_false_e160004() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r2-p1-2-budget-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, authz_subtree_dump(1, 4, 256));
  assert_eq!(youngest, 2);

  // Case (a): run a full live checkout of non-HEAD r1 while `ShardBudget` is held at 0 admittable
  // room, verifying transient pressure degrades cleanly to piecewise streaming without E160004.
  let saved_hold = crate::daemon::observe_at(&daemon, LISTENER, |state| {
    let prev = state.store.budget.hold();
    let room = state.store.budget.admittable();
    state.store.budget.set_hold(prev.saturating_add(room));
    assert_eq!(state.store.budget.admittable(), 0);
    prev
  });

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let mut signed = sign_in(port, &greeting, &url);
  signed
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write r1 checkout under budget pressure");
  let (wire, whole) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  let wire_str = String::from_utf8_lossy(&wire);

  // Case (b): simulate the exact mid-batch pressure race by tightening `ShardBudget` to 0
  // admittable room right before calling `load_batch_texts` directly on LISTENER, verifying it
  // returns typed `LoadBatchError::Budget` rather than `StoreMissing` (false E160004).
  crate::daemon::observe_at(&daemon, LISTENER, move |state| {
    state.store.budget.set_hold(saved_hold);
  });
  let load_err = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let (hold, id, size, prev_hold) = crate::state::with_state(|state| {
        let hold = crate::vcs_store::svn_view::hold_in(state, repo_id).expect("hold");
        let (id, size) = crate::vcs_store::svn_view::lend_held_in(state, &hold, |lent| {
          let node = lent
            .index
            .node("/trunk/a.txt", 1)
            .expect("node")
            .expect("exists");
          let text = node.text().expect("text");
          (text.identity, text.size)
        })
        .expect("lent held");
        let prev = state.store.budget.hold();
        let room = state.store.budget.admittable();
        state.store.budget.set_hold(prev.saturating_add(room));
        assert_eq!(state.store.budget.admittable(), 0);
        (hold, id, size, prev)
      })
      .expect("on shard");
      let mut prefetch = None;
      let res = crate::vcs_store::svn_texts::load_batch_texts(
        repo_id,
        Some(&hold),
        &[(id, size)],
        &mut prefetch,
      )
      .await;
      let _ = crate::state::with_state(|state| {
        state.store.budget.set_hold(prev_hold);
      });
      drop(hold);
      res.err()
    },
    IMPORT_PATIENCE,
  );
  assert!(
    whole && !wire_str.contains("160004"),
    "checkout under budget pressure must complete cleanly without E160004: {wire_str}"
  );
  assert_eq!(
    load_err,
    Some(crate::vcs_store::svn_texts::LoadBatchError::Budget),
    "load_batch_texts under transient ShardBudget pressure must return typed Budget, never StoreMissing/E160004"
  );
}

/// Builds a 1-revision dump with `/trunk` (readable), `/trunk/dir_secret` (carrying a custom
/// directory property and an oversized file), and `/vault/vault_secret.txt` (linked from
/// `trunk/linked` via `link-path`).
fn raw_and_link_path_authz_dump() -> Vec<u8> {
  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let r0_props = format!(
    "{}PROPS-END\n",
    prop("svn:date", "2026-12-09T00:00:00.000000Z")
  );
  let r1_props = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:01.000000Z")
  );
  let dir_props = format!(
    "{}PROPS-END\n",
    prop("secret:dirprop", "SECRET-DIR-PROP-R2")
  );
  let big_body = vec![b'B'; 128 * 1024];
  let vault_body = b"VAULT-LINK-PATH-SECRET-R2\n";
  let pub_body = b"TRUNK-PUBLIC-R2\n";
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000002101\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0_props}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1_props}\n\
     Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/dir_secret\nNode-kind: dir\nNode-action: add\n\
     Prop-content-length: {2}\nContent-length: {2}\n\n{dir_props}\n\
     Node-path: vault\nNode-kind: dir\nNode-action: add\n\n",
    r0_props.len(),
    r1_props.len(),
    dir_props.len()
  )
  .into_bytes();
  let mut push_file = |path: &str, body: &[u8]| {
    let hdr = format!(
      "Node-path: {path}\nNode-kind: file\nNode-action: add\n\
       Text-content-length: {0}\nContent-length: {0}\n\n",
      body.len()
    );
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(body);
    dump.extend_from_slice(b"\n\n");
  };
  push_file("trunk/public.txt", pub_body);
  push_file("trunk/dir_secret/big.bin", &big_body);
  push_file("vault/vault_secret.txt", vault_body);
  dump
}

/// R2 P1-1 & P3-3 behavioral test (`verify_batch_still_readable` over `BatchOp::Raw` and
/// `link-path` canonical `target_path`, plus `peek_update_command` trailing forward-compat items):
/// Do collect real `CollectedWireBatch`es for (a) a `BatchOp::Raw` directory property + oversized
/// file under `/trunk/dir_secret`, and (b) a `link-path` subtree linking editor path `"linked"`
/// to canonical `"/vault"`. Then mutate live policy via `SetRepositoryPolicy` revoking
/// `/trunk/dir_secret` (case a) and `/vault` while keeping `/trunk` + `/trunk/linked` readable
/// (case b). Expect: `verify_batch_still_readable` rejects BOTH (a) and (b), an empty-path `Raw`
/// fails closed, and `peek_update_command` accepts trailing extra items matching `serve::command_of`.
#[test]
fn r2_p1_1_live_policy_revocation_blocks_raw_and_link_path_mid_stream() {
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::{BatchOp, CollectedWireBatch, RaSvnDriveEncoder};
  use slates_svn::report::drive::{Drive, Sources as DriveSources};
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::serve::{Connection, Limits};
  use slates_svn::svndiff::{Compression, Version};

  // P3-3: `peek_update_command` must accept trailing extra items matching `serve::command_of`.
  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let extra_update = b"( update ( ( 1 ) 0: true unknown false false ) ( extra ) ) ";
  assert!(
    super::batch_update::peek_update_command(extra_update, limits).is_some(),
    "peek_update_command must accept trailing extra items like serve::command_of"
  );

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r2-p1-1-authz-", LISTENER);
  let (repo_id, youngest) =
    import_dump_on(&daemon, LISTENER, &name, raw_and_link_path_authz_dump());
  assert_eq!(youngest, 1);

  let caps = ClientCapabilities {
    svndiff1: false,
    accepts_svndiff2: false,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Zero, Compression::Stored);

  // Collect Case (a) [`BatchOp::Raw` with `/trunk/dir_secret` dir prop + oversized `big.bin`]
  // and Case (b) [`link-path` `"linked"` -> `"/vault"` producing `BatchOp::File` with
  // `editor_path = "linked/vault_secret.txt"`, `target_path = "/vault/vault_secret.txt"`] while
  // policy allows full read.
  let name_collect = name.clone();
  let (raw_still_ok, link_still_ok, unscoped_still_ok) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};

      let mut out = Vec::new();
      let mut make_conv = || {
        out.clear();
        let mut conn = Connection::new(limits, &mut out).expect("conn");
        let root_url = format!("svn://127.0.0.1/{name_collect}");
        let open_wire = format!(
          "( 2 ( edit-pipeline svndiff1 absent-entries depth mergeinfo log-revprops ) {}:{} ) ",
          root_url.len(),
          root_url
        );
        let budget = slates_svn::report::exchange::Budget {
          room: limits.item_bytes,
          steps: limits.most_open,
          quantum: None,
        };
        let turn = conn
          .receive(
            None::<&slates_svn::serve::Sources<'_, crate::vcs_store::svn_texts::SvnView<'_>>>,
            open_wire.as_bytes(),
            &mut out,
            budget,
          )
          .expect("open handshake");
        assert!(matches!(turn, slates_svn::serve::Turn::Opened { .. }));
        let repo_meta = slates_svn::handshake::Repository {
          uuid: b"00000000-0000-4000-8000-000000002101",
          root_url: root_url.as_bytes(),
          realm: b"00000000-0000-4000-8000-000000002101",
          mergeinfo: true,
          anonymous: false,
          tunnel_user: Some(b"owner"),
          cram_md5: false,
        };
        assert_eq!(
          conn.open(&repo_meta, &mut out),
          Ok(slates_svn::handshake::Access::Asked)
        );
        let turn = conn
          .receive(
            None::<&slates_svn::serve::Sources<'_, crate::vcs_store::svn_texts::SvnView<'_>>>,
            b"( EXTERNAL ( 0: ) ) ",
            &mut out,
            budget,
          )
          .expect("establish session");
        assert!(matches!(turn, slates_svn::serve::Turn::Established { .. }));
        let opened = super::Opened {
          id: repo_id,
          name: name_collect.clone(),
          texts: slates_svn::commit::drive::HeldTexts::default(),
        };
        let principal = owner();
        let mut stamp = None;
        let _ = super::sync_session_rules(&mut conn, &opened, &principal, &mut stamp);
        assert!(
          conn.read_rules().is_some(),
          "non-vacuity: established session must hold active policy read rules"
        );
        super::Conversation {
          connection: conn,
          input: Vec::new(),
          limits,
          bound_ns: 0,
          is_loopback: true,
          buffers_reserved: false,
          opened: Some(opened),
          principal: Some(principal),
          rules_stamp: stamp,
          commits: 0,
          held: None,
          fetched: None,
          brought: crate::vcs_store::svn_view::BroughtBases::default(),
        }
      };
      let mut conv_raw = make_conv();
      let mut conv_link = make_conv();
      let initial_version = match conv_raw.rules_stamp.as_ref() {
        Some(super::RulesStamp::Live { policy_version, .. }) => Some(*policy_version),
        _ => None,
      };
      let rules = conv_raw.connection.read_rules().cloned();

      // Collect Case (a): small `max_bytes = 32 KiB` forces 128 KiB `dir_secret/big.bin` AND
      // `dir_secret`'s `change-dir-prop` into `BatchOp::Raw`!
      let report_raw = Report {
        kind: RequestKind::Update,
        anchor: "/trunk".to_owned(),
        operand: String::new(),
        target_path: "/trunk".to_owned(),
        target_revision: 1,
        source_revision: 1,
        requested_depth: Depth::Infinity,
        text_deltas: true,
        send_copyfrom_args: false,
        ignore_ancestry: false,
        is_switch: false,
        target_info: PathInfo {
          path: String::new(),
          revision: Some(1),
          depth: Depth::Infinity,
          start_empty: true,
          lock_token: None,
          link_path: None,
        },
        paths: Vec::new(),
      };
      let mut drive_raw = Drive::new(report_raw, b"00000000-0000-4000-8000-000000002101")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut enc_raw = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
      let (raw_authz, link_authz, enc_raw, enc_link) = crate::state::with_state(|state| {
        let mut raw_secret_batch: Option<CollectedWireBatch> = None;
        crate::vcs_store::svn_view::lend_in(state, repo_id, |lent| {
          let sources = DriveSources {
            index: lent.index,
            repository: lent.repository,
            locks: lent.locks,
            now: lent.now,
            rules: rules.as_ref(),
          };
          loop {
            let batch = drive_raw
              .collect_wire_batch(&mut enc_raw, &sources, (16, 32 * 1024), || false)
              .expect("collect raw");
            if batch
              .raw_target_paths
              .iter()
              .any(|p| p.starts_with("/trunk/dir_secret"))
            {
              raw_secret_batch = Some(batch);
              break;
            }
            if batch.closed_edit || batch.aborted.is_some() {
              break;
            }
          }
        })
        .expect("lent raw");
        let mut raw_secret_batch =
          raw_secret_batch.expect("non-vacuity: must collect BatchOp::Raw for /trunk/dir_secret");
        assert!(
          raw_secret_batch
            .ops
            .iter()
            .any(|op| matches!(op, BatchOp::Raw(_))),
          "non-vacuity: dir_secret batch must contain BatchOp::Raw"
        );
        let raw_authz = super::batch_update::BatchAuthzPaths::take_from(&mut raw_secret_batch);

        // Collect Case (b): `link-path` mapping `"linked"` -> `"/vault"` under anchor `"/trunk"`.
        let report_link = Report {
          kind: RequestKind::Update,
          anchor: "/trunk".to_owned(),
          operand: String::new(),
          target_path: "/trunk".to_owned(),
          target_revision: 1,
          source_revision: 1,
          requested_depth: Depth::Infinity,
          text_deltas: true,
          send_copyfrom_args: false,
          ignore_ancestry: false,
          is_switch: false,
          target_info: PathInfo {
            path: String::new(),
            revision: Some(1),
            depth: Depth::Infinity,
            start_empty: false,
            lock_token: None,
            link_path: None,
          },
          paths: vec![PathInfo {
            path: "linked".to_owned(),
            revision: Some(1),
            depth: Depth::Infinity,
            start_empty: true,
            lock_token: None,
            link_path: Some("/vault".to_owned()),
          }],
        };
        let mut drive_link = Drive::new(report_link, b"00000000-0000-4000-8000-000000002101")
          .with_encoding(encoding.0, encoding.1)
          .with_direct_updates(true);
        let mut enc_link = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
        let mut link_file_batch: Option<CollectedWireBatch> = None;
        crate::vcs_store::svn_view::lend_in(state, repo_id, |lent| {
          let sources = DriveSources {
            index: lent.index,
            repository: lent.repository,
            locks: lent.locks,
            now: lent.now,
            rules: rules.as_ref(),
          };
          loop {
            let batch = drive_link
              .collect_wire_batch(&mut enc_link, &sources, (16, 256 * 1024), || false)
              .expect("collect link-path");
            if batch.ops.iter().any(|op| {
              matches!(
                op,
                BatchOp::File(spec)
                  if spec.editor_path == "linked/vault_secret.txt"
                    && spec.target_path == "/vault/vault_secret.txt"
              )
            }) {
              link_file_batch = Some(batch);
              break;
            }
            if batch.closed_edit || batch.aborted.is_some() {
              break;
            }
          }
        })
        .expect("lent link");
        let mut link_file_batch = link_file_batch
          .expect("non-vacuity: must collect BatchOp::File for link-path /vault/vault_secret.txt");
        let link_authz = super::batch_update::BatchAuthzPaths::take_from(&mut link_file_batch);
        (raw_authz, link_authz, enc_raw, enc_link)
      })
      .expect("on shard");

      let initial_v = initial_version.expect("non-vacuity: initial live policy version");
      let mut prefetch = None;
      assert!(
        super::batch_update::verify_batch_still_readable(
          &mut conv_raw,
          ("/trunk", initial_version),
          &enc_raw,
          &raw_authz,
          &mut prefetch,
        ),
        "non-vacuity: BatchOp::Raw must pass live authz before policy revocation"
      );
      assert!(
        super::batch_update::verify_batch_still_readable(
          &mut conv_link,
          ("/trunk", initial_version),
          &enc_link,
          &link_authz,
          &mut prefetch,
        ),
        "non-vacuity: link-path BatchOp::File must pass live authz before policy revocation"
      );

      let deny_path = |expected: u64, denied: &str| {
        let repo = name_collect.clone();
        let pat = denied.to_owned();
        let reply = crate::state::with_state(|state| {
          crate::verbs::dispatch(
            state,
            1,
            &owner(),
            RequestBody::SetRepositoryPolicy {
              repository: repo,
              read: expected,
              rules: vec![
                PolicyRule {
                  names: PolicyNames::Paths,
                  pattern: "/".to_owned(),
                  right: PolicyRight::Read,
                  effect: PolicyEffect::Allow,
                  who: PolicyWho::Anyone,
                },
                PolicyRule {
                  names: PolicyNames::Paths,
                  pattern: pat,
                  right: PolicyRight::Read,
                  effect: PolicyEffect::Deny,
                  who: PolicyWho::Anyone,
                },
              ],
              hooks: Vec::new(),
              hooks_env: Vec::new(),
              signers: Vec::new(),
              hg_publishing: true,
            },
          )
        })
        .expect("on shard");
        assert_eq!(reply, ReplyBody::Acknowledged);
      };

      // Mutate live policy: deny `/trunk/dir_secret` (leaving `/trunk` readable) -> Case (a) MUST fail!
      deny_path(initial_v, "/trunk/dir_secret");
      let raw_ok = super::batch_update::verify_batch_still_readable(
        &mut conv_raw,
        ("/trunk", initial_version),
        &enc_raw,
        &raw_authz,
        &mut prefetch,
      );

      // Mutate live policy: deny `/vault` (leaving `/trunk` and `/trunk/linked` readable) -> Case (b) MUST fail!
      deny_path(initial_v + 1, "/vault");
      let link_ok = super::batch_update::verify_batch_still_readable(
        &mut conv_link,
        ("/trunk", initial_version),
        &enc_link,
        &link_authz,
        &mut prefetch,
      );

      // Fail-closed test: a `BatchOp::Raw` lacking verified canonical `raw_target_paths` MUST fail!
      let mut unscoped_batch = CollectedWireBatch {
        ops: vec![BatchOp::Raw(b"( change-dir-prop ( ) ) ".to_vec())],
        file_count: 0,
        text_bytes: 0,
        raw_bytes: 24,
        prop_bytes: 0,
        raw_target_paths: Vec::new(),
        waiting: None,
        closed_edit: false,
        aborted: None,
        has_answer_checked_call: true,
      };
      let unscoped_authz = super::batch_update::BatchAuthzPaths::take_from(&mut unscoped_batch);
      let unscoped_ok = super::batch_update::verify_batch_still_readable(
        &mut conv_link,
        ("/trunk", initial_version),
        &enc_link,
        &unscoped_authz,
        &mut prefetch,
      );
      (raw_ok, link_ok, unscoped_ok)
    },
    IMPORT_PATIENCE,
  );
  assert!(
    !raw_still_ok,
    "revoking /trunk/dir_secret mid-stream must block BatchOp::Raw dir-prop/oversized-file batch"
  );
  assert!(
    !link_still_ok,
    "revoking canonical /vault mid-stream must block link-path BatchOp::File even though /trunk/linked stays readable"
  );
  assert!(
    !unscoped_still_ok,
    "BatchOp::Raw lacking verified canonical raw_target_paths must fail closed"
  );
}

/// R2 P2-5 red-first test (clean `( abort-edit ( ) ) ` handshake + `close_write()` on store loss
/// mid-edit for BOTH batch `update` and non-batch `switch`): Do detach `state.vcs_disk = None` on
/// `LISTENER` for a 2-revision repo whose r1 texts live on `vcs_disk`, then run (a) batched
/// `update` and (b) non-batched `switch` to r1. Expect for BOTH: server sends `( abort-edit ( ) ) `
/// FIRST (never blasting `( failure` ahead of the client's reply and never omitting `abort-edit`),
/// waits for the client's `( success ( ) ) ` edit reply, THEN sends typed
/// `( failure ( ( 160004 ... ) ) ) `, and closes cleanly via `close_write()` (clean EOF, no RST).
#[test]
fn r2_p2_5_store_loss_mid_edit_handshakes_abort_edit_and_delivers_clean_e160004() {
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r2-p2-5-abort-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, authz_subtree_dump(1, 4, 256));
  assert_eq!(youngest, 2);

  let saved_disk = crate::daemon::observe_at(&daemon, LISTENER, |state| state.vcs_disk.take());
  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");

  // Case (a): batched `update` hitting store loss mid-edit.
  let mut s_batch = sign_in(port, &greeting, &url);
  s_batch
    .stream
    .write_all(
      b"( update ( ( 1 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 true ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write batch update");
  let (wire_a, saw_abort_a) =
    read_answer(&mut s_batch.stream, (b"( abort-edit ( ) ) ", 1), b") ) ");
  let wire_a_str = String::from_utf8_lossy(&wire_a);
  assert!(
    saw_abort_a,
    "batch update store loss must send ( abort-edit ( ) ) , got: {wire_a_str:?}"
  );
  assert!(
    !wire_a_str.contains("( failure"),
    "batch update must wait for client edit reply before sending ( failure ( ( 160004 ... ) ) ) (RST hazard!), got: {wire_a_str:?}"
  );
  s_batch
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("client edit reply to batch abort-edit");
  let mut tail_a = Vec::new();
  s_batch
    .stream
    .read_to_end(&mut tail_a)
    .expect("clean EOF after E160004 (no TCP RST)");
  let tail_a_str = String::from_utf8_lossy(&tail_a);
  assert!(
    tail_a_str.contains("( failure ( ( 160004 "),
    "batch update must deliver E160004 after client edit reply, got: {tail_a_str:?}"
  );

  // Case (b): non-batched `switch` hitting `vcs_svn::fetch_piece` store loss mid-edit.
  let mut s_nonbatch = sign_in(port, &greeting, &url);
  let switch_cmd = format!(
    "( switch ( ( 1 ) 0: true {} unknown false false ) ) \
     ( set-path ( 0: 2 true ( ) infinity ) ) \
     ( finish-report ( ) ) ",
    string_item(&url)
  );
  s_nonbatch
    .stream
    .write_all(switch_cmd.as_bytes())
    .expect("write non-batch switch");
  let (wire_b, saw_abort_b) =
    read_answer(&mut s_nonbatch.stream, (b"( abort-edit ( ) ) ", 1), b") ) ");
  let wire_b_str = String::from_utf8_lossy(&wire_b);
  assert!(
    saw_abort_b,
    "non-batch switch store loss mid-edit must send ( abort-edit ( ) ) , got: {wire_b_str:?}"
  );
  assert!(
    !wire_b_str.contains("( failure"),
    "non-batch switch must wait for client edit reply before sending E160004, got: {wire_b_str:?}"
  );
  s_nonbatch
    .stream
    .write_all(b"( success ( ) ) ")
    .expect("client edit reply to non-batch abort-edit");
  let mut tail_b = Vec::new();
  s_nonbatch
    .stream
    .read_to_end(&mut tail_b)
    .expect("clean EOF after non-batch E160004 (no TCP RST)");
  let tail_b_str = String::from_utf8_lossy(&tail_b);
  assert!(
    tail_b_str.contains("( failure ( ( 160004 "),
    "non-batch switch must deliver E160004 after client edit reply, got: {tail_b_str:?}"
  );

  crate::daemon::observe_at(&daemon, LISTENER, move |state| {
    state.vcs_disk = saved_disk;
  });
}

/// Builds a 2-revision dump for R3 Blocker 2: r1 adds `/trunk/{pub.txt,secret_del.txt,secret_rep.txt}`
/// and `/vault/secret.txt`; r2 modifies `/trunk/pub.txt`, deletes `/trunk/secret_del.txt`, replaces
/// `/trunk/secret_rep.txt` with a directory, and deletes `/vault/secret.txt`.
fn r3_b2_delete_authz_dump() -> Vec<u8> {
  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let r0 = format!(
    "{}PROPS-END\n",
    prop("svn:date", "2026-12-09T00:00:00.000000Z")
  );
  let r1 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:01.000000Z")
  );
  let r2 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:02.000000Z")
  );
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000003002\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n\
     Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: vault\nNode-kind: dir\nNode-action: add\n\n",
    r0.len(),
    r1.len()
  )
  .into_bytes();
  let push_file = |dump: &mut Vec<u8>, path: &str, action: &str, body: &[u8]| {
    let hdr = format!(
      "Node-path: {path}\nNode-kind: file\nNode-action: {action}\n\
       Text-content-length: {0}\nContent-length: {0}\n\n",
      body.len()
    );
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(body);
    dump.extend_from_slice(b"\n\n");
  };
  push_file(&mut dump, "trunk/pub.txt", "add", b"PUB-V1\n");
  push_file(&mut dump, "trunk/secret_del.txt", "add", b"SECRET-DEL-V1\n");
  push_file(&mut dump, "trunk/secret_rep.txt", "add", b"SECRET-REP-V1\n");
  push_file(&mut dump, "vault/secret.txt", "add", b"VAULT-SECRET-V1\n");
  dump.extend_from_slice(
    format!(
      "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n{r2}\n\
       Node-path: trunk/secret_del.txt\nNode-action: delete\n\n\
       Node-path: trunk/secret_rep.txt\nNode-action: delete\n\n\
       Node-path: trunk/secret_rep.txt\nNode-kind: dir\nNode-action: add\n\n\
       Node-path: vault/secret.txt\nNode-action: delete\n\n",
      r2.len()
    )
    .as_bytes(),
  );
  push_file(&mut dump, "trunk/pub.txt", "change", b"PUB-V2\n");
  dump
}

/// Applies explicit path-policy rules at `expected_version` on `partition`.
fn set_path_policy_rules(
  daemon: &crate::daemon::Daemon,
  partition: usize,
  repository: &str,
  expected_version: u64,
  rules: Vec<slates_ipc::protocol::PolicyRule>,
) {
  let repo = repository.to_owned();
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::SetRepositoryPolicy {
        repository: repo,
        read: expected_version,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  });
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// R3 Blocker 2 red-first live server test: Do deny `/trunk/secret_del.txt` and
/// `/trunk/secret_rep.txt` BEFORE starting an `svn://` r1->r2 update while `ShardBudget` is held
/// at `admittable() == 0` (pressure hold -> piecewise fallback). Expect: update completes cleanly
/// with `( close-edit ( ) ) ` and ZERO spurious `E170001`.
#[test]
fn r3_b2_live_predenied_delete_succeeds_under_pressure_hold() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  let port = daemon.vcs_svn_port().expect("the listener started");
  enrolled(&daemon);
  let name = name_on("svn-r3-b2-predenied-", LISTENER);
  let (_, youngest) = import_dump_on(&daemon, LISTENER, &name, r3_b2_delete_authz_dump());
  assert_eq!(youngest, 2);
  let rule = |pattern: &str, effect| PolicyRule {
    names: PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right: PolicyRight::Read,
    effect,
    who: PolicyWho::Anyone,
  };
  set_path_policy_rules(
    &daemon,
    LISTENER,
    &name,
    0,
    vec![
      rule("/", PolicyEffect::Allow),
      rule("/trunk/secret_del.txt", PolicyEffect::Deny),
      rule("/trunk/secret_rep.txt", PolicyEffect::Deny),
    ],
  );
  let saved_hold = crate::daemon::observe_at(&daemon, LISTENER, |state| {
    let prev = state.store.budget.hold();
    let room = state.store.budget.admittable();
    state.store.budget.set_hold(prev.saturating_add(room));
    assert_eq!(state.store.budget.admittable(), 0);
    prev
  });

  let greeting = slates_greeting();
  let url = format!("svn://127.0.0.1:{port}/{name}/trunk");
  let mut signed = sign_in(port, &greeting, &url);
  signed
    .stream
    .write_all(
      b"( update ( ( 2 ) 0: true unknown false false ) ) \
        ( set-path ( 0: 1 false ( ) infinity ) ) \
        ( finish-report ( ) ) ",
    )
    .expect("write r1->r2 update");
  let (wire, saw_close) = read_answer(&mut signed.stream, (b"( close-edit ( ) ) ", 1), b") ) ");
  crate::daemon::observe_at(&daemon, LISTENER, move |state| {
    state.store.budget.set_hold(saved_hold);
  });
  let wire_str = String::from_utf8_lossy(&wire);
  assert!(
    saw_close && !wire_str.contains("abort-edit") && !wire_str.contains("170001"),
    "pre-denied deleted/replaced paths under pressure hold must NOT emit spurious E170001: {wire_str}"
  );
  assert!(
    wire_str.contains("PUB-V2"),
    "readable /trunk/pub.txt update must still stream: {wire_str}"
  );
}

/// Builds an established on-shard [`super::Conversation`] with active live policy rules.
fn make_shard_conversation(
  repo_id: slates_db::catalog::RepositoryId,
  name: &str,
  uuid: &[u8],
  limits: slates_svn::serve::Limits,
) -> super::Conversation {
  let mut out = Vec::new();
  let mut conn = slates_svn::serve::Connection::new(limits, &mut out).expect("conn");
  let root_url = format!("svn://127.0.0.1/{name}");
  let open_wire = format!(
    "( 2 ( edit-pipeline svndiff1 absent-entries depth mergeinfo log-revprops ) {}:{} ) ",
    root_url.len(),
    root_url
  );
  let budget = slates_svn::report::exchange::Budget {
    room: limits.item_bytes,
    steps: limits.most_open,
    quantum: None,
  };
  let turn = conn
    .receive(
      None::<&slates_svn::serve::Sources<'_, crate::vcs_store::svn_texts::SvnView<'_>>>,
      open_wire.as_bytes(),
      &mut out,
      budget,
    )
    .expect("open handshake");
  assert!(matches!(turn, slates_svn::serve::Turn::Opened { .. }));
  let repo_meta = slates_svn::handshake::Repository {
    uuid,
    root_url: root_url.as_bytes(),
    realm: uuid,
    mergeinfo: true,
    anonymous: false,
    tunnel_user: Some(b"owner"),
    cram_md5: false,
  };
  assert_eq!(
    conn.open(&repo_meta, &mut out),
    Ok(slates_svn::handshake::Access::Asked)
  );
  let turn = conn
    .receive(
      None::<&slates_svn::serve::Sources<'_, crate::vcs_store::svn_texts::SvnView<'_>>>,
      b"( EXTERNAL ( 0: ) ) ",
      &mut out,
      budget,
    )
    .expect("establish session");
  assert!(matches!(turn, slates_svn::serve::Turn::Established { .. }));
  let opened = super::Opened {
    id: repo_id,
    name: name.to_owned(),
    texts: slates_svn::commit::drive::HeldTexts::default(),
  };
  let principal = owner();
  let mut stamp = None;
  let _ = super::sync_session_rules(&mut conn, &opened, &principal, &mut stamp);
  super::Conversation {
    connection: conn,
    input: Vec::new(),
    limits,
    bound_ns: 0,
    is_loopback: true,
    buffers_reserved: false,
    opened: Some(opened),
    principal: Some(principal),
    rules_stamp: stamp,
    commits: 0,
    held: None,
    fetched: None,
    brought: crate::vcs_store::svn_view::BroughtBases::default(),
  }
}

/// Opens a connected `(server, client)` loopback `slates_rt::tcp::TcpStream` pair on the current
/// shard.
async fn open_shard_loopback_pair() -> (slates_rt::tcp::TcpStream, slates_rt::tcp::TcpStream) {
  let listener =
    slates_rt::tcp::TcpListener::bind_shared(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), 8)
      .expect("bind loopback");
  let port = listener.local_addr().expect("addr").port();
  let client_fut = slates_rt::tcp::TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
  let client = client_fut.await.expect("connect loopback");
  let server = listener.accept().await.expect("accept loopback");
  (server, client)
}

/// Applies `rules` on the current shard at `expected_version`.
fn dispatch_policy_on_shard(
  repo: &str,
  expected_version: u64,
  rules: Vec<slates_ipc::protocol::PolicyRule>,
) {
  let reply = crate::state::with_state(|state| {
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::SetRepositoryPolicy {
        repository: repo.to_owned(),
        read: expected_version,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    )
  })
  .expect("on shard");
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// Helper: constructs a `PolicyRule` for path reads.
fn path_read_rule(
  pattern: &str,
  effect: slates_ipc::protocol::PolicyEffect,
) -> slates_ipc::protocol::PolicyRule {
  slates_ipc::protocol::PolicyRule {
    names: slates_ipc::protocol::PolicyNames::Paths,
    pattern: pattern.to_owned(),
    right: slates_ipc::protocol::PolicyRight::Read,
    effect,
    who: slates_ipc::protocol::PolicyWho::Anyone,
  }
}

/// Builds a 2-revision dump for R3 Blocker 1: `/trunk/secret/aaa_first.bin` (40 KiB, unchanged
/// in r2 -> RAM), `/trunk/secret/bbb_sub/b.bin` (40 KiB, modified in r2 -> r1 on `vcs_disk`), and
/// `/trunk/secret/zzz_leaked_child.txt` (40 KiB, r1).
fn r3_b1_open_parent_dump() -> Vec<u8> {
  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let r0 = format!(
    "{}PROPS-END\n",
    prop("svn:date", "2026-12-09T00:00:00.000000Z")
  );
  let r1 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:01.000000Z")
  );
  let r2 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:02.000000Z")
  );
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000003001\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n\
     Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/secret\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/secret/bbb_sub\nNode-kind: dir\nNode-action: add\n\n",
    r0.len(),
    r1.len()
  )
  .into_bytes();
  let push_file = |dump: &mut Vec<u8>, path: &str, action: &str, body: &[u8]| {
    let hdr = format!(
      "Node-path: {path}\nNode-kind: file\nNode-action: {action}\n\
       Text-content-length: {0}\nContent-length: {0}\n\n",
      body.len()
    );
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(body);
    dump.extend_from_slice(b"\n\n");
  };
  let body_a = vec![b'A'; 40 * 1024];
  let body_b1 = vec![b'B'; 40 * 1024];
  let body_b2 = vec![b'C'; 40 * 1024];
  let body_z = vec![b'Z'; 40 * 1024];
  push_file(&mut dump, "trunk/secret/aaa_first.bin", "add", &body_a);
  push_file(&mut dump, "trunk/secret/bbb_sub/b.bin", "add", &body_b1);
  push_file(
    &mut dump,
    "trunk/secret/zzz_leaked_child.txt",
    "add",
    &body_z,
  );
  dump.extend_from_slice(
    format!(
      "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n{r2}\n",
      r2.len()
    )
    .as_bytes(),
  );
  push_file(&mut dump, "trunk/secret/bbb_sub/b.bin", "change", &body_b2);
  dump
}

/// R3 Blocker 1 red-first test (mid-batch open-parent revocation during `process_batch_ops`):
/// Do open `/trunk/secret` on `Drive` + `RaSvnDriveEncoder` (Batch 1), then run `stream_batches`
/// so Batch 2 collects `/trunk/secret/bbb_sub/b.bin` (on `vcs_disk`) while `/trunk/secret` stays
/// open and `/trunk/secret/zzz_leaked_child.txt` remains queued. While Batch 2 awaits
/// `load_batch_texts`, mutate policy to v2 denying `/trunk/secret` while keeping `/trunk` and
/// `/trunk/secret/bbb_sub` readable. Expect: `stream_batches` aborts with `E170001` and leaks
/// ZERO `zzz_leaked_child.txt` filenames.
#[test]
fn r3_b1_mid_batch_open_parent_revocation_aborts_without_leaking_children() {
  use slates_ipc::protocol::PolicyEffect;
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::drive::{Drive, Sources as DriveSources};
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::serve::Limits;
  use slates_svn::svndiff::{Compression, Version};

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r3-b1-open-parent-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, r3_b1_open_parent_dump());
  assert_eq!(youngest, 2);

  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let caps = ClientCapabilities {
    svndiff1: false,
    accepts_svndiff2: false,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Zero, Compression::Stored);
  let name_run = name.clone();
  let (outcome, wire_bytes) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let mut conv = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003001",
        limits,
      );
      conv.held =
        crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id))
          .flatten();
      let report = Report {
        kind: RequestKind::Update,
        anchor: "/trunk".to_owned(),
        operand: String::new(),
        target_path: "/trunk".to_owned(),
        target_revision: 1,
        source_revision: 1,
        requested_depth: Depth::Infinity,
        text_deltas: true,
        send_copyfrom_args: false,
        ignore_ancestry: false,
        is_switch: false,
        target_info: PathInfo {
          path: String::new(),
          revision: Some(1),
          depth: Depth::Infinity,
          start_empty: true,
          lock_token: None,
          link_path: None,
        },
        paths: Vec::new(),
      };
      let mut drive = Drive::new(report, b"00000000-0000-4000-8000-000000003001")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
      let rules = conv.connection.read_rules().cloned();

      // Advance Batch 1 (`open-root` + `add-dir(secret)` + `aaa_first.bin`) so `encoder` holds
      // `["/trunk", "/trunk/secret"]` open before Batch 2 begins.
      crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_held_in(
          state,
          conv.held.as_ref().expect("hold"),
          |lent| {
            let sources = DriveSources {
              index: lent.index,
              repository: lent.repository,
              locks: lent.locks,
              now: lent.now,
              rules: rules.as_ref(),
            };
            let b1 = drive
              .collect_wire_batch(&mut encoder, &sources, (16, 64 * 1024), || false)
              .expect("collect batch 1");
            assert_eq!(
              b1.file_count, 1,
              "non-vacuity: batch 1 collects aaa_first.bin"
            );
          },
        )
        .expect("lent held");
      })
      .expect("on shard");
      let open_now: Vec<&str> = encoder.open_paths().collect();
      assert_eq!(
        open_now,
        vec!["/trunk", "/trunk/secret", "/trunk/secret/bbb_sub"],
        "non-vacuity: /trunk/secret must be an open parent frame on encoder before batch 2"
      );

      // Tighten `ShardBudget` so `half_batch_cap == 64 KiB` (Batch 2 takes `bbb_sub/b.bin`,
      // Batch 3 would take `zzz_leaked_child.txt`), keeping 128 KiB admittable for normal path.
      let prev_hold = crate::state::with_state(|state| {
        let prev = state.store.budget.hold();
        let room = state.store.budget.admittable();
        let keep = 128 * 1024u64;
        state
          .store
          .budget
          .set_hold(prev.saturating_add(room.saturating_sub(keep)));
        prev
      })
      .expect("on shard");

      let (server, client) = open_shard_loopback_pair().await;
      let (wire_tx, wire_rx) = std::sync::mpsc::sync_channel(1);
      let drain_task = slates_rt::futures::spawn(async move {
        let mut received = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
          match client.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
          }
        }
        let _ = wire_tx.send(received);
      })
      .expect("spawn drain");

      // Spawn a same-shard task that mutates policy on Batch 2's VERY FIRST yield (`load_batch_texts`
      // awaiting `b.bin` from `StoreOwner`): revokes `/trunk/secret` while keeping `/trunk` and
      // `/trunk/secret/bbb_sub` readable!
      let repo_mut = name_run.clone();
      let mutator = slates_rt::futures::spawn(async move {
        dispatch_policy_on_shard(
          &repo_mut,
          0,
          vec![
            path_read_rule("/", PolicyEffect::Allow),
            path_read_rule("/trunk/secret", PolicyEffect::Deny),
            path_read_rule("/trunk/secret/bbb_sub", PolicyEffect::Allow),
          ],
        );
      })
      .expect("spawn mutator");

      let mut out = Vec::new();
      let mut prefetch = None;
      let outcome = super::batch_update::stream_batches(
        &server,
        &mut conv,
        (repo_id, "/trunk", &mut drive, &mut encoder),
        &mut out,
        &mut prefetch,
      )
      .await;
      drop(server);
      let _ = slates_rt::futures::join(mutator).await;
      let _ = slates_rt::futures::join(drain_task).await;
      let wire = wire_rx.recv().expect("received wire bytes");
      let _ = crate::state::with_state(|state| state.store.budget.set_hold(prev_hold));
      (outcome, wire)
    },
    IMPORT_PATIENCE,
  );
  let wire_str = String::from_utf8_lossy(&wire_bytes);
  assert!(
    matches!(
      outcome,
      super::batch_update::DriveOutcome::Aborted(Some(ref failure))
        if failure.code == super::NOT_AUTHORIZED
    ),
    "mid-batch open-parent revocation must abort with E170001, got {outcome:?}; wire={wire_str}"
  );
  assert!(
    !wire_str.contains("zzz_leaked_child"),
    "mid-batch open-parent revocation must leak zero remaining child names: {wire_str}"
  );
}

/// R3 Blocker 1 (piecewise fallback path): Do open `/trunk/secret` on `encoder`, collect Batch 2
/// containing `/trunk/secret/bbb_sub/b.bin` (whose own paths stay readable), mutate policy to v2
/// denying `/trunk/secret` while keeping `/trunk` and `/trunk/secret/bbb_sub` readable, and call
/// `stream_batch_ops_piecewise`. Expect: `ProcessOutcome::PolicyDenied` and ZERO wire bytes sent.
#[test]
fn r3_b1_mid_batch_open_parent_revocation_aborts_on_piecewise_fallback() {
  use slates_ipc::protocol::PolicyEffect;
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::drive::{Drive, Sources as DriveSources};
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::serve::Limits;
  use slates_svn::svndiff::{Compression, Version};

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r3-b1-pw-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, r3_b1_open_parent_dump());
  assert_eq!(youngest, 2);

  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let caps = ClientCapabilities {
    svndiff1: false,
    accepts_svndiff2: false,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Zero, Compression::Stored);
  let name_run = name.clone();
  let (outcome, wire_len) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let mut conv = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003001",
        limits,
      );
      conv.held =
        crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id))
          .flatten();
      let initial_v = match conv.rules_stamp.as_ref() {
        Some(super::RulesStamp::Live { policy_version, .. }) => Some(*policy_version),
        _ => None,
      };
      let report = Report {
        kind: RequestKind::Update,
        anchor: "/trunk".to_owned(),
        operand: String::new(),
        target_path: "/trunk".to_owned(),
        target_revision: 1,
        source_revision: 1,
        requested_depth: Depth::Infinity,
        text_deltas: true,
        send_copyfrom_args: false,
        ignore_ancestry: false,
        is_switch: false,
        target_info: PathInfo {
          path: String::new(),
          revision: Some(1),
          depth: Depth::Infinity,
          start_empty: true,
          lock_token: None,
          link_path: None,
        },
        paths: Vec::new(),
      };
      let mut drive = Drive::new(report, b"00000000-0000-4000-8000-000000003001")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
      let rules = conv.connection.read_rules().cloned();
      let mut batch2 = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_held_in(state, conv.held.as_ref().expect("hold"), |lent| {
          let sources = DriveSources {
            index: lent.index,
            repository: lent.repository,
            locks: lent.locks,
            now: lent.now,
            rules: rules.as_ref(),
          };
          let _b1 = drive
            .collect_wire_batch(&mut encoder, &sources, (16, 64 * 1024), || false)
            .expect("collect batch 1");
          drive
            .collect_wire_batch(&mut encoder, &sources, (16, 64 * 1024), || false)
            .expect("collect batch 2")
        })
        .expect("lent held")
      })
      .expect("on shard");
      assert!(
        encoder.open_paths().any(|p| p == "/trunk/secret"),
        "non-vacuity: /trunk/secret must remain open on encoder"
      );
      dispatch_policy_on_shard(
        &name_run,
        initial_v.expect("initial version"),
        vec![
          path_read_rule("/", PolicyEffect::Allow),
          path_read_rule("/trunk/secret", PolicyEffect::Deny),
          path_read_rule("/trunk/secret/bbb_sub", PolicyEffect::Allow),
        ],
      );
      let authz_paths = super::batch_update::BatchAuthzPaths::take_from(&mut batch2);
      let ops = core::mem::take(&mut batch2.ops);
      let (server, client) = open_shard_loopback_pair().await;
      let (drain_task, wire_rx) = spawn_client_drain(client);
      let mut out = Vec::new();
      let outcome = super::batch_update::stream_batch_ops_piecewise(
        &server,
        &mut conv,
        (repo_id, ("/trunk", initial_v), &encoder, &authz_paths),
        ops,
        &mut out,
      )
      .await;
      drop(server);
      let _ = slates_rt::futures::join(drain_task).await;
      let wire = wire_rx.recv().expect("wire bytes");
      (outcome, wire.len())
    },
    IMPORT_PATIENCE,
  );
  assert_eq!(
    outcome,
    super::batch_update::ProcessOutcome::PolicyDenied,
    "piecewise fallback must reject mid-batch open-parent revocation"
  );
  assert_eq!(
    wire_len, 0,
    "piecewise fallback must write zero bytes when open parent was revoked mid-batch"
  );
}

/// R3 Blocker 2 (unrelated policy bump + deleted `link-path` canonical revocation): Do (a) collect
/// an r1->r2 batch with pre-denied `/trunk/secret_del.txt` + `/trunk/secret_rep.txt`, bump policy
/// version on an unrelated path `/unrelated`, and verify `verify_batch_still_readable` succeeds;
/// and (b) collect a deleted-only `link-path` `"linked"` -> `"/vault/secret.txt"` batch while
/// readable, then revoke `/vault/secret.txt` (keeping `/trunk` and `/trunk/linked` readable) and
/// verify `verify_batch_still_readable` aborts (`false`).
#[test]
fn r3_b2_unrelated_bump_passes_and_deleted_link_path_revocation_aborts() {
  use slates_ipc::protocol::PolicyEffect;
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::drive::{Drive, Sources as DriveSources};
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::serve::Limits;
  use slates_svn::svndiff::{Compression, Version};

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r3-b2-bump-link-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, r3_b2_delete_authz_dump());
  assert_eq!(youngest, 2);

  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let caps = ClientCapabilities {
    svndiff1: false,
    accepts_svndiff2: false,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Zero, Compression::Stored);
  let name_run = name.clone();
  let (unrelated_bump_ok, link_revoke_ok) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      // Part (a): pre-denied deleted/replaced paths survive an unrelated policy version bump.
      dispatch_policy_on_shard(
        &name_run,
        0,
        vec![
          path_read_rule("/", PolicyEffect::Allow),
          path_read_rule("/trunk/secret_del.txt", PolicyEffect::Deny),
          path_read_rule("/trunk/secret_rep.txt", PolicyEffect::Deny),
        ],
      );
      let mut conv_a = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003002",
        limits,
      );
      let report_a = Report {
        kind: RequestKind::Update,
        anchor: "/trunk".to_owned(),
        operand: String::new(),
        target_path: "/trunk".to_owned(),
        target_revision: 2,
        source_revision: 1,
        requested_depth: Depth::Infinity,
        text_deltas: true,
        send_copyfrom_args: false,
        ignore_ancestry: false,
        is_switch: false,
        target_info: PathInfo {
          path: String::new(),
          revision: Some(1),
          depth: Depth::Infinity,
          start_empty: false,
          lock_token: None,
          link_path: None,
        },
        paths: Vec::new(),
      };
      let mut drive_a = Drive::new(report_a, b"00000000-0000-4000-8000-000000003002")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut enc_a = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
      let rules_a = conv_a.connection.read_rules().cloned();
      let mut batch_a = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_in(state, repo_id, |lent| {
          let sources = DriveSources {
            index: lent.index,
            repository: lent.repository,
            locks: lent.locks,
            now: lent.now,
            rules: rules_a.as_ref(),
          };
          drive_a
            .collect_wire_batch(&mut enc_a, &sources, (16, 128 * 1024), || false)
            .expect("collect pre-denied delete batch")
        })
        .expect("lent")
      })
      .expect("on shard");
      let authz_a = super::batch_update::BatchAuthzPaths::take_from(&mut batch_a);
      dispatch_policy_on_shard(
        &name_run,
        1,
        vec![
          path_read_rule("/", PolicyEffect::Allow),
          path_read_rule("/trunk/secret_del.txt", PolicyEffect::Deny),
          path_read_rule("/trunk/secret_rep.txt", PolicyEffect::Deny),
          path_read_rule("/unrelated", PolicyEffect::Deny),
        ],
      );
      let mut prefetch = None;
      let unrelated_ok = super::batch_update::verify_batch_still_readable(
        &mut conv_a,
        ("/trunk", Some(1)),
        &enc_a,
        &authz_a,
        &mut prefetch,
      );

      // Part (b): deleted-only `link-path` `"linked"` -> `"/vault/secret.txt"` aborts when
      // canonical `/vault/secret.txt` is revoked mid-stream (while `/trunk` + `/trunk/linked`
      // stay readable).
      dispatch_policy_on_shard(&name_run, 2, vec![path_read_rule("/", PolicyEffect::Allow)]);
      let mut conv_b = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003002",
        limits,
      );
      let report_b = Report {
        kind: RequestKind::Update,
        anchor: "/trunk".to_owned(),
        operand: String::new(),
        target_path: "/trunk".to_owned(),
        target_revision: 2,
        source_revision: 1,
        requested_depth: Depth::Infinity,
        text_deltas: true,
        send_copyfrom_args: false,
        ignore_ancestry: false,
        is_switch: false,
        target_info: PathInfo {
          path: String::new(),
          revision: Some(1),
          depth: Depth::Infinity,
          start_empty: false,
          lock_token: None,
          link_path: None,
        },
        paths: vec![PathInfo {
          path: "linked".to_owned(),
          revision: Some(1),
          depth: Depth::Infinity,
          start_empty: false,
          lock_token: None,
          link_path: Some("/vault/secret.txt".to_owned()),
        }],
      };
      let mut drive_b = Drive::new(report_b, b"00000000-0000-4000-8000-000000003002")
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut enc_b = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
      let rules_b = conv_b.connection.read_rules().cloned();
      let mut batch_b = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_in(state, repo_id, |lent| {
          let sources = DriveSources {
            index: lent.index,
            repository: lent.repository,
            locks: lent.locks,
            now: lent.now,
            rules: rules_b.as_ref(),
          };
          drive_b
            .collect_wire_batch(&mut enc_b, &sources, (16, 128 * 1024), || false)
            .expect("collect deleted link-path batch")
        })
        .expect("lent")
      })
      .expect("on shard");
      let authz_b = super::batch_update::BatchAuthzPaths::take_from(&mut batch_b);
      dispatch_policy_on_shard(
        &name_run,
        3,
        vec![
          path_read_rule("/", PolicyEffect::Allow),
          path_read_rule("/vault/secret.txt", PolicyEffect::Deny),
        ],
      );
      let link_ok = super::batch_update::verify_batch_still_readable(
        &mut conv_b,
        ("/trunk", Some(3)),
        &enc_b,
        &authz_b,
        &mut prefetch,
      );
      (unrelated_ok, link_ok)
    },
    IMPORT_PATIENCE,
  );
  assert!(
    unrelated_bump_ok,
    "pre-denied deleted/replaced paths must survive an unrelated policy version bump"
  );
  assert!(
    !link_revoke_ok,
    "revoking canonical /vault/secret.txt mid-stream must block deleted-only link-path batch"
  );
}

/// Spawns a same-shard task draining `client` until EOF, returning `(task_id, rx)`.
fn spawn_client_drain(
  client: slates_rt::tcp::TcpStream,
) -> (slates_rt::TaskId, std::sync::mpsc::Receiver<Vec<u8>>) {
  let (tx, rx) = std::sync::mpsc::sync_channel(1);
  let task = slates_rt::futures::spawn(async move {
    let mut received = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
      match client.read(&mut buf).await {
        Ok(0) | Err(_) => break,
        Ok(n) => received.extend_from_slice(&buf[..n]),
      }
    }
    let _ = tx.send(received);
  })
  .expect("spawn drain");
  (task, rx)
}

/// Builds a 2-revision dump for R3 Blocker 3 piecewise tests: `/trunk/sub` (custom dir prop ->
/// `BatchOp::Raw`), `/trunk/sub/small_ram.txt` (4 KiB RAM), `/trunk/sub/multi_ram.bin` (300 KiB =
/// 3 full `WINDOW_LIMIT` windows, RAM-resident in green), and `/trunk/sub/multi_disk.bin` (260 KiB
/// = 3 windows, modified in r2 so r1 lives on `vcs_disk`).
fn r3_b3_piecewise_dump() -> Vec<u8> {
  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let r0 = format!(
    "{}PROPS-END\n",
    prop("svn:date", "2026-12-09T00:00:00.000000Z")
  );
  let r1 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:01.000000Z")
  );
  let r2 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:02.000000Z")
  );
  let dir_props = format!("{}PROPS-END\n", prop("custom:dir", "PIECEWISE-RAW-PROP"));
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000003003\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n\
     Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/sub\nNode-kind: dir\nNode-action: add\n\
     Prop-content-length: {2}\nContent-length: {2}\n\n{dir_props}\n",
    r0.len(),
    r1.len(),
    dir_props.len()
  )
  .into_bytes();
  let push_file = |dump: &mut Vec<u8>, path: &str, action: &str, body: &[u8]| {
    let hdr = format!(
      "Node-path: {path}\nNode-kind: file\nNode-action: {action}\n\
       Text-content-length: {0}\nContent-length: {0}\n\n",
      body.len()
    );
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(body);
    dump.extend_from_slice(b"\n\n");
  };
  let small_ram = vec![b'S'; 4 * 1024];
  let multi_ram = vec![b'M'; 307_200];
  let multi_disk_r1 = vec![b'D'; 260 * 1024];
  let multi_disk_r2 = vec![b'E'; 128];
  push_file(&mut dump, "trunk/sub/small_ram.txt", "add", &small_ram);
  push_file(&mut dump, "trunk/sub/multi_ram.bin", "add", &multi_ram);
  push_file(&mut dump, "trunk/sub/multi_disk.bin", "add", &multi_disk_r1);
  dump.extend_from_slice(
    format!(
      "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n{r2}\n",
      r2.len()
    )
    .as_bytes(),
  );
  push_file(
    &mut dump,
    "trunk/sub/multi_disk.bin",
    "change",
    &multi_disk_r2,
  );
  dump
}

/// Collects a real `CollectedWireBatch` and `RaSvnDriveEncoder` at `revision` on the current shard.
fn collect_r3_b3_batch(
  hold: &crate::vcs_store::svn_view::SvnHold,
  rules: Option<&slates_svn::authz::PrincipalRules>,
  revision: u64,
  limits: slates_svn::serve::Limits,
) -> (
  slates_svn::report::drive::batch::CollectedWireBatch,
  slates_svn::report::drive::batch::RaSvnDriveEncoder,
) {
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::drive::{Drive, Sources as DriveSources};
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::svndiff::{Compression, Version};

  let caps = ClientCapabilities {
    svndiff1: false,
    accepts_svndiff2: false,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Zero, Compression::Stored);
  let report = Report {
    kind: RequestKind::Update,
    anchor: "/trunk".to_owned(),
    operand: String::new(),
    target_path: "/trunk".to_owned(),
    target_revision: revision,
    source_revision: revision,
    requested_depth: Depth::Infinity,
    text_deltas: true,
    send_copyfrom_args: false,
    ignore_ancestry: false,
    is_switch: false,
    target_info: PathInfo {
      path: String::new(),
      revision: Some(revision),
      depth: Depth::Infinity,
      start_empty: true,
      lock_token: None,
      link_path: None,
    },
    paths: Vec::new(),
  };
  let mut drive = Drive::new(report, b"00000000-0000-4000-8000-000000003003")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(true);
  let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
  let batch = crate::state::with_state(|state| {
    crate::vcs_store::svn_view::lend_held_in(state, hold, |lent| {
      let sources = DriveSources {
        index: lent.index,
        repository: lent.repository,
        locks: lent.locks,
        now: lent.now,
        rules,
      };
      drive
        .collect_wire_batch(&mut encoder, &sources, (16, 4 * 1024 * 1024), || false)
        .expect("collect r3_b3 batch")
    })
    .expect("lent held")
  })
  .expect("on shard");
  (batch, encoder)
}

/// Independent oracle: loads all `BatchOp::File` texts and encodes via `encode_batch_ops_wire`.
async fn encode_oracle_batch_wire(
  repo_id: slates_db::catalog::RepositoryId,
  hold: &crate::vcs_store::svn_view::SvnHold,
  ops: &[slates_svn::report::drive::batch::BatchOp],
) -> Vec<u8> {
  use slates_svn::report::drive::batch::{
    BatchFileWireInput, BatchOp, PreparedBatchOp, encode_batch_ops_wire,
  };

  let needed: Vec<_> = ops
    .iter()
    .filter_map(|op| match op {
      BatchOp::File(spec) => spec.text_identity.map(|id| (id, spec.text_size)),
      BatchOp::Raw(_) => None,
    })
    .collect();
  let mut prefetch = None;
  let (loaded, _lease) =
    crate::vcs_store::svn_texts::load_batch_texts(repo_id, Some(hold), &needed, &mut prefetch)
      .await
      .expect("oracle load_batch_texts");
  let prepared: Vec<PreparedBatchOp> = ops
    .iter()
    .map(|op| match op {
      BatchOp::Raw(bytes) => PreparedBatchOp::Raw(bytes.clone()),
      BatchOp::File(spec) => {
        let text = spec
          .text_identity
          .as_ref()
          .and_then(|id| loaded.get(id).cloned())
          .unwrap_or_default();
        PreparedBatchOp::File(Box::new(BatchFileWireInput {
          spec: (**spec).clone(),
          text,
        }))
      }
    })
    .collect();
  encode_batch_ops_wire(&prepared).expect("oracle encode_batch_ops_wire")
}

/// Reads the current shard's `PIECE_FETCHED` counter value.
fn shard_piece_fetched() -> u64 {
  crate::state::with_state(|state| {
    state
      .refusals
      .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
      .copied()
      .unwrap_or(0)
  })
  .unwrap_or(0)
}

/// Runs `stream_batch_ops_piecewise` over a fresh loopback socket pair and returns
/// `(outcome, received_bytes)`.
async fn run_piecewise_loopback(
  conv: &mut super::Conversation,
  (repo_id, version, encoder, authz): (
    slates_db::catalog::RepositoryId,
    Option<u64>,
    &slates_svn::report::drive::batch::RaSvnDriveEncoder,
    &super::batch_update::BatchAuthzPaths,
  ),
  ops: Vec<slates_svn::report::drive::batch::BatchOp>,
) -> (super::batch_update::ProcessOutcome, Vec<u8>) {
  let (server, client) = open_shard_loopback_pair().await;
  let (drain, rx) = spawn_client_drain(client);
  let mut out = Vec::new();
  let outcome = super::batch_update::stream_batch_ops_piecewise(
    &server,
    conv,
    (repo_id, ("/trunk", version), encoder, authz),
    ops,
    &mut out,
  )
  .await;
  drop(server);
  let _ = slates_rt::futures::join(drain).await;
  (outcome, rx.recv().expect("loopback bytes"))
}

/// R3 Blocker 3 + P3/P4 behavioral test (parity, missing disk, fail-closed `None` rules):
/// Do drive `stream_batch_ops_piecewise` directly over real `CollectedWireBatch`es containing BOTH
/// `BatchOp::Raw` and multi-window (`> WINDOW_LIMIT`) `BatchOp::File` entries (both RAM-resident
/// HEAD and non-HEAD `vcs_disk`-backed). Expect:
/// - exact byte-for-byte parity with `encode_batch_ops_wire` on both RAM and `vcs_disk` batches,
/// - zero `PIECE_FETCHED` disk reads for RAM-resident `multi_ram.bin`,
/// - `ProcessOutcome::StoreFailed` when `state.vcs_disk = None` on non-HEAD `multi_disk.bin`,
/// - fail-closed refusal (`PolicyDenied` / `false`) when `connection.read_rules()` is `None`.
#[test]
fn r3_b3_piecewise_parity_store_loss_and_fail_closed_none_rules() {
  use slates_svn::report::drive::batch::BatchOp;
  use slates_svn::serve::Limits;

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r3-b3-parity-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, r3_b3_piecewise_dump());
  assert_eq!(youngest, 2);

  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let name_run = name.clone();
  crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let mut conv = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003003",
        limits,
      );
      let hold =
        crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id))
          .flatten()
          .expect("hold");
      let rules = conv.connection.read_rules().cloned();

      // (a) Mixed Raw + small RAM + multi-window RAM-resident batch at r2 HEAD.
      let (mut batch_r2, enc_r2) = collect_r3_b3_batch(&hold, rules.as_ref(), 2, limits);
      assert!(
        batch_r2.ops.iter().any(|op| matches!(op, BatchOp::Raw(_))),
        "non-vacuity: r2 batch must contain BatchOp::Raw"
      );
      let r2_ids: Vec<_> = batch_r2
        .ops
        .iter()
        .filter_map(|op| match op {
          BatchOp::File(s) => s.text_identity,
          BatchOp::Raw(_) => None,
        })
        .collect();
      assert!(
        crate::vcs_store::svn_texts::SvnPrefetch::launch_held(repo_id, Some(&hold), r2_ids.clone())
          .await
          .expect("launch RAM cache prefetch")
          .finish_into_cache()
          .await,
        "non-vacuity: r2 texts must load into RAM piece cache"
      );
      let multi_ram_id = batch_r2
        .ops
        .iter()
        .find_map(|op| match op {
          BatchOp::File(s) if s.target_path == "/trunk/sub/multi_ram.bin" => s.text_identity,
          _ => None,
        })
        .expect("non-vacuity: multi_ram.bin");
      let is_ram = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_held_in(state, &hold, |lent| {
          crate::vcs_store::svn_texts::is_resident_in_view(lent.repository.texts, &multi_ram_id)
        })
      })
      .flatten()
      .unwrap_or(false);
      assert!(is_ram, "non-vacuity: multi_ram.bin must be RAM-resident");
      let oracle_r2 = encode_oracle_batch_wire(repo_id, &hold, &batch_r2.ops).await;
      let authz_r2 = super::batch_update::BatchAuthzPaths::take_from(&mut batch_r2);
      let ops_r2 = core::mem::take(&mut batch_r2.ops);
      conv.held = Some(hold);
      let fetched_before = shard_piece_fetched();
      let (res_r2, wire_r2) =
        run_piecewise_loopback(&mut conv, (repo_id, Some(0), &enc_r2, &authz_r2), ops_r2).await;
      let fetched_after = shard_piece_fetched();
      assert_eq!(res_r2, super::batch_update::ProcessOutcome::Sent);
      assert_eq!(
        wire_r2, oracle_r2,
        "r2 RAM piecewise wire must match encode_batch_ops_wire byte-for-byte"
      );
      assert_eq!(
        fetched_after, fetched_before,
        "non-vacuity: RAM-resident r2 piecewise stream must execute zero disk fetches"
      );

      // (b) Mixed Raw + multi-window non-HEAD vcs_disk-backed batch at r1 (evict RAM cache first
      // so `stream_file_windows_piecewise` exercises async `FetchedPiece::fetch` from `vcs_disk`).
      let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
      let hold_ref = conv.held.as_ref().expect("hold");
      let (mut batch_r1, enc_r1) = collect_r3_b3_batch(hold_ref, rules.as_ref(), 1, limits);
      let oracle_r1 = encode_oracle_batch_wire(repo_id, hold_ref, &batch_r1.ops).await;
      let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
      let authz_r1 = super::batch_update::BatchAuthzPaths::take_from(&mut batch_r1);
      let ops_r1 = core::mem::take(&mut batch_r1.ops);
      let disk_fetched_before = shard_piece_fetched();
      let (res_r1, wire_r1) = run_piecewise_loopback(
        &mut conv,
        (repo_id, Some(0), &enc_r1, &authz_r1),
        ops_r1.clone(),
      )
      .await;
      let disk_fetched_after = shard_piece_fetched();
      assert_eq!(res_r1, super::batch_update::ProcessOutcome::Sent);
      assert!(
        disk_fetched_after > disk_fetched_before,
        "non-vacuity: non-HEAD r1 piecewise stream must fetch pieces from vcs_disk"
      );
      assert_eq!(
        wire_r1, oracle_r1,
        "r1 vcs_disk piecewise wire must match encode_batch_ops_wire byte-for-byte"
      );

      // (c) Missing disk -> `ProcessOutcome::StoreFailed`.
      conv.fetched = None;
      let saved_disk = crate::state::with_state(|state| {
        crate::vcs_store::svn_texts::reclaim_if_idle(state);
        state.vcs_disk.take()
      })
      .flatten();
      let (missing_res, _) = run_piecewise_loopback(
        &mut conv,
        (repo_id, Some(0), &enc_r1, &authz_r1),
        ops_r1.clone(),
      )
      .await;
      let _ = crate::state::with_state(|state| {
        state.vcs_disk = saved_disk;
      });
      assert_eq!(
        missing_res,
        super::batch_update::ProcessOutcome::StoreFailed,
        "missing vcs_disk during piecewise fetch must return StoreFailed"
      );

      // (d) P4 fail-closed on absent session state (`opened = None`) AND non-vacuous `None`
      // `read_rules()` with `opened = Some(...)` across `BatchAuthzPaths::all_readable`,
      // `open_frames_still_readable`, `PiecewiseState::check_file_readable`, `refresh_live_authz`,
      // `authorize_update`, and `stream_batch_ops_piecewise`.
      let mut absent_conv = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003003",
        limits,
      );
      absent_conv.opened = None;
      absent_conv.connection.set_read_rules(None);
      let mut no_pf = None;
      assert!(
        !super::batch_update::refresh_live_authz(&mut absent_conv, "/trunk", &mut no_pf),
        "refresh_live_authz must fail closed when opened session state is absent"
      );
      let (denied_absent, _) = run_piecewise_loopback(
        &mut absent_conv,
        (repo_id, None, &enc_r1, &authz_r1),
        ops_r1.clone(),
      )
      .await;
      assert_eq!(
        denied_absent,
        super::batch_update::ProcessOutcome::PolicyDenied,
        "stream_batch_ops_piecewise must fail closed when opened session state is absent"
      );
      assert_r4_p4_fail_closed_none_rules(
        repo_id,
        &name_run,
        limits,
        (rules.as_ref(), &authz_r1, ops_r1),
      )
      .await;
    },
    IMPORT_PATIENCE,
  );
}

/// Builds a `RaSvnDriveEncoder` with `/trunk` open via `OpenRoot` for open-frame authz tests.
fn make_open_root_encoder(most_open: usize) -> slates_svn::report::drive::batch::RaSvnDriveEncoder {
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::drive::{Call, Facts};
  use slates_svn::svndiff::{Compression, Version};

  let caps = ClientCapabilities {
    svndiff1: false,
    accepts_svndiff2: false,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let mut enc = RaSvnDriveEncoder::new(&caps, most_open, (Version::Zero, Compression::Stored));
  let mut scratch = Vec::new();
  enc
    .write_call(
      &Call::OpenRoot {
        base: Some(1),
        node: Facts {
          repository_path: "/trunk",
          created_revision: 1,
          sha1: None,
        },
      },
      &mut scratch,
    )
    .expect("open root");
  enc
}

/// Non-vacuous R4 P4-1 verification: proves `BatchAuthzPaths::all_readable(None)`,
/// `open_frames_still_readable` with `opened = Some(...)` and `read_rules() == None`,
/// `PiecewiseState::check_file_readable`, `refresh_live_authz`, `authorize_update`, and
/// `stream_batch_ops_piecewise` all fail closed when `read_rules()` is `None` alongside positive
/// controls when rules are present.
async fn assert_r4_p4_fail_closed_none_rules(
  repo_id: slates_db::catalog::RepositoryId,
  name: &str,
  limits: slates_svn::serve::Limits,
  (rules, authz_r1, ops_r1): (
    Option<&slates_svn::authz::PrincipalRules>,
    &super::batch_update::BatchAuthzPaths,
    Vec<slates_svn::report::drive::batch::BatchOp>,
  ),
) {
  use slates_svn::report::{Depth, Request, RequestKind};

  let uuid = b"00000000-0000-4000-8000-000000003003";
  let open_enc = make_open_root_encoder(limits.most_open);
  let mut est_conv = make_shard_conversation(repo_id, name, uuid, limits);
  let mut ok_conv = make_shard_conversation(repo_id, name, uuid, limits);
  let mut unest_conv = make_shard_conversation(repo_id, name, uuid, limits);
  let mut hello = Vec::new();
  unest_conv.connection = slates_svn::serve::Connection::new(limits, &mut hello).expect("conn");
  let req = Request {
    kind: RequestKind::Update,
    revision: Some(2),
    target: String::new(),
    depth: Depth::Infinity,
    send_copyfrom_args: false,
    ignore_ancestry: false,
    url: None,
    text_deltas: true,
  };

  let est_allowed = super::batch_update::open_frames_still_readable(&est_conv, &open_enc);
  est_conv.connection.set_read_rules(None);
  let est_none_denied = !super::batch_update::open_frames_still_readable(&est_conv, &open_enc);
  let mut no_pf = None;
  let refresh_none_denied =
    !super::batch_update::refresh_live_authz(&mut unest_conv, "/trunk", &mut no_pf);
  let mut pw = super::batch_update::PiecewiseState {
    repo_id,
    target_path: "/trunk",
    encoder: &open_enc,
    checked_version: None,
    turn_began_ns: slates_rt::futures::now_ns(),
  };
  let file_none_denied = !pw.check_file_readable(&mut unest_conv, "/trunk/sub/small_ram.txt");
  let (denied_unest, _) = run_piecewise_loopback(
    &mut unest_conv,
    (repo_id, None, &open_enc, authz_r1),
    ops_r1,
  )
  .await;

  assert_eq!(
    (
      authz_r1.all_readable(rules),
      authz_r1.all_readable(None),
      est_allowed,
      est_conv.opened.is_some() && est_conv.connection.read_rules().is_none(),
      est_none_denied,
      super::batch_update::authorize_update(&mut ok_conv, &req),
      unest_conv.opened.is_some() && unest_conv.connection.read_rules().is_none(),
      refresh_none_denied,
      file_none_denied,
      super::batch_update::authorize_update(&mut unest_conv, &req),
      denied_unest,
    ),
    (
      true,
      false,
      true,
      true,
      true,
      Some(2),
      true,
      true,
      true,
      None,
      super::batch_update::ProcessOutcome::PolicyDenied,
    ),
    "fail-closed None read_rules() matrix must refuse every boundary with opened=Some"
  );
}

/// R3 Blocker 3 test (mid-file RAM-resident revocation + A-783 cooperative yielding under
/// contention): Do (a) stream a single 3-window RAM-resident `multi_ram.bin` (`is_resident_in_view`
/// verified, zero `PIECE_FETCHED`) over a bounded 32 KiB loopback socket while a same-shard reader
/// revokes `/trunk/sub/multi_ram.bin` mid-file, and (b) stream repeated RAM-resident multi-window
/// ops over loopback with a detached waiting sibling task. Expect: (a) returns
/// `ProcessOutcome::PolicyDenied` before streaming the full file, and (b) `YIELD_WAIT_NS` increases
/// proving A-783 cooperative yielding.
#[test]
fn r3_b3_piecewise_mid_file_ram_revocation_and_pacing() {
  use slates_ipc::protocol::PolicyEffect;
  use slates_svn::report::drive::batch::BatchOp;
  use slates_svn::serve::Limits;

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r3-b3-revoke-pace-", LISTENER);
  let (repo_id, youngest) = import_dump_on(&daemon, LISTENER, &name, r3_b3_piecewise_dump());
  assert_eq!(youngest, 2);

  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let yield_before = svn_counter_total(&daemon, super::YIELD_WAIT_NS);
  let name_run = name.clone();
  let (revoke_outcome, received_len, multi_ram_size, fetch_delta) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let mut conv = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000003003",
        limits,
      );
      let hold =
        crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id))
          .flatten()
          .expect("hold");
      let rules = conv.connection.read_rules().cloned();
      let (batch, encoder) = collect_r3_b3_batch(&hold, rules.as_ref(), 2, limits);
      let multi_op = batch
        .ops
        .into_iter()
        .find(|op| matches!(op, BatchOp::File(s) if s.target_path == "/trunk/sub/multi_ram.bin"))
        .expect("non-vacuity: multi_ram.bin");
      let BatchOp::File(ref multi_spec) = multi_op else {
        panic!("expected File op");
      };
      let multi_id = multi_spec.text_identity.expect("identity");
      let multi_ram_size = usize::try_from(multi_spec.text_size).expect("size");
      assert!(
        crate::vcs_store::svn_texts::SvnPrefetch::launch_held(repo_id, Some(&hold), vec![multi_id])
          .await
          .expect("launch RAM cache prefetch")
          .finish_into_cache()
          .await,
        "non-vacuity: multi_ram.bin must load into RAM piece cache"
      );
      let is_ram = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_held_in(state, &hold, |lent| {
          crate::vcs_store::svn_texts::is_resident_in_view(lent.repository.texts, &multi_id)
        })
      })
      .flatten()
      .unwrap_or(false);
      assert!(is_ram, "non-vacuity: multi_ram.bin must be RAM-resident");
      conv.held = Some(hold);

      // (b) First verify A-783 cooperative pacing under contention on loopback (before revoking).
      let pacing_count = 48usize;
      let pacing_ops: Vec<BatchOp> = (0..pacing_count).map(|_| multi_op.clone()).collect();
      let mut pacing_batch = slates_svn::report::drive::batch::CollectedWireBatch {
        ops: pacing_ops,
        file_count: pacing_count,
        text_bytes: u64::try_from(multi_ram_size).expect("u64")
          * u64::try_from(pacing_count).expect("u64"),
        raw_bytes: 0,
        prop_bytes: 0,
        raw_target_paths: Vec::new(),
        waiting: None,
        closed_edit: false,
        aborted: None,
        has_answer_checked_call: true,
      };
      let pacing_authz = super::batch_update::BatchAuthzPaths::take_from(&mut pacing_batch);
      let pacing_ops = core::mem::take(&mut pacing_batch.ops);
      static STOP_PW_SPINNER: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
      STOP_PW_SPINNER.store(false, Ordering::SeqCst);
      let spinner = slates_rt::futures::spawn(async {
        while !STOP_PW_SPINNER.load(Ordering::Relaxed) {
          slates_rt::futures::yield_now().await;
        }
      })
      .expect("spawn spinner");
      let (p_srv, p_cli) = open_shard_loopback_pair().await;
      let (p_drain, _p_rx) = spawn_client_drain(p_cli);
      let mut out = Vec::new();
      let p_outcome = super::batch_update::stream_batch_ops_piecewise(
        &p_srv,
        &mut conv,
        (repo_id, ("/trunk", Some(0)), &encoder, &pacing_authz),
        pacing_ops,
        &mut out,
      )
      .await;
      STOP_PW_SPINNER.store(true, Ordering::SeqCst);
      drop(p_srv);
      let _ = slates_rt::futures::join(spinner).await;
      let _ = slates_rt::futures::join(p_drain).await;
      assert_eq!(p_outcome, super::batch_update::ProcessOutcome::Sent);

      // (a) Now verify mid-file live revocation on a SINGLE multi-window RAM-resident file.
      let mut single_batch = slates_svn::report::drive::batch::CollectedWireBatch {
        ops: vec![multi_op],
        file_count: 1,
        text_bytes: u64::try_from(multi_ram_size).expect("u64"),
        raw_bytes: 0,
        prop_bytes: 0,
        raw_target_paths: Vec::new(),
        waiting: None,
        closed_edit: false,
        aborted: None,
        has_answer_checked_call: true,
      };
      let authz_paths = super::batch_update::BatchAuthzPaths::take_from(&mut single_batch);
      let ops = core::mem::take(&mut single_batch.ops);
      let fetched_before = shard_piece_fetched();
      let (server, client) = open_shard_loopback_pair().await;
      let _ = server.reserve_buffers(32 * 1024);
      let _ = client.reserve_buffers(32 * 1024);
      let (wire_tx, wire_rx) = std::sync::mpsc::sync_channel(1);
      let repo_mut = name_run.clone();
      let reader_task = slates_rt::futures::spawn(async move {
        let mut received = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        let mut revoked = false;
        loop {
          match client.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
              received.extend_from_slice(&buf[..n]);
              if !revoked && received.len() >= 16 * 1024 {
                revoked = true;
                dispatch_policy_on_shard(
                  &repo_mut,
                  0,
                  vec![
                    path_read_rule("/", PolicyEffect::Allow),
                    path_read_rule("/trunk/sub/multi_ram.bin", PolicyEffect::Deny),
                  ],
                );
              }
            }
          }
        }
        let _ = wire_tx.send(received);
      })
      .expect("spawn reader");
      let outcome = super::batch_update::stream_batch_ops_piecewise(
        &server,
        &mut conv,
        (repo_id, ("/trunk", Some(0)), &encoder, &authz_paths),
        ops,
        &mut out,
      )
      .await;
      drop(server);
      let _ = slates_rt::futures::join(reader_task).await;
      let received = wire_rx.recv().expect("received bytes");
      let fetched_after = shard_piece_fetched();
      (
        outcome,
        received.len(),
        multi_ram_size,
        fetched_after.saturating_sub(fetched_before),
      )
    },
    IMPORT_PATIENCE,
  );
  let yield_after = svn_counter_total(&daemon, super::YIELD_WAIT_NS);
  assert_eq!(
    fetch_delta, 0,
    "non-vacuity: multi_ram.bin revocation test must hit zero disk fetches (RAM-resident)"
  );
  assert_eq!(
    revoke_outcome,
    super::batch_update::ProcessOutcome::PolicyDenied,
    "mid-file revocation on multi-window RAM-resident BatchOp::File must return PolicyDenied (received {received_len} of {multi_ram_size} B)"
  );
  assert!(
    received_len < multi_ram_size,
    "mid-file revocation must stop before streaming full RAM-resident payload ({received_len} vs {multi_ram_size})"
  );
  assert!(
    yield_after > yield_before,
    "piecewise loopback streaming under contention must yield cooperatively under A-783 (yield_wait_ns before={yield_before}, after={yield_after})"
  );
}

/// Generates deterministic incompressible printable ASCII (`0-9A-Za-z`, ~5.95 bits/byte) so LZ4
/// stores `svndiff2` sections uncompressed (`>= WINDOW_LIMIT` bytes per full window).
fn r4_incompressible_bytes(seed: u64, len: usize) -> Vec<u8> {
  const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  let mut state = seed;
  let mut out = Vec::with_capacity(len);
  for _ in 0..len {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    let idx = usize::try_from(state % u64::try_from(ALPHABET.len()).expect("len")).expect("idx");
    out.push(ALPHABET[idx]);
  }
  out
}

/// Builds a 1-revision dump containing `/trunk/incomp.bin` (a 12 KiB custom property + 160 KiB
/// incompressible body spanning 2 `WINDOW_LIMIT` windows) so non-loopback `svndiff2+LZ4` under
/// `set_hold(true)` crosses `raw_cap == WINDOW_LIMIT` mid-`DeltaPiece` deterministically.
fn r4_p1_multi_piece_dump() -> Vec<u8> {
  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let r0 = format!(
    "{}PROPS-END\n",
    prop("svn:date", "2026-12-09T00:00:00.000000Z")
  );
  let r1 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:01.000000Z")
  );
  let pad = "P".repeat(12 * 1024);
  let file_props = format!("{}PROPS-END\n", prop("custom:pad", &pad));
  let body = r4_incompressible_bytes(0x9e37_79b9_7f4a_7c15, 160 * 1024);
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000004001\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n\
     Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
     Node-path: trunk/incomp.bin\nNode-kind: file\nNode-action: add\n\
     Prop-content-length: {2}\nText-content-length: {3}\nContent-length: {4}\n\n{file_props}",
    r0.len(),
    r1.len(),
    file_props.len(),
    body.len(),
    file_props.len() + body.len(),
  )
  .into_bytes();
  dump.extend_from_slice(&body);
  dump.extend_from_slice(b"\n\n");
  dump
}

/// Parses every `ra_svn` command in `wire` completely from byte 0 to `wire.len()`, returning
/// `(command_names, max_textdelta_chunk_len)` or panicking on truncated/corrupt framing.
fn parse_server_ra_svn_stream(label: &str, wire: &[u8]) -> (Vec<String>, usize) {
  use slates_svn::ra_svn::{Bounds, Parsed, Parser, Value};

  let bounds = Bounds {
    item_bytes: 256 * 1024,
    word_bytes: 64,
    depth: 16,
    nodes: 4096,
  };
  let mut at = 0usize;
  let mut names = Vec::new();
  let mut max_chunk = 0usize;
  while at < wire.len() {
    match Parser::new(bounds).parse(&wire[at..]) {
      Ok(Parsed::Item { value, consumed }) => {
        if let Value::List(parts) = &value
          && let Some(Value::Word(name)) = parts.first()
        {
          names.push((*name).to_owned());
          if *name == "textdelta-chunk"
            && let [_, Value::List(params)] = parts.as_slice()
            && let [Value::String(_), Value::String(chunk)] = params.as_slice()
          {
            max_chunk = max_chunk.max(chunk.len());
          }
        }
        at += consumed;
      }
      other => panic!(
        "{label}: corrupt/truncated ra_svn framing at byte {at}/{}: {other:?}",
        wire.len()
      ),
    }
  }
  (names, max_chunk)
}

/// Runs one non-loopback `svndiff2+LZ4` `stream_batches` scenario with `copy_step = 1024` under
/// `set_hold(true)` (`raw_cap == WINDOW_LIMIT`), triggering either mid-stream policy revocation or
/// an early client failure after the client receives the first bytes of the stream.
async fn run_r4_p1_server_abort_case(
  repo_id: slates_db::catalog::RepositoryId,
  name: &str,
  revoke_policy: bool,
) -> (super::batch_update::DriveOutcome, Vec<u8>) {
  use slates_ipc::protocol::PolicyEffect;
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::Drive;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::serve::Limits;
  use slates_svn::svndiff::{Compression, Version};

  let limits = Limits {
    item_bytes: 64 * 1024,
    report_room: 64 * 1024,
    most_open: 256,
  };
  let mut conv = make_shard_conversation(
    repo_id,
    name,
    b"00000000-0000-4000-8000-000000004001",
    limits,
  );
  conv.is_loopback = false;
  conv.held =
    crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id)).flatten();
  let prev_hold = crate::state::with_state(|state| {
    let prev = state.store.budget.hold();
    let room = state.store.budget.admittable();
    state
      .store
      .budget
      .set_hold(prev.saturating_add(room.saturating_sub(32 * 1024)));
    prev
  })
  .unwrap_or(0);

  let caps = ClientCapabilities {
    svndiff1: true,
    accepts_svndiff2: true,
    absent_entries: true,
    depth: true,
    mergeinfo: true,
    log_revprops: true,
  };
  let encoding = (Version::Two, Compression::Lz4);
  let report = Report {
    kind: RequestKind::Update,
    anchor: "/trunk".to_owned(),
    operand: String::new(),
    target_path: "/trunk".to_owned(),
    target_revision: 1,
    source_revision: 1,
    requested_depth: Depth::Infinity,
    text_deltas: true,
    send_copyfrom_args: false,
    ignore_ancestry: false,
    is_switch: false,
    target_info: PathInfo {
      path: String::new(),
      revision: Some(1),
      depth: Depth::Infinity,
      start_empty: true,
      lock_token: None,
      link_path: None,
    },
    paths: Vec::new(),
  };
  let mut drive = Drive::new(report, b"00000000-0000-4000-8000-000000004001")
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(false)
    .with_copy_step(1024);
  let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
  let (server, client) = open_shard_loopback_pair().await;
  let _ = server.reserve_buffers(32 * 1024);
  let _ = client.reserve_buffers(32 * 1024);
  let (tx, rx) = std::sync::mpsc::sync_channel(1);
  let repo_mut = name.to_owned();
  let reader = slates_rt::futures::spawn(async move {
    let mut received = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let mut triggered = false;
    loop {
      match client.read(&mut buf).await {
        Ok(0) | Err(_) => break,
        Ok(n) => {
          received.extend_from_slice(&buf[..n]);
          if !triggered && received.len() >= 16 * 1024 {
            triggered = true;
            if revoke_policy {
              dispatch_policy_on_shard(
                &repo_mut,
                0,
                vec![
                  path_read_rule("/", PolicyEffect::Allow),
                  path_read_rule("/trunk/incomp.bin", PolicyEffect::Deny),
                ],
              );
            } else {
              let _ = client
                .write_all(b"( failure ( ( 155000 5:abort 0: 0 ) ) ) ")
                .await;
            }
          }
        }
      }
    }
    let _ = tx.send(received);
  })
  .expect("spawn reader");

  let mut out = Vec::new();
  let mut prefetch = None;
  let outcome = super::batch_update::stream_batches(
    &server,
    &mut conv,
    (repo_id, "/trunk", &mut drive, &mut encoder),
    &mut out,
    &mut prefetch,
  )
  .await;
  drop(server);
  let _ = slates_rt::futures::join(reader).await;
  let _ = crate::state::with_state(|state| state.store.budget.set_hold(prev_hold));
  (outcome, rx.recv().expect("wire bytes"))
}

/// R4 Blocker 1 server red-first test (mid-stream revocation & early client abort on multi-piece
/// `DeltaPiece` update): Do stream a non-loopback `svndiff2+LZ4` multi-piece (`copy_step = 1024`,
/// 160 KiB incompressible file + 12 KiB prop) update through `stream_batches` under
/// `set_hold(true)` (`raw_cap == WINDOW_LIMIT`) and trigger (a) mid-stream policy revocation and
/// (b) early client abort after receiving 16 KiB. Expect: (a) returns `Aborted(Some(E170001))`,
/// (b) returns `Aborted(None)`, AND BOTH wire streams parse cleanly via `ra_svn::Parser` from byte
/// 0 to EOF ending in `abort-edit` with at least one complete multi-piece `textdelta-chunk` (> 1024 B).
#[test]
fn r4_p1_mid_stream_revocation_and_early_abort_on_multi_piece_delta_preserves_framing() {
  use super::batch_update::DriveOutcome;

  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name_rev = name_on("svn-r4-p1-revoke-", LISTENER);
  let (repo_rev, _) = import_dump_on(&daemon, LISTENER, &name_rev, r4_p1_multi_piece_dump());
  let name_abort = name_on("svn-r4-p1-early-", LISTENER);
  let (repo_abort, _) = import_dump_on(&daemon, LISTENER, &name_abort, r4_p1_multi_piece_dump());

  let (rev_res, rev_wire, early_res, early_wire) = crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let (rev_res, rev_wire) = run_r4_p1_server_abort_case(repo_rev, &name_rev, true).await;
      let (early_res, early_wire) =
        run_r4_p1_server_abort_case(repo_abort, &name_abort, false).await;
      (rev_res, rev_wire, early_res, early_wire)
    },
    IMPORT_PATIENCE,
  );

  assert!(
    matches!(
      rev_res,
      DriveOutcome::Aborted(Some(ref failure)) if failure.code == super::NOT_AUTHORIZED
    ),
    "mid-stream revocation must return Aborted(Some(E170001)), got {rev_res:?}"
  );
  let (rev_cmds, rev_max_chunk) = parse_server_ra_svn_stream("revocation", &rev_wire);
  assert_eq!(
    rev_cmds.last().map(String::as_str),
    Some("abort-edit"),
    "revocation wire must end cleanly on abort-edit command boundary: {rev_cmds:?}"
  );
  assert!(
    rev_max_chunk > 1024,
    "non-vacuity: revocation stream must emit complete multi-piece textdelta-chunk > 1024 B (got {rev_max_chunk})"
  );

  assert_eq!(
    early_res,
    DriveOutcome::Aborted(None),
    "early client abort must return Aborted(None)"
  );
  let (early_cmds, early_max_chunk) = parse_server_ra_svn_stream("early_abort", &early_wire);
  assert_eq!(
    early_cmds.last().map(String::as_str),
    Some("abort-edit"),
    "early-abort wire must end cleanly on abort-edit command boundary: {early_cmds:?}"
  );
  assert!(
    early_max_chunk > 1024,
    "non-vacuity: early-abort stream must emit complete multi-piece textdelta-chunk > 1024 B (got {early_max_chunk})"
  );
}

/// Reads the current shard's `SVN_PIECEWISE_FLUSHES` counter value.
fn shard_piecewise_flushes() -> u64 {
  crate::state::with_state(|state| {
    state
      .refusals
      .get(super::batch_update::SVN_PIECEWISE_FLUSHES)
      .copied()
      .unwrap_or(0)
  })
  .unwrap_or(0)
}

/// Builds a 1-revision dump exercising all four P3 small-file coalescing boundaries:
/// - `a_small.txt`: 4 KiB text (`wire_size_bound() < WINDOW_LIMIT` -> 1 flush),
/// - `b_exact.bin`: sized so `wire_size_bound() == WINDOW_LIMIT` exact (`102_400` B -> 1 flush),
/// - `c_big_props_empty.txt`: zero text + 104 KiB user prop (`out_len + ENVELOPE > WINDOW_LIMIT` -> 2 flushes),
/// - `d_full_window.bin`: `WINDOW_LIMIT` text (`wire_size_bound() > WINDOW_LIMIT` and window+envelope > `WINDOW_LIMIT` -> 3 flushes).
fn r4_p4_coalesce_dump(exact_text_len: usize) -> Vec<u8> {
  use slates_svn::svndiff::WINDOW_LIMIT;

  let prop =
    |name: &str, value: &str| format!("K {}\n{name}\nV {}\n{value}\n", name.len(), value.len());
  let r0 = format!(
    "{}PROPS-END\n",
    prop("svn:date", "2026-12-09T00:00:00.000000Z")
  );
  let r1 = format!(
    "{}{}PROPS-END\n",
    prop("svn:author", "alice"),
    prop("svn:date", "2026-12-09T00:00:01.000000Z")
  );
  let mut dump = format!(
    "SVN-fs-dump-format-version: 2\n\n\
     UUID: 00000000-0000-4000-8000-000000004002\n\n\
     Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
     Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n\
     Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n",
    r0.len(),
    r1.len()
  )
  .into_bytes();
  let push_file = |dump: &mut Vec<u8>, path: &str, props: &str, body: &[u8]| {
    let hdr = if props.is_empty() {
      format!(
        "Node-path: {path}\nNode-kind: file\nNode-action: add\n\
         Text-content-length: {0}\nContent-length: {0}\n\n",
        body.len()
      )
    } else {
      format!(
        "Node-path: {path}\nNode-kind: file\nNode-action: add\n\
         Prop-content-length: {0}\nText-content-length: {1}\nContent-length: {2}\n\n{props}",
        props.len(),
        body.len(),
        props.len() + body.len()
      )
    };
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(body);
    dump.extend_from_slice(b"\n\n");
  };
  let big_prop_val = "X".repeat(104 * 1024);
  let big_props = format!("{}PROPS-END\n", prop("custom:oversized", &big_prop_val));
  let window_len = usize::try_from(WINDOW_LIMIT).expect("window");
  push_file(&mut dump, "trunk/a_small.txt", "", &vec![b'A'; 4 * 1024]);
  push_file(
    &mut dump,
    "trunk/b_exact.bin",
    "",
    &vec![b'B'; exact_text_len],
  );
  push_file(&mut dump, "trunk/c_big_props_empty.txt", &big_props, &[]);
  push_file(
    &mut dump,
    "trunk/d_full_window.bin",
    "",
    &vec![b'D'; window_len],
  );
  dump
}

/// Computes the exact payload length for `trunk/b_exact.bin` (token `c2` under parent `d0`) such
/// that `BatchFileSpec::wire_size_bound() == WINDOW_LIMIT` holds identically.
fn exact_window_limit_text_len() -> usize {
  use slates_svn::report::drive::batch::{BatchFileKind, BatchFileSpec};
  use slates_svn::svndiff::WINDOW_LIMIT;

  let probe_text = 90_000u64;
  let probe = BatchFileSpec {
    parent_token_id: 0,
    file_token_id: 2,
    editor_path: "b_exact.bin".to_owned(),
    target_path: "/trunk/b_exact.bin".to_owned(),
    kind: BatchFileKind::Add,
    committed_rev: 1,
    committed_date: Some(Some(b"2026-12-09T00:00:01.000000Z".to_vec())),
    last_author: Some(Some(b"alice".to_vec())),
    uuid: b"00000000-0000-4000-8000-000000004002".to_vec(),
    user_props: Vec::new(),
    text_identity: Some([0u8; 32]),
    text_size: probe_text,
    md5: [0u8; 16],
    text_deltas: true,
  };
  let overhead = probe.wire_size_bound().saturating_sub(probe_text);
  usize::try_from(WINDOW_LIMIT.saturating_sub(overhead)).expect("exact len")
}

/// Streams a single `BatchOp::File` through `stream_batch_ops_piecewise` on loopback and asserts
/// exact flush count, exact oracle wire parity, and (when `expect_single_flush_cap` is true)
/// `wire.len() <= WINDOW_LIMIT`.
async fn assert_piecewise_file_flushes(
  conv: &mut super::Conversation,
  (repo_id, hold, enc): (
    slates_db::catalog::RepositoryId,
    &crate::vcs_store::svn_view::SvnHold,
    &slates_svn::report::drive::batch::RaSvnDriveEncoder,
  ),
  op: slates_svn::report::drive::batch::BatchOp,
  (label, expected_flushes, check_window_cap): (&str, u64, bool),
) {
  use slates_svn::report::drive::batch::{BatchOp, CollectedWireBatch};
  use slates_svn::svndiff::WINDOW_LIMIT;

  let oracle = encode_oracle_batch_wire(repo_id, hold, std::slice::from_ref(&op)).await;
  let BatchOp::File(ref spec) = op else {
    panic!("{label}: expected BatchOp::File");
  };
  let mut single = CollectedWireBatch {
    ops: vec![op.clone()],
    file_count: 1,
    text_bytes: spec.text_size,
    raw_bytes: 0,
    prop_bytes: 0,
    raw_target_paths: Vec::new(),
    waiting: None,
    closed_edit: false,
    aborted: None,
    has_answer_checked_call: true,
  };
  let authz = super::batch_update::BatchAuthzPaths::take_from(&mut single);
  let ops = core::mem::take(&mut single.ops);
  let before = shard_piecewise_flushes();
  let (outcome, wire) = run_piecewise_loopback(conv, (repo_id, Some(0), enc, &authz), ops).await;
  let flushes = shard_piecewise_flushes().saturating_sub(before);
  assert_eq!(
    outcome,
    super::batch_update::ProcessOutcome::Sent,
    "{label}: piecewise outcome"
  );
  assert_eq!(wire, oracle, "{label}: piecewise wire must match oracle");
  assert_eq!(
    flushes, expected_flushes,
    "{label}: expected {expected_flushes} flush(es), observed {flushes}"
  );
  if check_window_cap {
    assert!(
      wire.len() <= usize::try_from(WINDOW_LIMIT).expect("window"),
      "{label}: single coalesced flush {} B exceeded WINDOW_LIMIT ({WINDOW_LIMIT})",
      wire.len()
    );
  }
}

/// R4 P4-2 test (P3 small-file coalescing boundaries + non-vacuity flush counts): Do (a) test
/// `can_coalesce_with_trailer` at exact `WINDOW_LIMIT` and `FILE_WIRE_ENVELOPE_BYTES` boundaries,
/// and (b) stream four real repository files (`a_small.txt`, exact `wire_size_bound() == WINDOW_LIMIT`
/// `b_exact.bin`, 104 KiB `user_props` zero-text `c_big_props_empty.txt`, and full-window
/// `d_full_window.bin`) through `stream_batch_ops_piecewise` on loopback. Expect: exact flush
/// counts `1`, `1` (both `<= WINDOW_LIMIT`), `2`, and `3`, all byte-identical to
/// `encode_batch_ops_wire`.
#[test]
fn r4_p4_piecewise_small_file_coalescing_boundaries_and_flush_counts() {
  use slates_svn::report::drive::batch::{BatchOp, FILE_WIRE_ENVELOPE_BYTES};
  use slates_svn::serve::Limits;
  use slates_svn::svndiff::WINDOW_LIMIT;

  let window_cap = usize::try_from(WINDOW_LIMIT).expect("window_cap");
  let max_tail_out = window_cap.saturating_sub(FILE_WIRE_ENVELOPE_BYTES);
  assert!(!super::batch_update::can_coalesce_with_trailer(true, 0, 1));
  assert!(super::batch_update::can_coalesce_with_trailer(
    true, window_cap, 0
  ));
  assert!(super::batch_update::can_coalesce_with_trailer(
    false,
    max_tail_out,
    0
  ));
  assert!(!super::batch_update::can_coalesce_with_trailer(
    false,
    max_tail_out + 1,
    0
  ));
  assert!(!super::batch_update::can_coalesce_with_trailer(
    false,
    usize::MAX,
    0
  ));

  let exact_len = exact_window_limit_text_len();
  let daemon = daemon(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
  enrolled(&daemon);
  let name = name_on("svn-r4-p4-coalesce-", LISTENER);
  let (repo_id, youngest) =
    import_dump_on(&daemon, LISTENER, &name, r4_p4_coalesce_dump(exact_len));
  assert_eq!(youngest, 1);

  let limits = Limits {
    item_bytes: 256 * 1024,
    report_room: 256 * 1024,
    most_open: 256,
  };
  let name_run = name.clone();
  crate::test_store::run_at(
    &daemon,
    LISTENER,
    move || async move {
      let mut conv = make_shard_conversation(
        repo_id,
        &name_run,
        b"00000000-0000-4000-8000-000000004002",
        limits,
      );
      let hold =
        crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id))
          .flatten()
          .expect("hold");
      let rules = conv.connection.read_rules().cloned();
      let (batch, enc) = collect_r3_b3_batch(&hold, rules.as_ref(), 1, limits);
      conv.held = Some(hold);
      let hold_ref =
        crate::state::with_state(|state| crate::vcs_store::svn_view::hold_in(state, repo_id))
          .flatten()
          .expect("oracle hold");
      let find_op = |path: &str| -> BatchOp {
        batch
          .ops
          .iter()
          .find(|op| matches!(op, BatchOp::File(s) if s.target_path == path))
          .unwrap_or_else(|| panic!("missing batched file {path}"))
          .clone()
      };
      let small_op = find_op("/trunk/a_small.txt");
      let exact_op = find_op("/trunk/b_exact.bin");
      let big_props_op = find_op("/trunk/c_big_props_empty.txt");
      let full_win_op = find_op("/trunk/d_full_window.bin");
      let BatchOp::File(ref exact_spec) = exact_op else {
        panic!("expected File");
      };
      assert_eq!(
        exact_spec.wire_size_bound(),
        WINDOW_LIMIT,
        "non-vacuity: b_exact.bin must hit exact wire_size_bound() == WINDOW_LIMIT"
      );

      assert_piecewise_file_flushes(
        &mut conv,
        (repo_id, &hold_ref, &enc),
        small_op,
        ("a_small.txt", 1, true),
      )
      .await;
      assert_piecewise_file_flushes(
        &mut conv,
        (repo_id, &hold_ref, &enc),
        exact_op,
        ("b_exact.bin (wire_size_bound == WINDOW_LIMIT)", 1, true),
      )
      .await;
      assert_piecewise_file_flushes(
        &mut conv,
        (repo_id, &hold_ref, &enc),
        big_props_op,
        (
          "c_big_props_empty.txt (oversized props zero-text)",
          2,
          false,
        ),
      )
      .await;
      assert_piecewise_file_flushes(
        &mut conv,
        (repo_id, &hold_ref, &enc),
        full_win_op,
        (
          "d_full_window.bin (out_len + ENVELOPE > WINDOW_LIMIT)",
          3,
          false,
        ),
      )
      .await;
    },
    IMPORT_PATIENCE,
  );
}
